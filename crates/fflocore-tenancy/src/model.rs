//! 租户领域结构（中立、零-TZ）—— 同时跨 `sqlx` 行解码 + serde（admin API / 配置）两道边界。
//!
//! id 列在库内是 TEXT，行解码经 `#[sqlx(try_from = "String")]` 收敛回 fflocore-types 的 newtype
//! （`OrgId` 等的 `From<String>` 免费提供 `TryFrom<String>`），故 fflocore-types 保持零 sqlx 依赖。

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sqlx::FromRow;

use fflocore_types::{OrgId, ProjectId, TeamId, VirtualKeyId};

/// 企业租户根 = 隔离边界（§5.1）。`id` 即 [`OrgId`] slug。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, FromRow)]
pub struct Organization {
    #[sqlx(try_from = "String")]
    pub id: OrgId,
    pub name: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// 部门（§5.1 中间执行点）。`org_id` 冗余下沉 → 行级隔离收口免 join。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, FromRow)]
pub struct Team {
    #[sqlx(try_from = "String")]
    pub id: TeamId,
    #[sqlx(try_from = "String")]
    pub org_id: OrgId,
    pub name: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// 岗位。`org_id` 继续冗余下沉（隔离收口不变量：每张治理表都直接携带 org_id）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, FromRow)]
pub struct Project {
    #[sqlx(try_from = "String")]
    pub id: ProjectId,
    #[sqlx(try_from = "String")]
    pub team_id: TeamId,
    #[sqlx(try_from = "String")]
    pub org_id: OrgId,
    pub name: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// VirtualKey（治理枢纽 §5.2）：鉴权 + 成本归因 + 限流三合一。
///
/// **绝不持有真实 provider key** —— 仅存 `key_hash`；真实上游凭证在 KMS，运行时 L4 `dynamic::`
/// 按租户注入（§5.3）。`allowed_models` 为模型白名单（空集语义由 P2a.2 鉴权定）。
///
/// **不派生 `Serialize`**（审计 F-208）：`key_hash` 是库内鉴权查找键，出参一律走独立 DTO、
/// **绝不回显** hash —— 与本文件的 [`OrgAdminCredential`] 同一条纪律。此处派生 `Serialize` 等于给
/// 「把整行原样塞进响应」留了一条捷径，删掉它让编译器替我们把关。
#[derive(Clone, PartialEq, Deserialize, FromRow)]
pub struct VirtualKey {
    #[sqlx(try_from = "String")]
    pub id: VirtualKeyId,
    #[sqlx(try_from = "String")]
    pub org_id: OrgId,
    #[sqlx(try_from = "String")]
    pub team_id: TeamId,
    #[sqlx(try_from = "String")]
    pub project_id: ProjectId,
    pub key_hash: String,
    pub allowed_models: Vec<String>,
    /// 人类可读名称/备注（如使用人「张三」/用途）；纯展示元数据，不参与鉴权/归因/计费。空串 = 未命名。
    #[sqlx(default)]
    pub label: String,
    pub disabled: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// **手写脱敏 Debug**（审计 F-208）：本结构**刻意不派生** `Debug` —— 派生实现会把 `key_hash` 打进任何
/// 一句 `{:?}`。hash 不是可直接冒用的凭据（鉴权收明文、比对的是它的摘要），但它**是库内唯一的鉴权
/// 查找键**，泄漏它等于把「离线猜 key」的靶子交出去，也与本文件的出参纪律（绝不回显 hash）自相矛盾。
impl std::fmt::Debug for VirtualKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VirtualKey")
            .field("id", &self.id)
            .field("org_id", &self.org_id)
            .field("team_id", &self.team_id)
            .field("project_id", &self.project_id)
            .field("key_hash", &"***")
            .field("allowed_models", &self.allowed_models)
            .field("label", &self.label)
            .field("disabled", &self.disabled)
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

/// 租户级**管理凭证**（RBAC Step 2a，ADR 0015 D3）：绑 `(org_id, 功能角色)` 的客户公司管理账户。
///
/// 与 [`VirtualKey`] 同构（仅存 `key_hash`、绝不持明文），但**独立成表**——不掺推理 vkey 的
/// team/project/allowed_models 语义。`role` 仅租户侧功能角色（auditor/finance/operator；租户无 superadmin
/// /平台强权，库层 CHECK 兜底）。`label` 是人类可读标签，进审计 actor（`tenant:<org>:<role>:<label>`，D5）。
///
/// **不派生 `Serialize`**：含 `key_hash`，gateway 出参走独立 DTO（绝不回显 hash），同 vkey 出参纪律。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct OrgAdminCredential {
    pub id: String,
    #[sqlx(try_from = "String")]
    pub org_id: OrgId,
    pub role: String,
    pub label: String,
    pub key_hash: String,
    pub disabled: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// RBAC Step 2c→Step 3（ADR 0015 D6）：**break-glass 内容读取请求**——平台运营要读某租户留存内容须该租户
/// Owner 同意。一行 = 一个审批生命周期（pending→approved/denied，approved 有 `expires_at` 限时窗口，到期或
/// 被吊销后失效）。**Owner 审批时铸一把短命 key**（`key_hash`/`key_plaintext`，migration 0015）：平台持该 key
/// 作内容读凭证（中间件按 key_hash 命中 + approved + 未过期 + 绑 org 校验），窗口过期/拒绝/吊销即失效。
///
/// **不派生 `Serialize` / `Debug`**（审计 F-208）：本行同时带 `key_hash` 与 `key_plaintext` —— 后者是一把
/// **可直接冒用的内容读凭据**（比 vkey 的 hash 更敏感）。派生实现会把两者原样打进 `{:?}`；`Serialize` 则给
/// 「把整行塞进响应」留了捷径 —— 出参该走的是按查看者身份裁剪过的视图（gateway 的 `BreakGlassView`）。
#[derive(Clone, PartialEq, Deserialize, FromRow)]
pub struct BreakGlassRequest {
    pub id: String,
    #[sqlx(try_from = "String")]
    pub org_id: OrgId,
    /// 平台为何要读（排障工单号/事由）：进审计、供 Owner 审批时判断。
    pub reason: String,
    /// 平台请求者 actor（如 `ops-admin:operator`）。
    pub requested_by: String,
    /// 生命周期：pending / approved / denied / revoked / expired（库层 CHECK 兜底）。
    pub status: String,
    /// 审批/拒绝/吊销的租户 Owner actor（`tenant:<org>:owner:<label>`）；pending 时为 `None`。
    pub approved_by: Option<String>,
    /// 审批后窗口时长（秒）：请求时给定、approve 时据此算 `expires_at`。
    pub ttl_seconds: i32,
    pub requested_at: DateTime<Utc>,
    /// approve/deny/revoke 时刻；pending 时为 `None`。
    pub decided_at: Option<DateTime<Utc>>,
    /// 窗口到期时刻 = `decided_at + ttl_seconds`（仅 approved 行有值）。
    pub expires_at: Option<DateTime<Utc>>,
    /// 颁发 key 的 sha256 hex（migration 0015）：仅 approved 行有值，供中间件 O(1) 命中校验。**不外泄到出参视图**。
    pub key_hash: Option<String>,
    /// 颁发 key 明文（migration 0015）：仅供**原请求者**窗口期内取回；过期/拒绝/吊销置 `None`。出参视图按
    /// 查看者身份决定是否回显（仅原请求者 + active）。
    pub key_plaintext: Option<String>,
}

/// 手写脱敏 Debug（审计 F-208）：`key_hash` / `key_plaintext` 只透出**有无**，其余字段照常 ——
/// 审批生命周期（status / expires_at / approved_by）恰恰是排障时要看的，不能一起抹掉。
impl std::fmt::Debug for BreakGlassRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        /// 只透出「有没有」。
        fn presence(v: &Option<String>) -> &'static str {
            if v.is_some() { "***" } else { "<none>" }
        }
        f.debug_struct("BreakGlassRequest")
            .field("id", &self.id)
            .field("org_id", &self.org_id)
            .field("reason", &self.reason)
            .field("requested_by", &self.requested_by)
            .field("status", &self.status)
            .field("approved_by", &self.approved_by)
            .field("ttl_seconds", &self.ttl_seconds)
            .field("requested_at", &self.requested_at)
            .field("decided_at", &self.decided_at)
            .field("expires_at", &self.expires_at)
            .field("key_hash", &presence(&self.key_hash))
            .field("key_plaintext", &presence(&self.key_plaintext))
            .finish()
    }
}

/// P2b.1 推理用量/成本记录（append-only）。四维归因的事实行：账号=`org_id`、
/// 应用=`project_id`、`model`、`provider`（`None`=TZ 未暴露，D1 fallback）。
/// `cost`/`currency`/`price_provenance` 在未配价时为 `None`（D4：不超收、不兜底）。
/// `created_at` 由**写侧显式给定**（不再走 DB 默认 `now()`）——见该字段注释：峰谷时段定价要求
/// 「给本行定价的时刻」与「本行记录的时刻」是同一个，否则对账在窗口边界假报漂移。
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct InferenceUsage {
    pub inference_id: String,
    pub org_id: String,
    pub team_id: String,
    pub project_id: String,
    pub virtual_key_id: String,
    pub model: String,
    pub provider: Option<String>,
    /// 别名计费可追溯（migration 0017）：`model` 是「虚拟别名」时其落账时刻固化的上游真实模型名
    /// （如 `claude-sonnet-5` 行记 `deepseek-v4-flash`）。`None` = 别名即真名（真实模型直连）或迁移前历史行。
    /// **并列审计维度，不改 `model`/`provider` 归因**（账本仍记入口别名，展示/统计口径不变）；供对账用「历史当时
    /// 映射」而非「当前活配置」复算、供财务/审计按真实后端拆分。
    pub upstream_model: Option<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub reasoning_tokens: i64,
    pub cached_tokens: i64,
    pub cache_write_tokens: i64,
    /// 生成类**按秒**计费量纲（ADR 0017 D4）：`None` = token 行（chat/图像）；`Some(秒)` = 视频按秒行
    /// （`cost = billed_seconds × output_per_second`）。供对账据量纲重算（否则视频行 token 重算恒 NULL 误报漂移）。
    pub billed_seconds: Option<i64>,
    /// 生成类**按字符**计费量纲（ADR 0017 D4，对偶 [`billed_seconds`](Self::billed_seconds)）：`None` = 非按字符行；
    /// `Some(字符数)` = 文生音 TTS 行（`cost = billed_characters × output_per_character`）。供对账据量纲重算。
    pub billed_characters: Option<i64>,
    pub cost: Option<f64>,
    pub currency: Option<String>,
    pub price_provenance: Option<String>,
    /// **请求时刻**（写侧显式给定，非库侧 `DEFAULT now()`）：即计量侧给本行定价时判峰谷时段档所用的墙钟。
    /// 显式落库使对账重算能取回同一时刻逐位复现（见 `fflocore_metering::UsageEvent::occurred_at`）；
    /// 语义为「请求受理时刻」而非「入库时刻」——异步落库的排队延迟不再计入。
    pub created_at: DateTime<Utc>,
}

/// ADR 0017 切片 2 生成类异步 job（视频）行（`generation_job` 表）。job 行 = 规格真源；
/// `upstream_ref`（上游 task id）内部映射、绝不外泄客户端。`status` 存中立串
/// （`pending|running|succeeded|failed|expired`，由 gateway 经 `fflocore_genmedia::JobStatus` 解析——
/// tenancy 不依赖 genmedia）。`artifact_s3_key`/`output_tokens`/`error_detail` 仅终态有意义。
/// 行级隔离仍单一收口 [`OrgScope`](crate::store::OrgScope)（`org_id` 不入读结构，调用恒经作用域绑定）。
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct GenerationJob {
    pub job_id: String,
    pub team_id: String,
    pub project_id: String,
    pub virtual_key_id: String,
    pub model: String,
    pub upstream_ref: String,
    pub status: String,
    pub artifact_s3_key: Option<String>,
    pub output_tokens: i64,
    /// 请求的视频时长（秒，ADR 0017 D4 按秒计费量纲）。submit 时从请求落入；`None` = 客户端未指定
    /// （上游用默认时长，无从计费 → 成功计量时 cost NULL，不臆测）。成功计量按此值 × 每秒价折成本。
    pub duration_seconds: Option<i32>,
    /// **submit 时**固化的计费/路由 family（`seedance`|`veo`，ADR 0017 / L2b review P1 彻底解）。poll 据此
    /// （而非 poll 时实时白名单）选 provider + 凭证 slot + 计费口径，使在途 job 对跨 family 热改免疫。
    /// `None` = 本字段迁移（0013）前落库的历史在途 job → poll 回退实时白名单推导（无从追溯其 submit-time family）。
    pub billing_family: Option<String>,
    pub error_detail: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

/// 新建生成 job 的写入参数（`org_id` 由 [`OrgScope`](crate::store::OrgScope) 注入，调用方无从指定他租户；
/// `status` 入库默认 `pending`、时间戳由 DB 默认写入，故均不入本结构）。
#[derive(Debug, Clone)]
pub struct NewGenerationJob {
    pub job_id: String,
    pub team_id: String,
    pub project_id: String,
    pub virtual_key_id: String,
    pub model: String,
    pub upstream_ref: String,
    /// 请求的视频时长（秒，ADR 0017 D4 按秒计费量纲）；`None` = 客户端未指定（成功时无从按秒计 → cost NULL）。
    pub duration_seconds: Option<i32>,
    /// **submit 时**固化的计费/路由 family（`seedance`|`veo`，L2b review P1 彻底解）；poll 据此而非实时白名单
    /// 路由+计费，使在途 job 对跨 family 热改免疫。新 job 恒由 ingress 据 submit 时有效白名单填入。
    pub billing_family: Option<String>,
    /// job 有效窗口到期时刻（≈ 上游 task 窗口）；超期未达终态 → 惰性回源时落 `expired`。
    pub expires_at: DateTime<Utc>,
}

/// P2b.5 审计行（append-only `audit_log` 表）。`org_id` 为 `Option`：全局 admin 动作 = `NULL`、
/// org-scoped 动作 = 该 org 文本（去 FK 后即便 org 被删，历史行仍留原 org_id 文本仍可归属）。
/// `at` 由 DB 默认写入。只读结构（本 crate 不暴露任何 update/delete）。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AuditLogRow {
    pub id: i64,
    pub org_id: Option<String>,
    pub actor: String,
    pub action: String,
    pub target: Option<String>,
    pub result: String,
    pub at: DateTime<Utc>,
}

/// 四维聚合一桶：某维度取值 → 成本与 token 合计。
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct CostBucket {
    pub key: String, // 维度取值（project_id / model / provider）
    pub total_cost: Option<f64>,
    pub total_input: i64,
    pub total_output: i64,
    pub requests: i64,
}

/// 四维归因的「按哪一维拆」（列名由 enum 限定，绝不来自用户输入——防 SQL 注入）。
/// 账号维=作用域 org（恒定，不入此枚举）；其余四维（部门/应用/密钥）+ 内容维（模型/供应商）皆可拆。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CostDimension {
    App,  // project_id（PRD「应用」口径）
    Team, // team_id（部门）
    VKey, // virtual_key_id（密钥）
    Model,
    Provider,
}

