//! `policy` —— 「租户策略 → TensorZero 配置 / 动态凭证」映射层（L3↔L4 薄适配，P1.3）。
//!
//! 把 FFLO 的租户/路由策略翻译成 TensorZero 能吃的两样东西：
//!   1. [`RoutePolicy`] → `[models.<model>].routing` 的 provider **fallback 梯度**（L3 选主模型+候选，
//!      L4 在梯度内按可靠性迭代，二者正交）。
//!   2. [`TenantCredentials`] → 每请求的 `slot → secret` 动态凭证映射（slot 名对齐 provider 配置的
//!      `api_key_location = "dynamic::<slot>"`，最终落到 `KernelRequest.credentials`）。
//!
//! **决策（薄 + 分层）**：本层只产**中立映射结果**（[`SecretValue`] / 中立 map）；kernel 边界类型
//! `fflocore_kernel::ClientSecretString` 的包装留在 L0（gateway），避免 `fflocore-config` 反向依赖
//! kernel/TZ。声明式条件路由 / 预算 / RBAC / 真实 KMS 取 key 均为 P2，本卡只搭「策略 → 配置」翻译接缝。

use std::collections::{HashMap, HashSet};
use std::fmt;

use fflocore_types::{ModelName, OrgId, ProviderId};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// 预算播种项（P2b.2，config → boot 时经 `OrgScope` upsert 进 budget 表）。
/// `org_id` 必填（budget 表 `org_id NOT NULL` + 经 OrgScope 须先定 org）；金额/阈值用 `Decimal` 串（精确）。
#[derive(Debug, Clone, Deserialize)]
pub struct BudgetSeed {
    pub org_id: String,
    /// 'org' | 'team' | 'project' | 'virtual_key'。
    pub scope_level: String,
    pub scope_id: String,
    #[serde(with = "rust_decimal::serde::str")]
    pub amount: Decimal,
    #[serde(default, with = "rust_decimal::serde::str_option")]
    pub soft_threshold: Option<Decimal>,
    #[serde(default, with = "rust_decimal::serde::str_option")]
    pub hard_threshold: Option<Decimal>,
    #[serde(default)]
    pub reset_window: Option<String>,
}

/// 限流播种项（P2b.3，config → boot 时装进 RedisRateLimiter 的 vkey→limit map）。
/// `virtual_key_id` 必填；`rpm`/`tpm` 可选（缺省 = 该项不限）。
#[derive(Debug, Clone, Deserialize)]
pub struct RateLimitSeed {
    pub virtual_key_id: String,
    #[serde(default)]
    pub rpm: Option<u64>,
    #[serde(default)]
    pub tpm: Option<u64>,
}

/// 上游 provider 静态 RPM 播种项（ADR 0018 Layer C''，config → boot 装进上游限速闸的 provider→rpm map）。
///
/// `provider` = providers 配置里的 provider 键（`[models.X.providers.<key>]` 的 `<key>`，如 `nvidia`）；
/// `rpm` = 该 provider **每把上游 API key** 的每分钟请求上限，即供应商文档写明的刊例额度
/// （NVIDIA NIM 免费档 = 40）。轮换池里 N 把 key 各自独立计这 N 个 rpm 桶，不共用。
#[derive(Debug, Clone, Deserialize)]
pub struct UpstreamRateLimitSeed {
    pub provider: String,
    pub rpm: u64,
}

/// 留存档位播种项（P3b.2，config → boot 时建 [`fflocore_retention::RetentionTierPolicy`] 的 org→tier 覆盖）。
/// `tier` = `"off"` | `"metadata"` | `"full"`（boot 期 parse，非法档位串 fail-fast）。
#[derive(Debug, Clone, Deserialize)]
pub struct RetentionTierSeed {
    pub org_id: String,
    pub tier: String,
}

/// P5 挖掘 opt-in 播种项（P5.2a，config → boot 建 [`fflocore_retention::MiningOptInPolicy`]）。
/// 列入即该 org 显式 opt-in P5 数据挖掘导出（**与留存档位解耦**，ADR 0011 D4）。
#[derive(Debug, Clone, Deserialize)]
pub struct MiningOptInSeed {
    pub org_id: String,
}

/// L0 精确指纹缓存 opt-in 播种项（ADR 0019 D2，config → boot 建 L0 缓存 opt-in org 集）。
/// 列入即该 org 显式 opt-in 全 prompt 精确指纹 fast-path（默认关；与留存/路由档解耦）。
#[derive(Debug, Clone, Deserialize)]
pub struct ExactCacheSeed {
    pub org_id: String,
}

/// L1 provider 前缀缓存 opt-in 播种项（ADR 0019 D3，config → boot 建 L1 前缀缓存 opt-in org 集）。
/// 列入即该 org 显式 opt-in provider 原生前缀缓存编排（默认关；与 L0/留存/路由档解耦）：anthropic 路由
/// 注入 system-prompt-only `cache_control`、openai 路由设 `prompt_cache_key` 提命中率。
#[derive(Debug, Clone, Deserialize)]
pub struct PrefixCacheSeed {
    pub org_id: String,
}

