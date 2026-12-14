//! `ingress::identity` —— 客户端**会话 / 子代理身份**采集（四协议推理入口共用）。
//!
//! 动机：网关此前对「同一个 agent 会话的多次请求」毫无概念——每个请求都是孤立的。per-session 计费归集 /
//! 路由粘性 / 缓存亲和 / escalation latch 四件事共用同一个前置：**先把客户端已经在发的会话身份采下来**。
//! 本模块只做采集 + 归一化 + 落留存行，**不做**任何路由/计费决策（那些是后续独立改动）。
//!
//! ## 身份从哪来（2026-08-20 对本机实装客户端二进制逐一实测，非按文档臆测）
//! - **codex CLI**：`x-codex-installation-id` / `x-codex-window-id` / `x-codex-turn-metadata` /
//!   `x-codex-parent-thread-id` / `x-openai-subagent` 五个头连排在 rodata 里；**另有 body 侧**
//!   `client_metadata: {session_id, turn_id}` 与 `prompt_cache_key`（per-session uuid）——后两者
//!   `fflocore-ir` 的 Responses wire 结构**早就在解析**，只是明置吸收后丢弃（丢弃是对的：转发会打红
//!   含 nvidia 的链，见 `convert/openai_responses.rs`）。本模块在**吸收前**把身份留下，出栈行为零变化。
//! - **Claude Code**：⚠️ 实测**不发**会话头。全二进制只有 `x-claude-remote-session-id` /
//!   `x-claude-remote-container-id`（远程容器功能，非推理路径）。上一份 handoff 用来做核验的
//!   `x-claude-code-session-id` **在实装客户端里不存在**，故本表**不收**该键——收了就是永远为空的假覆盖。
//!   Anthropic 线客户端要参与会话归集，走下方文档化的通用键 `x-session-id`。
//!
//! ## 两条硬纪律
//! **① 只认客户端自己命名为「会话」的值，绝不从别的东西推断。** 推断出来的会话 id 一旦错，后果不是
//! 「少一条数据」而是**把互不相干的请求合并成同一个会话**——per-session 账单/粘性会静默串台。故
//! `prompt_cache_key`（前缀缓存亲和键，客户端**可以故意跨会话复用**以提命中率）与 `x-codex-window-id`
//! （一个窗口可先后开多个会话）**都不作会话来源**；窗口 id 只作 span 属性，供排障不参与归集。
//! 宁可 `session_id` 为空——空是诚实缺失，错是污染（同 `prompt_fingerprint` 的空串纪律）。
//!
//! **② 净化用「不合规就整条拒收」，不用「逐字符替换」。** 值全部由客户端控制，会进 span 属性 / 日志，
//! 并持久化进 CH 留存行。替换式净化（`x-request-id` 那套，审计 MED #6）在**标识符**上是有害的：
//! `team/a` 与 `team.a` 会双双变成 `team_a`，**制造出本不存在的会话合并**——正是纪律①要防的事。
//! 故这里改为白名单校验 + 整条拒收：uuid（实测 codex 各 id 全是 uuid）原样通过；越界字符 / 超长
//! （> [`MAX_LEN`]）→ 整条丢弃并 `debug!`，绝不产出一个「像是那么回事」的改写值。

use axum::http::HeaderMap;
use serde_json::Value;

/// 单值长度上限（**超长整条拒收**，不截断——截断同样会让共享前缀的两个 id 撞成一个）。
/// uuid 36 字符，128 已极宽松；防客户端塞巨串进 CH 行 / span。
const MAX_LEN: usize = 128;

/// 会话 id 来源——**只有这两个**，都是「客户端把它明确叫作 session」的值（纪律①）：
/// 1. 头 `x-session-id` —— 网关文档化的通用键，供不带专有头的客户端显式声明；
/// 2. body `client_metadata.session_id` —— codex 自己命名为 session_id。
///
/// 头优先于 body：显式设头是运维/客户端的主动声明，应能覆盖 SDK 默认塞进 body 的值。
const SESSION_HEADERS: &[&str] = &["x-session-id"];

