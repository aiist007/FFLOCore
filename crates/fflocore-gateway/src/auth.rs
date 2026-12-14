//! P2a.2 租户鉴权 / 解析：入站 VirtualKey → SHA-256 → 租户上下文。
//!
//! 链路（L0 热路径）：ingress 取出 VirtualKey 明文 → [`hash_key`] → [`TenantResolver::resolve`]
//! → 命中 [`TenantContext`]（org/team/project + allowed_models）或被拒（无此键 / 停用 / 后端故障）。
//!
//! **热路径缓存**（risk High「鉴权热路径延迟」）：[`DbTenantResolver`] 以 moka TTL 缓存按 `key_hash`
//! 收口查库，避免每请求一次 PG 往返；正/负结果都缓存（负缓存挡无效 key 刷库），并发同 key 的查库被
//! `try_get_with` 合并为一次（防缓存击穿）。TTL 到期重查 —— 故停用 / 改白名单有「至多一个 TTL」的传播
//! 延迟（对内网关可接受，TTL 默认 30s）；后端故障 **不入缓、不放行**（fail-closed）。
//!
//! **凭证红线**：全程只见 `key_hash`，明文不入缓存键、不入日志；真实 provider key 在 KMS（P2a.3/P2b.4）。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use moka::future::Cache;

use fflocore_tenancy::model::VirtualKey;
use fflocore_tenancy::{TenantStore, hash_key};
use fflocore_types::{OrgId, ProjectId, TeamId, VirtualKeyId};

/// 解析结果（含负缓存）的存活时长**默认值**：最多陈旧这么久。对内网关取较短值，让停用 / 白名单变更快速生效。
/// 生产经 `FFLOCORE_AUTH_CACHE_TTL_SECS` 覆盖（[`DbTenantResolver::with_ttl`]）；本常量仅作默认 / 测试装配用。
const CACHE_TTL: Duration = Duration::from_secs(30);
/// 缓存容量上限（按 `key_hash` 计），超出按 LRU 淘汰。内部租户键基数有限，留足余量。
const CACHE_CAPACITY: u64 = 16_384;

/// 鉴权成功的产物：本次请求的租户上下文。注入下游归因 tag（org/team/project）；
/// P2a.3 再据此经 `TenantCredentials.resolve` 解析真实上游凭证。
#[derive(Debug, Clone)]
pub struct TenantContext {
    pub org_id: OrgId,
    pub team_id: TeamId,
    pub project_id: ProjectId,
    pub virtual_key_id: VirtualKeyId,
    /// 模型白名单。**空 = 不限制**（放行任意模型）；非空 = 精确白名单（成员才放行）。
    pub allowed_models: Arc<Vec<String>>,
}

impl TenantContext {
    /// 该 VirtualKey 是否获准调用 `model`。空白名单语义见字段注释（空 = 放行全部）。
    pub fn allows_model(&self, model: &str) -> bool {
        self.allowed_models.is_empty() || self.allowed_models.iter().any(|m| m == model)
    }
}

impl From<&VirtualKey> for TenantContext {
    fn from(vk: &VirtualKey) -> Self {
        Self {
            org_id: vk.org_id.clone(),
            team_id: vk.team_id.clone(),
            project_id: vk.project_id.clone(),
            virtual_key_id: vk.id.clone(),
            allowed_models: Arc::new(vk.allowed_models.clone()),
        }
    }
}

/// 鉴权失败分类（由 ingress 映射到 HTTP 401/403/503）。
#[derive(Debug)]
pub enum AuthError {
    /// 无此 key（明文哈希后查无对应行）→ 401。
    Invalid,
    /// key 存在但已停用 → 403。
    Disabled,
    /// 鉴权后端（PG）不可用 → 503（**不静默放行**：配了租户库即 fail-closed）。
    Backend(String),
}

/// 入站 VirtualKey → 租户上下文的解析器（抽象）。
///
/// 抽象的意义：让 ingress 的 401/403 映射可**离线 mock 单测**，与内核 `dyn ReliabilityKernel` 同构
/// （既有架构既用此法隔离 TZ 做 L0 单测）。生产实现 [`DbTenantResolver`] 走 PG + TTL 缓存。
#[async_trait]
pub trait TenantResolver: Send + Sync {
    /// 解析 VirtualKey 明文 → 上下文；区分无效 / 停用 / 后端故障（[`AuthError`]）。
    async fn resolve(&self, raw_key: &str) -> Result<TenantContext, AuthError>;

