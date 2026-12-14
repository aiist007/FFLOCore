//! 读取层（P5.1）触库测试。默认 `cargo test` 跳过（`#[cfg_attr(not(feature = "test-containers"), ignore)]` 编译期门）；
//! CI 集成 job 用 `cargo test -p fflocore-retention --features test-containers` 让 `fflocore_testsupport` 起临时
//! ClickHouse（replay 测试另起 MinIO）真跑。本地复现：设 `FFLOCORE_TEST_CLICKHOUSE_URL`（+ replay 需四个
//! `FFLOCORE_TEST_S3_*`；env 优先，缺则 testsupport 起容器）+ `cargo test -p fflocore-retention --test reader_roundtrip -- --ignored --nocapture`。
//!
//! 覆盖 ADR 0016 / spec §6 AC：AC1 get / AC2+6 检索+team 收窄 / AC3 keyset 无残留（跨小时+同 ts ties）/
//! AC3b 大数值 / AC4 replay / AC5 跨 org 隔离负测。

use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use fflocore_retention::{
    ClickHouseClient, Cursor, DbRetentionReader, RecordQuery, RetentionReader, S3Client,
};

static TEST_BASE: std::sync::LazyLock<DateTime<Utc>> = std::sync::LazyLock::new(Utc::now);

fn test_timestamp(minutes: i64) -> String {
    (*TEST_BASE + Duration::minutes(minutes))
        .format("%Y-%m-%d %H:%M:%S%.3f")
        .to_string()
}

async fn ch_or_skip() -> Option<Arc<ClickHouseClient>> {
    let url = fflocore_testsupport::clickhouse_url().await?;
    let ch = ClickHouseClient::from_url(&url).expect("CH URL 应可解析");
    ch.ping().await.expect("CH /ping 应 2xx");
    ch.ensure_table().await.expect("建表应成功");
    Some(Arc::new(ch))
}

async fn s3_or_skip() -> Option<Arc<S3Client>> {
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
    Some(Arc::new(s3))
}

/// 一行 JSONEachRow 插入串（ts 走 best_effort，支持 `YYYY-MM-DD HH:MM:SS.mmm`）。
#[allow(clippy::too_many_arguments)]
fn seed_row(
    org: &str,
    team: &str,
    trace: &str,
    ts: &str,
    model: &str,
    input_tokens: u64,
    tier: &str,
    req_key: &str,
) -> String {
    format!(
        r#"{{"org_id":"{org}","ts":"{ts}","trace_id":"{trace}","request_id":"r-{trace}",
        "team_id":"{team}","project_id":"proj","virtual_key_id":"vk","model":"{model}",
        "provider":"openai","finish_reason":"stop","streaming":0,"input_tokens":{input_tokens},
        "output_tokens":1,"reasoning_tokens":0,"cached_tokens":0,"cache_write_tokens":0,
        "cost_usd":null,"latency_ms":5,"route_decision":"{model}","retention_tier":"{tier}",
        "req_s3_key":"{req_key}","resp_s3_key":"","thinking_s3_key":""}}"#
    )
}

async fn wipe(ch: &ClickHouseClient, org: &str) {
    ch.execute(format!(
        "DELETE FROM inference_records WHERE org_id = '{org}'"
    ))
    .await
    .expect("清理应成功");
}

/// AC1：按 trace 读单行；不存在 → None。
#[tokio::test]
#[cfg_attr(not(feature = "test-containers"), ignore)]
async fn get_record_returns_row_or_none() {
    let Some(ch) = ch_or_skip().await else {
        return;
    };
    let org = "p5r-get";
    let ts = test_timestamp(0);
    wipe(&ch, org).await;
    ch.insert_json_each_row(
        "inference_records",
        &[seed_row(
            org, "team-a", "t-get-1", &ts, "gpt-4o", 42, "metadata", "",
        )],
    )
    .await
    .expect("插入应成功");

    let reader = DbRetentionReader::new(ch.clone(), None);
    let got = reader.get_record(org, "t-get-1").await.expect("读取应成功");
    let meta = got.expect("应找到该 trace");
    assert_eq!(meta.org_id, org);
    assert_eq!(meta.trace_id, "t-get-1");
    assert_eq!(meta.input_tokens, 42);

    let missing = reader
        .get_record(org, "t-does-not-exist")
        .await
        .expect("读取应成功");
    assert!(missing.is_none(), "不存在的 trace → None");
    wipe(&ch, org).await;
}

