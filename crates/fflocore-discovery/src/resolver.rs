//! 合并核 `Resolver` —— 把多信号源合并成单一「模型 → 协议集 + 能力」判定。
//!
//! 信号源：人工 `Override` + 种子(models.dev 能力+端点) + LiteLLM(协议提示) + 名字启发式（+ D2 探测后续）。
//! 优先级（plan 决策 3）：`Override > 种子精确 > 名字启发式 > 探测 > 默认 Chat`；协议集为各源并集。
//! 每条结果带 `source + confidence`，**发现只推荐**、人工审核后才落 routing。

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::classifier::classify;
use crate::litellm::LitellmEnrichment;
use crate::native_price::NativePriceTable;
use crate::openrouter::OpenRouterCatalog;
use crate::pricing::Pricing;
use crate::protocol::{
    Capability, Confidence, EffortLevel, Provenance, ReasoningKind, ReplayBehavior, WireProtocol,
};
use crate::seed::SeedLibrary;

/// 单模型的合并判定结果。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ResolvedModel {
    pub provider_id: String,
    pub model_id: String,
    /// 支持的协议集（provider 主协议族 / embedding + LiteLLM 的 responses/embeddings 提示并集）。
    pub protocols: BTreeSet<WireProtocol>,
    pub capability: Capability,
    /// 能力主导来源（Override / SeedModelsDev / NameHeuristic / Default）。
    pub source: Provenance,
    pub confidence: Confidence,
}

// ───────────────────────── 人工 override 层（最高优先级） ─────────────────────────

/// 人工覆盖集（从 `config/discovery/overrides.toml` 加载）。兜底种子边缘错旗标 / 国产 /v1/models 缺 modality。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Overrides {
    #[serde(default, rename = "override")]
    entries: Vec<OverrideEntry>,
}

/// 内置 curated 人工覆盖表（vendored `config/discovery/overrides.toml`，编译期内嵌）。
/// 数字由维护者带 source_url 注释核对录入（人工闸，同 native_prices 口径），绝不抓取、不臆造。
const OVERRIDES_TOML: &str = include_str!("../../../config/discovery/overrides.toml");

/// 单条人工覆盖：按 (provider, model) 精确匹配，只覆写显式给出的字段。
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct OverrideEntry {
    pub provider_id: String,
    pub model_id: String,
    #[serde(default)]
    pub protocols: Option<Vec<WireProtocol>>,
    #[serde(default)]
    pub vision: Option<bool>,
    #[serde(default)]
    pub tools: Option<bool>,
    #[serde(default)]
    pub reasoning: Option<ReasoningKind>,
    /// 运行期回传行为覆写（A2）：仅当需要与名字模式表不一致时填写；缺省 = 回退名字模式。
    #[serde(default)]
    pub reasoning_replay: Option<ReplayBehavior>,
    /// 该端点接受的推理档位值域（越界值上游 400）。缺省 = 未知 → 网关不折算、原样透传。
    /// 种子库不含此信息；实测手段见 `tests/live_reasoning_effort.rs`（多数上游的 400 原文直接列出值域）。
    #[serde(default)]
    pub reasoning_effort_levels: Option<Vec<EffortLevel>>,
    /// 价格覆盖（P2 国产 RMB 刊例价 / P3 闭环探测确认的实际计费口径）。
    #[serde(default)]
    pub pricing: Option<Pricing>,
    /// 上下文窗口覆盖（Q5：官方为准；种子/探测与实际不符时人工/闭环校正）。
    #[serde(default)]
    pub context_window: Option<u32>,
    /// 最大输出覆盖。
    #[serde(default)]
    pub max_output: Option<u32>,
    /// 官方声明的输入模态（生成类模型不能只靠 `vision` 布尔值表达）。
    #[serde(default)]
    pub modalities_in: Option<Vec<String>>,
    /// 官方声明的输出模态。
    #[serde(default)]
    pub modalities_out: Option<Vec<String>>,
}

impl Overrides {
    /// 从 TOML 文本加载（`[[override]]` 数组）。
    pub fn from_toml_str(s: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(s)
    }

    /// 装配内置 curated 覆盖表（编译期内嵌）。失败 = curated 文件损坏（CI 守卫测试暴露，非运行期热路径）。
    pub fn load_builtin() -> Result<Self, toml::de::Error> {
        Self::from_toml_str(OVERRIDES_TOML)
    }

    /// 命中 `(provider_id, model_id)` 的 override 条目，按**优先级从低到高**返回（供逐字段叠加）。
    ///
    /// 两层各自成组：先空 provider 兜底键 `("", model)`（低），再具名 `(provider, model)` 精确键（高）——
    /// 优先级与旧「取第一条」时代一致（具名 > 兜底，令中转站 relay〔provider 名 ≠ 厂商 slug〕单 provider
    /// 接入也能吃到兜底；per-渠道差异化校正如 sensenova 裁短 deepseek 仍由具名条目精确命中、不被兜底波及）。
    /// 组内**逆序**：`entries` 是「高优先级在前」（`prepend` 让 overlay 排在内置之前），而叠加要的正好
    /// 相反——低优先级先 apply，高优先级后 apply 覆盖它。
    ///
    /// 为什么不「取第一条整条 apply」（2026-10-02 改）：那样 overlay 里一条只补 `context_window` 的条目会
    /// **整条顶掉**内置同键条目，把内置已声明的 `vision` / `tools` / `modalities_in` 静默抹成「没声明」——
    /// 补一个字段的代价是丢其余字段，与「overlay 是叠在内置之上的一层」的设计意图相反。
    fn matching(&self, provider_id: &str, model_id: &str) -> Vec<&OverrideEntry> {
        let mut out: Vec<&OverrideEntry> = self
            .entries
            .iter()
            .filter(|e| e.provider_id.is_empty() && e.model_id == model_id)
            .collect();
        out.reverse();
        // 调用方给的 provider 本身为空时两组重合，只走一遍（否则同一条目会被 apply 两次）。
        if !provider_id.is_empty() {
            let mut named: Vec<&OverrideEntry> = self
                .entries
                .iter()
                .filter(|e| e.provider_id == provider_id && e.model_id == model_id)
                .collect();
            named.reverse();
            out.extend(named);
        }
        out
    }

    /// 按模型名（不限 provider）查首条**带 reasoning_replay** 的覆写——reasoning 回传是模型族属性，
    /// failover 链无唯一 provider；跳过仅覆写 ctx/价格等其他字段的同名条目（如 per-渠道 ctx 校正）。
    pub(crate) fn replay_for_model(&self, model_id: &str) -> Option<ReplayBehavior> {
        self.entries
            .iter()
            .filter(|e| e.model_id == model_id)
            .find_map(|e| e.reasoning_replay)
    }

