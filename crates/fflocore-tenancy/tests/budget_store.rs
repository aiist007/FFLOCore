//! P2b.2 预算读写触库集成（env-gated）：默认 `cargo test` 不触库。真跑两条路径（P0-0 激活测试中层）：
//!   · **testcontainers（CI 集成 job / 无本地栈也行）**：`cargo test -p fflocore-tenancy --features test-containers`
//!     ——自动起临时 PG（`17-alpine`），无需预跑 docker compose。
//!   · **本地 dev 栈（`--ignored` 复现，历史口径）**：`FFLOCORE_TEST_DATABASE_URL=postgres://fflocore:fflocore_dev@127.0.0.1:5432/fflocore \
//!        cargo test -p fflocore-tenancy --test budget_store -- --ignored`。
//!
//! 缺 `FFLOCORE_TEST_DATABASE_URL` 且无 Docker 时即**自跳过**。

mod common;

use rust_decimal_macros::dec;

use fflocore_tenancy::TenantStore;
use fflocore_tenancy::model::{BudgetScope, InferenceUsage, ResetWindow};
use fflocore_types::{OrgId, ProjectId, TeamId, VirtualKeyId};

/// URL 走 [`fflocore_testsupport::database_url`]：env `FFLOCORE_TEST_DATABASE_URL` 优先，否则起临时 PG 容器（P0-0）；
/// 都无（且无 Docker）时自跳过。在场则惰性连接 + 应用迁移，返回已就绪 store。
async fn store_or_skip() -> Option<TenantStore> {
    let u = fflocore_testsupport::database_url().await?;
    let store = TenantStore::connect_lazy(&u).unwrap();
    store.migrate().await.unwrap();
    common::sweep_stale_fixture_orgs(&u).await; // 自愈：清扫历史 panic 运行泄漏的夹具 org
    Some(store)
}

#[allow(clippy::too_many_arguments)]
fn usage_row(
    org: &str,
    team: &str,
    project: &str,
    vkey: &str,
    cost: Option<f64>,
    currency: &str,
    id: &str,
) -> InferenceUsage {
    InferenceUsage {
        inference_id: id.into(),
        org_id: org.into(),
        team_id: team.into(),
        project_id: project.into(),
        virtual_key_id: vkey.into(),
        model: "m".into(),
        provider: None,
        upstream_model: None,
        input_tokens: 0,
        output_tokens: 0,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_write_tokens: 0,
        billed_seconds: None,
        billed_characters: None,
        cost,
        currency: Some(currency.into()),
        price_provenance: Some("native_official".into()),
        created_at: chrono::Utc::now(),
    }
}

#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-tenancy --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn spent_in_window_filters_scope_currency_and_excludes_null_cost() {
    let Some(store) = store_or_skip().await else {
        return;
    };
    let org = OrgId("acme-b2".into());
    store.delete_org(&org).await.ok(); // 清理上次残留
    store.create_org(&org, "Acme").await.unwrap();
    let scope = store.scope(org.clone());
    scope
        .create_team(&TeamId("eng-b2".into()), "Eng", "test")
        .await
        .unwrap();
    scope
        .create_project(
            &ProjectId("p-b2".into()),
            &TeamId("eng-b2".into()),
            "P",
            "test",
        )
        .await
        .unwrap();

    // 两条 CNY 计价 + 一条缺价(NULL) + 一条 USD（应被币种过滤剔除）。
    scope
        .record_usage(&usage_row(
            "acme-b2",
            "eng-b2",
            "p-b2",
            "vk",
            Some(1.5),
            "cny",
            "b2-1",
        ))
        .await
        .unwrap();
    scope
        .record_usage(&usage_row(
            "acme-b2",
            "eng-b2",
            "p-b2",
            "vk",
            Some(2.0),
            "cny",
            "b2-2",
        ))
        .await
        .unwrap();
    scope
        .record_usage(&usage_row(
            "acme-b2", "eng-b2", "p-b2", "vk", None, "cny", "b2-3",
        ))
        .await
        .unwrap();
    scope
        .record_usage(&usage_row(
            "acme-b2",
            "eng-b2",
            "p-b2",
            "vk",
            Some(99.0),
            "usd",
            "b2-4",
        ))
        .await
        .unwrap();

    let spent = scope
        .spent_in_window(BudgetScope::Project, "p-b2", ResetWindow::Monthly, "cny")
        .await
        .unwrap();
    assert_eq!(
        spent,
        dec!(3.5),
        "仅本月 + CNY + 非空 cost：1.5+2.0；USD 与 NULL 被剔除"
    );

    store.delete_org(&org).await.unwrap();
}

