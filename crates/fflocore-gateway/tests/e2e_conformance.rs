//! P1.7 端到端一致性闸（离线 dummy 切片）。
//!
//! 经**真实嵌入内核**（`AppState::bootstrap` → `TensorZeroKernel::embedded`）+ TZ 内置 **dummy provider**
//! （dev-dep `tensorzero/e2e_tests` 解锁，离线、无网络、无真实 key）打通 L0 四协议入口端到端链路：
//! 解析 → IR 归一化 → 内核推理（决策 A 降级出栈 + lift 上栈）→ 协议出栈合成。
//!
//! 与 `src/ingress.rs` 的 inline 单测（注入 mock 内核、仅验 L0↔IR）互补：本套验**真实 TZ 边界**端到端，
//! 是 P1 退出门的核心证据——四协议跨入口一致性 + 杀主自动 fallback + #27946 reasoning 全栈往返，非流式 + 流式两侧。
//!
//! #27946 分工：本文件验 **reasoning 全栈往返**（HTTP 入口历史 reasoning 进 + dummy reasoner 响应 reasoning 出，
//! 开关关=legacy）；**strip/keep 开关分支**（开关 ON 的剥离/保留经真实 TZ）在 kernel `tests/e2e_reasoning.rs`
//!（HTTP 层 `run_inference` 恒 `strip_reasoning_history=false`，开关由 L0/L3 canary 留 P2，故分支测试归内核层）。
//!
//! 留待 P1.7b（需真实上游 key）：1 海外原生 + 1 国产 shim 的 live 行 + provider 接入一致性报告。
//!
//! ⚠️ 嵌入内核要求多线程 runtime（`block_in_place`，见 `TensorZeroKernel::embedded`）。

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use fflocore_config::GatewayConfig;
use fflocore_gateway::app::build_router;
use fflocore_gateway::state::AppState;

/// 全 dummy provider 的离线配置（model `dummy` 正常返回；model `failover` routing=[err -> ok]）。
fn dummy_config() -> GatewayConfig {
    GatewayConfig {
        tensorzero_config: Some(
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/e2e_dummy.toml").to_string(),
        ),
        ..Default::default()
    }
}

/// 装配真实嵌入内核的网关 app（`Router` 可 `clone` 复用打多次 `oneshot`，共享同一内核 `Arc`）。
async fn dummy_app() -> Router {
    let state = AppState::bootstrap(&dummy_config()).await;
    assert_eq!(
        state.kernel_status(),
        "ready",
        "dummy 配置应被嵌入内核加载为 ready（e2e_tests 须解锁 dummy provider）；非 ready 说明 feature 未生效"
    );
    build_router(state)
}

