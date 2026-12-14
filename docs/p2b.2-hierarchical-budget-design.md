# P2b.2 · 分层预算 — 设计稿

> 版本：v1.1｜2026-06-04｜FFLO·百工 FFLOCore · 多租户治理（Rust 路径）｜v1.1 = codex 复核修订（vkey 贯通折入 + config 加 org_id + 跨币种约束显式化）
> 关联：范围卡 [`p2-plan.md`](p2-plan.md)「P2b.2」（3d·med·依赖 P2b.1）；账本设计体例参 [`p2b.1-metering-ledger-design.md`](p2b.1-metering-ledger-design.md)。
> 边界：只有 `fflocore-kernel` 可依赖 `tensorzero*`；本卡 crate 全 kernel-free / 中立 SQL；clean-room（绝不移植 AGPL new-api/one-api）。

## 0. 范围（In / Out）

**In（本卡）：** Org→Team→Project→VKey 四层预算；软阈值 → 幂等告警（一次/窗口/级）；硬阈值 → 402 入口前置闸阻断；读 P2b.1 账本聚合 + 层级判定；预算配置经 config 播种；`/admin` 只读 status。
- **最小 vkey 贯通（v1.1 折入，codex finding ①）**：为让最底层 VKey 预算真实生效，本卡含 `authorize` surface 完整租户上下文 + ingress 账本写真实 `virtual_key_id`——**否则 `inference_usage.virtual_key_id` 全空串、VKey 硬阈永不触发**（顺带闭合 P2b.1 账本已知空串缺口）。

**Out（已拆为独立卡，本卡不做）：**
- **P2b.6 告警通道**：飞书/企微/钉钉 webhook 多渠道实现（本卡只出 `Notifier` trait + `LogNotifier`，留接缝）。
- **P2b.1-ext 计费补全**：cache-write（缓存写入）第 5 维 —— 本卡跑在现有 `cost()` 上（依赖解耦：预算闸读 `cost` 标量、不读 token 分项，cache-write 补全后预算自动受益、零预算代码改动）。
- admin 写侧 REST CRUD（待 admin-auth，P2a 留账）。
- 混合币种换算（依赖 USD→RMB FX，`p2-plan §5` 顺延项）。

## 1. 锁定决策（2026-06-04 brainstorm）

| 议题 | 选定 | 依据 |
|---|---|---|
| 预算来源 | **`budget` 表（0001 已建桩）+ OrgScope CRUD**，非 VKey 扩列 | VKey 撑不起 org/team/project 多层；上游 TZ 无 budget 概念（仅 rate_limiting，P2b.3）→ 自建，横向参考 LiteLLM（per-scope budget 对象） |
| 已用额度口径 | **读时从账本按窗口聚合**，不引后台 reset 调度器 | 账本是唯一真源、免 `used` 计数器漂移（防 P2b.1 codex 抓的双计类 bug）；窗口起点滚动即自动重置 |
| reset 窗口 | **自然月对齐 · Asia/Shanghai** | 对内中国团队账单直觉；`daily` 同理，`NULL`=不重置（全历史） |
| 用量缓存 | **不缓存 spent，仅缓存预算定义** | 账本响应后异步落库本就滞后，再叠 TTL 只多一层 lag；预算定义 rare change，moka 缓 |
| 货币精度 | **开 `sqlx/rust_decimal`，预算用 `Decimal`** | rust_decimal/num-bigint 已在树、sqlx-postgres 在 lock 已启用该 feature → 零新 crate；账本 cost 仍 f64，比较边界转 Decimal |
| 阈值语义 | `amount` + `soft/hard_threshold` 为 amount 占比（采纳表桩形态） | 0001 schema 已是 NUMERIC(5,4) 占比；`hard_threshold` NULL → 默认 1.0 |
| 402 闸位 | ingress `authorize` 后、`resolve_credentials`/`infer` 前 | 治理在 L5、不进内核；passthrough/缺 DB/无预算 fail-open 旁路 |
| 分层判定 | 自底向上四层，**任一层超硬即拦**（取最严，报哪层） | 任一层超限即阻断/告警（验收要求） |
| 告警幂等 | 新增 **`budget_alert`** 表，`UNIQUE(budget_id, window_start, level)` | append-only、天然幂等键、可查告警史；复用 audit append-only 范式 |
| CRUD 范围 | **config 播种 + 只读 status**，写侧 REST 顺延 | 聚焦执行闸；admin-auth 未做、无鉴权写接口危险 |
| VKey 数据贯通（v1.1） | **折入本卡**：authorize surface 完整 `TenantContext` + 账本写真实 vkey | codex 复核：否则账本 vkey 空串 → VKey 硬阈永不触发；顺带补 P2b.1 缺口 |
| 币种（v1.1） | **v1 部署单一币种**（对内 CNY），聚合按单一币种过滤 | codex 补刀：`SUM(cost)` 跨币种盲加无意义；混合换算依赖 FX（留账） |

