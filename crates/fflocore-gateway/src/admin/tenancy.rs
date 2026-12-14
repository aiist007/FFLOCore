//! `admin::tenancy` —— 从 admin.rs 按域拆出（纯移动，无逻辑变更）。
use super::*;

pub(crate) async fn delete_models_batch_inner(
    state: &AppState,
    aliases: &[String],
) -> Result<DeleteBatchResponse, AdminError> {
    let _cfg_guard = CONFIG_WRITE_LOCK.lock().await;
    delete_models_batch_locked(state, aliases).await
}

/// 删凭证级联专用（**调用方须已持 `CONFIG_WRITE_LOCK`**）：把引用 `slot` 的 provider 从各模型摘掉，
/// 摘完无路可走的模型才整个删 → 原子写 → 热重载，**重载失败自动回滚**。
///
/// 与直接批量删整模型的区别正是这次回归的修复点：多路模型（如同时挂商汤/nvidia/中转的
/// deepseek-v4-flash）删掉其中一把 key，只该少一条 failover 路、模型本身要活着。
pub(crate) async fn trim_slot_providers_locked(
    state: &AppState,
    slot: &str,
) -> Result<RemoveProviderOutcome, AdminError> {
    let Some(path) = state.tz_config_path().map(|p| p.to_path_buf()) else {
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "网关未配置 FFLOCORE_TZ_CONFIG,无活配置文件可改。".to_string(),
        ));
    };
    let original = tokio::fs::read_to_string(&path).await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("读取活配置失败: {e}"))
    })?;

    let (updated, outcome) =
        remove_slot_providers_from_config(&original, slot).map_err(|e| match e {
            RemoveProviderError::Corrupt(m) => AdminError::with_status(
                StatusCode::BAD_GATEWAY,
                format!("现有活配置解析失败,拒绝改动: {m}"),
            ),
            // 引用检查与本次摘除之间无人改配置时不会走到（调用方已确认有引用）；兜底映射。
            RemoveProviderError::NotFound => AdminError::with_status(
                StatusCode::NOT_FOUND,
                format!("活配置中无任何 provider 引用凭证槽 `{slot}`,未做改动。"),
            ),
            // 槽维摘除不传 only_alias，结构上产不出这个变体；兜底 fail-closed（不写盘）。
            RemoveProviderError::WouldEmptyModel(a) => AdminError::with_status(
                StatusCode::CONFLICT,
                format!("摘除凭证槽 `{slot}` 会清空模型「{a}」,未做改动。"),
            ),
        })?;

    atomic_write_config(&path, &updated).await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("写入活配置失败: {e}"))
    })?;

    match state.reload().await {
        Ok(_) => Ok(outcome),
        Err(e) => {
            if let Err(rollback_err) = atomic_write_config(&path, &original).await {
                return Err(AdminError::with_status(
                    StatusCode::BAD_GATEWAY,
                    format!("重载失败({e});且回滚活配置失败({rollback_err})——请手动核对配置文件。"),
                ));
            }
            Err(AdminError::with_status(
                StatusCode::BAD_GATEWAY,
                format!("摘除后重建内核失败,已回滚活配置(旧内核仍在服务): {e}"),
            ))
        }
    }
}

/// [`delete_models_batch_inner`] 的**已持锁**变体：调用方须自己拿着 `CONFIG_WRITE_LOCK`
/// （`CONFIG_WRITE_LOCK` 不可重入，持锁再调 `_inner` 会死锁）。
/// 为删凭证的级联而拆：那里必须在**同一把锁下**先扫「谁引用这个槽」再删这批模型，否则扫完到删之间
/// 有人新增引用该槽的模型 → 它不在删除名单里、却在下一步 reload 后带着即将被删的 key 上线 → 502。
pub(crate) async fn delete_models_batch_locked(
    state: &AppState,
    aliases: &[String],
) -> Result<DeleteBatchResponse, AdminError> {
    if aliases.is_empty() {
        return Err(AdminError::with_status(
            StatusCode::BAD_REQUEST,
            "未指定要删除的模型别名。".to_string(),
        ));
    }
    let Some(path) = state.tz_config_path().map(|p| p.to_path_buf()) else {
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "网关未配置 FFLOCORE_TZ_CONFIG,无活配置文件可改。".to_string(),
        ));
    };

    let original = tokio::fs::read_to_string(&path).await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("读取活配置失败: {e}"))
    })?;

    let (updated, removed, not_found) =
        remove_models_from_config(&original, aliases).map_err(|e| match e {
            RemoveModelError::Corrupt(m) => AdminError::with_status(
                StatusCode::BAD_GATEWAY,
                format!("现有活配置解析失败,拒绝改动: {m}"),
            ),
            // 批量路径不产 NotFound（缺失走 not_found 列表）；兜底映射。
            RemoveModelError::NotFound => {
                AdminError::with_status(StatusCode::NOT_FOUND, "模型不存在。".to_string())
            }
        })?;

    if removed.is_empty() {
        return Err(AdminError::with_status(
            StatusCode::NOT_FOUND,
            format!(
                "指定别名均不在活配置,未做任何改动: {}",
                not_found.join(", ")
            ),
        ));
    }

    atomic_write_config(&path, &updated).await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("写入活配置失败: {e}"))
    })?;

    match state.reload().await {
        Ok(kernel_status) => Ok(DeleteBatchResponse {
            removed,
            not_found,
            kernel_status,
            note: "已批量移除并热重载生效。".to_string(),
        }),
        Err(e) => {
            if let Err(rollback_err) = atomic_write_config(&path, &original).await {
                return Err(AdminError::with_status(
                    StatusCode::BAD_GATEWAY,
                    format!("重载失败({e});且回滚活配置失败({rollback_err})——请手动核对配置文件。"),
                ));
            }
            Err(AdminError::with_status(
                StatusCode::BAD_GATEWAY,
                format!("移除后重建内核失败,已回滚活配置(旧内核仍在服务): {e}"),
            ))
        }
    }
}

// `GET /admin/orgs`：列全部企业租户 id/name（auditor tier 只读）。供控制台用量页**多选组织**。
// 未配租户库（无 DATABASE_URL）→ 409。仅 id/name/created_at，**不含任何租户用量数据/密钥**（低敏，
// 与用量读侧同 auditor 档：要选哪个租户的用量,先得能列出有哪些租户）。

/// `GET /admin/orgs` 出参。
#[derive(Debug, Serialize)]
pub struct OrgsResponse {
    pub count: usize,
    pub orgs: Vec<TenantOrgInfo>,
}

/// `GET /admin/orgs`：列全部企业租户（auditor tier 只读）。
pub async fn get_orgs(State(state): State<AppState>) -> Result<Json<OrgsResponse>, AdminError> {
    let admin = state.tenant_admin().cloned().ok_or_else(|| {
        AdminError::with_status(
            StatusCode::CONFLICT,
            "网关未配置租户库（无 DATABASE_URL），无组织可列。".to_string(),
        )
    })?;
    let orgs = admin.list_orgs().await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("组织列表检索失败：{e}"))
    })?;
    let orgs: Vec<TenantOrgInfo> = orgs
        .into_iter()
        .map(|o| TenantOrgInfo {
            id: o.id.0,
            name: o.name,
            created_at: o.created_at.to_rfc3339(),
        })
        .collect();
    Ok(Json(OrgsResponse {
        count: orgs.len(),
        orgs,
    }))
}

// ================= P3 密钥与租户：组织树只读（operator tier）=================
//
// `GET /admin/tenants/{org}`：读某租户的组织树（Org→Team→Project→VirtualKey）。经 operator 门
// （密钥/租户属治理面,PRD §2 operator+;auditor 不可见）+ tenancy 行级隔离（`OrgScope`）。**绝不出
// `key_hash`**（VirtualKey 只回 id/层级/白名单/启停/时刻）。未配库 → 409。读不落审计（同 list_audit）。
// 按 D2「读侧先于写侧」:本端点只读;租户 CRUD 写（建租户/vkey 一次性明文）留后续切片。

