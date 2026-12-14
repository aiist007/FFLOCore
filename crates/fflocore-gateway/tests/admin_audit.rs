//! P2b.5 admin 动作落审计集成测试（离线）：mock 审计 sink 捕获 reload + providers 两动作。
//!
//! 证：`/admin/reload` 落 `kernel.reload`（org=None）、`/admin/providers` 落 `provider.add`；
//! 两者经 bearer 门放行后均**同步**记入审计 sink（区别计量的 fire-and-forget）。

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use fflocore_audit::{AuditError, AuditEvent, AuditSink};
use fflocore_gateway::app::build_router;
use fflocore_gateway::state::AppState;
use tower::ServiceExt;

/// 捕获 sink（隔离库，仅验 admin handler → audit 接缝）：把收到的事件关键维度拍平进 vec。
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

const TOKEN: &str = "secret";
/// break-glass content-read token（ADR 0014 D-PRIV）：留存内容读取（检索/读记录/回放）须持它。
const CR_TOKEN: &str = "breakglass";

fn bearer() -> String {
    format!("Bearer {TOKEN}")
}

/// break-glass content-read bearer（留存内容读取专用）。
fn cr_bearer() -> String {
    format!("Bearer {CR_TOKEN}")
}

#[tokio::test]
async fn admin_actions_are_audited() {
    let sink = CapturingAuditSink::default();
    let state = AppState::with_audit_and_admin_token(Arc::new(sink.clone()), TOKEN, None, None);
    let app = build_router(state);

    // reload（无 FFLOCORE_TZ_CONFIG → 409，但动作已尝试、应落审计 Error）。
    let reload_req = Request::builder()
        .method("POST")
        .uri("/admin/reload")
        .header("authorization", bearer())
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(reload_req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT, "无配置源 → 409");

    // providers（连不通 base_url → fail-open 200 + 空草稿，应落审计 Ok）。
    let prov_req = Request::builder()
        .method("POST")
        .uri("/admin/providers")
        .header("authorization", bearer())
        .header("content-type", "application/json")
        .body(Body::from(r#"{"base_url":"http://127.0.0.1:1"}"#))
        .unwrap();
    let resp = app.oneshot(prov_req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "fail-open → 200");

    let evs = sink.evs.lock().unwrap();
    assert!(
        evs.iter()
            .any(|e| e.action == "kernel.reload" && e.org_id.is_none()),
        "应落 kernel.reload 审计（org=None）: {evs:?}"
    );
    assert!(
        evs.iter().any(|e| e.action == "provider.add"
            && e.org_id.is_none()
            && e.target.as_deref() == Some("http://127.0.0.1:1")),
        "应落 provider.add 审计（target=base_url）: {evs:?}"
    );
    // F2：actor = 默认 `admin`（未配 FFLOCORE_ADMIN_ACTOR）+ RBAC 角色后缀（旧单 token → superadmin）。
    assert!(
        evs.iter().all(|e| e.actor == "admin:superadmin"),
        "未配 admin_actor → actor=admin + 角色 superadmin: {evs:?}"
    );
}

// ---- P5.1 读取层：read → org-scoped 审计（用户拍板③：search/get/replay 全记）----

/// mock 读取层：search 返空页、replay 返脱敏空内容包（够验「读 → 落审计」接缝，不依赖 CH）。
struct MockReader;

fn sample_meta(org: &str, trace: &str) -> fflocore_retention::RecordMeta {
    fflocore_retention::RecordMeta {
        org_id: org.to_string(),
        ts: "2026-06-06 10:00:00.000".to_string(),
        trace_id: trace.to_string(),
        request_id: String::new(),
        team_id: "team".to_string(),
        project_id: "proj".to_string(),
        virtual_key_id: "vk".to_string(),
        model: "gpt-4o".to_string(),
        provider: "openai".to_string(),
        finish_reason: "stop".to_string(),
        streaming: 0,
        input_tokens: 1,
        output_tokens: 1,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_write_tokens: 0,
        cost_usd: None,
        latency_ms: None,
        ttft_ms: None,
        route_decision: "gpt-4o".to_string(),
        retention_tier: "metadata".to_string(),
        req_s3_key: String::new(),
        resp_s3_key: String::new(),
        thinking_s3_key: String::new(),
        redacted_at_capture: 0,    // F11：mock 夹具默认未脱敏
        session_id: String::new(), // 会话身份：mock 夹具不带
        subagent: String::new(),
    }
}

#[async_trait]
impl fflocore_retention::RetentionReader for MockReader {
    async fn get_record(
        &self,
        org_id: &str,
        trace_id: &str,
    ) -> Result<Option<fflocore_retention::RecordMeta>, fflocore_retention::RetentionError> {
        Ok(Some(sample_meta(org_id, trace_id)))
    }
    async fn search(
        &self,
        _q: &fflocore_retention::RecordQuery,
    ) -> Result<fflocore_retention::RecordPage, fflocore_retention::RetentionError> {
        Ok(fflocore_retention::RecordPage {
            rows: vec![],
            next_cursor: None,
        })
    }
    async fn replay(
        &self,
        org_id: &str,
        trace_id: &str,
    ) -> Result<Option<fflocore_retention::ReplayBundle>, fflocore_retention::RetentionError> {
        Ok(Some(fflocore_retention::ReplayBundle {
            meta: sample_meta(org_id, trace_id),
            request: None,
            response: None,
            thinking: None,
            redaction_note: fflocore_retention::RedactionNote {
                tier: "metadata".to_string(),
                redacted_at_capture: true,
                note: "test".to_string(),
            },
        }))
    }
    async fn summary(
        &self,
        _q: &fflocore_retention::SummaryQuery,
    ) -> Result<fflocore_retention::RetentionSummary, fflocore_retention::RetentionError> {
        Ok(fflocore_retention::RetentionSummary::default())
    }
}

#[tokio::test]
async fn retention_metadata_audited_and_static_content_token_fail_closed() {
    let sink = CapturingAuditSink::default();
    let state = AppState::with_reader_audit_admin(
        Arc::new(MockReader),
        Arc::new(sink.clone()),
        TOKEN,
        CR_TOKEN,
    );
    let app = build_router(state);

    // 内容检索/回放 = break-glass：**静态 content-read token 已废弃**（migration 0015）。离线 app 无 tenant_admin/
    // 无 key → 401 fail-closed（绝不裸看，未达 handler、无内容审计）。内容读经动态 bgk_ key 的端到端审计
    // （actor=`break-glass:<requested_by>`）由 break_glass_store 触库测试 + 真机覆盖。
    for uri in ["/admin/retention/acme", "/admin/retention/acme/t-1/replay"] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(uri)
                    .header("authorization", cr_bearer())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "废弃静态内容读 token → 401: {uri}"
        );
    }

    // summary（B3 聚合 = 元数据/非内容，ReadCatalog 档）→ 持角色 token → 200 + 落 retention.summary 审计。
    let sm = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/admin/retention/acme/summary?bucket=day")
                .header("authorization", bearer())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        sm.status(),
        StatusCode::OK,
        "summary（角色档）命中 reader → 200"
    );

    let evs = sink.evs.lock().unwrap();
    // B3 聚合（元数据/非内容）记 + org-scoped（org_id=Some → 进 GET /admin/audit/{org}）+ actor 标角色。
    assert!(
        evs.iter().any(|e| e.action == "retention.summary"
            && e.org_id.as_deref() == Some("acme")
            && e.target.as_deref() == Some("retention:acme/summary")),
        "summary 应落 org-scoped 审计: {evs:?}"
    );
    assert!(
        evs.iter()
            .filter(|e| e.action == "retention.summary")
            .all(|e| e.actor == "admin:superadmin"),
        "summary actor 应为 admin:superadmin（角色档）: {evs:?}"
    );
    // 废弃静态 token 的内容读 401 未达 handler → 无内容审计行（治「裸看」从源头）。
    assert!(
        !evs.iter()
            .any(|e| e.action == "retention.search" || e.action == "retention.replay"),
        "废弃静态内容读 token 不应达内容 handler、无内容审计: {evs:?}"
    );
}