#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-tenancy --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn record_budget_alert_is_idempotent_per_window() {
    let Some(store) = store_or_skip().await else {
        return;
    };
    let org = OrgId("acme-b2a".into());
    store.delete_org(&org).await.ok();
    store.create_org(&org, "Acme").await.unwrap();
    let scope = store.scope(org.clone());
    scope
        .create_team(&TeamId("t".into()), "T", "test")
        .await
        .unwrap();
    scope
        .create_project(&ProjectId("pp".into()), &TeamId("t".into()), "P", "test")
        .await
        .unwrap();
    let bid = scope
        .upsert_budget(
            BudgetScope::Project,
            "pp",
            dec!(100),
            Some(dec!(0.8)),
            Some(dec!(1.0)),
            ResetWindow::Monthly,
        )
        .await
        .unwrap();

    let ws = chrono::Utc::now();
    let first = scope.record_budget_alert(&bid, ws, "soft").await.unwrap();
    let second = scope.record_budget_alert(&bid, ws, "soft").await.unwrap();
    assert!(first, "首次插入 → true（应告警）");
    assert!(
        !second,
        "同窗口二次 → false（ON CONFLICT DO NOTHING，不重复告警）"
    );

    store.delete_org(&org).await.unwrap();
}

#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-tenancy --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn budgets_for_returns_all_matching_layers_in_org() {
    let Some(store) = store_or_skip().await else {
        return;
    };
    let org = OrgId("acme-b2f".into());
    store.delete_org(&org).await.ok();
    store.create_org(&org, "Acme").await.unwrap();
    let scope = store.scope(org.clone());
    scope
        .create_team(&TeamId("teamf".into()), "T", "test")
        .await
        .unwrap();
    scope
        .create_project(
            &ProjectId("projf".into()),
            &TeamId("teamf".into()),
            "P",
            "test",
        )
        .await
        .unwrap();
    scope
        .upsert_budget(
            BudgetScope::Org,
            "acme-b2f",
            dec!(1000),
            None,
            None,
            ResetWindow::Monthly,
        )
        .await
        .unwrap();
    scope
        .upsert_budget(
            BudgetScope::Team,
            "teamf",
            dec!(500),
            None,
            None,
            ResetWindow::Monthly,
        )
        .await
        .unwrap();
    // 另一 team 的预算不应命中。
    scope
        .create_team(&TeamId("other".into()), "O", "test")
        .await
        .unwrap();
    scope
        .upsert_budget(
            BudgetScope::Team,
            "other",
            dec!(9),
            None,
            None,
            ResetWindow::Monthly,
        )
        .await
        .unwrap();

    let got = scope
        .budgets_for(
            &TeamId("teamf".into()),
            &ProjectId("projf".into()),
            &VirtualKeyId("vkx".into()),
        )
        .await
        .unwrap();
    let ids: std::collections::HashSet<_> = got
        .iter()
        .map(|b| (b.scope_level.clone(), b.scope_id.clone()))
        .collect();
    assert!(
        ids.contains(&("org".into(), "acme-b2f".into())),
        "命中 org 级"
    );
    assert!(
        ids.contains(&("team".into(), "teamf".into())),
        "命中本 team"
    );
    assert!(
        !ids.contains(&("team".into(), "other".into())),
        "他 team 预算不命中"
    );

    store.delete_org(&org).await.unwrap();
}

