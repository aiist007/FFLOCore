//! `anthropic` —— Anthropic Messages API（`/v1/messages`）⇄ IR 归一化（system-design §2.5）。
//!
//! TZ 入口仅 OpenAI 兼容、无 `/v1/messages`——这是最大缺口之一，全自建（architecture §3.2）。本期（P1.2d）
//! 覆盖**入口归一化 `to_ir`**（Anthropic 请求 → IR）与**出口合成 `from_ir_response`**（IR 响应 → Anthropic 响应）。
//!
//! §2.5 映射要点：
//! - 顶层 `system`（string / text blocks）→ IR `instructions`；
//! - `messages[].content` blocks（text / image / tool_use / tool_result / thinking）→ IR 各 typed 项：
//!   text/image 聚合成 `Message`，tool_use→`ToolCall`、tool_result→`ToolResult`（内层图像**原样保留**为
//!   图像分片，IR 无损；TZ 装不下的降级在出栈收口做，见 `kernel::downgrade`）、thinking→`Reasoning`（带 signature）；
//! - `tools` / `tool_choice`（auto/any/tool/none）→ IR；`max_tokens`（Anthropic 必填）→ `sampling.max_tokens`；
//! - `thinking`（`{type:enabled|adaptive|disabled,budget_tokens?}`）→ IR 扩展节点 `ThinkingBudget`。
//!
//! 边界：thinking block 带 `signature`，跨轮回传走 §2.4 `KeepWithSignature`（P1.4 已实装，按目标模型判）。
//! 内联 base64 图像（`source.type=base64`）→ IR `ImageBase64` 一等分片；URL 图像 → `ImageUrl`。
//! `cache_control` 等 provider 私有扩展（§2.5 / ProviderExt）留 P4，本期 wire 不建模（serde 忽略未知字段）。
//!
//! clean-room：wire 结构按 Anthropic **公开 API 规范**手写，绝不取自 new-api（AGPL）。

use fflocore_types::ProviderId;

use crate::convert::ConvError;
use serde_json::{Map, Value, json};

use crate::convert::SseFrame;
use crate::ir::{
    ExtKind, FinishReason, IngressLossyKind, IngressLossyMark, IrContentPart, IrDelta, IrExtNode,
    IrInputItem, IrOutputItem, IrReasoningNode, IrRequest, IrResponse, IrStreamChunk, IrTool,
    IrUsage, LossyReason, Role, SamplingParams, ToolChoice,
};
use crate::protocol::{ProtocolRequest, ProtocolResponse, StreamSynth};

pub use wire::{MessagesRequest, MessagesResponse};

// ───────────────────────── wire 结构（Anthropic 公开规范）─────────────────────────

/// Anthropic Messages 线协议结构（按公开 API 手写，仅取本期映射所需字段）。
pub mod wire {
    use serde::{Deserialize, Serialize};
    use serde_json::{Map, Value};

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct MessagesRequest {
        pub model: String,
        #[serde(default)]
        pub messages: Vec<AnthropicMessage>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub system: Option<SystemPrompt>,
        /// Anthropic **必填**。
        pub max_tokens: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub temperature: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub top_p: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub stop_sequences: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tools: Option<Vec<AnthropicTool>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tool_choice: Option<AnthropicToolChoice>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub stream: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub thinking: Option<ThinkingConfig>,
        /// 透传 IR 未建模的顶层字段（P2.0f extra-body）。serde `flatten` 捕获剩余键，出栈作 TZ `extra_body`
        /// 注入上游（与 `thinking` 等已建模字段不冲突——已建模字段不落 `extra`）。空 = 无（零行为变更）。
        #[serde(flatten)]
        pub extra: Map<String, Value>,
    }

