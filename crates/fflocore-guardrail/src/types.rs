//! guardrail 裁决 + per-request 上下文。

use std::collections::HashMap;

/// 单个 guardrail 单元在一次 inspect 上的裁决。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardrailVerdict {
    /// 未命中，内容未变。
    Pass,
    /// 已就地改写（redact / surrogate）。
    Transformed,
    /// 命中拦截（越狱 / 策略硬拒）→ 调用方转 4xx。
    Blocked { reason: &'static str },
}

/// per-request 上下文，贯穿 pre→post。可逆 PII 的还原表 + 命中统计。
/// 请求结束即 drop（明文不持久化）。stateless 单元不写它。
#[derive(Debug, Default)]
pub struct GuardrailContext {
    /// 短句柄 → 原始明文（可逆 PII；④.1 填充）。
    pub restore: HashMap<String, String>,
    /// 命中记录（可观测；按单元 key 聚合）。
    pub hits: Vec<GuardrailHit>,
    /// 可逆句柄递增序号（私有；保证一次请求内句柄全局唯一）。
    seq: usize,
}

impl GuardrailContext {
    /// 为一段 PII 原文发一个可逆句柄 `[[PII:<label>:<n>]]`，登记到还原表，返回句柄。
    /// 句柄须**模型友好、带类型+序号**（spec §5.3）：模型逐字回显后 post `restore` 才能还原。
    pub fn issue_handle(&mut self, label: &str, original: &str) -> String {
        self.seq += 1;
        let handle = format!("[[PII:{label}:{}]]", self.seq);
        self.restore.insert(handle.clone(), original.to_string());
        handle
    }
}

/// 一次命中（用于 metrics/审计；均为有界 &'static str 标签，绝不含原文）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardrailHit {
    pub guardrail: &'static str,
    pub category: &'static str,
    pub action: &'static str,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_default_is_empty() {
        let ctx = GuardrailContext::default();
        assert!(ctx.restore.is_empty());
        assert!(ctx.hits.is_empty());
    }

    #[test]
    fn verdict_equality() {
        assert_eq!(GuardrailVerdict::Pass, GuardrailVerdict::Pass);
        assert_ne!(
            GuardrailVerdict::Pass,
            GuardrailVerdict::Blocked { reason: "x" }
        );
    }
}
