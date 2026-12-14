//! `admin::limits` —— 从 admin.rs 按域拆出（纯移动，无逻辑变更）。
use super::*;

// ================= P3 密钥与租户：分层预算只读（operator tier）=================
//
// `GET /admin/budgets/{org}`：读某租户四层预算（org/team/project/vkey）+ 每条窗口内**实算已用**
// （账本 `SUM(cost)`,非 `budget.used` 列——后者非真源）。货币串(amount/spent/阈值)保 `Decimal` 精度,
// 前端解析。operator 门 + org 行级隔离;未配库 → 409。

/// 一条预算 + 实算已用（API 形态；货币/阈值为 `Decimal` 转串,保精度,前端 `Number()` 解析）。
#[derive(Debug, Serialize)]
pub struct BudgetEntry {
    pub id: String,
    /// 作用域层级：`org` / `team` / `project` / `virtual_key`。
    pub scope_level: String,
    /// 该层级的目标 id（org 层 = org 自身）。
    pub scope_id: String,
    /// 预算上限（货币串）。
    pub amount: String,
    /// 当前重置窗口内已用（账本聚合,货币串）。
    pub spent: String,
    /// 重置窗口：`daily` / `monthly` / `null`（不重置,全历史累计）。
    pub reset_window: Option<String>,
    /// 软阈占比（0..1,告警）；`null` = 无。
    pub soft_threshold: Option<String>,
    /// 硬阈占比（0..1,402 阻断）；`null` = 缺省视作 1.0。
    pub hard_threshold: Option<String>,
}

/// `GET /admin/budgets/{org}` 出参：四层预算 + 实算已用。
#[derive(Debug, Serialize)]
pub struct BudgetsResponse {
    pub org_id: String,
    pub count: usize,
    pub budgets: Vec<BudgetEntry>,
}

/// `GET /admin/budgets/{org}`：读某租户分层预算 + 窗口内实算已用（operator tier 只读,org 行级隔离）。
pub async fn get_budgets(
    State(state): State<AppState>,
    Path(org): Path<String>,
) -> Result<Json<BudgetsResponse>, AdminError> {
    let admin = state.tenant_admin().cloned().ok_or_else(|| {
        AdminError::with_status(
            StatusCode::CONFLICT,
            "网关未配置租户库（无 DATABASE_URL），无预算可读。".to_string(),
        )
    })?;
    let rows = admin
        .budgets(&OrgId::from(org.clone()))
        .await
        .map_err(|e| {
            AdminError::with_status(StatusCode::BAD_GATEWAY, format!("预算检索失败：{e}"))
        })?;
    let budgets: Vec<BudgetEntry> = rows
        .into_iter()
        .map(|s| BudgetEntry {
            id: s.budget.id,
            scope_level: s.budget.scope_level,
            scope_id: s.budget.scope_id,
            amount: s.budget.amount.to_string(),
            spent: s.spent,
            reset_window: s.budget.reset_window,
            soft_threshold: s.budget.soft_threshold.map(|d| d.to_string()),
            hard_threshold: s.budget.hard_threshold.map(|d| d.to_string()),
        })
        .collect();
    Ok(Json(BudgetsResponse {
        org_id: org,
        count: budgets.len(),
        budgets,
    }))
}

// ================= P3 密钥与租户：per-VKey 限流规则只读（operator tier）=================
//
// `GET /admin/ratelimits/{org}`：列出某租户各 vkey 的**已配限流规则**（RPM/TPM 上限）+ 限流子系统
// 健康。限流是 **config 驱动**（`FFLOCORE_RATE_LIMITS` 播种进 `RedisRateLimiter` 的 vkey→limit map）、
// **无 DB 表**——故读侧从 `AppState` 的限流闸做**纯内存内省**（[`RateLimitGate::configured_limits`]），
// **不触 Redis**（本片范围=只读已配规则,实时滑窗用量交 /metrics + OTLP,设值留后续）。
//
// **org 隔离**：限流规则按 vkey id 全局键控、无 org 关联;故仅对**本 org 组织树内的 vkey** 标注其规则
// （经 tenant_admin 读树拿 vkey 集）——天然不暴露他租户 vkey id。指向本 org 之外 vkey 的「孤儿规则」
// 不出现在本面（全局排错另议）。operator 门 + org 行级隔离;未配租户库 → 409。读不落审计（同组织树/预算读）。

