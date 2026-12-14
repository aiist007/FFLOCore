//! GDPR「被遗忘权」级联删除（P3b.3）：按 trace / 租户粒度，**先删 S3 大对象、再删 CH 元数据行**。
//!
//! 删除是**受控 admin 强权动作**（区别 append-only 留存写）：经 admin bearer 门（gateway 层）+ 删除动作
//! 落 P2b.5 审计（who/when/scope）。CH 删除用 lightweight DELETE（默认同步、`_row_exists` 掩码，后台
//! merge 物理清除）；谓词经 CH `param_<k>` 类型绑定**防注入**（org_id/trace_id 绝不拼接进 SQL）。S3 对象
//! 是真删（物理移除）。
//!
//! **隔离红线**（ADR 0003 D6，codex P1 教训）：trace 级删**必带 org_id 谓词**，绝不退化为整租户删；
//! 删序 S3→CH（先删真内容，CH 行作 S3 key 的索引，故后删——失败可凭残留 CH 行重试，不致悬挂对象）。

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use futures::{StreamExt, stream::FuturesUnordered};

use crate::clickhouse::ClickHouseClient;
use crate::error::RetentionError;
use crate::s3::S3Client;

/// hard-erase 的 CH mutation（`mutations_sync=2`，阻塞至物理擦除完成）专属超时，覆盖客户端默认 10s。
/// 5min 容纳大租户的 part 重写；仍超时则 mutation 在 CH 端继续（调用方事后以 count 复核）。
const HARD_ERASE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
/// 租户级 S3 级联删除的并发上限：缩短大租户擦除窗口，但不把对象数放大成无界请求洪峰。
const S3_DELETE_CONCURRENCY: usize = 16;

/// 校验 org 作用域标识合法性（隔离红线，扩展自 codex P1 / 审计 FINDING-16）：租户级删除用
/// `format!("{org_id}/")` 直接拼 S3 前缀，空 org_id → 前缀退化为 `"/"` → `list_prefix("/")` 命中**整桶**
/// （跨租户全删）；含 `/`、`\`、`..`、控制字符的 org_id 会**逃出**本租户前缀 → 删别租户对象。
///
/// 与 [`sanitize_key_segment`] 的「改写」不同，此处**拒绝**（fail-closed）：删除键必须与写入时一致，
/// 静默改写会与 S3 上已存对象的 key 错配（删不掉真对象 / 删错对象）。org_id 源自鉴权层，正常为干净
/// slug，故合法调用零影响；唯有被污染 / 误传的作用域被挡在任何 CH/S3 调用之前。
fn validate_org_scope(org_id: &str) -> Result<(), RetentionError> {
    if org_id.trim().is_empty() {
        return Err(RetentionError::InvalidScope(
            "org_id 为空/空白——按空串删会让 S3 前缀退化为 \"/\" 而列删整桶（跨租户全删），已拒绝"
                .to_string(),
        ));
    }
    // 首尾空白（如 "acme "）：非空、不含分隔符/控制字符，会漏过下方黑名单，但 `format!("{org_id}/")`
    // 拼出 "acme /" 与写入键 "acme/" 错配 → 删除命中零对象却报成功（静默**漏删**，合规漏洞）。
    // 与空串「过删整桶」相反这是「欠删」，同样 fail-closed 拒绝（删除键须与写入键逐字一致）。
    if org_id.trim() != org_id {
        return Err(RetentionError::InvalidScope(format!(
            "org_id={org_id:?} 含首尾空白——S3 前缀会与写入键错配（删命中零对象却报成功，静默漏删），已拒绝（fail-closed）"
        )));
    }
    if org_id.contains('/')
        || org_id.contains('\\')
        || org_id.contains("..")
        || org_id.chars().any(char::is_control)
    {
        return Err(RetentionError::InvalidScope(format!(
            "org_id={org_id:?} 含路径分隔符 / `..` / 控制字符——会逃出本租户 S3 前缀（跨租户读删），已拒绝（fail-closed）"
        )));
    }
    Ok(())
}

/// 一次删除的概览（供 admin 响应体 + 可观测）。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct EraseSummary {
    /// 删除的 S3 对象数（未配 S3 / 无 full 档对象 → 0）。
    pub s3_objects_deleted: usize,
}

