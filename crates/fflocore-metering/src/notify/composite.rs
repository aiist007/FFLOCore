//! 多出口扇出（P2b.6）：把一条告警发给所有子 Notifier（如 LogNotifier + N 个 webhook）。

use std::sync::Arc;

use async_trait::async_trait;

use crate::notify::{BudgetAlert, Notifier};

/// 组合多个出口，`notify` 顺序扇出到每个子 notifier。
/// 子 notifier 各自非阻塞（LogNotifier 瞬时、WebhookNotifier 仅 spawn），故顺序 await 不引入延迟；
/// 投递失败隔离发生在各 WebhookNotifier 自己的后台任务里（互不影响）。
pub struct CompositeNotifier {
    sinks: Vec<Arc<dyn Notifier>>,
}

impl CompositeNotifier {
    pub fn new(sinks: Vec<Arc<dyn Notifier>>) -> Self {
        Self { sinks }
    }
}

#[async_trait]
impl Notifier for CompositeNotifier {
    async fn notify(&self, alert: BudgetAlert) {
        for sink in &self.sinks {
            sink.notify(alert.clone()).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Counter(Arc<AtomicUsize>);
    #[async_trait]
    impl Notifier for Counter {
        async fn notify(&self, _a: BudgetAlert) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn fans_out_to_all_sinks() {
        let a = Arc::new(AtomicUsize::new(0));
        let b = Arc::new(AtomicUsize::new(0));
        let comp = CompositeNotifier::new(vec![
            Arc::new(Counter(a.clone())),
            Arc::new(Counter(b.clone())),
        ]);
        comp.notify(BudgetAlert {
            org_id: "o".into(),
            scope_level: "team".into(),
            scope_id: "t".into(),
            budget_id: "b".into(),
            spent: "1".into(),
            amount: "1".into(),
        })
        .await;
        assert_eq!(a.load(Ordering::SeqCst), 1);
        assert_eq!(b.load(Ordering::SeqCst), 1);
    }
}