    /// 审计 R4：失效鉴权缓存。admin 改 vkey 状态（停用 / 启用）/ 白名单 / 删除后调用，使撤销**即时生效**，
    /// 不必等一个 TTL（此前停用一把泄漏 key 后仍有 ≤30s 续访问窗口）。默认 no-op（mock / 无缓存解析器）；
    /// [`DbTenantResolver`] 清**整个** moka 缓存——admin 操作罕见、缓存基数小（≤16k），清一次仅触发一轮
    /// 按需重查，换取撤销零传播延迟。缓存键是 `key_hash`、admin 只知 `vkey_id`，故整清比按键失效更稳。
    fn invalidate_all(&self) {}
}

/// 生产解析器：[`TenantStore`]（行级隔离存取）+ moka TTL 缓存收口按 `key_hash` 查库。
pub struct DbTenantResolver {
    store: TenantStore,
    /// `key_hash → 命中行`；`None` = 负缓存（查无此键）。`Arc` 免每次命中克隆白名单 `Vec`。
    cache: Cache<String, Option<Arc<VirtualKey>>>,
}

impl DbTenantResolver {
    /// 以租户存取层装配（默认 TTL [`CACHE_TTL`] / 容量）。`store` 内部即 `Arc<PgPool>`，`clone` 廉价。
    pub fn new(store: TenantStore) -> Self {
        Self::with_ttl(store, CACHE_TTL)
    }

    /// 同 [`new`](Self::new) 但显式指定缓存 TTL（生产经 `FFLOCORE_AUTH_CACHE_TTL_SECS` 注入——撤销/改
    /// 白名单的最大传播延迟可调；env 解析侧已夹于 `[1, 86400]`（拒 `0` 与越界大值，防 moka `time_to_live`
    /// 越上限 panic——codex 复核 #155），此处不再二次校验）。
    pub fn with_ttl(store: TenantStore, ttl: Duration) -> Self {
        let cache = Cache::builder()
            .max_capacity(CACHE_CAPACITY)
            .time_to_live(ttl)
            .build();
        Self { store, cache }
    }
}

#[async_trait]
impl TenantResolver for DbTenantResolver {
    async fn resolve(&self, raw_key: &str) -> Result<TenantContext, AuthError> {
        let key_hash = hash_key(raw_key);

        // try_get_with：并发同 key 的查库合并为一次（防击穿）；`Ok(None)` 也入缓（负缓存）；
        // 仅 `Err`（后端故障）不入缓、原样上抛 → fail-closed。
        let store = self.store.clone();
        let lookup_hash = key_hash.clone();
        let cached = self
            .cache
            .try_get_with(key_hash, async move {
                store
                    .find_virtual_key_by_hash(&lookup_hash)
                    .await
                    .map(|opt| opt.map(Arc::new))
            })
            .await
            .map_err(|e| AuthError::Backend(e.to_string()))?;

        match cached {
            None => Err(AuthError::Invalid),
            Some(vk) if vk.disabled => Err(AuthError::Disabled),
            Some(vk) => Ok(TenantContext::from(vk.as_ref())),
        }
    }

    /// 审计 R4：清整个 moka 缓存（正/负命中全失效）。下次 `resolve` 重新查库 → 停用 / 改白名单即时生效。
    fn invalidate_all(&self) {
        self.cache.invalidate_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 手搓上下文（`TenantContext` 无时间戳字段，故免 chrono；`From<&VirtualKey>` 由触库测试覆盖）。
    fn ctx(allowed: &[&str]) -> TenantContext {
        TenantContext {
            org_id: OrgId("acme".into()),
            team_id: TeamId("eng".into()),
            project_id: ProjectId("proj".into()),
            virtual_key_id: VirtualKeyId("vk1".into()),
            allowed_models: Arc::new(allowed.iter().map(|s| s.to_string()).collect()),
        }
    }

    #[test]
    fn allows_model_empty_allowlist_permits_any() {
        let c = ctx(&[]);
        assert!(c.allows_model("anything"), "空白名单 = 不限制（放行全部）");
        assert!(c.allows_model("gpt-4o"));
    }

    #[test]
    fn allows_model_nonempty_is_exact_allowlist() {
        let c = ctx(&["chain", "gpt-4o"]);
        assert!(c.allows_model("chain"), "白名单成员放行");
        assert!(c.allows_model("gpt-4o"));
        assert!(!c.allows_model("claude-x"), "非成员拒绝");
    }
}
