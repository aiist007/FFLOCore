//! `reasoning` —— reasoning 跨轮回传策略（system-design §2.4 / task-list P1.4，**Critical**）。
//!
//! [`policy`] 是按目标模型名判定 keep/strip 的策略表；本模块的 [`strip_history`] 是把该决策**施加到
//! IR 历史 reasoning 节点**的出栈前变换——这是堵住 LiteLLM #27946 类「多轮回传 reasoning 致 provider
//! 失败」的核心防线。
//!
//! 接入位置（决策 A 后）：IR→TZ 降级已收进 `fflocore-kernel`，故 [`strip_history`] 在内核 `infer` 出栈
//! **之前**调用（策略表归 L1 / 本 crate，内核仅触发），见 tech-doc §1.3。
//!
//! 边界纪律：
//! - **只动历史轮 reasoning 节点**（`IrRequest.input` 中的 `IrInputItem::Reasoning`）。当前轮新产生的
//!   reasoning 在响应侧、不在请求 input，天然不受影响；请求参数（`reasoning_effort` / `thinking` 等，
//!   归 `extensions`/`sampling`）一律不碰。
//! - **开关默认关 = 字节级回退**：`enabled=false` 时本函数为 no-op，IR 原样，零行为变更（canary 灰度开启）。

pub mod policy;

pub use policy::{
    StripDecision, ThinkingStrict, resolve_strip, thinking_strict_for, thinking_strict_upstream,
};

use crate::ir::{IrInputItem, IrReasoningNode, IrRequest, ORIGIN_ANY, Role};
use fflocore_types::ProviderId;

/// 按策略表剥离 / 保留 `ir` 中**历史轮** reasoning 节点（出栈前变换）。
///
/// - `enabled=false`：no-op，返回 `None`（**默认关 = 字节级回退**）。
/// - `enabled=true`：按 `ir.model_hint`（目标模型名）查 [`resolve_strip`] 得一个决策，施加到 input 里
///   所有 reasoning 节点；返回 `Some(决策)`（供上层 trace / 审计）。`model_hint` 缺失 → 默认 `StripAll`。
pub fn strip_history(ir: &mut IrRequest, enabled: bool) -> Option<StripDecision> {
    strip_history_with_override(ir, enabled, None)
}

/// [`strip_history`] 的 discovery 驱动变体（A2）：`pre_resolved=Some(d)` 跳过名字模式表直接施加 `d`。
///
/// 用于 gateway 已从 discovery 层解析出决策时：名字模式表降级为兜底而非主路；
/// `pre_resolved=None` 时行为与 [`strip_history`] 逐字节一致（零行为变更）。
pub fn strip_history_with_override(
    ir: &mut IrRequest,
    enabled: bool,
    pre_resolved: Option<StripDecision>,
) -> Option<StripDecision> {
    if !enabled {
        return None;
    }
    let decision = pre_resolved.unwrap_or_else(|| match ir.model_hint.as_deref() {
        Some(model) => resolve_strip(model),
        None => StripDecision::StripAll, // 无目标模型名 → 不冒险回传
    });
    for item in &mut ir.input {
        if let IrInputItem::Reasoning(node) = item {
            apply(decision, node);
        }
    }
    Some(decision)
}

/// 把决策施加到单个历史 reasoning 节点。
fn apply(decision: StripDecision, node: &mut IrReasoningNode) {
    match decision {
        StripDecision::Keep => {}
        StripDecision::KeepWithSignature => {
            // Anthropic：回传须带原 signature，缺失则按安全态全剥。
            if node.signature.is_none() {
                strip_all(node);
            }
        }
        StripDecision::StripText => {
            // 剥明文、留占位（保留 encrypted/signature 供审计）。
            node.text = None;
            node.redacted = true;
        }
        StripDecision::StripAll => strip_all(node),
    }
}

/// 全剥离：清空全部 reasoning 载体并标记 redacted（出栈时由内核 downgrade 跳过、不回传任何 Thought）。
fn strip_all(node: &mut IrReasoningNode) {
    node.text = None;
    node.encrypted = None;
    node.signature = None;
    node.redacted = true;
}