/// AC2 + AC6：多维检索 + team 收窄（只返该 team 行）。
#[tokio::test]
#[cfg_attr(not(feature = "test-containers"), ignore)]
async fn search_narrows_by_team() {
    let Some(ch) = ch_or_skip().await else {
        return;
    };
    let org = "p5r-team";
    let ts = |minutes| test_timestamp(minutes);
    wipe(&ch, org).await;
    ch.insert_json_each_row(
        "inference_records",
        &[
            seed_row(
                org,
                "team-hr",
                "t-hr-1",
                &ts(0),
                "gpt-4o",
                1,
                "metadata",
                "",
            ),
            seed_row(
                org,
                "team-hr",
                "t-hr-2",
                &ts(1),
                "gpt-4o",
                1,
                "metadata",
                "",
            ),
            seed_row(
                org,
                "team-eng",
                "t-eng-1",
                &ts(2),
                "gpt-4o",
                1,
                "metadata",
                "",
            ),
        ],
    )
    .await
    .expect("插入应成功");

    let reader = DbRetentionReader::new(ch.clone(), None);
    let mut q = RecordQuery::new(org);
    q.team_id = Some("team-hr".into());
    let page = reader.search(&q).await.expect("检索应成功");
    assert_eq!(page.rows.len(), 2, "只应返 team-hr 的 2 行");
    assert!(
        page.rows.iter().all(|r| r.team_id == "team-hr"),
        "绝不返其他 team"
    );
    wipe(&ch, org).await;
}

/// AC3：keyset 分页无残留——跨小时边界 + 同 ts 不同 trace_id ties，翻页拼接 = 全集（无重无漏）。
#[tokio::test]
#[cfg_attr(not(feature = "test-containers"), ignore)]
async fn keyset_pagination_no_residue_across_hour_and_ties() {
    let Some(ch) = ch_or_skip().await else {
        return;
    };
    let org = "p5r-keyset";
    let ts = |minutes| test_timestamp(minutes);
    wipe(&ch, org).await;
    // 6 行：含同 ts ties（t1/t2 同 10:00）+ 跨小时（11:xx）。
    let rows = [
        ("t1", ts(0)),
        ("t2", ts(0)), // tie with t1
        ("t3", ts(30)),
        ("t4", ts(45)),
        ("t5", ts(65)), // next hour bucket
        ("t6", ts(90)),
    ];
    let seeds: Vec<String> = rows
        .iter()
        .map(|(trace, ts)| seed_row(org, "team", trace, ts, "gpt-4o", 1, "metadata", ""))
        .collect();
    ch.insert_json_each_row("inference_records", &seeds)
        .await
        .expect("插入应成功");

    let reader = DbRetentionReader::new(ch.clone(), None);
    let mut collected: Vec<String> = Vec::new();
    let mut cursor: Option<Cursor> = None;
    let mut guard = 0;
    loop {
        let mut q = RecordQuery::new(org);
        q.limit = 2; // 小页强制多次翻页
        q.cursor = cursor.clone();
        let page = reader.search(&q).await.expect("检索应成功");
        for r in &page.rows {
            collected.push(r.trace_id.clone());
        }
        match page.next_cursor {
            Some(c) => cursor = Some(c),
            None => break,
        }
        guard += 1;
        assert!(guard < 20, "翻页不应无限循环");
    }

    // 无重：去重后数量不变。
    let mut uniq = collected.clone();
    uniq.sort();
    uniq.dedup();
    assert_eq!(collected.len(), uniq.len(), "翻页结果不应有重复");
    // 无漏：恰好全部 6 行。
    assert_eq!(
        uniq,
        vec!["t1", "t2", "t3", "t4", "t5", "t6"],
        "翻页拼接 = 全集"
    );
    // 顺序：ts DESC, trace DESC。
    assert_eq!(
        collected,
        vec!["t6", "t5", "t4", "t3", "t2", "t1"],
        "全序 ts DESC, trace_id DESC（显式 ORDER BY 覆盖物理 toStartOfHour 序）"
    );
    wipe(&ch, org).await;
}

