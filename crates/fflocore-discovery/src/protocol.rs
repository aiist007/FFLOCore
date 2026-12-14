//! 协议 / 能力词汇 —— discovery 子系统自有的中立类型（serde 可往返，供落能力路由表）。
//!
//! ⚠️ **不复用** `fflocore-ir` 的占位 `Protocol`：本枚举含 IR 暂不建模的 `Embeddings`，且 discovery 的协议判定
//! 是「能力元数据」而非「IR 出栈路由」——二者解耦（IR 增 embedding 出栈留 P4，届时再做映射）。

use serde::{Deserialize, Serialize};

/// 线协议种类（研究范围：文本协议 + 嵌入；不含生图/视频）。
///
/// 一个模型可同时支持多种（如 omni 模型支持 Chat + 视觉），故在能力表里以集合表达。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireProtocol {
    /// OpenAI Chat Completions（`/v1/chat/completions`，规范线基准）。
    Chat,
    /// OpenAI Responses（`/v1/responses`）。
    Responses,
    /// Anthropic Messages（`/anthropic` 或 `/v1/messages`）。
    AnthropicMessages,
    /// Google Gemini（`/v1beta/...:generateContent`）。
    Gemini,
    /// 文本嵌入（`/v1/embeddings`）。
    Embeddings,
}

/// reasoning 载体（对齐 IR `IrReasoningNode` 的三种载体 + 无）。
///
/// 名字层只能判 `None`/`Plaintext`/`Encrypted`；`Signed`（Anthropic thinking 带签名）由 provider 层定。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningKind {
    /// 非 reasoning 模型。
    None,
    /// 明文思维链（DeepSeek-thinking / doubao-seed-1.6-thinking / R1，载体 `reasoning_content`）。
    Plaintext,
    /// 加密 reasoning（OpenAI o 系列，不可明文回传）。
    Encrypted,
    /// 带签名 reasoning（Anthropic thinking，回传需携 `signature`）。
    Signed,
}

/// reasoning 跨轮回传行为（运行期 strip 决策指令；比 [`ReasoningKind`] 更细粒度——Plaintext 内部分裂为
/// 「应回传（doubao/deepseek-thinking-max）」与「应剥离（deepseek-reasoner/r1，触发 #27946）」两族）。
///
/// `overrides.toml` 可按模型逐条覆写；缺省由名字模式表（`fflocore-ir` policy.rs）派生。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayBehavior {
    /// 保留历史 reasoning（doubao/deepseek-thinking-max 等期望多轮回传）。
    Keep,
    /// 剥明文 reasoning（deepseek-reasoner / R1，回传触发 #27946）。
    StripText,
    /// 剥全部 reasoning（o 系列加密，客观不可回传）。
    StripAll,
    /// 保留但携签名（Anthropic thinking，签名缺失则剥离）。
    KeepSigned,
}

/// 推理档位的**规范阶梯**（跨厂商归一词汇；判别式序即强弱序，`None` 最弱、`Max` 最强）。
///
/// 各家上游的合法值域是**不同子集**：实测（2026-08-16，越界值 400 原文直接列出值域）商汤
/// `deepseek-v4-flash` = `none/low/medium/high/xhigh`，而 NIM `deepseek-ai/deepseek-v4-flash-0731`
/// = `none/minimal/low/medium/high/xhigh/max` —— **同一个模型、两家值域差两档**（`minimal`/`max`），
/// 而这两家正是同一条 failover 链的主备。
///
/// 客户端那侧同样错位：opencode 的档位是**硬编码**的（`["low","medium","high"]`，模型 id 含
/// `deepseek-v4` 时另 push `"max"`）——送得出商汤不认的 `max`（→ 400 → 网关 502），也送不出两家都支持的 `xhigh`。
///
/// 本枚举是折算的公共标尺：客户端值与 provider 值域都先归一到这里，再按 [`fold_to`] 投影。
/// 阶梯外的自造词汇（各家私有档位名）**不入枚举**——解析不出即不折算、原样透传（零行为变更）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EffortLevel {
    /// 关闭推理（商汤/NIM/OpenAI 均有此档；实测商汤 `none` → `reasoning_tokens=0`）。
    None,
    /// 最低限度推理（NIM、gpt-5.x 有；**商汤没有**——正是需要折算的那类跨家差异）。
    Minimal,
    Low,
    Medium,
    High,
    /// 高于 high 的一档（商汤、部分 gpt-5.x 支持）。
    XHigh,
    /// 最强档（opencode 对 deepseek-v4 硬编码 push 的值；**实测商汤不认**）。
    Max,
}

