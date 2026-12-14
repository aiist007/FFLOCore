//! 运行期模型库 overlay —— 把「价表 + 能力/上下文 override」从编译期内嵌变成**运行期可热加载叠加层**。
//!
//! 单一 TOML 文件含两段：`[[price]]`（同 `native_prices.cn.toml` schema）+ `[[override]]`（同
//! `overrides.toml` schema）。叠在内置之上、优先级最高（价覆盖内置同键、override prepend 到内置之前），
//! 令「改价 / 补上下文 / 接新中转站模型」**免重建网关**即生效——计费 sink / 预算闸 / 展示三处共享同一
//! `ArcSwap<Resolver>`，上传 overlay 后一次热换全见（见 `fflocore-gateway` `swap_model_library`）。
//!
//! 本模块只**解析 / 组装**：语义校验（币种 / `source_url` / `as_of` 强制）归上传端点的人工闸，与内置
//! `native_prices` 同口径（数字绝不抓取、不臆造，由维护者带 source 录入核对）。

use std::collections::BTreeMap;

use serde::Serialize;

use crate::native_price::NativePriceTable;
use crate::pricing::Pricing;
use crate::resolver::{OverrideEntry, Overrides};

/// 运行期模型库 overlay：价表 + 能力/上下文 override 两段，叠加进内置 `Resolver`。
///
/// 两段共存一个 TOML 文件——各段解析器（[`NativePriceTable::from_toml_str`] /
/// [`Overrides::from_toml_str`]）默认**忽略对方的未知顶层键**（serde 缺省行为），故 `[[price]]` 与
/// `[[override]]` 互不干扰。空 overlay（无任何条目）叠加是 no-op，`Resolver` 行为与纯内置一致。
#[derive(Debug, Clone, Default)]
pub struct ModelLibraryOverlay {
    prices: NativePriceTable,
    overrides: Overrides,
}

impl ModelLibraryOverlay {
    /// 从单一 TOML 文本解析两段（`[[price]]` + `[[override]]`）。任一段语法错 → `Err`（上传端点据此返 400）。
    pub fn from_toml_str(s: &str) -> Result<Self, toml::de::Error> {
        Ok(Self {
            prices: NativePriceTable::from_toml_str(s)?,
            overrides: Overrides::from_toml_str(s)?,
        })
    }

    /// 价条目数（`[[price]]` 段）。
    pub fn price_count(&self) -> usize {
        self.prices.len()
    }

    /// override 条目数（`[[override]]` 段）。
    pub fn override_count(&self) -> usize {
        self.overrides.len()
    }

    /// 两段皆空（无任何 overlay 条目）。
    pub fn is_empty(&self) -> bool {
        self.prices.is_empty() && self.overrides.is_empty()
    }

    /// 拆出两段供 [`Resolver::with_overlay`](crate::resolver::Resolver::with_overlay) 消费。
    pub(crate) fn into_parts(self) -> (NativePriceTable, Overrides) {
        (self.prices, self.overrides)
    }

    /// 计算「自 `self`（当前在盘 overlay）变为 `new`（拟上传 overlay）」的条目级 diff——上传前 dry-run 预览用。
    ///
    /// 价 / override 各按 `(provider, model)` 键分三栏：**新增**（new 有 self 无）/ **改动**（同键值不同）/
    /// **删除**（self 有 new 无）。**删除栏是安全闸**——管理员据此发现「基于陈旧导出编辑导致静默删条目」（替换式
    /// 上传最毒的炸点）。override 同键取首条对齐 [`Overrides`] 的 find「具名首个匹配」语义。
    pub fn diff(&self, new: &ModelLibraryOverlay) -> OverlayDiff {
        let mut d = OverlayDiff::default();

        // ── 价表：(provider, model) → Pricing（Pricing 派生 PartialEq，逐字段比） ──
        let old_p: BTreeMap<_, _> = self.prices.iter().collect();
        let new_p: BTreeMap<_, _> = new.prices.iter().collect();
        for (k, v) in &new_p {
            match old_p.get(*k) {
                None => d.prices_added.push(key_label(&k.0, &k.1)),
                // 改动栏带新旧全价，让管理员在预览里肉眼核量级（防 /1M vs /1、/万字差千倍这类填错）。
                Some(ov) if **ov != **v => d.prices_changed.push(PriceChange {
                    label: key_label(&k.0, &k.1),
                    old: (**ov).clone(),
                    new: (**v).clone(),
                }),
                _ => {}
            }
        }
        for k in old_p.keys() {
            if !new_p.contains_key(*k) {
                d.prices_removed.push(key_label(&k.0, &k.1));
            }
        }

        // ── override：(provider_id, model_id) → OverrideEntry（首条胜，对齐 find 语义） ──
        let old_o = override_index(self);
        let new_o = override_index(new);
        for (k, v) in &new_o {
            match old_o.get(k) {
                None => d.overrides_added.push(key_label(&k.0, &k.1)),
                Some(ov) if **ov != **v => d.overrides_changed.push(key_label(&k.0, &k.1)),
                _ => {}
            }
        }
        for k in old_o.keys() {
            if !new_o.contains_key(k) {
                d.overrides_removed.push(key_label(&k.0, &k.1));
            }
        }
        d
    }
}

