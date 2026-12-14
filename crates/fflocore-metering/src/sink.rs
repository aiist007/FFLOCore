//! 计量落库编排（kernel-free）：[`MeteringSink`] 抽象 + [`DbMeteringSink`] 生产实现。
//!
//! 编排链：`UsageEvent`（gateway 在响应后填）→ 查价（discovery `Resolver`）→ [`cost`](crate::cost)
//! → 经 `OrgScope::record_usage` append-only 落库。写失败**仅 warn 丢弃**（对内最终一致，绝不拖热路径）。
//! 行级隔离仍收口在 tenancy（本 crate 不自开连接池）。

use async_trait::async_trait;
use fflocore_discovery::pricing::{Currency, PriceProvenance};
use fflocore_ir::IrUsage;
use fflocore_observability::names;
use fflocore_tenancy::TenantStore;
use fflocore_tenancy::model::InferenceUsage;
use fflocore_types::OrgId;

use crate::SharedResolver;

/// 一次推理的计量输入（gateway 在响应后填，经 sink 异步落库）。
pub struct UsageEvent {
    pub inference_id: String,
    pub org_id: OrgId,
    pub team_id: String,
    pub project_id: String,
    pub virtual_key_id: String,
    pub model: String,
    /// 来自 `IrResponse.served_by`（D1）；`None` = TZ 未暴露 → provider 维度 NULL。
    pub provider: Option<String>,
    /// 别名价格继承：`model` 是「虚拟别名」时其主 provider 上游真名（如 `claude-sonnet-5` →
    /// `deepseek-v4-flash`，见 gateway `upstream_model_for`）。**别名自身无价**时据此回落上游查价，
    /// 与预算闸 F10、展示侧同口径；`None` = 别名即真名。**只影响查价，不改账本 `model`/`provider` 归因**
    /// （账本仍记入口别名，成本归因口径不变）。
    pub upstream_model: Option<String>,
    pub usage: IrUsage,
    /// 生成类**按秒**计费量纲（ADR 0017 D4）：`Some(秒)` = 走 [`generation_cost`](crate::generation_cost)
    /// 按秒维度（视频 Veo `durationSeconds`）；`None` = token 维度（chat/图像，现状不变）。客户端未传时长的
    /// 视频亦为 `None`（不臆测默认时长 → cost NULL，方向安全）。
    pub billed_seconds: Option<u64>,
    /// 生成类**按字符**计费量纲（ADR 0017 D4，对偶 [`billed_seconds`](Self::billed_seconds)）：`Some(字符数)` =
    /// 走 [`character_cost`](crate::character_cost) 按字符维度（文生音 TTS MiMo，朗读文本字符数）；`None` =
    /// 非按字符行（chat/图像/视频）。与 `billed_seconds` 互斥（一行只一种非 token 量纲）。
    pub billed_characters: Option<u64>,
    /// **计费口径的请求墙钟时刻**：用于判峰谷时段档（见 [`cost`](crate::cost)），并**原值落库为该行的
    /// `created_at`**（不再由库侧 `now()` 生成）。
    ///
    /// 两个后果都是刻意的：① 账本行的时刻 **就是** 给它定价的时刻，故对账重算按 `created_at` 传回
    /// [`cost`](crate::cost) 必与落账逐位一致——否则「落账用网关钟、重算用库钟」在时段边界的毫秒差会让
    /// 跨窗口的行假报 `Drift`（2× 的差额，容差吸收不掉）。② 语义从「入库时刻」变为「请求时刻」，对用量
    /// 按时间过滤更准（异步落库的排队延迟不再算进请求时间）。
    ///
    /// 取值口径 = **请求受理时刻**（非响应完成时刻）：流式在开流时固化，与厂商按请求计费的口径一致；
    /// 否则一条跨越 09:00 的长流会被按高峰计而上游按平时计 = 超收（违 D4）。
    pub occurred_at: chrono::DateTime<chrono::Utc>,
}

/// 计量落库抽象（gateway 经 `dyn` 注入；离线可 mock）。
#[async_trait]
pub trait MeteringSink: Send + Sync {
    async fn record(&self, ev: UsageEvent);
}

