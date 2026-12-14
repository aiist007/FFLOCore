//! 分层预算决策（kernel-free）：纯函数 [`evaluate`] + 编排 [`DbBudgetEnforcer`]（Task 5 续）。

use std::sync::Arc;

use async_trait::async_trait;
use rust_decimal::Decimal;

use fflocore_observability::names;
use fflocore_tenancy::TenantStore;
use fflocore_tenancy::model::{Budget, BudgetScope, ResetWindow};
use fflocore_types::{OrgId, ProjectId, TeamId, VirtualKeyId};

use crate::SharedResolver;
use crate::notify::{BudgetAlert, Notifier};

/// 多副本分布式预留（v2）：Redis `INCRBYFLOAT` 原子计数，各副本共享 in-flight 预留视图。
/// 有 Redis 时替代进程内 `PendingMap`；无 Redis 时退回进程内（v1 单实例语义）。
/// 预留判定走原子 [`BUDGET_ADMIT_LUA`]（检查 + INCR 一体，堵 TOCTOU）；归还走下面的 DECR。
///
/// Lua：DECR 并在归零时删键（避免浮点负值积累）。
const PENDING_DECR_LUA: &str = r#"
local v = redis.call('INCRBYFLOAT', KEYS[1], ARGV[1])
if tonumber(v) <= 0 then redis.call('DEL', KEYS[1]) end
return v
"#;

/// 原子「检查 + 预留」（审计 HIGH #1）：把多副本预算闸的「GET pending → Rust 判定 → INCR 预留」三步
/// 收进单条 Lua，消除 check-then-reserve 的 TOCTOU（并发 admit 读同一 pending 快照都过硬阈再各自
/// INCR → 超支硬预算 N×est）。镜像限流器 `CHECK_LUA` 的「原子 check+incr」范式（ratelimit.rs）。
/// KEYS[i] = 第 i 层 pending 键；ARGV[1]=ttl，ARGV[2]=reserve(1/0)，其后每层三元组 (db_spent, hard, est)。
/// 任一层 `db_spent + pending >= hard` → 阻断（返回 1-based 层号，不预留）；全过且 reserve=1 → 各层
/// est>0 原子 `INCRBYFLOAT + EXPIRE`。返回 `{blocked, p1, p2, ...}`（均 tostring）：blocked=0 放行 /
/// =i 第 i 层硬超；p_i = 该层预留前 pending（供 Rust 侧软阈评估，与原 GET 快照同口径）。
/// 浮点比较：pending 本就由 `INCRBYFLOAT` 以 double 存储，故与既有存储一致（金额量级下 f64 误差可忽略）。
const BUDGET_ADMIT_LUA: &str = r#"
local n = #KEYS
local ttl = tonumber(ARGV[1])
local do_reserve = tonumber(ARGV[2])
local base = 2
local pendings = {}
local blocked = 0
for i = 1, n do
  local pending = tonumber(redis.call('GET', KEYS[i]) or '0')
  if pending < 0 then pending = 0 end
  pendings[i] = pending
  if blocked == 0 then
    local db_spent = tonumber(ARGV[base + (i - 1) * 3 + 1])
    local hard = tonumber(ARGV[base + (i - 1) * 3 + 2])
    if (db_spent + pending) >= hard then blocked = i end
  end
end
if blocked == 0 and do_reserve == 1 then
  for i = 1, n do
    local est = tonumber(ARGV[base + (i - 1) * 3 + 3])
    if est > 0 then
      redis.call('INCRBYFLOAT', KEYS[i], tostring(est))
      redis.call('EXPIRE', KEYS[i], ttl)
    end
  end
end
local res = { tostring(blocked) }
for i = 1, n do res[#res + 1] = tostring(pendings[i]) end
return res
"#;

/// in-flight 预留键的安全 TTL（秒）：进程崩溃后最迟 N 秒释放残留预留，防永久堵闸。
const PENDING_TTL_SECS: u64 = 300;

/// Redis key：`budget:pending:{scope_level}:{scope_id}`。
fn pending_key(scope_level: &str, scope_id: &str) -> String {
    format!("budget:pending:{}:{}", scope_level, scope_id)
}

/// 单层预算判级。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Ok,
    SoftExceeded,
    HardExceeded,
}

/// 给定已用额度与一条预算，判级。
/// 硬阈 = `amount × hard_threshold`（缺省 1.0）；软阈 = `amount × soft_threshold`（缺省不软告警）。
/// 边界取「≥ 即超」。
pub fn evaluate(spent: Decimal, b: &Budget) -> Verdict {
    let hard = b.amount * b.hard_threshold.unwrap_or(Decimal::ONE);
    if spent >= hard {
        return Verdict::HardExceeded;
    }
    if b.soft_threshold.is_some_and(|s| spent >= b.amount * s) {
        return Verdict::SoftExceeded;
    }
    Verdict::Ok
}

/// 一条软阈层的描述（供告警）。`window` = 该预算的重置窗口，决定告警幂等键的粒度。
#[derive(Debug, Clone)]
pub struct SoftLayer {
    pub budget_id: String,
    pub scope_level: String,
    pub scope_id: String,
    pub spent: Decimal,
    pub amount: Decimal,
    pub window: ResetWindow,
}

/// 分层判定结果（取最严）。
#[derive(Debug, Clone)]
pub enum Decision {
    Allow,
    Warn(Vec<SoftLayer>),
    Block {
        budget_id: String,
        scope_level: String,
        scope_id: String,
    },
    /// F10（审计 R8）：org 已配预算（明示成本控制），但本请求 `(provider, model)` 解析不到任何可计价
    /// 信号——这笔花费将以 `cost=NULL` 落账、被 `SUM(cost)` 天然剔除、**永不触发硬阈** = 无上限烧钱
    /// 通道。fail-closed 拒绝，而非放行（「绝不超收」不得退化成「绝不计费」）。
    BlockUnpriced {
        model: String,
    },
    /// A2/D1 fail-closed：PG 读预算失败且判定应拒绝（无法判定不放行）→ 拒绝而非放行。产生条件（见
    /// [`budget_read_should_fail_closed`]）：**已知有预算的 org 恒产生**（不静默漏钱，无视开关），或冷缓存/未知
    /// org 且 `FFLOCORE_BUDGET_FAIL_CLOSED` 开启。`dependency` = 故障依赖标识（仅入 trace/审计，不外泄客户端）。
    /// 网关映射 503（瞬时降级、可重试）。
    BlockDegraded {
        dependency: String,
    },
}

/// 纯聚合：给定各层 (预算, 已用) → 最终决定。任一层硬超即 Block（报该层）；否则收集软超层。
pub fn aggregate_decision(layers: Vec<(Budget, Decimal)>) -> Decision {
    let mut soft = Vec::new();
    for (b, spent) in layers {
        match evaluate(spent, &b) {
            Verdict::HardExceeded => {
                return Decision::Block {
                    budget_id: b.id,
                    scope_level: b.scope_level,
                    scope_id: b.scope_id,
                };
            }
            Verdict::SoftExceeded => soft.push(SoftLayer {
                window: ResetWindow::from_db(b.reset_window.as_deref()),
                budget_id: b.id,
                scope_level: b.scope_level,
                scope_id: b.scope_id,
                spent,
                amount: b.amount,
            }),
            Verdict::Ok => {}
        }
    }
    if soft.is_empty() {
        Decision::Allow
    } else {
        Decision::Warn(soft)
    }
}

/// D1（F25）：PG 读预算失败时是否 fail-closed（纯函数，可离线单测）。`known_has_budget` = 存在性缓存
/// 对本请求 scope 的判断（`Some(true)`=已知有预算 / `Some(false)`=已知无预算 / `None`=冷缓存未知）：
/// - `Some(true)` → **true**（fail-closed：有预算即已明示成本控制，PG 抖动期不得静默放行漏钱，无视全局开关）；
/// - `Some(false)` → **false**（fail-open：无预算 scope 无钱可漏，保可用性，无视全局开关）；
/// - `None` → 随 `global_fail_closed`（默认放行保可用；开则保守全局 fail-closed 覆盖未知 scope）。
fn budget_read_should_fail_closed(
    known_has_budget: Option<bool>,
    global_fail_closed: bool,
) -> bool {
    match known_has_budget {
        Some(has_budget) => has_budget,
        None => global_fail_closed,
    }
}

/// 存在性缓存键 = **一条预算自身的 scope 身份** `(scope_level, scope_id)`——与 `budget` 表的定义列一致，
/// 亦即 `budgets_for` 四个 OR 谓词各自的匹配槽位。**必须按预算 scope 槽位键，而非请求 tuple、也非仅 org**：
/// - 仅 org 键 → 同 org 下某无预算 scope 的成功空读会污染有预算 scope，致其误 fail-open（codex P2，太粗）；
/// - 请求完整 tuple 键 → 祖先级预算（org/team/project 级）覆盖众多后代 (team,project,vkey)，但只记住见过的
///   那个 tuple，另一未预热后代在 PG 故障时查不到、误 fail-open（codex P1，太细）。
///
/// 按预算 scope 槽位键则两头都对：org 级预算记 `("org", org_id)`，其所有后代请求查同一槽位命中。
type PresenceKey = (String, String);

