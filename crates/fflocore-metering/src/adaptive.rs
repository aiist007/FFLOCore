//! 模型级**自适应**限速（ADR 0018 Layer C'）：从 Layer A 的上游 429 反馈里 **AIMD 自学习**每个模型
//! 的许可速率，零配置——运维不填任何上游 RPM/TPM 数字。
//!
//! 设计要点（与 [`ratelimit`](crate::ratelimit) per-VKey 静态限流正交）：
//! - **粒度 = (池 × 模型 × 可选账号槽)**：早期按「模型」单维（TZ 拥有 routing 链迭代、网关插不了手选哪把
//!   key，零-TZ 边界 ADR 0010）。**凭证轮换（方案 A）落地后网关就在自己这侧选 key、且知道选中的成员槽**——
//!   故新增可选 `slot` 维：轮换请求按 (scope, model, slot) 键控，**每把 key 独立学习态**（一把被上游 429 只
//!   降它自己、不连坐同池其它健康 key）；`slot=None`（无轮换的单-key 模型，绝大多数）**逐字退回按
//!   (scope, model) 单维**、行为不变。修的是历史包袱：轮换是 per-key、AIMD 曾 per-model，粒度不齐 →
//!   一把烂 key 把整模型准入打进退避、连坐健康 key（实测 1298 瞬时网关 429）。
//! - **AIMD（仿 TCP 拥塞控制）**：起始乐观（`max_rate`，高=不挡正常流量）；收到上游 429 → **乘性降**
//!   （`× decrease_factor`）+ 打退避窗；持续成功 → **加性升**（`+ increase_step`，每 `probe_window_secs`
//!   一次，缓慢回探）。稳态收敛到"刚好不触发上游 429"的速率，**自动发现**上游真实额度。
//! - **跨副本**：学习态存 Redis（仿 [`RedisRateLimiter`](crate::ratelimit::RedisRateLimiter)），多副本共享。
//!   v1 假设**单实例 / 主从**（同 per-VKey 限流）：脚本同时触 hash-tag 的 per-model 键与全局
//!   `arl:models` 集合，Redis **Cluster** 分片下会 CROSSSLOT；上 Cluster 需把集合改 per-slot 或拆出脚本。
//! - **默认关 + fail-open**：未配 `FFLOCORE_ADAPTIVE_RATE_LIMIT` → 整闸不装（None，零行为变化）；装了但
//!   Redis 不可达 → 准入放行（degraded 置位、/readyz 可见），绝不因限速基础设施故障拖垮可用性。

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;

use crate::ratelimit::{encode_vkey, honest_retry_after};

/// AIMD 参数（spike 选定的默认值见 [`Default`]；本期硬编码、运行期不可调，留待后续按真实上游压测细调）。
///
/// 单位约定：`*_rate` 均为**每分钟请求数（rpm）**——与滑窗的「分钟桶」口径一致。
#[derive(Debug, Clone, Copy)]
pub struct AimdParams {
    /// 乘性降因子（收到上游 429）。经典 TCP MD = 0.5（砍半）。
    pub decrease_factor: f64,
    /// 加性升步长（rpm/每个回探窗）。绝对量；大 ceiling 回探更慢（保守），小 ceiling 回探更快。
    pub increase_step: f64,
    /// 许可速率下界（防降到 0 把模型彻底锁死）。
    pub min_rate: f64,
    /// 许可速率上界 = 起始乐观值。高 = 正常流量零影响、只在被 429 教训后才下降。
    pub max_rate: f64,
    /// 上游未给 `Retry-After` 时的默认退避窗（秒）。退避期内对该模型的准入直接 429。
    pub backoff_secs: u64,
    /// 两次加性回探的最小间隔（秒）：让回探按**时间**而非按请求数推进（高 QPS 不会瞬间探满）。
    pub probe_window_secs: u64,
}

impl Default for AimdParams {
    /// spike 选定的保守默认（见模块文档 / ADR 0018 §2 Layer C'）：
    /// - `decrease_factor=0.5`：经典乘性降，一次 429 砍半。
    /// - `increase_step=15` rpm/probe、`probe_window_secs=15s` → 每分钟回探 +60rpm（温和爬升）。
    /// - `max_rate=6000` rpm（=100 rps）：高到对正常流量是 no-op，只在 429 后逐次下降学习真实额度。
    /// - `min_rate=1` rpm：地板，避免锁死。
    /// - `backoff_secs=5`：上游不给 Retry-After 时的小退避（引导客户端短退；与 Layer A fail-closed 同量级）。
    fn default() -> Self {
        Self {
            decrease_factor: 0.5,
            increase_step: 15.0,
            min_rate: 1.0,
            max_rate: 6000.0,
            backoff_secs: 5,
            probe_window_secs: 15,
        }
    }
}

/// 乘性降（MD）：`rate × factor`，clamp 到 `min_rate`。纯函数（spike 核心）。
pub fn aimd_decrease(rate: f64, p: &AimdParams) -> f64 {
    (rate * p.decrease_factor).max(p.min_rate)
}

/// 加性升（AI）：`rate + step`，clamp 到 `max_rate`。纯函数（spike 核心）。
pub fn aimd_increase(rate: f64, p: &AimdParams) -> f64 {
    (rate + p.increase_step).min(p.max_rate)
}

/// 准入判定。`Throttled.retry_after_secs = None` → 无诚实界限、省略 Retry-After header（同 ratelimit 口径）。
/// `reason` ∈ `{"backoff","rate"}`（有界，可直接作指标 label）：退避窗内 / 超当前学习速率。
#[derive(Debug, Clone, PartialEq)]
pub enum AdaptiveVerdict {
    Allow,
    Throttled {
        retry_after_secs: Option<u64>,
        reason: &'static str,
    },
}

/// 单（池×模型）的学习态快照（控制台只读内省用；`scope` = 凭证池标识，非内容维）。
#[derive(Debug, Clone, PartialEq)]
pub struct AdaptiveModelState {
    /// 凭证池标识：per-org BYOK 部署下 = org_id（各租户独立池）；共享平台 key / 匿名 passthrough = `__shared__`。
    pub scope: String,
    pub model: String,
    /// 账号槽名（凭证轮换成员 slot）——per-key 学习态才有；`None` = 无轮换的模型级（单维）学习态。
    pub slot: Option<String>,
    /// 当前学习到的许可速率（rpm）。
    pub permit_rate: f64,
    /// 退避剩余秒数（0 = 当前不在退避）。
    pub backoff_remaining_secs: u64,
}

