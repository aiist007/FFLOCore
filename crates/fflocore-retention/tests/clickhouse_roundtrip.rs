//! CH 触库测试。默认 `cargo test` 跳过（`#[cfg_attr(not(feature = "test-containers"), ignore)]` 编译期门）；
//! CI 集成 job 用 `cargo test -p fflocore-retention --features test-containers` 让 `fflocore_testsupport` 起临时
//! ClickHouse 真跑。本地复现：设 `FFLOCORE_TEST_CLICKHOUSE_URL=http://u:p@localhost:8123/fflocore`（env 优先，
//! 缺则 testsupport 起容器）+ `cargo test -p fflocore-retention --test clickhouse_roundtrip -- --ignored`。

use std::{
    sync::LazyLock,
    time::{SystemTime, UNIX_EPOCH},
};

use fflocore_retention::clickhouse::ClickHouseClient;

// 本文件的用例共享同一张 inference_records；串行化写入和查询，避免并行操作在同一张
// MergeTree 表上互相影响。每个用例另用唯一 org，避免旧版 CH 的轻量 DELETE mutation
// 在共享表上与后续小批量 INSERT 合并时互相影响。
static CH_TEST_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

fn test_org(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("系统时间应不早于 Unix epoch")
        .as_nanos();
    format!("{prefix}-{}-{nanos}", std::process::id())
}

fn test_timestamp() -> String {
    chrono::Utc::now().to_rfc3339()
}

// 不做 org 级 DELETE 清理：测试容器随二进制退出回收；env 指向本地开发栈时仅留下唯一的少量夹具行，
// 避免旧版 CH 的异步 mutation 影响后续测试或共享数据。

/// 取 CH 客户端并建表；env `FFLOCORE_TEST_CLICKHOUSE_URL` 优先，否则 testsupport 起临时容器；
/// 无 Docker 且非 CI 时返 `None`（调用方 `else { return; }` 自跳）。
async fn ch_or_skip() -> Option<ClickHouseClient> {
    let url = fflocore_testsupport::clickhouse_url().await?;
    let ch = ClickHouseClient::from_url(&url).expect("CH URL 应可解析");
    ch.ping().await.expect("CH /ping 应 2xx");
    ch.ensure_table().await.expect("建表应成功");
    Some(ch)
}

#[tokio::test]
#[cfg_attr(not(feature = "test-containers"), ignore)]
async fn insert_then_select_roundtrip() {
    let _guard = CH_TEST_LOCK.lock().await;
    let Some(ch) = ch_or_skip().await else {
        return;
    };
    let org = test_org("org-rt");
    let ts = test_timestamp();
    // 28 列全字段行：CH 默认 input_format_skip_unknown_fields=0 → 未知列即拒，
    // 故插入成功本身即证 ChRow↔DDL 对齐（含 prompt_fingerprint + 会话身份 session_id/subagent 列）。
    let row = format!(
        r#"{{"org_id":"{org}","ts":"{ts}","trace_id":"t-rt","request_id":"","team_id":"","project_id":"","virtual_key_id":"","model":"m","provider":"","finish_reason":"stop","streaming":0,"input_tokens":1,"output_tokens":2,"reasoning_tokens":0,"cached_tokens":0,"cache_write_tokens":0,"cost_usd":null,"latency_ms":5,"ttft_ms":2,"route_decision":"m","retention_tier":"metadata","req_s3_key":"","resp_s3_key":"","thinking_s3_key":"","redacted_at_capture":0,"prompt_fingerprint":"fp-rt","session_id":"sess-rt","subagent":"reviewer"}}"#
    );
    ch.insert_json_each_row("inference_records", &[row.to_string()])
        .await
        .expect("插入应成功");
}

#[tokio::test]
#[cfg_attr(not(feature = "test-containers"), ignore)]
async fn empty_rows_is_noop() {
    let _guard = CH_TEST_LOCK.lock().await;
    let Some(ch) = ch_or_skip().await else {
        return;
    };
    ch.insert_json_each_row("inference_records", &[])
        .await
        .expect("空行应短路成功");
}

