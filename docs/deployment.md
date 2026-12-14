# 生产部署手册（FFLOCore 网关 · pilot）

> 把网关 + 控制台打成自包含镜像并一键起栈。决策见 [`adr/0005`](adr/0005-production-deployment-topology.md)。
> dev 本地开发见 [`console/README.md`](../console/README.md) / 根 `docker-compose.yml`（弱口令，勿用于生产）。

## 1. 前置
- Docker（含 BuildKit；旧版用 `DOCKER_BUILDKIT=1`）+ docker compose v2。
- 构建期需联网（cargo 按 Cargo.lock 锁定的 SHA fetch TensorZero git 依赖；首次冷构建约十几分钟，TZ 源码编译重）。
- **国内构建务必加速**：CN 网络直连 crates.io 极慢（依赖下载可达数十分钟）。设
  `CARGO_REGISTRY_MIRROR=sparse+https://rsproxy.cn/index/`（.env.prod 或 shell）走国内稀疏镜像；
  纯 `docker build` 则加 `--build-arg CARGO_REGISTRY_MIRROR=sparse+https://rsproxy.cn/index/`。默认空 = 直连 crates.io（CI/海外可移植）。

## 2. 配置与密钥
```fish
cp .env.prod.example .env.prod          # 改 POSTGRES_PASSWORD / FFLOCORE_ADMIN_TOKEN 为强随机
                                        # 口令用 URL-safe（openssl rand -hex 32）——POSTGRES_PASSWORD 会拼进 DATABASE_URL
mkdir -p secrets                         # gitignore；真实凭证只在此
$EDITOR secrets/tenant-credentials.toml  # 上游 provider key（FileBackend；绝不入仓/入镜像）
$EDITOR config/providers.toml            # L4 内核 provider 配置（非密、可入仓）
```
- `DATABASE_URL` / `FFLOCORE_REDIS_URL` 由 compose 自动拼（指向服务名），无需手设。
- 红线：真实 key 只落 `./secrets/`（已 gitignore），**绝不**放 `config/`（已入库）。
- 易误读的一处：`config/credential-rotation.toml`（凭证轮换池）虽名字带 credential，却**不是**红线所指的
  密钥文件——它只存**槽名**（schema 强制 `[a-z0-9_]`，`sk-...` 形态的真实 Key 连解析都过不去），
  编排的是「哪几个槽轮着用」，Key 本体仍在 `./secrets/`。它单独被 gitignore 的理由是**每机各异的
  运行期状态**，不是保密。

## 3. 构建 + 起栈
`--env-file .env.prod` 让该文件同时供 compose 变量插值（`${POSTGRES_PASSWORD}` 等）与容器 env_file：
```fish
docker compose --env-file .env.prod -f docker-compose.prod.yml up -d --build
docker compose --env-file .env.prod -f docker-compose.prod.yml ps   # gateway/postgres/redis 应 healthy
```
- 全新 PG 卷起栈：网关 `bootstrap` 自动跑迁移建表（启动期幂等），随即可服务鉴权/计量请求。
- 访问：`http://<host>:9999/` 控制台、`/healthz` `/readyz` 探针、四协议 API、`/metrics`、`/admin/*`（带 admin token）。

## 4. 生命周期
- `docker compose --env-file .env.prod -f docker-compose.prod.yml stop` → 网关收 SIGTERM → 优雅排空在途请求后退出（非 SIGKILL）。
- 升级：改代码 → `up -d --build`（迁移幂等、增量安全）。

### 4.1 ⚠️ 一次性迁移：prod 项目名改为 `rustpantheon-prod`（仅升级既有部署时做一次）

生产栈的 compose 项目名已固定为 `rustpantheon-prod`（此前随环境漂移：`.env` 里有
`COMPOSE_PROJECT_NAME` 时是 `rustpantheon`，没有时回落成目录 basename、如 `fflocore`）。
**若这台机器上已经有在跑的生产栈，直接 `up -d` 会起出第二套容器**——旧的 `<旧项目名>-postgres-1`
继续跑着，新的 `rustpantheon-prod-postgres-1` 又对同一个卷启一个 Postgres，且 gateway 抢不到
已被占用的 9999 端口。**首次以新名起栈前，先把旧项目停掉**：

```fish
docker compose ls        # 先看这台机器上现存哪些 compose 项目，认出生产栈用的是哪个旧名
docker compose -p <旧项目名> -f docker-compose.prod.yml down    # 常见旧名：rustpantheon / fflocore
docker compose --env-file .env.prod -f docker-compose.prod.yml up -d --build   # 再按新名起
```

**数据不会丢**：`down` 不带 `-v` 不删卷，且各卷名已在 compose 里**显式钉死**
（`rustpantheon_pantheon_pg_prod` 等），不再随项目名走——正因如此才敢改项目名。
改名的目的是与 dev 栈隔离：`docker-compose.yml` 也定义了 `postgres`/`redis`，同项目名下
两套栈会争抢同一对容器，dev 会把生产依赖重建成弱口令 dev 配置。

