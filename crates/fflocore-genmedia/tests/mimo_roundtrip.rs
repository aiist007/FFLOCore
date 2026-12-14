//! 小米 MiMo TTS provider 的 wiremock 全程往返回归（真 TCP 假上游，把 chat-completions 出音频 wire 冻成离线测试）。
//! 复用本仓既有「wiremock 真上游」范式；CI 离线绿、不打真实 MiMo。

use fflocore_genmedia::{
    AudioGenerationProvider, AudioGenerationRequest, GenerationError, MimoTtsProvider,
};
use wiremock::matchers::{body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const MODEL: &str = "mimo-v2.5-tts";

fn provider(server: &MockServer) -> MimoTtsProvider {
    MimoTtsProvider::new(&format!("{}/v1", server.uri()), "test-key").unwrap()
}

/// "ABC" base64 = "QUJD"。
fn ok_wire() -> serde_json::Value {
    serde_json::json!({
        "choices": [{"message": {"role": "assistant", "audio": {"data": "QUJD"}}}],
        "usage": {"prompt_tokens": 4, "completion_tokens": 0, "total_tokens": 4}
    })
}

#[tokio::test]
async fn generate_audio_roundtrips_through_wiremock() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("Authorization", "Bearer test-key"))
        .and(body_string_contains("\"role\":\"assistant\"")) // 朗读文本须放 assistant
        .and(body_string_contains("你好")) // 文本透传
        .and(body_string_contains("\"format\":\"wav\"")) // audio 配置
        .respond_with(ResponseTemplate::new(200).set_body_json(ok_wire()))
        .mount(&server)
        .await;

    let req = AudioGenerationRequest {
        text: "你好".into(),
        voice: Some("冰糖".into()),
        ..Default::default()
    };
    let out = provider(&server)
        .generate_audio(MODEL, &req, None)
        .await
        .expect("TTS 往返应成功");
    assert_eq!(out.model, MODEL, "回填实际 model id");
    assert_eq!(out.artifact.bytes, b"ABC", "base64 解码音频字节");
    assert_eq!(out.artifact.mime_type, "audio/wav", "默认 wav → audio/wav");
    assert_eq!(out.usage.input_tokens, 4);
}

/// BYOK per-call 覆盖：provider 构造注入平台 key，但 `generate_audio(.., Some(org_key))` 须用 org key 发
/// `Authorization: Bearer`。mock **只匹配 org key**——若误用平台 baked-in key 则 404（证明覆盖生效）。
#[tokio::test]
async fn generate_audio_uses_byok_credential_override() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("Authorization", "Bearer org-mimo-key")) // 只认 org 自备 key
        .respond_with(ResponseTemplate::new(200).set_body_json(ok_wire()))
        .mount(&server)
        .await;

    let req = AudioGenerationRequest {
        text: "hi".into(),
        ..Default::default()
    };
    // 平台 key = "test-key"（provider helper）；调用传 Some("org-mimo-key") 覆盖。
    let out = provider(&server)
        .generate_audio(MODEL, &req, Some("org-mimo-key"))
        .await
        .expect("BYOK 覆盖 key 应被上游接受（mock 只匹配 org key）");
    assert_eq!(out.artifact.bytes, b"ABC");
}

#[tokio::test]
async fn upstream_error_status_maps_to_upstream() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(400)
                .set_body_string(r#"{"error":{"code":"InvalidFormat","message":"bad"}}"#),
        )
        .mount(&server)
        .await;

    let req = AudioGenerationRequest {
        text: "x".into(),
        ..Default::default()
    };
    let err = provider(&server)
        .generate_audio(MODEL, &req, None)
        .await
        .expect_err("非 2xx 应映射 Upstream");
    assert!(
        matches!(err, GenerationError::Upstream { status: 400, .. }),
        "得到: {err:?}"
    );
}

#[tokio::test]
async fn empty_text_rejected_without_calling_upstream() {
    let server = MockServer::start().await;
    // 不挂任何 mock：若误触上游会 404；空 text 应在本地短路 BadRequest。
    let req = AudioGenerationRequest {
        text: "   ".into(),
        ..Default::default()
    };
    let err = provider(&server)
        .generate_audio(MODEL, &req, None)
        .await
        .expect_err("空 text 应 BadRequest");
    assert!(
        matches!(err, GenerationError::BadRequest(_)),
        "得到: {err:?}"
    );
}
