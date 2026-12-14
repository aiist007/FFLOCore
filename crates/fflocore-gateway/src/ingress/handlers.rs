//! `ingress::handlers` —— HTTP 端点层：四协议推理入口（chat/responses/anthropic/gemini）及其私有 helpers。
//! 从 ingress.rs 按域拆出；经 `super` 复用 authorize/run_inference/open_stream/SSE 合成器与 IngressError。
use super::*;
// P2：四协议的入栈转换与出站合成全部走成对 trait（`ProtocolRequest`/`ProtocolResponse`）；
// 自由函数保留为实现体，行为未变。
use fflocore_ir::protocol::{ProtocolRequest, ProtocolResponse};
// ───────────────────────── 入口处理器 ─────────────────────────
/// OpenAI Chat Completions 入口（规范线基准）。
pub async fn chat_completions(
    State(state): State<AppState>,
    headers: HeaderMap,
    IngressJson(req): IngressJson<ChatRequest>,
) -> Result<Response, IngressError> {
    let (ir, ingress_lossy) =
        openai_chat::ChatProtocol::to_ir_with_lossy(req).map_err(IngressError::Convert)?;
    // Chat 线无 body 身份线索（`client_metadata`/`prompt_cache_key` 是 Responses 专属形状）→ 只采头。
    let identity = ClientIdentity::capture(&headers, None);
    run_protocol(
        openai_chat::ChatProtocol,
        &state,
        &headers,
        ir,
        ingress_lossy,
        ProtocolIngress {
            auth_scheme: AuthScheme::Bearer,
            identity,
            native_token: None,
            anthropic_beta: Vec::new(),
        },
        |model| openai_chat::ChatCtx {
            model: Some(model.to_string()),
        },
        |_, model| openai_chat::ChatCtx {
            model: Some(model.to_string()),
        },
        |wire| Json(wire).into_response(),
        chat_sse,
    )
    .await
}

/// OpenAI Responses 入口（`previous_response_id` 有状态会话、`output_text` 合成）。
pub async fn responses(
    State(state): State<AppState>,
    headers: HeaderMap,
    IngressJson(req): IngressJson<ResponsesRequest>,
) -> Result<Response, IngressError> {
    // 会话身份**须在 `to_ir_with_lossy` 消费掉 body 之前**采：codex 把 `{session_id, turn_id}` 放在
    // `client_metadata` 里。出栈行为零变化——该键仍由 converter 明置吸收、**不**转发上游（转发会打红
    // 含 nvidia 的链，见 convert/openai_responses.rs）。
    // 同 body 的 `prompt_cache_key` **刻意不采**：它是缓存亲和键、可跨会话复用（见 ingress::identity 纪律①）。
    let identity = ClientIdentity::capture(&headers, req.client_metadata.as_ref());
    // P2.1：入栈协议归一化有损计数（与出栈 lossy 镜像）。鉴权通过后再计数，避免未授权噪声。
    let (ir, ingress_lossy) = openai_responses::ResponsesProtocol::to_ir_with_lossy(req)
        .map_err(IngressError::Convert)?;
    run_protocol(
        openai_responses::ResponsesProtocol,
        &state,
        &headers,
        ir,
        ingress_lossy,
        ProtocolIngress {
            auth_scheme: AuthScheme::Bearer,
            identity,
            native_token: None,
            anthropic_beta: Vec::new(),
        },
        |model| openai_responses::ResponsesCtx {
            model: Some(model.to_string()),
        },
        |_, model| openai_responses::ResponsesCtx {
            model: Some(model.to_string()),
        },
        |wire| Json(wire).into_response(),
        responses_sse,
    )
    .await
}

/// 前门 body 字节闸（axum `DefaultBodyLimit`）拒收时的统一处置：WARN + 计数 + 逐协议可操作信封。
///
/// **为什么必须在这一层拦**：`DefaultBodyLimit` 超限时 axum 直接吐 **裸文本** 413
/// （`Failed to buffer the request body: length limit exceeded`，`text/plain`）——它绕开本仓全部
/// 错误信封、不落一行日志、也不计任何专项指标。客户端只能把这句原样显示，运维在网关日志里**查不到**
/// 这次拒绝（2026-09-28 实测：FFLODSH 长会话切模型后界面提示「超出尺寸」，日志零记录，只能靠文案
/// 逐字反推是前门闸而非模型上下文窗口）。
///
/// 上限取自 [`AppState::max_request_bytes`]，与 `app::build_router` 装进 `DefaultBodyLimit` 的是
/// **同一个配置值**（单一取值点），故文案里的数字与真正执法的那道闸一致。
pub(crate) fn body_limit_response(protocol: Protocol, limit_bytes: usize) -> Response {
    metrics::counter!(names::REQUEST_BODY_TOO_LARGE_TOTAL).increment(1);
    tracing::warn!(
        limit_bytes,
        protocol = ?protocol,
        "入站请求体超网关前门字节上限（DefaultBodyLimit）→ 413；放宽请调 FFLOCORE_MAX_REQUEST_BYTES\
         （下游仍由 IrLimits 结构界限兜底）"
    );
    IngressError::BodyTooLarge { limit_bytes }.into_response_for(protocol)
}