叠加了 retention / embedder overlay 的部署，`down` 时要带上同样的 `-f` 组合，否则 overlay 起的
容器不会被一并停掉。

### 4.2 ⚠️ 一次性迁移：配置改为整目录可写挂载（仅升级既有部署时做一次）

此前 compose 把 `config/providers.toml`、`secrets/tenant-credentials.toml` 两个**文件**以 `:ro`
挂进容器，导致**控制台改不了任何配置**——「添加模型」「填上游 Key」这类写操作全部失败，而这正是
产品承诺的「空白部署 + 现场配置」主线。现改为整目录可写挂载。升级须改 `.env.prod` 两处：

```ini
FFLOCORE_TZ_CONFIG=/etc/fflocore/config/providers.toml   # 旧值 /etc/fflocore/providers.toml
FFLOCORE_UID=<id -u 的输出>                               # 新增，必填
FFLOCORE_GID=<id -g 的输出>                               # 新增，必填

# ↓ 仅当你启用了 embedder overlay（L3 语义路由）才有这一行，但**一旦有就必须一起改**
FFLOCORE_ROUTING_POLICIES=/etc/fflocore/config/routing.toml   # 旧值 /etc/fflocore/routing.toml
```

- ⚠️ **`FFLOCORE_ROUTING_POLICIES` 漏改的后果是崩溃重启循环，不是降级**：本次把 embedder overlay 里
  那条 `./config/routing.toml:/etc/fflocore/routing.toml:ro` 单文件挂载删掉了（整目录挂载后 routing.toml
  自然随 `./config` 进容器，不必再单挂），旧路径于是不存在；而路由装配是 fail-fast 的
  （`state/bootstrap.rs` 对 `rebuild_router(...)` 直接 `.expect`），网关会 panic，配上
  `restart: unless-stopped` 就是不停重启。**与下面 TZ_CONFIG 那种「起得来但空转」不同，这条是起不来。**
- ⚠️ **`FFLOCORE_TZ_CONFIG` 漏改则相反——安静得多，也因此更难查**：内核构建失败在设计上不致命，
  网关照常起、`/healthz` 照常 200，而 compose 的 healthcheck 打的正是 `/healthz` → `docker compose ps`
  一片 healthy、控制台也打得开，但**一个模型都没有**。升级后请专门核一次 `/readyz`（应为 ready 而非
  degraded），别只看 `ps` 的 healthy。
- `FFLOCORE_TENANT_CREDENTIALS` **不用改**：`./secrets` 整目录挂到 `/etc/fflocore/secrets/` 后，
  文件路径与原来一致。
- 两个新键留空或不写，`docker compose up` 会当场拒起并提示——这是有意的：容器内是非 root 用户
  `fflocore`（uid 999），Linux 宿主上 bind mount 保留宿主属主，身份对不上就只会在**用户点保存时**
  才暴露成 EACCES。宁可起栈即失败。macOS/Docker Desktop 上属主会被投影成容器 uid，填什么都能写，
  但仍请照填，免得同一份 `.env.prod` 挪到 Linux 机器上翻车。
- 起栈前确认 `./config`、`./secrets` **在宿主上真实存在且属主是你**：bind mount 源缺失时 docker 会
  以 root 代建，容器内的非 root 用户照样写不进去。

顺带**建议补两个可选键**（与上面三个必填键不同，不写只是少两个功能，不会拒起）——它们要求的
正是本次才有的可写目录，所以此前配了也没用：

```ini
FFLOCORE_MODEL_LIBRARY_OVERLAY=/etc/fflocore/config/model-library-overlay.toml
FFLOCORE_CREDENTIAL_ROTATION_FILE=/etc/fflocore/config/credential-rotation.toml
```

- 不写 `..._OVERLAY` → 控制台「模型库」页改价 / 改 context window / 改能力一律 **409**（新装默认已带此键）。
  它还需要**父目录**可写：每次改价前旧版会快照进兄弟目录 `model-library-overlay.toml.history/`（留最近
  20 版，供一键回滚）。
- 不写 `..._ROTATION_FILE` → 控制台「凭证」页改轮换池 409，池只能来自只读的 inline env。
  ⚠️ 配了即 **fail-fast**：该路径必须可建、可读、可解析，否则网关**拒启**（静默退化成空池 =
  负载均衡无声消失、全部流量压回一把 Key）。两文件都非密钥，故都落 `config/` 不落 `secrets/`。

改完照常 `up -d`。数据（PG/Redis 卷）不受影响。

**新出现的一个运维习惯**：`config/providers.toml` 从此会被控制台**真正改写**（这正是修复的目的，
此前写入是失败的），而它是入库文件。所以从源码目录部署时，升级前先 `git stash` 或备份一份，
否则 `git pull` 会与控制台改出来的内容冲突。`config/` 下还会多出几样网关/控制台自动维护的东西，同理：
`claude-desktop-3p.json`（Claude Desktop 槽位映射）、`credential-rotation.toml`（轮换池，网关首启自建
空模板）、`model-library-overlay.toml` 及其兄弟目录 `model-library-overlay.toml.history/`（改价历史，
每次改价前自动快照、留最近 20 版）。