/// per-org BYOK 覆盖模式（v2 三态：覆盖 fleet 级 `byok_enforce`）。
/// TOML 写 `"enforce"`/`"exempt"`（`serde(rename_all="lowercase")`，未知值解析失败 fail-fast）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ByokMode {
    /// 强制：该 org 无自有上游凭证 → 403（不回落共享 key），**不论** fleet 默认。
    Enforce,
    /// 豁免：该 org 始终允许回落共享/全局 key（不 403），**不论** fleet 默认。
    Exempt,
}

impl ByokMode {
    /// 稳定字符串值（落 TOML / 审计 / GET 响应用，与 serde rename 一致）。
    pub fn as_str(&self) -> &'static str {
        match self {
            ByokMode::Enforce => "enforce",
            ByokMode::Exempt => "exempt",
        }
    }

    /// 从字符串解析（admin PUT 入参用；非法值 → `Err`）。
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "enforce" => Ok(ByokMode::Enforce),
            "exempt" => Ok(ByokMode::Exempt),
            other => Err(format!("非法 BYOK 模式「{other}」（仅 enforce|exempt）")),
        }
    }
}

/// per-org BYOK 覆盖播种项（v2，config → boot 建 [`ByokOverridePolicy`]）。
/// 列入即该 org 用 `mode` 覆盖 fleet 级 `byok_enforce`；不列入 = 继承 fleet 默认。
#[derive(Debug, Clone, Deserialize)]
pub struct ByokOverrideSeed {
    pub org_id: String,
    pub mode: ByokMode,
}

/// per-org BYOK 覆盖策略（v2）：`org_id → ByokMode` 映射。**不在映射内 = 继承 fleet 默认**。
///
/// 三态覆盖 fleet 级 `byok_enforce` 单一开关——既能对付费企业 org **单独开强制**（fleet 关时也 403 无凭证者），
/// 又能对内部/测试 org **豁免**（fleet 开时仍回落共享 key）。承重读法 [`effective_enforce`](Self::effective_enforce)。
#[derive(Debug, Clone, Default)]
pub struct ByokOverridePolicy {
    overrides: HashMap<String, ByokMode>,
}

impl ByokOverridePolicy {
    /// 用覆盖播种项构造（同 org 多行 = 后者胜，由 HashMap 语义定）。
    pub fn new(seeds: impl IntoIterator<Item = ByokOverrideSeed>) -> Self {
        Self {
            overrides: seeds.into_iter().map(|s| (s.org_id, s.mode)).collect(),
        }
    }

    /// 该 org 的显式覆盖（无 = 继承 fleet 默认）。
    pub fn mode(&self, org: &str) -> Option<ByokMode> {
        self.overrides.get(org).copied()
    }

    /// 该 org 的**有效** BYOK 强制态：per-org 覆盖优先，否则继承 `fleet_default`。
    /// `Enforce → true`、`Exempt → false`、无覆盖 → `fleet_default`。
    pub fn effective_enforce(&self, org: &str, fleet_default: bool) -> bool {
        match self.overrides.get(org) {
            Some(ByokMode::Enforce) => true,
            Some(ByokMode::Exempt) => false,
            None => fleet_default,
        }
    }

    /// 派生新策略：`Some(mode)` 设/改该 org 覆盖、`None` 清除（回归继承 fleet）。
    /// 热切用——clone 不动原映射，幂等。
    pub fn with_org(&self, org: &str, mode: Option<ByokMode>) -> Self {
        let mut map = self.overrides.clone();
        match mode {
            Some(m) => {
                map.insert(org.to_string(), m);
            }
            None => {
                map.remove(org);
            }
        }
        Self { overrides: map }
    }

    /// 枚举全部覆盖（GET 内省用）。顺序不定（HashMap），调用方须自排序。
    pub fn iter(&self) -> impl Iterator<Item = (&str, ByokMode)> {
        self.overrides.iter().map(|(k, v)| (k.as_str(), *v))
    }
}

/// guardrail 策略播种项（P3④，config → boot 建 `GuardrailPolicy`）。
/// `org_id` 缺省 = 默认策略行；带 `org_id` = 该 org 覆盖。字符串档位 boot 期 parse（非法 fail-fast）。
#[derive(Debug, Clone, Deserialize)]
pub struct GuardrailPolicySeed {
    /// None / 缺省 = 默认策略；Some = per-org 覆盖。
    #[serde(default)]
    pub org_id: Option<String>,
    /// "off" | "redact" | "mask" | "hash" | "reversible"。
    #[serde(default = "default_pii_mode")]
    pub pii_mode: String,
    /// 启用的 PII 类别子集（④.1；缺省/空 = 全集）。值域 email|phone|bank_card|id_card_cn|ip|api_key，
    /// 非法串 boot 期 `build_guardrail_policy` fail-fast。
    #[serde(default)]
    pub pii_categories: Vec<String>,
    #[serde(default)]
    pub jailbreak: bool,
    #[serde(default)]
    pub output_moderation: bool,
    /// "redact_or_block" | "block" | "passthrough"。
    #[serde(default = "default_on_failure")]
    pub on_failure: String,
}

fn default_pii_mode() -> String {
    "off".to_string()
}
fn default_on_failure() -> String {
    "redact_or_block".to_string()
}

/// webhook 出口风味（P2b.6）。`#[serde(rename_all="lowercase")]` 让 TOML 写 `"feishu"` 等；
/// 未知值 → serde 解析失败 → `load_notifiers` fail-fast（绝不静默无出口）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NotifierFlavor {
    Feishu,
    Wecom,
    Dingtalk,
}

