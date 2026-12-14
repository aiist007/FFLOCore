//! `reasoning::policy` —— per-provider reasoning 跨轮回传策略表（system-design §2.4 / task-list P1.4）。
//!
//! ⚠️ 全 P1 唯一 **Critical** 风险点：多轮对话里把上一轮 reasoning **错误地**回传给下一轮，某些
//! provider 会报错 / 行为异常（LiteLLM #27946 类）。本表按**目标模型名**决定历史轮 reasoning 的
//! keep（回传）/ strip（剥离）。
//!
//! 设计要点：
//! - **按目标模型名判定**：#27946 的失败方是「接收回传的目标 provider」，故 keep/strip 由本轮路由到的
//!   目标模型决定（取自 `IrRequest.model_hint`），而非 reasoning 的来源 provider。多轮通常同模型，二者一致；
//!   跨模型时以目标为准（目标不收外来 reasoning 即 strip）。
//! - **模型名双轨**（task-list P1.4，大小写不敏感、用原始 model name），两轨须同时覆盖：
//!   DeepSeek thinking = `-max` / `-none` **后缀**轨；doubao thinking = 名字内含子串 `thinking`（**非后缀**）轨。
//! - **默认关 = 字节级回退**：开关在 [`super::strip_history`]，未开启则本表不生效（IR 原样）。开启后未显式
//!   keep 的模型一律落默认安全态 `StripAll`（未知 provider 不冒险回传）。
//! - **代码维护、无建表**（P1.4 范围）：provider→策略持久化表（DB `reasoning_policy`）是 P2，本期靠下方
//!   优先级模式匹配 + 默认回退实现「最长前缀匹配 + 回退」之意图。

/// 历史轮 reasoning 的回传决策（system-design §2.4）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StripDecision {
    /// 全量回传（DeepSeek-V4-thinking / doubao-seed-1.6-thinking）。
    Keep,
    /// 回传但必须带 `signature`，否则剥离（Anthropic thinking）。
    KeepWithSignature,
    /// 剥离明文 reasoning、保留占位（`redacted=true`）；保留 encrypted/signature（DeepSeek-R1）。
    StripText,
    /// 全剥离（含 encrypted/signature）—— 默认安全态（o 系列加密 reasoning / 未知 provider）。
    StripAll,
}

/// 查策略表：给定**目标模型名**，定其历史 reasoning 回传决策。
///
/// 入参为原始 model name；本函数大小写不敏感（内部小写化副本比对）。
///
/// 判定优先级（顺序即「最长前缀匹配 + 回退」的等价意图，**strip 侧明确族先判**，避免被 keep 子串误命中）：
/// 1. OpenAI o 系列（`o\d…`）→ `StripAll`（加密 reasoning，安全优先于任何 keep 子串）
/// 2. DeepSeek-R1（`reasoner` / `-r1`）→ `StripText`（明文 reasoning 多轮回传触发 #27946）
///    —— 同厂 V4 家族**反向**：`deepseek…-v4…` → `Keep`（thinking 模式要求回传，实测 400，见下）
/// 3. DeepSeek thinking 后缀轨（`-max` / `-none`）→ `Keep`
/// 4. doubao thinking 子串轨（含 `thinking`）→ `Keep`
/// 5. Anthropic（`claude`）→ `KeepWithSignature`（带签名才回传）
/// 6. 其余 → `StripAll`（默认安全态，未知 provider 不冒险回传）
pub fn resolve_strip(model: &str) -> StripDecision {
    let m = model.to_ascii_lowercase();

    // 1) o 系列：安全优先，先于 keep 双轨（防 "o3-thinking" 因含 thinking 被误 keep）。
    if is_openai_o_series(&m) {
        return StripDecision::StripAll;
    }
    // 2) DeepSeek-R1：明文 reasoning，StripText（剥明文留占位）。
    if is_deepseek_r1(&m) {
        return StripDecision::StripText;
    }
    // 2.5) DeepSeek V4 家族（thinking 默认开）：与 R1 范式**相反**——官方 API 要求多轮回传
    //      reasoning_content。2026-08-23 线上实测（prod 网关 → api.deepseek.com，1 小时 545 发）：
    //      不回传即 400 `The reasoning_content in the thinking mode must be passed back to the API.`
    if is_deepseek_v4(&m) {
        return StripDecision::Keep;
    }
    // 3) DeepSeek thinking 后缀轨。
    if m.ends_with("-max") || m.ends_with("-none") {
        return StripDecision::Keep;
    }
    // 4) doubao thinking 子串轨（名字内含 thinking，非后缀）。
    if m.contains("thinking") {
        return StripDecision::Keep;
    }
    // 5) Anthropic thinking：条件 keep。
    if m.contains("claude") {
        return StripDecision::KeepWithSignature;
    }
    // 6) 默认安全态。
    StripDecision::StripAll
}

