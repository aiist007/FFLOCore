//! 数据资产读取层（P5.1）：留存语料的**读取 / 检索 / 回放**（写侧 [`crate::DbRetentionSink`] /
//! 删侧 [`crate::GdprEraser`] 的对偶）。设计：`docs/adr/0016-...` + `docs/superpowers/specs/2026-06-09-p5-1-...`。
//!
//! 隔离红线（ADR 0016 D2）：一切读取 SQL **无条件** `WHERE org_id = {org:String}`（CH 版 OrgScope，
//! 跨租户读结构上不可能）；team/project/vkey 等为**可选收窄**强制谓词。谓词全经 CH `param_<k>` 类型
//! 绑定防注入（绝不拼接用户值）。
//!
//! 数值护栏（ADR 0016 D2，grok P1-2）：CH `FORMAT JSON` 默认把 `UInt64` 引号成字符串、Decimal 输出裸
//! 数字 → 直接 `u64`/`Option<String>` 反序列化会炸。读取 SELECT **显式带**
//! `SETTINGS output_format_json_quote_64bit_integers=0, output_format_json_quote_decimals=1`：
//! u64 走裸数字（serde 精确到 u64::MAX）、Decimal 引号成字符串（保精度守 NULL≠0）。
//!
//! 测试策略：风险逻辑（org 谓词恒在 / 数值护栏 / keyset / 解析）抽为**纯函数**，离线单测在 CI 跑；
//! 完整 `RetentionReader` I/O 路径走 env-gated 触库集成测试（`tests/`，需 CH+MinIO）。

use std::sync::Arc;

use async_trait::async_trait;

use crate::clickhouse::ClickHouseClient;
use crate::error::RetentionError;
use crate::record::RetentionTier;
use crate::s3::S3Client;

/// 单行元数据视图（CH `inference_records` 一行；对偶写侧 [`crate::record::ChRow`]）。
/// 列名/类型对齐 ADR 0003 §D5 DDL。读取走 `FORMAT JSON` + 数值护栏 SETTINGS。
#[derive(Debug, Clone, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct RecordMeta {
    pub org_id: String,
    /// CH `DateTime64(3,'UTC')` → JSON 字符串（如 `"2026-06-06 10:00:00.123"`）。
    pub ts: String,
    pub trace_id: String,
    pub request_id: String,
    pub team_id: String,
    pub project_id: String,
    pub virtual_key_id: String,
    pub model: String,
    pub provider: String,
    pub finish_reason: String,
    pub streaming: u8,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub cached_tokens: u64,
    pub cache_write_tokens: u64,
    /// Nullable(Decimal) → 引号字符串保精度（NULL → `None`，守「NULL≠0」）。
    pub cost_usd: Option<String>,
    pub latency_ms: Option<u64>,
    /// 首字延迟（毫秒）：**流式**从开流到**首个内容增量**（文本 / 推理 / 工具调用任一；空载荷不算）。
    /// 非流式恒 `None`——整份响应一次到达，没有「首字」这个时刻，写 0 或写成等于 `latency_ms` 都是假数据。
    /// 客户端中途断流时记**已观测到的真实值**；一个内容块都没到过 → `None`（缺失诚实）。
    pub ttft_ms: Option<u64>,
    pub route_decision: String,
    pub retention_tier: String,
    pub req_s3_key: String,
    pub resp_s3_key: String,
    pub thinking_s3_key: String,
    /// 审计 F11：捕获时 guardrail PII 脱敏是否**真实**生效（写侧持久化；0/1）。
    /// `#[serde(default)]`：增列前的旧行无此列 → 0 = 按「未脱敏」对待（fail-closed，绝不高估）。
    #[serde(default)]
    pub redacted_at_capture: u8,
    /// 客户端会话 id（写侧 `ingress::identity` 采集并净化）。`#[serde(default)]`：增列前旧行无此列 →
    /// 空串 = **诚实缺失**（该客户端没发身份 / 增列前），聚合须 `!= ''` 排除。
    #[serde(default)]
    pub session_id: String,
    /// 客户端子代理名（空串 = 未采到 / 非子代理请求）。同上 `#[serde(default)]` 兼容旧行。
    #[serde(default)]
    pub subagent: String,
}