#[tokio::test]
async fn deprecated_static_content_token_fail_closed_no_audit() {
    // migration 0015：静态 content-read token 已废弃。离线 app（无 tenant_admin/无 key）用它打内容端点 → 401
    // （未达 handler），不留内容审计行。内容读经动态 bgk_ key 的 503-先留痕等行为由真机/触库 e2e 覆盖。
    let sink = CapturingAuditSink::default();
    let state = AppState::with_audit_and_admin_token(Arc::new(sink.clone()), TOKEN, None, None);
    let app = build_router(state);
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/admin/retention/acme")
                .header("authorization", cr_bearer())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "废弃静态内容读 token → 401"
    );
    let evs = sink.evs.lock().unwrap();
    assert!(
        !evs.iter().any(|e| e.action == "retention.search"),
        "未达 handler → 无内容审计: {evs:?}"
    );
}

// ---- P5.2a 知识抽取导出：opt-in 门 + 落 retention.export 审计（含 403/503 先留痕）----

/// mock 导出层：回显 applied_filter + 一行（够验「opt-in 门 + 导出 → 落审计」接缝，不依赖 CH）。
struct MockExporter;

#[async_trait]
impl fflocore_retention::ExtractionExporter for MockExporter {
    async fn export(
        &self,
        eq: &fflocore_retention::ExportQuery,
    ) -> Result<fflocore_retention::ExportPage, fflocore_retention::RetentionError> {
        Ok(fflocore_retention::ExportPage {
            schema_version: fflocore_retention::EXPORT_SCHEMA_VERSION.to_string(),
            source_retention_ttl_days: fflocore_retention::RETENTION_TTL_DAYS,
            applied_filter: eq.filter.clone(),
            rows: vec![],
            next_cursor: None,
        })
    }
}

