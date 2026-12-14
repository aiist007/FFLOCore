//! 数据资产知识抽取底座（P5.2a）：留存语料的**批量导出**（供上层 Artes 抽取知识）。
//! 设计：`docs/adr/0011-p5-2a-knowledge-extraction-base.md` + `docs/superpowers/specs/2026-06-09-p5-2a-...`。
//!
//! 与读取层 [`crate::reader`] 的关系（ADR 0011 D1）：导出复用 reader 的 [`push_scope_predicates`]
//! （org 强制隔离 + 可选收窄 + keyset，单一注入安全真源）+ [`parse_record_page`]（数值护栏解析）+
//! [`RecordMeta`]（provenance = 四维归因 + 源指针，零新结构）。导出**只加**机械启发式谓词。
//!
//! 指针式（用户拍板①，ADR 0011 D2）：导出**无内容内联**——只给元数据 + 源指针（trace_id + S3 key）；
//! 上层据指针对选中 trace 调既有 `replay` 拉脱敏内容。故 [`DbExtractionExporter`] 只持 CH（无 S3）。
//!
//! 纯机械红线（决策③，ADR 0011 D3）：底座只做 token 数 / finish_reason **机械**过滤，**无**任何语义
//! 「高质量」判断（归上层 Artes）。

use std::sync::Arc;

use async_trait::async_trait;

use crate::clickhouse::ClickHouseClient;
use crate::error::RetentionError;
use crate::reader::{
    Cursor, MAX_PAGE, NUMERIC_GUARD, RecordMeta, RecordQuery, SELECT_COLS, parse_record_page,
    push_scope_predicates,
};

/// 导出契约版本（breaking 改版即升；增量字段兼容）。上层 Artes 据此适配。
pub const EXPORT_SCHEMA_VERSION: &str = "p5.2a.v1";

/// D-TTL 锚点（ADR 0011 D2，grok P1）：源留存 TTL（天）= CH `inference_records` DDL
/// `TTL toDateTime(ts) + INTERVAL 90 DAY`（`clickhouse.rs`）常量。上层据 `ts + 此值` 算衍生 expiry。
pub const RETENTION_TTL_DAYS: u32 = 90;

/// `exclude_finish_reasons` 上限（ADR 0011 D3，grok P2）：防谓词链膨胀，handler 超限拒载。
pub const MAX_EXCLUDE_REASONS: usize = 16;

/// per-org P5 挖掘 opt-in 授权（ADR 0011 D4，仿 [`crate::RetentionTierPolicy`]）。
///
/// **默认 false**（红线 §6.2：P5 各能力默认关）。**与留存档位解耦**：opt-in 决定「准不准被**导出挖掘**」、
/// 档位决定「有无内容可 replay」——一租户可 `full` 留存但**未** opt-in（留了存 ≠ 授权挖掘，ADR 0016 D5）。
/// gate 落 gateway 导出 handler（exporter 保持中立、不知 opt-in）。
#[derive(Debug, Clone, Default)]
pub struct MiningOptInPolicy {
    opted_in: std::collections::HashSet<String>,
}

impl MiningOptInPolicy {
    /// 用 opt-in org 集合构造（不在集合内 = 未 opt-in）。
    pub fn new(orgs: impl IntoIterator<Item = String>) -> Self {
        Self {
            opted_in: orgs.into_iter().collect(),
        }
    }

    /// 该 org 是否已显式 opt-in P5 挖掘（默认 false）。
    pub fn is_opted_in(&self, org: &str) -> bool {
        self.opted_in.contains(org)
    }

    /// 枚举全部已 opt-in 的 org_id（B4a 留存配置只读内省用）。顺序不定（HashSet），调用方须自排序。
    pub fn opted_in_orgs(&self) -> impl Iterator<Item = &str> {
        self.opted_in.iter().map(String::as_str)
    }

    /// 派生一份新授权：`opted_in=true` 加入该 org、`false` 移除（B4b 运行时热切用，clone 不动原集合，幂等）。
    pub fn with_org(&self, org: &str, opted_in: bool) -> Self {
        let mut set = self.opted_in.clone();
        if opted_in {
            set.insert(org.to_string());
        } else {
            set.remove(org);
        }
        Self { opted_in: set }
    }
}