/// 告警出口播种项（P2b.6，config → boot 时建 WebhookNotifier）。
/// `secret` 用 [`SecretValue`]（Debug 脱敏）；飞书/钉钉签名用，企微留空。
/// **手动 `Debug` 脱敏 `url`**——webhook url 含主鉴权凭证（企微 `?key=` / 钉钉 `?access_token=` /
/// 飞书 hook token），与 `secret` 一致守「0 明文 key 入日志」红线（grok 复核 P3）。
#[derive(Clone, Deserialize)]
pub struct NotifierSeed {
    pub flavor: NotifierFlavor,
    pub url: String,
    #[serde(default)]
    pub secret: Option<SecretValue>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl fmt::Debug for NotifierSeed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NotifierSeed")
            .field("flavor", &self.flavor)
            .field("url", &"***(webhook url 含密钥，已脱敏)")
            .field("secret", &self.secret) // SecretValue 自身已脱敏
            .field("enabled", &self.enabled)
            .finish()
    }
}

fn default_true() -> bool {
    true
}

/// L3 路由策略（精简版）：为一个主模型选定 provider 候选梯度。
///
/// 映射到 TZ `[models.<model>].routing`（`Vec<provider key>`）。声明式按租户/标签选不同梯度本体是 P2，
/// 本卡只做「策略对象 → routing 数组」的纯翻译。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RoutePolicy {
    /// L3 选定的主模型（= TZ `[models.<model>]` 表名）。
    pub model: ModelName,
    /// 梯度首选 provider。
    pub primary: ProviderId,
    /// 候选 provider 梯度（按序回退；L4 在其内按可靠性迭代）。
    #[serde(default)]
    pub fallbacks: Vec<ProviderId>,
}

impl RoutePolicy {
    /// → TZ `routing` 梯度：主在前 + 候选依次，**去重保序**（同一 provider 不重复进梯度）。
    pub fn routing_gradient(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(1 + self.fallbacks.len());
        let mut seen = HashSet::new();
        for p in std::iter::once(&self.primary).chain(self.fallbacks.iter()) {
            if seen.insert(p.0.as_str()) {
                out.push(p.0.clone());
            }
        }
        out
    }
}

/// L3.1 条件路由策略播种项（P3③，config → boot 经 gateway `build_router` 建 `ConditionalRouter`）。
/// `org_id` 缺省 = 默认策略行；带 `org_id` = 该 org 覆盖。`mode` 缺省 = `"shadow"`（点了名但没写 mode
/// 走「观察优先」，绝不静默 live 改写）。`mode`/条件 `op`/`field` 串的合法性由 gateway fail-fast 校验。
#[derive(Debug, Clone, Deserialize)]
pub struct RoutingPolicySeed {
    /// None / 缺省 = 默认策略；Some = per-org 覆盖。
    #[serde(default)]
    pub org_id: Option<String>,
    /// "off" | "shadow" | "live"；缺省 "shadow"（观察优先）。非法串 gateway fail-fast。
    #[serde(default = "default_routing_mode")]
    pub mode: String,
    /// 有序条件规则（首命中即定）。
    #[serde(default)]
    pub conditional: Vec<ConditionalRuleSeed>,
    /// 可选语义降本档（L3.2）；缺省 None = 纯条件（boot 不需 embedder、零网络）。
    #[serde(default)]
    pub semantic: Option<SemanticPolicySeed>,
}

fn default_routing_mode() -> String {
    "shadow".to_string()
}

/// L3.2 语义降本档播种项（P3③）：类别集 + 最小余弦阈值。
/// `score_threshold` **必填**（无 serde 默认 → 缺失即解析失败，强制运维显式设 ROI 阈值）；范围 `0<t<=1`
/// 由 gateway `build_composite_router` 校验。boot 期把每类别 `utterances` embed → 质心。
#[derive(Debug, Clone, Deserialize)]
pub struct SemanticPolicySeed {
    pub categories: Vec<SemanticCategorySeed>,
    /// 最小余弦（低于 → 回落、不强路由）。gateway 校验 `0 < score_threshold <= 1`。
    pub score_threshold: f32,
}

/// 一个语义类别播种项：示例语句加载期 embed → 质心。
#[derive(Debug, Clone, Deserialize)]
pub struct SemanticCategorySeed {
    /// 命中标签（可观测；基数有界）。
    pub name: String,
    /// 示例语句（**非空**，gateway fail-fast）。
    pub utterances: Vec<String>,
    /// 匹配此类别 → 路由到此 model。
    pub target_model: String,
    /// "cheap" | "strong" | "unknown"；缺省 "unknown"。非法串 gateway fail-fast。
    #[serde(default = "default_cost_tier")]
    pub tier: String,
}

fn default_cost_tier() -> String {
    "unknown".to_string()
}

/// 一条条件路由规则播种项：`when` 谓词树命中 → 路由到 `target_model`。
#[derive(Debug, Clone, Deserialize)]
pub struct ConditionalRuleSeed {
    /// 可观测命中标签（缺省回退 `target_model`）。
    #[serde(default)]
    pub name: Option<String>,
    pub target_model: String,
    pub when: ConditionSeed,
}