/// 缺口⑤归一化（在 [`strip_history`] **之后**调用——剥离后再补，保证最终态不裸）：对
/// [`policy::thinking_strict_upstream`] 命中的目标，在每个**相邻 assistant 段**内首个
/// `ToolCall` 前若无任何会出栈的 `Reasoning`，插入占位 thinking。
///
/// 「相邻 assistant 段」与内核 downgrade 的合并规则对齐：`Message{Assistant}` / `ToolCall` /
/// `Reasoning` 连续即同段（合并为同一条 assistant 消息）；User/System/Tool 消息与 `ToolResult` 断段。
/// 触发场景：CC `/compact` 裁剪历史、跨后端 replay、上游 thinking 模式默认开（DeepSeek v4）。
///
/// 补占位的范围是**全历史每个 assistant 段**，而上游实际只校验「最后一条 user 消息之后那一段」
/// （[`policy::thinking_strict_upstream`] 文档里的探针矩阵）——刻意取超集：与原生 anthropic 路同一套
/// 段扫描、无第二套分支，且超集形态已实测被接受（历史段多带 `reasoning_content` → 200）。
///
/// **chat 族（`reasoning_content` 载体）额外做一步 origin 归一**：OpenAI chat 线入栈的历史 reasoning
/// 无 origin 信息、恒标 `unknown`（convert/openai_chat.rs），而 TZ 模型层按 `provider_type` 过滤
/// Thought——`unknown` 不匹配任何真实 provider ⇒ **客户端明明逐轮回传了 CoT，出栈时被丢净**，上游照旧
/// 400。故把段内可出栈的历史 reasoning 改标 [`ORIGIN_ANY`]（出栈 `provider_type=None` = 所有 provider
/// 通用）。此步只对命中的 thinking-strict 目标做，其余模型零行为变更（外来 reasoning 仍默认丢弃）。
/// `upstream_model` = 网关按活配置给出的「别名 → 上游真名」（别名 == 上游时 `None`）：路由后名字判不出
/// 家族时据此兜底，见 [`policy::thinking_strict_for`]。日志与判据分离——warn 打的始终是**路由后模型名**。
pub fn ensure_tool_call_thinking(
    ir: &mut IrRequest,
    routed_model: &str,
    upstream_model: Option<&str>,
) {
    let Some(family) = policy::thinking_strict_for(routed_model, upstream_model) else {
        return;
    };
    if family == ThinkingStrict::Chat {
        for item in &mut ir.input {
            if let IrInputItem::Reasoning(node) = item
                && carries_reasoning(node, family)
            {
                node.origin_provider = ProviderId(ORIGIN_ANY.to_string());
            }
        }
    }
    let mut run_has_thinking = false;
    let mut inserts: Vec<usize> = Vec::new();
    for (i, item) in ir.input.iter().enumerate() {
        match item {
            // redacted 节点 downgrade 不出栈，不能算「段内已有 thinking」。
            IrInputItem::Reasoning(node) => {
                if carries_reasoning(node, family) {
                    run_has_thinking = true;
                }
            }
            IrInputItem::Message { role, .. } => {
                if !matches!(role, Role::Assistant) {
                    run_has_thinking = false;
                }
            }
            IrInputItem::ToolCall { .. } => {
                if !run_has_thinking {
                    inserts.push(i);
                    run_has_thinking = true; // 同段一块占位即满足结构性要求
                }
            }
            IrInputItem::ToolResult { .. } => run_has_thinking = false,
        }
    }
    for &i in inserts.iter().rev() {
        tracing::warn!(
            model = routed_model,
            index = i,
            "thinking-strict 上游：裸 tool_use 历史前注入占位 thinking（缺口⑤归一化，lossy=downgraded）"
        );
        ir.input
            .insert(i, IrInputItem::Reasoning(placeholder_thinking(family)));
    }
}

/// 该节点出栈后是否真的**给上游带上一段 reasoning**（= 能否满足上游的「必须回传」检查）。
///
/// 两族判据不同：原生 anthropic 路是结构性检查，出栈一个 thinking 块即可（text 或 signature 任一，
/// 见 downgrade 线宽注释）；chat 路的载体是 assistant `reasoning_content`，TZ 只用 `Thought.text`
/// 拼该字段——无 text 的节点（纯加密 / 纯签名）出栈后什么都不带，不能算数。
/// 两族共同前提：被策略表剥离（`redacted`）的节点 downgrade 不出栈。
fn carries_reasoning(node: &IrReasoningNode, family: ThinkingStrict) -> bool {
    !node.redacted
        && match family {
            ThinkingStrict::NativeAnthropic => true,
            ThinkingStrict::Chat => node.text.is_some(),
        }
}

