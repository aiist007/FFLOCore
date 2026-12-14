//! `convert::protocol_trait_equivalence` —— 成对 trait ⇄ 既有自由函数的**等价性证据**（P2 契约）。
//!
//! 从 `tests/conformance.rs` 迁入 crate 内（P2 收尾·旧自由函数降级）：自由函数现在是 `pub(crate)`
//! 的实现体，integration test 是独立 crate 拿不到它们，而这份「同一输入两条路必须逐字段相等」的
//! 证据恰恰需要**两份独立实现**都在手边。迁移是纯搬运（除路径 `fflocore_ir::` → `crate::` 外零改动）。
//!
//! 断言口径不变：入口 IR 逐字段、出口按 wire 序列化、流式逐 chunk 比对；ctx 各取值都跑。

// ───────────────── P2 原型：成对 trait ⇄ 既有自由函数（同一输入两条路，必须相等） ─────────────────

// 四个协议模块与 wire 请求类型（裸模块名 + 请求类型，来自迁出前的 integration test 顶层 import）。
use super::{anthropic, gemini, openai_chat, openai_responses};
use crate::convert::anthropic::{
    AnthropicCtx, AnthropicProtocol, AnthropicStreamCtx, AnthropicStreamSynth, MessagesRequest,
};
use crate::convert::gemini::{GeminiCtx, GeminiProtocol, GeminiStreamSynth};
use crate::convert::openai_chat::{ChatCtx, ChatProtocol, ChatRequest};
use crate::convert::openai_responses::{
    ResponsesCtx, ResponsesProtocol, ResponsesRequest, ResponsesStreamSynth,
};
use crate::protocol::{ProtocolRequest, ProtocolResponse, StreamSynth};
use crate::{
    FinishReason, IrContentPart, IrDelta, IrOutputItem, IrReasoningNode, IrResponse, IrStreamChunk,
    IrUsage, Role,
};
use fflocore_types::ProviderId;
use serde_json::json;

/// 出口等价的夹具：三类输出齐备（文本 + reasoning + 工具调用）+ 用量 + 收尾原因。
fn trait_fixture_response() -> IrResponse {
    IrResponse {
        id: "resp-trait-1".into(),
        output: vec![
            IrOutputItem::Message {
                role: Role::Assistant,
                content: vec![IrContentPart::Text {
                    text: "你好".into(),
                }],
            },
            IrOutputItem::Reasoning(IrReasoningNode {
                text: Some("想一想".into()),
                encrypted: None,
                signature: None,
                origin_provider: ProviderId("deepseek".into()),
                redacted: false,
            }),
            IrOutputItem::ToolCall {
                id: "call-1".into(),
                name: "get_weather".into(),
                arguments: json!({"city": "北京"}),
            },
        ],
        usage: IrUsage {
            input_tokens: 11,
            output_tokens: 7,
            reasoning_tokens: 3,
            cached_tokens: 0,
            cache_write_tokens: 0,
        },
        finish_reason: FinishReason::ToolCalls,
        served_by: None,
        served_model: None,
    }
}

/// 流式等价的夹具：文本/思维增量 + 跨块工具调用（首片带 name、续片仅 args）+ 收尾块。
fn trait_fixture_chunks() -> Vec<IrStreamChunk> {
    vec![
        IrStreamChunk {
            id: "resp-trait-1".into(),
            delta: vec![IrDelta::Text { text: "你".into() }],
            finish_reason: None,
            usage: None,
        },
        IrStreamChunk {
            id: "resp-trait-1".into(),
            delta: vec![
                IrDelta::Reasoning { text: "想".into() },
                IrDelta::Text { text: "好".into() },
            ],
            finish_reason: None,
            usage: None,
        },
        IrStreamChunk {
            id: "resp-trait-1".into(),
            delta: vec![IrDelta::ToolCall {
                index: 0,
                id: "call-1".into(),
                name: Some("get_weather".into()),
                arguments: String::new(),
            }],
            finish_reason: None,
            usage: None,
        },
        IrStreamChunk {
            id: "resp-trait-1".into(),
            delta: vec![IrDelta::ToolCall {
                index: 0,
                id: "call-1".into(),
                name: None,
                arguments: r#"{"city":"北京"}"#.into(),
            }],
            finish_reason: Some(FinishReason::ToolCalls),
            usage: Some(IrUsage {
                input_tokens: 11,
                output_tokens: 7,
                reasoning_tokens: 3,
                cached_tokens: 0,
                cache_write_tokens: 0,
            }),
        },
    ]
}

