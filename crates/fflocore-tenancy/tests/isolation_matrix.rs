//! P2a.1 行级隔离**越权矩阵**（env-gated，仿 `live_smoke.rs` 双层 gate）。
//!
//! 默认 `#[ignore]`：`cargo test` 不触发（无 DB 也全绿；即使 shell 导出了 `DATABASE_URL` 也不误触库）。
//! 真跑两条路径（P0-0 激活测试中层）：
//!   · **testcontainers（CI 集成 job / 无本地栈也行）**：`cargo test -p fflocore-tenancy --features test-containers`
//!     ——自动起临时 PG（`17-alpine`），无需预跑 docker compose。
//!   · **本地 dev 栈（`--ignored` 复现，历史口径）**：`docker compose up -d` +
//!     `export FFLOCORE_TEST_DATABASE_URL=postgres://fflocore:fflocore_dev@127.0.0.1:5432/fflocore` +
//!     `cargo test -p fflocore-tenancy --test isolation_matrix -- --ignored --nocapture`。
//!
//! 缺 `FFLOCORE_TEST_DATABASE_URL` 且无 Docker 时即**自跳过**（打印提示后返回、不失败）。
//!
//! **凭证红线**：本文件不含任何真实 key；`key_hash` 用测试占位串。
//!
//! 证什么：以 acme / globex 两租户，逐一证 READ / LIST / UPDATE / DELETE / CREATE 的**跨租户访问全被拒**，
//! 且 `key_hash` 全局解析的归属 org 正确（成本归因不串租户）—— 即 [`OrgScope`] 单一收口无旁路。

mod common;

use sqlx::postgres::PgPoolOptions;

use fflocore_tenancy::TenantStore;
use fflocore_types::{OrgId, ProjectId, TeamId, VirtualKeyId};

/// URL 走 [`fflocore_testsupport::database_url`]：env `FFLOCORE_TEST_DATABASE_URL` 优先，否则起临时 PG 容器（P0-0）；
/// 都无（且无 Docker）时自跳过。在场则连 Postgres + 应用迁移，返回已就绪 store。
async fn store_or_skip() -> Option<TenantStore> {
    let url = fflocore_testsupport::database_url().await?;
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
        .expect("应能连上 FFLOCORE_TEST_DATABASE_URL 指向的 Postgres");
    let store = TenantStore::new(pool);
    store.migrate().await.expect("迁移应可应用到目标库");
    common::sweep_stale_fixture_orgs(&url).await; // 自愈：清扫历史 panic 运行泄漏的夹具 org
    Some(store)
}

/// 唯一 nonce 前缀，避免复用同一库时跨运行 id 撞车（普通测试代码可用 std 时间）。
fn nonce() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("系统时间应晚于 UNIX 纪元")
        .as_nanos();
    format!("t{n}")
}

