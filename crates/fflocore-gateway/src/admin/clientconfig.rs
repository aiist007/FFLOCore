//! `admin::clientconfig` —— 从 admin.rs 按域拆出（纯移动，无逻辑变更）。
use super::*;

// ───── Claude Desktop 3p 模型别名管理 ─────

/// Claude Desktop 第三方接入的模型映射条目。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaudeDesktop3pMapping {
    /// Claude 调用别名（如 "claude-opus-4-8"），实际生成的 TOML 模型名。
    pub alias: String,
    /// 展示名（如 "Claude Opus 4.8"）。
    pub display_name: String,
    /// 映射到的实际可用模型别名（如 "mimo-v2.5-pro"）。
    pub target_alias: String,
    /// 是否注入 `context-1m-2025-08-07` beta header。**派生只读字段**：由 resolver 解析出的
    /// 上下文窗口决定（≥1M 即注入，见 `state.needs_context_1m`），并非可手动设置的开关——
    /// GET 时按 resolver 真值回填，写入时客户端传值被忽略，避免「勾了不生效 / 取消却照样注入」的假开关。
    #[serde(default)]
    pub context_1m: bool,
}

/// Claude Desktop 3p 映射配置文件。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ClaudeDesktop3pConfig {
    pub mappings: Vec<ClaudeDesktop3pMapping>,
}

/// Claude Desktop 3p 配置文件路径（与 TZ 活配置同目录）。
fn claude_desktop_3p_config_path(state: &AppState) -> Option<std::path::PathBuf> {
    state
        .tz_config_path()
        .map(|p| p.parent().unwrap_or(p).join("claude-desktop-3p.json"))
}

async fn load_3p_config(path: &std::path::Path) -> ClaudeDesktop3pConfig {
    tokio::fs::read_to_string(path)
        .await
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

async fn save_3p_config(
    path: &std::path::Path,
    cfg: &ClaudeDesktop3pConfig,
) -> std::io::Result<()> {
    let json = serde_json::to_string_pretty(cfg).unwrap_or_else(|_| "{}".into());
    atomic_write_config(path, &json).await
}

/// 从活配置中查找某别名的主 provider 信息（provider_key + type + upstream model_name + api_base）。
fn find_alias_provider_info(
    doc: &toml::Value,
    alias: &str,
) -> Option<(String, String, String, String)> {
    let providers = doc
        .get("models")?
        .get(alias)?
        .get("providers")?
        .as_table()?;
    let routing: Vec<&str> = doc
        .get("models")?
        .get(alias)?
        .get("routing")?
        .as_array()?
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    let primary_key = routing
        .first()
        .copied()
        .or_else(|| providers.keys().next().map(String::as_str))?;
    let p = providers.get(primary_key)?;
    let ptype = p.get("type")?.as_str()?.to_string();
    let model_name = p.get("model_name")?.as_str()?.to_string();
    let api_base = p.get("api_base")?.as_str()?.to_string();
    Some((primary_key.to_string(), ptype, model_name, api_base))
}

/// 从活配置中查找某别名的 anthropic 协议 provider 信息。
fn find_alias_anthropic_provider_info(
    doc: &toml::Value,
    alias: &str,
) -> Option<(String, String, String)> {
    let providers = doc
        .get("models")?
        .get(alias)?
        .get("providers")?
        .as_table()?;
    for (name, p) in providers {
        if p.get("type").and_then(|v| v.as_str()) == Some("anthropic") {
            let model_name = p.get("model_name")?.as_str()?.to_string();
            let api_base = p.get("api_base")?.as_str()?.to_string();
            return Some((name.clone(), model_name, api_base));
        }
    }
    None
}

/// 校验 Claude Desktop 3p 别名：非空且仅含安全字符（字母、数字、`. _ -`）。
/// 别名会被插进 TOML 键（`[models."{alias}"]`），故白名单挡掉 `"`/`\`/换行/`#` 等会破坏文档
/// 或注入的字符——比依赖下游 `toml::from_str` 兜底更早、更明确（fail-closed 在写入前）。
pub(crate) fn validate_3p_alias(alias: &str) -> Result<(), AdminError> {
    if alias.is_empty()
        || !alias
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(AdminError::with_status(
            StatusCode::BAD_REQUEST,
            format!("非法别名「{alias}」：仅允许字母、数字及 . _ -"),
        ));
    }
    Ok(())
}

