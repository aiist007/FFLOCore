//! `fflocore-providers` —— 多 provider 接入矩阵（B 线 P1.6）。
//!
//! **声明式矩阵即单一事实源**：每个 [`ModelEntry`] 描述「客户端模型名 → 上游 provider」一条接入，
//! [`to_tz_toml`] 把矩阵降级成 TensorZero 的 `[models.*]` 配置（内核经 `FFLOCORE_TZ_CONFIG` 加载），
//! [`required_env_keys`] 汇出需要注入的上游凭证 env 变量清单。P1.7 一致性报告复用本矩阵做覆盖核验。
//!
//! 两类接入（PRD §5「先全量 OpenAI 兼容 shim → 按一致性升级原生」）：
//!   - **海外原生** [`ProviderKind::NativeViaKernel`]：直接复用 TensorZero 原生 provider（`type` 即厂商），
//!     凭证走各家默认 env 变量（OpenAI=`OPENAI_API_KEY`、Anthropic=`ANTHROPIC_API_KEY` …）。
//!   - **国产 OpenAI 兼容 shim** [`ProviderKind::OpenAiCompatShim`]：统一 TZ `type = "openai"` +
//!     自定义 `api_base`（各家兼容端点）+ 独立 `api_key_location`（`env::<厂商 KEY>`）。
//!
//! **边界纪律**：本 crate **不依赖任何 `tensorzero*`**——只产出 TZ 可吃的 TOML 文本，喂给 `fflocore-kernel`
//! 的既有 `embedded(config_file)` 路径（kernel 是唯一碰 TZ 的 crate，见 tech-doc §1.3）。
//! **clean-room 红线**：国产 shim 的 base_url/鉴权仅参考 new-api adaptor 的**设计意图**，绝不移植 AGPL 代码。
//!
//! **运行期接缝（D3）**：除编译期 [`MATRIX`]，发现子系统产出的运行期 [`OwnedModelEntry`] 经 [`render_owned`] 走
//! **同一条** render 路径出 TOML（[`ModelEntryRef`] 为统一借用视图）——故金样本零漂移，零侵入接入 discovery 的 MatrixCompiler。

/// provider 接入方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    /// 海外原生：经 L4 复用 TensorZero 原生适配（`type` 即厂商名）。
    NativeViaKernel,
    /// 国产 OpenAI 兼容 shim：TZ `type = "openai"` + 自定义 `api_base`（有损面待一致性测试量化）。
    OpenAiCompatShim,
}

impl ProviderKind {
    /// 生成 TOML 时的分组标题。
    fn section(self) -> &'static str {
        match self {
            ProviderKind::NativeViaKernel => "海外原生（复用 TensorZero 原生 provider）",
            ProviderKind::OpenAiCompatShim => "OpenAI 兼容 shim（type=openai + 自定义 api_base）",
        }
    }
}

/// 厂商类别 —— **纯展示**维度（模型目录按此汇总），与接入方式 [`ProviderKind`] **正交**：
/// `kind` 决定 render（原生 vs shim），`category` 只是目录元数据，**不影响路由 / 计费 / 配置降级**。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderCategory {
    /// 海外一方厂商（自研模型 + 自家 API：OpenAI / Anthropic / Google / Mistral / xAI / Meta …）。
    OverseasNative,
    /// 国产一方厂商（自研模型 + 自家 API：DeepSeek / 通义 / 智谱 / Kimi / 豆包 / 文心 / MiniMax …）。
    CnNative,
    /// 第三方聚合 / 推理云平台（托管他人模型：Groq / NVIDIA / OpenRouter / Together / Novita …）。
    Aggregator,
}

impl ProviderCategory {
    /// 稳定机读键（前端分组键 / API 出参；勿改）。
    pub fn key(self) -> &'static str {
        match self {
            ProviderCategory::OverseasNative => "overseas_native",
            ProviderCategory::CnNative => "cn_native",
            ProviderCategory::Aggregator => "aggregator",
        }
    }

    /// 人读标签（前端组头默认文案）。
    pub fn label(self) -> &'static str {
        match self {
            ProviderCategory::OverseasNative => "海外一方厂商",
            ProviderCategory::CnNative => "国产一方厂商",
            ProviderCategory::Aggregator => "第三方聚合平台",
        }
    }
}

/// 矩阵中的一条模型接入项 → 降级为一段 TZ `[models."alias"]` 配置。
#[derive(Debug, Clone, Copy)]
pub struct ModelEntry {
    /// 客户端调用的模型名（= TZ `[models."<alias>"]` 表名，也是 L0 路由键）。
    pub alias: &'static str,
    /// provider 子表键（= routing 引用键，如 `openai` / `qwen`；bare-key 安全：小写无点）。
    pub provider_key: &'static str,
    /// 接入方式。
    pub kind: ProviderKind,
    /// 厂商类别（**纯展示**，目录汇总用；与 `kind` 正交，不影响 render/路由/计费）。
    pub category: ProviderCategory,
    /// TZ provider `type`（原生=厂商名；shim 统一 `"openai"`）。
    pub tz_type: &'static str,
    /// 出栈给上游的真实模型名（TZ `model_name`）。
    pub upstream_model: &'static str,
    /// 自定义上游基址（shim 必填；原生留 `None` 用 TZ 默认端点）。
    pub api_base: Option<&'static str>,
    /// 凭证 env 变量名 → `api_key_location` 的 **fallback** `env::<var>`（org 无自有凭证时兜底）。
    pub api_key_env: &'static str,
    /// 动态注入 slot 名（snake_case，如 `openai_api_key`）→ `api_key_location` 的 **default** `dynamic::<slot>`。
    /// 与 `TenantCredentials`/Vault 字段名对齐（单一真源）；请求期 TZ 查 per-tenant map，缺则回落 `api_key_env`。
    pub api_key_slot: &'static str,
    /// 有损/怪癖备注（空串=无）；非空时作为 TOML 注释出帧，并喂 P1.7 升级原生判据表。
    pub note: &'static str,
    /// provider 级 failover 超时（毫秒，`None`=不限）。多 provider 回退链给**主** provider 设此值：
    /// 主在该时限内未出（首）响应即判超时 → TZ 视作 provider error → 自动回退下一个 provider。
    /// emit 映射为 TZ `timeouts.non_streaming.total_ms` + `timeouts.streaming.ttft_ms`（二者均触发 failover；
    /// 不设 `streaming.total_ms`——那会在首帧后硬砍正常长流，且无 failover 收益）。
    pub failover_timeout_ms: Option<u64>,
}

/// 矩阵项的**借用视图** —— `render` 的统一输入形态。
///
/// 编译期 [`MATRIX`]（`&'static str`）与运行期 [`OwnedModelEntry`]（`String`，发现/探测产出）都投影成它，
/// 经**同一条** render 路径出 TOML —— 这是 plan 决策 4 的 const↔runtime 接缝：消除两份 render、金样本零漂移。
#[derive(Debug, Clone, Copy)]
pub struct ModelEntryRef<'a> {
    pub alias: &'a str,
    pub provider_key: &'a str,
    pub kind: ProviderKind,
    pub tz_type: &'a str,
    pub upstream_model: &'a str,
    pub api_base: Option<&'a str>,
    pub api_key_env: &'a str,
    pub api_key_slot: &'a str,
    pub note: &'a str,
    pub failover_timeout_ms: Option<u64>,
}

impl<'a> From<&'a ModelEntry> for ModelEntryRef<'a> {
    fn from(e: &'a ModelEntry) -> Self {
        Self {
            alias: e.alias,
            provider_key: e.provider_key,
            kind: e.kind,
            tz_type: e.tz_type,
            upstream_model: e.upstream_model,
            api_base: e.api_base,
            api_key_env: e.api_key_env,
            api_key_slot: e.api_key_slot,
            note: e.note,
            failover_timeout_ms: e.failover_timeout_ms,
        }
    }
}

/// 运行期模型接入项（字段为 `String`）—— discovery 的 `MatrixCompiler` 把发现草稿译成它，经 [`render_owned`] 出
/// TZ TOML。与编译期 [`ModelEntry`] 一一对应（仅 owned vs borrowed 之别），经 [`ModelEntryRef`] 走同款 render。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedModelEntry {
    pub alias: String,
    pub provider_key: String,
    pub kind: ProviderKind,
    pub tz_type: String,
    pub upstream_model: String,
    pub api_base: Option<String>,
    pub api_key_env: String,
    pub api_key_slot: String,
    pub note: String,
    pub failover_timeout_ms: Option<u64>,
}

impl<'a> From<&'a OwnedModelEntry> for ModelEntryRef<'a> {
    fn from(e: &'a OwnedModelEntry) -> Self {
        Self {
            alias: &e.alias,
            provider_key: &e.provider_key,
            kind: e.kind,
            tz_type: &e.tz_type,
            upstream_model: &e.upstream_model,
            api_base: e.api_base.as_deref(),
            api_key_env: &e.api_key_env,
            api_key_slot: &e.api_key_slot,
            note: &e.note,
            failover_timeout_ms: e.failover_timeout_ms,
        }
    }
}

