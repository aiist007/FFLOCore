//! `ingress::auth` —— 入站鉴权收口（L0 租户解析，P2a.2）：VirtualKey 头提取/解析、authorize 闸、
//! 请求 id 消毒，及 AuthError/CredentialError → IngressError 映射。（区别于 `crate::auth` 的租户
//! 解析器本体——本模块是 ingress 侧的编排。）从 ingress.rs 按域拆出（纯移动，无逻辑变更）。
use super::*;

// ───────────────────────── 鉴权（L0 租户解析，P2a.2） ─────────────────────────

// `AuthScheme`（Bearer / x-api-key / x-goog-api-key）已上提到 `fflocore-types` 共用：
// ingress 解析入站 VirtualKey 头 + discovery 探测器注入上游鉴权头，消除重复（见 use 段）。

/// L0 鉴权收口（P2a.2，取代 P1 仅记 scheme 的 `auth_tags`）：
///
/// 1. 取出入站 VirtualKey 明文 + 记 `auth_scheme` 归因 tag（**不记密钥值**）；
/// 2. 配了租户库（`tenant_resolver` 为 `Some`）→ **fail-closed**：必须带 key 且能解析；据
///    [`TenantContext`](crate::auth::TenantContext) 校验 `disabled` / `allowed_models`，注入
///    org/team/project 归因 tag。无效 401、停用 / 越权 403、后端故障 503；
/// 3. 未配租户库（`None`）→ passthrough（骨架 / dev，与 P1 一致），仅保留 scheme tag、不校验。
///
/// P2a.3：解析成功时 surface `OrgId`，注入位据此经 `resolve_credentials` 填 `KernelRequest.credentials`。
///
/// P3a.2：`authorize` 子 span（挂在请求 span 下，便于追踪鉴权耗时/失败）。
#[tracing::instrument(name = "authorize", skip_all, fields(model = %model))]
pub(crate) async fn authorize(
    state: &AppState,
    headers: &HeaderMap,
    scheme: AuthScheme,
    model: &str,
) -> Result<(HashMap<String, String>, Option<TenantContext>), IngressError> {
    let mut tags = HashMap::new();
    // 协议「首选」鉴权头优先、未命中回落其余合法制式（一把 vkey 通吃四协议，详见 [`extract_credential`]）；
    // auth_scheme 归因 tag 记**实际命中**的制式（不记密钥值）。
    let credential = extract_credential(headers, scheme);
    if let Some((_, matched)) = &credential {
        tags.insert("auth_scheme".to_string(), matched.as_str().to_string());
    }
    // P2a.3：补 model 归因 tag（无条件——每次推理带 model 维度，利于 L5 聚合）。
    tags.insert("model".to_string(), model.to_string());

    // 未配租户库：passthrough（保持 P1 行为，离线测试基线不破）；无 org → 不注入凭证。
    let Some(resolver) = state.tenant_resolver() else {
        return Ok((tags, None));
    };

    // 配了租户库 → fail-closed：缺 key 即 401，绝不放行。
    let Some((raw, _)) = credential else {
        metrics::counter!(names::AUTH_FAILURES_TOTAL, names::L_REASON => "missing").increment(1);
        return Err(IngressError::Unauthorized);
    };
    let ctx = match resolver.resolve(&raw).await {
        Ok(ctx) => ctx,
        Err(e) => {
            // AuthError → IngressError（401 / 403 / 503）；先记 reason 细分。
            let reason = match &e {
                AuthError::Invalid => "invalid",
                AuthError::Disabled => "disabled",
                AuthError::Backend(_) => "backend",
            };
            metrics::counter!(names::AUTH_FAILURES_TOTAL, names::L_REASON => reason).increment(1);
            return Err(e.into());
        }
    };
    if !ctx.allows_model(model) {
        metrics::counter!(names::AUTH_FAILURES_TOTAL, names::L_REASON => "forbidden").increment(1);
        return Err(IngressError::Forbidden(
            "模型不在该 VirtualKey 的 allowed_models 白名单内",
        ));
    }

    // 载租户上下文：注入归因 tag（org/team/project）+ surface 完整 TenantContext（P2b.2 vkey 贯通：
    // 注入位据 org 解析凭证 P2a.3；前置闸 + 账本据 team/project/vkey 归因 P2b.2）。
    tags.insert("org".to_string(), ctx.org_id.0.clone());
    tags.insert("team".to_string(), ctx.team_id.0.clone());
    tags.insert("project".to_string(), ctx.project_id.0.clone());
    Ok((tags, Some(ctx)))
}

