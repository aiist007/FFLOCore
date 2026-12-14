//! 离线种子能力库 —— 解析 vendored `models.dev/api.json`（MIT）。
//!
//! models.dev 是**主源**：每 provider 自带 `api`(base_url) + `npm`(协议族) + `env`(key 变量)，并对每个模型给
//! `attachment`(=vision) / `reasoning` / `tool_call` / `modalities` / `limit` 等旗标（D0 实测 100% 覆盖核心字段）。
//! 据此可**零网络**为已知模型出「provider 端点 + 模型能力」种子（见 docs/discovery-d0-spike.md）。
//!
//! 边界：本模块只读内置快照、产中立结构，不触网、不依赖 tensorzero。LiteLLM 增强（embedding `mode` + token 上限）
//! 与定时同步上游 blob 留后续子卡 / D4。

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::pricing::{Currency, PriceProvenance, PriceTier, Pricing};
use crate::protocol::WireProtocol;

/// vendored models.dev 全量快照（MIT，2026-06-10 取自 <https://models.dev/api.json>，逐字未改）。
const MODELSDEV_JSON: &str = include_str!("../data/models.dev.json");

// ───────────────────────── models.dev 线结构（只取所需，余者 serde 忽略） ─────────────────────────

#[derive(Debug, Deserialize)]
struct MdProvider {
    #[serde(default)]
    npm: Option<String>,
    #[serde(default)]
    api: Option<String>,
    #[serde(default)]
    env: Vec<String>,
    #[serde(default)]
    models: BTreeMap<String, MdModel>,
}

#[derive(Debug, Deserialize)]
struct MdModel {
    #[serde(default)]
    family: Option<String>,
    #[serde(default)]
    attachment: bool,
    #[serde(default)]
    reasoning: bool,
    #[serde(default)]
    tool_call: bool,
    #[serde(default)]
    modalities: MdModalities,
    #[serde(default)]
    limit: MdLimit,
    #[serde(default)]
    cost: Option<MdCost>,
}

#[derive(Debug, Default, Deserialize)]
struct MdModalities {
    #[serde(default)]
    input: Vec<String>,
    #[serde(default)]
    output: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
struct MdLimit {
    #[serde(default)]
    context: Option<u64>,
    #[serde(default)]
    output: Option<u64>,
}

/// models.dev `cost` 块（USD/百万 token）。字段名实测：`input`/`output`/`cache_read`/`cache_write`（无单数 `cache`）。
#[derive(Debug, Default, Deserialize)]
struct MdCost {
    #[serde(default)]
    input: Option<f64>,
    #[serde(default)]
    output: Option<f64>,
    #[serde(default)]
    cache_read: Option<f64>,
    #[serde(default)]
    cache_write: Option<f64>,
    #[serde(default)]
    tiers: Vec<MdCostTier>,
    #[serde(default)]
    context_over_200k: Option<MdPrice>,
}

#[derive(Debug, Default, Deserialize)]
struct MdCostTier {
    #[serde(default)]
    input: Option<f64>,
    #[serde(default)]
    output: Option<f64>,
    #[serde(default)]
    cache_read: Option<f64>,
    #[serde(default)]
    tier: Option<MdTierKind>,
}

#[derive(Debug, Default, Deserialize)]
struct MdTierKind {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    size: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
struct MdPrice {
    #[serde(default)]
    input: Option<f64>,
    #[serde(default)]
    output: Option<f64>,
    #[serde(default)]
    cache_read: Option<f64>,
}

fn context_price_tiers(c: &MdCost) -> Vec<PriceTier> {
    let mut tiers = c
        .tiers
        .iter()
        .filter_map(|tier| {
            let meta = tier.tier.as_ref()?;
            if meta.kind.as_deref() != Some("context") {
                return None;
            }
            let size = meta.size?;
            (size > 0).then(|| PriceTier {
                kind: format!("context_gt_{size}"),
                input: tier.input,
                output: tier.output,
                cache_read: tier.cache_read,
                multiplier: None,
            })
        })
        .collect::<Vec<_>>();

    // Older models.dev records exposed only this convenience field. Keep it as a
    // compatibility fallback, while preferring the precise `tiers[]` entries.
    if tiers.is_empty()
        && let Some(price) = &c.context_over_200k
    {
        tiers.push(PriceTier {
            kind: "context_gt_200000".to_string(),
            input: price.input,
            output: price.output,
            cache_read: price.cache_read,
            multiplier: None,
        });
    }
    tiers
}

// ───────────────────────── 内部种子表 ─────────────────────────

/// 一个 provider 的端点种子（来自 models.dev 的 `api`/`npm`/`env`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderSeed {
    /// 主端点 base_url（含后缀，如 `.../compatible-mode/v1` 或 `.../anthropic/v1`）。
    pub base_url: Option<String>,
    /// 由 `npm` 映射的主协议族。
    pub protocol_family: WireProtocol,
    /// 凭证 env 变量名（如 `DASHSCOPE_API_KEY`）。
    pub env_keys: Vec<String>,
}

/// 一个模型的能力种子（接近 models.dev 原始旗标；最终 `ReasoningKind` 由 resolver 结合 provider/名字定）。
#[derive(Debug, Clone, PartialEq)]
pub struct ModelSeed {
    pub tool_call: bool,
    /// `attachment` = 支持附件（图片/文件）输入 ≈ vision。
    pub attachment: bool,
    /// 是否 reasoning 模型（载体 kind 由 resolver 定）。
    pub reasoning_flag: bool,
    pub modalities_in: Vec<String>,
    pub modalities_out: Vec<String>,
    pub context_window: Option<u32>,
    pub max_output: Option<u32>,
    /// 模型族（如 `deepseek-thinking`），保留供后续细化。
    pub family: Option<String>,
    /// 价格（models.dev `cost`，USD/百万 token，逐字映射不换算）；无 cost 留 `None`。
    pub pricing: Option<Pricing>,
}

/// 离线种子库（models.dev 主源）。键：provider_id；模型键：(provider_id, model_id)。
#[derive(Debug, Clone, Default)]
pub struct SeedLibrary {
    providers: BTreeMap<String, ProviderSeed>,
    models: BTreeMap<(String, String), ModelSeed>,
}

impl SeedLibrary {
    /// 解析内置 vendored models.dev 快照。失败 = vendored 数据损坏（应在 CI 测试中暴露，非运行期热路径）。
    pub fn load_builtin() -> Result<Self, serde_json::Error> {
        Self::parse_modelsdev(MODELSDEV_JSON)
    }

