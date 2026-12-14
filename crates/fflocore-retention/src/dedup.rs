//! P5.2b·F9.3.2 去重：**纯只读冗余报告**（ADR 0012 D3）。
//!
//! 机械精确去重——对FFLOCore自己的 CH 库做 SQL 级聚合（与 /metrics、计费同性质，决策③「FFLOCore只做机械聚合」）：
//! 按 `(model, prompt_fingerprint)` 分组数同指纹簇 → 给「同一 prompt 重复 N 次 / 累计 input token / 代表
//! trace 指针」。**指纹是哈希非内容**（[`crate::fingerprint`] 摄入期算），报告**不内联任何内容**（只哈希 +
//! 聚合计数 + 指针）——故 RBAC 归 ReadCatalog 指针档（≠ recalibrate 内联脱敏内容的 break-glass）。
//!
//! 红线（ADR 0012 D3）：
//! - **只产报告、绝不自动改写客户端 prompt**（改写客户端语义有正确性风险，处置权留上层 / 运维）。
//! - **org 强制隔离**：复用 [`crate::reader::push_scope_predicates`]（单一隔离 / 注入安全真源，ADR 0011 D1）。
//! - **排除空指纹**：增列前旧行 / 非 chat 记录 `prompt_fingerprint=''` → SQL `!= ''` 排除，绝不把一批
//!   「未算指纹」的行误聚成巨型假簇（诚实边界）。
//! - **近重复 / 高频样板**：精确指纹先行；embedding 近似聚类 / 样板检测留后续（ADR 0012 仍开放②）→
//!   本期 [`DedupReport::boilerplate`] 恒空（不假装做了）。

use std::sync::Arc;

use async_trait::async_trait;

use crate::clickhouse::ClickHouseClient;
use crate::error::RetentionError;
use crate::reader::{MAX_PAGE, NUMERIC_GUARD, RecordQuery, push_scope_predicates};

/// 去重报告契约版本（breaking 改版即升）。
pub const DEDUP_SCHEMA_VERSION: &str = "p5.2b.dedup.v1";

/// `count >= min_count` 的最小下限：`count=1` 非重复，故 min_count 至少 2（防 0/1 返全表非重复行）。
pub const MIN_DUP_COUNT: u64 = 2;

/// 去重节省「成色」（F9.3.4 / ADR 0012 D5 `maturity` 维）：FFLOCore**只产报告、绝不改写客户端 prompt**
/// → 节省须客户端自行去重才兑现 → 永远 **advisory**（与未来 recalibrate=`projected`〔须 shadow〕/
/// cache=`realized`〔命中即省〕并列；三栏不可加总为「总降本」，见 ADR 0012 D5）。
pub const DEDUP_SAVINGS_MATURITY: &str = "advisory";

/// 去重查询 = 检索维（org 强制 + 可选收窄，复用 [`RecordQuery`]）+ 重复阈值。
#[derive(Debug, Clone)]
pub struct DedupQuery {
    /// 隔离根 + 可选收窄（team/project/vkey/model/provider/时间窗）。**cursor 不用**（报告取 top-N 簇、非翻页）。
    pub query: RecordQuery,
    /// 只报 `count >= min_count` 的簇（默认 / 下限 [`MIN_DUP_COUNT`]）。
    pub min_count: u64,
}

impl DedupQuery {
    /// 仅设 org（隔离根），min_count 取 [`MIN_DUP_COUNT`]，limit 取 [`MAX_PAGE`]。
    pub fn new(org_id: impl Into<String>) -> Self {
        Self {
            query: RecordQuery::new(org_id),
            min_count: MIN_DUP_COUNT,
        }
    }
}

