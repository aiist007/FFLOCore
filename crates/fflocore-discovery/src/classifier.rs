//! 名字启发式分类器 —— 从模型名字符串推断协议/能力（**主信号**，零成本、可离线）。
//!
//! 复刻 `fflocore-ir` [`reasoning::policy::resolve_strip`] 的机制：**小写化副本 + 优先级 contains/ends_with
//! 分派 + 默认回退**，明确族先判、用例表（含 negative case）守边界。
//!
//! 设计纪律（关键，照 policy.rs 的 `o3-thinking` 防误命中思路）：
//! - **协议**：名字几乎只能区分 `Embeddings` vs 其它；Chat/Responses/Anthropic/Gemini 的区分是 **provider 端点层**
//!   （models.dev `npm`/`api`）的职责，不在模型名里 → 非 embedding 一律落 `Chat`（规范线），由端点层/种子覆盖。
//! - **reasoning**：只认可靠信号 `o 系列 / reasoner / -r1 / 含 thinking`；**不**把裸 `-max`/`-none` 当 reasoning
//!   （`qwen-max` 是纯文本旗舰，若按 deepseek 的 `-max` 思考后缀误判则错）。
//! - **多模态**：`omni/vl/vision` 高置信；**`max` 仅低置信**（`qwen-max` 实为纯文本，须由种子表 attachment/modalities 覆盖）——
//!   忠实用户「omni/max 大概率全模态」的*意图*，但不让一个已知反例变成高置信硬事实。

use crate::protocol::{Confidence, ReasoningKind, WireProtocol};

/// 名字启发式分类结果（单一信号源；resolver 据此挂 `Provenance::NameHeuristic` + `confidence`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameClassification {
    /// 名字层能判的主协议：`Embeddings`（embedding 名）或 `Chat`（其余，规范线）。
    pub primary_protocol: WireProtocol,
    /// reasoning 载体推断（`None`/`Plaintext`/`Encrypted`；`Signed` 由 provider 层定）。
    pub reasoning: ReasoningKind,
    /// 多模态可能（`omni/vl/vision` 可靠；`max` 弱信号，见模块文档）。
    pub multimodal: bool,
    /// 本次推断整体置信度（= 命中的最强信号）。
    pub confidence: Confidence,
}

/// 名字启发式分类（大小写不敏感）。判定顺序即「明确族先判 + 回退」。
pub fn classify(model: &str) -> NameClassification {
    let m = model.to_ascii_lowercase();

    // 1) Embeddings 族：名字含 embedding/embed/bge/gte/m3e/... → Embeddings（名字信号可靠 → High）。
    if is_embedding(&m) {
        return NameClassification {
            primary_protocol: WireProtocol::Embeddings,
            reasoning: ReasoningKind::None,
            multimodal: false,
            confidence: Confidence::High,
        };
    }

    // 2) reasoning 载体（与 resolve_strip 家族对齐；裸 -max/-none 不算，防 qwen-max 误判）。
    let reasoning = classify_reasoning(&m);

    // 3) 多模态：强信号（omni/vl/vision）vs 弱信号（max）。
    let mm_strong = is_multimodal_strong(&m);
    let mm_weak = is_multimodal_weak(&m);
    let multimodal = mm_strong || mm_weak;

    // 4) 整体置信：取命中的最强信号。reasoning 命中或多模态强信号 → Medium；仅弱信号 / 无信号 → Low。
    let confidence = if reasoning != ReasoningKind::None || mm_strong {
        Confidence::Medium
    } else {
        Confidence::Low
    };

    // 名字不区分 Chat/Anthropic/Gemini（provider 端点层职责）→ 默认 Chat 规范线。
    NameClassification {
        primary_protocol: WireProtocol::Chat,
        reasoning,
        multimodal,
        confidence,
    }
}

/// 嵌入族：名字子串命中常见 embedding 命名（覆盖国内外：text-embedding / bge / gte / m3e / jina-embeddings …）。
fn is_embedding(m: &str) -> bool {
    const NEEDLES: &[&str] = &[
        "embedding",
        "embed",
        "text-embedding",
        "bge",
        "gte",
        "m3e",
        "jina-embeddings",
    ];
    NEEDLES.iter().any(|n| m.contains(n))
}

/// reasoning 载体推断：o 系列加密；reasoner/-r1/含 thinking 明文。**不含**裸 -max/-none（见模块文档）。
fn classify_reasoning(m: &str) -> ReasoningKind {
    // o 系列：首字符 'o' + 次字符数字（o1/o3/o4-mini…），与 policy.rs `is_openai_o_series` 同判。
    // 安全优先：即便同时含 thinking（如假想 "o3-thinking"），o 系列加密 reasoning 也先命中。
    if is_o_series(m) {
        return ReasoningKind::Encrypted;
    }
    if m.contains("reasoner") || m.contains("-r1") || m == "r1" || m.contains("thinking") {
        return ReasoningKind::Plaintext;
    }
    ReasoningKind::None
}

/// OpenAI o 系列：首字符 `o` + 次字符为数字。排除 `omni`(o+m)、`openai`(o+p) 等非 o 系列。
fn is_o_series(m: &str) -> bool {
    let b = m.as_bytes();
    b.len() >= 2 && b[0] == b'o' && b[1].is_ascii_digit()
}