## 2. 架构落位（crate 归属）

按 `p2-plan §0.3`（`fflocore-metering` = 成本/治理含分层预算）：

- **`fflocore-tenancy`**（行级隔离唯一收口）：`budget`/`budget_alert` 读写 + 分层窗口用量聚合，全做成 `OrgScope` 方法（强制 `WHERE org_id`），与 `record_usage`/`aggregate_cost` 同范式。
- **`fflocore-metering`**（kernel-free 治理）：纯决策 `evaluate` + `BudgetEnforcer`（编排）+ `Notifier` trait + `LogNotifier`。依赖 tenancy（已有）。
- **`fflocore-gateway`**：`BudgetEnforcer` 接入 ingress 前置闸 + 配置播种 + 逐协议 402；**`authorize` 改 surface 完整 `TenantContext`（org/team/project/vkey），取代仅 `Option<OrgId>`**；修 `ingress.rs:191` 账本写真实 `virtual_key_id`（闭合 P2b.1 vkey 空串，四入口 + 计量上下文同步带上 vkey）。
- **`fflocore-config`**：`load_budgets`（TOML，仿 `tenant_credentials`）。

## 3. 数据模型 / 迁移 `0003_budget_alert.sql`

`budget` 表（0001 已建，**不改**）。新增：

```sql
-- 告警幂等源（append-only）
CREATE TABLE budget_alert (
    id           TEXT PRIMARY KEY,
    org_id       TEXT NOT NULL REFERENCES organization(id) ON DELETE CASCADE,
    budget_id    TEXT NOT NULL REFERENCES budget(id) ON DELETE CASCADE,
    window_start TIMESTAMPTZ NOT NULL,            -- 该次告警所属窗口起点
    level        TEXT NOT NULL,                   -- 'soft'（本卡仅软阈告警）
    at           TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (budget_id, window_start, level)        -- “一窗口一级一次”天然幂等键
);
CREATE INDEX idx_budget_alert_org ON budget_alert (org_id);

-- 分层窗口聚合走索引（现仅 (org_id, created_at) / (org_id, project_id)）
CREATE INDEX idx_usage_org_team_created ON inference_usage (org_id, team_id, created_at);
CREATE INDEX idx_usage_org_project_created ON inference_usage (org_id, project_id, created_at);
CREATE INDEX idx_usage_org_vkey_created ON inference_usage (org_id, virtual_key_id, created_at);

-- 预算查找
CREATE INDEX idx_budget_scope ON budget (org_id, scope_level, scope_id);
```

## 4. 读侧：分层窗口用量（tenancy / OrgScope）

```rust
// 取本 org 下命中这条请求四层级的预算行（org 自身 + 该 team + project + vkey）
async fn budgets_for(&self, team: &TeamId, project: &ProjectId, vkey: &VirtualKeyId) -> Result<Vec<Budget>>;

// SUM(cost) 过滤 scope + created_at ≥ window_start；cost IS NULL（缺价）不计入
async fn spent_in_window(&self, scope_level: BudgetScope, scope_id: &str, reset_window: ResetWindow) -> Result<Decimal>;
```