/// 租户根信息（API 形态，映射自 tenancy `Organization`）。
#[derive(Debug, Serialize)]
pub struct TenantOrgInfo {
    pub id: String,
    pub name: String,
    pub created_at: String,
}

/// 部门（API 形态，映射自 `Team`）。
#[derive(Debug, Serialize)]
pub struct TeamInfo {
    pub id: String,
    pub name: String,
    pub created_at: String,
}

/// 岗位/应用（API 形态，映射自 `Project`；`team_id` 表归属）。
#[derive(Debug, Serialize)]
pub struct ProjectInfo {
    pub id: String,
    pub team_id: String,
    pub name: String,
    pub created_at: String,
}

/// 虚拟 Key（API 形态，映射自 `VirtualKey`）——**绝不含 `key_hash`**（仅治理元数据）。
#[derive(Debug, Serialize)]
pub struct VirtualKeyInfo {
    pub id: String,
    pub team_id: String,
    pub project_id: String,
    /// 模型白名单（空集语义由鉴权定）。
    pub allowed_models: Vec<String>,
    /// 人类可读名称/备注（如使用人/用途）；纯展示，空串 = 未命名。
    pub label: String,
    pub disabled: bool,
    pub created_at: String,
}

/// `GET /admin/tenants/{org}` 出参：组织树（org + 三层子结构）。
#[derive(Debug, Serialize)]
pub struct TenantTreeResponse {
    pub org_id: String,
    /// 租户根（`None` = 该 org 不存在；仍可能列出历史子行,隔离读不臆造）。
    pub org: Option<TenantOrgInfo>,
    pub teams: Vec<TeamInfo>,
    pub projects: Vec<ProjectInfo>,
    pub vkeys: Vec<VirtualKeyInfo>,
}

/// `GET /admin/tenants/{org}`：读某租户组织树（operator tier 只读，org 行级隔离，无 `key_hash`）。
pub async fn get_tenant_tree(
    State(state): State<AppState>,
    Path(org): Path<String>,
) -> Result<Json<TenantTreeResponse>, AdminError> {
    let admin = state.tenant_admin().cloned().ok_or_else(|| {
        AdminError::with_status(
            StatusCode::CONFLICT,
            "网关未配置租户库（无 DATABASE_URL），无组织树可读。".to_string(),
        )
    })?;
    let tree = admin.tree(&OrgId::from(org.clone())).await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("组织树检索失败：{e}"))
    })?;
    Ok(Json(TenantTreeResponse {
        org_id: org,
        org: tree.org.map(|o| TenantOrgInfo {
            id: o.id.0,
            name: o.name,
            created_at: o.created_at.to_rfc3339(),
        }),
        teams: tree
            .teams
            .into_iter()
            .map(|t| TeamInfo {
                id: t.id.0,
                name: t.name,
                created_at: t.created_at.to_rfc3339(),
            })
            .collect(),
        projects: tree
            .projects
            .into_iter()
            .map(|p| ProjectInfo {
                id: p.id.0,
                team_id: p.team_id.0,
                name: p.name,
                created_at: p.created_at.to_rfc3339(),
            })
            .collect(),
        vkeys: tree
            .vkeys
            .into_iter()
            .map(|v| VirtualKeyInfo {
                id: v.id.0,
                team_id: v.team_id.0,
                project_id: v.project_id.0,
                allowed_models: v.allowed_models,
                label: v.label,
                disabled: v.disabled,
                created_at: v.created_at.to_rfc3339(),
                // key_hash 故意不出帧（仅存 hash、绝不暴露）。
            })
            .collect(),
    }))
}

/// 限流热改核心：未配租户库 409 → 限流闸未启用 409 → vkey 空 400 / 不属本 org 404（org 隔离，**先于**任何
/// 文件 IO，防跨租户改他人限额且不泄露他租户 vkey id）→ 未配可写文件 409 → 读原文外科改 `[[rate_limit]]` 行 +
/// `atomic_write_config`（502）→ `reload_rate_limits` 原子热换（失败回滚文件 502）。回最新规则集。
pub(crate) async fn set_rate_limit_inner(
    state: &AppState,
    org: &str,
    req: &SetRateLimitRequest,
) -> Result<RateLimitsResponse, AdminError> {
    let _cfg_guard = CONFIG_WRITE_LOCK.lock().await;
    // 1. 租户库（org 树检索前提；与 GET 同口径）。
    let admin = state.tenant_admin().cloned().ok_or_else(|| {
        AdminError::with_status(
            StatusCode::CONFLICT,
            "网关未配置租户库（无 DATABASE_URL），无法设置限流规则。".to_string(),
        )
    })?;
    // 2. 限流子系统须启用（配了 FFLOCORE_REDIS_URL + FFLOCORE_RATE_LIMITS）才有可热换的闸。
    let Some(limiter) = state.rate_limiter() else {
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "限流子系统未启用（需配 FFLOCORE_REDIS_URL + FFLOCORE_RATE_LIMITS），无可写规则。"
                .to_string(),
        ));
    };
    // 3. org 隔离：vkey 须属本组织树（**先于文件 IO**——跨租户/不存在的 vkey 一律 404，不泄露他租户 id，
    //    也不让租户 Owner 经 org 谓词改他人限额；F45 同款守卫）。
    let vkey = req.vkey_id.trim();
    if vkey.is_empty() {
        return Err(AdminError::with_status(
            StatusCode::BAD_REQUEST,
            "vkey_id 不能为空。".to_string(),
        ));
    }
    // 上限校验：TOML 整数以 i64 承载，超 i64::MAX 的 u64 写盘会变号成非法 TOML（虽 reload 会拒载回滚、
    // fail-safe 仍成立，但属「先写坏再回滚」）→ 早拒 400，绝不写出垃圾。realistic RPM/TPM 远不及此。
    const MAX_LIMIT: u64 = i64::MAX as u64;
    if req.rpm.is_some_and(|v| v > MAX_LIMIT) || req.tpm.is_some_and(|v| v > MAX_LIMIT) {
        return Err(AdminError::with_status(
            StatusCode::BAD_REQUEST,
            format!("rpm/tpm 超出上限（须 ≤ {MAX_LIMIT}）。"),
        ));
    }
    let tree = admin
        .tree(&OrgId::from(org.to_string()))
        .await
        .map_err(|e| {
            AdminError::with_status(StatusCode::BAD_GATEWAY, format!("组织树检索失败：{e}"))
        })?;
    if !tree.vkeys.iter().any(|vk| vk.id.0 == vkey) {
        return Err(AdminError::with_status(
            StatusCode::NOT_FOUND,
            "该 vkey 不属于本组织（或不存在）。".to_string(),
        ));
    }
    // 4. 可写文件路径（限流启用即必配此 env；与 reload_rate_limits 同源）。
    let Some(path) = std::env::var("FFLOCORE_RATE_LIMITS")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(std::path::PathBuf::from)
    else {
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "网关未配置 FFLOCORE_RATE_LIMITS，无可写限流文件。".to_string(),
        ));
    };
    // 5. 读原文（限流启用 → 文件应在；读失败 502）→ 外科改 → 原子写。
    let original = tokio::fs::read_to_string(&path).await.map_err(|e| {
        AdminError::with_status(
            StatusCode::BAD_GATEWAY,
            format!("读取限流配置文件失败: {e}"),
        )
    })?;
    let updated = set_rate_limit_in_toml(&original, vkey, req.rpm, req.tpm).map_err(|m| {
        AdminError::with_status(
            StatusCode::BAD_GATEWAY,
            format!("现有限流配置文件解析失败,拒绝改动: {m}"),
        )
    })?;
    atomic_write_config(&path, &updated).await.map_err(|e| {
        AdminError::with_status(
            StatusCode::BAD_GATEWAY,
            format!("写入限流配置文件失败: {e}"),
        )
    })?;
    // 6. 热重载；失败则**回滚文件**到改前内容（绝不让磁盘新≠运行时旧，对齐 router 写路径回滚范式）。
    if let Err(m) = state.reload_rate_limits() {
        // 回滚也失败 → 磁盘(新)≠运行时(旧)分叉，须人工介入：error 日志 + 如实文案（不谎称已回滚）。
        let detail = match atomic_write_config(&path, &original).await {
            Ok(()) => format!("限流配置热重载失败，已回滚文件: {m}"),
            Err(re) => {
                tracing::error!(
                    reload_error = %m, rollback_error = %re, path = %path.display(),
                    "限流配置热重载失败且回滚文件失败：磁盘与运行时已分叉，须人工核对 FFLOCORE_RATE_LIMITS"
                );
                format!(
                    "限流配置热重载失败({m})，且回滚文件也失败({re})：磁盘与运行时可能不一致，请人工核对"
                )
            }
        };
        return Err(AdminError::with_status(StatusCode::BAD_GATEWAY, detail));
    }
    // 7. 回最新规则集（复用 GET 的 join：本 org 树 vkey × 热换后的规则 map）。
    let configured = limiter.configured_limits();
    let rules = build_rate_limit_rules(&tree.vkeys, &configured);
    Ok(RateLimitsResponse {
        org_id: org.to_string(),
        enabled: true,
        status: state.rate_limiter_status().to_string(),
        count: rules.len(),
        rules,
    })
}