/// 内置 provider 接入矩阵（P1.6 起；backlog A 补至 ≥40 家，PRD §8 覆盖指标）。
///
/// 海外原生（`NativeViaKernel`，TZ 自带端点+鉴权）：OpenAI、Anthropic、Gemini、DeepSeek，
/// 以及 marquee Mistral、Groq、xAI、Fireworks、Together、OpenRouter。
///
/// OpenAI 兼容 shim（`type=openai` + 自定义 `api_base`）—— 国产：通义、智谱、Kimi、豆包〔thinking
/// 怪癖〕、文心〔千帆 v2 单 Bearer〕、MiniMax、小米 MiMo、商汤、英伟达 NIM、魔搭、硅基流动、阶跃星辰、
/// 腾讯混元、七牛、iFlow、z.ai 国际；海外推理云/聚合：Novita、Baseten、Nebius、HuggingFace、
/// Scaleway、OVHcloud、GitHub Models、Meta Llama API、Upstage、DigitalOcean、Vultr、Sarvam、
/// Inception、Friendli、GMI Cloud、Chutes、io.net、W&B。
///
/// 1b 补齐官方一方厂商（`category` 标一方、`kind` 仍 shim，TZ 无原生适配）：海外 Cohere、Perplexity、AI21；
/// 国产 百川、零一万物 Yi、讯飞星火。其 `api_base` 逐家 **web 核验官方文档**（models.dev 未收录或缺端点）。
///
/// 每条另带 [`ProviderCategory`]（纯展示，目录汇总用；与 `kind` 正交，不影响 render/路由/计费）。
/// 续接其他厂商 = 补一条 `ModelEntry`（base_url + key env + category；base_url 取自 vendored models.dev
/// 或官方文档实证）即可；去重 provider 数由 `distinct_provider_count_at_least_40` 测试守护 ≥40。
///
/// ⚠️ 上游 `model_name` 须对齐各厂商**实际可用模型 ID**（配置加载不校验，仅实际调用时命中）。
/// ⚠️ 各 `api_base` **必须以 `/` 结尾**：TZ openai provider 以 URL join 追加 `chat/completions`，
/// 无尾斜杠会吞掉 `/v1` 段（如 `.../v1` join `chat/completions` → `.../chat/completions`，丢了 `/v1`）。
pub const MATRIX: &[ModelEntry] = &[
    // ───── 海外原生 ─────
    ModelEntry {
        alias: "gpt-4o",
        provider_key: "openai",
        kind: ProviderKind::NativeViaKernel,
        category: ProviderCategory::OverseasNative,
        tz_type: "openai",
        upstream_model: "gpt-4o",
        api_base: None,
        api_key_env: "OPENAI_API_KEY",
        api_key_slot: "openai_api_key",
        note: "",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "claude-sonnet-5",
        provider_key: "anthropic",
        kind: ProviderKind::NativeViaKernel,
        category: ProviderCategory::OverseasNative,
        tz_type: "anthropic",
        upstream_model: "claude-sonnet-5",
        api_base: None,
        api_key_env: "ANTHROPIC_API_KEY",
        api_key_slot: "anthropic_api_key",
        note: "",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "gemini-2.5-pro",
        provider_key: "google",
        kind: ProviderKind::NativeViaKernel,
        category: ProviderCategory::OverseasNative,
        tz_type: "google_ai_studio_gemini",
        upstream_model: "gemini-2.5-pro",
        api_base: None,
        api_key_env: "GOOGLE_AI_STUDIO_API_KEY",
        api_key_slot: "google_api_key",
        note: "",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "deepseek-chat",
        provider_key: "deepseek",
        kind: ProviderKind::NativeViaKernel,
        category: ProviderCategory::CnNative,
        tz_type: "deepseek",
        upstream_model: "deepseek-chat",
        api_base: None,
        api_key_env: "DEEPSEEK_API_KEY",
        api_key_slot: "deepseek_api_key",
        note: "TZ 原生唯一覆盖的国产厂商（开箱）",
        failover_timeout_ms: None,
    },
    // DeepSeek 现行旗舰小模型名（2026-09-16 补录）：官方价目页脚注(1)「模型名请使用 `deepseek-flash`」，
    // 本体 = DeepSeek-V4.1-Flash（1M 上下文 / 最大 384K 输出），旧名 `deepseek-v4-flash` 仍可调用并计同价。
    ModelEntry {
        alias: "deepseek-flash",
        provider_key: "deepseek",
        kind: ProviderKind::NativeViaKernel,
        category: ProviderCategory::CnNative,
        tz_type: "deepseek",
        upstream_model: "deepseek-flash",
        api_base: None,
        api_key_env: "DEEPSEEK_API_KEY",
        api_key_slot: "deepseek_api_key",
        note: "DeepSeek V4.1-Flash（官方新模型名；1M 上下文 / 384K 输出）",
        failover_timeout_ms: None,
    },
    // —— marquee 全球模型厂（TZ 原生 provider；api_base=None 用 TZ 默认端点）：backlog A 补至 ≥40 ——
    ModelEntry {
        alias: "mistral-large",
        provider_key: "mistral",
        kind: ProviderKind::NativeViaKernel,
        category: ProviderCategory::OverseasNative,
        tz_type: "mistral",
        upstream_model: "mistral-large-latest",
        api_base: None,
        api_key_env: "MISTRAL_API_KEY",
        api_key_slot: "mistral_api_key",
        note: "Mistral（TZ 原生）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "groq-llama-3.3-70b",
        provider_key: "groq",
        kind: ProviderKind::NativeViaKernel,
        category: ProviderCategory::Aggregator,
        tz_type: "groq",
        upstream_model: "llama-3.3-70b-versatile",
        api_base: None,
        api_key_env: "GROQ_API_KEY",
        api_key_slot: "groq_api_key",
        note: "Groq LPU 极速推理（TZ 原生）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "grok-4",
        provider_key: "xai",
        kind: ProviderKind::NativeViaKernel,
        category: ProviderCategory::OverseasNative,
        tz_type: "xai",
        upstream_model: "grok-4",
        api_base: None,
        api_key_env: "XAI_API_KEY",
        api_key_slot: "xai_api_key",
        note: "xAI Grok（TZ 原生；model_name 按账号实际微调）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "fireworks-gpt-oss-120b",
        provider_key: "fireworks",
        kind: ProviderKind::NativeViaKernel,
        category: ProviderCategory::Aggregator,
        tz_type: "fireworks",
        upstream_model: "accounts/fireworks/models/gpt-oss-120b",
        api_base: None,
        api_key_env: "FIREWORKS_API_KEY",
        api_key_slot: "fireworks_api_key",
        note: "Fireworks AI（TZ 原生）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "together-deepseek-v3",
        provider_key: "together",
        kind: ProviderKind::NativeViaKernel,
        category: ProviderCategory::Aggregator,
        tz_type: "together",
        upstream_model: "deepseek-ai/DeepSeek-V3",
        api_base: None,
        api_key_env: "TOGETHER_API_KEY",
        api_key_slot: "together_api_key",
        note: "Together AI（TZ 原生）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "openrouter-deepseek-chat",
        provider_key: "openrouter",
        kind: ProviderKind::NativeViaKernel,
        category: ProviderCategory::Aggregator,
        tz_type: "openrouter",
        upstream_model: "deepseek/deepseek-chat",
        api_base: None,
        api_key_env: "OPENROUTER_API_KEY",
        api_key_slot: "openrouter_api_key",
        note: "OpenRouter 聚合路由（TZ 原生）",
        failover_timeout_ms: None,
    },
    // ───── 国产 OpenAI 兼容 shim ─────
    ModelEntry {
        alias: "qwen-max",
        provider_key: "qwen",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::CnNative,
        tz_type: "openai",
        upstream_model: "qwen-max",
        api_base: Some("https://dashscope.aliyuncs.com/compatible-mode/v1/"),
        api_key_env: "DASHSCOPE_API_KEY",
        api_key_slot: "qwen_api_key",
        note: "通义/阿里 DashScope 兼容端点；PRD §5.3 点名优先升级原生（高频）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "glm-4.6",
        provider_key: "zhipu",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::CnNative,
        tz_type: "openai",
        upstream_model: "glm-4.6",
        api_base: Some("https://open.bigmodel.cn/api/paas/v4/"),
        api_key_env: "ZHIPUAI_API_KEY",
        api_key_slot: "zhipu_api_key",
        note: "智谱 GLM 国内站（open.bigmodel.cn；同公司国际站见 zai）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "glm-5.2",
        provider_key: "zhipu",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::CnNative,
        tz_type: "openai",
        upstream_model: "glm-5.2",
        api_base: Some("https://open.bigmodel.cn/api/paas/v4/"),
        api_key_env: "ZHIPUAI_API_KEY",
        api_key_slot: "zhipu_api_key",
        note: "智谱 GLM-5.2 新旗舰（1M 上下文；open.bigmodel.cn 国内站，同公司国际站见 zai）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "moonshot-v1-8k",
        provider_key: "moonshot",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::CnNative,
        tz_type: "openai",
        upstream_model: "moonshot-v1-8k",
        api_base: Some("https://api.moonshot.cn/v1/"),
        api_key_env: "MOONSHOT_API_KEY",
        api_key_slot: "moonshot_api_key",
        note: "Kimi/Moonshot 兼容端点（pilot）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "kimi-k2.7-code",
        provider_key: "moonshot",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::CnNative,
        tz_type: "openai",
        upstream_model: "kimi-k2.7-code",
        api_base: Some("https://api.moonshot.cn/v1/"),
        api_key_env: "MOONSHOT_API_KEY",
        api_key_slot: "moonshot_api_key",
        note: "月之暗面 Kimi K2.7 Code 最强 Coding（256K 上下文，仅思考模式）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "doubao-seed-2.0-pro",
        provider_key: "doubao",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::CnNative,
        tz_type: "openai",
        upstream_model: "doubao-seed-2-0-pro-260215",
        api_base: Some("https://ark.cn-beijing.volces.com/api/v3/"),
        api_key_env: "ARK_API_KEY",
        api_key_slot: "doubao_api_key",
        note: "豆包 Seed 2.0 Pro（火山方舟 Ark API）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "doubao-seed-1.6-thinking",
        provider_key: "doubao",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::CnNative,
        tz_type: "openai",
        upstream_model: "doubao-seed-1.6-thinking",
        api_base: Some("https://ark.cn-beijing.volces.com/api/v3/"),
        api_key_env: "ARK_API_KEY",
        api_key_slot: "doubao_api_key",
        note: "豆包 Seed 1.6 Thinking 深度推理（火山方舟 Ark API）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "doubao-seed-2.1-pro",
        provider_key: "doubao",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::CnNative,
        tz_type: "openai",
        upstream_model: "doubao-seed-2-1-pro-260628",
        api_base: Some("https://ark.cn-beijing.volces.com/api/v3/"),
        api_key_env: "ARK_API_KEY",
        api_key_slot: "doubao_api_key",
        note: "豆包 Seed 2.1 Pro（256K 上下文；火山方舟 Ark API）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "doubao-seed-2.1-turbo",
        provider_key: "doubao",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::CnNative,
        tz_type: "openai",
        upstream_model: "doubao-seed-2-1-turbo-260628",
        api_base: Some("https://ark.cn-beijing.volces.com/api/v3/"),
        api_key_env: "ARK_API_KEY",
        api_key_slot: "doubao_api_key",
        note: "豆包 Seed 2.1 Turbo（256K 上下文，高速档；火山方舟 Ark API）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "ernie-4.0-8k",
        provider_key: "ernie",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::CnNative,
        tz_type: "openai",
        upstream_model: "ernie-4.0-8k",
        api_base: Some("https://qianfan.baidubce.com/v2/"),
        api_key_env: "QIANFAN_API_KEY",
        api_key_slot: "ernie_api_key",
        note: "文心/百度千帆 v2 兼容端点（/v2/chat/completions）；官方文档核实 v2 为单 Bearer API Key 鉴权（非旧版 AK/SK 双密钥），shim 路径正确——待 live 验证账号/模型名可用性",
        failover_timeout_ms: None,
    },
    // —— 第三方 / 自定义 OpenAI 兼容端点（用户接入；base_url 已规范化补尾斜杠）——
    ModelEntry {
        alias: "Minimax-M3",
        provider_key: "minimax",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::CnNative,
        tz_type: "openai",
        upstream_model: "MiniMax-M3",
        api_base: Some("https://mimimax.cn/v1/"),
        api_key_env: "XYMINIMAX_API_KEY",
        api_key_slot: "minimax_api_key",
        note: "第三方提供的 OpenAI 兼容端点（mimimax.cn，非官方 minimax.com）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "mimo-v2.5-pro",
        provider_key: "mimo",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::CnNative,
        tz_type: "openai",
        upstream_model: "mimo-v2.5-pro",
        api_base: Some("https://token-plan-sgp.xiaomimimo.com/v1/"),
        api_key_env: "MIMO_API_KEY",
        api_key_slot: "mimo_api_key",
        note: "小米 MiMo coding plan（SGP 区 token 端点）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "deepseek-v4-flash",
        provider_key: "sensenova",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::CnNative,
        tz_type: "openai",
        upstream_model: "deepseek-v4-flash",
        api_base: Some("https://token.sensenova.cn/v1/"),
        api_key_env: "SENSENOVA_API_KEY",
        api_key_slot: "sensenova_api_key",
        note: "商汤 token 计划端点（deepseek-v4-flash 回退链主 provider；20s 未响应即自动回退 nvidia）",
        // 主 provider：20s 内未出（首）响应即判超时 → 自动回退 nvidia（避免主挂起时干等满网关 120s）。
        failover_timeout_ms: Some(20_000),
    },
    // deepseek-v4-flash 的第二 provider：英伟达 NIM 官方端点。emit 后与上条按 alias 合并为
    // 单模型多 provider（routing=["sensenova","nvidia"]：商汤快档为主+20s failover 超时、nvidia 为末位备）。
    //
    // ⚠️ upstream 名必须带 `-0731`：NIM 侧无后缀的 `deepseek-ai/deepseek-v4-flash` 已于 2026-08-07 EOL，
    // 实测回 `410 Gone: has reached its end of life`（NIM `/v1/models` 现只列 -0731）。此处曾漏同步
    // （dev 配置早已用 -0731），致本回退链**事实单点**：商汤主 provider 一慢/一挂，failover 过来拿的是 410，
    // 请求照样死。2026-08-16 核对 NIM 模型清单后改正。改名波及三处同键表，一并核对过：
    //   · overrides.toml (nvidia, …-0731) —— ctx/max_output/replay 已有条目，无缺；
    //   · native_prices.cn.toml (nvidia, …-0731) —— 随本次补录（原键随旧名一起作废会致该腿丢价）；
    //   · tests/live_reasoning_effort.rs 的探针模型名 —— 独立字面量，同步改。
    ModelEntry {
        alias: "deepseek-v4-flash",
        provider_key: "nvidia",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::Aggregator,
        tz_type: "openai",
        upstream_model: "deepseek-ai/deepseek-v4-flash-0731",
        api_base: Some("https://integrate.api.nvidia.com/v1/"),
        api_key_env: "NVIDIA_API_KEY",
        api_key_slot: "nvidia_api_key",
        note: "英伟达 NIM 官方端点（deepseek-ai/deepseek-v4-flash-0731；无后缀版 2026-08-07 EOL 回 410）；deepseek-v4-flash 末位回退 provider（免费档延迟偏高，靠网关外层超时兜底）",
        // 末位 provider 不设 per-provider 超时：后面已无可回退者，靠网关外层 120s 兜底即可。
        failover_timeout_ms: None,
    },
    // —— backlog A：models.dev-sourced OpenAI 兼容 shim（base_url 逐字取自 vendored models.dev + 尾斜杠）——
    // upstream_model 取自 models.dev 快照（2026-06-03）；配置加载不校验，运维按账号实际可用 ID 微调。
    ModelEntry {
        alias: "novita-deepseek-v3",
        provider_key: "novita",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::Aggregator,
        tz_type: "openai",
        upstream_model: "deepseek/deepseek-v3-0324",
        api_base: Some("https://api.novita.ai/openai/"),
        api_key_env: "NOVITA_API_KEY",
        api_key_slot: "novita_api_key",
        note: "Novita AI（models.dev shim）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "baseten-deepseek-v3.1",
        provider_key: "baseten",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::Aggregator,
        tz_type: "openai",
        upstream_model: "deepseek-ai/DeepSeek-V3.1",
        api_base: Some("https://inference.baseten.co/v1/"),
        api_key_env: "BASETEN_API_KEY",
        api_key_slot: "baseten_api_key",
        note: "Baseten（models.dev shim）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "nebius-qwen3-235b",
        provider_key: "nebius",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::Aggregator,
        tz_type: "openai",
        upstream_model: "Qwen/Qwen3-235B-A22B-Instruct-2507",
        api_base: Some("https://api.tokenfactory.nebius.com/v1/"),
        api_key_env: "NEBIUS_API_KEY",
        api_key_slot: "nebius_api_key",
        note: "Nebius Token Factory（models.dev shim）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "hf-qwen3-coder-480b",
        provider_key: "huggingface",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::Aggregator,
        tz_type: "openai",
        upstream_model: "Qwen/Qwen3-Coder-480B-A35B-Instruct",
        api_base: Some("https://router.huggingface.co/v1/"),
        api_key_env: "HF_TOKEN",
        api_key_slot: "huggingface_api_key",
        note: "HuggingFace Router（models.dev shim；凭证 HF_TOKEN）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "siliconflow-qwen2.5-72b",
        provider_key: "siliconflow",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::Aggregator,
        tz_type: "openai",
        upstream_model: "Qwen/Qwen2.5-72B-Instruct",
        api_base: Some("https://api.siliconflow.com/v1/"),
        api_key_env: "SILICONFLOW_API_KEY",
        api_key_slot: "siliconflow_api_key",
        note: "硅基流动 SiliconFlow 国际（models.dev shim）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "modelscope-qwen3-235b",
        provider_key: "modelscope",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::Aggregator,
        tz_type: "openai",
        upstream_model: "Qwen/Qwen3-235B-A22B-Instruct-2507",
        api_base: Some("https://api-inference.modelscope.cn/v1/"),
        api_key_env: "MODELSCOPE_API_KEY",
        api_key_slot: "modelscope_api_key",
        note: "魔搭 ModelScope（models.dev shim）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "step-2-16k",
        provider_key: "stepfun",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::CnNative,
        tz_type: "openai",
        upstream_model: "step-2-16k",
        api_base: Some("https://api.stepfun.com/v1/"),
        api_key_env: "STEPFUN_API_KEY",
        api_key_slot: "stepfun_api_key",
        note: "阶跃星辰 StepFun（models.dev shim）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "step-3.7-flash",
        provider_key: "stepfun",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::CnNative,
        tz_type: "openai",
        upstream_model: "step-3.7-flash",
        api_base: Some("https://api.stepfun.com/v1/"),
        api_key_env: "STEPFUN_API_KEY",
        api_key_slot: "stepfun_api_key",
        note: "阶跃星辰 Step 3.7 Flash（256K 上下文，多模态 Agent；2026-05 发布）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "scaleway-llama-3.3-70b",
        provider_key: "scaleway",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::Aggregator,
        tz_type: "openai",
        upstream_model: "llama-3.3-70b-instruct",
        api_base: Some("https://api.scaleway.ai/v1/"),
        api_key_env: "SCALEWAY_API_KEY",
        api_key_slot: "scaleway_api_key",
        note: "Scaleway（models.dev shim）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "ovhcloud-gpt-oss-120b",
        provider_key: "ovhcloud",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::Aggregator,
        tz_type: "openai",
        upstream_model: "gpt-oss-120b",
        api_base: Some("https://oai.endpoints.kepler.ai.cloud.ovh.net/v1/"),
        api_key_env: "OVHCLOUD_API_KEY",
        api_key_slot: "ovhcloud_api_key",
        note: "OVHcloud AI Endpoints（models.dev shim）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "github-gpt-4o",
        provider_key: "githubmodels",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::Aggregator,
        tz_type: "openai",
        upstream_model: "openai/gpt-4o",
        api_base: Some("https://models.github.ai/inference/"),
        api_key_env: "GITHUB_TOKEN",
        api_key_slot: "githubmodels_api_key",
        note: "GitHub Models（models.dev shim；凭证 GITHUB_TOKEN）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "meta-llama-3.3-70b",
        provider_key: "llamaapi",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::OverseasNative,
        tz_type: "openai",
        upstream_model: "llama-3.3-70b-instruct",
        api_base: Some("https://api.llama.com/compat/v1/"),
        api_key_env: "LLAMA_API_KEY",
        api_key_slot: "llamaapi_api_key",
        note: "Meta Llama API 官方兼容端点（models.dev shim）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "solar-pro2",
        provider_key: "upstage",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::OverseasNative,
        tz_type: "openai",
        upstream_model: "solar-pro2",
        api_base: Some("https://api.upstage.ai/v1/solar/"),
        api_key_env: "UPSTAGE_API_KEY",
        api_key_slot: "upstage_api_key",
        note: "Upstage Solar（models.dev shim）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "do-qwen3-32b",
        provider_key: "digitalocean",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::Aggregator,
        tz_type: "openai",
        upstream_model: "alibaba-qwen3-32b",
        api_base: Some("https://inference.do-ai.run/v1/"),
        api_key_env: "DIGITALOCEAN_ACCESS_TOKEN",
        api_key_slot: "digitalocean_api_key",
        note: "DigitalOcean GenAI（models.dev shim；凭证 DIGITALOCEAN_ACCESS_TOKEN）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "vultr-minimax-m2.7",
        provider_key: "vultr",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::Aggregator,
        tz_type: "openai",
        upstream_model: "MiniMaxAI/MiniMax-M2.7",
        api_base: Some("https://api.vultrinference.com/v1/"),
        api_key_env: "VULTR_API_KEY",
        api_key_slot: "vultr_api_key",
        note: "Vultr Serverless Inference（models.dev shim）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "sarvam-105b",
        provider_key: "sarvam",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::OverseasNative,
        tz_type: "openai",
        upstream_model: "sarvam-105b",
        api_base: Some("https://api.sarvam.ai/v1/"),
        api_key_env: "SARVAM_API_KEY",
        api_key_slot: "sarvam_api_key",
        note: "Sarvam AI 印度多语（models.dev shim）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "mercury-2",
        provider_key: "inception",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::OverseasNative,
        tz_type: "openai",
        upstream_model: "mercury-2",
        api_base: Some("https://api.inceptionlabs.ai/v1/"),
        api_key_env: "INCEPTION_API_KEY",
        api_key_slot: "inception_api_key",
        note: "Inception Mercury 扩散 LLM（models.dev shim）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "qiniu-minimax-m1",
        provider_key: "qiniu",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::Aggregator,
        tz_type: "openai",
        upstream_model: "MiniMax-M1",
        api_base: Some("https://api.qnaigc.com/v1/"),
        api_key_env: "QINIU_API_KEY",
        api_key_slot: "qiniu_api_key",
        note: "七牛云 AI 推理（models.dev shim）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "iflow-deepseek-v3.2",
        provider_key: "iflow",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::Aggregator,
        tz_type: "openai",
        upstream_model: "deepseek-v3.2",
        api_base: Some("https://apis.iflow.cn/v1/"),
        api_key_env: "IFLOW_API_KEY",
        api_key_slot: "iflow_api_key",
        note: "iFlow 心流（models.dev shim）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "hunyuan-hy3-preview",
        provider_key: "hunyuan",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::CnNative,
        tz_type: "openai",
        upstream_model: "hy3-preview",
        api_base: Some("https://tokenhub.tencentmaas.com/v1/"),
        api_key_env: "TENCENT_TOKENHUB_API_KEY",
        api_key_slot: "hunyuan_api_key",
        note: "腾讯混元 TokenHub（models.dev shim）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "zai-glm-4.6",
        provider_key: "zai",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::CnNative,
        tz_type: "openai",
        upstream_model: "glm-4.6",
        api_base: Some("https://api.z.ai/api/paas/v4/"),
        api_key_env: "ZHIPU_API_KEY",
        api_key_slot: "zai_api_key",
        note: "智谱 z.ai 国际站（models.dev shim；env 复用 ZHIPU_API_KEY，与国内 zhipu 端点区分）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "zai-glm-5.2",
        provider_key: "zai",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::CnNative,
        tz_type: "openai",
        upstream_model: "glm-5.2",
        api_base: Some("https://api.z.ai/api/paas/v4/"),
        api_key_env: "ZHIPU_API_KEY",
        api_key_slot: "zai_api_key",
        note: "智谱 z.ai 国际站 GLM-5.2 新旗舰（1M 上下文；env 复用 ZHIPU_API_KEY，与国内 zhipu 端点区分）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "friendli-llama-3.3-70b",
        provider_key: "friendli",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::Aggregator,
        tz_type: "openai",
        upstream_model: "meta-llama/Llama-3.3-70B-Instruct",
        api_base: Some("https://api.friendli.ai/serverless/v1/"),
        api_key_env: "FRIENDLI_TOKEN",
        api_key_slot: "friendli_api_key",
        note: "FriendliAI Serverless（models.dev shim；凭证 FRIENDLI_TOKEN）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "gmi-deepseek-v4-pro",
        provider_key: "gmicloud",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::Aggregator,
        tz_type: "openai",
        upstream_model: "deepseek-ai/DeepSeek-V4-Pro",
        api_base: Some("https://api.gmi-serving.com/v1/"),
        api_key_env: "GMICLOUD_API_KEY",
        api_key_slot: "gmicloud_api_key",
        note: "GMI Cloud（models.dev shim）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "chutes-qwen2.5-72b",
        provider_key: "chutes",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::Aggregator,
        tz_type: "openai",
        upstream_model: "Qwen/Qwen2.5-72B-Instruct",
        api_base: Some("https://llm.chutes.ai/v1/"),
        api_key_env: "CHUTES_API_KEY",
        api_key_slot: "chutes_api_key",
        note: "Chutes（models.dev shim）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "ionet-qwen3-next-80b",
        provider_key: "ionet",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::Aggregator,
        tz_type: "openai",
        upstream_model: "Qwen/Qwen3-Next-80B-A3B-Instruct",
        api_base: Some("https://api.intelligence.io.solutions/api/v1/"),
        api_key_env: "IOINTELLIGENCE_API_KEY",
        api_key_slot: "ionet_api_key",
        note: "io.net Intelligence（models.dev shim；凭证 IOINTELLIGENCE_API_KEY）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "wandb-qwen3-235b",
        provider_key: "wandb",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::Aggregator,
        tz_type: "openai",
        upstream_model: "Qwen/Qwen3-235B-A22B-Instruct-2507",
        api_base: Some("https://api.inference.wandb.ai/v1/"),
        api_key_env: "WANDB_API_KEY",
        api_key_slot: "wandb_api_key",
        note: "Weights & Biases Inference（models.dev shim）",
        failover_timeout_ms: None,
    },
    // ───── 1b：补齐官方一方厂商（OpenAI 兼容端点，逐家 web 核验官方文档；category=一方、kind 仍 shim）─────
    // category 与 kind 正交：这些是厂商自研模型 + 自家 API（一方），但 TZ 无原生适配 → 经 OpenAI 兼容 shim 接入。
    // upstream_model 为代表模型，配置加载不校验，运维按账号实际可用 ID 微调。
    ModelEntry {
        alias: "cohere-command-r-plus",
        provider_key: "cohere",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::OverseasNative,
        tz_type: "openai",
        upstream_model: "command-r-plus",
        api_base: Some("https://api.cohere.ai/compatibility/v1/"),
        api_key_env: "COHERE_API_KEY",
        api_key_slot: "cohere_api_key",
        note: "Cohere 官方 OpenAI 兼容端点（/compatibility/v1）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "perplexity-sonar-pro",
        provider_key: "perplexity",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::OverseasNative,
        tz_type: "openai",
        upstream_model: "sonar-pro",
        api_base: Some("https://api.perplexity.ai/"),
        api_key_env: "PERPLEXITY_API_KEY",
        api_key_slot: "perplexity_api_key",
        note: "Perplexity Sonar 官方 OpenAI 兼容端点（响应含联网检索引用）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "ai21-jamba-large",
        provider_key: "ai21",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::OverseasNative,
        tz_type: "openai",
        upstream_model: "jamba-large",
        api_base: Some("https://api.ai21.com/studio/v1/"),
        api_key_env: "AI21_API_KEY",
        api_key_slot: "ai21_api_key",
        note: "AI21 Jamba 官方 OpenAI 兼容端点（/studio/v1）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "yi-lightning",
        provider_key: "yi",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::CnNative,
        tz_type: "openai",
        upstream_model: "yi-lightning",
        api_base: Some("https://api.lingyiwanwu.com/v1/"),
        api_key_env: "YI_API_KEY",
        api_key_slot: "yi_api_key",
        note: "零一万物 Yi 官方 OpenAI 兼容端点（platform.lingyiwanwu.com；账号/模型可用性按需 live 验证）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "spark-max",
        provider_key: "iflytek",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::CnNative,
        tz_type: "openai",
        upstream_model: "generalv3.5",
        api_base: Some("https://spark-api-open.xf-yun.com/v1/"),
        api_key_env: "IFLYTEK_SPARK_API_KEY",
        api_key_slot: "iflytek_api_key",
        note: "讯飞星火官方 OpenAI 兼容 HTTP 端点；鉴权用控制台 APIPassword 作 Bearer；model 取 generalv3.5(Max)/4.0Ultra/x1 等",
        failover_timeout_ms: None,
    },
    // ───── 2026-09-16 补录：dev 活配置新上架的一方端点 + 第三方聚合端点 ─────
    //
    // ⚠️ `command`（api.commandcode.ai）是**第三方聚合端点**：转售 z-ai / 美团 / InclusionAI / Meta /
    // Poolside / DeepSeek 等**他人**模型。与 mimimax.cn 同列 [`THIRD_PARTY_RELAY_HOSTS`]——默认渲染
    // （`to_tz_toml(false)` → `config/providers.toml`）**剔除**，仅显式 opt-in 才纳入（审计 FINDING-9：
    // 客户 key + 全量正文经未审第三方转发的风险）。目录（`GET /admin/models`）照常列出，供「网关认得
    // 怎么接」的参考；dev 活配置按需手动引用（`providers.dev.toml`）。
    // 窗口/价目口径见 `config/discovery/overrides.toml` 与 `native_prices.cn.toml` 同批新段。
    ModelEntry {
        alias: "dots3-note-prev",
        provider_key: "dots",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::CnNative,
        tz_type: "openai",
        upstream_model: "dots3-note-prev",
        api_base: Some("https://note3-prev-api.askdiandian.com/v1/"),
        api_key_env: "DOTS_API_KEY",
        api_key_slot: "dots_api_key",
        note: "Dots Studio（点点）一方端点：dots3-note-prev（280B MoE / 16B 激活，512K 上下文，Apache 2.0 开源权重）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "glm-5.3-flash",
        provider_key: "command",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::Aggregator,
        tz_type: "openai",
        upstream_model: "z-ai/glm-5.3-flash",
        api_base: Some("https://api.commandcode.ai/provider/v1/"),
        api_key_env: "COMMAND_API_KEY",
        api_key_slot: "command_api_key",
        note: "Command Code 聚合端点转售智谱 GLM-5.3-Flash（1M 上下文 / 128K 输出；原厂另有 z.ai 与智谱直连）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "LongCat-2.0:free",
        provider_key: "command",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::Aggregator,
        tz_type: "openai",
        upstream_model: "meituan/LongCat-2.0:free",
        api_base: Some("https://api.commandcode.ai/provider/v1/"),
        api_key_env: "COMMAND_API_KEY",
        api_key_slot: "command_api_key",
        note: "Command Code 聚合端点转售美团 LongCat-2.0 免费档（1M 上下文 / 128K 输出；对客仍按原厂刊例价计）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "ling-3.0-flash-sante:free",
        provider_key: "command",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::Aggregator,
        tz_type: "openai",
        upstream_model: "inclusionai/ling-3.0-flash-sante:free",
        api_base: Some("https://api.commandcode.ai/provider/v1/"),
        api_key_env: "COMMAND_API_KEY",
        api_key_slot: "command_api_key",
        note: "Command Code 聚合端点转售 InclusionAI Ling 3.0 Flash Sante 免费档（262,144 上下文）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "muse-spark-1.3-contributor",
        provider_key: "command",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::Aggregator,
        tz_type: "openai",
        upstream_model: "meta/muse-spark-1.3-contributor",
        api_base: Some("https://api.commandcode.ai/provider/v1/"),
        api_key_env: "COMMAND_API_KEY",
        api_key_slot: "command_api_key",
        note: "Command Code 聚合端点转售 Meta Muse Spark 1.3 Contributor 档（1.05M 上下文）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "laguna-s-2.1-free",
        provider_key: "command",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::Aggregator,
        tz_type: "openai",
        upstream_model: "poolside/laguna-s-2.1-free",
        api_base: Some("https://api.commandcode.ai/provider/v1/"),
        api_key_env: "COMMAND_API_KEY",
        api_key_slot: "command_api_key",
        note: "Command Code 聚合端点转售 Poolside Laguna S 2.1 免费档（该 SKU 窗口 256K，非付费端的 1M）",
        failover_timeout_ms: None,
    },
    ModelEntry {
        alias: "deepseek-flash",
        provider_key: "command",
        kind: ProviderKind::OpenAiCompatShim,
        category: ProviderCategory::Aggregator,
        tz_type: "openai",
        upstream_model: "deepseek/deepseek-v4.1-flash",
        api_base: Some("https://api.commandcode.ai/provider/v1/"),
        api_key_env: "COMMAND_API_KEY",
        api_key_slot: "command_api_key",
        note: "Command Code 聚合端点的 DeepSeek V4.1-Flash 腿（同名别名主腿是 deepseek 原厂；本条在默认渲染中被中继闸剔除）",
        failover_timeout_ms: None,
    },
];