/// 窗口 id（codex `x-codex-window-id`）。**只上 span 不作会话、不入库**——一个窗口可先后开多个会话，
/// 拿它当会话键会把它们合并（纪律①）。留着是因为排障时它能把同窗口的请求串起来看。
const WINDOW_HEADERS: &[&str] = &["x-codex-window-id"];

/// 子代理标识来源。codex 派生子代理时带 `x-openai-subagent`；`x-subagent` 为通用键。
const SUBAGENT_HEADERS: &[&str] = &["x-openai-subagent", "x-subagent"];

/// 发起方（客户端种类）来源。`originator` 实证于 codex 二进制（值如 `codex_cli_rs`）。
/// `x-app` 证据较弱：只确认它作为带引号的键出现在 Claude Code bundle 里（4 处），**未**确认它真的
/// 发在推理请求上——留着无害（采不到就是 `None`，只喂 span 属性），但别据此声称已覆盖 Anthropic 线。
const AGENT_HEADERS: &[&str] = &["originator", "x-app"];

/// 父会话 / 父线程来源。codex 子代理带 `x-codex-parent-thread-id`——escalation latch 需要它来区分
/// 「子代理自己升级」与「整条父会话升级」。
const PARENT_HEADERS: &[&str] = &["x-codex-parent-thread-id"];

/// 一次请求的客户端身份快照。全部字段可缺（未带 = `None`），**采不到绝不编造**。
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ClientIdentity {
    /// 会话标识：同一个 agent 会话的多次请求共享。per-session 归集/粘性/亲和的键。
    pub session_id: Option<String>,
    /// 轮次标识（codex `client_metadata.turn_id`）。**只上 span 不入库**——它 per-request，
    /// 与既有 `request_id` 同粒度，入库是重复维度。
    pub turn_id: Option<String>,
    /// 子代理名。
    pub subagent: Option<String>,
    /// 发起方客户端种类。
    pub agent: Option<String>,
    /// 父会话/父线程。**只上 span 不入库**——本期无消费者，入库即无人读的死列。
    pub parent_id: Option<String>,
    /// 窗口 id（codex）。**只上 span，刻意不作会话键**——理由见模块头纪律①。
    pub window_id: Option<String>,
}

impl ClientIdentity {
    /// 从请求头 + （Responses 入口才有的）body 身份线索采集。
    ///
    /// `client_metadata` 传 Responses wire 结构上的同名字段；其余三个协议入口传 `None`。
    /// **须在 `to_ir_with_lossy` 消费掉请求体之前调用**（那之后 body 已被 move）。
    ///
    /// ⚠️ 刻意**不收** `prompt_cache_key`：它是前缀缓存亲和键，客户端可以故意跨会话复用来提命中率，
    /// 拿它当会话 id 会把不相干的请求并成一个假会话（纪律①）。
    pub(crate) fn capture(headers: &HeaderMap, client_metadata: Option<&Value>) -> Self {
        Self {
            // 头（显式声明）优先于 body（SDK 默认塞的）。两者都是「客户端叫它 session」的值。
            session_id: first_header(headers, SESSION_HEADERS)
                .or_else(|| json_str(client_metadata, "session_id")),
            turn_id: json_str(client_metadata, "turn_id"),
            subagent: first_header(headers, SUBAGENT_HEADERS),
            agent: first_header(headers, AGENT_HEADERS),
            parent_id: first_header(headers, PARENT_HEADERS),
            window_id: first_header(headers, WINDOW_HEADERS),
        }
    }