/// 在限流配置 TOML（`[[rate_limit]]` 数组表）里设某 vkey 的 `rpm`/`tpm`（**replace 语义**）：rpm/tpm 任一
/// `Some`→设该值、`None`→删该键（不限该指标）；两者皆 `None`→移除整行（该 vkey 回落不限，幂等）。无该 vkey
/// 行且有值 → 追加。**规范化为单行**：手工编辑/历史播种产生的同 vkey 重复行一并清理（改首行、删其余），消除
/// 「写侧改首个匹配行、reload 侧 `HashMap` 取末行」的歧义（grok review P2）。`toml_edit` 保留注释/格式。
/// 仅解析失败 → `Err`（502）。
pub(crate) fn set_rate_limit_in_toml(
    original: &str,
    vkey_id: &str,
    rpm: Option<u64>,
    tpm: Option<u64>,
) -> Result<String, String> {
    let mut doc: toml_edit::DocumentMut = original
        .parse()
        .map_err(|e: toml_edit::TomlError| e.to_string())?;
    let rows = doc
        .entry("rate_limit")
        .or_insert_with(|| toml_edit::Item::ArrayOfTables(toml_edit::ArrayOfTables::new()))
        .as_array_of_tables_mut()
        .ok_or_else(|| "rate_limit 不是数组表".to_string())?;
    // 所有匹配该 vkey 的行索引（容忍历史/手工编辑的重复行）。
    let matches: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, t)| t.get("virtual_key_id").and_then(|v| v.as_str()) == Some(vkey_id))
        .map(|(i, _)| i)
        .collect();
    // 两者皆不限 → 移除全部匹配行（回落不限，幂等）。从后往前删避免索引漂移。
    if rpm.is_none() && tpm.is_none() {
        for &i in matches.iter().rev() {
            rows.remove(i);
        }
        return Ok(doc.to_string());
    }
    match matches.first() {
        Some(&first) => {
            // 先删其余重复行（高索引先删、不影响 first），再改首行 → 规范化为单行。
            for &i in matches.iter().skip(1).rev() {
                rows.remove(i);
            }
            let row = rows.get_mut(first).expect("首个匹配行存在");
            apply_rate_limit_field(row, "rpm", rpm);
            apply_rate_limit_field(row, "tpm", tpm);
        }
        None => {
            let mut row = toml_edit::Table::new();
            row["virtual_key_id"] = toml_edit::value(vkey_id);
            apply_rate_limit_field(&mut row, "rpm", rpm);
            apply_rate_limit_field(&mut row, "tpm", tpm);
            rows.push(row);
        }
    }
    Ok(doc.to_string())
}

/// 设/删限流行里一个 u64 指标：`Some(v)`→设（TOML 整数以 i64 承载，realistic RPM/TPM 远不溢出，且配置侧
/// 本就经 TOML i64 解析进 u64，回写无损）；`None`→删该键（该指标不限）。
fn apply_rate_limit_field(row: &mut toml_edit::Table, key: &str, val: Option<u64>) {
    match val {
        Some(v) => row[key] = toml_edit::value(v as i64),
        None => {
            row.remove(key);
        }
    }
}

// ================= P3 密钥与租户：租户结构 CRUD 写侧（operator tier）=================
//
// `POST /admin/tenants`（建 org）· `POST /admin/tenants/{org}/teams`（建部门）·
// `POST /admin/tenants/{org}/teams/{team}/projects`（建项目）。operator 门 + org 行级隔离收口
// （OrgScope:`org_id` 取自作用域、`team` 同租户 `EXISTS` 守）。team/project 的审计在 tenancy **同事务**
// 落（org-scoped,actor=`<admin_actor>:<role>`）;org 创建为根级（store 不在事务内审计），审计由本面落到
// **新组织名下**（org_id=Some,见 `create_org`），使组织审计页可见自身创建。
// 冲突（重复 id / 越权层级）→ 409;其余库错 → 502（不泄露底层细节）。

/// 取租户写侧句柄;未配库 → 409。
pub(crate) fn require_tenant_admin(
    state: &AppState,
) -> Result<std::sync::Arc<dyn crate::tenant_admin::TenantAdmin>, AdminError> {
    state.tenant_admin().cloned().ok_or_else(|| {
        AdminError::with_status(
            StatusCode::CONFLICT,
            "网关未配置租户库（无 DATABASE_URL），无法管理租户。".to_string(),
        )
    })
}

/// tenancy 写错误 → AdminError：
/// - 预算层级和约束违反 → 422（语义校验失败，消息直接回显）
/// - 冲突（重复 id / 越权层级）→ 409
/// - 其余库错 → 502（通用文案，不泄露细节）
pub(crate) fn map_tenant_write_err(action: &str, e: fflocore_tenancy::TenancyError) -> AdminError {
    if e.is_budget_constraint() {
        AdminError::with_status(StatusCode::UNPROCESSABLE_ENTITY, format!("{e}"))
    } else if e.is_conflict() {
        AdminError::with_status(
            StatusCode::CONFLICT,
            format!("{action}冲突：id 可能已存在,或层级不属本租户。"),
        )
    } else {
        tracing::warn!(error = %e, action, "租户写入失败");
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("{action}失败（已记录）。"))
    }
}

/// 审计 R12/F24：留存后端错误 → 客户端**静态分类消息**（不回显 `RetentionError` Display——ClickHouse
/// 变体由原始 `DB::Exception` HTTP 响应体逐字构造，含表结构 / 库名 / CH 版本 / SQL 片段，会泄给 auditor
/// 用于后端指纹识别）。完整 `e`（不含凭证）走 `tracing::error!` 供运维排障；客户端只见安全消息。
/// 镜像 [`map_tenant_write_err`] 的脱敏范式。
pub(crate) fn map_retention_err<E: std::fmt::Display>(action: &str, e: E) -> AdminError {
    tracing::error!(error = %e, action, "留存后端操作失败");
    AdminError::with_status(
        StatusCode::BAD_GATEWAY,
        format!("{action}（已留痕，详情见服务端日志）。"),
    )
}

