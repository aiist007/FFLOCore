//! `fflocore-audit` —— L6 append-only actor 审计（kernel-free，仿 `fflocore-metering` sink 范式）。
//!
//! **写入语义 = 同步落库强保证**（区别 metering 的 fire-and-forget）：[`AuditSink::record`] 返回
//! `Result`，被审计动作落库后才返回、失败上传播 —— 管理面低频、不在推理热路，合规可断言。
//!
//! **append-only 双防御**：本 crate **不暴露任何 update/delete**（Rust 层）；DB 层由迁移 0005 的
//! `BEFORE UPDATE/DELETE` 触发器兜底（连 owner 也挡）。审计写经 tenancy 行级隔离收口：
//! org-scoped 事件走 [`OrgScope::record_audit`](fflocore_tenancy::OrgScope)，全局 admin 事件
//!（`org_id = None`）走 [`TenantStore::record_global_audit`](fflocore_tenancy::TenantStore)。

use async_trait::async_trait;
use fflocore_tenancy::{AuditFilter, AuditLogRow, OrgId, TenantStore};

/// 审计结果三态：成功 / 被拒（鉴权失败等）/ 出错（含原因）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuditResult {
    Ok,
    Denied,
    Error(String),
}

impl AuditResult {
    /// 落库的 `result` 列规范串（与检索/报表对齐；`Error` 的原因不入此列、仅作类别）。
    pub fn as_str(&self) -> &str {
        match self {
            Self::Ok => "ok",
            Self::Denied => "denied",
            Self::Error(_) => "error",
        }
    }
}

/// 一条审计事件（中立、kernel-free）。`org_id = None` = 全局 admin 动作（落 `org_id NULL`）。
#[derive(Debug, Clone)]
pub struct AuditEvent {
    /// 归属租户；`None` = 全局 admin 动作（不属于任何单租户，如内核重载 / provider 接入）。
    pub org_id: Option<String>,
    /// 动作执行者标识（admin token 标识 / 租户 CRUD 调用方传入）。
    pub actor: String,
    /// 动作名，如 `kernel.reload` / `provider.add` / `team.create`。
    pub action: String,
    /// 动作目标，如 team_id / vkey_id / provider base_url；无明确目标时 `None`。
    pub target: Option<String>,
    /// 结果三态。
    pub result: AuditResult,
}

/// 审计落库错误（同步语义：调用方据此决定是否让被审计动作失败）。
#[derive(Debug, thiserror::Error)]
#[error("audit error: {0}")]
pub struct AuditError(pub String);

/// 审计落库出口（同步、可断言）。**绝不暴露 update/delete**（append-only 不变量）；
/// 读侧 [`Self::list_audit`] 只检索、不破坏 append-only。
#[async_trait]
pub trait AuditSink: Send + Sync {
    /// 同步落一条审计；失败 `Err`（合规语义：审计本就应能阻断动作）。
    async fn record(&self, ev: AuditEvent) -> Result<(), AuditError>;

    /// 读侧：检索某租户审计行（org-scoped 行级隔离、时间倒序），供 auditor 只读端点（RBAC，ADR 0009）。
    /// 默认 `Err`（mock / 无读后端）；生产 [`DbAuditSink`] 经 tenancy 隔离收口 `OrgScope::list_audit` 实现。
    /// append-only 不变量只禁 update/delete —— 读不破坏它。
    async fn list_audit(
        &self,
        org: &OrgId,
        filter: AuditFilter,
        limit: i64,
    ) -> Result<Vec<AuditLogRow>, AuditError> {
        let _ = (org, filter, limit);
        Err(AuditError("audit read backend not configured".to_string()))
    }
}

/// 生产实现：经 tenancy 行级隔离收口落库（org-scoped → `record_audit`、全局 → `record_global_audit`）。
pub struct DbAuditSink {
    store: TenantStore,
}

impl DbAuditSink {
    pub fn new(store: TenantStore) -> Self {
        Self { store }
    }
}

#[async_trait]
impl AuditSink for DbAuditSink {
    async fn record(&self, ev: AuditEvent) -> Result<(), AuditError> {
        let res = ev.result.as_str();
        let r = match &ev.org_id {
            // org-scoped：经 OrgScope 强制 `WHERE/INSERT org_id`（调用方无从写他租户行）。
            Some(org) => {
                self.store
                    .scope(OrgId::from(org.clone()))
                    .record_audit(&ev.actor, &ev.action, ev.target.as_deref(), res)
                    .await
            }
            // 全局 admin：唯一不带 org 的审计写（org_id NULL）。
            None => {
                self.store
                    .record_global_audit(&ev.actor, &ev.action, ev.target.as_deref(), res)
                    .await
            }
        };
        r.map_err(|e| AuditError(e.to_string()))
    }

    /// 经 tenancy 行级隔离收口检索本租户审计（`WHERE org_id` 强制隔离，调用方无从读他租户）。
    async fn list_audit(
        &self,
        org: &OrgId,
        filter: AuditFilter,
        limit: i64,
    ) -> Result<Vec<AuditLogRow>, AuditError> {
        self.store
            .scope(org.clone())
            .list_audit(filter, limit)
            .await
            .map_err(|e| AuditError(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 离线单测：`AuditEvent` 构造（全局事件 org=None）+ `AuditResult` 规范串映射。
    #[test]
    fn audit_event_builds_and_result_str() {
        let glob = AuditEvent {
            org_id: None,
            actor: "admin".into(),
            action: "kernel.reload".into(),
            target: None,
            result: AuditResult::Ok,
        };
        assert!(glob.org_id.is_none(), "全局 admin 事件 org_id=None");
        assert_eq!(glob.result.as_str(), "ok");
        assert_eq!(AuditResult::Denied.as_str(), "denied");
        assert_eq!(AuditResult::Error("boom".into()).as_str(), "error");
    }
}