/// 条件谓词树播种项（serde **内部 tag** `type`，递归）。`op`/`field` 留 String 由 gateway
/// `MatchOp::parse`/`TenantField::parse` fail-fast（仿 guardrail：seed 串化、runtime 强类型、gateway 解析）。
/// 未知 `type` → serde 解析失败（fail-fast）。
///
/// **`Serialize`**：控制面 `GET /admin/routing/{org}` 把 `when` 谓词树忠实回显给控制台（编辑器据此还原 +
/// 复杂树只读展示）；序列化形态与反序列化对称（同一 `type` 内部 tag + snake_case），故 JSON↔TOML 同构。
/// 树内无任何 secret（`op`/`field`/`value` 均非密），可安全外露。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ConditionSeed {
    /// `$and`：全部子条件为真。
    All { conditions: Vec<ConditionSeed> },
    /// `$or`：任一子条件为真。
    Any { conditions: Vec<ConditionSeed> },
    /// `$not`：子条件取反。
    Not { condition: Box<ConditionSeed> },
    /// 归因标签匹配。
    Tag {
        key: String,
        op: String,
        value: String,
    },
    /// 入口 model 名匹配。
    Model { op: String, value: String },
    /// 租户维精确匹配。
    Tenant { field: String, value: String },
}

/// 上游凭证密文（脱敏）：`Debug` 不打印明文，避免日志/审计意外泄密。
///
/// P1 骨架：进程内明文持有；真实 KMS 取 key + 内存零化（zeroize）留 P2。
/// `#[serde(transparent)]` 使其从裸串反序列化（配置文件注入）。
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct SecretValue(String);

impl SecretValue {
    /// 由明文构造。
    pub fn new(secret: impl Into<String>) -> Self {
        Self(secret.into())
    }

    /// 取明文——**仅**在出栈到上游边界（L0 包装成 `ClientSecretString`）时调用。
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // 永不打印明文。
        f.write_str("SecretValue(***)")
    }
}

/// 全局共享凭证的保留作用域名（网关持密模型）：写在凭证文件里就是一张普通 `[__global__]` 表，
/// 但解析时叠加到**所有** org 之下（租户专属同名 slot 覆盖之）。真实 org **不得**取此名（端点侧守门）。
pub const GLOBAL_CREDENTIAL_SCOPE: &str = "__global__";

/// 租户上游凭证映射骨架：`org → (slot → secret)`，外加保留的 [`GLOBAL_CREDENTIAL_SCOPE`] 全局层。
///
/// **不串租户的结构保证**：凭证按 [`OrgId`] 先行键控，[`resolve`](Self::resolve) 只读目标 org 自己的子表，
/// 物理上不可能取到他租户的 key；目标 org 缺失的 slot 直接跳过，**绝不回退到他人**。
///
/// **全局共享层**：[`resolve_effective`](Self::resolve_effective) 在租户专属之上叠加 `[__global__]`
/// 表的 slot（租户同名 slot 覆盖全局），实现「网关持有一把 key、全体租户公用」。普通 [`resolve`] /
/// [`resolve_all`] 不含全局层（保「只读自己」语义不变），全局合并只在 `resolve_effective` 这一处发生。
///
/// P1：从配置文件/env 注入（`#[serde(transparent)]` 直接吃 `org → {slot = secret}` 表）；
/// 真实 KMS 动态取 key 留 P2。slot 名须与 provider 配置的 `api_key_location = "dynamic::<slot>"` 一致。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(transparent)]
pub struct TenantCredentials {
    by_org: HashMap<OrgId, HashMap<String, SecretValue>>,
}

impl TenantCredentials {
    /// 空映射。
    pub fn new() -> Self {
        Self::default()
    }

    /// 注入一条租户凭证（配置/测试用）。
    pub fn insert(&mut self, org: OrgId, slot: impl Into<String>, secret: SecretValue) {
        self.by_org
            .entry(org)
            .or_default()
            .insert(slot.into(), secret);
    }

    /// 解析目标租户在所需 `slots` 上的凭证（**只取该 org 自己的 key**）。
    ///
    /// 返回填好的 `slot → secret`，供 L0 在边界包装成 `KernelRequest.credentials`。
    /// 该 org 未配置的 slot 不出现在结果里（不回退他人、不报错——缺失由上游凭证校验暴露）。
    pub fn resolve(&self, org: &OrgId, slots: &[String]) -> HashMap<String, SecretValue> {
        let Some(org_keys) = self.by_org.get(org) else {
            return HashMap::new();
        };
        slots
            .iter()
            .filter_map(|slot| org_keys.get(slot).map(|s| (slot.clone(), s.clone())))
            .collect()
    }

    /// 解析目标租户的**全部** slot 凭证（D1(b)：注入该 org 配置的所有 slot；
    /// 未用 slot 由 TZ 按 `dynamic::<slot>` 选取、其余忽略，故无需推理前知道选了哪个 provider）。
    ///
    /// 与 [`resolve`](Self::resolve) 同纪律：只读目标 org 自己的子表，未知 org → 空，**绝不回退他人**。
    /// **不含**全局层（要全局叠加用 [`resolve_effective`](Self::resolve_effective)）。
    pub fn resolve_all(&self, org: &OrgId) -> HashMap<String, SecretValue> {
        self.by_org.get(org).cloned().unwrap_or_default()
    }

