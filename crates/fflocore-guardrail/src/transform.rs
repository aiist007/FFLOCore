//! per-mode PII 改写：在 [`crate::detect`] 给出的 span 上就地替换（spec §5.2/§5.3）。
//!
//! 两条入口：
//! - [`apply_irreversible`]：redact / mask / hash —— 主力、可靠、不写 ctx（不可还原）。
//! - [`apply_reversible`]：surrogate 短句柄 + `ctx.restore` 登记 —— opt-in best-effort（逐字回显前提，D6）。
//!
//! 两者都**按 start 降序**替换 span，避免前面替换改变后面 span 的字节 offset。

use crate::detect::{PiiCategory, PiiSpan};
use crate::types::GuardrailContext;
use sha2::{Digest, Sha256};

/// hash 模式的伪名化盐。**注**：对 email/phone 等低熵 PII，hash 本质是**伪名化**（同值映射稳定），
/// 非强匿名（值空间可枚举、即便加盐也可暴力反查）——pilot 取「不可逆 + 稳定关联」语义，强匿名留 GA。
// 2026-08 项目改名 Pantheon→FFLOCore 时刻意保留旧盐值：换盐会令同一 PII 在改名前后
// 假名断链（历史留存/导出里的 pii:xxxx 无法与新流量对上）。改盐属 v2 轮换语义，须另行决策。
const PII_HASH_SALT: &[u8] = b"pantheon-guardrail-pii-v1";

/// 不可逆改写（redact/mask/hash）。`Reversible`/`Off` 在此为 no-op（调用方应分派到 [`apply_reversible`]）。
/// 返回是否有改写。
pub fn apply_irreversible(
    text: &mut String,
    spans: &[PiiSpan],
    mode: crate::policy::PiiMode,
) -> bool {
    use crate::policy::PiiMode;
    // Off/Reversible 在此为 no-op（调用方应分派到 apply_reversible）——早返，不进重建。
    if matches!(mode, PiiMode::Off | PiiMode::Reversible) {
        return false;
    }
    rebuild_with(text, spans, |sp, original| match mode {
        PiiMode::Redact => redact_token(sp.category),
        PiiMode::Mask => mask_value(sp.category, original),
        PiiMode::Hash => hash_token(sp.category, original),
        // 上面已早返，此二分支不可达；保守兜底=保持原文（绝不 panic）。
        PiiMode::Off | PiiMode::Reversible => original.to_string(),
    })
}

/// 可逆改写：每个 span 换成短句柄 `[[PII:CAT:n]]`，原文登记到 `ctx.restore`。返回是否有改写。
pub fn apply_reversible(text: &mut String, spans: &[PiiSpan], ctx: &mut GuardrailContext) -> bool {
    rebuild_with(text, spans, |sp, original| {
        ctx.issue_handle(sp.category.label(), original)
    })
}

/// 单次遍历（O(n)）按 span 重建替换后的文本——替代逐 span `replace_range` 的 **O(n²)**（每次 `replace_range`
/// 搬运插入点之后的整段尾部；大文本 × 高密度 span 会在**无 await 点**的 `chain::pre` 里独占 worker 线程数十秒
/// = 认证租户可触发的 CPU 拒服，见审计）。span 由 [`crate::detect`] 保证不重叠、在界内；本函数按 start **升序**
/// 消费、对每个 span 用 `repl` 产出替换串。`apply_reversible` 借此升序登记句柄——编号顺序较旧降序实现有变，但
/// **不影响还原正确性**（restore 表按 handle 键查，非按编号）。无 span / 全越界跳过 → `text` 原样、返回 false。
fn rebuild_with<F>(text: &mut String, spans: &[PiiSpan], mut repl: F) -> bool
where
    F: FnMut(&PiiSpan, &str) -> String,
{
    if spans.is_empty() {
        return false;
    }
    let mut order: Vec<&PiiSpan> = spans.iter().collect();
    order.sort_by_key(|s| s.start);
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut changed = false;
    for sp in order {
        // 防御：跳过与已消费区间重叠 / 越界 / 逆序的 span（detect 应已保证不发生；此处绝不 panic、绝不错位）。
        if sp.start < cursor || sp.end > text.len() || sp.start > sp.end {
            continue;
        }
        out.push_str(&text[cursor..sp.start]);
        let replacement = repl(sp, &text[sp.start..sp.end]);
        out.push_str(&replacement);
        cursor = sp.end;
        changed = true;
    }
    if !changed {
        return false;
    }
    out.push_str(&text[cursor..]);
    *text = out;
    true
}