#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-tenancy --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn list_budgets_returns_all_org_budgets_and_isolates() {
    let Some(store) = store_or_skip().await else {
        return;
    };
    let org = OrgId("acme-lb".into());
    store.delete_org(&org).await.ok();
    store.create_org(&org, "Acme").await.unwrap();
    let scope = store.scope(org.clone());
    scope
        .create_team(&TeamId("teamlb".into()), "T", "test")
        .await
        .unwrap();
    scope
        .upsert_budget(
            BudgetScope::Org,
            "acme-lb",
            dec!(1000),
            Some(dec!(0.8)),
            Some(dec!(1.0)),
            ResetWindow::Monthly,
        )
        .await
        .unwrap();
    scope
        .upsert_budget(
            BudgetScope::Team,
            "teamlb",
            dec!(500),
            None,
            None,
            ResetWindow::Daily,
        )
        .await
        .unwrap();

    let all = scope.list_budgets().await.unwrap();
    assert_eq!(all.len(), 2, "本租户全部预算（org + team）");
    assert!(
        all.iter()
            .any(|b| b.scope_level == "org" && b.amount == dec!(1000))
    );
    assert!(
        all.iter()
            .any(|b| b.scope_level == "team" && b.reset_window.as_deref() == Some("daily"))
    );

    // 行级隔离：他租户列空。
    let ghost = store.scope(OrgId("ghost-lb".into()));
    assert!(ghost.list_budgets().await.unwrap().is_empty());

    store.delete_org(&org).await.unwrap();
}

// ─── 层级和约束校验（check_budget_sum_constraints）────────────────────────────────────────────

/// 向下：缩减 org 预算低于子部门之和 → 拒绝。
#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-tenancy --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn check_org_budget_rejects_when_team_sum_exceeds_new_amount() {
    let Some(store) = store_or_skip().await else {
        return;
    };
    let org = OrgId("acme-chk1".into());
    store.delete_org(&org).await.ok();
    store.create_org(&org, "Acme").await.unwrap();
    let scope = store.scope(org.clone());
    scope
        .create_team(&TeamId("chkteam1a".into()), "T1", "test")
        .await
        .unwrap();
    scope
        .create_team(&TeamId("chkteam1b".into()), "T2", "test")
        .await
        .unwrap();
    scope
        .upsert_budget(
            BudgetScope::Org,
            "acme-chk1",
            dec!(1000),
            None,
            None,
            ResetWindow::None,
        )
        .await
        .unwrap();
    scope
        .upsert_budget(
            BudgetScope::Team,
            "chkteam1a",
            dec!(500),
            None,
            None,
            ResetWindow::None,
        )
        .await
        .unwrap();
    scope
        .upsert_budget(
            BudgetScope::Team,
            "chkteam1b",
            dec!(300),
            None,
            None,
            ResetWindow::None,
        )
        .await
        .unwrap();
    // 缩减到 700（< 800）→ 应拒绝
    let err = scope
        .check_budget_sum_constraints(BudgetScope::Org, "acme-chk1", dec!(700))
        .await
        .unwrap_err();
    assert!(
        err.is_budget_constraint(),
        "应 BudgetConstraint，got {err:?}"
    );
    // 恰好等于 800 → 通过
    scope
        .check_budget_sum_constraints(BudgetScope::Org, "acme-chk1", dec!(800))
        .await
        .unwrap();
    store.delete_org(&org).await.unwrap();
}

/// 向上：新建部门预算导致兄弟之和超出 org 预算 → 拒绝；无 org 预算时无约束。
#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-tenancy --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn check_team_budget_rejects_when_sibling_sum_exceeds_org() {
    let Some(store) = store_or_skip().await else {
        return;
    };
    let org = OrgId("acme-chk2".into());
    store.delete_org(&org).await.ok();
    store.create_org(&org, "Acme").await.unwrap();
    let scope = store.scope(org.clone());
    scope
        .create_team(&TeamId("chkteam2a".into()), "T1", "test")
        .await
        .unwrap();
    scope
        .create_team(&TeamId("chkteam2b".into()), "T2", "test")
        .await
        .unwrap();
    scope
        .upsert_budget(
            BudgetScope::Org,
            "acme-chk2",
            dec!(1000),
            None,
            None,
            ResetWindow::None,
        )
        .await
        .unwrap();
    scope
        .upsert_budget(
            BudgetScope::Team,
            "chkteam2a",
            dec!(700),
            None,
            None,
            ResetWindow::None,
        )
        .await
        .unwrap();
    // 700+400=1100 > 1000 → 拒绝
    let err = scope
        .check_budget_sum_constraints(BudgetScope::Team, "chkteam2b", dec!(400))
        .await
        .unwrap_err();
    assert!(
        err.is_budget_constraint(),
        "应 BudgetConstraint，got {err:?}"
    );
    // 700+300=1000 恰好等于 → 通过
    scope
        .check_budget_sum_constraints(BudgetScope::Team, "chkteam2b", dec!(300))
        .await
        .unwrap();
    // 无 org 预算 → 无约束
    let org2 = OrgId("acme-chk2-nb".into());
    store.delete_org(&org2).await.ok();
    store.create_org(&org2, "NoBudget").await.unwrap();
    let scope2 = store.scope(org2.clone());
    scope2
        .create_team(&TeamId("chkteam2c".into()), "T3", "test")
        .await
        .unwrap();
    scope2
        .check_budget_sum_constraints(BudgetScope::Team, "chkteam2c", dec!(9999))
        .await
        .unwrap();
    store.delete_org(&org).await.unwrap();
    store.delete_org(&org2).await.unwrap();
}

