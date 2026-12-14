//! 表驱动一致性套（task-list P1.2 验收：`fflocore-ir/tests/conformance.rs`）。
//!
//! P1.2b：openai_chat **入口方向**（Chat wire → IR）的字段级一致性表。
//! P1.2c：openai_responses 入口 + **Chat↔Responses 经同一 IR 的跨协议等价**（§2.3 映射的核验点）。
//! P1.2d：anthropic / gemini 归一化入口 + **四协议经同一 IR 等价**（hub-and-spoke 配齐核验）。
//! P2：成对 trait（`ProtocolRequest`/`ProtocolResponse`）与既有自由函数的**逐字段等价**用例已迁进
//! crate 内（`convert::protocol_trait_equivalence`）——自由函数降级为 `pub(crate)` 实现体后，
//! integration test（独立 crate）够不到它们，而那份证据要的正是两份实现都在手边。

use fflocore_ir::convert::anthropic::{self, MessagesRequest};
use fflocore_ir::convert::gemini::{self, GenerateContentRequest};
use fflocore_ir::convert::openai_chat::{self, ChatRequest};
use fflocore_ir::convert::openai_responses::{self, ResponsesRequest};
use fflocore_ir::protocol::ProtocolRequest;
use fflocore_ir::{IrContentPart, IrInputItem, IrRequest, Role};
use serde_json::{Value, json};

/// 一致性用例：给定 Chat wire JSON，断言归一化出的 IR 满足 `check`。
struct Case {
    name: &'static str,
    chat: Value,
    check: fn(&IrRequest),
}

fn to_ir(v: Value) -> IrRequest {
    let req: ChatRequest = serde_json::from_value(v).expect("解析 Chat wire");
    openai_chat::ChatProtocol::to_ir(req).expect("Chat → IR")
}

#[test]
fn openai_chat_inbound_conformance() {
    let cases = [
        Case {
            name: "纯文本 user",
            chat: json!({"model": "m", "messages": [{"role": "user", "content": "hi"}]}),
            check: |ir| {
                assert_eq!(ir.model_hint.as_deref(), Some("m"));
                assert_eq!(ir.input.len(), 1, "单条 user 消息");
                assert!(ir.instructions.is_none());
            },
        },
        Case {
            name: "system → instructions",
            chat: json!({"model": "m", "messages": [
                {"role": "system", "content": "s"},
                {"role": "user", "content": "u"}
            ]}),
            check: |ir| {
                assert_eq!(ir.instructions.as_deref(), Some("s"));
                assert_eq!(ir.input.len(), 1, "system 不留在 input");
                assert!(matches!(
                    ir.input[0],
                    IrInputItem::Message {
                        role: Role::User,
                        ..
                    }
                ));
            },
        },
        Case {
            name: "多模态 user（text + image_url）",
            chat: json!({"model": "m", "messages": [{"role": "user", "content": [
                {"type": "text", "text": "look"},
                {"type": "image_url", "image_url": {"url": "http://x/y.png"}}
            ]}]}),
            check: |ir| match &ir.input[0] {
                IrInputItem::Message { content, .. } => {
                    assert_eq!(content.len(), 2, "两个内容分片（文本 + 图）");
                }
                other => panic!("期望 Message，得到 {other:?}"),
            },
        },
        Case {
            name: "stop 单串归一化为数组",
            chat: json!({"model": "m", "messages": [{"role": "user", "content": "x"}], "stop": "END"}),
            check: |ir| {
                assert_eq!(ir.sampling.stop, vec!["END".to_string()]);
            },
        },
    ];

    for c in cases {
        let ir = to_ir(c.chat);
        (c.check)(&ir);
        eprintln!("✓ conformance[openai_chat inbound]: {}", c.name);
    }
}

fn responses_to_ir(v: Value) -> IrRequest {
    let req: ResponsesRequest = serde_json::from_value(v).expect("解析 Responses wire");
    openai_responses::ResponsesProtocol::to_ir(req).expect("Responses → IR")
}

#[test]
fn openai_responses_inbound_conformance() {
    struct RCase {
        name: &'static str,
        responses: Value,
        check: fn(&IrRequest),
    }
    let cases = [
        RCase {
            name: "纯字符串 input → 单条 user",
            responses: json!({"model": "m", "input": "hi"}),
            check: |ir| {
                assert_eq!(ir.input.len(), 1);
                assert!(matches!(
                    ir.input[0],
                    IrInputItem::Message {
                        role: Role::User,
                        ..
                    }
                ));
            },
        },
        RCase {
            name: "顶层 instructions → IR instructions",
            responses: json!({"model": "m", "instructions": "be terse", "input": "u"}),
            check: |ir| assert_eq!(ir.instructions.as_deref(), Some("be terse")),
        },
        RCase {
            name: "previous_response_id 透传（有状态会话锚点）",
            responses: json!({"model": "m", "input": "u", "previous_response_id": "resp_x"}),
            check: |ir| assert_eq!(ir.previous_response_id.as_deref(), Some("resp_x")),
        },
        RCase {
            name: "max_output_tokens → IR max_tokens（Responses 专有位）",
            responses: json!({"model": "m", "input": "u", "max_output_tokens": 256}),
            check: |ir| assert_eq!(ir.sampling.max_tokens, Some(256)),
        },
    ];
    for c in cases {
        let ir = responses_to_ir(c.responses);
        (c.check)(&ir);
        eprintln!("✓ conformance[openai_responses inbound]: {}", c.name);
    }
}

