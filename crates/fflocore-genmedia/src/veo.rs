//! Google Veo 视频生成 provider（Gemini AI Studio 异步 LRO）——submit→poll operation 生命周期。
//!
//! 与 Seedance task API（[`crate::seedance`]）**同实现 [`VideoGenerationProvider`] 但 wire 形迥异**——
//! Veo 走 Google **长时运行操作（LRO）**：submit 回 operation name，轮询看 `done` 标志。
//!
//! wire 事实（ADR 0017 §1.2，已核官方文档 2026-06-16，两源交叉验证）：
//! - submit：`POST {base}/models/{model}:predictLongRunning`，鉴权 `x-goog-api-key`（AI Studio 静态 key，
//!   ADR 0017 D5 首期只走静态 key、避开 Vertex OAuth）；body =
//!   `{instances:[{prompt}], parameters:{aspectRatio, durationSeconds, resolution}}` → 回 `{name: ".../operations/…"}`。
//! - poll：`GET {base}/{operation.name}` → `{done, response.generateVideoResponse.generatedSamples[].video.uri}`
//!   （`done:false`/缺省=仍运行；`done:true`+`response`=成功；`done:true`+`error`=失败）。
//! - 下载：产物 URI 是 `generativelanguage.googleapis.com` **私有**下载 URL，**须带 `x-goog-api-key`**（无 key 403），
//!   且会 302 重定向到**同 host** 的 `/download/v1beta/files/…`（真机验证 2026-06-16；仍是上游域、仍需 key）——
//!   故 [`download_artifact`] 须：①禁自动重定向（reqwest 默认跨 host 转发自定义头，会把 key 漏给重定向目标）
//!   ②**逐跳按同源判**：同源（含上述同 host 重定向）才附 key、跨 host（真正的签名存储 URL、自带鉴权）裸取。
//! - 计费：Veo 按**秒**计（`durationSeconds` × 每秒价，ADR 0017 D4）——**非 token 维**。poll 响应不含 token usage，
//!   故本 provider 报零 token 用量（诚实）；按秒计费的账本扩维 + gateway 接线是**切片 3b**的事（metering 扩维逼出点）。

use async_trait::async_trait;
use reqwest::header::LOCATION;
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use std::time::Duration;

use crate::error::GenerationError;
use crate::provider::VideoGenerationProvider;
use crate::types::{
    GeneratedArtifact, GenerationUsage, JobPoll, JobStatus, UpstreamJobRef, VideoArtifactRef,
    VideoGenerationRequest,
};

/// 上游请求总超时。submit/poll 快，但 `download_artifact` 拉 mp4 大对象可能久——单 client 放宽到 300s
/// （对偶 [`crate::seedance`]）。
const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

/// 产物下载重定向最大跟随跳数（Veo 通常 1 跳：googleapis 下载 URL → 签名存储 URL）。有界防重定向环。
const MAX_DOWNLOAD_REDIRECTS: usize = 5;

/// Google Veo 视频 provider：构造时注入 `api_base`（如 `https://generativelanguage.googleapis.com/v1beta`）+ 静态 api key。
#[derive(Debug)]
pub struct VeoProvider {
    /// submit/poll 用（默认自动重定向；这两个端点本不重定向）。
    http: reqwest::Client,
    /// 产物下载专用：**禁自动重定向**——手动跟随、绝不把 `x-goog-api-key` 跨 host 透传给重定向目标；
    /// 且装 SSRF-safe DNS 解析器（连接期钉死已校验 IP，闭合 rebind TOCTOU，B4——下载 URL 来自上游响应可控）。
    download_http: reqwest::Client,
    /// 无尾斜杠端点；submit URL = `{api_base}/models/{model}:predictLongRunning`。
    api_base: String,
    /// `x-goog-api-key`（SecretString → Debug 脱敏，绝不入日志）。
    api_key: SecretString,
}

