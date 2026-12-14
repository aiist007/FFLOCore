//! `accumulator` —— 流式 chunk 流 → 完整 `IrResponse` 的折叠器（P1：deepseek-recipe 借鉴首件）。
//!
//! 背景：流式与非流式是两条独立路径——非流式由内核直接把 TZ 响应上栈成 [`IrResponse`]
//! （`fflocore_kernel::lift::lift_response`），流式由各协议合成器把 [`IrStreamChunk`] 逐帧吐回客户端。
//! 两者对**同一份上游内容**的最终形态理论上应一致，此前没有任何机制保证；本类型是那份「折叠口径」的
//! 唯一实现，供需要「把流还原成完整响应」的消费者（留存 full 档、P2 trait 化的 `from_ir_response` 对偶）
//! 复用，消除两份手写累积逻辑漂移。
//!
//! 该形状借自 deepseek-recipe 的 `ProtocolResponse: AppendDelta<Chunk>` 类型级契约（MIT，只取思路）：
//! 非流式响应 == 流式块逐块 `AppendDelta` 的结果。
//!
//! **保真边界（开工第一问的答案，勿当成 bug）**：增量流**不携带**重建 `IrResponse` 所需的全部字段——
//! `id` / `usage` / `finish_reason` 由 [`IrStreamChunk`] 提供（本类型照收），**`served_by` 流上根本没有**
//! （`IrStreamChunk` 无此字段，TZ 公共响应也不暴露 serving provider）——调用方须另行归因注入，见
//! [`IrResponseAccumulator::build_response`]。
//!
//! 流式侧另有四处**已知形态差异**，本类型沿用既有口径、不臆造——四处都**不缺内容**，只是形态不同：
//! ① `origin_provider` 给空串——`IrDelta::Reasoning { text }` 不带 TZ `Thought.provider_type`；
//! ② reasoning 的 `signature` / `redacted` 载体不进 `output`——流上无法还原「签名 ↔ 明文」配对；
//! ③ 输出序**恒为 Message → ToolCall → Reasoning**：正文与 reasoning 分别跨块聚合，无从还原「哪段正文
//!    属于哪个思考段」。故 thinking 排在正文之前的线序下，非流式 `lift_chat_content`（保持块序）给出的是
//!    `Reasoning → Message`；
//! ④ 正文恒被拼成**单条** Message 的单个文本件：流上没有块边界信号（`TextChunk.id` 在 `lift_chunk` 即
//!    被丢弃），故「相邻两个 Text 块」在非流式是 `Message{content:[a, b]}`、折叠后是 `Message{content:[ab]}`；
//!    正文之间夹非文本块时同理（非流式切两条 Message、折叠出一条）。
//!
//! 逐条实测：①③ 见 `fflocore_kernel::lift::tests::stream_fold_divergences_are_pinned`，④ 见
//! `fflocore_kernel::lift::tests::stream_fold_adjacent_text_blocks_merge_into_one_part`，② 由本 crate
//! 测试 `opaque_reasoning_carriers_do_not_leak_into_text` 覆盖（流上本就无载体可还原）。
//! 修①–④都要先给 IR 增量加建模（块边界标记 / provider 载体），属另立条目，不在 P1 范围。
//!
//! 折叠只服务「把流还原成完整响应」的**旁路**（当前唯一消费者是留存 full 档）；客户端 SSE 帧不由此路径
//! 合成，故上述形态差异不影响任何 wire 行为。

use crate::ir::IrContentPart;
use crate::ir::{
    FinishReason, IrDelta, IrOutputItem, IrReasoningNode, IrResponse, IrStreamChunk, IrUsage, Role,
};
use fflocore_types::ProviderId;

/// 流式 tool-call 累计槽：按 `index` 聚合（首片带 id/name，续片仅追加 arguments 片段）。
#[derive(Debug, Default)]
struct ToolCallAcc {
    index: u32,
    id: String,
    name: Option<String>,
    arguments: String,
}

