//! `GET /v1/whoami`（企业 P1 plan D2）+ ops 鉴权回落矩阵（plan D1）离线 router 测试。
//!
//! 无 DB：mock [`TenantResolver`] 经 `build_router` + `oneshot` 打端点。覆盖：
//! - D2 身份四字段形状（全取自认证态 `TenantContext`，不查用量账本、无秘密字段）；
//! - D1 错误平面：passthrough 401 / 缺与无效 key 401 / 停用 403 / 解析后端故障 503，
//!   信封为固定 `{"error":{message,type,code}}`（`code` 供桌面映射）；
//! - D1 鉴权矩阵：x-api-key 首选序（x-api-key → Bearer → x-goog-api-key）、多头并存先命中非空头胜、
//!   **首选凭据无效不换头重试**、空头视作未带。
//!
//! 凭证红线：不含真实 key，明文一律测试占位串。

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use fflocore_audit::{AuditError, AuditEvent, AuditSink};
use fflocore_gateway::app::build_router;
use fflocore_gateway::auth::{AuthError, TenantContext, TenantResolver};
use fflocore_gateway::state::AppState;
use fflocore_types::{OrgId, ProjectId, TeamId, VirtualKeyId};
use serde_json::Value;
use tower::ServiceExt;

// ───────────────────────── 共用支撑 ─────────────────────────

/// 本地 no-op 审计 sink（whoami 不经审计，仅装配占位；仿 `audit_ingest.rs` 的 Capturing 简化）。
struct NullAuditSink;

#[async_trait]
impl AuditSink for NullAuditSink {
    async fn record(&self, _ev: AuditEvent) -> Result<(), AuditError> {
        Ok(())
    }
}

/// mock 解析器：`vk-good` → 固定 org 的 ctx；`vk-disabled` → `Disabled`；`vk-backend` → `Backend`；
/// 其余（含 `vk-decoy`）→ `Invalid`。记录每次 `resolve` 收到的明文（供「多头谁胜」断言，不入日志）。
struct WhoamiResolver {
    seen: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl TenantResolver for WhoamiResolver {
    async fn resolve(&self, raw_key: &str) -> Result<TenantContext, AuthError> {
        self.seen.lock().unwrap().push(raw_key.to_string());
        match raw_key {
            "vk-good" => Ok(TenantContext {
                org_id: OrgId("org-acme".into()),
                team_id: TeamId("team-eng".into()),
                project_id: ProjectId("proj-core".into()),
                virtual_key_id: VirtualKeyId("vk-42".into()),
                allowed_models: Arc::new(vec![]),
            }),
            "vk-disabled" => Err(AuthError::Disabled),
            "vk-backend" => Err(AuthError::Backend("pg unreachable".into())),
            _ => Err(AuthError::Invalid),
        }
    }
}

fn resolver() -> Arc<WhoamiResolver> {
    Arc::new(WhoamiResolver {
        seen: Arc::new(Mutex::new(Vec::new())),
    })
}

fn app_with(resolver: Option<Arc<dyn TenantResolver>>) -> axum::Router {
    build_router(AppState::with_resolver_and_audit(
        resolver,
        Arc::new(NullAuditSink),
    ))
}

/// GET /v1/whoami，可选拨出的鉴权头（键为小写头名）。
fn get_req(headers: &[(&str, &str)]) -> Request<Body> {
    let mut b = Request::builder().method("GET").uri("/v1/whoami");
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    b.body(Body::empty()).unwrap()
}

/// 发请求并取回 (状态, JSON body)。
async fn send(app: axum::Router, req: Request<Body>) -> (StatusCode, Value) {
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, v)
}

/// D1 固定错误信封断言：三键齐、message 非空、status/type/code 符合预期。
fn assert_error_envelope(v: &Value, expect_code: &str, expect_status: u16) {
    let err = v
        .get("error")
        .unwrap_or_else(|| panic!("应为 {{\"error\":{{…}}}} 信封，实得 {v}"));
    assert!(
        err["message"].as_str().is_some_and(|m| !m.is_empty()),
        "message 应为非空串，实得 {err}"
    );
    assert!(err["type"].as_str().is_some(), "type 应为串，实得 {err}");
    assert_eq!(
        err["code"].as_str(),
        Some(expect_code),
        "code 供桌面映射，实得 {err}"
    );
    assert!(
        v.get("org_id").is_none() && v.get("virtual_key_id").is_none(),
        "错误面不携带身份字段，实得 {v}"
    );
    // Anthropic/其它协议信封不用于新端点：顶层无 "type":"error" 的旧形状。
    assert_ne!(v.get("type").and_then(Value::as_str), Some("error"));
    let _ = expect_status; // 状态断言在各用例处完成，这里只查信封形状
}

// ───────────────────────── D2：身份四字段 ─────────────────────────