/// e2e：`DbRetentionSink::record` → CH → SELECT 验证关键列（metadata 档闭环）。
#[tokio::test]
#[cfg_attr(not(feature = "test-containers"), ignore)]
async fn sink_record_lands_in_clickhouse() {
    use fflocore_ir::IrUsage;
    use fflocore_retention::{DbRetentionSink, InferenceRecord, RetentionSink, RetentionTier};

    let _guard = CH_TEST_LOCK.lock().await;
    let Some(ch) = ch_or_skip().await else {
        return;
    };
    let ch = std::sync::Arc::new(ch);
    let org = test_org("org-sink-e2e");

    let sink = DbRetentionSink::new(ch.clone());
    sink.record(InferenceRecord {
        inference_id: "inf-sink-e2e".into(),
        trace_id: Some("trace-sink-e2e".into()),
        request_id: None,
        org_id: org.clone(),
        team_id: "team".into(),
        project_id: "proj".into(),
        virtual_key_id: "vk".into(),
        model: "m".into(),
        provider: None,
        finish_reason: "stop".into(),
        streaming: false,
        usage: IrUsage {
            input_tokens: 7,
            output_tokens: 3,
            reasoning_tokens: 0,
            cached_tokens: 0,
            cache_write_tokens: 0,
        },
        latency_ms: Some(42),
        ttft_ms: Some(9),
        route_decision: "m".into(),
        tier: RetentionTier::Metadata,
        ts: chrono::Utc::now(),
        request: None,
        response: None,
        redacted_at_capture: false, // F11：触库夹具默认无 guardrail
        prompt_fingerprint: "fp-sink-e2e".into(), // F9.3.2：摄入期指纹，验证落库可查
        session_id: "sess-e2e".into(), // 会话身份增列，验证落库可查
        subagent: "reviewer".into(),
    })
    .await;

    // async_insert + wait_for_async_insert → record 返回即可查。
    let count = ch
        .query_text(format!(
            "SELECT count() FROM inference_records WHERE org_id = '{org}' FORMAT TabSeparated"
        ))
        .await
        .expect("count 查询应成功");
    assert_eq!(count.trim(), "1", "sink 写入的行应可查到: {count:?}");

    let row = ch
        .query_text(format!(
            "SELECT input_tokens, streaming, retention_tier, trace_id, prompt_fingerprint, \
                 session_id, subagent \
                 FROM inference_records \
                 WHERE org_id = '{org}' FORMAT TabSeparated"
        ))
        .await
        .expect("列查询应成功");
    assert!(row.contains('7'), "input_tokens=7: {row:?}");
    assert!(row.contains("metadata"), "tier=metadata: {row:?}");
    assert!(row.contains("trace-sink-e2e"), "trace_id 落库: {row:?}");
    // P5.2b·F9.3.2：摄入期指纹落库可查（metadata 档也有——验证决策 A「全档可用」端到端）。
    assert!(
        row.contains("fp-sink-e2e"),
        "prompt_fingerprint 落库: {row:?}"
    );
    // 会话身份增列端到端：ingress 采集 → InferenceRecord → ChRow → CH 列，可写可读。
    assert!(row.contains("sess-e2e"), "session_id 落库: {row:?}");
    assert!(row.contains("reviewer"), "subagent 落库: {row:?}");
}

/// codex P2 e2e：full 档租户但 sink **未配 S3** → CH 行档位降级写 `metadata`（不声称 full 却无对象）。
#[tokio::test]
#[cfg_attr(not(feature = "test-containers"), ignore)]
async fn full_tier_without_s3_records_metadata_row() {
    use fflocore_ir::IrUsage;
    use fflocore_retention::{DbRetentionSink, InferenceRecord, RetentionSink, RetentionTier};

    let _guard = CH_TEST_LOCK.lock().await;
    let Some(ch) = ch_or_skip().await else {
        return;
    };
    let ch = std::sync::Arc::new(ch);
    let org = test_org("org-nodown-e2e");

    // 无 .with_s3 → full 档无处冷存 → 行档位应降级 metadata。
    let sink = DbRetentionSink::new(ch.clone());
    sink.record(InferenceRecord {
        inference_id: "inf-nodown".into(),
        trace_id: Some("t-nodown".into()),
        request_id: None,
        org_id: org.clone(),
        team_id: "team".into(),
        project_id: "proj".into(),
        virtual_key_id: "vk".into(),
        model: "m".into(),
        provider: None,
        finish_reason: "stop".into(),
        streaming: false,
        usage: IrUsage::default(),
        latency_ms: Some(1),
        ttft_ms: None,
        route_decision: "m".into(),
        tier: RetentionTier::Full, // 请求侧解析为 full，但 sink 无 S3
        ts: chrono::Utc::now(),
        request: None,
        response: None,
        redacted_at_capture: false, // F11：触库夹具默认无 guardrail
        prompt_fingerprint: "fp-nodown".into(),
        session_id: String::new(),
        subagent: String::new(),
    })
    .await;

    let row = ch
        .query_text(format!(
            "SELECT retention_tier, req_s3_key FROM inference_records \
                 WHERE org_id = '{org}' FORMAT TabSeparated"
        ))
        .await
        .expect("查询应成功");
    let cols: Vec<&str> = row.trim().split('\t').collect();
    assert_eq!(
        cols[0], "metadata",
        "full 档无 S3 → 行降级 metadata: {row:?}"
    );
    assert_eq!(cols.get(1).copied().unwrap_or(""), "", "无 S3 引用 key");
}