/// 自适应限速闸抽象（gateway 经 `dyn` 注入；离线可 mock）。照抄 [`RateLimitGate`](crate::ratelimit::RateLimitGate) 范式。
///
/// **按 (scope, model, 可选 slot) 键控**（codex P2 起双维，方案 A 起加 slot 三维）：`scope` = 上游凭证池标识——
/// per-org BYOK 部署下传 org_id（一个租户的 BYOK key 被 429 只降它自己的池，绝不殃及用别的 key 的其它租户）；
/// 共享平台 key / passthrough 传 `__shared__`（同池租户共享学习信号）。`slot` = 凭证轮换本请求选中的成员槽：
/// `Some` → **per-key 学习态**（一把 429 只降它自己、不连坐同池健康 key）；`None` → 按 (scope, model) 单维
/// （无轮换的模型，逐字兼容旧行为）。反馈方法返回 `Option<f64>` = 学习态真变化则带新 rate（gateway 据此发指标），`None` = 无变化。
#[async_trait]
pub trait AdaptiveRateGate: Send + Sync {
    /// 请求前按 (scope, effective model, 可选 slot) 判准入：退避期内 / 超当前许可速率 → Throttled。
    async fn admit(&self, scope: &str, model: &str, slot: Option<&str>) -> AdaptiveVerdict;
    /// 上游 429 反馈（Layer A 信号）→ 乘性降 + 打退避窗。返回新 rate（变化时）。
    async fn on_upstream_throttle(
        &self,
        scope: &str,
        model: &str,
        slot: Option<&str>,
        retry_after_secs: Option<u64>,
    ) -> Option<f64>;
    /// 成功反馈 → 按回探窗加性升。返回新 rate（真回探时），`None` = 未到回探窗 / 已满 / 退避中。
    async fn on_success(&self, scope: &str, model: &str, slot: Option<&str>) -> Option<f64>;
    /// 控制台只读内省：当前所有已观测 (池×模型) 的学习态。默认空（mock）。
    async fn snapshot(&self) -> Vec<AdaptiveModelState> {
        Vec::new()
    }
    /// 只读探测：给定 (scope, model) 与候选账号槽集，返回其中**当前处于退避窗内**的槽子集。供凭证轮换选
    /// key 时跳过冷却中的成员（Phase 2：承 per-key AIMD，消除盲发请求给已被上游 429 的死 key）。**无副作用**——
    /// 不触发 AIMD 计数/学习（区别于 [`admit`](Self::admit)），故可安全对整池候选批量探测；fail-open（Redis
    /// 不可达 / 未配 → 空集 = 不跳过、退回纯轮询）。空候选 / 全不在退避 → 空集。默认（mock）空集。
    async fn backed_off_slots(&self, scope: &str, model: &str, slots: &[&str]) -> HashSet<String> {
        let _ = (scope, model, slots);
        HashSet::new()
    }
    /// /readyz 用：最近一次反馈/准入是否 fail-open 降级（Redis 不可达）。默认 false。
    fn degraded(&self) -> bool {
        false
    }
}

const STATE_TTL_SECS: u64 = 3600; // 学习态（rate/backoff/probe）TTL：长持久但闲置 1h 后自然过期重置（上游改额度时不至于永久陈旧）。
const BUCKET_TTL_SECS: u64 = 120; // 滑窗计数桶 TTL（同 ratelimit）。
const MODELS_SET_KEY: &str = "arl:models"; // 已观测 (scope\u{1}model) 集合（snapshot 内省用）。
/// (scope, model) → 复合身份的分隔符：控制字符 `\u{1}`（org_id/model 名均不含），splittable 回二维。
const POOL_SEP: char = '\u{1}';

/// 准入脚本：先看退避，再滑窗判许可速率。KEYS[1]=base(`arl:{m}`) ARGV[1]=max_rate(默认起始) ARGV[2]=bucket_ttl。
/// 回 backoff: {0,"backoff",remaining,rate} / rate: {0,"rate",prev,curr,ratio,rate} / ok: {1,"ok",prev,curr,ratio,rate}。
/// **不**把 model 写进 `arl:models` 集合（codex P2）：admit 在内核模型校验**之前**跑，客户端可送任意/不存在的
/// model 名，若在此 SADD 则垃圾名无界堆积。索引只在反馈路径（[`THROTTLE_LUA`]/[`SUCCESS_LUA`]，跑在内核真打过
/// 上游之后）做——垃圾名 → 内核 404 → 不喂反馈 → 永不入索引。admit 因此也只触 hash-tag 的 per-model 键
/// （cluster 友好，无 CROSSSLOT）。
const ADMIT_LUA: &str = r#"
local t = redis.call('TIME'); local now = tonumber(t[1])
local minute = math.floor(now / 60); local ratio = (now % 60) / 60
local rate = tonumber(redis.call('GET', KEYS[1]..':rate') or ARGV[1])
local boff = tonumber(redis.call('GET', KEYS[1]..':backoff') or '0')
if boff > now then
  return {0, 'backoff', tostring(boff - now), tostring(rate)}
end
local ck = KEYS[1]..':c:'..minute; local pk = KEYS[1]..':c:'..(minute - 1)
local prev = tonumber(redis.call('GET', pk) or '0')
local curr = tonumber(redis.call('GET', ck) or '0')
local weighted = prev * (1 - ratio) + curr
if weighted + 1 > rate then
  return {0, 'rate', tostring(prev), tostring(curr), tostring(ratio), tostring(rate)}
end
redis.call('INCRBY', ck, 1); redis.call('EXPIRE', ck, ARGV[2])
return {1, 'ok', tostring(prev), tostring(curr), tostring(ratio), tostring(rate)}
"#;

