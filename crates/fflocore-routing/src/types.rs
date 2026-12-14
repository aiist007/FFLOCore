//! 路由中立类型：请求上下文 + 决策结果 + 有界标签枚举 + query 抽取。
//!
//! 全 kernel-free：不依赖 `tensorzero*`；只读中立 `fflocore_ir::IrRequest`、产中立决策。

use std::collections::HashMap;

use fflocore_ir::{IrContentPart, IrInputItem, IrRequest, Role};

/// 路由请求上下文（借用，不持有热路径大对象）。维度全是中立基元 + tags。
///
/// 维度来源（gateway 接缝填）：`requested_model`=入口 model；租户四元=鉴权注入的 `TenantContext`；
/// `tags`=既有归因标签（岗位/任务/数据等级/延迟 SLA 由调用方打入）；`query`=脱敏后最近 user 文本
/// （guardrail.pre 之后抽，见 [`extract_query`]；无文本/多模态 → None → 语义路由 no-op 回落）。
pub struct RouteRequest<'a> {
    /// 客户端请求的入口 model（基线 / 回落锚 / shadow 下的 effective）。
    pub requested_model: &'a str,
    /// 租户维（条件路由：选 per-tenant 策略 + 条件匹配）。passthrough/未鉴权=None。
    pub org_id: Option<&'a str>,
    pub team_id: Option<&'a str>,
    pub project_id: Option<&'a str>,
    pub virtual_key_id: Option<&'a str>,
    /// 归因/路由标签（条件路由按 tag 匹配 role/task/data_class/latency_sla 等）。
    pub tags: &'a HashMap<String, String>,
    /// 语义路由用：脱敏后的最近一条 user 文本（无则 None）。
    pub query: Option<&'a str>,
}

/// 决策类型（有界标签，供 metric `kind`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionKind {
    /// 未路由（router=None 的显式等价物 / 配置 off）。
    Passthrough,
    /// 声明式条件路由命中（L3.1）。
    Conditional,
    /// 语义降本路由命中（L3.2）。
    Semantic,
    /// 保守回落到入口 model（无匹配 / 低于阈 / 运行期失败，D4）。
    Fallback,
}

impl DecisionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            DecisionKind::Passthrough => "passthrough",
            DecisionKind::Conditional => "conditional",
            DecisionKind::Semantic => "semantic",
            DecisionKind::Fallback => "fallback",
        }
    }
}

/// 成本档（RouteLLM 概念，供 ROI 观测：reroute from→to tier；有界标签）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CostTier {
    Cheap,
    Strong,
    Unknown,
}

impl CostTier {
    pub fn as_str(self) -> &'static str {
        match self {
            CostTier::Cheap => "cheap",
            CostTier::Strong => "strong",
            CostTier::Unknown => "unknown",
        }
    }

    /// 解析配置串（gateway `build_composite_router` fail-fast 用）；未知 → None。
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "cheap" => Some(CostTier::Cheap),
            "strong" => Some(CostTier::Strong),
            "unknown" => Some(CostTier::Unknown),
            _ => None,
        }
    }
}

/// 回落原因（有界标签，供 metric `reason`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackReason {
    /// 条件路由无规则命中。
    NoMatch,
    /// 语义余弦低于阈值。
    BelowThreshold,
    /// 无 query 文本（多模态/空）。
    NoQuery,
    /// embedder 超时/HTTP 错/向量空/反序列化失败（D4：不冒泡）。
    EmbedError,
    /// 该 org 策略 mode=off。
    Disabled,
    /// F13（审计 R12 余项）：改写目标不在该 vkey 的 allowed_models 白名单（gateway 路由后复检）。
    WhitelistDenied,
    /// 改写目标（在**有预算**的 org 下）不可计价：无价 / 跨币种目标会让成本 cost=NULL 逃逸预算 SUM——gateway
    /// 改写后复检回落到入口模型（已过 preadmit F10 可计价闸），补上「preadmit 用入口判闸、实发用 effective」的洞。
    TargetUnpriceable,
}

impl FallbackReason {
    pub fn as_str(self) -> &'static str {
        match self {
            FallbackReason::NoMatch => "no_match",
            FallbackReason::BelowThreshold => "below_threshold",
            FallbackReason::NoQuery => "no_query",
            FallbackReason::EmbedError => "embed_error",
            FallbackReason::Disabled => "disabled",
            FallbackReason::WhitelistDenied => "whitelist_denied",
            FallbackReason::TargetUnpriceable => "target_unpriceable",
        }
    }
}

