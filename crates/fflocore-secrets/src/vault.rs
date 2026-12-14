//! `VaultBackend` —— 真接 HashiCorp Vault KV v2 + org slug 校验（防路径注入越权）。
//!
//! 0 明文红线：传输错误经 [`reqwest::Error::without_url`] 剥 url；非 2xx 错误串只含 status
//! 数字，**不含** addr/token（仿 P2b.6 `ReqwestPoster` 教训）。
use crate::{SecretBackend, SecretsError};
use async_trait::async_trait;
use fflocore_config::SecretValue;
use fflocore_types::OrgId;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Vault HTTP 抽象（便于离线注入 mock；仿 P2b.6 `HttpPoster`/`ReqwestPoster`）。
#[async_trait]
pub trait VaultHttp: Send + Sync {
    /// 回 `(status, body)`。传输错误返回**已脱敏**字符串（经 `without_url`，无 url/token）。
    async fn get(&self, url: &str, token: &str) -> Result<(u16, String), String>;
}

/// 生产实现：`reqwest` GET + `X-Vault-Token` header。
pub struct ReqwestVaultHttp {
    client: reqwest::Client,
}

impl ReqwestVaultHttp {
    /// 新建（rustls）。**有界超时**：Vault 在热路径 cache miss 时被查；若连上后卡住，
    /// 须及时超时 → `SecretsError` → `resolve_credentials` 回落 env fallback，**不在网关推理超时外无限挂**
    /// （codex 复核 P2：无超时会拖死请求、fail-open 形同虚设）。
    ///
    /// **禁跟随重定向**（SSRF / token 外泄红线，审计 P0-3）：`get()` 发 `X-Vault-Token`（**自定义**头，
    /// reqwest 默认只剥 `Authorization`/`Cookie`，绝不剥它）。若 Vault 地址被劫持 / 误配返 30x 重定向到
    /// 攻击者主机，跟随即把 token（全租户 KV 强权）重发给攻击者。Vault KV API 永不需重定向 → `Policy::none()`。
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(2))
            .timeout(std::time::Duration::from_secs(3))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("reqwest client 应可构建（默认 rustls）");
        Self { client }
    }
}

impl Default for ReqwestVaultHttp {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl VaultHttp for ReqwestVaultHttp {
    async fn get(&self, url: &str, token: &str) -> Result<(u16, String), String> {
        let resp = self
            .client
            .get(url)
            .header("X-Vault-Token", token)
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?;
        let status = resp.status().as_u16();
        let body = resp.text().await.map_err(|e| e.without_url().to_string())?;
        Ok((status, body))
    }
}

/// org slug 白名单 `[A-Za-z0-9_-]+`，拒空/路径分隔符。
///
/// 防 Vault 路径注入越权：`OrgId` 是无约束 `String`，裸拼进
/// `GET /v1/{mount}/data/{prefix}/{org}` 时含 `/`/`?`/`..` 的 org_id 会改写路径、
/// 读到他租户 secret（多租户隔离越权，codex P2④）。
///
/// 字符集与 org-id 命名空间（`create_org` 不限大小写）及留存 S3 key 净化
/// （`sink.rs`/`ingress.rs` 均允 `[A-Za-z0-9_-]`）对齐——否则大写 org（如 `FFLO`）
/// 能建、能落 S3，却独独用不了 per-org BYOK 凭证。大写 ASCII 字母无路径分隔语义，纵深防御不削弱。
pub fn validate_org_slug(s: &str) -> Result<(), SecretsError> {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        Ok(())
    } else {
        Err(SecretsError::InvalidOrg)
    }
}

/// 校验 Vault 地址传输安全（F1）：**非本机一律强制 https**，否则 `X-Vault-Token`（Vault 访问令牌、
/// 可读全租户上游 key）会随 `http` 明文上网。用 URL parser 取 host（非字符串前缀，避免端口 / 路径 /
/// 嵌入凭证误判）；仅 `localhost`/`127.0.0.1`/`::1` 允 `http`（本机 dev / CI，无网络暴露）。返回 `Err`
/// 时调用方应 fail-fast；错误串**不含 addr**（可能携嵌入凭证，守 0 明文红线）。
pub fn validate_vault_addr_scheme(addr: &str) -> Result<(), SecretsError> {
    let url = reqwest::Url::parse(addr)
        .map_err(|_| SecretsError::Backend("FFLOCORE_VAULT_ADDR 无法解析为 URL".to_string()))?;
    match url.scheme() {
        "https" => Ok(()),
        // host_str()：IPv6 带方括号（如 `[::1]`），故两种写法都允。
        "http"
            if matches!(
                url.host_str().unwrap_or(""),
                "localhost" | "127.0.0.1" | "::1" | "[::1]"
            ) =>
        {
            Ok(())
        }
        "http" => Err(SecretsError::Backend(
            "FFLOCORE_VAULT_ADDR 非本机却用 http：Vault token 将明文传输，必须 https（fail-fast）"
                .to_string(),
        )),
        other => Err(SecretsError::Backend(format!(
            "FFLOCORE_VAULT_ADDR scheme 不支持: {other}（仅 https，或本机 http）"
        ))),
    }
}

