//! RBAC Step 2a（ADR 0015）租户管理凭证 store 的**触库**集成测试（env-gated，仿 `isolation_matrix.rs`）。
//!
//! 默认 `#[ignore]`：`cargo test` 不触发（无 DB 也全绿）。真跑两条路径（P0-0 激活测试中层）：
//!   · **testcontainers（CI 集成 job / 无本地栈也行）**：`cargo test -p fflocore-tenancy --features test-containers`
//!     ——自动起临时 PG（`17-alpine`），无需预跑 docker compose。
//!   · **本地 dev 栈（`--ignored` 复现，历史口径）**：`docker compose up -d` +
//!     `export FFLOCORE_TEST_DATABASE_URL=postgres://fflocore:fflocore_dev@127.0.0.1:5432/fflocore` +
//!     `cargo test -p fflocore-tenancy --test admin_credential_store -- --ignored --nocapture`。
//!
//! 缺 `FFLOCORE_TEST_DATABASE_URL` 且无 Docker 时即**自跳过**。**凭证红线**：本文件不含真实 key；`key_hash` 用测试占位串。
//!
//! 证什么：① 签发→`find_admin_credential_by_hash` 全局解析的归属 org/role/label 正确；② 跨租户隔离
//!（globex 列不到 / 删不掉 acme 的凭证）；③ 吊销后解析返 None；④ 签发/吊销同事务落审计；⑤ 库层 CHECK
//! 拒绝越权角色（superadmin）。

mod common;

use sqlx::postgres::PgPoolOptions;

use fflocore_tenancy::{AuditFilter, OrgId, TenantStore};

async fn store_or_skip() -> Option<TenantStore> {
    // URL 走 testsupport：env `FFLOCORE_TEST_DATABASE_URL` 优先，否则起临时 PG 容器（P0-0）；都无（且无 Docker）时自跳过。
    let url = fflocore_testsupport::database_url().await?;
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
        .expect("应能连上 FFLOCORE_TEST_DATABASE_URL 指向的 Postgres");
    let store = TenantStore::new(pool);
    store.migrate().await.expect("迁移应可应用到目标库");
    common::sweep_stale_fixture_orgs(&url).await;
    Some(store)
}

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
async fn admin_credential_lifecycle_and_isolation() {
    let Some(store) = store_or_skip().await else {
        return;
    };
    let p = nonce();
    let acme = OrgId(format!("{p}-acme"));
    let globex = OrgId(format!("{p}-globex"));
    store.create_org(&acme, "Acme").await.expect("建 acme");
    store
        .create_org(&globex, "Globex")
        .await
        .expect("建 globex");

    let acme_s = store.scope(acme.clone());
    let globex_s = store.scope(globex.clone());

    // ── ① 签发：acme 下一条 operator 凭证（hash 占位，非真实 key）──
    let hash = format!("{p}-deadbeefhash");
    let cred = acme_s
        .create_admin_credential(
            &format!("{p}-cred1"),
            "operator",
            "ops-team",
            &hash,
            "platform:super",
        )
        .await
        .expect("acme 签发管理凭证");
    assert_eq!(cred.org_id, acme, "归属 org 取自作用域");
    assert_eq!(cred.role, "operator");
    assert_eq!(cred.label, "ops-team");
    assert!(!cred.disabled);

    // ── ① 全局按 hash 解析 → 命中 acme 的 (org, role)（管理面鉴权入口）──
    let found = store
        .find_admin_credential_by_hash(&hash)
        .await
        .expect("按 hash 查")
        .expect("应命中");
    assert_eq!(found.org_id, acme, "解析出的归属 org 正确");
    assert_eq!(found.role, "operator");

    // ── ② 跨租户隔离：globex 列不到 acme 的凭证 ──
    assert!(
        globex_s
            .list_admin_credentials()
            .await
            .expect("globex 列")
            .is_empty(),
        "globex 不应看到 acme 的管理凭证"
    );
    assert_eq!(
        acme_s
            .list_admin_credentials()
            .await
            .expect("acme 列")
            .len(),
        1,
        "acme 应看到自己的 1 条"
    );

    // ── ② 跨租户隔离：globex 删不掉 acme 的凭证（影响 0 行 → false）──
    assert!(
        !globex_s
            .delete_admin_credential(&format!("{p}-cred1"), "platform:super")
            .await
            .expect("globex 删"),
        "globex 不应能删 acme 的凭证（org 谓词守）"
    );
    // acme 凭证仍在、仍可解析。
    assert!(
        store
            .find_admin_credential_by_hash(&hash)
            .await
            .unwrap()
            .is_some()
    );

    // ── ④ 审计：签发落了 admin_cred.create（actor 由调用方传入）──
    let creates = acme_s
        .list_audit(
            AuditFilter {
                action: Some("admin_cred.create".to_string()),
                ..Default::default()
            },
            10,
        )
        .await
        .expect("查 create 审计");
    assert_eq!(creates.len(), 1, "应有一条 admin_cred.create 审计");
    assert_eq!(creates[0].actor, "platform:super");
    assert_eq!(
        creates[0].target.as_deref(),
        Some(format!("{p}-cred1").as_str())
    );

    // ── ③ 吊销：acme 删自己的凭证 → true；解析返 None；落 admin_cred.delete 审计 ──
    assert!(
        acme_s
            .delete_admin_credential(&format!("{p}-cred1"), "platform:super")
            .await
            .expect("acme 删自己的"),
        "acme 应能删自己的凭证"
    );
    assert!(
        store
            .find_admin_credential_by_hash(&hash)
            .await
            .unwrap()
            .is_none(),
        "吊销后按 hash 解析应返 None"
    );
    let deletes = acme_s
        .list_audit(
            AuditFilter {
                action: Some("admin_cred.delete".to_string()),
                ..Default::default()
            },
            10,
        )
        .await
        .expect("查 delete 审计");
    assert_eq!(deletes.len(), 1, "应有一条 admin_cred.delete 审计");

    // ── ⑤ 库层 CHECK：拒绝越权角色（superadmin / 任意非四档）──
    let bad = acme_s
        .create_admin_credential(
            &format!("{p}-bad"),
            "superadmin",
            "x",
            &format!("{p}-badhash"),
            "platform:super",
        )
        .await;
    assert!(bad.is_err(), "库层 CHECK 应拒绝租户 superadmin 角色");

    // ── ⑥ Step 2b：库层 CHECK 放行 owner（Tenant-Owner 合法租户角色，平台超管 bootstrap）+ 角色查询 ──
    let owner = acme_s
        .create_admin_credential(
            &format!("{p}-owner"),
            "owner",
            "owner-acct",
            &format!("{p}-ownerhash"),
            "platform:super",
        )
        .await
        .expect("库层 CHECK 应放行 owner（Step 2b）");
    assert_eq!(owner.role, "owner");
    // admin_credential_role：org 作用域取角色（供 gateway 吊销前守卫）；他租户/不存在 → None。
    assert_eq!(
        acme_s
            .admin_credential_role(&format!("{p}-owner"))
            .await
            .expect("查角色"),
        Some("owner".to_string()),
        "本 org 应取到 owner 角色"
    );
    assert_eq!(
        globex_s
            .admin_credential_role(&format!("{p}-owner"))
            .await
            .expect("查角色"),
        None,
        "他租户取不到本 org 凭证角色（org 隔离）"
    );

    // 清理（CASCADE 连带管理凭证）。
    store.delete_org(&acme).await.expect("清 acme");
    store.delete_org(&globex).await.expect("清 globex");
}
