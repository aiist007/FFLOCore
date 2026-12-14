# ADR 0005 — 生产部署拓扑（自包含镜像 + turnkey compose + 启动期迁移）

> 版本：v1.0｜2026-06-06｜状态：Accepted（用户拍板：turnkey 栈 / env-file 密钥 / boot-migrate）
> 范围：pilot 部署物缺口——把网关 + 控制台打成生产镜像并一键起栈。落实
> [`specs/2026-06-06-production-deployment-bundle-design.md`](../superpowers/specs/2026-06-06-production-deployment-bundle-design.md)。
> 承 [`adr/0004`](0004-console-static-hosting.md)（单镜像同源托管）。

## 1. 背景
控制台经 PR #26 已能同源托管（ServeDir），但 `vite build` 的 dist 与网关二进制在生产**无部署物**：
dev 仅 `cargo run` + dev compose（PG/Redis/CH/MinIO，弱口令）。需定生产镜像 + 起栈拓扑。

## 2. 决策
- **构建**：多阶段 `docker build`（node 出 dist / rust 内 `git clone` vendored TensorZero 钉 `TENSORZERO_REV`
  再 `cargo build --release` / debian-slim 运行时）。照搬 CI 的「clone TZ@rev」配方（third_party 不入库）。
  无 `query!` 宏 → 构建全程离线、无需 DB。
  *（更新 2026-06-10 安全 R11/F5：TZ 已切 git+rev 依赖，builder 不再手工 clone——cargo 按 Cargo.lock
  锁定 SHA 自行 fetch 并校验，`TENSORZERO_REV` ARG 已删。）*
- **镜像**：单件「网关二进制 + dist」，同源服务 UI+API（承 ADR 0004）；非 root；装 `ca-certificates`
  （rustls 上游 TLS）+ `curl`（容器内 healthcheck，slim 无 curl/wget）。
- **起栈**：`docker-compose.prod.yml` = 网关 + PG + Redis（核心，治理必需）；CH+MinIO 为可选
  `retention` overlay 文件（`docker-compose.retention.yml`，叠加起栈；不用 profile——compose 对单文件全服务插值，
  必填口令塞主文件会殃及核心栈）；口令全经 `.env.prod`(gitignore) 注入、无弱默认，起栈用 `--env-file .env.prod`
  （让 .env.prod 同供变量插值 + 容器 env）。
- **密钥**：env_file + 挂载 FileBackend 凭证 TOML（挂自 gitignored `./secrets/`，**非**已入库 `config/`）。
  Vault（P2b.4 已实现）为生产硬化路径，**文档化**而非默认竖（竖 Vault 含 init/unseal/token，非 turnkey-able）。
- **迁移**：网关 `bootstrap` 在 `DATABASE_URL` 在场时**启动期幂等** `migrate()`（sqlx advisory lock）。
  让全新 PG 起栈即建表——否则 `/healthz` healthy 但首个鉴权/计量请求撞缺表。
- **生命周期**：`shutdown_signal` 兼听 **SIGTERM**（`docker stop`/k8s）→ 优雅排空。

## 3. 备选与权衡
| 维度 | 选定 | 否决 |
|---|---|---|
| 构建 | 多阶段 build-in-Docker | 主机/CI 产物 + 瘦镜像 COPY（不自包含、依赖主机工具链） |
| 密钥 | env-file + FileBackend | compose 默认竖 Vault（init/unseal/token 维护重、非 turnkey） |
| 迁移 | 启动期幂等 boot-migrate | 一次性 migrate 服务 + `--migrate` 子命令（更 12-factor、多实例稳，但新子命令 + 多一服务，pilot 过重） |
| healthcheck | 运行时装 curl | `--healthcheck` 子命令（多代码）；不装（slim 无客户端 → 恒 unhealthy） |
| Vault | 文档化硬化 | compose 服务/profile（竖 Vault 含 unseal、非 turnkey、易误导） |

## 4. 后果
**正面**：单部署物、dev/prod 同源一致、自包含可复现、turnkey（全新机器一键起栈自动建表）、密钥不泄/不烤镜像。
**成本/须知**：TZ 源码编译使冷构建慢（十几分钟，BuildKit cache mount 缓解）；~~`TENSORZERO_REV` 三处
（CI/Cargo.toml/Dockerfile ARG）须同步~~（R11 后单一事实源 = Cargo.toml git+rev / Cargo.lock）；
boot-migrate 多实例靠 advisory lock 串行（pilot 单实例本不竞争）。

## 相关
| 文档 | 关系 |
|---|---|
| [`specs/2026-06-06-production-deployment-bundle-design.md`](../superpowers/specs/2026-06-06-production-deployment-bundle-design.md) | 本 ADR 落实之 |
| [`adr/0004`](0004-console-static-hosting.md) | 单镜像同源托管前提 |
| [`deployment.md`](../deployment.md) | 运行手册 |

---
*ADR 0005｜v1.0｜2026-06-06｜FFLO·百工 FFLOCore · 生产部署拓扑*
