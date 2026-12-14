//! 生产部署 bundle：`AppState::bootstrap` 在配了 `DATABASE_URL` 时**启动期幂等建表**触库测试
//! （env-gated，仿 `tenant_auth.rs` 双层 gate）。
//!
//! 默认 `#[ignore]`：`cargo test` 不触发（无 DB 也全绿）。真跑两条路径（P0-0 激活测试中层）：
//!   · **testcontainers（CI 集成 job / 无本地栈也行）**：`cargo test -p fflocore-gateway --features test-containers`
//!     ——自动起临时 PG（`17-alpine`），无需预跑 docker compose。
//!   · **本地 dev 栈（`--ignored` 复现，历史口径）**：
//!     1. `docker compose up -d postgres`
//!     2. `export FFLOCORE_TEST_DATABASE_URL=postgres://fflocore:fflocore_dev@127.0.0.1:5432/fflocore`
//!     3. `cargo test -p fflocore-gateway --test boot_migrate -- --ignored --nocapture`
//!
//! 缺 `FFLOCORE_TEST_DATABASE_URL` 且无 Docker 时即**自跳过**（打印提示后返回、不失败）。
//!
//! 证：在一个 **nonce schema**（模拟全新库、无租户表）上 bootstrap → 迁移把 `organization` 等建出来。
//! 修前（bootstrap 不 migrate）该 schema 无表 → 断言失败（红）；修后建表 → 绿。
//! race-safe：每次唯一 schema、不碰 `public`，与其它 `--ignored` 触库测试并行无扰。
//!
//! 用单条 `PgConnection`（非 `PgPool`，后者 Executor 要求查询串 `'static`）；运行期 `format!` 串经
//! `sqlx::AssertSqlSafe`（sqlx 0.9 `SqlSafeStr` 范式，同 store.rs；schema 名是 nonce、非用户输入）。

use fflocore_config::GatewayConfig;
use fflocore_gateway::state::AppState;
use sqlx::Connection;

fn nonce() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("系统时间应晚于 UNIX 纪元")
        .as_nanos();
    format!("boot_{n}")
}

#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-gateway --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn bootstrap_migrates_fresh_schema() {
    // URL 走 `fflocore_testsupport::database_url`：env `FFLOCORE_TEST_DATABASE_URL` 优先，否则起临时 PG 容器（P0-0）；
    // 都无（且无 Docker）时自跳过。
    let Some(base) = fflocore_testsupport::database_url().await else {
        eprintln!("[skip] 无 FFLOCORE_TEST_DATABASE_URL 且无 Docker：跳过启动期迁移触库测试");
        return;
    };

    // 1) 直连建一个唯一 schema（模拟全新库、无租户表）。
    let schema = nonce();
    let mut admin = sqlx::postgres::PgConnection::connect(&base)
        .await
        .expect("应能连上 FFLOCORE_TEST_DATABASE_URL");
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA \"{schema}\"")))
        .execute(&mut admin)
        .await
        .expect("建 nonce schema");

    // 2) 让 bootstrap 用「search_path=该 schema」的连接串（其 migrate 会把表建进此 schema）。
    let sep = if base.contains('?') { '&' } else { '?' };
    let scoped = format!("{base}{sep}options=-c%20search_path%3D{schema}");
    let cfg = GatewayConfig {
        database_url: Some(scoped),
        ..GatewayConfig::default()
    };

    // 3) bootstrap：修后会在此 schema 跑迁移建表（修前不会）。
    let _state = AppState::bootstrap(&cfg).await;

    // 4) 断言：迁移已把 organization 表建进该 schema。
    let exists: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT to_regclass('\"{schema}\".organization') IS NOT NULL"
    )))
    .fetch_one(&mut admin)
    .await
    .expect("查 to_regclass");
    assert!(
        exists,
        "bootstrap 应在配了 DATABASE_URL 时建出 organization 表（codex P1）"
    );

    // 5) 清理 nonce schema。
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP SCHEMA \"{schema}\" CASCADE"
    )))
    .execute(&mut admin)
    .await
    .expect("清理 nonce schema");
}
