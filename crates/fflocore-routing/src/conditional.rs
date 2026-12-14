//! 声明式条件路由（L3.1）：谓词树 + 求值 + 分层策略 + [`ConditionalRouter`]。
//!
//! 确定性、纯 CPU、无 I/O（`decide` 对条件档同步求值，async 仅为 [`crate::Router`] trait 统一）。
//! 产物 = 改写 `Route::Model` 的目标 model（命中规则的 `target_model`）或回落入口 model（D4）。
//!
//! 设计见 spec §5（条件路由）/§7（mode）/§9（租户策略）/§10（L3.1）。

use std::collections::HashMap;

use async_trait::async_trait;

use crate::semantic::SemanticPolicy;
use crate::{CostTier, DecisionKind, FallbackReason, RouteDecision, RouteRequest, Router};

/// 字符串匹配算子（条件叶子用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchOp {
    /// 相等。
    Eq,
    /// 不等。
    NotEq,
    /// 前缀（`actual.starts_with(expected)`）。
    Prefix,
    /// 子串包含（`actual.contains(expected)`）。
    Contains,
    /// 属于逗号分隔集合（`expected` 形如 `"a,b,c"`，逐项 trim 后判等）。
    In,
}

impl MatchOp {
    pub fn as_str(self) -> &'static str {
        match self {
            MatchOp::Eq => "eq",
            MatchOp::NotEq => "neq",
            MatchOp::Prefix => "prefix",
            MatchOp::Contains => "contains",
            MatchOp::In => "in",
        }
    }

    /// 解析配置串（gateway `build_router` fail-fast 用）；未知 → None。
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "eq" => Some(MatchOp::Eq),
            "neq" => Some(MatchOp::NotEq),
            "prefix" => Some(MatchOp::Prefix),
            "contains" => Some(MatchOp::Contains),
            "in" => Some(MatchOp::In),
            _ => None,
        }
    }

    /// 对 `actual` 施加算子（`expected` = 规则里配的期望值）。
    pub fn matches(self, actual: &str, expected: &str) -> bool {
        match self {
            MatchOp::Eq => actual == expected,
            MatchOp::NotEq => actual != expected,
            MatchOp::Prefix => actual.starts_with(expected),
            MatchOp::Contains => actual.contains(expected),
            MatchOp::In => expected.split(',').map(str::trim).any(|e| e == actual),
        }
    }
}

/// 租户维选择子（`Tenant` 条件用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TenantField {
    Org,
    Team,
    Project,
    VirtualKey,
}

impl TenantField {
    pub fn as_str(self) -> &'static str {
        match self {
            TenantField::Org => "org",
            TenantField::Team => "team",
            TenantField::Project => "project",
            TenantField::VirtualKey => "virtual_key",
        }
    }

    /// 解析配置串（gateway fail-fast 用）；未知 → None。
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "org" => Some(TenantField::Org),
            "team" => Some(TenantField::Team),
            "project" => Some(TenantField::Project),
            "virtual_key" => Some(TenantField::VirtualKey),
            _ => None,
        }
    }

    /// 从请求上下文取该维的值（未鉴权 → None）。
    fn value<'a>(self, req: &RouteRequest<'a>) -> Option<&'a str> {
        match self {
            TenantField::Org => req.org_id,
            TenantField::Team => req.team_id,
            TenantField::Project => req.project_id,
            TenantField::VirtualKey => req.virtual_key_id,
        }
    }
}

