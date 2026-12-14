//! 流式可逆 PII 还原（boundary-buffer）——[`crate::chain::GuardrailChain::restore`]（非流式全文还原）的流式对偶。
//!
//! surrogate 句柄 `[[PII:CAT:n]]` 可能被 SSE 分块切断（chunk1 尾 `[[PII:EM` + chunk2 头 `AIL:1]]`），
//! naive 逐块替换会漏。本模块对每条内容通道（text / reasoning 各一份）维护**边界缓冲**：每次喂入先替换
//! 完整句柄，再把「尾部可能是半个句柄」的字节扣留待下块补全，流尾 `flush` 排空剩余。
//!
//! 未命中句柄（模型未逐字回显 / 句柄不在还原表）→ **不再裸吐**：还原后仍残留的完整 surrogate
//! `[[PII:CAT:n]]` 是内部令牌（暴露格式+类别+存在性），流尾/流中检测到即降级为标准脱敏标记
//! `[REDACTED:CAT]` 并计数 `fflocore_guardrail_handle_leak_total`（§4 P2：「句柄回显失效无检测」升格为
//! 检测+降级）。原文 PII 始终安全（在 restore 表、从不回显）；此降级只清掉泄漏的占位令牌、对齐非流式 redact 形态。

use std::collections::HashMap;

use crate::detect::{PiiCategory, detect};
use crate::policy::PiiMode;
use crate::transform::apply_irreversible;

/// 流式不可逆 PII 出栈 redact（boundary-buffer）——非流式 `PiiGuardrail::inspect_response`（全文 redact）的
/// 流式对偶（pilot 前复审 F1）。`redact/mask/hash` 模式下，模型回吐/编造的 PII 在**非流式会被擦、流式此前直接
/// 透传**——本类补齐流式不可逆出栈 redact，消除该不对称。
///
/// PII（email/手机/卡号/…）可能被 SSE 分块切断，naive 逐块 redact 会漏检跨块命中、或把「正在生长」的 PII
/// 提前发出。本类对每条内容通道（text / reasoning 各一份）维护边界缓冲：**扣留尾部 [`REDACT_HOLD`] 字节**
/// （上界 > 任何受限类别 PII 的实际最大长度），仅对「已settle」的前缀检测 + 不可逆 redact 后发出；流尾 `flush`
/// 排空剩余。
///
/// **安全不变量**：发出的文本经 `detect`+`apply_irreversible` 处理 → **不含任何可检出的完整 PII**；扣留 HOLD
/// 字节保证任一「正在生长」的 PII 在补全前始终留在缓冲里（受限类别均 < HOLD）。代价：边界处可能**过度 redact**
/// （安全方向）；超 HOLD 长且跨块切分的 PII 可能部分漏脱（受限类别不现实，与 `ModeratedStream` 同款文档化限制）。
///
/// **范围**：text / reasoning 两通道走边界缓冲（[`Self::feed_text`]/[`Self::feed_reasoning`]）；
/// **流式 tool-call 参数 redact 见 [`Self::redact_tool_arguments`]**——跨块 JSON 分片由 ingress
/// `RedactStream` 累计到流尾成完整 JSON 串后一次性 redact（只擦字符串叶子、不破坏 JSON），与非流式
/// `walk::for_each_response_text` 走 `ToolCall.arguments` 语义对齐。三通道齐备后流式与非流式出栈 redact 对称。
pub struct StreamRedactor {
    categories: Vec<PiiCategory>,
    mode: PiiMode,
    carry_text: String,
    carry_reasoning: String,
}

/// 边界缓冲扣留字节数：须 > 任何受限类别 PII 的实际最大字节长（email/卡号/身份证/IP/手机/api-key 均远 < 此值）。
/// 与 `ingress::MOD_SCAN_OVERLAP` 同量级、同款「超长 pattern 跨块漏检」文档化取舍。
const REDACT_HOLD: usize = 256;

impl StreamRedactor {
    /// 从生效策略的类别集 + 不可逆模式构造。`mode` 应为 `Redact|Mask|Hash`（`Off|Reversible` 下
    /// `apply_irreversible` 为 no-op、退化为恒等透传——调用方应仅在不可逆模式下套此 tap）。
    pub fn new(mode: PiiMode, categories: Vec<PiiCategory>) -> Self {
        Self {
            categories,
            mode,
            carry_text: String::new(),
            carry_reasoning: String::new(),
        }
    }

    /// 喂入正文增量，返回此刻可安全转发的（已 redact 的）正文；尾部可能半个 PII 的字节扣留待下块。
    pub fn feed_text(&mut self, incoming: &str) -> String {
        Self::feed(&self.categories, self.mode, &mut self.carry_text, incoming)
    }

    /// 喂入 reasoning 增量。
    pub fn feed_reasoning(&mut self, incoming: &str) -> String {
        Self::feed(
            &self.categories,
            self.mode,
            &mut self.carry_reasoning,
            incoming,
        )
    }

    /// 流尾排空正文缓冲：对残留全文 redact 后吐出。
    pub fn flush_text(&mut self) -> String {
        Self::flush(&self.categories, self.mode, &mut self.carry_text)
    }

    /// 流尾排空 reasoning 缓冲。
    pub fn flush_reasoning(&mut self) -> String {
        Self::flush(&self.categories, self.mode, &mut self.carry_reasoning)
    }