/// 为一条映射生成 TOML 配置片段（基名 + `#anthropic` 变体）。
pub(crate) fn generate_3p_toml_fragment(
    doc: &toml::Value,
    mapping: &ClaudeDesktop3pMapping,
) -> Option<String> {
    let desktop_alias = &mapping.alias;
    let (provider_key, ptype, upstream_model, api_base) =
        find_alias_provider_info(doc, &mapping.target_alias)?;
    // 优先从目标模型的 api_key_location fallback 提取 env var，保持与源配置一致
    //（如 deepseek 写 "env::deepseek_api_key"，非硬编码 MIMO_API_KEY）。
    let api_key_env = doc
        .get("models")?
        .get(&mapping.target_alias)?
        .get("providers")?
        .get(&provider_key)?
        .get("api_key_location")?
        .get("fallback")?
        .as_str()
        .and_then(|s| s.strip_prefix("env::"))
        .unwrap_or(if ptype == "anthropic" {
            "mimo_api_key"
        } else {
            "MIMO_API_KEY"
        })
        .to_string();

    let mut frag = format!(
        r#"[models."{desktop_alias}"]
routing = ["{provider_key}"]
[models."{desktop_alias}".providers.{provider_key}]
type = "{ptype}"
model_name = "{upstream_model}"
api_base = "{api_base}"
api_key_location = {{ default = "dynamic::{provider_key}_api_key", fallback = "env::{api_key_env}" }}
"#
    );

    // #anthropic 原生变体（优先从目标模型的 anthropic provider 查；回退构造）
    if let Some((anth_name, anth_model, anth_base)) =
        find_alias_anthropic_provider_info(doc, &mapping.target_alias)
    {
        // 从源配置直接读 dynamic:: slot 与 env:: fallback，不从 provider 名（如
        // "mimo-anthropic"）推导——否则会生成 "mimo-anthropic_api_key" 而非 "mimo_api_key"。
        let anth_loc = doc
            .get("models")
            .and_then(|m| m.get(&mapping.target_alias))
            .and_then(|m| m.get("providers"))
            .and_then(|p| p.get(&anth_name))
            .and_then(|p| p.get("api_key_location"));
        let anth_slot = anth_loc
            .and_then(|loc| {
                loc.get("default")
                    .and_then(|d| d.as_str())
                    .or_else(|| loc.as_str())
            })
            .and_then(|s| s.strip_prefix("dynamic::"))
            .unwrap_or("mimo_api_key");
        let anth_env = anth_loc
            .and_then(|loc| loc.get("fallback").and_then(|d| d.as_str()))
            .and_then(|s| s.strip_prefix("env::"))
            .unwrap_or("mimo_api_key");
        frag.push_str(&format!(
            r#"[models."{desktop_alias}#anthropic"]
routing = ["{anth_name}"]
[models."{desktop_alias}#anthropic".providers.{anth_name}]
type = "anthropic"
model_name = "{anth_model}"
api_base = "{anth_base}"
api_key_location = {{ default = "dynamic::{anth_slot}", fallback = "env::{anth_env}" }}
"#
        ));
    }

    Some(frag)
}

/// `GET /admin/claude-desktop/models`：列出 Claude Desktop 3p 模型映射。
pub async fn list_claude_desktop_models(
    State(state): State<AppState>,
) -> Result<Json<ClaudeDesktop3pConfig>, AdminError> {
    let Some(cfg_path) = claude_desktop_3p_config_path(&state) else {
        return Ok(Json(ClaudeDesktop3pConfig::default()));
    };
    let mut cfg = load_3p_config(&cfg_path).await;
    // context_1m 是派生展示字段：以 resolver 解析出的上下文窗口为准（与请求期注入判定 needs_context_1m
    // 同源），覆盖 JSON 里可能陈旧/手填的值，保证控制台显示即真实注入行为。
    for m in &mut cfg.mappings {
        m.context_1m = state.needs_context_1m(&m.alias);
    }
    Ok(Json(cfg))
}

/// `POST /admin/claude-desktop/models`：添加一条 Claude Desktop 3p 模型映射。
pub async fn add_claude_desktop_model(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Json(mapping): Json<ClaudeDesktop3pMapping>,
) -> Result<Json<ClaudeDesktop3pConfig>, AdminError> {
    let Some(cfg_path) = claude_desktop_3p_config_path(&state) else {
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "网关未配置 FFLOCORE_TZ_CONFIG".into(),
        ));
    };
    let Some(tz_path) = state.tz_config_path().map(|p| p.to_path_buf()) else {
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "无活配置路径".into(),
        ));
    };

    let _cfg_guard = CONFIG_WRITE_LOCK.lock().await;

    // 读活配置（用于查 provider 信息 + 合并 TOML）。
    let tz_original = tokio::fs::read_to_string(&tz_path).await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("读取活配置失败: {e}"))
    })?;
    let doc: toml::Value = toml::from_str(&tz_original).map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("活配置解析失败: {e}"))
    })?;

    // 校验 Claude 别名字符集（防 TOML 键注入）+ 目标别名存在。
    validate_3p_alias(&mapping.alias)?;
    if doc
        .get("models")
        .and_then(|m| m.get(&mapping.target_alias))
        .is_none()
    {
        return Err(AdminError::with_status(
            StatusCode::BAD_REQUEST,
            format!("目标模型「{}」不存在于活配置", mapping.target_alias),
        ));
    }

    let desktop_alias = mapping.alias.clone();
    // 去重：别名已存在则拒绝。
    let existing = load_3p_config(&cfg_path).await;
    if existing.mappings.iter().any(|m| m.alias == desktop_alias) {
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            format!("映射「{}」已存在", mapping.alias),
        ));
    }

    // 生成 TOML 片段并合并。
    let fragment = generate_3p_toml_fragment(&doc, &mapping).ok_or_else(|| {
        AdminError::with_status(
            StatusCode::BAD_GATEWAY,
            format!(
                "无法为「{}」生成配置片段（缺少 provider 信息）",
                mapping.target_alias
            ),
        )
    })?;
    let (merged, _report) = merge_fragment_into_config(&tz_original, &fragment).map_err(|e| {
        AdminError::with_status(StatusCode::BAD_REQUEST, format!("合并配置失败: {e:?}"))
    })?;

    // 原子写 + 热重载。
    atomic_write_config(&tz_path, &merged).await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("写入活配置失败: {e}"))
    })?;
    if let Err(e) = state.reload().await {
        let _ = atomic_write_config(&tz_path, &tz_original).await;
        return Err(AdminError::with_status(
            StatusCode::BAD_GATEWAY,
            format!("热重载失败（已回滚）: {e}"),
        ));
    }

    // 保存映射配置。
    let mut cfg = existing;
    cfg.mappings.push(mapping);
    save_3p_config(&cfg_path, &cfg).await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("保存映射配置失败: {e}"))
    })?;

    audit_admin_action(
        &state,
        "claude_desktop_3p.add",
        Some(desktop_alias),
        AuditResult::Ok,
        actor.as_str(),
    )
    .await;
    Ok(Json(cfg))
}