/// 乘性降脚本（上游 429）：KEYS[1]=base KEYS[2]=models-set
/// ARGV[1]=factor ARGV[2]=min ARGV[3]=max ARGV[4]=backoff_secs ARGV[5]=ttl ARGV[6]=pool_id(scope\u{1}model)。
/// **突发去重**：若已在退避窗内（前一次 429 刚降过）→ 不再二次砍半（防一波并发 429 把 rate 砸到地板过冲）。
/// SADD 复合 id 进集合（索引只此/SUCCESS 两路做，admit 不做 → 防垃圾名堆积）。回 {changed(0/1), newrate}。
const THROTTLE_LUA: &str = r#"
local t = redis.call('TIME'); local now = tonumber(t[1])
redis.call('SADD', KEYS[2], ARGV[6])
local rate = tonumber(redis.call('GET', KEYS[1]..':rate') or ARGV[3])
local boff = tonumber(redis.call('GET', KEYS[1]..':backoff') or '0')
if boff > now then
  -- 退避中：不二次砍半（突发去重防过冲），但若本次 Retry-After 给的截止更晚 → 延长退避 + 键 TTL
  -- （codex P2：否则丢弃更长的上游退避、提前放行立刻再 429）。
  local newboff = now + tonumber(ARGV[4])
  if newboff > boff then
    redis.call('SET', KEYS[1]..':backoff', tostring(newboff), 'EX', ARGV[5])
    local r = redis.call('GET', KEYS[1]..':rate')
    if r then redis.call('SET', KEYS[1]..':rate', r, 'EX', ARGV[5]) end
  end
  return {0, tostring(rate)}
end
local newrate = rate * tonumber(ARGV[1])
local minr = tonumber(ARGV[2])
if newrate < minr then newrate = minr end
redis.call('SET', KEYS[1]..':rate', tostring(newrate), 'EX', ARGV[5])
redis.call('SET', KEYS[1]..':backoff', tostring(now + tonumber(ARGV[4])), 'EX', ARGV[5])
return {1, tostring(newrate)}
"#;

/// 加性升脚本（成功）：KEYS[1]=base KEYS[2]=models-set
/// ARGV[1]=step ARGV[2]=max ARGV[3]=probe_window ARGV[4]=ttl ARGV[5]=pool_id(scope\u{1}model)。
/// 退避中不升；未到回探窗不升；已达 max 只刷回探戳不升。SADD 复合 id 进集合。回 {changed(0/1), newrate}。
const SUCCESS_LUA: &str = r#"
local t = redis.call('TIME'); local now = tonumber(t[1])
redis.call('SADD', KEYS[2], ARGV[5])
local boff = tonumber(redis.call('GET', KEYS[1]..':backoff') or '0')
if boff > now then return {0, '0'} end
local last = tonumber(redis.call('GET', KEYS[1]..':probe') or '0')
if now - last < tonumber(ARGV[3]) then return {0, '0'} end
local rate = tonumber(redis.call('GET', KEYS[1]..':rate') or ARGV[2])
local maxr = tonumber(ARGV[2])
redis.call('SET', KEYS[1]..':probe', tostring(now), 'EX', ARGV[4])
if rate >= maxr then return {0, tostring(rate)} end
local newrate = rate + tonumber(ARGV[1])
if newrate > maxr then newrate = maxr end
redis.call('SET', KEYS[1]..':rate', tostring(newrate), 'EX', ARGV[4])
return {1, tostring(newrate)}
"#;

/// 生产实现：Redis 跨副本自适应限速。照抄 [`RedisRateLimiter`](crate::ratelimit::RedisRateLimiter) 范式。
pub struct RedisAdaptiveLimiter {
    conn: redis::aio::ConnectionManager,
    params: AimdParams,
    degraded: Arc<AtomicBool>,
}

impl RedisAdaptiveLimiter {
    pub fn new(conn: redis::aio::ConnectionManager, params: AimdParams) -> Self {
        Self {
            conn,
            params,
            degraded: Arc::new(AtomicBool::new(false)),
        }
    }

    /// /readyz 降级标志句柄（与构造者共享）。
    pub fn degraded_flag(&self) -> Arc<AtomicBool> {
        self.degraded.clone()
    }

    /// (scope, model, 可选 slot) → 复合身份字符串 = 学习态的标识单元 + `arl:models` 集合成员。
    /// `slot=Some` → `scope\u{1}model\u{1}slot`（per-key）；`None` → `scope\u{1}model`（模型级，兼容旧键）。
    fn pool_id(scope: &str, model: &str, slot: Option<&str>) -> String {
        match slot {
            Some(s) => format!("{scope}{POOL_SEP}{model}{POOL_SEP}{s}"),
            None => format!("{scope}{POOL_SEP}{model}"),
        }
    }

    /// `arl:{enc(id)}` —— `{enc}` hash tag 让同 (scope,model) 的 rate/backoff/c 桶落同 slot（cluster 预留；
    /// hex 编码整个复合 id 杜绝跨桶碰撞，同 ratelimit）。
    fn base(id: &str) -> String {
        format!("arl:{{{}}}", encode_vkey(id))
    }

    fn note_ok(&self) {
        self.degraded.store(false, Ordering::Relaxed);
    }

    fn note_err(&self, e: &redis::RedisError, ctx: &'static str) {
        // 降级可见性：warn 边沿去重（同 ratelimit），但**计数每次失败都加**——否则一个降级窗口内
        // 大量失败只剩一行日志、Prometheus 无信号。reason=ctx 为闭集（admit/on_upstream_throttle/
        // on_success/snapshot/backed_off_slots），不违基数纪律。
        metrics::counter!(
            fflocore_observability::names::ADAPTIVE_FAILOPEN_TOTAL,
            fflocore_observability::names::L_REASON => ctx,
        )
        .increment(1);
        if !self.degraded.swap(true, Ordering::Relaxed) {
            tracing::warn!(error = %e, "自适应限速 Redis 不可达（fail-open 降级）：{}", ctx);
        }
    }
}

