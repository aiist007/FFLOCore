//! `admin::rbac` —— 从 admin.rs 按域拆出（纯移动，无逻辑变更）。
use super::*;

// ====== 身份内省 whoami（RBAC Step 2b 前端，ADR 0015 §6 D-控制台）======
// `GET /admin/me`：返回**当前 admin token 解析出的身份**（平台 vs 租户、角色、org、能力集）。控制台粘 token
// 后调它即可自识身份——无须用户手选角色、无须租户先知道自己 org slug。鉴权：route_scope=Shared +
// required_access=ReadCatalog（所有角色含 Owner 都授予），故任一**有效角色** token（平台/租户）都能读自己；
// **content-read break-glass token 不是角色 → 401**（它不代表身份）。中间件已把结构化主体 + actor 串挂进
// extensions，本 handler 零 I/O 直接回显（与服务端 grants/actor 单一真源，前端据 capabilities 门控 UI）。

/// `GET /admin/me` 出参：身份内省（**不含任何 token/hash**）。
#[derive(Debug, Serialize)]
pub struct MeResponse {
    /// 凭证来源：`"platform"`（我方 env token，跨租户）/ `"tenant"`（客户 DB 凭证，绑 org）。
    pub scope: String,
    /// 功能角色机器名：auditor / operator / owner / superadmin。
    pub role: String,
    /// 租户作用域时为该 org；平台凭证为 `null`（跨租户、无单一归属）。
    pub org_id: Option<String>,
    /// 租户凭证的人类可读标签（审计 actor 同源）；平台凭证为 `null`。
    pub label: Option<String>,
    /// 本角色授予的能力机器名集（与服务端能力表单一真源，前端据此门控导航/动作）。
    pub capabilities: Vec<String>,
    /// 审计 actor 串（平台 `<actor>:<role>` / 租户 `tenant:<org>:<role>:<label>`），供展示/排障。
    pub actor: String,
}

/// `GET /admin/me`：内省当前 admin 凭证身份（平台/租户、角色、org、能力）。供控制台「租户登录态」自识身份。
pub async fn get_me(
    Extension(principal): Extension<crate::admin_auth::AdminPrincipal>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
) -> Json<MeResponse> {
    use crate::admin_auth::AdminPrincipal;
    let (scope, role, org_id, label) = match &principal {
        AdminPrincipal::Platform { role } => ("platform", *role, None, None),
        AdminPrincipal::Tenant { role, org, label } => {
            ("tenant", *role, Some(org.0.clone()), Some(label.clone()))
        }
    };
    Json(MeResponse {
        scope: scope.to_string(),
        role: role.as_str().to_string(),
        org_id,
        label,
        capabilities: role
            .capabilities()
            .into_iter()
            .map(str::to_string)
            .collect(),
        actor: actor.as_str().to_string(),
    })
}

// ====== 租户管理凭证 签发/列出/吊销（RBAC Step 2a→**2b**，ADR 0015 D3/D4）======
// `POST /admin/tenants/{org}/admin-credentials`（签发,返**一次性明文**）·
// `GET .../admin-credentials`（列出,无 hash）· `DELETE .../admin-credentials/{cred}`（吊销）。
// route_scope=**TenantScoped**（Step 2b：给租户 Owner 自助管本 org，经 org 谓词限本 org；平台超管仍跨租户
// bootstrap）。能力门=`ManageOrgCredentials`（只 Owner/平台超管够得着）。**签发者权限细分**（D-Owner 签发权）：
//   · 平台超管：可签发 auditor/operator/**owner**（bootstrap 租户最高权）、可吊销任意角色。
//   · 租户 Owner：仅可签发/吊销 **下级**（auditor/operator）——**不可签/吊 owner**（防自我增生/水平
//     提权；owner 名额由平台超管掌控）。执法在下方 `issuable_roles` + 吊销前角色守卫。
// 签发=生成明文→hash→落库（仅存 hash）→明文只回一次。审计在 tenancy 同事务落（actor 由门注入,租户 Owner 自助
// 时 actor=`tenant:<org>:owner:<label>`，问责到具体客户公司凭证，D5）。

/// 平台超管可签发/吊销的租户角色（含 **owner**——平台 bootstrap 租户最高权 Tenant-Owner）。
const PLATFORM_ISSUABLE_ROLES: [&str; 3] = ["auditor", "operator", "owner"];
/// 租户 Owner 可签发/吊销的**下级**角色（**不含 owner**——防自我增生/水平提权；owner 名额由平台超管掌控）。
/// 与库层 CHECK + `admin_cred::role_from_str` 对齐（owner 是合法租户角色，但**不在** Owner 自管集内）。
const OWNER_ISSUABLE_ROLES: [&str; 2] = ["auditor", "operator"];

