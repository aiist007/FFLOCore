//! `gemini` —— Google Gemini `generateContent` ⇄ IR 归一化（system-design §2.5）。
//!
//! TZ 无 Gemini 入口——全自建（architecture §3.2）。本期（P1.2d）覆盖**入口归一化 `to_ir`**（Gemini 请求 → IR）
//! 与**出口合成 `from_ir_response`**（IR 响应 → Gemini 响应）。
//!
//! §2.5 映射要点：
//! - `systemInstruction` → IR `instructions`；
//! - `contents: [{role, parts}]`（role: user/**model**→Assistant）→ IR input；
//! - `parts[].text`（带 `thought:true` 标志即 reasoning）/ `inlineData` / `fileData` / `functionCall` / `functionResponse`
//!   → IR `Text` / `Reasoning` / `File` / `ToolCall` / `ToolResult`；
//! - `tools[].functionDeclarations` → IR tools；`generationConfig`（temperature/maxOutputTokens/thinkingConfig 等）→ 采样 + 扩展。
//!
//! ⚠️ **PRD §5.3 CAVEAT**：参考实现的 Gemini→OpenAI 转换**不支持 function calling**——本转换器经自建 IR
//! **补齐**（`functionCall`/`functionResponse` ⇄ `ToolCall`/`ToolResult`）。Gemini 的工具调用**无 call id**，
//! 以函数名作为 IR 侧匹配键（`ToolCall.id = name`、`ToolResult.call_id = name`）。
//!
//! 内联 base64（`inlineData`）：图像 → IR `ImageBase64` 一等分片；非图像仍依赖对象存储卸载（P1.6）
//! → 显式报错、不静默丢。`fileData`（URI 引用）→ `File` 节点。
//! Gemini wire 键为 **camelCase**（`#[serde(rename_all = "camelCase")]`）。
//!
//! clean-room：wire 结构按 Google **公开 API 规范**手写，绝不取自 new-api（AGPL）。

use fflocore_types::ProviderId;
use serde_json::Value;

use crate::convert::ConvError;
use crate::ir::{
    BlobRef, ExtKind, FinishReason, IngressLossyKind, IngressLossyMark, IrContentPart, IrDelta,
    IrExtNode, IrInputItem, IrOutputItem, IrReasoningNode, IrRequest, IrResponse, IrStreamChunk,
    IrTool, IrUsage, LossyReason, ResponseFormat, Role, SamplingParams, ToolChoice,
};
use crate::protocol::{ProtocolRequest, ProtocolResponse, StreamSynth};

pub use wire::{GenerateContentRequest, GenerateContentResponse};

// ───────────────────────── wire 结构（Gemini 公开规范，camelCase）─────────────────────────

/// Gemini `generateContent` 线协议结构（按公开 API 手写，仅取本期映射所需字段）。
pub mod wire {
    use serde::{Deserialize, Serialize};
    use serde_json::{Map, Value};