/// 一条 per-VKey 限流规则（API 形态;**只读已配规则**,不含 Redis 实时滑窗用量）。
#[derive(Debug, Serialize)]
pub struct RateLimitRule {
    pub vkey_id: String,
    pub team_id: String,
    pub project_id: String,
    /// vkey 自身是否已停用（停用键的限额无实际意义,仅作展示上下文）。
    pub disabled: bool,
    /// RPM 上限;`null` = 不限（无规则,或规则未设此项）。
    pub rpm: Option<u64>,
    /// TPM 上限;`null` = 不限。
    pub tpm: Option<u64>,
    /// 是否有**显式**限流配置项（区分「显式配了但某指标无上限」vs「根本无规则」）。
    pub configured: bool,
}

/// `GET /admin/ratelimits/{org}` 出参：本租户各 vkey 的已配限流规则 + 限流子系统状态。
#[derive(Debug, Serialize)]
pub struct RateLimitsResponse {
    pub org_id: String,
    /// 限流闸是否启用（配了 FFLOCORE_REDIS_URL + FFLOCORE_RATE_LIMITS）。未启用时 rules 仍列出
    /// 本 org 各 vkey,但 `configured` 恒 false（无任何规则生效）。
    pub enabled: bool,
    /// 限流子系统健康文案（与 /readyz 同源）:`ok` / `degraded: redis unreachable` / `disabled`。
    pub status: String,
    pub count: usize,
    pub rules: Vec<RateLimitRule>,
}

/// 纯函数:把本 org 组织树内的 vkey 与已配限流 map 做 join,逐 vkey 标注其 RPM/TPM 规则。
/// 规则缺失 → rpm/tpm 为 `None`（不限）、`configured=false`。保序按树内 vkey 顺序。
pub(crate) fn build_rate_limit_rules(
    vkeys: &[fflocore_tenancy::model::VirtualKey],
    configured: &std::collections::HashMap<String, fflocore_metering::RateLimit>,
) -> Vec<RateLimitRule> {
    vkeys
        .iter()
        .map(|vk| {
            let rule = configured.get(&vk.id.0);
            RateLimitRule {
                vkey_id: vk.id.0.clone(),
                team_id: vk.team_id.0.clone(),
                project_id: vk.project_id.0.clone(),
                disabled: vk.disabled,
                rpm: rule.and_then(|r| r.rpm),
                tpm: rule.and_then(|r| r.tpm),
                configured: rule.is_some(),
            }
        })
        .collect()
}

/// `GET /admin/ratelimits/{org}`：读某租户 per-VKey 已配限流规则 + 限流子系统状态（operator tier 只读,
/// org 行级隔离,纯内存内省不触 Redis）。
pub async fn get_ratelimits(
    State(state): State<AppState>,
    Path(org): Path<String>,
) -> Result<Json<RateLimitsResponse>, AdminError> {
    let admin = state.tenant_admin().cloned().ok_or_else(|| {
        AdminError::with_status(
            StatusCode::CONFLICT,
            "网关未配置租户库（无 DATABASE_URL），无法列出限流规则。".to_string(),
        )
    })?;
    let tree = admin.tree(&OrgId::from(org.clone())).await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("组织树检索失败：{e}"))
    })?;
    let limiter = state.rate_limiter();
    let configured = limiter
        .as_ref()
        .map(|rl| rl.configured_limits())
        .unwrap_or_default();
    let rules = build_rate_limit_rules(&tree.vkeys, &configured);
    Ok(Json(RateLimitsResponse {
        org_id: org,
        enabled: limiter.is_some(),
        status: state.rate_limiter_status().to_string(),
        count: rules.len(),
        rules,
    }))
}

// ───────────────────── ADR 0018 Layer C' 自适应限速学习态（只读内省）─────────────────────
// 模型级自适应限速（从上游 429 反馈 AIMD 自学习每模型许可速率）是 **Redis 驱动、无 DB 表、平台级**
// （per-model 非 per-org，保护的是上游账号池）。故内省直接读限流闸的 Redis 学习态快照
// （[`AdaptiveRateGate::snapshot`]）。ReadCatalog 只读基线、无 org 参数（平台视图）、不落审计（配置元数据读）。

