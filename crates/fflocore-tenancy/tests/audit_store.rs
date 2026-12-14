//! P2b.5 审计**触库**集成测试（env-gated `#[ignore]`，仿 `isolation_matrix.rs` 双层 gate）。
//!
//! 默认 `#[ignore]`：`cargo test` 不触发（无 DB 也全绿）。真跑两条路径（P0-0 激活测试中层）：
//!   · **testcontainers（CI 集成 job / 无本地栈也行）**：`cargo test -p fflocore-tenancy --features test-containers`
//!     ——自动起临时 PG（`17-alpine`），无需预跑 docker compose。
//!   · **本地 dev 栈（`--ignored` 复现，历史口径）**：`docker compose up -d` +
//!     `export FFLOCORE_TEST_DATABASE_URL=postgres://fflocore:fflocore_dev@127.0.0.1:5432/fflocore` +
//!     `cargo test -p fflocore-tenancy --test audit_store -- --ignored --nocapture`。
//!
//! 缺 `FFLOCORE_TEST_DATABASE_URL` 且无 Docker 时即**自跳过**（打印提示后返回、不失败）。
//!
//! 证什么：`record_audit` 落库 + 跨租户隔离；`record_global_audit` 写 `org_id=NULL`；
//! **append-only**——独立连接直接 UPDATE/DELETE 被 DB 触发器拒（连 owner 也挡）。

mod common;

use sqlx::postgres::PgPoolOptions;

use fflocore_tenancy::{AuditFilter, OrgId, TenantStore};

/// URL 走 [`fflocore_testsupport::database_url`]：env `FFLOCORE_TEST_DATABASE_URL` 优先，否则起临时 PG 容器（P0-0）；
/// 都无（且无 Docker）时自跳过。在场则惰性连接 + 应用迁移，返回已就绪 store + url。
async fn store_or_skip() -> Option<(TenantStore, String)> {
    let url = fflocore_testsupport::database_url().await?;
    let store = TenantStore::connect_lazy(&url).expect("FFLOCORE_TEST_DATABASE_URL 应可解析");
    store
        .migrate()
        .await
        .expect("迁移应可应用到目标库（含 0005）");
    common::sweep_stale_fixture_orgs(&url).await; // 自愈：清扫历史 panic 运行泄漏的夹具 org
    Some((store, url))
}

/// 唯一 nonce 前缀，避免复用同一库时跨运行 id 撞车。
fn nonce() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("系统时间应晚于 UNIX 纪元")
        .as_nanos();
    format!("au{n}")
}