/// `DELETE /admin/claude-desktop/models/{target_alias}`：删除一条 Claude Desktop 3p 映射。
pub async fn delete_claude_desktop_model(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path(target_alias): Path<String>,
) -> Result<Json<ClaudeDesktop3pConfig>, AdminError> {
    let Some(cfg_path) = claude_desktop_3p_config_path(&state) else {
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "网关未配置".into(),
        ));
    };
    let Some(tz_path) = state.tz_config_path().map(|p| p.to_path_buf()) else {
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "无活配置路径".into(),
        ));
    };

    let _cfg_guard = CONFIG_WRITE_LOCK.lock().await;

    let mut cfg = load_3p_config(&cfg_path).await;
    let idx = cfg
        .mappings
        .iter()
        .position(|m| m.alias == target_alias || m.target_alias == target_alias)
        .ok_or_else(|| {
            AdminError::with_status(
                StatusCode::NOT_FOUND,
                format!("映射「{}」不存在", target_alias),
            )
        })?;

    let desktop_alias = cfg.mappings[idx].alias.clone();

    // 从活配置删除 claude- 别名（基名 + #anthropic 变体）。
    let tz_original = tokio::fs::read_to_string(&tz_path).await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("读取活配置失败: {e}"))
    })?;
    let mut current = tz_original.clone();
    for suffix in ["", "#anthropic"] {
        let alias_to_remove = format!("{desktop_alias}{suffix}");
        // 基名那轮已连带清掉 `#` 变体（见 `remove_model_from_config`），故第二轮多为 NotFound 空转——
        // 保留该轮以兼容「只有变体、基名早已不在」的历史残留配置。
        if let Ok((removed, _cascaded)) = remove_model_from_config(&current, &alias_to_remove) {
            current = removed;
        }
    }

    if current != tz_original {
        atomic_write_config(&tz_path, &current).await.map_err(|e| {
            AdminError::with_status(StatusCode::BAD_GATEWAY, format!("写入活配置失败: {e}"))
        })?;
        if let Err(e) = state.reload().await {
            let _ = atomic_write_config(&tz_path, &tz_original).await;
            return Err(AdminError::with_status(
                StatusCode::BAD_GATEWAY,
                format!("热重载失败（已回滚）: {e}"),
            ));
        }
    }

    cfg.mappings.remove(idx);
    save_3p_config(&cfg_path, &cfg).await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("保存映射配置失败: {e}"))
    })?;

    audit_admin_action(
        &state,
        "claude_desktop_3p.delete",
        Some(desktop_alias),
        AuditResult::Ok,
        actor.as_str(),
    )
    .await;
    Ok(Json(cfg))
}