/// 审计 R10/F31：SSRF 守卫拒绝原因 → AdminError（base_url 不安全 → 400/403）。错误消息不回显 url。
pub(crate) fn map_probe_target_err(e: fflocore_discovery::ProbeTargetError) -> AdminError {
    use fflocore_discovery::ProbeTargetError as P;
    let (code, msg) = match e {
        P::BadUrl => (StatusCode::BAD_REQUEST, "base_url 非法 URL。"),
        P::BadScheme => (StatusCode::BAD_REQUEST, "base_url 仅支持 http/https。"),
        P::Unresolvable => (StatusCode::BAD_REQUEST, "base_url 主机无法解析。"),
        P::Blocked => (
            StatusCode::FORBIDDEN,
            "base_url 指向私网 / 链路本地 / 云元数据地址，已拒绝（SSRF 防护）。",
        ),
    };
    AdminError::with_status(code, msg.to_string())
}

/// 校验 id/name 非空（去空白后）;空 → 400。
pub(crate) fn require_non_empty(field: &str, value: &str) -> Result<(), AdminError> {
    if value.trim().is_empty() {
        return Err(AdminError::with_status(
            StatusCode::BAD_REQUEST,
            format!("{field}不得为空。"),
        ));
    }
    Ok(())
}

/// 建 org 入参。
#[derive(Debug, Deserialize)]
pub struct CreateOrgRequest {
    /// 租户根 id（slug；唯一）。
    pub id: String,
    pub name: String,
}

/// 建 team / project 入参（id 在租户内唯一）。
#[derive(Debug, Deserialize)]
pub struct CreateChildRequest {
    pub id: String,
    pub name: String,
}

/// `POST /admin/tenants`：建租户根（operator tier;审计 `org.create` 记到新组织名下,org 审计页可见）。
pub async fn create_org(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Json(req): Json<CreateOrgRequest>,
) -> Result<(StatusCode, Json<TenantOrgInfo>), AdminError> {
    require_non_empty("组织 id", &req.id)?;
    require_non_empty("组织名", &req.name)?;
    // 审计 2026-09-23 F-09（根因修复）：org slug 是跨系统标识——留存/生成产物 S3 key 的 `{org}/`
    // 前缀段（gdpr.rs / genmedia.rs 按字符集白名单净化与校验）、L0 精确缓存键段、路由策略哨兵
    // `default`/`__global__` 都拿它当路径段用。此前无字符集约束：畸形 slug（含 `.` `/` `:` `*` 等）
    // 一路写进 PG 后，擦除/取回/清扫各面按各自白名单处理 → 语义漂移面。创建时一次收紧（与
    // is_safe_path_segment 同判据），存量畸形 org 不受影响（仅新建入口执法）。
    let id = req.id.trim();
    if !crate::ingress::is_safe_path_segment(id) {
        return Err(AdminError::with_status(
            StatusCode::BAD_REQUEST,
            format!(
                "组织 id 只允许 [A-Za-z0-9_-]（收到含其它字符的 id，长度 {}）。\
                 该 id 用作 S3 前缀/缓存键/路由哨兵段，非法字符会造成擦除与取回面语义漂移。",
                id.chars().count()
            ),
        ));
    }
    let admin = require_tenant_admin(&state)?;
    let result = admin.create_org(id, req.name.trim()).await;
    // 根级写:store 不在事务内落审计（org create/rename 仅 UPDATE/INSERT organization 行）。
    // 记到**新组织名下**（org_id=Some），使该组织审计页能看到自身的创建事件——0005 迁移已去
    // audit_log→organization 的 FK（trail 须长于 org 生命周期），故记录先于实体提交亦无约束风险。
    let audit_result = match &result {
        Ok(_) => AuditResult::Ok,
        Err(e) => AuditResult::Error(e.to_string()),
    };
    audit_org_action(
        &state,
        req.id.trim(),
        "org.create",
        Some(format!("org={}", req.id.trim())),
        audit_result,
        actor.as_str(),
    )
    .await;
    let org = result.map_err(|e| map_tenant_write_err("建组织", e))?;
    Ok((
        StatusCode::CREATED,
        Json(TenantOrgInfo {
            id: org.id.0,
            name: org.name,
            created_at: org.created_at.to_rfc3339(),
        }),
    ))
}

/// `POST /admin/tenants/{org}/teams`：建部门（operator tier;审计在 tenancy 同事务落）。
pub async fn create_team(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path(org): Path<String>,
    Json(req): Json<CreateChildRequest>,
) -> Result<(StatusCode, Json<TeamInfo>), AdminError> {
    require_non_empty("部门 id", &req.id)?;
    require_non_empty("部门名", &req.name)?;
    let admin = require_tenant_admin(&state)?;
    let actor = actor.as_str().to_string();
    let team = admin
        .create_team(&OrgId::from(org), req.id.trim(), req.name.trim(), &actor)
        .await
        .map_err(|e| map_tenant_write_err("建部门", e))?;
    Ok((
        StatusCode::CREATED,
        Json(TeamInfo {
            id: team.id.0,
            name: team.name,
            created_at: team.created_at.to_rfc3339(),
        }),
    ))
}

/// `POST /admin/tenants/{org}/teams/{team}/projects`：建项目（operator tier;`team` 同租户 EXISTS 守）。
pub async fn create_project(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path((org, team)): Path<(String, String)>,
    Json(req): Json<CreateChildRequest>,
) -> Result<(StatusCode, Json<ProjectInfo>), AdminError> {
    require_non_empty("项目 id", &req.id)?;
    require_non_empty("项目名", &req.name)?;
    let admin = require_tenant_admin(&state)?;
    let actor = actor.as_str().to_string();
    let project = admin
        .create_project(
            &OrgId::from(org),
            req.id.trim(),
            &team,
            req.name.trim(),
            &actor,
        )
        .await
        .map_err(|e| map_tenant_write_err("建项目", e))?;
    Ok((
        StatusCode::CREATED,
        Json(ProjectInfo {
            id: project.id.0,
            team_id: project.team_id.0,
            name: project.name,
            created_at: project.created_at.to_rfc3339(),
        }),
    ))
}

// ================= P3 密钥与租户：改名（operator tier）=================
//
// name 是展示字段可改;id（slug）是主键/账本归因键**不可改**——填错只能删了重建。
// org 为根级写,审计由本面记到该组织名下（`org.rename`,同 create_org 口径,org 审计页可见）;
// team/project 审计在 tenancy 同事务落（`team.rename`/`project.rename`）。

/// 改名入参（只有展示名;id 走 path）。
#[derive(Debug, Deserialize)]
pub struct RenameRequest {
    pub name: String,
}

/// team/project 改名回执（org 改名回完整 [`TenantOrgInfo`]）。
#[derive(Debug, Serialize)]
pub struct RenamedResponse {
    pub id: String,
    pub name: String,
}

/// `PUT /admin/tenants/{org}`：改租户显示名（operator tier;审计 `org.rename` 记到该组织名下,org 审计页可见）。
pub async fn rename_org(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path(org): Path<String>,
    Json(req): Json<RenameRequest>,
) -> Result<Json<TenantOrgInfo>, AdminError> {
    require_non_empty("组织名", &req.name)?;
    let admin = require_tenant_admin(&state)?;
    let result = admin.rename_org(&org, req.name.trim()).await;
    // 根级写:store 不在事务内审计,故本面记到该组织名下（org_id=Some,同 org.create）。
    let audit_result = match &result {
        Ok(Some(_)) => AuditResult::Ok,
        Ok(None) => AuditResult::Error("org 不存在".to_string()),
        Err(e) => AuditResult::Error(e.to_string()),
    };
    audit_org_action(
        &state,
        &org,
        "org.rename",
        Some(format!("org={org}")),
        audit_result,
        actor.as_str(),
    )
    .await;
    let renamed = result.map_err(|e| map_tenant_write_err("改组织名", e))?;
    let Some(o) = renamed else {
        return Err(AdminError::with_status(
            StatusCode::NOT_FOUND,
            format!("组织 {org} 不存在。"),
        ));
    };
    Ok(Json(TenantOrgInfo {
        id: o.id.0,
        name: o.name,
        created_at: o.created_at.to_rfc3339(),
    }))
}

