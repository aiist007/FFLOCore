//! 触库集成测试共用支撑（`mod common;` 引入；只编进声明它的测试二进制）。
//! 与 `fflocore-tenancy/tests/common/mod.rs` 同构（integration tests 是独立 crate，无法跨包复用测试模块）。

use sqlx::postgres::PgPoolOptions;

/// 清扫历史泄漏的测试夹具 org（自愈）。
///
/// 各触库测试虽都有尾部 `delete_org` 清理，但测试 **panic / 被中断**时尾部清理不执行，
/// nonce id 的孤儿 org 会永久留在共享 dev 库（污染控制台组织下拉、且不走 admin API 无审计可溯，
/// 2026-06-10 实锤两例：budget_enforcement 前缀 `b` 的两个 Acme org）。每次触库测试 setup
/// 顺手清扫一遍即自愈。三重护栏防误删：
///   ① id 形如「小写字母套件前缀 + 纳秒 nonce + 连字符」（a/b/t/au 等，数字 ≥15 位）
///   ② 名字是各套件固定测试名（Acme / Globex / Acme2 / Doomed）
///   ③ 建于 1 小时前（绝不碰并行测试刚建的新鲜夹具）
/// 子层级靠 organization 的 `ON DELETE CASCADE` 连带；audit_log 已去 FK（append-only）不受波及。
/// fail-open：清扫失败不挡测试本体。
pub async fn sweep_stale_fixture_orgs(database_url: &str) {
    let Ok(pool) = PgPoolOptions::new()
        .max_connections(1)
        .connect(database_url)
        .await
    else {
        return;
    };
    let _ = sqlx::query(
        "DELETE FROM organization \
         WHERE name IN ('Acme','Globex','Acme2','Doomed') \
           AND id ~ '^[a-z]{1,3}[0-9]{15,}-' \
           AND created_at < now() - interval '1 hour'",
    )
    .execute(&pool)
    .await;
}