/// 路由判定。`Router::decide` 永不返 Err（D4）——失败由实现内部回落、置 `kind=Fallback`。
///
/// `effective_model` = 实际送 kernel 的 model（shadow/回落=requested；live 命中=选中）。
/// `shadow_would_route` = shadow 模式下「本会路由到」的 model（Some 仅当 shadow 且与 requested 不同）。
#[derive(Debug, Clone, PartialEq)]
pub struct RouteDecision {
    pub effective_model: String,
    pub shadow_would_route: Option<String>,
    pub kind: DecisionKind,
    /// 语义路由的余弦置信度（条件/passthrough/fallback = None）。
    pub confidence: Option<f32>,
    /// 命中的规则/类别名（可观测；config 定义、基数有界）。
    pub matched: Option<String>,
    /// cost tier 迁移（ROI：from→to）。
    pub tier_shift: Option<(CostTier, CostTier)>,
    /// 回落原因（仅 kind=Fallback 时 Some；供 metric）。
    pub fallback_reason: Option<FallbackReason>,
}

impl RouteDecision {
    /// 恒等路由：effective=入口 model、kind=Passthrough，其余空。
    pub fn passthrough(model: &str) -> Self {
        Self {
            effective_model: model.to_string(),
            shadow_would_route: None,
            kind: DecisionKind::Passthrough,
            confidence: None,
            matched: None,
            tier_shift: None,
            fallback_reason: None,
        }
    }

    /// 保守回落：effective=入口 model、kind=Fallback、记原因（D4）。
    pub fn fallback(model: &str, reason: FallbackReason) -> Self {
        Self {
            effective_model: model.to_string(),
            shadow_would_route: None,
            kind: DecisionKind::Fallback,
            confidence: None,
            matched: None,
            tier_shift: None,
            fallback_reason: Some(reason),
        }
    }

    /// outcome 标签（接缝据 requested/effective/shadow 计算；有界 `routed|unchanged|shadow`）。
    pub fn outcome(&self, requested: &str) -> &'static str {
        if self.shadow_would_route.is_some() {
            "shadow"
        } else if self.effective_model == requested {
            "unchanged"
        } else {
            "routed"
        }
    }

    /// 留存 `route_decision` 串：
    /// - shadow → `shadow:<requested>→<would>`；
    /// - **回落**（kind=Fallback，effective==requested）→ `fallback:<reason>:<model>`——**与 passthrough 区分**
    ///   （codex review P2：否则 ClickHouse 里「路由跑了但回落」与「未配路由」无法区分，丢失 ops 最需诊断的事件）；
    /// - 未改写（passthrough/unchanged，effective==requested）→ `<effective>`（向后兼容现状「route_decision==入口 model」）；
    /// - 改写 → `<kind>:<requested>→<effective>`。
    pub fn to_record_string(&self, requested: &str) -> String {
        if let Some(would) = &self.shadow_would_route {
            format!("shadow:{requested}→{would}")
        } else if self.kind == DecisionKind::Fallback {
            // 回落须可诊断（D4 / F8.2）：带 reason，绝不退化成裸 model 与 passthrough 混淆。
            match self.fallback_reason {
                Some(r) => format!("fallback:{}:{}", r.as_str(), self.effective_model),
                None => format!("fallback:{}", self.effective_model),
            }
        } else if self.effective_model == requested {
            self.effective_model.clone()
        } else {
            format!(
                "{}:{}→{}",
                self.kind.as_str(),
                requested,
                self.effective_model
            )
        }
    }
}