/// 一次请求覆盖的 4 个预算 scope 槽位 `(scope_level, scope_id)`——与 `budgets_for` 的 4 个 OR 谓词一一对应
/// （org/team/project/virtual_key）。请求命中预算 ⟺ 这 4 槽中任一有预算行；存在性缓存即按这些槽位记录。
fn presence_slots(ctx: &BudgetContext) -> [PresenceKey; 4] {
    [
        ("org".to_string(), ctx.org.0.clone()),
        ("team".to_string(), ctx.team.0.clone()),
        ("project".to_string(), ctx.project.0.clone()),
        ("virtual_key".to_string(), ctx.vkey.0.clone()),
    ]
}

/// P1-6（承 P0-3 兜底半）：本请求的**计费量纲**——决定预算闸判「可计价」时看价目的哪个维度。
/// chat/图像走 token 价（默认 [`BillingDimension::Token`]）；视频按秒、TTS 按字符标的用非 token 维度，
/// 让闸认识「按秒/按字符也可计价——当请求带对应量纲时」，解 P0-3 codex ①（Veo 带 duration 会落非 NULL
/// 成本却被 token-only 判定误拦 402）。**与计量 sink 的三选一量纲（token `cost` / `generation_cost` /
/// `character_cost`）严格对齐**，保「闸判可计价 ⟺ sink 会落非 NULL 成本」不变量（见 [`dimension_priceable`]）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BillingDimension {
    /// token 计费（chat + 图像）：可计价 ⟺ token 价 [`crate::cost::is_priceable`]。默认（零行为变更）。
    #[default]
    Token,
    /// 按秒计费（视频 Veo）：可计价 ⟺ 价有 `output_per_second` **且** 本请求带时长（`has_duration=true`）。
    /// 不带时长 → sink 落 `billed_seconds=None` → `cost=NULL` 烧钱通道 → 仍 fail-closed 拦（不裸放行）。
    PerSecond { has_duration: bool },
    /// 按字符计费（文生音 TTS）：可计价 ⟺ 价有 `output_per_character`（同步 handler 恒带朗读文本）。
    PerCharacter,
}

/// P1-6：给定计费量纲与价目，判该请求是否「可计价」（预算闸放行的前提；不可计价 ⟺ `BlockUnpriced` 烧钱拦）。
/// **镜像计量 sink 的量纲三选一有价信号**——token 走 [`crate::cost::is_priceable`]（⟺ `cost()=Some`）、
/// 按秒走 `output_per_second`（⟺ `generation_cost()=Some`）、按字符走 `output_per_character`
/// （⟺ `character_cost()=Some`）。按秒额外要求本请求带时长：不带 → sink 无从按秒计 → `cost=NULL`，
/// 故此时判不可计价、fail-closed 拦（否则重开 P0-3 的无上限烧钱洞）。
pub fn dimension_priceable(
    dim: &BillingDimension,
    p: &fflocore_discovery::pricing::Pricing,
) -> bool {
    match dim {
        BillingDimension::Token => crate::cost::is_priceable(p),
        BillingDimension::PerSecond { has_duration } => {
            *has_duration && p.output_per_second.is_some()
        }
        BillingDimension::PerCharacter => p.output_per_character.is_some(),
    }
}

/// 本次请求的预算上下文（由 ingress 从 `TenantContext` 取）。
pub struct BudgetContext {
    pub org: OrgId,
    pub team: TeamId,
    pub project: ProjectId,
    pub vkey: VirtualKeyId,
    /// F10：客户端请求的 model（入口面、路由改写前）——未定价 fail-closed 判定用。
    pub model: String,
    /// F10：确定性 provider（活配置单 provider 模型才 `Some`，见 gateway `single_provider_for`）；
    /// `None`（failover 链/未知）按空串查价，与 sink 落账同口径。
    pub provider: Option<String>,
    /// 别名价格继承：`model` 是「虚拟别名」（如 `claude-sonnet-5`）时，其主 provider 上游真名
    /// （如 `deepseek-v4-flash`，见 gateway `upstream_model_for`）。**别名自身无价**时据此回落上游查价，
    /// 与 sink 落账、展示侧同口径；`None` = 别名即真名（无需回落）。真名/upstream 均无价才判 fail-closed。
    pub upstream_model: Option<String>,
    /// P1-6：本请求计费量纲（默认 [`BillingDimension::Token`]，chat/图像零行为变更）。视频按秒/TTS 按字符
    /// 标的据此让闸认识其可计价性（见 [`dimension_priceable`]）。
    pub billing_dimension: BillingDimension,
}

/// F9（审计 R8）：in-flight 预留注册表——key=(scope_level, scope_id)，值=未落账的预留额。
/// 闸在**同一把锁内**完成「判定 + 预留」，并发 admit 互相可见，堵 check-then-act 竞态。
/// **单实例语义**（in-process；多副本部署各自独立预留，与 P2b.3 限流「v1 假设单实例/主从」同口径）。
type PendingMap = std::sync::Mutex<std::collections::HashMap<(String, String), Decimal>>;

/// F9：一次放行的预留凭据（RAII）——落账可见后（或请求终止时）drop 归还预留额。
/// 持有期 = 闸放行 → 账本行写入完成；归还时机由 ingress 控制（move 进 metering spawn 闭包尾部）。
pub struct BudgetReservation {
    /// 进程内路径（v1 单实例，无 Redis 时使用）。
    pending: Arc<PendingMap>,
    entries: Vec<((String, String), Decimal)>,
    /// 分布式路径（v2 多副本，有 Redis 时使用；drop 时异步 DECR）。
    redis_pending: Vec<(redis::aio::ConnectionManager, String, Decimal)>,
}

impl Drop for BudgetReservation {
    fn drop(&mut self) {
        // 进程内路径（v1）：同步归还。
        if !self.entries.is_empty() {
            let mut map = match self.pending.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            for (key, amount) in self.entries.drain(..) {
                if let Some(v) = map.get_mut(&key) {
                    *v -= amount;
                    if *v <= Decimal::ZERO {
                        map.remove(&key);
                    }
                }
            }
        }
        // Redis 分布式路径（v2）：异步 DECR，进程崩溃时 TTL 兜底。
        if !self.redis_pending.is_empty() {
            let entries = std::mem::take(&mut self.redis_pending);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let script = redis::Script::new(PENDING_DECR_LUA);
                    for (mut conn, key, amount) in entries {
                        let decr = format!("-{amount}");
                        let _: redis::RedisResult<String> =
                            script.key(&key).arg(&decr).invoke_async(&mut conn).await;
                    }
                });
            }
            // 无 runtime（测试 / 进程退出）：跳过 DECR，TTL 自然过期归还。
        }
    }
}

impl std::fmt::Debug for BudgetReservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BudgetReservation")
            .field("entries", &self.entries)
            .finish()
    }
}

/// 预算闸抽象（gateway 经 `dyn` 注入；离线可 mock 出 402/放行）。
#[async_trait]
pub trait BudgetGate: Send + Sync {
    /// 检查四层预算；软超 → 幂等告警（内部完成 insert + notify）；返回 Allow / Warn / Block。
    async fn check(&self, ctx: &BudgetContext) -> Decision;

    /// F9（审计 R8）：判定 + 原子预留。放行（Allow/Warn）时返回 `Some(BudgetReservation)`——持有期内
    /// 该请求的估算成本对并发 admit 可见（同锁判定，堵「N 并发读同一 pre-spend 快照全过闸」）；
    /// 账本行落库后 drop 归还。默认实现 = 纯判定无预留（mock / 不支持预留的实现向后兼容）。
    async fn admit(&self, ctx: &BudgetContext) -> (Decision, Option<BudgetReservation>) {
        (self.check(ctx).await, None)
    }

    /// D1（F25）后续：预算**写入侧**同步存在性缓存槽位，收紧「缓存只由成功读刷新」的陈旧窗——预算增删后
    /// 立即把对应 `(scope_level, scope_id)` 槽位置为最新态（新增→`true`、删除→`false`），使随后即便撞 PG 读
    /// 故障也据最新态判定（新增预算 fail-closed 不漏钱、删除预算 fail-open 不误拒），不必等下一次成功读。
    /// 由 admin 预算 set/delete handler 在写 PG 成功后调用。默认 no-op（mock / 无缓存实现向后兼容）。
    fn note_budget_write(&self, _scope_level: &str, _scope_id: &str, _has_budget: bool) {}

    /// 路由改写后复检（gateway 用）：改写目标 effective model 在本 org 下计费口径是否「可放行」。org 无预算
    /// → true（不拦）；org 有预算且 effective 可计价（含币种）→ true；org 有预算但 effective 不可计价 → false
    /// （调用方回落入口——否则无价改写目标让 cost=NULL 逃逸预算 SUM，同 preadmit F10、补在路由这侧）。
    /// **无副作用**：只读 `budgets_for`，不查 spent、不预留、不软阈告警。默认 true（mock / 无预算实现向后兼容）。
    async fn reroute_priceable(&self, _ctx: &BudgetContext) -> bool {
        true
    }
}

