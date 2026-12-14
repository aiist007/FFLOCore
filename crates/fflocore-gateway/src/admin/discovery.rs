//! `admin::discovery` —— Provider 自动发现向导（D3b）+ 配置 reload。
//!
//! `POST /admin/providers`：管理员只给**一个 base_url**（+ 可选 key），后台跑发现子系统
//! （[`DiscoveryClient::discover`]：并发探五类协议端点 → 拉模型库 → 合 models.dev 种子 + 名字启发式），
//! 返回**草稿**——探到的活协议端点 + 逐模型协议/能力 + 一段**可直接合并**的 TZ `[models.*]` 配置片段
//! （经 [`fflocore_providers::render_owned`]，与编译期矩阵同款 render，字节同构）。
//!
//! **发现只推荐**（plan 决策 3 / F1.1「启用后才可路由」）：本端点**不**改活配置、不热载内核——只产草稿。
//! 管理员审核后把 `tz_config_fragment` 合进 `config/providers.toml` 并重启网关生效（内核热重载需 AppState
//! 可换内核句柄，留后续）。低频控制面操作，故 handler 自建发现客户端（每次解析内置种子，开销可忽略）。
use super::*;

/// 入参：一个 base_url + 可选凭证/标识。
#[derive(Debug, Deserialize)]
pub struct AddProviderRequest {
    /// provider 根地址（可裸 root 或带 `/v1` 等后缀，发现侧会归一化）。
    pub base_url: String,
    /// provider 标识（供查 models.dev 种子；省略则从 host 派生，未命中种子则落名字启发式）。
    #[serde(default)]
    pub provider_id: Option<String>,
    /// 上游凭证（探测时注入鉴权头；省略也能探活——多数 `/models` 401≠404 仍判存活）。
    #[serde(default)]
    pub api_key: Option<String>,
    /// 凭证 env 变量名（落 TZ `api_key_location = "env::<var>"`；省略则按 provider_id 派生 `<UPPER>_API_KEY`）。
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// 可选：种子(models.dev) **miss** 的模型，是否用 OpenRouter 在线目录补能力（默认关；fail-open，拉不到等同不启用）。
    #[serde(default)]
    pub use_openrouter: bool,
}

/// 出参：发现草稿（端点表 + 活协议 + 逐模型）+ 可合并的 TZ 配置片段。
#[derive(Debug, Serialize)]
pub struct AddProviderResponse {
    /// 完整发现结果（provider_id / root / endpoints / live_protocols / models / native_protocols）。
    pub discovery: DiscoveryReport,
    /// 译出的草稿基名 entry 条数（chat / 客户端可见模型）。
    pub draft_entry_count: usize,
    /// 译出的原生协议变体条数（决策③，如 `base#anthropic`）：内部变体，与基名同源、客户端不直接调，
    /// 网关据入口协议改写命中。0 = 本 provider 无确认的非-chat 原生协议（全回落翻译）。
    pub native_variant_count: usize,
    /// 译出的 Gemini 原生基名 entry 条数（`type=google_ai_studio_gemini`）：官方 Google AI Studio
    /// 端点专属，Gemini 模型作独立基名（非变体）。0 = 非官方 Google 域 / 未探到 Gemini 活。
    pub gemini_entry_count: usize,
    /// 可直接合进 `config/providers.toml` 的 TZ `[models.*]` 片段（审核启用后重启生效）。
    pub tz_config_fragment: String,
    /// reasoning 覆盖缺口：发现的 reasoning 模型里，P1.4 策略表（resolve_strip）尚无显式规则者（提示补规则，防 #27946）。
    pub reasoning_gaps: Vec<ReasoningGap>,
    /// 价格覆盖缺口：发现的模型里无任何价位（种子 + LiteLLM 均未覆盖）者，提示在模型页补官方刊例价。
    pub price_gaps: Vec<PriceGap>,
    /// 应补 RMB 缺口（P2a）：同厂已登记原生价、但本模型尚无 RMB 刊例价者，建议补国产官网原生价。
    pub native_price_gaps: Vec<PriceGap>,
    /// 给管理员的说明（草稿性质 + 启用方式）。
    pub note: String,
}

