//! LiteLLM `model_prices_and_context_window.json` 增强（MIT）。
//!
//! **唯一价值**：name-independent 的 **Responses / Embeddings 协议**信号。models.dev 给能力旗标，模型名给 embedding-ish
//! 提示，但「某模型是否支持 Responses API / 是否 embedding 端点」只有 LiteLLM 的 `mode` + `supported_endpoints` 直说
//! （D0 实测：mode responses 80 / embedding 118；endpoint /v1/responses 159 / /v1/embeddings 3）。
//!
//! 鲁棒性：顶层含脏条目（`sample_spec`、`mode` 占位串如 "one of: chat, embedding,…"）→ 逐条 tolerant 解析、跳过无法解析者。

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;

use crate::pricing::{Currency, PriceProvenance, Pricing};
use crate::protocol::WireProtocol;

/// vendored LiteLLM model_prices 快照（MIT，2026-06-03，逐字未改）。
const LITELLM_JSON: &str = include_str!("../data/litellm_model_prices.json");

#[derive(Debug, Deserialize)]
struct LlEntry {
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    supported_endpoints: Vec<String>,
}

/// 按**裸模型名**索引的协议提示（来自 LiteLLM `mode` + `supported_endpoints`）。
#[derive(Debug, Clone, Default)]
pub struct LitellmEnrichment {
    protocols: BTreeMap<String, BTreeSet<WireProtocol>>,
    /// 按裸名索引的 USD 价格提示（per-token × 1e6 → 每百万 token）。
    ///
    /// `bool` = 该价是否来自**一方裸键**（LiteLLM 键无 `provider/` 前缀）。多条键塌缩到同一裸名时
    /// 用它做优先级仲裁，见 [`Self::parse`] 的选取规则。
    prices: BTreeMap<String, (bool, Pricing)>,
}

impl LitellmEnrichment {
    /// 解析内置 vendored LiteLLM 快照。
    pub fn load_builtin() -> Result<Self, serde_json::Error> {
        Self::parse(LITELLM_JSON)
    }

