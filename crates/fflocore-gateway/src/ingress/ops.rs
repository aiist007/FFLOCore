//! `ingress::ops` —— 模型发现、沙箱审计与 vkey 用量等运维端点。
//!
//! 这些端点与四协议推理管道无关，单独按域放置；实现保持从 handlers.rs 搬迁前的行为。

use super::*;

/// OpenAI 兼容 `GET /v1/models`：列出该 VirtualKey 可调用的模型，供 OpenAI 风格客户端（如 ccswitch）
/// 发现模型用。数据面四协议入口仅 POST 推理，OpenAI 客户端拉模型列表惯走此 GET 端点（此前缺失 → 404）。
///
/// 鉴权与推理入口同源——任一制式头取 VirtualKey（OpenAI `Bearer` / Anthropic `x-api-key` /
/// Gemini `x-goog-api-key`，一把 vkey 通吃四协议）：
/// - 配了租户库 → **fail-closed**：缺/无效 key → 401、停用 → 403、后端故障 → 503；
///   返回集按该 key 的 `allowed_models` 白名单过滤（白名单为空 = 放行全部活模型）。
/// - 未配租户库（passthrough / dev）→ 不鉴权，列全部活模型（与四协议入口 passthrough 同语义）。
///
/// 模型集取自活配置（`FFLOCORE_TZ_CONFIG` 的 `[models.*]` 别名，与 `/admin/live-models` 同源）；
/// 未配置 → 空列表。错误用 OpenAI 信封（`{"error":{message,type}}`），与本端点 OpenAI 语义一致。
pub async fn list_models(State(state): State<AppState>, headers: HeaderMap) -> Response {
    match list_models_inner(&state, &headers).await {
        Ok(envelope) => (StatusCode::OK, Json(envelope)).into_response(),
        Err(e) => e.into_response_for(Protocol::OpenAi),
    }
}