    /// 对一条**完整**的 tool-call 参数 JSON 串做不可逆 redact（无状态、单次调用）——流式 tool-call 参数
    /// 出栈 redact（pilot 前复审 F1 留的 defer）。调用方（ingress `RedactStream`）须先把跨块 `IrDelta::ToolCall`
    /// 分片按 index 累计成完整 `arguments` 串再调本方法（按片 flat-redact 会破坏 JSON）。
    ///
    /// 语义对齐非流式 `walk::for_each_response_text` 走 `ToolCall.arguments`：**只擦 JSON 字符串叶子**——
    /// 数字型 PII（作 JSON number）不被擦坏 JSON，字符串值型 PII 被 redact；`redact/mask/hash` 三模式替换 token
    /// 均 JSON-safe（无引号/反斜杠）。解析失败（截断/畸形 JSON）→ flat-redact 兜底（best-effort 防 PII 漏；
    /// 已畸形再破坏无所谓），保证任何路径都不漏发原始 PII。`Off|Reversible` 模式下 `apply_irreversible` 为 no-op、
    /// 恒等返回（调用方仅在不可逆模式套 tap）。
    pub fn redact_tool_arguments(&self, raw: &str) -> String {
        match serde_json::from_str::<serde_json::Value>(raw) {
            Ok(mut v) => {
                crate::walk::for_each_json_string(&mut v, &mut |s| {
                    let spans = detect(s, &self.categories);
                    apply_irreversible(s, &spans, self.mode);
                });
                // 重序列化失败极不可能（刚从合法 Value 来）→ 回退原串（不漏发：原串本就是模型已发参数）。
                serde_json::to_string(&v).unwrap_or_else(|_| raw.to_string())
            }
            Err(_) => {
                let mut s = raw.to_string();
                let spans = detect(&s, &self.categories);
                apply_irreversible(&mut s, &spans, self.mode);
                s
            }
        }
    }

    /// 核心：append → 定 settle 边界（扣留尾部 HOLD、且不切穿任何检出 span）→ 对前缀 redact 后发出。
    fn feed(cats: &[PiiCategory], mode: PiiMode, carry: &mut String, incoming: &str) -> String {
        carry.push_str(incoming);
        if carry.len() <= REDACT_HOLD {
            return String::new(); // 不足 HOLD：全扣留（PII 可能仍在生长）
        }
        // settle 边界回退到 char 边界（多字节 UTF-8 安全）。
        let mut emit_to = carry.len() - REDACT_HOLD;
        while emit_to > 0 && !carry.is_char_boundary(emit_to) {
            emit_to -= 1;
        }
        // 不切穿任何检出 span：跨越 emit_to 的 span（start<emit_to<end）→ 把 emit_to 拉回 span.start
        // （span 不重叠、按 start 升序，故至多一个含 emit_to；拉回后更早的 span 必整体在前缀内）。
        for sp in detect(carry, cats) {
            if sp.start < emit_to && sp.end > emit_to {
                emit_to = sp.start;
            }
        }
        if emit_to == 0 {
            return String::new();
        }
        // 对前缀重新检测（前缀内无被切穿 span）+ 不可逆 redact 后发出；尾部留作下块上下文。
        let mut prefix = carry[..emit_to].to_string();
        let spans = detect(&prefix, cats);
        apply_irreversible(&mut prefix, &spans, mode);
        carry.drain(..emit_to);
        prefix
    }

    fn flush(cats: &[PiiCategory], mode: PiiMode, carry: &mut String) -> String {
        let mut out = std::mem::take(carry);
        let spans = detect(&out, cats);
        apply_irreversible(&mut out, &spans, mode);
        out
    }
}

/// 流式可逆还原器：从一次请求的 `ctx.restore`（句柄→原文）构造，对流式响应分通道还原。
/// text / reasoning / tool-call 参数各持独立边界缓冲（互不串扰）。一次请求一个实例、随流 drop。
pub struct StreamRestorer {
    /// `(句柄, 原文)` 对。句柄互不为子串（`[[PII:CAT:n]]` 的 `]]` 终止符 + 序号防前缀全匹配碰撞），
    /// 故替换顺序无关。
    pairs: Vec<(String, String)>,
    /// 任一句柄可能的最长「半句柄」字节数 = 最长句柄长 − 1（扣留上界，防无界缓冲）。
    max_partial: usize,
    /// 正文通道边界缓冲。
    carry_text: String,
    /// reasoning 通道边界缓冲。
    carry_reasoning: String,
    /// tool-call 参数边界缓冲，按 tool-call index 隔离，避免跨调用串接句柄。
    carry_tool_arguments: HashMap<u32, String>,
}

impl StreamRestorer {
    /// 从还原表构造。空表也可构造（feed 即恒等），但调用方通常仅在非空时套 tap。
    pub fn new(restore: &HashMap<String, String>) -> Self {
        let pairs: Vec<(String, String)> = restore
            .iter()
            .map(|(h, o)| (h.clone(), o.clone()))
            .collect();
        let max_partial = pairs
            .iter()
            .map(|(h, _)| h.len())
            .max()
            .unwrap_or(0)
            .saturating_sub(1);
        Self {
            pairs,
            max_partial,
            carry_text: String::new(),
            carry_reasoning: String::new(),
            carry_tool_arguments: HashMap::new(),
        }
    }

    /// 喂入正文增量，返回此刻可安全转发的正文（完整句柄已还原、尾部半句柄扣留）。
    pub fn feed_text(&mut self, incoming: &str) -> String {
        Self::feed(
            &self.pairs,
            self.max_partial,
            &mut self.carry_text,
            incoming,
        )
    }

    /// 喂入 reasoning 增量。
    pub fn feed_reasoning(&mut self, incoming: &str) -> String {
        Self::feed(
            &self.pairs,
            self.max_partial,
            &mut self.carry_reasoning,
            incoming,
        )
    }

    /// 流尾排空正文缓冲：还原残留完整句柄，剩余半句柄按 D6 原样吐。
    pub fn flush_text(&mut self) -> String {
        Self::flush(&self.pairs, &mut self.carry_text)
    }

