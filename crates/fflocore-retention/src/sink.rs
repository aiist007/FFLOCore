//! 留存 sink 抽象 + 生产实现。
//!
//! [`RetentionSink`] 旁路语义：`record` fire-and-forget（无 `Result`），写失败仅 `warn!`。
//! 镜像 `fflocore_metering::MeteringSink`（archetype A），**非** `AuditSink`（archetype B，返 Result 可阻断）。
//!
//! 批量策略（ADR 0003 D2）：P3b.1 首切以 CH 服务端 `async_insert` 批量为主、客户端单条直写
//! （一 record 一 POST，仿 metering per-record 写）；客户端内存缓冲为后续优化。
//!
//! 分级档位（P3b.2）：`off`=不落；`metadata`=仅 CH 元数据；`full`=CH 元数据 + req/resp/thinking 入 S3、
//! CH 存引用 key。档位由 [`RetentionSink::resolve_tier`] 按 org 解析（ingress 据此 gate 内容捕获）；
//! S3 抖动 → warn 降级，**仍落** CH metadata 行（不因冷存抖动丢整条元数据）。

use std::sync::Arc;

use arc_swap::ArcSwap;
use async_trait::async_trait;
use fflocore_ir::IrOutputItem;
use fflocore_observability::names;

use crate::clickhouse::ClickHouseClient;
use crate::record::{InferenceRecord, RetentionTier, RetentionTierPolicy, build_ch_row};
use crate::s3::S3Client;

/// F7/G8：记一次留存 sink 失败（fire-and-forget 旁路写丢失从「仅 warn」升格为可观测）。
/// `reason` 为有界闭集（write/serialize/s3_upload/s3_serialize）；**绝不**带 inference_id/org 高基数维。
fn sink_failure(reason: &'static str) {
    metrics::counter!(
        names::SINK_FAILURES_TOTAL,
        names::L_SINK => "retention",
        names::L_REASON => reason,
    )
    .increment(1);
}

/// 旁路 sink：fire-and-forget（无 `Result`）。gateway 经 `dyn` 注入；离线可 mock。
#[async_trait]
pub trait RetentionSink: Send + Sync {
    /// 落一条推理留存记录（off 档跳过、写失败仅 warn）。
    async fn record(&self, rec: InferenceRecord);

    /// 解析目标 org 的留存档位（ingress 据此决定是否旁路捕获 full 内容）。
    /// 默认 `metadata`——mock / 测试 sink 无需覆盖即得「只落元数据」语义。
    fn resolve_tier(&self, _org: &str) -> RetentionTier {
        RetentionTier::Metadata
    }

    /// B4b 运行时热切：原子换上新档位策略（对**新请求**即时生效，在途请求持旧 Arc 不打断）。
    /// 默认 **no-op**——mock / 不支持热切的 sink 静默忽略（控制面据 [`tier_policy_snapshot`] 是否 `Some`
    /// 判断「该 sink 是否真正换了档」）。
    fn swap_tier_policy(&self, _policy: RetentionTierPolicy) {}

    /// B4b：取当前生效档位策略的快照（控制面据此算 from→to 审计、派生新策略、刷新只读视图）。
    /// 默认 `None`——mock / 不持档位策略的 sink 返 None（控制面据此回落 boot 快照）。
    fn tier_policy_snapshot(&self) -> Option<RetentionTierPolicy> {
        None
    }
}

/// 生产实现：per-record 直写 CH（`INSERT JSONEachRow`）；full 档先把大对象入 S3 再落 CH 引用。
/// 失败仅 warn（对内最终一致）。
pub struct DbRetentionSink {
    ch: Arc<ClickHouseClient>,
    /// full 档大对象冷存（`None` = 未配 S3，full 档降级为 metadata）。
    s3: Option<Arc<S3Client>>,
    /// per-tenant 档位策略（默认 `uniform(metadata)`）。B4b：包 [`ArcSwap`] 以支持运行时热切——
    /// `resolve_tier` 读 `load()`、控制面 `swap_tier_policy` 一次性 `store` 换上，新请求即时生效。
    tier_policy: ArcSwap<RetentionTierPolicy>,
}

