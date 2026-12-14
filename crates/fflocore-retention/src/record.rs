//! 留存记录中立结构 + CH `inference_records` 行序列化。
//!
//! relay 捕获 [`InferenceRecord`]（含 P3b.2 才用的 request/response 内容），[`build_ch_row`] 投影为
//! [`ChRow`]（JSONEachRow 序列化形）。字段名/类型须与 ADR 0003 §D5 的 DDL 完全对齐
//! （CH 默认 `input_format_skip_unknown_fields=0`：多/少字段即拒）。

use fflocore_ir::{IrOutputItem, IrRequest, IrUsage};
use serde::Serialize;

/// per-tenant 分级档位。`off` => 不落行；`metadata` => 仅 CH 元数据；`full` => CH + S3 大对象。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetentionTier {
    Off,
    Metadata,
    Full,
}

impl RetentionTier {
    /// 显式穷举（不用 `Debug`，避免漏 underscore / 新增变体静默）——对齐 metering `provenance_str` 教训。
    pub fn as_str(&self) -> &'static str {
        match self {
            RetentionTier::Off => "off",
            RetentionTier::Metadata => "metadata",
            RetentionTier::Full => "full",
        }
    }

    /// 解析档位串（`off`/`metadata`/`full`，大小写不敏感、去空格）。未知 → `None`（调用方 fail-fast）。
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Some(RetentionTier::Off),
            "metadata" => Some(RetentionTier::Metadata),
            "full" => Some(RetentionTier::Full),
            _ => None,
        }
    }
}

/// per-tenant 留存档位策略：全局默认档 + 按 org 覆盖。`resolve(org)` 未命中覆盖即返默认。
///
/// gateway `bootstrap` 据 config 构造（默认档 + TOML 覆盖表，非法档位串 fail-fast）；档位决定 ingress
/// 是否旁路捕获 full 内容（off=不落 / metadata=仅元数据 / full=元数据+S3 大对象）。
#[derive(Debug, Clone)]
pub struct RetentionTierPolicy {
    default: RetentionTier,
    by_org: std::collections::HashMap<String, RetentionTier>,
}

impl RetentionTierPolicy {
    /// 全局默认档 + org→档覆盖表。
    pub fn new(
        default: RetentionTier,
        by_org: std::collections::HashMap<String, RetentionTier>,
    ) -> Self {
        Self { default, by_org }
    }

    /// 无 org 覆盖、全租户用同一默认档（mock / 默认装配用）。
    pub fn uniform(default: RetentionTier) -> Self {
        Self::new(default, std::collections::HashMap::new())
    }

    /// 解析目标 org 的档位：命中覆盖用覆盖，否则用全局默认。
    pub fn resolve(&self, org: &str) -> RetentionTier {
        self.by_org.get(org).copied().unwrap_or(self.default)
    }

    /// 全局默认档。
    pub fn default_tier(&self) -> RetentionTier {
        self.default
    }

    /// 遍历 per-org 覆盖（审计 F11：boot 交叉校验「full 档 org 必须有 PII guardrail」用）。
    pub fn org_overrides(&self) -> impl Iterator<Item = (&str, RetentionTier)> {
        self.by_org.iter().map(|(k, v)| (k.as_str(), *v))
    }

    /// 派生一份新策略：在现有 per-org 覆盖上叠加/覆盖 `org → tier`（B4b 运行时热切用，clone 不动原策略，
    /// 默认档不变——默认档来自 env `FFLOCORE_RETENTION_DEFAULT_TIER`，运行期不可热切）。
    pub fn with_org_override(&self, org: &str, tier: RetentionTier) -> Self {
        let mut by_org = self.by_org.clone();
        by_org.insert(org.to_string(), tier);
        Self {
            default: self.default,
            by_org,
        }
    }

    /// 派生一份新策略：移除 `org` 的 per-org 覆盖（回落默认档）。删组织时清其 live 覆盖用——避免同 id 重建的
    /// 组织继承被删组织的旧档位（如 full）。幂等：无该覆盖则原样返回。默认档不变。
    pub fn without_org_override(&self, org: &str) -> Self {
        let mut by_org = self.by_org.clone();
        by_org.remove(org);
        Self {
            default: self.default,
            by_org,
        }
    }
}