    /// 顶层 system：字符串 或 text block 数组。
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(untagged)]
    pub enum SystemPrompt {
        Text(String),
        Blocks(Vec<SystemBlock>),
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct SystemBlock {
        #[serde(rename = "type")]
        pub kind: String,
        pub text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub cache_control: Option<Value>,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct AnthropicMessage {
        pub role: String,
        pub content: MessageContent,
    }

    /// content：字符串 或 block 数组。
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(untagged)]
    pub enum MessageContent {
        Text(String),
        Blocks(Vec<ContentBlock>),
    }

    /// content block（内部标签 `type`）。
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum ContentBlock {
        Text {
            text: String,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            cache_control: Option<Value>,
        },
        Image {
            source: ImageSource,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            cache_control: Option<Value>,
        },
        ToolUse {
            id: String,
            name: String,
            /// Anthropic 的 `input` 是 JSON **对象**（非 OpenAI 的字符串）。
            input: Value,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            cache_control: Option<Value>,
        },
        ToolResult {
            tool_use_id: String,
            #[serde(default)]
            content: ToolResultContent,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            cache_control: Option<Value>,
        },
        Thinking {
            thinking: String,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            signature: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            cache_control: Option<Value>,
        },
        RedactedThinking {
            data: String,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            cache_control: Option<Value>,
        },
        /// 官方 ToolReferenceBlockParam（CC ToolSearch 延迟加载工具）：出现在 tool_result 内层，
        /// 标记「该工具现已可用」。仅入站建模；出栈降级为文本标记（非 Anthropic 上游不识此块）。
        ToolReference {
            tool_name: String,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            cache_control: Option<Value>,
        },
        /// 兜底：官方 schema 演进中的未知 `type` 块（`server_tool_use` / `mid_conv_system` /
        /// `search_result` …）宽容捕获 → 转换层降级（取文本或跳过）并 warn，绝不 422（缺口②根因）。
        /// 注意：untagged 兜底也会吞掉「已知 type 但字段残缺」的畸形块（serde tag 命中后 payload
        /// 失败仍回落兜底，实证见 `malformed_known_type_block_rejected_not_swallowed`）——这类块在
        /// 转换层由 `reject_malformed_known_block` 甄别为显式 400，宽容只给真正未知的 type。
        #[serde(untagged)]
        Unknown(Value),
    }

    /// 图像源：base64 内联 或 URL。
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum ImageSource {
        Base64 { media_type: String, data: String },
        Url { url: String },
    }

    /// tool_result content：字符串 或 block 数组（本期取文本）。
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(untagged)]
    pub enum ToolResultContent {
        Text(String),
        Blocks(Vec<ContentBlock>),
    }

    impl Default for ToolResultContent {
        fn default() -> Self {
            Self::Text(String::new())
        }
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct AnthropicTool {
        pub name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub description: Option<String>,
        /// Anthropic 用 `input_schema`（JSON Schema）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub input_schema: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub cache_control: Option<Value>,
        /// 工具类型：缺省/`custom`=自定义工具；带版本后缀（`web_search_20250305` 等）=Anthropic
        /// 服务端工具——定义里本就没有 input_schema，且只能由 Anthropic 基础设施执行（缺口④：
        /// 此前该字段未建模被静默忽略 → 服务端工具变成 schema=null 的 custom 工具下发上游）。
        #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
        pub tool_type: Option<String>,
        /// 官方 opt-in 严格校验标记（缺省=宽容，P1.3）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub strict: Option<bool>,
    }

    /// tool_choice：`{type:auto|any|tool|none, name?}`（any=必须用工具、tool=具名）。
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum AnthropicToolChoice {
        Auto,
        Any,
        Tool { name: String },
        None,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ThinkingConfig {
        #[serde(rename = "type")]
        pub kind: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub budget_tokens: Option<u32>,
    }

    // ── 响应侧 ──

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct MessagesResponse {
        pub id: String,
        #[serde(rename = "type", default = "message_type")]
        pub kind: String,
        pub role: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub model: Option<String>,
        pub content: Vec<ContentBlock>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub stop_reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub stop_sequence: Option<String>,
        pub usage: AnthropicUsage,
    }

    fn message_type() -> String {
        "message".to_string()
    }

    #[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
    pub struct AnthropicUsage {
        pub input_tokens: u64,
        pub output_tokens: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub cache_read_input_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub cache_creation_input_tokens: Option<u64>,
    }
}

use wire::{
    AnthropicToolChoice, AnthropicUsage, ContentBlock, ImageSource, MessageContent, SystemPrompt,
    ThinkingConfig, ToolResultContent,
};

// ───────────────────────── 入口：Anthropic 请求 → IR ─────────────────────────
// ── 自由函数（P2 收尾：**降级为 crate 内部实现**）────────────────────────────────
// 它们现在是 `protocol::ProtocolRequest` / `ProtocolResponse` 各 impl 的实现体，也是
// `convert::protocol_trait_equivalence` 里「两份实现必须逐字段一致」的参照物。
// **公开入口只有 trait**；本模块的 `#[cfg(test)]` 单测与本 crate 内调用可用这些函数。

/// Anthropic Messages 请求 → 中立 IR（入口归一化，§2.5），入栈 lossy 标记**丢弃**。
///
/// 注：不计量的内省路径（`count_tokens` preflight）过去直调本函数，P2 收尾后改走 trait 的
/// `ProtocolRequest::to_ir`（语义同款：都归到 `to_ir_with_lossy`），本函数现只服务测试。
#[cfg(test)] // 仅测试使用：生产入口是 `protocol::ProtocolRequest`
pub(crate) fn to_ir(req: MessagesRequest) -> Result<IrRequest, ConvError> {
    to_ir_with_lossy(req).map(|(ir, _)| ir)
}

/// 同 [`to_ir`]，但额外返回入栈协议归一化的有损标记（P2.1）：入口适配（anthropic → IR）降级/丢弃
/// 未知或不可表达内容时挂标，由网关在入口处发 `fflocore_ingress_lossy_total`（与出栈 lossy 镜像，
/// 绝不静默丢）。逐站点详情仍由本层 `tracing::warn!` 就地记录；此处纯收集有界 `(kind,reason)` 供计数。
pub(crate) fn to_ir_with_lossy(
    req: MessagesRequest,
) -> Result<(IrRequest, Vec<IngressLossyMark>), ConvError> {
    let mut lossy: Vec<IngressLossyMark> = Vec::new();
    validate_thinking_config(req.thinking.as_ref(), req.max_tokens)?;
    let cache_markers = cache_control_markers(&req);
    // P2.3：cache_control 位置化捕获（IR 序坐标）。顶层 system 出栈折叠为单块，任一 system block
    // 带标记 ⇒ 断点语义=「整段 system 末尾」，取最后一个标记的值（确定性变换，跨轮缓存仍命中）。
    let mut cache = CacheCapture::default();
    if let Some(SystemPrompt::Blocks(bs)) = &req.system {
        let covers = bs.iter().filter(|b| b.cache_control.is_some()).count();
        if let Some(v) = bs.iter().rev().find_map(|b| b.cache_control.clone()) {
            cache.system = Some((v, covers));
        }
    }
    let mut instructions = req.system.map(flatten_system);
    let mut input: Vec<IrInputItem> = Vec::new();
    for msg in req.messages {
        // 官方 mid-conversation system messages（CC beta 对未知模型名默认开）：原位折叠为
        // user+`<system-reminder>`，与 CC 自家被拒后的降级行为一致；绝不提权进顶层 instructions
        // ——那是注入面（修复报告 P1.1 + grok 审核拍板）。其上的 cache_control 不捕获
        //（折叠本就 lossy；计入 markers 总数，差额由内核记 lossy）。
        if msg.role == "system" {
            fold_system_message(msg.content, &mut input, &mut lossy)?;
            continue;
        }
        let role = role_from_wire(&msg.role)?;
        lower_message(role, msg.content, &mut input, &mut cache, &mut lossy)?;
    }

    // 工具定义：剥离 Anthropic 服务端工具（缺口④——只能由 Anthropic 基础设施执行，转发给
    // 非 Anthropic 上游必是 schema=null 的死工具）；其余映射 IrTool（strict 官方 opt-in 透传）。
    // cache_control 按**剥离后**下标捕获（出栈 tools 序列与 IrTool 一一对应）。
    let mut stripped_server_tools: Vec<String> = Vec::new();
    let mut tools: Vec<IrTool> = Vec::new();
    for t in req.tools.unwrap_or_default() {
        if is_server_tool(t.tool_type.as_deref()) {
            tracing::warn!(
                tool = %t.name,
                tool_type = t.tool_type.as_deref().unwrap_or(""),
                "Anthropic 服务端工具入站：非 Anthropic 上游无法执行，剥离不转发（lossy=dropped，缺口④）"
            );
            lossy.push(IngressLossyMark {
                kind: IngressLossyKind::ServerTool,
                reason: LossyReason::Dropped,
            });
            stripped_server_tools.push(t.name);
            continue;
        }
        if let Some(cc) = &t.cache_control {
            cache.tools.push((tools.len(), cc.clone()));
        }
        tools.push(IrTool {
            name: t.name,
            description: t.description,
            parameters: t.input_schema.unwrap_or_else(|| serde_json::json!({})),
            strict: t.strict.unwrap_or(false),
        });
    }
    let mut tool_choice = map_tool_choice(req.tool_choice);
    if !stripped_server_tools.is_empty() {
        // 缺口④后半程：**剥离必须是传递闭包**——删掉工具定义，就要同时清掉所有指向它的引用面，
        // 否则内核校验报 `Tool not found: <name>` 整请求 400 → 网关转 502（2026-08-03 实测：
        // 声明了 web_search_20250305 的会话每轮必挂，那一小时 502 与 ToolNotFound 一一对应）。
        //
        // ① tool_choice 悬空 → 退回 auto。剥离后有两种悬空形态：
        //   a) 指名了被剥离的服务端工具 —— **止血的是这条**：钉住的 TZ rev 里 `ToolNotFound` 全仓
        //      仅两个抛出点，都在 `ToolCallConfig::new`，其一是显式 allowed_tools（本网关从不设），
        //      故只剩「ToolChoice::Specific 不在可用工具内」这一条路。
        //   b) required/any 但剥离后一把工具都不剩 —— 从空集合里强制挑一个无意义；内核见无工具本就
        //      整组不下发 tool 配置，留着 `Required` 只会让下游误判「本请求真的强制了工具」（codex
        //      复核 P2②：kernel 的 thinking 不变式就会据此白白关掉 thinking）。同属「定义没了、
        //      引用还在」，一并退回 auto。
        let dangling_choice = match &tool_choice {
            ToolChoice::Named(n) => stripped_server_tools.contains(n),
            ToolChoice::Required => tools.is_empty(),
            _ => false,
        };
        if dangling_choice {
            tracing::warn!(
                "tool_choice 悬空（指名被剥工具 / 剥后无工具可强制）：退回 auto（lossy=downgraded，缺口④）"
            );
            tool_choice = ToolChoice::Auto;
            lossy.push(IngressLossyMark {
                kind: IngressLossyKind::ServerTool,
                reason: LossyReason::Downgraded,
            });
        }
        // ② 历史里的 tool_use / 配对 tool_result —— 内核当前**不**校验历史工具名，故非本次 502 的
        // 抛出点；但它同样是指向已删定义的悬空引用（换个上游/换个校验就会咬人），一并闭合。
        downgrade_stripped_tool_refs(&mut input, &stripped_server_tools, &mut lossy);
        // 模型可见说明（P0.2 grok 修订 C1）：让模型知情并可告知用户，避免「突然不会搜索」的静默困惑；
        // lossy warn 只作内部可观测，客户端可见语义靠这行注入。
        let note = format!(
            "(Note: server-side tools [{}] are executed by Anthropic infrastructure and are not available on this backend; they were removed from the tool list.)",
            stripped_server_tools.join(", ")
        );
        instructions = Some(match instructions {
            Some(s) => format!("{s}\n{note}"),
            None => note,
        });
    }

    let mut extensions: Vec<IrExtNode> = Vec::new();
    // cache_control（system/message/tool 三处）：位置化捕获（P2.3）——payload 携带 IR 序坐标 + 原值，
    // 内核降级映射为上游线位置注入（anthropic 协议路由）；无法注入的路由仍标 lossy 可观测地丢。
    if cache_markers > 0 {
        extensions.push(IrExtNode {
            kind: ExtKind::CacheControl,
            payload: cache.into_payload(cache_markers),
        });
    }
    // thinking 配置 → IR 扩展节点（§2.5 ThinkingBudget），完整保留 type 供内核分流。
    if let Some(ThinkingConfig {
        kind,
        budget_tokens,
    }) = req.thinking
    {
        extensions.push(IrExtNode {
            kind: ExtKind::ThinkingBudget,
            payload: serde_json::json!({ "type": kind, "budget_tokens": budget_tokens }),
        });
    }
    // P2.0f：未建模顶层字段 → Raw 扩展节点（与上并存），出栈透传上游 extra_body。
    extensions.extend(crate::convert::raw_extra_extensions(req.extra));

    Ok((
        IrRequest {
            model_hint: Some(req.model),
            instructions,
            input,
            tools,
            tool_choice,
            response_format: Default::default(),
            sampling: SamplingParams {
                temperature: req.temperature,
                top_p: req.top_p,
                // Anthropic 必填 max_tokens → IR max_tokens。
                max_tokens: Some(req.max_tokens),
                stop: req.stop_sequences.unwrap_or_default(),
            },
            stream: req.stream.unwrap_or(false),
            previous_response_id: None,
            extensions,
        },
        lossy,
    ))
}

/// Validate the Anthropic top-level thinking configuration before it enters the neutral IR.
fn validate_thinking_config(
    thinking: Option<&ThinkingConfig>,
    max_tokens: u32,
) -> Result<(), ConvError> {
    let Some(ThinkingConfig {
        kind,
        budget_tokens,
    }) = thinking
    else {
        return Ok(());
    };

    match kind.as_str() {
        "disabled" | "adaptive" => {
            if budget_tokens.is_some() {
                return Err(ConvError::Unsupported(format!(
                    "thinking type `{kind}` does not accept budget_tokens"
                )));
            }
        }
        "enabled" => {
            let Some(budget) = budget_tokens else {
                return Err(ConvError::Unsupported(
                    "thinking type `enabled` requires budget_tokens".to_string(),
                ));
            };
            if *budget < 1024 || *budget >= max_tokens {
                return Err(ConvError::Unsupported(format!(
                    "thinking enabled budget_tokens must be at least 1024 and less than max_tokens ({max_tokens})"
                )));
            }
        }
        other => {
            return Err(ConvError::Unsupported(format!(
                "unsupported thinking type `{other}`"
            )));
        }
    }
    Ok(())
}

/// 单条 Anthropic 消息 → IR 项：text/image 聚合为 `Message`，tool_use/tool_result/thinking 拆为独立项。
/// cache_control 标记随转换捕获 IR 序坐标（P2.3）：缓冲分片记 `(item, part)`、整项块记 `(item, ∅)`；
/// thinking 上的标记不捕获（Anthropic 本就不允许，差额由内核记 lossy）。
fn lower_message(
    role: Role,
    content: MessageContent,
    input: &mut Vec<IrInputItem>,
    cache: &mut CacheCapture,
    lossy: &mut Vec<IngressLossyMark>,
) -> Result<(), ConvError> {
    let blocks = match content {
        MessageContent::Text(s) => {
            input.push(IrInputItem::Message {
                role,
                content: vec![IrContentPart::Text { text: s }],
            });
            return Ok(());
        }
        MessageContent::Blocks(b) => b,
    };

    let mut buf: Vec<IrContentPart> = Vec::new();
    // 缓冲分片上的标记：flush 时才知道落进哪个 Message 项，先记 (buf 内 part 下标, 值)。
    let mut pending: Vec<(usize, Value)> = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text {
                text,
                cache_control,
            } => {
                if let Some(cc) = cache_control {
                    pending.push((buf.len(), cc));
                }
                buf.push(IrContentPart::Text { text });
            }
            ContentBlock::Image {
                source,
                cache_control,
            } => {
                if let Some(cc) = cache_control {
                    pending.push((buf.len(), cc));
                }
                buf.push(lower_image(source)?);
            }
            ContentBlock::ToolUse {
                id,
                name,
                input: args,
                cache_control,
            } => {
                flush_buf(&mut buf, role, input, &mut pending, cache);
                input.push(IrInputItem::ToolCall {
                    id,
                    name,
                    arguments: args,
                });
                if let Some(cc) = cache_control {
                    cache.items.push(ItemMarker {
                        item: input.len() - 1,
                        part: None,
                        value: cc,
                        covers: 1,
                    });
                }
            }
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                cache_control,
            } => {
                flush_buf(&mut buf, role, input, &mut pending, cache);
                // 内层块标记（block-form content 复用 ContentBlock，止于一层）：tool_result 出栈
                // 折叠为单块 ⇒ 内外层标记合并为本项一个断点；外层值优先，否则取最后一个内层值。
                let inner: Vec<Value> = tool_result_inner_cache_values(&content);
                let covers = usize::from(cache_control.is_some()) + inner.len();
                let value = cache_control.or_else(|| inner.last().cloned());
                input.push(IrInputItem::ToolResult {
                    call_id: tool_use_id,
                    content: flatten_tool_result(content, lossy)?,
                });
                if let Some(v) = value {
                    cache.items.push(ItemMarker {
                        item: input.len() - 1,
                        part: None,
                        value: v,
                        covers,
                    });
                }
            }
            ContentBlock::Thinking {
                thinking,
                signature,
                ..
            } => {
                flush_buf(&mut buf, role, input, &mut pending, cache);
                input.push(IrInputItem::Reasoning(IrReasoningNode {
                    text: Some(thinking),
                    encrypted: None,
                    signature,
                    origin_provider: ProviderId("anthropic".to_string()),
                    redacted: false,
                }));
            }
            ContentBlock::RedactedThinking { data, .. } => {
                flush_buf(&mut buf, role, input, &mut pending, cache);
                input.push(IrInputItem::Reasoning(IrReasoningNode {
                    text: None,
                    encrypted: Some(data),
                    signature: None,
                    origin_provider: ProviderId("anthropic".to_string()),
                    redacted: false,
                }));
            }
            ContentBlock::ToolReference {
                tool_name,
                cache_control,
            } => {
                // 延迟加载工具标记：上游不识 → 文本降级保语义（模型可见），warn 可观测（P1.2）。
                tracing::warn!(tool = %tool_name, "tool_reference 块（消息层）：降级为文本标记（lossy=downgraded）");
                lossy.push(IngressLossyMark {
                    kind: IngressLossyKind::ToolReference,
                    reason: LossyReason::Downgraded,
                });
                if let Some(cc) = cache_control {
                    pending.push((buf.len(), cc));
                }
                buf.push(IrContentPart::Text {
                    text: format!("[tool_reference] {tool_name}"),
                });
            }
            ContentBlock::Unknown(v) => {
                reject_malformed_known_block(&v, "messages[].content")?;
                // 未知块上的 cache_control（codex P2 前向兼容）：降出 text 部件则随之捕获位置；
                // 无文本被跳过则不捕获——markers 已计数，差额由内核记 lossy（不静默）。
                let cc = v.get("cache_control").cloned();
                let before = buf.len();
                lower_unknown_block(v, &mut buf, "messages[].content", lossy);
                if buf.len() > before
                    && let Some(cc) = cc
                {
                    pending.push((before, cc));
                }
            }
        }
    }
    flush_buf(&mut buf, role, input, &mut pending, cache);
    Ok(())
}

/// mid-conversation `role:"system"` 消息 → 原位 user+`<system-reminder>`（P1.1）。
/// 包裹格式与 Claude Code 自家「被拒后降级」的形态一致；非文本块 warn 丢（lossy shim 既定语义），
/// 但已知 type 畸形块与主路径同规则显式拒收（甄别闸三处全覆盖：消息层/tool_result 内层/system 折叠）。
fn fold_system_message(
    content: MessageContent,
    input: &mut Vec<IrInputItem>,
    lossy: &mut Vec<IngressLossyMark>,
) -> Result<(), ConvError> {
    let text = match content {
        MessageContent::Text(s) => s,
        MessageContent::Blocks(bs) => {
            let mut parts: Vec<String> = Vec::new();
            for b in bs {
                match b {
                    ContentBlock::Text { text, .. } => parts.push(text),
                    // 甄别闸与主路径同规则（review 回应）：已知 type 畸形 → 400，不静默丢进 reminder。
                    ContentBlock::Unknown(v) => {
                        reject_malformed_known_block(&v, "messages[](role=system).content")?;
                        tracing::warn!(
                            block_type = v
                                .get("type")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("<untyped>"),
                            "role:system 消息内真未知块：折叠时跳过（lossy=dropped）"
                        );
                        lossy.push(IngressLossyMark {
                            kind: IngressLossyKind::UnknownBlock,
                            reason: LossyReason::Dropped,
                        });
                    }
                    other => {
                        tracing::warn!(
                            block_type = block_kind(&other),
                            "role:system 消息内非文本块：折叠时跳过（lossy=dropped）"
                        );
                        lossy.push(IngressLossyMark {
                            kind: IngressLossyKind::NonTextBlock,
                            reason: LossyReason::Dropped,
                        });
                    }
                }
            }
            parts.join("\n")
        }
    };
    tracing::warn!(
        "mid-conversation role:system 入站：原位折叠为 user+<system-reminder>（lossy=downgraded，P1.1）"
    );
    lossy.push(IngressLossyMark {
        kind: IngressLossyKind::SystemMessage,
        reason: LossyReason::Downgraded,
    });
    input.push(IrInputItem::Message {
        role: Role::User,
        content: vec![IrContentPart::Text {
            text: format!("<system-reminder>\n{text}\n</system-reminder>"),
        }],
    });
    Ok(())
}

