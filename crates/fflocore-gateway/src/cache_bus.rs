//! 跨副本鉴权缓存失效广播（多副本语义 v1 切片，codebase-analysis §4 P1「缓存失效是进程内的」）。
//!
//! 单副本 [`TenantResolver::invalidate_all`](crate::auth::TenantResolver::invalidate_all) 只清**本进程**
//! moka 缓存——多副本部署时一个副本停用/改 vkey 后，**其他**副本仍按 ≤TTL（默认 30s）服务陈旧鉴权
//! （被撤 key 的续访问窗口）。本模块经 Redis pub/sub 把失效信号广播给**所有**副本：任一副本本地失效时
//! [`broadcast`](InvalidationPublisher::broadcast)，每副本订阅者收到即清本地缓存，撤销传播从 ≤TTL 降到 ~ms。
//!
//! **fail-open**（遵 §4「fail-open 用在旁路/优化」doctrine）：广播是优化——本地失效恒生效、≤TTL 兜底仍在，
//! 故 Redis 抖动只损失即时跨副本传播，**绝不**阻断鉴权或拖垮启动。自回显（本副本收到自己广播）会重复清一次
//! 本地缓存，幂等无害，故**不**带 instance-id 自跳过（省一层复杂度）。
//!
//! 粒度：广播粗信号「清鉴权缓存」（对齐本地 `invalidate_all` 的整清语义，admin 改的是 `vkey_id`、缓存键是
//! `key_hash`，整清比按键失效更稳）。凭证缓存跨副本失效是后续切片（本卡只闭鉴权撤销这个安全窗口）。

use std::time::Duration;

use futures::StreamExt;
use redis::AsyncCommands;

use crate::state::AppState;

/// 失效广播 Redis channel（所有副本订阅同一 channel）。
pub const INVALIDATE_CHANNEL: &str = "fflocore:cache:invalidate";
/// 广播 payload：任一消息即「清本地鉴权缓存」信号（内容本身无意义，自回显幂等）。
const INVALIDATE_SIGNAL: &str = "auth";
/// 订阅断线重连 backoff（Redis 抖动时不忙等打满 CPU）。
const RECONNECT_BACKOFF: Duration = Duration::from_secs(2);

/// 跨副本失效广播发布器：持一个自动重连的 [`ConnectionManager`](redis::aio::ConnectionManager)，
/// [`broadcast`](Self::broadcast) 往 [`INVALIDATE_CHANNEL`] 发失效信号。`clone` 廉价（CM 内部 Arc）。
#[derive(Clone)]
pub struct InvalidationPublisher {
    conn: redis::aio::ConnectionManager,
}

impl InvalidationPublisher {
    pub fn new(conn: redis::aio::ConnectionManager) -> Self {
        Self { conn }
    }

    /// fire-and-forget 广播失效信号。失败 → warn + metric（**fail-open**：本地已失效，仅跨副本传播受损，
    /// ≤TTL 兜底仍在）。`PUBLISH` 走 `ConnectionManager`（自动重连），不可与订阅连接复用。
    pub async fn broadcast(&self) {
        let mut conn = self.conn.clone();
        match conn
            .publish::<_, _, ()>(INVALIDATE_CHANNEL, INVALIDATE_SIGNAL)
            .await
        {
            Ok(()) => {
                metrics::counter!(
                    fflocore_observability::names::CACHE_INVALIDATION_PUBLISHED_TOTAL
                )
                .increment(1);
            }
            Err(e) => {
                tracing::warn!(error = %e, "跨副本缓存失效广播失败（本地已失效，仅跨副本传播受损）");
                metrics::counter!(
                    fflocore_observability::names::CACHE_INVALIDATION_PUBLISH_FAILURES_TOTAL
                )
                .increment(1);
            }
        }
    }
}

/// 起跨副本失效订阅者后台任务：监听 [`INVALIDATE_CHANNEL`]，收到信号即清**本地**鉴权缓存（**不**再回广播，
/// 避免环）。断线自动重连（[`RECONNECT_BACKOFF`] 退避）——Redis 抖动不致永久失联。boot 期 spawn 一次、随进程存活。
pub fn spawn_invalidation_subscriber(state: AppState, client: redis::Client) {
    tokio::spawn(async move {
        loop {
            if let Err(e) = run_subscriber(&state, &client).await {
                tracing::warn!(error = %e, "跨副本缓存失效订阅中断，退避后重连");
            }
            // 流正常结束（连接关闭）或出错都退避后重连——绝不让订阅永久失联（否则退化回 ≤TTL）。
            tokio::time::sleep(RECONNECT_BACKOFF).await;
        }
    });
}

/// 单次订阅会话：建 pubsub 连接 → 订阅 → 逐消息清本地鉴权缓存。连接断开 → 返回（上层重连）。
async fn run_subscriber(state: &AppState, client: &redis::Client) -> redis::RedisResult<()> {
    let mut pubsub = client.get_async_pubsub().await?;
    pubsub.subscribe(INVALIDATE_CHANNEL).await?;
    tracing::info!(channel = INVALIDATE_CHANNEL, "跨副本缓存失效订阅就绪");
    let mut stream = pubsub.on_message();
    while stream.next().await.is_some() {
        // 任一消息 = 「清本地鉴权缓存」信号（含他副本广播，可含自回显，幂等无害）。
        // 只清本地、**不**回广播——避免广播风暴/环。
        state.invalidate_auth_cache_local();
        metrics::counter!(fflocore_observability::names::CACHE_INVALIDATION_RECEIVED_TOTAL)
            .increment(1);
    }
    Ok(()) // 流结束（连接关闭）→ 上层退避重连
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_is_stable() {
        // channel 名是跨副本契约——所有副本必须订/发同一个，改名即广播失联（防误改）。
        assert_eq!(INVALIDATE_CHANNEL, "fflocore:cache:invalidate");
    }

    /// **fail-open**：Redis 不可达时 `broadcast` 不得 panic（publish 的 Err 被 warn 吞掉，本地失效已生效）。
    /// 仿 ratelimit 的 `fail_open_on_bad_redis`：连不上则建不出 CM、跳过；建出则验 broadcast 静默不 panic。
    #[tokio::test]
    async fn broadcast_fail_open_on_dead_redis() {
        let client = redis::Client::open("redis://127.0.0.1:6391").unwrap(); // 无人监听
        let Ok(conn) = redis::aio::ConnectionManager::new(client).await else {
            return; // 连不上 → 建不出 CM；本测只断言"建出后 broadcast 不 panic"
        };
        let publisher = InvalidationPublisher::new(conn);
        publisher.broadcast().await; // 不 panic 即过（fail-open）
    }
}
