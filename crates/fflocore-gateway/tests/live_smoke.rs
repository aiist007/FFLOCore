//! P1.7b live 冒烟闸（入仓可复现）—— 持 key 第三方 provider 经**真实网关 + 真实上游**的 chat 往返。
//!
//! 与 `e2e_conformance.rs`（离线 dummy 切片）互补：那套证「跨协议一致 + 杀主 fallback + reasoning 往返」的
//! **逻辑**正确（无网络、无 key）；本套证 4 个持 key provider 的**真实可达性 + key 有效性 + 端到端往返**，
//! 即 P1.7 退出门「live 行」的可复现化——把此前靠未跟踪 `cold_probe` + 文档实测的人工留证，沉淀为
//! 仓内 env-gated 自动化用例（来源：`docs/p1.7b-nvidia-minimax-retest.md` §3 终态表）。
//!
//! **默认跳过**（`#[ignore]`）：`cargo test` 不触发（无网络/无 key 也全绿）；显式复现：
//!   `cargo test -p fflocore-gateway --test live_smoke -- --ignored --nocapture`
//! 每个用例**缺对应 key env 即自跳过**（打印提示后返回、不失败），故只持部分 key 也能按需复现单家。
//!
//! **凭证红线**：key 仅来自进程 env（矩阵只存 `env::<VAR>` 变量名）；本文件**不含任何 key 值**。
//! 加载 `config/providers.toml`（矩阵金样本），客户端模型名 = 矩阵 alias：
//!   - `mimo-v2.5-pro`     ← `MIMO_API_KEY`（小米 MiMo，xiaomimimo.com；结构化 reasoning）
//!   - `Minimax-M3`        ← `XYMINIMAX_API_KEY`（第三方 mimimax.cn，reasoning 内联 `<think>` 纯文本透传）
//!   - `deepseek-v4-flash` ← `SENSENOVA_API_KEY`(主) / `NVIDIA_API_KEY`(备)（单模型多 provider 回退链）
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

/// 矩阵金样本配置（TZ 凭证调用期惰性解析，故无 key 也能 boot 为 ready）。
fn matrix_config() -> GatewayConfig {
    GatewayConfig {
        tensorzero_config: Some(
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/providers.toml").to_string(),
        ),
        ..Default::default()
    }
}

/// 装配真实嵌入内核 + 矩阵配置的网关 app。
async fn matrix_app() -> Router {
    let state = AppState::bootstrap(&matrix_config()).await;
    assert_eq!(
        state.kernel_status(),
        "ready",
        "矩阵配置 config/providers.toml 应被嵌入内核加载为 ready"
    );
    build_router(state)
}

/// 任一 env 变量有非空值即视为「key 在场」（用于 live 用例的自跳过判据）。
fn any_key_present(vars: &[&str]) -> bool {
    vars.iter().any(|v| {
        std::env::var(v)
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
    })
}

/// 经 `/v1/chat/completions` 打一轮真实往返，断言 200 + 非空 assistant 文本（= 端到端 live 往返成功）。
async fn assert_chat_roundtrip(model: &str) {
    let app = matrix_app().await;
    let req = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("authorization", "Bearer live-smoke")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": model,
                "messages": [{"role": "user", "content": "只回一个词：pong"}]
            }))
            .unwrap(),
        ))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    assert_eq!(
        status,
        StatusCode::OK,
        "{model} live 往返应 200（key 在场即须真往返成功；非 200 = key 失效/端点变更/上游故障）: {body}"
    );
    let text = body["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or_default();
    assert!(
        !text.trim().is_empty(),
        "{model} 应回非空 assistant 文本: {body}"
    );
    eprintln!("[live] {model} ✅ 往返成功；assistant 文本前 80 字符: {text:.80}");
}

/// 小米 MiMo（结构化 reasoning → 按协议拆块）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "live: 需 MIMO_API_KEY + 网络；默认跳过，用 --ignored 显式复现"]
async fn live_mimo_chat_roundtrip() {
    if !any_key_present(&["MIMO_API_KEY"]) {
        eprintln!("[live] 跳过 mimo-v2.5-pro：MIMO_API_KEY 未设");
        return;
    }
    assert_chat_roundtrip("mimo-v2.5-pro").await;
}

/// MiniMax（第三方 mimimax.cn；reasoning 内联 `<think>`，网关如实透传为纯文本）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "live: 需 XYMINIMAX_API_KEY + 网络；默认跳过，用 --ignored 显式复现"]
async fn live_minimax_chat_roundtrip() {
    if !any_key_present(&["XYMINIMAX_API_KEY"]) {
        eprintln!("[live] 跳过 Minimax-M3：XYMINIMAX_API_KEY 未设");
        return;
    }
    assert_chat_roundtrip("Minimax-M3").await;
}

/// `deepseek-v4-flash` 单模型多 provider 回退链（商汤主 / nvidia 备）：
/// 任一上游 key 在场即应往返成功（缺主则 TZ 按 routing 自动回退到备）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "live: 需 SENSENOVA_API_KEY 或 NVIDIA_API_KEY + 网络；默认跳过，用 --ignored 显式复现"]
async fn live_deepseek_v4_flash_failover_chain_roundtrip() {
    if !any_key_present(&["SENSENOVA_API_KEY", "NVIDIA_API_KEY"]) {
        eprintln!("[live] 跳过 deepseek-v4-flash：SENSENOVA_API_KEY / NVIDIA_API_KEY 均未设");
        return;
    }
    assert_chat_roundtrip("deepseek-v4-flash").await;
}

/// P2b.6 真投递验证（手动）：飞书机器人是否真接受我们的签名/payload（业务码 0）。
/// 缺 env 自跳（不挂 CI）。复现：
///   `FFLOCORE_LIVE_FEISHU_URL=... [FFLOCORE_LIVE_FEISHU_SECRET=...] \
///    cargo test -p fflocore-gateway --test live_smoke live_feishu_webhook -- --ignored --nocapture`
#[tokio::test]
#[ignore = "live: 需 FFLOCORE_LIVE_FEISHU_URL + 网络；默认跳过，用 --ignored 显式复现"]
async fn live_feishu_webhook() {
    let Ok(url) = std::env::var("FFLOCORE_LIVE_FEISHU_URL") else {
        eprintln!("[live] 跳过 feishu webhook：FFLOCORE_LIVE_FEISHU_URL 未设");
        return;
    };
    let secret = std::env::var("FFLOCORE_LIVE_FEISHU_SECRET").ok();
    let poster = std::sync::Arc::new(fflocore_metering::ReqwestPoster::new());
    let notifier = fflocore_metering::WebhookNotifier::new(
        fflocore_metering::WebhookFlavor::Feishu,
        url,
        secret,
        poster,
        fflocore_metering::RetryPolicy::default(),
    );
    // 直连同步投递并断言送达（codex 复核 P3）：notify() 是 fire-and-forget、把失败转 warn，
    // live 验证无法据此判断飞书是否真接受了签名/payload；deliver_once 返回可观测结果，业务码非 0 即 fail。
    let result = notifier
        .deliver_once(fflocore_metering::BudgetAlert {
            org_id: "live-test".into(),
            scope_level: "team".into(),
            scope_id: "eng".into(),
            budget_id: "live-test:team:eng".into(),
            spent: "85.00".into(),
            amount: "100.00".into(),
        })
        .await;
    assert!(
        result.is_ok(),
        "飞书应接受签名/payload 并回业务码 0；实际投递失败: {}",
        result.unwrap_err()
    );
    eprintln!("[live] 飞书 webhook 投递成功（业务码 0）——签名/payload 已被上游接受");
}
