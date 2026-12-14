//! `ingress::error` —— 入口错误信封（`IngressError` → HTTP 状态 + 逐协议错误形态，P1.5c）。
//! 从 ingress.rs 按域拆出（纯移动，无逻辑变更）；经 `super` 复用 KernelError/kernel_client_message 等共享项。
use super::*;

// ───────────────────────── 错误信封 ─────────────────────────

/// 入口协议族——决定错误信封形态（P1.5c：逐协议信封）。Chat / Responses 同属 OpenAI 形态。
#[derive(Debug, Clone, Copy)]
pub enum Protocol {
    /// OpenAI Chat / Responses：`{"error":{message,type}}`。
    OpenAi,
    /// Anthropic Messages：`{"type":"error","error":{type,message}}`。
    Anthropic,
    /// Google Gemini：`{"error":{code,message,status}}`。
    Gemini,
}

/// 入口错误 → HTTP 状态 + 错误信封。默认 OpenAI 形态（Chat / Responses 直用）；Anthropic / Gemini
/// 入口经 [`IngressError::into_response_for`] 改写为各自的逐协议形态（P1.5c）。
#[derive(Debug)]
pub enum IngressError {
    /// wire → IR 归一化失败（不支持的形态 / 缺必填字段 / 非法工具参数）。
    Convert(ConvError),
    /// 入站请求结构超界（审计 FINDING-19/B7：消息/分片/工具数或累计文本字节超限）→ 413。
    /// reason 仅维度 + 数值，不含客户端内容。
    PayloadTooLarge(String),
    /// 入站请求体超**前门字节上限**（`DefaultBodyLimit` / `FFLOCORE_MAX_REQUEST_BYTES`，
    /// 反序列化前即拒收）→ 413。
    ///
    /// 与 [`IngressError::PayloadTooLarge`] 刻意分开：两者都是 413，但**成因、可操作动作与排查
    /// 路径完全不同**——那个是「读进来了，但消息/分片/工具数/文本字节超结构界」，这个是
    /// 「**网关压根没读完**，整包超过入站字节闸」。2026-09-28 实测：合并成一句「请求体超出结构界限」
    /// 时，客户端把前门字节闸读成**模型上下文窗口**问题（FFLODSH 长会话切模型 → 界面只显示
    /// 「超出尺寸」，而网关日志零记录）。
    BodyTooLarge {
        /// 生效的入站字节上限（取自 `GatewayConfig::max_request_bytes`，与装进 `DefaultBodyLimit`
        /// 的是**同一个值**）。
        limit_bytes: usize,
    },
    /// 请求参数非法（企业 P1：`/v1/usage` 时间窗、后续 v1 端点校验）→ 400。reason 为固定文案，
    /// 不回显输入值（plan D1：内部细节不进回包）。
    BadRequest(&'static str),
    /// 缺 model 字段（无法定位路由句柄）。
    MissingModel,
    /// 无法识别的入口路径 / 动作（如 Gemini path 非 `model:{generateContent,streamGenerateContent}`）。
    BadPath,
    /// 请求的模型**不存在**，或**不在该 vkey 的白名单内** → 404。两种成因刻意用同一响应：对调用方
    /// 是同一个事实（这个 id 不可用），分开写就等于泄露「存在但你没权限」。文案回显 id——那是客户端
    /// 自己在 URL 里给的，非敏感（且经 serde 转义）。
    ModelNotFound(String),
    /// 鉴权失败：缺失 / 无效 VirtualKey（仅当配了租户库）→ 401。
    Unauthorized,
    /// 越权：key 有效但无权——已停用 / 模型不在 allowed_models → 403。
    Forbidden(&'static str),
    /// 鉴权后端（PG）不可用 → 503（fail-closed，不静默放行；detail 仅入 trace、不外泄客户端）。
    AuthBackend(String),
    /// 凭证后端（Vault 等）真故障 → 503（pilot 前复审 F0：fail-closed，绝不静默回落共享 key；
    /// detail 仅入 trace、不外泄客户端）。区别该 org 合法无凭证（那是 `Ok(空)`、走 env fallback、不致错）。
    CredentialBackend(String),
    /// L4 内核未装载（`/readyz` 非 ready）——骨架 / 降级模式。
    KernelUnavailable,
    /// 内核推理失败（上游错误 / 降级出栈失败，已收敛不外泄 TZ 内部细节）。
    Kernel(KernelError),
    /// 网关超时（P2.0g：按模型超时预算内未出响应；映射 504 Gateway Timeout——非 408，见 `parts()`）。
    Timeout,
    /// 内部不一致（不应发生的状态，如流式请求拿回非流式响应）。
    Internal(&'static str),
    /// 分层预算硬阈超限（L5 前置闸）→ 402 Payment Required（P2b.2）。
    BudgetExceeded(String),
    /// A2 fail-closed：预算闸依赖（PG 读预算）故障且开启 `FFLOCORE_BUDGET_FAIL_CLOSED` → 503（瞬时降级、
    /// 可重试；不静默放行）。detail 仅入 trace、不外泄客户端。
    BudgetGateUnavailable,
    /// 限流超限（L5 前置闸）→ 429 Too Many Requests（P2b.3）。`retry_after_secs = None` 时省略 header。
    RateLimited {
        scope: String,
        retry_after_secs: Option<u64>,
    },
    /// 内容安全闸拦截（越狱 / 策略硬拒）→ 400（非 fail-open；安全控制生效）。reason 仅类别、不含原文（P3④）。
    GuardrailBlocked(String),
    /// 数据面并发额度耗尽（审计 R7/F15 全局并发上限 + 卸载）→ 503（即时拒绝、不无界排队）。
    Overloaded,
    /// 生成子系统未启用（未配生成上游 key / 无 S3 产物中继）→ 503（ADR 0017 切片1b）。
    GenMediaUnavailable,
    /// 生成产物不存在（S3 无此对象）→ 404（ADR 0017 切片1b）。
    GenMediaNotFound,
    /// 生成上游/解析/转存错误（ADR 0017 切片1b）；按 [`fflocore_genmedia::GenerationError`] 分类映射状态码。
    GenMedia(fflocore_genmedia::GenerationError),
}

impl IngressError {
    /// 收敛为 (HTTP 状态, OpenAI 风格 `type` 串, 消息)——逐协议信封的共同素材。
    pub(crate) fn parts(&self) -> (StatusCode, &'static str, String) {
        match self {
            IngressError::Convert(e) => (
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                e.to_string(),
            ),
            IngressError::PayloadTooLarge(reason) => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "invalid_request_error",
                format!("请求体超出结构界限：{reason}"),
            ),
            // 前门字节闸：只说「网关没读完」，并给出**这一条**的可操作动作。刻意**不提**模型上下文窗口——
            // 说了会被读成「换个窗口大的模型就好」，而真因是网关入站上限（调 `FFLOCORE_MAX_REQUEST_BYTES`
            // 或压缩请求体）。文案里的数字是上限本身，客户可据此把请求压到线下。
            IngressError::BodyTooLarge { limit_bytes } => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "invalid_request_error",
                format!(
                    "请求体过大：超过网关入站上限 {}（{limit_bytes} 字节），网关未读取完整请求；\
                     请压缩请求体后重试（这不是模型上下文窗口问题）",
                    human_bytes(*limit_bytes)
                ),
            ),
            IngressError::BadRequest(reason) => (
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                reason.to_string(),
            ),
            IngressError::MissingModel => (
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "缺少 model 字段".to_string(),
            ),
            IngressError::BadPath => (
                StatusCode::NOT_FOUND,
                "invalid_request_error",
                "无法识别的入口路径或动作".to_string(),
            ),
            // 404 用 `not_found_error`（OpenAI 对「资源不存在」的类型串），与 `invalid_request_error`
            // 区分：前者是「这个 id 没有」，后者是「你的请求形状不对」——客户端可据此决定换模型还是改请求。
            IngressError::ModelNotFound(id) => (
                StatusCode::NOT_FOUND,
                "not_found_error",
                format!("模型 {id} 不存在，或对本密钥不可用"),
            ),
            IngressError::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                "authentication_error",
                "无效或缺失的 API key".to_string(),
            ),
            IngressError::Forbidden(reason) => (
                StatusCode::FORBIDDEN,
                "permission_error",
                reason.to_string(),
            ),
            IngressError::AuthBackend(_) => (
                StatusCode::SERVICE_UNAVAILABLE,
                "auth_unavailable",
                "鉴权后端暂不可用".to_string(),
            ),
            IngressError::CredentialBackend(_) => (
                StatusCode::SERVICE_UNAVAILABLE,
                "credential_unavailable",
                "上游凭证后端暂不可用".to_string(),
            ),
            IngressError::KernelUnavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                "kernel_unavailable",
                "L4 内核未装载（/readyz 非 ready）".to_string(),
            ),
            // P0.3：未知模型结构化上浮 → 404 not_found（anthropic 语义；模型名是客户端自给输入，
            // 回显安全）。此前与其余内核错误一并 502「上游推理暂不可用」误导运维（实测 ~150 发
            // 502 全是裸 claude 名/配置问题）。
            IngressError::Kernel(KernelError::UnknownModel(name)) => {
                tracing::warn!(model = %name, "未知模型名 → 404（P0.3，原 502）");
                (
                    StatusCode::NOT_FOUND,
                    "not_found_error",
                    format!("model not found: {name}"),
                )
            }
            // ADR 0018 Layer A：上游全链 429 → 客户端 429 + `rate_limit_error`（取代误导性 502，
            // 让客户端能正确退避）。计数供运维告警「上游正在限我们」（与自限 429 区分）。
            IngressError::Kernel(KernelError::UpstreamRateLimited { .. }) => {
                metrics::counter!(names::UPSTREAM_RATE_LIMITED_TOTAL).increment(1);
                tracing::warn!("上游供应商限速（全链 429）→ 客户端 429（ADR 0018 Layer A）");
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    "rate_limit_error",
                    "上游供应商限速，请稍后重试".to_string(),
                )
            }
            // 上游全链 402（账户余额不足/额度耗尽）→ 客户端 402 + 可操作文案（取代误导性 502「上游推理
            // 暂不可用」，让客户端/运维一眼知是计费问题而非网关/客户端 bug）。`type` 用 `insufficient_upstream_credits`
            // 与自家预算闸 `budget_exceeded`（同 402）区分。计数供运维告警「某上游账户欠费了」。具体 provider
            // 名仅入日志（tracing::warn + TZ 自身 error 日志），不进客户端 body（遵 F3 不外泄内部细节）。
            IngressError::Kernel(KernelError::UpstreamAccountError) => {
                metrics::counter!(names::UPSTREAM_ACCOUNT_ERROR_TOTAL).increment(1);
                tracing::warn!(
                    "上游供应商账户额度不足（全链 402）→ 客户端 402（可操作：充值/换模型）"
                );
                (
                    StatusCode::PAYMENT_REQUIRED,
                    "insufficient_upstream_credits",
                    "上游供应商账户额度不足，请充值或改用其他模型".to_string(),
                )
            }
            // 上游全链 400 + 上下文超长 → 客户端 400 `context_length_exceeded`（取代误导性 502「上游推理暂不
            // 可用」）。同 `Downgrade` 的动机：这是**确定性**失败（同请求必再失败），502 会让 SDK 当上游故障
            // 退避重试到耗尽、成本放大，运维还在 502 曲线上误判「上游挂了」。`type` 用 OpenAI 的
            // `invalid_request_error` + `code=context_length_exceeded`（各家 SDK 都认这个码，客户端可据此
            // 自动压缩上下文或换大窗口模型）。**这个码必须落在 `code` 而非 `type`**（codex 复审）——
            // OpenAI SDK 判的是 `error.code`，塞进 `type` 等于这次改动的目的落空；且 `type` 会变成
            // 客户端不认识的值。不套用 `insufficient_upstream_credits` 塞 `type` 的先例：那个串**没有**
            // OpenAI 标准形态、只能塞 type，而本例有（见 [`Self::openai_error_code`]）。
            // 具体 provider/模型仅入日志（遵 F3 不外泄内部细节）。
            IngressError::Kernel(KernelError::UpstreamContextOverflow) => {
                metrics::counter!(names::UPSTREAM_CONTEXT_OVERFLOW_TOTAL).increment(1);
                tracing::warn!(
                    "提示词超出上游模型上下文窗口（全链 400）→ 客户端 400（可操作：压缩上下文/换大窗口模型）"
                );
                (
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    "提示词超出该模型的上下文窗口，请压缩上下文或改用更大窗口的模型".to_string(),
                )
            }
            // 客户端请求内容无法降级出栈（thinking budget 非法 / 坏 image_url / 工具参数 / extra_body /
            // extra_headers 出栈失败——见 kernel `downgrade.rs`/`lib.rs` 全部 6 个产生点）。根因是**客户端
            // 输入**、且是**确定性**失败（同请求必再失败），故 400 invalid_request——此前与其它内核错误一并
            // 502「upstream_error」，SDK 当上游故障退避重试到耗尽（永远失败）+ 成本放大，运维在 502 曲线上误判
            // 「上游挂了」。同 P0.3 把 UnknownModel 从 502 里捞出的动机。detail 仅入 trace，客户端得可操作文案（F3）。
            IngressError::Kernel(KernelError::Downgrade(msg)) => {
                tracing::warn!(detail = %msg, "IR 降级出栈失败（客户端输入）→ 400（原 502）");
                (
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    "请求内容无法转换为上游格式（请检查 thinking / 图片 / 工具参数等字段）"
                        .to_string(),
                )
            }
            IngressError::Kernel(e) => (
                StatusCode::BAD_GATEWAY,
                "upstream_error",
                kernel_client_message(e).to_string(),
            ),
            // 网关在该模型超时预算内未拿到上游响应 → 504 Gateway Timeout（**非** 408）。408 语义是「客户端
            // 未及时发完请求」且在主流 SDK 的自动重试名单里 → 慢推理模型每次超时都被客户端重发、上游二次
            // 完整生成、两次都可能不入账、成本翻倍。504 才是「网关等上游超时」的正确语义。
            IngressError::Timeout => (
                StatusCode::GATEWAY_TIMEOUT,
                "timeout",
                "网关超时：上游在该模型的超时预算内未返回响应".to_string(),
            ),
            IngressError::Internal(m) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                m.to_string(),
            ),
            IngressError::BudgetExceeded(msg) => {
                (StatusCode::PAYMENT_REQUIRED, "budget_exceeded", msg.clone())
            }
            IngressError::BudgetGateUnavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                "budget_gate_unavailable",
                "预算闸暂不可用（fail-closed）".to_string(),
            ),
            IngressError::RateLimited { scope, .. } => (
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limit_error",
                format!("rate limit exceeded for {scope}"),
            ),
            IngressError::GuardrailBlocked(reason) => (
                StatusCode::BAD_REQUEST,
                "content_policy_violation",
                format!("请求被内容安全策略拦截：{reason}"),
            ),
            IngressError::Overloaded => (
                StatusCode::SERVICE_UNAVAILABLE,
                "overloaded",
                "网关并发已达上限，请稍后重试".to_string(),
            ),
            IngressError::GenMediaUnavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                "genmedia_unavailable",
                "生成子系统未启用（缺生成上游凭证或对象存储）".to_string(),
            ),
            IngressError::GenMediaNotFound => (
                StatusCode::NOT_FOUND,
                "not_found_error",
                "生成产物不存在".to_string(),
            ),
            // 生成上游错误**仅类别 + 状态码**外露，绝不回显敏感原文（与 GenerationError 红线一致）。
            IngressError::GenMedia(e) => {
                use fflocore_genmedia::GenerationError as Ge;
                match e {
                    Ge::BadRequest(m) => {
                        (StatusCode::BAD_REQUEST, "invalid_request_error", m.clone())
                    }
                    Ge::Upstream { status, .. } => match status {
                        400 => (
                            StatusCode::BAD_REQUEST,
                            "invalid_request_error",
                            "生成上游请求被拒绝".to_string(),
                        ),
                        429 => (
                            StatusCode::TOO_MANY_REQUESTS,
                            "rate_limit_error",
                            "生成上游限流，请稍后重试".to_string(),
                        ),
                        status => (
                            StatusCode::BAD_GATEWAY,
                            "upstream_error",
                            format!("生成上游返回 {status}"),
                        ),
                    },
                    Ge::Transport(_) => (
                        StatusCode::BAD_GATEWAY,
                        "upstream_error",
                        "生成上游传输错误".to_string(),
                    ),
                    Ge::Parse(_) | Ge::NoArtifact | Ge::Decode(_) => (
                        StatusCode::BAD_GATEWAY,
                        "upstream_error",
                        "生成上游响应无效或未返回产物".to_string(),
                    ),
                    // 产物超大小上限（视频 mp4 防大对象，ADR 0017 D3）——视作上游异常 502（不暴露具体上限）。
                    Ge::ArtifactTooLarge { .. } => (
                        StatusCode::BAD_GATEWAY,
                        "upstream_error",
                        "生成产物超过大小上限".to_string(),
                    ),
                }
            }
        }
    }

    /// OpenAI 系信封的可选 `error.code`——仅当该错误有 **OpenAI 标准错误码**时给出。
    ///
    /// 存在的理由：本仓信封历来只带 `type`，于是把判别串塞进 `type`（`insufficient_upstream_credits`
    /// 等）。对**没有**标准码的自定义类别那样做无妨，但对有标准码的类别就错了——OpenAI SDK 判的是
    /// `error.code`，塞进 `type` 既让 SDK 认不出、又让 `type` 变成客户端不认识的值。故只给这类错误
    /// 补 `code`，`type` 保持 OpenAI 的标准分类；其余错误返回 `None`、信封形态一字不变（无回归）。
    fn openai_error_code(&self) -> Option<&'static str> {
        match self {
            IngressError::Kernel(KernelError::UpstreamContextOverflow) => {
                Some("context_length_exceeded")
            }
            _ => None,
        }
    }

    /// 按入口协议构造错误信封（P1.5c 逐协议形态）。
    pub fn into_response_for(self, protocol: Protocol) -> Response {
        let (status, kind, msg) = self.parts();
        // P2b.3：限流 429 须携 `Retry-After`；per-error header 须在三协议改写后仍不丢（spec §6）。
        // ADR 0018 Layer A：上游 429 若结构化提取到退避秒数则一并透传（当前多为 None，不臆造默认值）。
        let retry_after = match &self {
            IngressError::RateLimited {
                retry_after_secs, ..
            } => *retry_after_secs,
            IngressError::Kernel(KernelError::UpstreamRateLimited { retry_after_secs }) => {
                *retry_after_secs
            }
            _ => None,
        };
        let openai_code = self.openai_error_code();
        let body = match protocol {
            Protocol::OpenAi => {
                let mut err = json!({"error": {"message": msg, "type": kind}});
                // 有标准码才补 `code` 键；无码错误的信封与此前逐字节相同。
                if let Some(code) = openai_code {
                    err["error"]["code"] = json!(code);
                }
                err
            }
            // Anthropic：顶层 `type:"error"` + `error:{type,message}`，error type 按状态码归一化。
            Protocol::Anthropic => json!({
                "type": "error",
                "error": {"type": anthropic_error_type(status), "message": msg}
            }),
            // Gemini：Google API 形态 `error:{code,message,status}`，status 为 google.rpc.Code 名。
            Protocol::Gemini => json!({
                "error": {"code": status.as_u16(), "message": msg, "status": gemini_status(status)}
            }),
        };
        let mut resp = (status, Json(body)).into_response();
        if let Some(secs) = retry_after {
            resp.headers_mut()
                .insert(header::RETRY_AFTER, header::HeaderValue::from(secs));
        }
        resp
    }
}