/// 占位 thinking 节点：文本占位、无签名（实测上游只做结构性检查）。
///
/// `origin_provider` 按目标族置：TZ 按 `provider_type` 匹配决定 Thought 是否出栈——
/// 原生 anthropic 路标 `anthropic`（协议族即 provider type，kernel `lower_reasoning` 注释有此承重）；
/// chat 路的链上 provider type 各异（openai / deepseek / …，且可跨 provider failover），
/// 故标 [`ORIGIN_ANY`] → 出栈 `provider_type=None`，对链上任何 provider 都不被过滤。
fn placeholder_thinking(family: ThinkingStrict) -> IrReasoningNode {
    let origin = match family {
        ThinkingStrict::NativeAnthropic => "anthropic",
        ThinkingStrict::Chat => ORIGIN_ANY,
    };
    IrReasoningNode {
        text: Some("(earlier reasoning not retained)".to_string()),
        encrypted: None,
        signature: None,
        origin_provider: ProviderId(origin.to_string()),
        redacted: false,
    }
}

#[cfg(test)]
mod tests {
    //! #27946 多轮回归（task-list P1.4 RED 先行）：构造「历史 reasoning + 当轮 user」的多轮 IR，
    //! 按目标模型断言 keep / strip 两侧行为，并锁死 **默认关 = 字节级回退**。
    use super::*;
    use crate::ir::{IrContentPart, Role};
    use fflocore_types::ProviderId;

    /// 多轮 IR：assistant 历史 reasoning（明文 + 可选 encrypted/signature）+ 当轮 user 问题。
    fn multi_turn(model: &str, node: IrReasoningNode) -> IrRequest {
        IrRequest {
            model_hint: Some(model.to_string()),
            input: vec![
                IrInputItem::Reasoning(node),
                IrInputItem::Message {
                    role: Role::User,
                    content: vec![IrContentPart::Text {
                        text: "继续".into(),
                    }],
                },
            ],
            ..Default::default()
        }
    }

    fn plaintext_reasoning(origin: &str) -> IrReasoningNode {
        IrReasoningNode {
            text: Some("上一轮的思维链…".into()),
            encrypted: None,
            signature: None,
            origin_provider: ProviderId(origin.into()),
            redacted: false,
        }
    }

    fn reasoning_node(ir: &IrRequest) -> &IrReasoningNode {
        match &ir.input[0] {
            IrInputItem::Reasoning(n) => n,
            other => panic!("input[0] 应为 Reasoning，得到 {other:?}"),
        }
    }

    // ───────────────── strip 侧（#27946 必修）─────────────────

    #[test]
    fn deepseek_r1_strips_text_history() {
        // R1 多轮回传历史明文 reasoning 触发 #27946 → 必须 StripText。
        let mut ir = multi_turn("deepseek-reasoner", plaintext_reasoning("deepseek"));
        let decision = strip_history(&mut ir, true);
        assert_eq!(decision, Some(StripDecision::StripText));
        let n = reasoning_node(&ir);
        assert!(n.text.is_none(), "R1 历史明文 reasoning 须被剥离");
        assert!(n.redacted, "剥离后标记 redacted（出栈跳过、字节级不回传）");
    }

    #[test]
    fn openai_o_series_strips_all_including_encrypted() {
        // o 系列加密 reasoning 不可回传 → StripAll（连 encrypted 一并剥）。
        let mut node = plaintext_reasoning("openai");
        node.encrypted = Some("ENC-BLOB".into());
        let mut ir = multi_turn("o3", node);
        let decision = strip_history(&mut ir, true);
        assert_eq!(decision, Some(StripDecision::StripAll));
        let n = reasoning_node(&ir);
        assert!(n.text.is_none() && n.encrypted.is_none(), "明文+加密全剥");
        assert!(n.redacted);
    }

    // ───────────────── keep 侧（不可误剥）─────────────────

    #[test]
    fn deepseek_thinking_suffix_keeps_history() {
        // DeepSeek thinking（-max 后缀轨）期望多轮携带 reasoning_content → Keep，节点原样。
        let original = plaintext_reasoning("deepseek");
        let mut ir = multi_turn("deepseek-v4-thinking-max", original.clone());
        let decision = strip_history(&mut ir, true);
        assert_eq!(decision, Some(StripDecision::Keep));
        assert_eq!(
            reasoning_node(&ir),
            &original,
            "keep 侧历史 reasoning 须原样回传"
        );
    }

