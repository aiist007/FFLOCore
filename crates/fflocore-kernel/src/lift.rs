//! TensorZero `InferenceResponse` → 中立 `IrResponse` 上栈（决策 A 的**响应侧对偶**：请求侧降级在
//! `downgrade.rs`，响应侧上栈在此）。
//!
//! `fflocore-ir` 全程不依赖 `tensorzero*`，故 TZ→IR 的提升**只**在本 crate 内部发生（tech-doc §1.3）：
//! 上层（L0 各协议出口 `convert::*::from_ir_response`）只见中立 `IrResponse`，不见任何 TZ 类型。
//!
//! 边界纪律：
//! - 内容块（Text / Thought / ToolCall / Unknown）→ IR typed output 项；连续文本块**保序合并**入单条
//!   assistant `Message`（遇非文本块先 flush，维持文本与 reasoning / tool_call 的相对顺序）。
//! - Json function 的 `raw` 串作单条 assistant 文本回吐（OpenAI 兼容客户端在 `content` 里取 JSON 文本）；
//!   结构化 `parsed` 的细化留 P4。
//! - `usage` / `finish_reason` 收敛为 IR 自有枚举（隔离 TZ 不稳定类型）。
//! - `Unknown` 块本期不臆造 IR 项（出栈不可逆）→ 跳过；P4 随 ProviderExt 一并无损保留。

use fflocore_ir::{
    FinishReason, IrContentPart, IrDelta, IrOutputItem, IrReasoningNode, IrResponse, IrStreamChunk,
    IrUsage, Role,
};
use fflocore_types::ProviderId;
use tensorzero_core::endpoints::inference::{InferenceResponse, InferenceResponseChunk};
use tensorzero_core::inference::types::usage::{RawResponseEntry, RawUsageEntry};
use tensorzero_core::inference::types::{
    ContentBlockChatOutput, ContentBlockChunk, FinishReason as TzFinishReason, ThoughtChunk, Usage,
};

/// 把 TZ 推理响应提升为中立 `IrResponse`。
/// `served_by` 恒 `None`：TZ 公共响应**不暴露** serving provider（spike：仅内部 InferenceMetadata
/// 有）。旧实现退而取首个 reasoning 块的 `origin_provider` 兜底——但那是**协议族标签**
/// （"openai"/"anthropic"），不是配置 provider 名（"mimo"），落账后按 `(provider,model)` 查价
/// 永远 miss、还把归因写错（账单价错）。协议族标签绝不当 provider；单 provider 模型的确定性
/// 归因由网关侧活配置 map 补（`state::single_provider_for`），完整归因待上游 TZ 暴露。
pub(crate) fn lift_response(resp: InferenceResponse) -> IrResponse {
    match resp {
        InferenceResponse::Chat(c) => {
            let output = lift_chat_content(c.content);
            IrResponse {
                id: c.inference_id.to_string(),
                served_by: None,
                served_model: vendor_model_from_raw(c.raw_response.as_deref()),
                usage: lift_usage(c.usage, c.raw_usage.as_deref()),
                finish_reason: lift_finish(c.finish_reason),
                output,
            }
        }
        InferenceResponse::Json(j) => {
            // JSON 模式：raw 串作单条 assistant 文本回吐（None = 模型无输出，罕见 → 空 output）。
            let output = match j.output.raw {
                Some(raw) => vec![IrOutputItem::Message {
                    role: Role::Assistant,
                    content: vec![IrContentPart::Text { text: raw }],
                }],
                None => Vec::new(),
            };
            IrResponse {
                id: j.inference_id.to_string(),
                served_by: None,
                served_model: vendor_model_from_raw(j.raw_response.as_deref()),
                output,
                usage: lift_usage(j.usage, j.raw_usage.as_deref()),
                finish_reason: lift_finish(j.finish_reason),
            }
        }
    }
}

/// 从 TZ 带回的**原始上游响应体**里取上游自称的模型名（`IrResponse::served_model`）。
///
/// 前提：内核必须在 `ClientInferenceParams` 里开 `include_raw_response`——默认 TZ 不带该字段
/// （`None` 是常态，本函数返回 `None`，行为与开启前一致）。
///
/// 三条刻意的取舍：
/// 1. **反序列化进单字段结构体**（`#[serde(default)] struct VendorModel { model: Option<String> }`），
///    不是 `serde_json::Value`：未知字段被 serde 跳过而不分配，避免为取一个名字把整份响应体建成
///    值树（大工具调用响应可达数百 KB）。代价仍是**扫描**一遍 JSON 串——这是本能力的固有开销，
///    与「把原始响应带回来」的成本一并计入（见 `lib.rs` 的 `include_raw_response` 注释）。
/// 2. **取第一条带 `model` 的条目**：TZ 的 `raw_response` 是数组（best-of-N / fallback 试错时多条），
///    服务最终答案的那条即「自称」。空数组 / 无该字段 / 非法 JSON → `None`（缺失诚实，不猜）。
/// 3. 名字**原样返回**，不做任何归一：归一与「算不算换模型」的判断属于消费方（网关），
///    内核保持协议盲、只做搬运（与 `upstream_model_hint` 同一分层纪律）。
fn vendor_model_from_raw(entries: Option<&[RawResponseEntry]>) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct VendorModel {
        #[serde(default)]
        model: Option<String>,
    }
    entries?
        .iter()
        .filter_map(|e| serde_json::from_str::<VendorModel>(&e.data).ok())
        .find_map(|m| m.model.filter(|s| !s.is_empty()))
}

/// 内容块序列 → IR 输出项：保序合并连续文本块为单条 assistant `Message`。
fn lift_chat_content(blocks: Vec<ContentBlockChatOutput>) -> Vec<IrOutputItem> {
    let mut output: Vec<IrOutputItem> = Vec::new();
    let mut text_buf: Vec<IrContentPart> = Vec::new();

    // 把累积的文本分片 flush 成一条 assistant Message（维持与非文本项的相对顺序）。
    fn flush(text_buf: &mut Vec<IrContentPart>, output: &mut Vec<IrOutputItem>) {
        if !text_buf.is_empty() {
            output.push(IrOutputItem::Message {
                role: Role::Assistant,
                content: std::mem::take(text_buf),
            });
        }
    }

    for block in blocks {
        match block {
            ContentBlockChatOutput::Text(t) => {
                text_buf.push(IrContentPart::Text { text: t.text });
            }
            ContentBlockChatOutput::Thought(th) => {
                flush(&mut text_buf, &mut output);
                // 加密/不透明 reasoning（OpenRouter `{format,encrypted:true}`、o 系列 encrypted reasoning 等）在 TZ
                // 存于 `extra_data`（结构化 `Value`）→ 上栈为 IR `encrypted`（串形态，匹配出栈侧 Responses
                // `encrypted_content` / Anthropic redacted data）。`redacted` 指我方 §2.4 strip（非 provider 红action），保持 false。
                output.push(IrOutputItem::Reasoning(IrReasoningNode {
                    text: th.text,
                    encrypted: th.extra_data.map(|v| v.to_string()),
                    signature: th.signature,
                    origin_provider: ProviderId(
                        th.provider_type.unwrap_or_else(|| "unknown".into()),
                    ),
                    redacted: false,
                }));
            }
            ContentBlockChatOutput::ToolCall(tc) => {
                flush(&mut text_buf, &mut output);
                // 校验后的 name/arguments 优先；无效调用回退原始 raw_*（显式回退，不静默吞）。
                let name = tc.name.unwrap_or(tc.raw_name);
                let arguments = tc.arguments.unwrap_or_else(|| {
                    serde_json::from_str(&tc.raw_arguments)
                        .unwrap_or_else(|_| serde_json::Value::String(tc.raw_arguments.clone()))
                });
                output.push(IrOutputItem::ToolCall {
                    id: tc.id,
                    name,
                    arguments,
                });
            }
            // 未知块：出栈不可逆，本期不臆造 IR 项（P4 随 ProviderExt 无损保留）。
            ContentBlockChatOutput::Unknown(_) => {}
        }
    }
    flush(&mut text_buf, &mut output);
    output
}

