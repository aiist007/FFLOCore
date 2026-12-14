//! 火山方舟 Seedance 视频生成 provider（异步 task API）——submit→poll job 生命周期。
//!
//! 与图像 [`crate::gemini`] 的同步单次不同：Seedance 是**异步任务**——submit 立即回 task id，
//! 产物（mp4）经轮询在终态拿到一个**短时效 URL**（TOS 24h 过期），故必须 `download_artifact`
//! 立即流式下载转存（ADR 0017 D3，绝不透传过期 URL 给客户端）。
//!
//! wire 事实（ADR 0017 §1.2，已核官方文档/契约 2026-06-15）：
//! - submit：`POST {base}/contents/generations/tasks`，鉴权 `Authorization: Bearer $ARK_KEY`；
//!   body = `{model, content:[{type:text,text},(可选 {type:image_url,image_url:{url},role:first_frame})],
//!   resolution, ratio, duration, watermark}` → 回 `{id}`（task id，`cgt-…`）。
//! - poll：`GET {base}/contents/generations/tasks/{id}` → `{status, content:{video_url}, usage:{completion_tokens}}`；
//!   `status ∈ queued/running/succeeded/failed/cancelled/expired`。
//! - 计费：`usage.completion_tokens`（**仅成功计**）——映射网关 `IrUsage.output_tokens` 入既有账本（ADR 0017 D4，同图像）。

use async_trait::async_trait;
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
/// （对偶 [`crate::gemini`] 出图 120s，按视频产物量级再放大）。
const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

/// 产物下载重定向最大跟随跳数（有界防重定向环）。对偶 [`crate::veo`]。
const MAX_DOWNLOAD_REDIRECTS: usize = 5;

/// Seedance 视频 provider：构造时注入 `api_base`（如 `https://ark.cn-beijing.volces.com/api/v3`）+ ARK key。
#[derive(Debug)]
pub struct SeedanceProvider {
    http: reqwest::Client,
    /// 产物下载专用：**禁自动重定向**——手动逐跳跟随并对每跳目标做 SSRF 校验（防 302→内网旁路，审计 P0-3）。
    download_http: reqwest::Client,
    /// 无尾斜杠端点；submit URL = `{api_base}/contents/generations/tasks`。
    api_base: String,
    /// `Authorization: Bearer {key}`（SecretString → Debug 脱敏，绝不入日志）。
    api_key: SecretString,
}

impl SeedanceProvider {
    /// 构造（设总超时）。`api_base` 尾斜杠会被去除。
    pub fn new(api_base: &str, api_key: &str) -> Result<Self, GenerationError> {
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|e| GenerationError::Transport(e.without_url().to_string()))?;
        // 下载专用 client：禁自动重定向，下方手动逐跳 + 每跳 SSRF 校验（防重定向旁路）；经 fflocore-net
        // SSRF-safe 构造（自定义 DNS resolver 钉死已校验 IP），连接期 IP 校验闭合下载 URL 的 rebind TOCTOU（B4）。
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

    /// `Authorization: Bearer {key}`——`credential` per-call BYOK 覆盖（org 自备 ARK key 优先），否则平台级 key。
    fn bearer(&self, credential: Option<&str>) -> String {
        format!(
            "Bearer {}",
            credential.unwrap_or_else(|| self.api_key.expose_secret())
        )
    }
}

#[async_trait]
impl VideoGenerationProvider for SeedanceProvider {
    async fn submit_video(
        &self,
        model: &str,
        req: &VideoGenerationRequest,
        credential: Option<&str>,
    ) -> Result<UpstreamJobRef, GenerationError> {
        if req.prompt.trim().is_empty() {
            return Err(GenerationError::BadRequest("prompt 不能为空".into()));
        }
        if req.first_frame_image_inline.is_some() {
            return Err(GenerationError::BadRequest(
                "Seedance 不支持 first_frame_image_inline，请改用 first_frame_image_url".into(),
            ));
        }
        let body = build_submit(model, req);
        let url = format!("{}/contents/generations/tasks", self.api_base);
        let resp = self
            .http
            .post(&url)
            .header("Authorization", self.bearer(credential))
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
        if parsed.id.trim().is_empty() {
            return Err(GenerationError::Parse("submit 响应缺 task id".into()));
        }
        Ok(UpstreamJobRef(parsed.id))
    }

