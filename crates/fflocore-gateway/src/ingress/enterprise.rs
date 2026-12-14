//! `ingress::enterprise` —— 企业 P1 v1 平面端点（plan W4/W5/W6，契约 D4/D5/D6）：
//!
//! - `POST /v1/org/join`（D4）：join code 一次性兑换席位 vkey。**例外平面**——x-api-key 携 code、
//!   不走 `TenantResolver::resolve`、不需先持 vkey；兑换在 store 单事务内（消费+插 vkey+审计，
//!   整提交或整回滚）。响应 `Cache-Control: no-store`（真 secret 只此一次）。
//! - `GET /v1/org/profile`（D5）：本 org 策略文档 + 必回 `X-FFLO-Profile-Revision` 头；
//!   无自定义行 → 逻辑默认 revision=1 的 `{"schemaVersion":1}`（不入库）。
//! - `POST /v1/audit/events`（D6）：events@1 信封批量摄取（P1 仅 sandbox-denied 族）。
//!   **确认语义（对旧指导文的差异，已签认）**：仅持久化/去重完成后回
//!   `202 {"accepted":N,"duplicates":K}`（N+K=输入条数）；存储故障 503——**不回成功 noop**
//!   （旧 `/v1/audit/sandbox` 的 202 noop 语义原样保留，两端口径不同是契约明文）。
//!
//! 错误平面（契约 D1 固定信封）：`{"error":{"message","type","code"}}`，`code` 为闭集供桌面映射；
//! 文案为固定串、**不回显输入**（code/路径/原文一律不进回包）。鉴权平面：profile/events 走
//! [`resolve_vkey_tenant`]（x-api-key 优先 + 合法头回落，D1）；join 是 D1 明文的例外。

use super::*;
use axum::Extension;
use fflocore_tenancy::model::NewExternalEvent;

// ───────────────────────── 固定错误信封（契约 D1/D3/D6）─────────────────────────

/// 企业 v1 平面错误（join/profile/events 专用；与 [`IngressError`] 分离——这些 code 是契约
/// 闭集，不与三协议推理错误共享枚举面）。`into_response` 出固定信封
/// `{"error":{"message","type","code"}}`；429 携 `Retry-After`。
#[derive(Debug)]
pub(crate) enum EnterpriseError {
    /// 400 `invalid_request`：形状/参数问题；`message` 为固定文案（调用点定义，绝不拼输入）。
    InvalidRequest { message: &'static str },
    /// 400 `unsupported_payload`：收到未实现的 payloadVersion/family（其它四族未定义，D6）。
    UnsupportedPayload,
    /// 400 `join_code_malformed`：code 形状不符（进 DB 前即拒）。
    JoinCodeMalformed,
    /// 401 `invalid_api_key`：缺/无效凭据（profile/events 认证失败，或 join 前置缺头）。
    Unauthorized,
    /// 403 `forbidden`：凭据有效但已停用（D1 错误平面表：profile/events 403 行）。
    Forbidden,
    /// 401 `join_code_invalid`：code 未命中（D3 闭集）。
    JoinCodeInvalid,
    /// 403 `join_code_revoked`（D3 闭集）。
    JoinCodeRevoked,
    /// 409 `join_code_used`（D3 闭集；客户端按 D4 恢复流程走，勿循环重试）。
    JoinCodeUsed,
    /// 410 `join_code_expired`（D3 闭集）。
    JoinCodeExpired,
    /// 413 `request_too_large`：批次 >1000 条或正文 >1MiB（D6）。
    PayloadTooLarge,
    /// 429 `rate_limit_exceeded` + `Retry-After`（join 兑换闸 / events RPM 闸）。
    RateLimited { retry_after_secs: Option<u64> },
    /// 503 `backend_error`：兑换/摄取后端故障（事务已回滚、code 未消费——文案如实说）。
    Backend { message: &'static str },
}

impl EnterpriseError {
    /// (状态, type, code, 固定文案)——信封四元组单一真源。
    fn parts(&self) -> (StatusCode, &'static str, &'static str, String) {
        match self {
            Self::InvalidRequest { message } => (
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "invalid_request",
                (*message).to_string(),
            ),
            Self::UnsupportedPayload => (
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "unsupported_payload",
                "payloadVersion/family 不在本版实现的闭集内（P1 仅 sandbox-denied 族）".to_string(),
            ),
            Self::JoinCodeMalformed => (
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "join_code_malformed",
                "接入码形状不符（须为 jc_ + 64 位十六进制），请重新获取接入材料".to_string(),
            ),
            Self::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                "authentication_error",
                "invalid_api_key",
                "无效或缺失的 API key".to_string(),
            ),
            Self::Forbidden => (
                StatusCode::FORBIDDEN,
                "permission_error",
                "forbidden",
                "VirtualKey 已停用".to_string(),
            ),
            Self::JoinCodeInvalid => (
                StatusCode::UNAUTHORIZED,
                "authentication_error",
                "join_code_invalid",
                "接入码无效（未命中），请管理员核对部署与接入码".to_string(),
            ),
            Self::JoinCodeRevoked => (
                StatusCode::FORBIDDEN,
                "permission_error",
                "join_code_revoked",
                "接入码已吊销，请管理员重发".to_string(),
            ),
            Self::JoinCodeUsed => (
                StatusCode::CONFLICT,
                "conflict_error",
                "join_code_used",
                "接入码已兑换；若本机未取得凭据，请管理员按恢复流程停用孤儿席位后重发（勿循环重试）"
                    .to_string(),
            ),
            Self::JoinCodeExpired => (
                StatusCode::GONE,
                "gone_error",
                "join_code_expired",
                "接入码已过期，请管理员重发".to_string(),
            ),
            Self::PayloadTooLarge => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "request_too_large",
                "request_too_large",
                "请求体超限（events 批次 ≤1000 条且 ≤1MiB）".to_string(),
            ),
            Self::RateLimited { .. } => (
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "rate_limit_exceeded",
                "rate limit exceeded for enterprise-v1".to_string(),
            ),
            Self::Backend { message } => (
                StatusCode::SERVICE_UNAVAILABLE,
                "backend_error",
                "backend_error",
                (*message).to_string(),
            ),
        }
    }