    fn parse_modelsdev(json: &str) -> Result<Self, serde_json::Error> {
        let raw: BTreeMap<String, MdProvider> = serde_json::from_str(json)?;
        let mut providers = BTreeMap::new();
        let mut models = BTreeMap::new();
        for (pid, p) in raw {
            let protocol_family = p
                .npm
                .as_deref()
                .map(protocol_family_from_npm)
                .unwrap_or(WireProtocol::Chat);
            for (mid, m) in p.models {
                let pricing = m.cost.as_ref().and_then(usd_pricing_from_cost);
                models.insert(
                    (pid.clone(), mid),
                    ModelSeed {
                        tool_call: m.tool_call,
                        attachment: m.attachment,
                        reasoning_flag: m.reasoning,
                        modalities_in: m.modalities.input,
                        modalities_out: m.modalities.output,
                        // context=0 视为「无窗口/数据缺失」→ None（图像/音频生成类在 models.dev 常标
                        // limit.context=0，无文本上下文窗口；展示为「—」而非误导的「0」）。
                        context_window: m
                            .limit
                            .context
                            .filter(|&c| c > 0)
                            .and_then(|c| u32::try_from(c).ok()),
                        max_output: m.limit.output.and_then(|c| u32::try_from(c).ok()),
                        family: m.family,
                        pricing,
                    },
                );
            }
            providers.insert(
                pid,
                ProviderSeed {
                    base_url: p.api,
                    protocol_family,
                    env_keys: p.env,
                },
            );
        }
        Ok(Self { providers, models })
    }

    /// 查 provider 端点种子。
    pub fn provider(&self, provider_id: &str) -> Option<&ProviderSeed> {
        self.providers.get(provider_id)
    }

    /// 查 (provider, model) 能力种子。
    pub fn model(&self, provider_id: &str, model_id: &str) -> Option<&ModelSeed> {
        self.models
            .get(&(provider_id.to_string(), model_id.to_string()))
    }

    /// 列某 provider 的全部模型 id（字典序，`models` 为 BTreeMap 故天然有序）。
    /// 供「模型目录」按厂商展开全量阵容（区别 [`Self::model`] 单点查）；provider 无模型 → 空 Vec。
    pub fn models_for(&self, provider_id: &str) -> Vec<String> {
        self.models
            .keys()
            .filter(|(p, _)| p == provider_id)
            .map(|(_, m)| m.clone())
            .collect()
    }

    pub fn provider_count(&self) -> usize {
        self.providers.len()
    }

    pub fn model_count(&self) -> usize {
        self.models.len()
    }
}

/// models.dev `npm` → 主协议族。`anthropic` 先判（含 `google-vertex/anthropic`）；`google` → Gemini；余 → Chat。
pub fn protocol_family_from_npm(npm: &str) -> WireProtocol {
    let n = npm.to_ascii_lowercase();
    if n.contains("anthropic") {
        WireProtocol::AnthropicMessages
    } else if n.contains("google") {
        WireProtocol::Gemini
    } else {
        WireProtocol::Chat
    }
}

/// models.dev `cost`（USD/百万 token）→ `Pricing`；全空（无任何价位）返回 `None`，避免造空壳价。
fn usd_pricing_from_cost(c: &MdCost) -> Option<Pricing> {
    let tiers = context_price_tiers(c);
    if c.input.is_none() && c.output.is_none() && c.cache_read.is_none() && c.cache_write.is_none()
    {
        return None;
    }
    Some(Pricing {
        currency: Currency::Usd,
        provenance: PriceProvenance::SeedModelsDev,
        input: c.input,
        output: c.output,
        cache_read: c.cache_read,
        cache_write: c.cache_write,
        tiers,
        ..Pricing::default()
    })
}

#[cfg(test)]
mod tests {
    //! 直接解析 vendored models.dev 全量快照（真集成测试，证明 serde 类型覆盖真实数据）。
    use super::*;

