//! 协议原生路由「本地真上游」验证（PR #80 / ADR 0010 真机验证的本地替身）。
//!
//! 头号风险（命门）：messages 协议调双协议上游时，网关是否**真的直打 `/anthropic` 原生端点**，
//! 且 TZ anthropic provider 出站鉴权头是 `x-api-key`（而非 `Authorization: Bearer`）。
//! `e2e_conformance.rs` 用 dummy provider 只验路由「决策」、**不发真 HTTP**，证明不了出站 wire 行为。
//!
//! 本套用 **wiremock 本地 mock 上游**（真 TCP 端口）+ **真嵌入 TZ 内核**（`type=anthropic`/`openai`
//! provider 指向 mock）+ `oneshot` 驱网关，在 **wire 上**实证：
//!   1. messages + 基名 `mimo` → 网关改写到 `mimo#anthropic` → 落 `/anthropic/v1/messages`，
//!      携 `x-api-key: <上游 key>` + `anthropic-version: 2023-06-01`（命门第①层「我们发什么」钉死）；
//!   2. messages + 无变体基名 `solo` → 回落翻译 → 落 `/v1/chat/completions`（不碰 `/anthropic`）。
//!
//! 仅证「我们发什么」；「小米**收不收** x-api-key」仍须真 key 打真端点（见 `live_smoke.rs` 范式）。
//!
//! ⚠️ 嵌入内核要求多线程 runtime（`block_in_place`，见 `TensorZeroKernel::embedded`）。

use std::sync::Once;
use std::sync::atomic::{AtomicU32, Ordering};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use fflocore_config::GatewayConfig;
use fflocore_gateway::app::build_router;
use fflocore_gateway::state::AppState;

/// 上游 mock 的预置凭证：网关经 TZ provider 从此 env 取值，落到出站 `x-api-key`。
const UPSTREAM_KEY: &str = "wiremock-native-secret";
const UPSTREAM_KEY_ENV: &str = "MOCK_NATIVE_UPSTREAM_KEY";

/// 单进程内仅写一次该 env（edition 2024 下 `set_var` unsafe；同值幂等，`Once` 收紧写竞争窗口）。
fn ensure_upstream_key() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // SAFETY: 测试装置，仅此处写、写后不改；嵌入内核解析 provider 凭证时读。
        unsafe { std::env::set_var(UPSTREAM_KEY_ENV, UPSTREAM_KEY) };
    });
}

/// 一份「双协议上游已编译」TZ 配置：`mimo`（openai 基名，`/v1/`）+ `mimo#anthropic`（anthropic 变体，
/// `/anthropic/v1/`）+ `solo`（仅 openai、无变体）。`uri` 为 wiremock 动态端口根。返回临时配置文件路径。
fn write_config(uri: &str) -> String {
    let toml = format!(
        r#"
[models."mimo"]
routing = ["chat"]
[models."mimo".providers.chat]
type = "openai"
model_name = "mimo-v2.5"
api_base = "{uri}/v1/"
api_key_location = "env::{UPSTREAM_KEY_ENV}"

[models."mimo#anthropic"]
routing = ["native"]
[models."mimo#anthropic".providers.native]
type = "anthropic"
model_name = "mimo-v2.5"
api_base = "{uri}/anthropic/v1/"
api_key_location = "env::{UPSTREAM_KEY_ENV}"

[models."solo"]
routing = ["chat"]
[models."solo".providers.chat]
type = "openai"
model_name = "solo-v1"
api_base = "{uri}/v1/"
api_key_location = "env::{UPSTREAM_KEY_ENV}"
"#
    );
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("fflocore_native_live_{n}.toml"));
    std::fs::write(&path, toml).expect("write temp tz config");
    path.to_string_lossy().into_owned()
}

/// 起本地上游：挂 anthropic messages（原生）+ openai chat（翻译回落）两条 mock 路由。
async fn mock_upstream() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/anthropic/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_native_1",
            "type": "message",
            "role": "assistant",
            "model": "mimo-v2.5",
            "content": [{"type": "text", "text": "native-anthropic-ok"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 3, "output_tokens": 2}
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{
                "index": 0,
                "message": {"content": "translated-chat-ok"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
        })))
        .mount(&server)
        .await;
    server
}