    fn into_response(self) -> Response {
        let (status, kind, code, msg) = self.parts();
        let mut resp = (
            status,
            Json(json!({"error": {"message": msg, "type": kind, "code": code}})),
        )
            .into_response();
        if let Self::RateLimited {
            retry_after_secs: Some(secs),
        } = &self
        {
            resp.headers_mut()
                .insert(header::RETRY_AFTER, header::HeaderValue::from(*secs));
        }
        resp
    }
}

/// [`IngressError`]（[`resolve_vkey_tenant`](super::ops::resolve_vkey_tenant) 的错误面）→ 企业信封：
/// 401/403/503 语义逐档保留（D1 错误平面表）；其余变体不应出现在鉴权路径，兜底 503 不外泄细节。
impl From<IngressError> for EnterpriseError {
    fn from(e: IngressError) -> Self {
        match e {
            IngressError::Unauthorized => Self::Unauthorized,
            IngressError::Forbidden(_) => Self::Forbidden,
            IngressError::AuthBackend(_) | IngressError::CredentialBackend(_) => Self::Backend {
                message: "鉴权后端暂不可用，请稍后重试",
            },
            other => {
                tracing::warn!(error = ?other, "鉴权路径出现非预期错误 → 503（不外泄细节）");
                Self::Backend {
                    message: "后端暂不可用，请稍后重试",
                }
            }
        }
    }
}

// ───────────────────────── join 兑换限流闸（契约 D4 / plan 表细节）─────────────────────────

/// 固定 60s 窗口计数。
#[derive(Debug, Clone, Copy)]
struct RlWindow {
    bucket: u64,
    count: u32,
}

/// join 兑换限流闸（plan 三、表细节：「兑换限流先做固定全局闸和可信来源 IP 闸，429 回
/// Retry-After；若用内存桶必须有界并说明多实例上限仅为近似值，不信任任意 X-Forwarded-For」）：
///
/// - **全局闸** + **来源 IP 闸**，IP 取自 `ConnectInfo`（服务端套接字真实来源——不读
///   `X-Forwarded-For` 等可伪造头）。本机直连部署（现网形态）IP 是真实来源；若前置反代，
///   所有连接同源 ⇒ IP 闸退化为全局闸（安全方向的多挡一，已在 main.rs 注明）。
/// - 内存**有界**：per-IP 表超容量先清过期桶、仍超则清空重建（极端攻击面下宁可错杀一个窗口）。
/// - **多实例红线**：各副本持本地计数 ⇒ 限值仅为近似（N 副本 ≈ N×限值）；精确全局限流需
///   Redis 桶，属后续工作项，不在本批承诺。
pub struct JoinRateLimiter {
    global_per_min: u32,
    ip_per_min: u32,
    map_cap: usize,
    global: std::sync::Mutex<RlWindow>,
    per_ip: std::sync::Mutex<std::collections::HashMap<std::net::IpAddr, RlWindow>>,
}