impl CostDimension {
    /// 该维度在 `inference_usage` 里对应的分组列（**字面量**，绝不来自用户串——防注入）。
    pub fn column(self) -> &'static str {
        match self {
            CostDimension::App => "project_id",
            CostDimension::Team => "team_id",
            CostDimension::VKey => "virtual_key_id",
            CostDimension::Model => "model",
            // NULL（TZ 未暴露 provider）归一为 'unknown' 桶，避免聚合丢行。
            CostDimension::Provider => "COALESCE(provider, 'unknown')",
        }
    }

    /// 解析 admin API `?by=` 参数（未知串 → `None`，handler 回 400）。
    pub fn from_query_str(s: &str) -> Option<CostDimension> {
        match s {
            "app" | "project" => Some(CostDimension::App),
            "team" => Some(CostDimension::Team),
            "vkey" | "virtual_key" => Some(CostDimension::VKey),
            "model" => Some(CostDimension::Model),
            "provider" => Some(CostDimension::Provider),
            _ => None,
        }
    }
}

/// P1 用量明细一行（`inference_usage` 读模型，含 `created_at`；写模型 [`InferenceUsage`] 不含时刻）。
/// `org_id` 不入：调用恒经 [`OrgScope`](crate::store::OrgScope) 绑定，故省。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct InferenceRecord {
    pub inference_id: String,
    pub team_id: String,
    pub project_id: String,
    pub virtual_key_id: String,
    pub model: String,
    pub provider: Option<String>,
    /// 别名计费可追溯（migration 0017）：落账时刻固化的上游真实模型名（见 [`InferenceUsage::upstream_model`]）。
    /// `None` = 别名即真名或迁移前历史行。对账优先用本历史值复算（而非当前活配置映射），使别名后续换绑不致漂移。
    pub upstream_model: Option<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub reasoning_tokens: i64,
    pub cached_tokens: i64,
    pub cache_write_tokens: i64,
    /// 生成类**按秒**计费量纲（ADR 0017 D4）；`None` = token 行。对账据此走按秒重算（见 [`InferenceUsage::billed_seconds`]）。
    pub billed_seconds: Option<i64>,
    /// 生成类**按字符**计费量纲（ADR 0017 D4，对偶按秒）；`None` = 非按字符行。对账据此走按字符重算（见 [`InferenceUsage::billed_characters`]）。
    pub billed_characters: Option<i64>,
    pub cost: Option<f64>,
    pub currency: Option<String>,
    pub price_provenance: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// 用量 KPI 的 token / 请求合计（不含成本——成本按币种另拆，见 [`CurrencyCost`]，绝不跨币种相加）。
