//! `MatrixCompiler` —— 把发现草稿（[`DiscoveryReport`]）译成 P1.6 矩阵的运行期 entry（[`OwnedModelEntry`]）。
//!
//! 经 `fflocore-providers` 重构后的**同一条 render 路径**（[`fflocore_providers::render_owned`]）出 TZ `[models.*]`
//! TOML（与编译期 `MATRIX` 字节同构），由 kernel 既有 `embedded(config_file)` 加载——**零侵入**接入 P1.6a 矩阵
//! （plan 决策 4 的 const↔runtime 接缝）。
//!
//! MVP 仅译 **Chat / OpenAI 兼容**路径（国产 shim 主形态：`type=openai` + 自定义 `api_base`，正是现矩阵全部 shim 的样子）；
//! Anthropic/Gemini 原生映射、embedding 出栈（IR 未建模，决策 5）留 D3+。
//! **发现只推荐**（对齐 plan 决策 3）：译出的 entry 是**草稿**，须经管理员审核启用后才落 routing。

use std::collections::{BTreeMap, BTreeSet};

use fflocore_providers::{
    NATIVE_VARIANT_SEP, OwnedModelEntry, PROTO_TOKEN_ANTHROPIC, ProviderKind, native_variant_alias,
};

use crate::native_price::canonical_model_id;
use crate::prober::{DiscoveryReport, messages_api_base, select_anthropic_endpoint};
use crate::protocol::WireProtocol;

/// 编译选项：routing 键 + 凭证 env 变量名。
///
/// `provider_key` 须 **bare-key 安全**（小写、`[a-z0-9-]`）——它会作为 TZ `[models."alias".providers.<key>]`
/// 的**裸表键**出帧，含点/空格会被 TOML 解析成嵌套表。用 [`Self::from_provider_id`] 自动规范化。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompileOptions {
    pub provider_key: String,
    pub api_key_env: String,
}

impl CompileOptions {
    /// 从 provider_id 派生默认选项：routing 键 = 规范化 id；env = `<UPPER>_API_KEY`（`-`→`_`）。
    ///
    /// 已知 provider 宜由调用方改用种子的真实 env（如 `XIAOMI_API_KEY`）覆盖 `api_key_env`（D3b Admin 向导接）。
    pub fn from_provider_id(provider_id: &str) -> Self {
        let provider_key = sanitize_provider_key(provider_id);
        let api_key_env = format!(
            "{}_API_KEY",
            provider_key.to_ascii_uppercase().replace('-', "_")
        );
        Self {
            provider_key,
            api_key_env,
        }
    }
}

/// 把发现草稿译成运行期矩阵 entry（**仅 Chat/OpenAI 兼容**路径）。
///
/// 守门：仅当 provider 实测 Chat 端点存活（`live_protocols ∋ Chat`）才译——不给不说 Chat 的 provider 造 openai shim；
/// 逐模型再过滤 `protocols ∋ Chat`（embedding-only 等模型跳过）。`api_base = {root}/v1/`（**尾斜杠**：TZ openai
/// provider 以 URL join 追加 `chat/completions`，无尾斜杠会吞掉 `/v1`，见 providers 矩阵注释）。
/// 上游 `model_id` → **网关别名**：剥掉 `厂商/` 命名空间前缀（NVIDIA NIM / OpenRouter 风格的
/// `deepseek-ai/deepseek-v4-flash`、`z-ai/glm-5.1`），只保留末段作客户端调用名。
///
/// 为什么要剥：同一个模型经不同渠道接入时，上游命名不同（DeepSeek 官网新模型叫 `deepseek-flash`、部分
/// provider 叫 `deepseek-v4.1-flash`）。别名直接沿用上游全名，就会在网关里变成**两个互不相干的模型**，
/// 各自一条单路 failover 链——真机上正是如此（同一模型两条目、删一把 key 便各自受影响）。归一化后二者
/// 落到同一别名，由 apply 的既有合并逻辑并进**同一条 failover 链**（多 provider 共存）。
/// `upstream_model` 始终保留全名，路由发上游、计费归因、`upstream_model` 列追溯均不受影响。
fn strip_vendor_namespace(model_id: &str) -> &str {
    match model_id.rsplit_once('/') {
        // 末段非空才剥（`a/` 这种畸形 id 保持原样，绝不产出空别名）。
        Some((_, tail)) if !tail.is_empty() => tail,
        _ => model_id,
    }
}

fn canonical_alias(model_id: &str) -> &str {
    canonical_model_id(strip_vendor_namespace(model_id))
}

fn semantic_family_key(model_id: &str) -> String {
    let short = strip_vendor_namespace(model_id);
    if matches!(short, "deepseek-flash" | "deepseek-v4.1-flash") {
        let canonical = canonical_model_id(short);
        match model_id.rsplit_once('/') {
            Some((namespace, _)) => format!("{namespace}/{canonical}"),
            None => canonical.to_string(),
        }
    } else {
        model_id.to_string()
    }
}

/// 本次发现结果的 `model_id → 别名` 映射（剥前缀 + **同批冲突回退**）。
///
/// 冲突回退：若同一 provider 的两个不同 model_id 剥完撞同一个别名（`a/x` 与 `b/x`，或 `x` 与 `a/x`），
/// 无法判定它们是不是同一模型 —— 一律**退回各自全名**，宁可多两条目也不静默把两个模型并成一个。
/// 跨 provider 的同名归并才是本机制的目标，那发生在 apply 合并阶段、且有别名冲突语义兜底。
fn alias_map(models: &[crate::ResolvedModel]) -> BTreeMap<String, String> {
    let mut claims: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for m in models {
        claims
            .entry(canonical_alias(&m.model_id))
            .or_default()
            .push(&m.model_id);
    }
    let mut out = BTreeMap::new();
    for (alias, ids) in claims {
        let families: BTreeSet<String> = ids.iter().map(|id| semantic_family_key(id)).collect();
        for id in &ids {
            // 独占该别名才用短名；有争抢 → 全部退回全名。
            // 已知的 DeepSeek Flash 版本别名只是同一模型族，不触发冲突回退；历史 v4-flash 不在此列。
            let resolved = if ids.len() == 1 || families.len() == 1 {
                alias
            } else {
                *id
            };
            out.insert((*id).to_string(), resolved.to_string());
        }
    }
    out
}

