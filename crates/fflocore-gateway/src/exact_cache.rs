//! L0 全 prompt 精确指纹缓存 fast-path（ADR 0019 D2 / Phase 1）。
//!
//! **这不是语义缓存**（GPTCache Exact Match vs Similar Search 两种独立策略）：ingress 热路径据**整个请求**
//! 的无损哈希算键，Redis `O(1)` 查 → 命中直接返缓存响应、miss 透传后按 TTL 写回。pilot 两轮实测对 agent
//! 流量命中 24–35%、**FP=0**（精确去重，非相似匹配）；Phase 0 FFLO 2438 行复现 29.4%。
//!
//! ## 缓存键（ADR 0019 D2 ⚠️：**无损**整 IR 哈希，绝不复用 `prompt_fingerprint`）
//! 键 = `xc:{org_id}:{SHA-256(org + route_model + anthropic_beta + 整个 IrRequest)}`。**故意不用**
//! [`fflocore_retention::prompt_fingerprint`]——它为去重**报告**刻意折叠空白（`"a b"` 与 `"a  b"` 同指纹）、
//! 又刻意排除 model / 采样 / response_format / 工具定义，对**精确响应缓存**全是 FP 源（codex 复审 P1）。本键
//! 改为对**整个归一化请求**做无损 serde 序列化后哈希 → 覆盖 instructions + input（含空白）+ 采样 + format +
//! tools + tool_choice + previous_response_id + extensions，并额外纳入：
//!
//! - **`route_model`**（路由目标，含协议原生变体 `model#anthropic`）——native vs chat-翻译线路影响上游响应（codex P2）；
//! - **`anthropic_beta`**——beta 特性改变模型行为（codex P2）；
//! - **`org_id`**——同时入可读前缀与哈希（ADR 0019 D6：跨租户结构性零命中）。
//!
//! → 命中必是**逐字节相同**的请求（FP 恒=0），不再有空白折叠 / 缺判别维度的误命中。
//!
//! ## 缓存范围（[`is_cacheable`]）
//! **非流式请求即缓存**（J 2026-06-24 拍「放宽 temp 闸」）。键已含全采样参数 → 不同温度/采样绝不串键，
//! **FP 恒=0**（命中必是逐字节相同的请求）。取舍：相同的 `temperature>0` 请求命中同一条会返**同一个**样本
//! （牺牲采样多样性换更高命中率）；opt-in 该缓存的 org 接受此取舍——要每次新样本应改变输入或走流式。
//! 流式请求不走本路径（[`is_cacheable`] 亦拒；流式响应缓存另需缓存 chunk 流，本期不做）。
//!
//! ## PII 安全（与 retention 同构、可证明无跨请求泄漏）
//! 缓存值 = **surrogate 态**响应（guardrail `restore` 之前；同 retention snapshot）；命中时由 ingress 用
//! **当前请求**的 guardrail 上下文 `restore`。surrogate 句柄 `[[PII:label:seq]]` 按位置确定性赋号
//! （[`fflocore_guardrail`]），故两个结构相同、仅 PII 值不同的请求脱敏后字节一致 → 同指纹、同位置句柄；
//! 命中方 `restore` 只把句柄换成**自己**的 PII，绝不泄漏他人 PII。

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use fflocore_ir::{IrRequest, IrResponse};
use fflocore_observability::names;
use serde::Serialize;

/// 该请求是否可被 L0 缓存：**非流式即可**（键含全采样参数 → 不同温度/采样绝不串键，FP 恒=0）。
///
/// J 2026-06-24 拍「放宽 temp 闸」：键已区分采样，故缓存所有非流式请求；代价是相同的 `temperature>0`
/// 请求命中同一条会返同一个样本（opt-in org 接受此取舍换更高命中率，见模块级文档「缓存范围」）。
/// `run_inference` 本就只处理非流式，`!stream` 亦为纵深防御（流式响应缓存另需缓存 chunk 流，本期不做）。
pub fn is_cacheable(ir: &IrRequest) -> bool {
    !ir.stream
}

