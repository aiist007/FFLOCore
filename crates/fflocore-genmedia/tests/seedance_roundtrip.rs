//! Seedance 视频 provider 的 wiremock 全程往返回归（真 TCP 假上游，把 task API submit/poll/下载 wire 形冻成离线测试）。
//! 复用本仓既有「wiremock 真上游」范式，CI 离线绿、不打真实火山方舟。

use fflocore_genmedia::{
    GenerationError, JobStatus, SeedanceProvider, UpstreamJobRef, VideoGenerationProvider,
    VideoGenerationRequest,
};
use wiremock::matchers::{body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const MODEL: &str = "doubao-seedance-2-0-260128";

fn provider(server: &MockServer) -> SeedanceProvider {
    SeedanceProvider::new(&format!("{}/api/v3", server.uri()), "test-ark-key").unwrap()
}

#[tokio::test]
async fn submit_roundtrips_and_returns_task_id() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v3/contents/generations/tasks"))
        .and(header("Authorization", "Bearer test-ark-key"))
        .and(body_string_contains("doubao-seedance-2-0-260128"))
        .and(body_string_contains("\"ratio\":\"16:9\"")) // 钉死 submit wire 形
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "cgt-abc123"})),
        )
        .mount(&server)
        .await;

    let req = VideoGenerationRequest {
        prompt: "a golden retriever running through a wheat field".into(),
        aspect_ratio: Some("16:9".into()),
        resolution: Some("1080p".into()),
        duration_seconds: Some(5),
        ..Default::default()
    };
    let job_ref = provider(&server)
        .submit_video(MODEL, &req, None)
        .await
        .expect("submit 应成功");
    assert_eq!(job_ref, UpstreamJobRef("cgt-abc123".into()));
}

#[tokio::test]
async fn submit_rejects_empty_prompt_without_calling_upstream() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0) // 断言上游零调用
        .mount(&server)
        .await;

    let req = VideoGenerationRequest {
        prompt: "   ".into(),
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
async fn submit_maps_upstream_error_status() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(429).set_body_string(r#"{"error":{"code":"RateLimitExceeded"}}"#),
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
                detail.contains("RateLimitExceeded"),
                "保留截断摘要: {detail}"
            );
        }
        other => panic!("期望 Upstream，得到 {other:?}"),
    }
}

#[tokio::test]
async fn poll_succeeded_returns_artifact_url_and_usage() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v3/contents/generations/tasks/cgt-abc123"))
        .and(header("Authorization", "Bearer test-ark-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "cgt-abc123",
            "status": "succeeded",
            "content": {"video_url": "https://tos.example.com/out.mp4?X-Tos-Expires=86400"},
            "usage": {"completion_tokens": 246840, "total_tokens": 246840}
        })))
        .mount(&server)
        .await;

    let poll = provider(&server)
        .poll_job(&UpstreamJobRef("cgt-abc123".into()), None)
        .await
        .expect("poll 应成功");
    assert_eq!(poll.status, JobStatus::Succeeded);
    let art = poll.artifact.expect("成功须带产物引用");
    assert_eq!(
        art.video_url,
        "https://tos.example.com/out.mp4?X-Tos-Expires=86400"
    );
    assert_eq!(
        art.usage.output_tokens, 246840,
        "completion_tokens 入 output（既有账本）"
    );
}

#[tokio::test]
async fn poll_running_is_non_terminal() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"status": "running"})),
        )
        .mount(&server)
        .await;

    let poll = provider(&server)
        .poll_job(&UpstreamJobRef("cgt-x".into()), None)
        .await
        .expect("poll 应成功");
    assert_eq!(poll.status, JobStatus::Running);
    assert!(!poll.status.is_terminal(), "running 非终态（应继续轮询）");
    assert!(poll.artifact.is_none());
}

#[tokio::test]
async fn download_streams_bytes_and_sniffs_mime() {
    let server = MockServer::start().await;
    // 假 mp4 字节（ftyp box 头，仅为校验透传）。
    let mp4 = b"\x00\x00\x00\x18ftypmp42fake-video-bytes".to_vec();
    Mock::given(method("GET"))
        .and(path("/out.mp4"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "video/mp4")
                .set_body_bytes(mp4.clone()),
        )
        .mount(&server)
        .await;

    let art = provider(&server)
        .download_artifact(&format!("{}/out.mp4", server.uri()), 10 * 1024 * 1024, None)
        .await
        .expect("下载应成功");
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

    // 上限 1024 < 4096 → 应拒（Content-Length 先验命中）。
    let err = provider(&server)
        .download_artifact(&format!("{}/big.mp4", server.uri()), 1024, None)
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
    // submit → task id
    Mock::given(method("POST"))
        .and(path("/api/v3/contents/generations/tasks"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "cgt-life"})),
        )
        .mount(&server)
        .await;
    // poll → succeeded，产物 URL 指向本 server 的 /life.mp4
    let video_url = format!("{}/life.mp4", server.uri());
    Mock::given(method("GET"))
        .and(path("/api/v3/contents/generations/tasks/cgt-life"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "succeeded",
            "content": {"video_url": video_url},
            "usage": {"completion_tokens": 1000}
        })))
        .mount(&server)
        .await;
    // 产物下载
    let mp4 = b"\x00\x00\x00\x18ftypisomREAL".to_vec();
    Mock::given(method("GET"))
        .and(path("/life.mp4"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "video/mp4")
                .set_body_bytes(mp4.clone()),
        )
        .mount(&server)
        .await;

    let p = provider(&server);
    let req = VideoGenerationRequest {
        prompt: "harbor at dusk".into(),
        ..Default::default()
    };
    let job_ref = p.submit_video(MODEL, &req, None).await.expect("submit");
    let poll = p.poll_job(&job_ref, None).await.expect("poll");
    assert_eq!(poll.status, JobStatus::Succeeded);
    let art = poll.artifact.expect("产物引用");
    assert_eq!(art.usage.output_tokens, 1000);
    let downloaded = p
        .download_artifact(&art.video_url, 10 * 1024 * 1024, None)
        .await
        .expect("下载");
    assert_eq!(downloaded.bytes, mp4);
}

/// BYOK per-call 覆盖：provider 构造注入平台 ARK key，但 `submit_video(.., Some(org_key))` 须用 org key 发
/// `Authorization: Bearer`。mock **只匹配 org key**——若误用平台 baked-in key 则 404（证明覆盖生效）。
#[tokio::test]
async fn submit_uses_byok_credential_override() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v3/contents/generations/tasks"))
        .and(header("Authorization", "Bearer org-ark-key")) // 只认 org 自备 key
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "cgt-byok"})),
        )
        .mount(&server)
        .await;

    let req = VideoGenerationRequest {
        prompt: "harbor at dusk".into(),
        ..Default::default()
    };
    // 平台 key = "test-ark-key"（provider helper）；调用传 Some("org-ark-key") 覆盖。
    let job_ref = provider(&server)
        .submit_video(MODEL, &req, Some("org-ark-key"))
        .await
        .expect("BYOK 覆盖 key 应被上游接受（mock 只匹配 org key）");
    assert_eq!(job_ref, UpstreamJobRef("cgt-byok".into()));
}
