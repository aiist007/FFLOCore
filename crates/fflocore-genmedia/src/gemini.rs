//! Gemini 图像生成 provider（Nano Banana Pro = `gemini-3-pro-image`）——`generateContent` 出图模态。
//!
//! 与 chat 的 `gemini::to_ir`（[`fflocore-ir`]）**不同**：那条把请求转 chat-text IR 且对 image 模态报 400；
//! 本 provider 旁路 IR/kernel，直接构造**出图** `generateContent` 请求（`responseModalities:["TEXT","IMAGE"]`）、
//! 调上游、从 `candidates[].content.parts[].inlineData` 取**解码后**的图字节 + `usageMetadata` 用量。
//!
//! wire 事实（ADR 0017 §1.2，已核官方文档 2026-06-15）：
//! - 端点 `POST {api_base}/models/{model}:generateContent`，鉴权 `x-goog-api-key`（AI Studio 静态 key，
//!   ADR 0017 D5 首期只走静态 key、避开 Vertex OAuth）。
//! - 图像配置 `generationConfig.imageConfig.{aspectRatio,imageSize}`（`imageSize` 档 `1K`/`2K`/`4K`）。
//!   命名曾有 `responseFormat.image` vs `imageConfig` 之疑——真机验证（2026-06-16）敲定 `imageConfig`：
//!   `responseFormat.image` 的枚举不接受 `16:9`/`2K` 字面值（400），`imageConfig` 接受（200）。
//! - 同步单次返回（非 LRO），故无 job 轮询。

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use std::time::Duration;

use crate::error::GenerationError;
use crate::provider::ImageGenerationProvider;
use crate::types::{
    GeneratedArtifact, GenerationUsage, ImageGenerationOutcome, ImageGenerationRequest,
};

/// 上游请求总超时。Nano Banana Pro 是 reasoning（thinking）模型、出图比 chat 慢，放宽到 120s
/// （对偶 `fflocore-retention` S3 的 30s 思路，按产物量级放大）。
const GEN_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// Gemini 图像 provider：构造时注入 `api_base`（如 `https://generativelanguage.googleapis.com/v1`）+ 静态 api key。
#[derive(Debug)]
pub struct GeminiImageProvider {
    http: reqwest::Client,
    /// 无尾斜杠端点；URL = `{api_base}/models/{model}:generateContent`。
    api_base: String,
    /// `x-goog-api-key`（SecretString → Debug 脱敏，绝不入日志）。
    api_key: SecretString,
}

impl GeminiImageProvider {
    /// 构造（设总超时）。`api_base` 尾斜杠会被去除。
    pub fn new(api_base: &str, api_key: &str) -> Result<Self, GenerationError> {
        let http = reqwest::Client::builder()
            .timeout(GEN_REQUEST_TIMEOUT)
            .build()
            .map_err(|e| GenerationError::Transport(e.without_url().to_string()))?;
        Ok(Self {
            http,
            api_base: api_base.trim_end_matches('/').to_string(),
            api_key: SecretString::from(api_key.to_string()),
        })
    }
}

#[async_trait]
impl ImageGenerationProvider for GeminiImageProvider {
    async fn generate_image(
        &self,
        model: &str,
        req: &ImageGenerationRequest,
        credential: Option<&str>,
    ) -> Result<ImageGenerationOutcome, GenerationError> {
        if req.prompt.trim().is_empty() {
            return Err(GenerationError::BadRequest("prompt 不能为空".into()));
        }
        // per-call BYOK 覆盖：org 自备 key 优先，否则用构造时注入的平台级 key。
        let api_key = credential.unwrap_or_else(|| self.api_key.expose_secret());
        let body = build_request(req);
        let url = format!("{}/models/{}:generateContent", self.api_base, model);
        let resp = self
            .http
            .post(&url)
            .header("x-goog-api-key", api_key)
            .json(&body)
            .send()
            .await
            .map_err(|e| GenerationError::Transport(e.without_url().to_string()))?;
        let status = resp.status();
        // 先取字节（成功路径解析；失败路径作截断摘要，不回显敏感原文全文）。
        let bytes = if status.is_success() {
            // 审计 run-1：成功体走 64 MiB 有界读取（对偶 F-12）——半可信上游超大 2xx 不再无界灌堆。
            crate::read_limited_artifact_body(resp).await?
        } else {
            crate::read_limited_body(resp).await?
        };
        if !status.is_success() {
            return Err(GenerationError::Upstream {
                status: status.as_u16(),
                detail: truncate_detail(&bytes),
            });
        }
        let mut outcome = parse_response(&bytes)?;
        outcome.model = model.to_string();
        Ok(outcome)
    }
}

