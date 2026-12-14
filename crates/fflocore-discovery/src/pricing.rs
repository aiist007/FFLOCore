//! 价格领域类型——所有价格归一到「每百万 token」。USD 来自 vendored 种子(规范基底)；
//! CNY 来自国产官网刊例价(P2 抓取，原生端点优先)。每条带 provenance + as_of + 来源 URL。

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Currency {
    #[default]
    Usd,
    Cny,
}

/// 价格来源 + 优先级（原生官方 RMB > 规范 USD 种子 > 探测确认 > 无）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PriceProvenance {
    /// 国产官网刊例价(CNY)，P2 抓取。
    NativeOfficial,
    /// P3 真实最小闭环调用确认的实际计费口径。
    ClosedLoopProbe,
    /// models.dev cost(USD)。
    SeedModelsDev,
    /// LiteLLM input/output/cache(USD)。
    SeedLiteLlm,
    #[default]
    None,
}

impl PriceProvenance {
    /// 合并优先级：原生官方 > 闭环探测 > 种子 > 无。
    pub fn rank(self) -> u8 {
        match self {
            Self::NativeOfficial => 4,
            Self::ClosedLoopProbe => 3,
            Self::SeedModelsDev | Self::SeedLiteLlm => 2,
            Self::None => 0,
        }
    }
}

/// 分档价（国产特有：上下文长度档 / 峰谷时段 / 促销）。
///
/// 两类可计费档**编码方式刻意不同**，因厂商刊例语义本就不同：
/// - **上下文长度档**（`context_*`）载**绝对档价** `input`/`output`/`cache_read`，整笔替换基价（见 [`PriceTier::context_band`]）。
/// - **峰谷时段档**（`peak_*`/`offpeak_*`）载**倍率** [`multiplier`](Self::multiplier)，因厂商刊例即按倍率发布
///   且**适用所有计费项**（DeepSeek：「高峰时段价格为平时价格 2 倍，适用所有计费项」）——绝对价编码无法表达
///   缓存读/写价同步翻倍，倍率编码天然覆盖四项且与上下文档可叠乘。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PriceTier {
    /// 自由串，但**可计费档须用规范语法**（计费消费它）：
    /// - 上下文长度档：`context_gt_<N>` / `context_<LO>_plus` / `context_<LO>_<HI>`（见 [`PriceTier::context_band`]）
    /// - 峰谷时段档：`peak_<HHMM>_<HHMM>` / `offpeak_<HHMM>_<HHMM>`（见 [`PriceTier::time_window`]）
    ///
    /// 其余自由串（如 `promo`）计费侧忽略、按基价计（committed 价表有守卫禁止静默混入，见 native_price.rs）。
    pub kind: String,
    /// 上下文档的绝对档价（每百万 token）。时段档不用此项（用 [`multiplier`](Self::multiplier)）。
    pub input: Option<f64>,
    /// 同 [`input`](Self::input)。
    pub output: Option<f64>,
    /// 上下文档的缓存读取价（每百万 token）；缺失时计费侧回退表级 `cache_read`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<f64>,
    /// **时段档倍率**：命中该时段时对**全部计费项**（input/output/cache_read/cache_write）整体乘算，
    /// `2.0` = 高峰翻倍、`0.5` = 错峰五折。上下文档不用此项（守卫禁止二者混用，避免「档价 × 倍率」歧义）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multiplier: Option<f64>,
}

/// 上下文长度档区间：单请求输入长度落在 `(gt, lte]` 时该档生效。国产刊例口径=按输入长度
/// **整笔换档**（非边际累进），基础 `input`/`output`/`cache_read` 即最低档。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextBand {
    /// exclusive 下界（tokens）：恰在边界归低档（不超收）。
    pub gt: u64,
    /// inclusive 上界（tokens）；`None` = 无上界。
    pub lte: Option<u64>,
}

impl ContextBand {
    /// 输入长度是否落在本档 `(gt, lte]`。
    pub fn contains(&self, input_tokens: u64) -> bool {
        input_tokens > self.gt && self.lte.is_none_or(|hi| input_tokens <= hi)
    }
}

/// 峰谷时段档的生效时窗（**当地墙钟**，`[start, end)` 半开）。以「零点起分钟数」表达，
/// `start > end` = 跨零点（如 `offpeak_2300_0700`）。
///
/// ⚠️ **时区约定 = 北京时间（UTC+8，中国无夏令时）**：当前所有峰谷刊例均出自国产厂商、按北京时间发布
/// （DeepSeek「北京时间 09:00–12:00 / 14:00–18:00」）。判窗口的偏移常量与换算在计费侧单点收口，见
/// `fflocore-metering` 的 `cost::PRICE_WINDOW_UTC_OFFSET`。**若日后有按其他时区发布峰谷价的厂商，
/// 须先把偏移做成 tier 维字段再录入**——绝不用本 kind 直接录非北京时区的窗口（会静默错判时段）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeWindow {
    /// 起点（含），零点起分钟数 `0..1440`。
    pub start_min: u32,
    /// 终点（不含），零点起分钟数 `0..=1440`。
    pub end_min: u32,
}