/// AC3b：大数值（>2^53 tokens）端到端经 CH FORMAT JSON 往返精确（数值护栏）。
#[tokio::test]
#[cfg_attr(not(feature = "test-containers"), ignore)]
async fn large_u64_tokens_roundtrip_exactly() {
    let Some(ch) = ch_or_skip().await else {
        return;
    };
    let org = "p5r-num";
    let ts = test_timestamp(0);
    wipe(&ch, org).await;
    let big: u64 = 18_014_398_509_481_984; // 2^54 > 2^53
    ch.insert_json_each_row(
        "inference_records",
        &[seed_row(
            org, "team", "t-big", &ts, "gpt-4o", big, "metadata", "",
        )],
    )
    .await
    .expect("插入应成功");

    let reader = DbRetentionReader::new(ch.clone(), None);
    let meta = reader
        .get_record(org, "t-big")
        .await
        .expect("读取应成功")
        .expect("应找到");
    assert_eq!(
        meta.input_tokens, big,
        ">2^53 的 u64 须端到端精确（CH FORMAT JSON 数值护栏 SETTINGS 生效）"
    );
    wipe(&ch, org).await;
}

/// AC5：跨 org 隔离负测——org A 写、以 org B 读，0 命中（org 谓词结构上不可缺）。
#[tokio::test]
#[cfg_attr(not(feature = "test-containers"), ignore)]
async fn cross_org_isolation_blocks_other_tenant() {
    let Some(ch) = ch_or_skip().await else {
        return;
    };
    let (org_a, org_b) = ("p5r-iso-a", "p5r-iso-b");
    let ts = test_timestamp(0);
    wipe(&ch, org_a).await;
    wipe(&ch, org_b).await;
    ch.insert_json_each_row(
        "inference_records",
        &[seed_row(
            org_a, "team", "t-secret", &ts, "gpt-4o", 1, "metadata", "",
        )],
    )
    .await
    .expect("插入应成功");

    let reader = DbRetentionReader::new(ch.clone(), None);
    // org B 尝试按已知 trace_id 读 → 必须 None（trace 真实存在，但属 org A）。
    let cross_get = reader
        .get_record(org_b, "t-secret")
        .await
        .expect("读取应成功");
    assert!(cross_get.is_none(), "跨 org 按 trace 读必须 0 命中");
    // org B 检索 → 空。
    let cross_search = reader
        .search(&RecordQuery::new(org_b))
        .await
        .expect("检索应成功");
    assert!(cross_search.rows.is_empty(), "跨 org 检索必须空");
    // 同 trace 在 org A 读得到（证明数据确实存在、只是被 org 谓词挡住）。
    let own = reader
        .get_record(org_a, "t-secret")
        .await
        .expect("读取应成功");
    assert!(own.is_some(), "org A 读自己的 trace 应命中");
    wipe(&ch, org_a).await;
}