/// 多维检索查询。`org_id` **必填**（隔离硬不变量）；其余 `Option` 为可选收窄强制谓词。
#[derive(Debug, Clone)]
pub struct RecordQuery {
    /// 隔离根，必填——build_search_sql 无条件 `WHERE org_id = {org:String}`。
    pub org_id: String,
    pub team_id: Option<String>,
    pub project_id: Option<String>,
    pub virtual_key_id: Option<String>,
    pub model: Option<String>,
    pub provider: Option<String>,
    /// ISO/CH 时间串，闭区间起（`ts >= {from:DateTime64(3)}`）。
    pub from_ts: Option<String>,
    /// 闭区间止（`ts <= {to:DateTime64(3)}`）。
    pub to_ts: Option<String>,
    /// 单页上限（clamp 到 [`MAX_PAGE`]）。
    pub limit: u32,
    /// keyset 续传（`None` = 首页）。
    pub cursor: Option<Cursor>,
}

impl RecordQuery {
    /// 仅设 org（隔离根），其余过滤为 None、limit 取 [`MAX_PAGE`]。调用方按需设字段。
    pub fn new(org_id: impl Into<String>) -> Self {
        Self {
            org_id: org_id.into(),
            team_id: None,
            project_id: None,
            virtual_key_id: None,
            model: None,
            provider: None,
            from_ts: None,
            to_ts: None,
            limit: MAX_PAGE,
            cursor: None,
        }
    }
}

/// keyset 续传游标（上页末行的 `(ts, trace_id)`）。
#[derive(Debug, Clone, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct Cursor {
    pub ts: String,
    pub trace_id: String,
}

/// 一页检索结果 + 续传游标（`None` = 末页）。
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct RecordPage {
    pub rows: Vec<RecordMeta>,
    pub next_cursor: Option<Cursor>,
}

/// 单页检索上限（防一次拉爆 CH；`RecordQuery::limit` clamp 到此）。
pub const MAX_PAGE: u32 = 500;

/// 读取选取的全部列（顺序/名对齐 `inference_records` DDL + [`RecordMeta`]）。
/// `pub(crate)`：导出层 [`crate::extract`]（P5.2a）复用同列集。
pub(crate) const SELECT_COLS: &str = "SELECT org_id, ts, trace_id, request_id, team_id, project_id, \
     virtual_key_id, model, provider, finish_reason, streaming, input_tokens, output_tokens, \
     reasoning_tokens, cached_tokens, cache_write_tokens, cost_usd, latency_ms, ttft_ms, route_decision, \
     retention_tier, req_s3_key, resp_s3_key, thinking_s3_key, redacted_at_capture, \
     session_id, subagent \
     FROM inference_records";

/// 数值护栏（ADR 0016 D2 / grok P1-2）：UInt64 裸数字 + Decimal 引号字符串，配 `FORMAT JSON`。
/// `pub(crate)`：导出层复用同护栏尾。
pub(crate) const NUMERIC_GUARD: &str = "SETTINGS output_format_json_quote_64bit_integers=0, output_format_json_quote_decimals=1 FORMAT JSON";