/// `POST /admin/providers`：探测一个 base_url 并返回接入草稿。
///
/// 取 `AppState` 仅为**落审计**（P2b.5；不碰内核/活配置）；handler 自建发现客户端。发现子系统全程
/// fail-open，故唯一可能失败的是种子库装配 / 客户端构建（→ 500，且落 `provider.add` Error 审计）。
pub async fn add_provider(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Json(req): Json<AddProviderRequest>,
) -> Result<Json<AddProviderResponse>, AdminError> {
    // target = base_url（审计可归因「对哪个上游做了发现」）。
    let target = Some(req.base_url.clone());
    let result = add_provider_inner(&req).await;
    // 同步落审计：成功 Ok / 装配失败 Error（admin 面低频，落库后再返回）。
    let audit_result = match &result {
        Ok(_) => AuditResult::Ok,
        Err(e) => AuditResult::Error(e.message.clone()),
    };
    audit_admin_action(&state, "provider.add", target, audit_result, actor.as_str()).await;
    result.map(Json)
}

/// 发现向导的纯业务核心（与审计解耦，便于 [`add_provider`] 在前后落审计）。
async fn add_provider_inner(req: &AddProviderRequest) -> Result<AddProviderResponse, AdminError> {
    // 审计 R10/F31：防 SSRF——探针会向 base_url 主动发请求（带 api_key），不得指向私网 / 链路本地 /
    // 云元数据。operator 门已限权，本守卫进一步防泄漏/钓鱼 token 把网关当内网侦察代理。放行 loopback。
    fflocore_discovery::validate_probe_target(&req.base_url)
        .await
        .map_err(map_probe_target_err)?;

    let provider_id = req
        .provider_id
        .clone()
        .unwrap_or_else(|| default_provider_id(&req.base_url));

    let resolver = Resolver::from_builtin()
        .map_err(|e| AdminError::internal(format!("种子库装配失败: {e}")))?;
    // OpenRouter 兜底（opt-in）：种子 miss 的模型用在线目录补能力；fail-open，拉不到等同不启用。
    let client = if req.use_openrouter {
        DiscoveryClient::with_openrouter(resolver).await
    } else {
        DiscoveryClient::new(resolver)
    }
    .map_err(|e| AdminError::internal(format!("探测客户端构建失败: {e}")))?;

    let report = client
        .discover(&provider_id, &req.base_url, req.api_key.as_deref())
        .await;

    let mut opts = CompileOptions::from_provider_id(&provider_id);
    if let Some(env) = &req.api_key_env {
        opts.api_key_env = env.clone();
    }
    let chat_entries = compile_chat_entries(&report, &opts);
    // Gemini 原生（官方 Google AI Studio）：Gemini 模型作**独立基名** entry（type=google_ai_studio_gemini，
    // TZ 内置端点）。守门=探到 Gemini 活 + root 是官方域（端点硬编码、自定义端点跑不通）。
    let gemini_entries = compile_gemini_entries(&report, &opts);
    // **官方 Gemini 发现时 chat shim 整体作废**：Google `/v1/models` 被探针误判 Chat 活 → compile_chat_entries
    // 产的 `type=openai` shim **全是坏的**（Google 真 chat 在 `/v1beta/openai/`、非探针探的 `/v1` → 运行时 404）。
    // 故只留 Gemini 原生，chat shim 整批丢弃——**含**被 Gemini 编译排除的生成类模型（image/veo），它们既不入
    // Gemini 原生也不入 chat → 正确地走 genmedia 旁路、不进 chat 草稿（杜绝「genmedia 模型被加成坏 chat shim」，
    // grok review P1）。非官方域 provider 照常保留 chat shim（与既有行为一致）。
    let chat_entries: Vec<_> = if fflocore_discovery::is_official_gemini_discovery(&report) {
        Vec::new()
    } else {
        chat_entries
    };
    // draft_entry_count = chat 基名（客户端可见模型）条数，语义不变。
    let draft_entry_count = chat_entries.len();
    let gemini_entry_count = gemini_entries.len();
    // 决策③：原生协议变体——据 discover 主动探测出的 `native_protocols` 为支持非-chat 原生协议的模型多产
    // 变体 entry（如 `mimo-v2.5#anthropic`，type=anthropic 直打 /anthropic）。基名 chat 变体在前、原生变体在后，
    // 同款 render 合成一段 TOML（客户端调基名、网关据入口协议改写到变体；商汤这类只有 chat 的不产变体、回落翻译）。
    let (native_entries, _bindings) =
        compile_native_variants(&report, &opts, &report.native_protocols);
    let native_variant_count = native_entries.len();
    // 合并顺序：chat 基名 → anthropic 变体 → Gemini 原生基名（render 同款渲染，各表独立）。
    let mut all_entries = chat_entries;
    all_entries.extend(native_entries);
    all_entries.extend(gemini_entries);
    let tz_config_fragment = fflocore_providers::render_owned(&all_entries);
    // reasoning 回喂：发现的 reasoning 模型里，P1.4 策略表尚无显式规则者（含种子信号，名字看不出）。
    let reasoning_gaps = reasoning_coverage_gaps(&report.models);
    // 价格缺口：发现的模型里无任何价位者，提示在模型页补官方刊例价（P1.7）。
    let price_gaps = price_coverage_gaps(&report.models);
    // 应补 RMB 缺口（P2a）：同厂已登记原生价但本模型缺 RMB（curated 原生表驱动；内置表损坏则 fail-open 空表）。
    let native_prices = NativePriceTable::load_builtin().unwrap_or_default();
    let native_gaps = native_price_gaps(&report.models, &native_prices);

    Ok(AddProviderResponse {
        draft_entry_count,
        native_variant_count,
        gemini_entry_count,
        discovery: report,
        tz_config_fragment,
        reasoning_gaps,
        price_gaps,
        native_price_gaps: native_gaps,
        note: "草稿：审核后把 tz_config_fragment 合进 config/providers.toml，再调 POST /admin/reload \
               免重启热应用（或重启网关）；发现只推荐，启用后才可路由（F1.1）。原生协议变体（如 messages）\
               会随基名一并合并、客户端仍调基名，网关按入口协议自动选原生或翻译。"
            .to_string(),
    })
}

