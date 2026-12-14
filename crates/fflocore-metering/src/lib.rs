//! `fflocore-metering` —— 四维成本归因账本的计量层（P2b.1）。
//!
//! **边界纪律**：kernel-free（依赖图无任何 `tensorzero*`）。只做两件事——
//!   1. [`cost`] 纯函数：`IrUsage` × `Pricing` → 成本（缺价→`None`，绝不超收/兜底，D4）；
//!   2. [`MeteringSink`]（Task 5）：查价（discovery `Resolver`）→ 成本 → 经 `OrgScope` append-only 落库。
//!
//! 行级隔离仍收口在 `fflocore-tenancy::OrgScope`（本 crate 不自开连接池，守 F5.4 单一收口）。

pub mod adaptive;
pub mod budget;
pub mod cost;
pub mod notify;
pub mod ratelimit;
pub mod read;
pub mod reconcile;
pub mod sink;
pub mod upstream_rpm;

/// 计费 sink / 预算闸 / 展示三处共享的「模型库 resolver」热槽：`Arc<ArcSwap<Resolver>>`。
///
/// boot 期 gateway 建**一个**、三处各 clone 同一句柄；上传运行期 overlay 后 `store` 原子热换一次，
/// 三处下次 `load()` 全见新价——令「改价 / 补上下文」免重建网关即对**实际计费 sink、预算闸 F10、
/// 展示 live-models** 三处同步生效（见 gateway `AppState::swap_model_library`）。读路径 `load()` 无锁、
/// 廉价（原子指针读），故计量/预算热路径每请求 `load()` 取当前快照零额外成本。
pub type SharedResolver = std::sync::Arc<arc_swap::ArcSwap<fflocore_discovery::resolver::Resolver>>;

pub use adaptive::{
    AdaptiveModelState, AdaptiveRateGate, AdaptiveVerdict, AimdParams, RedisAdaptiveLimiter,
    aimd_decrease, aimd_increase,
};
pub use budget::{
    BillingDimension, BudgetContext, BudgetGate, BudgetReservation, DbBudgetEnforcer, Decision,
    SoftLayer, Verdict, aggregate_decision, dimension_priceable, evaluate,
};
pub use cost::{character_cost, cost, generation_cost};
pub use notify::{
    BudgetAlert, CompositeNotifier, DeliveryError, HttpPoster, LogNotifier, Notifier, PostResponse,
    ReqwestPoster, RetryPolicy, SignedParts, TransportError, WebhookFlavor, WebhookNotifier,
};
pub use ratelimit::{
    ImageTokenBasis, RateLimit, RateLimitContext, RateLimitGate, RateLimitVerdict, RateMetric,
    RedisRateLimiter, billable_tokens, encode_vkey, estimate_input_tokens,
    estimate_input_tokens_anthropic, honest_retry_after, rpm_throttled, tpm_throttled,
    weighted_count,
};
pub use read::{DbUsageReader, UsageReader};
pub use reconcile::{ReconcileLine, ReconcileStatus, reconcile_record};
pub use sink::{DbMeteringSink, MeteringSink, UsageEvent};
pub use upstream_rpm::{BASE_SLOT, RedisUpstreamRateLimiter, UpstreamRateGate, UpstreamVerdict};