/// Chat 入口：trait 路径（`ChatProtocol::to_ir*`）与自由函数（`openai_chat::to_ir*`）逐字段相等。
#[test]
fn protocol_trait_chat_request_matches_free_functions() {
    let wire: ChatRequest = serde_json::from_value(json!({
        "model": "m",
        "messages": [
            {"role": "system", "content": "be terse"},
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": null, "tool_calls": [
                {"id": "call-1", "type": "function",
                 "function": {"name": "get_weather", "arguments": "{\"city\":\"北京\"}"}}
            ]},
            {"role": "tool", "tool_call_id": "call-1", "content": "晴"}
        ],
        "temperature": 0.3,
        "stream": true
    }))
    .expect("解析 Chat wire");

    assert_eq!(
        ChatProtocol::to_ir(wire.clone()).expect("trait to_ir"),
        openai_chat::to_ir(wire.clone()).expect("free to_ir"),
        "Chat: trait 与自由函数的 IR 必须逐字段相等"
    );
    assert_eq!(
        ChatProtocol::to_ir_with_lossy(wire.clone()).expect("trait to_ir_with_lossy"),
        openai_chat::to_ir_with_lossy(wire).expect("free to_ir_with_lossy"),
        "Chat: 含入栈 lossy 标记的返回值也必须相等"
    );
    eprintln!("✓ conformance[protocol_trait: Chat 入口]");
}

/// Chat 出口 + 流式合成器：与自由函数/既有形状逐帧相等（无状态协议，每 chunk 恒 1 帧）。
#[test]
fn protocol_trait_chat_response_matches_free_functions() {
    let ctx = ChatCtx {
        model: Some("m".into()),
    };

    assert_eq!(
        serde_json::to_value(ChatProtocol::from_ir_response(
            trait_fixture_response(),
            &ctx
        ))
        .expect("trait 响应序列化"),
        serde_json::to_value(openai_chat::from_ir_response(
            trait_fixture_response(),
            Some("m".into())
        ))
        .expect("自由函数响应序列化"),
        "Chat: 非流式响应的 wire 序列化必须逐字段相等"
    );

    let mut synth = ChatProtocol::stream_synth(&ctx);
    for chunk in trait_fixture_chunks() {
        let frames = synth.advance(&chunk);
        assert_eq!(frames.len(), 1, "Chat 合成器每 chunk 恒出 1 帧");
        assert_eq!(
            serde_json::to_value(&frames[0]).expect("trait 帧序列化"),
            serde_json::to_value(openai_chat::stream_chunk(&chunk, Some("m".into())))
                .expect("自由函数帧序列化"),
            "Chat: 流式帧的 wire 序列化必须逐字段相等"
        );
    }
    eprintln!("✓ conformance[protocol_trait: Chat 出口 + 流式]");
}

