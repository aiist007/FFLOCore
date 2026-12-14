//! 小米 MiMo 文生音（TTS）provider —— `mimo-v2.5-tts` 系列（切片 3b，ADR 0017 §4「音频在范围内」）。
//!
//! wire 事实（官方文档核实 2026-06-16，platform.xiaomimimo.com）：
//! - 端点 `POST {api_base}/chat/completions`——**不是** OpenAI `/v1/audio/speech`；MiMo TTS 借 **chat 协议**出音频。
//! - 要朗读的文本放 `messages[].role="assistant"` 的 content；`role="user"` 是**风格指令、不被朗读**（可空）。
//!   `audio:{format,voice}` 对象触发 TTS 模态。鉴权 `Authorization: Bearer`（Token Plan key，与平台 chat 同 host/path）。
//! - 产物：chat completion JSON，音频以 **base64** 内联在 `choices[0].message.audio.data`（**非** hex、**非**二进制流）。
//! - 错误：标准 HTTP 状态码（非 200 即失败，body `{"error":{...}}`），不像 MiniMax 那样 200 包 `base_resp`。
//! - 计费：限时免费（Token Plan 0x credit）；响应 `usage`（OpenAI 形）映射既有 token 账本，gateway 模型库另以显式 0 元/字符登记。
//!
//! **三模型同端点、按 `model` 区分**（官方文档核实 2026-06-16，真机端到端核全绿）——差异只在 `user` content
//! 与 `audio.voice` 两个槽位怎么填，[`build_request`] 据中立请求字段直填、**零分支**：
//! - `mimo-v2.5-tts`（基础合成）：`user` content = 可选风格指令（不被朗读）；`audio.voice` = 预置音色名（如 `冰糖`）。
//! - `mimo-v2.5-tts-voicedesign`（音色设计）：`user` content = **音色描述**（如「温柔治愈系女声」，越具体越贴近）；
//!   不传 `audio.voice`（音色由描述生成）。官方另有可选 `optimize_text_preview`（智能润色播报文本），本实现未接。
//! - `mimo-v2.5-tts-voiceclone`（声音克隆）：`audio.voice` = **参考音频 data URI**（`data:{mime};base64,<样本>`，
//!   每请求内联，**无独立「注册音色」步骤**）；`user` content 可空。
//!
//! 故中立 [`AudioGenerationRequest`] 的 `style`→`user` content、`voice`→`audio.voice`、`text`→`assistant` content
//! 三字段已足表达三模型。
//!
//! 与图像同属**近同步小产物**，骨架复用 [`crate::gemini`]（同步单次 + base64 产物解码）。

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use std::time::Duration;

use crate::error::GenerationError;
use crate::provider::AudioGenerationProvider;
use crate::types::{
    AudioGenerationOutcome, AudioGenerationRequest, GeneratedArtifact, GenerationUsage,
};

/// 上游请求总超时（TTS 同步合成；对偶图像 120s，长文本合成可较慢）。
const GEN_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// 默认音频格式（落文件友好、非流式）。客户端未指定时用之。
const DEFAULT_AUDIO_FORMAT: &str = "wav";

/// MiMo TTS provider：构造时注入 `api_base`（如 `https://token-plan-sgp.xiaomimimo.com/v1`）+ 静态 api key。
#[derive(Debug)]
pub struct MimoTtsProvider {
    http: reqwest::Client,
    /// 无尾斜杠端点；URL = `{api_base}/chat/completions`。
    api_base: String,
    /// `Authorization: Bearer {key}`（SecretString → Debug 脱敏，绝不入日志）。
    api_key: SecretString,
}

