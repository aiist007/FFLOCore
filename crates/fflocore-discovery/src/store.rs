//! 能力路由表持久化 `CapabilityStore` —— 把解析结果落成 TOML（核心需求 #4「记下来一个路由表」）。
//!
//! MVP = 提交的金样本文件（沿用 `fflocore-providers` 的「const 单一事实源 + `committed_*_matches_*` 防漂移」模式，
//! 零新基建）。D4 起随多租户控制面升 Postgres。
//!
//! 持久化行 [`CapabilityRow`] 是 [`ResolvedModel`] 的**扁平**化形（能力字段拍平），避免 TOML array-of-tables 里嵌套
//! 子表的排序坑；纯标量/数组字段，`[[model]]` 块清爽可读、可往返。

use serde::{Deserialize, Serialize};

use crate::pricing::Pricing;
use crate::protocol::{Confidence, Provenance, ReasoningKind, WireProtocol};
use crate::resolver::{ResolvedModel, Resolver};

/// 金样本覆盖的代表性 (provider_id, model_id) ——覆盖 chat / reasoning / embedding / anthropic 族 / 用户 MiMo 例 / 未知 provider。
/// `emit_capability_sample` 示例与 [`committed_sample_matches_builder`] 金样本测试共用此清单。
pub const SAMPLE_MODELS: &[(&str, &str)] = &[
    ("openai", "gpt-4o"),
    ("openai", "gpt-4.1"), // LiteLLM 补出 Responses（name-independent）
    ("deepseek", "deepseek-reasoner"), // reasoning 明文
    ("xiaomi", "mimo-v2.5-pro"), // 小米 MiMo 国内旗舰（在售；原 token-plan-sgp 占位价已弃）
    ("alibaba-cn", "qwen3-max"), // 通义旗舰（在售；原 qwen-max 旧名内地表已无）
    ("zhipuai", "glm-4.7"), // 智谱在售主力（原 glm-4.6 官网已下架）
    ("minimax-cn", "MiniMax-M2"), // anthropic 族
    ("some-new-vendor", "text-embedding-3-large"), // 未种子覆盖的 embedding
];

/// 能力路由表的一行（[`ResolvedModel`] 的扁平持久化形）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CapabilityRow {
    pub provider_id: String,
    pub model_id: String,
    pub protocols: Vec<WireProtocol>,
    pub source: Provenance,
    pub confidence: Confidence,
    pub tools: bool,
    pub vision: bool,
    pub reasoning: ReasoningKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modalities_in: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modalities_out: Vec<String>,
    /// 价格（USD 种子基底 / 后续 CNY 原生 / 闭环）；无价留 `None`，序列化为 `[model.pricing]` 子表（须为末字段：TOML 要求值在子表前）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<Pricing>,
}

impl CapabilityRow {
    /// 从解析结果扁平化（`BTreeSet` 协议 → 有序 `Vec`，确定性）。
    pub fn from_resolved(r: &ResolvedModel) -> Self {
        Self {
            provider_id: r.provider_id.clone(),
            model_id: r.model_id.clone(),
            protocols: r.protocols.iter().copied().collect(),
            source: r.source,
            confidence: r.confidence,
            tools: r.capability.tools,
            vision: r.capability.vision,
            reasoning: r.capability.reasoning,
            context_window: r.capability.context_window,
            max_output: r.capability.max_output,
            modalities_in: r.capability.modalities_in.clone(),
            modalities_out: r.capability.modalities_out.clone(),
            pricing: r.capability.pricing.clone(),
        }
    }
}

/// 能力路由表（可序列化为 TOML 的 `[[model]]` 数组）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CapabilityTable {
    #[serde(default, rename = "model")]
    pub rows: Vec<CapabilityRow>,
}

/// 对给定 (provider, model) 清单逐一解析、建表（确定性：顺序即输入顺序）。
pub fn build_table(resolver: &Resolver, pairs: &[(&str, &str)]) -> CapabilityTable {
    let rows = pairs
        .iter()
        .map(|(p, m)| CapabilityRow::from_resolved(&resolver.resolve(p, m)))
        .collect();
    CapabilityTable { rows }
}

/// 用内置代表性清单建金样本表。
pub fn build_sample_table(resolver: &Resolver) -> CapabilityTable {
    build_table(resolver, SAMPLE_MODELS)
}

/// 序列化能力表为 TOML。
pub fn to_toml(table: &CapabilityTable) -> Result<String, toml::ser::Error> {
    toml::to_string_pretty(table)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_roundtrips_through_toml() {
        let r = Resolver::from_builtin().expect("种子");
        let table = build_sample_table(&r);
        assert!(!table.rows.is_empty());
        let s = to_toml(&table).expect("序列化");
        let back: CapabilityTable = toml::from_str(&s).expect("反序列化");
        assert_eq!(table.rows, back.rows, "能力表 TOML 往返应一致");
    }

    #[test]
    fn mimo_example_lands_in_table() {
        // 小米 MiMo 国内旗舰应出现在表里、且协议含 Chat（openai-compatible 族）。
        let r = Resolver::from_builtin().expect("种子");
        let table = build_sample_table(&r);
        let mimo = table
            .rows
            .iter()
            .find(|row| row.provider_id == "xiaomi")
            .expect("应含小米 MiMo 国内行");
        assert!(mimo.protocols.contains(&WireProtocol::Chat));
    }

    /// 金样本：提交的 `config/discovery/capability_sample.toml` 必须与构建器输出逐字一致（防漂移）。
    /// 漂移修复：`cargo run -p fflocore-discovery --example emit_capability_sample > config/discovery/capability_sample.toml`。
    #[test]
    fn committed_sample_matches_builder() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../config/discovery/capability_sample.toml"
        );
        let committed = std::fs::read_to_string(path)
            .expect("应存在 config/discovery/capability_sample.toml（用 examples/emit_capability_sample 生成）");
        let built = to_toml(&build_sample_table(
            &Resolver::from_builtin().expect("种子"),
        ))
        .expect("序列化");
        assert_eq!(
            committed, built,
            "capability_sample.toml 与构建器漂移；重跑 emit_capability_sample 重新生成"
        );
    }
}