/// 构造 **scope 谓词**（org 强制隔离 + 可选收窄 + keyset 续传），不含 `SELECT` 前缀与
/// `ORDER BY/LIMIT/FORMAT JSON` 尾。检索（[`build_search_sql`]）与导出（[`crate::extract::build_export_sql`]，
/// P5.2a）**共用**之 → 单一隔离 / 注入安全真源（ADR 0011 D1）。隔离红线：**无条件** `WHERE org_id = {org:String}`；
/// 可选维 `Some` → 追加 `AND col = {k:Type}` 绑定值（注入安全：SQL 模板只含字面列名）；cursor →
/// keyset `AND (ts, trace_id) < (...)`（raw 元组比较，显式 ORDER BY 覆盖物理序、正确无残留，ADR 0016 D3）。
pub(crate) fn push_scope_predicates(
    sql: &mut String,
    params: &mut Vec<(String, String)>,
    q: &RecordQuery,
) {
    sql.push_str(" WHERE org_id = {org:String}");
    params.push(("org".to_string(), q.org_id.clone()));

    // 可选收窄：每个 Some 追加一个绑定谓词（只收窄、绝不放宽）。列名是字面白名单、值经 param 绑定。
    let mut narrow = |col_pred: &str, key: &str, val: &Option<String>| {
        if let Some(v) = val {
            sql.push_str(col_pred);
            params.push((key.to_string(), v.clone()));
        }
    };
    narrow(" AND team_id = {team:String}", "team", &q.team_id);
    narrow(
        " AND project_id = {project:String}",
        "project",
        &q.project_id,
    );
    narrow(
        " AND virtual_key_id = {vkey:String}",
        "vkey",
        &q.virtual_key_id,
    );
    narrow(" AND model = {model:String}", "model", &q.model);
    narrow(" AND provider = {provider:String}", "provider", &q.provider);
    narrow(" AND ts >= {from:DateTime64(3)}", "from", &q.from_ts);
    narrow(" AND ts <= {to:DateTime64(3)}", "to", &q.to_ts);

    // keyset 续传：raw (ts, trace_id) 元组比较；显式 ORDER BY（下方）覆盖物理 toStartOfHour 序，
    // 故元组全序正确无残留（ADR 0016 D3，grok P1-1 已澄清不可改用 toStartOfHour 游标）。
    if let Some(c) = &q.cursor {
        sql.push_str(" AND (ts, trace_id) < ({cts:DateTime64(3)}, {ctid:String})");
        params.push(("cts".to_string(), c.ts.clone()));
        params.push(("ctid".to_string(), c.trace_id.clone()));
    }
}

/// 构造多维检索 SQL + 绑定参数（纯函数）。= [`push_scope_predicates`] + 收尾固定
/// `ORDER BY ts DESC, trace_id DESC LIMIT n` + 数值护栏。
pub(crate) fn build_search_sql(q: &RecordQuery) -> (String, Vec<(String, String)>) {
    let mut sql = String::from(SELECT_COLS);
    let mut params: Vec<(String, String)> = Vec::new();
    push_scope_predicates(&mut sql, &mut params, q);

    let lim = q.limit.min(MAX_PAGE);
    sql.push_str(&format!(
        " ORDER BY ts DESC, trace_id DESC LIMIT {lim} {NUMERIC_GUARD}"
    ));
    (sql, params)
}

/// 单 trace 读取 SQL（常量）：org+trace 双谓词（隔离）+ `LIMIT 1`（trace 在 org 内唯一，重复取最新 ts）。
/// 参数 `org`/`tid` 由调用方绑定。
pub(crate) fn build_get_sql() -> String {
    format!(
        "{SELECT_COLS} WHERE org_id = {{org:String}} AND trace_id = {{tid:String}} \
         ORDER BY ts DESC, trace_id DESC LIMIT 1 {NUMERIC_GUARD}"
    )
}

/// 解析 CH `FORMAT JSON` 响应体的 `data` 数组为 `Vec<RecordMeta>`，并据 `effective_limit` 推 keyset 游标。
/// 纯函数：风险=数值护栏正确性 + 游标推导（满页→给游标 / 不足→末页 None）。
pub(crate) fn parse_record_page(
    json: &str,
    effective_limit: u32,
) -> Result<RecordPage, crate::error::RetentionError> {
    #[derive(serde::Deserialize)]
    struct ChJsonResponse {
        data: Vec<RecordMeta>,
    }
    let resp: ChJsonResponse = serde_json::from_str(json)
        .map_err(|e| crate::error::RetentionError::Serialize(e.to_string()))?;
    let rows = resp.data;
    // 满页（取回行数 == limit）→ 可能还有下一页 → 给末行游标；不足 → 末页 None。
    let next_cursor = if effective_limit > 0 && rows.len() as u32 == effective_limit {
        rows.last().map(|r| Cursor {
            ts: r.ts.clone(),
            trace_id: r.trace_id.clone(),
        })
    } else {
        None
    };
    Ok(RecordPage { rows, next_cursor })
}

