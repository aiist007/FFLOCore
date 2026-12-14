//! 推理档位的 wire 级往返验证：**请求侧**（Chat 入口档位 → 上游请求体）+ **响应侧**（上游推理 token
//! 明细 → 下游 usage）。二者是同一件事的一来一回——选了档位，回来得看得见烧了多少。
//!
//! 背景：opencode 等 OpenAI 兼容客户端选推理档位（low/medium/high/max）时，`reasoning_effort` 走
//! Chat Completions **请求顶层**。该字段在 `fflocore-ir` 建模前会经 `#[serde(flatten)] extra` 落 Raw 扩展
//! → 无 scope 的 `extra_body::Always`，被注入路由/failover 链上**任意** provider——打到 anthropic 协议
//! 上游即非法顶层键 400（与 `ANTHROPIC_ONLY_EXTRA_KEYS` 记录的事故同族，方向相反）。
//!
//! 与单测的分工：`convert/openai_chat.rs` 的单测只验「wire → IR 节点」，`downgrade.rs` 只验
//! 「IR 节点 → TzCall 参数」，两者都**不发真 HTTP**、证明不了出站 wire 形。本套沿用
//! `protocol_native_live.rs` 的范式（wiremock 真 TCP 上游 + 真嵌入 TZ 内核 + `oneshot` 驱网关），
//! 在 wire 上实证「我们发什么」：
//!   1. openai 型上游 → 出站顶层 `reasoning_effort`（值原样，含厂商自定的 `max`）；
//!      同请求的未建模顶层键仍走 extra-body（两条路并存、互不吞并）；
//!   2. anthropic 型上游 → 出站**无** `reasoning_effort`，由 TZ 译为 `thinking:{type:adaptive}` +
//!      `output_config.effort`（这条是 400 事故的回归闸）；
//!   3. 响应侧对偶——上游回的推理 token 明细能不能到下游（TZ 归一 `Usage` 不单列，靠 `raw_usage`）；
//!   4. 档位折算三态（各家值域是不同子集，而该参数在 TZ 侧是整链一个值）：值域外的档位按链内交集
//!      折算到最近一档（`max`→`xhigh`）、值域内的原样下发、值域未知的不折算原样透传。
//!      值域数据取自 `config/discovery/overrides.toml` 的**实测**条目，非测试现编。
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

/// 上游 mock 的预置凭证（本测试二进制专用 env，避免与其它 e2e 套串味）。
const UPSTREAM_KEY: &str = "wiremock-effort-secret";
const UPSTREAM_KEY_ENV: &str = "MOCK_EFFORT_UPSTREAM_KEY";

/// 单进程内仅写一次该 env（edition 2024 下 `set_var` unsafe；同值幂等，`Once` 收紧写竞争窗口）。
fn ensure_upstream_key() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // SAFETY: 测试装置，仅此处写、写后不改；嵌入内核解析 provider 凭证时读。
        unsafe { std::env::set_var(UPSTREAM_KEY_ENV, UPSTREAM_KEY) };
    });
}