/// GDPR 级联删除出口（admin 路径调用，**返 `Result`**：失败上报调用方 + 落审计 `Error`）。
/// 区别 [`crate::RetentionSink`] 的 fire-and-forget——删除是合规强权动作，须可断言成败。
#[async_trait]
pub trait RetentionEraser: Send + Sync {
    /// 删单条 trace（**org 隔离**）：org+trace 谓词，先删该 trace 的 S3 对象、再删 CH 行。
    async fn erase_trace(
        &self,
        org_id: &str,
        trace_id: &str,
    ) -> Result<EraseSummary, RetentionError>;

    /// 删整租户（offboarding / 被遗忘权全量）：org 谓词，先批删 `<org>/` 前缀 S3、再删 CH 行
    /// （lightweight DELETE，掩码即合规，后台 merge 物理清除——ADR 0003 D6 默认路径）。
    async fn erase_tenant(&self, org_id: &str) -> Result<EraseSummary, RetentionError>;

    /// **硬擦除**整租户（合规审计要求即时物理重写 part 时的补充路径，ADR 0003 D6）：S3 级联 +
    /// CH `ALTER TABLE … DELETE … SETTINGS mutations_sync = 2`（**阻塞至全副本物理擦除**，重 IO）。
    /// 仅 admin **显式**调用（`?hard=true`）、不上热路径；默认仍走 [`erase_tenant`](Self::erase_tenant)。
    async fn hard_erase_tenant(&self, org_id: &str) -> Result<EraseSummary, RetentionError>;
}

/// 生产实现：CH lightweight DELETE（scoped 参数化）+ S3 级联（trace 对象 / 租户前缀）。
/// 与 [`crate::DbRetentionSink`] **共享同一** `Arc<ClickHouseClient>` / `Arc<S3Client>`（gateway bootstrap 注入）。
pub struct GdprEraser {
    ch: Arc<ClickHouseClient>,
    /// `None` = 未配 S3（仅 CH 元数据档，无对象可级联）。
    s3: Option<Arc<S3Client>>,
}

/// F-06 兜底扫描的键匹配（纯函数，独立可测）。key 形
/// `{org}/{YYYY}/{MM}/{DD}/{trace}__{inference}/{request|response|thinking}.json`
/// （genmedia 键为 `{org}/genmedia/{id}/{idx}`，末段数字、天然不匹配）。
/// 匹配目标是**倒数第二段**（`{trace}__{inference}` 目录）：最后一段是固定文件名，
/// 永远不可能以 `{seg}__` 开头——run-1 审计：曾误用 `next()`（取最后一段）导致兜底恒删 0。
fn is_trace_residue_key(key: &str, org_prefix: &str, seg: &str) -> bool {
    let after_org = key.strip_prefix(org_prefix).unwrap_or(key);
    after_org
        .rsplit('/')
        .nth(1)
        .map(|dir| dir.starts_with(&format!("{seg}__")))
        .unwrap_or(false)
}

impl GdprEraser {
    /// 用与留存 sink 同源的 CH/S3 句柄构造。
    pub fn new(ch: Arc<ClickHouseClient>, s3: Option<Arc<S3Client>>) -> Self {
        Self { ch, s3 }
    }
    /// 有界并发删除一批 S3 对象。任一删除失败即停止等待并返回错误，调用方因此不会继续删 CH
    /// 索引；已经完成的删除保持幂等，下一次重试会重新从 CH/S3 发现剩余对象。
    async fn delete_s3_keys(s3: Arc<S3Client>, keys: Vec<String>) -> Result<usize, RetentionError> {
        let mut pending = FuturesUnordered::new();
        let mut deleted = 0usize;
        for key in keys {
            let s3 = Arc::clone(&s3);
            pending.push(async move { s3.delete(&key).await });
            if pending.len() >= S3_DELETE_CONCURRENCY {
                let result = pending
                    .next()
                    .await
                    .expect("pending 不为空时 next 必有结果");
                match result {
                    Ok(()) => deleted += 1,
                    Err(e) => return Err(e),
                }
            }
        }
        while let Some(result) = pending.next().await {
            match result {
                Ok(()) => deleted += 1,
                Err(e) => return Err(e),
            }
        }
        Ok(deleted)
    }