/// L0 缓存键的可序列化视图：org + 线路（`route_model`，含 `#proto` 变体）+ anthropic-beta + **整个 IR**。
/// 无损 serde 序列化覆盖一切影响响应的输入 → 命中必是逐字节相同请求（FP 恒=0）。
/// **绝不复用** `prompt_fingerprint`（折叠空白 + 缺判别维度，对精确缓存是 FP 源；codex 复审 P1）。
#[derive(Serialize)]
struct KeyView<'a> {
    /// 跨租户结构性零命中（ADR 0019 D6）：org 入哈希（且入可读前缀）。
    org: &'a str,
    /// 路由目标（含协议原生变体 `model#anthropic`；codex P2：线路影响上游请求/响应）。
    route_model: &'a str,
    /// 透传的 `anthropic-beta` 白名单 token（codex P2：beta 特性改变模型行为）。
    anthropic_beta: &'a [String],
    /// 整个归一化请求（instructions + input + 采样 + format + tools + tool_choice +
    /// previous_response_id + extensions），**无损**序列化（含空白，不折叠）。
    ir: &'a IrRequest,
}

/// 算 L0 缓存键 `xc:{org_id}:{无损哈希}`（ADR 0019 D2）。哈希 = SHA-256，输入串接 org、route_model、
/// anthropic_beta、整个 IrRequest 的无损 serde 序列化；`org_id` 入可读前缀 **与** 哈希双保险（D6 跨租户零命中）。
/// serde 序列化对同一请求确定（工作区启用 `preserve_order`，`Value` 保留 wire 键序）。
pub fn cache_key(
    org_id: &str,
    route_model: &str,
    anthropic_beta: &[String],
    ir: &IrRequest,
) -> String {
    let view = KeyView {
        org: org_id,
        route_model,
        anthropic_beta,
        ir,
    };
    // PERF：把无损 serde **直接流进** SHA-256，免为整个 IR 落地一个中间 String（agent 大 prompt 尤甚）。
    // 与旧 `hash_key(&to_string(view))` **逐字节等价**（`to_writer` 与 `to_string` 产出相同字节、同一
    // SHA-256 小写 hex）→ 缓存键不变、零失效。序列化实质不可失败（借用视图 + `Value`）；失败仅得部分/空
    // 输入哈希（防御性，不 panic 热路径）。
    let digest = sha256_hex_of_serialized(&view);
    format!("xc:{org_id}:{digest}")
}

/// 把可序列化视图无损 serde **流式**喂给 SHA-256，返回小写十六进制摘要——与
/// [`fflocore_tenancy::hash_key`] 对同一字节序列的输出逐字节一致，但免落地中间 `String`。
fn sha256_hex_of_serialized<T: Serialize>(value: &T) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;
    struct HashWriter(Sha256);
    impl std::io::Write for HashWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.update(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut hw = HashWriter(Sha256::new());
    let _ = serde_json::to_writer(&mut hw, value);
    hw.0.finalize()
        .iter()
        .fold(String::with_capacity(64), |mut acc, b| {
            let _ = write!(acc, "{b:02x}");
            acc
        })
}

