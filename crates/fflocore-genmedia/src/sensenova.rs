//! 商汤 SenseNova-U1/U1.5 图像生成 provider（`sensenova-u1-fast` / `sensenova-u1.5-lite`）。
//!
//! 与 [`crate::gemini::GeminiImageProvider`] **不同上游协议**：商汤走 OpenAI 兼容 `/images/generations`
//! 端点（非 `generateContent`），`Authorization: Bearer` 鉴权（非 `x-goog-api-key`）。
//!
//! wire 事实（2026-07-04 真机验证，`token.sensenova.cn/v1`）：
//! - 该模型 `/v1/models` 元数据 `input_modalities:["text"]`、`output_modalities:["image"]`——**纯文生图**，
//!   不支持图生图/图片输入（曾误把它当 chat 模型走 `/chat/completions`，上游 404「model is not found」；
//!   `/images/generations` 才是它真正的服务端点，200）。
//! - `response_format:"b64_json"` 直接拿 base64 字节（默认 `url` 需额外一趟下载签名 URL，故本 provider
//!   恒传 `b64_json`，与 Gemini inlineData 同范式、免下载依赖）。
//! - `size` 只接受一组离散预设（非任意 WxH，400 错误体已枚举全集）——无自由分辨率概念，故 `image_size`
//!   （Gemini 的 1K/2K/4K 语义）在此不适用，直接忽略；`aspect_ratio` 按 [`size_for_aspect_ratio`] 近似映射到
//!   最接近的预设，无匹配则不传 `size`（走上游默认，不臆造）。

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

/// 上游请求总超时。**与 [`crate::gemini`] 出图对齐 120s**——两者同为「同步出图」量级，本无理由减半。
///
/// ★2026-08-12 实测推翻了原先的 60s 判断★：原注释写「『fast』变体不似 Gemini reasoning 出图那样慢，
/// 60s 足够（留有余量）」，但直接打 `token.sensenova.cn/v1/images/generations`——**最简提示词**
/// （"a simple blue circle on white background"）、且**不传 `size`**（上游默认到 2752x1536）——
/// 单次就要 **40.1s**。余量只剩 ~20s，而真实用途是「信息图生成」：提示词更长、控制台选了比例后
/// 还会映射成更大的离散预设（见 [`size_for_aspect_ratio`]，最大到 3072x1376），**轻易越过 60s**。
/// 越过后 reqwest 超时 → [`GenerationError::Transport`] → 客户端拿到 502，且上游侧其实**正在正常出图**
/// ——是最难自证的一类失败：日志里既无上游错误体、也无非零退出，只有一行 `latency=60072 ms` 的 502。
///
/// ⚠️ **本常量不是真正的天花板**：网关外层 tower `TimeoutLayer` 由 `FFLOCORE_REQUEST_TIMEOUT_SECS`
/// 决定（**默认也是 120**，见 `fflocore-config` 的 `request_timeout_secs`）。故 120s 只保证「不再由本
/// provider 先掐」；真要容纳超过 ~120s 的出图，**须同时调大该 env**，否则外层会先行掐断。
const GEN_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// `aspect_ratio` → 商汤离散 `size` 预设的近似映射（真机探测 2026-07-04，全集见 [`build_request`] 文档）。
/// 未覆盖的比例 → `None`（不传 `size`，走上游默认），不臆造凑近似档。
fn size_for_aspect_ratio(aspect_ratio: &str) -> Option<&'static str> {
    match aspect_ratio.trim() {
        "1:1" => Some("2048x2048"),
        "16:9" => Some("2752x1536"),
        "9:16" => Some("1536x2752"),
        "4:3" => Some("2368x1760"),
        "3:4" => Some("1760x2368"),
        "3:2" => Some("2496x1664"),
        "2:3" => Some("1664x2496"),
        "5:4" => Some("2272x1824"),
        "4:5" => Some("1824x2272"),
        "21:9" => Some("3072x1376"),
        "9:21" => Some("1344x3136"),
        "32:9" => Some("3072x864"),
        _ => None,
    }
}