/// 续期余量：剩余 TTL 少于它就去续一把。**会被 `ttl/2` 夹住**（见 [`TokenState::needs_renewal`]）——
/// 短 TTL 的 token 不能套用固定 5 分钟，否则每个请求都在续期。
const RENEW_MARGIN: Duration = Duration::from_secs(300);

/// 续期（或学 TTL）失败后的退避：别对着 Vault 猛敲。
///
/// 两个失败场景共用它：① `renew-self` 失败；② 连 `lookup-self` 都失败（Vault 不可达）。后者尤其要退避
/// —— 否则 Vault 一抖，**每个** cache miss 请求都会先敲一次 lookup，把抖动放大成风暴。
const TOKEN_RETRY_BACKOFF: Duration = Duration::from_secs(30);

/// 进程内记住这把 token 的寿命与可续性：`lookup-self` 学一次，续期成功后更新。
#[derive(Debug, Clone, Copy)]
struct TokenState {
    /// 上次已知的**总** TTL —— 用来算余量（见 [`Self::needs_renewal`]）。
    ttl: Duration,
    /// 到期时刻。用**进程内单调钟**（`Instant`）而不是墙上时间：系统时钟被回拨/校准时，
    /// 按墙钟算出来的「还剩多久」会跳，而 token 的寿命在 Vault 那边是单调走的。
    expires_at: Instant,
    /// Vault 说这把 token 可续吗。**不可续的不去试**（root token、各类 non-renewable token）——
    /// 试了只会每次都拿一个错误回来，还会把告警刷满。
    renewable: bool,
    /// 上次失败后的退避截止（`None` = 没在退避）。
    retry_after: Option<Instant>,
}

impl TokenState {
    fn new(ttl: Duration, renewable: bool, now: Instant) -> Self {
        Self {
            ttl,
            expires_at: now + ttl,
            renewable,
            retry_after: None,
        }
    }

    /// 「什么都别做」的占位状态：**还没学到 TTL**，且在退避窗内。
    ///
    /// 存在的理由：`lookup-self` 失败时也得记下「刚试过、先别试了」—— 而记这件事需要一个状态。
    /// 语义上它等价于「未知 + 不可续 + 退避中」，三个判据都指向「什么都别做」，正是想要的。
    fn unknown_backing_off(now: Instant) -> Self {
        Self {
            ttl: Duration::ZERO,
            expires_at: now,
            renewable: false,
            retry_after: Some(now + TOKEN_RETRY_BACKOFF),
        }
    }

    fn in_backoff(&self, now: Instant) -> bool {
        self.retry_after.is_some_and(|t| now < t)
    }

    /// 现在该去续期吗？**纯函数**（好测）：可续 + 不在退避 + 剩余低于余量。
    ///
    /// 余量取 `min(margin, ttl / 2)`：固定 5 分钟对「TTL 只有 60 秒」的 token 意味着**每个请求都该续**
    /// —— 那是把保护写成了风暴。取一半则保证「最多提前一半寿命去续」，短 TTL 也稳。
    fn needs_renewal(&self, now: Instant, margin: Duration) -> bool {
        if !self.renewable || self.in_backoff(now) {
            return false;
        }
        self.expires_at.saturating_duration_since(now) < margin.min(self.ttl / 2)
    }
}

/// token 维护的进程内状态 + 防重入。
///
/// **不用 `tokio::sync::Mutex`**：本 crate 的主依赖里没有 tokio（只有 dev），为一把锁把 tokio 拉进生产
/// 依赖图不划算。改成「短锁 + `AtomicBool`」：锁只在读写状态的两个瞬间持有、**绝不跨 await**；
/// 并发请求同时发现「该续了」时，`renewing` 只放一个去敲 Vault，其余**直接用旧 token 继续干活**
/// —— 旧 token 此刻还没过期，这正是「续不上就用旧的撑」这条设计的底气。
#[derive(Default)]
struct TokenKeeper {
    state: Mutex<Option<TokenState>>,
    renewing: AtomicBool,
}

