//! reasoning/IR 回喂 —— 把发现的 reasoning 模型 cross-check `fflocore-ir` 的 P1.4 策略表
//! [`resolve_strip`](fflocore_ir::reasoning::resolve_strip) 覆盖（D3b）。
//!
//! discovery 的 resolved reasoning **含种子信号**（models.dev `reasoning_flag`），而 `resolve_strip` **只看名字**；
//! 故能找出「种子知其会推理、但策略表无显式规则 → 落默认 `StripAll`」的模型——这正是多轮 reasoning 回传
//! LiteLLM #27946 的隐患（system-design §2.4）。**surface 出来供人工补规则**（P1.4 代码维护表 / P2 DB 化），
//! discovery 不自动改策略表（reasoning 是 Critical 风险点，人工把关）。

use fflocore_ir::reasoning::{StripDecision, resolve_strip};
use serde::Serialize;

use crate::native_price::NativePriceTable;
use crate::protocol::ReasoningKind;
use crate::resolver::ResolvedModel;

/// 一条 reasoning 覆盖缺口：discovery 判其为 reasoning，但 `resolve_strip` 落默认 `StripAll`（策略表无规则）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReasoningGap {
    pub model_id: String,
    /// discovery（种子 + 名字）判定的 reasoning 载体。
    pub discovered_reasoning: ReasoningKind,
    /// 给维护者的提示。
    pub hint: String,
}

/// 扫描发现的模型，列出 reasoning 覆盖缺口（供 Admin 向导提示补 overrides.toml 覆写）。
///
/// 缺口判据：`reasoning ∈ {Plaintext, Signed}`（须显式 keep / striptext / signature）但**有效决策**落
/// `StripAll`（默认安全态 = 名字模式表无规则且无 override 覆写）。`Encrypted`（o 系列）落 `StripAll`
/// 是**正确对齐**、`None` 非 reasoning，均不算缺口。
///
/// A2：有效决策 = `reasoning_replay` 覆写（overrides.toml）优先，缺省回退名字模式表 `resolve_strip`——
/// 与运行期 gateway 的判定口径同源；补一条 override 即闭缺口（不再要求改代码）。
pub fn reasoning_coverage_gaps(models: &[ResolvedModel]) -> Vec<ReasoningGap> {
    models
        .iter()
        .filter_map(|m| {
            let kind = m.capability.reasoning;
            // 仅明文 / 带签名需显式规则；None 非 reasoning、Encrypted 落 StripAll 本就正确。
            if !matches!(kind, ReasoningKind::Plaintext | ReasoningKind::Signed) {
                return None;
            }
            let effective = m
                .capability
                .reasoning_replay
                .map(crate::protocol::ReplayBehavior::to_strip)
                .unwrap_or_else(|| resolve_strip(&m.model_id));
            if effective == StripDecision::StripAll {
                Some(ReasoningGap {
                    model_id: m.model_id.clone(),
                    discovered_reasoning: kind,
                    hint: format!(
                        "discovery 判为 {kind:?} reasoning（含种子信号），但有效 strip 决策落默认 StripAll —— \
                         多轮回传有 #27946 隐患，建议在 overrides.toml 补 reasoning_replay 覆写（A2）"
                    ),
                })
            } else {
                None
            }
        })
        .collect()
}

/// 一条价格覆盖缺口：发现的模型无任何价格信号（种子 + LiteLLM 均未覆盖）→ 提示管理员补官方刊例价。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PriceGap {
    pub provider_id: String,
    pub model_id: String,
    /// 给管理员的提示。
    pub hint: String,
}

/// 扫描发现的模型，列出价格覆盖缺口（供 Admin 向导提示在模型页补价）。
///
/// Phase 1 判据：`capability.pricing.is_none()`（种子 + LiteLLM 都没给出任何价位）→ 缺口。
/// 「USD 转售价 → 应补国产 RMB 刊例价」的提示留 P2（届时有原生 provider 分类 + RMB 抓取机制，
/// P1 无可靠「国产原生端点」信号，硬编码厂商名单太脆，不在此阶段做）。
pub fn price_coverage_gaps(models: &[ResolvedModel]) -> Vec<PriceGap> {
    models
        .iter()
        .filter(|m| m.capability.pricing.is_none())
        .map(|m| PriceGap {
            provider_id: m.provider_id.clone(),
            model_id: m.model_id.clone(),
            hint: format!(
                "{} / {} 无价格（种子 + LiteLLM 均未覆盖）—— 建议在模型页补充官方刊例价",
                m.provider_id, m.model_id
            ),
        })
        .collect()
}