/// 全局限流（次/分钟）：兑换是低频管理动作，120/min 为滥用兜底而非正常容量。
pub const JOIN_RL_GLOBAL_PER_MIN: u32 = 120;
/// 单 IP 限流（次/分钟）：一个试点桌面端的正常兑换频率远低于此。
pub const JOIN_RL_IP_PER_MIN: u32 = 20;
/// per-IP 表容量上限（内存有界红线）。
const JOIN_RL_MAP_CAP: usize = 10_000;

impl Default for JoinRateLimiter {
    fn default() -> Self {
        Self::new(JOIN_RL_GLOBAL_PER_MIN, JOIN_RL_IP_PER_MIN, JOIN_RL_MAP_CAP)
    }
}

impl JoinRateLimiter {
    /// 按显式限值构造（生产走 [`Default`]；测试用小限值验 429 路径）。
    pub fn new(global_per_min: u32, ip_per_min: u32, map_cap: usize) -> Self {
        Self {
            global_per_min,
            ip_per_min,
            map_cap,
            global: std::sync::Mutex::new(RlWindow {
                bucket: 0,
                count: 0,
            }),
            per_ip: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// 检查并计数（通过则两个窗口都 +1；拒绝则不消费任何计数）。
    /// 返回 `Err(建议重试秒数)`（供 `Retry-After`，恒 ≥1）。
    pub fn check(&self, ip: Option<std::net::IpAddr>) -> Result<(), u64> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let bucket = now / 60;
        let retry_in = (60 - now % 60).max(1);
        let mut global = self.global.lock().unwrap();
        if global.bucket != bucket {
            global.bucket = bucket;
            global.count = 0;
        }
        if global.count >= self.global_per_min {
            return Err(retry_in);
        }
        if let Some(ip) = ip {
            let mut map = self.per_ip.lock().unwrap();
            // 有界：超容先清过期桶；仍超（同窗口海量来源）→ 清空重建（错杀一个窗口，保内存上限）。
            if map.len() >= self.map_cap {
                map.retain(|_, w| w.bucket == bucket);
                if map.len() >= self.map_cap {
                    map.clear();
                }
            }
            let w = map.entry(ip).or_insert(RlWindow { bucket, count: 0 });
            if w.bucket != bucket {
                w.bucket = bucket;
                w.count = 0;
            }
            if w.count >= self.ip_per_min {
                return Err(retry_in);
            }
            w.count += 1;
        }
        global.count += 1;
        Ok(())
    }
}

// ───────────────────────── POST /v1/org/join（契约 D4）─────────────────────────

/// join code 明文形状：`jc_` + 64 位小写 hex（契约 D3；与生成器 `generate_join_code_secret` 对齐）。
fn is_well_formed_join_code(code: &str) -> bool {
    let Some(rest) = code.strip_prefix("jc_") else {
        return false;
    };
    rest.len() == 64 && rest.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// join 兑换失败 → 错误闭集映射（契约 D3 判定序由 store 层保证）。
fn map_redeem_err(e: fflocore_tenancy::JoinRedeemError) -> EnterpriseError {
    use fflocore_tenancy::JoinRedeemError as E;
    match e {
        E::Invalid => EnterpriseError::JoinCodeInvalid,
        E::Revoked => EnterpriseError::JoinCodeRevoked,
        E::Used => EnterpriseError::JoinCodeUsed,
        E::Expired => EnterpriseError::JoinCodeExpired,
        // 签发后组织结构变化（team/project 删）→ code 永不可用；事务已回滚、code 未消费。
        E::CrossTenant(_) => EnterpriseError::Backend {
            message: "接入码指向的部门/项目已失效，请联系管理员重发",
        },
        // DB 故障 → 整事务回滚：code 必然未消费，重试安全（文案如实，D3「不猜测已消费与否」）。
        E::Db(_) => EnterpriseError::Backend {
            message: "本次兑换未能完成（事务已回滚、接入码未消费），请稍后重试",
        },
    }
}

/// `POST /v1/org/join` —— join code 一次性兑换席位（契约 D4）。
///
/// 顺序：限流 → 兑换库前置 → code 形状闸（不进 DB）→ body 闸 → 事务内兑换 → 200。
/// 响应 `Cache-Control: no-store`；`seat.secret` 为 `sk_`+64hex、**只此一次**，绝不入日志/审计。
/// `profile.revision` 为兑换时点的档案版本提示（GET 的 header 才是权威版本，并发 PUT 后以实取为准）；
/// `profile.url` 由配置的 `FFLOCORE_EXTERNAL_ORIGIN` 生成（保留端口、不信任 Host 头），未配 → null。
pub async fn org_join(
    State(state): State<AppState>,
    headers: HeaderMap,
    // axum 0.8：`Option<Extension<T>>` 才是「扩展缺席 → None」的正确形态（`Extension<Option<T>>`
    // 查的是「Option 类型本身」这个扩展值，永远 Missing → 500）。
    ci: Option<Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    body: axum::body::Bytes,
) -> Response {
    let out: Result<Response, EnterpriseError> = async move {
        // ① 限流（防刷面第一；IP 取服务端套接字来源，不信任转发头）。
        let ip = ci.map(|e| (e.0).0.ip());
        if let Err(retry) = state.join_gate().check(ip) {
            return Err(EnterpriseError::RateLimited {
                retry_after_secs: Some(retry),
            });
        }
        // ② 兑换库前置（D1 错误平面：无租户 resolver → join 503，区别 whoami 的 401）。
        let admin = state.tenant_admin().cloned().ok_or(EnterpriseError::Backend {
            message: "本次兑换未能完成：兑换库未配置（部署缺租户库）",
        })?;
        // ③ code 提取 + 形状闸：x-api-key 携带（D1 例外平面——不走 vkey 解析）；畸形不进 DB。
        let code = parse_credential(&headers, &AuthScheme::ApiKey)
            .ok_or(EnterpriseError::JoinCodeMalformed)?;
        if !is_well_formed_join_code(&code) {
            return Err(EnterpriseError::JoinCodeMalformed);
        }
        // ④ body 闸：允许空/空白/`{}`（D4：body 无客户端 org/team/project 权威输入）。
        if !body.is_empty() {
            let text = std::str::from_utf8(&body)
                .map_err(|_| EnterpriseError::InvalidRequest { message: "请求体须为空或空 JSON 对象" })?;
            let v: serde_json::Value = serde_json::from_str(text.trim())
                .map_err(|_| EnterpriseError::InvalidRequest { message: "请求体须为空或空 JSON 对象" })?;
            if !v.as_object().is_some_and(|o| o.is_empty()) {
                return Err(EnterpriseError::InvalidRequest {
                    message: "请求体须为空或空 JSON 对象（兑换的权威输入只有 x-api-key 里的接入码）",
                });
            }
        }
        // ⑤ 事务内兑换（消费 code + 插 vkey + 审计，整提交或整回滚）。
        let (code_row, vk, secret) = admin.redeem_join_code(&code).await.map_err(map_redeem_err)?;
        // ⑥ profile 提示：revision 取兑换时点快照（无行 = 逻辑默认 1）；失败不阻断兑换（已提交）。
        let revision = admin
            .get_org_profile(&code_row.org_id)
            .await
            .ok()
            .flatten()
            .map(|r| r.revision)
            .unwrap_or(1);
        let profile_url = state
            .external_origin()
            .map(|o| format!("{}/v1/org/profile", o.trim_end_matches('/')));
        let org_name = admin
            .tree(&code_row.org_id)
            .await
            .ok()
            .and_then(|t| t.org)
            .map(|o| o.name)
            .unwrap_or_default();
        Ok((
            StatusCode::OK,
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({
                "org": {"id": code_row.org_id.0, "name": org_name},
                "seat": {
                    "virtual_key_id": vk.id.0,
                    "secret": secret,
                    "team_id": code_row.team_id.0,
                    "project_id": code_row.project_id.0,
                },
                "profile": {"url": profile_url, "revision": revision},
            })),
        )
            .into_response())
    }
    .await;
    out.unwrap_or_else(EnterpriseError::into_response)
}

// ───────────────────────── GET /v1/org/profile（契约 D5）─────────────────────────

/// `GET /v1/org/profile` —— 本 org 策略文档（认证 vkey 平面；D5）。
///
/// 必回响应头 `X-FFLO-Profile-Revision`（正整数；**本次文档的权威版本**，join 响应里的
/// revision 只是兑换时点提示）。正文 = 服务端存储的 JSONB 正则化字节（同 revision 逐字节相同）；
/// 无自定义行 → 逻辑默认 revision=1 的 `{"schemaVersion":1}`（**不入库**，plan D5）。
/// 本期不做 304/ETag（接入需要完整档案字节）。
pub async fn org_profile(State(state): State<AppState>, headers: HeaderMap) -> Response {
    const REVISION_HEADER: &str = "x-fflo-profile-revision";
    let out: Result<Response, EnterpriseError> = async move {
        // 鉴权与 whoami 同平面（x-api-key 优先 + 回落；passthrough → 401）。
        let ctx = resolve_vkey_tenant(&state, &headers)
            .await?
            .ok_or(EnterpriseError::Unauthorized)?;
        let admin = state
            .tenant_admin()
            .cloned()
            .ok_or(EnterpriseError::Unauthorized)?;
        let row =
            admin
                .get_org_profile(&ctx.org_id)
                .await
                .map_err(|_| EnterpriseError::Backend {
                    message: "策略档案读取失败，请稍后重试",
                })?;
        let (revision, body) = match row {
            Some(r) => (r.revision, r.document),
            // 逻辑默认档案：无岗位白名单、无上报要求——可读 ≠ 治理已生效（契约 D5）。
            None => (1, "{\"schemaVersion\":1}".to_string()),
        };
        let mut resp = (StatusCode::OK, body).into_response();
        resp.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/json"),
        );
        resp.headers_mut().insert(
            header::HeaderName::from_static(REVISION_HEADER),
            header::HeaderValue::from(revision),
        );
        Ok(resp)
    }
    .await;
    out.unwrap_or_else(EnterpriseError::into_response)
}

