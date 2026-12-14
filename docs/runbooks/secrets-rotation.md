# Runbook：凭证管理与轮换（secret-mount + admin token 轮换 SOP）

> 适用：任何携带真实凭证的部署（本机二进制 / docker-compose / K8s）。
> 关联：审计报告 P0-1（明文凭证迁出 `.env`）、P0-2（token 轮换依赖重启 = 文档化决策）、ADR 0009/0014（per-role admin token）、ADR 0015（两层凭证）、`crates/fflocore-secrets`（per-org BYOK 后端）。
> 出发点：开发机 `.env` 里裸驻三档 admin token + PG 口令 + S3 secret 是最高权限凭证「裸奔」面。本 runbook 给出**两条迁出明文的注入路径**与**轮换流程**。

## 1. 敏感凭证清单（哪些 env 是真凭证）

下列 env **持有真实凭证**，不应以明文长期驻留 `.env` / 进程 environ（`/proc/<pid>/environ` 在同机可读）：

| env | 内容 | 备注 |
|---|---|---|
| `FFLOCORE_ADMIN_TOKEN_SUPERADMIN` | 平台超管 bearer（跨租户最高权限） | 旧 `FFLOCORE_ADMIN_TOKEN` 无显式 superadmin 时回退为它 |
| `FFLOCORE_ADMIN_TOKEN_OPERATOR` | 平台运维 bearer | RBAC 能力子集 |
| `FFLOCORE_ADMIN_TOKEN_AUDITOR` | 平台审计 bearer（只读） | |
| `DATABASE_URL` | Postgres 连接串（含口令） | 租户库；无此则 fail-closed 拒启动（除非 `FFLOCORE_ALLOW_ANONYMOUS`） |
| `FFLOCORE_REDIS_URL` | Redis 连接串（可含口令） | 限流 / 跨副本缓存 |
| `FFLOCORE_CLICKHOUSE_URL` | ClickHouse 连接串（含凭证） | 内容留存 |
| `FFLOCORE_S3_ACCESS_KEY` / `FFLOCORE_S3_SECRET_KEY` | 对象存储凭证 | full 档大对象冷存 |
| `FFLOCORE_VAULT_TOKEN` | Vault 访问令牌 | `secrets_backend=vault` 时 |
| `FFLOCORE_ROUTING_EMBEDDER_KEY` | embedder 端点鉴权 | 语义路由 |
| `FFLOCORE_GENMEDIA_{GEMINI,SEEDANCE,VEO,MIMO}_API_KEY` | 平台级生成类上游 key | per-org BYOK 经凭证文件覆盖 |

> per-org 租户凭证（BYOK provider key）与 tenant 凭证文件（`FFLOCORE_TENANT_CREDENTIALS` 指向的 TOML、`providers.toml`）**本就是文件**，直接以只读 secret 卷挂载即可，不在本节标量 env 范围内。

## 2. 迁出明文：两条注入路径

### 2a. secret-mount —— `<KEY>_FILE` 约定（推荐，本机 / docker-compose / 任意运行时）

第 1 节**每个** env 都支持 `<KEY>_FILE` 间接：设 `<KEY>_FILE=/path/to/secret` 则网关 boot 期**读该文件内容**（`.trim()` 去尾换行），不再读 `<KEY>` 明文。明文凭证只落到只读文件，不进 `.env` / 不进进程 environ。

实现：`crates/fflocore-config/src/lib.rs` 的 `env_opt_or_file` / `env_secret`（凭证字段共用）。语义：

- `<KEY>_FILE` 未设 → 回退读 `<KEY>` 明文（**向后兼容**，旧部署零改动）。
- `<KEY>_FILE` 设了但文件读不到（路径错 / 权限）→ **boot fail-fast panic**（绝不静默回退明文或当未配，以免凭证「悄悄消失」误滑入 fail-closed / 匿名态）。panic 文案只含路径与 io 错误，不含凭证值。
- 文件内容 `.trim()` 后为空 → 视作未配（同空 env 语义）。

docker-compose 示例（凭证经 `secrets:` → `/run/secrets/`，明文不进 compose env）：