/// 冗余报告（导出、无新存储；指针式无内容内联）。
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct DedupReport {
    /// 版本化契约标识（[`DEDUP_SCHEMA_VERSION`]）。
    pub schema_version: String,
    /// 本次实际应用的重复阈值（回显，可复现 / 可审计）。
    pub min_count: u64,
    /// 精确重复簇（同 `(model, 指纹)`，按 count 降序）。
    pub exact_clusters: Vec<ExactDupCluster>,
    /// F9.3.4 净降本口径·**phase-1 = dedup advisory rollup**：对本报告返回的簇聚合「可省 token」
    /// （[`DedupRollup`]，从 `exact_clusters` 派生）。**advisory/可省**——FFLOCore不改写 prompt、节省须客户端
    /// 自行去重。`truncated` 时为**下界**。
    pub rollup: DedupRollup,
    /// 高频样板 / 压缩建议——**本期恒空**（近重复 / 样板检测留后续，ADR 0012 仍开放②；不假装做了）。
    pub boilerplate: Vec<BoilerplateHint>,
    /// 簇数达 LIMIT 上限 → `true`（诚实标截断，绝不假称已覆盖全部重复簇）。
    pub truncated: bool,
}

/// 去重冗余 rollup（F9.3.4 / ADR 0012 D5 净降本口径·**phase-1**）。
///
/// 对 [`DedupReport::exact_clusters`] 聚合「**advisory 可省 input token**」。三点诚实边界：
/// 1. **advisory/可省非已省**：FFLOCore只产报告、绝不改写客户端 prompt（ADR 0012 D3）→ 节省只有在客户端
///    自行去重后才兑现（[`DEDUP_SAVINGS_MATURITY`]）。
/// 2. **净≈毛、无独立 net 列**：去重唯一「挖矿成本」是 CH SQL 聚合（infra 级、**非 token 计量**）→
///    不存在 token 计量的挖矿减项。ADR D5「绝不只报毛省」在此 = **诚实声明成本为近零 infra**（非隐藏）。
/// 3. **下界（`is_lower_bound`）= 仅表 LIMIT 截断**：rollup 只聚合本报告**返回**的簇。`is_lower_bound`
///    **只**绑定 `truncated`（簇数达 LIMIT、仍有簇被静默截掉）→ 真实可省 ≥ 本值。注意它**不**翻转于
///    运维**显式选定**的过滤（`min_count > 2`、query 收窄 team/时间窗、排空指纹）——这些下 rollup 是
///    **该 scope 子集**（非全 org 精确值）、但属运维知情选择故不标 flag；消费方须连同 `min_count` +
///    query 参数一起读，绝不单凭 `is_lower_bound=false` 当「全 org 精确总额」。
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct DedupRollup {
    /// 节省成色（[`DEDUP_SAVINGS_MATURITY`] = `advisory`；与 recalibrate=`projected` / cache=`realized` 并列）。
    pub maturity: String,
    /// 本报告簇数（= [`DedupReport::exact_clusters`] 长度）。
    pub cluster_count: u64,
    /// 冗余请求数 = Σ`(count − 1)`（每簇留 1 份、其余为冗余）。
    pub redundant_request_count: u64,
    /// advisory 可省 input token = Σ`floor(total_input_tokens × (count − 1) / count)`（每簇留 1 份）。
    /// **估计值口径**：`total_input_tokens` 是簇内累计、按 `(count-1)/count` 折算 = 隐含「簇内各请求 input
    /// 近似均分」；同指纹但 cached-token 占比不同的请求会与真实可省有偏差（aggregate-only advisory 的常规近似）。
    /// u128 中间量防溢出、溢出钳到 `u64::MAX`。
    pub advisory_savable_input_tokens: u64,
    /// 本 rollup 是否为下界：**仅**报告 [`DedupReport::truncated`]（簇数达 LIMIT、仍有簇被截）时 = `true`
    /// → 真实可省 ≥ 本值。**不**含运维显式过滤（`min_count>2` / query 收窄）下的 scope 子集——详见
    /// [`DedupRollup`] 类型文档第 3 点。
    pub is_lower_bound: bool,
}

/// 从簇聚合 [`DedupRollup`]（纯函数）。风险 = `(count−1)/count` 整数 floor 口径 + u128 防溢出 + 下界标注。
/// `count < 2` 防御性跳过（`HAVING cnt >= min_count >= 2` 保证不达，仍兜底防误算）。
fn compute_rollup(clusters: &[ExactDupCluster], truncated: bool) -> DedupRollup {
    let mut redundant: u128 = 0;
    let mut savable: u128 = 0;
    for c in clusters {
        if c.count < MIN_DUP_COUNT {
            continue;
        }
        let extra = u128::from(c.count - 1);
        redundant += extra;
        // 可省 ≈ total × (count−1) / count（留 1 份；floor）。u128 防 total×extra 溢出 u64。
        savable += u128::from(c.total_input_tokens) * extra / u128::from(c.count);
    }
    DedupRollup {
        maturity: DEDUP_SAVINGS_MATURITY.to_string(),
        cluster_count: clusters.len() as u64,
        redundant_request_count: redundant.min(u128::from(u64::MAX)) as u64,
        advisory_savable_input_tokens: savable.min(u128::from(u64::MAX)) as u64,
        is_lower_bound: truncated,
    }
}