/// 内置矩阵句柄。
pub fn builtin_matrix() -> &'static [ModelEntry] {
    MATRIX
}

/// 矩阵需要注入的上游凭证 env 变量清单（去重 + 字典序，确定性）。
///
/// 同一厂商多模型（如豆包两条共用 `ARK_API_KEY`）只出一项。**缺失某项不影响内核加载**
///（`verify_credentials=false`），仅在实际调用该模型时报凭证缺失。
pub fn required_env_keys() -> Vec<&'static str> {
    let mut keys: Vec<&'static str> = MATRIX.iter().map(|e| e.api_key_env).collect();
    keys.sort_unstable();
    keys.dedup();
    keys
}

/// 第三方中继端点的已知 host：把客户 key + 全量正文经未审第三方代理转发是安全风险（审计 FINDING-9），
/// 默认从配置渲染中剔除（见 [`to_tz_toml`]），仅显式 opt-in 才纳入。
///
/// - `mimimax.cn`：非官方 minimax.com 的第三方 OpenAI 兼容端点（审计 FINDING-9 原始条目）。
/// - `api.commandcode.ai`：Command Code 聚合端点（2026-09-16 补录）——转售 z-ai / 美团 / InclusionAI /
///   Meta / Poolside / DeepSeek 等**他人**模型，同属「未审第三方转发客户 key + 全量正文」。条目仍在
///   [`MATRIX`]（目录 `GET /admin/models` 照列，供「网关认得怎么接」的参考），但**不进默认渲染**
///   （`config/providers.toml`）；dev 活配置按需手动引用。
const THIRD_PARTY_RELAY_HOSTS: &[&str] = &["mimimax.cn", "api.commandcode.ai"];

