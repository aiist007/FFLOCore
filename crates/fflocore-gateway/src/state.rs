//! 网关共享状态。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use arc_swap::{ArcSwap, ArcSwapOption};
use fflocore_audit::{AuditSink, DbAuditSink};
use fflocore_config::{
    ByokOverridePolicy, GatewayConfig, GenMediaConfigFile, NotifierFlavor, NotifierSeed,
    SecretValue, TenantCredentials, load_byok_overrides, load_genmedia_config, load_mining_optin,
    load_rate_limits, load_retention_tiers,
};
use fflocore_genmedia::{
    AudioGenerationProvider, ImageGenerationProvider, VideoGenerationProvider,
};
use fflocore_kernel::{ClientSecretString, KernelError, ReliabilityKernel, TensorZeroKernel};
use fflocore_metering::{
    AdaptiveRateGate, AimdParams, BudgetGate, CompositeNotifier, DbBudgetEnforcer, DbUsageReader,
    HttpPoster, LogNotifier, MeteringSink, Notifier, RateLimit, RateLimitGate,
    RedisAdaptiveLimiter, RedisRateLimiter, RedisUpstreamRateLimiter, ReqwestPoster, RetryPolicy,
    SharedResolver, UpstreamRateGate, UsageReader, WebhookFlavor, WebhookNotifier,
};
use fflocore_retention::{
    ClickHouseClient, DbDedupAnalyzer, DbExtractionExporter, DbRetentionReader, DbRetentionSink,
    DedupAnalyzer, ExtractionExporter, GdprEraser, MiningOptInPolicy, RetentionEraser,
    RetentionReader, RetentionSink, RetentionTier, RetentionTierPolicy, S3Client,
};
use fflocore_secrets::{
    CachingBackend, FileBackend, ReqwestVaultHttp, SecretBackend, SecretsError, VaultBackend,
    WritableSecretBackend, validate_vault_addr_scheme,
};
use fflocore_tenancy::TenantStore;
use fflocore_types::OrgId;

use crate::admin_auth::AdminTokens;
use crate::admin_cred::{AdminCredentialResolver, DbAdminCredentialResolver};
use crate::auth::{DbTenantResolver, TenantResolver};
use crate::tenant_admin::{DbTenantAdmin, TenantAdmin};

/// 数据面租户解析器槽（`Some` = 配了 `DATABASE_URL`、入口强制鉴权；`None` = 未配 passthrough）。
type TenantResolverSlot = Option<Arc<dyn TenantResolver>>;
/// 管理面租户凭证解析器槽（RBAC Step 2a，ADR 0015；`Some` = 配了 `DATABASE_URL`，admin 面认租户级凭证）。
type AdminCredResolverSlot = Option<Arc<dyn AdminCredentialResolver>>;

/// 可热替换的内核槽位：内核句柄 + 供 `/readyz` 展示的状态文案，整体置于 [`ArcSwap`]。
///
/// 热重载 = 原子换一个新 `Arc<KernelSlot>`：读路径 `.load()` 无锁拿当前句柄（入口热路径），
/// 写路径 `.store()` 一次性替换（控制面低频）。在途请求持有旧 `Arc`，换上新句柄不打断它们。
///
/// **代际一致性契约**：kernel 与目录六表捆在同一槽位，就是为了「一次 swap、同代可见」。入口热路径
/// **必须**经 [`AppState::kernel_generation`] 捕获一次快照、整条请求（含流尾计量）只读这份快照——
/// 分散多次 `.load()` 会在 reload 窗口内混用 A 代内核 + B 代目录（合法请求 404 / 计费归因错价行），
/// 快照读取器见下方 `impl KernelSlot` 的 pub(crate) 方法。
/// bearer 型 anthropic provider 表项：`model alias → [(provider 名, 凭证槽, env fallback 名)]`
/// （由 `crate::admin::anthropic_bearer_provider_map` 解析，见其文档）。
pub(crate) type BearerAuthProviderMap = HashMap<String, Vec<(String, String, Option<String>)>>;

pub(crate) struct KernelSlot {
    /// L4 可靠性内核（trait 对象：生产为嵌入式 `TensorZeroKernel`，测试可注入 mock，spike-B 可换 sidecar）。
    /// 仅当配置了 `FFLOCORE_TZ_CONFIG` 时构建，否则骨架/降级模式为 `None`（入口应回 503）。
    kernel: Option<Arc<dyn ReliabilityKernel>>,
    /// 内核状态文案，供 `/readyz` 展示：`not_loaded` / `ready` / `degraded: ...`。
    status: String,
    /// 活配置声明的全部 model alias 集（含 `base#<token>` 原生变体），**随 kernel 一同热替换**（reload 重算）。
    /// P3 协议原生路由 PR-3：协议感知改写据此判 `base#<token>` 变体是否存在——存在才把路由目标改写到原生变体
    /// （直打原生端点），否则回落基名（chat 翻译）。放 `KernelSlot` 内即与 kernel 原子换、读路径 `.load()` 无锁。
    model_aliases: Arc<HashSet<String>>,
    /// 计量 served_by 归因：`model alias → 唯一 provider 名`（**仅单 provider 条目**；failover 链宁缺
    /// 勿错不入）。TZ 公共响应不暴露 serving provider，单 provider 模型由活配置确定性归因——账本
    /// `(provider,model)` 查价才能命中国产原生 RMB 价。与 alias 集同源解析、随 kernel 原子热替换。
    single_provider: Arc<HashMap<String, String>>,
    /// `alias → 链首 provider`（**主 provider 推断**，见 `admin::primary_provider_map`）：
    /// 多 provider 模型 `single_provider` 归不了因时的最后兜底，让成本归因不至于恒 NULL。
    primary_provider: Arc<HashMap<String, String>>,
    /// P2.3 cache_control 注入 scope：`model alias → anthropic 协议 provider 名集`
    ///（`providers.<key>.type=="anthropic"`）。入口据此填 `KernelRequest.cache_scope`——内核把
    /// cache_control 指针展开为 TZ ModelProvider 形态 extra_body，仅命中这些 (model, provider) 时
    /// 应用（failover 混协议链安全）。与 alias 集同源解析、随 kernel 原子热替换。
    anthropic_providers: Arc<HashMap<String, Vec<String>>>,
    /// bearer 型 anthropic provider：`model alias → [(provider 名, 凭证槽)]`（curated host 表命中，
    /// 如商汤——上游只认 `Authorization: Bearer`，TZ 适配写死 x-api-key）。入口据此填
    /// `KernelRequest.bearer_auth_providers`，内核按 (model, provider) 定向注入 Authorization 头。
    anthropic_bearer_providers: Arc<BearerAuthProviderMap>,
    /// ADR 0019 D3 L1 prompt_cache_key 注入 scope：`model alias → openai 协议 provider 名集`
    ///（`providers.<key>.type=="openai"`，含国产 OpenAI 兼容 shim）。入口据此填 `KernelRequest.openai_cache_scope`——
    /// 内核把 `/prompt_cache_key` 展开为 ModelProvider 形态 extra_body，仅命中这些 (model, provider) 时应用
    /// （failover 混协议链安全，不把 openai 私有字段打到 anthropic 线格式上）。与 alias 集同源、随 kernel 原子热替换。
    openai_providers: Arc<HashMap<String, Vec<String>>>,
    /// 原生 Anthropic 变体且上下文 >= 1M 的**基名**模型集（如 `mimo-v2.5-pro`）。
    /// 客户端可能遗漏 `anthropic-beta: context-1m` 头（CC 仅对官方模型名自动发），
    /// 网关据此在原生路由上自动补齐，使上游解锁 1M 上下文。
    context_1m_base_models: Arc<HashSet<String>>,
    /// anthropic 协议路由目标的 `max_tokens` 兜底值：`model alias → 目录 max_output`（仅 anthropic 线
    /// 别名入表）。Anthropic 协议**要求** `max_tokens` 必填，而 OpenAI Chat 入口该字段可选——客户端不带
    /// 时 TZ 只能查它自己的硬编码前缀表兜底，表外的名字（`claude-sonnet-5` 等新代、以及一切第三方
    /// anthropic 兼容上游）直接 Err、请求出栈前就失败 → 网关 502。故网关按 capability 目录回填。
    /// 与 alias 集同源解析、随 kernel 原子热替换；目录无值 → 不入表（不臆造数字，行为同现状）。
    anthropic_max_output: Arc<HashMap<String, u32>>,
    /// `model alias → 整链都接受的推理档位集`（链内交集，见 [`crate::admin::effort_levels_by_alias`]）。
    /// 入口据此把客户端送来的越界档位投影到最近一档，防「某条腿不认该值 → 400 → 502」的非确定性故障。
    /// 不入表 = 链上无任一 provider 有已知值域 → 不折算、原样透传。与 alias 集同源、随 kernel 原子热替换。
    effort_levels: Arc<HashMap<String, Vec<fflocore_discovery::EffortLevel>>>,
    /// 虚拟别名 → 主 provider 上游模型名（仅上游名≠别名者，见 [`crate::admin::upstream_model_map`]）。
    /// 计费 sink / 预算闸在**别名自身无价**时据此回落上游真名查价——`claude-sonnet-5` 等别名自动继承其
    /// 后端（`deepseek-v4-flash`）的价格/上下文，与展示侧 `model_caps_by_alias` 同口径。与 alias 集同源
    /// 解析、随 kernel 原子热替换。
    upstream_models: Arc<HashMap<String, String>>,
    /// BYOK 强制链覆盖闸（#517 codex 捞）：`model alias → failover 链全部 dynamic 凭证槽`（仅整链可覆盖
    /// 的模型入表，见 [`crate::admin::byok_chain_slots_map`]）。入口对强制 org 据此判「org 自备凭证 ⊇
    /// 整链槽集」，不满足或查不到即 403——防 TZ `WithFallback` 在 org 缺某 provider 槽时静默回落 `env::`
    /// 平台共享 key（数据驻留口径）。与 alias 集同源解析、随 kernel 原子热替换。
    byok_chain_slots: Arc<HashMap<String, Vec<String>>>,
}

impl KernelSlot {
    /// 降级 / 测试槽位：空 alias 集 + 空归因 map（无活配置 → 无变体 → 协议感知改写恒回落基名、
    /// served_by 恒 None、cache_control 不注入）。生产 bootstrap / reload 据配置文件算真集
    ///（见 [`load_model_catalog`]）。
    fn new(kernel: Option<Arc<dyn ReliabilityKernel>>, status: String) -> Self {
        Self {
            kernel,
            status,
            model_aliases: Arc::new(HashSet::new()),
            single_provider: Arc::new(HashMap::new()),
            primary_provider: Arc::new(HashMap::new()),
            anthropic_providers: Arc::new(HashMap::new()),
            anthropic_bearer_providers: Arc::new(HashMap::new()),
            openai_providers: Arc::new(HashMap::new()),
            context_1m_base_models: Arc::new(HashSet::new()),
            anthropic_max_output: Arc::new(HashMap::new()),
            effort_levels: Arc::new(HashMap::new()),
            upstream_models: Arc::new(HashMap::new()),
            byok_chain_slots: Arc::new(HashMap::new()),
        }
    }

    /// L4 内核句柄；`None` = 骨架 / 降级模式（入口应回 503）。
    pub(crate) fn kernel(&self) -> Option<Arc<dyn ReliabilityKernel>> {
        self.kernel.clone()
    }

    /// P3 协议原生路由 PR-3：协议感知改写——本代目录声明了 `model#<token>` 变体则返回变体名
    /// （→ 路由直打原生端点），否则 `None`（调用方回落基名 → chat 翻译）。语义同
    /// [`AppState::protocol_variant`]，但读**本快照**而非重新 `.load()`。
    pub(crate) fn protocol_variant(&self, model: &str, native_token: &str) -> Option<String> {
        let variant = fflocore_providers::native_variant_alias(model, native_token);
        self.model_aliases.contains(&variant).then_some(variant)
    }

    /// 活配置是否**声明了**该 model alias（精确集合判定，含 `base#<token>` 变体名）。
    ///
    /// ⚠️ **只给 admin 写侧做入参校验用**（如写路由规则时判 `target_model` 是否打错），
    /// **绝不可用于热路径的路由决策**——那会把「配置里没有但内核可服务」的情况误杀。
    /// 与 `single_provider_for` / `primary_provider_for` 的关键区别：那两个对**混链模型返 None**、
    /// 是归因用的近似判据，拿来当存在性判据会误伤合法模型（PR #460 实测挂 5 个路由测试后回退）；
    /// 本方法读的是别名集本身，对混链模型同样为真，才是存在性的正确判据。
    pub(crate) fn has_model_alias(&self, alias: &str) -> bool {
        self.model_aliases.contains(alias)
    }

    /// 别名集是否非空。**「能不能做存在性校验」的判据**——空集意味着骨架/降级模式（未装载活配置），
    /// 此时任何 `has_model_alias` 都为假，拿它拦写操作会把运维锁死在改不了配置的状态里。
    pub(crate) fn has_any_model_alias(&self) -> bool {
        !self.model_aliases.is_empty()
    }

    /// 计量 served_by 归因：本代目录里该 alias 若**恰 1 个** provider 返回其名，否则 `None`（宁缺勿错）。
    /// 语义同 [`AppState::single_provider_for`]，但读本快照——账本归因与真正服务请求的内核同代。
    pub(crate) fn single_provider_for(&self, model: &str) -> Option<String> {
        self.single_provider.get(model).cloned()
    }