/// 两条同名不同协议的路由：`effort-chat`（openai 型，`/v1/`）+ `effort-native`（anthropic 型，
/// `/anthropic/v1/`）。同一个 Chat 入口请求打这两个别名，即可对比出站 wire 形。
fn write_config(uri: &str) -> String {
    let toml = format!(
        r#"
[models."effort-chat"]
routing = ["chat"]
[models."effort-chat".providers.chat]
type = "openai"
model_name = "effort-v1"
api_base = "{uri}/v1/"
api_key_location = "env::{UPSTREAM_KEY_ENV}"

# 档位折算用：provider 键 `sensenova` + 上游名 `deepseek-v4-flash` 命中 overrides.toml 实测值域
# （none/low/medium/high/xhigh，**无 max**）。别名刻意与生产同名，复刻真实暴露面。
[models."deepseek-v4-flash"]
routing = ["sensenova"]
[models."deepseek-v4-flash".providers.sensenova]
type = "openai"
model_name = "deepseek-v4-flash"
api_base = "{uri}/v1/"
api_key_location = "env::{UPSTREAM_KEY_ENV}"

# 一腿已知（sensenova 实测值域）+ 一腿未知（目录无此条目）的混合链：复刻 dev 活配置
# `deepseek-v4-flash`（opencode + 商汤）的形态，验「任一腿未知即整链不折算」。
[models."mixed-domain"]
routing = ["sensenova", "chat"]
[models."mixed-domain".providers.sensenova]
type = "openai"
model_name = "deepseek-v4-flash"
api_base = "{uri}/v1/"
api_key_location = "env::{UPSTREAM_KEY_ENV}"
[models."mixed-domain".providers.chat]
type = "openai"
model_name = "no-such-model-v0"
api_base = "{uri}/v1/"
api_key_location = "env::{UPSTREAM_KEY_ENV}"

# 值域未知的上游（目录无此模型条目）：验「不折算、原样透传」的零行为变更边界。
[models."unknown-domain"]
routing = ["chat"]
[models."unknown-domain".providers.chat]
type = "openai"
model_name = "no-such-model-v0"
api_base = "{uri}/v1/"
api_key_location = "env::{UPSTREAM_KEY_ENV}"

[models."effort-native"]
routing = ["native"]
[models."effort-native".providers.native]
type = "anthropic"
model_name = "effort-v1"
api_base = "{uri}/anthropic/v1/"
api_key_location = "env::{UPSTREAM_KEY_ENV}"
"#
    );
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("fflocore_effort_wire_{n}.toml"));
    std::fs::write(&path, toml).expect("write temp tz config");
    path.to_string_lossy().into_owned()
}

/// 起本地上游：openai chat + anthropic messages 两条 mock 路由。
async fn mock_upstream() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{
                "index": 0,
                "message": {"content": "chat-ok"},
                "finish_reason": "stop"
            }],
            // OpenAI 规范的推理明细：`completion_tokens` **已含** reasoning，明细是其子集而非加项。
            // 实测商汤/NIM 的 deepseek 均按此形状给（见 tests/live_reasoning_effort.rs 的实测记录）。
            "usage": {
                "prompt_tokens": 3,
                "completion_tokens": 9,
                "total_tokens": 12,
                "completion_tokens_details": {"reasoning_tokens": 7}
            }
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/anthropic/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_effort_1",
            "type": "message",
            "role": "assistant",
            "model": "effort-v1",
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
        "双协议配置应被嵌入内核加载为 ready"
    );
    build_router(state)
}

async fn post_json(app: Router, uri: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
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

/// 取上游收到的唯一一次某路径请求体（多命中/零命中都直接失败，避免断言打在错的那条上）。
async fn sole_upstream_body(server: &MockServer, want_path: &str) -> Value {
    let reqs = server.received_requests().await.unwrap();
    let hits: Vec<_> = reqs.iter().filter(|r| r.url.path() == want_path).collect();
    let paths: Vec<_> = reqs.iter().map(|r| r.url.path().to_string()).collect();
    assert_eq!(
        hits.len(),
        1,
        "应恰好命中一次 {want_path}（实际: {paths:?}）"
    );
    serde_json::from_slice(&hits[0].body).expect("上游请求体应是 JSON")
}

/// openai 型上游：Chat 入口的 `reasoning_effort` 走**原生参数**，出站落顶层同名键、值原样。
/// 同请求携一个未建模顶层键（`chat_template_kwargs`），验 extra-body 那条路没被改动带塌——
/// 两条路并存，且已建模字段不得被重复注入。
///
/// 注：本例是**契约锁**而非回归闸——建模前该字段经 extra-body 注入，在 openai 线上恰好也落顶层同名键
/// （「碰巧能用」），故新旧实现同样通过。它锁的是「改走原生参数后出站 wire 形不变」。真正有牙的回归闸
/// 是下面的 anthropic 例。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_reasoning_effort_lands_top_level_on_openai_upstream() {
    ensure_upstream_key();
    let server = mock_upstream().await;
    let app = bootstrap_app(&write_config(&server.uri())).await;

    let (sc, body) = post_json(
        app,
        "/v1/chat/completions",
        json!({
            "model": "effort-chat",
            "messages": [{"role": "user", "content": "ping"}],
            // 厂商自定档位名（deepseek 侧 `max`）：网关与 TZ 均不校验值域，原样下发。
            "reasoning_effort": "max",
            "chat_template_kwargs": {"thinking": true}
        }),
    )
    .await;
    assert_eq!(sc, StatusCode::OK, "chat 入口应 200: {body}");

    let sent = sole_upstream_body(&server, "/v1/chat/completions").await;
    assert_eq!(
        sent["reasoning_effort"],
        json!("max"),
        "出站应携顶层 reasoning_effort=max（原生参数路径）: {sent}"
    );
    assert_eq!(
        sent["chat_template_kwargs"]["thinking"],
        json!(true),
        "未建模顶层键仍应经 extra-body 注入（两条路并存）: {sent}"
    );
}