// ───────────────────────── POST /v1/audit/events（契约 D6）─────────────────────────

/// events 批量上限：正文 ≤1MiB（完整 UTF-8 JSON，含信封与链字段——客户端算限额的同一口径）。
const MAX_EVENTS_BODY_BYTES: usize = 1024 * 1024;
/// events 批量上限：≤1000 条（D6；两条超限都 413）。
const MAX_EVENTS_COUNT: usize = 1000;
/// ts/seq 安全整数上限（2^53−1；JS 侧 Number 精度边界，契约 D6）。
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// events@1 信封线形（顶层闭集；`deny_unknown_fields` 拒身份自报与未知键）。
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct EventsEnvelopeWire {
    #[serde(rename = "envelopeVersion")]
    envelope_version: String,
    #[serde(rename = "chainIdentity")]
    chain_identity: String,
    events: Vec<serde_json::Value>,
}

/// 单事件线形（闭集；链字段按模式在应用层判同有同无）。
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct EventWire {
    family: String,
    #[serde(rename = "payloadVersion")]
    payload_version: String,
    #[serde(rename = "positionId")]
    position_id: Option<String>,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
    seq: Option<u64>,
    hash: Option<String>,
    prev: Option<String>,
    payload: serde_json::Value,
}

/// sandbox-denied@1 事件载荷（canonical camelCase；截断在应用层做——截断不拒，D6）。
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SandboxPayloadWire {
    schema_version: u32,
    ts: u64,
    root_pid: u32,
    process: String,
    pid: u32,
    operation: String,
    #[serde(default)]
    detail: String,
    attributed: bool,
}