    /// 计量归因的**最后兜底**：该 alias 的 failover 链首（主 provider）。
    /// **只给账本用，绝不给路由/轮换用**——`pool_serves_route` 依赖 `single_provider_for` 的 `None`
    /// 表示「混链、哪个 provider 服务不可知 → 保守全池轮换」，把链首塞进去会让别的池不再轮换。
    /// 语义与已知不精确见 [`crate::admin::primary_provider_map`]。
    pub(crate) fn primary_provider_for(&self, model: &str) -> Option<String> {
        self.primary_provider.get(model).cloned()
    }

    /// BYOK 强制链覆盖闸：该 alias 的整链 dynamic 凭证槽集（读本快照，与服务本请求的内核同代）。
    /// `None` = 目录无此模型（未知名 / TZ shorthand / 降级空目录）或链上有租户不可覆盖的 provider——
    /// 强制 org 一律 403 fail-closed（见 `ingress::build_kernel_request` 的闸）。
    pub(crate) fn byok_chain_slots_for(&self, model: &str) -> Option<&[String]> {
        self.byok_chain_slots.get(model).map(Vec::as_slice)
    }

    /// 别名价格/上下文继承：虚拟别名 → 主 provider 上游真名（别名 == 上游 → `None`）。
    /// 语义同 [`AppState::upstream_model_for`]，但读本快照——查价回落与服务内核同代。
    pub(crate) fn upstream_model_for(&self, model: &str) -> Option<String> {
        self.upstream_models.get(model).cloned()
    }

    /// 基名模型是否需自动补 `anthropic-beta: context-1m`（语义同 [`AppState::needs_context_1m`]，读本快照）。
    pub(crate) fn needs_context_1m(&self, base_model: &str) -> bool {
        self.context_1m_base_models.contains(base_model)
    }

    /// 路由目标整链都接受的推理档位集；空 = 值域未知 → 调用方不折算、原样透传。
    pub(crate) fn effort_levels(&self, model: &str) -> &[fflocore_discovery::EffortLevel] {
        self.effort_levels.get(model).map_or(&[], Vec::as_slice)
    }

    /// anthropic 线 `max_tokens` 兜底值（客户端没给时用；`None` = 非 anthropic 路由 / 目录无值 → 不回填）。
    ///
    /// 只对 anthropic 协议路由生效：该协议 `max_tokens` 必填，OpenAI Chat 入口却可选，两边语义差由网关补。
    /// 非 anthropic 线**绝不回填**——那边不填即「按上游默认」，凭空塞一个上限是行为变更。
    pub(crate) fn anthropic_default_max_tokens(&self, model: &str) -> Option<u32> {
        self.anthropic_max_output.get(model).copied()
    }

    /// P2.3：路由模型的 cache_control 注入 scope（语义同 [`AppState::anthropic_cache_scope`]，读本快照）。
    pub(crate) fn anthropic_cache_scope(
        &self,
        model: &str,
    ) -> Option<fflocore_kernel::CacheControlScope> {
        let providers = self.anthropic_providers.get(model)?;
        Some(fflocore_kernel::CacheControlScope {
            model_name: model.to_string(),
            provider_names: providers.clone(),
        })
    }

    /// bearer 型 anthropic provider 的 `(provider 名, 凭证槽)` 列表（无则空）。入口据此填
    /// `KernelRequest.bearer_auth_providers`——内核注入 `Authorization: Bearer <本请求凭证>` 头。
    pub(crate) fn anthropic_bearer_providers(
        &self,
        model: &str,
    ) -> Vec<(String, String, Option<String>)> {
        self.anthropic_bearer_providers
            .get(model)
            .cloned()
            .unwrap_or_default()
    }

    /// ADR 0019 D3 L1：路由模型的 `prompt_cache_key` 注入 scope（语义同 [`AppState::openai_cache_scope`]，读本快照）。
    pub(crate) fn openai_cache_scope(
        &self,
        model: &str,
    ) -> Option<fflocore_kernel::CacheControlScope> {
        let providers = self.openai_providers.get(model)?;
        Some(fflocore_kernel::CacheControlScope {
            model_name: model.to_string(),
            provider_names: providers.clone(),
        })
    }
}

/// `[models.*]` 目录（与 kernel 同源解析、随之原子热替换）。
struct ModelCatalog {
    aliases: Arc<HashSet<String>>,
    single_provider: Arc<HashMap<String, String>>,
    /// `alias → 链首 provider`（**主 provider 推断**，见 `admin::primary_provider_map`）：
    /// 多 provider 模型 `single_provider` 归不了因时的最后兜底，让成本归因不至于恒 NULL。
    primary_provider: Arc<HashMap<String, String>>,
    anthropic_providers: Arc<HashMap<String, Vec<String>>>,
    anthropic_bearer_providers: Arc<BearerAuthProviderMap>,
    openai_providers: Arc<HashMap<String, Vec<String>>>,
    context_1m_base_models: Arc<HashSet<String>>,
    anthropic_max_output: Arc<HashMap<String, u32>>,
    effort_levels: Arc<HashMap<String, Vec<fflocore_discovery::EffortLevel>>>,
    upstream_models: Arc<HashMap<String, String>>,
    byok_chain_slots: Arc<HashMap<String, Vec<String>>>,
}

/// 活配置缺 `[object_storage]` → 启动/热重载时告警一次（识图会**整类**失败，且伪装成上游故障）。
///
/// TZ 对**任何** `File` 输入（外链 URL 与内联 base64 皆然）都要求该段存在，缺了就在
/// `into_lazy_resolved_input_message` 就地报 "Object storage is not configured"，网关兜底成
/// 502「上游推理暂不可用」——**与模型无关，换模型救不了**，运维只会看到「上游挂了」。
///
/// 为什么要这道守卫：这个不变量此前只钉在 `fflocore-kernel/tests/e2e_vision.rs`（含反向钉子），
/// 对**手工维护的活配置**零守卫；2026-09-01 本机 dev 配置被裁剪时该段被一并删掉，识图静默全挂。
/// 只告警不 fail-fast：纯文本流量完全正常，为识图挡住整个网关的启动不成比例。
///
/// 返回值 = 该段是否已声明（供测试断言；调用方 fail-soft 忽略）。
fn warn_if_object_storage_missing(path: &Path, doc: &toml::Value) -> bool {
    let declared = doc.get("object_storage").is_some();
    if !declared {
        tracing::warn!(
            config = %path.display(),
            "活配置缺 [object_storage] 段：一切带图/带文件的请求都会 502「上游推理暂不可用」（与模型无关）。\
             不做 TZ 侧文件留存就显式写 `[object_storage]` + `type = \"disabled\"`"
        );
    }
    declared
}

/// 从 TZ 活配置文件读出 `[models.*]` 目录：全 alias 集〔含原生变体名〕+ 单 provider 归因 map +
/// anthropic provider scope map。读/解析失败 → 全空（fail-soft：协议感知改写退化为恒回落基名、
/// served_by 退化为 None、cache_control 退化为不注入〔仍标 lossy 可观测〕，绝不挡启动/热路径；
/// 与 `get_live_models` 的解析同源，复用 `admin::model_aliases` 等三函数）。
async fn load_model_catalog(
    path: &Path,
    resolver: Option<&fflocore_discovery::resolver::Resolver>,
) -> ModelCatalog {
    let doc = tokio::fs::read_to_string(path)
        .await
        .ok()
        .and_then(|s| toml::from_str::<toml::Value>(&s).ok());
    match doc {
        Some(doc) => {
            warn_if_object_storage_missing(path, &doc);
            // 原生 Anthropic 变体 + 上下文 >= 1M 的基名集：网关自动补齐 context-1m beta header。
            let context_1m_base_models: HashSet<String> = resolver
                .map(|r| {
                    crate::admin::context_windows_by_alias(&doc, Some(r))
                        .into_iter()
                        .filter(|(_, cw)| *cw >= 1_000_000)
                        .map(|(alias, _)| alias)
                        .collect()
                })
                .unwrap_or_default();
            let anthropic_providers = crate::admin::anthropic_provider_map(&doc);
            // anthropic 线 max_tokens 兜底表：目录 max_output ∩ 有 anthropic provider 的别名。
            // 只留 anthropic 线是为了让「回填」这件事在类型上就无法误伤别的协议（见
            // `KernelSlot::anthropic_default_max_tokens`）；resolver 缺失 / 目录无值 → 该别名不入表。
            // 「有 anthropic provider」= 「路由到 anthropic」：TZ 硬约束 providers ⊆ routing，休眠定义
            // 会让配置加载失败（见 `admin::effort_levels_by_alias` 注释末段）。
            let anthropic_max_output: HashMap<String, u32> = resolver
                .map(|r| {
                    crate::admin::max_outputs_by_alias(&doc, Some(r))
                        .into_iter()
                        .filter(|(alias, _)| anthropic_providers.contains_key(alias))
                        .collect()
                })
                .unwrap_or_default();
            ModelCatalog {
                aliases: Arc::new(crate::admin::model_aliases(&doc).into_iter().collect()),
                single_provider: Arc::new(crate::admin::single_provider_map(&doc)),
                primary_provider: Arc::new(crate::admin::primary_provider_map(&doc)),
                anthropic_providers: Arc::new(anthropic_providers),
                anthropic_bearer_providers: Arc::new(crate::admin::anthropic_bearer_provider_map(
                    &doc,
                )),
                openai_providers: Arc::new(crate::admin::openai_provider_map(&doc)),
                context_1m_base_models: Arc::new(context_1m_base_models),
                anthropic_max_output: Arc::new(anthropic_max_output),
                effort_levels: Arc::new(
                    resolver
                        .map(|r| crate::admin::effort_levels_by_alias(&doc, Some(r)))
                        .unwrap_or_default(),
                ),
                upstream_models: Arc::new(crate::admin::upstream_model_map(&doc)),
                byok_chain_slots: Arc::new(crate::admin::byok_chain_slots_map(&doc)),
            }
        }
        None => ModelCatalog {
            aliases: Arc::new(HashSet::new()),
            single_provider: Arc::new(HashMap::new()),
            primary_provider: Arc::new(HashMap::new()),
            anthropic_providers: Arc::new(HashMap::new()),
            anthropic_bearer_providers: Arc::new(HashMap::new()),
            openai_providers: Arc::new(HashMap::new()),
            context_1m_base_models: Arc::new(HashSet::new()),
            anthropic_max_output: Arc::new(HashMap::new()),
            effort_levels: Arc::new(HashMap::new()),
            upstream_models: Arc::new(HashMap::new()),
            byok_chain_slots: Arc::new(HashMap::new()),
        },
    }
}

/// 模型库 overlay 文件路径（`FFLOCORE_MODEL_LIBRARY_OVERLAY`）——运行期可写 TOML（含 `[[price]]` /
/// `[[override]]` 两段），叠加在编译期内嵌的价表/override 之上。`None` = 未配（仅内置，上传端点回 409）。
/// 导出/上传端点据此读写并热换。
pub(crate) fn model_library_overlay_path() -> Option<PathBuf> {
    std::env::var("FFLOCORE_MODEL_LIBRARY_OVERLAY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// 装配「内置 + 可选运行期 overlay」的模型库 resolver（boot 期一次）。
///
/// fail-soft 分层：内置种子损坏 → `None`（极罕见，CI 守闸；A2 回退名字模式 / 计费停用 / 配预算则 fail-fast）；
/// overlay 文件不存在 → 纯内置（尚未上传任何 overlay，正常）；overlay 读/解析失败 → warn 忽略 overlay 退回
/// 纯内置（坏 overlay 绝不拖垮启动，与 retention/genmedia 热配置 fail-soft 同口径）。
fn build_shared_model_library() -> Option<fflocore_discovery::resolver::Resolver> {
    let base = match fflocore_discovery::resolver::Resolver::from_builtin() {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, "discovery 种子加载失败，模型库 resolver 停用（A2 strip / 计价回退）");
            return None;
        }
    };
    let Some(path) = model_library_overlay_path() else {
        return Some(base);
    };
    match std::fs::read_to_string(&path) {
        Ok(content) => match fflocore_discovery::ModelLibraryOverlay::from_toml_str(&content) {
            Ok(overlay) => {
                tracing::info!(
                    path = %path.display(),
                    prices = overlay.price_count(),
                    overrides = overlay.override_count(),
                    "模型库 overlay 已加载（运行期价表/上下文覆盖，免重建生效）"
                );
                Some(base.with_overlay(overlay))
            }
            Err(e) => {
                tracing::warn!(error = %e, path = %path.display(), "模型库 overlay 解析失败，忽略 overlay 用纯内置");
                Some(base)
            }
        },
        // 文件不存在 = 尚未上传 overlay，正常（首次上传时端点创建）。
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(base),
        Err(e) => {
            tracing::warn!(error = %e, path = %path.display(), "模型库 overlay 读取失败，忽略 overlay 用纯内置");
            Some(base)
        }
    }
}

/// 网关共享状态（`Clone` 廉价：内部 `Arc`）。
#[derive(Clone)]
pub struct AppState {
    inner: Arc<Inner>,
}

/// router 热槽（仿 [`KernelSlot`]）：包一层 **Sized** 结构使 `Arc<dyn Router>` 可入 `ArcSwap`
/// （arc-swap 的 `RefCnt` 要求内层 Sized，trait object 不能直接做 `ArcSwapOption` 的类型参数）。
/// `None` = 路由未配（passthrough）。`reload_router` 重建后原子 `store`，读路径 `.load()` 无锁。
#[derive(Default)]
struct RouterSlot {
    router: Option<Arc<dyn fflocore_routing::Router>>,
}

