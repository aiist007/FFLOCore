//! 组合路由器（L3.2）：**条件先行 → 语义兜底**（D10）。
//!
//! [`CompositeRouter`] 是 [`crate::ConditionalRouter`] 的**严格超集**——语义档为 None 时行为完全一致
//! （条件首命中或 `Fallback{NoMatch}`）。mode 应用 + org resolve 上提至此（[`crate::conditional::apply_mode`]
//! 单一真源）；条件命中即定、**不 embed**（成本守门）；仅「条件无命中 + 有语义档 + query 非空」才触发 embedding。
//!
//! **回落哲学（D4）**：`decide` 永不返 `Err`——query None / embed 失败 / 低于阈值 / 无匹配一律保守回落
//! 入口 model + 记 `FallbackReason`，绝不冒泡（boot 严格 fail-fast / 运行期宽容回落，对偶）。
//!
//! 设计见 spec §6（语义降本）/§3.2（编排）/§4（回落）/ ADR 0007。

use std::sync::Arc;

use async_trait::async_trait;

use crate::conditional::{RouteCandidate, RoutingMode, RoutingPolicy, apply_mode};
use crate::semantic::{Embedder, SemanticPolicy, classify};
use crate::{CostTier, DecisionKind, FallbackReason, RouteDecision, RouteRequest, Router};

/// 条件 + 语义组合路由器：持分层策略（含可选语义档）+ 共享 [`Embedder`]。
pub struct CompositeRouter {
    policy: RoutingPolicy,
    embedder: Arc<dyn Embedder>,
}

impl CompositeRouter {
    pub fn new(policy: RoutingPolicy, embedder: Arc<dyn Embedder>) -> Self {
        Self { policy, embedder }
    }
}

#[async_trait]
impl Router for CompositeRouter {
    async fn decide(&self, req: &RouteRequest<'_>) -> RouteDecision {
        let policy = self.policy.resolve(req.org_id);
        if policy.mode == RoutingMode::Off {
            // 显式关：embed 前短路（off org 不付 embedding 成本）。
            return RouteDecision::fallback(req.requested_model, FallbackReason::Disabled);
        }

        // ① 条件先行：命中即定、**不 embed**（确定性硬规则优先于成本优化，D10）。
        if let Some(rule) = policy.match_conditional(req) {
            return apply_mode(
                policy.mode,
                req.requested_model,
                RouteCandidate {
                    target_model: rule.target_model.clone(),
                    kind: DecisionKind::Conditional,
                    matched: Some(rule.label().to_string()),
                    confidence: None,
                    tier_shift: None,
                },
            );
        }

        // ② 语义兜底：仅当该 org 配了语义档。
        let Some(sem) = &policy.semantic else {
            return RouteDecision::fallback(req.requested_model, FallbackReason::NoMatch);
        };
        // query 缺失（多模态/空）→ 语义 no-op 回落（不 embed）。
        let Some(query) = req.query else {
            return RouteDecision::fallback(req.requested_model, FallbackReason::NoQuery);
        };
        // embed：任何失败 / 空向量 → 回落（D4 不冒泡）。
        let vector = match self.embedder.embed(query).await {
            Ok(v) if !v.is_empty() => v,
            Ok(_) | Err(_) => {
                return RouteDecision::fallback(req.requested_model, FallbackReason::EmbedError);
            }
        };
        // 余弦最近类别 ≥阈值 → 路由；否则回落（不强路由）。
        match classify(&sem.categories, &vector, sem.score_threshold) {
            Some((cat, score)) => apply_mode(
                policy.mode,
                req.requested_model,
                RouteCandidate {
                    target_model: cat.target_model.clone(),
                    kind: DecisionKind::Semantic,
                    matched: Some(cat.name.clone()),
                    confidence: Some(score),
                    // pilot：from_tier=Unknown（无 model→tier 表，spec §6.2.5）；to=类别档（ROI 信号）。
                    tier_shift: Some((CostTier::Unknown, cat.tier)),
                },
            ),
            None => RouteDecision::fallback(req.requested_model, FallbackReason::BelowThreshold),
        }
    }