impl VeoProvider {
    /// 构造（设总超时 + 下载禁自动重定向）。`api_base` 尾斜杠会被去除。
    pub fn new(api_base: &str, api_key: &str) -> Result<Self, GenerationError> {
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|e| GenerationError::Transport(e.without_url().to_string()))?;
        // 下载客户端经 fflocore-net SSRF-safe 构造（自定义 DNS resolver 钉死已校验 IP）：下载 URL 来自上游
        // 轮询响应、可被攻陷上游塑成内网地址，连接期 IP 校验闭合 validate-then-connect 的 rebind TOCTOU（B4）。
        // 审计 2026-09-23 F-04：loopback 策略改走 production_loopback_blocked（release 恒收紧，不再依赖部署件设 env）。
        let download_http = fflocore_net::ssrf_guarded_client_builder_with(
            fflocore_net::production_loopback_blocked(),
        )
        .timeout(REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| GenerationError::Transport(e.without_url().to_string()))?;
        Ok(Self {
            http,
            download_http,
            api_base: api_base.trim_end_matches('/').to_string(),
            api_key: SecretString::from(api_key.to_string()),
        })
    }
}

#[async_trait]
impl VideoGenerationProvider for VeoProvider {
    async fn submit_video(
        &self,
        model: &str,
        req: &VideoGenerationRequest,
        credential: Option<&str>,
    ) -> Result<UpstreamJobRef, GenerationError> {
        if req.prompt.trim().is_empty() {
            return Err(GenerationError::BadRequest("prompt 不能为空".into()));
        }
        // per-call BYOK 覆盖：org 自备 key 优先，否则用构造时注入的平台级 key。
        let api_key = credential.unwrap_or_else(|| self.api_key.expose_secret());
        // Veo 图生视频用 **inline base64** 首帧（`instances[].image.bytesBase64Encoded`）——**不接受 URL**（与 Seedance 不同）。
        // 配了 URL 即拒（防静默忽略导致客户端以为生效）；inline 走下方 build_submit。
        if req.first_frame_image_url.is_some() {
            return Err(GenerationError::BadRequest(
                "Veo 图生视频须用 inline base64 首帧（first_frame_image_inline），不接受 URL"
                    .into(),
            ));
        }
        let body = build_submit(req);
        let url = format!("{}/models/{}:predictLongRunning", self.api_base, model);
        let resp = self
            .http
            .post(&url)
            .header("x-goog-api-key", api_key)
            .json(&body)
            .send()
            .await
            .map_err(|e| GenerationError::Transport(e.without_url().to_string()))?;
        let status = resp.status();
        // 审计 2026-09-23 F-12：2xx 元数据体同样有界读取（1 MiB），半可信上游超大响应不再无界灌内存。
        let bytes = if status.is_success() {
            crate::read_limited_metadata_body(resp).await?
        } else {
            crate::read_limited_body(resp).await?
        };
        if !status.is_success() {
            return Err(GenerationError::Upstream {
                status: status.as_u16(),
                detail: truncate_detail(&bytes),
            });
        }
        let parsed: SubmitResp =
            serde_json::from_slice(&bytes).map_err(|e| GenerationError::Parse(e.to_string()))?;
        if parsed.name.trim().is_empty() {
            return Err(GenerationError::Parse(
                "submit 响应缺 operation name".into(),
            ));
        }
        Ok(UpstreamJobRef(parsed.name))
    }

    async fn poll_job(
        &self,
        upstream_ref: &UpstreamJobRef,
        credential: Option<&str>,
    ) -> Result<JobPoll, GenerationError> {
        // per-call BYOK 覆盖（同 submit）。
        let api_key = credential.unwrap_or_else(|| self.api_key.expose_secret());
        // operation name 形如 `models/veo-…/operations/…`（无版本前缀、可能带前导斜杠）——拼到 api_base 后。
        let name = upstream_ref.0.trim_start_matches('/');
        let url = format!("{}/{}", self.api_base, name);
        let resp = self
            .http
            .get(&url)
            .header("x-goog-api-key", api_key)
            .send()
            .await
            .map_err(|e| GenerationError::Transport(e.without_url().to_string()))?;
        let status = resp.status();
        // 审计 2026-09-23 F-12：2xx 元数据体同样有界读取（1 MiB），半可信上游超大响应不再无界灌内存。
        let bytes = if status.is_success() {
            crate::read_limited_metadata_body(resp).await?
        } else {
            crate::read_limited_body(resp).await?
        };
        if !status.is_success() {
            return Err(GenerationError::Upstream {
                status: status.as_u16(),
                detail: truncate_detail(&bytes),
            });
        }
        parse_poll(&bytes)
    }

