//! 上游 provider **静态** RPM 闸（ADR 0018 Layer C'' —— 与自适应闸 [`adaptive`](crate::adaptive) 互补）：
//! 把**运营已知的上游刊例额度**（如 NVIDIA NIM 免费档 = 40 rpm/key）直接写进配置，网关侧主动自限。
//!
//! 为什么在 AIMD 之外还要它：Layer C' 的 AIMD 是**事后学习**——起始乐观（6000 rpm），必须先被上游 429
//! 教训一次才往下降。额度**本来就知道**（供应商文档白纸黑字写着 40）时，那一次 429 是白挨的：它污染
//! 客户端体验、还把学习态打进退避窗。静态闸把「已知的硬额度」前置为准入条件，第一发就不超。
//!
//! 设计要点：
//! - **粒度 = (provider × 凭证槽)**：上游额度按**账号/API key** 计（NIM 40 rpm 是每把 key 的），故轮换池
//!   里 N 把 key ≈ N×40 容量——键控必须带槽，否则 N 把 key 挤一个 40 桶、白白砍掉 (N−1)/N 的容量。
//!   本请求未走轮换（单 key 模型，绝大多数）→ 槽位记 [`BASE_SLOT`]，该 provider 的全部单 key 流量共用
//!   一个桶（正确：确实只有一把 key 在打）。
//! - **与 per-VKey 限流（[`ratelimit`](crate::ratelimit)）正交**：那个按**客户**收敛（谁用得多就限谁），
//!   这个按**上游账号**收敛（保护我们自己的 key 不被上游封）。两个闸都过才放行。
//! - **滑动窗口**：逐字复用 per-VKey 限流的分钟桶加权估算与[诚实 Retry-After](crate::ratelimit::honest_retry_after)，
//!   口径一致（`prev × (1 − ratio) + curr`，判 `weighted + 1 > limit`）。
//! - **只对配了额度的 provider 计数**：未列入配置的 provider 走零开销分支（不触 Redis）。
//! - **fail-open**：Redis 不可达 → 放行（degraded 置位、`/readyz` 可见）。限速基础设施故障绝不拖垮可用性
//!   ——与 per-VKey / 自适应两闸同口径。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;

use crate::ratelimit::{encode_vkey, honest_retry_after};

/// 滑窗计数桶 TTL（同 [`ratelimit`](crate::ratelimit) / [`adaptive`](crate::adaptive)：跨两个分钟窗即可）。
const BUCKET_TTL_SECS: u64 = 120;

/// (scope, provider, slot) → 复合身份的分隔符：控制字符 `\u{1}`（org_id / provider 键 / 槽名均不含），
/// splittable 回三维。
const KEY_SEP: char = '\u{1}';

/// 本请求未走凭证轮换时的占位槽名——该 provider 的全部单 key 流量共用一个桶。
/// 用控制字符包裹，杜绝与真实槽名（`nvidia_api_key` 等标识符）碰撞。
pub const BASE_SLOT: &str = "\u{1}base\u{1}";

/// 准入判定。`retry_after_secs = None` → 无诚实界限、省略 Retry-After header（同 ratelimit / adaptive 口径）。
#[derive(Debug, Clone, PartialEq)]
pub enum UpstreamVerdict {
    Allow,
    Throttled { retry_after_secs: Option<u64> },
}

/// 上游静态限速闸抽象（gateway 经 `dyn` 注入；离线可 mock）。照抄
/// [`AdaptiveRateGate`](crate::adaptive::AdaptiveRateGate) 范式。
#[async_trait]
pub trait UpstreamRateGate: Send + Sync {
    /// 按 (凭证池 scope, provider, 可选轮换成员槽) 判准入：超该 provider 配置的 rpm → Throttled。
    /// 该 provider **未配额度** → 恒 Allow 且**不触 Redis**（零开销、不建桶）。
    ///
    /// `scope` = 凭证池标识（同 [`AdaptiveRateGate::admit`](crate::adaptive::AdaptiveRateGate::admit)）：
    /// per-org BYOK 部署下传 org_id，共享平台 key / 匿名 passthrough 传 `__shared__`。**这一维不能省**
    /// ——额度是**账号**的，两个租户各自的 BYOK key 各有一份 40，挤进同一个桶会让 A 的流量把 B 误 429。
    async fn admit(&self, scope: &str, provider: &str, slot: Option<&str>) -> UpstreamVerdict;
    /// 只读内省：当前生效的 `provider → rpm` 表（启动期装载，运行期不变）。默认空（mock）。
    fn configured_limits(&self) -> HashMap<String, u64> {
        HashMap::new()
    }
    /// /readyz 用：最近一次准入是否 fail-open 降级（Redis 不可达）。默认 false。
    fn degraded(&self) -> bool {
        false
    }
}