    fn parse(json: &str) -> Result<Self, serde_json::Error> {
        let raw: BTreeMap<String, serde_json::Value> = serde_json::from_str(json)?;
        let mut protocols: BTreeMap<String, BTreeSet<WireProtocol>> = BTreeMap::new();
        let mut prices: BTreeMap<String, (bool, Pricing)> = BTreeMap::new();
        for (name, val) in raw {
            if name == "sample_spec" {
                continue; // 文档占位条目，非真实模型。
            }
            // 价格：从原始 Value 逐字段 tolerant 抽取（string/缺失 → None），与协议解析解耦，
            // 避免某条 cost 类型异常拖垮其协议提示。
            //
            // ★选取规则：**一方裸键优先**。同一裸名常有多条 LiteLLM 键，价格并不相同——
            // 例如 `gpt-5.6-luna`=$0.20/$1.20（OpenAI 官网刊例价）vs `azure/us/gpt-5.6-luna`、
            // `azure/eu/gpt-5.6-luna`=$0.22/$1.32（Azure 区域渠道价，1.1× 溢价）。带 `provider/`
            // 前缀的是**云市场 / 中转 / 区域渠道**报价，与本项目计价口径①「按原厂官网刊例价计费、
            // 与实际渠道无关」冲突，只能作**兜底**。
            //
            // ⚠️ 修此之前用的是 `or_insert`（同裸名首条胜）。因 `raw` 是 `BTreeMap`，"首条" 实为
            // **键字典序最小者**——`azure/eu/… < azure/… < azure/us/… < gpt-5.6-luna`，于是稳定地
            // 挑中区域溢价档、系统性多收。且该顺序**随上游增删键而漂移**：新增一个排序更靠前的
            // 渠道键就会静默换价，没有任何信号。故此处必须按语义仲裁，不能靠顺序。
            if let Some(p) = litellm_pricing(&val) {
                // 一方裸键 = 不含 `/`（`bedrock_mantle/openai.x` 之类前缀键塌缩后是另一个裸名，
                // 天然不与 `x` 冲突，不受本规则影响）。
                let first_party = !name.contains('/');
                match prices.entry(bare_name(&name)) {
                    std::collections::btree_map::Entry::Vacant(slot) => {
                        slot.insert((first_party, p));
                    }
                    std::collections::btree_map::Entry::Occupied(mut slot) => {
                        // 仅「裸键夺渠道键」这一种升级；裸键之间 / 渠道键之间保持既有的字典序首条胜
                        // （无语义可依时保持稳定，避免引入新的顺序敏感性）。
                        if first_party && !slot.get().0 {
                            slot.insert((true, p));
                        }
                    }
                }
            }
            // tolerant：解析失败（字段类型异常 / 占位串）即跳过该条，不影响整体。
            let Ok(entry) = serde_json::from_value::<LlEntry>(val) else {
                continue;
            };
            let mut set = BTreeSet::new();
            // mode 主判（白名单清洗，忽略脏占位串）。
            match entry.mode.as_deref() {
                Some("embedding") => {
                    set.insert(WireProtocol::Embeddings);
                }
                Some("responses") => {
                    set.insert(WireProtocol::Responses);
                }
                Some("chat") => {
                    set.insert(WireProtocol::Chat);
                }
                _ => {}
            }
            // supported_endpoints 补充。
            for ep in &entry.supported_endpoints {
                match ep.as_str() {
                    "/v1/responses" => {
                        set.insert(WireProtocol::Responses);
                    }
                    "/v1/embeddings" => {
                        set.insert(WireProtocol::Embeddings);
                    }
                    "/v1/chat/completions" => {
                        set.insert(WireProtocol::Chat);
                    }
                    _ => {}
                }
            }
            if !set.is_empty() {
                // 同一裸名可能来自多条 LiteLLM 键（azure/x、x、azure_ai/x…）→ **并集**，勿覆盖
                // （否则后处理的 chat-only 条目会抹掉前面带 responses 的提示）。
                protocols.entry(bare_name(&name)).or_default().extend(set);
            }
        }
        Ok(Self { protocols, prices })
    }

    /// 查某模型名的协议提示（裸名、大小写不敏感匹配）。
    pub fn protocols_for(&self, model_id: &str) -> Option<&BTreeSet<WireProtocol>> {
        self.protocols.get(&bare_name(model_id))
    }

    /// 查某模型名的 USD 价格提示（裸名、大小写不敏感）。供 resolver 在种子缺价/缺 cache 时补缺。
    /// 同裸名多键时返回**一方裸键**那份（厂商官网刊例价），无裸键才回落渠道键——见 [`Self::parse`]。
    pub fn price_for(&self, model_id: &str) -> Option<&Pricing> {
        self.prices.get(&bare_name(model_id)).map(|(_, p)| p)
    }

    pub fn len(&self) -> usize {
        self.protocols.len()
    }

    pub fn is_empty(&self) -> bool {
        self.protocols.is_empty()
    }
}

/// 去掉 `provider/` 前缀（LiteLLM 键有时带，如 `deepseek/deepseek-chat`、`azure/gpt-4o`）并小写化。
fn bare_name(name: &str) -> String {
    name.rsplit('/').next().unwrap_or(name).to_ascii_lowercase()
}