/// 累积中的原始形态（正文 / reasoning / 工具调用分片）。**crate 私有**：外部只能经
/// [`IrResponseAccumulator::into_output`] / [`IrResponseAccumulator::build_response`] 取折叠结果，
/// 免得 P2 之前就把一个尚未定型的中间形状固化成公开 API。
#[derive(Debug, Default)]
struct AccumulatedOutput {
    text: String,
    reasoning: String,
    tool_calls: Vec<ToolCallAcc>,
}

/// 流式 chunk 流 → 完整 `IrResponse` 的折叠器。
///
/// 只做折叠，不管策略：字节上限 / 超限降级 / 落点选择留在调用方（网关留存有专属 `cap` 与 oversize 语义），
/// 本类型是纯状态机、无 IO、无全局状态，可自由单测。
#[derive(Debug, Default)]
pub struct IrResponseAccumulator {
    output: AccumulatedOutput,
    /// 响应 id：取**最后一个**非空 `chunk.id`（同一流内稳定，取末值即最终值）。
    id: String,
    /// usage：跨块**逐字段取最大**，口径同 [`aggregate_usage`]。
    usage: IrUsage,
    /// 是否已见过 usage（区分「零用量」与「从未上报」）。
    has_usage: bool,
    /// 收尾原因：取最后一个上报的 chunk。
    finish_reason: Option<FinishReason>,
}

impl IrResponseAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    /// 吸收一个流式块：拼接 text/reasoning、按 `index` 聚合 tool-call，并收取 `id`/`usage`/`finish_reason`。
    pub fn absorb(&mut self, chunk: &IrStreamChunk) {
        if !chunk.id.is_empty() {
            self.id.clone_from(&chunk.id);
        }
        if let Some(usage) = chunk.usage {
            self.usage = aggregate_usage(self.usage, usage);
            self.has_usage = true;
        }
        if let Some(fr) = chunk.finish_reason {
            self.finish_reason = Some(fr);
        }
        for delta in &chunk.delta {
            self.absorb_delta(delta);
        }
    }

    /// 是否已有**会产出折叠结果**的内容——判定口径与 [`Self::into_output`] 一致，故纯 index 占位的
    /// tool-call 残块（会被 `output_parts` 过滤掉）不算数：调用方据本方法决定「要不要写这份工件」时，
    /// `true` 必须蕴含输出非空，否则会落一份空工件。
    pub fn has_content(&self) -> bool {
        !self.output.text.is_empty()
            || !self.output.reasoning.is_empty()
            || self
                .output
                .tool_calls
                .iter()
                .any(|t| !(t.id.is_empty() && t.name.is_none() && t.arguments.is_empty()))
    }

    /// 已上报 usage（含全零——调用方据此区分「上报了零」与「从未上报」）。
    pub fn usage(&self) -> Option<IrUsage> {
        self.has_usage.then_some(self.usage)
    }

    /// 收尾原因（无块上报则 `None`）。
    pub fn finish_reason(&self) -> Option<FinishReason> {
        self.finish_reason
    }

    /// 组装完整 [`IrResponse`]。`served_by` 由调用方注入——流上无此字段（模块注释「保真边界」）。
    pub fn build_response(self, served_by: Option<ProviderId>) -> IrResponse {
        let Self {
            output,
            id,
            usage,
            finish_reason,
            ..
        } = self;
        IrResponse {
            id,
            output: output_parts(output),
            usage,
            finish_reason: finish_reason.unwrap_or(FinishReason::Stop),
            served_by,
            // 流式侧暂无「上游自称模型名」：TZ 的 raw_response 走末块人工 chunk 承载，
            // 本期只做非流式采集（见 `IrResponse::served_model` 与 lift 侧注释），流式为后续独立改动。
            served_model: None,
        }
    }

    /// 只要输出序列（留存 `response.json` 用）；`id`/`usage`/`finish_reason` 丢弃。
    pub fn into_output(self) -> Vec<IrOutputItem> {
        output_parts(self.output)
    }

    /// 单个增量入折叠状态（text/reasoning 拼接、tool-call 按 index 聚合）。
    ///
    /// 公开供**自带策略的调用方**复用同一折叠口径：留存累积器要在增量级做字节上限判定，超限即清空
    /// 并丢弃后续增量，故需要不经整块 `absorb` 的入口（`absorb` 会连带收取块级元数据）。
    pub fn absorb_delta(&mut self, delta: &IrDelta) {
        match delta {
            IrDelta::Text { text } => self.output.text.push_str(text),
            IrDelta::Reasoning { text } => self.output.reasoning.push_str(text),
            // 不透明 reasoning 载体（签名 / 已脱敏块）**不混入可见文本**：流上无法还原「签名 ↔ 明文」
            // 配对，非流式侧是单个节点同时带 text + signature，折叠不出等价物 → 不收（口径与迁移前一致）。
            IrDelta::ReasoningSignature { .. } | IrDelta::RedactedReasoning { .. } => {}
            IrDelta::ToolCall {
                index,
                id,
                name,
                arguments,
            } => {
                let slot = match self
                    .output
                    .tool_calls
                    .iter_mut()
                    .find(|t| t.index == *index)
                {
                    Some(s) => s,
                    None => {
                        self.output.tool_calls.push(ToolCallAcc {
                            index: *index,
                            id: String::new(),
                            name: None,
                            arguments: String::new(),
                        });
                        // 刚 push 必有 last；防御性兜底消除热路径 panic 面——万一为空则跳过本畸形
                        // delta，不让单个 chunk 杀整个 worker 线程。
                        let Some(slot) = self.output.tool_calls.last_mut() else {
                            return;
                        };
                        slot
                    }
                };
                if !id.is_empty() {
                    slot.id.clone_from(id);
                }
                if name.is_some() {
                    slot.name.clone_from(name);
                }
                slot.arguments.push_str(arguments);
            }
        }
    }
}

