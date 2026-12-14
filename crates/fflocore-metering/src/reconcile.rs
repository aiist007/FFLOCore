//! 读侧对账（F4.6）：账本落账成本 vs **当前**价目录重算成本的逐行比对（纯函数，kernel-free）。
//!
//! 「双口径」对内自洽——FFLOCore拿不到上游真实账单，故对账比对的是同一批 token 的两次定价：
//!   - **账本**：写入当时按当时价目录落账的 `cost`（`inference_usage.cost`）；
//!   - **重算**：用**当前**价目录（`Resolver` 当前生效价）+ 该行已记 token 经 [`crate::cost::cost`] 重算。
//!
//! 二者差异即「价目录自落账以来的漂移 / 历史计费偏差 / 漏价」——是价目录维护与计费正确性的对账信号，
//! 与 `fflocore_native_price_stale`（价表过期告警）配套。比对**严格同币种**（跨币种相减无意义 → 单列
//! [`ReconcileStatus::CurrencyShift`]），承袭账本「绝不跨币种相加」纪律。
//!
//! 「实付」口径（上游真账单）超出FFLOCore可观测面，本对账明确**不**声称比对实付——它是**账面自洽对账**：
//! 当前价目录是否仍能复现历史账本、以及历史账本是否反映了之后的价目录订正。

use fflocore_discovery::pricing::Pricing;
use fflocore_ir::IrUsage;

/// 单行对账判定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconcileStatus {
    /// 账本与重算一致（含双方皆无价；或同币种、差额在容差内）。
    Match,
    /// 双方有值、同币种、差额超容差——价目录漂移或历史计费偏差。
    Drift,
    /// 账本有计但当前价目录已无价（模型下架 / 价被删）——重算不出、账面值悬空。
    NowUnpriced,
    /// 账本无价（`cost=NULL`）但当前价目录有价——补价后旧行未回算。
    NewlyPriced,
    /// 双方有值但币种已变（如 USD seed → CNY native）——跨币种不相减，单列。
    CurrencyShift,
    /// 无法定位价目录（账本 `provider` 缺失，failover「宁缺勿错」不归因的行）——本就无从重算。
    /// 由对账编排方在 `provider` 缺失时直接赋；[`reconcile_record`] 自身不产出此态。
    Unresolvable,
}

impl ReconcileStatus {
    /// 稳定串（闭集；用于 API 序列化与 metric label，绝不高基数）。
    pub fn as_str(self) -> &'static str {
        match self {
            ReconcileStatus::Match => "match",
            ReconcileStatus::Drift => "drift",
            ReconcileStatus::NowUnpriced => "now_unpriced",
            ReconcileStatus::NewlyPriced => "newly_priced",
            ReconcileStatus::CurrencyShift => "currency_shift",
            ReconcileStatus::Unresolvable => "unresolvable",
        }
    }

    /// 是否为「需关注」态（非 `Match`）——对账报表据此聚合差异桶。
    pub fn is_discrepancy(self) -> bool {
        !matches!(self, ReconcileStatus::Match)
    }
}

/// 单行对账结果。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReconcileLine {
    /// 账本落账成本（`None` = `cost=NULL`）。
    pub ledger: Option<f64>,
    /// 当前价目录重算成本（`None` = 当前无价 / 不可计价）。
    pub recomputed: Option<f64>,
    /// 同币种且双方有值时 = `recomputed − ledger`，否则 `None`（跨币种 / 单边缺值不相减）。
    pub delta: Option<f64>,
    pub status: ReconcileStatus,
}

/// 浮点对账容差（绝对 + 相对）：重算与账本走**同一** [`crate::cost::cost`]，价目录未变时应逐位一致，
/// 故容差仅吸收 f64 舍入噪声，绝不掩盖真实价差。
const ABS_TOL: f64 = 1e-9;
const REL_TOL: f64 = 1e-9;

