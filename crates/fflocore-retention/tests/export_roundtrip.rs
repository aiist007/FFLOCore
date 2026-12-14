//! 知识抽取导出（P5.2a）触库测试。默认 `cargo test` 跳过（`#[cfg_attr(not(feature = "test-containers"), ignore)]`
//! 编译期门）；CI 集成 job 用 `cargo test -p fflocore-retention --features test-containers` 让 `fflocore_testsupport`
//! 起临时 ClickHouse 真跑。本地复现：设 `FFLOCORE_TEST_CLICKHOUSE_URL=...`（env 优先，缺则 testsupport 起容器）+
//!   `cargo test -p fflocore-retention --test export_roundtrip -- --ignored --nocapture`。
//! 导出是**指针式**（无 S3 内容）→ 只需 CH。
//!
//! 覆盖 ADR 0011 / spec §6 AC：AC3 机械过滤命中 / AC4 keyset+filter 无残留 / AC5 跨 org 隔离继承 /
//! AC6 team 收窄 + 四维 provenance / AC9 空集 200 空页 / AC13 契约版本 + TTL 锚点。

use std::sync::{Arc, LazyLock};

use chrono::{DateTime, Duration, Utc};

use fflocore_retention::{
    ClickHouseClient, DbExtractionExporter, ExportQuery, ExtractionExporter, HeuristicFilter,
    RecordQuery,
};

static TEST_BASE: LazyLock<DateTime<Utc>> = LazyLock::new(Utc::now);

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

/// 一行 JSONEachRow（可配 output_tokens + finish_reason，测机械启发式）。
#[allow(clippy::too_many_arguments)]
fn seed_row(
    org: &str,
    team: &str,
    trace: &str,
    ts: &str,
    output_tokens: u64,
    finish_reason: &str,
) -> String {
    format!(
        r#"{{"org_id":"{org}","ts":"{ts}","trace_id":"{trace}","request_id":"r-{trace}",
        "team_id":"{team}","project_id":"proj","virtual_key_id":"vk","model":"gpt-4o",
        "provider":"openai","finish_reason":"{finish_reason}","streaming":0,"input_tokens":10,
        "output_tokens":{output_tokens},"reasoning_tokens":0,"cached_tokens":0,"cache_write_tokens":0,
        "cost_usd":null,"latency_ms":5,"route_decision":"gpt-4o","retention_tier":"metadata",
        "req_s3_key":"s3://{org}/{trace}/request.json","resp_s3_key":"","thinking_s3_key":""}}"#
    )
}

async fn wipe(ch: &ClickHouseClient, org: &str) {
    ch.execute(format!(
        "DELETE FROM inference_records WHERE org_id = '{org}'"
    ))
    .await
    .expect("清理应成功");
}

fn traces(page: &fflocore_retention::ExportPage) -> Vec<String> {
    page.rows.iter().map(|r| r.trace_id.clone()).collect()
}

/// AC3 + AC6 + AC13：机械过滤命中（默认全集 / min_output_tokens / exclude_finish_reasons / 组合）；
/// 四维 provenance + 源指针在行内；契约版本 + TTL 锚点 + applied_filter 回显。
#[tokio::test]
#[cfg_attr(not(feature = "test-containers"), ignore)]
async fn export_filters_by_mechanical_heuristics() {
    let Some(ch) = ch_or_skip().await else {
        return;
    };
    let org = "p5x-filter";
    let ts = |minutes| test_timestamp(minutes);
    wipe(&ch, org).await;
    ch.insert_json_each_row(
        "inference_records",
        &[
            seed_row(org, "team-hr", "t-ok", &ts(0), 100, "stop"),
            seed_row(org, "team-hr", "t-empty", &ts(1), 0, "stop"),
            seed_row(org, "team-hr", "t-err", &ts(2), 50, "error"),
            seed_row(org, "team-eng", "t-cf", &ts(3), 80, "content_filter"),
        ],
    )
    .await
    .expect("插入应成功");

    let exporter = DbExtractionExporter::new(ch.clone());

    // 默认空 filter → 全集（无静默丢）。
    let all = exporter
        .export(&ExportQuery {
            query: RecordQuery::new(org),
            filter: HeuristicFilter::default(),
        })
        .await
        .expect("导出应成功");
    assert_eq!(all.rows.len(), 4, "默认无过滤 = 全集");
    assert_eq!(all.schema_version, "p5.2a.v1", "契约版本（AC13）");
    assert_eq!(all.source_retention_ttl_days, 90, "D-TTL 锚点（AC13）");
    assert_eq!(
        all.applied_filter,
        HeuristicFilter::default(),
        "applied_filter 回显「未过滤」"
    );
    // 四维 provenance + 源指针在行内（AC6）。
    let ok_row = all
        .rows
        .iter()
        .find(|r| r.trace_id == "t-ok")
        .expect("应有 t-ok");
    assert_eq!(ok_row.org_id, org);
    assert_eq!(ok_row.team_id, "team-hr");
    assert_eq!(ok_row.project_id, "proj");
    assert_eq!(ok_row.virtual_key_id, "vk");
    assert!(ok_row.req_s3_key.contains("t-ok"), "源指针（S3 key）在行内");

    // min_output_tokens=1 → 剔零输出失败 t-empty。
    let min_out = exporter
        .export(&ExportQuery {
            query: RecordQuery::new(org),
            filter: HeuristicFilter {
                min_output_tokens: Some(1),
                exclude_finish_reasons: vec![],
            },
        })
        .await
        .expect("导出应成功");
    let mut got = traces(&min_out);
    got.sort();
    assert_eq!(
        got,
        vec!["t-cf", "t-err", "t-ok"],
        "min_output_tokens≥1 剔 t-empty"
    );
    assert_eq!(min_out.applied_filter.min_output_tokens, Some(1));

    // exclude_finish_reasons → 剔 error + content_filter。
    let excl = exporter
        .export(&ExportQuery {
            query: RecordQuery::new(org),
            filter: HeuristicFilter {
                min_output_tokens: None,
                exclude_finish_reasons: vec!["error".into(), "content_filter".into()],
            },
        })
        .await
        .expect("导出应成功");
    let mut got = traces(&excl);
    got.sort();
    assert_eq!(got, vec!["t-empty", "t-ok"], "剔 error/content_filter");

    // 组合 → 只剩 t-ok。
    let both = exporter
        .export(&ExportQuery {
            query: RecordQuery::new(org),
            filter: HeuristicFilter {
                min_output_tokens: Some(1),
                exclude_finish_reasons: vec!["error".into(), "content_filter".into()],
            },
        })
        .await
        .expect("导出应成功");
    assert_eq!(traces(&both), vec!["t-ok"], "组合过滤 = 只剩 t-ok");

    wipe(&ch, org).await;
}