#[async_trait]
impl AdaptiveRateGate for RedisAdaptiveLimiter {
    async fn admit(&self, scope: &str, model: &str, slot: Option<&str>) -> AdaptiveVerdict {
        let base = Self::base(&Self::pool_id(scope, model, slot));
        let mut conn = self.conn.clone();
        let res: redis::RedisResult<Vec<String>> = redis::Script::new(ADMIT_LUA)
            .key(&base)
            .arg(self.params.max_rate.to_string())
            .arg(BUCKET_TTL_SECS)
            .invoke_async(&mut conn)
            .await;
        match res {
            Ok(v) if v.first().map(String::as_str) == Some("1") => {
                self.note_ok();
                AdaptiveVerdict::Allow
            }
            Ok(v) if v.first().map(String::as_str) == Some("0") => {
                self.note_ok();
                match v.get(1).map(String::as_str) {
                    Some("backoff") => {
                        // {0,"backoff",remaining,rate}
                        let remaining = v.get(2).and_then(|s| s.parse::<f64>().ok()).unwrap_or(1.0);
                        AdaptiveVerdict::Throttled {
                            retry_after_secs: Some((remaining.ceil() as u64).max(1)),
                            reason: "backoff",
                        }
                    }
                    _ => {
                        // {0,"rate",prev,curr,ratio,rate} → 用 honest_retry_after 解最早可重试秒数。
                        let prev = v.get(2).and_then(|s| s.parse().ok()).unwrap_or(0.0);
                        let curr = v.get(3).and_then(|s| s.parse().ok()).unwrap_or(0.0);
                        let ratio = v.get(4).and_then(|s| s.parse().ok()).unwrap_or(0.0);
                        let rate = v.get(5).and_then(|s| s.parse::<f64>().ok()).unwrap_or(1.0);
                        AdaptiveVerdict::Throttled {
                            retry_after_secs: honest_retry_after(
                                prev,
                                curr,
                                1.0,
                                rate.max(1.0) as u64,
                                ratio,
                            ),
                            reason: "rate",
                        }
                    }
                }
            }
            Ok(_) => {
                // 形态异常：保守放行（不因解析意外挡流量）。
                AdaptiveVerdict::Allow
            }
            Err(e) => {
                self.note_err(&e, "admit");
                AdaptiveVerdict::Allow // fail-open
            }
        }
    }

    async fn on_upstream_throttle(
        &self,
        scope: &str,
        model: &str,
        slot: Option<&str>,
        retry_after_secs: Option<u64>,
    ) -> Option<f64> {
        let id = Self::pool_id(scope, model, slot);
        let base = Self::base(&id);
        let backoff = retry_after_secs.unwrap_or(self.params.backoff_secs).max(1);
        // codex P2：键 TTL 须 ≥ 退避窗——上游若给超长 Retry-After（如小时/日级配额重置 > STATE_TTL_SECS），
        // 固定 1h TTL 会让 rate/backoff 键早于退避到期 → 提前按 max_rate 重新放行、猛打明说要等更久的上游。
        let ttl = STATE_TTL_SECS.max(backoff);
        let mut conn = self.conn.clone();
        let res: redis::RedisResult<Vec<String>> = redis::Script::new(THROTTLE_LUA)
            .key(&base)
            .key(MODELS_SET_KEY)
            .arg(self.params.decrease_factor.to_string())
            .arg(self.params.min_rate.to_string())
            .arg(self.params.max_rate.to_string())
            .arg(backoff)
            .arg(ttl)
            .arg(&id)
            .invoke_async(&mut conn)
            .await;
        match res {
            Ok(v) if v.first().map(String::as_str) == Some("1") => {
                self.note_ok();
                v.get(1).and_then(|s| s.parse().ok())
            }
            Ok(_) => {
                self.note_ok();
                None // 已在退避窗内、未二次降（突发去重）。
            }
            Err(e) => {
                self.note_err(&e, "on_upstream_throttle");
                None
            }
        }
    }

    async fn on_success(&self, scope: &str, model: &str, slot: Option<&str>) -> Option<f64> {
        let id = Self::pool_id(scope, model, slot);
        let base = Self::base(&id);
        let mut conn = self.conn.clone();
        let res: redis::RedisResult<Vec<String>> = redis::Script::new(SUCCESS_LUA)
            .key(&base)
            .key(MODELS_SET_KEY)
            .arg(self.params.increase_step.to_string())
            .arg(self.params.max_rate.to_string())
            .arg(self.params.probe_window_secs)
            .arg(STATE_TTL_SECS)
            .arg(&id)
            .invoke_async(&mut conn)
            .await;
        match res {
            Ok(v) if v.first().map(String::as_str) == Some("1") => {
                self.note_ok();
                v.get(1).and_then(|s| s.parse().ok())
            }
            Ok(_) => {
                self.note_ok();
                None // 未到回探窗 / 退避中 / 已满。
            }
            Err(e) => {
                self.note_err(&e, "on_success");
                None
            }
        }
    }

    async fn snapshot(&self) -> Vec<AdaptiveModelState> {
        let mut conn = self.conn.clone();
        let models: redis::RedisResult<Vec<String>> = redis::cmd("SMEMBERS")
            .arg(MODELS_SET_KEY)
            .query_async(&mut conn)
            .await;
        let Ok(models) = models else {
            if let Err(e) = models {
                self.note_err(&e, "snapshot");
            }
            return Vec::new();
        };
        let now_res: redis::RedisResult<(u64, u64)> =
            redis::cmd("TIME").query_async(&mut conn).await;
        let now = now_res.map(|(s, _)| s).unwrap_or(0);
        let mut out = Vec::with_capacity(models.len());
        for id in models {
            let base = Self::base(&id);
            let rate: Option<String> = redis::cmd("GET")
                .arg(format!("{base}:rate"))
                .query_async(&mut conn)
                .await
                .ok()
                .flatten();
            let backoff: Option<String> = redis::cmd("GET")
                .arg(format!("{base}:backoff"))
                .query_async(&mut conn)
                .await
                .ok()
                .flatten();
            // codex P2 懒清理：学习态键（rate/backoff）都已 TTL 过期 → 该 (池×模型) 无活跃学习态，从索引集合
            // 移除并跳过（否则陈旧条永留集合、snapshot 越列越长且都显默认 max_rate，误导）。
            if rate.is_none() && backoff.is_none() {
                let _: redis::RedisResult<()> = redis::cmd("SREM")
                    .arg(MODELS_SET_KEY)
                    .arg(&id)
                    .query_async(&mut conn)
                    .await;
                continue;
            }
            // 复合 id = `scope\u{1}model[\u{1}slot]`，拆回二/三维（缺分隔符的旧/异常条目归 __shared__）。
            let (scope, model, slot) = {
                let mut it = id.splitn(3, POOL_SEP);
                match (it.next(), it.next(), it.next()) {
                    (Some(s), Some(m), sl) => {
                        (s.to_string(), m.to_string(), sl.map(str::to_string))
                    }
                    _ => ("__shared__".to_string(), id.clone(), None),
                }
            };
            let permit_rate = rate
                .and_then(|s| s.parse().ok())
                .unwrap_or(self.params.max_rate);
            let backoff_until: u64 = backoff.and_then(|s| s.parse().ok()).unwrap_or(0);
            out.push(AdaptiveModelState {
                scope,
                model,
                slot,
                permit_rate,
                backoff_remaining_secs: backoff_until.saturating_sub(now),
            });
        }
        out.sort_by(|a, b| {
            (a.scope.as_str(), a.model.as_str(), a.slot.as_deref()).cmp(&(
                b.scope.as_str(),
                b.model.as_str(),
                b.slot.as_deref(),
            ))
        });
        out
    }

