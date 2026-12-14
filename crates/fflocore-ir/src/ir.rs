//! `ir` —— L1 中立 IR 核心 typed-enum 建模（system-design §2.2）。
//!
//! 设计原则（§2.1）：OpenAI 兼容为规范线；hub-and-spoke（4 协议 ↔ IR ↔ OpenAI 兼容，O(M+N)）；
//! **typed enum 全建模**——input / typed output / reasoning / tool / 多模态 / provider 扩展全部 serde
//! typed enum，拒绝 `serde_json::Value` 透传导致的字段丢失 / 类型漂移；lossy 显式标记不静默丢弃。
//!
//! IR 在途、非持久化（architecture §5.5）：此处 serde 仅供内部往返 / 调试 / 测试；各 wire 协议的解析与
//! 合成由 `convert/` 各模块负责（P1.2b–d）。序列项内部偏好内部标签 `#[serde(tag = "type")]` 以便可读、
//! 与 TensorZero `InputMessageContent` 的 `tag="type"` 习惯一致。

use fflocore_types::ProviderId;
use serde::{Deserialize, Serialize};
use serde_json::Value;

// ───────────────────────── 请求侧 IR ─────────────────────────

/// 归一化请求 IR（§2.2 请求侧）。4 入口协议在边缘归一化进此结构，再降级出栈到 L4（TZ `Input`）。
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct IrRequest {
    /// 入口请求的 model 字段（L3 可改写）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_hint: Option<String>,
    /// 系统指令（Chat `system` message / Responses `instructions` / Anthropic 顶层 `system` 归一化于此）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// 归一化输入序列（Chat `messages` / Responses `input` 归一化于此）。
    #[serde(default)]
    pub input: Vec<IrInputItem>,
    /// 工具定义（function calling）。
    #[serde(default)]
    pub tools: Vec<IrTool>,
    /// 工具选择策略。
    #[serde(default)]
    pub tool_choice: ToolChoice,
    /// 响应格式（text / json_object / json_schema 结构化输出）。
    #[serde(default)]
    pub response_format: ResponseFormat,
    /// 采样参数（temperature / top_p / max_tokens / stop…）。
    #[serde(default)]
    pub sampling: SamplingParams,
    /// 是否流式（SSE）。
    #[serde(default)]
    pub stream: bool,
    /// Responses 有状态会话锚点（§2.3）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_response_id: Option<String>,
    /// provider 私有特性扩展节点 + lossy 标记（§2.5）。
    #[serde(default)]
    pub extensions: Vec<IrExtNode>,
}

/// 输入序列项（§2.2）。内部标签 `type`：message / reasoning / tool_call / tool_result。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IrInputItem {
    /// 一条消息（角色 + 多模态内容分片）。
    Message {
        role: Role,
        content: Vec<IrContentPart>,
    },
    /// reasoning 作 IR 一等节点（§2.4 跨轮回传策略核心；历史轮回传时过策略表 keep/strip）。
    Reasoning(IrReasoningNode),
    /// 模型发起的工具调用（回传历史时出现在 input 中）。
    ToolCall {
        id: String,
        name: String,
        arguments: Value,
    },
    /// 工具结果回填（OpenAI `role=tool` / Responses `function_call_output` 归一化于此）。
    ToolResult {
        call_id: String,
        content: Vec<IrContentPart>,
    },
}

/// 消息角色（§2.2）。Gemini 的 `model` 角色归一化为 `Assistant`（§2.5）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

