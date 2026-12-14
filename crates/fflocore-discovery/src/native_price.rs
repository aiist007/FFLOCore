//! 国产原生 RMB 刊例价表（P2 人工闸的产出）—— 解析 curated `config/discovery/native_prices.cn.toml`。
//!
//! 键 (provider, model) → `Pricing`（`provenance` 由本表语义强制为 `NativeOfficial`，curator 无需手写）。
//! resolve 时原生价**整条**压过 USD 转售/种子价（跨币种不逐字段混；见 `resolver::merge_native_price`）。
//! 本模块只**解析/查询**：数字由维护者带 `source_url` + `as_of` 录入并核对（人工闸），绝不抓取、不臆造。
//! 抓取自动化（URL 注册表 + fetch + 快照 + diff）留 Phase 2b 独立计划。

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::pricing::{Currency, PriceProvenance, PriceTier, Pricing};

/// 内置 curated 原生价表（CNY 草稿，2026-06 人工录入，数字待维护者对照 source_url 核对）。
const NATIVE_PRICES_CN_TOML: &str = include_str!("../../../config/discovery/native_prices.cn.toml");

/// curated 原生价文件的一行（扁平字段 + `[[price.tiers]]`）。`provenance` 不在文件里——由表语义强制。
#[derive(Debug, Deserialize)]
struct NativePriceRow {
    provider: String,
    model: String,
    #[serde(default)]
    currency: Currency,
    #[serde(default)]
    input: Option<f64>,
    #[serde(default)]
    output: Option<f64>,
    #[serde(default)]
    cache_read: Option<f64>,
    #[serde(default)]
    cache_write: Option<f64>,
    #[serde(default)]
    per_tool_call: Option<f64>,
    #[serde(default)]
    tiers: Vec<PriceTier>,
    #[serde(default)]
    as_of: Option<String>,
    #[serde(default)]
    source_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct NativePriceFile {
    #[serde(default, rename = "price")]
    prices: Vec<NativePriceRow>,
}

/// 国产原生 RMB 刊例价表：(provider, model) → `Pricing`(NativeOfficial)。
#[derive(Debug, Clone, Default)]
pub struct NativePriceTable {
    prices: BTreeMap<(String, String), Pricing>,
}

impl NativePriceTable {
    /// 从 TOML 文本加载（`[[price]]` 数组）。每条强制 `provenance=NativeOfficial`。
    pub fn from_toml_str(s: &str) -> Result<Self, toml::de::Error> {
        let file: NativePriceFile = toml::from_str(s)?;
        let prices = file
            .prices
            .into_iter()
            .map(|row| {
                let pricing = Pricing {
                    currency: row.currency,
                    // 表语义：本文件登记的都是「原生官方刊例价」，强制 provenance（curator 无需手写）。
                    provenance: PriceProvenance::NativeOfficial,
                    input: row.input,
                    output: row.output,
                    cache_write: row.cache_write,
                    cache_read: row.cache_read,
                    per_tool_call: row.per_tool_call,
                    // 国产原生刊例价表暂不登记按秒维度（视频族 Seedance 走分辨率档非按秒；Veo 按秒价来自 litellm USD）。
                    // 未来若需 CNY 原生按秒价，在 curator TOML row 加字段即可。
                    output_per_second: None,
                    // 同上：国产原生刊例价表暂不登记按字符维度（TTS MiMo 限时免费，收费后走 overrides 空 provider 键补价）。
                    output_per_character: None,
                    tiers: row.tiers,
                    as_of: row.as_of,
                    source_url: row.source_url,
                };
                ((row.provider, row.model), pricing)
            })
            .collect();
        Ok(Self { prices })
    }

    /// 装配内置 curated 原生价表（vendored `config/discovery/native_prices.cn.toml`，编译期内嵌）。
    /// 失败 = curated 文件损坏（应在 CI 测试中暴露，非运行期热路径）。
    pub fn load_builtin() -> Result<Self, toml::de::Error> {
        Self::from_toml_str(NATIVE_PRICES_CN_TOML)
    }

    /// 查 (provider, model) 的原生价（精确键，无任何回退）。
    pub fn price_for(&self, provider_id: &str, model_id: &str) -> Option<&Pricing> {
        self.prices
            .get(&(provider_id.to_string(), model_id.to_string()))
    }

    /// 查原生价，带「家族回退」（用户拍板 2026-06-30 计费口径：不同后缀的快照按基名官网刊例价计）。
    /// 顺序：① 精确键 `(provider, model)` → ② 空键 `("", model)` 兜底（中转/多渠道轮转）→ ③ 已知别名的
    /// canonical model → ④ 剥日期/preview/latest 后缀取**基名**，再 `(provider, base)` → `("", base)`。
    /// **仅当该模型本身查无价时**才回退到基名价——
    /// 显式登记的条目（含变体自身的价）永远优先，故家族回退只会给「本无价」的快照补上基名官网刊例价、
    /// 绝不改动任何已定价模型（见 [`base_model_id`]）。计费 sink / live-models / 全模型库三处共用本方法，口径一致。
    pub fn price_for_family(&self, provider_id: &str, model_id: &str) -> Option<&Pricing> {
        if let Some(p) = self
            .price_for(provider_id, model_id)
            .or_else(|| self.price_for("", model_id))
        {
            return Some(p);
        }
        // Provider discovery may retain a namespace (for example
        // `deepseek-ai/deepseek-v4.1-flash`). Canonicalize the model name
        // after removing only that namespace; the upstream id itself remains
        // untouched everywhere else.
        let short_model_id = model_id
            .rsplit_once('/')
            .map(|(_, tail)| tail)
            .unwrap_or(model_id);
        let canonical = canonical_model_id(short_model_id);
        if canonical != model_id
            && let Some(p) = self
                .price_for(provider_id, canonical)
                .or_else(|| self.price_for("", canonical))
        {
            return Some(p);
        }
        let base = base_model_id(model_id)?;
        if let Some(p) = self
            .price_for(provider_id, base)
            .or_else(|| self.price_for("", base))
        {
            return Some(p);
        }
        let base_short = base.rsplit_once('/').map(|(_, tail)| tail).unwrap_or(base);
        let canonical_base = canonical_model_id(base_short);
        (canonical_base != base_short)
            .then(|| {
                self.price_for(provider_id, canonical_base)
                    .or_else(|| self.price_for("", canonical_base))
            })
            .flatten()
    }