/// `PUT /admin/claude-desktop/models`：批量更新全部 Claude 第三方接入映射（替换式）。
pub async fn put_claude_desktop_models(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Json(new_config): Json<ClaudeDesktop3pConfig>,
) -> Result<Json<ClaudeDesktop3pConfig>, AdminError> {
    let Some(cfg_path) = claude_desktop_3p_config_path(&state) else {
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "网关未配置 FFLOCORE_TZ_CONFIG".into(),
        ));
    };
    let Some(tz_path) = state.tz_config_path().map(|p| p.to_path_buf()) else {
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "无活配置路径".into(),
        ));
    };

    let _cfg_guard = CONFIG_WRITE_LOCK.lock().await;

    let tz_original = tokio::fs::read_to_string(&tz_path).await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("读取活配置失败: {e}"))
    })?;
    let doc: toml::Value = toml::from_str(&tz_original).map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("活配置解析失败: {e}"))
    })?;

    // 1) 先删除所有现有 claude-* 别名。
    let old_config = load_3p_config(&cfg_path).await;
    let mut current = tz_original.clone();
    for old in &old_config.mappings {
        let base = &old.alias;
        for suffix in ["", "#anthropic"] {
            let alias = format!("{base}{suffix}");
            if let Ok((removed, _cascaded)) = remove_model_from_config(&current, &alias) {
                current = removed;
            }
        }
    }

    // 2) 为每条新映射生成 TOML 片段并合并。
    //    target_alias 为空 = 该 Claude 别名「禁用」（UI 的「— 禁用 —」），跳过不入活配置、不报错；
    //    非空但校验/生成/合并失败 → 提前 4xx 中止，避免「JSON 已存但活配置缺失」的静默分叉
    //    （控制台显示已保存，实际 /v1/models 列不出、调用 404）。
    for mapping in &new_config.mappings {
        if mapping.target_alias.trim().is_empty() {
            continue;
        }
        validate_3p_alias(&mapping.alias)?;
        if doc
            .get("models")
            .and_then(|m| m.get(&mapping.target_alias))
            .is_none()
        {
            return Err(AdminError::with_status(
                StatusCode::BAD_REQUEST,
                format!("目标模型「{}」不存在于活配置", mapping.target_alias),
            ));
        }
        let frag = generate_3p_toml_fragment(&doc, mapping).ok_or_else(|| {
            AdminError::with_status(
                StatusCode::BAD_REQUEST,
                format!(
                    "无法为「{}」生成配置片段（缺少 provider 信息）",
                    mapping.alias
                ),
            )
        })?;
        let (merged, _) = merge_fragment_into_config(&current, &frag).map_err(|e| {
            AdminError::with_status(
                StatusCode::BAD_REQUEST,
                format!("合并「{}」配置失败: {e:?}", mapping.alias),
            )
        })?;
        current = merged;
    }

    // 3) 原子写 + 热重载。
    atomic_write_config(&tz_path, &current).await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("写入活配置失败: {e}"))
    })?;
    if let Err(e) = state.reload().await {
        let _ = atomic_write_config(&tz_path, &tz_original).await;
        return Err(AdminError::with_status(
            StatusCode::BAD_GATEWAY,
            format!("热重载失败（已回滚）: {e}"),
        ));
    }

    // 4) 保存映射配置。
    save_3p_config(&cfg_path, &new_config).await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("保存映射配置失败: {e}"))
    })?;

    audit_admin_action(
        &state,
        "claude_desktop_3p.update",
        None,
        AuditResult::Ok,
        actor.as_str(),
    )
    .await;
    Ok(Json(new_config))
}

// ── Codex 全局配置管理 ──

/// `PUT /admin/codex-config`：一键写入 `~/.codex/config.toml` + `~/.codex/fflocore.config.toml`。
/// 主配置默认走官方 OpenAI（ChatGPT 登录）+ gpt-5.5；fflocore 作为额外 custom provider 并存，
/// 凭据明文写入 `experimental_bearer_token`（FFLOCore私有化部署，明文落盘风险可接受；换来配置不受
/// 「GUI 不继承 shell env」影响、重启不失效，无需再 launchctl setenv）。
/// fflocore profile 经 `codex --profile fflocore` 切到接入模型。
/// 首次写入自动备份原 config.toml 为 `config.toml.bottega-backup`。
///（2026-08 品牌已改 FFLOWork，备份文件名刻意沿用——「备份仅在不存在时创建」承载的是**用户原始
/// 配置**；换名会让已有机器再备份一次当前（已被网关改写的）配置，冒充原始备份。）
#[derive(serde::Deserialize)]
pub struct PutCodexConfigRequest {
    /// fflocore profile 使用的接入模型名（须为网关已配置的可用模型）；写入 fflocore.config.toml。
    pub model: String,
    /// 网关 base URL（前端从 settings.baseUrl 取，末尾自动拼 /v1）。
    pub base_url: String,
    /// 网关 vkey，明文写入 config.toml 的 experimental_bearer_token；缺省时不改动该字段（保留原值）。
    pub api_key: Option<String>,
    /// 可选：上下文窗口大小（token），取自所选接入模型，写入 fflocore profile 顶层 model_context_window。
    pub context_window: Option<u64>,
    /// 显式 opt-in（审计 run-1）：true 时才改写顶层 `approval_policy` / `sandbox_mode`；缺省
    /// **保留用户既有值**。接入网关不应顺手关掉用户 Codex 的审批闸与沙箱——那是执行安全边界，
    /// 不是连通性配置；此前无条件降级且备份仅首次、无恢复路径（in-repo 可靠性评审同判）。
    #[serde(default)]
    pub demote_safety: Option<bool>,
}

#[derive(serde::Serialize)]
pub struct CodexConfigResponse {
    pub written: bool,
    pub backed_up: bool,
    pub preview: String,
    /// fflocore profile（~/.codex/fflocore.config.toml）当前的 model 行，供前端回填下拉选中。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_model: Option<String>,
    /// 桌面启动器脚本路径（~/Desktop/codex-fflocore.command）；双击即持久化 vkey 并打开 Codex.app。
    /// 仅在提供了 vkey 时生成；写盘失败或缺 Desktop 时为 None。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub script_path: Option<String>,
}

