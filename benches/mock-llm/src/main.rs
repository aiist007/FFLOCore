use axum::{
    extract::Json,
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::post,
    Router,
};
use serde::{Deserialize, Serialize};
use std::convert::Infallible;
use std::time::Duration;
use tokio::net::TcpListener;

/// OpenAI-compatible Chat Completion request (subset).
#[derive(Deserialize)]
struct ChatRequest {
    stream: Option<bool>,
    // We don't validate the rest — just echo a plausible response.
}

/// OpenAI-compatible non-streaming response.
#[derive(Serialize)]
struct ChatResponse {
    id: String,
    object: &'static str,
    created: u64,
    model: &'static str,
    choices: Vec<Choice>,
    usage: Usage,
}

#[derive(Serialize)]
struct Choice {
    index: u32,
    message: Message,
    finish_reason: &'static str,
}

#[derive(Serialize)]
struct Message {
    role: &'static str,
    content: &'static str,
}

#[derive(Serialize)]
struct Usage {
    prompt_tokens: u32,
    completion_tokens: u32,
    total_tokens: u32,
}

/// Streaming chunk.
#[derive(Serialize)]
struct StreamChunk {
    id: String,
    object: &'static str,
    created: u64,
    model: &'static str,
    choices: Vec<StreamChoice>,
}

#[derive(Serialize)]
struct StreamChoice {
    index: u32,
    delta: Delta,
    finish_reason: Option<&'static str>,
}

#[derive(Serialize)]
struct Delta {
    role: Option<&'static str>,
    content: Option<String>,
}

// ~200 tokens of lorem text for realistic response size
const RESPONSE_TEXT: &str = "The quick brown fox jumps over the lazy dog. This is a benchmark response from the mock LLM server. It contains approximately two hundred tokens worth of text to simulate a realistic API response payload. The purpose of this mock server is to measure the pure proxy overhead of the FFLOCore gateway without any actual LLM inference latency. By returning a fixed response with zero artificial delay, we can isolate the overhead introduced by the gateway's routing, authentication, guardrail processing, metering, and retention layers. Each layer adds some CPU and I/O overhead that we want to quantify precisely. The benchmark measures P50, P95, and P99 latency at various throughput levels to understand how the gateway performs under load. This approach follows the same methodology used by TensorZero and Kong in their published benchmarks. Additional filler text to reach approximately 200 tokens in total response length for the benchmark. More words here. And here. Testing one two three four five six seven eight nine ten. Final sentence.";

const CHUNKS: &[&str] = &[
    "The quick brown fox ",
    "jumps over the lazy dog. ",
    "This is a benchmark response ",
    "from the mock LLM server. ",
    "It contains approximately ",
    "two hundred tokens worth ",
    "of text to simulate a ",
    "realistic API response payload. ",
    "The purpose of this mock ",
    "server is to measure the ",
    "pure proxy overhead of the ",
    "FFLOCore gateway ",
    "without any actual LLM ",
    "inference latency. ",
    "By returning a fixed response ",
    "with zero artificial delay, ",
    "we can isolate the overhead ",
    "introduced by the gateway's ",
    "routing, authentication, ",
    "guardrail processing, metering, ",
    "and retention layers.",
];

async fn chat_completions(Json(req): Json<ChatRequest>) -> Response {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();

    if req.stream.unwrap_or(false) {
        // Streaming SSE response
        let stream = async_stream::stream! {
            for (i, chunk) in CHUNKS.iter().enumerate() {
                let c = StreamChunk {
                    id: "chatcmpl-bench".into(),
                    object: "chat.completion.chunk",
                    created: now,
                    model: "bench-model",
                    choices: vec![StreamChoice {
                        index: 0,
                        delta: if i == 0 {
                            Delta { role: Some("assistant"), content: Some(chunk.to_string()) }
                        } else {
                            Delta { role: None, content: Some(chunk.to_string()) }
                        },
                        finish_reason: None,
                    }],
                };
                yield Ok::<_, Infallible>(Event::default().data(serde_json::to_string(&c).unwrap()));
                // Small inter-chunk delay to simulate realistic SSE pacing
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            // Final chunk with finish_reason
            let final_chunk = StreamChunk {
                id: "chatcmpl-bench".into(),
                object: "chat.completion.chunk",
                created: now,
                model: "bench-model",
                choices: vec![StreamChoice {
                    index: 0,
                    delta: Delta { role: None, content: None },
                    finish_reason: Some("stop"),
                }],
            };
            yield Ok::<_, Infallible>(Event::default().data(serde_json::to_string(&final_chunk).unwrap()));
            yield Ok::<_, Infallible>(Event::default().data("[DONE]"));
        };

        Sse::new(stream)
            .keep_alive(KeepAlive::default())
            .into_response()
    } else {
        // Non-streaming JSON response
        let resp = ChatResponse {
            id: "chatcmpl-bench".into(),
            object: "chat.completion",
            created: now,
            model: "bench-model",
            choices: vec![Choice {
                index: 0,
                message: Message {
                    role: "assistant",
                    content: RESPONSE_TEXT,
                },
                finish_reason: "stop",
            }],
            usage: Usage {
                prompt_tokens: 10,
                completion_tokens: 200,
                total_tokens: 210,
            },
        };
        Json(resp).into_response()
    }
}

/// Health check for the mock itself.
async fn health() -> &'static str {
    "ok"
}

#[tokio::main]
async fn main() {
    let delay_ms: u64 = std::env::var("MOCK_DELAY_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    let port: u16 = std::env::var("MOCK_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(9999);

    let app = Router::new()
        .route("/v1/chat/completions", post(chat_completions))
        .route("/health", axum::routing::get(health));

    let addr = format!("127.0.0.1:{port}");
    println!("Mock LLM server listening on {addr} (delay={delay_ms}ms)");

    let listener = TcpListener::bind(&addr).await.unwrap();
    axum::serve(listener, app).await.unwrap();
}
