//! FFLOCore控制面 MCP server —— `/admin` 的「只读 + dry-run 预览」工具面（CF One stack 借鉴线②）。
//!
//! ## 安全模型（为什么是独立二进制、为什么只有半张工具面）
//!
//! - **凭证不入模型上下文**：admin token 由本进程 env 持有（[`McpConfig::from_env`]，
//!   `FFLOCORE_ADMIN_MCP_TOKEN` 或 `_FILE` secret-mount 变体——同 fflocore-config `env_secret`
//!   的 `_FILE` 约定，此处本地实现不跨 crate 掏私有函数）。模型侧只见工具名+参数+响应 JSON；
//!   token 用 [`secrecy`] 包裹（Debug 不露），仅在 Authorization header 构造一处 expose。
//! - **只读 + 预览半先行**：工具面只含 GET 端点与两个 dry-run 预览（`providers/apply` /
//!   `delete_org`）。预览请求的 `dry_run=true` 在本 crate 内**硬编码**（[`GatewayClient`] 的
//!   两个 preview 方法），入参结构里没有这个字段——模型无法翻转参数落地。落地动作（真 apply /
//!   真删）刻意不给工具：dry-run→人审→apply 闸的「人审」环节不被 agent 短路，落地留给人在
//!   console 二次确认（console 侧已有 #344/#346 的预览快照流）。
//! - **实际权限上界 = 宿主注入 token 的角色档**（RBAC ADR 0014 能力表）：注 auditor token 则
//!   连 providers 预览都 403；`preview_delete_org` 需 superadmin 档。工具面是形状，token 才是闸。
//! - **org 入参不可信**：路径段经 [`url::Url::path_segments_mut`] 百分号转义（`/`、`?`、`#`
//!   全部编码），杜绝用 org 参数注入路径或翻转 query（如 `acme?dry_run=false`）。
//!
//! ## 接入姿势（MCP 宿主配置示例）
//!
//! ```json
//! {
//!   "mcpServers": {
//!     "fflocore-admin": {
//!       "command": "fflocore-admin-mcp",
//!       "env": {
//!         "FFLOCORE_ADMIN_MCP_BASE_URL": "http://127.0.0.1:9999",
//!         "FFLOCORE_ADMIN_MCP_TOKEN": "<按需最小角色档的 admin token>"
//!       }
//!     }
//!   }
//! }
//! ```

use std::sync::Arc;

use rmcp::{
    ErrorData as McpError, ServerHandler,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerInfo},
    schemars, tool, tool_handler, tool_router,
};
use secrecy::{ExposeSecret, SecretString};

/// 启动期配置错误（fail-fast：配置不齐宁可不起，绝不半带凭证运行）。
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error(
        "缺 admin token：设 FFLOCORE_ADMIN_MCP_TOKEN 或 FFLOCORE_ADMIN_MCP_TOKEN_FILE（secret-mount）"
    )]
    MissingToken,
    #[error("读 token 文件失败（{path}）：{err}")]
    TokenFileUnreadable { path: String, err: String },
    #[error("token 为空白——检查 env/文件内容")]
    EmptyToken,
    #[error("网关 base URL 非法（{url}）：{err}")]
    BadBaseUrl { url: String, err: String },
}

/// 进程配置：网关地址 + admin token（宿主 env 注入，模型不可见）。
pub struct McpConfig {
    pub base_url: String,
    pub token: SecretString,
}

impl McpConfig {
    /// 从 env 装配：`FFLOCORE_ADMIN_MCP_BASE_URL`（缺省 `http://127.0.0.1:9999`）+
    /// `FFLOCORE_ADMIN_MCP_TOKEN`（直给优先）/ `FFLOCORE_ADMIN_MCP_TOKEN_FILE`（secret-mount）。
    pub fn from_env() -> Result<Self, ConfigError> {
        let base_url = std::env::var("FFLOCORE_ADMIN_MCP_BASE_URL")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "http://127.0.0.1:9999".to_string());
        let token = resolve_token(
            std::env::var("FFLOCORE_ADMIN_MCP_TOKEN").ok(),
            std::env::var("FFLOCORE_ADMIN_MCP_TOKEN_FILE").ok(),
        )?;
        Ok(Self { base_url, token })
    }
}

