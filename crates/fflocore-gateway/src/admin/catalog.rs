//! `admin::catalog` —— 从 admin.rs 按域拆出（纯移动，无逻辑变更）。
use super::*;
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};

// ================= P2 模型与供应商：内置接入矩阵目录（auditor tier，无 DB）=================
//
// `GET /admin/models`：网关**编译期**内置的 provider 接入矩阵（[`MATRIX`]，backlog A 已补至 ≥40 家），
// 每条经 discovery `Resolver`（内置种子，无网络/无 DB）富集**能力 + 刊例价**。控制台「模型目录」据此浏览/
// 筛选/看价/看能力。纯目录信息（无租户数据、无 secret——只暴露 alias/provider/上游模型/base_url/有损备注），
// 但仍挂 auditor tier（admin bearer 门，与其余读端点一致）。装配失败 → 能力降级为默认（fail-open，仍列模型）。

/// 一条模型目录项（API 形态，映射自 [`MATRIX`] 的 `ModelEntry` + `Resolver` 富集能力）。
#[derive(Debug, Serialize)]
pub struct ModelCatalogEntry {
    /// 目录展示名。对 MATRIX 代表项 = 其客户端调用名（L0 路由键 / TZ 别名，可直接调用）；对一方厂商**种子展开**
    /// 的其余模型 = 上游模型 id（仅参考——目录是「网关认得怎么接」的全集，实际可路由集由 `FFLOCORE_TZ_CONFIG`
    /// 活配置决定，见前端「可用模型」页）。非 'static（种子 id 运行期串），故 `String`。
    pub alias: String,
    /// provider 子表键（路由引用键，如 `openai` / `qwen`）。
    pub provider_key: &'static str,
    /// 接入方式：`native`（复用 TZ 原生适配）/ `shim`（OpenAI 兼容 + 自定义 base_url）。
    pub kind: &'static str,
    /// 厂商类别（纯展示，目录汇总用）：`overseas_native` / `cn_native` / `aggregator`。与 `kind` 正交。
    pub category: &'static str,
    /// TZ provider `type`（原生=厂商名；shim 统一 `openai`）。
    pub tz_type: &'static str,
    /// 出栈上游真实模型名（种子展开时 = 种子 model id）。
    pub upstream_model: String,
    /// 自定义上游基址（shim 必有；原生 `None` 用 TZ 默认端点）。
    pub api_base: Option<&'static str>,
    /// 有损/怪癖备注（空串=无）。
    pub note: &'static str,
    /// provider 级 failover 超时（毫秒，`None`=不限）。
    pub failover_timeout_ms: Option<u64>,
    /// 能力 + 刊例价（discovery 内置种子富集；未知字段留空,不臆造）。
    pub capability: Capability,
}

/// `GET /admin/models` 出参：内置接入矩阵目录（去重 provider ≥40 家）。
#[derive(Debug, Serialize)]
pub struct ModelsResponse {
    pub count: usize,
    pub models: Vec<ModelCatalogEntry>,
}

fn provider_kind_str(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::NativeViaKernel => "native",
        ProviderKind::OpenAiCompatShim => "shim",
    }
}

/// MATRIX 的 `provider_key` → models.dev 种子 slug（「seed model map」全表）。多数 provider_key 与上游 slug
/// 同名（openai/anthropic/google/mistral/…）；国产域名站与部分聚合平台的 slug 不一致，在此逐条登记，让目录能按
/// 种子展开 provider 的全量模型阵容（见 [`get_models`]）。
///
/// 维护：重抓种子（`scripts/update-seeds.sh`）后跑 `every_native_provider_maps_to_seeded_slug_or_documented_gap`
/// 守卫测试——它在「映射 slug 查空」（上游改名/下架）或「无收录项被上游收录」（可改享展开）时变红。models.dev
/// 暂无收录的一方厂商（ai21/doubao/ernie/yi/iflytek/sensenova）回落 identity → 查空 → 展开时退回矩阵
/// 单一代表项（不臆造）。
pub(crate) fn seed_slug_for(provider_key: &str) -> &str {
    match provider_key {
        // 国产域名站（取 -cn 内地变体；顺带点亮既有 slug 键 RMB 原生价，如 alibaba-cn/qwen3-max）。
        "qwen" => "alibaba-cn",          // 通义千问·内地百炼
        "zhipu" => "zhipuai",            // 智谱 GLM
        "moonshot" => "moonshotai-cn",   // 月之暗面 Kimi·内地
        "mimo" => "xiaomi",              // 小米 MiMo
        "minimax" => "minimax-cn",       // MiniMax·内地
        "hunyuan" => "tencent-tokenhub", // 腾讯混元（含 hy3-preview）
        // 海外/聚合：models.dev 用带后缀 slug（聚合平台当前不展开，映射先登记备用）。
        "fireworks" => "fireworks-ai",
        "together" => "togetherai",
        "novita" => "novita-ai",
        "githubmodels" => "github-models",
        "llamaapi" => "llama",
        "qiniu" => "qiniu-ai",
        "iflow" => "iflowcn",
        other => other,
    }
}

/// `GET /admin/models`：列网关内置 provider 接入矩阵 + 能力/刊例价富集（auditor tier 只读，无 DB/无网络）。
///
/// 数据 = 编译期 [`MATRIX`] 的 provider 注册表（不反映运行期 `FFLOCORE_TZ_CONFIG` 实际加载集——那是 reload
/// 后的活配置）。**一方厂商**（overseas/cn native）从内置 models.dev 种子展开**全量模型阵容**（而非每家只列
/// 一个代表）；**聚合平台**（openrouter/nvidia 等 re-serve 全网、展开即噪声）保持单一矩阵代表。能力经
/// `Resolver::from_builtin`（内置种子）逐条富集，装配失败仅降级为默认、绝不失败（fail-open）。
pub async fn get_models() -> Json<ModelsResponse> {
    // 内置种子 Resolver（无网络/无 DB）；装配失败 → None,逐条回落默认能力（fail-open,仍列矩阵代表）。
    let resolver = Resolver::from_builtin().ok();
    // 矩阵键原生价表(载一次)：展开按 slug 解析能力,但**价以矩阵 provider_key 键的原生价为准**——与计费
    // (DbMeteringSink 按 served_by=provider_key 查价)同口径,避免目录显示价与实际计费价不一致(grok P1)。
    let native = NativePriceTable::load_builtin().unwrap_or_default();
    let mut models: Vec<ModelCatalogEntry> = Vec::new();
    // 去重键 (provider_key, model_id)——provider_key 来自 'static MATRIX，model_id 为种子/矩阵串。
    let mut seen: std::collections::HashSet<(&'static str, String)> =
        std::collections::HashSet::new();

    // 1) 一方厂商按种子 slug 展开全量模型。能力用 slug 解析(种子旗标最准);价优先取矩阵键原生价(对齐计费),
    //    其次保留 slug 解析价(种子 USD / 既有 slug 键 CNY 如 alibaba-cn/qwen3-max)。
    if let Some(r) = resolver.as_ref() {
        for e in MATRIX.iter() {
            if !matches!(e.category.key(), "overseas_native" | "cn_native") {
                continue; // 聚合平台不展开
            }
            let slug = seed_slug_for(e.provider_key);
            for model_id in r.seed().models_for(slug) {
                if seen.insert((e.provider_key, model_id.clone())) {
                    let mut capability = r.resolve(slug, &model_id).capability;
                    // 矩阵键有原生价(如 qwen/qwen-max、zhipu/glm-4.6)→ 压过 slug 解析价,与计费同口径。
                    // 用 price_for_family:含空键兜底 + 日期/preview 快照继承基名官网刊例价(与 resolve/计费同口径,
                    // 避免目录显「—」而计费已按基名价计的展示/计费分叉)。
                    if let Some(p) = native.price_for_family(e.provider_key, &model_id) {
                        capability.pricing = Some(p.clone());
                    }
                    models.push(ModelCatalogEntry {
                        alias: model_id.clone(),
                        provider_key: e.provider_key,
                        kind: provider_kind_str(e.kind),
                        category: e.category.key(),
                        tz_type: e.tz_type,
                        upstream_model: model_id,
                        api_base: e.api_base,
                        note: e.note,
                        failover_timeout_ms: e.failover_timeout_ms,
                        capability,
                    });
                }
            }
        }
    }

    // 2) 兜底：每个 MATRIX 代表项都必须在场（聚合平台单一代表 / 无种子的一方厂商 / 种子未含的旧名 marquee
    //    如 qwen-max、glm-4.6）。代表项按 provider_key 解析——命中矩阵键原生价（如 qwen/qwen-max）与名字启发式。
    for e in MATRIX.iter() {
        if seen.insert((e.provider_key, e.upstream_model.to_string())) {
            let capability = resolver
                .as_ref()
                .map(|r| r.resolve(e.provider_key, e.upstream_model).capability)
                .unwrap_or_default();
            models.push(ModelCatalogEntry {
                alias: e.alias.to_string(),
                provider_key: e.provider_key,
                kind: provider_kind_str(e.kind),
                category: e.category.key(),
                tz_type: e.tz_type,
                upstream_model: e.upstream_model.to_string(),
                api_base: e.api_base,
                note: e.note,
                failover_timeout_ms: e.failover_timeout_ms,
                capability,
            });
        }
    }

    Json(ModelsResponse {
        count: models.len(),
        models,
    })
}

// `GET /admin/live-models`：内省**活配置文件**（`FFLOCORE_TZ_CONFIG`）声明的可路由模型集——即
// 「我实际接入、能被路由命中的模型」，区别于 [`get_models`] 的编译期全量接入矩阵（那是「网关认得怎么接」
// 的参考目录）。数据 = parse `state.tz_config_path()` 的 `[models.*]`；`POST /admin/reload` 读的是同一文件，
// 故**文件声明 == 内核已加载**（除非改了文件未 reload，出参带 `kernel_status` 供前端提示一致性）。每条按主
// provider 经内置种子 `Resolver` 富集能力/刊例价（与目录同源、best-effort，miss 留默认空不臆造）。纯目录信息
//（无租户数据、无 secret——只列 alias/provider 名/上游模型名/能力），仍挂 auditor tier（与 `/admin/models` 一致）。

/// 活配置里一条模型的某个后端 provider（failover 候选之一）。
#[derive(Debug, Serialize)]
pub struct LiveModelProvider {
    /// 配置 `[models.<alias>.providers.<name>]` 的 `<name>`（路由引用键，多为 MATRIX provider_key）。
    pub name: String,
    /// TZ provider `type`（如 `openai` / `anthropic` / `deepseek`）。
    pub tz_type: String,
    /// 出栈上游真实模型名。
    pub upstream_model: String,
    /// `api_key_location` 的 default `dynamic::<slot>` 槽名 —— 凭证库可填的键（控制台「供应商 API KEY」
    /// 据此知道该 provider 真实要哪把槽，无需用户记/猜）。env-only / 缺省 / 非 dynamic → `None`（凭证库不适用）。
    pub api_key_slot: Option<String>,
}

/// 基名行下挂的**协议原生变体**（`base#<token>`）线路视图。变体不单列成行（客户端调的是基名），
/// 但它在活配置里有**自己的 routing 链与 provider 条目**——往往正是同上游多账号那条长链。不把它带出来，
/// 控制台就只看得见基名那条 chat 线路：加了账号 / 加了轮换池也「页面纹丝不动」，且这些只被变体引用的
/// 凭证槽在「凭证」页会被误显示成无人引用（2026-08-13 sensenova9 池不可见即此）。
#[derive(Debug, Serialize)]
pub struct LiveModelVariant {
    /// 协议 token（`#` 之后那截，如 `anthropic`）——即 `native_protocols` 里的同一个值。
    pub protocol: String,
    /// 变体在活配置里的完整别名（`base#token`）：运维要改这条链得按它定位 `[models."<alias>"]`。
    pub alias: String,
    /// 该变体自己的 failover 顺序（与基名行的 `routing` 各自独立）。
    pub routing: Vec<String>,
    /// 该变体自己的 provider 明细（含各自的 `api_key_slot`）。
    pub providers: Vec<LiveModelProvider>,
}

/// 活配置里一条可路由模型（映射自 `[models.<alias>]`）。
#[derive(Debug, Serialize)]
pub struct LiveModelEntry {
    /// 客户端调用名（= L0 路由键 / TZ 别名）。
    pub alias: String,
    /// failover 顺序的 provider 名列表（配置 `routing = [...]`）。
    pub routing: Vec<String>,
    /// 各后端 provider 明细。
    pub providers: Vec<LiveModelProvider>,
    /// 能力 + 刊例价（按主 provider 经内置种子富集；miss 留默认空，不臆造）。
    pub capability: Capability,
    /// 该基名模型**额外原生支持的非-chat 协议** token（决策③，如 `["anthropic"]`）：由活配置里折叠掉的
    /// `base#<token>` 内部变体推出。空 = 仅 chat（其它协议靠翻译）。客户端始终调基名，网关据入口协议自动选原生/翻译。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub native_protocols: Vec<String>,
    /// 上述各原生协议变体的**线路链明细**（与 `native_protocols` 一一对应、同序）。基名行的 `providers`
    /// 只是 chat 那条路；走 messages 原生的请求实际吃的是这里的链，控制台据此才能如实展示「这个模型到底
    /// 有几条线路、各用哪把凭证槽」。空 = 无原生变体。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub native_variants: Vec<LiveModelVariant>,
}

/// `GET /admin/live-models` 出参：活配置声明的已接入可路由模型集。
#[derive(Debug, Serialize)]
pub struct LiveModelsResponse {
    /// 是否配了活配置源（`FFLOCORE_TZ_CONFIG`）。`false` → models 空，前端引导去发现向导接入。
    pub configured: bool,
    /// 活配置文件路径（仅路径、绝无凭证）；未配为 `None`。
    pub config_path: Option<String>,
    /// 当前 L4 内核状态（`ready` / `degraded: ...` / `not_loaded`）：供前端提示「文件声明 vs 内核已加载」一致性。
    pub kernel_status: String,
    pub count: usize,
    pub models: Vec<LiveModelEntry>,
}

/// `GET /admin/live-models`：列活配置实际声明的可路由模型（auditor tier 只读）。
///
/// 未配 `FFLOCORE_TZ_CONFIG` → `configured=false` + 空集（非错误，passthrough/dummy 内核无模型可列）；
/// 配了但文件读/解析失败 → 502（配置源损坏，运维须修文件）。
pub async fn get_live_models(
    State(state): State<AppState>,
) -> Result<Json<LiveModelsResponse>, AdminError> {
    let kernel_status = state.kernel_status();
    let Some(path) = state.tz_config_path() else {
        return Ok(Json(LiveModelsResponse {
            configured: false,
            config_path: None,
            kernel_status,
            count: 0,
            models: Vec::new(),
        }));
    };
    let config_path = std::fs::canonicalize(path)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| path.display().to_string());

    // 读 + parse 活配置 TOML。读/解析失败 → 502（配置源损坏；旧内核仍服务，与 reload fail-safe 同语义）。
    let raw = tokio::fs::read_to_string(path).await.map_err(|e| {
        AdminError::with_status(
            StatusCode::BAD_GATEWAY,
            format!("读取活配置 {config_path} 失败: {e}"),
        )
    })?;
    let doc: toml::Value = toml::from_str(&raw).map_err(|e| {
        AdminError::with_status(
            StatusCode::BAD_GATEWAY,
            format!("解析活配置 {config_path} 失败: {e}"),
        )
    })?;

    // 共享模型库热槽快照（含运行期 overlay）——上传 overlay 改价/补上下文后 live-models 即反映（免重启，
    // 与计费/预算同源）。装配失败（内置种子损坏）→ None，逐条回落默认能力（fail-open）。
    let resolver = state.capability_resolver();
    let mut models = parse_live_models(&doc, resolver.as_deref());
    // 注：Claude Desktop 3p 别名（claude- 前缀）不再过滤——Claude Desktop
    // 通过 /v1/models 发现模型，过滤会导致 "model not available" 错误。
    models.sort_by(|a, b| a.alias.cmp(&b.alias)); // 稳定字典序（TOML 表序不保证）。

    Ok(Json(LiveModelsResponse {
        configured: true,
        config_path: Some(config_path),
        kernel_status,
        count: models.len(),
        models,
    }))
}

// ================= 可用模型能力补全扫描（窗口自动建议 + 缺价建议，A 方案）=================
//
// `POST /admin/model-library/capability-scan`：扫当前活配置（live-models），对缺上下文 / 缺价的模型给出补全路径：
//   - 缺**上下文窗口** → 查 OpenRouter 在线归一目录（免鉴权、固定 URL、研究结论可靠）拿 `context_length` 作
//     **自动补全建议**，拼成可直接追加进 overlay 草稿的 `[[override]]` 片段（窗口错只影响显示 / beta 档位、
//     无计费风险，故可自动填）。
//   - 缺**价** → 同一份 OpenRouter payload 里的 `pricing` 给出**建议价**（USD/1M），拼成 `[[price]]` 片段。
//     **仅建议、绝不自动生效**：OpenRouter 是归一目录、非原厂官网刊例价，落地仍须人工逐条核对官网价
//     （国产人民币口径模型尤不可直接采用 USD 建议），且必经 superadmin dry-run + 乐观并发上传闸。
// 只读发现（operator+，PlatformOnly）：**不写盘、不热换**——应用窗口建议 / 补价都仍走现成 overlay PUT（superadmin，
// dry-run 六栏 diff + 版本回滚 + 乐观并发），即一把安全闸落地、热加载免重建。fail-open：OpenRouter 拉不到 → 无窗口
// 建议（缺口照列）、不阻断扫描。承上设计见 [`get_live_models`]（同源活配置）+ overlay 段（同款落地通道）。

/// 缺价模型的 OpenRouter 建议价（USD、每百万 token）。仅建议——绝不自动生效，须人工核对官网刊例价后经 overlay 上传。
#[derive(Debug, Serialize)]
pub struct SuggestedPrice {
    /// 恒 "usd"（OpenRouter 报价币种）。国产人民币口径模型不应直接采用。
    pub currency: String,
    pub input: f64,
    pub output: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<f64>,
    /// 建议来源（恒 "openrouter"）。
    pub source: String,
}

/// 一条「可用模型」的能力缺口 + 自动发现的补全建议（[`scan_live_model_capabilities`] 出参元素）。
#[derive(Debug, Serialize)]
pub struct LiveModelCapabilityGap {
    /// 客户端调用名（TZ 别名）。
    pub alias: String,
    /// 主 provider（`routing[0]` 命中，否则首个声明的）—— = overlay / 计费查价键。
    pub provider_key: String,
    /// 出栈上游真实模型名（查 OpenRouter / 作 overlay model_id 键）。
    pub upstream_model: String,
    /// 缺上下文窗口（`capability.context_window` 为空）。
    pub missing_context: bool,
    /// 缺价（`capability.pricing` 为空）。
    pub missing_price: bool,
    /// OpenRouter 在线目录查到的上下文窗口建议（仅缺窗口且命中时有值；可自动填、无计费风险）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggested_context: Option<u32>,
    /// OpenRouter 建议价（仅缺价且命中且 input/output 均 >0 时有值；人工核对后经 overlay 落地）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggested_price: Option<SuggestedPrice>,
    /// 给管理员的说明（建议来源 / 待办性质）。
    pub note: String,
}

