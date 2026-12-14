//! `fflocore-retention` —— L6 全量推理内容分级留存（kernel-free）。
//!
//! 边界纪律：本 crate 依赖图无任何 `tensorzero*` / `fflocore-kernel`。
//! CH 走在树 reqwest HTTP（`INSERT JSONEachRow`），S3 走在树 aws-sigv4 手签 REST（P3b.2）。
//! 旁路语义：[`RetentionSink::record`] fire-and-forget（无 `Result`），写失败仅 `tracing::warn!`，
//! 绝不阻塞热路径——镜像 `fflocore_metering::MeteringSink`（archetype A），非 `AuditSink`（archetype B）。
//! 设计：`docs/adr/0003-retention-stack-clickhouse-s3.md`。
pub mod clickhouse;
pub mod dedup;
pub mod error;
pub mod extract;
pub mod fingerprint;
pub mod gdpr;
pub mod reader;
pub mod record;
pub mod s3;
pub mod sink;
pub mod summary;

pub use clickhouse::ClickHouseClient;
pub use dedup::{
    DEDUP_SAVINGS_MATURITY, DEDUP_SCHEMA_VERSION, DbDedupAnalyzer, DedupAnalyzer, DedupQuery,
    DedupReport, DedupRollup, ExactDupCluster, MIN_DUP_COUNT,
};
pub use error::RetentionError;
pub use extract::{
    DbExtractionExporter, EXPORT_SCHEMA_VERSION, ExportPage, ExportQuery, ExtractionExporter,
    HeuristicFilter, MAX_EXCLUDE_REASONS, MiningOptInPolicy, RETENTION_TTL_DAYS,
};
pub use fingerprint::prompt_fingerprint;
pub use gdpr::{EraseSummary, GdprEraser, RetentionEraser};
pub use reader::{
    Cursor, DbRetentionReader, RecordMeta, RecordPage, RecordQuery, RedactionNote, ReplayBundle,
    RetentionReader,
};
pub use record::{InferenceRecord, RetentionTier, RetentionTierPolicy};
pub use s3::S3Client;
pub use sink::{DbRetentionSink, RetentionSink};
pub use summary::{Bucket, DimRow, RetentionSummary, SeriesRow, SummaryQuery, SummaryTotals};
// ⚠️ 增量声明：后续 task 各自**追加**自己的 `pub mod X;` + `pub use ...`（clickhouse / s3 / gdpr）——
// 绝不在此提前声明尚未创建的模块，否则当前 task 末 `cargo check` 即挂（missing-module）。
// 每落一个文件同步补它那行，保证逐 task 编译绿。

/// 审计 R2/F12/F33：留存后端（ClickHouse / S3）传输安全守卫——**非本机一律强制 https**。
///
/// 否则 CH 凭证（`X-ClickHouse-Key` 头）+ 留存的全租户 LLM 请求 / 响应语料会随 `http` 明文上网，
/// S3 SigV4 签名请求亦可被在途者捕获重放。镜像 `fflocore_secrets::vault::validate_vault_addr_scheme`：
/// 仅 `localhost`/`127.0.0.1`/`::1` 允 `http`（本机 dev / CI，无网络暴露）。
///
/// `allow_insecure_http`（来自 `FFLOCORE_RETENTION_ALLOW_INSECURE_HTTP`）= 运营方**知情同意**在可信内网
/// （如 docker overlay 内 `http://clickhouse:8123`）放行非本机 http。
///
/// 返回 `Err` 时调用方（gateway bootstrap）应**降级停用留存 + warn**（遵留存 fail-soft 纪律，绝不挡启动、
/// 也绝不明文外传）。错误串**不含 endpoint**（CH 连接串可能携嵌入凭证，守 0 明文红线）。
pub fn check_retention_transport(
    endpoint: &str,
    allow_insecure_http: bool,
) -> Result<(), RetentionError> {
    let url = url::Url::parse(endpoint).map_err(|e| RetentionError::BadUrl(e.to_string()))?;
    match url.scheme() {
        "https" => Ok(()),
        // host_str()：IPv6 带方括号（如 `[::1]`），故两种写法都允。
        "http"
            if matches!(
                url.host_str().unwrap_or(""),
                "localhost" | "127.0.0.1" | "::1" | "[::1]"
            ) =>
        {
            Ok(())
        }
        "http" if allow_insecure_http => Ok(()),
        "http" => Err(RetentionError::BadUrl(
            "留存端点非本机却用 http：凭证 / 留存内容将明文传输（SigV4 可重放），必须 https；\
             确在可信内网请显式设 FFLOCORE_RETENTION_ALLOW_INSECURE_HTTP=true（审计 R2）"
                .to_string(),
        )),
        other => Err(RetentionError::BadUrl(format!(
            "留存端点 scheme 不支持: {other}（仅 https，或本机 http）"
        ))),
    }
}

#[cfg(test)]
mod transport_tests {
    use super::check_retention_transport;

    #[test]
    fn https_always_ok() {
        assert!(check_retention_transport("https://ch.example:8123/db", false).is_ok());
        assert!(check_retention_transport("https://s3.amazonaws.com", false).is_ok());
    }

    #[test]
    fn http_loopback_ok_even_without_optin() {
        for e in [
            "http://localhost:9000",
            "http://127.0.0.1:8123/db",
            "http://[::1]:9000",
            "http://user:pass@127.0.0.1:8123/fflocore",
        ] {
            assert!(check_retention_transport(e, false).is_ok(), "{e} 应放行");
        }
    }

    #[test]
    fn http_remote_rejected_by_default() {
        // 非本机 http 默认拒（错误串不回显 endpoint，守凭证红线）。
        let err = check_retention_transport("http://writer:s3cr3t@ch.internal:8123/db", false)
            .unwrap_err()
            .to_string();
        assert!(!err.contains("s3cr3t"), "错误串绝不含凭证");
        assert!(check_retention_transport("http://minio:9000", false).is_err());
    }

    #[test]
    fn http_remote_allowed_with_explicit_optin() {
        // 知情同意可信内网（docker overlay）。
        assert!(check_retention_transport("http://clickhouse:8123/fflocore", true).is_ok());
        assert!(check_retention_transport("http://minio:9000", true).is_ok());
    }

    #[test]
    fn non_http_scheme_rejected() {
        assert!(check_retention_transport("clickhouse://ch:9000", true).is_err());
        assert!(check_retention_transport("ftp://x", true).is_err());
    }
}