/// token 解析纯函数（可单测，不碰进程 env）：直给 env 优先，`_FILE` 兜底（读文件、修剪空白）。
/// 两者皆无 / 内容空白 → 错误（fail-fast，同网关 admin 鉴权「未配即拒」的口径）。
fn resolve_token(
    direct: Option<String>,
    file_path: Option<String>,
) -> Result<SecretString, ConfigError> {
    let raw = match (
        direct.filter(|v| !v.is_empty()),
        file_path.filter(|v| !v.is_empty()),
    ) {
        (Some(v), _) => v,
        (None, Some(path)) => {
            std::fs::read_to_string(&path).map_err(|e| ConfigError::TokenFileUnreadable {
                path,
                err: e.to_string(),
            })?
        }
        (None, None) => return Err(ConfigError::MissingToken),
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ConfigError::EmptyToken);
    }
    Ok(SecretString::from(trimmed.to_string()))
}

/// 调网关出错（工具层转成 `is_error` 的工具结果回给模型，不断连接）。
/// 错误文案只由「状态码 + 网关响应体 / 传输错误」拼成——**绝不**掺入 token。
#[derive(Debug, thiserror::Error)]
pub enum GatewayError {
    #[error("网关请求失败（传输层）：{0}")]
    Transport(String),
    #[error("网关回 {status}：{body}")]
    Status { status: u16, body: String },
}

/// `/admin` HTTP 客户端：持 base URL + token，路径段一律转义拼装。
pub struct GatewayClient {
    http: reqwest::Client,
    base: url::Url,
    token: SecretString,
}

impl GatewayClient {
    pub fn new(cfg: McpConfig) -> Result<Self, ConfigError> {
        let base = url::Url::parse(&cfg.base_url).map_err(|e| ConfigError::BadBaseUrl {
            url: cfg.base_url.clone(),
            err: e.to_string(),
        })?;
        if base.cannot_be_a_base() {
            return Err(ConfigError::BadBaseUrl {
                url: cfg.base_url,
                err: "须为 http(s)://host[:port] 形态".to_string(),
            });
        }
        Ok(Self {
            http: reqwest::Client::new(),
            base,
            token: cfg.token,
        })
    }

    /// 拼 URL：`segments` 逐段 push（percent-encode `/`、`?`、`#`——org 等入参不可信），
    /// `query` 走 `query_pairs_mut` 编码。构造期已排除 cannot-be-a-base，此处结构上不会失败。
    fn url(&self, segments: &[&str], query: &[(&str, String)]) -> Result<url::Url, GatewayError> {
        let mut u = self.base.clone();
        u.path_segments_mut()
            .map_err(|_| GatewayError::Transport("base URL 不可拼路径".to_string()))?
            .extend(segments);
        for (k, v) in query {
            u.query_pairs_mut().append_pair(k, v);
        }
        Ok(u)
    }

    /// 统一请求：带 Bearer、收响应。2xx → 响应体（JSON pretty 化，非 JSON 原样）；
    /// 非 2xx → [`GatewayError::Status`]（网关错误文案对人/模型都有用，原样透传）。
    async fn request(
        &self,
        method: reqwest::Method,
        url: url::Url,
        body: Option<serde_json::Value>,
    ) -> Result<String, GatewayError> {
        let mut req = self.http.request(method, url).header(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {}", self.token.expose_secret()),
        );
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| GatewayError::Transport(e.to_string()))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| GatewayError::Transport(e.to_string()))?;
        if status.is_success() {
            Ok(serde_json::from_str::<serde_json::Value>(&text)
                .and_then(|v| serde_json::to_string_pretty(&v))
                .unwrap_or(text))
        } else {
            Err(GatewayError::Status {
                status: status.as_u16(),
                body: text,
            })
        }
    }

    async fn get(
        &self,
        segments: &[&str],
        query: &[(&str, String)],
    ) -> Result<String, GatewayError> {
        let url = self.url(segments, query)?;
        self.request(reqwest::Method::GET, url, None).await
    }

    /// `POST /admin/providers/apply` 预览：`dry_run: true` **硬编码于此**，调用方（工具层/模型）
    /// 无法翻转。不带 `expected_version`——预览响应里的 `config_version` 供人落地时回带。
    async fn preview_apply_draft(&self, fragment: &str) -> Result<String, GatewayError> {
        let url = self.url(&["admin", "providers", "apply"], &[])?;
        let body = serde_json::json!({ "fragment": fragment, "dry_run": true });
        self.request(reqwest::Method::POST, url, Some(body)).await
    }

    /// `DELETE /admin/tenants/{org}?dry_run=true` 预览：`dry_run=true` **硬编码于此**；
    /// 预览豁免 `confirm`（服务端语义，见 tenancy.rs `DeleteOrgParams`），故根本不发它。
    async fn preview_delete_org(
        &self,
        org: &str,
        purge_content: Option<bool>,
        force: Option<bool>,
    ) -> Result<String, GatewayError> {
        let mut query: Vec<(&str, String)> = vec![("dry_run", "true".to_string())];
        if let Some(p) = purge_content {
            query.push(("purge_content", p.to_string()));
        }
        if let Some(f) = force {
            query.push(("force", f.to_string()));
        }
        let url = self.url(&["admin", "tenants", org], &query)?;
        self.request(reqwest::Method::DELETE, url, None).await
    }
}

