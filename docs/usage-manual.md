# FFLOCore 代码级使用说明书（管理员 + 用户双视角）

> 版本：2026-06-13 · 对应代码：`main` @ `67942ff`
> 权威来源：路由表 `crates/fflocore-gateway/src/app.rs::build_router`；配置 `crates/fflocore-config/src/lib.rs::from_env`；handler `admin.rs`/`ingress.rs`；RBAC `admin_auth.rs`；租户鉴权 `auth.rs`。
> 安全注意：上线前请同读 [`security-risk-audit-2026-06-10.md`](security-risk-audit-2026-06-10.md) 与后续 [`codebase-analysis-2026-06-11.md`](codebase-analysis-2026-06-11.md)。文中 `审计 F##`/`R#` 编号源自 2026-06-10 审计；多项已在后续 PR 闭环（R1 fail-fast、R2 留存明文降级、R3 webui 删除、F11 full×PII boot 闸、F9 进程内预留、**多副本预算预留 TOCTOU 已于 PR#161 收口**等）——inline 标注保留以溯源，当前状态一律以代码为准。

---

## 第 0 部分 · 架构与数据流总览（两视角共读）

**定位**：Rust/axum 企业级 LLM 网关。混合架构——嵌入 TensorZero（Apache-2.0）作 L4 可靠性内核，围绕它自建 L0–L3、L5–L6 治理层。15 crate workspace，除 `fflocore-kernel` 外全部 kernel-free。数据面（热路径、无状态）/ 控制面（有状态）分离。

### 0.1 分层组件图

| 层 | crate | 一句话职责 |
|---|---|---|
| **L0 网关/边缘** | `fflocore-gateway` `fflocore-config` `fflocore-types` | 四协议 HTTP 入口 + VirtualKey 鉴权头解析 + trace 注入 + SSE 流式，编排整个热路径 |
| **L1 IR** | `fflocore-ir` | 中立 hub-and-spoke 中间表示：各协议 `to_ir`→IR→`from_ir_response`，适配器 O(M×N)→O(M+N) |
| **L2 Guardrail** | `fflocore-guardrail` | 进程内 PII/越狱/输出审核链：`pre`（入栈脱敏/反越狱）+ `post`（出栈审核）+ 可逆 `restore`；per-org 策略 |
| **L3 路由** | `fflocore-routing` | 条件（$and/$or）+ 语义降本路由（进程内 embedding）；`decide` **永不 Err**（回落入口 model），默认 shadow |
| **L4 TZ 内核** | `fflocore-kernel`（唯一碰 TZ）`fflocore-providers` `fflocore-discovery` | 可靠性承重墙：有序 failover、retry+backoff+jitter、流式 failover、按请求动态注入凭证。嵌入式无 HTTP 跳。调上游 provider |
| **L5 租户+计量+密钥** | `fflocore-tenancy` `fflocore-metering` `fflocore-secrets` | Org→Team→Project→VKey 层级 + 行级隔离；四维成本账本 + 分层预算闸 + RPM/TPM 限流；按 org 在调用期解析 provider 凭证 |
| **L6 审计+可观测+留存** | `fflocore-audit` `fflocore-observability` `fflocore-retention` | append-only actor 审计；Prometheus `/metrics` + OTLP tracing；分档（off/metadata/full）内容留存 + GDPR 级联删除 |

### 0.2 热路径请求生命周期（一次请求，端到端）

各协议 handler 很薄（`to_ir`→`authorize`→`run_inference`/`open_stream`）；下列编号步骤在 `run_inference`（非流式），`open_stream`（流式）顺序一致：

1. **入站 HTTP** → axum handler；request-id 中间件保证 `x-request-id`。
2. **解析归一 → IR**：`convert::*::to_ir(req)`；`require_model` 取目标 model（Gemini 从 URL path 取）。
3. **鉴权**（`authorize`）：按协议 scheme 取 VirtualKey。无租户 DB → **passthrough**（不鉴权，`tenant=None`）；配了 DB → **fail-closed**：缺 401 / 无效 401 / 停用 403 / 后端故障 503 / 模型不在 `allowed_models` 403。注入归因 tag（org/team/project/model）。
4. **限流闸**（L5）：per-VKey Redis 滑窗，RPM/TPM 超 → **429 + Retry-After**。
5. **预算闸**（L5）：Org→Team→Project→VKey 分层对账本聚合校验，硬阈 → **402**（软阈在闸内幂等告警）。
6. **Guardrail-pre**（L2）：在任何 ctx clone 前**就地 mutate `ir`**（PII 脱敏/越狱阻断），故留存存的是脱敏后请求；Block → 4xx。
7. **路由**（L3）：在已脱敏 ir 上 `decide`，产出 **effective model** 并贯穿计量/留存/超时/KernelRequest。永不失败（回落入口 model）。
8. **建上下文**（在 `KernelRequest` move `model`/`ir` 前全部 clone）：计量 ctx、留存 ctx（按 org 解析档位，full 档此刻 clone `ir`）、限流回填 ctx；协议原生改写选 `model#<token>` 变体。
9. **凭证注入**（L5 secrets）：`resolve_credentials(org)` 注入 per-tenant 上游 key；后端硬故障 → 503（不静默回落共享 key）。
10. **上游调用经 L4 内核**（`kernel.infer(req)`），包 per-effective-model `tokio::time::timeout`。TZ 跑 failover 梯度 + retry + 动态凭证、调真实 provider。超时 → 408。
11. **Guardrail-post**（L2，严格三步序）：(a) `chain.post` 输出审核 Block→4xx + 不可逆输出脱敏；(b) 留存快照 surrogate 态（full 档、restore 前——内容库永不存原始 PII）；(c) `chain.restore` 可逆 surrogate→明文，**只改客户端那份**。
12. **计量**（L5，`tokio::spawn` 响应后、离热路径）：四维 `UsageEvent` → 账本（`ON CONFLICT` 幂等）；并无条件回填 TPM 桶。
13. **留存钩子**（L6，`tokio::spawn`）：写 `InferenceRecord` metadata 到 ClickHouse（trace_id = W3C span id 回退 `x-request-id`）；full 档把 surrogate 态 req/resp 体推 S3。off 档整体跳过。
14. **响应出栈**：`from_ir_response` 合成协议原生体；加 `x-fflocore-*` 路由头。流式则返 SSE，IR chunk 流上叠 `MeteredStream`（流尾落账）/ `ModeratedStream`（命中即杀流）/ `RestoreStream`/`RedactStream`（跨块 PII 还原/脱敏）。

> 步骤 4/5/6/7 是内核前闸（cheap-reject 序：限流→预算→guardrail→路由）；12/13 是 fire-and-forget spawn——写失败只 warn 不阻断响应。

### 0.3 数据存储

| 存储 | 面 | 存什么 |
|---|---|---|
| **PostgreSQL**（sqlx, rustls） | 控制（强一致） | 租户层级（VKey 只存 `key_hash` 绝不明文）、预算、路由/guardrail 策略、append-only 审计。行级隔离锚 `org_id` |
| **Redis**（rustls） | 热路径计数 | per-VKey RPM/TPM 滑窗计数 + 预算窗口计数 |
| **ClickHouse**（裸 reqwest HTTP） | 分析（append-only） | per-inference 记录：trace_id、四维身份、model、provider、token 计数（in/out/reasoning/cached/cache-write）、cost、延迟、route_decision、finish_reason、tier。大体按引用存 |
| **S3 / R2**（aws-sigv4 手签） | 冷对象 | full 档大对象 `<org>/<date>/<trace>/{request,response,thinking}.json`；CH 存引用 key。受 lifecycle + GDPR 级联删 |

> 旁挂 **KMS/Vault**：存真实 provider 凭证（按 id 引用、调用期由 L4 动态注入；pilot 用 `fflocore-secrets` 的 File/Vault 后端）。

---

# 第 A 部分 · 管理员手册

## A1 · 部署

**一个镜像，两套部署**：单机 turnkey Docker Compose（pilot）与 Kubernetes/Helm（GA），跑同一自包含网关二进制（同源托管 console + 四协议 API）。

### A1.1 镜像（多阶段构建）

| 阶段 | base | 产物 |
|---|---|---|
| 1 · console | `node:20-bookworm` | `npm ci && npm run build` → console `dist/`（审计 R3 已修：构建在维护的 `console/`；废弃 `webui/` 已删除） |
| 2 · builder | `rust:1.94-bookworm` | `cargo build --release -p fflocore-gateway` → 静态二进制 |
| 3 · runtime | `debian:bookworm-slim` | 非 root 镜像 + 二进制 + console + CA 证书 + curl |

- **TZ 供应链（R11/F5）**：TensorZero 走 **git+rev 依赖**——rev 钉死在根 `Cargo.toml`、`Cargo.lock` 锁 commit SHA，cargo 构建期自行 fetch 并强制校验；原「构建期手工 clone + `TENSORZERO_REV` 四处同步」已废除，git 来源受 `deny.toml [sources] allow-git` 白名单约束（CI `cargo deny check sources`）。
- **构建 ARG**：`CARGO_REGISTRY_MIRROR=sparse+https://rsproxy.cn/index/`（CN 加速）；`BUILD_JOBS=1|2`（限并行防 OOM，**勿命名 `CARGO_BUILD_JOBS`**——是 cargo 保留 env 会报 `could not parse ''`）。冷构建 ~10-20 分钟。