/// overlay 上传前的「将变更」预览（dry-run）：相对当前在盘 overlay，按 `(provider, model)` 键算出价 + override
/// 各自的「新增 / 改动 / 删除」三栏。标识为 `provider/model`（空 provider 显示为 `""`，醒目其为空键兜底）。
#[derive(Debug, Default, Clone, PartialEq, Serialize)]
pub struct OverlayDiff {
    pub prices_added: Vec<String>,
    /// 价改动（同键值不同）：带新旧全价供肉眼核量级（见 [`PriceChange`]）。
    pub prices_changed: Vec<PriceChange>,
    pub prices_removed: Vec<String>,
    pub overrides_added: Vec<String>,
    pub overrides_changed: Vec<String>,
    pub overrides_removed: Vec<String>,
}

/// 价「改动」明细：同 `(provider, model)` 键的价从 `old` 改为 `new`——带新旧全价（currency/input/
/// output/cache/tiers…），让上传前预览能肉眼核量级（防 /1M vs /1、每万字 vs 每字符差千倍这类填错）。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PriceChange {
    pub label: String,
    pub old: Pricing,
    pub new: Pricing,
}

impl OverlayDiff {
    /// 是否无任何变更（上传内容与当前在盘逐条等价）。
    pub fn is_empty(&self) -> bool {
        self.prices_added.is_empty()
            && self.prices_changed.is_empty()
            && self.prices_removed.is_empty()
            && self.overrides_added.is_empty()
            && self.overrides_changed.is_empty()
            && self.overrides_removed.is_empty()
    }
}

/// 条目人工可读标识 `provider/model`；空 provider 显示为 `""`（醒目其走空键兜底）。
fn key_label(provider: &str, model: &str) -> String {
    let p = if provider.is_empty() {
        "\"\""
    } else {
        provider
    };
    format!("{p}/{model}")
}

