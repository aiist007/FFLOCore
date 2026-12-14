//! full 档 e2e：`DbRetentionSink`(full) → req/resp/thinking 入 S3 + CH 行存引用 key。需 **CH + MinIO 双触库**。
//! 默认 `cargo test` 跳过（`#[cfg_attr(not(feature = "test-containers"), ignore)]` 编译期门）；CI 集成 job 用
//! `cargo test -p fflocore-retention --features test-containers` 让 `fflocore_testsupport` 起临时 ClickHouse + MinIO
//! 真跑。本地复现：设 `FFLOCORE_TEST_CLICKHOUSE_URL` + 四个 `FFLOCORE_TEST_S3_*`（env 优先，缺则 testsupport 起容器）+
//!   `cargo test -p fflocore-retention --test full_archive_roundtrip -- --ignored --nocapture`。

use std::sync::{Arc, LazyLock};

use chrono::{DateTime, Utc};
use fflocore_ir::{IrContentPart, IrOutputItem, IrReasoningNode, IrRequest, IrUsage, Role};
use fflocore_retention::{
    ClickHouseClient, DbRetentionSink, InferenceRecord, RetentionSink, RetentionTier,
    RetentionTierPolicy, S3Client,
};
use fflocore_types::ProviderId;

static TEST_TS: LazyLock<DateTime<Utc>> = LazyLock::new(Utc::now);

fn test_date_prefix() -> String {
    TEST_TS.format("%Y/%m/%d").to_string()
}

async fn ch_or_skip() -> Option<ClickHouseClient> {
    let url = fflocore_testsupport::clickhouse_url().await?;
    let ch = ClickHouseClient::from_url(&url).expect("CH URL 应可解析");
    ch.ensure_table().await.expect("建表应成功");
    Some(ch)
}

async fn s3_or_skip() -> Option<S3Client> {
    let cfg = fflocore_testsupport::s3_config().await?;
    let s3 = S3Client::new(
        &cfg.endpoint,
        &cfg.bucket,
        &cfg.access_key,
        &cfg.secret_key,
        &cfg.region,
    )
    .expect("S3Client 构造应成功");
    s3.ensure_bucket().await.expect("bucket 幂等自建应成功");
    Some(s3)
}

#[tokio::test]
#[cfg_attr(not(feature = "test-containers"), ignore)]
async fn full_tier_writes_s3_objects_and_ch_refs() {
    let (Some(ch), Some(s3)) = (ch_or_skip().await, s3_or_skip().await) else {
        eprintln!("[skip] 无 CH/MinIO（缺 FFLOCORE_TEST_* 且无 Docker）：跳过 full 档 e2e");
        return;
    };
    let ch = Arc::new(ch);
    let date_prefix = test_date_prefix();
    // 清掉历史脏数据 + 旧 S3 对象，保证断言确定。
    ch.execute("DELETE FROM inference_records WHERE org_id = 'org-full-e2e'".to_string())
        .await
        .expect("CH 清理应成功");
    let s3 = Arc::new(s3);
    for f in ["request.json", "response.json", "thinking.json"] {
        let _ = s3
            .delete(&format!(
                "org-full-e2e/{date_prefix}/t-full-e2e__inf-full-e2e/{f}"
            ))
            .await;
    }

    let sink = DbRetentionSink::new(ch.clone())
        .with_s3(s3.clone())
        .with_tier_policy(RetentionTierPolicy::uniform(RetentionTier::Full));

    let response = vec![
        IrOutputItem::Message {
            role: Role::Assistant,
            content: vec![IrContentPart::Text {
                text: "最终答案：42".to_string(),
            }],
        },
        IrOutputItem::Reasoning(IrReasoningNode {
            text: Some("先想了想……".to_string()),
            encrypted: None,
            signature: None,
            origin_provider: ProviderId("deepseek".to_string()),
            redacted: false,
        }),
    ];
    let request = IrRequest {
        instructions: Some("你是助理".to_string()),
        ..IrRequest::default()
    };

    sink.record(InferenceRecord {
        inference_id: "inf-full-e2e".into(),
        trace_id: Some("t-full-e2e".into()),
        request_id: None,
        org_id: "org-full-e2e".into(),
        team_id: "team".into(),
        project_id: "proj".into(),
        virtual_key_id: "vk".into(),
        model: "m".into(),
        provider: None,
        finish_reason: "stop".into(),
        streaming: false,
        usage: IrUsage::default(),
        latency_ms: Some(10),
        ttft_ms: Some(3),
        route_decision: "m".into(),
        tier: RetentionTier::Full,
        ts: *TEST_TS,
        request: Some(request),
        response: Some(response),
        redacted_at_capture: false, // F11：触库夹具默认无 guardrail
        prompt_fingerprint: "fp-full-e2e".into(),
        session_id: String::new(),
        subagent: String::new(),
    })
    .await;

    // CH 行：三个 s3_key 列均非空（full 档落了 S3 引用）。
    let row = ch
        .query_text(
            "SELECT req_s3_key, resp_s3_key, thinking_s3_key, retention_tier FROM inference_records \
             WHERE org_id = 'org-full-e2e' FORMAT TabSeparated"
                .to_string(),
        )
        .await
        .expect("CH 查询应成功");
    let cols: Vec<&str> = row.trim().split('\t').collect();
    assert_eq!(cols.len(), 4, "应取回 4 列: {row:?}");
    let (req_key, resp_key, thinking_key, tier) = (cols[0], cols[1], cols[2], cols[3]);
    assert_eq!(tier, "full", "档位=full: {row:?}");
    assert_eq!(
        req_key,
        format!("org-full-e2e/{date_prefix}/t-full-e2e__inf-full-e2e/request.json")
    );
    assert_eq!(
        resp_key,
        format!("org-full-e2e/{date_prefix}/t-full-e2e__inf-full-e2e/response.json")
    );
    assert_eq!(
        thinking_key,
        format!("org-full-e2e/{date_prefix}/t-full-e2e__inf-full-e2e/thinking.json"),
        "有 reasoning → thinking key 非空"
    );

    // S3 对象：三件齐全、内容可读、且含预期片段。
    let req_body = s3.get(req_key).await.unwrap().expect("request.json 应存在");
    assert!(
        String::from_utf8_lossy(&req_body).contains("你是助理"),
        "request 内容应入 S3"
    );
    let resp_body = s3
        .get(resp_key)
        .await
        .unwrap()
        .expect("response.json 应存在");
    assert!(
        String::from_utf8_lossy(&resp_body).contains("最终答案：42"),
        "response 内容应入 S3"
    );
    let think_body = s3
        .get(thinking_key)
        .await
        .unwrap()
        .expect("thinking.json 应存在");
    let think = String::from_utf8_lossy(&think_body);
    assert!(think.contains("先想了想"), "thinking 内容应入 S3");
    assert!(
        think.contains("deepseek"),
        "thinking 应原样含 origin_provider（不解密）"
    );

    // 清理。
    ch.execute("DELETE FROM inference_records WHERE org_id = 'org-full-e2e'".to_string())
        .await
        .expect("CH 清理应成功");
    for f in ["request.json", "response.json", "thinking.json"] {
        let _ = s3
            .delete(&format!(
                "org-full-e2e/{date_prefix}/t-full-e2e__inf-full-e2e/{f}"
            ))
            .await;
    }
}