    /// 读该 trace 的 S3 引用 key（date 段在 CH 行里、无从由 org+trace 直接推），删非空对象。
    /// **先查 CH key、再判 S3**：若行引用了对象却未配 S3（配置漂移），**拒绝删**而非静默留孤儿（codex P1）。
    async fn erase_trace_s3_objects(
        &self,
        org_id: &str,
        trace_id: &str,
    ) -> Result<usize, RetentionError> {
        // 无论是否配 S3，先读该 trace 引用的 S3 key——据此判断是否「有对象需删」。
        let tsv = self
            .ch
            .query_with_params(
                "SELECT req_s3_key, resp_s3_key, thinking_s3_key FROM inference_records \
                 WHERE org_id = {org:String} AND trace_id = {tid:String} FORMAT TabSeparated",
                &[("org", org_id), ("tid", trace_id)],
            )
            .await?;
        // TSV：每行 3 列（req\tresp\tthinking），收集所有非空 key、去重（同 key 不重复删）。
        let keys: BTreeSet<String> = tsv
            .lines()
            .flat_map(|line| line.split('\t'))
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(str::to_string)
            .collect();
        if keys.is_empty() {
            // 审计 2026-09-23 F-06 兜底：CH 行有 90 天 TTL（ttl_only_drop_parts，clickhouse.rs:332）——
            // 老行的 S3 key 索引可能已被 TTL 吞掉，但 S3 对象仍在（S3 无自动过期）。仅凭「CH 查不到 key」
            // 就回 Ok(0) 会让这些对象永久残留。配了 S3 时按写侧同一净化规则扫
            // `{org}/{YYYY}/{MM}/{DD}/{trace 净化段}__*` 前缀（trace 段后必跟 `__{inference}`，通配尾部），
            // 命中即删；扫不到才确证 metadata-only。未配 S3 → 维持原语义（无对象可删）。
            if let Some(s3) = &self.s3 {
                let seg = crate::sink::sanitize_key_segment(trace_id);
                let prefix = format!("{org_id}/");
                let candidates: Vec<String> = s3
                    .list_prefix(&prefix)
                    .await?
                    .into_iter()
                    .filter(|k| is_trace_residue_key(k, &prefix, &seg))
                    .collect();
                if candidates.is_empty() {
                    return Ok(0); // 真无残留：CH 无索引行 + S3 前缀下无该 trace 对象
                }
                let n = candidates.len();
                tracing::warn!(
                    org = %org_id, trace = %trace_id, n,
                    "CH 行索引已被 90 天 TTL 吞掉但 S3 仍有该 trace 对象——兜底扫描删除（F-06）"
                );
                return Self::delete_s3_keys(Arc::clone(s3), candidates).await;
            }
            return Ok(0); // 未配 S3：无对象可删（与原语义一致）
        }
        // CH 行引用了 S3 对象、但运行期未配 S3（full 档数据落地后 S3 配置丢失/失效的漂移场景）：
        // 删 CH 索引会让这些对象成为**永久孤儿**（违背「无残留」红线）→ fail-closed 拒绝，逼运维先配齐 S3。
        let Some(s3) = &self.s3 else {
            return Err(RetentionError::S3(format!(
                "trace {trace_id} 引用 {} 个 S3 对象但网关未配 S3，拒绝删除（否则孤儿残留）；请先配齐 S3 再删",
                keys.len()
            )));
        };
        Self::delete_s3_keys(Arc::clone(s3), keys.into_iter().collect()).await
    }

    /// 批删 `<org>/` 前缀下的全部 S3 对象（分页 list 直至无残留）。
    /// 未配 S3：若该租户**有任何行引用 S3 对象**则**拒绝删**（否则删 CH 索引留孤儿，codex P1）；无引用→0。
    async fn erase_tenant_s3_objects(&self, org_id: &str) -> Result<usize, RetentionError> {
        let Some(s3) = &self.s3 else {
            // 未配 S3：探该租户是否有任何行引用了 S3 对象（full 档残留）。
            let tsv = self
                .ch
                .query_with_params(
                    "SELECT count() FROM inference_records WHERE org_id = {org:String} \
                     AND (req_s3_key != '' OR resp_s3_key != '' OR thinking_s3_key != '') \
                     FORMAT TabSeparated",
                    &[("org", org_id)],
                )
                .await?;
            let referencing: u64 = tsv
                .trim()
                .parse()
                .map_err(|_| RetentionError::Clickhouse(format!("S3 引用计数解析失败: {tsv:?}")))?;
            if referencing > 0 {
                return Err(RetentionError::S3(format!(
                    "租户 {org_id} 有 {referencing} 行引用 S3 对象但网关未配 S3，拒绝删除（否则孤儿残留）；请先配齐 S3 再删"
                )));
            }
            return Ok(0);
        };
        let prefix = format!("{org_id}/");
        let keys = s3.list_prefix(&prefix).await?;
        Self::delete_s3_keys(Arc::clone(s3), keys).await
    }
}