/// 回放脱敏标注（横幅级，ADR 0016 D2 诚实边界——留存未存逐字段 redaction diff，故非逐字段）。
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct RedactionNote {
    /// 捕获时档位（off/metadata/full）。
    pub tier: String,
    /// 审计 F11：取行内持久化的真实值——捕获时该 org 是否有 PII guardrail 生效。
    /// **不再无条件 true**（旧行/无 guardrail 部署 → false，按未脱敏对待）。
    pub redacted_at_capture: bool,
    pub note: String,
}

/// 据行内持久化的真实 `redacted_at_capture` 构造回放横幅（审计 F11：reader 据实标注，绝不对未脱敏
/// 内容声称「已脱敏」）。抽成纯函数便于单测（replay 本体需 S3 mock）。
fn redaction_note_for(meta: &RecordMeta) -> RedactionNote {
    let redacted = meta.redacted_at_capture != 0;
    let note = if redacted {
        "content is guardrail-redacted per tenant policy at capture time"
    } else {
        "content was NOT guardrail-redacted at capture (no PII guardrail was active for this \
         org at capture time, or the row predates redaction tracking) — treat as unredacted"
    };
    RedactionNote {
        tier: meta.retention_tier.clone(),
        redacted_at_capture: redacted,
        note: note.to_string(),
    }
}

/// 回放包：元数据 + 从 S3 取回的 req/resp/thinking（脱敏态）+ 脱敏横幅。
/// full 档才有大对象；其余档 / 未配 S3 / 缺对象 → 对应字段 `None`（诚实降级，不假装有内容）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ReplayBundle {
    pub meta: RecordMeta,
    pub request: Option<serde_json::Value>,
    pub response: Option<serde_json::Value>,
    pub thinking: Option<serde_json::Value>,
    pub redaction_note: RedactionNote,
}

/// 留存语料读取出口（**返 `Result`**：读取须把错误浮到调用方，archetype B；对偶 [`crate::RetentionEraser`]，
/// 非 fire-and-forget 的 [`crate::RetentionSink`]）。一切方法以 `org_id` 为隔离根。
#[async_trait]
pub trait RetentionReader: Send + Sync {
    /// 按 trace 读单行元数据（org+trace 双谓词隔离）；不存在 → `None`。
    async fn get_record(
        &self,
        org_id: &str,
        trace_id: &str,
    ) -> Result<Option<RecordMeta>, RetentionError>;

    /// 多维检索（org 强制 + 可选收窄 + keyset 分页）。
    async fn search(&self, q: &RecordQuery) -> Result<RecordPage, RetentionError>;

    /// 回放：元数据 + S3 大对象（脱敏态）+ 脱敏横幅；不存在 → `None`。
    async fn replay(
        &self,
        org_id: &str,
        trace_id: &str,
    ) -> Result<Option<ReplayBundle>, RetentionError>;

    /// B3 聚合汇总（totals + 三维分布 + 时序；聚合下推 CH，scope 复用检索收窄维）。
    async fn summary(
        &self,
        q: &crate::summary::SummaryQuery,
    ) -> Result<crate::summary::RetentionSummary, RetentionError>;
}

/// 生产实现：CH `FORMAT JSON` 检索（数值护栏）+ S3 大对象取回。与 [`crate::DbRetentionSink`] /
/// [`crate::GdprEraser`] **共享同一** `Arc<ClickHouseClient>` / `Arc<S3Client>`（gateway bootstrap 注入）。
pub struct DbRetentionReader {
    ch: Arc<ClickHouseClient>,
    /// `None` = 未配 S3（仅 CH 元数据可读，回放无大对象）。
    s3: Option<Arc<S3Client>>,
}