#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-tenancy --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn audit_records_isolates_and_is_append_only() {
    let Some((store, url)) = store_or_skip().await else {
        return;
    };
    let p = nonce();

    // 两租户根（去 FK 后审计行不依赖 org 存在，但建 org 贴近真实链路 + 便于 Task 3/7 复用）。
    let acme = OrgId(format!("{p}-acme"));
    let globex = OrgId(format!("{p}-globex"));
    store.create_org(&acme, "Acme").await.expect("建 acme");
    store
        .create_org(&globex, "Globex")
        .await
        .expect("建 globex");

    // record_audit 落库（org-scoped）。
    let acme_s = store.scope(acme.clone());
    acme_s
        .record_audit("admin", "team.create", Some("t1"), "ok")
        .await
        .expect("写 acme 审计");

    // 隔离：globex 读不到 acme 的审计行。
    let globex_s = store.scope(globex.clone());
    assert!(
        globex_s
            .list_audit(AuditFilter::default(), 100)
            .await
            .unwrap()
            .is_empty(),
        "跨租户审计隔离：globex 不应读到 acme 审计"
    );

    // acme 自己读得到，且字段正确。
    let acme_evs = acme_s
        .list_audit(AuditFilter::default(), 100)
        .await
        .unwrap();
    assert!(
        acme_evs.iter().any(|e| e.action == "team.create"
            && e.target.as_deref() == Some("t1")
            && e.actor == "admin"
            && e.result == "ok"
            && e.org_id.as_deref() == Some(acme.0.as_str())),
        "acme 应读到自己的 team.create 审计行（org_id 带本租户文本）: {acme_evs:?}"
    );

    // 按 action 过滤：命中 team.create、不命中其它。
    let filtered = acme_s
        .list_audit(
            AuditFilter {
                action: Some("team.create".into()),
                ..AuditFilter::default()
            },
            100,
        )
        .await
        .unwrap();
    assert!(
        filtered.iter().all(|e| e.action == "team.create"),
        "action 过滤应只返回 team.create"
    );

    // 全局审计：org_id = NULL。
    store
        .record_global_audit("admin", "kernel.reload", None, "ok")
        .await
        .expect("写全局审计");
    let raw = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    let global_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE org_id IS NULL AND action = 'kernel.reload'",
    )
    .fetch_one(&raw)
    .await
    .unwrap();
    assert!(global_count >= 1, "全局审计行应 org_id=NULL 落库");

    // append-only：独立连接直接 UPDATE / DELETE 被 BEFORE 触发器 RAISE 拒（连 owner 也挡）。
    assert!(
        sqlx::query("UPDATE audit_log SET actor = 'x' WHERE action = 'kernel.reload'")
            .execute(&raw)
            .await
            .is_err(),
        "UPDATE 应被 append-only 触发器拒"
    );
    assert!(
        sqlx::query("DELETE FROM audit_log WHERE action = 'kernel.reload'")
            .execute(&raw)
            .await
            .is_err(),
        "DELETE 应被 append-only 触发器拒"
    );
    // TRUNCATE 是 DDL、不走行级触发器 → 须由 0006 的 BEFORE TRUNCATE 语句级触发器堵死（codex 复核 P2）。
    assert!(
        sqlx::query("TRUNCATE audit_log")
            .execute(&raw)
            .await
            .is_err(),
        "TRUNCATE 应被 append-only 触发器拒（0006 BEFORE TRUNCATE）"
    );

    // 清理 org（审计行因去 FK 留存，不随 org 删除，Task 7 专证；此处仅收尾建的 org）。
    store.delete_org(&acme).await.ok();
    store.delete_org(&globex).await.ok();
}

#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-tenancy --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn crud_writes_audit_in_same_tx() {
    use fflocore_tenancy::TeamId;

    let Some((store, _url)) = store_or_skip().await else {
        return;
    };
    let p = nonce();

    let org = OrgId(format!("{p}-acme2"));
    store.create_org(&org, "Acme2").await.expect("建 org");
    let acme = store.scope(org.clone());

    // create_team 带 actor → 同事务写一条 team.create 审计。
    let tm = TeamId(format!("{p}-tm"));
    acme.create_team(&tm, "Team", "admin")
        .await
        .expect("建 team");

    let evs = acme.list_audit(AuditFilter::default(), 10).await.unwrap();
    assert!(
        evs.iter().any(|e| e.action == "team.create"
            && e.target.as_deref() == Some(tm.0.as_str())
            && e.actor == "admin"),
        "create_team 应同事务写 team.create 审计（actor=admin, target=team_id）: {evs:?}"
    );

    store.delete_org(&org).await.ok();
}

#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-tenancy --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn audit_rows_survive_org_deletion() {
    // 证去 FK（迁移 0005）：审计 trail 长于 org 主体——删 org 后该 org 的审计行**仍在**，
    // org_id 列留原文本仍可归属（合规：删租户不抹审计史）。
    let Some((store, url)) = store_or_skip().await else {
        return;
    };
    let p = nonce();

    let org = OrgId(format!("{p}-doomed"));
    store.create_org(&org, "Doomed").await.expect("建 org");
    store
        .scope(org.clone())
        .record_audit("admin", "org.configure", Some("knob"), "ok")
        .await
        .expect("写审计");

    // 删 org（CASCADE 清子层级 + 治理行，但审计行去 FK 不波及）。
    assert!(store.delete_org(&org).await.unwrap(), "应删到 org 行");
    assert!(store.get_org(&org).await.unwrap().is_none(), "org 已删除");

    // 审计行仍可经独立连接查到，org_id 留原文本。
    let raw = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    let surviving: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE org_id = $1 AND action = 'org.configure'",
    )
    .bind(&org.0)
    .fetch_one(&raw)
    .await
    .unwrap();
    assert!(
        surviving >= 1,
        "删 org 后其审计行仍在（去 FK，trail 长于主体）"
    );
}