/// 向上：vkey 预算之和超出项目预算 → 拒绝；无项目预算时无约束。
#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-tenancy --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn check_vkey_budget_rejects_when_sum_exceeds_project() {
    let Some(store) = store_or_skip().await else {
        return;
    };
    let org = OrgId("acme-chk3".into());
    store.delete_org(&org).await.ok();
    store.create_org(&org, "Acme").await.unwrap();
    let scope = store.scope(org.clone());
    scope
        .create_team(&TeamId("chkteam3".into()), "T", "test")
        .await
        .unwrap();
    scope
        .create_project(
            &ProjectId("chkproj3".into()),
            &TeamId("chkteam3".into()),
            "P",
            "test",
        )
        .await
        .unwrap();
    scope
        .create_virtual_key(
            &VirtualKeyId("chkvk3a".into()),
            &TeamId("chkteam3".into()),
            &ProjectId("chkproj3".into()),
            "hash-chkvk3a",
            &[],
            "",
            "test",
        )
        .await
        .unwrap();
    scope
        .create_virtual_key(
            &VirtualKeyId("chkvk3b".into()),
            &TeamId("chkteam3".into()),
            &ProjectId("chkproj3".into()),
            "hash-chkvk3b",
            &[],
            "",
            "test",
        )
        .await
        .unwrap();
    scope
        .upsert_budget(
            BudgetScope::Project,
            "chkproj3",
            dec!(500),
            None,
            None,
            ResetWindow::None,
        )
        .await
        .unwrap();
    scope
        .upsert_budget(
            BudgetScope::VirtualKey,
            "chkvk3a",
            dec!(300),
            None,
            None,
            ResetWindow::None,
        )
        .await
        .unwrap();
    // 300+250=550 > 500 → 拒绝
    let err = scope
        .check_budget_sum_constraints(BudgetScope::VirtualKey, "chkvk3b", dec!(250))
        .await
        .unwrap_err();
    assert!(
        err.is_budget_constraint(),
        "应 BudgetConstraint，got {err:?}"
    );
    // 300+200=500 恰好等于 → 通过
    scope
        .check_budget_sum_constraints(BudgetScope::VirtualKey, "chkvk3b", dec!(200))
        .await
        .unwrap();
    store.delete_org(&org).await.unwrap();
}

// ─── 隔层约束（中间层无预算时穿透到更上层）─────────────────────────────────────────────