    /// 是否一个字段都没采到（用于跳过 span record，免得给无身份流量白记空属性）。
    pub(crate) fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    /// 本模块要写到 span 上的 `(字段名, 值)` 全集——**唯一真源**，[`Self::record_on_span`] 与守护单测
    /// `identity_span_fields_are_declared` 都读它。
    ///
    /// ⚠️ 这里的每个字段名**必须**同时出现在 `run_inference` / `open_stream` 两个
    /// `#[tracing::instrument(fields(...))]` 声明里：`Span::record` 对**未声明**字段是**静默 no-op**，
    /// 漏声明的字段会一声不吭地永远不进 tracing（codex 复审实测踩过：`window_id` 就这么丢过）。
    pub(crate) fn span_fields(&self) -> [(&'static str, Option<&str>); 6] {
        [
            ("session_id", self.session_id.as_deref()),
            ("turn_id", self.turn_id.as_deref()),
            ("subagent", self.subagent.as_deref()),
            ("client_agent", self.agent.as_deref()),
            ("parent_id", self.parent_id.as_deref()),
            ("window_id", self.window_id.as_deref()),
        ]
    }

    /// 把身份记到**当前 span 属性**（同租户维的处理：高基数维放 span 不放 metric label——
    /// 会话 id 基数等同请求数，做成 label 会把 Prometheus 打爆）。
    pub(crate) fn record_on_span(&self) {
        if self.is_empty() {
            return;
        }
        let span = tracing::Span::current();
        for (name, value) in self.span_fields() {
            if let Some(v) = value {
                span.record(name, v);
            }
        }
    }

    /// 入留存行的会话 id（空串 = 本请求未采到；与 `prompt_fingerprint` 同一「空串即诚实缺失」口径）。
    pub(crate) fn session_id_for_record(&self) -> String {
        self.session_id.clone().unwrap_or_default()
    }

    /// 入留存行的子代理名（空串 = 未采到 / 非子代理请求）。
    pub(crate) fn subagent_for_record(&self) -> String {
        self.subagent.clone().unwrap_or_default()
    }
}

/// 按表顺序取首个存在且净化后非空的头。
fn first_header(headers: &HeaderMap, names: &[&str]) -> Option<String> {
    names.iter().find_map(|n| {
        headers
            .get(*n)
            .and_then(|v| v.to_str().ok())
            .and_then(sanitize)
    })
}

/// 取 JSON 对象的字符串字段并净化（非对象 / 非字符串 / 净化后空 → `None`）。
fn json_str(obj: Option<&Value>, key: &str) -> Option<String> {
    obj?.get(key).and_then(as_str).and_then(sanitize)
}

fn as_str(v: &Value) -> Option<&str> {
    v.as_str()
}

/// 校验：白名单 `[A-Za-z0-9_-]` + 长度 ≤ [`MAX_LEN`]，**不合规整条拒收**（返回 `None`），
/// 合规则原样返回。
///
/// 为什么不做 [`super::safe_request_id`] 那种逐字符替换：那套是给**路径片段**用的（把 `../` 打平即可，
/// 打平后撞名无所谓）；而这里的值是**标识符**，替换会让 `team/a` 与 `team.a` 双双变成 `team_a`，
/// 凭空造出一次会话合并。标识符宁可没有，不可算错。
fn sanitize(raw: &str) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    let ok = raw.chars().count() <= MAX_LEN
        && raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !ok {
        // 不打值本身（客户端可控、可能含控制字符/敏感串），只说明发生了什么。
        tracing::debug!("客户端身份值不合白名单或超长，已整条丢弃（不改写）");
        return None;
    }
    Some(raw.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn hm(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                v.parse().unwrap(),
            );
        }
        h
    }

    #[test]
    fn empty_headers_capture_nothing() {
        let id = ClientIdentity::capture(&HeaderMap::new(), None);
        assert!(id.is_empty(), "无身份头不得编造任何值");
    }

    #[test]
    fn codex_header_set_is_captured() {
        // 实测 codex 五头中与身份相关的四个（installation-id 是装机维，不收）。
        let h = hm(&[
            ("x-codex-window-id", "w-123"),
            ("x-codex-parent-thread-id", "t-parent"),
            ("x-openai-subagent", "reviewer"),
            ("originator", "codex_cli_rs"),
        ]);
        let id = ClientIdentity::capture(&h, None);
        assert_eq!(id.parent_id.as_deref(), Some("t-parent"));
        assert_eq!(id.subagent.as_deref(), Some("reviewer"));
        assert_eq!(id.agent.as_deref(), Some("codex_cli_rs"));
        // 纪律①：窗口 id 只作 span 属性，**不**升格成会话键。
        assert_eq!(id.window_id.as_deref(), Some("w-123"));
        assert_eq!(
            id.session_id, None,
            "窗口 id 不得当会话——一个窗口可先后开多个会话"
        );
    }

    #[test]
    fn body_client_metadata_supplies_session_and_turn() {
        let meta = json!({"session_id": "s-abc", "turn_id": "t-1"});
        let id = ClientIdentity::capture(&HeaderMap::new(), Some(&meta));
        assert_eq!(id.session_id.as_deref(), Some("s-abc"));
        assert_eq!(id.turn_id.as_deref(), Some("t-1"));
    }

    #[test]
    fn explicit_session_header_beats_body() {
        let h = hm(&[("x-session-id", "explicit")]);
        let meta = json!({"session_id": "s-abc"});
        let id = ClientIdentity::capture(&h, Some(&meta));
        assert_eq!(id.session_id.as_deref(), Some("explicit"));
    }

    /// 纪律①：`prompt_cache_key` 是缓存亲和键、客户端可跨会话复用 → 绝不升格成会话 id。
    /// （它在 Responses wire 结构上仍被吸收丢弃，本模块干脆不接这个入参。）
    #[test]
    fn cache_affinity_key_is_never_a_session() {
        let meta = json!({"prompt_cache_key": "pck-shared-across-sessions"});
        let id = ClientIdentity::capture(&HeaderMap::new(), Some(&meta));
        assert_eq!(
            id.session_id, None,
            "缓存键复用是合法的，拿它当会话会把不相干请求并成假会话"
        );
    }

    /// 纪律②：越界字符**整条拒收**，绝不逐字符改写——改写会让 `team/a` 与 `team.a` 撞成同一个会话。
    #[test]
    fn out_of_charset_values_are_rejected_not_rewritten() {
        for bad in [
            "../../etc/passwd",
            "team/a",
            "team.a",
            "sess id",
            "s:x",
            "会话1",
        ] {
            let h = hm(&[("x-session-id", bad)]);
            let id = ClientIdentity::capture(&h, None);
            assert_eq!(id.session_id, None, "越界值应整条拒收: {bad:?}");
        }
        // 控制字符走不到头（axum 在 HeaderValue 层就拒），但能经 body 进来 → 同样整条拒收。
        let meta = json!({"session_id": "s\u{1}x"});
        let id = ClientIdentity::capture(&HeaderMap::new(), Some(&meta));
        assert_eq!(id.session_id, None, "body 里的控制字符同样拒收");
        // uuid（实测 codex 各 id 的真实形态）原样通过、零改写。
        let uuid = "3f2b1c4d-5e6f-4a7b-8c9d-0e1f2a3b4c5d";
        let h = hm(&[("x-session-id", uuid)]);
        let id = ClientIdentity::capture(&h, None);
        assert_eq!(id.session_id.as_deref(), Some(uuid));
    }

    /// 超长同样整条拒收——截断会让共享前缀的两个 id 撞成一个（与改写同一类错）。
    #[test]
    fn over_length_values_are_rejected_not_truncated() {
        let at_cap = "a".repeat(MAX_LEN);
        let h = hm(&[("x-session-id", at_cap.as_str())]);
        assert_eq!(
            ClientIdentity::capture(&h, None).session_id.as_deref(),
            Some(at_cap.as_str()),
            "恰好等于上限应通过"
        );
        let over = "a".repeat(MAX_LEN + 1);
        let h = hm(&[("x-session-id", over.as_str())]);
        assert_eq!(ClientIdentity::capture(&h, None).session_id, None);
    }

    #[test]
    fn blank_values_are_dropped_not_stored_as_empty() {
        let h = hm(&[("x-session-id", ""), ("x-openai-subagent", "")]);
        let id = ClientIdentity::capture(&h, None);
        assert!(id.is_empty(), "空串头视作未带，不得落成空身份");
        assert_eq!(id.session_id_for_record(), "");
    }

    #[test]
    fn non_object_or_non_string_body_hints_are_ignored() {
        let meta = json!(["not", "an", "object"]);
        let id = ClientIdentity::capture(&HeaderMap::new(), Some(&meta));
        assert!(id.is_empty(), "形状不符的 body 线索一律忽略、不 panic");
        let meta = json!({"session_id": 42});
        let id = ClientIdentity::capture(&HeaderMap::new(), Some(&meta));
        assert!(id.is_empty(), "非字符串 session_id 忽略");
    }
}