impl MimoTtsProvider {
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
impl AudioGenerationProvider for MimoTtsProvider {
    async fn generate_audio(
        &self,
        model: &str,
        req: &AudioGenerationRequest,
        credential: Option<&str>,
    ) -> Result<AudioGenerationOutcome, GenerationError> {
        if req.text.trim().is_empty() {
            return Err(GenerationError::BadRequest("text 不能为空".into()));
        }
        // per-call BYOK 覆盖：org 自备 key 优先，否则用构造时注入的平台级 key。
        let api_key = credential.unwrap_or_else(|| self.api_key.expose_secret());
        let format = req
            .audio_format
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(DEFAULT_AUDIO_FORMAT)
            .to_string();
        let body = build_request(model, req, &format);
        let url = format!("{}/chat/completions", self.api_base);
        let resp = self
            .http
            .post(&url)
            .header("Authorization", format!("Bearer {api_key}"))
            .json(&body)
            .send()
            .await
            .map_err(|e| GenerationError::Transport(e.without_url().to_string()))?;
        let status = resp.status();
        let bytes = if status.is_success() {
            // 审计 run-1：成功体走 64 MiB 有界读取（对偶 F-12）。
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
        let mut outcome = parse_response(&bytes, &format)?;
        outcome.model = model.to_string();
        Ok(outcome)
    }
}

// ───────────────────────── 上游 wire：请求侧 ─────────────────────────

/// 构造 chat-completions TTS 请求：text → assistant、style → user（可空）、voice/format → audio。
fn build_request(model: &str, req: &AudioGenerationRequest, format: &str) -> TtsReq {
    let mut messages = Vec::new();
    // 风格指令（可空）放 user 角色——**不被朗读**，仅控制语气/情绪。
    if let Some(style) = req.style.as_ref().filter(|s| !s.trim().is_empty()) {
        messages.push(ChatMsg {
            role: "user",
            content: style.clone(),
        });
    }
    // 要朗读的文本放 assistant 角色（MiMo 硬规则）。
    messages.push(ChatMsg {
        role: "assistant",
        content: req.text.clone(),
    });
    TtsReq {
        model: model.to_string(),
        messages,
        audio: AudioCfg {
            format: format.to_string(),
            voice: req.voice.clone(),
        },
    }
}

#[derive(Debug, Serialize)]
struct TtsReq {
    model: String,
    messages: Vec<ChatMsg>,
    audio: AudioCfg,
}

#[derive(Debug, Serialize)]
struct ChatMsg {
    role: &'static str,
    content: String,
}

#[derive(Debug, Serialize)]
struct AudioCfg {
    format: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    voice: Option<String>,
}

// ───────────────────────── 上游 wire：响应侧 ─────────────────────────

#[derive(Debug, Deserialize)]
struct TtsResp {
    #[serde(default)]
    choices: Vec<Choice>,
    usage: Option<Usage>,
}

#[derive(Debug, Deserialize)]
struct Choice {
    message: Option<RespMsg>,
}

#[derive(Debug, Deserialize)]
struct RespMsg {
    audio: Option<AudioOut>,
}

#[derive(Debug, Deserialize)]
struct AudioOut {
    data: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Usage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
    #[serde(default)]
    total_tokens: u64,
}

/// 解析响应：取 `choices[0].message.audio.data`（base64）→ 解码音频字节；用量映射既有 token 口径。
fn parse_response(bytes: &[u8], format: &str) -> Result<AudioGenerationOutcome, GenerationError> {
    let parsed: TtsResp =
        serde_json::from_slice(bytes).map_err(|e| GenerationError::Parse(e.to_string()))?;
    let data = parsed
        .choices
        .into_iter()
        .next()
        .and_then(|c| c.message)
        .and_then(|m| m.audio)
        .and_then(|a| a.data)
        .filter(|d| !d.is_empty())
        .ok_or(GenerationError::NoArtifact)?;
    let audio_bytes = BASE64
        .decode(data.as_bytes())
        .map_err(|e| GenerationError::Decode(e.to_string()))?;
    if audio_bytes.is_empty() {
        return Err(GenerationError::NoArtifact);
    }
    let usage = parsed
        .usage
        .map(|u| GenerationUsage {
            input_tokens: u.prompt_tokens,
            output_tokens: u.completion_tokens,
            total_tokens: u.total_tokens,
        })
        .unwrap_or_default();
    Ok(AudioGenerationOutcome {
        model: String::new(), // 由调用方回填（generate_audio 末尾）。
        artifact: GeneratedArtifact {
            bytes: audio_bytes,
            mime_type: mime_for_format(format),
        },
        usage,
    })
}

/// 音频格式 → MIME（落 S3 标 content-type；取回时据此回放）。
fn mime_for_format(format: &str) -> String {
    match format.to_ascii_lowercase().as_str() {
        "mp3" => "audio/mpeg".to_string(),
        "wav" => "audio/wav".to_string(),
        "flac" => "audio/flac".to_string(),
        "opus" => "audio/opus".to_string(),
        "pcm" | "pcm16" => "audio/pcm".to_string(),
        other => format!("audio/{other}"),
    }
}

/// 上游错误体截断摘要（≤256 字符，不回显敏感原文全文）。对偶 [`crate::gemini`]。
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

    #[test]
    fn build_request_puts_text_in_assistant_and_style_in_user() {
        let req = AudioGenerationRequest {
            text: "你好世界".into(),
            voice: Some("冰糖".into()),
            audio_format: Some("mp3".into()),
            style: Some("用轻快的语气".into()),
        };
        let body = build_request("mimo-v2.5-tts", &req, "mp3");
        let v = serde_json::to_value(&body).unwrap();
        assert_eq!(v["model"], "mimo-v2.5-tts");
        // user 在前（风格指令），assistant 在后（朗读文本）。
        assert_eq!(v["messages"][0]["role"], "user");
        assert_eq!(v["messages"][0]["content"], "用轻快的语气");
        assert_eq!(v["messages"][1]["role"], "assistant");
        assert_eq!(v["messages"][1]["content"], "你好世界");
        assert_eq!(v["audio"]["format"], "mp3");
        assert_eq!(v["audio"]["voice"], "冰糖");
    }