/// 抽取语义路由用的 query 文本：**最近一条 `user` 消息**的全部 `Text` 分片（空格拼接）。
///
/// guardrail.pre 已脱敏 `ir`，故抽到的是脱敏后文本（合规：路由不基于原始 PII）。
/// 无 user 消息 / 仅多模态（无 Text）→ None（语义路由据此 no-op 回落，见 `FallbackReason::NoQuery`）。
pub fn extract_query(ir: &IrRequest) -> Option<String> {
    for item in ir.input.iter().rev() {
        if let IrInputItem::Message {
            role: Role::User,
            content,
        } = item
        {
            let text: String = content
                .iter()
                .filter_map(|p| match p {
                    IrContentPart::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(" ");
            let trimmed = text.trim();
            return (!trimmed.is_empty()).then(|| trimmed.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user_msg(text: &str) -> IrInputItem {
        IrInputItem::Message {
            role: Role::User,
            content: vec![IrContentPart::Text { text: text.into() }],
        }
    }

    #[test]
    fn decision_kind_labels_are_stable() {
        assert_eq!(DecisionKind::Passthrough.as_str(), "passthrough");
        assert_eq!(DecisionKind::Conditional.as_str(), "conditional");
        assert_eq!(DecisionKind::Semantic.as_str(), "semantic");
        assert_eq!(DecisionKind::Fallback.as_str(), "fallback");
        assert_eq!(CostTier::Cheap.as_str(), "cheap");
        assert_eq!(FallbackReason::EmbedError.as_str(), "embed_error");
        // CostTier::parse 往返（gateway fail-fast 用）。
        for t in [CostTier::Cheap, CostTier::Strong, CostTier::Unknown] {
            assert_eq!(CostTier::parse(t.as_str()), Some(t));
        }
        assert_eq!(CostTier::parse("bogus"), None);
    }

    #[test]
    fn passthrough_is_identity() {
        let d = RouteDecision::passthrough("gpt-4");
        assert_eq!(d.effective_model, "gpt-4");
        assert_eq!(d.kind, DecisionKind::Passthrough);
        assert!(d.shadow_would_route.is_none());
        assert_eq!(d.outcome("gpt-4"), "unchanged");
    }

    #[test]
    fn fallback_records_reason_and_keeps_requested() {
        let d = RouteDecision::fallback("gpt-4", FallbackReason::BelowThreshold);
        assert_eq!(d.effective_model, "gpt-4");
        assert_eq!(d.kind, DecisionKind::Fallback);
        assert_eq!(d.fallback_reason, Some(FallbackReason::BelowThreshold));
        assert_eq!(d.outcome("gpt-4"), "unchanged");
    }

    #[test]
    fn to_record_string_distinguishes_states() {
        // 未改写（passthrough）→ 入口 model（向后兼容）。
        let pass = RouteDecision::passthrough("gpt-4");
        assert_eq!(pass.to_record_string("gpt-4"), "gpt-4");

        // 改写（live reroute）→ kind:from→to。
        let mut reroute = RouteDecision::passthrough("gpt-4o-mini");
        reroute.kind = DecisionKind::Conditional;
        assert_eq!(
            reroute.to_record_string("gpt-4"),
            "conditional:gpt-4→gpt-4o-mini"
        );

        // shadow → shadow:from→would。
        let mut shadow = RouteDecision::passthrough("gpt-4");
        shadow.kind = DecisionKind::Semantic;
        shadow.shadow_would_route = Some("gpt-4o-mini".to_string());
        assert_eq!(shadow.to_record_string("gpt-4"), "shadow:gpt-4→gpt-4o-mini");
        assert_eq!(shadow.outcome("gpt-4"), "shadow");

        // 回落（codex P2）：effective==requested 但 kind=Fallback → 带 reason、**与 passthrough 区分**。
        let fb = RouteDecision::fallback("gpt-4", FallbackReason::EmbedError);
        assert_eq!(fb.to_record_string("gpt-4"), "fallback:embed_error:gpt-4");
        assert_ne!(
            fb.to_record_string("gpt-4"),
            pass.to_record_string("gpt-4"),
            "回落在留存里绝不能与 passthrough 同形（否则 ops 无法诊断）"
        );
    }

    #[test]
    fn extract_query_takes_latest_user_text() {
        let ir = IrRequest {
            input: vec![
                user_msg("first question"),
                IrInputItem::Message {
                    role: Role::Assistant,
                    content: vec![IrContentPart::Text {
                        text: "an answer".into(),
                    }],
                },
                user_msg("latest question"),
            ],
            ..Default::default()
        };
        assert_eq!(extract_query(&ir).as_deref(), Some("latest question"));
    }

    #[test]
    fn extract_query_none_when_no_user_text() {
        let ir = IrRequest {
            input: vec![IrInputItem::Message {
                role: Role::Assistant,
                content: vec![IrContentPart::Text {
                    text: "system only".into(),
                }],
            }],
            ..Default::default()
        };
        assert_eq!(extract_query(&ir), None);

        // 空 input → None。
        let empty = IrRequest::default();
        assert_eq!(extract_query(&empty), None);
    }
}