#[derive(Debug, Clone, Default, sqlx::FromRow)]
pub struct UsageTotals {
    pub requests: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub reasoning_tokens: i64,
    pub cached_tokens: i64,
    pub cache_write_tokens: i64,
    /// 缺价行数（D4：未配价不超收，单独计、不混入成本）。
    pub unpriced_requests: i64,
}

/// 某币种的成本小计（账本可混 usd/cny，故成本恒按币种分桶——跨币种求和无意义）。
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct CurrencyCost {
    pub currency: String,
    pub total_cost: f64,
    pub requests: i64,
}

/// 用量概览：token/请求合计 + 按币种成本（[`OrgScope`](crate::store::OrgScope) 由两条查询组装）。
#[derive(Debug, Clone)]
pub struct UsageSummary {
    pub totals: UsageTotals,
    pub cost_by_currency: Vec<CurrencyCost>,
}

/// 时序一桶（按 Asia/Shanghai 自然日/时归桶；`bucket` = 该桶起点的 UTC 瞬时）。
/// 成本不入时序（跨币种求和无意义）——趋势看请求/token 量，金额看概览/归因。
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct UsageSeriesPoint {
    pub bucket: DateTime<Utc>,
    pub requests: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
}

/// 成本归因一桶：`(维度取值 × 币种)` → 成本 + token + 请求合计。
/// **币种入桶**：账本可混币，跨币种求和无意义，故每个维度值再按币种拆（缺价行 `currency=None`）。
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct CostBreakdownBucket {
    pub key: String,
    pub currency: Option<String>,
    pub total_cost: Option<f64>,
    pub total_input: i64,
    pub total_output: i64,
    pub requests: i64,
}