    /// 该 provider 是否已登记原生价（= 我们关注的国产原生端点）。供「应补 RMB」缺口检测用。
    pub fn has_provider(&self, provider_id: &str) -> bool {
        self.prices.keys().any(|(p, _)| p == provider_id)
    }

    /// 遍历全部 `(provider, model) → Pricing` 条目（overlay dry-run diff 用）。
    pub fn iter(&self) -> impl Iterator<Item = (&(String, String), &Pricing)> {
        self.prices.iter()
    }

    /// 登记的原生价条数。
    pub fn len(&self) -> usize {
        self.prices.len()
    }

    /// 表是否为空（无任何原生价）。
    pub fn is_empty(&self) -> bool {
        self.prices.is_empty()
    }

    /// 把运行期 overlay 价表叠加进本表：overlay 同 `(provider, model)` 键**覆盖**内置、新键**追加**
    /// （`BTreeMap::insert` 覆盖语义）。供 [`Resolver::with_overlay`](crate::resolver::Resolver::with_overlay)
    /// 令「改价/补价」从编译期内嵌变运行期可热加载——overlay 始终压过内置同键（运行期人工闸覆盖编译期草稿）。
    pub fn merge_overlay(&mut self, overlay: NativePriceTable) {
        for (key, pricing) in overlay.prices {
            self.prices.insert(key, pricing);
        }
    }

    /// 陈旧条目：`as_of` 早于 `cutoff` 或缺失的原生价。`cutoff` 为 ISO 日期串（`YYYY-MM-DD`）——
    /// 本表的 `as_of` 同为零填充 ISO 格式，**字典序即时间序**，故无需日期库即可比较（日期算术
    /// 留给调用方，本模块保持零时间依赖）。缺 `as_of` 一律计陈旧（fail-toward-visible：宁可误报
    /// 促维护者补录核对，也不让无录入日期的价静默漂移计费）。结果随 `BTreeMap` 键稳定排序。
    pub fn stale_entries(&self, cutoff: &str) -> Vec<StalePrice> {
        self.prices
            .iter()
            .filter(|(_, p)| match &p.as_of {
                Some(d) => d.as_str() < cutoff,
                None => true,
            })
            .map(|((provider, model), p)| StalePrice {
                provider: provider.clone(),
                model: model.clone(),
                as_of: p.as_of.clone(),
            })
            .collect()
    }
}

/// 将新版 DeepSeek Flash 上游别名归一到官网 canonical model id。
///
/// DeepSeek 官网当前将该模型称为 `deepseek-flash`（版本名为
/// `DeepSeek-V4.1-Flash`），而部分 provider 暴露 `deepseek-v4.1-flash`。
/// 这些名称都不是独立模型，网关统一以 `deepseek-flash` 作为模型族键。
/// 历史模型 `deepseek-v4-flash` 则保持独立，不在此处归并。
pub fn canonical_model_id(model_id: &str) -> &str {
    match model_id {
        "deepseek-v4.1-flash" => "deepseek-flash",
        _ => model_id,
    }
}

/// 从带「快照/变体后缀」的模型名剥出基名（family 继承用，见 [`NativePriceTable::price_for_family`]）。
/// 命中返回基名切片；非快照/变体名返回 `None`（→ 不回退，保持精确语义）。
///
/// 识别四类后缀（阿里/各厂常见快照命名惯例）：
/// - 结尾 `-YYYY-MM-DD` 日期快照（如 `qwen3.7-max-2026-05-17` → `qwen3.7-max`）；
/// - 结尾 `-MMDD` 无年份日期快照（阿里/DeepSeek/OpenAI 系惯例：`qwen-max-0428` /
///   `deepseek-v4-flash-0731` / `gpt-4-0613`）。纯 4 数字结尾的非日期真实模型名未见先例——
///   参数量/上下文尾巴都带字母（`-405b`/`-32k`），不会误匹配；
/// - `-preview`（如 `qwen3.7-max-preview` → `qwen3.7-max`）；
/// - `-latest`（滚动别名）。
///
/// 故意**保守**：只认这几类显式快照后缀,不做更激进的拆分(如剥版本号/规模尾巴),避免把两个本不同价的模型
/// 误并。新增惯例时在此扩列。基名为空(整串就是后缀)则不剥。
pub fn base_model_id(model_id: &str) -> Option<&str> {
    if let Some(base) = strip_iso_date_suffix(model_id) {
        return Some(base);
    }
    if let Some(base) = strip_mmdd_suffix(model_id) {
        return Some(base);
    }
    for suf in ["-preview", "-latest"] {
        if let Some(base) = model_id.strip_suffix(suf)
            && !base.is_empty()
        {
            return Some(base);
        }
    }
    None
}

/// 剥结尾 `-YYYY-MM-DD`（11 字节：`-` + 4 数字 + `-` + 2 数字 + `-` + 2 数字）；非此形返回 `None`。
/// 不校验月日范围（13 月/32 日罕见且无害——仍只在精确价 miss 时回退基名,坏匹配最多查无基名）。
fn strip_iso_date_suffix(s: &str) -> Option<&str> {
    let b = s.as_bytes();
    // 至少 1 字符基名 + 11 字节后缀。
    if b.len() < 12 {
        return None;
    }
    let t = &b[b.len() - 11..];
    let shaped = t[0] == b'-'
        && t[5] == b'-'
        && t[8] == b'-'
        && t[1..5].iter().all(u8::is_ascii_digit)
        && t[6..8].iter().all(u8::is_ascii_digit)
        && t[9..11].iter().all(u8::is_ascii_digit);
    shaped.then(|| &s[..s.len() - 11])
}

/// 剥结尾 `-MMDD`（5 字节：`-` + 恰好 4 数字）；非此形返回 `None`。与 ISO 形同理不校验月日范围。
/// 恰好 4 位：3 位（`-731`）或 5 位（`-24082`）都不认——只收惯例形；6 位 YYMMDD（doubao `-240828`
/// style）真实出现时再扩列。
fn strip_mmdd_suffix(s: &str) -> Option<&str> {
    let b = s.as_bytes();
    // 至少 1 字符基名 + 5 字节后缀。
    if b.len() < 6 {
        return None;
    }
    let t = &b[b.len() - 5..];
    let shaped = t[0] == b'-' && t[1..5].iter().all(u8::is_ascii_digit);
    // 前一位不能也是数字/连字符的一部分构成更长数字串（如 `-24082` 的后 5 字节是 `24082` 不带 `-`,
    // 天然不匹配；`model-12345` 的后 5 字节 `12345` 同理）。故 shaped 已足够,无需额外看前文。
    shaped.then(|| &s[..s.len() - 5])
}

/// 一条陈旧的国产原生价（`as_of` 早于阈值或表里未录入）。供 boot 期过期告警逐条 warn 用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StalePrice {
    pub provider: String,
    pub model: String,
    /// 录入/核对日期（ISO `YYYY-MM-DD`）；`None` = 表里没写 `as_of`（视为陈旧）。
    pub as_of: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r#"
[[price]]
provider = "deepseek"
model = "deepseek-chat"
currency = "cny"
as_of = "2026-06-01"
source_url = "https://api-docs.deepseek.com/zh-cn/quick_start/pricing"
input = 2.0
output = 8.0
cache_read = 0.5

[[price.tiers]]
kind = "offpeak_0030_0830"
input = 1.0
output = 4.0
"#;