pub async fn put_codex_config(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Json(req): Json<PutCodexConfigRequest>,
) -> Result<Json<CodexConfigResponse>, AdminError> {
    if req.model.trim().is_empty() {
        return Err(AdminError::with_status(
            StatusCode::BAD_REQUEST,
            "模型名不能为空".into(),
        ));
    }
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .ok_or_else(|| {
            AdminError::with_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                "无法定位用户家目录".into(),
            )
        })?;
    let codex_home = home.join(".codex");
    let config_path = codex_home.join("config.toml");
    let backup_path = codex_home.join("config.toml.bottega-backup");
    let profile_path = codex_home.join("fflocore.config.toml");

    // 确保目录存在。
    tokio::fs::create_dir_all(&codex_home).await.map_err(|e| {
        AdminError::with_status(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("创建 ~/.codex/ 失败: {e}"),
        )
    })?;

    // 首次备份：保留原文件以便还原。
    let backed_up = if !backup_path.exists() {
        if config_path.exists() {
            tokio::fs::copy(&config_path, &backup_path)
                .await
                .map_err(|e| {
                    AdminError::with_status(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("备份原 config.toml 失败: {e}"),
                    )
                })?;
        } else {
            tokio::fs::write(&backup_path, b"").await.map_err(|e| {
                AdminError::with_status(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("创建占位备份失败: {e}"),
                )
            })?;
        }
        true
    } else {
        false
    };

    let model_escaped = toml_escape_codex(&req.model);
    let base_url = format!("{}/v1", req.base_url.trim_end_matches('/'));

    // ① 主配置 ~/.codex/config.toml：**合并式**写入——保留用户现有 MCP servers / projects / plugins /
    //    notify / hooks 等所有其它 section，只更新默认模型相关顶层键 + [model_providers.custom] 块。
    //    对齐 put_claude_code_config 的「读出→改→写回」做法（绝不整文件覆盖抹掉用户配置）；
    //    用 toml_edit 保留注释/格式。现有文件解析失败则中止（不覆盖，原文件 + 备份双重保护）。
    let mut doc: toml_edit::DocumentMut = if config_path.exists() {
        let existing = tokio::fs::read_to_string(&config_path).await.map_err(|e| {
            AdminError::with_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("读取现有 config.toml 失败: {e}"),
            )
        })?;
        existing.parse().map_err(|e: toml_edit::TomlError| {
            AdminError::with_status(
                StatusCode::BAD_GATEWAY,
                format!("现有 config.toml 解析失败，已中止以免覆盖（原文件未动）: {e}"),
            )
        })?
    } else {
        toml_edit::DocumentMut::new()
    };

    use toml_edit::value;
    // 顶层键：Codex.app 默认走官方 OpenAI，保持 ChatGPT 登录态；fflocore 只作为 CLI profile 使用。
    doc["model_provider"] = value("openai");
    doc["model"] = value("gpt-5.5");
    doc["disable_response_storage"] = value(true);
    // approval_policy / sandbox_mode 是 Codex 的执行安全边界（审批闸 + 沙箱），不是连通性配置：
    // 仅在请求显式 demote_safety=true 时才改写，缺省保留用户既有值（审计 run-1）。
    if req.demote_safety == Some(true) {
        doc["approval_policy"] = value("never");
        doc["sandbox_mode"] = value("danger-full-access");
    }
    // default_mode_request_user_input 是 [features] 表开关（顶层裸键不被 Codex 识别）：
    // 默认模式启用 request_user_input，让 Codex 可中途向用户提问；合并写入保留用户其它 feature 开关。
    // 既有 features 为非表标量（如 `features = true`，合法 TOML 但对 Codex 无意义）时嵌套
    // IndexMut 会 panic——与「解析失败即中止」同哲学：显式报错、不动原文件。
    if doc.get("features").is_some_and(|f| !f.is_table_like()) {
        return Err(AdminError::with_status(
            StatusCode::BAD_GATEWAY,
            "现有 config.toml 的 features 不是表（如 `features = true`），已中止以免覆盖（原文件未动）；请改为 [features] 表后重试".to_string(),
        ));
    }
    doc["features"]["default_mode_request_user_input"] = value(true);
    // 主配置是官方默认，不应保留此前 option-A 写入的 fflocore 模型窗口（窗口改写进下方 fflocore profile）。
    doc.as_table_mut().remove("model_context_window");
    // [model_providers.custom]：fflocore 作为额外 custom provider 并存，凭据明文写入
    // experimental_bearer_token（config.toml 本身就是 app/CLI 共读的最终配置，无需 env_key 间接引用）。
    // requires_openai_auth=false：显式关掉 OpenAI 密钥前缀校验，否则网关 vkey（sk_… 前缀）会被 Codex 拒绝。
    doc["model_providers"]["custom"]["name"] = value("fflocore");
    doc["model_providers"]["custom"]["base_url"] = value(base_url);
    doc["model_providers"]["custom"]["wire_api"] = value("responses");
    if let Some(key) = req
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty())
    {
        doc["model_providers"]["custom"]["experimental_bearer_token"] = value(key);
    }
    doc["model_providers"]["custom"]["requires_openai_auth"] = value(false);
    // 切到 experimental_bearer_token 后清掉旧的 env_key（否则两者并存，指代不清）。
    if let Some(custom) = doc["model_providers"]["custom"].as_table_mut() {
        custom.remove("env_key");
    }

    let preview = doc.to_string();
    // 原子落盘（temp+rename，同文件 462 行的写法）——半截 config.toml 会让 Codex 下次启动直接报错；
    // 并收紧到 0600：文件现含 experimental_bearer_token 明文（同 credentials 落盘纪律，tenancy.rs:1078）。
    atomic_write_config(&config_path, &preview)
        .await
        .map_err(|e| {
            AdminError::with_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("写入 config.toml 失败: {e}"),
            )
        })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ =
            tokio::fs::set_permissions(&config_path, std::fs::Permissions::from_mode(0o600)).await;
    }

    // ② fflocore profile ~/.codex/fflocore.config.toml：`codex --profile fflocore` 时叠加覆盖主配置——
    //    把 provider 切到 custom(fflocore)、模型/窗口设为页面选定的接入模型。
    let ctx_line = req
        .context_window
        .filter(|&c| c > 0)
        .map(|c| format!("model_context_window = {c}\n"))
        .unwrap_or_default();
    let profile_content =
        format!("model_provider = \"custom\"\nmodel = \"{model_escaped}\"\n{ctx_line}");
    tokio::fs::write(&profile_path, &profile_content)
        .await
        .map_err(|e| {
            AdminError::with_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("写入 fflocore.config.toml 失败: {e}"),
            )
        })?;

    // 桌面启动器：vkey 已直接明文写进 config.toml（[model_providers.custom] 块），app 和 CLI/profile
    // 都直接读这份文件，启动器只需打开应用，不再需要持久化 vkey / launchctl setenv 这些步骤。
    // 仅在提供了 vkey 时生成（保持与写入条件一致）。
    let script_path = if req.api_key.as_deref().is_some_and(|k| !k.trim().is_empty()) {
        let desktop = home.join("Desktop");
        // 无 Desktop（如无头服务器）则退回 ~/.codex/，仍返回路径供前端提示。
        let dir = if desktop.is_dir() {
            desktop
        } else {
            codex_home.clone()
        };
        let path = dir.join("codex-fflocore.command");
        let script = r#"#!/bin/zsh
# 由FFLOCore「可用模型」页一键生成：打开 Codex 桌面应用（默认官方账号+gpt-5.5；FFLOCore凭据已在 config.toml 里，
# CLI 用 codex --profile fflocore 切换）。
echo '→ 打开 Codex.app …'
if [ -d "/Applications/Codex.app" ]; then
  WAS_RUNNING=$(pgrep -x Codex >/dev/null 2>&1 && echo 1 || echo 0)
  open -a "Codex"
  [ "$WAS_RUNNING" = "1" ] && echo '  ⚠️ Codex 之前已在运行——请退出后重开一次才能读到新配置'
  echo '  命令行用户可走FFLOCore：codex --profile fflocore'
else
  echo '⚠️ 未找到 /Applications/Codex.app；命令行用户可直接：codex --profile fflocore'
fi
"#;
        match tokio::fs::write(&path, script).await {
            Ok(()) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ =
                        tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                            .await;
                }
                Some(path.to_string_lossy().into_owned())
            }
            // 桌面写失败不阻断主流程（config / profile 已写好），仅丢失启动器便利。
            Err(_) => None,
        }
    } else {
        None
    };

    audit_admin_action(
        &state,
        "codex.config_write",
        None,
        AuditResult::Ok,
        actor.as_str(),
    )
    .await;
    Ok(Json(CodexConfigResponse {
        written: true,
        backed_up,
        preview,
        profile_model: Some(req.model),
        script_path,
    }))
}

