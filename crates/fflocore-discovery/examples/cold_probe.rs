//! 一次性「冷启动发现」smoke-test（非生产件，验证 discover 真实表现用）：
//!   cargo run -p fflocore-discovery --example cold_probe -- <base_url>
//! 只读、fail-open；可选 env DISCOVERY_KEY 注入凭证（拉模型库需要）。
use fflocore_discovery::{DiscoveryClient, Resolver};

#[tokio::main]
async fn main() {
    let base_url = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "https://llm.ai-nebula.com".to_string());
    let key = std::env::var("DISCOVERY_KEY").ok();

    let resolver = Resolver::from_builtin().expect("内置种子");
    let client = DiscoveryClient::new(resolver).expect("发现客户端");
    let report = client
        .discover("cold-probe", &base_url, key.as_deref())
        .await;

    println!(
        "=== discover({base_url})  key={} ===",
        if key.is_some() { "<set>" } else { "<none>" }
    );
    println!("root           = {}", report.root);
    println!("live_protocols = {:?}", report.live_protocols);
    println!("models         = {} 条", report.models.len());
    println!("\n--- 六候选端点探测明细 ---");
    for e in &report.endpoints {
        println!(
            "  {:<18?} {:<40} alive={:<6?} status={:?}",
            e.protocol, e.base_url, e.alive, e.status
        );
    }
    if !report.models.is_empty() {
        println!("\n--- 解析出的模型（前 20）---");
        for m in report.models.iter().take(20) {
            println!("  {:<32} protocols={:?}", m.model_id, m.protocols);
        }
    }
    println!("\n--- 完整 JSON ---");
    println!(
        "{}",
        serde_json::to_string_pretty(&report).expect("serialize")
    );
}