/// 内容分片（§2.2 多模态）。内部标签 `kind`。大对象（音/文件）按引用，避免 IR 内联巨型 base64；
/// **图像内联 base64 例外**——四协议客户端（OpenAI `data:` URI / Anthropic `source.base64` /
/// Gemini `inlineData`）识图请求普遍内联图片字节，故建 [`IrContentPart::ImageBase64`] 一等承载，
/// 出栈直落 TZ `File::Base64`（详见该变体文档）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IrContentPart {
    Text {
        text: String,
    },
    ImageUrl {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    /// 内联 base64 图像（客户端把图片字节直接内联在请求里，**非**对象存储引用）。
    ///
    /// 与 [`IrContentPart::ImageBytes`]（S3 引用，P1.6 卸载，仍未实装）互补：本变体是识图请求的
    /// **实际主流形态**，出栈映射 TensorZero `File::Base64`（其 `LazyFile::Base64` 不触网、不写盘，
    /// 由各 provider 自行重编码——OpenAI 系回 `data:` URI、Anthropic 回 `source.base64`）。
    ImageBase64 {
        /// MIME 类型（如 `image/png`）。**空串 = 客户端未给**，出栈时省略、由 TZ 按魔数嗅探。
        mime: String,
        /// **不含 `data:` 前缀**的纯 base64 载荷（TZ `Base64File` 契约：带前缀直接构造失败）。
        data: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    ImageBytes {
        mime: String,
        data_ref: BlobRef,
    },
    Audio {
        mime: String,
        data_ref: BlobRef,
    },
    File {
        mime: String,
        data_ref: BlobRef,
    },
}

impl IrContentPart {
    /// OpenAI 系线协议的 `image_url.url` → 图像分片：`data:<mime>;base64,<载荷>` 归一化为
    /// [`IrContentPart::ImageBase64`]（剥掉 `data:` 前缀——TZ `Base64File` 拒收带前缀的 data），
    /// 其余（`https://…`）保持 [`IrContentPart::ImageUrl`] 远端引用语义。
    ///
    /// 为什么必须在入栈就分家：出栈时 `ImageUrl` 落 TZ `File::Url`，TZ 会**发 HTTP GET 去取**——
    /// 把 `data:` URI 当远端 URL 交出去必然取不到，上游整个推理失败（识图 502 的根因）。
    ///
    /// 非 base64 的 data URI（`data:text/plain,hi` 等百分号编码形态）不在图像路径出现，按远端 URL
    /// 原样透传（行为与本函数引入前一致）。
    pub fn from_image_url(url: String, detail: Option<String>) -> Self {
        match parse_base64_data_url(&url) {
            Some((mime, data)) => Self::ImageBase64 {
                mime: mime.to_string(),
                data: data.to_string(),
                detail,
            },
            None => Self::ImageUrl { url, detail },
        }
    }
}

/// 解析 `data:[<mime>][;<参数>…];base64,<载荷>` → `(mime, 载荷)`；非 base64 data URI / 非 data URI → `None`。
/// mime 缺省（`data:;base64,…`）返回空串——出栈时省略 `mime_type`，由 TZ 按魔数嗅探。
fn parse_base64_data_url(url: &str) -> Option<(&str, &str)> {
    // URL scheme 大小写不敏感（RFC 3986 §3.1）。
    let rest = url
        .get(..5)
        .filter(|p| p.eq_ignore_ascii_case("data:"))
        .and_then(|_| url.get(5..))?;
    let (meta, data) = rest.split_once(',')?;
    // `;base64` 必须是最后一个参数（RFC 2397）；参数名大小写不敏感。
    let (params, last) = meta.rsplit_once(';')?;
    if !last.eq_ignore_ascii_case("base64") {
        return None;
    }
    // 余下参数（charset 等）与 provider 无关，丢弃；mime 是第一段。
    let mime = params.split(';').next().unwrap_or_default().trim();
    Some((mime, data))
}

/// 大对象引用（按引用卸载 S3/对象存储，L6 §7.5）。P1 仅建模、不实装卸载。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobRef {
    /// 对象存储引用（如 `s3://bucket/key`）。
    pub uri: String,
}

/// [`IrReasoningNode::origin_provider`] 的「不限 provider」哨兵：出栈时映射为 TZ
/// `Thought.provider_type = None`——TZ 语义「无 provider_type 的 Thought 对所有 provider 通用」，
/// 不被模型层的 provider 过滤丢弃（`tensorzero-core` model.rs `filter_thought_blocks`）。
///
/// 用于「wire 无 origin 信息、目标上游却**要求**回传 reasoning」的场景：OpenAI chat 线的
/// `reasoning_content` 入栈只能标 `unknown`（convert/openai_chat.rs），而 `unknown` 不匹配任何真实
/// provider ⇒ 客户端明明回传了 CoT 也会被 TZ 丢净。详见 [`crate::reasoning::ensure_tool_call_thinking`]。
pub const ORIGIN_ANY: &str = "any";

/// reasoning 一等节点（§2.2 / §2.4 Critical 风险核心建模）。
///
/// 跨轮回传时按 §2.4 per-provider 策略表（P1.4）决定 keep / strip；`origin_provider` 决定走哪条策略。
/// 三种载体并存：明文（DeepSeek-thinking）、加密（o 系列）、带签名（Anthropic thinking）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IrReasoningNode {
    /// 明文 reasoning（DeepSeek-thinking 类）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// 加密 reasoning（OpenAI o 系列 `encrypted_reasoning`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encrypted: Option<String>,
    /// Anthropic thinking `signature`（回传需携带，§2.4 `KeepWithSignature`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    /// 这段 reasoning 的来源 provider（决定回传策略）。
    pub origin_provider: ProviderId,
    /// 是否已被 strip（回退为字节级安全；§2.4 默认关）。
    #[serde(default)]
    pub redacted: bool,
}

/// 工具定义（function calling）。`parameters` = JSON Schema。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IrTool {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub parameters: Value,
    /// 客户端显式 opt-in 的严格 schema 校验（官方语义：校验是 opt-in，`strict:true` 才保证）。
    /// 默认 false=宽容；出栈原样透传给 TZ/上游，由支持方执行（修复报告 P1.3）。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub strict: bool,
}

