//! L0 四协议入口处理器（task-list P1.5）。
//!
//! 每入口统一链路：**解析请求体 → `convert::*::to_ir` 归一化进中立 IR → `kernel.infer` 经 L4 推理
//! （IR 降级出栈 + fallback 全在内核内部）→ `convert::*::from_ir_response` 合成回各自协议响应**。
//! 四入口共用同一 IR 枢纽（hub-and-spoke，O(M+N)），补 TensorZero「入口仅 OpenAI 兼容」硬缺口。
//!
//! P1.5a：**非流式**端到端 + 鉴权头三制式解析（L0 职责）+ 错误信封 + 路由句柄装配。
//! P1.5b：**SSE 流式（无状态线）** —— OpenAI Chat（`data: chunk` + `[DONE]`）/ Gemini（`alt=sse` 部分响应）；
//! 内核把 TZ chunk 流上栈为中立 `IrChunkStream`（决策 A 响应侧对偶的流式形态）。
//! P1.5c（本卡）：**SSE 流式（事件型线）** —— Anthropic（`message_start`…`message_stop`）/ Responses
//! （`response.created`…`response.completed`，含 `output_text` 流式合成）各由状态机合成器经 `scan` 逐 chunk 出帧。
//! **四协议至此非流式 + 流式双线全通。**
//!
//! 鉴权边界（§P1.5）：L0 仅**解析** VirtualKey（OpenAI `Bearer` / Anthropic `x-api-key` /
//! Gemini `x-goog-api-key`）并记录方案供 L5 归因；真实租户校验/限流执行点留 P2，
//! header→上游凭证映射留 P1.3。故本期不据头注入 `KernelRequest.credentials`（dummy/固定 key 直通）。

use std::collections::HashMap;
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::OnceLock;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{
        IntoResponse, Response,
        sse::{Event, Sse},
    },
};
use fflocore_ir::convert::anthropic::MessagesRequest;
use fflocore_ir::convert::gemini::GenerateContentRequest;
use fflocore_ir::convert::openai_chat::ChatRequest;
use fflocore_ir::convert::openai_responses::ResponsesRequest;
use fflocore_ir::convert::{ConvError, SseFrame, anthropic, gemini, openai_chat, openai_responses};
use fflocore_ir::{
    FinishReason, IrContentPart, IrDelta, IrInputItem, IrLimits, IrOutputItem, IrRequest,
    IrResponse, IrResponseAccumulator, IrStreamChunk, IrUsage,
};
use fflocore_kernel::{
    ClientSecretString, IrChunkStream, KernelError, KernelOutput, KernelRequest, ReliabilityKernel,
    Route,
};
use fflocore_types::{AuthScheme, OrgId, VirtualKeyId};
use futures::{Stream, StreamExt};
use serde_json::json;

use fflocore_audit::{AuditEvent, AuditResult};
use fflocore_genmedia::{
    AudioGenerationRequest, ImageGenerationRequest, InputImage, VideoGenerationProvider,
    VideoGenerationRequest,
};
use fflocore_metering::{
    AdaptiveRateGate, AdaptiveVerdict, BillingDimension, BudgetContext, BudgetReservation,
    Decision, MeteringSink, RateLimitContext, RateLimitGate, RateLimitVerdict, RateMetric,
    UpstreamVerdict, UsageEvent,
};
use fflocore_retention::{InferenceRecord, RetentionSink, RetentionTier, prompt_fingerprint};

use crate::auth::{AuthError, TenantContext};
use crate::exact_cache;
use crate::state::{AppState, CredentialError, GenMediaModelSets, GenMediaState, KernelSlot};
use fflocore_observability::names;

mod handlers;
pub use handlers::*;

mod ops;
pub use ops::*;

// 企业 P1（plan W4/W5/W6，契约 D4/D5/D6）：org/join + org/profile + audit/events。
mod enterprise;
pub use enterprise::*;

mod genmedia;
pub use genmedia::*;

// ───────────────────────── 共用链路 ─────────────────────────

/// 非流式入口共用：取内核句柄 → 装配路由句柄 + tags → `infer` → 取回中立 `IrResponse`。
/// （是否流式由各入口在调用前分流：`true` 走 `open_stream` + 各协议 SSE 合成器。）
///
/// 把租户维记到**当前 span 属性**（P3a.2）：高基数维（org/team/project/vkey）放 span 属性而非
/// metric label（span 可承高基数；归因细分留追踪侧）。供 [`run_inference`]/[`open_stream`] 共用。
/// 入站 / 注入的请求 id header（app.rs `SetRequestIdLayer` 保证存在）；作留存 trace_id 的默认回退。
const REQUEST_ID_HEADER: &str = "x-request-id";

/// 当前 `inference` span 的 W3C trace_id（仅装了 OTLP layer 才有效）；未装 → INVALID → `None`
/// （调用方回退 `x-request-id`）。守 ADR 0003 D5/D6：默认（非 OTLP）部署留存行 trace_id 也须非空。
fn current_w3c_trace_id() -> Option<String> {
    use opentelemetry::trace::{TraceContextExt, TraceId};
    use tracing_opentelemetry::OpenTelemetrySpanExt;
    let tid = tracing::Span::current()
        .context()
        .span()
        .span_context()
        .trace_id();
    (tid != TraceId::INVALID).then(|| tid.to_string())
}

/// `FinishReason` → 规范 snake_case 串（显式穷举、不用 `Debug`——对齐 metering `provenance_str` 教训）。
fn finish_reason_str(fr: fflocore_ir::FinishReason) -> &'static str {
    use fflocore_ir::FinishReason::{ContentFilter, Length, Stop, ToolCalls};
    match fr {
        Stop => "stop",
        Length => "length",
        ToolCalls => "tool_calls",
        ContentFilter => "content_filter",
    }
}

/// 非流式内容留存上下文（P3b.1/2）。须在 [`run_inference`] 的 `KernelRequest::new`（move `model`/`ir`）
/// **之前**构造：`tier` 按 org 解析（off → 根本不建 ctx）；`request` 仅 full 档此刻 clone `ir`
/// （gate 避免 metadata 档白拷大请求体）。响应内容（`response`）在 NonStreaming arm 按 tier 捕获。
struct NonStreamRetentionCtx {
    sink: Arc<dyn RetentionSink>,
    org_id: String,
    team_id: String,
    project_id: String,
    virtual_key_id: String,
    /// effective model（路由后实际调用的）——计费/留存口径一致。
    model: String,
    /// P3③ L3 路由决策串（`to_record_string`：未改写=入口 model；改写=`kind:from→to`；shadow=`shadow:from→would`）。
    route_decision: String,
    tier: RetentionTier,
    request: Option<IrRequest>,
    /// 审计 F11：捕获时该 org 的 guardrail PII 脱敏是否真实生效（`redacts_pii`；无 guardrail = false）。
    redacted_at_capture: bool,
    /// P5.2b·F9.3.2 去重：**摄入期**从 `ir` 算的归一化 prompt SHA-256（move ir 前算，全档可用——与
    /// 仅 full 档填的 `request` 解耦；metadata 档无 request 仍有指纹）。
    prompt_fingerprint: String,
    /// 客户端会话 id（空串 = 本请求未采到）。per-session 归集的键。
    session_id: String,
    /// 客户端子代理名（空串 = 未采到 / 非子代理请求）。
    subagent: String,
}

/// 把租户四维记进当前 span（`org` / `team` / `project` / `vkey`）。
///
/// ⚠️ `vkey` 记的是 **id**（`vk_` + 22 位 base62 的不透明主键），**不是** `sk_` 明文密钥——凭据在网关侧
/// 只以 `key_hash`（SHA-256）存在，明文不入 span / 缓存键 / 库。id 的非密性是**刻意**的：它与审计 actor、
/// 计费账本、限流归因共用同一个关联键（见 `tenant_admin::generate_vkey_id` 的 doc）。
/// **别把这里「脱敏」成前缀或哈希**——那会拆掉这条关联链，是净损失。
fn record_tenant_span_fields(t: &TenantContext) {
    let span = tracing::Span::current();
    span.record("org", t.org_id.0.as_str());
    span.record("team", t.team_id.0.as_str());
    span.record("project", t.project_id.0.as_str());
    span.record("vkey", t.virtual_key_id.0.as_str());
}

/// P3③ L3：把路由决策记进当前 inference span 属性 + 发指标（挂 P3a 设施）。
///
/// **基数纪律**：metric label 只用有界 `kind`/`outcome`/`reason`/`tier`——model 名 / 类别名 / 租户**绝不**
/// 当 label（归因走 span 属性 + retention `route_decision`）。span 属性可含 model/类别名（非 metric 基数）。
/// F13（审计 R12 余项）：路由后白名单复检。authorize 只校验**入口** model（[`TenantContext::permits`]），
/// live 重路由可能把请求改写到该 vkey `allowed_models` 之外的模型——放行即越权面（路由规则越过密钥
/// 限权）。复检不过 → 丢弃重路由、回落 requested（已过 authorize；遵 ADR 0007 D4「决策永不致请求
/// 失败」），`fallback_reason=whitelist_denied` 走既有 `ROUTING_FALLBACK_TOTAL` 留痕。
/// tenant=None（passthrough 无鉴权）无白名单语义 → 原样放行；effective==requested 恒安全免查。
fn enforce_model_whitelist(
    d: fflocore_routing::RouteDecision,
    requested_model: &str,
    tenant: Option<&TenantContext>,
) -> fflocore_routing::RouteDecision {
    let Some(t) = tenant else { return d };
    if d.effective_model == requested_model || t.allows_model(&d.effective_model) {
        return d;
    }
    tracing::warn!(
        requested = %requested_model,
        rerouted = %d.effective_model,
        "路由改写目标不在 vkey 白名单，回落入口模型（F13）"
    );
    let mut fallback = fflocore_routing::RouteDecision::passthrough(requested_model);
    fallback.kind = fflocore_routing::DecisionKind::Fallback;
    fallback.fallback_reason = Some(fflocore_routing::FallbackReason::WhitelistDenied);
    fallback
}

/// 路由改写后的**预算可计价复检**（`run_inference` / `open_stream` 共用，`enforce_model_whitelist` 之后）——
/// 补上 preadmit（用**入口**模型判 F10 可计价闸）与实发模型（**effective**）之间的洞：org 有预算但改写目标
/// 不可计价（无价 / 跨币种）→ 成本 cost=NULL 逃逸预算 SUM、永不触硬阈（preadmit 只判了入口）。回落入口模型
/// （已过 preadmit 全部闸），符合 ADR 0007 D4「路由决策永不致请求失败」。未改写（effective==requested）或
/// 无预算 org → 直接返回、零副作用（`reroute_priceable` 只读 budgets_for、仅改写真发生时触发）。
///
/// 注：**不**在此判「改写目标是否存在于目录」——热路径无可靠的模型存在性查询（`single_provider_for` /
/// `primary_provider_for` 都对混链模型返回 None、会误伤合法改写）；悬空 target 由内核 UnknownModel→404
/// （P0.3）兜底，其根治属 admin 写路由/删模型时的**写侧**反向引用校验（另议、不在热路径）。
async fn sanitize_rewrite(
    state: &AppState,
    slot: &KernelSlot,
    decision: fflocore_routing::RouteDecision,
    requested_model: &str,
    tenant: Option<&TenantContext>,
) -> fflocore_routing::RouteDecision {
    let eff = decision.effective_model.clone();
    if eff == requested_model {
        return decision;
    }
    // org 有预算却不可计价（含跨币种）→ 逃逸预算 SUM。无副作用查询、仅改写时触发。
    if let (Some(gate), Some(t)) = (state.budget_gate(), tenant) {
        let bctx = BudgetContext {
            org: t.org_id.clone(),
            team: t.team_id.clone(),
            project: t.project_id.clone(),
            vkey: t.virtual_key_id.clone(),
            model: eff.clone(),
            provider: slot.single_provider_for(&eff),
            upstream_model: slot.upstream_model_for(&eff),
            billing_dimension: BillingDimension::Token,
        };
        if !gate.reroute_priceable(&bctx).await {
            tracing::warn!(requested = %requested_model, rerouted = %eff, "路由改写目标不可计价（有预算 org），回落入口（D4/F10）");
            return fflocore_routing::RouteDecision::fallback(
                requested_model,
                fflocore_routing::FallbackReason::TargetUnpriceable,
            );
        }
    }
    decision
}

fn record_routing_decision(requested: &str, d: &fflocore_routing::RouteDecision) {
    let span = tracing::Span::current();
    span.record("selected_model", d.effective_model.as_str());
    span.record("route_kind", d.kind.as_str());
    let outcome = d.outcome(requested);
    span.record("route_outcome", outcome);
    if let Some(matched) = &d.matched {
        span.record("matched", matched.as_str());
    }
    // shadow：本会「会路由到」的 model 进 span（spec §3.4；shadow 是 L3.1 默认 mode，须可观测）。
    if let Some(would) = &d.shadow_would_route {
        span.record("would_route", would.as_str());
    }
    if let Some(c) = d.confidence {
        span.record("route_confidence", c);
        metrics::histogram!(names::ROUTING_CONFIDENCE).record(c as f64);
    }
    metrics::counter!(
        names::ROUTING_DECISIONS_TOTAL,
        names::L_KIND => d.kind.as_str(),
        names::L_OUTCOME => outcome,
    )
    .increment(1);
    if let Some(reason) = d.fallback_reason {
        metrics::counter!(names::ROUTING_FALLBACK_TOTAL, names::L_REASON => reason.as_str())
            .increment(1);
    }
    if let Some((from, to)) = d.tier_shift {
        metrics::counter!(
            names::ROUTING_REROUTE_TOTAL,
            names::L_FROM_TIER => from.as_str(),
            names::L_TO_TIER => to.as_str(),
        )
        .increment(1);
    }
}

/// P3③ L3：逐请求路由决策的**客户端可见**快照——挂为响应头，让调用方/基准测试**每请求**直接读到实际
/// 路由到的模型（响应体 `model` 仍回显请求的 model；路由结果此前只在 span/metric/留存可见）。仅非流式路径
/// 注入（流式路由决策同样可经 metric/日志观测）。`kind`/`outcome` 为有界 `&'static str`、可安全作头值。
struct RouteHeaders {
    selected_model: String,
    kind: &'static str,
    outcome: &'static str,
    confidence: Option<f32>,
    matched: Option<String>,
}

impl RouteHeaders {
    fn capture(requested: &str, d: &fflocore_routing::RouteDecision) -> Self {
        Self {
            selected_model: d.effective_model.clone(),
            kind: d.kind.as_str(),
            outcome: d.outcome(requested),
            confidence: d.confidence,
            matched: d.matched.clone(),
        }
    }

    /// 注入 `x-fflocore-*` 路由头（值非法时跳过该头、绝不 panic）。
    fn apply(&self, h: &mut axum::http::HeaderMap) {
        use axum::http::HeaderValue;
        if let Ok(v) = HeaderValue::from_str(&self.selected_model) {
            h.insert("x-fflocore-selected-model", v);
        }
        h.insert("x-fflocore-route-kind", HeaderValue::from_static(self.kind));
        h.insert(
            "x-fflocore-route-outcome",
            HeaderValue::from_static(self.outcome),
        );
        if let Some(c) = self.confidence
            && let Ok(v) = HeaderValue::from_str(&format!("{c:.4}"))
        {
            h.insert("x-fflocore-route-confidence", v);
        }
        if let Some(m) = &self.matched
            && let Ok(v) = HeaderValue::from_str(m)
        {
            h.insert("x-fflocore-route-matched", v);
        }
    }
}

/// 真配额耗尽（`Decision::Block`，推理与 genmedia 两闸同源）的客户端消息。企业 P1（plan D7）：
/// **必须含 `quota exceeded`**——桌面分类器 `isQuotaExceededError`（dsh-llm，五正则）按正文把 402
/// 判为 QUOTA；旧文案 `budget exceeded for …` 五条全不中 → 两个原生 provider 误判 `PI_AI_ERROR`。
/// `type` 仍为 `budget_exceeded`（信封枚举零变更）；措辞经正则第 2 条 `\bquota[\s_-]+exceeded\b` 验证。
pub(crate) fn quota_exceeded_message(scope_level: impl std::fmt::Display) -> String {
    format!("quota exceeded for {scope_level}: budget exhausted")
}

/// 缺定价拒绝（`Decision::BlockUnpriced`）的诊断消息（plan D7）：**保持配置诊断措辞、不得改成
/// 「额度用完」类文案**——它有预算、只是模型不可计价（fail-closed）；若被桌面判成 QUOTA 会把
/// 「去配预算」误解成「去充值」。与真配额耗尽（[`quota_exceeded_message`]）分列测试。
pub(crate) fn unpriced_block_message(model: &str) -> String {
    format!("model {model} has no configured pricing; org has budgets (fail-closed)")
}

/// 触内核前的前置准入闸链（`run_inference` / `open_stream` **共用**——ARCH-1：原两路逐字重复此段，
/// 改一处漏另一处对限流/预算这类安全闸是真实风险，抽为单一真源）。**逐字节同两路原实现**，仅签名借
/// `&`/`&str` 适配。次序（与两路原状一致）：ADR 0010 内部变体名 cheap-reject → 取内核句柄 →
/// TPM 预留估算 → P2b.3 限流前置闸 → P2b.2 分层预算前置闸。任一闸拒即早返 IngressError（404/429/402/503）。
///
/// 返回 `(内核代际快照, 内核句柄, tpm 预留量, 预算预留 handle)`：`slot` = 本请求捕获的
/// [`KernelSlot`] 代际快照——**整条请求（路由改写 / cache scope / 计量归因 / 流尾落账）只读它**，
/// 不再各自 `.load()`，保证 kernel 与目录同代（reload 窗口内否则会混代：合法变体 404 / 账本归因
/// 错价行，见 [`AppState::kernel_generation`]）；`tpm_reserved` 贯穿到流尾/响应后 settle 对账（F27，
/// check 与 settle 必须同值）；`budget_reservation` = F9 admit 的原子预留 handle，随账本写入后归还
/// （非流式 `take()` 挂 metering spawn；流式挂 `StreamMeterCtx` 随流存活）。
async fn preadmit(
    state: &AppState,
    ir: &IrRequest,
    model: &str,
    tenant: Option<&TenantContext>,
) -> Result<
    (
        Arc<KernelSlot>,
        Arc<dyn ReliabilityKernel>,
        u64,
        Option<BudgetReservation>,
    ),
    IngressError,