    async fn download_artifact(
        &self,
        url: &str,
        max_bytes: u64,
        credential: Option<&str>,
    ) -> Result<GeneratedArtifact, GenerationError> {
        // per-call BYOK 覆盖（同 submit/poll）：同源跳附此 key。
        let api_key = credential.unwrap_or_else(|| self.api_key.expose_secret());
        // 安全闸：仅当产物 URL 与上游 API **同源**（scheme+host+port）时才附 `x-goog-api-key`（防把 key 漏给上游响应里的非预期域）。
        // Veo 下载 URI 本就在 generativelanguage.googleapis.com，命中 → 首跳带 key。重定向同样按同源逐跳判（见下循环）。
        let trusted_first_hop = same_origin(url, &self.api_base);
        let mut current = url.to_string();
        // 出站 SSRF 守卫（审计 P0-3 / FINDING-3）：下载目标 URI 来自上游响应（可控），取前校验目标 IP 非内网黑段
        // （`169.254.169.254` 云元数据 / RFC1918 / CGNAT）。download_http 已禁自动重定向 + 下方手动逐跳，
        // 故对**每个**重定向目标同样校验（见循环）→ 完整闭合，无 rebind-via-redirect 旁路。
        fflocore_net::validate_outbound_url_with(
            &current,
            fflocore_net::production_loopback_blocked(),
        )
        .await
        .map_err(|e| {
            GenerationError::Transport(format!(
                "产物 URL 未通过出站 SSRF 校验（拒取，防内网侦察）: {e}"
            ))
        })?;
        let mut resp = {
            let mut rb = self.download_http.get(&current);
            if trusted_first_hop {
                rb = rb.header("x-goog-api-key", api_key);
            }
            rb.send()
                .await
                .map_err(|e| GenerationError::Transport(e.without_url().to_string()))?
        };
        // 手动跟随重定向（禁了自动重定向）：key 只附给**与上游 API 同源**的跳。真机验证（2026-06-16）：Veo 的
        // `:download` URI 会 302 到**同 host** 的 `/download/v1beta/files/…`，仍是 generativelanguage.googleapis.com、
        // **仍需 key**（裸取 → 403）；唯有跳到**别的 host**（真正的签名存储 URL、自带鉴权）才剥 key——绝不把 key 漏给非上游域。
        let mut hops = 0;
        while resp.status().is_redirection() {
            if hops >= MAX_DOWNLOAD_REDIRECTS {
                return Err(GenerationError::Transport("产物下载重定向过多".into()));
            }
            let loc = resp
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| GenerationError::Parse("产物下载重定向缺 Location".into()))?;
            // Location 可能相对——以当前 URL 为基解析为绝对。
            current = reqwest::Url::parse(&current)
                .and_then(|base| base.join(loc))
                .map(|u| u.to_string())
                .map_err(|e| GenerationError::Parse(format!("重定向 Location 非法: {e}")))?;
            // SSRF：重定向目标同样可被上游塑形（302→内网）→ 逐跳取前校验。
            fflocore_net::validate_outbound_url_with(
                &current,
                fflocore_net::production_loopback_blocked(),
            )
            .await
            .map_err(|e| {
                GenerationError::Transport(format!("重定向目标未通过出站 SSRF 校验（拒取）: {e}"))
            })?;
            let mut rb = self.download_http.get(&current);
            if same_origin(&current, &self.api_base) {
                rb = rb.header("x-goog-api-key", api_key);
            }
            resp = rb
                .send()
                .await
                .map_err(|e| GenerationError::Transport(e.without_url().to_string()))?;
            hops += 1;
        }
        let status = resp.status();
        if !status.is_success() {
            let bytes = crate::read_limited_body(resp).await?;
            return Err(GenerationError::Upstream {
                status: status.as_u16(),
                detail: truncate_detail(&bytes),
            });
        }
        collect_artifact(resp, max_bytes).await
    }
}