```yaml
services:
  fflocore:
    image: fflocore:latest
    environment:
      FFLOCORE_ADMIN_TOKEN_SUPERADMIN_FILE: /run/secrets/admin_superadmin
      DATABASE_URL_FILE: /run/secrets/database_url
      FFLOCORE_S3_SECRET_KEY_FILE: /run/secrets/s3_secret_key
    secrets: [admin_superadmin, database_url, s3_secret_key]
secrets:
  admin_superadmin: { file: ./secrets/admin_superadmin }   # 文件 0600，不入 git
  database_url:      { file: ./secrets/database_url }
  s3_secret_key:     { file: ./secrets/s3_secret_key }
```

K8s 也可用同法（Secret → `volumeMounts` 文件 + `*_FILE` 指向挂载路径），但更常用 2b。

### 2b. K8s —— 既有 Secret 注入 env（Helm chart 已支持）

`deploy/helm/fflocore` 已有 secret 注入位，**不在 chart 内造凭证明文**：

- `extraSecretEnv` —— 进 chart 自建 Secret 的密 env（如 `FFLOCORE_CLICKHOUSE_URL` / `FFLOCORE_S3_SECRET_KEY` / `FFLOCORE_VAULT_TOKEN`）。
- `existingSecret` / `extraVolumes` + `extraVolumeMounts` —— 引用集群既有 Secret（推荐：凭证由外部 secret 管控器如 External Secrets / Vault Agent 注入），可配合 2a 的 `*_FILE` 走文件挂载。

### 2c. per-org BYOK → Vault（已就绪，仅限租户凭证）

`FFLOCORE_SECRETS_BACKEND=vault` + `FFLOCORE_VAULT_ADDR` / `FFLOCORE_VAULT_TOKEN` 启用 `VaultBackend`（`crates/fflocore-secrets/src/vault.rs`，KV v2 + org slug 校验防路径注入）。

> ⚠️ 边界：Vault 后端是 **per-org `resolve(org)` 形状**，服务于**租户 BYOK provider key**——**不**覆盖平台级 admin token。平台 admin token 的明文迁出走 2a（`*_FILE`）或 2b（既有 Secret env）。

## 3. admin token 轮换 SOP

### 3a. 关键约束：平台 admin token 轮换 = 计划内重启（P0-2 决策）

平台 admin token（`AdminTokens::from_config`）在 **boot 期一次性读入内存**（`GatewayConfig::from_env` → bootstrap），**无运行期重读 / 热失效路径**。这是**有意的安全取舍**：admin token 是鉴权配置，运行期可改会扩大攻击面（运行态可篡改鉴权）。审计 P0-2 结论 = **保留现状、文档化**，即本节。

→ **改 admin token 必须重启网关方生效**；重启前旧 token 仍有效。

对比：**租户 DB 凭证**有运行期失效（鉴权缓存 moka TTL 默认 30s + admin 写操作触发 `invalidate_all()` 跨副本广播），撤销延迟 ≤ TTL；平台 env token 无此机制。

### 3b. 轮换流程（零停机重叠窗口）

利用 per-role 多 token + 重启，做无中断轮换：

1. **签发新 token**：生成高熵新值（如 `openssl rand -hex 32`），写入新 secret 文件 / 更新既有 Secret（**勿**删旧值——下一步要重叠）。
2. **滚动重启**（多副本）：逐副本重启加载新 token。重启期间持旧 token 的客户端仍可用旧值打到未重启副本——重叠窗口无中断。单副本则为短暂计划内重启。
3. **切换调用方**：把所有 admin 调用方（控制台 / 脚本 / CI）切到新 token。
4. **作废旧 token**：确认无调用方用旧值后，从 secret 源移除旧 token，再滚动重启一轮 → 旧 token 彻底失效。
5. **审计核对**：经审计日志确认轮换前后无异常 admin 动作（审计 append-only，触发器强锁）。

### 3c. 泄漏应急（怀疑 token 已泄）

1. **立即**生成新 token 覆盖 secret 源 + 滚动重启（跳过重叠，优先止血——会短暂中断持旧 token 的调用方）。
2. 查审计日志（`audit_*`）核对泄漏窗口内的 admin 动作，评估是否有越权写配置 / 签发凭证。
3. 若疑似平台超管泄漏：连带轮换下游凭证（DB / S3 / Vault token），并复核 break-glass 审批记录（平台读租户内容走每次审批动态铸短命 `bgk_` key，见 ADR 0015）。