> {
    if let Some(t) = tenant {
        record_tenant_span_fields(t);
    }
    // ADR 0010 原生变体名（`base#token`）是纯内部路由管道：`/v1/models` 已剔除不外显（`filter_models`），
    // 客户端**点名直送也一律 404**（与未知模型同律，早于一切闸 cheap-reject）。基名经 compiler 守门不含
    // `#`（providers `compile_native_variants`），谓词零误伤；合法变体改写由 `protocol_variant` 在路由层内部完成。
    if fflocore_providers::is_native_variant_alias(model) {
        return Err(IngressError::Kernel(KernelError::UnknownModel(
            model.to_string(),
        )));
    }
    // 代际快照：一次 `load_full` 捕获 kernel + 同代目录，整条请求只读这份（勿再 `state.*` 单点查目录）。
    let slot = state.kernel_generation();
    let kernel = slot.kernel().ok_or(IngressError::KernelUnavailable)?;

    // P2b.3：限流前置闸（P3④ 重排：提前到 ctx clone / KernelRequest move 之前）。RPM/TPM 任一超 → 429 + Retry-After。
    // F27（审计 R8）：TPM admission 原子预留入口估算 token（check 与流尾/响应后 settle 必须同值对账，故先算出
    // `tpm_reserved` 贯穿两处）；估算只读 `ir` 文本（脱敏前后字节数同量级，不依赖 guardrail）。
    let tpm_reserved = match (state.rate_limiter(), tenant) {
        (Some(_), Some(_)) => fflocore_metering::estimate_input_tokens(ir),
        _ => 0,
    };
    let mut tpm_reservation = TpmReservationGuard::new(state.rate_limiter(), tenant, tpm_reserved);
    if let (Some(gate), Some(t)) = (state.rate_limiter(), tenant) {
        let rctx = RateLimitContext {
            vkey: t.virtual_key_id.clone(),
            estimated_tokens: tpm_reserved,
        };
        if let RateLimitVerdict::Throttled {
            metric,
            retry_after_secs,
        } = gate.check(&rctx).await
        {
            let scope = match metric {
                RateMetric::Rpm => "rpm",
                RateMetric::Tpm => "tpm",
            };
            metrics::counter!(names::RATE_LIMITED_TOTAL, names::L_METRIC => scope).increment(1);
            return Err(IngressError::RateLimited {
                scope: scope.to_string(),
                retry_after_secs,
            });
        }
    }

    // P2b.2：分层预算前置闸（同上提前；只用 tenant）。任一层超硬阈 → 402 阻断（软阈幂等告警在 gate 内部）。
    // F10（审计 R8）：ctx 带入口 model + 确定性 provider——org 配了预算而模型不可计价 → fail-closed 402
    //（cost=NULL 行被 SUM 剔除、永不触发硬阈的无上限烧钱通道）。口径=路由改写前的入口 model（与闸位置一致）。
    // F9（审计 R8）：admit = 判定 + 同锁原子预留——放行即把估算成本计入 in-flight 注册表，并发请求互相可见；
    // 预留在账本行写入后归还（随 metering spawn）。
    let mut budget_reservation: Option<BudgetReservation> = None;
    if let (Some(gate), Some(t)) = (state.budget_gate(), tenant) {
        let bctx = BudgetContext {
            org: t.org_id.clone(),
            team: t.team_id.clone(),
            project: t.project_id.clone(),
            vkey: t.virtual_key_id.clone(),
            model: model.to_string(),
            provider: slot.single_provider_for(model),
            upstream_model: slot.upstream_model_for(model),
            // chat 走 token 计费口径（默认量纲），零行为变更（P1-6）。
            billing_dimension: BillingDimension::Token,
        };
        let (decision, reservation) = gate.admit(&bctx).await;
        match decision {
            Decision::Block { scope_level, .. } => {
                metrics::counter!(names::BUDGET_BLOCKS_TOTAL, names::L_SCOPE => scope_level.to_string())
                    .increment(1);
                return Err(IngressError::BudgetExceeded(quota_exceeded_message(
                    scope_level,
                )));
            }
            Decision::BlockUnpriced { model } => {
                metrics::counter!(names::BUDGET_BLOCKS_TOTAL, names::L_SCOPE => "unpriced")
                    .increment(1);
                return Err(IngressError::BudgetExceeded(unpriced_block_message(&model)));
            }
            Decision::BlockDegraded { dependency } => {
                metrics::counter!(names::BUDGET_BLOCKS_TOTAL, names::L_SCOPE => "degraded")
                    .increment(1);
                tracing::warn!(%dependency, "预算闸 fail-closed 拒绝（依赖降级，PG 读预算失败）");
                return Err(IngressError::BudgetGateUnavailable);
            }
            Decision::Allow | Decision::Warn(_) => budget_reservation = reservation,
        }
    }

    // 所有前置闸均已通过；把预留所有权交给调用方的请求级 guard。
    let _ = tpm_reservation.take_context();
    Ok((slot, kernel, tpm_reserved, budget_reservation))
}

/// Anthropic 的 TZ provider 在没有 `mime_type` 时会自行 GET `image_url`。客户端可控 URL 因而不能原样
/// 交给内核：在鉴权与预算准入之后、内核调用之前，由网关用 SSRF 守卫取回并转成内联 base64。
/// OpenAI / Gemini 路由不走此函数，保留它们原本的 URL 透传语义。
const MAX_IMAGE_PREFETCH_BYTES: usize = 10 * 1024 * 1024;
const MAX_IMAGE_PREFETCH_COUNT: usize = 16;
const IMAGE_PREFETCH_CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
const IMAGE_PREFETCH_TIMEOUT: Duration = Duration::from_secs(10);

fn image_prefetch_error() -> IngressError {
    // 具体 URL / 上游错误不进入客户端响应或日志，避免把攻击者可控内容带入错误面。
    IngressError::Kernel(KernelError::Downgrade("图片 URL 无法安全读取".to_string()))
}

/// 取某条输入的 `content` 可变引用。调用方只会传入**先前由本模块收集**的 `item_index`（那里已判过
/// `Message` / `ToolResult`），故其余分支不可达。
fn content_mut(ir: &mut IrRequest, item_index: usize) -> &mut Vec<IrContentPart> {
    match &mut ir.input[item_index] {
        IrInputItem::Message { content, .. } | IrInputItem::ToolResult { content, .. } => content,
        _ => unreachable!("图片索引只从消息或工具结果收集"),
    }
}

/// 抓单张图并转成内联 base64 分片；所有失败统一收敛成 [`image_prefetch_error`]（不回显 URL / 上游细节）。
///
/// 抽成独立函数是为了让调用方的失败路径**只有一处**——那边要靠它做整体回滚，散落的 `?` 会让回滚漏分支。
async fn fetch_image_base64(
    client: &reqwest::Client,
    url: &str,
    detail: Option<String>,
) -> Result<IrContentPart, IngressError> {
    use base64::Engine as _;

    let response = client
        .get(url)
        .send()
        .await
        .map_err(|_| image_prefetch_error())?;
    if !response.status().is_success()
        || response
            .content_length()
            .is_some_and(|len| len > MAX_IMAGE_PREFETCH_BYTES as u64)
    {
        return Err(image_prefetch_error());
    }
    let mime = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or_default()
        .to_string();
    let is_image_mime = mime
        .as_bytes()
        .get(..b"image/".len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"image/"));
    if !mime.is_empty() && !is_image_mime {
        return Err(image_prefetch_error());
    }
    let mut body = Vec::with_capacity(
        response
            .content_length()
            .and_then(|len| usize::try_from(len).ok())
            .unwrap_or_default()
            .min(MAX_IMAGE_PREFETCH_BYTES),
    );
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| image_prefetch_error())?;
        if chunk.len() > MAX_IMAGE_PREFETCH_BYTES.saturating_sub(body.len()) {
            return Err(image_prefetch_error());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(IrContentPart::ImageBase64 {
        mime,
        data: base64::engine::general_purpose::STANDARD.encode(body),
        detail,
    })
}

/// 把已回写的分片恢复成原始 `ImageUrl`。调用方是 [`prefetch_image_urls_with_policy`] 的失败分支，
/// 兑现「预取失败 ⇒ 请求一字未改」。每个索引只被写过一次，逆序只是读起来与写入相反。
fn rollback_image_prefetch(ir: &mut IrRequest, rewritten: Vec<(usize, usize, IrContentPart)>) {
    for (item_index, part_index, original) in rewritten.into_iter().rev() {
        content_mut(ir, item_index)[part_index] = original;
    }
}

/// 仅供测试显式放开 loopback；生产入口固定 `block_loopback=true`，客户端图片 URL 不得访问本机服务。
async fn prefetch_image_urls_with_policy(
    ir: &mut IrRequest,
    block_loopback: bool,
) -> Result<(), IngressError> {
    let mut images = Vec::new();
    for (item_index, item) in ir.input.iter().enumerate() {
        let content = match item {
            IrInputItem::Message { content, .. } | IrInputItem::ToolResult { content, .. } => {
                content
            }
            _ => continue,
        };
        for (part_index, part) in content.iter().enumerate() {
            if let IrContentPart::ImageUrl { url, detail } = part {
                images.push((item_index, part_index, url.clone(), detail.clone()));
            }
        }
    }
    if images.is_empty() {
        return Ok(());
    }
    if images.len() > MAX_IMAGE_PREFETCH_COUNT {
        return Err(image_prefetch_error());
    }

    // 先把整条请求的 URL 全部预校验，避免多图请求在第二张被拒时已经抓取第一张。
    for (_, _, url, _) in &images {
        fflocore_net::validate_outbound_url_with(url, block_loopback)
            .await
            .map_err(|_| image_prefetch_error())?;
    }

    let client = fflocore_net::ssrf_guarded_client_builder_with(block_loopback)
        .connect_timeout(IMAGE_PREFETCH_CONNECT_TIMEOUT)
        .timeout(IMAGE_PREFETCH_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| image_prefetch_error())?;

    // 审计 2026-09-23 F-02 内存放大修复：**逐张下载 → 立即回写 IR → 释放**，全程至多一张图的
    // 原始字节 + 其 base64 在内存（≈2.7 MiB），不再同时持有 16 张的 body+base64（旧实现瞬态
    // ~370 MiB/请求）。
    //
    // 但「立即回写」会把失败路径弄脏（存量用例 `image_url_prefetch_is_atomic_when_a_later_fetch_fails`
    // 钉的就是它）：中途失败时，前面已回写的分片若留在 IR 里，本函数返回 Err 后调用方虽然会丢弃整个
    // 请求，「预取失败 ⇒ 请求一字未改」这条契约就没了。故**记下每次回写的原分片，任何一步失败即全部
    // 回滚**——与旧「全部成功后一次性替换」的失败语义一致，代价只有 ≤16 份 `ImageUrl` 原值（几十字节）。
    let mut rewritten: Vec<(usize, usize, IrContentPart)> = Vec::new();
    for (item_index, part_index, url, detail) in images {
        let fetched = match fetch_image_base64(&client, &url, detail).await {
            Ok(part) => part,
            Err(e) => {
                rollback_image_prefetch(ir, rewritten);
                return Err(e);
            }
        };
        // 立即回写该分片并释放本张的 body/base64（下轮迭代复用栈帧）。
        let previous = std::mem::replace(&mut content_mut(ir, item_index)[part_index], fetched);
        rewritten.push((item_index, part_index, previous));
    }
    Ok(())
}

async fn prefetch_image_urls(ir: &mut IrRequest) -> Result<(), IngressError> {
    prefetch_image_urls_with_policy(ir, true).await
}

fn route_needs_image_prefetch(slot: &KernelSlot, req: &KernelRequest) -> bool {
    matches!(&req.route, Route::Model(model) if slot.anthropic_cache_scope(model).is_some())
}

/// 把 IR 里的 [`ExtKind::ReasoningEffort`](fflocore_ir::ExtKind::ReasoningEffort) 档位投影到
/// `supported`（路由目标整链的交集值域）内的最近一档。**原地改写 payload**，其余节点不动。
///
/// 三种情况一律 no-op（零行为变更）：`supported` 为空（值域未知）、IR 无该扩展节点、
/// 客户端值不在规范阶梯上（各家私有档位名——我们不认识就不该替它做主）。
///
/// 折算发生时记 metric（label `from`/`to`），否则「用户以为在用 max、实际发的是 xhigh」将无处可查。
fn fold_reasoning_effort(
    ir: &mut fflocore_ir::IrRequest,
    supported: &[fflocore_discovery::EffortLevel],
    route_model: &str,
) {
    use fflocore_discovery::EffortLevel;
    if supported.is_empty() {
        return;
    }
    for ext in &mut ir.extensions {
        if ext.kind != fflocore_ir::ExtKind::ReasoningEffort {
            continue;
        }
        let Some(want) = ext
            .payload
            .get("effort")
            .and_then(serde_json::Value::as_str)
            .and_then(EffortLevel::parse)
        else {
            continue; // 阶梯外词汇：不认识就原样透传，交上游裁决。
        };
        let Some(got) = want.fold_to(supported) else {
            continue;
        };
        if got == want {
            continue; // 目标本就支持该档，无需改写、也不记 metric。
        }
        tracing::debug!(
            model = %route_model, from = want.as_str(), to = got.as_str(),
            "推理档位不在路由目标整链交集值域内：按规范阶梯折算（只降不升）"
        );
        metrics::counter!(
            names::REASONING_EFFORT_FOLDED_TOTAL,
            "from" => want.as_str(),
            "to" => got.as_str(),
        )
        .increment(1);
        ext.payload = serde_json::json!({ "effort": got.as_str() });
    }
}