/// AC8：未配 CH（exporter=None）→ 导出 503 + 先留痕 retention.export Error。
#[tokio::test]
async fn export_not_configured_503_with_audit() {
    let sink = CapturingAuditSink::default();
    let state = AppState::with_audit_and_admin_token(Arc::new(sink.clone()), TOKEN, None, None);
    let app = build_router(state);
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/admin/retention/acme/export")
                .header("authorization", bearer())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "未配 exporter → 503"
    );
    let evs = sink.evs.lock().unwrap();
    assert!(
        evs.iter().any(|e| e.action == "retention.export"
            && e.org_id.as_deref() == Some("acme")
            && matches!(e.result, fflocore_audit::AuditResult::Error(_))),
        "503 未配也应留痕（retention.export Error）: {evs:?}"
    );
}

/// AC7：未 opt-in org → 403 + body `type=mining_not_opted_in` + 先留痕。
#[tokio::test]
async fn export_not_opted_in_403_with_audit() {
    let sink = CapturingAuditSink::default();
    // exporter 在位、但 opt-in 集为空 → acme 未 opt-in。
    let state = AppState::with_exporter_optin_audit_admin(
        Arc::new(MockExporter),
        Vec::<String>::new(),
        Arc::new(sink.clone()),
        TOKEN,
    );
    let app = build_router(state);
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/admin/retention/acme/export")
                .header("authorization", bearer())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN, "未 opt-in → 403");
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        json["error"]["type"], "mining_not_opted_in",
        "未 opt-in 应有专属错误码（机器可辨）: {json}"
    );
    let evs = sink.evs.lock().unwrap();
    assert!(
        evs.iter().any(|e| e.action == "retention.export"
            && e.org_id.as_deref() == Some("acme")
            && matches!(e.result, fflocore_audit::AuditResult::Error(_))),
        "未 opt-in 403 也应留痕: {evs:?}"
    );
}

/// AC7/11/14：opt-in org → 200 ExportPage（证路由命中 export 而非 {trace}）+ 落审计 target 带 filter 指纹。
#[tokio::test]
async fn export_opted_in_200_audited_with_fingerprint() {
    let sink = CapturingAuditSink::default();
    let state = AppState::with_exporter_optin_audit_admin(
        Arc::new(MockExporter),
        vec!["acme".to_string()],
        Arc::new(sink.clone()),
        TOKEN,
    );
    let app = build_router(state);
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/admin/retention/acme/export?min_output_tokens=5&team_id=hr&exclude_finish_reasons=error")
                .header("authorization", bearer())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "opt-in + exporter → 200（且路由命中 export 而非 {{trace}}=export，AC14）"
    );
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        json["schema_version"], "p5.2a.v1",
        "响应是 ExportPage（证路由到 export_retention）: {json}"
    );
    assert_eq!(json["source_retention_ttl_days"], 90, "D-TTL 锚点在响应");
    assert_eq!(
        json["applied_filter"]["min_output_tokens"], 5,
        "applied_filter 回显机械启发式"
    );

    let evs = sink.evs.lock().unwrap();
    assert!(
        evs.iter().any(|e| e.action == "retention.export"
            && e.org_id.as_deref() == Some("acme")
            && matches!(e.result, fflocore_audit::AuditResult::Ok)
            && e.target
                .as_deref()
                .is_some_and(|t| t.starts_with("retention:acme?")
                    && t.contains("min_out=5")
                    && t.contains("team=hr"))),
        "导出落 retention.export 审计 + target 带 filter 指纹（grok P2）: {evs:?}"
    );
}

// ---- P5.2b·F9.3.2 去重冗余报告：opt-in 门 + 落 retention.dedup 审计（含 403/503 先留痕）----

/// mock 去重层：回显一个簇（够验「opt-in 门 + 去重 → 落审计」接缝，不依赖 CH）。
struct MockDedupAnalyzer;

#[async_trait]
impl fflocore_retention::DedupAnalyzer for MockDedupAnalyzer {
    async fn analyze(
        &self,
        dq: &fflocore_retention::DedupQuery,
    ) -> Result<fflocore_retention::DedupReport, fflocore_retention::RetentionError> {
        Ok(fflocore_retention::DedupReport {
            schema_version: fflocore_retention::DEDUP_SCHEMA_VERSION.to_string(),
            min_count: dq.min_count.max(fflocore_retention::MIN_DUP_COUNT),
            exact_clusters: vec![fflocore_retention::ExactDupCluster {
                fingerprint: "deadbeef".to_string(),
                model: "gpt-4o".to_string(),
                count: 3,
                total_input_tokens: 30,
                sample_trace_id: "t-sample".to_string(),
            }],
            // F9.3.4 rollup（count=3,total=30 → redundant=2, savable=floor(30*2/3)=20, advisory, 非下界）。
            rollup: fflocore_retention::DedupRollup {
                maturity: fflocore_retention::DEDUP_SAVINGS_MATURITY.to_string(),
                cluster_count: 1,
                redundant_request_count: 2,
                advisory_savable_input_tokens: 20,
                is_lower_bound: false,
            },
            boilerplate: vec![],
            truncated: false,
        })
    }
}

