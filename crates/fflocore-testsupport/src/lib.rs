//! 触库集成测试支撑（dev-only）：按需起临时 PG / Redis / ClickHouse / S3 替身 / Vault 容器，或复用 env 指向的 dev 栈。
//!
//! ⚠️ **S3 替身用 `adobe/s3mock`，不再用 MinIO**（2026-10-02 改）：`quay.io/minio/minio` 现在对匿名拉取
//! 返回 `unauthorized: access to the requested resource is not authorized`（同刻对照组 `prometheus/node-exporter`
//! 匿名 200 ⇒ 不是限流、也不是本机网络），Docker Hub 上 `minio/minio` 整个仓库也已查无（`object not found`），
//! 本机 docker 里亦无该镜像缓存 ⇒ **MinIO 的镜像不再公开可拉**（本仓 `docker-compose.yml` /
//! `docker-compose.retention.yml` 里的 `minio/minio`、`minio/mc` 受同一问题影响，尚未处置）。
//!
//! 解析顺序（[`database_url`] / [`redis_url`] / [`clickhouse_url`] / [`s3_config`] / [`vault_config`] 同构）：
//!   1. 若设了 `FFLOCORE_TEST_DATABASE_URL` / `FFLOCORE_TEST_REDIS_URL` 且非空 → 直接用（本地 dev 栈 / `--ignored` 复现路径）。
//!   2. 否则起一个**每测试二进制共享**的临时容器（testcontainers），返回其映射端口 URL。
//!   3. 容器起不来（无 Docker daemon）时：
//!      · 设了 `FFLOCORE_TEST_CONTAINERS=1`（CI 集成 job）→ **panic 大声失败**（防金字塔空心的静默跳过）；
//!      · 否则 → 返回 `None` 优雅跳过（本地无 Docker 随手跑 `--ignored` 不炸）。
//!
//! 容器句柄存进进程级 [`OnceCell`]，测试二进制退出前不 drop（同二进制内所有触库测试共享一个容器）；
//! 进程退出后由 testcontainers 的 Ryuk 兜底清理。PG tag 固定 `17-alpine` 对齐 dev/prod 栈，
//! 避免 testcontainers-modules 默认 `11-alpine` 镜像与迁移所需特性错配。
//!
//! **凭证红线**：本 crate 不含任何真实 key；容器用 testcontainers 的一次性默认口令（postgres/postgres）。

use testcontainers_modules::clickhouse::ClickHouse;
use testcontainers_modules::hashicorp_vault::HashicorpVault;
use testcontainers_modules::postgres::Postgres;
use testcontainers_modules::redis::Redis;
use testcontainers_modules::testcontainers::core::{ContainerPort, WaitFor};
use testcontainers_modules::testcontainers::runners::AsyncRunner;
use testcontainers_modules::testcontainers::{ContainerAsync, GenericImage, ImageExt};
use tokio::sync::OnceCell;

/// CI 集成 job 置 `FFLOCORE_TEST_CONTAINERS=1`：容器起不来时**大声 panic**（不静默跳过）。
fn require_containers() -> bool {
    std::env::var("FFLOCORE_TEST_CONTAINERS")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

fn env_url(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|u| !u.trim().is_empty())
}

/// 起容器用的重试参数：3 次尝试 + 2s 起的线性退避。
///
/// 3 次足够覆盖「镜像拉取被截断」这类瞬时抖动；再多只是把一次网络问题拖成长尾，门禁并不因此更可信。
const START_ATTEMPTS: u32 = 3;
const START_BACKOFF_BASE: std::time::Duration = std::time::Duration::from_secs(2);

// 策略下限是**编译期**不变量：`attempts = 1` 等于没做这件事，退避为 0 则重试变成忙等。
// 破了直接编译不过，不必等跑测试才发现（也免得这两条在 review 里被当成空断言放过去）。
const _: () = assert!(
    START_ATTEMPTS >= 2,
    "至少给一次重试机会，否则这一刀等于白写"
);
const _: () = assert!(!START_BACKOFF_BASE.is_zero(), "退避不能是 0（忙等）");