/// §2.3 核验点：Chat 与 Responses 的**等价请求归一化出同一 IR**——这正是「Chat↔Responses 映射经 IR」
/// 的可签收证据（不需逐协议两两写转换，hub-and-spoke 的 O(M+N) 由此成立）。
#[test]
fn chat_responses_equivalence_through_ir() {
    // 同一语义：system "be terse" + user "hi"，temperature 0.5。
    let chat_ir = to_ir(json!({
        "model": "gpt-4o",
        "messages": [
            {"role": "system", "content": "be terse"},
            {"role": "user", "content": "hi"}
        ],
        "temperature": 0.5
    }));
    let responses_ir = responses_to_ir(json!({
        "model": "gpt-4o",
        "instructions": "be terse",
        "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
        "temperature": 0.5
    }));

    // 两协议的语义骨架在 IR 层一致（model / instructions / input / 采样）。
    assert_eq!(chat_ir.model_hint, responses_ir.model_hint);
    assert_eq!(chat_ir.instructions, responses_ir.instructions);
    assert_eq!(
        chat_ir.input, responses_ir.input,
        "Chat 与 Responses 等价请求须归一化出同一 input"
    );
    assert_eq!(
        chat_ir.sampling.temperature,
        responses_ir.sampling.temperature
    );
    eprintln!("✓ conformance: Chat↔Responses 经同一 IR 等价");
}

fn anthropic_to_ir(v: Value) -> IrRequest {
    let req: MessagesRequest = serde_json::from_value(v).expect("解析 Anthropic wire");
    anthropic::AnthropicProtocol::to_ir(req).expect("Anthropic → IR")
}

fn gemini_to_ir(v: Value) -> IrRequest {
    let req: GenerateContentRequest = serde_json::from_value(v).expect("解析 Gemini wire");
    gemini::GeminiProtocol::to_ir(req).expect("Gemini → IR")
}

#[test]
fn anthropic_inbound_conformance() {
    // 顶层 system → instructions；content blocks 拆分；max_tokens 必填透传。
    let ir = anthropic_to_ir(json!({
        "model": "claude-opus-4-1",
        "system": "be terse",
        "max_tokens": 256,
        "messages": [{"role": "user", "content": "hi"}]
    }));
    assert_eq!(ir.instructions.as_deref(), Some("be terse"));
    assert_eq!(ir.sampling.max_tokens, Some(256));
    assert_eq!(ir.input.len(), 1);
    eprintln!("✓ conformance[anthropic inbound]");
}

#[test]
fn anthropic_cache_control_conformance() {
    use fflocore_ir::ExtKind;
    // 三处分别带 cache_control → 各自计入 markers；归一化出一个 CacheControl 扩展节点。
    let ir = anthropic_to_ir(json!({
        "model": "claude-opus-4-1",
        "max_tokens": 16,
        "system": [{"type": "text", "text": "s", "cache_control": {"type": "ephemeral"}}],
        "messages": [{"role": "user", "content": [
            {"type": "text", "text": "hi", "cache_control": {"type": "ephemeral"}}
        ]}],
        "tools": [{"name": "f", "input_schema": {"type": "object"}, "cache_control": {"type": "ephemeral"}}]
    }));
    let n = ir
        .extensions
        .iter()
        .filter(|e| e.kind == ExtKind::CacheControl)
        .count();
    assert_eq!(n, 1, "cache_control 三处 → 一个扩展节点");
    eprintln!("✓ conformance[anthropic cache_control: system/message/tool]");
}

#[test]
fn gemini_inbound_conformance() {
    // systemInstruction → instructions；model 角色 → Assistant。
    let ir = gemini_to_ir(json!({
        "systemInstruction": {"parts": [{"text": "be terse"}]},
        "contents": [{"role": "user", "parts": [{"text": "hi"}]}]
    }));
    assert_eq!(ir.instructions.as_deref(), Some("be terse"));
    assert_eq!(ir.input.len(), 1);
    eprintln!("✓ conformance[gemini inbound]");
}

/// hub-and-spoke 配齐核验：**四协议**的等价请求（system "be terse" + user "hi"）归一化出**同一**
/// 语义骨架（instructions + input）。这是 O(M+N) 适配的可签收证据——新增协议只需对 IR 写一对转换。
#[test]
fn four_protocol_equivalence_through_ir() {
    let want_instructions = Some("be terse".to_string());
    let want_input = vec![IrInputItem::Message {
        role: Role::User,
        content: vec![IrContentPart::Text { text: "hi".into() }],
    }];

    let chat = to_ir(json!({
        "model": "m",
        "messages": [{"role": "system", "content": "be terse"}, {"role": "user", "content": "hi"}]
    }));
    let responses = responses_to_ir(json!({
        "model": "m",
        "instructions": "be terse",
        "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]
    }));
    let anthropic = anthropic_to_ir(json!({
        "model": "m",
        "system": "be terse",
        "max_tokens": 16,
        "messages": [{"role": "user", "content": "hi"}]
    }));
    let gemini = gemini_to_ir(json!({
        "systemInstruction": {"parts": [{"text": "be terse"}]},
        "contents": [{"role": "user", "parts": [{"text": "hi"}]}]
    }));

    for (name, ir) in [
        ("chat", &chat),
        ("responses", &responses),
        ("anthropic", &anthropic),
        ("gemini", &gemini),
    ] {
        assert_eq!(
            ir.instructions, want_instructions,
            "{name}: instructions 应一致"
        );
        assert_eq!(ir.input, want_input, "{name}: input 应归一化为同一骨架");
    }
    eprintln!("✓ conformance: 四协议（Chat/Responses/Anthropic/Gemini）经同一 IR 等价");
}