/// wire `ContentBlock` 已建模的 `type` 全集（与 tagged 变体一一对应；**新增变体须同步**）。
/// untagged `Unknown` 捕到这些 type = 已知块 payload 解析失败（必填字段残缺/类型错）。
const KNOWN_BLOCK_TYPES: &[&str] = &[
    "text",
    "image",
    "tool_use",
    "tool_result",
    "thinking",
    "redacted_thinking",
    "tool_reference",
];

/// `Unknown` 兜底甄别（PR#113 复核 #3）：已知 type 落进兜底说明块本身畸形——显式拒收（入口 400），
/// 决不宽容降级（畸形 `tool_use` 被降级会静默断工具链，比拒收更隐蔽）；宽容只给真正未知的 type。
fn reject_malformed_known_block(v: &serde_json::Value, site: &str) -> Result<(), ConvError> {
    let known = v
        .get("type")
        .and_then(serde_json::Value::as_str)
        .filter(|kind| KNOWN_BLOCK_TYPES.contains(kind));
    if let Some(kind) = known {
        tracing::warn!(block_type = %kind, site, "已知 type 块必填字段残缺/类型错：显式拒收 400（不降级）");
        return Err(ConvError::MalformedBlock(kind.to_string()));
    }
    Ok(())
}

/// 未知 `type` 块宽容降级：有顶层 `text` 字段取文本，否则跳过；两路都 warn——绝不静默丢（P1.2/P1.4）。
fn lower_unknown_block(
    v: serde_json::Value,
    buf: &mut Vec<IrContentPart>,
    site: &str,
    lossy: &mut Vec<IngressLossyMark>,
) {
    let kind = v
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("<untyped>")
        .to_string();
    match v.get("text").and_then(serde_json::Value::as_str) {
        Some(t) => {
            tracing::warn!(block_type = %kind, site, "未知内容块：按 text 字段降级为文本（lossy=downgraded）");
            buf.push(IrContentPart::Text {
                text: t.to_string(),
            });
            lossy.push(IngressLossyMark {
                kind: IngressLossyKind::UnknownBlock,
                reason: LossyReason::Downgraded,
            });
        }
        None => {
            tracing::warn!(block_type = %kind, site, "未知内容块：无文本可取，跳过（lossy=dropped）");
            lossy.push(IngressLossyMark {
                kind: IngressLossyKind::UnknownBlock,
                reason: LossyReason::Dropped,
            });
        }
    }
}

/// 块种类名（仅日志用）。
fn block_kind(b: &ContentBlock) -> &'static str {
    match b {
        ContentBlock::Text { .. } => "text",
        ContentBlock::Image { .. } => "image",
        ContentBlock::ToolUse { .. } => "tool_use",
        ContentBlock::ToolResult { .. } => "tool_result",
        ContentBlock::Thinking { .. } => "thinking",
        ContentBlock::RedactedThinking { .. } => "redacted_thinking",
        ContentBlock::ToolReference { .. } => "tool_reference",
        ContentBlock::Unknown(_) => "unknown",
    }
}

/// 服务端工具判定：`type` 存在且非 `custom` 即视为 Anthropic 服务端工具（web_search_* / bash_* /
/// computer_* 等带版本类型，含未来新增——按「剥离+说明注入」降级而非 422，前瞻官方演进）。
fn is_server_tool(tool_type: Option<&str>) -> bool {
    matches!(tool_type, Some(t) if t != "custom")
}

/// 缺口④后半程之二：把历史里对**已剥离服务端工具**的 `tool_use` / 配对 `tool_result` 降级为文本标记。
///
/// 内核当前不校验历史工具名（故非 2026-08-03 那次 502 的抛出点，止血在 `tool_choice` 那条），
/// 但「定义没了、调用记录还在」本身就是悬空引用：换上游、换校验口径就会咬人。剥离做成传递闭包，
/// 把两个引用面一起闭合。
///
/// **降级而非丢弃**：搜索结果对后续推理仍有价值，且剥离时注入的说明已告知模型该工具不可用；
/// 直接删会让模型看到自己「凭空知道」结果，比降级更怪。
///
/// **原位替换**（`input[i] = …`，绝不 remove）：`cache.items` 记的是 IR 序坐标，删项会整体错位、
/// 把 cache_control 断点挪到别的项上。替换后相邻同角色 `Message` 可能出现——与既有
/// mid-conversation system 折叠（P1.1）同款形态，出栈已能处理。
fn downgrade_stripped_tool_refs(
    input: &mut [IrInputItem],
    stripped: &[String],
    lossy: &mut Vec<IngressLossyMark>,
) {
    // tool_result 只带 call_id 不带工具名，须先扫一遍从 tool_use 反查出被剥工具的 id 集合。
    let dangling: Vec<String> = input
        .iter()
        .filter_map(|it| match it {
            IrInputItem::ToolCall { id, name, .. } if stripped.contains(name) => Some(id.clone()),
            _ => None,
        })
        .collect();
    if dangling.is_empty() {
        return;
    }
    // 先在只读借用里算出替换项、借用随 match 结束，再原位赋值——省去中途持有可变借用的冲突。
    for item in input.iter_mut() {
        let replacement = match &*item {
            IrInputItem::ToolCall {
                name, arguments, ..
            } if stripped.contains(name) => {
                tracing::warn!(
                    tool = %name,
                    "历史 tool_use 引用已剥离的服务端工具：降级为文本标记（lossy=downgraded，缺口④）"
                );
                Some(IrInputItem::Message {
                    role: Role::Assistant,
                    content: vec![IrContentPart::Text {
                        text: format!("[server_tool_use] {name} {arguments}"),
                    }],
                })
            }
            IrInputItem::ToolResult { call_id, content } if dangling.contains(call_id) => {
                tracing::warn!(
                    "历史 tool_result 配对已剥离的服务端工具：降级为文本标记（lossy=downgraded，缺口④）"
                );
                let mut content = content.clone();
                match content.first_mut() {
                    Some(IrContentPart::Text { text }) => {
                        *text = format!("[server_tool_result] {text}");
                    }
                    _ => content.insert(
                        0,
                        IrContentPart::Text {
                            text: "[server_tool_result]".to_string(),
                        },
                    ),
                }
                Some(IrInputItem::Message {
                    role: Role::User,
                    content,
                })
            }
            _ => None,
        };
        if let Some(r) = replacement {
            *item = r;
            lossy.push(IngressLossyMark {
                kind: IngressLossyKind::ServerTool,
                reason: LossyReason::Downgraded,
            });
        }
    }
}

/// 把缓冲的内容分片落成一条 `Message`（非空时），并把缓冲期记下的 cache_control 标记
/// 解析到该项坐标（P2.3：item = 本次落成项的下标，part = 缓冲内分片下标）。
fn flush_buf(
    buf: &mut Vec<IrContentPart>,
    role: Role,
    input: &mut Vec<IrInputItem>,
    pending: &mut Vec<(usize, Value)>,
    cache: &mut CacheCapture,
) {
    if buf.is_empty() {
        debug_assert!(pending.is_empty(), "无缓冲分片不应有待解析标记");
        return;
    }
    let item = input.len();
    input.push(IrInputItem::Message {
        role,
        content: std::mem::take(buf),
    });
    for (part, value) in pending.drain(..) {
        cache.items.push(ItemMarker {
            item,
            part: Some(part),
            value,
            covers: 1,
        });
    }
}

/// block-form `tool_result` 内层块上的 cache_control 值（止于一层，与 `block_cache_markers` 同口径）。
fn tool_result_inner_cache_values(content: &ToolResultContent) -> Vec<Value> {
    match content {
        ToolResultContent::Text(_) => Vec::new(),
        ToolResultContent::Blocks(bs) => bs
            .iter()
            .filter_map(|b| block_cache_control(b).cloned())
            .collect(),
    }
}

/// P2.3 入栈捕获：cache_control 标记的 IR 序坐标 + 原值（payload 内部约定，消费方=内核降级）。
#[derive(Default)]
struct CacheCapture {
    /// 顶层 system 任一 block 带标记 → (最后一个的值, 折叠的标记数)（出栈折叠单块，断点=整段 system 末尾）。
    system: Option<(Value, usize)>,
    /// （服务端工具剥离后的 IrTool 下标, 值）。
    tools: Vec<(usize, Value)>,
    /// 消息内标记（IR item 坐标）。
    items: Vec<ItemMarker>,
}

/// 单个消息内标记：`part=Some` 落在 `Message` 项第 part 个分片；`part=None` 即整项
/// （tool_use / tool_result，出栈各为单块）。`covers` = 本条折叠的原始标记数
/// （tool_result 外层+内层合并时 >1），供内核对账 `markers` 总数、差额记 lossy。
struct ItemMarker {
    item: usize,
    part: Option<usize>,
    value: Value,
    covers: usize,
}

impl CacheCapture {
    /// 序列化为 CacheControl 扩展节点 payload：`{markers, system?, tools?, items?}`；
    /// `covers==1` 省略（缺省 1）。
    fn into_payload(self, markers: usize) -> Value {
        let mut o = Map::new();
        o.insert("markers".into(), serde_json::json!(markers));
        if let Some((value, covers)) = self.system {
            let mut e = Map::new();
            e.insert("value".into(), value);
            if covers != 1 {
                e.insert("covers".into(), serde_json::json!(covers));
            }
            o.insert("system".into(), Value::Object(e));
        }
        if !self.tools.is_empty() {
            let tools: Vec<Value> = self
                .tools
                .into_iter()
                .map(|(index, value)| serde_json::json!({ "index": index, "value": value }))
                .collect();
            o.insert("tools".into(), Value::Array(tools));
        }
        if !self.items.is_empty() {
            let items: Vec<Value> = self
                .items
                .into_iter()
                .map(|m| {
                    let mut e = Map::new();
                    e.insert("item".into(), serde_json::json!(m.item));
                    if let Some(p) = m.part {
                        e.insert("part".into(), serde_json::json!(p));
                    }
                    e.insert("value".into(), m.value);
                    if m.covers != 1 {
                        e.insert("covers".into(), serde_json::json!(m.covers));
                    }
                    Value::Object(e)
                })
                .collect();
            o.insert("items".into(), Value::Array(items));
        }
        Value::Object(o)
    }
}

fn lower_image(source: ImageSource) -> Result<IrContentPart, ConvError> {
    match source {
        ImageSource::Url { url } => Ok(IrContentPart::ImageUrl { url, detail: None }),
        // 内联 base64 → IR 一等内联字节分片（出栈落 TZ `File::Base64`，不触网、不需对象存储）。
        ImageSource::Base64 { media_type, data } => Ok(IrContentPart::ImageBase64 {
            mime: media_type,
            data,
            detail: None,
        }),
    }
}

// ───────────────────────── 出口：IR 响应 → Anthropic 响应 ─────────────────────────

/// 中立 IR 响应 → Anthropic Messages 响应（出口合成，§2.5）。
pub(crate) fn from_ir_response(resp: IrResponse, model: Option<String>) -> MessagesResponse {
    let mut content: Vec<ContentBlock> = Vec::new();
    for item in resp.output {
        match item {
            IrOutputItem::Message { content: parts, .. } => {
                for part in parts {
                    if let IrContentPart::Text { text } = part {
                        content.push(ContentBlock::Text {
                            text,
                            cache_control: None,
                        });
                    }
                }
            }
            IrOutputItem::Reasoning(node) => {
                if let Some(text) = node.text {
                    content.push(ContentBlock::Thinking {
                        thinking: text,
                        signature: node.signature,
                        cache_control: None,
                    });
                } else if let Some(data) = node.encrypted {
                    content.push(ContentBlock::RedactedThinking {
                        data,
                        cache_control: None,
                    });
                }
            }
            IrOutputItem::ToolCall {
                id,
                name,
                arguments,
            } => {
                content.push(ContentBlock::ToolUse {
                    id,
                    name,
                    input: arguments,
                    cache_control: None,
                });
            }
        }
    }

    MessagesResponse {
        id: resp.id,
        kind: "message".to_string(),
        role: "assistant".to_string(),
        model,
        content,
        stop_reason: Some(finish_to_stop_reason(resp.finish_reason).to_string()),
        stop_sequence: None,
        usage: usage_to_wire(resp.usage),
    }
}

// ───────────────────────── 内部 helper ─────────────────────────

