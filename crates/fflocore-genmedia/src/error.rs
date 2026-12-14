//! 生成子系统错误（kernel-free，对偶 `fflocore-retention::error`）。
//!
//! 凭证/URL 红线：传输错误经 `reqwest::Error::without_url` 脱敏（不露 endpoint）；上游错误体**不回显原文**
//! （仅状态码 + 截断摘要），与 [`fflocore-retention`] S3/CH 错误一致。

use thiserror::Error;

/// 生成请求的失败枚举（提交/解析/解码各阶段）。
#[derive(Debug, Error)]
pub enum GenerationError {
    /// 请求构建非法（缺 prompt 等）——映射 400。
    #[error("生成请求非法: {0}")]
    BadRequest(String),
    /// 上游传输错误（连接/超时）——URL 已脱敏。映射 502/503。
    #[error("上游传输错误: {0}")]
    Transport(String),
    /// 上游返回非 2xx——仅状态码 + 截断摘要（不回显敏感原文）。
    #[error("上游返回 {status}")]
    Upstream { status: u16, detail: String },
    /// 上游响应解析失败（结构对不上）——映射 502。
    #[error("上游响应解析失败: {0}")]
    Parse(String),
    /// 上游 2xx 但未含任何生成产物（纯文本/被审核拦截/空下载）——映射 502。
    #[error("上游未返回生成产物")]
    NoArtifact,
    /// inlineData base64 解码失败——映射 502。
    #[error("产物 base64 解码失败: {0}")]
    Decode(String),
    /// 产物超过配置的字节上限（视频下载防大对象灌内存/撑爆存储，ADR 0017 D3）——映射 502。
    #[error("产物超过大小上限 {limit_bytes} 字节")]
    ArtifactTooLarge { limit_bytes: u64 },
}
