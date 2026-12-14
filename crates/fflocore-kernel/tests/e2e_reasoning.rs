//! P1.7b · #27946 reasoning 跨轮回传回归 —— 端到端（真实嵌入内核 + dummy reasoner，离线、无 key）。
//!
//! 接在 `src/reasoning/*`（IR 层 strip 决策单测）与 `src/downgrade.rs`（IR→TzCall 字节级 strip 内容单测）
//! 之上，验「`strip_history` → 降级出栈 → **真实 TZ 推理**」整链集成：
//!   - 开关 OFF（legacy）/ ON（strip 侧 + keep 侧）三分支，携历史 reasoning 的多轮请求都能经真实 TZ 成功返回，
//!     即 strip→降级产出的请求对真实 TZ 合法、整链不破（无回归）；
//!   - dummy reasoner 响应的 Thought 经 `lift` 上栈为 IR Reasoning 输出节点（响应侧 reasoning 往返可观测）。
//!
//! ⚠️ 离线边界：stock dummy provider **来者不拒**，无法复现 #27946 真实失败态（某 provider 收到外来 reasoning
//! 报错）——那需真实 R1 / o 系列上游（P1.7b live，需 key）。故本套验**整链集成成功 + 响应往返**，
//! 字节级 strip 内容由 `downgrade.rs` 单测把关，二者互补构成 #27946 的完整离线防线。
//!
//! ⚠️ 嵌入内核要求多线程 runtime（`block_in_place`，见 `TensorZeroKernel::embedded`）。

use std::path::Path;

use fflocore_ir::{
    IrContentPart, IrInputItem, IrOutputItem, IrReasoningNode, IrRequest, IrResponse, Role,
};
use fflocore_kernel::{KernelOutput, KernelRequest, ReliabilityKernel, Route, TensorZeroKernel};
use fflocore_types::ProviderId;

fn reasoner_cfg() -> &'static Path {
    Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/reasoner.toml"
    ))
}

/// 单轮 user 请求（model_hint = 目标模型名，同时作 `Route::Model` 路由句柄）。
fn single_user(model: &str, text: &str) -> IrRequest {
    IrRequest {
        model_hint: Some(model.to_string()),
        input: vec![IrInputItem::Message {
            role: Role::User,
            content: vec![IrContentPart::Text { text: text.into() }],
        }],
        ..Default::default()
    }
}

/// 多轮 IR：历史 assistant 明文 reasoning（#27946 的回传对象）+ 当轮 user 问题。
fn multi_turn_with_history(model: &str) -> IrRequest {
    IrRequest {
        model_hint: Some(model.to_string()),
        input: vec![
            IrInputItem::Reasoning(IrReasoningNode {
                text: Some("上一轮思维链…".into()),
                encrypted: None,
                signature: None,
                origin_provider: ProviderId("deepseek".into()),
                redacted: false,
            }),
            IrInputItem::Message {
                role: Role::User,
                content: vec![IrContentPart::Text {
                    text: "继续".into(),
                }],
            },
        ],
        ..Default::default()
    }
}

/// 经真实嵌入内核 `infer`（非流式）跑一轮：`strip` 即 `KernelRequest.strip_reasoning_history`。
async fn infer_nonstreaming(
    kernel: &TensorZeroKernel,
    ir: IrRequest,
    route: &str,
    strip: bool,
) -> IrResponse {
    let mut req = KernelRequest::new(Route::Model(route.to_string()), ir);
    req.strip_reasoning_history = strip;
    match kernel.infer(req).await.expect("非流式推理应成功") {
        KernelOutput::NonStreaming(r) => r,
        KernelOutput::Streaming(_) => panic!("非流式请求应返回 NonStreaming"),
    }
}

fn has_reasoning_output(resp: &IrResponse) -> bool {
    resp.output
        .iter()
        .any(|o| matches!(o, IrOutputItem::Reasoning(_)))
}

/// 响应侧 reasoning 往返：dummy reasoner 的 Thought("hmmm") 应经 `lift` 上栈为 IR Reasoning 输出节点。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reasoner_response_thought_lifts_to_ir_reasoning() {
    let kernel = TensorZeroKernel::embedded(reasoner_cfg())
        .await
        .expect("构建嵌入内核应成功（零 infra）");
    let resp = infer_nonstreaming(
        &kernel,
        single_user("deepseek-reasoner-dummy", "hi"),
        "deepseek-reasoner-dummy",
        false,
    )
    .await;
    assert!(
        has_reasoning_output(&resp),
        "dummy reasoner 响应的 Thought 应经 lift 上栈为 IR Reasoning 输出: {:?}",
        resp.output
    );
}

/// 开关 OFF（legacy 字节回退）：携历史 reasoning 的多轮请求经真实 TZ 成功返回（整链不破）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn strip_off_legacy_passthrough_through_real_tz() {
    let kernel = TensorZeroKernel::embedded(reasoner_cfg())
        .await
        .expect("构建嵌入内核应成功");
    let resp = infer_nonstreaming(
        &kernel,
        multi_turn_with_history("deepseek-reasoner-dummy"),
        "deepseek-reasoner-dummy",
        false,
    )
    .await;
    assert!(
        !resp.id.is_empty(),
        "开关关：携历史 reasoning 的多轮请求应经真实 TZ 成功返回（legacy）"
    );
}

/// 开关 ON · strip 侧（deepseek-reasoner ⇒ StripText）：历史明文 reasoning 被剥离 → 降级跳过 Thought →
/// 真实 TZ 仍接受并返回（strip→降级→真实 TZ 整链集成成功；字节级内容由 `downgrade.rs` 单测把关）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn strip_on_strip_side_redacts_yet_real_tz_accepts() {
    let kernel = TensorZeroKernel::embedded(reasoner_cfg())
        .await
        .expect("构建嵌入内核应成功");
    let resp = infer_nonstreaming(
        &kernel,
        multi_turn_with_history("deepseek-reasoner-dummy"),
        "deepseek-reasoner-dummy",
        true,
    )
    .await;
    assert!(
        !resp.id.is_empty(),
        "开关开 strip 侧：剥离历史 reasoning 后真实 TZ 仍成功返回"
    );
}

/// 开关 ON · keep 侧（doubao-thinking ⇒ Keep）：历史 reasoning 保留回传 → 真实 TZ 接受并返回
///（证明 enabled=true 并非一律剥离，keep 侧不误剥、不破链）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn strip_on_keep_side_retains_yet_real_tz_accepts() {
    let kernel = TensorZeroKernel::embedded(reasoner_cfg())
        .await
        .expect("构建嵌入内核应成功");
    let resp = infer_nonstreaming(
        &kernel,
        multi_turn_with_history("doubao-thinking-dummy"),
        "doubao-thinking-dummy",
        true,
    )
    .await;
    assert!(
        !resp.id.is_empty(),
        "开关开 keep 侧：保留历史 reasoning 真实 TZ 仍成功返回"
    );
}