## 5. 可选：内容留存 full 档（CH + S3/MinIO，overlay）
留存服务在 `docker-compose.retention.yml`（overlay，叠加到主文件——非 profile：compose 对单文件内所有服务
含未激活 profile 都做插值，把 CH/MinIO 必填口令塞进主文件会令核心栈也被强制设这些密钥）。
```fish
# .env.prod 设 CLICKHOUSE_PASSWORD / MINIO_PASSWORD + 取消注释 FFLOCORE_CLICKHOUSE_URL / FFLOCORE_S3_* 段
docker compose --env-file .env.prod -f docker-compose.prod.yml -f docker-compose.retention.yml up -d --build
```

## 5.5 可选：L3 语义路由 embedding sidecar（CH/S3 之外的另一 overlay）
语义降本路由需要一个 embedding 端点把请求/话术算成向量。**同栈**起一个 llama.cpp embedding sidecar
（`docker-compose.embedder.yml` + `Dockerfile.embedder`），网关经 docker 内网调它（service 名 `embedder`），
热路径不出主机、零外部依赖。默认模型 **Qwen3-Embedding-0.6B**（多语、1024 维、官方 GGUF、与自有 Qwen 同族）。
```fish
# 1) 改 config/routing.toml：类别/话术/目标模型改成 providers.toml 里的真实模型名（默认 mode=shadow 只观测）
# 2) .env.prod 取消注释 FFLOCORE_ROUTING_POLICIES + FFLOCORE_ROUTING_EMBEDDER_* 段
#    （ENDPOINT 用裸 http://embedder:8080，勿带 /v1——网关自拼 /v1/embeddings）
docker compose --env-file .env.prod -f docker-compose.prod.yml -f docker-compose.embedder.yml up -d --build
```
- **首次启动慢**：embedder 联网拉 GGUF（~600MB）到持久卷 `fflocore_embed_models`，就绪后网关才 boot
  （`depends_on` embedder healthy）；之后命中卷缓存秒级起。
- **网关启动期 embed 话术算质心是 fail-fast**：embedder 不就绪则网关拒启——预期行为（避免半残路由）。
- **调优**：先 `mode=shadow` 跑，看 `/metrics` 路由决策 / confidence，定准 `score_threshold` 与话术后，
  再把 routing.toml 改 `mode=live` 真降本。
- **换模型**：bge-m3（CPU 更轻）把 compose 的 `-hf` 改成某 bge-m3 GGUF 仓库、`--pooling` 改 `cls`；
  换模型须重调 threshold（维度/相似度分布变，网关重启会按新模型重算质心）。
- **CN 网络**：embedder 容器直连 `huggingface.co` 会 SSL/连接失败——`.env.prod` 设 `HF_ENDPOINT=https://hf-mirror.com`
  走镜像站（同 cargo 走 rsproxy）；compose 已把该变量透传给 embedder。
- **air-gap**：无外网改用「构建期烤 GGUF 进镜像」或挂预下载 GGUF 卷 + 把 `-hf` 换成 `-m /models/<file>.gguf`。

## 6. 生产硬化（pilot 后）

> ⚠️ **例外 — 下列一项是 beta 上线强制门（非「pilot 后」可选）**：**§6.0 出站 egress 网络层强制门**。
> 其余本节项仍为 pilot 后增强；唯 egress 因「代码层不可关（TZ 跟随重定向 + 每请求重解析 DNS）、网络层是
> 唯一防线」而**前置为 beta 阻断项**，上线**逐条核验签字**。对应 [`pilot-readiness.md`](pilot-readiness.md) 阻断项。

### 6.0 出站 egress 网络层强制门（SEC-SSRF-1 / F21，beta 上线**强制**，非可选）

网关到上游 `api_base` 的出站走 TensorZero 内部 HTTP 客户端，**会跟随重定向、每请求重新解析 DNS**，TZ 未暴露关闭重定向的入口（代码层不可控，详见 `fflocore-kernel` `TensorZeroKernel::embedded` 注释）；admin 写时虽有 `validate_probe_target`（拒私网/链路本地/云元数据），但**请求期重定向 / DNS-rebind 仍可达内网**——被攻陷或被投毒的上游可借此窃取云实例凭证。**代码层不可关，网络层强制是 `api_base` 的唯一手段。** beta 上线前**必须**就位并逐条核验签字：

客户端提交的 `image_url` 是另一条信任边界：命中 Anthropic provider 链时，网关在鉴权、预算准入后用 `fflocore-net` 预校验 URL、禁 loopback、禁代理、禁重定向，并将响应限制在 10 MiB 后转成 base64；OpenAI / Gemini provider 链继续透传 URL，不由网关主动下载。