/// 生产实现：经 `OrgScope` 读预算 + 窗口已用 → `aggregate_decision`；软超在此幂等告警。
pub struct DbBudgetEnforcer {
    store: TenantStore,
    notifier: Arc<dyn Notifier>,
    /// 部署币种（v1 单一；预算与账本 cost 同币种，跨币种留账）。
    currency: String,
    /// F10：价目录共享热槽（与 `DbMeteringSink` / 展示**共享同一** [`SharedResolver`] 句柄，保证「闸的判定」
    /// 与「账本的计价」同口径，且上传 overlay 后一次热换三处全见——`check_inner` 每次 `load()` 取当前生效价）。
    resolver: SharedResolver,
    /// v1 进程内 in-flight 注册表（无 Redis 时使用；有 Redis 时仍保留供构造 `BudgetReservation` 字段）。
    pending: Arc<PendingMap>,
    /// v2 分布式 in-flight 预留（多副本）：`Some` = 有 `FFLOCORE_REDIS_URL`，用 Redis `INCRBYFLOAT`
    /// 跨副本协调预算预留；`None` = fallback 进程内注册表（单实例/v1 语义，不破坏既有部署）。
    redis_conn: Option<redis::aio::ConnectionManager>,
    /// 全局 fail-closed 开关（默认 false）：**仅裁定「冷缓存 / 从未成功读过预算」的未知 scope**——PG 读失败时
    /// 是保守拒绝（`BlockDegraded`）还是放行。由 `FFLOCORE_BUDGET_FAIL_CLOSED` 经网关注入。
    ///
    /// D1（F25）：**「已知有预算」的 scope 在 PG 读失败时恒 fail-closed，无视此开关**（不静默漏钱）；
    /// **「已知无预算」的 scope 恒 fail-open，无视此开关**（无钱可漏，保可用性）。二者据 [`Self::budget_presence`]
    /// 存在性缓存区分；此开关只决定两者之外的冷缓存/未知 scope。判定逻辑见 [`budget_read_should_fail_closed`]。
    /// 注：Redis 原子预留失败仍退回进程内判定（硬阈据已读 db_spent 仍执法），非本开关范围。
    fail_closed: bool,
    /// D1（F25）：预算 scope 槽位 [`PresenceKey`] `(scope_level, scope_id)` → 「最近一次成功读到该槽位有没有
    /// 预算行」的存在性缓存。PG 读预算 `Err` 时无法就地区分「无预算」与「有预算但读失败」（`budgets_for` 两种
    /// 情况都不返回行），故据此缓存：查请求的 4 个 [`presence_slots`]，任一已知有预算 → fail-closed、全部已知
    /// 无预算 → fail-open、否则冷缓存由开关裁定。成功读时按各槽位刷新；预算闸每个计价请求热路径高频调用，活跃
    /// scope 几乎即时预热。规模上界 = 活跃 (org+team+project+vkey) scope 数（有界，无需淘汰）。**键为预算 scope
    /// 槽位而非请求 tuple、亦非仅 org** 的原因见 [`PresenceKey`]（codex P2 太粗污染 / P1 太细漏祖先覆盖）。
    ///
    /// 陈旧窗收紧（承 codex P2 follow-up）：缓存由**成功读**刷新，**且由预算写入侧** [`BudgetGate::note_budget_write`]
    /// 同步——admin `set_budget`/`delete_budget` handler 写 PG 成功后立即置对应槽位最新态（增→`true`/删→`false`），
    /// 故预算增删后即便撞 PG 读故障也据最新态判定（不必等下一次成功读）。残留仅：多副本时他副本进程内缓存
    /// 不共享此写（beta 强制单副本 D4，不适用）；播种走 store 不经 handler，但发生在 bootstrap 服务前、缓存尚空、
    /// 无陈旧可言。播种/多副本仍走「成功读刷新」兜底，且始终**严格优于**改前「PG 读失败一律 fail-open」。
    budget_presence: Arc<std::sync::RwLock<std::collections::HashMap<PresenceKey, bool>>>,
}

impl DbBudgetEnforcer {
    pub fn new(
        store: TenantStore,
        notifier: Arc<dyn Notifier>,
        currency: String,
        resolver: SharedResolver,
        redis_conn: Option<redis::aio::ConnectionManager>,
    ) -> Self {
        Self {
            store,
            notifier,
            currency,
            resolver,
            pending: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            redis_conn,
            fail_closed: false,
            budget_presence: Arc::new(std::sync::RwLock::new(std::collections::HashMap::new())),
        }
    }

    /// 全局 fail-closed 开关（链式）：仅裁定冷缓存/未知 scope（见 [`Self::fail_closed`]）。
    pub fn with_fail_closed(mut self, fail_closed: bool) -> Self {
        self.fail_closed = fail_closed;
        self
    }

    /// D1（F25）：把一次**成功读**的结果按预算 scope 槽位刷入存在性缓存（成功读路径调用）。`budgets_for`
    /// 返回本请求 4 槽位中命中的预算行（空 = 4 槽全无预算）。对请求的每个 [`presence_slots`] 槽位：命中集里
    /// 有它 → 记 `true`、没有 → 记 `false`。据此 org 级预算命中所有后代请求都记 `("org", org_id)=true`；某无
    /// 预算子 scope 的空读只把自己那几个子槽位记 false、**不碰祖先槽位**（不污染，codex P2/P1 两头都对）。
    /// 读多写少：先读锁探测，全部已是目标值则免抢写锁（热路径避免写锁争用）。
    fn remember_read(&self, ctx: &BudgetContext, budgets: &[Budget]) {
        use std::collections::HashSet;
        let present: HashSet<(&str, &str)> = budgets
            .iter()
            .map(|b| (b.scope_level.as_str(), b.scope_id.as_str()))
            .collect();
        let updates: Vec<(PresenceKey, bool)> = presence_slots(ctx)
            .into_iter()
            .map(|(lvl, id)| {
                let has = present.contains(&(lvl.as_str(), id.as_str()));
                ((lvl, id), has)
            })
            .collect();
        {
            let map = self
                .budget_presence
                .read()
                .unwrap_or_else(|p| p.into_inner());
            if updates.iter().all(|(k, v)| map.get(k).copied() == Some(*v)) {
                return; // 全无变化：免写锁
            }
        }
        let mut map = self
            .budget_presence
            .write()
            .unwrap_or_else(|p| p.into_inner());
        for (k, v) in updates {
            map.insert(k, v);
        }
    }

    /// D1（F25）后续：预算写入侧直接置单个 scope 槽位的存在性（见 [`BudgetGate::note_budget_write`]）。
    /// 读多写少：值未变则免抢写锁。
    fn set_presence(&self, scope_level: &str, scope_id: &str, has_budget: bool) {
        let key = (scope_level.to_string(), scope_id.to_string());
        {
            let map = self
                .budget_presence
                .read()
                .unwrap_or_else(|p| p.into_inner());
            if map.get(&key).copied() == Some(has_budget) {
                return;
            }
        }
        let mut map = self
            .budget_presence
            .write()
            .unwrap_or_else(|p| p.into_inner());
        map.insert(key, has_budget);
    }

    /// 可计价判定单一真源（F10，含币种闸）：给定 (provider, model, upstream, 量纲)，**落账实际会用的那份价目**
    /// （由 [`crate::cost::effective_pricing`] 选出，与 `sink` 写侧同一个函数）是否可计价且币种 == 预算币种。
    ///
    /// ⚠️ 判据必须是「**落账会用的那一份**」，不是「别名或上游任一命中」——后者是本闸的原实现，会让
    /// `claude-haiku-4-5`（别名侧命中 Anthropic 种子 USD 价、上游 `deepseek-v4-flash` 命中人民币原生价）
    /// 凭上游那半放行，落账却按别名的 USD 记账，于是被 `WHERE currency=$3` 剔除、永不触硬阈——正是本闸
    /// 要堵的那条路，闸自己开了后门。
    ///
    /// 跨币种视同不可计价——否则该花费以另一币种落库、被预算 `WHERE currency=$3` 的 SUM 天然剔除、
    /// 永不触硬阈（项目无汇率层，方向安全堵逃逸）。
    /// `check_inner`（入口预算闸）与 `reroute_priceable`（路由改写后复检）共用，保证两处口径逐字一致。
    fn model_priceable(&self, ctx: &BudgetContext) -> bool {
        let lib = self.resolver.load();
        let provider = ctx.provider.as_deref().unwrap_or("");
        crate::cost::effective_pricing(&ctx.model, ctx.upstream_model.as_deref(), |m| {
            lib.resolve(provider, m).capability.pricing
        })
        .as_ref()
        .is_some_and(|p| {
            dimension_priceable(&ctx.billing_dimension, p)
                && crate::sink::currency_str(p.currency) == self.currency.as_str()
        })
    }