/// 工具选择策略（§2.2）。默认 `Auto`。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolChoice {
    #[default]
    Auto,
    None,
    Required,
    /// 强制调用指定工具。
    Named(String),
}

/// 响应格式（§2.2 结构化输出）。内部标签 `type`。默认 `Text`。
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResponseFormat {
    #[default]
    Text,
    JsonObject,
    JsonSchema {
        schema: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        strict: Option<bool>,
    },
}

/// 采样参数（§2.2）。缺省全空（不覆盖 provider 默认）。
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SamplingParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stop: Vec<String>,
}

// ─────────────────── 入站结构界限（审计 FINDING-19 / DoS 防护，B7）───────────────────

/// 归一化请求的结构上限（防 DoS）：单恶意 body 即便通过网关 body-size 闸，也不应在下游
/// （kernel / 计量 / 出栈合成）触发无界 `Vec`/字符串处理。
///
/// **与网关 body-size 闸的分工**：body-size（`FFLOCORE_MAX_REQUEST_BYTES`，默认 2 MiB）是「前门字节闸」，
/// 反序列化前挡巨型 body；本结构是「反序列化后的结构不变量」——按消息数/分片数/工具数/累计文本字节有界。
/// 二者互补：body 闸挡总字节，结构界限挡「字节不大但结构退化」（如 2 MiB 内塞数万个 `{"type":"text","text":"x"}`
/// 微分片 → 下游逐分片处理放大），后者 body 闸单独挡不住；运维为视觉/长上下文调大 body 闸后，结构界限仍兜底。
///
/// 默认值取舍：**对任何正常请求都不触发**（真实多模态消息至多数十分片、agent 至多数百工具），但**会拒退化结构**
/// （单条消息上万分片 / 数千工具——只见于滥用，且正是要拒的 DoS 形态）。故并非「2 MiB 下纯无操作」，而是
/// 「正常流量零影响、退化结构即拒」。任一维度 `0` = 该维不设限。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IrLimits {
    /// 输入序列（messages / input items）最大条数。
    pub max_input_items: usize,
    /// 单条消息 / 工具结果的内容分片（content parts）最大数。
    pub max_content_parts: usize,
    /// 工具定义最大数。
    pub max_tools: usize,
    /// 累计文本字节上限（instructions + 所有 `Text` 分片）。挡「少条目但单条巨文本」。
    pub max_total_text_bytes: usize,
}

impl Default for IrLimits {
    fn default() -> Self {
        Self {
            max_input_items: 100_000,
            max_content_parts: 10_000,
            max_tools: 4_096,
            max_total_text_bytes: 64 * 1024 * 1024, // 64 MiB
        }
    }
}

/// [`IrRequest::check_limits`] 超限原因。**刻意不含任何客户端内容**——错误串可能进日志 / 回客户端，
/// 仅报「哪个维度 + 实测值 vs 上限」（守凭证/隐私红线，与 [`crate`] 出栈脱敏一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IrLimitExceeded {
    /// 输入条数超限。
    InputItems { count: usize, max: usize },
    /// 单条消息内容分片数超限。
    ContentParts { count: usize, max: usize },
    /// 工具定义数超限。
    Tools { count: usize, max: usize },
    /// 累计文本字节超限。
    TotalTextBytes { bytes: usize, max: usize },
}

impl std::fmt::Display for IrLimitExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IrLimitExceeded::InputItems { count, max } => {
                write!(f, "输入消息条数 {count} 超过上限 {max}")
            }
            IrLimitExceeded::ContentParts { count, max } => {
                write!(f, "单条消息内容分片数 {count} 超过上限 {max}")
            }
            IrLimitExceeded::Tools { count, max } => {
                write!(f, "工具定义数 {count} 超过上限 {max}")
            }
            IrLimitExceeded::TotalTextBytes { bytes, max } => {
                write!(f, "累计文本字节 {bytes} 超过上限 {max}")
            }
        }
    }
}

impl std::error::Error for IrLimitExceeded {}

