# ADR 0001 — 数据栈与持久化层选型（Postgres + sqlx + Redis）

> 版本：v1.0｜2026-06-04｜**状态：Proposed（待批准；批准后转 Accepted）**
> 范围：P2「多租户治理」首次引入的持久化层选型。批准后**取代** [`p2-plan.md`](../p2-plan.md) §0.1「数据栈」行的粗粒度结论，并作为 **P2a.1 持久化地基**开工的工程依据。
> 决策者：J（用户）。提案：本文。

---

## 1. 背景（Context）

P2 是项目第一次引入持久化层——P1（MVP）**完全在进程内**（`cargo test` 不连任何库，PG/Redis/casbin/KMS 全未引入）。P2 需要落地：租户层级（Org→Team→Project→VirtualKey）、行级隔离（F5.4 High）、RBAC、四维成本账本、分层预算、RPM/TPM 限流、L6 actor 审计。

**已锁定约束**（[`p2-plan.md`](../p2-plan.md) §0.1）与项目硬纪律：

- **PG + Redis，缓 ClickHouse 到 P3**；成本账本先落 PG（SQL 读侧聚合）。对内**最终一致即可**。
- **边界纪律**（tech-doc §1.3）：只有 `fflocore-kernel` 可依赖 `tensorzero*`；新增 L5/L6 crate 是零-TZ crate，只产中立结构 / SQL。
- **CI 不跑测试、不连库**：CI 只 `fmt/clippy/check` + `cargo-deny check licenses`，且必须**离线绿**（runner 上无 DB）。测试是本地门禁。
- **凭证红线**：真实 key 不入仓 / 不明文落库。**国内网络**：依赖须走 rsproxy 镜像。

**关键发现（已实测 `Cargo.lock`）—— 数据栈依赖大多已在树，边际成本低**：

| crate | 现状 | 来源 |
|---|---|---|
| `sqlx` **0.9.0**（含 `sqlx-postgres` / `sqlx-macros`） | ✅ 已在 lock | TZ 内核（Postgres observability） |
| `redis` | ✅ 已在 lock | TZ（valkey/Redis 限流原语） |
| `deadpool` | ✅ 已在 lock | TZ 连接池 |
| `rustls` | ✅ 在树；**`openssl` / `native-tls` 均不在树** | reqwest/TZ 同款纯 rustls |
| `clickhouse` 客户端 crate | ✗ 不在树（TZ 经 HTTP/reqwest 访问 CH） | 故缓 CH = 零新增 |

→ 选 sqlx/redis/deadpool 并 **pin 到在树版本复用**，新增传递 crate 近零；纯 rustls 树不可被 native-tls 污染。

---

## 2. 决策（Decision）

### D1 · 关系库 = **Postgres**
租户/RBAC/预算/**成本账本**/审计统一落 PG。理由：JSONB（策略/配额等半结构化字段）、部分索引 + 复合索引（`org_id` 为根的隔离与四维聚合）、成熟的事务/约束语义契合分层预算执行；且 TZ 已用 PG，运维栈统一。

### D2 · 驱动/工具链 = **sqlx 0.9（对齐在树版本复用）**
- **features**：`runtime-tokio` + `tls-rustls`（对齐在树 rustls backend，**禁 native-tls**）+ `postgres` + `macros` + `migrate`。
- **编译期 SQL 校验**：用 `sqlx::query!` / `query_as!` 宏 + **提交 `.sqlx` 离线缓存**（`cargo sqlx prepare`）。CI 无 DB → 靠 `.sqlx`（sqlx 0.7+ 检测到 `.sqlx` 且无 `DATABASE_URL` 即自动离线；必要时显式 `SQLX_OFFLINE=true`），`cargo check` 离线绿。**先例**：vendored TZ 自身即此法（其 AGENTS.md 钦定「`.sqlx` 须提交」）。
- **连接池**：sqlx 内置 `PgPool`（零额外池 crate）。
- **迁移**：sqlx 原生 `sqlx::migrate!()`（`migrations/*.sql` 嵌入二进制、启动期应用），不引第三方迁移工具。

### D3 · 限流存储 = **Redis（redis-rs，已在树）**
- 连接：redis-rs 内置 `aio::ConnectionManager`（多路复用 + 自动重连，**零额外池 crate**；如需显式池化再评估 `deadpool-redis`）。
- 滑窗：原子 Lua 脚本 or sorted-set（`ZADD`/`ZREMRANGEBYSCORE` + 过期），per-VirtualKey 隔离，超限 429。

### D4 · ClickHouse **缓到 P3**
成本账本先落 PG 的 append-only 表 + SQL 读侧聚合（对内最终一致够用）。**迁移触发条件**（任一满足即在 P3 评估上 CH）：① 全量 req/resp/thinking 留存（P3.3）体量压垮 PG；② 四维聚合分析查询延迟不可接受。届时一并定 §10.2.1 的 CH 写入路径（直写 vs PG→ETL）。

### D5 · TLS = **rustls only**
所有 DB/缓存连接走 rustls；**禁止**任何 `native-tls`/`openssl` 特性进入依赖树（守住 P1 已实测的纯 rustls 树，避免 openssl 系统库构建前提）。