    async fn poll_job(
        &self,
        upstream_ref: &UpstreamJobRef,
        credential: Option<&str>,
    ) -> Result<JobPoll, GenerationError> {
        let url = format!(
            "{}/contents/generations/tasks/{}",
            self.api_base, upstream_ref.0
        );
        let resp = self
            .http
            .get(&url)
            .header("Authorization", self.bearer(credential))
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
        _credential: Option<&str>,
    ) -> Result<GeneratedArtifact, GenerationError> {
        // 产物 URL 是上游签名 URL（无需 ARK 鉴权）；不带 Authorization 头（绝不把 ARK key 漏给第三方对象存储域）。
        // `_credential` 忽略：Seedance 走签名 URL，下载无凭证（BYOK 覆盖对下载无意义）。
        //
        // 出站 SSRF 守卫（审计 P0-3 / FINDING-3）：`url` 来自上游 poll 返回的 `video_url`，被攻陷 / 恶意上游
        // 可塑形它指向内网（`169.254.169.254` 云元数据 / RFC1918 / CGNAT / loopback）→ 把网关当 SSRF 跳板。
        // download_http 禁自动重定向 → 手动逐跳跟随，对**每个**目标（含重定向 Location）取前校验 → 无 302→内网旁路。
        let mut current = url.to_string();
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
        let mut resp = self
            .download_http
            .get(&current)
            .send()
            .await
            .map_err(|e| GenerationError::Transport(e.without_url().to_string()))?;
        let mut hops = 0;
        while resp.status().is_redirection() {
            if hops >= MAX_DOWNLOAD_REDIRECTS {
                return Err(GenerationError::Transport("产物下载重定向过多".into()));
            }
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| GenerationError::Parse("产物下载重定向缺 Location".into()))?;
            current = reqwest::Url::parse(&current)
                .and_then(|base| base.join(loc))
                .map(|u| u.to_string())
                .map_err(|e| GenerationError::Parse(format!("重定向 Location 非法: {e}")))?;
            // 重定向目标同样可被上游塑形（302→内网）→ 逐跳取前校验。
            fflocore_net::validate_outbound_url_with(
                &current,
                fflocore_net::production_loopback_blocked(),
            )
            .await
            .map_err(|e| {
                GenerationError::Transport(format!("重定向目标未通过出站 SSRF 校验（拒取）: {e}"))
            })?;
            resp = self
                .download_http
                .get(&current)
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
        // 大小上限**先验 Content-Length**（若上游给了）——超限即拒、不开始下载（fail-fast 省带宽）。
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
}

// ───────────────────────── 上游 wire：submit 请求侧 ─────────────────────────

#[derive(Debug, Serialize)]
struct SubmitReq {
    model: String,
    content: Vec<ContentItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resolution: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ratio: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration: Option<u32>,
    watermark: bool,
}

/// content 数组项：`{type:text,text}` 或 `{type:image_url,image_url:{url},role}`（贴 Seedance 原生形状）。
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ContentItem {
    Text {
        text: String,
    },
    ImageUrl {
        image_url: UrlObj,
        #[serde(skip_serializing_if = "Option::is_none")]
        role: Option<String>,
    },
}

#[derive(Debug, Serialize)]
struct UrlObj {
    url: String,
}

/// 构造 Seedance submit body（纯函数，可单测）：文本提示恒在前；有首帧图则追加
/// `image_url`（`role:first_frame`，对齐官方图生视频示例）。
fn build_submit(model: &str, req: &VideoGenerationRequest) -> SubmitReq {
    let mut content = vec![ContentItem::Text {
        text: req.prompt.clone(),
    }];
    if let Some(url) = &req.first_frame_image_url {
        content.push(ContentItem::ImageUrl {
            image_url: UrlObj { url: url.clone() },
            role: Some("first_frame".to_string()),
        });
    }
    SubmitReq {
        model: model.to_string(),
        content,
        resolution: req.resolution.clone(),
        ratio: req.aspect_ratio.clone(),
        duration: req.duration_seconds,
        watermark: req.watermark,
    }
}

// ───────────────────────── 上游 wire：submit / poll 响应侧 ─────────────────────────

#[derive(Debug, Deserialize)]
struct SubmitResp {
    #[serde(default)]
    id: String,
}

#[derive(Debug, Deserialize)]
struct PollResp {
    #[serde(default)]
    status: String,
    #[serde(default)]
    content: Option<PollContent>,
    #[serde(default)]
    usage: Option<PollUsage>,
    #[serde(default)]
    error: Option<PollError>,
}

#[derive(Debug, Deserialize)]
struct PollContent {
    #[serde(rename = "video_url", default)]
    video_url: String,
}

#[derive(Debug, Deserialize)]
struct PollUsage {
    #[serde(rename = "completion_tokens", default)]
    completion_tokens: u64,
    #[serde(rename = "total_tokens", default)]
    total_tokens: u64,
}

#[derive(Debug, Deserialize)]
struct PollError {
    #[serde(default)]
    message: String,
}

/// 把 Seedance 上游状态串归一到中立 [`JobStatus`]；未知串 → `None`（调用方报 `Parse`，状态不腐化）。
fn map_status(s: &str) -> Option<JobStatus> {
    match s {
        "queued" | "pending" => Some(JobStatus::Pending),
        "running" => Some(JobStatus::Running),
        "succeeded" => Some(JobStatus::Succeeded),
        // `cancelled` 与 `failed` 同归终态 Failed（均非成功、绝不计费）。
        "failed" | "cancelled" => Some(JobStatus::Failed),
        "expired" => Some(JobStatus::Expired),
        _ => None,
    }
}

/// 解析 poll 响应 → 中立 [`JobPoll`]（纯函数，可单测）。`Succeeded` 必须带非空 `video_url`，
/// 否则构造 `Failed` 终态（成功却无产物 = 上游终态异常，不让网关无限轮询）。
fn parse_poll(body: &[u8]) -> Result<JobPoll, GenerationError> {
    let resp: PollResp =
        serde_json::from_slice(body).map_err(|e| GenerationError::Parse(e.to_string()))?;
    let status = map_status(resp.status.trim())
        .ok_or_else(|| GenerationError::Parse(format!("未知任务状态 {:?}", resp.status)))?;

    match status {
        JobStatus::Succeeded => {
            let video_url = resp
                .content
                .as_ref()
                .map(|c| c.video_url.clone())
                .unwrap_or_default();
            if video_url.trim().is_empty() {
                return Ok(JobPoll {
                    status: JobStatus::Failed,
                    artifact: None,
                    detail: Some("上游成功但无视频产物".into()),
                });
            }
            let usage = resp
                .usage
                .map(|u| GenerationUsage {
                    // Seedance 按 completion_tokens 计——映射 output_tokens 入既有账本（ADR 0017 D4）。
                    input_tokens: 0,
                    output_tokens: u.completion_tokens,
                    total_tokens: if u.total_tokens > 0 {
                        u.total_tokens
                    } else {
                        u.completion_tokens
                    },
                })
                .unwrap_or_default();
            Ok(JobPoll {
                status,
                artifact: Some(VideoArtifactRef { video_url, usage }),
                detail: None,
            })
        }
        JobStatus::Failed | JobStatus::Expired => {
            let detail = resp
                .error
                .map(|e| e.message)
                .filter(|m| !m.is_empty())
                .map(|m| truncate_detail(m.as_bytes()));
            Ok(JobPoll {
                status,
                artifact: None,
                detail,
            })
        }
        JobStatus::Pending | JobStatus::Running => Ok(JobPoll {
            status,
            artifact: None,
            detail: None,
        }),
    }
}

/// 上游错误体截断摘要（最多 256 字节、按 char 边界截，不回显敏感原文全文）。对偶 [`crate::gemini`]。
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