/// 一个精确重复簇：同 `(model, 归一化指纹)` 出现 ≥ `min_count` 次。
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ExactDupCluster {
    /// 归一化内容 SHA-256（**非内容本体**，[`crate::fingerprint`]）。
    pub fingerprint: String,
    /// 该簇的 effective model（分组键之一 → 每簇单模型，token / 成本口径一致）。
    pub model: String,
    /// 同 `(model, 指纹)` 出现次数。
    pub count: u64,
    /// 累计 input token（含 cached，TZ 归一）；去重**可省** ≈ `total * (count-1) / count`（同 prompt 同 input）。
    pub total_input_tokens: u64,
    /// 一个代表指针（溯源用，**非内容内联**）；据此对单 trace 走 break-glass replay 看内容。
    pub sample_trace_id: String,
}

/// 高频样板 / 压缩建议（占位契约；本期不产，留后续近重复增强）。
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct BoilerplateHint {
    pub kind: String,
    pub hint: String,
}

/// 去重分析出口（**返 `Result`**，archetype B；对偶 [`crate::reader::RetentionReader`]）。
#[async_trait]
pub trait DedupAnalyzer: Send + Sync {
    /// 机械精确去重（org 强制隔离 + 可选收窄 + 阈值 + top-N 截断）。
    async fn analyze(&self, dq: &DedupQuery) -> Result<DedupReport, RetentionError>;
}

/// 实际应用的阈值（下限钉 [`MIN_DUP_COUNT`]，防 0/1 返全表）。
fn effective_min_count(dq: &DedupQuery) -> u64 {
    dq.min_count.max(MIN_DUP_COUNT)
}

/// 构造去重聚合 SQL + 绑定参数（纯函数）：[`push_scope_predicates`]（org 强制 + 可选收窄，复用 reader 隔离 /
/// 注入安全真源）+ `prompt_fingerprint != ''`（排空指纹）+ `GROUP BY (指纹, model)` + `HAVING count >= 阈值`
/// + 固定 ORDER BY + LIMIT + 数值护栏。阈值经 param 绑定（注入安全：SQL 模板只含字面列名）。
pub(crate) fn build_dedup_sql(dq: &DedupQuery) -> (String, Vec<(String, String)>) {
    let mut sql = String::from(
        "SELECT prompt_fingerprint, model, count() AS cnt, sum(input_tokens) AS total_input, \
         any(trace_id) AS sample_trace FROM inference_records",
    );
    let mut params: Vec<(String, String)> = Vec::new();
    push_scope_predicates(&mut sql, &mut params, &dq.query);

    // 排除空指纹（增列前旧行 / 非 chat → ''）：绝不把「未算指纹」的行聚成巨型假簇（诚实边界）。
    sql.push_str(" AND prompt_fingerprint != ''");
    // 分组 (指纹, model)：每簇单模型，口径 / 成本一致（model 不入指纹、在此分组，与缓存键 model 独立分量对齐）。
    sql.push_str(" GROUP BY prompt_fingerprint, model");
    // 只留真重复（count >= min_count，阈值 param 绑定 + 下限钉 2）。
    sql.push_str(" HAVING cnt >= {min_count:UInt64}");
    params.push(("min_count".to_string(), effective_min_count(dq).to_string()));

    let lim = dq.query.limit.min(MAX_PAGE);
    // 固定排序：重复最多 / 浪费 token 最多在前；指纹兜底全序（结果确定）。
    sql.push_str(&format!(
        " ORDER BY cnt DESC, total_input DESC, prompt_fingerprint ASC LIMIT {lim} {NUMERIC_GUARD}"
    ));
    (sql, params)
}