fn redact_token(cat: PiiCategory) -> String {
    format!("[REDACTED:{}]", cat.label())
}

fn hash_token(cat: PiiCategory, value: &str) -> String {
    let mut h = Sha256::new();
    h.update(PII_HASH_SALT);
    h.update(value.as_bytes());
    let digest = h.finalize();
    let hex: String = digest.iter().take(5).map(|b| format!("{b:02x}")).collect(); // 10 hex
    format!("[HASH:{}:{hex}]", cat.label())
}

/// 保形 mask（不可逆）：email→`j***@a***.com`；其余按类别保留尾部少量明文。
///
/// F40（审计）：**api_key 与 IP 不露任何明文尾**——api_key 尾 4 即足以辅助定位/碰撞密钥、IP 末段
/// 即暴露具体主机，对这两类「露尾」是泄密。api_key 在 mask 下退化为 redact-only 标签；IP 全段遮蔽。
fn mask_value(cat: PiiCategory, value: &str) -> String {
    match cat {
        PiiCategory::Email => mask_email(value),
        PiiCategory::Ip => mask_ip(value),
        // F40：api_key 露尾=泄密 → mask 下转 redact-only（不保形、不露任何字符）。
        PiiCategory::ApiKey => redact_token(cat),
        // 卡号/手机/身份证：掩前露尾 4（长度 ≤4 则全掩）。
        _ => mask_keep_last(value, 4),
    }
}

fn mask_email(value: &str) -> String {
    match value.split_once('@') {
        Some((local, domain)) => {
            let masked_domain = match domain.rsplit_once('.') {
                Some((name, tld)) => format!("{}.{tld}", mask_keep_first(name)),
                None => mask_keep_first(domain),
            };
            format!("{}@{masked_domain}", mask_keep_first(local))
        }
        None => mask_keep_first(value),
    }
}

/// IP 全段遮蔽（F40：露末段即暴露具体主机）。保形提示是 v4 还是 v6（含 `:`），但不露任何字节。
fn mask_ip(value: &str) -> String {
    if value.contains(':') {
        "****:****".to_string() // IPv6
    } else {
        "***.***.***.***".to_string() // IPv4
    }
}

fn mask_keep_first(s: &str) -> String {
    match s.chars().next() {
        Some(c) => format!("{c}***"),
        None => "***".to_string(),
    }
}

