//! fflocore-admin-mcp 二进制入口：装配 env 配置 → stdio 上起 MCP server，直到宿主关流。
//! 安全模型与工具面见 lib.rs 顶注。

use rmcp::ServiceExt;

#[tokio::main]
async fn main() {
    // 日志一律走 stderr——stdout 是 MCP JSON-RPC 传输通道，任何杂音都会毒化协议流。
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cfg = match fflocore_admin_mcp::McpConfig::from_env() {
        Ok(c) => c,
        Err(e) => {
            // fail-fast：配置不齐宁可不起（同网关 admin 鉴权「未配即拒」口径）。退出码 2 = 配置错。
            eprintln!("fflocore-admin-mcp 启动失败：{e}");
            std::process::exit(2);
        }
    };
    let client = match fflocore_admin_mcp::GatewayClient::new(cfg) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("fflocore-admin-mcp 启动失败：{e}");
            std::process::exit(2);
        }
    };

    let service = match fflocore_admin_mcp::AdminMcpServer::new(client)
        .serve(rmcp::transport::stdio())
        .await
    {
        Ok(s) => s,
        Err(e) => {
            eprintln!("fflocore-admin-mcp MCP 初始化失败：{e}");
            std::process::exit(1);
        }
    };
    if let Err(e) = service.waiting().await {
        eprintln!("fflocore-admin-mcp 退出：{e}");
        std::process::exit(1);
    }
}