/// `Json` 提取器的拒绝 → 响应。**唯一被改写的是前门字节闸（413）**——它不走 [`IngressError`]，
/// 故此前只能吐裸文本。其余拒绝各有明确状态码（415 缺 content-type / 400 语法错 / 422 反序列化失配），
/// **一律原样交回 axum**：本刀只治 413，不动它们的形态（零回归）。
fn json_rejection_response(
    rej: axum::extract::rejection::JsonRejection,
    protocol: Protocol,
    limit_bytes: usize,
) -> Response {
    if rej.status() == StatusCode::PAYLOAD_TOO_LARGE {
        return body_limit_response(protocol, limit_bytes);
    }
    rej.into_response()
}

/// OpenAI 面（Chat / Responses）的入站 JSON 提取器：只把**前门字节闸**那一种拒绝换成本仓信封。
pub struct IngressJson<T>(pub T);

impl<T> axum::extract::FromRequest<AppState> for IngressJson<T>
where
    T: serde::de::DeserializeOwned,
{
    type Rejection = Response;

    async fn from_request(
        req: axum::extract::Request,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(v)) => Ok(Self(v)),
            Err(rej) => Err(json_rejection_response(
                rej,
                Protocol::OpenAi,
                state.max_request_bytes(),
            )),
        }
    }
}

/// Gemini 面的入站 JSON 提取器（同 [`IngressJson`]，只是信封形态不同）。
pub struct GeminiJson<T>(pub T);

impl<T> axum::extract::FromRequest<AppState> for GeminiJson<T>
where
    T: serde::de::DeserializeOwned,
{
    type Rejection = Response;

    async fn from_request(
        req: axum::extract::Request,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(v)) => Ok(Self(v)),
            Err(rej) => Err(json_rejection_response(
                rej,
                Protocol::Gemini,
                state.max_request_bytes(),
            )),
        }
    }
}

/// P0.1 容错提取器：anthropic 线 body 解析失败不再露 axum 裸 422/400/415/413 文本（裸 serde
/// 文案绕过所有错误处理，缺口②表现层），统一回 Anthropic 错误信封——英文文案 + serde 路径细节
///（Claude Code 等客户端的报错呈现/自动降级逻辑依赖可读英文）。
///
/// 413（前门字节闸）走 [`body_limit_response`]：那时说「Failed to parse request body as JSON」是**错的**
/// ——body 压根没被读完，且同样需要 WARN + 计数（与其余三协议同款处置）。
pub struct AnthropicJson<T>(pub T);

impl<T> axum::extract::FromRequest<AppState> for AnthropicJson<T>
where
    T: serde::de::DeserializeOwned,
{
    type Rejection = Response;

    async fn from_request(
        req: axum::extract::Request,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(v)) => Ok(Self(v)),
            Err(rej) if rej.status() == StatusCode::PAYLOAD_TOO_LARGE => Err(body_limit_response(
                Protocol::Anthropic,
                state.max_request_bytes(),
            )),
            Err(rej) => {
                // 422（serde 数据形态失配）按 Anthropic 官方语义归 400；415 保状态码、信封化。
                let status = match rej.status() {
                    StatusCode::UNPROCESSABLE_ENTITY => StatusCode::BAD_REQUEST,
                    s => s,
                };
                let msg = format!("Failed to parse request body as JSON: {}", rej.body_text());
                Err(anthropic_error_response(status, &msg))
            }
        }
    }
}

/// 手搓 Anthropic 错误信封（提取器拒绝等未进 [`IngressError`] 的路径用；形态与
/// `into_response_for(Protocol::Anthropic)` 一致）。
fn anthropic_error_response(status: StatusCode, msg: &str) -> Response {
    (
        status,
        Json(json!({
            "type": "error",
            "error": {"type": anthropic_error_type(status), "message": msg}
        })),
    )
        .into_response()
}