/// 流式累积响应体 → 产物（先验 Content-Length、运行期再守上限、嗅探 MIME）。对偶 [`crate::seedance`] 的下载尾段。
async fn collect_artifact(
    mut resp: reqwest::Response,
    max_bytes: u64,
) -> Result<GeneratedArtifact, GenerationError> {
    // 先验 Content-Length（若上游给了）——超限即拒、不开始下载（fail-fast 省带宽）。
    if let Some(len) = resp.content_length()
        && len > max_bytes
    {
        return Err(GenerationError::ArtifactTooLarge {
            limit_bytes: max_bytes,
        });
    }
    let mime = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split(';').next().unwrap_or(s).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "video/mp4".to_string());
    // 流式累积 + 运行期上限（防上游未给/谎报 Content-Length 时撑爆内存）。`chunk()` 不需 reqwest `stream` feature。
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| GenerationError::Transport(e.without_url().to_string()))?
    {
        if buf.len() as u64 + chunk.len() as u64 > max_bytes {
            return Err(GenerationError::ArtifactTooLarge {
                limit_bytes: max_bytes,
            });
        }
        buf.extend_from_slice(&chunk);
    }
    if buf.is_empty() {
        return Err(GenerationError::NoArtifact);
    }
    Ok(GeneratedArtifact {
        bytes: buf,
        mime_type: mime,
    })
}

/// 产物 URL 与上游 API 是否**同源**（scheme + host + port 全等）——凭证仅附给上游自家源，安全闸。
/// 只比 host 不够：上游响应若塞 `http://…googleapis.com/…`（scheme 降级）或异常端口，仍会骗到 key；
/// 故 scheme/port 一并核（Veo 下载 URI 恒 https + 默认 443，命中）。任一解析失败/缺 host → false（不附 key，更安全）。
fn same_origin(url: &str, api_base: &str) -> bool {
    match (reqwest::Url::parse(url), reqwest::Url::parse(api_base)) {
        (Ok(u), Ok(b)) => {
            u.host_str().is_some()
                && u.scheme() == b.scheme()
                && u.host_str() == b.host_str()
                && u.port_or_known_default() == b.port_or_known_default()
        }
        _ => false,
    }
}

// ───────────────────────── 上游 wire：submit 请求侧 ─────────────────────────

#[derive(Debug, Serialize)]
struct PredictReq {
    instances: Vec<Instance>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parameters: Option<Parameters>,
}

#[derive(Debug, Serialize)]
struct Instance {
    prompt: String,
    /// 图生视频首帧（inline base64）。`None` = 纯文生视频。
    #[serde(skip_serializing_if = "Option::is_none")]
    image: Option<VeoImage>,
}

/// Veo 首帧图（上游 `instances[].image`）。Veo `predict`（AI Studio / Vertex）用**扁平**
/// `{bytesBase64Encoded, mimeType}`——**不是** Gemini generateContent 的 `inlineData{mimeType,data}` 嵌套
/// （那是 content `Part` 的约定，Veo 的 `Image` 类型不认）。真机核实（2026-06-16，veo-3.1-generate-preview）：
/// 用 `inlineData` 上游返 400「`inlineData` isn't supported by this model」，用 `bytesBase64Encoded` 返 200；
/// 两源交叉：google-genai SDK `_Image_to_mldev`/`_Image_to_vertex` 均序列化为此扁平形。
#[derive(Debug, Serialize)]
struct VeoImage {
    #[serde(rename = "bytesBase64Encoded")]
    bytes_base64_encoded: String,
    #[serde(rename = "mimeType")]
    mime_type: String,
}

#[derive(Debug, Serialize)]
struct Parameters {
    #[serde(rename = "aspectRatio", skip_serializing_if = "Option::is_none")]
    aspect_ratio: Option<String>,
    #[serde(rename = "durationSeconds", skip_serializing_if = "Option::is_none")]
    duration_seconds: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resolution: Option<String>,
}

