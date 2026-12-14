//! Veo 视频 provider 的 wiremock 全程往返回归（真 TCP 假上游，把 Gemini LRO submit/poll/下载 wire 形冻成离线测试）。
//! 复用本仓既有「wiremock 真上游」范式，CI 离线绿、不打真实 Google Veo。
//!
//! 重点钉死 Veo 与 Seedance 的两处 wire 差异：①LRO `done` 轮询 ②产物下载须带 `x-goog-api-key` + 302 重定向，且
//! **逐跳按同源判 key 转发**：同源重定向（Veo 同 host `/download/…`）重附 key、跨 host（签名存储 URL）剥 key
//! —— 见 `download_follows_same_origin_redirect_forwarding_key` / `download_strips_key_on_cross_origin_redirect`。

use fflocore_genmedia::{
    GenerationError, JobStatus, UpstreamJobRef, VeoProvider, VideoGenerationProvider,
    VideoGenerationRequest,
};
use wiremock::matchers::{body_string_contains, header, method, path};
use wiremock::{Match, Mock, MockServer, Request, ResponseTemplate};

const MODEL: &str = "veo-3.1-generate-preview";
const KEY: &str = "test-veo-key";

fn provider(server: &MockServer) -> VeoProvider {
    VeoProvider::new(&format!("{}/v1beta", server.uri()), KEY).unwrap()
}

/// 自定义匹配器：断言某请求头**缺席**（用于证明产物下载重定向后不转发 `x-goog-api-key`）。
struct HeaderAbsent(&'static str);
impl Match for HeaderAbsent {
    fn matches(&self, req: &Request) -> bool {
        !req.headers.contains_key(self.0)
    }
}

#[tokio::test]
async fn submit_roundtrips_and_returns_operation_name() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/v1beta/models/{MODEL}:predictLongRunning")))
        .and(header("x-goog-api-key", KEY))
        .and(body_string_contains("a serene mountain lake at dawn"))
        .and(body_string_contains("\"durationSeconds\":8")) // 钉死 parameters wire 形
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "name": "models/veo-3.1-generate-preview/operations/op-abc123"
        })))
        .mount(&server)
        .await;

    let req = VideoGenerationRequest {
        prompt: "a serene mountain lake at dawn".into(),
        aspect_ratio: Some("16:9".into()),
        resolution: Some("1080p".into()),
        duration_seconds: Some(8),
        ..Default::default()
    };
    let job_ref = provider(&server)
        .submit_video(MODEL, &req, None)
        .await
        .expect("submit 应成功");
    assert_eq!(
        job_ref,
        UpstreamJobRef("models/veo-3.1-generate-preview/operations/op-abc123".into())
    );
}

#[tokio::test]
async fn submit_rejects_empty_prompt_without_calling_upstream() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0) // 上游零调用
        .mount(&server)
        .await;

    let req = VideoGenerationRequest {
        prompt: "  ".into(),
        ..Default::default()
    };
    let err = provider(&server)
        .submit_video(MODEL, &req, None)
        .await
        .expect_err("空 prompt 应 BadRequest");
    assert!(
        matches!(err, GenerationError::BadRequest(_)),
        "得到: {err:?}"
    );
}

#[tokio::test]
async fn submit_rejects_image_url_without_calling_upstream() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0) // Veo 不接受 URL 首帧，本地即拒，不触上游
        .mount(&server)
        .await;

    let req = VideoGenerationRequest {
        prompt: "她转身微笑".into(),
        first_frame_image_url: Some("https://example.com/portrait.jpg".into()),
        ..Default::default()
    };
    let err = provider(&server)
        .submit_video(MODEL, &req, None)
        .await
        .expect_err("Veo URL 首帧应 BadRequest（须 inline）");
    assert!(
        matches!(err, GenerationError::BadRequest(_)),
        "得到: {err:?}"
    );
}

#[tokio::test]
async fn submit_image_to_video_inline_roundtrips() {
    use fflocore_genmedia::InputImage;
    let server = MockServer::start().await;
    // 钉死 inline 首帧 wire 形：body 含**扁平** `bytesBase64Encoded` + `mimeType`（#192 真机核实 Veo predict 的
    // `Image` 类型用扁平形；`inlineData` 嵌套是 generateContent Part 约定，上游返 400「isn't supported」）。
    Mock::given(method("POST"))
        .and(path(format!("/v1beta/models/{MODEL}:predictLongRunning")))
        .and(header("x-goog-api-key", KEY))
        .and(body_string_contains("bytesBase64Encoded"))
        .and(body_string_contains("image/png"))
        .and(body_string_contains("QUJD"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "name": "models/veo-3.1-generate-preview/operations/op-i2v"
        })))
        .mount(&server)
        .await;

    let req = VideoGenerationRequest {
        prompt: "她缓缓转头微笑".into(),
        first_frame_image_inline: Some(InputImage {
            mime_type: "image/png".into(),
            data_base64: "QUJD".into(), // "ABC"
        }),
        ..Default::default()
    };
    let job_ref = provider(&server)
        .submit_video(MODEL, &req, None)
        .await
        .expect("inline 图生视频 submit 应成功");
    assert_eq!(
        job_ref,
        UpstreamJobRef("models/veo-3.1-generate-preview/operations/op-i2v".into())
    );
}