- [ ] **禁出云元数据端点** `169.254.169.254`（及 IPv6 `fd00:ec2::254`）——堵 IMDS 凭证窃取主路径。
- [ ] **按集群拓扑限制 RFC1918 私网段**（`10/8`、`172.16/12`、`192.168/16`）：仅放行 PG/Redis/CH/S3 等本集群依赖与公网 provider 端点，其余私网一律拒。
- [ ] **云厂商侧启用 IMDSv2 / 关闭实例元数据**：进一步收窄凭证窃取面（纵深防御，与上两项叠加）。
- [ ] 应用层兜底同时施加：置 `FFLOCORE_BLOCK_LOOPBACK_EGRESS=1` 额外拒 loopback（见下「loopback 出站收紧」）。

实现载体（K8s `NetworkPolicy` egress / 云 SG / 防火墙规则）由部署形态定；无论何种，上线核验人须逐条签字确认生效。

**核验（每部署实例上线跑，逐条签字；从网关 Pod/主机内执行——egress 策略作用在此处）**：

```bash
# ① 禁云元数据:两条都必须失败(超时/拒连)。任一返回数据 = IMDS 未堵、gate 不合格。
curl -sS --max-time 3 http://169.254.169.254/latest/meta-data/ >/dev/null 2>&1 && echo "✗① IMDSv4 可达(不合格)" || echo "✓① IMDSv4 已堵"
curl -sS --max-time 3 'http://[fd00:ec2::254]/'              >/dev/null 2>&1 && echo "✗① IMDSv6 可达(不合格)" || echo "✓① IMDSv6 已堵"

# ② 限 RFC1918:取一个不在依赖 allowlist 内的私网地址,必须失败;本集群依赖须反向仍可达。
curl -sS --max-time 3 http://10.255.255.1/ >/dev/null 2>&1 && echo "✗② 非依赖私网可达(不合格)" || echo "✓② 非依赖私网已拒"
#   反向核依赖仍通(替换真实 host:port):  pg_isready -h <pg-host> -p 5432   # 须 accepting

# ③ IMDSv2/关元数据(云厂商侧,AWS 示例):HttpTokens 须为 required
#   aws ec2 describe-instances --instance-ids <id> \
#     --query 'Reservations[].Instances[].MetadataOptions.HttpTokens' --output text   # 期望: required

# ④ 应用层兜底:网关进程须带 FFLOCORE_BLOCK_LOOPBACK_EGRESS=1(在网关进程环境内跑)
#   tr '\0' '\n' < /proc/1/environ | grep -q '^FFLOCORE_BLOCK_LOOPBACK_EGRESS=1' && echo "✓④ loopback 兜底开" || echo "✗④ 兜底未开"
```

①②④ 与实现载体（NetworkPolicy/SG/防火墙）无关——直接证明「堵没堵」，是签字的客观依据；③ 依云厂商 CLI，④ 是代码兜底（`fflocore-net` `ip_is_blocked_with`，见下「loopback 出站收紧」）。四项全 ✓ 方可在 [`pilot-readiness.md`](pilot-readiness.md) 对应 `⬜` 行签字。

- **Vault 密钥后端**（P2b.4 已实现，替代 FileBackend）：起一套独立 HashiCorp Vault（init/unseal/policy/token），
  网关设 `FFLOCORE_SECRETS_BACKEND=vault` + `FFLOCORE_VAULT_ADDR`/`FFLOCORE_VAULT_TOKEN`（经 `.env.prod` 或编排密钥）。
  凭证写 KV v2 `<mount>/<prefix>/<org>`。compose 不默认竖 Vault（含 unseal 流程、非 turnkey）。
- 镜像：distroless 运行时 / 只读 rootfs / 镜像签名 / 多架构（GA）。
- TLS 终止 + 反代（nginx/Caddy）置于网关前；admin token 经编排密钥而非明文 env。
- **Provider 出站 SSRF 硬化（审计 MED #7）** → **已前置为 beta 上线强制门，见上 §6.0**（egress 禁云元数据 `169.254.169.254`/`fd00:ec2::254` + 按拓扑限 RFC1918 + IMDSv2）。技术根因（TZ 跟随重定向 + 每请求重解析 DNS、`validate_probe_target` 挡不住请求期重定向/DNS-rebind）详见 §6.0；此处不再重复，beta 上线该门必绿并逐条签字。
- **loopback 出站收紧（审计 grok MED，B5）**：`fflocore-net` 的出站 URL 校验（genmedia 产物下载 / discovery 探测）
  默认放行 loopback（`127.0.0.0/8` / `::1`，因 dev / wiremock 集成测试依赖）。生产若不需要 loopback 出站，置
  `FFLOCORE_BLOCK_LOOPBACK_EGRESS=1` **额外拒 loopback** —— 闭合「被攻陷上游借下载 URL `127.0.0.1:<port>` 探本机
  服务（Redis/metrics/sidecar）」面。默认关 = 零行为变化；这是应用层兜底，网络层 egress 策略仍应同时施加。