/// L0 精确缓存闸（AppState 持 `Option<Arc<dyn ExactCache>>`）。get/put 失败一律 fail-open（当 miss /
/// 静默跳过写）——缓存是优化，绝不因 Redis 抖动拖垮请求。
#[async_trait]
pub trait ExactCache: Send + Sync {
    /// 该 org 是否显式 opt-in L0 缓存。
    fn is_opted_in(&self, org_id: &str) -> bool;
    /// 缓存条目 TTL（秒，写回用）。
    fn ttl_secs(&self) -> u64;
    /// opt-in org 集（升序，仅供内省端点）。
    fn opted_in_orgs(&self) -> Vec<String>;
    /// 子系统是否降级（最近一次 Redis 操作失败）。仅内省/健康用。
    fn degraded(&self) -> bool;
    /// 查缓存。命中返 surrogate 态响应（调用方据当前请求 guardrail `restore`）；miss / 失败 → `None`。
    async fn get(&self, key: &str) -> Option<IrResponse>;
    /// 写回 surrogate 态响应（`SET key json EX ttl`）。失败仅 warn（fail-open）。
    async fn put(&self, key: &str, resp: &IrResponse, ttl_secs: u64);
    /// 按 org 前缀失效全部条目（审计 2026-09-23 F-03）：键形 `xc:{org}:{sha256}`，org 已双重入键，
    /// 前缀清扫安全（不误伤他 org）。GDPR 擦除 / 删组织成功后调用——否则被「擦除」的内容在 TTL 内
    /// 仍可被同 org 相同确定性请求命中返回（擦除回执与实际可观测行为不一致）。
    /// 失败仅 warn（fail-open：缓存是优化，但调用方应在回执/审计注明缓存未清）。
    async fn purge_org(&self, _org_id: &str) {}
}

/// Redis 后端 L0 缓存（独立 `ConnectionManager`，与限流/自适应闸不共享句柄）。
pub struct RedisExactCache {
    conn: redis::aio::ConnectionManager,
    opted_in: HashSet<String>,
    ttl_secs: u64,
    degraded: Arc<AtomicBool>,
}

impl RedisExactCache {
    /// 构造：opt-in org 集 + 条目 TTL。
    pub fn new(
        conn: redis::aio::ConnectionManager,
        orgs: impl IntoIterator<Item = String>,
        ttl_secs: u64,
    ) -> Self {
        Self {
            conn,
            opted_in: orgs.into_iter().collect(),
            ttl_secs,
            degraded: Arc::new(AtomicBool::new(false)),
        }
    }
}

#[async_trait]
impl ExactCache for RedisExactCache {
    fn is_opted_in(&self, org_id: &str) -> bool {
        self.opted_in.contains(org_id)
    }

    fn ttl_secs(&self) -> u64 {
        self.ttl_secs
    }

    fn opted_in_orgs(&self) -> Vec<String> {
        let mut v: Vec<String> = self.opted_in.iter().cloned().collect();
        v.sort();
        v
    }

    fn degraded(&self) -> bool {
        self.degraded.load(Ordering::Relaxed)
    }

    async fn get(&self, key: &str) -> Option<IrResponse> {
        let mut conn = self.conn.clone();
        let res: redis::RedisResult<Option<String>> =
            redis::cmd("GET").arg(key).query_async(&mut conn).await;
        match res {
            Ok(payload) => {
                self.degraded.store(false, Ordering::Relaxed);
                // 反序列化失败（如旧/损坏条目）→ 当 miss（不 panic、不返坏响应）。
                payload.and_then(|s| serde_json::from_str::<IrResponse>(&s).ok())
            }
            Err(e) => {
                self.degraded.store(true, Ordering::Relaxed);
                tracing::warn!(error = %e, "L0 精确缓存 GET 失败（fail-open，当 miss）");
                None
            }
        }
    }