/// P2.1：入栈协议归一化有损标记 → 计数器 `fflocore_ingress_lossy_total{kind,reason}`（与出栈
/// `emit_lossy` 镜像）。逐站点详情已由 convert 层 `tracing::warn!` 就地记录，此处仅发有界计数。
fn emit_ingress_lossy(marks: &[fflocore_ir::IngressLossyMark]) {
    for m in marks {
        metrics::counter!(
            names::INGRESS_LOSSY_TOTAL,
            names::L_KIND => m.kind.as_str(),
            names::L_REASON => m.reason.as_str(),
        )
        .increment(1);
    }
}

/// 四协议推理入口在完成 wire→IR 后的公共上下文；鉴权制式、原生协议路由 token、Anthropic
/// beta 透传和客户端身份集中在此，不再散落在四个准入/推理分支中。
struct ProtocolIngress {
    auth_scheme: AuthScheme,
    identity: ClientIdentity,
    native_token: Option<&'static str>,
    anthropic_beta: Vec<String>,
}

/// 四协议共用的准入 → 推理 → 非流式/流式响应管道；URL 模型/流式动作等入口专属预处理
/// 仍留在各 handler，进入这里后只保留协议描述、ctx 构造和 wire/SSE 渲染。
#[allow(clippy::too_many_arguments)]
async fn run_protocol<P, MakeRespCtx, MakeStreamCtx, RenderResponse, RenderStream>(
    _protocol: P,
    state: &AppState,
    headers: &HeaderMap,
    ir: IrRequest,
    ingress_lossy: Vec<fflocore_ir::IngressLossyMark>,
    ingress: ProtocolIngress,
    make_resp_ctx: MakeRespCtx,
    make_stream_ctx: MakeStreamCtx,
    render_response: RenderResponse,
    render_stream: RenderStream,
) -> Result<Response, IngressError>
where
    P: ProtocolResponse,
    MakeRespCtx: FnOnce(&str) -> P::RespCtx,
    MakeStreamCtx: FnOnce(&IrRequest, &str) -> P::StreamCtx,
    RenderResponse: FnOnce(P::Wire) -> Response,
    RenderStream: FnOnce(IrChunkStream, P::Synth) -> Response,
{
    enforce_ir_limits(&ir)?;
    let model = require_model(&ir)?;
    let ProtocolIngress {
        auth_scheme,
        identity,
        native_token,
        anthropic_beta,
    } = ingress;
    let (tags, tenant) = authorize(state, headers, auth_scheme, &model).await?;
    // 鉴权通过后再计数，避免未授权请求制造入栈有损噪声。
    emit_ingress_lossy(&ingress_lossy);
    let request_id = safe_request_id(headers);
    if ir.stream {
        let stream_ctx = make_stream_ctx(&ir, &model);
        let stream = open_stream(
            state,
            ir,
            model.clone(),
            tags,
            tenant,
            request_id,
            identity,
            native_token,
            anthropic_beta,
        )
        .await?;
        return Ok(render_stream(stream, P::stream_synth(&stream_ctx)));
    }
    let resp_ctx = make_resp_ctx(&model);
    let (ir_resp, route) = run_inference(
        state,
        ir,
        model,
        tags,
        tenant,
        request_id,
        identity,
        native_token,
        anthropic_beta,
    )
    .await?;
    let mut response = render_response(P::from_ir_response(ir_resp, &resp_ctx));
    route.apply(response.headers_mut());
    Ok(response)
}

/// `anthropic-beta` 头透传白名单（互通）：仅放行**官方 SDK 枚举内**、面向 `/v1/messages` 推理、
/// 保持标准 Messages 响应形态、且为客户端显式能力请求的稳定 beta 特性。刻意排除服务端执行
/// （computer-use/code-execution/mcp/skills/agents）、端点专属（files/batches/token-counting）、
/// 网关自管的缓存、账号/路由、诊断类 beta。白名单外的 token 不转发（未知 beta 上游会 400）。
///
/// 扩展只需加一行。透传仅发生在 anthropic 原生路由（`#anthropic` 变体）；非原生路由内核自动不下发。
const ANTHROPIC_BETA_ALLOWLIST: &[&str] = &[
    "interleaved-thinking-2025-05-14",
    "context-1m-2025-08-07",
    "token-efficient-tools-2025-02-19",
    "output-128k-2025-02-19",
    "output-300k-2026-03-24",
];