/// P5.2b·F9.3.2 去重 e2e：sink 写多行（重复指纹簇 + 单次 + 空指纹）→ `DbDedupAnalyzer.analyze` →
/// CH `GROUP BY` 验证：①重复簇 count/total_input/sample 正确 ②单次（count<2）被 HAVING 滤掉
/// ③空指纹被 `!= ''` 排除（不聚成假簇）。证去重 SQL 真打 CH 闭环（非仅字符串单测）。
#[tokio::test]
#[cfg_attr(not(feature = "test-containers"), ignore)]
async fn dedup_analyzer_groups_real_clickhouse() {
    use fflocore_ir::IrUsage;
    use fflocore_retention::{
        DbDedupAnalyzer, DbRetentionSink, DedupAnalyzer, DedupQuery, InferenceRecord,
        RetentionSink, RetentionTier,
    };

    let _guard = CH_TEST_LOCK.lock().await;
    let Some(ch) = ch_or_skip().await else {
        return;
    };
    let ch = std::sync::Arc::new(ch);
    let org = test_org("org-dedup-e2e");
    let ts = chrono::Utc::now();

    let sink = DbRetentionSink::new(ch.clone());
    let rec = |trace: &str, fp: &str, input: u64| InferenceRecord {
        inference_id: format!("inf-{trace}"),
        trace_id: Some(trace.into()),
        request_id: None,
        org_id: org.clone(),
        team_id: "team".into(),
        project_id: "proj".into(),
        virtual_key_id: "vk".into(),
        model: "m".into(),
        provider: None,
        finish_reason: "stop".into(),
        streaming: false,
        usage: IrUsage {
            input_tokens: input,
            ..IrUsage::default()
        },
        latency_ms: Some(1),
        ttft_ms: None,
        route_decision: "m".into(),
        tier: RetentionTier::Metadata,
        ts,
        request: None,
        response: None,
        redacted_at_capture: false,
        prompt_fingerprint: fp.into(),
        session_id: String::new(),
        subagent: String::new(),
    };
    // 簇：同 fp "dup" 3 行（input 10 各 → total 30）；单次 "solo" 1 行（HAVING 滤）；空指纹 1 行（!='' 排除）。
    for (trace, fp, input) in [
        ("d1", "dup", 10u64),
        ("d2", "dup", 10),
        ("d3", "dup", 10),
        ("s1", "solo", 99),
        ("e1", "", 7),
    ] {
        sink.record(rec(trace, fp, input)).await;
    }

    let analyzer = DbDedupAnalyzer::new(ch.clone());
    let report = analyzer
        .analyze(&DedupQuery::new(&org))
        .await
        .expect("去重分析应成功");

    // 只一个重复簇（solo 被 HAVING、空指纹被 !='' 排除）。
    assert_eq!(
        report.exact_clusters.len(),
        1,
        "应只一个重复簇（solo/空指纹被滤）: {report:?}"
    );
    let c = &report.exact_clusters[0];
    assert_eq!(c.fingerprint, "dup", "重复簇指纹: {c:?}");
    assert_eq!(c.model, "m");
    assert_eq!(c.count, 3, "dup 出现 3 次");
    assert_eq!(c.total_input_tokens, 30, "累计 input = 3×10");
    assert!(
        ["d1", "d2", "d3"].contains(&c.sample_trace_id.as_str()),
        "代表指针是簇内某 trace: {c:?}"
    );
}
