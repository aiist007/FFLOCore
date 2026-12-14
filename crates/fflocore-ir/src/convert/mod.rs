//! `convert` —— 四协议 wire ⇄ IR 转换器（system-design §2.3 / §2.5）。
//!
//! hub-and-spoke（§2.1）：各入口/下游协议在边缘归一化进出中立 IR。**四协议枢纽已配齐**：
//! `openai_chat`（P1.2b，规范线基准 Chat ⇄ IR）、`openai_responses`（P1.2c，Chat↔Responses 精确映射）、
//! `anthropic`（P1.2d，`/v1/messages` ⇄ IR）、`gemini`（P1.2d，`generateContent` ⇄ IR，含 function calling 补齐）。
//!
//! clean-room 红线：wire 结构按各家**公开 API 规范**手写，**绝不**取自 new-api（AGPL）。
//! 边界纪律：本 crate 不依赖任何 `tensorzero*`——IR → TZ `Input` 的降级在 `fflocore-kernel`
//! 内部完成（kernel 收 IR，见 tech-doc §1.3）。

pub mod anthropic;
pub mod gemini;
pub mod openai_chat;
pub mod openai_responses;

// 成对 trait ⇄ 自由函数的等价性证据（P2 契约）。放在 crate 内而非 `tests/`：自由函数已降级为
// `pub(crate)` 的实现体，integration test 是独立 crate 够不到它们，而这份证据要的正是两份实现都在手边。
#[cfg(test)]
mod protocol_trait_equivalence;

use serde_json::{Map, Value};

use crate::ir::{ExtKind, IrExtNode};

/// P2.0f extra-body：把入口请求里 IR 未显式建模的**顶层字段**（各协议 `to_ir` 以 serde `flatten`
/// 捕获的 `extra` map，如 nvidia NIM 的 `chat_template_kwargs`）收进一个 [`ExtKind::Raw`] 扩展节点——
/// 出栈降级时由内核透传为 TZ `extra_body` 注入上游请求体（不再静默丢弃）。四协议入口共用。
/// 空 map → 空 `Vec`（零行为变更）。
pub(crate) fn raw_extra_extensions(extra: Map<String, Value>) -> Vec<IrExtNode> {
    if extra.is_empty() {
        Vec::new()
    } else {
        vec![IrExtNode {
            kind: ExtKind::Raw,
            payload: Value::Object(extra),
        }]
    }
}

/// SSE 帧（协议中立）：可选事件名（`event:` 行）+ 已序列化的 `data:` 负载。
///
/// 事件型流式（Anthropic / Responses 多事件状态机，P1.5c）的合成器逐 IR chunk 产出帧序列；
/// L0（`fflocore-gateway`）据此出 `axum::Sse` 的 `Event`（统一加 `event:`/`data:` 框）。
/// 无状态 `data:`-only 入口（Chat / Gemini）不经此，直接序列化协议块（见各模块 `stream_chunk`）。
#[derive(Debug, Clone, PartialEq)]
pub struct SseFrame {
    /// `event:` 行名（事件型协议必填；`None` = 仅 `data:` 帧）。
    pub event: Option<&'static str>,
    /// 已序列化为 JSON 串的 `data:` 负载。
    pub data: String,
}

impl SseFrame {
    /// 命名事件帧（`event: <name>` + `data: <json>`）。
    pub fn event(name: &'static str, data: serde_json::Value) -> Self {
        Self {
            event: Some(name),
            data: data.to_string(),
        }
    }
}

/// wire ⇄ IR 转换错误（双向共用）。
///
/// 文案一律英文：客户端拒绝面是互操作契约——Claude Code 等客户端的自动降级探测只认英文措辞
/// （修复报告 P0.1/边界规则「拒绝必须英文+可观测」）。`UnknownRole` 措辞须同时含
/// `Unexpected role` 与 `input message role`（CC 探测器 `qKq` 的匹配形态，勿改写）。
#[derive(Debug, thiserror::Error)]
pub enum ConvError {
    /// 入口消息角色不在 system/user/assistant/tool（含 OpenAI `developer`→system）之内。
    #[error("Unexpected role \"{0}\": unsupported input message role")]
    UnknownRole(String),
    /// OpenAI tool_call 的 `arguments` 是 JSON 编码字符串，解析失败。
    #[error("tool call arguments are not valid JSON: {0}")]
    ToolArguments(String),
    /// wire 缺少该协议必填字段。
    #[error("missing required field: {0}")]
    MissingField(&'static str),
    /// 该 wire 形态本期尚未支持（显式报错，不静默丢弃）。
    #[error("unsupported content form: {0}")]
    Unsupported(String),
    /// 已知 `type` 的内容块必填字段残缺/类型错（wire untagged 兜底捕获后甄别出的畸形块）——
    /// 显式拒收而非宽容降级：已知块被降级会静默断工具链，比拒收更隐蔽（PR#113 复核 #3）。
    #[error(
        "malformed content block: type \"{0}\" is recognized but its required fields are missing or invalid"
    )]
    MalformedBlock(String),
}