    /// 覆盖条目数（overlay/builtin 合并后）。
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 遍历全部覆盖条目（overlay dry-run diff 用，保留声明顺序）。
    pub fn iter(&self) -> impl Iterator<Item = &OverrideEntry> {
        self.entries.iter()
    }

    /// 是否无任何覆盖条目。
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 把运行期 overlay 覆盖条目**置于内置之前**——`find`/`replay_for_model` 取**首个**匹配，故 overlay
    /// 条目优先于内置同键（运行期人工闸覆盖编译期草稿；与 [`NativePriceTable::merge_overlay`] 价表覆盖对称）。
    pub fn prepend(&mut self, overlay: Overrides) {
        let mut merged = overlay.entries;
        merged.append(&mut self.entries);
        self.entries = merged;
    }
}

impl OverrideEntry {
    /// 把显式字段覆写进解析结果，并标 `Override` / `High`（最高优先级、最确定）。
    fn apply(&self, r: &mut ResolvedModel) {
        if let Some(p) = &self.protocols {
            r.protocols = p.iter().copied().collect();
        }
        if let Some(v) = self.vision {
            r.capability.vision = v;
        }
        if let Some(t) = self.tools {
            r.capability.tools = t;
        }
        if let Some(rk) = self.reasoning {
            r.capability.reasoning = rk;
        }
        if let Some(rp) = self.reasoning_replay {
            r.capability.reasoning_replay = Some(rp);
        }
        if let Some(levels) = &self.reasoning_effort_levels {
            r.capability.reasoning_effort_levels = Some(levels.clone());
        }
        if let Some(p) = &self.pricing {
            r.capability.pricing = Some(p.clone());
        }
        if let Some(cw) = self.context_window {
            r.capability.context_window = Some(cw);
        }
        if let Some(mo) = self.max_output {
            r.capability.max_output = Some(mo);
        }
        if let Some(modalities) = &self.modalities_in {
            r.capability.modalities_in = modalities.clone();
        }
        if let Some(modalities) = &self.modalities_out {
            r.capability.modalities_out = modalities.clone();
        }
        r.source = Provenance::Override;
        r.confidence = Confidence::High;
    }
}

// ───────────────────────── Resolver ─────────────────────────

/// 离线发现解析器：持有各信号源，对 (provider, model) 出合并判定。
///
/// 信号**按字段分工、不互相覆盖**：models.dev 种子独占能力旗标 + 协议族；LiteLLM 只并集追加协议提示；
/// OpenRouter 仅在**种子 miss** 时补能力（在线兜底）。故无需逐字段冲突仲裁（见 [`Provenance::rank`] 注）。
#[derive(Debug, Clone)]
pub struct Resolver {
    seed: SeedLibrary,
    litellm: LitellmEnrichment,
    /// OpenRouter 在线目录（默认空 = 未启用）；种子 miss 时作兜底，由 [`with_openrouter`](Self::with_openrouter) 注入。
    openrouter: OpenRouterCatalog,
    overrides: Overrides,
    /// 国产原生 RMB 刊例价表（CNY，NativeOfficial）；resolve 时整条压过种子/LiteLLM 的 USD 价。
    native_prices: NativePriceTable,
}

impl Resolver {
    /// 装配内置种子（models.dev + LiteLLM，均 vendored MIT）+ 内置人工覆盖表，无 OpenRouter 兜底。
    pub fn from_builtin() -> Result<Self, serde_json::Error> {
        Ok(Self {
            seed: SeedLibrary::load_builtin()?,
            litellm: LitellmEnrichment::load_builtin()?,
            openrouter: OpenRouterCatalog::default(),
            // fail-open：内置覆盖表损坏不应拖垮整个 resolver（缺覆盖回落种子/启发式）；
            // committed 文件由 builtin_overrides_parse 守闸。
            overrides: Overrides::load_builtin().unwrap_or_default(),
            // fail-open：内置原生价表损坏不应拖垮整个 resolver（缺价回退 USD 种子）；
            // committed 文件由 native_price::builtin_native_table_parses 守闸。
            native_prices: NativePriceTable::load_builtin().unwrap_or_default(),
        })
    }

    /// 仅种子装配（无 LiteLLM 增强 / 无 override / 无 OpenRouter；测试 / 受限场景）。
    pub fn from_seed(seed: SeedLibrary) -> Self {
        Self {
            seed,
            litellm: LitellmEnrichment::default(),
            openrouter: OpenRouterCatalog::default(),
            overrides: Overrides::default(),
            native_prices: NativePriceTable::default(),
        }
    }

    /// 挂载 OpenRouter 在线目录作种子兜底（fail-open：空目录等同不启用）。
    pub fn with_openrouter(mut self, openrouter: OpenRouterCatalog) -> Self {
        self.openrouter = openrouter;
        self
    }

    /// 挂载人工 override 层（最高优先级）。
    pub fn with_overrides(mut self, overrides: Overrides) -> Self {
        self.overrides = overrides;
        self
    }

    /// 挂载国产原生 RMB 刊例价表（CNY，provenance=NativeOfficial）；resolve 时整条压过种子/LiteLLM 的 USD 价。
    pub fn with_native_prices(mut self, native_prices: NativePriceTable) -> Self {
        self.native_prices = native_prices;
        self
    }

    /// 叠加运行期模型库 overlay（最高优先级）：价表 `merge_overlay` 同键覆盖内置、override `prepend`
    /// 到内置之前。与编译期 `from_builtin` 内置数据合并，令运行期「改价/补上下文」**免重建网关**即生效
    /// （计费 sink / 预算闸 / 展示三处共享同一 `ArcSwap<Resolver>`，上传 overlay 后一次热换全见）。
    pub fn with_overlay(mut self, overlay: crate::overlay::ModelLibraryOverlay) -> Self {
        let (prices, overrides) = overlay.into_parts();
        self.native_prices.merge_overlay(prices);
        self.overrides.prepend(overrides);
        self
    }

    /// 种子库句柄（供 store 遍历已知模型建表）。
    pub fn seed(&self) -> &SeedLibrary {
        &self.seed
    }