/// 解析 CH `FORMAT JSON` 聚合响应 → [`DedupReport`]。满簇（取回 == limit）→ `truncated=true`。
/// 纯函数：风险 = 数值护栏正确性（count/sum 为裸 UInt64）+ 截断推导。
pub(crate) fn parse_dedup_report(
    json: &str,
    effective_limit: u32,
    min_count: u64,
) -> Result<DedupReport, RetentionError> {
    #[derive(serde::Deserialize)]
    struct Row {
        prompt_fingerprint: String,
        model: String,
        cnt: u64,
        total_input: u64,
        sample_trace: String,
    }
    #[derive(serde::Deserialize)]
    struct Resp {
        data: Vec<Row>,
    }
    let resp: Resp =
        serde_json::from_str(json).map_err(|e| RetentionError::Serialize(e.to_string()))?;
    // 满簇 → 可能还有更多重复簇被 LIMIT 截掉 → 诚实标 truncated。
    let truncated = effective_limit > 0 && resp.data.len() as u32 == effective_limit;
    let exact_clusters: Vec<ExactDupCluster> = resp
        .data
        .into_iter()
        .map(|r| ExactDupCluster {
            fingerprint: r.prompt_fingerprint,
            model: r.model,
            count: r.cnt,
            total_input_tokens: r.total_input,
            sample_trace_id: r.sample_trace,
        })
        .collect();
    // F9.3.4：从已返回的簇派生 advisory rollup（truncated → 标下界）。
    let rollup = compute_rollup(&exact_clusters, truncated);
    Ok(DedupReport {
        schema_version: DEDUP_SCHEMA_VERSION.to_string(),
        min_count,
        exact_clusters,
        rollup,
        boilerplate: Vec::new(),
        truncated,
    })
}

/// 生产实现：CH `FORMAT JSON` 聚合（复用 reader 数值护栏）。**只持 CH**（指针式无 S3）。
/// 与 [`crate::DbRetentionReader`] / [`crate::extract::DbExtractionExporter`] 共享 CH Arc（同源、零新连接）。
pub struct DbDedupAnalyzer {
    ch: Arc<ClickHouseClient>,
}

impl DbDedupAnalyzer {
    /// 用与留存 reader / exporter 同源的 CH 句柄构造。
    pub fn new(ch: Arc<ClickHouseClient>) -> Self {
        Self { ch }
    }
}

