//! PII 类别检测：regex 候选 + 校验函数降误报，返回**非重叠** span（spec §5.2 有界类别白名单）。
//!
//! 纯检测、不改写（改写归 [`crate::transform`]）。类别集是有界白名单（基数受控、可度量），
//! 校验函数（Luhn / 身份证 mod-11 / IPv4 octet）把「形状像」收紧为「校验通过」以压低误报。

use regex::Regex;
use std::sync::OnceLock;

/// PII 类别（有界白名单）。标签均为有界 `&'static str`（用作 metric 维 / 句柄标签，绝不含原文）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PiiCategory {
    Email,
    Phone,
    BankCard,
    IdCardCn,
    Ip,
    ApiKey,
}

impl PiiCategory {
    /// 全集（默认启用；config 未限定子集时用）。**优先级序**：越靠前越具体，
    /// 重叠时先命中者胜（如 18 位号既像卡号又像身份证 → 身份证更具体）。
    pub const ALL: [PiiCategory; 6] = [
        PiiCategory::ApiKey,
        PiiCategory::Email,
        PiiCategory::IdCardCn,
        PiiCategory::BankCard,
        PiiCategory::Phone,
        PiiCategory::Ip,
    ];

    /// 小写 metric/config 维标签。
    pub fn as_str(self) -> &'static str {
        match self {
            PiiCategory::Email => "email",
            PiiCategory::Phone => "phone",
            PiiCategory::BankCard => "bank_card",
            PiiCategory::IdCardCn => "id_card_cn",
            PiiCategory::Ip => "ip",
            PiiCategory::ApiKey => "api_key",
        }
    }

    /// 大写句柄/redact 标签（`[REDACTED:EMAIL]` / `[[PII:EMAIL:1]]`）。
    pub fn label(self) -> &'static str {
        match self {
            PiiCategory::Email => "EMAIL",
            PiiCategory::Phone => "PHONE",
            PiiCategory::BankCard => "BANK_CARD",
            PiiCategory::IdCardCn => "ID_CARD",
            PiiCategory::Ip => "IP",
            PiiCategory::ApiKey => "API_KEY",
        }
    }

    /// 解析 config 串（非法 → None，由 gateway fail-fast）。
    pub fn parse(s: &str) -> Option<PiiCategory> {
        match s {
            "email" => Some(PiiCategory::Email),
            "phone" => Some(PiiCategory::Phone),
            "bank_card" => Some(PiiCategory::BankCard),
            "id_card_cn" => Some(PiiCategory::IdCardCn),
            "ip" => Some(PiiCategory::Ip),
            "api_key" => Some(PiiCategory::ApiKey),
            _ => None,
        }
    }
}

/// 文本中一处 PII 命中（字节 offset，半开区间 `[start, end)`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiiSpan {
    pub category: PiiCategory,
    pub start: usize,
    pub end: usize,
}

fn re_email() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?-u:\b)[A-Za-z0-9._%+-]{1,64}@[A-Za-z0-9.-]{1,253}\.[A-Za-z]{2,63}(?-u:\b)")
            .expect("email re")
    })
}

/// CN 手机号（`1[3-9]` + 9 位）或 E.164（`+` 国家码 + 6–14 位）。候选本身不吞左右分隔符，
/// 边界在 [`phone_boundary`] 中显式检查，避免相邻号码因 `captures_iter` 跳过第二个号码。
/// F22：补**分隔符**形态——CN `139-1234-5678`/`139 1234 5678`、E.164 `+44 20 7123 4567`；
/// 位数校验在 [`phone_valid`]（剥离分隔符后按 CN 11 位 / E.164 8–15 位严格判，降误报）。
fn re_phone() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // 只让候选内部的分组分隔符参与匹配，不能把下一个号码的数字吸进当前候选：
        // CN 为 3-4-4，E.164 为国家码后 2–5 组（每组 1–4 位）。
        Regex::new(
            r"(?P<phone>1[3-9][0-9]{9}|1[3-9][0-9][ -][0-9]{4}[ -][0-9]{4}|\+[1-9][0-9]{7,14}|\+[1-9][0-9]{0,2}(?:[ -][0-9]{1,4}){2,5})",
        )
        .expect("phone re")
    })
}