    #[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct GenerateContentRequest {
        #[serde(default)]
        pub contents: Vec<Content>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub system_instruction: Option<Content>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tools: Option<Vec<GeminiTool>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tool_config: Option<ToolConfig>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub generation_config: Option<GenerationConfig>,
        /// 透传 IR 未建模的顶层字段（P2.0f extra-body）。serde `flatten` 捕获剩余键（camelCase 已建模字段
        /// 不落此），出栈作 TZ `extra_body` 注入上游。空 = 无（零行为变更）。
        #[serde(flatten)]
        pub extra: Map<String, Value>,
    }

    #[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
    pub struct Content {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub role: Option<String>,
        #[serde(default)]
        pub parts: Vec<Part>,
    }

    /// part：按**字段存在性**区分（Gemini 不用 `type` 标签）。
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(untagged)]
    pub enum Part {
        /// 文本；`thought:true` 标志即 reasoning 思维（§2.5）。
        Text {
            text: String,
            #[serde(default, skip_serializing_if = "is_false")]
            thought: bool,
        },
        InlineData {
            #[serde(rename = "inlineData")]
            inline_data: InlineData,
        },
        FileData {
            #[serde(rename = "fileData")]
            file_data: FileData,
        },
        FunctionCall {
            #[serde(rename = "functionCall")]
            function_call: FunctionCall,
        },
        FunctionResponse {
            #[serde(rename = "functionResponse")]
            function_response: FunctionResponse,
        },
        /// 兜底：Gemini schema 演进中的未知 part（`executableCode` / `codeExecutionResult` /
        /// `videoMetadata` …）宽容捕获 → 转换层降级（取顶层 `text` 或跳过）并 warn，绝不让整请求
        /// 422（F19 根因）。**必须是最后一个变体**——untagged 按声明序匹配，`Value` 吞一切。
        /// Gemini 无 `type` 标签、无法甄别「畸形已知 part」，畸形 part 同样落此并降级（可接受）。
        #[serde(untagged)]
        Unknown(Value),
    }

    fn is_false(b: &bool) -> bool {
        !*b
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct InlineData {
        pub mime_type: String,
        pub data: String,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct FileData {
        pub mime_type: String,
        pub file_uri: String,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct FunctionCall {
        pub name: String,
        #[serde(default)]
        pub args: Value,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct FunctionResponse {
        pub name: String,
        #[serde(default)]
        pub response: Value,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct GeminiTool {
        #[serde(rename = "functionDeclarations", default)]
        pub function_declarations: Vec<FunctionDeclaration>,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct FunctionDeclaration {
        pub name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub parameters: Option<Value>,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct ToolConfig {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub function_calling_config: Option<FunctionCallingConfig>,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct FunctionCallingConfig {
        /// AUTO | ANY | NONE。
        pub mode: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub allowed_function_names: Option<Vec<String>>,
    }

    #[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct GenerationConfig {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub temperature: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub top_p: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub max_output_tokens: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub stop_sequences: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub response_mime_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub response_schema: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub thinking_config: Option<ThinkingConfig>,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct ThinkingConfig {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub thinking_budget: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub include_thoughts: Option<bool>,
    }

    // ── 响应侧 ──

    #[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct GenerateContentResponse {
        pub candidates: Vec<Candidate>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub usage_metadata: Option<UsageMetadata>,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct Candidate {
        pub content: Content,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub finish_reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub index: Option<u32>,
    }

    #[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct UsageMetadata {
        #[serde(default)]
        pub prompt_token_count: u64,
        #[serde(default)]
        pub candidates_token_count: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub thoughts_token_count: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub cached_content_token_count: Option<u64>,
    }
}

use wire::{Content, FunctionCall, GenerationConfig, InlineData, Part, ThinkingConfig, ToolConfig};

// ───────────────────────── 入口：Gemini 请求 → IR ─────────────────────────
// ── 自由函数（P2 收尾：**降级为 crate 内部实现**）────────────────────────────────
// 它们现在是 `protocol::ProtocolRequest` / `ProtocolResponse` 各 impl 的实现体，也是
// `convert::protocol_trait_equivalence` 里「两份实现必须逐字段一致」的参照物。
// **公开入口只有 trait**；本模块的 `#[cfg(test)]` 单测与本 crate 内调用可用这些函数。

/// Gemini `generateContent` 请求 → 中立 IR（入口归一化，§2.5）。
#[cfg(test)] // 仅测试使用：生产入口是 `protocol::ProtocolRequest`
pub(crate) fn to_ir(req: GenerateContentRequest) -> Result<IrRequest, ConvError> {
    to_ir_with_lossy(req).map(|(ir, _)| ir)
}

/// Gemini 请求 → 中立 IR + 入栈有损标记（未知/不可表达 part 挂标，由网关入口发
/// `fflocore_ingress_lossy_total`，与出栈 lossy 镜像，与 anthropic 入口同口径）。
pub(crate) fn to_ir_with_lossy(
    req: GenerateContentRequest,
) -> Result<(IrRequest, Vec<IngressLossyMark>), ConvError> {
    let mut lossy: Vec<IngressLossyMark> = Vec::new();
    let instructions = req
        .system_instruction
        .map(|c| flatten_content_text(c, &mut lossy));

    let mut input: Vec<IrInputItem> = Vec::new();
    for content in req.contents {
        let role = role_from_wire(content.role.as_deref())?;
        lower_content(role, content.parts, &mut input, &mut lossy)?;
    }

    let tools = req
        .tools
        .unwrap_or_default()
        .into_iter()
        .flat_map(|t| t.function_declarations)
        .map(|f| IrTool {
            name: f.name,
            description: f.description,
            parameters: f.parameters.unwrap_or_else(|| serde_json::json!({})),
            // Gemini 无 strict 对应物，缺省宽容。
            strict: false,
        })
        .collect();

    let (sampling, response_format, mut extensions) =
        lower_generation_config(req.generation_config)?;
    // P2.0f：未建模顶层字段 → Raw 扩展节点（与 generationConfig 的 ThinkingBudget 并存），出栈透传上游。
    extensions.extend(crate::convert::raw_extra_extensions(req.extra));

    Ok((
        IrRequest {
            model_hint: None, // Gemini 模型在 URL path（`models/{model}:generateContent`），不在 body；由 L0 注入（P1.5）。
            instructions,
            input,
            tools,
            tool_choice: map_tool_choice(req.tool_config),
            response_format,
            sampling,
            stream: false, // 流式由 `streamGenerateContent` 端点决定（L0/P1.5），不在 body。
            previous_response_id: None,
            extensions,
        },
        lossy,
    ))
}

/// 单条 Gemini content → IR 项：text/file 聚合为 `Message`，functionCall/Response/thought 拆为独立项。
fn lower_content(
    role: Role,
    parts: Vec<Part>,
    input: &mut Vec<IrInputItem>,
    lossy: &mut Vec<IngressLossyMark>,
) -> Result<(), ConvError> {
    let mut buf: Vec<IrContentPart> = Vec::new();
    for part in parts {
        match part {
            Part::Text { text, thought } => {
                if thought {
                    // 思维 part（§2.5）→ reasoning 一等节点。
                    flush_buf(&mut buf, role, input);
                    input.push(IrInputItem::Reasoning(IrReasoningNode {
                        text: Some(text),
                        encrypted: None,
                        signature: None,
                        origin_provider: ProviderId("google".to_string()),
                        redacted: false,
                    }));
                } else {
                    buf.push(IrContentPart::Text { text });
                }
            }
            Part::FileData { file_data } => buf.push(IrContentPart::File {
                mime: file_data.mime_type,
                data_ref: BlobRef {
                    uri: file_data.file_uri,
                },
            }),
            Part::InlineData { inline_data } => {
                let InlineData { mime_type, data } = inline_data;
                // 图像内联 base64 → IR 一等内联字节分片（出栈落 TZ `File::Base64`，不触网）。
                // MIME type 大小写不敏感（RFC 2045 §5.1）：`Image/PNG` 也得认，否则一张 PNG 会被
                // 下面那条 else 说成「非图像」而 400。
                if mime_type
                    .as_bytes()
                    .get(..6)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"image/"))
                {
                    buf.push(IrContentPart::ImageBase64 {
                        mime: mime_type,
                        data,
                        detail: None,
                    });
                } else {
                    // 音频 / 视频 / PDF 等非图像内联字节仍依赖对象存储卸载（P1.6 仅建模未实装）：
                    // 显式报错、不静默丢（§2.1）。文案英文（`ConvError` 的拒绝面契约，见 convert/mod.rs）。
                    return Err(ConvError::Unsupported(format!(
                        "inline non-image data (mime `{mime_type}`) requires object storage offload"
                    )));
                }
            }
            Part::FunctionCall { function_call } => {
                flush_buf(&mut buf, role, input);
                let FunctionCall { name, args } = function_call;
                input.push(IrInputItem::ToolCall {
                    // Gemini 工具调用无 id，以函数名为匹配键（PRD §5.3 CAVEAT 自建补齐）。
                    id: name.clone(),
                    name,
                    arguments: args,
                });
            }
            Part::FunctionResponse { function_response } => {
                flush_buf(&mut buf, role, input);
                input.push(IrInputItem::ToolResult {
                    call_id: function_response.name,
                    content: vec![IrContentPart::Text {
                        text: value_to_text(&function_response.response),
                    }],
                });
            }
            // 未知 part：跳过 + 挂 lossy（绝不 422 整请求，F19）。
            Part::Unknown(v) => lower_unknown_part(&v, "gemini.content", lossy),
        }
    }
    flush_buf(&mut buf, role, input);
    Ok(())
}

fn flush_buf(buf: &mut Vec<IrContentPart>, role: Role, input: &mut Vec<IrInputItem>) {
    if !buf.is_empty() {
        input.push(IrInputItem::Message {
            role,
            content: std::mem::take(buf),
        });
    }
}

// ───────────────────────── 出口：IR 响应 → Gemini 响应 ─────────────────────────

/// 中立 IR 响应 → Gemini `generateContent` 响应（出口合成，§2.5）。
#[cfg(test)] // 仅测试使用：生产入口是 `protocol::ProtocolResponse`（走 `from_ir_response_with_options`）
pub(crate) fn from_ir_response(resp: IrResponse) -> GenerateContentResponse {
    from_ir_response_with_options(resp, true)
}

/// IR 响应 → Gemini 响应，并按请求的 `thinkingConfig.includeThoughts` 决定是否输出思维分片。
pub(crate) fn from_ir_response_with_options(
    resp: IrResponse,
    include_thoughts: bool,
) -> GenerateContentResponse {
    let mut parts: Vec<Part> = Vec::new();
    for item in resp.output {
        match item {
            IrOutputItem::Message { content, .. } => {
                for p in content {
                    if let IrContentPart::Text { text } = p {
                        parts.push(Part::Text {
                            text,
                            thought: false,
                        });
                    }
                }
            }
            IrOutputItem::Reasoning(node) if include_thoughts => {
                if let Some(text) = node.text {
                    parts.push(Part::Text {
                        text,
                        thought: true,
                    });
                }
            }
            IrOutputItem::Reasoning(_) => {}
            IrOutputItem::ToolCall {
                name, arguments, ..
            } => {
                parts.push(Part::FunctionCall {
                    function_call: FunctionCall {
                        name,
                        args: arguments,
                    },
                });
            }
        }
    }

    GenerateContentResponse {
        candidates: vec![wire::Candidate {
            content: Content {
                role: Some("model".to_string()),
                parts,
            },
            finish_reason: Some(finish_to_wire(resp.finish_reason).to_string()),
            index: Some(0),
        }],
        usage_metadata: Some(usage_to_wire(resp.usage)),
    }
}

// ───────────────────────── 出口：IR 流式块 → Gemini 流式块 ─────────────────────────

/// Gemini `streamGenerateContent`（`alt=sse`）流式合成器（§2.5 / P1.5c）。
///
/// Gemini 流式即**部分 `GenerateContentResponse` 序列**：文本增量 → `parts[].text`、reasoning 增量 →
/// `parts[].text(thought=true)` 即时出帧；末块透传 `finishReason` + usage。Gemini 无 `[DONE]` 哨兵，流自然结束。
///
/// **工具调用**：Gemini 的 `functionCall` 要求 `args` 为**完整 JSON 对象**（非 OpenAI 式字符串片段），故工具调用
/// 增量须按 IR 工具序位**跨块累积**（首片取 name、各片拼 arguments），待末块（`finish_reason`）一次性解析落成
/// `functionCall` parts。纯累积块（无文本/思维、未收尾、无 usage）不出帧（返回 `None`）。
pub struct GeminiStreamSynth {
    /// 累积中的工具调用（按首见序位排列）。
    tools: Vec<ToolAcc>,
    include_thoughts: bool,
}

impl Default for GeminiStreamSynth {
    fn default() -> Self {
        Self::new_with_options(true)
    }
}

/// 单个工具调用的累积态（name 取首片、args 跨片拼接）。
struct ToolAcc {
    index: u32,
    name: String,
    args: String,
}

impl GeminiStreamSynth {
    /// 新建合成器。
    pub fn new() -> Self {
        Self::new_with_options(true)
    }

    /// 新建合成器，并控制是否输出 reasoning 分片。
    pub fn new_with_options(include_thoughts: bool) -> Self {
        Self {
            tools: Vec::new(),
            include_thoughts,
        }
    }

    /// 推进一个 IR chunk → 可选部分响应（纯工具累积块返回 `None`，待末块统一吐 functionCall）。
    pub fn next(&mut self, chunk: &IrStreamChunk) -> Option<GenerateContentResponse> {
        let mut parts: Vec<Part> = Vec::new();
        for d in &chunk.delta {
            match d {
                IrDelta::Text { text } => parts.push(Part::Text {
                    text: text.clone(),
                    thought: false,
                }),
                IrDelta::Reasoning { text } if self.include_thoughts => parts.push(Part::Text {
                    text: text.clone(),
                    thought: true,
                }),
                IrDelta::Reasoning { .. } => {}
                // Gemini wire 没有 Anthropic signature/redacted 的等价增量载体；保守丢弃不透明数据。
                IrDelta::ReasoningSignature { .. } | IrDelta::RedactedReasoning { .. } => {}
                IrDelta::ToolCall {
                    index,
                    name,
                    arguments,
                    ..
                } => {
                    // 累积（不即时出帧）：按 index find-or-push。
                    let pos = self.tools.iter().position(|t| t.index == *index);
                    let acc = match pos {
                        Some(p) => &mut self.tools[p],
                        None => {
                            self.tools.push(ToolAcc {
                                index: *index,
                                name: String::new(),
                                args: String::new(),
                            });
                            self.tools.last_mut().expect("刚 push 必有")
                        }
                    };
                    if let Some(n) = name
                        && !n.is_empty()
                    {
                        acc.name = n.clone();
                    }
                    acc.args.push_str(arguments);
                }
            }
        }
        // 末块：累积的工具调用落成完整 functionCall（args 串解析为对象；空/非法 → {}）。
        if chunk.finish_reason.is_some() {
            for t in self.tools.drain(..) {
                let args = if t.args.trim().is_empty() {
                    serde_json::json!({})
                } else {
                    serde_json::from_str(&t.args).unwrap_or_else(|_| serde_json::json!({}))
                };
                parts.push(Part::FunctionCall {
                    function_call: FunctionCall { name: t.name, args },
                });
            }
        }
        // 纯累积块（无 parts、未收尾、无 usage）→ 不出帧。
        if parts.is_empty() && chunk.finish_reason.is_none() && chunk.usage.is_none() {
            return None;
        }
        Some(GenerateContentResponse {
            candidates: vec![wire::Candidate {
                content: Content {
                    role: Some("model".to_string()),
                    parts,
                },
                finish_reason: chunk.finish_reason.map(|f| finish_to_wire(f).to_string()),
                index: Some(0),
            }],
            usage_metadata: chunk.usage.map(usage_to_wire),
        })
    }
}

// ───────────────────────── 内部 helper ─────────────────────────

fn role_from_wire(role: Option<&str>) -> Result<Role, ConvError> {
    match role {
        // Gemini `model` 角色 ⇄ IR `Assistant`（§2.5）；缺省按 user。
        Some("model") => Ok(Role::Assistant),
        Some("user") | None => Ok(Role::User),
        Some(other) => Err(ConvError::UnknownRole(other.to_string())),
    }
}

/// 未知 part 跳过 + warn + 挂 lossy(dropped)，绝不静默丢、更不 422（F19）。Gemini part 按 untagged
/// **字段存在性**匹配：带合法 `text` 的分片必先命中 `Part::Text`，故落到此处的未知 part 恒无可取文本
/// （不同于内部标签的 openai_chat/responses——那里 tag 不符即使带 text 也降级取文本）。日志用 part 首键辨识。
fn lower_unknown_part(v: &Value, site: &str, lossy: &mut Vec<IngressLossyMark>) {
    let kind = v
        .as_object()
        .and_then(|o| o.keys().next())
        .map(String::as_str)
        .unwrap_or("<non-object>");
    tracing::warn!(part_key = %kind, site, "未知 Gemini part：无法表达，跳过（lossy=dropped）");
    lossy.push(IngressLossyMark {
        kind: IngressLossyKind::UnknownBlock,
        reason: LossyReason::Dropped,
    });
}

fn flatten_content_text(c: Content, lossy: &mut Vec<IngressLossyMark>) -> String {
    let mut out: Vec<String> = Vec::new();
    for p in c.parts {
        match p {
            Part::Text { text, .. } => out.push(text),
            // 未知 part 在 system_instruction 中：跳过 + 挂 lossy，不静默丢（F19）。
            Part::Unknown(v) => lower_unknown_part(&v, "gemini.system", lossy),
            _ => {}
        }
    }
    out.join("\n")
}

/// functionResponse 的 `response`（对象）文本化（字符串直取、其余 JSON 序列化）。
fn value_to_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn map_tool_choice(tc: Option<ToolConfig>) -> ToolChoice {
    let Some(cfg) = tc.and_then(|t| t.function_calling_config) else {
        return ToolChoice::Auto;
    };
    match cfg.mode.to_ascii_uppercase().as_str() {
        "NONE" => ToolChoice::None,
        "ANY" => {
            // ANY + 单个 allowedFunctionNames → 具名强制；否则 Required。
            match cfg.allowed_function_names.as_deref() {
                Some([only]) => ToolChoice::Named(only.clone()),
                _ => ToolChoice::Required,
            }
        }
        // "AUTO" 或未知 → Auto。
        _ => ToolChoice::Auto,
    }
}

/// `generationConfig` → (采样, 响应格式, 扩展节点)。
fn lower_generation_config(
    cfg: Option<GenerationConfig>,
) -> Result<(SamplingParams, ResponseFormat, Vec<IrExtNode>), ConvError> {
    let Some(cfg) = cfg else {
        return Ok((SamplingParams::default(), ResponseFormat::Text, Vec::new()));
    };

    let sampling = SamplingParams {
        temperature: cfg.temperature,
        top_p: cfg.top_p,
        max_tokens: cfg.max_output_tokens,
        stop: cfg.stop_sequences.unwrap_or_default(),
    };

    // responseMimeType "application/json" (+ responseSchema) → 结构化输出。
    let response_format = match cfg.response_mime_type.as_deref() {
        Some("application/json") => match cfg.response_schema {
            Some(schema) => ResponseFormat::JsonSchema {
                schema,
                strict: Some(true),
            },
            None => ResponseFormat::JsonObject,
        },
        _ => ResponseFormat::Text,
    };

    let mut extensions = Vec::new();
    if let Some(ThinkingConfig {
        thinking_budget: Some(budget),
        ..
    }) = cfg.thinking_config
    {
        match budget {
            -1 | 0 => {}
            0.. => extensions.push(IrExtNode {
                kind: ExtKind::ThinkingBudget,
                payload: serde_json::json!({ "budget_tokens": budget }),
            }),
            _ => {
                return Err(ConvError::Unsupported(format!(
                    "unsupported Gemini thinking budget: {budget}"
                )));
            }
        }
    }

    Ok((sampling, response_format, extensions))
}

fn finish_to_wire(f: FinishReason) -> &'static str {
    match f {
        FinishReason::Stop => "STOP",
        FinishReason::Length => "MAX_TOKENS",
        // Gemini 无 tool 专属 finishReason，工具调用回合以 STOP 结束。
        FinishReason::ToolCalls => "STOP",
        FinishReason::ContentFilter => "SAFETY",
    }
}

fn usage_to_wire(u: IrUsage) -> wire::UsageMetadata {
    wire::UsageMetadata {
        prompt_token_count: u.input_tokens,
        candidates_token_count: u.output_tokens,
        thoughts_token_count: (u.reasoning_tokens > 0).then_some(u.reasoning_tokens),
        cached_content_token_count: (u.cached_tokens > 0).then_some(u.cached_tokens),
    }
}

// ───────────────────────── 协议 trait 实现（P2 原型） ─────────────────────────

/// Gemini 的协议标记类型：`ProtocolRequest` + `ProtocolResponse` 的**成对**实现（P2 原型）。
///
/// trait 方法一律转调本模块既有自由函数 / 状态机——**行为零变化的迁移**。等价性由
/// `convert::protocol_trait_equivalence` 的 `protocol_trait_gemini_*` 用例守住（含 `include_thoughts` 两个取值）。
pub struct GeminiProtocol;

/// Gemini 出站参数（`ProtocolResponse::Ctx`）：`thinkingConfig.includeThoughts` 的出口侧投影。
///
/// 默认 `true`——与本模块 `from_ir_response`（无选项版）及 `GeminiStreamSynth::default()` 的既有缺省一致。
#[derive(Debug, Clone, Copy)]
pub struct GeminiCtx {
    /// 是否把 reasoning 输出为 `thought: true` 的 part。
    pub include_thoughts: bool,
}

impl Default for GeminiCtx {
    fn default() -> Self {
        Self {
            include_thoughts: true,
        }
    }
}

impl ProtocolRequest for GeminiProtocol {
    type Wire = GenerateContentRequest;

    fn to_ir_with_lossy(req: Self::Wire) -> Result<(IrRequest, Vec<IngressLossyMark>), ConvError> {
        // 全限定路径：trait 方法与本模块自由函数**同名**，此处显式指向自由函数（实现体即它）。
        crate::convert::gemini::to_ir_with_lossy(req)
    }
}

impl ProtocolResponse for GeminiProtocol {
    type Wire = GenerateContentResponse;
    type Frame = GenerateContentResponse;
    type RespCtx = GeminiCtx;
    // Gemini 的非流式与流式要的是同一组参数（`includeThoughts`）⇒ 两个 ctx 同型。
    type StreamCtx = GeminiCtx;
    type Synth = GeminiStreamSynth;

    fn from_ir_response(resp: IrResponse, ctx: &Self::RespCtx) -> Self::Wire {
        crate::convert::gemini::from_ir_response_with_options(resp, ctx.include_thoughts)
    }

    fn stream_synth(ctx: &Self::StreamCtx) -> Self::Synth {
        GeminiStreamSynth::new_with_options(ctx.include_thoughts)
    }
}

impl StreamSynth for GeminiStreamSynth {
    type Frame = GenerateContentResponse;

    fn advance(&mut self, chunk: &IrStreamChunk) -> Vec<Self::Frame> {
        // 纯工具累积块不出帧（`None`）→ 空 Vec；这是「一个 chunk 对应 0..n 帧」的非平凡一侧。
        self.next(chunk).into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    //! Gemini 入口归一化 / 出口合成的字段级映射（§2.5）。锁死：systemInstruction→instructions、
    //! model 角色→Assistant、thought part→reasoning、**functionCall/Response 补齐（PRD §5.3 CAVEAT）**、
    //! thinkingConfig→扩展节点、usageMetadata（thoughts→reasoning_tokens）、camelCase 键。
    use super::*;
    use serde_json::json;

    #[test]
    fn unknown_top_level_fields_become_raw_extra_body_node() {
        // P2.0f：Gemini 入口的未建模顶层字段（如 `cachedContent`）→ Raw 扩展节点，出栈透传上游。
        let req: GenerateContentRequest = serde_json::from_value(json!({
            "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
            "cachedContent": "projects/x/cachedContents/abc"
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert_eq!(ir.extensions.len(), 1, "未建模顶层字段 → 一个 Raw 扩展节点");
        assert_eq!(ir.extensions[0].kind, ExtKind::Raw);
        assert_eq!(
            ir.extensions[0].payload["cachedContent"],
            json!("projects/x/cachedContents/abc")
        );
    }

    #[test]
    fn system_instruction_and_model_role() {
        let req: GenerateContentRequest = serde_json::from_value(json!({
            "systemInstruction": {"parts": [{"text": "be terse"}]},
            "contents": [
                {"role": "user", "parts": [{"text": "hi"}]},
                {"role": "model", "parts": [{"text": "yo"}]}
            ]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert_eq!(ir.instructions.as_deref(), Some("be terse"));
        assert_eq!(ir.input.len(), 2);
        assert!(matches!(
            ir.input[0],
            IrInputItem::Message {
                role: Role::User,
                ..
            }
        ));
        assert!(
            matches!(
                ir.input[1],
                IrInputItem::Message {
                    role: Role::Assistant,
                    ..
                }
            ),
            "Gemini model 角色 → IR Assistant"
        );
    }

    #[test]
    fn thought_part_becomes_reasoning() {
        let req: GenerateContentRequest = serde_json::from_value(json!({
            "contents": [{"role": "model", "parts": [
                {"text": "思考中", "thought": true},
                {"text": "答案"}
            ]}]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        // reasoning(thought) + message(text) = 2 项
        assert_eq!(ir.input.len(), 2);
        match &ir.input[0] {
            IrInputItem::Reasoning(n) => {
                assert_eq!(n.text.as_deref(), Some("思考中"));
                assert_eq!(n.origin_provider, ProviderId("google".into()));
            }
            other => panic!("期望 Reasoning，得到 {other:?}"),
        }
        assert!(matches!(&ir.input[1], IrInputItem::Message { .. }));
    }

    #[test]
    fn function_call_and_response_bridge_caveat() {
        // PRD §5.3 CAVEAT：参考实现不支持 Gemini function calling，本转换器自建补齐。
        let req: GenerateContentRequest = serde_json::from_value(json!({
            "contents": [
                {"role": "model", "parts": [{"functionCall": {"name": "get_weather", "args": {"city": "SF"}}}]},
                {"role": "user", "parts": [{"functionResponse": {"name": "get_weather", "response": {"temp": 20}}}]}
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
                assert_eq!(name, "get_weather");
                assert_eq!(id, "get_weather", "Gemini 无 call id → 以函数名为键");
                assert_eq!(arguments, &json!({"city": "SF"}));
            }
            other => panic!("期望 ToolCall，得到 {other:?}"),
        }
        match &ir.input[1] {
            IrInputItem::ToolResult { call_id, content } => {
                assert_eq!(call_id, "get_weather");
                assert_eq!(
                    content,
                    &[IrContentPart::Text {
                        text: "{\"temp\":20}".into()
                    }]
                );
            }
            other => panic!("期望 ToolResult，得到 {other:?}"),
        }
    }

    #[test]
    fn generation_config_maps_sampling_and_thinking() {
        let req: GenerateContentRequest = serde_json::from_value(json!({
            "contents": [],
            "toolConfig": {"functionCallingConfig": {"mode": "ANY", "allowedFunctionNames": ["f"]}},
            "generationConfig": {
                "temperature": 0.3,
                "maxOutputTokens": 800,
                "stopSequences": ["END"],
                "responseMimeType": "application/json",
                "responseSchema": {"type": "object"},
                "thinkingConfig": {"thinkingBudget": 1024}
            }
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert_eq!(ir.sampling.temperature, Some(0.3));
        assert_eq!(
            ir.sampling.max_tokens,
            Some(800),
            "maxOutputTokens → max_tokens"
        );
        assert_eq!(ir.sampling.stop, vec!["END".to_string()]);
        assert!(matches!(
            ir.response_format,
            ResponseFormat::JsonSchema { .. }
        ));
        assert_eq!(
            ir.tool_choice,
            ToolChoice::Named("f".into()),
            "ANY+单 allowed → 具名"
        );
        assert_eq!(ir.extensions.len(), 1);
        assert_eq!(ir.extensions[0].kind, ExtKind::ThinkingBudget);
    }

    #[test]
    fn thinking_budget_handles_dynamic_disable_and_invalid_values() {
        for (budget, expected) in [
            (-1, None),
            (0, None),
            (1024, Some(json!({"budget_tokens": 1024}))),
        ] {
            let req: GenerateContentRequest = serde_json::from_value(json!({
                "contents": [],
                "generationConfig": {"thinkingConfig": {"thinkingBudget": budget}}
            }))
            .expect("signed thinking budget must parse");
            let ir = to_ir(req).expect("supported budget");
            let payload = ir
                .extensions
                .iter()
                .find(|ext| ext.kind == ExtKind::ThinkingBudget)
                .map(|ext| ext.payload.clone());
            assert_eq!(payload, expected, "budget={budget}");
        }

        let req: GenerateContentRequest = serde_json::from_value(json!({
            "contents": [],
            "generationConfig": {"thinkingConfig": {"thinkingBudget": -2}}
        }))
        .expect("signed thinking budget must parse");
        assert!(matches!(to_ir(req), Err(ConvError::Unsupported(_))));
    }

    /// 识图：图像 `inlineData` → IR 内联字节分片（曾因「需对象存储卸载」直接 400）。
    #[test]
    fn inline_image_data_lowers_to_inline_bytes() {
        let req: GenerateContentRequest = serde_json::from_value(json!({
            "contents": [{"role": "user", "parts": [
                {"inlineData": {"mimeType": "image/png", "data": "AAAA"}}
            ]}]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("内联图像应可归一化");
        let IrInputItem::Message { content, .. } = &ir.input[0] else {
            panic!("首项应是消息");
        };
        assert_eq!(
            content[0],
            IrContentPart::ImageBase64 {
                mime: "image/png".into(),
                data: "AAAA".into(),
                detail: None,
            }
        );
    }

    /// MIME type 大小写不敏感（RFC 2045 §5.1）：`Image/PNG` 是一张合法 PNG，不得被当成非图像拒收。
    #[test]
    fn inline_image_mime_is_case_insensitive() {
        let req: GenerateContentRequest = serde_json::from_value(json!({
            "contents": [{"role": "user", "parts": [
                {"inlineData": {"mimeType": "Image/PNG", "data": "AAAA"}}
            ]}]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("大写 MIME 的图像同样应可归一化");
        let IrInputItem::Message { content, .. } = &ir.input[0] else {
            panic!("首项应是消息");
        };
        assert!(
            matches!(content[0], IrContentPart::ImageBase64 { .. }),
            "Image/PNG 应识别为图像: {:?}",
            content[0]
        );
    }

    #[test]
    fn non_ascii_inline_mime_is_rejected_without_panicking() {
        let req: GenerateContentRequest = serde_json::from_value(json!({
            "contents": [{"role": "user", "parts": [
                {"inlineData": {"mimeType": "image图", "data": "AAAA"}}
            ]}]
        }))
        .expect("parse");
        assert!(matches!(to_ir(req), Err(ConvError::Unsupported(_))));
    }

    /// 非图像内联字节（音频等）仍依赖对象存储卸载（P1.6 未实装）：显式报错、不静默丢（§2.1）。
    #[test]
    fn inline_non_image_data_is_unsupported_not_silent() {
        let req: GenerateContentRequest = serde_json::from_value(json!({
            "contents": [{"role": "user", "parts": [
                {"inlineData": {"mimeType": "audio/mpeg", "data": "AAAA"}}
            ]}]
        }))
        .expect("parse");
        assert!(matches!(to_ir(req), Err(ConvError::Unsupported(_))));
    }

    #[test]
    fn response_synthesis_to_gemini() {
        let ir = IrResponse {
            id: "x".into(),
            served_by: None,
            served_model: None,
            output: vec![
                IrOutputItem::Reasoning(IrReasoningNode {
                    text: Some("thinking".into()),
                    encrypted: None,
                    signature: None,
                    origin_provider: ProviderId("google".into()),
                    redacted: false,
                }),
                IrOutputItem::Message {
                    role: Role::Assistant,
                    content: vec![IrContentPart::Text { text: "hi".into() }],
                },
                IrOutputItem::ToolCall {
                    id: "f".into(),
                    name: "f".into(),
                    arguments: json!({"a": 1}),
                },
            ],
            usage: IrUsage {
                input_tokens: 10,
                output_tokens: 5,
                reasoning_tokens: 3,
                cached_tokens: 0,
                cache_write_tokens: 0,
            },
            finish_reason: FinishReason::Stop,
        };
        let resp = from_ir_response(ir);
        let cand = &resp.candidates[0];
        assert_eq!(cand.content.role.as_deref(), Some("model"));
        assert_eq!(cand.finish_reason.as_deref(), Some("STOP"));
        assert_eq!(cand.content.parts.len(), 3, "thought + text + functionCall");
        assert!(matches!(
            &cand.content.parts[0],
            Part::Text { thought: true, .. }
        ));
        assert!(matches!(
            &cand.content.parts[1],
            Part::Text { thought: false, .. }
        ));
        assert!(matches!(&cand.content.parts[2], Part::FunctionCall { .. }));
        let um = resp.usage_metadata.unwrap();
        assert_eq!(um.prompt_token_count, 10);
        assert_eq!(
            um.thoughts_token_count,
            Some(3),
            "thoughtsTokenCount ← reasoning_tokens"
        );
    }

    #[test]
    fn response_synthesis_can_omit_thoughts() {
        let resp = from_ir_response_with_options(
            IrResponse {
                id: "x".into(),
                served_by: None,
                served_model: None,
                output: vec![IrOutputItem::Reasoning(IrReasoningNode {
                    text: Some("thinking".into()),
                    encrypted: None,
                    signature: None,
                    origin_provider: ProviderId("google".into()),
                    redacted: false,
                })],
                usage: IrUsage::default(),
                finish_reason: FinishReason::Stop,
            },
            false,
        );
        assert!(resp.candidates[0].content.parts.is_empty());
    }

    #[test]
    fn stream_synth_maps_parts_and_finish() {
        let mut synth = GeminiStreamSynth::new();
        let chunk = IrStreamChunk {
            id: "r1".into(),
            delta: vec![
                IrDelta::Reasoning {
                    text: "think".into(),
                },
                IrDelta::Text { text: "hi".into() },
            ],
            finish_reason: Some(FinishReason::Stop),
            usage: None,
        };
        let w = synth.next(&chunk).expect("有 parts/finish → 出帧");
        let cand = &w.candidates[0];
        assert_eq!(cand.content.role.as_deref(), Some("model"));
        assert_eq!(
            cand.finish_reason.as_deref(),
            Some("STOP"),
            "Gemini 大写收尾"
        );
        assert_eq!(cand.content.parts.len(), 2);
        assert!(matches!(
            &cand.content.parts[0],
            Part::Text { thought: true, .. }
        ));
        assert!(matches!(
            &cand.content.parts[1],
            Part::Text { thought: false, .. }
        ));
    }

    #[test]
    fn stream_synth_can_omit_thoughts() {
        let mut synth = GeminiStreamSynth::new_with_options(false);
        let out = synth.next(&IrStreamChunk {
            id: "r1".into(),
            delta: vec![IrDelta::Reasoning {
                text: "think".into(),
            }],
            finish_reason: Some(FinishReason::Stop),
            usage: None,
        });
        assert!(
            out.expect("finish emits a frame").candidates[0]
                .content
                .parts
                .is_empty()
        );
    }

    #[test]
    fn stream_synth_accumulates_tool_call_into_function_call() {
        // Gemini functionCall 要整对象：工具调用增量跨块累积，末块一次性解析落成 functionCall part。
        let mut synth = GeminiStreamSynth::new();
        // 首片：name + 起始 args 片段，无 finish → 纯累积，不出帧。
        let first = IrStreamChunk {
            id: "r".into(),
            delta: vec![IrDelta::ToolCall {
                index: 0,
                id: "f".into(),
                name: Some("get_weather".into()),
                arguments: "{\"city\":".into(),
            }],
            finish_reason: None,
            usage: None,
        };
        assert!(synth.next(&first).is_none(), "纯工具累积片不出帧");
        // 后续片：仅追加 args 片段，无 finish → 仍不出帧。
        let cont = IrStreamChunk {
            id: "r".into(),
            delta: vec![IrDelta::ToolCall {
                index: 0,
                id: "f".into(),
                name: None,
                arguments: "\"SF\"}".into(),
            }],
            finish_reason: None,
            usage: None,
        };
        assert!(synth.next(&cont).is_none(), "后续累积片仍不出帧");
        // 末块：累积的工具调用落成完整 functionCall（args 拼接后解析为对象）。
        let tail = IrStreamChunk {
            id: "r".into(),
            delta: vec![],
            finish_reason: Some(FinishReason::Stop),
            usage: None,
        };
        let resp = synth.next(&tail).expect("末块出帧");
        let parts = &resp.candidates[0].content.parts;
        assert_eq!(parts.len(), 1, "末块出 1 个 functionCall part");
        match &parts[0] {
            Part::FunctionCall { function_call } => {
                assert_eq!(function_call.name, "get_weather");
                assert_eq!(
                    function_call.args,
                    json!({"city": "SF"}),
                    "args 片段累积并解析为对象"
                );
            }
            other => panic!("期望 FunctionCall，得到 {other:?}"),
        }
        assert_eq!(resp.candidates[0].finish_reason.as_deref(), Some("STOP"));
    }

    // ───────── F19：未知 Gemini part 兜底（不再整请求 422）─────────

    #[test]
    fn unknown_gemini_part_degraded_not_422() {
        // 改前：未建模的 Gemini part（如 `executableCode`）不匹配任何 untagged 变体 → 整请求 422。
        // 改后：落 Unknown 兜底 → 无文本可取则跳过 + 挂 lossy(dropped)，已知 text part 正常保留。
        let req: GenerateContentRequest = serde_json::from_value(json!({
            "contents": [{
                "role": "user",
                "parts": [
                    {"text": "run this"},
                    {"executableCode": {"language": "PYTHON", "code": "print(1)"}}
                ]
            }]
        }))
        .expect("含未知 part 的请求仍应解析成功（不再 422）");
        let (ir, lossy) = to_ir_with_lossy(req).expect("to_ir");
        match &ir.input[0] {
            IrInputItem::Message { content, .. } => {
                assert_eq!(
                    content.len(),
                    1,
                    "仅保留 text part，未知 executableCode 被丢"
                );
                assert!(matches!(&content[0], IrContentPart::Text { text } if text == "run this"));
            }
            other => panic!("期望 Message，得到 {other:?}"),
        }
        assert_eq!(lossy.len(), 1);
        assert_eq!(lossy[0].kind, IngressLossyKind::UnknownBlock);
        assert_eq!(lossy[0].reason, LossyReason::Dropped);
    }
}