/// ARCH-1 Block B：`KernelRequest` 构建段单一真源——[`run_inference`]/[`open_stream`] 两路逐字重复段
/// 抽出共用（与 [`preadmit`] 同律，`tenant` 作 `&` 适配）。次序（与两路原状一致）：P3 PR-3 协议感知
/// 改写 → P2.3 cache_control 注入 scope → context-1m beta 自动补齐 → `KernelRequest::new`（move
/// `route_model`/`ir`）+ 字段装配 → P2a.3 凭证解析（F0 fail-closed 经 `?` 早返 503/403）。调用方须在
/// 调用**前**把计量/留存/限流各 ctx 所需维度从 `model`/`ir` clone 出来（本函数 move 之）；L1 前缀缓存
/// 注入**不在**此段（非流式须在 L0 精确缓存键计算之后注入，否则污染 L0 键，见调用方）。
///
/// 注意：**不得**加 `#[tracing::instrument]`——`wire_native` 记在 `Span::current()`，须落调用方
/// `inference` span（span 归属律同 [`preadmit`]）。
#[allow(clippy::too_many_arguments)] // ARCH-1 共用块：参数面=两调用方交集（run_inference/open_stream 同款 allow）。
async fn build_kernel_request(
    state: &AppState,
    slot: &KernelSlot,
    mut ir: IrRequest,
    model: String,
    tags: HashMap<String, String>,
    tenant: Option<&TenantContext>,
    native_token: Option<&'static str>,
    anthropic_beta: Vec<String>,
    // P0-1/⑥ 会话粘性：客户端会话 id（空串 = 未采到 → 轮换退回纯轮询，旧行为逐字保留）。
    session_key: &str,
) -> Result<(KernelRequest, Vec<crate::state::RotatedPool>, bool), IngressError> {
    // P3 PR-3 协议感知改写：**仅路由目标**用原生变体——若入口协议（native_token）在活配置有 `model#<token>`
    // 变体则路由到它（type=该协议原生、直打原生端点、不经 chat 翻译），否则 move `model` 作目标（chat 翻译）。
    // 计量/留存/超时/观测**仍用客户端面 `model`**（调用方各 ctx 已 clone）：归因口径不暴露内部变体名。
    // 目录读 `slot` 快照（preadmit 捕获）：变体存在性与将服务请求的 kernel 同代——reload 窗口内绝不
    // 方案 A：本请求的代表 provider（单-provider 模型有值、混链为 None）——限定凭证轮换只作用于本请求
    // 真正路由到的池，避免打到别的 provider（如 qwen）的请求误轮换/误记 sensenova 池账号（独立审查发现）。
    // 用基名 `model`（single_provider 按 alias 键控；变体共享基名 provider），须在 `model` 被 route_model move 前取。
    let route_provider = slot.single_provider_for(&model);
    // 把新目录才有的变体路由给旧内核（否则旧内核 UnknownModel → 合法请求 404）。
    let route_model = match native_token.and_then(|tok| slot.protocol_variant(&model, tok)) {
        Some(variant) => {
            tracing::Span::current().record("wire_native", true);
            variant
        }
        None => {
            if native_token.is_some() {
                tracing::Span::current().record("wire_native", false);
            }
            model
        }
    };

    // 跨槽重试的资格判据须按**真实路由目标** `route_model` 算，而不是复用上面那个基名口径的
    // `route_provider`（codex 六审 P2）：`single_provider` 按 alias 逐条键控，基名单-provider 不蕴含
    // 其原生变体 `model#<proto>` 也单-provider；若变体是混链，拿基名判据开重试就会重放整条混链、
    // 把没被限流的 provider 也重打一遍。`route_provider` 那条口径服务的是**轮换归属**（变体与基名同
    // 槽同账号池，故刻意用基名），两者目的不同、不可互相顶替。
    let route_is_single_provider = slot.single_provider_for(&route_model).is_some();

    // P2.3：cache_control 注入 scope——路由目标含 anthropic 协议 provider 才注入（协议知识在网关，
    // 内核协议盲）。非 Anthropic 入口无 cache 指针，查表结果无效负载、零行为变更。
    let cache_scope = slot.anthropic_cache_scope(&route_model);
    // bearer 型 anthropic 上游（curated host 表，如商汤 token 计划）：`(provider, 凭证槽)` 列表——内核
    // 据此注入 `Authorization: Bearer` 头（TZ anthropic 适配写死 x-api-key、此类上游只认 Bearer）。
    // 非命中模型空列表、零行为变更。
    let bearer_auth_providers = slot.anthropic_bearer_providers(&route_model);
    // BYOK 强制链覆盖闸（#517 codex 捞）：路由目标整链的 dynamic 凭证槽集快照（route_model 即将 move；
    // 读 `slot` 与服务本请求的内核同代）。`None` = 目录无此模型 / 链含租户不可覆盖的 provider——
    // 强制 org 在下方凭证段 403 fail-closed。
    let byok_chain_slots = slot.byok_chain_slots_for(&route_model);
    // 预算：原生 Anthropic 变体 + 上下文 >= 1M 时自动补齐 context-1m beta（route_model 即将 move）。
    let inject_context_1m = route_model.ends_with("#anthropic")
        && route_model
            .strip_suffix("#anthropic")
            .is_some_and(|base| slot.needs_context_1m(base));
    // 推理档位折算：各家上游的 `reasoning_effort` 值域是不同子集（实测商汤 = none/low/medium/high/xhigh，
    // 无 `max`），而该参数在 TZ 侧是**整链一个值**——客户端送的值若某条腿不认即 400 → 502，且「成不成
    // 取决于当时哪条腿接的」= 非确定性故障。故按链内交集投影到最近一档（只降不升，见 `EffortLevel::fold_to`）。
    // 值域未知 / 阶梯外自造词汇 → 不折算、原样透传（零行为变更）。协议知识在网关，内核协议盲。
    fold_reasoning_effort(&mut ir, slot.effort_levels(&route_model), &route_model);
    // Anthropic 协议 `max_tokens` 必填，而 OpenAI Chat 入口该字段可选：客户端不带时 TZ 只能查它自己的
    // 硬编码前缀表兜底（`get_default_max_tokens`，只认到 claude-opus-4-6），表外的名字——`claude-sonnet-5`
    // 等新代别名、以及一切第三方 anthropic 兼容上游——直接 Err，请求**出栈前**就失败 → 网关 502。
    // 故按 capability 目录回填（值 = 该模型 max_output）。客户端显式给了则不动；非 anthropic 路由 /
    // 目录无值 → `None` 不回填（不臆造数字，行为同现状）。
    if ir.sampling.max_tokens.is_none()
        && let Some(mo) = slot.anthropic_default_max_tokens(&route_model)
    {
        tracing::debug!(
            model = %route_model, max_tokens = mo,
            "anthropic 线未带 max_tokens：按目录 max_output 回填（协议必填字段）"
        );
        ir.sampling.max_tokens = Some(mo);
    }
    // thinking-strict 判据的别名兜底：虚拟别名（活配置 `claude-sonnet-5` → `deepseek-v4-flash` 等）
    // 路由后名字不带上游家族特征，内核的名字判据看不见——把上游真名一并交给内核（route_model 即将 move）。
    let upstream_model_hint = slot.upstream_model_for(&route_model);
    let mut req = KernelRequest::new(Route::Model(route_model), ir);
    req.upstream_model_hint = upstream_model_hint;
    req.tags = tags;
    req.strip_reasoning_history = state.strip_reasoning_history();
    req.cache_scope = cache_scope;
    req.bearer_auth_providers = bearer_auth_providers;
    // A2：discovery 驱动 strip 决策——键 = model_hint（A4 已同步为路由后 effective 基名，无 `#proto` 后缀）。
    // None = 无覆写 → 内核回退名字模式表（与现状逐字节一致）。
    req.strip_decision = req
        .ir
        .model_hint
        .as_deref()
        .and_then(|m| state.strip_decision_for(m));
    // 互通：`anthropic-beta` 透传（内核按 cache_scope 同 anthropic 作用域注入；非原生路由空/不下发）。
    req.anthropic_beta = anthropic_beta;
    // 自动补齐 context-1m beta：原生 Anthropic 变体 + 上下文 >= 1M 时，客户端可能遗漏此 header
    //（CC 仅对官方模型名自动发；第三方模型如 mimo 走原生路由时须网关补齐）。
    if inject_context_1m
        && !req
            .anthropic_beta
            .iter()
            .any(|b| b == "context-1m-2025-08-07")
    {
        req.anthropic_beta.push("context-1m-2025-08-07".to_string());
    }
    // P2a.3：据租户 OrgId 注入上游凭证；passthrough（tenant=None）或该 org 无凭证 → 不覆盖（回退静态 env:: key）。
    // F0：凭证后端**真故障** → fail-closed 503；BYOK 强制下无自有凭证 → 403；否则 `Ok(空)` 走 env fallback
    // （三态见 resolve_credentials；CredentialError→IngressError 经 From 转 503/403）。
    // 方案 A：`_tracked` 变体额外返回本请求选中的轮换成员 slot，供结果处理点做账号级失败关联；
    // 传 `route_provider` 把轮换限定到本请求真正路由到的池（避免跨 provider 误记）。
    let mut rotated_slots = Vec::new();
    if let Some(t) = tenant {
        // model = `ir.model_hint`（effective 基名）——传给凭证解析仅供 Phase 2 轮换按 (scope=org_id, model)
        // 探成员退避态跳过死 key，须与下游 `adaptive_feedback_ctx` 的 admit/on_upstream_throttle 同键。
        let model_key = req.ir.model_hint.clone().unwrap_or_default();
        let (creds, rotated) = state
            .resolve_credentials_tracked(
                &t.org_id,
                route_provider.as_deref(),
                &model_key,
                session_key,
            )
            .await?;
        // BYOK 强制链覆盖闸（#517 codex 捞的系统性缺口）：org 级「有自备凭证」不够——凭证消费是
        // per-provider 槽，org 缺链上任一 provider 的槽时，TZ `WithFallback` 只 WARN 一声就静默回落
        // `env::` 平台共享 key（openai/mod.rs `get_api_key`：dynamic 缺→Err→fallback；连 env 都缺时
        // openai 型甚至不带鉴权头照发——内容仍出网）。故强制 org 须**整链槽集全被自备凭证覆盖**才放行；
        // 目录查不到链（未知模型 / TZ shorthand `provider::model` 走类型默认 env 凭证 / 降级空目录 /
        // 链含 env-only provider）一律 403 fail-closed。非强制 org 行为不变（回落语义照旧）。
        if state.effective_byok_enforce(&t.org_id) {
            let covered =
                byok_chain_slots.is_some_and(|slots| slots.iter().all(|s| creds.contains_key(s)));
            if !covered {
                let missing: Vec<&String> = byok_chain_slots
                    .map(|slots| slots.iter().filter(|s| !creds.contains_key(*s)).collect())
                    .unwrap_or_default();
                tracing::warn!(
                    org = %t.org_id, model = %model_key, missing = ?missing,
                    "BYOK 强制：org 自备凭证未覆盖路由链全部凭证槽（或目录无此模型），拒绝（不回落共享 key）"
                );
                metrics::counter!(names::CREDENTIAL_BYOK_REJECTED_TOTAL).increment(1);
                return Err(IngressError::Forbidden(
                    "BYOK 强制：该组织自有凭证未覆盖此模型路由链上的全部上游，请为缺失的 provider 配置凭证或改用已覆盖的模型",
                ));
            }
        }
        req.credentials = creds;
        rotated_slots = rotated;
    }

    // 回传「真实路由目标是否单-provider」：跨槽重试**只对单-provider 路由**开——混链路由下
    // `kernel.infer` 重跑的是整条 provider 链，换 base 槽的 key 只影响链首那家，其余 provider 会带
    // **原样未变的凭证**再被打一遍（白烧它们的额度，且与「同 provider 换 key」的安全论证不符）。
    Ok((req, rotated_slots, route_is_single_provider))
}

/// 「我们请上游服务的模型名」：别名路由取上游真名（`upstream_model_hint`），否则取路由模型基名
/// （`#proto` 线变体后缀是**我们内部**的协议选择记号，不属于模型身份）。function 路由拿不到模型名 → `None`。
fn expected_upstream_model(req: &KernelRequest) -> Option<&str> {
    if let Some(hint) = req.upstream_model_hint.as_deref() {
        return Some(hint);
    }
    match &req.route {
        Route::Model(m) => Some(m.split('#').next().unwrap_or(m.as_str())),
        Route::Function(_) => None,
    }
}

/// 保守归一模型名，供换模型比对用：**只削掉确定不属于模型身份的部分**，绝不解析版本语义。
///
/// 四步：① 小写（`DeepSeek-V4` 与 `deepseek-v4` 是同一模型）；② 去掉最后一个 `/` 之前的路径
/// （`deepseek-ai/x`、`models/x` 这类前缀是渠道写法）；③ 去 `-latest` / `-preview` / `-beta` 类尾缀；
/// ④ 剥日期型尾段（见 [`strip_date_suffixes`]）。
///
/// **故意从宽**（宁可漏报也不刷假警报）：`-4`、`-5.2`、`-72b`、`-mini` 这类版本/变体记号**不削**——
/// 真换到另一个模型（sonnet-5 → sonnet-4、v4-pro → v4-flash）必须仍被判为不一致。归一为空串
/// （纯路径名等）→ 由 [`model_looks_swapped`] 判「不猜」。
fn normalize_model_name(s: &str) -> String {
    let lowered = s.trim().to_ascii_lowercase();
    let mut out = lowered.rsplit('/').next().unwrap_or(&lowered).to_string();
    for suffix in ["-latest", "-preview", "-beta", "-stable"] {
        if let Some(stripped) = out.strip_suffix(suffix) {
            out = stripped.to_string();
        }
    }
    strip_date_suffixes(&out)
}

/// 剥**日期型**尾段，反复剥到不再命中。只认厂商实际用过的三种形态，全部按 `-` 分段判定：
/// `-YYYYMMDD`（Anthropic 系，如 `…-20241022`）、`-YYYY-MM-DD`（OpenAI 系，如 `gpt-5.5-2026-03-01`）、
/// `-MMDD`（NIM/EOL 打点，如 `deepseek-v4-flash-0731`）。
///
/// 为什么按分段而不是「末尾数字都削」：后者会把 `claude-sonnet-5` 削成 `claude-sonnet`，与
/// `claude-sonnet-4` 归一成同一个串——**换模型从此永远发现不了**，正是本能力存在的理由。长度限定
/// （8 位 / 4 位 / 2+2+4 段）把它与版本号（1–2 位）区分开。
fn strip_date_suffixes(s: &str) -> String {
    let mut parts: Vec<&str> = s.split('-').collect();
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    loop {
        let n = parts.len();
        if n < 2 || !digits(parts[n - 1]) {
            break;
        }
        // `-YYYY-MM-DD`：末三段为 4/2/2 位数字，且前面还有模型名本体。
        if n >= 4
            && parts[n - 1].len() == 2
            && parts[n - 2].len() == 2
            && digits(parts[n - 2])
            && parts[n - 3].len() == 4
            && digits(parts[n - 3])
            && !parts[n - 4].is_empty()
        {
            parts.truncate(n - 3);
            continue;
        }
        // `-YYYYMMDD` 或 `-MMDD`。
        let len = parts[n - 1].len();
        if len == 8 || len == 4 {
            parts.truncate(n - 1);
            continue;
        }
        break;
    }
    parts.join("-")
}

/// 上游自称的模型名与预期是否算**不同**的模型（换模型检测）。任一方归一为空 → 判为不换（不猜）。
fn model_looks_swapped(expected: &str, served: &str) -> bool {
    let (e, s) = (normalize_model_name(expected), normalize_model_name(served));
    !e.is_empty() && !s.is_empty() && e != s
}

/// 记一次「上游自称 vs 我们请求」的比对（纯观测，**不改归因、不改计费、不改路由**）。
///
/// 拿不到上游自称名（未回原始响应 / 该 provider 响应无 `model` 字段）→ 计 `outcome=unavailable`：
/// 这一支是**诚实缺失**的显式化，不是「没换」——`unavailable` 占比高说明本能力对那条链没覆盖，
/// 而不是链条干净。详见 [`names::UPSTREAM_MODEL_SWAPPED_TOTAL`] 的口径与限度。
///
/// **两闸判序**：先判预期侧、再判上游自称侧。`expected` 为 `None`（`Route::Function` 等**本就
/// 无从比对**的请求）时**一个 label 都不记**——那不是「本能力没覆盖到那条链」的缺失，而是这条链
/// 从定义上就不在覆盖范围内；先判 `served_model` 会让这类请求在上游没回原始响应时被记进
/// `unavailable`，把覆盖率缺口记虚（分母变大、分子恒不可能增）。
fn observe_served_model(expected: Option<&str>, resp: &IrResponse) {
    let Some(expected) = expected else {
        return; // function 路由：本就不知预期模型，计入 unavailable 会污染覆盖率口径。
    };
    let Some(served) = resp.served_model.as_deref() else {
        metrics::counter!(names::UPSTREAM_MODEL_SWAPPED_TOTAL, names::L_OUTCOME => "unavailable")
            .increment(1);
        return;
    };
    if model_looks_swapped(expected, served) {
        metrics::counter!(names::UPSTREAM_MODEL_SWAPPED_TOTAL, names::L_OUTCOME => "swapped")
            .increment(1);
        tracing::warn!(
            expected = %expected,
            served = %served,
            "上游自称服务的模型与请求不符（疑静默换模型；仅告警，不改归因/计费）"
        );
    }
}