/// 据签发者主体返回其**允许签发/吊销的角色集**（ADR 0015 Step 2b，D-Owner 签发权=仅下级；纯函数、可单测）。
/// **fail-closed**：非平台超管 / 非租户 Owner 的主体（理论上中间件 `ManageOrgCredentials` 门已挡）→ 空集（全拒）。
pub(crate) fn issuable_roles(
    principal: &crate::admin_auth::AdminPrincipal,
) -> &'static [&'static str] {
    use crate::admin_auth::{AdminPrincipal, AdminRole};
    match principal {
        AdminPrincipal::Platform {
            role: AdminRole::Superadmin,
        } => &PLATFORM_ISSUABLE_ROLES,
        AdminPrincipal::Tenant {
            role: AdminRole::Owner,
            ..
        } => &OWNER_ISSUABLE_ROLES,
        _ => &[],
    }
}

/// 签发租户管理凭证入参。
#[derive(Debug, Deserialize)]
pub struct CreateAdminCredentialRequest {
    /// 租户侧功能角色：auditor / operator。
    pub role: String,
    /// 人类可读标签（进审计 actor `tenant:<org>:<role>:<label>`,如 `ops-team`）。
    pub label: String,
}

/// 签发出参：凭证元数据（**绝不含 hash**）+ 一次性明文。
#[derive(Debug, Serialize)]
pub struct IssuedAdminCredentialResponse {
    pub id: String,
    pub org_id: String,
    pub role: String,
    pub label: String,
    pub disabled: bool,
    pub created_at: String,
    /// ⚠️ 明文凭证——**只在签发时返回一次**,请立即保存;之后服务端仅存 hash、无法再取。
    pub secret: String,
    pub note: String,
}

/// `POST /admin/tenants/{org}/admin-credentials`：为某租户签发管理凭证（平台超管 ⊕ 租户 Owner;返一次性明文）。
/// 签发者权限细分（D-Owner）：平台超管可签 auditor/operator/owner;租户 Owner 仅可签**下级**。
pub async fn create_admin_credential(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Extension(principal): Extension<crate::admin_auth::AdminPrincipal>,
    Path(org): Path<String>,
    Json(req): Json<CreateAdminCredentialRequest>,
) -> Result<(StatusCode, Json<IssuedAdminCredentialResponse>), AdminError> {
    require_non_empty("label", &req.label)?;
    let role = req.role.trim();
    // 据签发者主体取可签角色集（平台超管含 owner;租户 Owner 仅下级）→ 拒越权（含 superadmin 及 Owner 自签
    // owner）——库层 CHECK + 能力门已多重兜底,此处先行给出清晰 400（防御纵深 + UX）。
    let allowed = issuable_roles(&principal);
    if !allowed.contains(&role) {
        return Err(AdminError::with_status(
            StatusCode::BAD_REQUEST,
            format!(
                "role 须为 {allowed:?} 之一（本签发者不可签发该角色;租户 Owner 仅可签发下级、不可签 owner/superadmin）。"
            ),
        ));
    }
    let admin = require_tenant_admin(&state)?;
    let actor = actor.as_str().to_string();
    let (cred, secret) = admin
        .create_admin_credential(&OrgId::from(org), role, req.label.trim(), &actor)
        .await
        .map_err(|e| map_tenant_write_err("签发租户管理凭证", e))?;
    Ok((
        StatusCode::CREATED,
        Json(IssuedAdminCredentialResponse {
            id: cred.id,
            org_id: cred.org_id.0,
            role: cred.role,
            label: cred.label,
            disabled: cred.disabled,
            created_at: cred.created_at.to_rfc3339(),
            secret,
            note:
                "明文凭证只此返回一次,请立即保存交付;之后服务端仅存 hash、无法再取,只能吊销重签。"
                    .to_string(),
        }),
    ))
}

/// 列出出参：单条凭证元数据（**绝不含 hash/明文**）。
#[derive(Debug, Serialize)]
pub struct AdminCredentialView {
    pub id: String,
    pub org_id: String,
    pub role: String,
    pub label: String,
    pub disabled: bool,
    pub created_at: String,
}