#[tokio::test]
async fn submit_maps_upstream_error_status() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(429)
                .set_body_string(r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED"}}"#),
        )
        .mount(&server)
        .await;

    let req = VideoGenerationRequest {
        prompt: "x".into(),
        ..Default::default()
    };
    let err = provider(&server)
        .submit_video(MODEL, &req, None)
        .await
        .expect_err("上游 429 应映射 Upstream");
    match err {
        GenerationError::Upstream { status, detail } => {
            assert_eq!(status, 429);
            assert!(
                detail.contains("RESOURCE_EXHAUSTED"),
                "保留截断摘要: {detail}"
            );
        }
        other => panic!("期望 Upstream，得到 {other:?}"),
    }
}

#[tokio::test]
async fn poll_not_done_is_running() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(
            "/v1beta/models/veo-3.1-generate-preview/operations/op-x",
        ))
        .and(header("x-goog-api-key", KEY))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "name": "models/veo-3.1-generate-preview/operations/op-x",
            "done": false
        })))
        .mount(&server)
        .await;

    let poll = provider(&server)
        .poll_job(
            &UpstreamJobRef("models/veo-3.1-generate-preview/operations/op-x".into()),
            None,
        )
        .await
        .expect("poll 应成功");
    assert_eq!(poll.status, JobStatus::Running);
    assert!(!poll.status.is_terminal(), "未 done 应继续轮询");
    assert!(poll.artifact.is_none());
}

#[tokio::test]
async fn poll_done_succeeded_extracts_uri() {
    let server = MockServer::start().await;
    let uri = "https://generativelanguage.googleapis.com/v1beta/files/vid-1:download?alt=media";
    Mock::given(method("GET"))
        .and(path(
            "/v1beta/models/veo-3.1-generate-preview/operations/op-ok",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "done": true,
            "response": {"generateVideoResponse": {"generatedSamples": [
                {"video": {"uri": uri, "mimeType": "video/mp4"}}
            ]}}
        })))
        .mount(&server)
        .await;

    let poll = provider(&server)
        .poll_job(
            &UpstreamJobRef("models/veo-3.1-generate-preview/operations/op-ok".into()),
            None,
        )
        .await
        .expect("poll 应成功");
    assert_eq!(poll.status, JobStatus::Succeeded);
    let art = poll.artifact.expect("成功须带产物引用");
    assert_eq!(art.video_url, uri);
    assert_eq!(art.usage.output_tokens, 0, "Veo 按秒计——零 token");
}

#[tokio::test]
async fn poll_done_with_error_is_failed() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "done": true,
            "error": {"code": 3, "message": "safety filters blocked the prompt"}
        })))
        .mount(&server)
        .await;

    let poll = provider(&server)
        .poll_job(&UpstreamJobRef("models/m/operations/op-bad".into()), None)
        .await
        .expect("poll 应成功");
    assert_eq!(poll.status, JobStatus::Failed);
    assert!(poll.artifact.is_none(), "失败不带产物");
    assert_eq!(
        poll.detail.as_deref(),
        Some("safety filters blocked the prompt")
    );
}

/// 下载核心差异之一：**同源**重定向仍带 key。真机（2026-06-16）Veo 的 `:download` 会 302 到**同 host** 的
/// `/download/v1beta/files/…`，仍需 `x-goog-api-key`（裸取 → 403）——故同源重定向目标须重附 key。
#[tokio::test]
async fn download_follows_same_origin_redirect_forwarding_key() {
    let server = MockServer::start().await;
    let mp4 = b"\x00\x00\x00\x18ftypisomVEO-REAL".to_vec();
    // 首跳：googleapis 下载 URL（须带 key）→ 302 指向**同 host** 的 /download/… 路径。
    Mock::given(method("GET"))
        .and(path("/v1beta/files/vid-1:download"))
        .and(header("x-goog-api-key", KEY))
        .respond_with(ResponseTemplate::new(302).insert_header(
            "location",
            format!("{}/download/v1beta/files/vid-1:download", server.uri()),
        ))
        .mount(&server)
        .await;
    // 同源重定向目标：断言**仍带** key 头（证明同源重附凭证），返回 mp4。
    Mock::given(method("GET"))
        .and(path("/download/v1beta/files/vid-1:download"))
        .and(header("x-goog-api-key", KEY))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "video/mp4")
                .set_body_bytes(mp4.clone()),
        )
        .mount(&server)
        .await;

    let url = format!("{}/v1beta/files/vid-1:download?alt=media", server.uri());
    let art = provider(&server)
        .download_artifact(&url, 10 * 1024 * 1024, None)
        .await
        .expect("下载（含同源重定向）应成功");
    assert_eq!(art.bytes, mp4, "字节原样透传");
    assert_eq!(art.mime_type, "video/mp4");
}