/// relay 捕获的中立记录（content 字段仅 P3b.2 full 档入 S3 时填）。
#[derive(Debug, Clone)]
pub struct InferenceRecord {
    pub inference_id: String,
    pub trace_id: Option<String>,
    pub request_id: Option<String>,
    pub org_id: String,
    pub team_id: String,
    pub project_id: String,
    pub virtual_key_id: String,
    pub model: String,
    pub provider: Option<String>,
    pub finish_reason: String,
    pub streaming: bool,
    pub usage: IrUsage,
    pub latency_ms: Option<u64>,
    /// 首字延迟（毫秒）：**流式**从开流到**首个内容增量**（文本 / 推理 / 工具调用任一；空载荷不算）。
    /// 非流式恒 `None`——整份响应一次到达，没有「首字」这个时刻，写 0 或写成等于 `latency_ms` 都是假数据。
    /// 客户端中途断流时记**已观测到的真实值**；一个内容块都没到过 → `None`（缺失诚实）。
    pub ttft_ms: Option<u64>,
    pub route_decision: String,
    pub tier: RetentionTier,
    pub ts: chrono::DateTime<chrono::Utc>,
    /// P3b.2 full 档入 S3。
    pub request: Option<IrRequest>,
    /// P3b.2 full 档入 S3。
    pub response: Option<Vec<IrOutputItem>>,
    /// 审计 F11：捕获时 guardrail PII 脱敏是否**真实**生效（ingress 据 `GuardrailChain::redacts_pii`
    /// 填；无 guardrail 部署 = false）。持久化进 CH，reader 按行如实标注——绝不无条件声称已脱敏。
    pub redacted_at_capture: bool,
    /// P5.2b·F9.3.2 去重：归一化 prompt 的 SHA-256（小写 hex，存**哈希非内容**）。**摄入期**于 ingress
    /// 从 `ir` 算（全档可用、与仅 full 档填的 `request` 解耦，见 [`crate::fingerprint`]）。空串 = 摄入期未算
    /// （非 chat 记录 / 增列前旧行 DEFAULT ''）；去重 SQL 据空串排除。
    pub prompt_fingerprint: String,
    /// 客户端**会话** id（ingress 从 header + Responses body 采，已过白名单校验——不合规整条拒收、
    /// 绝不改写，见 `ingress::identity`）。同一 agent 会话的多次
    /// 请求共享此值 → per-session 归集的键。空串 = 该客户端没发会话身份 / 增列前旧行（DEFAULT ''）——
    /// **诚实缺失**：聚合时须 `session_id != ''` 排除，绝不把一批「没身份」的行聚成一个巨型假会话。
    pub session_id: String,
    /// 客户端**子代理**名（如 codex 的 `x-openai-subagent`）。空串 = 未采到 / 非子代理请求。
    pub subagent: String,
}

/// CH `inference_records` 的 JSONEachRow 行。字段顺序/名/类型对齐 DDL。
#[derive(Debug, Serialize)]
pub struct ChRow {
    pub org_id: String,
    /// ISO-8601 字符串（CH `date_time_input_format='best_effort'` 解析；不可裸 epoch 数字）。
    pub ts: String,
    pub trace_id: String,
    pub request_id: String,
    pub team_id: String,
    pub project_id: String,
    pub virtual_key_id: String,
    pub model: String,
    pub provider: String,
    pub finish_reason: String,
    pub streaming: u8,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub cached_tokens: u64,
    pub cache_write_tokens: u64,
    /// P3b.1 恒 `None`（权威成本在 PG 账本；缺价存 NULL 不伪造 0，守 P2b.1「NULL≠0」）。
    pub cost_usd: Option<f64>,
    pub latency_ms: Option<u64>,
    /// 首字延迟（毫秒）：**流式**从开流到**首个内容增量**（文本 / 推理 / 工具调用任一；空载荷不算）。
    /// 非流式恒 `None`——整份响应一次到达，没有「首字」这个时刻，写 0 或写成等于 `latency_ms` 都是假数据。
    /// 客户端中途断流时记**已观测到的真实值**；一个内容块都没到过 → `None`（缺失诚实）。
    pub ttft_ms: Option<u64>,
    pub route_decision: String,
    pub retention_tier: String,
    pub req_s3_key: String,
    pub resp_s3_key: String,
    pub thinking_s3_key: String,
    /// 审计 F11：bool → UInt8（0/1）。
    pub redacted_at_capture: u8,
    /// P5.2b·F9.3.2：归一化 prompt SHA-256（小写 hex / 空串=未算）。CH `String DEFAULT ''`。
    pub prompt_fingerprint: String,
    /// 客户端会话 id（空串=未采到）。CH `String DEFAULT ''`——与 trace_id/request_id 同列型：会话数
    /// 随时间无上界，**不可** LowCardinality（字典会退化成全表唯一值、反而更慢更占）。
    pub session_id: String,
    /// 客户端子代理名（空串=未采到）。CH `String DEFAULT ''`——同 `session_id`：值由客户端提供、
    /// 无白名单校验 ⇒ 基数无强制上界，不可 LowCardinality。
    pub subagent: String,
}