// ───────────────────────── 上游 wire：请求侧（出图） ─────────────────────────

#[derive(Debug, Serialize)]
struct GenReq {
    contents: Vec<GenContent>,
    #[serde(rename = "generationConfig")]
    generation_config: GenConfig,
}

#[derive(Debug, Serialize)]
struct GenContent {
    parts: Vec<GenPart>,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum GenPart {
    Text {
        text: String,
    },
    Inline {
        #[serde(rename = "inlineData")]
        inline_data: GenInline,
    },
}

#[derive(Debug, Serialize)]
struct GenInline {
    #[serde(rename = "mimeType")]
    mime_type: String,
    data: String,
}

#[derive(Debug, Serialize)]
struct GenConfig {
    #[serde(rename = "responseModalities")]
    response_modalities: Vec<String>,
    // 出图尺寸配置：上游 `generationConfig.imageConfig.{aspectRatio,imageSize}`（扁平，无 `image` 嵌套）。
    // 真机验证（2026-06-16）：`responseFormat.image` 虽被 proto 识别，但其枚举不接受 `16:9`/`2K` 字面值 → 400；
    // `imageConfig` 接受 → 200。故用 `imageConfig`。
    #[serde(rename = "imageConfig", skip_serializing_if = "Option::is_none")]
    image_config: Option<GenImageConfig>,
}

#[derive(Debug, Serialize)]
struct GenImageConfig {
    #[serde(rename = "aspectRatio", skip_serializing_if = "Option::is_none")]
    aspect_ratio: Option<String>,
    #[serde(rename = "imageSize", skip_serializing_if = "Option::is_none")]
    image_size: Option<String>,
}

/// 把中立请求构造成 Gemini 出图 `generateContent` body（纯函数，可单测）。
///
/// parts 顺序：文本提示在前、参考图（图生图）在后（对齐官方编辑示例 `[{text},{inlineData}]`）。
/// `responseModalities` 恒含 `IMAGE`；`imageConfig` 仅在指定了宽高比/分辨率时附上。
fn build_request(req: &ImageGenerationRequest) -> GenReq {
    let mut parts = Vec::with_capacity(1 + req.input_images.len());
    parts.push(GenPart::Text {
        text: req.prompt.clone(),
    });
    for img in &req.input_images {
        parts.push(GenPart::Inline {
            inline_data: GenInline {
                mime_type: img.mime_type.clone(),
                data: img.data_base64.clone(),
            },
        });
    }
    let image_config = match (&req.aspect_ratio, &req.image_size) {
        (None, None) => None,
        (aspect_ratio, image_size) => Some(GenImageConfig {
            aspect_ratio: aspect_ratio.clone(),
            image_size: image_size.clone(),
        }),
    };
    GenReq {
        contents: vec![GenContent { parts }],
        generation_config: GenConfig {
            response_modalities: vec!["TEXT".into(), "IMAGE".into()],
            image_config,
        },
    }
}

// ───────────────────────── 上游 wire：响应侧 ─────────────────────────

#[derive(Debug, Deserialize)]
struct GenResp {
    #[serde(default)]
    candidates: Vec<RespCandidate>,
    #[serde(rename = "usageMetadata", default)]
    usage_metadata: Option<RespUsage>,
}

#[derive(Debug, Deserialize)]
struct RespCandidate {
    #[serde(default)]
    content: Option<RespContent>,
}

#[derive(Debug, Deserialize)]
struct RespContent {
    #[serde(default)]
    parts: Vec<RespPart>,
}

#[derive(Debug, Deserialize)]
struct RespPart {
    #[serde(default)]
    text: Option<String>,
    #[serde(rename = "inlineData", default)]
    inline_data: Option<RespInline>,
}

#[derive(Debug, Deserialize)]
struct RespInline {
    #[serde(rename = "mimeType", default)]
    mime_type: String,
    #[serde(default)]
    data: String,
}

#[derive(Debug, Deserialize)]
struct RespUsage {
    #[serde(rename = "promptTokenCount", default)]
    prompt_token_count: u64,
    #[serde(rename = "candidatesTokenCount", default)]
    candidates_token_count: u64,
    #[serde(rename = "totalTokenCount", default)]
    total_token_count: u64,
}

/// 解析 Gemini 出图响应 → 中立结果（纯函数，可单测）：
/// 遍历 `candidates[].content.parts[]`，`inlineData` 解 base64 成产物字节、`text` 部分拼成说明；
/// `usageMetadata` → token 用量。无任何图像产物 → [`GenerationError::NoArtifact`]（不构造空结果）。
fn parse_response(body: &[u8]) -> Result<ImageGenerationOutcome, GenerationError> {
    let resp: GenResp =
        serde_json::from_slice(body).map_err(|e| GenerationError::Parse(e.to_string()))?;

    let mut artifacts = Vec::new();
    let mut text_buf = String::new();
    for cand in &resp.candidates {
        let Some(content) = &cand.content else {
            continue;
        };
        for part in &content.parts {
            if let Some(inline) = &part.inline_data {
                let raw = BASE64
                    .decode(inline.data.as_bytes())
                    .map_err(|e| GenerationError::Decode(e.to_string()))?;
                artifacts.push(GeneratedArtifact {
                    bytes: raw,
                    mime_type: inline.mime_type.clone(),
                });
            }
            if let Some(t) = &part.text
                && !t.is_empty()
            {
                if !text_buf.is_empty() {
                    text_buf.push('\n');
                }
                text_buf.push_str(t);
            }
        }
    }

    if artifacts.is_empty() {
        return Err(GenerationError::NoArtifact);
    }

    let usage = resp
        .usage_metadata
        .map(|u| GenerationUsage {
            input_tokens: u.prompt_token_count,
            output_tokens: u.candidates_token_count,
            total_tokens: u.total_token_count,
        })
        .unwrap_or_default();

    Ok(ImageGenerationOutcome {
        model: String::new(), // 由 generate_image 用实际 model 回填
        artifacts,
        text: (!text_buf.is_empty()).then_some(text_buf),
        usage,
    })
}

/// 上游错误体截断摘要（最多 256 字节、按 char 边界截，不回显全文敏感原文）。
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
    use crate::types::InputImage;