/// [`VaultBackend::ensure_fresh_token`] 这一步要做什么：先算出来（持锁），再去做（不持锁）。
enum TokenPlan {
    /// 什么都不用做（刚学过还在寿命内 / 在退避 / 不可续 / 已有别的请求在续）。
    Idle,
    /// 还不知道 TTL：去 `lookup-self` 学一次。
    Learn,
    /// 快到点了：去 `renew-self`。
    Renew,
}

/// 从 `lookup-self` 的响应体取 `(总 TTL 秒, 可续?)`。
///
/// 结构：`{"data": {"ttl": 2764799, "renewable": true, ...}}`。取不到就返回 `None` —— **不猜**：
/// 猜「可续」会去敲一个必然失败的端点，猜「不可续」会静默放弃续期，两种都比「不知道」更糟。
fn parse_lookup_self(body: &str) -> Option<(u64, bool)> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let data = v.get("data")?;
    let ttl = data.get("ttl")?.as_u64()?;
    let renewable = data.get("renewable")?.as_bool()?;
    Some((ttl, renewable))
}

/// 从 `renew-self` 的响应体取 `(新 TTL 秒, 可续?)`。
///
/// 结构与 `lookup-self` **不同**：续期回的是 `{"auth": {"lease_duration": 2764800, "renewable": true}}`。
/// `lease_duration` 取不到时退回 `auth.ttl`（不同 Vault 版本措辞有别）；两个都没有就返回 `None`
/// （调用方保留旧状态，不把已知信息改坏）。
fn parse_renew_self(body: &str) -> Option<(u64, bool)> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let auth = v.get("auth")?;
    let ttl = auth
        .get("lease_duration")
        .or_else(|| auth.get("ttl"))?
        .as_u64()?;
    let renewable = auth
        .get("renewable")
        .and_then(|b| b.as_bool())
        .unwrap_or(true);
    Some((ttl, renewable))
}

/// HashiCorp Vault KV v2 后端。
///
/// `GET {addr}/v1/{mount}/data/{prefix}/{org}`，header `X-Vault-Token`；
/// 解析 `.data.data.<slot> = <value>` → `{slot→SecretValue}`；404→空 map；非 2xx→脱敏 `Err`。
pub struct VaultBackend {
    http: Arc<dyn VaultHttp>,
    addr: String,
    token: SecretValue,
    mount: String,
    prefix: String,
    /// 这把 token 的寿命状态 + 续期防重入（见 [`TokenKeeper`]）。
    keeper: TokenKeeper,
    /// 续期余量（生产用 [`RENEW_MARGIN`]；测试可调小/调大以逼出续期路径）。
    renew_margin: Duration,
}

impl VaultBackend {
    /// 构造（addr/mount/prefix 配置；token 为 Vault 访问令牌，包 `SecretValue` 脱敏）。
    pub fn new(
        http: Arc<dyn VaultHttp>,
        addr: String,
        token: SecretValue,
        mount: String,
        prefix: String,
    ) -> Self {
        Self {
            http,
            addr,
            token,
            mount,
            prefix,
            keeper: TokenKeeper::default(),
            renew_margin: RENEW_MARGIN,
        }
    }

    /// 用之前先把 token 的寿命看一眼：快到期就去续一把，**续不上不挡路**。
    ///
    /// 三条设计要点（都来自明确裁决或本仓既有姿态）：
    /// - **失败就用旧的撑**：续期失败只 `warn`，不改请求行为。旧 token 在真正过期前依然有效；
    ///   为「续不上」把请求打死，是拿可用性换一个本来就不紧急的信号。
    /// - **不猛敲**：失败后退避 [`TOKEN_RETRY_BACKOFF`]；并发时 [`TokenKeeper::renewing`] 只放一个去续。
    /// - **不可续的不试**：root / non-renewable token 试了只会每次拿个错误回来，还把告警刷满。
    ///
    /// 本函数**永不返回错误**：它是 best-effort 的维护动作，不是请求的前置条件 —— 真出问题是后续那次
    /// 真正读写时报出来的（那时 403 会如实冒泡）。
    async fn ensure_fresh_token(&self) {
        let now = Instant::now();
        // ① 先算要做什么（持短锁，不跨 await）。
        let plan = {
            let guard = self.keeper.state.lock().unwrap_or_else(|e| e.into_inner());
            match guard.as_ref() {
                None => TokenPlan::Learn,
                Some(state) => {
                    if state.needs_renewal(now, self.renew_margin) {
                        TokenPlan::Renew
                    } else if !state.renewable && !state.in_backoff(now) && state.ttl.is_zero() {
                        // 还没学到 TTL（`unknown_backing_off` 退避已过）⇒ 再试一次 learn。
                        TokenPlan::Learn
                    } else if state.expires_at <= now && !state.in_backoff(now) && state.renewable {
                        // 已过期但可续 ⇒ 仍值得试一次（续期能救回来的话，请求就不用失败了）。
                        TokenPlan::Renew
                    } else {
                        TokenPlan::Idle
                    }
                }
            }
        };
        if matches!(plan, TokenPlan::Idle) {
            return;
        }
        // ② 防重入：已经在续的那个请求会做完，别的请求直接用旧 token 干活。
        if self
            .keeper
            .renewing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let outcome = match plan {
            TokenPlan::Learn => self.learn_token().await,
            TokenPlan::Renew => self.renew_token().await,
            TokenPlan::Idle => Ok(()),
        };
        self.keeper.renewing.store(false, Ordering::Release);
        if let Err(msg) = outcome {
            // 退避 + 告警，但**不影响请求**。
            let now = Instant::now();
            let mut guard = self.keeper.state.lock().unwrap_or_else(|e| e.into_inner());
            match guard.as_mut() {
                Some(state) => state.retry_after = Some(now + TOKEN_RETRY_BACKOFF),
                None => *guard = Some(TokenState::unknown_backing_off(now)),
            }
            tracing::warn!(
                backend = "vault",
                reason = %msg,
                "Vault token 续期/自省失败，**沿用旧 token 继续服务**（{TOKEN_RETRY_BACKOFF:?} 内不再重试）"
            );
        }
    }