/// `GET /admin/tenants/{org}/admin-credentials`：列某租户全部管理凭证（无 hash;Operate 可读）。
pub async fn list_admin_credentials(
    State(state): State<AppState>,
    Path(org): Path<String>,
) -> Result<Json<Vec<AdminCredentialView>>, AdminError> {
    let admin = require_tenant_admin(&state)?;
    let creds = admin
        .list_admin_credentials(&OrgId::from(org))
        .await
        .map_err(|e| map_tenant_write_err("列出租户管理凭证", e))?;
    let views = creds
        .into_iter()
        .map(|c| AdminCredentialView {
            id: c.id,
            org_id: c.org_id.0,
            role: c.role,
            label: c.label,
            disabled: c.disabled,
            created_at: c.created_at.to_rfc3339(),
        })
        .collect();
    Ok(Json(views))
}

/// 吊销出参。
#[derive(Debug, Serialize)]
pub struct DeletedAdminCredentialResponse {
    pub id: String,
    pub note: String,
}

/// `DELETE /admin/tenants/{org}/admin-credentials/{cred}`：吊销某租户一条管理凭证（平台超管 ⊕ 租户 Owner;
/// +即时失效缓存）。**租户 Owner 不可吊销 owner 凭证**（owner 名额由平台超管掌控,与签发对称）——吊销前查目标角色守卫。
pub async fn delete_admin_credential(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Extension(principal): Extension<crate::admin_auth::AdminPrincipal>,
    Path((org, cred)): Path<(String, String)>,
) -> Result<Json<DeletedAdminCredentialResponse>, AdminError> {
    let admin = require_tenant_admin(&state)?;
    let cred = cred.trim();
    // 角色守卫（D-Owner 吊销权=仅下级）：仅当签发者**不能**吊销 owner（即租户 Owner，其可吊集不含 owner）时
    // 才查目标角色——平台超管可吊任意角色,免一次 DB 往返。目标不存在 → 落到下方 delete 返 false → 404（一致,
    // 不泄露存在性差异）。
    let allowed = issuable_roles(&principal);
    if !allowed.contains(&"owner") {
        let target_role = admin
            .admin_credential_role(&OrgId::from(org.clone()), cred)
            .await
            .map_err(|e| map_tenant_write_err("查管理凭证角色", e))?;
        if let Some(r) = target_role
            && !allowed.contains(&r.as_str())
        {
            return Err(AdminError::with_status(
                StatusCode::FORBIDDEN,
                "租户 Owner 不可吊销 owner 凭证（owner 名额由平台超管掌控）。".to_string(),
            ));
        }
    }
    let actor = actor.as_str().to_string();
    let hit = admin
        .delete_admin_credential(&OrgId::from(org.clone()), cred, &actor)
        .await
        .map_err(|e| map_tenant_write_err("吊销租户管理凭证", e))?;
    if !hit {
        return Err(AdminError::with_status(
            StatusCode::NOT_FOUND,
            format!("管理凭证 {cred} 不存在于 org {org}。"),
        ));
    }
    // 吊销落库成功 → 即时失效凭证解析缓存（本地 + 跨副本广播），撤销零传播延迟（同 vkey 撤销）。
    state.invalidate_auth_cache_clustered().await;
    Ok(Json(DeletedAdminCredentialResponse {
        id: cred.to_string(),
        note: "已吊销，凭证解析缓存已即时失效（撤销立即生效）。".to_string(),
    }))
}

// ====== break-glass 内容读取审批（RBAC Step 2c，ADR 0015 D6，consent flow）======
// **定向（用户拍板）**：平台运营要读某租户留存内容（排障/支持）→ 发请求（`POST .../break-glass`，
// route_scope=PlatformOnly，能力 Operate）→ 该租户 **Owner 审批**（`POST .../{id}/approve`，能力
// `ApproveBreakGlass`=**仅 Owner**，平台含超管够不着）→ 平台获一个 TTL 限时、绑该 org 的内容读窗口。
// 开了 `FFLOCORE_BREAK_GLASS_CONTENT_APPROVAL` 后，平台读本 org 内容须该窗口 active（见 `admin_authz`
// content-read 闸），否则即便持 content-read token 也 403（治「平台裸看」硬伤）。reaper 周期把过期窗口标 expired。
// 列出（GET）TenantScoped/Operate（Owner 看本 org 待审 + 平台看自己请求）；吊销（DELETE）TenantScoped/Operate
// （Owner 撤回同意 / 平台撤回请求，access-reducing 故放宽到 Operate）；拒绝（deny）同审批=ApproveBreakGlass。