/// 用量/成本读侧的统一过滤器（任一 `None` = 不过滤该维；时间窗半开 `[since, until)`）。
/// 列名固定、用户值全 `.bind`——防注入。
#[derive(Debug, Default, Clone)]
pub struct UsageFilter {
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub project_id: Option<String>,
    pub virtual_key_id: Option<String>,
}

/// 时序归桶粒度（`date_trunc` 单位由枚举限定——绝不来自用户串）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeBucket {
    Hour,
    Day,
}

impl TimeBucket {
    /// `date_trunc` 的单位字面量（防注入）。
    pub fn trunc_unit(self) -> &'static str {
        match self {
            TimeBucket::Hour => "hour",
            TimeBucket::Day => "day",
        }
    }

    /// 解析 admin API `?bucket=` 参数（未知串 → `None`，handler 回 400）。
    pub fn from_query_str(s: &str) -> Option<TimeBucket> {
        match s {
            "hour" => Some(TimeBucket::Hour),
            "day" => Some(TimeBucket::Day),
            _ => None,
        }
    }
}

/// 分层预算的作用域层级（列名 / DB 串均由枚举限定——防注入）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetScope {
    Org,
    Team,
    Project,
    VirtualKey,
}

impl BudgetScope {
    /// 该层级在 `inference_usage` 里对应的归因列（绝不来自用户串）。
    pub fn usage_column(self) -> &'static str {
        match self {
            BudgetScope::Org => "org_id",
            BudgetScope::Team => "team_id",
            BudgetScope::Project => "project_id",
            BudgetScope::VirtualKey => "virtual_key_id",
        }
    }
    /// `budget.scope_level` 列的规范串。
    pub fn as_db_str(self) -> &'static str {
        match self {
            BudgetScope::Org => "org",
            BudgetScope::Team => "team",
            BudgetScope::Project => "project",
            BudgetScope::VirtualKey => "virtual_key",
        }
    }
    pub fn from_db_str(s: &str) -> Option<BudgetScope> {
        match s {
            "org" => Some(BudgetScope::Org),
            "team" => Some(BudgetScope::Team),
            "project" => Some(BudgetScope::Project),
            "virtual_key" => Some(BudgetScope::VirtualKey),
            _ => None,
        }
    }
}

