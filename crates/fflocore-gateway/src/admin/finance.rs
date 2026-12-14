//! `admin::finance` —— 从 admin.rs 按域拆出（纯移动，无逻辑变更）。
use super::*;

/// 从 base_url 的 host 派生默认 provider_id（去 scheme/port，非字母数字折为 `-`）。
pub(crate) fn default_provider_id(base_url: &str) -> String {
    let host = base_url
        .trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split('/')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("");
    let id: String = host
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let trimmed = id.trim_matches('-');
    if trimmed.is_empty() {
        "discovered-provider".to_string()
    } else {
        trimmed.to_string()
    }
}

/// 审计检索 query 参数（任一维 `None` = 不过滤）。`limit` 缺省 100、夹到 `[1,1000]` 防一次拉爆。
#[derive(Debug, Default, Deserialize)]
pub struct AuditQueryParams {
    #[serde(default)]
    pub actor: Option<String>,
    #[serde(default)]
    pub action: Option<String>,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub limit: Option<i64>,
}

/// 出参：一条审计记录（gateway API 形态；映射自 tenancy `AuditLogRow`，`at` 转 RFC3339）。
#[derive(Debug, Serialize)]
pub struct AuditEntry {
    pub id: i64,
    /// 全局 admin 动作为 `None`（`org_id NULL`）；本端点 org-scoped 故恒为该 org。
    pub org_id: Option<String>,
    pub actor: String,
    pub action: String,
    pub target: Option<String>,
    pub result: String,
    /// 落库时刻（RFC3339）。
    pub at: String,
}

/// 出参：审计检索结果（org + 条数 + 倒序记录）。
#[derive(Debug, Serialize)]
pub struct AuditListResponse {
    pub org_id: String,
    pub count: usize,
    pub entries: Vec<AuditEntry>,
}

/// 审计读取上限（默认 / 硬顶）：防一次请求拉爆审计表。
const AUDIT_LIMIT_DEFAULT: i64 = 100;
const AUDIT_LIMIT_MAX: i64 = 1000;

/// `GET /admin/audit/{org}`：检索某租户的 append-only 审计日志（ReadAudit 能力，RBAC ADR 0009 → 0014）。
///
/// 经 admin bearer 门（[`crate::admin_auth::admin_authz`]，需 `ReadAudit` 能力）+ tenancy 行级隔离收口
/// （`WHERE org_id`，调用方无从读他租户）。可选 `?actor=&action=&target=&limit=` 过滤；按时间倒序。
/// 未配审计存储（无 DATABASE_URL / 租户库）→ 409（无数据可读、非读失败）。
///
/// **读取不落审计**（deliberate）：只读检索非变更动作、且会与审计表自递归刷屏；变更类（reload/GDPR 删）
/// 才落审计。append-only 不变量不受读影响（[`fflocore_audit::AuditSink`] 不暴露 update/delete）。
pub async fn list_audit(
    State(state): State<AppState>,
    Path(org): Path<String>,
    Query(params): Query<AuditQueryParams>,
) -> Result<Json<AuditListResponse>, AdminError> {
    let Some(audit) = state.audit() else {
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "网关未配置审计存储（无 DATABASE_URL / 租户库），无审计可检索。".to_string(),
        ));
    };
    let limit = params
        .limit
        .unwrap_or(AUDIT_LIMIT_DEFAULT)
        .clamp(1, AUDIT_LIMIT_MAX);
    let filter = AuditFilter {
        actor: params.actor,
        action: params.action,
        target: params.target,
    };
    let rows = audit
        .list_audit(&OrgId::from(org.clone()), filter, limit)
        .await
        .map_err(|e| {
            AdminError::with_status(StatusCode::BAD_GATEWAY, format!("审计检索失败：{e}"))
        })?;
    let entries: Vec<AuditEntry> = rows
        .into_iter()
        .map(|r| AuditEntry {
            id: r.id,
            org_id: r.org_id,
            actor: r.actor,
            action: r.action,
            target: r.target,
            result: r.result,
            at: r.at.to_rfc3339(),
        })
        .collect();
    Ok(Json(AuditListResponse {
        org_id: org,
        count: entries.len(),
        entries,
    }))
}