/// 审批后窗口默认/最短/最长时长（秒）。默认 1h；夹 [1min, 24h]——限时是 break-glass 的核心约束。
const BREAK_GLASS_DEFAULT_TTL_SECS: i64 = 3600;
const BREAK_GLASS_MIN_TTL_SECS: i64 = 60;
const BREAK_GLASS_MAX_TTL_SECS: i64 = 86_400;

/// 发起 break-glass 请求入参。
#[derive(Debug, Deserialize)]
pub struct CreateBreakGlassRequestBody {
    /// 平台为何要读（排障工单号/事由）：进审计、供 Owner 审批判断。
    pub reason: String,
    /// 审批后窗口时长（秒）；缺省取 [`BREAK_GLASS_DEFAULT_TTL_SECS`]，夹到 [min, max]。
    pub ttl_seconds: Option<i64>,
}

/// break-glass 请求出参。`break_glass_key`（migration 0015）= 审批时铸的内容读 key 明文——**仅对原请求者
/// 回显**（`viewer == requested_by`）、**仅 approved 行**；其余视角（含审批的 Owner）恒 `None`。`From` 默认
/// 不带 key（无 viewer 上下文）；列表 handler 经 [`BreakGlassView::from_for_viewer`] 按查看者身份决定回显。
#[derive(Debug, Serialize)]
pub struct BreakGlassView {
    pub id: String,
    pub org_id: String,
    pub reason: String,
    pub requested_by: String,
    pub status: String,
    pub approved_by: Option<String>,
    pub ttl_seconds: i32,
    pub requested_at: String,
    pub decided_at: Option<String>,
    pub expires_at: Option<String>,
    /// 颁发的内容读 key 明文：仅原请求者 + approved 行才有值（窗口内取回；窗口外/他人 → `None`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub break_glass_key: Option<String>,
}

impl From<fflocore_tenancy::model::BreakGlassRequest> for BreakGlassView {
    /// 默认视图：**不含 key**（无 viewer 上下文——发起/审批/拒绝 handler 用此，绝不外泄 key）。
    fn from(r: fflocore_tenancy::model::BreakGlassRequest) -> Self {
        Self {
            id: r.id,
            org_id: r.org_id.0,
            reason: r.reason,
            requested_by: r.requested_by,
            status: r.status,
            approved_by: r.approved_by,
            ttl_seconds: r.ttl_seconds,
            requested_at: r.requested_at.to_rfc3339(),
            decided_at: r.decided_at.map(|t| t.to_rfc3339()),
            expires_at: r.expires_at.map(|t| t.to_rfc3339()),
            break_glass_key: None,
        }
    }
}

impl BreakGlassView {
    /// 按查看者身份构造（列表 handler 用）：仅当 `viewer == requested_by`（**原请求者本人**）、行 approved
    /// **且窗口未过期**，回显 key 明文（供其在「申请记录」里取回）；否则 key=None（含审批的 Owner、其他平台
    /// 运营、非 approved 行、以及 reaper 尚未回收但已过期的窗口——与中间件 `expires_at > now()` 校验对齐，
    /// 绝不展示一把实际已失效、用了也 403 的 key）。
    fn from_for_viewer(r: fflocore_tenancy::model::BreakGlassRequest, viewer: &str) -> Self {
        let active = r.status == "approved"
            && r.requested_by == viewer
            && r.expires_at.is_some_and(|e| e > chrono::Utc::now());
        let key = active.then(|| r.key_plaintext.clone()).flatten();
        let mut v = BreakGlassView::from(r);
        v.break_glass_key = key;
        v
    }
}

/// `POST /admin/tenants/{org}/break-glass`：平台发起一个 break-glass 内容读取请求（pending，待 Owner 审批）。
/// route_scope=PlatformOnly（仅平台发起）；能力 Operate。
pub async fn create_break_glass_request(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path(org): Path<String>,
    Json(body): Json<CreateBreakGlassRequestBody>,
) -> Result<(StatusCode, Json<BreakGlassView>), AdminError> {
    require_non_empty("reason", &body.reason)?;
    let ttl = body
        .ttl_seconds
        .unwrap_or(BREAK_GLASS_DEFAULT_TTL_SECS)
        .clamp(BREAK_GLASS_MIN_TTL_SECS, BREAK_GLASS_MAX_TTL_SECS) as i32;
    let admin = require_tenant_admin(&state)?;
    let actor = actor.as_str().to_string();
    let rec = admin
        .create_break_glass_request(&OrgId::from(org), body.reason.trim(), &actor, ttl)
        .await
        .map_err(|e| map_tenant_write_err("发起 break-glass 请求", e))?;
    Ok((StatusCode::CREATED, Json(rec.into())))
}