/// 预算重置窗口。`None` = 不重置（全历史累计）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetWindow {
    Daily,
    Monthly,
    None,
}

impl ResetWindow {
    /// 从 `budget.reset_window` 列（可空）解析；未知串 → `None`（保守不重置）。
    pub fn from_db(s: Option<&str>) -> ResetWindow {
        match s {
            Some("daily") => ResetWindow::Daily,
            Some("monthly") => ResetWindow::Monthly,
            _ => ResetWindow::None,
        }
    }
}

/// 分层预算行（0001 `budget` 表）。`amount`/`used`/阈值用 `Decimal`（精确货币，禁 float）。
/// 阈值是 `amount` 的占比（0..1，可>1 留宽限）；`hard_threshold` 缺省视作 1.0。
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct Budget {
    pub id: String,
    pub org_id: String,
    pub scope_level: String,
    pub scope_id: String,
    pub amount: Decimal,
    pub used: Decimal,
    pub reset_window: Option<String>,
    pub soft_threshold: Option<Decimal>,
    pub hard_threshold: Option<Decimal>,
}

// ───────────────── 企业 P1（plan W4/W5/W6）：join code / org profile / 外部审计事件 ─────────────────

/// org_join_code 一行（0018，管理面元数据视图）。**刻意不含 `code_hash` 列**——hash 是秘密的
/// 阴影面，不进结构体就无从被 Serialize 误序列化到出参（同 `OrgAdminCredential` 不派生
/// Serialize 的红线；本结构的用途只有 admin 列表/出参，故字段集=可外返集）。
/// 状态（pending/used/revoked/expired）由时间列**计算**得出，不落库。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, FromRow)]
pub struct JoinCode {
    pub id: String,
    #[sqlx(try_from = "String")]
    pub org_id: OrgId,
    #[sqlx(try_from = "String")]
    pub team_id: TeamId,
    #[sqlx(try_from = "String")]
    pub project_id: ProjectId,
    pub allowed_models: Vec<String>,
    pub label: String,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    /// 服务端时钟判过期：`now() >= expires_at` 即 expired（与消费 SQL 条件同口径）。
    pub expires_at: DateTime<Utc>,
    pub used_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
    /// 兑换出的 vkey id（历史关联：不加 FK、不因 vkey 停用清空；vkey 行删除后仍保留文本）。
    pub used_by_vkey_id: Option<String>,
}

