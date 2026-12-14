//! 企业 P1 v1 端点离线测试（plan W4/W5/W6，契约 D3/D4/D5/D6）。
//!
//! 无 DB：`TenantAdmin` mock（脚本化兑换/档案/摄取）+ `TenantResolver` mock 经 `build_router` +
//! `oneshot` 打端点。覆盖：
//! - join：错误闭集（malformed/invalid/revoked/used/expired/backend）、形状闸不进库、body 闸、
//!   200 形状 + `Cache-Control: no-store`、限流 429 + Retry-After（全局 + 来源 IP）；
//! - profile（v1）：默认档案 revision=1 + 必回 `X-FFLO-Profile-Revision`、自定义行原字节透出、
//!   鉴权矩阵 401/403/503；
//! - events：202 确认恒等式（accepted+duplicates=输入）、闭集校验（envelope/payload/链三列/标签）、
//!   413 两口径、unsupported_payload、RPM 429、503 不回成功确认。
//!
//! 凭证红线：不含真实 key/code，明文一律占位串。

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{Duration, Utc};
use fflocore_gateway::app::build_router;
use fflocore_gateway::auth::{AuthError, TenantContext, TenantResolver};
use fflocore_gateway::ingress::JoinRateLimiter;
use fflocore_gateway::state::AppState;
use fflocore_gateway::tenant_admin::{BudgetStatus, TenantAdmin, TenantTree};
use fflocore_tenancy::model::{
    BreakGlassRequest, JoinCode, NewExternalEvent, OrgAdminCredential, OrgProfileRow, Organization,
    Project, Team, VirtualKey,
};
use fflocore_tenancy::{JoinRedeemError, OrgId, ProfilePutError, TeamId, TenancyError};
use fflocore_types::{ProjectId, VirtualKeyId};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use tower::ServiceExt;

// ───────────────────────── 共用支撑 ─────────────────────────

const GOOD_KEY: &str = "vk-good";
const GOOD_CODE: &str = concat!(
    "jc_",
    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
);

fn now() -> chrono::DateTime<Utc> {
    Utc::now()
}

fn fake_code() -> JoinCode {
    JoinCode {
        id: "jcode_test000000000000000000".to_string(),
        org_id: OrgId("org-acme".to_string()),
        team_id: TeamId("team-eng".to_string()),
        project_id: ProjectId("proj-core".to_string()),
        allowed_models: vec![],
        label: "研发席位码".to_string(),
        created_by: "ops-admin:operator".to_string(),
        created_at: now(),
        expires_at: now() + Duration::days(7),
        used_at: Some(now()),
        revoked_at: None,
        used_by_vkey_id: Some("vk_newseat0000000000000".to_string()),
    }
}

fn fake_vkey() -> VirtualKey {
    VirtualKey {
        id: VirtualKeyId("vk_newseat0000000000000".to_string()),
        org_id: OrgId("org-acme".to_string()),
        team_id: TeamId("team-eng".to_string()),
        project_id: ProjectId("proj-core".to_string()),
        key_hash: "fake-hash".to_string(),
        allowed_models: vec![],
        label: "研发席位码".to_string(),
        disabled: false,
        created_at: now(),
        updated_at: now(),
    }
}

/// 兑换脚本：按调用次序弹出（空则 panic——用例数应与脚本对齐）。
type RedeemScript = Arc<Mutex<VecDeque<Result<(JoinCode, VirtualKey, String), JoinRedeemError>>>>;

/// 企业面 TenantAdmin mock：企业方法脚本化 + 记录摄取行；其余 trait 方法给紧凑 stub。
struct EnterpriseAdmin {
    redeem_script: RedeemScript,
    seen_codes: Arc<Mutex<Vec<String>>>,
    seen_ingest: Arc<Mutex<Vec<Vec<NewExternalEvent>>>>,
    ingest_fail: Mutex<bool>,
    profile: Mutex<Option<OrgProfileRow>>,
    codes_list: Mutex<Vec<JoinCode>>,
    create_result: Mutex<Option<Result<(JoinCode, String), TenancyError>>>,
    revoke_result: Mutex<bool>,
}

impl EnterpriseAdmin {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            redeem_script: Arc::new(Mutex::new(VecDeque::new())),
            seen_codes: Arc::new(Mutex::new(Vec::new())),
            seen_ingest: Arc::new(Mutex::new(Vec::new())),
            ingest_fail: Mutex::new(false),
            profile: Mutex::new(None),
            codes_list: Mutex::new(vec![]),
            create_result: Mutex::new(None),
            revoke_result: Mutex::new(false),
        })
    }

    fn push_redeem_ok(&self, secret: &str) {
        self.redeem_script.lock().unwrap().push_back(Ok((
            fake_code(),
            fake_vkey(),
            secret.to_string(),
        )));
    }

    fn push_redeem_err(&self, e: JoinRedeemError) {
        self.redeem_script.lock().unwrap().push_back(Err(e));
    }
}