async fn bootstrap_app(config_path: &str) -> Router {
    let config = GatewayConfig {
        tensorzero_config: Some(config_path.to_string()),
        ..Default::default()
    };
    let state = AppState::bootstrap(&config).await;
    assert_eq!(
        state.kernel_status(),
        "ready",
        "双协议配置应被嵌入内核加载为 ready"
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

fn paths_of(reqs: &[wiremock::Request]) -> Vec<String> {
    reqs.iter().map(|r| r.url.path().to_string()).collect()
}

/// 最小合法 Anthropic Messages SSE 流（`type` tag：message_start → text_delta → message_stop）。
fn anthropic_sse_body() -> String {
    let events = [
        json!({"type":"message_start","message":{"id":"msg_s1","type":"message","role":"assistant","model":"mimo-v2.5","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":3,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"stream-native-ok"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}),
        json!({"type":"message_stop"}),
    ];
    events.iter().map(|e| format!("data: {e}\n\n")).collect()
}

/// 命门：messages + 双协议基名 → 直打 `/anthropic` 原生端点 + 出站 `x-api-key`（非 Bearer）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn messages_dual_protocol_hits_native_anthropic_with_x_api_key() {
    ensure_upstream_key();
    let server = mock_upstream().await;
    let app = bootstrap_app(&write_config(&server.uri())).await;

    let (sc, body) = post_json(
        app,
        "/v1/messages",
        ("x-api-key", "gateway-vkey"),
        json!({"model": "mimo", "max_tokens": 64, "messages": [{"role": "user", "content": "ping"}]}),
    )
    .await;
    assert_eq!(sc, StatusCode::OK, "messages 原生入口应 200: {body}");
    assert_eq!(
        body["content"][0]["text"].as_str(),
        Some("native-anthropic-ok"),
        "应拿到原生 anthropic 响应原文（证非翻译路径）: {body}"
    );

    let reqs = server.received_requests().await.unwrap();
    let native: Vec<_> = reqs
        .iter()
        .filter(|r| r.url.path() == "/anthropic/v1/messages")
        .collect();
    assert_eq!(
        native.len(),
        1,
        "应恰好命中一次 /anthropic/v1/messages（实际: {:?}）",
        paths_of(&reqs)
    );
    let hit = native[0];
    // 命门：鉴权头是 x-api-key 而非 Authorization: Bearer。
    assert_eq!(
        hit.headers.get("x-api-key").map(|v| v.to_str().unwrap()),
        Some(UPSTREAM_KEY),
        "出站应携 x-api-key=<上游 key>，实测头: {:?}",
        hit.headers
    );
    assert!(
        hit.headers.get("authorization").is_none(),
        "anthropic 原生不应发 Authorization: Bearer"
    );
    assert_eq!(
        hit.headers
            .get("anthropic-version")
            .map(|v| v.to_str().unwrap()),
        Some("2023-06-01"),
        "出站应携 anthropic-version"
    );
    assert!(
        !reqs.iter().any(|r| r.url.path() == "/v1/chat/completions"),
        "原生路径不应触发 chat 翻译（实际: {:?}）",
        paths_of(&reqs)
    );
}

/// 命门（流式）：流式 messages + 双协议基名 → 直打 `/anthropic` 原生端点 + 出站 `x-api-key`，
/// 客户端收到原生流文本（证流式入口的协议改写与非流式同径，见 `open_stream`）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streaming_messages_dual_protocol_hits_native_anthropic() {
    ensure_upstream_key();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/anthropic/v1/messages"))
        .respond_with(
            // `set_body_raw` 原子设定 body + content-type；reqwest-sse-stream 严格要求
            // 响应 content-type 以 `text/event-stream` 开头，否则开流即 InvalidContentType。
            ResponseTemplate::new(200)
                .set_body_raw(anthropic_sse_body().into_bytes(), "text/event-stream"),
        )
        .mount(&server)
        .await;
    let app = bootstrap_app(&write_config(&server.uri())).await;

    let (sc, body) = post_sse(
        app,
        "/v1/messages",
        ("x-api-key", "gateway-vkey"),
        json!({"model": "mimo", "max_tokens": 64, "stream": true, "messages": [{"role": "user", "content": "ping"}]}),
    )
    .await;
    assert_eq!(sc, StatusCode::OK, "流式原生入口应 200");
    assert!(
        body.contains("stream-native-ok"),
        "客户端 SSE 应含原生流文本（证非翻译、原生贯通）: {body}"
    );

    let reqs = server.received_requests().await.unwrap();
    let native: Vec<_> = reqs
        .iter()
        .filter(|r| r.url.path() == "/anthropic/v1/messages")
        .collect();
    assert_eq!(
        native.len(),
        1,
        "流式应恰好命中一次 /anthropic/v1/messages（实际: {:?}）",
        paths_of(&reqs)
    );
    assert_eq!(
        native[0]
            .headers
            .get("x-api-key")
            .map(|v| v.to_str().unwrap()),
        Some(UPSTREAM_KEY),
        "流式出站应携 x-api-key=<上游 key>"
    );
}

/// P2.3 命门：cache_control 经「入栈捕获 → IR 扩展 → 内核指针 → scope 化 extra_body → TZ 注入」
/// 全链后**真的出现在出站线上**——system 单块、tools 末位、合并消息组内偏移三类位置逐一钉死，
/// 值（含 ttl）逐字透传。wire 断言 = 上游视角的字节级事实，任何一环漂移此测必红。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cache_control_injected_on_native_anthropic_wire() {
    ensure_upstream_key();
    let server = mock_upstream().await;
    let app = bootstrap_app(&write_config(&server.uri())).await;

    let (sc, body) = post_json(
        app,
        "/v1/messages",
        ("x-api-key", "gateway-vkey"),
        json!({
            "model": "mimo", "max_tokens": 64,
            "system": [
                {"type": "text", "text": "you are terse"},
                {"type": "text", "text": "and helpful", "cache_control": {"type": "ephemeral"}}
            ],
            "tools": [
                {"name": "add", "input_schema": {"type": "object"},
                 "cache_control": {"type": "ephemeral"}}
            ],
            "messages": [
                {"role": "user", "content": "intro"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "c1", "name": "add", "input": {"a": 1}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "c1", "content": "2"},
                    {"type": "text", "text": "continue",
                     "cache_control": {"type": "ephemeral", "ttl": "1h"}}
                ]}
            ]
        }),
    )
    .await;
    assert_eq!(sc, StatusCode::OK, "原生入口应 200: {body}");

    let reqs = server.received_requests().await.unwrap();
    let native: Vec<_> = reqs
        .iter()
        .filter(|r| r.url.path() == "/anthropic/v1/messages")
        .collect();
    assert_eq!(
        native.len(),
        1,
        "应打原生端点（实际: {:?}）",
        paths_of(&reqs)
    );
    let wire: Value = serde_json::from_slice(&native[0].body).expect("上游收到 JSON body");

    // ① system：TZ 恒单块数组（设计注释「block form so people can use extra_body for cache control」），
    //    断点=整段 system 末尾（两 system block 折叠，取末位标记值）。
    assert_eq!(
        wire["system"][0]["cache_control"],
        json!({"type": "ephemeral"}),
        "system 块应带 cache_control，wire: {wire}"
    );
    assert!(
        wire["system"][0]["text"]
            .as_str()
            .is_some_and(|t| t.contains("terse") && t.contains("helpful")),
        "system 文本应为两块折叠: {wire}"
    );
    // ② tools：按 IrTool 下标（唯一工具 → /tools/0）。
    assert_eq!(
        wire["tools"][0]["cache_control"],
        json!({"type": "ephemeral"}),
        "工具定义应带 cache_control: {wire}"
    );
    // ③ 消息：user(tool_result)+user(text) 在内核合并为一条 user 消息 → 标记落组内偏移 1；
    //    ttl 逐字透传。消息序 = [user(intro), assistant(tool_use), user(tool_result, text)]。
    assert_eq!(
        wire["messages"][2]["content"][0]["type"], "tool_result",
        "合并组首块应为 tool_result: {wire}"
    );
    assert!(
        wire["messages"][2]["content"][0]
            .get("cache_control")
            .is_none(),
        "未标记块不得带 cache_control: {wire}"
    );
    assert_eq!(
        wire["messages"][2]["content"][1]["cache_control"],
        json!({"type": "ephemeral", "ttl": "1h"}),
        "合并组内偏移 1 的 text 块应带 ttl 全值: {wire}"
    );
    // 未标记位置零污染。
    assert!(
        wire["messages"][0]["content"]
            .as_array()
            .is_some_and(|blocks| blocks.iter().all(|b| b.get("cache_control").is_none())),
        "首条消息不得被注入: {wire}"
    );
}