// ================= P1 读侧基座：账本只读 API（看钱能力 ReadFinance，ADR 0014 D4）=================
//
// `GET /admin/usage/{org}`（KPI + 时序）· `GET /admin/logs/{org}`（调用明细 + 单行下钻）·
// `GET /admin/cost/{org}`（四维 × 币种成本归因）。三者皆经 `admin_auth::admin_authz`（需 `ReadFinance`
// 能力，审计/运维/Owner/超管）+ tenancy 行级隔离（`OrgScope` 强制 `WHERE org_id`）。数据全取自 P2b.1 `inference_usage`
// 账本（无新表）；未配库（无 `DATABASE_URL`）→ 409。**读不落审计**（同 list_audit：非变更动作、避免自递归）。

/// 用量/成本读侧的统一 query 参数（任一 `None` = 不过滤该维；时间窗 RFC3339、半开 `[since, until)`）。
/// 端点特有项（`bucket`/`limit`/`by`）各取所需，其余忽略。
#[derive(Debug, Default, Deserialize)]
pub struct UsageQueryParams {
    /// 时间下界（RFC3339，含）。
    #[serde(default)]
    pub since: Option<String>,
    /// 时间上界（RFC3339，不含）。
    #[serde(default)]
    pub until: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    /// 应用维（project_id）。
    #[serde(default)]
    pub project: Option<String>,
    /// 密钥维（virtual_key_id）。
    #[serde(default)]
    pub vkey: Option<String>,
    /// 时序归桶粒度（`hour`|`day`，默认 `day`）——仅 `/admin/usage` 用。
    #[serde(default)]
    pub bucket: Option<String>,
    /// 明细条数上限（默认 100、夹 `[1,1000]`）——仅 `/admin/logs` 用。
    #[serde(default)]
    pub limit: Option<i64>,
    /// 成本归因拆分维（`app`|`team`|`vkey`|`model`|`provider`，默认 `model`）——仅 `/admin/cost` 用。
    #[serde(default)]
    pub by: Option<String>,
}

/// 明细读取上限（默认 / 硬顶）：防一次拉爆账本（同审计检索口径）。
const USAGE_LOG_LIMIT_DEFAULT: i64 = 100;
const USAGE_LOG_LIMIT_MAX: i64 = 1000;

/// 解析单个 RFC3339 时间戳（`None` 透传；非法 → 400）。
fn parse_rfc3339(
    raw: &Option<String>,
    field: &str,
) -> Result<Option<chrono::DateTime<chrono::Utc>>, AdminError> {
    match raw {
        None => Ok(None),
        Some(s) => chrono::DateTime::parse_from_rfc3339(s)
            .map(|dt| Some(dt.with_timezone(&chrono::Utc)))
            .map_err(|e| {
                AdminError::with_status(
                    StatusCode::BAD_REQUEST,
                    format!("{field} 非法 RFC3339 时间戳：{e}"),
                )
            }),
    }
}

/// query 参数 → tenancy [`UsageFilter`]（时间戳解析失败 → 400）。
fn build_usage_filter(
    p: &UsageQueryParams,
) -> Result<fflocore_tenancy::model::UsageFilter, AdminError> {
    Ok(fflocore_tenancy::model::UsageFilter {
        since: parse_rfc3339(&p.since, "since")?,
        until: parse_rfc3339(&p.until, "until")?,
        model: p.model.clone(),
        provider: p.provider.clone(),
        project_id: p.project.clone(),
        virtual_key_id: p.vkey.clone(),
    })
}

/// 取账本读侧句柄；未配库 → 409（无数据可读、非读失败，同 list_audit）。
fn usage_reader(
    state: &AppState,
) -> Result<std::sync::Arc<dyn fflocore_metering::UsageReader>, AdminError> {
    state.usage().cloned().ok_or_else(|| {
        AdminError::with_status(
            StatusCode::CONFLICT,
            "网关未配置账本读侧（无 DATABASE_URL），无用量/成本可检索。".to_string(),
        )
    })
}

/// 某币种成本小计（API 形态，映射自 tenancy `CurrencyCost`）。
#[derive(Debug, Serialize)]
pub struct CurrencyCostEntry {
    pub currency: String,
    pub total_cost: f64,
    pub requests: i64,
}

/// 用量概览（KPI）：token/请求合计 + 缺价行数 + 按币种成本（绝不跨币种相加）。
#[derive(Debug, Serialize)]
pub struct UsageSummaryBody {
    pub requests: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub reasoning_tokens: i64,
    pub cached_tokens: i64,
    pub cache_write_tokens: i64,
    pub unpriced_requests: i64,
    pub cost_by_currency: Vec<CurrencyCostEntry>,
}