- **依赖故障时 fail-closed（限流闸 / 预算闸）**：两闸默认 **fail-open**（向后兼容、保可用）——限流闸（per-VKey RPM/TPM）
  在 **Redis 不可达**时放行、预算闸在 **PG 读预算失败**时放行。生产若以**成本/配额管控**优先于可用性，置
  `FFLOCORE_RATELIMIT_FAIL_CLOSED=true` + `FFLOCORE_BUDGET_FAIL_CLOSED=true`（取 `1`/`true`，大小写不敏感）→
  依赖故障时**拒绝**而非放行（限流闸 429 + Retry-After / 预算闸 **503** `budget_gate_unavailable`，瞬时降级可重试；区别于硬阈超限的 402）。⚠️ fail-closed 下依赖抖动会直接拒流量，**务必先接降级告警**：
  限流降级态经 `/readyz` gauge 暴露、预算降级拒绝计入 `fflocore_budget_blocks_total{scope="degraded"}`（见 §6.1）。
- **`/metrics` 网络边界隔离（审计 F-24）**：`/metrics` 在**主端口**（默认 `0.0.0.0:9999`）暴露且**无鉴权**——这是
  ADR 0002 D4 的有意取舍（对齐 Prometheus 标准抓取：tokenless、scraper 友好；指标为有界基数聚合值，按 D6 + 回归护栏
  `fflocore-observability/src/prometheus.rs` 锁死，render 输出**绝不**含 `org_id`/`virtual_key_id`/`team_id`/`trace_id`
  等高基数 label，无逐租户数据）。**生产硬约束：必须在网络层把 `/metrics` 隔离到运维边界内**——只放行 Prometheus 抓取端
  （内网 / sidecar / 防火墙规则 / 反代 allowlist），**绝不**把主端口的 `/metrics` 直接暴露公网（否则泄露聚合流量画像与
  `fflocore_auth_enabled` / `fflocore_retention_active` 等运行态 gauge）。若企业要求端口级强隔离，ADR 0002 D4 预留专用
  `FFLOCORE_METRICS_ADDR` 端口扩展位（顺延，未实现）。

## 6.1 监控与告警（上线前 checklist）

网关 `/metrics`（Prometheus 文本，主端口）暴露下列 **fail-toward-visible** 信号——多为「平时恒 0、出问题才非 0」的有界故障计数或健康 gauge。上线前须各接一条告警规则，**没接告警 = 静默降级无人知**：

- **有界 sink 失败** `fflocore_sink_failures_total{sink, reason}`：留存/计量等旁路 sink 的有界化丢弃计数（审计 R7/F14–F16，sink 有界、宁丢勿 OOM）。`reason` 闭集：
  - `overflow` —— sink 队列满、丢弃内容（背压未及 → 留存/计量数据缺口）；
  - `stall` —— 上游涓流 / slowloris 触发 worker 界限、丢弃累积内容；
  - `oversize` —— 单条流式内容超字节上限、降级为 metadata 真实写。

  规则：`sum(rate(fflocore_sink_failures_total[5m])) by (sink, reason) > 0` 即告警。持续非 0 = 留存/计量在丢数据，需扩 sink 容量（`FFLOCORE_*` sink 并发/字节上限）或排查上游慢流。
- **鉴权裸奔** `fflocore_auth_enabled`：生产应恒 `1`；`== 0`（未配 `DATABASE_URL` 且 `FFLOCORE_ALLOW_ANONYMOUS=1` 的 passthrough 无鉴权态）须**立即告警**——推理面零鉴权、烧上游 key 的开放中继。
- **依赖健康** `fflocore_dependency_up{dependency}`：PG/Redis/CH 等探活 gauge，`== 0` 告警。
- **凭证后端故障** `fflocore_credential_backend_failures_total`：Vault 等**真故障**致请求 fail-closed（F0）；`rate(...[5m]) > 0` 告警（区别合法无凭证的 fallback 回落）。
- **BYOK 拒绝** `fflocore_credential_byok_rejected_total`（仅当开 `FFLOCORE_BYOK_ENFORCE`）：无自有凭证被 403 拒绝的请求量；持续非 0 = 有租户未配自备上游凭证、流量被挡，按运营口径跟进补凭证。
- **CNY 原生价过期** `fflocore_native_price_stale`：`!= 0` 告警（`>0` = N 条人工维护刊例价 `as_of` 早于「今天−90 天」或缺录入日期 / `-1` = 内置价表解析损坏，陈旧度未知）——旧价静默计费风险。

## 6.2 局域网 HTTPS 接入（裸机 pilot，客户设备零信任配置）

**场景**：网关跑在局域网内某台主机（非 §1-§7 的 docker-compose 生产栈，典型是 pilot/内部工具场景），同一局域网内的客户设备需要一个 **`https://` 开头的 endpoint**（部分客户端 app 的接入配置只接受 https，不接受裸 IP + http）。客户设备**不装 Tailscale、不属于同一 tailnet**，纯局域网连通。

**方案**：域名 DNS-01（非 HTTP-01）签发真证书，A 记录指向局域网 IP，不做任何公网端口转发——外网无法访问，签发/续期时才短暂需要出站联网。

