//! 留存错误类型。承载 CH / S3 / 序列化 / 传输错误；外层 sink 仅 `warn!` 吞掉（对内最终一致）。
//! 凭证红线：错误体绝不回写连接串/密钥（CH body 文本错误来自服务端、已无凭证；URL 解析错误仅含 scheme）。

use thiserror::Error;

#[derive(Debug, Error)]
pub enum RetentionError {
    #[error("clickhouse 写入失败: {0}")]
    Clickhouse(String),
    #[error("无效 ClickHouse URL: {0}")]
    BadUrl(String),
    #[error("序列化失败: {0}")]
    Serialize(String),
    #[error("S3 错误: {0}")]
    S3(String),
    #[error("http 传输错误: {0}")]
    Transport(String),
    /// 删除作用域非法（如空 trace_id）——客户端错误，映射 4xx 而非 5xx，fail-closed 防过删。
    #[error("无效删除作用域: {0}")]
    InvalidScope(String),
}
