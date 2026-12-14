//! P2b.5 admin-auth 门集成测试（离线，仿 admin.rs 既有 `oneshot` HTTP 测试）。
//!
//! 证：未配 `FFLOCORE_ADMIN_TOKEN` → `/admin/*` 全拒 403（默认关）；配了 → 错 token 401 / 对 token 放行。

use axum::body::Body;
use axum::http::{Request, StatusCode};
use fflocore_config::GatewayConfig;
use fflocore_gateway::app::build_router;
use fflocore_gateway::state::AppState;
use tower::ServiceExt;

/// 构造一个仅按 admin token 配置变化的测试 app（无内核、无租户、无库）。
/// 用 `bootstrap`（集成测试可见，区别 `#[cfg(test)]` 的 `with_kernel_*`）：仅配 admin token，
/// 不配 DATABASE_URL/TZ_CONFIG → 全程离线、无网络、无库依赖。
async fn test_app_with_admin_token(token: Option<&str>) -> axum::Router {
    let config = GatewayConfig {
        admin_token: token.map(|t| t.to_string()),
        ..GatewayConfig::default()
    };
    build_router(AppState::bootstrap(&config).await)
}

/// 构造带 per-role token 的测试 app（RBAC，ADR 0009 → 0014）：经 `GatewayConfig` 注入各角色 token。
/// 委托 [`test_app_full`]（不配 break-glass）。
async fn test_app_with_roles(
    auditor: Option<&str>,
    operator: Option<&str>,
    superadmin: Option<&str>,
) -> axum::Router {
    test_app_full(auditor, operator, superadmin, None).await
}

/// 构造带**全部**角色 token 的测试 app（RBAC，ADR 0014）。`_content_read` 仅为调用方兼容保留并忽略——
/// 静态 content-read token 已废弃（migration 0015，内容读改走审批动态 break-glass key）。
async fn test_app_full(
    auditor: Option<&str>,
    operator: Option<&str>,
    superadmin: Option<&str>,
    _content_read: Option<&str>,
) -> axum::Router {
    let config = GatewayConfig {
        admin_token_auditor: auditor.map(str::to_string),
        admin_token_operator: operator.map(str::to_string),
        admin_token_superadmin: superadmin.map(str::to_string),
        ..GatewayConfig::default()
    };
    build_router(AppState::bootstrap(&config).await)
}

/// `<METHOD> <uri>`，可选带 `Authorization` 头。
fn req(method: &str, uri: &str, authorization: Option<&str>) -> Request<Body> {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(a) = authorization {
        b = b.header("authorization", a);
    }
    b.body(Body::empty()).unwrap()
}

/// POST /admin/reload，可选带 `Authorization` 头。
fn req_post(uri: &str, authorization: Option<&str>) -> Request<Body> {
    req("POST", uri, authorization)
}

/// DELETE（GDPR 超管 tier 路由），可选带 `Authorization` 头。
fn req_delete(uri: &str, authorization: Option<&str>) -> Request<Body> {
    req("DELETE", uri, authorization)
}

#[tokio::test]
async fn admin_unconfigured_rejects_403() {
    let app = test_app_with_admin_token(None).await;
    let resp = app.oneshot(req_post("/admin/reload", None)).await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "未配 admin token → /admin/* 全拒 403（默认关）"
    );
}

#[tokio::test]
async fn admin_wrong_token_401() {
    let app = test_app_with_admin_token(Some("secret")).await;
    let resp = app
        .oneshot(req_post("/admin/reload", Some("Bearer nope")))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "错 token → 401");
}

#[tokio::test]
async fn admin_missing_header_when_configured_401() {
    let app = test_app_with_admin_token(Some("secret")).await;
    let resp = app.oneshot(req_post("/admin/reload", None)).await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "配了 token 但请求无 Authorization 头 → 401"
    );
}

#[tokio::test]
async fn admin_correct_token_passes_auth() {
    let app = test_app_with_admin_token(Some("secret")).await;
    let resp = app
        .oneshot(req_post("/admin/reload", Some("Bearer secret")))
        .await
        .unwrap();
    // 放行后到达 handler：无 FFLOCORE_TZ_CONFIG → 409（NotConfigured）。关键是**不**被门拦成 401/403。
    assert_ne!(resp.status(), StatusCode::UNAUTHORIZED, "对 token 不应 401");
    assert_ne!(resp.status(), StatusCode::FORBIDDEN, "对 token 不应 403");
    assert_eq!(
        resp.status(),
        StatusCode::CONFLICT,
        "放行至 reload handler、无配置源 → 409"
    );
}