## 4. 数据库 / 对象存储 / 其他凭证轮换

- **`DATABASE_URL` / `FFLOCORE_REDIS_URL` / `FFLOCORE_CLICKHOUSE_URL`**：改连接串（含口令）后**需重启**（boot 期建连接池）。先在 PG/CH/Redis 侧加新凭证 → 改 secret → 重启 → 撤旧凭证。
- **`FFLOCORE_S3_*` / `FFLOCORE_VAULT_TOKEN` / `FFLOCORE_ROUTING_EMBEDDER_KEY`**：同上，boot 期读入，轮换需重启。
- **genmedia 平台 key**：`FFLOCORE_GENMEDIA_*_API_KEY` 经 `PUT /admin/genmedia/config` 可**热切**（`reload_genmedia` 原子热换，无需重启）；env 仅作回退初值。

## 5. 校验清单

- [ ] `.env`（或等价明文源）中第 1 节凭证已迁出至 `*_FILE` 文件 / 既有 Secret，明文不再随源码盘 / 同步盘 / iCloud 二次拷贝。
- [ ] secret 文件权限 0600、不入 git（`.gitignore` 已覆盖 `.env`）。
- [ ] admin token 轮换 SOP（§3）纳入运维流程，并标注「轮换需计划内重启」。
- [ ] 多副本部署已验证滚动重启的 token 重叠窗口无中断。
- [ ] Prometheus 已开 `monitoring.prometheusRule.enabled`，含 `FFLOCoreReloadRouterStale` 等告警（见 `prometheusrule.yaml`）。

## 6. 事件与轮换记录

- **2026-10-04 · 平台 admin token 三角色全量轮换（安全审计 run-1 / finding `git-history-admin-tokens-unrotated`）**
  - 背景：#481（287aa4b66）误提交的 .env 备份在 git 历史中保留了与现行 `.env` 逐字节相同的 SUPERADMIN/OPERATOR/AUDITOR 三 token（#498 仅解除跟踪、未轮换，见其提交信息）。审计以 sha256 摘要比对确认历史值 = 活跃值。
  - 动作：`.env` 中 `FFLOCORE_ADMIN_TOKEN_{SUPERADMIN,OPERATOR,AUDITOR}` 与同名 `PANTHEON_ADMIN_TOKEN_*`（旧名，值相同）已全部以 `openssl rand -hex 32` 重生成，两套名字保持同步；新值未在任何输出/日志中回显。
  - **生效条件**：按 §3a，需**计划内重启网关**后新值才生效；重启前旧（泄漏）token 仍可用——尽快执行。
  - 待办：重启后按 §3c.2 审计核对泄漏窗口（#481 于 2026-08-10 入库起至 2026-10-04 重启轮换生效）内的 admin 动作；确认无越权写配置/签发凭证后关闭本事件。

### run-1 收尾复核（2026-10-04，§3c.2 + NV-1）

- **审计窗口复核**：#481 实际入库日期为 **2026-08-10**（上文首版误记 06-08，已更正）。`audit_log`
  全表 23 条、覆盖 2026-09-27 21:02 起——窗口内全部 actor=`prod-test:superadmin` 的自有搭建动作
  （org/team/vkey 供给、discovery 向导 `provider.add` 探测 ×9 均 error、claude 配置写入），
  **无 delete_org / credential / network / mining / retention.delete 等高危动作，判定无可疑使用**。
  两点局限如实记录：① 审计表 2026-09-27 才有首行，08-10→09-27 无覆盖（该 PG 卷为近期重建）；
  ② 平台 env-token 共享 actor 标签，归因粒度到角色不到人。
- **NV-1（TZ 出站）宿主机侧验证**：本部署为单机 dev（LAN 192.168.100.x）。云元数据
  169.254.169.254 / fd00:ec2::254 **不可达**（无 IMDS 服务）；RFC1918 出站**无过滤**
  （ping 网关通、TCP 可达内网主机收到 RST/响应）→ DNS-rebinding 腿在「api_base 被漂移/误配」
  前提下可进 LAN。缓解现状：api_base 仅操作者经管理面写入（写时 SSRF 校验为公网）。
  处置决定：dev 单机接受现状；若转为多用户生产，按 docs/deployment.md §6.0 落 egress 门
  （K8s NetworkPolicy / SG / 主机 pf）后再复核。