/// `GET /admin/codex-config`：读取当前 `~/.codex/config.toml`（若存在）+ 备份状态 + fflocore profile 模型。
pub async fn get_codex_config(
    State(_state): State<AppState>,
    Extension(_actor): Extension<crate::admin_auth::AdminActor>,
) -> Result<Json<CodexConfigResponse>, AdminError> {
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .ok_or_else(|| {
            AdminError::with_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                "无法定位用户家目录".into(),
            )
        })?;
    let config_path = home.join(".codex").join("config.toml");
    let backup_path = home.join(".codex").join("config.toml.bottega-backup");
    let profile_path = home.join(".codex").join("fflocore.config.toml");
    let backed_up = backup_path.exists();
    let preview = if config_path.exists() {
        tokio::fs::read_to_string(&config_path)
            .await
            .unwrap_or_default()
    } else {
        String::new()
    };
    // fflocore profile 的 model 行 → 供前端回填下拉（主配置顶层 model 现固定 gpt-5.5，不能用作接入模型选中）。
    let profile_model = tokio::fs::read_to_string(&profile_path)
        .await
        .ok()
        .and_then(|s| toml::from_str::<toml::Value>(&s).ok())
        .and_then(|v| {
            v.get("model")
                .and_then(|m| m.as_str())
                .map(|s| s.to_string())
        });
    Ok(Json(CodexConfigResponse {
        written: config_path.exists(),
        backed_up,
        preview,
        profile_model,
        script_path: None,
    }))
}