#[async_trait]
impl RetentionEraser for GdprEraser {
    async fn erase_trace(
        &self,
        org_id: &str,
        trace_id: &str,
    ) -> Result<EraseSummary, RetentionError> {
        // 隔离红线：org 作用域须合法（防空/路径化 org_id 逃出租户前缀），在任何 CH/S3 调用之前。
        validate_org_scope(org_id)?;
        // 隔离红线（§4 P2）：空 trace_id 非合法单条标识——客户端不发 traceparent/x-request-id 时
        // 该请求落库的 CH 行 `trace_id=""`（ingress 回退链 W3C→request_id 两者皆缺即空），而多数 LLM
        // 客户端两头都不发→空 trace 是常态。按空串删会命中该 org **全部**无 trace 行（过删/身份合并，
        // 「key 共删」）→ fail-closed 拒绝，逼调用方用具体 trace 或整租户删（erase_tenant）。
        if trace_id.trim().is_empty() {
            return Err(RetentionError::InvalidScope(
                "trace_id 为空——空 trace 非合法单条标识，按空串删会命中该租户全部无 trace 行（过删），\
                 已拒绝；请用具体 trace_id，或整租户删除"
                    .to_string(),
            ));
        }
        // 1) 先删 S3 真内容（CH 行作 key 索引，故 S3 先删、CH 后删）。
        let s3_objects_deleted = self.erase_trace_s3_objects(org_id, trace_id).await?;
        // 2) 删 CH 行：org 谓词**守隔离** + trace 谓词限单条（参数化防注入）。
        self.ch
            .post_with_params(
                "DELETE FROM inference_records \
                 WHERE org_id = {org:String} AND trace_id = {tid:String}",
                &[("org", org_id), ("tid", trace_id)],
            )
            .await?;
        Ok(EraseSummary { s3_objects_deleted })
    }

    async fn erase_tenant(&self, org_id: &str) -> Result<EraseSummary, RetentionError> {
        // 隔离红线（FINDING-16）：空/路径化 org_id → 前缀 `"/"` 列删整桶，fail-closed 拒绝。
        validate_org_scope(org_id)?;
        let s3_objects_deleted = self.erase_tenant_s3_objects(org_id).await?;
        self.ch
            .post_with_params(
                "DELETE FROM inference_records WHERE org_id = {org:String}",
                &[("org", org_id)],
            )
            .await?;
        Ok(EraseSummary { s3_objects_deleted })
    }