    fn body_json(req: &ImageGenerationRequest) -> serde_json::Value {
        serde_json::to_value(build_request(req)).unwrap()
    }

    #[test]
    fn build_request_text_to_image_shape() {
        let req = ImageGenerationRequest {
            prompt: "一只在草地奔跑的柴犬".into(),
            aspect_ratio: Some("16:9".into()),
            image_size: Some("2K".into()),
            ..Default::default()
        };
        let v = body_json(&req);
        assert_eq!(v["contents"][0]["parts"][0]["text"], "一只在草地奔跑的柴犬");
        assert_eq!(
            v["generationConfig"]["responseModalities"],
            serde_json::json!(["TEXT", "IMAGE"]),
            "出图必带 IMAGE 模态"
        );
        assert_eq!(v["generationConfig"]["imageConfig"]["aspectRatio"], "16:9");
        assert_eq!(v["generationConfig"]["imageConfig"]["imageSize"], "2K");
    }

    #[test]
    fn build_request_omits_image_config_when_no_spec() {
        let req = ImageGenerationRequest {
            prompt: "a cat".into(),
            ..Default::default()
        };
        let v = body_json(&req);
        assert!(
            v["generationConfig"].get("imageConfig").is_none(),
            "未指定宽高比/分辨率时不附 imageConfig"
        );
    }