impl JoinCode {
    /// 管理面状态（D3 判定顺序 revoked → used → expired → pending）。
    pub fn status(&self, now: DateTime<Utc>) -> &'static str {
        if self.revoked_at.is_some() {
            "revoked"
        } else if self.used_at.is_some() {
            "used"
        } else if now >= self.expires_at {
            "expired"
        } else {
            "pending"
        }
    }
}

/// org_profile 一行（0019）。`document` 是 JSONB 的 `::text` 正则化输出——同 revision 逐字节
/// 相同（PG jsonb 规范形：键按长度序、稳定分隔符），满足契约 D5「可复现序列化」。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, FromRow)]
pub struct OrgProfileRow {
    #[sqlx(try_from = "String")]
    pub org_id: OrgId,
    /// 无自定义行时逻辑默认档案 revision=1（不入库，由读侧回 `{"schemaVersion":1}`）。
    pub revision: i64,
    pub document: String,
    pub updated_at: DateTime<Utc>,
}

/// audit_external_event 待摄取行（0020）。身份四列由调用方从认证态快照填入（服务端不信
/// 客户端自报）；`chain` 三列同有同无（DB 层 CHECK 兜底）；`payload` 为 canonical camelCase
/// JSON 文本（写侧 `CAST($n AS jsonb)` 正则化）。
#[derive(Debug, Clone, PartialEq)]
pub struct NewExternalEvent {
    pub virtual_key_id: String,
    pub team_id: String,
    pub project_id: String,
    pub family: String,
    pub payload_version: String,
    /// `Some((seq, hash, prev))` = seq-hash@1 链锚点；`None` = none 模式（无链字段）。
    pub chain: Option<(i64, String, String)>,
    pub client_position_id: Option<String>,
    pub client_session_id: Option<String>,
    pub payload: String,
}