    fn body_json(model: &str, req: &VideoGenerationRequest) -> serde_json::Value {
        serde_json::to_value(build_submit(model, req)).unwrap()
    }

    #[test]
    fn build_submit_text_to_video_shape() {
        let req = VideoGenerationRequest {
            prompt: "夕阳下的海面航拍，缓慢推进".into(),
            aspect_ratio: Some("16:9".into()),
            resolution: Some("1080p".into()),
            duration_seconds: Some(5),
            watermark: false,
            ..Default::default()
        };
        let v = body_json("doubao-seedance-2-0-260128", &req);
        assert_eq!(v["model"], "doubao-seedance-2-0-260128");
        assert_eq!(v["content"][0]["type"], "text");
        assert_eq!(v["content"][0]["text"], "夕阳下的海面航拍，缓慢推进");
        assert_eq!(v["ratio"], "16:9");
        assert_eq!(v["resolution"], "1080p");
        assert_eq!(v["duration"], 5);
        assert_eq!(v["watermark"], false);
        // 纯文生视频不应有 image_url 项。
        assert!(v["content"].as_array().unwrap().len() == 1);
    }

    #[test]
    fn build_submit_omits_optional_params() {
        let req = VideoGenerationRequest {
            prompt: "a cat".into(),
            ..Default::default()
        };
        let v = body_json("m", &req);
        assert!(v.get("ratio").is_none(), "未指定宽高比不附 ratio");
        assert!(v.get("resolution").is_none());
        assert!(v.get("duration").is_none());
        assert_eq!(v["watermark"], false, "watermark 恒在（默认 false）");
    }