/// OpenAI o 系列：首字符 `o` + 次字符为数字（o1 / o3 / o4 / o1-mini…）。
/// 排除 `openai…`（次字符 `p`）等非 o 系列。
fn is_openai_o_series(m: &str) -> bool {
    let b = m.as_bytes();
    b.len() >= 2 && b[0] == b'o' && b[1].is_ascii_digit()
}

/// DeepSeek-R1 族：官方别名 `deepseek-reasoner` 或开放权重名 `deepseek-r1` / `…-r1`。
/// 用 `reasoner` 子串 + `-r1` 段，避免裸 `r1` 误伤无关模型名。
fn is_deepseek_r1(m: &str) -> bool {
    m.contains("reasoner") || m.contains("-r1") || m == "r1"
}

/// DeepSeek V4 家族（thinking 模式默认开）：`deepseek…-v4…`，覆盖官方基名 `deepseek-v4-flash/pro`、
/// NIM 托管名 `deepseek-ai/deepseek-v4-flash-0731`、转售别名 `gmi-deepseek-v4-pro`。
/// 与 R1 互斥（`-v4` 与 `-r1`/`reasoner` 不同时出现），故不必再排除。
fn is_deepseek_v4(m: &str) -> bool {
    m.contains("deepseek") && m.contains("-v4")
}

/// 「assistant 历史必须带 thinking / reasoning」的 thinking-strict 上游家族（缺口⑤）。
///
/// 两族的**载体不同**，归一化手法随之不同（见 [`super::ensure_tool_call_thinking`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThinkingStrict {
    /// DeepSeek `/anthropic` 原生路（路由后变体名 `…#anthropic`）：载体 = `content[].thinking` 块。
    NativeAnthropic,
    /// DeepSeek 官方 `/v1` chat 路（无变体后缀）：载体 = assistant `reasoning_content`。
    Chat,
}

/// 判目标是否 thinking-strict 上游（[`ThinkingStrict`]），非命中返回 `None`（零行为变更）。
///
/// - **原生 anthropic 路**：实测（修复报告 §7，2026-06-10）裸 tool_use 历史 → 400
///   `content[].thinking must be passed back`，补一块占位 thinking 即过 = 纯结构性检查（不验内容/签名）。
///   保守只圈 deepseek。
/// - **chat 路**（本函数 2026-08-23 扩的孪生分支）：DeepSeek V4 官方端点 thinking 模式同样要求回传，
///   载体换成 assistant `reasoning_content`；线上实测 400
///   `The reasoning_content in the thinking mode must be passed back to the API.`（prod 网关
///   deepseek-v4-flash → api.deepseek.com，agent 工具往返一小时 545 发）。只圈 V4 家族：R1/reasoner
///   是**反向**范式（回传即拒，见 [`resolve_strip`] 规则 2），deepseek-chat 等非 thinking 模型无此约束。
///
/// **校验的精确触发条件**（2026-08-23 对 api.deepseek.com 直连探针矩阵实测，流式/非流式一致）：
/// 请求以 **tool 结果收尾**（= agent 循环让模型接着上一段思考往下走）时，**最后一条 user 消息之后的
/// 整段** assistant 消息**每一条**都必须带 `reasoning_content`——少一条即 400（同轮内两次工具往返、
/// 前次缺 → 400；同段内先一条 assistant 文本消息、后一条带 reasoning 的 tool_calls → 也 400）。
/// 反之：末尾是 user 消息或 assistant 文本（新一轮）→ 不校验；最后一条 user 之前的历史段 → 不校验；
/// **占位文本被接受**（`(earlier reasoning not retained)` 实测 200）——这正是缺口⑤占位法在 chat 路成立的依据。
///
/// **只有 DeepSeek 官方平台校验**：同一模型在商汤 token 计划托管上，带/不带 `reasoning_content` 双向
/// 均 200（同日探针 + 48h 内 332 次无 reasoning 的成功调用，其中 311 次是工具轮）；opencode/NIM 探针
/// 撞额度/超时未取到结论，但两者在 48h 网关日志里从未报过该错。故这是**平台侧 API 校验**、非模型权重行为。
/// [`thinking_strict_upstream`] 的**别名兜底**变体：路由后名字判不出家族时，改判「上游真名」。
///
/// 虚拟别名（活配置 `claude-sonnet-5` → `deepseek-v4-flash`、`claude-fable-5` → `deepseek-v4-pro`）
/// 的路由后名字不带上游家族特征，名字判据看不见它们，而上游照样要求多轮回传。上游真名由网关按活配置
/// 给出（`upstream_model_for`；别名 == 上游时为 `None`）。变体后缀随路由名带走——`别名#anthropic`
/// 仍判原生族（载体 thinking 块）而非 chat 族（载体 `reasoning_content`）。
pub fn thinking_strict_for(
    routed_model: &str,
    upstream_model: Option<&str>,
) -> Option<ThinkingStrict> {
    thinking_strict_upstream(routed_model).or_else(|| {
        let upstream = upstream_model?;
        let candidate = match routed_model.rsplit_once('#') {
            Some((_, token)) => format!("{upstream}#{token}"),
            None => upstream.to_string(),
        };
        thinking_strict_upstream(&candidate)
    })
}