    fn lib() -> SeedLibrary {
        SeedLibrary::load_builtin().expect("vendored models.dev/api.json 应能解析")
    }

    #[test]
    fn builtin_parses_full_snapshot() {
        let l = lib();
        // D0 实测 139 providers / 5015 模型；放宽阈值防上游微增减导致脆测。
        assert!(
            l.provider_count() >= 130,
            "providers={}",
            l.provider_count()
        );
        assert!(l.model_count() >= 5000, "models={}", l.model_count());
    }

    #[test]
    fn xiaomi_token_plan_endpoint_is_seeded() {
        // 用户举例的 MiMo token-plan：models.dev 已 seed base_url + env + 协议族。
        let p = lib()
            .provider("xiaomi-token-plan-sgp")
            .expect("应含 xiaomi-token-plan-sgp")
            .clone();
        assert_eq!(
            p.base_url.as_deref(),
            Some("https://token-plan-sgp.xiaomimimo.com/v1")
        );
        assert_eq!(p.protocol_family, WireProtocol::Chat); // openai-compatible
        assert!(p.env_keys.iter().any(|k| k == "XIAOMI_API_KEY"));
    }

    #[test]
    fn minimax_is_anthropic_family() {
        // npm=@ai-sdk/anthropic → 国产 Anthropic 兼容端点真实存在。
        assert_eq!(
            lib()
                .provider("minimax-cn")
                .expect("minimax-cn")
                .protocol_family,
            WireProtocol::AnthropicMessages
        );
    }

    #[test]
    fn npm_family_mapping() {
        assert_eq!(
            protocol_family_from_npm("@ai-sdk/openai-compatible"),
            WireProtocol::Chat
        );
        assert_eq!(
            protocol_family_from_npm("@ai-sdk/anthropic"),
            WireProtocol::AnthropicMessages
        );
        assert_eq!(
            protocol_family_from_npm("@ai-sdk/google"),
            WireProtocol::Gemini
        );
        // google-vertex/anthropic：anthropic 先判（Claude-on-Vertex）。
        assert_eq!(
            protocol_family_from_npm("@ai-sdk/google-vertex/anthropic"),
            WireProtocol::AnthropicMessages
        );
    }

    #[test]
    fn deepseek_reasoner_flags_seeded() {
        let m = lib()
            .model("deepseek", "deepseek-reasoner")
            .expect("应含 deepseek/deepseek-reasoner")
            .clone();
        assert!(m.reasoning_flag, "deepseek-reasoner 应标 reasoning");
        assert!(m.tool_call, "deepseek-reasoner 应支持 tool_call");
        assert!(m.context_window.is_some(), "应有上下文窗口");
    }

    #[test]
    fn modelsdev_seed_carries_usd_price() {
        let m = lib()
            .model("deepseek", "deepseek-chat")
            .expect("应含 deepseek/deepseek-chat")
            .clone();
        let p = m
            .pricing
            .as_ref()
            .expect("models.dev deepseek-chat 应带 cost→pricing");
        assert_eq!(p.currency, Currency::Usd);
        assert_eq!(p.provenance, PriceProvenance::SeedModelsDev);
        // models.dev cost 已是 USD/百万 token，逐字映射不换算。
        // cache_read 0.028→0.0028：2026-06-10 快照刷新,上游修正(与 DeepSeek 官方 ¥0.02/M≈$0.0028/M 一致)。
        assert_eq!(p.input, Some(0.14));
        assert_eq!(p.output, Some(0.28));
        assert_eq!(p.cache_read, Some(0.0028));
    }

    #[test]
    fn modelsdev_seed_preserves_context_price_tiers() {
        let m = lib()
            .model("google", "gemini-2.5-pro")
            .expect("应含 google/gemini-2.5-pro")
            .clone();
        let p = m
            .pricing
            .as_ref()
            .expect("Gemini 长上下文模型应带 cost→pricing");

        assert_eq!(p.tiers.len(), 1);
        assert_eq!(p.tiers[0].kind, "context_gt_200000");
        assert_eq!(p.tiers[0].input, Some(2.5));
        assert_eq!(p.tiers[0].output, Some(15.0));
        assert_eq!(p.tiers[0].cache_read, Some(0.25));
    }

    #[test]
    fn modelsdev_seed_rejects_context_tiers_without_base_price() {
        let cost = MdCost {
            tiers: vec![MdCostTier {
                input: Some(2.5),
                output: Some(15.0),
                cache_read: Some(0.25),
                tier: Some(MdTierKind {
                    kind: Some("context".to_string()),
                    size: Some(200_000),
                }),
            }],
            ..MdCost::default()
        };

        assert!(
            usd_pricing_from_cost(&cost).is_none(),
            "context tier 只能覆盖基价，不能单独使 token 价格可用"
        );
    }
}
