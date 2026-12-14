//! `fflocore-types` —— 跨 crate 共享 newtype + 错误基座。
//!
//! 叶子 crate：**不依赖任何 `fflocore-*`**，杜绝循环依赖（见 docs/tech-doc.md §1.2）。
//! 这些标识 newtype 都会跨 serde 边界（请求 / 配置 / 审计 / IR），故统一派生 `Serialize`/`Deserialize`；
//! tuple newtype 透明序列化为裸串（如 `ProviderId("openai") ⇄ "openai"`）。

use std::fmt;

use serde::{Deserialize, Serialize};

/// 全链路追踪 ID：由 L0 入口注入，贯穿 ingress → ir → kernel → audit。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TraceId(pub String);

/// 模型名。
///
/// ⚠️ 保留**原始大小写与子串**——P1.4 reasoning 跨轮回传策略表的 keep/strip 判定依赖原始 model name
/// （DeepSeek thinking 用 `-max/-none` 后缀；doubao thinking 名字内含 `thinking` 子串），见 task-list P1.4。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ModelName(pub String);

/// Provider 标识。
///
/// 决定 reasoning 跨轮回传策略（system-design §2.4 `resolve_strip(provider, model)`）、路由与凭证选择。
/// IR 的 `IrReasoningNode.origin_provider` 用它标记「这段 reasoning 来自哪个 provider」。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProviderId(pub String);

/// 租户根标识：P2 多租户行级隔离以 `org_id` 为根强制下钻（越权防线）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OrgId(pub String);

/// 部门层标识（Team）：租户层级 `Org──<Team` 的中间执行点（预算 / 配额 / 限流挂载点）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TeamId(pub String);

/// 岗位层标识（Project）：租户层级 `Team──<Project` 的中间执行点。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProjectId(pub String);

/// VirtualKey（治理枢纽）的**行标识**——非 key 明文、非 `key_hash`，仅定位治理对象行。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct VirtualKeyId(pub String);

impl fmt::Display for TraceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Display for ModelName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Display for OrgId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Display for TeamId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Display for ProjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Display for VirtualKeyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

// `From<String>`：持久化层（fflocore-tenancy 的 sqlx `#[sqlx(try_from = "String")]`）从 TEXT 列解码后
// 收敛回 newtype；标准库据此免费提供 `TryFrom<String>`（`Error = Infallible`），故 types crate 保持零 sqlx 依赖。
impl From<String> for OrgId {
    fn from(s: String) -> Self {
        OrgId(s)
    }
}

impl OrgId {
    /// 取内层 org slug 字符串引用（凭证后端拼 Vault 路径 / 日志归因用）。
    /// 返回 `&str`（借用 `self`），非 `&'static str`。
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for TeamId {
    fn from(s: String) -> Self {
        TeamId(s)
    }
}

impl From<String> for ProjectId {
    fn from(s: String) -> Self {
        ProjectId(s)
    }
}

impl From<String> for VirtualKeyId {
    fn from(s: String) -> Self {
        VirtualKeyId(s)
    }
}

/// 鉴权制式（三协议家族）——跨 crate 共享。
///
/// L0 ingress 据此**解析入站** VirtualKey 头（OpenAI `Bearer` / Anthropic `x-api-key` /
/// Gemini `x-goog-api-key`，见 docs/tech-doc.md §P1.5）；discovery 探测器据此决定对上游探测时
/// **注入**哪种鉴权头。上提自 `fflocore-gateway::ingress`（原私有），消除两处重复。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthScheme {
    /// OpenAI `Authorization: Bearer <key>`（含多数 OpenAI 兼容 / 国产端点）。
    Bearer,
    /// Anthropic `x-api-key: <key>`。
    ApiKey,
    /// Gemini `x-goog-api-key: <key>`。
    GoogApiKey,
}

impl AuthScheme {
    /// 制式标签（L5 归因 tag 值 / 调试；**非** HTTP 头名拼装——后者由消费侧按制式构造）。
    pub fn as_str(&self) -> &'static str {
        match self {
            AuthScheme::Bearer => "bearer",
            AuthScheme::ApiKey => "x-api-key",
            AuthScheme::GoogApiKey => "x-goog-api-key",
        }
    }
}

/// 共享错误基座：各层用 `thiserror` 定义本层错误，跨层用 `From` 收敛到此处（见 tech-doc §4.4）。
#[derive(Debug, thiserror::Error)]
pub enum FFLOCoreError {
    #[error("配置错误: {0}")]
    Config(String),
    #[error("内核错误: {0}")]
    Kernel(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn org_id_as_str_returns_inner() {
        let o = OrgId::from("acme".to_string());
        assert_eq!(o.as_str(), "acme");
    }
}