/// `sha256:` + 64 lowerhex 的原形校验（契约 D6：保留客户端原形，不另造去前缀口径）。
fn is_sha256_anchor(s: &str) -> bool {
    match s.strip_prefix("sha256:") {
        Some(hex) => hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        None => false,
    }
}

/// 校验 events 请求体 → 摄取行（身份四列取认证态快照）。所有拒绝为固定文案 400/413，
/// **不回显输入**（serde 错误可能含输入片段 → 只落 trace、不进回包）。
fn validate_events_body(
    body: &[u8],
    ctx: &TenantContext,
) -> Result<Vec<NewExternalEvent>, EnterpriseError> {
    if body.len() > MAX_EVENTS_BODY_BYTES {
        return Err(EnterpriseError::PayloadTooLarge);
    }
    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| EnterpriseError::InvalidRequest {
            message: "请求体不是合法 JSON",
        })?;
    let envelope: EventsEnvelopeWire =
        serde_json::from_value(value).map_err(|_| EnterpriseError::InvalidRequest {
            message: "envelope 形状不符（须为 envelopeVersion/chainIdentity/events 三键闭集）",
        })?;
    if envelope.envelope_version != "events@1" {
        return Err(EnterpriseError::InvalidRequest {
            message: "envelopeVersion 只接受 events@1",
        });
    }
    let seq_hash_mode = match envelope.chain_identity.as_str() {
        "none" => false,
        "seq-hash@1" => true,
        other => {
            let _ = other;
            return Err(EnterpriseError::InvalidRequest {
                message: "chainIdentity 只接受 none 或 seq-hash@1",
            });
        }
    };
    if envelope.events.is_empty() {
        return Err(EnterpriseError::InvalidRequest {
            message: "events 批次不能为空",
        });
    }
    if envelope.events.len() > MAX_EVENTS_COUNT {
        return Err(EnterpriseError::PayloadTooLarge);
    }
    let mut rows = Vec::with_capacity(envelope.events.len());
    for (i, ev) in envelope.events.iter().enumerate() {
        let wire: EventWire = serde_json::from_value(ev.clone()).map_err(|e| {
            tracing::debug!(index = i, error = %e, "events[i] 反序列化失败");
            EnterpriseError::InvalidRequest {
                message: "events[i] 形状不符（闭集字段见契约 D6）",
            }
        })?;
        if wire.family != "sandbox-denied" {
            return Err(EnterpriseError::UnsupportedPayload);
        }
        if wire.payload_version != "sandbox-denied@1" {
            return Err(EnterpriseError::UnsupportedPayload);
        }
        // 链三列：none 禁出现；seq-hash@1 三者必填且形状合法（同有同无另有 DB CHECK 兜底）。
        let chain = match (seq_hash_mode, &wire.seq, &wire.hash, &wire.prev) {
            (false, None, None, None) => None,
            (false, Some(_), _, _) | (false, _, Some(_), _) | (false, _, _, Some(_)) => {
                return Err(EnterpriseError::InvalidRequest {
                    message: "chainIdentity=none 时禁止携带 seq/hash/prev",
                });
            }
            (true, None, _, _) | (true, _, None, _) | (true, _, _, None) => {
                return Err(EnterpriseError::InvalidRequest {
                    message: "chainIdentity=seq-hash@1 时 seq/hash/prev 三者必填",
                });
            }
            (true, Some(seq), Some(hash), Some(prev)) => {
                if *seq == 0 || *seq > MAX_SAFE_INTEGER {
                    return Err(EnterpriseError::InvalidRequest {
                        message: "events[i].seq 须在 [1, 2^53-1]（安全整数）",
                    });
                }
                if !is_sha256_anchor(hash) || !is_sha256_anchor(prev) {
                    return Err(EnterpriseError::InvalidRequest {
                        message: "events[i].hash/prev 须为 sha256: + 64 位小写十六进制",
                    });
                }
                Some((*seq as i64, hash.clone(), prev.clone()))
            }
        };
        // 诊断标签：有界（≤256 char），不充当认证身份（org/vkey/team/project 全取自认证态）。
        for (label, v) in [
            ("positionId", &wire.position_id),
            ("sessionId", &wire.session_id),
        ] {
            if v.as_ref().is_some_and(|s| s.chars().count() > 256) {
                return Err(EnterpriseError::InvalidRequest {
                    message: "events[i] 诊断标签超长（positionId/sessionId 各 ≤256 字符）",
                });
            }
            let _ = label;
        }
        // 载荷：canonical camelCase 重排 + 客户端串按 Unicode 标量截 64/64/1024（截断不拒，D6）。
        let payload: SandboxPayloadWire = serde_json::from_value(wire.payload).map_err(|e| {
            tracing::debug!(index = i, error = %e, "events[i].payload 反序列化失败");
            EnterpriseError::InvalidRequest {
                message: "events[i].payload 形状不符（sandbox-denied@1 闭集）",
            }
        })?;
        if payload.schema_version != 1 {
            return Err(EnterpriseError::InvalidRequest {
                message: "events[i].payload.schemaVersion 只接受 1",
            });
        }
        if payload.ts > MAX_SAFE_INTEGER {
            return Err(EnterpriseError::InvalidRequest {
                message: "events[i].payload.ts 须为非负安全整数毫秒（≤2^53-1）",
            });
        }
        let canonical = json!({
            "schemaVersion": 1,
            "ts": payload.ts,
            "rootPid": payload.root_pid,
            "process": crate::ingress::ops::cap_chars(&payload.process, 64),
            "pid": payload.pid,
            "operation": crate::ingress::ops::cap_chars(&payload.operation, 64),
            "detail": crate::ingress::ops::cap_chars(&payload.detail, 1024),
            "attributed": payload.attributed,
        });
        rows.push(NewExternalEvent {
            virtual_key_id: ctx.virtual_key_id.0.clone(),
            team_id: ctx.team_id.0.clone(),
            project_id: ctx.project_id.0.clone(),
            family: "sandbox-denied".to_string(),
            payload_version: "sandbox-denied@1".to_string(),
            chain,
            client_position_id: wire.position_id,
            client_session_id: wire.session_id,
            payload: canonical.to_string(),
        });
    }
    Ok(rows)
}