/// 一条 (凭证池 × 模型) 的自适应限速学习态（API 形态）。
#[derive(Debug, Serialize)]
pub struct AdaptiveModelRow {
    /// 凭证池标识：per-org BYOK 部署下 = org_id（各租户独立学习）；共享平台 key / 匿名 = `__shared__`。
    pub scope: String,
    pub model: String,
    /// 账号槽名（凭证轮换成员 slot）——per-key 学习态才有；`None` = 无轮换的模型级学习态。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slot: Option<String>,
    /// 当前学习到的许可速率（每分钟请求数）；越低 = 该 (池×模型[×槽]) 上游被限越紧。
    pub permit_rate: f64,
    /// 退避剩余秒数（0 = 当前不在退避窗）。
    pub backoff_remaining_secs: u64,
}

/// `GET /admin/adaptive-rate` 出参：自适应限速子系统状态 + 每模型学习态。
#[derive(Debug, Serialize)]
pub struct AdaptiveRateResponse {
    /// 是否启用（配了 FFLOCORE_ADAPTIVE_RATE_LIMIT + FFLOCORE_REDIS_URL）。
    pub enabled: bool,
    /// 子系统健康文案：`ok` / `degraded: redis unreachable` / `disabled`。
    pub status: String,
    pub count: usize,
    /// 已观测模型的学习态（按 model 名升序）。未启用 → 空。
    pub models: Vec<AdaptiveModelRow>,
}

/// `GET /admin/adaptive-rate`：读模型级自适应限速学习态（ADR 0018 Layer C'；ReadCatalog 只读运维内省，
/// 平台级、无 org、不落审计）。未配（disabled）→ `enabled=false` + 空列表。
pub async fn get_adaptive_rate(
    State(state): State<AppState>,
) -> Result<Json<AdaptiveRateResponse>, AdminError> {
    let gate = state.adaptive_rate_limiter();
    let models = match &gate {
        Some(g) => g
            .snapshot()
            .await
            .into_iter()
            .map(|s| AdaptiveModelRow {
                scope: s.scope,
                model: s.model,
                slot: s.slot,
                permit_rate: s.permit_rate,
                backoff_remaining_secs: s.backoff_remaining_secs,
            })
            .collect::<Vec<_>>(),
        None => Vec::new(),
    };
    Ok(Json(AdaptiveRateResponse {
        enabled: gate.is_some(),
        status: state.adaptive_rate_limiter_status().to_string(),
        count: models.len(),
        models,
    }))
}

/// `GET /admin/cache/exact` 出参：L0 全 prompt 精确指纹缓存子系统状态 + opt-in org 集（ADR 0019 D2）。
#[derive(Debug, Serialize)]
pub struct ExactCacheResponse {
    /// 是否启用（配了 FFLOCORE_EXACT_CACHE + FFLOCORE_REDIS_URL 且启动期 Redis 可达）。
    pub enabled: bool,
    /// 子系统健康文案：`ok` / `degraded: redis unreachable` / `disabled`。
    pub status: String,
    /// 缓存条目 TTL（秒）。未启用 → 0。
    pub ttl_secs: u64,
    /// opt-in 该缓存的 org_id 集（升序）。未启用 → 空。
    pub opted_in_orgs: Vec<String>,
    /// opt-in org 数。
    pub count: usize,
}

/// `GET /admin/cache/exact`：读 L0 精确指纹缓存子系统状态（ADR 0019 D2；ReadCatalog 只读运维内省，平台级、
/// 无 org、不落审计）。命中率走 Prometheus `fflocore_exact_cache_hits_total/misses_total`（基数低、无 org
/// label）。未配（disabled）→ `enabled=false` + 空列表。
pub async fn get_exact_cache(
    State(state): State<AppState>,
) -> Result<Json<ExactCacheResponse>, AdminError> {
    let cache = state.exact_cache();
    let (ttl_secs, opted_in_orgs) = match &cache {
        Some(c) => (c.ttl_secs(), c.opted_in_orgs()),
        None => (0, Vec::new()),
    };
    Ok(Json(ExactCacheResponse {
        enabled: cache.is_some(),
        status: state.exact_cache_status().to_string(),
        ttl_secs,
        count: opted_in_orgs.len(),
        opted_in_orgs,
    }))
}

