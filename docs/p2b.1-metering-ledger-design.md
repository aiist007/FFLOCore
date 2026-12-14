# P2b.1 设计 · 四维成本归因账本

> 状态：**已批准设计，待写实现计划**（brainstorming 产物）
> 日期：2026-06-04 · 分支：`worktree-p2b1-metering-ledger`（off `ba5b9d4`，含 P2a.3）
> 权威范围卡：[`docs/p2-plan.md`](./p2-plan.md) 「P2b.1 · 四维成本归因账本」（5d · med · 依赖 P2a.3 · async：库写）
> 前置：P2a 脊柱（P2a.1 持久化/行级隔离 + P2a.2 鉴权 + P2a.3 凭证+tag 注入）已并入 main。

## 0. 一句话

新建 `fflocore-metering`：每请求取内核响应 `IrUsage` → join 模型 `Pricing` → 成本 → append-only 写 PG `inference_usage` → 四维（账号=Org / 应用=Project / 模型 / provider）读侧聚合。**写路径异步、不拖热路径**；一处内核改动把实际服务的 provider 上栈。

## 1. 范围与非目标

**做（本卡）**
- 新建 `fflocore-metering` crate（kernel-free）：成本计算 + append-only 持久化 + 四维聚合读。
- 内核改动：`fflocore-ir` `IrResponse` 加 `served_by: Option<ProviderId>`，kernel `lift` 从 TZ 响应填（见 §3 spike）。
- gateway：`AppState` 注入 `metering`，ingress 响应后**异步** spawn 计量写。
- PG migration：`inference_usage` 表（行级隔离经 `OrgScope`）。

**不做（顺延，留注）**
- 预算软/硬阈值阻断 → **P2b.2**（依赖本卡账本）。
- RPM/TPM 限流 → **P2b.3**（独立）。
- 动态抓价 / 价目录 DB 化（价仍代码维护、随二进制，复用 discovery `Pricing`/`NativePriceTable`）。
- ClickHouse（本卡用 PG；OLAP 迁移留后）。

## 2. 设计决策（D1–D5 结论 + 依据）

| 决策 | 结论 | 依据 |
|---|---|---|
| **D1 provider 维度来源** | **内核 surface 真实 provider**：`IrResponse.served_by`（经 fallback 后实际服务的），kernel `lift` 填 | 四维要求 provider；请求前选的 ≠ 实际服务的（TZ 内部 fallback），唯一准确来源是响应侧。**带可行性 spike + fallback，见 §3** |
| **D5 「应用」口径** | **app = Project** | 复用 P2a.3 已注入的 `project` tag；最贴业务粒度。每行记全层级（org/team/project/vkey），四维 app 列默认取 project、可重标 |
| **D2 成本数值** | **`DOUBLE PRECISION`（f64），零新依赖** | 贴 p2-plan「计费漂移对内最终一致即可」+ YAGNI；sqlx 未开 decimal feature，f64 原生映射；缺价 → cost NULL |
| **D3 异步写 + 幂等** | `tokio::spawn` fire-and-forget；`inference_id` UNIQUE + `ON CONFLICT DO NOTHING` | 不拖热路径；防重；写失败仅 warn（对内最终一致） |
| **D4 缺价兜底** | 未配价 → cost=NULL + 记 provenance，**绝不兜底超收、绝不拦请求** | 卡片验收「未配价模型不走兜底超收」；计量是旁路、不在关键路径 |

## 3. provider 维度 · 可行性 spike + fallback ⚠️（实现期第一步）

**落点**：`fflocore-ir` 的 `IrResponse` 加 `served_by: Option<ProviderId>`（中立字段）；kernel `lift`（`crates/fflocore-kernel/src/lib.rs:215` `InferenceOutput::NonStreaming(r)` 处）填；gateway 读 `ir_resp.served_by` 传给 metering。

**spike**：确认 kernel 收到的公共 `InferenceResponse`（`tensorzero-inference-types`，经 `InferenceOutput::NonStreaming(InferenceResponse)` [`inference.rs:280`]）是否暴露经 fallback 后实际服务的 provider 名。已知 TZ **内部**有 `model_provider_name`（私有 `InferenceMetadata` [`inference.rs:177`]、`ModelInferenceResponseWithMetadata`），但公共响应是否带需证。

- **暴露** → `lift` 填 `served_by`（四维完整、最准）。
- **不暴露（fallback）** → `served_by=None`，provider 列 best-effort（reasoning 块 `origin_provider` [`ir.rs:134`] 有则填，否则 NULL）；**schema 预留 provider 列**，完整 provider 归因顺延（待 TZ 暴露或上游改）。
- **无论结论**：账号/应用/模型三维 + 成本照常落地，**provider 维度不阻塞账本上线**。

## 4. crate 结构 / 组件 / 边界

- **`fflocore-metering`（新，kernel-free）** —— 依赖 `fflocore-ir`(`IrUsage`/`ProviderId`) + `fflocore-discovery`(`Pricing`/`NativePriceTable`/`Resolver`) + `fflocore-tenancy`(`OrgScope`) + `sqlx`/`chrono`/`serde`/`thiserror`/`tracing`。**不依赖 kernel/TZ**（provider 以 `String`/`ProviderId` 传入）——与 `fflocore-config` 同级干净边界。
  - `cost` 模块：`fn cost(usage: &IrUsage, pricing: &Pricing) -> Option<f64>`（纯函数，golden 可测）。
  - `MeteringStore`：`record(...)`（append-only 写）+ 四维聚合读（经 `OrgScope` 强制 `WHERE org_id`）。
  - `trait MeteringSink { async fn record(&self, rec: UsageRecord); }`（gateway 经 dyn 注入，离线可 mock）。