/// 构造 Veo `predictLongRunning` body（纯函数，可单测）。文生视频（prompt）或图生视频（+inline base64 首帧）；
/// 三参全缺时省略 `parameters`（不发空对象）。watermark 字段 Veo 不暴露（SynthID 恒加），忽略。
fn build_submit(req: &VideoGenerationRequest) -> PredictReq {
    let parameters = match (&req.aspect_ratio, &req.resolution, req.duration_seconds) {
        (None, None, None) => None,
        (aspect_ratio, resolution, duration_seconds) => Some(Parameters {
            aspect_ratio: aspect_ratio.clone(),
            duration_seconds,
            resolution: resolution.clone(),
        }),
    };
    let image = req.first_frame_image_inline.as_ref().map(|img| VeoImage {
        bytes_base64_encoded: img.data_base64.clone(),
        mime_type: img.mime_type.clone(),
    });
    PredictReq {
        instances: vec![Instance {
            prompt: req.prompt.clone(),
            image,
        }],
        parameters,
    }
}

// ───────────────────────── 上游 wire：submit / poll 响应侧 ─────────────────────────

#[derive(Debug, Deserialize)]
struct SubmitResp {
    #[serde(default)]
    name: String,
}

/// LRO operation 轮询响应：`done` 标志 + `response`（成功）/`error`（失败）。
#[derive(Debug, Deserialize)]
struct OperationResp {
    #[serde(default)]
    done: bool,
    #[serde(default)]
    response: Option<OpResponse>,
    #[serde(default)]
    error: Option<OpError>,
}

#[derive(Debug, Deserialize)]
struct OpResponse {
    #[serde(rename = "generateVideoResponse", default)]
    generate_video_response: Option<GenVideoResp>,
}

#[derive(Debug, Deserialize)]
struct GenVideoResp {
    // 官方 REST 文档为 `generatedSamples`；部分 SDK/版本措辞 `generatedVideos`——alias 兼容两形（同 gemini.rs 对
    // responseFormat 命名歧义的稳健处理；真机核实形见 handoff）。
    #[serde(rename = "generatedSamples", alias = "generatedVideos", default)]
    generated_samples: Vec<GenSample>,
}

#[derive(Debug, Deserialize)]
struct GenSample {
    #[serde(default)]
    video: Option<VideoObj>,
}

#[derive(Debug, Deserialize)]
struct VideoObj {
    #[serde(default)]
    uri: String,
}

#[derive(Debug, Deserialize)]
struct OpError {
    #[serde(default)]
    message: String,
    #[serde(rename = "raiMediaFilteredReasons", default)]
    rai_media_filtered_reasons: Vec<String>,
}

/// 解析 Veo LRO 轮询响应 → 中立 [`JobPoll`]（纯函数，可单测）。
///
/// `done:false`/缺省 → `Running`（Veo 无单独 queued 态，运行中统归 Running）；`done:true`+`error` → `Failed`
/// （携脱敏摘要）；`done:true`+成功 → 取 `generatedSamples[0].video.uri`，空则 `Failed` 终态。
/// **用量恒零 token**（Veo 按秒计、poll 无 token usage；按秒账本扩维在切片 3b）。
fn parse_poll(body: &[u8]) -> Result<JobPoll, GenerationError> {
    let resp: OperationResp =
        serde_json::from_slice(body).map_err(|e| GenerationError::Parse(e.to_string()))?;

    if !resp.done {
        return Ok(JobPoll {
            status: JobStatus::Running,
            artifact: None,
            detail: None,
        });
    }
    if let Some(err) = resp.error {
        let mut details = Vec::new();
        if !err.message.trim().is_empty() {
            details.push(err.message);
        }
        if !err.rai_media_filtered_reasons.is_empty() {
            details.push(format!(
                "安全过滤原因: {}",
                err.rai_media_filtered_reasons.join(", ")
            ));
        }
        let detail = (!details.is_empty()).then(|| truncate_detail(details.join("; ").as_bytes()));
        return Ok(JobPoll {
            status: JobStatus::Failed,
            artifact: None,
            detail,
        });
    }
    let uri = resp
        .response
        .as_ref()
        .and_then(|r| r.generate_video_response.as_ref())
        .and_then(|g| g.generated_samples.first())
        .and_then(|s| s.video.as_ref())
        .map(|v| v.uri.trim().to_string())
        .unwrap_or_default();
    if uri.is_empty() {
        return Ok(JobPoll {
            status: JobStatus::Failed,
            artifact: None,
            detail: Some("上游完成但无视频产物".into()),
        });
    }
    Ok(JobPoll {
        status: JobStatus::Succeeded,
        // Veo 按秒计——零 token 用量（账本按秒扩维在切片 3b，gateway 据 job 行存的 durationSeconds 计）。
        artifact: Some(VideoArtifactRef {
            video_url: uri,
            usage: GenerationUsage::default(),
        }),
        detail: None,
    })
}