/// 统计请求三处（顶层 system blocks / 各消息 content block / tools）携带 `cache_control` 的标记数。
/// 仅供"存在性"观测（W2：检测→标 lossy→可观测地丢，不重建）。string 形态的顶层 system 无法挂 cache_control。
fn cache_control_markers(req: &MessagesRequest) -> usize {
    let sys = match &req.system {
        Some(SystemPrompt::Blocks(bs)) => bs.iter().filter(|b| b.cache_control.is_some()).count(),
        _ => 0,
    };
    let msgs: usize = req
        .messages
        .iter()
        .map(|m| match &m.content {
            MessageContent::Blocks(bs) => bs.iter().map(block_cache_markers).sum(),
            MessageContent::Text(_) => 0,
        })
        .sum();
    let tools = req
        .tools
        .as_deref()
        .unwrap_or_default()
        .iter()
        .filter(|t| t.cache_control.is_some())
        .count();
    sys + msgs + tools
}

/// 统计单个 content block 携带的 `cache_control` 标记数：块自身（0/1）+ block-form `tool_result` 内层块。
/// `tool_result` 的 block-form `content` 复用同一 `ContentBlock` 类型，cache_control 可挂在内层块上——
/// 只看外层会漏标（codex P2），与「cache_control 不静默吞」契约相悖。tool_result 不再向下嵌套，故止于一层。
fn block_cache_markers(b: &ContentBlock) -> usize {
    let own = usize::from(block_cache_control(b).is_some());
    let nested = match b {
        ContentBlock::ToolResult {
            content: ToolResultContent::Blocks(inner),
            ..
        } => inner
            .iter()
            .filter(|ib| block_cache_control(ib).is_some())
            .count(),
        _ => 0,
    };
    own + nested
}

/// 统一访问 content block 变体上的 `cache_control`（或-模式同名绑定）。
/// `Unknown` 兜底也查顶层同名键（codex P2 前向兼容）：未来新块型带标记须计入 markers 对账
/// ——可注入则注入（降级出 text 部件时），不可注入则差额记 lossy，绝不静默蒸发。
fn block_cache_control(b: &ContentBlock) -> Option<&Value> {
    match b {
        ContentBlock::Text { cache_control, .. }
        | ContentBlock::Image { cache_control, .. }
        | ContentBlock::ToolUse { cache_control, .. }
        | ContentBlock::ToolResult { cache_control, .. }
        | ContentBlock::Thinking { cache_control, .. }
        | ContentBlock::RedactedThinking { cache_control, .. }
        | ContentBlock::ToolReference { cache_control, .. } => cache_control.as_ref(),
        ContentBlock::Unknown(v) => v.get("cache_control"),
    }
}

fn role_from_wire(s: &str) -> Result<Role, ConvError> {
    match s {
        "user" => Ok(Role::User),
        "assistant" => Ok(Role::Assistant),
        // `system` 在到达此处前已由 to_ir 原位折叠（P1.1，官方 mid-conversation system messages）；
        // 其余角色拒绝——文案为英文互操作契约（CC 自动降级探测依赖，见 ConvError 文档）。
        other => Err(ConvError::UnknownRole(other.to_string())),
    }
}