// ---- 工具入参（schemars 出 JSON Schema；文档注释即模型可见的字段说明）----

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct OrgParams {
    /// 组织 id（如 `acme`）。
    pub org: String,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct UsageParams {
    /// 组织 id。
    pub org: String,
    /// 时间下界（RFC3339，含）。
    #[serde(default)]
    pub since: Option<String>,
    /// 时间上界（RFC3339，不含）。
    #[serde(default)]
    pub until: Option<String>,
    /// 按模型过滤。
    #[serde(default)]
    pub model: Option<String>,
    /// 按 provider 过滤。
    #[serde(default)]
    pub provider: Option<String>,
    /// 按应用维（project_id）过滤。
    #[serde(default)]
    pub project: Option<String>,
    /// 按密钥维（virtual_key_id）过滤。
    #[serde(default)]
    pub vkey: Option<String>,
    /// 时序归桶粒度：`hour`|`day`（缺省 `day`）。
    #[serde(default)]
    pub bucket: Option<String>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct CostParams {
    /// 组织 id。
    pub org: String,
    /// 时间下界（RFC3339，含）。
    #[serde(default)]
    pub since: Option<String>,
    /// 时间上界（RFC3339，不含）。
    #[serde(default)]
    pub until: Option<String>,
    /// 按模型过滤。
    #[serde(default)]
    pub model: Option<String>,
    /// 按 provider 过滤。
    #[serde(default)]
    pub provider: Option<String>,
    /// 按应用维（project_id）过滤（网关 `build_usage_filter` 对 cost 同样消费，codex P2 实锤补齐）。
    #[serde(default)]
    pub project: Option<String>,
    /// 按密钥维（virtual_key_id）过滤。
    #[serde(default)]
    pub vkey: Option<String>,
    /// 成本归因拆分维：`app`|`team`|`vkey`|`model`|`provider`（缺省 `model`）。
    #[serde(default)]
    pub by: Option<String>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct AuditParams {
    /// 组织 id。
    pub org: String,
    /// 按操作者过滤。
    #[serde(default)]
    pub actor: Option<String>,
    /// 按动作名过滤（如 `org.delete.preview`）。
    #[serde(default)]
    pub action: Option<String>,
    /// 按目标过滤。
    #[serde(default)]
    pub target: Option<String>,
    /// 条数上限。
    #[serde(default)]
    pub limit: Option<i64>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct PreviewApplyDraftParams {
    /// 探测草稿 TZ 配置片段原文（探测向导响应的 `tz_config_fragment`）。
    pub fragment: String,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct PreviewDeleteOrgParams {
    /// 组织 id。
    pub org: String,
    /// 落地时是否同时清除留存内容（影响 `content_purged` 与留存配置闸判定）。缺省 true。
    #[serde(default)]
    pub purge_content: Option<bool>,
    /// 是否越过活跃资源闸（影响 `blockers` 判定）。缺省 false。
    #[serde(default)]
    pub force: Option<bool>,
}

/// MCP server 本体：工具面 = 8 只读 + 2 预览，见 crate 顶注安全模型。
/// 注：rmcp 2.0 的 `#[tool_handler]` 缺省经 `Self::tool_router()` 静态构造取路由，
/// 不再是 1.x 的 `self.tool_router` 字段——故不存字段。
#[derive(Clone)]
pub struct AdminMcpServer {
    client: Arc<GatewayClient>,
}

/// 网关结果 → 工具结果：成功回响应 JSON；失败回 `is_error` 文本（状态码+网关文案），
/// 不升级为协议错误——鉴权 401/403、护栏 4xx 对模型是有用信号，应作为工具输出可见。
fn to_tool_result(res: Result<String, GatewayError>) -> Result<CallToolResult, McpError> {
    Ok(match res {
        Ok(body) => CallToolResult::success(vec![ContentBlock::text(body)]),
        Err(e) => CallToolResult::error(vec![ContentBlock::text(e.to_string())]),
    })
}

#[tool_router]
impl AdminMcpServer {
    pub fn new(client: GatewayClient) -> Self {
        Self {
            client: Arc::new(client),
        }
    }

    #[tool(
        description = "身份内省：当前 token 的角色档与能力集（GET /admin/me）。接入后先调它确认权限上界。",
        annotations(read_only_hint = true)
    )]
    async fn whoami(&self) -> Result<CallToolResult, McpError> {
        to_tool_result(self.client.get(&["admin", "me"], &[]).await)
    }

    #[tool(
        description = "列出全部组织（GET /admin/orgs）。",
        annotations(read_only_hint = true)
    )]
    async fn list_orgs(&self) -> Result<CallToolResult, McpError> {
        to_tool_result(self.client.get(&["admin", "orgs"], &[]).await)
    }

    #[tool(
        description = "组织树：org 下 teams/projects/vkeys 层级（GET /admin/tenants/{org}）。",
        annotations(read_only_hint = true)
    )]
    async fn get_tenant_tree(
        &self,
        Parameters(p): Parameters<OrgParams>,
    ) -> Result<CallToolResult, McpError> {
        to_tool_result(self.client.get(&["admin", "tenants", &p.org], &[]).await)
    }

    #[tool(
        description = "已接入网关的可路由模型清单（GET /admin/live-models——活配置实际声明集；\
                       编译期接入矩阵目录是另一端点 /admin/models，两者口径不同，codex P2 实锤）。",
        annotations(read_only_hint = true)
    )]
    async fn list_models(&self) -> Result<CallToolResult, McpError> {
        to_tool_result(self.client.get(&["admin", "live-models"], &[]).await)
    }

    #[tool(
        description = "组织用量时序（GET /admin/usage/{org}；ReadFinance 档）。",
        annotations(read_only_hint = true)
    )]
    async fn get_usage(
        &self,
        Parameters(p): Parameters<UsageParams>,
    ) -> Result<CallToolResult, McpError> {
        let mut q: Vec<(&str, String)> = Vec::new();
        push_opt(&mut q, "since", p.since);
        push_opt(&mut q, "until", p.until);
        push_opt(&mut q, "model", p.model);
        push_opt(&mut q, "provider", p.provider);
        push_opt(&mut q, "project", p.project);
        push_opt(&mut q, "vkey", p.vkey);
        push_opt(&mut q, "bucket", p.bucket);
        to_tool_result(self.client.get(&["admin", "usage", &p.org], &q).await)
    }

    #[tool(
        description = "组织成本归因（GET /admin/cost/{org}；ReadFinance 档），by 维拆分。",
        annotations(read_only_hint = true)
    )]
    async fn get_cost(
        &self,
        Parameters(p): Parameters<CostParams>,
    ) -> Result<CallToolResult, McpError> {
        let mut q: Vec<(&str, String)> = Vec::new();
        push_opt(&mut q, "since", p.since);
        push_opt(&mut q, "until", p.until);
        push_opt(&mut q, "model", p.model);
        push_opt(&mut q, "provider", p.provider);
        push_opt(&mut q, "project", p.project);
        push_opt(&mut q, "vkey", p.vkey);
        push_opt(&mut q, "by", p.by);
        to_tool_result(self.client.get(&["admin", "cost", &p.org], &q).await)
    }

    #[tool(
        description = "组织预算清单（GET /admin/budgets/{org}；ReadFinance 档）。",
        annotations(read_only_hint = true)
    )]
    async fn get_budgets(
        &self,
        Parameters(p): Parameters<OrgParams>,
    ) -> Result<CallToolResult, McpError> {
        to_tool_result(self.client.get(&["admin", "budgets", &p.org], &[]).await)
    }

    #[tool(
        description = "组织审计日志检索（GET /admin/audit/{org}；ReadAudit 档）。",
        annotations(read_only_hint = true)
    )]
    async fn list_audit(
        &self,
        Parameters(p): Parameters<AuditParams>,
    ) -> Result<CallToolResult, McpError> {
        let mut q: Vec<(&str, String)> = Vec::new();
        push_opt(&mut q, "actor", p.actor);
        push_opt(&mut q, "action", p.action);
        push_opt(&mut q, "target", p.target);
        push_opt(&mut q, "limit", p.limit.map(|v| v.to_string()));
        to_tool_result(self.client.get(&["admin", "audit", &p.org], &q).await)
    }

    #[tool(
        description = "【只读预览】探测草稿合并预览（POST /admin/providers/apply，dry_run 恒 true）：\
                       回将新增/扩展/跳过的模型清单与 config_version 基线指纹，不写盘不热重载。\
                       落地须由人持 config_version 在 console 确认——本工具面刻意无落地动作。",
        annotations(read_only_hint = true)
    )]
    async fn preview_apply_draft(
        &self,
        Parameters(p): Parameters<PreviewApplyDraftParams>,
    ) -> Result<CallToolResult, McpError> {
        to_tool_result(self.client.preview_apply_draft(&p.fragment).await)
    }

    #[tool(
        description = "【只读预览】删组织级联影响预览（DELETE /admin/tenants/{org}?dry_run=true 恒 true；\
                       需 superadmin 档）：回将删 teams/projects/vkeys 计数、启用中密钥数与 blockers \
                       拦路护栏清单，不删任何数据。落地须由人在 console 走两步确认——本工具面刻意无删除动作。",
        annotations(read_only_hint = true)
    )]
    async fn preview_delete_org(
        &self,
        Parameters(p): Parameters<PreviewDeleteOrgParams>,
    ) -> Result<CallToolResult, McpError> {
        to_tool_result(
            self.client
                .preview_delete_org(&p.org, p.purge_content, p.force)
                .await,
        )
    }
}