/// 该上游 `api_base` 是否落第三方中继黑名单（按 host 子串判定）。
fn is_third_party_relay(api_base: Option<&str>) -> bool {
    api_base.is_some_and(|b| THIRD_PARTY_RELAY_HOSTS.iter().any(|h| b.contains(h)))
}

/// Anthropic messages 端点**只认 `Authorization: Bearer`**（拒 Anthropic 标准 `x-api-key`）的上游 host 表。
/// TZ anthropic 适配写死 x-api-key（钉死 rev anthropic.rs:300/407）——命中本表的 provider 由内核在请求级
/// extra_headers 注入 Authorization 头（fflocore-kernel `merge_bearer_auth_headers`），x-api-key 照发、
/// 此类上游忽略之。数据源 = 发现探针实测（`DiscoveryReport::anthropic_auth_scheme == Bearer`，2026-08-04
/// 商汤实证：x-api-key → 401「Authorization Not Found」）；新增此类上游在此登记（编译期 curated，同
/// [`THIRD_PARTY_RELAY_HOSTS`] 模式）。
/// `token.sensenova.ai` = 商汤**国际版**同款 token 计划（2026-08-13 运维确认：7/8/9 号为国际版账号，
/// 只开了 sensenova-6.8-flash-lite，同样走原生 messages）。不登记的后果不是降级而是**静默死路**：
/// 该 host 的 anthropic 条目拿不到 Bearer 注入 → 只发 x-api-key → 401，且这类条目通常排在链尾，
/// 前面挡着就一直不暴露（本次即挂在 8 条链第 7、8 位、日志零命中）。
const ANTHROPIC_BEARER_HOSTS: &[&str] = &["token.sensenova.cn", "token.sensenova.ai"];

