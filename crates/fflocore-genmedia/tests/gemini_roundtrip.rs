//! Gemini 图像 provider 的 wiremock 全程往返回归（真 TCP 假上游，把 generateContent 出图 wire 形冻成离线测试）。
//! 复用本仓既有「wiremock 真上游」范式（见协议原生路由测试），CI 离线绿、不打真实 Gemini。

use fflocore_genmedia::{
    GeminiImageProvider, GenerationError, ImageGenerationProvider, ImageGenerationRequest,
};
use wiremock::matchers::{body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn generate_image_roundtrips_through_wiremock() {
    let server = MockServer::start().await;
    // "ABC" base64 = "QUJD"。
    let wire = serde_json::json!({
        "candidates": [{
            "content": {"role": "model", "parts": [
                {"text": "done"},
                {"inlineData": {"mimeType": "image/png", "data": "QUJD"}}
            ]},
            "finishReason": "STOP"
        }],
        "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 100, "totalTokenCount": 110}
    });
    Mock::given(method("POST"))
        .and(path("/v1/models/gemini-3-pro-image:generateContent"))
        .and(header("x-goog-api-key", "test-key"))
        .and(body_string_contains("responseModalities")) // 钉死出图请求 wire 形
        .and(body_string_contains("\"imageSize\":\"2K\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(&wire))
        .mount(&server)
        .await;

    let provider = GeminiImageProvider::new(&format!("{}/v1", server.uri()), "test-key").unwrap();
    let req = ImageGenerationRequest {
        prompt: "a cat".into(),
        aspect_ratio: Some("1:1".into()),
        image_size: Some("2K".into()),
        ..Default::default()
    };
    let out = provider
        .generate_image("gemini-3-pro-image", &req, None)
        .await
        .expect("应往返成功");
    assert_eq!(out.model, "gemini-3-pro-image", "回填实际 model id");
    assert_eq!(out.artifacts.len(), 1);
    assert_eq!(out.artifacts[0].bytes, b"ABC", "产物 base64 解码");
    assert_eq!(out.artifacts[0].mime_type, "image/png");
    assert_eq!(out.text.as_deref(), Some("done"));
    assert_eq!(
        out.usage.output_tokens, 100,
        "图 token 计入 output（入既有账本）"
    );
    assert_eq!(out.usage.total_tokens, 110);
}

#[tokio::test]
async fn generate_image_maps_upstream_error_status() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(400)
                .set_body_string(r#"{"error":{"code":400,"status":"INVALID_ARGUMENT"}}"#),
        )
        .mount(&server)
        .await;

    let provider = GeminiImageProvider::new(&format!("{}/v1", server.uri()), "k").unwrap();
    let req = ImageGenerationRequest {
        prompt: "x".into(),
        ..Default::default()
    };
    let err = provider
        .generate_image("gemini-3-pro-image", &req, None)
        .await
        .expect_err("上游 400 应映射 Upstream 错误");
    match err {
        GenerationError::Upstream { status, detail } => {
            assert_eq!(status, 400);
            assert!(
                detail.contains("INVALID_ARGUMENT"),
                "保留截断摘要: {detail}"
            );
        }
        other => panic!("期望 Upstream，得到 {other:?}"),
    }
}

#[tokio::test]
async fn generate_image_rejects_empty_prompt_without_calling_upstream() {
    // 空 prompt 在构造阶段即拒，不发请求（mount 一个永不命中的 server 验「未触上游」）。
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0) // 断言上游零调用
        .mount(&server)
        .await;

    let provider = GeminiImageProvider::new(&format!("{}/v1", server.uri()), "k").unwrap();
    let req = ImageGenerationRequest {
        prompt: "   ".into(),
        ..Default::default()
    };
    let err = provider
        .generate_image("gemini-3-pro-image", &req, None)
        .await
        .expect_err("空 prompt 应 BadRequest");
    assert!(
        matches!(err, GenerationError::BadRequest(_)),
        "得到: {err:?}"
    );
}

/// BYOK per-call 覆盖：provider 构造注入平台 key，但 `generate_image(.., Some(org_key))` 须用 org key 发
/// `x-goog-api-key`。mock **只匹配 org key**——若误用平台 baked-in key 则 404（证明覆盖生效）。
#[tokio::test]
async fn generate_image_uses_byok_credential_override() {
    let server = MockServer::start().await;
    let wire = serde_json::json!({
        "candidates": [{
            "content": {"role": "model", "parts": [
                {"inlineData": {"mimeType": "image/png", "data": "QUJD"}}
            ]},
            "finishReason": "STOP"
        }],
        "usageMetadata": {"promptTokenCount": 1, "candidatesTokenCount": 1, "totalTokenCount": 2}
    });
    Mock::given(method("POST"))
        .and(path("/v1/models/gemini-3-pro-image:generateContent"))
        .and(header("x-goog-api-key", "org-byok-key")) // 只认 org 自备 key
        .respond_with(ResponseTemplate::new(200).set_body_json(&wire))
        .mount(&server)
        .await;

    // 平台 key = "platform-key"；调用传 Some("org-byok-key") 覆盖。
    let provider =
        GeminiImageProvider::new(&format!("{}/v1", server.uri()), "platform-key").unwrap();
    let req = ImageGenerationRequest {
        prompt: "a cat".into(),
        ..Default::default()
    };
    let out = provider
        .generate_image("gemini-3-pro-image", &req, Some("org-byok-key"))
        .await
        .expect("BYOK 覆盖 key 应被上游接受（mock 只匹配 org key）");
    assert_eq!(out.artifacts.len(), 1, "覆盖 key 往返出图成功");
}
