//! anthropic 线 `max_tokens` 兜底回填的出站 wire 验证。
//!
//! 缺口：Anthropic 协议 `max_tokens` **必填**，而 OpenAI Chat Completions 入口该字段**可选**。客户端不带时，
//! TZ 的 anthropic 适配只能查它自己的硬编码前缀表兜底（`get_default_max_tokens`，只认到 `claude-opus-4-6`
//! 一代），**表外的名字直接返回 Err** —— 请求在出栈前就失败，网关泛化成 502「上游推理暂不可用」。
//!
//! 暴露面不是假想：`config/providers.toml` 的 `claude-sonnet-5`（以及 claude-opus-5 / claude-fable-5）都是
//! `type = "anthropic"` + 同名 `model_name`，全不匹配那张表的任何前缀；这些别名可被 OpenAI 风格客户端经
//! `/v1/chat/completions` 直接调用。一切第三方 anthropic 兼容上游（自定义模型名）同理。
//!
//! 修法在网关侧而非等 TZ 更新表：TZ 是 git 依赖、表随其版本走，而**我们自己的 capability 目录已经有这些
//! 模型的 `max_output`**（种子库 models.dev 快照）。故 `load_model_catalog` 预算出「anthropic 线别名 →
//! max_output」表，入口在客户端没带 `max_tokens` 时按表回填。只覆盖 anthropic 线——非 anthropic 协议
//! 不填即「按上游默认」，凭空塞上限是行为变更。
//!
//! 本套沿用 `protocol_native_live.rs` 的范式（wiremock 真 TCP 上游 + 真嵌入 TZ 内核 + `oneshot` 驱网关），
//! 在 wire 上钉死两侧：**目录有值 → 回填且 200**、**客户端显式给了 → 不覆盖**。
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

/// 种子库 `(anthropic, claude-sonnet-5)` 的 `limit.output`（crates/fflocore-discovery/data/models.dev.json）。
/// 回填值即取自此——断言写死是有意的：种子改了这里就该一起改，别让「回填了个别的数」悄悄溜过。
const CLAUDE_SONNET_5_MAX_OUTPUT: u64 = 128_000;

const UPSTREAM_KEY: &str = "wiremock-maxtok-secret";
const UPSTREAM_KEY_ENV: &str = "MOCK_MAXTOK_UPSTREAM_KEY";

/// 单进程内仅写一次该 env（edition 2024 下 `set_var` unsafe；同值幂等，`Once` 收紧写竞争窗口）。
fn ensure_upstream_key() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // SAFETY: 测试装置，仅此处写、写后不改；嵌入内核解析 provider 凭证时读。
        unsafe { std::env::set_var(UPSTREAM_KEY_ENV, UPSTREAM_KEY) };
    });
}

/// 两条 anthropic 型路由，差别只在上游模型名认不认得：
/// - `claude-sonnet-5`：provider 键 `anthropic` + 同名上游 → capability 目录（种子库）解析得出 max_output；
///   同时它**不在** TZ `get_default_max_tokens` 的前缀表内——正是生产暴露面的复刻。
/// - `unknown-native`：目录也不认的名字 → 无回填值，验「不臆造数字」（行为同现状）。
fn write_config(uri: &str) -> String {
    let toml = format!(
        r#"
[models."claude-sonnet-5"]
routing = ["anthropic"]
[models."claude-sonnet-5".providers.anthropic]
type = "anthropic"
model_name = "claude-sonnet-5"
api_base = "{uri}/anthropic/v1/"
api_key_location = "env::{UPSTREAM_KEY_ENV}"

[models."unknown-native"]
routing = ["anthropic"]
[models."unknown-native".providers.anthropic]
type = "anthropic"
model_name = "no-such-model-v0"
api_base = "{uri}/anthropic/v1/"
api_key_location = "env::{UPSTREAM_KEY_ENV}"
"#
    );
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("fflocore_maxtok_wire_{n}.toml"));
    std::fs::write(&path, toml).expect("write temp tz config");
    path.to_string_lossy().into_owned()
}