pub fn compile_chat_entries(
    report: &DiscoveryReport,
    opts: &CompileOptions,
) -> Vec<OwnedModelEntry> {
    if !report.live_protocols.contains(&WireProtocol::Chat) {
        return Vec::new();
    }
    // api_base 逐模型取**其来源活 Chat 端点 base**（带尾斜杠）——多活 Chat 端点（`/v1` ∥ `/openai/v1` ∥
    // `/compatible-mode/v1`）时，只在前缀端点列出的模型须落自己的前缀基址，不能都套首端点（否则运行时 404；
    // codex 复核 PR #24）。`chat_model_bases` 由 discover 逐模型记来源端点；无记录则回退首个实测活 Chat 端点
    // （再无则 `{root}/v1`）。尾斜杠：TZ openai provider 以 URL join 追加 `chat/completions`，无尾斜杠会吞掉末段。
    let fallback_base = report
        .endpoints
        .iter()
        .find(|e| e.protocol == WireProtocol::Chat && e.alive == Some(true))
        .map(|e| e.base_url.trim_end_matches('/').to_string())
        .unwrap_or_else(|| format!("{}/v1", report.root.trim_end_matches('/')));
    let aliases = alias_map(&report.models);
    let mut preferred_model_ids = BTreeMap::new();
    for m in report
        .models
        .iter()
        .filter(|m| m.protocols.contains(&WireProtocol::Chat))
    {
        let alias = aliases
            .get(&m.model_id)
            .cloned()
            .unwrap_or_else(|| m.model_id.clone());
        let replace = preferred_model_ids
            .get(&alias)
            .map(|current: &String| {
                (
                    strip_vendor_namespace(&m.model_id) != alias,
                    m.model_id.as_str(),
                ) < (strip_vendor_namespace(current) != alias, current.as_str())
            })
            .unwrap_or(true);
        if replace {
            preferred_model_ids.insert(alias, m.model_id.clone());
        }
    }
    let mut emitted_aliases = BTreeSet::new();
    report
        .models
        .iter()
        .filter(|m| m.protocols.contains(&WireProtocol::Chat))
        .filter_map(|m| {
            let alias = aliases
                .get(&m.model_id)
                .cloned()
                .unwrap_or_else(|| m.model_id.clone());
            if preferred_model_ids.get(&alias) != Some(&m.model_id) {
                return None;
            }
            if !emitted_aliases.insert(alias.clone()) {
                return None;
            }
            let base = report
                .chat_model_bases
                .get(&m.model_id)
                .map(|b| b.trim_end_matches('/'))
                .unwrap_or(fallback_base.as_str());
            Some(OwnedModelEntry {
                alias,
                provider_key: opts.provider_key.clone(),
                kind: ProviderKind::OpenAiCompatShim,
                tz_type: "openai".to_string(),
                upstream_model: m.model_id.clone(),
                api_base: Some(format!("{base}/")),
                api_key_env: opts.api_key_env.clone(),
                // P2b.4：动态注入 slot = `<provider_key>_api_key`（与 MATRIX 约定一致；TZ default=dynamic::<slot>）。
                api_key_slot: format!("{}_api_key", opts.provider_key),
                note: format!(
                    "自动发现 {} —— source={:?} confidence={:?}（草稿，待审核启用）",
                    report.provider_id, m.source, m.confidence
                ),
                // 发现草稿恒为单 provider，无回退链 → 不设 failover 超时（多 provider 合并时再人工指定主 provider）。
                failover_timeout_ms: None,
            })
        })
        .collect()
}

// ───────────────────────── 原生协议变体编译（P3 协议原生路由） ─────────────────────────

/// 一条原生协议绑定：客户端**基名** + 入口协议 → 实际路由到的内部**变体别名**。
///
/// 网关据此（或据 [`fflocore_providers::native_variant_alias`] 同款约定正向构造候选名再查活配置）把基名改写成
/// 原生变体——命中即 messages/responses/gemini 直打原生端点，不经 chat 翻译。compile 出栈供 admin/前端展示。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolBinding {
    /// 客户端调用名（chat 基名，如 `mimo-v2.5`）。
    pub base_alias: String,
    /// 该变体原生服务的入口协议。
    pub protocol: WireProtocol,
    /// 路由到的内部 TZ 模型名（如 `mimo-v2.5#anthropic`）。
    pub variant_alias: String,
}

/// 把发现草稿里**已确认原生支持非-chat 协议**的模型，各译成一条原生变体 entry（type=该协议原生 + 自定义
/// `api_base` 指向上游原生端点）+ 一条 [`ProtocolBinding`]。
///
/// `native`：逐模型确认的原生协议集（决策③ 主动探测产出，PR-2 接入；chat 不在此——chat 走
/// [`compile_chat_entries`] 的基名 entry）。MVP 仅实现 **Anthropic Messages** 原生（Gemini/Responses 原生留后续）。
///
/// 守门：仅当 provider 实测对应原生端点**存活**才译（标了 anthropic 原生但端点没活 → 跳过，不造死配置）。
/// 变体与基名 chat 变体**同凭证槽** `<provider_key>_api_key`（同一上游 key），无 failover 链。
/// 出栈 entry 仍是**草稿**，须经管理员审核启用（对齐 [`compile_chat_entries`] 的发现只推荐纪律）。
pub fn compile_native_variants(
    report: &DiscoveryReport,
    opts: &CompileOptions,
    native: &BTreeMap<String, BTreeSet<WireProtocol>>,
) -> (Vec<OwnedModelEntry>, Vec<ProtocolBinding>) {
    let mut entries = Vec::new();
    let mut bindings = Vec::new();

    // Anthropic 原生 api_base（provider 级，全模型共用）：仅当 anthropic 端点实测存活才有值。
    let anthropic_base = anthropic_native_api_base(report);
    // 变体只挂在有 chat 基名（[`compile_chat_entries`] 会产出）的模型下——基名 = 客户端调用名，变体 `base#proto`
    // 是其内部子项。provider 不说 chat 时无任何 chat 基名 → 不造任何变体（否则全是孤儿）。
    let provider_speaks_chat = report.live_protocols.contains(&WireProtocol::Chat);
    // 变体必须挂在**归一化后的基名**下：基名由 compile_chat_entries 按同一张表产出，
    // 用原始 model_id 造变体会让 `get_live_models` 的 fold 找不到基名、变体沦为孤儿。
    let aliases = alias_map(&report.models);
    let mut emitted_aliases = BTreeSet::new();

    for m in &report.models {
        let Some(protos) = native.get(&m.model_id) else {
            continue;
        };
        // grok PR-2 P2：只为**会有 chat 基名**的模型造变体（与 compile_chat_entries 同款 chat 门）。否则该变体是
        // 孤儿——apply 后能落配置、但 `get_live_models` 的 fold 会按"无基名"丢弃它 → "加了却看不见"。anthropic-only
        // 模型（resolver 判无 chat / provider 不说 chat）直接以 anthropic 为基名的编译路径留后续，本期不造孤儿。
        if !provider_speaks_chat || !m.protocols.contains(&WireProtocol::Chat) {
            continue;
        }
        // `#` 是变体名保留分隔符（与 gateway `filter_models` 同款 `contains('#')` 约定）。若上游 model_id 本身
        // 含 `#`（极罕见），无法干净构造 `base#anthropic` 变体（且其 chat 基名也已被客户端过滤误杀）→ 跳过不造变体。
        if m.model_id.contains(NATIVE_VARIANT_SEP) {
            continue;
        }
        let base_alias = aliases
            .get(&m.model_id)
            .cloned()
            .unwrap_or_else(|| m.model_id.clone());
        if !emitted_aliases.insert(base_alias.clone()) {
            continue;
        }
        // 协议集稳定有序（BTreeSet），变体落表确定性。
        for proto in protos {
            if *proto == WireProtocol::AnthropicMessages {
                let Some(base) = anthropic_base.as_deref() else {
                    continue; // 标了 anthropic 原生但端点没活 → 不造死配置。
                };
                let variant = native_variant_alias(&base_alias, PROTO_TOKEN_ANTHROPIC);
                entries.push(OwnedModelEntry {
                    alias: variant.clone(),
                    // 变体 provider 子表键（bare-key 安全：基键 + `-anthropic`）。
                    provider_key: format!("{}-anthropic", opts.provider_key),
                    // 复用 TZ 原生 anthropic 适配（type=anthropic）+ 自定义 api_base 指向上游 /anthropic 端点。
                    kind: ProviderKind::NativeViaKernel,
                    tz_type: "anthropic".to_string(),
                    upstream_model: m.model_id.clone(),
                    api_base: Some(base.to_string()),
                    // 与基名 chat 变体**同槽**（同一上游 key）：org 注入 `<provider_key>_api_key` 即两变体通用。
                    api_key_env: opts.api_key_env.clone(),
                    api_key_slot: format!("{}_api_key", opts.provider_key),
                    note: format!(
                        "自动发现原生 Anthropic Messages 变体：{} → {}（messages 协议直打原生端点、不经 chat 翻译；草稿，待审核启用）",
                        m.model_id, variant
                    ),
                    failover_timeout_ms: None,
                });
                bindings.push(ProtocolBinding {
                    base_alias: base_alias.clone(),
                    protocol: WireProtocol::AnthropicMessages,
                    variant_alias: variant,
                });
            }
        }
    }
    (entries, bindings)
}