    async fn put(&self, key: &str, resp: &IrResponse, ttl_secs: u64) {
        let payload = match serde_json::to_string(resp) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(error = %e, "L0 精确缓存响应序列化失败（跳过写回）");
                return;
            }
        };
        let mut conn = self.conn.clone();
        let res: redis::RedisResult<()> = redis::cmd("SET")
            .arg(key)
            .arg(payload)
            .arg("EX")
            .arg(ttl_secs)
            .query_async(&mut conn)
            .await;
        match res {
            Ok(()) => {
                self.degraded.store(false, Ordering::Relaxed);
                metrics::counter!(names::EXACT_CACHE_STORES_TOTAL).increment(1);
            }
            Err(e) => {
                self.degraded.store(true, Ordering::Relaxed);
                tracing::warn!(error = %e, "L0 精确缓存 SET 失败（fail-open，本次不写回）");
            }
        }
    }

    /// 审计 2026-09-23 F-03：按 `xc:{org}:*` 前缀 SCAN + 批量 DEL。SCAN（游标分页）而非 KEYS——
    /// 不阻塞 Redis 单线程；批 200 一 DEL。失败置 degraded + warn（fail-open），调用方回执注明。
    async fn purge_org(&self, org_id: &str) {
        if org_id.contains(':') || org_id.contains('*') || org_id.is_empty() {
            // 键形 `xc:{org}:{hash}`——org 含分隔符会让前缀匹配歧义（如 org "a:b" 前缀同时命中
            // 键 `xc:a:b:…` 的两种切分）。这类 org 本不该存在（见 F-09 slug 约束），保守拒清并留痕。
            tracing::warn!(org = %org_id, "purge_org 拒绝含歧义字符的 org id（缓存未清，须人工按前缀核查）");
            return;
        }
        let pattern = format!("xc:{org_id}:*");
        let mut conn = self.conn.clone();
        let mut cursor: u64 = 0;
        let mut purged: u64 = 0;
        loop {
            let (next, keys): (u64, Vec<String>) = match redis::cmd("SCAN")
                .arg(cursor)
                .arg("MATCH")
                .arg(&pattern)
                .arg("COUNT")
                .arg(500)
                .query_async(&mut conn)
                .await
            {
                Ok(pair) => pair,
                Err(e) => {
                    self.degraded.store(true, Ordering::Relaxed);
                    tracing::warn!(error = %e, org = %org_id, "L0 精确缓存 purge_org SCAN 失败（fail-open，缓存未清）");
                    return;
                }
            };
            if !keys.is_empty() {
                let mut del = redis::cmd("DEL");
                for k in &keys {
                    del.arg(k);
                }
                match del.query_async::<u64>(&mut conn).await {
                    Ok(n) => purged += n,
                    Err(e) => {
                        self.degraded.store(true, Ordering::Relaxed);
                        tracing::warn!(error = %e, org = %org_id, "L0 精确缓存 purge_org DEL 失败（fail-open，缓存未清）");
                        return;
                    }
                }
            }
            cursor = next;
            if cursor == 0 {
                break;
            }
        }
        self.degraded.store(false, Ordering::Relaxed);
        metrics::counter!(names::EXACT_CACHE_PURGES_TOTAL).increment(purged);
        tracing::info!(org = %org_id, purged, "L0 精确缓存已按 org 前缀清空");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fflocore_ir::{
        FinishReason, IrContentPart, IrInputItem, IrOutputItem, IrTool, IrUsage, ResponseFormat,
        Role, SamplingParams,
    };
    use serde_json::json;

    fn user_req(text: &str) -> IrRequest {
        IrRequest {
            input: vec![IrInputItem::Message {
                role: Role::User,
                content: vec![IrContentPart::Text { text: text.into() }],
            }],
            sampling: SamplingParams {
                temperature: Some(0.0),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// 常用键计算捷径（无 anthropic-beta；route_model = model）。
    fn key(org: &str, model: &str, ir: &IrRequest) -> String {
        cache_key(org, model, &[], ir)
    }

    #[test]
    fn cacheable_for_any_nonstreaming() {
        // J 拍「放宽 temp 闸」：键含采样 → 任意非流式请求可缓存（temp=0 / temp>0 / None 皆可）。
        let mut r = user_req("hi");
        assert!(is_cacheable(&r), "temperature=0 非流式可缓存");

        r.sampling.temperature = Some(0.7);
        assert!(
            is_cacheable(&r),
            "temperature>0 也缓存（键含采样不串；接受同请求返同条）"
        );

        r.sampling.temperature = None;
        assert!(is_cacheable(&r), "temperature 缺省也缓存");

        r.stream = true;
        assert!(!is_cacheable(&r), "流式不走 L0（唯一排除项）");
    }

    #[test]
    fn key_is_deterministic_and_org_prefixed() {
        let r = user_req("hello world");
        let a = key("FFLO", "gpt-4o", &r);
        assert_eq!(a, key("FFLO", "gpt-4o", &r), "确定性：同输入同键");
        assert!(a.starts_with("xc:FFLO:"), "org_id 入可读前缀（D6）");
    }

    /// PERF-6 护栏：`cache_key` 现走流式 [`sha256_hex_of_serialized`]，须与旧
    /// `hash_key(&to_string(view))` **逐字节等价** → 换实现不动任何缓存键、零失效、命中率不变。
    #[test]
    fn streamed_hash_matches_legacy_to_string_hash() {
        let mut r = user_req("hello 世界 with  double  spaces");
        r.instructions = Some("system prompt".into());
        let view = KeyView {
            org: "FFLO",
            route_model: "gpt-4o#anthropic",
            anthropic_beta: &["context-1m-2025-08-07".to_string()],
            ir: &r,
        };
        let legacy = fflocore_tenancy::hash_key(&serde_json::to_string(&view).unwrap());
        assert_eq!(
            sha256_hex_of_serialized(&view),
            legacy,
            "流式哈希须与旧 to_string 哈希逐字节一致（否则缓存键漂移、命中率归零）"
        );
    }

    #[test]
    fn key_differs_across_orgs() {
        let r = user_req("same prompt");
        assert_ne!(
            key("orgA", "gpt-4o", &r),
            key("orgB", "gpt-4o", &r),
            "跨租户绝不命中（D6）：org 入键"
        );
    }

    #[test]
    fn key_differs_across_models() {
        let r = user_req("same prompt");
        assert_ne!(
            key("FFLO", "gpt-4o", &r),
            key("FFLO", "claude-opus", &r),
            "route_model 入键（异模型异答案）"
        );
    }

    #[test]
    fn key_differs_on_prompt_content() {
        assert_ne!(
            key("FFLO", "m", &user_req("hello")),
            key("FFLO", "m", &user_req("goodbye")),
        );
    }

    /// codex 复审 P1 核心用例：键须**无损**——空白差异绝不串键（`prompt_fingerprint` 会折叠空白故不可用）。
    #[test]
    fn key_is_lossless_whitespace_sensitive() {
        assert_ne!(
            key("FFLO", "m", &user_req("hello world")),
            key("FFLO", "m", &user_req("hello   world")),
            "无损键：空白差异异键（不折叠，区别于去重指纹）"
        );
    }

    /// codex 复审 P2：route_model（含 `#proto` 线变体）入键——native vs 翻译线路异键。
    #[test]
    fn key_differs_on_route_model_variant() {
        let r = user_req("q");
        assert_ne!(
            cache_key("FFLO", "claude-opus", &[], &r),
            cache_key("FFLO", "claude-opus#anthropic", &[], &r),
            "原生变体 vs 基名线路异键"
        );
    }

    /// codex 复审 P2：anthropic-beta 透传入键——异 beta 头异键（beta 改变模型行为）。
    #[test]
    fn key_differs_on_anthropic_beta() {
        let r = user_req("q");
        assert_ne!(
            cache_key("FFLO", "claude-opus", &[], &r),
            cache_key("FFLO", "claude-opus", &["beta-feature-1".to_string()], &r),
            "异 anthropic-beta 头异键"
        );
    }

    /// 同 prompt **异采样参数**绝不串键（否则 temperature>0 返同条 / max_tokens 不同截断错）。
    #[test]
    fn key_differs_on_sampling_and_format_and_max_tokens() {
        let base = user_req("q");

        let mut hot = base.clone();
        hot.sampling.temperature = Some(0.9);
        assert_ne!(
            key("FFLO", "m", &base),
            key("FFLO", "m", &hot),
            "异 temperature 异键"
        );

        let mut capped = base.clone();
        capped.sampling.max_tokens = Some(16);
        assert_ne!(
            key("FFLO", "m", &base),
            key("FFLO", "m", &capped),
            "异 max_tokens 异键（截断不同）"
        );

        let mut jsonfmt = base.clone();
        jsonfmt.response_format = ResponseFormat::JsonObject;
        assert_ne!(
            key("FFLO", "m", &base),
            key("FFLO", "m", &jsonfmt),
            "异 response_format 异键"
        );
    }

    /// 工具定义影响响应（有工具 → 可能 tool_call）→ 须入键。
    #[test]
    fn key_differs_on_tools() {
        let base = user_req("compute");
        let mut with_tool = base.clone();
        with_tool.tools = vec![IrTool {
            name: "calc".into(),
            description: None,
            parameters: json!({"type": "object"}),
            strict: false,
        }];
        assert_ne!(
            key("FFLO", "m", &base),
            key("FFLO", "m", &with_tool),
            "异工具集异键"
        );
    }

    /// previous_response_id 锚定服务端会话状态（同 input 异 anchor → 异上下文）→ 须入键。
    #[test]
    fn key_differs_on_previous_response_id() {
        let base = user_req("continue");
        let mut anchored = base.clone();
        anchored.previous_response_id = Some("resp_123".into());
        assert_ne!(key("FFLO", "m", &base), key("FFLO", "m", &anchored));
    }

    /// 键形态：`xc:{org}:{64-hex 无损哈希}`（两段哈希合一）。
    #[test]
    fn key_shape() {
        let k = key("FFLO", "m", &user_req("x"));
        let parts: Vec<&str> = k.split(':').collect();
        assert_eq!(parts.len(), 3, "xc:org:hash 三段");
        assert_eq!(parts[0], "xc");
        assert_eq!(parts[1], "FFLO");
        assert_eq!(parts[2].len(), 64, "无损哈希 = 64-hex SHA-256");
    }

    /// 触库 e2e（需本地 Redis，`FFLOCORE_REDIS_URL` 或默认 `redis://127.0.0.1:6379`）：真 Redis put→get
    /// 往返保真 + 异 temperature / 异 org 异键 miss——ADR 0019 Phase 1 落地清单要求的「同 prompt 异
    /// temperature 不串」用例。`cargo test -p fflocore-gateway -- --ignored exact_cache`。
    #[tokio::test]
    #[ignore = "需本地 Redis；cargo test -- --ignored"]
    async fn redis_roundtrip_and_key_isolation() {
        let url = std::env::var("FFLOCORE_REDIS_URL")
            .unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
        let client = redis::Client::open(url).expect("redis url 合法");
        let conn = redis::aio::ConnectionManager::new(client)
            .await
            .expect("本地 Redis 可连");
        let cache = RedisExactCache::new(conn, ["FFLO".to_string()], 60);

        assert!(cache.is_opted_in("FFLO"));
        assert!(!cache.is_opted_in("other"));
        assert_eq!(cache.ttl_secs(), 60);

        let det = user_req("e2e roundtrip prompt"); // temperature=0
        assert!(is_cacheable(&det));
        let det_key = key("FFLO", "gpt-4o", &det);

        let resp = IrResponse {
            id: "infer_e2e_1".into(),
            output: vec![IrOutputItem::Message {
                role: Role::Assistant,
                content: vec![IrContentPart::Text {
                    text: "cached answer".into(),
                }],
            }],
            usage: IrUsage::default(),
            finish_reason: FinishReason::Stop,
            served_by: None,
            served_model: None,
        };
        cache.put(&det_key, &resp, 60).await;
        let got = cache.get(&det_key).await.expect("写回后应命中");
        assert_eq!(got, resp, "往返保真（id/output/usage/finish 全等）");

        // 异 temperature（0.9）→ 异键 → miss（即便同 prompt 的 temp=0 已缓存）。
        let mut hot = det.clone();
        hot.sampling.temperature = Some(0.9);
        let hot_key = key("FFLO", "gpt-4o", &hot);
        assert_ne!(det_key, hot_key);
        assert!(
            cache.get(&hot_key).await.is_none(),
            "同 prompt 异 temperature 不串：异键 miss"
        );

        // 异 org → 异键 → miss（ADR 0019 D6 跨租户隔离）。
        let other_key = key("other", "gpt-4o", &det);
        assert!(
            cache.get(&other_key).await.is_none(),
            "跨租户绝不命中：org 入键"
        );
    }
}