    /// 流尾排空 reasoning 缓冲。
    pub fn flush_reasoning(&mut self) -> String {
        Self::flush(&self.pairs, &mut self.carry_reasoning)
    }

    /// 对一条**完整**的 tool-call 参数 JSON 串做可逆还原。合法 JSON 只改写字符串叶子，保持 JSON
    /// 结构；解析失败时平面替换并清理未知 surrogate（原串已经畸形，优先保证不把内部句柄泄漏给客户端）。
    pub fn restore_tool_arguments(&self, raw: &str) -> String {
        match serde_json::from_str::<serde_json::Value>(raw) {
            Ok(mut value) => {
                crate::walk::for_each_json_string(&mut value, &mut |s| {
                    Self::replace_complete(&self.pairs, s);
                    Self::scrub_leaked_handles(s);
                });
                serde_json::to_string(&value).unwrap_or_else(|_| raw.to_string())
            }
            Err(_) => {
                let mut value = raw.to_string();
                Self::replace_complete(&self.pairs, &mut value);
                Self::scrub_leaked_handles(&mut value);
                value
            }
        }
    }

    /// 喂入一个 tool-call 参数增量，返回当前可安全发出的前缀；尾部可能半个句柄的字节按 index
    /// 扣留待后续增量。参数 JSON 以原始片段透传，因此只做句柄级替换，不在单个片段上重新序列化 JSON。
    pub fn feed_tool_arguments(&mut self, index: u32, incoming: &str) -> String {
        let mut carry = self.carry_tool_arguments.remove(&index).unwrap_or_default();
        carry.push_str(incoming);
        Self::replace_complete(&self.pairs, &mut carry);
        let hold = Self::partial_suffix_len(&self.pairs, self.max_partial, &carry)
            .max(Self::trailing_unterminated_open(&carry));
        let cut = carry.len() - hold;
        let mut emit = carry[..cut].to_string();
        carry.drain(..cut);
        self.carry_tool_arguments.insert(index, carry);
        Self::scrub_leaked_handles(&mut emit);
        emit
    }

    /// 流尾排空一个 tool-call 参数 index 的剩余片段。调用方应在该 index 不再有增量时调用。
    pub fn flush_tool_arguments(&mut self, index: u32) -> String {
        let mut out = self.carry_tool_arguments.remove(&index).unwrap_or_default();
        Self::replace_complete(&self.pairs, &mut out);
        Self::scrub_leaked_handles(&mut out);
        out
    }

    /// 核心：append → 替换完整句柄 → 扣留尾部可能的半句柄 → 切分返回可发部分。
    fn feed(
        pairs: &[(String, String)],
        max_partial: usize,
        carry: &mut String,
        incoming: &str,
    ) -> String {
        carry.push_str(incoming);
        Self::replace_complete(pairs, carry);
        // 扣留两类尾部：①已登记句柄前缀（半句柄待补全还原）；②**任意**未闭合 `[[PII:` 段（泄漏句柄可能在
        // 已登记前缀**之后**的任意字节被切断，partial_suffix_len 只覆盖①——codex 复核 #1）。取二者较大。
        let hold = Self::partial_suffix_len(pairs, max_partial, carry)
            .max(Self::trailing_unterminated_open(carry));
        let cut = carry.len() - hold;
        // cut 必在 char 边界：扣留段或起于句柄前缀（纯 ASCII），或起于 `[[PII:` open（ASCII `[`）→ `cut`
        // 落在 ASCII 字节起点，`carry[..cut]` 切在 char 边界（永不 panic）。
        let mut emit = carry[..cut].to_string();
        carry.drain(..cut);
        // 还原后**残留的完整句柄**（不在 restore 表 → replace_complete 没动）= 回显失效，降级防裸泄（§4 P2）。
        Self::scrub_leaked_handles(&mut emit);
        emit
    }

    /// 尾部未闭合 `[[PII:` 段的扣留字节数（codex 复核 #1）：若 carry 内最后一个 `[[PII:` 其后无 `]]`，
    /// 则从该 open 到末尾整段可能正在生长成完整 surrogate，须扣留待下块补全——覆盖泄漏句柄在**任意**字节
    /// 边界被 SSE 切断（不止已登记句柄前缀处）。**有界** `MAX_HANDLE_SPAN`（远长于任何真句柄
    /// `[[PII:BANK_CARD:nnn]]`）：超界即判定非句柄、返 0 放行，防 `[[PII:` 永不闭合时无界缓冲（DoS）。
    fn trailing_unterminated_open(carry: &str) -> usize {
        const OPEN: &str = "[[PII:";
        const MAX_HANDLE_SPAN: usize = 64;
        let Some(open) = carry.rfind(OPEN) else {
            return 0;
        };
        if carry[open + OPEN.len()..].contains("]]") {
            return 0; // 已闭合 → 完整句柄，交给 scrub_leaked_handles
        }
        let span = carry.len() - open;
        if span <= MAX_HANDLE_SPAN { span } else { 0 }
    }

    fn flush(pairs: &[(String, String)], carry: &mut String) -> String {
        Self::replace_complete(pairs, carry);
        let mut out = std::mem::take(carry);
        Self::scrub_leaked_handles(&mut out);
        out
    }

