//! 成本计算纯函数（kernel-free）。口径由 golden 用例钉死；缺价→`None`（D4：不超收、不兜底）。

use chrono::{DateTime, Utc};
use fflocore_discovery::pricing::Pricing;
use fflocore_ir::IrUsage;

/// 峰谷时段档判窗口的时区偏移 = **北京时间 UTC+8**（中国无夏令时，定值偏移即精确）。
///
/// 单点收口：[`PriceTier::time_window`](fflocore_discovery::pricing::PriceTier::time_window) 只解析
/// 「当地墙钟 HHMM」，落到哪个时区由此常量决定。当前所有峰谷刊例均为国产厂商按北京时间发布；日后若有
/// 按其他时区发布的厂商，须把偏移做成 tier 维字段，**不可**沿用本常量录入（会静默错判时段）。
///
/// 与 [`crate::budget`] 的预算重置窗口同为 UTC+8、同样用定值偏移不引 chrono-tz，但**刻意各自独立**：
/// 那是「我们的账期边界」，这是「厂商的刊例时段」，两者恰好同区不等于应当耦合。
const PRICE_WINDOW_UTC_OFFSET_SECS: i64 = 8 * 3600;

/// 成本（价格单位「每百万 token」→ 实际 token 成本）。任一子项单价缺失但有 token 时按已知项算（缺项计 0）；
/// **完全无价信号**（`input`/`output`/`cache_read` 全 `None` 且无正写入价）→ `None`（D4：未配价不超收、不兜底）。
///
/// 口径：`[(input−cached−cache_write)·in + output·out + cached·cache_read + cache_write·cache_write] × 峰谷倍率`，÷1e6；
/// 其中 `in`/`out`/`cache_read` 为**上下文分档生效价**（按 `input_tokens` 总长选档整笔换档，见 [`tiered_rates`]），非分档模型即基价。
///
/// `at` = **请求墙钟时刻**，仅用于判峰谷时段档（见 [`time_multiplier`]）；无时段档的价目（绝大多数模型）
/// 结果与 `at` 无关。两个维度**正交且可叠加**：先按输入长度选上下文档价，再整体乘时段倍率。
/// 调用方须传「计费口径的请求时刻」而非 `now()`——对账重算尤其必须传账本行的落账时刻，否则跨窗口重算必假报漂移。
///
/// ⚠️ **TZ 归一约定**：`IrUsage.input_tokens` **已含** `cached_tokens` **与** `cache_write_tokens`（OpenAI
/// `prompt_tokens` 为全量提示词；Anthropic/Bedrock/GCP Vertex Anthropic 把 cache 读 + cache creation 都主动加进
/// `input_tokens`，见 `tensorzero-types-providers`）。故缓存读/写部分须从 input **双扣**、各按自己的价计——否则同一批
/// token 被「input 价 + 缓存价」双重计费（超收）。`saturating_sub` 防边角；档内/表级 `cache_read` 价缺失时 cached **回退 input 价**。
///
/// ⚠️ **cache_write 槽语义重载**：Anthropic/Bedrock/GCP 是真 cache creation（溢价）；DeepSeek-native 把 cache **miss**
/// （正常价未命中）也塞进此槽。故写入价**仅取正值**为信号——非正（含 LiteLLM 对 DeepSeek 泄漏的 `0.0`）按 `None`
/// 处理、回退 input 价：对真 creation 按溢价计，对 DeepSeek miss 等同按 input 价计（正常价），两者皆正确、绝不白嫖。
/// 与 cache_read 的 `.or(input)` 不滤 0 不同（读折扣的 0 可能合法免费读），写槽的 0 对两种语义都不可信。
///
/// ⚠️ **reasoning 是 output 的明细子集，不是加项**（与上面 cached 之于 input 同律）：`IrUsage.output_tokens`
/// 来自 TZ 归一的 `output_tokens`，OpenAI 系即 `completion_tokens`——规范上**已含**推理 token；而
/// `reasoning_tokens` 取自 `completion_tokens_details.reasoning_tokens`，是同一批 token 的明细
/// （见 `fflocore_kernel::lift::lift_usage` 与出栈侧 `convert::openai_chat::usage_to_wire`）。故
/// **绝不能** `output + reasoning`，否则推理那部分按 output 价收两遍。
pub fn cost(u: &IrUsage, p: &Pricing, at: DateTime<Utc>) -> Option<f64> {
    if !is_priceable(p) {
        return None;
    }
    // 上下文分档（国产刊例）：生效 input/output/cache_read 价 = 命中档价，无档命中/非上下文档 = 基价。
    let (input_rate, output_rate, tier_cache_read_rate) = tiered_rates(u.input_tokens, p);
    // 仅"正值"算真写入价信号；非正(含 DeepSeek 泄漏的 0.0)按缺失处理。
    let cw_rate_signal = p.cache_write.filter(|&r| r > 0.0);
    let m = |tokens: u64, rate: Option<f64>| tokens as f64 * rate.unwrap_or(0.0);
    // input 含 cached + cache_write（TZ 归一），双扣避免双计。
    let non_cached_in = u
        .input_tokens
        .saturating_sub(u.cached_tokens)
        .saturating_sub(u.cache_write_tokens);
    let cached_rate = tier_cache_read_rate.or(p.cache_read).or(input_rate); // 缺档/表级缓存读价 → cached 按生效档 input 价（不漏计、不超收）
    let cache_write_rate = cw_rate_signal.or(input_rate); // 非正写入价 → 回退生效档 input（DeepSeek miss=正常价）
    // reasoning **不加**：它是 output_tokens 的明细子集（见函数文档末条），加了就是同一批 token 收两遍。
    let billable_out = u.output_tokens;
    // 峰谷时段倍率（厂商刊例「高峰 2×，适用所有计费项」）：对四项合计整体乘算，故缓存读/写同步翻倍/打折。
    let window_multiplier = time_multiplier(at, p);
    Some(
        (m(non_cached_in, input_rate)
            + m(billable_out, output_rate)
            + m(u.cached_tokens, cached_rate)
            + m(u.cache_write_tokens, cache_write_rate))
            * window_multiplier
            / 1_000_000.0,
    )
}

/// 请求时刻在**判窗口时区**（[`PRICE_WINDOW_UTC_OFFSET_SECS`]）的「零点起分钟数」。
/// `rem_euclid` 保证 1970 前的负时间戳也落在 `0..1440`（不 panic、不出负）。
fn minute_of_day_in_window_tz(at: DateTime<Utc>) -> u32 {
    ((at.timestamp() + PRICE_WINDOW_UTC_OFFSET_SECS).rem_euclid(86_400) / 60) as u32
}

/// 峰谷时段生效倍率：命中的时段档倍率，未命中任何时段档 = `1.0`（不加价不打折）。
///
/// - 仅认**可解析的时段档 kind** + **正倍率**；kind 畸形或倍率缺失/非正 → 该档忽略（高峰档失效=不加价，
///   方向安全 D4）。绝对 `input`/`output` 写在时段档上**不被消费**（时段档语义即倍率，见 `PriceTier`）。
/// - **多档同时命中取最小倍率**（D4：不超收）。committed 价表另有守卫禁止同模型时段档重叠，故实际不应发生；
///   此处是数据异常时的方向安全兜底。
fn time_multiplier(at: DateTime<Utc>, p: &Pricing) -> f64 {
    let minute = minute_of_day_in_window_tz(at);
    p.tiers
        .iter()
        .filter(|t| t.time_window().is_some_and(|w| w.contains(minute)))
        .filter_map(|t| t.multiplier)
        .filter(|r| *r > 0.0)
        .fold(None::<f64>, |acc, r| Some(acc.map_or(r, |a| a.min(r))))
        .unwrap_or(1.0)
}