/// 从 `api_base` 提取精确 host（去 scheme → 取 authority → 去 userinfo → 去端口；纯字符串无 url 依赖，
/// 同 discovery compiler `is_google_ai_studio_root` 手法）。
fn host_of(api_base: &str) -> &str {
    let after_scheme = api_base.split("://").nth(1).unwrap_or(api_base);
    let authority = after_scheme.split('/').next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    host_port.split(':').next().unwrap_or(host_port)
}

/// 该 anthropic 型上游 `api_base` 是否需要 Bearer 鉴权注入。**精确 host 比对**（忽略大小写），
/// 与 [`is_third_party_relay`] 的子串口径刻意不同：那是剔除黑名单（误伤安全），本表驱动**凭证明文
/// 注入**（误伤 = 把 Authorization 发给 `token.sensenova.cn.evil.example` 之流），必须精确（codex 审出）。
pub fn anthropic_needs_bearer(api_base: Option<&str>) -> bool {
    api_base.is_some_and(|b| {
        let host = host_of(b);
        ANTHROPIC_BEARER_HOSTS
            .iter()
            .any(|allow| host.eq_ignore_ascii_case(allow))
    })
}

/// 把矩阵降级为 TensorZero 可加载的 `[models.*]` TOML 配置（决策 A 之外的「配置降级」，纯文本出栈）。
///
/// `allow_third_party_relay=false`（默认）剔除 [`is_third_party_relay`] 的条目（如 mimimax.cn），防默认
/// 部署把客户 key + 正文泄给未审第三方（审计 FINDING-9）；生成期显式置 `true` 才纳入（opt-in 在生成期、
/// 非网关运行期——committed `config/providers.toml` 即默认安全态）。
pub fn to_tz_toml(allow_third_party_relay: bool) -> String {
    let mut out = render(
        MATRIX
            .iter()
            .filter(|e| allow_third_party_relay || !is_third_party_relay(e.api_base))
            .map(ModelEntryRef::from),
    );
    out.push_str(OBJECT_STORAGE_DISABLED);
    out
}