    /// 判定主体（`check`/`admit` 共用）。`reserve=true` 时放行（Allow/Warn）即按各层「历史最大单笔
    /// 成本」预留 in-flight 估算（F9）：
    /// - **有 Redis**（v2 多副本）：pipeline GET 各 scope 的分布式预留 → 决策 → 若放行则 Lua
    ///   `INCRBYFLOAT + EXPIRE`；`BudgetReservation` drop 时异步 DECR 归还（TTL 兜底崩溃场景）。
    /// - **无 Redis**（v1 单实例）：沿用同锁「判定+预留」原子路径。
    ///
    /// 估算冷启动界限：org 无历史行 → max_cost=0、首波并发无预留保护（之后即校准）。Redis 故障
    /// fail-open：pending 视为 0 继续判定（略宽松，比拦截整条服务更合理）。
    async fn check_inner(
        &self,
        ctx: &BudgetContext,
        reserve: bool,
    ) -> (Decision, Option<BudgetReservation>) {
        let scope = self.store.scope(ctx.org.clone());
        // 读本 scope 的预算。成功读（含读到空）刷新该 scope 存在性缓存（D1）；无预算 → fail-open 放行；读失败
        // → 据存在性缓存判 fail-closed（已知有预算，不静默漏钱）/ fail-open（已知无预算 / 冷缓存且开关关）。
        let budgets = match scope.budgets_for(&ctx.team, &ctx.project, &ctx.vkey).await {
            Ok(b) if !b.is_empty() => {
                self.remember_read(ctx, &b);
                b
            }
            Ok(_) => {
                self.remember_read(ctx, &[]);
                return (Decision::Allow, None);
            }
            Err(e) => {
                // D1（F25）：PG 读预算失败。`budgets_for` 的 `Err` 无法就地区分「无预算」与「有预算但读失败」，
                // 故查本请求的 4 个预算 scope 槽位 (org/team/project/vkey)：任一已知有预算 → fail-closed（含祖先
                // 级如 org 级预算，无视开关，不静默漏钱）；全部已知无预算 → fail-open（无视开关，不受影响）；否则
                // 冷缓存/未知（有槽位从未成功读过）→ 由全局 `FFLOCORE_BUDGET_FAIL_CLOSED` 裁定。
                let known_has_budget = {
                    let map = self
                        .budget_presence
                        .read()
                        .unwrap_or_else(|p| p.into_inner());
                    let mut any_true = false;
                    let mut any_unknown = false;
                    for slot in presence_slots(ctx) {
                        match map.get(&slot).copied() {
                            Some(true) => any_true = true,
                            Some(false) => {}
                            None => any_unknown = true,
                        }
                    }
                    if any_true {
                        Some(true)
                    } else if any_unknown {
                        None
                    } else {
                        Some(false)
                    }
                };
                if budget_read_should_fail_closed(known_has_budget, self.fail_closed) {
                    tracing::warn!(
                        error = %e, org = %ctx.org.0, known_has_budget = ?known_has_budget,
                        "预算读取失败，fail-closed 拒绝（D1：有预算 org 或全局开关）"
                    );
                    metrics::counter!(
                        names::BUDGET_FAILOPEN_TOTAL,
                        names::L_REASON => "budget_read_failclosed",
                    )
                    .increment(1);
                    return (
                        Decision::BlockDegraded {
                            dependency: "budget_store".to_string(),
                        },
                        None,
                    );
                }
                tracing::warn!(error = %e, org = %ctx.org.0, "预算读取失败，fail-open 放行（无预算 org / 冷缓存且开关关）");
                // 把静默 fail-open 升格为可观测信号：PG 故障期缓存命中流量无预算闸+无账本，需告警。
                metrics::counter!(
                    names::BUDGET_FAILOPEN_TOTAL,
                    names::L_REASON => "budget_read",
                )
                .increment(1);
                return (Decision::Allow, None);
            }
        };
        // F10（审计 R8）：org 已配预算，但本请求 (provider, model) 无任何可计价信号 → 这笔花费将以
        // cost=NULL 落账、被 SUM(cost) 天然剔除、永不触发硬阈（无上限烧钱通道）→ fail-closed 拒绝。
        // 与 sink 同口径：provider 空时按空串查价（is_priceable=false ⟺ cost() 必 None）。
        // `load()` 取共享热槽当前快照——与 sink 同口径、且 overlay 改价后免重启即对预算闸（F10）生效。
        // 别名价格继承（与 sink 落账、展示侧同口径）：先按入口别名查价，命中即用（显式别名 overlay 价优先）；
        // 别名无价且它是虚拟别名（`upstream_model=Some`）→ 回落上游真名查价，`claude-sonnet-5` 等自动继承
        // 其后端价。仅当别名与上游**双双无价**才判 fail-closed（真·无价通道，非「别名没单独配价」误伤）。
        // 快照句柄限在本块内算出 owned bool 即 drop（不跨下方预算 DB 查询 await 持有）。
        // P1-6：按本请求计费量纲判可计价（token / 按秒+带时长 / 按字符），镜像 sink 三选一量纲。默认
        // `Token` 即改前 token-only 口径，chat/图像零行为变更；视频 Veo（PerSecond）带 duration、TTS
        // （PerCharacter）配了每字符价才认可计价，解 P0-3 codex ①（Veo 会落非 NULL 成本却被误拦 402）。
        // F10 可计价闸（含币种闸，见 `model_priceable`）：org 已配预算但（含上游回落）无可计价信号（无价 /
        // 跨币种）→ 该花费 cost=NULL 逃逸 SUM → fail-closed 拒绝。与 `reroute_priceable`（路由改写后复检）共用同一真源。
        let has_price = self.model_priceable(ctx);
        if !has_price {
            tracing::warn!(
                model = %ctx.model,
                org = %ctx.org.0,
                "未定价模型撞预算闸：org 配了预算但模型（含上游回落）无可计价信号，fail-closed 拒绝（F10）"
            );
            return (
                Decision::BlockUnpriced {
                    model: ctx.model.clone(),
                },
                None,
            );
        }
        // 各层取（窗口已用, 全时段最大单笔成本=预留估算源）。PERF：各层的 `SUM(cost)` 聚合互不依赖，
        // 改**并发** await（`join_all`）把「≤4 层 × 一次往返」的串行叠加压成单次往返延迟——预算闸在每个
        // 计价请求的热路径上，串行 N 往返是可测的尾延迟。`join_all` **保序**（跳过无法解析 scope_level
        // 的行后仍按原顺序），故下方 `rkeys` / `ests` / Lua ARGV 的按序对应关系不变。并发度有上界（预算
        // 至多四层 org/team/project/vkey），故峰值 PG 连接占用 ≤4/请求，非无界。
        let scope_ref = &scope;
        let currency: &str = &self.currency;
        let layer_futs = budgets.into_iter().filter_map(|b| {
            let bscope = BudgetScope::from_db_str(&b.scope_level)?;
            let window = ResetWindow::from_db(b.reset_window.as_deref());
            Some(async move {
                // 保留 `Result`——**已用额度**查询失败绝不静默当 0（见下方 fail-closed）。
                let res = scope_ref
                    .spent_and_max_in_window(bscope, &b.scope_id, window, currency)
                    .await;
                (b, res)
            })
        });
        // D1 对齐：**已用额度**查询失败也 fail-closed。此前 `unwrap_or((0, None))` 把失败静默当「已花 0」
        // → 所有层判 Allow、硬预算 fail-open，恰在 PG 抖动/连接池耗尽（负载最高、最该拦）时漏钱。到此
        // `budgets` 已非空（org 确有预算，见上方 `Ok(b) if !b.is_empty()` 分支），故任一层查询失败即**无条件**
        // BlockDegraded（不看 presence/开关——已确认有预算），与 `budgets_for` 读失败的 fail-closed 同律。
        let mut with_spent: Vec<(Budget, Decimal, Option<Decimal>)> = Vec::new();
        for (b, res) in futures::future::join_all(layer_futs).await {
            match res {
                Ok((spent, max_cost)) => with_spent.push((b, spent, max_cost)),
                Err(e) => {
                    tracing::warn!(
                        error = %e, org = %ctx.org.0,
                        "预算已用额度查询失败，fail-closed 拒绝（D1：不静默当已花 0）"
                    );
                    metrics::counter!(
                        names::BUDGET_FAILOPEN_TOTAL,
                        names::L_REASON => "budget_spent_failclosed",
                    )
                    .increment(1);
                    return (
                        Decision::BlockDegraded {
                            dependency: "budget_store".to_string(),
                        },
                        None,
                    );
                }
            }
        }
        // 预留估算向量（各层 scope_key → max_cost）。
        let ests: Vec<((String, String), Decimal)> = with_spent
            .iter()
            .map(|(b, _, max)| {
                (
                    (b.scope_level.clone(), b.scope_id.clone()),
                    max.unwrap_or(Decimal::ZERO),
                )
            })
            .collect();

        // F9 v2（Redis 分布式路径，审计 HIGH #1）：单条 Lua 原子「检查 + 预留」——读各层 pending、判硬阈、
        // 放行才 INCR，消除原「pipeline GET → Rust 判定 → 分步 INCR」的 TOCTOU（并发 admit 各读同一
        // pending 快照都过硬阈再各自 INCR → 超支硬预算）。镜像限流器 CHECK_LUA 的原子 check+incr 范式。
        if let Some(redis_conn) = &self.redis_conn {
            let mut conn = redis_conn.clone();
            let n = with_spent.len();
            let rkeys: Vec<String> = with_spent
                .iter()
                .map(|(b, _, _)| pending_key(&b.scope_level, &b.scope_id))
                .collect();
            // KEYS = 各层 pending 键；ARGV = [ttl, reserve, (db_spent, hard, est) × n]。
            let script = redis::Script::new(BUDGET_ADMIT_LUA);
            let mut inv = script.prepare_invoke();
            for rk in &rkeys {
                inv.key(rk);
            }
            inv.arg(PENDING_TTL_SECS).arg(i32::from(reserve));
            for (b, spent, max) in &with_spent {
                let hard = b.amount * b.hard_threshold.unwrap_or(Decimal::ONE);
                let est = max.unwrap_or(Decimal::ZERO).max(Decimal::ZERO);
                inv.arg(spent.to_string())
                    .arg(hard.to_string())
                    .arg(est.to_string());
            }
            let result: redis::RedisResult<Vec<String>> = inv.invoke_async(&mut conn).await;

            // 解析：blocked=0 放行 / =i 第 i 层硬超；pendings = 各层预留前快照（软阈评估用）。
            // Redis 故障 / 异常返回 → fail-open（pending=0、仅 db_spent 判定、不预留，与原路径同口径）。
            let (blocked_layer, pendings, redis_ok) = match &result {
                Ok(res) if res.len() > n => {
                    let blocked: usize = res[0].parse().unwrap_or(0);
                    let pendings: Vec<Decimal> = res[1..=n]
                        .iter()
                        .map(|s| {
                            s.parse::<Decimal>()
                                .unwrap_or(Decimal::ZERO)
                                .max(Decimal::ZERO)
                        })
                        .collect();
                    let bl = if blocked >= 1 && blocked <= n {
                        Some(blocked - 1)
                    } else {
                        None
                    };
                    (bl, pendings, true)
                }
                _ => {
                    if let Err(e) = &result {
                        tracing::warn!(error = %e, "预算 Redis 原子判定失败，fail-open（pending=0）");
                    } else {
                        tracing::warn!("预算 Redis 原子判定返回异常，fail-open（pending=0）");
                    }
                    // 多副本在途预留保护失效——升格为可观测信号（各副本同时 fail-open 可放大 M 倍）。
                    metrics::counter!(
                        names::BUDGET_FAILOPEN_TOTAL,
                        names::L_REASON => "redis_pending",
                    )
                    .increment(1);
                    (None, vec![Decimal::ZERO; n], false)
                }
            };

            let (decision, reservation) = if let Some(idx) = blocked_layer {
                let (b, _, _) = &with_spent[idx];
                (
                    Decision::Block {
                        budget_id: b.id.clone(),
                        scope_level: b.scope_level.clone(),
                        scope_id: b.scope_id.clone(),
                    },
                    None,
                )
            } else {
                // 放行：Lua 已在 reserve=1 且未阻断时原子 INCR 预留；这里据 est>0 组装 RAII 归还凭据。
                // fail-open（redis_ok=false）时并未真正预留，故不组装，避免 drop 时多减一笔。
                let reservation = if reserve && redis_ok {
                    let mut redis_entries = Vec::new();
                    for ((_, _, max), rkey) in with_spent.iter().zip(rkeys.iter()) {
                        let est = max.unwrap_or(Decimal::ZERO).max(Decimal::ZERO);
                        if est > Decimal::ZERO {
                            redis_entries.push((conn.clone(), rkey.clone(), est));
                        }
                    }
                    (!redis_entries.is_empty()).then(|| BudgetReservation {
                        pending: self.pending.clone(),
                        entries: Vec::new(),
                        redis_pending: redis_entries,
                    })
                } else {
                    None
                };
                let layers: Vec<(Budget, Decimal)> = with_spent
                    .into_iter()
                    .zip(pendings.iter())
                    .map(|((b, spent, _), &p)| (b, spent + p))
                    .collect();
                (aggregate_decision(layers), reservation)
            };

            // 软超告警（首次幂等 notify；硬超/Allow 不进此分支）。
            if let Decision::Warn(ref layers) = decision {
                for l in layers {
                    let ws = window_start(l.window);
                    match scope.record_budget_alert(&l.budget_id, ws, "soft").await {
                        Ok(true) => {
                            self.notifier
                                .notify(BudgetAlert {
                                    org_id: ctx.org.0.clone(),
                                    scope_level: l.scope_level.clone(),
                                    scope_id: l.scope_id.clone(),
                                    budget_id: l.budget_id.clone(),
                                    spent: l.spent.to_string(),
                                    amount: l.amount.to_string(),
                                })
                                .await;
                        }
                        Ok(false) => {}
                        Err(e) => tracing::warn!(error = %e, "告警幂等记录失败（跳过本次告警）"),
                    }
                }
            }
            return (decision, reservation);
        }

        // F9 v1（进程内路径）：同一把锁内「判定 + 预留」原子完成——第 k 个并发 admit 必见前 k−1 个的预留。
        // （PG 快照仍可旧——已完成请求的预留要等账本行写入后才归还，故新旧衔接无空窗。）
        let (decision, reservation) = {
            let mut map = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let layers: Vec<(Budget, Decimal)> = with_spent
                .into_iter()
                .map(|(b, spent, _)| {
                    let key = (b.scope_level.clone(), b.scope_id.clone());
                    let pending = map.get(&key).copied().unwrap_or(Decimal::ZERO);
                    (b, spent + pending)
                })
                .collect();
            let decision = aggregate_decision(layers);
            let reservation = if reserve
                && !matches!(
                    decision,
                    Decision::Block { .. } | Decision::BlockUnpriced { .. }
                ) {
                let mut entries = Vec::with_capacity(ests.len());
                for (key, est) in ests {
                    if est > Decimal::ZERO {
                        *map.entry(key.clone()).or_insert(Decimal::ZERO) += est;
                        entries.push((key, est));
                    }
                }
                (!entries.is_empty()).then(|| BudgetReservation {
                    pending: self.pending.clone(),
                    entries,
                    redis_pending: Vec::new(),
                })
            } else {
                None
            };
            (decision, reservation)
        };
        // 软超：逐层幂等告警（首次才 notify）。spent 含 in-flight 预留 = 保守方向（提早预警）。
        if let Decision::Warn(layers) = &decision {
            for l in layers {
                // 幂等键的窗口起点按**该层预算自己的** reset_window 算（daily→日初 / monthly→月初）——
                // 否则 daily 预算会被月初键压成「一月一次」（codex 复核 P2）。
                let ws = window_start(l.window);
                match scope.record_budget_alert(&l.budget_id, ws, "soft").await {
                    Ok(true) => {
                        self.notifier
                            .notify(BudgetAlert {
                                org_id: ctx.org.0.clone(),
                                scope_level: l.scope_level.clone(),
                                scope_id: l.scope_id.clone(),
                                budget_id: l.budget_id.clone(),
                                spent: l.spent.to_string(),
                                amount: l.amount.to_string(),
                            })
                            .await;
                    }
                    Ok(false) => {} // 本窗口已告警
                    Err(e) => tracing::warn!(error = %e, "告警幂等记录失败（跳过本次告警）"),
                }
            }
        }
        (decision, reservation)
    }
}