/// 条件谓词树（`$and`/`$or`/`$not` + 叶子）。
///
/// **缺失语义（保守，D-tag-absent）**：`Tag{key,..}` 当 `key` 在 `tags` 中缺失 → **所有 op 一律 false**
/// （含 `NotEq`）。规则只在 tag 正向存在且匹配时命中；把缺失当 `NotEq=true` 会让未打标请求被意外路由
/// （如数据等级未标 → 误当非机密 → 错路由）。需要「缺失或不等」用 `Not(Tag{..,Eq,..})`（缺失 → `!false` = true）。
///
/// **租户维（D-tenant-exact）**：`Tenant{field,value}` 仅精确相等；对应维 None → false。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Condition {
    /// `$and`：全部子条件为真（空集 → true，vacuous truth）。
    All(Vec<Condition>),
    /// `$or`：任一子条件为真（空集 → false）。
    Any(Vec<Condition>),
    /// `$not`：子条件取反。
    Not(Box<Condition>),
    /// 归因标签匹配（role/task/data_class/latency_sla 等，调用方打入 `tags`）。
    Tag {
        key: String,
        op: MatchOp,
        value: String,
    },
    /// 入口 model 名匹配。
    Model { op: MatchOp, value: String },
    /// 租户维精确匹配。
    Tenant { field: TenantField, value: String },
}

impl Condition {
    /// 对请求上下文求值（纯 CPU、无 I/O）。
    pub fn eval(&self, req: &RouteRequest<'_>) -> bool {
        match self {
            Condition::All(cs) => cs.iter().all(|c| c.eval(req)),
            Condition::Any(cs) => cs.iter().any(|c| c.eval(req)),
            Condition::Not(c) => !c.eval(req),
            Condition::Tag { key, op, value } => match req.tags.get(key) {
                // 缺失 → false（含 NotEq）：规则只在 tag 正向存在且匹配时命中（D-tag-absent）。
                Some(actual) => op.matches(actual, value),
                None => false,
            },
            Condition::Model { op, value } => op.matches(req.requested_model, value),
            Condition::Tenant { field, value } => field.value(req).is_some_and(|v| v == value),
        }
    }
}

/// 路由模式（per-policy：默认 + per-org 覆盖，spec §7）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutingMode {
    /// 该策略不路由（显式关）：决策 = [`RouteDecision::fallback`]`(Disabled)`（与未配路由可区分）。
    Off,
    /// 算 + 记但不改写（observe-first）：命中 → effective==requested、`shadow_would_route=Some(target)`。
    Shadow,
    /// 改写：命中 → effective==target。
    Live,
}

impl RoutingMode {
    pub fn as_str(self) -> &'static str {
        match self {
            RoutingMode::Off => "off",
            RoutingMode::Shadow => "shadow",
            RoutingMode::Live => "live",
        }
    }

    /// 解析配置串（gateway fail-fast 用）；未知 → None。
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "off" => Some(RoutingMode::Off),
            "shadow" => Some(RoutingMode::Shadow),
            "live" => Some(RoutingMode::Live),
            _ => None,
        }
    }
}

/// 一次成功匹配（条件或语义）的**mode-agnostic 候选**：尚未据 mode 决定改写 / shadow 记录。
///
/// 由 [`ConditionalRouter`] / [`crate::CompositeRouter`] 产出，统一经 [`apply_mode`] 落成 [`RouteDecision`]
/// （mode 应用单一真源，D-mode-lift）。
pub(crate) struct RouteCandidate {
    pub target_model: String,
    pub kind: DecisionKind,
    pub matched: Option<String>,
    pub confidence: Option<f32>,
    pub tier_shift: Option<(CostTier, CostTier)>,
}

/// 据 mode 把候选落成决策（mode 应用单一真源）：
/// - `Live` → 改写 `effective=target`；
/// - `Shadow` → `effective=requested`、`shadow_would_route=Some(target)`；
/// - `would_route` / `tier_shift` **仅在 `target≠requested` 时保留**（target==requested 的 noop 不算 reroute）。
///
/// `Off` 由调用方在此之前短路成 `Fallback{Disabled}`（不会走到这里）。
pub(crate) fn apply_mode(mode: RoutingMode, requested: &str, c: RouteCandidate) -> RouteDecision {
    let changed = c.target_model != requested;
    let tier_shift = if changed { c.tier_shift } else { None };
    match mode {
        RoutingMode::Live => RouteDecision {
            effective_model: c.target_model,
            shadow_would_route: None,
            kind: c.kind,
            confidence: c.confidence,
            matched: c.matched,
            tier_shift,
            fallback_reason: None,
        },
        RoutingMode::Shadow => RouteDecision {
            effective_model: requested.to_string(),
            shadow_would_route: changed.then_some(c.target_model),
            kind: c.kind,
            confidence: c.confidence,
            matched: c.matched,
            tier_shift,
            fallback_reason: None,
        },
        RoutingMode::Off => unreachable!("Off 由调用方在 apply_mode 前短路成 Disabled 回落"),
    }
}