/// Some 才追加的 query 小助手（None = 用网关侧缺省，不发空参）。
fn push_opt<'a>(q: &mut Vec<(&'a str, String)>, key: &'a str, val: Option<String>) {
    if let Some(v) = val {
        q.push((key, v));
    }
}

#[tool_handler]
impl ServerHandler for AdminMcpServer {
    fn get_info(&self) -> ServerInfo {
        // rmcp 2.0 的 ServerInfo/Implementation 系 non-exhaustive——经 Default 起底、逐字段赋值。
        // 名字/版本须显式取本 crate 的 env!：`Implementation::from_build_env()` 的 env! 在
        // rmcp 自己编译期展开，跨 crate 会自报 "rmcp"（真机验出）。
        let mut info = ServerInfo::default();
        info.capabilities = ServerCapabilities::builder().enable_tools().build();
        let mut ident = Implementation::default();
        ident.name = env!("CARGO_PKG_NAME").to_string();
        ident.version = env!("CARGO_PKG_VERSION").to_string();
        info.server_info = ident;
        info.instructions = Some(
            "FFLOCoreLLM 网关控制面：只读查询 + dry-run 预览。凭证由宿主持有，\
             工具无落地/写入动作——预览后需人在 console 确认执行。先调 whoami 确认当前 token \
             的角色档（能力不足的端点会回 403）。"
                .to_string(),
        );
        info
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_partial_json, header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    // 纯 ASCII（真实 admin token 亦然）：非 ASCII 进 Authorization header 会让 wiremock 匹配口径失真。
    const TEST_TOKEN: &str = "tok-secret-never-leak-9f2a";

    fn server_for(mock: &MockServer) -> AdminMcpServer {
        let cfg = McpConfig {
            base_url: mock.uri(),
            token: SecretString::from(TEST_TOKEN.to_string()),
        };
        AdminMcpServer::new(GatewayClient::new(cfg).expect("mock uri 必为合法 base"))
    }

    /// 工具结果 → (is_error, 拼接文本)。文本经 serde 序列化整体扫描，结构变化也不漏。
    fn flatten(result: &CallToolResult) -> (bool, String) {
        let text = serde_json::to_string(result).expect("CallToolResult 可序列化");
        (result.is_error == Some(true), text)
    }

    // ---- 承重不变量①：预览必发 dry_run=true（模型侧无法翻转）----

    #[tokio::test]
    async fn preview_apply_draft_hardwires_dry_run_true() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/admin/providers/apply"))
            .and(body_partial_json(serde_json::json!({ "dry_run": true })))
            .and(header(
                "authorization",
                format!("Bearer {TEST_TOKEN}").as_str(),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "added_models": ["probe"], "dry_run": true, "config_version": "abc"
            })))
            .expect(1)
            .mount(&mock)
            .await;
        let srv = server_for(&mock);
        let res = srv
            .preview_apply_draft(Parameters(PreviewApplyDraftParams {
                fragment: "[models.probe]".to_string(),
            }))
            .await
            .expect("工具层不该回协议错误");
        let (is_err, text) = flatten(&res);
        assert!(!is_err, "2xx 应为成功结果：{text}");
        assert!(text.contains("config_version"), "预览响应应透传：{text}");
    }

    #[tokio::test]
    async fn preview_delete_org_hardwires_dry_run_and_never_sends_confirm() {
        let mock = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/admin/tenants/acme"))
            .and(query_param("dry_run", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "org_id": "acme", "dry_run": true, "blockers": []
            })))
            .expect(1)
            .mount(&mock)
            .await;
        let srv = server_for(&mock);
        let res = srv
            .preview_delete_org(Parameters(PreviewDeleteOrgParams {
                org: "acme".to_string(),
                purge_content: Some(false),
                force: None,
            }))
            .await
            .expect("工具层不该回协议错误");
        let (is_err, _) = flatten(&res);
        assert!(!is_err);

        let reqs = mock.received_requests().await.expect("wiremock 记录了请求");
        let q = reqs[0].url.query().unwrap_or("");
        // 预览豁免 confirm 是服务端语义；客户端连参数都不该发（发了=暗示本工具能凑齐真删参数）。
        assert!(!q.contains("confirm"), "预览绝不发 confirm：{q}");
        assert!(q.contains("purge_content=false"), "显式参数应透传：{q}");
        assert!(!q.contains("force"), "None 参数不发、用网关缺省：{q}");
    }

    // ---- 承重不变量②：org 入参不可信——路径/查询注入被转义封死 ----

    #[tokio::test]
    async fn org_path_segment_injection_is_escaped() {
        let mock = MockServer::start().await;
        // 兜底 mock：断言只看 received_requests，注入若逃逸转义会打到别的 path 形状。
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&mock)
            .await;
        let srv = server_for(&mock);
        let _ = srv
            .preview_delete_org(Parameters(PreviewDeleteOrgParams {
                org: "acme?dry_run=false&confirm=acme".to_string(),
                purge_content: None,
                force: None,
            }))
            .await;

        let reqs = mock.received_requests().await.expect("wiremock 记录了请求");
        let url = &reqs[0].url;
        // `?` 必须被编进路径段：query 里只有我们硬编码的 dry_run=true，翻转参数没能逃逸成真 query。
        assert_eq!(
            url.query(),
            Some("dry_run=true"),
            "查询注入必须被封死：{url}"
        );
        let segs: Vec<_> = url.path_segments().expect("有路径").collect();
        assert_eq!(segs.len(), 3, "org 恒为单一路径段（无路径注入）：{url}");
        assert_eq!(segs[0], "admin");
        assert_eq!(segs[1], "tenants");
    }

    // ---- 承重不变量③：token 只进 header，永不出现在工具输出（含错误路径）----

    #[tokio::test]
    async fn gateway_error_surfaces_status_and_body_but_never_token() {
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/admin/me"))
            .respond_with(ResponseTemplate::new(403).set_body_string("角色无此能力"))
            .mount(&mock)
            .await;
        let srv = server_for(&mock);
        let res = srv
            .whoami()
            .await
            .expect("鉴权失败应回 is_error 工具结果，不断连接");
        let (is_err, text) = flatten(&res);
        assert!(is_err, "403 应标 is_error：{text}");
        assert!(
            text.contains("403") && text.contains("角色无此能力"),
            "状态与网关文案应透传：{text}"
        );
        assert!(!text.contains(TEST_TOKEN), "token 绝不入工具输出：{text}");
    }

    // ---- 承重不变量④：工具面冻结——只读 8 + 预览 2，零 commit/write 工具 ----

    #[test]
    fn tool_surface_is_frozen_readonly_plus_preview() {
        let router = AdminMcpServer::tool_router();
        let mut names: Vec<String> = router
            .list_all()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "get_budgets",
                "get_cost",
                "get_tenant_tree",
                "get_usage",
                "list_audit",
                "list_models",
                "list_orgs",
                "preview_apply_draft",
                "preview_delete_org",
                "whoami",
            ],
            "工具面变更须过本测试——新增写/落地工具是安全模型级变更，别静默混入"
        );
    }

    // ---- codex P2 回归钉：list_models 打活配置端点、get_cost 全维透传 ----

    #[tokio::test]
    async fn list_models_reads_live_models_not_compile_time_catalog() {
        let mock = MockServer::start().await;
        // 只挂 live-models：若实现退回编译期目录端点 /admin/models 会 404 → is_error。
        Mock::given(method("GET"))
            .and(path("/admin/live-models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "configured": true, "count": 0, "models": []
            })))
            .expect(1)
            .mount(&mock)
            .await;
        let srv = server_for(&mock);
        let res = srv.list_models().await.expect("工具层不该回协议错误");
        let (is_err, text) = flatten(&res);
        assert!(!is_err, "须打 /admin/live-models（活配置声明集）：{text}");
    }

    #[tokio::test]
    async fn get_cost_forwards_project_and_vkey_filters() {
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/admin/cost/acme"))
            .and(query_param("project", "proj-1"))
            .and(query_param("vkey", "vk-1"))
            .and(query_param("by", "vkey"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "org_id": "acme", "items": []
            })))
            .expect(1)
            .mount(&mock)
            .await;
        let srv = server_for(&mock);
        let res = srv
            .get_cost(Parameters(CostParams {
                org: "acme".to_string(),
                since: None,
                until: None,
                model: None,
                provider: None,
                project: Some("proj-1".to_string()),
                vkey: Some("vk-1".to_string()),
                by: Some("vkey".to_string()),
            }))
            .await
            .expect("工具层不该回协议错误");
        let (is_err, text) = flatten(&res);
        assert!(
            !is_err,
            "project/vkey 过滤维须透传（否则静默回全组织口径）：{text}"
        );
    }

    // ---- 身份自报：serverInfo 必须是本 crate 名（from_build_env 跨 crate 会自报 rmcp，真机验出）----

    #[test]
    fn get_info_reports_this_crate_not_rmcp() {
        let cfg = McpConfig {
            base_url: "http://127.0.0.1:1".to_string(),
            token: SecretString::from(TEST_TOKEN.to_string()),
        };
        let srv = AdminMcpServer::new(GatewayClient::new(cfg).expect("合法 base"));
        let info = srv.get_info();
        assert_eq!(info.server_info.name, "fflocore-admin-mcp");
        assert!(
            info.instructions.is_some(),
            "须带安全模型说明（预览后人审、先 whoami）"
        );
    }

    // ---- 配置装配：token 直给优先、_FILE 兜底、空白拒绝 ----

    #[test]
    fn resolve_token_direct_wins_over_file() {
        let t = resolve_token(
            Some("direct-tok".to_string()),
            Some("/no/such/file".to_string()),
        )
        .expect("直给优先，不该去读文件");
        assert_eq!(t.expose_secret(), "direct-tok");
    }

    #[test]
    fn resolve_token_file_fallback_trims_whitespace() {
        let dir = std::env::temp_dir();
        let path = dir.join("fflocore-admin-mcp-test-token");
        std::fs::write(&path, "  file-tok\n").expect("写临时 token 文件");
        let t = resolve_token(None, Some(path.to_string_lossy().to_string()))
            .expect("_FILE 兜底应生效");
        assert_eq!(t.expose_secret(), "file-tok");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn resolve_token_missing_and_blank_fail_fast() {
        assert!(matches!(
            resolve_token(None, None),
            Err(ConfigError::MissingToken)
        ));
        assert!(matches!(
            resolve_token(Some("   ".to_string()), None),
            Err(ConfigError::EmptyToken)
        ));
    }
}