/// 整份配置文件末尾追加的 `[object_storage]` 段——**识图（多模态 File 输入）的硬前提**。
///
/// TensorZero 对任何 `File` 输入（URL 与内联 base64 **皆然**）都要求配置 `[object_storage]`，未配即在
/// `into_lazy_resolved_input_message` 报 `ObjectStoreUnconfigured`（网关侧表现为 502「上游推理暂不可用」，
/// 且换模型无用——与模型无关）。FFLO 不做 TZ 侧观测性文件留存（内容留存走自建 P3b/ClickHouse），故显式
/// 声明 `disabled`：TZ 据此跳过写盘（`ObjectStoreInfo.object_store = None`、`write_file` 空转），只把图片
/// 字节转给上游 provider。
///
/// **只**由 [`to_tz_toml`]（整份文件）追加；[`render_owned`] 的**片段**产物刻意不含它——片段会被合并进
/// 既有 `config/providers.toml`，重复的 `[object_storage]` 表会让 TOML 解析直接失败。
const OBJECT_STORAGE_DISABLED: &str = r#"
# ───── 多模态 / 识图前提 ─────
# TZ 对任何 File 输入（URL 或内联 base64）都要求本段存在，否则 ObjectStoreUnconfigured → 网关 502。
# FFLO 不做 TZ 侧文件留存（内容留存走自建 ClickHouse），故显式 disabled：只转发给上游，不写对象存储。
[object_storage]
type = "disabled"
"#;

/// 把运行期 entry（发现/探测产出）渲染成同款 TZ `[models.*]` TOML —— 与编译期矩阵**同一条** render 路径，
/// 故二者字节同构（金样本仍守）。供 discovery 的 MatrixCompiler 出栈，零侵入接入 P1.6 矩阵。
pub fn render_owned(entries: &[OwnedModelEntry]) -> String {
    render(entries.iter().map(ModelEntryRef::from))
}

fn toml_string(value: &str) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{0c}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            c if c.is_control() => {
                write!(&mut out, "\\u{:04X}", c as u32).expect("写入 String 不会失败");
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn toml_key(value: &str) -> String {
    if !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        value.to_string()
    } else {
        toml_string(value)
    }
}

fn single_line_comment(value: &str) -> String {
    value.replace(['\r', '\n'], " ")
}

fn render<'a>(entries: impl Iterator<Item = ModelEntryRef<'a>>) -> String {
    let entries: Vec<ModelEntryRef<'a>> = entries.collect();

    let mut out = String::new();
    out.push_str("# FFLOCore P1.6 provider 矩阵 —— 由 `fflocore-providers` 生成，请勿手改。\n");
    out.push_str(
        "# 重新生成: cargo run -p fflocore-providers --example emit_config > config/providers.toml\n",
    );
    out.push_str("# 用法: 设 FFLOCORE_TZ_CONFIG=config/providers.toml 启动网关；按需在 env 注入下列 *_API_KEY。\n");
    out.push_str("# 缺失某厂商 key 不影响启动（verify_credentials=false），仅调用该模型时失败。\n");

    // 按 alias 分组（首次出现序）：同一 alias 的多条 = 单模型多 provider（TZ routing 回退链）。
    let mut alias_order: Vec<&'a str> = Vec::new();
    for e in &entries {
        if !alias_order.contains(&e.alias) {
            alias_order.push(e.alias);
        }
    }

    let mut last_kind: Option<ProviderKind> = None;
    for alias in alias_order {
        let group: Vec<&ModelEntryRef<'a>> = entries.iter().filter(|e| e.alias == alias).collect();
        let kind = group[0].kind;
        if last_kind != Some(kind) {
            out.push_str("\n# ───── ");
            out.push_str(kind.section());
            out.push_str(" ─────\n");
            last_kind = Some(kind);
        }

        out.push('\n');
        // 单 provider：note 置于 [models."alias"] 上方（与历史输出字节一致）。
        if group.len() == 1 && !group[0].note.is_empty() {
            out.push_str("# ");
            out.push_str(&single_line_comment(group[0].note));
            out.push('\n');
        }
        out.push_str("[models.");
        out.push_str(&toml_string(alias));
        out.push_str("]\nrouting = [");
        for (i, e) in group.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push_str(&toml_string(e.provider_key));
        }
        out.push_str("]\n");

        for e in &group {
            out.push('\n');
            // 多 provider：各条 note 置于其 provider 子表上方（单 provider 已在上方输出）。
            if group.len() > 1 && !e.note.is_empty() {
                out.push_str("# ");
                out.push_str(&single_line_comment(e.note));
                out.push('\n');
            }
            out.push_str("[models.");
            out.push_str(&toml_string(alias));
            out.push_str(".providers.");
            out.push_str(&toml_key(e.provider_key));
            out.push_str("]\ntype = ");
            out.push_str(&toml_string(e.tz_type));
            out.push_str("\nmodel_name = ");
            out.push_str(&toml_string(e.upstream_model));
            out.push('\n');
            if let Some(base) = e.api_base {
                out.push_str("api_base = ");
                out.push_str(&toml_string(base));
                out.push('\n');
            }
            // P2b.4：fallback map 形态 —— default `dynamic::<slot>`（按租户注入）+ fallback `env::<VAR>`
            // （org 无自有凭证时 TZ 自动回落静态 env）。TZ `CredentialLocationWithFallback` 原生接受。
            out.push_str("api_key_location = { default = ");
            out.push_str(&toml_string(&format!("dynamic::{}", e.api_key_slot)));
            out.push_str(", fallback = ");
            out.push_str(&toml_string(&format!("env::{}", e.api_key_env)));
            out.push_str(" }\n");
            // provider 级 failover 超时（多 provider 回退链的主 provider 用）：映射为 TZ 两个触发 failover 的
            // 守卫 —— 非流式总时限 + 流式首帧时限（点号键内联，归属当前 provider 子表）。
            if let Some(ms) = e.failover_timeout_ms {
                out.push_str("timeouts.non_streaming.total_ms = ");
                out.push_str(&ms.to_string());
                out.push_str("\ntimeouts.streaming.ttft_ms = ");
                out.push_str(&ms.to_string());
                out.push('\n');
            }
        }
    }
    out
}

