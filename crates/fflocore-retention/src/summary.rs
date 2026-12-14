//! B3 · 留存数据聚合汇总（dataflow-console-spec §6-B3）。
//!
//! 为什么独立端点：检索单页 ≤500（[`crate::reader::MAX_PAGE`]），汇总靠前端翻页凑会放大 CH
//! 压力且不完整（spec §2 决策 3）→ 聚合下推 CH。
//!
//! 隔离与注入安全**复用** [`crate::reader::push_scope_predicates`]（org 红线单一真源，ADR 0011 D1）；
//! 数值护栏同款 [`crate::reader::NUMERIC_GUARD`]。`series` 的 day 桶按 **Asia/Shanghai** 日界切
//! （沪 1991 起无夏令时，固定 +8；M1 教训：取证页时区必钉死，UTC 日界差 8h 会错日归属）。

use serde::{Deserialize, Serialize};

use crate::reader::{NUMERIC_GUARD, RecordQuery, push_scope_predicates};

/// 时序桶粒度。hour 整点对齐（时区不改变桶边界语义）；day 按沪日界（见模块注释）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Bucket {
    Hour,
    Day,
}

impl Bucket {
    /// CH 取桶表达式（钉死 Asia/Shanghai）。用 `formatDateTime(ts, fmt, tz)` 三参签名——
    /// `toStartOfHour/Day` 的时区参数在 CH 各版本签名不一致（codex P1：双参形态会直接 SQL 报错 502）；
    /// formatDateTime 的 timezone 参数是文档化稳定签名，直接产出字符串桶（零填充 → 字典序 = 时序）。
    fn expr(self) -> &'static str {
        match self {
            Bucket::Hour => "formatDateTime(ts, '%Y-%m-%d %H:00:00', 'Asia/Shanghai')",
            Bucket::Day => "formatDateTime(ts, '%Y-%m-%d', 'Asia/Shanghai')",
        }
    }
}

/// 汇总查询：scope 复用检索的全部收窄维（org 必填红线同源）。
/// `scope.limit`/`scope.cursor` 在汇总语义下**忽略**——由 builder 强制清除（结构保证，
/// 非调用方自律；见 [`scope_sans_cursor`]）。
#[derive(Debug, Clone)]
pub struct SummaryQuery {
    pub scope: RecordQuery,
    pub bucket: Bucket,
}

/// 总量行（一次聚合）。`calls=0` 时 avg/p50/p95 为 `None`（CH NULL → 诚实缺值，不假 0）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SummaryTotals {
    pub calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub cached_tokens: u64,
    pub cache_write_tokens: u64,
    pub avg_latency_ms: Option<f64>,
    pub p50_latency_ms: Option<f64>,
    pub p95_latency_ms: Option<f64>,
}

/// 单维分布行（model / provider / route_decision 共用形态）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DimRow {
    pub key: String,
    pub calls: u64,
    /// token 总量 = `input + output`（不含 cached / cache_write / reasoning 三个明细子集，
    /// 口径见 [`TOKENS_SUM`]；与网关回客户端的 `usage.total_tokens` 一致）。
    pub tokens: u64,
}

/// 时序行（bucket 为沪时区本地时间串）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SeriesRow {
    pub bucket: String,
    pub calls: u64,
    pub tokens: u64,
}

/// 汇总响应（B3 一次请求全返）。
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct RetentionSummary {
    pub totals: SummaryTotals,
    pub by_model: Vec<DimRow>,
    pub by_provider: Vec<DimRow>,
    pub by_route_decision: Vec<DimRow>,
    pub series: Vec<SeriesRow>,
}

/// 分布维上限（防 model/route_decision 基数失控撑爆响应；按 calls 降序取头部）。
pub const MAX_DIM_ROWS: u32 = 50;

