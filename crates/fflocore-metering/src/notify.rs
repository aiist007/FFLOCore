//! 预算告警出口：[`Notifier`] trait + [`LogNotifier`]（最小版）+ P2b.6 webhook 子模块
//! （[`flavor`] 各家差异纯函数 / [`webhook`] 投递 / [`composite`] 扇出）。

use async_trait::async_trait;

mod composite;
mod flavor;
mod webhook;

pub use composite::CompositeNotifier;
pub use flavor::{DeliveryError, SignedParts, WebhookFlavor};
pub use webhook::{
    HttpPoster, PostResponse, ReqwestPoster, RetryPolicy, TransportError, WebhookNotifier,
};

/// 一次预算告警事件（软阈触发）。幂等由 tenancy `record_budget_alert` 保证，本 trait 只管「发」。
/// 金额用串（避免 trait 暴露 `rust_decimal` 类型给 webhook 实现）。
#[derive(Debug, Clone)]
pub struct BudgetAlert {
    pub org_id: String,
    pub scope_level: String,
    pub scope_id: String,
    pub budget_id: String,
    pub spent: String,
    pub amount: String,
}

/// 告警出口抽象（gateway 经 `dyn` 注入；离线可 mock）。
#[async_trait]
pub trait Notifier: Send + Sync {
    async fn notify(&self, alert: BudgetAlert);
}

/// 最小实现：结构化日志。`budget_alert` 行（tenancy）即审计痕迹；P2b.6 接 webhook。
pub struct LogNotifier;

#[async_trait]
impl Notifier for LogNotifier {
    async fn notify(&self, a: BudgetAlert) {
        tracing::warn!(
            org = %a.org_id,
            scope_level = %a.scope_level,
            scope_id = %a.scope_id,
            budget_id = %a.budget_id,
            spent = %a.spent,
            amount = %a.amount,
            "预算软阈触发（一窗口一次）"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn log_notifier_does_not_panic() {
        let n = LogNotifier;
        n.notify(BudgetAlert {
            org_id: "acme".into(),
            scope_level: "team".into(),
            scope_id: "eng".into(),
            budget_id: "acme:team:eng".into(),
            spent: "85.0".into(),
            amount: "100.0".into(),
        })
        .await;
    }
}