/// `POST /admin/model-library/capability-scan` 出参：可用模型能力补全扫描结果。
#[derive(Debug, Serialize)]
pub struct CapabilityScanResponse {
    /// 是否配了活配置源（`FFLOCORE_TZ_CONFIG`）。`false` → 无可扫描。
    pub configured: bool,
    /// 扫描的可用模型总数。
    pub scanned: usize,
    /// 有缺口（缺窗口或缺价）的模型；无缺口的不列。
    pub gaps: Vec<LiveModelCapabilityGap>,
    /// 其中可自动补窗口（OpenRouter 命中）的条数。
    pub context_fillable: usize,
    /// 其中缺价（需人工确认刊例价）的条数。
    pub price_gap_count: usize,
    /// 其中拿到 OpenRouter 建议价的缺价条数（≤ `price_gap_count`；其余仍须人工查官网）。
    pub price_fillable: usize,
    /// 把所有「可自动补窗口」建议拼成的 overlay `[[override]]` 片段——superadmin 追加进 overlay 草稿、
    /// 走现成 dry-run + 上传即生效（热加载免重建）。无可补窗口 → 空串。
    pub context_overlay_fragment: String,
    /// 把所有 OpenRouter 建议价拼成的 overlay `[[price]]` 片段（USD/1M）——同款走 overlay 草稿 dry-run + 上传。
    /// **非原厂官网刊例价**：上传前须逐条人工核对。无建议 → 空串。
    pub price_overlay_fragment: String,
    /// 给管理员的总览说明。
    pub note: String,
}

/// f64 → TOML 浮点字面量。overlay 价字段是 f64、TOML 裸整数会被拒 → 整数补 `.0`（同前端 `tomlFloat` 口径）。
fn toml_float(v: f64) -> String {
    if v.fract() == 0.0 {
        format!("{v:.1}")
    } else {
        format!("{v}")
    }
}

/// 扫描核心（纯函数，无 IO / AppState / 墙钟——`today` 由调用方注入保可测性）：从已富集的可用模型 +
/// OpenRouter 目录算缺口 + 窗口建议 + 建议价 + 两份 overlay 片段。
fn compute_live_capability_gaps(
    models: &[LiveModelEntry],
    catalog: &fflocore_discovery::OpenRouterCatalog,
    today: &str,
) -> CapabilityScanResponse {
    let mut gaps = Vec::new();
    let mut fragments: Vec<String> = Vec::new();
    let mut price_fragments: Vec<String> = Vec::new();
    let mut context_fillable = 0usize;
    let mut price_gap_count = 0usize;
    let mut price_fillable = 0usize;

    for m in models {
        let missing_context = m.capability.context_window.is_none();
        let missing_price = m.capability.pricing.is_none();
        if !missing_context && !missing_price {
            continue;
        }
        // 主 provider + 上游模型名：同 parse_live_models 富集口径（routing[0] 命中，否则首个声明的）。
        let primary = m
            .routing
            .first()
            .and_then(|n| m.providers.iter().find(|p| &p.name == n))
            .or_else(|| m.providers.first());
        let provider_key = primary.map(|p| p.name.clone()).unwrap_or_default();
        let upstream_model = primary
            .map(|p| p.upstream_model.clone())
            .unwrap_or_else(|| m.alias.clone());

        // 仅缺窗口时查 OpenRouter 拿建议。
        let suggested_context = if missing_context {
            catalog
                .caps_for(&upstream_model)
                .and_then(|c| c.context_window)
        } else {
            None
        };
        // 缺价时同查 OpenRouter 的 pricing 作**建议**（不自动生效：价进计费，须人工核对官网刊例价后经 overlay 上传）。
        // 判据 = input/output 均 **>0**：0/0 是 free 路由或未定价，臆造 0 价会 0 计费，宁缺勿错。
        let suggested_price = if missing_price {
            catalog.caps_for(&upstream_model).and_then(|c| {
                match (c.price_input, c.price_output) {
                    (Some(i), Some(o)) if i > 0.0 && o > 0.0 => Some(SuggestedPrice {
                        currency: "usd".to_string(),
                        input: i,
                        output: o,
                        // 缓存价同样仅 >0 才带（0 = 未定价，带上会把缓存读写按 0 计）。
                        cache_read: c.price_cache_read.filter(|v| *v > 0.0),
                        cache_write: c.price_cache_write.filter(|v| *v > 0.0),
                        source: "openrouter".to_string(),
                    }),
                    _ => None,
                }
            })
        } else {
            None
        };
        if missing_price {
            price_gap_count += 1;
        }
        if let Some(sp) = &suggested_price {
            price_fillable += 1;
            // **具名 provider 键**（不用空键：空键会被同名假别名命中，#467 教训）；provider_key 恰为空串时
            // 照写 `provider = ""` 即空键兜底语义。
            let mut block = format!(
                "# {alias}：OpenRouter 建议价（USD/1M token，非原厂官网刊例价）——上传前必须人工核对官网价；\
                 国产人民币口径模型勿直接采用\n\
                 [[price]]\nprovider = \"{provider}\"\nmodel = \"{model}\"\ncurrency = \"usd\"\n\
                 as_of = \"{today}\"\nsource_url = \"https://openrouter.ai/api/v1/models\"\n\
                 input = {input}\noutput = {output}",
                alias = m.alias,
                provider = provider_key,
                model = upstream_model,
                today = today,
                input = toml_float(sp.input),
                output = toml_float(sp.output),
            );
            if let Some(cr) = sp.cache_read {
                block.push_str(&format!("\ncache_read = {}", toml_float(cr)));
            }
            if let Some(cw) = sp.cache_write {
                block.push_str(&format!("\ncache_write = {}", toml_float(cw)));
            }
            price_fragments.push(block);
        }
        if let Some(cw) = suggested_context {
            context_fillable += 1;
            // 空 provider 键兜底：对经中转 / 多渠道轮转的 live-model 也生效（同既有日期快照 context override 口径）。
            fragments.push(format!(
                "# {alias}：OpenRouter 在线目录补上下文窗口建议（人工核对后上传生效）\n\
                 [[override]]\nprovider_id = \"\"\nmodel_id = \"{model}\"\ncontext_window = {cw}",
                alias = m.alias,
                model = upstream_model,
            ));
        }

        // 窗口 / 价两半各自成句后拼接（既有文案原样保留，仅在有建议价时替换价那半）。
        let mut parts: Vec<String> = Vec::new();
        if missing_context {
            parts.push(
                if suggested_context.is_some() {
                    "缺窗口（已得 OpenRouter 建议）"
                } else {
                    "缺窗口（OpenRouter 未命中，需人工补）"
                }
                .to_string(),
            );
        }
        if missing_price {
            parts.push(match &suggested_price {
                Some(sp) => format!(
                    "缺价（OpenRouter 建议 ${input}/${output} /1M，人工核对官网后经 overlay 上传）",
                    input = toml_float(sp.input),
                    output = toml_float(sp.output),
                ),
                None => "缺价（待人工确认官网刊例价）".to_string(),
            });
        }
        let note = parts.join(" + ");

        gaps.push(LiveModelCapabilityGap {
            alias: m.alias.clone(),
            provider_key,
            upstream_model,
            missing_context,
            missing_price,
            suggested_context,
            suggested_price,
            note,
        });
    }

    let context_overlay_fragment = fragments.join("\n\n");
    let price_overlay_fragment = price_fragments.join("\n\n");
    let note = format!(
        "扫描 {scanned} 个可用模型，{gap} 条有缺口：{fill} 条可自动补窗口（OpenRouter 建议，已生成 overlay \
         片段，superadmin 追加进 overlay 草稿 dry-run 后上传即生效），{price} 条缺价（价进计费、绝不臆造，\
         请在 overlay 改价表单填官网刊例价后上传）；其中 {price_fill} 条已有 OpenRouter 建议价（USD/1M，\
         非原厂官网刊例价，须逐条人工核对后再上传）。",
        scanned = models.len(),
        gap = gaps.len(),
        fill = context_fillable,
        price = price_gap_count,
        price_fill = price_fillable,
    );

    CapabilityScanResponse {
        configured: true,
        scanned: models.len(),
        gaps,
        context_fillable,
        price_gap_count,
        price_fillable,
        context_overlay_fragment,
        price_overlay_fragment,
        note,
    }
}

/// `POST /admin/model-library/capability-scan`：扫可用模型补全缺口（operator+，PlatformOnly，只读发现）。
///
/// 未配 `FFLOCORE_TZ_CONFIG` → `configured=false` + 空集；配了但文件读 / 解析失败 → 502（同 live-models 语义）。
/// 拉 OpenRouter 在线目录 fail-open（拉不到 → 无窗口建议 / 无建议价、不阻断）。
pub async fn scan_live_model_capabilities(
    State(state): State<AppState>,
) -> Result<Json<CapabilityScanResponse>, AdminError> {
    let Some(path) = state.tz_config_path() else {
        return Ok(Json(CapabilityScanResponse {
            configured: false,
            scanned: 0,
            gaps: Vec::new(),
            context_fillable: 0,
            price_gap_count: 0,
            price_fillable: 0,
            context_overlay_fragment: String::new(),
            price_overlay_fragment: String::new(),
            note: "未配 FFLOCORE_TZ_CONFIG，无活配置可扫描。".to_string(),
        }));
    };
    let raw = tokio::fs::read_to_string(path).await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("读取活配置失败: {e}"))
    })?;
    let doc: toml::Value = toml::from_str(&raw).map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("解析活配置失败: {e}"))
    })?;
    // 共享热槽 resolver（含 overlay）富集——上传过的 overlay 已补的窗口 / 价不再算缺口。
    let resolver = state.capability_resolver();
    let models = parse_live_models(&doc, resolver.as_deref());

    // 拉 OpenRouter 在线归一目录（免鉴权、固定 URL 无 SSRF 面）；fail-open：失败 → 空目录、无窗口建议。
    let catalog = match fflocore_discovery::EndpointProber::new() {
        Ok(prober) => fflocore_discovery::OpenRouterCatalog::fetch(prober.client()).await,
        Err(_) => fflocore_discovery::OpenRouterCatalog::default(),
    };

    // 建议价片段的 as_of 用今天（录价日期须可追溯；纯函数不摸墙钟，日期由此处注入）。
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    Ok(Json(compute_live_capability_gaps(
        &models, &catalog, &today,
    )))
}

// ================= 模型库 overlay：运行期价表/上下文覆盖（导出/上传，免重建热换）=================
//
// 把编译期内嵌的价表（native_prices.cn.toml）+ override（overrides.toml）从「改价须 cargo build + 重启」
// 变成运行期可热加载叠加层：`GET` 导出当前 overlay 供下载编辑，`PUT` 上传校验后原子写盘 + 重建 resolver +
// 热换（计费 sink / 预算闸 / 展示三处共享同一 ArcSwap，一次换全见）。overlay 文件路径 = env
// `FFLOCORE_MODEL_LIBRARY_OVERLAY`（运行期可写 TOML）。

/// 上传时引导填写的空 overlay 模板（文件不存在时导出此模板）。
/// overlay 内容的版本指纹（SHA-256 前 8 字节 hex，16 字符）——乐观并发用：`GET` 返回，`PUT` 回带
/// `expected_version`，若期间被他人改（在盘内容变）则不符 → 409，杜绝「替换式裸写覆盖他人变更」。
/// 纯内容派生（同内容跨重启稳定），空内容也有确定指纹。
fn overlay_version(content: &str) -> String {
    let digest = Sha256::digest(content.as_bytes());
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

const OVERLAY_TEMPLATE: &str = r#"# FFLOCore 模型库 overlay —— 运行期可热加载的价表 + 能力/上下文覆盖。
# 上传（PUT /admin/model-library/overlay）后免重建网关即对计费 / 预算闸 / 展示同步生效。
#
# [[price]]：原厂官网刊例价。currency + source_url + as_of 必填（计费基准须可追溯）。
#   provider="" = 空键兜底（中转站单 provider 接入、provider 名 ≠ 厂商 slug 也按模型名命中）。
#
# [[price]]
# provider = ""
# model = "your-model-alias"
# currency = "cny"
# as_of = "2026-06-28"
# source_url = "https://provider.example.com/pricing"
# input = 8.0
# output = 28.0
#
# [[override]]：能力/上下文覆盖（context_window / max_output / modalities_in / modalities_out / vision / tools / reasoning 等）。
#   带 pricing 子表时，其 currency + source_url + as_of 同样必填。
#
# [[override]]
# provider_id = ""
# model_id = "your-model-alias"
# context_window = 1000000
# max_output = 65536
"#;

/// `GET /admin/model-library/overlay` 出参：当前运行期 overlay 文件原文 + 元信息。
#[derive(Debug, Serialize)]
pub struct OverlayExportResponse {
    /// 是否配了 overlay 文件路径（`FFLOCORE_MODEL_LIBRARY_OVERLAY`）。`false` → content 为模板、path None、
    /// 上传端点会 409（须先设该 env 指向可写 TOML 并重启）。
    pub configured: bool,
    /// overlay 文件路径（仅路径，无凭证）；未配为 `None`。
    pub path: Option<String>,
    /// 当前 overlay TOML 全文（文件不存在 → 空模板，供首次填写）。
    pub content: String,
    /// 当前 content 解析出的条目数（0 = 空 overlay，纯内置）。
    pub price_count: usize,
    pub override_count: usize,
    /// 当前 content 的版本指纹（乐观并发）：上传时回带为 `expected_version`，若期间被他人改则 409。
    pub version: String,
}

/// `GET /admin/model-library/overlay`：导出当前运行期模型库 overlay 文件原文（TOML），供运维下载 → 本地
/// 编辑（改价 / 补上下文 / 接新中转站模型）→ 经 `PUT` 重新上传。Operate tier（operator+）只读。
pub async fn export_model_library_overlay() -> Json<OverlayExportResponse> {
    let path = crate::state::model_library_overlay_path();
    let (configured, path_str, on_disk) = match &path {
        // 真实在盘内容（不存在/读失败 → `None`）。版本指纹按它算，与 PUT 的 current_version 同口径，
        // 避免「GET 拿模板版 vs PUT 算空版」误判冲突。
        Some(p) => (
            true,
            Some(p.display().to_string()),
            tokio::fs::read_to_string(p).await.ok(),
        ),
        None => (false, None, None),
    };
    let version = overlay_version(on_disk.as_deref().unwrap_or(""));
    // 展示内容：在盘有则原文，无则空模板（供首次填写）。
    let content = on_disk.unwrap_or_else(|| OVERLAY_TEMPLATE.to_string());
    let (price_count, override_count) =
        fflocore_discovery::ModelLibraryOverlay::from_toml_str(&content)
            .map(|o| (o.price_count(), o.override_count()))
            .unwrap_or((0, 0));
    Json(OverlayExportResponse {
        configured,
        path: path_str,
        content,
        price_count,
        override_count,
        version,
    })
}

/// `PUT /admin/model-library/overlay` 入参：完整 overlay TOML 文本（**替换式**，非增量）。
#[derive(Debug, Deserialize)]
pub struct UploadOverlayRequest {
    /// overlay TOML 全文（含 `[[price]]` / `[[override]]` 两段）。空串/纯注释 = 清空 overlay（回退纯内置）。
    pub content: String,
    /// 乐观并发（G1）：上次 `GET` 拿到的 `version`。给出且与当前在盘不符 → 409（有人已改，先重新导出合并）。
    /// 省略且当前 overlay 非空 → 428（默认安全，拒绝盲覆盖；除非显式 `force`）。
    #[serde(default)]
    pub expected_version: Option<String>,
    /// 显式越闸（G1）：未带 `expected_version` 时强行盲写已有非空 overlay（明知会覆盖、放弃并发保护）。
    /// 默认 `false`——非空 overlay 不带版本即 428。仅供「我清楚在做什么」的脚本式覆盖。
    #[serde(default)]
    pub force: bool,
    /// 试运行（G2）：只校验 + 返回 `diff`（新增/改/**删**），**不写盘、不热换、不审计**。供上传前预览
    /// 影响——尤其「删除」栏，揪出「基于陈旧导出编辑导致静默删条目」。
    #[serde(default)]
    pub dry_run: bool,
}

/// `PUT /admin/model-library/overlay` 出参：生效后的条目计数 + 落盘路径 + 版本 + 变更预览。
#[derive(Debug, Serialize)]
pub struct UploadOverlayResponse {
    /// 是否已真正落盘热换（`false` = `dry_run` 预览，未改任何状态）。
    pub applied: bool,
    pub price_count: usize,
    pub override_count: usize,
    pub path: String,
    /// 生效后的版本指纹（`dry_run` 时 = 当前在盘版本，未变）。下次上传回带此值做乐观并发。
    pub version: String,
    /// 相对当前在盘 overlay 的条目级变更（新增/改/删）。`dry_run` 与真实上传都返回，供二次确认。
    pub diff: fflocore_discovery::OverlayDiff,
}

/// `PUT /admin/model-library/overlay`：上传运行期模型库 overlay（校验 → 原子写 → 重建 resolver → 热换 →
/// 审计）。**Admin tier（superadmin only）**：改计费基准是强权。改价 / 补上下文 / 接新中转站模型免重建
/// 网关即对**计费 + 预算闸 F10 + 展示**同步生效。
pub async fn put_model_library_overlay(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Json(req): Json<UploadOverlayRequest>,
) -> Result<Json<UploadOverlayResponse>, AdminError> {
    let dry_run = req.dry_run;
    let result = put_model_library_overlay_inner(&state, &req).await;
    // dry_run 是只读预览 → 不写审计；真实上传（含失败/冲突）才记入 append-only 审计。
    if !dry_run {
        let audit_result = match &result {
            Ok(_) => AuditResult::Ok,
            Err(e) => AuditResult::Error(e.message.clone()),
        };
        let target = result.as_ref().ok().map(|r| {
            format!(
                "prices={} overrides={} version={} path={}",
                r.price_count, r.override_count, r.version, r.path
            )
        });
        audit_admin_action(
            &state,
            "model_library.overlay_upload",
            target,
            audit_result,
            actor.as_str(),
        )
        .await;
    }
    result.map(Json)
}

async fn put_model_library_overlay_inner(
    state: &AppState,
    req: &UploadOverlayRequest,
) -> Result<UploadOverlayResponse, AdminError> {
    // 配置写串行锁：从读当前 → 校验 → 版本比对 → atomic_write + 热换全程持锁（与 retention/genmedia 写端点
    // 同口径，堵 RMW 竞态；乐观并发 version 比对也在锁内，杜绝「比对后写入前被插队」的 TOCTOU）。
    let _cfg_guard = CONFIG_WRITE_LOCK.lock().await;
    // ① 未配文件路径 → 409（无可写 overlay 文件）。
    let Some(path) = crate::state::model_library_overlay_path() else {
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "网关未配置 FFLOCORE_MODEL_LIBRARY_OVERLAY,无可写 overlay 文件;请设该 env 指向可写 TOML 并重启一次再用。"
                .to_string(),
        ));
    };
    // ② 读当前在盘内容（不存在 = 空）→ 版本指纹 + diff 基线。
    let current_content = match tokio::fs::read_to_string(&path).await {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            return Err(AdminError::with_status(
                StatusCode::BAD_GATEWAY,
                format!("读取当前 overlay 文件失败(无法做版本比对): {e}"),
            ));
        }
    };
    let current_version = overlay_version(&current_content);
    // 当前在盘解析（理论恒由本端点写入、必可解析；万一被手改坏 → 视为空，diff 不误报删除）。
    let current_overlay = fflocore_discovery::ModelLibraryOverlay::from_toml_str(&current_content)
        .unwrap_or_default();
    // ③ 格式校验：拟上传能解析为 overlay（[[price]] + [[override]] 两段）。
    let new_overlay = fflocore_discovery::ModelLibraryOverlay::from_toml_str(&req.content)
        .map_err(|e| {
            AdminError::with_status(
                StatusCode::BAD_REQUEST,
                format!("overlay TOML 解析失败: {e}"),
            )
        })?;
    // ④ 语义校验：每条价（含 override 内嵌 pricing）须带 currency + source_url + as_of（计费基准可追溯）。
    validate_overlay_content(&req.content)?;
    let price_count = new_overlay.price_count();
    let override_count = new_overlay.override_count();
    // ⑤ 条目级 diff（相对当前在盘）——dry_run 与真实上传都回，供二次确认（尤其删除栏）。
    let diff = current_overlay.diff(&new_overlay);

    // ⑥ dry_run（G2）：到此为止——只回 diff + 当前版本，不写盘、不热换。
    if req.dry_run {
        return Ok(UploadOverlayResponse {
            applied: false,
            price_count,
            override_count,
            path: path.display().to_string(),
            version: current_version,
            diff,
        });
    }

    // ⑦ 乐观并发 G1（默认安全）：
    //   · 给了 expected_version 且不符当前在盘 → 409（期间被他人改，拒绝覆盖；force 不豁免显式条件请求）。
    //   · 没给 expected_version 且当前 overlay 非空 且未 force → 428（拒绝盲覆盖已有数据，须带版本或显式越闸）。
    //   · 否则放行：版本匹配 / 当前为空（首次写）/ force=true。
    match req.expected_version.as_deref() {
        Some(expected) if expected != current_version => {
            return Err(AdminError::with_status(
                StatusCode::CONFLICT,
                format!(
                    "overlay 已被他人修改:当前在盘版本 {current_version},你基于 {expected}。\
                     请重新 GET 导出最新内容、合并你的改动后再上传,以免覆盖他人变更。"
                ),
            ));
        }
        None if !current_overlay.is_empty() && !req.force => {
            return Err(AdminError::with_status(
                StatusCode::PRECONDITION_REQUIRED,
                format!(
                    "当前 overlay 非空(版本 {current_version})却未带 expected_version,盲写会覆盖已有内容。\
                     请先 GET 取 version 回带 expected_version(推荐),或显式 force=true 越闸盲写。"
                ),
            ));
        }
        _ => {}
    }

    // ⑧⑨ 快照当前(写盘前,供 G4 回滚)→ 原子写盘 → 重建 resolver 原子热换 → 剪枝历史。
    // 与回滚走同一 `apply_overlay_write` 尾段(计费 sink / 预算闸 / 展示三处共享,一次换全见;免重启)。
    apply_overlay_write(state, &path, &current_content, &req.content, new_overlay).await?;
    Ok(UploadOverlayResponse {
        applied: true,
        price_count,
        override_count,
        path: path.display().to_string(),
        version: overlay_version(&req.content),
        diff,
    })
}