    #[test]
    fn build_request_image_to_image_appends_inline_input() {
        let req = ImageGenerationRequest {
            prompt: "把背景换成雪山".into(),
            input_images: vec![InputImage {
                mime_type: "image/jpeg".into(),
                data_base64: "QUJD".into(), // "ABC"
            }],
            ..Default::default()
        };
        let v = body_json(&req);
        // parts[0]=text, parts[1]=inlineData（顺序对齐官方编辑示例）。
        assert_eq!(v["contents"][0]["parts"][0]["text"], "把背景换成雪山");
        assert_eq!(
            v["contents"][0]["parts"][1]["inlineData"]["mimeType"],
            "image/jpeg"
        );
        assert_eq!(v["contents"][0]["parts"][1]["inlineData"]["data"], "QUJD");
    }

    #[test]
    fn parse_response_extracts_image_text_and_usage() {
        // "ABC" base64 = "QUJD"。
        let wire = serde_json::json!({
            "candidates": [{
                "content": {
                    "role": "model",
                    "parts": [
                        {"text": "给你画好了"},
                        {"inlineData": {"mimeType": "image/png", "data": "QUJD"}}
                    ]
                },
                "finishReason": "STOP"
            }],
            "usageMetadata": {
                "promptTokenCount": 12,
                "candidatesTokenCount": 1290,
                "totalTokenCount": 1302
            }
        });
        let out = parse_response(wire.to_string().as_bytes()).expect("应解析成功");
        assert_eq!(out.artifacts.len(), 1);
        assert_eq!(out.artifacts[0].bytes, b"ABC", "base64 解码成原字节");
        assert_eq!(out.artifacts[0].mime_type, "image/png");
        assert_eq!(out.text.as_deref(), Some("给你画好了"));
        assert_eq!(
            out.usage,
            GenerationUsage {
                input_tokens: 12,
                output_tokens: 1290,
                total_tokens: 1302
            }
        );
    }

    #[test]
    fn parse_response_no_image_errors() {
        let wire = serde_json::json!({
            "candidates": [{"content": {"parts": [{"text": "我无法生成该图像"}]}}],
            "usageMetadata": {"promptTokenCount": 5, "candidatesTokenCount": 8, "totalTokenCount": 13}
        });
        let err = parse_response(wire.to_string().as_bytes()).expect_err("纯文本应报 NoArtifact");
        assert!(matches!(err, GenerationError::NoArtifact), "得到: {err:?}");
    }

    #[test]
    fn parse_response_bad_base64_errors() {
        let wire = serde_json::json!({
            "candidates": [{"content": {"parts": [
                {"inlineData": {"mimeType": "image/png", "data": "!!!not-base64!!!"}}
            ]}}]
        });
        let err = parse_response(wire.to_string().as_bytes()).expect_err("坏 base64 应报 Decode");
        assert!(matches!(err, GenerationError::Decode(_)), "得到: {err:?}");
    }

    #[test]
    fn parse_response_handles_missing_usage() {
        let wire = serde_json::json!({
            "candidates": [{"content": {"parts": [
                {"inlineData": {"mimeType": "image/png", "data": "QUJD"}}
            ]}}]
        });
        let out = parse_response(wire.to_string().as_bytes()).expect("缺 usage 也应成功");
        assert_eq!(
            out.usage,
            GenerationUsage::default(),
            "缺 usageMetadata → 零用量"
        );
    }

    #[test]
    fn artifact_debug_redacts_bytes() {
        let a = GeneratedArtifact {
            bytes: vec![0xDE, 0xAD, 0xBE, 0xEF],
            mime_type: "image/png".into(),
        };
        let dbg = format!("{a:?}");
        assert!(dbg.contains("bytes_len"), "Debug 露长度: {dbg}");
        assert!(
            !dbg.contains("DEAD") && !dbg.contains("222"),
            "Debug 不露字节: {dbg}"
        );
    }
}