    /// 解析「全局 ⊕ 租户专属」有效凭证：先取 `[__global__]` 全局层，再用该 org 自己的 slot **覆盖**
    /// 同名项。这是注入 `KernelRequest.credentials` 的实际入口（[`FileBackend::resolve_all`] 用之），
    /// 实现「网关持一把 key、全体租户公用、租户可 BYOK 覆盖」。全局层对所有 org 一致，故仍不串租户
    /// （租户只可能拿到 全局 或 自己的，永不拿他租户专属 key）。
    pub fn resolve_effective(&self, org: &OrgId) -> HashMap<String, SecretValue> {
        let mut out = self
            .by_org
            .get(&OrgId(GLOBAL_CREDENTIAL_SCOPE.to_string()))
            .cloned()
            .unwrap_or_default();
        if let Some(org_keys) = self.by_org.get(org) {
            for (slot, secret) in org_keys {
                out.insert(slot.clone(), secret.clone());
            }
        }
        out
    }

    /// 设置一条**全局共享**凭证（写进保留的 `[__global__]` 作用域）。已存在同 slot 则覆盖。
    pub fn set_global(&mut self, slot: impl Into<String>, secret: SecretValue) {
        self.by_org
            .entry(OrgId(GLOBAL_CREDENTIAL_SCOPE.to_string()))
            .or_default()
            .insert(slot.into(), secret);
    }

    /// 移除一条全局凭证；返回是否确有删除（用于端点区分 200/404）。
    pub fn remove_global(&mut self, slot: &str) -> bool {
        self.by_org
            .get_mut(&OrgId(GLOBAL_CREDENTIAL_SCOPE.to_string()))
            .is_some_and(|m| m.remove(slot).is_some())
    }

    /// 移除某 org 的整张凭证表（含其全部 slot）；返回是否确有该 org。删组织时清其上游 key 用。
    /// 不触全局共享层 `[__global__]`（调用方另行守门，不应传入保留作用域）。
    pub fn remove_org(&mut self, org: &OrgId) -> bool {
        self.by_org.remove(org).is_some()
    }

    /// 移除某 org **一条**专属凭证 slot；返回是否确有删除（端点据此 200/404）。删后该 org 子表空了则
    /// 顺手清掉整个 org 条目（避免落盘留下空 `[org]` 表）。不触全局共享层 `[__global__]`（调用方守门）。
    pub fn remove_org_slot(&mut self, org: &OrgId, slot: &str) -> bool {
        let Some(m) = self.by_org.get_mut(org) else {
            return false;
        };
        let removed = m.remove(slot).is_some();
        if removed && m.is_empty() {
            self.by_org.remove(org);
        }
        removed
    }

    /// 列某 org **自有** slot 名（**只名不值**，0 明文红线；排除全局共享层 `[__global__]`）。已排序，便于
    /// 稳定展示。per-org 凭证管理端点回显用——与 [`global_slots`](Self::global_slots) 对偶。
    pub fn org_slots(&self, org: &OrgId) -> Vec<String> {
        let mut v: Vec<String> = self
            .by_org
            .get(org)
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        v.sort();
        v
    }

    /// 列全局已配 slot 名（**只名不值**，供管理端点回显——0 明文红线）。已排序，便于稳定展示。
    pub fn global_slots(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .by_org
            .get(&OrgId(GLOBAL_CREDENTIAL_SCOPE.to_string()))
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        v.sort();
        v
    }