impl DbRetentionReader {
    /// 用与留存 sink 同源的 CH/S3 句柄构造。
    pub fn new(ch: Arc<ClickHouseClient>, s3: Option<Arc<S3Client>>) -> Self {
        Self { ch, s3 }
    }

    /// 取回一个 S3 JSON 大对象。空 key / 未配 S3 / 缺对象（404）→ `None`（诚实降级）。
    async fn fetch_object(&self, key: &str) -> Result<Option<serde_json::Value>, RetentionError> {
        if key.is_empty() {
            return Ok(None);
        }
        let Some(s3) = &self.s3 else {
            return Ok(None);
        };
        match s3.get(key).await? {
            Some(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|e| RetentionError::Serialize(e.to_string())),
            None => Ok(None),
        }
    }
}

#[async_trait]
impl RetentionReader for DbRetentionReader {
    async fn get_record(
        &self,
        org_id: &str,
        trace_id: &str,
    ) -> Result<Option<RecordMeta>, RetentionError> {
        let sql = build_get_sql();
        let json = self
            .ch
            .query_with_params(&sql, &[("org", org_id), ("tid", trace_id)])
            .await?;
        Ok(parse_record_page(&json, 1)?.rows.into_iter().next())
    }

    async fn search(&self, q: &RecordQuery) -> Result<RecordPage, RetentionError> {
        let (sql, params) = build_search_sql(q);
        let bound: Vec<(&str, &str)> = params
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let json = self.ch.query_with_params(&sql, &bound).await?;
        parse_record_page(&json, q.limit.min(MAX_PAGE))
    }

    async fn replay(
        &self,
        org_id: &str,
        trace_id: &str,
    ) -> Result<Option<ReplayBundle>, RetentionError> {
        let Some(meta) = self.get_record(org_id, trace_id).await? else {
            return Ok(None);
        };
        // 仅 full 档有 S3 大对象；其余档 / 未配 S3 → None（诚实降级）。
        let (request, response, thinking) = if meta.retention_tier == RetentionTier::Full.as_str() {
            (
                self.fetch_object(&meta.req_s3_key).await?,
                self.fetch_object(&meta.resp_s3_key).await?,
                self.fetch_object(&meta.thinking_s3_key).await?,
            )
        } else {
            (None, None, None)
        };
        let redaction_note = redaction_note_for(&meta);
        Ok(Some(ReplayBundle {
            meta,
            request,
            response,
            thinking,
            redaction_note,
        }))
    }