/// `GET /admin/cache/prefix` 出参：L1 provider 前缀缓存编排状态 + opt-in org 集（ADR 0019 D3）。
#[derive(Debug, Serialize)]
pub struct PrefixCacheResponse {
    /// 是否启用（配了 `FFLOCORE_PREFIX_CACHE`）。无需 Redis——前缀缓存在 provider 侧。
    pub enabled: bool,
    /// opt-in 该编排的 org_id 集（升序）。未启用 → 空。
    pub opted_in_orgs: Vec<String>,
    /// opt-in org 数。
    pub count: usize,
}

/// `GET /admin/cache/prefix`：读 L1 provider 前缀缓存编排状态（ADR 0019 D3；ReadCatalog 只读运维内省，平台级、
/// 无 org、不落审计）。注入计数走 Prometheus `fflocore_cache_control_injected_total{site=system}`（anthropic
/// system-prompt-only）+ `fflocore_prompt_cache_key_injected_total`（openai）。未配（disabled）→ `enabled=false` + 空列表。
pub async fn get_prefix_cache(
    State(state): State<AppState>,
) -> Result<Json<PrefixCacheResponse>, AdminError> {
    let opted_in_orgs = state.prefix_cache_opted_in_orgs();
    Ok(Json(PrefixCacheResponse {
        enabled: state.prefix_cache_enabled(),
        count: opted_in_orgs.len(),
        opted_in_orgs,
    }))
}

/// `PUT /admin/ratelimits/{org}` 入参（阶段二）：设某 vkey 的 RPM/TPM 限额。**replace 语义**——提供的
/// rpm/tpm 即该 vkey 的新完整规则；两者皆 `null`/省略 → 移除该 vkey 的限额行（回落不限）。
#[derive(Debug, Deserialize)]
pub struct SetRateLimitRequest {
    /// 目标 vkey id（须属本 `{org}` 组织树，否则 404；防跨租户改他人限额）。
    pub vkey_id: String,
    /// 新 RPM 上限；`null`/省略 = 不限该指标。
    #[serde(default)]
    pub rpm: Option<u64>,
    /// 新 TPM 上限；`null`/省略 = 不限该指标。
    #[serde(default)]
    pub tpm: Option<u64>,
}

/// `PUT /admin/ratelimits/{org}`（Operate，org 行级隔离）：热改某 vkey 的 RPM/TPM 限额，无需重启。
/// 外科改写 `FFLOCORE_RATE_LIMITS` 文件 + `reload_rate_limits` 原子热换 + 强制审计 `ratelimit.config_change`。
/// 回最新规则集（前端免二次 GET）。
pub async fn put_rate_limit(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path(org): Path<String>,
    Json(req): Json<SetRateLimitRequest>,
) -> Result<Json<RateLimitsResponse>, AdminError> {
    let result = set_rate_limit_inner(&state, &org, &req).await;
    let audit_result = match &result {
        Ok(_) => AuditResult::Ok,
        Err(e) => AuditResult::Error(e.message.clone()),
    };
    // 审计记 org + vkey + 目标 RPM/TPM（限额值非敏感，记真值利 SOC2 追溯；失败路径未落盘/已回滚）。
    audit_admin_action(
        &state,
        "ratelimit.config_change",
        Some(format!(
            "org={} vkey={} rpm={:?} tpm={:?}",
            org.trim(),
            req.vkey_id.trim(),
            req.rpm,
            req.tpm
        )),
        audit_result,
        actor.as_str(),
    )
    .await;
    result.map(Json)
}

// ================= P3 密钥与租户：分层预算设值（operator tier）=================
//
// `POST /admin/tenants/{org}/budgets`：幂等 upsert 一条预算（org/team/project/vkey 四层）。operator 门 +
// org 行级隔离;货币串(amount/阈值)解析为 Decimal(禁 float)。坏 scope_level/window/货币 → 400;审计记到该组织名下。

/// 解析货币/占比串 → `Decimal`（非法 → 400）。
fn parse_decimal(field: &str, raw: &str) -> Result<Decimal, AdminError> {
    use std::str::FromStr;
    Decimal::from_str(raw.trim()).map_err(|e| {
        AdminError::with_status(StatusCode::BAD_REQUEST, format!("{field} 非法数值：{e}"))
    })
}

