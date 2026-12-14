//! L0 控制面 admin handlers —— 按领域拆分为子模块（纯文件移动，无逻辑变更）。
//!
//! 各子模块承载一组 axum handler（签名不变，经本模块 `pub use` 重导出，故 `admin::<handler>` 路径不变）：
//! - [`discovery`] provider 发现向导 + reload
//! - [`retention`] 内容留存 / genmedia / BYOK 覆盖
//! - [`finance`] 账本只读（usage/logs/cost）+ 对账 + 审计读
//! - [`catalog`] 模型与供应商目录 + 草稿应用
//! - [`routing`] 路由策略 / 语义降本 / 条件规则
//! - [`tenancy`] 组织树 / 租户 CRUD / vkey 签发
//! - [`limits`] 分层预算 + 限流 / 缓存视图
//! - [`credentials`] 供应商 / per-org 凭证槽
//! - [`rbac`] whoami / 租户管理凭证 / break-glass 审批
//! - [`clientconfig`] Claude Desktop / Codex / Claude Code 3p 配置
//! - [`network`] 局域网 HTTPS 域名一键同步（本机网卡 IP 探测 + Cloudflare DNS 写入）
//!
//! 共享核心（[`AdminError`]、配置写串行锁 `CONFIG_WRITE_LOCK`、审计 helper）留在本模块，
//! 子模块经 `use super::*` 取用。