/// 一条条件路由规则：谓词树命中 → 路由到 `target_model`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConditionalRule {
    /// 可观测命中标签（缺省回退 `target_model`；config 定义、基数有界，仅进 span/retention）。
    pub name: Option<String>,
    pub when: Condition,
    pub target_model: String,
}

impl ConditionalRule {
    /// 命中标签：`name` 优先，否则回退 `target_model`（D-matched-label）。
    pub fn label(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.target_model)
    }
}

/// 单个 org（或默认）的路由策略：mode + 有序条件规则 + 可选语义档。
///
/// **默认（D-mode-default①）**：[`Default`] = `mode=Off`、空规则、无语义——**未在 config 点名的 org** resolve
/// 落此，不路由（路由是 opt-in，错路由有成本/合规代价）。注意区别 config seed 缺省 mode=`shadow`（点了名但没写 mode）。
///
/// **编排（D10）**：条件先行（[`match_conditional`](Self::match_conditional) 首命中即定），无命中再交
/// `semantic`（[`crate::CompositeRouter`] 据此 embed + 余弦兜底）。语义含 `f32` 质心 → 本类型**不实现 `Eq`**。
#[derive(Debug, Clone, PartialEq)]
pub struct OrgRoutingPolicy {
    pub mode: RoutingMode,
    pub conditional: Vec<ConditionalRule>,
    /// 可选语义降本档（L3.2）；None = 纯条件（[`ConditionalRouter`] 等价、零网络）。
    pub semantic: Option<SemanticPolicy>,
}

impl Default for OrgRoutingPolicy {
    fn default() -> Self {
        Self {
            mode: RoutingMode::Off,
            conditional: Vec::new(),
            semantic: None,
        }
    }
}

impl OrgRoutingPolicy {
    /// 首命中即定（纯求值、不含 mode）：返回首个 `when` 求值为真的规则。
    pub fn match_conditional(&self, req: &RouteRequest<'_>) -> Option<&ConditionalRule> {
        self.conditional.iter().find(|r| r.when.eval(req))
    }
}

/// 分层路由策略：默认策略 + per-org 覆盖（spec §9，config-only）。
#[derive(Debug, Clone, Default)]
pub struct RoutingPolicy {
    default: OrgRoutingPolicy,
    overrides: HashMap<String, OrgRoutingPolicy>,
}

impl RoutingPolicy {
    pub fn new(default: OrgRoutingPolicy, overrides: HashMap<String, OrgRoutingPolicy>) -> Self {
        Self { default, overrides }
    }

    /// 解析目标 org 的策略：命中覆盖用之，否则默认（未鉴权 org=None → 默认）。
    pub fn resolve(&self, org: Option<&str>) -> &OrgRoutingPolicy {
        org.and_then(|o| self.overrides.get(o))
            .unwrap_or(&self.default)
    }
}

/// 声明式条件路由器：实现 [`Router`]，据分层策略 + mode 改写 / 记录 / 回落。
///
/// `decide`：resolve org 策略 → `Off` 短路 `Fallback{Disabled}` → 首命中规则 →
/// `Live` 改写 effective / `Shadow` 记录 `shadow_would_route` 不改写 → 无命中 `Fallback{NoMatch}`。
/// **永不 Err**（D4）：任何「无法路由」都收束成回落入口 model。
#[derive(Debug, Clone)]
pub struct ConditionalRouter {
    policy: RoutingPolicy,
}