/// 用量时序一桶（`bucket` = 该桶起点的 RFC3339 瞬时；成本不入时序）。
#[derive(Debug, Serialize)]
pub struct UsageSeriesEntry {
    pub bucket: String,
    pub requests: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
}

/// `GET /admin/usage/{org}` 出参：概览 + 时序。
#[derive(Debug, Serialize)]
pub struct UsageResponse {
    pub org_id: String,
    pub summary: UsageSummaryBody,
    /// 时序归桶粒度（回显，便于前端标轴）。
    pub bucket: String,
    pub series: Vec<UsageSeriesEntry>,
}

/// `GET /admin/usage/{org}`：本租户用量 KPI + 时序（auditor tier 只读，org 行级隔离）。
/// 可选 `?since=&until=&model=&provider=&project=&vkey=&bucket=hour|day`（默认 `day`）。
pub async fn get_usage(
    State(state): State<AppState>,
    Path(org): Path<String>,
    Query(params): Query<UsageQueryParams>,
) -> Result<Json<UsageResponse>, AdminError> {
    let reader = usage_reader(&state)?;
    let filter = build_usage_filter(&params)?;
    let bucket_str = params.bucket.as_deref().unwrap_or("day");
    let bucket =
        fflocore_tenancy::model::TimeBucket::from_query_str(bucket_str).ok_or_else(|| {
            AdminError::with_status(
                StatusCode::BAD_REQUEST,
                format!("非法 bucket {bucket_str:?}（须 hour|day）"),
            )
        })?;
    let org_id = OrgId::from(org.clone());

    let summary = reader
        .usage_summary(&org_id, filter.clone())
        .await
        .map_err(|e| {
            AdminError::with_status(StatusCode::BAD_GATEWAY, format!("用量概览检索失败：{e}"))
        })?;
    let series = reader
        .usage_series(&org_id, filter, bucket)
        .await
        .map_err(|e| {
            AdminError::with_status(StatusCode::BAD_GATEWAY, format!("用量时序检索失败：{e}"))
        })?;

    Ok(Json(UsageResponse {
        org_id: org,
        summary: UsageSummaryBody {
            requests: summary.totals.requests,
            input_tokens: summary.totals.input_tokens,
            output_tokens: summary.totals.output_tokens,
            reasoning_tokens: summary.totals.reasoning_tokens,
            cached_tokens: summary.totals.cached_tokens,
            cache_write_tokens: summary.totals.cache_write_tokens,
            unpriced_requests: summary.totals.unpriced_requests,
            cost_by_currency: summary
                .cost_by_currency
                .into_iter()
                .map(|c| CurrencyCostEntry {
                    currency: c.currency,
                    total_cost: c.total_cost,
                    requests: c.requests,
                })
                .collect(),
        },
        bucket: bucket_str.to_string(),
        series: series
            .into_iter()
            .map(|p| UsageSeriesEntry {
                bucket: p.bucket.to_rfc3339(),
                requests: p.requests,
                input_tokens: p.input_tokens,
                output_tokens: p.output_tokens,
            })
            .collect(),
    }))
}

/// 一条调用明细（API 形态，映射自 tenancy `InferenceRecord`；单行即「raw metadata」下钻数据）。
#[derive(Debug, Serialize)]
pub struct InferenceLogEntry {
    pub inference_id: String,
    pub team_id: String,
    pub project_id: String,
    pub virtual_key_id: String,
    pub model: String,
    pub provider: Option<String>,
    /// 别名计费可追溯（migration 0017）：本次请求实际路由到的上游真实模型名（如 `claude-sonnet-5` 行为
    /// `deepseek-v4-flash`）。`null` = 别名即真名（真实模型直连）或迁移前历史行。财务/审计据此区分「影射别名」行
    /// 当时的真实后端；`model` 字段仍为入口别名（展示口径不变）。
    pub upstream_model: Option<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub reasoning_tokens: i64,
    pub cached_tokens: i64,
    pub cache_write_tokens: i64,
    pub cost: Option<f64>,
    pub currency: Option<String>,
    pub price_provenance: Option<String>,
    /// 落账时刻（RFC3339）。
    pub created_at: String,
}