/// 生成类**按秒**成本（ADR 0017 D4 非 token 维度）：`billed_seconds × output_per_second`。
/// 价无按秒维度（`output_per_second=None`）→ `None`（D4：未配价不超收、不兜底，账本落 `cost=NULL`）。
///
/// **与 token [`cost`] 互斥、刻意分离**：token 口径由 `cost`/[`is_priceable`] 单一真源把守，掺入按秒维度会破坏
/// 其「`is_priceable` ⟺ `cost=Some`」不变量（视频无 token 价 → token `cost` 恒 `None`）。调用方（sink/reconcile）
/// 按是否有 `billed_seconds` 量纲二选一：有秒走此函数、无秒走 token `cost`。货币/来源取自同一 [`Pricing`]。
pub fn generation_cost(billed_seconds: u64, p: &Pricing) -> Option<f64> {
    p.output_per_second.map(|rate| billed_seconds as f64 * rate)
}

/// 生成类**按字符**成本（ADR 0017 D4 非 token 维度，对偶 [`generation_cost`]）：`billed_characters × output_per_character`。
/// 文生音 TTS（MiMo `mimo-v2.5-tts`）业界按朗读文本字符计费而非 token；价无按字符维度
/// （`output_per_character=None`，如当前限时免费）→ `None`（D4：未配价不超收、不兜底，账本落 `cost=NULL`）。
///
/// **与 token [`cost`] 互斥、刻意分离**（同 [`generation_cost`]）：掺入按字符会破坏 token 侧「`is_priceable`
/// ⟺ `cost=Some`」不变量（TTS 无 token 价 → token `cost` 恒 `None`）。调用方（sink/reconcile）按计费量纲三选一：
/// 有字符量纲走此函数、有秒走 [`generation_cost`]、无非 token 量纲走 token [`cost`]。**原值费率**（非 /1e6）。
pub fn character_cost(billed_characters: u64, p: &Pricing) -> Option<f64> {
    p.output_per_character
        .map(|rate| billed_characters as f64 * rate)
}

/// 上下文分档生效价：按**单请求输入长度**选档（TZ 归一 `input_tokens` = 完整提示词长度，含
/// cached/cache_write——厂商按提交的 prompt 总长换档，与缓存命中无关），**整笔换档非边际**
/// （国产刊例口径：如 MiniMax >512k 整笔 2×、千问 (32k,128k] 整笔 4.0/16.0，基价即最低档）。
/// 命中档的 input/output/cache_read 整体替换基价（档内缺项回退基价）；无档命中或 kind 非上下文档
/// （错峰/促销，见 [`fflocore_discovery::pricing::PriceTier::context_band`]）→ 基价（方向
/// 安全：只少计不超收）。重叠档（数据不应出现，committed 表有守卫）取下界最高=最特异档。
fn tiered_rates(input_tokens: u64, p: &Pricing) -> (Option<f64>, Option<f64>, Option<f64>) {
    let tier = p
        .tiers
        .iter()
        .filter_map(|t| t.context_band().map(|b| (b, t)))
        .filter(|(b, _)| b.contains(input_tokens))
        .max_by_key(|(b, _)| b.gt)
        .map(|(_, t)| t);
    match tier {
        Some(t) => (t.input.or(p.input), t.output.or(p.output), t.cache_read),
        None => (p.input, p.output, None),
    }
}

/// 「虚拟别名」（假模型）查价的**单一真源**：给定入口别名与其上游真名，选出实际用于计费的那份价目。
///
/// **为什么必须收口成一个函数**：此前落账（`sink`）、预算闸（`budget`）、读侧对账（gateway `finance`）
/// 各写了一份「别名优先、否则回落上游」，三处注释都写着「同口径」，实则三套规则——落账看「别名是否
/// **可计价**」、预算闸是「别名 **或** 上游任一可计价即放行」、对账看「别名是否解析出 `Some`」。于是
/// 「闸按上游判可计价放行、落账却按别名的另一币种记账」这条缝一直开着，花费落 `currency='usd'` 被预算
/// 的 `WHERE currency=$3` 天然剔除、永不触硬阈——正是 F10 币种闸要堵的那条路。
///
/// **选取规则**：上游价 provenance **严格更高**时用上游价，否则保留别名价。复用既有合并优先级
/// （[`PriceProvenance::rank`](fflocore_discovery::pricing::PriceProvenance::rank)：原生官网/闭环探测 4/3
/// > 第三方种子 2），不引入新概念。三条后果都是刻意的：
/// - **种子价压不过上游原生价**。`claude-haiku-4-5` 这类假模型挂的是国产后端（上游 `deepseek-v4-flash`），
///   但这个名字恰好也是 Anthropic 的真实模型名，于是 LiteLLM/models.dev 快照里有它的 USD 刊例价（rank 2）。
///   旧规则让它按 Anthropic 美元价落账，而同批的 `claude-opus-5` 因种子里**没有**同名条目而回落上游按
///   人民币落账——**同一批假模型的计价币种取决于第三方快照里碰巧有没有这个名字**，且种子一刷新其余几个
///   会跟着漂过去（静默扩大）。按 rank 取即消除这个偶然性。
/// - **运营显式定的别名价仍然优先**。overlay 上传的价落 `NativeOfficial`（rank 4），与上游原生价同级 →
///   平级不夺 → 别名胜，「显式别名转售价优先」的原意不变。故判据是**严格大于**，不是大于等于。
/// - **别名无价照旧继承上游**（`upstream` 侧唯一可计价 → 取上游），既有契约不变。
///
/// `upstream_model = None` ⟺ 别名即真名（gateway `upstream_model_map` 只收录 `upstream != alias` 的条目）
/// → 原样返回别名价，非虚拟别名行为逐字不变。
///
/// `lookup` 由调用方给：写侧传 `|m| resolver.resolve(provider, m).capability.pricing`，读侧对账传
/// `state.pricing_for(provider, m)`——**查价通道各自保留、选取规则统一**（对账还须按账本行持久化的历史
/// 上游真名查，别名换绑后端后历史行才不漂移，故上游名由调用方决定、不在此处推导）。`lookup` 每次调用
/// 至多两次（别名 + 上游），须为纯读；现有两个实现都是同一 resolver 快照上的内存查表。
///
/// ⚠️ **参选资格判据是 token 轴的 [`is_priceable`]**，不含按秒（视频）/按字符（TTS）量纲。今天不成问题：
/// 那两种量纲只出现在 genmedia 旁路子系统，而它不进 TZ 的 `upstream_model_map`（该表只收活配置
/// `[models.*]` 里 `upstream != alias` 的条目）→ genmedia 行的 `upstream_model` 恒为 `None` → 走上面的
/// 早退分支、原样返回别名价，行为与本函数引入前逐字一致。**但若日后给 genmedia 标的配虚拟别名，这里要
/// 一并按 `BillingDimension` 选轴**——否则「别名撞上某个 token 计价的同名条目」会让只有按秒价的上游落选。
pub fn effective_pricing<F>(alias: &str, upstream_model: Option<&str>, lookup: F) -> Option<Pricing>
where
    F: Fn(&str) -> Option<Pricing>,
{
    let alias_pricing = lookup(alias);
    // 非虚拟别名：无上游可比，原样返回（含两者皆无价 → None）。
    let Some(upstream) = upstream_model else {
        return alias_pricing;
    };
    let upstream_pricing = lookup(upstream);
    // 只有**可计价**的价目才有资格参与竞争：不可计价的价目落账必得 cost=NULL，拿它压过对方等于自造缺价。
    let rank_of = |p: &Option<Pricing>| {
        p.as_ref()
            .filter(|p| is_priceable(p))
            .map(|p| p.provenance.rank())
    };
    match (rank_of(&upstream_pricing), rank_of(&alias_pricing)) {
        // 上游不可计价 → 别名价（既有行为）。
        (None, _) => alias_pricing,
        // 别名不可计价 → 继承上游（既有「别名无价继承上游」契约）。
        (Some(_), None) => upstream_pricing,
        // 两者皆可计价 → 严格更高者胜；平级保别名（显式别名价优先）。
        (Some(up), Some(al)) => {
            if up > al {
                upstream_pricing
            } else {
                alias_pricing
            }
        }
    }
}