/// 扫描发现的模型，列出「应补 RMB」缺口：provider 已登记原生价（= 国产原生端点）但**该具体模型**尚无原生 RMB 条目。
///
/// Phase 2a 判据靠 curated 原生表驱动（非硬编码厂商名单）：
/// `!mid.contains('/') && native.has_provider(pid) && native.price_for(pid, mid).is_none()`。
/// 第一项是 model-level 信号：带厂商前缀的 model_id（含 '/'，如 `deepseek-ai/…`、`nvidia/nemotron-*`）是聚合平台
/// （NVIDIA NIM / OpenRouter）的转售命名、**非一方原生端点的裸模型名**。这类聚合 provider 可能因登记了部分转售
/// 模型的原生价而令 `has_provider` 为真（如 nvidia 转售国产模型按原厂 RMB 计），但其自家/未登记模型（nemotron
/// 保持 USD）不该被误报「应补 RMB」——故用裸名（无 '/'）排除（codex PR#228 P2）。
/// 局限：**完全未登记**的国产原生 provider（表里一条都没有）无法在此识别——那需要 provider 注册表或 Phase 2b 抓取发现，
/// 不在 2a 范围（Phase 1 已记此权衡：无可靠「国产原生端点」信号，硬编码名单太脆）。
pub fn native_price_gaps(models: &[ResolvedModel], native: &NativePriceTable) -> Vec<PriceGap> {
    models
        .iter()
        .filter(|m| {
            // 带厂商前缀（含 '/'）= 聚合平台转售命名，非一方原生端点裸模型名 → 不纳入「应补 RMB」（见上 doc，codex PR#228 P2）。
                !m.model_id.contains('/')
                && native.has_provider(&m.provider_id)
                && native
                    .price_for_family(&m.provider_id, &m.model_id)
                    .is_none()
        })
        .map(|m| PriceGap {
            provider_id: m.provider_id.clone(),
            model_id: m.model_id.clone(),
            hint: format!(
                "{} / {} 走原生端点但无 RMB 刊例价（同厂其他模型已登记）—— 建议补国产官网 RMB 原生价",
                m.provider_id, m.model_id
            ),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::pricing::Pricing;
    use crate::protocol::{Capability, Confidence, Provenance, WireProtocol};

    fn model(id: &str, reasoning: ReasoningKind) -> ResolvedModel {
        ResolvedModel {
            provider_id: "p".to_string(),
            model_id: id.to_string(),
            protocols: BTreeSet::from([WireProtocol::Chat]),
            capability: Capability {
                reasoning,
                ..Capability::default()
            },
            source: Provenance::SeedModelsDev,
            confidence: Confidence::High,
        }
    }

    #[test]
    fn seed_reasoning_without_policy_rule_is_a_gap() {
        // 种子标 reasoning（Plaintext），但名字无 thinking/reasoner 特征 → resolve_strip 落 StripAll = 缺口。
        let gaps = reasoning_coverage_gaps(&[model("glm-4.6", ReasoningKind::Plaintext)]);
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].model_id, "glm-4.6");
        assert_eq!(gaps[0].discovered_reasoning, ReasoningKind::Plaintext);
    }

    #[test]
    fn name_covered_thinking_model_is_not_a_gap() {
        // 名字含 thinking → resolve_strip=Keep，策略表已覆盖。
        let gaps =
            reasoning_coverage_gaps(&[model("doubao-1.5-thinking-pro", ReasoningKind::Plaintext)]);
        assert!(gaps.is_empty(), "thinking 子串已被策略表覆盖: {gaps:?}");
    }

    #[test]
    fn deepseek_reasoner_is_not_a_gap() {
        // resolve_strip=StripText（已覆盖）。
        let gaps = reasoning_coverage_gaps(&[model("deepseek-reasoner", ReasoningKind::Plaintext)]);
        assert!(gaps.is_empty());
    }

    #[test]
    fn o_series_encrypted_is_not_a_gap() {
        // o 系列：discovery=Encrypted、resolve_strip=StripAll → 正确对齐。
        let gaps = reasoning_coverage_gaps(&[model("o3", ReasoningKind::Encrypted)]);
        assert!(gaps.is_empty());
    }

    #[test]
    fn signed_anthropic_is_not_a_gap() {
        // claude → resolve_strip=KeepWithSignature（已覆盖）。
        let gaps = reasoning_coverage_gaps(&[model("claude-opus-4-1", ReasoningKind::Signed)]);
        assert!(gaps.is_empty());
    }

    #[test]
    fn non_reasoning_model_is_not_a_gap() {
        let gaps = reasoning_coverage_gaps(&[model("gpt-4o", ReasoningKind::None)]);
        assert!(gaps.is_empty());
    }

    #[test]
    fn model_without_price_is_a_gap() {
        // 默认 model() 的 capability.pricing = None → 缺价缺口。
        let gaps = price_coverage_gaps(&[model("mystery-7b", ReasoningKind::None)]);
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].model_id, "mystery-7b");
        assert!(gaps[0].hint.contains("无价格"));
    }

    #[test]
    fn priced_model_is_not_a_gap() {
        let mut m = model("gpt-4o", ReasoningKind::None);
        m.capability.pricing = Some(Pricing {
            input: Some(2.5),
            ..Pricing::default()
        });
        assert!(price_coverage_gaps(&[m]).is_empty(), "有价不应算缺口");
    }

    /// 指定 (provider, model) 的极简 ResolvedModel（原生缺口检测只看 provider_id/model_id）。
    fn model_pm(provider: &str, model_id: &str) -> ResolvedModel {
        ResolvedModel {
            provider_id: provider.to_string(),
            model_id: model_id.to_string(),
            protocols: BTreeSet::from([WireProtocol::Chat]),
            capability: Capability::default(),
            source: Provenance::SeedModelsDev,
            confidence: Confidence::High,
        }
    }

    #[test]
    fn native_provider_model_without_rmb_is_a_gap() {
        // deepseek 已登记原生价（deepseek-chat）→ 同厂未登记的 deepseek-coder 应标「应补 RMB」；
        // 已登记的 deepseek-chat 与非原生的 openai/gpt-4o 都不算缺口。
        let native = NativePriceTable::from_toml_str(
            r#"
            [[price]]
            provider = "deepseek"
            model = "deepseek-chat"
            currency = "cny"
            input = 2.0
            "#,
        )
        .expect("原生价表应解析");
        let models = [
            model_pm("deepseek", "deepseek-chat"),
            model_pm("deepseek", "deepseek-coder"),
            model_pm("openai", "gpt-4o"),
        ];
        let gaps = native_price_gaps(&models, &native);
        assert_eq!(gaps.len(), 1, "只有同厂未登记的模型算缺口: {gaps:?}");
        assert_eq!(gaps[0].provider_id, "deepseek");
        assert_eq!(gaps[0].model_id, "deepseek-coder");
        assert!(gaps[0].hint.contains("RMB"));
    }

    #[test]
    fn native_gap_treats_deepseek_flash_version_alias_as_priced() {
        let native = NativePriceTable::from_toml_str(
            r#"
            [[price]]
            provider = "deepseek"
            model = "deepseek-flash"
            currency = "cny"
            input = 1.0
            output = 4.0
            "#,
        )
        .expect("原生价表应解析");
        let gaps = native_price_gaps(&[model_pm("deepseek", "deepseek-v4.1-flash")], &native);
        assert!(gaps.is_empty(), "DeepSeek Flash 版本别名不应产生 RMB 缺口");
    }

    #[test]
    fn non_native_provider_is_not_a_native_gap() {
        // 表里完全没有 openai → openai 非原生端点，其 USD 模型不在「应补 RMB」之列（2a 已知局限）。
        let native = NativePriceTable::from_toml_str(
            r#"
            [[price]]
            provider = "deepseek"
            model = "deepseek-chat"
            currency = "cny"
            input = 2.0
            "#,
        )
        .expect("原生价表应解析");
        let gaps = native_price_gaps(&[model_pm("openai", "gpt-4o")], &native);
        assert!(gaps.is_empty(), "非登记原生 provider 不应算原生缺口");
    }

    #[test]
    fn native_gap_skips_aggregator_prefixed_models() {
        // codex PR#228 P2：nvidia 转售国产模型登记了 (nvidia, deepseek-ai/…) 原生价 → has_provider("nvidia")=true，
        // 但 nvidia 是聚合平台，其自家/未登记模型(nvidia/nemotron-*，应保持 USD)不该被误报「应补 RMB」。
        // 判据：带厂商前缀(含 '/')的 model_id 非一方原生端点裸名，gap detection 跳过。
        let native = NativePriceTable::from_toml_str(
            r#"
            [[price]]
            provider = "nvidia"
            model = "deepseek-ai/deepseek-v4-flash"
            currency = "cny"
            input = 1.0
            output = 2.0
            "#,
        )
        .expect("原生价表应解析");
        let models = [
            // nvidia 自家、带前缀、无 RMB 价——has_provider("nvidia")=true 但不应报 gap。
            model_pm("nvidia", "nvidia/nemotron-3-ultra-550b-a55b"),
            // 已登记转售模型也带前缀，本就有价不报；一并确认带前缀不进 gap。
            model_pm("nvidia", "deepseek-ai/deepseek-v4-flash"),
        ];
        let gaps = native_price_gaps(&models, &native);
        assert!(
            gaps.is_empty(),
            "聚合平台带前缀模型不应报「应补 RMB」gap，实得 {gaps:?}"
        );
    }

    // ───────────────── A2：override 闭缺口 + 全 MATRIX 单源一致性 ─────────────────

    #[test]
    fn override_replay_closes_reasoning_gap() {
        use crate::protocol::ReplayBehavior;
        // 无覆写：glm-4.6 是缺口（同 seed_reasoning_without_policy_rule_is_a_gap）。
        let mut m = model("glm-4.6", ReasoningKind::Plaintext);
        assert_eq!(reasoning_coverage_gaps(std::slice::from_ref(&m)).len(), 1);
        // 补一条 reasoning_replay 覆写 → 缺口闭合（A2 价值：不改代码、只改 overrides.toml）。
        m.capability.reasoning_replay = Some(ReplayBehavior::StripText);
        assert!(
            reasoning_coverage_gaps(&[m]).is_empty(),
            "覆写后有效决策非 StripAll → 缺口闭合"
        );
    }

    /// A2 验收（单源一致性）：全 MATRIX 内置目录上，admin 展示的 ReasoningKind 与运行期 strip
    /// 决策一致——Plaintext/Signed 模型的有效决策不得落默认 StripAll。**按双键检查**：
    /// 能力以上游名解析（目录真源），决策另按客户端 alias 评估（运行期 model_hint = alias）。
    #[test]
    fn matrix_reasoning_kind_consistent_with_runtime_strip() {
        let resolver = crate::resolver::Resolver::from_builtin().expect("内置种子");
        let mut gaps = Vec::new();
        for e in fflocore_providers::MATRIX.iter() {
            let resolved = resolver.resolve(e.provider_key, e.upstream_model);
            // 运行期键 = alias：能力照目录、键换 alias 再评一次（alias≠upstream 时防口径分裂）。
            let mut by_alias = resolved.clone();
            by_alias.model_id = e.alias.to_string();
            gaps.extend(reasoning_coverage_gaps(&[resolved, by_alias]));
        }
        gaps.dedup_by(|a, b| a.model_id == b.model_id);
        assert!(
            gaps.is_empty(),
            "MATRIX 存在 reasoning 覆盖缺口（在 config/discovery/overrides.toml 补 reasoning_replay 即闭）：\n{:#?}",
            gaps.iter().map(|g| &g.model_id).collect::<Vec<_>>()
        );
    }
}