/// 数据面 DoS 界限（审计 R7，F15/F16 三旋钮收拢一struct——16 处 `Inner` 字面量各只加一行）。
struct DataPlaneLimits {
    /// F15：数据面推理在途并发门（含整条流式连接生命周期）。`try_acquire` 失败即 503 卸载、不排队。
    /// 用 state 内 Semaphore 而非 tower `GlobalConcurrencyLimitLayer`：后者的 permit 随响应 future
    /// 完成（响应头就绪）即释放，**罩不住流式 body**——permit 须随流走（挂进流适配器、drop 归还）。
    gate: Arc<tokio::sync::Semaphore>,
    /// F16：流式逐块 idle 超时（`ZERO` = 关闭）。
    stream_idle: Duration,
    /// H-1（三方安全审计）：流式总时长上限（`ZERO` = 关闭）——抓 idle 抓不住的慢速涓流（每块按时来、
    /// 但永不收尾）。从建流起算的 wall-clock 硬天花板。
    stream_max_duration: Duration,
    /// F16：流式 full 档内容累计器字节上限（`0` = 不设限）。
    retention_stream_byte_cap: usize,
    /// FINDING-19/B7：入站请求体字节上限（前门 body-size 闸，装进 `DefaultBodyLimit`）。
    max_request_bytes: usize,
}

impl DataPlaneLimits {
    fn from_config(config: &GatewayConfig) -> Self {
        Self {
            gate: Arc::new(tokio::sync::Semaphore::new(config.max_concurrency)),
            stream_idle: Duration::from_secs(config.stream_idle_timeout_secs),
            stream_max_duration: Duration::from_secs(config.stream_max_duration_secs),
            retention_stream_byte_cap: config.retention_stream_byte_cap,
            max_request_bytes: config.max_request_bytes,
        }
    }
}

impl Default for DataPlaneLimits {
    /// 测试装配回退：与生产默认同源（`GatewayConfig::default()`）。
    fn default() -> Self {
        Self::from_config(&GatewayConfig::default())
    }
}

/// 生成子系统运行期装配（ADR 0017 切片1b 图像同步 + 切片2 视频异步）。**旁路 TZ kernel**：自带平台级专属
/// 上游（构造时注入 base_url/api_key），产物中继复用留存层 [`S3Client`]。vkey 仍管 org 鉴权/归因/计费/审计——
/// 本结构只装上游调用 + 产物存储（+ 视频 job 持久化）。
///
/// `Some` 须配齐 S3（产物中继）+ **至少一种生成上游**：图像（`image_provider`，配了
/// [`GatewayConfig::genmedia_gemini_api_key`]）或视频（`video_provider` + `job_store`，配了 Seedance key +
/// `DATABASE_URL`）。两类各自可缺：仅图像 / 仅视频 / 两者皆有。对应端点据各自字段判 503。
pub struct GenMediaState {
    /// **Gemini** 图像生成 provider（切片1b，同步；trait 对象）。`None` = 未配图像上游 → Gemini 系模型端点 503。
    /// 按入口模型路由：Gemini 系模型走此，SenseNova 系走 [`Self::sensenova_image_provider`]（见 ingress
    /// `image_provider_for`）。
    pub image_provider: Option<Arc<dyn ImageGenerationProvider>>,
    /// **SenseNova** 图像 provider（图像 family 第二家，商汤 U1 / U1.5；trait 对象）。`None` = 未配
    /// SenseNova 图像上游 → SenseNova 系模型端点 503。与 [`Self::image_provider`] 共用 S3 产物中继，仅上游 wire 不同。
    pub sensenova_image_provider: Option<Arc<dyn ImageGenerationProvider>>,
    /// **Seedance** 视频 provider（切片2，火山方舟 task API；trait 对象）。`None` = 未配 Seedance 上游。
    /// 按入口/job 模型路由：Seedance 系模型走此，Veo 系走 [`Self::veo_provider`]（见 ingress `video_provider_for`）。
    pub video_provider: Option<Arc<dyn VideoGenerationProvider>>,
    /// **Veo** 视频 provider（切片3，Google Gemini AI Studio LRO；trait 对象）。`None` = 未配 Veo 上游 →
    /// Veo 系模型端点 503。与 [`Self::video_provider`] 共用 job 存储 / 产物中继 / 惰性回源范式，仅上游 wire 不同。
    pub veo_provider: Option<Arc<dyn VideoGenerationProvider>>,
    /// **MiMo TTS** 文生音 provider（切片3b，小米 chat-completions 出音频；trait 对象）。`None` = 未配 → 音频端点
    /// `POST /v1/genmedia/audio` 503。同步、小产物（同图像），无需 job 存储。见 [`fflocore_genmedia::mimo`]。
    pub audio_provider: Option<Arc<dyn AudioGenerationProvider>>,
    /// 视频 job 持久化（切片2）：`Some` = 配了 `DATABASE_URL`。视频端点须有此（否则 job 态无处持久、无法轮询）；
    /// `None` → 视频端点 503。job 行经其 `OrgScope` 强制 org 隔离（同 inference_usage）。
    pub job_store: Option<Arc<TenantStore>>,
    /// 产物中继对象存储（图像/视频共用；与留存 full 档同一 S3 桶；产物 key `{org}/genmedia/{id}/{idx}`）。
    pub s3: Arc<S3Client>,
}

/// 五家 genmedia 上游的有效配置（api_key + base_url）。boot 期从 env/config 取初值，配了
/// [`GenMediaConfigFile`] 则文件值覆盖（缺字段回退 env）——[`build_genmedia_state`] 据此构造 provider（L2a）。
#[derive(Clone)]
struct GenMediaUpstreams {
    gemini_key: Option<SecretValue>,
    gemini_base: Option<String>,
    sensenova_key: Option<SecretValue>,
    sensenova_base: Option<String>,
    seedance_key: Option<SecretValue>,
    seedance_base: Option<String>,
    veo_key: Option<SecretValue>,
    veo_base: Option<String>,
    mimo_key: Option<SecretValue>,
    mimo_base: Option<String>,
}

impl GenMediaUpstreams {
    /// boot 期从 env/config 取 5 家上游初值（配置文件缺字段时回退于此）。
    fn from_config(config: &GatewayConfig) -> Self {
        Self {
            gemini_key: config.genmedia_gemini_api_key.clone(),
            gemini_base: config.genmedia_gemini_base_url.clone(),
            sensenova_key: config.genmedia_sensenova_api_key.clone(),
            sensenova_base: config.genmedia_sensenova_base_url.clone(),
            seedance_key: config.genmedia_seedance_api_key.clone(),
            seedance_base: config.genmedia_seedance_base_url.clone(),
            veo_key: config.genmedia_veo_api_key.clone(),
            veo_base: config.genmedia_veo_base_url.clone(),
            mimo_key: config.genmedia_mimo_api_key.clone(),
            mimo_base: config.genmedia_mimo_base_url.clone(),
        }
    }

    /// 文件值覆盖 env 初值（缺字段保留 env）——返回合并后的有效配置（L2a 热切真源）。
    fn overlaid_with(&self, file: &GenMediaConfigFile) -> Self {
        // 文件值**归一化空串**（grok P2）：手改 TOML 误写 `api_key=""`/`base_url=""` 当缺失、回退 env 初值，
        // 与「PUT 删键=回退默认」语义一致（否则 `Some("")` 会落成空 key/空 base_url，构造出坏 provider/URL）。
        let key = |v: &Option<SecretValue>, fb: &Option<SecretValue>| {
            v.clone()
                .filter(|k| !k.expose().trim().is_empty())
                .or_else(|| fb.clone())
        };
        let base = |v: &Option<String>, fb: &Option<String>| {
            v.clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| fb.clone())
        };
        Self {
            gemini_key: key(&file.gemini.api_key, &self.gemini_key),
            gemini_base: base(&file.gemini.base_url, &self.gemini_base),
            sensenova_key: key(&file.sensenova.api_key, &self.sensenova_key),
            sensenova_base: base(&file.sensenova.base_url, &self.sensenova_base),
            seedance_key: key(&file.seedance.api_key, &self.seedance_key),
            seedance_base: base(&file.seedance.base_url, &self.seedance_base),
            veo_key: key(&file.veo.api_key, &self.veo_key),
            veo_base: base(&file.veo.base_url, &self.veo_base),
            mimo_key: key(&file.mimo.api_key, &self.mimo_key),
            mimo_base: base(&file.mimo.base_url, &self.mimo_base),
        }
    }
}

/// 五家 genmedia 的**有效模型白名单**（L2b：出编译期、运行时可热改）。boot 期默认 = 编译期 const
/// （[`crate::ingress`] 的 `*_GENMEDIA_MODELS` / `*_VIDEO_MODELS`），配置文件某家 `models` 非空则**整体覆盖**
/// 该家。**只数据化 family 成员，绝不动 family→计费口径映射**——veo 按秒（`billed_seconds`）/ seedance 按 token
/// 等仍由 ingress 硬编码，故配置错误最多致 provider 不匹配（请求失败），绝不静默错计费。装于 [`Inner::genmedia_models`]
/// 独立 [`ArcSwap`]（**不入 [`GenMediaState`]**：白名单是平台准入策略，须独立于 provider 是否就绪——保留「准入校验
/// 先于取 provider」的 400(未支持)/503(未启用) 顺序）。各 handler 入口 `load` 一次持有到请求结束（单请求内一致）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenMediaModelSets {
    /// 图像（Gemini family）：准入校验 + credential slot `genmedia_gemini_api_key`。
    pub image: Vec<String>,
    /// 图像（SenseNova family，第二家）：准入校验 + credential slot `genmedia_sensenova_api_key`。
    pub sensenova_image: Vec<String>,
    /// 文生音（MiMo TTS family）：准入 + slot `genmedia_mimo_api_key`（按字符计费）。
    pub audio: Vec<String>,
    /// Seedance 视频 family：准入 + 路由 `video_provider` + slot `genmedia_seedance_api_key`（按 token 计费）。
    pub seedance: Vec<String>,
    /// Veo 视频 family：准入 + 路由 `veo_provider` + slot `genmedia_veo_api_key`（**按秒计费** `billed_seconds`）。
    pub veo: Vec<String>,
}

impl Default for GenMediaModelSets {
    /// 默认 = 编译期 const 白名单（无配置文件 / 文件无 `models` 时的回退，与 L2b 前现状一字不差）。
    fn default() -> Self {
        let to_vec = |xs: &[&str]| -> Vec<String> { xs.iter().map(|s| (*s).to_string()).collect() };
        Self {
            image: to_vec(crate::ingress::SUPPORTED_GENMEDIA_MODELS),
            sensenova_image: to_vec(crate::ingress::SUPPORTED_GENMEDIA_SENSENOVA_MODELS),
            audio: to_vec(crate::ingress::SUPPORTED_GENMEDIA_AUDIO_MODELS),
            seedance: to_vec(crate::ingress::SEEDANCE_VIDEO_MODELS),
            veo: to_vec(crate::ingress::VEO_VIDEO_MODELS),
        }
    }
}

impl GenMediaModelSets {
    /// 据配置文件构造有效白名单（L2b）：每家 `models` 字段非空（trim 后去空串仍非空）则整体覆盖该家默认 const，
    /// 缺 / 空 / 全空串 → 回退默认（向后兼容）。`None` file → 全默认。模型名 trim + 去重保序（防误配重复项）。
    fn from_config_file(file: Option<&GenMediaConfigFile>) -> Self {
        let d = Self::default();
        let Some(file) = file else {
            return d;
        };
        // 某家 models：清洗（trim、去空串、去重保序）后若仍非空则用之，否则回退默认 const。
        let pick = |entry: &Option<Vec<String>>, default: Vec<String>| -> Vec<String> {
            let Some(raw) = entry else {
                return default;
            };
            let mut seen = std::collections::HashSet::new();
            let cleaned: Vec<String> = raw
                .iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty() && seen.insert(s.clone()))
                .collect();
            if cleaned.is_empty() { default } else { cleaned }
        };
        Self {
            image: pick(&file.gemini.models, d.image),
            sensenova_image: pick(&file.sensenova.models, d.sensenova_image),
            audio: pick(&file.mimo.models, d.audio),
            seedance: pick(&file.seedance.models, d.seedance),
            veo: pick(&file.veo.models, d.veo),
        }
    }

    /// model 是否属任一视频 family（Seedance/Veo）——submit 准入闸（在册才放行出栈）。
    pub fn is_supported_video(&self, model: &str) -> bool {
        self.seedance.iter().any(|m| m == model) || self.veo.iter().any(|m| m == model)
    }

    /// cross-family 误配告警（grok review P2-a）：同一 model 同时落 seedance 与 veo 集时，`video_provider_for` /
    /// `genmedia_credential_slot` / 计费按 **veo 优先**（无未定义行为，但歧义）——boot/reload 各 warn 一条，提升可观测。
    fn warn_video_family_conflicts(&self) {
        for m in &self.veo {
            if self.seedance.contains(m) {
                tracing::warn!(
                    model = %m,
                    "genmedia 模型同时在 seedance 与 veo 白名单（cross-family 误配；路由/计费按 veo 优先，建议仅归一家）"
                );
            }
        }
    }

    /// cross-family 误配告警（图像，仿 [`Self::warn_video_family_conflicts`]）：同一 model 同时落 gemini 与
    /// sensenova 图像集时，`ImageFamily::from_model` 按 **gemini 优先**——boot/reload 各 warn 一条，提升可观测。
    fn warn_image_family_conflicts(&self) {
        for m in &self.image {
            if self.sensenova_image.contains(m) {
                tracing::warn!(
                    model = %m,
                    "genmedia 模型同时在 gemini 与 sensenova 图像白名单（cross-family 误配；路由/计费按 gemini 优先，建议仅归一家）"
                );
            }
        }
    }
}