    /// 序列化回凭证文件的 TOML 文本（`[org]` 表下 `slot = "明文"`）。**唯一**把密钥落成明文之处——
    /// 即「文件后端密钥静态留存」本身；手工构 `toml::Value` 避免给 [`SecretValue`] 派生 `Serialize`
    /// （防别处误把密钥序列化进 API 响应）。
    pub fn to_toml_string(&self) -> Result<String, toml::ser::Error> {
        let mut root = toml::value::Table::new();
        for (org, slots) in &self.by_org {
            let mut tbl = toml::value::Table::new();
            for (slot, secret) in slots {
                tbl.insert(
                    slot.clone(),
                    toml::Value::String(secret.expose().to_string()),
                );
            }
            root.insert(org.as_str().to_string(), toml::Value::Table(tbl));
        }
        toml::to_string_pretty(&toml::Value::Table(root))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pid(s: &str) -> ProviderId {
        ProviderId(s.to_string())
    }

    #[test]
    fn routing_gradient_is_primary_first_dedup_ordered() {
        let policy = RoutePolicy {
            model: ModelName("qwen-max".to_string()),
            primary: pid("good"),
            // 含与 primary 重复的 "good"：应去重保序。
            fallbacks: vec![pid("bad"), pid("good"), pid("cold")],
        };
        assert_eq!(
            policy.routing_gradient(),
            vec!["good".to_string(), "bad".to_string(), "cold".to_string()],
            "梯度应主在前、去重、保序"
        );
    }

    #[test]
    fn resolve_never_crosses_tenants() {
        let acme = OrgId("acme".to_string());
        let globex = OrgId("globex".to_string());
        let slot = "openai_api_key".to_string();

        let mut store = TenantCredentials::new();
        store.insert(acme.clone(), slot.clone(), SecretValue::new("sk-acme"));
        store.insert(globex.clone(), slot.clone(), SecretValue::new("sk-globex"));

        let acme_creds = store.resolve(&acme, std::slice::from_ref(&slot));
        let globex_creds = store.resolve(&globex, std::slice::from_ref(&slot));

        // 同一 slot，各租户拿到各自的 key——互不串。
        assert_eq!(acme_creds.get(&slot).unwrap().expose(), "sk-acme");
        assert_eq!(globex_creds.get(&slot).unwrap().expose(), "sk-globex");
        assert_ne!(
            acme_creds.get(&slot),
            globex_creds.get(&slot),
            "两租户同一 slot 的密钥必须不同"
        );

        // 未知租户 → 空（绝不回退到他人的 key）。
        let ghost = OrgId("ghost".to_string());
        assert!(
            store
                .resolve(&ghost, std::slice::from_ref(&slot))
                .is_empty(),
            "未配置的租户解析应为空，不得回退他人密钥"
        );

        // 该租户缺失的 slot → 该 slot 不出现（不回退）。
        let missing = "anthropic_api_key".to_string();
        let partial = store.resolve(&acme, &[slot.clone(), missing.clone()]);
        assert!(partial.contains_key(&slot));
        assert!(
            !partial.contains_key(&missing),
            "该租户未配置的 slot 不应出现在结果里"
        );
    }

    #[test]
    fn resolve_all_returns_only_that_orgs_slots() {
        let acme = OrgId("acme".to_string());
        let globex = OrgId("globex".to_string());

        let mut store = TenantCredentials::new();
        store.insert(acme.clone(), "slot_x", SecretValue::new("sk-acme-x"));
        store.insert(acme.clone(), "slot_y", SecretValue::new("sk-acme-y"));
        store.insert(globex.clone(), "slot_x", SecretValue::new("sk-globex-x"));

        // acme 的全部 slot（D1(b)：不需预先知道选了哪个 provider）。
        let acme_all = store.resolve_all(&acme);
        assert_eq!(acme_all.len(), 2, "应返回 acme 配置的全部 slot");
        assert_eq!(acme_all["slot_x"].expose(), "sk-acme-x");
        assert_eq!(acme_all["slot_y"].expose(), "sk-acme-y");

        // 同名 slot_x：globex 拿自己的值——值级不串租户（F1.4）。
        let globex_all = store.resolve_all(&globex);
        assert_eq!(globex_all["slot_x"].expose(), "sk-globex-x");
        assert_ne!(
            acme_all["slot_x"], globex_all["slot_x"],
            "同名 slot 各租户值必须不同"
        );

        // 未知 org → 空（绝不回退他人）。
        assert!(
            store.resolve_all(&OrgId("ghost".to_string())).is_empty(),
            "未配置的租户 resolve_all 应为空"
        );
    }

    #[test]
    fn secret_value_debug_is_redacted() {
        let dbg = format!("{:?}", SecretValue::new("sk-super-secret"));
        assert!(!dbg.contains("sk-super-secret"), "Debug 不得泄露明文");
        assert!(dbg.contains("***"), "Debug 应脱敏为 ***");
    }

    #[test]
    fn global_credential_shared_across_all_orgs() {
        let mut store = TenantCredentials::new();
        store.set_global("deepseek_api_key", SecretValue::new("sk-gw-deepseek"));

        // 任意 org（含从未单独配过的）都经 resolve_effective 拿到全局 key。
        for org in ["acme", "globex", "brand-new-org"] {
            let eff = store.resolve_effective(&OrgId(org.to_string()));
            assert_eq!(
                eff["deepseek_api_key"].expose(),
                "sk-gw-deepseek",
                "{org} 应共用全局 key"
            );
        }
        // 但 resolve_all（只读自己）仍不含全局层——保「只读自己」语义。
        assert!(
            store.resolve_all(&OrgId("acme".to_string())).is_empty(),
            "resolve_all 不应混入全局层"
        );
    }

    #[test]
    fn tenant_specific_overrides_global() {
        let mut store = TenantCredentials::new();
        store.set_global("openai_api_key", SecretValue::new("sk-gw-shared"));
        store.insert(
            OrgId("acme".to_string()),
            "openai_api_key",
            SecretValue::new("sk-acme-byok"),
        );

        // acme 有自己的 → 覆盖全局；globex 没有 → 用全局。
        let acme = store.resolve_effective(&OrgId("acme".to_string()));
        assert_eq!(
            acme["openai_api_key"].expose(),
            "sk-acme-byok",
            "租户专属覆盖全局"
        );
        let globex = store.resolve_effective(&OrgId("globex".to_string()));
        assert_eq!(
            globex["openai_api_key"].expose(),
            "sk-gw-shared",
            "无专属则用全局"
        );
    }

    #[test]
    fn global_slots_lists_names_only_and_remove_works() {
        let mut store = TenantCredentials::new();
        store.set_global("deepseek_api_key", SecretValue::new("sk-a"));
        store.set_global("openai_api_key", SecretValue::new("sk-b"));
        assert_eq!(
            store.global_slots(),
            vec!["deepseek_api_key".to_string(), "openai_api_key".to_string()],
            "应排序列全局 slot 名"
        );
        assert!(
            store.remove_global("deepseek_api_key"),
            "删存在的 slot 返 true"
        );
        assert!(!store.remove_global("deepseek_api_key"), "再删返 false");
        assert_eq!(store.global_slots(), vec!["openai_api_key".to_string()]);
    }

    #[test]
    fn to_toml_string_roundtrips_and_uses_global_table() {
        let mut store = TenantCredentials::new();
        store.set_global("deepseek_api_key", SecretValue::new("sk-gw"));
        store.insert(
            OrgId("acme".to_string()),
            "openai_api_key",
            SecretValue::new("sk-acme"),
        );
        let text = store.to_toml_string().expect("应能序列化");
        assert!(
            text.contains(GLOBAL_CREDENTIAL_SCOPE),
            "全局层落 [__global__] 表"
        );
        // 回读应等价（全局共享 + 租户专属覆盖语义保持）。
        let back: TenantCredentials = toml::from_str(&text).expect("回读");
        assert_eq!(
            back.resolve_effective(&OrgId("acme".to_string()))["openai_api_key"].expose(),
            "sk-acme"
        );
        assert_eq!(
            back.resolve_effective(&OrgId("other".to_string()))["deepseek_api_key"].expose(),
            "sk-gw"
        );
    }

    #[test]
    fn tenant_credentials_load_from_config_file() {
        // 「配置文件注入」路径：org → {slot = secret} 表。
        let cfg = r#"
[acme]
openai_api_key = "sk-acme-openai"
anthropic_api_key = "sk-acme-anthropic"

[globex]
openai_api_key = "sk-globex-openai"
"#;
        let store: TenantCredentials = toml::from_str(cfg).expect("应能从 TOML 注入租户凭证");

        let acme = OrgId("acme".to_string());
        let resolved = store.resolve(
            &acme,
            &[
                "openai_api_key".to_string(),
                "anthropic_api_key".to_string(),
            ],
        );
        assert_eq!(resolved.len(), 2, "acme 应解析出两条凭证");
        assert_eq!(resolved["openai_api_key"].expose(), "sk-acme-openai");
        assert_eq!(resolved["anthropic_api_key"].expose(), "sk-acme-anthropic");

        // globex 没有 anthropic key：不串到 acme 的。
        let globex = OrgId("globex".to_string());
        let g = store.resolve(&globex, &["anthropic_api_key".to_string()]);
        assert!(
            g.is_empty(),
            "globex 未配置 anthropic_api_key，不得借到 acme 的"
        );
    }

    #[test]
    fn route_policy_loads_from_config_file() {
        let cfg = r#"
model = "qwen-max"
primary = "qwen"
fallbacks = ["qwen-backup", "openai"]
"#;
        let policy: RoutePolicy = toml::from_str(cfg).expect("应能从 TOML 注入路由策略");
        assert_eq!(policy.model, ModelName("qwen-max".to_string()));
        assert_eq!(
            policy.routing_gradient(),
            vec![
                "qwen".to_string(),
                "qwen-backup".to_string(),
                "openai".to_string()
            ]
        );
    }

    #[test]
    fn notifier_seed_roundtrips_from_toml() {
        let cfg = r#"
            flavor = "feishu"
            url = "https://open.feishu.cn/hook/x"
            secret = "s3cr3t"
        "#;
        let seed: NotifierSeed = toml::from_str(cfg).expect("应能解析 NotifierSeed");
        assert_eq!(seed.flavor, NotifierFlavor::Feishu);
        assert_eq!(seed.url, "https://open.feishu.cn/hook/x");
        assert_eq!(seed.secret.as_ref().unwrap().expose(), "s3cr3t");
        assert!(seed.enabled, "enabled 缺省 true");
    }

    #[test]
    fn notifier_seed_rejects_unknown_flavor() {
        let cfg = r#"flavor = "slack"
            url = "https://x""#;
        assert!(
            toml::from_str::<NotifierSeed>(cfg).is_err(),
            "未知 flavor 应解析失败（fail-fast）"
        );
    }

    #[test]
    fn rate_limit_seed_roundtrips_from_toml() {
        let cfg = r#"
            virtual_key_id = "vk_acme"
            rpm = 60
            tpm = 100000
        "#;
        let seed: RateLimitSeed = toml::from_str(cfg).expect("应能解析 RateLimitSeed");
        assert_eq!(seed.virtual_key_id, "vk_acme");
        assert_eq!(seed.rpm, Some(60));
        assert_eq!(seed.tpm, Some(100_000));

        // 两者皆可选，缺省 None
        let seed2: RateLimitSeed = toml::from_str("virtual_key_id = \"vk_x\"").unwrap();
        assert_eq!(seed2.rpm, None);
        assert_eq!(seed2.tpm, None);
    }

    /// grok 复核 P3：`NotifierSeed` 的 `Debug` 不得泄露 webhook url 里的凭证（企微 key / 钉钉 token / 飞书 hook）。
    #[test]
    fn notifier_seed_debug_redacts_url_and_secret() {
        let seed = NotifierSeed {
            flavor: NotifierFlavor::Wecom,
            url: "https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=SUPERSECRETKEY".into(),
            secret: Some(SecretValue::new("s3cr3t")),
            enabled: true,
        };
        let dbg = format!("{seed:?}");
        assert!(
            !dbg.contains("SUPERSECRETKEY"),
            "Debug 不得泄露 webhook url 密钥: {dbg}"
        );
        assert!(!dbg.contains("s3cr3t"), "secret 已 SecretValue 脱敏: {dbg}");
        assert!(dbg.contains("Wecom"), "flavor 仍可见便于排错: {dbg}");
    }

    #[test]
    fn routing_policy_seed_roundtrips_with_nested_conditions() {
        let cfg = r#"
            org_id = "acme"
            mode = "live"

            [[conditional]]
            name = "legal-to-strong"
            target_model = "gpt-4o"
            when = { type = "all", conditions = [ { type = "tag", key = "role", op = "eq", value = "legal" }, { type = "model", op = "prefix", value = "gpt-3" } ] }

            [[conditional]]
            target_model = "qwen-onprem"
            when = { type = "tenant", field = "org", value = "acme" }
        "#;
        let seed: RoutingPolicySeed = toml::from_str(cfg).expect("解析 RoutingPolicySeed");
        assert_eq!(seed.org_id.as_deref(), Some("acme"));
        assert_eq!(seed.mode, "live");
        assert_eq!(seed.conditional.len(), 2);
        assert_eq!(seed.conditional[0].name.as_deref(), Some("legal-to-strong"));
        assert_eq!(seed.conditional[0].target_model, "gpt-4o");
        // 嵌套 $and。
        match &seed.conditional[0].when {
            ConditionSeed::All { conditions } => assert_eq!(conditions.len(), 2),
            other => panic!("应解析为 All，得 {other:?}"),
        }
        // 第二条无 name（缺省 None）+ tenant 叶子。
        assert!(seed.conditional[1].name.is_none());
        match &seed.conditional[1].when {
            ConditionSeed::Tenant { field, value } => {
                assert_eq!(field, "org");
                assert_eq!(value, "acme");
            }
            other => panic!("应解析为 Tenant，得 {other:?}"),
        }
    }

    #[test]
    fn routing_policy_seed_mode_defaults_to_shadow() {
        // 点了名但没写 mode → "shadow"（观察优先，D-mode-default②）。
        let seed: RoutingPolicySeed =
            toml::from_str("org_id = \"acme\"").expect("解析最小 RoutingPolicySeed");
        assert_eq!(seed.mode, "shadow");
        assert!(seed.conditional.is_empty());
        assert_eq!(seed.org_id.as_deref(), Some("acme"));

        // 完全空（默认策略行）→ org_id None、mode shadow、无语义档（向后兼容 L3.1 纯条件）。
        let dflt: RoutingPolicySeed = toml::from_str("").expect("空 = 默认策略行");
        assert!(dflt.org_id.is_none());
        assert_eq!(dflt.mode, "shadow");
        assert!(dflt.semantic.is_none());
    }

    #[test]
    fn routing_policy_seed_semantic_block() {
        // L3.2：语义档解析 + tier 缺省 unknown。
        let cfg = r#"
            org_id = "acme"
            mode = "shadow"

            [semantic]
            score_threshold = 0.78

            [[semantic.categories]]
            name = "simple-qa"
            utterances = ["what time is it", "how are you"]
            target_model = "gpt-4o-mini"
            tier = "cheap"

            [[semantic.categories]]
            name = "deep-reasoning"
            utterances = ["prove this theorem"]
            target_model = "o1"
        "#;
        let seed: RoutingPolicySeed =
            toml::from_str(cfg).expect("解析含 semantic 的 RoutingPolicySeed");
        let sem = seed.semantic.expect("semantic 档应 Some");
        assert!((sem.score_threshold - 0.78).abs() < 1e-6);
        assert_eq!(sem.categories.len(), 2);
        assert_eq!(sem.categories[0].name, "simple-qa");
        assert_eq!(sem.categories[0].utterances.len(), 2);
        assert_eq!(sem.categories[0].tier, "cheap");
        // tier 缺省 → "unknown"。
        assert_eq!(sem.categories[1].tier, "unknown");
        assert_eq!(sem.categories[1].target_model, "o1");
    }

    #[test]
    fn semantic_policy_seed_requires_threshold() {
        // score_threshold 必填（D-threshold-validate）：缺失 → 解析失败 fail-fast。
        let cfg = r#"
            [semantic]
            [[semantic.categories]]
            name = "x"
            utterances = ["a"]
            target_model = "m"
        "#;
        assert!(
            toml::from_str::<RoutingPolicySeed>(cfg).is_err(),
            "缺 score_threshold 应解析失败（强制显式设阈值）"
        );
    }

    #[test]
    fn condition_seed_not_and_unknown_type() {
        let not_cfg = r#"type = "not"
            condition = { type = "tag", key = "data_class", op = "eq", value = "confidential" }"#;
        let c: ConditionSeed = toml::from_str(not_cfg).expect("解析 Not");
        match c {
            ConditionSeed::Not { condition } => {
                matches!(*condition, ConditionSeed::Tag { .. });
            }
            other => panic!("应解析为 Not，得 {other:?}"),
        }

        // 未知 type → fail-fast。
        assert!(
            toml::from_str::<ConditionSeed>(r#"type = "xor""#).is_err(),
            "未知 condition type 应解析失败（fail-fast）"
        );
    }

    #[test]
    fn guardrail_policy_seed_roundtrips() {
        let cfg = r#"
            org_id = "acme"
            pii_mode = "redact"
            jailbreak = true
        "#;
        let seed: GuardrailPolicySeed = toml::from_str(cfg).expect("解析 GuardrailPolicySeed");
        assert_eq!(seed.org_id.as_deref(), Some("acme"));
        assert_eq!(seed.pii_mode, "redact");
        assert!(seed.jailbreak);
        assert!(!seed.output_moderation); // 缺省 false
        assert_eq!(seed.on_failure, "redact_or_block"); // 缺省
    }
}