/// 候选 IPv6（宽松，严格校验在 [`ipv6_valid`] 走 std 解析）：起于 hex 的（含 `::` 中段压缩，故
/// 冒号后 hextet 用 `{0,4}` 吸收空段）、或起于 `::` 的压缩形。≥2 个冒号段排除 `10:30` 这类时间串。
fn re_ipv6() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?-u:\b)[0-9A-Fa-f]{1,4}(?::[0-9A-Fa-f]{0,4}){2,7}(?-u:\b)|::(?-u:\b)[0-9A-Fa-f:]{0,38}[0-9A-Fa-f](?-u:\b)",
        )
        .expect("ipv6 re")
    })
}

/// 候选银行卡：数字串，**含可选单 `-`/空格分隔**（如 `4242 4242 4242 4242`）。
/// 字面位数范围宽松，剥离分隔符后的位数（13–19）+ Luhn 校验在 [`bank_card_digits`]/[`luhn_valid`]。
fn re_bank_card() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?-u:\b)\d[\d -]{11,21}\d(?-u:\b)").expect("bank card re"))
}

/// 候选中国身份证：17 位数字 + 1 位校验位（数字或 X）。校验在 [`id_card_cn_valid`]。
fn re_id_card_cn() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?-u:\b)\d{17}[\dXx](?-u:\b)").expect("id card re"))
}

/// 候选 IPv4：点分四段。octet ≤255 校验在 [`ipv4_valid`]。
fn re_ipv4() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?-u:\b)(?:\d{1,3}\.){3}\d{1,3}(?-u:\b)").expect("ipv4 re"))
}

/// API-key 样式：OpenAI `sk-...` / AWS `AKIA...`（保守 denylist，宁缺勿滥）。
fn re_api_key() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?-u:\b)(?:sk-[A-Za-z0-9]{16,128}|AKIA[0-9A-Z]{16})(?-u:\b)")
            .expect("api key re")
    })
}

/// 银行卡候选剥离分隔符后的数字串；位数须落 13–19，否则非候选（返回 None）。
fn bank_card_digits(matched: &str) -> Option<String> {
    let digits: String = matched.chars().filter(char::is_ascii_digit).collect();
    (13..=19).contains(&digits.len()).then_some(digits)
}

/// Luhn 校验（银行卡降误报）：`s` 须全为 ASCII 数字。
fn luhn_valid(s: &str) -> bool {
    let mut sum = 0u32;
    let mut alt = false;
    for c in s.bytes().rev() {
        if !c.is_ascii_digit() {
            return false;
        }
        let mut d = (c - b'0') as u32;
        if alt {
            d *= 2;
            if d > 9 {
                d -= 9;
            }
        }
        sum += d;
        alt = !alt;
    }
    sum.is_multiple_of(10)
}

/// 中国身份证 mod-11 校验位（18 位）。
fn id_card_cn_valid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 18 {
        return false;
    }
    const W: [u32; 17] = [7, 9, 10, 5, 8, 4, 2, 1, 6, 3, 7, 9, 10, 5, 8, 4, 2];
    const CHECK: [u8; 11] = [
        b'1', b'0', b'X', b'9', b'8', b'7', b'6', b'5', b'4', b'3', b'2',
    ];
    let mut sum = 0u32;
    for i in 0..17 {
        if !b[i].is_ascii_digit() {
            return false;
        }
        sum += (b[i] - b'0') as u32 * W[i];
    }
    CHECK[(sum % 11) as usize] == b[17].to_ascii_uppercase()
}

/// IPv4 每段 ≤255（降误报：排除 `999.1.1.1` 这类形状像但非法的）。
fn ipv4_valid(s: &str) -> bool {
    let mut parts = 0;
    for p in s.split('.') {
        parts += 1;
        if p.is_empty() || p.len() > 3 || p.parse::<u16>().map(|n| n > 255).unwrap_or(true) {
            return false;
        }
    }
    parts == 4
}