// ───────────────────────── G4：overlay 版本历史 + 一键回滚 ─────────────────────────
//
// 每次成功写盘**前**把「当前(即将被替换)内容」快照进 overlay 文件旁的兄弟目录 `<path>.history/`,
// 供运维一键回滚到任一历史版本。快照/剪枝全程 **fail-soft**(失败只 warn、绝不挡改价主链路——历史是便利,
// 非正确性);保留最近 [`OVERLAY_HISTORY_LIMIT`] 版,超出剪枝最旧;按 version 去重(同内容不堆重复版本)。

/// overlay 历史快照保留版本数(最近 N 版;超出剪枝最旧)。
const OVERLAY_HISTORY_LIMIT: usize = 20;

/// overlay 历史快照目录:overlay 文件旁的兄弟目录 `<path>.history/`。
fn overlay_history_dir(path: &std::path::Path) -> std::path::PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".history");
    std::path::PathBuf::from(s)
}

/// 解析历史快照文件名 `<unix_millis>-<version>.toml` → (millis, version)。不符格式 → `None`(忽略目录杂物)。
fn parse_overlay_history_name(name: &str) -> Option<(u64, String)> {
    let stem = name.strip_suffix(".toml")?;
    let (millis_str, version) = stem.split_once('-')?;
    let millis: u64 = millis_str.parse().ok()?;
    if version.is_empty() {
        return None;
    }
    Some((millis, version.to_string()))
}

/// unix 毫秒 → ISO-8601 UTC 字符串(展示用;越界 → 空串)。
fn overlay_iso_millis(millis: u64) -> String {
    chrono::DateTime::from_timestamp_millis(millis as i64)
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_default()
}

/// 历史目录里是否已有该 version 的快照(去重用)。读失败/不存在 → `false`。
async fn overlay_history_has_version(dir: &std::path::Path, version: &str) -> bool {
    let suffix = format!("-{version}.toml");
    let Ok(mut rd) = tokio::fs::read_dir(dir).await else {
        return false;
    };
    while let Ok(Some(ent)) = rd.next_entry().await {
        if ent.file_name().to_string_lossy().ends_with(&suffix) {
            return true;
        }
    }
    false
}

/// 把当前在盘 overlay 内容快照进历史目录(**写盘前**调用)。文件名 `<unix_millis>-<version>.toml`。
/// **fail-soft**:任何失败只 warn、绝不上抛。空内容不快照(回退纯内置无须留存)。同 version 已存则跳过(去重)。
async fn snapshot_overlay_history(path: &std::path::Path, content: &str) {
    if content.trim().is_empty() {
        return;
    }
    let dir = overlay_history_dir(path);
    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
        tracing::warn!(error = %e, "overlay 历史目录创建失败,跳过快照(不影响上传)");
        return;
    }
    let version = overlay_version(content);
    if overlay_history_has_version(&dir, &version).await {
        return; // 同内容已快照过,不堆重复版本(回滚来回切时尤甚)。
    }
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let file = dir.join(format!("{millis}-{version}.toml"));
    if let Err(e) = tokio::fs::write(&file, content).await {
        tracing::warn!(error = %e, "overlay 历史快照写入失败(不影响上传)");
    }
}

/// 剪枝历史快照,只留最近 `limit` 版(按时间倒序后删多余最旧)。**fail-soft**:删失败只 warn。
async fn prune_overlay_history(path: &std::path::Path, limit: usize) {
    let dir = overlay_history_dir(path);
    let Ok(mut rd) = tokio::fs::read_dir(&dir).await else {
        return;
    };
    let mut files: Vec<(u64, std::path::PathBuf)> = Vec::new();
    while let Ok(Some(ent)) = rd.next_entry().await {
        let name = ent.file_name().to_string_lossy().into_owned();
        if let Some((millis, _)) = parse_overlay_history_name(&name) {
            files.push((millis, ent.path()));
        }
    }
    if files.len() <= limit {
        return;
    }
    files.sort_by(|a, b| b.0.cmp(&a.0)); // 新→旧
    for (_, p) in files.into_iter().skip(limit) {
        if let Err(e) = tokio::fs::remove_file(&p).await {
            tracing::warn!(error = %e, "overlay 历史快照剪枝删除失败");
        }
    }
}

/// 按 version 读历史快照内容(回滚用)。无 → `None`。
async fn read_overlay_history_content(path: &std::path::Path, version: &str) -> Option<String> {
    let dir = overlay_history_dir(path);
    let suffix = format!("-{version}.toml");
    let mut rd = tokio::fs::read_dir(&dir).await.ok()?;
    while let Ok(Some(ent)) = rd.next_entry().await {
        if ent.file_name().to_string_lossy().ends_with(&suffix) {
            return tokio::fs::read_to_string(ent.path()).await.ok();
        }
    }
    None
}

/// 写盘 + 热换 overlay 的共享尾段(PUT 过 G1 闸后 / 回滚取到历史内容后 都走这):
/// 写盘前快照当前(供回滚)→ 原子写新内容 → 重建 resolver 原子热换 → 剪枝历史。
/// 快照/剪枝 fail-soft(不挡主链路);写盘/热换失败照常上抛(语义同改前)。
async fn apply_overlay_write(
    state: &AppState,
    path: &std::path::Path,
    current_content: &str,
    new_content: &str,
    new_overlay: fflocore_discovery::ModelLibraryOverlay,
) -> Result<(), AdminError> {
    snapshot_overlay_history(path, current_content).await;
    atomic_write_config(path, new_content).await.map_err(|e| {
        AdminError::with_status(
            StatusCode::BAD_GATEWAY,
            format!("写入 overlay 文件失败: {e}"),
        )
    })?;
    state
        .swap_model_library(new_overlay)
        .await
        .map_err(|e| match e {
            crate::state::ModelLibrarySwapError::NotConfigured => AdminError::with_status(
                StatusCode::CONFLICT,
                "网关未装模型库 resolver(内置种子损坏),无法热换;overlay 已写盘,重启后生效。"
                    .to_string(),
            ),
            crate::state::ModelLibrarySwapError::Build(m) => AdminError::with_status(
                StatusCode::BAD_GATEWAY,
                format!("重建模型库 resolver 失败(overlay 已写盘,重启后生效): {m}"),
            ),
        })?;
    prune_overlay_history(path, OVERLAY_HISTORY_LIMIT).await;
    Ok(())
}

/// overlay 历史一条快照的元信息(API 形态)。
#[derive(Debug, Serialize)]
pub struct OverlayHistoryEntry {
    /// 内容版本指纹(= 回滚目标键;与 GET overlay 的 `version` 同口径)。
    pub version: String,
    /// 快照保存时间(unix epoch 毫秒)。
    pub saved_at_ms: u64,
    /// 快照保存时间(ISO-8601 UTC,便于 curl/审计肉眼读)。
    pub saved_at: String,
    /// 该快照解析出的价/override 条目数(供回滚前核量级)。
    pub price_count: usize,
    pub override_count: usize,
}

/// 列出历史目录下全部合规快照,按时间倒序(最新在前)。读失败/目录不存在 → 空表(fail-soft)。
async fn list_overlay_history(path: &std::path::Path) -> Vec<OverlayHistoryEntry> {
    let dir = overlay_history_dir(path);
    let Ok(mut rd) = tokio::fs::read_dir(&dir).await else {
        return Vec::new();
    };
    let mut entries: Vec<OverlayHistoryEntry> = Vec::new();
    while let Ok(Some(ent)) = rd.next_entry().await {
        let name = ent.file_name().to_string_lossy().into_owned();
        let Some((millis, version)) = parse_overlay_history_name(&name) else {
            continue;
        };
        let content = tokio::fs::read_to_string(ent.path())
            .await
            .unwrap_or_default();
        let (price_count, override_count) =
            fflocore_discovery::ModelLibraryOverlay::from_toml_str(&content)
                .map(|o| (o.price_count(), o.override_count()))
                .unwrap_or((0, 0));
        entries.push(OverlayHistoryEntry {
            version,
            saved_at_ms: millis,
            saved_at: overlay_iso_millis(millis),
            price_count,
            override_count,
        });
    }
    entries.sort_by(|a, b| b.saved_at_ms.cmp(&a.saved_at_ms));
    entries
}

/// `GET /admin/model-library/overlay/history` 出参:overlay 历史版本列表 + 当前在盘版本。
#[derive(Debug, Serialize)]
pub struct OverlayHistoryResponse {
    /// 是否配了 overlay 文件路径(`FFLOCORE_MODEL_LIBRARY_OVERLAY`)。`false` → history 空。
    pub configured: bool,
    /// overlay 文件路径(仅路径,无凭证)；未配为 `None`。
    pub path: Option<String>,
    /// 当前在盘 overlay 版本(= 列表里哪条是"现在"的标记;回滚到它 = no-op)。
    pub current_version: String,
    /// 历史快照,最新在前。空 = 尚无历史(从未二次上传过或刚被清理)。
    pub history: Vec<OverlayHistoryEntry>,
}

/// `GET /admin/model-library/overlay/history`:列 overlay 历史版本快照(G4 回滚选择用)。Operate tier
/// (operator+)只读——与 overlay 导出同口径(计费基准数据,比裸目录敏感)。
pub async fn get_model_library_overlay_history() -> Json<OverlayHistoryResponse> {
    let Some(p) = crate::state::model_library_overlay_path() else {
        return Json(OverlayHistoryResponse {
            configured: false,
            path: None,
            current_version: overlay_version(""),
            history: Vec::new(),
        });
    };
    let current_content = tokio::fs::read_to_string(&p).await.unwrap_or_default();
    let history = list_overlay_history(&p).await;
    Json(OverlayHistoryResponse {
        configured: true,
        path: Some(p.display().to_string()),
        current_version: overlay_version(&current_content),
        history,
    })
}

/// `POST /admin/model-library/overlay/rollback` 入参:回滚到某历史版本。
#[derive(Debug, Deserialize)]
pub struct RollbackOverlayRequest {
    /// 目标历史版本指纹(`GET .../history` 列表里的 `version`)。
    pub version: String,
    /// 试运行:只回 diff 预览,不写盘/不热换/不审计(同 PUT `dry_run`)。
    #[serde(default)]
    pub dry_run: bool,
}

/// `POST /admin/model-library/overlay/rollback`:一键回滚 overlay 到历史某版本(G4)。**Admin tier
/// (superadmin only)**——改计费基准强权,同上传。读历史快照内容 → 复用上传同款 校验→diff→写→热换;
/// 回滚前也快照当前 → 回滚本身可逆。`dry_run` 只读预览。出参形态复用 [`UploadOverlayResponse`]。
pub async fn rollback_model_library_overlay(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Json(req): Json<RollbackOverlayRequest>,
) -> Result<Json<UploadOverlayResponse>, AdminError> {
    let dry_run = req.dry_run;
    let result = rollback_model_library_overlay_inner(&state, &req).await;
    // dry_run 只读预览不写审计;真实回滚(含失败)记入 append-only 审计。
    if !dry_run {
        let audit_result = match &result {
            Ok(_) => AuditResult::Ok,
            Err(e) => AuditResult::Error(e.message.clone()),
        };
        let target = result.as_ref().ok().map(|r| {
            format!(
                "rollback_to={} prices={} overrides={} path={}",
                r.version, r.price_count, r.override_count, r.path
            )
        });
        audit_admin_action(
            &state,
            "model_library.overlay_rollback",
            target,
            audit_result,
            actor.as_str(),
        )
        .await;
    }
    result.map(Json)
}

async fn rollback_model_library_overlay_inner(
    state: &AppState,
    req: &RollbackOverlayRequest,
) -> Result<UploadOverlayResponse, AdminError> {
    // 与上传同款配置写串行锁(读当前 → 校验 → 写 → 热换全程持锁,堵 RMW 竞态)。
    let _cfg_guard = CONFIG_WRITE_LOCK.lock().await;
    let Some(path) = crate::state::model_library_overlay_path() else {
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "网关未配置 FFLOCORE_MODEL_LIBRARY_OVERLAY,无可写 overlay 文件。".to_string(),
        ));
    };
    // ① 读目标历史快照内容(无 → 404:版本号有误 / 已被剪枝)。
    let Some(target_content) = read_overlay_history_content(&path, &req.version).await else {
        return Err(AdminError::with_status(
            StatusCode::NOT_FOUND,
            format!(
                "未找到 overlay 历史版本 {}(版本号有误或已被剪枝)。",
                req.version
            ),
        ));
    };
    // ② 读当前在盘(diff 基线 + 写盘前快照源)。
    let current_content = match tokio::fs::read_to_string(&path).await {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            return Err(AdminError::with_status(
                StatusCode::BAD_GATEWAY,
                format!("读取当前 overlay 文件失败: {e}"),
            ));
        }
    };
    let current_version = overlay_version(&current_content);
    let current_overlay = fflocore_discovery::ModelLibraryOverlay::from_toml_str(&current_content)
        .unwrap_or_default();
    // ③ 解析 + 语义校验目标(历史快照理论合规;万一旧版不满足当前校验 → 400,不静默把无来源价灌进计费)。
    let new_overlay = fflocore_discovery::ModelLibraryOverlay::from_toml_str(&target_content)
        .map_err(|e| {
            AdminError::with_status(
                StatusCode::BAD_REQUEST,
                format!("历史版本 TOML 解析失败: {e}"),
            )
        })?;
    validate_overlay_content(&target_content)?;
    let price_count = new_overlay.price_count();
    let override_count = new_overlay.override_count();
    let diff = current_overlay.diff(&new_overlay);

    // ④ dry_run:到此为止——只回 diff + 当前版本(未变),不写盘、不热换。
    if req.dry_run {
        return Ok(UploadOverlayResponse {
            applied: false,
            price_count,
            override_count,
            path: path.display().to_string(),
            version: current_version,
            diff,
        });
    }

    // ⑤ 快照当前 → 写目标内容 → 热换 → 剪枝(共享 apply 尾段)。
    apply_overlay_write(state, &path, &current_content, &target_content, new_overlay).await?;
    Ok(UploadOverlayResponse {
        applied: true,
        price_count,
        override_count,
        path: path.display().to_string(),
        version: overlay_version(&target_content),
        diff,
    })
}

/// 校验 overlay 内容的人工闸：每条 `[[price]]` + 每条带 `pricing` 子表的 `[[override]]` 必须显式给出
/// `currency` + `source_url` + `as_of`（计费基准数据的可追溯性要求，与内置 native_prices 录入口径一致——
/// 拒绝无来源/无日期的价进入计费）。缺任一 → 400。纯函数（可单测）。
fn validate_overlay_content(content: &str) -> Result<(), AdminError> {
    let doc: toml::Value = toml::from_str(content).map_err(|e| {
        AdminError::with_status(
            StatusCode::BAD_REQUEST,
            format!("overlay TOML 解析失败: {e}"),
        )
    })?;
    if let Some(prices) = doc.get("price").and_then(|v| v.as_array()) {
        for (i, p) in prices.iter().enumerate() {
            let label = overlay_price_label(p, i);
            for field in ["currency", "source_url", "as_of"] {
                require_overlay_field(p, field, &label)?;
            }
        }
    }
    if let Some(overrides) = doc.get("override").and_then(|v| v.as_array()) {
        for (i, o) in overrides.iter().enumerate() {
            // 仅当 override 带 pricing 子表时才要求来源（纯能力/上下文覆盖无需 source_url）。
            if let Some(pricing) = o.get("pricing") {
                let label = overlay_override_label(o, i);
                for field in ["currency", "source_url", "as_of"] {
                    require_overlay_field(pricing, field, &label)?;
                }
            }
        }
    }
    Ok(())
}

/// 校验 helper：要求 `tbl` 的 `field` 是非空字符串，否则 400。
fn require_overlay_field(tbl: &toml::Value, field: &str, label: &str) -> Result<(), AdminError> {
    match tbl.get(field).and_then(|v| v.as_str()) {
        Some(s) if !s.trim().is_empty() => Ok(()),
        _ => Err(AdminError::with_status(
            StatusCode::BAD_REQUEST,
            format!(
                "overlay {label} 缺必填字段 `{field}`(计费基准须可追溯:currency/source_url/as_of 全填)。"
            ),
        )),
    }
}

/// `[[price]]` 条目的人工可读标识（报错用）。
fn overlay_price_label(p: &toml::Value, i: usize) -> String {
    let provider = p.get("provider").and_then(|v| v.as_str()).unwrap_or("");
    let model = p.get("model").and_then(|v| v.as_str()).unwrap_or("?");
    format!("[[price]] #{i}({provider}/{model})")
}

/// `[[override]]` 条目的人工可读标识（报错用）。
fn overlay_override_label(o: &toml::Value, i: usize) -> String {
    let provider = o.get("provider_id").and_then(|v| v.as_str()).unwrap_or("");
    let model = o.get("model_id").and_then(|v| v.as_str()).unwrap_or("?");
    format!("[[override]] #{i}({provider}/{model})")
}

#[cfg(test)]
mod overlay_endpoint_tests {
    use super::*;