// ─────────────────── 删除组织（租户）· DELETE /admin/tenants/{org} ───────────────────
// 平台超管专属（Capability::Admin）的**不可逆**根实体注销：PG 级联清关系数据 + CH/S3 留存内容
// + 配置文件 per-org 行 + 鉴权缓存失效，强护栏 + 强确认，审计 org.delete 全局落。见 docs/org-deletion-prd.md。

fn default_true() -> bool {
    true
}

/// `DELETE /admin/tenants/{org}` 查询参数。
#[derive(Debug, Deserialize)]
pub struct DeleteOrgParams {
    /// 二次确认：须与路径 `{org}` 完全一致，否则 422（防误点 / 防单参误触发）。
    #[serde(default)]
    pub confirm: String,
    /// 是否同时清除该组织留存内容（CH+S3）。默认 true（offboarding 一步到位）；false=只删实体留内容。
    #[serde(default = "default_true")]
    pub purge_content: bool,
    /// 越过「活跃资源闸」：组织有启用中 vkey（疑似在用）时默认拒删，须显式 force=true。
    #[serde(default)]
    pub force: bool,
    /// dry-run 预览（同 `providers/apply` 的 `dry_run` 线）：只读算出级联影响（将删团队/项目/密钥数、
    /// 启用中密钥数、将清理的配置类别数）与按当前参数**将拦截落地的护栏**（`blockers`），不删任何数据、
    /// 不写盘、不失效缓存。预览豁免 `confirm`（预览正是给「输入 confirm 前」的人看影响面的）；
    /// 保留 id 闸与 404 照常。缺省 false = 真实删除。
    #[serde(default)]
    pub dry_run: bool,
}

/// 删除组织回执（级联清除摘要）。`dry_run=true` 时各 `*_deleted`/`*_purged`/`*_cleaned` 栏语义变为
/// 「落地后将删除/将清除」（同 `ApplyDraftResponse` 的 dry-run 双语义约定）。
#[derive(Debug, Serialize)]
pub struct DeleteOrgResponse {
    pub org_id: String,
    pub teams_deleted: usize,
    pub projects_deleted: usize,
    pub vkeys_deleted: usize,
    /// 是否清了留存内容（false = 未配 CH 或 purge_content=false）。预览时 = 落地是否将清除。
    pub content_purged: bool,
    /// 预览时恒 0——S3 级联删除无只读计数 API，对象数须实删才知。
    pub s3_objects_deleted: usize,
    /// 外科清掉的配置文件 per-org 类别数（routing/byok/retention/mining/guardrail/credentials）。
    pub config_rows_cleaned: usize,
    pub note: String,
    /// 本次是否为 dry-run 预览：true = 未删任何数据,以上各栏是「将删除」而非「已删除」。
    pub dry_run: bool,
    /// 启用中 vkey 数（活跃资源闸口径）。预览时 >0 且未带 force=true → 落地将被拒（见 blockers）。
    pub enabled_vkeys: usize,
    /// 按当前参数落地将被哪些护栏拒绝（活跃资源闸/留存配置闸的原文案）。空 = 落地将放行；
    /// 真实删除路径恒空（闸全过才会执行到）。
    pub blockers: Vec<String>,
}

/// `DELETE /admin/tenants/{org}`：删整组织（superadmin / `Admin`）。无论成败均落 `org.delete` 全局审计
/// （平台级销毁租户动作；含护栏拒绝路径也留痕，对齐 retention 删除「特权删除请求绝不无审计」原则）。
/// `?dry_run=true` 走只读预览（见 [`DeleteOrgParams::dry_run`]），审计独立动作名 `org.delete.preview`
/// ——不冒充真实删除，但「谁在预览删除哪个租户」对不可逆动作值得留痕（同 `provider.apply.preview` 先例）。
pub async fn delete_org(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path(org): Path<String>,
    Query(params): Query<DeleteOrgParams>,
) -> Result<Json<DeleteOrgResponse>, AdminError> {
    let result = delete_org_inner(&state, &org, &params).await;
    let (audit_result, target) = match &result {
        Ok(r) => (
            AuditResult::Ok,
            Some(format!(
                "org={} teams={} projects={} vkeys={} content_purged={} s3={} cfg_rows={}",
                r.org_id,
                r.teams_deleted,
                r.projects_deleted,
                r.vkeys_deleted,
                r.content_purged,
                r.s3_objects_deleted,
                r.config_rows_cleaned,
            )),
        ),
        Err(e) => (
            AuditResult::Error(e.message.clone()),
            Some(format!("org={}", org.trim())),
        ),
    };
    // 删除事件记到【被删组织名下】（org_id=Some），与 org.create/org.rename 一致——org 生命周期事件
    // 全部归该组织审计轨迹。0005 迁移已去 audit_log→organization 的级联 FK（删 org 不连带删审计史）+
    // append-only 触发器，故该行幸存；且 list_audit 纯 `WHERE org_id=$org`、不校验组织是否存在，删后仍可
    // 经 `GET /admin/audit/{org}` 查到「谁删了这个租户」。记全局（org_id=None）会落进无任何查询端点的
    // NULL 桶 → 这条最该被独立审计员看到的销毁记录变成只能直连 DB 查（合规盲区）。
    // dry-run 预览未删任何数据,审计为独立动作名(不把「预览过」记成「删过」,免得审计流里出现
    // 幽灵删除);`.preview` 后缀天然享 is_highrisk_admin_action 豁免(org.delete 本就非高危指标项)。
    let action = if params.dry_run {
        "org.delete.preview"
    } else {
        "org.delete"
    };
    audit_org_action(
        &state,
        org.trim(),
        action,
        target,
        audit_result,
        actor.as_str(),
    )
    .await;
    result.map(Json)
}