/// 未配 CH（analyzer=None）→ 去重 503 + 先留痕 retention.dedup Error。
#[tokio::test]
async fn dedup_not_configured_503_with_audit() {
    let sink = CapturingAuditSink::default();
    let state = AppState::with_audit_and_admin_token(Arc::new(sink.clone()), TOKEN, None, None);
    let app = build_router(state);
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/admin/retention/acme/dedup")
                .header("authorization", bearer())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "未配 analyzer → 503"
    );
    let evs = sink.evs.lock().unwrap();
    assert!(
        evs.iter().any(|e| e.action == "retention.dedup"
            && e.org_id.as_deref() == Some("acme")
            && matches!(e.result, fflocore_audit::AuditResult::Error(_))),
        "503 未配也应留痕（retention.dedup Error）: {evs:?}"
    );
}

/// 未 opt-in org → 403 + body `type=mining_not_opted_in` + 先留痕。
#[tokio::test]
async fn dedup_not_opted_in_403_with_audit() {
    let sink = CapturingAuditSink::default();
    let state = AppState::with_dedup_optin_audit_admin(
        Arc::new(MockDedupAnalyzer),
        Vec::<String>::new(),
        Arc::new(sink.clone()),
        TOKEN,
    );
    let app = build_router(state);
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/admin/retention/acme/dedup")
                .header("authorization", bearer())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN, "未 opt-in → 403");
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        json["error"]["type"], "mining_not_opted_in",
        "未 opt-in 应有专属错误码（机器可辨）: {json}"
    );
    let evs = sink.evs.lock().unwrap();
    assert!(
        evs.iter().any(|e| e.action == "retention.dedup"
            && e.org_id.as_deref() == Some("acme")
            && matches!(e.result, fflocore_audit::AuditResult::Error(_))),
        "未 opt-in 403 也应留痕: {evs:?}"
    );
}

/// opt-in org → 200 DedupReport（证路由命中 dedup 而非 {trace}）+ 落审计 target 带 filter 指纹。
#[tokio::test]
async fn dedup_opted_in_200_audited_with_fingerprint() {
    let sink = CapturingAuditSink::default();
    let state = AppState::with_dedup_optin_audit_admin(
        Arc::new(MockDedupAnalyzer),
        vec!["acme".to_string()],
        Arc::new(sink.clone()),
        TOKEN,
    );
    let app = build_router(state);
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/admin/retention/acme/dedup?min_count=3&team_id=hr")
                .header("authorization", bearer())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "opt-in + analyzer → 200（且路由命中 dedup 而非 {{trace}}=dedup）"
    );
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        json["schema_version"], "p5.2b.dedup.v1",
        "响应是 DedupReport（证路由到 dedup_retention）: {json}"
    );
    assert_eq!(json["exact_clusters"][0]["count"], 3, "簇计数回显");
    assert_eq!(
        json["exact_clusters"][0]["fingerprint"], "deadbeef",
        "指纹哈希（非内容）"
    );
    // F9.3.4：rollup 经真实 axum 栈序列化进响应（advisory 成色 + 可省 token + 非下界）。
    assert_eq!(
        json["rollup"]["maturity"], "advisory",
        "rollup 标 advisory 成色: {json}"
    );
    assert_eq!(json["rollup"]["advisory_savable_input_tokens"], 20);
    assert_eq!(json["rollup"]["redundant_request_count"], 2);
    assert_eq!(json["rollup"]["is_lower_bound"], false, "非截断 → 非下界");

    let evs = sink.evs.lock().unwrap();
    assert!(
        evs.iter().any(|e| e.action == "retention.dedup"
            && e.org_id.as_deref() == Some("acme")
            && matches!(e.result, fflocore_audit::AuditResult::Ok)
            && e.target
                .as_deref()
                .is_some_and(|t| t.starts_with("retention:acme?")
                    && t.contains("min_count=3")
                    && t.contains("team=hr"))),
        "去重落 retention.dedup 审计 + target 带 filter 指纹: {evs:?}"
    );
}

#[tokio::test]
async fn no_audit_sink_still_serves_admin() {
    // 未注入审计 sink（audit=None）：admin 动作正常服务、不 panic（passthrough 不审计）。
    use fflocore_config::GatewayConfig;
    let config = GatewayConfig {
        admin_token: Some(TOKEN.to_string()),
        ..GatewayConfig::default()
    };
    let app = build_router(AppState::bootstrap(&config).await);
    let req = Request::builder()
        .method("POST")
        .uri("/admin/reload")
        .header("authorization", bearer())
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::CONFLICT,
        "无审计 sink 不影响 admin 动作（仍 409）"
    );
}

// ---- 实时路由模式开关端点（B2）：未配路由策略时的 GET/PUT 行为 + 审计接缝 ----

#[tokio::test]
async fn get_routing_unconfigured_returns_status_not_error() {
    // 未配 FFLOCORE_ROUTING_POLICIES：GET 路由现状返 200 + configured=false（路由未启用即一种状态）。
    let sink = CapturingAuditSink::default();
    let state = AppState::with_audit_and_admin_token(Arc::new(sink.clone()), TOKEN, None, None);
    let app = build_router(state);
    let req = Request::builder()
        .method("GET")
        .uri("/admin/routing/default")
        .header("authorization", bearer())
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "未配 → GET 返 200 状态视图");
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["configured"], false, "未配 → configured=false");
    assert_eq!(v["mode"], "none", "未配 → mode=none");
}