    /// 能力补全扫描核心：正确分类缺口（窗口/价）、仅缺窗口且 OpenRouter 命中时给建议并拼合法 overlay 片段、
    /// 缺价只列待办不自动填、信息全的不入缺口。
    #[test]
    fn capability_scan_classifies_gaps_and_builds_parseable_fragment() {
        fn entry(alias: &str, provider: &str, upstream: &str, cap: Capability) -> LiveModelEntry {
            LiveModelEntry {
                alias: alias.to_string(),
                routing: vec![provider.to_string()],
                providers: vec![LiveModelProvider {
                    name: provider.to_string(),
                    tz_type: "openai".to_string(),
                    upstream_model: upstream.to_string(),
                    api_key_slot: None,
                }],
                capability: cap,
                native_protocols: Vec::new(),
                native_variants: Vec::new(),
            }
        }
        let priced = || fflocore_discovery::Pricing {
            input: Some(1.0),
            output: Some(2.0),
            ..Default::default()
        };

        // OpenRouter 目录仅对 needs-window 有 context_length。
        let catalog = fflocore_discovery::OpenRouterCatalog::from_value(&serde_json::json!({
            "data": [{"id": "vendor/needs-window", "context_length": 262144}]
        }));

        let models = vec![
            // ① 信息全 → 不入缺口。
            entry(
                "complete",
                "qwen",
                "qwen-x",
                Capability {
                    context_window: Some(131072),
                    pricing: Some(priced()),
                    ..Capability::default()
                },
            ),
            // ② 缺窗口、OpenRouter 命中 → 可自动补 + 进片段。
            entry(
                "win-gap",
                "relay",
                "needs-window",
                Capability {
                    pricing: Some(priced()),
                    ..Capability::default()
                },
            ),
            // ③ 缺价 → 待办，不自动填（无建议）。
            entry(
                "price-gap",
                "qwen",
                "priced-elsewhere",
                Capability {
                    context_window: Some(200_000),
                    ..Capability::default()
                },
            ),
            // ④ 缺窗口但 OpenRouter 未命中 → 列缺口、无建议、不进片段。
            entry(
                "win-gap-nohit",
                "qwen",
                "unknown-model",
                Capability {
                    pricing: Some(priced()),
                    ..Capability::default()
                },
            ),
        ];

        let r = compute_live_capability_gaps(&models, &catalog, "2026-08-08");
        assert_eq!(r.scanned, 4);
        assert_eq!(r.gaps.len(), 3, "complete 不入缺口");
        assert_eq!(r.context_fillable, 1, "仅 needs-window 可自动补窗口");
        assert_eq!(r.price_gap_count, 1, "仅 price-gap 缺价");

        // 片段：含 needs-window 的空键 [[override]] + 建议窗口；不含未命中的。
        assert!(
            r.context_overlay_fragment
                .contains("model_id = \"needs-window\"")
        );
        assert!(
            r.context_overlay_fragment
                .contains("context_window = 262144")
        );
        assert!(r.context_overlay_fragment.contains("provider_id = \"\""));
        assert!(
            !r.context_overlay_fragment.contains("unknown-model"),
            "OpenRouter 未命中不进片段"
        );
        // 生成的片段须能被 overlay 解析（前端追加进草稿不会炸）。
        let parsed =
            fflocore_discovery::ModelLibraryOverlay::from_toml_str(&r.context_overlay_fragment)
                .expect("生成的 context overlay 片段应是合法 overlay TOML");
        assert_eq!(parsed.override_count(), 1);
        assert_eq!(parsed.price_count(), 0, "扫描只产窗口 override、不产价");

        // 缺价项：标 missing_price、无 suggested_context（不臆造价/窗口）。
        let pg = r.gaps.iter().find(|g| g.alias == "price-gap").unwrap();
        assert!(pg.missing_price && !pg.missing_context);
        assert_eq!(pg.suggested_context, None);
        // 自动补窗口项：带 suggested_context + 正确主 provider 键。
        let wg = r.gaps.iter().find(|g| g.alias == "win-gap").unwrap();
        assert_eq!(wg.suggested_context, Some(262_144));
        assert_eq!(wg.provider_key, "relay");
        assert_eq!(wg.upstream_model, "needs-window");
    }

    /// 缺价建议：OpenRouter 有正价 → 给建议 + 拼合法 `[[price]]` 片段（具名 provider 键、usd、注入的 as_of）；
    /// 零价 / 未命中 → 不建议（宁缺勿错，0 价会 0 计费）但仍列缺价待办；已有价的模型不产生建议。
    #[test]
    fn capability_scan_suggests_price_and_builds_parseable_price_fragment() {
        fn entry(alias: &str, provider: &str, upstream: &str, cap: Capability) -> LiveModelEntry {
            LiveModelEntry {
                alias: alias.to_string(),
                routing: vec![provider.to_string()],
                providers: vec![LiveModelProvider {
                    name: provider.to_string(),
                    tz_type: "openai".to_string(),
                    upstream_model: upstream.to_string(),
                    api_key_slot: None,
                }],
                capability: cap,
                native_protocols: Vec::new(),
                native_variants: Vec::new(),
            }
        }

        // OpenRouter 目录：正价一条（含 cache_read）、零价一条、有价但模型本身不缺价一条。
        let catalog = fflocore_discovery::OpenRouterCatalog::from_value(&serde_json::json!({
            "data": [
                {"id": "vendor/needs-price", "pricing": {
                    "prompt": "0.000003", "completion": "0.000015", "input_cache_read": "0.0000003"
                }},
                {"id": "vendor/free-model", "pricing": {"prompt": "0", "completion": "0"}},
                {"id": "vendor/already-priced", "pricing": {"prompt": "0.000009", "completion": "0.00009"}}
            ]
        }));

        let models = vec![
            // ① 缺价 + OpenRouter 有正价 → 建议 + 进片段。
            entry(
                "price-gap-hit",
                "relay",
                "needs-price",
                Capability {
                    context_window: Some(131_072),
                    ..Capability::default()
                },
            ),
            // ② 缺价但 OpenRouter 报 0/0（free 路由 / 未定价）→ 不建议，仍列待办。
            entry(
                "price-gap-zero",
                "qwen",
                "free-model",
                Capability {
                    context_window: Some(131_072),
                    ..Capability::default()
                },
            ),
            // ③ 缺价且 OpenRouter 未命中 → 不建议，仍列待办。
            entry(
                "price-gap-nohit",
                "qwen",
                "unknown-model",
                Capability {
                    context_window: Some(131_072),
                    ..Capability::default()
                },
            ),
            // ④ 已有价（只缺窗口）→ 即便 OpenRouter 有价也不产生建议价。
            entry(
                "priced-win-gap",
                "qwen",
                "already-priced",
                Capability {
                    pricing: Some(fflocore_discovery::Pricing {
                        input: Some(1.0),
                        output: Some(2.0),
                        ..Default::default()
                    }),
                    ..Capability::default()
                },
            ),
        ];

        let r = compute_live_capability_gaps(&models, &catalog, "2026-08-08");
        assert_eq!(r.price_gap_count, 3, "三条缺价（含零价 / 未命中）都列待办");
        assert_eq!(r.price_fillable, 1, "仅正价那条给建议");

        // 建议数值：per-token → USD/1M（3 / 15 / 0.3）；cache_write 无 → None。
        let hit = r.gaps.iter().find(|g| g.alias == "price-gap-hit").unwrap();
        let sp = hit.suggested_price.as_ref().expect("正价条目应有建议价");
        assert_eq!(sp.currency, "usd");
        assert_eq!(sp.input, 3.0);
        assert_eq!(sp.output, 15.0);
        assert_eq!(sp.cache_read, Some(0.3));
        assert_eq!(sp.cache_write, None, "无缓存写价 → 不臆造");
        assert_eq!(sp.source, "openrouter");
        assert!(
            hit.note.contains("OpenRouter 建议"),
            "note 应带建议信息：{}",
            hit.note
        );

        // 零价 / 未命中 / 已有价：均无建议价。
        for alias in ["price-gap-zero", "price-gap-nohit"] {
            let g = r.gaps.iter().find(|g| g.alias == alias).unwrap();
            assert!(g.missing_price, "{alias} 仍应列缺价待办");
            assert!(
                g.suggested_price.is_none(),
                "{alias} 不该有建议价（0 价会 0 计费 / 未命中不臆造）"
            );
            assert!(
                g.note.contains("待人工确认官网刊例价"),
                "{alias} 保持原文案"
            );
        }
        let pw = r.gaps.iter().find(|g| g.alias == "priced-win-gap").unwrap();
        assert!(
            !pw.missing_price && pw.suggested_price.is_none(),
            "已有价不产生建议"
        );

        // 片段：具名 provider 键（非空键，防同名假别名撞）+ usd + 注入的 as_of + 来源链接。
        let frag = &r.price_overlay_fragment;
        assert!(
            frag.contains("provider = \"relay\""),
            "应用具名 provider 键：{frag}"
        );
        assert!(frag.contains("model = \"needs-price\""));
        assert!(frag.contains("currency = \"usd\""));
        assert!(
            frag.contains("as_of = \"2026-08-08\""),
            "as_of 用注入的日期"
        );
        assert!(frag.contains("source_url = \"https://openrouter.ai/api/v1/models\""));
        // f64 字面量必带小数点（overlay 价字段是 f64，TOML 裸整数被拒）——钉死这条回归。
        assert!(frag.contains("input = 3.0"), "整数价须补 .0：{frag}");
        assert!(frag.contains("output = 15.0"));
        assert!(frag.contains("cache_read = 0.3"));
        assert!(!frag.contains("cache_write"), "无值字段不写出");
        assert!(!frag.contains("free-model") && !frag.contains("unknown-model"));

        // 生成的片段须能被 overlay 解析（前端一键带入草稿不会炸）+ 条数与建议数一致。
        let parsed = fflocore_discovery::ModelLibraryOverlay::from_toml_str(frag)
            .expect("生成的 price overlay 片段应是合法 overlay TOML");
        assert_eq!(parsed.price_count(), 1);
        assert_eq!(parsed.override_count(), 0, "缺价建议只产 [[price]]");
        // 必填三字段齐（currency/source_url/as_of），过得了上传侧人工闸。
        validate_overlay_content(frag).expect("建议片段应过 overlay 必填校验");
    }

    #[test]
    fn overlay_version_deterministic_and_content_sensitive() {
        // 同内容 → 同指纹（跨调用稳定，乐观并发可比）；改一字 → 不同指纹（能发现「期间被改」）。
        let a = "[[price]]\nprovider=\"p\"\nmodel=\"m\"\n";
        let b = "[[price]]\nprovider=\"p\"\nmodel=\"n\"\n";
        assert_eq!(overlay_version(a), overlay_version(a), "同内容指纹应稳定");
        assert_ne!(overlay_version(a), overlay_version(b), "异内容指纹应不同");
        // 空内容也有确定指纹（PUT 对「文件不存在=空」算 current_version 用）。
        assert_eq!(overlay_version(""), overlay_version(""));
        assert_eq!(
            overlay_version("").len(),
            16,
            "SHA-256 前 8 字节 = 16 hex 字符"
        );
    }

    #[test]
    fn validate_accepts_complete_price_entry() {
        let toml = r#"
[[price]]
provider = ""
model = "m"
currency = "cny"
as_of = "2026-06-28"
source_url = "https://x/p"
input = 8.0
output = 28.0
"#;
        assert!(validate_overlay_content(toml).is_ok());
    }

    #[test]
    fn validate_rejects_price_missing_currency() {
        // currency 在 NativePriceRow 有 serde default(cny)→ from_toml_str 不报；但语义校验要求显式给出
        // （计费基准须可追溯，避免默认 cny 误把 USD 价当人民币）。三必填字段各有独立用例。
        let toml = r#"
[[price]]
provider = ""
model = "m"
as_of = "2026-06-28"
source_url = "https://x/p"
input = 8.0
"#;
        let err = validate_overlay_content(toml).expect_err("缺 currency 应拒");
        assert!(
            err.message.contains("currency"),
            "报错应点名 currency: {}",
            err.message
        );
    }

    #[test]
    fn validate_rejects_price_missing_source_url() {
        let toml = r#"
[[price]]
provider = ""
model = "m"
currency = "cny"
as_of = "2026-06-28"
input = 8.0
"#;
        let err = validate_overlay_content(toml).expect_err("缺 source_url 应拒");
        assert!(
            err.message.contains("source_url"),
            "报错应点名 source_url: {}",
            err.message
        );
    }

    #[test]
    fn validate_rejects_price_missing_as_of() {
        let toml = r#"
[[price]]
provider = ""
model = "m"
currency = "cny"
source_url = "https://x/p"
input = 8.0
"#;
        let err = validate_overlay_content(toml).expect_err("缺 as_of 应拒");
        assert!(err.message.contains("as_of"));
    }

    #[test]
    fn validate_requires_source_on_override_pricing_but_not_plain_override() {
        // 纯能力/上下文 override 无需 source_url。
        let plain = r#"
[[override]]
provider_id = ""
model_id = "m"
context_window = 1000000
"#;
        assert!(
            validate_overlay_content(plain).is_ok(),
            "纯上下文 override 不需来源"
        );
        // 带 pricing 的 override 须有来源三字段。
        let priced = r#"
[[override]]
provider_id = ""
model_id = "m"
[override.pricing]
currency = "cny"
input = 8.0
"#;
        let err = validate_overlay_content(priced).expect_err("override pricing 缺来源应拒");
        assert!(err.message.contains("source_url") || err.message.contains("as_of"));
    }

    #[test]
    fn validate_accepts_empty_or_comment_only_overlay() {
        // 空/纯注释 = 清空 overlay（回退纯内置），合法。
        assert!(validate_overlay_content("").is_ok());
        assert!(validate_overlay_content("# just a comment\n").is_ok());
    }

    // ───────── G4：版本历史 / 回滚 ─────────

    #[test]
    fn parse_history_name_roundtrip_and_rejects_junk() {
        // 合规名 `<millis>-<version>.toml` → (millis, version)。
        assert_eq!(
            parse_overlay_history_name("1719600000000-600a467b7e8d1108.toml"),
            Some((1_719_600_000_000, "600a467b7e8d1108".to_string()))
        );
        // 非 .toml / 无 '-' / 毫秒非数字 / 空 version → None（忽略目录杂物，不当成历史项）。
        assert_eq!(parse_overlay_history_name("README.md"), None);
        assert_eq!(parse_overlay_history_name("1719600000000.toml"), None);
        assert_eq!(parse_overlay_history_name("notmillis-abc.toml"), None);
        assert_eq!(parse_overlay_history_name("1719600000000-.toml"), None);
    }

    #[test]
    fn iso_millis_formats_utc() {
        // 固定毫秒 → 稳定 ISO-8601 UTC（避免日期算术,用确定的秒/天偏移）。
        assert_eq!(overlay_iso_millis(0), "1970-01-01T00:00:00Z");
        assert_eq!(overlay_iso_millis(1000), "1970-01-01T00:00:01Z");
        assert_eq!(overlay_iso_millis(86_400_000), "1970-01-02T00:00:00Z");
    }

    #[test]
    fn history_dir_is_sibling_not_child() {
        // 历史目录必须是 overlay 文件的**兄弟**目录 `<path>.history`,不是它的**子**目录 `<path>/.history`
        // ——后者在 overlay 文件真实存在(生产常态)时 create_dir_all 会 ENOTDIR,快照静默失效。
        // 依赖 OsString::push 是「拼接(无分隔符)」(与 atomic_write_config 的 `.tmp` 同款);若有人误改成
        // PathBuf::push 会插入 '/' 变子目录 → 本测试即刻变红。
        let p = std::path::Path::new("/data/fflocore/overlay.toml");
        assert_eq!(
            overlay_history_dir(p),
            std::path::PathBuf::from("/data/fflocore/overlay.toml.history"),
            "history 目录应为兄弟 <path>.history,非子目录 <path>/.history"
        );
    }

    #[tokio::test]
    async fn history_snapshot_dedup_list_prune_roundtrip() {
        use std::sync::atomic::{AtomicU64, Ordering};
        // 进程内唯一临时目录（免 tempfile dev-dep；与 app.rs 同口径）。
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let uniq = format!(
            "{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let base = std::env::temp_dir().join(format!("fflocore-ovl-hist-{uniq}"));
        let _ = tokio::fs::remove_dir_all(&base).await;
        tokio::fs::create_dir_all(&base).await.unwrap();
        let overlay_path = base.join("overlay.toml");
        // 预先把 overlay 建成**真实文件**(生产常态)——确保历史目录是兄弟 `<path>.history` 而非子目录
        // `<path>/.history`(后者会因 overlay 是文件而 ENOTDIR,快照静默失效)。这一行覆盖该回归场景。
        tokio::fs::write(&overlay_path, "# live overlay file\n")
            .await
            .unwrap();

        // 快照非空内容 → 历史一条，version 与内容指纹一致。
        snapshot_overlay_history(&overlay_path, "A").await;
        let h = list_overlay_history(&overlay_path).await;
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].version, overlay_version("A"));

        // 同内容再快照 → 去重，仍 1 条（回滚来回切不堆重复版本）。
        snapshot_overlay_history(&overlay_path, "A").await;
        assert_eq!(list_overlay_history(&overlay_path).await.len(), 1);

        // 空/纯空白内容不快照（回退纯内置无须留存）。
        snapshot_overlay_history(&overlay_path, "   ").await;
        assert_eq!(list_overlay_history(&overlay_path).await.len(), 1);

        // 按 version 读回原内容；不存在的 version → None。
        assert_eq!(
            read_overlay_history_content(&overlay_path, &overlay_version("A"))
                .await
                .as_deref(),
            Some("A")
        );
        assert!(
            read_overlay_history_content(&overlay_path, "deadbeefdeadbeef")
                .await
                .is_none()
        );

        // 写满 limit+2 个不同版本后剪枝 → 只留最近 limit 版。
        for i in 0..(OVERLAY_HISTORY_LIMIT + 2) {
            snapshot_overlay_history(&overlay_path, &format!("v{i}")).await;
        }
        prune_overlay_history(&overlay_path, OVERLAY_HISTORY_LIMIT).await;
        assert_eq!(
            list_overlay_history(&overlay_path).await.len(),
            OVERLAY_HISTORY_LIMIT,
            "剪枝后只留最近 N 版"
        );

        tokio::fs::remove_dir_all(&base).await.unwrap();
    }
}

/// 纯函数：从 TZ 配置 doc 抽 `[models.*]` → `LiveModelEntry` 列表（可单测,无需 AppState/IO）。
/// 富集按主 provider（`routing[0]` 优先,否则首个 provider）查内置种子;无 resolver/无 provider → 默认空能力。
pub(crate) fn parse_live_models(
    doc: &toml::Value,
    resolver: Option<&Resolver>,
) -> Vec<LiveModelEntry> {
    let Some(models_tbl) = doc.get("models").and_then(|v| v.as_table()) else {
        return Vec::new();
    };
    let all: Vec<LiveModelEntry> = models_tbl
        .iter()
        .map(|(alias, mdef)| {
            let routing: Vec<String> = mdef
                .get("routing")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let providers: Vec<LiveModelProvider> = mdef
                .get("providers")
                .and_then(|v| v.as_table())
                .map(|t| {
                    t.iter()
                        .map(|(name, pdef)| LiveModelProvider {
                            name: name.clone(),
                            tz_type: pdef
                                .get("type")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                            upstream_model: pdef
                                .get("model_name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                            api_key_slot: parse_dynamic_slot(pdef.get("api_key_location")),
                        })
                        .collect()
                })
                .unwrap_or_default();

            // 主 provider：routing 首选命中的，否则首个声明的。
            let primary = routing
                .first()
                .and_then(|n| providers.iter().find(|p| &p.name == n))
                .or_else(|| providers.first());
            let capability = resolver
                .zip(primary)
                .map(|(r, p)| r.resolve(&p.name, &p.upstream_model).capability)
                .unwrap_or_default();

            LiveModelEntry {
                alias: alias.clone(),
                routing,
                providers,
                capability,
                native_protocols: Vec::new(),
                native_variants: Vec::new(),
            }
        })
        .collect();

    fold_native_variants(all)
}

/// 模型发现端点暴露的能力元数据子集（按主 provider 经 capability resolver 解析）。
/// 各字段独立：`None` = 解析不出（客户端保留旧值、绝不假报）；`Some(v)` 必 `v > 0`。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ModelCaps {
    /// 上下文窗口（→ OpenAI/Anthropic `context_window`、Gemini `inputTokenLimit`）。
    pub context_window: Option<u32>,
    /// 最大输出 token（→ Gemini `outputTokenLimit`）。
    pub max_output: Option<u32>,
}