#[async_trait]
impl TenantAdmin for EnterpriseAdmin {
    async fn list_orgs(&self) -> Result<Vec<Organization>, TenancyError> {
        Ok(vec![])
    }
    async fn tree(&self, org: &OrgId) -> Result<TenantTree, TenancyError> {
        Ok(TenantTree {
            org: Some(Organization {
                id: org.clone(),
                name: "示例组织".to_string(),
                created_at: now(),
                updated_at: now(),
            }),
            teams: vec![],
            projects: vec![],
            vkeys: vec![],
        })
    }
    async fn budgets(&self, _org: &OrgId) -> Result<Vec<BudgetStatus>, TenancyError> {
        Ok(vec![])
    }
    async fn create_org(&self, id: &str, name: &str) -> Result<Organization, TenancyError> {
        Ok(Organization {
            id: OrgId(id.to_string()),
            name: name.to_string(),
            created_at: now(),
            updated_at: now(),
        })
    }
    async fn create_team(
        &self,
        org: &OrgId,
        id: &str,
        name: &str,
        _actor: &str,
    ) -> Result<Team, TenancyError> {
        Ok(Team {
            id: TeamId(id.to_string()),
            org_id: org.clone(),
            name: name.to_string(),
            created_at: now(),
            updated_at: now(),
        })
    }
    async fn create_project(
        &self,
        org: &OrgId,
        id: &str,
        _team: &str,
        name: &str,
        _actor: &str,
    ) -> Result<Project, TenancyError> {
        Ok(Project {
            id: ProjectId(id.to_string()),
            org_id: org.clone(),
            team_id: TeamId("t".to_string()),
            name: name.to_string(),
            created_at: now(),
            updated_at: now(),
        })
    }
    async fn rename_org(&self, id: &str, name: &str) -> Result<Option<Organization>, TenancyError> {
        Ok(Some(Organization {
            id: OrgId(id.to_string()),
            name: name.to_string(),
            created_at: now(),
            updated_at: now(),
        }))
    }
    async fn delete_org(&self, _id: &str) -> Result<bool, TenancyError> {
        Ok(false)
    }
    async fn rename_team(
        &self,
        _org: &OrgId,
        _id: &str,
        _name: &str,
        _actor: &str,
    ) -> Result<bool, TenancyError> {
        Ok(false)
    }
    async fn rename_project(
        &self,
        _org: &OrgId,
        _id: &str,
        _name: &str,
        _actor: &str,
    ) -> Result<bool, TenancyError> {
        Ok(false)
    }
    async fn create_vkey(
        &self,
        _org: &OrgId,
        team: &str,
        project: &str,
        _allowed_models: &[String],
        _label: &str,
        _actor: &str,
    ) -> Result<(VirtualKey, String), TenancyError> {
        let mut vk = fake_vkey();
        vk.team_id = TeamId(team.to_string());
        vk.project_id = ProjectId(project.to_string());
        Ok((vk, "sk_stub".to_string()))
    }
    async fn create_join_code(
        &self,
        org: &OrgId,
        team: &str,
        project: &str,
        _allowed_models: &[String],
        label: &str,
        _expires_in_secs: i64,
        _actor: &str,
    ) -> Result<(JoinCode, String), TenancyError> {
        if let Some(r) = self.create_result.lock().unwrap().take() {
            return r;
        }
        let mut code = fake_code();
        code.org_id = org.clone();
        code.team_id = TeamId(team.to_string());
        code.project_id = ProjectId(project.to_string());
        code.label = label.to_string();
        code.used_at = None;
        code.used_by_vkey_id = None;
        Ok((code, GOOD_CODE.to_string()))
    }
    async fn list_join_codes(&self, _org: &OrgId) -> Result<Vec<JoinCode>, TenancyError> {
        Ok(self.codes_list.lock().unwrap().clone())
    }
    async fn revoke_join_code(
        &self,
        _org: &OrgId,
        _id: &str,
        _actor: &str,
    ) -> Result<bool, TenancyError> {
        Ok(*self.revoke_result.lock().unwrap())
    }
    async fn redeem_join_code(
        &self,
        code: &str,
    ) -> Result<(JoinCode, VirtualKey, String), JoinRedeemError> {
        self.seen_codes.lock().unwrap().push(code.to_string());
        self.redeem_script
            .lock()
            .unwrap()
            .pop_front()
            .expect("兑换脚本已空（用例与脚本数不对齐）")
    }
    async fn get_org_profile(&self, _org: &OrgId) -> Result<Option<OrgProfileRow>, TenancyError> {
        Ok(self.profile.lock().unwrap().clone())
    }
    async fn put_org_profile(
        &self,
        org: &OrgId,
        document_json: &str,
        expected_revision: Option<i64>,
        _actor: &str,
    ) -> Result<OrgProfileRow, ProfilePutError> {
        let cur = self.profile.lock().unwrap().as_ref().map(|r| r.revision);
        match (cur, expected_revision) {
            (Some(c), Some(e)) if c != e => return Err(ProfilePutError::Conflict { current: cur }),
            (Some(c), None) => {
                let row = OrgProfileRow {
                    org_id: org.clone(),
                    revision: c + 1,
                    document: document_json.to_string(),
                    updated_at: now(),
                };
                *self.profile.lock().unwrap() = Some(row.clone());
                return Ok(row);
            }
            (None, Some(1)) | (None, None) => {}
            (None, Some(_)) => return Err(ProfilePutError::Conflict { current: None }),
            (Some(c), Some(e)) if c == e => {}
            _ => unreachable!("乐观锁组合已穷举"),
        }
        let revision = cur.map(|c| c + 1).unwrap_or(2);
        let row = OrgProfileRow {
            org_id: org.clone(),
            revision,
            document: document_json.to_string(),
            updated_at: now(),
        };
        *self.profile.lock().unwrap() = Some(row.clone());
        Ok(row)
    }
    async fn ingest_external_events(
        &self,
        _org: &OrgId,
        events: &[NewExternalEvent],
    ) -> Result<(u64, u64), TenancyError> {
        self.seen_ingest.lock().unwrap().push(events.to_vec());
        if *self.ingest_fail.lock().unwrap() {
            Err(TenancyError::CrossTenant("db down（mock）".into()))
        } else {
            Ok((events.len() as u64, 0))
        }
    }
    async fn set_vkey_disabled(
        &self,
        _org: &OrgId,
        _id: &str,
        _disabled: bool,
        _actor: &str,
    ) -> Result<bool, TenancyError> {
        Ok(false)
    }
    async fn update_vkey(
        &self,
        _org: &OrgId,
        _id: &str,
        _team: &str,
        _project: &str,
        _allowed_models: &[String],
        _label: &str,
        _actor: &str,
    ) -> Result<Option<VirtualKey>, TenancyError> {
        Ok(None)
    }
    async fn set_budget(
        &self,
        _org: &OrgId,
        _scope: fflocore_tenancy::model::BudgetScope,
        _scope_id: &str,
        _amount: Decimal,
        _soft: Option<Decimal>,
        _hard: Option<Decimal>,
        _window: fflocore_tenancy::model::ResetWindow,
    ) -> Result<String, TenancyError> {
        Ok("b".to_string())
    }
    async fn delete_budget(&self, _org: &OrgId, _id: &str) -> Result<bool, TenancyError> {
        Ok(false)
    }
    async fn create_admin_credential(
        &self,
        org: &OrgId,
        role: &str,
        _label: &str,
        _actor: &str,
    ) -> Result<(OrgAdminCredential, String), TenancyError> {
        Err(TenancyError::CrossTenant(format!("stub {org}/{role}")))
    }
    async fn list_admin_credentials(
        &self,
        _org: &OrgId,
    ) -> Result<Vec<OrgAdminCredential>, TenancyError> {
        Ok(vec![])
    }
    async fn admin_credential_role(
        &self,
        _org: &OrgId,
        _id: &str,
    ) -> Result<Option<String>, TenancyError> {
        Ok(None)
    }
    async fn delete_admin_credential(
        &self,
        _org: &OrgId,
        _id: &str,
        _actor: &str,
    ) -> Result<bool, TenancyError> {
        Ok(false)
    }
    async fn create_break_glass_request(
        &self,
        _org: &OrgId,
        _reason: &str,
        _requested_by: &str,
        _ttl: i32,
    ) -> Result<BreakGlassRequest, TenancyError> {
        Err(TenancyError::CrossTenant("stub".to_string()))
    }
    async fn list_break_glass_requests(
        &self,
        _org: &OrgId,
    ) -> Result<Vec<BreakGlassRequest>, TenancyError> {
        Ok(vec![])
    }
    async fn get_break_glass_request(
        &self,
        _org: &OrgId,
        _id: &str,
    ) -> Result<Option<BreakGlassRequest>, TenancyError> {
        Ok(None)
    }
    async fn decide_break_glass_request(
        &self,
        _org: &OrgId,
        _id: &str,
        _approve: bool,
        _approver: &str,
    ) -> Result<Option<BreakGlassRequest>, TenancyError> {
        Ok(None)
    }
    async fn revoke_break_glass_request(
        &self,
        _org: &OrgId,
        _id: &str,
        _actor: &str,
    ) -> Result<bool, TenancyError> {
        Ok(false)
    }
    async fn has_active_break_glass(&self, _org: &OrgId) -> Result<bool, TenancyError> {
        Ok(false)
    }
    async fn validate_break_glass_key(
        &self,
        _org: &OrgId,
        _presented: &str,
    ) -> Result<Option<String>, TenancyError> {
        Ok(None)
    }
    async fn expire_stale_break_glass(&self) -> Result<u64, TenancyError> {
        Ok(0)
    }
}