/// 准入脚本：滑窗判固定额度。KEYS[1]=base ARGV[1]=rpm ARGV[2]=bucket_ttl。
/// 回 {allowed(0/1), prev, curr, ratio}。判定式与 [`ratelimit`](crate::ratelimit) 的 RPM 分支逐字一致
/// （`weighted + 1 > limit`），两闸对同一份流量给出同口径的窗口视图。
const ADMIT_LUA: &str = r#"
local t = redis.call('TIME'); local now = tonumber(t[1])
local minute = math.floor(now / 60); local ratio = (now % 60) / 60
local ck = KEYS[1]..':'..minute; local pk = KEYS[1]..':'..(minute - 1)
local prev = tonumber(redis.call('GET', pk) or '0')
local curr = tonumber(redis.call('GET', ck) or '0')
local weighted = prev * (1 - ratio) + curr
if weighted + 1 > tonumber(ARGV[1]) then
  return {0, tostring(prev), tostring(curr), tostring(ratio)}
end
redis.call('INCRBY', ck, 1); redis.call('EXPIRE', ck, ARGV[2])
return {1, tostring(prev), tostring(curr), tostring(ratio)}
"#;

/// 生产实现：Redis 跨副本静态上游限速。照抄
/// [`RedisAdaptiveLimiter`](crate::adaptive::RedisAdaptiveLimiter) 范式。
pub struct RedisUpstreamRateLimiter {
    conn: redis::aio::ConnectionManager,
    /// `provider 键 → rpm`（启动期从配置装载；运行期不可变——静态额度改动走改配置 + 重启）。
    limits: HashMap<String, u64>,
    degraded: Arc<AtomicBool>,
}

impl RedisUpstreamRateLimiter {
    pub fn new(conn: redis::aio::ConnectionManager, limits: HashMap<String, u64>) -> Self {
        Self {
            conn,
            limits,
            degraded: Arc::new(AtomicBool::new(false)),
        }
    }

    /// /readyz 降级标志句柄（与构造者共享）。
    pub fn degraded_flag(&self) -> Arc<AtomicBool> {
        self.degraded.clone()
    }

    /// `url:{enc(scope\u{1}provider\u{1}slot)}` —— `{enc}` hash tag 让同 (scope,provider,slot) 的分钟桶
    /// 落同 slot（cluster 预留）；hex 编码整个复合身份杜绝跨桶碰撞（同 ratelimit / adaptive）。
    fn base(scope: &str, provider: &str, slot: &str) -> String {
        format!(
            "url:{{{}}}",
            encode_vkey(&format!("{scope}{KEY_SEP}{provider}{KEY_SEP}{slot}"))
        )
    }

    fn note_ok(&self) {
        self.degraded.store(false, Ordering::Relaxed);
    }

    fn note_err(&self, e: &redis::RedisError, ctx: &str) {
        if !self.degraded.swap(true, Ordering::Relaxed) {
            tracing::warn!(error = %e, "上游静态限速 Redis 不可达（fail-open 降级）：{}", ctx);
        }
    }
}