/// P3③ L3：guardrail.pre 后插入路由决策（[`record_routing_decision`]），按 policy 改写 `Route::Model`
/// 目标 model（effective）或回落入口 model；effective 贯通计费/留存/超时/KernelRequest。router=None → passthrough。
///
/// P3a.2：`inference` span 贯穿 relay——嵌入 TZ 的 inference span 经同一全局 subscriber 自动挂为子 span；
/// 租户维作 span 属性（[`record_tenant_span_fields`]）。配 `FFLOCORE_OTLP_ENDPOINT` 时导出。
#[tracing::instrument(
    name = "inference",
    skip_all,
    fields(
        model = %model,
        org = tracing::field::Empty,
        team = tracing::field::Empty,
        project = tracing::field::Empty,
        vkey = tracing::field::Empty,
        // P3③ L3：路由决策属性（requested 见上 `model`；selected/kind/outcome/confidence/matched 决策后 record）。
        selected_model = tracing::field::Empty,
        route_kind = tracing::field::Empty,
        route_outcome = tracing::field::Empty,
        route_confidence = tracing::field::Empty,
        matched = tracing::field::Empty,
        would_route = tracing::field::Empty,
        // P3 PR-3 协议原生路由：入口协议有原生变体时 record（true=直打原生端点 / false=回落 chat 翻译）。
        wire_native = tracing::field::Empty,
        // 客户端会话/子代理身份（高基数 → 只上 span 不作 metric label）；未采到则不 record。
        session_id = tracing::field::Empty,
        turn_id = tracing::field::Empty,
        subagent = tracing::field::Empty,
        client_agent = tracing::field::Empty,
        parent_id = tracing::field::Empty,
        window_id = tracing::field::Empty,
    )
)]
// native_token（P3 PR-3）+ anthropic_beta（互通）+ identity（会话身份）均入口协议透传上下文；
// 镜像 open_stream 参数面。
#[allow(clippy::too_many_arguments)]
async fn run_inference(
    state: &AppState,
    mut ir: IrRequest,
    model: String,
    tags: HashMap<String, String>,
    tenant: Option<TenantContext>,
    request_id: Option<String>,
    // 客户端会话/子代理身份（入口从 header + Responses body 采；未带 = 全 None）。
    identity: ClientIdentity,
    // P3 PR-3：入口协议的原生 token（anthropic 入口=`Some("anthropic")`；chat/responses/gemini=`None`）。
    // `Some` 时据活配置查 `model#<token>` 变体存在与否决定路由目标（原生 / 翻译）。
    native_token: Option<&'static str>,
    // 互通：`anthropic-beta` 白名单透传 token（anthropic 入口填值，其余协议传空）。
    anthropic_beta: Vec<String>,
) -> Result<(fflocore_ir::IrResponse, RouteHeaders), IngressError> {
    identity.record_on_span();
    // ARCH-1：前置准入闸链（内部变体名 reject / 内核 / TPM 预留 / 限流 / 预算）抽为 `preadmit` 单一真源，两路共用。
    // `slot` = 本请求的内核代际快照：下方路由改写 / cache scope / 计量归因全读它，与 `kernel` 同代。
    let (slot, kernel, tpm_reserved, mut budget_reservation) =
        preadmit(state, &ir, &model, tenant.as_ref()).await?;
    let mut tpm_reservation =
        TpmReservationGuard::new(state.rate_limiter(), tenant.as_ref(), tpm_reserved);

    // P3④：guardrail 入栈——闸后、ctx clone / move 前 mutate `ir`（留存据此存**脱敏后**请求）。
    // **配了即跑、与 tenant 解析解耦**（codex round2 P1）：passthrough（无 DATABASE_URL → tenant=None）时
    // 用空 org 解析到**默认策略**（默认 redact 仍保护、默认 off 则 no-op）；否则配了 guardrail 却无 tenancy
    // 会静默失效、原始 PII 直达内核（同 P2b.3 限流静默失效教训）。未配链 → 跳过。Block → 4xx（**非** fail-open）。
    let guardrail_ctx: Option<fflocore_guardrail::GuardrailContext> =
        if let Some(chain) = state.guardrail() {
            let org = tenant
                .as_ref()
                .map(|t| t.org_id.clone())
                .unwrap_or_else(|| OrgId(String::new()));
            let (gctx, decision) = chain.pre(&org, &mut ir).await;
            if let fflocore_guardrail::GuardrailDecision::Block { reason } = decision {
                metrics::counter!(names::GUARDRAIL_BLOCKS_TOTAL, names::L_REASON => reason.clone())
                    .increment(1);
                return Err(IngressError::GuardrailBlocked(reason));
            }
            Some(gctx)
        } else {
            None
        };

    // P3③ L3：路由决策——guardrail.pre 之后（ir 已脱敏，语义路由不基于原始 PII）、所有 ctx clone 之前
    // （effective model 须贯通计费/留存/限流/超时/KernelRequest，承重事实 #4）。router=None → passthrough
    // 零行为变更。决策**永不致请求失败**（失败回落入口 model，ADR 0007 D4）。
    let requested_model = model;
    let route_decision = match state.router() {
        Some(router) => {
            let query = fflocore_routing::extract_query(&ir);
            let rreq = fflocore_routing::RouteRequest {
                requested_model: &requested_model,
                org_id: tenant.as_ref().map(|t| t.org_id.0.as_str()),
                team_id: tenant.as_ref().map(|t| t.team_id.0.as_str()),
                project_id: tenant.as_ref().map(|t| t.project_id.0.as_str()),
                virtual_key_id: tenant.as_ref().map(|t| t.virtual_key_id.0.as_str()),
                tags: &tags,
                query: query.as_deref(),
            };
            router.decide(&rreq).await
        }
        None => fflocore_routing::RouteDecision::passthrough(&requested_model),
    };
    // F13：路由后白名单复检——改写出 vkey 白名单则回落 requested（决策永不致失败）。
    let route_decision = enforce_model_whitelist(route_decision, &requested_model, tenant.as_ref());
    // 路由后目标健全性复检：悬空 target（送内核 502）/ 有预算 org 的无价改写目标（逃逸预算 SUM）→ 回落入口。
    let route_decision = sanitize_rewrite(
        state,
        &slot,
        route_decision,
        &requested_model,
        tenant.as_ref(),
    )
    .await;
    record_routing_decision(&requested_model, &route_decision);
    // 逐请求路由头快照（客户端可见；effective model 等在下方被 move 前 clone 出来）。
    let route_headers = RouteHeaders::capture(&requested_model, &route_decision);
    // P2.0g：per-model 超时用 effective model（慢推理模型不被全局值误杀）。
    let timeout = state.model_timeout(&route_decision.effective_model);
    // 重绑 `model` = effective → 下方计量/留存/KernelRequest 自动用 effective（成本归因一致）。
    let model = route_decision.effective_model.clone();
    // A4：路由后将 model_hint 同步为 effective model——内核 strip_history 判定与实际出栈目标对齐。
    // effective model 是基名（无 `#proto` 后缀；变体改写发生在下方 route_model，不污染 model_hint）。
    ir.model_hint = Some(model.clone());

    // ADR 0018 Layer C'：自适应反馈/准入闸**下移到 data_permit + 凭证解析之后、触内核前**统一处理
    // （见下方 `kernel.infer` 前）——这样 scope 能据**实际解析出的凭证池**判定，且本地失败不耗滑窗额度。
    // （ADR 0019 D2 · L0 精确缓存查也同样下移到凭证解析之后——见 `req` 构造 + `resolve_credentials` 之后。）

    // P2b.1：计量上下文——下方构造 KernelRequest 会 move 掉 model/tags/org，故在 move 前把异步计量
    // 所需维度 clone 出来。仅当计量已启用（`Some(sink)`）且解析出租户（`Some(org)`）才计量：
    // passthrough/未鉴权请求 org=None → 跳过。team/project 取自鉴权注入的归因 tag（缺则空串）。
    let mut metering_ctx = state.metering().zip(tenant.as_ref()).map(|(sink, t)| {
        (
            sink,
            t.org_id.clone(),
            model.clone(),
            t.team_id.0.clone(),
            t.project_id.0.clone(),
            t.virtual_key_id.0.clone(), // P2b.2：账本写真实 vkey（闭合 P2b.1 空串缺口）
        )
    });

    // P3b.1/2：内容留存上下文——move `model`/`ir` 前构造。passthrough/未配留存 → None。档位按 org 解析：
    // off → None（完全跳过、不落任何记录）；full → 此刻 clone `ir`（gate 仅 full 档避免 metadata 档白拷
    // 大请求体，下方 KernelRequest::new 会 move ir）。trace_id 在响应后于 span 内捕获（见 NonStreaming arm）。
    let retention_ctx = state
        .retention()
        .zip(tenant.as_ref())
        .and_then(|(sink, t)| {
            let tier = sink.resolve_tier(t.org_id.0.as_str());
            if tier == RetentionTier::Off {
                return None;
            }
            let request = (tier == RetentionTier::Full).then(|| ir.clone());
            // P5.2b·F9.3.2：摄入期算指纹——从 `ir`（move 进内核前在手），**全档算**（含 metadata 档，
            // 与仅 full 档 clone 的 `request` 解耦）；存哈希非内容（隐私）。
            let prompt_fingerprint = prompt_fingerprint(&ir);
            Some(NonStreamRetentionCtx {
                sink,
                org_id: t.org_id.0.clone(),
                team_id: t.team_id.0.clone(),
                project_id: t.project_id.0.clone(),
                virtual_key_id: t.virtual_key_id.0.clone(),
                model: model.clone(),
                route_decision: route_decision.to_record_string(&requested_model),
                tier,
                request,
                // F11：捕获时真实脱敏态（guardrail 链在 + 该 org pii_mode≠Off 才 true）。
                redacted_at_capture: state
                    .guardrail()
                    .map(|c| c.redacts_pii(&t.org_id))
                    .unwrap_or(false),
                prompt_fingerprint,
                session_id: identity.session_id_for_record(),
                subagent: identity.subagent_for_record(),
            })
        });
    let retention_started = std::time::Instant::now();
    // 计费墙钟（同 [`UsageEvent::occurred_at`]）：**请求受理时刻**固化于此，供响应后落账判峰谷时段档，
    // 并原值落库为账本行 `created_at`。取受理时刻而非响应完成时刻，与厂商按请求计费的口径一致。
    let occurred_at = chrono::Utc::now();

    // ARCH-1 Block B：KernelRequest 构建段（P3 PR-3 协议感知改写 → P2.3 cache scope → context-1m 补齐 →
    // 装配 → P2a.3 凭证解析）抽为 `build_kernel_request` 单一真源，两路共用（凭证 fail-closed 经 `?` 早返）。
    let (mut req, rotated_slots, route_is_single_provider) = build_kernel_request(
        state,
        &slot,
        ir,
        model,
        tags,
        tenant.as_ref(),
        native_token,
        anthropic_beta,
        identity.session_id.as_deref().unwrap_or(""),
    )
    .await?;

    // ── ADR 0019 D2 · L0 全 prompt 精确缓存 fast-path（查）──────────────────────────────────────
    // 落点 = **凭证解析之后**（codex P1：BYOK 强制无凭证 403 / secrets 后端故障 503 fail-closed 必须先于
    // 缓存命中——`resolve_credentials` 的 `?` 已在上方拦掉，命中绝不绕过 fail-closed）、data_permit/触内核
    // 之前（缓存命中无需数据面额度）。键 = lossless 整 IR + **route_model（含 `#proto` 线变体）+ anthropic_beta**
    // + org（codex P1 用无损序列化非折叠去重指纹、codex P2 纳入线路/beta）→ FP 恒=0。opt-in per-org + 非流式。
    // 缓存值 = surrogate 态响应（restore 前）；命中按**当前请求**的 gctx restore → 句柄只还原成命中方自己的
    // PII（句柄位置确定性赋号，跨请求绝不泄漏他人 PII，与 retention snapshot 同构）。
    // 命中早返：跳过 data_permit / 自适应准入 / 触内核 / 计量 / 留存（零上游成本）；budget 预留随本地变量 drop
    // 归还（免费命中不烧预算）；TPM 预留由请求级 guard 以 actual=0 异步释放。
    let exact_cache_key: Option<String> = match (state.exact_cache(), tenant.as_ref()) {
        (Some(cache), Some(t))
            if cache.is_opted_in(&t.org_id.0) && exact_cache::is_cacheable(&req.ir) =>
        {
            let route_model = match &req.route {
                Route::Model(m) => m.as_str(),
                Route::Function(f) => f.as_str(),
            };
            let key =
                exact_cache::cache_key(&t.org_id.0, route_model, &req.anthropic_beta, &req.ir);
            if let Some(mut cached) = cache.get(&key).await {
                if let (Some(chain), Some(gctx)) = (state.guardrail(), guardrail_ctx.as_ref()) {
                    chain.restore(&t.org_id, gctx, &mut cached).await;
                }
                metrics::counter!(names::EXACT_CACHE_HITS_TOTAL).increment(1);
                return Ok((cached, route_headers));
            }
            metrics::counter!(names::EXACT_CACHE_MISSES_TOTAL).increment(1);
            Some(key)
        }
        _ => None,
    };

    // F-001：仅对真实 Anthropic provider 链预取，且 loopback 永远关闭；OpenAI/Gemini 链仍由上游
    // 按原语义处理 URL。（审计 2026-09-23 F-02：预取调用点移到下方 data_permit 之后——预取的
    // 下载字节走数据面内存，必须先过并发闸，否则无 permit 的请求也能把内存吃满。）

    // ADR 0019 D3 · L1 前缀缓存编排（opt-in org）：给未自带断点的请求注入 provider 原生前缀缓存控制
    // （anthropic system-prompt-only `cache_control` / openai `prompt_cache_key`）。未 opt-in / passthrough → no-op。
    // **必在 L0 精确缓存键计算之后**：L0 键 = 客户端原始请求的无损哈希，不含FFLOCore注入（否则 L1 注入污染 L0 键、
    // 且 L0 命中早返时注入白做）；此处只在 L0 miss、真要触内核的路径上注入。
    //
    // openai 协议作用域**无条件**填装（非 opt-in 专属）：客户端自带的仅-OpenAI 顶层参数
    // （`store`，kernel `OPENAI_ONLY_EXTRA_KEYS`）依此展开
    // provider-scoped 条目、failover 到 anthropic 协议 provider 时自动不注入；不填则
    // 内核整批弃置 + lossy。opt-in 仅门控网关**主动**注入（L1 前缀缓存），与作用域元数据解耦。
    let openai_scope = match &req.route {
        Route::Model(m) => slot.openai_cache_scope(m),
        Route::Function(_) => None,
    };
    req.openai_cache_scope = openai_scope.clone();
    if let Some(t) = tenant.as_ref()
        && state.prefix_cache_opted_in(&t.org_id.0)
    {
        inject_prefix_cache(&mut req, &t.org_id.0, openai_scope);
    }

    // F15（审计 R7）：前置闸全过后、触内核前取数据面并发额度——耗尽即时 503 卸载不排队；
    // 非流式持 permit 到本函数返回（罩住 infer + guardrail post + 旁路 spawn 派发）。
    let _data_permit = state.data_permit().ok_or(IngressError::Overloaded)?;
    // F-001：精确缓存 miss 后、上游调用前，才触碰客户端提供的图片 URL（F-02：在 permit 之后——
    // 预取下载字节走数据面内存，必须先过并发闸）。
    if route_needs_image_prefetch(&slot, &req) {
        prefetch_image_urls(&mut req.ir).await?;
    }
    // ADR 0018 Layer C'：自适应准入闸——凭证解析 + 数据面额度全过后、触内核前 cheap-reject（只有真要打
    // 上游的请求才消耗滑窗额度，codex P2：本地 403/503 失败不污染滑窗）。scope = **凭证池**标识，据实际
    // 解析出的 `req.credentials` 判定（codex P1）：非空 = 解析出 per-org/全局凭证 → org 池；空 = 回落共享
    // env key → `__shared__` 池（同 key 的多租户共享学习信号、合力保护上游账号池，不被各自孤立成误判）。
    // ARCH-1 Block C：两闸 admit + `kernel.infer` + 反馈/失败关联抽为 `infer_with_rotation_retry`
    // 单一真源，两路共用；该块内含**上游 429 跨槽重试**（同池换账号 key 重发，不跨 provider）。
    // ⑤ P0-1 测量：槽标签在 `rotated_slots` 被 move 前固化（见 [`rotation_slot_of`]）。
    let rotation_slot = rotation_slot_of(&rotated_slots);
    // 换模型检测的**预期侧**先固化：`req` 即将被 move 进内核，之后再取不到（P0-2，见 observe_served_model）。
    let expected_upstream = expected_upstream_model(&req).map(str::to_owned);
    let infer_result = infer_with_rotation_retry(
        state,
        &slot,
        &kernel,
        tenant.as_ref(),
        req,
        rotated_slots,
        route_is_single_provider,
        timeout,
    )
    .await?;
    let out = infer_result
        .map_err(|_| IngressError::Timeout)? // 外层超时（per-model，跨重试共享同一 deadline）
        .map_err(IngressError::Kernel)?; // 内核推理结果
    match out {
        KernelOutput::NonStreaming(mut resp) => {
            // ⑤ P0-1 测量：按槽记上游缓存三量。放在 guardrail **之前**——被拦下的响应同样消耗了上游
            // token，漏记会让命中率只统计「活下来的请求」= 偏乐观样本。
            record_upstream_cache_by_slot(rotation_slot.as_deref(), &resp.usage);
            // 换模型检测（P0-2）：一次纯观测比对，放在 guardrail/留存/还原**之前**——本函数只读
            // `served_model` 与请求侧名字，不碰响应内容，也不改任何后续步骤的输入。
            observe_served_model(expected_upstream.as_deref(), &resp);
            // P3④：guardrail 出栈 + 可逆还原。三步**严格定序**（spec §3.4）：
            //   1. post：输出审核（Block→4xx）+ 不可逆出栈 redact（防模型回吐 invented PII）。
            //   2. retention snapshot（full 档）：在还原**之前**取 surrogate 态——留存内容库绝不存原始 PII。
            //   3. restore：可逆 surrogate→原文，仅改**回客户端那一份**。
            // 承重：模型只见脱敏输入 → 响应只含 surrogate 句柄/模型自有内容、绝不含原始 PII；原始 PII 仅在
            // restore 时重新进入客户端副本。故 snapshot（步2）物理早于 restore（步3）。
            let guardrail_org = tenant
                .as_ref()
                .map(|t| t.org_id.clone())
                .unwrap_or_else(|| OrgId(String::new()));
            if let (Some(chain), Some(gctx)) = (state.guardrail(), guardrail_ctx.as_ref())
                && let fflocore_guardrail::GuardrailDecision::Block { reason } =
                    chain.post(&guardrail_org, gctx, &mut resp).await
            {
                metrics::counter!(names::GUARDRAIL_BLOCKS_TOTAL, names::L_REASON => reason.clone())
                    .increment(1);
                settle_non_streaming_billing(
                    &slot,
                    &resp,
                    &mut metering_ctx,
                    &mut budget_reservation,
                    &mut tpm_reservation,
                    occurred_at,
                );
                return Err(IngressError::GuardrailBlocked(reason));
            }
            // ④.1 步2：full 档留存响应 snapshot（还原前 surrogate 态）。仅 full 档求值（避免 metadata 档白拷
            // 大响应体）；非 full → None（与下方 retention 的 `(tier==Full).then` 语义一致）。
            let retention_response_snapshot = retention_ctx
                .as_ref()
                .and_then(|rctx| (rctx.tier == RetentionTier::Full).then(|| resp.output.clone()));
            // ADR 0019 D2 · L0 写回：缓存 **surrogate 态**响应（restore 前、与 retention snapshot 同窗），
            // 仅 miss 路径（`exact_cache_key=Some`）。fire-and-forget 有界 spawn 不拖热路径；写失败仅 warn
            // （缓存是优化、缺失只是下次 miss）。命中已早返，到此必为「opt-in + 可缓存（非流式）+ miss」。
            if let (Some(cache), Some(key)) = (state.exact_cache(), exact_cache_key) {
                let val = resp.clone(); // surrogate 态（restore 在下方、只改客户端副本）
                let ttl = cache.ttl_secs();
                spawn_sink(&EXACT_CACHE_SINK_GATE, "exact_cache", async move {
                    cache.put(&key, &val, ttl).await;
                });
            }
            // ④.1 步3：可逆还原——把句柄换回原文，仅改回客户端的 `resp`（snapshot 已固化 surrogate 态）。
            if let (Some(chain), Some(gctx)) = (state.guardrail(), guardrail_ctx.as_ref()) {
                chain.restore(&guardrail_org, gctx, &mut resp).await;
            }
            // P2b.1（D3）：响应后异步落四维账本——经 [`spawn_sink`] 有界旁路（审计 R7/F14）不拖热路径；
            // sink 内部写失败仅 warn（对内最终一致）；`inference_id`(=resp.id) 唯一 + 库侧 ON CONFLICT
            // 幂等，重试不重复计费。
            // P2b.1/P2b.3：成功响应后落账并回填 TPM；两项在审核 Block 分支也必须执行。
            settle_non_streaming_billing(
                &slot,
                &resp,
                &mut metering_ctx,
                &mut budget_reservation,
                &mut tpm_reservation,
                occurred_at,
            );
            // P3b.1：响应后旁路把推理元数据落 CH——独立 if let（与 metering/限流解耦）；spawn 不拖热路径，
            // sink 内写失败仅 warn。trace_id 在此（span 仍活）捕获：W3C 优先、回退 x-request-id。
            if let Some(rctx) = retention_ctx {
                let trace_id = current_w3c_trace_id().or_else(|| request_id.clone());
                // full 档：用**还原前** snapshot（surrogate 态，§3.4）入 record（sink 落 S3）；非 full → None。
                let response = retention_response_snapshot;
                let rec = InferenceRecord {
                    inference_id: resp.id.clone(),
                    trace_id,
                    request_id,
                    org_id: rctx.org_id,
                    team_id: rctx.team_id,
                    project_id: rctx.project_id,
                    virtual_key_id: rctx.virtual_key_id,
                    model: rctx.model.clone(),
                    // served_by 归因修复：与上方 metering 同口径（单 provider 确定性归因）——同读
                    // `slot` 快照，同一 inference_id 的账本行与留存行绝不因 reload 窗口归因到不同代。
                    provider: slot
                        .single_provider_for(&rctx.model)
                        .or_else(|| resp.served_by.as_ref().map(|p| p.0.clone()))
                        .or_else(|| slot.primary_provider_for(&rctx.model)),
                    finish_reason: finish_reason_str(resp.finish_reason).to_string(),
                    streaming: false,
                    usage: resp.usage,
                    latency_ms: Some(retention_started.elapsed().as_millis() as u64),
                    // 非流式没有「首字」这个时刻——整份响应一次到达。写 `None`（缺失诚实），
                    // 绝不写成 0 或等于 latency（会把 p50/p95 的分母污染成假数据）。
                    ttft_ms: None,
                    route_decision: rctx.route_decision, // P3③ L3 路由决策串（effective/shadow/passthrough）
                    tier: rctx.tier,                     // P3b.2：per-tenant 解析档位
                    ts: chrono::Utc::now(),
                    request: rctx.request, // full 档才 Some（move 前已 clone）
                    response,
                    redacted_at_capture: rctx.redacted_at_capture, // F11：持久化真实脱敏态
                    prompt_fingerprint: rctx.prompt_fingerprint,   // F9.3.2：摄入期算（全档可用）
                    session_id: rctx.session_id,                   // 客户端会话身份（空串=未采到）
                    subagent: rctx.subagent,
                };
                let sink = rctx.sink;
                spawn_sink(&RETENTION_SINK_GATE, "retention", async move {
                    sink.record(rec).await;
                });
            }
            Ok((resp, route_headers))
        }
        // 非流式请求却回流（不应发生）：内部不一致。
        KernelOutput::Streaming(_) => Err(IngressError::Internal("内核对非流式请求返回了流式响应")),
    }
}