    #[test]
    fn parses_native_cny_price_with_tier() {
        // 本 fixture 仅验 TOML 解析（错峰档原样进 tiers），不代表可计费——非上下文档计费侧
        // context_band()=None 按基价忽略；committed 表另有守卫禁止非上下文档混入。
        let t = NativePriceTable::from_toml_str(FIXTURE).expect("应解析");
        let p = t
            .price_for("deepseek", "deepseek-chat")
            .expect("应有 deepseek-chat 原生价");
        assert_eq!(p.currency, Currency::Cny);
        // 文件不写 provenance；表语义强制为 NativeOfficial（原生官方刊例价）。
        assert_eq!(p.provenance, PriceProvenance::NativeOfficial);
        assert_eq!(p.input, Some(2.0));
        assert_eq!(p.output, Some(8.0));
        assert_eq!(p.cache_read, Some(0.5));
        assert_eq!(p.tiers.len(), 1, "错峰档应解析进 tiers");
        assert_eq!(p.tiers[0].kind, "offpeak_0030_0830");
        assert_eq!(p.tiers[0].input, Some(1.0));
    }

    #[test]
    fn has_provider_reports_registered_native_endpoints() {
        // has_provider = 该 provider 是否已登记原生价（缺口检测用「这是国产原生端点」信号，curated 驱动非硬编码）。
        let t = NativePriceTable::from_toml_str(FIXTURE).expect("应解析");
        assert!(t.has_provider("deepseek"), "deepseek 已登记原生价");
        assert!(!t.has_provider("openai"), "openai 未登记 → 非原生端点");
    }

    #[test]
    fn base_model_id_strips_known_variant_suffixes() {
        // 日期快照（阿里惯例 model-YYYY-MM-DD）。
        assert_eq!(base_model_id("qwen3.7-max-2026-05-17"), Some("qwen3.7-max"));
        assert_eq!(
            base_model_id("qwen3.7-plus-2026-05-26"),
            Some("qwen3.7-plus")
        );
        // 无年份 -MMDD 快照（阿里/DeepSeek/OpenAI 系惯例）。
        assert_eq!(
            base_model_id("deepseek-v4-flash-0731"),
            Some("deepseek-v4-flash")
        );
        assert_eq!(base_model_id("qwen-max-0428"), Some("qwen-max"));
        assert_eq!(base_model_id("gpt-4-0613"), Some("gpt-4"));
        // preview / latest 滚动别名。
        assert_eq!(base_model_id("qwen3.7-max-preview"), Some("qwen3.7-max"));
        assert_eq!(base_model_id("gpt-9-latest"), Some("gpt-9"));
        // 非快照名 → 不剥（保持精确语义；deepseek-v4-pro 是基名而非变体,须靠空键兜底而非家族回退）。
        assert_eq!(base_model_id("deepseek-v4-pro"), None);
        assert_eq!(base_model_id("qwen3.7-max"), None);
        assert_eq!(base_model_id("gpt-4.1"), None);
        // 形似日期但不合法 / 基名为空 → None。
        assert_eq!(base_model_id("model-2026-5-7"), None, "非零填充不认");
        assert_eq!(base_model_id("-2026-05-17"), None, "基名为空不剥");
        assert_eq!(base_model_id("-preview"), None, "基名为空不剥");
        // -MMDD 只认「恰好 - + 4 数字」：规模/上下文尾巴带字母、位数不符、基名为空均不剥。
        assert_eq!(base_model_id("llama-3.1-405b"), None, "带字母不认");
        assert_eq!(base_model_id("model-12345"), None, "5 位数字不认");
        assert_eq!(
            base_model_id("doubao-240828"),
            None,
            "6 位 YYMMDD 未扩列不认"
        );
        assert_eq!(base_model_id("model-731"), None, "3 位数字不认");
        assert_eq!(base_model_id("-0731"), None, "基名为空不剥");
    }