#[cfg(test)]
mod budget_model_tests {
    use super::{BudgetScope, ResetWindow};

    #[test]
    fn budget_scope_maps_to_usage_column() {
        assert_eq!(BudgetScope::Org.usage_column(), "org_id");
        assert_eq!(BudgetScope::Team.usage_column(), "team_id");
        assert_eq!(BudgetScope::Project.usage_column(), "project_id");
        assert_eq!(BudgetScope::VirtualKey.usage_column(), "virtual_key_id");
    }

    #[test]
    fn reset_window_parses_from_db_string() {
        assert_eq!(ResetWindow::from_db(Some("monthly")), ResetWindow::Monthly);
        assert_eq!(ResetWindow::from_db(Some("daily")), ResetWindow::Daily);
        assert_eq!(ResetWindow::from_db(None), ResetWindow::None);
        assert_eq!(ResetWindow::from_db(Some("garbage")), ResetWindow::None);
    }

    #[test]
    fn budget_scope_db_str_roundtrips() {
        assert_eq!(BudgetScope::Team.as_db_str(), "team");
        assert_eq!(
            BudgetScope::from_db_str("virtual_key"),
            Some(BudgetScope::VirtualKey)
        );
        assert_eq!(BudgetScope::from_db_str("nope"), None);
    }
}

#[cfg(test)]
mod usage_read_model_tests {
    use super::{CostDimension, TimeBucket};

    #[test]
    fn cost_dimension_columns_are_fixed_literals() {
        assert_eq!(CostDimension::App.column(), "project_id");
        assert_eq!(CostDimension::Team.column(), "team_id");
        assert_eq!(CostDimension::VKey.column(), "virtual_key_id");
        assert_eq!(CostDimension::Model.column(), "model");
        assert_eq!(
            CostDimension::Provider.column(),
            "COALESCE(provider, 'unknown')"
        );
    }