impl TimeWindow {
    /// 当地墙钟的「零点起分钟数」是否落在本时窗 `[start, end)`；`start > end` 按跨零点判。
    ///
    /// 半开区间取厂商刊例通行口径（「09:00～12:00」= 09:00:00 起、12:00:00 整已不在内）；边界点归窗外
    /// 对高峰档即「不加价」，方向安全（D4 不超收）。
    pub fn contains(&self, minute_of_day: u32) -> bool {
        if self.start_min <= self.end_min {
            minute_of_day >= self.start_min && minute_of_day < self.end_min
        } else {
            // 跨零点：[start, 24:00) ∪ [00:00, end)
            minute_of_day >= self.start_min || minute_of_day < self.end_min
        }
    }
}

/// `"0900"` → 540（零点起分钟数）。严格四位 `HHMM`，`HH<24` 且 `MM<60`；否则 `None`。
fn parse_hhmm(s: &str) -> Option<u32> {
    if s.len() != 4 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (h, m) = (s[..2].parse::<u32>().ok()?, s[2..].parse::<u32>().ok()?);
    (h < 24 && m < 60).then_some(h * 60 + m)
}

impl PriceTier {
    /// 解析 `kind` 的**峰谷时段档**语法 → 生效时窗（北京时间，见 [`TimeWindow`]）；非时段档或畸形串返回
    /// `None`，计费侧忽略该档、按未加价处理（方向安全：高峰档解析失败=不加价，绝不误加价）。
    ///
    /// 规范语法（`HHMM` 严格四位 24 小时制）：
    /// - `peak_<HHMM>_<HHMM>`：高峰加价档（如 `peak_0900_1200`）
    /// - `offpeak_<HHMM>_<HHMM>`：错峰折扣档（如 `offpeak_0030_0830`）
    ///
    /// 起止相同（零长/全天歧义）视为无效。两个前缀**语义上只是可读性标签**——真正决定加价还是打折的是
    /// [`multiplier`](Self::multiplier) 的取值（>1 加价、<1 打折），解析口径完全一致。
    pub fn time_window(&self) -> Option<TimeWindow> {
        let rest = self
            .kind
            .strip_prefix("peak_")
            .or_else(|| self.kind.strip_prefix("offpeak_"))?;
        let (lo, hi) = rest.split_once('_')?;
        let (start_min, end_min) = (parse_hhmm(lo)?, parse_hhmm(hi)?);
        (start_min != end_min).then_some(TimeWindow { start_min, end_min })
    }

    /// 解析 `kind` 的上下文档语法 → 生效区间；非上下文档（时段/促销等自由串）或畸形串返回
    /// `None`，计费侧按基价处理（方向安全：只少计不超收，绝不误吃折扣档）。
    ///
    /// 规范语法（数量可带后缀 k=1024、m=1024²，与上下文窗口口径一致；厂商刊例对「32K」等
    /// 边界基数表述含糊时，1024 基阈值更大 → 换档更晚 → 不超收）：
    /// - `context_gt_<N>`：input > N（如 `context_gt_512k`）
    /// - `context_<LO>_plus`：input > LO（如 `context_32k_plus`）
    /// - `context_<LO>_<HI>`：LO < input ≤ HI（如 `context_32k_128k`；LO ≥ HI 视为无效）
    pub fn context_band(&self) -> Option<ContextBand> {
        let rest = self.kind.strip_prefix("context_")?;
        match *rest.split('_').collect::<Vec<_>>().as_slice() {
            ["gt", n] => Some(ContextBand {
                gt: parse_token_count(n)?,
                lte: None,
            }),
            [lo, "plus"] => Some(ContextBand {
                gt: parse_token_count(lo)?,
                lte: None,
            }),
            [lo, hi] => {
                let (lo, hi) = (parse_token_count(lo)?, parse_token_count(hi)?);
                (lo < hi).then_some(ContextBand {
                    gt: lo,
                    lte: Some(hi),
                })
            }
            _ => None,
        }
    }
}

/// `"32k"` / `"1m"` / `"512000"` → token 数（k=1024、m=1024²）。
fn parse_token_count(s: &str) -> Option<u64> {
    let (digits, mult) = match s.as_bytes().last()? {
        b'k' | b'K' => (&s[..s.len() - 1], 1024u64),
        b'm' | b'M' => (&s[..s.len() - 1], 1024 * 1024),
        _ => (s, 1),
    };
    digits.parse::<u64>().ok()?.checked_mul(mult)
}