/// `GET /admin/logs/{org}` 出参：调用明细（倒序）。
#[derive(Debug, Serialize)]
pub struct LogsResponse {
    pub org_id: String,
    pub count: usize,
    pub entries: Vec<InferenceLogEntry>,
}

/// `GET /admin/logs/{org}`：本租户逐次推理明细（auditor tier 只读，org 行级隔离），按时间倒序。
/// 可选 `?since=&until=&model=&provider=&project=&vkey=&limit=`（默认 100、夹 `[1,1000]`）。
/// 每行携该次推理的全字段（token/成本/币种/价源/时刻）= 控制台「单次 raw metadata 下钻」数据来源。
pub async fn get_logs(
    State(state): State<AppState>,
    Path(org): Path<String>,
    Query(params): Query<UsageQueryParams>,
) -> Result<Json<LogsResponse>, AdminError> {
    let reader = usage_reader(&state)?;
    let filter = build_usage_filter(&params)?;
    let limit = params
        .limit
        .unwrap_or(USAGE_LOG_LIMIT_DEFAULT)
        .clamp(1, USAGE_LOG_LIMIT_MAX);
    let rows = reader
        .list_inferences(&OrgId::from(org.clone()), filter, limit)
        .await
        .map_err(|e| {
            AdminError::with_status(StatusCode::BAD_GATEWAY, format!("用量明细检索失败：{e}"))
        })?;
    let entries: Vec<InferenceLogEntry> = rows
        .into_iter()
        .map(|r| InferenceLogEntry {
            inference_id: r.inference_id,
            team_id: r.team_id,
            project_id: r.project_id,
            virtual_key_id: r.virtual_key_id,
            model: r.model,
            provider: r.provider,
            upstream_model: r.upstream_model,
            input_tokens: r.input_tokens,
            output_tokens: r.output_tokens,
            reasoning_tokens: r.reasoning_tokens,
            cached_tokens: r.cached_tokens,
            cache_write_tokens: r.cache_write_tokens,
            cost: r.cost,
            currency: r.currency,
            price_provenance: r.price_provenance,
            created_at: r.created_at.to_rfc3339(),
        })
        .collect();
    Ok(Json(LogsResponse {
        org_id: org,
        count: entries.len(),
        entries,
    }))
}

/// 成本归因一桶（API 形态，映射自 tenancy `CostBreakdownBucket`）。
#[derive(Debug, Serialize)]
pub struct CostBucketEntry {
    /// 维度取值（如 model 名 / project_id / provider）。
    pub key: String,
    /// 币种（缺价行为 `null`）。
    pub currency: Option<String>,
    /// 成本小计（缺价行为 `null`）。
    pub total_cost: Option<f64>,
    pub total_input: i64,
    pub total_output: i64,
    pub requests: i64,
}

/// `GET /admin/cost/{org}` 出参：按维度 × 币种的成本归因。
#[derive(Debug, Serialize)]
pub struct CostResponse {
    pub org_id: String,
    /// 拆分维（回显）。
    pub by: String,
    pub count: usize,
    pub buckets: Vec<CostBucketEntry>,
}

/// `GET /admin/cost/{org}`：本租户四维 × 币种成本归因（auditor tier 只读，org 行级隔离）。
/// 可选 `?by=app|team|vkey|model|provider`（默认 `model`）+ `?since=&until=&model=&provider=&project=&vkey=`。
/// **币种入桶**：账本可混币，跨币种求和无意义，故每个维度值再按币种拆；缺价行 `currency=null`、`total_cost=null`。
pub async fn get_cost(
    State(state): State<AppState>,
    Path(org): Path<String>,
    Query(params): Query<UsageQueryParams>,
) -> Result<Json<CostResponse>, AdminError> {
    let reader = usage_reader(&state)?;
    let filter = build_usage_filter(&params)?;
    let by_str = params.by.as_deref().unwrap_or("model");
    let by = fflocore_tenancy::model::CostDimension::from_query_str(by_str).ok_or_else(|| {
        AdminError::with_status(
            StatusCode::BAD_REQUEST,
            format!("非法 by {by_str:?}（须 app|team|vkey|model|provider）"),
        )
    })?;
    let rows = reader
        .cost_breakdown(&OrgId::from(org.clone()), by, filter)
        .await
        .map_err(|e| {
            AdminError::with_status(StatusCode::BAD_GATEWAY, format!("成本归因检索失败：{e}"))
        })?;
    let buckets: Vec<CostBucketEntry> = rows
        .into_iter()
        .map(|b| CostBucketEntry {
            key: b.key,
            currency: b.currency,
            total_cost: b.total_cost,
            total_input: b.total_input,
            total_output: b.total_output,
            requests: b.requests,
        })
        .collect();
    Ok(Json(CostResponse {
        org_id: org,
        by: by_str.to_string(),
        count: buckets.len(),
        buckets,
    }))
}

