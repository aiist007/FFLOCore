//! 生成类 provider 抽象（每家一实现，旁路 TZ kernel）。
//!
//! 切片 1 定**图像同步** [`ImageGenerationProvider`]；切片 2（本批）增**视频异步**
//! [`VideoGenerationProvider`]（submit→poll job 生命周期 + 产物流式下载，ADR 0017 D2/D7）。

use async_trait::async_trait;

use crate::error::GenerationError;
use crate::types::{
    AudioGenerationOutcome, AudioGenerationRequest, GeneratedArtifact, ImageGenerationOutcome,
    ImageGenerationRequest, JobPoll, UpstreamJobRef, VideoGenerationRequest,
};

/// 同步图像生成 provider（如 [`crate::gemini::GeminiImageProvider`]）。
///
/// 实现负责：构造上游 wire 请求 → 调用 → 解析产物（解码 base64）+ 用量，归一到中立 [`ImageGenerationOutcome`]。
/// 凭证（上游 api key）在实现构造时注入**平台级默认**；调用方可经 `credential` 参数**per-call 覆盖**（BYOK per-org）。
///
/// **`credential` 约定（贯穿三个 trait）**：`Some(key)` = gateway 解析出的该 org 自备上游 key，覆盖 baked-in 平台
/// key（ADR 0017 D5「凭证解析复用 BYOK」）；`None` = 用构造时注入的平台级 key（无 BYOK 覆盖 / passthrough）。
#[async_trait]
pub trait ImageGenerationProvider: Send + Sync {
    /// 同步生成：`model` 为上游实际模型 id（gateway 已解析基名→实际 id）。`credential` 见 trait 文档。
    async fn generate_image(
        &self,
        model: &str,
        req: &ImageGenerationRequest,
        credential: Option<&str>,
    ) -> Result<ImageGenerationOutcome, GenerationError>;
}

/// 同步文生音（TTS）provider（如 [`crate::mimo::MimoTtsProvider`]）——与图像同属近同步小产物（ADR 0017 §4）。
///
/// 实现负责：构造上游 wire 请求 → 调用 → 解析音频产物（解码 base64）+ 用量，归一到中立
/// [`AudioGenerationOutcome`]。`credential` per-call BYOK 覆盖语义同 [`ImageGenerationProvider`]。
#[async_trait]
pub trait AudioGenerationProvider: Send + Sync {
    /// 同步合成：`model` 为上游实际模型 id。`credential` 见 [`ImageGenerationProvider`] 文档（per-call BYOK 覆盖）。
    async fn generate_audio(
        &self,
        model: &str,
        req: &AudioGenerationRequest,
        credential: Option<&str>,
    ) -> Result<AudioGenerationOutcome, GenerationError>;
}

/// 异步视频生成 provider（如 [`crate::seedance::SeedanceProvider`]）——submit→poll job 生命周期。
///
/// 与 [`ImageGenerationProvider`] 的同步单次不同：视频是异步任务（11s~6min），故拆三步——
/// `submit_video`（回上游 ref）/ `poll_job`（查终态 + 成功时给短时效产物 URL）/ `download_artifact`
/// （流式下载该 URL，带字节上限）。gateway 据此驱动 job 状态机 + 产物转存自家 S3（绝不透传过期 URL）。
#[async_trait]
pub trait VideoGenerationProvider: Send + Sync {
    /// 提交异步任务，回上游 job ref（task id）。`model` = 上游实际模型 id（gateway 已解析基名→实际 id）。
    /// `credential` 见 [`ImageGenerationProvider`] 文档（per-call BYOK 覆盖）。
    async fn submit_video(
        &self,
        model: &str,
        req: &VideoGenerationRequest,
        credential: Option<&str>,
    ) -> Result<UpstreamJobRef, GenerationError>;

    /// 轮询上游任务态。命中 `Succeeded` 时 [`JobPoll::artifact`] 带产物 URL（**短时效**）+ 用量。
    /// `credential` 见 [`ImageGenerationProvider`] 文档——poll 在客户端轮询的**独立请求**中发生，gateway 据 job 所属
    /// org 重解析该家凭证后传入（Veo poll 需 key；Seedance poll 亦需 ARK key）。
    async fn poll_job(
        &self,
        upstream_ref: &UpstreamJobRef,
        credential: Option<&str>,
    ) -> Result<JobPoll, GenerationError>;

    /// 流式下载产物（mp4），带**字节上限** `max_bytes`（超限即 [`GenerationError::ArtifactTooLarge`]，
    /// 防大对象灌内存）。返回字节 + MIME（content-type 缺失回退 `video/mp4`）。`credential` 见
    /// [`ImageGenerationProvider`] 文档——仅 Veo 同源下载需 key；Seedance 走上游签名 URL，忽略此参数。
    async fn download_artifact(
        &self,
        url: &str,
        max_bytes: u64,
        credential: Option<&str>,
    ) -> Result<GeneratedArtifact, GenerationError>;
}
