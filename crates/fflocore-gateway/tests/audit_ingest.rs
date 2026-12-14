//! ADR 0004 沙箱审计摄取端点（`POST /v1/audit/sandbox`）集成测试。
//!
//! 两层：
//! - **离线 router 测试**（默认跑，无 DB）：mock [`TenantResolver`] + `CapturingAuditSink` 经
//!   `build_router` + `oneshot` 打端点——证「映射正确落 sink / 鉴权拒绝 401 / passthrough noop 202」。
//! - **触库 e2e**（默认 `#[ignore]`；`--features test-containers` 起临时 PG 真跑，或设 `DATABASE_URL` 走
//!   `--ignored`）：真 [`DbTenantResolver`] + [`DbAuditSink`] 全链路——
//!   证「映射端到端落库 + org 服务端从 vkey 推导（隔离）+ append-only 行可检索」。
//!
//! 凭证红线：不含真实 key，明文用测试占位串、入库只存 SHA-256 摘要。

mod common;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use fflocore_audit::{AuditError, AuditEvent, AuditResult, AuditSink};
use fflocore_gateway::app::build_router;
use fflocore_gateway::auth::{AuthError, TenantContext, TenantResolver};
use fflocore_gateway::state::AppState;
use fflocore_types::{OrgId, ProjectId, TeamId, VirtualKeyId};
use tower::ServiceExt;

// ───────────────────────── 共用支撑 ─────────────────────────

/// 捕获 sink（离线）：拍平收到的事件供断言（仿 `admin_audit.rs`）。
#[derive(Clone, Default)]
struct CapturingAuditSink {
    evs: Arc<Mutex<Vec<AuditEvent>>>,
}

#[async_trait]
impl AuditSink for CapturingAuditSink {
    async fn record(&self, ev: AuditEvent) -> Result<(), AuditError> {
        self.evs.lock().unwrap().push(ev);
        Ok(())
    }
}

/// mock 解析器：固定明文 → 固定 org 的 ctx；其余 → `Invalid`（验鉴权拒绝路径）。
/// `allowed_models` 非空 = 精确白名单——故意如此：证审计摄取**不过 `allows_model` 闸**
/// （受限 key 也能上报自己的越权）。
struct MockResolver {
    good_key: String,
    org: String,
    vkey_id: String,
}

#[async_trait]
impl TenantResolver for MockResolver {
    async fn resolve(&self, raw_key: &str) -> Result<TenantContext, AuthError> {
        if raw_key == self.good_key {
            Ok(TenantContext {
                org_id: OrgId(self.org.clone()),
                team_id: TeamId("t".into()),
                project_id: ProjectId("p".into()),
                virtual_key_id: VirtualKeyId(self.vkey_id.clone()),
                allowed_models: Arc::new(vec!["claude-3".to_string()]),
            })
        } else {
            Err(AuthError::Invalid)
        }
    }
}

/// 一条原始沙箱越权事实（FFLOWork 转发器送的线形：camelCase + schemaVersion）。
fn denial_body() -> String {
    serde_json::json!({
        "schemaVersion": 1,
        "ts": 1_700_000_000_000u64,
        "rootPid": 4242,
        "process": "node",
        "pid": 7123,
        "operation": "file-write-create",
        "detail": "/Users/x/.ssh/id_rsa",
        "attributed": true
    })
    .to_string()
}

fn post_req(key: Option<&str>) -> Request<Body> {
    let mut b = Request::builder()
        .method("POST")
        .uri("/v1/audit/sandbox")
        .header("content-type", "application/json");
    if let Some(k) = key {
        b = b.header("x-api-key", k);
    }
    b.body(Body::from(denial_body())).unwrap()
}

fn mock_resolver() -> Arc<dyn TenantResolver> {
    Arc::new(MockResolver {
        good_key: "vk-good".into(),
        org: "org-acme".into(),
        vkey_id: "vk-42".into(),
    })
}

// ───────────────────── 离线 router 测试（无 DB）─────────────────────

#[tokio::test]
async fn records_mapped_event_with_valid_vkey() {
    let sink = CapturingAuditSink::default();
    let state = AppState::with_resolver_and_audit(Some(mock_resolver()), Arc::new(sink.clone()));
    let app = build_router(state);

    let resp = app.oneshot(post_req(Some("vk-good"))).await.unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED, "有效 vkey → 202 接受");

    let evs = sink.evs.lock().unwrap();
    assert_eq!(evs.len(), 1, "应落一条审计");
    let ev = &evs[0];
    assert_eq!(
        ev.org_id.as_deref(),
        Some("org-acme"),
        "org 服务端从 vkey 推导（非客户端自报）"
    );
    assert_eq!(ev.actor, "bottega:vk-42");
    assert_eq!(ev.action, "sandbox.deny:file-write-create");
    assert_eq!(
        ev.target.as_deref(),
        Some("node(7123) /Users/x/.ssh/id_rsa")
    );
    assert_eq!(ev.result, AuditResult::Denied);
}

