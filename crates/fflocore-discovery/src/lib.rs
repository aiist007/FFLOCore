//! `fflocore-discovery` —— Provider 多端点自动探测 + 模型→协议/能力路由表（D 线）。
//!
//! **离线种子优先 + 最小成本探测兜底**的控制面资产发现子系统（见 `docs/discovery-d0-spike.md` 实测）：
//!   - 人工 override + 种子库（models.dev + LiteLLM，均 MIT）+ 名字启发式为**主信号**（零成本、可离线、覆盖国产最新模型）；
//!   - 端点探测仅对种子未覆盖的未知模型补缺，全程 fail-open（D2）；
//!   - 合并结果（[`Resolver::resolve`]）落「模型 → 协议 + 能力」路由表（[`store`]，金样本防漂移），经
//!     `MatrixCompiler` 译成 `fflocore-providers::ModelEntry` 复用既有 `to_tz_toml` 出栈（D3，零侵入）。
//!
//! **边界纪律**：本 crate **不依赖任何 `tensorzero*`**——只产中立结构 / TOML 文本，由唯一碰 TZ 的
//! `fflocore-kernel` 经既有 `embedded(config_file)` 加载（tech-doc §1.3）。
//!
//! **clean-room 红线**：种子数据 = models.dev / LiteLLM（均 MIT，可 vendor）；new-api/one-api(AGPL) 仅设计意图参考、绝不移植。
//!
//! 已落地：协议/能力词汇（[`protocol`]）、名字启发式分类器（[`classifier`]）、models.dev 种子库（[`seed`]）、
//! LiteLLM 协议增强（[`litellm`]）、合并核（[`resolver`]，含人工 override）、路由表持久化（[`store`]）、
//! 端点探测 + 模型库拉取（[`prober`]，复用 reqwest、并发五后缀、fail-open）、
//! MatrixCompiler 出栈到 P1.6 矩阵（[`compiler`]，经 providers 同款 render 路径，字节同构）、
//! reasoning/IR 回喂（[`feedback`]，cross-check `fflocore-ir` resolve_strip 覆盖、提示补 P1.4 规则）。
//! Admin 向导 `POST /admin/providers` 在 `fflocore-gateway::admin`（消费本 crate 出草稿）。

pub mod classifier;
pub mod compiler;
pub mod feedback;
pub mod litellm;
pub mod matrix_smoke;
pub mod native_price;
pub mod openrouter;
pub mod overlay;
pub mod pricing;
pub mod prober;
pub mod protocol;
pub mod resolver;
pub mod seed;
pub mod ssrf;
pub mod store;

pub use classifier::{NameClassification, classify};
pub use compiler::{
    CompileOptions, ProtocolBinding, compile_chat_entries, compile_gemini_entries,
    compile_native_variants, is_official_gemini_discovery,
};
pub use feedback::{
    PriceGap, ReasoningGap, native_price_gaps, price_coverage_gaps, reasoning_coverage_gaps,
};
pub use litellm::LitellmEnrichment;
pub use matrix_smoke::{SkipReason, SmokeOutcome, SmokeRecord, SmokeResult};
pub use native_price::NativePriceTable;
pub use openrouter::{OpenRouterCaps, OpenRouterCatalog};
pub use overlay::{ModelLibraryOverlay, OverlayDiff, PriceChange};
pub use pricing::{Currency, PriceProvenance, PriceTier, Pricing};
pub use prober::{
    DiscoveryClient, DiscoveryReport, EndpointProbe, EndpointProber, ProviderEndpointEntry,
    normalize_root,
};
pub use protocol::{
    Capability, Confidence, EffortLevel, Provenance, ReasoningKind, ReplayBehavior, WireProtocol,
};
pub use resolver::{Overrides, ResolvedModel, Resolver};
pub use seed::{ModelSeed, ProviderSeed, SeedLibrary};
pub use ssrf::{ProbeTargetError, validate_probe_target};
pub use store::{CapabilityRow, CapabilityTable};