    #[test]
    fn cost_dimension_parses_query_aliases() {
        assert_eq!(
            CostDimension::from_query_str("app"),
            Some(CostDimension::App)
        );
        assert_eq!(
            CostDimension::from_query_str("project"),
            Some(CostDimension::App)
        );
        assert_eq!(
            CostDimension::from_query_str("vkey"),
            Some(CostDimension::VKey)
        );
        assert_eq!(
            CostDimension::from_query_str("virtual_key"),
            Some(CostDimension::VKey)
        );
        assert_eq!(
            CostDimension::from_query_str("provider"),
            Some(CostDimension::Provider)
        );
        assert_eq!(CostDimension::from_query_str("galaxy"), None);
    }

    #[test]
    fn time_bucket_parses_and_maps_unit() {
        assert_eq!(TimeBucket::from_query_str("hour"), Some(TimeBucket::Hour));
        assert_eq!(TimeBucket::from_query_str("day"), Some(TimeBucket::Day));
        assert_eq!(TimeBucket::from_query_str("week"), None);
        assert_eq!(TimeBucket::Hour.trunc_unit(), "hour");
        assert_eq!(TimeBucket::Day.trunc_unit(), "day");
    }
}

#[cfg(test)]
mod secret_debug_tests {
    use super::*;

    /// 脱敏 Debug（审计 F-208）：`key_hash` 是库内唯一的鉴权查找键，绝不得进 `{:?}`；
    /// 同时**非秘密字段必须照常打印** —— 一个什么都不打印的 Debug 会在排障时被人改回去。
    #[test]
    fn virtual_key_debug_redacts_key_hash() {
        let vk = VirtualKey {
            id: VirtualKeyId("vk_test".into()),
            org_id: OrgId("acme".into()),
            team_id: TeamId("t1".into()),
            project_id: ProjectId("p1".into()),
            key_hash: "SUPER-SECRET-HASH".into(),
            allowed_models: vec!["deepseek-v4-flash".into()],
            label: "张三".into(),
            disabled: false,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let dbg = format!("{vk:?}");
        assert!(
            !dbg.contains("SUPER-SECRET-HASH"),
            "Debug 不得泄露 key_hash：{dbg}"
        );
        assert!(dbg.contains("***"), "应留一处脱敏标记：{dbg}");
        assert!(dbg.contains("vk_test"), "id 不是秘密，排障要用：{dbg}");
        assert!(dbg.contains("acme"), "org 不是秘密，归因要用：{dbg}");
    }

    /// 同上，break-glass 行：`key_plaintext` 是一把**可直接冒用的内容读凭据**，`key_hash` 亦然。
    /// 同时钉住「审批生命周期照常可读」—— 那是排障时要看的，不能被脱敏一起抹掉。
    #[test]
    fn break_glass_request_debug_redacts_key_material() {
        let req = BreakGlassRequest {
            id: "bg_test".into(),
            org_id: OrgId("acme".into()),
            reason: "排查线上问题".into(),
            requested_by: "ops:operator".into(),
            status: "approved".into(),
            approved_by: Some("tenant:acme:owner:张三".into()),
            ttl_seconds: 3600,
            requested_at: Utc::now(),
            decided_at: Some(Utc::now()),
            expires_at: Some(Utc::now()),
            key_hash: Some("SUPER-SECRET-BG-HASH".into()),
            key_plaintext: Some("bgk_SUPER_SECRET_PLAINTEXT".into()),
        };
        let dbg = format!("{req:?}");
        assert!(
            !dbg.contains("SUPER-SECRET-BG-HASH"),
            "不得泄露 key_hash：{dbg}"
        );
        assert!(
            !dbg.contains("SUPER_SECRET_PLAINTEXT"),
            "不得泄露 key_plaintext（可直接冒用）：{dbg}"
        );
        assert_eq!(
            dbg.matches("***").count(),
            2,
            "两处 key 材料各一处脱敏：{dbg}"
        );
        assert!(dbg.contains("approved"), "生命周期状态要看得见：{dbg}");
        assert!(dbg.contains("3600"), "TTL 要看得见：{dbg}");
    }
}