/// 选某 alias 的主 provider：`routing` 里首个**已声明**的 provider，否则 `providers` 表首键
/// （与 [`parse_live_models`] 同口径），返回 `(provider 名, 该 alias 的 providers 表)` 供调用方免二次查表。
///
/// ⚠️ 兜底那支的「首键」不是「配置里先写的那个」：`toml::value::Table` 在本工作区是 `BTreeMap`
/// （`toml = "0.8"` 未开 `preserve_order`），键序 = 字典序。活配置的每个 alias 都带 `routing`，该分支只在
/// 手写/异常配置上生效；此处**如实描述**而非沿用旧注释的「首个声明」，免得有人据此推理出错的选主结果。
///
/// **单点真源**：主 provider 现已有多处消费——`/v1/models` 的 `owned_by`、[`model_caps_by_alias`]、
/// [`primary_providers_by_alias`]。同一规则各写一份，`routing` 语义一旦变动就会漂移成「一个端点说 A、
/// 另一个说 B」，故收在此处。无 `providers` 表或表为空 → `None`（该 alias 无可归的 provider）。
fn primary_provider_of(mdef: &toml::Value) -> Option<(&str, &toml::value::Table)> {
    let providers = mdef.get("providers").and_then(|v| v.as_table())?;
    let routing: Vec<&str> = mdef
        .get("routing")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
        .unwrap_or_default();
    let primary = routing
        .iter()
        .copied()
        .find(|n| providers.contains_key(*n))
        .or_else(|| providers.keys().next().map(String::as_str))?;
    Some((primary, providers))
}

/// 活配置每个 model alias → 主 provider 名（→ OpenAI `/v1/models` 的 `owned_by`）。
///
/// 与 [`model_caps_by_alias`] 的两点差别，都是刻意的：
/// ① **不要 resolver**——「这个 alias 由谁服务」是配置事实，不是能力解析结果；passthrough（未配能力层）
///    时 `owned_by` 照常可用，只有窗口/档位那些**需要解析**的字段才缺席。
/// ② 不因解析失败丢条目——只要 `providers` 表非空就有归属。
pub(crate) fn primary_providers_by_alias(
    doc: &toml::Value,
) -> std::collections::HashMap<String, String> {
    let Some(models_tbl) = doc.get("models").and_then(|v| v.as_table()) else {
        return std::collections::HashMap::new();
    };
    models_tbl
        .iter()
        .filter_map(|(alias, mdef)| {
            primary_provider_of(mdef).map(|(primary, _)| (alias.clone(), primary.to_string()))
        })
        .collect()
}