async fn mock_upstream() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/anthropic/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_maxtok_1",
            "type": "message",
            "role": "assistant",
            "model": "claude-sonnet-5",
            "content": [{"type": "text", "text": "native-ok"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 3, "output_tokens": 2}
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
        "配置应被嵌入内核加载为 ready"
    );
    build_router(state)
}

async fn post_chat(app: Router, body: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("authorization", "Bearer gateway-vkey")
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

/// 取上游收到的唯一一次 messages 请求体（多命中/零命中都直接失败）。
async fn sole_upstream_body(server: &MockServer) -> Value {
    let reqs = server.received_requests().await.unwrap();
    let hits: Vec<_> = reqs
        .iter()
        .filter(|r| r.url.path() == "/anthropic/v1/messages")
        .collect();
    assert_eq!(hits.len(), 1, "应恰好命中一次 /anthropic/v1/messages");
    serde_json::from_slice(&hits[0].body).expect("上游请求体应是 JSON")
}

/// 回归闸：Chat 入口**不带** `max_tokens` 打 anthropic 型上游 → 网关按目录 max_output 回填，请求成功出栈。
/// 修复前此例 502（TZ 的前缀表不认 `claude-sonnet-5`，请求在出栈前 Err、根本到不了上游）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_without_max_tokens_backfills_from_catalog_on_anthropic_upstream() {
    ensure_upstream_key();
    let server = mock_upstream().await;
    let app = bootstrap_app(&write_config(&server.uri())).await;

    let (sc, body) = post_chat(
        app,
        json!({
            "model": "claude-sonnet-5",
            "messages": [{"role": "user", "content": "ping"}]
        }),
    )
    .await;
    assert_eq!(
        sc,
        StatusCode::OK,
        "不带 max_tokens 打 anthropic 线不应 502（应由网关回填）: {body}"
    );

    let sent = sole_upstream_body(&server).await;
    assert_eq!(
        sent["max_tokens"].as_u64(),
        Some(CLAUDE_SONNET_5_MAX_OUTPUT),
        "出站 max_tokens 应为目录 max_output: {sent}"
    );
}

/// 客户端显式给了 `max_tokens` → 原样下发，回填不得覆盖（回填只补缺，不改客户端意图）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_max_tokens_is_not_overridden_by_backfill() {
    ensure_upstream_key();
    let server = mock_upstream().await;
    let app = bootstrap_app(&write_config(&server.uri())).await;

    let (sc, body) = post_chat(
        app,
        json!({
            "model": "claude-sonnet-5",
            "messages": [{"role": "user", "content": "ping"}],
            "max_tokens": 256
        }),
    )
    .await;
    assert_eq!(sc, StatusCode::OK, "显式 max_tokens 应 200: {body}");

    let sent = sole_upstream_body(&server).await;
    assert_eq!(
        sent["max_tokens"].as_u64(),
        Some(256),
        "客户端显式值必须原样下发、不被目录值盖掉: {sent}"
    );
}

/// 目录也不认的上游名 → 无回填值，行为同现状（不臆造数字）。
/// 这条钉的是「回填的边界」：修复只填我们**真知道**的，不知道就让上游/TZ 按原有语义裁决。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_model_gets_no_invented_default() {
    ensure_upstream_key();
    let server = mock_upstream().await;
    let app = bootstrap_app(&write_config(&server.uri())).await;

    let (sc, _body) = post_chat(
        app,
        json!({
            "model": "unknown-native",
            "messages": [{"role": "user", "content": "ping"}]
        }),
    )
    .await;
    assert_eq!(
        sc,
        StatusCode::BAD_GATEWAY,
        "目录无 max_output 时不回填：仍走 TZ 原有语义（其前缀表也不认 → 出栈前 Err → 502）"
    );
    let reqs = server.received_requests().await.unwrap();
    assert!(
        reqs.is_empty(),
        "请求在出栈前失败，不应有任何上游命中: {:?}",
        reqs.iter().map(|r| r.url.path()).collect::<Vec<_>>()
    );
}