/// genmedia 热重建上下文（L2a）：[`reload_genmedia`](AppState::reload_genmedia) 据此从配置文件重读 4 家
/// key/base_url（缺字段回退 [`env_fallback`](Self::env_fallback)）+ 复用 boot 期 S3 / database_url 重建
/// [`GenMediaState`]。仅 boot 期装了 S3（生成子系统启用前提）才 `Some`。
struct GenMediaRebuildCtx {
    /// 配置文件路径（`FFLOCORE_GENMEDIA_CONFIG`）；`None` = 未配可写文件（写端点 409、reload 仅用 env 初值）。
    config_path: Option<PathBuf>,
    /// 产物中继 S3（生成子系统公共前提）。
    s3: Arc<S3Client>,
    /// 视频 job 持久化连接串（`DATABASE_URL`）；`None` = 无视频 job 存储（视频端点 503）。
    database_url: Option<String>,
    /// boot 期从 env/config 读的各家初值——配置文件缺字段时回退（向后兼容）。
    env_fallback: GenMediaUpstreams,
}

/// genmedia 配置只读视图（L2a，`GET /admin/genmedia/status` 回显）：各家 effective base_url（非敏感，
/// `None` = 未显式配、走 bootstrap 默认）+ 配置文件是否可写（决定前端编辑/写端点是否开放）。**不含 api_key**
/// （敏感，status 仅经 provider 就绪 `enabled` 间接反映，绝不回显 key 值）。
pub struct GenMediaEffectiveView {
    /// 配了 `FFLOCORE_GENMEDIA_CONFIG` 可写文件 → 写端点可落盘、前端可编辑；false = 仅 env 接入（写端点 409）。
    pub config_writable: bool,
    pub gemini_base: Option<String>,
    pub sensenova_base: Option<String>,
    pub seedance_base: Option<String>,
    pub veo_base: Option<String>,
    pub mimo_base: Option<String>,
}

/// 五家 genmedia 上游未显式配 base_url 时走的 bootstrap 默认（单一真源，#203 P2-4）：[`build_genmedia_state`]
/// 构造 provider 时 `unwrap_or` 于此，`GET /admin/genmedia/status` 也回显它（`default_base_url`）——前端不再
/// 各自硬编码一份、避免前后端双源漂移。Veo 走与 Gemini 同一 AI Studio v1beta 域。
pub(crate) const GENMEDIA_DEFAULT_GEMINI_BASE: &str =
    "https://generativelanguage.googleapis.com/v1beta";
pub(crate) const GENMEDIA_DEFAULT_SENSENOVA_BASE: &str = "https://token.sensenova.cn/v1";
pub(crate) const GENMEDIA_DEFAULT_SEEDANCE_BASE: &str = "https://ark.cn-beijing.volces.com/api/v3";
pub(crate) const GENMEDIA_DEFAULT_VEO_BASE: &str = GENMEDIA_DEFAULT_GEMINI_BASE;
pub(crate) const GENMEDIA_DEFAULT_MIMO_BASE: &str = "https://token-plan-sgp.xiaomimimo.com/v1";

/// 据有效上游配置 + S3（+ 可选 job 库）构造生成子系统（ADR 0017；L2a 抽出供 boot 与 `reload_genmedia` 复用）。
/// 各家配了 key 才建对应 provider；视频另需 `database_url`（job 持久化）。图像/视频/音频任一就绪即 `Some`
/// （缺的那类端点各自 503）。provider 构造失败一律 warn + 跳过，绝不挡启动/热切（旁路非致命，同 S3/留存姿态）。
fn build_genmedia_state(
    up: &GenMediaUpstreams,
    database_url: Option<&str>,
    s3: &Arc<S3Client>,
) -> Option<Arc<GenMediaState>> {
    // 图像 provider（Gemini，切片1b）——配了 key 才建。默认 v1beta（出图 `responseModalities`/`imageConfig` 是
    // v1beta 特性，`/v1` 会 400，真机验证 2026-06-16）。
    let image_provider: Option<Arc<dyn ImageGenerationProvider>> =
        up.gemini_key.as_ref().and_then(|api_key| {
            let base_url = up.gemini_base.as_deref().unwrap_or(GENMEDIA_DEFAULT_GEMINI_BASE);
            match fflocore_genmedia::GeminiImageProvider::new(base_url, api_key.expose()) {
                Ok(p) => {
                    tracing::info!("ADR 0017 切片1b：生成子系统（Gemini 图像）已启用");
                    Some(Arc::new(p) as Arc<dyn ImageGenerationProvider>)
                }
                Err(e) => {
                    tracing::warn!(error = %e, "图像生成 provider 构造失败，停用（推理/视频不受影响）");
                    None
                }
            }
        });

    // 图像 provider（SenseNova，图像 family 第二家）——配了 key 才建。默认商汤 token-plan 域。
    let sensenova_image_provider: Option<Arc<dyn ImageGenerationProvider>> =
        up.sensenova_key.as_ref().and_then(|api_key| {
            let base_url = up
                .sensenova_base
                .as_deref()
                .unwrap_or(GENMEDIA_DEFAULT_SENSENOVA_BASE);
            match fflocore_genmedia::SenseNovaImageProvider::new(base_url, api_key.expose()) {
                Ok(p) => {
                    tracing::info!("生成子系统（SenseNova 图像）已启用");
                    Some(Arc::new(p) as Arc<dyn ImageGenerationProvider>)
                }
                Err(e) => {
                    tracing::warn!(error = %e, "SenseNova 图像生成 provider 构造失败，停用（推理/Gemini 图像/视频不受影响）");
                    None
                }
            }
        });

    // 视频 provider（Seedance，切片2）——配了 key 才建；另需 job 存储才真正可用。
    let video_provider: Option<Arc<dyn VideoGenerationProvider>> =
        up.seedance_key.as_ref().and_then(|api_key| {
            let base_url = up.seedance_base.as_deref().unwrap_or(GENMEDIA_DEFAULT_SEEDANCE_BASE);
            match fflocore_genmedia::SeedanceProvider::new(base_url, api_key.expose()) {
                Ok(p) => Some(Arc::new(p) as Arc<dyn VideoGenerationProvider>),
                Err(e) => {
                    tracing::warn!(error = %e, "视频生成 provider 构造失败，停用（推理/图像不受影响）");
                    None
                }
            }
        });

    // Veo provider（Google Gemini AI Studio LRO，切片3）——配了 key 才建；另需 job 存储才真正可用（同 Seedance）。
    let veo_provider: Option<Arc<dyn VideoGenerationProvider>> =
        up.veo_key.as_ref().and_then(|api_key| {
            let base_url = up.veo_base.as_deref().unwrap_or(GENMEDIA_DEFAULT_VEO_BASE);
            match fflocore_genmedia::VeoProvider::new(base_url, api_key.expose()) {
                Ok(p) => Some(Arc::new(p) as Arc<dyn VideoGenerationProvider>),
                Err(e) => {
                    tracing::warn!(error = %e, "Veo 视频 provider 构造失败，停用（推理/图像/Seedance 不受影响）");
                    None
                }
            }
        });

    // MiMo TTS provider（文生音，切片3b）——配了 key 才建；同步小产物，**无需** job 存储（不依赖 DATABASE_URL）。
    let audio_provider: Option<Arc<dyn AudioGenerationProvider>> =
        up.mimo_key.as_ref().and_then(|api_key| {
            let base_url = up.mimo_base.as_deref().unwrap_or(GENMEDIA_DEFAULT_MIMO_BASE);
            match fflocore_genmedia::MimoTtsProvider::new(base_url, api_key.expose()) {
                Ok(p) => {
                    tracing::info!("ADR 0017 切片3b：生成子系统（MiMo 文生音 TTS）已启用");
                    Some(Arc::new(p) as Arc<dyn AudioGenerationProvider>)
                }
                Err(e) => {
                    tracing::warn!(error = %e, "MiMo TTS provider 构造失败，停用（推理/图像/视频不受影响）");
                    None
                }
            }
        });

    // 视频 job 持久化：配了**任一**视频 provider（Seedance/Veo）才需要；缺 DATABASE_URL → 视频不可用（job 态无处存）。
    let any_video_provider = video_provider.is_some() || veo_provider.is_some();
    let job_store: Option<Arc<TenantStore>> = if any_video_provider {
        match database_url {
            Some(url) => match TenantStore::connect_lazy(url) {
                Ok(s) => {
                    if video_provider.is_some() {
                        tracing::info!("ADR 0017 切片2：生成子系统（Seedance 视频）已启用");
                    }
                    if veo_provider.is_some() {
                        tracing::info!("ADR 0017 切片3：生成子系统（Veo 视频）已启用");
                    }
                    Some(Arc::new(s))
                }
                Err(e) => {
                    tracing::warn!(error = %e, "视频 job 存储连接池构建失败，视频子系统停用");
                    None
                }
            },
            None => {
                tracing::warn!(
                    "配了 FFLOCORE_GENMEDIA_{{SEEDANCE,VEO}}_API_KEY 但无 DATABASE_URL（job 无处持久化），视频子系统停用"
                );
                None
            }
        }
    } else {
        None
    };

    let video_enabled = any_video_provider && job_store.is_some();
    // 音频（同步、无需 job 存储）可独立启用：图像（任一家）/ 视频 / 音频任一就绪即装 GenMediaState。
    if image_provider.is_some()
        || sensenova_image_provider.is_some()
        || video_enabled
        || audio_provider.is_some()
    {
        Some(Arc::new(GenMediaState {
            image_provider,
            sensenova_image_provider,
            video_provider,
            veo_provider,
            audio_provider,
            job_store,
            s3: s3.clone(),
        }))
    } else {
        None
    }
}

/// 方案 A（同 provider 多账号轮换，`FFLOCORE_CREDENTIAL_ROTATION`）：一个轮换池 =
/// base slot（provider 条目 `dynamic::<base>` 引用的槽名）+ 成员 slot 有序列表 + 进程内轮询游标。
/// 语义与施加点见 [`AppState::resolve_credentials`] 末端的覆写逻辑；多副本部署下游标各副本独立
/// （轮询本就均匀，无需共享状态）。
struct RotationPool {
    base: String,
    members: Vec<String>,
    cursor: std::sync::atomic::AtomicUsize,
}

impl RotationPool {
    /// 从 config 映射（`base → 成员列表`）构建池集；顺序无关（池间独立），成员保序保重复（重复 = 加权）。
    fn build_pools(cfg: &HashMap<String, Vec<String>>) -> Vec<RotationPool> {
        Self::rebuild_pools(&[], cfg)
    }

    /// 同 [`build_pools`](Self::build_pools)，但**继承同 base 旧池的游标**——控制台热切池
    /// （`PUT /admin/credentials/rotation`）时若把游标一律归零，每次保存都让轮询从成员 0 重来，
    /// 频繁编辑会把流量偏压在头几把 key 上。仅 base 相同才继承（成员表变了也继承：`cursor % len`
    /// 本就对任意长度成立，偏移一次远好过归零）。
    fn rebuild_pools(
        old: &[RotationPool],
        cfg: &HashMap<String, Vec<String>>,
    ) -> Vec<RotationPool> {
        use std::sync::atomic::Ordering;
        cfg.iter()
            .map(|(base, members)| RotationPool {
                base: base.clone(),
                members: members.clone(),
                cursor: std::sync::atomic::AtomicUsize::new(
                    old.iter()
                        .find(|p| &p.base == base)
                        .map_or(0, |p| p.cursor.load(Ordering::Relaxed)),
                ),
            })
            .collect()
    }

    /// 构建可热切的池槽（[`ArcSwap`]，仿 [`Inner::mining_optin`]）：bootstrap 用。
    fn build_swap(cfg: &HashMap<String, Vec<String>>) -> ArcSwap<Vec<RotationPool>> {
        ArcSwap::from_pointee(Self::build_pools(cfg))
    }
}