    #[test]
    fn doubao_thinking_substring_keeps_history() {
        // 豆包 thinking（名字内含 thinking 子串轨）→ Keep。
        let original = plaintext_reasoning("volcengine");
        let mut ir = multi_turn("doubao-1.5-thinking-pro", original.clone());
        let decision = strip_history(&mut ir, true);
        assert_eq!(decision, Some(StripDecision::Keep));
        assert_eq!(reasoning_node(&ir), &original, "豆包 thinking 不可误剥");
    }

    // ───────────────── Anthropic 条件 keep ─────────────────

    #[test]
    fn anthropic_keeps_only_with_signature() {
        // 带 signature：保留回传。
        let mut signed = plaintext_reasoning("anthropic");
        signed.signature = Some("SIG".into());
        let mut ir = multi_turn("claude-opus-4-1", signed);
        assert_eq!(
            strip_history(&mut ir, true),
            Some(StripDecision::KeepWithSignature)
        );
        let n = reasoning_node(&ir);
        assert_eq!(n.signature.as_deref(), Some("SIG"), "带签名应保留");
        assert!(n.text.is_some() && !n.redacted, "带签名不剥明文");

        // 无 signature：按安全态全剥（Anthropic 拒收无签名 thinking 回传）。
        let mut ir2 = multi_turn("claude-opus-4-1", plaintext_reasoning("anthropic"));
        assert_eq!(
            strip_history(&mut ir2, true),
            Some(StripDecision::KeepWithSignature)
        );
        let n2 = reasoning_node(&ir2);
        assert!(n2.text.is_none() && n2.redacted, "无签名须剥离");
    }

    // ───────────────── 默认关 = 字节级回退（验收硬指标）─────────────────

    #[test]
    fn disabled_is_byte_level_passthrough_even_for_strip_side() {
        // 开关关：即便目标是 strip 侧（R1），IR 也原样不动 —— 零行为变更（legacy 字节回退）。
        let original_ir = multi_turn("deepseek-reasoner", plaintext_reasoning("deepseek"));
        let mut ir = original_ir.clone();
        let decision = strip_history(&mut ir, false);
        assert_eq!(decision, None, "关 → no-op");
        assert_eq!(ir, original_ir, "关 → IR 逐字段不变（字节级回退）");
    }

    #[test]
    fn unknown_model_defaults_to_strip_all_when_enabled() {
        // 未知模型 + 开 → 默认安全态 StripAll（不冒险回传）。
        let mut ir = multi_turn("some-unknown-model", plaintext_reasoning("mystery"));
        assert_eq!(strip_history(&mut ir, true), Some(StripDecision::StripAll));
        assert!(reasoning_node(&ir).redacted);
    }

    #[test]
    fn missing_model_hint_defaults_to_strip_all() {
        // 无 model_hint + 开 → 默认 StripAll。
        let mut ir = multi_turn("x", plaintext_reasoning("mystery"));
        ir.model_hint = None;
        assert_eq!(strip_history(&mut ir, true), Some(StripDecision::StripAll));
        assert!(reasoning_node(&ir).redacted);
    }

    // ───────────────── A2：discovery 驱动的 pre_resolved 决策 ─────────────────

    #[test]
    fn pre_resolved_decision_bypasses_name_table() {
        // glm-zero：名字模式表落默认 StripAll；pre_resolved=Keep（来自 overrides.toml）→ 全保留。
        let mut ir = multi_turn("glm-zero", plaintext_reasoning("zhipu"));
        let decision = strip_history_with_override(&mut ir, true, Some(StripDecision::Keep));
        assert_eq!(decision, Some(StripDecision::Keep));
        let n = reasoning_node(&ir);
        assert!(
            n.text.is_some(),
            "pre_resolved=Keep → 历史明文 reasoning 保留"
        );
        assert!(!n.redacted);
    }

    #[test]
    fn pre_resolved_none_identical_to_legacy() {
        // pre_resolved=None → 与 strip_history 逐字节一致（名字模式表回退，零行为变更）。
        let mut a = multi_turn("deepseek-reasoner", plaintext_reasoning("deepseek"));
        let mut b = a.clone();
        let da = strip_history(&mut a, true);
        let db = strip_history_with_override(&mut b, true, None);
        assert_eq!(da, db);
        assert_eq!(a, b, "None 回退路径与 legacy 结果须逐字节一致");
    }