/// 档位折算回归闸：客户端送上游值域外的 `max` → 网关按链内交集折算为最近一档 `xhigh` 再下发。
///
/// 这是本方案要消灭的原始事故：opencode 对 `deepseek-v4` 硬编码 push 的 `max` 商汤不认（实测 400 原文
/// `should be one of: low, medium, high, xhigh, none`），修复前直穿上游 → 400 → 网关 502。
/// 值域来自 `config/discovery/overrides.toml` 的实测条目，**不是测试里现编的**——数据错了这条也会挂。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn out_of_domain_effort_folds_down_to_nearest_supported() {
    ensure_upstream_key();
    let server = mock_upstream().await;
    let app = bootstrap_app(&write_config(&server.uri())).await;

    let (sc, body) = post_json(
        app,
        "/v1/chat/completions",
        json!({
            "model": "deepseek-v4-flash",
            "messages": [{"role": "user", "content": "ping"}],
            "reasoning_effort": "max"
        }),
    )
    .await;
    assert_eq!(sc, StatusCode::OK, "折算后应正常出栈: {body}");

    let sent = sole_upstream_body(&server, "/v1/chat/completions").await;
    assert_eq!(
        sent["reasoning_effort"],
        json!("xhigh"),
        "值域外的 max 应折算为链内交集里的最近一档 xhigh（只降不升）: {sent}"
    );
}

/// 值域**内**的档位必须原样下发——折算只补越界，不得改写合法值。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn in_domain_effort_passes_through_untouched() {
    ensure_upstream_key();
    let server = mock_upstream().await;
    let app = bootstrap_app(&write_config(&server.uri())).await;

    let (sc, _) = post_json(
        app,
        "/v1/chat/completions",
        json!({
            "model": "deepseek-v4-flash",
            "messages": [{"role": "user", "content": "ping"}],
            "reasoning_effort": "high"
        }),
    )
    .await;
    assert_eq!(sc, StatusCode::OK);
    let sent = sole_upstream_body(&server, "/v1/chat/completions").await;
    assert_eq!(sent["reasoning_effort"], json!("high"), "合法值不得被改写");
}

/// 值域未知的上游 → 不折算、原样透传（零行为变更边界）。
/// 这条钉的是折算的**克制**：目录没覆盖到的地方不引入新行为，`max` 该穿过去就穿过去、由上游裁决。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_domain_passes_effort_through_unfolded() {
    ensure_upstream_key();
    let server = mock_upstream().await;
    let app = bootstrap_app(&write_config(&server.uri())).await;

    let (sc, _) = post_json(
        app,
        "/v1/chat/completions",
        json!({
            "model": "unknown-domain",
            "messages": [{"role": "user", "content": "ping"}],
            "reasoning_effort": "max"
        }),
    )
    .await;
    assert_eq!(sc, StatusCode::OK);
    let sent = sole_upstream_body(&server, "/v1/chat/completions").await;
    assert_eq!(
        sent["reasoning_effort"],
        json!("max"),
        "值域未知即不折算：原样透传，交上游裁决"
    );
}