struct Inner {
    /// 可热替换的 L4 内核槽位（D 线精化）：`POST /admin/reload` 用新配置重建内核后原子 `store`；
    /// P1.5 起入口路由经 `.load()` 拿当前句柄转发推理。
    kernel: ArcSwap<KernelSlot>,
    /// bootstrap 期记录的 TZ 配置路径（`FFLOCORE_TZ_CONFIG`），作热重载的重建源；`None` = 无源、不可重载。
    tz_config_path: Option<PathBuf>,
    /// 全局请求整体超时（`FFLOCORE_REQUEST_TIMEOUT_SECS`），per-model 无覆盖时的回退值。
    request_timeout: Duration,
    /// 按模型的网关超时覆盖（秒）（P2.0g）：handler 内按入口 model 施加精确超时；空 = 全用 `request_timeout`。
    model_timeouts: HashMap<String, u64>,
    /// tower TimeoutLayer 天花板 = max(全局默认, 所有 per-model 覆盖)（P2.0g）；确保外层永不抢先掐慢模型。
    max_timeout: Duration,
    /// reasoning 跨轮回传剥离的全局灰度开关（P2.0e）；入口据此填 `KernelRequest.strip_reasoning_history`。
    strip_reasoning_history: bool,
    /// BYOK per-org 强制开关（`FFLOCORE_BYOK_ENFORCE`）：true = org 无自有凭证时
    /// [`resolve_credentials`](AppState::resolve_credentials) 返 [`CredentialError::ByokRequired`]（入口 403），
    /// 不回落共享 env key。默认 false = 现状回落（数据驻留口径，见 config `byok_enforce`）。
    byok_enforce: bool,
    /// RBAC Step 2c（ADR 0015 D6）：break-glass 内容读取审批强制开关（`FFLOCORE_BREAK_GLASS_CONTENT_APPROVAL`）。
    /// true = 平台读某 org 留存内容须该 org 有 active break-glass 窗口（[`admin_authz`](crate::admin_auth::admin_authz)
    /// 在 content-read 放行前查 [`TenantAdmin::has_active_break_glass`]，无窗口即 403）；false = 现状（持
    /// content-read token 即可读，见 [`break_glass_content_approval`](AppState::break_glass_content_approval)）。
    break_glass_content_approval: bool,
    /// per-org BYOK 覆盖策略（v2，`FFLOCORE_BYOK_OVERRIDES`）：覆盖 fleet 级 [`byok_enforce`](Inner::byok_enforce)。
    /// [`resolve_credentials`](AppState::resolve_credentials) 读 [`effective_byok_enforce`](AppState::effective_byok_enforce)
    /// 据此判该 org 是否强制（enforce/exempt/继承 fleet）。包 [`ArcSwap`] 支持运行时热切
    /// （superadmin `PUT /admin/byok/{org}`）。默认空覆盖 = 全租户继承 fleet 默认。
    byok_overrides: ArcSwap<ByokOverridePolicy>,
    /// 跨副本鉴权缓存失效广播发布器（多副本 v1，§4 P1）：`Some` = 配了 `FFLOCORE_REDIS_URL` 且 Redis 可连。
    /// admin 改/停 vkey 失效本地缓存后经此 `broadcast`，让**其他**副本即时清缓存（撤销不等 ≤TTL）。
    /// `None` = 未配 Redis / 连不上（**fail-open**：本地失效仍生效，仅无跨副本传播；单副本部署零行为变化）。
    invalidation_publisher: Option<Arc<crate::cache_bus::InvalidationPublisher>>,
    /// 租户解析器（P2a.2）：`Some` = 配了 `DATABASE_URL`、入口强制鉴权；`None` = 未配（骨架/dev passthrough）。
    /// 与 `kernel` 同款 `Option<Arc<dyn _>>`：测试可注入 mock，生产由 [`bootstrap`](AppState::bootstrap) 据配置构建。
    tenant_resolver: Option<Arc<dyn TenantResolver>>,
    /// **租户管理凭证**解析器（RBAC Step 2a，ADR 0015）：`Some` = 配了 `DATABASE_URL`，admin 面可认租户级
    /// 凭证（绑 org）；`None` = 未配（仅平台 env token）。与 `tenant_resolver` 同款 `Option<Arc<dyn _>>`、同
    /// `DATABASE_URL` 装配；其缓存与 `tenant_resolver` 一起在 [`invalidate_auth_cache_local`] 整清（吊销零延迟）。
    ///
    /// [`invalidate_auth_cache_local`]: AppState::invalidate_auth_cache_local
    admin_cred_resolver: Option<Arc<dyn AdminCredentialResolver>>,

    /// 租户上游凭证后端（P2b.4）：`bootstrap` 据 `FFLOCORE_SECRETS_BACKEND` 选 file/vault，外包 moka TTL 缓存。
    /// 注入位据 `OrgId` 经 [`resolve_credentials`](AppState::resolve_credentials) 异步取该租户的 slot。
    /// P2a.3 的 `Arc<TenantCredentials>` 直接持有收编为 `FileBackend`（trait 抽象，可换 `VaultBackend`）。
    secrets: Arc<dyn SecretBackend>,

    /// 可写凭证句柄（控制台落盘**全局共享** key）：`Some` 仅当 file 后端且配了 `FFLOCORE_TENANT_CREDENTIALS`
    /// 文件路径。`None` = vault 后端 / 未配文件路径 → 控制台凭证写入返 409（不可落盘）。与 `secrets` 同实例。
    writable_secrets: Option<Arc<FileBackend>>,
    /// 缓存壳具体句柄（与 `secrets` 同实例）：写全局 key 后 `invalidate_all` 让新值立即生效（不等 TTL）。
    secrets_cache: Option<Arc<CachingBackend>>,
    /// 方案 A 凭证轮换池（空 = 不轮换）：[`resolve_credentials`](AppState::resolve_credentials) 末端按池
    /// 逐请求覆写 base slot 值，让同一 provider 条目在 N 个物理账号 key 间轮转（multi-account-lb 方案 A）。
    /// 源 = `FFLOCORE_CREDENTIAL_ROTATION_FILE`（控制台可写）或 inline `FFLOCORE_CREDENTIAL_ROTATION`。
    /// 包 [`ArcSwap`] 支持运行时热切（`PUT /admin/credentials/rotation` 写文件后 `store`，无需重启）；
    /// 热路径读一律 `load_full()` 拿 `Arc`（跨 await 持有 `Guard` 会卡住 `Send`）。
    credential_rotation: ArcSwap<Vec<RotationPool>>,

    /// 成本计量落库（P2b.1）：`Some` = 配了 `DATABASE_URL` 且价目录加载成功，入口响应后异步落四维账本；
    /// `None` = 未配库 / 价目录加载失败（降级停用，绝不拖垮启动或热路径）。与 `tenant_resolver` 同款
    /// `Option<Arc<dyn _>>`：测试可注入 mock sink，生产由 [`bootstrap`](AppState::bootstrap) 据配置构建。
    metering: Option<Arc<dyn MeteringSink>>,

    /// 分层预算闸（P2b.2）：`Some` = 配了 `DATABASE_URL` + `FFLOCORE_BUDGETS` 且预算播种成功，入口前置闸
    /// 据此 402/告警；`None` = 未配（passthrough，零行为变更）。与 `metering` 同款 `Option<Arc<dyn _>>`。
    budget_gate: Option<Arc<dyn BudgetGate>>,

    /// per-VKey 限流闸（P2b.3）：`Some` = 配了 `FFLOCORE_REDIS_URL` + `FFLOCORE_RATE_LIMITS`。
    /// `None` = 未配（passthrough）。与 `budget_gate` 同款 `Option<Arc<dyn _>>`。
    rate_limiter: Option<Arc<dyn RateLimitGate>>,
    /// 限流降级标志（/readyz 暴露）：Redis 不可达 fail-open 时置位。
    rate_limiter_degraded: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// 启动期迁移状态快照（/readyz 暴露，F0/P0-4）：`applied`（已应用）/ `degraded: db unreachable`
    /// （PG 启动期暂态不可达，跳过迁移降级起、待重启自愈）/ `disabled`（未配 DATABASE_URL）。boot 定格、
    /// 运行期不变（迁移是 boot 一次性动作）。
    db_migration_status: &'static str,
    /// bootstrap 期记录的限流规则文件路径（`FFLOCORE_RATE_LIMITS`），作 [`reload_rate_limits`](AppState::reload_rate_limits)
    /// 的重读源；与 `routing_policies_path`/`tz_config_path` 同款「boot 记路径、reload 读字段」模式（不再运行时重读 env）。
    /// `None` = 未配限流（`reload_rate_limits` 直接 `Ok(())`）。
    rate_limits_path: Option<PathBuf>,

    /// 模型级自适应限速闸（ADR 0018 Layer C'）：`Some` = 配了 `FFLOCORE_ADAPTIVE_RATE_LIMIT` + `FFLOCORE_REDIS_URL`。
    /// `None` = 未配（零行为变化）。降级态由闸自身 [`AdaptiveRateGate::degraded`] 暴露（无需独立标志字段）。
    adaptive_rate_limiter: Option<Arc<dyn AdaptiveRateGate>>,

    /// 上游 provider 静态 RPM 闸（ADR 0018 Layer C''）：`Some` = 配了 `FFLOCORE_UPSTREAM_LIMITS` +
    /// `FFLOCORE_REDIS_URL` 且启动期 Redis 可达。`None` = 未配 / 启动期 Redis 不可达（零行为变化）。
    /// `provider → rpm` 表在闸内（启动期装载、运行期不变）；运行期降级态由闸自身
    /// [`UpstreamRateGate::degraded`] 暴露。
    upstream_rate_limiter: Option<Arc<dyn UpstreamRateGate>>,
    /// 是否**配置了** `FFLOCORE_UPSTREAM_LIMITS`（与闸是否装起来解耦）。
    ///
    /// 为什么要单独一个字段（codex P2）：光看 `upstream_rate_limiter.is_none()` 分不清「压根没配」与
    /// 「配了但启动期 Redis 不可达、闸没装起来」——后者是**配置的保护整个消失了**，却会和前者一样报
    /// `disabled`、把 `/readyz` 的依赖 gauge 顶成 up，运维除了那条一次性 boot warn（易被日志聚合吃掉）
    /// 再无信号。二者一分开，后者即可诚实报 degraded、被告警抓住（同 `RETENTION_ACTIVE` gauge 的教训）。
    upstream_limits_configured: bool,

    /// L0 全 prompt 精确指纹缓存闸（ADR 0019 D2）：`Some` = 配了 `FFLOCORE_EXACT_CACHE` + `FFLOCORE_REDIS_URL`
    /// 且启动期 Redis 可达。`None` = 未配 / 启动期 Redis 不可达（零行为变化）。opt-in org 集 + TTL 在闸内。
    exact_cache: Option<Arc<dyn crate::exact_cache::ExactCache>>,

    /// ADR 0019 D3 · L1 provider 前缀缓存编排 opt-in org 集：`Some` = 配了 `FFLOCORE_PREFIX_CACHE`
    /// （per-org opt-in，**无需 Redis**——前缀缓存在 provider 侧，FFLOCore仅注入控制头/块）；`None` = 未配（零行为变化）。
    /// opt-in org 的请求在 ingress 注入 anthropic system-prompt-only `cache_control` / openai `prompt_cache_key`。
    prefix_cache: Option<Arc<std::collections::HashSet<String>>>,

    /// admin 面各角色 bearer token（RBAC，ADR 0009；承 P2b.5 单 token）：任一角色配了 token →
    /// `/admin/*` 按最小权限校验；全空 = **全拒 403**（admin 面默认关、零信任，用户拍板）。见 [`crate::admin_auth`]。
    admin_tokens: AdminTokens,
    /// admin 动作的 actor 标识（P2b.5，落审计 `actor` 列）；未配回退 `admin`（见 [`admin_actor`](AppState::admin_actor)）。
    admin_actor: Option<String>,

    /// 审计 sink（P2b.5）：`Some` = 配了 `DATABASE_URL`，admin 动作**同步**落 append-only 审计；
    /// `None` = 未配库（不审计 passthrough）。与 `metering` 同款 `Option<Arc<dyn _>>`、独立惰性连接池。
    audit: Option<Arc<dyn AuditSink>>,

    /// 内容留存 sink（P3b.1）：`Some` = 配了 `FFLOCORE_CLICKHOUSE_URL` 且建表成功，入口响应后**旁路**
    /// `tokio::spawn` 异步落 CH 元数据；`None` = 未配 / CH 不可达（停用，绝不拖垮启动或热路径）。
    /// 与 `metering` 同款 `Option<Arc<dyn _>>`、fire-and-forget 语义。
    retention: Option<Arc<dyn RetentionSink>>,

    /// GDPR 级联删除出口（P3b.3）：`Some` = 配了 `FFLOCORE_CLICKHOUSE_URL`（与 `retention` 同源、
    /// 共享同一 CH/S3 句柄）。admin `DELETE /admin/retention/*` 经此按 trace/租户删 CH+S3；handler
    /// 将实际擦除放入 detached task，删除开始/结束均落 P2b.5 审计。区别 `retention` 的 fire-and-forget——
    /// 删除是合规强权动作，task 仍返 Result 可断言。
    gdpr: Option<Arc<dyn RetentionEraser>>,

    /// 数据资产读取层（P5.1）：`Some` = 配了 `FFLOCORE_CLICKHOUSE_URL`（与 `retention`/`gdpr` 同源、
    /// 共享同一 CH/S3 句柄）。admin `GET /admin/retention/*` 经此读取/检索/回放留存语料（org 强制隔离 +
    /// 落审计）。区别 `retention` 的 fire-and-forget——读取返 Result 可断言（archetype B）。
    reader: Option<Arc<dyn RetentionReader>>,

    /// 数据资产知识抽取导出（P5.2a）：`Some` = 配了 `FFLOCORE_CLICKHOUSE_URL`（与 `reader` 同源 CH 句柄）。
    /// admin `GET /admin/retention/{org}/export` 经此批量导出元数据 + provenance（**指针式、无内容体**）。
    /// 与 `reader` 同款 `Option<Arc<dyn _>>`（archetype B 返 Result）。
    extraction_exporter: Option<Arc<dyn ExtractionExporter>>,

    /// 去重冗余报告（P5.2b·F9.3.2）：`Some` = 配了 `FFLOCORE_CLICKHOUSE_URL`（与 `reader`/`exporter` 同源 CH）。
    /// admin `GET /admin/retention/{org}/dedup` 经此机械精确去重（`GROUP BY` 指纹 → 簇 + 计数 + 指针，
    /// **只哈希 + 计数 + 指针、无内容内联** → ReadCatalog 档）。同款 `Option<Arc<dyn _>>`（archetype B）。
    dedup_analyzer: Option<Arc<dyn DedupAnalyzer>>,

    /// P5 挖掘 opt-in 授权（P5.2a，ADR 0011 D4）：导出 handler 据此 gate（未 opt-in → 403）。
    /// **与留存档位解耦**——「留了存 ≠ 授权挖掘」（ADR 0016 D5）。默认空集 = 全租户未 opt-in（红线 §6.2 默认关）。
    /// B4b：包 [`ArcSwap`] 支持运行时热切授权（superadmin `PUT /admin/retention/{org}/mining-optin`）。
    mining_optin: ArcSwap<MiningOptInPolicy>,