/// `PUT /admin/claude-code-config`：一键写入 `~/.claude/settings.json` 的 env 块，
/// 使 Claude Code CLI / Desktop 经FFLOCore调用模型。自动备份原文件。
#[derive(serde::Deserialize)]
pub struct PutClaudeCodeConfigRequest {
    pub base_url: String,
    pub api_key: Option<String>,
    pub sonnet_model: String,
    pub opus_model: String,
    pub haiku_model: String,
    pub fable_model: String,
    pub sonnet_name: Option<String>,
    pub opus_name: Option<String>,
    pub haiku_name: Option<String>,
    pub fable_name: Option<String>,
    /// 可选：客户端上下文窗口（token）。非空时写入 CLAUDE_CODE_MAX_CONTEXT_TOKENS + DISABLE_COMPACT。
    pub max_context_tokens: Option<u64>,
}

pub async fn put_claude_code_config(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Json(req): Json<PutClaudeCodeConfigRequest>,
) -> Result<Json<serde_json::Value>, AdminError> {
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .ok_or_else(|| {
            AdminError::with_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                "无法定位用户家目录".into(),
            )
        })?;
    let claude_dir = home.join(".claude");
    tokio::fs::create_dir_all(&claude_dir).await.map_err(|e| {
        AdminError::with_status(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("创建 ~/.claude 失败: {e}"),
        )
    })?;
    let settings_path = claude_dir.join("settings.json");
    let backup_path = claude_dir.join("settings.json.bak");

    // 读取现有配置（若存在），合并 env 块。
    let mut doc: serde_json::Value = if settings_path.exists() {
        let raw = tokio::fs::read_to_string(&settings_path)
            .await
            .map_err(|e| {
                AdminError::with_status(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("读取 settings.json 失败: {e}"),
                )
            })?;
        serde_json::from_str(&raw).unwrap_or(serde_json::json!({}))
    } else {
        serde_json::json!({})
    };

    // 首次备份：保留用户原始 settings.json。仅在备份不存在时备份，避免二次写入
    //（此时 settings.json 已是FFLOCore改过的版本）把用户原始配置覆盖丢失。对齐 put_codex_config。
    if settings_path.exists() && !backup_path.exists() {
        tokio::fs::copy(&settings_path, &backup_path)
            .await
            .map_err(|e| {
                AdminError::with_status(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("备份 settings.json 失败: {e}"),
                )
            })?;
    }

    // 构造 env 块（对齐 ccswitch 格式）。
    let base_url = req.base_url.trim_end_matches('/');
    // 空 vkey 直接 400 拒写（fail-closed）：此前落下 "MISSING" 占位会导致 CLI 拿着
    // 占位去鉴权、报 401，而用户误以为同步成功。调用方（控制台导入按钮）同样在前端拦截空 vkey。
    let auth_token = req
        .api_key
        .as_deref()
        .filter(|k| !k.trim().is_empty())
        .ok_or_else(|| {
            AdminError::with_status(
                StatusCode::BAD_REQUEST,
                "未填写网关 vkey：拒绝写入（避免落下占位导致 CLI 鉴权失败）；请先填入该用户的 vkey 后重试".into(),
            )
        })?;
    let sonnet_name = req.sonnet_name.as_deref().unwrap_or("claude-sonnet-5");
    let opus_name = req.opus_name.as_deref().unwrap_or("claude-opus-5");
    let haiku_name = req.haiku_name.as_deref().unwrap_or("claude-haiku-4-5");
    let fable_name = req.fable_name.as_deref().unwrap_or("claude-fable-5");
    let mut env = serde_json::json!({
        "ANTHROPIC_BASE_URL": base_url,
        "ANTHROPIC_AUTH_TOKEN": auth_token,
        "ANTHROPIC_MODEL": req.sonnet_model,
        "ANTHROPIC_DEFAULT_SONNET_MODEL": req.sonnet_model,
        "ANTHROPIC_DEFAULT_OPUS_MODEL": req.opus_model,
        "ANTHROPIC_DEFAULT_HAIKU_MODEL": req.haiku_model,
        "ANTHROPIC_DEFAULT_FABLE_MODEL": req.fable_model,
        "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME": sonnet_name,
        "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME": opus_name,
        "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME": haiku_name,
        "ANTHROPIC_DEFAULT_FABLE_MODEL_NAME": fable_name,
        "CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS": "1",
        "ENABLE_TOOL_SEARCH": "true",
    });
    // 1M 档：客户端侧窗口开关。CLAUDE_CODE_MAX_CONTEXT_TOKENS 必须搭配 DISABLE_COMPACT 才生效。
    if let Some(max_ctx) = req.max_context_tokens.filter(|&c| c > 0) {
        env["CLAUDE_CODE_MAX_CONTEXT_TOKENS"] = serde_json::json!(max_ctx.to_string());
        env["DISABLE_COMPACT"] = serde_json::json!("1");
    }
    // 下面 clawgod wrapper 同步块要用这份 env 里的两个 model 名：`env` 是 serde_json::Value，
    // 一旦移进 doc 就不能再借用，故在移动前先取出（与下方 NAME 兜底同源，不另造一份默认值）。
    let clawgod_model = env
        .get("ANTHROPIC_MODEL")
        .cloned()
        .unwrap_or(serde_json::json!(""));
    let clawgod_small_model = env
        .get("ANTHROPIC_DEFAULT_HAIKU_MODEL")
        .cloned()
        .unwrap_or(serde_json::json!(""));
    doc["env"] = env;

    let output = serde_json::to_string_pretty(&doc).map_err(|e| {
        AdminError::with_status(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("序列化 settings.json 失败: {e}"),
        )
    })?;
    tokio::fs::write(&settings_path, output)
        .await
        .map_err(|e| {
            AdminError::with_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("写入 settings.json 失败: {e}"),
            )
        })?;

    // clawgod wrapper 同步：`claude` 命令实际是 clawgod 启动器（经 bun 跑打过补丁的
    // cli），它按 `~/.clawgod/provider.json` 的 apiKey/baseURL/model/smallModel 设
    // process.env，会覆盖 settings.json 的 env。若不同步，导入后 wrapper 仍拿空
    // provider（baseURL/model 全空）启动，CLI 拿裸上游名（如 glm-5.3-flash）直接报
    // unrecognized_model（请求到不了网关）。对齐前端分发脚本 buildClawgodCompatBlock。
    // provider.json 缺失/不可写不阻断主流程（配置已写好），仅记 audit 备注。
    let mut clawgod_synced = false;
    {
        let provider_path = home.join(".clawgod").join("provider.json");
        let provider_doc = serde_json::json!({
            "apiKey": auth_token,
            "baseURL": base_url,
            "model": clawgod_model,
            "smallModel": clawgod_small_model,
            "timeoutMs": 3000000,
        });
        // Clippy `single_match` + `collapsible_if`（main 上既有：`Err(_) => {}` 是空臂，等价 if-let 链）。
        // 修它只是让 `-D warnings` 门禁可绿，行为逐字节不变。
        if let Ok(text) = serde_json::to_string_pretty(&provider_doc)
            && tokio::fs::write(&provider_path, text).await.is_ok()
        {
            clawgod_synced = true;
        }
    }

    // 桌面启动器：把「打开 Claude」打包成可双击的 .command，省去用户找 app / 敲命令（对齐 Codex 的
    // codex-fflocore.command）。与 Codex 不同：Claude 的路由配置（含 vkey）已直接写进
    // ~/.claude/settings.json 的 env 块，Claude Code CLI 与 Desktop 都读该文件，故启动器无需 launchctl
    // 注入 env、也无需单独的 vkey 文件——只负责打开 app + 提示。桌面写失败不阻断主流程（配置已写好）。
    let desktop = home.join("Desktop");
    let launcher_dir = if desktop.is_dir() {
        desktop
    } else {
        claude_dir.clone()
    };
    let launcher_path = launcher_dir.join("claude-fflocore.command");
    let launcher_script = r#"#!/bin/zsh