/// 删组织业务核心（与审计解耦）。执行顺序 fail-safe：内容清除最重要、可重试，失败即中止不删 PG 行；
/// 配置清理 best-effort（孤儿无害，PG 是真相源）；PG 级联删除原子；最后失效缓存。
async fn delete_org_inner(
    state: &AppState,
    org: &str,
    params: &DeleteOrgParams,
) -> Result<DeleteOrgResponse, AdminError> {
    let admin = require_tenant_admin(state)?;
    let trimmed = org.trim();

    // ① 保留 / 系统 id 拒删（default=路由默认策略哨兵；__global__=全局共享凭证作用域；空）。
    if trimmed.is_empty() || trimmed == DEFAULT_ROUTING_ORG || trimmed == GLOBAL_CREDENTIAL_SCOPE {
        return Err(AdminError::with_status(
            StatusCode::BAD_REQUEST,
            "不得删除空或保留 id（default / __global__）。".to_string(),
        ));
    }

    // ② 二次确认：confirm 须与 org_id 一致。dry-run 预览豁免——预览正是给「输入 confirm 前」的人看
    //    级联影响的，且不动任何状态；落地仍强制。
    if !params.dry_run && params.confirm.trim() != trimmed {
        return Err(AdminError::with_status(
            StatusCode::UNPROCESSABLE_ENTITY,
            "二次确认不匹配：confirm 须与 org_id 完全一致才执行删除。".to_string(),
        ));
    }

    // ③ 读组织树：存在性 + 级联计数 + 启用 vkey 数（活跃资源闸用）。
    let oid = fflocore_types::OrgId(trimmed.to_string());
    let tree = admin
        .tree(&oid)
        .await
        .map_err(|e| map_tenant_write_err("读组织树", e))?;
    if tree.org.is_none() {
        return Err(AdminError::with_status(
            StatusCode::NOT_FOUND,
            format!("组织 {trimmed} 不存在。"),
        ));
    }
    let teams = tree.teams.len();
    let projects = tree.projects.len();
    let vkeys = tree.vkeys.len();
    let enabled_vkeys = tree.vkeys.iter().filter(|v| !v.disabled).count();

    // ④ 护栏谓词（plan 阶段，预览与落地**共享同一份判定**——绝不给预览另算一套口径，否则预览撒谎）：
    //    活跃资源闸（有启用中 vkey 默认拒删，须 force=true 越闸）+ 留存配置闸（purge_content=true 但
    //    未配 CH → 不能静默跳过后照删 PG：会留 CH/S3 孤儿且 org 已亡难再触发清除，镜像
    //    delete_tenant_retention 要求显式 purge_content=false 才放行，codex P1）。
    let force_blocker = (enabled_vkeys > 0 && !params.force).then(|| {
        format!(
            "组织有 {enabled_vkeys} 个启用中的密钥（疑似在用）。请先停用这些密钥，或加 force=true 强制删除。"
        )
    });
    let content_blocker = (params.purge_content && state.gdpr().is_none()).then(|| {
        "purge_content=true 但本网关未配置内容留存（FFLOCORE_CLICKHOUSE_URL），无法清除留存内容；\
         如确认该组织无留存或要保留内容，请显式以 purge_content=false 重试。"
            .to_string()
    });

    // dry-run 预览：级联计数与护栏判定均已算完（与落地共享 plan 阶段），到此为止——不清内容、不删行、
    // 不失效缓存。命中的闸不 409 而是列进 blockers 一次看全（免得调用方逐个 409 试错），姿势同
    // apply_draft 预览分支置于 no-op 闸之前。
    if params.dry_run {
        let config_rows = preview_org_config_cleanup(state, trimmed).await;
        let blockers: Vec<String> = [force_blocker, content_blocker]
            .into_iter()
            .flatten()
            .collect();
        let note = if blockers.is_empty() {
            "预览（dry-run）：未删除任何数据；各 *_deleted 栏为落地后将删除的数量（S3 对象数须实删才知，恒 0）。\
             落地请回发 dry_run=false 且 confirm 与 org_id 一致。"
        } else {
            "预览（dry-run）：未删除任何数据；按当前参数落地将被 blockers 所列护栏拒绝（409），请按提示调整参数。"
        };
        return Ok(DeleteOrgResponse {
            org_id: trimmed.to_string(),
            teams_deleted: teams,
            projects_deleted: projects,
            vkeys_deleted: vkeys,
            content_purged: params.purge_content && state.gdpr().is_some(),
            s3_objects_deleted: 0,
            config_rows_cleaned: config_rows,
            note: note.to_string(),
            dry_run: true,
            enabled_vkeys,
            blockers,
        });
    }

    // ④' 落地拒绝（与预览同谓词、原序：活跃资源闸 → 留存配置闸）。
    if let Some(msg) = force_blocker {
        return Err(AdminError::with_status(StatusCode::CONFLICT, msg));
    }
    if let Some(msg) = content_blocker {
        return Err(AdminError::with_status(StatusCode::CONFLICT, msg));
    }

    // ⑤ 清留存内容（默认开）：CH 物理擦除 + S3 级联（hard，被遗忘权）。失败即中止——不删 PG 行，可重试。
    //    未配 CH（gdpr None）→ 无留存可删，content_purged=false，不阻断删 org。
    let mut s3_objects_deleted = 0usize;
    let mut content_purged = false;
    if params.purge_content {
        // content_blocker 闸已在 ④' 拒过：purge_content=true 至此 gdpr 必 Some；else 分支纯防御。
        let Some(eraser) = state.gdpr() else {
            return Err(AdminError::with_status(
                StatusCode::CONFLICT,
                "网关未配置内容留存，无法清除留存内容。".to_string(),
            ));
        };
        let summary = eraser
            .hard_erase_tenant(trimmed)
            .await
            .map_err(|e| map_retention_err("删组织前清留存内容失败", e))?;
        s3_objects_deleted = summary.s3_objects_deleted;
        content_purged = true;
    }

    // ⑥ 外科清配置文件 per-org 行 + 同步 live 状态（best-effort；孤儿无害，PG 已是真相源）。
    let config_rows_cleaned = cleanup_org_config_files(state, trimmed).await;

    // ⑦ PG 级联删除（单条 DELETE organization，外键 ON DELETE CASCADE 连带清全部子表，原子）。
    let deleted = admin
        .delete_org(trimmed)
        .await
        .map_err(|e| map_tenant_write_err("删组织", e))?;
    if !deleted {
        // 读到树但删时已无（极罕见竞态）：按未找到处理。
        return Err(AdminError::with_status(
            StatusCode::NOT_FOUND,
            format!("组织 {trimmed} 不存在（可能已被并发删除）。"),
        ));
    }

    // ⑧ 失效鉴权缓存（vkey + admin-cred 一并整清）+ 多副本广播——删掉的密钥即时失效、跨副本零延迟。
    state.invalidate_auth_cache_clustered().await;

    // ⑧' 审计 2026-09-23 F-03：清 L0 精确缓存该 org 前缀——否则被擦除的响应体在 TTL 内仍可被同 org
    //     相同确定性请求命中返回（擦除回执 content_purged=true 与实际可观测行为不一致）。purge 失败
    //     fail-open（内部已 warn），不影响删除结果。
    if let Some(cache) = state.exact_cache() {
        cache.purge_org(trimmed).await;
    }

    Ok(DeleteOrgResponse {
        org_id: trimmed.to_string(),
        teams_deleted: teams,
        projects_deleted: projects,
        vkeys_deleted: vkeys,
        content_purged,
        s3_objects_deleted,
        config_rows_cleaned,
        note:
            "组织及其全部子层级（团队/项目/密钥/预算/凭证/break-glass）已级联删除；审计记录保留。"
                .to_string(),
        dry_run: false,
        enabled_vkeys,
        blockers: Vec::new(),
    })
}

/// [`cleanup_org_config_files`] 的**只读预览**：统计该 org 在各配置文件/凭证后端将被清理的类别数
/// （与写路径同口径：每类命中记 1），不写任何文件、不动 live 状态。与写路径同持 `CONFIG_WRITE_LOCK`
/// 取一致快照（防与并发写方读到撕裂中间态）。⚠️ 写路径新增清理类别时此表须同步（两侧互引注释）。
async fn preview_org_config_cleanup(state: &AppState, org: &str) -> usize {
    let _cfg_guard = CONFIG_WRITE_LOCK.lock().await;
    let mut hits = 0usize;
    for (env, table) in [
        ("FFLOCORE_BYOK_OVERRIDES", "byok_override"),
        ("FFLOCORE_P5_MINING_OPTIN", "mining_optin"),
        ("FFLOCORE_RETENTION_TIERS", "retention_tier"),
        ("FFLOCORE_ROUTING_POLICIES", "routing_policy"),
        ("FFLOCORE_GUARDRAIL_POLICIES", "guardrail_policy"),
    ] {
        if count_org_rows_in_env_file(env, table, org).await > 0 {
            hits += 1;
        }
    }
    // 凭证：org 自有 slot 非空即一类（与 remove_org_credentials 返回 true 同口径；后端未配 → 空表 → 0）。
    if matches!(state.list_org_credentials(org).await, Ok(slots) if !slots.is_empty()) {
        hits += 1;
    }
    hits
}

/// 只读数 `env` 指向 TOML 文件里 `[[table]]` 中 `org_id == org` 的行数（解析复用
/// [`remove_org_rows_in_config`]，丢弃改写产物）。env 未配 / 读不到 / 解析失败 → 0（同写路径宽容口径）。
async fn count_org_rows_in_env_file(env: &str, table: &str, org: &str) -> usize {
    let Some(path) = std::env::var(env)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(std::path::PathBuf::from)
    else {
        return 0;
    };
    let Ok(original) = tokio::fs::read_to_string(&path).await else {
        return 0;
    };
    remove_org_rows_in_config(&original, table, org)
        .map(|(_, n)| n)
        .unwrap_or(0)
}