/// Gemini 出口 + 流式：trait 路径与 `from_ir_response_with_options`/`GeminiStreamSynth` 相等，
/// 且 `include_thoughts` 两个取值都跑——证明 ctx 真被透传，而不是被实现悄悄忽略。
#[test]
fn protocol_trait_gemini_response_matches_free_functions() {
    for include_thoughts in [true, false] {
        let ctx = GeminiCtx { include_thoughts };

        assert_eq!(
            serde_json::to_value(GeminiProtocol::from_ir_response(
                trait_fixture_response(),
                &ctx
            ))
            .expect("trait 响应序列化"),
            serde_json::to_value(gemini::from_ir_response_with_options(
                trait_fixture_response(),
                include_thoughts
            ))
            .expect("自由函数响应序列化"),
            "Gemini(include_thoughts={include_thoughts}): 非流式响应必须逐字段相等"
        );

        let mut synth = GeminiProtocol::stream_synth(&ctx);
        let mut reference = GeminiStreamSynth::new_with_options(include_thoughts);
        for chunk in trait_fixture_chunks() {
            assert_eq!(
                synth.advance(&chunk),
                reference.next(&chunk).into_iter().collect::<Vec<_>>(),
                "Gemini(include_thoughts={include_thoughts}): 逐 chunk 帧序列必须相等"
            );
        }
    }
    eprintln!("✓ conformance[protocol_trait: Gemini 出口 + 流式，ctx 两取值]");
}

/// Anthropic 入口 + 出口 + 流式：与 `anthropic::*` 自由函数逐一相等；`est_input_tokens`
/// 两个取值都跑，并单独断言它真出现在 `message_start` 里（`StreamCtx` 被透传的正面证据）。
#[test]
fn protocol_trait_anthropic_matches_free_functions() {
    let wire: MessagesRequest = serde_json::from_value(json!({
        "model": "claude-opus-4-1",
        "max_tokens": 256,
        "system": "be terse",
        "messages": [{"role": "user", "content": "hi"}]
    }))
    .expect("解析 Anthropic wire");

    assert_eq!(
        AnthropicProtocol::to_ir(wire.clone()).expect("trait to_ir"),
        anthropic::to_ir(wire.clone()).expect("free to_ir"),
        "Anthropic: trait 与自由函数的 IR 必须逐字段相等"
    );
    assert_eq!(
        AnthropicProtocol::to_ir_with_lossy(wire.clone()).expect("trait to_ir_with_lossy"),
        anthropic::to_ir_with_lossy(wire).expect("free to_ir_with_lossy"),
        "Anthropic: 含入栈 lossy 标记的返回值也必须相等"
    );

    let ctx = AnthropicCtx {
        model: Some("claude-opus-4-1".into()),
    };
    assert_eq!(
        serde_json::to_value(AnthropicProtocol::from_ir_response(
            trait_fixture_response(),
            &ctx
        ))
        .expect("trait 响应序列化"),
        serde_json::to_value(anthropic::from_ir_response(
            trait_fixture_response(),
            Some("claude-opus-4-1".into())
        ))
        .expect("自由函数响应序列化"),
        "Anthropic: 非流式响应的 wire 序列化必须逐字段相等"
    );

    for est in [0u64, 4242] {
        let sctx = AnthropicStreamCtx {
            model: "claude-opus-4-1".into(),
            est_input_tokens: est,
        };
        let mut synth = AnthropicProtocol::stream_synth(&sctx);
        let mut reference = AnthropicStreamSynth::new("claude-opus-4-1".into(), est);
        for chunk in trait_fixture_chunks() {
            assert_eq!(
                synth.advance(&chunk),
                reference.next(&chunk),
                "Anthropic(est_input_tokens={est}): 逐 chunk 帧序列必须相等"
            );
        }
    }

    // ctx 透传的正面证据：换了 est 值，message_start 的内容必须跟着变（而非被实现忽略）。
    let first = trait_fixture_chunks().remove(0);
    let mut synth = AnthropicProtocol::stream_synth(&AnthropicStreamCtx {
        model: "claude-opus-4-1".into(),
        est_input_tokens: 4242,
    });
    let frames = synth.advance(&first);
    assert!(
        frames
            .iter()
            .any(|f| f.event == Some("message_start") && f.data.contains("4242")),
        "est_input_tokens 应经 StreamCtx 进入 message_start: {frames:?}"
    );
    eprintln!("✓ conformance[protocol_trait: Anthropic 入口 + 出口 + 流式，est 两取值]");
}

