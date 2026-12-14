//! `ingress::sse` —— 逐协议 SSE 合成器（Chat/Gemini/Anthropic/Responses 帧编码 + 流中错误帧）与
//! 内核错误脱敏分类（`kernel_client_message` 系，SSE 错误帧与错误信封共用）。
//! 从 ingress.rs 按域拆出（纯移动，无逻辑变更）；经 `super` 复用 IrChunkStream/SseFrame/KernelError 等
//! 共享项；合成器 pub(crate) 供各协议 handler（留 ingress.rs）+ 单测调用。
use super::*;
// P2 原型：无状态入口（Chat/Gemini）的帧合成改由协议 trait 的 `StreamSynth` 驱动。
use fflocore_ir::protocol::StreamSynth;

/// OpenAI Chat SSE：逐 IR chunk 合成 `chat.completion.chunk` 帧，流尾追加 `data: [DONE]` 哨兵。
/// 合成器由协议 trait 提供（`ChatProtocol::stream_synth`）。
pub(crate) fn chat_sse(stream: IrChunkStream, synth: openai_chat::ChatStreamSynth) -> Response {
    // Chat 有 `[DONE]` 哨兵；Gemini 没有（流自然结束）。
    stateless_sse(stream, synth, true)
}

/// Gemini SSE（`alt=sse`）：`GeminiStreamSynth` 驱动——文本/思维增量即时出部分
/// `GenerateContentResponse` 帧，工具调用增量跨块累积、末块统一吐 `functionCall`；纯累积块不出帧。
/// 无 `[DONE]` 哨兵，流自然结束。
pub(crate) fn gemini_sse(stream: IrChunkStream, synth: gemini::GeminiStreamSynth) -> Response {
    stateless_sse(stream, synth, false)
}

/// Chat / Gemini 共用的**无状态入口 SSE**：`StreamSynth` 逐 chunk 出 0..n 个 `data:` 帧
///（事件型协议 Anthropic/Responses 走 [`sse_from_frames`]，帧型是 `SseFrame` 而非 wire 块）。
///
/// 两协议此前各有一份 `map`/`scan` 样板，差异只有两点：一 chunk 出几帧、末尾要不要 `[DONE]` 哨兵。
/// P2 原型把这两点参数化——帧数交给 [`StreamSynth::advance`]（Chat 恒 1、Gemini 0..1），哨兵交给
/// `done_sentinel`；错误路径与 keep-alive 逐字节不变。
fn stateless_sse<S>(stream: IrChunkStream, mut synth: S, done_sentinel: bool) -> Response
where
    S: StreamSynth + Send + 'static,
    S::Frame: serde::Serialize,
{
    let events = stream.flat_map(move |item| {
        let frames: Vec<Event> = match item {
            Ok(chunk) => synth.advance(&chunk).iter().map(sse_data).collect(),
            // 错误帧不经合成器（它只认 IR chunk），与拆分前逐帧一致。
            Err(e) => vec![sse_error(&e)],
        };
        futures::stream::iter(frames.into_iter().map(Ok::<Event, Infallible>))
    });
    // 哨兵用 `iter`（而非 `once`）+ 按需给空/单元素：两个分支同一个 `Chain` 类型，不必装箱 `dyn`。
    let done: Vec<Result<Event, Infallible>> = if done_sentinel {
        vec![Ok(Event::default().data("[DONE]"))]
    } else {
        Vec::new()
    };
    // F16（审计 R7）：SSE keep-alive 注释帧——上游块间长停顿（reasoning 模型）时防客户端/中间代理
    // 掐空闲连接；服务端侧的 stall 界限由 [`idle_guard`] 负责（两者正交）。
    Sse::new(events.chain(futures::stream::iter(done)))
        .keep_alive(axum::response::sse::KeepAlive::default())
        .into_response()
}

/// Anthropic Messages 事件型 SSE：`scan` 驱动 `AnthropicStreamSynth` 状态机，逐 IR chunk 出
/// `message_start`…`message_stop` 事件序列（一个 chunk 可出多帧）。合成器由协议 trait 提供
///（`AnthropicProtocol::stream_synth`，模型名与 input 估算经 `AnthropicStreamCtx` 注入）。
pub(crate) fn anthropic_sse(
    stream: IrChunkStream,
    synth: anthropic::AnthropicStreamSynth,
) -> Response {
    let frames = stream.scan(synth, |synth, item| {
        let fs = match item {
            Ok(chunk) => synth.advance(&chunk),
            Err(e) => {
                vec![synth.error_frame(kernel_anthropic_error_type(&e), kernel_client_message(&e))]
            }
        };
        futures::future::ready(Some(fs))
    });
    sse_from_frames(frames)
}