/// P2.3 命门（流式）：流式同径注入——SSE 出站请求体同样带 cache_control（CC 主用流式，此路不通则收益归零）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streaming_cache_control_injected_on_native_wire() {
    ensure_upstream_key();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/anthropic/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(anthropic_sse_body().into_bytes(), "text/event-stream"),
        )
        .mount(&server)
        .await;
    let app = bootstrap_app(&write_config(&server.uri())).await;

    let (sc, body) = post_sse(
        app,
        "/v1/messages",
        ("x-api-key", "gateway-vkey"),
        json!({
            "model": "mimo", "max_tokens": 64, "stream": true,
            "system": [{"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}],
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "ping", "cache_control": {"type": "ephemeral"}}
            ]}]
        }),
    )
    .await;
    assert_eq!(sc, StatusCode::OK, "流式原生入口应 200");
    assert!(body.contains("stream-native-ok"), "SSE 应贯通: {body}");

    let reqs = server.received_requests().await.unwrap();
    let wire: Value = serde_json::from_slice(&reqs[0].body).expect("上游收到 JSON body");
    assert_eq!(
        wire["system"][0]["cache_control"],
        json!({"type": "ephemeral"}),
        "流式出站 system 应带 cache_control: {wire}"
    );
    assert_eq!(
        wire["messages"][0]["content"][0]["cache_control"],
        json!({"type": "ephemeral"}),
        "流式出站消息块应带 cache_control: {wire}"
    );
}