    #[test]
    fn pre_resolved_ignored_when_disabled() {
        // 开关关 → pre_resolved 也不生效（默认关 = 字节级回退优先级最高）。
        let mut ir = multi_turn("glm-zero", plaintext_reasoning("zhipu"));
        let before = ir.clone();
        let decision = strip_history_with_override(&mut ir, false, Some(StripDecision::StripAll));
        assert_eq!(decision, None);
        assert_eq!(ir, before, "enabled=false 时 IR 原样");
    }
}

#[cfg(test)]
mod ensure_tests {
    //! 缺口⑤归一化：thinking-strict 上游（deepseek `#anthropic` 原生路 / DeepSeek V4 chat 路）
    //! 裸 tool_use 历史补占位 thinking；chat 路另验 origin 归一（否则 TZ 按 provider 过滤丢净）。
    use super::*;
    use crate::ir::IrContentPart;

    fn ir_with(input: Vec<IrInputItem>) -> IrRequest {
        IrRequest {
            input,
            ..Default::default()
        }
    }
    fn user_msg() -> IrInputItem {
        IrInputItem::Message {
            role: Role::User,
            content: vec![IrContentPart::Text { text: "hi".into() }],
        }
    }
    fn tool_call(id: &str) -> IrInputItem {
        IrInputItem::ToolCall {
            id: id.into(),
            name: "t".into(),
            arguments: serde_json::json!({}),
        }
    }
    fn tool_result(id: &str) -> IrInputItem {
        IrInputItem::ToolResult {
            call_id: id.into(),
            content: vec![IrContentPart::Text { text: "ok".into() }],
        }
    }
    fn thinking() -> IrInputItem {
        IrInputItem::Reasoning(IrReasoningNode {
            text: Some("t".into()),
            encrypted: None,
            signature: None,
            origin_provider: ProviderId("anthropic".into()),
            redacted: false,
        })
    }

    #[test]
    fn bare_tool_call_gets_placeholder_for_deepseek_native() {
        let mut ir = ir_with(vec![user_msg(), tool_call("c1"), tool_result("c1")]);
        ensure_tool_call_thinking(&mut ir, "deepseek-v4-flash#anthropic", None);
        assert_eq!(ir.input.len(), 4, "插入一块占位");
        assert!(
            matches!(&ir.input[1], IrInputItem::Reasoning(n) if !n.redacted && n.text.is_some()),
            "占位 thinking 在裸 tool_call 前"
        );
        assert!(matches!(&ir.input[2], IrInputItem::ToolCall { .. }));
    }

    #[test]
    fn existing_thinking_means_noop() {
        let mut ir = ir_with(vec![user_msg(), thinking(), tool_call("c1")]);
        let before = ir.clone();
        ensure_tool_call_thinking(&mut ir, "deepseek-v4-pro#anthropic", None);
        assert_eq!(ir, before, "段内已有 thinking → 不动");
    }

    #[test]
    fn redacted_thinking_does_not_count() {
        // strip_history 剥过的节点 downgrade 不出栈 → 不能当作「已有 thinking」。
        let node = IrReasoningNode {
            text: None,
            encrypted: None,
            signature: None,
            origin_provider: ProviderId("anthropic".into()),
            redacted: true,
        };
        let mut ir = ir_with(vec![
            user_msg(),
            IrInputItem::Reasoning(node),
            tool_call("c1"),
        ]);
        ensure_tool_call_thinking(&mut ir, "deepseek-v4-flash#anthropic", None);
        assert_eq!(ir.input.len(), 4, "redacted 不算数 → 仍补占位");
    }

    #[test]
    fn non_matching_targets_are_noop() {
        for model in [
            "deepseek-reasoner",
            "deepseek-chat",
            "mimo-v2.5-pro#anthropic",
            "MiniMax-M3",
        ] {
            let mut ir = ir_with(vec![user_msg(), tool_call("c1")]);
            let before = ir.clone();
            ensure_tool_call_thinking(&mut ir, model, None);
            assert_eq!(
                ir, before,
                "{model} 不命中策略（R1 反向范式 / 非 thinking / 非 deepseek 零行为变更）"
            );
        }
    }

    // ───────────────── chat 族（DeepSeek V4 官方端点，2026-08-23 实测）─────────────────