/// 链上**任一腿**值域未知 → 整条链不折算（codex P1 回归闸）。
///
/// 反例正是这条闸要挡的：若按已知那条腿（商汤，无 `max`）取「交集」，`max` 会被折成 `xhigh` 并
/// **同时发给未知的那条腿**——`reasoning_effort` 在 TZ 侧是整链一个值，没有 per-provider 覆写。
/// 那条腿若恰好收 `max` 而拒 `xhigh`，折算就制造出本要消灭的 400。证不出每条腿都接受，就不动客户端的值。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn partially_known_chain_is_not_folded() {
    ensure_upstream_key();
    let server = mock_upstream().await;
    let app = bootstrap_app(&write_config(&server.uri())).await;

    let (sc, _) = post_json(
        app,
        "/v1/chat/completions",
        json!({
            "model": "mixed-domain",
            "messages": [{"role": "user", "content": "ping"}],
            "reasoning_effort": "max"
        }),
    )
    .await;
    assert_eq!(sc, StatusCode::OK);
    let sent = sole_upstream_body(&server, "/v1/chat/completions").await;
    assert_eq!(
        sent["reasoning_effort"],
        json!("max"),
        "混合链不得按已知那条腿折算——改写后的值同样会发给未知的那条腿: {sent}"
    );
}

/// anthropic 型上游（400 事故回归闸）：同一个 Chat 入口请求路由到 anthropic 协议 provider 时，
/// 出站**不得**出现顶层 `reasoning_effort`（该键在 Anthropic 线非法，注入即 400 → 网关转 502），
/// 而应由 TZ 译为 `thinking:{type:"adaptive"}` + `output_config.effort`。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_reasoning_effort_translated_not_injected_on_anthropic_upstream() {
    ensure_upstream_key();
    let server = mock_upstream().await;
    let app = bootstrap_app(&write_config(&server.uri())).await;

    let (sc, body) = post_json(
        app,
        "/v1/chat/completions",
        json!({
            "model": "effort-native",
            "messages": [{"role": "user", "content": "ping"}],
            // Anthropic 线 `max_tokens` 必填；TZ 仅对**已知**模型名兜默认值，测试模型名不在其表内，
            // 缺省会在出站前报错（拿不到 wire 形）。真实客户端本就带此字段。
            "max_tokens": 64,
            "reasoning_effort": "high"
        }),
    )
    .await;
    assert_eq!(sc, StatusCode::OK, "chat→anthropic 跨协议应 200: {body}");

    let sent = sole_upstream_body(&server, "/anthropic/v1/messages").await;
    assert!(
        sent.get("reasoning_effort").is_none(),
        "anthropic 线不得出现顶层 reasoning_effort（非法键，注入即 400）: {sent}"
    );
    assert_eq!(
        sent["thinking"]["type"],
        json!("adaptive"),
        "effort 应译为 adaptive thinking: {sent}"
    );
    assert_eq!(
        sent["output_config"]["effort"],
        json!("high"),
        "effort 应落 output_config.effort: {sent}"
    );
}

/// 响应侧对偶：上游回的 `completion_tokens_details.reasoning_tokens` 要能一路到下游客户端。
///
/// TZ 的归一 `Usage` **只有** input/output/cache/cost，不单列推理 token——修复前 `lift_usage` 硬编码 0，
/// 于是「思维链几千字、reasoning_tokens 显示 0」（本会话实测商汤时正是这个假象，一度误导了探针的判读）。
/// 修法：内核开 `include_raw_usage`，从 TZ 附带的各 provider **已解析** usage JSON 里取该字段。
///
/// 同时钉死计费口径不被带偏：OpenAI 语义下 `completion_tokens` 已含 reasoning，明细是子集不是加项。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upstream_reasoning_token_detail_reaches_downstream() {
    ensure_upstream_key();
    let server = mock_upstream().await;
    let app = bootstrap_app(&write_config(&server.uri())).await;

    let (sc, body) = post_json(
        app,
        "/v1/chat/completions",
        json!({
            "model": "effort-chat",
            "messages": [{"role": "user", "content": "ping"}]
        }),
    )
    .await;
    assert_eq!(sc, StatusCode::OK, "{body}");
    assert_eq!(
        body["usage"]["completion_tokens_details"]["reasoning_tokens"].as_u64(),
        Some(7),
        "上游推理明细应透到下游（修复前恒 0）: {body}"
    );
    assert_eq!(
        body["usage"]["completion_tokens"].as_u64(),
        Some(9),
        "completion_tokens 已含 reasoning：补明细不得把它改大（否则计费翻倍）: {body}"
    );
}