/// 解析可选货币串（`None`/空 → `None`）。
fn parse_decimal_opt(field: &str, raw: &Option<String>) -> Result<Option<Decimal>, AdminError> {
    match raw {
        None => Ok(None),
        Some(v) if v.trim().is_empty() => Ok(None),
        Some(v) => Ok(Some(parse_decimal(field, v)?)),
    }
}

/// 设置预算入参。
#[derive(Debug, Deserialize)]
pub struct SetBudgetRequest {
    /// 作用域层级：`org`|`team`|`project`|`virtual_key`。
    pub scope_level: String,
    /// 该层级目标 id（org 层 = org 自身）。
    pub scope_id: String,
    /// 预算上限（货币串,如 `"1000.00"`;须 ≥0）。
    pub amount: String,
    /// 软阈占比（0..1,告警）;省略=无。
    #[serde(default)]
    pub soft_threshold: Option<String>,
    /// 硬阈占比（0..1,402 阻断）;省略=缺省 1.0。
    #[serde(default)]
    pub hard_threshold: Option<String>,
    /// 重置窗口：`daily`|`monthly`|`none`（省略=`none`,全历史累计）。
    #[serde(default)]
    pub reset_window: Option<String>,
}

/// `POST /admin/tenants/{org}/budgets` 出参。
#[derive(Debug, Serialize)]
pub struct SetBudgetResponse {
    pub id: String,
    pub scope_level: String,
    pub scope_id: String,
    pub note: String,
}

/// `POST /admin/tenants/{org}/budgets`：幂等 upsert 一条分层预算（operator tier;审计 `budget.set` 记到该组织名下）。
pub async fn set_budget(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path(org): Path<String>,
    Json(req): Json<SetBudgetRequest>,
) -> Result<Json<SetBudgetResponse>, AdminError> {
    require_non_empty("scope_id", &req.scope_id)?;
    let scope = BudgetScope::from_db_str(&req.scope_level).ok_or_else(|| {
        AdminError::with_status(
            StatusCode::BAD_REQUEST,
            format!(
                "非法 scope_level {:?}（须 org|team|project|virtual_key）",
                req.scope_level
            ),
        )
    })?;
    let window = match req.reset_window.as_deref() {
        None | Some("none") => ResetWindow::None,
        Some("daily") => ResetWindow::Daily,
        Some("monthly") => ResetWindow::Monthly,
        Some(other) => {
            return Err(AdminError::with_status(
                StatusCode::BAD_REQUEST,
                format!("非法 reset_window {other:?}（须 daily|monthly|none）"),
            ));
        }
    };
    let amount = parse_decimal("amount", &req.amount)?;
    if amount.is_sign_negative() {
        return Err(AdminError::with_status(
            StatusCode::BAD_REQUEST,
            "amount 不得为负。".to_string(),
        ));
    }
    let soft = parse_decimal_opt("soft_threshold", &req.soft_threshold)?;
    let hard = parse_decimal_opt("hard_threshold", &req.hard_threshold)?;
    // codex 复核 P1：阈值是 amount 的占比,**负阈值会令硬限=amount×阈值<0 → 该 scope 所有流量瞬间 402
    // 全阻**(运维一个笔误即 DoS 租户)。负值无意义,设值前拒掉(>1 仍允许,留宽限,见 Budget 模型)。
    if soft.is_some_and(|v| v.is_sign_negative()) || hard.is_some_and(|v| v.is_sign_negative()) {
        return Err(AdminError::with_status(
            StatusCode::BAD_REQUEST,
            "软/硬阈占比不得为负（负阈值会令该 scope 全部流量即刻被预算阻断）。".to_string(),
        ));
    }
    // codex 复核 P2：org 级预算的 scope_id 必须等于 path org——否则执行查询按 `scope_id = org_id` 选不到,
    // 会存下一条读侧可见却**永不生效**的预算(静默失效)。其余层级的 scope_id 由调用方自指(EXISTS 不在
    // 此校验,执行期按层级列匹配)。
    let scope_id = req.scope_id.trim();
    if scope == BudgetScope::Org && scope_id != org {
        return Err(AdminError::with_status(
            StatusCode::BAD_REQUEST,
            format!("org 级预算的 scope_id 须等于租户 {org}（否则永不生效）。"),
        ));
    }

    let admin = require_tenant_admin(&state)?;
    let result = admin
        .set_budget(
            &OrgId::from(org.clone()),
            scope,
            scope_id,
            amount,
            soft,
            hard,
            window,
        )
        .await;
    // 预算 upsert（OrgScope seed 方法不自审计）→ 本面记到该组织名下（org_id=Some,同 org.create）。
    let audit_result = match &result {
        Ok(_) => AuditResult::Ok,
        Err(e) => AuditResult::Error(e.to_string()),
    };
    audit_org_action(
        &state,
        &org,
        "budget.set",
        Some(format!("org={org} {}={scope_id}", req.scope_level)),
        audit_result,
        actor.as_str(),
    )
    .await;
    let id = result.map_err(|e| map_tenant_write_err("设置预算", e))?;
    // D1（F25）后续：预算写入侧同步预算闸存在性缓存槽位——新增/更新即置 `true`，使随后即便撞 PG 读故障
    // 也据最新态 fail-closed（不必等下一次成功读；收紧陈旧窗，见 `BudgetGate::note_budget_write`）。
    if let Some(gate) = state.budget_gate() {
        gate.note_budget_write(scope.as_db_str(), scope_id, true);
    }
    Ok(Json(SetBudgetResponse {
        id,
        scope_level: req.scope_level,
        scope_id: req.scope_id,
        note: "已设置/更新预算（幂等 upsert）。读侧 GET /admin/budgets/{org} 可见。".to_string(),
    }))
}