    #[test]
    fn deepseek_flash_aliases_canonicalize_to_one_model_family() {
        assert_eq!(canonical_model_id("deepseek-flash"), "deepseek-flash");
        assert_eq!(canonical_model_id("deepseek-v4.1-flash"), "deepseek-flash");
        assert_eq!(canonical_model_id("deepseek-v4-flash"), "deepseek-v4-flash");
        assert_eq!(canonical_model_id("deepseek-v4-pro"), "deepseek-v4-pro");
    }

    #[test]
    fn price_for_family_uses_deepseek_flash_canonical_alias() {
        let t = NativePriceTable::from_toml_str(
            r#"
            [[price]]
            provider = ""
            model = "deepseek-flash"
            currency = "cny"
            input = 1.0
            output = 4.0
            "#,
        )
        .expect("原生价表应解析");
        let p = t
            .price_for_family("relay", "deepseek-v4.1-flash")
            .expect("v4.1-flash 应继承官网 DeepSeek Flash 价");
        assert_eq!((p.input, p.output), (Some(1.0), Some(4.0)));
    }

    #[test]
    fn price_for_family_canonicalizes_namespaced_deepseek_flash_alias() {
        let t = NativePriceTable::from_toml_str(
            r#"
            [[price]]
            provider = ""
            model = "deepseek-flash"
            currency = "cny"
            input = 1.0
            output = 4.0
            "#,
        )
        .expect("原生价表应解析");
        let p = t
            .price_for_family("nvidia", "deepseek-ai/deepseek-v4.1-flash")
            .expect("带命名空间的 v4.1-flash 应继承官网 DeepSeek Flash 价");
        assert_eq!((p.input, p.output), (Some(1.0), Some(4.0)));
    }

    #[test]
    fn price_for_family_matches_namespaced_deepseek_flash_canonical_name() {
        let t = NativePriceTable::from_toml_str(
            r#"
            [[price]]
            provider = ""
            model = "deepseek-flash"
            currency = "cny"
            input = 1.0
            output = 4.0
            "#,
        )
        .expect("原生价表应解析");
        let p = t
            .price_for_family("nvidia", "deepseek-ai/deepseek-flash")
            .expect("带命名空间的官方 canonical 名应继承 DeepSeek Flash 价");
        assert_eq!((p.input, p.output), (Some(1.0), Some(4.0)));
    }

    #[test]
    fn price_for_family_canonicalizes_deepseek_flash_snapshot_alias() {
        let t = NativePriceTable::from_toml_str(
            r#"
            [[price]]
            provider = ""
            model = "deepseek-flash"
            currency = "cny"
            input = 1.0
            output = 4.0
            "#,
        )
        .expect("原生价表应解析");
        let p = t
            .price_for_family("relay", "deepseek-v4.1-flash-0813")
            .expect("带日期后缀的 v4.1-flash 应继承官网 DeepSeek Flash 价");
        assert_eq!((p.input, p.output), (Some(1.0), Some(4.0)));
    }

    /// 家族回退：带日期/preview 后缀的快照本身无价时,继承基名的官网刊例价(用户拍板计费口径)。
    #[test]
    fn price_for_family_inherits_base_for_variant() {
        const FX: &str = r#"
[[price]]
provider = "alibaba"
model = "qwen3.7-max"
currency = "cny"
as_of = "2026-06-04"
source_url = "https://example/pricing"
input = 12.0
output = 36.0
"#;
        let t = NativePriceTable::from_toml_str(FX).expect("应解析");
        // 日期快照 → 继承基名价。
        let dated = t
            .price_for_family("alibaba", "qwen3.7-max-2026-05-17")
            .expect("日期快照应继承基名官网刊例价");
        assert_eq!((dated.input, dated.output), (Some(12.0), Some(36.0)));
        assert_eq!(dated.provenance, PriceProvenance::NativeOfficial);
        // preview 快照同理。
        assert!(
            t.price_for_family("alibaba", "qwen3.7-max-preview")
                .is_some()
        );
        // 无年份 -MMDD 快照同理（deepseek-v4-flash-0731 之类）。
        let mmdd = t
            .price_for_family("alibaba", "qwen3.7-max-0731")
            .expect("-MMDD 快照应继承基名官网刊例价");
        assert_eq!((mmdd.input, mmdd.output), (Some(12.0), Some(36.0)));
        // 精确键仍直查(基名自身)。
        assert!(t.price_for_family("alibaba", "qwen3.7-max").is_some());
        // 无后缀且无价的未知模型 → 不臆造(None)。
        assert!(t.price_for_family("alibaba", "qwen3-coder").is_none());
        // price_for(精确)不受影响：快照自身仍查无精确价。
        assert!(t.price_for("alibaba", "qwen3.7-max-2026-05-17").is_none());
    }

    /// 变体若有**自己的**显式价,家族回退绝不覆盖它(显式条目永远优先)。
    #[test]
    fn price_for_family_exact_wins_over_base() {
        const FX: &str = r#"
[[price]]
provider = "p"
model = "m"
currency = "cny"
input = 10.0
output = 20.0

[[price]]
provider = "p"
model = "m-2026-01-01"
currency = "cny"
input = 99.0
output = 199.0
"#;
        let t = NativePriceTable::from_toml_str(FX).expect("应解析");
        let v = t
            .price_for_family("p", "m-2026-01-01")
            .expect("变体有自己的价");
        assert_eq!(
            (v.input, v.output),
            (Some(99.0), Some(199.0)),
            "变体显式价须压过基名家族回退"
        );
    }

