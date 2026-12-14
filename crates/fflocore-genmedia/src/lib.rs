//! 生成子系统（ADR 0017）——图像/视频/音频生成类模型的上游接入层。
//!
//! 与 chat 推理面（`fflocore-ir` → `fflocore-kernel`）**根本不同**：生成类是异步 job（视频）/ 二进制产物 /
//! 非 token 计费维度，故**旁路 TZ kernel**，落本 kernel-free crate（仿 `fflocore-retention`，**绝不**链接
//! `tensorzero*`）。客户端面/计费/产物中继/审计在 gateway 侧装配（复用 vkey/org/S3/账本，见 ADR 0017 §3）。
//!
//! **分期**（ADR 0017 D7）：
//! - **切片 1（图像同步）**：[`ImageGenerationProvider`] + [`gemini::GeminiImageProvider`]——
//!   Nano Banana Pro（`gemini-3-pro-image`）走 `generateContent` 出图模态，同步单次返回，
//!   产物是 `inlineData` base64 图，用量按 token（映射网关 `IrUsage` 入既有账本）。
//! - **切片 2（视频异步）**：[`VideoGenerationProvider`] + [`seedance::SeedanceProvider`]——
//!   火山方舟 Seedance 走 task API（submit→poll），产物是**短时效 mp4 URL**（须下载转存），
//!   用量按 `completion_tokens`（同图像，映射 `IrUsage.output_tokens` 入既有账本）。job 状态机
//!   [`JobStatus`]（`pending→running→succeeded|failed|expired`）+ 上游 ref 内部映射（绝不外泄）。
//! - **切片 3a（本批，视频异步·第二家）**：[`veo::VeoProvider`]——Google Veo 走 Gemini AI Studio **异步 LRO**
//!   （submit `:predictLongRunning` → 轮询 operation 看 `done`），产物 URI 须带 `x-goog-api-key` 下载（与 Seedance
//!   预签名 URL 不同，安全闸见 [`veo`]）。Veo 按**秒**计（ADR 0017 D4 非 token 维）——provider 报零 token，
//!   按秒账本扩维 + gateway 接线留切片 3b。**纯 additive crate 地基**（无 gateway/metering/schema 改动）。
//! - **切片 3b（文生音 TTS）**：[`mimo::MimoTtsProvider`]——小米 MiMo TTS（`mimo-v2.5-tts` 系列）借
//!   **chat-completions** wire 出音频（文本放 `assistant`、`audio:{format,voice}` 触发 TTS、产物 base64 内联在
//!   `choices[].message.audio.data`）。与图像同属**近同步小产物**（ADR 0017 §4），骨架复用图像路径；MiMo TTS 限时
//!   免费 → 模型库显式 0 元/字符 → 按字符成本为 0。同步出音频抽象见 [`AudioGenerationProvider`]。
//! - **图像·第二家**：[`sensenova::SenseNovaImageProvider`]——商汤 `sensenova-u1-fast` / `sensenova-u1.5-lite` 走
//!   OpenAI 兼容 `/images/generations`（非 `generateContent`），`response_format=b64_json` 同步单次返回。
//!   这些模型此前被误接到 chat 路由（上游 `/chat/completions` 404「model is not found」）——它们
//!   `input_modalities:["text"]`/`output_modalities:["image"]`，只服务图像端点，故与 Gemini 并列图像 family。
//!
//! **per-org BYOK**：三个生成 trait 方法均带 `credential: Option<&str>` per-call 覆盖参（`Some`=org 自备 key、
//! `None`=平台级 baked-in key，ADR 0017 D5）；gateway 据 org 经 secrets 后端解析（见 `resolve_genmedia_credential`）。
//!
//! 本 crate 是**纯 additive 地基**（对齐 ADR 0010 PR-1）：定义生成抽象 + per-vendor 实现 + 离线单测/wiremock
//! 回归；gateway 运行期接线（PG job 表 + 惰性回源 + 产物转存）在 gateway 侧（切片 2b）。

pub mod error;
pub mod gemini;
pub mod mimo;
pub mod provider;
pub mod seedance;
pub mod sensenova;
pub mod types;
pub mod veo;

