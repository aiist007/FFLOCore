//! `fflocore-routing` —— L3 智能路由（条件路由 + 语义降本）（kernel-free，零-TZ）。
//!
//! 在「确定最终目标模型之前」的智能决策层：① 声明式条件路由（L3.1）② 语义/成本降本路由（L3.2）。
//! 产物 = 改写 kernel 的 `Route::Model` 目标 model（L3 选主模型；provider 梯度可靠性归 L4/TZ，二者正交）。
//!
//! 设计见 docs/superpowers/specs/2026-06-07-p3-l3-intelligent-routing-design.md / ADR 0007。
//! 边界：绝不依赖 `tensorzero*`，不反向依赖 gateway；ML 分类器 / SR sidecar 作 `Router`/`Embedder`
//! trait 后门（pilot 进程内）。
//!
//! **回落哲学（D4）**：[`Router::decide`] **永不返 `Err`**——任何内部不确定性（无匹配 / 低于阈 /
//! embedder 失败）一律保守回落到入口 model（路由是优化层、非闸；失败 = 没开路由）。

mod composite;
mod conditional;
mod recalibrate;
mod semantic;
mod types;

pub use composite::CompositeRouter;
pub use conditional::{
    Condition, ConditionalRouter, ConditionalRule, MatchOp, OrgRoutingPolicy, RoutingMode,
    RoutingPolicy, TenantField,
};
pub use recalibrate::{
    CategoryRationale, CategoryStatus, MAX_REPRESENTATIVE_UTTERANCES, MIN_SAMPLES_TO_RECALIBRATE,
    ProposedCategory, RecalibrationInput, RecalibrationProposal, RecalibrationRationale,
    RecalibrationSample, ThresholdPoint, propose_recalibration,
};
pub use semantic::{
    CachingEmbedder, EmbedError, Embedder, OpenAiEmbedder, SemanticCategory, SemanticPolicy,
    centroid_of,
};
pub use types::{
    CostTier, DecisionKind, FallbackReason, RouteDecision, RouteRequest, extract_query,
};

use async_trait::async_trait;

/// 可组合路由器：条件 / 语义 / 组合链均实现此接口。
///
/// `decide` **永不返 `Err`**（类型层保证不冒泡，D4）：实现内部任何失败回落到 `req.requested_model`、
/// 置 `kind=Fallback`。
#[async_trait]
pub trait Router: Send + Sync {
    /// 据上下文产出路由决策。
    async fn decide(&self, req: &RouteRequest<'_>) -> RouteDecision;

    /// 内省该 org 的现行语义策略快照（P5.2b·F9.3.1 再校准取现行质心 / 阈值用）。
    /// 默认 `None`（[`PassthroughRouter`] / 纯条件路由无语义档）；[`CompositeRouter`] override 返回其策略克隆。
    /// 同步、无 I/O（只读内存策略）；克隆是离线 admin 路径，开销可忽略。
    fn semantic_policy_for(&self, _org: Option<&str>) -> Option<SemanticPolicy> {
        None
    }
}

/// 恒等路由器：对任意请求返回 [`RouteDecision::passthrough`]（effective == requested）。
///
/// 作 `AppState.router = None` 的显式等价物，供测试 / dev 验证接缝零行为变更。
#[derive(Debug, Default, Clone, Copy)]
pub struct PassthroughRouter;

#[async_trait]
impl Router for PassthroughRouter {
    async fn decide(&self, req: &RouteRequest<'_>) -> RouteDecision {
        RouteDecision::passthrough(req.requested_model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn req<'a>(model: &'a str, tags: &'a HashMap<String, String>) -> RouteRequest<'a> {
        RouteRequest {
            requested_model: model,
            org_id: None,
            team_id: None,
            project_id: None,
            virtual_key_id: None,
            tags,
            query: None,
        }
    }

    #[tokio::test]
    async fn passthrough_router_is_identity() {
        let tags = HashMap::new();
        let d = PassthroughRouter.decide(&req("gpt-4", &tags)).await;
        assert_eq!(d.effective_model, "gpt-4");
        assert_eq!(d.kind, DecisionKind::Passthrough);
        assert!(d.shadow_would_route.is_none());
        assert_eq!(d.outcome("gpt-4"), "unchanged");
    }
}