    /// 空键兜底也参与家族回退：基名仅以空键登记(中转场景)时,快照经任意 provider 也能继承。
    #[test]
    fn price_for_family_uses_empty_key_base() {
        const FX: &str = r#"
[[price]]
provider = ""
model = "qwen3.7-max"
currency = "cny"
input = 12.0
output = 36.0
"#;
        let t = NativePriceTable::from_toml_str(FX).expect("应解析");
        // 经具名 relay provider(qwen) 查带后缀快照 → 剥基名 → 空键命中。
        let p = t
            .price_for_family("qwen", "qwen3.7-max-2026-05-20")
            .expect("快照经 relay 应继承基名空键官网刊例价");
        assert_eq!((p.input, p.output), (Some(12.0), Some(36.0)));
    }

    /// 守卫（用户复报 2026-06-30）：qwen3.7-max 日期快照/preview 经 qwen relay 须继承基名官网刊例价(¥12/¥36)。
    #[test]
    fn builtin_qwen37_max_snapshots_inherit_official_price() {
        let t = NativePriceTable::load_builtin().expect("内置原生价表应能解析");
        let base = t
            .price_for_family("qwen", "qwen3.7-max")
            .expect("qwen3.7-max 基名应有官网刊例价");
        for snap in [
            "qwen3.7-max-2026-05-17",
            "qwen3.7-max-2026-05-20",
            "qwen3.7-max-2026-06-08",
            "qwen3.7-max-preview",
        ] {
            let p = t
                .price_for_family("qwen", snap)
                .unwrap_or_else(|| panic!("{snap} 应继承 qwen3.7-max 官网刊例价"));
            assert_eq!(p.currency, Currency::Cny, "{snap} 应为 CNY");
            assert_eq!(p.provenance, PriceProvenance::NativeOfficial);
            assert_eq!(
                (p.input, p.output),
                (base.input, base.output),
                "{snap}: 须 == qwen3.7-max 基名官网刊例价"
            );
        }
    }

    /// 守卫（用户复报 2026-06-30 deepseek-v4-pro 缺价）：v4-pro 经 qwen/nebula 等中转当主 provider 时,
    /// 须按 DeepSeek 官网刊例价计——空键兜底须存在且与 deepseek 原厂键同价(同 v4-flash 成例)。
    #[test]
    fn builtin_deepseek_v4_pro_empty_key_matches_official() {
        let t = NativePriceTable::load_builtin().expect("内置原生价表应能解析");
        let official = t
            .price_for("deepseek", "deepseek-v4-pro")
            .expect("DeepSeek 原厂 (deepseek, deepseek-v4-pro) 应存在");
        let empty = t.price_for("", "deepseek-v4-pro").expect(
            "空键兜底 (\"\", deepseek-v4-pro) 应存在——经中转/多渠道轮转计 DeepSeek 官网刊例价的命门",
        );
        assert_eq!(empty.currency, Currency::Cny);
        assert_eq!(empty.provenance, PriceProvenance::NativeOfficial);
        assert_eq!(
            (empty.input, empty.output, empty.cache_read),
            (official.input, official.output, official.cache_read),
            "空键兜底价须 == DeepSeek 官网刊例价(与渠道无关)"
        );
    }

    #[test]
    fn unregistered_model_has_no_native_price() {
        // 同 provider 下未登记的具体模型应查无原生价（→ 后续标「应补 RMB」）。
        let t = NativePriceTable::from_toml_str(FIXTURE).expect("应解析");
        assert!(t.price_for("deepseek", "deepseek-coder").is_none());
        assert_eq!(t.len(), 1);
    }

    #[test]
    fn builtin_native_table_parses() {
        // 守卫：committed config/discovery/native_prices.cn.toml 必须能解析（数字正确性归人工闸，此处只验装配/币种/语义）。
        let t = NativePriceTable::load_builtin().expect("内置原生价表应能解析");
        assert!(!t.is_empty(), "内置表应有条目");
        let p = t
            .price_for("deepseek", "deepseek-chat")
            .expect("内置表应含 deepseek/deepseek-chat");
        assert_eq!(p.currency, Currency::Cny);
        assert_eq!(p.provenance, PriceProvenance::NativeOfficial);
        assert!(p.input.is_some(), "应有 input 价");
        assert!(t.has_provider("deepseek"), "deepseek 为已登记原生端点");
    }