impl EffortLevel {
    /// 解析线上字符串 → 阶梯档位。阶梯外词汇 → `None`（调用方据此走「不折算、原样透传」）。
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "none" => Some(Self::None),
            "minimal" => Some(Self::Minimal),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" => Some(Self::XHigh),
            "max" => Some(Self::Max),
            _ => None,
        }
    }

    /// 线上拼写（回填请求体用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }

    /// 把本档位投影到 `supported` 支持的档位上。**只降不升**——守成本纪律：客户端要 `max`、目标
    /// 最高只到 `xhigh` 即给 `xhigh`，绝不把请求悄悄折算得更贵。
    ///
    /// 无更低可降时（客户端要 `low`、目标只有 `medium/high`）取**最低可用档**——那是唯一能满足
    /// 「请求不被拒」且代价最小的选择，仍记为折算供观测。
    ///
    /// `supported` 为空 → `None`（值域未知，调用方不折算）。命中自身 → `Some(self)`（调用方据
    /// 「折算前后是否相等」判要不要记 lossy）。
    pub fn fold_to(self, supported: &[Self]) -> Option<Self> {
        if supported.is_empty() {
            return None;
        }
        supported
            .iter()
            .copied()
            .filter(|s| *s <= self)
            .max()
            .or_else(|| supported.iter().copied().min())
    }
}

impl ReplayBehavior {
    /// 映射到运行期 strip 决策（`fflocore-ir` 是决策词汇的单一真源；本枚举只是 TOML 面的覆写词汇）。
    pub fn to_strip(self) -> fflocore_ir::reasoning::StripDecision {
        use fflocore_ir::reasoning::StripDecision;
        match self {
            ReplayBehavior::Keep => StripDecision::Keep,
            ReplayBehavior::StripText => StripDecision::StripText,
            ReplayBehavior::StripAll => StripDecision::StripAll,
            ReplayBehavior::KeepSigned => StripDecision::KeepWithSignature,
        }
    }
}

/// 能力字段值的来源（决定合并优先级，见 [`Provenance::rank`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provenance {
    /// 人工覆盖层（最高优先级；兜底种子边缘错旗标 / 国产 /v1/models 缺 modality）。
    Override,
    /// 种子：models.dev（能力旗标 + 端点/协议族/env 主源）。
    SeedModelsDev,
    /// 种子：LiteLLM model_prices（embedding 判定 + token 上限增强）。
    SeedLiteLlm,
    /// OpenRouter 在线目录（免鉴权 `/api/v1/models`）：种子 miss 时的在线兜底，排名字启发式之上、种子之下。
    OpenRouter,
    /// 名字启发式分类器推断。
    NameHeuristic,
    /// 端点探测 / 模型库实测推断。
    Probe,
    /// 默认回退（无任何信号 → 规范线 Chat）。
    Default,
}

impl Provenance {
    /// 合并优先级（数值越大越优先）：`Override > Seed* > OpenRouter > NameHeuristic > Probe > Default`。
    /// 注：种子两源同级且**按字段分工不冲突**（models.dev 独占能力旗标 + 协议族；LiteLLM 只并集追加 Responses/Embeddings 协议提示），
    /// 故 resolver 无需逐字段仲裁。OpenRouter 是种子 miss 时的在线兜底（在线目录、可信度低于 vendored 种子、高于纯名字）。
    pub fn rank(self) -> u8 {
        match self {
            Provenance::Override => 6,
            Provenance::SeedModelsDev | Provenance::SeedLiteLlm => 5,
            Provenance::OpenRouter => 4,
            Provenance::NameHeuristic => 3,
            Provenance::Probe => 2,
            Provenance::Default => 1,
        }
    }
}

/// 置信度（变体声明序即 `Low < Medium < High`，可比较取强）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    Low,
    Medium,
    High,
}

/// 模型能力（每字段的最终合并值；逐字段 provenance/confidence 由能力表 entry 单列）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Capability {
    /// 支持 tools / function calling。
    pub tools: bool,
    /// 支持视觉（图片输入；= models.dev `attachment` + modalities.input 含 image）。
    pub vision: bool,
    /// reasoning 载体。
    pub reasoning: ReasoningKind,
    /// 运行期回传行为（A2 discovery 驱动）：`Some` = overrides.toml 显式覆写；`None` = 由名字模式回退。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_replay: Option<ReplayBehavior>,
    /// 该 (provider, model) 端点**实际接受**的推理档位集（越界值上游 400）。
    /// `None` = 值域未知 → 网关不折算、原样透传（零行为变更）；`Some` 由 overrides.toml 显式声明。
    /// 种子库（models.dev）不含此信息，故只能人工/探测填。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort_levels: Option<Vec<EffortLevel>>,
    /// 上下文窗口（tokens）；未知留 `None`（不臆造）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    /// 最大输出 tokens；未知留 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output: Option<u32>,
    /// 输入模态（text/image/audio/...）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modalities_in: Vec<String>,
    /// 输出模态。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modalities_out: Vec<String>,
    /// 价格（USD 种子规范基底 / P2 CNY 原生刊例价 / P3 闭环探测确认）；未知留 `None`（不臆造）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<crate::pricing::Pricing>,
}