    #[test]
    fn build_submit_image_to_video_appends_first_frame() {
        let req = VideoGenerationRequest {
            prompt: "她缓缓转头微笑".into(),
            first_frame_image_url: Some("https://example.com/portrait.jpg".into()),
            ..Default::default()
        };
        let v = body_json("m", &req);
        assert_eq!(v["content"][0]["type"], "text");
        assert_eq!(v["content"][1]["type"], "image_url");
        assert_eq!(
            v["content"][1]["image_url"]["url"],
            "https://example.com/portrait.jpg"
        );
        assert_eq!(v["content"][1]["role"], "first_frame");
    }

    #[test]
    fn map_status_normalizes_upstream_strings() {
        assert_eq!(map_status("queued"), Some(JobStatus::Pending));
        assert_eq!(map_status("running"), Some(JobStatus::Running));
        assert_eq!(map_status("succeeded"), Some(JobStatus::Succeeded));
        assert_eq!(map_status("failed"), Some(JobStatus::Failed));
        assert_eq!(map_status("cancelled"), Some(JobStatus::Failed));
        assert_eq!(map_status("expired"), Some(JobStatus::Expired));
        assert_eq!(map_status("weird"), None, "未知串 → None");
    }

    #[test]
    fn parse_poll_succeeded_extracts_url_and_usage() {
        let wire = serde_json::json!({
            "id": "cgt-xxx",
            "status": "succeeded",
            "content": {"video_url": "https://tos.example.com/v.mp4?X-Tos-Expires=86400"},
            "usage": {"completion_tokens": 246840, "total_tokens": 246840}
        });
        let poll = parse_poll(wire.to_string().as_bytes()).expect("应解析成功");
        assert_eq!(poll.status, JobStatus::Succeeded);
        let art = poll.artifact.expect("成功须带产物");
        assert_eq!(
            art.video_url,
            "https://tos.example.com/v.mp4?X-Tos-Expires=86400"
        );
        assert_eq!(
            art.usage.output_tokens, 246840,
            "completion_tokens 入 output"
        );
        assert_eq!(art.usage.total_tokens, 246840);
    }