    #[test]
    fn build_request_voicedesign_puts_description_in_user_no_voice() {
        // 音色设计：`style` 承载音色描述 → user content（必填、越具体越好）；text → assistant；
        // 不传 `audio.voice`（音色由描述生成）。真机核 2026-06-16：200 + 真 WAV、billed_characters=朗读字符数。
        let req = AudioGenerationRequest {
            text: "你好，这是一段音色设计测试。".into(),
            voice: None,
            audio_format: Some("wav".into()),
            style: Some("a warm gentle young woman in her mid-20s, slow and soothing".into()),
        };
        let body = build_request("mimo-v2.5-tts-voicedesign", &req, "wav");
        let v = serde_json::to_value(&body).unwrap();
        assert_eq!(v["model"], "mimo-v2.5-tts-voicedesign");
        assert_eq!(v["messages"][0]["role"], "user");
        assert_eq!(
            v["messages"][0]["content"],
            "a warm gentle young woman in her mid-20s, slow and soothing"
        );
        assert_eq!(v["messages"][1]["role"], "assistant");
        assert_eq!(v["messages"][1]["content"], "你好，这是一段音色设计测试。");
        // 无 voice → audio 不含 voice 键（音色由描述生成）。
        assert!(v["audio"].get("voice").is_none());
    }

    #[test]
    fn build_request_voiceclone_puts_reference_data_uri_in_audio_voice() {
        // 声音克隆：参考音频 data URI 经中立 `voice` → audio.voice（每请求内联，无独立注册步骤）；
        // 无 `style` → 无 user 消息（真机核 2026-06-16：省略空 user 消息上游照常 200 + 克隆音色 WAV）。
        let req = AudioGenerationRequest {
            text: "克隆音色朗读测试。".into(),
            voice: Some("data:audio/wav;base64,QUJD".into()),
            audio_format: Some("wav".into()),
            style: None,
        };
        let body = build_request("mimo-v2.5-tts-voiceclone", &req, "wav");
        let v = serde_json::to_value(&body).unwrap();
        assert_eq!(v["model"], "mimo-v2.5-tts-voiceclone");
        // 无 style → 只有 assistant 一条（朗读文本），无 user 消息。
        assert_eq!(v["messages"].as_array().unwrap().len(), 1);
        assert_eq!(v["messages"][0]["role"], "assistant");
        assert_eq!(v["messages"][0]["content"], "克隆音色朗读测试。");
        // 参考音频以 data URI 进 audio.voice。
        assert_eq!(v["audio"]["voice"], "data:audio/wav;base64,QUJD");
    }

    #[test]
    fn build_request_omits_user_and_voice_when_absent() {
        let req = AudioGenerationRequest {
            text: "hello".into(),
            ..Default::default()
        };
        let body = build_request("mimo-v2.5-tts", &req, "wav");
        let v = serde_json::to_value(&body).unwrap();
        // 无 style → 只有 assistant 一条。
        assert_eq!(v["messages"].as_array().unwrap().len(), 1);
        assert_eq!(v["messages"][0]["role"], "assistant");
        // 无 voice → audio 不含 voice 键。
        assert!(v["audio"].get("voice").is_none());
        assert_eq!(v["audio"]["format"], "wav");
    }

    #[test]
    fn parse_response_decodes_base64_audio_and_usage() {
        // "ABC" base64 = "QUJD"。
        let wire = serde_json::json!({
            "choices": [{"message": {"audio": {"data": "QUJD"}}}],
            "usage": {"prompt_tokens": 5, "completion_tokens": 0, "total_tokens": 5}
        });
        let out = parse_response(wire.to_string().as_bytes(), "wav").unwrap();
        assert_eq!(out.artifact.bytes, b"ABC", "base64 解码音频字节");
        assert_eq!(out.artifact.mime_type, "audio/wav");
        assert_eq!(out.usage.input_tokens, 5);
        assert_eq!(out.usage.total_tokens, 5);
    }

    #[test]
    fn parse_response_no_audio_is_no_artifact() {
        let wire = serde_json::json!({
            "choices": [{"message": {"content": "我无法合成"}}]
        });
        let err = parse_response(wire.to_string().as_bytes(), "wav").unwrap_err();
        assert!(matches!(err, GenerationError::NoArtifact), "得到: {err:?}");
    }

    #[test]
    fn mime_mapping() {
        assert_eq!(mime_for_format("mp3"), "audio/mpeg");
        assert_eq!(mime_for_format("WAV"), "audio/wav");
        assert_eq!(mime_for_format("pcm16"), "audio/pcm");
        assert_eq!(mime_for_format("ogg"), "audio/ogg");
    }
}
