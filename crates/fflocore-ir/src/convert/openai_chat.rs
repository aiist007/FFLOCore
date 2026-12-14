//! `openai_chat` —— OpenAI Chat Completions ⇄ IR（system-design §2.3 规范线基准）。
//!
//! 本期（P1.2b）覆盖**入口归一化 `to_ir`**（Chat 请求 → IR）与**出口合成 `from_ir_response`**
//! （IR 响应 → Chat 响应），即「Chat 入口可收发」的最小纵切。下游方向（IR → Chat 请求 / Chat 响应 → IR，
//! 即 Chat 作为下游 provider）随 P1.6 provider 矩阵补齐。
//!
//! 映射要点（§2.3）：`system`/`developer` message ⇄ `instructions`（多条合并）；`role=tool` ⇄ `ToolResult`；
//! assistant `tool_calls` ⇄ 独立 `ToolCall` 项；`reasoning_content`（DeepSeek 类扩展）⇄ reasoning 一等节点；
//! `reasoning_effort`（推理档位）→ `ExtKind::ReasoningEffort` 扩展（与 Responses 线 `reasoning.effort` 同落点）。
//!
//! clean-room：wire 结构按 OpenAI **公开 API 规范**手写，绝不取自 new-api（AGPL）。

use fflocore_types::ProviderId;
use serde_json::Value;

use crate::convert::ConvError;
use crate::ir::{
    FinishReason, IngressLossyKind, IngressLossyMark, IrContentPart, IrDelta, IrInputItem,
    IrOutputItem, IrReasoningNode, IrRequest, IrResponse, IrStreamChunk, IrTool, IrUsage,
    LossyReason, ResponseFormat, Role, SamplingParams, ToolChoice,
};
use crate::protocol::{ProtocolRequest, ProtocolResponse, StreamSynth};

pub use wire::{ChatRequest, ChatResponse, ChatStreamChunk};

// ───────────────────────── wire 结构（OpenAI 公开规范）─────────────────────────

/// OpenAI Chat Completions 线协议结构（按公开 API 手写，仅取本期映射所需字段）。
pub mod wire {
    use serde::{Deserialize, Serialize};
    use serde_json::{Map, Value};

    #[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
    pub struct ChatRequest {
        pub model: String,
        #[serde(default)]
        pub messages: Vec<ChatMessage>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tools: Option<Vec<ChatTool>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tool_choice: Option<ChatToolChoice>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub temperature: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub top_p: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub max_tokens: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub stop: Option<StringOrArray>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub stream: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub response_format: Option<ChatResponseFormat>,
        /// 推理档位（`"low"`/`"high"`/`"max"`…）→ [`crate::ir::ExtKind::ReasoningEffort`] 扩展、降级进
        /// TZ 原生 `chat_completion.reasoning_effort`。**必须建模**：未建模时它会经 `extra` 落 Raw →
        /// 无 scope 的 `extra_body::Always`，被注入路由/failover 链上**任意** provider——打到 anthropic
        /// 协议上游即非法顶层键 400（与 `ANTHROPIC_ONLY_EXTRA_KEYS` 记录的事故同族，方向相反），且绕过
        /// 内核「客户端是否显式要 thinking」的判定（那里只看出栈原生参数）。走原生参数后各协议出栈端
        /// 各按本协议拼写下发（anthropic 线由 TZ 译为 adaptive thinking）。
        /// 值域不在此校验（TZ 侧为 `Option<String>`，档位命名各厂商自定，如 deepseek 的 `max`）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub reasoning_effort: Option<Value>,
        /// 透传 IR 未显式建模的**顶层字段**（P2.0f extra-body）：如 nvidia NIM 的 `chat_template_kwargs`、
        /// `seed` 等 provider 专有 / 未建模参数。serde `flatten` 捕获剩余键，出栈降级时作 TZ `extra_body`
        /// 注入上游请求体（不再静默丢弃）。空 = 无此类字段（零行为变更）。
        #[serde(flatten)]
        pub extra: Map<String, Value>,
    }

    #[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
    pub struct ChatMessage {
        pub role: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub content: Option<ChatContent>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tool_calls: Option<Vec<ChatToolCall>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tool_call_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub name: Option<String>,
        /// DeepSeek 类 reasoning 扩展（§2.3 reasoning 行）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub reasoning_content: Option<String>,
    }