/// 多模态强信号：omni / vl / vision（命名可靠表多模态）。
fn is_multimodal_strong(m: &str) -> bool {
    m.contains("omni")
        || m.contains("vision")
        || m.contains("-vl")
        || m.contains("vl-")
        || m == "vl"
}

/// 多模态弱信号：含 `max`（忠实用户意图，但 qwen-max 等实为纯文本 → 低置信，须种子覆盖）。
fn is_multimodal_weak(m: &str) -> bool {
    m.contains("max")
}

#[cfg(test)]
mod tests {
    //! 用例表（照 policy.rs `cases()` 风格）：协议/reasoning/多模态三轴 + negative case。
    //! 这是名字启发式的边界守护：embedding 名可靠、reasoning 只认明确族、`-max` 不误判为 reasoning、
    //! `qwen-max` 多模态只给低置信（须种子覆盖）。
    use super::*;

    /// (模型名, 期望协议, 期望 reasoning, 期望多模态)
    fn cases() -> Vec<(&'static str, WireProtocol, ReasoningKind, bool)> {
        use ReasoningKind::*;
        use WireProtocol::*;
        vec![
            // ── Embeddings 族（名字可靠）──
            ("text-embedding-3-large", Embeddings, None, false),
            ("text-embedding-v4", Embeddings, None, false), // 通义 embedding
            ("bge-m3", Embeddings, None, false),
            ("BAAI/bge-large-zh", Embeddings, None, false),
            ("gte-rerank", Embeddings, None, false), // gte 命中 embedding 族
            // ── 普通 Chat（默认规范线，无特征）──
            ("deepseek-chat", Chat, None, false),
            ("glm-4.6", Chat, None, false),
            ("moonshot-v1-8k", Chat, None, false),
            ("gpt-4o", Chat, None, false), // 4o 多模态由种子定，名字不强判
            // ── reasoning：o 系列加密 ──
            ("o1", Chat, Encrypted, false),
            ("o3-mini", Chat, Encrypted, false),
            ("o4-mini", Chat, Encrypted, false),
            // ── reasoning：明文（reasoner / -r1 / thinking）──
            ("deepseek-reasoner", Chat, Plaintext, false),
            ("deepseek-r1", Chat, Plaintext, false),
            ("deepseek-v3.2-thinking", Chat, Plaintext, false),
            ("doubao-seed-1.6-thinking", Chat, Plaintext, false),
            // ── 多模态：强信号 omni/vl/vision ──
            ("qwen3-omni", Chat, None, true),
            ("qwen-vl-max", Chat, None, true), // vl 多模态；-max 不当 reasoning
            ("glm-4.5v-vision", Chat, None, true),
            // ── negative case（边界守护）──
            ("qwen-max", Chat, None, true), // -max → 多模态(弱)，但**不是** reasoning（关键负例）
            ("qwen-plus", Chat, None, false),
            ("ernie-4.0-8k", Chat, None, false),
            ("opus-mini", Chat, None, false), // 'o'+'p' 非 o 系列，不误判 reasoning
        ]
    }

    #[test]
    fn classify_table() {
        for (name, proto, reasoning, multimodal) in cases() {
            let c = classify(name);
            assert_eq!(c.primary_protocol, proto, "协议判错: {name}");
            assert_eq!(c.reasoning, reasoning, "reasoning 判错: {name}");
            assert_eq!(c.multimodal, multimodal, "多模态判错: {name}");
        }
    }

    #[test]
    fn classify_is_case_insensitive() {
        assert_eq!(
            classify("DeepSeek-Reasoner").reasoning,
            ReasoningKind::Plaintext
        );
        assert_eq!(classify("O3-Mini").reasoning, ReasoningKind::Encrypted);
        assert_eq!(
            classify("Text-Embedding-3-Large").primary_protocol,
            WireProtocol::Embeddings
        );
    }

    #[test]
    fn qwen_max_multimodal_is_low_confidence_not_reasoning() {
        // 关键负例：qwen-max 含 max → 多模态弱信号（低置信，须种子表覆盖），但绝不可判为 reasoning。
        let c = classify("qwen-max");
        assert!(c.multimodal, "max 应给多模态弱信号");
        assert_eq!(
            c.confidence,
            Confidence::Low,
            "max 多模态须低置信（qwen-max 实为纯文本）"
        );
        assert_eq!(
            c.reasoning,
            ReasoningKind::None,
            "裸 -max 不得判为 reasoning"
        );
    }

    #[test]
    fn embedding_is_high_confidence() {
        assert_eq!(
            classify("text-embedding-3-small").confidence,
            Confidence::High
        );
    }

    #[test]
    fn strong_multimodal_and_reasoning_are_medium_confidence() {
        assert_eq!(classify("qwen3-omni").confidence, Confidence::Medium);
        assert_eq!(classify("deepseek-reasoner").confidence, Confidence::Medium);
    }

    #[test]
    fn o_series_encrypted_wins_over_thinking_substring() {
        // 与 policy.rs 同款安全优先：含 thinking 的 o 系列仍判加密（不被明文 thinking 抢先）。
        assert_eq!(classify("o3-thinking").reasoning, ReasoningKind::Encrypted);
    }
}