/// 从 LiteLLM 原始条目抽 USD 价（per-token → 每百万 token，×1e6）；逐字段 `as_f64` tolerant，
/// 无任何价位返回 `None`（不造空壳价）。
fn litellm_pricing(val: &serde_json::Value) -> Option<Pricing> {
    let per_m = |k: &str| {
        val.get(k)
            .and_then(serde_json::Value::as_f64)
            .map(|v| v * 1_000_000.0)
    };
    let input = per_m("input_cost_per_token");
    let output = per_m("output_cost_per_token");
    let cache_read = per_m("cache_read_input_token_cost");
    let cache_write = per_m("cache_creation_input_token_cost");
    // 生成类按秒价（ADR 0017 D4）：LiteLLM 直接给「每秒 USD」（如 Veo `output_cost_per_second: 0.4`），
    // 单位即每秒、**不** ×1e6（与 per-token 价的归一不同）。视频标的无 token 价，仅此项有值。
    let output_per_second = val
        .get("output_cost_per_second")
        .and_then(serde_json::Value::as_f64);
    if input.is_none()
        && output.is_none()
        && cache_read.is_none()
        && cache_write.is_none()
        && output_per_second.is_none()
    {
        return None;
    }
    Some(Pricing {
        currency: Currency::Usd,
        provenance: PriceProvenance::SeedLiteLlm,
        input,
        output,
        cache_read,
        cache_write,
        output_per_second,
        ..Pricing::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enr() -> LitellmEnrichment {
        LitellmEnrichment::load_builtin().expect("vendored litellm json 应能解析")
    }

    #[test]
    fn parses_and_indexes_reasonable_volume() {
        let e = enr();
        // 2748 条目里有协议提示的应有数百条（mode/endpoints 覆盖）。
        assert!(e.len() > 300, "indexed={}", e.len());
    }

    #[test]
    fn embedding_and_responses_signals_present() {
        let e = enr();
        // 嵌入信号（D0：mode embedding 118 + /v1/embeddings 3）。
        let n_embed = e
            .protocols
            .values()
            .filter(|s| s.contains(&WireProtocol::Embeddings))
            .count();
        // Responses 信号（D0：mode responses 80 + /v1/responses 159）——这是 name-independent 的独有价值。
        let n_resp = e
            .protocols
            .values()
            .filter(|s| s.contains(&WireProtocol::Responses))
            .count();
        assert!(n_embed > 50, "embedding 信号过少: {n_embed}");
        assert!(n_resp > 50, "responses 信号过少: {n_resp}");
    }

    #[test]
    fn known_embedding_model_maps_to_embeddings() {
        assert!(
            enr()
                .protocols_for("text-embedding-3-small")
                .is_some_and(|s| s.contains(&WireProtocol::Embeddings)),
            "text-embedding-3-small 应被 LiteLLM 标 embedding"
        );
    }

    #[test]
    fn bare_name_strips_provider_prefix() {
        assert_eq!(bare_name("deepseek/deepseek-chat"), "deepseek-chat");
        assert_eq!(bare_name("azure/GPT-4o"), "gpt-4o");
        assert_eq!(bare_name("gpt-4o"), "gpt-4o");
    }

    /// ★ 同裸名多键仲裁：**一方裸键（厂商官网刊例价）必须压过带 `provider/` 前缀的渠道键**。
    ///
    /// 事故形态（修此之前的实况）：`gpt-5.6-luna` 在 LiteLLM 里有 5 个键——一方 `gpt-5.6-luna`
    /// = $0.20/$1.20（OpenAI 官网价），而 `azure/us/…`、`azure/eu/…` = $0.22/$1.32（区域渠道 1.1× 溢价）。
    /// 旧实现用 `or_insert` + `BTreeMap` 字典序 ⇒ `azure/eu/…` 排最前而胜出 ⇒ **系统性多收 10%**。
    /// 全表体检：209 个裸名存在同名不同价，其中 117 个绑到的不是最低价。
    ///
    /// 本测试直接钉「取到的必须是一方裸键那份」，用**解析器自己的输出**与原始 JSON 里那条裸键逐位比对，
    /// 而不是硬编码 0.20——后者会随上游调价假红。
    #[test]
    fn first_party_bare_key_beats_channel_prefixed_price() {
        let raw: BTreeMap<String, serde_json::Value> =
            serde_json::from_str(LITELLM_JSON).expect("vendored json 应能解析");
        let e = enr();
        // 全表扫：凡「既有一方裸键、又有同裸名的前缀键」的模型，取到的价必须等于裸键那份。
        let mut checked = 0usize;
        for (name, val) in &raw {
            if name == "sample_spec" || name.contains('/') {
                continue; // 只从一方裸键出发
            }
            let Some(first_party) = litellm_pricing(val) else {
                continue;
            };
            // 该裸名是否也被某个前缀键占用（即存在冲突、本规则才有意义）
            let contested = raw.keys().any(|k| {
                k.contains('/') && bare_name(k) == bare_name(name) && k.as_str() != name.as_str()
            });
            if !contested {
                continue;
            }
            let got = e.price_for(name).expect("有裸键必有价");
            assert_eq!(
                got.input, first_party.input,
                "{name}: 应取一方裸键的 input 价，实际取到渠道键的（渠道键多带区域溢价 → 多收）"
            );
            assert_eq!(got.output, first_party.output, "{name}: output 同上");
            checked += 1;
        }
        assert!(
            checked > 50,
            "同名冲突样本应有相当规模（实测 200+），仅 {checked} 条说明扫描口径退化了"
        );
    }

    /// 对偶：**没有**一方裸键时仍须回落渠道键（别把「优先」做成「只认裸键」而丢价）。
    /// `bedrock/` 前缀的 Bedrock 专有模型多属此类：裸名只由前缀键提供。
    #[test]
    fn channel_key_still_used_when_no_first_party_key() {
        let raw: BTreeMap<String, serde_json::Value> =
            serde_json::from_str(LITELLM_JSON).expect("vendored json 应能解析");
        let e = enr();
        let only_prefixed = raw
            .iter()
            .filter(|(k, v)| {
                k.contains('/') && litellm_pricing(v).is_some() && !raw.contains_key(&bare_name(k))
            })
            .map(|(k, _)| k.clone())
            .next()
            .expect("应存在「仅由前缀键提供」的模型");
        assert!(
            e.price_for(&only_prefixed).is_some(),
            "{only_prefixed}: 无一方裸键时必须回落渠道键，不能丢价"
        );
    }

    #[test]
    fn litellm_enrichment_carries_cache_price() {
        let e = enr();
        // claude-sonnet-4-5：LiteLLM 实测 ic=3e-6, crc=3e-7（×1e6 → input=3/M, cache_read=0.3/M）。
        let p = e.price_for("claude-sonnet-4-5").expect("应有价");
        assert_eq!(p.currency, Currency::Usd);
        assert_eq!(p.provenance, PriceProvenance::SeedLiteLlm);
        assert!(p.input.is_some());
        assert!(p.cache_read.is_some(), "LiteLLM 该模型应有 cache_read 价");
    }

    /// ADR 0017 切片 3b-ii：视频按秒价（`output_cost_per_second`）经裸名命中、单位即每秒（**不** ×1e6）、
    /// 无 token 价的条目也被纳入（不被「四 token 字段全空」早返回滤掉）。
    #[test]
    fn litellm_enrichment_carries_per_second_video_price() {
        let e = enr();
        // gemini/veo-3.1-generate-preview → 裸名 veo-3.1-generate-preview（= 网关用的 model id），
        // LiteLLM `output_cost_per_second: 0.4`，无任何 per-token 价。
        let p = e
            .price_for("veo-3.1-generate-preview")
            .expect("Veo 应有按秒价");
        assert_eq!(p.currency, Currency::Usd);
        assert_eq!(p.provenance, PriceProvenance::SeedLiteLlm);
        assert_eq!(p.output_per_second, Some(0.4), "每秒价原值、不× 1e6");
        assert!(
            p.input.is_none() && p.output.is_none(),
            "视频条目无 per-token 价"
        );
    }

    /// 解析层正确性：仅 `output_cost_per_second` 的条目不被早返回滤掉；纯无价条目仍返 None。
    #[test]
    fn litellm_pricing_keeps_per_second_only_entry() {
        let only_secs = serde_json::json!({ "output_cost_per_second": 0.25 });
        let p = litellm_pricing(&only_secs).expect("仅按秒价也应解析出 Pricing");
        assert_eq!(p.output_per_second, Some(0.25));
        let no_price = serde_json::json!({ "mode": "video_generation" });
        assert!(litellm_pricing(&no_price).is_none(), "全无价 → None");
    }
}