    /// content：字符串 或 内容分片数组（OpenAI 多态）。
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(untagged)]
    pub enum ChatContent {
        Text(String),
        Parts(Vec<ChatContentPart>),
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum ChatContentPart {
        Text {
            text: String,
        },
        ImageUrl {
            image_url: ChatImageUrl,
        },
        /// 兜底：OpenAI schema 演进中的未知 `type` 分片（`input_audio` / `file` / `video_url` …）
        /// 宽容捕获 → 转换层降级（取顶层 `text` 或跳过）并 warn，绝不让整请求 422（F19 根因）。
        /// 注意：untagged 兜底也会吞掉「已知 type 但字段残缺」的畸形分片（serde tag 命中后 payload
        /// 失败仍回落兜底）——这类分片在转换层由 `reject_malformed_known_part` 甄别为显式 400，
        /// 宽容只给真正未知的 type。
        #[serde(untagged)]
        Unknown(Value),
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ChatImageUrl {
        pub url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub detail: Option<String>,
    }

    /// `stop`：单串 或 串数组。
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(untagged)]
    pub enum StringOrArray {
        One(String),
        Many(Vec<String>),
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ChatTool {
        #[serde(rename = "type")]
        pub kind: String,
        pub function: ChatFunctionDef,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ChatFunctionDef {
        pub name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub parameters: Option<Value>,
    }

    /// tool_choice：模式串（auto/none/required）或具名（`{type:function,function:{name}}`）。
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(untagged)]
    pub enum ChatToolChoice {
        Mode(String),
        Named(ChatNamedToolChoice),
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ChatNamedToolChoice {
        #[serde(rename = "type")]
        pub kind: String,
        pub function: ChatToolChoiceFn,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ChatToolChoiceFn {
        pub name: String,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ChatToolCall {
        pub id: String,
        #[serde(rename = "type")]
        pub kind: String,
        pub function: ChatFunctionCall,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ChatFunctionCall {
        pub name: String,
        /// ⚠️ OpenAI 把 arguments 编码成 **JSON 字符串**（非对象）。
        pub arguments: String,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum ChatResponseFormat {
        Text,
        JsonObject,
        JsonSchema { json_schema: Value },
    }

    // ── 响应侧 ──
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ChatResponse {
        pub id: String,
        #[serde(default = "chat_completion_object")]
        pub object: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub model: Option<String>,
        pub choices: Vec<ChatChoice>,
        pub usage: ChatUsage,
    }

    fn chat_completion_object() -> String {
        "chat.completion".to_string()
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ChatChoice {
        pub index: u32,
        pub message: ChatMessage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub finish_reason: Option<String>,
    }

    #[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
    pub struct ChatUsage {
        pub prompt_tokens: u64,
        pub completion_tokens: u64,
        pub total_tokens: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub completion_tokens_details: Option<CompletionTokensDetails>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub prompt_tokens_details: Option<PromptTokensDetails>,
    }

    #[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
    pub struct CompletionTokensDetails {
        #[serde(default)]
        pub reasoning_tokens: u64,
    }

    #[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
    pub struct PromptTokensDetails {
        #[serde(default)]
        pub cached_tokens: u64,
    }

    // ── 流式块（P1.5b）──
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ChatStreamChunk {
        pub id: String,
        #[serde(default = "chat_chunk_object")]
        pub object: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub model: Option<String>,
        pub choices: Vec<ChatStreamChoice>,
    }

    fn chat_chunk_object() -> String {
        "chat.completion.chunk".to_string()
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ChatStreamChoice {
        pub index: u32,
        pub delta: ChatStreamDelta,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub finish_reason: Option<String>,
    }

    #[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
    pub struct ChatStreamDelta {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub role: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub content: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub reasoning_content: Option<String>,
        /// 流式工具调用增量（首片带 id+type+name，后续片仅追加 function.arguments 片段）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tool_calls: Option<Vec<ChatStreamToolCall>>,
    }

    /// 流式 `tool_calls[]` 项（OpenAI 流式：`index` 必带以定位多路并行；`id`/`type` 仅首片带）。
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ChatStreamToolCall {
        pub index: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub id: Option<String>,
        #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
        pub kind: Option<String>,
        pub function: ChatStreamFunctionCall,
    }

    #[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
    pub struct ChatStreamFunctionCall {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub name: Option<String>,
        /// 参数 JSON 串的增量片段（客户端跨片拼接为完整 JSON）。
        pub arguments: String,
    }
}

use wire::{
    ChatContent, ChatContentPart, ChatFunctionCall, ChatResponseFormat, ChatToolCall,
    ChatToolChoice, ChatUsage, CompletionTokensDetails, PromptTokensDetails, StringOrArray,
};

// ───────────────────────── 入口：Chat 请求 → IR ─────────────────────────
// ── 自由函数（P2 收尾：**降级为 crate 内部实现**）────────────────────────────────
// 它们现在是 `protocol::ProtocolRequest` / `ProtocolResponse` 各 impl 的实现体，也是
// `convert::protocol_trait_equivalence` 里「两份实现必须逐字段一致」的参照物。
// **公开入口只有 trait**；本模块的 `#[cfg(test)]` 单测与本 crate 内调用可用这些函数。

/// OpenAI Chat 请求 → 中立 IR（入口归一化，§2.3）。入栈 lossy 标记**丢弃**——供不计量路径。
/// 计量入口用 [`to_ir_with_lossy`] 收集并发 `fflocore_ingress_lossy_total`。
#[cfg(test)] // 仅测试使用：生产入口是 `protocol::ProtocolRequest`
pub(crate) fn to_ir(req: ChatRequest) -> Result<IrRequest, ConvError> {
    to_ir_with_lossy(req).map(|(ir, _)| ir)
}

/// OpenAI Chat 请求 → 中立 IR + 入栈有损标记（未知/不可表达内容分片挂标，由网关入口发
/// `fflocore_ingress_lossy_total`，与出栈 lossy 镜像，与 anthropic 入口同口径）。
pub(crate) fn to_ir_with_lossy(
    req: ChatRequest,
) -> Result<(IrRequest, Vec<IngressLossyMark>), ConvError> {
    let mut lossy: Vec<IngressLossyMark> = Vec::new();
    let mut instructions: Vec<String> = Vec::new();
    let mut input: Vec<IrInputItem> = Vec::new();

    for msg in &req.messages {
        let role = role_from_wire(&msg.role)?;
        match role {
            // system / developer → instructions（多条合并，§2.3）。
            Role::System => {
                if let Some(content) = &msg.content {
                    instructions.push(flatten_text(content, &mut lossy)?);
                }
            }
            // role=tool → ToolResult（§2.3 工具结果回填）。
            Role::Tool => {
                let call_id = msg
                    .tool_call_id
                    .clone()
                    .ok_or(ConvError::MissingField("tool_call_id"))?;
                let content = match &msg.content {
                    Some(c) => content_to_parts(c, &mut lossy)?,
                    None => Vec::new(),
                };
                input.push(IrInputItem::ToolResult { call_id, content });
            }
            Role::User | Role::Assistant => {
                // reasoning_content（历史回传）→ reasoning 一等节点。
                // wire 无 origin 信息 → 置 "unknown"：§2.4 默认落 Strip 安全侧（P1.4 据 model 精化）。
                if let Some(rc) = &msg.reasoning_content {
                    input.push(IrInputItem::Reasoning(IrReasoningNode {
                        text: Some(rc.clone()),
                        encrypted: None,
                        signature: None,
                        origin_provider: ProviderId("unknown".to_string()),
                        redacted: false,
                    }));
                }
                // 正文（assistant 可能仅 tool_calls 而 content=None）。
                if let Some(content) = &msg.content {
                    let parts = content_to_parts(content, &mut lossy)?;
                    if !parts.is_empty() {
                        input.push(IrInputItem::Message {
                            role,
                            content: parts,
                        });
                    }
                }
                // assistant tool_calls → 独立 ToolCall 项（arguments 由 JSON 串解析为 Value）。
                if let Some(tcs) = &msg.tool_calls {
                    for tc in tcs {
                        input.push(IrInputItem::ToolCall {
                            id: tc.id.clone(),
                            name: tc.function.name.clone(),
                            arguments: parse_tool_args(&tc.function.arguments)?,
                        });
                    }
                }
            }
        }
    }

    let tools = req
        .tools
        .unwrap_or_default()
        .into_iter()
        .map(|t| IrTool {
            name: t.function.name,
            description: t.function.description,
            parameters: t
                .function
                .parameters
                .unwrap_or_else(|| serde_json::json!({})),
            // OpenAI function.strict 本线未建模（P1.3 本批只接 anthropic 线），缺省宽容。
            strict: false,
        })
        .collect();

    // `reasoning_effort` → ReasoningEffort 扩展（内核降级为 TZ 原生 `reasoning_effort`，跨协议出栈）。
    // 与 Responses 线同款：非字符串 effort 宽容跳过（OpenAI 端这形状本就非法，不值得杀整请求）。
    let mut extensions = crate::convert::raw_extra_extensions(req.extra);
    if let Some(effort) = req.reasoning_effort.as_ref().and_then(Value::as_str) {
        extensions.push(crate::ir::IrExtNode {
            kind: crate::ir::ExtKind::ReasoningEffort,
            payload: serde_json::json!({ "effort": effort }),
        });
    }

    Ok((
        IrRequest {
            model_hint: Some(req.model),
            instructions: (!instructions.is_empty()).then(|| instructions.join("\n")),
            input,
            tools,
            tool_choice: map_tool_choice(req.tool_choice),
            response_format: map_response_format(req.response_format),
            sampling: SamplingParams {
                temperature: req.temperature,
                top_p: req.top_p,
                max_tokens: req.max_tokens,
                stop: map_stop(req.stop),
            },
            stream: req.stream.unwrap_or(false),
            previous_response_id: None,
            // P2.0f：未建模的顶层字段（provider 专有 extra-body）收进 Raw 扩展节点，出栈透传上游；
            // 其后跟 ReasoningEffort（已建模，走原生参数而非 extra-body）。
            extensions,
        },
        lossy,
    ))
}

// ───────────────────────── 出口：IR 响应 → Chat 响应 ─────────────────────────

/// 中立 IR 响应 → OpenAI Chat 响应（出口合成，§2.3）。
///
/// 所有 output 项折叠进单条 assistant message（Chat 每 choice 一条）：文本分片拼接为 `content`，
/// reasoning 折进 `reasoning_content`，ToolCall 折进 `tool_calls`（arguments 序列化回 JSON 串）。
pub(crate) fn from_ir_response(resp: IrResponse, model: Option<String>) -> ChatResponse {
    let mut text_segments: Vec<String> = Vec::new();
    let mut reasoning_segments: Vec<String> = Vec::new();
    let mut tool_calls: Vec<ChatToolCall> = Vec::new();

    for item in resp.output {
        match item {
            IrOutputItem::Message { content, .. } => {
                for part in content {
                    if let IrContentPart::Text { text } = part {
                        text_segments.push(text);
                    }
                    // 非文本输出分片在 Chat 响应里罕见（多模态输出留 P4）。
                }
            }
            IrOutputItem::Reasoning(node) => {
                if let Some(t) = node.text {
                    reasoning_segments.push(t);
                }
            }
            IrOutputItem::ToolCall {
                id,
                name,
                arguments,
            } => {
                tool_calls.push(ChatToolCall {
                    id,
                    kind: "function".to_string(),
                    function: ChatFunctionCall {
                        name,
                        arguments: serde_json::to_string(&arguments)
                            .unwrap_or_else(|_| "{}".to_string()),
                    },
                });
            }
        }
    }

    let message = wire::ChatMessage {
        role: "assistant".to_string(),
        content: (!text_segments.is_empty()).then(|| ChatContent::Text(text_segments.concat())),
        tool_calls: (!tool_calls.is_empty()).then_some(tool_calls),
        tool_call_id: None,
        name: None,
        reasoning_content: (!reasoning_segments.is_empty()).then(|| reasoning_segments.concat()),
    };

    ChatResponse {
        id: resp.id,
        object: "chat.completion".to_string(),
        model,
        choices: vec![wire::ChatChoice {
            index: 0,
            message,
            finish_reason: Some(finish_to_wire(resp.finish_reason).to_string()),
        }],
        usage: usage_to_wire(resp.usage),
    }
}

// ───────────────────────── 出口：IR 流式块 → Chat 流式块 ─────────────────────────

/// 中立流式块 → OpenAI Chat `chat.completion.chunk`（§2.3 流式合成，P1.5b/P1.5c）。
///
/// 文本增量折进 `delta.content`、reasoning 增量折进 `delta.reasoning_content`、工具调用增量折进
/// `delta.tool_calls`（首片带 id+type+name、后续片仅追加 arguments 片段）；带增量时附 `role=assistant`
/// （客户端按同值合并，无害）；末块透传 `finish_reason`、`delta` 空。`[DONE]` 哨兵由 L0 在流尾追加。
pub(crate) fn stream_chunk(chunk: &IrStreamChunk, model: Option<String>) -> wire::ChatStreamChunk {
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut tool_calls: Vec<wire::ChatStreamToolCall> = Vec::new();
    for d in &chunk.delta {
        match d {
            IrDelta::Text { text } => content.push_str(text),
            IrDelta::Reasoning { text } => reasoning.push_str(text),
            // Chat Completions 没有 provider-neutral 的 signature/redacted carrier；不把不透明数据
            // 误当成可见 reasoning_content。
            IrDelta::ReasoningSignature { .. } | IrDelta::RedactedReasoning { .. } => {}
            // 工具调用增量：首片（带 name）才带 id + type="function"，后续片仅追加 arguments 片段。
            IrDelta::ToolCall {
                index,
                id,
                name,
                arguments,
            } => {
                let first = name.is_some();
                tool_calls.push(wire::ChatStreamToolCall {
                    index: *index,
                    id: first.then(|| id.clone()),
                    kind: first.then(|| "function".to_string()),
                    function: wire::ChatStreamFunctionCall {
                        name: name.clone(),
                        arguments: arguments.clone(),
                    },
                });
            }
        }
    }
    let (has_content, has_reasoning, has_tools) = (
        !content.is_empty(),
        !reasoning.is_empty(),
        !tool_calls.is_empty(),
    );
    let delta = wire::ChatStreamDelta {
        role: (has_content || has_reasoning || has_tools).then(|| "assistant".to_string()),
        content: has_content.then_some(content),
        reasoning_content: has_reasoning.then_some(reasoning),
        tool_calls: has_tools.then_some(tool_calls),
    };
    wire::ChatStreamChunk {
        id: chunk.id.clone(),
        object: "chat.completion.chunk".to_string(),
        model,
        choices: vec![wire::ChatStreamChoice {
            index: 0,
            delta,
            finish_reason: chunk.finish_reason.map(|f| finish_to_wire(f).to_string()),
        }],
    }
}

// ───────────────────────── 协议 trait 实现（P2 原型） ─────────────────────────

/// Chat 的协议标记类型：`ProtocolRequest` + `ProtocolResponse` 的**成对**实现（P2 原型）。
///
/// trait 方法一律转调本模块既有自由函数——**行为零变化的迁移**。自由函数保留：它们既是 trait 的实现体，
/// 也是本模块单测的直调面。等价性由 `convert::protocol_trait_equivalence` 的 `protocol_trait_chat_*` 用例守住。
pub struct ChatProtocol;

/// Chat 出站参数（`ProtocolResponse::RespCtx` 与 `StreamCtx` 同型）：当前只有模型名
///（响应回显 + 流式帧 `model` 字段）。日后再有 Chat 私有出站参数，加在此结构体上，不动 trait 主签名。
#[derive(Debug, Clone, Default)]
pub struct ChatCtx {
    /// 回显模型名（`None` = 不回显，与自由函数同语义）。
    pub model: Option<String>,
}

/// Chat 流式合成器（`StreamSynth`）：逐块直译，**无跨块累积态**——`&mut self` 与状态槽位只为对齐 trait 形状。
#[derive(Debug, Clone, Default)]
pub struct ChatStreamSynth {
    model: Option<String>,
}

impl ChatStreamSynth {
    /// 新建合成器；`model` 为回显模型名。
    pub fn new(model: Option<String>) -> Self {
        Self { model }
    }
}

impl ProtocolRequest for ChatProtocol {
    type Wire = ChatRequest;

    fn to_ir_with_lossy(req: Self::Wire) -> Result<(IrRequest, Vec<IngressLossyMark>), ConvError> {
        // 全限定路径：trait 方法与本模块自由函数**同名**，此处显式指向自由函数（实现体即它）。
        crate::convert::openai_chat::to_ir_with_lossy(req)
    }
}

impl ProtocolResponse for ChatProtocol {
    type Wire = ChatResponse;
    type Frame = wire::ChatStreamChunk;
    type RespCtx = ChatCtx;
    // Chat 的非流式与流式要的是同一组参数（模型名）⇒ 两个 ctx 同型。
    type StreamCtx = ChatCtx;
    type Synth = ChatStreamSynth;

    fn from_ir_response(resp: IrResponse, ctx: &Self::RespCtx) -> Self::Wire {
        crate::convert::openai_chat::from_ir_response(resp, ctx.model.clone())
    }

    fn stream_synth(ctx: &Self::StreamCtx) -> Self::Synth {
        ChatStreamSynth::new(ctx.model.clone())
    }
}

impl StreamSynth for ChatStreamSynth {
    type Frame = wire::ChatStreamChunk;

    fn advance(&mut self, chunk: &IrStreamChunk) -> Vec<Self::Frame> {
        // Chat 无跨块累积态：每个 IR chunk 恰好一帧（含仅带 finish_reason 的收尾块）。
        vec![stream_chunk(chunk, self.model.clone())]
    }
}

// ───────────────────────── 内部 helper ─────────────────────────

fn role_from_wire(s: &str) -> Result<Role, ConvError> {
    match s {
        // OpenAI 新 `developer` 角色语义等同 system（§2.3 system→instructions）。
        "system" | "developer" => Ok(Role::System),
        "user" => Ok(Role::User),
        "assistant" => Ok(Role::Assistant),
        "tool" => Ok(Role::Tool),
        other => Err(ConvError::UnknownRole(other.to_string())),
    }
}

/// OpenAI Chat content-part 已建模 `type` 集合：畸形（tag 命中但字段残缺）与真未知的甄别依据。
const KNOWN_CHAT_PART_TYPES: &[&str] = &["text", "image_url"];

/// `Unknown` 兜底甄别：已知 `type` 落进兜底说明分片本身畸形（必填字段残缺/类型错）——显式拒收
/// （入口 400），决不宽容降级静默丢；宽容只给真正未知的 type。与 anthropic 入口同策略。
fn reject_malformed_known_part(v: &Value, site: &str) -> Result<(), ConvError> {
    let known = v
        .get("type")
        .and_then(Value::as_str)
        .filter(|kind| KNOWN_CHAT_PART_TYPES.contains(kind));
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

fn content_to_parts(
    c: &ChatContent,
    lossy: &mut Vec<IngressLossyMark>,
) -> Result<Vec<IrContentPart>, ConvError> {
    match c {
        ChatContent::Text(s) if s.trim().is_empty() => Ok(Vec::new()),
        ChatContent::Text(s) => Ok(vec![IrContentPart::Text { text: s.clone() }]),
        ChatContent::Parts(ps) => {
            let mut out: Vec<IrContentPart> = Vec::with_capacity(ps.len());
            for p in ps {
                match p {
                    ChatContentPart::Text { text } if !text.trim().is_empty() => {
                        out.push(IrContentPart::Text { text: text.clone() })
                    }
                    ChatContentPart::Text { .. } => {}
                    // `data:<mime>;base64,…` → 内联字节分片；`https://…` → 远端 URL 分片（见
                    // `IrContentPart::from_image_url`：混为一谈会让 TZ 去 GET 一个 data URI）。
                    ChatContentPart::ImageUrl { image_url } => {
                        out.push(IrContentPart::from_image_url(
                            image_url.url.clone(),
                            image_url.detail.clone(),
                        ));
                    }
                    ChatContentPart::Unknown(v) => {
                        reject_malformed_known_part(v, "chat.content")?;
                        lower_unknown_part(v, &mut out, "chat.content", lossy);
                    }
                }
            }
            Ok(out)
        }
    }
}

/// 仅抽取文本（system/developer message 拍平为 instructions 串）。畸形已知分片仍显式拒收 400；
/// 未知分片无文本可取则跳过 + 挂 lossy（不进 instructions）。
fn flatten_text(c: &ChatContent, lossy: &mut Vec<IngressLossyMark>) -> Result<String, ConvError> {
    match c {
        ChatContent::Text(s) => Ok(s.clone()),
        ChatContent::Parts(ps) => {
            let mut buf: Vec<IrContentPart> = Vec::new();
            for p in ps {
                match p {
                    ChatContentPart::Text { text } => {
                        buf.push(IrContentPart::Text { text: text.clone() })
                    }
                    ChatContentPart::ImageUrl { .. } => {}
                    ChatContentPart::Unknown(v) => {
                        reject_malformed_known_part(v, "chat.system")?;
                        lower_unknown_part(v, &mut buf, "chat.system", lossy);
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

fn parse_tool_args(s: &str) -> Result<Value, ConvError> {
    if s.trim().is_empty() {
        return Ok(serde_json::json!({}));
    }
    serde_json::from_str(s).map_err(|e| ConvError::ToolArguments(e.to_string()))
}

fn map_tool_choice(tc: Option<ChatToolChoice>) -> ToolChoice {
    match tc {
        None => ToolChoice::Auto,
        Some(ChatToolChoice::Mode(m)) => match m.as_str() {
            "none" => ToolChoice::None,
            "required" => ToolChoice::Required,
            _ => ToolChoice::Auto, // "auto" 或未知 → Auto
        },
        Some(ChatToolChoice::Named(n)) => ToolChoice::Named(n.function.name),
    }
}

fn map_response_format(rf: Option<ChatResponseFormat>) -> ResponseFormat {
    match rf {
        None | Some(ChatResponseFormat::Text) => ResponseFormat::Text,
        Some(ChatResponseFormat::JsonObject) => ResponseFormat::JsonObject,
        Some(ChatResponseFormat::JsonSchema { json_schema }) => ResponseFormat::JsonSchema {
            schema: json_schema
                .get("schema")
                .cloned()
                .unwrap_or_else(|| json_schema.clone()),
            strict: json_schema.get("strict").and_then(Value::as_bool),
        },
    }
}

fn map_stop(stop: Option<StringOrArray>) -> Vec<String> {
    match stop {
        None => Vec::new(),
        Some(StringOrArray::One(s)) => vec![s],
        Some(StringOrArray::Many(v)) => v,
    }
}

fn finish_to_wire(f: FinishReason) -> &'static str {
    match f {
        FinishReason::Stop => "stop",
        FinishReason::Length => "length",
        FinishReason::ToolCalls => "tool_calls",
        FinishReason::ContentFilter => "content_filter",
    }
}

fn usage_to_wire(u: IrUsage) -> ChatUsage {
    ChatUsage {
        prompt_tokens: u.input_tokens,
        // OpenAI 语义：completion_tokens 已含 reasoning（reasoning_tokens 为其明细子集）。
        completion_tokens: u.output_tokens,
        total_tokens: u.input_tokens + u.output_tokens,
        completion_tokens_details: (u.reasoning_tokens > 0).then_some(CompletionTokensDetails {
            reasoning_tokens: u.reasoning_tokens,
        }),
        prompt_tokens_details: (u.cached_tokens > 0).then_some(PromptTokensDetails {
            cached_tokens: u.cached_tokens,
        }),
    }
}

#[cfg(test)]
mod tests {
    //! Chat 入口归一化 / 出口合成的字段级映射（§2.3 全字段映射的规范线子集）。
    //! 这是「IR 建模边界错→全链路返工」的第二道防线：锁死 system→instructions、tool 往返、
    //! reasoning 一等节点、tool_calls 的 JSON 串 ⇄ Value、usage 明细字段改名。
    use super::*;
    use crate::ir::ExtKind;
    use serde_json::json;

    #[test]
    fn unknown_top_level_fields_become_raw_extra_body_node() {
        // OpenAI SDK 的 `extra_body=` 把 provider 专有字段并到请求顶层（如 nvidia NIM chat_template_kwargs）。
        // 这些 IR 未建模的顶层键应被捕获进 Raw 扩展节点（出栈降级时透传为 TZ extra_body），不再静默丢弃。
        let req: ChatRequest = serde_json::from_value(json!({
            "model": "deepseek-ai/deepseek-v4-flash",
            "messages": [{"role": "user", "content": "hi"}],
            "chat_template_kwargs": {"thinking": false},
            "seed": 42
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert_eq!(
            ir.extensions.len(),
            1,
            "未建模顶层字段应收进一个 Raw 扩展节点"
        );
        assert_eq!(ir.extensions[0].kind, ExtKind::Raw);
        assert_eq!(
            ir.extensions[0].payload["chat_template_kwargs"]["thinking"],
            json!(false)
        );
        assert_eq!(ir.extensions[0].payload["seed"], json!(42));
    }

    #[test]
    fn modeled_fields_do_not_leak_into_extensions() {
        // 已建模字段（temperature→sampling、stream 等）不得进 extra-body（否则会重复注入上游）。
        let req: ChatRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "hi"}],
            "temperature": 0.5,
            "stream": false
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert!(
            ir.extensions.is_empty(),
            "已建模字段不进 extensions: {:?}",
            ir.extensions
        );
    }

    #[test]
    fn reasoning_effort_becomes_native_ext_not_raw_extra_body() {
        // opencode 等 OpenAI 兼容客户端选档位（low/medium/high/max）时，`reasoning_effort` 走 Chat
        // 请求顶层。它必须落 ReasoningEffort 扩展（→ TZ 原生参数），**不得**落 Raw：Raw 会成无 scope 的
        // `extra_body::Always` 注入链上任意 provider，打到 anthropic 协议上游即非法顶层键 400。
        // 值域不校验——`max` 是 deepseek 侧档位命名，TZ 侧为 `Option<String>` 原样下发。
        let req: ChatRequest = serde_json::from_value(json!({
            "model": "deepseek-v4-flash",
            "messages": [{"role": "user", "content": "hi"}],
            "reasoning_effort": "max"
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert_eq!(ir.extensions.len(), 1, "只应有 ReasoningEffort 一个节点");
        assert_eq!(ir.extensions[0].kind, ExtKind::ReasoningEffort);
        assert_eq!(ir.extensions[0].payload, json!({"effort": "max"}));
    }

    #[test]
    fn reasoning_effort_coexists_with_raw_extra_and_tolerates_non_string() {
        // ① 与未建模顶层字段并存（各占一个节点，互不吞并）。
        let req: ChatRequest = serde_json::from_value(json!({
            "model": "glm-5.2",
            "messages": [{"role": "user", "content": "hi"}],
            "reasoning_effort": "high",
            "chat_template_kwargs": {"thinking": true}
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert_eq!(ir.extensions.len(), 2, "Raw + ReasoningEffort 各一");
        assert_eq!(ir.extensions[0].kind, ExtKind::Raw);
        assert!(
            ir.extensions[0].payload.get("reasoning_effort").is_none(),
            "已建模字段不得再泄漏进 Raw extra（否则上游被重复注入）"
        );
        assert_eq!(ir.extensions[1].kind, ExtKind::ReasoningEffort);

        // ② 非字符串 effort：宽容跳过（与 Responses 线同款），不产节点也不杀请求。
        let req: ChatRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "hi"}],
            "reasoning_effort": 3
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert!(
            ir.extensions.is_empty(),
            "非字符串 effort 宽容跳过: {:?}",
            ir.extensions
        );
    }

    #[test]
    fn system_message_folds_into_instructions() {
        let req: ChatRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "messages": [
                {"role": "system", "content": "be terse"},
                {"role": "developer", "content": "use json"},
                {"role": "user", "content": "hi"}
            ]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert_eq!(
            ir.instructions.as_deref(),
            Some("be terse\nuse json"),
            "system + developer 合并进 instructions"
        );
        assert_eq!(ir.input.len(), 1, "system/developer 不留在 input 序列");
        assert!(matches!(
            ir.input[0],
            IrInputItem::Message {
                role: Role::User,
                ..
            }
        ));
    }

    #[test]
    fn tool_call_and_result_roundtrip_through_ir() {
        let req: ChatRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "messages": [
                {"role": "user", "content": "weather?"},
                {"role": "assistant", "tool_calls": [
                    {"id": "call_1", "type": "function",
                     "function": {"name": "get_weather", "arguments": "{\"city\":\"SF\"}"}}
                ]},
                {"role": "tool", "tool_call_id": "call_1", "content": "sunny"}
            ]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        // user message + tool_call + tool_result = 3 项
        assert_eq!(ir.input.len(), 3);
        match &ir.input[1] {
            IrInputItem::ToolCall {
                id,
                name,
                arguments,
            } => {
                assert_eq!(id, "call_1");
                assert_eq!(name, "get_weather");
                assert_eq!(
                    arguments,
                    &json!({"city": "SF"}),
                    "arguments 由 JSON 串解析为 Value"
                );
            }
            other => panic!("期望 ToolCall，得到 {other:?}"),
        }
        match &ir.input[2] {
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
    fn reasoning_content_becomes_first_class_node_with_safe_origin() {
        let req: ChatRequest = serde_json::from_value(json!({
            "model": "deepseek-reasoner",
            "messages": [
                {"role": "assistant", "reasoning_content": "step 1...", "content": "answer"}
            ]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        // reasoning 先于正文：Reasoning 节点 + Message
        assert_eq!(ir.input.len(), 2);
        match &ir.input[0] {
            IrInputItem::Reasoning(node) => {
                assert_eq!(node.text.as_deref(), Some("step 1..."));
                assert_eq!(
                    node.origin_provider,
                    ProviderId("unknown".into()),
                    "wire 无 origin → 默认安全侧（§2.4 默认 Strip）"
                );
            }
            other => panic!("期望 Reasoning，得到 {other:?}"),
        }
    }

    #[test]
    fn request_params_map_through() {
        let req: ChatRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "x"}],
            "temperature": 0.7,
            "max_tokens": 256,
            "stop": ["\n\n", "END"],
            "stream": true,
            "tool_choice": {"type": "function", "function": {"name": "f"}},
            "response_format": {"type": "json_schema", "json_schema": {"name": "s"}},
            "tools": [{"type": "function", "function": {"name": "f", "description": "d", "parameters": {"type": "object"}}}]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert_eq!(ir.sampling.temperature, Some(0.7));
        assert_eq!(ir.sampling.max_tokens, Some(256));
        assert_eq!(
            ir.sampling.stop,
            vec!["\n\n".to_string(), "END".to_string()]
        );
        assert!(ir.stream);
        assert_eq!(ir.tool_choice, ToolChoice::Named("f".to_string()));
        assert!(matches!(
            ir.response_format,
            ResponseFormat::JsonSchema { .. }
        ));
        assert_eq!(ir.tools.len(), 1);
        assert_eq!(ir.tools[0].name, "f");
    }

    #[test]
    fn json_schema_uses_nested_schema_and_preserves_strict() {
        let req: ChatRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "return json"}],
            "response_format": {
                "type": "json_schema",
                "json_schema": {
                    "name": "answer",
                    "schema": {"type": "object", "properties": {"ok": {"type": "boolean"}}},
                    "strict": false
                }
            }
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert_eq!(
            ir.response_format,
            ResponseFormat::JsonSchema {
                schema: json!({"type": "object", "properties": {"ok": {"type": "boolean"}}}),
                strict: Some(false),
            }
        );
    }

    #[test]
    fn blank_chat_content_does_not_create_text_block() {
        let req: ChatRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "  \n\t"}]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert!(
            ir.input.is_empty(),
            "空白 content 不应生成 Text 块: {:?}",
            ir.input
        );
    }

    #[test]
    fn response_synthesis_folds_output_into_assistant_message() {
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
                    content: vec![IrContentPart::Text {
                        text: "hello".into(),
                    }],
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
        let chat = from_ir_response(ir, Some("gpt-4o".into()));
        let choice = &chat.choices[0];
        assert_eq!(choice.finish_reason.as_deref(), Some("tool_calls"));
        let msg = &choice.message;
        assert_eq!(msg.content, Some(ChatContent::Text("hello".into())));
        assert_eq!(msg.reasoning_content.as_deref(), Some("thinking"));
        let tcs = msg.tool_calls.as_ref().expect("应有 tool_calls");
        assert_eq!(tcs[0].id, "call_9");
        assert_eq!(
            tcs[0].function.arguments, "{\"x\":1}",
            "arguments 序列化回 JSON 串"
        );
        // usage 明细改名
        assert_eq!(chat.usage.prompt_tokens, 10);
        assert_eq!(chat.usage.completion_tokens, 5);
        assert_eq!(chat.usage.total_tokens, 15);
        assert_eq!(
            chat.usage
                .completion_tokens_details
                .as_ref()
                .unwrap()
                .reasoning_tokens,
            3
        );
        assert_eq!(
            chat.usage
                .prompt_tokens_details
                .as_ref()
                .unwrap()
                .cached_tokens,
            2
        );
    }

    #[test]
    fn unknown_role_errors() {
        let req: ChatRequest = serde_json::from_value(json!({
            "model": "m",
            "messages": [{"role": "robot", "content": "x"}]
        }))
        .expect("parse");
        assert!(matches!(to_ir(req), Err(ConvError::UnknownRole(r)) if r == "robot"));
    }

    #[test]
    fn stream_chunk_folds_text_and_reasoning_then_finish() {
        // 内容块：文本折进 content、reasoning 折进 reasoning_content、附 role=assistant。
        let chunk = IrStreamChunk {
            id: "r1".into(),
            delta: vec![
                IrDelta::Reasoning { text: "th".into() },
                IrDelta::Text { text: "hi".into() },
            ],
            finish_reason: None,
            usage: None,
        };
        let w = stream_chunk(&chunk, Some("gpt-4o".into()));
        assert_eq!(w.object, "chat.completion.chunk");
        assert_eq!(w.model.as_deref(), Some("gpt-4o"));
        let d = &w.choices[0].delta;
        assert_eq!(d.content.as_deref(), Some("hi"));
        assert_eq!(d.reasoning_content.as_deref(), Some("th"));
        assert_eq!(d.role.as_deref(), Some("assistant"));
        assert!(w.choices[0].finish_reason.is_none());

        // 收尾块：仅 finish_reason、delta 空。
        let tail = IrStreamChunk {
            id: "r1".into(),
            delta: Vec::new(),
            finish_reason: Some(FinishReason::Stop),
            usage: None,
        };
        let w = stream_chunk(&tail, None);
        assert_eq!(w.choices[0].finish_reason.as_deref(), Some("stop"));
        assert!(w.choices[0].delta.content.is_none());
        assert!(w.choices[0].delta.role.is_none(), "空增量块不附 role");
    }

    #[test]
    fn stream_chunk_emits_tool_call_deltas() {
        // 首片（带 name）→ delta.tool_calls 出 index + id + type=function + name + arguments 片段。
        let first = IrStreamChunk {
            id: "r1".into(),
            delta: vec![IrDelta::ToolCall {
                index: 0,
                id: "call_1".into(),
                name: Some("get_weather".into()),
                arguments: "{\"city\":".into(),
            }],
            finish_reason: None,
            usage: None,
        };
        let w = stream_chunk(&first, Some("gpt-4o".into()));
        let d = &w.choices[0].delta;
        assert_eq!(d.role.as_deref(), Some("assistant"), "带增量附 role");
        let tcs = d.tool_calls.as_ref().expect("应有 tool_calls");
        assert_eq!(tcs[0].index, 0);
        assert_eq!(tcs[0].id.as_deref(), Some("call_1"), "首片带 id");
        assert_eq!(tcs[0].kind.as_deref(), Some("function"), "首片带 type");
        assert_eq!(tcs[0].function.name.as_deref(), Some("get_weather"));
        assert_eq!(tcs[0].function.arguments, "{\"city\":");

        // 后续片（name=None）→ 仅 index + arguments 片段，无 id/type/name。
        let cont = IrStreamChunk {
            id: "r1".into(),
            delta: vec![IrDelta::ToolCall {
                index: 0,
                id: "call_1".into(),
                name: None,
                arguments: "\"SF\"}".into(),
            }],
            finish_reason: Some(FinishReason::ToolCalls),
            usage: None,
        };
        let w = stream_chunk(&cont, None);
        let tcs = w.choices[0]
            .delta
            .tool_calls
            .as_ref()
            .expect("应有 tool_calls");
        assert_eq!(tcs[0].index, 0, "后续片仍带 index 定位");
        assert!(tcs[0].id.is_none(), "后续片不带 id");
        assert!(tcs[0].kind.is_none(), "后续片不带 type");
        assert!(tcs[0].function.name.is_none(), "后续片不带 name");
        assert_eq!(tcs[0].function.arguments, "\"SF\"}");
        assert_eq!(
            w.choices[0].finish_reason.as_deref(),
            Some("tool_calls"),
            "末片透传 tool_calls 收尾"
        );
    }

    // ───────── 识图：image_url 的 data URI vs 远端 URL ─────────

    /// 客户端内联图（`image_url.url` = `data:…;base64,…`）→ IR 内联字节分片（剥 `data:` 前缀）；
    /// 远端 URL 仍是 `ImageUrl`。改前二者同走 `ImageUrl` → 出栈落 TZ `File::Url` → TZ 去 GET 一个
    /// data URI → 整请求失败（识图 502 的根因）。
    #[test]
    fn data_uri_image_lowers_to_inline_bytes_remote_url_unchanged() {
        let req: ChatRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "这是什么"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,QUJD", "detail": "low"}},
                    {"type": "image_url", "image_url": {"url": "https://example.com/a.png"}}
                ]
            }]
        }))
        .expect("parse");
        let (ir, lossy) = to_ir_with_lossy(req).expect("to_ir");
        let IrInputItem::Message { content, .. } = &ir.input[0] else {
            panic!("首项应是消息");
        };
        assert_eq!(
            content[1],
            IrContentPart::ImageBase64 {
                mime: "image/png".into(),
                data: "QUJD".into(),
                detail: Some("low".into()),
            },
            "data URI → 内联字节分片"
        );
        assert_eq!(
            content[2],
            IrContentPart::ImageUrl {
                url: "https://example.com/a.png".into(),
                detail: None,
            },
            "远端 URL 不受影响"
        );
        assert!(lossy.is_empty(), "识图是无损路径，不该挂 lossy");
    }

    // ───────── F19：未知 content-part 兜底（不再整请求 422）─────────

    #[test]
    fn unknown_content_part_type_degraded_not_422() {
        // 改前：未建模的 content-part `type`（如 OpenAI 新增 `input_audio`）→ serde 解析失败 → 整请求 422。
        // 改后：落 Unknown 兜底 → 无文本可取则跳过 + 挂 lossy(dropped)，已知文本分片正常保留。
        let req: ChatRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "看这段音频"},
                    {"type": "input_audio", "input_audio": {"data": "AAAA", "format": "wav"}}
                ]
            }]
        }))
        .expect("含未知 content-part 的请求仍应解析成功（不再 422）");
        let (ir, lossy) = to_ir_with_lossy(req).expect("to_ir");
        // 文本分片保留，未知分片被丢弃。
        match &ir.input[0] {
            IrInputItem::Message { content, .. } => {
                assert_eq!(content.len(), 1, "仅保留文本分片，未知 input_audio 被丢");
                assert!(
                    matches!(&content[0], IrContentPart::Text { text } if text == "看这段音频")
                );
            }
            other => panic!("期望 Message，得到 {other:?}"),
        }
        assert_eq!(lossy.len(), 1, "未知分片挂一条 lossy");
        assert_eq!(lossy[0].kind, IngressLossyKind::UnknownBlock);
        assert_eq!(lossy[0].reason, LossyReason::Dropped);
    }

    #[test]
    fn unknown_content_part_with_toplevel_text_downgraded() {
        // 未知 type 但带顶层 text → 降级取文本（lossy=downgraded），不丢内容。
        let req: ChatRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "messages": [{
                "role": "user",
                "content": [{"type": "future_note", "text": "salvage me"}]
            }]
        }))
        .expect("parse");
        let (ir, lossy) = to_ir_with_lossy(req).expect("to_ir");
        match &ir.input[0] {
            IrInputItem::Message { content, .. } => {
                assert!(
                    matches!(&content[0], IrContentPart::Text { text } if text == "salvage me")
                );
            }
            other => panic!("期望 Message，得到 {other:?}"),
        }
        assert_eq!(lossy[0].reason, LossyReason::Downgraded);
    }

    #[test]
    fn malformed_known_content_part_rejected_400_not_swallowed() {
        // 已知 type（text）但必填字段残缺 → 落 Unknown 兜底后被甄别为畸形 → 显式 400（MalformedBlock），
        // 决不宽容降级静默丢（否则用户正文被静默吞更隐蔽）。
        let req: ChatRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "messages": [{
                "role": "user",
                "content": [{"type": "text"}]  // 缺 text 字段 = 畸形已知块
            }]
        }))
        .expect("wire 仍宽容解析（落 Unknown，由转换层甄别）");
        let err = to_ir_with_lossy(req).expect_err("畸形已知块应显式拒收");
        assert!(matches!(err, ConvError::MalformedBlock(k) if k == "text"));
    }
}