// ================= F4.6 读侧对账：账本 vs 当前价目录重算（auditor tier）=================
// `GET /admin/reconcile/{org}`：把本租户已落账的 `cost` 与**当前**价目录（capability resolver）对同一批
// token 的重算逐行比对，聚合「价目录漂移 / 历史计费偏差 / 漏价」差异报表。FFLOCore拿不到上游真实账单，故这是
// **账面自洽对账**（当前价能否复现历史账本），非「账面 vs 实付」金额核对；与 `fflocore_native_price_stale`
// 价表过期告警配套。逐行重算口径与写侧单一真源（同 `fflocore_metering::cost`）。**只读、不落审计**（同
// usage/logs/cost，防刷屏）。扫描受 `limit` 夹顶（默认 100、夹 [1,1000]）；`scanned>=limit` 时 `truncated=true`
// 提示缩窗再对账（全量对账靠翻页凑会放大 DB 压力且不完整，同 retention summary 取舍）。

/// 对账差异一桶（按 model × provider × 状态聚合；仅列「需关注」状态，`Match` 不入桶）。
#[derive(Debug, Serialize)]
pub struct ReconcileBucketEntry {
    pub model: String,
    pub provider: Option<String>,
    /// 闭集状态串：`drift`|`now_unpriced`|`newly_priced`|`currency_shift`|`unresolvable`。
    pub status: String,
    /// 该桶行数。
    pub samples: usize,
    /// 账本币种（snake-case `usd|cny`；`unresolvable` 桶可为 `null`）。
    pub currency: Option<String>,
    /// 账本落账合计（桶内有值行之和；`null` = 桶内均无账面值）。
    pub ledger_total: Option<f64>,
    /// 当前价重算合计（`null` = 桶内均重算不出，如 `now_unpriced`/`unresolvable`）。
    pub recomputed_total: Option<f64>,
    /// 同币种差额合计 `recomputed−ledger`（`null` = 跨币种 / 不可重算，不相减）。
    pub delta_total: Option<f64>,
}

/// `GET /admin/reconcile/{org}` 出参：对账状态计数 + 差异桶。
#[derive(Debug, Serialize)]
pub struct ReconcileResponse {
    pub org_id: String,
    /// 扫描行数（受 `limit` 夹顶）。
    pub scanned: usize,
    /// 扫描是否触顶（`true` = 可能还有未对账的更早行，缩 `since/until` 再跑）。
    pub truncated: bool,
    /// 各状态计数（闭集 key；含 `match`）。
    pub status_counts: std::collections::BTreeMap<String, usize>,
    /// 仅「需关注」状态的差异桶（按 |delta| 估降序——`unresolvable`/无 delta 桶垫底）。
    pub discrepancies: Vec<ReconcileBucketEntry>,
}