/// 把 override 段索引成 `(provider_id, model_id) → &OverrideEntry`，同键取**首条**（对齐
/// [`Overrides`] 的 find「具名首个匹配」语义，diff 才与运行期实际命中一致）。
fn override_index(o: &ModelLibraryOverlay) -> BTreeMap<(String, String), &OverrideEntry> {
    let mut m = BTreeMap::new();
    for e in o.overrides.iter() {
        m.entry((e.provider_id.clone(), e.model_id.clone()))
            .or_insert(e);
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pricing::{Currency, PriceProvenance};
    use crate::resolver::Resolver;

    fn builtin() -> Resolver {
        Resolver::from_builtin().expect("内置种子应装配")
    }

    #[test]
    fn empty_overlay_leaves_resolver_unchanged() {
        // 空 overlay 叠加是 no-op：resolve 结果与纯内置完全一致。
        let overlay = ModelLibraryOverlay::from_toml_str("").expect("空 overlay 应解析");
        assert!(overlay.is_empty());
        assert_eq!(overlay.price_count(), 0);
        assert_eq!(overlay.override_count(), 0);
        let baseline = builtin().resolve("deepseek", "deepseek-chat");
        let with_overlay = builtin()
            .with_overlay(overlay)
            .resolve("deepseek", "deepseek-chat");
        assert_eq!(baseline, with_overlay);
    }

    #[test]
    fn overlay_price_overrides_builtin_same_key() {
        // 内置 deepseek/deepseek-chat 有 CNY 原生价；overlay 改价 → resolve 取 overlay 价（运行期覆盖编译期）。
        let overlay = ModelLibraryOverlay::from_toml_str(
            r#"
[[price]]
provider = "deepseek"
model = "deepseek-chat"
currency = "cny"
as_of = "2026-06-28"
source_url = "https://api-docs.deepseek.com/zh-cn/quick_start/pricing"
input = 99.0
output = 198.0
"#,
        )
        .expect("overlay 应解析");
        assert_eq!(overlay.price_count(), 1);
        let m = builtin()
            .with_overlay(overlay)
            .resolve("deepseek", "deepseek-chat");
        let p = m.capability.pricing.expect("应有价");
        assert_eq!(p.currency, Currency::Cny);
        assert_eq!(p.provenance, PriceProvenance::NativeOfficial);
        assert_eq!(p.input, Some(99.0), "overlay 价应覆盖内置同键");
        assert_eq!(p.output, Some(198.0));
    }

    #[test]
    fn overlay_adds_brand_new_model_with_price_and_context() {
        // overlay 接全新模型（内置无）：价 + 上下文同时经空 provider 键兜底命中——复刻中转站新接模型场景。
        let overlay = ModelLibraryOverlay::from_toml_str(
            r#"
[[price]]
provider = ""
model = "brand-new-relay-model"
currency = "cny"
as_of = "2026-06-28"
source_url = "https://example.com/pricing"
input = 5.0
output = 15.0

[[override]]
provider_id = ""
model_id = "brand-new-relay-model"
context_window = 262144
max_output = 32768
"#,
        )
        .expect("overlay 应解析");
        assert_eq!(overlay.price_count(), 1);
        assert_eq!(overlay.override_count(), 1);
        // 中转站单 provider（provider 名 ≠ 厂商 slug）→ 具名键 miss → 空键回退命中 overlay 价/上下文。
        let m = builtin()
            .with_overlay(overlay)
            .resolve("some-relay", "brand-new-relay-model");
        let p = m
            .capability
            .pricing
            .expect("overlay 新模型应有价（空键兜底）");
        assert_eq!(p.input, Some(5.0));
        assert_eq!(p.output, Some(15.0));
        assert_eq!(p.provenance, PriceProvenance::NativeOfficial);
        assert_eq!(
            m.capability.context_window,
            Some(262_144),
            "overlay 上下文应命中"
        );
        assert_eq!(m.capability.max_output, Some(32_768));
    }

    #[test]
    fn overlay_override_wins_over_builtin_override() {
        // overlay override prepend 到内置之前：同键 overlay 条目优先（find 取首个匹配）。
        // 内置对 mimo/mimo-v2.5 有 context_window=1_000_000；overlay 改成 512K → 取 overlay。
        let overlay = ModelLibraryOverlay::from_toml_str(
            r#"
[[override]]
provider_id = "mimo"
model_id = "mimo-v2.5"
context_window = 524288
"#,
        )
        .expect("overlay 应解析");
        let m = builtin().with_overlay(overlay).resolve("mimo", "mimo-v2.5");
        assert_eq!(
            m.capability.context_window,
            Some(524_288),
            "overlay override 应压过内置同键 override"
        );
    }

    #[test]
    fn diff_reports_added_changed_removed() {
        // current（在盘）：A 价 + override X；拟上传：A 价改、B 价新增、override X 删、override Y 新增。
        let current = ModelLibraryOverlay::from_toml_str(
            r#"
[[price]]
provider = "p"
model = "A"
currency = "cny"
as_of = "2026-06-28"
source_url = "https://x/p"
input = 1.0
output = 2.0

[[override]]
provider_id = "p"
model_id = "X"
context_window = 100000
"#,
        )
        .expect("current 应解析");
        let proposed = ModelLibraryOverlay::from_toml_str(
            r#"
[[price]]
provider = "p"
model = "A"
currency = "cny"
as_of = "2026-06-28"
source_url = "https://x/p"
input = 9.0
output = 2.0

[[price]]
provider = ""
model = "B"
currency = "cny"
as_of = "2026-06-28"
source_url = "https://x/p"
input = 5.0
output = 5.0

[[override]]
provider_id = "p"
model_id = "Y"
context_window = 200000
"#,
        )
        .expect("proposed 应解析");

        let d = current.diff(&proposed);
        assert_eq!(d.prices_changed.len(), 1, "A 价改动一条");
        assert_eq!(d.prices_changed[0].label, "p/A");
        assert_eq!(d.prices_changed[0].old.input, Some(1.0), "改动栏应带旧价");
        assert_eq!(d.prices_changed[0].new.input, Some(9.0), "改动栏应带新价");
        assert_eq!(
            d.prices_added,
            vec!["\"\"/B".to_string()],
            "B 新增(空 provider 显示为 \"\")"
        );
        assert!(d.prices_removed.is_empty(), "无价删除");
        assert_eq!(
            d.overrides_added,
            vec!["p/Y".to_string()],
            "Y override 新增"
        );
        assert_eq!(
            d.overrides_removed,
            vec!["p/X".to_string()],
            "X override 删除——安全闸应点名"
        );
        assert!(d.overrides_changed.is_empty());
        assert!(!d.is_empty(), "有变更");

        // 自比应无变更（幂等）。
        assert!(current.diff(&current).is_empty(), "同内容 diff 应为空");
    }
}