/// 隔层（org↔project，部门无预算）：组织预算须计入「无部门预算的项目」之和；
/// 新设项目预算时也须穿透到组织校验。
#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-tenancy --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn check_skiplevel_org_counts_orphan_projects() {
    let Some(store) = store_or_skip().await else {
        return;
    };
    let org = OrgId("acme-sk1".into());
    store.delete_org(&org).await.ok();
    store.create_org(&org, "Acme").await.unwrap();
    let scope = store.scope(org.clone());
    // 部门 T 故意不设预算 → 其下项目预算直接受组织约束。
    scope
        .create_team(&TeamId("skteam1".into()), "T", "test")
        .await
        .unwrap();
    scope
        .create_project(
            &ProjectId("skp1a".into()),
            &TeamId("skteam1".into()),
            "P1",
            "test",
        )
        .await
        .unwrap();
    scope
        .create_project(
            &ProjectId("skp1b".into()),
            &TeamId("skteam1".into()),
            "P2",
            "test",
        )
        .await
        .unwrap();
    scope
        .upsert_budget(
            BudgetScope::Org,
            "acme-sk1",
            dec!(1000),
            None,
            None,
            ResetWindow::None,
        )
        .await
        .unwrap();
    scope
        .upsert_budget(
            BudgetScope::Project,
            "skp1a",
            dec!(600),
            None,
            None,
            ResetWindow::None,
        )
        .await
        .unwrap();
    // 新设项目预算穿透到组织：600 + 500 = 1100 > 1000 → 拒绝（部门无预算，隔层归组织）。
    let err = scope
        .check_budget_sum_constraints(BudgetScope::Project, "skp1b", dec!(500))
        .await
        .unwrap_err();
    assert!(
        err.is_budget_constraint(),
        "项目隔层超组织应拒，got {err:?}"
    );
    // 400 → 600+400=1000 恰好等于 → 通过。
    scope
        .check_budget_sum_constraints(BudgetScope::Project, "skp1b", dec!(400))
        .await
        .unwrap();
    // 组织向下：缩减组织到 500，但孤儿项目 P1 已占 600 → 拒绝（旧实现只看部门之和=0 会漏放）。
    let err2 = scope
        .check_budget_sum_constraints(BudgetScope::Org, "acme-sk1", dec!(500))
        .await
        .unwrap_err();
    assert!(
        err2.is_budget_constraint(),
        "组织须计入孤儿项目，got {err2:?}"
    );
    store.delete_org(&org).await.unwrap();
}

/// 隔层（vkey↔org，项目与部门均无预算）：密钥预算之和须深度穿透到组织校验。
#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-tenancy --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn check_skiplevel_vkey_to_org_deep() {
    let Some(store) = store_or_skip().await else {
        return;
    };
    let org = OrgId("acme-sk2".into());
    store.delete_org(&org).await.ok();
    store.create_org(&org, "Acme").await.unwrap();
    let scope = store.scope(org.clone());
    scope
        .create_team(&TeamId("skteam2".into()), "T", "test")
        .await
        .unwrap();
    scope
        .create_project(
            &ProjectId("skp2".into()),
            &TeamId("skteam2".into()),
            "P",
            "test",
        )
        .await
        .unwrap();
    scope
        .create_virtual_key(
            &VirtualKeyId("skvk2a".into()),
            &TeamId("skteam2".into()),
            &ProjectId("skp2".into()),
            "hash-skvk2a",
            &[],
            "",
            "test",
        )
        .await
        .unwrap();
    scope
        .create_virtual_key(
            &VirtualKeyId("skvk2b".into()),
            &TeamId("skteam2".into()),
            &ProjectId("skp2".into()),
            "hash-skvk2b",
            &[],
            "",
            "test",
        )
        .await
        .unwrap();
    // 仅组织有预算；项目、部门均无 → 密钥直接受组织约束。
    scope
        .upsert_budget(
            BudgetScope::Org,
            "acme-sk2",
            dec!(1000),
            None,
            None,
            ResetWindow::None,
        )
        .await
        .unwrap();
    scope
        .upsert_budget(
            BudgetScope::VirtualKey,
            "skvk2a",
            dec!(700),
            None,
            None,
            ResetWindow::None,
        )
        .await
        .unwrap();
    // 700 + 400 = 1100 > 1000 → 拒绝（vkey 深度隔层到 org）。
    let err = scope
        .check_budget_sum_constraints(BudgetScope::VirtualKey, "skvk2b", dec!(400))
        .await
        .unwrap_err();
    assert!(
        err.is_budget_constraint(),
        "密钥深度隔层超组织应拒，got {err:?}"
    );
    // 300 → 1000 恰好等于 → 通过。
    scope
        .check_budget_sum_constraints(BudgetScope::VirtualKey, "skvk2b", dec!(300))
        .await
        .unwrap();
    store.delete_org(&org).await.unwrap();
}