/// 起容器时**有限重试**——镜像拉取是这条链上唯一的外部依赖，不该让门禁的成败交给一次 TCP 流。
///
/// **为什么必要（实测）**：2026-10-02 的 CI `integration` job 挂在
/// `failed to pull the image 'clickhouse/clickhouse-server:23.3.8.21-alpine', error: bytes remaining on stream`
/// —— 那是**镜像拉取被中途截断**（registry / 网络瞬时），不是用例逻辑或代码问题：同一文件里另外 4 个
/// 用例都过了，单独重跑该 job 即绿。而 CI runner 每次都是冷缓存，五类镜像（PG / Redis / ClickHouse /
/// s3mock / Vault）每个都得真拉一遍，任一被截断就把整条门禁染红——「CI 红 = 真问题」是这仓赖以工作的
/// 前提，正被这件事一点点吃掉。
///
/// **不掩盖失败**：每次重试都打一行 `[retry]`；全部用尽后把**最后一次**的原始错误带出去，
/// [`resolve_failure`] 照旧在 CI 大声 panic（错误文案会带上尝试次数，与「一次就死」可区分）。
///
/// 只管**拉起容器**这一步（拉镜像 + 起进程 + 就绪探测都在 `.start()` 里）。之后的
/// `get_host_port_ipv4` 是本地 docker API 调用、不走网络，不在此列。
async fn start_with_retry<T, E, F, Fut>(what: &str, start: F) -> Result<T, String>
where
    E: std::fmt::Display,
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
{
    retrying(what, START_ATTEMPTS, START_BACKOFF_BASE, start).await
}

/// [`start_with_retry`] 的策略部分单独成函数，好让用例用零退避验证循环本身。
async fn retrying<T, E, F, Fut>(
    what: &str,
    attempts: u32,
    backoff_base: std::time::Duration,
    mut start: F,
) -> Result<T, String>
where
    E: std::fmt::Display,
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
{
    debug_assert!(attempts >= 1, "至少要试一次，否则等于静默跳过");
    let mut last = String::new();
    for n in 1..=attempts {
        match start().await {
            Ok(v) => return Ok(v),
            Err(e) => {
                last = e.to_string();
                if n < attempts {
                    let backoff = backoff_base * n;
                    eprintln!(
                        "[retry] {what} 容器启动失败（第 {n}/{attempts} 次）：{last}；{backoff:?} 后重试"
                    );
                    tokio::time::sleep(backoff).await;
                }
            }
        }
    }
    Err(format!(
        "{attempts} 次尝试均失败（镜像拉取/起容器）；最后一次：{last}"
    ))
}

static PG: OnceCell<(ContainerAsync<Postgres>, String)> = OnceCell::const_new();
static REDIS: OnceCell<(ContainerAsync<Redis>, String)> = OnceCell::const_new();
static CLICKHOUSE: OnceCell<(ContainerAsync<ClickHouse>, String)> = OnceCell::const_new();
static S3MOCK: OnceCell<(ContainerAsync<GenericImage>, S3TestConfig)> = OnceCell::const_new();
static VAULT: OnceCell<(ContainerAsync<HashicorpVault>, (String, String))> = OnceCell::const_new();

/// S3 触库测试配置：endpoint + bucket + 凭证 + region。由 [`s3_config`] 返回。
///
/// **注意**：容器路径下 bucket **未必已预建** —— 调用方 `S3Client::new(..)` 后须先 `ensure_bucket().await`
/// （幂等）再读写（s3mock 那条已按下面 [`start_s3mock`] 的说明预建，但幂等兜底保持不变）。
/// env 路径下 bucket 一般已由本地 dev 栈建好，`ensure_bucket` 亦幂等无害。
#[derive(Clone, Debug)]
pub struct S3TestConfig {
    pub endpoint: String,
    pub bucket: String,
    pub access_key: String,
    pub secret_key: String,
    pub region: String,
}