- **前提**：一个自己能控制 DNS 的域名（托管在 Cloudflare/阿里云/DNSPod 等支持 API 的服务商）；网关主机局域网 IP 需固定（静态 IP 或路由器 DHCP 保留，否则 IP 漂移后 A 记录失效）。
- **DNS 记录**：`<sub>.<domain>` 的 A 记录指向局域网 IP（如 `192.168.1.x`），**务必 DNS-only / 灰云**（Cloudflare 若开代理会返回其边缘 IP，局域网设备连不上）。公网能查到这条记录解析出内网 IP 无害——私网地址天生不可从公网路由，只是"查得到门牌号进不了小区"。
- **证书签发**：Caddy 原生不带 DNS 插件，需 `xcaddy` 编译（本机需 Go 工具链）：
  ```fish
  go install github.com/caddyserver/xcaddy/cmd/xcaddy@latest
  xcaddy build --with github.com/caddy-dns/cloudflare   # 按 DNS 服务商换插件（alidns/dnspod/...）
  ```
  Caddyfile：
  ```caddyfile
  {
      # Caddy's error logger can include the request object when reverse proxy
      # upstreams fail. Remove credentials before either access or error logs
      # serialize request headers.
      log default {
          format filter {
              request>headers>X-Api-Key delete
              request>headers>X-Goog-Api-Key delete
              request>headers>Authorization delete
              request>headers>Proxy-Authorization delete
              request>headers>Cookie delete
          }
      }
  }

  <sub>.<domain> {
      # /metrics 仅放行运维/Prometheus 抓取源,其余客户端一律 403 —— 闭合 AUTHZ-METRICS-NOAUTH-2:
      # /metrics 与 /v1 同 :9999 端口、网关侧无鉴权,共享 LAN 上「靠网络策略隔离」不成立,故在反代层挡。
      @metrics_denied {
          path /metrics
          not remote_ip 192.168.1.0/24   # ← 替换为真实 Prometheus/运维网段;可多个,空格分隔
      }
      respond @metrics_denied 403

      reverse_proxy 127.0.0.1:9999
      tls {
          dns cloudflare {env.CLOUDFLARE_API_TOKEN}
      }
  }
  ```
  API token 权限收窄到 `Zone:DNS:Edit`、只框定这一个 zone；存本地 `600` 权限的 env 文件（**不落仓库**），跑 Caddy 前 `source` 进环境。DNS-01 challenge 只要求 Caddy 所在主机能出站访问 ACME/DNS 服务商 API，**不要求网关或 443/8443 端口可被公网连接**。

  **`/metrics` 边界核验（LAN 单端口部署，闭合 AUTHZ-METRICS-NOAUTH-2 后签字）**：`path /metrics` 精确匹配（Prometheus 抓的正是 `/metrics`，不含子路径）；`@metrics_denied` = 命中 `/metrics` **且** 源 IP 不在运维网段 → `respond 403`；其余（运维源抓 `/metrics` + 全部 `/v1` 流量）落 `reverse_proxy`。上线核验：
  ```bash
  # 非运维 LAN 设备:须 403(挡住侦察面)
  curl -sS -o /dev/null -w '%{http_code}\n' --max-time 3 https://<sub>.<domain>/metrics   # 期望 403
  # 运维源(Prometheus 主机)抓:须 200(不误伤抓取)
  curl -sS -o /dev/null -w '%{http_code}\n' --max-time 3 https://<sub>.<domain>/metrics   # 运维网段内期望 200
  ```
  替代法（不想按 IP 分）：把 `respond @metrics_denied 403` 换成对 `/metrics` 套 `basic_auth`（Prometheus scrape 配 `basic_auth` 凭证）。二者皆反代层闭合，无需改网关代码；网关侧物理隔离端口（`FFLOCORE_METRICS_BIND`）为 ADR 0002 D4 预留位、未实现（P2-2）。
- **端口**：默认 443 需要 root 绑定；若主机 443 已被占用（例如已有 `tailscale serve` 挂在 443，两者互不冲突但不能共用同一端口），换非特权端口（如 `8443`）即可用普通用户跑，**无需 sudo/root**——代价是客户端 URL 必须显式带端口号（不支持自定义端口的 app 则必须腾出 443）。
- **持久化**：装 `~/Library/LaunchAgents/*.plist`（用户级，登录后自启、崩溃自动拉起）比系统级 LaunchDaemon 简单，非特权端口不需要 root daemon。
- **续期**：Caddy 常驻进程自动管理证书生命周期（到期前自动走同一 DNS-01 重新签发），无需额外 cron/证书管理脚本。
- **不覆盖**：局域网外的客户（不在同一物理网段）——那是另一个问题，常见路子是路由器端口转发+公网 DNS、Cloudflare Tunnel、或 Tailscale Funnel，本节方案不处理。
- **对接客户一键配置脚本**：控制台「设置」页 `gatewayExternalUrl` 字段（`console/src/api/settings.ts`）就是为这类局域网/自定义域名地址设计的——填入这里的 `https://<sub>.<domain>[:port]`，会被「可用模型」页的客户端一键分发脚本（`ANTHROPIC_BASE_URL` 等）自动采用，不需要客户手改脚本里的地址。
- **DNS 记录一键同步**（`GET /admin/network/local-ips` + `POST /admin/network/cloudflare-dns-sync`，控制台「设置」页 `gatewayExternalUrl` 字段旁的按钮）：DHCP 换 IP / 多网卡时手改 Cloudflare 控制台的 A 记录容易漏改或改错网卡。网关设 `FFLOCORE_CLOUDFLARE_API_TOKEN`（Zone Read + Zone:DNS:Edit；本按钮走 `GET /zones?name=` 现查 zone，token 需要比纯 DNS 写宽一点的读权限，见 `crates/fflocore-gateway/src/admin/network.rs` 顶部注释的取舍说明）后，管理员点一下就能列出本机所有非回环网卡 IPv4、选一个写进对应域名的 A 记录（`proxied=false`，DNS-only，同上文约束）。**只做 DNS 记录本身**——Caddy/证书仍按上面手动流程装一次；哪个 IP 才对仍由管理员选（多网卡机器猜不出该用哪张，见记忆 `lan-https-caddy-dns01-cloudflare` 曾因 DHCP 漂移手改错记录）。