/// 账本成本 vs 当前价重算的逐行对账（纯函数）。
///
/// - `ledger_cost` / `ledger_currency`：账本行落账值（`inference_usage.cost` / `.currency`，snake-case `usd|cny`）。
/// - `usage`：该行已记 token（五维，由 `InferenceRecord` 重建）。
/// - `billed_seconds`：该行已记**按秒**量纲（`inference_usage.billed_seconds`，ADR 0017 D4）。`Some` =
///   生成类按秒行 → 用 [`crate::cost::generation_cost`] 重算（否则视频行 token 重算恒 `None` 会被误报 drift）；
///   `None` = 非按秒行。
/// - `billed_characters`：该行已记**按字符**量纲（`inference_usage.billed_characters`，ADR 0017 D4，对偶按秒）。
///   `Some` = 生成类按字符行（TTS）→ 用 [`crate::cost::character_cost`] 重算（否则 TTS 行 token 重算恒 `None`
///   会被误报）；`None` = 非按字符行。与 `billed_seconds` 互斥；二者皆 `None` = token 行走 token [`crate::cost::cost`]。
/// - `pricing`：**当前**价目录该模型条目（`None` = 当前矩阵对该模型无价 / 不可计价；此态产出
///   [`ReconcileStatus::NowUnpriced`] 或 `Match`，**不**代表无法定位——无法定位由编排方赋
///   [`ReconcileStatus::Unresolvable`]）。
/// - `occurred_at`：该账本行的 `created_at`，即**落账当时给它定价的墙钟**。必须传行自己的时刻、**绝不可传
///   `now()`**——峰谷时段档下用 `now()` 重算会把高峰行按当前时段复算，令全部跨窗口的行假报 [`ReconcileStatus::Drift`]
///   （2× 的差额，容差吸收不掉）。无时段档的价目对此参数不敏感（绝大多数模型）。
pub fn reconcile_record(
    ledger_cost: Option<f64>,
    ledger_currency: Option<&str>,
    usage: &IrUsage,
    billed_seconds: Option<u64>,
    billed_characters: Option<u64>,
    pricing: Option<&Pricing>,
    occurred_at: chrono::DateTime<chrono::Utc>,
) -> ReconcileLine {
    // 当前重算（缺价 / 不可计价 → None，镜像账本 cost=NULL 的口径，绝不兜底估价 D4）。维度与落账一致：
    // 有按秒量纲走 generation_cost、有按字符量纲走 character_cost、否则 token cost（与 [`crate::sink`] 落账分流
    // 同口径，重算才逐位可比）。两非 token 量纲互斥；同设按秒优先（实际由 handler 二择一构造，不会并存）。
    let recomputed = pricing.and_then(|p| match (billed_seconds, billed_characters) {
        (Some(secs), _) => crate::cost::generation_cost(secs, p),
        (_, Some(chars)) => crate::cost::character_cost(chars, p),
        _ => crate::cost::cost(usage, p, occurred_at),
    });
    match (ledger_cost, recomputed) {
        (None, None) => mk(None, None, None, ReconcileStatus::Match),
        (Some(l), None) => mk(Some(l), None, None, ReconcileStatus::NowUnpriced),
        (None, Some(r)) => mk(None, Some(r), None, ReconcileStatus::NewlyPriced),
        (Some(l), Some(r)) => {
            // 双方有值：recomputed=Some ⇒ pricing=Some。先看币种是否已变（跨币种不相减）。
            let cur_now = pricing.map(|p| crate::sink::currency_str(p.currency));
            if matches!((ledger_currency, cur_now), (Some(lc), Some(rc)) if lc != rc) {
                return mk(Some(l), Some(r), None, ReconcileStatus::CurrencyShift);
            }
            let delta = r - l;
            if delta.abs() <= ABS_TOL + REL_TOL * l.abs().max(r.abs()) {
                mk(Some(l), Some(r), Some(delta), ReconcileStatus::Match)
            } else {
                mk(Some(l), Some(r), Some(delta), ReconcileStatus::Drift)
            }
        }
    }
}