/// 鉴权失败分类 → 入口错误（HTTP 状态在 [`IngressError::parts`]；逐协议信封 type 在各协议映射函数）。
impl From<AuthError> for IngressError {
    fn from(e: AuthError) -> Self {
        match e {
            AuthError::Invalid => IngressError::Unauthorized,
            AuthError::Disabled => IngressError::Forbidden("VirtualKey 已停用"),
            AuthError::Backend(detail) => IngressError::AuthBackend(detail),
        }
    }
}

impl From<CredentialError> for IngressError {
    fn from(e: CredentialError) -> Self {
        match e {
            // 后端真故障 → 503 fail-closed（F0，detail 仅入 trace、不外泄）。
            CredentialError::Backend(inner) => IngressError::CredentialBackend(inner.to_string()),
            // BYOK 强制 + 无自有凭证 → 403（数据驻留口径；拒绝回落共享 key）。
            CredentialError::ByokRequired => IngressError::Forbidden(
                "BYOK 强制：该组织未配置自有上游凭证，请在控制台为该组织配置后重试",
            ),
        }
    }
}

/// 取入站 VirtualKey：协议「首选」鉴权头优先，未命中再回落其余合法制式（Bearer / x-api-key /
/// x-goog-api-key）。返回实际命中的 [`AuthScheme`] 供归因 tag（**不记密钥值**）。
///
/// 网关以单一 vkey 通吃四协议（见 [`parse_any_credential`] 同款理念）：客户端用哪种合法头携带
/// vkey 都应放行，否则会出现「同一把 key、换个头就 401」的错配——典型如 Anthropic 原生入口首选
/// `x-api-key`，但经 `ANTHROPIC_AUTH_TOKEN` 配置的客户端（如 cc-switch 的 claude-desktop 入口）
/// 发的是 `Authorization: Bearer`，旧逻辑只读首选头便误判为「缺 key」→ 401。
///
/// 首选头优先以保留归因语义与既有「双头并存时谁胜」行为（首选命中即返回、不看其余）。
pub(crate) fn extract_credential(
    headers: &HeaderMap,
    preferred: AuthScheme,
) -> Option<(String, AuthScheme)> {
    // 固定回落顺序；数组里重复的 preferred 再试一次无害（parse_credential 幂等且廉价）。
    for scheme in [
        preferred,
        AuthScheme::Bearer,
        AuthScheme::ApiKey,
        AuthScheme::GoogApiKey,
    ] {
        if let Some(raw) = parse_credential(headers, &scheme) {
            return Some((raw, scheme));
        }
    }
    None
}

/// 按制式归一化提取 VirtualKey（L0 职责）。空串视作未带。
pub(crate) fn parse_credential(headers: &HeaderMap, scheme: &AuthScheme) -> Option<String> {
    match scheme {
        AuthScheme::Bearer => headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer "))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        AuthScheme::ApiKey => header_str(headers, "x-api-key"),
        AuthScheme::GoogApiKey => header_str(headers, "x-goog-api-key"),
    }
}

/// 任一制式鉴权头取 VirtualKey 明文（Bearer → x-api-key → x-goog-api-key，先命中者胜）。
/// 一把 vkey 通吃四协议，供模型发现与 genmedia 端点复用。
pub(crate) fn parse_any_credential(headers: &HeaderMap) -> Option<String> {
    parse_credential(headers, &AuthScheme::Bearer)
        .or_else(|| parse_credential(headers, &AuthScheme::ApiKey))
        .or_else(|| parse_credential(headers, &AuthScheme::GoogApiKey))
}

fn header_str(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
}

/// 读并净化客户端 `x-request-id`（审计 MED #6）：默认（非 OTLP）部署下它会成为留存 trace_id 并进而拼入
/// S3 对象 key（见 fflocore-retention sink）；客户端可塞 `../`、`/` 等路径字符。这里在入口就把它约束到
/// 安全字符集（仅 `[A-Za-z0-9_-]`，其余→`_`），从源头掐断路径穿越（sink 侧另有同款净化做纵深防御）。
pub(crate) fn safe_request_id(headers: &HeaderMap) -> Option<String> {
    header_str(headers, REQUEST_ID_HEADER).map(|s| {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    })
}