    async fn backed_off_slots(&self, scope: &str, model: &str, slots: &[&str]) -> HashSet<String> {
        if slots.is_empty() {
            return HashSet::new();
        }
        let keys: Vec<String> = slots
            .iter()
            .map(|s| {
                format!(
                    "{}:backoff",
                    Self::base(&Self::pool_id(scope, model, Some(s)))
                )
            })
            .collect();
        let mut conn = self.conn.clone();
        // 一次 pipeline 取 server TIME + 各槽退避戳。退避戳 = 绝对 epoch（`now + backoff`，见 THROTTLE_LUA），
        // 活跃当且仅当 `boff > now`；键 TTL（≥3600s）远长于退避窗（秒级），故必比 server 钟、不能只查存在。
        // 用服务端 TIME 避免客户端偏斜（同 snapshot）。MGET 跨不同 hash-tag 键在 v1 单实例/主从下无 CROSSSLOT。
        let res: redis::RedisResult<((u64, u64), Vec<Option<String>>)> = redis::pipe()
            .cmd("TIME")
            .cmd("MGET")
            .arg(&keys)
            .query_async(&mut conn)
            .await;
        match res {
            Ok(((now, _micros), boffs)) => {
                self.note_ok();
                slots
                    .iter()
                    .zip(boffs)
                    .filter(|(_, boff)| {
                        boff.as_deref()
                            .and_then(|s| s.parse::<u64>().ok())
                            .is_some_and(|until| until > now)
                    })
                    .map(|(slot, _)| (*slot).to_string())
                    .collect()
            }
            Err(e) => {
                self.note_err(&e, "backed_off_slots");
                HashSet::new() // fail-open：探测失败 → 不跳过任何槽（退回纯轮询）。
            }
        }
    }