    /// B4a 留存配置只读快照（档位 + 挖掘 opt-in + guardrail PII 状态）：boot 期趁策略仍在手时一次性捕获，
    /// 供 `GET /admin/retention-config`（auditor 只读内省）。运行期只读、零存储改动；热切档位是 B4b 独立 PR。
    retention_config: RetentionConfigSnapshot,

    /// L2 guardrail 链（P3④）：`Some` = 配了 `FFLOCORE_GUARDRAIL_POLICIES`，入口 pre/post 据此脱敏/审核；
    /// `None` = 未配（passthrough，零行为变更）。config fail-fast / 运行期 fail-open（单元 panic 不冒泡）。
    guardrail: Option<Arc<dyn fflocore_guardrail::GuardrailChain>>,

    /// L3 智能路由（P3③）：`Some` = 配了路由策略，`KernelRequest` 构造前一次性决策选 effective model；
    /// `None` = 未配（passthrough，零行为变更）。决策**永不致请求失败**（失败回落入口 model，ADR 0007 D4）。
    /// **可热换**（实时路由后台可开）：`reload_router` 据 [`routing_policies_path`](Inner::routing_policies_path)
    /// 重建后原子 `store`（仿 [`kernel`](Inner::kernel) 槽，包 [`RouterSlot`] 使 trait object 可入 `ArcSwap`）；
    /// 读路径 `.load()` 无锁。失败不换（fail-safe）。
    router: ArcSwap<RouterSlot>,

    /// bootstrap 期记录的路由策略文件路径（`FFLOCORE_ROUTING_POLICIES`），作 [`reload_router`](AppState::reload_router)
    /// 与模式开关的重建源；`None` = 无源（路由未配，模式开关返 503）。
    routing_policies_path: Option<PathBuf>,

    /// L3.2 embedder（语义路由质心 embed 用）：boot 期**只要 embedder env 齐就建并存**（不再仅活跃语义档才建），
    /// 供 off→shadow 热翻档时重建质心复用；`None` = 无 embedder env（无语义路由）。embedding 始终外接 API。
    embedder: Option<Arc<dyn fflocore_routing::Embedder>>,

    /// 计量账本读侧（P1 读侧基座）：`Some` = 配了 `DATABASE_URL`，admin `GET /admin/{usage,logs,cost}`
    /// 经此按 org 只读账本（用量明细 + 四维成本归因）；`None` = 未配库（409）。与 `audit` 同款
    /// `Option<Arc<dyn _>>`、独立惰性连接池；读侧行级隔离仍收口在 `OrgScope`（[`UsageReader`] 委派）。
    usage: Option<Arc<dyn UsageReader>>,

    /// 租户治理读侧（P3 密钥与租户）：`Some` = 配了 `DATABASE_URL`，admin `GET /admin/tenants/{org}`
    /// 经此按 org 读组织树（Org→Team→Project→VKey,绝不出 `key_hash`）；`None` = 未配库（409）。
    /// 与 `usage` 同款 `Option<Arc<dyn _>>`；后续预算读/租户 CRUD 复用同句柄（[`TenantAdmin`] 加方法）。
    tenant_admin: Option<Arc<dyn TenantAdmin>>,

    /// 企业 P1（契约 D4）：join 兑换限流闸（固定窗口：全局 + 来源 IP，内存有界）。
    /// 恒启用（不随 DATABASE_URL 缺席关闭——限流是防刷面，不是功能开关）。
    join_gate: Arc<crate::ingress::JoinRateLimiter>,

    /// 企业 P1（契约 D4）：配置的外部 https origin（`FFLOCORE_EXTERNAL_ORIGIN`），join 兑换响应
    /// 生成 `profile.url` 用。未配 → None（回 null，桌面以自身接入 origin 兜底）。
    external_origin: Option<String>,

    /// 数据面 DoS 界限（审计 R7）：并发门 + 流式 idle 超时 + full 档字节上限（见 [`DataPlaneLimits`]）。
    limits: DataPlaneLimits,

    /// 模型库 resolver 共享热槽（[`SharedResolver`] = `Arc<ArcSwap<Resolver>>`）：boot 期从内置种子 +
    /// overrides.toml + 价表（编译期内嵌）+ 可选运行期 overlay（`FFLOCORE_MODEL_LIBRARY_OVERLAY`）装配一个，
    /// **计费 sink / 预算闸 / 本字段（A2 strip + 展示 + 价目录）三处共享同一句柄**。上传 overlay 后
    /// [`swap_model_library`](AppState::swap_model_library) 原子 `store` 一次三处全见——改价/补上下文免重建生效。
    /// `None` = 内置种子损坏（A2 回退名字模式、计费停用、配了预算则 fail-fast）。
    capability_resolver: Option<SharedResolver>,

    /// 生成子系统（ADR 0017 切片1b，图像同步；**L2a 可热换**）：`load_full()` 取当前句柄，`Some` = 配齐生成
    /// 上游 api_key + S3，`POST /v1/genmedia/images` 经此调上游出图、产物落 S3；`None` = 未配（生成端点 503）。
    /// 旁路 TZ kernel、自带平台级专属上游（见 [`GenMediaState`]；平台 key 为默认，**per-org BYOK 覆盖**经
    /// [`resolve_genmedia_credential`](Self::resolve_genmedia_credential) per-call 注入，ADR 0017 D5）。L2a 起包
    /// [`ArcSwapOption`] 支持运行时热切——`PUT /admin/genmedia/config` 改 key/base_url 后
    /// [`reload_genmedia`](AppState::reload_genmedia) 据 [`genmedia_rebuild`](Inner::genmedia_rebuild) 重建并原子 store。
    genmedia: ArcSwapOption<GenMediaState>,
    /// genmedia **有效模型白名单**（L2b：出编译期、可热改）：`load_full()` 取当前句柄。默认 = 编译期 const，
    /// 配置文件某家 `models` 非空则覆盖。与 [`Self::genmedia`] 各自 [`ArcSwap`]（白名单独立于 provider 就绪——
    /// 保留「准入校验先于取 provider」的 400/503 顺序）；[`reload_genmedia`](AppState::reload_genmedia) 同次重建两者。
    /// 准入校验（图像/音频/视频端点）、family 路由（`video_provider_for`/`genmedia_credential_slot`）、计费分支
    /// （veo `billed_seconds`）皆经入口 `load` 的同一句柄判定（单请求内一致）。
    genmedia_models: ArcSwap<GenMediaModelSets>,
    /// genmedia 热重建上下文（L2a）：`Some` = boot 期装了 S3（生成子系统启用前提）。[`reload_genmedia`] 据此读配置
    /// 文件重读 4 家 key/base_url（缺字段回退 env 初值）+ 复用 boot 期 S3/database_url 重建；`None` = 无 S3，reload no-op。
    ///
    /// [`reload_genmedia`]: AppState::reload_genmedia
    genmedia_rebuild: Option<GenMediaRebuildCtx>,
}

/// 据 config 构造留存档位策略（默认档 + per-org 覆盖）。**config 校验 fail-fast**：默认档 / 覆盖文件里
/// 的非法档位串（非 off|metadata|full）→ panic（拒启动）；档位文件配了即必须可解析。**与 CH 连接解耦**
/// （无条件校验，不藏在连接 match arm 内——P2b.6 codex 教训）。
fn build_retention_tier_policy(config: &GatewayConfig) -> RetentionTierPolicy {
    let default_tier = match &config.retention_default_tier {
        Some(s) => RetentionTier::parse(s).unwrap_or_else(|| {
            panic!(
                "FFLOCORE_RETENTION_DEFAULT_TIER 非法档位 {s:?}（须 off|metadata|full，fail-fast）"
            )
        }),
        None => RetentionTier::Metadata,
    };
    let overrides: HashMap<String, RetentionTier> = match &config.retention_tiers {
        Some(path) => load_retention_tiers(Path::new(path))
            .expect("FFLOCORE_RETENTION_TIERS 解析失败：配了即必须可解析（fail-fast）")
            .into_iter()
            .map(|seed| {
                let tier = RetentionTier::parse(&seed.tier).unwrap_or_else(|| {
                    panic!(
                        "FFLOCORE_RETENTION_TIERS 含非法档位 {:?}（org={}，须 off|metadata|full，fail-fast）",
                        seed.tier, seed.org_id
                    )
                });
                (seed.org_id, tier)
            })
            .collect(),
        None => HashMap::new(),
    };
    RetentionTierPolicy::new(default_tier, overrides)
}

/// 审计 F11：full 档留存与 PII guardrail 是两个独立开关——部署 full 档却无 PII 脱敏时，S3 里是
/// **原始 PII** 而 replay 标注「已脱敏」→ 合规误判。boot 时交叉校验两份配置：任一 org 解析为 full
/// 档、而该 org 生效 guardrail 的 `pii_mode=Off`（或根本未配 guardrail）→ `Err`（调用方 panic 拒启）。
/// **无条件跑**（不依赖 CH 是否连上——P2b.6 教训：闸式校验不得藏在连接 match arm 内静默过）。
/// jailbreak/output_moderation 不改写内容，**不算** PII 兜底。
fn validate_full_tier_pii_guardrail(
    tiers: &RetentionTierPolicy,
    guardrail: Option<&fflocore_guardrail::GuardrailPolicy>,
) -> Result<(), String> {
    use fflocore_guardrail::PiiMode;
    let pii_on = |org: &str| {
        guardrail
            .map(|g| g.resolve(org).pii_mode != PiiMode::Off)
            .unwrap_or(false)
    };
    let mut offenders: Vec<String> = Vec::new();
    if tiers.default_tier() == RetentionTier::Full {
        // ① 纯默认组合：默认档 full → 未列覆盖的所有 org 都 full → 默认 guardrail 策略须 PII 开。
        let default_pii_on = guardrail
            .map(|g| g.default_policy().pii_mode != PiiMode::Off)
            .unwrap_or(false);
        if !default_pii_on {
            offenders.push("<default>".to_string());
        }
        // ② 交叉位：guardrail per-org 覆盖把 PII 关掉、而该 org 档位解析仍 full。
        if let Some(g) = guardrail {
            for (org, p) in g.org_overrides() {
                if p.pii_mode == PiiMode::Off && tiers.resolve(org) == RetentionTier::Full {
                    offenders.push(org.to_string());
                }
            }
        }
    }
    // ③ 档位 per-org 覆盖为 full 的 org：生效 guardrail 须 PII 开。
    for (org, tier) in tiers.org_overrides() {
        if tier == RetentionTier::Full && !pii_on(org) {
            offenders.push(org.to_string());
        }
    }
    if offenders.is_empty() {
        return Ok(());
    }
    offenders.sort();
    offenders.dedup();
    Err(format!(
        "审计 F11：full 档留存要求该 org 启用 PII guardrail（pii_mode≠off），否则 S3 存原始 PII \
         而回放标「已脱敏」。违规 org: [{}]。请为其配置 FFLOCORE_GUARDRAIL_POLICIES\
         （pii_mode=redact/mask/hash/reversible）或把留存档位降为 metadata/off。",
        offenders.join(", ")
    ))
}

/// 据 config 构造 P5 挖掘 opt-in 授权策略（P5.2a，ADR 0011 D4）。**config fail-fast**：opt-in 文件配了即
/// 必须可解析（畸形 → panic 拒启动，仿 [`build_retention_tier_policy`]）；未配 → 空集 = 全租户未 opt-in
/// （导出端点 403）。**与 CH 连接解耦**——无条件校验，不藏在连接 match arm 内（P2b.6 codex 教训）。
fn build_mining_optin_policy(config: &GatewayConfig) -> MiningOptInPolicy {
    match &config.mining_optin {
        Some(path) => {
            let seeds = load_mining_optin(Path::new(path))
                .expect("FFLOCORE_P5_MINING_OPTIN 解析失败：配了即必须可解析（fail-fast）");
            MiningOptInPolicy::new(seeds.into_iter().map(|s| s.org_id))
        }
        None => MiningOptInPolicy::default(),
    }
}

/// per-org BYOK 覆盖策略（v2）：配了 `FFLOCORE_BYOK_OVERRIDES` → 必须可解析（畸形/非法 mode → panic 拒启动，
/// 仿 [`build_mining_optin_policy`]）；未配 → 空覆盖 = 全租户继承 fleet 级 `byok_enforce`。
fn build_byok_override_policy(config: &GatewayConfig) -> ByokOverridePolicy {
    match &config.byok_overrides {
        Some(path) => {
            let seeds = load_byok_overrides(Path::new(path))
                .expect("FFLOCORE_BYOK_OVERRIDES 解析失败：配了即必须可解析（fail-fast）");
            ByokOverridePolicy::new(seeds)
        }
        None => ByokOverridePolicy::default(),
    }
}

/// B4a 留存配置只读快照（`GET /admin/retention-config` 的数据底）。档位策略与 guardrail 策略 boot 后分别
/// 被移入 `Arc<dyn RetentionSink>`（trait 仅暴露 `resolve_tier`）与 `Arc<dyn GuardrailChain>`（trait 对象不可
/// 枚举），故此处趁两份策略仍在手时快照出只读视图（spec §6 B4a 推荐法：装配期保留配置快照，零存储改动）。
/// 全字段为**所有者 String/bool**——脱离原策略生命周期、运行期只读、无热换需求（B4b 热切是独立 PR）。
#[derive(Debug, Clone, Default)]
pub struct RetentionConfigSnapshot {
    /// 默认留存档位（off|metadata|full）——未列入 `tier_overrides` 的 org 适用。
    pub default_tier: String,
    /// per-org 档位覆盖 `(org_id, tier)`，已按 org_id 排序（稳定展示）。
    pub tier_overrides: Vec<(String, String)>,
    /// 已 opt-in P5 挖掘的 org_id（已排序）。**与档位解耦**——「留存 ≠ 授权挖掘」。
    pub mining_optin: Vec<String>,
    /// 默认 guardrail 是否启用 PII 脱敏（pii_mode≠off）——`false` 含「未配 guardrail」。
    pub guardrail_default_pii_active: bool,
    /// per-org guardrail PII 覆盖 `(org_id, pii_active)`，已按 org_id 排序。前端据此 + 档位算「full 档却裸奔」警告。
    pub guardrail_overrides: Vec<(String, bool)>,
}