/// Chat / Responses / Anthropic 的 model 在 body（`to_ir` 已填 `model_hint`）；缺失即非法请求。
fn require_model(ir: &IrRequest) -> Result<String, IngressError> {
    ir.model_hint.clone().ok_or(IngressError::MissingModel)
}

/// 反序列化后的入站结构界限闸（审计 FINDING-19/B7）：把 [`IrRequest::check_limits`] 收拢到一处，4 入口
/// 协议 `to_ir` 之后、鉴权/推理之前统一执法。超限 → 413（detail 仅维度+数值，不回显客户端内容）。
/// 用默认 [`IrLimits`]：对正常流量零影响，只拒退化结构（详见 [`IrLimits`] 文档的取舍说明）。
fn enforce_ir_limits(ir: &IrRequest) -> Result<(), IngressError> {
    ir.check_limits(&IrLimits::default())
        .map_err(|e| IngressError::PayloadTooLarge(e.to_string()))
}

// ───────────────────────── 流式（SSE） ─────────────────────────
// P1.5b：Chat 无状态 `data:` 帧（逐 chunk 序列化协议块）。
// P1.5c：Gemini 改 `scan` 驱动合成器（工具调用须跨块累积为整 functionCall）；Anthropic / Responses 事件型
//        `event:`+`data:` 帧（`scan` 驱动各协议状态机合成器逐 chunk 出帧序列）。

/// 流式计量上下文（响应流尾构造 `UsageEvent` 所需维度）。须在 `KernelRequest::new` 之前构造
/// （`Route::Model(model)` 会 move `model`），各维度 clone 出来供流尾异步落账。
pub(crate) struct StreamMeterCtx {
    sink: Arc<dyn MeteringSink>,
    org_id: OrgId,
    model: String,
    team_id: String,
    project_id: String,
    virtual_key_id: String,
    /// served_by 归因（单 provider 模型才 `Some`，见 `state::single_provider_for`）：流尾落账时
    /// 拿不到 `state`，构造时（handler 内）预解析。
    provider: Option<String>,
    /// 别名价格继承（同 [`UsageEvent::upstream_model`]）：虚拟别名的上游真名，构造时（handler 内、拿得到
    /// `state`）预解析——流尾落账时 sink 据此在别名无价时回落上游查价。`None` = 别名即真名。
    upstream_model: Option<String>,
    /// F9（审计 R8）：预算预留凭据——随流存活，流尾账本行写入后归还（settle 移入 spawn 闭包尾部）；
    /// 流中途 drop → 随 ctx 一并 drop 归还（该请求最终是否落账由 F28 的 Drop 落账路径决定）。
    reservation: Option<BudgetReservation>,
    /// 计费墙钟（同 [`UsageEvent::occurred_at`]）：**开流时刻**固化，而非流尾结算时刻。
    /// 峰谷时段档据此判窗——一条 08:58 开始、09:05 结束的长流按「平时」计，与厂商按请求受理时刻计费一致；
    /// 若改用流尾时刻会把它按高峰 2× 计 = 超收（违 D4）。
    occurred_at: chrono::DateTime<chrono::Utc>,
    /// F28 断流兜底的 input 估算（`estimate_input_tokens`，move `ir` 前算）：客户端中途断连、上游从未
    /// 送来真实 usage 块（TZ 把逐块 usage 剥到流尾，见 [`stream::MeteredStream`]）时，用它 + 已观测 output
    /// 估算构造一条兜底账本行。**下界方向**（文本字节/4 + 每张图一个保守常数、**不按宽高算**，
    /// 同 admission 预留口径）——宁少勿多不超收（D4）。图像为何在这条路径上刻意不按宽高算，
    /// 见 `fflocore_metering::ImageTokenBasis::ProviderAgnosticFloor`。
    input_estimate: u64,
    /// ⑤ P0-1 测量：本请求的轮换槽标签（`None` = 无轮换/混链多池 → 记 `BASE_SLOT`）。
    /// 在 `rotated_slots` 被 move 进内核前由 [`rotation_slot_of`] 固化——流尾（poll 内）早已拿不到它。
    /// 只喂缓存命中观测指标，不参与计费。
    rotation_slot: Option<String>,
}

/// 流式内容留存上下文（P3b.1，流尾构造 `InferenceRecord` 所需）。须在 [`open_stream`] 的 inference
/// span 内（move `model` 前）构造：**trace_id 此刻就捕获**——流被 poll 时（流尾落账处）span 已关、
/// 取不到 W3C trace_id。`started` = 流建立时刻，`latency_ms` = open→流尾。
pub(crate) struct StreamRetentionCtx {
    sink: Arc<dyn RetentionSink>,
    org_id: String,
    team_id: String,
    project_id: String,
    virtual_key_id: String,
    model: String,
    /// served_by 归因（同 [`StreamMeterCtx::provider`]，构造时预解析）。
    provider: Option<String>,
    /// P3③ L3 路由决策串（同 NonStreamRetentionCtx）。
    route_decision: String,
    trace_id: Option<String>,
    request_id: Option<String>,
    started: std::time::Instant,
    /// P3b.2 per-tenant 档位（off 档不建 ctx；full 档触发流式内容累计 + S3）。
    tier: RetentionTier,
    /// P3b.2 full 档：`open_stream` move `ir` 前 clone 的请求体（full 才 `Some`）。
    request: Option<IrRequest>,
    /// 审计 F11：捕获时该 org 的 guardrail PII 脱敏是否真实生效（同 NonStreamRetentionCtx）。
    redacted_at_capture: bool,
    /// P5.2b·F9.3.2 去重：摄入期从 `ir` 算的归一化 prompt SHA-256（同 NonStreamRetentionCtx，全档可用）。
    prompt_fingerprint: String,
    /// 客户端会话 id / 子代理名（同 NonStreamRetentionCtx；空串 = 未采到）。
    session_id: String,
    subagent: String,
}

/// 流式 full 档内容累计器（跨块拼接 text / reasoning / tool-call 增量），流尾组装为 `Vec<IrOutputItem>`
/// 入 S3 response.json——与非流式 full 档同 schema。非流式 `IrResponse.output` 现成；流式须自累。
///
/// 折叠口径本身是 [`fflocore_ir::IrResponseAccumulator`]（P1：流式/非流式统一的**唯一实现**）；
/// 本类型只加留存专属策略——字节上限与超限降级。
///
/// F16（审计 R7）：带字节上限——provider 无界涓流时累计器曾是内存放大器（活到连接死亡）。超限即清空
/// 已积内容（释放内存、后续增量直接丢），流尾据此降级 metadata 真实写行。
#[derive(Default)]
struct StreamContentAcc {
    inner: IrResponseAccumulator,
    /// 累计字节上限（text/reasoning/arguments 增量之和）；`0` = 不设限（`FFLOCORE_RETENTION_STREAM_BYTE_CAP=0`）。
    cap: usize,
    /// 已吸收的增量字节数；超限后不再被读——`absorb` 的 `overflowed` 早退短路了唯一两处读点，见其内注释。
    absorbed: usize,
    /// 超限标志：流尾降级 metadata + oversize 打点（见 [`MeteredStream`]）。
    overflowed: bool,
}

/// 流式工具调用累计（按 `index` 聚合：首片带 id/name，后续片仅追加 arguments 片段）。留存累积器（经
/// [`IrResponseAccumulator`]）与边界缓冲流（[`RestoreStream`]/[`RedactStream`]，PII 还原/脱敏需整段
/// 参数才能判定句柄边界）共用的**分片容器**；折叠成输出项的口径在累积器里，此处只存原始片段。
struct StreamToolCall {
    index: u32,
    id: String,
    name: Option<String>,
    arguments: String,
}

impl StreamContentAcc {
    /// 带字节上限构造（cap 来自 `FFLOCORE_RETENTION_STREAM_BYTE_CAP`，经 AppState 注入）。
    fn with_cap(cap: usize) -> Self {
        Self {
            cap,
            ..Self::default()
        }
    }

    /// 吸收一个增量：text/reasoning 拼接、tool-call 按 index 聚合。超限后丢增量（见结构体注释）。
    fn absorb(&mut self, delta: &IrDelta) {
        if self.overflowed {
            return;
        }
        self.absorbed += match delta {
            IrDelta::Text { text } => text.len(),
            IrDelta::Reasoning { text } => text.len(),
            IrDelta::ReasoningSignature { signature } => signature.len(),
            IrDelta::RedactedReasoning { data } => data.len(),
            IrDelta::ToolCall { arguments, .. } => arguments.len(),
        };
        if self.cap > 0 && self.absorbed > self.cap {
            self.overflowed = true;
            // 释放已积内存：超限条目整条降级 metadata，半截内容不再有用。
            // `absorbed` 不必清零——它只在 `overflowed == false` 时被读到，此后本字段即死。
            self.inner = IrResponseAccumulator::new();
            return;
        }
        // 折叠口径与统一累积器同源（见类型注释）；`absorb_delta` 只看增量、不碰块级元数据。
        self.inner.absorb_delta(delta);
    }

    /// 流尾组装：见 [`IrResponseAccumulator::into_output`]。**恒返 Vec**（可空）——调用方对 full 档恒
    /// `Some`，与非流式 `response=Some(resp.output)`（空亦 Some）对称，避免空流不写 response.json。
    fn into_response(self) -> Vec<IrOutputItem> {
        self.inner.into_output()
    }
}

/// 按 TZ 流式 usage 聚合口径（per-field 取最大，见
/// `tensorzero_core::inference::types::usage::aggregate_usage_from_single_streaming_model_inference`）
/// 合并两个 IR usage。多家上游一次推理会跨块多次报 usage：OpenAI 兼容单发终块（最大即该值）；
/// **Anthropic 流式在 `message_start` 报 input、在 `message_delta` 报最终 output**（两块各带 usage）；
/// 累积型上游逐块累加（最大即最终累积值）。逐字段取最大对三者皆正确。
///
/// 实现落在 [`fflocore_ir::aggregate_usage`]：流式累积器（`IrResponseAccumulator`）与计量 tap 必须
/// 同口径，否则「留存 response.usage」与「账本 usage」会漂移。此处保留本名以承接既有调用与测试。
fn max_usage(a: IrUsage, b: IrUsage) -> IrUsage {
    fflocore_ir::aggregate_usage(a, b)
}

// ───────────────────────── 后台 sink 任务界限（审计 R7/F14·F30） ─────────────────────────

/// 每 sink 类别的在途任务上限。**按类别隔离**而非共享一池：留存 S3/CH brownout 把额度占满时，
/// 计量（收入完整性）不被株连丢账。256 × 内部超时（CH 10s 级）对常态毫秒级写绰绰有余。
const SINK_MAX_INFLIGHT: usize = 256;
/// 单任务兜底超时：防 sink 内部缺超时的路径挂死、永占额度（主控仍是 sink 自身的细粒度超时）。
const SINK_TASK_TIMEOUT: Duration = Duration::from_secs(60);

static METERING_SINK_GATE: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(SINK_MAX_INFLIGHT);
static RATELIMIT_SINK_GATE: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(SINK_MAX_INFLIGHT);
static RETENTION_SINK_GATE: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(SINK_MAX_INFLIGHT);
/// ADR 0018 Layer C'：自适应限速反馈（成功 AI / 上游 429 MD）的有界 spawn 闸（同上，不拖热路径）。
static ADAPTIVE_SINK_GATE: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(SINK_MAX_INFLIGHT);
/// ADR 0019 D2：L0 精确缓存 miss 后写回（fire-and-forget，不拖热路径）的有界 spawn 闸。
static EXACT_CACHE_SINK_GATE: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(SINK_MAX_INFLIGHT);

static SINK_TASKS: OnceLock<tokio_util::task::TaskTracker> = OnceLock::new();

fn sink_tasks() -> &'static tokio_util::task::TaskTracker {
    SINK_TASKS.get_or_init(tokio_util::task::TaskTracker::new)
}

/// 等待已接收的旁路 sink 任务完成。主服务停止接收新请求后调用，避免正常关停丢失计量/留存。
pub async fn wait_for_sink_tasks() {
    let tasks = sink_tasks();
    tasks.close();
    if tokio::time::timeout(Duration::from_secs(30), tasks.wait())
        .await
        .is_err()
    {
        tracing::warn!("后台 sink 任务在 30 秒关停窗口内未排空，剩余任务被终止");
    }
}

/// TPM admission 预留的请求级 RAII 兜底。preadmit 放行后，任何尚未把所有权交给流尾/响应后结算的
/// 错误路径都必须释放预留；正常结算前先 take，避免 Drop 重复回填。
struct TpmReservationGuard {
    reservation: Option<(Arc<dyn RateLimitGate>, String, u64)>,
}

impl TpmReservationGuard {
    fn new(
        rate_limiter: Option<Arc<dyn RateLimitGate>>,
        tenant: Option<&TenantContext>,
        reserved: u64,
    ) -> Self {
        let reservation = rate_limiter
            .zip(tenant)
            .map(|(gate, tenant)| (gate, tenant.virtual_key_id.0.clone(), reserved));
        Self { reservation }
    }

    fn from_context(reservation: Option<(Arc<dyn RateLimitGate>, String, u64)>) -> Self {
        Self { reservation }
    }

    fn reserved(&self) -> Option<u64> {
        self.reservation.as_ref().map(|(_, _, reserved)| *reserved)
    }

    fn take_context(&mut self) -> Option<(Arc<dyn RateLimitGate>, String, u64)> {
        self.reservation.take()
    }

    fn settle(&mut self, actual: u64) {
        if let Some(reservation) = self.reservation.take() {
            spawn_tpm_settlement(reservation, actual);
        }
    }
}

impl Drop for TpmReservationGuard {
    fn drop(&mut self) {
        let Some(reservation) = self.reservation.take() else {
            return;
        };
        if tokio::runtime::Handle::try_current().is_ok() {
            // 请求在准入后异常结束：只释放 admission 预留，不把未完成请求计入实际用量。
            spawn_tpm_settlement(reservation, 0);
        } else {
            // 与 BudgetReservation 的无 runtime 行为一致：进程退出时由限流窗口自然衰减。
            tracing::warn!("TPM 预留在 Tokio runtime 外释放，无法异步回填；将由限流窗口自然衰减");
        }
    }
}

/// ADR 0018 Layer C'：据内核推理结果把反馈喂给自适应限速闸（fire-and-forget，不拖热路径）。
/// - 成功 → `on_success`（按回探窗加性升，真升则计 probe 指标）。
/// - 上游全链 429（[`KernelError::UpstreamRateLimited`]）→ `on_upstream_throttle`（乘性降 + 退避窗，
///   真降则计 decrease 指标；退避窗内的突发去重不计）。
/// - 超时 / 其它错误 → **不喂**（不惩罚非 429 失败、不把超时误当成功奖励）。
///
/// `ctx=None`（未配自适应）→ no-op。非流式与流式两路共用（流式 `Ok(Ok(Streaming))` = 开流成功）。
/// ADR 0019 D3 · L1 = provider 原生前缀缓存编排（调用方已校验 org opt-in `prefix_cache_opted_in`）。给
/// **未自带断点**的请求主动注入，让没设缓存控制的客户端也吃到前缀缓存降本：
/// - **(A) anthropic 路由**（`req.cache_scope` 非空）：注入 system-prompt-only `cache_control:{ephemeral}` 扩展
///   节点 → 复用 P2.3 `cache_control`→`extra_body` 注入机器（内核 `merge_cache_entries` 按 anthropic provider
///   作用域展开）。**仅当客户端未自带 `cache_control`**（尊重其 4 断点预算、不抢位）**且 system 非空**时注入；
///   system 不足最小可缓存长度时上游静默不缓存（无错、无写费），故无需在此估 token。
/// - **(B) openai 路由**（`openai_scope` 非空）：设 `prompt_cache_key=org_id` 提前缀缓存命中率（OpenAI 前缀
///   缓存本就自动，此 key 仅改善路由聚合）→ 内核按 openai provider 作用域 provider-scoped 展开。
///   ⚠️ **已知限制（opt-in 收敛）**：`openai_scope` 收**所有** `type="openai"` 上游（含国产 OpenAI 兼容 shim
///   mimo/deepseek 等），它们对 `prompt_cache_key` 这一 OpenAI 私有字段的容忍**因厂而异**（多数忽略未知字段，
///   但无保证；且 shim 无 OpenAI 前缀缓存，此 key 在其上零收益）。爆炸半径被 per-org opt-in 限死——opt-in 前
///   应确认该 org 流量的 openai 上游容忍此字段。后续可加「遵循该字段的 provider 白名单」精化（fast-follow）。
///
/// **多租户安全**（与 L0/L2 本质不同）：前缀缓存命中只复用**前缀 KV 计算**、**绝不返他人输出**（模型仍对后缀
/// 重新生成）；且上游按内容键 + 账号/workspace 隔离。注入只作用于 opt-in org 自己的 system 块（其自有提示）/
/// 其请求的 `prompt_cache_key`，不跨租户共享私有数据。
fn inject_prefix_cache(
    req: &mut KernelRequest,
    org_id: &str,
    openai_scope: Option<fflocore_kernel::CacheControlScope>,
) {
    // (A) Anthropic system-prompt-only：anthropic 路由 + 客户端未自带 cache_control + system 非空。
    let anthropic_route = req
        .cache_scope
        .as_ref()
        .is_some_and(|s| !s.provider_names.is_empty());
    let client_has_cache_control = req
        .ir
        .extensions
        .iter()
        .any(|e| e.kind == fflocore_ir::ExtKind::CacheControl);
    let system_present = req
        .ir
        .instructions
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    if anthropic_route && !client_has_cache_control && system_present {
        // payload 形态 = fflocore-ir convert/anthropic 捕获契约（markers + system{covers,value}）→
        // 内核 lower_cache_control 映射为 `/system/0/cache_control`。
        req.ir.extensions.push(fflocore_ir::IrExtNode {
            kind: fflocore_ir::ExtKind::CacheControl,
            payload: serde_json::json!({
                "markers": 1,
                "system": { "covers": 1, "value": { "type": "ephemeral" } }
            }),
        });
    }
    // (B) OpenAI prompt_cache_key：openai 路由设 per-org key（provider-scoped，内核展开 /prompt_cache_key）。
    // 客户端**显式自带** `prompt_cache_key` 且落在 Raw extra（chat 线未建模字段的现状路径；Responses
    // 线已在 convert 层建模吸收、不会出现在 Raw）时让位不抢注——与 (A) 的「客户端未自带
    // cache_control」同一判据哲学，避免客户端 Always 条目与网关 ModelProvider 条目同指针双写
    // （谁后写谁赢的次序耦合）。
    let client_has_prompt_cache_key = req.ir.extensions.iter().any(|e| {
        e.kind == fflocore_ir::ExtKind::Raw && e.payload.get("prompt_cache_key").is_some()
    });
    if openai_scope
        .as_ref()
        .is_some_and(|s| !s.provider_names.is_empty())
    {
        if !client_has_prompt_cache_key {
            req.prompt_cache_key = Some(org_id.to_string());
        }
        req.openai_cache_scope = openai_scope;
    }
}