/// OpenAI Responses 事件型 SSE：`scan` 驱动 `ResponsesStreamSynth` 状态机，逐 IR chunk 出
/// `response.created`…`response.completed` 事件序列（含 `output_text` 流式合成）。合成器由协议
/// trait 提供（`ResponsesProtocol::stream_synth`）。
pub(crate) fn responses_sse(
    stream: IrChunkStream,
    synth: openai_responses::ResponsesStreamSynth,
) -> Response {
    let frames = stream.scan(synth, |synth, item| {
        let fs = match item {
            Ok(chunk) => synth.advance(&chunk),
            Err(e) => vec![synth.error_frame(kernel_sse_error_code(&e), kernel_client_message(&e))],
        };
        futures::future::ready(Some(fs))
    });
    sse_from_frames(frames)
}

/// 把「每 chunk 一批 `SseFrame`」的流摊平成 axum `Event` 流并出 `Sse`（事件型协议共用）。
fn sse_from_frames<S>(frames: S) -> Response
where
    S: futures::Stream<Item = Vec<SseFrame>> + Send + 'static,
{
    let events = frames.flat_map(|fs| {
        futures::stream::iter(
            fs.into_iter()
                .map(|f| Ok::<Event, Infallible>(frame_to_event(f))),
        )
    });
    // F16：keep-alive 注释帧（同 [`chat_sse`]）。
    Sse::new(events)
        .keep_alive(axum::response::sse::KeepAlive::default())
        .into_response()
}

/// 中立 `SseFrame`（事件名 + 已序列化 data）→ axum `Event`。
fn frame_to_event(f: SseFrame) -> Event {
    let event = Event::default();
    match f.event {
        Some(name) => event.event(name).data(f.data),
        None => event.data(f.data),
    }
}

/// 序列化协议块为 SSE `data:` 帧（Chat / Gemini 无状态入口）。
fn sse_data<T: serde::Serialize>(wire: &T) -> Event {
    Event::default().data(serde_json::to_string(wire).unwrap_or_else(|_| "{}".to_string()))
}

/// F3：把内核错误收敛为**不泄露 TZ 内部细节**的分类客户端消息，并把原始错误落 `tracing::error!`
/// （仅入日志 / trace，绝不进 HTTP body / SSE 帧）。`KernelError` 源自 TensorZero `build`/`inference`/
/// `downgrade` 的 `e.to_string()`，可能含 provider 名 / endpoint / 路由路径——直接外泄违背
/// `IngressError::Kernel` 注释的「已收敛不外泄」契约。四协议非流式 + 流式错误路径统一经此脱敏。
pub(crate) fn kernel_client_message(e: &KernelError) -> &'static str {
    tracing::error!(error = %e, "内核推理失败（详情仅入日志，不外泄客户端）");
    match e {
        KernelError::Build(_) => "上游网关构建失败",
        KernelError::Inference(_) => "上游推理暂不可用",
        // ADR 0018 Layer A：非流式在 parts() 已专项映射 429；此处兜底流式等路径。
        KernelError::UpstreamRateLimited { .. } => "上游供应商限速，请稍后重试",
        // 账户级硬错误：非流式在 parts() 已专项映射 402；此处兜底流式等路径。可操作文案（充值/换模型），
        // 不含 provider 名/上游原文（遵 F3 不外泄内部细节；具体 provider 见日志 tracing::warn）。
        KernelError::UpstreamAccountError => "上游供应商账户额度不足，请充值或改用其他模型",
        // 上下文溢出：非流式在 parts() 已专项映射 400；此处兜底流式等路径。可操作文案（压缩/换模型），
        // 不含 provider/模型名（遵 F3；具体见日志 tracing::warn）。
        KernelError::UpstreamContextOverflow => {
            "提示词超出该模型的上下文窗口，请压缩上下文或改用更大窗口的模型"
        }
        // P0.3：非流式在 parts() 已专项映射 404；此处兜底流式等路径（英文=客户端可自纠的输入错误）。
        KernelError::UnknownModel(_) => "model not found",
        KernelError::Downgrade(_) => "请求格式降级失败",
        // ④.2：流式输出审核杀流——网关注入，非上游错误；客户端只见分类消息（不含原文）。
        KernelError::Guardrail(_) => "响应被内容安全策略拦截",
        // F-114：网关自身的输出侧处理上限（如脱敏需累计的 tool-call 参数超限）。**必须**与上一条分开：
        // 这条不是「内容违规」，别让客户端据此去改 prompt。
        KernelError::ResponseTooLarge(_) => "响应过大，网关无法在完成安全检查后下发",
    }
}

