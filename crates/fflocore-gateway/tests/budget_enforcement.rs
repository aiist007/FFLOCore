//! P2b.2 分层预算**触库**端到端验收（env-gated，仿 `tenant_auth.rs` 双层 gate）。
//!
//! 默认 `#[ignore]`：`cargo test` 不触发（无 DB 也全绿）。真跑两条路径（P0-0 激活测试中层）：
//!   · **testcontainers（CI 集成 job / 无本地栈也行）**：`cargo test -p fflocore-gateway --features test-containers`
//!     ——自动起临时 PG（`17-alpine`），无需预跑 docker compose。
//!   · **本地 dev 栈（`--ignored` 复现，历史口径）**：`docker compose up -d` +
//!     `export FFLOCORE_TEST_DATABASE_URL=postgres://fflocore:fflocore_dev@127.0.0.1:5432/fflocore` +
//!     `cargo test -p fflocore-gateway --test budget_enforcement -- --ignored --nocapture`。
//!
//! 缺 `FFLOCORE_TEST_DATABASE_URL` 且无 Docker 时即**自跳过**。证什么：真实 `DbBudgetEnforcer` 经 `OrgScope` 读预算 + 窗口已用 →
//! 超硬阈 `Block`、未超 `Allow`、超软阈 `Warn`（真实 PG 上端到端编排，不走 HTTP——HTTP 402 映射已在
//! ingress 单测覆盖）。

mod common;

use std::sync::Arc;

use arc_swap::ArcSwap;
use rust_decimal_macros::dec;

use fflocore_metering::{BudgetContext, BudgetGate, DbBudgetEnforcer, Decision, LogNotifier};
use fflocore_tenancy::TenantStore;
use fflocore_tenancy::model::{BudgetScope, InferenceUsage, ResetWindow};
use fflocore_types::{OrgId, ProjectId, TeamId, VirtualKeyId};

async fn store_or_skip() -> Option<TenantStore> {
    let url = fflocore_testsupport::database_url().await?;
    let store = TenantStore::connect_lazy(&url).expect("FFLOCORE_TEST_DATABASE_URL 应可解析");
    store.migrate().await.expect("迁移应可应用到目标库");
    common::sweep_stale_fixture_orgs(&url).await; // 自愈：清扫历史 panic 运行泄漏的夹具 org
    Some(store)
}

fn nonce() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("系统时间应晚于 UNIX 纪元")
        .as_nanos();
    format!("b{n}")
}

/// 铺 org→team→project，返回上下文（vkey 任意——本测试用 project 级预算）。
async fn seed_ctx(store: &TenantStore, p: &str) -> BudgetContext {
    let org = OrgId(format!("{p}-org"));
    store.create_org(&org, "Acme").await.expect("建 org");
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
    BudgetContext {
        org,
        team,
        project,
        vkey: VirtualKeyId(format!("{p}-vk")),
        // F10：默认用 builtin 价目录里**有价**的 (provider, model)——既有阈值类测试不被未定价
        // fail-closed 干扰（要测未定价路径的用例自行覆盖这两个字段）。
        model: "deepseek-chat".into(),
        provider: Some("deepseek".into()),
        upstream_model: None,
        // P1-6：token 计费量纲（deepseek-chat 走 token 价）——阈值类测试的默认口径。
        billing_dimension: fflocore_metering::BillingDimension::Token,
    }
}

async fn record_cost(store: &TenantStore, ctx: &BudgetContext, cost: f64, id: &str) {
    let row = InferenceUsage {
        inference_id: id.into(),
        org_id: ctx.org.0.clone(),
        team_id: ctx.team.0.clone(),
        project_id: ctx.project.0.clone(),
        virtual_key_id: ctx.vkey.0.clone(),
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
        cost: Some(cost),
        currency: Some("cny".into()),
        price_provenance: Some("native_official".into()),
        created_at: chrono::Utc::now(),
    };
    store
        .scope(ctx.org.clone())
        .record_usage(&row)
        .await
        .expect("写账本");
}

fn enforcer(store: &TenantStore) -> DbBudgetEnforcer {
    DbBudgetEnforcer::new(
        store.clone(),
        Arc::new(LogNotifier),
        "cny".to_string(),
        // #302 起价目录走运行期 overlay 热槽 `Arc<ArcSwap<Resolver>>`（计费 sink/预算闸/展示共享）。
        Arc::new(ArcSwap::from_pointee(
            fflocore_discovery::resolver::Resolver::from_builtin().expect("builtin 价目录应可加载"),
        )),
        None, // 测试环境：进程内预留（v1 单实例语义）
    )
}