    /// `lookup-self` 学一次 TTL 与可续性。
    async fn learn_token(&self) -> Result<(), String> {
        let url = format!(
            "{}/v1/auth/token/lookup-self",
            self.addr.trim_end_matches('/')
        );
        let (status, body) = self.http.get(&url, self.token.expose()).await?;
        if status != 200 {
            return Err(format!("lookup-self {status}"));
        }
        let Some((ttl, renewable)) = parse_lookup_self(&body) else {
            return Err("lookup-self 响应缺 ttl/renewable".to_string());
        };
        if !renewable {
            // 只提一次（退避窗压住重复）：不可续的 token 到期后只能人工换。
            tracing::warn!(
                backend = "vault",
                ttl_secs = ttl,
                "Vault token **不可续期**：到期后需人工换成新 token（本进程只能沿用旧的到那一刻）"
            );
        }
        let now = Instant::now();
        let mut guard = self.keeper.state.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(TokenState::new(Duration::from_secs(ttl), renewable, now));
        Ok(())
    }

    /// `renew-self` 续一把，成功后更新 TTL。
    async fn renew_token(&self) -> Result<(), String> {
        let url = format!(
            "{}/v1/auth/token/renew-self",
            self.addr.trim_end_matches('/')
        );
        let (status, body) = self.http.get(&url, self.token.expose()).await?;
        if status != 200 {
            return Err(format!("renew-self {status}"));
        }
        let now = Instant::now();
        let mut guard = self.keeper.state.lock().unwrap_or_else(|e| e.into_inner());
        match parse_renew_self(&body) {
            Some((ttl, renewable)) => {
                *guard = Some(TokenState::new(Duration::from_secs(ttl), renewable, now));
            }
            // 解析不出新 TTL：**保留旧状态**（不改坏已知信息），但要清掉可能的退避标记，
            // 否则下一次续期要白等一个退避窗。
            None => {
                if let Some(state) = guard.as_mut() {
                    state.retry_after = None;
                }
            }
        }
        Ok(())
    }
}

#[async_trait]
impl SecretBackend for VaultBackend {
    async fn resolve_all(&self, org: &OrgId) -> Result<HashMap<String, SecretValue>, SecretsError> {
        // 用之前看一眼 token 的寿命（快到期就续一把；续不上沿用旧的，见 [`Self::ensure_fresh_token`]）。
        self.ensure_fresh_token().await;
        validate_org_slug(org.as_str())?;
        let url = format!(
            "{}/v1/{}/data/{}/{}",
            self.addr.trim_end_matches('/'),
            self.mount,
            self.prefix,
            org.as_str()
        );
        let (status, body) = self
            .http
            .get(&url, self.token.expose())
            .await
            .map_err(SecretsError::Backend)?;
        if status == 404 {
            return Ok(HashMap::new());
        }
        if !(200..300).contains(&status) {
            // 只含 status 数字，无 url/token（0 明文红线）。
            return Err(SecretsError::Backend(format!("vault status {status}")));
        }
        let v: serde_json::Value =
            serde_json::from_str(&body).map_err(|e| SecretsError::Backend(e.to_string()))?;
        let mut out = HashMap::new();
        if let Some(obj) = v
            .get("data")
            .and_then(|d| d.get("data"))
            .and_then(|d| d.as_object())
        {
            for (k, val) in obj {
                if let Some(s) = val.as_str() {
                    out.insert(k.clone(), SecretValue::new(s));
                }
            }
        }
        Ok(out)
    }