/// Postgres 连接串：env `FFLOCORE_TEST_DATABASE_URL` 优先，否则起临时容器（`17-alpine`）。
///
/// 无 Docker 时按 `FFLOCORE_TEST_CONTAINERS` 决定 panic（CI）/ 返回 `None`（本地优雅跳过）。
pub async fn database_url() -> Option<String> {
    if let Some(u) = env_url("FFLOCORE_TEST_DATABASE_URL") {
        return Some(u);
    }
    match PG.get_or_try_init(start_pg).await {
        Ok((_, url)) => Some(url.clone()),
        Err(e) => resolve_failure("FFLOCORE_TEST_DATABASE_URL", "Postgres", &e),
    }
}

async fn start_pg() -> Result<(ContainerAsync<Postgres>, String), String> {
    let node = start_with_retry("Postgres", || async {
        Postgres::default().with_tag("17-alpine").start().await
    })
    .await?;
    let port = node
        .get_host_port_ipv4(5432)
        .await
        .map_err(|e| e.to_string())?;
    let url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");
    Ok((node, url))
}

/// Redis 连接串：env `FFLOCORE_TEST_REDIS_URL` 优先，否则起临时容器。
///
/// 无 Docker 时按 `FFLOCORE_TEST_CONTAINERS` 决定 panic（CI）/ 返回 `None`（本地优雅跳过）。
pub async fn redis_url() -> Option<String> {
    if let Some(u) = env_url("FFLOCORE_TEST_REDIS_URL") {
        return Some(u);
    }
    match REDIS.get_or_try_init(start_redis).await {
        Ok((_, url)) => Some(url.clone()),
        Err(e) => resolve_failure("FFLOCORE_TEST_REDIS_URL", "Redis", &e),
    }
}

async fn start_redis() -> Result<(ContainerAsync<Redis>, String), String> {
    let node = start_with_retry("Redis", || async { Redis::default().start().await }).await?;
    let port = node
        .get_host_port_ipv4(6379)
        .await
        .map_err(|e| e.to_string())?;
    let url = format!("redis://127.0.0.1:{port}");
    Ok((node, url))
}

/// 容器起不来时的统一裁定：CI（`FFLOCORE_TEST_CONTAINERS=1`）大声 panic，本地优雅返回 `None`。
/// 泛型化以复用于所有 `*_url` / `*_config` helper（返回类型各异）。
fn resolve_failure<T>(env_key: &str, what: &str, err: &str) -> Option<T> {
    assert!(
        !require_containers(),
        "FFLOCORE_TEST_CONTAINERS=1 但起 {what} 容器失败（需 Docker daemon）：{err}"
    );
    eprintln!(
        "[skip] 未设 {env_key} 且 {what} 容器起不来（{err}）；设 {env_key} 或起 Docker 后重试"
    );
    None
}

/// ClickHouse HTTP 连接串：env `FFLOCORE_TEST_CLICKHOUSE_URL` 优先，否则起临时容器。
///
/// 容器返回 `http://127.0.0.1:<port>`——无 `user:pass`（匿名 `default` 用户）、无 path
/// （[`fflocore_retention` 的] `from_url` 解析为 `default` 库，容器已建）。`ensure_table` 幂等建表即可用。
/// 无 Docker 时按 `FFLOCORE_TEST_CONTAINERS` 决定 panic（CI）/ 返回 `None`（本地优雅跳过）。
pub async fn clickhouse_url() -> Option<String> {
    if let Some(u) = env_url("FFLOCORE_TEST_CLICKHOUSE_URL") {
        return Some(u);
    }
    match CLICKHOUSE.get_or_try_init(start_clickhouse).await {
        Ok((_, url)) => Some(url.clone()),
        Err(e) => resolve_failure("FFLOCORE_TEST_CLICKHOUSE_URL", "ClickHouse", &e),
    }
}