use axum::{
    Extension, Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use fflocore_audit::{AuditEvent, AuditResult};
use fflocore_config::{ByokMode, GLOBAL_CREDENTIAL_SCOPE, SecretValue};
use fflocore_discovery::{
    Capability, CompileOptions, DiscoveryClient, DiscoveryReport, EffortLevel, NativePriceTable,
    PriceGap, ReasoningGap, Resolver, compile_chat_entries, compile_gemini_entries,
    compile_native_variants, native_price_gaps, price_coverage_gaps, reasoning_coverage_gaps,
};
use fflocore_metering::{BillingDimension, dimension_priceable};
use fflocore_providers::{MATRIX, ProviderKind, parse_native_variant_alias};
use fflocore_retention::{
    Bucket, Cursor, DedupQuery, DedupReport, ExportPage, ExportQuery, HeuristicFilter,
    MAX_EXCLUDE_REASONS, RecordMeta, RecordPage, RecordQuery, ReplayBundle, RetentionSummary,
    RetentionTier, RetentionTierPolicy, SummaryQuery,
};
use fflocore_tenancy::model::{BudgetScope, ResetWindow};
use fflocore_tenancy::{AuditFilter, OrgId};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::state::{AppState, ReloadError, RetentionConfigSnapshot};

/// 配置写串行锁（审计 HIGH：config-file RMW lost-update + routing 回滚踩踏 + per-org 策略 ArcSwap RMW）。
/// 所有「读配置文件 → 改 → [`atomic_write_config`] → reload → 换 ArcSwap 槽」的 admin 变更须串行持此锁：
/// 否则两个并发写读到同一原文、后写的 rename 静默吞掉前写；routing 失败回滚还会用旧快照覆盖中途提交的写。
/// 进程级单锁——配置变更是稀有 admin 操作、写同一组文件；跨副本共享文件一致性不在本锁范畴（各副本本地配置）。
static CONFIG_WRITE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// 同步落一条**全局** admin 审计（`org_id=None`）。`actor` 由 [`admin_authz`](crate::admin_auth::admin_authz)
/// 预算后经 `Extension<AdminActor>` 注入（ADR 0015 D5）：平台动作 `<admin_actor>:<role>`（如
/// `ops-admin:superadmin`，沿用 F2 格式）；租户动作 `tenant:<org>:<role>:<label>`（归因到客户公司+凭证）。
/// admin 面低频、不在热路；落库失败仅 warn 不阻断动作。
async fn audit_admin_action(
    state: &AppState,
    action: &str,
    target: Option<String>,
    result: AuditResult,
    actor: &str,
) {
    // 背叛遏制·侦测：高危基建变更发指标（独立于审计后端是否就绪，故先于落库）。
    if is_highrisk_admin_action(action) {
        metrics::counter!(fflocore_observability::names::ADMIN_HIGHRISK_CHANGE_TOTAL, "action" => action.to_string())
            .increment(1);
    }
    if let Some(audit) = state.audit() {
        let ev = AuditEvent {
            org_id: None,
            actor: actor.to_string(),
            action: action.to_string(),
            target,
            result,
        };
        if let Err(e) = audit.record(ev).await {
            tracing::warn!(error = %e, action, "admin 动作审计落库失败（动作已执行）");
        }
    }
}

/// 同步落一条**记到目标组织名下**的 admin 审计（`org_id=Some(org)`）——用于**所有 org 定向的特权动作**：
/// `retention.delete`（整组织/单 trace 删除）、`retention.tier_change`/`retention.mining_optin_change`
/// （留存档位/挖掘 opt-in）、`byok.override_change`、`routing.*`（mode/policy/语义阈值/分类/条件规则，
/// **经 [`audit_routing_action`] 分流**：真租户记本函数、`default` 平台回落策略记全局）、
/// `budget.set`、`org.create`/`org.rename`。区别 [`audit_admin_action`] 的全局 `org_id=None`（那条留给
/// `kernel.reload` / `provider.*` / `credential.{set,delete}_global` 等不属任何单组织的平台级动作）。
///
/// 注：vkey 与 org 管理凭证、break-glass 的生命周期 CRUD **不**走本函数——它们由 tenancy store 的
/// `audit_in_tx` 在**同一事务**内落 org 维审计（动作与审计一起提交/回滚，强一致），无需在 handler 重复落。
///
/// 为什么要分开：org 维审计检索是 `WHERE org_id=$org` 精确过滤，全局行（org_id NULL）永不匹配，
/// 控制台又只有 org-scoped 审计入口——若把「删除某组织内容」记成全局行，该组织审计页便看不到这次删除，
/// 与「每次删除均落审计、可被遗忘权履约检索」相悖。记到目标组织名下即在该组织审计轨迹中可见。
async fn audit_org_action(
    state: &AppState,
    org: &str,
    action: &str,
    target: Option<String>,
    result: AuditResult,
    actor: &str,
) {
    // 背叛遏制·侦测：高危基建变更发指标（org 定向路径同样覆盖，如 per-org 凭证写 / routing 真租户策略）。
    if is_highrisk_admin_action(action) {
        metrics::counter!(fflocore_observability::names::ADMIN_HIGHRISK_CHANGE_TOTAL, "action" => action.to_string())
            .increment(1);
    }
    if let Some(audit) = state.audit() {
        let ev = AuditEvent {
            org_id: Some(org.to_string()),
            actor: actor.to_string(),
            action: action.to_string(),
            target,
            result,
        };
        if let Err(e) = audit.record(ev).await {
            tracing::warn!(error = %e, action, org, "org 定向 admin 动作审计落库失败（动作已执行）");
        }
    }
}

/// 高危控制面变更分类（ADR 0014 背叛遏制·侦测控制）：判定某审计动作是否属**全租户爆炸半径**的基建
/// 变更——provider（接入/路由/删除）、routing（mode/策略/语义/条件）、凭证（平台+per-org BYOK 写删）、
/// genmedia 平台 key、`byok`（数据驻留覆盖，超管强权）、reload、限流。命中即发 `ADMIN_HIGHRISK_CHANGE_TOTAL`
/// 指标供 PromQL 实时告警「谁动了基建」（operator 近超管但靠侦测控制遏制背叛，见 ADR 0014）。
/// org/team/project/vkey/budget 等单租户结构动作**不**计（爆炸半径限于单租户、非 operator 背叛主向量）。
/// `.preview` 后缀动作（dry-run 只读预览,如 `provider.apply.preview`）**不**计——没动基建,计入即告警噪音
/// 稀释真实「谁动了基建」信号;预览仍走审计落库(谁在预览什么可追溯),仅豁免本指标。
fn is_highrisk_admin_action(action: &str) -> bool {
    if action.ends_with(".preview") {
        return false;
    }
    action.starts_with("provider")
        || action.starts_with("routing")
        || action.starts_with("credential")
        || action.starts_with("genmedia")
        || action.starts_with("byok")
        || action.starts_with("ratelimit")
        || action.contains("reload")
        // 局域网 HTTPS 域名同步（改外部 DNS，能让流量指向任意 IP，爆炸半径同 provider/credential 写）。
        || action.starts_with("network")
}

/// 路由动作的审计归属选择器。路由端点 `/admin/routing/{org}` 用 `{org}=="default"`
/// （[`DEFAULT_ROUTING_ORG`]）作哨兵，表示**无 `org_id` 的平台级回落策略**（作用于所有未配专属策略的
/// 租户）——它不属任何单租户，故记**全局**（`org_id=None`，与 `provider.routing` 按 alias、`kernel.reload`
/// 同档）；`{org}` 为**真租户**时才经 [`audit_org_action`] 记到该租户名下，使其路由变更在该 org 审计页可见。
///
/// 为何必须分流（codex P2）：`create_org` 未保留 `default` 这个 id，若把默认路由审计记成
/// `org_id="default"`，一个 id 恰为 `default` 的真租户便能经 `GET /admin/audit/default` 越权读到平台级
/// 默认路由审计轨迹。`default` 仅在路由域是哨兵；retention/budget/org 等不重载它，故只此一处需分流。
async fn audit_routing_action(
    state: &AppState,
    org: &str,
    action: &str,
    target: Option<String>,
    result: AuditResult,
    actor: &str,
) {
    if org == DEFAULT_ROUTING_ORG {
        audit_admin_action(state, action, target, result, actor).await;
    } else {
        audit_org_action(state, org, action, target, result, actor).await;
    }
}

/// 控制面错误信封（带状态码）：发现子系统 fail-open（仅装配级错误→500），热重载分级（未配置→409 / 重建失败→502）。
#[derive(Debug)]
pub struct AdminError {
    pub(crate) status: StatusCode,
    pub(crate) message: String,
    /// 响应体 `error.type`（机器可辨）。默认 `"admin_error"`；特定语义错误（如 P5.2a 未 opt-in）设专属码。
    pub(crate) code: &'static str,
    /// 可选结构化附注（响应体 `error.details`）：给调用方**机器可读**的决策依据，免去解析中文散文。
    /// 现用于删凭证的 `credential_in_use`——回该槽实际被哪些模型引用，控制台据此二次确认并原样回带。
    pub(crate) details: Option<serde_json::Value>,
}

impl AdminError {
    /// 装配级内部错误（500）：发现子系统的种子库装配 / 客户端构建失败。
    pub(crate) fn internal(message: String) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message,
            code: "admin_error",
            details: None,
        }
    }

    /// 指定状态码（热重载分级用）。
    pub(crate) fn with_status(status: StatusCode, message: String) -> Self {
        Self {
            status,
            message,
            code: "admin_error",
            details: None,
        }
    }

    /// 指定状态码 + 专属错误码（响应体 `error.type`，机器可辨）。P5.2a 未 opt-in = `mining_not_opted_in`。
    pub(crate) fn with_code(status: StatusCode, code: &'static str, message: String) -> Self {
        Self {
            status,
            message,
            code,
            details: None,
        }
    }

    /// 挂结构化附注（响应体 `error.details`）。
    pub(crate) fn with_details(mut self, details: serde_json::Value) -> Self {
        self.details = Some(details);
        self
    }
}

impl IntoResponse for AdminError {
    fn into_response(self) -> Response {
        let mut err = json!({"message": self.message, "type": self.code});
        if let Some(details) = self.details {
            err["details"] = details;
        }
        (self.status, Json(json!({ "error": err }))).into_response()
    }
}

mod catalog;
mod clientconfig;
mod credentials;
mod discovery;
// 企业 P1（plan W4/W5，契约 D3/D5）：join code 管理 + 组织策略档案。
mod enterprise;
mod finance;
mod limits;
mod network;
mod rbac;
mod retention;
mod routing;
mod tenancy;
pub use catalog::*;
pub use clientconfig::*;
pub use credentials::*;
pub use discovery::*;
pub use enterprise::*;
pub use finance::*;
pub use limits::*;
pub use network::*;
pub use rbac::*;
pub use retention::*;
pub use routing::*;
pub use tenancy::*;

#[cfg(test)]
mod tests;