struct Resolver;

#[async_trait]
impl TenantResolver for Resolver {
    async fn resolve(&self, raw_key: &str) -> Result<TenantContext, AuthError> {
        match raw_key {
            GOOD_KEY => Ok(TenantContext {
                org_id: OrgId("org-acme".into()),
                team_id: TeamId("team-eng".into()),
                project_id: ProjectId("proj-core".into()),
                virtual_key_id: VirtualKeyId("vk-42".into()),
                allowed_models: Arc::new(vec![]),
            }),
            "vk-disabled" => Err(AuthError::Disabled),
            "vk-backend" => Err(AuthError::Backend("pg down".into())),
            _ => Err(AuthError::Invalid),
        }
    }
}

/// 装配：resolver + TenantAdmin mock + 可选 join 闸（默认无限值压力）+ 可选外部 origin。
fn app_with(
    admin: &Arc<EnterpriseAdmin>,
    join_gate: Option<Arc<JoinRateLimiter>>,
    external_origin: Option<String>,
) -> axum::Router {
    build_router(AppState::with_enterprise_test_stack(
        Some(Arc::new(Resolver)),
        Some(admin.clone() as Arc<dyn TenantAdmin>),
        join_gate,
        None,
        external_origin,
    ))
}

async fn send(app: axum::Router, req: Request<Body>) -> (StatusCode, Value, axum::http::HeaderMap) {
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, v, headers)
}

fn post_join(code: Option<&str>, body: &str) -> Request<Body> {
    let mut b = Request::builder()
        .method("POST")
        .uri("/v1/org/join")
        .header("content-type", "application/json");
    if let Some(c) = code {
        b = b.header("x-api-key", c);
    }
    b.body(Body::from(body.to_string())).unwrap()
}

/// 同 [`post_join`] 但可注入 ConnectInfo 扩展（限流测试的来源 IP）。
fn post_join_ext(code: Option<&str>, body: &str, ip: Option<SocketAddr>) -> Request<Body> {
    let mut b = Request::builder()
        .method("POST")
        .uri("/v1/org/join")
        .header("content-type", "application/json");
    if let Some(c) = code {
        b = b.header("x-api-key", c);
    }
    if let Some(ip) = ip {
        b = b.extension(axum::extract::ConnectInfo(ip));
    }
    b.body(Body::from(body.to_string())).unwrap()
}

fn get_with(uri: &str, key: Option<&str>) -> Request<Body> {
    let mut b = Request::builder().method("GET").uri(uri);
    if let Some(k) = key {
        b = b.header("x-api-key", k);
    }
    b.body(Body::empty()).unwrap()
}