/// IPv6 校验（F22）：交给 std 解析器严格判（压缩形 `::`、全展开等都覆盖；非法 hextet/段数→拒）。
fn ipv6_valid(s: &str) -> bool {
    s.parse::<std::net::Ipv6Addr>().is_ok()
}

/// 电话候选剥离分隔符后的位数校验（F22 降误报）：CN 段（1[3-9] 起）须恰 11 位；E.164（`+` 起）
/// 须 8–15 位。其余拒。
fn phone_valid(matched: &str) -> bool {
    let digits: String = matched.chars().filter(char::is_ascii_digit).collect();
    if matched.starts_with('+') {
        (8..=15).contains(&digits.len()) // E.164：国家码 + 号码
    } else {
        digits.len() == 11 && digits.starts_with('1') // CN 手机号恰 11 位
    }
}

/// 电话候选的 ASCII 标识符边界。不能用 look-around，也不能消费分隔符，否则相邻号码的第二个候选
/// 无法从被消费的分隔符重新开始匹配；CJK 相邻按产品约定视为合法边界。
fn phone_boundary(text: &str, start: usize, end: usize) -> bool {
    let left_ok = text[..start]
        .chars()
        .next_back()
        .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
    let right_ok = text[end..]
        .chars()
        .next()
        .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
    left_ok && right_ok
}