/// TZ `Usage` → IR `IrUsage`。cached 取 provider 缓存读命中。
///
/// `raw` = TZ 的 `raw_usage`（内核开了 `include_raw_usage`）：各 provider **已解析**的 usage JSON。
/// TZ 的归一 `Usage` 只有 input/output/cache/cost、**不单列 reasoning tokens**，故推理明细只能从这里取。
fn lift_usage(u: Usage, raw: Option<&[RawUsageEntry]>) -> IrUsage {
    IrUsage {
        input_tokens: u64::from(u.input_tokens.unwrap_or(0)),
        output_tokens: u64::from(u.output_tokens.unwrap_or(0)),
        reasoning_tokens: raw.map_or(0, reasoning_tokens_from_raw),
        cached_tokens: u64::from(u.provider_cache_read_input_tokens.unwrap_or(0)),
        cache_write_tokens: u64::from(u.provider_cache_write_input_tokens.unwrap_or(0)),
    }
}

/// 从 `raw_usage` 取推理 token 数（OpenAI 兼容族的 `completion_tokens_details.reasoning_tokens`）。
///
/// **只认这一条路径、刻意不做 provider 方言分发**：本仓上游绝大多数是 `type = "openai"`（含全部国产
/// 兼容 shim），它们都按 OpenAI 规范给这个字段；Anthropic 线压根不报推理量，Gemini 走
/// `usageMetadata.thoughtsTokenCount` 是另一套词汇——**取不到就留 0**，不为一个纯观测字段引入方言表。
/// 取不到与「上游确实没推理」在 IR 上同为 0：IR 侧 `reasoning_tokens > 0` 才出明细字段，故不会假报。
///
/// 多条目（best-of-n / failover 多次模型推理）求和——与 TZ 对 `Usage` 的聚合口径一致。
fn reasoning_tokens_from_raw(entries: &[RawUsageEntry]) -> u64 {
    entries
        .iter()
        .filter_map(|e| {
            e.data
                .get("completion_tokens_details")?
                .get("reasoning_tokens")?
                .as_u64()
        })
        .sum()
}

/// TZ `FinishReason` → IR `FinishReason`（非流式：缺省 → Stop）。
fn lift_finish(fr: Option<TzFinishReason>) -> FinishReason {
    lift_finish_opt(fr).unwrap_or(FinishReason::Stop)
}

/// TZ `FinishReason` → IR `FinishReason`（保 `Option`：流式块多数无 finish，仅末块带）。收敛 6 态 → 4 态。
fn lift_finish_opt(fr: Option<TzFinishReason>) -> Option<FinishReason> {
    fr.map(|r| match r {
        TzFinishReason::Stop | TzFinishReason::StopSequence => FinishReason::Stop,
        TzFinishReason::Length => FinishReason::Length,
        TzFinishReason::ToolCall => FinishReason::ToolCalls,
        TzFinishReason::ContentFilter => FinishReason::ContentFilter,
        // Unknown → Stop（最常见正常收尾，不臆造其它语义）。
        TzFinishReason::Unknown => FinishReason::Stop,
    })
}

// ───────────────────────── 流式块上栈（P1.5b） ─────────────────────────

/// 把 TZ 流式块提升为中立 `IrStreamChunk`（决策 A 响应侧对偶的流式形态）。调用方持有
/// reasoning 流状态，以区分 Anthropic 的普通签名与独立 `redacted_thinking` 块。
pub(crate) fn lift_chunk(
    chunk: InferenceResponseChunk,
    thought_indexer: &mut ThoughtChunkIndexer,
) -> IrStreamChunk {
    match chunk {
        InferenceResponseChunk::Chat(c) => IrStreamChunk {
            id: c.inference_id.to_string(),
            delta: c
                .content
                .into_iter()
                .flat_map(|block| lift_chunk_block(block, thought_indexer))
                .collect(),
            finish_reason: lift_finish_opt(c.finish_reason),
            usage: c.usage.map(|u| lift_usage(u, c.raw_usage.as_deref())),
        },
        InferenceResponseChunk::Json(j) => IrStreamChunk {
            id: j.inference_id.to_string(),
            // JSON 模式增量即 raw 片段（空片忽略）。
            delta: if j.raw.is_empty() {
                Vec::new()
            } else {
                vec![IrDelta::Text { text: j.raw }]
            },
            finish_reason: lift_finish_opt(j.finish_reason),
            usage: j.usage.map(|u| lift_usage(u, j.raw_usage.as_deref())),
        },
    }
}

/// 单个流式内容块 → IR 增量。工具调用按片段上栈（首片带 raw_name + 稳定 id，后续片追加 raw_arguments）；
/// `index` 暂置 0 占位，由内核流式阶段 [`ToolCallIndexer`] 按 id 赋稳定序号。未知块留 P4 → 不臆造增量。
fn lift_chunk_block(
    block: ContentBlockChunk,
    thought_indexer: &mut ThoughtChunkIndexer,
) -> Vec<IrDelta> {
    match block {
        ContentBlockChunk::Text(t) if !t.text.is_empty() => vec![IrDelta::Text { text: t.text }],
        ContentBlockChunk::Text(_) => Vec::new(),
        ContentBlockChunk::Thought(th) => thought_indexer.stamp(th),
        ContentBlockChunk::ToolCall(tc) => vec![IrDelta::ToolCall {
            index: 0,
            id: tc.id,
            // 续片的 raw_name 在 TZ 为 Some("")（OpenAI「name/id 仅首片带」约定的表示）——归一为 None,
            // 使下游 `stream_chunk` 的 first 判定（name.is_some()）只在真首片为真,续片不再重复发 id/type。
            name: tc.raw_name.filter(|n| !n.is_empty()),
            arguments: tc.raw_arguments,
        }],
        ContentBlockChunk::Unknown(_) => Vec::new(),
    }
}