async fn start_clickhouse() -> Result<(ContainerAsync<ClickHouse>, String), String> {
    let node = start_with_retry("ClickHouse", || async {
        ClickHouse::default().start().await
    })
    .await?;
    let port = node
        .get_host_port_ipv4(8123)
        .await
        .map_err(|e| e.to_string())?;
    let url = format!("http://127.0.0.1:{port}");
    Ok((node, url))
}

/// S3 测试配置：四个 `FFLOCORE_TEST_S3_*` env（+ 可选 `_REGION`）全设时用之，否则起临时 `adobe/s3mock`
/// （凭证任意非空即被接受，bucket `fflocore-test` 预建）。
/// 无 Docker 时按 `FFLOCORE_TEST_CONTAINERS` 决定 panic（CI）/ 返回 `None`（本地优雅跳过）。
pub async fn s3_config() -> Option<S3TestConfig> {
    if let Some(cfg) = env_s3_config() {
        return Some(cfg);
    }
    match S3MOCK.get_or_try_init(start_s3mock).await {
        Ok((_, cfg)) => Some(cfg.clone()),
        Err(e) => resolve_failure("FFLOCORE_TEST_S3_*", "s3mock", &e),
    }
}

/// 四个 `FFLOCORE_TEST_S3_*` 全设时返回 env 配置（本地 dev 栈 / `--ignored` 复现路径），否则 `None`。
fn env_s3_config() -> Option<S3TestConfig> {
    Some(S3TestConfig {
        endpoint: env_url("FFLOCORE_TEST_S3_ENDPOINT")?,
        bucket: env_url("FFLOCORE_TEST_S3_BUCKET")?,
        access_key: env_url("FFLOCORE_TEST_S3_ACCESS_KEY")?,
        secret_key: env_url("FFLOCORE_TEST_S3_SECRET_KEY")?,
        region: env_url("FFLOCORE_TEST_S3_REGION").unwrap_or_else(|| "us-east-1".into()),
    })
}

/// 起一个 S3 测试替身（`adobe/s3mock`，为什么不是 MinIO 见本文件头部）。
///
/// 选它四点：① 轻量、专为 S3 测试而生、仍活跃发布；② **默认不校验 SigV4 签名**（任意非空凭证即可，
/// 正好匹配本仓自建签名客户端）；③ path-style 寻址与本仓 `S3Client` 一致（`fflocore-retention::s3`
/// 的 `s3_object_url_is_path_style`）；④ 默认端口 **9090**，且启动日志有稳定的
/// `Started S3MockApplication` 可作就绪判据（不靠固定 sleep）。
///
/// 预建 bucket 走 `COM_ADOBE_TESTING_S3MOCK_STORE_INITIAL_BUCKETS`；调用方的 `ensure_bucket()` 仍保留为
/// 幂等兜底，这里预建只是少走一条失败路径。
async fn start_s3mock() -> Result<(ContainerAsync<GenericImage>, S3TestConfig), String> {
    let node = start_with_retry("s3mock", || async {
        GenericImage::new("adobe/s3mock", "5.2.3")
            .with_exposed_port(ContainerPort::Tcp(9090))
            .with_wait_for(WaitFor::message_on_stdout("Started S3MockApplication"))
            .with_env_var(
                "COM_ADOBE_TESTING_S3MOCK_STORE_INITIAL_BUCKETS",
                "fflocore-test",
            )
            .start()
            .await
    })
    .await?;
    let port = node
        .get_host_port_ipv4(9090)
        .await
        .map_err(|e| e.to_string())?;
    let cfg = S3TestConfig {
        endpoint: format!("http://127.0.0.1:{port}"),
        bucket: "fflocore-test".to_string(),
        // s3mock 默认不校验签名 ⇒ 凭证取任意非空值即可（仍是一次性测试口令，不含任何真实 key）。
        access_key: "s3mock-test".to_string(),
        secret_key: "s3mock-test".to_string(),
        region: "us-east-1".to_string(),
    };
    Ok((node, cfg))
}