- **`AppState` 注入**（仿 `tenant_resolver`/`kernel` 的 `Option<Arc<dyn _>>`）：`metering: Option<Arc<dyn MeteringSink>>`；`Some`=配了 DB 即开计量，`None`=不计量（与今日一致、离线测试零破）。bootstrap 据 `DATABASE_URL` 构建（复用 P2a.2 的 `TenantStore`/pool）。
- **ingress 异步挂点**：`run_inference`（[`ingress.rs:143`]）/ `open_stream`（[`ingress.rs:185`]）拿到响应后 `tokio::spawn(metering.record(...))`，**不阻塞返回**；流式在末块（带 usage）后触发。

## 5. 数据流

```
响应 IrResponse{ usage: IrUsage, served_by: Option<ProviderId> }
  + tags(org/team/project/model，P2a.3 已注入) + org: OrgId
  → tokio::spawn（fire-and-forget，不拖热路径）
  → MeteringSink.record(UsageRecord{...})
      → 查价：discovery Resolver.resolve(provider, model).capability.pricing
              (合并价：原生 CNY 官方优先 > USD 种子兜底，正合 D4；price_for 是其内部原生原语)
      → cost = cost(usage, pricing)   // Option<f64>，缺价 → None
      → OrgScope(org).insert inference_usage  (ON CONFLICT(inference_id) DO NOTHING)
```

**成本模型**（初版，**由 golden 用例钉死精确口径**）：
`cost = (input_tokens·input + output_tokens·output + cached_tokens·cache_read) / 1e6`；reasoning_tokens 计入 output 口径、cached 是否已含于 input 的折扣口径 —— 以各 provider golden 用例为准（卡片验收「含 reasoning/cached」）。

## 6. schema（migration `crates/fflocore-tenancy/migrations/000X_inference_usage.sql`）

`inference_usage`：
- `inference_id TEXT PRIMARY KEY`（幂等键，取 `IrResponse.id`）
- `org_id / team_id / project_id / virtual_key_id TEXT NOT NULL`（全层级，四维 + 可重标）
- `model TEXT NOT NULL`、`provider TEXT`（NULL = 未知/未暴露）
- `input_tokens / output_tokens / reasoning_tokens / cached_tokens BIGINT NOT NULL`
- `cost DOUBLE PRECISION`（NULL = 未配价）、`currency TEXT`、`price_provenance TEXT`
- `created_at TIMESTAMPTZ NOT NULL DEFAULT now()`
- 索引：`(org_id, created_at)`、`(org_id, project_id)`、`(org_id, model)`、`(org_id, provider)`（四维聚合）

行级隔离：所有读写经 `OrgScope`（[`crates/fflocore-tenancy/src/store.rs:100`]，私有 pool + 强制 `WHERE org_id`）。沿用 P2a.1 单一收口纪律。

## 7. 错误处理 / 边界纪律

- metering **kernel-free**（provider 以中立类型传入）；写路径异步、失败 `tracing::warn` 后丢弃（对内最终一致，不影响响应）。
- DB 不可达 → 不计量但**请求照常服务**（计量是旁路可观测、不在关键路径；区别于 P2a.2 鉴权的 fail-closed）。
- passthrough（无 `DATABASE_URL` → `metering=None`）→ 不计量，与 P1 一致；离线 `cargo test` 基线零破。
- sqlx 运行时 API（`query`/`query_as` + `.bind`，离线编译；不用 `query!` 宏）——承 P2a.1/ADR-0001。绝不 `format!` 拼 SQL。

## 8. 测试

- **单元（metering，离线快）**：`cost()` —— input/output/cached/reasoning 各口径、CNY/USD 分币种、**golden 计费用例**（卡片验收）；缺价 → None。
- **离线（gateway）**：`MeteringSink` mock，断言响应后 record 被调、UsageRecord 形状正确（org/project/model/provider/tokens）+ 幂等（同 inference_id 不重复 record）。
- **env-gated（真 PG，`#[ignore]` 仿 `tenant_auth.rs`）**：真插入 + 四维聚合查询正确 + `OrgScope` 隔离（他租户不可见）+ 同 `inference_id` `ON CONFLICT` 去重一行。
- **provider 上栈**：spike 通过则加（真实嵌入 TZ dummy）断言 `served_by` 被填且流到 record；不通过则断言 fallback（None / origin_provider）。
- 验证命令：`env -u DATABASE_URL cargo test --workspace`（离线全绿）；`cargo clippy -p fflocore-metering -p fflocore-gateway -p fflocore-kernel -p fflocore-ir --all-targets -- -D warnings`；`cargo fmt -p <改动 crate>`；`cargo deny check licenses bans`（盯新 crate metering 的依赖）。触库：`env DATABASE_URL=... cargo test -p fflocore-metering -- --ignored`。

## 9. 验收对照（卡片 §162）

| 验收项 | 由谁满足 |
|---|---|
| golden 计费用例（含 reasoning / cached token）准 | §8 单元 golden 用例 + §5 成本模型 |
| 四维拆解（账号/应用/模型/provider） | §6 schema 全维度 + §8 聚合查询测试（provider 维度按 §3 spike 结论：准 / 留列待补） |
| 未配价模型不走兜底超收 | §6 cost NULL + §7 D4（缺价不拦、不兜底） |

## 10. 收尾

- 实现 → 本地全绿（含 env-gated 触库）→ `codex-review` 独立审 → 开 PR → 按用户指令合并。
- 更新 `docs/p2-plan.md` 的 P2b.1 进度块 + 项目记忆；解锁 **P2b.2 分层预算**（依赖本账本）。