#[tokio::test]
async fn rejects_invalid_or_missing_vkey_401_no_record() {
    let sink = CapturingAuditSink::default();
    let state = AppState::with_resolver_and_audit(Some(mock_resolver()), Arc::new(sink.clone()));
    let app = build_router(state);

    // 无效 key → 401。
    let resp = app.clone().oneshot(post_req(Some("vk-bad"))).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "无效 vkey → 401");
    // 缺 key（配了 resolver）→ fail-closed 401。
    let resp = app.oneshot(post_req(None)).await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "缺 key（配库）→ 401"
    );

    assert!(sink.evs.lock().unwrap().is_empty(), "鉴权拒绝绝不落审计");
}

#[tokio::test]
async fn passthrough_no_resolver_noops_202() {
    // 未配租户库（dev passthrough / anonymous）→ 接受但 noop（D3），FFLOWork 本地 JSONL 仍是事实源。
    let sink = CapturingAuditSink::default();
    let state = AppState::with_resolver_and_audit(None, Arc::new(sink.clone()));
    let app = build_router(state);

    let resp = app.oneshot(post_req(Some("whatever"))).await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::ACCEPTED,
        "passthrough → 202 noop"
    );
    assert!(
        sink.evs.lock().unwrap().is_empty(),
        "passthrough 不落审计（noop）"
    );
}

// ───────────────── 企业 P1（plan W2）：报文别名兼容 + ops 鉴权回落 ─────────────────

/// 桌面发送器真实线形（FFLODSH `upload.ts` `toSandboxDenialReport`）：snake_case
/// `schema_version`/`root_pid`，其余单词字段同名。此前的 P0 缺口：Rust camelCase 不认 → 422。
fn desktop_snake_case_body() -> String {
    serde_json::json!({
        "schema_version": 1,
        "ts": 1_700_000_000_000u64,
        "root_pid": 0,
        "process": "node",
        "pid": 7123,
        "operation": "file-write-create",
        "detail": "/example/blocked-path",
        "attributed": true
    })
    .to_string()
}

#[tokio::test]
async fn accepts_desktop_snake_case_report_and_records() {
    // TS 实际发送器形状 → 真实 Rust router：202 且映射正确落 sink（别名兼容前 422）。
    let sink = CapturingAuditSink::default();
    let state = AppState::with_resolver_and_audit(Some(mock_resolver()), Arc::new(sink.clone()));
    let app = build_router(state);

    let req = Request::builder()
        .method("POST")
        .uri("/v1/audit/sandbox")
        .header("content-type", "application/json")
        .header("x-api-key", "vk-good")
        .body(Body::from(desktop_snake_case_body()))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED, "snake_case 报文应接受");

    let evs = sink.evs.lock().unwrap();
    assert_eq!(evs.len(), 1, "snake_case 报文与 camelCase 同样映射落审计");
    assert_eq!(evs[0].action, "sandbox.deny:file-write-create");
    assert_eq!(
        evs[0].target.as_deref(),
        Some("node(7123) /example/blocked-path")
    );
}

#[tokio::test]
async fn bearer_only_key_accepted_after_ops_fallback() {
    // plan D1：ops 解析保留 x-api-key 优先，回落其余合法头——仅发 `Authorization: Bearer` 的
    // 桌面部署此前 401，现应 202 且正常落审计。
    let sink = CapturingAuditSink::default();
    let state = AppState::with_resolver_and_audit(Some(mock_resolver()), Arc::new(sink.clone()));
    let app = build_router(state);

    let req = Request::builder()
        .method("POST")
        .uri("/v1/audit/sandbox")
        .header("content-type", "application/json")
        .header("authorization", "Bearer vk-good")
        .body(Body::from(denial_body()))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED, "Bearer 回落 → 202");
    assert_eq!(sink.evs.lock().unwrap().len(), 1, "回落凭据同样落审计");
}

#[tokio::test]
async fn invalid_key_401_keeps_anthropic_envelope() {
    // plan D1：旧端点扩鉴权**不顺带改信封**——401 仍是 Anthropic 形状
    // `{"type":"error","error":{type,message}}`，不引入新端点的 code 字段。
    let sink = CapturingAuditSink::default();
    let state = AppState::with_resolver_and_audit(Some(mock_resolver()), Arc::new(sink.clone()));
    let app = build_router(state);

    let resp = app.clone().oneshot(post_req(Some("vk-bad"))).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["type"], "error", "旧端点保持 Anthropic 顶层 type:error");
    assert!(
        v["error"]["message"].is_string(),
        "Anthropic 信封有 message"
    );
    assert!(
        v["error"].get("code").is_none(),
        "旧端点不引入新信封的 code 字段（{v}）"
    );
    assert!(sink.evs.lock().unwrap().is_empty(), "拒绝不落审计");
}