/// ADR 0018 Layer C''：上游 provider **静态**额度闸——运营照供应商文档填的已知硬额度（如 NVIDIA NIM 免费档
/// 40 rpm/key），超了直接 429，不必先挨一次上游 429 才由 Layer C' 的 AIMD 学到。
///
/// **provider 归属口径逐字复用 served_by 归因**（`single_provider_for` → `primary_provider_for`）：
/// 单 provider 模型由活配置确定归因；多 provider failover 链取**链首**推断。
/// **已知不精确（安全方向已择）**：链首非本 provider、但请求在 TZ 侧 failover **落到**本 provider 时不计数
/// （TZ 拥有链迭代、公共响应不暴露真 serving provider，零-TZ 边界 ADR 0010）——即失败回落流量**不消耗**
/// 本闸额度，闸偏松而非偏紧。反之链首是本 provider、实际却 failover 走了别家的请求**会**计数（偏紧）。
/// 两向偏差都只影响「何时开始自限」的精度，不产生错误拦截；真额度耗尽仍由 Layer A/C' 的上游 429 兜底。
///
/// 键控**三维 = (凭证池 scope × provider × 凭证槽)**，逐维都不能省（codex P1）：
/// - `scope`：额度是**账号**的。per-org BYOK 下 A、B 两租户各自带 nvidia key、各有一份 40；省掉这维
///   会把两家挤进同一个 40 桶、让 A 的流量把 B 误 429。判定逐字同 [`adaptive_feedback_ctx`]
///   （解析出凭证 → org 池；回落共享 env key / 无租户 → `__shared__` 池，同 key 的多租户合力共担）。
/// - `provider`：各上游各有各的额度。
/// - `slot`（`rotated_slots`）：轮换池 N 把 key ≈ N×额度，故每把 key 独立一个桶。恰好轮换了一个池 →
///   用选中的成员槽；否则（无轮换 / 混链多池）→ 该池内该 provider 的流量共用 [`BASE_SLOT`] 一个桶
///   （保守偏紧，与 [`adaptive_feedback_ctx`] 的同款退化一致）。
///
/// 未配本闸 / 该 model 归不出 provider / 该 provider 没配额度 → `Allow`（零开销，不触 Redis）。
/// `model` 取 `req.ir.model_hint`（路由后已同步为 effective 基名，同 [`adaptive_feedback_ctx`]）——
/// 入口局部的 `model` 绑定此时已被 `build_kernel_request` 移走，请求内唯一存活的真源就是它。
async fn admit_upstream_rpm(
    state: &AppState,
    slot: &KernelSlot,
    tenant: Option<&TenantContext>,
    req: &KernelRequest,
    rotated_slots: &[String],
) -> Result<(), IngressError> {
    let Some(gate) = state.upstream_rate_limiter() else {
        return Ok(());
    };
    let Some(model) = req.ir.model_hint.as_deref() else {
        return Ok(());
    };
    let Some(provider) = slot
        .single_provider_for(model)
        .or_else(|| slot.primary_provider_for(model))
    else {
        return Ok(());
    };
    let scope = match tenant {
        Some(t) if !req.credentials.is_empty() => t.org_id.0.as_str(),
        _ => "__shared__",
    };
    let cred_slot = match rotated_slots {
        [only] => Some(only.as_str()),
        _ => None,
    };
    if let UpstreamVerdict::Throttled { retry_after_secs } =
        gate.admit(scope, &provider, cred_slot).await
    {
        metrics::counter!(names::UPSTREAM_RPM_THROTTLED_TOTAL, names::L_PROVIDER => provider)
            .increment(1);
        return Err(IngressError::RateLimited {
            // scope 进客户端错误文案（`rate limit exceeded for {scope}`）。用 `upstream_rpm` 而非裸
            // `upstream`——后者会与「上游**回**了 429、网关透传」（Layer A）读混，那是完全不同的因果。
            scope: "upstream_rpm".to_string(),
            retry_after_secs,
        });
    }
    Ok(())
}

/// ADR 0018 Layer C'：构造自适应限速 (gate, scope, model) 上下文。**须在凭证解析（`resolve_credentials`）
/// 之后调用**——`scope` = 凭证池标识，据**实际解析出的 `req.credentials`** 判定（codex P1）：
/// - 非空 = 解析出 per-org / 全局凭证 → `org_id` 池（per-org BYOK 一租户被限只降它自己的池）；
/// - 空 = 回落共享 env key（或 passthrough 无租户）→ `__shared__` 池（同一上游 key 的多租户共享学习信号、
///   合力保护账号池，不各自孤立致误判）。
///
/// 残留（已知、安全方向）：admin 配的**全局共享 slot**（`/admin/credentials`）在 resolve_all 下也非空 → 被判
/// org 池 → 多租户共享该全局 key 时各自孤立学习（过度隔离，不跨租户污染、只是共享池保护稍弱）。env 回落与
/// per-org BYOK 两类主流部署判定准确。`model` = effective 基名（`ir.model_hint`，路由后已同步）。未配 → None。
/// [`feed_adaptive`] 上下文：(自适应闸, 凭证池 scope, effective model, 可选轮换成员槽)。
/// 末位 slot：`Some` = 本请求走了凭证轮换 → per-key 学习态键；`None` = 无轮换 → (scope, model) 模型级键。
type AdaptiveCtx = (Arc<dyn AdaptiveRateGate>, String, String, Option<String>);

fn adaptive_feedback_ctx(
    state: &AppState,
    tenant: Option<&TenantContext>,
    req: &KernelRequest,
    rotated_slots: &[String],
) -> Option<AdaptiveCtx> {
    let gate = state.adaptive_rate_limiter()?;
    let scope = match tenant {
        Some(t) if !req.credentials.is_empty() => t.org_id.0.clone(),
        _ => "__shared__".to_string(),
    };
    let model = req.ir.model_hint.clone().unwrap_or_default();
    // 方案 A：仅当本请求**恰好轮换了一个池**时，选中的成员槽 → per-key 学习态（一把 429 只降它自己）。
    // 混链/多池路由（`single_provider_for`=None → `route_provider`=None → 每个池都轮换，`rotated_slots`
    // 多条）下 `first()` 归属的池是 HashMap 迭代序的任意一条、可能把 A 池的 429 错记到 B 池的 key（codex P2）；
    // 故 ≠1 条时退回 (scope, model) 模型级键（与无轮换同，行为保守正确）。
    let slot = match rotated_slots {
        [only] => Some(only.clone()),
        _ => None,
    };
    Some((gate, scope, model, slot))
}

fn feed_adaptive(
    ctx: Option<AdaptiveCtx>,
    result: &Result<Result<KernelOutput, KernelError>, tokio::time::error::Elapsed>,
) {
    let Some((gate, scope, model, slot)) = ctx else {
        return;
    };
    enum Fb {
        Success,
        Throttled(Option<u64>),
    }
    let fb = match result {
        Ok(Ok(_)) => Fb::Success,
        Ok(Err(KernelError::UpstreamRateLimited { retry_after_secs })) => {
            Fb::Throttled(*retry_after_secs)
        }
        _ => return, // 超时 / 其它错误：不喂反馈。
    };
    spawn_sink(&ADAPTIVE_SINK_GATE, "adaptive", async move {
        match fb {
            Fb::Success => {
                if gate
                    .on_success(&scope, &model, slot.as_deref())
                    .await
                    .is_some()
                {
                    metrics::counter!(names::ADAPTIVE_RATE_PROBE_TOTAL).increment(1);
                }
            }
            Fb::Throttled(ra) => {
                if gate
                    .on_upstream_throttle(&scope, &model, slot.as_deref(), ra)
                    .await
                    .is_some()
                {
                    metrics::counter!(names::ADAPTIVE_RATE_DECREASE_TOTAL).increment(1);
                }
            }
        }
    });
}

/// 方案 A 账号级失败关联：本请求用了轮换成员 slot（`rotated_slots`）且最终以上游错误告终 → 逐 slot 记
/// `credential_rotation_error_total{slot, reason}`。与 `_total{slot}`（使用数）配对即得每账号失败率——
/// 判「模型级共享限流 vs per-key 限流」的数据源。超时不记（与 [`feed_adaptive`] 同口径：超时非账号信号）、
/// 成功不记。混链池偏保守：账号 429 被 **TZ 链内 failover** 救活时最终为成功、不计入（网关侧看不见链内
/// per-key 429，见 names.rs 精确性注）——属低估非误报。
///
/// 注意与**网关侧跨槽重试**（[`infer_with_rotation_retry`]）的分野：那条路上每次尝试各调本函数一次，
/// 故首发 429 **会**被记在它自己的槽上、随后换槽成功的那次不记。这是刻意的——本指标要答的是「每把 key
/// 各自的失败率」，不是「用户看到几次失败」。分母侧对齐：重试轮的 `CREDENTIAL_ROTATION_TOTAL` 在**闸
/// 放行后、`kernel.infer` 之前**那一刻才记（不在选中候选时记）——否则被本地闸拦下、根本没发出去的候选
/// 也会进分母，把该 key 的失败率压低。
fn record_rotation_outcome(
    rotated_slots: &[String],
    result: &Result<Result<KernelOutput, KernelError>, tokio::time::error::Elapsed>,
) {
    if rotated_slots.is_empty() {
        return;
    }
    let reason = match result {
        Ok(Ok(_)) => return, // 成功：不记
        Err(_) => return,    // 外层超时：非账号信号，不记
        // 上下文溢出：请求装不下，与 key 健康无关——池里**每把** key 都会同样失败。计进来会给所有轮换
        // 槽平均加一笔假失败，正好污染本指标要判的「模型级共享限流 vs per-key 限流」。同外层超时，不记。
        Ok(Err(KernelError::UpstreamContextOverflow)) => return,
        Ok(Err(KernelError::UpstreamRateLimited { .. })) => "rate_limited",
        Ok(Err(KernelError::UpstreamAccountError)) => "account_error",
        Ok(Err(_)) => "upstream_error",
    };
    for slot in rotated_slots {
        metrics::counter!(
            names::CREDENTIAL_ROTATION_ERROR_TOTAL,
            names::L_SLOT => slot.clone(),
            names::L_REASON => reason
        )
        .increment(1);
    }
}

/// 把本请求的**轮换槽标签**在 `rotated_slots` 被 move 进内核**之前**固化下来。
/// 恰好轮换一个池 → 该池被选中的成员槽名（`RotatedPool::chosen`）；否则（无轮换 / 混链多池）→ `None`，
/// 消费方记 `BASE_SLOT`（退化口径见 [`record_upstream_cache_by_slot`]，与 `upstream_rpm` / `adaptive` 一致）。
///
/// 为什么返回 `Option<String>` 而不是先 clone 整个 Vec：绝大多数请求 `rotated_slots` 为空（单 key 模型），
/// `None` 分支**零分配**——本函数在热路径上，别为了一个标签白拷一个 Vec。
fn rotation_slot_of(rotated_slots: &[crate::state::RotatedPool]) -> Option<String> {
    match rotated_slots {
        [only] => Some(only.chosen.clone()),
        _ => None,
    }
}

/// 按槽记上游缓存三量（P0-1 测量：验「凭证轮换是否压低缓存命中」）。**纯观测**——不参与计费、不改路由。
///
/// 标签口径与 [`admit_upstream_rpm`](rotation_slot_of) / `adaptive_feedback_ctx` **逐字同构**：恰好轮换
/// 一个池用成员槽名，其余（无轮换 / 混链多池）退化到 `fflocore_metering::BASE_SLOT`。三处必须一致——
/// 否则同一请求在 `upstream_rpm` / `adaptive` / 缓存三套指标里归属不同槽，运维对不上账。
///
/// 只有 `input_tokens > 0` 才记：没有上游用量的行（未触真上游、或断流估算兜底）进分母只会制造假命中率。
/// 详见 [`names::UPSTREAM_CACHE_INPUT_TOKENS_TOTAL`] 的口径与限度。
fn record_upstream_cache_by_slot(slot: Option<&str>, usage: &fflocore_ir::IrUsage) {
    if usage.input_tokens == 0 {
        return;
    }
    let slot = slot.unwrap_or(fflocore_metering::BASE_SLOT);
    metrics::counter!(names::UPSTREAM_CACHE_INPUT_TOKENS_TOTAL, names::L_SLOT => slot.to_string())
        .increment(usage.input_tokens);
    metrics::counter!(names::UPSTREAM_CACHE_READ_TOKENS_TOTAL, names::L_SLOT => slot.to_string())
        .increment(usage.cached_tokens);
    metrics::counter!(names::UPSTREAM_CACHE_WRITE_TOKENS_TOTAL, names::L_SLOT => slot.to_string())
        .increment(usage.cache_write_tokens);
}

/// 上游 429 跨槽重试的**额外**尝试次数上限（不含首发）。
///
/// 取 2 的依据（2026-09-01 商汤 7 账号池实测）：池成员的失败高度独立——同一时刻探 6 把 key，5 把 200、
/// 1 把 429，且那把几十秒后自愈。两次换槽已覆盖绝大多数「首发恰好撞上正被限的那把」；再往上收益迅速
/// 衰减，而每多一次就多压一次上游额度。上界同时受池内**未试过且有凭证**的成员数天然夹住。
const ROTATION_RETRY_MAX: usize = 2;

/// 同时在途的**重试底本**上限（codex 复核 P2：内存放大）。
///
/// 重试要留一份请求底本（`kernel.infer` 按值消费，失败后拿不回来），而这份底本要在**整个上游推理
/// 期间**（秒级）一直驻留。此前只算了 clone 的 CPU（memcpy 微秒级）、漏了驻留：入站体上限
/// `max_request_bytes` 默认 **2 MiB**、数据面并发 `max_concurrency` 默认 **1024**，轮换模型的流量
/// 若人人留底本，最坏会把在途载荷内存**翻一倍**（GB 级），把本可挺过的尖峰变成 OOM。
///
/// 故底本改为按额度发放，拿不到即**不留底本 = 本请求不重试**（逐字退回改动前行为，绝不失败请求）。
/// 上界因此与载荷大小解耦：≤ 64 × `max_request_bytes`（默认约 128 MiB）。选 64 而非按字节计价：
/// O(1) 无需遍历 IR 估算体积，且与本文件 [`spawn_sink`] 的「有界额度 + 拿不到就降级」范式一致。
///
/// 权衡明说：极端过载时重试静默让位于内存安全——那种时刻保住进程比救回个别 429 更要紧。
static ROTATION_RETRY_BACKUPS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(64);

/// 一次 `kernel.infer` 的原始结果（外层 per-model 超时 × 内核结果两层）。
type InferOutcome = Result<Result<KernelOutput, KernelError>, tokio::time::error::Elapsed>;

/// 上游 429 跨槽重试：把 `req` 的 `base` 槽换成一把**未试过**的同池成员密钥，返回新选中的成员槽名；
/// 池内已无可选成员 → `None`（调用方据此停止重试）。
///
/// 不重走 `resolve_credentials` 的理由：轮换只是把某成员的密钥**覆写进 base 槽**，解析出的
/// `req.credentials` 本身仍带着池里每个成员各自的条目（[`AppState::apply_credential_rotation`] 只
/// `insert` base、不动成员）——换 key 因此只是 map 内一次取值+覆写，不必再触密钥后端，也不受其缓存态影响。
///
/// ⚠️ **base 槽是特例**：base 也在成员表里（`credential-rotation.toml` 里 `sensenova_api_key` 既是
/// base 又是 members[0]），但首发轮换已把 `map[base]` 覆写成**选中成员**的密钥——base 账号自己那把
/// 从 map 里读不到了。直接把 `map[base]` 当「另一把 key」只会把刚被限流的那把原样重发。故 base 作候选时
/// 必须用 [`RotatedPool::base_secret`]（覆写**前**留下的原值）；`base_secret=None`（轮换前 map 里本就
/// 没有 base 槽）时才把 base 排除。此前是无条件排除 base，代价是 `[base, member]` 这种两成员池在选中
/// member 时一次重试都做不了（codex 四审 P2）。
fn swap_rotation_slot(
    req: &mut KernelRequest,
    base: &str,
    members: &[String],
    base_secret: Option<&ClientSecretString>,
    tried: &std::collections::HashSet<String>,
) -> Option<String> {
    let next = members
        .iter()
        .find(|m| {
            if tried.contains(*m) {
                return false;
            }
            if m.as_str() == base {
                base_secret.is_some()
            } else {
                req.credentials.contains_key(*m)
            }
        })?
        .clone();
    let secret = if next == base {
        base_secret?.clone()
    } else {
        req.credentials.get(&next)?.clone()
    };
    req.credentials.insert(base.to_string(), secret);
    Some(next)
}