/// 客户端 `anthropic-beta` 头 → 白名单过滤、去重后的 beta token 列表（保序）。多值兼容两种形态：
/// 单头逗号分隔（`feature1,feature2`）+ 多个同名头。非白名单 token 静默忽略（不转发未知 beta）。
pub(crate) fn parse_anthropic_beta(headers: &HeaderMap) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for v in headers.get_all("anthropic-beta") {
        let Ok(s) = v.to_str() else { continue };
        for tok in s.split(',') {
            let tok = tok.trim();
            if ANTHROPIC_BETA_ALLOWLIST.contains(&tok) && !out.iter().any(|x| x == tok) {
                out.push(tok.to_string());
            }
        }
    }
    out
}

/// Anthropic Messages 入口（`/v1/messages`，鉴权头 `x-api-key`）。
pub async fn anthropic_messages(
    State(state): State<AppState>,
    headers: HeaderMap,
    AnthropicJson(req): AnthropicJson<MessagesRequest>,
) -> Response {
    // 错误经 Anthropic 逐协议信封返回（成功路径不变）。
    let out: Result<Response, IngressError> = async move {
        // P2.1：入栈协议归一化有损计数（与出栈 lossy 镜像）。仅真实推理入口收集——`count_tokens`
        // preflight 走不计量的 `to_ir`（CC 每请求前高频预飞，计数会双计）。
        let (ir, ingress_lossy) =
            anthropic::AnthropicProtocol::to_ir_with_lossy(req).map_err(IngressError::Convert)?;
        // Anthropic 线无 body 身份线索 → 只采头。⚠️ 实装 Claude Code **不发**会话头（见
        // `ingress::identity` 模块头实测记录），故此线通常 identity 全空——要参与会话归集须显式带
        // `x-session-id`。这是**诚实为空**，不是漏采。
        let identity = ClientIdentity::capture(&headers, None);
        // 互通：`anthropic-beta` 头白名单透传（仅 anthropic 原生路由生效；内核按 cache_scope 同作用域注入）。
        let anthropic_beta = parse_anthropic_beta(&headers);
        run_protocol(
            anthropic::AnthropicProtocol,
            &state,
            &headers,
            ir,
            ingress_lossy,
            ProtocolIngress {
                auth_scheme: AuthScheme::ApiKey,
                identity,
                native_token: Some(fflocore_providers::PROTO_TOKEN_ANTHROPIC),
                anthropic_beta,
            },
            |model| anthropic::AnthropicCtx {
                model: Some(model.to_string()),
            },
            |ir, model| anthropic::AnthropicStreamCtx {
                model: model.to_string(),
                est_input_tokens: fflocore_metering::estimate_input_tokens(ir),
            },
            |wire| Json(wire).into_response(),
            anthropic_sse,
        )
        .await
    }
    .await;
    out.unwrap_or_else(|e| e.into_response_for(Protocol::Anthropic))
}