#[async_trait]
impl DedupAnalyzer for DbDedupAnalyzer {
    async fn analyze(&self, dq: &DedupQuery) -> Result<DedupReport, RetentionError> {
        let (sql, params) = build_dedup_sql(dq);
        let bound: Vec<(&str, &str)> = params
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let json = self.ch.query_with_params(&sql, &bound).await?;
        let lim = dq.query.limit.min(MAX_PAGE);
        parse_dedup_report(&json, lim, effective_min_count(dq))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// org 强制隔离 + 注入安全（org 值只在 param、绝不拼进 SQL）+ 数值护栏 + 固定排序（继承 reader scope）。
    #[test]
    fn build_dedup_sql_inherits_scope_and_guards() {
        let (sql, params) = build_dedup_sql(&DedupQuery::new("org-42"));
        assert!(
            sql.contains("WHERE org_id = {org:String}"),
            "org 谓词须继承 reader（跨租户去重结构不可能）；实际: {sql}"
        );
        assert!(params.iter().any(|(k, v)| k == "org" && v == "org-42"));
        assert!(!sql.contains("org-42"), "org 值只在 param、绝不拼进 SQL");
        assert!(
            sql.contains("output_format_json_quote_64bit_integers=0"),
            "数值护栏须继承"
        );
        assert!(sql.trim_end().ends_with("FORMAT JSON"));
        assert!(sql.contains("ORDER BY cnt DESC"));
    }

    /// 去重核心：排空指纹 + GROUP BY (指纹, model) + HAVING count >= 阈值。
    #[test]
    fn build_dedup_sql_groups_and_excludes_empty_fingerprint() {
        let (sql, params) = build_dedup_sql(&DedupQuery::new("org-1"));
        assert!(
            sql.contains("AND prompt_fingerprint != ''"),
            "须排除空指纹（未算指纹的旧行/非 chat），绝不聚成假簇: {sql}"
        );
        assert!(
            sql.contains("GROUP BY prompt_fingerprint, model"),
            "按 (指纹,model) 分组: {sql}"
        );
        assert!(
            sql.contains("HAVING cnt >= {min_count:UInt64}"),
            "HAVING 阈值 param 绑定: {sql}"
        );
        assert!(
            params.iter().any(|(k, v)| k == "min_count" && v == "2"),
            "默认阈值 2"
        );
    }

    /// 阈值下限钉 2：min_count=0/1 → 实际应用 2（防返全表非重复行）。
    #[test]
    fn min_count_floored_to_two() {
        for raw in [0u64, 1] {
            let mut dq = DedupQuery::new("org-1");
            dq.min_count = raw;
            let (_, params) = build_dedup_sql(&dq);
            assert!(
                params.iter().any(|(k, v)| k == "min_count" && v == "2"),
                "min_count={raw} 应钉到 2"
            );
        }
        // 显式高阈值原样透传。
        let mut dq = DedupQuery::new("org-1");
        dq.min_count = 5;
        let (_, params) = build_dedup_sql(&dq);
        assert!(params.iter().any(|(k, v)| k == "min_count" && v == "5"));
    }

    /// 可选收窄维继承（team）+ 与去重谓词同层（注入安全）。
    #[test]
    fn build_dedup_sql_inherits_narrowing() {
        let mut dq = DedupQuery::new("org-42");
        dq.query.team_id = Some("team-hr".into());
        let (sql, params) = build_dedup_sql(&dq);
        assert!(sql.contains("AND team_id = {team:String}"));
        assert!(params.iter().any(|(k, v)| k == "team" && v == "team-hr"));
    }

    /// 注入：org 含 SQL 元字符 → 只在 param、绝不拼进 SQL 文本。
    #[test]
    fn build_dedup_sql_binds_injection_in_params() {
        let dq = DedupQuery::new("'; DROP TABLE inference_records; --");
        let (sql, params) = build_dedup_sql(&dq);
        assert!(!sql.contains("DROP TABLE"), "注入值绝不进 SQL 文本: {sql}");
        assert!(
            params.iter().any(|(_, v)| v.contains("DROP TABLE")),
            "注入值经 param 绑定"
        );
    }

    /// limit 超 MAX_PAGE 须 clamp。
    #[test]
    fn build_dedup_sql_clamps_limit() {
        let mut dq = DedupQuery::new("org-1");
        dq.query.limit = 100_000;
        let (sql, _) = build_dedup_sql(&dq);
        assert!(
            sql.contains(&format!("LIMIT {MAX_PAGE} ")),
            "limit 须 clamp 到 MAX_PAGE"
        );
        assert!(!sql.contains("100000"));
    }

    /// 解析：CH FORMAT JSON 聚合 → DedupReport；满簇（== limit）→ truncated。
    #[test]
    fn parse_dedup_report_maps_rows_and_flags_truncation() {
        let json = r#"{"data":[
            {"prompt_fingerprint":"aa","model":"gpt-4o","cnt":5,"total_input":500,"sample_trace":"t1"},
            {"prompt_fingerprint":"bb","model":"claude","cnt":2,"total_input":40,"sample_trace":"t2"}
        ]}"#;
        // effective_limit=2 且取回 2 → 满页 truncated。
        let rep = parse_dedup_report(json, 2, 2).unwrap();
        assert_eq!(rep.schema_version, DEDUP_SCHEMA_VERSION);
        assert_eq!(rep.min_count, 2);
        assert_eq!(rep.exact_clusters.len(), 2);
        assert_eq!(rep.exact_clusters[0].fingerprint, "aa");
        assert_eq!(rep.exact_clusters[0].model, "gpt-4o");
        assert_eq!(rep.exact_clusters[0].count, 5);
        assert_eq!(rep.exact_clusters[0].total_input_tokens, 500);
        assert_eq!(rep.exact_clusters[0].sample_trace_id, "t1");
        assert!(rep.boilerplate.is_empty(), "v1 boilerplate 恒空");
        assert!(rep.truncated, "取回数==limit → 截断");
        // F9.3.4 rollup：cluster_count=2；redundant=(5-1)+(2-1)=5；savable=floor(500*4/5)+floor(40*1/2)=400+20=420；
        // truncated → 下界。
        assert_eq!(rep.rollup.maturity, DEDUP_SAVINGS_MATURITY);
        assert_eq!(rep.rollup.cluster_count, 2);
        assert_eq!(rep.rollup.redundant_request_count, 5);
        assert_eq!(rep.rollup.advisory_savable_input_tokens, 420);
        assert!(
            rep.rollup.is_lower_bound,
            "truncated 报告的 rollup 须标下界"
        );
    }

    /// 不足 limit → 末页非截断；rollup 非下界。
    #[test]
    fn parse_dedup_report_not_truncated_when_under_limit() {
        let json = r#"{"data":[{"prompt_fingerprint":"aa","model":"m","cnt":3,"total_input":30,"sample_trace":"t"}]}"#;
        let rep = parse_dedup_report(json, 500, 2).unwrap();
        assert!(!rep.truncated, "取回 1 < limit 500 → 非截断");
        assert_eq!(rep.exact_clusters.len(), 1);
        // rollup：cluster_count=1；redundant=2；savable=floor(30*2/3)=20；非截断 → 非下界。
        assert_eq!(rep.rollup.cluster_count, 1);
        assert_eq!(rep.rollup.redundant_request_count, 2);
        assert_eq!(rep.rollup.advisory_savable_input_tokens, 20);
        assert!(!rep.rollup.is_lower_bound);
    }

    fn cluster(count: u64, total_input_tokens: u64) -> ExactDupCluster {
        ExactDupCluster {
            fingerprint: "fp".into(),
            model: "m".into(),
            count,
            total_input_tokens,
            sample_trace_id: "t".into(),
        }
    }

    /// rollup 核心：Σ(count-1) 冗余 + Σ floor(total*(count-1)/count) 可省（含 floor 边角）。
    #[test]
    fn compute_rollup_floors_and_sums() {
        // count=3,total=100 → floor(100*2/3)=66（floor，非 66.67）；count=4,total=400 → 400*3/4=300。
        let clusters = vec![cluster(3, 100), cluster(4, 400)];
        let r = compute_rollup(&clusters, false);
        assert_eq!(r.cluster_count, 2);
        assert_eq!(r.redundant_request_count, 2 + 3);
        assert_eq!(r.advisory_savable_input_tokens, 66 + 300, "floor 口径");
        assert!(!r.is_lower_bound);
        assert_eq!(r.maturity, "advisory");
    }

    /// 空簇 → rollup 全 0；truncated 参数仍如实传递（即便无簇也可能被截在前）。
    #[test]
    fn compute_rollup_empty_is_zero_but_keeps_lower_bound_flag() {
        let r = compute_rollup(&[], true);
        assert_eq!(r.cluster_count, 0);
        assert_eq!(r.redundant_request_count, 0);
        assert_eq!(r.advisory_savable_input_tokens, 0);
        assert!(r.is_lower_bound, "truncated 参数如实传递");
    }

    /// 防御：count < MIN_DUP_COUNT 的簇（HAVING 理论不达）不计入 rollup。
    #[test]
    fn compute_rollup_skips_below_min_count() {
        let clusters = vec![cluster(1, 999), cluster(2, 40)];
        let r = compute_rollup(&clusters, false);
        // cluster_count 仍计全部返回簇（诚实回显返回了什么）；但 redundant/savable 只算 count>=2 的。
        assert_eq!(r.cluster_count, 2);
        assert_eq!(r.redundant_request_count, 1, "count=1 簇不贡献冗余");
        assert_eq!(
            r.advisory_savable_input_tokens, 20,
            "count=1 簇不贡献可省（floor(40*1/2)=20）"
        );
    }

    /// u128 中间量防溢出：大 total × 大 (count-1) 不 panic、不回绕。
    #[test]
    fn compute_rollup_no_overflow_on_large_values() {
        // total 接近 u64 上界、count=2 → savable ≈ total/2，不溢出。
        let clusters = vec![cluster(2, u64::MAX)];
        let r = compute_rollup(&clusters, false);
        assert_eq!(r.advisory_savable_input_tokens, u64::MAX / 2);
        assert_eq!(r.redundant_request_count, 1);
    }
}