#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-gateway --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn enforcer_blocks_when_hard_exceeded() {
    let Some(store) = store_or_skip().await else {
        return;
    };
    let ctx = seed_ctx(&store, &nonce()).await;
    // project 级硬阈 0.01；已花 1.0 → 超硬。
    store
        .scope(ctx.org.clone())
        .upsert_budget(
            BudgetScope::Project,
            &ctx.project.0,
            dec!(0.01),
            Some(dec!(0.8)),
            Some(dec!(1.0)),
            ResetWindow::Monthly,
        )
        .await
        .unwrap();
    record_cost(&store, &ctx, 1.0, &format!("{}-u1", ctx.project.0)).await;

    let d = enforcer(&store).check(&ctx).await;
    assert!(
        matches!(d, Decision::Block { ref scope_level, .. } if scope_level == "project"),
        "超硬阈 → Block(project)，实得 {d:?}"
    );

    store.delete_org(&ctx.org).await.ok();
}

#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-gateway --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn enforcer_allows_under_budget() {
    let Some(store) = store_or_skip().await else {
        return;
    };
    let ctx = seed_ctx(&store, &nonce()).await;
    store
        .scope(ctx.org.clone())
        .upsert_budget(
            BudgetScope::Project,
            &ctx.project.0,
            dec!(1000),
            Some(dec!(0.8)),
            Some(dec!(1.0)),
            ResetWindow::Monthly,
        )
        .await
        .unwrap();
    record_cost(&store, &ctx, 1.0, &format!("{}-u1", ctx.project.0)).await;

    let d = enforcer(&store).check(&ctx).await;
    assert!(matches!(d, Decision::Allow), "远未超 → Allow，实得 {d:?}");

    store.delete_org(&ctx.org).await.ok();
}

/// F9（审计 R8）：预算闸 check-then-act 对异步账本的并发竞态——贴近硬阈时 N 并发 admit
/// **不得全过**。布局：amount=10、已花 9（一笔 cost=8 + 一笔 cost=1，窗口内 SUM=9、历史 MAX=8）。
/// 20 并发 admit 全读到同一 PG 快照（spent=9 < 10），无预留时 20 个全放行（攻击面=审计 F9 的
/// 「99% 硬阈租户 500 并发全过闸」）；有原子预留时首个放行即预留估算成本（历史 MAX=8），其余
/// 在同锁内看到 9+8=17 ≥ 10 → Block，恰放行 1 个。
#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-gateway --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn concurrent_admits_near_hard_threshold_do_not_all_pass() {
    let Some(store) = store_or_skip().await else {
        return;
    };
    let ctx = Arc::new(seed_ctx(&store, &nonce()).await);
    store
        .scope(ctx.org.clone())
        .upsert_budget(
            BudgetScope::Project,
            &ctx.project.0,
            dec!(10),
            None,
            None,
            ResetWindow::Monthly,
        )
        .await
        .unwrap();
    record_cost(&store, &ctx, 8.0, &format!("{}-u1", ctx.project.0)).await;
    record_cost(&store, &ctx, 1.0, &format!("{}-u2", ctx.project.0)).await;

    let gate = Arc::new(enforcer(&store));
    let mut handles = Vec::new();
    for _ in 0..20 {
        let gate = gate.clone();
        let ctx = ctx.clone();
        // 持住 reservation 返回（不在任务内 drop）——释放过早会让后续 admit 重新放行。
        handles.push(tokio::spawn(async move { gate.admit(&ctx).await }));
    }
    let mut allowed = 0;
    let mut reservations = Vec::new();
    for h in handles {
        let (d, r) = h.await.unwrap();
        if matches!(d, Decision::Allow | Decision::Warn(_)) {
            allowed += 1;
        }
        reservations.push(r);
    }
    assert_eq!(
        allowed, 1,
        "余量 1、历史单笔最大成本 8：并发 20 admit 应恰放行 1 个（原子预留），实放行 {allowed}"
    );

    // 释放预留后（落账可见性由账本行承接——此处余量未变）admit 应恢复放行（归还无泄漏）。
    drop(reservations);
    let (d, _r) = gate.admit(&ctx).await;
    assert!(
        matches!(d, Decision::Allow),
        "预留全部归还后 spent=9 < 10 应恢复 Allow，实得 {d:?}"
    );

    store.delete_org(&ctx.org).await.ok();
}