impl IrRequest {
    /// 反序列化后的结构界限校验（审计 FINDING-19 / B7）：单遍扫描，遇第一处超限即 fail-fast。
    /// 在网关 handler 内 `to_ir` 之后、鉴权 / 推理之前调用，把界限收拢到归一化 IR 这一处统一执法
    /// （4 入口协议共用）；下游 `KernelRequest` 由本结构构造，故 IR 有界即 kernel 有界。
    pub fn check_limits(&self, limits: &IrLimits) -> Result<(), IrLimitExceeded> {
        if limits.max_input_items != 0 && self.input.len() > limits.max_input_items {
            return Err(IrLimitExceeded::InputItems {
                count: self.input.len(),
                max: limits.max_input_items,
            });
        }
        if limits.max_tools != 0 && self.tools.len() > limits.max_tools {
            return Err(IrLimitExceeded::Tools {
                count: self.tools.len(),
                max: limits.max_tools,
            });
        }
        let mut total_text: usize = 0;
        let check_text = |total: usize| -> Result<(), IrLimitExceeded> {
            if limits.max_total_text_bytes != 0 && total > limits.max_total_text_bytes {
                Err(IrLimitExceeded::TotalTextBytes {
                    bytes: total,
                    max: limits.max_total_text_bytes,
                })
            } else {
                Ok(())
            }
        };
        if let Some(ins) = &self.instructions {
            total_text = total_text.saturating_add(ins.len());
            check_text(total_text)?; // instructions 单独可能超限（无 Text 分片时）
        }
        for item in &self.input {
            let content = match item {
                IrInputItem::Message { content, .. } | IrInputItem::ToolResult { content, .. } => {
                    content
                }
                _ => continue,
            };
            if limits.max_content_parts != 0 && content.len() > limits.max_content_parts {
                return Err(IrLimitExceeded::ContentParts {
                    count: content.len(),
                    max: limits.max_content_parts,
                });
            }
            for p in content {
                if let IrContentPart::Text { text } = p {
                    total_text = total_text.saturating_add(text.len());
                    check_text(total_text)?;
                }
            }
        }
        Ok(())
    }
}

// ───────────────────────── 响应侧 IR ─────────────────────────

/// 归一化响应 IR（§2.2 响应侧）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IrResponse {
    /// 响应 id（Responses 有状态会话需要）。
    pub id: String,
    /// typed output items。
    #[serde(default)]
    pub output: Vec<IrOutputItem>,
    pub usage: IrUsage,
    pub finish_reason: FinishReason,
    /// 经 L4 fallback 后**实际服务**的 provider（P2b.1 四维归因）。`None` = 未知：TZ 公共响应
    /// 未暴露 serving provider（spike 证实），仅 best-effort 取自 reasoning 块 origin_provider。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub served_by: Option<ProviderId>,
    /// 上游**响应自称**的模型名（原样，未做任何改写或归一）。`None` = 拿不到（TZ 未回原始响应、
    /// 该 provider 的响应无 `model` 字段、或响应体不是 JSON）。
    ///
    /// 与 `served_by` 的分工：那个是「我们发给了谁」（配置事实，可能为 `None`），这个是「上游说它是谁」
    /// （对方的事实）。两者都不是「我们请求了谁」——请求侧名字见调用方持有的 requested/upstream_model。
    /// 中转站静默换模型（按贵模型计费、用便宜模型作答）只有靠本字段才可见。
    ///
    /// **不参与任何 wire 合成**：各协议出站转换器逐字段构造响应，不改写客户端可见的 `model`（客户端
    /// 看到的仍是它请求的入口别名）。本字段只供控制面观测与账本审计。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub served_model: Option<String>,
}

/// 输出序列项（§2.2）。内部标签 `type`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IrOutputItem {
    Message {
        role: Role,
        content: Vec<IrContentPart>,
    },
    Reasoning(IrReasoningNode),
    ToolCall {
        id: String,
        name: String,
        arguments: Value,
    },
}

/// 用量（§2.2）。reasoning / cached 单列（计费 / 留存档位都要分）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct IrUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub cached_tokens: u64,
    /// prompt-cache 写入 token（Anthropic / AWS Bedrock / GCP Vertex Anthropic 的 cache creation；
    /// DeepSeek-native 把 cache miss 也塞进此槽，计费侧按"非正写入价回退 input"消歧，见 `fflocore_metering::cost`）。
    pub cache_write_tokens: u64,
}

/// 结束原因（§2.2）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    Stop,
    Length,
    ToolCalls,
    ContentFilter,
}

// ───────────────────────── 流式响应 IR（§2.2 流式 / P1.5b） ─────────────────────────

/// 流式增量块（§2.2 流式）：一个上游 chunk 上栈为一个 IR chunk。可含 0+ 个增量（文本 / reasoning），
/// 末块带 `finish_reason`、必要时带 `usage`。各入口出口把 IR chunk 流合成回各自协议的 SSE 帧。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IrStreamChunk {
    /// 响应 id（同一流内稳定，取自上游 inference id）。
    pub id: String,
    /// 本块的增量序列（可空：如仅携带 finish/usage 的收尾块）。
    #[serde(default)]
    pub delta: Vec<IrDelta>,
    /// 收尾原因（仅末块带）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<FinishReason>,
    /// 用量（通常仅末块带）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<IrUsage>,
}