    async fn summary(
        &self,
        q: &crate::summary::SummaryQuery,
    ) -> Result<crate::summary::RetentionSummary, RetentionError> {
        use crate::summary as s;
        // 五条独立聚合查询串行下推（auditor 低频调用；GROUPING SETS 单查的解析复杂度不值当）。
        let run = |sql: String, params: Vec<(String, String)>| async move {
            let bound: Vec<(&str, &str)> = params
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            self.ch.query_with_params(&sql, &bound).await
        };
        let (sql, p) = s::build_totals_sql(q);
        let totals = s::parse_totals(&run(sql, p).await?)?;
        let (sql, p) = s::build_dim_sql(q, "model");
        let by_model = s::parse_dim_rows(&run(sql, p).await?)?;
        let (sql, p) = s::build_dim_sql(q, "provider");
        let by_provider = s::parse_dim_rows(&run(sql, p).await?)?;
        let (sql, p) = s::build_dim_sql(q, "route_decision");
        let by_route_decision = s::parse_dim_rows(&run(sql, p).await?)?;
        let (sql, p) = s::build_series_sql(q);
        let series = s::parse_series(&run(sql, p).await?)?;
        Ok(s::RetentionSummary {
            totals,
            by_model,
            by_provider,
            by_route_decision,
            series,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造一行 CH FORMAT JSON data 对象（全列；数值/可空走最小值/null）。
    fn row_json(trace: &str, ts: &str) -> String {
        format!(
            r#"{{"org_id":"org-42","ts":"{ts}","trace_id":"{trace}","request_id":"",
            "team_id":"team-1","project_id":"proj-1","virtual_key_id":"vk-1","model":"gpt-4o",
            "provider":"openai","finish_reason":"stop","streaming":0,"input_tokens":1,
            "output_tokens":1,"reasoning_tokens":0,"cached_tokens":0,"cache_write_tokens":0,
            "cost_usd":null,"latency_ms":null,"ttft_ms":null,"route_decision":"gpt-4o","retention_tier":"metadata",
            "req_s3_key":"","resp_s3_key":"","thinking_s3_key":""}}"#
        )
    }

    fn page_json(rows: &[String]) -> String {
        format!(r#"{{"data":[{}]}}"#, rows.join(","))
    }

    /// 数值护栏（grok P1-2）：>2^53 的 u64 token 精确、Decimal 引号字符串保精度、NULL cost/latency → None。
    #[test]
    fn parse_record_page_preserves_large_u64_and_nullable_decimal() {
        // 模拟 reader SELECT（带数值护栏 SETTINGS）的 CH FORMAT JSON 输出：
        // input_tokens = 2^54（>2^53，裸数字）；cost_usd 引号字符串；第二行 cost/latency 为 null。
        let json = r#"{
          "meta": [],
          "data": [
            {"org_id":"org-42","ts":"2026-06-06 10:00:00.123","trace_id":"trace-z",
             "request_id":"req-1","team_id":"team-1","project_id":"proj-1","virtual_key_id":"vk-1",
             "model":"gpt-4o","provider":"openai","finish_reason":"stop","streaming":0,
             "input_tokens":18014398509481984,"output_tokens":20,"reasoning_tokens":0,
             "cached_tokens":10,"cache_write_tokens":0,"cost_usd":"0.000123456","latency_ms":1234,"ttft_ms":321,
             "route_decision":"gpt-4o","retention_tier":"full",
             "req_s3_key":"org-42/2026/06/06/trace-z/request.json","resp_s3_key":"","thinking_s3_key":""},
            {"org_id":"org-42","ts":"2026-06-06 09:00:00.000","trace_id":"trace-a",
             "request_id":"","team_id":"team-1","project_id":"proj-1","virtual_key_id":"vk-1",
             "model":"gpt-4o","provider":"openai","finish_reason":"stop","streaming":1,
             "input_tokens":5,"output_tokens":0,"reasoning_tokens":0,"cached_tokens":0,
             "cache_write_tokens":0,"cost_usd":null,"latency_ms":null,"ttft_ms":null,
             "route_decision":"gpt-4o","retention_tier":"metadata",
             "req_s3_key":"","resp_s3_key":"","thinking_s3_key":""}
          ],
          "rows": 2
        }"#;

        let page = parse_record_page(json, 50).expect("解析应成功");
        assert_eq!(page.rows.len(), 2);

        let r0 = &page.rows[0];
        assert_eq!(
            r0.input_tokens, 18_014_398_509_481_984,
            ">2^53 的 u64 须精确无丢失（数值护栏：UInt64 须裸数字非引号）"
        );
        assert_eq!(
            r0.cost_usd.as_deref(),
            Some("0.000123456"),
            "Decimal 须以引号字符串保全精度"
        );
        assert_eq!(r0.latency_ms, Some(1234));
        assert_eq!(
            r0.ttft_ms,
            Some(321),
            "首字延迟须与 latency 分开读回（不分列就白采）"
        );
        assert_eq!(r0.streaming, 0);

        let r1 = &page.rows[1];
        assert_eq!(r1.cost_usd, None, "NULL cost → None（守 NULL≠0）");
        assert_eq!(r1.latency_ms, None, "NULL latency → None");
        assert_eq!(r1.ttft_ms, None, "NULL ttft → None（增列前未采 ≠ 0ms）");
        assert_eq!(r1.request_id, "", "空 request_id 反序列化为空串");
    }

    /// 审计 F11：回放横幅取行内**真实** `redacted_at_capture`——0（旧行 / 捕获时无 PII guardrail）
    /// 绝不声称「已脱敏」；1 才标已脱敏。note 文案随之分叉（合规审阅者据横幅判断，不得误导）。
    #[test]
    fn redaction_note_reflects_persisted_bool_not_hardcoded() {
        let mut rows = parse_record_page(
            &page_json(&[row_json("trace-1", "2026-06-06 10:00:00.000")]),
            50,
        )
        .unwrap()
        .rows;
        let mut meta = rows.pop().unwrap();

        meta.redacted_at_capture = 0;
        let note = redaction_note_for(&meta);
        assert!(
            !note.redacted_at_capture,
            "行内 0 → 横幅必须 false（旧行/无 guardrail 部署绝不假称已脱敏）"
        );
        assert!(
            note.note.contains("NOT"),
            "未脱敏 note 须显式警示，实际: {}",
            note.note
        );

        meta.redacted_at_capture = 1;
        let note = redaction_note_for(&meta);
        assert!(note.redacted_at_capture, "行内 1 → 横幅 true");
        assert!(
            !note.note.contains("NOT"),
            "已脱敏 note 不应带未脱敏警示，实际: {}",
            note.note
        );
    }

    /// 审计 F11：增列前的旧行（CH 响应无 `redacted_at_capture` 字段）→ serde default 0 = 按未脱敏对待。
    #[test]
    fn legacy_rows_without_column_parse_as_unredacted() {
        let page = parse_record_page(
            &page_json(&[row_json("trace-legacy", "2026-06-06 10:00:00.000")]),
            50,
        )
        .unwrap();
        assert_eq!(
            page.rows[0].redacted_at_capture, 0,
            "旧行缺列 → 0（fail-closed，不高估脱敏状态）"
        );
    }

    /// 隔离红线（ADR 0016 D2）：检索 SQL **无条件**含 org 谓词 + org 值经 param 绑定；
    /// 数值护栏 SETTINGS + FORMAT JSON + 固定 ORDER BY 必在。
    #[test]
    fn build_search_sql_always_scopes_to_org_with_bound_param() {
        let q = RecordQuery::new("org-42");
        let (sql, params) = build_search_sql(&q);

        assert!(
            sql.contains("WHERE org_id = {org:String}"),
            "org 谓词必无条件存在（跨租户读结构上不可能）；实际 SQL: {sql}"
        );
        assert!(
            params.iter().any(|(k, v)| k == "org" && v == "org-42"),
            "org 值须经 param 绑定（注入安全），不拼接进 SQL"
        );
        assert!(
            !sql.contains("org-42"),
            "org 值绝不出现在 SQL 文本里（只在 param）"
        );
        assert!(
            sql.contains("output_format_json_quote_64bit_integers=0"),
            "数值护栏 SETTINGS 必在（grok P1-2）"
        );
        assert!(sql.trim_end().ends_with("FORMAT JSON"), "须 FORMAT JSON");
        assert!(sql.contains("ORDER BY ts DESC, trace_id DESC"));
    }

    /// 可选收窄（ADR 0016 D4）：传入的维度作额外绑定谓词 AND 进 WHERE；未传的维度不出现。
    #[test]
    fn build_search_sql_narrows_only_on_provided_dims() {
        let mut q = RecordQuery::new("org-42");
        q.team_id = Some("team-hr".into());
        q.model = Some("gpt-4o".into());
        q.from_ts = Some("2026-06-01 00:00:00.000".into());
        // project_id / vkey / provider / to_ts 留空 → 不应出现

        let (sql, params) = build_search_sql(&q);

        assert!(sql.contains("AND team_id = {team:String}"));
        assert!(sql.contains("AND model = {model:String}"));
        assert!(sql.contains("AND ts >= {from:DateTime64(3)}"));
        assert!(
            params.iter().any(|(k, v)| k == "team" && v == "team-hr"),
            "team 值经 param 绑定"
        );
        assert!(
            params
                .iter()
                .any(|(k, v)| k == "from" && v == "2026-06-01 00:00:00.000")
        );
        // 未传维度绝不出现：
        assert!(
            !sql.contains("project_id ="),
            "未传 project 不应有谓词（绝不悄悄放宽，也不悬空）"
        );
        assert!(!sql.contains("virtual_key_id ="));
        assert!(!sql.contains("provider ="));
        assert!(!sql.contains("ts <="), "未传 to_ts 不应有上界");
        // org 仍在、值仍只在 param：
        assert!(sql.contains("WHERE org_id = {org:String}"));
        assert!(!sql.contains("team-hr"), "收窄值也绝不拼进 SQL 文本");
    }

    /// keyset（ADR 0016 D3）：cursor 存在 → raw (ts,trace_id) 元组比较 + 绑定 cts/ctid；
    /// limit 超 MAX_PAGE 须 clamp。
    #[test]
    fn build_search_sql_keyset_cursor_and_limit_clamp() {
        let mut q = RecordQuery::new("org-42");
        q.cursor = Some(Cursor {
            ts: "2026-06-06 10:00:00.123".into(),
            trace_id: "trace-z".into(),
        });
        q.limit = 100_000; // 远超 MAX_PAGE

        let (sql, params) = build_search_sql(&q);

        assert!(
            sql.contains("AND (ts, trace_id) < ({cts:DateTime64(3)}, {ctid:String})"),
            "keyset 须用 raw (ts,trace_id) 元组比较；实际: {sql}"
        );
        assert!(
            params
                .iter()
                .any(|(k, v)| k == "cts" && v == "2026-06-06 10:00:00.123")
        );
        assert!(params.iter().any(|(k, v)| k == "ctid" && v == "trace-z"));
        assert!(
            sql.contains(&format!("LIMIT {MAX_PAGE} ")),
            "limit 超上限须 clamp 到 MAX_PAGE；实际: {sql}"
        );
        assert!(
            !sql.contains("100000"),
            "原始超限 limit 不应出现（已 clamp）"
        );
        // 无 cursor 时不应有 keyset 谓词：
        let (sql0, _) = build_search_sql(&RecordQuery::new("org-42"));
        assert!(!sql0.contains("(ts, trace_id) <"), "首页无 keyset 谓词");
    }

    /// 游标推导（ADR 0016 D3）：满页（行数==limit）→ 末行游标；不足/空 → None（末页）。
    #[test]
    fn parse_record_page_next_cursor_only_when_full_page() {
        let rows = vec![
            row_json("trace-z", "2026-06-06 10:00:00.123"),
            row_json("trace-a", "2026-06-06 09:00:00.000"),
        ];
        let json = page_json(&rows);

        // 满页：2 行、limit 2 → 给末行游标。
        let full = parse_record_page(&json, 2).expect("解析成功");
        let c = full.next_cursor.expect("满页须给续传游标");
        assert_eq!(c.trace_id, "trace-a", "游标=末行 trace_id");
        assert_eq!(c.ts, "2026-06-06 09:00:00.000", "游标=末行 ts");

        // 不足：2 行、limit 50 → 末页无游标。
        let partial = parse_record_page(&json, 50).expect("解析成功");
        assert!(partial.next_cursor.is_none(), "不足 limit = 末页 None");

        // 空：0 行 → None。
        let empty = parse_record_page(&page_json(&[]), 50).expect("解析成功");
        assert!(empty.rows.is_empty());
        assert!(empty.next_cursor.is_none());
    }

    /// 单 trace 读 SQL：org+trace 双谓词（隔离）+ LIMIT 1 + 数值护栏 + FORMAT JSON。
    #[test]
    fn build_get_sql_scopes_org_and_trace_limit_one() {
        let sql = build_get_sql();
        assert!(sql.contains("WHERE org_id = {org:String} AND trace_id = {tid:String}"));
        assert!(sql.contains("LIMIT 1"));
        assert!(sql.contains("output_format_json_quote_64bit_integers=0"));
        assert!(sql.trim_end().ends_with("FORMAT JSON"));
    }
}