impl Default for Capability {
    /// 安全默认：纯文本 Chat、无 tools/vision/reasoning（未知不臆造，待种子/探测加强）。
    fn default() -> Self {
        Self {
            tools: false,
            vision: false,
            reasoning: ReasoningKind::None,
            reasoning_replay: None,
            reasoning_effort_levels: None,
            context_window: None,
            max_output: None,
            modalities_in: Vec::new(),
            modalities_out: Vec::new(),
            pricing: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_default_has_no_pricing() {
        assert!(Capability::default().pricing.is_none());
    }
}

#[cfg(test)]
mod effort_tests {
    //! 规范阶梯的折算纪律：**只降不升**（守成本）+ 无更低档时取最低可用档（守可用）。
    use super::EffortLevel::{self, High, Low, Max, Medium, Minimal, None as NoneLv, XHigh};

    /// 商汤 `deepseek-v4-flash` 实测值域（2026-08-16，越界值 400 原文列出）。
    fn sensenova() -> Vec<EffortLevel> {
        vec![NoneLv, Low, Medium, High, XHigh]
    }

    /// NIM `deepseek-ai/deepseek-v4-flash-0731` 实测值域（同日；比商汤宽两档）。
    fn nim() -> Vec<EffortLevel> {
        vec![NoneLv, Minimal, Low, Medium, High, XHigh, Max]
    }

    #[test]
    fn parse_roundtrips_ladder_and_rejects_unknown() {
        for lv in [NoneLv, Minimal, Low, Medium, High, XHigh, Max] {
            assert_eq!(EffortLevel::parse(lv.as_str()), Some(lv));
        }
        assert_eq!(EffortLevel::parse("HIGH"), Some(High), "大小写不敏感");
        // 阶梯外的自造词汇不认——调用方据此原样透传，不替客户端做主。
        // （`minimal` 一度在此列，2026-08-16 实测 NIM 支持后并入阶梯——阶梯是**实测驱动**的，
        //   发现新档位就补，别把「我们没见过」当成「不存在」。）
        assert_eq!(EffortLevel::parse("ultra"), Option::None);
        assert_eq!(EffortLevel::parse("thinking"), Option::None);
        assert_eq!(EffortLevel::parse(""), Option::None);
    }

    #[test]
    fn max_folds_down_to_xhigh_on_sensenova() {
        // 本方案要解决的原始事故：opencode 对 deepseek-v4 硬编码 push 的 `max`，商汤不认 → 400 → 502。
        assert_eq!(Max.fold_to(&sensenova()), Some(XHigh));
    }

    #[test]
    fn supported_level_is_unchanged() {
        for lv in sensenova() {
            assert_eq!(lv.fold_to(&sensenova()), Some(lv), "值域内的档位不得被改写");
        }
    }

    #[test]
    fn never_folds_upward_when_a_lower_rung_exists() {
        // 成本纪律：折算只降不升。目标缺 medium 时，medium 必须落到 low 而不是 high。
        let no_medium = vec![Low, High];
        assert_eq!(Medium.fold_to(&no_medium), Some(Low));
        assert_eq!(Max.fold_to(&no_medium), Some(High));
    }

    #[test]
    fn falls_back_to_cheapest_when_nothing_lower_exists() {
        // 无更低档可降（客户端要 low、目标只有 medium/high）：取最低可用档——唯一能「不被拒且代价最小」
        // 的选择。这是全函数唯一的向上折算，故意收窄在此。
        let only_strong = vec![Medium, High];
        assert_eq!(Low.fold_to(&only_strong), Some(Medium));
        assert_eq!(NoneLv.fold_to(&only_strong), Some(Medium));
    }

    /// 真实主备链的跨家差异：`deepseek-v4-flash` 挂商汤（主）+ NIM（备），两家值域差两档。
    /// 网关取交集下发——交集里的档位在**任何一条腿**上都不会被拒，这正是 L3(i) 要买的确定性。
    #[test]
    fn real_failover_chain_intersection_is_the_narrower_domain() {
        let inter: Vec<EffortLevel> = nim()
            .into_iter()
            .filter(|lv| sensenova().contains(lv))
            .collect();
        assert_eq!(
            inter,
            sensenova(),
            "商汤 ∩ NIM 应收敛到较窄的商汤值域（NIM 独有的 minimal/max 被交集剔除）"
        );
        // 交集之外的两档：NIM 收但商汤拒 → 必须被折掉，否则 failover 到商汤那条腿就是 502。
        assert_eq!(Max.fold_to(&inter), Some(XHigh));
        assert_eq!(
            Minimal.fold_to(&inter),
            Some(NoneLv),
            "minimal 无更低档→降到 none"
        );
        // 反向确认「不取并集」的必要：若错取并集，max 会原样打到商汤 → 400。
        assert!(!inter.contains(&Max), "并集是错的：max 商汤不认");
    }

    #[test]
    fn unknown_domain_means_no_folding() {
        // 值域未知 → None → 调用方原样透传（零行为变更），绝不臆造一个档位。
        assert_eq!(Max.fold_to(&[]), Option::None);
    }

    #[test]
    fn ladder_order_is_none_lt_low_lt_medium_lt_high_lt_xhigh_lt_max() {
        let mut ladder = vec![Max, NoneLv, High, Low, XHigh, Medium, Minimal];
        ladder.sort_unstable();
        assert_eq!(ladder, vec![NoneLv, Minimal, Low, Medium, High, XHigh, Max]);
    }
}