fn post_events(body: String, key: Option<&str>) -> Request<Body> {
    let mut b = Request::builder()
        .method("POST")
        .uri("/v1/audit/events")
        .header("content-type", "application/json");
    if let Some(k) = key {
        b = b.header("x-api-key", k);
    }
    b.body(Body::from(body)).unwrap()
}

/// D1 固定信封：三键齐 + code 命中。
fn assert_envelope(v: &Value, expect_code: &str) {
    let err = v
        .get("error")
        .unwrap_or_else(|| panic!("应为 error 信封，实得 {v}"));
    assert!(
        err["message"].as_str().is_some_and(|m| !m.is_empty()),
        "{err}"
    );
    assert!(err["type"].as_str().is_some(), "{err}");
    assert_eq!(err["code"].as_str(), Some(expect_code), "{err}");
}

// ───────────────────────── join（D3/D4）─────────────────────────

#[tokio::test]
async fn join_redeems_once_and_returns_shape_with_no_store() {
    let admin = EnterpriseAdmin::new();
    admin.push_redeem_ok("sk_newsecret");
    let seen = admin.seen_codes.clone();
    let app = app_with(&admin, None, Some("https://pantheon.fflo.ai:8888".into()));

    let (status, v, headers) = send(app, post_join(Some(GOOD_CODE), "")).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(
        headers.get("cache-control").map(|h| h.to_str().unwrap()),
        Some("no-store"),
        "含 secret 的响应必须 no-store（D4）"
    );
    assert_eq!(v["org"]["id"], "org-acme");
    assert_eq!(v["org"]["name"], "示例组织");
    assert_eq!(v["seat"]["virtual_key_id"], "vk_newseat0000000000000");
    assert_eq!(v["seat"]["secret"], "sk_newsecret");
    assert_eq!(v["seat"]["team_id"], "team-eng");
    assert_eq!(v["seat"]["project_id"], "proj-core");
    assert_eq!(v["profile"]["revision"], 1, "无自定义档案 → 逻辑默认 1");
    assert_eq!(
        v["profile"]["url"], "https://pantheon.fflo.ai:8888/v1/org/profile",
        "URL 由配置的 external origin 生成且保留端口（D4）"
    );
    // mock 收到的是**明文 code**（hash 在 DbTenantAdmin 内做）。
    assert_eq!(
        seen.lock().unwrap().last().map(String::as_str),
        Some(GOOD_CODE)
    );
}