/// Responses 入口 + 出口 + 流式：与 `openai_responses::*` 自由函数逐一相等。
#[test]
fn protocol_trait_responses_matches_free_functions() {
    let wire: ResponsesRequest = serde_json::from_value(json!({
        "model": "m",
        "instructions": "be terse",
        "input": [{"type": "message", "role": "user",
                   "content": [{"type": "input_text", "text": "hi"}]}],
        "stream": true
    }))
    .expect("解析 Responses wire");

    assert_eq!(
        ResponsesProtocol::to_ir(wire.clone()).expect("trait to_ir"),
        openai_responses::to_ir(wire.clone()).expect("free to_ir"),
        "Responses: trait 与自由函数的 IR 必须逐字段相等"
    );
    assert_eq!(
        ResponsesProtocol::to_ir_with_lossy(wire.clone()).expect("trait to_ir_with_lossy"),
        openai_responses::to_ir_with_lossy(wire).expect("free to_ir_with_lossy"),
        "Responses: 含入栈 lossy 标记的返回值也必须相等"
    );

    let ctx = ResponsesCtx {
        model: Some("m".into()),
    };
    assert_eq!(
        serde_json::to_value(ResponsesProtocol::from_ir_response(
            trait_fixture_response(),
            &ctx
        ))
        .expect("trait 响应序列化"),
        serde_json::to_value(openai_responses::from_ir_response(
            trait_fixture_response(),
            Some("m".into())
        ))
        .expect("自由函数响应序列化"),
        "Responses: 非流式响应的 wire 序列化必须逐字段相等"
    );

    let mut synth = ResponsesProtocol::stream_synth(&ctx);
    let mut reference = ResponsesStreamSynth::new(Some("m".into()));
    for chunk in trait_fixture_chunks() {
        assert_eq!(
            synth.advance(&chunk),
            reference.next(&chunk),
            "Responses: 逐 chunk 帧序列必须相等"
        );
    }
    eprintln!("✓ conformance[protocol_trait: Responses 入口 + 出口 + 流式]");
}