// ───────────────────────── 原生协议变体命名约定（P3 协议原生路由） ─────────────────────────
//
// 一个上游模型按它**原生支持的每种线协议**各编译出一个内部 TZ 模型变体：基名 = chat 变体（客户端调用名，
// 如 `mimo-v2.5`）；非-chat 原生协议用 `基名#<协议 token>` 命名（如 `mimo-v2.5#anthropic`）。变体是**内部名**，
// 客户端永不直接调用——网关据入口协议把基名改写成对应变体（命中原生→直打原生端点；无变体→翻译兜底）。
//
// **单一真源**：discovery 编译器据此**出栈**变体别名，网关协议解析器据同款约定**正向构造**候选变体名再查活配置
// 是否存在（命中即原生路由）。故 encode 一处定义、两侧共用，避免分隔符 / token 漂移。
// `#` 在 TOML 里作 `[models."base#anthropic"]` 的**带引号**表键合法；`/v1/models` 端点已剔除含 `#` 的内部名
// （不暴露给客户端，见 gateway `filter_models`）。

/// 原生协议变体别名分隔符（基名与协议 token 之间）。
pub const NATIVE_VARIANT_SEP: char = '#';

/// 协议 token —— Anthropic Messages 原生变体（拼进别名 `base#anthropic`）。
pub const PROTO_TOKEN_ANTHROPIC: &str = "anthropic";

/// 构造原生协议变体别名：`基名 + '#' + 协议 token`（如 `("mimo-v2.5","anthropic") → "mimo-v2.5#anthropic"`）。
pub fn native_variant_alias(base: &str, proto_token: &str) -> String {
    format!("{base}{NATIVE_VARIANT_SEP}{proto_token}")
}

/// 是否为原生协议变体别名（含分隔符 `#`）。`/v1/models` 等客户端面端点据此剔除内部变体名。
pub fn is_native_variant_alias(alias: &str) -> bool {
    alias.contains(NATIVE_VARIANT_SEP)
}