#[tokio::test]
async fn join_malformed_codes_never_reach_db() {
    let admin = EnterpriseAdmin::new();
    let seen = admin.seen_codes.clone();
    let app = app_with(&admin, None, None);
    let cases = [
        (
            "sk_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "vkey 前缀不是 code",
        ),
        (
            "jc_0123456789ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef",
            "大写 hex",
        ),
        ("jc_short", "长度不足"),
        ("不是 code", "全错"),
    ];
    for (code, why) in cases {
        let (status, v, _) = send(app.clone(), post_join(Some(code), "")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{why}: {v}");
        assert_envelope(&v, "join_code_malformed");
    }
    // 缺头 → 同档 malformed（进 DB 前即拒）。
    let (status, v, _) = send(app, post_join(None, "")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_envelope(&v, "join_code_malformed");
    assert!(seen.lock().unwrap().is_empty(), "畸形 code 绝不进兑换库");
}

#[tokio::test]
async fn join_error_closed_set_maps_to_contract_codes() {
    let cases = [
        (
            JoinRedeemError::Invalid,
            StatusCode::UNAUTHORIZED,
            "join_code_invalid",
        ),
        (
            JoinRedeemError::Revoked,
            StatusCode::FORBIDDEN,
            "join_code_revoked",
        ),
        (
            JoinRedeemError::Used,
            StatusCode::CONFLICT,
            "join_code_used",
        ),
        (
            JoinRedeemError::Expired,
            StatusCode::GONE,
            "join_code_expired",
        ),
        (
            sqlx_stub_error(),
            StatusCode::SERVICE_UNAVAILABLE,
            "backend_error",
        ),
    ];
    for (err, status, code) in cases {
        let a = EnterpriseAdmin::new();
        a.push_redeem_err(err);
        let app = app_with(&a, None, None);
        let (s, v, _) = send(app, post_join(Some(GOOD_CODE), "")).await;
        assert_eq!(s, status, "{code}: {v}");
        assert_envelope(&v, code);
    }
}

#[tokio::test]
async fn join_rejects_nonempty_body_and_unconfigured_backend() {
    let a = EnterpriseAdmin::new();
    a.push_redeem_ok("sk_x");
    let app = app_with(&a, None, None);
    // 非空 body → 400（D4：body 无权威输入）。
    let (s, v, _) = send(
        app.clone(),
        post_join(Some(GOOD_CODE), r#"{"org_id":"evil"}"#),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_envelope(&v, "invalid_request");
    // 空 JSON 对象 → 放行（兑换成功）。
    let (s, v, _) = send(app.clone(), post_join(Some(GOOD_CODE), "{}")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    // 无兑换库 → 503 backend_error（D1 错误平面表：org/join 无 resolver 503）。
    let app = build_router(AppState::with_enterprise_test_stack(
        None, None, None, None, None,
    ));
    let (s, v, _) = send(app, post_join(Some(GOOD_CODE), "")).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert_envelope(&v, "backend_error");
}

/// 来源 IP 固定窗限流：同 IP 第 ip_per_min+1 次 → 429 + Retry-After；他 IP 不受连坐。
#[tokio::test]
async fn join_rate_limited_per_ip_with_retry_after() {
    let a = EnterpriseAdmin::new();
    for _ in 0..5 {
        a.push_redeem_ok("sk_x");
    }
    let app = app_with(&a, Some(Arc::new(JoinRateLimiter::new(1000, 2, 100))), None);
    let ip: SocketAddr = "203.0.113.7:44444".parse().unwrap();
    let other: SocketAddr = "203.0.113.8:44444".parse().unwrap();
    for i in 0..2 {
        let req = post_join_ext(Some(GOOD_CODE), "", Some(ip));
        let (s, v, _) = send(app.clone(), req).await;
        assert_eq!(s, StatusCode::OK, "第 {} 次同 IP 应放行：{v}", i + 1);
    }
    let (s, v, headers) = send(app.clone(), post_join_ext(Some(GOOD_CODE), "", Some(ip))).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS, "{v}");
    assert_envelope(&v, "rate_limit_exceeded");
    assert!(headers.get("retry-after").is_some(), "429 须携 Retry-After");
    // 他 IP 不连坐。
    let (s, _, _) = send(app, post_join_ext(Some(GOOD_CODE), "", Some(other))).await;
    assert_eq!(s, StatusCode::OK, "他 IP 不受同 IP 闸连坐");
}

// ───────────────────────── profile（D5）─────────────────────────

#[tokio::test]
async fn profile_default_revision_one_without_custom_row() {
    let a = EnterpriseAdmin::new();
    let app = app_with(&a, None, None);
    let (s, v, headers) = send(app, get_with("/v1/org/profile", Some(GOOD_KEY))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v, json!({"schemaVersion": 1}), "逻辑默认档案正文");
    assert_eq!(
        headers
            .get("x-fflo-profile-revision")
            .map(|h| h.to_str().unwrap()),
        Some("1"),
        "必回 revision 头（权威版本）"
    );
}

#[tokio::test]
async fn profile_returns_stored_bytes_and_revision() {
    let a = EnterpriseAdmin::new();
    *a.profile.lock().unwrap() = Some(OrgProfileRow {
        org_id: OrgId("org-acme".into()),
        revision: 3,
        document: r#"{"schemaVersion":1,"positions":["coding"]}"#.to_string(),
        updated_at: now(),
    });
    let app = app_with(&a, None, None);
    let (s, v, headers) = send(app, get_with("/v1/org/profile", Some(GOOD_KEY))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["schemaVersion"], 1);
    assert_eq!(v["positions"], json!(["coding"]));
    assert_eq!(
        headers
            .get("x-fflo-profile-revision")
            .map(|h| h.to_str().unwrap()),
        Some("3")
    );
}

#[tokio::test]
async fn profile_auth_plane_401_403_503() {
    let a = EnterpriseAdmin::new();
    let app = app_with(&a, None, None);
    // 缺 key / 无效 key → 401 invalid_api_key。
    for key in [None, Some("vk-bad")] {
        let (s, v, _) = send(app.clone(), get_with("/v1/org/profile", key)).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED, "{v}");
        assert_envelope(&v, "invalid_api_key");
    }
    // 停用 → 403 forbidden。
    let (s, v, _) = send(
        app.clone(),
        get_with("/v1/org/profile", Some("vk-disabled")),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_envelope(&v, "forbidden");
    // 解析后端故障 → 503 backend_error。
    let (s, v, _) = send(app, get_with("/v1/org/profile", Some("vk-backend"))).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert_envelope(&v, "backend_error");
}

// ───────────────────────── events（D6）─────────────────────────

fn none_envelope() -> String {
    json!({
        "envelopeVersion": "events@1",
        "chainIdentity": "none",
        "events": [{
            "family": "sandbox-denied",
            "payloadVersion": "sandbox-denied@1",
            "positionId": "coding",
            "sessionId": "session-example",
            "payload": {
                "schemaVersion": 1,
                "ts": 1791244800000u64,
                "rootPid": 0,
                "process": "node",
                "pid": 42,
                "operation": "file-write-create",
                "detail": "/example/blocked-path",
                "attributed": true
            }
        }]
    })
    .to_string()
}

fn seq_hash_envelope() -> String {
    json!({
        "envelopeVersion": "events@1",
        "chainIdentity": "seq-hash@1",
        "events": [{
            "family": "sandbox-denied",
            "payloadVersion": "sandbox-denied@1",
            "seq": 1,
            "hash": concat!("sha256:", "1111111111111111111111111111111111111111111111111111111111111111"),
            "prev": concat!("sha256:", "0000000000000000000000000000000000000000000000000000000000000000"),
            "positionId": "coding",
            "payload": {
                "schemaVersion": 1,
                "ts": 1791244800000u64,
                "rootPid": 0,
                "process": "node",
                "pid": 42,
                "operation": "file-write-create",
                "detail": "/example/blocked-path",
                "attributed": true
            }
        }]
    })
    .to_string()
}

#[tokio::test]
async fn events_none_mode_accepts_and_records_identity_snapshot() {
    let a = EnterpriseAdmin::new();
    let seen = a.seen_ingest.clone();
    let app = app_with(&a, None, None);
    let (s, v, _) = send(app, post_events(none_envelope(), Some(GOOD_KEY))).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    assert_eq!(v["accepted"], 1);
    assert_eq!(v["duplicates"], 0);
    let batches = seen.lock().unwrap();
    assert_eq!(batches.len(), 1);
    let row = &batches[0][0];
    assert_eq!(row.virtual_key_id, "vk-42", "身份取认证态快照");
    assert_eq!(row.team_id, "team-eng");
    assert_eq!(row.project_id, "proj-core");
    assert_eq!(row.family, "sandbox-denied");
    assert!(row.chain.is_none(), "none 模式无链字段");
    // 载荷 canonical camelCase + detail 原样。
    let payload: Value = serde_json::from_str(&row.payload).unwrap();
    assert_eq!(payload["rootPid"], 0);
    assert_eq!(payload["operation"], "file-write-create");
    assert_eq!(payload["schemaVersion"], 1);
}

#[tokio::test]
async fn events_seq_hash_mode_requires_wellformed_anchors() {
    let a = EnterpriseAdmin::new();
    let app = app_with(&a, None, None);
    let (s, v, _) = send(
        app.clone(),
        post_events(seq_hash_envelope(), Some(GOOD_KEY)),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    // 缺 hash / 缺 prev / hash 形状错 / seq 越界 → 400。
    let bad = [
        (
            "缺 hash",
            json!({"envelopeVersion":"events@1","chainIdentity":"seq-hash@1","events":[
            {"family":"sandbox-denied","payloadVersion":"sandbox-denied@1","seq":1,
             "prev":concat!("sha256:", "0000000000000000000000000000000000000000000000000000000000000000"),
             "payload":{"schemaVersion":1,"ts":1u64,"rootPid":0,"process":"n","pid":1,"operation":"o","attributed":true}}]}),
        ),
        (
            "seq=0",
            json!({"envelopeVersion":"events@1","chainIdentity":"seq-hash@1","events":[
            {"family":"sandbox-denied","payloadVersion":"sandbox-denied@1","seq":0,
             "hash":concat!("sha256:", "1111111111111111111111111111111111111111111111111111111111111111"),
             "prev":concat!("sha256:", "0000000000000000000000000000000000000000000000000000000000000000"),
             "payload":{"schemaVersion":1,"ts":1u64,"rootPid":0,"process":"n","pid":1,"operation":"o","attributed":true}}]}),
        ),
        (
            "hash 非小写 hex",
            json!({"envelopeVersion":"events@1","chainIdentity":"seq-hash@1","events":[
            {"family":"sandbox-denied","payloadVersion":"sandbox-denied@1","seq":1,
             "hash":"sha256:ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789",
             "prev":concat!("sha256:", "0000000000000000000000000000000000000000000000000000000000000000"),
             "payload":{"schemaVersion":1,"ts":1u64,"rootPid":0,"process":"n","pid":1,"operation":"o","attributed":true}}]}),
        ),
    ];
    for (why, body) in bad {
        let (s, v, _) = send(app.clone(), post_events(body.to_string(), Some(GOOD_KEY))).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{why}: {v}");
        assert_envelope(&v, "invalid_request");
    }
}

#[tokio::test]
async fn events_closed_set_rejections() {
    let a = EnterpriseAdmin::new();
    let app = app_with(&a, None, None);
    let cases: Vec<(&str, String, StatusCode, &str)> = vec![
        (
            "未知顶层键",
            json!({"envelopeVersion":"events@1","chainIdentity":"none","org":"evil","events":[]}).to_string(),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        (
            "未知 envelopeVersion",
            json!({"envelopeVersion":"events@2","chainIdentity":"none","events":[{"family":"sandbox-denied","payloadVersion":"sandbox-denied@1","payload":{}}]}).to_string(),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        (
            "未知 chainIdentity",
            json!({"envelopeVersion":"events@1","chainIdentity":"sha256@9","events":[]}).to_string(),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        (
            "空批",
            json!({"envelopeVersion":"events@1","chainIdentity":"none","events":[]}).to_string(),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        (
            "none 携链字段",
            json!({"envelopeVersion":"events@1","chainIdentity":"none","events":[
                {"family":"sandbox-denied","payloadVersion":"sandbox-denied@1","seq":1,"hash":"sha256:0","prev":"sha256:0",
                 "payload":{"schemaVersion":1,"ts":1u64,"rootPid":0,"process":"n","pid":1,"operation":"o","attributed":true}}]}).to_string(),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        (
            "未知 payloadVersion",
            json!({"envelopeVersion":"events@1","chainIdentity":"none","events":[
                {"family":"sandbox-denied","payloadVersion":"sandbox-denied@2",
                 "payload":{"schemaVersion":1,"ts":1u64,"rootPid":0,"process":"n","pid":1,"operation":"o","attributed":true}}]}).to_string(),
            StatusCode::BAD_REQUEST,
            "unsupported_payload",
        ),
        (
            "未知 family",
            json!({"envelopeVersion":"events@1","chainIdentity":"none","events":[
                {"family":"file-read","payloadVersion":"sandbox-denied@1",
                 "payload":{"schemaVersion":1,"ts":1u64,"rootPid":0,"process":"n","pid":1,"operation":"o","attributed":true}}]}).to_string(),
            StatusCode::BAD_REQUEST,
            "unsupported_payload",
        ),
        (
            "非法 JSON",
            "{not json".to_string(),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
    ];
    for (why, body, status, code) in cases {
        let (s, v, _) = send(app.clone(), post_events(body, Some(GOOD_KEY))).await;
        assert_eq!(s, status, "{why}: {v}");
        assert_envelope(&v, code);
    }
}

#[tokio::test]
async fn events_size_limits_are_413() {
    let a = EnterpriseAdmin::new();
    let app = app_with(&a, None, None);
    // >1MiB 正文（先于解析拒）。
    let big = format!("{}{}", " ".repeat(1_048_577), "{}");
    let (s, v, _) = send(app.clone(), post_events(big, Some(GOOD_KEY))).await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE, "{v}");
    assert_envelope(&v, "request_too_large");
    // >1000 条。
    let mut evs = Vec::new();
    for i in 0..1001 {
        evs.push(json!({"family":"sandbox-denied","payloadVersion":"sandbox-denied@1",
            "payload":{"schemaVersion":1,"ts":i,"rootPid":0,"process":"n","pid":1,"operation":"o","attributed":true}}));
    }
    let body =
        json!({"envelopeVersion":"events@1","chainIdentity":"none","events":evs}).to_string();
    let (s, v, _) = send(app, post_events(body, Some(GOOD_KEY))).await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE, "{v}");
}

#[tokio::test]
async fn events_auth_and_storage_failures_never_confirm() {
    let a = EnterpriseAdmin::new();
    let app = app_with(&a, None, None);
    // 未认证 → 401（本端点无 passthrough noop，D6）。
    for key in [None, Some("vk-bad")] {
        let (s, v, _) = send(app.clone(), post_events(none_envelope(), key)).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED, "{v}");
        assert_envelope(&v, "invalid_api_key");
    }
    // 停用 → 403。
    let (s, v, _) = send(
        app.clone(),
        post_events(none_envelope(), Some("vk-disabled")),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_envelope(&v, "forbidden");
    // 摄取存储故障 → 503，绝不回成功确认。
    *a.ingest_fail.lock().unwrap() = true;
    let (s, v, _) = send(app, post_events(none_envelope(), Some(GOOD_KEY))).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert_envelope(&v, "backend_error");
    assert!(v.get("accepted").is_none(), "503 不得携带 accepted 确认");
}

/// events RPM 闸（与推理同源 RateLimitGate）：RPM Throttled → 429 + Retry-After。
#[tokio::test]
async fn events_rpm_throttle_returns_429() {
    struct ThrottleRpm;
    #[async_trait]
    impl fflocore_metering::RateLimitGate for ThrottleRpm {
        async fn check(
            &self,
            _ctx: &fflocore_metering::RateLimitContext,
        ) -> fflocore_metering::RateLimitVerdict {
            fflocore_metering::RateLimitVerdict::Throttled {
                metric: fflocore_metering::RateMetric::Rpm,
                retry_after_secs: Some(7),
            }
        }
        async fn record_tokens(&self, _vkey: &VirtualKeyId, _tokens: u64) {}
    }
    let a = EnterpriseAdmin::new();
    let app = build_router(AppState::with_enterprise_test_stack(
        Some(Arc::new(Resolver)),
        Some(a.clone() as Arc<dyn TenantAdmin>),
        None,
        Some(Arc::new(ThrottleRpm)),
        None,
    ));
    let (s, v, headers) = send(app, post_events(none_envelope(), Some(GOOD_KEY))).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS, "{v}");
    assert_envelope(&v, "rate_limit_exceeded");
    assert_eq!(
        headers.get("retry-after").map(|h| h.to_str().unwrap()),
        Some("7")
    );
}

// ───────────────────────── admin：join code / profile ─────────────────────────

fn admin_post(uri: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(uri)
        .header("authorization", "Bearer test-superadmin-token")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn admin_get(uri: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(uri)
        .header("authorization", "Bearer test-superadmin-token")
        .body(Body::empty())
        .unwrap()
}

fn admin_app(a: &Arc<EnterpriseAdmin>) -> axum::Router {
    build_router(AppState::with_tenant_admin_and_admin_token(
        a.clone() as Arc<dyn TenantAdmin>,
        "test-superadmin-token",
        None,
        None,
    ))
}

#[tokio::test]
async fn admin_join_code_issued_with_plaintext_once() {
    let a = EnterpriseAdmin::new();
    let app = admin_app(&a);
    let (s, v, _) = send(
        app,
        admin_post(
            "/admin/tenants/org-acme/join-codes",
            r#"{"team_id":"team-eng","project_id":"proj-core","label":"研发","expires_in":604800}"#,
        ),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(v["code"], GOOD_CODE, "明文只此一次（mock 回固定占位）");
    assert!(!v.to_string().contains("code_hash"), "出参不出现 hash 字段");
    // 越界有效期 → 400。
    let app = admin_app(&a);
    for expires_in in [3599i64, 7_777_601i64] {
        let (s, v, _) = send(
            app.clone(),
            admin_post(
                "/admin/tenants/org-acme/join-codes",
                &format!(r#"{{"team_id":"t","project_id":"p","expires_in":{expires_in}}}"#),
            ),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "expires_in={expires_in}: {v}");
    }
}

#[tokio::test]
async fn admin_join_code_list_leaks_neither_code_nor_hash() {
    let a = EnterpriseAdmin::new();
    a.codes_list.lock().unwrap().push(fake_code());
    let app = admin_app(&a);
    let (s, v, _) = send(app, admin_get("/admin/tenants/org-acme/join-codes")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v[0]["status"], "used", "状态由时间列计算");
    assert_eq!(v[0]["used_by_vkey_id"], "vk_newseat0000000000000");
    let text = v.to_string();
    assert!(!text.contains(GOOD_CODE), "列表绝不回明文");
    assert!(!text.contains("code_hash"), "列表绝不回 hash 列");
}

#[tokio::test]
async fn admin_profile_put_rejects_unknown_and_out_of_policy() {
    let a = EnterpriseAdmin::new();
    let app = admin_app(&a);
    let cases: Vec<(&str, Value)> = vec![
        (
            "未知顶层键",
            json!({"schemaVersion":1,"fetchedAt":"2026-01-01"}),
        ),
        ("缺 schemaVersion", json!({"positions":["coding"]})),
        ("schemaVersion 非整数 1", json!({"schemaVersion":2})),
        (
            "positions 非数组",
            json!({"schemaVersion":1,"positions":"coding"}),
        ),
        (
            "positions 非串元素",
            json!({"schemaVersion":1,"positions":[7]}),
        ),
        (
            "audit 未知键",
            json!({"schemaVersion":1,"audit":{"payload":"sandbox-denied@1","endpoint":"https://g.example.com/v1/audit/sandbox","families":["sandbox-denial"],"revision":3}}),
        ),
        (
            "payload 闭集外",
            json!({"schemaVersion":1,"audit":{"payload":"sandbox@9","endpoint":"https://g.example.com/v1/audit/sandbox","families":["sandbox-denial"]}}),
        ),
        (
            "endpoint 非 https",
            json!({"schemaVersion":1,"audit":{"payload":"sandbox-denied@1","endpoint":"http://g.example.com/v1/audit/sandbox","families":["sandbox-denial"]}}),
        ),
        (
            "endpoint 带 query",
            json!({"schemaVersion":1,"audit":{"payload":"sandbox-denied@1","endpoint":"https://g.example.com/v1/audit/sandbox?x=1","families":["sandbox-denial"]}}),
        ),
        (
            "families 空数组",
            json!({"schemaVersion":1,"audit":{"payload":"sandbox-denied@1","endpoint":"https://g.example.com/v1/audit/sandbox","families":[]}}),
        ),
        (
            "families 未知族",
            json!({"schemaVersion":1,"audit":{"payload":"sandbox-denied@1","endpoint":"https://g.example.com/v1/audit/sandbox","families":["file-read"]}}),
        ),
        (
            "intervalSeconds 越界",
            json!({"schemaVersion":1,"audit":{"payload":"sandbox-denied@1","endpoint":"https://g.example.com/v1/audit/sandbox","families":["sandbox-denial"],"intervalSeconds":10}}),
        ),
        (
            "chainIdentity 联动不符",
            json!({"schemaVersion":1,"audit":{"payload":"sandbox-denied@1","endpoint":"https://g.example.com/v1/audit/sandbox","families":["sandbox-denial"],"chainIdentity":"seq-hash@1"}}),
        ),
        (
            "memory 未知键",
            json!({"schemaVersion":1,"memory":{"distillation":{"enabled":false},"unknown":1}}),
        ),
        (
            "memory 非布尔",
            json!({"schemaVersion":1,"memory":{"distillation":{"enabled":"no"}}}),
        ),
        (
            "疑似凭证入档",
            json!({"schemaVersion":1,"positions":["sk_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"]}),
        ),
    ];
    for (why, doc) in cases {
        let body = json!({"document": doc}).to_string();
        let (s, v, _) = send(
            app.clone(),
            admin_put("/admin/tenants/org-acme/profile", &body),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{why}: {v}");
    }
    // 合法样本（契约 D5 已配置档案）→ 200 且 revision 由 mock 推进。
    let good = json!({
        "schemaVersion": 1,
        "positions": ["coding"],
        "memory": {"distillation": {"enabled": false}},
        "audit": {
            "payload": "sandbox-denied@1",
            "endpoint": "https://gateway.example.com:8888/v1/audit/sandbox",
            "families": ["sandbox-denial"],
            "intervalSeconds": 300,
            "maxFactsPerRun": 200,
            "chainIdentity": "none"
        }
    });
    let (s, v, _) = send(
        app,
        admin_put(
            "/admin/tenants/org-acme/profile",
            &json!({"document": good}).to_string(),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["revision"], 2, "首个自定义 PUT = revision 2");
}

fn admin_put(uri: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method("PUT")
        .uri(uri)
        .header("authorization", "Bearer test-superadmin-token")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

/// 后端故障路径的构造面（不经真库；真 sqlx 错误在触库测试覆盖）。
fn sqlx_stub_error() -> JoinRedeemError {
    JoinRedeemError::Db(sqlx::Error::RowNotFound)
}

/// `Db(_)` 变体存在且可由 sqlx 错误 `From` 构造（映射为 503 的路径前提）。
#[test]
fn redeem_db_variant_constructible() {
    let e: JoinRedeemError = sqlx::Error::RowNotFound.into();
    assert!(matches!(e, JoinRedeemError::Db(_)));
}

/// 契约 v1.1 回环例外：`audit.endpoint` 指向本机（127.0.0.1/localhost/[::1]）时允许 http——
/// 与桌面 `isLoopbackHost` 闭集对齐；出本机（LAN IP/域名）仍 https-only；回环不豁免
/// userinfo/query/fragment 其余形状规则。
#[tokio::test]
async fn admin_profile_accepts_loopback_http_endpoint_only() {
    let a = EnterpriseAdmin::new();
    let app = admin_app(&a);
    fn doc_with(endpoint: &str) -> String {
        json!({"document": {"schemaVersion": 1, "audit": {
            "payload": "sandbox-denied@1",
            "endpoint": endpoint,
            "families": ["sandbox-denial"],
            "chainIdentity": "none"
        }}})
        .to_string()
    }
    for endpoint in [
        "http://127.0.0.1:9999/v1/audit/sandbox",
        "http://localhost:9999/v1/audit/sandbox",
        "http://[::1]:9999/v1/audit/sandbox",
    ] {
        let (s, v, _) = send(
            app.clone(),
            admin_put("/admin/tenants/org-acme/profile", &doc_with(endpoint)),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "回环 {endpoint} 应放行：{v}");
    }
    for (endpoint, expect) in [
        (
            "http://192.168.100.5:9999/v1/audit/sandbox",
            StatusCode::BAD_REQUEST,
        ),
        (
            "http://gateway.example.com/v1/audit/sandbox",
            StatusCode::BAD_REQUEST,
        ),
        (
            "https://gateway.example.com/v1/audit/sandbox",
            StatusCode::OK,
        ),
    ] {
        let (s, v, _) = send(
            app.clone(),
            admin_put("/admin/tenants/org-acme/profile", &doc_with(endpoint)),
        )
        .await;
        assert_eq!(s, expect, "{endpoint}: {v}");
    }
    for endpoint in [
        "http://user:pw@127.0.0.1:9999/v1/audit/sandbox",
        "http://127.0.0.1:9999/v1/audit/sandbox?x=1",
    ] {
        let (s, _, _) = send(
            app.clone(),
            admin_put("/admin/tenants/org-acme/profile", &doc_with(endpoint)),
        )
        .await;
        assert_eq!(
            s,
            StatusCode::BAD_REQUEST,
            "{endpoint} 应仍拒（scheme 例外不豁免其余形状规则）"
        );
    }
}
