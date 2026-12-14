//! guardrail 运行期策略（默认 + per-org 覆盖）。config seed→domain 映射在 gateway 完成
//! （仿 RetentionTierPolicy：seed 在 fflocore-config，运行期策略在本 crate）。

use crate::detect::PiiCategory;
use std::collections::HashMap;

/// PII 处理模式。④.1 起全实装 Off/Redact/Mask/Hash/Reversible。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PiiMode {
    Off,
    Redact,
    Mask,
    Hash,
    Reversible,
}

/// 启用的 PII 类别（默认全集；config 可限定子集，F7.4 per-tenant 粒度）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PiiCategories {
    /// 全集（默认）。
    #[default]
    All,
    /// 显式子集。
    Only(Vec<PiiCategory>),
}

impl PiiCategories {
    /// 解析为启用的类别集（检测器入参）。
    pub fn enabled(&self) -> Vec<PiiCategory> {
        match self {
            PiiCategories::All => PiiCategory::ALL.to_vec(),
            PiiCategories::Only(v) => v.clone(),
        }
    }
}

/// 引擎部分故障时的降级策略（绝不 raw pass PII）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureMode {
    /// 能降级 redact 就 redact，彻底不能才 Block（默认）。
    RedactOrBlock,
    /// 故障即 Block。
    Block,
    /// 故障放行（仅适用于与 PII 无关的单元，如越狱规则崩）。
    Passthrough,
}

/// 单租户生效策略。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrgGuardrailPolicy {
    pub pii_mode: PiiMode,
    /// 启用的 PII 类别（④.1；默认全集）。
    pub pii_categories: PiiCategories,
    pub jailbreak: bool,         // ④.2 消费
    pub output_moderation: bool, // ④.2 消费
    pub on_failure: FailureMode,
}

impl Default for OrgGuardrailPolicy {
    fn default() -> Self {
        Self {
            pii_mode: PiiMode::Off,
            pii_categories: PiiCategories::All,
            jailbreak: false,
            output_moderation: false,
            on_failure: FailureMode::RedactOrBlock,
        }
    }
}

impl OrgGuardrailPolicy {
    /// 任一能力开启即"活跃"（链须跑单元）；全关 = 纯 passthrough（链零开销短路）。
    /// ④.2：修正 ④.0/④.1 仅看 `pii_mode` 的短路——否则"PII 关、只开越狱/审核"会静默跳过单元。
    pub fn is_active(&self) -> bool {
        self.pii_mode != PiiMode::Off || self.jailbreak || self.output_moderation
    }
}

/// 默认策略 + per-org 覆盖（仿 RetentionTierPolicy）。
#[derive(Debug, Clone)]
pub struct GuardrailPolicy {
    default: OrgGuardrailPolicy,
    overrides: HashMap<String, OrgGuardrailPolicy>,
}

impl GuardrailPolicy {
    pub fn new(
        default: OrgGuardrailPolicy,
        overrides: HashMap<String, OrgGuardrailPolicy>,
    ) -> Self {
        Self { default, overrides }
    }

    /// 解析该 org 生效策略（覆盖优先，否则默认）。
    pub fn resolve(&self, org: &str) -> &OrgGuardrailPolicy {
        self.overrides.get(org).unwrap_or(&self.default)
    }

    /// 全局默认策略（审计 F11：boot 交叉校验用——默认档 full 的部署须默认策略 PII 开）。
    pub fn default_policy(&self) -> &OrgGuardrailPolicy {
        &self.default
    }

    /// 遍历 per-org 覆盖（审计 F11：找出被覆盖关掉 PII、却仍解析 full 档的 org）。
    pub fn org_overrides(&self) -> impl Iterator<Item = (&str, &OrgGuardrailPolicy)> {
        self.overrides.iter().map(|(k, v)| (k.as_str(), v))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_override_then_default() {
        let mut ov = HashMap::new();
        ov.insert(
            "acme".to_string(),
            OrgGuardrailPolicy {
                pii_mode: PiiMode::Redact,
                ..Default::default()
            },
        );
        let p = GuardrailPolicy::new(OrgGuardrailPolicy::default(), ov);
        assert_eq!(p.resolve("acme").pii_mode, PiiMode::Redact);
        assert_eq!(p.resolve("ghost").pii_mode, PiiMode::Off); // 回退默认
    }

    #[test]
    fn is_active_any_capability() {
        // 全关 = 非活跃（passthrough）。
        assert!(!OrgGuardrailPolicy::default().is_active());
        // 任一开 = 活跃。
        assert!(
            OrgGuardrailPolicy {
                pii_mode: PiiMode::Redact,
                ..Default::default()
            }
            .is_active()
        );
        assert!(
            OrgGuardrailPolicy {
                jailbreak: true,
                ..Default::default()
            }
            .is_active(),
            "PII 关、只开越狱也须活跃（④.2 短路修正）"
        );
        assert!(
            OrgGuardrailPolicy {
                output_moderation: true,
                ..Default::default()
            }
            .is_active()
        );
    }
}
