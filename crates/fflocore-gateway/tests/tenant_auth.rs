//! P2a.2 租户鉴权**触库**集成测试（env-gated，仿 `fflocore-tenancy` 的 isolation_matrix 双层 gate）。
//!
//! 默认 `#[ignore]`：`cargo test` 不触发（无 DB 也全绿）。真跑两条路径（P0-0 激活测试中层）：
//!   · **testcontainers（CI 集成 job / 无本地栈也行）**：`cargo test -p fflocore-gateway --features test-containers`
//!     ——自动起临时 PG（`17-alpine`），无需预跑 docker compose。
//!   · **本地 dev 栈（`--ignored` 复现，历史口径）**：`docker compose up -d` +
//!     `export FFLOCORE_TEST_DATABASE_URL=postgres://fflocore:fflocore_dev@127.0.0.1:5432/fflocore` +
//!     `cargo test -p fflocore-gateway --test tenant_auth -- --ignored --nocapture`。
//!
//! 缺 `FFLOCORE_TEST_DATABASE_URL` 且无 Docker 时即**自跳过**（打印提示后返回、不失败）。
//!
//! **凭证红线**：本文件不含任何真实 key；明文用测试占位串，入库只存其 SHA-256 摘要。
//!
//! 证什么：真实 PG 上 VirtualKey 明文 → [`hash_key`] → 解析归属租户 + allowed_models 生效；
//! 无效键 → `Invalid`、停用键 → `Disabled`；`key_hash` 存哈希（建键侧与解析侧 round-trip）；
//! 缓存命中（删库行后 TTL 内仍解析到 → 证明未回库）。

mod common;

use fflocore_gateway::auth::{AuthError, DbTenantResolver, TenantResolver};
use fflocore_tenancy::{TenantStore, hash_key};
use fflocore_types::{OrgId, ProjectId, TeamId, VirtualKeyId};

/// URL 走 [`fflocore_testsupport::database_url`]：env `FFLOCORE_TEST_DATABASE_URL` 优先，否则起临时 PG 容器（P0-0）；
/// 都无（且无 Docker）时自跳过。在场则惰性连接 + 应用迁移，返回已就绪 store。
async fn store_or_skip() -> Option<TenantStore> {
    let url = fflocore_testsupport::database_url().await?;
    let store = TenantStore::connect_lazy(&url).expect("FFLOCORE_TEST_DATABASE_URL 应可解析");
    store.migrate().await.expect("迁移应可应用到目标库");
    common::sweep_stale_fixture_orgs(&url).await; // 自愈：清扫历史 panic 运行泄漏的夹具 org
    Some(store)
}

/// 唯一 nonce 前缀，避免复用同一库时跨运行 id 撞车。
fn nonce() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("系统时间应晚于 UNIX 纪元")
        .as_nanos();
    format!("a{n}")
}

/// 在某 org 下铺一条 `team→project`，返回二者 id（建 VirtualKey 的前置层级）。
async fn seed_hierarchy(store: &TenantStore, org: &OrgId, p: &str) -> (TeamId, ProjectId) {
    let scope = store.scope(org.clone());
    let team = TeamId(format!("{p}-team"));
    scope
        .create_team(&team, "Eng", "test")
        .await
        .expect("建 team");
    let project = ProjectId(format!("{p}-proj"));
    scope
        .create_project(&project, &team, "Proj", "test")
        .await
        .expect("建 project");
    (team, project)
}

#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-gateway --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn resolver_end_to_end_over_real_pg() {
    let Some(store) = store_or_skip().await else {
        return;
    };
    let p = nonce();

    // 建一条租户脊柱：org→team→project→vkey（key_hash = hash_key(明文)，绝不存明文）。
    let org = OrgId(format!("{p}-org"));
    store.create_org(&org, "Acme").await.expect("建 org");
    let (team, project) = seed_hierarchy(&store, &org, &p).await;

    let raw_key = format!("vk-secret-{p}");
    let vk_id = VirtualKeyId(format!("{p}-vk"));
    store
        .scope(org.clone())
        .create_virtual_key(
            &vk_id,
            &team,
            &project,
            &hash_key(&raw_key),
            &["chain".to_string()],
            "",
            "test",
        )
        .await
        .expect("建 vkey（仅存 hash）");

    let resolver = DbTenantResolver::new(store.clone());

    // ---- 有效 key：解析到归属租户 + allowed_models 生效。----
    let ctx = resolver
        .resolve(&raw_key)
        .await
        .expect("有效 key 应解析成功");
    assert_eq!(ctx.org_id, org, "解析出的归属 org 正确（成本归因不串租户）");
    assert_eq!(ctx.team_id, team);
    assert_eq!(ctx.project_id, project);
    assert!(ctx.allows_model("chain"), "白名单内模型放行");
    assert!(!ctx.allows_model("gpt-4o"), "白名单外模型拒绝");

    // ---- key_hash 存哈希：库内列是摘要而非明文（解析侧再 hash 一次仍命中 → round-trip 成立）。----
    let found = store
        .find_virtual_key_by_hash(&hash_key(&raw_key))
        .await
        .unwrap()
        .expect("按 hash 应命中");
    assert_eq!(
        found.key_hash,
        hash_key(&raw_key),
        "库内存的是 SHA-256 摘要"
    );
    assert_ne!(found.key_hash, raw_key, "库内绝不存明文");

    // ---- 无效 key：解析为 Invalid。----
    assert!(
        matches!(
            resolver.resolve("no-such-key").await,
            Err(AuthError::Invalid)
        ),
        "无此 key → Invalid"
    );

    // ---- 缓存命中：删库行后，TTL 内仍解析到（证明命中缓存、未回库）。----
    assert!(
        store
            .scope(org.clone())
            .delete_virtual_key(&vk_id, "test")
            .await
            .unwrap(),
        "删 vkey 行"
    );
    assert!(
        resolver.resolve(&raw_key).await.is_ok(),
        "删行后 TTL 内仍解析成功 → 命中缓存（未回库）"
    );
    // 对照：一个从未解析过的新明文现在走库、确实查无 → Invalid。
    assert!(
        matches!(
            resolver.resolve(&format!("never-{p}")).await,
            Err(AuthError::Invalid)
        ),
        "未缓存的新明文走库 → Invalid"
    );

    // 清理（CASCADE 连带子层级）。
    store.delete_org(&org).await.ok();
}

#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-gateway --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn disabled_key_resolves_to_disabled() {
    let Some(store) = store_or_skip().await else {
        return;
    };
    let p = nonce();

    let org = OrgId(format!("{p}-org"));
    store.create_org(&org, "Acme").await.expect("建 org");
    let (team, project) = seed_hierarchy(&store, &org, &p).await;

    let raw_key = format!("vk-dis-{p}");
    let vk_id = VirtualKeyId(format!("{p}-vk"));
    let scope = store.scope(org.clone());
    scope
        .create_virtual_key(
            &vk_id,
            &team,
            &project,
            &hash_key(&raw_key),
            &[],
            "",
            "test",
        )
        .await
        .expect("建 vkey");

    // 停用后用**全新解析器**（空缓存）解析 → Disabled（避免缓存到 enabled 版本）。
    assert!(
        scope
            .set_virtual_key_disabled(&vk_id, true, "test")
            .await
            .unwrap(),
        "停用 vkey"
    );
    let resolver = DbTenantResolver::new(store.clone());
    assert!(
        matches!(resolver.resolve(&raw_key).await, Err(AuthError::Disabled)),
        "停用 key → Disabled（上层 403）"
    );

    store.delete_org(&org).await.ok();
}