    async fn hard_erase_tenant(&self, org_id: &str) -> Result<EraseSummary, RetentionError> {
        // 隔离红线（FINDING-16）：硬擦除同样须挡空/路径化 org_id（否则整桶物理擦除，不可逆）。
        validate_org_scope(org_id)?;
        // S3 真删（同 lightweight 路径）；CH 走 mutation 即时物理擦除（mutations_sync=2 阻塞至完成）。
        let s3_objects_deleted = self.erase_tenant_s3_objects(org_id).await?;
        // mutation 阻塞至物理擦除完成，大租户可能远超默认 10s → 用专属长超时覆盖，避免「服务端仍在跑」
        // 的成功 mutation 误报客户端超时失败（对抗复核 medium）。超 HARD_ERASE_TIMEOUT 仍超时则 mutation
        // 在 CH 端继续，运维须事后以 count 复核（见 ClickHouseClient::post_with_params_with_timeout 文档）。
        self.ch
            .post_with_params_with_timeout(
                "ALTER TABLE inference_records DELETE WHERE org_id = {org:String} \
                 SETTINGS mutations_sync = 2",
                &[("org", org_id)],
                HARD_ERASE_TIMEOUT,
            )
            .await?;
        Ok(EraseSummary { s3_objects_deleted })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 空 trace_id 守卫（§4 P2「key 共删」）：守卫在任何 CH/S3 调用**之前**返回，
    /// 故无需触库——纯构造 GdprEraser（`from_url` 惰性连接、不触网）即可验。
    #[tokio::test]
    async fn erase_trace_rejects_empty_trace_id() {
        let ch =
            Arc::new(ClickHouseClient::from_url("http://localhost:8123").expect("构造 CH 客户端"));
        let eraser = GdprEraser::new(ch, None);
        for blank in ["", "   ", "\t"] {
            let r = eraser.erase_trace("acme", blank).await;
            assert!(
                matches!(r, Err(RetentionError::InvalidScope(_))),
                "空/空白 trace_id={blank:?} 应被 fail-closed 拒绝（防过删），got {r:?}"
            );
        }
    }

    /// org 作用域校验（纯函数）：干净 slug 放行，空/路径化/控制字符拒绝。
    #[test]
    fn validate_org_scope_accepts_clean_rejects_malformed() {
        for ok in ["acme", "org-123_x", "tenant.a"] {
            assert!(validate_org_scope(ok).is_ok(), "干净 org_id={ok:?} 应放行");
        }
        for bad in [
            "", "   ", "\t", "/", "..", "a/b", "a\\b", "../etc", "x\u{0}y",
            // 首尾空白：空格非控制字符、不含分隔符，唯赖首尾空白闸拦截（防 S3 前缀错配静默漏删）。
            "acme ", " acme", "acme\n",
        ] {
            assert!(
                matches!(
                    validate_org_scope(bad),
                    Err(RetentionError::InvalidScope(_))
                ),
                "非法 org_id={bad:?} 应被 fail-closed 拒绝"
            );
        }
    }

    /// 租户级删除（FINDING-16）：空/路径化 org_id 在任何 CH/S3 调用**之前**被拒，
    /// 防 `format!("{org_id}/")` 退化为 `"/"` 列删整桶 / 逃出本租户前缀。无需触库。
    #[tokio::test]
    async fn erase_tenant_rejects_empty_or_path_org_id() {
        let ch =
            Arc::new(ClickHouseClient::from_url("http://localhost:8123").expect("构造 CH 客户端"));
        let eraser = GdprEraser::new(ch, None);
        for bad in ["", "   ", "/", "..", "a/b", "org\\x", "acme ", " acme"] {
            assert!(
                matches!(
                    eraser.erase_tenant(bad).await,
                    Err(RetentionError::InvalidScope(_))
                ),
                "erase_tenant org_id={bad:?} 应被拒"
            );
            assert!(
                matches!(
                    eraser.hard_erase_tenant(bad).await,
                    Err(RetentionError::InvalidScope(_))
                ),
                "hard_erase_tenant org_id={bad:?} 应被拒"
            );
        }
    }

    /// F-06 兜底键匹配（审计 run-1 回归）：匹配 `{trace}__{inference}` **目录段**
    /// （倒数第二段），而非最后一段固定文件名——曾误用 `rsplit().next()` 导致兜底恒删 0、
    /// 「擦除成功」回执掩盖 S3 残留。
    #[test]
    fn trace_residue_filter_matches_directory_segment_not_filename() {
        let prefix = "acme/";
        let seg = crate::sink::sanitize_key_segment("t-fallback");
        // 写侧真实键形（sink.rs）：{org}/{Y}/{M}/{D}/{trace}__{inference}/{file}.json
        let hit = format!("{prefix}2026/06/06/{seg}__inf-1/request.json");
        assert!(
            is_trace_residue_key(&hit, prefix, &seg),
            "同 trace 对象必须命中"
        );
        for f in ["response.json", "thinking.json"] {
            let k = format!("{prefix}2026/06/06/{seg}__inf-2/{f}");
            assert!(is_trace_residue_key(&k, prefix, &seg), "{f} 必须命中");
        }
        // 其它 trace 的对象不得误伤（目录段不同）。
        let other = format!("{prefix}2026/06/06/other__inf-1/request.json");
        assert!(
            !is_trace_residue_key(&other, prefix, &seg),
            "其它 trace 的对象不得命中"
        );
        // 回归本质：**文件名段**（最后一段）即使被旧实现检查也永远不含 `{seg}__`——
        // 本测试若用 next() 实现则会失败（固定文件名 request.json 不以 seg 开头）。
        assert!(
            !hit.rsplit('/')
                .next()
                .unwrap()
                .starts_with(&format!("{seg}__"))
        );
        // genmedia 键形 {org}/genmedia/{id}/{idx}：目录段是 {id}，不得被 trace 擦除误删。
        assert!(!is_trace_residue_key("acme/genmedia/gen_1/0", prefix, &seg));
        // 深层异常键：无目录段（单文件直接挂 org 下）→ nth(1) 越过 org 段返回 None → 不删。
        assert!(!is_trace_residue_key("acme/request.json", prefix, &seg));
    }
}