    /// 合并解析 (provider, model)：override > 种子 > 名字 > 默认；协议集再并入 LiteLLM 提示。
    pub fn resolve(&self, provider_id: &str, model_id: &str) -> ResolvedModel {
        let name = classify(model_id);
        let family = self
            .seed
            .provider(provider_id)
            .map(|p| p.protocol_family)
            .unwrap_or(WireProtocol::Chat);

        let (mut capability, source, confidence) = match self.seed.model(provider_id, model_id) {
            // ── 种子命中：能力以 models.dev 旗标为准（强信号 High）──
            Some(seed) => {
                let cap = Capability {
                    tools: seed.tool_call,
                    vision: seed.attachment,
                    reasoning: reasoning_for_flag(seed.reasoning_flag, family, name.reasoning),
                    reasoning_replay: None,        // 仅 overrides 层填（A2）
                    reasoning_effort_levels: None, // 种子/OpenRouter 均不含，仅 overrides 层填
                    context_window: seed.context_window,
                    max_output: seed.max_output,
                    modalities_in: seed.modalities_in.clone(),
                    modalities_out: seed.modalities_out.clone(),
                    pricing: seed.pricing.clone(),
                };
                (cap, Provenance::SeedModelsDev, Confidence::High)
            }
            // ── 种子 miss：先查 OpenRouter 在线目录兜底（在线归一化能力，Medium），再回退名字启发式 ──
            None => match self.openrouter.caps_for(model_id) {
                Some(or) => {
                    let cap = Capability {
                        tools: or.tools,
                        vision: or.vision,
                        reasoning: reasoning_for_flag(or.reasoning_flag, family, name.reasoning),
                        reasoning_replay: None, // 仅 overrides 层填（A2）
                        reasoning_effort_levels: None, // 种子/OpenRouter 均不含，仅 overrides 层填
                        context_window: or.context_window,
                        max_output: or.max_output,
                        modalities_in: or.modalities_in.clone(),
                        modalities_out: or.modalities_out.clone(),
                        pricing: None,
                    };
                    (cap, Provenance::OpenRouter, Confidence::Medium)
                }
                // ── 仅名字启发式 + provider 协议族 ──
                None => {
                    let reasoning = if family == WireProtocol::AnthropicMessages
                        && name.reasoning != ReasoningKind::None
                    {
                        ReasoningKind::Signed
                    } else {
                        name.reasoning
                    };
                    let cap = Capability {
                        vision: name.multimodal,
                        reasoning,
                        ..Capability::default()
                    };
                    let (src, conf) = if name.confidence == Confidence::Low {
                        (Provenance::Default, Confidence::Low)
                    } else {
                        (Provenance::NameHeuristic, name.confidence)
                    };
                    (cap, src, conf)
                }
            },
        };

        // 价格合并：种子价为基底，LiteLLM 仅补种子缺失的子项（如 cache 读写）；都无则留 None。
        merge_litellm_price(&mut capability, self.litellm.price_for(model_id));
        // 原生官方 RMB 刊例价（若有）整条压过 USD 种子/转售价（跨币种不逐字段混）。
        // `price_for_family` 三级回退：① 具名 provider 键 → ② 空键 `("",model)` 兜底（中转站 relay 如 nebula、
        // 多 provider 轮转——provider 名 ≠ 厂商 slug，按具名键永远查不到价）→ ③ 剥日期/preview 后缀取**基名**重查
        // （日期快照 qwen3.7-max-2026-05-17 等继承基名官网刊例价，用户拍板计费口径）。具名/显式价始终优先，
        // 家族回退只给本无价的快照补价、不改既有定价（见 [`NativePriceTable::price_for_family`]）。
        merge_native_price(
            &mut capability,
            self.native_prices.price_for_family(provider_id, model_id),
        );

        // 协议集：embedding 名 → {Embeddings}，否则 provider 主协议族；再并入 LiteLLM 的 responses/embeddings/chat 提示。
        let mut protocols = BTreeSet::new();
        if name.primary_protocol == WireProtocol::Embeddings {
            protocols.insert(WireProtocol::Embeddings);
        } else {
            protocols.insert(family);
        }
        if let Some(hint) = self.litellm.protocols_for(model_id) {
            protocols.extend(hint.iter().copied());
        }

        let mut result = ResolvedModel {
            provider_id: provider_id.to_string(),
            model_id: model_id.to_string(),
            protocols,
            capability,
            source,
            confidence,
        };

        // 最高优先级：人工 override 覆写显式字段。**逐字段叠加**——命中多条时按优先级从低到高依次
        // apply（内置在前、overlay 在后），每条只覆盖它 `Some` 的字段；不是「取第一条整条顶掉」，
        // 否则 overlay 里一条只补窗口的条目会顺带抹掉内置声明的 vision/tools/modalities（见 `matching`）。
        for ov in self.overrides.matching(provider_id, model_id) {
            ov.apply(&mut result);
        }
        // A2：reasoning_replay 按 model-only 回填（精确条目未给时）——目录展示与运行期
        // `strip_decision_for`（model-only 查询）同源，同名跨家条目一条覆写通吃。
        if result.capability.reasoning_replay.is_none() {
            result.capability.reasoning_replay = self.overrides.replay_for_model(model_id);
        }
        result
    }

    /// 按模型名查 reasoning 回传行为——A2 discovery 驱动的 strip 决策出口。
    ///
    /// 返回 `Some` 仅当 overrides.toml 显式覆写了该模型；`None` = 未覆写，调用方回退名字模式表
    /// （未知模型保持 StripAll 默认安全态）。model-only 查找：reasoning 回传是模型族属性，
    /// failover 链无唯一 provider 时也能查到；键 = 客户端面 alias（路由后 effective 基名）。
    pub fn strip_decision_for(
        &self,
        model_id: &str,
    ) -> Option<fflocore_ir::reasoning::StripDecision> {
        self.overrides
            .replay_for_model(model_id)
            .map(ReplayBehavior::to_strip)
    }
}

/// reasoning 旗标 → 载体 kind（**已知是否 reasoning** 的源用：models.dev 种子 / OpenRouter 目录）。
///
/// `flag=false` → `None`；否则 Anthropic 族归 `Signed`（thinking 带签名），名字若已点明载体（如 `-r1` 明文）则取之，
/// 再否则默认明文。与种子分支历来逻辑一致，抽出供 OpenRouter 兜底分支复用。
fn reasoning_for_flag(
    flag: bool,
    family: WireProtocol,
    name_reasoning: ReasoningKind,
) -> ReasoningKind {
    if !flag {
        return ReasoningKind::None;
    }
    match family {
        WireProtocol::AnthropicMessages => ReasoningKind::Signed,
        _ if name_reasoning != ReasoningKind::None => name_reasoning,
        _ => ReasoningKind::Plaintext,
    }
}