/// F10（审计 R8）：org 配了预算 + 模型解析不到任何可计价信号 → fail-closed Block。
/// 否则这笔花费以 cost=NULL 落账、被 `SUM(cost)` 天然剔除、永不触发硬阈（无上限烧钱通道）。
/// 预算余量给足（amount=1000、已花 0）——断言 Block 的原因是「未定价」而非「超阈」。
#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-gateway --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn enforcer_blocks_unpriced_model_when_org_has_budget() {
    let Some(store) = store_or_skip().await else {
        return;
    };
    let mut ctx = seed_ctx(&store, &nonce()).await;
    ctx.model = "no-such-unpriced-model".into();
    ctx.provider = None;
    store
        .scope(ctx.org.clone())
        .upsert_budget(
            BudgetScope::Project,
            &ctx.project.0,
            dec!(1000),
            None,
            None,
            ResetWindow::Monthly,
        )
        .await
        .unwrap();

    let d = enforcer(&store).check(&ctx).await;
    assert!(
        matches!(d, Decision::BlockUnpriced { ref model } if model == "no-such-unpriced-model"),
        "未定价模型 + 有预算 → fail-closed BlockUnpriced，实得 {d:?}"
    );

    store.delete_org(&ctx.org).await.ok();
}

/// F10 别名价格继承：入口别名**自身无价**、但 `upstream_model` 指向**有价**上游真名 → 不 fail-closed
/// （`claude-sonnet-5` 等虚拟别名自动继承其后端 `deepseek-*` 价，与 sink 落账、展示侧同口径）。
/// 无此继承前：别名直查落空 → 撞 BlockUnpriced 402（本次修复的核心回归）。
#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-gateway --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn enforcer_allows_unpriced_alias_inheriting_upstream_pricing() {
    let Some(store) = store_or_skip().await else {
        return;
    };
    let mut ctx = seed_ctx(&store, &nonce()).await;
    // 别名自身在价目录里查不到（虚拟别名），但 upstream 指向有价的 (deepseek, deepseek-chat)。
    ctx.model = "claude-alias-unpriced".into();
    ctx.provider = Some("deepseek".into());
    ctx.upstream_model = Some("deepseek-chat".into());
    store
        .scope(ctx.org.clone())
        .upsert_budget(
            BudgetScope::Project,
            &ctx.project.0,
            dec!(1000),
            None,
            None,
            ResetWindow::Monthly,
        )
        .await
        .unwrap();

    let d = enforcer(&store).check(&ctx).await;
    assert!(
        !matches!(d, Decision::BlockUnpriced { .. }),
        "别名无价但上游有价 → 继承放行、绝不 fail-closed，实得 {d:?}"
    );

    store.delete_org(&ctx.org).await.ok();
}

/// F10 边界：org **没配预算** → 未定价模型照常放行（无预算 = 未签成本控制契约，不引入新阻断面；
/// 未定价的可观测性由 sink 侧 NULL 落账承担）。
#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-gateway --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn enforcer_allows_unpriced_model_without_budget() {
    let Some(store) = store_or_skip().await else {
        return;
    };
    let mut ctx = seed_ctx(&store, &nonce()).await;
    ctx.model = "no-such-unpriced-model".into();
    ctx.provider = None;
    // 不配任何预算。

    let d = enforcer(&store).check(&ctx).await;
    assert!(
        matches!(d, Decision::Allow),
        "无预算 → 未定价不阻断，实得 {d:?}"
    );

    store.delete_org(&ctx.org).await.ok();
}

#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-gateway --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn enforcer_warns_on_soft_threshold() {
    let Some(store) = store_or_skip().await else {
        return;
    };
    let ctx = seed_ctx(&store, &nonce()).await;
    // amount 100, soft 0.8 → 软阈 80；已花 85 → 软超未硬超。
    store
        .scope(ctx.org.clone())
        .upsert_budget(
            BudgetScope::Project,
            &ctx.project.0,
            dec!(100),
            Some(dec!(0.8)),
            Some(dec!(1.0)),
            ResetWindow::Monthly,
        )
        .await
        .unwrap();
    record_cost(&store, &ctx, 85.0, &format!("{}-u1", ctx.project.0)).await;

    let d = enforcer(&store).check(&ctx).await;
    assert!(
        matches!(d, Decision::Warn(ref layers) if layers.len() == 1),
        "软超 → Warn（一层），实得 {d:?}"
    );

    store.delete_org(&ctx.org).await.ok();
}