/// 上游错误体截断摘要（最多 256 字节、按 char 边界截，不回显敏感原文全文）。对偶 [`crate::seedance`]。
fn truncate_detail(bytes: &[u8]) -> String {
    let s = String::from_utf8_lossy(bytes);
    let mut out = String::new();
    for ch in s.chars() {
        if out.len() + ch.len_utf8() > 256 {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body_json(req: &VideoGenerationRequest) -> serde_json::Value {
        serde_json::to_value(build_submit(req)).unwrap()
    }

    #[test]
    fn build_submit_text_to_video_shape() {
        let req = VideoGenerationRequest {
            prompt: "海浪拍打礁石，慢镜头".into(),
            aspect_ratio: Some("16:9".into()),
            resolution: Some("1080p".into()),
            duration_seconds: Some(8),
            ..Default::default()
        };
        let v = body_json(&req);
        assert_eq!(v["instances"][0]["prompt"], "海浪拍打礁石，慢镜头");
        assert_eq!(v["parameters"]["aspectRatio"], "16:9");
        assert_eq!(v["parameters"]["resolution"], "1080p");
        assert_eq!(v["parameters"]["durationSeconds"], 8);
        // 单实例文生视频，无 image。
        assert_eq!(v["instances"].as_array().unwrap().len(), 1);
        assert!(v["instances"][0].get("image").is_none());
    }

    #[test]
    fn build_submit_omits_parameters_when_all_absent() {
        let req = VideoGenerationRequest {
            prompt: "a sunrise".into(),
            ..Default::default()
        };
        let v = body_json(&req);
        assert!(
            v.get("parameters").is_none(),
            "三参全缺时不发空 parameters 对象"
        );
        assert_eq!(v["instances"][0]["prompt"], "a sunrise");
    }

    #[test]
    fn build_submit_image_to_video_emits_bytes_base64_encoded() {
        use crate::types::InputImage;
        let req = VideoGenerationRequest {
            prompt: "她缓缓转头微笑".into(),
            first_frame_image_inline: Some(InputImage {
                mime_type: "image/png".into(),
                data_base64: "QUJD".into(), // "ABC"
            }),
            ..Default::default()
        };
        let v = body_json(&req);
        assert_eq!(v["instances"][0]["prompt"], "她缓缓转头微笑");
        // 图生视频 → instances[].image.{bytesBase64Encoded,mimeType}（Veo predict 扁平形，真机核实 2026-06-16：
        // 上游对 `inlineData` 返 400「isn't supported by this model」，仅认 `bytesBase64Encoded`）。
        assert_eq!(v["instances"][0]["image"]["bytesBase64Encoded"], "QUJD");
        assert_eq!(v["instances"][0]["image"]["mimeType"], "image/png");
        // 绝不再发旧的 inlineData 嵌套（回归守卫）。
        assert!(v["instances"][0]["image"].get("inlineData").is_none());
    }

    #[test]
    fn parse_poll_running_when_not_done() {
        // done 缺省 = false = 仍运行。
        let poll =
            parse_poll(serde_json::json!({"name": "op/1"}).to_string().as_bytes()).expect("应解析");
        assert_eq!(poll.status, JobStatus::Running);
        assert!(!poll.status.is_terminal());
        assert!(poll.artifact.is_none());
    }

    #[test]
    fn parse_poll_succeeded_extracts_uri_with_zero_token_usage() {
        let wire = serde_json::json!({
            "name": "op/1",
            "done": true,
            "response": {"generateVideoResponse": {"generatedSamples": [
                {"video": {"uri": "https://generativelanguage.googleapis.com/v1beta/files/x:download?alt=media", "mimeType": "video/mp4"}}
            ]}}
        });
        let poll = parse_poll(wire.to_string().as_bytes()).expect("应解析");
        assert_eq!(poll.status, JobStatus::Succeeded);
        let art = poll.artifact.expect("成功须带产物");
        assert_eq!(
            art.video_url,
            "https://generativelanguage.googleapis.com/v1beta/files/x:download?alt=media"
        );
        // Veo 按秒计——provider 报零 token（按秒账本扩维在 3b）。
        assert_eq!(art.usage, GenerationUsage::default());
    }

    #[test]
    fn parse_poll_accepts_generated_videos_alias() {
        let wire = serde_json::json!({
            "done": true,
            "response": {"generateVideoResponse": {"generatedVideos": [
                {"video": {"uri": "https://generativelanguage.googleapis.com/x"}}
            ]}}
        });
        let poll = parse_poll(wire.to_string().as_bytes()).expect("应解析 generatedVideos 别名");
        assert_eq!(poll.status, JobStatus::Succeeded);
        assert_eq!(
            poll.artifact.unwrap().video_url,
            "https://generativelanguage.googleapis.com/x"
        );
    }

    #[test]
    fn parse_poll_done_with_error_is_failed_with_detail() {
        let wire = serde_json::json!({
            "done": true,
            "error": {"code": 3, "message": "prompt rejected by safety filters"}
        });
        let poll = parse_poll(wire.to_string().as_bytes()).expect("应解析");
        assert_eq!(poll.status, JobStatus::Failed);
        assert!(poll.artifact.is_none(), "失败不带产物");
        assert_eq!(
            poll.detail.as_deref(),
            Some("prompt rejected by safety filters")
        );
    }

    #[test]
    fn parse_poll_done_with_rai_filtered_reasons_includes_detail() {
        let wire = serde_json::json!({
            "done": true,
            "error": {
                "message": "content blocked",
                "raiMediaFilteredReasons": ["violence", "safety policy"]
            }
        });
        let poll = parse_poll(wire.to_string().as_bytes()).expect("应解析");
        assert_eq!(poll.status, JobStatus::Failed);
        let detail = poll.detail.expect("安全过滤失败应带 detail");
        assert!(detail.contains("content blocked"));
        assert!(detail.contains("violence"));
        assert!(detail.contains("safety policy"));
    }

    #[test]
    fn parse_poll_done_without_video_is_failed_terminal() {
        let wire = serde_json::json!({"done": true, "response": {"generateVideoResponse": {"generatedSamples": []}}});
        let poll = parse_poll(wire.to_string().as_bytes()).expect("应构造成失败终态");
        assert_eq!(poll.status, JobStatus::Failed);
        assert!(poll.artifact.is_none());
        assert_eq!(poll.detail.as_deref(), Some("上游完成但无视频产物"));
    }

    #[test]
    fn same_origin_guards_credential_attachment() {
        let base = "https://generativelanguage.googleapis.com/v1beta";
        // 上游自家源 → 命中（首跳附 key）。
        assert!(same_origin(
            "https://generativelanguage.googleapis.com/v1beta/files/x:download?alt=media",
            base
        ));
        // 非预期域（即便上游响应把它塞进 uri）→ 不命中（绝不附 key）。
        assert!(!same_origin("https://evil.example.com/steal", base));
        // 同 host 但 scheme 降级到 http → 不命中（防明文泄漏 key）。
        assert!(!same_origin(
            "http://generativelanguage.googleapis.com/v1beta/x",
            base
        ));
        // 解析失败 → 不命中（更安全）。
        assert!(!same_origin("not a url", base));
    }

    /// 出站 SSRF 守卫接线（审计 P0-3）：上游塑形的下载 URI 指向云元数据 → 首跳取前即拒。
    /// IP 字面量不触网络 DNS。
    #[tokio::test]
    async fn download_artifact_rejects_ssrf_target() {
        let p = VeoProvider::new("https://generativelanguage.googleapis.com", "k").unwrap();
        let err = p
            .download_artifact("http://169.254.169.254/latest/meta-data/", 1024, None)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, GenerationError::Transport(m) if m.contains("SSRF")),
            "下载 URI 指向内网应被出站 SSRF 守卫拒绝，got {err:?}"
        );
    }
}