/// 解析原生协议变体别名 → `(基名, 协议 token)`；非变体（无分隔符 / 基名或 token 空）→ `None`。
/// 用 `rsplit_once`：基名经 compiler 守门不含 `#`，rsplit 取最后一段亦稳健。供 admin 折叠变体回基名、
/// 以及网关协议解析复用（与 [`native_variant_alias`] 互逆，单一真源）。
pub fn parse_native_variant_alias(alias: &str) -> Option<(&str, &str)> {
    alias
        .rsplit_once(NATIVE_VARIANT_SEP)
        .filter(|(base, token)| !base.is_empty() && !token.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_variant_alias_round_trips_convention() {
        assert_eq!(
            native_variant_alias("mimo-v2.5", PROTO_TOKEN_ANTHROPIC),
            "mimo-v2.5#anthropic"
        );
        assert!(is_native_variant_alias("mimo-v2.5#anthropic"));
        // 基名（chat 变体）不含分隔符 → 不被当内部变体剔除（客户端可见）。
        assert!(!is_native_variant_alias("mimo-v2.5"));
        assert!(!is_native_variant_alias("deepseek-v4-flash"));
        // 解析与构造互逆。
        assert_eq!(
            parse_native_variant_alias("mimo-v2.5#anthropic"),
            Some(("mimo-v2.5", "anthropic"))
        );
        assert_eq!(parse_native_variant_alias("mimo-v2.5"), None);
        assert_eq!(parse_native_variant_alias("#anthropic"), None);
        assert_eq!(parse_native_variant_alias("base#"), None);
    }

    #[test]
    fn required_env_keys_deduped_sorted_and_cover_matrix() {
        let keys = required_env_keys();

        // 同一厂商多模型（doubao 两条）共用一个 key，只出一项。
        assert_eq!(
            keys.iter().filter(|k| **k == "ARK_API_KEY").count(),
            1,
            "ARK_API_KEY 应去重为一项"
        );

        // 四家原生 + 五条 shim 的凭证 env 全覆盖。
        for k in [
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "GOOGLE_AI_STUDIO_API_KEY",
            "DEEPSEEK_API_KEY",
            "DASHSCOPE_API_KEY",
            "ZHIPUAI_API_KEY",
            "MOONSHOT_API_KEY",
            "ARK_API_KEY",
            "QIANFAN_API_KEY",
        ] {
            assert!(keys.contains(&k), "env key 清单缺: {k}");
        }

        // 字典序稳定（确定性输出）。
        let mut sorted = keys.clone();
        sorted.sort_unstable();
        assert_eq!(keys, sorted, "env key 应按字典序");
    }

    #[test]
    fn renders_dynamic_with_env_fallback() {
        let toml = to_tz_toml(false);
        assert!(toml.contains(
            r#"api_key_location = { default = "dynamic::openai_api_key", fallback = "env::OPENAI_API_KEY" }"#
        ));
        assert!(!toml.contains(r#"api_key_location = "env::OPENAI_API_KEY""#));
    }

    #[test]
    fn emitted_toml_is_valid_and_well_shaped() {
        let rendered = to_tz_toml(false);
        // 1) 必须是合法 TOML（TZ 加载的前置）。
        let val: toml::Value = toml::from_str(&rendered).expect("生成的应是合法 TOML");
        let models = val
            .get("models")
            .and_then(|m| m.as_table())
            .expect("应有 [models] 表");

        // 2) shim 项：type=openai + 带 api_base + env:: 独立凭证。
        let qwen = models
            .get("qwen-max")
            .and_then(|m| m.get("providers"))
            .and_then(|p| p.get("qwen"))
            .and_then(|p| p.as_table())
            .expect("应有 qwen-max.providers.qwen");
        assert_eq!(qwen.get("type").and_then(|v| v.as_str()), Some("openai"));
        assert!(
            qwen.get("api_base").is_some(),
            "国产 shim 应带自定义 api_base"
        );
        // P2b.4：api_key_location 现为 fallback map（inline table），读 default/fallback 子键。
        let loc = qwen.get("api_key_location").expect("应有 api_key_location");
        assert_eq!(
            loc.get("default").and_then(|v| v.as_str()),
            Some("dynamic::qwen_api_key"),
            "default 应为 dynamic::<slot>"
        );
        assert_eq!(
            loc.get("fallback").and_then(|v| v.as_str()),
            Some("env::DASHSCOPE_API_KEY"),
            "fallback 应为原 env::<VAR>"
        );

        // 3) 原生项：不带 api_base（用 TZ 默认端点）。
        let openai = models
            .get("gpt-4o")
            .and_then(|m| m.get("providers"))
            .and_then(|p| p.get("openai"))
            .and_then(|p| p.as_table())
            .expect("应有 gpt-4o.providers.openai");
        assert!(openai.get("api_base").is_none(), "海外原生不应带 api_base");

        // 4) 豆包 thinking 怪癖项在矩阵中（联动 P1.4；名含 `thinking` 触发 keep 判定）。
        assert!(
            models.contains_key("doubao-seed-1.6-thinking"),
            "应含 doubao-seed-1.6-thinking 以演练 P1.4 keep 判定怪癖"
        );

        // 5) deepseek-v4-flash 多 provider 回退链：主 provider 商汤带 failover 超时（20s 触发快速回退），
        //    末位 nvidia 不设（靠网关外层超时兜底）。
        let flash = models
            .get("deepseek-v4-flash")
            .and_then(|m| m.get("providers"))
            .expect("应有 deepseek-v4-flash.providers");
        let sensenova = flash
            .get("sensenova")
            .and_then(|p| p.as_table())
            .expect("应有 sensenova 子表");
        assert_eq!(
            sensenova
                .get("timeouts")
                .and_then(|t| t.get("non_streaming"))
                .and_then(|ns| ns.get("total_ms"))
                .and_then(|v| v.as_integer()),
            Some(20_000),
            "商汤（主 provider）应配 non_streaming.total_ms=20000 触发 failover"
        );
        assert_eq!(
            sensenova
                .get("timeouts")
                .and_then(|t| t.get("streaming"))
                .and_then(|s| s.get("ttft_ms"))
                .and_then(|v| v.as_integer()),
            Some(20_000),
            "商汤（主 provider）应配 streaming.ttft_ms=20000 触发 failover"
        );
        assert!(
            flash
                .get("nvidia")
                .and_then(|p| p.get("timeouts"))
                .is_none(),
            "nvidia（末位备）不应配 per-provider 超时（靠网关外层兜底）"
        );
    }

    /// 金样本：委员的 `config/providers.toml` 必须与矩阵 emit 输出逐字一致（防漂移）。
    /// 漂移修复：`cargo run -p fflocore-providers --example emit_config > config/providers.toml`。
    ///
    /// ⚠️ 路径解析（防共享 target 缓存假错，见 memory disk-cache-hygiene / worktree-path-discipline）：
    /// 编译期 `CARGO_MANIFEST_DIR` 会被 bake 进测试二进制；当多 worktree 共用一个 `CARGO_TARGET_DIR`、
    /// 且某 feature 变体的陈旧测试二进制是在**已删 worktree** 里编出来的时，它 bake 的 `CARGO_MANIFEST_DIR`
    /// 指向已消失的路径 → `read_to_string` 报 `NotFound` 假错（而文件其实一直在）。故优先用编译期路径，
    /// 但其不存在时回退到**运行期 CWD**（cargo 保证 = 当前 checkout 的本 crate 根），免疫陈旧二进制。
    #[test]
    fn committed_config_matches_emitter() {
        let baked = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/providers.toml");
        let path = if std::path::Path::new(baked).exists() {
            std::path::PathBuf::from(baked)
        } else {
            std::env::current_dir()
                .expect("取运行期 CWD")
                .join("../../config/providers.toml")
        };
        let committed = std::fs::read_to_string(&path).unwrap_or_else(|e| {
            panic!("应存在 config/providers.toml（用 examples/emit_config 生成）: {path:?}: {e}")
        });
        assert_eq!(
            committed,
            to_tz_toml(false),
            "config/providers.toml 与矩阵漂移；重跑 emit_config 重新生成"
        );
    }

    /// 审计 FINDING-9：默认渲染（opt-in=false）必须剔除第三方中继 mimimax.cn（防默认部署把客户
    /// key + 正文泄给未审第三方）；显式 opt-in=true 才纳入。
    #[test]
    fn third_party_relay_gated_out_by_default() {
        let default_toml = to_tz_toml(false);
        assert!(
            !default_toml.contains("mimimax.cn"),
            "默认渲染不得含第三方中继 mimimax.cn（审计 FINDING-9）"
        );
        assert!(
            !default_toml.contains(r#"[models."Minimax-M3"]"#),
            "默认渲染不得含走第三方中继的 Minimax-M3 条目"
        );
        let opted_in = to_tz_toml(true);
        assert!(
            opted_in.contains("mimimax.cn"),
            "显式 opt-in 应纳入第三方中继条目"
        );
        assert!(
            opted_in.contains(r#"[models."Minimax-M3"]"#),
            "opt-in 应纳入 Minimax-M3 条目"
        );
    }

    /// PRD §8 覆盖成功指标：内置矩阵去重 provider 数 ≥ 40（海外 + 国产）。
    #[test]
    fn distinct_provider_count_at_least_40() {
        let providers: std::collections::BTreeSet<&str> =
            MATRIX.iter().map(|e| e.provider_key).collect();
        assert!(
            providers.len() >= 40,
            "去重 provider 数应 ≥40（PRD §8 覆盖指标），当前 {}：{:?}",
            providers.len(),
            providers
        );
    }

    /// backlog A 新增 marquee/常见 provider 的凭证 env 须进 `required_env_keys()` 清单（抽样）。
    #[test]
    fn required_env_keys_cover_new_providers() {
        let keys = required_env_keys();
        for k in [
            "MISTRAL_API_KEY",
            "GROQ_API_KEY",
            "XAI_API_KEY",
            "OPENROUTER_API_KEY",
            "TOGETHER_API_KEY",
            "FIREWORKS_API_KEY",
            "NOVITA_API_KEY",
            "SILICONFLOW_API_KEY",
            "MODELSCOPE_API_KEY",
            "TENCENT_TOKENHUB_API_KEY",
        ] {
            assert!(keys.contains(&k), "新 provider env 清单缺: {k}");
        }
    }

    /// const↔runtime 接缝无损：等价的运行期 [`OwnedModelEntry`] 经 [`render_owned`] 出栈，
    /// 必须与编译期 [`ModelEntry`] 经 `render` 出栈**字节一致**（同一条 render 路径，仅 owned vs borrowed）。
    #[test]
    fn owned_entry_renders_byte_identical_to_static() {
        // 镜像 MATRIX 首条（gpt-4o，海外原生，无 api_base）。
        let owned = vec![OwnedModelEntry {
            alias: "gpt-4o".to_string(),
            provider_key: "openai".to_string(),
            kind: ProviderKind::NativeViaKernel,
            tz_type: "openai".to_string(),
            upstream_model: "gpt-4o".to_string(),
            api_base: None,
            api_key_env: "OPENAI_API_KEY".to_string(),
            api_key_slot: "openai_api_key".to_string(),
            note: String::new(),
            failover_timeout_ms: None,
        }];
        let from_owned = render_owned(&owned);
        let from_static = render(MATRIX[..1].iter().map(ModelEntryRef::from));
        assert_eq!(
            from_owned, from_static,
            "运行期 entry 与等价静态 entry 的 render 输出应字节一致"
        );

        // 带 api_base 的 shim 形态也应同构（镜像 qwen-max）。
        let shim = vec![OwnedModelEntry {
            alias: "qwen-max".to_string(),
            provider_key: "qwen".to_string(),
            kind: ProviderKind::OpenAiCompatShim,
            tz_type: "openai".to_string(),
            upstream_model: "qwen-max".to_string(),
            api_base: Some("https://dashscope.aliyuncs.com/compatible-mode/v1/".to_string()),
            api_key_env: "DASHSCOPE_API_KEY".to_string(),
            api_key_slot: "qwen_api_key".to_string(),
            note: "通义/阿里 DashScope 兼容端点；PRD §5.3 点名优先升级原生（高频）".to_string(),
            failover_timeout_ms: None,
        }];
        let qwen_static = MATRIX
            .iter()
            .find(|e| e.alias == "qwen-max")
            .expect("MATRIX 应含 qwen-max");
        assert_eq!(
            render_owned(&shim),
            render(std::iter::once(ModelEntryRef::from(qwen_static))),
            "shim（带 api_base + note）运行期与静态 render 应字节一致"
        );
    }

    #[test]
    fn runtime_entry_escapes_untrusted_toml_strings() {
        let alias = "model\"\n[models.\"injected\"]";
        let provider_key = "provider\"key";
        let upstream_model = "vendor\\model\"\n[models.\"injected\"]";
        let api_base = "https://provider.example/\"\n[models.\"injected\"]";
        let api_key_env = "KEY\"\n[models.\"injected\"]";
        let rendered = render_owned(&[OwnedModelEntry {
            alias: alias.to_string(),
            provider_key: provider_key.to_string(),
            kind: ProviderKind::OpenAiCompatShim,
            tz_type: "openai".to_string(),
            upstream_model: upstream_model.to_string(),
            api_base: Some(api_base.to_string()),
            api_key_env: api_key_env.to_string(),
            api_key_slot: "provider-key_api_key".to_string(),
            note: "safe note\ninjected = true".to_string(),
            failover_timeout_ms: None,
        }]);

        let value: toml::Value =
            toml::from_str(&rendered).expect("不可信模型字段也必须产出合法 TOML");
        let model = value
            .get("models")
            .and_then(|models| models.get(alias))
            .and_then(|model| model.get("providers"))
            .and_then(|providers| providers.get(provider_key))
            .expect("应保留原始 alias 与 provider");
        assert_eq!(
            model.get("model_name").and_then(|v| v.as_str()),
            Some(upstream_model)
        );
        assert_eq!(
            model.get("api_base").and_then(|v| v.as_str()),
            Some(api_base)
        );
        let expected_fallback = format!("env::{api_key_env}");
        assert_eq!(
            model
                .get("api_key_location")
                .and_then(|v| v.get("fallback"))
                .and_then(|v| v.as_str()),
            Some(expected_fallback.as_str())
        );
        assert!(!rendered.contains("safe note\ninjected = true"));
    }

    /// bearer host 判定必须**精确 host 比对**（codex 审出）：本表驱动凭证明文注入，子串匹配会把
    /// Authorization 发给 `token.sensenova.cn.evil.example` 之流。
    #[test]
    fn anthropic_needs_bearer_exact_host_only() {
        // 正例：精确 host（含端口/路径/大小写变体）。
        assert!(anthropic_needs_bearer(Some(
            "https://token.sensenova.cn/v1/"
        )));
        assert!(anthropic_needs_bearer(Some(
            "https://TOKEN.SENSENOVA.CN/v1/"
        )));
        assert!(anthropic_needs_bearer(Some(
            "https://token.sensenova.cn:443/v1/"
        )));
        // 国际版同款 token 计划（2026-08-13 登记）：不在表里 = 只发 x-api-key → 401 死路。
        assert!(anthropic_needs_bearer(Some(
            "https://token.sensenova.ai/v1/"
        )));
        assert!(!anthropic_needs_bearer(Some(
            "https://token.sensenova.ai.evil.example/v1/"
        )));
        // 反例：子串攻击形态一律不命中。
        assert!(!anthropic_needs_bearer(Some(
            "https://token.sensenova.cn.evil.example/v1/"
        )));
        assert!(!anthropic_needs_bearer(Some(
            "https://evil.example/token.sensenova.cn/"
        )));
        assert!(!anthropic_needs_bearer(Some(
            "https://user@evil.example/v1/?x=token.sensenova.cn"
        )));
        assert!(!anthropic_needs_bearer(Some("https://sensenova.cn/v1/")));
        assert!(!anthropic_needs_bearer(None));
    }
}