#[async_trait]
impl BudgetGate for DbBudgetEnforcer {
    async fn check(&self, ctx: &BudgetContext) -> Decision {
        self.check_inner(ctx, false).await.0
    }

    /// F9：判定 + 同锁原子预留（见 [`Self::check_inner`]）。
    async fn admit(&self, ctx: &BudgetContext) -> (Decision, Option<BudgetReservation>) {
        self.check_inner(ctx, true).await
    }

    /// D1（F25）后续：预算写入侧同步存在性缓存槽位（收紧陈旧窗，见 trait 文档）。
    fn note_budget_write(&self, scope_level: &str, scope_id: &str, has_budget: bool) {
        self.set_presence(scope_level, scope_id, has_budget);
    }

    /// 路由改写后复检（见 trait 文档）：仅当 org 有预算才判改写目标可计价；无副作用（`budgets_for` 只读）。
    async fn reroute_priceable(&self, ctx: &BudgetContext) -> bool {
        let scope = self.store.scope(ctx.org.clone());
        match scope.budgets_for(&ctx.team, &ctx.project, &ctx.vkey).await {
            Ok(b) if !b.is_empty() => self.model_priceable(ctx),
            // 确认无预算 → 无需拦，保留改写（降本路由照常生效）。
            Ok(_) => true,
            // 读失败 → **无法确认有无预算 → 回落入口**（D1 同律：不能确认时不放过钱路）。此处「拦」的代价
            // 极低：不是拒绝请求，只是退回入口模型——它刚在 preadmit 过完 F10 可计价闸与预算判定，必定安全。
            // 若此时保留改写而目标恰不可计价，其成本就以 cost=NULL 逃逸硬阈，正是本闸要堵的那条路。
            // 代价仅为 PG 抖动期间暂失降本改写（成本略升、语义不变），远轻于漏钱。
            Err(e) => {
                tracing::warn!(
                    error = %e, org = %ctx.org.0,
                    "路由改写复检读预算失败 → 回落入口模型（不确认即不放过钱路）"
                );
                false
            }
        }
    }
}