/// AC10：P5.2a 导出端点受 admin 门保护（ADR 0014：导出=元数据/聚合，归低敏只读基线 ReadCatalog）——
/// 无 token / 未配 token 全拒。
#[tokio::test]
async fn export_endpoint_is_auth_gated() {
    // 配了 token 但请求无 Authorization → 401（auth 门在 handler 前）。
    let app = test_app_with_admin_token(Some("secret")).await;
    let resp = app
        .oneshot(req("GET", "/admin/retention/acme/export", None))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "配了 token 但无 Authorization → 401（导出受 admin 门保护）"
    );

    // 未配 admin token → /admin/* 全拒 403（默认关）。
    let app = test_app_with_admin_token(None).await;
    let resp = app
        .oneshot(req("GET", "/admin/retention/acme/export", None))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "未配 admin token → 导出全拒 403"
    );
}

#[tokio::test]
async fn non_admin_route_unaffected_by_gate() {
    // 门只挂 /admin/*：/healthz 不受影响（即便未配 admin token 也 200）。
    let app = test_app_with_admin_token(None).await;
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "/healthz 不受 admin 门影响");
}

// ---- RBAC 角色矩阵（ADR 0009 → 0014 能力表）：运维/超管最小权限分级 ----

#[tokio::test]
async fn operator_can_reach_operator_tier_route() {
    // operator token 打运维 tier（/admin/reload）→ 不被拦（放行至 handler，无配置源 → 409）。
    let app = test_app_with_roles(None, Some("op"), None).await;
    let resp = app
        .oneshot(req_post("/admin/reload", Some("Bearer op")))
        .await
        .unwrap();
    assert_ne!(resp.status(), StatusCode::UNAUTHORIZED, "operator 不应 401");
    assert_ne!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "operator 可达运维 tier、不应 403"
    );
}

#[tokio::test]
async fn operator_denied_on_superadmin_tier_route() {
    // operator token 打 GDPR 删除（超管 tier）→ 403 最小权限（运维不可越权删数据）。
    let app = test_app_with_roles(None, Some("op"), None).await;
    let resp = app
        .oneshot(req_delete("/admin/retention/acme", Some("Bearer op")))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "operator 打 GDPR 删除 → 403（角色不足）"
    );
}

#[tokio::test]
async fn superadmin_can_reach_superadmin_tier_route() {
    let app = test_app_with_roles(None, None, Some("su")).await;
    let resp = app
        .oneshot(req_delete("/admin/retention/acme", Some("Bearer su")))
        .await
        .unwrap();
    assert_ne!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "superadmin 不应 401"
    );
    assert_ne!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "superadmin 可达 GDPR 删除、不应 403"
    );
}

#[tokio::test]
async fn superadmin_also_reaches_operator_tier_route() {
    // 能力超集：superadmin 授予 Operate → 可达运维路由（ADR 0014 能力表，非单调阶梯）。
    let app = test_app_with_roles(None, None, Some("su")).await;
    let resp = app
        .oneshot(req_post("/admin/reload", Some("Bearer su")))
        .await
        .unwrap();
    assert_ne!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "superadmin 可达运维路由"
    );
}

#[tokio::test]
async fn auditor_denied_on_operator_tier_route() {
    // auditor 无 Operate 能力 → 运维路由 403（可鉴权但无授权，ADR 0014 能力表）。
    let app = test_app_with_roles(Some("aud"), None, None).await;
    let resp = app
        .oneshot(req_post("/admin/reload", Some("Bearer aud")))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "auditor 打运维 tier → 403（角色不足）"
    );
}

#[tokio::test]
async fn legacy_single_token_acts_as_superadmin() {
    // 向后兼容：旧 FFLOCORE_ADMIN_TOKEN → superadmin → 可达 GDPR 删除（现有单 token 部署升级后行为不变）。
    let app = test_app_with_admin_token(Some("legacy")).await;
    let resp = app
        .oneshot(req_delete("/admin/retention/acme", Some("Bearer legacy")))
        .await
        .unwrap();
    assert_ne!(resp.status(), StatusCode::UNAUTHORIZED, "旧 token 不应 401");
    assert_ne!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "旧单 token = superadmin、可达 GDPR 删除"
    );
}