### D6 · 测试策略 = **env-gated 集成测试（主）+ docker-compose 本地栈**
- 纯逻辑（如隔离访问器的 SQL 构造、滑窗算法）→ 不连库单测。
- 触库行为（迁移、CRUD、**越权矩阵**、预算阻断、限流）→ **env-gated 集成测试**：仿 [`live_smoke.rs`](../../crates/fflocore-gateway/tests/live_smoke.rs) 的 `#[ignore]` + **缺 `DATABASE_URL`/`REDIS_URL` 自跳**，默认 `cargo test` 零触库、离线全绿；本地经 `docker-compose`（PG+Redis）+ 设 env + `--ignored` 复现。
- **备选**：`testcontainers`（默认即跑、更高覆盖，但需 Docker-at-test + dev-dep）。**切换触发**：若 F5.4 行级隔离的越权矩阵因「默认不跑」而出现回归逃逸，升级为 testcontainers 让其默认执行。

---

## 3. 备选与权衡（Alternatives Considered）

| 维度 | 备选 | 否决/不选理由 |
|---|---|---|
| 驱动 | **Diesel** | 同步内核、异步需 `diesel-async` 生态割裂；宏体系重；编译期校验靠 schema.rs 代码生成。sqlx 异步原生 + 直接编译期校验真实 SQL 更契合。 |
| 驱动 | **SeaORM** | ORM 抽象 + entity 代码量大；查询多为运行期构造、**无编译期 SQL 校验**；底层仍是 sqlx，徒增一层。 |
| 驱动 | 裸 **tokio-postgres** | 无编译期校验、需手搓池 + 迁移；sqlx 已把这些内置且**已在树**。 |
| query 模式 | sqlx **runtime API**（`sqlx::query`） | 无需 `DATABASE_URL`/缓存，但**失去编译期 SQL 校验**——本项目重正确性，选 `query!` 宏 + 离线缓存（多付一个「prepare 并提交」工序，TZ 有先例）。 |
| 库 | **SQLite** | 嵌入零运维，但并发写弱、不利分层预算的并发执行点与行级隔离的生产语义。 |
| 库 | **MySQL** | 可行，但 PG 的 JSONB/部分索引/约束更契合租户隔离 + 四维聚合，且 TZ 已用 PG。 |
| 限流后端 | **进程内** / **PG 计数** | 进程内多实例不一致；PG 计数锁竞争 + 写放大。Redis 滑窗是该负载的标准解。 |
| 测试 | **testcontainers（主）** | 默认即跑覆盖更好，但加 Docker-at-test 前提 + dev-dep；与现有 live_smoke 的 env-gated 惯例不一致。降为备选（见 D6 切换触发）。 |

---

## 4. 后果（Consequences）

**正面**
- 依赖边际成本低：sqlx 0.9 / redis / deadpool **已在树**，pin 复用 + 纯 rustls，新增传递 crate 近零；cargo-deny 已放行（在树即已过）。
- 编译期 SQL 校验早抓错（schema 漂移、字段错名在 `cargo check` 即红）。
- 池/迁移内置（少依赖、少自研）；PG JSONB/部分索引利于隔离与聚合。
- **离线 CI 不破**：`.sqlx` 缓存 + 缺库自跳的测试 ⇒ CI 的 check/deny 与默认 `cargo test` 全程离线绿。
- **边界守住**：tenancy/metering/audit 为零-TZ crate，sqlx/redis 是普通依赖（非 TZ 类型），不破「只有 kernel 碰 TZ」。

**成本/负面（须纳入开发清单）**
- `.sqlx` 离线缓存须随查询变更 `cargo sqlx prepare`（连本地 PG）**重生并提交**——漏则 CI `check` 红。写进 CONTRIBUTING / 开发清单。
- 本地多一项运维前提：`docker-compose`（PG+Redis）——类比国内 rsproxy 镜像那种一次性配置。
- env-gated DB 测试**默认不跑**：高危**越权隔离矩阵**须 opt-in（`--ignored` + env）跑——文档强调；若出现回归逃逸则按 D6 升 testcontainers。
- 许可：sqlx(MIT/Apache)、redis(BSD-3)、deadpool(MIT/Apache) 均宽松；落地时仍跑 `cargo deny check licenses` 复核**新增直接依赖**边。

---

## 5. 落地清单（P2a.1 开工即按此）

1. workspace 根 + `fflocore-tenancy` 加 `sqlx`（pin 在树 0.9）+ 上述 features；`redis`（pin 在树）。`deny.toml` 复核新直接依赖许可。
2. `docker-compose.yml`（PG + Redis）+ `.env.example`（`DATABASE_URL` / `REDIS_URL`，**不含真实密钥**）。
3. `migrations/0001_tenancy.sql`：Organization→Team→Project→VirtualKey（+ Budget / AuditLog / RoutePolicy 表桩，字段对齐 [`architecture.md`](../architecture.md) §5.5）。
4. 提交 `.sqlx/` 离线缓存；CI 工作流设 `SQLX_OFFLINE=true`（或依赖 `.sqlx` 自动离线）——确保 `cargo check` 仍离线绿。
5. DB 测试 helper：缺 `DATABASE_URL`/`REDIS_URL` 自跳（仿 live_smoke 双层 gate）。

---

## 相关文档

| 文档 | 关系 |
|---|---|
| [`p2-plan.md`](../p2-plan.md) | 本 ADR 落实其 §0.1「数据栈」决策 + P2a.1 卡的工程地基 |
| [`architecture.md`](../architecture.md) | L5/L6 职责 + §5 核心数据模型（Org→Team→Project→VKey、KMS 凭证） |
| [`tech-doc.md`](../tech-doc.md) | §2 依赖图裁剪 / §3.4 国内两件套镜像 |
| [`dependency-baseline.md`](../dependency-baseline.md) | P1 依赖足迹基线（本 ADR 的「已在树」核对依据） |

---

*ADR 0001｜v1.0｜2026-06-04｜FFLO·百工 FFLOCore · 数据栈与持久化层选型*