async fn post_json(app: Router, uri: &str, auth: (&str, &str), body: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .header(auth.0, auth.1)
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn post_sse(app: Router, uri: &str, auth: (&str, &str), body: Value) -> (StatusCode, String) {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .header(auth.0, auth.1)
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

/// 一致性闸核心（非流式）：同一逻辑请求（user:"ping"）经四入口 → 同一 IR → 同一下游(dummy) →
/// 各协议出栈；断言四协议回的 assistant 文本**逐字一致**（hub-and-spoke 跨协议语义等价）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn four_protocols_consistent_nonstreaming_through_dummy_kernel() {
    let app = dummy_app().await;

    let (sc, chat) = post_json(
        app.clone(),
        "/v1/chat/completions",
        ("authorization", "Bearer k"),
        json!({"model": "dummy", "messages": [{"role": "user", "content": "ping"}]}),
    )
    .await;
    assert_eq!(sc, StatusCode::OK, "chat 入口应 200: {chat}");
    let chat_text = chat["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or_default()
        .to_string();

    let (sc, resp) = post_json(
        app.clone(),
        "/v1/responses",
        ("authorization", "Bearer k"),
        json!({"model": "dummy", "input": "ping"}),
    )
    .await;
    assert_eq!(sc, StatusCode::OK, "responses 入口应 200: {resp}");
    let resp_text = resp["output_text"].as_str().unwrap_or_default().to_string();

    let (sc, ant) = post_json(
        app.clone(),
        "/v1/messages",
        ("x-api-key", "k"),
        json!({"model": "dummy", "max_tokens": 64, "messages": [{"role": "user", "content": "ping"}]}),
    )
    .await;
    assert_eq!(sc, StatusCode::OK, "anthropic 入口应 200: {ant}");
    let ant_text = ant["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string();

    let (sc, gem) = post_json(
        app.clone(),
        "/v1beta/models/dummy:generateContent",
        ("x-goog-api-key", "k"),
        json!({"contents": [{"role": "user", "parts": [{"text": "ping"}]}]}),
    )
    .await;
    assert_eq!(sc, StatusCode::OK, "gemini 入口应 200: {gem}");
    let gem_text = gem["candidates"][0]["content"]["parts"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string();

    assert!(!chat_text.is_empty(), "dummy 应回非空 assistant 文本");
    assert_eq!(chat_text, resp_text, "Chat 与 Responses 出栈文本应一致");
    assert_eq!(chat_text, ant_text, "Chat 与 Anthropic 出栈文本应一致");
    assert_eq!(chat_text, gem_text, "Chat 与 Gemini 出栈文本应一致");
}

/// 一致性闸（流式）：四入口流式各跑通真实内核 chunk 流上栈 → 各协议 SSE 帧型正确
/// （Chat data: + `[DONE]` / Responses + Anthropic 事件型 / Gemini 部分响应无哨兵）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn four_protocols_stream_framing_through_dummy_kernel() {
    let app = dummy_app().await;

    // Chat：无状态 data: 帧 + [DONE] 哨兵。
    let (sc, chat) = post_sse(
        app.clone(),
        "/v1/chat/completions",
        ("authorization", "Bearer k"),
        json!({"model": "dummy", "stream": true, "messages": [{"role": "user", "content": "ping"}]}),
    )
    .await;
    assert_eq!(sc, StatusCode::OK);
    assert!(
        chat.contains("chat.completion.chunk"),
        "chat 流块类型: {chat}"
    );
    assert!(
        chat.trim_end().ends_with("[DONE]"),
        "chat 流尾应 [DONE]: {chat}"
    );

    // Responses：事件型，response.created … response.completed。
    let (sc, resp) = post_sse(
        app.clone(),
        "/v1/responses",
        ("authorization", "Bearer k"),
        json!({"model": "dummy", "stream": true, "input": "ping"}),
    )
    .await;
    assert_eq!(sc, StatusCode::OK);
    assert!(
        resp.contains("event: response.created"),
        "缺 response.created: {resp}"
    );
    assert!(
        resp.contains("event: response.completed"),
        "缺 response.completed: {resp}"
    );
    assert!(!resp.contains("[DONE]"), "Responses 无 [DONE] 哨兵");

    // Anthropic：事件型，message_start … message_stop。
    let (sc, ant) = post_sse(
        app.clone(),
        "/v1/messages",
        ("x-api-key", "k"),
        json!({"model": "dummy", "max_tokens": 64, "stream": true, "messages": [{"role": "user", "content": "ping"}]}),
    )
    .await;
    assert_eq!(sc, StatusCode::OK);
    assert!(
        ant.contains("event: message_start"),
        "缺 message_start: {ant}"
    );
    assert!(
        ant.contains("event: message_stop"),
        "缺 message_stop: {ant}"
    );
    assert!(!ant.contains("[DONE]"), "Anthropic 无 [DONE] 哨兵");

    // Gemini：alt=sse 部分响应，无 [DONE] 哨兵，流自然结束。
    let (sc, gem) = post_sse(
        app.clone(),
        "/v1beta/models/dummy:streamGenerateContent",
        ("x-goog-api-key", "k"),
        json!({"contents": [{"role": "user", "parts": [{"text": "ping"}]}]}),
    )
    .await;
    assert_eq!(sc, StatusCode::OK);
    assert!(gem.contains("candidates"), "Gemini 部分响应: {gem}");
    assert!(!gem.contains("[DONE]"), "Gemini 无 [DONE] 哨兵");
}

/// 杀主自动 fallback（端到端，P1 退出标准之一）：model `failover` routing=[err -> ok]，
/// 主 provider(model_name="error") 必失败 ⇒ 网关经内核拿回成功响应即证明梯度落到了次 provider。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kill_primary_provider_falls_back_to_secondary_end_to_end() {
    let app = dummy_app().await;
    let (sc, body) = post_json(
        app,
        "/v1/chat/completions",
        ("authorization", "Bearer k"),
        json!({"model": "failover", "messages": [{"role": "user", "content": "ping"}]}),
    )
    .await;
    assert_eq!(
        sc,
        StatusCode::OK,
        "fallback 后应 200（主 provider 失败由次 provider 接续）: {body}"
    );
    let text = body["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or_default();
    assert!(
        !text.is_empty(),
        "fallback 到次 provider 应回非空文本: {body}"
    );
}

/// #27946 reasoning 全栈往返（HTTP，开关关=legacy）：请求携历史 reasoning（assistant `reasoning_content`）
/// → `to_ir` 解析为 IR Reasoning 历史节点 → 内核（开关默认关、原样透传）→ dummy reasoner 响应 Thought("hmmm")
/// → `lift` 上栈 IR Reasoning → `from_ir_response` 出栈 `reasoning_content`。证明 reasoning 进/出 wire 经真实
/// TZ 全链贯通（strip/keep 开关分支在 kernel `tests/e2e_reasoning.rs`，HTTP 层不参与剥离）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reasoning_roundtrips_end_to_end_over_http() {
    let app = dummy_app().await;
    let (sc, body) = post_json(
        app,
        "/v1/chat/completions",
        ("authorization", "Bearer k"),
        json!({
            "model": "deepseek-reasoner-dummy",
            "messages": [
                {"role": "assistant", "reasoning_content": "上一轮思维链…", "content": "上轮答复"},
                {"role": "user", "content": "继续"}
            ]
        }),
    )
    .await;
    assert_eq!(sc, StatusCode::OK, "reasoning 往返应 200: {body}");
    assert_eq!(
        body["choices"][0]["message"]["reasoning_content"], "hmmm",
        "dummy reasoner 的 Thought 应全栈往返到 reasoning_content: {body}"
    );
}