/// 单位统一：每百万 token。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Pricing {
    pub currency: Currency,
    pub provenance: PriceProvenance,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<f64>,
    /// prompt-cache 写入(Anthropic/DeepSeek)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<f64>,
    /// 缓存命中。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<f64>,
    /// provider 托管工具按次费(普通 fn-calling 无此项=走 token)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_tool_call: Option<f64>,
    /// 生成类**按秒**计费的每秒价（USD，ADR 0017 D4 非 token 维度）。视频(Veo `durationSeconds`×此价)等
    /// 无 token 价但按时长计费的标的用此项；与 token 价目互斥（视频上游无 token 价）。计费走
    /// [`generation_cost`](../../fflocore-metering/src/cost.rs)，**不**进 token `cost()`/`is_priceable()` 口径
    /// （二者是 token 维度单一真源，掺入按秒会破坏其「is_priceable ⟺ cost=Some」不变量）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_per_second: Option<f64>,
    /// 生成类**按字符**计费的每字符价（ADR 0017 D4 非 token 维度，对偶 [`output_per_second`](Self::output_per_second)）。
    /// 文生音 TTS（小米 MiMo `mimo-v2.5-tts` 系列）业界按朗读**文本字符数**计费而非 token：
    /// `cost = billed_characters × output_per_character`。**原值口径**（非 /1M）——厂商若刊「X 元/万字」则录 X/10000。
    /// 与 token 价目互斥（TTS 不按 token 计），计费走 [`character_cost`](../../fflocore-metering/src/cost.rs)，
    /// **不**进 token `cost()`/`is_priceable()` 口径（守「is_priceable ⟺ token cost=Some」不变量）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_per_character: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tiers: Vec<PriceTier>,
    /// ISO 日期。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_of: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
}

impl Pricing {
    /// 取优先级高者（同级保留 a）；用于多源合并。
    pub fn pick(a: &Pricing, b: &Pricing) -> Pricing {
        if b.provenance.rank() > a.provenance.rank() {
            b.clone()
        } else {
            a.clone()
        }
    }