    /// 内省现行语义策略（P5.2b 再校准）：resolve 该 org 的分层策略 → 克隆其语义档（None = 该 org 无语义档）。
    fn semantic_policy_for(&self, org: Option<&str>) -> Option<SemanticPolicy> {
        self.policy.resolve(org).semantic.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::conditional::{Condition, ConditionalRule, MatchOp, OrgRoutingPolicy};
    use crate::semantic::{EmbedError, SemanticCategory, SemanticPolicy};

    /// 返固定向量、计调用次数的 mock embedder。
    struct FixedEmbedder {
        calls: AtomicUsize,
        vec: Vec<f32>,
    }
    impl FixedEmbedder {
        fn new(vec: Vec<f32>) -> Arc<Self> {
            Arc::new(Self {
                calls: AtomicUsize::new(0),
                vec,
            })
        }
    }
    #[async_trait]
    impl Embedder for FixedEmbedder {
        async fn embed(&self, _t: &str) -> Result<Vec<f32>, EmbedError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.vec.clone())
        }
    }

    /// 永远失败的 embedder（D4 注入）。
    struct FailingEmbedder;
    #[async_trait]
    impl Embedder for FailingEmbedder {
        async fn embed(&self, _t: &str) -> Result<Vec<f32>, EmbedError> {
            Err(EmbedError::Transport("boom".into()))
        }
    }

    fn cat(name: &str, target: &str, tier: CostTier, centroid: Vec<f32>) -> SemanticCategory {
        SemanticCategory {
            name: name.into(),
            target_model: target.into(),
            tier,
            centroid: crate::semantic::normalize(&centroid),
        }
    }

    fn sem_policy(
        mode: RoutingMode,
        cats: Vec<SemanticCategory>,
        threshold: f32,
    ) -> OrgRoutingPolicy {
        OrgRoutingPolicy {
            mode,
            conditional: Vec::new(),
            semantic: Some(SemanticPolicy {
                categories: cats,
                score_threshold: threshold,
            }),
        }
    }

    fn req<'a>(
        model: &'a str,
        org: Option<&'a str>,
        tags: &'a HashMap<String, String>,
        query: Option<&'a str>,
    ) -> RouteRequest<'a> {
        RouteRequest {
            requested_model: model,
            org_id: org,
            team_id: None,
            project_id: None,
            virtual_key_id: None,
            tags,
            query,
        }
    }

    fn router(policy: OrgRoutingPolicy, embedder: Arc<dyn Embedder>) -> CompositeRouter {
        CompositeRouter::new(RoutingPolicy::new(policy, HashMap::new()), embedder)
    }

    #[tokio::test]
    async fn conditional_first_does_not_embed() {
        // 既有条件规则又有语义档：条件命中 → 用条件 target、embedder 调用 0 次。
        let emb = FixedEmbedder::new(vec![1.0, 0.0]);
        let mut policy = sem_policy(
            RoutingMode::Live,
            vec![cat("cheap", "sem-model", CostTier::Cheap, vec![1.0, 0.0])],
            0.5,
        );
        policy.conditional = vec![ConditionalRule {
            name: Some("rule".into()),
            when: Condition::Tag {
                key: "task".into(),
                op: MatchOp::Eq,
                value: "legal".into(),
            },
            target_model: "cond-model".into(),
        }];
        let r = router(policy, emb.clone());
        let tags: HashMap<String, String> = [("task".into(), "legal".into())].into();
        let d = r.decide(&req("gpt-4", None, &tags, Some("hi"))).await;
        assert_eq!(d.effective_model, "cond-model");
        assert_eq!(d.kind, DecisionKind::Conditional);
        assert_eq!(emb.calls.load(Ordering::SeqCst), 0, "条件命中绝不 embed");
    }

    #[tokio::test]
    async fn semantic_match_routes_with_confidence_and_tier() {
        // query 向量与 cheap 质心同向 → 命中、confidence 高、tier_shift=(unknown,cheap)。
        let emb = FixedEmbedder::new(vec![1.0, 0.0]);
        let policy = sem_policy(
            RoutingMode::Live,
            vec![
                cat("cheap", "mini", CostTier::Cheap, vec![1.0, 0.0]),
                cat("strong", "opus", CostTier::Strong, vec![0.0, 1.0]),
            ],
            0.8,
        );
        let r = router(policy, emb.clone());
        let tags = HashMap::new();
        let d = r
            .decide(&req("gpt-4", None, &tags, Some("summarize this")))
            .await;
        assert_eq!(d.effective_model, "mini");
        assert_eq!(d.kind, DecisionKind::Semantic);
        assert_eq!(d.matched.as_deref(), Some("cheap"));
        assert!(d.confidence.unwrap() > 0.99);
        assert_eq!(d.tier_shift, Some((CostTier::Unknown, CostTier::Cheap)));
        assert_eq!(emb.calls.load(Ordering::SeqCst), 1);
        assert_eq!(d.to_record_string("gpt-4"), "semantic:gpt-4→mini");
    }

    #[tokio::test]
    async fn below_threshold_falls_back() {
        // query 在两正交质心 45°（余弦≈0.707）；阈值 0.9 → 回落。
        let emb = FixedEmbedder::new(vec![1.0, 1.0]);
        let policy = sem_policy(
            RoutingMode::Live,
            vec![
                cat("a", "ma", CostTier::Cheap, vec![1.0, 0.0]),
                cat("b", "mb", CostTier::Strong, vec![0.0, 1.0]),
            ],
            0.9,
        );
        let r = router(policy, emb);
        let tags = HashMap::new();
        let d = r
            .decide(&req("gpt-4", None, &tags, Some("ambiguous")))
            .await;
        assert_eq!(d.effective_model, "gpt-4");
        assert_eq!(d.kind, DecisionKind::Fallback);
        assert_eq!(d.fallback_reason, Some(FallbackReason::BelowThreshold));
    }

    #[tokio::test]
    async fn no_query_falls_back_without_embed() {
        let emb = FixedEmbedder::new(vec![1.0, 0.0]);
        let policy = sem_policy(
            RoutingMode::Live,
            vec![cat("a", "ma", CostTier::Cheap, vec![1.0, 0.0])],
            0.5,
        );
        let r = router(policy, emb.clone());
        let tags = HashMap::new();
        let d = r.decide(&req("gpt-4", None, &tags, None)).await;
        assert_eq!(d.fallback_reason, Some(FallbackReason::NoQuery));
        assert_eq!(emb.calls.load(Ordering::SeqCst), 0, "无 query 不 embed");
    }

    #[tokio::test]
    async fn embed_error_falls_back_not_bubbled() {
        // D4：embedder 失败 → Fallback{EmbedError}、effective=requested、绝不 Err。
        let policy = sem_policy(
            RoutingMode::Live,
            vec![cat("a", "ma", CostTier::Cheap, vec![1.0, 0.0])],
            0.5,
        );
        let r = router(policy, Arc::new(FailingEmbedder));
        let tags = HashMap::new();
        let d = r.decide(&req("gpt-4", None, &tags, Some("x"))).await;
        assert_eq!(d.effective_model, "gpt-4");
        assert_eq!(d.fallback_reason, Some(FallbackReason::EmbedError));
    }

    #[tokio::test]
    async fn off_short_circuits_before_embed() {
        let emb = FixedEmbedder::new(vec![1.0, 0.0]);
        let policy = sem_policy(
            RoutingMode::Off,
            vec![cat("a", "ma", CostTier::Cheap, vec![1.0, 0.0])],
            0.5,
        );
        let r = router(policy, emb.clone());
        let tags = HashMap::new();
        let d = r.decide(&req("gpt-4", None, &tags, Some("x"))).await;
        assert_eq!(d.fallback_reason, Some(FallbackReason::Disabled));
        assert_eq!(emb.calls.load(Ordering::SeqCst), 0, "off 不 embed");
    }

    #[tokio::test]
    async fn shadow_records_would_route_and_tier() {
        let emb = FixedEmbedder::new(vec![1.0, 0.0]);
        let policy = sem_policy(
            RoutingMode::Shadow,
            vec![cat("cheap", "mini", CostTier::Cheap, vec![1.0, 0.0])],
            0.8,
        );
        let r = router(policy, emb);
        let tags = HashMap::new();
        let d = r.decide(&req("gpt-4", None, &tags, Some("x"))).await;
        assert_eq!(d.effective_model, "gpt-4", "shadow 不改写");
        assert_eq!(d.shadow_would_route.as_deref(), Some("mini"));
        assert_eq!(d.tier_shift, Some((CostTier::Unknown, CostTier::Cheap)));
        assert_eq!(d.to_record_string("gpt-4"), "shadow:gpt-4→mini");
    }

    #[tokio::test]
    async fn no_semantic_policy_is_conditional_equivalent() {
        // 无语义档 + 条件无命中 → Fallback{NoMatch}（退化为 ConditionalRouter 等价）。
        let emb = FixedEmbedder::new(vec![1.0, 0.0]);
        let policy = OrgRoutingPolicy {
            mode: RoutingMode::Live,
            conditional: vec![ConditionalRule {
                name: None,
                when: Condition::Tag {
                    key: "task".into(),
                    op: MatchOp::Eq,
                    value: "legal".into(),
                },
                target_model: "cond".into(),
            }],
            semantic: None,
        };
        let r = router(policy, emb.clone());
        let tags = HashMap::new(); // task 缺失 → 条件不命中
        let d = r.decide(&req("gpt-4", None, &tags, Some("x"))).await;
        assert_eq!(d.fallback_reason, Some(FallbackReason::NoMatch));
        assert_eq!(emb.calls.load(Ordering::SeqCst), 0, "无语义档不 embed");
    }

    #[tokio::test]
    async fn per_org_override_else_default_off() {
        // acme 覆盖语义 live；其他 org 落 default=Off。
        let emb = FixedEmbedder::new(vec![1.0, 0.0]);
        let mut overrides = HashMap::new();
        overrides.insert(
            "acme".to_string(),
            sem_policy(
                RoutingMode::Live,
                vec![cat("cheap", "mini", CostTier::Cheap, vec![1.0, 0.0])],
                0.8,
            ),
        );
        let r = CompositeRouter::new(
            RoutingPolicy::new(OrgRoutingPolicy::default(), overrides),
            emb,
        );
        let tags = HashMap::new();
        let acme = r
            .decide(&req("gpt-4", Some("acme"), &tags, Some("x")))
            .await;
        assert_eq!(acme.effective_model, "mini");
        let other = r
            .decide(&req("gpt-4", Some("globex"), &tags, Some("x")))
            .await;
        assert_eq!(other.fallback_reason, Some(FallbackReason::Disabled));
    }

    #[test]
    fn semantic_policy_introspection_resolves_per_org() {
        // P5.2b 再校准内省：acme 有语义档 → Some（含质心/阈值）；未覆盖 org 落 default（无语义）→ None。
        let emb = FixedEmbedder::new(vec![1.0, 0.0]);
        let mut overrides = HashMap::new();
        overrides.insert(
            "acme".to_string(),
            sem_policy(
                RoutingMode::Shadow,
                vec![cat("cheap", "mini", CostTier::Cheap, vec![1.0, 0.0])],
                0.8,
            ),
        );
        let r = CompositeRouter::new(
            RoutingPolicy::new(OrgRoutingPolicy::default(), overrides),
            emb,
        );
        let acme = r
            .semantic_policy_for(Some("acme"))
            .expect("acme 应有语义档");
        assert_eq!(acme.score_threshold, 0.8);
        assert_eq!(acme.categories.len(), 1);
        assert_eq!(acme.categories[0].name, "cheap");
        // 未覆盖 org / org=None → default 无语义档 → None。
        assert!(r.semantic_policy_for(Some("globex")).is_none());
        assert!(r.semantic_policy_for(None).is_none());
    }
}