#[tokio::test]
async fn wrong_token_on_superadmin_tier_401() {
    let app = test_app_with_roles(None, None, Some("su")).await;
    let resp = app
        .oneshot(req_delete("/admin/retention/acme", Some("Bearer nope")))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "错 token → 401");
}

#[tokio::test]
async fn unconfigured_rejects_superadmin_tier_403() {
    // 未配任何 admin token → 超管 tier 也全拒 403（fail-closed 不变）。
    let app = test_app_with_roles(None, None, None).await;
    let resp = app
        .oneshot(req_delete("/admin/retention/acme", Some("Bearer whatever")))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "未配 token → /admin/* 全拒 403"
    );
}

// ---- 审计能力（ReadAudit，ADR 0014）：只读 GET /admin/audit/{org} ----

/// GET /admin/audit/{org}，可选带 `Authorization` 头。
fn req_get(uri: &str, authorization: Option<&str>) -> Request<Body> {
    req("GET", uri, authorization)
}

#[tokio::test]
async fn auditor_can_reach_audit_route() {
    // auditor token 打审计日志 → 不被门拦（放行至 handler；无 DATABASE_URL → 409，非 401/403）。
    let app = test_app_with_roles(Some("aud"), None, None).await;
    let resp = app
        .oneshot(req_get("/admin/audit/acme", Some("Bearer aud")))
        .await
        .unwrap();
    assert_ne!(resp.status(), StatusCode::UNAUTHORIZED, "auditor 不应 401");
    assert_ne!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "auditor 可达审计日志、不应 403"
    );
    assert_eq!(
        resp.status(),
        StatusCode::CONFLICT,
        "放行至 handler、无审计存储 → 409"
    );
}

#[tokio::test]
async fn operator_denied_on_audit_route() {
    // 用户拍板：运维退出组织治理——移除 Operator 的 ReadAudit → 审计日志 403（审计归 auditor/owner/超管）。
    let app = test_app_with_roles(None, Some("op"), None).await;
    let resp = app
        .oneshot(req_get("/admin/audit/acme", Some("Bearer op")))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "operator 不再可读审计日志（read_audit 已移除）"
    );
}

#[tokio::test]
async fn superadmin_also_reaches_audit_route() {
    let app = test_app_with_roles(None, None, Some("su")).await;
    let resp = app
        .oneshot(req_get("/admin/audit/acme", Some("Bearer su")))
        .await
        .unwrap();
    assert_ne!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "superadmin 可达审计日志（能力超集）"
    );
}

#[tokio::test]
async fn wrong_token_on_audit_route_401() {
    let app = test_app_with_roles(Some("aud"), None, None).await;
    let resp = app
        .oneshot(req_get("/admin/audit/acme", Some("Bearer nope")))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "错 token → 401");
}

#[tokio::test]
async fn unconfigured_rejects_audit_route_403() {
    // 未配任何 admin token → 只读审计 tier 也全拒 403（fail-closed 不变）。
    let app = test_app_with_roles(None, None, None).await;
    let resp = app
        .oneshot(req_get("/admin/audit/acme", Some("Bearer whatever")))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "未配 token → 审计 tier 也 403（默认关）"
    );
}

// ---- ADR 0014 D4（删 Finance 后）：看钱能力（ReadFinance）归审计只读监督 + 运维 + Owner + 超管 ----

#[tokio::test]
async fn auditor_can_read_money_routes() {
    // 删 Finance 后：审计成为独立只读监督方，看用量/成本/对账/预算（纯只读）→ 不被门拦（非 401/403）。
    let app = test_app_with_roles(Some("aud"), None, None).await;
    for uri in [
        "/admin/usage/acme",
        "/admin/cost/acme",
        "/admin/reconcile/acme",
        "/admin/budgets/acme",
        "/admin/logs/acme",
    ] {
        let resp = app
            .clone()
            .oneshot(req_get(uri, Some("Bearer aud")))
            .await
            .unwrap();
        assert_ne!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "审计不应 401: {uri}"
        );
        assert_ne!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "审计只读看钱、不应 403: {uri}"
        );
    }
}

