//! RBAC Step 2c（ADR 0015 D6）break-glass 内容读取审批 store 的**触库**集成测试（env-gated，仿
//! `admin_credential_store.rs`）。
//!
//! 默认 `#[ignore]`：`cargo test` 不触发（无 DB 也全绿）。真跑两条路径（P0-0 激活测试中层）：
//!   · **testcontainers（CI 集成 job / 无本地栈也行）**：`cargo test -p fflocore-tenancy --features test-containers`
//!     ——自动起临时 PG（`17-alpine`），无需预跑 docker compose。
//!   · **本地 dev 栈（`--ignored` 复现，历史口径）**：`docker compose up -d` +
//!     `export FFLOCORE_TEST_DATABASE_URL=postgres://fflocore:fflocore_dev@127.0.0.1:5432/fflocore` +
//!     `cargo test -p fflocore-tenancy --test break_glass_store -- --ignored --nocapture`。
//!
//! 缺 `FFLOCORE_TEST_DATABASE_URL` 且无 Docker 时即**自跳过**。**凭证红线**：本表本就无 key，本文件不含真实凭证。
//!
//! 证什么：① 请求(pending)→审批(approved+开窗)→active 判定真值流转；② 跨租户隔离（globex 看不到/审不动
//! acme 的请求，has_active 互不串）；③ 仅 pending 可决断（approved 不可重复审批 → None）；④ 拒绝(deny)/吊销
//! (revoke) 终态 + active 即假；⑤ TTL 过期：窗口过期后 has_active 即假（惰性）+ reaper 标 expired；⑥ 审计落账。

mod common;

use std::time::Duration;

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
    format!("bg{n}")
}