/// 流式增量种类（§2.2）。内部标签 `kind`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IrDelta {
    /// 正文文本增量。
    Text { text: String },
    /// reasoning 文本增量（明文思维链类）。
    Reasoning { text: String },
    /// reasoning 签名增量（Anthropic thinking block 的 `signature_delta`）。
    ReasoningSignature { signature: String },
    /// 已脱敏 reasoning 完整块（Anthropic `redacted_thinking` 的 `data`）。
    RedactedReasoning { data: String },
    /// 工具调用流式增量（P1.5c）。上游按片段流式吐出：首片带 `name`（+ 稳定 `id`），后续片仅追加
    /// `arguments` 片段（客户端拼接为完整 JSON 串）。`index` = 该工具调用在输出中的序位，由内核流式
    /// 阶段按 `id` 赋稳定序号（供 OpenAI `tool_calls[].index` 等定位多路并行调用；单调用恒 0）。
    ToolCall {
        index: u32,
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default)]
        arguments: String,
    },
}

// ──────────────────── provider 扩展节点 + lossy ────────────────────

/// provider 私有特性扩展种类（§2.2 / §2.5）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtKind {
    /// Anthropic prompt caching（`cache_control`）。
    CacheControl,
    /// Gemini / 部分 thinking 模型（`thinking_budget`）。
    ThinkingBudget,
    /// OpenAI Responses `reasoning.effort`（payload `{"effort":"<minimal|low|medium|high|…>"}`）。
    /// 出栈降级为 TZ 原生 `chat_completion.reasoning_effort`（跨协议参数，与 [`ExtKind::ThinkingBudget`]
    /// 同款「原生参数载体」路径；绝不走 Raw 的无作用域 extra_body——那会把 Responses 专属形状注入
    /// 非 OpenAI 上游，#481 同族 400→502）。
    ReasoningEffort,
    /// OpenAI o 系列加密 reasoning。
    EncryptedReasoning,
    /// 兜底：原样保留的未知特性。
    Raw,
}

impl ExtKind {
    /// 有界 `&'static str`（snake_case，对齐 serde 重命名）：供 lossy 指标 `node` 标签。
    pub fn as_str(self) -> &'static str {
        match self {
            ExtKind::CacheControl => "cache_control",
            ExtKind::ThinkingBudget => "thinking_budget",
            ExtKind::ReasoningEffort => "reasoning_effort",
            ExtKind::EncryptedReasoning => "encrypted_reasoning",
            ExtKind::Raw => "raw",
        }
    }
}

/// provider 扩展节点（§2.2）。`payload` 保留原始特性数据，出栈时按目标能力透传或标 lossy。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IrExtNode {
    pub kind: ExtKind,
    pub payload: Value,
}

/// lossy 标记（§2.1 / §2.5）：IR 往返中无法无损表达的 provider 特性，显式挂标，**不静默丢弃**。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LossyMark {
    pub node: ExtKind,
    pub reason: LossyReason,
    pub detail: String,
}

/// lossy 原因（§2.2）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LossyReason {
    /// 目标完全不支持该特性。
    Unsupported,
    /// 降级表达（部分语义损失）。
    Downgraded,
    /// 直接丢弃。
    Dropped,
}

impl LossyReason {
    /// 有界 `&'static str`（snake_case，对齐 serde 重命名）：供 lossy 指标 `reason` 标签。
    pub fn as_str(self) -> &'static str {
        match self {
            LossyReason::Unsupported => "unsupported",
            LossyReason::Downgraded => "downgraded",
            LossyReason::Dropped => "dropped",
        }
    }
}

/// 入栈（ingress）协议归一化有损标记（P2.1）：与出栈 [`LossyMark`] **对偶**。入口适配（4 协议 → IR）
/// 丢弃/降级未知或不可表达的内容时挂标——**绝不静默丢**（grok 倒退风险②）。`kind` 维度独立于出栈
/// [`ExtKind`]（入栈 drop 站点 ≠ provider 扩展），`reason` 复用 [`LossyReason`]。
///
/// 收集纯数据（不发射；同出栈 `LossyMark` 在 downgrade 纯收集）；网关在入口处发计数器
/// `fflocore_ingress_lossy_total{kind,reason}`，逐站点详情仍由 convert 层 `tracing::warn!` 就地记录。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngressLossyMark {
    pub kind: IngressLossyKind,
    pub reason: LossyReason,
}

/// 入栈有损种类（§2.5）。当前唯一来源 = anthropic 入口（CC 互通降级面）。有界 `&'static str`
/// 供指标 `kind` 标签（基数受控，绝不含 block_type/租户等高基数维——那些归 warn 日志）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IngressLossyKind {
    /// 未知 `type` 内容块（消息层 / tool_result 内层）。
    UnknownBlock,
    /// `tool_reference` 块（延迟加载工具）→ 文本标记降级。
    ToolReference,
    /// Anthropic 服务端工具剥离（非 Anthropic 上游无法执行，缺口④）。
    ServerTool,
    /// mid-conversation `role:system` 折叠为 user+`<system-reminder>`（P1.1）。
    SystemMessage,
    /// 非文本已知块（image/tool_use 等，tool_result/system 折叠取文本策略时跳过）。
    NonTextBlock,
}