#[async_trait]
impl UpstreamRateGate for RedisUpstreamRateLimiter {
    async fn admit(&self, scope: &str, provider: &str, slot: Option<&str>) -> UpstreamVerdict {
        // 未配额度的 provider：零开销放行（绝大多数 provider 走这条，不建桶不触 Redis）。
        let Some(&rpm) = self.limits.get(provider) else {
            return UpstreamVerdict::Allow;
        };
        let base = Self::base(scope, provider, slot.unwrap_or(BASE_SLOT));
        let mut conn = self.conn.clone();
        let res: redis::RedisResult<Vec<String>> = redis::Script::new(ADMIT_LUA)
            .key(&base)
            .arg(rpm)
            .arg(BUCKET_TTL_SECS)
            .invoke_async(&mut conn)
            .await;
        match res {
            Ok(v) if v.first().map(String::as_str) == Some("0") => {
                self.note_ok();
                // {0, prev, curr, ratio} → 用 honest_retry_after 解最早可重试秒数。
                let prev = v.get(1).and_then(|s| s.parse().ok()).unwrap_or(0.0);
                let curr = v.get(2).and_then(|s| s.parse().ok()).unwrap_or(0.0);
                let ratio = v.get(3).and_then(|s| s.parse().ok()).unwrap_or(0.0);
                UpstreamVerdict::Throttled {
                    retry_after_secs: honest_retry_after(prev, curr, 1.0, rpm, ratio),
                }
            }
            Ok(_) => {
                // allowed=1 或形态异常：放行（形态异常保守放行，不因解析意外挡流量——同 adaptive）。
                self.note_ok();
                UpstreamVerdict::Allow
            }
            Err(e) => {
                self.note_err(&e, "admit");
                UpstreamVerdict::Allow // fail-open
            }
        }
    }

    fn configured_limits(&self) -> HashMap<String, u64> {
        self.limits.clone()
    }

    fn degraded(&self) -> bool {
        self.degraded.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_key_separates_slots_and_providers() {
        let a = RedisUpstreamRateLimiter::base("__shared__", "nvidia", "k1");
        let b = RedisUpstreamRateLimiter::base("__shared__", "nvidia", "k2");
        let c = RedisUpstreamRateLimiter::base("__shared__", "nvidia", BASE_SLOT);
        let d = RedisUpstreamRateLimiter::base("__shared__", "qwen", "k1");
        assert_ne!(a, b, "同 provider 不同槽 → 不同桶（每把 key 独立额度）");
        assert_ne!(a, c, "轮换槽与无轮换占位槽 → 不同桶");
        assert_ne!(a, d, "不同 provider → 不同桶");
        assert_eq!(
            a,
            RedisUpstreamRateLimiter::base("__shared__", "nvidia", "k1"),
            "同键稳定"
        );
    }

    /// codex P1：**凭证池维不能省**——per-org BYOK 下各租户自带 nvidia key、各有一份 40，
    /// 挤同一个桶会让 A 的流量把 B 误 429。含无轮换（BASE_SLOT）这条主流路径。
    #[test]
    fn base_key_isolates_credential_pools() {
        assert_ne!(
            RedisUpstreamRateLimiter::base("acme", "nvidia", BASE_SLOT),
            RedisUpstreamRateLimiter::base("globex", "nvidia", BASE_SLOT),
            "两个 BYOK 租户的同名槽 → 不同桶"
        );
        assert_ne!(
            RedisUpstreamRateLimiter::base("acme", "nvidia", "nvidia2_api_key"),
            RedisUpstreamRateLimiter::base("globex", "nvidia", "nvidia2_api_key"),
            "轮换槽标签跨租户同名，也须按池隔离"
        );
        assert_ne!(
            RedisUpstreamRateLimiter::base("acme", "nvidia", BASE_SLOT),
            RedisUpstreamRateLimiter::base("__shared__", "nvidia", BASE_SLOT),
            "org 池与共享 env key 池 → 不同桶"
        );
    }

    /// 复合身份被整体 hex 编码，故不存在「某维尾巴 + 下一维头」拼出同一串的跨桶碰撞。
    #[test]
    fn base_key_has_no_concat_collision() {
        assert_ne!(
            RedisUpstreamRateLimiter::base("a", "nv", "idia"),
            RedisUpstreamRateLimiter::base("a", "nvidia", ""),
        );
        assert_ne!(
            RedisUpstreamRateLimiter::base("ac", "me", "k"),
            RedisUpstreamRateLimiter::base("acme", "", "k"),
        );
    }
}