/// 软阈告警幂等键的窗口起点（按预算的 reset_window 粒度）：daily→当日 0 点 / monthly→当月 1 号 0 点 /
/// none→固定纪元（不重置 = 一次性键）。**对齐 Asia/Shanghai（UTC+8）**——与 `spent_in_window` 的
/// `date_trunc(..., now() AT TIME ZONE 'Asia/Shanghai')` 聚合窗口同一边界：取上海本地零点再转 UTC，
/// 故键恰在上海日/月界翻新（修 F5：原用 `Utc::now()` 会在 UTC 16:00–24:00 与上海日界错位、致边界附近
/// 软阈告警重复/漏发）。用 `FixedOffset` 不引 chrono-tz（中国全境恒为 UTC+8，无夏令时）。
fn window_start(window: ResetWindow) -> chrono::DateTime<chrono::Utc> {
    use chrono::{Datelike, FixedOffset, TimeZone, Utc};
    let sh = FixedOffset::east_opt(8 * 3600).expect("UTC+8 偏移合法");
    let now = Utc::now().with_timezone(&sh);
    let local = match window {
        ResetWindow::Daily => sh.with_ymd_and_hms(now.year(), now.month(), now.day(), 0, 0, 0),
        ResetWindow::Monthly => sh.with_ymd_and_hms(now.year(), now.month(), 1, 0, 0, 0),
        // none：不重置 = 一次性固定键（取上海纪元；语义无关紧要，仅需常量稳定）。
        ResetWindow::None => sh.with_ymd_and_hms(1970, 1, 1, 0, 0, 0),
    };
    local
        .single()
        .map(|t| t.with_timezone(&Utc))
        .unwrap_or_else(Utc::now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn budget(amount: Decimal, soft: Option<Decimal>, hard: Option<Decimal>) -> Budget {
        Budget {
            id: "b".into(),
            org_id: "o".into(),
            scope_level: "team".into(),
            scope_id: "t".into(),
            amount,
            used: dec!(0),
            reset_window: Some("monthly".into()),
            soft_threshold: soft,
            hard_threshold: hard,
        }
    }

    /// 存在性缓存测试用：造一条指定 scope 槽位的预算行（金额/阈值无关，Err 路径在读阈前即判定）。
    fn budget_at(scope_level: &str, scope_id: &str) -> Budget {
        Budget {
            id: format!("{scope_level}:{scope_id}"),
            org_id: "o".into(),
            scope_level: scope_level.into(),
            scope_id: scope_id.into(),
            amount: dec!(100),
            used: dec!(0),
            reset_window: Some("monthly".into()),
            soft_threshold: None,
            hard_threshold: None,
        }
    }

    #[test]
    fn under_soft_is_ok() {
        let b = budget(dec!(100), Some(dec!(0.8)), Some(dec!(1.0)));
        assert_eq!(evaluate(dec!(79.99), &b), Verdict::Ok);
    }

    #[test]
    fn at_soft_threshold_is_soft() {
        let b = budget(dec!(100), Some(dec!(0.8)), Some(dec!(1.0)));
        assert_eq!(
            evaluate(dec!(80), &b),
            Verdict::SoftExceeded,
            "恰好等于软阈 → 超"
        );
        assert_eq!(evaluate(dec!(99.99), &b), Verdict::SoftExceeded);
    }

    #[test]
    fn at_hard_threshold_is_hard() {
        let b = budget(dec!(100), Some(dec!(0.8)), Some(dec!(1.0)));
        assert_eq!(
            evaluate(dec!(100), &b),
            Verdict::HardExceeded,
            "恰好等于硬阈 → 拦"
        );
    }

    #[test]
    fn null_hard_threshold_defaults_to_amount() {
        let b = budget(dec!(50), None, None); // hard 缺省 = 1.0 → 硬阈 = 50
        assert_eq!(evaluate(dec!(49), &b), Verdict::Ok, "无软阈 → 不软告警");
        assert_eq!(evaluate(dec!(50), &b), Verdict::HardExceeded);
    }

    #[test]
    fn hard_threshold_can_exceed_one_for_grace() {
        let b = budget(dec!(100), Some(dec!(0.9)), Some(dec!(1.2))); // 宽限到 120
        assert_eq!(
            evaluate(dec!(110), &b),
            Verdict::SoftExceeded,
            "100×0.9=90 ≤ 110 < 120"
        );
        assert_eq!(evaluate(dec!(120), &b), Verdict::HardExceeded);
    }

    #[test]
    fn aggregate_blocks_on_any_hard_reports_layer() {
        let team = budget(dec!(100), Some(dec!(0.8)), Some(dec!(1.0))); // spent 50 → Ok
        let mut proj = budget(dec!(10), Some(dec!(0.8)), Some(dec!(1.0))); // spent 10 → Hard
        proj.scope_level = "project".into();
        proj.scope_id = "p".into();
        let d = aggregate_decision(vec![(team, dec!(50)), (proj, dec!(10))]);
        match d {
            Decision::Block { scope_level, .. } => {
                assert_eq!(scope_level, "project", "报最先超硬的层")
            }
            _ => panic!("应 Block"),
        }
    }

    #[test]
    fn aggregate_collects_soft_layers_when_no_hard() {
        let team = budget(dec!(100), Some(dec!(0.8)), Some(dec!(1.0)));
        let d = aggregate_decision(vec![(team, dec!(85))]); // 85 ≥ 80 软、< 100 硬
        match d {
            Decision::Warn(layers) => assert_eq!(layers.len(), 1),
            _ => panic!("应 Warn"),
        }
    }

    #[test]
    fn aggregate_allows_when_all_ok() {
        let team = budget(dec!(100), Some(dec!(0.8)), Some(dec!(1.0)));
        assert!(matches!(
            aggregate_decision(vec![(team, dec!(10))]),
            Decision::Allow
        ));
    }

    /// codex 复核 P2 回归：告警幂等键粒度跟 reset_window 走——daily 用「今天」、monthly 用「月初」，
    /// 否则 daily 预算会被月初键压成「一月一次」。
    /// F5：边界对齐 Asia/Shanghai——把键转回上海本地，monthly 应落当月 1 号 0 点、daily 落上海今日 0 点
    /// （裸 UTC 的 .day() 会是上海 1 号对应的 UTC 前一日 16:00、day≠1，故须按上海本地断言）。
    #[test]
    fn window_start_granularity_matches_reset_window() {
        use chrono::{Datelike, FixedOffset, TimeZone, Timelike, Utc};
        let sh = FixedOffset::east_opt(8 * 3600).unwrap();
        let now_sh = Utc::now().with_timezone(&sh);

        let monthly = window_start(ResetWindow::Monthly).with_timezone(&sh);
        assert_eq!(
            (monthly.day(), monthly.hour(), monthly.minute()),
            (1, 0, 0),
            "monthly → 上海当月 1 号 0 点"
        );

        let daily = window_start(ResetWindow::Daily).with_timezone(&sh);
        assert_eq!(
            (daily.year(), daily.month(), daily.day(), daily.hour()),
            (now_sh.year(), now_sh.month(), now_sh.day(), 0),
            "daily → 上海今天 0 点（非月初，故 daily 键每日翻新）"
        );

        assert_eq!(
            window_start(ResetWindow::None),
            sh.with_ymd_and_hms(1970, 1, 1, 0, 0, 0)
                .single()
                .unwrap()
                .with_timezone(&Utc),
            "none → 固定纪元（不重置 = 一次性键）"
        );
    }

    /// F5 边界回归：daily 键在「上海日界」翻新——上海视角同一天内键恒定。直接验 window_start 的
    /// monthly 落在上海月初、且转 UTC 后是月初前一日 16:00（UTC+8 物理含义），坐实非裸 UTC 对齐。
    #[test]
    fn window_start_monthly_is_shanghai_midnight_in_utc() {
        use chrono::{Datelike, FixedOffset, Timelike};
        let sh = FixedOffset::east_opt(8 * 3600).unwrap();
        let utc = window_start(ResetWindow::Monthly);
        // 上海月初 0 点 = UTC 16:00（同一瞬间），故 UTC 小时必为 16。
        assert_eq!(utc.hour(), 16, "上海月初 0 点对应 UTC 16:00");
        // 且该 UTC 瞬间转回上海确为当月 1 号 0 点。
        let back = utc.with_timezone(&sh);
        assert_eq!((back.day(), back.hour()), (1, 0));
    }

    /// 回归测试：`blocked == 0`（Lua 返回"未阻断"）不应 panic。
    /// 旧代码 `(blocked >= 1 && blocked <= n).then_some(blocked - 1)` 因 `then_some`
    /// eager evaluation 导致 `usize::0 - 1` underflow panic（tokio worker 崩溃 → 前端
    /// "failed to fetch"）。修复为 if/else 延迟求值。
    #[test]
    fn blocked_zero_does_not_panic() {
        let n: usize = 3;
        for blocked in 0..=n + 1 {
            let bl = if blocked >= 1 && blocked <= n {
                Some(blocked - 1)
            } else {
                None
            };
            if blocked == 0 {
                assert!(bl.is_none(), "blocked=0 应返回 None（未阻断）");
            } else if blocked >= 1 && blocked <= n {
                assert_eq!(bl, Some(blocked - 1));
            } else {
                assert!(bl.is_none(), "blocked > n 应返回 None");
            }
        }
    }

    // ===== D1 / F25：PG 读预算失败时的 fail-open ↔ fail-closed 语义 =====

    /// D1 真值表（纯函数）——「不静默漏钱」与「无预算 org 可用性」的取舍钉死：
    /// - **已知有预算 org**（成功读见过预算）→ **恒 fail-closed**，无视全局开关（这是从旧「有意 fail-open」
    ///   到「收紧」的 beta 默认：有预算即已明示成本控制，PG 抖动期不得静默放行漏钱）；
    /// - **已知无预算 org** → **恒 fail-open**，无视开关（D1「无预算 org 不受影响」，无钱可漏，保可用性）；
    /// - **冷缓存 / 从未成功读过** → 由全局 `FFLOCORE_BUDGET_FAIL_CLOSED` 裁定（默认放行保可用；开则保守全局拒）。
    #[test]
    fn d1_budget_read_fail_closed_truth_table() {
        // 已知有预算：开关关也拒（关键 D1 断言）、开关开也拒。
        assert!(budget_read_should_fail_closed(Some(true), false));
        assert!(budget_read_should_fail_closed(Some(true), true));
        // 已知无预算：开关关放行、开关开也放行（不受收紧影响）。
        assert!(!budget_read_should_fail_closed(Some(false), false));
        assert!(!budget_read_should_fail_closed(Some(false), true));
        // 冷缓存/未知：随全局开关。
        assert!(!budget_read_should_fail_closed(None, false));
        assert!(budget_read_should_fail_closed(None, true));
    }

    // ===== P1-6：计费量纲 → 可计价判定（dimension_priceable 纯函数，承 P0-3 codex ①）=====

    /// token 量纲 = 改前 token-only 口径（`is_priceable`）：有 input/output 价即可计价；仅按秒/按字符价
    /// 在 token 维度仍判不可计价（守 token 单一真源「is_priceable ⟺ token cost=Some」不变量）。
    #[test]
    fn dimension_token_matches_is_priceable() {
        use fflocore_discovery::pricing::Pricing;
        let token = Pricing {
            output: Some(8.0),
            ..Pricing::default()
        };
        assert!(dimension_priceable(&BillingDimension::Token, &token));
        let per_sec = Pricing {
            output_per_second: Some(0.4),
            ..Pricing::default()
        };
        assert!(
            !dimension_priceable(&BillingDimension::Token, &per_sec),
            "仅按秒价对 token 维度仍不可计价"
        );
        assert!(!dimension_priceable(
            &BillingDimension::Token,
            &Pricing::default()
        ));
    }

    /// 按秒量纲（视频 Veo）：有 `output_per_second` **且** 本请求带时长才可计价；不带时长 → sink 落
    /// `billed_seconds=None` → `cost=NULL`，故仍判不可计价、fail-closed 拦（不重开 P0-3 烧钱洞）。
    #[test]
    fn dimension_per_second_requires_price_and_duration() {
        use fflocore_discovery::pricing::Pricing;
        let per_sec = Pricing {
            output_per_second: Some(0.4),
            ..Pricing::default()
        };
        assert!(
            dimension_priceable(
                &BillingDimension::PerSecond { has_duration: true },
                &per_sec
            ),
            "有按秒价 + 带时长 → 可计价（解 codex ①：Veo 会落非 NULL 成本，不该 402）"
        );
        assert!(
            !dimension_priceable(
                &BillingDimension::PerSecond {
                    has_duration: false
                },
                &per_sec
            ),
            "有按秒价但不带时长 → cost=NULL → 仍不可计价（不裸放行重开烧钱洞）"
        );
        let token = Pricing {
            output: Some(8.0),
            ..Pricing::default()
        };
        assert!(
            !dimension_priceable(&BillingDimension::PerSecond { has_duration: true }, &token),
            "无按秒价（token-only）即便带时长也不可计价"
        );
    }

    /// 按字符量纲（TTS）：有 `output_per_character` 即可计价（同步 handler 恒带文本）；没有每字符价的配置
    /// → 不可计价、fail-closed 拦；token 价不充当按字符价。
    #[test]
    fn dimension_per_character_requires_price() {
        use fflocore_discovery::pricing::Pricing;
        let per_char = Pricing {
            output_per_character: Some(0.0001),
            ..Pricing::default()
        };
        assert!(dimension_priceable(
            &BillingDimension::PerCharacter,
            &per_char
        ));
        assert!(
            !dimension_priceable(&BillingDimension::PerCharacter, &Pricing::default()),
            "无每字符价 → 不可计价"
        );
        let token = Pricing {
            output: Some(8.0),
            ..Pricing::default()
        };
        assert!(!dimension_priceable(
            &BillingDimension::PerCharacter,
            &token
        ));
    }

    /// 连向死端口 + 指定预算币种的 enforcer——`connect_lazy` 首次查询即 `Err`（连接拒绝），确定性注入
    /// 「PG 读预算失败」而无需真库（跑在标准 `cargo test`，非 `#[ignore]`）。
    fn enforcer_with_currency(currency: &str) -> DbBudgetEnforcer {
        // 127.0.0.1:1 无监听 → 首查 connection refused；connect_lazy 不在构造期触网。
        let store =
            TenantStore::connect_lazy("postgres://x:x@127.0.0.1:1/x").expect("URL 形态合法");
        DbBudgetEnforcer::new(
            store,
            Arc::new(crate::notify::LogNotifier),
            currency.to_string(),
            Arc::new(arc_swap::ArcSwap::from_pointee(
                fflocore_discovery::resolver::Resolver::from_builtin()
                    .expect("builtin 价目录应可加载"),
            )),
            None,
        )
    }

    fn dead_pg_enforcer() -> DbBudgetEnforcer {
        enforcer_with_currency("cny")
    }

    fn ctx_scoped(org: &str, team: &str, project: &str, vkey: &str) -> BudgetContext {
        BudgetContext {
            org: OrgId(org.to_string()),
            team: TeamId(team.to_string()),
            project: ProjectId(project.to_string()),
            vkey: VirtualKeyId(vkey.to_string()),
            model: "deepseek-chat".into(),
            provider: Some("deepseek".into()),
            upstream_model: None,
            billing_dimension: BillingDimension::Token,
        }
    }

    fn ctx_for(org: &str) -> BudgetContext {
        ctx_scoped(org, "t", "p", "v")
    }

    /// F10 币种闸（预算 fail-open 收口第二问 + 路由改写复检共用 `model_priceable`）：模型落账币种 ≠ 预算币种
    /// → 视同不可计价（堵 USD 花费逃逸 CNY 预算 SUM）。deepseek-chat 内置 CNY 原生价：cny 预算下可计价、
    /// usd 预算下因币种不匹配不可计价。
    // `#[tokio::test]`：`model_priceable` 本身是 sync（只读 resolver），但 enforcer 内的 sqlx 连接池须在
    // tokio runtime 内构造/drop（否则 pool 析构 panic）——与其余用 `dead_pg_enforcer` 的测试同律。
    #[tokio::test]
    async fn model_priceable_requires_currency_match() {
        let ctx = ctx_for("acme"); // model=deepseek-chat（内置 CNY 原生价）、量纲=Token
        assert!(
            enforcer_with_currency("cny").model_priceable(&ctx),
            "CNY 模型 + CNY 预算 → 可计价"
        );
        assert!(
            !enforcer_with_currency("usd").model_priceable(&ctx),
            "CNY 模型 + USD 预算 → 币种不匹配、视同不可计价（否则该花费逃逸 USD 预算 SUM）"
        );
    }

    /// ★ 闸必须按「**落账实际会用的那一份**」判币种，而非「别名或上游任一命中」（旧 OR 实现）。
    ///
    /// 构造正是旧 OR 判错的那一格：别名侧有 **USD rank4** 价（`claude-sonnet-5` 的刊例价纠偏
    /// override，见 `config/discovery/overrides.toml`），上游 `deepseek-v4-flash` 有 **CNY rank4** 原生价。
    /// 平级 → [`crate::cost::effective_pricing`] 保别名 → 落账币种 = USD ≠ 预算币种 cny → 应判**不可计价**。
    /// 旧 OR 会因「上游那半是 CNY」放行，而 sink 照样按别名 USD 记账 → 花费落 `currency='usd'`、
    /// 被预算 `WHERE currency=$3` 剔除 → 永不触硬阈。**这条测试就是钉住「闸不得再退回 OR」**：
    /// 把 `model_priceable` 改回 `priceable(别名) || priceable(上游)` 必红（已注入验证）。
    #[tokio::test]
    async fn gate_judges_by_effective_pricing_not_either_side() {
        let mut ctx = ctx_for("acme");
        ctx.model = "claude-sonnet-5".into();
        ctx.provider = Some("anthropic".into());
        ctx.upstream_model = Some("deepseek-v4-flash".into());
        assert!(
            !enforcer_with_currency("cny").model_priceable(&ctx),
            "别名 USD(rank4) 平级胜出 → 落账会是 USD → CNY 预算下必须判不可计价；\
             判成可计价即等于放行一笔预算聚合看不见的花费（旧 OR 的洞）"
        );
        // 对偶：同一格换成 USD 预算 → 落账币种与预算一致 → 应放行（证明上面不是「一律拒」）。
        assert!(
            enforcer_with_currency("usd").model_priceable(&ctx),
            "别名 USD + USD 预算 → 币种一致，应可计价"
        );
    }

    /// 路由改写后可计价复检：`budgets_for` 读失败 → **回落入口模型**（返 false）。不能确认有无预算时不放过
    /// 钱路（D1 同律）——「拦」在此只是退回刚过完 preadmit 全部闸的入口模型，不是拒请求；反之保留改写而目标
    /// 恰不可计价，成本就以 cost=NULL 逃逸硬阈，正是本闸要堵的路。（codex 复核 P1：原实现 `_ => true` 把
    /// 读失败与「确认无预算」混为一谈，留下 fail-open 分支。）
    #[tokio::test]
    async fn reroute_priceable_pg_fail_falls_back_to_entry_model() {
        assert!(
            !dead_pg_enforcer().reroute_priceable(&ctx_for("acme")).await,
            "budgets_for 读失败 → 回落入口（false），不保留可能逃逸预算的改写"
        );
    }

    /// PG 故障 + 冷缓存 + 默认（开关关）→ fail-open 放行（保可用，向后兼容）。
    #[tokio::test]
    async fn pg_fail_cold_cache_defaults_to_fail_open() {
        let enf = dead_pg_enforcer();
        assert!(
            matches!(enf.check(&ctx_for("acme")).await, Decision::Allow),
            "冷缓存 + 开关关：PG 读失败应 fail-open 放行"
        );
    }

    /// PG 故障 + **已知有预算**（模拟先前一次成功读到本 scope 的 team 级预算）→ fail-closed 拒绝，**即使全局
    /// 开关关**。这是 D1 的核心：有预算 scope 在 PG 抖动期不得静默漏钱。
    #[tokio::test]
    async fn pg_fail_known_budget_org_fail_closed_even_without_toggle() {
        let enf = dead_pg_enforcer();
        // ctx_for("acme") 的 team 槽位 = ("team","t")；先前成功读到该 team 级预算。
        enf.remember_read(&ctx_for("acme"), &[budget_at("team", "t")]);
        assert!(
            matches!(
                enf.check(&ctx_for("acme")).await,
                Decision::BlockDegraded { .. }
            ),
            "已知有预算 scope：PG 读失败应 fail-closed（BlockDegraded），即使开关未开"
        );
    }

    /// PG 故障 + **已知无预算**（先前成功读到本请求 4 槽位全空）→ fail-open，**即使全局开关开**
    /// （D1：无预算 scope 不受收紧影响）。
    #[tokio::test]
    async fn pg_fail_known_no_budget_org_fail_open_even_with_toggle() {
        let enf = dead_pg_enforcer().with_fail_closed(true);
        enf.remember_read(&ctx_for("acme"), &[]); // 先前成功读到「4 槽全无预算」
        assert!(
            matches!(enf.check(&ctx_for("acme")).await, Decision::Allow),
            "已知无预算 scope：PG 读失败应 fail-open 放行，即使全局开关开"
        );
    }

    /// PG 故障 + 冷缓存 + 全局开关开 → 保守全局 fail-closed（简化档覆盖未知 scope）。
    #[tokio::test]
    async fn pg_fail_cold_cache_with_toggle_fail_closed() {
        let enf = dead_pg_enforcer().with_fail_closed(true);
        assert!(
            matches!(
                enf.check(&ctx_for("acme")).await,
                Decision::BlockDegraded { .. }
            ),
            "冷缓存 + 开关开：保守全局 fail-closed"
        );
    }

    /// codex P2 回归：预算只配在某 team 上时，同 org **另一无预算 scope** 的成功空读**不得**污染有预算
    /// scope、致其 PG 故障时误 fail-open。缓存按预算 scope 槽位键，team-T1 预算只记 ("team","T1")，
    /// 无预算 scope 的空读只记自己那几个子槽位 false、不碰 ("team","T1")。若退回按 org 键，本测试会红。
    #[tokio::test]
    async fn scoped_miss_does_not_poison_budgeted_scope() {
        let enf = dead_pg_enforcer();
        let budgeted = ctx_scoped("O", "T1", "P1", "VK1"); // team-T1 有预算
        let unbudgeted = ctx_scoped("O", "T2", "P2", "VK2"); // 同 org、无预算
        enf.remember_read(&budgeted, &[budget_at("team", "T1")]);
        enf.remember_read(&unbudgeted, &[]); // 空读：绝不能污染 budgeted
        assert!(
            matches!(enf.check(&budgeted).await, Decision::BlockDegraded { .. }),
            "有预算 scope 在 PG 故障时仍须 fail-closed（不被同 org 无预算 scope 的空读污染）"
        );
        assert!(
            matches!(enf.check(&unbudgeted).await, Decision::Allow),
            "无预算 scope fail-open（无预算可漏）"
        );
    }

    /// codex P1 回归：**祖先级预算**（如 org 级）覆盖其所有后代 (team,project,vkey)。某后代请求预热了 org 级
    /// 预算后，**另一未预热的后代** scope 在 PG 故障时也须 fail-closed——不能因只按请求 tuple 键而查不到、误
    /// fail-open。缓存按预算 scope 槽位键，org 级预算记 ("org","O")、全后代共享命中。若退回按请求 tuple 键，本
    /// 测试会红（未预热后代的 tuple 从未入缓存 → 冷缓存 → 开关关 → 误放行）。
    #[tokio::test]
    async fn ancestor_budget_covers_unwarmed_descendant_scope() {
        let enf = dead_pg_enforcer();
        // 请求 A（vkey VKA）成功读到 org 级预算 → 记 ("org","O")=true。
        enf.remember_read(
            &ctx_scoped("O", "T1", "P1", "VKA"),
            &[budget_at("org", "O")],
        );
        // 请求 B（另一 vkey VKB，从未预热）PG 故障 → org 级预算覆盖它 → 须 fail-closed。
        let unwarmed = ctx_scoped("O", "T2", "P2", "VKB");
        assert!(
            matches!(enf.check(&unwarmed).await, Decision::BlockDegraded { .. }),
            "org 级预算覆盖的未预热后代 scope 在 PG 故障时须 fail-closed（不误 fail-open 漏钱）"
        );
    }

    /// 写入侧同步（follow-up）：新增预算后**立即**（不等下一次成功读）对该 scope 的后代请求生效——
    /// `note_budget_write` 置 `("org","O")=true` 后，从未成功读过的后代 scope 在 PG 故障时即 fail-closed，
    /// 闭「新增预算 → 下一次成功读前撞 PG 故障 → 漏钱」窗。冷缓存对照见 pg_fail_cold_cache_defaults_to_fail_open。
    #[tokio::test]
    async fn note_budget_write_add_closes_fail_open_leak() {
        let enf = dead_pg_enforcer();
        // 冷缓存基线：无 note 时后代 scope 冷缓存 → fail-open。
        assert!(
            matches!(
                enf.check(&ctx_scoped("O", "T", "P", "VK")).await,
                Decision::Allow
            ),
            "前置：冷缓存应 fail-open（对照）"
        );
        // admin 新增 org 级预算 → 写入侧同步。
        enf.note_budget_write("org", "O", true);
        assert!(
            matches!(
                enf.check(&ctx_scoped("O", "T", "P", "VK")).await,
                Decision::BlockDegraded { .. }
            ),
            "新增预算写入侧同步后，后代 scope PG 故障应立即 fail-closed（不必等成功读）"
        );
    }

    /// 写入侧同步（follow-up）：删除预算后**立即**对该 scope fail-open——`note_budget_write(...,false)`
    /// 把先前 `true` 的槽位置 false，闭「删除预算 → 下一次成功读前撞 PG 故障 → 误 fail-closed 503」窗。
    #[tokio::test]
    async fn note_budget_write_delete_clears_stale_fail_closed() {
        let enf = dead_pg_enforcer();
        let ctx = ctx_scoped("O", "T1", "P1", "VK1");
        // 先前成功读到 team-T1 预算 → ("team","T1")=true。
        enf.remember_read(&ctx, &[budget_at("team", "T1")]);
        assert!(
            matches!(enf.check(&ctx).await, Decision::BlockDegraded { .. }),
            "前置：有预算 scope PG 故障 fail-closed"
        );
        // admin 删除该预算 → 写入侧同步置 false。
        enf.note_budget_write("team", "T1", false);
        assert!(
            matches!(enf.check(&ctx).await, Decision::Allow),
            "删除预算写入侧同步后，PG 故障应 fail-open（不再误 fail-closed 503）"
        );
    }
}