impl DbRetentionSink {
    /// 仅 CH（无 S3、全租户 metadata 档）。S3 / 档位策略经 [`with_s3`](Self::with_s3) /
    /// [`with_tier_policy`](Self::with_tier_policy) 叠加。
    pub fn new(ch: Arc<ClickHouseClient>) -> Self {
        Self {
            ch,
            s3: None,
            tier_policy: ArcSwap::from_pointee(RetentionTierPolicy::uniform(
                RetentionTier::Metadata,
            )),
        }
    }

    /// 叠加 S3 客户端（full 档大对象冷存）。
    pub fn with_s3(mut self, s3: Arc<S3Client>) -> Self {
        self.s3 = Some(s3);
        self
    }

    /// 叠加 per-tenant 档位策略。
    pub fn with_tier_policy(self, policy: RetentionTierPolicy) -> Self {
        self.tier_policy.store(Arc::new(policy));
        self
    }
}

/// 把 trace/inference id 净化为安全的 S3 key 段（审计 MED #5/#6）：仅保留 `[A-Za-z0-9_-]`，其余（含 `.`、
/// `/`、`\`）映射为 `_`——既去掉路径分隔符也杜绝 `..` 段，使任何客户端供给的 trace_id 都无法逃出 `{org}/`
/// 前缀。空串兜底为 `_`（不产生空 key 段）。
/// （审计 2026-09-23 F-06 改 pub(crate)：gdpr.rs 擦除兜底扫描复用同一净化规则，写读两侧口径绝不漂移。）
pub(crate) fn sanitize_key_segment(s: &str) -> String {
    let out: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() { "_".to_string() } else { out }
}

/// 生成内容对象的唯一段：同一 trace 可包含多次推理，故 trace 存在时还须带 inference id。
fn s3_content_key_segment(trace_id: Option<&str>, inference_id: &str) -> String {
    let inference = sanitize_key_segment(inference_id);
    match trace_id.filter(|s| !s.is_empty()) {
        Some(trace) => format!("{}__{inference}", sanitize_key_segment(trace)),
        None => inference,
    }
}

/// full 档：把 request / response / thinking 序列化上传 S3，返回 `(req_key, resp_key, thinking_key)`。
/// 任一上传 / 序列化失败 → warn + 该 key 留空（降级，不丢整条 CH 元数据）。无内容的项 → 该 key 空。
///
/// S3 key 布局（ADR 0003 D5）：`<org>/<YYYY>/<MM>/<DD>/<trace__inference_id>/{request,response,thinking}.json`；
/// 无 trace 时退回 inference id。org 前缀利 GDPR 按租户批删；唯一段使同 trace 下多次推理不互相覆盖。
/// thinking = response 里的 `Reasoning` 节点（加密/签名块原样存，不解密）。
/// 返回 `((req_key, resp_key, thinking_key), complete)`：`complete=false` ⟺ **某应有对象上传失败**
/// （源 present 但 put 返空）。区别「源本就 None」（合法缺省、不破坏完整性）。调用方据此把「部分成功」
/// 的 full 档降级 metadata，不声称 full 却缺可取对象（§4 P2，扩展自 codex P2 的「全失败降级」）。
async fn upload_full_objects(
    s3: &S3Client,
    rec: &InferenceRecord,
) -> ((String, String, String), bool) {
    let seg = s3_content_key_segment(rec.trace_id.as_deref(), &rec.inference_id);
    // 审计 MED #5：trace_id / inference_id 未净化会把 `../`、`/` 带进对象 key，
    // 在文件系统型 S3 上回溯目录逃出 `{org}/` 前缀 → 破坏租户隔离与 GDPR 按租户删。净化后才拼 key。
    let prefix = format!("{}/{}/{}", rec.org_id, rec.ts.format("%Y/%m/%d"), seg);

    // 单个对象上传：序列化 → put；失败 warn 返空串。
    async fn put_json<T: serde::Serialize>(
        s3: &S3Client,
        key: String,
        value: &T,
        what: &str,
        inference_id: &str,
    ) -> String {
        match serde_json::to_vec(value) {
            Ok(body) => match s3.put(&key, body, "application/json").await {
                Ok(()) => key,
                Err(e) => {
                    tracing::warn!(error = %e, inference_id = %inference_id, "{what} 入 S3 失败，降级（CH 元数据仍落）");
                    sink_failure("s3_upload"); // F7/G8：full 大对象冷存失败可观测（元数据仍落、内容丢）
                    String::new()
                }
            },
            Err(e) => {
                tracing::warn!(error = %e, inference_id = %inference_id, "{what} 序列化失败，跳过 S3");
                sink_failure("s3_serialize"); // F7/G8：S3 对象序列化失败可观测
                String::new()
            }
        }
    }

    let mut req_key = String::new();
    let mut resp_key = String::new();
    let mut thinking_key = String::new();
    // 完整性：每个**源存在**的对象都须上传成功；put_json 返空串=失败（源 present 时）→ 标不完整。
    let mut complete = true;

    if let Some(request) = &rec.request {
        req_key = put_json(
            s3,
            format!("{prefix}/request.json"),
            request,
            "request",
            &rec.inference_id,
        )
        .await;
        if req_key.is_empty() {
            complete = false;
        }
    }
    if let Some(response) = &rec.response {
        resp_key = put_json(
            s3,
            format!("{prefix}/response.json"),
            response,
            "response",
            &rec.inference_id,
        )
        .await;
        if resp_key.is_empty() {
            complete = false;
        }
        // thinking = response 里的 reasoning 节点（有才存）。
        let reasoning: Vec<&IrOutputItem> = response
            .iter()
            .filter(|o| matches!(o, IrOutputItem::Reasoning(_)))
            .collect();
        if !reasoning.is_empty() {
            thinking_key = put_json(
                s3,
                format!("{prefix}/thinking.json"),
                &reasoning,
                "thinking",
                &rec.inference_id,
            )
            .await;
            if thinking_key.is_empty() {
                complete = false;
            }
        }
    }
    ((req_key, resp_key, thinking_key), complete)
}