/// 删组织后清各配置文件里该 org 的行/表 **+ 同步运行时 live 状态**（best-effort，全程 `CONFIG_WRITE_LOCK`
/// 串行化）。返回清掉的条目数。**两步缺一不可**（codex P2）：只改文件不更新 live，则同 id 重建的组织会继承
/// 被删组织的旧路由 / BYOK / 留存档位 / 凭证。各类在改文件后同步热切 live；guardrail 无运行时热切（boot
/// 加载），文件清理即足；凭证经后端删（保 0600 + 同步内存 + 失效缓存）。
/// ⚠️ 新增清理类别时须同步 [`preview_org_config_cleanup`] 的只读统计表，否则 dry-run 预览漏计。
async fn cleanup_org_config_files(state: &AppState, org: &str) -> usize {
    let _cfg_guard = CONFIG_WRITE_LOCK.lock().await;
    let mut cleaned = 0usize;

    // BYOK 覆盖：删文件行 + 内存移除该 org 覆盖（None = 回归继承 fleet 默认）。
    if remove_org_rows_from_env_file("FFLOCORE_BYOK_OVERRIDES", "byok_override", org).await > 0 {
        state.swap_byok_overrides(state.byok_overrides().with_org(org, None));
        cleaned += 1;
    }
    // 挖掘 opt-in：删文件行 + 内存置 false（false ≡ 未授权 ≡ 缺省）。
    if remove_org_rows_from_env_file("FFLOCORE_P5_MINING_OPTIN", "mining_optin", org).await > 0 {
        state.swap_mining_optin(state.mining_optin().with_org(org, false));
        cleaned += 1;
    }
    // 留存档位：删文件行 + 内存移除该 org 覆盖（回落默认档）。仅 sink 在（配了 CH）时才有 live 策略可换。
    if remove_org_rows_from_env_file("FFLOCORE_RETENTION_TIERS", "retention_tier", org).await > 0 {
        if let Some(sink) = state.retention()
            && let Some(base) = sink.tier_policy_snapshot()
        {
            sink.swap_tier_policy(base.without_org_override(org));
        }
        cleaned += 1;
    }
    // 路由策略：删文件行 + 从清理后的文件重建 live router（best-effort；失败仅留旧 router，org 已删无害）。
    if remove_org_rows_from_env_file("FFLOCORE_ROUTING_POLICIES", "routing_policy", org).await > 0 {
        let _ = state.reload_router().await;
        cleaned += 1;
    }
    // guardrail 策略：删文件行即可——guardrail 无运行时热切（boot 加载、无管理 API），下次重启生效。
    if remove_org_rows_from_env_file("FFLOCORE_GUARDRAIL_POLICIES", "guardrail_policy", org).await
        > 0
    {
        cleaned += 1;
    }
    // 上游凭证：经凭证后端删该 org 表（保 0600 + 同步内存 + 失效缓存）。at-rest 安全 + 同 id 重建不继承旧 key。
    match state.remove_org_credentials(org).await {
        Ok(true) => cleaned += 1,
        Ok(false) => {}
        Err(e) => tracing::warn!(error = %e, org, "删组织：清凭证后端该 org 表失败"),
    }
    cleaned
}

/// 从 `env` 指向的 TOML 文件移除 `[[table]]` 里 `org_id == org` 的全部行；返回移除行数。env 未配 / 读不到 /
/// 解析失败 / 写失败 → 0（孤儿无害，不阻断删除；写/解析失败仅 warn）。
async fn remove_org_rows_from_env_file(env: &str, table: &str, org: &str) -> usize {
    let Some(path) = std::env::var(env)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(std::path::PathBuf::from)
    else {
        return 0;
    };
    let Ok(original) = tokio::fs::read_to_string(&path).await else {
        return 0;
    };
    match remove_org_rows_in_config(&original, table, org) {
        Ok((updated, n)) if n > 0 => match atomic_write_config(&path, &updated).await {
            Ok(()) => n,
            Err(e) => {
                tracing::warn!(error = %e, table, org, "删组织：清配置文件行写入失败（孤儿无害，PG 已删）");
                0
            }
        },
        Ok(_) => 0,
        Err(m) => {
            tracing::warn!(error = %m, table, org, "删组织：配置文件解析失败，跳过清理（孤儿无害）");
            0
        }
    }
}

/// 在 `[[table]]` 数组表里移除 `org_id == org` 的全部行（toml_edit 保留注释/格式）；返回 (新文档, 移除数)。
/// 解析失败 → `Err`。无此表 → (原文, 0)。`org_id` 缺省的行（如路由默认策略）永不匹配，安全。
pub(crate) fn remove_org_rows_in_config(
    original: &str,
    table: &str,
    org: &str,
) -> Result<(String, usize), String> {
    let mut doc: toml_edit::DocumentMut = original
        .parse()
        .map_err(|e: toml_edit::TomlError| e.to_string())?;
    let Some(rows) = doc.get_mut(table).and_then(|i| i.as_array_of_tables_mut()) else {
        return Ok((original.to_string(), 0));
    };
    let mut removed = 0usize;
    loop {
        // 分两步（先不可变 position、再可变 remove），避免 while-let 把 iter 借用跨越 remove（E0502）。
        let pos = rows
            .iter()
            .position(|t| t.get("org_id").and_then(|v| v.as_str()) == Some(org));
        match pos {
            Some(i) => {
                rows.remove(i);
                removed += 1;
            }
            None => break,
        }
    }
    Ok((doc.to_string(), removed))
}

/// `PUT /admin/tenants/{org}/teams/{team}`：改部门显示名（operator tier;审计在 tenancy 同事务落）。
pub async fn rename_team(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path((org, team)): Path<(String, String)>,
    Json(req): Json<RenameRequest>,
) -> Result<Json<RenamedResponse>, AdminError> {
    require_non_empty("部门名", &req.name)?;
    let admin = require_tenant_admin(&state)?;
    let actor = actor.as_str().to_string();
    let name = req.name.trim().to_string();
    let hit = admin
        .rename_team(&OrgId::from(org), &team, &name, &actor)
        .await
        .map_err(|e| map_tenant_write_err("改部门名", e))?;
    if !hit {
        // 他租户行与不存在同响应（隔离纪律:不泄露他租户是否存在该 id）。
        return Err(AdminError::with_status(
            StatusCode::NOT_FOUND,
            format!("部门 {team} 不存在或不属于该租户。"),
        ));
    }
    Ok(Json(RenamedResponse { id: team, name }))
}

/// `PUT /admin/tenants/{org}/projects/{project}`：改项目显示名（operator tier;审计在 tenancy
/// 同事务落）。路径不带 team 段——project id 是主键,行内 org_id 已被作用域强制（与 vkey 路由同款扁平）。
pub async fn rename_project(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path((org, project)): Path<(String, String)>,
    Json(req): Json<RenameRequest>,
) -> Result<Json<RenamedResponse>, AdminError> {
    require_non_empty("项目名", &req.name)?;
    let admin = require_tenant_admin(&state)?;
    let actor = actor.as_str().to_string();
    let name = req.name.trim().to_string();
    let hit = admin
        .rename_project(&OrgId::from(org), &project, &name, &actor)
        .await
        .map_err(|e| map_tenant_write_err("改项目名", e))?;
    if !hit {
        return Err(AdminError::with_status(
            StatusCode::NOT_FOUND,
            format!("项目 {project} 不存在或不属于该租户。"),
        ));
    }
    Ok(Json(RenamedResponse { id: project, name }))
}

// ================= P3 密钥与租户：虚拟 Key 签发 + 停用/启用（operator tier）=================
//
// `POST /admin/tenants/{org}/vkeys`（签发,返**一次性明文**）· `.../vkeys/{vkey}/disable` ·
// `.../vkeys/{vkey}/enable`。operator 门 + org 行级隔离;签发=生成明文→hash→落库（仅存 hash）→明文
// 只回一次（之后无法再取,仅可停用/轮换）。审计在 tenancy 同事务落（vkey.create/disable/enable）。

