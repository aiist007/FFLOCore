//! RBAC Step 2a（ADR 0015 归属轴）—— **租户级管理凭证**解析：入站 admin bearer → SHA-256 →
//! 命中 `org_admin_credential` 行 → [`TenantPrincipal`]`{ org_id, role, label }`。
//!
//! 这是「管理面凭证绑 org」的解析侧，与数据面 [`crate::auth`] 的 `VirtualKey → TenantContext` **同构**
//! （同一 `hash_key` 约定、同款 moka TTL 缓存收口查库、整清失效零传播延迟），但解析出的是 **(org, 功能
//! 角色)** 而非推理白名单。鉴权中间件 [`crate::admin_auth::admin_authz`] 据它把租户凭证强制约束在自己
//! 的 org（修 F45）、并按能力表判路由。
//!
//! **两层凭证（ADR 0015 D1）**：平台 env token（[`crate::admin_auth::AdminTokens`]，跨租户、我方运维）
//! 先于本解析器命中；只有平台 token / break-glass 都不命中时才查本租户凭证（避免给平台 token 加一次 DB
//! 往返）。本解析器**只**认租户侧功能角色（auditor/operator/owner）——库层 CHECK 已挡越权角色，此处
//! `role_from_str` 再防御性拒绝任何非这几档（含 superadmin），杜绝租户凭证拿到平台强权。
//!
//! **凭证红线**：全程只见 `key_hash`，明文不入缓存键、不入日志（同 [`crate::auth`]）。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use moka::future::Cache;

use fflocore_tenancy::model::OrgAdminCredential;
use fflocore_tenancy::{TenantStore, hash_key};
use fflocore_types::OrgId;

use crate::admin_auth::AdminRole;

/// 缓存默认 TTL（撤销最大传播延迟）。管理凭证低频，取与数据面同量级的短值；撤销另有即时整清兜底。
const CACHE_TTL: Duration = Duration::from_secs(30);
/// 缓存容量上限（按 `key_hash` 计）。管理凭证基数远小于 vkey，留足余量。
const CACHE_CAPACITY: u64 = 4_096;

/// 鉴权成功的产物：本次 admin 请求的**租户主体**。`org_id` 用于 org 谓词（强制 path org == 本 org，修
/// F45）；`role` 走能力表判定；`label` 进审计 actor（`tenant:<org>:<role>:<label>`，D5）。
#[derive(Debug, Clone)]
pub struct TenantPrincipal {
    pub org_id: OrgId,
    pub role: AdminRole,
    pub label: String,
}

/// 把 DB `role` 文本映射为租户侧功能角色。**只认** auditor/operator/**owner**（Step 2b 纳入租户最高
/// 权 Tenant-Owner）——`superadmin` 与任何未知值一律 `None`（防御纵深：库层 CHECK 已挡，此处再拒，确保租户
/// 凭证**永不**解析出**平台**强权角色 superadmin）。注：owner 是**租户**最高权（无 GDPR/BYOK/routing 等平台
/// 强权，routing 仍平台专属），属合法租户角色，与 superadmin 有本质区别。
fn role_from_str(s: &str) -> Option<AdminRole> {
    match s {
        "auditor" => Some(AdminRole::Auditor),
        "operator" => Some(AdminRole::Operator),
        "owner" => Some(AdminRole::Owner),
        _ => None,
    }
}

/// 入站 admin bearer → 租户主体的解析器（抽象，便于离线 mock 单测，同 [`crate::auth::TenantResolver`]）。
#[async_trait]
pub trait AdminCredentialResolver: Send + Sync {
    /// 解析 presented 明文 → [`TenantPrincipal`]；无此凭证 / 已停用 / 角色非法 / 后端故障一律 `None`
    /// （fail-closed：解析不出租户主体即由中间件落 401，绝不放行）。
    async fn resolve(&self, raw_key: &str) -> Option<TenantPrincipal>;

    /// 失效解析缓存。吊销租户管理凭证后调用，使撤销**即时生效**（不必等一个 TTL）。默认 no-op（mock）。
    fn invalidate_all(&self) {}
}

/// 生产解析器：[`TenantStore`] + moka TTL 缓存收口按 `key_hash` 查 `org_admin_credential`（同
/// [`crate::auth::DbTenantResolver`] 范式：正/负缓存、`try_get_with` 防击穿、后端故障不入缓 fail-closed）。
pub struct DbAdminCredentialResolver {
    store: TenantStore,
    /// `key_hash → 命中行`；`None` = 负缓存（查无此凭证）。`Arc` 免每次命中克隆。
    cache: Cache<String, Option<Arc<OrgAdminCredential>>>,
}