/// LiteLLM USD 价**仅补种子缺失的子项**（input/output/cache 读写），不覆盖种子已有值；
/// 种子整条无价时直接采用 LiteLLM。provenance 保留基底（种子优先）。
fn merge_litellm_price(cap: &mut Capability, litellm: Option<&Pricing>) {
    let Some(ll) = litellm else {
        return;
    };
    match &mut cap.pricing {
        None => cap.pricing = Some(ll.clone()),
        Some(base) => {
            base.input = base.input.or(ll.input);
            base.output = base.output.or(ll.output);
            base.cache_read = base.cache_read.or(ll.cache_read);
            base.cache_write = base.cache_write.or(ll.cache_write);
            base.output_per_second = base.output_per_second.or(ll.output_per_second);
        }
    }
}

/// 国产原生官方刊例价（CNY，`NativeOfficial`）**整条**压过种子/LiteLLM 的 USD 价（跨币种不逐字段混；
/// 按 [`PriceProvenance::rank`](crate::pricing::PriceProvenance::rank) 取高者）。种子整条无价时直接采用原生价。
/// 人工 `override` 仍在其后应用、保持最高优先级。
fn merge_native_price(cap: &mut Capability, native: Option<&Pricing>) {
    let Some(n) = native else {
        return;
    };
    cap.pricing = Some(match &cap.pricing {
        Some(base) => Pricing::pick(base, n),
        None => n.clone(),
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pricing::{Currency, PriceProvenance};

    fn r() -> Resolver {
        Resolver::from_builtin().expect("内置种子应装配")
    }

    #[test]
    fn resolve_fills_pricing_seed_then_litellm_cache() {
        // 种子命中：models.dev cost 进 capability.pricing（USD 基底）。
        // 用 gpt-4o（有 USD 种子价、不在原生 RMB 表中）；deepseek 已被内置原生价压成 CNY，见 native_cny_price_beats_usd_seed。
        let m = r().resolve("openai", "gpt-4o");
        let p = m.capability.pricing.as_ref().expect("应填价格");
        assert!(p.input.is_some(), "models.dev 基底应有 input 价");
        assert_eq!(p.provenance, PriceProvenance::SeedModelsDev);
        assert_eq!(p.currency, Currency::Usd);
    }

    #[test]
    fn override_pricing_wins() {
        // 人工 override 的 RMB 刊例价应盖过/填入（Q4 国产原生价落点）。
        let overrides = Overrides::from_toml_str(
            r#"
            [[override]]
            provider_id = "x"
            model_id = "m"
            [override.pricing]
            currency = "cny"
            provenance = "native_official"
            input = 2.0
            output = 8.0
            "#,
        )
        .expect("override TOML 应解析");
        let m = r().with_overrides(overrides).resolve("x", "m");
        let p = m.capability.pricing.expect("override 应填价格");
        assert_eq!(p.currency, Currency::Cny);
        assert_eq!(p.provenance, PriceProvenance::NativeOfficial);
        assert_eq!(p.input, Some(2.0));
    }

    #[test]
    fn native_cny_price_beats_usd_seed() {
        // 原生 RMB 刊例价（NativeOfficial）应整条压过 models.dev 的 USD 种子价（跨币种不混）。
        let native = NativePriceTable::from_toml_str(
            r#"
            [[price]]
            provider = "deepseek"
            model = "deepseek-chat"
            currency = "cny"
            input = 3.33
            output = 13.0
            "#,
        )
        .expect("原生价表应解析");
        let m = r()
            .with_native_prices(native)
            .resolve("deepseek", "deepseek-chat");
        let p = m.capability.pricing.expect("应有价格");
        assert_eq!(p.currency, Currency::Cny, "原生 RMB 应压过 USD 种子价");
        assert_eq!(p.provenance, PriceProvenance::NativeOfficial);
        assert_eq!(p.input, Some(3.33), "整条来自原生表");
        assert_eq!(p.output, Some(13.0));
    }

    #[test]
    fn empty_provider_resolves_mimo_to_native_cny() {
        // 端到端复现 sink 路径：mimo 双 key 轮转 → single_provider_for 返 None → metering 以空串
        // provider 查价（sink.rs：resolve(provider="", model)）。内置价表的 provider="" 兜底须让空串
        // 归因整条压过 USD 种子、落 CNY——根治用户复报「mimo 双 key 时计费回落 USD」。
        for (model, want_in, want_out) in [("mimo-v2.5-pro", 3.0, 6.0), ("mimo-v2.5", 1.0, 2.0)] {
            let m = r().resolve("", model);
            let p = m
                .capability
                .pricing
                .unwrap_or_else(|| panic!("{model} 空串归因应有价（兜底命中）"));
            assert_eq!(
                p.currency,
                Currency::Cny,
                "{model} 空串归因应落 CNY 非 USD 种子"
            );
            assert_eq!(
                p.provenance,
                PriceProvenance::NativeOfficial,
                "{model} 应为原生官方价"
            );
            assert_eq!(p.input, Some(want_in), "{model} input 价应来自原生兜底");
            assert_eq!(p.output, Some(want_out));
        }
    }

    #[test]
    fn empty_provider_resolves_deepseek_flash_to_official_cny() {
        // deepseek-flash 三 provider 轮转归因落空 → 空串查价兜底。按官网当前模型名
        // 的闲时价 ¥1/¥4 计，高峰档由原生价表保留。验证落 CNY 官网价而非 USD 种子。
        let m = r().resolve("", "deepseek-flash");
        let p = m.capability.pricing.expect("空串归因应有价（兜底命中）");
        assert_eq!(p.currency, Currency::Cny, "应落 CNY 非 USD 种子");
        assert_eq!(p.provenance, PriceProvenance::NativeOfficial);
        assert_eq!(p.input, Some(1.0), "DeepSeek 官网 input ¥1");
        assert_eq!(p.output, Some(4.0), "DeepSeek 官网 output ¥4");
    }

    #[test]
    fn empty_provider_resolves_historical_deepseek_v4_flash_to_legacy_cny() {
        let m = r().resolve("", "deepseek-v4-flash");
        let p = m
            .capability
            .pricing
            .expect("历史 deepseek-v4-flash 应仍有空 provider 兜底价");
        assert_eq!(p.currency, Currency::Cny);
        assert_eq!(p.provenance, PriceProvenance::NativeOfficial);
        assert_eq!(p.input, Some(1.0));
        assert_eq!(p.output, Some(2.0));
    }

    #[test]
    fn relay_single_provider_falls_back_to_empty_key_native_price() {
        // 中转站（relay，如 nebula）单 provider 接入 → 路由 provider 名 = "nebula" ≠ 厂商 slug。
        // 具名键 ("nebula","glm-5.2") 必 miss；新加的空键回退须命中 ("","glm-5.2") 智谱原厂刊例价
        // （¥8/¥28），令计费 sink / 预算闸都查得到价（修复「新接入中转站模型无价撞预算闸」）。
        let m = r().resolve("nebula", "glm-5.2");
        let p = m
            .capability
            .pricing
            .expect("中转站单 provider 应经空键回退命中原厂价");
        assert_eq!(p.currency, Currency::Cny, "应落 CNY 原厂价");
        assert_eq!(p.provenance, PriceProvenance::NativeOfficial);
        assert_eq!(p.input, Some(8.0), "智谱 GLM-5.2 官网 input ¥8");
        assert_eq!(p.output, Some(28.0), "智谱 GLM-5.2 官网 output ¥28");
    }

    #[test]
    fn relay_single_provider_falls_back_to_empty_key_override_context() {
        // 中转站单 provider（provider="nebula"）→ override 具名键 miss → 空键回退命中 ("","qwen3.7-max")
        // 的上下文/最大输出覆写。证明「上下文信息」对中转站接入也生效（与 native price 空键回退对称）。
        let m = r().resolve("nebula", "qwen3.7-max");
        assert_eq!(
            m.capability.context_window,
            Some(1_000_000),
            "Qwen3.7-Max 1M 上下文应经空键 override 回退命中"
        );
        assert_eq!(m.capability.max_output, Some(65_536), "max_output 64K");
        // 价与上下文同源回退：input ¥12（原价）。
        let p = m.capability.pricing.expect("应有原厂价");
        assert_eq!(p.input, Some(12.0), "Qwen3.7-Max 原价 input ¥12");
    }

    #[test]
    fn snapshot_variants_inherit_base_official_price_end_to_end() {
        // 用户复报 2026-06-30：qwen3.7-max 日期/preview 快照经 qwen relay resolve 时应继承基名官网刊例价
        // （¥12/¥36），而非显示「—」。家族回退（剥后缀取基名）端到端通到 capability.pricing。
        for snap in [
            "qwen3.7-max-2026-05-17",
            "qwen3.7-max-2026-05-20",
            "qwen3.7-max-2026-06-08",
            "qwen3.7-max-preview",
        ] {
            let m = r().resolve("qwen", snap);
            let p = m
                .capability
                .pricing
                .unwrap_or_else(|| panic!("{snap} 应继承基名官网刊例价（家族回退）"));
            assert_eq!(p.currency, Currency::Cny, "{snap} 应落 CNY");
            assert_eq!(p.provenance, PriceProvenance::NativeOfficial);
            assert_eq!(
                (p.input, p.output),
                (Some(12.0), Some(36.0)),
                "{snap}: 须 == qwen3.7-max 官网 ¥12/¥36"
            );
        }
    }

    #[test]
    fn deepseek_v4_pro_via_relay_resolves_to_official_price() {
        // 用户复报 2026-06-30：deepseek-v4-pro 经 qwen 中转当主 provider → 具名键 ("qwen",…) miss，
        // 须经新加的空键兜底命中 DeepSeek 官网刊例价（闲时 ¥4.5/¥13.5），不再显「—」/计费回落。
        let m = r().resolve("qwen", "deepseek-v4-pro");
        let p = m
            .capability
            .pricing
            .expect("经 relay 应经空键兜底命中 DeepSeek 官网价");
        assert_eq!(p.currency, Currency::Cny, "应落 CNY");
        assert_eq!(p.provenance, PriceProvenance::NativeOfficial);
        assert_eq!(p.input, Some(4.5), "DeepSeek-V4-Pro 官网 input ¥4.5");
        assert_eq!(p.output, Some(13.5), "DeepSeek-V4-Pro 官网 output ¥13.5");
    }

    #[test]
    fn nvidia_resold_glm_resolves_to_cn_official_price() {
        // 用户拍板 2026-06-20 + 给的例子：z-ai/glm-5.1 走 NVIDIA 渠道单 provider 归因到 "nvidia"，
        // 按智谱 glm-5.1 国产官网价计（¥6/¥24），非 USD 种子/转售价。
        let m = r().resolve("nvidia", "z-ai/glm-5.1");
        let p = m.capability.pricing.expect("应有价（国产官网价命中）");
        assert_eq!(p.currency, Currency::Cny, "应落 CNY 非 USD");
        assert_eq!(p.provenance, PriceProvenance::NativeOfficial);
        assert_eq!(p.input, Some(6.0), "智谱 glm-5.1 国产 input ¥6");
        assert_eq!(p.output, Some(24.0), "智谱 glm-5.1 国产 output ¥24");
    }

    #[test]
    fn override_pricing_beats_native() {
        // 优先级：override（人工 / P3 闭环）> 原生官方 > 种子。
        let native = NativePriceTable::from_toml_str(
            r#"
            [[price]]
            provider = "deepseek"
            model = "deepseek-chat"
            currency = "cny"
            input = 3.0
            "#,
        )
        .expect("原生价表应解析");
        let ov = Overrides::from_toml_str(
            r#"
            [[override]]
            provider_id = "deepseek"
            model_id = "deepseek-chat"
            [override.pricing]
            currency = "cny"
            provenance = "closed_loop_probe"
            input = 9.99
            "#,
        )
        .expect("override 应解析");
        let m = r()
            .with_native_prices(native)
            .with_overrides(ov)
            .resolve("deepseek", "deepseek-chat");
        let p = m.capability.pricing.expect("应有价格");
        assert_eq!(p.input, Some(9.99), "override 应压过原生官方价");
        assert_eq!(p.provenance, PriceProvenance::ClosedLoopProbe);
        assert_eq!(m.source, Provenance::Override);
    }

    #[test]
    fn seed_hit_uses_modelsdev_flags_high_confidence() {
        let m = r().resolve("deepseek", "deepseek-reasoner");
        assert_eq!(m.source, Provenance::SeedModelsDev);
        assert_eq!(m.confidence, Confidence::High);
        assert!(m.capability.tools, "种子标 tool_call");
        assert_eq!(
            m.capability.reasoning,
            ReasoningKind::Plaintext,
            "deepseek(非 anthropic) reasoner → 明文"
        );
        assert!(m.protocols.contains(&WireProtocol::Chat));
        assert!(m.capability.context_window.is_some());
    }

    #[test]
    fn unknown_provider_embedding_falls_back_to_name_high() {
        let m = r().resolve("some-new-vendor", "text-embedding-3-large");
        assert!(m.protocols.contains(&WireProtocol::Embeddings));
        assert!(
            !m.protocols.contains(&WireProtocol::Chat),
            "纯 embedding 不应混入 Chat"
        );
        assert_eq!(m.source, Provenance::NameHeuristic);
        assert_eq!(m.confidence, Confidence::High);
    }

    #[test]
    fn unknown_chat_model_defaults_low() {
        let m = r().resolve("some-new-vendor", "mystery-model-7b");
        assert_eq!(m.protocols, BTreeSet::from([WireProtocol::Chat]));
        assert_eq!(m.source, Provenance::Default);
        assert_eq!(m.confidence, Confidence::Low);
        assert_eq!(m.capability.reasoning, ReasoningKind::None);
    }

    #[test]
    fn anthropic_family_unknown_thinking_model_is_signed() {
        // minimax-cn = anthropic 族（D0 实测 npm=@ai-sdk/anthropic）。未被种子覆盖的 thinking 名
        // → 名字分支：协议落 Anthropic、reasoning 归一为 Signed、来源 NameHeuristic。
        let m = r().resolve("minimax-cn", "zzz-thinking-probe");
        assert_eq!(
            m.protocols,
            BTreeSet::from([WireProtocol::AnthropicMessages])
        );
        assert_eq!(m.capability.reasoning, ReasoningKind::Signed);
        assert_eq!(m.source, Provenance::NameHeuristic);
    }

    #[test]
    fn litellm_adds_name_independent_responses_protocol() {
        // LiteLLM 的独有价值：名字看不出 Responses 支持，靠 mode/supported_endpoints 补出。
        // gpt-4.1（LiteLLM 标 /v1/responses，实测裸名 → {Chat, Responses}）→ resolve 后协议集应含 Responses。
        let m = r().resolve("openai", "gpt-4.1");
        assert!(
            m.protocols.contains(&WireProtocol::Responses),
            "LiteLLM 应为 gpt-4.1 补出 name-independent 的 Responses 协议: {:?}",
            m.protocols
        );
        assert!(m.protocols.contains(&WireProtocol::Chat));
    }

    #[test]
    fn override_wins_highest_priority() {
        // 人工 override 必须盖过种子（兜底种子错旗标）：强制 deepseek-reasoner vision=true + 指定协议集。
        let overrides = Overrides::from_toml_str(
            r#"
            [[override]]
            provider_id = "deepseek"
            model_id = "deepseek-reasoner"
            protocols = ["chat", "responses"]
            vision = true
            "#,
        )
        .expect("override TOML 应解析");
        let m = r()
            .with_overrides(overrides)
            .resolve("deepseek", "deepseek-reasoner");
        assert_eq!(m.source, Provenance::Override, "override 应成主导来源");
        assert_eq!(m.confidence, Confidence::High);
        assert!(m.capability.vision, "override 强制 vision=true（盖过种子）");
        assert_eq!(
            m.protocols,
            BTreeSet::from([WireProtocol::Chat, WireProtocol::Responses]),
            "override 指定的协议集应原样生效"
        );
    }

    #[test]
    fn no_override_leaves_result_untouched() {
        // 空 override（默认）不改变任何判定。
        let baseline = r().resolve("deepseek", "deepseek-reasoner");
        let with_empty = Resolver::from_builtin()
            .unwrap()
            .with_overrides(Overrides::default())
            .resolve("deepseek", "deepseek-reasoner");
        assert_eq!(baseline, with_empty);
    }

    /// 从一段 OpenRouter `/api/v1/models` body 建目录（测试用）。
    fn or_catalog(body: serde_json::Value) -> OpenRouterCatalog {
        OpenRouterCatalog::from_value(&body)
    }

    #[test]
    fn openrouter_fills_caps_when_seed_misses() {
        // 种子未知的 provider+model，但 OpenRouter 目录有 → 能力来自 OR（source=OpenRouter / Medium）。
        // 关键判别：context_window + tools 名字启发式**永不**赋值（恒 None / false），出现即证 OR 兜底生效。
        let cat = or_catalog(serde_json::json!({"data": [{
            "id": "ghost/zzz-mystery-7b",
            "context_length": 65536,
            "architecture": {"input_modalities": ["text", "image"]},
            "supported_parameters": ["tools", "reasoning"]
        }]}));
        let m = r()
            .with_openrouter(cat)
            .resolve("ghost-vendor", "zzz-mystery-7b");
        assert_eq!(
            m.source,
            Provenance::OpenRouter,
            "应以 OpenRouter 为主导来源"
        );
        assert_eq!(m.confidence, Confidence::Medium);
        assert!(m.capability.tools, "OR 标 tools（名字启发式不会赋 tools）");
        assert!(m.capability.vision, "OR 输入模态含 image → vision");
        assert_eq!(
            m.capability.context_window,
            Some(65536),
            "OR 补出上下文窗口"
        );
        assert_eq!(
            m.capability.reasoning,
            ReasoningKind::Plaintext,
            "OR reasoning_flag + 非 anthropic + 名字无载体 → 明文"
        );
    }

    #[test]
    fn seed_hit_wins_over_openrouter() {
        // 种子命中优先于 OpenRouter：即便 OR 给了相反旗标，仍以 vendored 种子为准（source=SeedModelsDev / High）。
        let cat = or_catalog(serde_json::json!({"data": [{
            "id": "deepseek/deepseek-reasoner", "supported_parameters": []  // OR 故意标无 tools
        }]}));
        let m = r()
            .with_openrouter(cat)
            .resolve("deepseek", "deepseek-reasoner");
        assert_eq!(m.source, Provenance::SeedModelsDev, "种子命中应盖过 OR");
        assert_eq!(m.confidence, Confidence::High);
        assert!(
            m.capability.tools,
            "应用种子的 tool_call=true，而非 OR 的空"
        );
    }

    #[test]
    fn openrouter_miss_falls_back_to_name_heuristic() {
        // OR 目录有内容但不含目标模型 → 回退名字启发式（行为同未挂 OR）。
        let cat = or_catalog(serde_json::json!({"data": [{"id": "x/unrelated"}]}));
        let m = r()
            .with_openrouter(cat)
            .resolve("ghost-vendor", "mystery-model-7b");
        assert_ne!(m.source, Provenance::OpenRouter, "未命中不应标 OpenRouter");
        assert_eq!(m.source, Provenance::Default, "无任何信号 → 默认 Chat/Low");
        assert_eq!(
            m.capability.context_window, None,
            "名字启发式不臆造上下文窗口"
        );
    }

    #[test]
    fn builtin_overrides_parse() {
        // 守卫：committed config/discovery/overrides.toml 必须能解析（数字正确性归人工闸，此处只验装配）。
        let o = Overrides::load_builtin().expect("内置覆盖表应能解析");
        // 国产上下文覆盖代表条目在位（2026-06-10 官网核对录入；误删/改键名此处会红）。
        for (provider, model, cw) in [
            ("xyminimax", "MiniMax-M3", 1_000_000_u32),
            ("xyminimax", "MiniMax-M2.7-highspeed", 204_800),
            ("deepseek", "deepseek-v4-flash", 1_000_000),
            // 商汤转售即 DeepSeek-V4-Flash 本体，沿用官方 1M（此前误录 256K，经运营方核实纠正）。
            ("sensenova", "deepseek-v4-flash", 1_000_000),
            ("mimo", "mimo-v2.5", 1_000_000),
            ("local-qwen", "qwen", 1_000_000),
        ] {
            let matched = o.matching(provider, model);
            let e = matched
                .last()
                .unwrap_or_else(|| panic!("覆盖表应含 {provider}/{model}"));
            assert_eq!(e.context_window, Some(cw), "{provider}/{model} 上下文");
            assert!(e.max_output.is_some(), "{provider}/{model} 应有 max_output");
        }
    }

    #[test]
    fn from_builtin_applies_builtin_overrides() {
        // from_builtin 须挂载内置覆盖表：种子缺位的国产模型经 override 拿到上下文（修「ctx=— 」展示缺口）。
        let r = Resolver::from_builtin().expect("内置装配应成功");
        let m = r.resolve("mimo", "mimo-v2.5");
        assert_eq!(
            m.source,
            Provenance::Override,
            "override 应为最高优先级来源"
        );
        assert_eq!(m.capability.context_window, Some(1_000_000));
        assert_eq!(m.capability.max_output, Some(131_072));
        // override 只覆写显式字段：原生 RMB 价仍由 native_prices 提供、不被清掉。
        let p = m.capability.pricing.expect("mimo-v2.5 应有原生 RMB 价");
        assert_eq!(p.input, Some(1.0));
    }

    /// 守卫：`sensenova-6.8-flash-lite`（2026-08-11 商汤把 Token Plan 的 flash-lite 从 6.7 换成 6.8）
    /// 在**chat 主链和 anthropic 轮换槽两侧**都得拿到窗口 + 价。6.7→6.8 是换族不是换快照后缀，
    /// `price_for_family` 的基名剥离救不了；种子库（models.dev/LiteLLM）零商汤条目也兜不住 →
    /// 只录具名 `sensenova` 键的话，六把 `sensenovaN-anthropic` 槽全落空 → 控制台显「缺价/缺上下文」、
    /// 有预算的 org 撞预算闸 402（BlockUnpriced）。此测钉死空键兜底在位。
    #[test]
    fn builtin_sensenova_68_flash_lite_priced_and_sized_across_rotation_slots() {
        let r = Resolver::from_builtin().expect("内置装配应成功");
        // chat 基名的单 provider + `#anthropic` 变体的轮换槽（首槽与末槽取样）。
        for provider in ["sensenova", "sensenova-anthropic", "sensenova5-anthropic"] {
            let m = r.resolve(provider, "sensenova-6.8-flash-lite");
            assert_eq!(
                m.capability.context_window,
                Some(262_144),
                "{provider}: 应沿用 6.7 Flash-Lite 的 256K 窗口"
            );
            assert_eq!(
                m.capability.max_output,
                Some(65_536),
                "{provider}: 最大输出"
            );
            // 多模态须显式覆写才立得住：`flash-lite` 不匹配名字启发式的多模态信号、商汤又无种子条目，
            // 漏了这条 override 就落默认 false，目录把多模态模型显示成纯文本（codex review #519 catch）。
            assert!(
                m.capability.vision,
                "{provider}: 8-11 通稿明列原生多模态（文本/图像/图表/文档/视频/应用界面）"
            );
            let p = m
                .capability
                .pricing
                .unwrap_or_else(|| panic!("{provider}: 缺价会被预算闸判 BlockUnpriced → 402"));
            assert_eq!(p.currency, Currency::Cny, "{provider}: 商汤按人民币口径");
            // 0 元是「有价」不是「无价」：预算闸/计量看 `is_some()` 而非数值。
            assert_eq!(
                (p.input, p.output),
                (Some(0.0), Some(0.0)),
                "{provider}: Token Plan 公测免费，录 0 价（≠ 缺价 NULL）"
            );
        }
    }

    // ───────────────── A2：reasoning_replay 覆写 → 运行期 strip 决策 ─────────────────

    #[test]
    fn override_reasoning_replay_drives_strip_decision() {
        use fflocore_ir::reasoning::StripDecision;
        // glm-zero-mystery：名字模式表落默认 StripAll；overrides.toml 一条 replay 覆写即可改运行期行为（不改代码）。
        let overrides = Overrides::from_toml_str(
            r#"
[[override]]
provider_id = "zhipu"
model_id = "glm-zero-mystery"
reasoning = "plaintext"
reasoning_replay = "keep"
"#,
        )
        .expect("解析");
        let r = Resolver::from_builtin()
            .expect("种子")
            .with_overrides(overrides);
        assert_eq!(
            r.strip_decision_for("glm-zero-mystery"),
            Some(StripDecision::Keep),
            "覆写命中 → 决策来自 overrides.toml"
        );
        assert_eq!(
            r.strip_decision_for("glm-unlisted"),
            None,
            "无覆写 → None（调用方回退名字模式表，未知模型保持 StripAll 安全态）"
        );
        // capability 字段同步带上 replay（admin 目录展示与运行期决策同源）。
        let m = r.resolve("zhipu", "glm-zero-mystery");
        assert_eq!(m.capability.reasoning_replay, Some(ReplayBehavior::Keep));
        assert_eq!(m.capability.reasoning, ReasoningKind::Plaintext);
    }

    #[test]
    fn builtin_replay_covers_dated_deepseek_but_not_claude_alias() {
        use fflocore_ir::reasoning::StripDecision;
        // dev 活配置路由的 -0731 日期后缀（MATRIX/种子之外，缺口守卫看不见）：运行期 alias 键 +
        // 目录 upstream 名键都必须显式覆写。2026-08-23 由 strip_text 翻面为 keep——DeepSeek V4 的
        // thinking 模式**要求**多轮回传 reasoning_content（官方端点实测 400），与 R1 范式相反。
        let r = Resolver::from_builtin().expect("内置装配");
        for key in [
            "deepseek-v4-flash-0731",
            "deepseek-ai/deepseek-v4-flash-0731",
        ] {
            assert_eq!(
                r.strip_decision_for(key),
                Some(StripDecision::Keep),
                "{key} 应有显式 keep 覆写（overrides.toml A2 段）"
            );
        }
        // claude-sonnet-5 别名**刻意无覆写**：replay 键 model-only，prod 同名指真 Anthropic（签名
        // thinking 须回传），靠名字模式表 claude 规则（KeepWithSignature）对 prod/dev 两环境同时成立。
        // 若此断言变红：先读 overrides.toml DeepSeek 家族段的 ⚠️ 注释再决定是否真要加条目。
        assert_eq!(
            r.strip_decision_for("claude-sonnet-5"),
            None,
            "claude-sonnet-5 不应有 model-only replay 覆写（会破坏 prod 真 Anthropic 语义）"
        );
    }

    #[test]
    fn replay_behavior_maps_exhaustively_to_strip_decision() {
        use fflocore_ir::reasoning::StripDecision;
        // TOML 词汇 → 运行期决策词汇的映射逐臂锁死（漂移即编译错/测试红）。
        assert_eq!(ReplayBehavior::Keep.to_strip(), StripDecision::Keep);
        assert_eq!(
            ReplayBehavior::StripText.to_strip(),
            StripDecision::StripText
        );
        assert_eq!(ReplayBehavior::StripAll.to_strip(), StripDecision::StripAll);
        assert_eq!(
            ReplayBehavior::KeepSigned.to_strip(),
            StripDecision::KeepWithSignature
        );
    }

    #[test]
    fn builtin_replay_covers_lowercase_minimax_alias_and_qwen38_max() {
        use fflocore_ir::reasoning::StripDecision;
        // dev 活配置运行期键是**全小写** `minimax-m3`（≠ 官方名 MiniMax-M3 大小写），NIM 托管名
        // `minimaxai/minimax-m3` 又是第三个字节串——replay 查询字节精确、不走别名继承，三键都须显式
        // keep（MiniMax M 系 interleaved thinking 官方要求跨轮回传，落默认 StripAll = 反向剥净）。
        let r = Resolver::from_builtin().expect("内置装配");
        for key in ["minimax-m3", "minimaxai/minimax-m3", "MiniMax-M3"] {
            assert_eq!(
                r.strip_decision_for(key),
                Some(StripDecision::Keep),
                "{key} 应有显式 keep 覆写（overrides.toml A2/国产 ctx 段）"
            );
        }
        // qwen3.8-max：名字模式表 `-max` 后缀规则是 DeepSeek thinking 轨、会把它误判 Keep——
        // 显式 strip_text 压过（Qwen DashScope 范式 reasoning_content 多轮不回传）。
        assert_eq!(
            r.strip_decision_for("qwen3.8-max"),
            Some(StripDecision::StripText),
            "qwen3.8-max 应显式 strip_text（否则骑 -max 后缀规则误判 Keep）"
        );
    }

    /// **overlay 是叠在内置之上的一层**（2026-10-02 修复）：overlay 的同键 override 只覆盖它**声明了**的
    /// 字段，没声明的沿用内置那条——不再「取第一条整条顶掉」。
    ///
    /// 踩到的形态：运行期 overlay 有一条 `("", "deepseek-flash")` 只补窗口/输出；旧语义下它把内置层
    /// （`config/discovery/overrides.toml`）同键条目的 `vision = true` 静默抹掉 ⇒ `/v1/models` 里
    /// deepseek-flash 一直不是识图模型（下游据此判「不是识图模型，不能继续」）。
    #[test]
    fn overlay_override_layers_onto_builtin_fields() {
        use crate::ModelLibraryOverlay;

        let base = r();
        assert!(
            base.resolve("", "deepseek-flash").capability.vision,
            "内置层（overrides.toml）应已声明 deepseek-flash 支持图片输入"
        );

        let overlay = ModelLibraryOverlay::from_toml_str(
            r#"
[[override]]
provider_id = ""
model_id = "deepseek-flash"
context_window = 123_456
"#,
        )
        .expect("overlay 应能解析");

        let merged = base.with_overlay(overlay);
        let cap = merged.resolve("", "deepseek-flash").capability;
        assert_eq!(
            cap.context_window,
            Some(123_456),
            "overlay 声明的字段应生效（高优先级覆盖内置的 1_000_000）"
        );
        assert!(
            cap.vision,
            "overlay **没声明**的字段须沿用内置那条——这正是本条钉住的语义"
        );
        assert_eq!(
            cap.max_output,
            Some(384_000),
            "同理：overlay 没写 max_output，内置的 384000 应保留"
        );
    }

    /// 叠加不改优先级：具名条目压过空键兜底条目；且 overlay 的**显式 `false`** 能压过内置的 `true`
    /// ——覆盖是「谁声明谁说了算」，不是「谁先谁说了算」。
    #[test]
    fn overlay_layering_keeps_provider_precedence_and_explicit_false() {
        use crate::ModelLibraryOverlay;

        let base = r();
        // 具名 > 兜底：兜底条目说 vision=false、具名条目说 true ⇒ 具名胜（空键组先 apply，具名后覆盖）。
        let overlay = ModelLibraryOverlay::from_toml_str(
            r#"
[[override]]
provider_id = ""
model_id = "deepseek-flash"
vision = false

[[override]]
provider_id = "deepseek"
model_id = "deepseek-flash"
vision = true
"#,
        )
        .expect("overlay 应能解析");
        assert!(
            base.with_overlay(overlay)
                .resolve("deepseek", "deepseek-flash")
                .capability
                .vision,
            "具名条目优先级高于空键兜底条目"
        );

        // 反向：只有兜底条目、它显式给 false ⇒ 压过内置的 true（显式否定必须表达得出来）。
        let overlay2 = ModelLibraryOverlay::from_toml_str(
            r#"
[[override]]
provider_id = ""
model_id = "deepseek-flash"
vision = false
"#,
        )
        .expect("overlay 应能解析");
        assert!(
            !r().with_overlay(overlay2)
                .resolve("deepseek", "deepseek-flash")
                .capability
                .vision,
            "overlay 显式 vision = false 应压过内置的 true"
        );
    }
}