/// 折叠状态 → 输出序列：text→assistant Message、tool-call→ToolCall（按 `index` 排序；arguments 解析为
/// JSON、失败回退原串）、reasoning→Reasoning 节点（`origin_provider` 流式不可知 → 空串）。**恒返 Vec**（可空）。
fn output_parts(acc: AccumulatedOutput) -> Vec<IrOutputItem> {
    let AccumulatedOutput {
        text,
        reasoning,
        tool_calls,
    } = acc;

    let mut out = Vec::new();
    if !text.is_empty() {
        out.push(IrOutputItem::Message {
            role: Role::Assistant,
            content: vec![IrContentPart::Text { text }],
        });
    }
    let mut tcs = tool_calls;
    tcs.sort_by_key(|t| t.index);
    for tc in tcs {
        // 跳过空占位（无 id/name/arguments 的残块——上游乱序/截断会留下纯 index 占位）；非流式
        // response 来自内核校验过的 output、绝无此残块，故流式须过滤以保持两路 schema 一致。
        if tc.id.is_empty() && tc.name.is_none() && tc.arguments.is_empty() {
            continue;
        }
        let arguments =
            serde_json::from_str(&tc.arguments).unwrap_or(serde_json::Value::String(tc.arguments));
        out.push(IrOutputItem::ToolCall {
            id: tc.id,
            name: tc.name.unwrap_or_default(),
            arguments,
        });
    }
    if !reasoning.is_empty() {
        out.push(IrOutputItem::Reasoning(IrReasoningNode {
            text: Some(reasoning),
            encrypted: None,
            signature: None,
            // 流式不可知请求来源 provider，留空串（非流式侧由 TZ `provider_type` 填真值）。
            origin_provider: ProviderId(String::new()),
            redacted: false,
        }));
    }
    out
}