/// 出参：热重载结果。
#[derive(Debug, Serialize)]
pub struct ReloadResponse {
    /// 重载后的 L4 内核状态文案（成功为 `ready`）。
    pub kernel_status: String,
    /// 给管理员的说明。
    pub note: String,
}

/// `POST /admin/reload`：用网关启动时配置的 `FFLOCORE_TZ_CONFIG` **重建 L4 内核并原子热替换**，免重启。
///
/// 闭合发现向导全链路（不违 F1.1 人工闸）：[`add_provider`] 出草稿 → 运维**审核合并**进配置文件 → 调本端点热应用。
/// **fail-safe**：重建失败时旧内核继续服务（502，错误信息含失败原因）；未配置重载源时 409。
pub async fn reload(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
) -> Result<Json<ReloadResponse>, AdminError> {
    // 与配置写路径同锁串行（codex 三审 P1）：否则本端点可能读着**旧**配置在建内核，等某个写端点
    // （删模型 / 删凭证级联 / 重排 routing）改完文件、重载、甚至删掉凭证之后才换槽，把旧内核换回来
    // ——那批模型带着已被删掉的 dynamic key 复活，持续 502 直到有人再手动重载一次。删凭证级联尤甚
    // （key 真没了、不是换了一把），故把手动重载并入同一把锁：读配置→建内核→换槽全程独占。
    let _cfg_guard = CONFIG_WRITE_LOCK.lock().await;
    let outcome = match state.reload().await {
        Ok(kernel_status) => Ok(Json(ReloadResponse {
            kernel_status,
            note: "已用 FFLOCORE_TZ_CONFIG 重建内核并原子热替换，免重启生效。".to_string(),
        })),
        // 未配置重载源：客户端/部署前置条件未满足。
        Err(ReloadError::NotConfigured) => Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "网关未配置 FFLOCORE_TZ_CONFIG，无可热重载的配置源；请设置后重启一次再用本端点。"
                .to_string(),
        )),
        // 新配置重建失败：旧内核仍在服务，按下游不可用语义回 502，错误信息透出原因供修配置。
        Err(e @ ReloadError::Build(_)) => Err(AdminError::with_status(
            StatusCode::BAD_GATEWAY,
            e.to_string(),
        )),
    };
    // 同步落审计（全局 admin 动作，org=None）：成功 Ok / 任何失败 Error（含未配源 409 与重建失败 502）。
    let audit_result = match &outcome {
        Ok(_) => AuditResult::Ok,
        Err(e) => AuditResult::Error(e.message.clone()),
    };
    audit_admin_action(&state, "kernel.reload", None, audit_result, actor.as_str()).await;
    outcome
}