pub fn thinking_strict_upstream(routed_model: &str) -> Option<ThinkingStrict> {
    match routed_model.rsplit_once('#') {
        Some((base, "anthropic")) => base
            .to_ascii_lowercase()
            .contains("deepseek")
            .then_some(ThinkingStrict::NativeAnthropic),
        // 其余原生变体（非 anthropic 协议族）不圈。
        Some(_) => None,
        None => is_deepseek_v4(&routed_model.to_ascii_lowercase()).then_some(ThinkingStrict::Chat),
    }
}

#[cfg(test)]
mod tests {
    //! 策略表用例表（task-list P1.4 验收：`ResolveStrip` 最长前缀 + 回退 + 大小写不敏感）。
    //! 这是 #27946 回归的判定核心：keep 侧（deepseek -max/-none、doubao thinking）与
    //! strip 侧（deepseek-reasoner、o 系列）必须各自落对决策。
    use super::*;

    /// (目标模型名, 期望决策) 用例表。
    fn cases() -> Vec<(&'static str, StripDecision)> {
        vec![
            // ── keep 侧：DeepSeek thinking 后缀轨（-max / -none）──
            ("deepseek-v3.2-thinking-max", StripDecision::Keep),
            ("deepseek-v3.2-thinking-none", StripDecision::Keep),
            ("deepseek-v4-thinking-max", StripDecision::Keep),
            // ── keep 侧：doubao thinking 子串轨（名字内含 thinking，非后缀）──
            ("doubao-1.5-thinking-pro", StripDecision::Keep),
            ("doubao-seed-1.6-thinking", StripDecision::Keep),
            // ── strip 侧：DeepSeek-R1（明文 reasoning → StripText）──
            ("deepseek-reasoner", StripDecision::StripText),
            ("deepseek-r1", StripDecision::StripText),
            // ── keep 侧：DeepSeek V4 家族（thinking 默认开，官方要求回传，2026-08-23 实测 400）──
            ("deepseek-v4-flash", StripDecision::Keep),
            ("deepseek-v4-pro", StripDecision::Keep),
            ("deepseek-ai/deepseek-v4-flash-0731", StripDecision::Keep),
            ("gmi-deepseek-v4-pro", StripDecision::Keep),
            // ── strip 侧：OpenAI o 系列（加密 reasoning → StripAll）──
            ("o1", StripDecision::StripAll),
            ("o1-mini", StripDecision::StripAll),
            ("o3", StripDecision::StripAll),
            ("o3-mini", StripDecision::StripAll),
            ("o4-mini", StripDecision::StripAll),
            // ── Anthropic thinking：条件 keep（带 signature 才回传）──
            ("claude-opus-4-1", StripDecision::KeepWithSignature),
            ("claude-3-7-sonnet", StripDecision::KeepWithSignature),
            // ── 默认安全态：未知 / 非 thinking 模型 ──
            ("gpt-4o", StripDecision::StripAll),
            ("deepseek-chat", StripDecision::StripAll),
            ("some-unknown-model", StripDecision::StripAll),
            // ── 不能误伤：含 'o' 开头但非 o 系列、含子串易撞的名字 ──
            ("openai-gpt-4o", StripDecision::StripAll), // 'o'+'p' 非 o 系列；无 keep 特征 → 默认
        ]
    }