/// Thought 流级归一：Anthropic 的 `signature_delta` 与 `redacted_thinking` 经 TZ 都变成
/// `ThoughtChunk { text: None, signature: Some(_) }`。普通 thinking 必先出现同 id 的 text，
/// 因而只对 Anthropic 协议把「无明文前置」的签名解释为 redacted 数据；其它 provider 的签名
/// 一律保留为普通签名（例如 OpenAI encrypted reasoning）。
#[derive(Default)]
pub(crate) struct ThoughtChunkIndexer {
    visible_thoughts: std::collections::HashSet<(String, String)>,
}

impl ThoughtChunkIndexer {
    fn stamp(&mut self, th: ThoughtChunk) -> Vec<IrDelta> {
        let provider = th.provider_type.unwrap_or_default();
        let key = (provider.clone(), th.id);
        let is_anthropic = matches!(key.0.as_str(), "anthropic" | "gcp_vertex_anthropic");
        let mut out = Vec::with_capacity(2);

        if let Some(text) = th.text {
            // 记录 text=None/signature=Some 之前的正常 thinking，即便文本增量为空；
            // 空增量本身不应让下游协议开出空内容块。
            self.visible_thoughts.insert(key.clone());
            if !text.is_empty() {
                out.push(IrDelta::Reasoning { text });
            }
        }
        if let Some(summary_text) = th.summary_text {
            // OpenAI Responses/OpenRouter 以 summary_text 携带可展示的 reasoning 摘要。
            self.visible_thoughts.insert(key.clone());
            if !summary_text.is_empty() {
                out.push(IrDelta::Reasoning { text: summary_text });
            }
        }
        if let Some(signature) = th.signature {
            if is_anthropic && !self.visible_thoughts.contains(&key) {
                out.push(IrDelta::RedactedReasoning { data: signature });
            } else {
                out.push(IrDelta::ReasoningSignature { signature });
            }
        }
        out
    }
}

/// 流式工具调用「输出序位」赋号器（P1.5c）：把每个工具调用映射到稳定 `index`，供 OpenAI
/// `tool_calls[].index` 等定位多路并行调用。**首片带稳定 `id`**（首见取下一序号、复见复用）；
/// **续片 `id` 为空串**（OpenAI 约定 id/name 仅首片带）→ 归属当前打开的调用（`current`）。
///
/// ⚠️ 历史 bug（2026-06-28 实测，见 streaming-toolcall-index-split-empty-id 记忆）：曾一律按 `id`
/// 查表，空串续片被当成「新 id」另起一号 → 首片(name)落 index 0、参数体落 index 1 → 同一调用跨
/// index 裂开，codex 类严格客户端按 index 重建即得两个残块（deepseek-v4-pro/glm 经百炼、claude
/// 经商汤皆此症；nvidia 因每片冗余带 id 碰巧躲过）。修：续片靠 `current` carry-forward。
///
/// 跨块状态**只此一处**持有（由内核流式阶段以 `scan` 驱动）；工具序位与 reasoning 语义各自独立。
#[derive(Default)]
pub(crate) struct ToolCallIndexer {
    seen: std::collections::HashMap<String, u32>,
    next: u32,
    /// 最近一个带非空 `id` 的工具调用 index；空串续片据此归属其所属调用。
    current: Option<u32>,
}