- `window_start` 在 SQL 算（不取本地时钟，避免 Date.now 类不确定）：
  - `monthly` → `date_trunc('month', now() AT TIME ZONE 'Asia/Shanghai') AT TIME ZONE 'Asia/Shanghai'`
  - `daily` → 同上换 `'day'`
  - `none/NULL` → 无下界（全历史）
- `scope_level` 由 `BudgetScope` 枚举字面量限定列名（`org_id`/`team_id`/`project_id`/`virtual_key_id`），**绝不拼用户串**（防注入，复用 `aggregate_cost` 范式：动态 SQL 经 `sqlx::AssertSqlSafe`，`SUM(cost)` 走 f64 无需 `::BIGINT`）。
- 返回 `Decimal`（账本 cost 列 `DOUBLE PRECISION` → `SUM` 后 `::NUMERIC` 回收，或读 f64 后 `Decimal::from_f64`；定 SQL 内 `::NUMERIC` 精确回收）。
- **单一币种约束（codex 补刀）**：`SUM(cost)` 不区分币种，跨币种（CNY 原生价 vs USD 种子价）盲加无意义。v1 **要求部署同币种**（对内 CNY），聚合显式 `WHERE currency = <部署币种>`（或断言账本币种同质）防误加；混合币种换算依赖 USD→RMB FX，留账（`p2-plan §5`）。

## 5. 决策（metering 纯函数 + 编排）

```rust
pub enum Verdict { Ok, SoftExceeded, HardExceeded }

// 纯函数，golden 锁边界
pub fn evaluate(spent: Decimal, b: &Budget) -> Verdict {
    let hard = b.amount * b.hard_threshold.unwrap_or(Decimal::ONE);
    let soft = b.soft_threshold.map(|s| b.amount * s);
    if spent >= hard { Verdict::HardExceeded }
    else if soft.is_some_and(|s| spent >= s) { Verdict::SoftExceeded }
    else { Verdict::Ok }
}
```

`BudgetEnforcer::check(scope: &OrgScope, team, project, vkey) -> Decision`：
- `budgets_for` 取四层预算 → 各层 `spent_in_window`（按该层 reset_window）→ `evaluate`。
- **取最严**：任一层 `HardExceeded` → `Decision::Block { level, budget_id }`；否则收集所有 `SoftExceeded` 层 → `Decision::Warn(Vec<..>)`；全 Ok → `Decision::Allow`。

## 6. 执行闸（gateway ingress）

- **位置**：`run_inference`/`open_stream`，`authorize`(v1.1 改 surface 完整 `TenantContext`：org/team/project/vkey，取代仅 `Option<OrgId>`)**之后**、`resolve_credentials`/`infer` **之前**，两入口共用。
- **`Decision::Block`** → **402**，逐协议信封（OpenAI/Anthropic/Gemini，仿现有 401/403：Anthropic `error.type` 取既有最贴值、Gemini status code 映射；文案 `budget exceeded for <level>`）。
- **`Decision::Warn(layers)`** → 对每层 `INSERT budget_alert (budget_id, window_start, 'soft') ON CONFLICT DO NOTHING`；**仅当该 INSERT 影响行数 = 1**（首次）才调 `Notifier::notify`。请求**放行**。
- **fail-open 旁路**（对齐鉴权）：passthrough（org=None）/ 缺 `DATABASE_URL`（无 enforcer）/ 该请求四层均无预算 → 放行，零行为变更。
- **流式：闸覆盖、但花费暂不累计**（codex 复核 P1 校正）：前置闸在 `infer` 前、只看“已花”，故能**拦**流式请求（已超即 402）；**但** P2b.1 流式计量顺延（usage 在末 chunk 未落 `inference_usage`）→ 流式请求的**花费不进账本、不累加已用额度**。即纯流式租户的消耗对预算不可见、硬限被低估。闭合 = 流式计量卡（P2b.1 留账，见 §10）。
- **缓存**：预算定义 moka TTL（仿 auth resolver）；spent 实时读不缓存。

## 7. 告警 Notifier（最小版，P2b.6 接力）

```rust
#[async_trait] pub trait Notifier: Send + Sync {
    async fn notify(&self, alert: BudgetAlert);
}
pub struct LogNotifier;   // tracing::warn!；budget_alert 行即审计痕迹
```