/// AC4：keyset 分页 + 机械启发式 SQL 下推无残留——翻页拼接 = 过滤后全集，无重无漏。
#[tokio::test]
#[cfg_attr(not(feature = "test-containers"), ignore)]
async fn export_keyset_with_filter_no_residue() {
    let Some(ch) = ch_or_skip().await else {
        return;
    };
    let org = "p5x-keyset";
    let ts = |minutes| test_timestamp(minutes);
    wipe(&ch, org).await;
    // 6 行 output≥10 通过过滤 + 1 行 output=0 被剔；含跨小时 + 同 ts ties。
    let seeds = vec![
        seed_row(org, "team", "t1", &ts(0), 10, "stop"),
        seed_row(org, "team", "t2", &ts(0), 20, "stop"), // tie ts
        seed_row(org, "team", "t3", &ts(30), 30, "stop"),
        seed_row(org, "team", "t4", &ts(45), 40, "stop"),
        seed_row(org, "team", "t5", &ts(65), 50, "stop"), // next hour
        seed_row(org, "team", "t6", &ts(90), 60, "stop"),
        seed_row(org, "team", "t-drop", &ts(100), 0, "stop"), // 被 min_output 剔
    ];
    ch.insert_json_each_row("inference_records", &seeds)
        .await
        .expect("插入应成功");

    let exporter = DbExtractionExporter::new(ch.clone());
    let filter = HeuristicFilter {
        min_output_tokens: Some(1),
        exclude_finish_reasons: vec![],
    };
    let mut collected: Vec<String> = Vec::new();
    let mut cursor = None;
    let mut guard = 0;
    loop {
        let mut q = RecordQuery::new(org);
        q.limit = 2; // 小页强制翻页
        q.cursor = cursor.clone();
        let page = exporter
            .export(&ExportQuery {
                query: q,
                filter: filter.clone(),
            })
            .await
            .expect("导出应成功");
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

    let mut uniq = collected.clone();
    uniq.sort();
    uniq.dedup();
    assert_eq!(collected.len(), uniq.len(), "翻页结果不应有重复");
    assert_eq!(
        uniq,
        vec!["t1", "t2", "t3", "t4", "t5", "t6"],
        "翻页拼接 = 过滤后全集（t-drop 被 min_output 剔，无残留）"
    );
    assert_eq!(
        collected,
        vec!["t6", "t5", "t4", "t3", "t2", "t1"],
        "全序 ts DESC, trace_id DESC"
    );
    wipe(&ch, org).await;
}

/// AC5 + AC9：跨 org 隔离继承（org B 导出 org A 数据 → 空）；空集 = 200 空页（rows=[], next_cursor=None）。
#[tokio::test]
#[cfg_attr(not(feature = "test-containers"), ignore)]
async fn export_cross_org_isolation_and_empty_page() {
    let Some(ch) = ch_or_skip().await else {
        return;
    };
    let (org_a, org_b) = ("p5x-iso-a", "p5x-iso-b");
    let ts = test_timestamp(0);
    wipe(&ch, org_a).await;
    wipe(&ch, org_b).await;
    ch.insert_json_each_row(
        "inference_records",
        &[seed_row(org_a, "team", "t-secret", &ts, 100, "stop")],
    )
    .await
    .expect("插入应成功");

    let exporter = DbExtractionExporter::new(ch.clone());

    // org B 导出 → 空（org 谓词继承自 reader，结构上不可缺）。
    let cross = exporter
        .export(&ExportQuery {
            query: RecordQuery::new(org_b),
            filter: HeuristicFilter::default(),
        })
        .await
        .expect("导出应成功");
    assert!(cross.rows.is_empty(), "跨 org 导出必须空（隔离继承，AC5）");
    assert!(cross.next_cursor.is_none(), "空集 next_cursor=None（AC9）");
    assert_eq!(cross.schema_version, "p5.2a.v1", "空页仍是合法契约");
    assert_eq!(cross.source_retention_ttl_days, 90);

    // org A 导出自己 → 命中（证明数据确实存在、只被 org 谓词挡住）。
    let own = exporter
        .export(&ExportQuery {
            query: RecordQuery::new(org_a),
            filter: HeuristicFilter::default(),
        })
        .await
        .expect("导出应成功");
    assert_eq!(own.rows.len(), 1, "org A 导出自己应命中");

    wipe(&ch, org_a).await;
}
