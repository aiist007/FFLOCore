//! `fflocore-ir` —— L1 中立 IR（serde typed enum）+ 四协议 ↔ IR ↔ OpenAI 兼容转换器。
//!
//! 补 TensorZero「入口仅 OpenAI 兼容」硬缺口之首：hub-and-spoke 中立枢纽（O(M+N)）。
//! P1.0 仅放协议种类占位枚举；真实建模见 task-list **P1.2**（最大工作量块）：
//!   - `Input` / `TypedOutputItem`（含 `output_text` 合成）/ `ReasoningNode`（reasoning 一等节点）
//!     / `ToolNode` / `ContentPart`（多模态）/ `ProviderExt`（provider 私有特性 + lossy 标记）
//!   - `convert/`：`openai_chat` / `openai_responses`（Chat↔Responses 精确映射）/ `anthropic` / `gemini`
//!   - reasoning per-provider 回传策略表（`reasoning/policy.rs`）见 **P1.4**（RED 先行、最高风险）
//!
//! clean-room 红线：仅参考 new-api `RelayFormat` 的设计意图，**绝不抄代码 / 链接 / 移植**（AGPL）。
//!
//! P1.2a（已落地）：`ir` 模块 = §2.2 IR 核心 typed-enum 全量建模（请求 / 响应 / reasoning / 工具 / 多模态 / 扩展）。
//! 转换器 `convert/`（openai_chat / openai_responses / anthropic / gemini）见 P1.2b–d；
//! reasoning per-provider 回传策略表见 P1.4。

pub mod ir;

// IR 核心类型对外平铺（下游 `use fflocore_ir::{IrRequest, IrResponse, ...}`）。
pub use ir::*;

// 流式 chunk 流 → 完整 `IrResponse` 的折叠器（P1）：非流式响应 == 流式块逐块 AppendDelta 的结果。
pub mod accumulator;

pub use accumulator::{IrResponseAccumulator, aggregate_usage};

// 四协议 wire ⇄ IR 转换器（§2.3 / §2.5）。P1.2b 先落规范线 openai_chat。
pub mod convert;

// 四协议的**成对 trait**（P2）：`ProtocolRequest`（wire → IR）/ `ProtocolResponse`（IR → wire + 流式合成器）。
// 形状与取舍见模块注释；等价性由 `convert::protocol_trait_equivalence` 的用例守住。
pub mod protocol;

// reasoning 跨轮回传策略表（§2.4 / P1.4，Critical）：per-provider keep/strip + 出栈前剥离变换。
pub mod reasoning;

/// 入口/下游协议种类（占位；P1.2 扩为完整 IR typed enum 体系）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Protocol {
    /// OpenAI Chat Completions（规范线基准）。
    OpenAiChat,
    /// OpenAI Responses（`previous_response_id` 有状态会话、`output_text` 合成）。
    OpenAiResponses,
    /// Anthropic Messages（`/v1/messages`）。
    AnthropicMessages,
    /// Google Gemini（`generateContent`）。
    Gemini,
}