    /// 客户端逐轮回传的 `reasoning_content` 入栈标 `unknown`；chat 族须改标 `ORIGIN_ANY`，
    /// 否则 TZ 模型层按 provider 过滤把它丢净 → 上游 400「reasoning_content must be passed back」。
    #[test]
    fn chat_family_rescopes_origin_less_history() {
        let echoed = IrInputItem::Reasoning(IrReasoningNode {
            text: Some("上一轮思维链…".into()),
            encrypted: None,
            signature: None,
            origin_provider: ProviderId("unknown".into()),
            redacted: false,
        });
        let mut ir = ir_with(vec![user_msg(), echoed, tool_call("c1"), tool_result("c1")]);
        ensure_tool_call_thinking(&mut ir, "deepseek-v4-flash", None);
        assert_eq!(ir.input.len(), 4, "段内已有可出栈 reasoning → 不补占位");
        match &ir.input[1] {
            IrInputItem::Reasoning(n) => {
                assert_eq!(
                    n.origin_provider,
                    ProviderId(ORIGIN_ANY.into()),
                    "origin 须归一为 ORIGIN_ANY（出栈 provider_type=None）"
                );
                assert_eq!(n.text.as_deref(), Some("上一轮思维链…"), "明文原样保留");
            }
            other => panic!("input[1] 应为 Reasoning，得到 {other:?}"),
        }
    }

    /// 客户端没回传（/compact 裁剪、或该轮由链上别的 provider 产出）→ 补占位，且占位同样不限 provider。
    #[test]
    fn chat_family_placeholder_is_provider_agnostic() {
        let mut ir = ir_with(vec![user_msg(), tool_call("c1"), tool_result("c1")]);
        ensure_tool_call_thinking(&mut ir, "deepseek-v4-flash", None);
        assert_eq!(ir.input.len(), 4, "插入一块占位");
        match &ir.input[1] {
            IrInputItem::Reasoning(n) => {
                assert_eq!(n.origin_provider, ProviderId(ORIGIN_ANY.into()));
                assert!(n.text.is_some() && !n.redacted);
            }
            other => panic!("input[1] 应为占位 Reasoning，得到 {other:?}"),
        }
    }

    /// chat 路载体是 `reasoning_content`（TZ 只用 `Thought.text` 拼）——无 text 的节点出栈后什么都不带，
    /// 不能算「段内已有 reasoning」，须照补占位（原生 anthropic 路则结构性成立，见 downgrade 线宽注释）。
    #[test]
    fn chat_family_textless_node_does_not_count() {
        let signed_only = IrInputItem::Reasoning(IrReasoningNode {
            text: None,
            encrypted: None,
            signature: Some("SIG".into()),
            origin_provider: ProviderId("anthropic".into()),
            redacted: false,
        });
        let mut ir = ir_with(vec![user_msg(), signed_only, tool_call("c1")]);
        ensure_tool_call_thinking(&mut ir, "deepseek-v4-flash", None);
        assert_eq!(ir.input.len(), 4, "无 text 的节点不算数 → 仍补占位");
        assert!(matches!(&ir.input[2], IrInputItem::Reasoning(n) if n.text.is_some()));
    }

    /// 被策略表剥离（redacted）的节点不参与归一：既不改 origin，也不算「已有 reasoning」。
    #[test]
    fn chat_family_leaves_redacted_nodes_alone() {
        let stripped = IrInputItem::Reasoning(IrReasoningNode {
            text: None,
            encrypted: None,
            signature: None,
            origin_provider: ProviderId("unknown".into()),
            redacted: true,
        });
        let mut ir = ir_with(vec![user_msg(), stripped, tool_call("c1")]);
        ensure_tool_call_thinking(&mut ir, "deepseek-v4-flash", None);
        assert_eq!(ir.input.len(), 4, "redacted 不算数 → 仍补占位");
        assert!(
            matches!(&ir.input[1], IrInputItem::Reasoning(n)
                if n.redacted && n.origin_provider == ProviderId("unknown".into())),
            "redacted 节点原样不动"
        );
    }

    #[test]
    fn run_resets_across_tool_result() {
        // [thinking, tool_call] 同段已满足；tool_result 断段后第二个裸 tool_call 须补。
        let mut ir = ir_with(vec![
            user_msg(),
            thinking(),
            tool_call("c1"),
            tool_result("c1"),
            tool_call("c2"),
        ]);
        ensure_tool_call_thinking(&mut ir, "deepseek-v4-flash#anthropic", None);
        assert_eq!(ir.input.len(), 6);
        assert!(
            matches!(&ir.input[4], IrInputItem::Reasoning(_)),
            "断段后第二个裸 tool_call 前补占位"
        );
    }
}