impl ConditionalRouter {
    pub fn new(policy: RoutingPolicy) -> Self {
        Self { policy }
    }
}

#[async_trait]
impl Router for ConditionalRouter {
    async fn decide(&self, req: &RouteRequest<'_>) -> RouteDecision {
        let policy = self.policy.resolve(req.org_id);
        if policy.mode == RoutingMode::Off {
            // 显式关：回落但记 Disabled（留存 `fallback:disabled:<model>` 可与「未配路由」区分）。
            return RouteDecision::fallback(req.requested_model, FallbackReason::Disabled);
        }
        let Some(rule) = policy.match_conditional(req) else {
            return RouteDecision::fallback(req.requested_model, FallbackReason::NoMatch);
        };
        // mode 应用走 [`apply_mode`] 单一真源（条件无 confidence/tier_shift）。
        apply_mode(
            policy.mode,
            req.requested_model,
            RouteCandidate {
                target_model: rule.target_model.clone(),
                kind: DecisionKind::Conditional,
                matched: Some(rule.label().to_string()),
                confidence: None,
                tier_shift: None,
            },
        )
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

    fn tagged(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn match_op_labels_and_parse_roundtrip() {
        for op in [
            MatchOp::Eq,
            MatchOp::NotEq,
            MatchOp::Prefix,
            MatchOp::Contains,
            MatchOp::In,
        ] {
            assert_eq!(MatchOp::parse(op.as_str()), Some(op));
        }
        assert_eq!(MatchOp::parse("bogus"), None);
    }

    #[test]
    fn match_op_semantics() {
        assert!(MatchOp::Eq.matches("gpt-4", "gpt-4"));
        assert!(!MatchOp::Eq.matches("gpt-4", "gpt-4o"));
        assert!(MatchOp::NotEq.matches("gpt-4", "gpt-4o"));
        assert!(MatchOp::Prefix.matches("gpt-4o-mini", "gpt-4o"));
        assert!(!MatchOp::Prefix.matches("claude-3", "gpt"));
        assert!(MatchOp::Contains.matches("anthropic/claude", "claude"));
        // In：逗号集，逐项 trim。
        assert!(MatchOp::In.matches("legal", "legal, finance ,hr"));
        assert!(!MatchOp::In.matches("eng", "legal,finance,hr"));
    }

    #[test]
    fn tenant_field_parse_and_extract() {
        for f in [
            TenantField::Org,
            TenantField::Team,
            TenantField::Project,
            TenantField::VirtualKey,
        ] {
            assert_eq!(TenantField::parse(f.as_str()), Some(f));
        }
        assert_eq!(TenantField::parse("nope"), None);
    }

    #[test]
    fn tag_condition_present_matches_and_differs() {
        let tags = tagged(&[("role", "legal")]);
        let r = req("gpt-4", &tags);
        assert!(
            Condition::Tag {
                key: "role".into(),
                op: MatchOp::Eq,
                value: "legal".into()
            }
            .eval(&r)
        );
        assert!(
            !Condition::Tag {
                key: "role".into(),
                op: MatchOp::Eq,
                value: "eng".into()
            }
            .eval(&r)
        );
        // 存在但不等 → NotEq 真。
        assert!(
            Condition::Tag {
                key: "role".into(),
                op: MatchOp::NotEq,
                value: "eng".into()
            }
            .eval(&r)
        );
    }

    #[test]
    fn tag_absent_is_false_for_all_ops_including_neq() {
        // D-tag-absent 钉死：缺失 tag → 所有 op false（含 NotEq）。
        let tags = HashMap::new();
        let r = req("gpt-4", &tags);
        for op in [MatchOp::Eq, MatchOp::NotEq, MatchOp::Contains, MatchOp::In] {
            assert!(
                !Condition::Tag {
                    key: "role".into(),
                    op,
                    value: "legal".into()
                }
                .eval(&r),
                "缺失 tag 在 {op:?} 下必须为 false（含 NotEq）"
            );
        }
        // 「缺失或不等」语义：用 Not(Tag{Eq})——缺失 → !false = true。
        let not_eq = Condition::Not(Box::new(Condition::Tag {
            key: "role".into(),
            op: MatchOp::Eq,
            value: "legal".into(),
        }));
        assert!(
            not_eq.eval(&r),
            "Not(Tag{{Eq}}) 在缺失时应为 true（缺失或不等语义）"
        );
    }

    #[test]
    fn model_condition_matches_requested() {
        let tags = HashMap::new();
        let r = req("gpt-4o-mini", &tags);
        assert!(
            Condition::Model {
                op: MatchOp::Prefix,
                value: "gpt-4o".into()
            }
            .eval(&r)
        );
        assert!(
            !Condition::Model {
                op: MatchOp::Eq,
                value: "claude-3".into()
            }
            .eval(&r)
        );
    }

    #[test]
    fn tenant_condition_exact_match_and_none() {
        let tags = HashMap::new();
        let r = RouteRequest {
            requested_model: "gpt-4",
            org_id: Some("acme"),
            team_id: None,
            project_id: None,
            virtual_key_id: None,
            tags: &tags,
            query: None,
        };
        assert!(
            Condition::Tenant {
                field: TenantField::Org,
                value: "acme".into()
            }
            .eval(&r)
        );
        assert!(
            !Condition::Tenant {
                field: TenantField::Org,
                value: "globex".into()
            }
            .eval(&r)
        );
        // team 维 None → false（D-tenant-exact）。
        assert!(
            !Condition::Tenant {
                field: TenantField::Team,
                value: "anything".into()
            }
            .eval(&r)
        );
    }

    #[test]
    fn boolean_tree_and_or_not_with_vacuous() {
        let tags = tagged(&[("role", "legal"), ("task", "contract")]);
        let r = req("gpt-4", &tags);
        let leaf = |k: &str, v: &str| Condition::Tag {
            key: k.into(),
            op: MatchOp::Eq,
            value: v.into(),
        };
        // All：两叶皆真 → 真。
        assert!(Condition::All(vec![leaf("role", "legal"), leaf("task", "contract")]).eval(&r));
        // All：一叶假 → 假。
        assert!(!Condition::All(vec![leaf("role", "legal"), leaf("task", "email")]).eval(&r));
        // Any：一叶真 → 真。
        assert!(Condition::Any(vec![leaf("role", "eng"), leaf("task", "contract")]).eval(&r));
        // Any：皆假 → 假。
        assert!(!Condition::Any(vec![leaf("role", "eng"), leaf("task", "email")]).eval(&r));
        // Not。
        assert!(Condition::Not(Box::new(leaf("role", "eng"))).eval(&r));
        // vacuous：空 All → true、空 Any → false。
        assert!(Condition::All(vec![]).eval(&r));
        assert!(!Condition::Any(vec![]).eval(&r));
    }
}

#[cfg(test)]
mod router_tests {
    use super::*;

    fn rule(name: &str, key: &str, val: &str, target: &str) -> ConditionalRule {
        ConditionalRule {
            name: Some(name.to_string()),
            when: Condition::Tag {
                key: key.into(),
                op: MatchOp::Eq,
                value: val.into(),
            },
            target_model: target.into(),
        }
    }

    fn org_policy(mode: RoutingMode, rules: Vec<ConditionalRule>) -> OrgRoutingPolicy {
        OrgRoutingPolicy {
            mode,
            conditional: rules,
            semantic: None,
        }
    }

    fn req<'a>(
        model: &'a str,
        org: Option<&'a str>,
        tags: &'a HashMap<String, String>,
    ) -> RouteRequest<'a> {
        RouteRequest {
            requested_model: model,
            org_id: org,
            team_id: None,
            project_id: None,
            virtual_key_id: None,
            tags,
            query: None,
        }
    }