    /// 流式还原后仍残留的**完整** surrogate 句柄 `[[PII:CAT:n]]`（不在 restore 表 = 模型回显了未登记
    /// 句柄 / 还原映射丢失）降级为标准脱敏标记 `[REDACTED:CAT]`，并计数 `fflocore_guardrail_handle_leak_total`
    /// （§4 P2「句柄回显失效无检测」→ 检测+降级）。无闭合 `]]` 的**半句柄**不动——它要么已被边界缓冲扣留待补全、
    /// 要么是流尾按 D6 原样保留的残片。fast-path：不含 `[[PII:` 即零开销返回（还原成功的正文走此路）。
    ///
    /// **严格文法匹配**（grok 复核收紧）：只降级**精确符合 surrogate 文法** `[[PII:<CAT>:<seq>]]` 的串
    /// （CAT=大写字母/下划线，见 [`strict_handle_category`]；seq=数字）。形似 `[[PII:…]]` 但非该文法
    /// （含空格/小写/无数字序号）的内容——极可能是模型输出的普通文本偶然撞上 sentinel 子串——**放行**，
    /// 避免误降级真实内容 + 虚增泄漏告警（非流式 chain::restore 本就只做精确句柄替换，此处与之对齐意图）。
    ///
    /// 边界：只扫**单个 emit 内的完整**句柄；跨块切断的泄漏句柄先由 [`feed`](Self::feed) 的
    /// [`trailing_unterminated_open`](Self::trailing_unterminated_open) 扣留整段未闭合 `[[PII:`（覆盖**任意**
    /// 字节边界切断，含跨类别/偏离已登记前缀之后——codex 复核 #1），拼回完整再被本函数命中。残余仅
    /// 「未闭合 `[[PII:` 长 > MAX_HANDLE_SPAN」（远长于任何真句柄）放行——非句柄。真碰撞（模型输出**精确**
    /// 合文法的 `[[PII:EMAIL:9]]` 作内容）仍会被降级——对 PII 路径取 fail-toward-redact。
    pub(crate) fn scrub_leaked_handles(text: &mut String) {
        const OPEN: &str = "[[PII:";
        const CLOSE: &str = "]]";
        if !text.contains(OPEN) {
            return;
        }
        let mut out = String::with_capacity(text.len());
        let mut rest = text.as_str();
        let mut leaks: u64 = 0;
        while let Some(open) = rest.find(OPEN) {
            let after = open + OPEN.len();
            let Some(close_rel) = rest[after..].find(CLOSE) else {
                break; // 无闭合 → 半句柄，保留剩余原文交由边界缓冲/D6 处理。
            };
            match strict_handle_category(&rest[after..after + close_rel]) {
                Some(cat) => {
                    // 精确 surrogate 文法 → 残留句柄，降级。
                    out.push_str(&rest[..open]);
                    out.push_str("[REDACTED:");
                    out.push_str(cat);
                    out.push(']');
                    leaks += 1;
                    rest = &rest[after + close_rel + CLOSE.len()..];
                }
                None => {
                    // 形似但非严格文法 → 普通内容撞 sentinel 子串，放行（含 OPEN 本身），继续扫其后。
                    out.push_str(&rest[..after]);
                    rest = &rest[after..];
                }
            }
        }
        if leaks == 0 {
            return; // 无严格句柄命中 → 原样保留（out 弃用）。
        }
        out.push_str(rest);
        *text = out;
        // 值须与 `observability::names::GUARDRAIL_HANDLE_LEAK_TOTAL` 逐字一致（本 crate kernel-free
        // 不依赖 observability，单一真源在 names.rs）。
        metrics::counter!("fflocore_guardrail_handle_leak_total").increment(leaks);
        tracing::warn!(
            count = leaks,
            "可逆 PII 句柄还原失效：流式残留 surrogate 已降级 [REDACTED]（restore 表无此句柄 / 模型未逐字回显）"
        );
    }

    /// 就地替换所有完整句柄为原文。原文为真实 PII（email/phone/…）、不含 `[[PII:` → 不会被二次命中。
    fn replace_complete(pairs: &[(String, String)], carry: &mut String) {
        for (handle, original) in pairs {
            if carry.contains(handle.as_str()) {
                *carry = carry.replace(handle.as_str(), original);
            }
        }
    }

    /// 返回 `carry` 尾部「等于某句柄前缀」的最长字节数（上界 `max_partial`）——这些尾字节可能是被切断的
    /// 半句柄，须扣留待下块补全。完整句柄已先被 [`Self::replace_complete`] 消掉，故此处只命中真·半句柄。
    fn partial_suffix_len(pairs: &[(String, String)], max_partial: usize, carry: &str) -> usize {
        let cb = carry.as_bytes();
        let n = cb.len();
        let upper = max_partial.min(n);
        let mut hold = 0usize;
        for (handle, _) in pairs {
            let hb = handle.as_bytes();
            // 半句柄长 k ∈ [hold+1, min(len(handle)−1, upper)]：carry 末 k 字节 == 句柄前 k 字节。
            // 仅试 > 当前 hold 的 k（小 k 赢不了），命中最长即收。
            let maxk = (hb.len() - 1).min(upper);
            let mut k = maxk;
            while k > hold {
                if cb[n - k..] == hb[..k] {
                    hold = k;
                    break;
                }
                k -= 1;
            }
        }
        hold
    }
}