/// `DELETE /admin/tenants/{org}/budgets/{id}` 出参。
#[derive(Debug, Serialize)]
pub struct DeleteBudgetResponse {
    pub id: String,
    pub deleted: bool,
    pub note: String,
}

/// `DELETE /admin/tenants/{org}/budgets/{id}`：删除一条分层预算（operator tier；审计 `budget.delete` 记到该
/// 组织名下）。`id` = `GET /admin/budgets/{org}` 列出的 budget id（`{org}:{scope}:{scope_id}` 派生串，含 org
/// 前缀 + 库层 `org_id = path org` 双重隔离）。不存在 / 不属本租户 → 404（语义清晰，便于前端区分"已无此预算"）。
pub async fn delete_budget(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path((org, id)): Path<(String, String)>,
) -> Result<Json<DeleteBudgetResponse>, AdminError> {
    require_non_empty("id", &id)?;
    let admin = require_tenant_admin(&state)?;
    let result = admin.delete_budget(&OrgId::from(org.clone()), &id).await;
    // 审计落该组织名下（同 budget.set）；命中删除=Ok，删不到（404）也记为 Error 以反映无操作发生。
    let audit_result = match &result {
        Ok(true) => AuditResult::Ok,
        Ok(false) => AuditResult::Error("not found".to_string()),
        Err(e) => AuditResult::Error(e.to_string()),
    };
    audit_org_action(
        &state,
        &org,
        "budget.delete",
        Some(format!("org={org} id={id}")),
        audit_result,
        actor.as_str(),
    )
    .await;
    let deleted = result.map_err(|e| map_tenant_write_err("删除预算", e))?;
    if !deleted {
        return Err(AdminError::with_status(
            StatusCode::NOT_FOUND,
            format!("预算 {id} 不存在（或不属本租户）。"),
        ));
    }
    // D1（F25）后续：预算写入侧同步存在性缓存——删除即置该 scope 槽位 `false`，使随后即便撞 PG 读故障
    // 也 fail-open（不再据陈旧 `true` 误 fail-closed 503）。id = `{org}:{scope_level}:{scope_id}`，剥 org 前缀
    // 后 `split_once(':')` 取 (scope_level, scope_id)（scope_level 无 ':'，scope_id 含 ':' 也能取全）。
    if let Some(gate) = state.budget_gate()
        && let Some(rest) = id.strip_prefix(&format!("{org}:"))
        && let Some((scope_level, scope_id)) = rest.split_once(':')
    {
        gate.note_budget_write(scope_level, scope_id, false);
    }
    Ok(Json(DeleteBudgetResponse {
        id,
        deleted,
        note: "已删除预算。".to_string(),
    }))
}
