//! admin handlers —— 企业 P1（plan W4/W5，契约 D3/D5）：join code 管理与组织策略档案。
//!
//! - join code：签发（明文只此一次，同 vkey 纪律）/ 元数据列表（无明文/hash）/ 吊销。
//! - org profile：整份校验替换（revision 单调 + `expected_revision` 乐观锁）/ 读（默认档案 revision=1）。
//!
//! 鉴权：路由按 `Operate` 能力 + `TenantScoped` 范围**显式登记**（`admin_auth::required_access` /
//! `route_scope`，未登记 fail-closed——plan 三、表细节）。审计：store 层同事务落
//! `org.joincode.create/revoke`、`org.profile.put`（actor = admin actor）。

use axum::{
    Extension, Json,
    extract::{Path, State},
    http::StatusCode,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::*;
use fflocore_tenancy::model::JoinCode;

// ─────────────────────── join code（契约 D3）───────────────────────

/// `expires_in` 允许区间（秒）：1 小时 – 90 天（契约 D3 建议，Q1 签认）。UI 默认 604800（7 天）。
pub const JOIN_CODE_EXPIRES_MIN_SECS: i64 = 3600;
pub const JOIN_CODE_EXPIRES_MAX_SECS: i64 = 777_6000;

#[derive(Debug, Deserialize)]
pub struct CreateJoinCodeRequest {
    pub team_id: String,
    pub project_id: String,
    /// 空缺省 = 不限模型——**沿用 vkey 既有语义**，UI 须明示这是「全部允许」而非「默认限制」（plan D4）。
    #[serde(default)]
    pub allowed_models: Vec<String>,
    #[serde(default)]
    pub label: String,
    /// 整数秒；越界/非整数 → 400（契约 D3：有效期闭集）。
    pub expires_in: i64,
}

#[derive(Debug, Serialize)]
pub struct IssuedJoinCodeResponse {
    pub id: String,
    pub team_id: String,
    pub project_id: String,
    pub allowed_models: Vec<String>,
    pub label: String,
    pub created_at: String,
    pub expires_at: String,
    /// ⚠️ 明文只此返回一次；服务端仅存 hash。**绝不**出现在列表/详情出参。
    pub code: String,
    pub note: String,
}

/// 列表/详情出参视图（[`JoinCode`] 元数据 + 计算状态；**结构上无明文/hash 位**）。
#[derive(Debug, Serialize)]
pub struct JoinCodeView {
    pub id: String,
    pub team_id: String,
    pub project_id: String,
    pub allowed_models: Vec<String>,
    pub label: String,
    pub created_by: String,
    pub created_at: String,
    pub expires_at: String,
    pub used_at: Option<String>,
    pub revoked_at: Option<String>,
    /// 历史关联（不因 vkey 停用清空）：丢响应恢复流程按它定位孤儿席位（契约 D4）。
    pub used_by_vkey_id: Option<String>,
    /// pending / used / revoked / expired（判定序 revoked → used → expired，契约 D3）。
    pub status: &'static str,
}

impl From<JoinCode> for JoinCodeView {
    fn from(c: JoinCode) -> Self {
        let status = c.status(Utc::now());
        Self {
            id: c.id,
            team_id: c.team_id.0,
            project_id: c.project_id.0,
            allowed_models: c.allowed_models,
            label: c.label,
            created_by: c.created_by,
            created_at: c.created_at.to_rfc3339(),
            expires_at: c.expires_at.to_rfc3339(),
            used_at: c.used_at.map(|t| t.to_rfc3339()),
            revoked_at: c.revoked_at.map(|t| t.to_rfc3339()),
            used_by_vkey_id: c.used_by_vkey_id,
            status,
        }
    }
}

/// `POST /admin/tenants/{org}/join-codes` —— 签发一次性席位接入码（201 + 明文只此一次）。
pub async fn create_join_code(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path(org): Path<String>,
    Json(req): Json<CreateJoinCodeRequest>,
) -> Result<(StatusCode, Json<IssuedJoinCodeResponse>), AdminError> {
    require_non_empty("team_id", &req.team_id)?;
    require_non_empty("project_id", &req.project_id)?;
    if !(JOIN_CODE_EXPIRES_MIN_SECS..=JOIN_CODE_EXPIRES_MAX_SECS).contains(&req.expires_in) {
        return Err(AdminError::with_status(
            StatusCode::BAD_REQUEST,
            format!(
                "expires_in 须为整数秒且在 [{JOIN_CODE_EXPIRES_MIN_SECS}, {JOIN_CODE_EXPIRES_MAX_SECS}]（1 小时 – 90 天）。"
            ),
        ));
    }
    let admin = require_tenant_admin(&state)?;
    let actor = actor.as_str().to_string();
    let (code, plaintext) = admin
        .create_join_code(
            &OrgId::from(org),
            req.team_id.trim(),
            req.project_id.trim(),
            &req.allowed_models,
            req.label.trim(),
            req.expires_in,
            &actor,
        )
        .await
        .map_err(|e| map_tenant_write_err("签发接入码", e))?;
    Ok((
        StatusCode::CREATED,
        Json(IssuedJoinCodeResponse {
            id: code.id,
            team_id: code.team_id.0,
            project_id: code.project_id.0,
            allowed_models: code.allowed_models,
            label: code.label,
            created_at: code.created_at.to_rfc3339(),
            expires_at: code.expires_at.to_rfc3339(),
            code: plaintext,
            note: "接入码明文只此返回一次,请经安全渠道交付使用方;服务端仅存 hash、无法再取。\
                   兑换一次后即失效;吊销不会停用已兑换出的席位 Key。"
                .to_string(),
        }),
    ))
}

/// `GET /admin/tenants/{org}/join-codes` —— 元数据列表（状态 + `used_by_vkey_id`；无明文/hash）。
pub async fn list_join_codes(
    State(state): State<AppState>,
    Extension(_actor): Extension<crate::admin_auth::AdminActor>,
    Path(org): Path<String>,
) -> Result<Json<Vec<JoinCodeView>>, AdminError> {
    let admin = require_tenant_admin(&state)?;
    let codes = admin
        .list_join_codes(&OrgId::from(org))
        .await
        .map_err(|e| map_tenant_write_err("接入码列表", e))?;
    Ok(Json(codes.into_iter().map(JoinCodeView::from).collect()))
}

/// `DELETE /admin/tenants/{org}/join-codes/{code}` —— 吊销（幂等；已吊销 → 200 现状）。
pub async fn revoke_join_code(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path((org, code_id)): Path<(String, String)>,
) -> Result<Json<Value>, AdminError> {
    let admin = require_tenant_admin(&state)?;
    let actor = actor.as_str().to_string();
    let hit = admin
        .revoke_join_code(&OrgId::from(org.clone()), code_id.trim(), &actor)
        .await
        .map_err(|e| map_tenant_write_err("吊销接入码", e))?;
    if !hit {
        // 他租户 / 不存在 / 已吊销三分不可辨（store 幂等口径）→ 无信息泄露的 404。
        return Err(AdminError::with_status(
            StatusCode::NOT_FOUND,
            format!("接入码 {code_id} 不存在于 org {org}（或已吊销）。"),
        ));
    }
    Ok(Json(json!({
        "id": code_id,
        "status": "revoked",
        "note": "已吊销;未兑换的接入码即刻失效。已兑换出的席位 Key 不受影响——丢响应恢复须先停用 used_by_vkey_id 指向的席位再重签(契约 D4)。"
    })))
}

// ─────────────────────── org profile（契约 D5）───────────────────────

/// 策略档案正文校验（契约 D5）：客户端白名单的服务端对齐面。错误为一句**人读**理由（进 400 文案）。
///
/// - 顶层键集 ⊆ `schemaVersion,memory,positions,audit`，必需 `schemaVersion == 1`；
///   `org/seat/providers` 等客户端可认识的段名**不由本协议生成**（身份走 whoami/join，不进共享档案）。
/// - `memory`：`distillation.{enabled,exportable}`（布尔，对齐 `@fflo/memory` OrgMemoryPolicy 字段面）。
/// - `positions`：字符串数组（缺缺席合法；`[]` = 明确拒装全部——是治理声明不是空操作）。
/// - `audit`：六键闭集；`payload` ∈ {`sandbox-denied@1`,`events@1`}；`families` 非空且 ⊆ 服务端已实现族
///   `{sandbox-denied}`；`endpoint` 绝对 URL 无 userinfo/query/fragment，https-only **回环例外**
///   （host ∈ {127.0.0.1, localhost, [::1]} 可用 http，契约 v1.1，与桌面 `isLoopbackHost` 对齐）；
///   `intervalSeconds` ∈ [60,86400]、`maxFactsPerRun` ∈ [1,1000]——**服务端拒越界，客户端才夹紧**
///   （两种输入处理，不互为镜像，plan D5）；`chainIdentity`：sandbox-denied@1 → none，events@1 →
///   none/seq-hash@1。
/// - 秘密前缀扫描（sk_/jc_/mk_/bg_）：**辅助面**——拦已知形状的凭据误入共享文档，不承诺穷尽。
pub(crate) fn validate_org_profile_document(doc: &Value) -> Result<(), String> {
    const KNOWN_SECTIONS: [&str; 4] = ["schemaVersion", "memory", "positions", "audit"];
    let Some(obj) = doc.as_object() else {
        return Err("档案正文必须是 JSON 对象".to_string());
    };
    let unknown: Vec<&String> = obj
        .keys()
        .filter(|k| !KNOWN_SECTIONS.contains(&k.as_str()))
        .collect();
    if !unknown.is_empty() {
        return Err(format!(
            "档案正文有本版不认识的顶层键（{}）；认识：{}",
            unknown
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join("、"),
            KNOWN_SECTIONS.join("、")
        ));
    }
    match obj.get("schemaVersion") {
        Some(Value::Number(n)) if n.as_i64() == Some(1) => {}
        _ => return Err("schemaVersion 必填且当前只接受整数 1".to_string()),
    }
    if let Some(mem) = obj.get("memory") {
        let Some(mem) = mem.as_object() else {
            return Err("memory 段必须是对象".to_string());
        };
        for (k, v) in mem {
            if k != "distillation" {
                return Err(format!("memory 段不认识的键：{k}（允许：distillation）"));
            }
            let Some(d) = v.as_object() else {
                return Err("memory.distillation 必须是对象".to_string());
            };
            for (dk, dv) in d {
                if dk != "enabled" && dk != "exportable" {
                    return Err(format!(
                        "memory.distillation 不认识的键：{dk}（允许：enabled、exportable）"
                    ));
                }
                if !dv.is_boolean() {
                    return Err(format!("memory.distillation.{dk} 必须是布尔"));
                }
            }
        }
    }
    if let Some(pos) = obj.get("positions") {
        let Some(list) = pos.as_array() else {
            return Err("positions 段必须是字符串数组（[] 表示拒装全部岗位）".to_string());
        };
        for (i, p) in list.iter().enumerate() {
            if p.as_str().map(str::is_empty).unwrap_or(true) {
                return Err(format!("positions[{i}] 必须是非空字符串"));
            }
        }
    }
    if let Some(audit) = obj.get("audit") {
        validate_org_audit_section(audit)?;
    }
    // 秘密前缀扫描（辅助面，契约 D5）：已知凭证前缀不进共享文档。
    let text = doc.to_string();
    for prefix in ["sk_", "jc_", "mk_", "bg_"] {
        if text.contains(prefix) {
            return Err(format!(
                "档案正文含疑似凭证前缀（{prefix}…）——凭据只进密钥库,绝不进组织策略档案"
            ));
        }
    }
    Ok(())
}

/// audit 段六键闭集与联动校验（与客户端 `resolveOrgAuditPolicy` 逐条对齐，服务端从拒不夹紧）。
fn validate_org_audit_section(audit: &Value) -> Result<(), String> {
    const AUDIT_KEYS: [&str; 6] = [
        "payload",
        "endpoint",
        "families",
        "intervalSeconds",
        "maxFactsPerRun",
        "chainIdentity",
    ];
    let Some(bag) = audit.as_object() else {
        return Err("audit 段必须是对象".to_string());
    };
    let unknown: Vec<&String> = bag
        .keys()
        .filter(|k| !AUDIT_KEYS.contains(&k.as_str()))
        .collect();
    if !unknown.is_empty() {
        return Err(format!(
            "audit 段有本版不认识的键（{}）；认识：{}",
            unknown
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join("、"),
            AUDIT_KEYS.join("、")
        ));
    }
    // payload（闭集不降级）：P1 服务端只实现 sandbox-denied@1 摄取；events@1 为 W6 上线后的切换位。
    let payload = bag.get("payload").and_then(Value::as_str).unwrap_or("");
    let payload = match payload {
        "sandbox-denied@1" => "sandbox-denied@1",
        "events@1" => "events@1",
        other => {
            return Err(format!(
                "audit.payload 须为 sandbox-denied@1 或 events@1（读到 {other:?}）"
            ));
        }
    };
    // endpoint：绝对 URL、无 userinfo/query/fragment（与客户端 auditEndpointShapeProblem 逐条对齐）。
    // 契约 v1.1 回环例外：host ∈ {127.0.0.1, localhost, [::1]} 时允许 http（dev 联调指向本机网关；
    // 与桌面 `isLoopbackHost` 闭集逐字对齐——去括号小写后三值），出本机仍 https-only。
    // userinfo/query/fragment 禁令对回环同样适用（凭据不入 URL / 不喂日志，与 scheme 正交）。
    let endpoint = bag
        .get("endpoint")
        .and_then(Value::as_str)
        .ok_or("audit.endpoint 必须是非空字符串")?;
    let url = url::Url::parse(endpoint).map_err(|_| "audit.endpoint 不是绝对 URL".to_string())?;
    let is_loopback = url
        .host_str()
        .map(|h| {
            let bare = h.to_lowercase();
            let bare = bare.trim_start_matches('[').trim_end_matches(']');
            bare == "127.0.0.1" || bare == "localhost" || bare == "::1"
        })
        .unwrap_or(false);
    match (url.scheme(), is_loopback) {
        ("https", _) => {}
        ("http", true) => {}
        (other, _) => {
            return Err(format!(
                "audit.endpoint 只认 https（回环 127.0.0.1/localhost/[::1] 可例外用 http）；读到 {other}"
            ));
        }
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("audit.endpoint 不许带 userinfo（凭据只走请求头）".to_string());
    }
    if url.query().is_some() {
        return Err("audit.endpoint 不许带查询串（会被任何一层日志记住）".to_string());
    }
    if url.fragment().is_some() {
        return Err("audit.endpoint 不许带片段".to_string());
    }
    // families：非空数组、逐项 ∈ **客户端六族正本**（`@fflo/audit` AUDIT_FAMILIES，契约 v1.2 勘误——
    // 本机采集族名为 `sandbox-denial`；注意与 events 信封 wire 名 `sandbox-denied` 是两个命名空间，
    // 见桌面 upload-events.ts 常量锚）。C4 联调教训：v1.1 校验器用错名集，服务端收下了客户端必拒的档案。
    const CLIENT_KNOWN_FAMILIES: [&str; 6] = [
        "tool-policy",
        "approval",
        "sandbox-denial",
        "egress-refusal",
        "usage",
        "tool-result",
    ];
    let families = bag
        .get("families")
        .and_then(Value::as_array)
        .ok_or("audit.families 必须是非空字符串数组")?;
    if families.is_empty() {
        return Err(
            "audit.families 是空数组——「什么都不推」该删掉整个 audit 段，而不是留空名单"
                .to_string(),
        );
    }
    for f in families {
        if !f
            .as_str()
            .is_some_and(|s| CLIENT_KNOWN_FAMILIES.contains(&s))
        {
            return Err(format!(
                "audit.families 里有本版不认识的族名（认识：{}）——客户端按设计整段拒收，不在服务端放行",
                CLIENT_KNOWN_FAMILIES.join("、")
            ));
        }
    }
    // 节流两维：类型错拒、越界拒（服务端拒 ≠ 客户端夹紧，plan D5）。
    for (key, lo, hi) in [
        ("intervalSeconds", 60i64, 86_400i64),
        ("maxFactsPerRun", 1i64, 1000i64),
    ] {
        if let Some(v) = bag.get(key) {
            let n = v.as_i64().ok_or(format!("audit.{key} 必须是整数"))?;
            if !(lo..=hi).contains(&n) {
                return Err(format!("audit.{key} 越界：允许 [{lo}, {hi}]，读到 {n}"));
            }
        }
    }
    // chainIdentity 联动：sandbox-denied@1 → none；events@1 → none/seq-hash@1。
    let chain = bag.get("chainIdentity").and_then(Value::as_str);
    match (payload, chain) {
        ("sandbox-denied@1", None | Some("none")) => {}
        ("events@1", None | Some("none") | Some("seq-hash@1")) => {}
        ("sandbox-denied@1", Some(other)) => Err(format!(
            "audit.chainIdentity={other:?} 与 payload=sandbox-denied@1 联动不符（只接受 none）"
        ))?,
        ("events@1", Some(other)) => Err(format!(
            "audit.chainIdentity={other:?} 不在允许范围（none、seq-hash@1）"
        ))?,
        _ => unreachable!("payload 闭集已判"),
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
pub struct PutOrgProfileRequest {
    /// 完整策略文档（整份替换，非补丁）。
    pub document: Value,
    /// 乐观锁：客户端上次见到的 revision；无行时须为 1（逻辑默认）。不符 → 409 revision_conflict。
    #[serde(default)]
    pub expected_revision: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct OrgProfileResponse {
    pub org_id: String,
    pub revision: i64,
    /// JSONB 正则化正文——同 revision 逐字节相同（契约 D5 可复现序列化）。
    pub document: Value,
    pub updated_at: String,
}

/// `GET /admin/tenants/{org}/profile` —— 读策略档案（无行 → 逻辑默认 revision=1，不入库）。
pub async fn get_org_profile(
    State(state): State<AppState>,
    Extension(_actor): Extension<crate::admin_auth::AdminActor>,
    Path(org): Path<String>,
) -> Result<Json<OrgProfileResponse>, AdminError> {
    let admin = require_tenant_admin(&state)?;
    let org_id = OrgId::from(org);
    let row = admin
        .get_org_profile(&org_id)
        .await
        .map_err(|e| map_tenant_write_err("策略档案读取", e))?;
    Ok(Json(match row {
        Some(r) => OrgProfileResponse {
            org_id: r.org_id.0,
            revision: r.revision,
            document: serde_json::from_str(&r.document)
                .map_err(|_| AdminError::internal("策略档案正文损坏".to_string()))?,
            updated_at: r.updated_at.to_rfc3339(),
        },
        // 逻辑默认档案：无岗位白名单、无上报要求——**可读 ≠ 治理已生效**（契约 D5）。
        None => OrgProfileResponse {
            org_id: org_id.0,
            revision: 1,
            document: json!({"schemaVersion": 1}),
            updated_at: "1970-01-01T00:00:00+00:00".to_string(),
        },
    }))
}

/// `PUT /admin/tenants/{org}/profile` —— 整份校验/替换（revision 单调 + 乐观锁，409 revision_conflict）。
/// **不允许客户端自定 revision**（契约 D5）；并发编辑经 `expected_revision` 条件保护。
pub async fn put_org_profile(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path(org): Path<String>,
    Json(req): Json<PutOrgProfileRequest>,
) -> Result<Json<OrgProfileResponse>, AdminError> {
    validate_org_profile_document(&req.document)
        .map_err(|reason| AdminError::with_status(StatusCode::BAD_REQUEST, reason))?;
    let admin = require_tenant_admin(&state)?;
    let actor = actor.as_str().to_string();
    // 紧凑序列化入库；读侧统一走 `document::text` 正则化输出（同 revision 逐字节相同）。
    let document_json = serde_json::to_string(&req.document)
        .map_err(|_| AdminError::internal("策略文档序列化失败".to_string()))?;
    let row = admin
        .put_org_profile(
            &OrgId::from(org),
            &document_json,
            req.expected_revision,
            &actor,
        )
        .await
        .map_err(|e| match e {
            fflocore_tenancy::ProfilePutError::Conflict { current } => {
                let hint = current
                    .map(|r| format!("当前 revision 为 {r}"))
                    .unwrap_or_else(|| {
                        "该组织尚无自定义档案（处于逻辑默认 revision 1）".to_string()
                    });
                AdminError::with_code(
                    StatusCode::CONFLICT,
                    "revision_conflict",
                    format!("策略档案已被他人更新（{hint}）；请重新 GET 后带上其 revision 再试。"),
                )
            }
            fflocore_tenancy::ProfilePutError::Db(e) => {
                tracing::warn!(error = %e, "org_profile 写入失败");
                AdminError::with_status(
                    StatusCode::BAD_GATEWAY,
                    "策略档案写入失败（已记录）。".to_string(),
                )
            }
        })?;
    Ok(Json(OrgProfileResponse {
        org_id: row.org_id.0,
        revision: row.revision,
        document: serde_json::from_str(&row.document)
            .map_err(|_| AdminError::internal("策略档案正文损坏".to_string()))?,
        updated_at: row.updated_at.to_rfc3339(),
    }))
}
