//! `CachingBackend` —— moka TTL 缓存包壳（仿 `DbTenantResolver`）。
//!
//! 持 `Arc<dyn SecretBackend>`（非泛型）以消除 gateway 装配处的类型擦除二义。
//! 撤销 key 至多陈旧一个 TTL（对内私有化可接受，见设计稿 D6）。
use crate::{SecretBackend, SecretsError};
use async_trait::async_trait;
use fflocore_config::SecretValue;
use fflocore_types::OrgId;
use moka::future::Cache;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// 缓存后端：按 org 缓存已解析的 slot map，TTL 到期自然刷新。
pub struct CachingBackend {
    inner: Arc<dyn SecretBackend>,
    cache: Cache<String, Arc<HashMap<String, SecretValue>>>,
}

impl CachingBackend {
    /// 包裹一个内层后端，按 `ttl` 缓存解析结果。
    pub fn new(inner: Arc<dyn SecretBackend>, ttl: Duration) -> Self {
        Self {
            inner,
            cache: Cache::builder().time_to_live(ttl).build(),
        }
    }

    /// 失效全部缓存条目：控制台写入**全局**共享 key 后调用——全局层影响所有 org，故须整体失效，
    /// 让下一次 `resolve_all` 立刻读到新值（不等一个 TTL）。moka `invalidate_all` 即时生效。
    pub fn invalidate_all(&self) {
        self.cache.invalidate_all();
    }
}

#[async_trait]
impl SecretBackend for CachingBackend {
    async fn resolve_all(&self, org: &OrgId) -> Result<HashMap<String, SecretValue>, SecretsError> {
        let key = org.as_str().to_string();
        if let Some(v) = self.cache.get(&key).await {
            return Ok((*v).clone());
        }
        let fresh = self.inner.resolve_all(org).await?;
        self.cache.insert(key, Arc::new(fresh.clone())).await;
        Ok(fresh)
    }

    async fn resolve_own(&self, org: &OrgId) -> Result<HashMap<String, SecretValue>, SecretsError> {
        // own 与 effective 是不同解析语义（自有 vs 全局⊕自有），须分键缓存绝不共用缓存项。
        // `own/` 前缀含 `/`（org slug 禁路径分隔符，见 vault slug 校验），故与 effective 的裸 org 键不可能撞。
        let key = format!("own/{}", org.as_str());
        if let Some(v) = self.cache.get(&key).await {
            return Ok((*v).clone());
        }
        let fresh = self.inner.resolve_own(org).await?;
        self.cache.insert(key, Arc::new(fresh.clone())).await;
        Ok(fresh)
    }

    async fn health_check(&self) -> Result<(), SecretsError> {
        self.inner.health_check().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SecretBackend, SecretsError};
    use async_trait::async_trait;
    use fflocore_config::SecretValue;
    use fflocore_types::OrgId;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Counting {
        hits: AtomicUsize,
    }
    #[async_trait]
    impl SecretBackend for Counting {
        async fn resolve_all(
            &self,
            org: &OrgId,
        ) -> Result<HashMap<String, SecretValue>, SecretsError> {
            self.hits.fetch_add(1, Ordering::SeqCst);
            let mut m = HashMap::new();
            m.insert("k".into(), SecretValue::new(format!("v-{}", org.as_str())));
            Ok(m)
        }
        async fn health_check(&self) -> Result<(), SecretsError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn caches_per_org_and_dedups() {
        let inner = Arc::new(Counting {
            hits: AtomicUsize::new(0),
        });
        let c = CachingBackend::new(
            inner.clone() as Arc<dyn SecretBackend>,
            std::time::Duration::from_secs(30),
        );
        let o = OrgId::from("acme".to_string());
        assert_eq!(c.resolve_all(&o).await.unwrap()["k"].expose(), "v-acme");
        let _ = c.resolve_all(&o).await.unwrap();
        assert_eq!(inner.hits.load(Ordering::SeqCst), 1, "第二次应命中缓存");
    }
}