/// 机械启发式过滤（**纯机械**：只看 token 数 / finish_reason；无任何语义「高质量」判断——归上层）。
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct HeuristicFilter {
    /// 剔「低 token」：仅留 `output_tokens >= 阈值`（None = 不限）。`output_tokens` 是 UInt64 非空（失败=0）。
    pub min_output_tokens: Option<u64>,
    /// 剔「失败调用」：排除这些 finish_reason（空 = 不排除；上限 [`MAX_EXCLUDE_REASONS`]）。
    pub exclude_finish_reasons: Vec<String>,
}

/// 导出查询 = 检索维（org 强制 + 可选收窄 + keyset，复用 [`RecordQuery`]）+ 机械启发式。
#[derive(Debug, Clone)]
pub struct ExportQuery {
    pub query: RecordQuery,
    pub filter: HeuristicFilter,
}

/// 导出一页（版本化契约；复用 [`RecordMeta`] / [`Cursor`]）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ExportPage {
    /// 版本化契约标识（[`EXPORT_SCHEMA_VERSION`]）。
    pub schema_version: String,
    /// D-TTL 锚点（[`RETENTION_TTL_DAYS`]）：上层据 `ts + 此值` 算衍生 expiry，免与FFLOCore档位漂移。
    pub source_retention_ttl_days: u32,
    /// 回显本页**实际应用**的机械启发式（可复现 / 可审计；含「未过滤」= 全 None/空）。
    pub applied_filter: HeuristicFilter,
    /// 每行 = [`RecordMeta`]：四维归因 + 源指针(trace_id, req/resp/thinking_s3_key) + ts + tier。
    /// **provenance 即这些既有字段**（ADR 0011 D2）。
    pub rows: Vec<RecordMeta>,
    /// keyset 续传（None = 末页）；复用 reader keyset，分页无残留。
    pub next_cursor: Option<Cursor>,
}

/// 知识抽取导出出口（**返 `Result`**，archetype B；对偶 [`crate::reader::RetentionReader`]）。
#[async_trait]
pub trait ExtractionExporter: Send + Sync {
    /// 批量导出（org 强制隔离 + 可选收窄 + 机械启发式 + keyset 分页）。
    async fn export(&self, eq: &ExportQuery) -> Result<ExportPage, RetentionError>;
}

/// 构造导出 SQL + 绑定参数（纯函数）：[`push_scope_predicates`]（复用 reader 隔离/注入安全/keyset）叠加
/// 机械启发式谓词（param 绑定），再接同 reader 尾（ORDER BY/LIMIT/数值护栏）。机械启发式作 WHERE 谓词、
/// 与 keyset **同层** → 翻页正确无残留（ADR 0011 D3，绝不 Rust 后过滤）。
pub(crate) fn build_export_sql(eq: &ExportQuery) -> (String, Vec<(String, String)>) {
    let mut sql = String::from(SELECT_COLS);
    let mut params: Vec<(String, String)> = Vec::new();
    push_scope_predicates(&mut sql, &mut params, &eq.query);

    // 机械启发式 SQL 下推（值经 param 绑定，注入安全；SQL 模板只含字面列名）。
    if let Some(min_out) = eq.filter.min_output_tokens {
        sql.push_str(" AND output_tokens >= {min_out:UInt64}");
        params.push(("min_out".to_string(), min_out.to_string()));
    }
    // 多值 exclude → 多个 `!=` 绑定（避免 NOT IN 数组 param 复杂度）。
    for (i, reason) in eq.filter.exclude_finish_reasons.iter().enumerate() {
        let key = format!("exf{i}");
        sql.push_str(&format!(" AND finish_reason != {{{key}:String}}"));
        params.push((key, reason.clone()));
    }

    let lim = eq.query.limit.min(MAX_PAGE);
    sql.push_str(&format!(
        " ORDER BY ts DESC, trace_id DESC LIMIT {lim} {NUMERIC_GUARD}"
    ));
    (sql, params)
}