/// `GET /admin/tenants/{org}/break-glass`：列某 org 的 break-glass 请求（最近优先）。TenantScoped/Operate
/// （Owner 看本 org 待审，平台看自己请求状态）。
pub async fn list_break_glass_requests(
    State(state): State<AppState>,
    // 查看者身份（migration 0015）：决定 key 是否回显——仅回显给**原请求者本人**（actor == requested_by）。
    Extension(viewer): Extension<crate::admin_auth::AdminActor>,
    Path(org): Path<String>,
) -> Result<Json<Vec<BreakGlassView>>, AdminError> {
    let admin = require_tenant_admin(&state)?;
    let rows = admin
        .list_break_glass_requests(&OrgId::from(org))
        .await
        .map_err(|e| map_tenant_write_err("列出 break-glass 请求", e))?;
    let viewer = viewer.as_str();
    Ok(Json(
        rows.into_iter()
            .map(|r| BreakGlassView::from_for_viewer(r, viewer))
            .collect(),
    ))
}

/// 审批/拒绝共用：能力门 `ApproveBreakGlass`（仅 Owner）+ org 谓词（F45）已由中间件保证，handler 只落库。
/// 仅作用于 **pending** 行（store `WHERE status='pending'`）；非 pending/不存在 → 404（不可重复决断）。
async fn decide_break_glass(
    state: AppState,
    actor: crate::admin_auth::AdminActor,
    org: String,
    id: String,
    approve: bool,
) -> Result<Json<BreakGlassView>, AdminError> {
    let admin = require_tenant_admin(&state)?;
    let id = id.trim();
    let actor = actor.as_str().to_string();
    let rec = admin
        .decide_break_glass_request(&OrgId::from(org), id, approve, &actor)
        .await
        .map_err(|e| map_tenant_write_err(if approve { "审批" } else { "拒绝" }, e))?;
    match rec {
        Some(r) => Ok(Json(r.into())),
        None => Err(AdminError::with_status(
            StatusCode::NOT_FOUND,
            format!("break-glass 请求 {id} 不存在或非 pending（不可重复审批/拒绝）。"),
        )),
    }
}

/// `POST /admin/tenants/{org}/break-glass/{id}/approve`：租户 Owner 同意——开启 TTL 限时窗口。
/// 能力 `ApproveBreakGlass`=仅 Owner（平台含超管够不着，consent 须来自租户）。
pub async fn approve_break_glass_request(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path((org, id)): Path<(String, String)>,
) -> Result<Json<BreakGlassView>, AdminError> {
    decide_break_glass(state, actor, org, id, true).await
}

/// `POST /admin/tenants/{org}/break-glass/{id}/deny`：租户 Owner 拒绝一个 pending 请求。能力同审批。
pub async fn deny_break_glass_request(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path((org, id)): Path<(String, String)>,
) -> Result<Json<BreakGlassView>, AdminError> {
    decide_break_glass(state, actor, org, id, false).await
}

/// 吊销出参。
#[derive(Debug, Serialize)]
pub struct DeletedBreakGlassResponse {
    pub id: String,
    pub note: String,
}

/// `DELETE /admin/tenants/{org}/break-glass/{id}`：提前终止一个 pending/approved 请求（Owner 撤回同意 /
/// 平台撤回请求）。TenantScoped/Operate（access-reducing 故放宽）。不存在/已终态 → 404。
pub async fn revoke_break_glass_request(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path((org, id)): Path<(String, String)>,
) -> Result<Json<DeletedBreakGlassResponse>, AdminError> {
    let admin = require_tenant_admin(&state)?;
    let id = id.trim();
    let actor = actor.as_str().to_string();
    let hit = admin
        .revoke_break_glass_request(&OrgId::from(org), id, &actor)
        .await
        .map_err(|e| map_tenant_write_err("吊销 break-glass 请求", e))?;
    if !hit {
        return Err(AdminError::with_status(
            StatusCode::NOT_FOUND,
            format!("break-glass 请求 {id} 不存在或已是终态。"),
        ));
    }
    Ok(Json(DeletedBreakGlassResponse {
        id: id.to_string(),
        note: "已吊销，break-glass 窗口立即关闭（平台不再可读本 org 内容）。".to_string(),
    }))
}