/// ARCH-1 Block C：**触内核段单一真源**——[`run_inference`]/[`open_stream`] 两路此前逐字重复的四步
///（Layer C' 自适应闸 admit → Layer C'' 静态额度闸 admit → `kernel.infer` → 喂自适应反馈 + 记账号级
/// 失败关联）抽出共用，同 [`preadmit`]/[`build_kernel_request`] 之律。
///
/// 本次唯一的**行为变更**：上游 429 → 换同池未试成员重发。此前一次 429 即客户端可见失败——凭证在进
/// TZ 之前就定死一把，而 TZ 的 failover 是 **provider 级不是 key 级**，池里其余 key 在本次请求内根本
/// 够不着。实测口径：出现 429 的 5 分钟窗口恰好一半同窗仍有成功，按 429 计约 31% 属「当时确有健康成员
/// 却被首发判死」。
///
/// 为什么这是安全的重试：换的是**同池同 provider 的另一把账号 key**——路由目标 / 协议 / `strip_decision`
///（按路由目标算，与 key 无关）统统不变，**不构成跨 provider failover**。后者才危险：会把按 A 平台算出
/// 的 reasoning 剥离策略打到 B 平台上（#535 的 400 即此形态——DeepSeek 官方端点强制工具轮回传
/// `reasoning_content`，商汤托管则带不带都收）。
///
/// 流式同样安全：429-at-open 经 `kernel.infer` 返 [`KernelError::UpstreamRateLimited`]，此刻流尚未建立、
/// 一个字节都还没进客户端（见两调用方原注释）。故本块对两路同样适用，无需分叉。
///
/// 超时口径**不变**：`deadline` 在首发前定死 = `now + timeout`，各次尝试用 `timeout_at` 分食剩余时间。
/// 若改成每次尝试各给一份 `timeout`，N 次重试就把 per-model 超时契约悄悄放大成 N×，客户端可见的等待
/// 上界被撑破——这正是重试类改动最容易漏掉的回归。
#[allow(clippy::too_many_arguments)] // 共用块：参数面 = 两调用方交集（同 build_kernel_request 的 allow）。
async fn infer_with_rotation_retry(
    state: &AppState,
    slot: &KernelSlot,
    kernel: &Arc<dyn ReliabilityKernel>,
    tenant: Option<&TenantContext>,
    mut req: KernelRequest,
    rotated: Vec<crate::state::RotatedPool>,
    route_is_single_provider: bool,
    timeout: std::time::Duration,
) -> Result<InferOutcome, IngressError> {
    // 超时预算的**起点**：改动前 `timeout(timeout, kernel.infer(..))` 是在两道闸跑完**之后**才起算的。
    // 若在函数入口就定死 deadline，闸的 Redis I/O 延迟会被算进推理预算 ⇒ 内核明明在配置的推理超时内完成
    // 却被提前判 504（codex 二审 P2）。故惰性初始化：首次真正调 `kernel.infer` 前才起算，重试各次分食
    // 同一份剩余预算（重试仍不放大客户端可见的等待上界）。
    let mut deadline: Option<tokio::time::Instant> = None;
    // 开重试的三个前提，缺一不可（后两条是 codex 复核补的）：
    // ① 本请求**恰好轮换了一个池** —— 多池时「该换哪个池的成员」无解，零池则无可换。与
    //    `adaptive_feedback_ctx`/`admit_upstream_rpm` 的 per-key 口径一致。
    // ② 路由是**单-provider** —— 混链（`single_provider_for=None`）下 `kernel.infer` 重跑的是整条
    //    provider 链，换 base 槽只影响链首那家，链上其余 provider 会带**原样未变的凭证**再被打一遍：
    //    白烧它们的额度，且「同 provider 换 key ⇒ 协议/strip_decision 不变」这条安全论证不再成立。
    //    注意 `rotated_slots.len()==1` **推不出**单 provider：混链下若链上只有一个池成员数 ≥2
    //    （其余池 `present<2` 被 `apply_credential_rotation` 跳过），长度同样是 1。
    //
    // 池身份直接取自 `rotated`（[`RotatedPool`] 快照，与轮换当时读到的是同一份配置），**不事后按成员名
    // 反查活状态**——热切（`swap_credential_rotation`）与「同一成员属多个池」两种情形下反查都会命中错的
    // base，于是覆写错槽、把刚失败的 key 原样重发（codex 二审 P2）。
    let pool = match rotated.as_slice() {
        [p] if route_is_single_provider => Some(p),
        _ => None,
    };
    let mut tried: std::collections::HashSet<String> =
        rotated.iter().map(|p| p.chosen.clone()).collect();
    // 三个下游（自适应闸 / 静态额度闸 / 账号级失败关联）仍按「选中的成员槽名」口径吃 `&[String]`。
    let mut slots_now: Vec<String> = rotated.iter().map(|p| p.chosen.clone()).collect();
    // **已真正发往上游的尝试数**（不含被本地闸拦下、根本没发出去的候选）。重试预算只按它算：
    // 闸拒掉的候选没消耗任何上游额度，不该占预算——否则 4 成员池里一把被拦就只剩一次真重试、
    // 两把被拦就一次都不剩（codex 六审 P2）。候选跳过本身由 `tried` 单调增长天然收敛（最多遍历完
    // 整个成员表），无需另设上限。
    let mut dispatched = 0usize;
    // 上一次尝试的**上游**结果（必为限流态——非限流会当场返回）。重试路径上若因本地闸挡住或预算耗尽
    // 而停下，交回它：真实原因是上游限流，不该凭空换成别的错。`None` = 还没打过上游（首发轮）。
    let mut last_upstream: Option<InferOutcome> = None;

    loop {
        // 先判「还可能重试吗」再决定要不要留底本：`kernel.infer` 按值消费 `req`，失败后拿不回来。
        // 只在真有未试候选时才 clone —— 单-key 模型（绝大多数）与池已试尽的场景零开销。
        // 候选资格判定须与 [`swap_rotation_slot`] **逐字同构**：base 只要还留着覆写前的原值
        // （`base_secret.is_some()`）就同样是合法候选。二者若不同步，`[base, member]` 这种两成员池会在
        // 这里判「无候选」⇒ 不留底本 ⇒ swap 那边支持 base 回落也永远走不到（codex 五审 P2 实测）。
        let retry_possible = dispatched < ROTATION_RETRY_MAX
            && pool.is_some_and(|p| {
                p.members.iter().any(|m| {
                    !tried.contains(m)
                        && if *m == p.base {
                            p.base_secret.is_some()
                        } else {
                            req.credentials.contains_key(m)
                        }
                })
            });
        // 底本额度（见 [`ROTATION_RETRY_BACKUPS`]）：拿不到就不留底本、本请求不重试，绝不因此失败。
        // permit 与 backup 同生命周期（一起 drop）——额度描述的正是「底本正驻留着」这段时间。
        let backup_permit = if retry_possible {
            ROTATION_RETRY_BACKUPS.try_acquire().ok()
        } else {
            None
        };
        let backup = backup_permit.as_ref().map(|_| req.clone());

        // ── 两道准入闸 ──
        // Layer C'（自适应）在前、Layer C''（上游静态额度）在后，**次序不可反**（codex P2）：两闸的
        // admit 都在放行时才 +1，故先跑的会被后跑者的拒绝污染；静态桶只有 40（NIM 免费档），被污染后果
        // 远重于自适应那个起始 6000 的桶。排在后面还有个正效果：静态桶计数 ≈ 真正发往上游的请求数。
        // 每次尝试各跑一遍两闸：换槽后 slot 维变了，学习态/静态桶都必须按**新**成员槽计。
        let admit = async {
            let ctx = adaptive_feedback_ctx(state, tenant, &req, &slots_now);
            if let Some((gate, scope, model, s)) = ctx.as_ref()
                && let AdaptiveVerdict::Throttled {
                    retry_after_secs,
                    reason,
                } = gate.admit(scope, model, s.as_deref()).await
            {
                metrics::counter!(names::ADAPTIVE_RATE_THROTTLED_TOTAL, names::L_REASON => reason)
                    .increment(1);
                return (
                    ctx,
                    Some(IngressError::RateLimited {
                        scope: "adaptive".to_string(),
                        retry_after_secs,
                    }),
                );
            }
            let rejected = admit_upstream_rpm(state, slot, tenant, &req, &slots_now)
                .await
                .err();
            (ctx, rejected)
        };
        // 重试轮把两闸也纳入同一 deadline（codex 三审 P2）：否则每次重试都在 per-model 预算**之外**白加
        // 一份 Redis 往返，客户端可见延迟会突破配置的上界，「重试共享同一预算」这条承诺就是假的。
        // 首发轮 deadline 尚未起算（起点刻意压后到闸后，见上），故不设限——逐字旧行为。
        let (adaptive_ctx, rejected) = match deadline {
            Some(dl) => match tokio::time::timeout_at(dl, admit).await {
                Ok(v) => v,
                // 预算在重试的闸上耗尽：交回上一次的上游 429（重试轮必有值）。
                Err(_) => {
                    metrics::counter!(names::CREDENTIAL_ROTATION_RETRY_TOTAL, names::L_OUTCOME => "exhausted")
                        .increment(1);
                    return Ok(last_upstream.expect("重试轮必已打过上游"));
                }
            },
            None => admit.await,
        };

        // 本地闸拒了这把候选。首发轮 → 逐字旧行为（429 交客户端）；重试轮 → **不放弃**：本地闸挡住的是
        // 这一把候选、不是整池，池里还有没试过的账号就该接着试（codex 三审 P2：此前会在一把不可用的候选
        // 上停下，白丢掉本可救回的请求）。
        if let Some(err) = rejected {
            // 首发轮：逐字旧行为（429 交客户端）。判据用 `dispatched` 而非 `last_upstream.is_some()`——
            // 后者会在换槽块里被 take 掉，下一轮就会把重试轮误判成首发、于是本地闸一拒就放弃
            //（本轮 `local_gate_rejection_on_retry_advances_to_next_candidate` 实测抓到）。
            if dispatched == 0 {
                return Err(err);
            }
        } else {
            // 分母在**真要打上游**这一刻才记（codex 四审 P2）：选中即记会把「被本地闸拦下、根本没发出去」
            // 的候选也算进分母，把那把 key 的失败率压低——而 error/total 正是判「共享限流 vs per-key
            // 限流」的数据源。首发那一发由 `apply_credential_rotation` 记，此处只补重试轮。
            // （首发若被本地闸拒同样存在这点偏置，那是既有行为、不在本次改动面内。）
            // 本发是不是重试（须在 `dispatched` 自增**之前**取；自增后 `dispatched > 0` 恒真，
            // 首发会被误记成 `rescued`）。
            let is_retry = dispatched > 0;
            if is_retry {
                metrics::counter!(
                    names::CREDENTIAL_ROTATION_TOTAL,
                    names::L_SLOT => slots_now.join(",")
                )
                .increment(1);
            }
            let dl = *deadline.get_or_insert_with(|| tokio::time::Instant::now() + timeout);
            let infer_result = tokio::time::timeout_at(dl, kernel.infer(req)).await;
            dispatched += 1; // 只有真发往上游的这一发才计入重试预算
            // 反馈与账号级失败关联按**每次尝试**记（口径见 names.rs）：换槽重试后 error 计数会高于客户端
            // 可见失败数，这是预期——它要答的是「每把 key 各自的失败率」，不是「用户看到几次失败」。
            feed_adaptive(adaptive_ctx, &infer_result);
            record_rotation_outcome(&slots_now, &infer_result);

            if !matches!(
                infer_result,
                Ok(Err(KernelError::UpstreamRateLimited { .. }))
            ) {
                if is_retry && infer_result.is_ok() {
                    metrics::counter!(names::CREDENTIAL_ROTATION_RETRY_TOTAL, names::L_OUTCOME => "rescued")
                        .increment(1);
                }
                return Ok(infer_result);
            }
            // 上游限流。无轮换池 → 逐字旧行为，直接交回调用方。
            if pool.is_none() {
                return Ok(infer_result);
            }
            last_upstream = Some(infer_result);
            // `req` 已被 infer 消费，后续只能从底本走。
        }

        // 走到这里 = 需要换一把候选（上游限流，或重试轮被本地闸挡住）。
        let p = pool.expect("无池时上面已返回");
        // 已无底本（候选用尽 / 到重试上限 / 底本额度耗尽）→ 到此为止，交回上游那次 429。
        // `last_upstream` **不 take**：它要跨多轮存活（本地闸挡住候选那轮不产生新的上游结果）。
        let Some(mut next_req) = backup else {
            metrics::counter!(names::CREDENTIAL_ROTATION_RETRY_TOTAL, names::L_OUTCOME => "exhausted")
                .increment(1);
            return Ok(last_upstream.expect("到此必已打过上游"));
        };
        let Some(next_slot) = swap_rotation_slot(
            &mut next_req,
            &p.base,
            &p.members,
            p.base_secret.as_ref(),
            &tried,
        ) else {
            metrics::counter!(names::CREDENTIAL_ROTATION_RETRY_TOTAL, names::L_OUTCOME => "exhausted")
                .increment(1);
            return Ok(last_upstream.expect("到此必已打过上游"));
        };
        tracing::warn!(
            prev_slot = %slots_now.join(","),
            next_slot = %next_slot,
            next_attempt = dispatched + 1,
            "上游限流本账号槽 → 换同池未试成员重发（跨槽重试）"
        );
        tried.insert(next_slot.clone());
        slots_now = vec![next_slot];
        req = next_req;
    }
}

/// 响应后旁路写（计量 / TPM 回填 / 留存）的**有界** spawn（审计 R7/F14·F30）：此前裸 `tokio::spawn`
/// fire-and-forget——下游（PG/Redis/CH/S3）慢时 detached 任务随请求率无界堆积、每个持载荷克隆 → OOM。
/// 现经各类别信号量 `try_acquire`：满了**即丢 + 打点**（绝不阻塞热路径、绝不排队），拿到额度则任务再包
/// [`SINK_TASK_TIMEOUT`] 兜底（超时丢弃打点，防挂死永占额度）。「热路径不阻塞」契约不变。
/// 返回 `false` 表示因溢出未接收任务，供 TPM 结算走释放预留的安全兜底。
fn spawn_sink<F>(gate: &'static tokio::sync::Semaphore, sink: &'static str, fut: F) -> bool
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    match gate.try_acquire() {
        Ok(permit) => {
            sink_tasks().spawn(async move {
                let _permit = permit;
                if tokio::time::timeout(SINK_TASK_TIMEOUT, fut).await.is_err() {
                    metrics::counter!(
                        names::SINK_FAILURES_TOTAL,
                        names::L_SINK => sink,
                        names::L_REASON => "stall"
                    )
                    .increment(1);
                    tracing::warn!(sink, "后台 sink 任务超时被掐（防挂死占满额度）");
                }
            });
            true
        }
        Err(_) => {
            metrics::counter!(
                names::SINK_FAILURES_TOTAL,
                names::L_SINK => sink,
                names::L_REASON => "overflow"
            )
            .increment(1);
            tracing::warn!(
                sink,
                "后台 sink 在途任务已达上限，本次写入丢弃（下游慢/不可达）"
            );
            false
        }
    }
}

/// TPM 结算专用旁路：若有界 sink 闸已满，不能像普通观测/留存写一样直接丢弃，否则 admission 预留
/// 会永久占桶到窗口过期。此时用实际用量为 0 的轻量回填任务释放预留，优先保证限流状态可自愈。
fn spawn_tpm_settlement(
    (gate, vkey, reserved): (Arc<dyn RateLimitGate>, String, u64),
    actual: u64,
) {
    spawn_tpm_settlement_with_gate(&RATELIMIT_SINK_GATE, (gate, vkey, reserved), actual);
}

fn spawn_tpm_settlement_with_gate(
    sink_gate: &'static tokio::sync::Semaphore,
    (gate, vkey, reserved): (Arc<dyn RateLimitGate>, String, u64),
    actual: u64,
) {
    let fallback_gate = gate.clone();
    let fallback_vkey = vkey.clone();
    if !spawn_sink(sink_gate, "ratelimit", async move {
        gate.settle_tokens(&VirtualKeyId(vkey), actual, reserved)
            .await;
    }) {
        sink_tasks().spawn(async move {
            if tokio::time::timeout(
                SINK_TASK_TIMEOUT,
                fallback_gate.settle_tokens(&VirtualKeyId(fallback_vkey), 0, reserved),
            )
            .await
            .is_err()
            {
                metrics::counter!(
                    names::SINK_FAILURES_TOTAL,
                    names::L_SINK => "ratelimit",
                    names::L_REASON => "timeout"
                )
                .increment(1);
                tracing::warn!("TPM 预留回收任务超时");
            }
        });
    }
}

/// 非流式成功/输出审核拦截共用的响应后计量与 TPM 对账。输出被审核 Block 仍然已经消耗上游资源，
/// 必须先完成这两项结算再返回 4xx；任何未完成的 TPM 预留由 guard 的 Drop 释放。
type NonStreamingMeteringCtx = (Arc<dyn MeteringSink>, OrgId, String, String, String, String);