// ───────────────────────── Gemini 原生协议编译（Google AI Studio 发现） ─────────────────────────

/// 官方 Google AI Studio host。TZ `google_ai_studio_gemini` provider 端点**硬编码**至
/// `generativelanguage.googleapis.com`（`GoogleAIStudioGeminiProvider::new` 仅收 model_name + credentials、
/// **无 api_base 参数**）——故仅此 host 能产出**可路由**的 Gemini 原生 entry；代理/自定义端点即便探到 Gemini
/// 活，产了也打不通官方域、反成死配置，故守门拒之。
const GOOGLE_AI_STUDIO_HOST: &str = "generativelanguage.googleapis.com";

/// 生成类（图像/视频）模型名标记——走 genmedia 旁路子系统（ADR 0017，`fflocore-genmedia`），**不进** chat 路由
/// 目录（其异步 job / 二进制产物 / 非 token 计费与 chat 推理面根本不同）。名字启发式：Gemini 家族出图/出视频
/// 模型名含 `image`/`veo`/`nano-banana`（如 `gemini-3-pro-image`、`veo-3.1-generate-preview`、`imagen-4`——
/// `imagen` 已由 `image` 子串覆盖，无需单列）。
/// ⚠️ 子串启发式（grok review P2）：今天 Gemini 家族里含 `image` 的都是出图模型、纯文本/多模态理解模型
/// （如 `gemini-2.5-pro`）名字不含这些词，故误判风险低；将来若出现名字含 `image` 的非生成模型，须收紧为显式名单。
fn is_generative_media_model(model_id: &str) -> bool {
    let m = model_id.to_ascii_lowercase();
    m.contains("image") || m.contains("veo") || m.contains("nano-banana")
}

/// `root` 的 host 是否为官方 Google AI Studio 域（精确 host 比对，忽略大小写）。纯字符串提取（discovery
/// 无 url 依赖）：去 scheme → 取 authority（首个 `/` 前）→ 去 userinfo（`@` 后）→ 去端口（`:` 前）。
fn is_google_ai_studio_root(root: &str) -> bool {
    let after_scheme = root.split("://").nth(1).unwrap_or(root);
    let authority = after_scheme.split('/').next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = host_port.split(':').next().unwrap_or(host_port);
    host.eq_ignore_ascii_case(GOOGLE_AI_STUDIO_HOST)
}

/// 本次发现是否为**官方 Google AI Studio 的 Gemini 发现**（探到 Gemini 活 + root 是官方域）。
///
/// 决定 [`compile_gemini_entries`] 是否产出（守门），也供 `add_provider_inner` 决定**整体丢弃 chat shim**：
/// 官方 Google 域上探针会把 `/v1/models` 误判为 Chat 活 → [`compile_chat_entries`] 产的 `type=openai` shim
/// **全是坏的**（Google 真 chat 在 `/v1beta/openai/`、非 `/v1` → 运行时 404）。故官方 Gemini 发现时 chat shim
/// 应整体作废、只留 Gemini 原生——**含**被 [`is_generative_media_model`] 排除的生成类模型（它们既不入 Gemini
/// 原生也不入 chat，正确地走 genmedia 旁路、不进 chat 草稿，杜绝「genmedia 模型被加成坏 chat shim」）。
pub fn is_official_gemini_discovery(report: &DiscoveryReport) -> bool {
    report.live_protocols.contains(&WireProtocol::Gemini) && is_google_ai_studio_root(&report.root)
}

/// 把"探到 Gemini 端点活"的官方 Google AI Studio provider 的模型，编译成 Gemini 原生**基名** entry
/// （`type=google_ai_studio_gemini`，TZ 自带端点+鉴权，**无 api_base**）。
///
/// 守门：① `live_protocols ∋ Gemini`（探到 `/v1beta` 活）；② root host 为官方 Google AI Studio 域
/// （TZ 端点硬编码、无 api_base 覆盖——见 [`GOOGLE_AI_STUDIO_HOST`]）。逐模型过滤：排除 embedding-only
/// 与生成类（图像/视频走 genmedia 旁路，见 [`is_generative_media_model`]）。
///
/// 与 [`compile_chat_entries`] 不同：Google AI Studio **无 chat 基名**，Gemini 模型**本身即基名**（非变体——
/// 不像 anthropic 变体须挂在 chat 基名下）。
/// ⚠️ 当 Google `/v1/models` 被探针误判为 Chat 活时，[`compile_chat_entries`] 会对同模型产 `type=openai` shim
/// （**坏**：Google 真 chat 在 `/v1beta/openai/`、非探针探的 `/v1` → 运行时 404）——调用方须按 alias 去重、
/// **Gemini 原生优先**（见 `add_provider_inner` 的合并逻辑）。
pub fn compile_gemini_entries(
    report: &DiscoveryReport,
    opts: &CompileOptions,
) -> Vec<OwnedModelEntry> {
    // 守门：探到 Gemini 活 + 官方 Google AI Studio 域（TZ 端点硬编码、自定义端点跑不通）。见
    // [`is_official_gemini_discovery`]——同闸也驱动 add_provider 丢弃坏 chat shim。
    if !is_official_gemini_discovery(report) {
        return Vec::new();
    }
    let aliases = alias_map(&report.models);
    report
        .models
        .iter()
        // 生成类（图/视频）走 genmedia 旁路，不进 chat 目录。
        .filter(|m| !is_generative_media_model(&m.model_id))
        // 至少会一种非-embedding 协议才入目录：空协议集（探针未确认任何能力 → 死草稿）与 embedding-only
        // （非 generateContent 目标）均被此谓词排除。
        .filter(|m| m.protocols.iter().any(|p| *p != WireProtocol::Embeddings))
        .map(|m| OwnedModelEntry {
            alias: aliases
                .get(&m.model_id)
                .cloned()
                .unwrap_or_else(|| m.model_id.clone()),
            provider_key: opts.provider_key.clone(),
            kind: ProviderKind::NativeViaKernel,
            tz_type: "google_ai_studio_gemini".to_string(),
            upstream_model: m.model_id.clone(),
            // TZ google_ai_studio_gemini 自带官方端点，无 api_base（守门②已保证 root 即官方域）。
            api_base: None,
            api_key_env: opts.api_key_env.clone(),
            // P2b.4 动态注入 slot = `<provider_key>_api_key`（与基名 chat/anthropic 变体同约定）。
            api_key_slot: format!("{}_api_key", opts.provider_key),
            note: format!(
                "自动发现 Gemini 原生 {} —— source={:?} confidence={:?}（草稿，待审核启用）",
                report.provider_id, m.source, m.confidence
            ),
            failover_timeout_ms: None,
        })
        .collect()
}

