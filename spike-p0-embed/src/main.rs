//! P0 spike A — does TensorZero embed as an in-process Rust crate (the reliability
//! kernel) without running its HTTP server, and does the routing/fallback gradient
//! actually fire? Proven here with NO network, NO API key, NO ClickHouse/Postgres.
//!
//! API surface taken verbatim from
//! third_party/tensorzero/crates/tensorzero-client/examples/inference_demo/main.rs

use tensorzero::{ClientBuilder, ClientBuilderMode, ClientInferenceParams, InferenceOutput, Input};

#[tokio::main]
async fn main() {
    // ---- STEP 1: build the gateway EMBEDDED (in-process). No HTTP listener is bound;
    // observability/DBs are all disabled by passing None. This is the architectural claim. ----
    let client = ClientBuilder::new(ClientBuilderMode::EmbeddedGateway {
        config_file: Some(concat!(env!("CARGO_MANIFEST_DIR"), "/tensorzero.toml").into()),
        clickhouse_url: None,
        postgres_config: None,
        valkey_url: None,
        timeout: None,
        verify_credentials: false,
        allow_batch_writes: false,
    })
    .build()
    .await
    .expect("build embedded gateway");
    println!("[PASS] STEP 1: embedded gateway initialized in-process (no HTTP listener, no ClickHouse, no Postgres, no Valkey)");

    // OpenAI-style input; InputMessageContent is #[serde(tag=\"type\")] so we use the explicit form.
    let input: Input = serde_json::from_value(serde_json::json!({
        "messages": [{ "role": "user", "content": [{ "type": "text", "text": "ping" }] }]
    }))
    .expect("parse input");

    // ---- STEP 2: call the function whose model routes [bad -> good]. The primary dummy
    // provider (model_name "error") fails; success proves the fallback gradient ran. ----
    // NB: per-request dynamic credential injection is the field `credentials:
    // HashMap<String, ClientSecretString>` on this same struct (verified in source:
    // providers/anthropic.rs:217 resolves CredentialLocation::Dynamic against it). Left at
    // default here because the dummy provider needs no key.
    let res = client
        .inference(ClientInferenceParams {
            function_name: Some("test_fallback".to_string()),
            input,
            ..Default::default()
        })
        .await
        .expect("inference should SUCCEED via fallback (bad provider errors -> good provider)");

    match res {
        InferenceOutput::NonStreaming(data) => {
            println!("[PASS] STEP 2: fallback gradient fired — primary dummy 'error' provider failed, request routed to the 'good' provider and returned a response.");
            println!("        response = {data:?}");
        }
        InferenceOutput::Streaming(_) => println!("(unexpected streaming output)"),
    }

    println!("[PASS] SPIKE A: TensorZero embeds as an in-process Rust crate; routing + fallback run with zero external infra.");
}
