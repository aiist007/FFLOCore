//! `fflocore-tenancy` —— L5 租户身份持久化层（P2a 脊柱地基）。
//!
//! **边界纪律（tech-doc §1.3）**：本 crate 是**零-TZ** crate —— 依赖图里**没有任何 `tensorzero*`**，
//! 只产中立领域结构 + SQL；`sqlx` / `chrono` 是普通依赖（非 TZ 类型）。「只有 fflocore-kernel 碰 TZ」不破。
//!
//! 落地内容（architecture §5.1 / §5.2 / §5.5）：
//!   - 租户层级 `Organization→Team→Project→VirtualKey` + 治理对象表桩（Budget / AuditLog / RoutePolicy）。
//!   - **行级隔离单一收口** [`OrgScope`]：握一个 [`OrgId`](fflocore_types::OrgId)，经它的每个查询强制
//!     `WHERE org_id` —— 越权防线集中一处审计（F5.4 High）。
//!   - 根句柄 [`TenantStore`]：建租户 + **鉴权入口** [`find_virtual_key_by_hash`](TenantStore::find_virtual_key_by_hash)
//!     （唯一不带 org 的查询，因 org 上下文正由该解析确立）。
//!
//! 迁移内嵌于 `migrations/`（`sqlx::migrate!()` 编译期嵌入二进制、启动期幂等应用）。

pub mod hash;
pub mod model;
pub mod store;

pub use hash::hash_key;
pub use model::{
    AuditLogRow, BreakGlassRequest, GenerationJob, JoinCode, NewExternalEvent, NewGenerationJob,
    OrgAdminCredential, OrgProfileRow, Organization, Project, Team, VirtualKey,
};
pub use store::{AuditFilter, JoinRedeemError, OrgScope, ProfilePutError, TenantStore};

// P2b.5：供 audit crate 与触库测试以 `fflocore_tenancy::OrgId` 触达隔离收口的根 id 类型
//（与 `store.scope(OrgId)` 调用面对齐；fflocore-types 的 newtype，零额外依赖）。
// `TeamId` 一并 re-export，供审计触库测试构造 CRUD 目标 id（同源 newtype）。
pub use fflocore_types::{OrgId, TeamId};

use thiserror::Error;

/// 租户层错误基座：各方法用 `?` 收敛 sqlx 错误；越权 / 层级约束违反单列一类，便于上层 403 决策。
#[derive(Debug, Error)]
pub enum TenancyError {
    /// 底层数据库错误（连接 / 约束 / 解码）。
    #[error("数据库错误: {0}")]
    Db(#[from] sqlx::Error),
    /// 迁移应用失败。
    #[error("迁移错误: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    /// 越权或层级约束违反：如把 project 挂到他租户的 team（写侧隔离防线）。
    #[error("越权或层级约束违反: {0}")]
    CrossTenant(String),
    /// 预算层级和约束违反：子层预算之和超出父层，或父层预算小于现有子层之和。
    #[error("预算层级约束违反: {0}")]
    BudgetConstraint(String),
}

impl TenancyError {
    /// 是否为「资源冲突」类错误（上层可映射 409）：越权/层级约束违反，或唯一约束冲突
    /// （如重复 id）。sqlx 错误码检测收口在本 crate（gateway 不依赖 sqlx）。其余（连接/解码/迁移）
    /// 为服务端错误（502/500）。
    pub fn is_conflict(&self) -> bool {
        match self {
            TenancyError::CrossTenant(_) => true,
            TenancyError::Db(e) => e
                .as_database_error()
                .is_some_and(|d| d.is_unique_violation()),
            TenancyError::Migrate(_) | TenancyError::BudgetConstraint(_) => false,
        }
    }

    /// 是否为「预算层级和约束违反」（上层可映射 422 Unprocessable Entity）。
    pub fn is_budget_constraint(&self) -> bool {
        matches!(self, TenancyError::BudgetConstraint(_))
    }

    /// 是否为**暂态**依赖故障（连接超时 / IO 断 / 连接池关闭）——即「DB 一时不可达」、重试/自愈可恢复，
    /// 区别于确定性失败（认证错、库不存在、schema/迁移不匹配）。启动期据此区分「依赖抖动 → 降级起、
    /// 不 crash-loop」vs「配置坏 → fail-fast」（F0/P0-4）。sqlx 错误分类收口本 crate（gateway 不依赖 sqlx）。
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            TenancyError::Db(
                sqlx::Error::Io(_) | sqlx::Error::PoolTimedOut | sqlx::Error::PoolClosed
            )
        )
    }
}