/// P2 收敛后的边角安全网：trait 调用点也必须保留自由函数已经承诺的 None model、
/// Gemini 连续纯工具累积和 Anthropic opaque reasoning 增量语义。
#[test]
fn protocol_trait_edge_shapes_remain_explicit() {
    let none_chat = ChatCtx { model: None };
    let chat_wire = serde_json::to_value(ChatProtocol::from_ir_response(
        trait_fixture_response(),
        &none_chat,
    ))
    .expect("Chat None model 序列化");
    assert!(
        !chat_wire
            .as_object()
            .expect("Chat response object")
            .contains_key("model"),
        "Chat 的 None model 应保持省略而非伪造空模型: {chat_wire}"
    );

    let chat_chunk = IrStreamChunk {
        id: "chat-none-model".into(),
        delta: vec![IrDelta::Text { text: "hi".into() }],
        finish_reason: None,
        usage: None,
    };
    let mut chat_synth = ChatProtocol::stream_synth(&none_chat);
    let chat_frame = serde_json::to_value(&chat_synth.advance(&chat_chunk)[0])
        .expect("Chat None model 流帧序列化");
    assert!(
        !chat_frame
            .as_object()
            .expect("Chat stream object")
            .contains_key("model"),
        "Chat 流帧的 None model 应保持省略: {chat_frame}"
    );

    let none_responses = ResponsesCtx { model: None };
    let responses_wire = serde_json::to_value(ResponsesProtocol::from_ir_response(
        trait_fixture_response(),
        &none_responses,
    ))
    .expect("Responses None model 序列化");
    assert!(
        !responses_wire
            .as_object()
            .expect("Responses response object")
            .contains_key("model"),
        "Responses 的 None model 应保持省略而非伪造空模型: {responses_wire}"
    );

    let mut responses_synth = ResponsesProtocol::stream_synth(&none_responses);
    let responses_frames = responses_synth.advance(&IrStreamChunk {
        id: "responses-none-model".into(),
        delta: vec![IrDelta::Text { text: "hi".into() }],
        finish_reason: Some(FinishReason::Stop),
        usage: None,
    });
    for event_name in ["response.created", "response.completed"] {
        let frame = responses_frames
            .iter()
            .find(|frame| frame.event == Some(event_name))
            .unwrap_or_else(|| panic!("Responses 应包含 {event_name} 事件"));
        let payload: serde_json::Value =
            serde_json::from_str(&frame.data).expect("Responses 流事件 JSON");
        assert!(
            !payload["response"]
                .as_object()
                .expect("Responses 流 response object")
                .contains_key("model"),
            "Responses 流的 None model 应保持省略: {payload}"
        );
    }

    let mut gemini_synth = GeminiProtocol::stream_synth(&GeminiCtx::default());
    let first_tool = IrStreamChunk {
        id: "gemini-tools".into(),
        delta: vec![IrDelta::ToolCall {
            index: 0,
            id: "call".into(),
            name: Some("lookup".into()),
            arguments: "{\"city\":".into(),
        }],
        finish_reason: None,
        usage: None,
    };
    let second_tool = IrStreamChunk {
        id: "gemini-tools".into(),
        delta: vec![IrDelta::ToolCall {
            index: 0,
            id: "call".into(),
            name: None,
            arguments: "\"北京\"}".into(),
        }],
        finish_reason: None,
        usage: None,
    };
    assert!(
        gemini_synth.advance(&first_tool).is_empty(),
        "Gemini 首个纯工具累积块不得提前出帧"
    );
    assert!(
        gemini_synth.advance(&second_tool).is_empty(),
        "Gemini 连续纯工具累积块不得提前出帧"
    );
    let tool_tail = IrStreamChunk {
        id: "gemini-tools".into(),
        delta: Vec::new(),
        finish_reason: Some(FinishReason::Stop),
        usage: None,
    };
    let tool_frames = gemini_synth.advance(&tool_tail);
    assert_eq!(tool_frames.len(), 1, "Gemini 工具累积只在末块出一帧");
    match &tool_frames[0].candidates[0].content.parts[0] {
        crate::convert::gemini::wire::Part::FunctionCall { function_call } => {
            assert_eq!(function_call.name, "lookup");
            assert_eq!(function_call.args, json!({"city": "北京"}));
        }
        other => panic!("Gemini 末块应输出完整 FunctionCall，得到 {other:?}"),
    }

    let mut anthropic_synth = AnthropicProtocol::stream_synth(&AnthropicStreamCtx {
        model: "claude-x".into(),
        est_input_tokens: 0,
    });
    let thinking = IrStreamChunk {
        id: "anthropic-opaque".into(),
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
    };
    let thinking_frames = anthropic_synth.advance(&thinking);
    let thinking_events: Vec<_> = thinking_frames.iter().filter_map(|f| f.event).collect();
    assert_eq!(
        thinking_events,
        vec![
            "message_start",
            "content_block_start",
            "content_block_delta",
            "content_block_delta"
        ],
        "Anthropic signature 必须附着在已有 thinking 块"
    );
    assert!(
        thinking_frames
            .iter()
            .any(|f| f.data.contains("signature_delta") && f.data.contains("sig")),
        "Anthropic signature 应走 signature_delta: {thinking_frames:?}"
    );

    let redacted_frames = anthropic_synth.advance(&IrStreamChunk {
        id: "anthropic-opaque".into(),
        delta: vec![IrDelta::RedactedReasoning {
            data: "opaque".into(),
        }],
        finish_reason: None,
        usage: None,
    });
    let redacted_events: Vec<_> = redacted_frames.iter().filter_map(|f| f.event).collect();
    assert_eq!(
        redacted_events,
        vec![
            "content_block_stop",
            "content_block_start",
            "content_block_stop"
        ],
        "Anthropic redacted reasoning 应独立成完整 block"
    );
    assert!(
        redacted_frames
            .iter()
            .any(|f| f.data.contains("redacted_thinking") && f.data.contains("opaque")),
        "Anthropic redacted 数据不得丢失: {redacted_frames:?}"
    );
}