impl RetentionConfigSnapshot {
    /// 趁档位/guardrail 策略仍在手时快照二者（boot 期，移入 trait 对象前调用）。`mining_optin` 留空，
    /// 待 `set_mining` 在 opt-in 策略建好后补齐（opt-in 在档位移入 sink 之后才构造，故分两步）。
    fn capture_policies(
        tiers: &RetentionTierPolicy,
        guardrail: Option<&fflocore_guardrail::GuardrailPolicy>,
    ) -> Self {
        let mut tier_overrides: Vec<(String, String)> = tiers
            .org_overrides()
            .map(|(org, tier)| (org.to_string(), tier.as_str().to_string()))
            .collect();
        tier_overrides.sort();
        let (guardrail_default_pii_active, mut guardrail_overrides) = match guardrail {
            Some(g) => (
                g.default_policy().pii_mode != fflocore_guardrail::PiiMode::Off,
                g.org_overrides()
                    .map(|(org, p)| {
                        (
                            org.to_string(),
                            p.pii_mode != fflocore_guardrail::PiiMode::Off,
                        )
                    })
                    .collect::<Vec<_>>(),
            ),
            None => (false, Vec::new()),
        };
        guardrail_overrides.sort();
        Self {
            default_tier: tiers.default_tier().as_str().to_string(),
            tier_overrides,
            mining_optin: Vec::new(),
            guardrail_default_pii_active,
            guardrail_overrides,
        }
    }

    /// 补齐挖掘 opt-in 名单（opt-in 策略在档位移入 sink 之后才建，故与 [`capture_policies`] 分两步）。
    fn set_mining(&mut self, policy: &MiningOptInPolicy) {
        let mut orgs: Vec<String> = policy.opted_in_orgs().map(str::to_string).collect();
        orgs.sort();
        self.mining_optin = orgs;
    }
}

/// 据 config 构造 S3 客户端（full 档冷存）：四项 env 全齐才 `Some`；缺任一 → `None`（full 档降级 metadata）。
/// 旁路非致命：构造失败 / 部分配置一律 warn + None，绝不挡启动。
fn build_retention_s3_client(config: &GatewayConfig) -> Option<Arc<S3Client>> {
    match (
        config.s3_endpoint.as_deref(),
        config.s3_bucket.as_deref(),
        config.s3_access_key.as_deref(),
        config.s3_secret_key.as_ref(),
    ) {
        (Some(endpoint), Some(bucket), Some(access_key), Some(secret_key)) => {
            // 审计 R2/F33：非本机 http 端点 → 留存内容明文上传 / SigV4 签名可重放 → full 档降级 metadata。
            // 可信内网（docker overlay）设 FFLOCORE_RETENTION_ALLOW_INSECURE_HTTP=true 放行。
            if let Err(e) = fflocore_retention::check_retention_transport(
                endpoint,
                config.retention_allow_insecure_http,
            ) {
                tracing::warn!(error = %e, "S3 端点传输不安全（非本机 http），full 档降级为 metadata（推理不受影响）");
                return None;
            }
            let region = config.s3_region.as_deref().unwrap_or("us-east-1");
            match S3Client::new(endpoint, bucket, access_key, secret_key.expose(), region) {
                Ok(c) => Some(Arc::new(c)),
                Err(e) => {
                    tracing::warn!(error = %e, "S3 客户端构造失败，full 档降级为 metadata（推理不受影响）");
                    None
                }
            }
        }
        _ => {
            if config.s3_endpoint.is_some()
                || config.s3_bucket.is_some()
                || config.s3_access_key.is_some()
                || config.s3_secret_key.is_some()
            {
                tracing::warn!(
                    "S3 配置不完整（需 endpoint+bucket+access_key+secret_key 四项齐全），full 档降级为 metadata"
                );
            }
            None
        }
    }
}

/// 据 config seed 构造 guardrail 运行期策略（默认 + per-org 覆盖）。**fail-fast**（无条件、提到任何
/// match 外，仿 retention-tier 教训）：非法 pii_mode / on_failure 串 → panic（拒绝静默无闸放行）。
fn build_guardrail_policy(
    seeds: &[fflocore_config::GuardrailPolicySeed],
) -> fflocore_guardrail::GuardrailPolicy {
    use fflocore_guardrail::{
        FailureMode, OrgGuardrailPolicy, PiiCategories, PiiCategory, PiiMode,
    };

    fn parse_pii(s: &str) -> PiiMode {
        match s {
            // ④.1：全模式实装。
            "off" => PiiMode::Off,
            "redact" => PiiMode::Redact,
            "mask" => PiiMode::Mask,
            "hash" => PiiMode::Hash,
            "reversible" => PiiMode::Reversible,
            other => {
                panic!("非法 pii_mode {other:?}（off|redact|mask|hash|reversible，fail-fast）")
            }
        }
    }
    fn parse_categories(cats: &[String]) -> PiiCategories {
        // 空 = 全集（默认）；非空 = 显式子集；非法类别串 fail-fast（拒绝静默放过该类别 PII）。
        if cats.is_empty() {
            return PiiCategories::All;
        }
        let parsed = cats
            .iter()
            .map(|c| {
                PiiCategory::parse(c).unwrap_or_else(|| {
                    panic!(
                        "非法 pii_category {c:?}（email|phone|bank_card|id_card_cn|ip|api_key，fail-fast）"
                    )
                })
            })
            .collect();
        PiiCategories::Only(parsed)
    }
    fn parse_failure(s: &str) -> FailureMode {
        match s {
            "redact_or_block" => FailureMode::RedactOrBlock,
            "block" => FailureMode::Block,
            "passthrough" => FailureMode::Passthrough,
            other => {
                panic!("非法 on_failure {other:?}（redact_or_block|block|passthrough，fail-fast）")
            }
        }
    }
    let to_policy = |s: &fflocore_config::GuardrailPolicySeed| {
        // ④.2：越狱/输出审核单元已实装——放开 ④.0 的 fail-fast，开关直接消费（越狱单元 + post 审核 +
        // 流式 best-effort 杀流据此生效）。
        OrgGuardrailPolicy {
            pii_mode: parse_pii(&s.pii_mode),
            pii_categories: parse_categories(&s.pii_categories),
            jailbreak: s.jailbreak,
            output_moderation: s.output_moderation,
            on_failure: parse_failure(&s.on_failure),
        }
    };

    let mut default = OrgGuardrailPolicy::default();
    let mut overrides = HashMap::new();
    for seed in seeds {
        match &seed.org_id {
            None => default = to_policy(seed),
            Some(org) => {
                overrides.insert(org.clone(), to_policy(seed));
            }
        }
    }
    fflocore_guardrail::GuardrailPolicy::new(default, overrides)
}

// ---- L3 路由装配（L3.1 条件 + L3.2 语义；fail-fast 仿 `build_guardrail_policy`）----
//
// 非法 `mode`/`op`/`field`/`tier` 串、空 `target_model`/`utterances`/匹配 `value`、threshold 越界 → panic
// （拒绝静默坏路由策略）。`type` 合法性已由 serde 在 `load_routing_policies` 阶段把关（未知 type → 解析失败）。

fn parse_route_op(s: &str) -> fflocore_routing::MatchOp {
    fflocore_routing::MatchOp::parse(s)
        .unwrap_or_else(|| panic!("非法路由条件 op {s:?}（eq|neq|prefix|contains|in，fail-fast）"))
}
fn parse_route_field(s: &str) -> fflocore_routing::TenantField {
    fflocore_routing::TenantField::parse(s).unwrap_or_else(|| {
        panic!("非法 Tenant field {s:?}（org|team|project|virtual_key，fail-fast）")
    })
}
/// 叶子匹配值 fail-fast（F-32a）：空 `value`（trim 后）→ panic。空匹配值在 `prefix`/`contains` 下
/// **恒真**（`starts_with("")`/`contains("")` 真空真 → 一条 typo 把全量流量 match-all 改路由），在
/// `eq`/`in` 下仅匹配空串（死规则）——均为配置错误，与旁边「空 `target_model` fail-fast」同口径拒绝。
/// 注：`All([])`/`Any([])` 的真空语义（恒真/恒假）同属配置错误，由下方 `parse_route_condition` 直接
/// panic 拒（F-32a，PR#218）；本函数只管叶子值。
fn reject_empty_match_value(kind: &str, field: &str, value: &str) {
    if value.trim().is_empty() {
        panic!(
            "路由条件 {kind}（{field}）的匹配值不得为空（空值恒真 match-all 或死规则，fail-fast）"
        );
    }
}
fn parse_route_condition(seed: &fflocore_config::ConditionSeed) -> fflocore_routing::Condition {
    use fflocore_config::ConditionSeed;
    use fflocore_routing::Condition;
    match seed {
        ConditionSeed::All { conditions } => {
            if conditions.is_empty() {
                panic!(
                    "路由条件 All 子条件列表不得为空（vacuous truth 恒真 match-all，fail-fast）"
                );
            }
            Condition::All(conditions.iter().map(parse_route_condition).collect())
        }
        ConditionSeed::Any { conditions } => {
            if conditions.is_empty() {
                panic!("路由条件 Any 子条件列表不得为空（vacuous falsity 恒假死规则，fail-fast）");
            }
            Condition::Any(conditions.iter().map(parse_route_condition).collect())
        }
        ConditionSeed::Not { condition } => {
            Condition::Not(Box::new(parse_route_condition(condition)))
        }
        ConditionSeed::Tag { key, op, value } => {
            reject_empty_match_value("Tag", key, value);
            Condition::Tag {
                key: key.clone(),
                op: parse_route_op(op),
                value: value.clone(),
            }
        }
        ConditionSeed::Model { op, value } => {
            reject_empty_match_value("Model", "model", value);
            Condition::Model {
                op: parse_route_op(op),
                value: value.clone(),
            }
        }
        ConditionSeed::Tenant { field, value } => {
            reject_empty_match_value("Tenant", field, value);
            Condition::Tenant {
                field: parse_route_field(field),
                value: value.clone(),
            }
        }
    }
}

/// `seed.mode` 串 → `RoutingMode`（fail-fast）。
fn parse_routing_mode(seed: &fflocore_config::RoutingPolicySeed) -> fflocore_routing::RoutingMode {
    fflocore_routing::RoutingMode::parse(&seed.mode).unwrap_or_else(|| {
        panic!(
            "非法 routing mode {:?}（off|shadow|live，fail-fast）",
            seed.mode
        )
    })
}

/// `seed.conditional` → 条件规则（mode 无关；空 `target_model` fail-fast）。
fn conditional_rules_of(
    seed: &fflocore_config::RoutingPolicySeed,
) -> Vec<fflocore_routing::ConditionalRule> {
    seed.conditional
        .iter()
        .map(|r| {
            if r.target_model.trim().is_empty() {
                panic!("路由规则 target_model 不得为空（fail-fast）");
            }
            fflocore_routing::ConditionalRule {
                name: r.name.clone(),
                when: parse_route_condition(&r.when),
                target_model: r.target_model.clone(),
            }
        })
        .collect()
}

/// 据 config seed 构造**纯条件**路由器（默认 + per-org 覆盖；无语义档、零网络）。语义档由
/// [`build_composite_router`] 装配（bootstrap 据 `has_semantic` 分流）。
fn build_router(
    seeds: &[fflocore_config::RoutingPolicySeed],
) -> fflocore_routing::ConditionalRouter {
    use fflocore_routing::{ConditionalRouter, OrgRoutingPolicy, RoutingPolicy};

    let mut default = OrgRoutingPolicy::default();
    let mut overrides = HashMap::new();
    for seed in seeds {
        let policy = OrgRoutingPolicy {
            mode: parse_routing_mode(seed),
            conditional: conditional_rules_of(seed),
            semantic: None,
        };
        match &seed.org_id {
            None => default = policy,
            Some(org) => {
                overrides.insert(org.clone(), policy);
            }
        }
    }
    ConditionalRouter::new(RoutingPolicy::new(default, overrides))
}

/// 构造 L3.2 embedder（仅语义路径需要）：endpoint/model/key 缺 → **fail-fast**（配了 semantic 档却无
/// embedder 配置 = 坏配置）。key 经 `SecretValue::expose` 烘焙进 sensitive header（不入日志）。缓存默认 1024。
fn build_embedder(config: &GatewayConfig) -> Arc<dyn fflocore_routing::Embedder> {
    let endpoint = config
        .routing_embedder_endpoint
        .as_deref()
        .expect("FFLOCORE_ROUTING_EMBEDDER_ENDPOINT 必填（路由含 semantic 档，fail-fast）");
    let model = config
        .routing_embedder_model
        .as_deref()
        .expect("FFLOCORE_ROUTING_EMBEDDER_MODEL 必填（路由含 semantic 档，fail-fast）");
    let key = config
        .routing_embedder_key
        .as_ref()
        .expect("FFLOCORE_ROUTING_EMBEDDER_KEY 必填（路由含 semantic 档，fail-fast）");
    let cache = config.routing_embedder_cache.unwrap_or(1024);
    let openai = fflocore_routing::OpenAiEmbedder::new(endpoint, model, key.expose())
        .unwrap_or_else(|e| panic!("embedder 构造失败：{e}"));
    Arc::new(fflocore_routing::CachingEmbedder::new(
        Arc::new(openai),
        cache,
    ))
}