/// 生产实现：查价（`Resolver`）→ 成本 → `OrgScope::record_usage`。失败仅 warn（对内最终一致）。
///
/// `resolver` 为共享热槽 [`SharedResolver`]（`Arc<ArcSwap<Resolver>>`）：与预算闸 / 展示三处共享同一句柄，
/// 上传运行期 overlay 后一次热换三处全见——`record` 每次 `load()` 取**当前生效价**，故改价免重启即对账单生效。
pub struct DbMeteringSink {
    store: TenantStore,
    resolver: SharedResolver,
}

impl DbMeteringSink {
    pub fn new(store: TenantStore, resolver: SharedResolver) -> Self {
        Self { store, resolver }
    }
}

#[async_trait]
impl MeteringSink for DbMeteringSink {
    async fn record(&self, ev: UsageEvent) {
        // provider 为空（TZ 未暴露）时按空串查价 → 多半 None → cost None，可接受（D1/D4）。
        let provider = ev.provider.clone().unwrap_or_default();
        // 别名价格继承：选取规则收口在 [`crate::cost::effective_pricing`]——与预算闸 F10、读侧对账**同一个
        // 函数**（此前三处各写一份、注释都说同口径实则不同，让「闸按上游放行、落账按别名的另一币种记账」
        // 那条缝一直开着）。`load()` 取共享热槽当前快照（无锁原子读）——上传 overlay 改价后无需重启即对
        // 账单生效；快照句柄限在本块内、算出 owned `pricing` 即 drop（不跨下方 store 写入 await 持有）。
        let pricing = {
            let lib = self.resolver.load();
            crate::cost::effective_pricing(&ev.model, ev.upstream_model.as_deref(), |m| {
                lib.resolve(&provider, m).capability.pricing
            })
        };
        // 计价维度三选一（ADR 0017 D4）：有 `billed_seconds` 量纲 → 生成类按秒（[`generation_cost`]）；
        // 有 `billed_characters` 量纲 → 生成类按字符（[`character_cost`]，文生音 TTS）；否则 token 维度（现状）。
        // **仅在算出成本时才挂币种/来源**——避免「有币种无成本」的尴尬中间态（视频漏传时长 / TTS 限时免费未配价
        // → cost NULL，此时不挂币种假信号）。token 维度向后兼容：真实 chat 模型 `pricing=Some` ⟹ token
        // `cost=Some`，币种/来源仍照常落。两非 token 量纲互斥；同设时按秒优先（实际由 handler 二择一构造，不会并存）。
        let cost = pricing
            .as_ref()
            .and_then(|p| match (ev.billed_seconds, ev.billed_characters) {
                (Some(secs), _) => crate::generation_cost(secs, p),
                (_, Some(chars)) => crate::character_cost(chars, p),
                // 峰谷时段档按**请求时刻**判窗（`occurred_at` 同时落库为 created_at，令对账重算逐位可复现）。
                _ => crate::cost(&ev.usage, p, ev.occurred_at),
            });
        let (currency, prov) = match (&pricing, cost) {
            (Some(p), Some(_)) => (
                Some(currency_str(p.currency).to_string()),
                Some(provenance_str(p.provenance).to_string()),
            ),
            _ => (None, None), // 未配价 / 缺量纲（D4：不超收、不兜底，不挂孤立币种）
        };
        let row = InferenceUsage {
            inference_id: ev.inference_id,
            org_id: ev.org_id.0.clone(),
            team_id: ev.team_id,
            project_id: ev.project_id,
            virtual_key_id: ev.virtual_key_id,
            model: ev.model,
            provider: ev.provider,
            // 别名计费可追溯（migration 0017）：把查价用的上游真名一并落库（此前用完即丢），令账本行携
            // 「本次实际后端」审计维度。`model` 归因不变（仍记入口别名）——上面查价块已 `as_deref()` 借用完毕并
            // 归还，此处移动安全。
            upstream_model: ev.upstream_model,
            input_tokens: ev.usage.input_tokens as i64,
            output_tokens: ev.usage.output_tokens as i64,
            reasoning_tokens: ev.usage.reasoning_tokens as i64,
            cached_tokens: ev.usage.cached_tokens as i64,
            cache_write_tokens: ev.usage.cache_write_tokens as i64,
            billed_seconds: ev.billed_seconds.map(|s| s as i64),
            billed_characters: ev.billed_characters.map(|c| c as i64),
            cost,
            currency,
            price_provenance: prov,
            // 定价时刻原值入库：对账据此重算即与落账同窗口（见 `UsageEvent::occurred_at`）。
            created_at: ev.occurred_at,
        };
        if let Err(e) = self.store.scope(ev.org_id).record_usage(&row).await {
            tracing::warn!(error = %e, inference_id = %row.inference_id, "计量写入失败（对内最终一致，丢弃）");
            // F7/G8：把静默丢失升格为可观测信号（PG 不可用时计费记录丢失不再无声）。
            metrics::counter!(
                names::SINK_FAILURES_TOTAL,
                names::L_SINK => "metering",
                names::L_REASON => "write",
            )
            .increment(1);
        }
    }
}