    /// 无任何价格信号（input/output/cache_read/output_per_second/output_per_character/tiers 全空）。
    pub fn is_empty(&self) -> bool {
        self.input.is_none()
            && self.output.is_none()
            && self.cache_read.is_none()
            && self.output_per_second.is_none()
            && self.output_per_character.is_none()
            && self.tiers.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pricing_merge_prefers_higher_provenance() {
        let usd = Pricing {
            input: Some(0.27),
            output: Some(1.1),
            currency: Currency::Usd,
            provenance: PriceProvenance::SeedModelsDev,
            ..Pricing::default()
        };
        let cny = Pricing {
            input: Some(2.0),
            output: Some(8.0),
            currency: Currency::Cny,
            provenance: PriceProvenance::NativeOfficial,
            ..Pricing::default()
        };
        // 原生 RMB 刊例价优先级高于 USD 转售/规范价
        assert_eq!(Pricing::pick(&usd, &cny).currency, Currency::Cny);
        assert_eq!(Pricing::pick(&cny, &usd).currency, Currency::Cny);
    }

    #[test]
    fn pricing_default_is_empty() {
        let p = Pricing::default();
        assert!(p.input.is_none() && p.output.is_none() && p.tiers.is_empty());
    }

    fn tier(kind: &str) -> PriceTier {
        PriceTier {
            kind: kind.into(),
            input: None,
            output: None,
            cache_read: None,
            multiplier: None,
        }
    }

    fn band(kind: &str) -> Option<ContextBand> {
        tier(kind).context_band()
    }

    fn window(kind: &str) -> Option<TimeWindow> {
        tier(kind).time_window()
    }

    #[test]
    fn context_band_parses_canonical_kinds() {
        // 三种规范语法（k=1024、m=1024²，与上下文窗口口径一致）。
        assert_eq!(
            band("context_gt_512k"),
            Some(ContextBand {
                gt: 512 * 1024,
                lte: None
            })
        );
        assert_eq!(
            band("context_32k_plus"),
            Some(ContextBand {
                gt: 32 * 1024,
                lte: None
            })
        );
        assert_eq!(
            band("context_32k_128k"),
            Some(ContextBand {
                gt: 32 * 1024,
                lte: Some(128 * 1024)
            })
        );
        // 无后缀=裸 token 数；m=1024²。
        assert_eq!(
            band("context_gt_512000"),
            Some(ContextBand {
                gt: 512_000,
                lte: None
            })
        );
        assert_eq!(
            band("context_1m_2m"),
            Some(ContextBand {
                gt: 1 << 20,
                lte: Some(2 << 20)
            })
        );
    }

    #[test]
    fn context_band_rejects_non_context_or_malformed_kinds() {
        // 非上下文档（错峰/促销）与畸形串 → None（计费侧按基价，方向安全）。
        for k in [
            "offpeak_0030_0830",
            "promo",
            "context<=128k",    // 旧文档示例风格，非规范语法
            "context_128k_32k", // 倒序区间
            "context_abc_plus",
            "context_gt_",
            "context_gt_k",                     // 空数字
            "context_gt_18446744073709551615k", // u64::MAX×1024 溢出 → None（方向安全）
            "context_32k",
            "context_32k_64k_96k",
        ] {
            assert_eq!(band(k), None, "kind={k} 不应解析为上下文档");
        }
    }

    #[test]
    fn time_window_parses_canonical_kinds() {
        // DeepSeek 公告的两个高峰段（北京时间 09:00–12:00 / 14:00–18:00）。
        assert_eq!(
            window("peak_0900_1200"),
            Some(TimeWindow {
                start_min: 9 * 60,
                end_min: 12 * 60
            })
        );
        assert_eq!(
            window("peak_1400_1800"),
            Some(TimeWindow {
                start_min: 14 * 60,
                end_min: 18 * 60
            })
        );
        // 错峰折扣档（DeepSeek 历史形态）：非整点分钟须精确解析。
        assert_eq!(
            window("offpeak_0030_0830"),
            Some(TimeWindow {
                start_min: 30,
                end_min: 8 * 60 + 30
            })
        );
        // 跨零点档：start > end 合法（判窗口时按 [start,24:00)∪[00:00,end)）。
        assert_eq!(
            window("offpeak_2300_0700"),
            Some(TimeWindow {
                start_min: 23 * 60,
                end_min: 7 * 60
            })
        );
    }

    #[test]
    fn time_window_rejects_non_time_or_malformed_kinds() {
        for k in [
            "context_gt_512k", // 上下文档不是时段档
            "promo",
            "peak_900_1200",     // 非四位
            "peak_09:00_12:00",  // 带冒号
            "peak_2400_0100",    // HH=24 非法
            "peak_0960_1200",    // MM=60 非法
            "peak_0900",         // 缺终点
            "peak_0900_1200_x",  // 终点含多余段（split_once 后 "1200_x" 非四位数字）
            "peak_1200_1200",    // 零长/全天歧义
            "peak__0900",        // 空起点
            "peakish_0900_1200", // 前缀不精确匹配
        ] {
            assert_eq!(window(k), None, "kind={k} 不应解析为时段档");
        }
    }

    #[test]
    fn time_window_is_half_open_and_wraps_midnight() {
        let w = window("peak_0900_1200").unwrap();
        assert!(!w.contains(8 * 60 + 59), "窗前不命中");
        assert!(w.contains(9 * 60), "起点含（inclusive）");
        assert!(w.contains(11 * 60 + 59));
        assert!(
            !w.contains(12 * 60),
            "终点不含（半开）——高峰边界归窗外=不加价"
        );
        // 跨零点：深夜与凌晨都命中，白天不命中。
        let w = window("offpeak_2300_0700").unwrap();
        assert!(w.contains(23 * 60));
        assert!(w.contains(0), "零点命中");
        assert!(w.contains(6 * 60 + 59));
        assert!(!w.contains(7 * 60), "终点不含");
        assert!(!w.contains(12 * 60));
    }

    #[test]
    fn tier_kinds_are_either_context_or_time_never_both() {
        // 两类语法互斥（守卫据此二选一分派；同一 kind 同时被两边认领会导致计费歧义）。
        for k in [
            "context_gt_512k",
            "context_32k_128k",
            "peak_0900_1200",
            "offpeak_0030_0830",
        ] {
            let t = tier(k);
            assert!(
                t.context_band().is_some() ^ t.time_window().is_some(),
                "kind={k} 应恰被一类语法认领"
            );
        }
    }

    #[test]
    fn context_band_boundaries_are_gt_lte() {
        // 区间语义 (gt, lte]：恰在下界归低档（不超收）、上界 inclusive。
        let b = band("context_32k_128k").unwrap();
        assert!(!b.contains(32 * 1024), "恰在下界=归低档");
        assert!(b.contains(32 * 1024 + 1));
        assert!(b.contains(128 * 1024), "上界 inclusive");
        assert!(!b.contains(128 * 1024 + 1));
        let open = band("context_gt_512k").unwrap();
        assert!(!open.contains(512 * 1024));
        assert!(open.contains(512 * 1024 + 1));
    }
}