#[inline]
fn mk(
    ledger: Option<f64>,
    recomputed: Option<f64>,
    delta: Option<f64>,
    status: ReconcileStatus,
) -> ReconcileLine {
    ReconcileLine {
        ledger,
        recomputed,
        delta,
        status,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, TimeZone, Utc};
    use fflocore_discovery::pricing::{Currency, PriceProvenance, PriceTier, Pricing};
    use fflocore_ir::IrUsage;

    /// 北京时间某点整对应的 UTC 时刻（判窗口偏移 +8）。
    fn beijing(hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 8, 4, hour - 8, 0, 0).unwrap()
    }

    /// 不落任何时段档的墙钟（北京 20:00）——时段维度无关的既有用例沿用此薄封装。
    fn reconcile_record(
        ledger_cost: Option<f64>,
        ledger_currency: Option<&str>,
        usage: &IrUsage,
        billed_seconds: Option<u64>,
        billed_characters: Option<u64>,
        pricing: Option<&Pricing>,
    ) -> ReconcileLine {
        super::reconcile_record(
            ledger_cost,
            ledger_currency,
            usage,
            billed_seconds,
            billed_characters,
            pricing,
            beijing(20),
        )
    }

    fn usage(input: u64, output: u64) -> IrUsage {
        IrUsage {
            input_tokens: input,
            output_tokens: output,
            reasoning_tokens: 0,
            cached_tokens: 0,
            cache_write_tokens: 0,
        }
    }

    fn cny(input: f64, output: f64) -> Pricing {
        Pricing {
            currency: Currency::Cny,
            provenance: PriceProvenance::NativeOfficial,
            input: Some(input),
            output: Some(output),
            ..Pricing::default()
        }
    }

    #[test]
    fn both_unpriced_is_match() {
        let l = reconcile_record(None, None, &usage(1000, 1000), None, None, None);
        assert_eq!(l.status, ReconcileStatus::Match);
        assert_eq!(l.delta, None);
    }

    #[test]
    fn ledger_priced_now_unpriced() {
        // 账本有计，当前价目录无该模型价（下架）→ NowUnpriced。
        let l = reconcile_record(
            Some(0.01),
            Some("cny"),
            &usage(1000, 1000),
            None,
            None,
            None,
        );
        assert_eq!(l.status, ReconcileStatus::NowUnpriced);
        assert_eq!(l.recomputed, None);
    }

    #[test]
    fn ledger_null_now_priced() {
        // 账本 cost=NULL（落账时无价），当前补了价 → NewlyPriced。
        let p = cny(2.0, 8.0);
        let l = reconcile_record(
            None,
            None,
            &usage(1_000_000, 1_000_000),
            None,
            None,
            Some(&p),
        );
        assert_eq!(l.status, ReconcileStatus::NewlyPriced);
        assert_eq!(l.recomputed, Some(10.0)); // 1M·2 + 1M·8 ÷1e6
    }

    #[test]
    fn same_price_is_match() {
        // 账本值 = 当前价重算值（价目录未变）→ Match，delta≈0。
        let p = cny(2.0, 8.0);
        let l = reconcile_record(
            Some(10.0),
            Some("cny"),
            &usage(1_000_000, 1_000_000),
            None,
            None,
            Some(&p),
        );
        assert_eq!(l.status, ReconcileStatus::Match);
        assert!(l.delta.unwrap().abs() < 1e-9);
    }

    #[test]
    fn diverged_price_is_drift() {
        // 账本按旧价(input=2)落 10.0，当前价已涨(input=3)→ 重算 11.0 → Drift，delta=+1.0。
        let p = cny(3.0, 8.0);
        let l = reconcile_record(
            Some(10.0),
            Some("cny"),
            &usage(1_000_000, 1_000_000),
            None,
            None,
            Some(&p),
        );
        assert_eq!(l.status, ReconcileStatus::Drift);
        assert!((l.delta.unwrap() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn currency_shift_not_subtracted() {
        // 账本币种 usd，当前价目录已切 cny（USD seed → CNY native 升级）→ CurrencyShift，不相减。
        let p = cny(2.0, 8.0);
        let l = reconcile_record(
            Some(1.5),
            Some("usd"),
            &usage(1_000_000, 1_000_000),
            None,
            None,
            Some(&p),
        );
        assert_eq!(l.status, ReconcileStatus::CurrencyShift);
        assert_eq!(l.delta, None);
        assert_eq!(l.recomputed, Some(10.0)); // 重算值仍给出（同币种合计时各币种分桶）
    }

    /// 仅按秒价（USD per-second），无 token 价（视频标的如 Veo）。
    fn per_second(rate: f64) -> Pricing {
        Pricing {
            currency: Currency::Usd,
            provenance: PriceProvenance::SeedLiteLlm,
            output_per_second: Some(rate),
            ..Pricing::default()
        }
    }

    #[test]
    fn per_second_row_recomputes_by_seconds_match() {
        // 视频按秒行（billed_seconds=Some），价目录未变 → 按秒重算 = 落账 → Match。
        let p = per_second(0.4);
        let l = reconcile_record(
            Some(3.2),
            Some("usd"),
            &usage(0, 0),
            Some(8),
            None,
            Some(&p),
        );
        assert_eq!(l.status, ReconcileStatus::Match); // 8×0.4=3.2
        assert!(l.delta.unwrap().abs() < 1e-9);
        assert_eq!(l.recomputed, Some(3.2));
    }

    /// 承重回归：视频按秒行**不能**被 token 口径重算（恒得 None）误报 drift/NowUnpriced——
    /// reconcile 须据 `billed_seconds` 走 [`crate::cost::generation_cost`]，否则视频行全部假阳。
    #[test]
    fn per_second_row_not_falsely_drifted_by_token_path() {
        let p = per_second(0.4);
        // 带量纲（正确）：Match。
        let ok = reconcile_record(
            Some(3.2),
            Some("usd"),
            &usage(0, 0),
            Some(8),
            None,
            Some(&p),
        );
        assert_eq!(ok.status, ReconcileStatus::Match);
        // 不带量纲（反例：当作 token 行重算）：token cost 对仅按秒价恒 None → 会被误判 NowUnpriced。
        let wrong = reconcile_record(Some(3.2), Some("usd"), &usage(0, 0), None, None, Some(&p));
        assert_eq!(wrong.status, ReconcileStatus::NowUnpriced);
    }

    #[test]
    fn per_second_price_drift_detected() {
        // 账本按旧每秒价(0.4)落 3.2，当前涨到 0.5 → 重算 4.0 → Drift，delta=+0.8。
        let p = per_second(0.5);
        let l = reconcile_record(
            Some(3.2),
            Some("usd"),
            &usage(0, 0),
            Some(8),
            None,
            Some(&p),
        );
        assert_eq!(l.status, ReconcileStatus::Drift);
        assert!((l.delta.unwrap() - 0.8).abs() < 1e-9);
    }

    /// 仅按字符价（CNY per-character），无 token 价（文生音 TTS 如 MiMo）。
    fn per_character(rate: f64) -> Pricing {
        Pricing {
            currency: Currency::Cny,
            provenance: PriceProvenance::NativeOfficial,
            output_per_character: Some(rate),
            ..Pricing::default()
        }
    }

    #[test]
    fn per_character_row_recomputes_by_chars_match() {
        // TTS 按字符行（billed_characters=Some），价目录未变 → 按字符重算 = 落账 → Match。
        let p = per_character(0.0001); // 1 元/万字
        let l = reconcile_record(
            Some(1.2),
            Some("cny"),
            &usage(0, 0),
            None,
            Some(12_000),
            Some(&p),
        );
        assert_eq!(l.status, ReconcileStatus::Match); // 12000×0.0001=1.2
        assert!(l.delta.unwrap().abs() < 1e-9);
        assert_eq!(l.recomputed, Some(1.2));
    }

    /// 承重回归（对偶按秒）：TTS 按字符行**不能**被 token 口径重算（恒得 None）误报——reconcile 须据
    /// `billed_characters` 走 [`crate::cost::character_cost`]，否则 TTS 行全部假阳。
    #[test]
    fn per_character_row_not_falsely_drifted_by_token_path() {
        let p = per_character(0.0001);
        // 带量纲（正确）：Match。
        let ok = reconcile_record(
            Some(1.2),
            Some("cny"),
            &usage(0, 0),
            None,
            Some(12_000),
            Some(&p),
        );
        assert_eq!(ok.status, ReconcileStatus::Match);
        // 不带量纲（反例：当作 token 行重算）：token cost 对仅按字符价恒 None → 会被误判 NowUnpriced。
        let wrong = reconcile_record(Some(1.2), Some("cny"), &usage(0, 0), None, None, Some(&p));
        assert_eq!(wrong.status, ReconcileStatus::NowUnpriced);
    }

    #[test]
    fn per_character_price_drift_detected() {
        // 账本按旧每字符价(0.0001)落 1.2，当前涨到 0.0002 → 重算 2.4 → Drift，delta=+1.2。
        let p = per_character(0.0002);
        let l = reconcile_record(
            Some(1.2),
            Some("cny"),
            &usage(0, 0),
            None,
            Some(12_000),
            Some(&p),
        );
        assert_eq!(l.status, ReconcileStatus::Drift);
        assert!((l.delta.unwrap() - 1.2).abs() < 1e-9);
    }

    #[test]
    fn per_character_newly_priced_when_was_free() {
        // MiMo TTS 限时免费期落账 cost=NULL，日后补 output_per_character → 旧行重算出价 → NewlyPriced。
        let p = per_character(0.0001);
        let l = reconcile_record(None, None, &usage(0, 0), None, Some(12_000), Some(&p));
        assert_eq!(l.status, ReconcileStatus::NewlyPriced);
        assert_eq!(l.recomputed, Some(1.2));
    }

    /// 带峰谷档的价目：**必须用账本行自己的时刻重算**。高峰行按其落账时刻复算 → `Match`；
    /// 若误传「当前时刻」（此处以非高峰时刻模拟）→ 整整 2× 的 `Drift` 假报。这正是
    /// [`reconcile_record`] 要求传 `occurred_at` 而非 `now()` 的原因，也是账本 `created_at`
    /// 改由写侧显式落库（与定价同一时刻）的原因。
    #[test]
    fn peak_row_reconciles_against_its_own_timestamp_not_now() {
        let p = Pricing {
            tiers: vec![PriceTier {
                kind: "peak_0900_1200".into(),
                input: None,
                output: None,
                cache_read: None,
                multiplier: Some(2.0),
            }],
            ..cny(2.0, 8.0)
        };
        let u = usage(1_000_000, 0);
        // 该行落账于北京 10:00（高峰）→ 账本记 2.0 × 2 = 4.0。
        let ledger = 4.0;
        let ok = super::reconcile_record(
            Some(ledger),
            Some("cny"),
            &u,
            None,
            None,
            Some(&p),
            beijing(10),
        );
        assert_eq!(ok.status, ReconcileStatus::Match, "按行自身时刻重算应吻合");
        // 反例：误按非高峰时刻重算 → 少算一半 → 假报 Drift（钉死回归，防有人图省事传 now()）。
        let bad = super::reconcile_record(
            Some(ledger),
            Some("cny"),
            &u,
            None,
            None,
            Some(&p),
            beijing(20),
        );
        assert_eq!(
            bad.status,
            ReconcileStatus::Drift,
            "误传非高峰时刻必假报漂移——故绝不可传 now()"
        );
        assert!(
            (bad.delta.unwrap() + 2.0).abs() < 1e-9,
            "假报差额恰为高峰加价部分"
        );
    }
}