/// 按 TZ 流式 usage 聚合口径（**per-field 取最大**，见
/// `tensorzero_core::inference::types::usage::aggregate_usage_from_single_streaming_model_inference`）
/// 合并两个 IR usage。多家上游一次推理会跨块多次报 usage：OpenAI 兼容单发终块（最大即该值）；
/// **Anthropic 流式在 `message_start` 报 input、在 `message_delta` 报最终 output**（两块各带 usage）；
/// 累积型上游逐块累加（最大即最终累积值）。逐字段取最大对三者皆正确。
pub fn aggregate_usage(a: IrUsage, b: IrUsage) -> IrUsage {
    IrUsage {
        input_tokens: a.input_tokens.max(b.input_tokens),
        output_tokens: a.output_tokens.max(b.output_tokens),
        reasoning_tokens: a.reasoning_tokens.max(b.reasoning_tokens),
        cached_tokens: a.cached_tokens.max(b.cached_tokens),
        cache_write_tokens: a.cache_write_tokens.max(b.cache_write_tokens),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(id: &str, delta: Vec<IrDelta>, fr: Option<FinishReason>) -> IrStreamChunk {
        IrStreamChunk {
            id: id.into(),
            delta,
            finish_reason: fr,
            usage: None,
        }
    }

    fn text(s: &str) -> Vec<IrDelta> {
        vec![IrDelta::Text { text: s.into() }]
    }

    /// 把内容按 `width` 个字符一组切开——切点恒落在字符边界（增量是 `String` 拼接，字节切分不合法）。
    fn split_every(content: &str, width: usize) -> Vec<String> {
        let idxs: Vec<usize> = content.char_indices().map(|(i, _)| i).collect();
        let mut out = Vec::new();
        let mut start = 0usize;
        while start < content.len() {
            // 从 start 起数 width 个字符 → 该字符的结束偏移即本片终点。
            let end = idxs
                .iter()
                .copied()
                .filter(|i| *i > start)
                .nth(width.saturating_sub(1))
                .unwrap_or(content.len());
            out.push(content[start..end].to_string());
            start = end;
        }
        out
    }

    /// 单条 assistant Message 的文本（断言辅助）。
    fn message_text(items: &[IrOutputItem]) -> String {
        let mut out = String::new();
        for it in items {
            if let IrOutputItem::Message { content, .. } = it {
                for p in content {
                    if let IrContentPart::Text { text } = p {
                        out.push_str(text);
                    }
                }
            }
        }
        out
    }

    /// 对照测试（P1 核心交付物）：同一内容的**任意切分**，折叠结果逐项相等。
    ///
    /// 切分宽度 1..=内容长度 全扫——覆盖「一片一字符」（最碎）到「一片到底」（最粗），并含中文 / 符号
    /// 多字节字符。这是 P1 要证明的可观察行为：折叠结果不由上游分片方式决定。
    #[test]
    fn fold_is_invariant_under_arbitrary_chunk_splitting() {
        let content = "合同金额¥1,234,567.89 — 甲方应于2026年12月31日前支付。";
        let char_count = content.chars().count();
        let expected = vec![IrOutputItem::Message {
            role: Role::Assistant,
            content: vec![IrContentPart::Text {
                text: content.to_string(),
            }],
        }];

        for width in 1..=char_count {
            let mut acc = IrResponseAccumulator::new();
            for piece in split_every(content, width) {
                acc.absorb(&chunk("stream-1", text(&piece), None));
            }
            assert_eq!(
                acc.into_output(),
                expected,
                "切分宽度 {width} 下折叠结果须与完整内容一致"
            );
        }
    }

    /// 对照测试：一条块内多个增量、跨块交错，折叠结果仍与「一次给全」逐项相等。
    #[test]
    fn fold_matches_single_shot_for_interleaved_deltas() {
        let full = IrStreamChunk {
            id: "i".into(),
            delta: vec![
                IrDelta::Reasoning {
                    text: "先想".into(),
                },
                IrDelta::Text { text: "答".into() },
                IrDelta::Text { text: "案".into() },
            ],
            finish_reason: None,
            usage: None,
        };
        let mut one_shot = IrResponseAccumulator::new();
        one_shot.absorb(&full);

        // 同一增量序列拆成三块（每块一个增量）。
        let mut piecewise = IrResponseAccumulator::new();
        for d in full.delta.clone() {
            piecewise.absorb(&chunk("i", vec![d], None));
        }

        assert!(one_shot.has_content());
        assert_eq!(one_shot.into_output(), piecewise.into_output());
    }

    /// 增量序决定输出序：text 先于 reasoning 到达 → Reasoning 节点仍排在 Message 之后（既有口径）。
    #[test]
    fn output_order_is_append_order_not_delta_order() {
        let mut acc = IrResponseAccumulator::new();
        acc.absorb(&chunk(
            "o",
            vec![
                IrDelta::Reasoning {
                    text: "think".into(),
                },
                IrDelta::Text {
                    text: "text".into(),
                },
            ],
            None,
        ));
        let out = acc.into_output();
        assert_eq!(out.len(), 2);
        assert!(
            matches!(out[0], IrOutputItem::Message { .. }),
            "Message 恒在首位: {out:?}"
        );
        assert!(
            matches!(out[1], IrOutputItem::Reasoning(_)),
            "Reasoning 恒在末位: {out:?}"
        );
    }

    /// 不透明 reasoning 载体不入可见文本（流上无法还原签名配对，见模块注释「保真边界」）。
    #[test]
    fn opaque_reasoning_carriers_do_not_leak_into_text() {
        let mut acc = IrResponseAccumulator::new();
        acc.absorb(&chunk(
            "r",
            vec![
                IrDelta::ReasoningSignature {
                    signature: "sig-abc".into(),
                },
                IrDelta::RedactedReasoning {
                    data: "opaque-blob".into(),
                },
            ],
            Some(FinishReason::Stop),
        ));
        assert!(
            acc.into_output().is_empty(),
            "只有签名/不透明块时不产出可见节点"
        );
    }

    #[test]
    fn tool_call_fragments_merge_by_index_and_parse_arguments() {
        let mut acc = IrResponseAccumulator::new();
        acc.absorb(&chunk(
            "t",
            vec![IrDelta::ToolCall {
                index: 0,
                id: "call_1".into(),
                name: Some("get_weather".into()),
                arguments: "{\"city\":".into(),
            }],
            None,
        ));
        acc.absorb(&chunk(
            "t",
            vec![IrDelta::ToolCall {
                index: 0,
                id: "call_1".into(),
                name: None,
                arguments: "\"SF\"}".into(),
            }],
            Some(FinishReason::ToolCalls),
        ));
        let out = acc.into_output();
        assert_eq!(
            out,
            vec![IrOutputItem::ToolCall {
                id: "call_1".into(),
                name: "get_weather".into(),
                arguments: serde_json::json!({"city": "SF"}),
            }]
        );
    }

    /// 非法 JSON 参数回退为原串（与非流式 `lift_chat_content` 的 `raw_arguments` 回退同口径）。
    #[test]
    fn malformed_tool_arguments_fall_back_to_raw_string() {
        let mut acc = IrResponseAccumulator::new();
        acc.absorb(&chunk(
            "t",
            vec![IrDelta::ToolCall {
                index: 0,
                id: "c".into(),
                name: Some("f".into()),
                arguments: "{not json".into(),
            }],
            Some(FinishReason::ToolCalls),
        ));
        assert_eq!(
            acc.into_output(),
            vec![IrOutputItem::ToolCall {
                id: "c".into(),
                name: "f".into(),
                arguments: serde_json::Value::String("{not json".into()),
            }]
        );
    }

    /// 空占位残块（无 id/name/arguments）被过滤——上游乱序/截断会留下纯 index 占位。
    ///
    /// 同一条钉住 [`IrResponseAccumulator::has_content`] 的口径：它必须与折叠结果一致，否则调用方按
    /// 「有内容就写工件」会落一份空 `response.json`。
    #[test]
    fn bare_index_placeholders_are_dropped() {
        let mut acc = IrResponseAccumulator::new();
        acc.absorb(&chunk(
            "p",
            vec![IrDelta::ToolCall {
                index: 0,
                id: String::new(),
                name: None,
                arguments: String::new(),
            }],
            Some(FinishReason::Stop),
        ));
        assert!(
            !acc.has_content(),
            "纯占位不算内容（has_content 须与 into_output 同口径）"
        );
        assert!(acc.into_output().is_empty(), "纯占位不产出 ToolCall 项");
    }

    /// `has_content()` 与 `into_output()` 同口径：非占位的工具调用算内容，纯占位不算。
    #[test]
    fn has_content_agrees_with_into_output() {
        let mut acc = IrResponseAccumulator::new();
        assert!(!acc.has_content(), "空累积器无内容");
        acc.absorb(&chunk(
            "c",
            vec![IrDelta::ToolCall {
                index: 0,
                id: "call_1".into(),
                name: Some("f".into()),
                arguments: "{}".into(),
            }],
            Some(FinishReason::ToolCalls),
        ));
        assert!(acc.has_content(), "真工具调用算内容");
        assert!(!acc.into_output().is_empty());
    }

    /// 元数据收取：id 取末值、usage 逐字段取最大、finish_reason 取末值。
    #[test]
    fn metadata_is_collected_across_chunks() {
        let mut acc = IrResponseAccumulator::new();
        acc.absorb(&IrStreamChunk {
            id: "resp-1".into(),
            delta: vec![],
            finish_reason: None,
            usage: Some(IrUsage {
                input_tokens: 10,
                output_tokens: 0,
                ..Default::default()
            }),
        });
        acc.absorb(&IrStreamChunk {
            id: "resp-1".into(),
            delta: text("hi"),
            finish_reason: Some(FinishReason::Stop),
            usage: Some(IrUsage {
                input_tokens: 10,
                output_tokens: 4,
                ..Default::default()
            }),
        });

        assert_eq!(acc.usage().expect("已上报 usage").output_tokens, 4);
        assert_eq!(acc.usage().expect("已上报 usage").input_tokens, 10);
        assert_eq!(acc.finish_reason(), Some(FinishReason::Stop));

        let resp = acc.build_response(Some(ProviderId("mimo".into())));
        assert_eq!(resp.id, "resp-1");
        assert_eq!(resp.finish_reason, FinishReason::Stop);
        assert_eq!(resp.usage.output_tokens, 4);
        assert_eq!(
            resp.served_by,
            Some(ProviderId("mimo".into())),
            "served_by 由调用方注入（流上无此字段）"
        );
        assert_eq!(message_text(&resp.output), "hi");
    }

    /// 空流：无内容、无 usage、无 finish_reason → 输出空、`usage()` 为 `None`。
    #[test]
    fn empty_stream_yields_empty_output_and_no_usage() {
        let acc = IrResponseAccumulator::new();
        assert!(!acc.has_content());
        assert!(acc.usage().is_none(), "从未上报 usage 时不给零值");
        let resp = acc.build_response(None);
        assert!(resp.output.is_empty());
        assert_eq!(resp.id, "");
        assert_eq!(resp.usage, IrUsage::default());
    }

    /// `aggregate_usage` 逐字段取最大（Anthropic 的 input 在起始块、output 在 `message_delta`）。
    #[test]
    fn aggregate_usage_takes_field_wise_max() {
        let a = IrUsage {
            input_tokens: 100,
            output_tokens: 0,
            reasoning_tokens: 5,
            cached_tokens: 7,
            cache_write_tokens: 0,
        };
        let b = IrUsage {
            input_tokens: 0,
            output_tokens: 20,
            reasoning_tokens: 3,
            cached_tokens: 0,
            cache_write_tokens: 9,
        };
        assert_eq!(
            aggregate_usage(a, b),
            IrUsage {
                input_tokens: 100,
                output_tokens: 20,
                reasoning_tokens: 5,
                cached_tokens: 7,
                cache_write_tokens: 9,
            }
        );
    }
}