### A1.2 Compose 栈（pilot）

| 文件 | 角色 | 服务 |
|---|---|---|
| `docker-compose.prod.yml` | 核心（总是） | gateway, postgres, redis |
| `docker-compose.retention.yml` | overlay — full 档留存 | clickhouse, minio |
| `docker-compose.embedder.yml` | overlay — L3 语义路由 | embedder（llama.cpp）+ gateway depends_on |
| `docker-compose.yml` | **仅 dev**（弱口令，勿用于生产，见审计 F18） | PG/Redis/CH/MinIO + bucket bootstrap |

```bash
# 核心栈
docker compose --env-file .env.prod -f docker-compose.prod.yml up -d --build
# 加留存
docker compose --env-file .env.prod -f docker-compose.prod.yml -f docker-compose.retention.yml up -d --build
# 加语义路由
docker compose --env-file .env.prod -f docker-compose.prod.yml -f docker-compose.embedder.yml up -d --build
```

`--env-file .env.prod` 双重作用：Compose 变量插值 + 容器 `env_file`。`docker stop` 时网关捕 SIGTERM 优雅退出（日志 `收到 SIGTERM，优雅退出`，退出码非 137）。

### A1.3 端口

| 端口 | 服务 | 生产暴露主机？ |
|---|---|---|
| **9999** | gateway | ✅（唯一对外）：console + 四协议 API + /admin/* + /metrics + 探针 |
| 5432/6379/8123 | PG/Redis/CH | ❌生产（仅内部网络）/ dev 发布 |
| 9000/9001 | MinIO S3/console | dev only |
| 8080(内) | embedder | ❌从不发布（仅同栈内调用） |

### A1.4 必备 env 文件与密钥红线

```bash
cp .env.prod.example .env.prod    # 设强随机 URL-safe POSTGRES_PASSWORD + FFLOCORE_ADMIN_TOKEN
mkdir -p secrets                   # gitignore；真实上游 key 只放这
$EDITOR secrets/tenant-credentials.toml
$EDITOR config/providers.toml      # L4 内核 provider 配置（非密、入仓）
```

**红线**：真实上游 provider key **只**在 `./secrets/`（gitignore、只读挂载），绝不入 `config/`、不烘焙进镜像、不入仓。`POSTGRES_PASSWORD` 须 URL-safe（用 `openssl rand -hex 32`，hex 必 URL-safe）。`DATABASE_URL`/`FFLOCORE_REDIS_URL` 由 compose 自动拼装指向服务名。

### A1.5 迁移 / bootstrap

**无独立 migrate job**。启动时 `AppState::bootstrap()` 在有 `DATABASE_URL` 时跑幂等迁移：sqlx migrator 跟踪已应用版本 + 取 PG advisory lock（多副本并发启动安全串行化）。升级即 `up -d --build`。

### A1.6 Helm（GA）

chart 只起网关（Deployment+Service+可选 Ingress+ConfigMap+可选 Secret+SA+可选 HPA），**PG/Redis 外置**。生产用 `secret.create=false` + `existingSecret`。pod 跑非 root uid **10001** + drop ALL caps + RuntimeDefault seccomp。镜像 cosign keyless 签名 + SBOM/provenance，验证：

```bash
cosign verify ghcr.io/aiist007/fflocore:0.1.0 \
  --certificate-identity-regexp '^https://github.com/aiist007/FFLOCore/.github/workflows/release.yml@.*$' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
```

---

## A2 · 配置参考（全部 48 个环境变量）

> 权威：`crates/fflocore-config/src/lib.rs::GatewayConfig::from_env()`（网关唯一生产 env 读取入口）。**「配了才激活」**：除 `/metrics` 默认开外，租户鉴权、预算、限流、告警、留存、guardrail、L3 路由、OTLP、静态托管全部默认关。`/admin/*` 零信任默认关（所有 admin token——含 finance / content-read——全空 → 全 403）。

### A2.1 核心 / 网络

| env | 默认 | 用途 | 🔐 |
|---|---|---|---|
| `FFLOCORE_BIND` | `0.0.0.0:9999` | 监听地址；解析失败 panic | 🔐审计 F34 建议改环回 |
| `FFLOCORE_TZ_CONFIG` | — | L4 内核 TOML 路径；不设进骨架模式（kernel=not_loaded） | |
| `FFLOCORE_REQUEST_TIMEOUT_SECS` | `120` | 请求整体超时（tower 兜底） | |
| `FFLOCORE_MODEL_TIMEOUT_SECS` | — | 按模型超时 `model-a=300,model-b=600`；畸形项静默丢（审计 F36） | |
| `FFLOCORE_STRIP_REASONING_HISTORY` | `false` | reasoning 跨轮剥离灰度（真值集 1/true/on/yes） | |
| `FFLOCORE_MAX_CONCURRENCY` | `1024` | 数据面推理在途并发上限（含整条流式连接生命周期），超即 503 卸载不排队；`0`/非法回默认并告警（无"不设限"档） | 🔐审计 R7/F15 |
| `FFLOCORE_MAX_REQUEST_BYTES` | `2097152` (2 MiB) | **入站请求体字节闸**（axum `DefaultBodyLimit`，反序列化前执法）。超限 → 413 + 逐协议 JSON 信封 + `request_body_too_large_total` 计数 + 一行 WARN（**不**回 axum 裸文本）；`0`/非法回默认并告警（无"不设限"档）。⚠️ **长会话/长上下文会撞它**：2 MiB ≈ 数十万 token，远小于 1M 上下文模型能装的量——请求在**够到模型之前**就被拒。要放宽就调大本值并重启网关（生产栈示例值 32 MiB）；下游仍由 IR 结构界限兜底 | 🔐审计 FINDING-19/B7 |
| `FFLOCORE_STREAM_IDLE_TIMEOUT_SECS` | `300` | 流式逐块 idle 超时：建流后连续 N 秒无块 → 注入脱敏 error 帧断流；`0`=关 | 🔐审计 R7/F16 |
| `FFLOCORE_RETENTION_STREAM_BYTE_CAP` | `8388608` (8 MiB) | 流式 full 档内容累计器字节上限，超限该条降级 metadata + `sink_failures{reason="oversize"}`；`0`=不设限 | 🔐审计 R7/F16 |

### A2.2 租户 / 鉴权 / 凭证

| env | 默认 | 用途 | 🔐 |
|---|---|---|---|
| `DATABASE_URL` | — | **PG 租户库；设置即开鉴权（fail-closed），不设即 passthrough 不鉴权**。空串视同未设 | 🔐**审计 R1 头号风险** |
| `FFLOCORE_ALLOW_ANONYMOUS` | `false` | **审计 R1 已修**：无 `DATABASE_URL` 时默认 **fail-fast 拒启动**（防零鉴权开放中继）；置 `true` 才允匿名 dev/离线 passthrough（打 warn 横幅 + `fflocore_auth_enabled=0` gauge） | 🔐 |
| `FFLOCORE_AUTH_CACHE_TTL_SECS` | `30` | 鉴权缓存（moka）TTL（秒）= 停用/改白名单的**最大传播延迟**（多副本 v1 另有 admin 即时失效广播兜底，正常不必等满 TTL）；短=撤销快但查库频、长=查库省但撤销慢；**夹于 `[1, 86400]`**，越界回退默认（`0` 会即时过期打库放大；> 24h 既误配又超 moka 上限会 panic 启动） | 🔐审计 F2 |
| `FFLOCORE_TENANT_CREDENTIALS` | — | 租户上游凭证 TOML（org→{slot=secret}）；file 后端配了即加载、失败 fail-fast | 🔐 |
| `FFLOCORE_SECRETS_BACKEND` | `file` | `file`（默认）或 `vault`（KV v2）；vault 时 addr/token 必填 | 🔐 |
| `FFLOCORE_VAULT_ADDR` | — | vault 必填；**非本机强制 https**（否则 fail-fast，审计已修 F1） | 🔐 |
| `FFLOCORE_VAULT_TOKEN` | — | vault 必填；SecretValue 脱敏 | 🔐 |
| `FFLOCORE_VAULT_MOUNT` | `secret` | KV mount | 🔐 |
| `FFLOCORE_VAULT_PREFIX` | `fflocore-tenants` | 路径前缀（实际 `<mount>/<prefix>/<org>`） | 🔐 |
| `FFLOCORE_BYOK_ENFORCE` | `false` | **fleet 级 BYOK 强制**（数据驻留口径）：置真后凡无「自备上游凭证」的 org 调用 → **403**（`byok_rejected`）；判定按 `resolve_own`（排除 `[__global__]` 共享层，PR#144）。按 vkey 归因不变 | 🔐 |
| `FFLOCORE_BYOK_OVERRIDES` | — | **per-org BYOK 覆盖 TOML**（v2，PR#145）：`[[byok_override]] org_id/mode(enforce\|exempt)`；不列入=继承 fleet 默认；superadmin 可热切（`PUT /admin/byok/{org}`） | 🔐 |

### A2.3 Admin / RBAC（见 A3）

| env | 默认 | 用途 |
|---|---|---|
| `FFLOCORE_ADMIN_TOKEN` | — | 旧版/superadmin 兼容；无显式 _SUPERADMIN 时映射 superadmin |
| `FFLOCORE_ADMIN_TOKEN_AUDITOR` | — | auditor 角色（看审计日志） |
| `FFLOCORE_ADMIN_TOKEN_FINANCE` | — | **财务角色**（看预算/用量/成本/对账；ADR 0014 D4，与审计互不包含） |
| `FFLOCORE_ADMIN_TOKEN_OPERATOR` | — | operator 角色（治理变更） |
| `FFLOCORE_ADMIN_TOKEN_SUPERADMIN` | — | superadmin 角色（GDPR 删除等强权） |
| `FFLOCORE_ADMIN_TOKEN_CONTENT_READ` | — | **留存内容读取 break-glass token**（ADR 0014 D-PRIV）：持它方可读留存内容（检索/读记录/回放）且强制落审计；**任何角色含 superadmin 无此 token 一律 403**。未配 → 内容读取对所有人 403 |
| `FFLOCORE_ADMIN_ACTOR` | `admin` | 落审计的 actor 列标识 |

> **所有 admin token（含 finance / content-read）全空 → 全部 `/admin/*` 返 403**（零信任默认关）。

> **凭证格式速查**（前缀仅供人眼辨用途，鉴权按 hash/精确匹配、不校验前缀——改前缀不影响旧凭证）：
> | 凭证 | 格式 | 用途 |
> |---|---|---|
> | 虚拟 Key（vkey） | `sk_…`（生成，secret key） | **调大模型**（推理）。「密钥管理」签发，1 把通吃四协议 |
> | 租户管理凭证 | `mk_…`（生成，management key） | **登录管理面 / 审批**（Owner、租户运维等）。「组织凭证」签发；ADR 0015 Step 2 |
> | 内容读取 break-glass | `crk_…`（**约定**，env 配置串非生成） | 读留存**内容**（检索/回放）。`FFLOCORE_ADMIN_TOKEN_CONTENT_READ`；正交于角色 |
>
> ⚠️ 三者**绝不可混用**：`sk_` 调模型、`mk_` 登录控制台、`crk_` 读内容。管理凭证刻意用 `mk_` 区别于 vkey 的 `sk_`（曾同走 `sk_` 易混）；content-read 是运维自设的 env 串，约定 `crk_` 前缀与管理密钥区分（系统不强制）。

### A2.4 治理（计量 / 预算 / 限流 / 告警）

| env | 用途 |
|---|---|
| `FFLOCORE_BUDGETS` | 分层预算 TOML；配了必须可解析（fail-fast） |
| `FFLOCORE_RATE_LIMITS` | per-VKey 限流 TOML；配了却缺 `FFLOCORE_REDIS_URL` → 启动 panic |
| `FFLOCORE_REDIS_URL` | Redis 连接串（限流滑窗 / 自适应限速学习态）；仅配限流或自适应时必填 |
| `FFLOCORE_ADAPTIVE_RATE_LIMIT` | `1`/`true` 开模型级自适应限速（ADR 0018 Layer C'：从上游 429 反馈 AIMD 自学习每模型许可速率、主动自限）；**默认关**；开了却缺 `FFLOCORE_REDIS_URL` → 启动 panic |
| `FFLOCORE_UPSTREAM_LIMITS` | 上游 provider **静态** RPM 额度 TOML（ADR 0018 Layer C''：照供应商刊例额度声明，如 `nvidia = 40`）；仓内样例 `config/upstream-limits.dev.toml`；配了必须可解析、且缺 `FFLOCORE_REDIS_URL` → 启动 panic |
| `FFLOCORE_NOTIFIERS` | 告警 webhook TOML（飞书/企微/钉钉）；未知 flavor fail-fast |

### A2.5 可观测

| env | 默认 | 用途 |
|---|---|---|
| `FFLOCORE_METRICS_ENABLED` | `true` | `/metrics` 暴露（主端口无鉴权）；仅 false/0/no/off 关（审计 F35：其余值仍开） |
| `FFLOCORE_OTLP_ENDPOINT` | — | OTLP collector gRPC 端点；不配不导出 |
| `FFLOCORE_OTLP_SAMPLE_RATIO` | `1.0` | parent-based 采样比例，clamp [0,1] |

**`/metrics` 网络边界（部署须确认）**：`/metrics` 与四协议 API/`/admin/*` **同在 9999 主端口、无鉴权**（A1.3：9999 是唯一对外口）。Prometheus 文本会暴露运营态势（请求/错误率、`budget_failopen`/`sink_failures`/`auth_enabled`/`reload_router_stale` 等）。生产二选一：① 用 Ingress/网络策略**只放内网/监控网段**抓 `/metrics`、对公网拒绝该路径；② 公网暴露面不需要指标时设 `FFLOCORE_METRICS_ENABLED=false` 关闭。指标标签均有界闭集、**不含**原文/租户高基数维（基数安全），泄漏面是态势而非数据。

**热重载半状态告警**：`POST /admin/reload` 先原子换内核、再重建路由器；二者是独立 ArcSwap，路由器重建失败仅 warn + 旧路由器续（fail-safe，坏 embedder 不挡内核热换）。后果「**新内核 + 旧路由器**」会**持续存在直到下次成功 reload**（路由按旧策略，可能与新内核模型集错配）。运维以 gauge **`fflocore_reload_router_stale == 1`** 告警；恢复路径=修好路由策略/embedder 后再跑 `POST /admin/reload` 或路由模式开关端点（成功重建即归 0）。

### A2.6 留存（CH + S3）

| env | 默认 | 用途 | 🔐 |
|---|---|---|---|
| `FFLOCORE_CLICKHOUSE_URL` | — | CH 连接串 `http://user:pass@host:8123/db`；配了即装留存（默认 metadata 档）；SecretValue 脱敏。**审计 R2 已修**：非本机 http 端点默认降级停用留存（防明文上网） | 🔐 |
| `FFLOCORE_S3_ENDPOINT` | — | full 档冷存端点 `http://host:9000`；需与 bucket/access/secret 四件全齐。**审计 R2 已修**：非本机 http 默认降级 metadata | 🔐 |
| `FFLOCORE_RETENTION_ALLOW_INSECURE_HTTP` | `false` | **审计 R2 已修**：非本机 http 留存端点默认降级停用（防 CH 凭证/留存内容明文上网、SigV4 重放）；置 `true` 才在可信内网（docker overlay）放行 http。turnkey 留存 overlay 须设此项 | 🔐 |
| `FFLOCORE_S3_BUCKET` / `_ACCESS_KEY` / `_SECRET_KEY` | — | S3 四件套（secret 经 SecretValue 脱敏）；缺任一 full 降级 metadata（仅 warn） | 🔐 |
| `FFLOCORE_S3_REGION` | `us-east-1` | MinIO/R2 任意值即可 | |
| `FFLOCORE_RETENTION_DEFAULT_TIER` | `metadata` | `off`\|`metadata`\|`full`；非法 boot fail-fast。**full 档要求该 org 生效 guardrail `pii_mode≠off`，否则 boot 拒启**（审计 F11 已修） | 🔐 |
| `FFLOCORE_RETENTION_TIERS` | — | per-org 档位覆盖 TOML | 🔐 |
| `FFLOCORE_P5_MINING_OPTIN` | — | per-org P5 挖掘 opt-in 授权 TOML（与留存档位解耦）；不设=全租户未 opt-in（export 端点 403） | 🔐 |

### A2.7 Guardrail / 路由 / 前端托管

| env | 默认 | 用途 |
|---|---|---|
| `FFLOCORE_GUARDRAIL_POLICIES` | — | guardrail 策略 TOML；配了必须可解析、非法 pii_mode/on_failure fail-fast；不设=不装链（审计 F8：默认 off） |
| `FFLOCORE_ROUTING_POLICIES` | — | L3 条件/语义路由 TOML（mode off\|shadow\|live）；含活跃语义档却无 embedder env → boot fail-fast；默认仍关 |
| `FFLOCORE_ROUTING_EMBEDDER_ENDPOINT` | — | 语义 embedder base（仅活跃 semantic 档需要） |
| `FFLOCORE_ROUTING_EMBEDDER_MODEL` | — | embedder model 名 |
| `FFLOCORE_ROUTING_EMBEDDER_KEY` | — | embedder API key（SecretValue 脱敏、烘焙 header；审计 F38） |
| `FFLOCORE_ROUTING_EMBEDDER_CACHE` | `1024` | embedding content-hash LRU 上限 |
| `FFLOCORE_WEBUI_DIR` | — | console `dist/` 路径（同源托管）；目录不存在仍启动但全 404 |
| `OPENAI_API_KEY` / `ANTHROPIC_API_KEY` / `DEEPSEEK_API_KEY` / … | — | 上游 provider 静态凭证（≥40 家矩阵 `api_key_env`，由 `distinct_provider_count_at_least_40` 测试守护）；由 TZ 内核作 `dynamic::` 缺失时回落读取，租户专属 key 注入后覆盖之 | 🔐 |

> **脱敏红线**：`vault_token`/`clickhouse_url`/`s3_secret_key`/`routing_embedder_key` 均 SecretValue 型，`GatewayConfig` 的 Debug dump 不泄明文（4 个回归测试钉死）；TOML 解析错误经 `redact_toml_error` 只回行:列、绝不回显含密钥的源行。
> **排除（非生产 env，勿写进运行配置）**：`FFLOCORE_TEST_*`（触库集成测试）、`FFLOCORE_LIVE_FEISHU_*`（live 烟测）、`DISCOVERY_KEY`（例程）、`FFLOCORE_CONSOLE_ROOT/_ASSET`（测试 fixture 文本，非 env）。

### A2.8 TOML 配置文件速查

| 文件（env 指向） | 关键键 |
|---|---|
| `<FFLOCORE_TENANT_CREDENTIALS>` | `[<org>] <slot>="<secret>"`；`[__global__]` 全局共享层；slot 须对齐 provider 的 `api_key_location=dynamic::<slot>` |
| `<FFLOCORE_BUDGETS>` | `[[budget]] org_id/scope_level(org\|team\|project\|virtual_key)/scope_id/amount/soft_threshold/hard_threshold/reset_window` |
| `<FFLOCORE_RATE_LIMITS>` | `[[rate_limit]] virtual_key_id/rpm/tpm` |
| `<FFLOCORE_NOTIFIERS>` | `[[notifier]] flavor(feishu\|wecom\|dingtalk)/url/secret/enabled` |
| `<FFLOCORE_RETENTION_TIERS>` | `[[retention_tier]] org_id/tier` |
| `<FFLOCORE_GUARDRAIL_POLICIES>` | `[[guardrail_policy]] org_id?/pii_mode(off\|redact\|mask\|hash\|reversible)/pii_categories/jailbreak/output_moderation/on_failure(redact_or_block\|block\|passthrough)` |
| `config/routing.toml`（`<FFLOCORE_ROUTING_POLICIES>`） | `[[routing_policy]] mode`；`[routing_policy.semantic] score_threshold`；`[[routing_policy.semantic.categories]] name/target_model/tier/utterances`；`[[conditional]] when` 谓词树 |
| `config/providers.toml` | provider 上游目录/能力矩阵（非密，只放 model 名/协议/能力/价键，**不放 key**） |

---

## A3 · RBAC 角色模型（admin_auth.rs / ADR 0009 → **0014**）

**能力表 + 公共只读基线**（ADR 0014：从 0009 单调阶梯演进，因财务与审计互不包含、内容读取须正交）。
授权 = 「presented 角色按 `required_access` 能力表是否授予本路由所需能力」（**非** `role ≥ 阈值`）。**fail-closed**：

- 未配**任何** admin token（含 finance / content-read）→ 全部 `/admin/*` 返 **403**（零信任默认关）。
- 配了但 `Authorization: Bearer <token>` 无/错 → **401**；token 有效但角色无所需能力 → **403**。
- token 用**手写常量时比较**（防 timing 预言机）；旧 `FFLOCORE_ADMIN_TOKEN` 映射 superadmin（向后兼容，除非显式设 `_SUPERADMIN`）。
- 解析出的角色注入 request extensions，handler 落审计时 actor 记为 `<FFLOCORE_ADMIN_ACTOR>:<role>`（问责到角色级）。
- 路由 → 所需能力的**单一策略真源** = `admin_auth::required_access(method, MatchedPath)`（纯函数、可单测、SOC2 可审）；未识别的 `/admin/*` 路由 fail-closed 默认仅超管可达。

| 角色 | env | 能做（能力） |
|---|---|---|
| **auditor** | `FFLOCORE_ADMIN_TOKEN_AUDITOR` | 看**审计日志**（谁干了什么）+ 低敏只读基线。**不看钱、不看内容** |
| **finance** | `FFLOCORE_ADMIN_TOKEN_FINANCE` | 看**钱**：预算/用量/成本/对账/调用明细 + 低敏只读基线。**不看审计日志、不看内容**（与审计互不包含，ADR 0014 D4） |
| **operator** | `FFLOCORE_ADMIN_TOKEN_OPERATOR` | 审计+财务+只读的超集 + 全部治理变更：建删租户、签发/停用 vkey、设预算、路由策略、provider 发现/重载、凭证设值、留存档位热切 |
| **superadmin** | `FFLOCORE_ADMIN_TOKEN_SUPERADMIN`（或旧 `FFLOCORE_ADMIN_TOKEN`） | 全部功能能力 + GDPR `DELETE /admin/retention/*`、BYOK 覆盖、挖掘 opt-in 强权 |
| **(break-glass)** | `FFLOCORE_ADMIN_TOKEN_CONTENT_READ` | **留存内容读取**（检索/读记录/回放）。**正交于角色阶梯**——非角色、不能做任何角色动作；持它放行内容读且强制落审计（actor=`<actor>:break-glass`） |

**低敏只读基线（ReadCatalog，所有角色可读）**：`/admin/models`、`/admin/live-models`、`/admin/orgs`、`/admin/retention-config`、`/admin/retention/{org}/{export,summary}`（财务也需 org 清单才能导航用量页）。

> ⚠️ **D-PRIV（ADR 0014）**：留存**内容**读取（`GET /admin/retention/{org}`、`/{trace}`、`/replay`）**不再是任何常驻角色（含 superadmin）的默认能力**——一律需持 `FFLOCORE_ADMIN_TOKEN_CONTENT_READ` break-glass token，否则 403。旧单 token 部署升级后：功能能力不变，但读内容须另配此 token（刻意的安全修复）。完整审批 + TTL + 自动回收随 Step 2（租户身份层）补。
> ⚠️ **审计 F45**：admin 授权按角色**不按 org**——任一 operator/superadmin token 可操作**所有**租户（`{org}` path param 不校验调用者是否有权）。归属轴（强制 org 谓词）是 ADR 0014 Step 2 的目标，Step 1 仅拆功能轴。

---

## A4 · Admin 端点全表（按 tier）

> 通用错误信封 `{"error":{"message,"type":"admin_error"}}`。**409** = 依赖未配（无 DATABASE_URL / 无 FFLOCORE_TZ_CONFIG / 无可写凭证后端——当「无数据/未配置」而非失败），**502** = 下游/解析/重建/写失败，**400** 校验，**404** 未找到，**201** 创建。所有 `/admin/*` 鉴权见 A3。

### A4.1 读侧（按能力：审计 / 财务 / 只读基线 / 内容 break-glass）

**审计能力（ReadAudit，角色 auditor/operator/superadmin）**

| 方法 路径 | 用途 |
|---|---|
| `GET /admin/audit/{org}` | append-only 审计日志（org 隔离，时间倒序）；?actor=&action=&target=&limit=（默认 100 max 1000）。**读本身不落审计** |

**财务能力（ReadFinance，角色 finance/operator/superadmin；ADR 0014 D4——审计角色读这些 → 403）**

| 方法 路径 | 用途 |
|---|---|
| `GET /admin/usage/{org}` | 用量 KPI 汇总 + 时序（账本）；?since=&until=(RFC3339)&model=&provider=&project=&vkey=&bucket=hour\|day |
| `GET /admin/logs/{org}` | 逐次调用明细下钻；?同上&limit=（clamp [1,1000]） |
| `GET /admin/cost/{org}` | 四维×币种成本归因（绝不跨币种相加）；?by=app\|team\|vkey\|model\|provider |
| `GET /admin/reconcile/{org}` | **F4.6 读侧对账**：账本已记 cost vs 当前价目录重算的差异报表（价目录漂移 / 历史计费偏差 / 漏价信号）；按币种入桶不跨币种相加 |
| `GET /admin/budgets/{org}` | 四层预算 + 窗口内实算已用（ADR 0014：从运维档移入财务档） |

**低敏只读基线（ReadCatalog，所有角色）**

| 方法 路径 | 用途 |
|---|---|
| `GET /admin/models` | 编译期内置 provider 矩阵目录（≥40 家）+ 能力 + 列表价（无 DB/网络） |
| `GET /admin/live-models` | 活配置实际可路由 model（`FFLOCORE_TZ_CONFIG [models.*]`）；base#variant 不单列成行，协议 token 折进 native_protocols、其独立 routing 链与 provider（含各自 api_key_slot）挂 native_variants |
| `GET /admin/orgs` | 列所有租户 org（id/name/created_at，供 console 多选） |
| `GET /admin/retention-config` | **B4a 留存设置只读内省**（全局视图，无 org）：默认档位 + per-org 覆盖 + 挖掘 opt-in + guardrail PII 状态；配置元数据读**不落审计** |
| `GET /admin/retention/{org}/summary` | **B3 聚合汇总**：totals + 三维分布（model/provider/tier）+ 时序桶（org 隔离，元数据非内容） |
| `GET /admin/retention/{org}/export` | P5.2a 知识抽取导出（指针式，无内容体）；额外加 per-org 挖掘 opt-in 闸（未 opt-in → 403 `mining_not_opted_in`） |

**留存内容读取（break-glass，ADR 0014 D-PRIV——须 `FFLOCORE_ADMIN_TOKEN_CONTENT_READ`，任何角色含 superadmin 无此 token → 403）**

| 方法 路径 | 用途 |
|---|---|
| `GET /admin/retention/{org}` | 留存元数据 keyset 分页检索（org 强制隔离）；**每次读强制审计**（actor=break-glass） |
| `GET /admin/retention/{org}/{trace}` | 单 trace 元数据（含 miss 也记） |
| `GET /admin/retention/{org}/{trace}/replay` | 回放 req/resp/thinking（脱敏内容 + 脱敏 banner）；**最敏感读，每次强制审计**（审计 F11：full 档无 guardrail 时 banner 可能误标已脱敏） |

### A4.2 Operator 级（治理变更）

**租户生命周期**（详见 A5）：
- `GET /admin/tenants/{org}` 读租户树（**绝不出 key_hash**）
- `POST /admin/tenants` 建 org（201）
- `POST /admin/tenants/{org}/teams` 建 team
- `POST /admin/tenants/{org}/teams/{team}/projects` 建 project
- `PUT /admin/tenants/{org}` ／ `.../teams/{team}` ／ `.../projects/{project}` 改 org/team/project **显示名**（slug/id 是归因键不可改，填错只能删重建）
- `POST /admin/tenants/{org}/vkeys` 签发 vkey（**明文仅返一次**）
- `PUT /admin/tenants/{org}/vkeys/{vkey}` 改 team/project/白名单
- `POST .../vkeys/{vkey}/disable` / `.../enable` 停用 / 启用

**预算 / 限流**（A6/A7）：
- `GET /admin/budgets/{org}` 读四层预算 + 窗口实际 spent（**读归财务档**，见 A4.1；operator 作为财务超集亦可读）
- `POST /admin/tenants/{org}/budgets` 幂等 upsert 一条预算（**写**仍属运维）
- `GET /admin/ratelimits/{org}` 列 per-VKey 限流规则 + 子系统健康（纯内存内省，不触 Redis）

**路由策略**（A8）：
- `GET /admin/routing/{org}` 读实时路由态（mode + 策略摘要，`{org}=default` 为默认行）
- `PUT /admin/routing/{org}` 切 mode off/shadow/live（外科手术改 TOML + 热重建 + 回滚 + 强制审计）
- `PUT /admin/routing/{org}/semantic/threshold` 设余弦阈值
- `PUT|DELETE /admin/routing/{org}/semantic/categories/{name}` upsert/删语义类别（拒删最后一个）
- `POST /admin/routing/{org}/conditional` 追加条件规则（when 谓词树）
- `PUT|DELETE /admin/routing/{org}/conditional/{idx}` 改/删第 idx 条

**留存档位热切**（B4b，运行时换策略 + 外科改 `FFLOCORE_RETENTION_TIERS` + 失败回滚 + 强制审计）：
- `PUT /admin/retention/{org}/tier` 热切某 org 留存档位（`off`/`metadata`/`full`；切 **full 须前置 PII guardrail 校验**，否则拒；全局 `default` 档是 env、运行期不可热切，handler 拒）

**Provider 发现 / 重载**：
- `POST /admin/providers` 发现向导（给 base_url 探活协议、出可合并 draft，**不改活配置**；审计 F31 SSRF）
- `POST /admin/providers/apply` 一键合并 draft + 热重载（重载失败自动回滚；审计 F32 SSRF）
- `POST /admin/providers/delete-batch` 批量删 model（一次热重载）
- `POST /admin/providers/remove-provider` 从所有 model 移除某 provider
- `DELETE /admin/providers/{alias}` 删单 model
- `PUT /admin/providers/{alias}/routing` 重排 provider failover 顺序（须为现序的排列）
- `POST /admin/reload` 热重载 L4 内核（fail-safe：重建失败旧内核继续服务；审计 F25 回显 build error）

**凭证**（A10）：
- `GET /admin/credentials` 列全局共享凭证 slot 名（**零明文**）+ 后端是否可写
- `PUT /admin/credentials` 设一条全局共享上游凭证（持久化 + 失效缓存即时生效；secret 绝不入日志/审计/响应）
- `DELETE /admin/credentials/{slot}` 删一条；`?cascade=true` **把引用该槽的 provider 从各模型摘掉**（摘完无 provider 可路由的模型才整个删；一次写 + 一次热重载，控制台「删除」按钮即走此路径）。不带 cascade 时该槽仍被模型引用 → 409 `credential_in_use`，`error.details` 给出受影响模型与其中会被删除的那批

### A4.3 Superadmin 级（GDPR 强权）

| 方法 路径 | 用途 |
|---|---|
| `DELETE /admin/retention/{org}` | 租户级被遗忘权级联删（CH 元数据 + S3 大对象）；?hard=true → `mutations_sync=2` 立即物理重写。**特权尝试总被审计**（即便未配） |
| `DELETE /admin/retention/{org}/{trace}` | 单 trace 级联删；trace 须带 org_id 做隔离 |
| `PUT /admin/retention/{org}/mining-optin` | **B4b 挖掘 opt-in 热切**（授权动作，§7.2 拍板升 superadmin）：外科改 `FFLOCORE_P5_MINING_OPTIN` + 运行时换授权 + 强制审计（与留存档位解耦） |
| `GET /admin/byok` ／ `PUT /admin/byok/{org}` | **BYOK v2 per-org 覆盖**（数据驻留强权）：GET 内省 fleet 默认 + 全部覆盖；PUT 热切某 org 的 `enforce`/`exempt`（外科改 `FFLOCORE_BYOK_OVERRIDES` + 换策略 + 审计） |

> 注：`GET` 与 `DELETE` 在 `/admin/retention/{org}` 和 `/{trace}` 是**同路径不同方法 + 不同门**（GET=内容 break-glass vs DELETE=superadmin）共存；静态段 `mining-optin`/`tier`/`export`/`summary` 与 `{trace}` param 经 matchit 静态优先共存。ADR 0014 起所有 `/admin/*` 收为单一子 Router + 单一 `admin_authz` 门，按 `MatchedPath` + 方法查 `required_access` 能力表分门。

---

## A5 · 租户生命周期

层级 **Org → Team → Project → VirtualKey**，行级隔离锚 `org_id`。典型流程（operator token）：

```bash
TOKEN=$FFLOCORE_ADMIN_TOKEN_OPERATOR; BASE=http://localhost:9999
# 1. 建 org
curl -X POST $BASE/admin/tenants -H "Authorization: Bearer $TOKEN" \
  -d '{"id":"acme","name":"Acme Inc"}'
# 2. 建 team / project
curl -X POST $BASE/admin/tenants/acme/teams -H "Authorization: Bearer $TOKEN" \
  -d '{"id":"eng","name":"Engineering"}'
curl -X POST $BASE/admin/tenants/acme/teams/eng/projects -H "Authorization: Bearer $TOKEN" \
  -d '{"id":"chatbot","name":"Chatbot"}'
# 3. 签发 vkey —— id 由服务端铸造（不透明 vk_+base62、不可自定义）；明文 secret 仅此一次返回，之后只能 disable+reissue
curl -X POST $BASE/admin/tenants/acme/vkeys -H "Authorization: Bearer $TOKEN" \
  -d '{"team_id":"eng","project_id":"chatbot","allowed_models":["gpt-4o","claude-3-5-sonnet"]}'
#   → {"id":"vk_<22位base62>","secret":"sk_xxxxxxxx...","note":"一次性明文"}
#     ↑ id 服务端铸造（业务语义在 team_id/project_id，绝不编进 id）；secret 立即交付给用户、勿留存
# 4. 停用泄漏 key（用步骤 3 返回的 id；⚠️审计 F2：缓存 TTL 内 ≤30s 仍生效）
curl -X POST $BASE/admin/tenants/acme/vkeys/vk_xxxxxxxx/disable -H "Authorization: Bearer $TOKEN"
```

**关键语义**：
- VKey 明文 = `sk_` + 32 随机字节（OS CSPRNG）；库里只存 SHA-256 `key_hash`。VKey **id** 另由服务端铸造为不透明 `vk_`+base62（无业务语义,归属在 team/project）。
- `allowed_models` **空 = 不限制**（放行全部活 model）；非空 = 精确白名单。⚠️审计 F13：白名单仅路由前校验。
- 改 vkey 白名单/停用有**至多一个鉴权缓存 TTL（≤30s）传播延迟**（审计 F2）。
- 跨租户层级（team 属别的 org）/重复 id → 409。

---

## A6 · 预算管理（四层）

四层 **Org→Team→Project→VKey**，读时按 **Asia/Shanghai 自然月窗口**从账本聚合已用 → 软阈幂等告警 / 硬阈 **402 入口前置闸**。币种用 Decimal（不丢精度）。

```bash
curl -X POST $BASE/admin/tenants/acme/budgets -H "Authorization: Bearer $TOKEN" -d '{
  "scope_level":"org", "scope_id":"acme",
  "amount":"1000.00", "soft_threshold":"0.8", "hard_threshold":"1.0",
  "reset_window":"monthly"
}'
curl $BASE/admin/budgets/acme -H "Authorization: Bearer $TOKEN"   # 读四层 + 窗口实际 spent
```

校验：`scope_level`/`reset_window`/currency；org 层 `scope_id` 须等于 path org（否则静默永不生效）；负阈值拒绝（DoS 守卫）。审计 **F9**（并发 check-then-act 越预算）**已闭**：进程内走同锁原子「判定+预留」，多副本路径于 **PR#161** 收进单条原子 Lua（check+reserve 一体、放行才 INCR，堵 GET→INCR 的 TOCTOU）；**F10**（未定价模型 NULL cost 绕预算）**已闭**：org 配了预算但 `(provider,model)` 无可计价信号 → `BlockUnpriced` fail-closed 拒绝（「绝不超收」不退化成「绝不计费」）。

**⚠️ fail-open 降级窗口（必须告警）**：预算闸读账本（PG）失败时 **fail-open 放行**（可用性优先），此刻该笔流量无预算硬闸保护。与鉴权热路径 30s 缓存联动后果最重——**PG 故障期内，缓存命中的 vkey 流量既无预算闸、又无账本行**（计量写同样失败），损失窗口 = 鉴权缓存 TTL（30s）。多副本分布式在途预留读 Redis 失败时同样 fail-open（pending=0，各副本同时降级时突发流量可放大 M 倍）。

→ 运维侧以指标 `fflocore_budget_failopen_total{reason=budget_read|redis_pending}` **速率 > 0** 告警（指示「预算闸正降级运行」）；`reason=budget_read` 同期通常伴随 `fflocore_sink_failures_total{sink=metering}` 上升（同一 PG 故障致计量写也失败）。可用性取舍可接受，但**不可静默**。

---

## A7 · 限流（RPM / TPM）

per-VKey，经 `FFLOCORE_RATE_LIMITS` TOML（需 `FFLOCORE_REDIS_URL`）。RPM = admission 原子硬闸；TPM = best-effort（事后回填）。超 → **429 + Retry-After**。

```toml
# rate-limits.toml
[[rate_limit]]
virtual_key_id = "vk-prod"
rpm = 60
tpm = 100000
```

```bash
curl $BASE/admin/ratelimits/acme -H "Authorization: Bearer $TOKEN"   # 读规则 + 健康（ok|degraded|disabled）
```

⚠️审计：F26（Redis 故障 fail-open 全失效）/ F27（TPM 并发可越限）。`/readyz` 的 `rate_limiter` 字段反映降级态。

**自适应限速（ADR 0018 Layer C'，可选、默认关）**：`FFLOCORE_ADAPTIVE_RATE_LIMIT=1`（需 `FFLOCORE_REDIS_URL`）开启后，网关从上游 429 反馈 **AIMD 自学习每个模型的许可速率**、在入口主动自限（保护上游账号池），运维**不填任何上游 RPM/TPM**。与 per-VKey 静态限流正交：粒度是**模型**（非 vkey、非单 key），超学习速率/退避窗 → **429 + Retry-After**。读学习态：`curl $BASE/admin/adaptive-rate -H "Authorization: Bearer $TOKEN"`（每模型 permit_rate/退避）。指标：`fflocore_adaptive_rate_throttled_total{reason}` / `_decrease_total` / `_probe_total`。fail-open（Redis 不可达即放行，`/readyz` 的 `adaptive_rate_limiter` 反映降级）。

**上游静态额度（ADR 0018 Layer C''，可选、默认关）**：`FFLOCORE_UPSTREAM_LIMITS=config/upstream-limits.dev.toml`（需 `FFLOCORE_REDIS_URL`）。与上面的自适应闸互补——**额度已知就别靠学**：AIMD 起始乐观，必须先挨一次上游 429 才降；供应商文档白纸黑字写着的额度（NVIDIA NIM 免费档 = **40 rpm/key**）直接声明进来，第一发就不超。文件形态：

```toml
[[upstream_rate_limit]]
provider = "nvidia"   # providers 配置里的 provider 键
rpm = 40              # 该 provider 每把 API key 的每分钟请求上限
```

粒度 = **凭证池 × provider × 凭证槽**三维：上游额度按**账号**计，故 ① per-org BYOK 下各租户自带的 key 各有一份额度（凭证池维，同自适应闸的 `scope`：解析出凭证 → org 池，回落共享 env key → `__shared__` 池）；② 轮换池里 N 把 key 各自独立一个桶（≈ N×rpm 容量）——**要提容量就往轮换池加 key**，这里的数字是上游的事实、不是旋钮。

provider 归属口径同 served_by 归因（单 provider 模型确定归因 / 多 provider 链取链首推断）；归不出 provider 或该 provider 未列入配置 → 零开销放行、不触 Redis。超额 → **429 + Retry-After**（客户端文案 `rate limit exceeded for upstream_rpm`）。**闸序**：排在自适应闸**之后**——两闸都只在放行时计数，先跑的会被后跑者的拒绝污染，而静态桶（40）被污染的后果远重于自适应桶（起始 6000）。已知不精确：链首非本 provider、但在 TZ 侧 failover 落到本 provider 的流量不计入（闸偏松，真额度耗尽仍由上游 429 兜底）。改额度需重启（不走热重载）。

指标：`fflocore_upstream_rpm_throttled_total{provider}`。fail-open（Redis 不可达即放行）。`/readyz` 的 `upstream_rate_limiter`：`disabled`=未配 / `ok` / `degraded: redis unreachable`——**后者同时覆盖「运行期 Redis 抖动」与「配了却因启动期 Redis 不可达根本没装起来」**，后一种不会自愈（须修 Redis 后重启），故绝不报成 `disabled`。

---

## A8 · 路由策略管理（off / shadow / live）

L3 实时降本路由经 `FFLOCORE_ROUTING_POLICIES` TOML。**默认仍关**（配了才激活）；语义档须 embedder（boot fail-fast）。三态：`off`（不路由）/`shadow`（影子记录但不改服务响应）/`live`（真改写）。**建议先 shadow 观测 `/metrics` 路由置信度，再切 live**。

```bash
# 读态
curl $BASE/admin/routing/acme -H "Authorization: Bearer $TOKEN"
# 切 mode（外科手术改 TOML + 热重建 + 回滚 + 强制审计）
curl -X PUT $BASE/admin/routing/acme -H "Authorization: Bearer $TOKEN" -d '{"mode":"shadow"}'
# 语义阈值 / 类别 / 条件规则
curl -X PUT $BASE/admin/routing/acme/semantic/threshold -H "Authorization: Bearer $TOKEN" -d '{"score_threshold":0.82}'
curl -X POST $BASE/admin/routing/acme/conditional -H "Authorization: Bearer $TOKEN" \
  -d '{"name":"cheap-for-short","target_model":"gpt-4o-mini","when":{"$and":[{"field":"...","op":"...","value":"..."}]}}'
```

---

## A9 · 留存与 GDPR

三档 per-tenant：`off`（不留）/`metadata`（只 CH 元数据）/`full`（+ S3 req/resp/thinking 大对象）。全局默认 `FFLOCORE_RETENTION_DEFAULT_TIER`，per-org 覆盖 `FFLOCORE_RETENTION_TIERS`，**运行期可热切**：`PUT /admin/retention/{org}/tier`（B4b，operator）切档位、`PUT /admin/retention/{org}/mining-optin`（superadmin）切挖掘授权，只读内省见 `GET /admin/retention-config`。full 缺 S3 配置/抖动 → **降级真实 metadata 写**（绝不声称 full 却无对象）。S3 key 布局 `<org>/<date>/<trace>/…` 的 `<trace>` 段经净化（仅 `[A-Za-z0-9_-]`，PR#161）——客户端 `x-request-id` 即便含 `../`、`/` 也逃不出 `{org}/` 前缀（守租户隔离 + GDPR 按租户删一致）。

**full 档 × PII guardrail 强约束（审计 F11 已修）**：任一 org 解析为 full 档而其生效 guardrail `pii_mode=off`（或根本未配 `FFLOCORE_GUARDRAIL_POLICIES`）→ **boot 拒启**并点名违规 org（越狱/输出审核不算 PII 兜底）。行级持久化真实 `redacted_at_capture`，replay 横幅据实标注——增列前的旧行一律按「未脱敏」对待（fail-closed 不高估）。

⚠️**上线必读**：审计 F29（passthrough 流量静默不留存）/ F42（TTL 硬编码 90 天全局，S3 须外置 lifecycle）。

**GDPR 被遗忘权**（superadmin）：

```bash
SU=$FFLOCORE_ADMIN_TOKEN_SUPERADMIN
# 租户级级联删（CH + S3），?hard=true 立即物理重写
curl -X DELETE "$BASE/admin/retention/acme?hard=true" -H "Authorization: Bearer $SU"
# 单 trace 级
curl -X DELETE "$BASE/admin/retention/acme/<trace_id>" -H "Authorization: Bearer $SU"
```

删除序 S3→CH（`?` 短路保 CH 索引可重试），特权尝试总被审计（即便 CH 未配也留痕）。

---

## A10 · 凭证管理（全局共享上游 key）

网关可持一把上游 key 给全体租户用、按 vkey 归因用量（file 后端可写）。secret 绝不入日志/审计/响应；config 文件保持无明文。

```bash
# 列 slot 名（零明文）
curl $BASE/admin/credentials -H "Authorization: Bearer $TOKEN"
# 设一条（slot 须对齐 provider 的 api_key_location=dynamic::<slot>，[a-z0-9_]）
curl -X PUT $BASE/admin/credentials -H "Authorization: Bearer $TOKEN" \
  -d '{"slot":"openai_api_key","secret":"sk-..."}'
curl -X DELETE $BASE/admin/credentials/openai_api_key -H "Authorization: Bearer $TOKEN"
```

租户专属 key（`FFLOCORE_TENANT_CREDENTIALS` 的 `[<org>]` 表）覆盖 `[__global__]` 同名 slot。⚠️审计 F44（file 后端明文落盘，生产推荐 Vault 后端）。

## A10b · per-org 上游凭证（Owner 自助 + 平台运维代配，阶段三 3b，PR #216）

把全局 `/admin/credentials` 的「平台代租户配」能力下放到 per-org 端点，租户 Owner 可自管本 org 的上游 API Key（治「客户公司想自带 deepseek/openai key 但只能找平台运维代改」流程断点）。能力门 = `Operate ⊕ ManageOrgCredentials`（OR），route_scope = `TenantScoped`（Owner 经 org 谓词限本 org F45，平台超管跨租户不变）。

```bash
# 列某 org 自有 slot 名（只名不值）
curl $BASE/admin/tenants/$ORG/credentials -H "Authorization: Bearer $TOKEN"
# 设一条（slot 须对齐 provider 的 api_key_location=dynamic::<slot>，[a-z0-9_]）
curl -X PUT $BASE/admin/tenants/$ORG/credentials -H "Authorization: Bearer $TOKEN" \
  -d '{"slot":"deepseek_api_key","secret":"sk-..."}'
curl -X DELETE $BASE/admin/tenants/$ORG/credentials/deepseek_api_key \
  -H "Authorization: Bearer $TOKEN"
```

**Owner 防纵深**：Owner token 只能写 `*_api_key` / `*_api_base` 类的 slot（防注入任意 key-value 污染凭证 map）；平台凭证（Operator/超管）不受此约束，可写任意 slot。生产上推荐 Vault 后端避免明文落盘（F44）。

**3a per-org base_url 暂不做**（TZ vendored 代码不入仓，改 TZ 走 upstream PR 单独排期）。当前用平台级 base_url + per-org key 即可覆盖大多数 BYOK 场景（客户公司主要想换 key、不想换 endpoint）。

前端：tenant Owner 登录后侧栏「BYOK 设置」可见、org 自动锁本组织、凭证槽下拉提示常用 8 个 LLM provider（openai/anthropic/deepseek/groq/mistral/xai/together/fireworks）+ 4 个 genmedia 既有（gemini/seedance/veo/mimo）。

---

## A11 · 可观测

- **`/metrics`**（Prometheus，主端口、**无鉴权**——审计 F17/F37：标签全有界闭集无 PII，但建议反代/网络层限制）。有用指标族：`fflocore_auth_failures_total{reason}`、`fflocore_upstream_cache_{input,read,write}_tokens_total{slot}`（**按轮换槽**的上游缓存三量：`rate(read)/rate(input)` 即该槽缓存命中占比；`write` 高而 `read` 低 = 缓存在 A 槽写下、请求轮到了 B 槽；P0-1/⑥ 会话粘性上线后，**带会话 id 的请求按会话钉成员**，这类「自己写自己读不到」的模式应只在**无会话 id 的请求**或成员表变动后短暂出现）、`slot` 为 `BASE_SLOT` 表示无轮换/混链多池）、`fflocore_budget_blocks_total`、`fflocore_budget_failopen_total{reason}`、`fflocore_sink_failures_total{sink,reason}`、`fflocore_lossy_extensions_total{node,reason}`、`fflocore_ingress_lossy_total{kind,reason}`、`fflocore_guardrail_{hits,blocks,failopen,handle_leak}_total`、`fflocore_routing_{decisions_total,confidence,reroute_total,fallback_total}`、`fflocore_upstream_model_swapped_total{outcome}`（`swapped`=上游自称的模型与请求不符、疑被中转站静默换模型；`unavailable`=未拿到上游原始响应故无从判断，**不是「没换」**——该占比高说明这条链没被覆盖。两个 label 都只统计**预期侧已知**的请求：`Route::Function` 等本就无从比对的请求一概不记，故分母不是全量请求）、`fflocore_upstream_400_reasons_total{reason}`（上游 **400** 尝试的原因分类，闭集 `safety`/`rate_limit`/`context_length`/`thinking_param`/`invalid_generic`/`other`；分母是 `fflocore_upstream_failed_attempts_total{code="400"}`。只分类、不重试。**`other` 里出现什么，就是「值不值得做参数级重试」的全部证据来源**——拿它去 TZ 错误日志取原文，有字段名才谈得上加一类；一直只是无字段信息的措辞，就说明不值得做）、`fflocore_reload_router_stale`、`fflocore_native_price_stale`、`fflocore_credential_{backend_failures_total,byok_rejected_total,fallback_total}`、`fflocore_cache_invalidation_*`（多副本鉴权缓存失效广播）、`fflocore_dependency_up`、`fflocore_auth_enabled`。
- **OTLP tracing**：设 `FFLOCORE_OTLP_ENDPOINT` 开启（默认关）；inference/authorize span 带租户属性、续上游 W3C traceparent。
- **探针**：`/healthz`（liveness）；`/readyz`（readiness，含 L4 内核 + 限流器状态，body 反映 degraded）。

## A12 · 安全加固清单（上线前）

1. **必设 `DATABASE_URL`**（否则零鉴权开放中继，审计 R1）。
2. **CH/S3 留存用 https**（审计 R2 已修：非本机 http 端点默认降级停用留存，须显式 `FFLOCORE_RETENTION_ALLOW_INSECURE_HTTP=true` 才在可信内网放行 http）。
3. **确认镜像构建的是 console/**（审计 R3 已修：Dockerfile 构建 `console/`；废弃 `webui/` 已删除）。
4. **切 Vault 后端**（`FFLOCORE_SECRETS_BACKEND=vault`），独立 init/unseal/policy。
5. **前置 TLS 反代**（网关只服务明文 HTTP）+ 限制 `/metrics` 外部访问。
6. **admin token 经编排 secret**，用角色分级（auditor/operator/superadmin），强随机。
7. **强 URL-safe `POSTGRES_PASSWORD`**（`openssl rand -hex 32`）。
8. **镜像按 digest pin + cosign 验签**。
9. CI 接 `cargo deny check advisories`（审计 R5）。
10. **限制网关出站 egress**（审计 MED #7）：到上游 `api_base` 的出站经 TZ 内部 HTTP 客户端、**会跟随重定向且代码层无法关闭**（详见 `fflocore-kernel::TensorZeroKernel::embedded` 注释）——须在网络层禁止出站到云元数据 `169.254.169.254`（含 IPv6 `fd00:ec2::254`）与 RFC1918 私网（放行 PG/Redis/CH/S3 等本集群依赖与公网 provider 端点），云侧启用 IMDSv2。详见 [`deployment.md`](deployment.md) §6。

完整 45 项发现见 [`security-risk-audit-2026-06-10.md`](security-risk-audit-2026-06-10.md)；后续增量见 [`codebase-analysis-2026-06-11.md`](codebase-analysis-2026-06-11.md)。

---

# 第 B 部分 · 用户手册（API 消费者视角）

面向「拿到一把 VirtualKey 的开发者」。网关是 OpenAI/Anthropic/Gemini 兼容的多协议代理：用你已有的 SDK，把 base URL 指向网关、API key 换成发给你的 VirtualKey 即可。

## B1 · 鉴权

VirtualKey 形如 `sk_xxxxxxxx…`。按你用的协议放进对应头（一把 key 通吃四协议）：

| 协议入口 | 鉴权头 |
|---|---|
| OpenAI Chat/Responses | `Authorization: Bearer sk_...` |
| Anthropic Messages | `x-api-key: sk_...` |
| Gemini generateContent | `x-goog-api-key: sk_...` |
| `GET /v1/models` | 任一头皆可（先命中者胜） |

**鉴权结果**：缺/无效 key → **401**；key 被停用 → **403**；请求的 model 不在你的 `allowed_models` 白名单 → **403**；鉴权后端故障 → **503**。
> 若网关运行在 passthrough 模式（运营方未配租户库），则不校验 key——但这是 dev/骨架，生产应始终要求 key（见管理员手册 A2.2）。

## B2 · 四协议入口 + curl 示例

设 `BASE=http://your-gateway:9999`、`VK=sk_your_virtual_key`。

### B2.1 OpenAI Chat Completions（基准）

```bash
curl $BASE/v1/chat/completions \
  -H "Authorization: Bearer $VK" -H "Content-Type: application/json" \
  -d '{"model":"gpt-4o","messages":[{"role":"user","content":"你好"}]}'
```
返回标准 `chat.completion`，`model` 字段回显你请求的名字。非流式响应带 `x-fflocore-selected-model` / `-route-kind` / `-route-outcome` 等路由头（若运营方开了 L3 路由，可见实际选中的 model）。

### B2.2 OpenAI Responses API

```bash
curl $BASE/v1/responses \
  -H "Authorization: Bearer $VK" -H "Content-Type: application/json" \
  -d '{"model":"gpt-4o","input":"用一句话解释 Rust 的所有权"}'
```

### B2.3 Anthropic Messages

```bash
curl $BASE/v1/messages \
  -H "x-api-key: $VK" -H "content-type: application/json" \
  -d '{"model":"claude-3-5-sonnet","max_tokens":1024,"messages":[{"role":"user","content":"hi"}]}'
```
若活配置有 `model#anthropic` 原生变体，直打原生 `/anthropic`（出站 `x-api-key`）；否则回落 chat 翻译。

### B2.4 Google Gemini generateContent

model 在 **URL path**（非 body），action 决定流式：

```bash
# 非流式
curl "$BASE/v1beta/models/gemini-1.5-pro:generateContent" \
  -H "x-goog-api-key: $VK" -H "Content-Type: application/json" \
  -d '{"contents":[{"parts":[{"text":"你好"}]}]}'
# 流式（SSE）
curl "$BASE/v1beta/models/gemini-1.5-pro:streamGenerateContent?alt=sse" \
  -H "x-goog-api-key: $VK" -d '{"contents":[{"parts":[{"text":"讲个笑话"}]}]}'
```

### B2.5 列可用模型 `GET /v1/models`

```bash
curl $BASE/v1/models -H "Authorization: Bearer $VK"
# → {"object":"list","data":[{"id":"gpt-4o","object":"model","owned_by":"<主 provider>",
#     "context_window":…,"max_output_tokens":…,
#     "reasoning":true,"supported_reasoning_levels":[{"effort":"low"},…]},…]}
```
只返回**你这把 key 能调的** model（按 `allowed_models` 过滤；空白名单=全部活 model）；内部 `#` 变体名被剔除（你只看基名）。

`owned_by` = 该别名的主 provider（`routing` 首选命中者；解析不出才回落常量 `fflocore`）。
能力字段（`context_window` / `max_output_tokens` / `reasoning` / `supported_reasoning_levels` /
`vision` / `input_modalities`）**解析到才出现**：缺字段表示「不知道」，**不是**「不支持」——客户端请保留
自身默认值，别把缺失当否定。
`supported_reasoning_levels` 是该别名**整条 failover 链**都能接受的档位交集；链上任一腿值域未知时整项不出现。
`vision` 只在**明确**支持图片输入时为 `true`——**不出现 ≠ 不支持**（种子、override、名字启发式都可能没结论，
那时我们只知道「不知道」）；`input_modalities` 是该别名的输入模态清单（`text` / `image` / …），仅在非空时出现。

**单模型查询**：`GET /v1/models/{id}` 回单个模型对象，字段与列表里的元素**逐字段相同**。
取不到一律 **404 + `not_found_error`**，且**不区分**「不存在」与「不在这把 key 的白名单里」——
后者若单独回 403 就等于告诉调用方「这个模型存在、只是你没权限」。

**免前缀裸路径**：本网关同时挂 `/v1/*` 与其裸别名（`/chat/completions`、`/responses`、`/messages`、
`/messages/count_tokens`、`/models`、`/models/{id}`），给把 `base_url` 配成不带 `/v1` 的客户端用。
**纯路径别名**：同 handler、同鉴权、同语义——不存在「换条路径换了行为」这回事。

**`GET /api/hello`**：桌面客户端把本网关配成「第三方网关」前的存在性探针，回 `{"name":"fflocore","version":"…"}`。
这是**未鉴权**端点，故**只有**这两个字段——不回 provider / 模型 / 租户 / 任何配置情报。

### B2.6 Anthropic Token 计数 `POST /v1/messages/count_tokens`

预飞估算入参 token 数，**纯本地估算、不打上游、不计费**（CN anthropic 兼容上游普遍无此端点、透传不可靠）；vkey 鉴权 + 白名单校验同 messages。

```bash
curl $BASE/v1/messages/count_tokens \
  -H "x-api-key: $VK" -H "content-type: application/json" \
  -d '{"model":"claude-3-5-sonnet","messages":[{"role":"user","content":"hi"}]}'
# → {"input_tokens": N}
```

### B2.7 沙箱越权审计摄取 `POST /v1/audit/sandbox`（harness 集成，如工肆 FFLOWork）

供上层 harness（FFLOWork）转发「沙箱拒绝」事件落 append-only 审计（ADR 0004）：**vkey 鉴权**（**非 admin 平面**——客户端只持 vkey）、org 由 vkey 服务端推导、per-vkey RPM 限流、客户端字符串封顶；无租户库 / 无审计 sink 时 **fail-open 返 202**（不阻断上层）。

## B3 · 流式（SSE）vs 非流式

- OpenAI/Anthropic：body 加 `"stream": true`。
- Gemini：用 `:streamGenerateContent?alt=sse` action。

流式返回 `text/event-stream`：OpenAI 为 `data: {chunk}` + `data: [DONE]`；Anthropic 为事件类型化帧（`message_start`…`message_stop`）；Gemini 为 SSE 帧。
> ⚠️**计费注意**（审计 F28）：当前实现下流式中途断连可能导致用量不被计入——但请勿依赖此「逃逸」，运营方可能修复并对未计断流计数限制。

## B4 · 错误码语义（客户端必读）

错误信封随协议而异，但 HTTP 状态码语义统一：

| 状态 | 含义 | 客户端应对 |
|---|---|---|
| **400** | 请求体非法 / 缺 model / **guardrail 拦截**（`content_policy_violation`） | 修请求；若被 guardrail 拦说明内容触发了 PII/越狱/审核策略 |
| **401** | 鉴权失败（缺/无效 VirtualKey） | 检查 key 与鉴权头 |
| **403** | key 被停用，或 model 不在你的白名单 | 联系管理员 |
| **402** | 预算超限（org/team/project/vkey 任一层硬阈） | 等窗口重置或联系管理员提额 |
| **429** | 限流（RPM/TPM 超） | 读 **`Retry-After`** 头退避重试（四协议都保留此头） |
| **404** | 路径/action 错误（Gemini path 非法等） | 检查 URL |
| **408** | 上游推理超时 | 重试 / 换更快 model |
| **502** | 内核/上游错误（已脱敏，不泄内部细节） | 重试 / 联系管理员 |
| **503** | 内核未就绪 / 鉴权后端 / 凭证后端不可用 | 退避重试 |
| **500** | 内部错误 | 联系管理员 |

各协议错误信封：
- OpenAI：`{"error":{"message","type"}}`（type 如 `invalid_request_error`/`authentication_error`/`permission_error`/`rate_limit_error`）
- Anthropic：`{"type":"error","error":{"type","message"}}`
- Gemini：`{"error":{"code","message","status"}}`（status 为 google.rpc.Code，如 `RESOURCE_EXHAUSTED`/`PERMISSION_DENIED`）

> 错误响应**不泄露**内部细节（provider 名/endpoint/SQL/栈）——网关统一脱敏为分类安全消息。

## B5 · 模型白名单行为

- 你的 VirtualKey 可能被限定 `allowed_models`。请求白名单外的 model → **403 permission_error**。
- 用 `GET /v1/models` 查你实际能调哪些。
- 空白名单 = 不限制（可调任意活 model）。
- 运营方若开了 L3 智能路由，你请求的 model 可能被路由到等价/更省的 effective model（响应头 `x-fflocore-selected-model` 可见）。

## B6 · Guardrail 对你内容的影响

运营方可能对你的 org 配了内容安全策略，这会**改写或拦截**你的内容（对你透明）：

- **PII 脱敏**（`pii_mode=redact/mask/hash/reversible`）：请求里的 email/电话/卡号/身份证/IP/api-key 等可能在转发上游前被脱敏；`reversible` 模式下响应回到你手里时会还原。**留存库永远存脱敏后的版本**。
- **越狱检测**（`jailbreak`）：命中保守 regex 的提示 → **400 拦截**。
- **输出审核**（`output_moderation`）：模型输出命中策略 → 拦截（流式下注入 `content_policy_violation` error frame 并杀流）。

> 检测覆盖是保守的、有边界（审计 F22：如无 IPv6、仅 CN 手机/身份证、ASCII-only email）——不要把它当作万能脱敏；敏感数据仍应在客户端侧自行最小化。

---

> 本说明书基于代码抽取（`app.rs` 路由表 + `lib.rs` 配置 + `ingress.rs`/`admin.rs` handler）。如发现与实际行为不符，以代码为准并反馈。安全相关行为请同读 [`security-risk-audit-2026-06-10.md`](security-risk-audit-2026-06-10.md)。