fn flatten_system(s: SystemPrompt) -> String {
    match s {
        SystemPrompt::Text(t) => t,
        SystemPrompt::Blocks(bs) => bs
            .into_iter()
            .map(|b| b.text)
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

/// tool_result 内层块 → IR 内容分片序列：文本块合并成**一个** `Text` 分片（保持既有拼接语义），
/// 图像块原样保留为图像分片。
///
/// IR 在此**无损**记录「这个工具结果里确有一张图」；TZ 的 `ToolResult.result` 是纯 String、装不下
/// 多模态，那道降级取舍统一在**出栈收口** `kernel::downgrade` 里做（拆成同一条 user 消息里紧随
/// tool_result 的独立内容块），四协议一处覆盖——chat / responses 线的 tool 消息同样能带图。
/// 改前图像走下面的 `other =>` 分支被丢弃，而「工具回传截图」正是 agentic 识图的主路径。
///
/// 官方清单成员逐类降级（P1.2）：`tool_reference` → 文本标记保语义；真未知块取 `text` 或跳过；
/// 其余已知非文本块跳过。所有丢弃/降级一律 warn——修复此前的静默丢（grok 倒退风险②）。
/// 已知 type 畸形块（落 `Unknown` 但 type 命中已建模集合）显式拒收（PR#113 复核 #3）。
fn flatten_tool_result(
    c: ToolResultContent,
    lossy: &mut Vec<IngressLossyMark>,
) -> Result<Vec<IrContentPart>, ConvError> {
    let mut images: Vec<IrContentPart> = Vec::new();
    let text = match c {
        ToolResultContent::Text(s) => s,
        ToolResultContent::Blocks(bs) => {
            let mut parts: Vec<String> = Vec::new();
            for b in bs {
                match b {
                    ContentBlock::Text { text, .. } => parts.push(text),
                    // 工具回传的截图：摘出来另挂一条 user 消息（见本函数文档）。
                    ContentBlock::Image { source, .. } => images.push(lower_image(source)?),
                    ContentBlock::ToolReference { tool_name, .. } => {
                        tracing::warn!(tool = %tool_name, "tool_result 内层 tool_reference：降级为文本标记（lossy=downgraded）");
                        parts.push(format!("[tool_reference] {tool_name}"));
                        lossy.push(IngressLossyMark {
                            kind: IngressLossyKind::ToolReference,
                            reason: LossyReason::Downgraded,
                        });
                    }
                    ContentBlock::Unknown(v) => {
                        reject_malformed_known_block(&v, "tool_result.content")?;
                        let kind = v
                            .get("type")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("<untyped>")
                            .to_string();
                        match v.get("text").and_then(serde_json::Value::as_str) {
                            Some(t) => {
                                tracing::warn!(block_type = %kind, "tool_result 内层未知块：按 text 字段降级（lossy=downgraded）");
                                parts.push(t.to_string());
                                lossy.push(IngressLossyMark {
                                    kind: IngressLossyKind::UnknownBlock,
                                    reason: LossyReason::Downgraded,
                                });
                            }
                            None => {
                                tracing::warn!(block_type = %kind, "tool_result 内层未知块：无文本可取，跳过（lossy=dropped）");
                                lossy.push(IngressLossyMark {
                                    kind: IngressLossyKind::UnknownBlock,
                                    reason: LossyReason::Dropped,
                                });
                            }
                        }
                    }
                    other => {
                        tracing::warn!(
                            block_type = block_kind(&other),
                            "tool_result 内层非文本已知块：取文本策略下跳过（lossy=dropped）"
                        );
                        lossy.push(IngressLossyMark {
                            kind: IngressLossyKind::NonTextBlock,
                            reason: LossyReason::Dropped,
                        });
                    }
                }
            }
            parts.join("\n")
        }
    };
    // 文本恒占首片（既有调用方与测试都按「首片是文本」读），图像顺次跟随。
    let mut out = vec![IrContentPart::Text { text }];
    out.append(&mut images);
    Ok(out)
}

fn map_tool_choice(tc: Option<AnthropicToolChoice>) -> ToolChoice {
    match tc {
        None | Some(AnthropicToolChoice::Auto) => ToolChoice::Auto,
        Some(AnthropicToolChoice::Any) => ToolChoice::Required,
        Some(AnthropicToolChoice::None) => ToolChoice::None,
        Some(AnthropicToolChoice::Tool { name }) => ToolChoice::Named(name),
    }
}

fn finish_to_stop_reason(f: FinishReason) -> &'static str {
    match f {
        FinishReason::Stop => "end_turn",
        FinishReason::Length => "max_tokens",
        FinishReason::ToolCalls => "tool_use",
        // Anthropic 无 content_filter stop_reason，回落 end_turn。
        FinishReason::ContentFilter => "end_turn",
    }
}

fn usage_to_wire(u: IrUsage) -> AnthropicUsage {
    AnthropicUsage {
        input_tokens: u
            .input_tokens
            .saturating_sub(u.cached_tokens)
            .saturating_sub(u.cache_write_tokens),
        output_tokens: u.output_tokens,
        cache_read_input_tokens: (u.cached_tokens > 0).then_some(u.cached_tokens),
        cache_creation_input_tokens: (u.cache_write_tokens > 0).then_some(u.cache_write_tokens),
    }
}

// ───────────────────────── 出口：IR 流式块 → Anthropic 事件流（P1.5c） ─────────────────────────

/// Anthropic Messages 事件型流式合成器（§2.5 / P1.5c）。
///
/// Anthropic 流式是**多事件状态机**：`message_start` → (`content_block_start` → `content_block_delta`* →
/// `content_block_stop`)+ → `message_delta` → `message_stop`。本合成器逐 IR chunk 推进状态机：首块发
/// `message_start`；text / reasoning 增量按需开/合 `text` / `thinking` 内容块；工具调用增量按 IR 工具序位
/// 开/合 `tool_use` 块（块头带 id+name，arguments 片段走 `input_json_delta.partial_json`）；末块（带
/// `finish_reason`）收尾。
/// 出帧 `data` 按 Anthropic **公开事件规范**以 JSON 字面量构造（终态合成、非往返 wire，故不走 typed-IR 枢纽纪律）。
pub struct AnthropicStreamSynth {
    model: String,
    started: bool,
    open_block: Option<(u32, BlockKind)>,
    next_index: u32,
    /// `message_start` 起步 usage 的 `input_tokens` 估算值。代理在流首拿不到上游真实
    /// `prompt_tokens`（mimo 等 OpenAI 兼容上游 usage 仅末块到），故以网关侧 bytes 估算先行回显；
    /// 真值随末 `message_delta` 回填修正。给估算而非恒 0，使只读 `message_start` 的标准 Anthropic
    /// 客户端也能拿到近似 input（而非恒 0）。
    est_input_tokens: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    Text,
    Thinking,
    /// tool_use 块，按 IR 工具调用序位区分（不同序位 → 不同 content block）。
    ToolUse(u32),
}

impl AnthropicStreamSynth {
    /// 新建合成器（`model` 入 `message_start`；`est_input_tokens` 为起步 usage 的 input 估算值）。
    pub fn new(model: String, est_input_tokens: u64) -> Self {
        Self {
            model,
            started: false,
            open_block: None,
            next_index: 0,
            est_input_tokens,
        }
    }

    /// 推进一个 IR chunk → Anthropic 事件帧序列（保序：先合上一不同类型块再开新块）。
    pub fn next(&mut self, chunk: &IrStreamChunk) -> Vec<SseFrame> {
        let mut frames = Vec::new();
        if !self.started {
            self.started = true;
            frames.push(SseFrame::event(
                "message_start",
                json!({"type": "message_start", "message": {
                    "id": chunk.id, "type": "message", "role": "assistant",
                    "model": self.model, "content": [],
                    "stop_reason": Value::Null, "stop_sequence": Value::Null,
                    // 起步 usage：input 用网关侧估算回显（真值随末 message_delta 回填修正），output 恒 0。
                    "usage": {"input_tokens": self.est_input_tokens, "output_tokens": 0,
                               "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}
                }}),
            ));
        }
        for d in &chunk.delta {
            match d {
                IrDelta::Text { text } if !text.is_empty() => {
                    let idx = self.ensure_block(BlockKind::Text, None, &mut frames);
                    frames.push(SseFrame::event(
                        "content_block_delta",
                        json!({"type": "content_block_delta", "index": idx,
                               "delta": {"type": "text_delta", "text": text}}),
                    ));
                }
                IrDelta::Text { .. } => {}
                IrDelta::Reasoning { text } if !text.is_empty() => {
                    let idx = self.ensure_block(BlockKind::Thinking, None, &mut frames);
                    frames.push(SseFrame::event(
                        "content_block_delta",
                        json!({"type": "content_block_delta", "index": idx,
                               "delta": {"type": "thinking_delta", "thinking": text}}),
                    ));
                }
                IrDelta::Reasoning { .. } => {}
                IrDelta::ReasoningSignature { signature } => {
                    // signature_delta 必须附着在同一 thinking block 上；若上游只送签名或块已
                    // 被切换/收尾，不重新开一个无头 thinking block。
                    if let Some((idx, BlockKind::Thinking)) = self.open_block {
                        frames.push(SseFrame::event(
                            "content_block_delta",
                            json!({"type": "content_block_delta", "index": idx,
                                   "delta": {"type": "signature_delta", "signature": signature}}),
                        ));
                    }
                }
                IrDelta::RedactedReasoning { data } => {
                    // redacted_thinking 是完整 content block：data 在 block_start，随后立即收尾，
                    // 不把不透明数据误发成 thinking_delta。
                    if let Some((idx, _)) = self.open_block.take() {
                        frames.push(content_block_stop(idx));
                    }
                    let idx = self.next_index;
                    self.next_index += 1;
                    frames.push(SseFrame::event(
                        "content_block_start",
                        json!({"type": "content_block_start", "index": idx,
                               "content_block": {"type": "redacted_thinking", "data": data}}),
                    ));
                    frames.push(content_block_stop(idx));
                }
                IrDelta::ToolCall {
                    index,
                    id,
                    name,
                    arguments,
                } => {
                    // 工具调用 → tool_use 块（首片 name 入块头）；arguments 片段 → input_json_delta。
                    let idx = self.ensure_block(
                        BlockKind::ToolUse(*index),
                        Some((id, name.as_deref())),
                        &mut frames,
                    );
                    // 空 arguments 片不发（避免噪声帧）。
                    if !arguments.is_empty() {
                        frames.push(SseFrame::event(
                            "content_block_delta",
                            json!({"type": "content_block_delta", "index": idx,
                                   "delta": {"type": "input_json_delta", "partial_json": arguments}}),
                        ));
                    }
                }
            }
        }
        if let Some(reason) = chunk.finish_reason {
            if let Some((idx, _)) = self.open_block.take() {
                frames.push(content_block_stop(idx));
            }
            let out_tokens = chunk.usage.map(|u| u.output_tokens).unwrap_or(0);
            let mut delta_usage = json!({"output_tokens": out_tokens});
            if let Some(usage) = chunk.usage {
                let usage = usage_to_wire(usage);
                delta_usage["input_tokens"] = json!(usage.input_tokens);
                delta_usage["cache_read_input_tokens"] =
                    json!(usage.cache_read_input_tokens.unwrap_or(0));
                delta_usage["cache_creation_input_tokens"] =
                    json!(usage.cache_creation_input_tokens.unwrap_or(0));
            }
            frames.push(SseFrame::event(
                "message_delta",
                json!({"type": "message_delta",
                    "delta": {"stop_reason": finish_to_stop_reason(reason), "stop_sequence": Value::Null},
                    "usage": delta_usage}),
            ));
            frames.push(SseFrame::event(
                "message_stop",
                json!({"type": "message_stop"}),
            ));
        }
        frames
    }

    /// 确保 `kind` 内容块已开（类型/工具序位切换则先合旧块再开新块），返回当前 content-block index。
    /// `tool` 仅 `ToolUse` 需要：`(id, 首片 name)`——块头取 id + name，后续片复用同块不重开。
    fn ensure_block(
        &mut self,
        kind: BlockKind,
        tool: Option<(&str, Option<&str>)>,
        frames: &mut Vec<SseFrame>,
    ) -> u32 {
        if self.open_block.map(|(_, k)| k) != Some(kind) {
            if let Some((idx, _)) = self.open_block.take() {
                frames.push(content_block_stop(idx));
            }
            let idx = self.next_index;
            self.next_index += 1;
            self.open_block = Some((idx, kind));
            let block = match kind {
                BlockKind::Text => json!({"type": "text", "text": ""}),
                BlockKind::Thinking => json!({"type": "thinking", "thinking": ""}),
                BlockKind::ToolUse(_) => {
                    let (id, name) = tool.expect("tool_use 块需 (id, name)");
                    json!({"type": "tool_use", "id": id, "name": name.unwrap_or(""), "input": {}})
                }
            };
            frames.push(SseFrame::event(
                "content_block_start",
                json!({"type": "content_block_start", "index": idx, "content_block": block}),
            ));
        }
        self.open_block.expect("增量前已开内容块").0
    }

    /// 流中途内核错误 → Anthropic `error` 事件帧（不静默断流）。`err_type` 由调用方按
    /// `KernelError` 变体给（与非流式状态码→`anthropic_error_type` 语义对齐，PR#113 复核 #2）。
    pub fn error_frame(&self, err_type: &str, msg: &str) -> SseFrame {
        SseFrame::event(
            "error",
            json!({"type": "error", "error": {"type": err_type, "message": msg}}),
        )
    }
}

fn content_block_stop(index: u32) -> SseFrame {
    SseFrame::event(
        "content_block_stop",
        json!({"type": "content_block_stop", "index": index}),
    )
}

// ───────────────────────── 协议 trait 实现（P2 二期） ─────────────────────────

/// Anthropic Messages 的协议标记类型：`ProtocolRequest` + `ProtocolResponse` 的**成对**实现。
///
/// trait 方法一律转调本模块既有自由函数 / 状态机——**行为零变化的迁移**。等价性由
/// `convert::protocol_trait_equivalence` 的 `protocol_trait_anthropic_*` 用例守住。
pub struct AnthropicProtocol;

/// Anthropic 非流式出站参数（`ProtocolResponse::RespCtx`）：只有模型名。
#[derive(Debug, Clone, Default)]
pub struct AnthropicCtx {
    /// 回显模型名（`None` = 不回显，与自由函数同语义）。
    pub model: Option<String>,
}

/// Anthropic 流式合成参数（`ProtocolResponse::StreamCtx`）：模型名 **+** 起步 usage 的 input 估算值。
///
/// 与 [`AnthropicCtx`] 分开是刻意的：`est_input_tokens` 只喂 [`AnthropicStreamSynth::new`]，
/// 非流式路径没有对应物——把两者合成一个结构体会逼非流式那边填一个永不被读的 `0`。
#[derive(Debug, Clone)]
pub struct AnthropicStreamCtx {
    /// 入 `message_start` 的模型名。
    pub model: String,
    /// 起步 usage 的 `input_tokens` 估算值（真值随末 `message_delta` 回填修正）。
    pub est_input_tokens: u64,
}

impl ProtocolRequest for AnthropicProtocol {
    type Wire = MessagesRequest;

    fn to_ir_with_lossy(req: Self::Wire) -> Result<(IrRequest, Vec<IngressLossyMark>), ConvError> {
        // 全限定路径：trait 方法与本模块自由函数**同名**，此处显式指向自由函数（实现体即它）。
        crate::convert::anthropic::to_ir_with_lossy(req)
    }
}

impl ProtocolResponse for AnthropicProtocol {
    type Wire = MessagesResponse;
    type Frame = SseFrame;
    type RespCtx = AnthropicCtx;
    type StreamCtx = AnthropicStreamCtx;
    type Synth = AnthropicStreamSynth;

    fn from_ir_response(resp: IrResponse, ctx: &Self::RespCtx) -> Self::Wire {
        crate::convert::anthropic::from_ir_response(resp, ctx.model.clone())
    }

    fn stream_synth(ctx: &Self::StreamCtx) -> Self::Synth {
        AnthropicStreamSynth::new(ctx.model.clone(), ctx.est_input_tokens)
    }
}

impl StreamSynth for AnthropicStreamSynth {
    type Frame = SseFrame;

    fn advance(&mut self, chunk: &IrStreamChunk) -> Vec<Self::Frame> {
        // 事件型状态机：一个 chunk 可出 0..n 帧（message_start / content_block_* / message_delta …）。
        self.next(chunk)
    }
}

#[cfg(test)]
mod tests {
    //! Anthropic 入口归一化 / 出口合成的字段级映射（§2.5）。锁死：顶层 system→instructions、
    //! content blocks 拆分（text 聚合 / tool_use / tool_result / thinking）、tool_use.input 为对象、
    //! max_tokens 必填透传、tool_choice 四态、thinking 预算→扩展节点、reasoning 带 signature。
    use super::*;
    use serde_json::json;

    #[test]
    fn extra_body_coexists_with_thinking_and_excludes_modeled_fields() {
        // P2.0f：未建模顶层字段（custom_param）→ Raw 扩展节点，与已建模 thinking 的 ThinkingBudget 节点并存；
        // 且已建模字段（thinking）**不得**泄漏进 Raw extra（否则上游被重复注入）。
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "claude-opus-4-1",
            "max_tokens": 2048,
            "messages": [{"role": "user", "content": "hi"}],
            "thinking": {"type": "enabled", "budget_tokens": 1024},
            "custom_param": 7
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert_eq!(ir.extensions.len(), 2, "ThinkingBudget + Raw 并存");
        assert_eq!(ir.extensions[0].kind, ExtKind::ThinkingBudget);
        assert_eq!(ir.extensions[1].kind, ExtKind::Raw);
        assert_eq!(ir.extensions[1].payload["custom_param"], json!(7));
        assert!(
            ir.extensions[1].payload.get("thinking").is_none(),
            "已建模字段 thinking 不得进 Raw extra"
        );
    }

    #[test]
    fn system_and_max_tokens_and_text() {
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "claude-opus-4-1",
            "system": "be terse",
            "max_tokens": 1024,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert_eq!(ir.instructions.as_deref(), Some("be terse"));
        assert_eq!(
            ir.sampling.max_tokens,
            Some(1024),
            "Anthropic max_tokens 必填透传"
        );
        assert_eq!(ir.input.len(), 1);
    }

    #[test]
    fn system_blocks_flatten() {
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "claude-x",
            "max_tokens": 16,
            "system": [{"type": "text", "text": "a"}, {"type": "text", "text": "b"}],
            "messages": []
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert_eq!(ir.instructions.as_deref(), Some("a\nb"));
    }

    #[test]
    fn midconv_system_folds_to_user_reminder_in_place() {
        // P1.1 缺口①：messages[] 中途 role:system（CC mid-conversation-system beta 形态）
        // → 原位折叠 user+<system-reminder>，不再 400，也绝不提权进顶层 instructions。
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "mimo-v2.5-pro",
            "max_tokens": 16,
            "messages": [
                {"role": "user", "content": "你好"},
                {"role": "assistant", "content": "你好！"},
                {"role": "system", "content": "mid-stream instruction"},
                {"role": "user", "content": "只说ok"}
            ]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("role:system 不再拒绝");
        assert!(ir.instructions.is_none(), "绝不提权进顶层 instructions");
        assert_eq!(ir.input.len(), 4);
        match &ir.input[2] {
            IrInputItem::Message { role, content } => {
                assert_eq!(*role, Role::User, "折叠为 user（CC 官方降级语义）");
                match &content[0] {
                    IrContentPart::Text { text } => {
                        assert!(
                            text.starts_with("<system-reminder>"),
                            "reminder 包裹: {text}"
                        );
                        assert!(text.contains("mid-stream instruction"));
                        assert!(text.ends_with("</system-reminder>"));
                    }
                    other => panic!("应为文本: {other:?}"),
                }
            }
            other => panic!("input[2] 应为 Message: {other:?}"),
        }
    }

    #[test]
    fn tool_reference_in_tool_result_degrades_to_text_marker() {
        // P1.2 缺口②：CC ToolSearch 的 tool_reference 内层块（此前 untagged 失配 → axum 裸 422）。
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "mimo-v2.5-pro",
            "max_tokens": 16,
            "messages": [
                {"role": "user", "content": "调用工具"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "call_1", "name": "Skill", "input": {"skill": "x"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call_1", "content": [
                        {"type": "tool_reference", "tool_name": "Workflow"}
                    ]}
                ]}
            ]
        }))
        .expect("tool_reference 不再解析失败");
        let ir = to_ir(req).expect("to_ir");
        let tr = ir
            .input
            .iter()
            .find_map(|i| match i {
                IrInputItem::ToolResult { content, .. } => Some(content),
                _ => None,
            })
            .expect("有 tool_result");
        match &tr[0] {
            IrContentPart::Text { text } => assert!(
                text.contains("[tool_reference] Workflow"),
                "降级标记保语义: {text}"
            ),
            other => panic!("应为文本: {other:?}"),
        }
    }

    // ───── P2.1 入栈 lossy 收集（与出栈 lossy 镜像，绝不静默丢）─────

    #[test]
    fn ingress_lossy_server_tool_strip_marked_dropped() {
        // 服务端工具剥离（缺口④）→ ServerTool/Dropped；普通 custom 工具保留、不计。
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "mimo-v2.5-pro",
            "max_tokens": 16,
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [
                {"type": "web_search_20250305", "name": "web_search"},
                {"name": "get_weather", "input_schema": {"type": "object"}}
            ]
        }))
        .expect("parse");
        let (ir, lossy) = to_ir_with_lossy(req).expect("to_ir_with_lossy");
        assert_eq!(ir.tools.len(), 1, "仅保留非服务端工具");
        assert_eq!(
            lossy,
            vec![IngressLossyMark {
                kind: IngressLossyKind::ServerTool,
                reason: LossyReason::Dropped,
            }]
        );
    }

    #[test]
    fn ingress_lossy_unknown_block_dropped_and_downgraded() {
        // 消息层未知 type 块：无 text → UnknownBlock/Dropped；有 text → UnknownBlock/Downgraded。
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "mimo-v2.5-pro",
            "max_tokens": 16,
            "messages": [{"role": "user", "content": [
                {"type": "future_block_no_text", "data": 1},
                {"type": "future_block_with_text", "text": "salvageable"}
            ]}]
        }))
        .expect("parse");
        let (_ir, lossy) = to_ir_with_lossy(req).expect("to_ir_with_lossy");
        assert!(lossy.contains(&IngressLossyMark {
            kind: IngressLossyKind::UnknownBlock,
            reason: LossyReason::Dropped,
        }));
        assert!(lossy.contains(&IngressLossyMark {
            kind: IngressLossyKind::UnknownBlock,
            reason: LossyReason::Downgraded,
        }));
        assert_eq!(lossy.len(), 2);
    }

    #[test]
    fn ingress_lossy_message_tool_reference_marked_downgraded() {
        // 消息层 tool_reference → ToolReference/Downgraded（文本标记降级）。
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "mimo-v2.5-pro",
            "max_tokens": 16,
            "messages": [{"role": "user", "content": [
                {"type": "tool_reference", "tool_name": "Workflow"}
            ]}]
        }))
        .expect("parse");
        let (_ir, lossy) = to_ir_with_lossy(req).expect("to_ir_with_lossy");
        assert_eq!(
            lossy,
            vec![IngressLossyMark {
                kind: IngressLossyKind::ToolReference,
                reason: LossyReason::Downgraded,
            }]
        );
    }

    #[test]
    fn ingress_lossy_system_fold_marked_downgraded() {
        // mid-conversation role:system 折叠 → SystemMessage/Downgraded（P1.1）。
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "mimo-v2.5-pro",
            "max_tokens": 16,
            "messages": [{"role": "system", "content": "mid-stream instruction"}]
        }))
        .expect("parse");
        let (_ir, lossy) = to_ir_with_lossy(req).expect("to_ir_with_lossy");
        assert_eq!(
            lossy,
            vec![IngressLossyMark {
                kind: IngressLossyKind::SystemMessage,
                reason: LossyReason::Downgraded,
            }]
        );
    }

    #[test]
    fn ingress_lossy_tool_result_inner_blocks_marked() {
        // tool_result 内层：tool_reference → ToolReference/Downgraded。
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "mimo-v2.5-pro",
            "max_tokens": 16,
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "c1", "name": "Skill", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "c1", "content": [
                        {"type": "tool_reference", "tool_name": "Workflow"}
                    ]}
                ]}
            ]
        }))
        .expect("parse");
        let (_ir, lossy) = to_ir_with_lossy(req).expect("to_ir_with_lossy");
        assert_eq!(
            lossy,
            vec![IngressLossyMark {
                kind: IngressLossyKind::ToolReference,
                reason: LossyReason::Downgraded,
            }]
        );
    }

    #[test]
    fn ingress_lossy_empty_for_clean_request() {
        // 纯文本 + 普通工具 + 正常 tool_use/tool_result 往返 → 零入栈 lossy（不误报）。
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "mimo-v2.5-pro",
            "max_tokens": 16,
            "system": "be terse",
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "c1", "name": "t", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "c1", "content": "ok"}
                ]}
            ],
            "tools": [{"name": "t", "input_schema": {"type": "object"}}]
        }))
        .expect("parse");
        let (_ir, lossy) = to_ir_with_lossy(req).expect("to_ir_with_lossy");
        assert!(lossy.is_empty(), "干净请求不应产入栈 lossy: {lossy:?}");
    }

    #[test]
    fn malformed_known_type_block_rejected_not_swallowed() {
        // PR#113 复核 #3：tool_use 缺必填 `id` 时 serde tag 命中但 payload 失败 → 回落 untagged
        // Unknown（行为实证）；甄别闸须显式拒收（English 400），不得宽容降级静默断工具链。
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "m", "max_tokens": 16,
            "messages": [{"role": "assistant", "content": [
                {"type": "tool_use", "name": "calc", "input": {}}
            ]}]
        }))
        .expect("wire 解析仍宽容（落 Unknown，由转换层甄别）");
        let err = to_ir(req).expect_err("已知 type 畸形块须拒收");
        let msg = err.to_string();
        assert!(
            msg.starts_with("malformed content block"),
            "英文可读前缀: {msg}"
        );
        assert!(msg.contains("tool_use"), "带块类型: {msg}");
    }

    #[test]
    fn malformed_known_type_inside_system_fold_rejected() {
        // review 回应：role:system 折叠路径同接甄别闸——畸形已知块不静默丢进 <system-reminder>。
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "m", "max_tokens": 16,
            "messages": [{"role": "system", "content": [
                {"type": "text"}
            ]}]
        }))
        .expect("wire 解析仍宽容");
        let err = to_ir(req).expect_err("system 折叠路径已知 type 畸形块须拒收");
        assert!(err.to_string().contains("\"text\""), "带块类型: {err}");
    }

    #[test]
    fn malformed_known_type_inside_tool_result_rejected() {
        // 同规则覆盖 tool_result 内层：text 块缺必填 `text` 字段 → 拒收（而非静默丢）。
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "m", "max_tokens": 16,
            "messages": [{"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "c1", "content": [
                    {"type": "text"}
                ]}
            ]}]
        }))
        .expect("wire 解析仍宽容");
        let err = to_ir(req).expect_err("内层已知 type 畸形块须拒收");
        assert!(err.to_string().contains("\"text\""), "带块类型: {err}");
    }

    #[test]
    fn unknown_blocks_tolerated_text_kept_or_skipped() {
        // P1.4 前瞻：未知 type 块（search_result / server_tool_use …）宽容——有 text 取文本，无则跳过。
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "m",
            "max_tokens": 16,
            "messages": [
                {"role": "user", "content": [
                    {"type": "search_result", "text": "from the future", "source": "x"},
                    {"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search"},
                    {"type": "text", "text": "tail"}
                ]}
            ]
        }))
        .expect("未知块不再解析失败");
        let ir = to_ir(req).expect("to_ir");
        match &ir.input[0] {
            IrInputItem::Message { content, .. } => {
                let texts: Vec<&str> = content
                    .iter()
                    .map(|p| match p {
                        IrContentPart::Text { text } => text.as_str(),
                        _ => "",
                    })
                    .collect();
                assert_eq!(
                    texts,
                    vec!["from the future", "tail"],
                    "有 text 的未知块取文本、无 text 的跳过"
                );
            }
            other => panic!("应为 Message: {other:?}"),
        }
    }

    #[test]
    fn server_tool_definition_stripped_with_model_visible_note() {
        // P0.2 缺口④：带版本 type 的服务端工具剥离不转发（防 schema=null 死工具），注入模型可见说明。
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "deepseek-v4-pro",
            "max_tokens": 16,
            "system": "be terse",
            "tools": [
                {"name": "get_weather", "description": "查天气", "input_schema": {"type": "object"}},
                {"type": "web_search_20250305", "name": "web_search", "max_uses": 5}
            ],
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert_eq!(ir.tools.len(), 1, "服务端工具剥离");
        assert_eq!(ir.tools[0].name, "get_weather");
        let instr = ir.instructions.as_deref().expect("有说明");
        assert!(instr.starts_with("be terse"), "原 system 在前: {instr}");
        assert!(
            instr.contains("web_search") && instr.contains("not available"),
            "模型可见说明: {instr}"
        );
    }

    #[test]
    fn stripped_server_tool_history_refs_downgraded_not_dangling() {
        // 缺口④传递闭包（引用面②）：剥了 web_search 定义，历史里对它的 tool_use / 配对
        // tool_result 一并降级为文本，不留悬空引用。同请求里的普通 custom 工具引用必须**原样
        // 保留**（别误伤真工具链）。
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "deepseek-v4-flash",
            "max_tokens": 16,
            "tools": [
                {"type": "web_search_20250305", "name": "web_search", "max_uses": 5},
                {"name": "get_weather", "input_schema": {"type": "object"}}
            ],
            "messages": [
                {"role": "user", "content": "搜一下"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "srv_1", "name": "web_search", "input": {"query": "rust"}},
                    {"type": "tool_use", "id": "call_2", "name": "get_weather", "input": {"city": "SH"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "srv_1", "content": "搜索结果正文"},
                    {"type": "tool_result", "tool_use_id": "call_2", "content": "晴"}
                ]}
            ]
        }))
        .expect("parse");
        let (ir, lossy) = to_ir_with_lossy(req).expect("to_ir_with_lossy");

        assert_eq!(ir.tools.len(), 1, "服务端工具剥离，custom 留下");
        assert_eq!(ir.tools[0].name, "get_weather");

        // 关键断言：IR 里不得残留任何指向被剥工具的引用。
        for item in &ir.input {
            match item {
                IrInputItem::ToolCall { name, .. } => {
                    assert_ne!(name, "web_search", "残留 tool_use 悬空引用 → 上游 400");
                }
                IrInputItem::ToolResult { call_id, .. } => {
                    assert_ne!(call_id, "srv_1", "残留 tool_result 悬空引用 → 上游 400");
                }
                _ => {}
            }
        }
        // 真工具链不受影响。
        assert!(
            ir.input.iter().any(
                |i| matches!(i, IrInputItem::ToolCall { name, id, .. } if name == "get_weather" && id == "call_2")
            ),
            "custom 工具 tool_use 应原样保留: {:?}",
            ir.input
        );
        assert!(
            ir.input.iter().any(
                |i| matches!(i, IrInputItem::ToolResult { call_id, .. } if call_id == "call_2")
            ),
            "custom 工具 tool_result 应原样保留"
        );

        // 降级取文本标记：调用意图与结果正文都还在（不丢上下文）。
        let all_text = ir
            .input
            .iter()
            .filter_map(|i| match i {
                IrInputItem::Message { content, .. } => Some(content),
                _ => None,
            })
            .flatten()
            .filter_map(|p| match p {
                IrContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            all_text.contains("[server_tool_use] web_search"),
            "调用降级标记: {all_text}"
        );
        assert!(
            all_text.contains("[server_tool_result] 搜索结果正文"),
            "结果正文保留: {all_text}"
        );

        // lossy：定义剥离 1 条 Dropped + 引用降级 2 条 Downgraded。
        assert_eq!(
            lossy
                .iter()
                .filter(
                    |m| m.kind == IngressLossyKind::ServerTool && m.reason == LossyReason::Dropped
                )
                .count(),
            1
        );
        assert_eq!(
            lossy
                .iter()
                .filter(|m| m.kind == IngressLossyKind::ServerTool
                    && m.reason == LossyReason::Downgraded)
                .count(),
            2,
            "tool_use + tool_result 各一条"
        );
    }

    #[test]
    fn tool_choice_naming_stripped_server_tool_falls_back_to_auto() {
        // 同类悬空引用：强制调用一个已被剥离的工具 → 退回 auto，否则上游同样报工具不存在。
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "deepseek-v4-flash",
            "max_tokens": 16,
            "tools": [{"type": "web_search_20250305", "name": "web_search"}],
            "tool_choice": {"type": "tool", "name": "web_search"},
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert_eq!(ir.tool_choice, ToolChoice::Auto, "指名被剥工具须退回 auto");
    }

    #[test]
    fn required_choice_downgrades_when_stripping_leaves_no_tools() {
        // codex 复核 P2②：一把工具全是服务端工具 + tool_choice=any → 剥完无工具可强制，`Required`
        // 成了悬空引用。留着它会让内核的 thinking 不变式误判「本请求真强制了工具」而白白关 thinking。
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "deepseek-v4-flash",
            "max_tokens": 16,
            "tools": [{"type": "web_search_20250305", "name": "web_search"}],
            "tool_choice": {"type": "any"},
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert!(ir.tools.is_empty(), "服务端工具全剥光");
        assert_eq!(ir.tool_choice, ToolChoice::Auto, "无工具可强制 → 退回 auto");
    }

    #[test]
    fn required_choice_kept_when_custom_tools_survive() {
        // 反向守护：还剩得下 custom 工具时，`Required` 仍有意义（从剩余里挑），不许误降。
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "deepseek-v4-flash",
            "max_tokens": 16,
            "tools": [
                {"type": "web_search_20250305", "name": "web_search"},
                {"name": "get_weather", "input_schema": {"type": "object"}}
            ],
            "tool_choice": {"type": "any"},
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert_eq!(ir.tools.len(), 1);
        assert_eq!(
            ir.tool_choice,
            ToolChoice::Required,
            "还有工具 → 保留 required"
        );
    }

    #[test]
    fn tool_choice_naming_live_tool_untouched() {
        // 反向守护：没被剥的工具，tool_choice 原样保留（别把上一条修成一刀切）。
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "deepseek-v4-flash",
            "max_tokens": 16,
            "tools": [
                {"type": "web_search_20250305", "name": "web_search"},
                {"name": "get_weather", "input_schema": {"type": "object"}}
            ],
            "tool_choice": {"type": "tool", "name": "get_weather"},
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert_eq!(ir.tool_choice, ToolChoice::Named("get_weather".to_string()));
    }

    #[test]
    fn custom_tool_type_and_strict_map_to_ir() {
        // type:"custom" 不剥离；strict:true 官方 opt-in 透传 IR（P1.3）。
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "m",
            "max_tokens": 16,
            "tools": [
                {"type": "custom", "name": "t1", "input_schema": {"type": "object"}, "strict": true}
            ],
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert_eq!(ir.tools.len(), 1, "custom 类型不剥离");
        assert!(ir.tools[0].strict, "strict opt-in 透传");
        assert!(ir.instructions.is_none(), "无剥离则无注入说明");
    }

    #[test]
    fn content_blocks_split_into_typed_items() {
        // assistant: [thinking, text, tool_use]；随后 user: [tool_result]。
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "claude-opus-4-1",
            "max_tokens": 256,
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "let me think", "signature": "SIG"},
                    {"type": "text", "text": "calling tool"},
                    {"type": "tool_use", "id": "tu_1", "name": "get_weather", "input": {"city": "SF"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "tu_1", "content": "sunny"}
                ]}
            ]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        // thinking | message(text) | tool_call | tool_result = 4 项
        assert_eq!(ir.input.len(), 4);
        match &ir.input[0] {
            IrInputItem::Reasoning(n) => {
                assert_eq!(n.text.as_deref(), Some("let me think"));
                assert_eq!(n.signature.as_deref(), Some("SIG"), "thinking 带 signature");
                assert_eq!(n.origin_provider, ProviderId("anthropic".into()));
            }
            other => panic!("期望 Reasoning，得到 {other:?}"),
        }
        assert!(matches!(
            &ir.input[1],
            IrInputItem::Message {
                role: Role::Assistant,
                ..
            }
        ));
        match &ir.input[2] {
            IrInputItem::ToolCall {
                id,
                name,
                arguments,
            } => {
                assert_eq!(id, "tu_1");
                assert_eq!(name, "get_weather");
                assert_eq!(
                    arguments,
                    &json!({"city": "SF"}),
                    "tool_use.input 为对象直取"
                );
            }
            other => panic!("期望 ToolCall，得到 {other:?}"),
        }
        match &ir.input[3] {
            IrInputItem::ToolResult { call_id, content } => {
                assert_eq!(call_id, "tu_1");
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
    fn tool_choice_and_thinking_budget() {
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "claude-x",
            "max_tokens": 4096,
            "messages": [],
            "tool_choice": {"type": "tool", "name": "f"},
            "thinking": {"type": "enabled", "budget_tokens": 2048},
            "tools": [{"name": "f", "input_schema": {"type": "object"}}]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert_eq!(ir.tool_choice, ToolChoice::Named("f".into()));
        assert_eq!(ir.tools.len(), 1);
        assert_eq!(ir.tools[0].name, "f");
        assert_eq!(ir.extensions.len(), 1, "thinking 预算 → 扩展节点");
        assert_eq!(ir.extensions[0].kind, ExtKind::ThinkingBudget);
        assert_eq!(ir.extensions[0].payload["type"], "enabled");
        assert_eq!(ir.extensions[0].payload["budget_tokens"], 2048);
    }

    #[test]
    fn thinking_modes_are_preserved_and_enabled_budget_is_validated() {
        for kind in ["disabled", "adaptive"] {
            let req: MessagesRequest = serde_json::from_value(json!({
                "model": "claude-x",
                "max_tokens": 2048,
                "messages": [],
                "thinking": {"type": kind}
            }))
            .expect("parse");
            let ir = to_ir(req).expect("to_ir");
            assert_eq!(ir.extensions[0].payload["type"], kind);
            assert!(ir.extensions[0].payload["budget_tokens"].is_null());
        }

        let invalid = serde_json::from_value::<MessagesRequest>(json!({
            "model": "claude-x",
            "max_tokens": 2048,
            "messages": [],
            "thinking": {"type": "enabled", "budget_tokens": 512}
        }))
        .expect("parse");
        assert!(matches!(
            to_ir(invalid),
            Err(ConvError::Unsupported(message)) if message.contains("budget_tokens")
        ));
    }

    #[test]
    fn cache_control_detected_across_system_message_tool() {
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "claude-opus-4-1",
            "max_tokens": 16,
            "system": [
                {"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}
            ],
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "hi", "cache_control": {"type": "ephemeral"}}
            ]}],
            "tools": [
                {"name": "f", "input_schema": {"type": "object"}, "cache_control": {"type": "ephemeral"}}
            ]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        let cc: Vec<_> = ir
            .extensions
            .iter()
            .filter(|e| e.kind == ExtKind::CacheControl)
            .collect();
        assert_eq!(cc.len(), 1, "三处 cache_control → 一个 CacheControl 节点");
        assert_eq!(
            cc[0].payload["markers"],
            json!(3),
            "system+message+tool = 3 标记"
        );
    }

    #[test]
    fn cache_control_capture_positions_full_shape() {
        // P2.3 位置化捕获：system（两块取最后标记值）/ tools（剥离服务端工具后下标）/
        // 消息内（buffered part 与整项两形态）。值须逐字透传（含 ttl）。
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "m",
            "max_tokens": 16,
            "system": [
                {"type": "text", "text": "a", "cache_control": {"type": "ephemeral"}},
                {"type": "text", "text": "b", "cache_control": {"type": "ephemeral", "ttl": "1h"}}
            ],
            "messages": [
                {"role": "user", "content": [
                    {"type": "text", "text": "t0"},
                    {"type": "text", "text": "t1", "cache_control": {"type": "ephemeral"}}
                ]},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "c1", "name": "f", "input": {},
                     "cache_control": {"type": "ephemeral"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "c1", "content": "r",
                     "cache_control": {"type": "ephemeral"}}
                ]}
            ],
            "tools": [
                {"name": "ws", "type": "web_search_20250305"},
                {"name": "f", "input_schema": {"type": "object"},
                 "cache_control": {"type": "ephemeral"}}
            ]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        let p = &ir
            .extensions
            .iter()
            .find(|e| e.kind == ExtKind::CacheControl)
            .expect("CacheControl 节点")
            .payload;
        assert_eq!(p["markers"], json!(6), "system×2+消息×3+工具×1");
        assert_eq!(
            p["system"],
            json!({"value": {"type": "ephemeral", "ttl": "1h"}, "covers": 2}),
            "system 取最后标记值（ttl 逐字透传）、covers 记折叠数"
        );
        assert_eq!(
            p["tools"],
            json!([{"index": 0, "value": {"type": "ephemeral"}}]),
            "服务端工具剥离后下标（ws 被剥 → f=0）"
        );
        // IR items：0=Message[t0,t1]、1=ToolCall、2=ToolResult。
        assert_eq!(
            p["items"],
            json!([
                {"item": 0, "part": 1, "value": {"type": "ephemeral"}},
                {"item": 1, "value": {"type": "ephemeral"}},
                {"item": 2, "value": {"type": "ephemeral"}}
            ]),
            "buffered part 记 (item,part)；tool_use/tool_result 整项"
        );
    }

    #[test]
    fn cache_control_capture_interleaved_flush_and_inner_merge() {
        // 同一消息内 text 被 tool_result 截断成两个 Message 项：第二段的标记须落到新项 part=0；
        // tool_result 外层+内层标记合并为一条（covers=2，值取外层）。
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "m",
            "max_tokens": 16,
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "a"},
                {"type": "tool_result", "tool_use_id": "c9",
                 "cache_control": {"type": "ephemeral", "ttl": "5m"},
                 "content": [
                    {"type": "text", "text": "inner", "cache_control": {"type": "ephemeral"}}
                 ]},
                {"type": "text", "text": "b", "cache_control": {"type": "ephemeral"}}
            ]}]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        let p = &ir
            .extensions
            .iter()
            .find(|e| e.kind == ExtKind::CacheControl)
            .expect("CacheControl 节点")
            .payload;
        assert_eq!(p["markers"], json!(3), "外层+内层+尾段 text");
        // IR items：0=Message[a]、1=ToolResult、2=Message[b]。
        assert_eq!(
            p["items"],
            json!([
                {"item": 1, "value": {"type": "ephemeral", "ttl": "5m"}, "covers": 2},
                {"item": 2, "part": 0, "value": {"type": "ephemeral"}}
            ]),
            "内外层合并 covers=2 值取外层；flush 截断后新项 part 归零"
        );
    }

    #[test]
    fn cache_control_on_thinking_not_captured_but_counted() {
        // thinking 块上的 cache_control（Anthropic 本就不允许）：计入 markers、不产 items
        // ——差额由内核记 lossy，不静默。
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "m",
            "max_tokens": 16,
            "messages": [{"role": "assistant", "content": [
                {"type": "thinking", "thinking": "hm", "signature": "S",
                 "cache_control": {"type": "ephemeral"}}
            ]}]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        let p = &ir
            .extensions
            .iter()
            .find(|e| e.kind == ExtKind::CacheControl)
            .expect("CacheControl 节点")
            .payload;
        assert_eq!(p["markers"], json!(1));
        assert!(p.get("items").is_none(), "thinking 标记不捕获坐标");
        assert!(p.get("system").is_none());
        assert!(p.get("tools").is_none());
    }

    #[test]
    fn cache_control_on_unknown_block_counted_and_captured_when_textful() {
        // codex P2 前向兼容：未知块上的 cache_control 须计入 markers——有 text 降级出部件则
        // 随之捕获位置（可注入），无文本被跳过则只计数（差额由内核记 lossy），绝不静默蒸发。
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "m",
            "max_tokens": 16,
            "messages": [{"role": "user", "content": [
                {"type": "future_block", "text": "x", "cache_control": {"type": "ephemeral"}},
                {"type": "opaque_block", "blob": "z", "cache_control": {"type": "ephemeral"}}
            ]}]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        let p = &ir
            .extensions
            .iter()
            .find(|e| e.kind == ExtKind::CacheControl)
            .expect("CacheControl 节点")
            .payload;
        assert_eq!(p["markers"], json!(2), "两个未知块标记均计数");
        assert_eq!(
            p["items"],
            json!([{"item": 0, "part": 0, "value": {"type": "ephemeral"}}]),
            "有文本的未知块捕获位置；无文本的只计数（→内核 lossy 对账）"
        );
    }

    #[test]
    fn no_cache_control_yields_no_node() {
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "claude-x",
            "max_tokens": 16,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        assert!(
            ir.extensions
                .iter()
                .all(|e| e.kind != ExtKind::CacheControl),
            "无 cache_control → 无 CacheControl 节点（零行为变更）"
        );
    }

    #[test]
    fn cache_control_detected_inside_nested_tool_result_blocks() {
        // codex P2 回归：block-form tool_result 的内层块挂 cache_control（复用同一 ContentBlock 类型）
        // 也须计入——只看外层会静默漏标。
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "claude-x",
            "max_tokens": 16,
            "messages": [{"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": [
                    {"type": "text", "text": "r", "cache_control": {"type": "ephemeral"}}
                ]}
            ]}]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("to_ir");
        let cc: Vec<_> = ir
            .extensions
            .iter()
            .filter(|e| e.kind == ExtKind::CacheControl)
            .collect();
        assert_eq!(cc.len(), 1, "嵌套 tool_result 内层 cache_control 须被检测");
        assert_eq!(cc[0].payload["markers"], json!(1), "内层一处标记");
    }

    /// 识图：`source.type=base64` → IR 内联字节分片（曾因「需对象存储卸载」直接 400，识图打不通）。
    #[test]
    fn base64_image_lowers_to_inline_bytes() {
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "claude-x",
            "max_tokens": 16,
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "这是什么"},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}
            ]}]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("内联 base64 图像应可归一化");
        let IrInputItem::Message { content, .. } = &ir.input[0] else {
            panic!("首项应是消息");
        };
        assert_eq!(
            content[1],
            IrContentPart::ImageBase64 {
                mime: "image/png".into(),
                data: "AAAA".into(),
                detail: None,
            },
            "media_type / data 原样入 IR"
        );
    }

    /// agentic 识图主路径：工具回传的截图放在 `tool_result.content[]` 里，须**原样进 IR**（无损）——
    /// TZ `ToolResult.result` 装不下图那道降级取舍归出栈收口（`kernel::downgrade`）管，不在入口重构会话。
    /// 改前这些图走 `other =>` 分支被丢弃，模型收不到图。
    #[test]
    fn tool_result_inner_image_is_kept_losslessly() {
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "claude-x",
            "max_tokens": 16,
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "call_1", "name": "screenshot", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call_1", "content": [
                        {"type": "text", "text": "截图如下"},
                        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}
                    ]}
                ]}
            ]
        }))
        .expect("parse");
        let (ir, lossy) = to_ir_with_lossy(req).expect("to_ir");
        let tr = ir
            .input
            .iter()
            .find_map(|i| match i {
                IrInputItem::ToolResult { content, .. } => Some(content),
                _ => None,
            })
            .expect("应有 ToolResult 项");
        assert_eq!(
            tr[0],
            IrContentPart::Text {
                text: "截图如下".into()
            },
            "文本恒占首片"
        );
        assert_eq!(
            tr[1],
            IrContentPart::ImageBase64 {
                mime: "image/png".into(),
                data: "AAAA".into(),
                detail: None,
            },
            "图像原样留在 tool_result 内（IR 无损）"
        );
        assert!(
            !lossy
                .iter()
                .any(|m| m.kind == IngressLossyKind::NonTextBlock),
            "图像不再被当作「非文本块」丢弃"
        );
    }

    /// URL 图像仍走远端引用分片（与内联字节分家，出栈落 TZ `File::Url`）。
    #[test]
    fn url_image_stays_remote_reference() {
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "claude-x",
            "max_tokens": 16,
            "messages": [{"role": "user", "content": [
                {"type": "image", "source": {"type": "url", "url": "https://example.com/a.png"}}
            ]}]
        }))
        .expect("parse");
        let ir = to_ir(req).expect("URL 图像");
        let IrInputItem::Message { content, .. } = &ir.input[0] else {
            panic!("首项应是消息");
        };
        assert_eq!(
            content[0],
            IrContentPart::ImageUrl {
                url: "https://example.com/a.png".into(),
                detail: None,
            }
        );
    }

    #[test]
    fn response_synthesis_to_anthropic_blocks() {
        let ir = IrResponse {
            id: "msg_1".into(),
            served_by: None,
            served_model: None,
            output: vec![
                IrOutputItem::Message {
                    role: Role::Assistant,
                    content: vec![IrContentPart::Text {
                        text: "hello".into(),
                    }],
                },
                IrOutputItem::ToolCall {
                    id: "tu_9".into(),
                    name: "calc".into(),
                    arguments: json!({"x": 1}),
                },
            ],
            usage: IrUsage {
                input_tokens: 10,
                output_tokens: 5,
                reasoning_tokens: 0,
                cached_tokens: 4,
                cache_write_tokens: 3,
            },
            finish_reason: FinishReason::ToolCalls,
        };
        let resp = from_ir_response(ir, Some("claude-opus-4-1".into()));
        assert_eq!(resp.kind, "message");
        assert_eq!(resp.role, "assistant");
        assert_eq!(
            resp.stop_reason.as_deref(),
            Some("tool_use"),
            "ToolCalls → tool_use"
        );
        assert_eq!(resp.content.len(), 2);
        assert!(matches!(&resp.content[0], ContentBlock::Text { text, .. } if text == "hello"));
        match &resp.content[1] {
            ContentBlock::ToolUse {
                id, name, input, ..
            } => {
                assert_eq!(id, "tu_9");
                assert_eq!(name, "calc");
                assert_eq!(
                    input,
                    &json!({"x": 1}),
                    "IR ToolCall.arguments → tool_use.input 对象"
                );
            }
            other => panic!("期望 ToolUse，得到 {other:?}"),
        }
        assert_eq!(resp.usage.cache_read_input_tokens, Some(4));
        assert_eq!(resp.usage.cache_creation_input_tokens, Some(3));
        assert_eq!(resp.usage.input_tokens, 3);
    }

    #[test]
    fn stream_synth_switches_thinking_to_text_blocks() {
        // 同一 chunk 内 reasoning→text：应合上 thinking 块（index 0）再开 text 块（index 1）。
        let mut synth = AnthropicStreamSynth::new("claude-x".into(), 0);
        let chunk = IrStreamChunk {
            id: "msg".into(),
            delta: vec![
                IrDelta::Reasoning {
                    text: "ponder".into(),
                },
                IrDelta::Text {
                    text: "answer".into(),
                },
            ],
            finish_reason: None,
            usage: None,
        };
        let names: Vec<_> = synth.next(&chunk).iter().filter_map(|f| f.event).collect();
        assert_eq!(
            names,
            vec![
                "message_start",
                "content_block_start", // thinking (index 0)
                "content_block_delta",
                "content_block_stop",  // 合上 thinking
                "content_block_start", // text (index 1)
                "content_block_delta",
            ],
            "reasoning→text 须切块（thinking#0 收、text#1 开）"
        );

        // 末块（仅 finish）：合上当前 text 块 + message_delta + message_stop。
        let tail = IrStreamChunk {
            id: "msg".into(),
            delta: vec![],
            finish_reason: Some(FinishReason::ToolCalls),
            usage: None,
        };
        let frames = synth.next(&tail);
        let names: Vec<_> = frames.iter().filter_map(|f| f.event).collect();
        assert_eq!(
            names,
            vec!["content_block_stop", "message_delta", "message_stop"]
        );
        // ToolCalls → Anthropic stop_reason=tool_use。
        assert!(
            frames[1].data.contains("\"stop_reason\":\"tool_use\""),
            "末块 stop_reason: {}",
            frames[1].data
        );
    }

    #[test]
    fn stream_synth_emits_thinking_signature_delta() {
        let mut synth = AnthropicStreamSynth::new("claude-x".into(), 0);
        let frames = synth.next(&IrStreamChunk {
            id: "msg".into(),
            delta: vec![
                IrDelta::Reasoning {
                    text: "think".into(),
                },
                IrDelta::ReasoningSignature {
                    signature: "sig".into(),
                },
            ],
            finish_reason: None,
            usage: None,
        });
        let names: Vec<_> = frames.iter().filter_map(|f| f.event).collect();
        assert_eq!(
            names,
            vec![
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_delta",
            ]
        );
        assert!(
            frames[3].data.contains("\"type\":\"signature_delta\""),
            "signature 必须走 signature_delta: {}",
            frames[3].data
        );
        assert!(frames[3].data.contains("\"signature\":\"sig\""));

        // 签名不能凭空重新打开一个无头 thinking block。
        synth.next(&IrStreamChunk {
            id: "msg".into(),
            delta: vec![IrDelta::Text {
                text: "answer".into(),
            }],
            finish_reason: None,
            usage: None,
        });
        let frames = synth.next(&IrStreamChunk {
            id: "msg".into(),
            delta: vec![IrDelta::ReasoningSignature {
                signature: "late".into(),
            }],
            finish_reason: None,
            usage: None,
        });
        assert!(
            frames
                .iter()
                .all(|f| f.event != Some("content_block_start")),
            "无活动 thinking 块时不得重开无头块: {frames:?}"
        );
    }

    #[test]
    fn stream_synth_emits_redacted_thinking_block() {
        let mut synth = AnthropicStreamSynth::new("claude-x".into(), 0);
        let frames = synth.next(&IrStreamChunk {
            id: "msg".into(),
            delta: vec![IrDelta::RedactedReasoning {
                data: "opaque".into(),
            }],
            finish_reason: None,
            usage: None,
        });
        let names: Vec<_> = frames.iter().filter_map(|f| f.event).collect();
        assert_eq!(
            names,
            vec!["message_start", "content_block_start", "content_block_stop"]
        );
        assert!(frames[1].data.contains("\"type\":\"redacted_thinking\""));
        assert!(frames[1].data.contains("\"data\":\"opaque\""));
    }

    #[test]
    fn stream_synth_skips_empty_text_between_tool_calls() {
        let mut synth = AnthropicStreamSynth::new("claude-x".into(), 0);
        let frames = synth.next(&IrStreamChunk {
            id: "msg".into(),
            delta: vec![
                IrDelta::ToolCall {
                    index: 0,
                    id: "a".into(),
                    name: Some("fa".into()),
                    arguments: "{}".into(),
                },
                IrDelta::Text {
                    text: String::new(),
                },
                IrDelta::ToolCall {
                    index: 0,
                    id: "a".into(),
                    name: None,
                    arguments: String::new(),
                },
            ],
            finish_reason: None,
            usage: None,
        });
        let names: Vec<_> = frames.iter().filter_map(|f| f.event).collect();
        assert_eq!(
            names,
            vec![
                "message_start",
                "content_block_start",
                "content_block_delta"
            ],
            "空 Text 不得在同一 tool block 中插入空 text block"
        );
    }

    #[test]
    fn stream_synth_message_start_carries_input_estimate() {
        // 方案 C：message_start 起步 usage 用网关侧 input 估算回显（非恒 0），便于只读 message_start 的
        // 标准 Anthropic 客户端拿到近似 input；真值仍随末 message_delta 回填修正（见
        // stream_synth_emits_final_usage_in_message_delta 行为）。
        let mut synth = AnthropicStreamSynth::new("claude-x".into(), 123);
        let chunk = IrStreamChunk {
            id: "msg".into(),
            delta: vec![IrDelta::Text { text: "hi".into() }],
            finish_reason: None,
            usage: None,
        };
        let frames = synth.next(&chunk);
        let start = frames
            .iter()
            .find(|f| f.event == Some("message_start"))
            .expect("首块应发 message_start");
        assert!(
            start.data.contains("\"input_tokens\":123"),
            "message_start 须回显 input 估算 123: {}",
            start.data
        );
        assert!(start.data.contains("\"cache_read_input_tokens\":0"));
        assert!(start.data.contains("\"cache_creation_input_tokens\":0"));
    }

    #[test]
    fn stream_synth_normalizes_cached_usage_in_message_delta() {
        let mut synth = AnthropicStreamSynth::new("claude-x".into(), 0);
        let frames = synth.next(&IrStreamChunk {
            id: "msg".into(),
            delta: vec![],
            finish_reason: Some(FinishReason::Stop),
            usage: Some(IrUsage {
                input_tokens: 20,
                output_tokens: 7,
                reasoning_tokens: 0,
                cached_tokens: 5,
                cache_write_tokens: 4,
            }),
        });
        let delta = frames
            .iter()
            .find(|frame| frame.event == Some("message_delta"))
            .expect("末块应发 message_delta");
        assert!(delta.data.contains("\"input_tokens\":11"));
        assert!(delta.data.contains("\"cache_read_input_tokens\":5"));
        assert!(delta.data.contains("\"cache_creation_input_tokens\":4"));
    }

    #[test]
    fn stream_synth_emits_tool_use_blocks() {
        // 工具调用分片：首片带 id+name+起始 arguments → tool_use 块开启 + input_json_delta；
        // 后续片仅追加 arguments（name=None）复用同块；末块合块收尾。
        let mut synth = AnthropicStreamSynth::new("claude-x".into(), 0);
        let first = IrStreamChunk {
            id: "msg".into(),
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
                "message_start",
                "content_block_start",
                "content_block_delta"
            ],
            "首片：message_start + tool_use 块开启 + input_json_delta"
        );
        assert!(
            frames[1].data.contains("\"type\":\"tool_use\""),
            "块类型 tool_use: {}",
            frames[1].data
        );
        assert!(
            frames[1].data.contains("\"id\":\"call_1\""),
            "tool_use 带 id: {}",
            frames[1].data
        );
        assert!(
            frames[1].data.contains("\"name\":\"get_weather\""),
            "tool_use 带 name: {}",
            frames[1].data
        );
        assert!(
            frames[2].data.contains("\"type\":\"input_json_delta\""),
            "增量为 input_json_delta: {}",
            frames[2].data
        );
        assert!(
            frames[2].data.contains("partial_json"),
            "input_json_delta 带 partial_json: {}",
            frames[2].data
        );

        // 后续片：name=None、复用同块 → 仅一条 input_json_delta。
        let cont = IrStreamChunk {
            id: "msg".into(),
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
            vec!["content_block_delta"],
            "后续片仅追加 input_json_delta（复用同块）"
        );

        // 末块：合上 tool_use 块 + message_delta + message_stop。
        let tail = IrStreamChunk {
            id: "msg".into(),
            delta: vec![],
            finish_reason: Some(FinishReason::ToolCalls),
            usage: None,
        };
        let names: Vec<_> = synth.next(&tail).iter().filter_map(|f| f.event).collect();
        assert_eq!(
            names,
            vec!["content_block_stop", "message_delta", "message_stop"]
        );
    }

    #[test]
    fn stream_synth_two_tool_calls_get_separate_blocks() {
        // 两个不同工具调用（index 0 / 1）须各占一个 content block（按 IR 工具序位切块）。
        let mut synth = AnthropicStreamSynth::new("claude-x".into(), 0);
        let chunk = IrStreamChunk {
            id: "msg".into(),
            delta: vec![
                IrDelta::ToolCall {
                    index: 0,
                    id: "a".into(),
                    name: Some("fa".into()),
                    arguments: "{}".into(),
                },
                IrDelta::ToolCall {
                    index: 1,
                    id: "b".into(),
                    name: Some("fb".into()),
                    arguments: "{}".into(),
                },
            ],
            finish_reason: None,
            usage: None,
        };
        let names: Vec<_> = synth.next(&chunk).iter().filter_map(|f| f.event).collect();
        assert_eq!(
            names,
            vec![
                "message_start",
                "content_block_start", // 工具 a（index 0）
                "content_block_delta",
                "content_block_stop",  // 合上 a
                "content_block_start", // 工具 b（index 1）
                "content_block_delta",
            ],
            "两个工具调用各占一个 content block"
        );
    }
}