/// 把中立记录投影为 CH 行。`IrUsage.input_tokens` 已含 cached+cache_write，逐字段平移不二次相加。
pub fn build_ch_row(rec: &InferenceRecord) -> ChRow {
    ChRow {
        org_id: rec.org_id.clone(),
        ts: rec.ts.to_rfc3339(),
        trace_id: rec.trace_id.clone().unwrap_or_default(),
        request_id: rec.request_id.clone().unwrap_or_default(),
        team_id: rec.team_id.clone(),
        project_id: rec.project_id.clone(),
        virtual_key_id: rec.virtual_key_id.clone(),
        model: rec.model.clone(),
        provider: rec.provider.clone().unwrap_or_default(),
        finish_reason: rec.finish_reason.clone(),
        streaming: rec.streaming as u8,
        input_tokens: rec.usage.input_tokens,
        output_tokens: rec.usage.output_tokens,
        reasoning_tokens: rec.usage.reasoning_tokens,
        cached_tokens: rec.usage.cached_tokens,
        cache_write_tokens: rec.usage.cache_write_tokens,
        cost_usd: None,
        latency_ms: rec.latency_ms,
        ttft_ms: rec.ttft_ms,
        route_decision: rec.route_decision.clone(),
        retention_tier: rec.tier.as_str().to_string(),
        req_s3_key: String::new(),
        resp_s3_key: String::new(),
        thinking_s3_key: String::new(),
        redacted_at_capture: rec.redacted_at_capture as u8,
        // 摄入期已算（ingress 从 `ir`）→ 逐字平移；本投影**不**算指纹（`request` 仅 full 档填，在此算
        // 会让 metadata 档恒空、打破决策 A「全档可用」，见 [`crate::fingerprint`] 落点纪律）。
        prompt_fingerprint: rec.prompt_fingerprint.clone(),
        // 入口采集期已净化钳长（`ingress::identity`）→ 逐字平移，本投影不再加工。
        session_id: rec.session_id.clone(),
        subagent: rec.subagent.clone(),
    }
}