/// 隔层（vkey↔team，项目无预算但部门有）：密钥归属到最近的有预算祖先=部门。
#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-tenancy --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn check_skiplevel_vkey_to_team() {
    let Some(store) = store_or_skip().await else {
        return;
    };
    let org = OrgId("acme-sk3".into());
    store.delete_org(&org).await.ok();
    store.create_org(&org, "Acme").await.unwrap();
    let scope = store.scope(org.clone());
    scope
        .create_team(&TeamId("skteam3".into()), "T", "test")
        .await
        .unwrap();
    scope
        .create_project(
            &ProjectId("skp3".into()),
            &TeamId("skteam3".into()),
            "P",
            "test",
        )
        .await
        .unwrap();
    scope
        .create_virtual_key(
            &VirtualKeyId("skvk3a".into()),
            &TeamId("skteam3".into()),
            &ProjectId("skp3".into()),
            "hash-skvk3a",
            &[],
            "",
            "test",
        )
        .await
        .unwrap();
    scope
        .create_virtual_key(
            &VirtualKeyId("skvk3b".into()),
            &TeamId("skteam3".into()),
            &ProjectId("skp3".into()),
            "hash-skvk3b",
            &[],
            "",
            "test",
        )
        .await
        .unwrap();
    // 部门有预算、项目无预算 → 密钥的最近有预算祖先是部门。
    scope
        .upsert_budget(
            BudgetScope::Team,
            "skteam3",
            dec!(500),
            None,
            None,
            ResetWindow::None,
        )
        .await
        .unwrap();
    scope
        .upsert_budget(
            BudgetScope::VirtualKey,
            "skvk3a",
            dec!(300),
            None,
            None,
            ResetWindow::None,
        )
        .await
        .unwrap();
    // 300 + 250 = 550 > 500 → 拒绝（vkey 隔过无预算的项目，归到部门）。
    let err = scope
        .check_budget_sum_constraints(BudgetScope::VirtualKey, "skvk3b", dec!(250))
        .await
        .unwrap_err();
    assert!(
        err.is_budget_constraint(),
        "密钥隔层超部门应拒，got {err:?}"
    );
    // 200 → 500 恰好等于 → 通过。
    scope
        .check_budget_sum_constraints(BudgetScope::VirtualKey, "skvk3b", dec!(200))
        .await
        .unwrap();
    store.delete_org(&org).await.unwrap();
}

/// 新设中间层预算收紧向下约束：原本隔层归组织的孙层，设了中间层预算后改归中间层。
#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-tenancy --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn check_new_intermediate_budget_recaptures_descendants() {
    let Some(store) = store_or_skip().await else {
        return;
    };
    let org = OrgId("acme-sk4".into());
    store.delete_org(&org).await.ok();
    store.create_org(&org, "Acme").await.unwrap();
    let scope = store.scope(org.clone());
    scope
        .create_team(&TeamId("skteam4".into()), "T", "test")
        .await
        .unwrap();
    scope
        .create_project(
            &ProjectId("skp4".into()),
            &TeamId("skteam4".into()),
            "P",
            "test",
        )
        .await
        .unwrap();
    scope
        .create_virtual_key(
            &VirtualKeyId("skvk4".into()),
            &TeamId("skteam4".into()),
            &ProjectId("skp4".into()),
            "hash-skvk4",
            &[],
            "",
            "test",
        )
        .await
        .unwrap();
    // org 1000；项目无预算；密钥 800（隔层归 org，800≤1000 OK）。
    scope
        .upsert_budget(
            BudgetScope::Org,
            "acme-sk4",
            dec!(1000),
            None,
            None,
            ResetWindow::None,
        )
        .await
        .unwrap();
    scope
        .upsert_budget(
            BudgetScope::VirtualKey,
            "skvk4",
            dec!(800),
            None,
            None,
            ResetWindow::None,
        )
        .await
        .unwrap();
    // 现在给项目设 500：其下密钥 800 改归项目 → 800 > 500 → 拒绝（向下约束被新中间层收紧）。
    let err = scope
        .check_budget_sum_constraints(BudgetScope::Project, "skp4", dec!(500))
        .await
        .unwrap_err();
    assert!(
        err.is_budget_constraint(),
        "新中间层须捕获其下密钥，got {err:?}"
    );
    // 给项目设 800 恰好等于 → 通过（且 800≤org 1000，向上也过）。
    scope
        .check_budget_sum_constraints(BudgetScope::Project, "skp4", dec!(800))
        .await
        .unwrap();
    store.delete_org(&org).await.unwrap();
}