/// Vault dev 配置 `(addr, token)`：env `FFLOCORE_TEST_VAULT_ADDR` + `_TOKEN` 全设时用之，否则起临时 dev Vault
/// （root token `myroot`、KV v2 挂载于 `secret/`）。
/// 无 Docker 时按 `FFLOCORE_TEST_CONTAINERS` 决定 panic（CI）/ 返回 `None`（本地优雅跳过）。
pub async fn vault_config() -> Option<(String, String)> {
    if let (Some(addr), Some(token)) = (
        env_url("FFLOCORE_TEST_VAULT_ADDR"),
        env_url("FFLOCORE_TEST_VAULT_TOKEN"),
    ) {
        return Some((addr, token));
    }
    match VAULT.get_or_try_init(start_vault).await {
        Ok((_, cfg)) => Some(cfg.clone()),
        Err(e) => resolve_failure("FFLOCORE_TEST_VAULT_ADDR/_TOKEN", "Vault", &e),
    }
}

async fn start_vault() -> Result<(ContainerAsync<HashicorpVault>, (String, String)), String> {
    let node = start_with_retry("Vault", || async {
        HashicorpVault::default().start().await
    })
    .await?;
    let port = node
        .get_host_port_ipv4(8200)
        .await
        .map_err(|e| e.to_string())?;
    Ok((
        node,
        (format!("http://127.0.0.1:{port}"), "myroot".to_string()),
    ))
}

#[cfg(test)]
mod tests {
    use super::retrying;
    use std::cell::Cell;
    use std::time::Duration;

    /// 假错误：只为带上可断言的文案，不必构造真的 testcontainers 错误类型。
    #[derive(Debug)]
    struct FakeErr(&'static str);

    impl std::fmt::Display for FakeErr {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "{}", self.0)
        }
    }

    /// 前两次「拉取被截断」、第三次成功 ⇒ 返回 Ok，且恰好试了 3 次（不退化成一次，也不多试）。
    #[tokio::test]
    async fn retries_transient_pull_failures_and_succeeds() {
        let calls = Cell::new(0u32);
        let calls_ref = &calls;
        let out: Result<&'static str, String> = retrying("Fake", 3, Duration::ZERO, || {
            calls_ref.set(calls_ref.get() + 1);
            let n = calls_ref.get();
            async move {
                if n < 3 {
                    Err(FakeErr("bytes remaining on stream"))
                } else {
                    Ok("container")
                }
            }
        })
        .await;

        assert_eq!(out.unwrap(), "container");
        assert_eq!(calls.get(), 3, "应重试到成功为止");
    }

    /// 三次都失败 ⇒ Err，且文案带上尝试次数与**最后一次**的错误原文 —— 重试不许把失败吞掉。
    #[tokio::test]
    async fn gives_up_after_attempts_and_keeps_last_error() {
        let calls = Cell::new(0u32);
        let calls_ref = &calls;
        let out: Result<&'static str, String> = retrying("ClickHouse", 3, Duration::ZERO, || {
            calls_ref.set(calls_ref.get() + 1);
            async move { Err::<&'static str, _>(FakeErr("bytes remaining on stream")) }
        })
        .await;

        assert_eq!(calls.get(), 3, "用尽即止，不许无限重试");
        let msg = out.unwrap_err();
        assert!(msg.contains("3 次尝试均失败"), "{msg}");
        assert!(
            msg.contains("bytes remaining on stream"),
            "最后一次的错误原文必须原样带出去（否则排障时只剩一句「起不来」）：{msg}"
        );
    }

    /// `attempts = 1` ⇒ 不重试。策略与循环解耦后的边界行为。
    #[tokio::test]
    async fn single_attempt_does_not_retry() {
        let calls = Cell::new(0u32);
        let calls_ref = &calls;
        let out: Result<&'static str, String> = retrying("Fake", 1, Duration::ZERO, || {
            calls_ref.set(calls_ref.get() + 1);
            async move { Err::<&'static str, _>(FakeErr("nope")) }
        })
        .await;

        assert_eq!(calls.get(), 1);
        assert!(out.is_err());
    }
}