/// 严格 surrogate 句柄文法校验（grok 复核收紧）：`inner`（`[[PII:` 与 `]]` 之间的内容）须精确为
/// `<CAT>:<seq>`——CAT = 一个以上 ASCII 大写字母/下划线（[`crate::detect::PiiCategory::label`] 文法，
/// 如 `EMAIL`/`BANK_CARD`/`API_KEY`）、seq = 一个以上 ASCII 数字（HandleIssuer 自增序号）。命中返回 CAT；
/// 否则 `None`——形似 `[[PII:…]]` 但含空格/小写/无数字序号的内容（模型普通文本偶然撞 sentinel 子串）不视为
/// 句柄、不降级，避免误擦真实内容 + 虚假泄漏告警。
fn strict_handle_category(inner: &str) -> Option<&str> {
    let (cat, seq) = inner.split_once(':')?;
    let cat_ok = !cat.is_empty() && cat.bytes().all(|b| b.is_ascii_uppercase() || b == b'_');
    let seq_ok = !seq.is_empty() && seq.bytes().all(|b| b.is_ascii_digit());
    (cat_ok && seq_ok).then_some(cat)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn restorer(pairs: &[(&str, &str)]) -> StreamRestorer {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(h, o)| (h.to_string(), o.to_string()))
            .collect();
        StreamRestorer::new(&map)
    }

    const H: &str = "[[PII:EMAIL:1]]";

    /// 句柄完整落在单块 → 直接还原。
    #[test]
    fn whole_handle_in_one_chunk() {
        let mut r = restorer(&[(H, "a@b.co")]);
        let out = r.feed_text("mail [[PII:EMAIL:1]] now");
        // 尾部 "now" 不是句柄前缀 → 不扣留。
        assert_eq!(out, "mail a@b.co now");
        assert_eq!(r.flush_text(), "");
    }

    /// 句柄跨两块切断 → 第一块扣留半句柄、第二块补全还原。
    #[test]
    fn handle_split_across_two_chunks() {
        let mut r = restorer(&[(H, "a@b.co")]);
        let o1 = r.feed_text("x [[PII:EM");
        assert_eq!(o1, "x ", "半句柄须扣留");
        let o2 = r.feed_text("AIL:1]] y");
        assert_eq!(o2, "a@b.co y");
        assert_eq!(r.flush_text(), "");
    }

    /// 在**每个**字节边界切分句柄，feed1+feed2+flush 拼回应恒等于全文还原。
    #[test]
    fn split_at_every_boundary_reconstructs() {
        let full = "say [[PII:EMAIL:1]] ok";
        let want = "say a@b.co ok";
        for cut in 1..full.len() {
            let mut r = restorer(&[(H, "a@b.co")]);
            let mut got = String::new();
            got.push_str(&r.feed_text(&full[..cut]));
            got.push_str(&r.feed_text(&full[cut..]));
            got.push_str(&r.flush_text());
            assert_eq!(got, want, "切点 {cut} 还原错");
        }
    }

    /// §4 P2：未在还原表里的**完整**句柄（模型回显了未登记句柄 / 还原映射丢失）→ 不再裸吐内部
    /// surrogate，降级为标准脱敏标记 `[REDACTED:CAT]`（检测+降级，防占位令牌泄漏；原文 PII 始终安全）。
    #[test]
    fn unknown_handle_degraded_to_redacted() {
        let mut r = restorer(&[(H, "a@b.co")]); // 表里只有 EMAIL:1
        let mut got = r.feed_text("see [[PII:EMAIL:9]] end"); // EMAIL:9 未登记
        got.push_str(&r.flush_text());
        assert_eq!(
            got, "see [REDACTED:EMAIL] end",
            "未命中句柄降级为 [REDACTED:CAT]，不裸泄内部 surrogate"
        );
    }

    /// §4 P2：跨块切断的未命中句柄，在补全成完整句柄那一刻被降级。边界缓冲按**已登记句柄前缀**扣留半句柄
    /// （同类别 `EMAIL:9` 与已登记 `EMAIL:1` 共享 `[[PII:EMAIL:` 前缀 → 被扣留、补全后命中 scrub）。
    #[test]
    fn unknown_handle_split_across_chunks_degraded_on_completion() {
        let mut r = restorer(&[(H, "a@b.co")]); // H = [[PII:EMAIL:1]]
        let o1 = r.feed_text("x [[PII:EMAIL:"); // 半句柄扣留（前缀匹配已登记 EMAIL 句柄）
        let o2 = r.feed_text("9]] y"); // 补全成未登记 EMAIL:9 → scrub 降级
        let mut got = o1;
        got.push_str(&o2);
        got.push_str(&r.flush_text());
        assert_eq!(got, "x [REDACTED:EMAIL] y");
    }

    /// codex 复核 #1：泄漏句柄在**已登记前缀之后**被切断（chunk1 含到序号 `9`，已偏离已登记 `EMAIL:1`）。
    /// 此前 partial_suffix 扣留 0、`[[PII:EMAIL:9` 被裸吐 → 泄漏；现 trailing_unterminated_open 扣留整段
    /// 未闭合 open 待补全 → 命中 scrub 降级（codex 写反例 FAILED 的那个用例）。
    #[test]
    fn leaked_handle_split_after_divergence_is_held_and_degraded() {
        let mut r = restorer(&[(H, "a@b.co")]); // H = [[PII:EMAIL:1]]
        let o1 = r.feed_text("x [[PII:EMAIL:9"); // 切在序号后，已偏离已登记句柄前缀
        let o2 = r.feed_text("]] y");
        let mut got = o1;
        got.push_str(&o2);
        got.push_str(&r.flush_text());
        assert_eq!(
            got, "x [REDACTED:EMAIL] y",
            "偏离点后切断的泄漏句柄须扣留拼回再降级"
        );
    }

    /// codex 复核 #1 配套：跨类别（已登记仅 EMAIL、泄漏 PHONE）且切在 open 之后，也须扣留拼回降级。
    #[test]
    fn leaked_handle_cross_category_split_is_held_and_degraded() {
        let mut r = restorer(&[(H, "a@b.co")]); // 仅 EMAIL 已登记
        let o1 = r.feed_text("a [[PII:PHONE:7"); // PHONE 与已登记 EMAIL 在 open 后即偏离
        let o2 = r.feed_text("]] b");
        let mut got = o1;
        got.push_str(&o2);
        got.push_str(&r.flush_text());
        assert_eq!(got, "a [REDACTED:PHONE] b");
    }

    /// grok 复核收紧：形似 `[[PII:…]]` 但**非严格句柄文法**的模型普通内容（含空格/无数字序号/小写）
    /// 不得被误降级、不得虚增泄漏告警——只放行。真句柄（`EMAIL:9`）仍降级。
    #[test]
    fn sentinel_shaped_content_is_not_scrubbed() {
        let mut r = restorer(&[(H, "a@b.co")]); // 挂 restorer（有可逆 PII）才会跑 scrub
        // 含空格 / 无数字序号 / 小写 → 非严格文法 → 原样放行。
        for content in [
            "讲解格式 [[PII:foo bar]] 的含义",
            "占位写法 [[PII:email]] 没有序号",
            "小写 [[PII:email:1]] 也不算",
            "缺冒号 [[PII:EMAIL1]] 不算",
        ] {
            let mut got = r.feed_text(content);
            got.push_str(&r.flush_text());
            assert_eq!(got, content, "形似非文法内容须原样放行: {content:?}");
        }
        // 对照：真严格文法的未登记句柄仍降级。
        let mut got = r.feed_text("真句柄 [[PII:EMAIL:9]] 在此");
        got.push_str(&r.flush_text());
        assert_eq!(got, "真句柄 [REDACTED:EMAIL] 在此");
    }

    /// `strict_handle_category` 文法边界。
    #[test]
    fn strict_handle_category_grammar() {
        assert_eq!(strict_handle_category("EMAIL:1"), Some("EMAIL"));
        assert_eq!(strict_handle_category("BANK_CARD:42"), Some("BANK_CARD"));
        assert_eq!(strict_handle_category("API_KEY:0"), Some("API_KEY"));
        assert_eq!(strict_handle_category("email:1"), None, "小写 CAT 不算");
        assert_eq!(strict_handle_category("EMAIL:x"), None, "seq 非数字不算");
        assert_eq!(strict_handle_category("EMAIL:"), None, "空 seq 不算");
        assert_eq!(strict_handle_category(":1"), None, "空 CAT 不算");
        assert_eq!(strict_handle_category("foo bar"), None, "无冒号不算");
        assert_eq!(
            strict_handle_category("EMAIL:1:2"),
            None,
            "多段 seq 非纯数字不算"
        );
    }

    /// 无句柄文本 → 原样透传、不扣留。
    #[test]
    fn plain_text_passthrough() {
        let mut r = restorer(&[(H, "a@b.co")]);
        assert_eq!(r.feed_text("hello world"), "hello world");
        assert_eq!(r.flush_text(), "");
    }

    #[test]
    fn tool_arguments_restore_known_and_scrub_unknown_handles() {
        let r = restorer(&[(H, "a@b.co")]);
        let out = r.restore_tool_arguments(
            r#"{"to":"[[PII:EMAIL:1]]","cc":"[[PII:EMAIL:9]]","subject":"hi"}"#,
        );
        let value: serde_json::Value = serde_json::from_str(&out).expect("输出须为合法 JSON");
        assert_eq!(value["to"], "a@b.co");
        assert_eq!(value["cc"], "[REDACTED:EMAIL]");
        assert_eq!(value["subject"], "hi");
    }

    #[test]
    fn malformed_tool_arguments_restore_without_leaking_handles() {
        let r = restorer(&[(H, "a@b.co")]);
        let out = r.restore_tool_arguments(r#"{"to":"[[PII:EMAIL:1]]","cc":"[[PII:EMAIL:9]]""#);
        assert!(out.contains("a@b.co"));
        assert!(out.contains("[REDACTED:EMAIL]"));
        assert!(!out.contains("[[PII:"));
    }

    /// 半句柄到流尾仍未补全 → flush 按 D6 原样吐出。
    #[test]
    fn dangling_partial_flushed_as_is() {
        let mut r = restorer(&[(H, "a@b.co")]);
        assert_eq!(r.feed_text("oops [[PII:EM"), "oops ");
        assert_eq!(r.flush_text(), "[[PII:EM");
    }

    /// text / reasoning 两通道边界缓冲独立、互不串扰。
    #[test]
    fn channels_are_independent() {
        let mut r = restorer(&[(H, "a@b.co")]);
        assert_eq!(r.feed_text("[[PII:EM"), "");
        assert_eq!(r.feed_reasoning("thinking..."), "thinking...");
        assert_eq!(r.feed_text("AIL:1]]"), "a@b.co");
        assert_eq!(r.flush_text(), "");
        assert_eq!(r.flush_reasoning(), "");
    }

    /// 多句柄同块还原。
    #[test]
    fn multiple_handles() {
        let mut r = restorer(&[("[[PII:EMAIL:1]]", "a@b.co"), ("[[PII:EMAIL:2]]", "c@d.co")]);
        let out = r.feed_text("to [[PII:EMAIL:1]] and [[PII:EMAIL:2]]");
        assert_eq!(out, "to a@b.co and c@d.co");
        assert_eq!(r.flush_text(), "");
    }

    /// 逐字符（1 字节/块）喂入整条句柄 → 仍能还原（边界缓冲极端情形）。
    #[test]
    fn byte_at_a_time() {
        let full = "[[PII:EMAIL:1]]!";
        let mut r = restorer(&[(H, "a@b.co")]);
        let mut got = String::new();
        for ch in full.chars() {
            got.push_str(&r.feed_text(&ch.to_string()));
        }
        got.push_str(&r.flush_text());
        assert_eq!(got, "a@b.co!");
    }

    /// 含多字节 UTF-8 前缀 + 跨块句柄 → char 边界安全、还原正确。
    #[test]
    fn utf8_prefix_then_split_handle() {
        let mut r = restorer(&[(H, "a@b.co")]);
        let o1 = r.feed_text("你好 [[PII:EMA");
        assert_eq!(o1, "你好 ");
        let o2 = r.feed_text("IL:1]] 世界");
        assert_eq!(o2, "a@b.co 世界");
        assert_eq!(r.flush_text(), "");
    }

    /// 句柄序号大于 9（两位）也能跨块还原（max_partial 取最长句柄）。
    #[test]
    fn two_digit_handle_split() {
        let h = "[[PII:EMAIL:12]]";
        let mut r = restorer(&[(h, "z@z.co")]);
        assert_eq!(r.feed_text("[[PII:EMAIL:1"), "");
        assert_eq!(r.feed_text("2]]"), "z@z.co");
    }

    // ─────────────────────── F1：流式不可逆 PII 出栈 redact ───────────────────────

    fn all_cats() -> Vec<PiiCategory> {
        PiiCategory::ALL.to_vec()
    }

    fn redactor(mode: PiiMode) -> StreamRedactor {
        StreamRedactor::new(mode, all_cats())
    }

    /// oracle：非流式全文 redact（流式逐块结果须逐字等于它）。
    fn oracle(full: &str, mode: PiiMode) -> String {
        let mut s = full.to_string();
        let spans = detect(&s, &all_cats());
        apply_irreversible(&mut s, &spans, mode);
        s
    }

    /// 短输入（< HOLD）：feed 全扣留（绝不提前泄漏 PII）、flush 排空时 redact。
    #[test]
    fn short_input_held_until_flush_then_redacts() {
        let mut r = redactor(PiiMode::Redact);
        assert_eq!(r.feed_text("mail a@b.co now"), "", "短输入全扣留、不提前发");
        assert_eq!(r.flush_text(), "mail [REDACTED:EMAIL] now");
    }

    /// clean 文本：flush 原样吐（无 PII、无改写）。
    #[test]
    fn clean_text_passthrough() {
        let mut r = redactor(PiiMode::Redact);
        let _ = r.feed_text("hello world no pii");
        assert_eq!(r.flush_text(), "hello world no pii");
    }

    /// 长 clean 前缀（> HOLD）：超出 HOLD 的部分增量发出、零改写、零泄漏。
    #[test]
    fn long_clean_prefix_emits_incrementally() {
        let mut r = redactor(PiiMode::Redact);
        let clean = "x".repeat(REDACT_HOLD + 50);
        let out = r.feed_text(&clean);
        assert_eq!(out.len(), 50, "应发出超过 HOLD 的 50 字节");
        assert!(out.chars().all(|c| c == 'x'));
        assert_eq!(r.flush_text(), "x".repeat(REDACT_HOLD));
    }

    /// **核心安全不变量**：长流里足够早的 PII 被发出时**已 redact**、绝不吐原文。
    #[test]
    fn pii_in_long_stream_emitted_redacted_not_raw() {
        let mut r = redactor(PiiMode::Redact);
        // email 在很前面，后跟 > HOLD 的 clean 文本 → email 会进入「已settle」前缀被发出。
        let full = format!("contact a@b.co then {}", "y".repeat(REDACT_HOLD + 20));
        let mut got = r.feed_text(&full);
        got.push_str(&r.flush_text());
        assert!(got.contains("[REDACTED:EMAIL]"), "PII 须被 redact: {got}");
        assert!(!got.contains("a@b.co"), "绝不吐原始 PII: {got}");
        assert_eq!(got, oracle(&full, PiiMode::Redact));
    }

    /// 任意切点：feed1+feed2+flush 拼回**逐字等于**非流式全文 redact（含 PII 跨块切断）。
    #[test]
    fn split_at_every_boundary_equals_full_redact() {
        let full = "mail a@b.co and ip 10.0.0.1 plus card 4242424242424242 end";
        let want = oracle(full, PiiMode::Redact);
        for cut in 1..full.len() {
            if !full.is_char_boundary(cut) {
                continue;
            }
            let mut r = redactor(PiiMode::Redact);
            let mut got = r.feed_text(&full[..cut]);
            got.push_str(&r.feed_text(&full[cut..]));
            got.push_str(&r.flush_text());
            assert_eq!(got, want, "切点 {cut} 流式 redact 与全文不一致");
        }
    }

    /// 逐字节喂入整条 PII → 仍正确 redact（边界缓冲极端情形）。
    #[test]
    fn redact_byte_at_a_time() {
        let full = "reach me at jane.doe@acme.co thanks";
        let want = oracle(full, PiiMode::Redact);
        let mut r = redactor(PiiMode::Redact);
        let mut got = String::new();
        for ch in full.chars() {
            got.push_str(&r.feed_text(&ch.to_string()));
        }
        got.push_str(&r.flush_text());
        assert_eq!(got, want);
        assert!(
            got.contains("[REDACTED:EMAIL]"),
            "逐字节喂入也须 redact: {got}"
        );
    }

    /// 多字节 UTF-8 前缀 + 跨块 PII → char 边界安全、redact 正确。
    #[test]
    fn utf8_prefix_safe() {
        let full = "你好世界 mail c@d.co 再见";
        let want = oracle(full, PiiMode::Redact);
        let mut r = redactor(PiiMode::Redact);
        // 在多字节 char 中间不可能切（输入是 &str），按 char 边界切两半。
        let cut = full.char_indices().nth(7).map(|(i, _)| i).unwrap();
        let mut got = r.feed_text(&full[..cut]);
        got.push_str(&r.feed_text(&full[cut..]));
        got.push_str(&r.flush_text());
        assert_eq!(got, want);
    }

    /// mask 模式同样生效（保形脱敏）。
    #[test]
    fn mask_mode_applies() {
        let mut r = redactor(PiiMode::Mask);
        let _ = r.feed_text("mail john@acme.co");
        let out = r.flush_text();
        assert_eq!(out, oracle("mail john@acme.co", PiiMode::Mask));
        assert!(!out.contains("john@acme.co"), "mask 后无原文: {out}");
    }

    /// text / reasoning 两通道边界缓冲独立、互不串扰。
    #[test]
    fn redact_channels_are_independent() {
        let mut r = redactor(PiiMode::Redact);
        assert_eq!(r.feed_text("mail a@b.co"), "");
        assert_eq!(r.feed_reasoning("think x@y.co"), "");
        assert_eq!(r.flush_text(), "mail [REDACTED:EMAIL]");
        assert_eq!(r.flush_reasoning(), "think [REDACTED:EMAIL]");
    }

    // ─────────────────── F1 续：流式 tool-call 参数 redact（redact_tool_arguments）───────────────────

    /// 字符串值型 PII（email）被擦；输出仍是合法 JSON、其余字段不变。
    #[test]
    fn tool_args_string_pii_redacted_json_valid() {
        let r = redactor(PiiMode::Redact);
        let out = r.redact_tool_arguments(r#"{"to":"jane@acme.co","subject":"hi"}"#);
        let v: serde_json::Value = serde_json::from_str(&out).expect("输出须合法 JSON");
        assert_eq!(v["to"], "[REDACTED:EMAIL]");
        assert_eq!(v["subject"], "hi");
        assert!(!out.contains("jane@acme.co"), "绝不留原始 PII: {out}");
    }

    /// 数字型 PII（手机号作 JSON number）**不被擦**——擦掉会破坏 JSON 合法性；只擦字符串叶子。
    #[test]
    fn tool_args_numeric_not_redacted_stays_valid_json() {
        let r = redactor(PiiMode::Redact);
        // 13812345678 作 JSON number；作字符串则会被电话规则命中。验证 number 形态不被动。
        let out = r.redact_tool_arguments(r#"{"phone":13812345678,"note":"call me"}"#);
        let v: serde_json::Value = serde_json::from_str(&out).expect("输出须合法 JSON");
        assert_eq!(
            v["phone"],
            serde_json::json!(13812345678u64),
            "数字叶子不动: {out}"
        );
    }

    /// 同一手机号作**字符串**值则被擦（与上一例对照：只擦字符串叶子）。
    #[test]
    fn tool_args_phone_as_string_is_redacted() {
        let r = redactor(PiiMode::Redact);
        let out = r.redact_tool_arguments(r#"{"phone":"13812345678"}"#);
        let v: serde_json::Value = serde_json::from_str(&out).expect("合法 JSON");
        assert!(!out.contains("13812345678"), "字符串型手机号须被擦: {out}");
        assert!(v["phone"].as_str().unwrap().contains("REDACTED"), "{out}");
    }

    /// 嵌套数组/对象里的字符串叶子也被擦（递归遍历）。
    #[test]
    fn tool_args_nested_leaves_redacted() {
        let r = redactor(PiiMode::Redact);
        let out =
            r.redact_tool_arguments(r#"{"users":[{"email":"a@b.co"},{"email":"c@d.co"}],"n":2}"#);
        let v: serde_json::Value = serde_json::from_str(&out).expect("合法 JSON");
        assert_eq!(v["users"][0]["email"], "[REDACTED:EMAIL]");
        assert_eq!(v["users"][1]["email"], "[REDACTED:EMAIL]");
        assert_eq!(v["n"], 2);
        assert!(!out.contains("@b.co") && !out.contains("@d.co"), "{out}");
    }

    /// 解析失败（截断 JSON）→ flat-redact 兜底（best-effort 防 PII 漏，不保证 JSON 合法——本就已畸形）。
    #[test]
    fn tool_args_malformed_json_flat_redact_fallback() {
        let r = redactor(PiiMode::Redact);
        // 缺右括号 → serde 解析失败 → flat 兜底。
        let out = r.redact_tool_arguments(r#"{"to":"jane@acme.co""#);
        assert!(out.contains("[REDACTED:EMAIL]"), "兜底也须擦 PII: {out}");
        assert!(!out.contains("jane@acme.co"), "畸形也绝不漏原始 PII: {out}");
    }

    /// mask 模式：字符串叶子保形脱敏、JSON 仍合法。
    #[test]
    fn tool_args_mask_mode() {
        let r = redactor(PiiMode::Mask);
        let out = r.redact_tool_arguments(r#"{"to":"john@acme.co"}"#);
        let v: serde_json::Value = serde_json::from_str(&out).expect("合法 JSON");
        assert!(!out.contains("john@acme.co"), "mask 后无原文: {out}");
        assert!(v["to"].is_string());
    }

    /// hash 模式：替换 token 为 JSON-safe（无引号/反斜杠）、JSON 仍合法、无原文。
    #[test]
    fn tool_args_hash_mode_json_safe() {
        let r = StreamRedactor::new(PiiMode::Hash, all_cats());
        let out = r.redact_tool_arguments(r#"{"to":"john@acme.co","ok":true}"#);
        let v: serde_json::Value = serde_json::from_str(&out).expect("hash token 须 JSON-safe");
        assert!(!out.contains("john@acme.co"), "{out}");
        assert_eq!(v["ok"], true);
    }

    /// Off 模式：apply_irreversible no-op → 恒等返回（调用方仅在不可逆模式套，但防御性验证）。
    #[test]
    fn tool_args_off_mode_identity() {
        let r = StreamRedactor::new(PiiMode::Off, all_cats());
        let raw = r#"{"to":"jane@acme.co"}"#;
        assert_eq!(r.redact_tool_arguments(raw), raw);
    }

    /// 与非流式 walk 语义对齐：clean 参数原样（重序列化稳定、无 PII 改写）。
    #[test]
    fn tool_args_clean_passthrough() {
        let r = redactor(PiiMode::Redact);
        let out = r.redact_tool_arguments(r#"{"city":"Shanghai","unit":"c"}"#);
        let v: serde_json::Value = serde_json::from_str(&out).expect("合法 JSON");
        assert_eq!(v["city"], "Shanghai");
        assert_eq!(v["unit"], "c");
    }
}