/// P2.3 对照（安全侧）：无 anthropic provider 的翻译路（openai 协议）**绝不**注入——出站 chat 请求体
/// 全文不含 cache_control（指针打到 OpenAI 线格式上会污染请求，此为混协议安全闸的 wire 级实证）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cache_control_never_leaks_to_translation_wire() {
    ensure_upstream_key();
    let server = mock_upstream().await;
    let app = bootstrap_app(&write_config(&server.uri())).await;

    let (sc, body) = post_json(
        app,
        "/v1/messages",
        ("x-api-key", "gateway-vkey"),
        json!({
            "model": "solo", "max_tokens": 64,
            "system": [{"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}],
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "ping", "cache_control": {"type": "ephemeral"}}
            ]}]
        }),
    )
    .await;
    assert_eq!(
        sc,
        StatusCode::OK,
        "翻译路应照常 200（指针弃置不碍事）: {body}"
    );

    let reqs = server.received_requests().await.unwrap();
    let chat: Vec<_> = reqs
        .iter()
        .filter(|r| r.url.path() == "/v1/chat/completions")
        .collect();
    assert_eq!(chat.len(), 1, "应走翻译端点（实际: {:?}）", paths_of(&reqs));
    let raw = String::from_utf8(chat[0].body.clone()).expect("utf8");
    assert!(
        !raw.contains("cache_control"),
        "OpenAI 线格式不得出现 cache_control（混协议安全闸）: {raw}"
    );
}

/// 对照：messages + 无原生变体基名 → 回落翻译，落 `/v1/chat/completions`（不碰 `/anthropic`）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn messages_without_variant_falls_back_to_translation() {
    ensure_upstream_key();
    let server = mock_upstream().await;
    let app = bootstrap_app(&write_config(&server.uri())).await;

    let (sc, body) = post_json(
        app,
        "/v1/messages",
        ("x-api-key", "gateway-vkey"),
        json!({"model": "solo", "max_tokens": 64, "messages": [{"role": "user", "content": "ping"}]}),
    )
    .await;
    assert_eq!(sc, StatusCode::OK, "回落翻译入口应 200: {body}");

    let reqs = server.received_requests().await.unwrap();
    assert!(
        reqs.iter().any(|r| r.url.path() == "/v1/chat/completions"),
        "无变体应回落到 chat 翻译端点（实际: {:?}）",
        paths_of(&reqs)
    );
    assert!(
        !reqs
            .iter()
            .any(|r| r.url.path() == "/anthropic/v1/messages"),
        "无变体不应打 /anthropic 原生端点（实际: {:?}）",
        paths_of(&reqs)
    );
}
