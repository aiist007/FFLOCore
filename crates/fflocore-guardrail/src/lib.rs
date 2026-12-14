//! `fflocore-guardrail` —— L2 内容安全闸（kernel-free，零-TZ）。
//!
//! 可插拔 guardrail 链：`pre`（入栈脱敏/越狱挡）+ `post`（出栈还原/审核），在中立 IR 上执行。
//! 设计见 docs/superpowers/specs/2026-06-07-p3-guardrail-pii-design.md。
//! 边界：绝不依赖 `tensorzero*`；专有/sidecar 后端作 trait 后门（pilot 进程内）。

mod chain;
mod denylist;
mod detect;
mod policy;
mod stream;
mod transform;
mod types;
mod unit;
mod walk;
pub use chain::{BuiltinChain, GuardrailChain, GuardrailDecision};
pub use denylist::{jailbreak_flagged, output_moderation_flagged};
pub use detect::{PiiCategory, PiiSpan};
pub use policy::{FailureMode, GuardrailPolicy, OrgGuardrailPolicy, PiiCategories, PiiMode};
pub use stream::{StreamRedactor, StreamRestorer};
pub use types::{GuardrailContext, GuardrailHit, GuardrailVerdict};
pub use unit::{
    EmailRedact, Guardrail, JailbreakGuardrail, OutputModerationGuardrail, PiiGuardrail,
};