    async fn health_check(&self) -> Result<(), SecretsError> {
        // 两步，缺一不可 —— 它们回答的是**两个不同的问题**：
        //
        // ① 集群还在服务吗：`/v1/sys/health`。⚠️ Vault 的这个端点**免鉴权**，所以它对我们那把 token
        //    的状态（被吊销 / 过期 / 被撤权）**完全无感**。
        let health_url = format!("{}/v1/sys/health", self.addr.trim_end_matches('/'));
        let (status, _) = self
            .http
            .get(&health_url, self.token.expose())
            .await
            .map_err(SecretsError::Backend)?;
        if !vault_cluster_is_serving(status) {
            return Err(SecretsError::Backend(format!("vault health {status}")));
        }
        // ② **我们这把 token 现在还能用吗**：这正是此前缺失的一半（审计 F-178）。旧实现只看①，于是
        //    token 一失效就长期报「健康」，直到第一次真正读写才暴露 —— 而那时已经是在请求路径上了。
        //    用 Vault 的标准自省端点问自己：`lookup-self` 只要求 token 有效（默认策略即含它）。
        //    200 = 有效；403 = 已失效/被吊销/无权限；其余按不可用处理。
        let self_url = format!(
            "{}/v1/auth/token/lookup-self",
            self.addr.trim_end_matches('/')
        );
        let (status, _) = self
            .http
            .get(&self_url, self.token.expose())
            .await
            .map_err(SecretsError::Backend)?;
        if status != 200 {
            return Err(SecretsError::Backend(format!(
                "vault token lookup-self {status}"
            )));
        }
        Ok(())
    }
}