/// 活配置每个 model alias → 主 provider 解析出的 [`ModelCaps`]。
///
/// 标准模型发现端点（OpenAI `/v1/models`、Gemini `/v1beta/models`）本不含上下文窗口/最大输出，但客户端
/// （如 FFLOWork 的水位条 / auto-compact）需要它才能显示真实占用——故各端点以**非破坏性扩展字段**暴露。
/// 选主 provider 与 [`parse_live_models`] 同口径（`routing` 首选命中 / 否则首个声明），经 capability resolver
/// 解析。`resolver` 为 `None`（passthrough）→ 空表；某 alias 解析不出主 provider → 不入表；解析出但某能力字段
/// 缺失 → 该字段 `None`（其余字段仍可 `Some`）。
pub(crate) fn model_caps_by_alias(
    doc: &toml::Value,
    resolver: Option<&Resolver>,
) -> std::collections::HashMap<String, ModelCaps> {
    let (Some(resolver), Some(models_tbl)) =
        (resolver, doc.get("models").and_then(|v| v.as_table()))
    else {
        return std::collections::HashMap::new();
    };
    models_tbl
        .iter()
        .filter_map(|(alias, mdef)| {
            let (primary, providers) = primary_provider_of(mdef)?;
            let upstream = providers
                .get(primary)
                .and_then(|p| p.get("model_name"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let cap = resolver.resolve(primary, upstream).capability;
            Some((
                alias.clone(),
                ModelCaps {
                    context_window: cap.context_window.filter(|v| *v > 0),
                    max_output: cap.max_output.filter(|v| *v > 0),
                },
            ))
        })
        .collect()
}

/// 模型发现端点暴露的**模态**事实（按主 provider 经 capability resolver 解析）。
///
/// 与 [`ModelCaps`] 分开而不是并进去：那个是 `Copy`（调用点 `get(id).copied()`），塞一个 `Vec` 进来
/// 会打破它；两者也各有独立的「解析不出」语义。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ModelModalities {
    /// **明确**支持图片输入（`Capability.vision == true` 才为真）。
    ///
    /// `false` **不等于「不支持」**：`Capability.vision` 是 bool，false 同时代表「确定不支持」与
    /// 「种子、override、名字启发式都没给出结论」。故消费方只在 `true` 时下发字段——承 [`ModelCaps`]
    /// 的既有纪律「未知 ≠ 否定」。
    pub vision: bool,
    /// 输入模态清单（`text` / `image` / …）；**空 = 解析不出**（未知），非空即解析结果。
    pub inputs: Vec<String>,
}

/// 活配置每个 model alias → 主 provider 的模态事实（→ `/v1/models` 的 `vision` / `input_modalities`）。
///
/// 只看**主 provider**：与 [`model_caps_by_alias`] 同口径（展示取一个代表值即可，`owned_by` 同理）。
/// 两条都解析不出的 alias **不入表**——调用方据此不发字段，而不是发 `vision: false` 把「不知道」说成
/// 「不支持」（客户端会据此禁掉图片入口，那是把缺失当结论）。
///
/// `resolver` 为 `None`（passthrough）→ 空表：能力层没装配时无模态可说，与窗口/档位同款。
pub(crate) fn modalities_by_alias(
    doc: &toml::Value,
    resolver: Option<&Resolver>,
) -> std::collections::HashMap<String, ModelModalities> {
    let (Some(resolver), Some(models_tbl)) =
        (resolver, doc.get("models").and_then(|v| v.as_table()))
    else {
        return std::collections::HashMap::new();
    };
    models_tbl
        .iter()
        .filter_map(|(alias, mdef)| {
            let (primary, providers) = primary_provider_of(mdef)?;
            let upstream = providers
                .get(primary)
                .and_then(|p| p.get("model_name"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let cap = resolver.resolve(primary, upstream).capability;
            if !cap.vision && cap.modalities_in.is_empty() {
                return None;
            }
            Some((
                alias.clone(),
                ModelModalities {
                    vision: cap.vision,
                    inputs: cap.modalities_in,
                },
            ))
        })
        .collect()
}

/// 活配置每个 model alias → 主 provider 解析出的 `context_window`（仅 `Some` 且 > 0）。
/// [`model_caps_by_alias`] 的薄投影（取 `context_window` 字段），供 OpenAI `/v1/models` 复用。
pub(crate) fn context_windows_by_alias(
    doc: &toml::Value,
    resolver: Option<&Resolver>,
) -> std::collections::HashMap<String, u32> {
    model_caps_by_alias(doc, resolver)
        .into_iter()
        .filter_map(|(alias, caps)| caps.context_window.map(|cw| (alias, cw)))
        .collect()
}

/// 活配置每个 model alias → 该 alias **整条 failover 链**都能接受的推理档位集（链内交集，规范阶梯序）。
///
/// 为什么必须取交集：`reasoning_effort` 在 TZ 侧是**整链一个值**（`chat_completion.reasoning_effort`
/// 无 per-provider 覆写），而各家端点值域是不同子集。取任一家的值域都会让另一条腿 400 → 502，
/// 且「成不成取决于当时哪条腿接的」= 非确定性故障。交集是唯一能保证**任何一条腿都不被拒**的选择。
///
/// **任一 provider 值域未知 → 整条链不入表**（网关不折算、原样透传，零行为变更）。不能「跳过未知者、
/// 按已知那几家取交集」：整链一个值意味着折算出的新值**也会发给那条未知的腿**——它本来收到的是客户端
/// 原值，改写后收到的是我们臆断的值，若它恰好收原值而拒新值（真实存在的形态：dev 活配置的
/// `deepseek-v4-flash` = `opencode`〔无 override，值域未知〕+ `sensenova`〔已知〕），折算反而制造出
/// 本要消灭的那种 400。折算的前提是**证明每条腿都接受**，证不出就不动客户端的值。
///
/// 与 [`model_caps_by_alias`] 的关键差别：那个只看**主** provider（展示用，取一个代表值即可），
/// 本函数必须遍历**全部** provider——交集的语义要求如此。
///
/// 遍历整张 `providers` 表 = 遍历整条链：TZ 侧「每个 provider 都必须在 `routing` 里」是**硬约束**，
/// 挂一条 routing 之外的休眠定义会让整份配置加载失败（实测报 ``Provider `native` is not listed in
/// `routing```，网关连内核都起不来），故不存在「休眠 provider 混进交集」这回事——codex #524 二审提过
/// 这条，前提不成立，记在此免得再来一遍。
pub(crate) fn effort_levels_by_alias(
    doc: &toml::Value,
    resolver: Option<&Resolver>,
) -> std::collections::HashMap<String, Vec<EffortLevel>> {
    let (Some(resolver), Some(models_tbl)) =
        (resolver, doc.get("models").and_then(|v| v.as_table()))
    else {
        return std::collections::HashMap::new();
    };
    models_tbl
        .iter()
        .filter_map(|(alias, mdef)| {
            let providers = mdef.get("providers").and_then(|v| v.as_table())?;
            // 逐 provider 取值域；**任一腿未知即整条链不折算**（`Option` 收集：一个 None 全盘 None，
            // 见上方注释）。
            let known: Vec<Vec<EffortLevel>> = providers
                .iter()
                .map(|(pname, pdef)| {
                    let upstream = pdef
                        .get("model_name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    resolver
                        .resolve(pname, upstream)
                        .capability
                        .reasoning_effort_levels
                        .filter(|levels| !levels.is_empty())
                })
                .collect::<Option<Vec<_>>>()?;
            let (first, rest) = known.split_first()?;
            let mut inter: Vec<EffortLevel> = first
                .iter()
                .copied()
                .filter(|lv| rest.iter().all(|other| other.contains(lv)))
                .collect();
            inter.sort_unstable();
            inter.dedup();
            // 交集为空 = 各家值域互斥（现实中不该发生）：不入表，退回原样透传而非把请求钉死在某个臆造值上。
            (!inter.is_empty()).then(|| (alias.clone(), inter))
        })
        .collect()
}

/// 活配置每个 model alias → 主 provider 解析出的 `max_output`（仅 `Some` 且 > 0）。
/// [`model_caps_by_alias`] 的薄投影（取 `max_output` 字段），供 anthropic 线 `max_tokens` 兜底回填复用
/// （见 [`crate::state::KernelSlot::anthropic_default_max_tokens`]）。
pub(crate) fn max_outputs_by_alias(
    doc: &toml::Value,
    resolver: Option<&Resolver>,
) -> std::collections::HashMap<String, u32> {
    model_caps_by_alias(doc, resolver)
        .into_iter()
        .filter_map(|(alias, caps)| caps.max_output.map(|mo| (alias, mo)))
        .collect()
}

/// 活配置每个「虚拟别名」→ 主 provider 的上游模型名（`providers.<primary>.model_name`），**仅当上游名与
/// alias 不同**时入表。用于计费 sink / 预算闸在**别名自身无价**时回落到上游真名查价——让 `claude-sonnet-5`
/// 这类别名自动继承其后端（如 `deepseek-v4-flash`）的价格，与 [`model_caps_by_alias`] 展示侧上下文继承
/// **同口径同主 provider 选择**（此前展示侧显示有价、而计费/预算按别名直查落空 → F10 fail-closed 402）。
///
/// 主 provider = `routing` 首选命中者，否则首个声明（与 [`parse_live_models`] / [`model_caps_by_alias`] 一致）。
/// **`upstream == alias`（真实模型名直接路由）→ 不入表**：查价本就按别名命中，无需回落，省一次重复 resolve。
/// 顺带覆盖 `base#<token>` 原生变体（如 `deepseek-v4-flash#anthropic` → `deepseek-v4-flash`）——变体按基名计价。
pub(crate) fn upstream_model_map(doc: &toml::Value) -> std::collections::HashMap<String, String> {
    let Some(models_tbl) = doc.get("models").and_then(|v| v.as_table()) else {
        return std::collections::HashMap::new();
    };
    models_tbl
        .iter()
        .filter_map(|(alias, mdef)| {
            let providers = mdef.get("providers").and_then(|v| v.as_table())?;
            let routing: Vec<&str> = mdef
                .get("routing")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
                .unwrap_or_default();
            let primary: &str = routing
                .iter()
                .copied()
                .find(|n| providers.contains_key(*n))
                .or_else(|| providers.keys().next().map(String::as_str))?;
            let upstream = providers
                .get(primary)
                .and_then(|p| p.get("model_name"))
                .and_then(|v| v.as_str())?;
            (upstream != alias).then(|| (alias.clone(), upstream.to_string()))
        })
        .collect()
}

/// 折叠原生协议变体（决策③）：活配置里 `base#<token>` 是内部变体（客户端不可见），把其 `<token>` 记到对应
/// **基名** entry 的 `native_protocols`，并从列表移除变体行——故 `/admin/live-models` 只列客户端可见的基名模型，
/// 但每条标出它额外原生支持哪些协议（如 messages）。基名缺失的孤儿变体直接丢弃（绝不暴露内部名）。
///
/// 折叠的是**行**，不是**内容**：变体自己的 routing 链与 provider 条目原样挂进基名的 `native_variants`
/// （按变体别名字典序，输出确定性）。早先连内容一并丢弃，导致「模型只有一条 chat 线路」的假象——加账号、
/// 加轮换池后控制台毫无变化，只被变体引用的凭证槽还会显示成无人引用（2026-08-13 sensenova9 池）。
fn fold_native_variants(all: Vec<LiveModelEntry>) -> Vec<LiveModelEntry> {
    use std::collections::BTreeMap;
    // base → (变体别名 → 线路视图)；BTreeMap 保证 token/变体顺序确定（别名 = base+"#"+token，同基名下同序）。
    let mut native: BTreeMap<String, BTreeMap<String, LiveModelVariant>> = BTreeMap::new();
    let mut bases: Vec<LiveModelEntry> = Vec::with_capacity(all.len());
    for e in all {
        // 先取成 owned：随后 `e.alias` 要整体搬进 LiveModelVariant，不能再持它的借用。
        let parsed = parse_native_variant_alias(&e.alias)
            .map(|(base, token)| (base.to_string(), token.to_string()));
        match parsed {
            Some((base, protocol)) => {
                native.entry(base).or_default().insert(
                    e.alias.clone(),
                    LiveModelVariant {
                        protocol,
                        alias: e.alias,
                        routing: e.routing,
                        providers: e.providers,
                    },
                );
            }
            None => bases.push(e),
        }
    }
    bases
        .into_iter()
        .map(|mut e| {
            if let Some(variants) = native.remove(&e.alias) {
                e.native_protocols = variants.values().map(|v| v.protocol.clone()).collect();
                e.native_variants = variants.into_values().collect();
            }
            e
        })
        .collect()
}

/// 从 provider 的 `api_key_location` 取动态注入槽名（`dynamic::<slot>` 的 `<slot>`）。
/// 兼容两种写法：裸字符串 `"dynamic::deepseek_api_key"`，或 P2b.4 fallback map
/// `{ default = "dynamic::<slot>", fallback = "env::<VAR>" }`（取 `default`）。
/// env-only / 缺省 / 非 dynamic → `None`（凭证库不适用，该 provider 走静态 env）。
pub(crate) fn parse_dynamic_slot(loc: Option<&toml::Value>) -> Option<String> {
    let raw: &str = match loc? {
        toml::Value::String(s) => s,
        toml::Value::Table(t) => t.get("default")?.as_str()?,
        _ => return None,
    };
    // 守卫空 / 空白槽名（`"dynamic::"`、`"dynamic::  "` 等畸形配置）→ None，保证返回的 slot 非空，
    // 不向前端吐垃圾槽（后端 set_credential 也会校验 `[a-z0-9_]`，此处提前在源头滤掉）。
    raw.strip_prefix("dynamic::")
        .map(str::trim)
        .filter(|slot| !slot.is_empty())
        .map(str::to_string)
}

/// 从 provider 的 `api_key_location` 取 **env fallback** 变量名（`{ fallback = "env::<VAR>" }` 的 `<VAR>`）。
/// 与 [`parse_dynamic_slot`] 对偶：裸字符串写法无 fallback；表写法缺 fallback / 非 env → `None`。
/// 供 bearer 注入链在动态槽未解析（org 无此凭证、平台走 env）时读同一变量兜底（codex P1）。
pub(crate) fn parse_env_fallback(loc: Option<&toml::Value>) -> Option<String> {
    let toml::Value::Table(t) = loc? else {
        return None;
    };
    t.get("fallback")?
        .as_str()?
        .strip_prefix("env::")
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

// `POST /admin/providers/apply`：把「添加模型」探测出的 TZ 配置草稿**一键合并进活配置并热重载**（operator tier）。
//
// 闭合发现全链路的「合并」一步（控制台便捷流）：探测出草稿 → 本端点追加进 `FFLOCORE_TZ_CONFIG` 文件 + 调 reload。
// 这放宽了 F1.1「人工合并审核」闸（控制台已有二次确认 + 展示将写入内容兜底）。**安全护栏**：①别名冲突 → 409 拒写
//（绝不静默覆盖已有模型）②**文本追加**（保留原文件注释/格式,不重序列化丢注释）③原子写（temp+rename）④**重载失败
// 自动回滚文件**（保持文件与运行内核一致,fail-safe 同 reload）⑤同步落审计 `provider.apply`。

/// 入参：要合并的 TZ 配置草稿（= 探测结果的 `tz_config_fragment`,用户在控制台已审阅）。
#[derive(Debug, Deserialize)]
pub struct ApplyDraftRequest {
    pub fragment: String,
    /// dry-run 预览:只算「将变更集」并返回,**不写盘、不热重载**。SSRF 校验 + 结构化合并仍在同一把
    /// `CONFIG_WRITE_LOCK` 下真实执行(与落地共享 plan 阶段,只在最后写盘/重载处分叉),故**单请求内**
    /// 预览与落地口径一致。缺省 `false` = 直接落地。agent/console 宜先发 `true` 交人审、再发 `false` 应用;
    /// **跨请求**的「预览≠落地基线」由 `expected_version` 绑定(见下),不带则预览仅供参考。
    #[serde(default)]
    pub dry_run: bool,
    /// 乐观并发(姿势同 overlay PUT 的 `expected_version`):预览响应回 `config_version`(当前在盘活配置
    /// 内容指纹),落地时回带于此;若期间活配置被他人改(指纹不符)→ 409,请重新预览。**可选**——不带则
    /// 不校验(兼容 console 现有「探测→直接 apply」单发流,合并语义本身是加法+冲突 409,不会静默覆盖)。
    #[serde(default)]
    pub expected_version: Option<String>,
}

/// 出参：合并 + 热重载结果。
#[derive(Debug, Serialize)]
pub struct ApplyDraftResponse {
    /// 本次**新增**的模型别名（活配置原本没有）。
    pub added_models: Vec<String>,
    /// 本次**扩展**的既有模型别名（并入了新 provider 进 routing 链 = 同模型多 provider 共存）。
    pub updated_models: Vec<String>,
    /// 已存在故跳过的 `alias/provider`（同模型同 provider 重复加,no-op）。
    pub skipped_providers: Vec<String>,
    /// **上游名不一致的并链**（`alias/provider: 新上游 ≠ 既有上游`）：别名归一化（剥 `厂商/` 前缀）让
    /// 多渠道的同一模型自动并成一条 failover 链,但「末段同名」是我们能拿到的**全部**身份信息——同名
    /// 不同物一旦并链,请求会 failover 到另一个模型、还按既有模型的价计费。无权威身份表可判等价,故不
    /// 擅自拒绝（那等于取消该功能）,改为如实列出：预览与落地响应都带,运维一眼即可判断该并还是该取消
    /// （codex 复核 P1）。空 = 无此情形。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cross_upstream_merges: Vec<String>,
    /// 重载后的 L4 内核状态（成功为 `ready`；dry-run 预览恒为 `"dry-run"`——未重载）。
    pub kernel_status: String,
    pub note: String,
    /// 本次是否为 dry-run 预览：`true` = 未写盘未重载,上面 `added/updated/skipped` 各栏是「将变更」
    /// 而非「已变更」。前端/agent 据此把预览渲染成「确认后应用」而非「已生效」。
    pub dry_run: bool,
    /// 活配置内容指纹(SHA-256 前 8 字节 hex,同 overlay 版本口径):预览 = **合并基线**(当前在盘)的
    /// 指纹,落地时回带为 `expected_version` 即锁定「审的就是落的」;落地成功 = **合并后新内容**的指纹。
    pub config_version: String,
}

/// 草稿合并的纯逻辑错误（无 IO；映射到 HTTP 状态由 handler 收口）。
#[derive(Debug)]
pub(crate) enum DraftMergeError {
    /// 草稿不是合法 TOML（→ 400）。
    InvalidFragment(String),
    /// 草稿无 `[models.*]` 可合并（→ 400）。
    NoModels,
    /// 现有活配置文件本身损坏（→ 502）。
    ExistingCorrupt(String),
}

/// 结构化合并报告（别名新增 / 既有别名扩展 provider / 跳过的重复 provider）。
#[derive(Debug, Default)]
pub(crate) struct MergeReport {
    /// 新增的模型别名。
    pub(crate) added: Vec<String>,
    /// 既有别名,新并入了 provider（去重后非空）。
    pub(crate) updated: Vec<String>,
    /// `alias/provider`：已存在故跳过。
    pub(crate) skipped_providers: Vec<String>,
    /// **上游名不一致的并链**：`alias/provider: <新上游> ≠ <既有上游>`。
    ///
    /// 别名归一化（剥 `厂商/` 前缀）让同一模型的多渠道落到同一别名、自动并成一条 failover 链，这是
    /// 有意为之；但「末段同名」是我们能拿到的**全部**身份信息——`meta/llama-3-8b` 与 `unsloth/llama-3-8b`
    /// 末段一样却可能是两个模型，一旦并链，请求会 failover 到另一个模型、还按既有模型的价计费。
    /// 无权威身份表可判等价，故不擅自拒绝（那等于取消该功能），改为**如实标出**：dry-run 预览与落地
    /// 响应都带上这份清单，运维照着看一眼即可判断该并还是该取消（codex 复核 P1）。
    pub(crate) cross_upstream_merges: Vec<String>,
}

/// 抽 TOML doc 顶层 `[models.*]` 的别名集合（缺表 → 空集）。`ingress::list_models` 复用（同源活模型集）。
pub(crate) fn model_aliases(doc: &toml::Value) -> std::collections::BTreeSet<String> {
    doc.get("models")
        .and_then(|m| m.as_table())
        .map(|t| {
            t.keys()
                // 注：Claude Desktop 3p 别名（claude- 前缀）不再过滤——Claude Desktop
                // 通过 /v1/models 发现模型，过滤会导致 "model not available" 错误。
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// 抽 `model alias → 归因 provider 名` 映射（计量 served_by 归因）：
/// - `providers` 子表**恰 1 个** provider → 该 provider（确定性归因）。
/// - **多 provider 但同厂同上游**（全员相同 `type` + 相同**显式非空** `api_base`，即同一上游的多 key
///   轮转，如 mimo+mimo2）→ 归因到代表 provider（`routing` 首个 / 首个 key）。served_by 虽未暴露具体
///   key，但**厂商确定**；且同厂多 key 计费同价（国产口径 provider-independent，价表同价 + 守卫测试
///   `builtin_empty_provider_mimo_fallback_matches_named` 钉死），故归因**不改计费**、只让账本/成本归因
///   不再落 `unknown`。
/// - **多 provider 且异厂 failover**（`type`/`api_base` 不一致，或任一缺 `api_base`，如 deepseek+
///   sensenova+nvidia）→ 不归因（`None`，宁缺勿错，等 TZ 暴露真 serving provider）。
///
/// 与 [`model_aliases`] 同源解析，随 kernel 热重载重算。
/// `alias → failover 链首（主 provider）`。与 [`single_provider_map`] 的**确定归因**不同，这是
/// **主 provider 推断**：链首吃掉全部正常流量，只有它报错/超时才轮到后面的，所以绝大多数请求确实由它服务。
///
/// **已知不精确**：真发生 failover 时，本次实际服务的是链上后面的 provider，而归因仍写链首——
/// 也就是说这个值回答的是「本该由谁服务」，不是「实际由谁服务」。之所以接受这点：
/// TZ 的公共响应**不暴露**路由链上的 provider 名（`RawUsageEntry.provider_type` 只有 `"openai"` 这种
/// 类型名，分不出同 type 的 sensenova 与 nvidia），真名只存在于 TZ 自建的 ClickHouse `ModelInference`
/// 表；在拿到那份真值之前，「多数情况下对的主 provider」比「恒为 NULL」对成本归因更有用（运营拍板）。
/// 故仅作**最后兜底**：`single_provider_for`（确定）→ TZ `served_by`（真值，日后）→ 本表（推断）。
///
/// 取 `routing[0]`；无 routing 数组时退回 providers 子表的唯一键（单 provider 模型本就走确定归因，
/// 这里只是别在畸形配置上 panic）。
pub(crate) fn primary_provider_map(doc: &toml::Value) -> std::collections::HashMap<String, String> {
    doc.get("models")
        .and_then(|m| m.as_table())
        .map(|models| {
            models
                .iter()
                .filter_map(|(alias, entry)| {
                    let head = entry
                        .get("routing")
                        .and_then(|r| r.as_array())
                        .and_then(|a| a.first())
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .or_else(|| {
                            let provs = entry.get("providers")?.as_table()?;
                            (provs.len() == 1).then(|| provs.keys().next().cloned())?
                        })?;
                    Some((alias.clone(), head))
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn single_provider_map(doc: &toml::Value) -> std::collections::HashMap<String, String> {
    doc.get("models")
        .and_then(|m| m.as_table())
        .map(|models| {
            models
                .iter()
                .filter_map(|(alias, entry)| {
                    let providers = entry.get("providers")?.as_table()?;
                    match providers.len() {
                        0 => None,
                        1 => Some((alias.clone(), providers.keys().next()?.clone())),
                        // 多 provider：同厂同上游 → 归代表；异厂 failover → 不归因。
                        _ if providers_share_upstream(providers) => {
                            Some((alias.clone(), representative_provider(entry, providers)?))
                        }
                        _ => None,
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 多 provider 是否**同厂同上游**：全员 `type` 相同**且** `api_base` 相同。`api_base` 须**显式且非空**
/// —— 任一 provider 缺 `api_base`（走 TZ 默认端点）即视为**不可判定同厂**返回 `false`（防把 sensenova /
/// nvidia 这类「同 type=openai、各走默认端点」的**异厂** failover 误判成同厂）。同上游 = 多 key 轮转同一
/// 服务，厂商确定。
fn providers_share_upstream(providers: &toml::value::Table) -> bool {
    // (type, api_base) 同时取到（api_base 非空）才算可判定;任一缺失 → None → 全员一致判定失败。
    let ident = |p: &toml::Value| -> Option<(String, String)> {
        let ty = p.get("type").and_then(|t| t.as_str())?.to_string();
        let base = p
            .get("api_base")
            .and_then(|b| b.as_str())
            .filter(|s| !s.is_empty())?
            .to_string();
        Some((ty, base))
    };
    let mut it = providers.values();
    let Some(Some(first)) = it.next().map(ident) else {
        return false; // 首个无 type / 无显式 api_base → 不可判定同厂。
    };
    it.all(|p| ident(p).as_ref() == Some(&first))
}

/// 多 provider 同厂归因的**代表 provider 名**：`routing` 首个（主 provider，须在 `providers` 子表内）
/// 优先，否则 `providers` 子表首个 key。代表名须在价表有对应 `(provider, model)` 行才计得出价（国产
/// provider-independent 口径下与空串同价，见 [`single_provider_map`]）。
fn representative_provider(entry: &toml::Value, providers: &toml::value::Table) -> Option<String> {
    entry
        .get("routing")
        .and_then(|r| r.as_array())
        .and_then(|a| a.first())
        .and_then(|v| v.as_str())
        .filter(|first| providers.contains_key(*first))
        .map(str::to_string)
        .or_else(|| providers.keys().next().cloned())
}

/// P2.3：抽 `model alias → anthropic 协议 provider 名集`（`providers.<key>.type == "anthropic"`，
/// 保持子表序）。cache_control 注入 scope 的事实源：仅这些 (model, provider) 组合收 Anthropic
/// 线格式指针，TZ 端按名精确过滤——failover 链上混入的非 anthropic provider 自然不命中。
/// 与 [`model_aliases`] / [`single_provider_map`] 同源解析，随 kernel 热重载重算。
pub(crate) fn anthropic_provider_map(
    doc: &toml::Value,
) -> std::collections::HashMap<String, Vec<String>> {
    doc.get("models")
        .and_then(|m| m.as_table())
        .map(|models| {
            models
                .iter()
                .filter_map(|(alias, entry)| {
                    let providers = entry.get("providers")?.as_table()?;
                    let anthropic: Vec<String> = providers
                        .iter()
                        .filter(|(_, p)| {
                            p.get("type").and_then(|t| t.as_str()) == Some("anthropic")
                        })
                        .map(|(name, _)| name.clone())
                        .collect();
                    (!anthropic.is_empty()).then(|| (alias.clone(), anthropic))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// bearer 型 anthropic provider：`model alias → [(provider 名, 凭证槽, env fallback 名)]`——anthropic
/// 协议 provider 里 `api_base` **精确 host** 命中 curated Bearer 表（[`fflocore_providers::anthropic_needs_bearer`]，
/// 如商汤 `token.sensenova.cn`）且声明了 `dynamic::<slot>` 凭证的子集。此类上游只认 `Authorization: Bearer`
/// （TZ anthropic 适配写死 x-api-key → 401），入口据此填 `KernelRequest.bearer_auth_providers`、内核
/// 注入 Authorization 头；动态槽未解析时内核回退读 env fallback 变量（codex P1：平台 env 部署形态）。
/// 纯 env-only（无 dynamic 槽）不入——与 TZ `api_key_location` 语义对齐，此类条目由 TZ 自身 env 取值、
/// 我们无从判定注入时机。与 [`anthropic_provider_map`] 同源解析、随 kernel 热重载重算。
pub(crate) fn anthropic_bearer_provider_map(
    doc: &toml::Value,
) -> std::collections::HashMap<String, Vec<(String, String, Option<String>)>> {
    doc.get("models")
        .and_then(|m| m.as_table())
        .map(|models| {
            models
                .iter()
                .filter_map(|(alias, entry)| {
                    let providers = entry.get("providers")?.as_table()?;
                    let bearer: Vec<(String, String, Option<String>)> = providers
                        .iter()
                        .filter(|(_, p)| {
                            p.get("type").and_then(|t| t.as_str()) == Some("anthropic")
                                && fflocore_providers::anthropic_needs_bearer(
                                    p.get("api_base").and_then(|b| b.as_str()),
                                )
                        })
                        .filter_map(|(name, p)| {
                            let loc = p.get("api_key_location");
                            Some((
                                name.clone(),
                                parse_dynamic_slot(loc)?,
                                parse_env_fallback(loc),
                            ))
                        })
                        .collect();
                    (!bearer.is_empty()).then(|| (alias.clone(), bearer))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// ADR 0019 D3 L1：`model alias → openai 协议 provider 名集`（`providers.<key>.type=="openai"`，含国产
/// OpenAI 兼容 shim）。镜像 [`anthropic_provider_map`]，供 `prompt_cache_key` 注入的 provider-scoped 作用域。
/// 入口经 [`AppState::openai_cache_scope`](crate::state::AppState::openai_cache_scope) 据此填
/// `KernelRequest.openai_cache_scope`；空集模型不入（无 openai provider → 不注入）。
pub(crate) fn openai_provider_map(
    doc: &toml::Value,
) -> std::collections::HashMap<String, Vec<String>> {
    doc.get("models")
        .and_then(|m| m.as_table())
        .map(|models| {
            models
                .iter()
                .filter_map(|(alias, entry)| {
                    let providers = entry.get("providers")?.as_table()?;
                    let openai: Vec<String> = providers
                        .iter()
                        .filter(|(_, p)| p.get("type").and_then(|t| t.as_str()) == Some("openai"))
                        .map(|(name, _)| name.clone())
                        .collect();
                    (!openai.is_empty()).then(|| (alias.clone(), openai))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// BYOK 强制链覆盖闸（#517 codex 捞的系统性缺口）：抽 `model alias → failover 链全部 dynamic 凭证槽`
/// （providers 子表全员的 `api_key_location` 动态槽名，去重）。**只收录整链可覆盖的模型**——任一 provider
/// 的凭证不是 `dynamic::<slot>` 形态（env-only / none / sdk / 缺省走 TZ provider 类型默认 env）即整条
/// 不入 map：该 provider 恒走平台侧凭证、租户自备 key 无从注入，强制口径下整个模型须 fail-closed
///（由缺键表达，入口 403）。取 providers 子表全集而非 routing 数组：routing 之外的悬挂 provider 条目
/// 极罕见，多要求槽只多不漏（宁 403 不漏放）。与 [`model_aliases`] 同源解析、随 kernel 热重载重算。
pub(crate) fn byok_chain_slots_map(
    doc: &toml::Value,
) -> std::collections::HashMap<String, Vec<String>> {
    doc.get("models")
        .and_then(|m| m.as_table())
        .map(|models| {
            models
                .iter()
                .filter_map(|(alias, entry)| {
                    let providers = entry.get("providers")?.as_table()?;
                    if providers.is_empty() {
                        return None; // 无 provider 的畸形条目：无从覆盖，强制下同样 fail-closed。
                    }
                    let mut slots: Vec<String> = Vec::new();
                    for p in providers.values() {
                        // 任一 provider 非 dynamic 形态 → `?` 短路，整条 alias 不入。
                        let slot = verbatim_dynamic_slot(p.get("api_key_location"))?;
                        if !slots.contains(&slot) {
                            slots.push(slot); // 同槽多 provider（如基名与 -anthropic 变体同池）只记一次。
                        }
                    }
                    Some((alias.clone(), slots))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 闸用**逐字**槽名（对比 [`parse_dynamic_slot`] 的 trim 归一化）：TZ 反序列化 `dynamic::<name>` 后
/// 按配置**原文精确查键**（tensorzero-inference-types credentials.rs 不 trim），闸若 trim 会在「配置
/// 槽名带空白 + org 恰有 trim 后同名凭证」时误判已覆盖→放行→内核查不到原文名→env 回落（codex P1
/// fail-open）。逐字提取让这类畸形槽名天然不可覆盖（凭证后端槽名校验 `[a-z0-9_]`，存不进带空白的
/// 槽）→ 强制下 403 fail-closed。空槽名（`"dynamic::"`）→ `None`（同样整条不入）。
fn verbatim_dynamic_slot(loc: Option<&toml::Value>) -> Option<String> {
    let raw: &str = match loc? {
        toml::Value::String(s) => s,
        toml::Value::Table(t) => t.get("default")?.as_str()?,
        _ => return None,
    };
    raw.strip_prefix("dynamic::")
        .filter(|slot| !slot.is_empty())
        .map(str::to_string)
}

/// 审计 F32：抽草稿 `[models.*]` 子树里**任意层级**的字符串 `api_base` 键（递归防嵌套表/数组）。
/// 只看 `models` 子树——[`merge_fragment_into_config`] 只合并它，子树外的键永不入活配置。
/// 草稿非法 TOML → 空集（SSRF 闸不拦，让下方 merge 的解析错误给出可读 400）。
pub(crate) fn fragment_api_bases(fragment: &str) -> Vec<String> {
    fn walk(v: &toml::Value, out: &mut Vec<String>) {
        match v {
            toml::Value::Table(t) => {
                for (k, val) in t {
                    if k == "api_base"
                        && let Some(s) = val.as_str()
                    {
                        out.push(s.to_string());
                    }
                    walk(val, out);
                }
            }
            toml::Value::Array(a) => {
                for val in a {
                    walk(val, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    if let Ok(v) = toml::from_str::<toml::Value>(fragment.trim())
        && let Some(models) = v.get("models")
    {
        walk(models, &mut out);
    }
    out
}

/// 审计 F32：apply 草稿前对其中每个 `api_base` 跑与 [`add_provider`] 同款 SSRF 闸——草稿合并后这些
/// 地址会成为**内核出站目标**（带租户凭证），不得指向私网 / 链路本地 / 云元数据段（R10 取舍：放行
/// loopback，dev/测试用 127.0.0.1）。任一被拒 → 整个草稿拒绝（不写文件、不重载）。
pub(crate) async fn validate_fragment_probe_targets(fragment: &str) -> Result<(), AdminError> {
    for base in fragment_api_bases(fragment) {
        fflocore_discovery::validate_probe_target(&base)
            .await
            .map_err(map_probe_target_err)?;
    }
    Ok(())
}

/// 纯函数：把草稿**结构化合并**进现有配置（`toml_edit` 保留注释/格式；可单测,无 IO）。
///
/// - 草稿模型别名**不存在** → 整条 `[models."alias"]`（含 providers）加入。
/// - 别名**已存在** → 把草稿该模型的各 provider 并入既有模型的 `routing` 链 + `providers` 子表
///   （= 同一模型多 provider 共存 / failover,见 [`fflocore_providers::render_owned`] 的 alias 分组）；
///   该 provider 已存在则跳过（去重,no-op）。
///
/// Ok((合并后全文, [`MergeReport`])) / Err(分级错误)。
pub(crate) fn merge_fragment_into_config(
    original: &str,
    fragment: &str,
) -> Result<(String, MergeReport), DraftMergeError> {
    let frag = fragment.trim();
    // 先用 serde 校验草稿合法 + 别名非空（toml_edit 解析报错信息不如 serde 友好）。
    let frag_check: toml::Value =
        toml::from_str(frag).map_err(|e| DraftMergeError::InvalidFragment(e.to_string()))?;
    if model_aliases(&frag_check).is_empty() {
        return Err(DraftMergeError::NoModels);
    }
    validate_fragment_dynamic_slots(&frag_check).map_err(DraftMergeError::InvalidFragment)?;

    let frag_doc: toml_edit::DocumentMut = frag
        .parse()
        .map_err(|e: toml_edit::TomlError| DraftMergeError::InvalidFragment(e.to_string()))?;
    let mut doc: toml_edit::DocumentMut = original
        .parse()
        .map_err(|e: toml_edit::TomlError| DraftMergeError::ExistingCorrupt(e.to_string()))?;

    // 草稿模型逐条克隆出来（避免与 doc 同时可变借用）。
    let frag_entries: Vec<(String, toml_edit::Item)> = frag_doc
        .get("models")
        .and_then(|i| i.as_table())
        .map(|t| t.iter().map(|(k, v)| (k.to_string(), v.clone())).collect())
        .unwrap_or_default();

    // 确保 orig 有 [models] 表。
    if doc.get("models").is_none() {
        doc["models"] = toml_edit::Item::Table(toml_edit::Table::new());
    }

    let mut report = MergeReport::default();
    for (alias, frag_item) in frag_entries {
        let orig_models = doc["models"].as_table_mut().expect("[models] 表已确保存在");
        if !orig_models.contains_key(&alias) {
            orig_models.insert(&alias, frag_item); // 新别名:整条加入
            report.added.push(alias);
            continue;
        }

        // 既有别名:逐 provider 并入既有 routing 链 + providers 子表。
        let frag_providers: Vec<(String, toml_edit::Item)> = frag_item
            .as_table()
            .and_then(|t| t.get("providers"))
            .and_then(|i| i.as_table())
            .map(|t| t.iter().map(|(k, v)| (k.to_string(), v.clone())).collect())
            .unwrap_or_default();
        let mut extended = false;
        for (pkey, pitem) in frag_providers {
            let orig_model = doc["models"][&alias]
                .as_table_mut()
                .expect("既有别名应是表");
            let already = orig_model
                .get("providers")
                .and_then(|i| i.as_table())
                .map(|t| t.contains_key(&pkey))
                .unwrap_or(false);
            // 比对上游名**必须在「已存在则跳过」之前**：同一 provider 键已在该模型下、但上游模型名不同时
            // （别名归一化后 `vendor/foo` 撞上既有 `foo` 的同名 provider），若先跳过就只报「已存在」、
            // 警示字段为空，控制台把一次真实的身份冲突显示成 no-op，陈旧那条路还原样留着（codex 复核 P2）。
            let incoming_upstream = pitem
                .as_table()
                .and_then(|t| t.get("model_name"))
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let existing_upstreams: Vec<String> = orig_model
                .get("providers")
                .and_then(|i| i.as_table())
                .map(|t| {
                    t.iter()
                        .filter_map(|(_, v)| {
                            v.as_table()
                                .and_then(|pt| pt.get("model_name"))
                                .and_then(|mv| mv.as_str())
                                .map(str::to_string)
                        })
                        .collect()
                })
                .unwrap_or_default();
            if already {
                // 同 provider 键已存在：不覆盖（保持既有 apply 语义），但上游名不同要如实报冲突，
                // 否则运维只看到「已存在、跳过」，不知道在盘那条路指向的是另一个上游模型。
                let existing_upstream = orig_model
                    .get("providers")
                    .and_then(|i| i.as_table())
                    .and_then(|t| t.get(&pkey))
                    .and_then(|v| v.as_table())
                    .and_then(|pt| pt.get("model_name"))
                    .and_then(|mv| mv.as_str())
                    .unwrap_or_default()
                    .to_string();
                if !incoming_upstream.is_empty()
                    && !existing_upstream.is_empty()
                    && incoming_upstream != existing_upstream
                {
                    report.cross_upstream_merges.push(format!(
                        "{alias}/{pkey}: 草稿 {incoming_upstream} ≠ 在盘 {existing_upstream}（同 provider 已存在,未改动）"
                    ));
                }
                report.skipped_providers.push(format!("{alias}/{pkey}"));
                continue;
            }
            if !incoming_upstream.is_empty()
                && !existing_upstreams.is_empty()
                && !existing_upstreams.iter().any(|u| u == &incoming_upstream)
            {
                report.cross_upstream_merges.push(format!(
                    "{alias}/{pkey}: {incoming_upstream} ≠ {}",
                    existing_upstreams.join(" / ")
                ));
            }
            // 加 provider 子表。
            if orig_model
                .get("providers")
                .and_then(|i| i.as_table())
                .is_none()
            {
                orig_model.insert("providers", toml_edit::Item::Table(toml_edit::Table::new()));
            }
            orig_model["providers"]
                .as_table_mut()
                .expect("providers 表")
                .insert(&pkey, pitem);
            // 并入 routing 链(去重)。
            if orig_model
                .get("routing")
                .and_then(|i| i.as_array())
                .is_none()
            {
                orig_model.insert("routing", toml_edit::value(toml_edit::Array::new()));
            }
            if let Some(arr) = orig_model["routing"].as_array_mut() {
                let dup = arr.iter().any(|v| v.as_str() == Some(pkey.as_str()));
                if !dup {
                    arr.push(pkey.as_str());
                }
            }
            extended = true;
        }
        if extended {
            report.updated.push(alias);
        }
    }

    Ok((doc.to_string(), report))
}

/// 草稿只能引用由 provider 键确定的动态凭证槽，避免合法 TOML 把请求导向另一组凭证。
/// Anthropic 原生变体 `<base>-anthropic` 与 chat 基名共用 `<base>_api_key`，因此先还原该变体后缀。
fn validate_fragment_dynamic_slots(doc: &toml::Value) -> Result<(), String> {
    let Some(models) = doc.get("models").and_then(|v| v.as_table()) else {
        return Ok(());
    };
    for (alias, model) in models {
        let Some(providers) = model.get("providers").and_then(|v| v.as_table()) else {
            continue;
        };
        for (provider_key, provider) in providers {
            let Some(provider_table) = provider.as_table() else {
                continue;
            };
            let Some(slot) = verbatim_dynamic_slot(provider_table.get("api_key_location")) else {
                continue;
            };
            let expected = format!(
                "{}_api_key",
                provider_key
                    .strip_suffix("-anthropic")
                    .unwrap_or(provider_key)
            );
            if slot != expected {
                return Err(format!(
                    "模型 {alias} 的 provider {provider_key} 动态凭证槽必须为 dynamic::{expected}，实际为 dynamic::{slot}"
                ));
            }
        }
    }
    Ok(())
}

/// 原子写文件（同目录 temp + rename，避免半写损坏配置）。
pub(crate) async fn atomic_write_config(
    path: &std::path::Path,
    content: &str,
) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    tokio::fs::write(&tmp, content).await?;
    tokio::fs::rename(&tmp, path).await?;
    Ok(())
}

/// `POST /admin/providers/apply`：草稿合并进活配置 + 热重载（operator tier）。见上方模块注释的安全护栏。
pub async fn apply_draft(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Json(req): Json<ApplyDraftRequest>,
) -> Result<Json<ApplyDraftResponse>, AdminError> {
    let result = apply_draft_inner(&state, &req).await;
    let audit_result = match &result {
        Ok(_) => AuditResult::Ok,
        Err(e) => AuditResult::Error(e.message.clone()),
    };
    // target = 新增 + 扩展的别名（审计可归因「加/扩了哪些模型」）；失败时无别名。
    let target = result
        .as_ref()
        .ok()
        .map(|r| {
            r.added_models
                .iter()
                .chain(r.updated_models.iter())
                .cloned()
                .collect::<Vec<_>>()
                .join(",")
        })
        .filter(|s| !s.is_empty());
    // dry-run 预览未变更活配置,审计为独立动作名(不冒充一次真实 apply,避免审计流里出现「applied 却没落地」)。
    let action = if req.dry_run {
        "provider.apply.preview"
    } else {
        "provider.apply"
    };
    audit_admin_action(&state, action, target, audit_result, actor.as_str()).await;
    result.map(Json)
}

async fn apply_draft_inner(
    state: &AppState,
    req: &ApplyDraftRequest,
) -> Result<ApplyDraftResponse, AdminError> {
    // 审计 F32：草稿 api_base 合并后即内核出站目标（带租户凭证）——先过与 add_provider 同款 SSRF 闸
    // （私网/链路本地/云元数据拒、loopback 放行），任一坏地址整稿拒（不读不写不重载）。
    validate_fragment_probe_targets(&req.fragment).await?;

    // 必须配了活配置源（否则无文件可写、reload 也会 409）。
    let Some(path) = state.tz_config_path().map(|p| p.to_path_buf()) else {
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "网关未配置 FFLOCORE_TZ_CONFIG,无活配置文件可合并;请设置后重启一次再用本功能。"
                .to_string(),
        ));
    };

    // 配置写串行锁：从读原文到 atomic_write + reload + 回滚全程持锁（置于上面的 SSRF 网络探测之后，不锁住探测）。
    let _cfg_guard = CONFIG_WRITE_LOCK.lock().await;
    // 读现有全文（用于合并 + 失败回滚）。
    let original = tokio::fs::read_to_string(&path).await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("读取活配置失败: {e}"))
    })?;

    // 乐观并发闸(锁内、合并前 fail-fast):调用方回带了预览时拿到的 `config_version`,而当前在盘内容
    // 指纹已变 = 预览与落地之间活配置被他人改过 → 409 请重新预览,杜绝「审的是 A、落的是 B」。
    // 指纹复用 overlay 同款内容哈希(纯内容派生,跨重启稳定)。dry-run 同受此闸(陈旧预览一样该被顶掉)。
    let base_version = overlay_version(&original);
    if let Some(expected) = req
        .expected_version
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        && expected != base_version
    {
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            format!(
                "活配置已被他人修改(期望版本 {expected},当前 {base_version})——预览已过期,请重新预览后再应用。"
            ),
        ));
    }

    // 纯逻辑：结构化合并（别名不存在→加;已存在→并入 provider 共存）。
    let (merged, report) =
        merge_fragment_into_config(&original, &req.fragment).map_err(|e| match e {
            DraftMergeError::InvalidFragment(m) => {
                AdminError::with_status(StatusCode::BAD_REQUEST, format!("草稿不是合法 TOML: {m}"))
            }
            DraftMergeError::NoModels => AdminError::with_status(
                StatusCode::BAD_REQUEST,
                "草稿无 [models.*] 可合并(本次未探到可译为 OpenAI 兼容路径的模型)。".to_string(),
            ),
            DraftMergeError::ExistingCorrupt(m) => AdminError::with_status(
                StatusCode::BAD_GATEWAY,
                format!("现有活配置解析失败,拒绝合并以免损坏: {m}"),
            ),
        })?;

    // dry-run 预览:SSRF 校验 + 结构化合并均已在同锁下算完(与落地共享 plan 阶段),此处**直接返回将变更集,
    // 不 atomic_write、不 reload**。放在 no-op 闸之前——预览即使「全已存在」也回 200 + 空变更集(is_noop),
    // 比落地路径的 409 更适合给 agent/console 做「确认后应用」的判断。
    if req.dry_run {
        let is_noop = report.added.is_empty() && report.updated.is_empty();
        let note = if is_noop {
            "预览(dry-run):所选模型及 provider 均已存在,落地将是 no-op(不写盘、不重载)。"
                .to_string()
        } else if report.cross_upstream_merges.is_empty() {
            "预览(dry-run):未写盘、未热重载;以上 added/updated 为落地后将新增/扩展的模型。"
                .to_string()
        } else {
            format!(
                "预览(dry-run):未写盘、未热重载;以上 added/updated 为落地后将新增/扩展的模型。⚠️ 其中 {} 处并链的上游模型名与既有不一致({}),请确认确系同一模型再落地——并错会让请求 failover 到另一个模型、且按既有模型计价。",
                report.cross_upstream_merges.len(),
                report.cross_upstream_merges.join("；")
            )
        };
        return Ok(ApplyDraftResponse {
            added_models: report.added,
            updated_models: report.updated,
            skipped_providers: report.skipped_providers,
            cross_upstream_merges: report.cross_upstream_merges,
            kernel_status: "dry-run".to_string(),
            note,
            dry_run: true,
            // 合并基线(当前在盘)指纹——落地时回带为 expected_version 锁定「审的就是落的」。
            config_version: base_version,
        });
    }

    // 既没新增、也没扩展 = 所选模型/provider 全已存在 → 不写不重载,告知 no-op。
    if report.added.is_empty() && report.updated.is_empty() {
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            format!(
                "所选模型及其 provider 均已存在于活配置,未做任何改动: {}",
                report.skipped_providers.join(", ")
            ),
        ));
    }

    // 原子写合并后全文。
    atomic_write_config(&path, &merged).await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("写入活配置失败: {e}"))
    })?;

    // 热重载;失败 → 回滚文件(保持与运行内核一致)再报错。
    match state.reload().await {
        Ok(kernel_status) => Ok(ApplyDraftResponse {
            added_models: report.added,
            updated_models: report.updated,
            skipped_providers: report.skipped_providers,
            kernel_status,
            note: if report.cross_upstream_merges.is_empty() {
                "草稿已合并进活配置并热重载生效。".to_string()
            } else {
                format!(
                    "草稿已合并进活配置并热重载生效。⚠️ 其中 {} 处并链的上游模型名与既有不一致({})——若并错请到「已接入」重排或移除该 provider。",
                    report.cross_upstream_merges.len(),
                    report.cross_upstream_merges.join("；")
                )
            },
            cross_upstream_merges: report.cross_upstream_merges,
            dry_run: false,
            // 合并后新内容的指纹(= 落地后在盘现状,链式操作可作下一轮基线)。
            config_version: overlay_version(&merged),
        }),
        Err(e) => {
            // fail-safe:旧内核仍在服务,把文件回滚到合并前,避免文件与运行内核分叉。
            if let Err(rollback_err) = atomic_write_config(&path, &original).await {
                return Err(AdminError::with_status(
                    StatusCode::BAD_GATEWAY,
                    format!("重载失败({e});且回滚活配置失败({rollback_err})——请手动核对配置文件。"),
                ));
            }
            Err(AdminError::with_status(
                StatusCode::BAD_GATEWAY,
                format!("草稿重建内核失败,已回滚活配置(旧内核仍在服务): {e}"),
            ))
        }
    }
}

// `DELETE /admin/providers/{alias}`：从活配置**移除某模型** + 热重载（operator tier），用于排除不希望被
// 调用的模型（如老旧模型）。安全护栏同 [`apply_draft`]：用 `toml_edit` **保留注释/格式**外科式删 `[models.<alias>]`
//（含其 providers 子表）→ 原子写 → 热重载，**重载失败自动回滚**，落审计 `provider.delete`。别名不存在 → 404。

/// 删除模型的纯逻辑错误（无 IO；映射 HTTP 状态由 handler 收口）。
#[derive(Debug)]
pub(crate) enum RemoveModelError {
    /// 活配置本身非法 TOML（→ 502）。
    Corrupt(String),
    /// 该别名不在活配置 `[models.*]`（→ 404）。
    NotFound,
}

/// 从 `[models]` 表移除 `alias`，**并连带移除其协议原生变体** `alias#<token>`；返回连带移除的变体名。
///
/// **所有会删掉模型的配置改写都必须走它**（单删 / 批量删 / 删 provider 致 routing 变空 / 删凭证槽
/// 致 routing 变空）。孤儿变体不是无害的死配置：[`crate::state::KernelSlot::protocol_variant`] 拼
/// `"{model}#{token}"` 查别名表，而 ingress 在此之前**没有基名存在性检查** → 留下的孤儿让「已删」
/// 模型经 `/v1/messages` 照常可达并计费，走 `/v1/chat/completions` 却 404。且孤儿在
/// [`parse_live_models`] 里被整条丢弃 → 目录 / 控制台 / `GET /admin/live-models` **完全看不见它**，
/// 靠人眼极难发现（2026-08-07 doubao 与 mimo 两次事故即此，PR #462 / #463 事后手工清理）。
///
/// `alias` 自身含 `#`（即直接删某个变体）时**不做连带**，避免误伤同基名的其他变体。
fn remove_alias_with_variants(models: &mut toml_edit::Table, alias: &str) -> Vec<String> {
    models.remove(alias);
    if alias.contains('#') {
        return Vec::new();
    }
    let prefix = format!("{alias}#");
    let variants: Vec<String> = models
        .iter()
        .map(|(k, _)| k.to_string())
        .filter(|k| k.starts_with(&prefix))
        .collect();
    for v in &variants {
        models.remove(v);
    }
    variants
}

/// 纯函数：从活配置全文移除 `[models.<alias>]`（含 providers 子表），**保留其余注释/格式**（toml_edit）。
///
/// **连带移除该基名的协议原生变体** `[models."<alias>#<token>"]`。变体不是无害的死配置：
/// [`crate::state::KernelSlot::protocol_variant`] 拼 `"{model}#{token}"` 查别名表，而 ingress
/// 在调它之前**没有基名存在性检查**——留下的孤儿变体会让「已删」模型经 `/v1/messages`
/// 照常可达并计费，而同一模型走 `/v1/chat/completions` 却 404（2026-08-07 doubao 与 mimo
/// 两次事故，PR #462 / #463 手工清理）。且孤儿在 `parse_live_models` 里被整条丢弃 → 目录与
/// 控制台**完全看不见它**，只靠人眼极难发现，故必须在删除处连带清干净。
///
/// `alias` 自身含 `#`（即直接删某个变体）时**不做连带**，避免误伤同基名的其他变体。
///
/// 返回 `(移除后全文, 连带移除的变体别名列表)` / Err(分级错误)。可单测，无 IO。
pub(crate) fn remove_model_from_config(
    original: &str,
    alias: &str,
) -> Result<(String, Vec<String>), RemoveModelError> {
    let mut doc: toml_edit::DocumentMut = original
        .parse()
        .map_err(|e: toml_edit::TomlError| RemoveModelError::Corrupt(e.to_string()))?;
    match doc.get_mut("models").and_then(|i| i.as_table_mut()) {
        Some(t) if t.contains_key(alias) => {
            let cascaded = remove_alias_with_variants(t, alias);
            Ok((doc.to_string(), cascaded))
        }
        _ => Err(RemoveModelError::NotFound),
    }
}

/// 出参：删除结果。
#[derive(Debug, Serialize)]
pub struct DeleteModelResponse {
    /// 被移除的模型别名。
    pub removed: String,
    /// **连带移除的协议原生变体**（`<alias>#<token>`）。留着它们会让已删模型经
    /// `/v1/messages` 仍可达并计费（见 [`remove_model_from_config`]），故一并清除并如实回报。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed_variants: Vec<String>,
    /// 重载后的 L4 内核状态（成功为 `ready`）。
    pub kernel_status: String,
    pub note: String,
}

/// `DELETE /admin/providers/{alias}`：从活配置移除某模型 + 热重载（operator tier）。
pub async fn delete_model(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path(alias): Path<String>,
) -> Result<Json<DeleteModelResponse>, AdminError> {
    let result = delete_model_inner(&state, &alias).await;
    let audit_result = match &result {
        Ok(_) => AuditResult::Ok,
        Err(e) => AuditResult::Error(e.message.clone()),
    };
    audit_admin_action(
        &state,
        "provider.delete",
        Some(alias.clone()),
        audit_result,
        actor.as_str(),
    )
    .await;
    result.map(Json)
}

async fn delete_model_inner(
    state: &AppState,
    alias: &str,
) -> Result<DeleteModelResponse, AdminError> {
    let _cfg_guard = CONFIG_WRITE_LOCK.lock().await;
    let Some(path) = state.tz_config_path().map(|p| p.to_path_buf()) else {
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "网关未配置 FFLOCORE_TZ_CONFIG,无活配置文件可改。".to_string(),
        ));
    };

    let original = tokio::fs::read_to_string(&path).await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("读取活配置失败: {e}"))
    })?;

    let (updated, removed_variants) =
        remove_model_from_config(&original, alias).map_err(|e| match e {
            RemoveModelError::Corrupt(m) => AdminError::with_status(
                StatusCode::BAD_GATEWAY,
                format!("现有活配置解析失败,拒绝改动: {m}"),
            ),
            RemoveModelError::NotFound => AdminError::with_status(
                StatusCode::NOT_FOUND,
                format!("活配置中无模型别名「{alias}」,未做任何改动。"),
            ),
        })?;

    atomic_write_config(&path, &updated).await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("写入活配置失败: {e}"))
    })?;

    match state.reload().await {
        Ok(kernel_status) => Ok(DeleteModelResponse {
            removed: alias.to_string(),
            note: if removed_variants.is_empty() {
                "已从活配置移除并热重载生效。".to_string()
            } else {
                format!(
                    "已从活配置移除并热重载生效；连带清除 {} 个协议原生变体（留着会让该模型经 /v1/messages 仍可达）。",
                    removed_variants.len()
                )
            },
            removed_variants,
            kernel_status,
        }),
        Err(e) => {
            if let Err(rollback_err) = atomic_write_config(&path, &original).await {
                return Err(AdminError::with_status(
                    StatusCode::BAD_GATEWAY,
                    format!("重载失败({e});且回滚活配置失败({rollback_err})——请手动核对配置文件。"),
                ));
            }
            Err(AdminError::with_status(
                StatusCode::BAD_GATEWAY,
                format!("移除后重建内核失败,已回滚活配置(旧内核仍在服务): {e}"),
            ))
        }
    }
}

// `POST /admin/providers/remove-provider`：从活配置**所有引用它的模型里剔除某 provider** + 热重载（operator tier）。
// 用于清掉控制台里看到的「待填/多余 provider」（如发现向导按主机名重复派生的同端点 provider）。安全护栏同
// [`delete_model`]：`toml_edit` 外科式从每个模型的 `routing` 数组 + `providers` 子表移除该 provider，**某模型移除后
// 若 routing 变空（无 provider 可路由）则整模型一并删** → 原子写 → 热重载，**重载失败自动回滚**，落审计 `provider.remove`。
// provider 未被任何模型引用 → 404（不写空操作）。

/// 移除 provider 的纯逻辑错误（无 IO；HTTP 状态由 handler 收口）。
#[derive(Debug)]
pub(crate) enum RemoveProviderError {
    /// 活配置非法 TOML（→ 502）。
    Corrupt(String),
    /// 该 provider 不被任何模型引用（→ 404）。
    NotFound,
    /// **单模型摘链**会把该模型摘成空链（→ 409）。摘光 = 删模型，破坏力大一个量级且绕开
    /// 「删除模型」自己的确认流程，故服务端硬拒（codex 复核 P1）。
    ///
    /// 为什么不能只靠前端禁用按钮：`draftRouting` 是页面加载时的客户端快照，期间别人（另一个运维 /
    /// 脚本）摘掉一条后，陈旧快照仍显示 2 条、按钮仍可点，服务端却已只剩 1 条——照做就是静默删模型。
    /// 不变量得在服务端。全局移除不受此限（它的语义本就含「删空壳模型」，且其 UI 会先列出将被删的模型）。
    WouldEmptyModel(String),
}

/// 移除结果：受影响（保留）与被删空（整模型移除）的模型别名。
#[derive(Debug, Default, Serialize)]
pub struct RemoveProviderOutcome {
    /// 移除该 provider 后仍存活的模型（还有其它 provider 可路由）。
    pub updated_models: Vec<String>,
    /// 因移除后无 provider 可路由而被整体删除的模型。
    pub removed_models: Vec<String>,
}

/// 从 `toml_edit` 侧的 provider 子表取 `api_key_location` 声明的动态槽名（`dynamic::<slot>`）。
/// 与 [`parse_dynamic_slot`]（`toml::Value` 侧）同口径：兼容裸字符串与 `{ default = "dynamic::<slot>" }`
/// 两种写法，env-only / 缺省 / 非 dynamic → `None`。
fn dynamic_slot_of(provider_tbl: &dyn toml_edit::TableLike) -> Option<String> {
    let item = provider_tbl.get("api_key_location")?;
    let raw = item
        .as_str()
        .or_else(|| item.as_table_like()?.get("default")?.as_str())?;
    raw.strip_prefix("dynamic::")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// 纯函数：把**引用某凭证槽**（`api_key_location = dynamic::<slot>`）的 provider 从每个模型的
/// `routing` 数组 + `providers` 子表移除；某模型移除后 routing 变空（无可路由 provider）才整模型删。
/// 语义与 [`remove_provider_from_config`] 一致，只是筛选键从「provider 名」换成「凭证槽」。
///
/// **删凭证的级联走这里而非整模型删**：一个模型常挂多条 failover 路（如 deepseek-v4-flash 同时挂
/// 商汤/nvidia/qwen/deepseek/中转），删掉其中一把 key 只该摘掉它那一条路，其余路健在就不该动模型。
/// 早期实现直接批量删整模型，实测把只删了 3 把 key 的多路模型整个删掉了——这是那次回归的修复。
pub(crate) fn remove_slot_providers_from_config(
    original: &str,
    slot: &str,
) -> Result<(String, RemoveProviderOutcome), RemoveProviderError> {
    let mut doc: toml_edit::DocumentMut = original
        .parse()
        .map_err(|e: toml_edit::TomlError| RemoveProviderError::Corrupt(e.to_string()))?;
    let Some(models) = doc.get_mut("models").and_then(|i| i.as_table_mut()) else {
        return Err(RemoveProviderError::NotFound);
    };

    let mut outcome = RemoveProviderOutcome::default();
    let mut to_remove: Vec<String> = Vec::new();
    let aliases: Vec<String> = models.iter().map(|(k, _)| k.to_string()).collect();

    for alias in &aliases {
        let Some(model) = models.get_mut(alias).and_then(|i| i.as_table_like_mut()) else {
            continue;
        };
        // 本模型里引用该槽的 provider 名（一个模型可能挂同槽的多个条目）。
        let hits: Vec<String> = model
            .get("providers")
            .and_then(|i| i.as_table_like())
            .map(|provs| {
                provs
                    .iter()
                    .filter(|(_, item)| {
                        item.as_table_like()
                            .and_then(dynamic_slot_of)
                            .is_some_and(|s| s == slot)
                    })
                    .map(|(name, _)| name.to_string())
                    .collect()
            })
            .unwrap_or_default();
        if hits.is_empty() {
            continue;
        }

        if let Some(arr) = model.get_mut("routing").and_then(|i| i.as_array_mut()) {
            arr.retain(|v| !v.as_str().is_some_and(|n| hits.iter().any(|h| h == n)));
        }
        if let Some(provs) = model
            .get_mut("providers")
            .and_then(|i| i.as_table_like_mut())
        {
            for h in &hits {
                provs.remove(h);
            }
        }

        // routing 变空 = 无 provider 可路由 → 整模型删（同 remove_provider_from_config）。
        let routing_empty = model
            .get("routing")
            .and_then(|i| i.as_array())
            .map(toml_edit::Array::is_empty)
            .unwrap_or(true);
        if routing_empty {
            to_remove.push(alias.clone());
        } else {
            outcome.updated_models.push(alias.clone());
        }
    }

    if outcome.updated_models.is_empty() && to_remove.is_empty() {
        return Err(RemoveProviderError::NotFound);
    }
    for alias in &to_remove {
        // 基名与其变体可能**同时**入列（两者都挂被删的槽）：基名那轮已把变体连带清掉，
        // 轮到变体自己时表里已无它——跳过，否则同一个名字会在 removed_models 里出现两次。
        if !models.contains_key(alias) {
            continue;
        }
        outcome.removed_models.push(alias.clone());
        // 删凭证槽致 routing 变空而整模型删时，同样必须连带清其协议原生变体——变体若挂在**另一个**
        // 凭证槽上就不会被本轮摘掉，基名一删它即成孤儿，让「已删」模型经 /v1/messages 仍可达。
        outcome
            .removed_models
            .extend(remove_alias_with_variants(models, alias));
    }
    Ok((doc.to_string(), outcome))
}

/// 纯函数：从活配置全文里把 `provider` 从每个模型的 `routing` 数组 + `providers` 子表移除，
/// 某模型移除后 routing 变空（无可路由 provider）则整模型删；**保留其余注释/格式**（toml_edit）。
/// Ok((移除后全文, outcome)) / Err(分级错误)。可单测，无 IO。
pub(crate) fn remove_provider_from_config(
    original: &str,
    provider: &str,
    only_alias: Option<&str>,
) -> Result<(String, RemoveProviderOutcome), RemoveProviderError> {
    let mut doc: toml_edit::DocumentMut = original
        .parse()
        .map_err(|e: toml_edit::TomlError| RemoveProviderError::Corrupt(e.to_string()))?;
    let Some(models) = doc.get_mut("models").and_then(|i| i.as_table_mut()) else {
        return Err(RemoveProviderError::NotFound);
    };

    let mut outcome = RemoveProviderOutcome::default();
    let mut to_remove: Vec<String> = Vec::new();
    let aliases: Vec<String> = models.iter().map(|(k, _)| k.to_string()).collect();

    for alias in &aliases {
        // `only_alias` = 单模型摘链（控制台「从本模型摘掉」）：同一 provider 常被多个模型引用
        // （sensenova1 就挂在 5 个模型上），不限定范围会把别的模型一起改掉。缺省 None = 全局移除（旧语义）。
        if only_alias.is_some_and(|a| a != alias) {
            continue;
        }
        let Some(model) = models.get_mut(alias).and_then(|i| i.as_table_like_mut()) else {
            continue;
        };
        let in_routing = model
            .get("routing")
            .and_then(|i| i.as_array())
            .map(|a| a.iter().any(|v| v.as_str() == Some(provider)))
            .unwrap_or(false);
        let in_providers = model
            .get("providers")
            .and_then(|i| i.as_table_like())
            .map(|t| t.contains_key(provider))
            .unwrap_or(false);
        if !in_routing && !in_providers {
            continue;
        }

        if let Some(arr) = model.get_mut("routing").and_then(|i| i.as_array_mut()) {
            arr.retain(|v| v.as_str() != Some(provider));
        }
        if let Some(provs) = model
            .get_mut("providers")
            .and_then(|i| i.as_table_like_mut())
        {
            provs.remove(provider);
        }

        // routing 变空 = 无 provider 可路由 → 整模型删（避免留下不可调用的空壳模型）。
        let routing_empty = model
            .get("routing")
            .and_then(|i| i.as_array())
            .map(toml_edit::Array::is_empty)
            .unwrap_or(true);
        if routing_empty {
            to_remove.push(alias.clone());
        } else {
            outcome.updated_models.push(alias.clone());
        }
    }

    if outcome.updated_models.is_empty() && to_remove.is_empty() {
        return Err(RemoveProviderError::NotFound);
    }
    // 单模型摘链绝不升级成「删模型」：写盘前拦下（doc 尚未改动，无需回滚）。
    if only_alias.is_some()
        && let Some(alias) = to_remove.first()
    {
        return Err(RemoveProviderError::WouldEmptyModel(alias.clone()));
    }
    for alias in &to_remove {
        // 同上：基名与变体可能同时入列，基名那轮已连带清掉变体，避免重复计入。
        if !models.contains_key(alias) {
            continue;
        }
        outcome.removed_models.push(alias.clone());
        // 摘 provider 致 routing 变空而整模型删时，连带清变体，避免留下孤儿。
        outcome
            .removed_models
            .extend(remove_alias_with_variants(models, alias));
    }
    Ok((doc.to_string(), outcome))
}

/// 入参：要移除的 provider 名 + 可选的作用范围。
#[derive(Debug, Deserialize)]
pub struct RemoveProviderRequest {
    pub provider: String,
    /// 可选：只从**这一个模型**的 failover 链上摘掉该 provider（连带删它的 provider 子表——TZ 要求
    /// 声明的 provider 必须全在 routing 里）。缺省 = 从**所有**引用它的模型摘掉（旧语义，控制台
    /// 「凭证」页的「移除供应商」用）。
    ///
    /// 为什么需要限定范围：同一个 provider 名常被多个模型引用（如 `sensenova1` 同时挂在 5 个模型上），
    /// 想给单个模型收敛链路时，全局移除会把别的模型一起改掉。
    #[serde(default)]
    pub alias: Option<String>,
}

/// 出参：移除结果。
#[derive(Debug, Serialize)]
pub struct RemoveProviderResponse {
    pub removed_provider: String,
    pub updated_models: Vec<String>,
    pub removed_models: Vec<String>,
    pub kernel_status: String,
    pub note: String,
}

/// `POST /admin/providers/remove-provider`：从所有引用它的模型移除某 provider + 热重载（operator tier）。
pub async fn remove_provider(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Json(req): Json<RemoveProviderRequest>,
) -> Result<Json<RemoveProviderResponse>, AdminError> {
    // trim 一次，审计 target 与实际作用的 provider 名一致（避免前后空格导致日志与行为不符）。
    let provider = req.provider.trim().to_string();
    // 传了 alias 但是空串 / 纯空白 → **400**，绝不悄悄退化成 `None`（= 从所有模型移除）：
    // 调用方明明表达了「限定范围」的意图，却拿到破坏力大一个量级的全局删除（codex 复核 P1）。
    // 不传 alias 字段才是全局语义。
    if req.alias.as_deref().is_some_and(|a| a.trim().is_empty()) {
        return Err(AdminError::with_status(
            StatusCode::BAD_REQUEST,
            "alias 传了但为空——想限定到单个模型请给出模型别名；想从所有模型移除请**不要传** alias 字段。"
                .to_string(),
        ));
    }
    let only_alias = req.alias.as_deref().map(str::trim);
    let result = remove_provider_inner(&state, &provider, only_alias).await;
    let audit_result = match &result {
        Ok(_) => AuditResult::Ok,
        Err(e) => AuditResult::Error(e.message.clone()),
    };
    // target 带上作用范围：单模型摘链与全局移除后果差一个量级（后者会改动所有引用它的模型），
    // 审计里必须能一眼分开（同 credential.rotation_change 记「留=… 删=…」的理由）。
    let target = match only_alias {
        Some(a) => format!("{provider}@{a}"),
        None => format!("{provider}@(全部模型)"),
    };
    audit_admin_action(
        &state,
        "provider.remove",
        Some(target),
        audit_result,
        actor.as_str(),
    )
    .await;
    result.map(Json)
}

pub(crate) async fn set_routing_inner(
    state: &AppState,
    alias: &str,
    new_routing: &[String],
) -> Result<SetRoutingResponse, AdminError> {
    let _cfg_guard = CONFIG_WRITE_LOCK.lock().await;
    let Some(path) = state.tz_config_path().map(|p| p.to_path_buf()) else {
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "网关未配置 FFLOCORE_TZ_CONFIG,无活配置文件可改。".to_string(),
        ));
    };

    let original = tokio::fs::read_to_string(&path).await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("读取活配置失败: {e}"))
    })?;

    let updated =
        reorder_routing_in_config(&original, alias, new_routing).map_err(|e| match e {
            ReorderRoutingError::Corrupt(m) => AdminError::with_status(
                StatusCode::BAD_GATEWAY,
                format!("现有活配置解析失败,拒绝改动: {m}"),
            ),
            ReorderRoutingError::ModelNotFound => AdminError::with_status(
                StatusCode::NOT_FOUND,
                format!("活配置中无模型别名「{alias}」,未做任何改动。"),
            ),
            ReorderRoutingError::RoutingMissing => AdminError::with_status(
                StatusCode::CONFLICT,
                format!("模型「{alias}」无 failover 链(routing 为空),无可重排对象。"),
            ),
            ReorderRoutingError::NotPermutation(m) => {
                AdminError::with_status(StatusCode::BAD_REQUEST, m)
            }
            ReorderRoutingError::ProviderBindingMissing(m) => AdminError::with_status(
                StatusCode::CONFLICT,
                format!(
                    "活配置不一致:failover 链引用了无对应 provider 绑定子表的 [{m}],拒绝重排(请先修正配置)。"
                ),
            ),
        })?;

    atomic_write_config(&path, &updated).await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("写入活配置失败: {e}"))
    })?;

    match state.reload().await {
        Ok(kernel_status) => Ok(SetRoutingResponse {
            alias: alias.to_string(),
            routing: new_routing.to_vec(),
            kernel_status,
            note: "已重排 failover 顺序并热重载生效。".to_string(),
        }),
        Err(e) => {
            if let Err(rollback_err) = atomic_write_config(&path, &original).await {
                return Err(AdminError::with_status(
                    StatusCode::BAD_GATEWAY,
                    format!("重载失败({e});且回滚活配置失败({rollback_err})——请手动核对配置文件。"),
                ));
            }
            Err(AdminError::with_status(
                StatusCode::BAD_GATEWAY,
                format!("重排后重建内核失败,已回滚活配置(旧内核仍在服务): {e}"),
            ))
        }
    }
}

// `POST /admin/providers/delete-batch`：**批量移除**多个模型 + 一次热重载（operator tier）。供「可用模型」
// 勾选批量删除。相比逐个删（N 次写+N 次重载），本端点**解析一次、删全部、写一次、重载一次、失败整体回滚**。
// 不存在的别名进 `not_found` 不致命；全部不存在 → 404（零改动）。

/// 纯函数：从活配置全文批量移除多个 `[models.<alias>]`。返回 (移除后全文, 实删别名, 未找到别名)。
/// 仅在配置非法 TOML 时 `Err`；别名缺失计入 `not_found`（非错误）。
pub(crate) fn remove_models_from_config(
    original: &str,
    aliases: &[String],
) -> Result<(String, Vec<String>, Vec<String>), RemoveModelError> {
    let mut doc: toml_edit::DocumentMut = original
        .parse()
        .map_err(|e: toml_edit::TomlError| RemoveModelError::Corrupt(e.to_string()))?;
    let mut removed = Vec::new();
    let mut not_found = Vec::new();
    match doc.get_mut("models").and_then(|i| i.as_table_mut()) {
        Some(t) => {
            // 同批次里若既点名基名又点名它的变体，基名那轮会把变体连带清掉——此时变体既不该
            // 重复计入 `removed`，也**绝不能**落进 `not_found`（它是被删了，不是不存在）。
            let mut cascaded: std::collections::HashSet<String> = std::collections::HashSet::new();
            for a in aliases {
                if cascaded.contains(a) {
                    continue;
                }
                if t.contains_key(a) {
                    removed.push(a.clone());
                    // 连带项也入 `removed`（如实回报删了什么），避免调用方以为只删了一条。
                    let variants = remove_alias_with_variants(t, a);
                    cascaded.extend(variants.iter().cloned());
                    removed.extend(variants);
                } else {
                    not_found.push(a.clone());
                }
            }
        }
        None => not_found.extend(aliases.iter().cloned()),
    }
    Ok((doc.to_string(), removed, not_found))
}

/// 入参：要批量移除的模型别名。
#[derive(Debug, Deserialize)]
pub struct DeleteBatchRequest {
    pub aliases: Vec<String>,
}

/// 出参：批量删除结果。
#[derive(Debug, Serialize)]
pub struct DeleteBatchResponse {
    /// 实际移除的别名。
    pub removed: Vec<String>,
    /// 请求里但活配置中不存在的别名（已跳过,非错误）。
    pub not_found: Vec<String>,
    pub kernel_status: String,
    pub note: String,
}

/// `POST /admin/providers/delete-batch`：批量移除多个模型 + 一次热重载（operator tier）。
pub async fn delete_models_batch(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Json(req): Json<DeleteBatchRequest>,
) -> Result<Json<DeleteBatchResponse>, AdminError> {
    let result = delete_models_batch_inner(&state, &req.aliases).await;
    let audit_result = match &result {
        Ok(_) => AuditResult::Ok,
        Err(e) => AuditResult::Error(e.message.clone()),
    };
    // target = 实删别名（审计可归因「批量删了哪些」）。
    let target = result
        .as_ref()
        .ok()
        .map(|r| r.removed.join(","))
        .filter(|s| !s.is_empty());
    audit_admin_action(
        &state,
        "provider.delete",
        target,
        audit_result,
        actor.as_str(),
    )
    .await;
    result.map(Json)
}