/// `GET /admin/reconcile/{org}`：本租户账本 vs 当前价目录重算对账（auditor tier 只读，org 行级隔离）。
/// 可选 `?since=&until=&model=&provider=&project=&vkey=&limit=`（默认 100、夹 `[1,1000]`）。
pub async fn get_reconcile(
    State(state): State<AppState>,
    Path(org): Path<String>,
    Query(params): Query<UsageQueryParams>,
) -> Result<Json<ReconcileResponse>, AdminError> {
    let reader = usage_reader(&state)?;
    let filter = build_usage_filter(&params)?;
    let limit = params
        .limit
        .unwrap_or(USAGE_LOG_LIMIT_DEFAULT)
        .clamp(1, USAGE_LOG_LIMIT_MAX);
    let rows = reader
        .list_inferences(&OrgId::from(org.clone()), filter, limit)
        .await
        .map_err(|e| {
            AdminError::with_status(StatusCode::BAD_GATEWAY, format!("对账明细检索失败：{e}"))
        })?;
    let scanned = rows.len();
    let truncated = scanned as i64 >= limit;

    let mut status_counts: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();
    // 差异聚合：键 (model, provider, status, **currency**)；值 (samples, ledger_sum, recomputed_sum, delta_sum)。
    // 币种入键是承重的：同一 model×provider 历史可能跨币种（USD seed→CNY native），若不分桶则合计会跨币种
    // 相加——违反全库「绝不跨币种相加」铁律。入键后每桶恒单币种，ledger/recomputed 合计各自口径自洽。
    type Agg = (usize, Option<f64>, Option<f64>, Option<f64>);
    // 桶 key：(model, provider, status, currency)——币种入键见上注。
    type BucketKey = (String, Option<String>, &'static str, Option<String>);
    let mut buckets: std::collections::BTreeMap<BucketKey, Agg> = std::collections::BTreeMap::new();

    for r in rows {
        let usage = fflocore_ir::IrUsage {
            input_tokens: r.input_tokens.max(0) as u64,
            output_tokens: r.output_tokens.max(0) as u64,
            reasoning_tokens: r.reasoning_tokens.max(0) as u64,
            cached_tokens: r.cached_tokens.max(0) as u64,
            cache_write_tokens: r.cache_write_tokens.max(0) as u64,
        };
        // 非 token 量纲（ADR 0017 D4）：视频行按秒、TTS 行按字符，据此走对应 generation_cost/character_cost 重算。
        let billed_seconds = r.billed_seconds.and_then(|s| u64::try_from(s).ok());
        let billed_characters = r.billed_characters.and_then(|c| u64::try_from(c).ok());
        let line = match (&r.provider, billed_seconds, billed_characters) {
            // 生成类按秒视频行：provider 常为 `None`（genmedia 旁路出图，非 TZ 单 provider 映射，
            // served_by 未暴露），但按秒价按 **model** 命中 litellm（与 provider 无关）→ 可对账。用 model-only
            // 价（`pricing_for("", model)`）进 reconcile_record 按秒重算，**而非**误判 Unresolvable（否则视频成本
            // 行永远「无法核对」，存 billed_seconds 供对账的意义落空）。
            (None, Some(secs), _) => {
                let pricing = state.pricing_for("", &r.model);
                fflocore_metering::reconcile_record(
                    r.cost,
                    r.currency.as_deref(),
                    &usage,
                    Some(secs),
                    None,
                    pricing.as_ref(),
                    r.created_at,
                )
            }
            // 生成类按字符音频行（ADR 0017 D4 TTS，对偶按秒）：provider=None + 字符量纲。经 `override_pricing_for`
            // （source=Override，与写侧 `resolve("", model)` 同源）取空 provider 补价 → 按字符重算。免费期无补价
            // → pricing None → 与账本 cost NULL 一致判 Match（非 Unresolvable，TTS 行量纲已知、本就可定位）；日后
            // 补 output_per_character → 旧行重算出价判 NewlyPriced。⚠️只认空 provider override，**不**被 chat 重名价
            // （`mimo-v2.5-tts` 在 TZ chat config 亦登记）误套——`override_pricing_for` 仅返 source=Override。
            (None, _, Some(chars)) => {
                let pricing = state.override_pricing_for("", &r.model);
                fflocore_metering::reconcile_record(
                    r.cost,
                    r.currency.as_deref(),
                    &usage,
                    None,
                    Some(chars),
                    pricing.as_ref(),
                    r.created_at,
                )
            }
            // provider 缺失且非按秒/按字符：两种同形行（ADR 0017 图像补价）——genmedia 旁路出图（空 provider + 人工
            // 刊例价覆盖，如 `gemini-3-pro-image`）vs chat failover「宁缺勿错」不归因。仅前者经 `override_pricing_for`
            // （source=Override，与写侧 `resolve("", model)` 同源）命中价 → 用 model-only 价做 token 重算（图 token ×
            // 图像率）使出图行可对账；后者无空 provider override（litellm 按名命中的 chat 价 source≠Override 不返回）
            // → 仍 Unresolvable，不被 litellm 套上未必正确的价（宁缺勿错）。
            (None, None, None) => {
                // 主查：空 provider override（genmedia 出图刊例价，见 override_pricing_for 注释）。
                // 别名价格继承回落：provider=None 的**虚拟别名**（如 failover 链别名 / 原生变体）在写侧走
                // `resolve("", upstream)` 全价计费——对账须同口径回落上游全价，否则误判 unresolvable。
                // upstream 取值口径（migration 0017）：**优先账本行持久化的历史真名**（落账当时映射），使别名后续
                // 换绑后端不致复算漂移；仅迁移前历史行（upstream_model=NULL）才回落**当前活配置** upstream_model_for。
                // 两者都只命中已知别名（真实模型名 upstream==alias 不入表 → 不触发），保持 chat failover「宁缺勿错」。
                let pricing = state.override_pricing_for("", &r.model).or_else(|| {
                    r.upstream_model
                        .clone()
                        .or_else(|| state.upstream_model_for(&r.model))
                        .and_then(|um| state.pricing_for("", &um))
                });
                match pricing {
                    Some(pricing) => fflocore_metering::reconcile_record(
                        r.cost,
                        r.currency.as_deref(),
                        &usage,
                        None,
                        None,
                        Some(&pricing),
                        r.created_at,
                    ),
                    None => fflocore_metering::ReconcileLine {
                        ledger: r.cost,
                        recomputed: None,
                        delta: None,
                        status: fflocore_metering::ReconcileStatus::Unresolvable,
                    },
                }
            }
            (Some(prov), _, _) => {
                // 别名价格继承对账：选取规则收口在 [`fflocore_metering::cost::effective_pricing`]——与 sink
                // 落账、budget 闸**同一个函数**（此前三处各写一份、注释都说同口径实则不同：落账看「别名可计价」、
                // 闸是「别名或上游任一可计价」、这里看「别名解析出 Some」）。令「继承上游价计费」的行（如
                // claude-sonnet-5 → deepseek-v4-flash）在对账时可复算、不误判 now_unpriced/discrepancy。
                //
                // upstream 取值（migration 0017）：**优先账本行持久化的历史真名**（落账当时映射），使别名后续
                // 换绑后端时历史行仍按当初后端复算、不漂移；仅迁移前历史行（upstream_model=NULL）才回落**当前
                // 活配置** upstream_model_for（与本迁移前行为一致）。故上游名在此处决定、不由选取函数推导。
                let upstream = r
                    .upstream_model
                    .clone()
                    .or_else(|| state.upstream_model_for(&r.model));
                let pricing = fflocore_metering::cost::effective_pricing(
                    &r.model,
                    upstream.as_deref(),
                    |m| state.pricing_for(prov, m),
                );
                fflocore_metering::reconcile_record(
                    r.cost,
                    r.currency.as_deref(),
                    &usage,
                    billed_seconds,
                    billed_characters,
                    pricing.as_ref(),
                    r.created_at,
                )
            }
        };

        *status_counts
            .entry(line.status.as_str().to_string())
            .or_default() += 1;

        if line.status.is_discrepancy() {
            let key = (
                r.model.clone(),
                r.provider.clone(),
                line.status.as_str(),
                r.currency.clone(),
            );
            let e = buckets.entry(key).or_insert((0, None, None, None));
            e.0 += 1;
            if let Some(l) = line.ledger {
                e.1 = Some(e.1.unwrap_or(0.0) + l);
            }
            if let Some(rc) = line.recomputed {
                e.2 = Some(e.2.unwrap_or(0.0) + rc);
            }
            if let Some(d) = line.delta {
                e.3 = Some(e.3.unwrap_or(0.0) + d);
            }
        }
    }

    let mut discrepancies: Vec<ReconcileBucketEntry> = buckets
        .into_iter()
        .map(
            |((model, provider, status, currency), (samples, lt, rt, dt))| ReconcileBucketEntry {
                model,
                provider,
                status: status.to_string(),
                samples,
                currency,
                ledger_total: lt,
                recomputed_total: rt,
                delta_total: dt,
            },
        )
        .collect();
    // |delta| 大者优先（无 delta 的桶——currency_shift/now_unpriced/unresolvable——垫底）。
    discrepancies.sort_by(|a, b| {
        let ka = a.delta_total.map(f64::abs).unwrap_or(f64::NEG_INFINITY);
        let kb = b.delta_total.map(f64::abs).unwrap_or(f64::NEG_INFINITY);
        kb.partial_cmp(&ka).unwrap_or(std::cmp::Ordering::Equal)
    });

    Ok(Json(ReconcileResponse {
        org_id: org,
        scanned,
        truncated,
        status_counts,
        discrepancies,
    }))
}