impl DbAdminCredentialResolver {
    /// 以租户存取层装配（默认 TTL [`CACHE_TTL`]）。
    pub fn new(store: TenantStore) -> Self {
        Self::with_ttl(store, CACHE_TTL)
    }

    /// 同 [`new`](Self::new) 但显式指定缓存 TTL（与数据面共用 `FFLOCORE_AUTH_CACHE_TTL_SECS` 注入值；
    /// env 解析侧已夹于 `[1, 86400]`，此处不再二次校验）。
    pub fn with_ttl(store: TenantStore, ttl: Duration) -> Self {
        let cache = Cache::builder()
            .max_capacity(CACHE_CAPACITY)
            .time_to_live(ttl)
            .build();
        Self { store, cache }
    }
}

#[async_trait]
impl AdminCredentialResolver for DbAdminCredentialResolver {
    async fn resolve(&self, raw_key: &str) -> Option<TenantPrincipal> {
        let key_hash = hash_key(raw_key);

        // try_get_with：并发同 key 查库合并为一次（防击穿）；`Ok(None)` 入负缓；仅 `Err`（后端故障）
        // 不入缓、上抛后下方 `.ok().flatten()` 收敛为 None（fail-closed，绝不放行）。
        let store = self.store.clone();
        let lookup_hash = key_hash.clone();
        let cached = self
            .cache
            .try_get_with(key_hash, async move {
                store
                    .find_admin_credential_by_hash(&lookup_hash)
                    .await
                    .map(|opt| opt.map(Arc::new))
            })
            .await
            .ok()
            .flatten();

        let cred = cached?;
        if cred.disabled {
            return None;
        }
        // 角色非法（含 superadmin / 未知）→ None（防御纵深，绝不让租户凭证拿到平台强权）。
        let role = role_from_str(&cred.role)?;
        Some(TenantPrincipal {
            org_id: cred.org_id.clone(),
            role,
            label: cred.label.clone(),
        })
    }

    /// 清整个 moka 缓存（正/负命中全失效）。下次 `resolve` 重新查库 → 吊销即时生效。
    fn invalidate_all(&self) {
        self.cache.invalidate_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_from_str_accepts_only_tenant_roles() {
        assert_eq!(role_from_str("auditor"), Some(AdminRole::Auditor));
        assert_eq!(role_from_str("operator"), Some(AdminRole::Operator));
        // finance 角色已移除（并入 operator 看钱 + auditor 只读监督）→ 不再解析。
        assert_eq!(role_from_str("finance"), None, "finance 角色已移除");
        // Step 2b：owner 是合法**租户**最高权角色（非平台强权）。
        assert_eq!(
            role_from_str("owner"),
            Some(AdminRole::Owner),
            "租户 owner 合法"
        );
        // 租户凭证**永不**解析出**平台**强权角色 superadmin（防御纵深）。
        assert_eq!(role_from_str("superadmin"), None, "租户无 superadmin");
        assert_eq!(role_from_str(""), None);
        assert_eq!(role_from_str("admin"), None);
        assert_eq!(role_from_str("Operator"), None, "大小写敏感");
    }

    /// mock 解析器：固定返回一个租户主体（用于中间件 org 谓词 / 能力门的离线单测）。
    pub struct StaticAdminCredResolver {
        pub token: String,
        pub principal: TenantPrincipal,
    }

    #[async_trait]
    impl AdminCredentialResolver for StaticAdminCredResolver {
        async fn resolve(&self, raw_key: &str) -> Option<TenantPrincipal> {
            (raw_key == self.token).then(|| self.principal.clone())
        }
    }

    #[tokio::test]
    async fn static_resolver_matches_only_exact_token() {
        let r = StaticAdminCredResolver {
            token: "tenant-tok".into(),
            principal: TenantPrincipal {
                org_id: OrgId("acme".into()),
                role: AdminRole::Operator,
                label: "ops-team".into(),
            },
        };
        assert!(r.resolve("tenant-tok").await.is_some());
        assert!(r.resolve("wrong").await.is_none());
        let p = r.resolve("tenant-tok").await.unwrap();
        assert_eq!(p.org_id, OrgId("acme".into()));
        assert_eq!(p.role, AdminRole::Operator);
        assert_eq!(p.label, "ops-team");
    }
}