/// 检测 `text` 中所有启用类别的 PII，返回**非重叠** span（按 start 升序）。
/// 重叠时按 [`PiiCategory::ALL`] 优先级先命中者胜（更具体类别优先）。
pub fn detect(text: &str, categories: &[PiiCategory]) -> Vec<PiiSpan> {
    let mut spans: Vec<PiiSpan> = Vec::new();
    // 按 ALL 的优先级序逐类别收集（保证重叠时具体类别先入、占位）。
    for &cat in PiiCategory::ALL.iter() {
        if !categories.contains(&cat) {
            continue;
        }
        // 多数类别一条候选正则；Ip 两条（IPv4 点分 + IPv6 冒号，F22）。
        let res: &[&Regex] = match cat {
            PiiCategory::Email => &[re_email()],
            // Phone uses a non-consuming candidate regex plus explicit boundaries below.
            PiiCategory::Phone => &[],
            PiiCategory::BankCard => &[re_bank_card()],
            PiiCategory::IdCardCn => &[re_id_card_cn()],
            PiiCategory::Ip => &[re_ipv4(), re_ipv6()],
            PiiCategory::ApiKey => &[re_api_key()],
        };
        if cat == PiiCategory::Phone {
            for caps in re_phone().captures_iter(text) {
                let Some(m) = caps.name("phone") else {
                    continue;
                };
                if phone_boundary(text, m.start(), m.end()) && phone_valid(m.as_str()) {
                    spans.push(PiiSpan {
                        category: cat,
                        start: m.start(),
                        end: m.end(),
                    });
                }
            }
            continue;
        }
        for re in res {
            for m in re.find_iter(text) {
                let matched = m.as_str();
                let ok = match cat {
                    // 剥离分隔符后位数须 13–19 且 Luhn 通过（支持 `4242 4242 4242 4242` 等格式）。
                    PiiCategory::BankCard => {
                        bank_card_digits(matched).is_some_and(|d| luhn_valid(&d))
                    }
                    PiiCategory::IdCardCn => id_card_cn_valid(matched),
                    // IPv4 点分校验 octet；IPv6（含 `:`）走 std 解析（F22）。
                    PiiCategory::Ip => {
                        if matched.contains(':') {
                            ipv6_valid(matched)
                        } else {
                            ipv4_valid(matched)
                        }
                    }
                    PiiCategory::Phone => phone_valid(matched),
                    _ => true,
                };
                if ok {
                    spans.push(PiiSpan {
                        category: cat,
                        start: m.start(),
                        end: m.end(),
                    });
                }
            }
        }
    }
    // 去重叠：按 start 升序、同 start 长者优先；贪心保留与已接受不重叠的。
    spans.sort_by(|a, b| a.start.cmp(&b.start).then(b.end.cmp(&a.end)));
    let mut out: Vec<PiiSpan> = Vec::with_capacity(spans.len());
    let mut last_end = 0usize;
    for sp in spans {
        if out.is_empty() || sp.start >= last_end {
            last_end = sp.end;
            out.push(sp);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cats() -> Vec<PiiCategory> {
        PiiCategory::ALL.to_vec()
    }

    fn detect_one(text: &str) -> Option<PiiSpan> {
        let v = detect(text, &cats());
        v.into_iter().next()
    }

    #[test]
    fn email_detected() {
        let sp = detect_one("ping john.doe@acme.co please").unwrap();
        assert_eq!(sp.category, PiiCategory::Email);
        assert_eq!(
            &"ping john.doe@acme.co please"[sp.start..sp.end],
            "john.doe@acme.co"
        );
    }

    #[test]
    fn cn_phone_detected_e164_too() {
        assert_eq!(
            detect_one("call 13912345678 now").unwrap().category,
            PiiCategory::Phone
        );
        assert_eq!(
            detect_one("dial +442071234567").unwrap().category,
            PiiCategory::Phone
        );
    }

    #[test]
    fn phone_rejects_non_mobile_prefix() {
        // 12... 不是合法 CN 手机号前缀（1[3-9]）；非 E.164 → 不命中 phone。
        assert!(
            detect("num 12012345678", &cats())
                .iter()
                .all(|s| s.category != PiiCategory::Phone)
        );
    }

    #[test]
    fn bank_card_luhn_gate() {
        // 4242424242424242 是经典 Luhn-valid 测试卡号。
        assert_eq!(
            detect_one("card 4242424242424242").unwrap().category,
            PiiCategory::BankCard
        );
        // 改一位破坏 Luhn → 不命中卡号（可能命中别的，但不该是 BankCard）。
        assert!(
            detect("card 4242424242424243", &cats())
                .iter()
                .all(|s| s.category != PiiCategory::BankCard)
        );
    }

    #[test]
    fn bank_card_with_separators() {
        // codex P2：空格/连字符分隔的卡号也须命中（剥离后 Luhn 校验）。
        for s in ["pay 4242 4242 4242 4242", "pay 4242-4242-4242-4242"] {
            let sp = detect_one(s).expect("分隔卡号应命中");
            assert_eq!(sp.category, PiiCategory::BankCard);
            // span 覆盖整个含分隔符的卡号串。
            assert!(s[sp.start..sp.end].contains(' ') || s[sp.start..sp.end].contains('-'));
        }
        // 分隔但 Luhn 失败 → 不命中卡号。
        assert!(
            detect("pay 4242 4242 4242 4243", &cats())
                .iter()
                .all(|s| s.category != PiiCategory::BankCard)
        );
    }

    #[test]
    fn id_card_cn_checksum_gate() {
        // 构造一个校验位正确的 18 位身份证（11010519491231002X 为公开示例，校验位 X）。
        let valid = "11010519491231002X";
        assert_eq!(detect_one(valid).unwrap().category, PiiCategory::IdCardCn);
        // 错校验位 → 不命中身份证。
        assert!(
            detect("110105194912310021", &cats())
                .iter()
                .all(|s| s.category != PiiCategory::IdCardCn)
        );
    }

    #[test]
    fn ipv4_octet_gate() {
        assert_eq!(
            detect_one("from 192.168.1.100 ok").unwrap().category,
            PiiCategory::Ip
        );
        // 999 超 255 → 非法 IP，不命中。
        assert!(
            detect("from 999.1.1.1", &cats())
                .iter()
                .all(|s| s.category != PiiCategory::Ip)
        );
    }

    #[test]
    fn ipv6_detected_and_validated() {
        // F22：完整与压缩形 IPv6 都命中。
        for s in [
            "host 2001:db8:85a3:0:0:8a2e:370:7334 up",
            "host 2001:db8::8a2e:370:7334 up",
            "loopback ::1 ping",
        ] {
            let v = detect(s, &cats());
            assert!(
                v.iter().any(|sp| sp.category == PiiCategory::Ip),
                "应命中 IPv6: {s}"
            );
        }
        // 非 IPv6 的 hex 串（仅 2 段、无 `::`）→ std 解析拒，不命中。
        assert!(
            detect("ref cafe:babe done", &cats())
                .iter()
                .all(|s| s.category != PiiCategory::Ip)
        );
    }

    #[test]
    fn phone_with_separators_detected() {
        // F22：分隔符形态——CN 与 E.164。
        for s in [
            "call 139-1234-5678 now",
            "cn 139 1234 5678",
            "intl +44 20 7123 4567",
        ] {
            let v = detect(s, &cats());
            assert!(
                v.iter().any(|sp| sp.category == PiiCategory::Phone),
                "应命中分隔电话: {s}"
            );
        }
        // 剥离后位数不对（CN 须恰 11 位）→ 不命中。
        assert!(
            detect("seq 139-1234-567", &cats())
                .iter()
                .all(|s| s.category != PiiCategory::Phone)
        );
    }

    #[test]
    fn adjacent_phone_numbers_are_all_detected() {
        let text = "13912345678,13812345678 13712345678";
        let spans = detect(text, &[PiiCategory::Phone]);
        assert_eq!(spans.len(), 3, "相邻手机号不应因分隔符被跳过: {spans:?}");
        assert_eq!(
            spans
                .iter()
                .map(|span| &text[span.start..span.end])
                .collect::<Vec<_>>(),
            vec!["13912345678", "13812345678", "13712345678"]
        );
    }

    #[test]
    fn api_key_styles() {
        assert_eq!(
            detect_one("key sk-abcdefghij0123456789").unwrap().category,
            PiiCategory::ApiKey
        );
        assert_eq!(
            detect_one("aws AKIAIOSFODNN7EXAMPLE").unwrap().category,
            PiiCategory::ApiKey
        );
    }

    #[test]
    fn category_subset_only_detects_enabled() {
        // 只启用 email：手机号不该被检测。
        let only_email = vec![PiiCategory::Email];
        let v = detect("mail a@b.co phone 13912345678", &only_email);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].category, PiiCategory::Email);
    }

    #[test]
    fn false_positive_baseline_clean_text() {
        // 版本号、UUID、纯计数数字、时间——不应被任何类别误脱敏。
        let clean =
            "version v1.2.3, id 550e8400-e29b-41d4-a716-446655440000, count 1234567890, at 10:30";
        let v = detect(clean, &cats());
        assert!(v.is_empty(), "clean 文本不应误命中：{v:?}");
    }

    #[test]
    fn non_overlapping_spans_sorted() {
        let v = detect("a@b.co and 192.168.0.1", &cats());
        assert_eq!(v.len(), 2);
        assert!(v[0].start < v[1].start);
        // 无重叠
        assert!(v[0].end <= v[1].start);
    }

    #[test]
    fn pii_adjacent_to_cjk_is_detected() {
        for (text, category) in [
            ("我的邮箱是a@b.co请联系", PiiCategory::Email),
            ("手机号是13912345678请联系", PiiCategory::Phone),
            ("身份证是11010519491231002X请核对", PiiCategory::IdCardCn),
            ("银行卡是4242424242424242请核对", PiiCategory::BankCard),
            ("地址是192.168.1.100请勿外传", PiiCategory::Ip),
            ("密钥是sk-abcdefghij0123456789请勿外传", PiiCategory::ApiKey),
        ] {
            assert!(
                detect(text, &[category])
                    .iter()
                    .any(|span| span.category == category),
                "CJK 相邻的 {category:?} 应命中: {text}"
            );
        }
    }

    #[test]
    fn e164_rejects_ascii_identifier_prefix() {
        assert!(
            detect("abc+8613912345678", &[PiiCategory::Phone]).is_empty(),
            "E.164 不应从 ASCII 标识符中间提取"
        );
        assert!(
            detect("国际号码是+8613912345678请联系", &[PiiCategory::Phone])
                .iter()
                .any(|span| span.category == PiiCategory::Phone),
            "E.164 仍应支持 CJK 相邻文本"
        );
    }
}