impl ToolCallIndexer {
    /// 给 chunk 内所有 `ToolCall` 增量盖上稳定 `index`（覆盖 `lift_chunk` 产出的 0 占位）。
    pub(crate) fn stamp(&mut self, mut chunk: IrStreamChunk) -> IrStreamChunk {
        for d in &mut chunk.delta {
            if let IrDelta::ToolCall { index, id, .. } = d {
                let i = if id.is_empty() {
                    // 续片：归属当前打开的调用；无 current（畸形：续片先于首片）时兜底另起一号并记为当前。
                    match self.current {
                        Some(i) => i,
                        None => {
                            let i = self.next;
                            self.next += 1;
                            self.current = Some(i);
                            i
                        }
                    }
                } else {
                    // 首片（带稳定 id）：首见取下一序号、复见复用；并记为当前打开调用。
                    let i = match self.seen.get(id) {
                        Some(i) => *i,
                        None => {
                            let i = self.next;
                            self.next += 1;
                            self.seen.insert(id.clone(), i);
                            i
                        }
                    };
                    self.current = Some(i);
                    i
                };
                *index = i;
            }
        }
        chunk
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fflocore_ir::IrDelta;
    use tensorzero_core::endpoints::inference::{
        ChatInferenceResponse, ChatInferenceResponseChunk, InferenceResponseChunk,
    };
    use tensorzero_core::inference::types::{
        ContentBlockChatOutput, ContentBlockChunk, Text, TextChunk, Thought, ThoughtChunk,
    };
    use tensorzero_core::tool::{InferenceResponseToolCall, ToolCallChunk};

    /// P2b.1-ext：TZ `provider_cache_write_input_tokens`（Anthropic/Bedrock/GCP creation、DeepSeek miss）
    /// 提升为 IR `cache_write_tokens`。流式 `lift_chunk` 复用 `lift_usage`，故此测试两路同覆盖。
    #[test]
    fn lift_usage_maps_provider_cache_write_to_cache_write_tokens() {
        let u = Usage {
            input_tokens: Some(1000),
            output_tokens: Some(50),
            provider_cache_read_input_tokens: Some(200),
            provider_cache_write_input_tokens: Some(100),
            cost: None,
        };
        let ir = lift_usage(u, None);
        assert_eq!(
            ir.cache_write_tokens, 100,
            "provider_cache_write 应提升为 cache_write_tokens"
        );
        assert_eq!(ir.cached_tokens, 200, "cache_read 仍提升为 cached_tokens");
        assert_eq!(ir.input_tokens, 1000);
        assert_eq!(ir.reasoning_tokens, 0, "无 raw_usage → 0（不臆造）");
    }

    /// 构造一条 OpenAI 形状的 `raw_usage` 条目（TZ 侧 `data` 已是解析好的 JSON，不是响应串）。
    fn raw_usage(data: serde_json::Value) -> Vec<RawUsageEntry> {
        vec![RawUsageEntry {
            model_inference_id: Default::default(),
            provider_type: "openai".to_string(),
            api_type: tensorzero_core::inference::types::usage::ApiType::ChatCompletions,
            data,
        }]
    }

    /// 构造一条 `raw_response` 条目：`data` 是**上游原始响应体字符串**（与 raw_usage 不同）。
    fn raw_response(data: &str) -> Vec<RawResponseEntry> {
        vec![RawResponseEntry {
            model_inference_id: Default::default(),
            provider_type: "openai".to_string(),
            api_type: tensorzero_core::inference::types::usage::ApiType::ChatCompletions,
            data: data.to_string(),
        }]
    }

    /// 上游自称模型名：从原始响应体里取 `model` 字段（换模型检测的唯一来源）。
    #[test]
    fn vendor_model_from_raw_reads_model_field() {
        let entries = raw_response(
            r#"{"id":"chatcmpl-1","model":"deepseek-v4-flash-0731","choices":[],"usage":{"prompt_tokens":1}}"#,
        );
        assert_eq!(
            vendor_model_from_raw(Some(&entries)).as_deref(),
            Some("deepseek-v4-flash-0731"),
            "取到的名字须**原样**返回（归一留给消费方）"
        );
    }

    /// 缺失与畸形的三种形态都返回 `None`（诚实缺失，不猜、不 panic）：
    /// ① 内核没开 `include_raw_response`（条目本身为 `None`）；② 响应体没有 `model`；③ 不是 JSON。
    #[test]
    fn vendor_model_from_raw_is_none_when_unavailable() {
        assert_eq!(vendor_model_from_raw(None), None, "未开开关 = 常态");
        assert_eq!(vendor_model_from_raw(Some(&[])), None, "空数组");
        assert_eq!(
            vendor_model_from_raw(Some(&raw_response(r#"{"id":"x","choices":[]}"#))),
            None,
            "响应体无 model 字段"
        );
        assert_eq!(
            vendor_model_from_raw(Some(&raw_response("not json at all"))),
            None,
            "非 JSON 响应体（如上游回 HTML）"
        );
        assert_eq!(
            vendor_model_from_raw(Some(&raw_response(r#"{"model":""}"#))),
            None,
            "空串等同缺失（不产出一个看似有效的空名）"
        );
    }

    /// 多条 `raw_response`（best-of-N / fallback 试错）取**第一条带 model 的**。
    #[test]
    fn vendor_model_from_raw_takes_first_entry_with_model() {
        let mut entries = raw_response(r#"{"id":"a"}"#);
        entries.extend(raw_response(r#"{"id":"b","model":"mini-max-m2"}"#));
        entries.extend(raw_response(r#"{"id":"c","model":"gpt-5.5"}"#));
        assert_eq!(
            vendor_model_from_raw(Some(&entries)).as_deref(),
            Some("mini-max-m2")
        );
    }

    /// 推理 token 明细：TZ 归一 `Usage` 不单列，只能从 `raw_usage` 取 OpenAI 系的
    /// `completion_tokens_details.reasoning_tokens`（实测商汤/NIM 的 deepseek 均按此规范给）。
    #[test]
    fn lift_usage_reads_reasoning_tokens_from_raw_usage() {
        let u = Usage {
            input_tokens: Some(5),
            output_tokens: Some(9),
            provider_cache_read_input_tokens: None,
            provider_cache_write_input_tokens: None,
            cost: None,
        };
        let raw = raw_usage(serde_json::json!({
            "prompt_tokens": 5,
            "completion_tokens": 9,
            "completion_tokens_details": {"reasoning_tokens": 8}
        }));
        let ir = lift_usage(u, Some(&raw));
        assert_eq!(ir.reasoning_tokens, 8);
        // OpenAI 语义：completion_tokens 已含 reasoning，output_tokens 取的正是它——
        // 明细是子集而非加项，故不得因补明细而改动 output（否则计费口径翻倍）。
        assert_eq!(ir.output_tokens, 9, "补明细不得改动 output_tokens");
    }

    /// 取不到该字段（Anthropic 不报 / Gemini 用另一套词汇 / 上游本就没推理）→ 留 0，不做方言分发。
    #[test]
    fn lift_usage_leaves_reasoning_zero_when_field_absent() {
        let u = Usage {
            input_tokens: Some(5),
            output_tokens: Some(4),
            provider_cache_read_input_tokens: None,
            provider_cache_write_input_tokens: None,
            cost: None,
        };
        for data in [
            serde_json::json!({"prompt_tokens": 5, "completion_tokens": 4}),
            // Gemini 词汇：刻意**不认**——不为纯观测字段引入 provider 方言表。
            serde_json::json!({"thoughtsTokenCount": 42}),
            serde_json::json!({"completion_tokens_details": {}}),
        ] {
            let raw = raw_usage(data.clone());
            assert_eq!(
                lift_usage(u, Some(&raw)).reasoning_tokens,
                0,
                "非 OpenAI 规范形状应留 0: {data}"
            );
        }
    }

    /// 多条目（best-of-n / failover 多次模型推理）求和——与 TZ 对 `Usage` 的聚合口径一致。
    #[test]
    fn lift_usage_sums_reasoning_tokens_across_entries() {
        let u = Usage {
            input_tokens: Some(1),
            output_tokens: Some(1),
            provider_cache_read_input_tokens: None,
            provider_cache_write_input_tokens: None,
            cost: None,
        };
        let mut raw = raw_usage(serde_json::json!({
            "completion_tokens_details": {"reasoning_tokens": 30}
        }));
        raw.extend(raw_usage(serde_json::json!({
            "completion_tokens_details": {"reasoning_tokens": 12}
        })));
        assert_eq!(lift_usage(u, Some(&raw)).reasoning_tokens, 42);
    }

    /// 非流式 reasoning 上栈：TZ `Thought.extra_data`（结构化不透明数据）→ IR `encrypted`（串形态）。
    #[test]
    fn lift_chat_content_lifts_encrypted_reasoning_from_extra_data() {
        let blocks = vec![ContentBlockChatOutput::Thought(Thought {
            text: None,
            signature: None,
            summary: None,
            provider_type: Some("openai".into()),
            extra_data: Some(serde_json::json!({"encrypted": true, "format": "opaque"})),
        })];
        let out = lift_chat_content(blocks);
        assert_eq!(out.len(), 1, "单个 reasoning 项");
        match &out[0] {
            IrOutputItem::Reasoning(node) => {
                let enc = node
                    .encrypted
                    .as_ref()
                    .expect("extra_data 应上栈为 encrypted");
                assert!(enc.contains("encrypted"), "保留不透明数据: {enc}");
                assert_eq!(node.text, None, "纯加密块无明文");
                assert_eq!(node.origin_provider, ProviderId("openai".into()));
                assert!(!node.redacted, "redacted 指我方 strip，此处 false");
            }
            other => panic!("期望 Reasoning，得到 {other:?}"),
        }
    }

    /// 流式工具块上栈：首片带 name、后续片仅追加 arguments 片段（index 由 indexer 赋号，此处先 0 占位）。
    #[test]
    fn lift_chunk_block_maps_tool_call_fragment() {
        let mut thought_indexer = ThoughtChunkIndexer::default();
        let first = lift_chunk_block(
            ContentBlockChunk::ToolCall(ToolCallChunk {
                id: "call_1".into(),
                raw_name: Some("get_weather".into()),
                raw_arguments: "{\"city\":".into(),
            }),
            &mut thought_indexer,
        );
        assert_eq!(
            first,
            vec![IrDelta::ToolCall {
                index: 0,
                id: "call_1".into(),
                name: Some("get_weather".into()),
                arguments: "{\"city\":".into(),
            }]
        );
        // 后续片：raw_name 缺省（None），仅追加 arguments 片段。
        let cont = lift_chunk_block(
            ContentBlockChunk::ToolCall(ToolCallChunk {
                id: "call_1".into(),
                raw_name: None,
                raw_arguments: "\"SF\"}".into(),
            }),
            &mut thought_indexer,
        );
        assert!(matches!(
            cont.as_slice(),
            [IrDelta::ToolCall { name: None, .. }]
        ));
    }

    #[test]
    fn lift_thought_indexer_preserves_signature_and_redacted_data() {
        fn thought(
            provider: &str,
            id: &str,
            text: Option<&str>,
            signature: Option<&str>,
        ) -> ContentBlockChunk {
            ContentBlockChunk::Thought(ThoughtChunk {
                id: id.into(),
                text: text.map(str::to_owned),
                signature: signature.map(str::to_owned),
                summary_id: None,
                summary_text: None,
                provider_type: Some(provider.into()),
                extra_data: None,
            })
        }

        let mut indexer = ThoughtChunkIndexer::default();
        assert_eq!(
            lift_chunk_block(thought("anthropic", "0", Some("think"), None), &mut indexer),
            vec![IrDelta::Reasoning {
                text: "think".into()
            }]
        );
        assert_eq!(
            lift_chunk_block(thought("anthropic", "0", None, Some("sig")), &mut indexer),
            vec![IrDelta::ReasoningSignature {
                signature: "sig".into()
            }]
        );
        assert_eq!(
            lift_chunk_block(
                thought("anthropic", "1", None, Some("opaque")),
                &mut indexer
            ),
            vec![IrDelta::RedactedReasoning {
                data: "opaque".into()
            }]
        );
        // 非 Anthropic provider 的 signature（例如 OpenAI encrypted reasoning）不能误分类成 redacted。
        assert_eq!(
            lift_chunk_block(thought("openai", "0", None, Some("enc")), &mut indexer),
            vec![IrDelta::ReasoningSignature {
                signature: "enc".into()
            }]
        );
    }

    #[test]
    fn lift_chunk_block_skips_empty_text_but_marks_thought_as_visible() {
        let mut indexer = ThoughtChunkIndexer::default();
        let empty = ContentBlockChunk::Thought(ThoughtChunk {
            id: "0".into(),
            text: Some(String::new()),
            signature: None,
            summary_id: None,
            summary_text: None,
            provider_type: Some("anthropic".into()),
            extra_data: None,
        });
        assert!(lift_chunk_block(empty, &mut indexer).is_empty());
        let signature = ContentBlockChunk::Thought(ThoughtChunk {
            id: "0".into(),
            text: None,
            signature: Some("sig".into()),
            summary_id: None,
            summary_text: None,
            provider_type: Some("anthropic".into()),
            extra_data: None,
        });
        assert!(matches!(
            lift_chunk_block(signature, &mut indexer).as_slice(),
            [IrDelta::ReasoningSignature { signature }] if signature == "sig"
        ));
    }

    #[test]
    fn lift_chunk_block_maps_reasoning_summary_text() {
        let mut indexer = ThoughtChunkIndexer::default();
        let summary = ContentBlockChunk::Thought(ThoughtChunk {
            id: "0".into(),
            text: None,
            signature: None,
            summary_id: Some("0".into()),
            summary_text: Some("summary".into()),
            provider_type: Some("openai".into()),
            extra_data: None,
        });

        assert_eq!(
            lift_chunk_block(summary, &mut indexer),
            vec![IrDelta::Reasoning {
                text: "summary".into()
            }]
        );
    }

    /// 赋号器：同一 id 跨块复用同 index；不同 id 按首见序递增。
    #[test]
    fn tool_call_indexer_assigns_stable_index_per_id() {
        let mut idx = ToolCallIndexer::default();

        let stamp = |idx: &mut ToolCallIndexer, id: &str| {
            let c = IrStreamChunk {
                id: "r".into(),
                delta: vec![IrDelta::ToolCall {
                    index: 0,
                    id: id.into(),
                    name: None,
                    arguments: String::new(),
                }],
                finish_reason: None,
                usage: None,
            };
            let out = idx.stamp(c);
            match &out.delta[0] {
                IrDelta::ToolCall { index, .. } => *index,
                _ => unreachable!(),
            }
        };

        assert_eq!(stamp(&mut idx, "call_a"), 0, "首个 id → 0");
        assert_eq!(stamp(&mut idx, "call_a"), 0, "同 id 复用 0");
        assert_eq!(stamp(&mut idx, "call_b"), 1, "新 id → 1");
        assert_eq!(stamp(&mut idx, "call_a"), 0, "回到 call_a 仍 0");
        assert_eq!(stamp(&mut idx, "call_c"), 2, "再新 id → 2");
    }

    /// 回归（2026-06-28，streaming-toolcall-index-split-empty-id）：OpenAI 流式续片 `id` 为空串
    /// → 必须 carry-forward 归属当前打开的工具调用,**不可**当新调用另起一号(否则首片/参数体跨
    /// index 裂开,codex 类严格客户端按 index 重建即得残块)。实测命中 deepseek-v4-pro/glm/sensenova。
    #[test]
    fn tool_call_indexer_empty_id_continuation_joins_current_call() {
        let mut idx = ToolCallIndexer::default();
        let stamp = |idx: &mut ToolCallIndexer, id: &str| {
            let c = IrStreamChunk {
                id: "r".into(),
                delta: vec![IrDelta::ToolCall {
                    index: 0,
                    id: id.into(),
                    name: None,
                    arguments: String::new(),
                }],
                finish_reason: None,
                usage: None,
            };
            match &idx.stamp(c).delta[0] {
                IrDelta::ToolCall { index, .. } => *index,
                _ => unreachable!(),
            }
        };

        // 单调用：首片带 id、参数续片空 id → 全归 index 0（修复前续片会被派到 1）。
        assert_eq!(stamp(&mut idx, "call_a"), 0, "首片 → 0");
        assert_eq!(stamp(&mut idx, ""), 0, "空 id 续片归当前调用 0,非另起 1");
        assert_eq!(stamp(&mut idx, ""), 0, "后续空 id 续片仍归 0");
        // 并行第二调用：新 id → 1,其后空 id 续片归 1。
        assert_eq!(stamp(&mut idx, "call_b"), 1, "新调用首片 → 1");
        assert_eq!(stamp(&mut idx, ""), 1, "空 id 续片归新的当前调用 1");
        assert_eq!(stamp(&mut idx, ""), 1, "续片仍归 1");
    }

    /// 交错场景的 **known limitation**（PR#304 审核 L1）：根因约束是中立 `ToolCallChunk`
    /// （`tensorzero-inference-types`）只有 `{id, raw_name, raw_arguments}`、**无 index 字段**，故空 id
    /// 续片到 FFLOCore 这层只能 carry-forward 归**最后一个**首片。若上游把两个并行调用的首片背靠背发、
    /// 续片随后交错，续片会一律归后一个首片（理论错归）。
    ///
    /// 精确根因（2026-06-29 复核）：上游 OpenAI 兼容流式**本来就每片带 index**，TZ provider 也解析了
    /// （`OpenAIToolCallChunk.index: u8` / `DeepSeekToolCallChunk.index: u8`），且 `id==None` 续片时 TZ
    /// **会用 index 回查 id**（`providers/openai/mod.rs` `tool_call_ids[index]`）。但百炼/nebula/商汤等
    /// 续片发的是 `id: Some("")`（空串而非省略 id）→ 命中 TZ 的 `Some(id)` 分支、**走不到 index 回查** →
    /// TZ 产出 `ToolCallChunk{id:""}` → index 在中立类型这层彻底丢失，FFLOCore 拿不回。要根除须给中立
    /// `ToolCallChunk` 补 index 字段并在各 provider 填充——属 fork TZ（pin 死的 git 依赖，非 vendored）。
    ///
    /// 决策（2026-06-29 实测后）：**不 fork**。广测 qwen/DashScope·nebula·sensenova·nvidia 四家 host、
    /// 12+ 模型（含三个原始复现 deepseek-v4-pro/glm-5.2/claude-haiku-4-5），即便强制 **4 个并行工具压测**，
    /// 上游**全部严格顺序流**（首片+其全部续片连续、再下一个调用），交错退化**零发生**。carry-forward 已
    /// 覆盖 100% 实测真实行为；为不发生的限制 fork 核心依赖（每升 rev 须 rebase patch）不划算。此测试把该
    /// 已知行为钉成显式契约——一旦上游改交错或 carry-forward 策略变更，立刻可见。
    #[test]
    fn tool_call_indexer_interleaved_headers_attribute_to_last_known_limitation() {
        let mut idx = ToolCallIndexer::default();
        let stamp = |idx: &mut ToolCallIndexer, id: &str| {
            let c = IrStreamChunk {
                id: "r".into(),
                delta: vec![IrDelta::ToolCall {
                    index: 0,
                    id: id.into(),
                    name: None,
                    arguments: String::new(),
                }],
                finish_reason: None,
                usage: None,
            };
            match &idx.stamp(c).delta[0] {
                IrDelta::ToolCall { index, .. } => *index,
                _ => unreachable!(),
            }
        };

        // 两个首片背靠背 → 0、1（current 推进到 1）。
        assert_eq!(stamp(&mut idx, "call_a"), 0);
        assert_eq!(stamp(&mut idx, "call_b"), 1);
        // 随后的空 id 续片一律归最后首片 call_b(=1)——交错时这会把 call_a 的参数错归 call_b。
        // 已知限制（实测上游不交错故安全）；记录为契约而非「正确」。
        assert_eq!(
            stamp(&mut idx, ""),
            1,
            "known: 交错续片归最后首片,非真正所属"
        );
        assert_eq!(stamp(&mut idx, ""), 1);
    }

    /// 续片 `raw_name` 在 TZ 为 `Some("")`（OpenAI「name 仅首片带」的表示）→ 归一为 None,
    /// 使 `stream_chunk` 的 first 判定不在续片误判为真首片(避免重复发 id/type 噪声)。
    #[test]
    fn lift_chunk_block_empty_raw_name_normalized_to_none() {
        let mut thought_indexer = ThoughtChunkIndexer::default();
        let cont = lift_chunk_block(
            ContentBlockChunk::ToolCall(ToolCallChunk {
                id: String::new(),
                raw_name: Some(String::new()),
                raw_arguments: "\"x\"}".into(),
            }),
            &mut thought_indexer,
        );
        assert!(
            matches!(cont.as_slice(), [IrDelta::ToolCall { name: None, .. }]),
            "Some(\"\") 应归一为 None"
        );
    }

    // ───────── P1 对照测试：流式折叠 ≡ 非流式完整响应（两路都走真实 lift） ─────────

    /// 同一份 TZ 内容两路各上栈一次：
    /// (a) 非流式 —— `InferenceResponse::Chat` 经 [`lift_response`] 直接得 `IrResponse`；
    /// (b) 流式 —— 同内容按真实分片约定切块，经 [`lift_chunk`] + [`ToolCallIndexer`] 上栈，再经
    ///     [`fflocore_ir::IrResponseAccumulator`] 折叠回完整响应。
    ///
    /// 断言两者 `output` **逐项相等**。P1 的核心可观察行为：折叠结果不由上游分片方式决定。
    /// 用真实 lift（而非手搓 IR 增量）覆盖「TZ 块 → IR 增量」这一段：首片/续片 `raw_name` 约定、
    /// tool-call index 赋号（含多路并行交错）。
    ///
    /// 内容限定为「正文（单一文本块）+ 工具调用」——折叠器与 `lift_chat_content` 在此形态上同形。
    /// 含 reasoning、「相邻正文块」（见 [`stream_fold_adjacent_text_blocks_merge_into_one_part`）
    /// 与「非文本块夹正文」的线序不在等式内，见 [`stream_fold_divergences_are_pinned`]。
    #[test]
    fn stream_fold_matches_nonstream_response_through_real_lift() {
        // ── (a) 非流式：正文 → 两个工具调用（参数为合法 JSON） ──
        let nonstream = lift_response(InferenceResponse::Chat(ChatInferenceResponse {
            inference_id: Default::default(),
            episode_id: Default::default(),
            variant_name: "v".into(),
            content: vec![
                ContentBlockChatOutput::Text(Text {
                    text: "答案是".into(),
                }),
                ContentBlockChatOutput::ToolCall(InferenceResponseToolCall {
                    id: "call_1".into(),
                    raw_name: "get_weather".into(),
                    raw_arguments: "{\"city\":\"SF\"}".into(),
                    name: Some("get_weather".into()),
                    arguments: Some(serde_json::json!({"city": "SF"})),
                }),
                ContentBlockChatOutput::ToolCall(InferenceResponseToolCall {
                    id: "call_2".into(),
                    raw_name: "get_time".into(),
                    raw_arguments: "{\"tz\":\"CST\"}".into(),
                    name: Some("get_time".into()),
                    arguments: Some(serde_json::json!({"tz": "CST"})),
                }),
            ],
            usage: Usage {
                input_tokens: Some(11),
                output_tokens: Some(7),
                provider_cache_read_input_tokens: None,
                provider_cache_write_input_tokens: None,
                cost: None,
            },
            raw_usage: None,
            original_response: None,
            raw_response: None,
            finish_reason: Some(TzFinishReason::ToolCall),
        }));

        // ── (b) 流式：正文分两片；两个工具调用各自分片，且**交错**到达（上游并行吐多路调用的真实形态） ──
        let chunks = vec![
            tz_chat_chunk(
                vec![ContentBlockChunk::Text(TextChunk {
                    id: "tx_1".into(),
                    text: "答".into(),
                })],
                None,
            ),
            tz_chat_chunk(
                vec![ContentBlockChunk::Text(TextChunk {
                    id: "tx_1".into(),
                    text: "案是".into(),
                })],
                None,
            ),
            // 头两片：两个调用的 name 各自到位。
            tz_chat_chunk(
                vec![
                    ContentBlockChunk::ToolCall(ToolCallChunk {
                        id: "call_1".into(),
                        raw_name: Some("get_weather".into()),
                        raw_arguments: "{\"city\":".into(),
                    }),
                    ContentBlockChunk::ToolCall(ToolCallChunk {
                        id: "call_2".into(),
                        raw_name: Some("get_time".into()),
                        raw_arguments: "{\"tz\":".into(),
                    }),
                ],
                None,
            ),
            // 续片：id 复用、raw_name 为 Some("")（TZ 约定，归一为 None）。
            tz_chat_chunk(
                vec![
                    ContentBlockChunk::ToolCall(ToolCallChunk {
                        id: "call_1".into(),
                        raw_name: Some(String::new()),
                        raw_arguments: "\"SF\"}".into(),
                    }),
                    ContentBlockChunk::ToolCall(ToolCallChunk {
                        id: "call_2".into(),
                        raw_name: Some(String::new()),
                        raw_arguments: "\"CST\"}".into(),
                    }),
                ],
                None,
            ),
            tz_chat_chunk(vec![], Some(TzFinishReason::ToolCall)),
        ];

        let folded = fold_tz_chunks(chunks);
        assert_eq!(
            folded, nonstream.output,
            "流式折叠结果须与非流式完整响应逐项相等\nfolded={folded:?}\nnonstream={:?}",
            nonstream.output
        );
    }

    /// 对照测试的**已知不成立面**——固化（pin）而非修复：三条差异都由「流上缺信息」或折叠器的输出序
    /// 约定造成，不是分片解析缺陷；但也没有任何机制保证两路口径一致，故用测试留住它们，防止日后被
    /// 误当成回归「修掉」。三处都会改变留存 `response.json` 的形态，但**内容一字节不少**，且不经客户端
    /// SSE 路径（折叠只服务留存）。
    ///
    /// ① **`origin_provider` 丢失**：非流式从 TZ `Thought.provider_type` 取协议族标签填进
    ///    `IrReasoningNode.origin_provider`；`IrDelta::Reasoning { text }` 无该字段载体 ⇒ 流式折叠只能给空串。
    /// ② **输出序固定**：折叠器恒按 `Message → ToolCall → Reasoning` 输出——正文与 reasoning 分别跨块
    ///    聚合，无从还原「哪段正文属于哪个思考段」。thinking 排在正文之前的线序下，非流式是
    ///    `Reasoning → Message`，两者不等。
    /// ③ **正文恒为单条 Message**：非流式按块边界 flush（正文被非文本块切开时出两条 `Message`），
    ///    流式没有块边界信号，正文按吸收序拼成一条。
    /// ④ **正文恒为单个文本件**：相邻两个 Text 块在非流式是 `Message{content:[a, b]}`，折叠后是
    ///    `Message{content:["ab"]}`（`TextChunk.id` 在 `lift_chunk` 即被丢弃，块边界无从恢复）。
    ///
    /// 修复①–④都要先给 IR 增量加建模（块边界标记 / provider 载体），属另立条目，不在 P1 范围。
    #[test]
    fn stream_fold_divergences_are_pinned() {
        // 线序：thinking → 正文（TZ 与多数 thinking 上游的实际线序）。
        let nonstream = lift_response(InferenceResponse::Chat(ChatInferenceResponse {
            inference_id: Default::default(),
            episode_id: Default::default(),
            variant_name: "v".into(),
            content: vec![
                ContentBlockChatOutput::Thought(Thought {
                    text: Some("先想".into()),
                    signature: None,
                    summary: None,
                    provider_type: Some("openai".into()),
                    extra_data: None,
                }),
                ContentBlockChatOutput::Text(Text {
                    text: "再答".into(),
                }),
            ],
            usage: Usage {
                input_tokens: Some(1),
                output_tokens: Some(1),
                provider_cache_read_input_tokens: None,
                provider_cache_write_input_tokens: None,
                cost: None,
            },
            raw_usage: None,
            original_response: None,
            raw_response: None,
            finish_reason: Some(TzFinishReason::Stop),
        }));

        let folded = fold_tz_chunks(vec![
            tz_chat_chunk(
                vec![ContentBlockChunk::Thought(ThoughtChunk {
                    id: "th_1".into(),
                    text: Some("先想".into()),
                    signature: None,
                    summary_id: None,
                    summary_text: None,
                    provider_type: Some("openai".into()),
                    extra_data: None,
                })],
                None,
            ),
            tz_chat_chunk(
                vec![ContentBlockChunk::Text(TextChunk {
                    id: "tx_1".into(),
                    text: "再答".into(),
                })],
                None,
            ),
            tz_chat_chunk(vec![], Some(TzFinishReason::Stop)),
        ]);

        // 非流式保持块序 → Reasoning 在前；流式折叠固定序 → Reasoning 在末位（②）。
        assert!(
            matches!(nonstream.output[0], IrOutputItem::Reasoning(_))
                && matches!(nonstream.output[1], IrOutputItem::Message { .. }),
            "非流式保持块序（thinking→正文）: {:?}",
            nonstream.output
        );
        assert!(
            matches!(folded[0], IrOutputItem::Message { .. })
                && matches!(folded[1], IrOutputItem::Reasoning(_)),
            "已知差异②：流式折叠输出序固定为 Message→ToolCall→Reasoning: {folded:?}"
        );

        // ① origin_provider 载体缺失。
        let IrOutputItem::Reasoning(ns_reasoning) = &nonstream.output[0] else {
            unreachable!()
        };
        assert_eq!(ns_reasoning.origin_provider, ProviderId("openai".into()));
        let IrOutputItem::Reasoning(folded_reasoning) = &folded[1] else {
            unreachable!()
        };
        assert_eq!(
            folded_reasoning.origin_provider,
            ProviderId(String::new()),
            "已知差异①：IrDelta 无 provider_type 载体 → 流式折叠给空串"
        );

        // ③ 正文被非文本块切成两段时，非流式出两条 Message、流式只出一条。
        let nonstream_split = lift_response(InferenceResponse::Chat(ChatInferenceResponse {
            inference_id: Default::default(),
            episode_id: Default::default(),
            variant_name: "v".into(),
            content: vec![
                ContentBlockChatOutput::Text(Text {
                    text: "前言".into(),
                }),
                ContentBlockChatOutput::Thought(Thought {
                    text: Some("想".into()),
                    signature: None,
                    summary: None,
                    provider_type: Some("openai".into()),
                    extra_data: None,
                }),
                ContentBlockChatOutput::Text(Text {
                    text: "正文".into(),
                }),
            ],
            usage: Usage {
                input_tokens: Some(1),
                output_tokens: Some(1),
                provider_cache_read_input_tokens: None,
                provider_cache_write_input_tokens: None,
                cost: None,
            },
            raw_usage: None,
            original_response: None,
            raw_response: None,
            finish_reason: Some(TzFinishReason::Stop),
        }));
        let folded_split = fold_tz_chunks(vec![
            tz_chat_chunk(
                vec![ContentBlockChunk::Text(TextChunk {
                    id: "tx_1".into(),
                    text: "前言".into(),
                })],
                None,
            ),
            tz_chat_chunk(
                vec![
                    ContentBlockChunk::Thought(ThoughtChunk {
                        id: "th_1".into(),
                        text: Some("想".into()),
                        signature: None,
                        summary_id: None,
                        summary_text: None,
                        provider_type: Some("openai".into()),
                        extra_data: None,
                    }),
                    ContentBlockChunk::Text(TextChunk {
                        id: "tx_1".into(),
                        text: "正文".into(),
                    }),
                ],
                None,
            ),
            tz_chat_chunk(vec![], Some(TzFinishReason::Stop)),
        ]);

        assert_eq!(
            nonstream_split
                .output
                .iter()
                .filter(|i| matches!(i, IrOutputItem::Message { .. }))
                .count(),
            2,
            "非流式按块边界切成两条 Message: {:?}",
            nonstream_split.output
        );
        assert_eq!(
            folded_split
                .iter()
                .filter(|i| matches!(i, IrOutputItem::Message { .. }))
                .count(),
            1,
            "已知差异③：流式无块边界信号 → 正文拼成单条 Message: {folded_split:?}"
        );
    }

    /// 已知差异④：相邻两个 `Text` 块——非流式保持两个文本件，折叠后并成一个。
    ///
    /// 与③同源（流上没有块边界信号），但表现不同：③ 少一条 `Message`，④ 少一个 `content` 件。两处都不
    /// 丢字节（`["ab"]` 与 `["a","b"]` 拼接同串），差在 `response.json` 的形态。
    #[test]
    fn stream_fold_adjacent_text_blocks_merge_into_one_part() {
        let two_text_blocks = vec![
            ContentBlockChatOutput::Text(Text {
                text: "上半句，".into(),
            }),
            ContentBlockChatOutput::Text(Text {
                text: "下半句。".into(),
            }),
        ];
        let nonstream = lift_response(InferenceResponse::Chat(ChatInferenceResponse {
            inference_id: Default::default(),
            episode_id: Default::default(),
            variant_name: "v".into(),
            content: two_text_blocks,
            usage: Usage {
                input_tokens: Some(1),
                output_tokens: Some(1),
                provider_cache_read_input_tokens: None,
                provider_cache_write_input_tokens: None,
                cost: None,
            },
            raw_usage: None,
            original_response: None,
            raw_response: None,
            finish_reason: Some(TzFinishReason::Stop),
        }));

        let folded = fold_tz_chunks(vec![
            tz_chat_chunk(
                vec![ContentBlockChunk::Text(TextChunk {
                    id: "tx_1".into(),
                    text: "上半句，".into(),
                })],
                None,
            ),
            tz_chat_chunk(
                vec![ContentBlockChunk::Text(TextChunk {
                    id: "tx_2".into(),
                    text: "下半句。".into(),
                })],
                None,
            ),
            tz_chat_chunk(vec![], Some(TzFinishReason::Stop)),
        ]);

        let parts = |items: &[IrOutputItem]| -> usize {
            match &items[0] {
                IrOutputItem::Message { content, .. } => content.len(),
                other => panic!("期望单条 Message，得到 {other:?}"),
            }
        };
        assert_eq!(parts(&nonstream.output), 2, "非流式保持两个文本件");
        assert_eq!(
            parts(&folded),
            1,
            "已知差异④：折叠后并成一个文本件: {folded:?}"
        );
        // 内容不丢：拼起来同串。
        let text_of = |items: &[IrOutputItem]| -> String {
            let IrOutputItem::Message { content, .. } = &items[0] else {
                panic!("期望 Message")
            };
            content
                .iter()
                .map(|p| match p {
                    IrContentPart::Text { text } => text.clone(),
                    other => panic!("期望文本件，得到 {other:?}"),
                })
                .collect()
        };
        assert_eq!(
            text_of(&nonstream.output),
            text_of(&folded),
            "两路文本字节相同"
        );
    }

    /// 构造一条 TZ Chat 流式块（`inference_id`/`episode_id` 与两路对照取值一致——两路同源）。
    fn tz_chat_chunk(
        content: Vec<ContentBlockChunk>,
        finish_reason: Option<TzFinishReason>,
    ) -> InferenceResponseChunk {
        InferenceResponseChunk::Chat(ChatInferenceResponseChunk {
            inference_id: Default::default(),
            episode_id: Default::default(),
            variant_name: "v".into(),
            content,
            usage: None,
            raw_usage: None,
            raw_response: None,
            finish_reason,
            original_chunk: None,
            raw_chunk: None,
            aggregated_response: None,
        })
    }

    /// TZ 块流 → 真实流式上栈链（`lift_chunk` + `ToolCallIndexer`）→ 累积器折叠出的输出序列。
    ///
    /// 与网关 `MeteredStream` 的流水线同构：thought 分类器与 tool indexer 都是**跨块有状态**的，
    /// 每条流各持一份（此处每次调用新建，等价于一条流）。
    fn fold_tz_chunks(chunks: Vec<InferenceResponseChunk>) -> Vec<IrOutputItem> {
        let mut thought_indexer = ThoughtChunkIndexer::default();
        let mut tool_indexer = ToolCallIndexer::default();
        let mut acc = fflocore_ir::IrResponseAccumulator::new();
        for raw in chunks {
            let lifted = tool_indexer.stamp(lift_chunk(raw, &mut thought_indexer));
            acc.absorb(&lifted);
        }
        acc.into_output()
    }
}