/// 列表的**数据侧**（不含 HTTP 包装）：`Err` 走调用方的逐协议错误信封。返回信封值而非 `Response`——
/// 单模型端点 [`get_model`] 复用同一份数据（见其文档）。
async fn list_models_inner(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<serde_json::Value, IngressError> {
    // 鉴权：与推理入口同源，但无单一 model → 仅校验 key 有效/未停用；白名单用于**过滤列表**而非逐 model 拒。
    let allowed: Option<Arc<Vec<String>>> = match state.tenant_resolver() {
        None => None, // passthrough（dev/骨架）：不鉴权、不过滤。
        Some(resolver) => {
            let raw = parse_any_credential(headers).ok_or(IngressError::Unauthorized)?;
            let ctx = resolver.resolve(&raw).await?; // AuthError → IngressError（401/403/503）
            Some(ctx.allowed_models)
        }
    };

    // 活模型别名 + 各别名能力元数据（解析活配置 TOML 的 [models.*]，与 /admin/live-models 同源）。未配置 → 空。
    let facts = ModelListFacts::from_live_config(state).await?;

    let models = filter_models(facts.aliases, allowed.as_deref().map(Vec::as_slice));
    let data: Vec<serde_json::Value> = models
        .iter()
        .map(|id| {
            openai_model_object(
                id,
                facts.caps.get(id).copied().unwrap_or_default(),
                facts.efforts.get(id).map(Vec::as_slice),
                facts.owners.get(id).map(String::as_str),
                facts.modalities.get(id),
            )
        })
        .collect();
    // 信封同时满足 OpenAI（object:"list" + data）与 Anthropic（data + has_more/first_id/last_id 分页）契约。
    // Codex 兼容：额外返回 `models` 字段（codex 0.142+ 期望 `{models:[…]}` 而非 `{data:[…]}`）。
    let first_id = models.first().map(String::as_str);
    let last_id = models.last().map(String::as_str);
    // 返回**信封值**而非 Response：单模型端点（[`get_model`]）要复用同一份数据挑一个元素——
    // 两处各拼一份「模型对象长什么样」必然随能力字段增长而漂移（见 `select_model` 的注释）。
    Ok(json!({
        "object": "list",
        "data": data,
        "models": data,
        "has_more": false,
        "first_id": first_id,
        "last_id": last_id,
    }))
}

/// OpenAI/Anthropic 兼容 `GET /v1/models/{id}`（免前缀 `/models/{id}` 同一 handler）：回**单个**模型对象。
///
/// 存在性与白名单共用列表那条路：元素形状与 `/v1/models` 里**逐字段相同**（不另拼装——两处各拼一份
/// 必然漂移）。取不到的两种成因（不存在 / 不在这把 vkey 的白名单内）一律 404 且**文案不区分**，
/// 见 [`IngressError::ModelNotFound`]。
pub async fn get_model(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    get_model_inner(&state, &headers, &id)
        .await
        .unwrap_or_else(|e| e.into_response_for(Protocol::OpenAi))
}

async fn get_model_inner(
    state: &AppState,
    headers: &HeaderMap,
    id: &str,
) -> Result<Response, IngressError> {
    let envelope = list_models_inner(state, headers).await?;
    match select_model(&envelope, id) {
        Some(obj) => Ok((StatusCode::OK, Json(obj)).into_response()),
        None => Err(IngressError::ModelNotFound(id.to_string())),
    }
}

/// 从 `/v1/models` 信封里挑出指定 id 的模型对象（纯函数，离线可断言）。
///
/// 为什么「先建整张列表再挑一个」而不是另写一条查表路径：模型发现是**冷路径**（客户端偶发探一次），
/// 而「活模型集合 + 白名单过滤 + 能力字段投影」的单一真源就在列表那条路上。为省 N 次对象构造去复制
/// 一份解析逻辑，换来两份会各自漂移的实现——不划算（N = 活模型数，量级几十）。
pub(crate) fn select_model(envelope: &serde_json::Value, id: &str) -> Option<serde_json::Value> {
    envelope
        .get("data")?
        .as_array()?
        .iter()
        .find(|m| m.get("id").and_then(|v| v.as_str()) == Some(id))
        .cloned()
}

/// `/v1/models` 一次列表所需的活配置派生视图：**同一次** TOML 解析产出全部投影，避免逐字段重复读盘/解析。
///
/// 五项**各自独立缺省**，客户端据此区分「解析不出」与「本来就是这家的」：`caps`/`efforts`/`modalities`
/// 需 capability resolver（passthrough → 空表）；`owners` 只看配置（无 resolver 也有值）；未配活配置 →
/// 全空（列表为空，与旧行为一致）。任一表缺项都只让**该字段不发**，不影响其余字段。
#[derive(Default)]
struct ModelListFacts {
    aliases: Vec<String>,
    caps: HashMap<String, crate::admin::ModelCaps>,
    efforts: HashMap<String, Vec<fflocore_discovery::EffortLevel>>,
    owners: HashMap<String, String>,
    modalities: HashMap<String, crate::admin::ModelModalities>,
}

impl ModelListFacts {
    async fn from_live_config(state: &AppState) -> Result<Self, IngressError> {
        let Some(path) = state.tz_config_path() else {
            return Ok(Self::default());
        };
        let raw = tokio::fs::read_to_string(path)
            .await
            .map_err(|_| IngressError::Internal("读取活配置失败"))?;
        let doc: toml::Value =
            toml::from_str(&raw).map_err(|_| IngressError::Internal("解析活配置失败"))?;
        let resolver = state.capability_resolver();
        Ok(Self {
            aliases: crate::admin::model_aliases(&doc).into_iter().collect(),
            caps: crate::admin::model_caps_by_alias(&doc, resolver.as_deref()),
            efforts: crate::admin::effort_levels_by_alias(&doc, resolver.as_deref()),
            owners: crate::admin::primary_providers_by_alias(&doc),
            modalities: crate::admin::modalities_by_alias(&doc, resolver.as_deref()),
        })
    }
}

/// Gemini 兼容 `GET /v1beta/models`：列出该 VirtualKey 可调用的模型，供 Gemini 风格客户端发现模型用。
/// 与 [`list_models`] 同源鉴权 + 白名单过滤（一把 vkey 通吃四协议），但返回 **Gemini ListModels 形状**
/// （`{models:[{name,displayName,inputTokenLimit,outputTokenLimit,supportedGenerationMethods}]}`）：上下文
/// 窗口经 Gemini 原生字段 `inputTokenLimit` 暴露、最大输出经 `outputTokenLimit`（解析到才补，缺则不补、
/// 客户端保留默认）。避免「FFLOCore仅有 OpenAI 形状 /v1/models 致 Gemini SDK 列模型失败」。错误用 Gemini 信封。
pub async fn gemini_list_models(State(state): State<AppState>, headers: HeaderMap) -> Response {
    gemini_list_models_inner(&state, &headers)
        .await
        .unwrap_or_else(|e| e.into_response_for(Protocol::Gemini))
}

async fn gemini_list_models_inner(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Response, IngressError> {
    // 鉴权：与 list_models 同源——任一制式头取 vkey；passthrough（未配租户库）不鉴权不过滤。
    let allowed: Option<Arc<Vec<String>>> = match state.tenant_resolver() {
        None => None,
        Some(resolver) => {
            let raw = parse_any_credential(headers).ok_or(IngressError::Unauthorized)?;
            let ctx = resolver.resolve(&raw).await?;
            Some(ctx.allowed_models)
        }
    };

    // 活模型别名 + 各别名能力（解析活配置 [models.*]，与 /v1/models、/admin/live-models 同源）。未配置 → 空。
    let (aliases, caps_by_alias): (Vec<String>, HashMap<String, crate::admin::ModelCaps>) =
        match state.tz_config_path() {
            None => (Vec::new(), HashMap::new()),
            Some(path) => {
                let raw = tokio::fs::read_to_string(path)
                    .await
                    .map_err(|_| IngressError::Internal("读取活配置失败"))?;
                let doc: toml::Value =
                    toml::from_str(&raw).map_err(|_| IngressError::Internal("解析活配置失败"))?;
                let aliases = crate::admin::model_aliases(&doc).into_iter().collect();
                let resolver = state.capability_resolver();
                let caps = crate::admin::model_caps_by_alias(&doc, resolver.as_deref());
                (aliases, caps)
            }
        };

    // Gemini 发现专属：剔除含 `/` 的别名（如 `deepseek-ai/deepseek-v4-flash`、`z-ai/glm-5.1`）。Gemini 资源名
    // 形如 `models/<id>`，而生成端点路由 `/v1beta/models/{model_action}` 只吃**单段**路径——含 `/` 的别名
    // 会被列成 `models/deepseek-ai/...` 却在 `:generateContent` 调用时 404（多出的 `/` 不匹配单段捕获）。故只
    // 列 Gemini 路径真正可调的别名（OpenAI/Anthropic `/v1/models` 不受影响：模型走 body，含 `/` 无碍）。
    let models: Vec<String> = filter_models(aliases, allowed.as_deref().map(Vec::as_slice))
        .into_iter()
        .filter(|id| !id.contains('/'))
        .collect();
    let data: Vec<serde_json::Value> = models
        .iter()
        .map(|id| gemini_model_object(id, caps_by_alias.get(id).copied().unwrap_or_default()))
        .collect();
    Ok((StatusCode::OK, Json(json!({ "models": data }))).into_response())
}

/// 构造 `GET /v1/models` 单模型对象：OpenAI（id/object/created/owned_by）与 Anthropic（type/id/
/// display_name/created_at）字段的**超集** + 非破坏性能力扩展（各自解析到才补）。两 SDK 各取
/// 所需、忽略未知字段 → 一个端点同时服务两类客户端的模型发现。
///
/// 能力扩展六项（与 [`crate::admin::ModelCaps`] / [`crate::admin::effort_levels_by_alias`] /
/// [`crate::admin::modalities_by_alias`] 同源）：`context_window`、`max_output_tokens`、`reasoning`、
/// `supported_reasoning_levels`、`vision`、`input_modalities`。
///
/// **未知 ≠ 否定**（承 [`crate::admin::ModelCaps`] 的既有契约）：解析不出 → **整个字段不出现**，客户端
/// 保留旧值。刻意不写 `"reasoning": false` / `"supported_reasoning_levels": []` / `"vision": false`——
/// 那是在断言「这模型不支持」，而我们只知道「不知道」；客户端据此禁用档位选择或图片入口，就是把缺失
/// 当成了结论（模态尤其如此：`Capability.vision` 是 bool，false 同时代表「确定不支持」与「没结论」）。
///
/// `efforts` 非空即代表**整条 failover 链**都接受这些档位（链内交集，见
/// [`crate::admin::effort_levels_by_alias`]），故客户端拿它填档位选择器时不会选中一条腿会拒的值。
///
/// `modalities` 只看**主 provider**（与窗口同口径）：`vision` 仅在明确为真时下发，`input_modalities`
/// 仅在清单非空时下发（`text` / `image` / …）。
///
/// `owned_by`：主 provider 名；**解析不出（无 providers 表等）才回落常量 `"fflocore"`**——回落是
/// 兼容旧客户端的保守行为，不是「归属未定」的语义（那种情况在活配置里不该出现）。
pub(crate) fn openai_model_object(
    id: &str,
    caps: crate::admin::ModelCaps,
    efforts: Option<&[fflocore_discovery::EffortLevel]>,
    owned_by: Option<&str>,
    modalities: Option<&crate::admin::ModelModalities>,
) -> serde_json::Value {
    let mut obj = json!({
        "id": id,
        "object": "model",
        "created": 0,
        "owned_by": owned_by.unwrap_or("fflocore"),
        "type": "model",
        "display_name": id,
        "created_at": "1970-01-01T00:00:00Z",
    });
    if let Some(cw) = caps.context_window {
        obj["context_window"] = json!(cw);
    }
    if let Some(mo) = caps.max_output {
        obj["max_output_tokens"] = json!(mo);
    }
    if let Some(levels) = efforts.filter(|lv| !lv.is_empty()) {
        // 走 `EffortLevel::as_str()` 而非 serde：线上值域的真源在那一处（`parse` 的逆），
        // 序列化器的 rename 规则是第二份声明，改了不会有人发现。
        obj["reasoning"] = json!(true);
        obj["supported_reasoning_levels"] = json!(
            levels
                .iter()
                .map(|lv| json!({ "effort": lv.as_str() }))
                .collect::<Vec<_>>()
        );
    }
    if let Some(m) = modalities {
        // 两字段各自独立：`vision` 只在明确为真时出现（false 可能是「没结论」），
        // `input_modalities` 只在清单非空时出现（空 = 解析不出）。
        if m.vision {
            obj["vision"] = json!(true);
        }
        if !m.inputs.is_empty() {
            obj["input_modalities"] = json!(m.inputs);
        }
    }
    obj
}

/// 构造 `GET /v1beta/models` 单模型对象（Gemini ListModels 形状）：`name="models/<id>"` + displayName +
/// supportedGenerationMethods；上下文窗口经原生 `inputTokenLimit`、最大输出经 `outputTokenLimit`
/// （各自 `Some` 才补，缺则不补、Gemini 客户端按自身默认处理）。
pub(crate) fn gemini_model_object(id: &str, caps: crate::admin::ModelCaps) -> serde_json::Value {
    let mut obj = json!({
        "name": format!("models/{id}"),
        "displayName": id,
        "supportedGenerationMethods": ["generateContent", "streamGenerateContent"],
    });
    if let Some(cw) = caps.context_window {
        obj["inputTokenLimit"] = json!(cw);
    }
    if let Some(mo) = caps.max_output {
        obj["outputTokenLimit"] = json!(mo);
    }
    obj
}

/// 按 vkey 白名单过滤活模型别名（纯函数）：`None`（passthrough）/ 空白名单 = 全放行；
/// 非空白名单 = 取交集（仅保留既活又在白名单内的——该 key 实际能调的集合）。结果字典序。
///
/// 另：含 `#` 的别名是**内部协议变体名**（如 `mimo-v2.5#anthropic`，协议原生路由引入）——
/// 客户端只该看到基名，故先从 `/v1/models` 输出剔除（不暴露内部命名约定）。
pub(crate) fn filter_models(aliases: Vec<String>, allowed: Option<&[String]>) -> Vec<String> {
    let aliases: Vec<String> = aliases.into_iter().filter(|a| !a.contains('#')).collect();
    let mut out: Vec<String> = match allowed {
        Some(wl) if !wl.is_empty() => aliases
            .into_iter()
            .filter(|a| wl.iter().any(|m| m == a))
            .collect(),
        _ => aliases,
    };
    out.sort();
    out
}

// ──────────────────── 沙箱审计摄取（ADR 0004，FFLOWork 越权转发）────────────────────

/// 沙箱越权审计摄取请求体（ADR 0004 D2）：FFLOWork 转发器送**原始沙箱事实**，服务端做映射
///（映射逻辑在服务端、便于演进，客户端只送事实）。形态 = FFLOWork 本地 `sandbox-audit.jsonl`
/// 同形 + `schemaVersion`。`schemaVersion`/`ts`/`rootPid` 仅作演进位/上下文，不入FFLOCore审计五列。
///
/// 企业 P1（plan W2）输入别名：桌面发送器（FFLODSH `upload.ts`）实际按 Rust 结构体字段名发
/// **snake_case** `schema_version`/`root_pid`，而 `rename_all="camelCase"` 只认 `schemaVersion`/
/// `rootPid`——双方单测各自通过但真实报文 401/422。现给这两个多词字段加 snake_case 别名（其余
/// 单词字段两形同名不受影响）；**canonical 仍 camelCase**，文档与响应口径不改。
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SandboxDenialReport {
    /// 契约版本（演进位；当前 1）。
    #[serde(alias = "schema_version")]
    pub schema_version: u32,
    /// 越权时刻（epoch ms，客户端报；FFLOCore落库以服务端 insert 时刻为准，此字段仅上下文）。
    pub ts: u64,
    /// 本内核 `sandbox-exec` 子进程根 PID（诊断用，不入审计列）。
    #[serde(alias = "root_pid")]
    pub root_pid: u32,
    /// 越权进程名（如 `node`/`nc`）。
    pub process: String,
    /// 越权进程 PID。
    pub pid: u32,
    /// 沙箱操作类（`file-write-create` / `network-outbound` / …）。
    pub operation: String,
    /// 被拒目标（文件路径 / `remote:<host>:<port>`）；可空。
    #[serde(default)]
    pub detail: String,
    /// 归属三态：`true`=确证本内核子树；`false`=进程已退无法确认（短命越权常态，仍记但标未核）。
    pub attributed: bool,
}

/// 客户端自报串折进审计列前的长度上限（ADR 0004 D8 滥用面，code-review ④「服务端不信客户端」）：
/// `operation`/`process` 是小词汇枚举式串、`detail` 至多一条路径（macOS `PATH_MAX`=1024）或 `remote:host:port`。
/// **截断而非拒绝**——守审计 fail-open（D5/D8）：绝不因长度争议丢掉一条越权拒绝事实，只把入库串撑爆的面封掉。
const MAX_OPERATION_CHARS: usize = 64;
const MAX_PROCESS_CHARS: usize = 64;
const MAX_DETAIL_CHARS: usize = 1024;

/// 按 char 边界截到至多 `max` 字符（UTF-8 安全，绝不切碎多字节）；不超限则零拷贝借用原串。
/// 旧 sandbox 摄取与 events@1 载荷共用同一截断口径（64/64/1024，D6 与 ADR 0004 D8 同律）。
pub(crate) fn cap_chars(s: &str, max: usize) -> &str {
    match s.char_indices().nth(max) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

/// 沙箱拒绝 → FFLOCore `AuditEvent` 的纯映射（ADR 0004 D2，零 DB 迁移、折进现有五列）。
///
/// - `org_id` = 服务端从 vkey 推导（**绝不信客户端自报**，D3）。
/// - `actor` = `bottega:<vkey_id>`；短命未归属（`attributed=false`）缀 `:unattributed` 保留「未核」语义。
///   （2026-08 品牌已改 FFLOWork，actor 前缀刻意沿用 `bottega:`——append-only 审计里前缀一换，
///   历史行查询即断档；要换属数据格式变更，须连带查询侧与既有行迁移方案另行决策。）
/// - `action` = `sandbox.deny:<operation>`（`sandbox.` 前缀让 auditor 一眼识别来源类别）。
/// - `target` = `<process>(<pid>) <detail>`（被拒目标 + 越权进程折进单 target 列；detail 空则省）。
/// - `result` = `Denied`（沙箱拒绝恒「被拒」语义）。
///
/// **客户端自报串先过长度上限**（[`cap_chars`]）：`operation`/`process`/`detail` 均不可信，截断防撑大审计存储。
pub(crate) fn map_sandbox_denial(
    report: &SandboxDenialReport,
    org_id: String,
    vkey_id: &str,
) -> AuditEvent {
    let actor = if report.attributed {
        format!("bottega:{vkey_id}")
    } else {
        format!("bottega:{vkey_id}:unattributed")
    };
    let operation = cap_chars(&report.operation, MAX_OPERATION_CHARS);
    let process = cap_chars(&report.process, MAX_PROCESS_CHARS);
    let detail = cap_chars(&report.detail, MAX_DETAIL_CHARS);
    let target = if detail.is_empty() {
        format!("{}({})", process, report.pid)
    } else {
        format!("{}({}) {}", process, report.pid, detail)
    };
    AuditEvent {
        org_id: Some(org_id),
        actor,
        action: format!("sandbox.deny:{operation}"),
        target: Some(target),
        result: AuditResult::Denied,
    }
}

/// 解析 vkey → 租户上下文（审计摄取/usage/whoami/profile/events 等 ops 端点共用，**不过 `allows_model` 闸**——
/// 这些写读面不是模型调用，任一该 org 的有效 vkey 都应能上报/自查；过模型白名单会把受限 key 误拒）。
/// 复用 [`extract_credential`] + `tenant_resolver`：未配租户库（dev passthrough）→ `Ok(None)`（noop
/// 友好，D3）；配了库 → fail-closed：缺 key → 401、无效/停用 → 401/403、后端故障 → 503。
///
/// 企业 P1（plan D1）鉴权回落：`extract_credential(AuthScheme::ApiKey)` 固定 **x-api-key → Bearer →
/// x-goog-api-key** 首选序（x-api-key 优先保留，其余合法头回落——此前只认 x-api-key，仅发
/// `Authorization: Bearer` 的桌面部署会 401）。多头并存先命中的非空头胜；该凭据无效即 401，
/// **不换另一把继续试**（`extract_credential` 只返回首个命中）。
pub(crate) async fn resolve_vkey_tenant(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Option<TenantContext>, IngressError> {
    let raw = extract_credential(headers, AuthScheme::ApiKey).map(|(raw, _)| raw);
    let Some(resolver) = state.tenant_resolver() else {
        return Ok(None); // passthrough：无租户库、无 org 可归属
    };
    let Some(raw) = raw else {
        return Err(IngressError::Unauthorized);
    };
    let ctx = resolver.resolve(&raw).await?;
    Ok(Some(ctx))
}

/// `POST /v1/audit/sandbox` —— 沙箱越权审计摄取（ADR 0004）。
///
/// **平面**：vkey 鉴权、`/v1`（**非 admin 平面**——桌面客户端只持 vkey，不塞 auditor/operator
/// token，守 F7.1 最小爆炸半径）。**org 服务端从 vkey 推导**（D3，绝不信客户端自报 → 无从写他租户行）。
/// 请求体 = FFLOWork 送的原始沙箱事实，按 D2 映射进FFLOCore现有五列 `AuditEvent`（零 DB 迁移）。
/// **fail-open 友好**：未配租户库 / 无 audit sink（dev passthrough / anonymous）→ 接受并 noop
///（202），FFLOWork 本地 JSONL 仍是事实源（D5）。append-only 由FFLOCore DB 触发器守（迁移 0005），
/// 与写入者身份无关——故「客户端自报」不削弱 append-only 不变量。
pub async fn audit_sandbox(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(report): Json<SandboxDenialReport>,
) -> Response {
    let out: Result<Response, IngressError> = async move {
        let Some(ctx) = resolve_vkey_tenant(&state, &headers).await? else {
            // passthrough（无租户库）→ 无 org 可归属 → noop 接受（D3）。
            return Ok(StatusCode::ACCEPTED.into_response());
        };
        let Some(audit) = state.audit() else {
            // 无 audit sink（无 DB / anonymous）→ noop 接受（D8 fail-open 友好）。
            return Ok(StatusCode::ACCEPTED.into_response());
        };
        // ③ 防刷（ADR 0004 D8 滥用面，code-review 建议）：审计写也过 per-vkey 限流闸，堵单 vkey 刷爆端点。
        // **仅认 RPM 节流**——审计写零 token 成本，绝不被推理耗尽的 TPM 预算连坐（`Throttled{Tpm}` 视作放行）；
        // `estimated_tokens=0` 让 check 内 TPM 退化为只读判（不增桶）。未配限流闸（dev/无 Redis）或该 vkey
        // 无限额 → check 返 `Allow`（fail-open 放行），与推理路径同姿势。
        if let Some(gate) = state.rate_limiter() {
            let rctx = RateLimitContext {
                vkey: ctx.virtual_key_id.clone(),
                estimated_tokens: 0,
            };
            if let RateLimitVerdict::Throttled {
                metric: RateMetric::Rpm,
                retry_after_secs,
            } = gate.check(&rctx).await
            {
                metrics::counter!(names::RATE_LIMITED_TOTAL, names::L_METRIC => "rpm").increment(1);
                return Err(IngressError::RateLimited {
                    scope: "rpm".to_string(),
                    retry_after_secs,
                });
            }
        }
        let ev = map_sandbox_denial(&report, ctx.org_id.0.clone(), &ctx.virtual_key_id.0);
        audit.record(ev).await.map_err(|e| {
            tracing::warn!(error = %e, "沙箱审计落库失败（ADR 0004 摄取）");
            IngressError::Internal("沙箱审计落库失败")
        })?;
        Ok(StatusCode::ACCEPTED.into_response())
    }
    .await;
    out.unwrap_or_else(|e| e.into_response_for(Protocol::Anthropic))
}

// ───────────────────── 企业 P1：身份查询（plan D2）─────────────────────

/// 企业 P1 v1 身份端点（whoami；后续 profile/events/join 沿用）的固定错误信封（plan D1）：
/// `{"error":{"message","type","code"}}`。`type`/`message` 复用 [`IngressError::parts`]（三协议信封
/// 同素材），`code` 供桌面映射：401→`invalid_api_key`、403→`forbidden`、429→`rate_limit_exceeded`、
/// 5xx→`backend_error`、其余→`invalid_request`。429 沿带 `Retry-After`（与三协议改写后不丢同姿势）。
pub(crate) fn ops_error_response(e: IngressError) -> Response {
    let (status, kind, msg) = e.parts();
    let code = match &e {
        IngressError::Unauthorized => "invalid_api_key",
        IngressError::Forbidden(_) => "forbidden",
        IngressError::RateLimited { .. } => "rate_limit_exceeded",
        IngressError::AuthBackend(_)
        | IngressError::CredentialBackend(_)
        | IngressError::BudgetGateUnavailable
        | IngressError::Overloaded
        | IngressError::Internal(_) => "backend_error",
        _ => "invalid_request",
    };
    let mut resp = (
        status,
        Json(json!({"error": {"message": msg, "type": kind, "code": code}})),
    )
        .into_response();
    if let IngressError::RateLimited {
        retry_after_secs: Some(secs),
        ..
    } = &e
    {
        resp.headers_mut()
            .insert(header::RETRY_AFTER, header::HeaderValue::from(*secs));
    }
    resp
}

/// `GET /v1/whoami` —— 认证 vkey 的身份四字段（企业 P1 plan D2）。
///
/// 桌面 C1 以此接替「凭 `/v1/usage` 当身份查询」的耦合（usage 依赖账本读侧，未配库时无从区分
/// 「未配库」和「无效 key」）。响应即 org/vkey/team/project 四字段，全取自认证态
/// [`TenantContext`]：不查用量账本、**无模型白名单闸**、无秘密字段。鉴权平面同
/// [`resolve_vkey_tenant`]（x-api-key 优先 + 合法头回落，D1）。
///
/// 错误平面（D1 表）：未配租户库（passthrough/dev）→ **401**（身份端点无 noop 语义，fail-closed）；
/// 缺/无效 key → 401；停用 → 403；解析后端故障 → 503。信封用 [`ops_error_response`] 固定形状。
pub async fn whoami(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let out: Result<Response, IngressError> = async move {
        let ctx = resolve_vkey_tenant(&state, &headers)
            .await?
            .ok_or(IngressError::Unauthorized)?; // passthrough → 401（whoami 无 noop）
        Ok(Json(json!({
            "org_id": ctx.org_id.0,
            "virtual_key_id": ctx.virtual_key_id.0,
            "team_id": ctx.team_id.0,
            "project_id": ctx.project_id.0,
        }))
        .into_response())
    }
    .await;
    out.unwrap_or_else(ops_error_response)
}

/// `GET /v1/usage` 出参：本 vkey 自己的用量 KPI + 真实人民币成本。shape 对齐 `/admin/usage` 的 `summary`
/// （桌面端解析复用同一套，仅免 admin token），省去时序/桶——客户端只需累计金额 + token/请求合计。
/// 企业 P1（plan D7）增 `project_id` 回显（取认证态，告知客户端本 key 归属的项目口径）。
#[derive(Debug, serde::Serialize)]
struct VkeyUsageBody {
    org_id: String,
    virtual_key_id: String,
    project_id: String,
    summary: crate::admin::UsageSummaryBody,
}

/// `GET /v1/usage` 时间窗跨度上限（企业 P1 plan D7）：半开区间 `[since, until)`，跨度 ≤ 92 天
///（92*86400 秒，UTC 无 DST，按绝对秒比较）。
const MAX_USAGE_WINDOW_SECS: i64 = 92 * 24 * 3600;

/// usage 时间窗：`(since, until)`，UTC，半开区间 `[since, until)`。
type UsageWindow = (chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>);

/// 最小 percent-decode（query 值用，form 口径）：`%XX` → 字节、`+` → 空格。截断的 `%` 序列或非法
/// UTF-8 → `None`（调用方按 400 拒）。RFC3339 的 `:` 在 query 里可裸传；带 `+00:00` 偏移的客户端
/// 须按 `%2B` 编码（或直接用 `Z` 形，建议值）。
fn percent_decode_query(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' => {
                let hex = b.get(i + 1..i + 3)?;
                let hi = (*hex.first()? as char).to_digit(16)?;
                let lo = (*hex.get(1)? as char).to_digit(16)?;
                out.push((hi * 16 + lo) as u8);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            v => {
                out.push(v);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

/// 解析 `GET /v1/usage` 的 since/until 时间窗（plan D7）：RFC3339、UTC 归一化、半开区间
/// `[since, until)`。两者**同时缺席 = 累计**（既有行为不变）；同时出现则 `since < until` 且跨度
/// ≤ 92 天。单边窗口、同名参数重复、非法格式、倒序、超跨 → 400 [`IngressError::BadRequest`]，
/// 消息为固定文案、不回显输入值（D1）。未知参数忽略（向前兼容新增过滤位）。
fn parse_usage_window(query: Option<&str>) -> Result<Option<UsageWindow>, IngressError> {
    let Some(q) = query else {
        return Ok(None); // 无 query 串 = 累计
    };
    let mut since: Option<(chrono::DateTime<chrono::Utc>, usize)> = None;
    let mut until: Option<(chrono::DateTime<chrono::Utc>, usize)> = None;
    for (idx, part) in q.split('&').enumerate() {
        if part.is_empty() {
            continue;
        }
        let (k, v) = part.split_once('=').unwrap_or((part, ""));
        match k {
            "since" | "until" => {
                let raw = percent_decode_query(v).ok_or(IngressError::BadRequest(
                    "usage since/until 须为合法 RFC3339 时间",
                ))?;
                let ts = chrono::DateTime::parse_from_rfc3339(&raw)
                    .map_err(|_| {
                        IngressError::BadRequest("usage since/until 须为合法 RFC3339 时间")
                    })?
                    .with_timezone(&chrono::Utc);
                let slot = if k == "since" { &mut since } else { &mut until };
                if slot.replace((ts, idx)).is_some() {
                    // 同名参数重复：语义不明（取哪个？）→ 显式 400，不做「取后值」的隐式约定。
                    return Err(IngressError::BadRequest("usage 时间窗参数重复"));
                }
            }
            _ => {} // 未知参数忽略
        }
    }
    match (since, until) {
        (None, None) => Ok(None), // 累计（无时间界）
        (Some(_), None) | (None, Some(_)) => Err(IngressError::BadRequest(
            "usage 时间窗须同时提供 since 与 until（或都省略表示累计）",
        )),
        (Some((s, _)), Some((u, _))) => {
            if s >= u {
                return Err(IngressError::BadRequest(
                    "usage 时间窗须 since 早于 until（半开区间 [since, until)）",
                ));
            }
            if (u - s).num_seconds() > MAX_USAGE_WINDOW_SECS {
                return Err(IngressError::BadRequest(
                    "usage 时间窗跨度超过 92 天上限，请缩小窗口分段查询",
                ));
            }
            Ok(Some((s, u)))
        }
    }
}

/// `GET /v1/usage` —— vkey 自查用量与**真实人民币成本**（桌面客户端只持 vkey、不持 admin token）。
///
/// **平面**：vkey 鉴权、`/v1`（**非 admin 平面**——客户端只持 vkey，守 F7.1 最小爆炸半径）。**org + vkey
/// 服务端从认证态 `TenantContext` 推导**（D3，绝不信客户端自报 → 无从看他租户/他 key 用量）；`UsageFilter`
/// 锁 `virtual_key_id = 本 vkey`（+ `project_id` 同取认证态，纵深防御）→ **只返回这把 key 自己的花费**
/// （不串台 org 内其它 key）。读侧复用 admin 的 `usage_summary`（按 org 行级隔离）+ 出参
/// `UsageSummaryBody`（shape 与 `/admin/usage` 一致）。时间窗见 [`parse_usage_window`]（D7：
/// 同时缺席 = 累计全量）。passthrough（无租户库）→ 401（用量须实名 vkey）；无账本读侧（无
/// `DATABASE_URL`）→ 500。
pub async fn vkey_usage(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
) -> Response {
    let out: Result<Response, IngressError> = async move {
        let Some(ctx) = resolve_vkey_tenant(&state, &headers).await? else {
            // passthrough（无租户库）→ 无 org/vkey 可归属 → 401（用量须实名 vkey）。
            // 鉴权先行：参数校验（时间窗）在身份确认后，不向未认证方泄露校验行为。
            return Err(IngressError::Unauthorized);
        };
        let window = parse_usage_window(query.as_deref())?;
        let Some(reader) = state.usage().cloned() else {
            return Err(IngressError::Internal("网关未配置账本读侧，无用量可检索"));
        };
        // 安全核心：org_id + virtual_key_id + project_id 全取自**认证态**，绝不来自客户端入参；filter
        // 锁本 vkey → 只返回这把 key 自己的 ¥（usage_summary 另按 org 行级隔离，双重锁定不串台）。
        let filter = fflocore_tenancy::model::UsageFilter {
            virtual_key_id: Some(ctx.virtual_key_id.0.clone()),
            project_id: Some(ctx.project_id.0.clone()),
            since: window.map(|(s, _)| s),
            until: window.map(|(_, u)| u),
            ..Default::default()
        };
        let summary = reader
            .usage_summary(&ctx.org_id, filter)
            .await
            .map_err(|_| IngressError::Internal("用量概览检索失败"))?;
        let body = VkeyUsageBody {
            org_id: ctx.org_id.0.clone(),
            virtual_key_id: ctx.virtual_key_id.0.clone(),
            project_id: ctx.project_id.0.clone(),
            summary: crate::admin::UsageSummaryBody {
                requests: summary.totals.requests,
                input_tokens: summary.totals.input_tokens,
                output_tokens: summary.totals.output_tokens,
                reasoning_tokens: summary.totals.reasoning_tokens,
                cached_tokens: summary.totals.cached_tokens,
                cache_write_tokens: summary.totals.cache_write_tokens,
                unpriced_requests: summary.totals.unpriced_requests,
                cost_by_currency: summary
                    .cost_by_currency
                    .into_iter()
                    .map(|c| crate::admin::CurrencyCostEntry {
                        currency: c.currency,
                        total_cost: c.total_cost,
                        requests: c.requests,
                    })
                    .collect(),
            },
        };
        Ok(Json(body).into_response())
    }
    .await;
    out.unwrap_or_else(|e| e.into_response_for(Protocol::Anthropic))
}