#[tokio::test]
async fn returns_identity_fields_from_authenticated_context() {
    let r = resolver();
    let app = app_with(Some(r.clone()));
    let (status, v) = send(app, get_req(&[("x-api-key", "vk-good")])).await;
    assert_eq!(status, StatusCode::OK);
    // 四字段全取自 TenantContext；无秘密字段、无 usage 摘要（D2：不查账本）。
    assert_eq!(v["org_id"], "org-acme", "org_id → 桌面 org.json.org.id");
    assert_eq!(
        v["virtual_key_id"], "vk-42",
        "virtual_key_id → 桌面 org.json.seat.id"
    );
    assert_eq!(v["team_id"], "team-eng");
    assert_eq!(v["project_id"], "proj-core");
    assert!(
        v.get("secret").is_none() && v.get("summary").is_none(),
        "身份端点不回秘密/用量，实得 {v}"
    );
    // 白名单非闸（本 ctx allowed_models 为空/非空都不影响 whoami 可用）。
    assert_eq!(
        r.seen.lock().unwrap().last().map(String::as_str),
        Some("vk-good")
    );
}

// ───────────────────────── D1：错误平面 ─────────────────────────

#[tokio::test]
async fn passthrough_no_resolver_is_401_fail_closed() {
    // whoami 无 noop 语义（区别旧 sandbox 的 202 noop）：未配租户库也 401（D1 错误平面表）。
    let app = app_with(None);
    let (status, v) = send(app, get_req(&[("x-api-key", "whatever")])).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_error_envelope(&v, "invalid_api_key", 401);
}

#[tokio::test]
async fn missing_or_invalid_key_is_401() {
    let app = app_with(Some(resolver()));
    // 缺 key（配库）→ fail-closed 401。
    let (status, v) = send(app.clone(), get_req(&[])).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_error_envelope(&v, "invalid_api_key", 401);
    // 无效 key → 401。
    let (status, v) = send(app, get_req(&[("x-api-key", "vk-bad")])).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_error_envelope(&v, "invalid_api_key", 401);
}

#[tokio::test]
async fn disabled_key_is_403_forbidden() {
    let app = app_with(Some(resolver()));
    let (status, v) = send(app, get_req(&[("x-api-key", "vk-disabled")])).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "停用 vkey → 403（D1）");
    assert_error_envelope(&v, "forbidden", 403);
}

#[tokio::test]
async fn resolver_backend_failure_is_503() {
    let app = app_with(Some(resolver()));
    let (status, v) = send(app, get_req(&[("x-api-key", "vk-backend")])).await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "解析后端故障 → 503"
    );
    assert_error_envelope(&v, "backend_error", 503);
    // detail（"pg unreachable"）不进回包（D1：内部细节不外泄）。
    assert!(
        !v.to_string().contains("pg unreachable"),
        "后端故障细节不得外泄，实得 {v}"
    );
}

// ───────────────────────── D1：鉴权头回落矩阵 ─────────────────────────

#[tokio::test]
async fn x_api_key_wins_when_both_headers_present() {
    let r = resolver();
    let app = app_with(Some(r.clone()));
    // 双头并存：x-api-key（首选）先命中 → 胜；Bearer 里的 decoy 不被尝试。
    let (status, _) = send(
        app,
        get_req(&[
            ("x-api-key", "vk-good"),
            ("authorization", "Bearer vk-decoy"),
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "首选头命中即用，其余头不看");
    assert_eq!(
        r.seen.lock().unwrap().last().map(String::as_str),
        Some("vk-good"),
        "解析器收到的应是 x-api-key 的值"
    );
}

#[tokio::test]
async fn bearer_only_falls_back_and_hits() {
    let app = app_with(Some(resolver()));
    let (status, v) = send(app, get_req(&[("authorization", "Bearer vk-good")])).await;
    assert_eq!(status, StatusCode::OK, "仅 Bearer → 回落命中（D1 扩鉴权）");
    assert_eq!(v["virtual_key_id"], "vk-42");
}

#[tokio::test]
async fn goog_api_key_only_falls_back_and_hits() {
    let app = app_with(Some(resolver()));
    let (status, _) = send(app, get_req(&[("x-goog-api-key", "vk-good")])).await;
    assert_eq!(status, StatusCode::OK, "仅 x-goog-api-key → 回落命中");
}

#[tokio::test]
async fn invalid_preferred_header_does_not_retry_other_header() {
    let r = resolver();
    let app = app_with(Some(r.clone()));
    // 首选（x-api-key）携**无效**凭据、Bearer 携有效凭据：先命中的非空头胜，无效即 401，
    // **不换另一把继续试**（D1 回归点——防「多头发一把备用 key 绕停用」）。
    let (status, v) = send(
        app,
        get_req(&[
            ("x-api-key", "vk-decoy"),
            ("authorization", "Bearer vk-good"),
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_error_envelope(&v, "invalid_api_key", 401);
    assert_eq!(
        r.seen.lock().unwrap().as_slice(),
        ["vk-decoy"],
        "只解析了首选头的凭据，未回落重试"
    );
}

#[tokio::test]
async fn empty_preferred_header_treated_as_absent_falls_back() {
    let app = app_with(Some(resolver()));
    // 空头视作未带（parse_credential filter 空串）→ 回落 Bearer。
    let (status, _) = send(
        app,
        get_req(&[("x-api-key", ""), ("authorization", "Bearer vk-good")]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "空头不占首选位，回落应命中");
}

#[tokio::test]
async fn disabled_via_fallback_header_is_still_403() {
    let app = app_with(Some(resolver()));
    // 回落命中的凭据同样走完整解析（停用 → 403），不因「回落头」放松平面。
    let (status, v) = send(app, get_req(&[("authorization", "Bearer vk-disabled")])).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_error_envelope(&v, "forbidden", 403);
}