/// 货币 → 规范串（与 [`Currency`] 的 serde `rename_all = "snake_case"` 一致）。
/// **绝不用 `Debug`**：账本是结构化数据，串值须与库内 / 下游约定的 serde 形吻合（穷尽匹配，新增变体即编译失败提醒）。
/// `pub(crate)`：[`crate::reconcile`] 复用同一映射做账本币种比对（单一真源，落库串 ⟺ 对账串恒一致）。
pub(crate) fn currency_str(c: Currency) -> &'static str {
    match c {
        Currency::Usd => "usd",
        Currency::Cny => "cny",
    }
}

/// 价格来源 → 规范串（同步 [`PriceProvenance`] 的 serde snake_case）。
/// `Debug` 会出 `nativeofficial` 这类**无下划线**串，与读侧 / tenancy 测试夹具的 `native_official` 不符（codex P2）。
fn provenance_str(p: PriceProvenance) -> &'static str {
    match p {
        PriceProvenance::NativeOfficial => "native_official",
        PriceProvenance::ClosedLoopProbe => "closed_loop_probe",
        PriceProvenance::SeedModelsDev => "seed_models_dev",
        PriceProvenance::SeedLiteLlm => "seed_lite_llm",
        PriceProvenance::None => "none",
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn unpriced_model_yields_none_cost_path() {
        use fflocore_discovery::resolver::Resolver;
        let r = std::sync::Arc::new(Resolver::from_builtin().unwrap());
        let p = r
            .resolve("no-such-provider", "no-such-model-xyz")
            .capability
            .pricing;
        assert!(
            p.is_none()
                || crate::cost(
                    &fflocore_ir::IrUsage::default(),
                    p.as_ref().unwrap(),
                    chrono::Utc::now()
                )
                .is_none()
        );
    }

    /// 别名价格继承（复刻 [`DbMeteringSink::record`] 的取价回落）：入口别名**自身无价** → 回落
    /// `upstream_model` 真名查价，`claude-*` 等虚拟别名继承其后端 `deepseek-v4-flash`（builtin 空 provider
    /// 键有价）的价。断言选出的价可计价 + 算得非 NULL cost（无此继承前别名直查 None → cost NULL → 撞
    /// 预算闸 fail-closed）。
    #[tokio::test]
    async fn alias_inherits_upstream_pricing_when_alias_unpriced() {
        use fflocore_discovery::resolver::Resolver;
        let r = Resolver::from_builtin().unwrap();
        let provider = ""; // 虚拟别名多为 failover 链 → provider 空串（与 sink 同口径）。
        let alias_pricing = r.resolve(provider, "claude-alias-xyz").capability.pricing;
        assert!(
            !alias_pricing
                .as_ref()
                .is_some_and(crate::cost::is_priceable),
            "前提：虚拟别名自身在价目录查不到（否则本测试无意义）"
        );
        let upstream_model = Some("deepseek-v4-flash".to_string());
        // 调用 `record` 用的**同一个**选取函数（而非在测试里复刻一份规则——旧写法是一份拷贝，
        // 生产规则改了它照绿，正是审查点名的「fixture 失真导致长绿」）。
        let pricing =
            crate::cost::effective_pricing("claude-alias-xyz", upstream_model.as_deref(), |m| {
                r.resolve(provider, m).capability.pricing
            });
        let p = pricing.expect("别名无价但 upstream 有价 → 继承上游价（非 None）");
        assert!(crate::cost::is_priceable(&p), "继承的上游价可计价");
        let usage = fflocore_ir::IrUsage {
            input_tokens: 1000,
            output_tokens: 1000,
            ..Default::default()
        };
        assert!(
            crate::cost(&usage, &p, chrono::Utc::now()).is_some_and(|c| c > 0.0),
            "继承上游价后算得非 NULL 正成本（别名不再落 cost=NULL）"
        );
    }

    /// 守卫（ADR 0017 图像补价）：genmedia 出图行 `provider=None` → sink 走 `resolve("", model)` 查价。
    /// override 按空 provider 键入 `gemini-3-pro-image` 的 USD 刊例价（input $2/M、image-output $120/M），
    /// 故图像 token（candidatesTokenCount）算得**非 NULL** cost——复刻 [`DbMeteringSink::record`] 的取价路径。
    #[tokio::test]
    async fn genmedia_image_override_yields_token_cost() {
        use fflocore_discovery::pricing::{Currency, PriceProvenance};
        use fflocore_discovery::resolver::Resolver;
        let r = Resolver::from_builtin().unwrap();
        let p = r
            .resolve("", "gemini-3-pro-image") // sink 对 provider=None 行的精确取价键
            .capability
            .pricing
            .expect("gemini-3-pro-image 应有图像补价（overrides.toml 空 provider 条目）");
        assert_eq!(p.currency, Currency::Usd);
        assert_eq!(p.provenance, PriceProvenance::ClosedLoopProbe);
        assert_eq!(p.output, Some(120.0), "图像输出 $120/M tokens");
        assert_eq!(p.input, Some(2.0), "文本输入 $2/M tokens");
        // 一张 1K/2K 图 = 1120 输出 token（Google 刊例）+ 12 文本输入 token → 非 NULL，逐位反推 ≈ $0.134。
        let usage = fflocore_ir::IrUsage {
            input_tokens: 12,
            output_tokens: 1120,
            ..Default::default()
        };
        let c = crate::cost(&usage, &p, chrono::Utc::now()).expect("补价后图像 cost 非 NULL");
        // 1120×120/1e6 + 12×2/1e6 = 0.13440 + 0.000024 = 0.134424
        assert!((c - 0.134424).abs() < 1e-9, "图像 token cost: {c}");
    }

    /// 守卫（ADR 0017 Seedance 补价，对偶图像补价）：genmedia 视频行 `provider=None` + `billed_seconds=None`
    /// → sink 走 `resolve("", model)` + token `cost()`。override 按空 provider 键入
    /// `doubao-seedance-1-0-pro-fast-251015` 的火山方舟 CNY 刊例价（输出视频 token 4.20 元/M），故 Seedance
    /// 输出 token（completion_tokens）算得**非 NULL** cost——复刻 [`DbMeteringSink::record`] 无秒走 token 的取价路径。
    #[tokio::test]
    async fn genmedia_seedance_override_yields_token_cost() {
        use fflocore_discovery::pricing::{Currency, PriceProvenance};
        use fflocore_discovery::resolver::Resolver;
        let r = Resolver::from_builtin().unwrap();
        let p = r
            .resolve("", "doubao-seedance-1-0-pro-fast-251015") // sink 对 provider=None 视频行的精确取价键
            .capability
            .pricing
            .expect("doubao-seedance-1-0-pro-fast-251015 应有视频补价（overrides.toml 空 provider 条目）");
        assert_eq!(p.currency, Currency::Cny);
        assert_eq!(p.provenance, PriceProvenance::NativeOfficial);
        assert_eq!(p.output, Some(4.20), "输出视频 token 4.20 元/M");
        // Seedance 只报 completion_tokens → output_tokens（input=0）；#189 真机 480p/4s = 39285 token 实测。
        let usage = fflocore_ir::IrUsage {
            output_tokens: 39285,
            ..Default::default()
        };
        let c = crate::cost(&usage, &p, chrono::Utc::now()).expect("补价后 Seedance cost 非 NULL");
        // 39285×4.20/1e6 = 0.164997（≈¥0.165，与官网 1080p/5s≈¥1.02 同公式同率，逐位反推一致）
        assert!((c - 0.164997).abs() < 1e-9, "Seedance token cost: {c}");
    }

    /// 守卫（ADR 0017 Seedance v2.0 补价）：v2.0（doubao-seedance-2-0-260128）沿用 v1.0 同一 ARK task API +
    /// genmedia 旁路 `provider=None`/`billed_seconds=None` 取价路径，按空 provider 键入官网 CNY 刊例价
    /// 「文/图生视频（无视频输入）46 元/M」（本网关只暴露 T2V + 图片首帧 i2v，恒走 46 单率，不触 28 视频编辑率）。
    #[tokio::test]
    async fn genmedia_seedance_v2_override_yields_token_cost() {
        use fflocore_discovery::pricing::{Currency, PriceProvenance};
        use fflocore_discovery::resolver::Resolver;
        let r = Resolver::from_builtin().unwrap();
        let p = r
            .resolve("", "doubao-seedance-2-0-260128") // sink 对 provider=None 视频行的精确取价键
            .capability
            .pricing
            .expect("doubao-seedance-2-0-260128 应有视频补价（overrides.toml 空 provider 条目）");
        assert_eq!(p.currency, Currency::Cny);
        assert_eq!(p.provenance, PriceProvenance::NativeOfficial);
        assert_eq!(p.output, Some(46.00), "文/图生视频输出 token 46 元/M");
        // Seedance 只报 completion_tokens → output_tokens（input=0）；官网示例 15s 多镜头 ≈ 30.888 万 token。
        let usage = fflocore_ir::IrUsage {
            output_tokens: 308_880,
            ..Default::default()
        };
        let c =
            crate::cost(&usage, &p, chrono::Utc::now()).expect("补价后 Seedance v2.0 cost 非 NULL");
        // 308880×46/1e6 = 14.20848（≈¥14.2/15s ≈ 0.95 元/秒，吻合官网「1 元 1 秒」口径）
        assert!((c - 14.20848).abs() < 1e-9, "Seedance v2.0 token cost: {c}");
    }

    /// 守卫（ADR 0017 TTS 按字符补价，对偶 Seedance/图像）：genmedia 音频行 `provider=None` + `billed_characters=Some`
    /// → sink 走 `resolve("", model)` + [`character_cost`](crate::character_cost)。MiMo 当前限时免费，**生产
    /// overrides.toml 显式登记 0 价**；本测试用**合成非零 override**模拟收费后：一旦空 provider 键更新
    /// `output_per_character`，按字符量纲即算得**非 NULL** cost——复刻 [`DbMeteringSink::record`] 的取价 + 按字符分流。
    #[tokio::test]
    async fn genmedia_audio_per_character_override_yields_cost() {
        use fflocore_discovery::pricing::Currency;
        use fflocore_discovery::resolver::{Overrides, Resolver};
        // 合成 override：模拟「MiMo TTS 日后收费」往空 provider 键补 output_per_character（1 元/万字）。
        let overrides = Overrides::from_toml_str(
            r#"
[[override]]
provider_id = ""
model_id = "mimo-v2.5-tts"
pricing = { currency = "cny", provenance = "native_official", output_per_character = 0.0001 }
"#,
        )
        .unwrap();
        let r = Resolver::from_builtin().unwrap().with_overrides(overrides);
        let p = r
            .resolve("", "mimo-v2.5-tts") // sink 对 provider=None 音频行的精确取价键
            .capability
            .pricing
            .expect("补价后 mimo-v2.5-tts 应有按字符价（overrides.toml 空 provider 条目）");
        assert_eq!(p.currency, Currency::Cny);
        assert_eq!(p.output_per_character, Some(0.0001));
        // 朗读 12000 字 → 按字符量纲（billed_characters）走 character_cost；token 价缺位不影响。
        let c = crate::character_cost(12_000, &p).expect("补价后 TTS cost 非 NULL");
        assert!((c - 1.2).abs() < 1e-9, "TTS 按字符 cost: {c}"); // 12000 × 0.0001
        // 同一价目对 token 口径仍不可计价（守 is_priceable ⟺ token cost=Some 不变量）。
        assert!(!crate::cost::is_priceable(&p));
    }

    /// 回归（codex P2）：落库的 provenance/currency 串是 serde snake_case，而非 `Debug` 的无下划线形。
    #[test]
    fn provenance_and_currency_serialize_as_snake_case() {
        use super::{currency_str, provenance_str};
        use fflocore_discovery::pricing::{Currency, PriceProvenance};
        assert_eq!(
            provenance_str(PriceProvenance::NativeOfficial),
            "native_official"
        );
        assert_eq!(
            provenance_str(PriceProvenance::SeedModelsDev),
            "seed_models_dev"
        );
        assert_eq!(
            provenance_str(PriceProvenance::SeedLiteLlm),
            "seed_lite_llm"
        );
        assert_eq!(currency_str(Currency::Cny), "cny");
        assert_eq!(currency_str(Currency::Usd), "usd");
    }
}