/// full 档**生效档位决策**（§4 P2，抽成纯函数便于直接单测）：full 档须「归档完整（`complete`，每个
/// 源 present 的对象都上传成功）**且** ≥1 对象落地（`any_s3`）」才保持 `full`，否则降级 `metadata`——
/// 不声称 full 却缺可取对象。`codex P2` 原只盖「全失败」（`!any_s3`），本次扩展「部分成功」（`!complete`：
/// req 成功但 resp 失败也不再误标 full）。非 full 档原样返回（metadata/off 不受影响）。
fn effective_full_tier(rec_tier: RetentionTier, complete: bool, any_s3: bool) -> RetentionTier {
    if rec_tier == RetentionTier::Full && (!complete || !any_s3) {
        RetentionTier::Metadata
    } else {
        rec_tier
    }
}

/// 写入 CH 行的 S3 key（§4 P2 / codex 复核 #2，纯函数便于单测）：full 档**降级**为 metadata 时清空
/// content key——ADR 0003 D5 规定 metadata 行无 S3 key，否则回放按 `tier!=full` 跳过 S3、key 永不可取
/// 成孤儿引用。非降级（保持 full / 本就 metadata|off）→ 原样返回。删孤儿**对象**的副作用由调用方处理。
fn row_keys_for(
    rec_tier: RetentionTier,
    effective_tier: RetentionTier,
    s3_keys: (String, String, String),
) -> (String, String, String) {
    if rec_tier == RetentionTier::Full && effective_tier == RetentionTier::Metadata {
        (String::new(), String::new(), String::new())
    } else {
        s3_keys
    }
}

/// 把记录投影为 CH JSONEachRow 行（带 S3 引用 key），并以**生效档位** `tier` 覆盖行的 `retention_tier`：
/// `off` 档 / 序列化失败 → `None`（不写）。`tier` 可能从 `rec.tier`（full）降级为 metadata（无 S3 对象落地时），
/// 故行的档位列反映**实际存了什么**，不会声称 full 却无可取对象（codex P2）。抽成纯函数便于直接单测。
fn row_for(
    rec: &InferenceRecord,
    tier: RetentionTier,
    s3_keys: (String, String, String),
) -> Option<String> {
    if tier == RetentionTier::Off {
        return None; // off 档不落任何记录
    }
    let mut row = build_ch_row(rec);
    row.retention_tier = tier.as_str().to_string(); // 用生效档位覆盖（build_ch_row 取的是 rec.tier）
    let (req, resp, thinking) = s3_keys;
    row.req_s3_key = req;
    row.resp_s3_key = resp;
    row.thinking_s3_key = thinking;
    match serde_json::to_string(&row) {
        Ok(r) => Some(r),
        Err(e) => {
            tracing::warn!(error = %e, inference_id = %rec.inference_id, "留存序列化失败，丢弃");
            sink_failure("serialize"); // F7/G8：CH 行序列化失败→整条丢，可观测
            None
        }
    }
}