/// 签发虚拟 Key 入参。
#[derive(Debug, Deserialize)]
pub struct CreateVkeyRequest {
    /// 归属部门。
    pub team_id: String,
    /// 归属项目（须与 team 同属本租户）。
    pub project_id: String,
    /// 模型白名单（空 = 不限制,语义由鉴权定）。
    #[serde(default)]
    pub allowed_models: Vec<String>,
    /// 人类可读名称/备注（如使用人/用途）；可空，纯展示。
    #[serde(default)]
    pub label: String,
}

/// 签发出参：vkey 元数据 + **一次性明文密钥**。
#[derive(Debug, Serialize)]
pub struct IssuedVkeyResponse {
    pub id: String,
    pub team_id: String,
    pub project_id: String,
    pub allowed_models: Vec<String>,
    pub label: String,
    pub disabled: bool,
    pub created_at: String,
    /// ⚠️ 明文密钥——**只在签发时返回一次**,请立即保存;之后服务端仅存 hash、无法再取。
    pub secret: String,
    pub note: String,
}

/// `POST /admin/tenants/{org}/vkeys`：签发虚拟 Key（operator tier;返一次性明文）。
pub async fn create_vkey(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path(org): Path<String>,
    Json(req): Json<CreateVkeyRequest>,
) -> Result<(StatusCode, Json<IssuedVkeyResponse>), AdminError> {
    // id 由服务端铸造（不透明、无业务语义,见 `tenant_admin::generate_vkey_id`）,调用方不可指定。
    require_non_empty("team_id", &req.team_id)?;
    require_non_empty("project_id", &req.project_id)?;
    let admin = require_tenant_admin(&state)?;
    let actor = actor.as_str().to_string();
    let (vk, secret) = admin
        .create_vkey(
            &OrgId::from(org),
            req.team_id.trim(),
            req.project_id.trim(),
            &req.allowed_models,
            req.label.trim(),
            &actor,
        )
        .await
        .map_err(|e| map_tenant_write_err("签发虚拟 Key", e))?;
    Ok((
        StatusCode::CREATED,
        Json(IssuedVkeyResponse {
            id: vk.id.0,
            team_id: vk.team_id.0,
            project_id: vk.project_id.0,
            allowed_models: vk.allowed_models,
            label: vk.label,
            disabled: vk.disabled,
            created_at: vk.created_at.to_rfc3339(),
            secret,
            note:
                "明文密钥只此返回一次,请立即保存交付;之后服务端仅存 hash、无法再取,只能停用/轮换。"
                    .to_string(),
        }),
    ))
}

/// vkey 停用/启用出参。
#[derive(Debug, Serialize)]
pub struct VkeyStateResponse {
    pub id: String,
    pub disabled: bool,
    pub note: String,
}

/// 停用/启用共用核心:命中才改 + 落审计;0 行（他租户 / 不存在）→ 404。
async fn set_vkey_state(
    state: AppState,
    actor: crate::admin_auth::AdminActor,
    org: String,
    vkey: String,
    disabled: bool,
) -> Result<Json<VkeyStateResponse>, AdminError> {
    let admin = require_tenant_admin(&state)?;
    let actor = actor.as_str().to_string();
    let action = if disabled {
        "停用虚拟 Key"
    } else {
        "启用虚拟 Key"
    };
    let hit = admin
        .set_vkey_disabled(&OrgId::from(org.clone()), vkey.trim(), disabled, &actor)
        .await
        .map_err(|e| map_tenant_write_err(action, e))?;
    if !hit {
        return Err(AdminError::with_status(
            StatusCode::NOT_FOUND,
            format!("虚拟 Key {vkey} 不存在于 org {org}。"),
        ));
    }
    // 审计 R4：变更落库成功 → 即时失效鉴权缓存，撤销 / 启用零传播延迟（不再等一个 TTL）。
    // 多副本 v1：本地失效 + 跨副本广播（其他副本 ~ms 同步清缓存，不各等 ≤TTL）。
    state.invalidate_auth_cache_clustered().await;
    Ok(Json(VkeyStateResponse {
        id: vkey,
        disabled,
        note: if disabled {
            "已停用，鉴权缓存已即时失效（撤销立即生效）。".to_string()
        } else {
            "已恢复启用。".to_string()
        },
    }))
}

/// `POST /admin/tenants/{org}/vkeys/{vkey}/disable`：停用虚拟 Key（operator tier）。
pub async fn disable_vkey(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path((org, vkey)): Path<(String, String)>,
) -> Result<Json<VkeyStateResponse>, AdminError> {
    set_vkey_state(state, actor, org, vkey, true).await
}

/// `POST /admin/tenants/{org}/vkeys/{vkey}/enable`：恢复启用虚拟 Key（operator tier）。
pub async fn enable_vkey(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path((org, vkey)): Path<(String, String)>,
) -> Result<Json<VkeyStateResponse>, AdminError> {
    set_vkey_state(state, actor, org, vkey, false).await
}

/// 更新虚拟 Key 入参（部门 / 项目 / 白名单;不含明文,改不了 key 本身）。
#[derive(Debug, Deserialize)]
pub struct UpdateVkeyRequest {
    pub team_id: String,
    pub project_id: String,
    /// 模型白名单（空 = 不限制）。
    #[serde(default)]
    pub allowed_models: Vec<String>,
    /// 人类可读名称/备注（如使用人/用途）；可空，纯展示。
    #[serde(default)]
    pub label: String,
}

/// 更新出参：治理元数据（**绝不含明文 / hash**）。
#[derive(Debug, Serialize)]
pub struct UpdatedVkeyResponse {
    pub id: String,
    pub team_id: String,
    pub project_id: String,
    pub allowed_models: Vec<String>,
    pub label: String,
    pub disabled: bool,
    pub note: String,
}

/// `PUT /admin/tenants/{org}/vkeys/{vkey}`：更新虚拟 Key 的部门/项目/白名单（operator tier）。
/// 改部门/项目 = 重定其后续用量归因;白名单即时收口可调模型。明文不变（轮换走停用+重签）。
pub async fn update_vkey(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path((org, vkey)): Path<(String, String)>,
    Json(req): Json<UpdateVkeyRequest>,
) -> Result<Json<UpdatedVkeyResponse>, AdminError> {
    require_non_empty("team_id", &req.team_id)?;
    require_non_empty("project_id", &req.project_id)?;
    let admin = require_tenant_admin(&state)?;
    let actor = actor.as_str().to_string();
    let updated = admin
        .update_vkey(
            &OrgId::from(org.clone()),
            vkey.trim(),
            req.team_id.trim(),
            req.project_id.trim(),
            &req.allowed_models,
            req.label.trim(),
            &actor,
        )
        .await
        .map_err(|e| map_tenant_write_err("更新虚拟 Key", e))?;
    let vk = updated.ok_or_else(|| {
        AdminError::with_status(
            StatusCode::NOT_FOUND,
            format!("虚拟 Key {vkey} 不存在于 org {org}。"),
        )
    })?;
    // 审计 R4：白名单 / 归属变更落库成功 → 即时失效鉴权缓存，新白名单立即生效。
    // 多副本 v1：本地失效 + 跨副本广播（其他副本 ~ms 同步清缓存）。
    state.invalidate_auth_cache_clustered().await;
    Ok(Json(UpdatedVkeyResponse {
        id: vk.id.0,
        team_id: vk.team_id.0,
        project_id: vk.project_id.0,
        allowed_models: vk.allowed_models,
        label: vk.label,
        disabled: vk.disabled,
        note: "已更新部门/项目/白名单/名称，鉴权缓存已即时失效（新白名单立即生效）。".to_string(),
    }))
}