#[tokio::test]
async fn auditor_denied_on_content_and_write() {
    // 审计是**纯只读**监督：不读留存内容（须 break-glass）、不做运维写。
    let app = test_app_with_roles(Some("aud"), None, None).await;
    let content = app
        .clone()
        .oneshot(req_get(
            "/admin/retention/acme/t-1/replay",
            Some("Bearer aud"),
        ))
        .await
        .unwrap();
    assert_eq!(
        content.status(),
        StatusCode::FORBIDDEN,
        "审计读留存内容 → 403（须 break-glass）"
    );
    let write = app
        .oneshot(req_post("/admin/reload", Some("Bearer aud")))
        .await
        .unwrap();
    assert_eq!(
        write.status(),
        StatusCode::FORBIDDEN,
        "审计做运维写 → 403（纯只读监督）"
    );
}

#[tokio::test]
async fn operator_can_read_money_routes() {
    // 运维是财务的超集（管单租户结构需读预算/成本）→ 可读钱路由（非 403）。
    let app = test_app_with_roles(None, Some("op"), None).await;
    let resp = app
        .oneshot(req_get("/admin/budgets/acme", Some("Bearer op")))
        .await
        .unwrap();
    assert_ne!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "运维可读预算（财务能力的超集）"
    );
}

// ---- ADR 0014 D-PRIV → migration 0015：留存**内容**读取走 break-glass ----
// 内容读取**不再是任何常驻角色（含 superadmin）的默认能力**，且**静态 content-read token 已废弃**——平台读
// 租户内容须经「请求 → Owner 审批 → 拿动态 bgk_ key」。离线 app（无 tenant_admin/无 key）下内容读一律 401/403。

#[tokio::test]
async fn head_on_content_route_same_gate_as_get() {
    // axum get() 同时服务 HEAD → HEAD 必须与 GET 同门（codex review P2，防 HEAD 落 fail-closed Admin 致 500）。
    let app = test_app_full(None, None, Some("su"), None).await;
    // 超管 HEAD 内容 → 403（D-PRIV，同 GET；非 500）。
    let su = app
        .clone()
        .oneshot(req("HEAD", "/admin/retention/acme", Some("Bearer su")))
        .await
        .unwrap();
    assert_eq!(
        su.status(),
        StatusCode::FORBIDDEN,
        "超管 HEAD 内容 → 403（同 GET）"
    );
    // 非角色 bearer（无 break-glass key、无 tenant_admin）→ 401（静态内容读 token 已废弃，migration 0015）。
    let other = app
        .oneshot(req(
            "HEAD",
            "/admin/retention/acme",
            Some("Bearer not-a-role"),
        ))
        .await
        .unwrap();
    assert_eq!(
        other.status(),
        StatusCode::UNAUTHORIZED,
        "非角色 bearer 无 break-glass key → 401（非 500）"
    );
}

#[tokio::test]
async fn deprecated_static_content_read_token_no_longer_grants() {
    // migration 0015：静态 content-read token 已废弃。任意非角色 bearer 打内容端点 → 401（无 break-glass key、
    // 无 tenant_admin），绝不再「凭一把静态 token 裸看」。内容读须经请求→Owner 审批→拿动态 bgk_ key。
    let app = test_app_full(None, None, Some("su"), None).await;
    for uri in [
        "/admin/retention/acme",
        "/admin/retention/acme/t-1",
        "/admin/retention/acme/t-1/replay",
    ] {
        let resp = app
            .clone()
            .oneshot(req_get(uri, Some("Bearer formerly-content-read")))
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "废弃的静态内容读 token → 401: {uri}"
        );
    }
}

#[tokio::test]
async fn superadmin_denied_content_read_without_break_glass() {
    // D-PRIV 核心：含 superadmin 在内的任何**角色** token，无 content-read token 一律 403（不自动穿过）。
    // 同时配了 break-glass token（证明门是「需 break-glass」而非「未配」），但超管未持它。
    let app = test_app_full(None, None, Some("su"), Some("cr")).await;
    for uri in [
        "/admin/retention/acme",
        "/admin/retention/acme/t-1",
        "/admin/retention/acme/t-1/replay",
    ] {
        let resp = app
            .clone()
            .oneshot(req_get(uri, Some("Bearer su")))
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "超管无 break-glass 读内容 → 403（D-PRIV）: {uri}"
        );
    }
}