/// token 总量表达式（分布/时序共用）= `input + output`，**刻意不含三个明细列**。
///
/// 五列不是互斥的五个量纲，而是「两个总量 + 三个明细子集」：`input_tokens` 已含 `cached_tokens` 与
/// `cache_write_tokens`（TZ 归一约定，见 `fflocore_metering::cost` 的双扣实现与文档）；`output_tokens`
/// 已含 `reasoning_tokens`（OpenAI `completion_tokens` ⊃ `completion_tokens_details.reasoning_tokens`，
/// 见 `fflocore_ir::convert::openai_chat::usage_to_wire`）。五列相加 = 把缓存/推理那部分算两遍，
/// 缓存命中率高的流量能虚高近一倍。
///
/// 口径与网关**回给客户端**的 `usage.total_tokens` 逐字一致（同为 `input + output`）——否则同一批请求
/// 在控制台与客户端 SDK 里会看到两个不同的数。分项仍由 totals 单独给出，交叉验证关系：
/// `sum(dim.tokens) == totals.input_tokens + totals.output_tokens`。
const TOKENS_SUM: &str = "sum(input_tokens + output_tokens) AS tokens";

/// 聚合 scope = 检索 scope **去 cursor**（codex P2：SummaryQuery 文档说 cursor 忽略，但
/// push_scope_predicates 会把 keyset 谓词带进聚合 → 静默只聚合游标后缀。此处强制清除，
/// 保证「忽略」是结构事实而非调用方自律）。
fn scope_sans_cursor(q: &SummaryQuery) -> RecordQuery {
    let mut scope = q.scope.clone();
    scope.cursor = None;
    scope
}

/// totals SQL：count + 五维分项 sum + latency avg/p50/p95（Nullable 自动跳 NULL）。
pub(crate) fn build_totals_sql(q: &SummaryQuery) -> (String, Vec<(String, String)>) {
    let mut sql = String::from(
        "SELECT count() AS calls, sum(input_tokens) AS input_tokens, \
         sum(output_tokens) AS output_tokens, sum(reasoning_tokens) AS reasoning_tokens, \
         sum(cached_tokens) AS cached_tokens, sum(cache_write_tokens) AS cache_write_tokens, \
         avg(latency_ms) AS avg_latency_ms, quantile(0.5)(latency_ms) AS p50_latency_ms, \
         quantile(0.95)(latency_ms) AS p95_latency_ms FROM inference_records",
    );
    let mut params = Vec::new();
    push_scope_predicates(&mut sql, &mut params, &scope_sans_cursor(q));
    sql.push_str(&format!(" {NUMERIC_GUARD}"));
    (sql, params)
}

/// 单维分布 SQL（`dim` 是字面列名白名单，由调用方传枚举值，绝不拼接用户输入）。
pub(crate) fn build_dim_sql(
    q: &SummaryQuery,
    dim: &'static str,
) -> (String, Vec<(String, String)>) {
    let mut sql =
        format!("SELECT {dim} AS key, count() AS calls, {TOKENS_SUM} FROM inference_records");
    let mut params = Vec::new();
    push_scope_predicates(&mut sql, &mut params, &scope_sans_cursor(q));
    sql.push_str(&format!(
        " GROUP BY key ORDER BY calls DESC LIMIT {MAX_DIM_ROWS} {NUMERIC_GUARD}"
    ));
    (sql, params)
}

/// 时序 SQL（按 bucket 升序；桶表达式钉死沪时区）。
pub(crate) fn build_series_sql(q: &SummaryQuery) -> (String, Vec<(String, String)>) {
    let mut sql = format!(
        "SELECT {} AS bucket, count() AS calls, {TOKENS_SUM} FROM inference_records",
        q.bucket.expr()
    );
    let mut params = Vec::new();
    push_scope_predicates(&mut sql, &mut params, &scope_sans_cursor(q));
    sql.push_str(&format!(
        " GROUP BY bucket ORDER BY bucket ASC {NUMERIC_GUARD}"
    ));
    (sql, params)
}