#[async_trait]
impl RetentionSink for DbRetentionSink {
    async fn record(&self, rec: InferenceRecord) {
        if rec.tier == RetentionTier::Off {
            return;
        }
        // full 档 + 配了 S3：先把大对象冷存、拿回引用 key + 完整性标记；否则（含 full 但无 S3 → 降级）全空。
        let (s3_keys, complete) = match (rec.tier, &self.s3) {
            (RetentionTier::Full, Some(s3)) => upload_full_objects(s3, &rec).await,
            (RetentionTier::Full, None) => {
                tracing::warn!(inference_id = %rec.inference_id, "full 档但未配 S3，降级为 metadata（仅元数据落 CH）");
                ((String::new(), String::new(), String::new()), false)
            }
            _ => ((String::new(), String::new(), String::new()), true),
        };
        // 生效档位：full 档但归档**不完整**（无 S3 客户端 / 任一应有对象上传失败 → `!complete`）
        // **或无任何对象落地**（空记录）→ 降级 metadata，避免 CH 行声称 full 却缺可取对象。
        let any_s3 = !(s3_keys.0.is_empty() && s3_keys.1.is_empty() && s3_keys.2.is_empty());
        let effective_tier = effective_full_tier(rec.tier, complete, any_s3);
        // full 档归档不完整降级 metadata 后，若已有**部分对象落地** → 删孤儿对象（副作用，codex 复核 #2）：
        // 不删则 metadata 行虽清了 key、但 S3 里仍有不可回放对象，且 GDPR `erase_trace` 按行内 key 级联删
        // 清不掉它（行内 key 已清空）——只能靠 `erase_tenant` 前缀清兜底，故主动删，trace 删也干净。
        if rec.tier == RetentionTier::Full && effective_tier == RetentionTier::Metadata && any_s3 {
            tracing::warn!(inference_id = %rec.inference_id, "full 档部分归档降级 metadata：删已上传孤儿对象（不声称 full 却缺工件、不留不可回放孤儿）");
            if let Some(s3) = &self.s3 {
                for key in [&s3_keys.0, &s3_keys.1, &s3_keys.2] {
                    if !key.is_empty()
                        && let Err(e) = s3.delete(key).await
                    {
                        tracing::warn!(error = %e, inference_id = %rec.inference_id, key = %key, "降级删孤儿对象失败（留待 erase_tenant 前缀清）");
                    }
                }
            }
        }
        // 写入行的 S3 key：降级 metadata 须**清空** content key（codex #2，ADR 0003 D5：metadata 行无 key，
        // 否则回放按 `tier!=full` 跳过 S3、key 永不可取）。抽成纯函数便于直接单测。
        let row_keys = row_keys_for(rec.tier, effective_tier, s3_keys);
        let Some(row) = row_for(&rec, effective_tier, row_keys) else {
            return;
        };
        if let Err(e) = self
            .ch
            .insert_json_each_row("inference_records", &[row])
            .await
        {
            tracing::warn!(error = %e, inference_id = %rec.inference_id, "留存写入失败（对内最终一致，丢弃）");
            sink_failure("write"); // F7/G8：CH 写失败→整条留存丢，可观测（PG/CH 不可用不再无声）
        }
    }

    fn resolve_tier(&self, org: &str) -> RetentionTier {
        self.tier_policy.load().resolve(org)
    }

    fn swap_tier_policy(&self, policy: RetentionTierPolicy) {
        self.tier_policy.store(Arc::new(policy));
    }