impl IngressLossyKind {
    /// 有界 `&'static str`（snake_case，对齐 serde 重命名）：供入栈 lossy 指标 `kind` 标签。
    pub fn as_str(self) -> &'static str {
        match self {
            IngressLossyKind::UnknownBlock => "unknown_block",
            IngressLossyKind::ToolReference => "tool_reference",
            IngressLossyKind::ServerTool => "server_tool",
            IngressLossyKind::SystemMessage => "system_message",
            IngressLossyKind::NonTextBlock => "non_text_block",
        }
    }
}

#[cfg(test)]
mod tests {
    //! IR 是协议枢纽，typed-enum 的 serde 表示必须稳定可往返——这是「IR 建模边界错则全链路返工」
    //! （task-list P1.2 风险）的第一道防线。覆盖：完整请求/响应往返、reasoning 一等节点内部标签、
    //! 多模态 `kind` 标签 + BlobRef、snake_case 重命名、None 字段省略、默认值规范态。
    use super::*;
    use serde_json::json;

    /// 序列化 → 反序列化 → 逐字段相等。
    fn roundtrip<T>(v: &T)
    where
        T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let s = serde_json::to_string(v).expect("序列化");
        let back: T = serde_json::from_str(&s).expect("反序列化");
        assert_eq!(v, &back, "IR 往返不一致: {s}");
    }

    fn sample_request() -> IrRequest {
        IrRequest {
            model_hint: Some("gpt-4o".into()),
            instructions: Some("you are helpful".into()),
            input: vec![
                IrInputItem::Message {
                    role: Role::User,
                    content: vec![IrContentPart::Text {
                        text: "ping".into(),
                    }],
                },
                IrInputItem::ToolResult {
                    call_id: "call_1".into(),
                    content: vec![IrContentPart::Text { text: "42".into() }],
                },
            ],
            tools: vec![IrTool {
                name: "calc".into(),
                description: Some("calculator".into()),
                parameters: json!({"type": "object"}),
                strict: false,
            }],
            tool_choice: ToolChoice::Required,
            response_format: ResponseFormat::JsonSchema {
                schema: json!({"type": "object"}),
                strict: Some(true),
            },
            sampling: SamplingParams {
                temperature: Some(0.7),
                max_tokens: Some(256),
                ..Default::default()
            },
            stream: true,
            previous_response_id: Some("resp_123".into()),
            extensions: vec![IrExtNode {
                kind: ExtKind::CacheControl,
                payload: json!({"ttl": 300}),
            }],
        }
    }

    #[test]
    fn ir_request_roundtrips() {
        roundtrip(&sample_request());
    }

    #[test]
    fn ir_request_default_is_canonical() {
        let d = IrRequest::default();
        assert_eq!(d.tool_choice, ToolChoice::Auto, "默认工具选择 = Auto");
        assert_eq!(
            d.response_format,
            ResponseFormat::Text,
            "默认响应格式 = Text"
        );
        assert!(!d.stream);
        assert!(d.input.is_empty());
        roundtrip(&d);
    }

    #[test]
    fn reasoning_node_is_first_class_tagged_item() {
        let item = IrInputItem::Reasoning(IrReasoningNode {
            text: Some("let me think".into()),
            encrypted: None,
            signature: None,
            origin_provider: ProviderId("deepseek".into()),
            redacted: false,
        });
        let v = serde_json::to_value(&item).expect("ser");
        assert_eq!(v["type"], "reasoning", "reasoning 须是内部标签一等节点");
        assert_eq!(
            v["origin_provider"], "deepseek",
            "ProviderId 透明序列化为裸串"
        );
        assert_eq!(v["text"], "let me think");
        assert!(v.get("encrypted").is_none(), "None 字段应省略");
        roundtrip(&item);
    }

    #[test]
    fn content_part_uses_kind_tag_and_blobref() {
        let part = IrContentPart::ImageBytes {
            mime: "image/png".into(),
            data_ref: BlobRef {
                uri: "s3://b/k".into(),
            },
        };
        let v = serde_json::to_value(&part).expect("ser");
        assert_eq!(v["kind"], "image_bytes", "多模态分片用 kind 内部标签");
        assert_eq!(v["data_ref"]["uri"], "s3://b/k", "大对象按 BlobRef 引用");
        roundtrip(&part);
    }

    /// `image_url.url` 分家：`data:` URI → 内联字节分片（剥前缀）；`https://` → 远端 URL 分片。
    /// 混为一谈会让出栈把 data URI 交给 TZ 去 GET（识图 502 的根因）。
    #[test]
    fn image_url_splits_data_uri_from_remote_url() {
        assert_eq!(
            IrContentPart::from_image_url("data:image/png;base64,QUJD".into(), Some("low".into())),
            IrContentPart::ImageBase64 {
                mime: "image/png".into(),
                data: "QUJD".into(),
                detail: Some("low".into()),
            },
            "data URI → 内联字节分片，且剥掉 `data:` 前缀"
        );
        assert_eq!(
            IrContentPart::from_image_url("https://example.com/a.png".into(), None),
            IrContentPart::ImageUrl {
                url: "https://example.com/a.png".into(),
                detail: None,
            },
            "远端 URL 保持 ImageUrl"
        );
    }

    /// data URI 解析边角：scheme / `;base64` 大小写不敏感、多余参数（charset）丢弃、
    /// 缺 mediatype 留空串（出栈交 TZ 嗅探）、非 base64 的 data URI 不认（按远端 URL 原样透传）。
    #[test]
    fn data_uri_parsing_edge_cases() {
        assert_eq!(
            parse_base64_data_url("DATA:image/jpeg;BASE64,QQ=="),
            Some(("image/jpeg", "QQ==")),
            "scheme 与参数名大小写不敏感"
        );
        assert_eq!(
            parse_base64_data_url("data:image/webp;charset=utf-8;base64,QQ=="),
            Some(("image/webp", "QQ==")),
            "mime 取第一段，其余参数丢弃"
        );
        assert_eq!(
            parse_base64_data_url("data:;base64,QQ=="),
            Some(("", "QQ==")),
            "缺 mediatype → 空串（出栈省略 mime_type，交 TZ 嗅探）"
        );
        assert_eq!(
            parse_base64_data_url("data:text/plain,hello"),
            None,
            "非 base64 的 data URI 不认"
        );
        assert_eq!(parse_base64_data_url("https://example.com/a.png"), None);
        assert_eq!(parse_base64_data_url("data"), None, "短于 scheme 不 panic");
    }

    #[test]
    fn image_base64_part_roundtrips() {
        let part = IrContentPart::ImageBase64 {
            mime: "image/png".into(),
            data: "QUJD".into(),
            detail: None,
        };
        let v = serde_json::to_value(&part).expect("ser");
        assert_eq!(v["kind"], "image_base64", "内联字节分片用 kind 内部标签");
        assert!(v.get("detail").is_none(), "None 字段应省略");
        roundtrip(&part);
    }

    #[test]
    fn ir_response_roundtrips_with_typed_output() {
        let resp = IrResponse {
            id: "resp_1".into(),
            served_by: None,
            served_model: None,
            output: vec![
                IrOutputItem::Reasoning(IrReasoningNode {
                    text: Some("reasoning".into()),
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
        let v = serde_json::to_value(&resp).expect("ser");
        assert_eq!(v["finish_reason"], "tool_calls", "snake_case 重命名");
        assert_eq!(v["output"][0]["type"], "reasoning");
        assert_eq!(v["output"][2]["type"], "tool_call");
        roundtrip(&resp);
    }

    #[test]
    fn ir_stream_chunk_roundtrips_with_kind_tagged_delta() {
        let chunk = IrStreamChunk {
            id: "resp_1".into(),
            delta: vec![
                IrDelta::Reasoning {
                    text: "think".into(),
                },
                IrDelta::ReasoningSignature {
                    signature: "sig".into(),
                },
                IrDelta::RedactedReasoning {
                    data: "opaque".into(),
                },
                IrDelta::Text {
                    text: "hello".into(),
                },
                IrDelta::ToolCall {
                    index: 0,
                    id: "call_1".into(),
                    name: Some("calc".into()),
                    arguments: "{\"x\":1}".into(),
                },
            ],
            finish_reason: Some(FinishReason::Stop),
            usage: Some(IrUsage {
                output_tokens: 2,
                ..Default::default()
            }),
        };
        let v = serde_json::to_value(&chunk).expect("ser");
        assert_eq!(v["delta"][0]["kind"], "reasoning", "增量用 kind 内部标签");
        assert_eq!(v["delta"][1]["kind"], "reasoning_signature");
        assert_eq!(v["delta"][2]["kind"], "redacted_reasoning");
        assert_eq!(v["delta"][3]["kind"], "text");
        assert_eq!(
            v["delta"][4]["kind"], "tool_call",
            "工具调用增量用 kind 内部标签"
        );
        assert_eq!(v["delta"][1]["signature"], "sig");
        assert_eq!(v["delta"][2]["data"], "opaque");
        assert_eq!(v["delta"][4]["index"], 0);
        assert_eq!(v["delta"][4]["id"], "call_1");
        assert_eq!(v["delta"][4]["name"], "calc");
        assert_eq!(v["finish_reason"], "stop");
        roundtrip(&chunk);

        // 收尾空增量块（仅 finish/usage）合法。
        let tail = IrStreamChunk {
            id: "resp_1".into(),
            delta: Vec::new(),
            finish_reason: Some(FinishReason::Length),
            usage: None,
        };
        let v = serde_json::to_value(&tail).expect("ser");
        assert!(v.get("usage").is_none(), "None usage 应省略");
        roundtrip(&tail);
    }

    #[test]
    fn lossy_mark_and_ext_kind_rename() {
        let mark = LossyMark {
            node: ExtKind::EncryptedReasoning,
            reason: LossyReason::Dropped,
            detail: "目标不支持".into(),
        };
        let v = serde_json::to_value(&mark).expect("ser");
        assert_eq!(v["node"], "encrypted_reasoning");
        assert_eq!(v["reason"], "dropped");
        roundtrip(&mark);
    }

    #[test]
    fn ext_kind_and_lossy_reason_as_str_are_snake_case() {
        assert_eq!(ExtKind::CacheControl.as_str(), "cache_control");
        assert_eq!(ExtKind::ThinkingBudget.as_str(), "thinking_budget");
        assert_eq!(ExtKind::EncryptedReasoning.as_str(), "encrypted_reasoning");
        assert_eq!(ExtKind::Raw.as_str(), "raw");
        assert_eq!(LossyReason::Unsupported.as_str(), "unsupported");
        assert_eq!(LossyReason::Downgraded.as_str(), "downgraded");
        assert_eq!(LossyReason::Dropped.as_str(), "dropped");
    }

    // ── 入站结构界限（FINDING-19 / B7）──

    fn text_msg(s: &str) -> IrInputItem {
        IrInputItem::Message {
            role: Role::User,
            content: vec![IrContentPart::Text { text: s.into() }],
        }
    }

    #[test]
    fn check_limits_default_passes_normal_request() {
        // 正常请求在默认上限下不得被拒（默认值对正常流量零影响的保证）。
        assert!(sample_request().check_limits(&IrLimits::default()).is_ok());
    }

    #[test]
    fn check_limits_rejects_excess_input_items() {
        let req = IrRequest {
            input: (0..5).map(|_| text_msg("hi")).collect(),
            ..IrRequest::default()
        };
        let limits = IrLimits {
            max_input_items: 3,
            ..IrLimits::default()
        };
        assert!(matches!(
            req.check_limits(&limits),
            Err(IrLimitExceeded::InputItems { count: 5, max: 3 })
        ));
    }

    #[test]
    fn check_limits_rejects_excess_content_parts() {
        let req = IrRequest {
            input: vec![IrInputItem::Message {
                role: Role::User,
                content: (0..10)
                    .map(|_| IrContentPart::Text { text: "x".into() })
                    .collect(),
            }],
            ..IrRequest::default()
        };
        let limits = IrLimits {
            max_content_parts: 4,
            ..IrLimits::default()
        };
        assert!(matches!(
            req.check_limits(&limits),
            Err(IrLimitExceeded::ContentParts { count: 10, max: 4 })
        ));
    }

    #[test]
    fn check_limits_rejects_excess_tools() {
        let req = IrRequest {
            tools: (0..6)
                .map(|i| IrTool {
                    name: format!("t{i}"),
                    description: None,
                    parameters: serde_json::json!({}),
                    strict: false,
                })
                .collect(),
            ..IrRequest::default()
        };
        let limits = IrLimits {
            max_tools: 2,
            ..IrLimits::default()
        };
        assert!(matches!(
            req.check_limits(&limits),
            Err(IrLimitExceeded::Tools { count: 6, max: 2 })
        ));
    }

    #[test]
    fn check_limits_rejects_oversize_total_text() {
        let req = IrRequest {
            input: vec![text_msg(&"a".repeat(100))],
            ..IrRequest::default()
        };
        let limits = IrLimits {
            max_total_text_bytes: 50,
            ..IrLimits::default()
        };
        assert!(matches!(
            req.check_limits(&limits),
            Err(IrLimitExceeded::TotalTextBytes {
                bytes: 100,
                max: 50
            })
        ));
    }

    #[test]
    fn check_limits_counts_instructions_alone() {
        // instructions 单独超限（无任何 Text 分片）也须被拒。
        let req = IrRequest {
            instructions: Some("a".repeat(100)),
            ..IrRequest::default()
        };
        let limits = IrLimits {
            max_total_text_bytes: 50,
            ..IrLimits::default()
        };
        assert!(matches!(
            req.check_limits(&limits),
            Err(IrLimitExceeded::TotalTextBytes {
                bytes: 100,
                max: 50
            })
        ));
    }

    #[test]
    fn check_limits_zero_dim_means_unlimited() {
        let req = IrRequest {
            input: (0..1000).map(|_| text_msg("hi")).collect(),
            ..IrRequest::default()
        };
        let limits = IrLimits {
            max_input_items: 0,
            max_content_parts: 0,
            max_tools: 0,
            max_total_text_bytes: 0,
        };
        assert!(req.check_limits(&limits).is_ok());
    }
}
