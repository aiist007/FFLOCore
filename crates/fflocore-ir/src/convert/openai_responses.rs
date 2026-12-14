//! `openai_responses` —— OpenAI Responses API ⇄ IR（system-design §2.3 Chat↔Responses 精确映射）。
//!
//! 本期（P1.2c）覆盖**入口归一化 `to_ir`**（Responses 请求 → IR）与**出口合成 `from_ir_response`**
//! （IR 响应 → Responses 响应）。Chat↔Responses 的「映射」经由**同一 IR**达成：Chat 与 Responses 的等价
//! 请求归一化出**同一 IR**（见 `tests/conformance.rs` 跨协议等价用例），IR 响应又能合成回两种 wire。
//!
//! §2.3 关键难点（本文件落点）：
//! - `input`（字符串 或 数组）→ IR：纯字符串包成单条 user message；
//! - `system`/顶层 `instructions` → IR `instructions`（多条合并）；
//! - typed `output` items（message / function_call / reasoning）⇄ IR；
//! - **`output_text` HTTP 层合成**：遍历 output 中所有 message 的文本 part 拼接（非持久化，仅出 wire 时算）；
//! - `previous_response_id` 有状态会话**锚点**：本层只做字段透传进 IR；按 id 取历史 + 拼接（且历史 reasoning
//!   过 §2.4 P1.4 策略表）是运行期会话存储职责（gateway / Redis，留 P1.5），不在转换器内。
//!
//! 注意 Responses 与 Chat 的线协议差异（§2.3）：采样用 `max_output_tokens`（非 `max_tokens`）；结构化输出在
//! `text.format`（非 `response_format`）；function tool 平铺 `{type,name,parameters}`（非 Chat 的嵌套 `function`）；
//! 工具结果是独立 `function_call_output` item（非 `role=tool` 消息）。
//!
//! clean-room：wire 结构按 OpenAI **公开 API 规范**手写，绝不取自 new-api（AGPL）。

use fflocore_types::ProviderId;
use serde_json::{Value, json};

use crate::convert::{ConvError, SseFrame};
use crate::ir::{
    FinishReason, IngressLossyKind, IngressLossyMark, IrContentPart, IrDelta, IrInputItem,
    IrOutputItem, IrReasoningNode, IrRequest, IrResponse, IrStreamChunk, IrTool, IrUsage,
    LossyReason, ResponseFormat, Role, SamplingParams, ToolChoice,
};
use crate::protocol::{ProtocolRequest, ProtocolResponse, StreamSynth};

pub use wire::{ResponsesRequest, ResponsesResponse};

// ───────────────────────── wire 结构（OpenAI Responses 公开规范）─────────────────────────

/// OpenAI Responses 线协议结构（按公开 API 手写，仅取本期映射所需字段）。
pub mod wire {
    use serde::{Deserialize, Serialize};
    use serde_json::{Map, Value};

    #[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
    pub struct ResponsesRequest {
        pub model: String,
        #[serde(default)]
        pub input: ResponsesInput,
        /// 顶层系统指令（§2.3：Responses 的 `instructions` ⇄ Chat 的 system message）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub instructions: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tools: Option<Vec<ResponsesTool>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tool_choice: Option<ResponsesToolChoice>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub temperature: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub top_p: Option<f32>,
        /// Responses 用 `max_output_tokens`（非 Chat 的 `max_tokens`）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub max_output_tokens: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub stream: Option<bool>,
        /// 有状态会话锚点（§2.3）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub previous_response_id: Option<String>,
        /// 结构化输出在 `text.format`（非 Chat 的 `response_format`）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub text: Option<TextConfig>,
        /// Responses `reasoning` 配置（`{effort, summary}`，codex 每请求恒带）。`effort` 是跨协议
        /// 推理参数 → 译为 [`ExtKind::ReasoningEffort`] 扩展、降级进 TZ 原生 `reasoning_effort`
        /// （见 `to_ir_with_lossy`）；`summary` 在本网关无上游语义——Responses 适配层的 summary 由
        /// TZ thinking 流合成（`ReasoningStream`），该字段不改变上游行为，明置吸收。
        /// 建模动机（#481 同族）：落进 `extra` 会成**无作用域** `Always` extra_body 注入链上任意
        /// provider，Responses 专属形状打到 Chat/anthropic 上游即严校验 400 → 网关 502。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub reasoning: Option<Value>,
        /// Responses 专属响应塑形（codex 恒发 `["reasoning.encrypted_content"]`）。本网关适配层
        /// **恒**回传 reasoning 的 `encrypted_content`（`from_ir` 出站侧），语义已满足；明置吸收，
        /// 防落 `extra` 泄漏成无作用域注入（同上 #481 同族理由）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub include: Option<Value>,
        /// OpenAI 官方后端遥测（codex 恒带 `{session_id, turn_id}`）。仅 OpenAI 平台理解、对链上
        /// 任何上游无语义；明置吸收（同上）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub client_metadata: Option<Value>,
        /// OpenAI 前缀缓存路由键（codex 恒带 per-session uuid）。**明置吸收不转发**：红相探针
        /// （2026-08-10）nvidia 400 点名此键（schema 严校验 shim 也拒，任何转发形态都会打红含
        /// nvidia 的链）；cn shim 无 OpenAI 前缀缓存、转发零收益。网关自身的 opt-in org 级注入
        /// （ADR 0019 D3 L1）是该键的既有管理面。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub prompt_cache_key: Option<Value>,
        /// 透传 IR 未建模的顶层字段（P2.0f extra-body，如 provider 专有参数）。serde `flatten` 捕获剩余键，
        /// 出栈降级时作 TZ `extra_body` 注入上游。空 = 无（零行为变更）。
        /// ⚠️ `store` / `parallel_tool_calls`（codex 恒发、nvidia 校验实测放行）**有意**留在此通道、
        /// 不在本层建模——去向由内核 downgrade 分拣：`store` 按 openai 协议作用域定去留
        /// （`OPENAI_ONLY_EXTRA_KEYS`）；`parallel_tool_calls` 落 TZ 原生 DynamicToolParams
        /// （provider 中立，codex 复审 PR #487）。
        #[serde(flatten)]
        pub extra: Map<String, Value>,
    }