/// boot 期按 env **存在性**建 embedder（实时路由后台可开：存进 [`Inner::embedder`] 供 off→shadow 热翻档复用）。
/// endpoint 缺 → `None`（无语义路由意图，正常）；endpoint 在但 model/key 缺/畸形 → [`build_embedder`] **panic**
/// （部分配置 = 坏配置，保 fail-fast）。与「仅活跃语义档才建」相比，此处**无条件建**，故热翻档时 embedder 必备。
///
/// **⚠️ 刻意的 boot 行为变更（grok B1 复核 P1）**：判据从「有活跃 semantic 档」改为「**配了
/// `FFLOCORE_ROUTING_EMBEDDER_ENDPOINT` 即视为有语义意图**」——与有无 `routing_policies` 文件**解耦**。后果：
/// ① endpoint 在但 model/key 缺，**即使无策略文件也会 boot panic**（原仅活跃语义档才暴露）——更严的 fail-fast，
/// 部分 embedder 配置本就是坏配置；② 配齐 embedder env 但无活跃语义档，会建一个暂不用的 embedder（开销可忽略，
/// 为热翻档预备）。这是 spec D2「为 off→shadow 热翻档复用 embedder」的必要代价。
fn try_build_embedder(config: &GatewayConfig) -> Option<Arc<dyn fflocore_routing::Embedder>> {
    config.routing_embedder_endpoint.as_ref()?; // endpoint 在 = 有 embedder 意图，否则无语义路由
    Some(build_embedder(config))
}

/// **纯配置校验**语义档（无网络）：threshold 范围 + 每类别 tier 合法 + utterances 非空 → 非法返 **Err**。
/// **与 mode 无关**：对所有语义档（含 off-mode 暂存档）校验，坏配置即暴露（codex P2 轮2：不因 mode=off
/// 漏检；embed 网络成本才按 mode 省）。**返 Result**（非 panic）：boot 期 [`rebuild_router`] 的 `.expect`
/// 落 fail-fast、reload 期 [`AppState::reload_router`] 据 Err 保留旧 router（fail-safe）——单一校验真源两用。
fn validate_semantic_seed(sem: &fflocore_config::SemanticPolicySeed) -> Result<(), String> {
    let threshold = sem.score_threshold;
    if !(threshold > 0.0 && threshold <= 1.0) {
        return Err(format!("非法 score_threshold {threshold}（须 0 < t <= 1）"));
    }
    // 空类别集 → 永不命中（classify 恒回落）=「看似启用实则 no-op」的坏配置（codex P2）。
    if sem.categories.is_empty() {
        return Err(
            "semantic 档 categories 不得为空（否则永不命中、看似启用实为 no-op）".to_string(),
        );
    }
    for c in &sem.categories {
        // 空 target_model → live 命中会改写成 ""（非法路由目标）。与条件路径 target 校验一致（codex P1）。
        if c.target_model.trim().is_empty() {
            return Err(format!(
                "语义类别 {:?} 的 target_model 不得为空（命中会改写成空 model）",
                c.name
            ));
        }
        if fflocore_routing::CostTier::parse(&c.tier).is_none() {
            return Err(format!(
                "非法 cost tier {:?}（cheap|strong|unknown）",
                c.tier
            ));
        }
        if c.utterances.is_empty() {
            return Err(format!("语义类别 {:?} 的 utterances 不得为空", c.name));
        }
    }
    Ok(())
}

/// 据**已校验**的 `seed.semantic` 档 boot 期 embed 每类别 utterances → 质心，组成 `SemanticPolicy`。
/// 仅**活跃**（非 off）策略调用（off-mode 暂存档不付 embed 网络成本，codex P2 轮1）。
/// embed 失败（embedder 不可达/返错）→ **Err**（bootstrap `.expect` 落 boot fail-fast，spec §6.3）。
/// 调用前置：[`validate_semantic_seed`] 已校验（tier 合法 / utterances 非空 / threshold 合法）。
async fn embed_semantic_policy(
    sem: &fflocore_config::SemanticPolicySeed,
    embedder: &Arc<dyn fflocore_routing::Embedder>,
) -> Result<fflocore_routing::SemanticPolicy, String> {
    use fflocore_routing::{CostTier, SemanticCategory, SemanticPolicy, centroid_of};

    let mut categories = Vec::with_capacity(sem.categories.len());
    for c in &sem.categories {
        // tier 已经 validate_semantic_seed 校验合法。
        let tier = CostTier::parse(&c.tier).expect("semantic 档 tier 已在 boot 期校验合法");
        let mut vecs = Vec::with_capacity(c.utterances.len());
        for u in &c.utterances {
            let v = embedder
                .embed(u)
                .await
                .map_err(|e| format!("embed 语义示例语句失败（类别 {:?}）：{e}", c.name))?;
            vecs.push(v);
        }
        categories.push(SemanticCategory {
            name: c.name.clone(),
            target_model: c.target_model.clone(),
            tier,
            centroid: centroid_of(&vecs),
        });
    }
    Ok(SemanticPolicy {
        categories,
        score_threshold: sem.score_threshold,
    })
}

/// 据 config seed 构造**条件 + 语义**组合路由器（默认 + per-org 覆盖）。boot 期 embed 质心。
/// embed 失败 → Err（boot fail-fast）；config 非法 → panic。
///
/// **off-mode 语义档不 embed**（codex P2）：`mode=off` 策略永不路由（`CompositeRouter` 短路 Disabled），
/// 其语义档为暂存死配——不付质心 embed 网络成本、不让暂存的 semantic 规则强制 embedder 可用。激活
/// （flip 到 shadow/live）时下一次 boot 才校验 + embed + fail-fast。
async fn build_composite_router(
    seeds: &[fflocore_config::RoutingPolicySeed],
    embedder: &Arc<dyn fflocore_routing::Embedder>,
) -> Result<fflocore_routing::CompositeRouter, String> {
    use fflocore_routing::{CompositeRouter, OrgRoutingPolicy, RoutingMode, RoutingPolicy};

    let mut default = OrgRoutingPolicy::default();
    let mut overrides = HashMap::new();
    for seed in seeds {
        let mode = parse_routing_mode(seed);
        // 仅**活跃**（非 off）策略 embed 语义质心；off-mode 语义档为暂存死配 → semantic=None（不 embed）。
        let semantic = match &seed.semantic {
            Some(s) if mode != RoutingMode::Off => Some(embed_semantic_policy(s, embedder).await?),
            _ => None,
        };
        let policy = OrgRoutingPolicy {
            mode,
            conditional: conditional_rules_of(seed),
            semantic,
        };
        match &seed.org_id {
            None => default = policy,
            Some(org) => {
                overrides.insert(org.clone(), policy);
            }
        }
    }
    Ok(CompositeRouter::new(
        RoutingPolicy::new(default, overrides),
        embedder.clone(),
    ))
}

/// 据策略文件 + 可选 embedder **重建**路由器——bootstrap（`.expect` fail-fast）与 [`AppState::reload_router`]
/// （Err → 保留旧 router，fail-safe）**共用单一真源**。流程：解析 → 校验所有语义档（含 off 暂存）→ 据
/// `has_active_semantic` 分流：活跃语义 → [`build_composite_router`]（embed 质心，缺 embedder → Err）；
/// 否则 → [`build_router`]（纯条件，零网络）。返 **`Ok(router)`** = 装配成功（文件在即返路由器本体；
/// 「未配文件 → None」的分支在调用方判定：bootstrap 外层包 `Some`、[`reload_router`](AppState::reload_router) 路径不存在即不调本 fn）。
async fn rebuild_router(
    path: &Path,
    embedder: Option<&Arc<dyn fflocore_routing::Embedder>>,
) -> Result<Arc<dyn fflocore_routing::Router>, String> {
    let seeds = fflocore_config::load_routing_policies(path)
        .map_err(|e| format!("路由策略解析失败：{e}"))?;
    // 无条件校验所有语义档（off 暂存档也校验，坏配置即暴露；embed 网络成本才按 mode 省，codex P2）。
    for s in &seeds {
        if let Some(sem) = &s.semantic {
            validate_semantic_seed(sem)?;
        }
    }
    let has_active_semantic = seeds
        .iter()
        .any(|s| s.semantic.is_some() && s.mode != "off");
    if has_active_semantic {
        let embedder = embedder.ok_or_else(|| {
            "路由含活跃 semantic 档但无 embedder（配 FFLOCORE_ROUTING_EMBEDDER_*）".to_string()
        })?;
        let composite = build_composite_router(&seeds, embedder).await?;
        tracing::info!(count = seeds.len(), "L3.2 语义降本路由装配（条件→语义）");
        Ok(Arc::new(composite) as Arc<dyn fflocore_routing::Router>)
    } else {
        let router = build_router(&seeds);
        tracing::info!(count = seeds.len(), "L3.1 条件路由装配");
        Ok(Arc::new(router) as Arc<dyn fflocore_routing::Router>)
    }
}

// `impl AppState` 按职责拆入子模块（AppState 审计 P2b，拆文件不拆类型）。
// 各子模块 `use super::*` 继承本文件全部导入与类型定义；`crate::state::*` 路径不变，外部调用点零影响。
mod accessors;
mod bootstrap;
mod credentials;
/// 轮换快照类型上提到 `state::`——ingress 的上游 429 跨槽重试要按**轮换当时那份**池配置换 key
///（见 [`credentials::RotatedPool`] 文档：事后反查活状态会在热切/成员跨池时覆写错 base）。
pub(crate) use credentials::RotatedPool;
mod reload;

/// 幂等播种预算（boot 冷路径；单项失败仅 warn，不中断启动）。经 `OrgScope` upsert（行级隔离收口）。
async fn seed_budgets(store: &TenantStore, seeds: &[fflocore_config::BudgetSeed]) {
    use fflocore_tenancy::model::{BudgetScope, ResetWindow};
    for s in seeds {
        let Some(scope_level) = BudgetScope::from_db_str(&s.scope_level) else {
            tracing::warn!(scope_level = %s.scope_level, "未知预算层级，跳过");
            continue;
        };
        let window = ResetWindow::from_db(s.reset_window.as_deref());
        let org = OrgId(s.org_id.clone());
        if let Err(e) = store
            .scope(org)
            .upsert_budget(
                scope_level,
                &s.scope_id,
                s.amount,
                s.soft_threshold,
                s.hard_threshold,
                window,
            )
            .await
        {
            tracing::warn!(error = %e, org = %s.org_id, scope = %s.scope_id, "预算播种失败（跳过）");
        }
    }
}

/// 据告警出口播种项构建 [`Notifier`]：始终含 [`LogNotifier`]（审计）+ 各 enabled webhook。
/// 注入 `poster`（生产 = [`ReqwestPoster`]，测试 = mock）便于离线验证装配。
fn build_notifier(seeds: &[NotifierSeed], poster: Arc<dyn HttpPoster>) -> Arc<dyn Notifier> {
    let mut sinks: Vec<Arc<dyn Notifier>> = vec![Arc::new(LogNotifier)];
    for seed in seeds.iter().filter(|s| s.enabled) {
        let flavor = match seed.flavor {
            NotifierFlavor::Feishu => WebhookFlavor::Feishu,
            NotifierFlavor::Wecom => WebhookFlavor::Wecom,
            NotifierFlavor::Dingtalk => WebhookFlavor::Dingtalk,
        };
        // secret 在此装配边界 expose 一次（对齐 P2a.3 凭证出栈范式）；WebhookNotifier 不记日志、不派生 Debug。
        let secret = seed.secret.as_ref().map(|s| s.expose().to_string());
        sinks.push(Arc::new(WebhookNotifier::new(
            flavor,
            seed.url.clone(),
            secret,
            poster.clone(),
            RetryPolicy::default(),
        )));
    }
    Arc::new(CompositeNotifier::new(sinks))
}

/// 热重载错误（与 HTTP 状态码解耦，由 `admin` 层映射：未配置→409 / 重建失败→502）。
#[derive(Debug, thiserror::Error)]
pub enum ReloadError {
    #[error("网关未配置 FFLOCORE_TZ_CONFIG，无可热重载的配置源")]
    NotConfigured,
    #[error("以新配置重建内核失败（旧内核仍在服务）: {0}")]
    Build(#[from] KernelError),
}

/// `swap_model_library` 失败因（与 HTTP 状态码解耦，由 `admin` 层映射：未装配→409 / 重建失败→502）。
#[derive(Debug, thiserror::Error)]
pub enum ModelLibrarySwapError {
    #[error("网关未装模型库 resolver（内置种子损坏），无可热换的句柄")]
    NotConfigured,
    #[error("以内置 + overlay 重建模型库 resolver 失败: {0}")]
    Build(String),
}

/// [`AppState::resolve_credentials`] 的失败因（与 HTTP 状态码解耦，由 `ingress` 层映射）：
/// 后端真故障 → 503（fail-closed，可重试）；BYOK 强制下无自有凭证 → 403（须配自有凭证，不可重试为成功）。
#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    /// 凭证后端（Vault 等）真故障（区别"合法无凭证"）→ 入口 503 fail-closed（F0）。
    #[error("凭证后端故障: {0}")]
    Backend(#[from] SecretsError),
    /// BYOK 强制 + org 无自有凭证 → 入口 403（拒绝回落共享 key，数据驻留口径）。
    #[error("BYOK 强制：该组织未配置自有上游凭证")]
    ByokRequired,
}

#[cfg(test)]
mod tests;