impl IntoResponse for IngressError {
    /// 默认 OpenAI 形态（Chat / Responses 经 `?` 直用；Anthropic / Gemini 入口改用 `into_response_for`）。
    fn into_response(self) -> Response {
        self.into_response_for(Protocol::OpenAi)
    }
}

/// 字节数 → 人类可读（**仅用于报错文案**，不参与任何判定）：整幂用 KiB/MiB/GiB，否则回落原始字节数。
///
/// 存在的理由：`FFLOCORE_MAX_REQUEST_BYTES` 默认值是 `2097152`——直接写进客户端文案没人念得出来，
/// 而「2 MiB」一眼就知道该把请求压到多小。
pub(crate) fn human_bytes(n: usize) -> String {
    const KIB: usize = 1024;
    for (unit, div) in [("GiB", KIB * KIB * KIB), ("MiB", KIB * KIB), ("KiB", KIB)] {
        if n.is_multiple_of(div) {
            return format!("{} {unit}", n / div);
        }
    }
    format!("{n} 字节")
}

/// HTTP 状态 → Anthropic error `type`（公开错误规范：400 invalid_request / 401 authentication /
/// 403 permission / 404 not_found / 503 overloaded / 余 api_error）。
pub(crate) fn anthropic_error_type(status: StatusCode) -> &'static str {
    match status {
        StatusCode::BAD_REQUEST => "invalid_request_error",
        StatusCode::UNAUTHORIZED => "authentication_error",
        StatusCode::FORBIDDEN => "permission_error",
        StatusCode::NOT_FOUND => "not_found_error",
        StatusCode::PAYLOAD_TOO_LARGE => "request_too_large",
        StatusCode::TOO_MANY_REQUESTS => "rate_limit_error",
        StatusCode::SERVICE_UNAVAILABLE => "overloaded_error",
        _ => "api_error",
    }
}

/// HTTP 状态 → Gemini `status`（google.rpc.Code 名：400 INVALID_ARGUMENT / 401 UNAUTHENTICATED /
/// 403 PERMISSION_DENIED / 404 NOT_FOUND / 502·503 UNAVAILABLE / 余 INTERNAL）。
pub(crate) fn gemini_status(status: StatusCode) -> &'static str {
    match status {
        StatusCode::BAD_REQUEST => "INVALID_ARGUMENT",
        StatusCode::UNAUTHORIZED => "UNAUTHENTICATED",
        StatusCode::FORBIDDEN => "PERMISSION_DENIED",
        StatusCode::NOT_FOUND => "NOT_FOUND",
        StatusCode::TOO_MANY_REQUESTS => "RESOURCE_EXHAUSTED",
        StatusCode::SERVICE_UNAVAILABLE | StatusCode::BAD_GATEWAY => "UNAVAILABLE",
        _ => "INTERNAL",
    }
}