    /// `input`：纯字符串 或 typed item 数组（§2.3）。
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(untagged)]
    pub enum ResponsesInput {
        Text(String),
        Items(Vec<InputItem>),
    }

    impl Default for ResponsesInput {
        fn default() -> Self {
            Self::Items(Vec::new())
        }
    }

    /// 输入 typed item（内部标签 `type`）。
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum InputItem {
        Message {
            role: String,
            content: MessageContent,
        },
        /// 模型发起的工具调用（历史回传）。
        FunctionCall {
            call_id: String,
            name: String,
            /// arguments 为 JSON 编码字符串（同 Chat）。
            arguments: String,
        },
        /// 工具结果回填（§2.3：Responses 用独立 item，而非 Chat 的 `role=tool` 消息）。
        FunctionCallOutput { call_id: String, output: String },
        /// reasoning item（历史回传；§2.4 跨轮策略锚点）。
        Reasoning {
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            summary: Vec<SummaryPart>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            encrypted_content: Option<String>,
        },
        /// 未知顶层 item：按 `role`/`content` 尝试降级为消息，否则显式挂 lossy 并丢弃。
        #[serde(untagged)]
        Other(Value),
    }

    /// 消息 content：字符串 或 分片数组（多态）。
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(untagged)]
    pub enum MessageContent {
        Text(String),
        Parts(Vec<ContentPart>),
    }

    /// content 分片（内部标签 `type`）。`input_text`/`output_text` 均归一化为文本（兼容历史 echo）。
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum ContentPart {
        InputText {
            text: String,
        },
        OutputText {
            text: String,
        },
        InputImage {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            image_url: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            detail: Option<String>,
        },
        /// 兜底：Responses schema 演进中的未知 `type` 分片（`input_audio` / `input_file` …）宽容捕获
        /// → 转换层降级（取顶层 `text` 或跳过）并 warn，绝不让整请求 422（F19 根因）。已知 type 但字段
        /// 残缺的畸形分片也回落此处，由 `reject_malformed_known_part` 甄别为显式 400。
        #[serde(untagged)]
        Unknown(Value),
    }

    /// reasoning 摘要分片（`type=summary_text`）。
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct SummaryPart {
        #[serde(rename = "type")]
        pub kind: String,
        pub text: String,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct TextConfig {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub format: Option<FormatConfig>,
    }

    /// `text.format`：结构化输出（§2.3，字段位置异于 Chat 的 `response_format`、语义同构）。
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum FormatConfig {
        Text,
        JsonObject,
        JsonSchema {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            schema: Option<Value>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            strict: Option<bool>,
        },
    }

    /// Responses 工具项（§2.3：平铺 `{type,name,parameters}`，非 Chat 嵌套 `function`）。
    ///
    /// **`name` 可选**：Responses 工具联合体除 `type=function`（带 `name`）外，还含内置工具
    /// （`web_search`/`file_search`/`computer_use` 等）——它们**只有 `type`、无 `name`**（实测 codex
    /// 0.139 一轮就发 `{"type":"web_search","external_web_access":true}`）。若 `name` 设为必填，
    /// 反序列化对任何内置工具直接 `422 missing field name`、整请求被拒。故放宽为可选；下游 `to_ir`
    /// 只把带 `name` 的 function 风格工具映射进 IR、丢弃无名内置工具（厂商无关后端不可执行）。
    /// 结构不 `deny_unknown_fields`，内置工具的额外字段（`external_web_access` 等）被宽容忽略。
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ResponsesTool {
        #[serde(rename = "type")]
        pub kind: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub parameters: Option<Value>,
    }

    /// tool_choice：模式串（auto/none/required）或具名（`{type:function,name}`）。
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(untagged)]
    pub enum ResponsesToolChoice {
        Mode(String),
        Named(NamedToolChoice),
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct NamedToolChoice {
        #[serde(rename = "type")]
        pub kind: String,
        pub name: String,
    }

    // ── 响应侧 ──

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ResponsesResponse {
        pub id: String,
        #[serde(default = "response_object")]
        pub object: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub model: Option<String>,
        pub output: Vec<OutputItem>,
        /// **HTTP 层合成的便捷聚合**（§2.3）：所有 message 输出文本拼接；非持久化、仅出 wire 时算。
        pub output_text: String,
        pub usage: ResponsesUsage,
    }

    fn response_object() -> String {
        "response".to_string()
    }

    /// 输出 typed item（内部标签 `type`）。
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum OutputItem {
        Message {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            id: Option<String>,
            role: String,
            content: Vec<OutputContentPart>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            status: Option<String>,
        },
        FunctionCall {
            call_id: String,
            name: String,
            arguments: String,
        },
        Reasoning {
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            summary: Vec<SummaryPart>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            encrypted_content: Option<String>,
        },
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum OutputContentPart {
        OutputText { text: String },
    }

    #[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
    pub struct ResponsesUsage {
        pub input_tokens: u64,
        pub output_tokens: u64,
        pub total_tokens: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub output_tokens_details: Option<OutputTokensDetails>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub input_tokens_details: Option<InputTokensDetails>,
    }

    #[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
    pub struct OutputTokensDetails {
        #[serde(default)]
        pub reasoning_tokens: u64,
    }

    #[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
    pub struct InputTokensDetails {
        #[serde(default)]
        pub cached_tokens: u64,
    }
}

use wire::{
    ContentPart, FormatConfig, InputItem, InputTokensDetails, MessageContent, OutputContentPart,
    OutputItem, OutputTokensDetails, ResponsesToolChoice, ResponsesUsage, SummaryPart, TextConfig,
};

// ───────────────────────── 入口：Responses 请求 → IR ─────────────────────────
// ── 自由函数（P2 收尾：**降级为 crate 内部实现**）────────────────────────────────
// 它们现在是 `protocol::ProtocolRequest` / `ProtocolResponse` 各 impl 的实现体，也是
// `convert::protocol_trait_equivalence` 里「两份实现必须逐字段一致」的参照物。
// **公开入口只有 trait**；本模块的 `#[cfg(test)]` 单测与本 crate 内调用可用这些函数。

/// OpenAI Responses 请求 → 中立 IR（入口归一化，§2.3）。
#[cfg(test)] // 仅测试使用：生产入口是 `protocol::ProtocolRequest`
pub(crate) fn to_ir(req: ResponsesRequest) -> Result<IrRequest, ConvError> {
    to_ir_with_lossy(req).map(|(ir, _)| ir)
}

/// Responses 请求 → 中立 IR + 入栈有损标记（未知/不可表达内容分片挂标，由网关入口发
/// `fflocore_ingress_lossy_total`，与出栈 lossy 镜像，与 anthropic 入口同口径）。
pub(crate) fn to_ir_with_lossy(
    req: ResponsesRequest,
) -> Result<(IrRequest, Vec<IngressLossyMark>), ConvError> {
    let mut lossy: Vec<IngressLossyMark> = Vec::new();
    let mut instructions: Vec<String> = Vec::new();
    if let Some(top) = &req.instructions {
        instructions.push(top.clone());
    }
    let mut input: Vec<IrInputItem> = Vec::new();

    match req.input {
        wire::ResponsesInput::Text(s) => {
            // 纯字符串 input → 包成单条 user message（§2.3）。
            input.push(IrInputItem::Message {
                role: Role::User,
                content: vec![IrContentPart::Text { text: s }],
            });
        }
        wire::ResponsesInput::Items(items) => {
            for item in items {
                lower_input_item(item, &mut instructions, &mut input, &mut lossy)?;
            }
        }
    }

    // IR 只建模 function 工具 → 仅映射 `type=="function"` 项。Responses 工具联合体的其余成员
    // ——无名内置工具（`web_search`/`file_search`/`computer_use`，仅 `type`）与 `namespace`
    // 工具（含嵌套子工具、无 `parameters`）——对厂商无关后端不可执行、也无法表达为 IrTool，
    // 故丢弃（而非旧版整请求 422 `missing field name`）。function 工具恒带 `name`，缺则跳过。
    let tools: Vec<IrTool> = req
        .tools
        .unwrap_or_default()
        .into_iter()
        .filter(|t| t.kind == "function")
        .filter_map(|t| {
            let name = t.name?;
            Some(IrTool {
                name,
                description: t.description,
                parameters: t.parameters.unwrap_or_else(|| serde_json::json!({})),
                // OpenAI strict 本线未建模（P1.3 本批只接 anthropic 线），缺省宽容。
                strict: false,
            })
        })
        .collect();

    // #442 推广到 Responses 线：工具联合体剥掉非-function 成员（内置 / namespace 工具）后，指向被剥工具的
    // tool_choice 会成**悬空引用** → 内核 `ToolCallConfig::new` 抛 `ToolNotFound` → 502（与 anthropic 入口
    // 2026-08-03 同一事故形态，那次修复只做在 anthropic 侧）。用**剥离后**的 tools 复核、清悬空引用。
    let tool_choice = sanitize_tool_choice(map_tool_choice(req.tool_choice), &tools);

    // `reasoning.effort` → ReasoningEffort 扩展（内核降级为 TZ 原生 `reasoning_effort`，跨协议出栈）。
    // 非字符串 effort 宽容跳过（本线 P1.3 缺省宽容；OpenAI 端这形状本就非法，不值得杀请求）。
    // `reasoning.summary` 明置吸收：summary 由适配层从 thinking 流合成，该字段不改变上游行为。
    let mut extensions = crate::convert::raw_extra_extensions(req.extra);
    if let Some(effort) = req
        .reasoning
        .as_ref()
        .and_then(|r| r.get("effort"))
        .and_then(Value::as_str)
    {
        extensions.push(crate::ir::IrExtNode {
            kind: crate::ir::ExtKind::ReasoningEffort,
            payload: json!({ "effort": effort }),
        });
    }

    Ok((
        IrRequest {
            model_hint: Some(req.model),
            instructions: (!instructions.is_empty()).then(|| instructions.join("\n")),
            input,
            tools,
            tool_choice,
            response_format: map_text_format(req.text),
            sampling: SamplingParams {
                temperature: req.temperature,
                top_p: req.top_p,
                // Responses `max_output_tokens` 归一化到 IR `max_tokens`。
                max_tokens: req.max_output_tokens,
                stop: Vec::new(),
            },
            stream: req.stream.unwrap_or(false),
            previous_response_id: req.previous_response_id,
            // P2.0f：未建模顶层字段 → Raw 扩展节点 + reasoning.effort 的原生参数载体（上方组装）。
            extensions,
        },
        lossy,
    ))
}

/// 单个输入 item 归一化进 IR（system/developer 消息并入 instructions）。
fn lower_input_item(
    item: InputItem,
    instructions: &mut Vec<String>,
    input: &mut Vec<IrInputItem>,
    lossy: &mut Vec<IngressLossyMark>,
) -> Result<(), ConvError> {
    match item {
        InputItem::Message { role, content } => {
            let role = role_from_wire(&role)?;
            match role {
                Role::System => instructions.push(flatten_message_text(&content, lossy)?),
                Role::User | Role::Assistant => {
                    let parts = content_to_parts(&content, lossy)?;
                    if !parts.is_empty() {
                        input.push(IrInputItem::Message {
                            role,
                            content: parts,
                        });
                    }
                }
                // Responses 不该出现 role=tool（工具结果走 function_call_output）。
                Role::Tool => return Err(ConvError::UnknownRole("tool".to_string())),
            }
        }
        InputItem::FunctionCall {
            call_id,
            name,
            arguments,
        } => {
            input.push(IrInputItem::ToolCall {
                id: call_id,
                name,
                arguments: parse_tool_args(&arguments)?,
            });
        }
        InputItem::FunctionCallOutput { call_id, output } => {
            input.push(IrInputItem::ToolResult {
                call_id,
                content: vec![IrContentPart::Text { text: output }],
            });
        }
        InputItem::Reasoning {
            summary,
            encrypted_content,
        } => {
            let text = join_summary(&summary);
            input.push(IrInputItem::Reasoning(IrReasoningNode {
                text: (!text.is_empty()).then_some(text),
                encrypted: encrypted_content,
                signature: None,
                // Responses 是 OpenAI 协议；origin 据此标记（§2.4 跨轮策略按目标模型判，origin 供审计/格式）。
                origin_provider: ProviderId("openai".to_string()),
                redacted: false,
            }));
        }
        InputItem::Other(value) => lower_unknown_input_item(value, instructions, input, lossy)?,
    }
    Ok(())
}

/// 未知顶层 item 的宽容降级：带合法 `role`/`content` 时按消息归一化，否则丢弃并留痕。
fn lower_unknown_input_item(
    value: Value,
    instructions: &mut Vec<String>,
    input: &mut Vec<IrInputItem>,
    lossy: &mut Vec<IngressLossyMark>,
) -> Result<(), ConvError> {
    let Some(object) = value.as_object() else {
        tracing::warn!("未知 Responses input item 非对象：跳过（lossy=dropped）");
        lossy.push(IngressLossyMark {
            kind: IngressLossyKind::UnknownBlock,
            reason: LossyReason::Dropped,
        });
        return Ok(());
    };

    let Some(role) = object.get("role").and_then(Value::as_str) else {
        tracing::warn!("未知 Responses input item 缺少 role：跳过（lossy=dropped）");
        lossy.push(IngressLossyMark {
            kind: IngressLossyKind::UnknownBlock,
            reason: LossyReason::Dropped,
        });
        return Ok(());
    };
    let Some(content) = object.get("content").cloned() else {
        tracing::warn!("未知 Responses input item 缺少 content：跳过（lossy=dropped）");
        lossy.push(IngressLossyMark {
            kind: IngressLossyKind::UnknownBlock,
            reason: LossyReason::Dropped,
        });
        return Ok(());
    };

    let Ok(content) = serde_json::from_value(content) else {
        tracing::warn!(
            role,
            "未知 Responses input item 的 content 无法解析：跳过（lossy=dropped）"
        );
        lossy.push(IngressLossyMark {
            kind: IngressLossyKind::UnknownBlock,
            reason: LossyReason::Dropped,
        });
        return Ok(());
    };
    tracing::warn!(
        role,
        "未知 Responses input item：按 role/content 降级为消息（lossy=downgraded）"
    );
    lossy.push(IngressLossyMark {
        kind: IngressLossyKind::UnknownBlock,
        reason: LossyReason::Downgraded,
    });
    lower_input_item(
        InputItem::Message {
            role: role.to_string(),
            content,
        },
        instructions,
        input,
        lossy,
    )
}

// ───────────────────────── 出口：IR 响应 → Responses 响应 ─────────────────────────

/// 中立 IR 响应 → OpenAI Responses 响应（出口合成，§2.3）。含 `output_text` HTTP 层合成。
pub(crate) fn from_ir_response(resp: IrResponse, model: Option<String>) -> ResponsesResponse {
    let mut output: Vec<OutputItem> = Vec::new();
    let mut output_text_segments: Vec<String> = Vec::new();

    for item in resp.output {
        match item {
            IrOutputItem::Message { role, content } => {
                let mut text_segs: Vec<String> = Vec::new();
                for part in content {
                    if let IrContentPart::Text { text } = part {
                        // output_text 合成（§2.3）：累计所有 message 文本。
                        output_text_segments.push(text.clone());
                        text_segs.push(text);
                    }
                    // 非文本输出分片在 Responses 响应里罕见（多模态输出留 P4）。
                }
                output.push(OutputItem::Message {
                    id: None,
                    role: role_to_wire(role).to_string(),
                    content: text_segs
                        .into_iter()
                        .map(|text| OutputContentPart::OutputText { text })
                        .collect(),
                    status: Some("completed".to_string()),
                });
            }
            IrOutputItem::Reasoning(node) => {
                let summary = node
                    .text
                    .filter(|t| !t.is_empty())
                    .map(|text| {
                        vec![SummaryPart {
                            kind: "summary_text".to_string(),
                            text,
                        }]
                    })
                    .unwrap_or_default();
                output.push(OutputItem::Reasoning {
                    summary,
                    encrypted_content: node.encrypted,
                });
            }
            IrOutputItem::ToolCall {
                id,
                name,
                arguments,
            } => {
                output.push(OutputItem::FunctionCall {
                    call_id: id,
                    name,
                    arguments: serde_json::to_string(&arguments)
                        .unwrap_or_else(|_| "{}".to_string()),
                });
            }
        }
    }

    ResponsesResponse {
        id: resp.id,
        object: "response".to_string(),
        model,
        output,
        output_text: output_text_segments.concat(),
        usage: usage_to_wire(resp.usage),
    }
}

// ───────────────────────── 出口：IR 流式块 → Responses 事件流（P1.5c） ─────────────────────────

/// OpenAI Responses 事件型流式合成器（§2.3 / P1.5c）。
///
/// Responses 流式是**多事件状态机**：`response.created` → `response.output_item.added` →
/// `response.content_part.added` → `response.output_text.delta`* → `response.output_text.done` →
/// `response.content_part.done` → `response.output_item.done` → `response.completed`。本合成器逐 IR chunk
/// 推进：首块发前 3 个 `*.added` 事件、累计 `output_text`（§2.3 流式合成）；末块发 message 收尾 + 工具收尾 + completed。
/// **工具调用**：function_call 为独立 output item（居 message@0 之后的 output_index），首片发 `output_item.added`、
/// 各片发 `function_call_arguments.delta`、末块发 `function_call_arguments.done` + `output_item.done`。
/// **reasoning**：summary 为独立 reasoning output item（懒开），首片发 `output_item.added` + `reasoning_summary_part.added`、
/// 各片发 `reasoning_summary_text.delta`、末块发 `reasoning_summary_text.done` + `reasoning_summary_part.done` + `output_item.done`。
/// 出帧 `data` 按 Responses **公开事件规范**以 JSON 字面量构造（终态合成、非往返 wire，故不走 typed-IR 枢纽纪律）。
///
/// 简化（P1.5c）：message 占 `output_index` 0 且首块即发其脚手架，故 reasoning / 工具按首见序自 1 起分配——
/// reasoning 出现在 message **之后**（规范实现 reasoning 居 0）。事件按 `item_id`/`output_index` 自描述，
/// 客户端据此重组无歧义；规范化序位（reasoning 前置）留后续。
pub struct ResponsesStreamSynth {
    model: Option<String>,
    started: bool,
    resp_id: String,
    msg_id: String,
    acc_text: String,
    /// 下一个待分配的 output_index（message 占 0；reasoning / 各工具按首见序自 1 起递增）。
    next_index: u32,
    /// 流式 reasoning summary 累积态（懒开：首个 reasoning 增量时分配 output item）。
    reasoning: Option<ReasoningStream>,
    /// 流式工具调用累积态（按首见序分配 output_index）。
    tools: Vec<ToolStream>,
}

/// 单个流式 reasoning summary 的累积态（§2.3，o 系列 reasoning_summary 事件）。
struct ReasoningStream {
    /// Responses 输出序位。
    output_index: u32,
    /// reasoning item 的 id（`rs_<resp>`）。
    item_id: String,
    /// 累积的 summary 文本。
    acc: String,
}

impl ReasoningStream {
    /// 完整 reasoning 输出项（`output_item.done` / `response.completed` 复用）。
    fn item(&self) -> Value {
        json!({"type": "reasoning", "id": &self.item_id,
               "summary": [{"type": "summary_text", "text": &self.acc}]})
    }
}

/// 单个流式 function_call 的累积态（§2.3）。
struct ToolStream {
    /// IR 工具序位（去重键：同序位的后续片复用同 item）。
    ir_index: u32,
    /// Responses 输出序位（message@0 之后自 1 起）。
    output_index: u32,
    /// function_call item 的 id（`fc_<resp>_<n>`）。
    item_id: String,
    /// 上游工具调用 id（回填 `call_id`）。
    call_id: String,
    /// 工具名（取首片）。
    name: String,
    /// 累积的 arguments JSON 串。
    args: String,
}

impl ToolStream {
    /// 完整 function_call 输出项（`output_item.done` / `response.completed` 复用）。
    fn item(&self) -> Value {
        json!({"type": "function_call", "id": &self.item_id, "call_id": &self.call_id,
               "name": &self.name, "arguments": &self.args, "status": "completed"})
    }
}

impl ResponsesStreamSynth {
    /// 新建合成器（`model` 入 `response.created` / `response.completed`）。
    pub fn new(model: Option<String>) -> Self {
        Self {
            model,
            started: false,
            resp_id: String::new(),
            msg_id: String::new(),
            acc_text: String::new(),
            next_index: 1, // message 占 0
            reasoning: None,
            tools: Vec::new(),
        }
    }

    /// 分配下一个 output_index（message@0 之后，reasoning / 工具按首见序递增）。
    fn alloc_index(&mut self) -> u32 {
        let i = self.next_index;
        self.next_index += 1;
        i
    }

    /// 推进一个 IR chunk → Responses 事件帧序列。
    pub fn next(&mut self, chunk: &IrStreamChunk) -> Vec<SseFrame> {
        let mut frames = Vec::new();
        if !self.started {
            self.started = true;
            self.resp_id = chunk.id.clone();
            self.msg_id = format!("msg_{}", chunk.id);
            frames.push(SseFrame::event(
                "response.created",
                json!({"type": "response.created", "response": self.response_obj("in_progress", false, Value::Null)}),
            ));
            frames.push(SseFrame::event(
                "response.output_item.added",
                json!({"type": "response.output_item.added", "output_index": 0, "item": self.message_item("in_progress", false)}),
            ));
            frames.push(SseFrame::event(
                "response.content_part.added",
                json!({"type": "response.content_part.added", "item_id": &self.msg_id, "output_index": 0, "content_index": 0,
                       "part": {"type": "output_text", "text": "", "annotations": []}}),
            ));
        }
        for d in &chunk.delta {
            match d {
                // 文本增量 → output_text.delta（并累计供 done/completed）。
                IrDelta::Text { text } => {
                    self.acc_text.push_str(text);
                    frames.push(SseFrame::event(
                        "response.output_text.delta",
                        json!({"type": "response.output_text.delta", "item_id": &self.msg_id,
                               "output_index": 0, "content_index": 0, "delta": text}),
                    ));
                }
                // 工具调用增量：首片发 function_call 的 output_item.added，各片发 arguments.delta。
                IrDelta::ToolCall {
                    index,
                    id,
                    name,
                    arguments,
                } => {
                    let ti = match self.tools.iter().position(|t| t.ir_index == *index) {
                        Some(p) => p,
                        None => {
                            // 新工具调用：分配 output_index（message@0 之后）+ item_id，发 output_item.added。
                            let output_index = self.alloc_index();
                            let item_id = format!("fc_{}_{}", self.resp_id, self.tools.len());
                            let nm = name.clone().unwrap_or_default();
                            self.tools.push(ToolStream {
                                ir_index: *index,
                                output_index,
                                item_id: item_id.clone(),
                                call_id: id.clone(),
                                name: nm.clone(),
                                args: String::new(),
                            });
                            frames.push(SseFrame::event(
                                "response.output_item.added",
                                json!({"type": "response.output_item.added", "output_index": output_index,
                                       "item": {"type": "function_call", "id": item_id, "call_id": id,
                                                "name": nm, "arguments": ""}}),
                            ));
                            self.tools.len() - 1
                        }
                    };
                    // arguments 片段 → function_call_arguments.delta（空片不发）。
                    if !arguments.is_empty() {
                        let t = &mut self.tools[ti];
                        t.args.push_str(arguments);
                        frames.push(SseFrame::event(
                            "response.function_call_arguments.delta",
                            json!({"type": "response.function_call_arguments.delta", "item_id": &t.item_id,
                                   "output_index": t.output_index, "delta": arguments}),
                        ));
                    }
                }
                // reasoning 增量 → reasoning output item（懒开）+ reasoning_summary_text.delta（累积供末块 done）。
                IrDelta::Reasoning { text } => {
                    if self.reasoning.is_none() {
                        let output_index = self.alloc_index();
                        let item_id = format!("rs_{}", self.resp_id);
                        frames.push(SseFrame::event(
                            "response.output_item.added",
                            json!({"type": "response.output_item.added", "output_index": output_index,
                                   "item": {"type": "reasoning", "id": &item_id, "summary": []}}),
                        ));
                        frames.push(SseFrame::event(
                            "response.reasoning_summary_part.added",
                            json!({"type": "response.reasoning_summary_part.added", "item_id": &item_id,
                                   "output_index": output_index, "summary_index": 0,
                                   "part": {"type": "summary_text", "text": ""}}),
                        ));
                        self.reasoning = Some(ReasoningStream {
                            output_index,
                            item_id,
                            acc: String::new(),
                        });
                    }
                    let r = self.reasoning.as_mut().expect("已开 reasoning");
                    r.acc.push_str(text);
                    frames.push(SseFrame::event(
                        "response.reasoning_summary_text.delta",
                        json!({"type": "response.reasoning_summary_text.delta", "item_id": &r.item_id,
                               "output_index": r.output_index, "summary_index": 0, "delta": text}),
                    ));
                }
                // Responses 的 reasoning summary 流没有 Anthropic signature/redacted 的等价事件；
                // 不把 provider-specific opaque data 伪装成可见 summary 文本。
                IrDelta::ReasoningSignature { .. } | IrDelta::RedactedReasoning { .. } => {}
            }
        }
        if chunk.finish_reason.is_some() {
            let usage = chunk
                .usage
                .map(|u| serde_json::to_value(usage_to_wire(u)).unwrap_or(Value::Null))
                .unwrap_or(Value::Null);
            frames.push(SseFrame::event(
                "response.output_text.done",
                json!({"type": "response.output_text.done", "item_id": &self.msg_id,
                       "output_index": 0, "content_index": 0, "text": &self.acc_text}),
            ));
            frames.push(SseFrame::event(
                "response.content_part.done",
                json!({"type": "response.content_part.done", "item_id": &self.msg_id, "output_index": 0, "content_index": 0,
                       "part": {"type": "output_text", "text": &self.acc_text, "annotations": []}}),
            ));
            frames.push(SseFrame::event(
                "response.output_item.done",
                json!({"type": "response.output_item.done", "output_index": 0, "item": self.message_item("completed", true)}),
            ));
            // reasoning 收尾：summary_text.done + summary_part.done + output_item.done。
            if let Some(r) = &self.reasoning {
                frames.push(SseFrame::event(
                    "response.reasoning_summary_text.done",
                    json!({"type": "response.reasoning_summary_text.done", "item_id": &r.item_id,
                           "output_index": r.output_index, "summary_index": 0, "text": &r.acc}),
                ));
                frames.push(SseFrame::event(
                    "response.reasoning_summary_part.done",
                    json!({"type": "response.reasoning_summary_part.done", "item_id": &r.item_id,
                           "output_index": r.output_index, "summary_index": 0,
                           "part": {"type": "summary_text", "text": &r.acc}}),
                ));
                frames.push(SseFrame::event(
                    "response.output_item.done",
                    json!({"type": "response.output_item.done", "output_index": r.output_index, "item": r.item()}),
                ));
            }
            // 各工具调用收尾：arguments.done + output_item.done（按 output_index 序）。
            for t in &self.tools {
                frames.push(SseFrame::event(
                    "response.function_call_arguments.done",
                    json!({"type": "response.function_call_arguments.done", "item_id": &t.item_id,
                           "output_index": t.output_index, "arguments": &t.args}),
                ));
                frames.push(SseFrame::event(
                    "response.output_item.done",
                    json!({"type": "response.output_item.done", "output_index": t.output_index, "item": t.item()}),
                ));
            }
            frames.push(SseFrame::event(
                "response.completed",
                json!({"type": "response.completed", "response": self.response_obj("completed", true, usage)}),
            ));
        }
        frames
    }

    /// 流中途内核错误 → Responses `error` 事件帧（不静默断流）。`code` 由调用方按错误类别给
    /// （ADR 0018 Layer A：上游 429 → `rate_limit_error`，与 Chat/Gemini/Anthropic 三协议对齐，让
    /// Responses 客户端也能识别上游限速并退避；其余仍 `upstream_error`）。
    pub fn error_frame(&self, code: &str, msg: &str) -> SseFrame {
        SseFrame::event(
            "error",
            json!({"type": "error", "code": code, "message": msg}),
        )
    }

    /// assistant message 输出项（`include_content` 时附已累计文本）。
    fn message_item(&self, status: &str, include_content: bool) -> Value {
        let content = if include_content && !self.acc_text.is_empty() {
            json!([{"type": "output_text", "text": &self.acc_text, "annotations": []}])
        } else {
            json!([])
        };
        json!({"type": "message", "id": &self.msg_id, "status": status, "role": "assistant", "content": content})
    }

    /// response 对象骨架（`response.created` / `response.completed` 复用）。
    fn response_obj(&self, status: &str, include_output: bool, usage: Value) -> Value {
        let output = if include_output {
            // message@0 + reasoning + 所有 function_call，按 output_index 升序排列。
            let mut items: Vec<(u32, Value)> = vec![(0, self.message_item("completed", true))];
            if let Some(r) = &self.reasoning {
                items.push((r.output_index, r.item()));
            }
            items.extend(self.tools.iter().map(|t| (t.output_index, t.item())));
            items.sort_by_key(|(i, _)| *i);
            Value::Array(items.into_iter().map(|(_, v)| v).collect())
        } else {
            json!([])
        };
        let mut response = json!({"id": &self.resp_id, "object": "response", "status": status,
               "model": &self.model, "output": output, "output_text": &self.acc_text, "usage": usage});
        if self.model.is_none() {
            response
                .as_object_mut()
                .expect("Responses response object")
                .remove("model");
        }
        response
    }
}

// ───────────────────────── 内部 helper ─────────────────────────

fn role_from_wire(s: &str) -> Result<Role, ConvError> {
    match s {
        "system" | "developer" => Ok(Role::System),
        "user" => Ok(Role::User),
        "assistant" => Ok(Role::Assistant),
        "tool" => Ok(Role::Tool),
        other => Err(ConvError::UnknownRole(other.to_string())),
    }
}

fn role_to_wire(role: Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

/// Responses content-part 已建模 `type` 集合：畸形（tag 命中但字段残缺）与真未知的甄别依据。
const KNOWN_RESP_PART_TYPES: &[&str] = &["input_text", "output_text", "input_image"];

/// `Unknown` 兜底甄别：已知 `type` 落进兜底说明分片本身畸形——显式拒收（入口 400），决不宽容降级
/// 静默丢；宽容只给真正未知的 type。与 anthropic 入口同策略。
fn reject_malformed_known_part(v: &Value, site: &str) -> Result<(), ConvError> {
    let known = v
        .get("type")
        .and_then(Value::as_str)
        .filter(|kind| KNOWN_RESP_PART_TYPES.contains(kind));
    if let Some(kind) = known {
        tracing::warn!(part_type = %kind, site, "已知 type 分片必填字段残缺/类型错：显式拒收 400（不降级）");
        return Err(ConvError::MalformedBlock(kind.to_string()));
    }
    Ok(())
}

/// 未知 `type` 分片宽容降级：有顶层 `text` 字段取文本，否则跳过；两路都 warn + 挂 lossy（绝不静默丢）。
fn lower_unknown_part(
    v: &Value,
    buf: &mut Vec<IrContentPart>,
    site: &str,
    lossy: &mut Vec<IngressLossyMark>,
) {
    let kind = v
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("<untyped>")
        .to_string();
    match v.get("text").and_then(Value::as_str) {
        Some(t) => {
            tracing::warn!(part_type = %kind, site, "未知内容分片：按 text 字段降级为文本（lossy=downgraded）");
            buf.push(IrContentPart::Text {
                text: t.to_string(),
            });
            lossy.push(IngressLossyMark {
                kind: IngressLossyKind::UnknownBlock,
                reason: LossyReason::Downgraded,
            });
        }
        None => {
            tracing::warn!(part_type = %kind, site, "未知内容分片：无文本可取，跳过（lossy=dropped）");
            lossy.push(IngressLossyMark {
                kind: IngressLossyKind::UnknownBlock,
                reason: LossyReason::Dropped,
            });
        }
    }
}

/// content（字符串 / 分片数组）→ IR 内容分片。`input_image` 缺 url 时显式报错（不静默丢）；
/// 未知 `type` 分片宽容降级（取顶层 `text` 或跳过 + 挂 lossy），畸形已知分片显式拒收 400（F19）。
fn content_to_parts(
    c: &MessageContent,
    lossy: &mut Vec<IngressLossyMark>,
) -> Result<Vec<IrContentPart>, ConvError> {
    match c {
        MessageContent::Text(s) if s.trim().is_empty() => Ok(Vec::new()),
        MessageContent::Text(s) => Ok(vec![IrContentPart::Text { text: s.clone() }]),
        MessageContent::Parts(ps) => {
            let mut out: Vec<IrContentPart> = Vec::with_capacity(ps.len());
            for p in ps {
                match p {
                    ContentPart::InputText { text } | ContentPart::OutputText { text }
                        if !text.trim().is_empty() =>
                    {
                        out.push(IrContentPart::Text { text: text.clone() });
                    }
                    ContentPart::InputText { .. } | ContentPart::OutputText { .. } => {}
                    ContentPart::InputImage { image_url, detail } => {
                        let url = image_url
                            .clone()
                            .ok_or(ConvError::MissingField("input_image.image_url"))?;
                        // 同 chat 线：`data:` URI 归一为内联字节分片，其余按远端 URL。
                        out.push(IrContentPart::from_image_url(url, detail.clone()));
                    }
                    ContentPart::Unknown(v) => {
                        reject_malformed_known_part(v, "responses.content")?;
                        lower_unknown_part(v, &mut out, "responses.content", lossy);
                    }
                }
            }
            Ok(out)
        }
    }
}

/// 仅抽取文本（system 消息拍平为 instructions 串）。畸形已知分片仍显式拒收 400；未知分片无文本
/// 可取则跳过 + 挂 lossy（不进 instructions）。
fn flatten_message_text(
    c: &MessageContent,
    lossy: &mut Vec<IngressLossyMark>,
) -> Result<String, ConvError> {
    match c {
        MessageContent::Text(s) => Ok(s.clone()),
        MessageContent::Parts(ps) => {
            let mut buf: Vec<IrContentPart> = Vec::new();
            for p in ps {
                match p {
                    ContentPart::InputText { text } | ContentPart::OutputText { text } => {
                        buf.push(IrContentPart::Text { text: text.clone() });
                    }
                    ContentPart::InputImage { .. } => {}
                    ContentPart::Unknown(v) => {
                        reject_malformed_known_part(v, "responses.system")?;
                        lower_unknown_part(v, &mut buf, "responses.system", lossy);
                    }
                }
            }
            let text = buf
                .iter()
                .filter_map(|p| match p {
                    IrContentPart::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            Ok(text)
        }
    }
}

fn join_summary(summary: &[SummaryPart]) -> String {
    summary
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_tool_args(s: &str) -> Result<Value, ConvError> {
    if s.trim().is_empty() {
        return Ok(serde_json::json!({}));
    }
    serde_json::from_str(s).map_err(|e| ConvError::ToolArguments(e.to_string()))
}

fn map_tool_choice(tc: Option<ResponsesToolChoice>) -> ToolChoice {
    match tc {
        None => ToolChoice::Auto,
        Some(ResponsesToolChoice::Mode(m)) => match m.as_str() {
            "none" => ToolChoice::None,
            "required" => ToolChoice::Required,
            _ => ToolChoice::Auto,
        },
        Some(ResponsesToolChoice::Named(n)) => ToolChoice::Named(n.name),
    }
}

/// #442 推广：用**剥离后**的 tools 复核 tool_choice——`Named` 指向不存在的工具、或 `Required` 但无任何工具，
/// 都会让内核 `ToolCallConfig::new` 抛 `ToolNotFound` → 502。降级为 `Auto`（清悬空引用，与 anthropic 入口
/// 同律：删工具就同时清掉所有指向它的引用面）。function 工具恒带 name，故按 name 集合判定。
fn sanitize_tool_choice(tc: ToolChoice, tools: &[IrTool]) -> ToolChoice {
    match tc {
        ToolChoice::Named(ref name) if !tools.iter().any(|t| &t.name == name) => ToolChoice::Auto,
        ToolChoice::Required if tools.is_empty() => ToolChoice::Auto,
        other => other,
    }
}

fn map_text_format(text: Option<TextConfig>) -> ResponseFormat {
    match text.and_then(|t| t.format) {
        None | Some(FormatConfig::Text) => ResponseFormat::Text,
        Some(FormatConfig::JsonObject) => ResponseFormat::JsonObject,
        Some(FormatConfig::JsonSchema { schema, strict }) => ResponseFormat::JsonSchema {
            schema: schema.unwrap_or_else(|| serde_json::json!({})),
            strict,
        },
    }
}

fn usage_to_wire(u: IrUsage) -> ResponsesUsage {
    ResponsesUsage {
        input_tokens: u.input_tokens,
        output_tokens: u.output_tokens,
        total_tokens: u.input_tokens + u.output_tokens,
        output_tokens_details: (u.reasoning_tokens > 0).then_some(OutputTokensDetails {
            reasoning_tokens: u.reasoning_tokens,
        }),
        input_tokens_details: (u.cached_tokens > 0).then_some(InputTokensDetails {
            cached_tokens: u.cached_tokens,
        }),
    }
}

/// IR `finish_reason` 在 Responses 无对应顶层字段（Responses 用 item `status` + 顶层 `status`）；
/// 本期合成不下发 finish_reason，保留函数占位以备 P1.5 流式语义事件细化。
#[allow(dead_code)]
fn finish_placeholder(_f: FinishReason) {}

// ───────────────────────── 协议 trait 实现（P2 二期） ─────────────────────────

/// OpenAI Responses 的协议标记类型：`ProtocolRequest` + `ProtocolResponse` 的**成对**实现。
///
/// trait 方法一律转调本模块既有自由函数 / 状态机——**行为零变化的迁移**。等价性由
/// `convert::protocol_trait_equivalence` 的 `protocol_trait_responses_*` 用例守住。
pub struct ResponsesProtocol;

/// Responses 出站参数（`ProtocolResponse::RespCtx` 与 `StreamCtx` 同型）：当前只有模型名
///（非流式回显 + `ResponsesStreamSynth` 的每帧 `model` 字段）。
///
/// 注意 `previous_response_id` **不在**这里：它是入口侧的有状态会话键（`to_ir` 已吸收进 IR），
/// 出站合成不需要它。
#[derive(Debug, Clone, Default)]
pub struct ResponsesCtx {
    /// 回显模型名（`None` = 不回显，与自由函数同语义）。
    pub model: Option<String>,
}

impl ProtocolRequest for ResponsesProtocol {
    type Wire = ResponsesRequest;

    fn to_ir_with_lossy(req: Self::Wire) -> Result<(IrRequest, Vec<IngressLossyMark>), ConvError> {
        // 全限定路径：trait 方法与本模块自由函数**同名**，此处显式指向自由函数（实现体即它）。
        crate::convert::openai_responses::to_ir_with_lossy(req)
    }
}

impl ProtocolResponse for ResponsesProtocol {
    type Wire = ResponsesResponse;
    type Frame = SseFrame;
    type RespCtx = ResponsesCtx;
    // Responses 的非流式与流式要的是同一组参数（模型名）⇒ 两个 ctx 同型。
    type StreamCtx = ResponsesCtx;
    type Synth = ResponsesStreamSynth;

    fn from_ir_response(resp: IrResponse, ctx: &Self::RespCtx) -> Self::Wire {
        crate::convert::openai_responses::from_ir_response(resp, ctx.model.clone())
    }

    fn stream_synth(ctx: &Self::StreamCtx) -> Self::Synth {
        ResponsesStreamSynth::new(ctx.model.clone())
    }
}

impl StreamSynth for ResponsesStreamSynth {
    type Frame = SseFrame;

    fn advance(&mut self, chunk: &IrStreamChunk) -> Vec<Self::Frame> {
        // 事件型状态机：一个 chunk 可出 0..n 帧（response.created / output_item.* / response.completed …）。
        self.next(chunk)
    }
}

#[cfg(test)]
mod tests {
    //! Responses 入口归一化 / 出口合成的字段级映射（§2.3 规范线）。锁死：input 字符串/数组两态、
    //! instructions、function_call(_output) ⇄ 工具项、reasoning item、**output_text 合成**、
    //! previous_response_id 透传、max_output_tokens / text.format 的 Responses 专有位。
    use super::*;
    use crate::ir::{ExtKind, ToolChoice};
    use serde_json::json;

    #[test]
    fn unknown_top_level_fields_become_raw_extra_body_node() {
        // P2.0f：Responses 入口的未建模顶层字段（provider 专有 extra-body）→ Raw 扩展节点。
        let req: ResponsesRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "input": "hi",
            "chat_template_kwargs": {"thinking": false}
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert_eq!(ir.extensions.len(), 1, "未建模顶层字段 → 一个 Raw 扩展节点");
        assert_eq!(ir.extensions[0].kind, ExtKind::Raw);
        assert_eq!(
            ir.extensions[0].payload["chat_template_kwargs"]["thinking"],
            json!(false)
        );
    }

    /// codex CLI Responses 线实测恒发形状（2026-08-10 本机捕获）→ 三类归置（#481 同族收口）：
    /// ① nvidia 400 实测点名的四键（`reasoning`/`include`/`client_metadata`/`prompt_cache_key`）
    ///    建模吸收、**不落 Raw**——落 Raw 会成无作用域 Always 注入严校验上游 → 400→502；
    /// ② `reasoning.effort` → ReasoningEffort 扩展（内核降级为 TZ 原生 `reasoning_effort`）；
    /// ③ nvidia 校验实测放行的两键（`store`/`parallel_tool_calls`）留在 Raw，由内核分拣：
    ///    `store` 按 openai 作用域定去留（`OPENAI_ONLY_EXTRA_KEYS`）、`parallel_tool_calls`
    ///    落 TZ 原生 DynamicToolParams（provider 中立，codex 复审 PR #487）。
    #[test]
    fn codex_shaped_request_sorts_fields_into_three_lanes() {
        let req: ResponsesRequest = serde_json::from_value(json!({
            "model": "gpt-5",
            "input": "hi",
            "reasoning": {"effort": "xhigh", "summary": "auto"},
            "include": ["reasoning.encrypted_content"],
            "client_metadata": {"session_id": "s", "turn_id": "t"},
            "prompt_cache_key": "sess-uuid",
            "store": false,
            "parallel_tool_calls": false
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert_eq!(
            ir.extensions.len(),
            2,
            "一个 Raw（scope 转发键）+ 一个 ReasoningEffort"
        );
        let raw = &ir.extensions[0];
        assert_eq!(raw.kind, ExtKind::Raw);
        for k in ["store", "parallel_tool_calls"] {
            assert!(
                raw.payload.get(k).is_some(),
                "校验放行键 `{k}` 留在 Raw 通道（内核 scope 定去留）"
            );
        }
        for k in [
            "reasoning",
            "include",
            "client_metadata",
            "prompt_cache_key",
        ] {
            assert!(
                raw.payload.get(k).is_none(),
                "严校验上游拒收键 `{k}` 绝不落 Raw（无作用域注入即 #481 同族 400）"
            );
        }
        let effort = &ir.extensions[1];
        assert_eq!(effort.kind, ExtKind::ReasoningEffort);
        assert_eq!(effort.payload, json!({"effort": "xhigh"}));
    }

    /// 建模吸收字段单独出现（无其它未建模键）→ 零 Raw 节点；非字符串 effort 宽容跳过不杀请求。
    #[test]
    fn absorbed_fields_alone_leave_no_raw_node_and_bad_effort_is_lenient() {
        let req: ResponsesRequest = serde_json::from_value(json!({
            "model": "gpt-5",
            "input": "hi",
            "include": ["reasoning.encrypted_content"],
            "client_metadata": {"session_id": "s"}
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert!(ir.extensions.is_empty(), "吸收字段不产生任何扩展节点");

        let req2: ResponsesRequest = serde_json::from_value(json!({
            "model": "gpt-5",
            "input": "hi",
            "reasoning": {"effort": 3}
        }))
        .expect("parse");
        let ir2 = to_ir(req2).expect("非法 effort 形状宽容跳过，不杀请求");
        assert!(
            ir2.extensions.is_empty(),
            "非字符串 effort → 不产生 ReasoningEffort 节点"
        );
    }

    #[test]
    fn string_input_wraps_into_single_user_message() {
        let req: ResponsesRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "input": "hello"
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert_eq!(ir.input.len(), 1);
        assert!(matches!(
            &ir.input[0],
            IrInputItem::Message { role: Role::User, content }
                if content == &[IrContentPart::Text { text: "hello".into() }]
        ));
    }

    #[test]
    fn instructions_and_array_input_normalize() {
        let req: ResponsesRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "instructions": "be terse",
            "input": [
                {"type": "message", "role": "system", "content": "also json"},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}
            ]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert_eq!(
            ir.instructions.as_deref(),
            Some("be terse\nalso json"),
            "顶层 instructions + system 消息合并"
        );
        assert_eq!(ir.input.len(), 1, "system 不留在 input");
    }

    #[test]
    fn untyped_easy_input_message_is_lossily_lowered() {
        let req: ResponsesRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "input": [{"role": "user", "content": "hello"}]
        }))
        .expect("official EasyInputMessage must parse");
        let (ir, lossy) = to_ir_with_lossy(req).expect("to_ir");
        assert!(matches!(
            &ir.input[0],
            IrInputItem::Message { role: Role::User, content }
                if content == &[IrContentPart::Text { text: "hello".into() }]
        ));
        assert_eq!(
            lossy,
            vec![IngressLossyMark {
                kind: IngressLossyKind::UnknownBlock,
                reason: LossyReason::Downgraded,
            }]
        );
    }

    #[test]
    fn blank_responses_content_parts_are_dropped() {
        let req: ResponsesRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [
                    {"type": "input_text", "text": " "},
                    {"type": "output_text", "text": "\n"}
                ]
            }]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert!(
            ir.input.is_empty(),
            "空白 Responses content 不应生成 Text 块"
        );
    }

    #[test]
    fn stream_synthesis_uses_empty_content_for_tool_only_turn() {
        let mut synth = ResponsesStreamSynth::new(Some("gpt-4o".into()));
        let frames = synth.next(&IrStreamChunk {
            id: "resp_empty".into(),
            delta: vec![],
            finish_reason: Some(FinishReason::Stop),
            usage: None,
        });
        let completed = frames
            .iter()
            .find(|frame| frame.event == Some("response.completed"))
            .expect("completed frame");
        assert!(
            completed.data.contains("\"content\":[]"),
            "空文本回合必须是空 content 数组: {}",
            completed.data
        );
    }

    #[test]
    fn function_call_and_output_map_to_tool_items() {
        let req: ResponsesRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "input": [
                {"type": "function_call", "call_id": "call_1", "name": "get_weather", "arguments": "{\"city\":\"SF\"}"},
                {"type": "function_call_output", "call_id": "call_1", "output": "sunny"}
            ]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert_eq!(ir.input.len(), 2);
        match &ir.input[0] {
            IrInputItem::ToolCall {
                id,
                name,
                arguments,
            } => {
                assert_eq!(id, "call_1");
                assert_eq!(name, "get_weather");
                assert_eq!(arguments, &json!({"city": "SF"}));
            }
            other => panic!("期望 ToolCall，得到 {other:?}"),
        }
        match &ir.input[1] {
            IrInputItem::ToolResult { call_id, content } => {
                assert_eq!(call_id, "call_1");
                assert_eq!(
                    content,
                    &[IrContentPart::Text {
                        text: "sunny".into()
                    }]
                );
            }
            other => panic!("期望 ToolResult，得到 {other:?}"),
        }
    }

    #[test]
    fn builtin_tools_without_name_are_accepted_and_dropped() {
        // 回归（codex 0.139 实测 422 根因）：Responses 工具联合体含无 `name` 的内置工具——codex
        // 一轮就发 `{"type":"web_search","external_web_access":true}`（tools[9]）。`name` 必填时
        // 整请求 `422 Unprocessable Entity: tools[9]: missing field name`、codex turn 全挂。
        // 现 `name` 可选 → 反序列化通过；`to_ir` 保留带 name 的 function 风格工具、丢弃无名内置工具
        // （厂商无关后端不可执行）。镜像 codex 真实 tools 形态（function + namespace + web_search）。
        let req: ResponsesRequest = serde_json::from_value(json!({
            "model": "mimo-v2.5-pro",
            "input": "hi",
            "tools": [
                {"type": "function", "name": "exec_command", "description": "run shell",
                 "strict": true, "parameters": {"type": "object", "properties": {}}},
                {"type": "function", "name": "update_plan", "description": "plan",
                 "strict": false, "parameters": {"type": "object"}},
                // codex namespace 工具：有 name、结构异于 function（嵌套 tools、无 parameters）。
                {"type": "namespace", "name": "multi_agent_v1", "description": "ns",
                 "tools": [{"type": "function", "name": "spawn"}]},
                // codex 内置 web_search：仅 type + external_web_access、无 name —— 旧版在此 422。
                {"type": "web_search", "external_web_access": true}
            ]
        }))
        .expect("含无名内置工具的请求应能反序列化（不再 422）");

        let ir = to_ir(req).expect("to_ir");
        let names: Vec<&str> = ir.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["exec_command", "update_plan"],
            "仅保留 function 工具；丢弃无名内置 web_search 与异构 namespace"
        );
        // exec_command 的 parameters 透传、strict 本线缺省宽容。
        assert_eq!(
            ir.tools[0].parameters,
            json!({"type": "object", "properties": {}})
        );
        assert!(!ir.tools[0].strict);
    }

    /// #442 推广回归：`custom` 工具被剥（非 function）+ `tool_choice` 指向它 → 此前 tool_choice 保留
    /// `Named("lint")` → 内核 `ToolNotFound` → 502。现用剥离后 tools 复核、清悬空引用 → 降级 `Auto`。
    #[test]
    fn dangling_named_tool_choice_after_strip_downgrades_to_auto() {
        let req: ResponsesRequest = serde_json::from_value(json!({
            "model": "mimo-v2.5-pro",
            "input": "hi",
            "tools": [{"type": "custom", "name": "lint"}],
            "tool_choice": {"type": "custom", "name": "lint"}
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert!(ir.tools.is_empty(), "custom 工具被剥");
        assert_eq!(
            ir.tool_choice,
            ToolChoice::Auto,
            "悬空 Named 降级 Auto（否则 Named(lint) → 内核 ToolNotFound → 502）"
        );
    }

    /// `Required` 但工具被剥空（仅无名内置工具）→ 无工具可强制 → 同样降级 `Auto`。
    #[test]
    fn required_tool_choice_with_empty_tools_downgrades_to_auto() {
        let req: ResponsesRequest = serde_json::from_value(json!({
            "model": "m",
            "input": "hi",
            "tools": [{"type": "web_search"}],
            "tool_choice": "required"
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert!(ir.tools.is_empty());
        assert_eq!(ir.tool_choice, ToolChoice::Auto, "Required + 无工具 → Auto");
    }

    /// 反向保证：`Named` 指向**留存**的 function 工具时不误降级（仅清悬空、不误伤合法引用）。
    #[test]
    fn named_tool_choice_to_surviving_function_tool_is_kept() {
        let req: ResponsesRequest = serde_json::from_value(json!({
            "model": "m",
            "input": "hi",
            "tools": [{"type": "function", "name": "lint", "parameters": {"type": "object"}}],
            "tool_choice": {"type": "function", "name": "lint"}
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert_eq!(
            ir.tool_choice,
            ToolChoice::Named("lint".into()),
            "合法引用保留"
        );
    }

    #[test]
    fn reasoning_item_becomes_first_class_node() {
        let req: ResponsesRequest = serde_json::from_value(json!({
            "model": "o3",
            "input": [
                {"type": "reasoning", "summary": [{"type": "summary_text", "text": "step 1"}], "encrypted_content": "ENC"}
            ]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        match &ir.input[0] {
            IrInputItem::Reasoning(node) => {
                assert_eq!(node.text.as_deref(), Some("step 1"));
                assert_eq!(node.encrypted.as_deref(), Some("ENC"));
                assert_eq!(node.origin_provider, ProviderId("openai".into()));
            }
            other => panic!("期望 Reasoning，得到 {other:?}"),
        }
    }

    #[test]
    fn responses_specific_params_map() {
        let req: ResponsesRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "input": "x",
            "max_output_tokens": 512,
            "previous_response_id": "resp_prev",
            "tool_choice": {"type": "function", "name": "f"},
            "text": {"format": {"type": "json_schema", "schema": {"type": "object"}, "strict": false}},
            "tools": [{"type": "function", "name": "f", "parameters": {"type": "object"}}]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert_eq!(
            ir.sampling.max_tokens,
            Some(512),
            "max_output_tokens → max_tokens"
        );
        assert_eq!(ir.previous_response_id.as_deref(), Some("resp_prev"));
        assert_eq!(ir.tool_choice, ToolChoice::Named("f".into()));
        assert!(matches!(
            ir.response_format,
            ResponseFormat::JsonSchema {
                strict: Some(false),
                ..
            }
        ));
        assert_eq!(ir.tools.len(), 1);
        assert_eq!(ir.tools[0].name, "f");
    }

    #[test]
    fn response_synthesis_builds_output_text_and_typed_items() {
        let ir = IrResponse {
            id: "resp_1".into(),
            served_by: None,
            served_model: None,
            output: vec![
                IrOutputItem::Reasoning(IrReasoningNode {
                    text: Some("thinking".into()),
                    encrypted: None,
                    signature: None,
                    origin_provider: ProviderId("openai".into()),
                    redacted: false,
                }),
                IrOutputItem::Message {
                    role: Role::Assistant,
                    content: vec![
                        IrContentPart::Text {
                            text: "Hello, ".into(),
                        },
                        IrContentPart::Text {
                            text: "world".into(),
                        },
                    ],
                },
                IrOutputItem::ToolCall {
                    id: "call_9".into(),
                    name: "calc".into(),
                    arguments: json!({"x": 1}),
                },
            ],
            usage: IrUsage {
                input_tokens: 10,
                output_tokens: 5,
                reasoning_tokens: 3,
                cached_tokens: 2,
                cache_write_tokens: 0,
            },
            finish_reason: FinishReason::ToolCalls,
        };
        let resp = from_ir_response(ir, Some("gpt-4o".into()));
        assert_eq!(resp.object, "response");
        // output_text = 所有 message 文本拼接（§2.3 HTTP 层合成）。
        assert_eq!(resp.output_text, "Hello, world", "output_text 合成");
        assert_eq!(resp.output.len(), 3, "reasoning + message + function_call");
        assert!(matches!(resp.output[0], OutputItem::Reasoning { .. }));
        match &resp.output[1] {
            OutputItem::Message { content, .. } => {
                assert_eq!(content.len(), 2);
                assert!(
                    matches!(&content[0], OutputContentPart::OutputText { text } if text == "Hello, ")
                );
            }
            other => panic!("期望 Message，得到 {other:?}"),
        }
        match &resp.output[2] {
            OutputItem::FunctionCall {
                call_id, arguments, ..
            } => {
                assert_eq!(call_id, "call_9");
                assert_eq!(arguments, "{\"x\":1}");
            }
            other => panic!("期望 FunctionCall，得到 {other:?}"),
        }
        assert_eq!(resp.usage.input_tokens, 10);
        assert_eq!(resp.usage.total_tokens, 15);
        assert_eq!(
            resp.usage
                .output_tokens_details
                .as_ref()
                .unwrap()
                .reasoning_tokens,
            3
        );
        assert_eq!(
            resp.usage
                .input_tokens_details
                .as_ref()
                .unwrap()
                .cached_tokens,
            2
        );
    }

    #[test]
    fn role_tool_in_responses_input_errors() {
        // Responses 工具结果应走 function_call_output，而非 role=tool 消息。
        let req: ResponsesRequest = serde_json::from_value(json!({
            "model": "m",
            "input": [{"type": "message", "role": "tool", "content": "x"}]
        }))
        .expect("parse");
        assert!(matches!(to_ir(req), Err(ConvError::UnknownRole(r)) if r == "tool"));
    }

    #[test]
    fn stream_synth_emits_function_call_events() {
        // 工具调用流式：首片发 function_call 的 output_item.added + arguments.delta；
        // 后续片仅 arguments.delta；末块发 arguments.done + output_item.done。function_call 居 output_index 1
        //（message 占 0）。
        let mut synth = ResponsesStreamSynth::new(Some("gpt-4o".into()));
        let first = IrStreamChunk {
            id: "resp_1".into(),
            delta: vec![IrDelta::ToolCall {
                index: 0,
                id: "call_1".into(),
                name: Some("get_weather".into()),
                arguments: "{\"city\":".into(),
            }],
            finish_reason: None,
            usage: None,
        };
        let frames = synth.next(&first);
        let names: Vec<_> = frames.iter().filter_map(|f| f.event).collect();
        assert_eq!(
            names,
            vec![
                "response.created",
                "response.output_item.added", // message@0 脚手架
                "response.content_part.added",
                "response.output_item.added", // function_call@1
                "response.function_call_arguments.delta",
            ],
            "首片：message 脚手架 + function_call item.added + args.delta"
        );
        assert!(
            frames[3].data.contains("\"type\":\"function_call\""),
            "function_call item: {}",
            frames[3].data
        );
        assert!(
            frames[3].data.contains("call_1"),
            "带 call_id: {}",
            frames[3].data
        );
        assert!(
            frames[3].data.contains("get_weather"),
            "带 name: {}",
            frames[3].data
        );
        assert!(
            frames[4].data.contains("function_call_arguments.delta"),
            "args.delta: {}",
            frames[4].data
        );

        // 后续片：name=None、复用同 item → 仅 args.delta。
        let cont = IrStreamChunk {
            id: "resp_1".into(),
            delta: vec![IrDelta::ToolCall {
                index: 0,
                id: "call_1".into(),
                name: None,
                arguments: "\"SF\"}".into(),
            }],
            finish_reason: None,
            usage: None,
        };
        let names: Vec<_> = synth.next(&cont).iter().filter_map(|f| f.event).collect();
        assert_eq!(
            names,
            vec!["response.function_call_arguments.delta"],
            "后续片仅 args.delta（复用同 item）"
        );

        // 末块：message 收尾 + 工具 arguments.done + output_item.done + completed。
        let tail = IrStreamChunk {
            id: "resp_1".into(),
            delta: vec![],
            finish_reason: Some(FinishReason::ToolCalls),
            usage: None,
        };
        let frames = synth.next(&tail);
        let names: Vec<_> = frames.iter().filter_map(|f| f.event).collect();
        assert_eq!(
            names,
            vec![
                "response.output_text.done",
                "response.content_part.done",
                "response.output_item.done", // message@0
                "response.function_call_arguments.done",
                "response.output_item.done", // function_call@1
                "response.completed",
            ],
            "末块：message 收尾 + 工具收尾 + completed"
        );
        // arguments.done 带累积后的完整 args（含 city/SF）。
        let done = frames
            .iter()
            .find(|f| f.event == Some("response.function_call_arguments.done"))
            .expect("有 arguments.done");
        assert!(
            done.data.contains("city") && done.data.contains("SF"),
            "完整累积 args: {}",
            done.data
        );
    }

    #[test]
    fn stream_synth_emits_reasoning_summary_events() {
        // reasoning 增量 → reasoning output item + reasoning_summary_* 事件（懒开、跨片累积、末块收尾）。
        let mut synth = ResponsesStreamSynth::new(Some("o3".into()));
        let first = IrStreamChunk {
            id: "resp_1".into(),
            delta: vec![IrDelta::Reasoning {
                text: "let me ".into(),
            }],
            finish_reason: None,
            usage: None,
        };
        let frames = synth.next(&first);
        let names: Vec<_> = frames.iter().filter_map(|f| f.event).collect();
        assert!(
            names.contains(&"response.reasoning_summary_part.added"),
            "首片应开 reasoning summary part: {names:?}"
        );
        assert!(
            names.contains(&"response.reasoning_summary_text.delta"),
            "首片应发 summary_text.delta: {names:?}"
        );
        // reasoning output item（type=reasoning）已 added。
        assert!(
            frames
                .iter()
                .any(|f| f.event == Some("response.output_item.added")
                    && f.data.contains("\"type\":\"reasoning\"")),
            "应有 reasoning output_item.added"
        );
        // summary_text.delta 携带增量文本。
        assert!(
            frames
                .iter()
                .any(|f| f.event == Some("response.reasoning_summary_text.delta")
                    && f.data.contains("let me ")),
            "summary delta 文本"
        );

        // 末块（再追加一段 reasoning + finish）：reasoning 收尾三事件 + completed。
        let tail = IrStreamChunk {
            id: "resp_1".into(),
            delta: vec![IrDelta::Reasoning {
                text: "think".into(),
            }],
            finish_reason: Some(FinishReason::Stop),
            usage: None,
        };
        let frames = synth.next(&tail);
        let names: Vec<_> = frames.iter().filter_map(|f| f.event).collect();
        assert!(
            names.contains(&"response.reasoning_summary_text.done"),
            "末块应发 summary_text.done: {names:?}"
        );
        assert!(
            names.contains(&"response.reasoning_summary_part.done"),
            "末块应发 summary_part.done: {names:?}"
        );
        assert!(
            names.contains(&"response.completed"),
            "末块 completed: {names:?}"
        );
        // summary_text.done 带跨片累积全文。
        let done = frames
            .iter()
            .find(|f| f.event == Some("response.reasoning_summary_text.done"))
            .expect("有 summary_text.done");
        assert!(
            done.data.contains("let me think"),
            "累积全文: {}",
            done.data
        );
    }

    // ───────── F19：未知 content-part 兜底（不再整请求 422）─────────

    #[test]
    fn unknown_content_part_type_degraded_not_422() {
        // 改前：未建模的 Responses content-part `type` → serde 解析失败 → 整请求 422。
        // 改后：落 Unknown 兜底 → 无文本可取则跳过 + 挂 lossy(dropped)，已知文本分片正常保留。
        let req: ResponsesRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "hi"},
                    {"type": "input_audio", "input_audio": {"data": "AAAA"}}
                ]
            }]
        }))
        .expect("含未知 content-part 的请求仍应解析成功（不再 422）");
        let (ir, lossy) = to_ir_with_lossy(req).expect("to_ir");
        match &ir.input[0] {
            IrInputItem::Message { content, .. } => {
                assert_eq!(content.len(), 1, "仅保留文本分片");
                assert!(matches!(&content[0], IrContentPart::Text { text } if text == "hi"));
            }
            other => panic!("期望 Message，得到 {other:?}"),
        }
        assert_eq!(lossy.len(), 1);
        assert_eq!(lossy[0].kind, IngressLossyKind::UnknownBlock);
        assert_eq!(lossy[0].reason, LossyReason::Dropped);
    }

    #[test]
    fn malformed_known_content_part_rejected_400_not_swallowed() {
        // 已知 type（input_text）缺 text → 落 Unknown 后甄别为畸形 → 显式 400（MalformedBlock）。
        let req: ResponsesRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text"}]
            }]
        }))
        .expect("wire 仍宽容解析");
        let err = to_ir_with_lossy(req).expect_err("畸形已知块应显式拒收");
        assert!(matches!(err, ConvError::MalformedBlock(k) if k == "input_text"));
    }
}