/// `/v1/sys/health` 的**成功码集**。
///
/// Vault 用**专用状态码**表达集群角色：`429` standby、`472` disaster-recovery 备、`473` performance
/// standby —— 这些角色**都能服务客户端**（写请求会被转到活动节点），故算健康；`501`（未初始化）与
/// `503`（已封存）是真不可用。
///
/// **为什么是白名单，而不是原来的 `200..500`**：那个范围把 **4xx 一律当健康**，于是 `403`（Vault 前面
/// 挡了反代 / 网关时会出现）与 `404`（addr 写错、路径不存在）都被报成健康 —— 恰恰是「探活探不出问题」
/// 的典型形态，而探活存在的全部意义就是探得出来。
fn vault_cluster_is_serving(status: u16) -> bool {
    matches!(status, 200 | 429 | 472 | 473)
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use fflocore_types::OrgId;
    use std::sync::Arc;

    struct MockHttp {
        status: u16,
        body: String,
    }
    #[async_trait]
    impl VaultHttp for MockHttp {
        async fn get(&self, _url: &str, _token: &str) -> Result<(u16, String), String> {
            Ok((self.status, self.body.clone()))
        }
    }

    /// 按**路径**分别作答的 mock（`health_check` 现在要问两个端点，单状态 mock 分不出来）。
    struct PathMock {
        health: u16,
        lookup_self: u16,
    }
    #[async_trait]
    impl VaultHttp for PathMock {
        async fn get(&self, url: &str, _token: &str) -> Result<(u16, String), String> {
            if url.ends_with("/v1/sys/health") {
                Ok((self.health, String::new()))
            } else if url.ends_with("/v1/auth/token/lookup-self") {
                Ok((self.lookup_self, String::new()))
            } else {
                panic!("health_check 不应请求别的路径：{url}")
            }
        }
    }
    fn path_backend(health: u16, lookup_self: u16) -> VaultBackend {
        VaultBackend::new(
            Arc::new(PathMock {
                health,
                lookup_self,
            }),
            "http://vault:8200".into(),
            fflocore_config::SecretValue::new("s.SECRET"),
            "secret".into(),
            "fflocore-tenants".into(),
        )
    }
    fn backend(status: u16, body: &str) -> VaultBackend {
        VaultBackend::new(
            Arc::new(MockHttp {
                status,
                body: body.into(),
            }),
            "http://vault:8200".into(),
            fflocore_config::SecretValue::new("s.SECRET"),
            "secret".into(),
            "fflocore-tenants".into(),
        )
    }

    /// `/sys/health` 的成功码集：Vault 用专用码表达集群角色，**standby 等角色能服务客户端**故算健康；
    /// 501/503 与 4xx 都不算。
    ///
    /// 反向对照：旧实现是 `(200..500).contains(&status)` —— 下面 `403/404` 两条在那个实现下会**通过**，
    /// 即「token/地址都坏了却报健康」。
    #[test]
    fn vault_health_status_codes_are_a_whitelist_not_a_range() {
        for ok in [200u16, 429, 472, 473] {
            assert!(vault_cluster_is_serving(ok), "{ok} 应算健康");
        }
        for bad in [403u16, 404, 401, 500, 501, 503] {
            assert!(!vault_cluster_is_serving(bad), "{bad} 不应算健康");
        }
    }

    /// F-178 的核心：**token 失效必须探得出来**。`/sys/health` 免鉴权、对 token 状态无感，
    /// 所以单靠它永远报健康 —— 这正是旧实现的盲区。
    #[tokio::test]
    async fn health_check_fails_when_the_token_is_no_longer_valid() {
        // 集群好好的，但 lookup-self 403 = token 被吊销/过期 ⇒ 必须报**不健康**。
        let err = path_backend(200, 403)
            .health_check()
            .await
            .expect_err("token 失效时不得报健康");
        let msg = format!("{err}");
        assert!(
            msg.contains("lookup-self") && msg.contains("403"),
            "错误串应指名是凭据那一步出了问题：{msg}"
        );
        // 0 明文红线：错误串不得回显 token 或 addr。
        assert!(!msg.contains("s.SECRET"), "不得回显 token：{msg}");
        assert!(!msg.contains("vault:8200"), "不得回显 addr：{msg}");
    }

    /// 两步都要过：集群健康 + token 有效 → 才算健康。
    #[tokio::test]
    async fn health_check_requires_both_cluster_and_token() {
        path_backend(200, 200)
            .health_check()
            .await
            .expect("集群与 token 都好 ⇒ 健康");
        // 集群封存（503）⇒ 不健康，且错误串应指名是集群那一步。
        let err = path_backend(503, 200)
            .health_check()
            .await
            .expect_err("封存时不得报健康");
        assert!(format!("{err}").contains("vault health 503"), "{err}");
    }

    /// 记**调用序列**的 mock：续期这条逻辑的关键证据是「敲了几次、敲的哪个端点」，
    /// 单状态的 mock 看不出来，故这里把每次请求归类记下。
    #[derive(Default)]
    struct RecordingMock {
        calls: Mutex<Vec<&'static str>>,
        lookup: u16,
        lookup_body: String,
        renew: u16,
        renew_body: String,
    }
    impl RecordingMock {
        fn healthy(ttl_secs: u64, renewable: bool) -> Self {
            Self {
                lookup: 200,
                lookup_body: format!(r#"{{"data":{{"ttl":{ttl_secs},"renewable":{renewable}}}}}"#),
                renew: 200,
                renew_body: format!(
                    r#"{{"auth":{{"lease_duration":{ttl_secs},"renewable":{renewable}}}}}"#
                ),
                ..Default::default()
            }
        }
        fn seen(&self) -> Vec<&'static str> {
            self.calls.lock().unwrap().clone()
        }
    }
    #[async_trait]
    impl VaultHttp for RecordingMock {
        async fn get(&self, url: &str, _token: &str) -> Result<(u16, String), String> {
            if url.ends_with("/v1/sys/health") {
                self.calls.lock().unwrap().push("health");
                Ok((200, String::new()))
            } else if url.ends_with("/v1/auth/token/lookup-self") {
                self.calls.lock().unwrap().push("lookup");
                Ok((self.lookup, self.lookup_body.clone()))
            } else if url.ends_with("/v1/auth/token/renew-self") {
                self.calls.lock().unwrap().push("renew");
                Ok((self.renew, self.renew_body.clone()))
            } else {
                self.calls.lock().unwrap().push("kv");
                Ok((200, r#"{"data":{"data":{"a":"b"}}}"#.to_string()))
            }
        }
    }

    /// 造后端并可**直接塞入**已知的寿命状态（同模块可见私有字段）—— 逼出续期路径不必真等半分钟；
    /// 余量数学由纯函数用例覆盖。
    fn backend_with_state(mock: Arc<RecordingMock>, state: Option<TokenState>) -> VaultBackend {
        let b = VaultBackend::new(
            mock,
            "http://vault:8200".into(),
            fflocore_config::SecretValue::new("s.SECRET"),
            "secret".into(),
            "fflocore-tenants".into(),
        );
        *b.keeper.state.lock().unwrap() = state;
        b
    }
    fn expired_renewable(ttl_secs: u64) -> TokenState {
        TokenState {
            ttl: Duration::from_secs(ttl_secs),
            expires_at: Instant::now() - Duration::from_secs(1), // 已过期
            renewable: true,
            retry_after: None,
        }
    }

    /// 余量数学（纯函数）：可续 + 不在退避 + 剩余低于 `min(余量, ttl/2)` 才该续。
    ///
    /// 最后两条是**防风暴**的：TTL 只有 60 秒时，固定 5 分钟余量会让「每个请求都该续」。
    #[test]
    fn token_state_renewal_decision_matrix() {
        let now = Instant::now();
        let fresh = TokenState::new(Duration::from_secs(1000), true, now);
        assert!(!fresh.needs_renewal(now, RENEW_MARGIN), "刚学的不用续");

        let near = TokenState {
            ttl: Duration::from_secs(1000),
            expires_at: now + Duration::from_secs(100),
            renewable: true,
            retry_after: None,
        };
        assert!(near.needs_renewal(now, RENEW_MARGIN), "剩余低于余量该续");

        let mut not_renewable = near;
        not_renewable.renewable = false;
        assert!(
            !not_renewable.needs_renewal(now, RENEW_MARGIN),
            "不可续的不试"
        );

        let mut backing_off = near;
        backing_off.retry_after = Some(now + Duration::from_secs(10));
        assert!(
            !backing_off.needs_renewal(now, RENEW_MARGIN),
            "退避窗内不重试"
        );

        let short = TokenState {
            ttl: Duration::from_secs(60),
            expires_at: now + Duration::from_secs(40),
            renewable: true,
            retry_after: None,
        };
        assert!(
            !short.needs_renewal(now, RENEW_MARGIN),
            "60s TTL 剩 40s：余量被夹到 30s，还不该续"
        );
        let short_near = TokenState {
            expires_at: now + Duration::from_secs(20),
            ..short
        };
        assert!(
            short_near.needs_renewal(now, RENEW_MARGIN),
            "剩 20s < 30s 该续"
        );
    }

    /// 第一次使用会 `lookup-self` 学一次 TTL；**之后不再重复学**（否则每个 cache miss 多一次 HTTP）。
    #[tokio::test]
    async fn learns_ttl_once_then_stays_idle() {
        let mock = Arc::new(RecordingMock::healthy(100_000, true));
        let backend = backend_with_state(mock.clone(), None);
        backend
            .resolve_all(&OrgId("acme".into()))
            .await
            .expect("读 KV 应成功");
        assert_eq!(mock.seen(), vec!["lookup", "kv"], "首次：学 TTL + 读 KV");
        backend
            .resolve_all(&OrgId("acme".into()))
            .await
            .expect("读 KV 应成功");
        assert_eq!(
            mock.seen(),
            vec!["lookup", "kv", "kv"],
            "寿命还长 ⇒ 不该重复 lookup"
        );
    }

    /// 快到期 ⇒ 去续；续成功 ⇒ 状态更新为新 TTL。这是本次新能力的**主路径**。
    #[tokio::test]
    async fn renews_before_expiry() {
        let mock = Arc::new(RecordingMock::healthy(100_000, true));
        let backend = backend_with_state(mock.clone(), Some(expired_renewable(60)));
        backend
            .resolve_all(&OrgId("acme".into()))
            .await
            .expect("读 KV 应成功");
        assert_eq!(mock.seen(), vec!["renew", "kv"], "过期但可续 ⇒ 先续再干活");
        let state = backend.keeper.state.lock().unwrap().expect("应有状态");
        assert!(
            state.expires_at > Instant::now() + Duration::from_secs(1000),
            "续期后到期时刻应被推远（新 TTL 取自 renew-self 的 lease_duration）"
        );
    }

    /// **用户裁决的那条**：续期失败不挡路 —— 沿用旧 token 把请求做完，只留痕 + 退避。
    #[tokio::test]
    async fn renewal_failure_keeps_serving_with_the_old_token() {
        let mock = Arc::new(RecordingMock {
            renew: 403, // 例如 token 被吊销 / 无 renew 权限
            ..RecordingMock::healthy(100_000, true)
        });
        let backend = backend_with_state(mock.clone(), Some(expired_renewable(60)));
        // 关键断言：**请求照常成功**（不是 Err）。
        backend
            .resolve_all(&OrgId("acme".into()))
            .await
            .expect("续期失败不该把请求打死 —— 旧 token 还能用");
        assert_eq!(mock.seen(), vec!["renew", "kv"]);
        {
            let state = backend.keeper.state.lock().unwrap().expect("应有状态");
            assert!(
                state.in_backoff(Instant::now()),
                "失败后应进退避窗，免得每个请求都敲一次 renew"
            );
        }
        mock.calls.lock().unwrap().clear();
        backend
            .resolve_all(&OrgId("acme".into()))
            .await
            .expect("仍应成功");
        assert_eq!(mock.seen(), vec!["kv"], "退避窗内不得重试续期");
    }

    /// 不可续的 token（root token 就是这一类）：**连试都不试** —— 试了只会每次拿个错误回来。
    #[tokio::test]
    async fn non_renewable_token_is_left_alone() {
        let mock = Arc::new(RecordingMock::healthy(100_000, false));
        let mut state = expired_renewable(60);
        state.renewable = false;
        let backend = backend_with_state(mock.clone(), Some(state));
        backend
            .resolve_all(&OrgId("acme".into()))
            .await
            .expect("照常读");
        assert_eq!(mock.seen(), vec!["kv"], "不可续的 token 不该去敲 renew");
    }

    /// `lookup-self` 失败（Vault 不可达）也要退避：否则每个 cache miss 都先敲一次 lookup，
    /// 把一次抖动放大成风暴 —— 这正是「用之前先看一眼寿命」这个设计的副作用面。
    #[tokio::test]
    async fn lookup_failure_backs_off_instead_of_hammering() {
        let mock = Arc::new(RecordingMock {
            lookup: 503,
            ..Default::default()
        });
        let backend = backend_with_state(mock.clone(), None);
        backend
            .resolve_all(&OrgId("acme".into()))
            .await
            .expect("lookup 失败不该挡路");
        assert_eq!(mock.seen(), vec!["lookup", "kv"]);
        mock.calls.lock().unwrap().clear();
        backend
            .resolve_all(&OrgId("acme".into()))
            .await
            .expect("仍应成功");
        assert_eq!(mock.seen(), vec!["kv"], "退避窗内不得重复 lookup");
    }

    #[test]
    fn slug_rejects_path_delimiters() {
        assert!(validate_org_slug("acme").is_ok());
        assert!(validate_org_slug("a-b_1").is_ok());
        // 大写 ASCII 字母放行（与 org-id 命名空间一致，挡的是路径分隔符不是大小写）：
        assert!(validate_org_slug("FFLO").is_ok());
        assert!(validate_org_slug("Acme-1_X").is_ok());
        for bad in ["a/b", "../x", "a?b", "a b", "FF/LO", ""] {
            assert!(validate_org_slug(bad).is_err(), "{bad} should reject");
        }
    }

    /// F1：非本机必须 https；本机（localhost/127.0.0.1/[::1]）允 http（dev）；错误串不含 addr。
    #[test]
    fn vault_addr_scheme_enforces_https_except_localhost() {
        // 远端 https → ok
        assert!(validate_vault_addr_scheme("https://vault.internal:8200").is_ok());
        // 本机 http → ok（dev 例外）
        for ok in [
            "http://localhost:8200",
            "http://127.0.0.1:8200",
            "http://[::1]:8200",
        ] {
            assert!(validate_vault_addr_scheme(ok).is_ok(), "{ok} 应允许");
        }
        // 远端 http → 拒（token 明文）
        for bad in [
            "http://vault.internal:8200",
            "http://10.0.0.5",
            "http://example.com",
        ] {
            assert!(validate_vault_addr_scheme(bad).is_err(), "{bad} 应拒绝");
        }
        // 错误串不得回显 addr（0 明文红线）。
        let e = format!(
            "{}",
            validate_vault_addr_scheme("http://secret-host.internal:8200").unwrap_err()
        );
        assert!(
            !e.contains("secret-host.internal"),
            "错误串不得含 addr: {e}"
        );
    }
    #[tokio::test]
    async fn vault_parses_kv_v2() {
        let b = backend(
            200,
            r#"{"data":{"data":{"openai_api_key":"sk-x","anthropic_api_key":"sk-y"}}}"#,
        );
        let m = b
            .resolve_all(&OrgId::from("acme".to_string()))
            .await
            .unwrap();
        assert_eq!(m["openai_api_key"].expose(), "sk-x");
        assert_eq!(m.len(), 2);
    }
    #[tokio::test]
    async fn vault_404_is_empty() {
        let m = backend(404, "")
            .resolve_all(&OrgId::from("acme".to_string()))
            .await
            .unwrap();
        assert!(m.is_empty());
    }
    #[tokio::test]
    async fn vault_rejects_org_path_injection() {
        let r = backend(200, "{}")
            .resolve_all(&OrgId::from("../other".to_string()))
            .await;
        assert!(matches!(r, Err(SecretsError::InvalidOrg)));
    }
    #[tokio::test]
    async fn vault_non_2xx_error_redacts_url_and_token() {
        let r = backend(500, "")
            .resolve_all(&OrgId::from("acme".to_string()))
            .await;
        let e = format!("{}", r.unwrap_err());
        assert!(
            !e.contains("vault:8200") && !e.contains("s.SECRET"),
            "错误串不得含 url/token: {e}"
        );
        assert!(e.contains("500"));
    }
}