/// `POST /v1/audit/events` —— events@1 批量摄取（契约 D6）。
///
/// 平面：vkey 鉴权（x-api-key 优先 + 回落，D1）→ **仅 RPM 闸**（审计写零 token 成本，TPM 不连坐，
/// 与旧 sandbox 端点同姿势）→ 体积/形状校验（400/413 固定文案）→ 单事务摄取 →
/// `202 {"accepted":N,"duplicates":K}`。存储故障 503——**绝不回成功确认**（D6 确认语义：
/// 202 只在持久化/去重完成后发出；客户端 C3 校验回体后才推进水位）。
/// P1 保存外部锚点、**不验链**（投影不可重算本地 hash；认证语义不做宣称）。
pub async fn audit_events(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let out: Result<Response, EnterpriseError> = async move {
        // ① 身份（fail-closed 401——本端点无 passthrough noop，区别旧 /v1/audit/sandbox）。
        let ctx = resolve_vkey_tenant(&state, &headers)
            .await?
            .ok_or(EnterpriseError::Unauthorized)?;
        // ② per-vkey RPM 防刷（与 audit_sandbox 同款差异化：RPM 拒、TPM 忽略）。
        if let Some(gate) = state.rate_limiter() {
            let rctx = RateLimitContext {
                vkey: ctx.virtual_key_id.clone(),
                estimated_tokens: 0,
            };
            if let RateLimitVerdict::Throttled {
                metric: RateMetric::Rpm,
                retry_after_secs,
            } = gate.check(&rctx).await
            {
                metrics::counter!(names::RATE_LIMITED_TOTAL, names::L_METRIC => "rpm").increment(1);
                return Err(EnterpriseError::RateLimited { retry_after_secs });
            }
        }
        // ③ 校验（413/400 固定文案，整批任何一条非法整批拒）。
        let rows = validate_events_body(&body, &ctx)?;
        // ④ 单事务摄取（seq-hash 去重兜底）；存储故障 503，绝不发成功确认。
        let admin = state
            .tenant_admin()
            .cloned()
            .ok_or(EnterpriseError::Backend {
                message: "摄取存储暂不可用，请稍后重试；水位不前进",
            })?;
        let (accepted, duplicates) = admin
            .ingest_external_events(&ctx.org_id, &rows)
            .await
            .map_err(|e| {
                tracing::warn!(error = %e, "audit_external_event 批量摄取失败（整批回滚）");
                EnterpriseError::Backend {
                    message: "摄取存储暂不可用，请稍后重试；本批未被保存",
                }
            })?;
        // ⑤ 确认语义：N+K == 输入条数（store 恒等式）；客户端据此推进水位。
        debug_assert_eq!(accepted + duplicates, rows.len() as u64);
        Ok((
            StatusCode::ACCEPTED,
            Json(json!({
                "accepted": accepted,
                "duplicates": duplicates,
            })),
        )
            .into_response())
    }
    .await;
    out.unwrap_or_else(EnterpriseError::into_response)
}