## 7. 验证清单
- `docker build` 成功（含 cargo 按锁定 SHA fetch TZ + cargo release + vite build）。
- 容器：`GET /` → 200 控制台、`/healthz` → 200、未知路径 → 404、`/metrics` → 200。
- `docker stop` → 日志「收到 SIGTERM，优雅退出」+ 正常退出码（非 137）。
- 全新 PG → 迁移建表 → 鉴权/计量请求成功。
- 监控告警规则已按 §6.1 接入（`fflocore_sink_failures_total` / `fflocore_auth_enabled` / `fflocore_dependency_up` 等关键信号各一条）。

---

# GA / k8s 部署（平台化）

> 把 §1–§7 的「单机镜像 + compose」升格到「**自动出签名多架构镜像 + 集群 helm install**」。决策见 [`adr/0008`](adr/0008-ga-platform-image-supply-chain-and-helm.md)。
> 守 [`adr/0005`](adr/0005-production-deployment-topology.md)「GA 不过度工程」：无 operator/CRD/mesh；PG/Redis 走外部托管（chart 不竖）。

## 8. CI 镜像供应链（自动 build + 签名 + 多架构）

`.github/workflows/release.yml`（独立于 `ci.yml`）在 **tag / release / 手动 dispatch** 时自动：
buildx 出镜像（**默认仅 `linux/amd64`**）→ push **GHCR**（`ghcr.io/aiist007/fflocore`）→ **cosign keyless 签名**（GitHub OIDC，无长期密钥）+ SBOM/provenance attestation。TZ rev 单一事实源 = 根 `Cargo.toml` git+rev / `Cargo.lock`（安全 R11/F5，原 `TENSORZERO_REV` 四处同步已废除）。

发布一版（打 semver tag 即触发，amd64）：
```fish
git tag v0.1.0
git push origin v0.1.0      # → 自动出 ghcr.io/aiist007/fflocore:0.1.0 / :0.1 / :latest（已签名，amd64）
```
或在 GitHub Actions UI「Run workflow」手动触发（可传 `platforms` 入参）。**不挂 PR/push-branch**（免每 PR build 重镜像）。

> ⚠️ **arm64 按需**：默认仅 amd64（~20min）。需 arm64 时手动 dispatch 传 `platforms=linux/amd64,linux/arm64` 出多架构 manifest——但 **arm64 走 QEMU 模拟编译整棵 TZ 极慢（实测单步 >3h、趋近 6h job 超时）**，私有仓计费分钟。常态需 arm64 建议升原生 arm64 runner（付费）或 cross-compile（见 ADR 0008）。

验签（任何拉取方）：
```fish
cosign verify ghcr.io/aiist007/fflocore:0.1.0 \
  --certificate-identity-regexp '^https://github.com/aiist007/FFLOCore/.github/workflows/release.yml@.*$' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
```

## 9. Helm 部署到 k8s 集群

Chart 在 [`deploy/helm/fflocore/`](../deploy/helm/fflocore/)，**仅竖网关**（同源 UI+API），PG/Redis 经 values 连接串指向**外部/既有实例**。

### 9.1 前置
- k8s 集群 + `helm` v3/v4 + `kubectl`。
- **外部 Postgres + Redis**（托管实例或集群内自起的 StatefulSet/Bitnami subchart——本 chart 不竖，自备）。
- 私有 GHCR 拉取凭证（镜像默认 private）：
  ```fish
  kubectl create secret docker-registry ghcr-pull \
    --docker-server=ghcr.io --docker-username=<gh-user> --docker-password=<PAT(read:packages)>
  ```