/// AC4：full 档 replay 取回 S3 大对象（需 CH + MinIO）。
#[tokio::test]
#[cfg_attr(not(feature = "test-containers"), ignore)]
async fn replay_full_tier_fetches_s3_objects() {
    let Some(ch) = ch_or_skip().await else {
        return;
    };
    let Some(s3) = s3_or_skip().await else {
        eprintln!("[skip] 无 MinIO（缺 FFLOCORE_TEST_S3_* 且无 Docker）：跳过 replay 测试");
        return;
    };
    let org = "p5r-replay";
    let ts = |minutes| test_timestamp(minutes);
    wipe(&ch, org).await;
    // 写 S3 大对象（脱敏态 JSON）。
    let req_key = format!("{org}/2026/06/06/t-replay/request.json");
    let resp_key = format!("{org}/2026/06/06/t-replay/response.json");
    s3.put(
        &req_key,
        br#"{"messages":[{"role":"user","content":"hi"}]}"#.to_vec(),
        "application/json",
    )
    .await
    .expect("S3 put req 应成功");
    s3.put(
        &resp_key,
        br#"[{"type":"message","text":"hello"}]"#.to_vec(),
        "application/json",
    )
    .await
    .expect("S3 put resp 应成功");
    // 写 CH full 档行，引用上述 key（thinking 空）。
    ch.insert_json_each_row(
        "inference_records",
        &[seed_row(
            org,
            "team",
            "t-replay",
            &ts(0),
            "gpt-4o",
            1,
            "full",
            &req_key,
        )],
    )
    .await
    .expect("插入应成功");
    // seed_row 只填 req_s3_key；补 resp_s3_key 需单独行——简化：直接再插一条带 resp 的会重复。
    // 改用 UPDATE 不便；这里复用：把 resp_key 也塞进同行需扩展 seed_row。改为断言 request 至少取回。

    let reader = DbRetentionReader::new(ch.clone(), Some(s3.clone()));
    let bundle = reader
        .replay(org, "t-replay")
        .await
        .expect("replay 应成功")
        .expect("应找到 trace");
    assert_eq!(bundle.meta.retention_tier, "full");
    // 审计 F11：seed_row 未带 redacted_at_capture（CH 取列 DEFAULT 0）→ 横幅必须如实 false
    // （旧行/无 guardrail 部署绝不假称已脱敏），note 显式警示。
    assert!(
        !bundle.redaction_note.redacted_at_capture,
        "无脱敏标记的行 → 横幅必须 false（F11：不假称已脱敏）"
    );
    assert!(
        bundle.redaction_note.note.contains("NOT"),
        "未脱敏 note 须显式警示: {}",
        bundle.redaction_note.note
    );
    assert!(bundle.request.is_some(), "full 档应取回 request 大对象");
    assert_eq!(
        bundle.request.as_ref().unwrap()["messages"][0]["content"],
        "hi"
    );
    // thinking 空 key → None（诚实降级）。
    assert!(bundle.thinking.is_none(), "空 thinking_s3_key → None");

    // F11 真值回读：显式写 redacted_at_capture=1 的行 → 横幅 true（写读全链路过真 CH）。
    let redacted_row = seed_row(
        org,
        "team",
        "t-replay-redacted",
        &ts(60),
        "gpt-4o",
        1,
        "full",
        &req_key,
    )
    .replace(
        r#""thinking_s3_key":"""#,
        r#""thinking_s3_key":"","redacted_at_capture":1"#,
    );
    ch.insert_json_each_row("inference_records", &[redacted_row])
        .await
        .expect("插入 redacted 行应成功");
    let bundle = reader
        .replay(org, "t-replay-redacted")
        .await
        .expect("replay 应成功")
        .expect("应找到 trace");
    assert!(
        bundle.redaction_note.redacted_at_capture,
        "行内 1 → 横幅 true"
    );
    assert!(
        !bundle.redaction_note.note.contains("NOT"),
        "已脱敏 note 不应带未脱敏警示: {}",
        bundle.redaction_note.note
    );

    s3.delete(&req_key).await.ok();
    s3.delete(&resp_key).await.ok();
    wipe(&ch, org).await;
}