pub use error::GenerationError;
pub use gemini::GeminiImageProvider;
pub use mimo::MimoTtsProvider;
pub use provider::{AudioGenerationProvider, ImageGenerationProvider, VideoGenerationProvider};
pub use seedance::SeedanceProvider;
pub use sensenova::SenseNovaImageProvider;
pub use types::{
    AudioGenerationOutcome, AudioGenerationRequest, GeneratedArtifact, GenerationUsage,
    ImageGenerationOutcome, ImageGenerationRequest, InputImage, JobPoll, JobStatus, UpstreamJobRef,
    VideoArtifactRef, VideoGenerationRequest,
};
pub use veo::VeoProvider;

/// 非 2xx 上游响应体的最大读取量；避免错误页被无限灌入网关内存。
pub(crate) const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

/// 2xx 上游 JSON 元数据响应体（submit/poll）的最大读取量（审计 2026-09-23 F-12）：
/// 正常 submit/poll JSON 为 KB 量级，1 MiB 上限留足余量；半可信上游回超大 2xx 时
/// 截断读取并按 Parse 错误处理，不再无界灌入内存（客户端 300s 超时会放大窗口）。
pub(crate) const MAX_METADATA_BODY_BYTES: usize = 1024 * 1024;

/// 有界读取 2xx 上游 JSON 元数据响应体；超出 [`MAX_METADATA_BODY_BYTES`] 即截断。
/// 截断后 `serde_json::from_slice` 必然失败 → 归一为 [`GenerationError::Parse`]，调用方无需感知截断。
pub(crate) async fn read_limited_metadata_body(
    mut response: reqwest::Response,
) -> Result<Vec<u8>, GenerationError> {
    let mut body = Vec::with_capacity(64 * 1024);
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| GenerationError::Transport(e.without_url().to_string()))?
    {
        let remaining = MAX_METADATA_BODY_BYTES.saturating_sub(body.len());
        if remaining == 0 {
            break;
        }
        let take = remaining.min(chunk.len());
        body.extend_from_slice(&chunk[..take]);
        if take < chunk.len() {
            break;
        }
    }
    Ok(body)
}

/// 2xx 上游**产物**响应体（同步图像/音频 inline base64）的最大读取量（审计 run-1，对偶 F-12
/// 元数据 1 MiB 上限）：正常 inline base64 图/音频为个位 MiB 量级，64 MiB 留足余量且远低于
/// 视频产物 256 MiB（MAX_VIDEO_ARTIFACT_BYTES）的语义。此前 gemini/mimo/sensenova 成功路径
/// 用无上限 `resp.bytes()`——半可信上游可借单请求灌爆网关堆（veo/seedance 同类已修）。
pub(crate) const MAX_ARTIFACT_BODY_BYTES: usize = 64 * 1024 * 1024;

/// 有界读取 2xx 上游**产物**响应体；超出 [`MAX_ARTIFACT_BODY_BYTES`] 即截断。
/// 截断后 `serde_json::from_slice` 必然失败 → 归一为 [`GenerationError::Parse`]（与 F-12 同纪律）。
pub(crate) async fn read_limited_artifact_body(
    mut response: reqwest::Response,
) -> Result<Vec<u8>, GenerationError> {
    let mut body = Vec::with_capacity(1024 * 1024);
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| GenerationError::Transport(e.without_url().to_string()))?
    {
        let remaining = MAX_ARTIFACT_BODY_BYTES.saturating_sub(body.len());
        if remaining == 0 {
            break;
        }
        let take = remaining.min(chunk.len());
        body.extend_from_slice(&chunk[..take]);
        if take < chunk.len() {
            break;
        }
    }
    Ok(body)
}

/// 有界读取非 2xx 上游响应体；只保留错误摘要所需的前 64 KiB。
pub(crate) async fn read_limited_body(
    mut response: reqwest::Response,
) -> Result<Vec<u8>, GenerationError> {
    let mut body = Vec::with_capacity(MAX_ERROR_BODY_BYTES);
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| GenerationError::Transport(e.without_url().to_string()))?
    {
        let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(body.len());
        if remaining == 0 {
            break;
        }
        let take = remaining.min(chunk.len());
        body.extend_from_slice(&chunk[..take]);
        if take < chunk.len() {
            break;
        }
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    #[tokio::test]
    async fn read_error_body_is_bounded() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(400).set_body_bytes(vec![b'x'; MAX_ERROR_BODY_BYTES + 1]),
            )
            .mount(&server)
            .await;

        let response = reqwest::Client::new()
            .get(server.uri())
            .send()
            .await
            .expect("应收到假上游响应");
        let body = read_limited_body(response).await.expect("读取错误体应成功");
        assert_eq!(body.len(), MAX_ERROR_BODY_BYTES);
    }
}