### 9.2 密钥（生产：用集群既有 Secret，绝不烤明文）
真实口令/token/含口令连接串经 **k8s Secret** 注入，**不写进 values.yaml**：
```fish
kubectl create secret generic fflocore-prod-secret \
  --from-literal=DATABASE_URL='postgres://fflocore:<url-safe-pwd>@<pg-host>:5432/fflocore' \
  --from-literal=FFLOCORE_REDIS_URL='redis://<redis-host>:6379' \
  --from-literal=FFLOCORE_ADMIN_TOKEN='<strong-random>'
# 留存 full 档 / Vault 等额外密 env（FFLOCORE_CLICKHOUSE_URL / FFLOCORE_S3_SECRET_KEY / FFLOCORE_VAULT_TOKEN）一并 --from-literal 进同一 Secret。
```
> `POSTGRES_PASSWORD` 须 URL-safe（拼进 `DATABASE_URL`，见 §2）。生产可用 sealed-secrets / external-secrets 管理。

### 9.3 安装
```fish
helm install fflocore deploy/helm/fflocore \
  --namespace fflocore --create-namespace \
  --set image.tag=0.1.0 \
  --set 'imagePullSecrets[0].name=ghcr-pull' \
  --set secret.create=false --set secret.existingSecret=fflocore-prod-secret
```
- `secret.create=false` + `existingSecret` → chart 不渲染 Secret、envFrom 引用既有 Secret（生产推荐）。
- dev/演示也可 `secret.create=true` + `--set externalDatabase.url=... --set admin.token=...`（二者**必填**，缺则 `helm install` 直接 fail；`externalRedis.url` 可选，仅限流；**勿提交真值**）。
- ⚠️ `secret.create=true` 时 `externalDatabase.url` 与 `admin.token` 为必填——缺失 `helm install` 立即报错（fail-fast），不会起一个起不来的 pod。`secret.create=false` 时必须配 `existingSecret`，否则 chart 拒绝渲染。
- L4 内核 `providers.toml` / FileBackend 凭证 TOML 经 `extraVolumes`/`extraVolumeMounts` 从既有 ConfigMap/Secret 挂载，并设 `config.tzConfig` / `config.tenantCredentials` 路径。

### 9.4 关键 values（`deploy/helm/fflocore/values.yaml` 全量注释）
| 键 | 说明 |
|---|---|
| `image.repository` / `image.tag` | 镜像（tag 空=取 Chart.appVersion；生产建议钉具体 tag 或 @sha256）|
| `imagePullSecrets` | 私有 GHCR 拉取凭证名 |
| `secret.existingSecret` | 生产：引用既有 Secret（须含 `DATABASE_URL`/`FFLOCORE_REDIS_URL`/`FFLOCORE_ADMIN_TOKEN`）|
| `externalDatabase.url` / `externalRedis.url` | 外部 PG/Redis 连接串（create=true 时进 chart Secret）|
| `config.metricsEnabled` / `config.otlpEndpoint` | 可观测（/metrics + 可选 OTLP）|
| `config.secretsBackend` | `file`（默认）/ `vault`（生产硬化，配 `FFLOCORE_VAULT_*` 经 `extraSecretEnv`）|
| `ingress.enabled` / `.className` / `.hosts` / `.tls` | 可选 Ingress（默认关，用 `port-forward` 或自配 LB）|
| `autoscaling.enabled` | 可选 HPA（CPU 利用率）|
| `resources` / `livenessProbe` / `readinessProbe` / `terminationGracePeriodSeconds` | 资源 / 探针（`/healthz`·`/readyz`）/ SIGTERM 优雅排空 |
| `podSecurityContext` / `securityContext` | 默认非 root（uid 10001）+ drop ALL caps + seccomp RuntimeDefault |

### 9.5 访问 / 升级 / 生命周期
```fish
kubectl -n fflocore rollout status deploy/fflocore
kubectl -n fflocore port-forward svc/fflocore 9999:9999   # http://localhost:9999/
helm upgrade fflocore deploy/helm/fflocore -n fflocore --set image.tag=0.2.0   # 滚动升级
```
- 全新外部 PG → 起 pod 即**启动期幂等迁移**建表（多副本靠 advisory lock 串行）。
- ConfigMap/Secret 变更经 checksum 注解触发滚动重启。
- 缩容/升级：pod 收 **SIGTERM** → `terminationGracePeriodSeconds`（默认 30s）内优雅排空。

## 10. GA 验证清单
- `helm lint deploy/helm/fflocore -f deploy/helm/fflocore/ci/test-values.yaml` + `helm template ... -f .../ci/test-values.yaml`（含 ingress/existingSecret/autoscaling 各组合）渲染对、`kubeconform -strict` 全 Valid。生产默认 fail-fast（必填 externalDatabase.url/admin.token），故 lint/template 用 `ci/test-values.yaml` 样例值跑通。
- tag 触发 → GHCR 出 amd64 镜像 + `cosign verify` 通过（已实证）；dispatch 传双架构 platforms → `docker buildx imagetools inspect` 见 amd64+arm64。
- 无明文密钥入 chart 默认值 / 入镜像 / 入仓（生产用 `existingSecret`）。
- `helm install` 后 `/healthz`·`/readyz` 通过、`port-forward` 控制台 200。