    #[test]
    fn parse_poll_succeeded_without_url_is_failed_terminal() {
        let wire = serde_json::json!({"status": "succeeded", "content": {"video_url": ""}});
        let poll = parse_poll(wire.to_string().as_bytes()).expect("应构造成失败终态");
        assert_eq!(poll.status, JobStatus::Failed);
        assert!(poll.artifact.is_none());
        assert_eq!(poll.detail.as_deref(), Some("上游成功但无视频产物"));
    }

    #[tokio::test]
    async fn submit_rejects_inline_first_frame() {
        let provider = SeedanceProvider::new("http://127.0.0.1:1", "key").unwrap();
        let req = VideoGenerationRequest {
            prompt: "a portrait".into(),
            first_frame_image_inline: Some(crate::types::InputImage {
                mime_type: "image/png".into(),
                data_base64: "aGVsbG8=".into(),
            }),
            ..Default::default()
        };
        let err = provider
            .submit_video("seedance", &req, None)
            .await
            .expect_err("Seedance 不应静默忽略 inline 首帧");
        assert!(
            matches!(&err, GenerationError::BadRequest(message) if message.contains("first_frame_image_inline")),
            "得到: {err:?}"
        );
    }

    #[test]
    fn parse_poll_pending_running_no_artifact() {
        for s in ["queued", "running"] {
            let wire = serde_json::json!({"status": s});
            let poll = parse_poll(wire.to_string().as_bytes()).expect("应解析");
            assert!(!poll.status.is_terminal(), "{s} 非终态");
            assert!(poll.artifact.is_none());
        }
    }

    #[test]
    fn parse_poll_failed_carries_detail() {
        let wire = serde_json::json!({
            "status": "failed",
            "error": {"code": "InternalError", "message": "content moderation rejected"}
        });
        let poll = parse_poll(wire.to_string().as_bytes()).expect("应解析");
        assert_eq!(poll.status, JobStatus::Failed);
        assert!(poll.artifact.is_none(), "失败不带产物");
        assert_eq!(poll.detail.as_deref(), Some("content moderation rejected"));
    }

    #[test]
    fn parse_poll_unknown_status_errors() {
        let wire = serde_json::json!({"status": "teleporting"});
        let err = parse_poll(wire.to_string().as_bytes()).expect_err("未知状态应报 Parse");
        assert!(matches!(err, GenerationError::Parse(_)), "得到: {err:?}");
    }

    #[test]
    fn job_status_roundtrips_str() {
        for st in [
            JobStatus::Pending,
            JobStatus::Running,
            JobStatus::Succeeded,
            JobStatus::Failed,
            JobStatus::Expired,
        ] {
            assert_eq!(JobStatus::parse(st.as_str()), Some(st));
        }
        assert_eq!(JobStatus::parse("nope"), None);
    }

    /// 出站 SSRF 守卫接线（审计 P0-3）：上游塑形的产物 URL 指向云元数据 → download 取前即拒。
    /// IP 字面量不触网络 DNS。
    #[tokio::test]
    async fn download_artifact_rejects_ssrf_target() {
        let p = SeedanceProvider::new("https://ark.example.com/api/v3", "k").unwrap();
        let err = p
            .download_artifact("http://169.254.169.254/latest/meta-data/", 1024, None)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, GenerationError::Transport(m) if m.contains("SSRF")),
            "产物 URL 指向内网应被出站 SSRF 守卫拒绝，got {err:?}"
        );
    }
}