    fn tier_policy_snapshot(&self) -> Option<RetentionTierPolicy> {
        Some((**self.tier_policy.load()).clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::sample_record;

    const NO_KEYS: (String, String, String) = (String::new(), String::new(), String::new());

    #[test]
    fn sanitize_key_segment_blocks_path_traversal() {
        // 路径穿越载荷：`/`、`\`、`..` 必须被中和，绝不产生可逃出 `{org}/` 前缀的段（审计 MED #5）。
        assert_eq!(sanitize_key_segment("../../etc/passwd"), "______etc_passwd");
        assert_eq!(sanitize_key_segment("a/b/c"), "a_b_c");
        assert_eq!(sanitize_key_segment(".."), "__");
        assert_eq!(sanitize_key_segment("a\\b"), "a_b");
        // 合法 id（UUID / 含连字符下划线）原样保留。
        assert_eq!(
            sanitize_key_segment("550e8400-e29b-41d4-a716-446655440000"),
            "550e8400-e29b-41d4-a716-446655440000"
        );
        assert_eq!(sanitize_key_segment("trace_abc-123"), "trace_abc-123");
        // 空串兜底为单个 `_`，不产生空 key 段。
        assert_eq!(sanitize_key_segment(""), "_");
        // 关键不变量：输出绝不含 `/`、`\`、`.`。
        for input in ["../x", "a/b", "x.y", "..\\.."] {
            let out = sanitize_key_segment(input);
            assert!(
                !out.contains('/') && !out.contains('\\') && !out.contains('.'),
                "净化输出不得含路径字符: {input} -> {out}"
            );
        }
    }

    #[test]
    fn content_key_segment_keeps_same_trace_requests_distinct() {
        assert_eq!(
            s3_content_key_segment(Some("trace-1"), "inference-a"),
            "trace-1__inference-a"
        );
        assert_ne!(
            s3_content_key_segment(Some("trace-1"), "inference-a"),
            s3_content_key_segment(Some("trace-1"), "inference-b")
        );
        assert_eq!(s3_content_key_segment(None, "inference-a"), "inference-a");
    }

    #[test]
    fn off_tier_yields_no_row() {
        assert!(
            row_for(
                &sample_record(RetentionTier::Off),
                RetentionTier::Off,
                NO_KEYS
            )
            .is_none()
        );
    }

    #[test]
    fn metadata_tier_yields_serialized_row() {
        let row = row_for(
            &sample_record(RetentionTier::Metadata),
            RetentionTier::Metadata,
            NO_KEYS,
        )
        .expect("metadata 应产行");
        let v: serde_json::Value = serde_json::from_str(&row).unwrap();
        assert_eq!(v["org_id"], "org-42");
        assert_eq!(v["retention_tier"], "metadata");
        assert_eq!(v["streaming"], 0);
        assert_eq!(v["req_s3_key"], "");
    }

    #[test]
    fn full_tier_row_carries_s3_keys() {
        let keys = (
            "org/2026/06/06/t/request.json".to_string(),
            "org/2026/06/06/t/response.json".to_string(),
            String::new(),
        );
        let row = row_for(
            &sample_record(RetentionTier::Full),
            RetentionTier::Full,
            keys,
        )
        .expect("full 应产行");
        let v: serde_json::Value = serde_json::from_str(&row).unwrap();
        assert_eq!(v["retention_tier"], "full");
        assert_eq!(v["req_s3_key"], "org/2026/06/06/t/request.json");
        assert_eq!(v["resp_s3_key"], "org/2026/06/06/t/response.json");
        assert_eq!(v["thinking_s3_key"], "", "无 reasoning → thinking key 空");
    }

    /// codex P2：full 档但无任何 S3 对象落地（无 S3 / 全失败）→ 行档位降级为 metadata，
    /// 不声称 full 却无可取对象。生效档位由调用方（record）算出后传入 row_for。
    #[test]
    fn full_tier_without_s3_objects_downgrades_row_to_metadata() {
        // 模拟 record 的生效档位计算：full + 全空 key → metadata。
        let row = row_for(
            &sample_record(RetentionTier::Full),
            RetentionTier::Metadata,
            NO_KEYS,
        )
        .expect("应产行");
        let v: serde_json::Value = serde_json::from_str(&row).unwrap();
        assert_eq!(
            v["retention_tier"], "metadata",
            "无 S3 对象落地 → 行档位降级 metadata"
        );
        assert_eq!(v["req_s3_key"], "");
    }

    /// §4 P2：full 档生效档位决策矩阵——全成功保 full，部分失败/全失败/无对象一律降级 metadata。
    #[test]
    fn effective_full_tier_downgrades_on_incomplete_archive() {
        use RetentionTier::*;
        // full + 完整 + 有对象 → 保持 full（happy path）。
        assert_eq!(effective_full_tier(Full, true, true), Full);
        // full + **部分失败**（complete=false）即便有对象落地 → 降级 metadata（§4 P2 新增覆盖）。
        assert_eq!(
            effective_full_tier(Full, false, true),
            Metadata,
            "req 成功 resp 失败这类部分成功不得仍标 full"
        );
        // full + 全失败/无对象（any_s3=false）→ 降级 metadata（codex P2 原行为，回归保护）。
        assert_eq!(effective_full_tier(Full, false, false), Metadata);
        // full + complete 但无对象（空记录）→ 降级 metadata（不声称 full 却无可取对象）。
        assert_eq!(effective_full_tier(Full, true, false), Metadata);
        // 非 full 档原样返回（不受完整性影响）。
        assert_eq!(effective_full_tier(Metadata, false, false), Metadata);
        assert_eq!(effective_full_tier(Off, false, false), Off);
    }

    /// codex 复核 #2：full 档降级 metadata 时清空行内 content key（否则 metadata 行带不可回放 key=孤儿引用）。
    #[test]
    fn row_keys_cleared_only_on_full_to_metadata_downgrade() {
        use RetentionTier::*;
        let partial = ("org/req.json".to_string(), String::new(), String::new());
        // full→metadata（部分归档降级）→ 清空（不留孤儿引用）。
        assert_eq!(
            row_keys_for(Full, Metadata, partial.clone()),
            NO_KEYS,
            "降级 metadata 须清 content key"
        );
        // full→full（完整归档）→ 原样保留 key。
        let full_keys = (
            "org/req.json".to_string(),
            "org/resp.json".to_string(),
            String::new(),
        );
        assert_eq!(row_keys_for(Full, Full, full_keys.clone()), full_keys);
        // 本就 metadata / off（非降级，key 本就空）→ 原样。
        assert_eq!(row_keys_for(Metadata, Metadata, NO_KEYS), NO_KEYS);
        assert_eq!(row_keys_for(Off, Off, NO_KEYS), NO_KEYS);
    }

    #[tokio::test]
    async fn db_sink_resolve_tier_consults_policy() {
        // 无触库：仅验证 resolve_tier 路由到 tier_policy。
        let ch = Arc::new(ClickHouseClient::from_url("http://ch:8123/db").unwrap());
        let mut by_org = std::collections::HashMap::new();
        by_org.insert("acme".to_string(), RetentionTier::Full);
        let sink = DbRetentionSink::new(ch)
            .with_tier_policy(RetentionTierPolicy::new(RetentionTier::Off, by_org));
        assert_eq!(sink.resolve_tier("acme"), RetentionTier::Full);
        assert_eq!(
            sink.resolve_tier("other"),
            RetentionTier::Off,
            "未命中→默认 off"
        );
    }

    #[tokio::test]
    async fn db_sink_swap_tier_policy_takes_effect_and_snapshots() {
        // B4b：热切后 resolve_tier 立即反映新策略；snapshot 取回当前生效策略。
        let ch = Arc::new(ClickHouseClient::from_url("http://ch:8123/db").unwrap());
        let sink = DbRetentionSink::new(ch); // 默认 uniform(metadata)
        assert_eq!(
            sink.resolve_tier("acme"),
            RetentionTier::Metadata,
            "初始默认"
        );
        // 派生新策略：acme→full，原子换上。
        let snap = sink
            .tier_policy_snapshot()
            .expect("DbRetentionSink 应有快照");
        sink.swap_tier_policy(snap.with_org_override("acme", RetentionTier::Full));
        assert_eq!(
            sink.resolve_tier("acme"),
            RetentionTier::Full,
            "热切即时生效"
        );
        assert_eq!(
            sink.resolve_tier("other"),
            RetentionTier::Metadata,
            "未覆盖 org 仍默认"
        );
        assert_eq!(
            sink.tier_policy_snapshot().unwrap().resolve("acme"),
            RetentionTier::Full,
            "快照反映换上后的策略"
        );
    }
}