// ───────────────── ③ 审计写限流（per-vkey RPM 防刷，ADR 0004 D8）─────────────────

/// 恒按构造的 metric 节流的 mock 闸——验审计端点对 RPM/TPM 判定的**差异化**处理
/// （RPM 防刷 → 429；TPM 与审计写无关 → 忽略）。
struct ThrottleGate(fflocore_metering::RateMetric);

#[async_trait]
impl fflocore_metering::RateLimitGate for ThrottleGate {
    async fn check(
        &self,
        _ctx: &fflocore_metering::RateLimitContext,
    ) -> fflocore_metering::RateLimitVerdict {
        fflocore_metering::RateLimitVerdict::Throttled {
            metric: self.0,
            retry_after_secs: Some(9),
        }
    }
    async fn record_tokens(&self, _vkey: &VirtualKeyId, _tokens: u64) {}
}

#[tokio::test]
async fn rpm_throttle_returns_429_with_retry_after_and_no_record() {
    let sink = CapturingAuditSink::default();
    let gate: Arc<dyn fflocore_metering::RateLimitGate> =
        Arc::new(ThrottleGate(fflocore_metering::RateMetric::Rpm));
    let state = AppState::with_resolver_audit_ratelimit(
        Some(mock_resolver()),
        Arc::new(sink.clone()),
        gate,
    );
    let app = build_router(state);

    let resp = app.oneshot(post_req(Some("vk-good"))).await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "RPM 超限 → 429（防刷）"
    );
    assert_eq!(
        resp.headers()
            .get("retry-after")
            .map(|v| v.to_str().unwrap()),
        Some("9"),
        "429 须携 Retry-After"
    );
    assert!(
        sink.evs.lock().unwrap().is_empty(),
        "被限流 → 绝不落审计（cheap-reject 在 map/record 之前）"
    );
}

#[tokio::test]
async fn tpm_throttle_is_ignored_audit_still_records() {
    // 审计写零 token 成本：即便闸对 TPM 判 Throttled，审计写仍放行落库——不被推理耗尽的 TPM 预算连坐。
    let sink = CapturingAuditSink::default();
    let gate: Arc<dyn fflocore_metering::RateLimitGate> =
        Arc::new(ThrottleGate(fflocore_metering::RateMetric::Tpm));
    let state = AppState::with_resolver_audit_ratelimit(
        Some(mock_resolver()),
        Arc::new(sink.clone()),
        gate,
    );
    let app = build_router(state);

    let resp = app.oneshot(post_req(Some("vk-good"))).await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::ACCEPTED,
        "TPM 节流与审计写无关 → 仍 202 接受"
    );
    assert_eq!(
        sink.evs.lock().unwrap().len(),
        1,
        "TPM 节流被忽略 → 审计仍落库"
    );
}

// ───────────────── ④ 客户端自报串长度上限（服务端不信客户端，ADR 0004 D8）─────────────────

#[tokio::test]
async fn over_long_operation_and_detail_are_truncated() {
    let sink = CapturingAuditSink::default();
    let state = AppState::with_resolver_and_audit(Some(mock_resolver()), Arc::new(sink.clone()));
    let app = build_router(state);

    // operation 超 64、detail 超 1024 的恶意/异常超长串。
    let long_op = "x".repeat(500);
    let long_detail = format!("/p/{}", "d".repeat(5000));
    let body = serde_json::json!({
        "schemaVersion": 1,
        "ts": 0u64,
        "rootPid": 1,
        "process": "node",
        "pid": 7,
        "operation": long_op,
        "detail": long_detail,
        "attributed": true
    })
    .to_string();
    let req = Request::builder()
        .method("POST")
        .uri("/v1/audit/sandbox")
        .header("content-type", "application/json")
        .header("x-api-key", "vk-good")
        .body(Body::from(body))
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);

    let evs = sink.evs.lock().unwrap();
    let ev = &evs[0];
    let op_part = ev
        .action
        .strip_prefix("sandbox.deny:")
        .expect("action 前缀");
    assert_eq!(op_part.chars().count(), 64, "operation 截到 ≤64 char");
    let detail_part = ev
        .target
        .as_deref()
        .and_then(|t| t.strip_prefix("node(7) "))
        .expect("target = process(pid) detail");
    assert_eq!(detail_part.chars().count(), 1024, "detail 截到 ≤1024 char");
}