/// 下载核心差异之二：**跨 host** 重定向（真正的签名存储 URL、自带鉴权）剥 key——绝不把 key 漏给非上游域。
/// 用第二个 mock server（不同 host:port）模拟签名存储域，断言重定向目标**无** key 头。
#[tokio::test]
async fn download_strips_key_on_cross_origin_redirect() {
    let upstream = MockServer::start().await;
    let storage = MockServer::start().await; // 不同 host:port = 跨源（签名存储域）。
    let mp4 = b"\x00\x00\x00\x18ftypisomSIGNED".to_vec();
    // 首跳（上游域，须带 key）→ 302 指向跨 host 的签名存储 URL。
    Mock::given(method("GET"))
        .and(path("/v1beta/files/vid-2:download"))
        .and(header("x-goog-api-key", KEY))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("location", format!("{}/signed/vid-2.mp4", storage.uri())),
        )
        .mount(&upstream)
        .await;
    // 跨源重定向目标：断言**无** key 头（证明不把凭证漏给签名存储域），返回 mp4。
    Mock::given(method("GET"))
        .and(path("/signed/vid-2.mp4"))
        .and(HeaderAbsent("x-goog-api-key"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "video/mp4")
                .set_body_bytes(mp4.clone()),
        )
        .mount(&storage)
        .await;

    let url = format!("{}/v1beta/files/vid-2:download?alt=media", upstream.uri());
    let art = provider(&upstream)
        .download_artifact(&url, 10 * 1024 * 1024, None)
        .await
        .expect("下载（含跨源重定向）应成功");
    assert_eq!(art.bytes, mp4, "字节原样透传");
    assert_eq!(art.mime_type, "video/mp4");
}

#[tokio::test]
async fn download_rejects_oversize_artifact() {
    let server = MockServer::start().await;
    let big = vec![0u8; 4096];
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(big))
        .mount(&server)
        .await;

    let url = format!("{}/v1beta/files/big:download?alt=media", server.uri());
    let err = provider(&server)
        .download_artifact(&url, 1024, None)
        .await
        .expect_err("超限应报 ArtifactTooLarge");
    assert!(
        matches!(err, GenerationError::ArtifactTooLarge { limit_bytes: 1024 }),
        "得到: {err:?}"
    );
}

#[tokio::test]
async fn full_lifecycle_submit_poll_download() {
    let server = MockServer::start().await;
    // submit → operation name
    Mock::given(method("POST"))
        .and(path(format!("/v1beta/models/{MODEL}:predictLongRunning")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "name": "models/veo-3.1-generate-preview/operations/op-life"
        })))
        .mount(&server)
        .await;
    // poll → done + 产物 URI 指向本 server（同域，下载首跳带 key）。
    let dl = format!("{}/v1beta/files/life:download?alt=media", server.uri());
    Mock::given(method("GET"))
        .and(path(
            "/v1beta/models/veo-3.1-generate-preview/operations/op-life",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "done": true,
            "response": {"generateVideoResponse": {"generatedSamples": [{"video": {"uri": dl}}]}}
        })))
        .mount(&server)
        .await;
    // 下载（无重定向，直接 200）。
    let mp4 = b"\x00\x00\x00\x18ftypisomLIFE".to_vec();
    Mock::given(method("GET"))
        .and(path("/v1beta/files/life:download"))
        .and(header("x-goog-api-key", KEY))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "video/mp4")
                .set_body_bytes(mp4.clone()),
        )
        .mount(&server)
        .await;

    let p = provider(&server);
    let req = VideoGenerationRequest {
        prompt: "harbor at dusk, cinematic".into(),
        duration_seconds: Some(6),
        ..Default::default()
    };
    let job_ref = p.submit_video(MODEL, &req, None).await.expect("submit");
    let poll = p.poll_job(&job_ref, None).await.expect("poll");
    assert_eq!(poll.status, JobStatus::Succeeded);
    let art = poll.artifact.expect("产物引用");
    let downloaded = p
        .download_artifact(&art.video_url, 10 * 1024 * 1024, None)
        .await
        .expect("下载");
    assert_eq!(downloaded.bytes, mp4);
}

/// BYOK per-call 覆盖：provider 构造注入平台 key，但 `submit_video(.., Some(org_key))` 须用 org key 发
/// `x-goog-api-key`。mock **只匹配 org key**——若误用平台 baked-in `KEY` 则 404（证明覆盖生效）。
#[tokio::test]
async fn submit_uses_byok_credential_override() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/v1beta/models/{MODEL}:predictLongRunning")))
        .and(header("x-goog-api-key", "org-veo-key")) // 只认 org 自备 key（非平台 KEY）
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "name": "models/veo-3.1-generate-preview/operations/op-byok"
        })))
        .mount(&server)
        .await;

    let req = VideoGenerationRequest {
        prompt: "harbor at dusk".into(),
        ..Default::default()
    };
    let job_ref = provider(&server)
        .submit_video(MODEL, &req, Some("org-veo-key"))
        .await
        .expect("BYOK 覆盖 key 应被上游接受（mock 只匹配 org key）");
    assert_eq!(
        job_ref,
        UpstreamJobRef("models/veo-3.1-generate-preview/operations/op-byok".into())
    );
}