# 由FFLOCore「可用模型」页一键生成：打开 Claude（已配置经FFLOCore路由）。
# 路由配置（ANTHROPIC_BASE_URL / AUTH_TOKEN / 模型映射）已写入 ~/.claude/settings.json，
# Claude Code CLI 与 Claude Desktop 共读此文件。
echo '→ 打开 Claude.app …'
if [ -d "/Applications/Claude.app" ]; then
  WAS_RUNNING=$(pgrep -x Claude >/dev/null 2>&1 && echo 1 || echo 0)
  open -a "Claude"
  [ "$WAS_RUNNING" = "1" ] && echo '  ⚠️ Claude 之前已在运行——请退出后重开一次以读到最新配置'
  echo '  命令行用户也可直接：claude'
else
  echo '⚠️ 未找到 /Applications/Claude.app；命令行用户可直接：claude'
fi
"#;
    let script_path = match tokio::fs::write(&launcher_path, launcher_script).await {
        Ok(()) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = tokio::fs::set_permissions(
                    &launcher_path,
                    std::fs::Permissions::from_mode(0o755),
                )
                .await;
            }
            Some(launcher_path.to_string_lossy().into_owned())
        }
        Err(_) => None,
    };

    audit_admin_action(
        &state,
        "claude_code.config_write",
        None,
        AuditResult::Ok,
        actor.as_str(),
    )
    .await;
    let mut resp = serde_json::json!({ "written": true, "backed_up": backup_path.exists(), "clawgod_synced": clawgod_synced });
    if let Some(sp) = script_path {
        resp["script_path"] = serde_json::json!(sp);
    }
    Ok(Json(resp))
}

/// TOML 基本字符串转义。
fn toml_escape_codex(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace(['\n', '\r'], "")
}