#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-tenancy --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn cross_tenant_access_is_denied_matrix() {
    let Some(store) = store_or_skip().await else {
        return;
    };
    let p = nonce();

    // 两租户根。
    let acme = OrgId(format!("{p}-acme"));
    let globex = OrgId(format!("{p}-globex"));
    store.create_org(&acme, "Acme").await.expect("建 acme");
    store
        .create_org(&globex, "Globex")
        .await
        .expect("建 globex");

    let acme_s = store.scope(acme.clone());
    let globex_s = store.scope(globex.clone());

    // 各自建部门。
    let t_acme = TeamId(format!("{p}-team-acme"));
    let t_globex = TeamId(format!("{p}-team-globex"));
    acme_s
        .create_team(&t_acme, "Acme Eng", "test")
        .await
        .expect("acme 建 team");
    globex_s
        .create_team(&t_globex, "Globex Eng", "test")
        .await
        .expect("globex 建 team");

    // ---- READ 越权：acme 读 globex 的 team → None；globex 自己读得到（正路通）。----
    assert!(
        acme_s.get_team(&t_globex).await.unwrap().is_none(),
        "跨租户读 team 必须 None"
    );
    assert!(
        globex_s.get_team(&t_globex).await.unwrap().is_some(),
        "本租户读自己的 team 应命中"
    );

    // ---- LIST 越权：acme 列表只含自己、绝不含 globex。----
    let acme_teams = acme_s.list_teams().await.unwrap();
    assert!(
        acme_teams.iter().all(|t| t.org_id == acme),
        "acme 的 team 列表不得含任何他租户行"
    );
    assert!(
        acme_teams.iter().any(|t| t.id == t_acme),
        "acme 的 team 列表应含自己的 team"
    );

    // ---- UPDATE 越权：acme 改 globex 的 team → 0 行；globex 数据不变。----
    assert!(
        !acme_s
            .rename_team(&t_globex, "HIJACK", "test")
            .await
            .unwrap(),
        "跨租户改名必须影响 0 行"
    );
    assert_eq!(
        globex_s.get_team(&t_globex).await.unwrap().unwrap().name,
        "Globex Eng",
        "他租户的 team 不得被篡改"
    );

    // ---- DELETE 越权：acme 删 globex 的 team → 0 行，且行仍在。----
    assert!(
        !acme_s.delete_team(&t_globex, "test").await.unwrap(),
        "跨租户删除必须影响 0 行"
    );
    assert!(
        globex_s.get_team(&t_globex).await.unwrap().is_some(),
        "他租户的 team 删不掉"
    );

    // ---- CREATE 越权：acme 把 project 挂到 globex 的 team → 拒（写侧隔离）。----
    let p_x = ProjectId(format!("{p}-proj-x"));
    assert!(
        acme_s
            .create_project(&p_x, &t_globex, "X", "test")
            .await
            .is_err(),
        "不得把 project 挂到他租户的 team"
    );

    // ---- VirtualKey：key_hash 全局解析归属正确，且越权读不到。----
    let proj_g = ProjectId(format!("{p}-proj-g"));
    globex_s
        .create_project(&proj_g, &t_globex, "G", "test")
        .await
        .expect("globex 建 project");

    // ---- UPDATE 越权（project 改名,镜像 team）：acme 改 globex 的 project → 0 行,名不变;正路通。----
    assert!(
        !acme_s
            .rename_project(&proj_g, "HIJACK", "test")
            .await
            .unwrap(),
        "跨租户改项目名必须影响 0 行"
    );
    assert_eq!(
        globex_s.get_project(&proj_g).await.unwrap().unwrap().name,
        "G",
        "他租户的 project 名不得被篡改"
    );
    assert!(
        globex_s
            .rename_project(&proj_g, "G2", "test")
            .await
            .unwrap(),
        "本租户改自己的项目名应命中"
    );

    // ---- org 改名（根级,无隔离维）：存在 → 返回更新行;不存在 → None。----
    let renamed_org = store
        .rename_org(&acme, "Acme Renamed")
        .await
        .unwrap()
        .expect("改存在的 org 应返回更新行");
    assert_eq!(renamed_org.name, "Acme Renamed");
    assert!(
        store
            .rename_org(&OrgId(format!("{p}-no-such-org")), "X")
            .await
            .unwrap()
            .is_none(),
        "改不存在的 org 应返回 None"
    );
    let vk_id = VirtualKeyId(format!("{p}-vk-g"));
    let hash = format!("{p}-hash-g");
    globex_s
        .create_virtual_key(
            &vk_id,
            &t_globex,
            &proj_g,
            &hash,
            &["gpt".to_string()],
            "",
            "test",
        )
        .await
        .expect("globex 建 vkey");

    let found = store
        .find_virtual_key_by_hash(&hash)
        .await
        .unwrap()
        .expect("应按 key_hash 解析到 vkey");
    assert_eq!(
        found.org_id, globex,
        "key_hash 解析出的归属 org 必须正确（成本归因不串租户）"
    );
    assert!(
        acme_s.get_virtual_key(&vk_id).await.unwrap().is_none(),
        "跨租户读 vkey 必须 None"
    );

    // ---- UPDATE 越权：acme 改 globex 的 vkey → None（0 行）；globex 数据不变。----
    assert!(
        acme_s
            .update_virtual_key(
                &vk_id,
                &t_globex,
                &proj_g,
                &["hijack".to_string()],
                "",
                "test"
            )
            .await
            .unwrap()
            .is_none(),
        "跨租户改 vkey 必须 None（影响 0 行）"
    );
    assert_eq!(
        globex_s
            .get_virtual_key(&vk_id)
            .await
            .unwrap()
            .unwrap()
            .allowed_models,
        vec!["gpt".to_string()],
        "他租户的 vkey 白名单不得被篡改"
    );

    // ---- UPDATE 跨租户层级：globex 把自己的 vkey 改挂到 acme 的 team → CrossTenant（拒）。----
    assert!(
        globex_s
            .update_virtual_key(&vk_id, &t_acme, &proj_g, &["x".to_string()], "", "test")
            .await
            .is_err(),
        "不得把 vkey 改挂到他租户的 team（EXISTS 守）"
    );

    // ---- UPDATE 正路：globex 改自己 vkey 的白名单 → Some，已生效。----
    let upd = globex_s
        .update_virtual_key(
            &vk_id,
            &t_globex,
            &proj_g,
            &["claude".to_string()],
            "",
            "test",
        )
        .await
        .unwrap()
        .expect("本租户更新自己的 vkey 应命中");
    assert_eq!(
        upd.allowed_models,
        vec!["claude".to_string()],
        "白名单应被更新"
    );

    // 清理（CASCADE 连带子层级 + 治理行）。
    store.delete_org(&acme).await.ok();
    store.delete_org(&globex).await.ok();
}