/// 保留末 `keep` 个字符，其余按字符数填 `*`。
fn mask_keep_last(s: &str, keep: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= keep {
        return "*".repeat(chars.len().max(1));
    }
    let stars: String = "*".repeat(chars.len() - keep);
    let tail: String = chars[chars.len() - keep..].iter().collect();
    format!("{stars}{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detect::detect;
    use crate::policy::PiiMode;

    fn spans(text: &str) -> Vec<PiiSpan> {
        detect(text, &PiiCategory::ALL)
    }

    #[test]
    fn redact_replaces_with_token() {
        let mut t = "mail a@b.co now".to_string();
        let s = spans(&t);
        assert!(apply_irreversible(&mut t, &s, PiiMode::Redact));
        assert_eq!(t, "mail [REDACTED:EMAIL] now");
    }

    /// O(n) 单遍重建回归（防 `replace_range` 的 O(n²) CPU DoS）：多个**不相邻** PII → 全部按位置正确
    /// 替换、边界不错位（升序游标一次重建，非逐 span 就地替换）。span 传入顺序无关（内部 sort）。
    #[test]
    fn redact_multiple_spans_all_replaced() {
        let mut t = "x a@b.co y c@d.co z e@f.co w".to_string();
        let s = spans(&t);
        assert_eq!(s.len(), 3, "三个 email: {s:?}");
        assert!(apply_irreversible(&mut t, &s, PiiMode::Redact));
        assert_eq!(
            t,
            "x [REDACTED:EMAIL] y [REDACTED:EMAIL] z [REDACTED:EMAIL] w"
        );
    }

    /// 可逆升序编号回归：多 PII 按**文本位置升序**分配句柄（旧降序实现是反的）——编号顺序变化不影响
    /// 还原正确性（restore 表按 handle 键查）。
    #[test]
    fn reversible_handles_ascending_by_position() {
        let mut t = "x a@b.co y c@d.co z".to_string();
        let s = spans(&t);
        let mut ctx = GuardrailContext::default();
        assert!(apply_reversible(&mut t, &s, &mut ctx));
        assert_eq!(t, "x [[PII:EMAIL:1]] y [[PII:EMAIL:2]] z");
    }

    #[test]
    fn mask_email_format_preserving() {
        let mut t = "john@acme.com".to_string();
        let s = spans(&t);
        apply_irreversible(&mut t, &s, PiiMode::Mask);
        assert_eq!(t, "j***@a***.com");
    }

    #[test]
    fn mask_card_keeps_last4() {
        let mut t = "4242424242424242".to_string();
        let s = spans(&t);
        apply_irreversible(&mut t, &s, PiiMode::Mask);
        assert_eq!(t, "************4242");
    }

    /// F40：api_key 在 mask 下转 redact-only（绝不露尾——尾字符即足以辅助碰撞/定位密钥）。
    #[test]
    fn mask_api_key_is_redact_only() {
        let mut t = "key sk-abcdefghij0123456789 end".to_string();
        let s = spans(&t);
        apply_irreversible(&mut t, &s, PiiMode::Mask);
        assert_eq!(t, "key [REDACTED:API_KEY] end");
        assert!(!t.contains("6789"), "不得露任何密钥尾字符");
    }

    /// F40：IP 全段遮蔽（露末段即暴露具体主机）；保形提示 v4/v6 但不露字节。
    #[test]
    fn mask_ip_hides_all_octets() {
        let mut t = "from 192.168.1.100 ok".to_string();
        let s = spans(&t);
        apply_irreversible(&mut t, &s, PiiMode::Mask);
        assert_eq!(t, "from ***.***.***.*** ok");
        assert!(!t.contains("100"), "不得露 IP 末段");

        let mut t6 = "host 2001:db8::1 up".to_string();
        let s6 = spans(&t6);
        apply_irreversible(&mut t6, &s6, PiiMode::Mask);
        assert_eq!(t6, "host ****:**** up");
    }

    #[test]
    fn hash_is_stable_and_irreversible() {
        let a = hash_token(PiiCategory::Email, "x@y.co");
        let b = hash_token(PiiCategory::Email, "x@y.co");
        assert_eq!(a, b, "同值 hash 稳定");
        assert!(a.starts_with("[HASH:EMAIL:"));
        assert_ne!(hash_token(PiiCategory::Email, "z@y.co"), a, "异值异 hash");
    }

    #[test]
    fn reversible_roundtrip_via_ctx() {
        let mut ctx = GuardrailContext::default();
        let mut t = "mail a@b.co and c@d.co".to_string();
        let s = spans(&t);
        assert!(apply_reversible(&mut t, &s, &mut ctx));
        // 两个 email → 两个句柄，原文留 restore。
        assert_eq!(ctx.restore.len(), 2);
        assert!(t.contains("[[PII:EMAIL:1]]"));
        assert!(t.contains("[[PII:EMAIL:2]]"));
        // 模拟「模型逐字回显句柄」→ 还原应得回原文。
        for (h, orig) in &ctx.restore {
            t = t.replace(h, orig);
        }
        assert_eq!(t, "mail a@b.co and c@d.co");
    }

    #[test]
    fn multi_span_offsets_stable() {
        // 多 span 倒序替换不串位。
        let mut t = "a@b.co x 192.168.0.1".to_string();
        let s = spans(&t);
        assert_eq!(s.len(), 2);
        apply_irreversible(&mut t, &s, PiiMode::Redact);
        assert_eq!(t, "[REDACTED:EMAIL] x [REDACTED:IP]");
    }
}