/// 流中途内核错误 → Anthropic SSE 错误帧的 `error.type`（PR#113 复核 #2：与非流式语义对齐——
/// 非流式 UnknownModel=404→`not_found_error`、其余内核错误=502→`anthropic_error_type` 回退
/// `api_error`；Guardrail 维持既有 `api_error`+分类文案）。
pub(crate) fn kernel_anthropic_error_type(e: &KernelError) -> &'static str {
    match e {
        KernelError::UnknownModel(_) => "not_found_error",
        // ADR 0018 Layer A：流中途上游 429 → Anthropic `rate_limit_error`（与非流式 parts() 对齐）。
        KernelError::UpstreamRateLimited { .. } => "rate_limit_error",
        // 账户额度不足：Anthropic 错误规范无计费专用 type，归 `api_error`（与状态码 402 + 分类文案配合）。
        KernelError::UpstreamAccountError => "api_error",
        // 上下文溢出：Anthropic 规范里这正是 `invalid_request_error`（请求本身不合法，重试无用），
        // 与非流式 parts() 的 400 对齐。
        KernelError::UpstreamContextOverflow => "invalid_request_error",
        _ => "api_error",
    }
}

/// 流中途内核错误 → SSE error 帧的 `type`/`code`（OpenAI 系：Chat / Gemini / Responses 共用）。
/// ④.2：guardrail 杀流 → `content_policy_violation`（与非流式 block 信封一致）；ADR 0018 Layer A：
/// 上游 429 → `rate_limit_error`（客户端可据此退避，三协议一致）；其余 `upstream_error`。
pub(crate) fn kernel_sse_error_code(e: &KernelError) -> &'static str {
    match e {
        KernelError::Guardrail(_) => "content_policy_violation",
        // F-114：网关处理边界，不是内容裁决、也不是上游故障 —— 给一个客户端可识别、且排障时可 grep 的
        // 专用 code（沿用本文件既有的「给新成因加专用 code」做法，见 insufficient_upstream_credits）。
        KernelError::ResponseTooLarge(_) => "response_too_large",
        KernelError::UpstreamRateLimited { .. } => "rate_limit_error",
        // 账户额度不足 → 专用 code（客户端可据此提示充值/换模型，不再泛化 upstream_error）。
        KernelError::UpstreamAccountError => "insufficient_upstream_credits",
        // 上下文溢出 → OpenAI 标准 code（各家 SDK 都认，客户端可据此自动压缩上下文或换模型）。
        // Responses 把本函数结果放进 `code` 字段，故此处恰好是标准形态；Chat/Gemini 的 `type`
        // 另走 [`kernel_openai_sse_type`]（codex 复审：标准码不能塞 type）。
        KernelError::UpstreamContextOverflow => "context_length_exceeded",
        _ => "upstream_error",
    }
}

/// 流中途内核错误 → Chat / Gemini SSE error 帧的 `(type, code)`。
///
/// 分两类：
/// - **有 OpenAI 标准形态**的错误（当前仅上下文溢出）→ `type` 用标准分类、判别串归 `code`。
///   SDK 判的是 `error.code`，塞进 `type` 既认不出、又让 `type` 变成客户端不认识的值（codex 复审）。
/// - 其余 → 判别串仍放 `type`、无 `code`（本仓信封历来如此，行为逐字节不变）。
pub(crate) fn kernel_openai_sse_parts(e: &KernelError) -> (&'static str, Option<&'static str>) {
    match e {
        KernelError::UpstreamContextOverflow => {
            ("invalid_request_error", Some("context_length_exceeded"))
        }
        other => (kernel_sse_error_code(other), None),
    }
}

/// 流中途内核错误 → SSE `event: error` 帧（Chat / Gemini 无状态入口；不静默断流）。
/// 经 [`kernel_client_message`] 脱敏：客户端只见分类消息，TZ 内部细节仅入日志（F3）。
fn sse_error(e: &KernelError) -> Event {
    let (kind, code) = kernel_openai_sse_parts(e);
    let mut body = json!({"error": {"message": kernel_client_message(e), "type": kind}});
    if let Some(code) = code {
        body["error"]["code"] = json!(code);
    }
    Event::default().event("error").data(body.to_string())
}