    #[test]
    fn resolve_strip_table() {
        for (model, expected) in cases() {
            assert_eq!(
                resolve_strip(model),
                expected,
                "策略表判定错误: model={model}"
            );
        }
    }

    #[test]
    fn resolve_strip_is_case_insensitive() {
        // 用原始 model name，但判定大小写不敏感（厂商命名大小写不一）。
        assert_eq!(resolve_strip("O3"), StripDecision::StripAll);
        assert_eq!(resolve_strip("DeepSeek-Reasoner"), StripDecision::StripText);
        assert_eq!(
            resolve_strip("Doubao-1.5-Thinking-Pro"),
            StripDecision::Keep
        );
        assert_eq!(
            resolve_strip("DeepSeek-V4-Thinking-MAX"),
            StripDecision::Keep
        );
    }

    #[test]
    fn thinking_strict_upstream_families() {
        // 原生 anthropic 路（缺口⑤原判据，行为不变）。
        for m in ["deepseek-v4-flash#anthropic", "deepseek-v4-pro#anthropic"] {
            assert_eq!(
                thinking_strict_upstream(m),
                Some(ThinkingStrict::NativeAnthropic),
                "{m} 应判原生 anthropic 族"
            );
        }
        // chat 路（2026-08-23 新增孪生分支）：V4 家族三种名字形态都要命中。
        for m in [
            "deepseek-v4-flash",
            "DeepSeek-V4-Pro",
            "deepseek-ai/deepseek-v4-flash-0731",
        ] {
            assert_eq!(
                thinking_strict_upstream(m),
                Some(ThinkingStrict::Chat),
                "{m} 应判 chat 族（reasoning_content 载体）"
            );
        }
        // 不圈：R1 反向范式、非 thinking 的 deepseek-chat、非 deepseek 家族、非 anthropic 的原生变体。
        for m in [
            "deepseek-reasoner",
            "deepseek-r1",
            "deepseek-chat",
            "mimo-v2.5-pro",
            "MiniMax-M3",
            "deepseek-v4-flash#responses",
        ] {
            assert_eq!(
                thinking_strict_upstream(m),
                None,
                "{m} 不应命中（零行为变更）"
            );
        }
    }

    #[test]
    fn thinking_strict_for_falls_back_to_upstream_alias() {
        // 路由名自身命中 → 上游名不参与。
        assert_eq!(
            thinking_strict_for("deepseek-v4-flash", Some("whatever")),
            Some(ThinkingStrict::Chat)
        );
        // 别名路由：路由名看不出家族，靠网关给的上游真名判族（prod 活配置形态）。
        assert_eq!(
            thinking_strict_for("claude-sonnet-5", Some("deepseek-v4-flash")),
            Some(ThinkingStrict::Chat)
        );
        // 变体后缀随路由名带走：别名的原生 anthropic 变体仍判原生族，载体是 thinking 块而非 reasoning_content。
        assert_eq!(
            thinking_strict_for("claude-sonnet-5#anthropic", Some("deepseek-v4-flash")),
            Some(ThinkingStrict::NativeAnthropic)
        );
        // 两侧都不命中 / 无上游名 → None（零行为变更）。
        assert_eq!(
            thinking_strict_for("mimo-v2.5-pro", Some("mimo-v2.5-pro")),
            None
        );
        assert_eq!(thinking_strict_for("gpt-4o", None), None);
    }

    #[test]
    fn o_series_strip_wins_over_thinking_substring() {
        // 假想的 "o3-thinking"：同时命中 o 系列（strip）与 thinking 子串（keep）。
        // 安全优先：o 系列加密 reasoning 必须 StripAll，不得因含 "thinking" 被误 keep。
        assert_eq!(resolve_strip("o3-thinking"), StripDecision::StripAll);
    }
}