/// 生产实现：CH `FORMAT JSON` 导出（复用 reader 数值护栏解析）。**只持 CH**（指针式无 S3，ADR 0011 D2）。
/// 与 [`crate::DbRetentionSink`] / [`crate::reader::DbRetentionReader`] / [`crate::GdprEraser`] 共享 CH Arc。
pub struct DbExtractionExporter {
    ch: Arc<ClickHouseClient>,
}

impl DbExtractionExporter {
    /// 用与留存 sink/reader 同源的 CH 句柄构造。
    pub fn new(ch: Arc<ClickHouseClient>) -> Self {
        Self { ch }
    }
}

#[async_trait]
impl ExtractionExporter for DbExtractionExporter {
    async fn export(&self, eq: &ExportQuery) -> Result<ExportPage, RetentionError> {
        let (sql, params) = build_export_sql(eq);
        let bound: Vec<(&str, &str)> = params
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let json = self.ch.query_with_params(&sql, &bound).await?;
        let page = parse_record_page(&json, eq.query.limit.min(MAX_PAGE))?;
        Ok(ExportPage {
            schema_version: EXPORT_SCHEMA_VERSION.to_string(),
            source_retention_ttl_days: RETENTION_TTL_DAYS,
            applied_filter: eq.filter.clone(),
            rows: page.rows,
            next_cursor: page.next_cursor,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn export_query(org: &str, filter: HeuristicFilter) -> ExportQuery {
        ExportQuery {
            query: RecordQuery::new(org),
            filter,
        }
    }

    /// 导出 SQL 继承 reader scope（org 谓词 + 数值护栏 + 固定 ORDER BY）；默认 filter 无启发式谓词（AC2）。
    #[test]
    fn build_export_sql_inherits_scope_and_no_heuristics_by_default() {
        let eq = export_query("org-42", HeuristicFilter::default());
        let (sql, params) = build_export_sql(&eq);

        // 继承 reader（复用 push_scope_predicates + 同尾）：org 强制 + 数值护栏 + 固定 ORDER BY。
        assert!(
            sql.contains("WHERE org_id = {org:String}"),
            "org 谓词须继承自 reader（跨租户导出结构不可能）；实际: {sql}"
        );
        assert!(params.iter().any(|(k, v)| k == "org" && v == "org-42"));
        assert!(!sql.contains("org-42"), "org 值只在 param、绝不拼进 SQL");
        assert!(
            sql.contains("output_format_json_quote_64bit_integers=0"),
            "数值护栏须继承"
        );
        assert!(sql.trim_end().ends_with("FORMAT JSON"));
        assert!(sql.contains("ORDER BY ts DESC, trace_id DESC"));
        // 默认 filter：无机械启发式谓词（诚实，无静默丢）。
        assert!(
            !sql.contains("output_tokens >="),
            "默认无 min_output_tokens 谓词"
        );
        assert!(
            !sql.contains("finish_reason !="),
            "默认无 exclude_finish_reasons 谓词"
        );
    }

    /// 机械启发式 SQL 下推 + param 绑定 + 与 keyset 同层（在 ORDER BY 之前）（AC2/12）。
    #[test]
    fn build_export_sql_pushes_mechanical_filters_with_bound_params() {
        let mut eq = export_query(
            "org-42",
            HeuristicFilter {
                min_output_tokens: Some(50),
                exclude_finish_reasons: vec!["error".into(), "content_filter".into()],
            },
        );
        eq.query.team_id = Some("team-hr".into());
        let (sql, params) = build_export_sql(&eq);

        // 收窄维继承（team）。
        assert!(sql.contains("AND team_id = {team:String}"));
        // min_output_tokens 下推 + 绑定。
        assert!(sql.contains("AND output_tokens >= {min_out:UInt64}"));
        assert!(params.iter().any(|(k, v)| k == "min_out" && v == "50"));
        // 每个 exclude reason 一个 != 谓词 + 绑定。
        assert!(sql.contains("AND finish_reason != {exf0:String}"));
        assert!(sql.contains("AND finish_reason != {exf1:String}"));
        assert!(params.iter().any(|(k, v)| k == "exf0" && v == "error"));
        assert!(
            params
                .iter()
                .any(|(k, v)| k == "exf1" && v == "content_filter")
        );
        // 启发式谓词与 keyset 同层（WHERE 子句内、ORDER BY 之前）→ 翻页正确无残留。
        let where_pos = sql.find("WHERE").expect("有 WHERE");
        let order_pos = sql.find("ORDER BY").expect("有 ORDER BY");
        let heur_pos = sql.find("output_tokens >=").expect("有启发式谓词");
        assert!(
            heur_pos > where_pos && heur_pos < order_pos,
            "启发式谓词须在 WHERE 与 ORDER BY 之间（与 keyset 同层）；实际: {sql}"
        );
    }

    /// 注入安全（AC12）：过滤值含特殊字符 → 只在 param、绝不拼进 SQL 文本。
    #[test]
    fn build_export_sql_binds_injection_attempts_in_params() {
        let eq = export_query(
            "org-42",
            HeuristicFilter {
                min_output_tokens: None,
                exclude_finish_reasons: vec!["'; DROP TABLE inference_records; --".into()],
            },
        );
        let (sql, params) = build_export_sql(&eq);
        assert!(
            !sql.contains("DROP TABLE"),
            "注入值绝不出现在 SQL 文本（只在 param）；实际: {sql}"
        );
        assert!(
            params.iter().any(|(_, v)| v.contains("DROP TABLE")),
            "注入值经 param 绑定"
        );
        // SQL 仍以正常护栏尾收口（注入未破坏结构）。
        assert!(sql.trim_end().ends_with("FORMAT JSON"));
    }

    /// limit 超 MAX_PAGE 须 clamp（继承 reader 行为）（AC2）。
    #[test]
    fn build_export_sql_clamps_limit_to_max_page() {
        let mut eq = export_query("org-42", HeuristicFilter::default());
        eq.query.limit = 100_000;
        let (sql, _) = build_export_sql(&eq);
        assert!(
            sql.contains(&format!("LIMIT {MAX_PAGE} ")),
            "limit 须 clamp 到 MAX_PAGE"
        );
        assert!(!sql.contains("100000"), "原始超限 limit 不应出现");
    }

    /// 契约常量（AC13）。
    #[test]
    fn export_contract_constants() {
        assert_eq!(EXPORT_SCHEMA_VERSION, "p5.2a.v1");
        assert_eq!(
            RETENTION_TTL_DAYS, 90,
            "D-TTL 锚点须对齐 DDL INTERVAL 90 DAY"
        );
        assert_eq!(MAX_EXCLUDE_REASONS, 16);
    }

    /// D-OPTIN 默认关 + 成员判定（ADR 0011 D4）。
    #[test]
    fn mining_optin_defaults_off_and_checks_membership() {
        assert!(
            !MiningOptInPolicy::default().is_opted_in("acme"),
            "默认空集 = 全租户未 opt-in（红线 §6.2 默认关）"
        );
        let policy = MiningOptInPolicy::new(["acme".to_string(), "globex".to_string()]);
        assert!(policy.is_opted_in("acme"));
        assert!(policy.is_opted_in("globex"));
        assert!(!policy.is_opted_in("other"), "未列入 = 未 opt-in");
    }

    #[test]
    fn with_org_toggles_optin_idempotently_and_clones() {
        let base = MiningOptInPolicy::new(["acme".to_string()]);
        // 加入新 org：原集合不动（clone）。
        let added = base.with_org("globex", true);
        assert!(added.is_opted_in("globex"), "新增 opt-in 生效");
        assert!(added.is_opted_in("acme"), "原 opt-in 保留");
        assert!(!base.is_opted_in("globex"), "原策略不被改（clone）");
        // 重复加入幂等。
        assert!(
            added.with_org("globex", true).is_opted_in("globex"),
            "幂等加入"
        );
        // 移除。
        let removed = added.with_org("acme", false);
        assert!(!removed.is_opted_in("acme"), "移除 opt-in 生效");
        assert!(removed.is_opted_in("globex"), "其他 org 不受影响");
        // 移除不存在的 org 幂等（不 panic）。
        assert!(!removed.with_org("nope", false).is_opted_in("nope"));
    }
}