#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-tenancy --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn break_glass_lifecycle_isolation_and_ttl() {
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

    // ── ① 平台发起请求（pending）→ has_active 仍假（未审批）──
    let req = acme_s
        .create_break_glass_request("ignored-id-a", "排障工单 #42", "ops-admin:operator", 3600)
        .await
        .expect("发起 break-glass 请求");
    assert_eq!(req.status, "pending");
    assert_eq!(req.org_id, acme, "归属 org 取自作用域");
    assert!(req.expires_at.is_none() && req.decided_at.is_none());
    assert!(
        !acme_s.has_active_break_glass().await.expect("查 active"),
        "pending 请求不开窗（has_active=false）"
    );

    // ── ① Owner 审批 → approved + 开窗（expires_at 在未来）+ 铸 key → has_active 真 ──
    let approved = acme_s
        .decide_break_glass_request(
            "ignored-id-a",
            true,
            "tenant:acme:owner:boss",
            Some("hash-a"),
            Some("bgk_acme_plain"),
        )
        .await
        .expect("审批")
        .expect("命中 pending");
    assert_eq!(approved.status, "approved");
    assert_eq!(
        approved.approved_by.as_deref(),
        Some("tenant:acme:owner:boss")
    );
    assert!(approved.expires_at.is_some() && approved.decided_at.is_some());
    // migration 0015：审批即铸 key（hash 落库 + 明文供取回）。
    assert_eq!(approved.key_hash.as_deref(), Some("hash-a"));
    assert_eq!(approved.key_plaintext.as_deref(), Some("bgk_acme_plain"));
    assert!(
        acme_s.has_active_break_glass().await.expect("查 active"),
        "审批后窗口 active"
    );
    // key_hash 命中本 org active 窗口 → 返回整行（含 requested_by）；globex 同 hash → None（org 隔离）。
    assert_eq!(
        acme_s
            .find_active_break_glass_by_key_hash("hash-a")
            .await
            .expect("查 key")
            .map(|r| r.requested_by),
        Some(approved.requested_by.clone()),
        "key_hash 命中本 org active 窗口"
    );
    assert!(
        globex_s
            .find_active_break_glass_by_key_hash("hash-a")
            .await
            .expect("globex 查 key")
            .is_none(),
        "globex 用 acme 的 key_hash 查不到（org 隔离）"
    );

    // ── ② 跨租户隔离：globex 看不到 acme 的请求、has_active 互不串、审不动 acme 的 id ──
    assert!(
        globex_s
            .list_break_glass_requests()
            .await
            .expect("globex 列")
            .is_empty(),
        "globex 看不到 acme 的 break-glass 请求"
    );
    assert!(
        !globex_s
            .has_active_break_glass()
            .await
            .expect("globex active"),
        "globex 自己无窗口（不受 acme 影响）"
    );
    assert!(
        globex_s
            .decide_break_glass_request("ignored-id-a", true, "tenant:globex:owner:x", None, None)
            .await
            .expect("globex 审 acme 的")
            .is_none(),
        "globex 审不动 acme 的请求（org 谓词 + 该 id 不在 globex）"
    );

    // ── ③ 仅 pending 可决断：已 approved 不可重复审批 → None ──
    assert!(
        acme_s
            .decide_break_glass_request("ignored-id-a", true, "tenant:acme:owner:boss", None, None)
            .await
            .expect("重复审批")
            .is_none(),
        "approved 不可重复审批（仅 pending 可决断）"
    );

    // ── ④ 吊销 approved → revoked + active 即假 ──
    assert!(
        acme_s
            .revoke_break_glass_request("ignored-id-a", "tenant:acme:owner:boss")
            .await
            .expect("吊销"),
        "应能吊销 approved 窗口"
    );
    assert!(
        !acme_s.has_active_break_glass().await.expect("查 active"),
        "吊销后窗口即关（has_active=false）"
    );

    // ── ④ 拒绝路径：新请求 → deny → denied + active 假 + 不可再审 ──
    acme_s
        .create_break_glass_request("ignored-id-b", "另一事由", "ops-admin:operator", 3600)
        .await
        .expect("发起请求 b");
    let denied = acme_s
        .decide_break_glass_request("ignored-id-b", false, "tenant:acme:owner:boss", None, None)
        .await
        .expect("拒绝")
        .expect("命中 pending");
    assert_eq!(denied.status, "denied");
    assert!(
        !acme_s.has_active_break_glass().await.expect("查 active"),
        "denied 不开窗"
    );

    // ── ⑤ TTL 过期：ttl=1s 审批 → sleep → has_active 假（惰性过期）→ reaper 标 expired ──
    acme_s
        .create_break_glass_request("ignored-id-c", "短窗事由", "ops-admin:operator", 1)
        .await
        .expect("发起短窗请求");
    acme_s
        .decide_break_glass_request(
            "ignored-id-c",
            true,
            "tenant:acme:owner:boss",
            Some("hash-c"),
            Some("bgk_short"),
        )
        .await
        .expect("审批短窗")
        .expect("命中");
    assert!(
        acme_s.has_active_break_glass().await.expect("查 active"),
        "刚审批短窗应 active"
    );
    tokio::time::sleep(Duration::from_millis(1300)).await;
    assert!(
        !acme_s.has_active_break_glass().await.expect("查 active"),
        "过期后 has_active 即假（惰性过期，无需先 reaper）"
    );
    // reaper 全局扫：把过期 approved 标 expired（至少回收这一条）。
    let reaped = store.expire_stale_break_glass().await.expect("reaper 扫");
    assert!(reaped >= 1, "reaper 应回收 ≥1 条过期窗口");
    let after = acme_s
        .get_break_glass_request("ignored-id-c")
        .await
        .expect("取短窗请求")
        .expect("应存在");
    assert_eq!(after.status, "expired", "reaper 后状态落 expired");

    // ── ⑥ 审计：request/approve/deny/revoke 均落账（actor 由调用方传入）──
    for (action, want) in [
        ("break_glass.request", 3usize),
        ("break_glass.approve", 2),
        ("break_glass.deny", 1),
        ("break_glass.revoke", 1),
    ] {
        let rows = acme_s
            .list_audit(
                AuditFilter {
                    action: Some(action.to_string()),
                    ..Default::default()
                },
                10,
            )
            .await
            .expect("查审计");
        assert_eq!(rows.len(), want, "{action} 审计条数应为 {want}");
    }

    // 清理（CASCADE 连带 break-glass 历史）。
    store.delete_org(&acme).await.expect("清 acme");
    store.delete_org(&globex).await.expect("清 globex");
}