/// Anthropic `/v1/messages/count_tokens` 入口（CC 每次请求前高频预飞，原 404 致 CC 估算面退化）。
///
/// **本地估算、不触上游**：CN anthropic 兼容端点普遍无此端点，透传不可靠。估算尺与 TPM admission
/// 同源（bytes/4 粗估）+ tools 定义字节补充——CC 的 system+tools 体量大，漏算 tools 会显著低估。
/// 粗估满足 CC 的预算检查/auto-compact 决策用途。
///
/// 图像用 [`fflocore_metering::estimate_input_tokens_anthropic`] 而**不是**通用的
/// `estimate_input_tokens`：后者对每张图恒计 50（provider 未定、不敢按宽高算，因为它同时喂账本），
/// 在这里会把余量报大，正是 CC auto-compact 偏乐观的病根。本端点**不计费**，故可用按宽高的实数
/// （1920×1080 截图 = 1560 token）。
/// ⚠️ 本端点也服务 `*#anthropic` 这类**非 Anthropic 后端**的原生变体，那里这条公式只是近似——
/// 为何仍这么选、要改先做什么，见 [`fflocore_metering::ImageTokenBasis`] 的文档。
/// ⚠️ 仍是下界的三类：远端 URL 图（字节不在 IR 里）、`detail=low`、图头解不出的载荷——均回退每张 50。
pub async fn anthropic_count_tokens(
    State(state): State<AppState>,
    headers: HeaderMap,
    AnthropicJson(mut body): AnthropicJson<serde_json::Value>,
) -> Response {
    let out: Result<Response, IngressError> = async move {
        // 官方 count_tokens body 无 max_tokens（messages 必填、此端点不带）；注入占位值复用
        // MessagesRequest 全链（容错信封/system 折叠/服务端工具剥离/Unknown 块兜底）。占位不进估算。
        if let Some(obj) = body.as_object_mut() {
            obj.entry("max_tokens").or_insert(json!(1));
        }
        let req: MessagesRequest = match serde_json::from_value(body) {
            Ok(r) => r,
            // 与 AnthropicJson 提取器同款文案/信封（422 语义归 400）。
            Err(e) => {
                return Ok(anthropic_error_response(
                    StatusCode::BAD_REQUEST,
                    &format!("Failed to parse request body as JSON: {e}"),
                ));
            }
        };
        let ir = anthropic::AnthropicProtocol::to_ir(req).map_err(IngressError::Convert)?;
        enforce_ir_limits(&ir)?;
        let model = require_model(&ir)?;
        // 鉴权 + 模型白名单与 messages 同闸（防裸端点）；不推理不计费，tags/tenant 不再使用。
        let (_tags, _tenant) = authorize(&state, &headers, AuthScheme::ApiKey, &model).await?;
        // messages/system/tool_result/tool_call 文本（TPM admission 同尺）+ tools 定义字节。
        let mut tokens = fflocore_metering::estimate_input_tokens_anthropic(&ir);
        let tool_bytes: usize = ir
            .tools
            .iter()
            .map(|t| {
                t.name.len()
                    + t.description.as_deref().map_or(0, str::len)
                    + t.parameters.to_string().len()
            })
            .sum();
        tokens += (tool_bytes / 4) as u64;
        Ok(Json(json!({ "input_tokens": tokens })).into_response())
    }
    .await;
    out.unwrap_or_else(|e| e.into_response_for(Protocol::Anthropic))
}

/// Gemini `generateContent` 入口（路径 `/v1beta/models/{model}:{action}`，鉴权头 `x-goog-api-key`）。
///
/// Gemini 的 model 在 **URL path**（不在 body），故由 L0 从路径解析并注入 IR / 路由句柄（§P1.5）。
pub async fn gemini_generate(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(model_action): Path<String>,
    GeminiJson(req): GeminiJson<GenerateContentRequest>,
) -> Response {
    // 错误经 Gemini 逐协议信封返回（成功路径不变）。
    let out: Result<Response, IngressError> = async move {
        // 路径段形如 `gemini-1.5-pro:generateContent`（流式则 `:streamGenerateContent`）。
        let (model, action) = model_action.split_once(':').ok_or(IngressError::BadPath)?;
        let streaming = match action {
            "generateContent" => false,
            "streamGenerateContent" => true,
            _ => return Err(IngressError::BadPath),
        };
        let include_thoughts = req
            .generation_config
            .as_ref()
            .and_then(|cfg| cfg.thinking_config.as_ref())
            .and_then(|cfg| cfg.include_thoughts)
            .unwrap_or(false);

        // P2.1：入栈协议归一化有损计数（与出栈 lossy 镜像）。鉴权通过后再计数，避免未授权噪声。
        let (mut ir, ingress_lossy) =
            gemini::GeminiProtocol::to_ir_with_lossy(req).map_err(IngressError::Convert)?;
        ir.model_hint = Some(model.to_string());
        // Gemini 流式意图在 URL 动作（body 无 stream 字段），故由 L0 注入驱动内核。
        ir.stream = streaming;
        // Gemini 线无 body 身份线索 → 只采头。
        let identity = ClientIdentity::capture(&headers, None);
        // 协议私有出站参数（`includeThoughts`）经 ctx 注入：同时喂非流式合成与流式合成器。
        run_protocol(
            gemini::GeminiProtocol,
            &state,
            &headers,
            ir,
            ingress_lossy,
            ProtocolIngress {
                auth_scheme: AuthScheme::GoogApiKey,
                identity,
                native_token: None,
                anthropic_beta: Vec::new(),
            },
            |_| gemini::GeminiCtx { include_thoughts },
            |_, _| gemini::GeminiCtx { include_thoughts },
            |wire| Json(wire).into_response(),
            gemini_sse,
        )
        .await
    }
    .await;
    out.unwrap_or_else(|e| e.into_response_for(Protocol::Gemini))
}