#[tokio::test]
async fn set_routing_mode_unconfigured_409_and_audited() {
    // 未配路由策略文件：PUT 切模式 → 409（无策略可改，与 set_routing 同款语义），且动作落审计（Error）。
    let sink = CapturingAuditSink::default();
    let state = AppState::with_audit_and_admin_token(Arc::new(sink.clone()), TOKEN, None, None);
    let app = build_router(state);
    let req = Request::builder()
        .method("PUT")
        .uri("/admin/routing/default")
        .header("authorization", bearer())
        .header("content-type", "application/json")
        .body(Body::from(r#"{"mode":"live"}"#))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT, "未配路由策略 → 409");
    let evs = sink.evs.lock().unwrap();
    assert!(
        evs.iter().any(|e| e.action == "routing.set_mode"
            && e.org_id.is_none()
            && e.target.as_deref() == Some("default:live")),
        "PUT 失败也应落 routing.set_mode 审计（default 回落策略=平台级 → org_id=None）: {evs:?}"
    );
}

#[tokio::test]
async fn set_routing_mode_happy_path_writes_file_reloads_and_audits_ok() {
    // B2 happy-path 组合（grok 复核遗留 e2e 缺口）：**已配**路由策略文件 → GET 读现状 → PUT 切 mode：
    // ① 文件被外科式改写（mode 落盘）② reload_router 热重建生效（router 由 None → Some）
    // ③ 响应回显新 mode ④ 强制落审计 routing.set_mode（result=Ok）。纯条件档（无语义）故无需 embedder。
    use fflocore_audit::AuditResult;

    // 临时文件名带 pid 后缀，保证**跨进程**唯一（CI 并发 / 分片 / 手动同跑两个 cargo 不撞），
    // 对齐 protocol_native_live.rs 的进程隔离写法。
    let path = std::env::temp_dir().join(format!(
        "fflocore-e2e-routing-mode-happy-{}.toml",
        std::process::id()
    ));
    std::fs::write(
        &path,
        "[[routing_policy]]\nmode = \"shadow\"\n\
         [[routing_policy.conditional]]\ntarget_model = \"cheap\"\n\
         when = { type = \"model\", op = \"eq\", value = \"gpt-4\" }\n",
    )
    .unwrap();

    let sink = CapturingAuditSink::default();
    let state =
        AppState::with_routing_audit_admin(path.clone(), Arc::new(sink.clone()), TOKEN, None);
    assert!(
        state.router().is_none(),
        "构造时 router 尚未建（GET 直读文件、PUT 后才热建）"
    );
    let app = build_router(state.clone());

    // GET：已配 → 200 + configured=true + 当前 mode=shadow + 条件规则计数。
    let get_req = Request::builder()
        .method("GET")
        .uri("/admin/routing/default")
        .header("authorization", bearer())
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(get_req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "已配 → GET 200");
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["configured"], true, "已配 → configured=true");
    assert_eq!(v["mode"], "shadow", "初始 mode=shadow");
    assert_eq!(v["conditional_rules"], 1, "一条条件规则");

    // PUT：切 live → 200 + 回显新 mode。
    let put_req = Request::builder()
        .method("PUT")
        .uri("/admin/routing/default")
        .header("authorization", bearer())
        .header("content-type", "application/json")
        .body(Body::from(r#"{"mode":"live"}"#))
        .unwrap();
    let resp = app.oneshot(put_req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "已配 PUT 切 mode → 200");
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["mode"], "live", "PUT 响应回显新 mode=live");

    // ① 文件真被改写（mode 落盘，注释/格式靠 toml_edit 保留——此处只验 mode 行）。
    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert!(
        on_disk.contains("mode = \"live\""),
        "PUT 应外科式把 mode 改成 live 写回文件：{on_disk}"
    );

    // ② reload_router 已生效：router 由 None → Some（热重建换上）。
    assert!(
        state.router().is_some(),
        "PUT 成功后 reload_router 应热建出 router（None → Some）"
    );

    // ④ 强制落审计：routing.set_mode target=default:live result=Ok。
    let evs = sink.evs.lock().unwrap();
    assert!(
        evs.iter().any(|e| e.action == "routing.set_mode"
            && e.org_id.is_none()
            && e.target.as_deref() == Some("default:live")
            && e.result == AuditResult::Ok),
        "PUT 成功应落 routing.set_mode 审计（default 回落=平台级 org_id=None + result=Ok）: {evs:?}"
    );
    drop(evs);

    let _ = std::fs::remove_file(&path);
}

// ---- 实时路由 · 语义降本档 CRUD（Option A）：阈值 / upsert / delete 端点 e2e + 审计 ----

/// off 档语义策略（2 类别）——off 不 embed，故 `with_routing_audit_admin`（embedder=None）可热重建。
const SEM_E2E_FIXTURE: &str = "[[routing_policy]]\nmode = \"off\"\n\
    [routing_policy.semantic]\nscore_threshold = 0.8\n\
    [[routing_policy.semantic.categories]]\nname = \"simple\"\n\
    utterances = [\"hi\"]\ntarget_model = \"cheap-model\"\ntier = \"cheap\"\n\
    [[routing_policy.semantic.categories]]\nname = \"hard\"\n\
    utterances = [\"prove\"]\ntarget_model = \"strong-model\"\ntier = \"strong\"\n";

/// 写一份带 pid+tag 后缀的临时策略文件（跨进程唯一），返回路径。
fn temp_routing_file(tag: &str, content: &str) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!(
        "fflocore-e2e-sem-{tag}-{}.toml",
        std::process::id()
    ));
    std::fs::write(&p, content).unwrap();
    p
}