/// F10（审计 R8）：该价目是否含**任何可计价信号**——镜像 [`cost`] 的早返回条件（单一真源：此处为
/// `false` ⟺ `cost()` 必返 `None` ⟺ 账本必落 `cost=NULL`）。预算闸据此 fail-closed 拒未定价模型。
pub fn is_priceable(p: &Pricing) -> bool {
    p.input.is_some()
        || p.output.is_some()
        || p.cache_read.is_some()
        // 写入价仅正值算信号（非正含 DeepSeek 泄漏 0.0 按缺失处理，见 cost 的 cache_write 槽注释）。
        || p.cache_write.is_some_and(|r| r > 0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use fflocore_discovery::pricing::{Currency, PriceProvenance, PriceTier, Pricing};
    use fflocore_ir::IrUsage;

    /// 北京时间某日 `HH:MM` 对应的 UTC 时刻（判窗口偏移 +8）。用例据此直接按刊例的北京时间写断言。
    fn beijing(hour: u32, minute: u32) -> DateTime<Utc> {
        Utc.timestamp_opt(
            Utc.with_ymd_and_hms(2026, 8, 4, 0, 0, 0)
                .unwrap()
                .timestamp()
                + (hour as i64 * 60 + minute as i64) * 60
                - PRICE_WINDOW_UTC_OFFSET_SECS,
            0,
        )
        .unwrap()
    }

    /// 不落任何已知时段档的墙钟（北京 20:00：在 DeepSeek 高峰 09–12/14–18 与错峰 00:30–08:30 之外）。
    fn no_window() -> DateTime<Utc> {
        beijing(20, 0)
    }

    /// 时段维度无关的既有用例沿用此薄封装（固定在非时段窗口）——保持这些 golden 的断言原样可读；
    /// 时段维度由本模块下方 `*_peak_*` / `*_window_*` 用例显式传 `at` 覆盖。
    fn cost(u: &IrUsage, p: &Pricing) -> Option<f64> {
        super::cost(u, p, no_window())
    }

    fn price() -> Pricing {
        Pricing {
            currency: Currency::Cny,
            provenance: PriceProvenance::NativeOfficial,
            input: Some(2.0),
            output: Some(8.0),
            cache_read: Some(0.5),
            ..Pricing::default()
        }
    }

    #[test]
    fn cost_sums_input_output_cached_per_million() {
        let u = IrUsage {
            input_tokens: 1_000_000,
            output_tokens: 500_000,
            reasoning_tokens: 0,
            cached_tokens: 200_000,
            cache_write_tokens: 0,
        };
        // input_tokens 含 cached（TZ 归一）：非缓存 = 1e6−2e5 = 8e5。
        // (8e5*2 + 5e5*8 + 2e5*0.5)/1e6 = 1.6 + 4 + 0.1 = 5.7（cached 不再被 input 价 + cache_read 价双计）
        let c = cost(&u, &price()).unwrap();
        assert!((c - 5.7).abs() < 1e-9, "got {c}");
    }

    /// 回归（#524 三审 codex P1）：reasoning 绝不被按 output 价收两遍。
    ///
    /// 它是 `output_tokens` 的**明细子集**（OpenAI `completion_tokens` 已含推理量，
    /// `completion_tokens_details.reasoning_tokens` 只是其分解），与 cached 之于 input 同律。
    /// 本 PR 之前 `lift_usage` 恒填 0，这条加法是死代码；开始上报推理明细后它就变成实打实的超收。
    #[test]
    fn cost_does_not_double_charge_reasoning() {
        let with_detail = IrUsage {
            input_tokens: 0,
            output_tokens: 1_000_000,
            reasoning_tokens: 600_000, // 这 60 万在上面 100 万里，不是额外的
            cached_tokens: 0,
            cache_write_tokens: 0,
        };
        let without_detail = IrUsage {
            reasoning_tokens: 0,
            ..with_detail
        };
        let c = cost(&with_detail, &price()).unwrap();
        assert!((c - 8.0).abs() < 1e-9, "1e6 * 8/1e6 = 8，got {c}");
        assert_eq!(
            cost(&with_detail, &price()),
            cost(&without_detail, &price()),
            "上游多回一个推理明细字段，账单不得因此变贵——同一批 token 的分解不是加项"
        );
    }

    /// 回归（codex P1）：cached 绝不被「input 价 + cache_read 价」双计。
    /// 全缓存命中（input 全部来自缓存）→ 仅按 cache_read 价计。
    #[test]
    fn cost_does_not_double_charge_cached() {
        let p = Pricing {
            input: Some(3.0),
            cache_read: Some(1.0),
            ..Pricing::default()
        };
        let u = IrUsage {
            input_tokens: 1_000, // 全部命中缓存
            cached_tokens: 1_000,
            ..Default::default()
        };
        // 非缓存 = 0 → 1000*1.0/1e6 = 0.001（旧式双计会是 (1000*3 + 1000*1)/1e6 = 0.004）
        let c = cost(&u, &p).unwrap();
        assert!((c - 0.001).abs() < 1e-12, "got {c}");
    }

    /// 缺 `cache_read` 价时 cached 回退 input 价（不漏计）：等同全部 input 按 input 价。
    #[test]
    fn cost_cached_falls_back_to_input_rate_when_no_cache_price() {
        let p = Pricing {
            input: Some(2.0),
            cache_read: None,
            ..Pricing::default()
        };
        let u = IrUsage {
            input_tokens: 1_000_000,
            cached_tokens: 200_000,
            ..Default::default()
        };
        // 8e5*2(非缓存) + 2e5*2(cached 回退 input 价) = 1e6*2 → 2.0
        let c = cost(&u, &p).unwrap();
        assert!((c - 2.0).abs() < 1e-9, "got {c}");
    }

    #[test]
    fn cost_none_when_unpriced() {
        let empty = Pricing::default(); // input/output/cache_read 全 None
        assert_eq!(
            cost(
                &IrUsage {
                    input_tokens: 100,
                    ..Default::default()
                },
                &empty
            ),
            None
        );
    }

    /// Anthropic 形：input 含 raw+creation(write)+read；cache_write 配溢价(>0) → 按溢价计（修正现欠收）。
    #[test]
    fn cost_charges_cache_write_premium() {
        let p = Pricing {
            input: Some(3.0),
            output: Some(8.0),
            cache_read: Some(0.3),
            cache_write: Some(3.75), // 1.25× input
            ..Pricing::default()
        };
        let u = IrUsage {
            input_tokens: 310_000, // raw 10k + creation 100k + read 200k
            output_tokens: 50_000,
            reasoning_tokens: 0,
            cached_tokens: 200_000,
            cache_write_tokens: 100_000,
        };
        // (10k*3 + 50k*8 + 200k*0.3 + 100k*3.75)/1e6 = (30000+400000+60000+375000)/1e6 = 0.865
        let c = cost(&u, &p).unwrap();
        assert!((c - 0.865).abs() < 1e-9, "got {c}");
    }

    /// DeepSeek 形(input=hit+miss)，cache_write 价=None → miss 回退 input 价。
    #[test]
    fn cost_deepseek_miss_falls_back_to_input_rate() {
        let p = Pricing {
            input: Some(1.0),
            output: Some(2.0),
            cache_read: Some(0.02),
            cache_write: None,
            ..Pricing::default()
        };
        let u = IrUsage {
            input_tokens: 100_000, // hit 80k + miss 20k
            output_tokens: 10_000,
            reasoning_tokens: 0,
            cached_tokens: 80_000,
            cache_write_tokens: 20_000,
        };
        // (0*1 + 10k*2 + 80k*0.02 + 20k*1.0)/1e6 = (0+20000+1600+20000)/1e6 = 0.0416
        let c = cost(&u, &p).unwrap();
        assert!((c - 0.0416).abs() < 1e-9, "got {c}");
    }

    /// MiniMax-M3 形（`context_gt_512k`）：≤阈值按基价（≤512k 长期 5 折档），>阈值**整笔**换高档（非边际）。
    #[test]
    fn cost_applies_context_tier_above_threshold() {
        let p = Pricing {
            input: Some(2.1),
            output: Some(8.4),
            tiers: vec![PriceTier {
                kind: "context_gt_512k".into(),
                input: Some(4.2),
                output: Some(16.8),
                cache_read: None,
                multiplier: None,
            }],
            ..Pricing::default()
        };
        // 600k > 512*1024=524288：input/output 整笔按高档 (600k*4.2 + 100k*16.8)/1e6 = 4.2
        let long = IrUsage {
            input_tokens: 600_000,
            output_tokens: 100_000,
            ..Default::default()
        };
        let c = cost(&long, &p).unwrap();
        assert!((c - 4.2).abs() < 1e-9, "长上下文应整笔换高档; got {c}");
        // 恰在阈值（512*1024）归低档：按基价
        let at = IrUsage {
            input_tokens: 512 * 1024,
            output_tokens: 100_000,
            ..Default::default()
        };
        let c = cost(&at, &p).unwrap();
        let want = (512.0 * 1024.0 * 2.1 + 100_000.0 * 8.4) / 1e6;
        assert!((c - want).abs() < 1e-9, "阈值内应按基价; got {c}");
    }

    /// 通义千问形（多区间档）：输入长度落在哪个区间整笔按哪档；超出所有已录档（数据未覆盖）回基价（不超收）。
    #[test]
    fn cost_picks_matching_range_tier() {
        let p = Pricing {
            input: Some(2.5),
            output: Some(10.0),
            tiers: vec![
                PriceTier {
                    kind: "context_32k_128k".into(),
                    input: Some(4.0),
                    output: Some(16.0),
                    cache_read: None,
                    multiplier: None,
                },
                PriceTier {
                    kind: "context_128k_256k".into(),
                    input: Some(7.0),
                    output: Some(28.0),
                    cache_read: None,
                    multiplier: None,
                },
            ],
            ..Pricing::default()
        };
        let usage = |i: u64| IrUsage {
            input_tokens: i,
            output_tokens: 10_000,
            ..Default::default()
        };
        // 64k ∈ (32k,128k] → 中档
        let c = cost(&usage(65_536), &p).unwrap();
        assert!(
            (c - (65_536.0 * 4.0 + 10_000.0 * 16.0) / 1e6).abs() < 1e-9,
            "got {c}"
        );
        // 200_000 ∈ (131072, 262144] → 高档
        let c = cost(&usage(200_000), &p).unwrap();
        assert!(
            (c - (200_000.0 * 7.0 + 10_000.0 * 28.0) / 1e6).abs() < 1e-9,
            "got {c}"
        );
        // 30_000 ≤ 32k → 基价（最低档）
        let c = cost(&usage(30_000), &p).unwrap();
        assert!(
            (c - (30_000.0 * 2.5 + 10_000.0 * 10.0) / 1e6).abs() < 1e-9,
            "got {c}"
        );
        // 300_000 超出所有已录档 → 回基价（方向安全：少计不超收）
        let c = cost(&usage(300_000), &p).unwrap();
        assert!(
            (c - (300_000.0 * 2.5 + 10_000.0 * 10.0) / 1e6).abs() < 1e-9,
            "got {c}"
        );
    }

    /// 非上下文档（错峰/促销）计费忽略；命中档内缺 output → 该项回退基价。
    #[test]
    fn cost_ignores_non_context_tiers_and_falls_back_per_field() {
        let p = Pricing {
            input: Some(2.0),
            output: Some(8.0),
            tiers: vec![
                PriceTier {
                    kind: "offpeak_0030_0830".into(),
                    input: Some(1.0),
                    output: Some(4.0),
                    cache_read: None,
                    multiplier: None,
                },
                PriceTier {
                    kind: "context_gt_128k".into(),
                    input: Some(4.0),
                    output: None,
                    cache_read: None,
                    multiplier: None,
                },
            ],
            ..Pricing::default()
        };
        // 64k：上下文档未命中、错峰档忽略 → 全基价（绝不误吃错峰折扣）
        let u = IrUsage {
            input_tokens: 65_536,
            output_tokens: 10_000,
            ..Default::default()
        };
        let c = cost(&u, &p).unwrap();
        assert!(
            (c - (65_536.0 * 2.0 + 10_000.0 * 8.0) / 1e6).abs() < 1e-9,
            "got {c}"
        );
        // 200k：命中 gt_128k，input 按档价、output 档内缺 → 回退基价
        let u = IrUsage {
            input_tokens: 200_000,
            output_tokens: 10_000,
            ..Default::default()
        };
        let c = cost(&u, &p).unwrap();
        assert!(
            (c - (200_000.0 * 4.0 + 10_000.0 * 8.0) / 1e6).abs() < 1e-9,
            "got {c}"
        );
    }

    /// 命中高档且无 cache_read/cache_write 价：cached 与写入回退**生效档**的 input 价（而非基价）——
    /// 选档基数是 TZ 归一 input_tokens（完整提示词长度，含 cached；厂商按提交 prompt 总长换档）。
    #[test]
    fn cost_tier_rate_drives_cache_fallbacks() {
        let p = Pricing {
            input: Some(2.0),
            output: Some(8.0),
            tiers: vec![PriceTier {
                kind: "context_gt_128k".into(),
                input: Some(4.0),
                output: Some(16.0),
                cache_read: None,
                multiplier: None,
            }],
            ..Pricing::default()
        };
        let u = IrUsage {
            input_tokens: 200_000, // 含 cached 50k：选档按 200k 总长
            output_tokens: 0,
            reasoning_tokens: 0,
            cached_tokens: 50_000,
            cache_write_tokens: 0,
        };
        // 非缓存 150k*4.0 + cached 50k 回退档内 4.0 = 200k*4.0/1e6 = 0.8
        let c = cost(&u, &p).unwrap();
        assert!((c - 0.8).abs() < 1e-9, "got {c}");
    }

    /// builtin 价表端到端 golden（grok 复核 P3）：钉死「committed 数据 → 解析器 → cost()」全链，
    /// 防价表 kind 改写或解析器漂移后分档静默失效回基价。
    #[test]
    fn cost_builtin_table_golden_long_context() {
        use fflocore_discovery::native_price::NativePriceTable;
        let t = NativePriceTable::load_builtin().expect("内置原生价表应能解析");
        // 千问 qwen3-max @ 200k 输入 ∈ (128K,256K] → 7/28 档
        let p = t
            .price_for("alibaba-cn", "qwen3-max")
            .expect("应有 qwen3-max 原生价");
        let u = IrUsage {
            input_tokens: 200_000,
            output_tokens: 10_000,
            ..Default::default()
        };
        let c = cost(&u, p).unwrap();
        assert!(
            (c - (200_000.0 * 7.0 + 10_000.0 * 28.0) / 1e6).abs() < 1e-9,
            "qwen3-max 长上下文应按 (128K,256K] 档 7/28 计; got {c}"
        );
        // MiniMax-M3 @ 600k 输入 > 512K → 4.2/16.8 档
        let p = t
            .price_for("minimax-cn", "MiniMax-M3")
            .expect("应有 MiniMax-M3 原生价");
        let u = IrUsage {
            input_tokens: 600_000,
            output_tokens: 100_000,
            ..Default::default()
        };
        let c = cost(&u, p).unwrap();
        assert!(
            (c - 4.2).abs() < 1e-9,
            "MiniMax-M3 >512K 应按 4.2/16.8 档; got {c}"
        );
    }

    /// builtin 价表端到端 golden（补全 §4 遗留）：上一个 golden 只钉 qwen3-max 高档 + MiniMax-M3；
    /// 此处把 committed 价表里**其余每个**带-tier 机型的档价都按「数据 → 解析 → cost()」全链钉死，
    /// 防某行 `kind`/档价被改后该机型分档静默漂移（合成 kind 的单测抓不到真数据漂移）。真值见
    /// `config/discovery/native_prices.cn.toml`。`cost = (in·档input + out·档output)/1e6`（无缓存）。
    #[test]
    fn cost_builtin_table_golden_every_tiered_model() {
        use fflocore_discovery::native_price::NativePriceTable;
        let t = NativePriceTable::load_builtin().expect("内置原生价表应能解析");
        // (provider, model, input_tokens, output_tokens, 期望生效 input 价, output 价)；
        // input 选在各自档区间内（qwen3-max 取低档 (32K,128K]，高档已由上一个 golden 覆盖）。
        let cases = [
            ("alibaba-cn", "qwen3-max", 100_000u64, 10_000u64, 4.0, 16.0),
            ("zhipuai", "glm-5.1", 100_000, 10_000, 8.0, 28.0),
            ("zhipuai", "glm-5", 100_000, 10_000, 6.0, 22.0),
            ("zhipuai", "glm-4.7", 100_000, 10_000, 4.0, 16.0),
            ("local-qwen", "qwen", 300_000, 10_000, 8.0, 48.0),
        ];
        for (prov, model, ti, to, ein, eout) in cases {
            let p = t
                .price_for(prov, model)
                .unwrap_or_else(|| panic!("应有 {prov}/{model} 原生价"));
            let u = IrUsage {
                input_tokens: ti,
                output_tokens: to,
                ..Default::default()
            };
            let c = cost(&u, p).unwrap();
            let want = (ti as f64 * ein + to as f64 * eout) / 1e6;
            assert!(
                (c - want).abs() < 1e-9,
                "{prov}/{model} @ {ti} 应按档 {ein}/{eout} 计; want {want} got {c}"
            );
        }

        // 区间档（有上界）的上界外须回退基价、而非套档/漏档——钉死方向安全的回退分支。
        // glm-4.7 = (32K,200K] 档；250K > 200K → 回退基价 2/8。
        let p = t.price_for("zhipuai", "glm-4.7").unwrap();
        let u = IrUsage {
            input_tokens: 250_000,
            output_tokens: 10_000,
            ..Default::default()
        };
        let c = cost(&u, p).unwrap();
        assert!(
            (c - (250_000.0 * 2.0 + 10_000.0 * 8.0) / 1e6).abs() < 1e-9,
            "glm-4.7 >200K 应回退基价 2/8; got {c}"
        );
        // local-qwen/qwen = (256K,∞) 档；200K ≤ 256K → 不入档、回退基价 2/12。
        let p = t.price_for("local-qwen", "qwen").unwrap();
        let u = IrUsage {
            input_tokens: 200_000,
            output_tokens: 10_000,
            ..Default::default()
        };
        let c = cost(&u, p).unwrap();
        assert!(
            (c - (200_000.0 * 2.0 + 10_000.0 * 12.0) / 1e6).abs() < 1e-9,
            "local-qwen/qwen ≤256K 应回退基价 2/12; got {c}"
        );
    }

    /// 显式配置的表级 `cache_read` 在档内未配置缓存价时作为回退；钉死该兼容行为。
    #[test]
    fn cost_flat_cache_read_stays_when_tier_hit() {
        let p = Pricing {
            input: Some(2.1),
            output: Some(8.4),
            cache_read: Some(0.42),
            tiers: vec![PriceTier {
                kind: "context_gt_512k".into(),
                input: Some(4.2),
                output: Some(16.8),
                cache_read: None,
                multiplier: None,
            }],
            ..Pricing::default()
        };
        let u = IrUsage {
            input_tokens: 600_000, // 选档按总长 600k（>512K 档）
            output_tokens: 0,
            reasoning_tokens: 0,
            cached_tokens: 100_000,
            cache_write_tokens: 0,
        };
        // 非缓存 500k*4.2（档价）+ cached 100k*0.42（档内未配置，回退表级价）= 2.1 + 0.042
        let c = cost(&u, &p).unwrap();
        assert!((c - 2.142).abs() < 1e-9, "got {c}");
    }

    #[test]
    fn cost_context_tier_uses_tier_cache_read() {
        let p = Pricing {
            input: Some(2.0),
            output: Some(8.0),
            cache_read: Some(0.5),
            tiers: vec![PriceTier {
                kind: "context_gt_128k".into(),
                input: Some(4.0),
                output: Some(16.0),
                cache_read: Some(1.0),
                multiplier: None,
            }],
            ..Pricing::default()
        };
        let u = IrUsage {
            input_tokens: 200_000, // 含 cached 50k：按长上下文档计价
            cached_tokens: 50_000,
            ..Default::default()
        };

        // 非缓存 150k*4.0 + cached 50k*1.0；不能继续使用表级 0.5。
        let c = cost(&u, &p).unwrap();
        assert!((c - 0.65).abs() < 1e-9, "长上下文缓存读价应按档价; got {c}");
    }

    /// tiers-only（无任何基价信号）维持不可计价：F10 admit 闸 fail-closed 拒批，而非静默漏计。
    /// （committed 价表有守卫钉死「带 tiers 必有基价」，见 native_price.rs。）
    #[test]
    fn tiers_only_pricing_stays_unpriceable() {
        let p = Pricing {
            tiers: vec![PriceTier {
                kind: "context_gt_128k".into(),
                input: Some(4.0),
                output: Some(16.0),
                cache_read: None,
                multiplier: None,
            }],
            ..Pricing::default()
        };
        assert!(!is_priceable(&p));
        let u = IrUsage {
            input_tokens: 200_000,
            ..Default::default()
        };
        assert_eq!(cost(&u, &p), None);
    }

    /// DeepSeek 未登记款：LiteLLM 泄漏 cache_write=Some(0.0) → 必须滤掉、回退 input（不白嫖）。
    #[test]
    fn cost_deepseek_leaked_zero_cache_write_falls_back_to_input() {
        let p = Pricing {
            input: Some(0.27),
            output: Some(1.10),
            cache_read: Some(0.07),
            cache_write: Some(0.0), // LiteLLM deepseek/deepseek-v3 泄漏值
            ..Pricing::default()
        };
        let u = IrUsage {
            input_tokens: 100_000,
            output_tokens: 10_000,
            reasoning_tokens: 0,
            cached_tokens: 80_000,
            cache_write_tokens: 20_000,
        };
        // 正确(回退 input): (0 + 10k*1.10 + 80k*0.07 + 20k*0.27)/1e6 = (11000+5600+5400)/1e6 = 0.022
        // 错误(按 0 白嫖)会是 0.0166 —— 断言钉死 0.022。
        let c = cost(&u, &p).unwrap();
        assert!(
            (c - 0.022).abs() < 1e-9,
            "miss 应回退 input 价、非白嫖; got {c}"
        );
    }

    // ───────────────────────── 峰谷时段维度 ─────────────────────────

    /// DeepSeek 公告形（v4-pro）：取 **committed 价表的当前基价**，附上公告的高峰档 09–12 / 14–18 各 2×。
    ///
    /// 刻意从内置价表读基价（而非写死）：这样「基价 × 2 == 公告的高峰绝对价 9/27/0.30」这条等式被钉死在
    /// 真实数据上——日后谁改了 deepseek-v4-pro 的基价，本用例即红，提醒同步复核高峰政策是否也变了。
    fn deepseek_v4_pro_with_peak() -> Pricing {
        use fflocore_discovery::native_price::NativePriceTable;
        let t = NativePriceTable::load_builtin().expect("内置原生价表应能解析");
        let base = t
            .price_for("deepseek", "deepseek-v4-pro")
            .expect("应有 deepseek-v4-pro 原生价");
        assert_eq!(base.tiers.len(), 2, "官网高峰档应已录入内置价表");
        base.clone()
    }

    /// 高峰倍率覆盖**所有计费项**（含缓存命中与 miss），且与厂商公告的高峰绝对价逐位等价——
    /// 钉死「倍率编码 ⟺ 公告的 9/27/0.30 高峰价」，这正是绝对价编码（PriceTier 无缓存维）表达不了的。
    #[test]
    fn cost_peak_multiplier_applies_to_every_billing_item() {
        let p = deepseek_v4_pro_with_peak();
        // DeepSeek 形：input 含 hit 60k + miss 40k（miss 进 cache_write 槽、无写入价 → 回退 input 价）。
        let u = IrUsage {
            input_tokens: 100_000,
            output_tokens: 10_000,
            reasoning_tokens: 0,
            cached_tokens: 60_000,
            cache_write_tokens: 40_000,
        };
        // 平时（北京 20:00）：out 10k×13.5 + hit 60k×0.15 + miss 40k×4.5 = 324_000 → 0.324
        let base = super::cost(&u, &p, no_window()).unwrap();
        assert!((base - 0.324).abs() < 1e-12, "非高峰应按基价; got {base}");
        // 高峰（北京 10:00）：等价于按公告高峰价 out×27 + hit×0.30 + miss×9 = 648_000 → 0.648
        let peak = super::cost(&u, &p, beijing(10, 0)).unwrap();
        let announced = (10_000.0 * 27.0 + 60_000.0 * 0.30 + 40_000.0 * 9.0) / 1e6;
        assert!(
            (peak - announced).abs() < 1e-12,
            "高峰应逐项 2×、与公告高峰价等价; want {announced} got {peak}"
        );
        assert!((peak - base * 2.0).abs() < 1e-12, "高峰应恰为平时 2×");
    }

    /// 两个高峰段各自生效、段外回基价；**半开区间**边界：09:00 起加价、12:00 整已回基价
    /// （边界归窗外 = 不加价，方向安全 D4）。
    #[test]
    fn cost_peak_window_boundaries_are_half_open() {
        let p = deepseek_v4_pro_with_peak();
        let u = IrUsage {
            input_tokens: 1_000_000,
            output_tokens: 0,
            ..Default::default()
        };
        let base = 4.5; // 1e6 × 4.5 / 1e6
        let at = |h, m| super::cost(&u, &p, beijing(h, m)).unwrap();
        assert!((at(8, 59) - base).abs() < 1e-12, "08:59 未入高峰");
        assert!((at(9, 0) - base * 2.0).abs() < 1e-12, "09:00 起点含");
        assert!((at(11, 59) - base * 2.0).abs() < 1e-12);
        assert!((at(12, 0) - base).abs() < 1e-12, "12:00 终点不含=回基价");
        assert!((at(13, 59) - base).abs() < 1e-12, "两段之间的午休段按基价");
        assert!((at(14, 0) - base * 2.0).abs() < 1e-12, "第二段起点含");
        assert!((at(18, 0) - base).abs() < 1e-12, "第二段终点不含");
        assert!((at(3, 0) - base).abs() < 1e-12, "深夜按基价");
    }

    /// 时段档与上下文档**正交叠加**：先按输入长度选上下文档价，再整体乘时段倍率。
    #[test]
    fn cost_peak_multiplier_composes_with_context_tier() {
        let p = Pricing {
            input: Some(2.0),
            output: Some(8.0),
            tiers: vec![
                PriceTier {
                    kind: "context_gt_128k".into(),
                    input: Some(4.0),
                    output: Some(16.0),
                    cache_read: None,
                    multiplier: None,
                },
                PriceTier {
                    kind: "peak_0900_1200".into(),
                    input: None,
                    output: None,
                    cache_read: None,
                    multiplier: Some(2.0),
                },
            ],
            ..Pricing::default()
        };
        let u = IrUsage {
            input_tokens: 200_000, // > 128k → 命中高档 4/16
            output_tokens: 10_000,
            ..Default::default()
        };
        let tier_only = (200_000.0 * 4.0 + 10_000.0 * 16.0) / 1e6;
        let off = super::cost(&u, &p, no_window()).unwrap();
        assert!(
            (off - tier_only).abs() < 1e-12,
            "非高峰=纯上下文档价; got {off}"
        );
        let on = super::cost(&u, &p, beijing(11, 0)).unwrap();
        assert!(
            (on - tier_only * 2.0).abs() < 1e-12,
            "高峰应在上下文档价之上再 2×; got {on}"
        );
    }

    /// 错峰折扣档（倍率 <1）：命中窗口打折，窗口外原价——与高峰共用同一机制。
    #[test]
    fn cost_offpeak_discount_multiplier_applies() {
        let p = Pricing {
            input: Some(2.0),
            output: Some(8.0),
            tiers: vec![PriceTier {
                kind: "offpeak_0030_0830".into(),
                input: None,
                output: None,
                cache_read: None,
                multiplier: Some(0.5),
            }],
            ..Pricing::default()
        };
        let u = IrUsage {
            input_tokens: 1_000_000,
            output_tokens: 0,
            ..Default::default()
        };
        assert!(
            (super::cost(&u, &p, beijing(2, 0)).unwrap() - 1.0).abs() < 1e-12,
            "错峰五折"
        );
        assert!(
            (super::cost(&u, &p, beijing(9, 0)).unwrap() - 2.0).abs() < 1e-12,
            "窗口外原价"
        );
    }

    /// 跨零点时段档：深夜与凌晨同属一档，白天不受影响。
    #[test]
    fn cost_wrapping_window_applies_across_midnight() {
        let p = Pricing {
            input: Some(2.0),
            tiers: vec![PriceTier {
                kind: "offpeak_2300_0700".into(),
                input: None,
                output: None,
                cache_read: None,
                multiplier: Some(0.5),
            }],
            ..Pricing::default()
        };
        let u = IrUsage {
            input_tokens: 1_000_000,
            ..Default::default()
        };
        let c = |h| super::cost(&u, &p, beijing(h, 0)).unwrap();
        assert!((c(23) - 1.0).abs() < 1e-12, "跨零点档：23:00 命中");
        assert!((c(0) - 1.0).abs() < 1e-12, "跨零点档：零点命中");
        assert!((c(6) - 1.0).abs() < 1e-12, "跨零点档：凌晨命中");
        assert!((c(7) - 2.0).abs() < 1e-12, "07:00 终点不含=原价");
        assert!((c(12) - 2.0).abs() < 1e-12, "白天原价");
    }

    /// 时段档缺 `multiplier`（或非正）→ 该档忽略、按基价计。含 D4 方向安全的关键分支：
    /// 高峰档配错致失效 = **不加价**（少计），绝不因数据异常而超收。绝对 input/output 写在时段档上亦不被消费。
    #[test]
    fn cost_ignores_time_tier_without_positive_multiplier() {
        let u = IrUsage {
            input_tokens: 1_000_000,
            ..Default::default()
        };
        for bad in [None, Some(0.0), Some(-2.0)] {
            let p = Pricing {
                input: Some(2.0),
                tiers: vec![PriceTier {
                    kind: "peak_0900_1200".into(),
                    input: Some(99.0), // 时段档的绝对价不被消费
                    output: Some(99.0),
                    cache_read: None,
                    multiplier: bad,
                }],
                ..Pricing::default()
            };
            let c = super::cost(&u, &p, beijing(10, 0)).unwrap();
            assert!(
                (c - 2.0).abs() < 1e-12,
                "倍率={bad:?} 应忽略该档按基价（不加价）; got {c}"
            );
        }
    }

    /// 多个时段档同时命中（数据异常，committed 表有守卫禁止）→ 取**最小**倍率（D4：不超收）。
    #[test]
    fn cost_picks_smallest_multiplier_when_windows_overlap() {
        let p = Pricing {
            input: Some(2.0),
            tiers: vec![
                PriceTier {
                    kind: "peak_0900_1200".into(),
                    input: None,
                    output: None,
                    cache_read: None,
                    multiplier: Some(2.0),
                },
                PriceTier {
                    kind: "peak_1000_1100".into(),
                    input: None,
                    output: None,
                    cache_read: None,
                    multiplier: Some(3.0),
                },
            ],
            ..Pricing::default()
        };
        let u = IrUsage {
            input_tokens: 1_000_000,
            ..Default::default()
        };
        let c = super::cost(&u, &p, beijing(10, 30)).unwrap();
        assert!(
            (c - 4.0).abs() < 1e-12,
            "重叠应取最小倍率 2× 而非 3×; got {c}"
        );
    }

    /// 时段档**不构成可计价信号**：守住「`is_priceable` ⟺ token `cost=Some`」不变量
    /// （倍率乘在无价之上仍是无价，绝不因一个倍率就把未配价模型当已定价放行）。
    #[test]
    fn time_tier_alone_is_not_priceable() {
        let p = Pricing {
            tiers: vec![PriceTier {
                kind: "peak_0900_1200".into(),
                input: None,
                output: None,
                cache_read: None,
                multiplier: Some(2.0),
            }],
            ..Pricing::default()
        };
        assert!(!is_priceable(&p));
        assert_eq!(
            super::cost(
                &IrUsage {
                    input_tokens: 1_000,
                    ..Default::default()
                },
                &p,
                beijing(10, 0)
            ),
            None
        );
    }

    /// 判窗口时区固定 UTC+8：同一 UTC 时刻按北京时间判窗。UTC 01:00 = 北京 09:00 → 入高峰；
    /// UTC 09:00 = 北京 17:00 → 入第二段高峰；UTC 12:00 = 北京 20:00 → 段外。
    #[test]
    fn window_is_evaluated_in_beijing_time_not_utc() {
        let p = deepseek_v4_pro_with_peak();
        let u = IrUsage {
            input_tokens: 1_000_000,
            ..Default::default()
        };
        let at_utc =
            |h| super::cost(&u, &p, Utc.with_ymd_and_hms(2026, 8, 4, h, 0, 0).unwrap()).unwrap();
        assert!((at_utc(1) - 9.0).abs() < 1e-12, "UTC01=北京09 入高峰");
        assert!((at_utc(9) - 9.0).abs() < 1e-12, "UTC09=北京17 入高峰");
        assert!((at_utc(12) - 4.5).abs() < 1e-12, "UTC12=北京20 段外");
        // UTC 16:00 = 次日北京 00:00（跨日）——仍按北京墙钟判，段外。
        assert!((at_utc(16) - 4.5).abs() < 1e-12, "跨日换算正确");
    }

    /// 生成类按秒成本：`billed_seconds × output_per_second`（ADR 0017 D4，视频 Veo）。
    #[test]
    fn generation_cost_multiplies_seconds_by_rate() {
        let p = Pricing {
            currency: Currency::Usd,
            provenance: PriceProvenance::SeedLiteLlm,
            output_per_second: Some(0.4),
            ..Pricing::default()
        };
        assert_eq!(generation_cost(8, &p), Some(3.2)); // 8s × 0.4
        assert_eq!(generation_cost(0, &p), Some(0.0));
    }

    /// 无按秒价 → None（D4：未配价不超收、不兜底）。token 价存在也不充当按秒价。
    #[test]
    fn generation_cost_none_without_per_second_price() {
        let token_only = Pricing {
            input: Some(2.0),
            output: Some(8.0),
            ..Pricing::default()
        };
        assert_eq!(generation_cost(8, &token_only), None);
        assert_eq!(generation_cost(8, &Pricing::default()), None);
    }

    /// 按秒维度与 token 口径互不串扰：仅按秒价的 [`Pricing`] 对 token `is_priceable`/`cost` 仍判不可计价
    /// （守住「is_priceable ⟺ token cost=Some」不变量；视频不会被 token 路径误计）。
    #[test]
    fn per_second_price_is_not_token_priceable() {
        let p = Pricing {
            output_per_second: Some(0.4),
            ..Pricing::default()
        };
        assert!(!is_priceable(&p));
        assert_eq!(cost(&IrUsage::default(), &p), None);
    }

    /// 生成类按字符成本：`billed_characters × output_per_character`（ADR 0017 D4，文生音 TTS MiMo）。
    /// 原值费率（非 /1e6）：厂商「X 元/万字」录 X/10000。
    #[test]
    fn character_cost_multiplies_chars_by_rate() {
        let p = Pricing {
            currency: Currency::Cny,
            provenance: PriceProvenance::NativeOfficial,
            output_per_character: Some(0.0001), // 1 元/万字 = 0.0001 元/字
            ..Pricing::default()
        };
        assert_eq!(character_cost(10_000, &p), Some(1.0)); // 1 万字 × 0.0001
        assert_eq!(character_cost(0, &p), Some(0.0)); // 空文本（边角）
    }

    /// 无按字符价 → None（D4：未配价不超收、不兜底，当前 MiMo 限时免费即此态）。token 价存在也不充当按字符价。
    #[test]
    fn character_cost_none_without_per_character_price() {
        let token_only = Pricing {
            input: Some(2.0),
            output: Some(8.0),
            ..Pricing::default()
        };
        assert_eq!(character_cost(10_000, &token_only), None);
        assert_eq!(character_cost(10_000, &Pricing::default()), None);
    }

    /// 按字符维度与 token 口径互不串扰：仅按字符价的 [`Pricing`] 对 token `is_priceable`/`cost` 仍判不可计价
    /// （守「is_priceable ⟺ token cost=Some」不变量；TTS 不会被 token 路径误计）。
    #[test]
    fn per_character_price_is_not_token_priceable() {
        let p = Pricing {
            output_per_character: Some(0.0001),
            ..Pricing::default()
        };
        assert!(!is_priceable(&p));
        assert_eq!(cost(&IrUsage::default(), &p), None);
    }

    // ---- effective_pricing：虚拟别名（假模型）选价 ----

    fn usd_seed(input: f64) -> Pricing {
        Pricing {
            currency: Currency::Usd,
            provenance: PriceProvenance::SeedLiteLlm,
            input: Some(input),
            output: Some(input * 5.0),
            ..Pricing::default()
        }
    }

    fn cny_native(input: f64) -> Pricing {
        Pricing {
            currency: Currency::Cny,
            provenance: PriceProvenance::NativeOfficial,
            input: Some(input),
            output: Some(input * 2.0),
            ..Pricing::default()
        }
    }

    /// 两表查价（别名 → 上游），未登记的名字返回 `None`。
    fn lookup(pairs: Vec<(&'static str, Pricing)>) -> impl Fn(&str) -> Option<Pricing> {
        move |m| {
            pairs
                .iter()
                .find(|(name, _)| *name == m)
                .map(|(_, p)| p.clone())
        }
    }

    /// ★ 本函数存在的理由（真实线上事故）：`claude-haiku-4-5` 是挂在国产后端上的**假模型**别名，
    /// 而这个名字恰好也是 Anthropic 的真实模型名，于是第三方种子快照里有它的 USD 刊例价。旧规则
    /// 「别名有价就用别名价」让它按 Anthropic 美元价落账 → `currency='usd'` 被 CNY 预算的
    /// `WHERE currency=$3` 剔除 → 永不触硬阈。种子价（rank 2）压不过上游原生价（rank 4）即修复。
    #[test]
    fn virtual_alias_seed_price_loses_to_upstream_native_price() {
        let picked = effective_pricing(
            "claude-haiku-4-5",
            Some("deepseek-v4-flash"),
            lookup(vec![
                ("claude-haiku-4-5", usd_seed(1.0)),
                ("deepseek-v4-flash", cny_native(1.0)),
            ]),
        )
        .expect("上游有价");
        assert_eq!(
            picked.currency,
            Currency::Cny,
            "上游原生价(rank4)必须压过别名种子价(rank2)——否则落账币种逃逸预算聚合"
        );
        assert_eq!(picked.provenance, PriceProvenance::NativeOfficial);
    }

    /// 对偶：**运营显式给别名定的转售价**（overlay 落 `NativeOfficial`）与上游同级 → 平级不夺、别名胜。
    /// 判据是「严格大于」而非「大于等于」，正是为了保住这条既有意图（网关按自己的价对客计费）。
    #[test]
    fn operator_alias_price_wins_on_provenance_tie() {
        let picked = effective_pricing(
            "claude-haiku-4-5",
            Some("deepseek-v4-flash"),
            lookup(vec![
                ("claude-haiku-4-5", cny_native(9.0)), // 运营定的转售价
                ("deepseek-v4-flash", cny_native(1.0)),
            ]),
        )
        .expect("别名有价");
        assert_eq!(picked.input, Some(9.0), "平级时保别名价（显式转售价优先）");
    }

    /// 既有契约不变：别名自身无价 → 继承上游（`claude-opus-5` 这类种子里没有的名字走这条）。
    #[test]
    fn unpriced_alias_still_inherits_upstream() {
        let picked = effective_pricing(
            "claude-opus-5",
            Some("glm-5.2"),
            lookup(vec![("glm-5.2", cny_native(2.0))]),
        )
        .expect("别名无价 → 取上游");
        assert_eq!(picked.input, Some(2.0));
    }

    /// 上游不可计价（或两者皆无价）→ 退回别名结果，含 `None`。严格向后兼容。
    #[test]
    fn unpriceable_upstream_falls_back_to_alias() {
        let picked = effective_pricing(
            "some-alias",
            Some("no-price-upstream"),
            lookup(vec![("some-alias", usd_seed(3.0))]),
        )
        .expect("上游无价 → 保别名价");
        assert_eq!(picked.input, Some(3.0));
        assert!(
            effective_pricing("x", Some("y"), lookup(vec![])).is_none(),
            "两者皆无价 → None"
        );
    }

    /// 非虚拟别名（`upstream_model=None`，即别名就是真名）行为逐字不变——只取别名价，不做任何比较。
    /// gateway `upstream_model_map` 只收录 `upstream != alias` 的条目，故真名模型永远走这条。
    #[test]
    fn non_virtual_model_returns_alias_pricing_unchanged() {
        let picked = effective_pricing(
            "deepseek-v4-flash",
            None,
            lookup(vec![("deepseek-v4-flash", cny_native(1.0))]),
        )
        .expect("真名有价");
        assert_eq!(picked.input, Some(1.0));
    }
}