fn settle_non_streaming_billing(
    slot: &KernelSlot,
    resp: &IrResponse,
    metering_ctx: &mut Option<NonStreamingMeteringCtx>,
    budget_reservation: &mut Option<BudgetReservation>,
    tpm_reservation: &mut TpmReservationGuard,
    occurred_at: chrono::DateTime<chrono::Utc>,
) {
    if let Some((sink, org, model, team_id, project_id, virtual_key_id)) = metering_ctx.take() {
        let provider = slot
            .single_provider_for(&model)
            .or_else(|| resp.served_by.as_ref().map(|p| p.0.clone()))
            .or_else(|| slot.primary_provider_for(&model));
        let upstream_model = slot.upstream_model_for(&model);
        let ev = UsageEvent {
            inference_id: resp.id.clone(),
            org_id: org,
            team_id,
            project_id,
            virtual_key_id,
            model,
            provider,
            upstream_model,
            usage: resp.usage,
            billed_seconds: None,
            billed_characters: None,
            occurred_at,
        };
        let reservation = budget_reservation.take();
        spawn_sink(&METERING_SINK_GATE, "metering", async move {
            sink.record(ev).await;
            drop(reservation);
        });
    }

    let tokens = fflocore_metering::billable_tokens(&resp.usage);
    tpm_reservation.settle(tokens);
}

mod stream;
pub(crate) use stream::*;

/// 流式入口共用：取内核句柄 → 装配 → `infer` → 取回中立 `IrChunkStream`（IR chunk 流）。
///
/// P3a.2：`inference` span 贯穿 relay（同 [`run_inference`]）；span 覆盖到流建立（首响应），
/// 流式逐块不单独建 span（避免 span 爆炸）。租户维作 span 属性。
#[tracing::instrument(
    name = "inference",
    skip_all,
    fields(
        model = %model,
        streaming = true,
        org = tracing::field::Empty,
        team = tracing::field::Empty,
        project = tracing::field::Empty,
        vkey = tracing::field::Empty,
        // P3③ L3：路由决策属性（同 run_inference）。
        selected_model = tracing::field::Empty,
        route_kind = tracing::field::Empty,
        route_outcome = tracing::field::Empty,
        route_confidence = tracing::field::Empty,
        matched = tracing::field::Empty,
        would_route = tracing::field::Empty,
        // P3 PR-3 协议原生路由（同 run_inference）。
        wire_native = tracing::field::Empty,
        // 客户端会话/子代理身份（同 run_inference）。
        session_id = tracing::field::Empty,
        turn_id = tracing::field::Empty,
        subagent = tracing::field::Empty,
        client_agent = tracing::field::Empty,
        parent_id = tracing::field::Empty,
        window_id = tracing::field::Empty,
    )
)]
// native_token（P3 PR-3）+ anthropic_beta（互通）+ identity（会话身份）均入口协议透传上下文；
// 同 run_inference。
#[allow(clippy::too_many_arguments)]
async fn open_stream(
    state: &AppState,
    mut ir: IrRequest,
    model: String,
    tags: HashMap<String, String>,
    tenant: Option<TenantContext>,
    request_id: Option<String>,
    // 客户端会话/子代理身份（同 run_inference）。
    identity: ClientIdentity,
    // P3 PR-3：入口协议原生 token（anthropic 流式=`Some("anthropic")`；其余 `None`）；同 run_inference。
    native_token: Option<&'static str>,
    // 互通：`anthropic-beta` 白名单透传 token（同 run_inference）。
    anthropic_beta: Vec<String>,
) -> Result<IrChunkStream, IngressError> {
    identity.record_on_span();
    // ARCH-1：前置准入闸链抽为 `preadmit` 单一真源，两路共用（同 run_inference）。
    // `slot` = 本请求的内核代际快照：路由改写 / cache scope / 流尾计量归因全读它，与 `kernel` 同代。
    let (slot, kernel, tpm_reserved, mut budget_reservation) =
        preadmit(state, &ir, &model, tenant.as_ref()).await?;
    let mut tpm_reservation =
        TpmReservationGuard::new(state.rate_limiter(), tenant.as_ref(), tpm_reserved);

    // P3④：guardrail 流式入栈（同 run_inference）——闸后、ctx clone / move 前脱敏 `ir`（留存据此存脱敏后请求）。
    // 配了即跑、与 tenant 解耦（codex round2 P1）：tenant=None → 空 org → 默认策略。Block → 4xx（含 ④.2 越狱）。
    // pre：越狱挡 + PII 脱敏（请求完整可见、内核见脱敏 ir）。
    // ④.2：探出该 org 是否启用输出审核——下方 Streaming arm 据此决定是否套 best-effort 杀流 tap。
    // P3④ 流式可逆还原：reversible 且 pre 命中 → 取 `StreamRestorer`，下方对流套 boundary-buffer 还原 tap
    // （句柄可能跨 SSE 块切分）；非 reversible / 无命中 → None（流式直通、零开销）。
    // F1（pilot 前复审）：不可逆模式（redact/mask/hash）→ 取 `StreamRedactor`，下方对流套不可逆出栈 redact tap
    // （承非流式 `post` redact；与 restorer 互斥——pii_mode 非可逆即不可逆即关）。
    let (output_moderation_on, stream_restorer, stream_redactor) =
        if let Some(chain) = state.guardrail() {
            let org = tenant
                .as_ref()
                .map(|t| t.org_id.clone())
                .unwrap_or_else(|| OrgId(String::new()));
            let (gctx, decision) = chain.pre(&org, &mut ir).await;
            if let fflocore_guardrail::GuardrailDecision::Block { reason } = decision {
                metrics::counter!(names::GUARDRAIL_BLOCKS_TOTAL, names::L_REASON => reason.clone())
                    .increment(1);
                return Err(IngressError::GuardrailBlocked(reason));
            }
            let restorer = chain.stream_restorer(&org, &gctx);
            let redactor = chain.stream_redactor(&org);
            (chain.output_moderation_enabled(&org), restorer, redactor)
        } else {
            (false, None, None)
        };

    // P3③ L3：路由决策（同 run_inference）——guardrail.pre 后、ctx clone 前；effective model 贯通流式
    // 计量/留存/超时/KernelRequest。流建立后不改路（spec §6.4）。router=None → passthrough 零行为变更。
    let requested_model = model;
    let route_decision = match state.router() {
        Some(router) => {
            let query = fflocore_routing::extract_query(&ir);
            let rreq = fflocore_routing::RouteRequest {
                requested_model: &requested_model,
                org_id: tenant.as_ref().map(|t| t.org_id.0.as_str()),
                team_id: tenant.as_ref().map(|t| t.team_id.0.as_str()),
                project_id: tenant.as_ref().map(|t| t.project_id.0.as_str()),
                virtual_key_id: tenant.as_ref().map(|t| t.virtual_key_id.0.as_str()),
                tags: &tags,
                query: query.as_deref(),
            };
            router.decide(&rreq).await
        }
        None => fflocore_routing::RouteDecision::passthrough(&requested_model),
    };
    // F13：路由后白名单复检（同 run_inference）——改写出 vkey 白名单则回落 requested。
    let route_decision = enforce_model_whitelist(route_decision, &requested_model, tenant.as_ref());
    // 路由后目标健全性复检（同 run_inference）：悬空 target / 有预算 org 的无价改写目标 → 回落入口。
    let route_decision = sanitize_rewrite(
        state,
        &slot,
        route_decision,
        &requested_model,
        tenant.as_ref(),
    )
    .await;
    record_routing_decision(&requested_model, &route_decision);
    // P2.0g：per-model 超时按 effective model（仅界定流的建立）。
    let timeout = state.model_timeout(&route_decision.effective_model);
    let model = route_decision.effective_model.clone(); // 重绑 → 下方流式计量/留存/KernelRequest 用 effective
    // A4：同 run_inference——路由后同步 model_hint = effective model（流式路径同口径）。
    ir.model_hint = Some(model.clone());

    // ADR 0018 Layer C'：自适应反馈/准入闸下移到 data_permit + 凭证解析之后、触内核前统一处理（见下方
    // `kernel.infer` 前）——scope 据实际解析出的凭证池判定（codex P1）、本地失败不耗滑窗额度（codex P2）。
    // 流式 `Ok(Streaming)` = 开流成功（429-at-open 经 kernel.infer 返 UpstreamRateLimited）；流中途 429 best-effort 不喂（v1）。

    // served_by 归因：流尾（poll 内）拿不到 state，构造 ctx 时预解析（同 run_inference 三级口径——
    // 确定归因 → TZ 真值（留位）→ 链首主 provider 推断）。读 `slot` 快照：与服务本流的内核同代。
    let attributed_provider = slot
        .single_provider_for(&model)
        .or_else(|| slot.primary_provider_for(&model));

    // P2b.1 流式计量：在 move `model` 前构造计量上下文（同 run_inference）；passthrough/未配计量 → None。
    let mut meter_ctx = state
        .metering()
        .zip(tenant.as_ref())
        .map(|(sink, t)| StreamMeterCtx {
            sink,
            org_id: t.org_id.clone(),
            model: model.clone(),
            team_id: t.team_id.0.clone(),
            project_id: t.project_id.0.clone(),
            virtual_key_id: t.virtual_key_id.0.clone(),
            provider: attributed_provider.clone(),
            upstream_model: slot.upstream_model_for(&model),
            reservation: None,
            // 开流时刻 = 计费墙钟（见字段注释：绝不用流尾时刻，否则跨窗口长流被误按高峰计）。
            occurred_at: chrono::Utc::now(),
            // 占位：move `ir` 前于下方 `as_mut()` 块内算真值（同 reservation 的设值模式）。
            input_estimate: 0,
            // 占位：槽标签同样在下方设真值——`rotated_slots` 此刻尚未产出（见 build_kernel_request）。
            rotation_slot: None,
        });
    // F9：预留挂进计量 ctx 随流存活、流尾账本写入后归还；未配计量（无 sink → 永无账本行）则就地
    // drop 归还——预留只为「账本行可见前的空窗」而存在。
    if let Some(ctx) = meter_ctx.as_mut() {
        ctx.reservation = budget_reservation.take();
        // F28 断流兜底：move `ir` 前算 input 估算（独立于是否配限流——`tpm_reserved` 未配限流时恒 0，
        // 不能复用）。断流且已观测到内容时据此 + 已流过的 output 估算落一条下界账本行。
        ctx.input_estimate = fflocore_metering::estimate_input_tokens(&ir);
    }
    drop(budget_reservation);
    // P3b.1/2 流式留存：在 move `model`/`ir` 前 + inference span 内构造——trace_id 须此刻捕获（流尾落账
    // 时 span 已关、取不到 W3C trace_id）；W3C 优先、回退 x-request-id（默认部署主标识）。档位按 org 解析：
    // off → None（完全跳过）；full → 此刻 clone `ir`（gate 仅 full 档；下方 KernelRequest::new 会 move ir）。
    let retention_ctx = state
        .retention()
        .zip(tenant.as_ref())
        .and_then(|(sink, t)| {
            let tier = sink.resolve_tier(t.org_id.0.as_str());
            if tier == RetentionTier::Off {
                return None;
            }
            let request = (tier == RetentionTier::Full).then(|| ir.clone());
            // P5.2b·F9.3.2：摄入期算指纹（同非流式，全档算、move ir 前在手；oversize 降级 metadata 时保留）。
            let prompt_fingerprint = prompt_fingerprint(&ir);
            Some(StreamRetentionCtx {
                sink,
                org_id: t.org_id.0.clone(),
                team_id: t.team_id.0.clone(),
                project_id: t.project_id.0.clone(),
                virtual_key_id: t.virtual_key_id.0.clone(),
                model: model.clone(),
                provider: attributed_provider.clone(),
                route_decision: route_decision.to_record_string(&requested_model),
                trace_id: current_w3c_trace_id().or_else(|| request_id.clone()),
                request_id: request_id.clone(),
                started: std::time::Instant::now(),
                tier,
                request,
                // F11：捕获时真实脱敏态（同非流式；流式 redact tap 据同一策略决定是否套）。
                redacted_at_capture: state
                    .guardrail()
                    .map(|c| c.redacts_pii(&t.org_id))
                    .unwrap_or(false),
                prompt_fingerprint,
                session_id: identity.session_id_for_record(),
                subagent: identity.subagent_for_record(),
            })
        });
    // ARCH-1 Block B：KernelRequest 构建段抽为 `build_kernel_request` 单一真源，两路共用（同 run_inference）。
    let (mut req, rotated_slots, route_is_single_provider) = build_kernel_request(
        state,
        &slot,
        ir,
        model,
        tags,
        tenant.as_ref(),
        native_token,
        anthropic_beta,
        identity.session_id.as_deref().unwrap_or(""),
    )
    .await?;
    // ⑤ P0-1 测量：槽标签此刻固化（`rotated_slots` 即将随 `infer_with_rotation_retry` move 进内核）。
    // 赋值给上面建好的 meter_ctx——流尾（poll 内）拿不到 state、也拿不到这份 Vec。
    if let Some(ctx) = meter_ctx.as_mut() {
        ctx.rotation_slot = rotation_slot_of(&rotated_slots);
    }
    // F-001：流式没有 L0 cache fast-path；协议感知预取照做（F-02：调用点移到下方 permit 之后）。
    // ADR 0019 D3 · L1 前缀缓存编排（opt-in org，同 run_inference）：给未自带断点的请求注入前缀缓存控制。
    // **凭证解析 fail-closed 之后**注入（与非流式一致；流式无 L0 缓存键，无键污染问题）。
    // openai 协议作用域无条件填装（同 run_inference：客户端自带 OpenAI-schema 参数的 scope 依据，
    // 与 opt-in 解耦）。
    let openai_scope = match &req.route {
        Route::Model(m) => slot.openai_cache_scope(m),
        Route::Function(_) => None,
    };
    req.openai_cache_scope = openai_scope.clone();
    if let Some(t) = tenant.as_ref()
        && state.prefix_cache_opted_in(&t.org_id.0)
    {
        inject_prefix_cache(&mut req, &t.org_id.0, openai_scope);
    }
    // F15（审计 R7）：前置闸（限流/预算/guardrail/路由）全过后、触内核前取数据面并发额度——耗尽即时
    // 503 卸载不排队。permit 随后挂进 [`idle_guard`]，**整条流的生命周期**占一个额度（drop 即归还）。
    let permit = Some(state.data_permit().ok_or(IngressError::Overloaded)?);
    // F-001：流式在 data permit 之后、上游调用前完成同样的协议感知预取（F-02：预取字节走数据面
    // 内存，必须先过并发闸——permit 挂进 idle_guard 前先取到手，顺序与语义见非流式同款注释）。
    if route_needs_image_prefetch(&slot, &req) {
        prefetch_image_urls(&mut req.ir).await?;
    }
    // ADR 0018 Layer C'：自适应准入闸（同 run_inference）——凭证解析 + 数据面额度全过后、触内核前 cheap-reject；
    // scope 据实际解析出的凭证池判定（codex P1）。
    // ARCH-1 Block C：两闸 admit + `kernel.infer` + 反馈/失败关联抽为 `infer_with_rotation_retry`
    // 单一真源（同 run_inference）。流式在此块内同样享有**上游 429 跨槽重试**：429-at-open 时流尚未
    // 建立、零字节已出，换同池账号 key 重发对客户端完全不可见。
    let infer_result = infer_with_rotation_retry(
        state,
        &slot,
        &kernel,
        tenant.as_ref(),
        req,
        rotated_slots,
        route_is_single_provider,
        timeout,
    )
    .await?;
    let out = infer_result
        .map_err(|_| IngressError::Timeout)?
        .map_err(IngressError::Kernel)?;
    match out {
        // P2b.1/P2b.3：流式计量 + 限流回填——套 meter_stream tap，流尾按累计 usage 分别落账 / 回填 TPM。
        // ④.2：流式输出审核 best-effort 杀流在 meter 之**外层**叠 tap（spec §5.4）——命中即丢内层 meter/retention
        // （计量经 MeteredStream 的 Drop 兜底仍结算已累计 usage（F28），留存不落：被拦内容不入留存库）。
        // P3④ 可逆还原：`restore_stream` 套**最外层**——meter（内）让留存存 surrogate 态、moderate 扫 surrogate
        // 态，仅客户端见还原，与非流式「snapshot 后才 restore」严格定序一致（spec §3.4/§5.3）。
        KernelOutput::Streaming(s) => {
            // F16/F15（审计 R7）+ H-1（三方安全审计）：idle 超时 + 总时长上限 + permit 随流，套**最内层**
            // （idle 钟只量上游产出间隔；总时长钟从建流起算兜底慢速涓流；注入的 Err 会被外层各 tap 透传、
            // SSE 合成器出 error frame）。
            // F28 断流兜底口径：在**最内层**（redact tap 之内）累加上游原始输出字节，与下方计量 tap 共享
            // ——计量 tap 在 redact 外层，自计的是脱敏后文本，占位符会撑大短 PII、把上游没产出的 token
            // 算进兜底账（超收）。上游产出多少与我方是否脱敏无关。
            let raw_output_bytes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let s = idle_guard_counting(
                s,
                state.stream_idle_timeout(),
                state.stream_max_duration(),
                permit,
                Some(raw_output_bytes.clone()),
            );
            // F1：不可逆 PII 出栈 redact 套**最内层**——meter（含 full 档 content_acc）/retention 据此存
            // 脱敏内容、moderate 扫脱敏内容，对齐非流式「post 先 redact 后 retention snapshot」（spec §3.4）。
            // 与 restore_stream 互斥（pii_mode 可逆走 restorer、不可逆走 redactor）。
            let s = match stream_redactor {
                Some(redactor) => redact_stream(s, redactor),
                None => s,
            };
            let ratelimit_ctx = tpm_reservation.take_context();
            let stream = meter_stream_with_raw_output(
                s,
                meter_ctx,
                ratelimit_ctx,
                retention_ctx,
                state.retention_stream_byte_cap(),
                Some(raw_output_bytes),
            );
            let stream = if output_moderation_on {
                moderate_stream(stream)
            } else {
                stream
            };
            let stream = match stream_restorer {
                Some(restorer) => restore_stream(stream, restorer),
                None => stream,
            };
            Ok(stream)
        }
        // 流式请求却拿回非流式（不应发生）：内部不一致。
        KernelOutput::NonStreaming(_) => {
            Err(IngressError::Internal("内核对流式请求返回了非流式响应"))
        }
    }
}

mod sse;
pub(crate) use sse::*;

mod auth;
pub(crate) use auth::*;

mod identity;
pub(crate) use identity::*;

mod error;
pub use error::*;

#[cfg(test)]
mod tests;