    fn degraded(&self) -> bool {
        self.degraded.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ───────────────────── 纯函数（AIMD 核心） ─────────────────────

    #[test]
    fn decrease_halves_and_clamps_to_floor() {
        let p = AimdParams::default(); // factor=0.5, min=1
        assert!((aimd_decrease(100.0, &p) - 50.0).abs() < 1e-9);
        assert!(
            (aimd_decrease(1.5, &p) - 1.0).abs() < 1e-9,
            "降到地板 clamp"
        );
        assert!(
            (aimd_decrease(0.5, &p) - 1.0).abs() < 1e-9,
            "已在地板下 clamp 回 min"
        );
    }

    #[test]
    fn increase_steps_and_clamps_to_ceiling() {
        let p = AimdParams {
            max_rate: 100.0,
            increase_step: 15.0,
            ..AimdParams::default()
        };
        assert!((aimd_increase(50.0, &p) - 65.0).abs() < 1e-9);
        assert!(
            (aimd_increase(95.0, &p) - 100.0).abs() < 1e-9,
            "升到天花板 clamp"
        );
        assert!(
            (aimd_increase(100.0, &p) - 100.0).abs() < 1e-9,
            "已满不越界"
        );
    }

    /// **spike 核心**：闭环收敛模拟——给一个**未知真实上游额度** `ceiling`，证明 AIMD 把许可速率收敛成
    /// 围绕 ceiling 的锯齿（既不跑飞、也不锁死），即"自动发现上游额度"。
    ///
    /// 闭环模型（速率层、忽略亚分钟时序）：每 tick 以当前 `rate` 尝试发送——若 `rate > ceiling` 则上游
    /// 会 429（乘性降），否则成功（加性升）。这正是 TCP 拥塞控制的 AIMD 锯齿，效率 ≈ 0.75×ceiling。
    fn simulate_convergence(ceiling: f64, p: &AimdParams, ticks: usize) -> Vec<f64> {
        let mut rate = p.max_rate; // 起始乐观
        let mut trace = Vec::with_capacity(ticks);
        for _ in 0..ticks {
            if rate > ceiling {
                rate = aimd_decrease(rate, p); // 超额 → 上游 429 → MD
            } else {
                rate = aimd_increase(rate, p); // 未超 → 成功 → AI 回探
            }
            trace.push(rate);
        }
        trace
    }

    #[test]
    fn aimd_converges_around_unknown_ceiling() {
        let p = AimdParams {
            max_rate: 6000.0,
            min_rate: 1.0,
            decrease_factor: 0.5,
            increase_step: 15.0,
            ..AimdParams::default()
        };
        for &ceiling in &[100.0_f64, 600.0, 2000.0] {
            let trace = simulate_convergence(ceiling, &p, 4000);
            // 取后半段稳态窗口（前半段是从 6000 高位降下来的瞬态）。
            let steady = &trace[trace.len() / 2..];
            let max = steady.iter().cloned().fold(f64::MIN, f64::max);
            let min = steady.iter().cloned().fold(f64::MAX, f64::min);
            // ① 不跑飞：稳态峰值不超过 ceiling + 一步（越过即被 429 砍回）。
            assert!(
                max <= ceiling + p.increase_step + 1e-6,
                "ceiling={ceiling} 稳态峰 {max} 不应越过 ceiling+step"
            );
            // ② 不锁死：稳态谷不低于 ceiling/2 的一半余量（锯齿底 ≈ ceiling×0.5），远高于 min_rate。
            assert!(
                min >= ceiling * 0.25,
                "ceiling={ceiling} 稳态谷 {min} 不应砸到地板（应在 ceiling/2 量级）"
            );
            // ③ 确实贴着 ceiling 工作（峰值达到过 ceiling 的 0.9 以上），即真的"发现"了额度。
            assert!(
                max >= ceiling * 0.9,
                "ceiling={ceiling} 稳态峰 {max} 应逼近 ceiling（证明在回探到真实额度）"
            );
        }
    }

    #[test]
    fn burst_of_429s_without_backoff_dedup_would_overshoot_to_floor() {
        // 反证：若不做"退避中不二次降"的突发去重，N 连降会把 rate 砸到地板（过冲）。
        // 这里只验纯 MD 的数学（去重逻辑在 Lua/Redis 层，见触库测试 throttle_dedups_within_backoff）。
        let p = AimdParams {
            max_rate: 6000.0,
            min_rate: 1.0,
            decrease_factor: 0.5,
            ..AimdParams::default()
        };
        let mut rate = 600.0;
        for _ in 0..20 {
            rate = aimd_decrease(rate, &p);
        }
        assert!(
            (rate - 1.0).abs() < 1e-9,
            "20 连降必触地板（故须退避去重防突发过冲）"
        );
    }

    // ───────────────────── Redis 触库（缺 Redis 自跳过）─────────────────────
    // URL 解析走 `fflocore_testsupport::redis_url()`：env `FFLOCORE_TEST_REDIS_URL` 优先，否则起临时容器
    // （P0-0 激活测试中层）。下方各测试用 `#[cfg_attr(not(feature = "test-containers"), ignore)]`——默认 `cargo test`
    // 仍跳过；CI 集成 job `--features test-containers` 时解 ignore，testcontainers 起临时 Redis 真跑。

    async fn test_limiter(params: AimdParams) -> Option<RedisAdaptiveLimiter> {
        Some(RedisAdaptiveLimiter::new(test_conn().await?, params))
    }

    /// 裸 Redis 连接（验键 TTL / 集合成员等内部状态）。
    ///
    /// **仅**在完全无 Redis 可用（`redis_url()` 返 `None`——无 env 且无 Docker/非严格模式）时优雅跳过；
    /// 一旦拿到 URL 却连不上（stale env / 容器不可达），**大声 panic** 而非静默 `None`——否则 AIMD 逻辑
    /// 没跑、集成 job 却假绿，正是 P0-0 要根除的「空心」（codex PR#402 复审点）。与 tenancy `store_or_skip`
    /// 的 `.expect()` 同口径。
    async fn test_conn() -> Option<redis::aio::ConnectionManager> {
        let url = fflocore_testsupport::redis_url().await?;
        let client = redis::Client::open(url).expect("Redis URL 应可解析");
        let conn = redis::aio::ConnectionManager::new(client)
            .await
            .expect("有 Redis URL 却连不上（集成 job 不容静默跳过，否则测试假绿）");
        Some(conn)
    }

    /// 每次运行唯一 model 名（仿 ratelimit nonce）：状态键带 TTL，固定名会撞上残留学习态。
    fn nonce_model(tag: &str) -> String {
        use std::time::{SystemTime, UNIX_EPOCH};
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时间应晚于 UNIX 纪元")
            .as_nanos();
        format!("m_{tag}_{n}")
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "test-containers"),
        ignore = "触 Redis 组：cargo test -p fflocore-metering --features test-containers（或设 FFLOCORE_TEST_REDIS_URL）"
    )]
    async fn fresh_model_admits_at_max_rate() {
        let Some(g) = test_limiter(AimdParams::default()).await else {
            return;
        };
        let m = nonce_model("fresh");
        // 全新模型无学习态 → 按 max_rate 放行（默认 6000 rpm，单发必过）。
        assert_eq!(g.admit("t", &m, None).await, AdaptiveVerdict::Allow);
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "test-containers"),
        ignore = "触 Redis 组：cargo test -p fflocore-metering --features test-containers（或设 FFLOCORE_TEST_REDIS_URL）"
    )]
    async fn throttle_then_backoff_blocks_admission() {
        let Some(g) = test_limiter(AimdParams {
            backoff_secs: 30,
            ..AimdParams::default()
        })
        .await
        else {
            return;
        };
        let m = nonce_model("backoff");
        // 上游 429（无 Retry-After → 默认 30s 退避）→ 准入应被退避挡住，retry_after≈30。
        let newrate = g.on_upstream_throttle("t", &m, None, None).await;
        assert_eq!(newrate, Some(3000.0), "max 6000 砍半 → 3000");
        match g.admit("t", &m, None).await {
            AdaptiveVerdict::Throttled {
                retry_after_secs,
                reason,
            } => {
                assert_eq!(reason, "backoff");
                let r = retry_after_secs.expect("退避应给 Retry-After");
                assert!((28..=30).contains(&r), "退避剩余应≈30s, got {r}");
            }
            AdaptiveVerdict::Allow => panic!("退避窗内应被挡"),
        }
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "test-containers"),
        ignore = "触 Redis 组：cargo test -p fflocore-metering --features test-containers（或设 FFLOCORE_TEST_REDIS_URL）"
    )]
    async fn throttle_dedups_within_backoff() {
        let Some(g) = test_limiter(AimdParams {
            backoff_secs: 30,
            ..AimdParams::default()
        })
        .await
        else {
            return;
        };
        let m = nonce_model("dedup");
        // 第一次降：6000→3000 + 打 30s 退避。
        assert_eq!(
            g.on_upstream_throttle("t", &m, None, None).await,
            Some(3000.0)
        );
        // 退避窗内的二次/三次 429（并发突发）→ 不再降（去重防过冲），返回 None。
        assert_eq!(
            g.on_upstream_throttle("t", &m, None, None).await,
            None,
            "退避中不二次砍半"
        );
        assert_eq!(g.on_upstream_throttle("t", &m, None, None).await, None);
    }

    /// codex P2：退避窗内若来更长 Retry-After 的 429 → 不二次砍半（去重）但**延长退避截止**，
    /// 不丢弃上游公布的更长重置时刻（否则提前放行立刻再 429）。
    #[tokio::test]
    #[cfg_attr(
        not(feature = "test-containers"),
        ignore = "触 Redis 组：cargo test -p fflocore-metering --features test-containers（或设 FFLOCORE_TEST_REDIS_URL）"
    )]
    async fn longer_retry_after_during_backoff_extends_deadline() {
        let Some(g) = test_limiter(AimdParams {
            backoff_secs: 5,
            ..AimdParams::default()
        })
        .await
        else {
            return;
        };
        let m = nonce_model("extend");
        // 第一次 429：短退避（无 Retry-After → 默认 5s）+ 6000→3000。
        assert_eq!(
            g.on_upstream_throttle("t", &m, None, None).await,
            Some(3000.0)
        );
        // 退避中第二次 429 带更长 Retry-After（100s）→ 不二次砍半（None）但延长退避。
        assert_eq!(
            g.on_upstream_throttle("t", &m, None, Some(100)).await,
            None,
            "退避中不二次砍半"
        );
        // admit 应仍被挡且 Retry-After 已延长到 ~100s（而非停在 5s）。
        match g.admit("t", &m, None).await {
            AdaptiveVerdict::Throttled {
                retry_after_secs, ..
            } => {
                let r = retry_after_secs.expect("退避应给 Retry-After");
                assert!(
                    r >= 95,
                    "退避应延长到 ~100s（更长 Retry-After 不被丢），got {r}"
                );
            }
            AdaptiveVerdict::Allow => panic!("应仍在延长后的退避窗内"),
        }
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "test-containers"),
        ignore = "触 Redis 组：cargo test -p fflocore-metering --features test-containers（或设 FFLOCORE_TEST_REDIS_URL）"
    )]
    async fn success_probes_up_after_window() {
        // backoff=1s（短，免久等）、probe_window=0（每次成功都可回探）。
        let Some(g) = test_limiter(AimdParams {
            increase_step: 100.0,
            probe_window_secs: 0,
            backoff_secs: 1,
            ..AimdParams::default()
        })
        .await
        else {
            return;
        };
        let m = nonce_model("probe");
        // 先 429 一档建立 < max 的 rate（6000→3000）+ 打 1s 退避。
        assert_eq!(
            g.on_upstream_throttle("t", &m, None, None).await,
            Some(3000.0)
        );
        // 退避中成功不回探（返回 None）。
        assert_eq!(g.on_success("t", &m, None).await, None, "退避中不回探");
        // 等退避（1s）过。
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        // 回探：3000 + 100 = 3100。
        assert_eq!(
            g.on_success("t", &m, None).await,
            Some(3100.0),
            "退避过后成功应 +step 回探"
        );
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "test-containers"),
        ignore = "触 Redis 组：cargo test -p fflocore-metering --features test-containers（或设 FFLOCORE_TEST_REDIS_URL）"
    )]
    async fn snapshot_lists_learned_models() {
        let Some(g) = test_limiter(AimdParams::default()).await else {
            return;
        };
        let m = nonce_model("snap");
        g.on_upstream_throttle("t", &m, None, Some(10)).await; // 建立学习态 6000→3000 + 10s 退避。
        let snap = g.snapshot().await;
        let row = snap
            .iter()
            .find(|s| s.model == m)
            .expect("snapshot 应含该模型");
        assert_eq!(row.permit_rate, 3000.0);
        assert!(
            row.backoff_remaining_secs >= 8,
            "退避剩余应≈10s, got {}",
            row.backoff_remaining_secs
        );
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "test-containers"),
        ignore = "触 Redis 组：cargo test -p fflocore-metering --features test-containers（或设 FFLOCORE_TEST_REDIS_URL）"
    )]
    async fn rate_exhaustion_throttles_admission() {
        // 把 max_rate 设极低（2 rpm）→ 第 3 个请求当窗即被滑窗挡（weighted+1 > rate）。
        let Some(g) = test_limiter(AimdParams {
            max_rate: 2.0,
            ..AimdParams::default()
        })
        .await
        else {
            return;
        };
        let m = nonce_model("exhaust");
        let mut allowed = 0;
        for _ in 0..5 {
            if g.admit("t", &m, None).await == AdaptiveVerdict::Allow {
                allowed += 1;
            }
        }
        assert_eq!(allowed, 2, "max_rate=2 → 当窗恰放行 2 个");
    }

    /// 方案 A per-key 隔离（核心修复）：同 (scope, model) 下把 slotA 打进退避，slotB 的准入**不连坐**
    /// （修「一把烂 key 拖垮全池」）；不带 slot 的模型级键也与两者独立。
    #[tokio::test]
    #[cfg_attr(
        not(feature = "test-containers"),
        ignore = "触 Redis 组：cargo test -p fflocore-metering --features test-containers（或设 FFLOCORE_TEST_REDIS_URL）"
    )]
    async fn per_key_backoff_isolated_across_slots() {
        let Some(g) = test_limiter(AimdParams {
            backoff_secs: 30,
            ..AimdParams::default()
        })
        .await
        else {
            return;
        };
        let m = nonce_model("perkey");
        // slotA 被上游 429 → 只降/退避 (scope, model, slotA)。
        assert_eq!(
            g.on_upstream_throttle("t", &m, Some("keyA"), None).await,
            Some(3000.0)
        );
        // slotA 的准入被退避挡住。
        assert!(matches!(
            g.admit("t", &m, Some("keyA")).await,
            AdaptiveVerdict::Throttled { .. }
        ));
        // slotB（同模型另一把 key）不受连坐，仍按 max_rate 放行——正是修复点。
        assert_eq!(g.admit("t", &m, Some("keyB")).await, AdaptiveVerdict::Allow);
        // 不带 slot 的模型级键也独立、未被 slotA 的退避影响。
        assert_eq!(g.admit("t", &m, None).await, AdaptiveVerdict::Allow);
    }

    /// Phase 2 只读退避探针：把 slotA 打进退避后，`backed_off_slots` 应**只**报 slotA（未 429 的 slotB、
    /// 无学习态的 slotC 不报）；且探针**无副作用**——探测后 slotB 准入仍按 max_rate 放行（不像 `admit` 消耗
    /// 滑窗）。这是凭证轮换跳过冷却中死 key（Phase 2）的判定源。
    #[tokio::test]
    #[cfg_attr(
        not(feature = "test-containers"),
        ignore = "触 Redis 组：cargo test -p fflocore-metering --features test-containers（或设 FFLOCORE_TEST_REDIS_URL）"
    )]
    async fn backed_off_slots_reports_only_slots_in_backoff() {
        let Some(g) = test_limiter(AimdParams {
            backoff_secs: 30,
            ..AimdParams::default()
        })
        .await
        else {
            return;
        };
        let m = nonce_model("skipprobe");
        // slotA 上游 429 → 进退避窗；slotB 从未 429；slotC 从无学习态。
        assert_eq!(
            g.on_upstream_throttle("t", &m, Some("keyA"), None).await,
            Some(3000.0)
        );
        let backed = g.backed_off_slots("t", &m, &["keyA", "keyB", "keyC"]).await;
        assert!(backed.contains("keyA"), "退避中的 keyA 应被报为死 key");
        assert!(!backed.contains("keyB"), "从未 429 的 keyB 不应被报");
        assert!(!backed.contains("keyC"), "无学习态的 keyC 不应被报");
        assert_eq!(backed.len(), 1, "只有 keyA 在退避：{backed:?}");
        // 无副作用：探测后 keyB 准入仍 max_rate 放行（探针只读、不消耗滑窗计数）。
        assert_eq!(g.admit("t", &m, Some("keyB")).await, AdaptiveVerdict::Allow);
        // 空候选 → 空集（不触 MGET 空参错误）。
        assert!(g.backed_off_slots("t", &m, &[]).await.is_empty());
    }

    #[tokio::test]
    // 无需真 Redis（连死端口验 fail-open），但归入同一 feature 门以随集成 job 一起真跑。
    #[cfg_attr(
        not(feature = "test-containers"),
        ignore = "触 Redis 组：cargo test -p fflocore-metering --features test-containers"
    )]
    async fn fail_open_on_bad_redis() {
        let client = redis::Client::open("redis://127.0.0.1:6390").unwrap(); // 无人监听
        let Ok(conn) = redis::aio::ConnectionManager::new(client).await else {
            return;
        };
        let g = RedisAdaptiveLimiter::new(conn, AimdParams::default());
        // Redis 挂 → 准入放行（fail-open）+ degraded 置位。
        assert_eq!(g.admit("t", "m_fo", None).await, AdaptiveVerdict::Allow);
        assert!(g.degraded(), "degraded 应置位");
    }

    /// codex P2①：admit **不**把未校验 model 名写进索引集合（客户端可送任意名，admit 早于内核校验）。
    #[tokio::test]
    #[cfg_attr(
        not(feature = "test-containers"),
        ignore = "触 Redis 组：cargo test -p fflocore-metering --features test-containers（或设 FFLOCORE_TEST_REDIS_URL）"
    )]
    async fn admit_does_not_index_unvalidated_models() {
        let Some(g) = test_limiter(AimdParams::default()).await else {
            return;
        };
        let m = nonce_model("unvalidated");
        for _ in 0..3 {
            let _ = g.admit("t", &m, None).await; // 模拟客户端反复送任意/不存在 model 名
        }
        let Some(mut conn) = test_conn().await else {
            return;
        };
        let is_member: bool = redis::cmd("SISMEMBER")
            .arg(MODELS_SET_KEY)
            .arg(RedisAdaptiveLimiter::pool_id("t", &m, None))
            .query_async(&mut conn)
            .await
            .unwrap_or(false);
        assert!(
            !is_member,
            "admit 不应把未校验 model 名写入 arl:models（防垃圾名无界堆积）"
        );
    }

    /// codex P2①：snapshot 懒清理——学习态键已 TTL 过期、只剩集合成员的"幽灵"模型应被跳过并移出索引。
    #[tokio::test]
    #[cfg_attr(
        not(feature = "test-containers"),
        ignore = "触 Redis 组：cargo test -p fflocore-metering --features test-containers（或设 FFLOCORE_TEST_REDIS_URL）"
    )]
    async fn snapshot_prunes_ghost_models() {
        let Some(g) = test_limiter(AimdParams::default()).await else {
            return;
        };
        let ghost = nonce_model("ghost");
        let ghost_id = RedisAdaptiveLimiter::pool_id("t", &ghost, None);
        let Some(mut conn) = test_conn().await else {
            return;
        };
        // 手动塞一个没有任何 rate/backoff 键的集合成员（模拟 TTL 过期后只剩索引残留）。
        let _: redis::RedisResult<()> = redis::cmd("SADD")
            .arg(MODELS_SET_KEY)
            .arg(&ghost_id)
            .query_async(&mut conn)
            .await;
        let snap = g.snapshot().await;
        assert!(
            !snap.iter().any(|s| s.model == ghost),
            "无活跃学习态的幽灵模型应被 snapshot 跳过"
        );
        let still: bool = redis::cmd("SISMEMBER")
            .arg(MODELS_SET_KEY)
            .arg(&ghost_id)
            .query_async(&mut conn)
            .await
            .unwrap_or(true);
        assert!(!still, "幽灵模型应已被懒清理出索引集合");
    }

    /// codex P2②：上游给的超长 Retry-After（> STATE_TTL_SECS）下，退避键 TTL 须 ≥ 退避窗，不被固定 1h 截断。
    #[tokio::test]
    #[cfg_attr(
        not(feature = "test-containers"),
        ignore = "触 Redis 组：cargo test -p fflocore-metering --features test-containers（或设 FFLOCORE_TEST_REDIS_URL）"
    )]
    async fn long_retry_after_extends_key_ttl_past_default() {
        let Some(g) = test_limiter(AimdParams::default()).await else {
            return;
        };
        let m = nonce_model("longboff");
        let long = STATE_TTL_SECS + 1400; // 5000s > 默认 3600s
        g.on_upstream_throttle("t", &m, None, Some(long)).await;
        let Some(mut conn) = test_conn().await else {
            return;
        };
        let base = RedisAdaptiveLimiter::base(&RedisAdaptiveLimiter::pool_id("t", &m, None));
        let boff_ttl: i64 = redis::cmd("TTL")
            .arg(format!("{base}:backoff"))
            .query_async(&mut conn)
            .await
            .unwrap_or(-2);
        let rate_ttl: i64 = redis::cmd("TTL")
            .arg(format!("{base}:rate"))
            .query_async(&mut conn)
            .await
            .unwrap_or(-2);
        // 两键 TTL 都应 ≈ long（≥ long-60 容运行抖动），证明没被 3600 截断。
        assert!(
            boff_ttl >= (long as i64) - 60,
            "backoff 键 TTL 应 ≥ 退避窗(~{long}s)，未被默认 3600 截断, got {boff_ttl}"
        );
        assert!(
            rate_ttl >= (long as i64) - 60,
            "rate 键 TTL 同步延长, got {rate_ttl}"
        );
    }
}