#[tokio::test]
async fn legacy_single_token_denied_content_read() {
    // 向后兼容的唯一刻意变化：旧单 token（=superadmin）也读不了留存内容（须另配 break-glass）。
    let app = test_app_with_admin_token(Some("legacy")).await;
    let resp = app
        .oneshot(req_get(
            "/admin/retention/acme/t-1/replay",
            Some("Bearer legacy"),
        ))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "旧单 token 读内容 → 403（D-PRIV 安全修复；删除等强权仍可，见 legacy_single_token_acts_as_superadmin）"
    );
}

#[tokio::test]
async fn content_read_token_cannot_operate() {
    // break-glass token 不是角色：拿它打角色路由（运维重载）→ 401（无效角色 token）。
    let app = test_app_full(None, Some("op"), None, Some("cr")).await;
    let resp = app
        .oneshot(req_post("/admin/reload", Some("Bearer cr")))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "content-read token 非角色、打运维路由 → 401"
    );
}

#[tokio::test]
async fn content_read_wrong_token_401_and_unconfigured_403() {
    // 配了角色 token、但 presented 既非任何角色、也非有效 break-glass key（migration 0015）→ 401（未识别凭证）。
    let app = test_app_full(None, None, Some("su"), None).await;
    let wrong = app
        .oneshot(req_get("/admin/retention/acme", Some("Bearer nope")))
        .await
        .unwrap();
    assert_eq!(
        wrong.status(),
        StatusCode::UNAUTHORIZED,
        "非角色非 key → 401"
    );
    // 未配任何 admin token → 内容读取也全拒 403（fail-closed 不变）。
    let app = test_app_with_roles(None, None, None).await;
    let unconfigured = app
        .oneshot(req_get("/admin/retention/acme", Some("Bearer whatever")))
        .await
        .unwrap();
    assert_eq!(
        unconfigured.status(),
        StatusCode::FORBIDDEN,
        "未配 token → 403"
    );
}

#[tokio::test]
async fn retention_get_content_and_delete_superadmin_coexist_on_same_path() {
    // 关键：GET=内容（break-glass，非角色能力）/ DELETE=超管删，同前缀路径方法区分、路由到不同门。
    let app = test_app_full(None, None, Some("su"), None).await;
    // GET 持超管 token（非 break-glass key）→ 403（D-PRIV：角色不自动读内容）。
    let get_su = app
        .clone()
        .oneshot(req_get("/admin/retention/acme/t-1", Some("Bearer su")))
        .await
        .unwrap();
    assert_eq!(
        get_su.status(),
        StatusCode::FORBIDDEN,
        "超管 GET 内容无 break-glass key → 403"
    );
    // GET 持非角色非 key bearer → 401（静态内容读 token 已废弃，migration 0015）。
    let get_other = app
        .clone()
        .oneshot(req_get(
            "/admin/retention/acme/t-1",
            Some("Bearer not-a-key"),
        ))
        .await
        .unwrap();
    assert_eq!(
        get_other.status(),
        StatusCode::UNAUTHORIZED,
        "非角色非 key GET 内容 → 401"
    );
    // DELETE 持超管 token → 可达删门（非 403）——证明 GET/DELETE 同路径方法区分到不同门。
    let del_su = app
        .clone()
        .oneshot(req_delete("/admin/retention/acme/t-1", Some("Bearer su")))
        .await
        .unwrap();
    assert_ne!(
        del_su.status(),
        StatusCode::FORBIDDEN,
        "超管可 DELETE（GDPR 删门，同路径方法区分正确）"
    );
    // DELETE 持非角色 bearer → 401（删属超管角色动作，非角色 token 不通过）。
    let del_other = app
        .oneshot(req_delete(
            "/admin/retention/acme/t-1",
            Some("Bearer not-a-key"),
        ))
        .await
        .unwrap();
    assert_eq!(
        del_other.status(),
        StatusCode::UNAUTHORIZED,
        "非角色 bearer 打 DELETE（超管角色动作）→ 401"
    );
}
