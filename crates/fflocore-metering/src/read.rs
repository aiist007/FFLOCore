//! 计量账本**读侧**（P1 读侧基座）：[`UsageReader`] 抽象 + [`DbUsageReader`] 生产实现。
//!
//! 与写侧 [`MeteringSink`](crate::sink) 对偶——写侧落 `inference_usage`，读侧把它读出来供控制台
//! 「用量与成本」视图。行级隔离仍**单一收口**在 `fflocore-tenancy::OrgScope`（本 crate 不自开连接池、
//! 不写裸 SQL，守 F5.4）：[`DbUsageReader`] 仅持 [`TenantStore`]、按 org 降为 `OrgScope` 再委派查询。

use async_trait::async_trait;
use fflocore_tenancy::model::{
    CostBreakdownBucket, CostDimension, InferenceRecord, TimeBucket, UsageFilter, UsageSeriesPoint,
    UsageSummary,
};
use fflocore_tenancy::{TenancyError, TenantStore};
use fflocore_types::OrgId;

/// 读侧结果别名（tenancy 未公开 `Result`，故就地绑定其公开错误 [`TenancyError`]）。
type TenancyResult<T> = std::result::Result<T, TenancyError>;

/// 账本只读抽象（gateway 经 `dyn` 注入；离线可 mock，对偶 [`MeteringSink`](crate::sink::MeteringSink)）。
/// 每个方法都收 `org`——读侧同样**强制行级隔离**（委派 `OrgScope`，调用方无从读他租户）。
#[async_trait]
pub trait UsageReader: Send + Sync {
    /// 用量概览：token/请求合计 + 按币种成本。
    async fn usage_summary(&self, org: &OrgId, filter: UsageFilter) -> TenancyResult<UsageSummary>;

    /// 用量时序（按 Asia/Shanghai 自然日/时归桶）。
    async fn usage_series(
        &self,
        org: &OrgId,
        filter: UsageFilter,
        bucket: TimeBucket,
    ) -> TenancyResult<Vec<UsageSeriesPoint>>;

    /// 用量明细（逐次推理行，倒序，`limit` 夹顶）。
    async fn list_inferences(
        &self,
        org: &OrgId,
        filter: UsageFilter,
        limit: i64,
    ) -> TenancyResult<Vec<InferenceRecord>>;

    /// 成本归因（按维度 × 币种拆解）。
    async fn cost_breakdown(
        &self,
        org: &OrgId,
        by: CostDimension,
        filter: UsageFilter,
    ) -> TenancyResult<Vec<CostBreakdownBucket>>;
}

/// 生产实现：持 [`TenantStore`]，每次按 org 降为 `OrgScope` 再委派（隔离收口仍在 tenancy）。
pub struct DbUsageReader {
    store: TenantStore,
}

impl DbUsageReader {
    pub fn new(store: TenantStore) -> Self {
        Self { store }
    }
}

#[async_trait]
impl UsageReader for DbUsageReader {
    async fn usage_summary(&self, org: &OrgId, filter: UsageFilter) -> TenancyResult<UsageSummary> {
        self.store.scope(org.clone()).usage_summary(&filter).await
    }

    async fn usage_series(
        &self,
        org: &OrgId,
        filter: UsageFilter,
        bucket: TimeBucket,
    ) -> TenancyResult<Vec<UsageSeriesPoint>> {
        self.store
            .scope(org.clone())
            .usage_series(&filter, bucket)
            .await
    }

    async fn list_inferences(
        &self,
        org: &OrgId,
        filter: UsageFilter,
        limit: i64,
    ) -> TenancyResult<Vec<InferenceRecord>> {
        self.store
            .scope(org.clone())
            .list_inferences(&filter, limit)
            .await
    }

    async fn cost_breakdown(
        &self,
        org: &OrgId,
        by: CostDimension,
        filter: UsageFilter,
    ) -> TenancyResult<Vec<CostBreakdownBucket>> {
        self.store
            .scope(org.clone())
            .cost_breakdown(by, &filter)
            .await
    }
}