/// 发一条带 bearer 的 admin 请求，返回 (status, json body)。
async fn send_admin(
    app: axum::Router,
    method: &str,
    uri: &str,
    body: Option<&str>,
) -> (StatusCode, serde_json::Value) {
    let builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", bearer());
    let req = match body {
        Some(j) => builder
            .header("content-type", "application/json")
            .body(Body::from(j.to_string()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    };
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, v)
}

#[tokio::test]
async fn semantic_threshold_put_writes_file_and_audits_ok() {
    let path = temp_routing_file("threshold", SEM_E2E_FIXTURE);
    let sink = CapturingAuditSink::default();
    let state =
        AppState::with_routing_audit_admin(path.clone(), Arc::new(sink.clone()), TOKEN, None);
    let app = build_router(state);

    let (status, v) = send_admin(
        app,
        "PUT",
        "/admin/routing/default/semantic/threshold",
        Some(r#"{"score_threshold":0.9}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "已配语义块 PUT 阈值 → 200: {v}");
    assert_eq!(v["configured"], true);

    // 文件落盘（用 contains 验，避开 f32→json 精度坑）。
    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert!(
        on_disk.contains("score_threshold = 0.9"),
        "阈值应改写落盘：{on_disk}"
    );
    // 类别不动（外科改只碰 threshold）。
    assert!(on_disk.contains("name = \"simple\"") && on_disk.contains("name = \"hard\""));

    let evs = sink.evs.lock().unwrap();
    assert!(
        evs.iter()
            .any(|e| e.action == "routing.set_semantic_threshold"
                && e.org_id.is_none()
                && e.target.as_deref() == Some("default:0.9")
                && e.result == fflocore_audit::AuditResult::Ok),
        "应落 routing.set_semantic_threshold 审计 Ok（default 回落=平台级 org_id=None）: {evs:?}"
    );
    drop(evs);
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn semantic_category_upsert_then_delete_happy_audited() {
    let path = temp_routing_file("catcrud", SEM_E2E_FIXTURE);
    let sink = CapturingAuditSink::default();
    let state =
        AppState::with_routing_audit_admin(path.clone(), Arc::new(sink.clone()), TOKEN, None);
    let app = build_router(state);

    // upsert 新类别 medium → 200 + 响应含 3 类别。
    let (status, v) = send_admin(
        app.clone(),
        "PUT",
        "/admin/routing/default/semantic/categories/medium",
        Some(r#"{"utterances":["explain this"],"target_model":"mid-model","tier":"unknown"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "upsert 新类别 → 200: {v}");
    let cats = v["semantic_categories"].as_array().expect("应有类别数组");
    assert_eq!(cats.len(), 3, "应有 3 类别（simple/hard/medium）: {v}");
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("mid-model")
    );

    // delete medium → 200 + 响应回到 2 类别。
    let (status, v) = send_admin(
        app,
        "DELETE",
        "/admin/routing/default/semantic/categories/medium",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "delete 类别 → 200: {v}");
    assert_eq!(
        v["semantic_categories"].as_array().unwrap().len(),
        2,
        "删后应回到 2 类别"
    );
    assert!(
        !std::fs::read_to_string(&path)
            .unwrap()
            .contains("mid-model")
    );

    let evs = sink.evs.lock().unwrap();
    assert!(
        evs.iter().any(|e| e.action == "routing.upsert_category"
            && e.org_id.is_none()
            && e.target.as_deref() == Some("default:medium")
            && e.result == fflocore_audit::AuditResult::Ok),
        "应落 routing.upsert_category Ok（default 回落=平台级 org_id=None）: {evs:?}"
    );
    assert!(
        evs.iter().any(|e| e.action == "routing.delete_category"
            && e.org_id.is_none()
            && e.target.as_deref() == Some("default:medium")
            && e.result == fflocore_audit::AuditResult::Ok),
        "应落 routing.delete_category Ok（default 回落=平台级 org_id=None）: {evs:?}"
    );
    drop(evs);
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn semantic_put_on_pure_conditional_409_and_audited() {
    // 纯条件策略（无 [semantic]）→ upsert 语义 409（不凭空建块）+ 审计 Error。
    let path = temp_routing_file("noblock", "[[routing_policy]]\nmode = \"shadow\"\n");
    let sink = CapturingAuditSink::default();
    let state =
        AppState::with_routing_audit_admin(path.clone(), Arc::new(sink.clone()), TOKEN, None);
    let app = build_router(state);

    let (status, _v) = send_admin(
        app,
        "PUT",
        "/admin/routing/default/semantic/categories/x",
        Some(r#"{"utterances":["a"],"target_model":"m","tier":"cheap"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "无 [semantic] 块 → 409");

    let evs = sink.evs.lock().unwrap();
    assert!(
        evs.iter().any(|e| e.action == "routing.upsert_category"
            && matches!(e.result, fflocore_audit::AuditResult::Error(_))),
        "失败也应落审计 Error: {evs:?}"
    );
    drop(evs);
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn semantic_threshold_out_of_range_400() {
    let path = temp_routing_file("badthreshold", SEM_E2E_FIXTURE);
    let sink = CapturingAuditSink::default();
    let state =
        AppState::with_routing_audit_admin(path.clone(), Arc::new(sink.clone()), TOKEN, None);
    let app = build_router(state);

    let (status, _v) = send_admin(
        app,
        "PUT",
        "/admin/routing/default/semantic/threshold",
        Some(r#"{"score_threshold":1.5}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "阈值越界 → 400");
    // 文件未被改（前置校验在写之前）。
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("score_threshold = 0.8")
    );
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn semantic_delete_last_category_409() {
    let path = temp_routing_file(
        "lastcat",
        "[[routing_policy]]\nmode = \"off\"\n\
         [routing_policy.semantic]\nscore_threshold = 0.8\n\
         [[routing_policy.semantic.categories]]\nname = \"only\"\n\
         utterances = [\"a\"]\ntarget_model = \"m\"\ntier = \"cheap\"\n",
    );
    let sink = CapturingAuditSink::default();
    let state =
        AppState::with_routing_audit_admin(path.clone(), Arc::new(sink.clone()), TOKEN, None);
    let app = build_router(state);

    let (status, _v) = send_admin(
        app,
        "DELETE",
        "/admin/routing/default/semantic/categories/only",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "删最后一条 → 409");
    // 类别仍在（拒删未落盘）。
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("name = \"only\"")
    );
    let _ = std::fs::remove_file(&path);
}

// ── 条件路由规则 CRUD（C：完整递归编辑）e2e：append/update/delete 经 handler（含审计 + 热重建 + 双语义 + 任意嵌套树）──

/// 纯条件策略（无 semantic，故 embedder=None 也能热重建）：规则0=单叶、规则1=复杂嵌套。
const COND_E2E_FIXTURE: &str = "[[routing_policy]]\nmode = \"live\"\n\
    [[routing_policy.conditional]]\nname = \"flat\"\ntarget_model = \"gpt-4o\"\n\
    when = { type = \"tag\", key = \"role\", op = \"eq\", value = \"legal\" }\n\
    [[routing_policy.conditional]]\nname = \"complex\"\ntarget_model = \"claude-3\"\n\
    when = { type = \"all\", conditions = [ { type = \"tag\", key = \"role\", op = \"eq\", value = \"eng\" }, { type = \"not\", condition = { type = \"tag\", key = \"task\", op = \"eq\", value = \"x\" } } ] }\n";

#[tokio::test]
async fn conditional_append_update_delete_happy_audited() {
    let path = temp_routing_file("condcrud", COND_E2E_FIXTURE);
    let sink = CapturingAuditSink::default();
    let state =
        AppState::with_routing_audit_admin(path.clone(), Arc::new(sink.clone()), TOKEN, None);
    let app = build_router(state);

    // POST 追加一条扁平规则 → 200 + 3 条。
    let (status, v) = send_admin(
        app.clone(),
        "POST",
        "/admin/routing/default/conditional",
        Some(
            r#"{"name":"vip","target_model":"gpt-4o","when":{"type":"tag","key":"tier","op":"eq","value":"vip"}}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "append 扁平规则 → 200: {v}");
    let rules = v["conditional"].as_array().expect("应有 conditional 数组");
    assert_eq!(rules.len(), 3, "原 2 + 新 1: {v}");
    assert_eq!(rules[2]["target_model"], "gpt-4o");
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("value = \"vip\""),
        "新规则落盘"
    );

    // PUT 改 idx2 元数据（when 省略）→ 200 + target 改 + when 字节不动。
    let (status, v) = send_admin(
        app.clone(),
        "PUT",
        "/admin/routing/default/conditional/2",
        Some(r#"{"name":"vip","target_model":"gpt-4o-mini"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "meta-only update → 200: {v}");
    assert_eq!(v["conditional"][2]["target_model"], "gpt-4o-mini");
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("value = \"vip\"")
    );

    // DELETE idx2 → 200 + 回到 2 条。
    let (status, v) = send_admin(app, "DELETE", "/admin/routing/default/conditional/2", None).await;
    assert_eq!(status, StatusCode::OK, "delete → 200: {v}");
    assert_eq!(v["conditional"].as_array().unwrap().len(), 2, "删后回 2 条");

    let evs = sink.evs.lock().unwrap();
    assert!(
        evs.iter().any(|e| e.action == "routing.append_conditional"
            && e.org_id.is_none()
            && e.target.as_deref() == Some("default:vip")
            && e.result == fflocore_audit::AuditResult::Ok),
        "应落 append_conditional Ok（default 回落=平台级 org_id=None）: {evs:?}"
    );
    assert!(
        evs.iter().any(|e| e.action == "routing.update_conditional"
            && e.org_id.is_none()
            && e.target.as_deref() == Some("default:#2")
            && e.result == fflocore_audit::AuditResult::Ok),
        "应落 update_conditional Ok（default 回落=平台级 org_id=None）: {evs:?}"
    );
    assert!(
        evs.iter().any(|e| e.action == "routing.delete_conditional"
            && e.org_id.is_none()
            && e.target.as_deref() == Some("default:#2")
            && e.result == fflocore_audit::AuditResult::Ok),
        "应落 delete_conditional Ok（default 回落=平台级 org_id=None）: {evs:?}"
    );
    drop(evs);
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn conditional_update_when_on_complex_rule_succeeds_audited() {
    // C：规则1 原是复杂嵌套 → 带 when 改其谓词现在成功（B+ 的 409 只读闸已拆）+ 审计 Ok；新嵌套 when 落盘。
    let path = temp_routing_file("condcomplexupd", COND_E2E_FIXTURE);
    let sink = CapturingAuditSink::default();
    let state =
        AppState::with_routing_audit_admin(path.clone(), Arc::new(sink.clone()), TOKEN, None);
    let app = build_router(state);

    let (status, _v) = send_admin(
        app,
        "PUT",
        "/admin/routing/default/conditional/1",
        Some(
            r#"{"target_model":"claude-3","when":{"type":"any","conditions":[{"type":"tag","key":"role","op":"eq","value":"x"},{"type":"not","condition":{"type":"model","op":"prefix","value":"gpt"}}]}}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "C：改复杂规则 when → 200");
    // 新 when（any 含内层 not(model)）落盘，旧 task 叶子被覆盖。
    let written = std::fs::read_to_string(&path).unwrap();
    assert!(
        written.contains("type = \"any\""),
        "新 when 落盘: {written}"
    );
    assert!(written.contains("value = \"gpt\""), "新 when 内层值落盘");

    let evs = sink.evs.lock().unwrap();
    assert!(
        evs.iter().any(|e| e.action == "routing.update_conditional"
            && matches!(e.result, fflocore_audit::AuditResult::Ok)),
        "改复杂规则成功应落审计 Ok: {evs:?}"
    );
    drop(evs);
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn conditional_append_nested_shape_succeeds() {
    // C：提交嵌套树（all 含 not）→ 200（B+ 的 400 闸已拆；后端仅校验 op/field）；落盘 3 条。
    let path = temp_routing_file("condnested", COND_E2E_FIXTURE);
    let sink = CapturingAuditSink::default();
    let state =
        AppState::with_routing_audit_admin(path.clone(), Arc::new(sink.clone()), TOKEN, None);
    let app = build_router(state);

    let (status, v) = send_admin(
        app,
        "POST",
        "/admin/routing/default/conditional",
        Some(
            r#"{"target_model":"m","when":{"type":"all","conditions":[{"type":"tag","key":"a","op":"eq","value":"1"},{"type":"not","condition":{"type":"tag","key":"b","op":"eq","value":"2"}}]}}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "C：嵌套 when → 200: {v}");
    // 落盘：原 2 条 + 新 1 条（嵌套树）。
    let seeds =
        fflocore_config::parse_routing_policies_str(&std::fs::read_to_string(&path).unwrap())
            .unwrap();
    assert_eq!(seeds[0].conditional.len(), 3);
    let _ = std::fs::remove_file(&path);
}

// ── 审计 org 化分流（codex P2 修复）：真租户路由 → org 维 / `default` 回落 → 全局 ──

#[tokio::test]
async fn create_routing_policy_for_real_org_audits_org_scoped() {
    // 为**真租户**（org != "default"）新建路由策略 → 审计记到该租户名下（org_id=Some(acme)）。
    // 证 audit_routing_action 对真租户走 org 维（与上方多个 default 用例的 org_id=None 形成对照）：
    // 即「default 平台回落记全局、真租户路由记 org 维」的分流（防 default 伪 org 与真租户 id 撞车，codex P2）。
    let path = temp_routing_file("createorgscoped", "[[routing_policy]]\nmode = \"shadow\"\n");
    let sink = CapturingAuditSink::default();
    let state =
        AppState::with_routing_audit_admin(path.clone(), Arc::new(sink.clone()), TOKEN, None);
    let app = build_router(state);

    let (status, _v) = send_admin(
        app,
        "POST",
        "/admin/routing/acme",
        Some(r#"{"mode":"off"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "为真租户新建路由策略 → 200");

    let evs = sink.evs.lock().unwrap();
    assert!(
        evs.iter().any(|e| e.action == "routing.create_policy"
            && e.org_id.as_deref() == Some("acme")
            && e.target.as_deref() == Some("acme:off")
            && e.result == fflocore_audit::AuditResult::Ok),
        "真租户路由动作应记到该租户名下（org_id=Some(acme)），与 default→全局分流: {evs:?}"
    );
    drop(evs);
    let _ = std::fs::remove_file(&path);
}