    /// 守卫（tiers 计费接线）：committed 价表的每个 tier kind 必须是**计费侧真会消费的两类档之一**——
    /// 上下文长度档（`context_*`，载绝对档价）或峰谷时段档（`peak_*`/`offpeak_*`，载 `multiplier` 倍率）。
    /// 不可解析的 kind = 该档静默失效（长上下文少计 / 高峰不加价），故一律拒。且带 tiers 的条目必有基价
    /// input+output（`is_priceable` 不认 tiers-only 信号，缺基价=F10 拒批该模型）。
    ///
    /// 两类档的**载荷不得互串**：上下文档带 `multiplier` 会产生「档价 × 倍率」的歧义；时段档带绝对
    /// input/output 则那两个数根本不被消费（易误以为已配价）。今后若要录入 `promo` 等第三类档，须连同
    /// 计费语义一起显式放宽本测试，不允许静默混入。
    #[test]
    fn builtin_tiers_parse_as_context_bands_with_base_price() {
        let t = NativePriceTable::load_builtin().expect("内置原生价表应能解析");
        for ((provider, model), p) in &t.prices {
            for tier in &p.tiers {
                let (ctx, win) = (tier.context_band(), tier.time_window());
                assert!(
                    ctx.is_some() || win.is_some(),
                    "{provider}/{model} 的 tier kind={} 须符合规范上下文档语法（context_gt_<N> / context_<LO>_plus / context_<LO>_<HI>）或峰谷时段档语法（peak_<HHMM>_<HHMM> / offpeak_<HHMM>_<HHMM>）",
                    tier.kind
                );
                if win.is_some() {
                    assert!(
                        tier.multiplier.is_some_and(|m| m > 0.0),
                        "{provider}/{model} 的时段档 kind={} 须带正 multiplier（时段档语义即倍率；缺则该档静默失效不加价）",
                        tier.kind
                    );
                    assert!(
                        tier.input.is_none() && tier.output.is_none(),
                        "{provider}/{model} 的时段档 kind={} 不得带绝对 input/output（不被消费，易误判已配价）",
                        tier.kind
                    );
                } else {
                    assert!(
                        tier.multiplier.is_none(),
                        "{provider}/{model} 的上下文档 kind={} 不得带 multiplier（会产生「档价 × 倍率」歧义）",
                        tier.kind
                    );
                }
            }
            // 同模型的时段档不得重叠：重叠时计费取最小倍率兜底（方向安全），但那是数据异常的兜底而非
            // 可依赖语义——刊例本就不该有重叠窗口（DeepSeek 09–12 与 14–18 天然不交）。
            let windows: Vec<_> = p.tiers.iter().filter_map(|t| t.time_window()).collect();
            for i in 0..windows.len() {
                for j in i + 1..windows.len() {
                    let (a, b) = (windows[i], windows[j]);
                    // 逐分钟判交（一天仅 1440 点，穷举最直白且天然处理跨零点档）。
                    let overlap = (0..1440).any(|m| a.contains(m) && b.contains(m));
                    assert!(
                        !overlap,
                        "{provider}/{model} 峰谷时段档重叠：{a:?} vs {b:?}"
                    );
                }
            }
            if !p.tiers.is_empty() {
                assert!(
                    p.input.is_some() && p.output.is_some(),
                    "{provider}/{model} 带 tiers 须有基价 input+output"
                );
            }
            // 档间不得重叠（grok 复核 P2#5）：重叠时计费选档依赖 TOML 向量顺序，禁止坏数据混入。
            let bands: Vec<_> = p.tiers.iter().filter_map(|t| t.context_band()).collect();
            for i in 0..bands.len() {
                for j in i + 1..bands.len() {
                    let (a, b) = (bands[i], bands[j]);
                    let lo = a.gt.max(b.gt);
                    let hi = a.lte.unwrap_or(u64::MAX).min(b.lte.unwrap_or(u64::MAX));
                    assert!(
                        hi <= lo,
                        "{provider}/{model} 上下文档区间重叠：{a:?} vs {b:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn builtin_table_has_matrix_keyed_cn_prices() {
        // 守卫:国产代表模型须按**矩阵 provider_key + upstream_model**（fflocore-providers::MATRIX）登记 RMB
        // 原生价——模型目录/可用模型/计费三处查价都按矩阵键走，旧 models.dev slug 键（alibaba-cn 等）在
        // 这些面里不命中。若有人改了矩阵模型名或误删此段，这里会红，提醒同步补价（见 native_prices.cn.toml）。
        let t = NativePriceTable::load_builtin().expect("内置原生价表应能解析");
        for (provider, model) in [
            ("qwen", "qwen-max"),
            ("zhipu", "glm-4.6"),
            ("moonshot", "moonshot-v1-8k"),
            ("doubao", "doubao-seed-2-0-pro-260215"),
            ("ernie", "ernie-4.0-8k"),
            ("mimo", "mimo-v2.5-pro"),
            // 2026-06-10 用户报修:此前缺 (mimo, mimo-v2.5) 别名行致回落 USD 种子价,守卫防回归(grok P2)。
            ("mimo", "mimo-v2.5"),
            // mimo2 显式键: 轮转归因到 mimo2 时命中。
            ("mimo2", "mimo-v2.5-pro"),
            ("mimo2", "mimo-v2.5"),
            ("minimax", "MiniMax-M3"),
            ("xyminimax", "MiniMax-M3"),
            ("sensenova", "deepseek-v4-flash"),
            ("stepfun", "step-2-16k"),
            ("yi", "yi-lightning"),
            ("iflytek", "generalv3.5"),
        ] {
            let p = t
                .price_for(provider, model)
                .unwrap_or_else(|| panic!("矩阵键 {provider}/{model} 应有 RMB 原生价"));
            assert_eq!(p.currency, Currency::Cny, "{provider}/{model} 应为 CNY");
            assert_eq!(p.provenance, PriceProvenance::NativeOfficial);
            assert!(p.input.is_some(), "{provider}/{model} 应有 input 价");
            assert!(p.output.is_some(), "{provider}/{model} 应有 output 价");
        }
    }

    #[test]
    fn builtin_sensenova_u15_lite_is_priced_for_genmedia() {
        let t = NativePriceTable::load_builtin().expect("内置原生价表应能解析");
        for provider in ["sensenova", ""] {
            let p = t
                .price_for(provider, "sensenova-u1.5-lite")
                .unwrap_or_else(|| panic!("{provider:?}/sensenova-u1.5-lite 应有原生价"));
            assert_eq!(p.currency, Currency::Cny, "{provider:?} 应为 CNY");
            assert_eq!(p.provenance, PriceProvenance::NativeOfficial);
            assert_eq!(
                (p.input, p.output, p.cache_read),
                (Some(0.0), Some(0.0), Some(0.0)),
                "公测免费也必须登记为 0 价，不能留作未定价"
            );
        }
    }

    /// 守卫（用户复报 mimo 计费回落 USD）：mimo 双 key（mimo+mimo2）轮转时 routing 数组>1，
    /// single_provider_for 返 None，metering 以空串 provider 查价。空串兜底条目须存在且与具名
    /// mimo/mimo2 同价——这正面钉死 Codex 当初删除空串兜底的担忧「future 价差致误计费」：一旦
    /// 三键价漂移，此测试即红，逼维护者同步价或撤兜底。新增同厂同价 multi-provider 模型时在此扩列。
    #[test]
    fn builtin_empty_provider_mimo_fallback_matches_named() {
        let t = NativePriceTable::load_builtin().expect("内置原生价表应能解析");
        for model in ["mimo-v2.5-pro", "mimo-v2.5"] {
            let empty = t.price_for("", model).unwrap_or_else(|| {
                panic!("空串兜底 (\"\", {model}) 应存在——mimo 双 key 轮转计 CNY 的命门")
            });
            let named = t
                .price_for("mimo", model)
                .unwrap_or_else(|| panic!("具名 (mimo, {model}) 应存在"));
            let alt = t
                .price_for("mimo2", model)
                .unwrap_or_else(|| panic!("具名 (mimo2, {model}) 应存在"));
            assert_eq!(empty.currency, Currency::Cny, "{model} 空串兜底应为 CNY");
            assert_eq!(
                empty.provenance,
                PriceProvenance::NativeOfficial,
                "{model} 空串兜底应为 NativeOfficial"
            );
            // 三键同价（input/output/cache_read），否则空串兜底会与真实归因价分叉 → 误计费。
            assert_eq!(
                (empty.input, empty.output, empty.cache_read),
                (named.input, named.output, named.cache_read),
                "{model}: 空串兜底价须 ==（mimo）具名价"
            );
            assert_eq!(
                (empty.input, empty.output, empty.cache_read),
                (alt.input, alt.output, alt.cache_read),
                "{model}: 空串兜底价须 ==（mimo2）具名价"
            );
        }
    }

    /// 守卫（用户复报 MiniMax-M3 缺价 2026-06-20）：MiniMax-M3 / M2.7-highspeed 配多 key（minimax-cn
    /// 官方 + xyminimax 中继轮转）时 routing 数组>1，single_provider_for 返 None，metering 以空串 provider
    /// 查价。空串兜底条目须存在且与具名 minimax-cn / xyminimax 同价——同 mimo 段，正面钉死「删空串兜底
    /// 致缺价」回归：一旦三键价漂移，此测试即红，逼维护者同步价或撤兜底。
    #[test]
    fn builtin_empty_provider_minimax_fallback_matches_named() {
        let t = NativePriceTable::load_builtin().expect("内置原生价表应能解析");
        for model in ["MiniMax-M3", "MiniMax-M2.7-highspeed"] {
            let empty = t.price_for("", model).unwrap_or_else(|| {
                panic!("空串兜底 (\"\", {model}) 应存在——MiniMax 多 key 轮转计 CNY 的命门")
            });
            assert_eq!(empty.currency, Currency::Cny, "{model} 空串兜底应为 CNY");
            assert_eq!(
                empty.provenance,
                PriceProvenance::NativeOfficial,
                "{model} 空串兜底应为 NativeOfficial"
            );
            // 与具名官方键（minimax-cn）+ 中继键（xyminimax）同价，否则空串兜底会与真实归因价分叉 → 误计费。
            for named in ["minimax-cn", "xyminimax"] {
                let p = t
                    .price_for(named, model)
                    .unwrap_or_else(|| panic!("具名 ({named}, {model}) 应存在"));
                assert_eq!(
                    (empty.input, empty.output, empty.cache_read),
                    (p.input, p.output, p.cache_read),
                    "{model}: 空串兜底价须 ==（{named}）具名价"
                );
            }
        }
    }

    /// 守卫（用户拍板 2026-06-20 计费口径）：历史 deepseek-v4-flash 系 DeepSeek 原厂模型经商汤/英伟达转售，
    /// 计费按**历史原厂官网刊例价**（闲时 ¥1/¥2），与渠道无关——商汤公测 0 元仅我方进货成本、非对客户售价。故
    /// 空串兜底、sensenova 转售、deepseek 原厂三键须同为 DeepSeek 官网价（计费口径下无渠道价差，正面
    /// 消除 Codex「provider 价差致误计费」担忧）。
    #[test]
    fn builtin_deepseek_flash_bills_official_price_across_providers() {
        let t = NativePriceTable::load_builtin().expect("内置原生价表应能解析");
        let official = t
            .price_for("deepseek", "deepseek-v4-flash")
            .expect("DeepSeek 原厂 (deepseek, deepseek-v4-flash) 应存在");
        assert_eq!(official.input, Some(1.0), "DeepSeek 官网 input ¥1");
        assert_eq!(official.output, Some(2.0), "历史 DeepSeek 官网 output ¥2");
        // 转售渠道（sensenova）+ 空串兜底都须 == 原厂官网价（与渠道无关）。
        for provider in ["", "sensenova"] {
            let p = t
                .price_for(provider, "deepseek-v4-flash")
                .unwrap_or_else(|| panic!("({provider:?}, deepseek-v4-flash) 应存在"));
            assert_eq!(p.currency, Currency::Cny, "{provider:?} 应为 CNY");
            assert_eq!(
                (p.input, p.output, p.cache_read),
                (official.input, official.output, official.cache_read),
                "{provider:?}: 历史 deepseek-v4-flash 计费须 == 历史 DeepSeek 官网刊例价（与渠道无关）"
            );
        }
        let canonical = t
            .price_for("deepseek", "deepseek-flash")
            .expect("DeepSeek 原厂 (deepseek, deepseek-flash) 应存在");
        assert_eq!(
            (canonical.input, canonical.output, canonical.cache_read),
            (Some(1.0), Some(4.0), Some(0.02))
        );
    }

    /// 守卫（用户拍板 2026-06-20）：NVIDIA NIM 以带厂商前缀 alias 转售国产开源模型（单 provider=nvidia），
    /// 凡有国产同名的按**原厂国产官网刊例价**计（与走 NVIDIA 美国渠道无关）。验证每个带前缀键命中 CNY，
    /// 且与对应国产原厂键同价（单一真源，防两处漂移）。nvidia/nemotron-* 是 NVIDIA 自家、无国产同名，不在此列。
    #[test]
    fn builtin_nvidia_resold_models_bill_cn_official_price() {
        let t = NativePriceTable::load_builtin().expect("内置原生价表应能解析");
        // (NVIDIA 带前缀 alias, 国产原厂 provider, 国产原厂 model)
        for (nim_model, origin_provider, origin_model) in [
            (
                "deepseek-ai/deepseek-v4-flash",
                "deepseek",
                "deepseek-v4-flash",
            ),
            ("deepseek-ai/deepseek-v4-pro", "deepseek", "deepseek-v4-pro"),
            ("moonshotai/kimi-k2.6", "moonshotai-cn", "kimi-k2.6"),
            ("z-ai/glm-5.1", "zhipuai", "glm-5.1"),
        ] {
            let nim = t
                .price_for("nvidia", nim_model)
                .unwrap_or_else(|| panic!("(nvidia, {nim_model}) 应有国产官网价"));
            let origin = t
                .price_for(origin_provider, origin_model)
                .unwrap_or_else(|| panic!("国产原厂 ({origin_provider}, {origin_model}) 应存在"));
            assert_eq!(nim.currency, Currency::Cny, "{nim_model} 应为 CNY 非 USD");
            assert_eq!(
                (nim.input, nim.output, nim.cache_read),
                (origin.input, origin.output, origin.cache_read),
                "{nim_model}: NVIDIA 渠道须按国产原厂官网价（== {origin_provider}/{origin_model}）"
            );
        }
        // step-3.7-flash 国产原厂段未录此型号（表内仅 step-2-16k），按阶跃官网单列录入，单独验 CNY。
        let step = t
            .price_for("nvidia", "stepfun-ai/step-3.7-flash")
            .expect("(nvidia, stepfun-ai/step-3.7-flash) 应有价");
        assert_eq!(step.currency, Currency::Cny, "step-3.7-flash 应为 CNY");
        assert_eq!(step.input, Some(1.35), "阶跃官网 input");
        assert_eq!(step.output, Some(8.1), "阶跃官网 output");
    }

    const STALE_FIXTURE: &str = r#"
[[price]]
provider = "a"
model = "old"
currency = "cny"
as_of = "2026-01-01"
input = 1.0
output = 2.0

[[price]]
provider = "a"
model = "fresh"
currency = "cny"
as_of = "2026-06-10"
input = 1.0
output = 2.0

[[price]]
provider = "a"
model = "no_date"
currency = "cny"
input = 1.0
output = 2.0
"#;

    #[test]
    fn stale_entries_flags_old_and_missing_dates() {
        let t = NativePriceTable::from_toml_str(STALE_FIXTURE).expect("应解析");
        let stale = t.stale_entries("2026-06-01");
        // old(早于 cutoff) + no_date(缺 as_of) 陈旧；fresh(晚于 cutoff)不陈旧。
        let keys: Vec<(&str, &str)> = stale
            .iter()
            .map(|s| (s.provider.as_str(), s.model.as_str()))
            .collect();
        assert_eq!(
            keys,
            vec![("a", "no_date"), ("a", "old")],
            "应只标 old + no_date，且按键稳定排序；实得 {keys:?}"
        );
        // 缺 as_of 的条目 as_of 字段为 None（warn 时显示「未录入」）。
        let no_date = stale.iter().find(|s| s.model == "no_date").unwrap();
        assert_eq!(no_date.as_of, None);
        let old = stale.iter().find(|s| s.model == "old").unwrap();
        assert_eq!(old.as_of.as_deref(), Some("2026-01-01"));
    }

    #[test]
    fn stale_entries_cutoff_is_exclusive_on_equal_date() {
        // as_of == cutoff 不算陈旧（恰满阈值的当天仍新鲜；strict `<`）。
        let t = NativePriceTable::from_toml_str(STALE_FIXTURE).expect("应解析");
        assert!(
            t.stale_entries("2026-06-10")
                .iter()
                .all(|s| s.model != "fresh"),
            "as_of==cutoff 的 fresh 不应被标陈旧"
        );
        // cutoff 在远古 → 全不陈旧（仅缺 as_of 的 no_date 仍陈旧）。
        let ancient = t.stale_entries("2000-01-01");
        assert_eq!(
            ancient.iter().map(|s| s.model.as_str()).collect::<Vec<_>>(),
            vec!["no_date"],
            "远古 cutoff 下只剩缺 as_of 的陈旧"
        );
    }

    #[test]
    fn builtin_as_of_dates_are_well_formed_iso() {
        // 守卫：字典序陈旧比较的前提是 as_of 为零填充 ISO `YYYY-MM-DD`。若有人录入非 ISO（如 "2026-6-4"
        // 或 "June 2026"），字典序比较会错判陈旧——此处钉死格式，逼维护者按规范录入（缺 as_of 允许：
        // 由 stale_entries 计为陈旧并告警，本身就是被盯住的状态）。
        let t = NativePriceTable::load_builtin().expect("内置原生价表应能解析");
        for ((provider, model), p) in &t.prices {
            if let Some(d) = &p.as_of {
                let bytes = d.as_bytes();
                let shape_ok = bytes.len() == 10
                    && bytes[4] == b'-'
                    && bytes[7] == b'-'
                    && bytes.iter().enumerate().all(|(i, b)| {
                        if i == 4 || i == 7 {
                            true
                        } else {
                            b.is_ascii_digit()
                        }
                    });
                assert!(
                    shape_ok,
                    "{provider}/{model} 的 as_of={d:?} 非零填充 ISO YYYY-MM-DD（字典序陈旧比较要求此格式）"
                );
            }
        }
    }
}