    fn tagged(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn routing_mode_parse_roundtrip() {
        for m in [RoutingMode::Off, RoutingMode::Shadow, RoutingMode::Live] {
            assert_eq!(RoutingMode::parse(m.as_str()), Some(m));
        }
        assert_eq!(RoutingMode::parse("bogus"), None);
    }

    #[test]
    fn rule_label_falls_back_to_target() {
        let named = rule("legal-rule", "role", "legal", "gpt-4o");
        assert_eq!(named.label(), "legal-rule");
        let anon = ConditionalRule {
            name: None,
            when: Condition::All(vec![]),
            target_model: "qwen-max".into(),
        };
        assert_eq!(anon.label(), "qwen-max");
    }

    #[tokio::test]
    async fn live_first_match_wins_and_rewrites() {
        // 两规则均会命中 role=legal；首命中即定（第一条 target）。
        let policy = RoutingPolicy::new(
            org_policy(
                RoutingMode::Live,
                vec![
                    rule("first", "role", "legal", "gpt-4o"),
                    rule("second", "role", "legal", "claude-3"),
                ],
            ),
            HashMap::new(),
        );
        let router = ConditionalRouter::new(policy);
        let tags = tagged(&[("role", "legal")]);
        let d = router.decide(&req("gpt-3.5", None, &tags)).await;
        assert_eq!(d.effective_model, "gpt-4o", "首命中即定");
        assert_eq!(d.kind, DecisionKind::Conditional);
        assert_eq!(d.matched.as_deref(), Some("first"));
        assert_eq!(d.outcome("gpt-3.5"), "routed");
        assert!(d.shadow_would_route.is_none());
    }

    #[tokio::test]
    async fn no_match_falls_back_to_requested() {
        let policy = RoutingPolicy::new(
            org_policy(
                RoutingMode::Live,
                vec![rule("r", "role", "legal", "gpt-4o")],
            ),
            HashMap::new(),
        );
        let router = ConditionalRouter::new(policy);
        let tags = tagged(&[("role", "eng")]);
        let d = router.decide(&req("gpt-3.5", None, &tags)).await;
        assert_eq!(d.effective_model, "gpt-3.5");
        assert_eq!(d.kind, DecisionKind::Fallback);
        assert_eq!(d.fallback_reason, Some(FallbackReason::NoMatch));
    }

    #[tokio::test]
    async fn off_mode_is_disabled_fallback() {
        // D-mode-off-record：即便规则会命中，Off 也短路成 Disabled 回落。
        let policy = RoutingPolicy::new(
            org_policy(RoutingMode::Off, vec![rule("r", "role", "legal", "gpt-4o")]),
            HashMap::new(),
        );
        let router = ConditionalRouter::new(policy);
        let tags = tagged(&[("role", "legal")]);
        let d = router.decide(&req("gpt-3.5", None, &tags)).await;
        assert_eq!(d.effective_model, "gpt-3.5");
        assert_eq!(d.kind, DecisionKind::Fallback);
        assert_eq!(d.fallback_reason, Some(FallbackReason::Disabled));
        assert_eq!(
            d.to_record_string("gpt-3.5"),
            "fallback:disabled:gpt-3.5",
            "Off 须与 passthrough 区分"
        );
    }

    #[tokio::test]
    async fn shadow_records_would_route_without_rewriting() {
        let policy = RoutingPolicy::new(
            org_policy(
                RoutingMode::Shadow,
                vec![rule("r", "task", "summarize", "gpt-4o-mini")],
            ),
            HashMap::new(),
        );
        let router = ConditionalRouter::new(policy);
        let tags = tagged(&[("task", "summarize")]);
        let d = router.decide(&req("gpt-4", None, &tags)).await;
        assert_eq!(d.effective_model, "gpt-4", "shadow 不改写");
        assert_eq!(d.shadow_would_route.as_deref(), Some("gpt-4o-mini"));
        assert_eq!(d.kind, DecisionKind::Conditional);
        assert_eq!(d.outcome("gpt-4"), "shadow");
        assert_eq!(d.to_record_string("gpt-4"), "shadow:gpt-4→gpt-4o-mini");
    }

    #[tokio::test]
    async fn shadow_same_target_is_unchanged_not_reroute() {
        // target==requested：shadow 不算 reroute（would=None → outcome=unchanged）。
        let policy = RoutingPolicy::new(
            org_policy(RoutingMode::Shadow, vec![rule("r", "task", "x", "gpt-4")]),
            HashMap::new(),
        );
        let router = ConditionalRouter::new(policy);
        let tags = tagged(&[("task", "x")]);
        let d = router.decide(&req("gpt-4", None, &tags)).await;
        assert!(d.shadow_would_route.is_none());
        assert_eq!(d.outcome("gpt-4"), "unchanged");
    }

    #[tokio::test]
    async fn live_same_target_is_unchanged_noop() {
        // D-live-noop：命中但 target==requested → outcome=unchanged。
        let policy = RoutingPolicy::new(
            org_policy(RoutingMode::Live, vec![rule("r", "task", "x", "gpt-4")]),
            HashMap::new(),
        );
        let router = ConditionalRouter::new(policy);
        let tags = tagged(&[("task", "x")]);
        let d = router.decide(&req("gpt-4", None, &tags)).await;
        assert_eq!(d.effective_model, "gpt-4");
        assert_eq!(d.kind, DecisionKind::Conditional);
        assert_eq!(d.outcome("gpt-4"), "unchanged");
    }

    #[tokio::test]
    async fn per_org_override_else_default() {
        // acme 覆盖（live → gpt-4o）；其他 org 落 default（Off → Disabled）。
        let mut overrides = HashMap::new();
        overrides.insert(
            "acme".to_string(),
            org_policy(RoutingMode::Live, vec![rule("r", "task", "x", "gpt-4o")]),
        );
        let policy = RoutingPolicy::new(OrgRoutingPolicy::default(), overrides);
        let router = ConditionalRouter::new(policy);
        let tags = tagged(&[("task", "x")]);

        let acme = router.decide(&req("gpt-4", Some("acme"), &tags)).await;
        assert_eq!(acme.effective_model, "gpt-4o", "acme 用其覆盖策略");

        let other = router.decide(&req("gpt-4", Some("globex"), &tags)).await;
        assert_eq!(other.kind, DecisionKind::Fallback);
        assert_eq!(
            other.fallback_reason,
            Some(FallbackReason::Disabled),
            "未覆盖 org 落 default=Off"
        );

        // 默认策略可被显式 default 覆写（org_id=None seed 语义在 gateway build_router 验）。
        assert_eq!(OrgRoutingPolicy::default().mode, RoutingMode::Off);
    }

    #[tokio::test]
    async fn composite_and_condition_routes() {
        // $and：role=legal AND task=contract → 强模型。
        let policy = RoutingPolicy::new(
            org_policy(
                RoutingMode::Live,
                vec![ConditionalRule {
                    name: Some("legal-contract".into()),
                    when: Condition::All(vec![
                        Condition::Tag {
                            key: "role".into(),
                            op: MatchOp::Eq,
                            value: "legal".into(),
                        },
                        Condition::Tag {
                            key: "task".into(),
                            op: MatchOp::Eq,
                            value: "contract".into(),
                        },
                    ]),
                    target_model: "gpt-4o".into(),
                }],
            ),
            HashMap::new(),
        );
        let router = ConditionalRouter::new(policy);

        let both = tagged(&[("role", "legal"), ("task", "contract")]);
        assert_eq!(
            router
                .decide(&req("gpt-3.5", None, &both))
                .await
                .effective_model,
            "gpt-4o"
        );

        let partial = tagged(&[("role", "legal")]);
        assert_eq!(
            router.decide(&req("gpt-3.5", None, &partial)).await.kind,
            DecisionKind::Fallback,
            "$and 缺一不命中"
        );
    }
}