/// 解析 CH `FORMAT JSON` 单行 totals。空 data（理论上 count() 恒返 1 行；防御处理）→ 默认零值。
pub(crate) fn parse_totals(json: &str) -> Result<SummaryTotals, crate::error::RetentionError> {
    #[derive(Deserialize)]
    struct Resp {
        data: Vec<SummaryTotals>,
    }
    let resp: Resp = serde_json::from_str(json)
        .map_err(|e| crate::error::RetentionError::Serialize(e.to_string()))?;
    Ok(resp.data.into_iter().next().unwrap_or_default())
}

/// 解析分布行数组。
pub(crate) fn parse_dim_rows(json: &str) -> Result<Vec<DimRow>, crate::error::RetentionError> {
    #[derive(Deserialize)]
    struct Resp {
        data: Vec<DimRow>,
    }
    let resp: Resp = serde_json::from_str(json)
        .map_err(|e| crate::error::RetentionError::Serialize(e.to_string()))?;
    Ok(resp.data)
}

/// 解析时序行数组。
pub(crate) fn parse_series(json: &str) -> Result<Vec<SeriesRow>, crate::error::RetentionError> {
    #[derive(Deserialize)]
    struct Resp {
        data: Vec<SeriesRow>,
    }
    let resp: Resp = serde_json::from_str(json)
        .map_err(|e| crate::error::RetentionError::Serialize(e.to_string()))?;
    Ok(resp.data)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(bucket: Bucket) -> SummaryQuery {
        let mut scope = RecordQuery::new("acme");
        scope.model = Some("gpt-4o".into());
        scope.from_ts = Some("2026-06-10 00:00:00.000".into());
        SummaryQuery { scope, bucket }
    }

    #[test]
    fn totals_sql_reuses_scope_predicates_and_guard() {
        let (sql, params) = build_totals_sql(&q(Bucket::Hour));
        // org 红线 + 收窄维经 push_scope_predicates 同源注入。
        assert!(sql.contains("WHERE org_id = {org:String}"), "{sql}");
        assert!(sql.contains("AND model = {model:String}"));
        assert!(sql.contains("AND ts >= {from:DateTime64(3)}"));
        // 聚合列齐全 + 数值护栏。
        assert!(sql.contains("quantile(0.95)(latency_ms)"));
        assert!(sql.contains("output_format_json_quote_64bit_integers=0"));
        // 聚合无分页语义。
        assert!(!sql.contains("LIMIT"), "totals 不应有 LIMIT: {sql}");
        assert_eq!(
            params.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            vec!["org", "model", "from"]
        );
    }

    #[test]
    fn dim_sql_groups_and_caps() {
        let (sql, _) = build_dim_sql(&q(Bucket::Hour), "model");
        assert!(sql.contains("SELECT model AS key"));
        assert!(
            sql.contains("GROUP BY key ORDER BY calls DESC LIMIT 50"),
            "{sql}"
        );
    }

    /// token 总量口径钉死：`input + output`，**绝不**把三个明细列加进去。
    ///
    /// 那五列是「两个总量 + 三个明细子集」（`input` ⊃ cached/cache_write，`output` ⊃ reasoning），
    /// 相加即把同一批 token 数两遍——缓存命中率高的流量能虚高近一倍，且与网关回客户端的
    /// `usage.total_tokens`（同为 `input + output`）对不上号。分布与时序共用该表达式，两处一起钉。
    #[test]
    fn token_sum_excludes_detail_subset_columns() {
        for (label, sql) in [
            ("dim", build_dim_sql(&q(Bucket::Hour), "model").0),
            ("series", build_series_sql(&q(Bucket::Hour)).0),
        ] {
            assert!(
                sql.contains("sum(input_tokens + output_tokens) AS tokens"),
                "{label}: 总量应为 input+output: {sql}"
            );
            for detail in ["cached_tokens", "cache_write_tokens", "reasoning_tokens"] {
                assert!(
                    !sql.contains(detail),
                    "{label}: 明细列 {detail} 不得进总量（它已被含在 input/output 里）: {sql}"
                );
            }
        }
    }

    #[test]
    fn series_sql_pins_shanghai_timezone() {
        // M1 教训：取证页时区必钉死——day 桶 UTC 日界差 8h 会错日归属。
        // codex P1：用 formatDateTime 三参签名（toStartOf* 的 tz 参数各版本签名不一致，真栈会 SQL 报错）。
        let (sql, _) = build_series_sql(&q(Bucket::Day));
        assert!(
            sql.contains("formatDateTime(ts, '%Y-%m-%d', 'Asia/Shanghai')"),
            "{sql}"
        );
        let (sql_h, _) = build_series_sql(&q(Bucket::Hour));
        assert!(
            sql_h.contains("formatDateTime(ts, '%Y-%m-%d %H:00:00', 'Asia/Shanghai')"),
            "{sql_h}"
        );
        assert!(sql_h.contains("ORDER BY bucket ASC"));
    }

    #[test]
    fn summary_builders_ignore_cursor_structurally() {
        // codex P2：复用带 cursor 的 RecordQuery → 聚合绝不带 keyset 谓词（否则静默只聚合游标后缀）。
        let mut sq = q(Bucket::Hour);
        sq.scope.cursor = Some(crate::reader::Cursor {
            ts: "2026-06-10 12:00:00.000".into(),
            trace_id: "t-1".into(),
        });
        for (sql, params) in [
            build_totals_sql(&sq),
            build_dim_sql(&sq, "model"),
            build_series_sql(&sq),
        ] {
            assert!(
                !sql.contains("(ts, trace_id) <"),
                "聚合 SQL 不得含 keyset 谓词: {sql}"
            );
            assert!(
                !params.iter().any(|(k, _)| k == "cts" || k == "ctid"),
                "聚合参数不得含 cursor 绑定: {params:?}"
            );
        }
    }

    #[test]
    fn parse_totals_roundtrip_and_null_latency() {
        // CH FORMAT JSON：UInt64 裸数字（护栏）、avg/quantile 浮点、无行防御为零值。
        let json = r#"{"data":[{"calls":42,"input_tokens":1000,"output_tokens":2000,
            "reasoning_tokens":0,"cached_tokens":300,"cache_write_tokens":50,
            "avg_latency_ms":123.5,"p50_latency_ms":100.0,"p95_latency_ms":400.0}]}"#;
        let t = parse_totals(json).expect("解析");
        assert_eq!(t.calls, 42);
        assert_eq!(t.cache_write_tokens, 50);
        assert_eq!(t.avg_latency_ms, Some(123.5));
        // 空窗口：CH count() 仍返 1 行但 latency 为 null。
        let json_null = r#"{"data":[{"calls":0,"input_tokens":0,"output_tokens":0,
            "reasoning_tokens":0,"cached_tokens":0,"cache_write_tokens":0,
            "avg_latency_ms":null,"p50_latency_ms":null,"p95_latency_ms":null}]}"#;
        let t0 = parse_totals(json_null).expect("解析");
        assert_eq!(t0.calls, 0);
        assert_eq!(t0.avg_latency_ms, None, "NULL≠0 诚实缺值");
        // 防御：空 data → 默认零值。
        assert_eq!(
            parse_totals(r#"{"data":[]}"#).expect("解析"),
            SummaryTotals::default()
        );
    }

    #[test]
    fn parse_dim_and_series_rows() {
        let dims = parse_dim_rows(
            r#"{"data":[{"key":"gpt-4o","calls":30,"tokens":5000},{"key":"mimo-v2.5","calls":12,"tokens":900}]}"#,
        )
        .expect("解析");
        assert_eq!(dims.len(), 2);
        assert_eq!(dims[0].key, "gpt-4o");
        let series =
            parse_series(r#"{"data":[{"bucket":"2026-06-10 08:00:00","calls":5,"tokens":100}]}"#)
                .expect("解析");
        assert_eq!(series[0].bucket, "2026-06-10 08:00:00");
    }
}