/// 测试夹具（单测共用：record / sink）。集成测试（`tests/`）自建记录、不用此 `#[cfg(test)]` 项。
#[cfg(test)]
pub(crate) fn sample_record(tier: RetentionTier) -> InferenceRecord {
    InferenceRecord {
        inference_id: "inf-1".into(),
        trace_id: Some("trace-abc".into()),
        request_id: None,
        org_id: "org-42".into(),
        team_id: "team-1".into(),
        project_id: "proj-1".into(),
        virtual_key_id: "vk-1".into(),
        model: "gpt-4o".into(),
        provider: None,
        finish_reason: "stop".into(),
        streaming: false,
        usage: IrUsage {
            input_tokens: 100,
            output_tokens: 20,
            reasoning_tokens: 0,
            cached_tokens: 10,
            cache_write_tokens: 0,
        },
        latency_ms: Some(1234),
        ttft_ms: None,
        route_decision: "gpt-4o".into(),
        tier,
        ts: chrono::DateTime::parse_from_rfc3339("2026-06-06T10:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc),
        request: None,
        response: None,
        redacted_at_capture: false,
        prompt_fingerprint: "fp-sample".into(),
        session_id: "sess-sample".into(),
        subagent: "reviewer".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ch_row_serializes_metadata_with_empty_s3_keys_and_null_cost() {
        let row = build_ch_row(&sample_record(RetentionTier::Metadata));
        let json: serde_json::Value = serde_json::to_value(&row).unwrap();
        assert_eq!(json["org_id"], "org-42");
        assert_eq!(json["trace_id"], "trace-abc");
        assert_eq!(json["retention_tier"], "metadata");
        assert_eq!(json["streaming"], 0); // bool -> UInt8
        assert_eq!(json["input_tokens"], 100);
        assert_eq!(json["req_s3_key"], ""); // metadata 档无 S3 引用
        assert!(json["cost_usd"].is_null()); // 缺价 NULL 不伪造 0
        assert_eq!(json["request_id"], ""); // None -> ""
        // ts 必须是 CH 可解析的字符串（ISO-8601），不可是裸 epoch 数字。
        assert!(json["ts"].as_str().unwrap().starts_with("2026-06-06"));
        assert_eq!(json["redacted_at_capture"], 0, "默认夹具未脱敏 → 0");
        // P5.2b·F9.3.2：摄入期指纹逐字平移进行（metadata 档也有，不依赖 full 档 request）。
        assert_eq!(json["prompt_fingerprint"], "fp-sample");
    }

    /// 审计 F11：写侧把捕获时的真实脱敏态持久化进行（bool → UInt8 0/1），reader 据此如实标注。
    #[test]
    fn ch_row_persists_real_redacted_at_capture() {
        let mut rec = sample_record(RetentionTier::Full);
        rec.redacted_at_capture = true;
        let json: serde_json::Value = serde_json::to_value(build_ch_row(&rec)).unwrap();
        assert_eq!(json["redacted_at_capture"], 1, "guardrail 生效 → 1");

        rec.redacted_at_capture = false;
        let json: serde_json::Value = serde_json::to_value(build_ch_row(&rec)).unwrap();
        assert_eq!(json["redacted_at_capture"], 0, "无 guardrail → 0（诚实）");
    }

    #[test]
    fn tier_as_str_is_serde_lowercase_exhaustive() {
        assert_eq!(RetentionTier::Off.as_str(), "off");
        assert_eq!(RetentionTier::Metadata.as_str(), "metadata");
        assert_eq!(RetentionTier::Full.as_str(), "full");
    }

    #[test]
    fn tier_parse_roundtrips_case_insensitive_and_rejects_unknown() {
        assert_eq!(RetentionTier::parse("off"), Some(RetentionTier::Off));
        assert_eq!(
            RetentionTier::parse(" Metadata "),
            Some(RetentionTier::Metadata)
        );
        assert_eq!(RetentionTier::parse("FULL"), Some(RetentionTier::Full));
        assert_eq!(
            RetentionTier::parse("ful"),
            None,
            "拼错应 None（调用方 fail-fast）"
        );
        assert_eq!(RetentionTier::parse(""), None);
    }

    #[test]
    fn tier_policy_resolves_override_else_default() {
        let mut by_org = std::collections::HashMap::new();
        by_org.insert("acme".to_string(), RetentionTier::Full);
        by_org.insert("ghost".to_string(), RetentionTier::Off);
        let policy = RetentionTierPolicy::new(RetentionTier::Metadata, by_org);
        assert_eq!(policy.resolve("acme"), RetentionTier::Full, "命中覆盖");
        assert_eq!(policy.resolve("ghost"), RetentionTier::Off, "命中 off 覆盖");
        assert_eq!(
            policy.resolve("unknown"),
            RetentionTier::Metadata,
            "未命中→默认"
        );
        assert_eq!(policy.default_tier(), RetentionTier::Metadata);
    }

    #[test]
    fn tier_policy_uniform_is_all_default() {
        let policy = RetentionTierPolicy::uniform(RetentionTier::Full);
        assert_eq!(policy.resolve("anyone"), RetentionTier::Full);
    }

    #[test]
    fn with_org_override_adds_or_replaces_keeping_default() {
        let base = RetentionTierPolicy::uniform(RetentionTier::Metadata);
        // 新增覆盖：原策略不动（clone 语义），默认档保留。
        let derived = base.with_org_override("acme", RetentionTier::Full);
        assert_eq!(derived.resolve("acme"), RetentionTier::Full, "新增覆盖生效");
        assert_eq!(
            derived.resolve("other"),
            RetentionTier::Metadata,
            "默认档保留"
        );
        assert_eq!(
            base.resolve("acme"),
            RetentionTier::Metadata,
            "原策略不被改（clone）"
        );
        // 覆盖既有 org：替换为新档。
        let replaced = derived.with_org_override("acme", RetentionTier::Off);
        assert_eq!(replaced.resolve("acme"), RetentionTier::Off, "替换既有覆盖");
    }

    #[test]
    fn without_org_override_removes_falls_back_to_default() {
        let base = RetentionTierPolicy::uniform(RetentionTier::Metadata)
            .with_org_override("acme", RetentionTier::Full)
            .with_org_override("globex", RetentionTier::Off);
        // 移除 acme 覆盖：回落默认档；他 org 覆盖保留；原策略不动（clone）。
        let derived = base.without_org_override("acme");
        assert_eq!(
            derived.resolve("acme"),
            RetentionTier::Metadata,
            "移除后回落默认档（删组织后同 id 重建不继承旧 full）"
        );
        assert_eq!(
            derived.resolve("globex"),
            RetentionTier::Off,
            "他 org 覆盖保留"
        );
        assert_eq!(
            base.resolve("acme"),
            RetentionTier::Full,
            "原策略不被改（clone）"
        );
        // 幂等：移除不存在的覆盖原样返回。
        let noop = derived.without_org_override("acme");
        assert_eq!(noop.resolve("acme"), RetentionTier::Metadata);
    }
}
