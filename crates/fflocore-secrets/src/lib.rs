//! `fflocore-secrets` —— 上游凭证后端抽象（kernel-free）。0 明文 key 入日志。
//!
//! 提供 [`SecretBackend`] trait + 三实现：
//! - [`FileBackend`]：收编现有 `TenantCredentials`（启动时全量载入内存）。
//! - `VaultBackend`：真接 HashiCorp Vault KV v2（Task 3 填）。
//! - `CachingBackend`：moka TTL 缓存包壳（Task 4 填）。
use async_trait::async_trait;
use fflocore_config::SecretValue;
use fflocore_types::OrgId;
use std::collections::HashMap;

mod cache;
mod file;
mod vault;

pub use cache::CachingBackend;
pub use file::FileBackend;
pub use vault::{
    ReqwestVaultHttp, VaultBackend, VaultHttp, validate_org_slug, validate_vault_addr_scheme,
};

/// 凭证后端错误。`Debug`/`Display` 均**不含** url/token（0 明文红线）。
#[derive(Debug, thiserror::Error)]
pub enum SecretsError {
    #[error("secrets backend error: {0}")]
    Backend(String),
    #[error("invalid org slug")]
    InvalidOrg,
}

/// 上游凭证后端。返回该 org 全部 slot；无凭证 → 空 map（非 `Err`）。
#[async_trait]
pub trait SecretBackend: Send + Sync {
    /// 解析该 org 全部 slot 凭证（**含全局共享层 ⊕ 租户专属**，见
    /// [`TenantCredentials::resolve_effective`](fflocore_config::TenantCredentials::resolve_effective)）；
    /// 该 org 无任何凭证 → 空 map（非 `Err`）。
    async fn resolve_all(&self, org: &OrgId) -> Result<HashMap<String, SecretValue>, SecretsError>;
    /// 仅该 org **自有**凭证（**排除** `[__global__]` 全局共享层）。BYOK 强制（数据驻留口径）据此判定
    /// 「该租户是否真有自备凭证」——靠全局共享层撑起的非空**不算**自备，否则强制模式会被全局回落配置
    /// 静默绕过。默认 == [`resolve_all`](Self::resolve_all)（无全局层概念的后端如 [`VaultBackend`] 二者
    /// 等价，仅取 `<prefix>/<org>`）；[`FileBackend`] 覆写为排除全局层。
    async fn resolve_own(&self, org: &OrgId) -> Result<HashMap<String, SecretValue>, SecretsError> {
        self.resolve_all(org).await
    }
    /// 后端可达性 + **凭据可用性**探活（**诊断用**）。
    ///
    /// ⚠️ **刻意不接进 `/readyz`**（2026-10-03 裁决：宁可带病干活）。接上去等于让网关的就绪状态**依赖
    /// Vault** —— Vault 一抖副本就被编排器摘掉，本来能服务的请求也服务不了；而当前的设计是**故意**把
    /// Vault 放在关键路径之外（只在热路径 cache miss 时被查，取不到回落 env fallback）。
    /// 所以它是**运维/集成测试用的诊断入口**，不是就绪判据。要改这条得先改那段设计，别顺手接上去。
    ///
    /// 实现方注意：探活要能回答「**我们这把凭据现在还能用吗**」，而不是只回答「后端进程还活着吗」
    /// —— Vault 的 `/sys/health` 免鉴权、对 token 状态无感，单看它会永远报健康。
    async fn health_check(&self) -> Result<(), SecretsError>;
}

/// 可写凭证后端（控制台落盘全局共享 key）。与只读 [`SecretBackend`] 分离：Vault 等托管后端
/// 不必实现（其密钥由运维侧 Vault 工具管理，控制台不直写）。仅 [`FileBackend`] 配了文件路径时实现。
///
/// **0 明文红线**：实现绝不把密钥值写进日志/错误串；[`list_global`](Self::list_global) **只返 slot 名**。
#[async_trait]
pub trait WritableSecretBackend: Send + Sync {
    /// 设置一条全局共享凭证（已存在同 slot 则覆盖）+ 立即落盘。未配文件路径 → `Err`。
    async fn set_global(&self, slot: &str, secret: SecretValue) -> Result<(), SecretsError>;
    /// 删除一条全局凭证 + 落盘；返回是否确有删除（端点据此 200/404）。未配文件路径 → `Err`。
    async fn delete_global(&self, slot: &str) -> Result<bool, SecretsError>;
    /// 列全局已配 slot 名（**只名不值**）。
    async fn list_global(&self) -> Result<Vec<String>, SecretsError>;

    /// 设置一条**某 org 专属**凭证（per-org BYOK 覆盖；已存在同 slot 则覆盖）+ 立即落盘。未配文件路径 → `Err`。
    /// **保留作用域守卫**：`org == __global__` 或非法 slug → `Err(InvalidOrg)`（防经 per-org 路径篡改全局共享层）。
    async fn set_for_org(
        &self,
        org: &str,
        slot: &str,
        secret: SecretValue,
    ) -> Result<(), SecretsError>;
    /// 删除某 org **一条**专属凭证 + 落盘；返回是否确有删除（端点据此 200/404）。同守卫保留作用域 / slug。
    async fn delete_for_org(&self, org: &str, slot: &str) -> Result<bool, SecretsError>;
    /// 列某 org **自有** slot 名（**只名不值**，排除全局共享层）。同守卫保留作用域 / slug。
    async fn list_for_org(&self, org: &str) -> Result<Vec<String>, SecretsError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_error_display_is_stable() {
        let e = SecretsError::InvalidOrg;
        assert_eq!(format!("{e}"), "invalid org slug");
    }
}