/// 从实测**活**的 Anthropic 端点推出 TZ anthropic provider 的 `api_base`（= messages 父目录；TZ 自动补
/// `/messages`，见 `tensorzero_core::providers::anthropic::get_messages_url`）。端点选择与布局推导均复用
/// prober 端点域纯函数（[`select_anthropic_endpoint`] + [`messages_api_base`]），与逐模型原生探测**同偏好**，
/// 不在此重复。无活端点 → `None`（compile 跳过该协议变体）。
fn anthropic_native_api_base(report: &DiscoveryReport) -> Option<String> {
    select_anthropic_endpoint(&report.endpoints).map(|e| messages_api_base(&e.base_url))
}

/// provider_id → bare-key 安全 routing 键：小写 + 非 `[a-z0-9]` 折为单个 `-` + 去首尾 `-`。
fn sanitize_provider_key(id: &str) -> String {
    let mut out = String::with_capacity(id.len());
    let mut prev_dash = false;
    for c in id.to_ascii_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_matches('-').to_string()
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;
    use crate::protocol::{Capability, Confidence, Provenance};
    use crate::resolver::ResolvedModel;

    fn resolved(model_id: &str, protocols: &[WireProtocol]) -> ResolvedModel {
        ResolvedModel {
            provider_id: "xiaomi-token-plan-sgp".to_string(),
            model_id: model_id.to_string(),
            protocols: protocols.iter().copied().collect(),
            capability: Capability::default(),
            source: Provenance::SeedModelsDev,
            confidence: Confidence::High,
        }
    }

    /// 一份发现草稿：provider 说 Chat + Anthropic；一个 Chat 模型 + 一个纯 embedding 模型。
    fn report() -> DiscoveryReport {
        DiscoveryReport {
            provider_id: "xiaomi-token-plan-sgp".to_string(),
            root: "https://token-plan-sgp.xiaomimimo.com".to_string(),
            endpoints: Vec::new(),
            live_protocols: BTreeSet::from([WireProtocol::Chat, WireProtocol::AnthropicMessages]),
            models: vec![
                resolved("mimo-v2.5", &[WireProtocol::Chat]),
                resolved("text-embedding-foo", &[WireProtocol::Embeddings]),
            ],
            native_protocols: BTreeMap::new(),
            anthropic_auth_scheme: None,
            chat_model_bases: BTreeMap::new(),
        }
    }

    /// 别名剥厂商前缀：NVIDIA NIM / OpenRouter 风格的 `厂商/模型` 只保留末段作客户端调用名，
    /// upstream_model 仍是全名。这样同一模型经不同渠道接入会落到**同一别名**，由 apply 并进同一条
    /// failover 链，而不是各自成为独立单路模型（真机反馈：nvidia 的 deepseek-ai/deepseek-v4-flash
    /// 与 deepseek 官方的 deepseek-v4-flash 成了两个模型）。
    #[test]
    fn chat_alias_strips_vendor_namespace_keeps_upstream_full_name() {
        let mut r = report();
        r.models = vec![
            resolved("deepseek-ai/deepseek-v4-flash", &[WireProtocol::Chat]),
            resolved("z-ai/glm-5.1", &[WireProtocol::Chat]),
            resolved("deepseek-v4-pro", &[WireProtocol::Chat]), // 无前缀 → 原样
        ];
        let opts = CompileOptions {
            provider_key: "nvidia".to_string(),
            api_key_env: "NVIDIA_API_KEY".to_string(),
        };
        let entries = compile_chat_entries(&r, &opts);
        let pairs: Vec<(&str, &str)> = entries
            .iter()
            .map(|e| (e.alias.as_str(), e.upstream_model.as_str()))
            .collect();
        assert!(
            pairs.contains(&("deepseek-v4-flash", "deepseek-ai/deepseek-v4-flash")),
            "别名应剥前缀、上游保全名: {pairs:?}"
        );
        assert!(
            pairs.contains(&("glm-5.1", "z-ai/glm-5.1")),
            "z-ai/ 前缀同样剥: {pairs:?}"
        );
        assert!(
            pairs.contains(&("deepseek-v4-pro", "deepseek-v4-pro")),
            "无前缀的原样不动: {pairs:?}"
        );
    }

    #[test]
    fn deepseek_flash_aliases_share_official_model_identity() {
        let mut r = report();
        r.models = vec![
            resolved("deepseek-v4.1-flash", &[WireProtocol::Chat]),
            resolved("deepseek-flash", &[WireProtocol::Chat]),
        ];
        let entries = compile_chat_entries(&r, &CompileOptions::from_provider_id("relay"));
        assert_eq!(entries.len(), 1, "同一 provider 的官方别名不应生成重复模型");
        assert_eq!(entries[0].alias, "deepseek-flash");
        assert_eq!(
            entries[0].upstream_model, "deepseek-flash",
            "同一别名存在多个上游时应按固定规则选择"
        );

        r.models.reverse();
        let entries = compile_chat_entries(&r, &CompileOptions::from_provider_id("relay"));
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].upstream_model, "deepseek-flash",
            "交换上游返回顺序不应改变实际路由"
        );
    }

    #[test]
    fn namespaced_deepseek_flash_aliases_only_merge_within_one_namespace() {
        let mut r = report();
        r.models = vec![
            resolved("deepseek/deepseek-flash", &[WireProtocol::Chat]),
            resolved("deepseek/deepseek-v4.1-flash", &[WireProtocol::Chat]),
        ];
        let entries = compile_chat_entries(&r, &CompileOptions::from_provider_id("relay"));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].alias, "deepseek-flash");

        r.models
            .push(resolved("other/deepseek-v4.1-flash", &[WireProtocol::Chat]));
        let entries = compile_chat_entries(&r, &CompileOptions::from_provider_id("relay"));
        let aliases: BTreeSet<&str> = entries.iter().map(|entry| entry.alias.as_str()).collect();
        assert_eq!(entries.len(), 3);
        assert!(aliases.contains("deepseek/deepseek-flash"));
        assert!(aliases.contains("deepseek/deepseek-v4.1-flash"));
        assert!(aliases.contains("other/deepseek-v4.1-flash"));
    }

    #[test]
    fn historical_deepseek_v4_flash_stays_separate_from_official_flash() {
        let mut r = report();
        r.models = vec![
            resolved("deepseek-v4-flash", &[WireProtocol::Chat]),
            resolved("deepseek-v4.1-flash", &[WireProtocol::Chat]),
        ];
        let entries = compile_chat_entries(&r, &CompileOptions::from_provider_id("relay"));
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().any(|e| {
            e.alias == "deepseek-v4-flash" && e.upstream_model == "deepseek-v4-flash"
        }));
        assert!(
            entries.iter().any(|e| {
                e.alias == "deepseek-flash" && e.upstream_model == "deepseek-v4.1-flash"
            })
        );
    }

    /// 同批冲突回退：两个不同上游 id 剥完撞同一别名时，无法判定是否同一模型 → 一律退回全名，
    /// 宁可多两条目也不静默把两个模型并成一个。
    #[test]
    fn chat_alias_falls_back_to_full_id_on_collision() {
        let mut r = report();
        r.models = vec![
            resolved("a/dup-model", &[WireProtocol::Chat]),
            resolved("b/dup-model", &[WireProtocol::Chat]),
            resolved("plain", &[WireProtocol::Chat]),
            resolved("ns/plain", &[WireProtocol::Chat]), // 与无前缀的 plain 撞车
        ];
        let opts = CompileOptions {
            provider_key: "nvidia".to_string(),
            api_key_env: "NVIDIA_API_KEY".to_string(),
        };
        let aliases: Vec<String> = compile_chat_entries(&r, &opts)
            .into_iter()
            .map(|e| e.alias)
            .collect();
        assert!(
            aliases.contains(&"a/dup-model".to_string())
                && aliases.contains(&"b/dup-model".to_string()),
            "两个不同上游撞同名 → 都退回全名: {aliases:?}"
        );
        assert!(
            aliases.contains(&"ns/plain".to_string()) && aliases.contains(&"plain".to_string()),
            "带前缀者与既有无前缀同名者撞车 → 前者退回全名: {aliases:?}"
        );
    }

    /// 原生变体必须挂在**归一化后的基名**下（`deepseek-v4-flash#anthropic`），否则 get_live_models 的
    /// fold 找不到基名、变体沦为孤儿（加了却看不见）。
    #[test]
    fn native_variant_hangs_off_normalized_base_alias() {
        use crate::prober::ProviderEndpointEntry;
        use fflocore_types::AuthScheme;
        let mut r = report();
        r.models = vec![resolved(
            "deepseek-ai/deepseek-v4-flash",
            &[WireProtocol::Chat],
        )];
        r.endpoints = vec![ProviderEndpointEntry {
            protocol: WireProtocol::AnthropicMessages,
            base_url: "https://gw.example.com/anthropic/v1/messages".to_string(),
            auth_scheme: AuthScheme::Bearer,
            alive: Some(true),
            status: Some(405),
            evidence: "t".to_string(),
            source: Provenance::Probe,
        }];
        let native = BTreeMap::from([(
            "deepseek-ai/deepseek-v4-flash".to_string(),
            BTreeSet::from([WireProtocol::AnthropicMessages]),
        )]);
        let opts = CompileOptions {
            provider_key: "nvidia".to_string(),
            api_key_env: "NVIDIA_API_KEY".to_string(),
        };
        let (entries, bindings) = compile_native_variants(&r, &opts, &native);
        assert_eq!(
            entries.iter().map(|e| e.alias.as_str()).collect::<Vec<_>>(),
            vec!["deepseek-v4-flash#anthropic"],
            "变体名应基于归一化基名"
        );
        assert_eq!(
            bindings
                .iter()
                .map(|b| b.base_alias.as_str())
                .collect::<Vec<_>>(),
            vec!["deepseek-v4-flash"],
            "协议绑定的基名同样归一化"
        );
        assert_eq!(
            entries[0].upstream_model, "deepseek-ai/deepseek-v4-flash",
            "上游仍发全名"
        );
    }

    #[test]
    fn deepseek_flash_version_alias_hangs_off_canonical_native_variant() {
        use crate::prober::ProviderEndpointEntry;
        use fflocore_types::AuthScheme;
        let mut r = report();
        r.models = vec![resolved("deepseek-v4.1-flash", &[WireProtocol::Chat])];
        r.endpoints = vec![ProviderEndpointEntry {
            protocol: WireProtocol::AnthropicMessages,
            base_url: "https://gw.example.com/anthropic/v1/messages".to_string(),
            auth_scheme: AuthScheme::Bearer,
            alive: Some(true),
            status: Some(405),
            evidence: "t".to_string(),
            source: Provenance::Probe,
        }];
        let native = BTreeMap::from([(
            "deepseek-v4.1-flash".to_string(),
            BTreeSet::from([WireProtocol::AnthropicMessages]),
        )]);
        let (entries, bindings) =
            compile_native_variants(&r, &CompileOptions::from_provider_id("relay"), &native);
        assert_eq!(entries[0].alias, "deepseek-flash#anthropic");
        assert_eq!(bindings[0].base_alias, "deepseek-flash");
        assert_eq!(entries[0].upstream_model, "deepseek-v4.1-flash");
    }

    /// 精化-5（codex 复核 PR #24）：provider 同时有两个活 Chat 端点（`/v1` 列 alpha、`/openai/v1` 列 beta），
    /// 各模型应落**各自来源端点**的 api_base，而非都套首端点 `/v1`——否则只在前缀端点的模型草稿落错根、运行时 404。
    #[test]
    fn multi_base_chat_models_use_per_model_api_base() {
        use crate::prober::ProviderEndpointEntry;
        use fflocore_types::AuthScheme;

        let root = "https://gw.example.com";
        let chat_ep = |suffix: &str| ProviderEndpointEntry {
            protocol: WireProtocol::Chat,
            base_url: format!("{root}{suffix}"),
            auth_scheme: AuthScheme::Bearer,
            alive: Some(true),
            status: Some(200),
            evidence: String::new(),
            source: Provenance::Probe,
        };

        let mut r = report();
        r.root = root.to_string();
        r.live_protocols = BTreeSet::from([WireProtocol::Chat]);
        r.endpoints = vec![chat_ep("/v1"), chat_ep("/openai/v1")];
        r.models = vec![
            resolved("alpha", &[WireProtocol::Chat]),
            resolved("beta", &[WireProtocol::Chat]),
        ];
        // alpha 来自 /v1、beta 仅来自前缀端点 /openai/v1。
        r.chat_model_bases = BTreeMap::from([
            ("alpha".to_string(), format!("{root}/v1")),
            ("beta".to_string(), format!("{root}/openai/v1")),
        ]);

        let entries = compile_chat_entries(&r, &CompileOptions::from_provider_id("multi"));
        let alpha = entries
            .iter()
            .find(|e| e.alias == "alpha")
            .expect("alpha 应被译出");
        let beta = entries
            .iter()
            .find(|e| e.alias == "beta")
            .expect("beta 应被译出");
        let want_alpha = format!("{root}/v1/");
        let want_beta = format!("{root}/openai/v1/");
        assert_eq!(
            alpha.api_base.as_deref(),
            Some(want_alpha.as_str()),
            "alpha 来自 /v1 端点"
        );
        assert_eq!(
            beta.api_base.as_deref(),
            Some(want_beta.as_str()),
            "beta 仅来自 /openai/v1，不应被错配成 /v1/"
        );
    }

    #[test]
    fn compiles_only_chat_models_to_openai_shim() {
        let opts = CompileOptions::from_provider_id("xiaomi-token-plan-sgp");
        let entries = compile_chat_entries(&report(), &opts);
        assert_eq!(entries.len(), 1, "只译 Chat 模型，纯 embedding 跳过");
        let e = &entries[0];
        assert_eq!(e.alias, "mimo-v2.5");
        assert_eq!(e.upstream_model, "mimo-v2.5");
        assert_eq!(e.kind, ProviderKind::OpenAiCompatShim);
        assert_eq!(e.tz_type, "openai");
        assert_eq!(
            e.api_base.as_deref(),
            Some("https://token-plan-sgp.xiaomimimo.com/v1/"),
            "api_base 须尾斜杠"
        );
        assert_eq!(e.api_key_env, "XIAOMI_TOKEN_PLAN_SGP_API_KEY");
        assert_eq!(e.provider_key, "xiaomi-token-plan-sgp");
    }

    /// 端到端接缝：发现草稿 → 运行期 entry → providers 同款 render → **合法 TZ TOML**（与静态矩阵同构）。
    #[test]
    fn compiled_entries_render_to_valid_tz_toml() {
        let opts = CompileOptions::from_provider_id("xiaomi");
        let entries = compile_chat_entries(&report(), &opts);
        let toml_text = fflocore_providers::render_owned(&entries);

        let val: toml::Value = toml::from_str(&toml_text).expect("运行期 entry 应渲染成合法 TOML");
        let provider = val
            .get("models")
            .and_then(|m| m.as_table())
            .expect("[models] 表")
            .get("mimo-v2.5")
            .and_then(|m| m.get("providers"))
            .and_then(|p| p.get("xiaomi"))
            .and_then(|p| p.as_table())
            .expect("mimo-v2.5.providers.xiaomi 子表");
        assert_eq!(
            provider.get("type").and_then(|v| v.as_str()),
            Some("openai")
        );
        // P2b.4：api_key_location 现为 fallback map（inline table）：default=dynamic::<slot>、fallback=env::<VAR>。
        let loc = provider
            .get("api_key_location")
            .expect("应有 api_key_location");
        assert_eq!(
            loc.get("default").and_then(|v| v.as_str()),
            Some("dynamic::xiaomi_api_key")
        );
        assert_eq!(
            loc.get("fallback").and_then(|v| v.as_str()),
            Some("env::XIAOMI_API_KEY")
        );
        assert!(
            provider
                .get("api_base")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .ends_with("/v1/"),
            "api_base 须尾斜杠"
        );
    }

    /// 精化-4：api_base 跟随**实测活 Chat 端点**（前缀感知）而非硬编码 `/v1`——DashScope compatible-mode
    /// 草稿应落 `/compatible-mode/v1/`，否则即便探到模型，草稿也会路由到错误的根 `/v1`。
    #[test]
    fn api_base_follows_live_chat_endpoint() {
        use crate::prober::ProviderEndpointEntry;
        use fflocore_types::AuthScheme;

        let mut r = report();
        r.root = "https://dashscope.aliyuncs.com".to_string();
        r.endpoints = vec![ProviderEndpointEntry {
            protocol: WireProtocol::Chat,
            base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1".to_string(),
            auth_scheme: AuthScheme::Bearer,
            alive: Some(true),
            status: Some(200),
            evidence: String::new(),
            source: Provenance::Probe,
        }];
        let entries = compile_chat_entries(&r, &CompileOptions::from_provider_id("alibaba"));
        assert_eq!(entries.len(), 1, "只译 Chat 模型");
        assert_eq!(
            entries[0].api_base.as_deref(),
            Some("https://dashscope.aliyuncs.com/compatible-mode/v1/"),
            "api_base 应跟随实测活 Chat 端点的前缀基址（尾斜杠）"
        );
    }

    #[test]
    fn no_live_chat_endpoint_compiles_nothing() {
        let mut r = report();
        r.live_protocols = BTreeSet::from([WireProtocol::Embeddings]);
        let entries = compile_chat_entries(&r, &CompileOptions::from_provider_id("x"));
        assert!(entries.is_empty(), "provider 不说 Chat → 不造 openai shim");
    }

    #[test]
    fn sanitize_provider_key_is_bare_safe() {
        assert_eq!(
            sanitize_provider_key("Xiaomi.Token Plan"),
            "xiaomi-token-plan"
        );
        assert_eq!(sanitize_provider_key("openai"), "openai");
        assert_eq!(sanitize_provider_key("--weird__id--"), "weird-id");
    }

    // ───────── 原生协议变体编译（P3 协议原生路由） ─────────

    /// 一份带**活 Anthropic 端点**的发现草稿（MiMo `/anthropic` 前缀布局）。
    fn report_with_anthropic() -> DiscoveryReport {
        use crate::prober::ProviderEndpointEntry;
        use fflocore_types::AuthScheme;
        let mut r = report();
        r.endpoints = vec![ProviderEndpointEntry {
            protocol: WireProtocol::AnthropicMessages,
            base_url: "https://token-plan-sgp.xiaomimimo.com/anthropic".to_string(),
            auth_scheme: AuthScheme::ApiKey,
            alive: Some(true),
            status: Some(405),
            evidence: String::new(),
            source: Provenance::Probe,
        }];
        r
    }

    #[test]
    fn native_variant_compiles_anthropic_entry_and_binding() {
        let opts = CompileOptions::from_provider_id("xiaomi-token-plan-sgp");
        let native = BTreeMap::from([(
            "mimo-v2.5".to_string(),
            BTreeSet::from([WireProtocol::AnthropicMessages]),
        )]);
        let (entries, bindings) = compile_native_variants(&report_with_anthropic(), &opts, &native);

        assert_eq!(entries.len(), 1, "只 mimo-v2.5 标了 anthropic 原生");
        let e = &entries[0];
        assert_eq!(e.alias, "mimo-v2.5#anthropic");
        assert_eq!(
            e.tz_type, "anthropic",
            "原生走 TZ anthropic 适配，非 openai"
        );
        assert_eq!(e.upstream_model, "mimo-v2.5", "上游同名");
        assert_eq!(
            e.api_base.as_deref(),
            Some("https://token-plan-sgp.xiaomimimo.com/anthropic/v1/"),
            "api_base = messages 父目录、带尾斜杠（TZ 补 messages）"
        );
        // 与基名 chat 变体同凭证槽 / env（同一上游 key）。
        assert_eq!(e.api_key_slot, "xiaomi-token-plan-sgp_api_key");
        assert_eq!(e.api_key_env, "XIAOMI_TOKEN_PLAN_SGP_API_KEY");
        assert_eq!(e.provider_key, "xiaomi-token-plan-sgp-anthropic");
        assert!(
            e.failover_timeout_ms.is_none(),
            "单 provider 变体无 failover"
        );

        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].base_alias, "mimo-v2.5");
        assert_eq!(bindings[0].protocol, WireProtocol::AnthropicMessages);
        assert_eq!(bindings[0].variant_alias, "mimo-v2.5#anthropic");
    }

    #[test]
    fn native_variant_skipped_without_live_anthropic_endpoint() {
        // 标了 anthropic 原生，但发现草稿无活 anthropic 端点（endpoints 空）→ 不造死配置。
        let opts = CompileOptions::from_provider_id("xiaomi-token-plan-sgp");
        let native = BTreeMap::from([(
            "mimo-v2.5".to_string(),
            BTreeSet::from([WireProtocol::AnthropicMessages]),
        )]);
        let (entries, bindings) = compile_native_variants(&report(), &opts, &native);
        assert!(entries.is_empty(), "无活 anthropic 端点不造变体");
        assert!(bindings.is_empty());
    }

    #[test]
    fn native_variant_skips_unmarked_models() {
        // 空 native 映射（无模型确认原生）→ 即便端点活也不造变体。
        let opts = CompileOptions::from_provider_id("xiaomi-token-plan-sgp");
        let (entries, _) =
            compile_native_variants(&report_with_anthropic(), &opts, &BTreeMap::new());
        assert!(entries.is_empty(), "未确认原生的模型不造变体");
    }

    #[test]
    fn chat_plus_native_variants_render_to_valid_tz_toml() {
        // 端到端：chat 基名 entry ++ anthropic 变体 entry → 同款 render → 合法 TZ TOML，两表并存。
        let opts = CompileOptions::from_provider_id("xiaomi");
        let r = report_with_anthropic();
        let native = BTreeMap::from([(
            "mimo-v2.5".to_string(),
            BTreeSet::from([WireProtocol::AnthropicMessages]),
        )]);
        let mut entries = compile_chat_entries(&r, &opts);
        let (variants, _) = compile_native_variants(&r, &opts, &native);
        entries.extend(variants);
        let toml_text = fflocore_providers::render_owned(&entries);

        let val: toml::Value = toml::from_str(&toml_text).expect("应渲染成合法 TOML");
        let models = val
            .get("models")
            .and_then(|m| m.as_table())
            .expect("[models]");

        // 基名 chat 变体：type=openai（客户端可见、给 chat/翻译用）。
        let chat = models
            .get("mimo-v2.5")
            .and_then(|m| m.get("providers"))
            .and_then(|p| p.get("xiaomi"))
            .and_then(|p| p.as_table())
            .expect("mimo-v2.5.providers.xiaomi");
        assert_eq!(chat.get("type").and_then(|v| v.as_str()), Some("openai"));

        // 原生变体：type=anthropic + api_base 指向 /anthropic/v1/ + 上游同名。
        let anth = models
            .get("mimo-v2.5#anthropic")
            .and_then(|m| m.get("providers"))
            .and_then(|p| p.get("xiaomi-anthropic"))
            .and_then(|p| p.as_table())
            .expect("mimo-v2.5#anthropic.providers.xiaomi-anthropic");
        assert_eq!(anth.get("type").and_then(|v| v.as_str()), Some("anthropic"));
        assert_eq!(
            anth.get("api_base").and_then(|v| v.as_str()),
            Some("https://token-plan-sgp.xiaomimimo.com/anthropic/v1/")
        );
        assert_eq!(
            anth.get("model_name").and_then(|v| v.as_str()),
            Some("mimo-v2.5")
        );
    }

    #[test]
    fn native_variant_skips_model_id_with_reserved_separator() {
        // 上游 model_id 本身含 `#`（保留分隔符，极罕见）→ 不造变体（防 `base#x#anthropic` 乱配；
        // 与 gateway filter_models 的 `#` 约定一致）。
        let opts = CompileOptions::from_provider_id("x");
        let mut r = report_with_anthropic();
        r.models = vec![resolved("weird#model", &[WireProtocol::Chat])];
        let native = BTreeMap::from([(
            "weird#model".to_string(),
            BTreeSet::from([WireProtocol::AnthropicMessages]),
        )]);
        let (entries, bindings) = compile_native_variants(&r, &opts, &native);
        assert!(entries.is_empty(), "含 # 的 model_id 不造变体");
        assert!(bindings.is_empty());
    }

    #[test]
    fn native_variant_skips_model_without_chat_base() {
        // grok PR-2 P2：resolver 判为 anthropic-only（protocols 无 Chat）的模型不会有 chat 基名 →
        // 即便探测确认原生、也不造变体（否则是孤儿，apply 后 live-models 隐藏成"加了却看不见"）。
        let opts = CompileOptions::from_provider_id("x");
        let mut r = report_with_anthropic();
        r.models = vec![resolved("claude-ish", &[WireProtocol::AnthropicMessages])];
        let native = BTreeMap::from([(
            "claude-ish".to_string(),
            BTreeSet::from([WireProtocol::AnthropicMessages]),
        )]);
        let (entries, bindings) = compile_native_variants(&r, &opts, &native);
        assert!(entries.is_empty(), "无 chat 基名的模型不造变体（防孤儿）");
        assert!(bindings.is_empty());
    }

    #[test]
    fn native_variant_skips_all_when_provider_lacks_chat() {
        // provider 整体不说 chat（live_protocols 无 Chat）→ 无任何 chat 基名 → 一律不造变体。
        let opts = CompileOptions::from_provider_id("x");
        let mut r = report_with_anthropic();
        r.live_protocols = BTreeSet::from([WireProtocol::AnthropicMessages]);
        let native = BTreeMap::from([(
            "mimo-v2.5".to_string(),
            BTreeSet::from([WireProtocol::AnthropicMessages]),
        )]);
        let (entries, _) = compile_native_variants(&r, &opts, &native);
        assert!(entries.is_empty(), "provider 不说 chat → 不造变体");
    }

    // ───────── Gemini 原生协议编译（Google AI Studio 发现） ─────────

    /// 一份官方 Google AI Studio 发现草稿：root=官方域、Gemini 活、含 chat 模型/图像模型/视频模型/embedding。
    fn gemini_report() -> DiscoveryReport {
        let mut r = report();
        r.provider_id = "google".to_string();
        r.root = "https://generativelanguage.googleapis.com".to_string();
        r.live_protocols = BTreeSet::from([WireProtocol::Gemini]);
        r.models = vec![
            resolved("gemini-2.5-pro", &[WireProtocol::Gemini]),
            resolved("gemini-3-pro-image", &[WireProtocol::Gemini]), // 生成类（图像）→ 排除
            resolved("veo-3.1-generate-preview", &[WireProtocol::Gemini]), // 生成类（视频）→ 排除
            resolved("text-embedding-004", &[WireProtocol::Embeddings]), // embedding-only → 排除
        ];
        r
    }

    #[test]
    fn gemini_entries_compile_native_basenames_excluding_genmedia_and_embedding() {
        let opts = CompileOptions::from_provider_id("google");
        let entries = compile_gemini_entries(&gemini_report(), &opts);
        assert_eq!(
            entries.len(),
            1,
            "只 gemini-2.5-pro 入草稿（图像/视频/embedding 全排除）"
        );
        let e = &entries[0];
        assert_eq!(e.alias, "gemini-2.5-pro");
        assert_eq!(
            e.tz_type, "google_ai_studio_gemini",
            "Gemini 原生走 TZ google_ai_studio_gemini"
        );
        assert_eq!(e.kind, ProviderKind::NativeViaKernel);
        assert_eq!(e.upstream_model, "gemini-2.5-pro");
        assert!(e.api_base.is_none(), "TZ 内置官方端点、无 api_base");
        assert_eq!(e.api_key_slot, "google_api_key");
    }

    #[test]
    fn gemini_entries_exclude_empty_protocol_models() {
        // 空协议集（探针未确认任何能力）→ 死草稿，不入目录（防过滤器对 len==0 漏放）。
        let opts = CompileOptions::from_provider_id("google");
        // 基准：未注入空协议模型时的入目录数（避免硬编码字面量耦合 gemini_report() 内部构成）。
        let base = compile_gemini_entries(&gemini_report(), &opts).len();
        let mut r = gemini_report();
        r.models.push(resolved("mystery-model", &[])); // protocols 空集
        let entries = compile_gemini_entries(&r, &opts);
        assert!(
            !entries.iter().any(|e| e.alias == "mystery-model"),
            "空协议模型应被排除（死草稿守卫）"
        );
        assert_eq!(
            entries.len(),
            base,
            "空协议模型不增加草稿数（与未注入时基准一致）"
        );
    }

    #[test]
    fn gemini_entries_empty_without_gemini_protocol() {
        // 未探到 Gemini 活（只 Chat）→ 不产（守门①）。
        let opts = CompileOptions::from_provider_id("google");
        let mut r = gemini_report();
        r.live_protocols = BTreeSet::from([WireProtocol::Chat]);
        assert!(
            compile_gemini_entries(&r, &opts).is_empty(),
            "未探到 Gemini 活 → 不产"
        );
    }

    #[test]
    fn gemini_entries_empty_for_non_official_host() {
        // 自定义/代理端点即便探到 Gemini 活，也不产（TZ google_ai_studio_gemini 端点硬编码官方域，守门②）。
        let opts = CompileOptions::from_provider_id("proxy");
        let mut r = gemini_report();
        r.root = "https://gemini-proxy.example.com".to_string();
        assert!(
            compile_gemini_entries(&r, &opts).is_empty(),
            "非官方 host → 不产死配置"
        );
    }

    #[test]
    fn gemini_entries_render_to_valid_tz_toml() {
        // 端到端：Gemini 原生 entry → 同款 render → 合法 TZ TOML（type=google_ai_studio_gemini、无 api_base）。
        let opts = CompileOptions::from_provider_id("google");
        let entries = compile_gemini_entries(&gemini_report(), &opts);
        let toml_text = fflocore_providers::render_owned(&entries);
        let val: toml::Value = toml::from_str(&toml_text).expect("Gemini entry 应渲染成合法 TOML");
        let provider = val
            .get("models")
            .and_then(|m| m.as_table())
            .expect("[models]")
            .get("gemini-2.5-pro")
            .and_then(|m| m.get("providers"))
            .and_then(|p| p.get("google"))
            .and_then(|p| p.as_table())
            .expect("gemini-2.5-pro.providers.google 子表");
        assert_eq!(
            provider.get("type").and_then(|v| v.as_str()),
            Some("google_ai_studio_gemini")
        );
        assert_eq!(
            provider.get("model_name").and_then(|v| v.as_str()),
            Some("gemini-2.5-pro")
        );
        assert!(
            provider.get("api_base").is_none(),
            "Gemini 原生不输出 api_base（TZ 内置端点）"
        );
        let loc = provider
            .get("api_key_location")
            .expect("应有 api_key_location");
        assert_eq!(
            loc.get("default").and_then(|v| v.as_str()),
            Some("dynamic::google_api_key")
        );
    }

    #[test]
    fn is_official_gemini_discovery_gates_on_gemini_and_official_host() {
        let mut r = gemini_report(); // 官方域 + Gemini 活
        assert!(
            is_official_gemini_discovery(&r),
            "官方域 + Gemini 活 → true"
        );

        r.live_protocols = BTreeSet::from([WireProtocol::Chat]); // 无 Gemini
        assert!(!is_official_gemini_discovery(&r), "无 Gemini 活 → false");

        let mut r2 = gemini_report();
        r2.root = "https://gemini-proxy.example.com".to_string(); // 非官方域
        assert!(!is_official_gemini_discovery(&r2), "非官方域 → false");
    }

    /// grok review P1：官方 Gemini 发现时 chat shim **整批作废**（探针误判 /v1 Chat 活产的坏 shim），最终草稿
    /// 只含 Gemini 原生（排除生成类）——杜绝「genmedia 模型(image/veo)被加成坏 chat shim」。本测试复现
    /// `add_provider_inner` 的组装语义：is_official 为真则丢全部 chat，只留 gemini 原生。
    #[test]
    fn official_gemini_discovery_drops_chat_shims_keeps_only_native() {
        let opts = CompileOptions::from_provider_id("google");
        let r = gemini_report(); // gemini-2.5-pro + gemini-3-pro-image + veo + text-embedding-004
        // 探针误判：官方 Google 域同时探到 Chat 活（/v1/models 误判）。
        let mut r = r;
        r.live_protocols = BTreeSet::from([WireProtocol::Chat, WireProtocol::Gemini]);

        // compile_chat_entries 会对所有标 Chat 协议的模型产 openai shim（含 genmedia 模型——它们名字默认 Chat）。
        // 用 resolved(...&[Chat]) 模拟探针把全部模型标 Chat（官方 Google 域的真实误判）。
        r.models = vec![
            resolved(
                "gemini-2.5-pro",
                &[WireProtocol::Chat, WireProtocol::Gemini],
            ),
            resolved("gemini-3-pro-image", &[WireProtocol::Chat]),
            resolved("veo-3.1-generate-preview", &[WireProtocol::Chat]),
        ];

        let chat = compile_chat_entries(&r, &opts);
        let gemini = compile_gemini_entries(&r, &opts);
        // add_provider 组装语义：is_official → chat 全丢。
        let final_chat = if is_official_gemini_discovery(&r) {
            Vec::new()
        } else {
            chat
        };

        // chat shim 全丢（含 genmedia 模型的坏 shim）。
        assert!(
            final_chat.is_empty(),
            "官方 Gemini 发现 → chat shim 整批作废（含 genmedia 坏 shim）"
        );
        // gemini 原生只含非生成类的 gemini-2.5-pro（image/veo 排除）。
        assert_eq!(gemini.len(), 1, "只 gemini-2.5-pro 入 Gemini 原生");
        assert_eq!(gemini[0].alias, "gemini-2.5-pro");
        assert_eq!(gemini[0].tz_type, "google_ai_studio_gemini");
        // 合并后无任何 openai shim、无 genmedia 模型 entry。
        let mut all = final_chat;
        all.extend(gemini);
        assert!(
            all.iter().all(|e| e.tz_type == "google_ai_studio_gemini"),
            "最终草稿只 Gemini 原生、零 openai shim"
        );
        assert!(
            !all.iter().any(|e| is_generative_media_model(&e.alias)),
            "genmedia 模型(image/veo)不进草稿（走旁路）"
        );
    }
}