// ───────────────────── 触库 e2e（#[ignore]，需 FFLOCORE_TEST_DATABASE_URL）─────────────────────

use fflocore_audit::DbAuditSink;
use fflocore_gateway::auth::DbTenantResolver;
use fflocore_tenancy::{AuditFilter, TenantStore, hash_key};

/// URL 走 [`fflocore_testsupport::database_url`]：env `FFLOCORE_TEST_DATABASE_URL` 优先，否则起临时 PG 容器（P0-0）；
/// 都无（且无 Docker）时自跳过。在场则惰性连接 + 应用迁移，返回已就绪 store（仿 `tenant_auth.rs`）。
async fn store_or_skip() -> Option<TenantStore> {
    let url = fflocore_testsupport::database_url().await?;
    let store = TenantStore::connect_lazy(&url).expect("FFLOCORE_TEST_DATABASE_URL 应可解析");
    store.migrate().await.expect("迁移应可应用到目标库");
    common::sweep_stale_fixture_orgs(&url).await;
    Some(store)
}

/// 唯一 nonce 前缀（`au` + 纳秒，匹配 sweep 护栏 `^[a-z]{1,3}[0-9]{15,}-`）。
fn nonce() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("系统时间应晚于 UNIX 纪元")
        .as_nanos();
    format!("au{n}")
}

#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-gateway --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn ingest_lands_org_scoped_row_over_real_pg() {
    let Some(store) = store_or_skip().await else {
        return;
    };
    let p = nonce();

    // 建租户脊柱 org→team→project→vkey（仅存 key_hash）。
    let org = OrgId(format!("{p}-org"));
    store.create_org(&org, "Acme").await.expect("建 org");
    let scope = store.scope(org.clone());
    let team = TeamId(format!("{p}-team"));
    scope
        .create_team(&team, "Eng", "test")
        .await
        .expect("建 team");
    let project = ProjectId(format!("{p}-proj"));
    scope
        .create_project(&project, &team, "Proj", "test")
        .await
        .expect("建 project");
    let raw_key = format!("vk-secret-{p}");
    let vk_id = VirtualKeyId(format!("{p}-vk"));
    scope
        .create_virtual_key(
            &vk_id,
            &team,
            &project,
            &hash_key(&raw_key),
            &["claude-3".to_string()],
            "",
            "test",
        )
        .await
        .expect("建 vkey（仅存 hash）");

    // 装配真链路：DbTenantResolver + DbAuditSink 同 store。
    let resolver: Arc<dyn TenantResolver> = Arc::new(DbTenantResolver::new(store.clone()));
    let audit: Arc<dyn AuditSink> = Arc::new(DbAuditSink::new(store.clone()));
    let state = AppState::with_resolver_and_audit(Some(resolver), audit);
    let app = build_router(state);

    // POST 原始越权事实（x-api-key = 明文 vkey）。
    let resp = app.oneshot(post_req(Some(&raw_key))).await.unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED, "有效 vkey → 202");

    // 断言①：org-scoped 审计行落库，映射正确（org 从 vkey 推导，不串租户）。
    let rows = store
        .scope(org.clone())
        .list_audit(AuditFilter::default(), 50)
        .await
        .expect("检索本 org 审计");
    let hit = rows
        .iter()
        .find(|r| r.action == "sandbox.deny:file-write-create")
        .expect("应有 sandbox.deny 审计行");
    assert_eq!(
        hit.org_id.as_deref(),
        Some(org.0.as_str()),
        "org 服务端从 vkey 推导"
    );
    assert_eq!(
        hit.actor,
        format!("bottega:{}", vk_id.0),
        "actor = bottega:<vkey_id>"
    );
    assert_eq!(
        hit.target.as_deref(),
        Some("node(7123) /Users/x/.ssh/id_rsa")
    );
    assert_eq!(hit.result, "denied", "沙箱拒绝恒 denied");

    // 断言②：org 隔离反证——另一 org 作用域查不到本 org 的沙箱审计行。
    let other = OrgId(format!("{p}-org2"));
    store.create_org(&other, "Globex").await.expect("建 org2");
    let other_rows = store
        .scope(other.clone())
        .list_audit(
            AuditFilter {
                action: Some("sandbox.deny:file-write-create".into()),
                ..Default::default()
            },
            50,
        )
        .await
        .expect("检索 org2 审计");
    assert!(
        other_rows.is_empty(),
        "他租户作用域查不到本 org 的沙箱审计行（org 行级隔离）"
    );

    // 清理（CASCADE 连带子层级）。
    store.delete_org(&org).await.ok();
    store.delete_org(&other).await.ok();
}