/// SenseNova 图像 provider：构造时注入 `api_base`（如 `https://token.sensenova.cn/v1`）+ 静态 api key。
#[derive(Debug)]
pub struct SenseNovaImageProvider {
    http: reqwest::Client,
    /// 无尾斜杠端点；URL = `{api_base}/images/generations`。
    api_base: String,
    /// `Authorization: Bearer`（SecretString → Debug 脱敏，绝不入日志）。
    api_key: SecretString,
}

impl SenseNovaImageProvider {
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
impl ImageGenerationProvider for SenseNovaImageProvider {
    async fn generate_image(
        &self,
        model: &str,
        req: &ImageGenerationRequest,
        credential: Option<&str>,
    ) -> Result<ImageGenerationOutcome, GenerationError> {
        if req.prompt.trim().is_empty() {
            return Err(GenerationError::BadRequest("prompt 不能为空".into()));
        }
        if !req.input_images.is_empty() {
            return Err(GenerationError::BadRequest(
                "当前 SenseNova 图像模型不支持图生图/参考图输入（input_modalities 仅 text）".into(),
            ));
        }
        // per-call BYOK 覆盖：org 自备 key 优先，否则用构造时注入的平台级 key。
        let api_key = credential.unwrap_or_else(|| self.api_key.expose_secret());
        let body = build_request(model, req);
        let url = format!("{}/images/generations", self.api_base);
        let resp = self
            .http
            .post(&url)
            .bearer_auth(api_key)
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
    model: String,
    prompt: String,
    #[serde(rename = "response_format")]
    response_format: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<&'static str>,
}

/// 把中立请求构造成 SenseNova `/images/generations` body（纯函数，可单测）。
/// 恒 `response_format="b64_json"`（免下载签名 URL）；`image_size`（Gemini 语义）在此无对应概念，忽略；
/// `aspect_ratio` 经 [`size_for_aspect_ratio`] 近似映射，无匹配则不传 `size`（走上游默认）。
fn build_request(model: &str, req: &ImageGenerationRequest) -> GenReq {
    GenReq {
        model: model.to_string(),
        prompt: req.prompt.clone(),
        response_format: "b64_json",
        size: req.aspect_ratio.as_deref().and_then(size_for_aspect_ratio),
    }
}

// ───────────────────────── 上游 wire：响应侧 ─────────────────────────

#[derive(Debug, Deserialize)]
struct GenResp {
    #[serde(default)]
    data: Vec<RespDatum>,
    #[serde(rename = "output_format", default)]
    output_format: Option<String>,
    #[serde(default)]
    usage: Option<RespUsage>,
}

#[derive(Debug, Deserialize)]
struct RespDatum {
    #[serde(default)]
    b64_json: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RespUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    total_tokens: u64,
}

/// 解析 SenseNova 出图响应 → 中立结果（纯函数，可单测）：
/// 遍历 `data[].b64_json` 解 base64 成产物字节，MIME 由 `output_format`（如 `"png"`）推导；
/// `usage` → token 用量。无任何图像产物 → [`GenerationError::NoArtifact`]（不构造空结果）。
fn parse_response(body: &[u8]) -> Result<ImageGenerationOutcome, GenerationError> {
    let resp: GenResp =
        serde_json::from_slice(body).map_err(|e| GenerationError::Parse(e.to_string()))?;

    let mime_type = format!("image/{}", resp.output_format.as_deref().unwrap_or("png"));
    let mut artifacts = Vec::new();
    for datum in &resp.data {
        let Some(b64) = &datum.b64_json else {
            continue;
        };
        let raw = BASE64
            .decode(b64.as_bytes())
            .map_err(|e| GenerationError::Decode(e.to_string()))?;
        artifacts.push(GeneratedArtifact {
            bytes: raw,
            mime_type: mime_type.clone(),
        });
    }

    if artifacts.is_empty() {
        return Err(GenerationError::NoArtifact);
    }

    let usage = resp
        .usage
        .map(|u| GenerationUsage {
            input_tokens: u.input_tokens,
            output_tokens: u.output_tokens,
            total_tokens: u.total_tokens,
        })
        .unwrap_or_default();

    Ok(ImageGenerationOutcome {
        model: String::new(), // 由 generate_image 用实际 model 回填
        artifacts,
        text: None, // 商汤出图响应无附带文字说明字段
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

    fn body_json(model: &str, req: &ImageGenerationRequest) -> serde_json::Value {
        serde_json::to_value(build_request(model, req)).unwrap()
    }

    #[test]
    fn build_request_text_to_image_shape() {
        let req = ImageGenerationRequest {
            prompt: "一张关于人工智能发展历程的信息图".into(),
            ..Default::default()
        };
        let v = body_json("sensenova-u1-fast", &req);
        assert_eq!(v["model"], "sensenova-u1-fast");
        assert_eq!(v["prompt"], "一张关于人工智能发展历程的信息图");
        assert_eq!(
            v["response_format"], "b64_json",
            "恒传 b64_json 免下载签名 URL"
        );
        assert!(v.get("size").is_none(), "未指定 aspect_ratio 时不传 size");
    }

    #[test]
    fn build_request_maps_known_aspect_ratio_to_size() {
        let req = ImageGenerationRequest {
            prompt: "a cat".into(),
            aspect_ratio: Some("16:9".into()),
            ..Default::default()
        };
        let v = body_json("sensenova-u1-fast", &req);
        assert_eq!(v["size"], "2752x1536");
    }

    #[test]
    fn build_request_unknown_aspect_ratio_omits_size() {
        let req = ImageGenerationRequest {
            prompt: "a cat".into(),
            aspect_ratio: Some("7:11".into()),
            ..Default::default()
        };
        let v = body_json("sensenova-u1-fast", &req);
        assert!(
            v.get("size").is_none(),
            "未覆盖的比例不臆造凑近似档，省略 size 走上游默认"
        );
    }

    #[tokio::test]
    async fn generate_image_rejects_input_images() {
        let provider = SenseNovaImageProvider::new("https://token.sensenova.cn/v1", "sk-test")
            .expect("构造应成功");
        let req = ImageGenerationRequest {
            prompt: "编辑这张图".into(),
            input_images: vec![crate::types::InputImage {
                mime_type: "image/png".into(),
                data_base64: "QUJD".into(),
            }],
            ..Default::default()
        };
        let err = provider
            .generate_image("sensenova-u1-fast", &req, None)
            .await
            .expect_err("该模型不支持图片输入应报错");
        assert!(
            matches!(err, GenerationError::BadRequest(_)),
            "得到: {err:?}"
        );
    }

    #[test]
    fn parse_response_extracts_image_and_usage() {
        // "ABC" base64 = "QUJD"。
        let wire = serde_json::json!({
            "created": 1783123751,
            "data": [{"b64_json": "QUJD"}],
            "output_format": "png",
            "usage": {"input_tokens": 6, "output_tokens": 16512, "total_tokens": 16518}
        });
        let out = parse_response(wire.to_string().as_bytes()).expect("应解析成功");
        assert_eq!(out.artifacts.len(), 1);
        assert_eq!(out.artifacts[0].bytes, b"ABC", "base64 解码成原字节");
        assert_eq!(out.artifacts[0].mime_type, "image/png");
        assert_eq!(out.text, None, "商汤出图响应无文字说明字段");
        assert_eq!(
            out.usage,
            GenerationUsage {
                input_tokens: 6,
                output_tokens: 16512,
                total_tokens: 16518
            }
        );
    }

    #[test]
    fn parse_response_no_data_errors() {
        let wire = serde_json::json!({"data": []});
        let err = parse_response(wire.to_string().as_bytes()).expect_err("空 data 应报 NoArtifact");
        assert!(matches!(err, GenerationError::NoArtifact), "得到: {err:?}");
    }

    #[test]
    fn parse_response_bad_base64_errors() {
        let wire = serde_json::json!({"data": [{"b64_json": "!!!not-base64!!!"}]});
        let err = parse_response(wire.to_string().as_bytes()).expect_err("坏 base64 应报 Decode");
        assert!(matches!(err, GenerationError::Decode(_)), "得到: {err:?}");
    }

    #[test]
    fn parse_response_defaults_output_format_to_png() {
        let wire = serde_json::json!({"data": [{"b64_json": "QUJD"}]});
        let out = parse_response(wire.to_string().as_bytes()).expect("缺 output_format 也应成功");
        assert_eq!(out.artifacts[0].mime_type, "image/png");
    }
}