`AppState.budget_notifier: Arc<dyn Notifier>`（默认 `LogNotifier`）。P2b.6 在同一 trait 后加 webhook 实现，本卡不动。

## 8. 配置播种（CRUD 最小版）

- `FFLOCORE_BUDGETS`（env → TOML 文件路径），列表项 `{ org_id, scope_level, scope_id, amount, soft_threshold?, hard_threshold?, reset_window? }`；`fflocore_config::load_budgets` 解析失败 fail-fast（仿 `database_url`/`tenant_credentials`）。
- **`org_id` 必填（codex finding ②）**：`budget` 表 `org_id NOT NULL`、播种经 `OrgScope` 须先定 org；对 team/project/vkey 级预算，光凭 scope_id 推不出 org，故 config 显式带 org_id；org 级预算时 `scope_id == org_id`（可加一致性校验）。
- boot 时**按 org_id 分组** → `store.scope(org)` → upsert 进 `budget` 表（`ON CONFLICT (id) DO UPDATE`，幂等；id 由 `(org_id, scope_level, scope_id)` 派生稳定串）。
- `/admin/budgets`（GET，只读）：返回当前各预算 used（实时聚合）/ amount / 阈值。写侧 REST 顺延。

## 9. 测试（仿 P2b.1 分层）

- **metering 纯函数**：`evaluate` golden —— 软/硬边界（恰好等于阈值取“超”）、`Decimal` 精度、`hard_threshold` NULL 默认 1.0、soft 缺省不告警。
- **gateway 离线**：mock enforcer →（a）硬超 402（b）软超 → notify 一次（c）软超第二次同窗口 → 不重复 notify（d）passthrough 跳过（e）无预算跳过（f）逐协议 402 信封。
- **tenancy 触库（env-gated）**：窗口聚合正确（含缺价排除 + **单一币种过滤**）+ **Asia/Shanghai 月界**（跨月/月初边界行）+ **VKey 维度聚合**（账本写真实 vkey 后 `spent_in_window(vkey)` 见量、VKey 硬阈触发）+ `budget_alert` 幂等（同窗口二次 INSERT 0 行）+ 跨租户隔离（幽灵 org 不入聚合）。
- **vkey 贯通回归**：ingress 账本写真实 `virtual_key_id`（非空串）+ 四入口 surface 完整 `TenantContext`（离线断言）。

## 10. 留账 / 风险

- **留账**：admin 写侧 REST CRUD（待 admin-auth）；spent TTL 缓存（若热路径延迟实测需要）；混合币种（v1 假设部署单一币种，对内 CNY，`budget` 表无 currency 列）。
- **⚠️ 流式花费不进账本（codex 复核 P1，已知缺口）**：P2b.1 流式计量顺延 → 流式请求 usage 未落 `inference_usage` → 预算**累计看不见流式花费**、硬限对纯流式租户被低估。前置闸仍拦「已超」的流式请求，但不累加。闭合 = **流式计量卡**（合成器尾部 spawn 落账本；本就是 P2b.1 留账，与预算解耦、不在本卡）。
- **vkey 贯通已折入本卡**（v1.1）：但**本卡上线前的历史 `inference_usage` 行 vkey 仍为空**，VKey 预算只对上线后用量生效（窗口前向、可接受；不回填历史）。
- **风险**：
  - 行级隔离遗漏（High，复用缓解）：预算读写全经 `OrgScope` 强制 `WHERE org_id`，越权矩阵回归。
  - 热路径延迟（Med）：每请求最多四层各一次窗口聚合（走新复合索引）；预算定义缓存；必要时再加 spent 短 TTL。
  - 计费漂移（Med，对内最终一致）：spent 实时读、缺价不计入不拦（对称 P2b.1 D4 不超收）。
  - 跨币种求和错误（边界）：v1 单币种假设，文档显式约束。

---

*P2b.2 分层预算 · 设计稿 v1.1（codex 复核已修 finding ①② + 跨币种约束）· 待用户确认 → writing-plans*
