//! `fflocore-config` —— 配置即代码：TOML/env 反序列化 + 校验（启动期 fail-fast）。
//!
//! P1.0：网关启动所需的最小配置 + 从 env 读取（[`GatewayConfig`]）。
//! P1.3：「租户策略 → TensorZero `routing` + 动态凭证」映射层，见 [`policy`]
//!（[`RoutePolicy`] / [`TenantCredentials`] / [`SecretValue`]）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

pub mod policy;

pub use policy::{
    BudgetSeed, ByokMode, ByokOverridePolicy, ByokOverrideSeed, ConditionSeed, ConditionalRuleSeed,
    GLOBAL_CREDENTIAL_SCOPE, GuardrailPolicySeed, NotifierFlavor, NotifierSeed, RateLimitSeed,
    RetentionTierSeed, RoutePolicy, RoutingPolicySeed, SecretValue, SemanticCategorySeed,
    SemanticPolicySeed, TenantCredentials, UpstreamRateLimitSeed,
};

/// 网关启动配置。
#[derive(Clone, Deserialize)]
pub struct GatewayConfig {
    /// 监听地址，默认 `0.0.0.0:9999`。env: `FFLOCORE_BIND`。
    #[serde(default = "default_bind")]
    pub bind: String,

    /// 可选：TensorZero 嵌入内核的配置文件路径。env: `FFLOCORE_TZ_CONFIG`。
    /// 设置后，网关启动时构建 L4 内核（/readyz 反映其状态）；不设则进 P1.0 骨架模式（kernel=not_loaded）。
    #[serde(default)]
    pub tensorzero_config: Option<String>,

    /// 请求整体超时（秒），默认 120。env: `FFLOCORE_REQUEST_TIMEOUT_SECS`。
    /// LLM 上游（尤其推理模型）单次往返常达数十秒，故默认放宽到 120s；可按部署/模型调大调小。
    #[serde(default = "default_request_timeout_secs")]
    pub request_timeout_secs: u64,

    /// 按模型的网关超时覆盖（秒）（P2.0g）。空 = 全部用 `request_timeout_secs`。
    /// env: `FFLOCORE_MODEL_TIMEOUT_SECS` = `"model-a=300,model-b=600"`（逗号分隔的 `别名=秒`）。
    /// 与 TZ per-provider failover `timeouts.*` **正交**：后者控上游 failover，本项控网关外层兜底，
    /// 让慢推理模型（如 nvidia pro 1.6T）不被全局值误杀。
    #[serde(default)]
    pub model_timeout_secs: HashMap<String, u64>,

    /// 同 provider 多账号凭证轮换池（方案 A，multi-account-lb 研究落地）。空 = 不轮换（现状零行为变更）。
    /// env: `FFLOCORE_CREDENTIAL_ROTATION` = `"sensenova_api_key=sensenova_api_key|sensenova2_api_key"`
    /// （逗号分隔多池；每池 `base=成员|成员|…`，成员为凭证 slot 名）。语义：`resolve_credentials` 末端把
    /// `base` slot 的值覆写为本次解析结果中在场的池成员值——引用 `dynamic::<base>` 的
    /// provider 条目即在 N 个物理账号 key 间轮转。成员须含 base 自身，base 原账号才参与轮转；
    /// 成员重复出现 = 粗粒度加权。TZ routing 链语义不变（这里换的是"值"，不是候选条目）。
    ///
    /// **轮换粒度（P0-1/⑥ 会话粘性）**：带**客户端会话 id**的请求按会话一致选成员 —— 同一会话固定钉一个
    /// 成员、不同会话散到不同成员，从而不砸上游的 per-key prompt 缓存（此前是**逐请求**轮询：账号一换，
    /// 上一轮写下的前缀缓存就白写了，看 `fflocore_upstream_cache_*_tokens_total{slot}` 的
    /// `write` 高而 `read` 低）。**无会话 id 的请求仍是逐请求轮询**（行为不变）。会话 id 来自
    /// `x-session-id` 一类请求头或 body `client_metadata.session_id`，**未采到就是未采到**，不做推断。
    #[serde(default)]
    pub credential_rotation: HashMap<String, Vec<String>>,

    /// 可选：**控制台可写**的轮换池文件路径。env: `FFLOCORE_CREDENTIAL_ROTATION_FILE`。
    /// 配了本项 → 该文件是轮换池的**唯一真源**（上面的 inline env 被忽略，bootstrap 告警），
    /// 控制台 `PUT /admin/credentials/rotation` 改它并热切运行时池，无需重启；未配 → 沿用 inline env
    /// （只读，控制台改池回 409）。文件坏/不可读 → **启动 fail-fast**（配置坏不静默降级，见 P0-4）。
    /// 格式见 [`parse_credential_rotation_toml`]。
    #[serde(default)]
    pub credential_rotation_file: Option<String>,

    /// reasoning 跨轮回传剥离的**全局灰度开关**（P2.0e）。默认 `false` = legacy 字节回退（零行为变更）。
    /// env: `FFLOCORE_STRIP_REASONING_HISTORY`（`1`/`true`/`on` → true）。
    /// per-tenant 覆盖待 P2a 租户上下文就位再叠加（届时本开关作 fleet 级默认）。
    #[serde(default)]
    pub strip_reasoning_history: bool,

    /// 可选：租户库连接串（P2a.2）。env: `DATABASE_URL`（Postgres）。
    /// **设置即开启租户鉴权**：入口强制解析 VirtualKey（无效 401 / 停用·越权 403 / 后端故障 503，fail-closed）。
    /// 不设则进 passthrough（骨架 / dev，与 P1 一致，仅记 `auth_scheme` 归因 tag、不校验）。
    #[serde(default)]
    pub database_url: Option<String>,

    /// 企业 P1（契约 D4）：**外部 https origin**（形如 `https://pantheon.fflo.ai:8888`），用于生成
    /// join 兑换响应里的 `profile.url`——**保留端口**、绝不取 Host/X-Forwarded-Host 头拼 URL（不信任
    /// 客户端可控输入）。未配 → 兑换响应 `profile.url = null`（桌面 C2 以自身接入 origin 兜底）。
    #[serde(default)]
    pub external_origin: Option<String>,

    /// 可选：显式允许"无 `DATABASE_URL` 的匿名 passthrough"（审计 R1/F1）。env: `FFLOCORE_ALLOW_ANONYMOUS`。
    /// **默认 false = 安全默认**：未配 `DATABASE_URL` 且未显式置真 → 生产入口 `main` **fail-fast 拒启动**
    /// （避免"缺一个 env 即推理面零鉴权、烧上游 key 的开放中继"）。置真 = 知情同意的 dev / 骨架 / 离线
    /// passthrough（仍会打 warn 横幅 + `fflocore_auth_enabled=0` gauge，让裸奔态可观测可告警）。
    #[serde(default)]
    pub allow_anonymous: bool,

    /// 可选：BYOK per-org 强制模式（商业化数据驻留口径）。env: `FFLOCORE_BYOK_ENFORCE`（`1`/`true`/`on` → true）。
    /// **默认 false = 现状**：org 无自有上游凭证时回落共享 env fallback key（见 `resolve_credentials`）。
    /// 置真 = 强制每个租户必须自备上游凭证——无凭证的 org 推理请求直接 **403 拒绝**（不回落共享 key），
    /// 确保上游流量只用租户自有 key（数据驻留 / 计费归属 / 合规口径）。passthrough（无 `DATABASE_URL` 租户库）不受影响。
    #[serde(default)]
    pub byok_enforce: bool,

    /// 可选：RBAC Step 2c（ADR 0015 D6）——**break-glass 内容读取审批强制**。env:
    /// `FFLOCORE_BREAK_GLASS_CONTENT_APPROVAL`（`1`/`true`/`on` → true）。**默认 false = 现状**：平台持
    /// content-read token 即可读任意 org 留存内容（2a 行为）。置真 = 平台读某 org 内容**额外**需该 org 有 active
    /// （已审批且未过期）break-glass 窗口——租户 Owner 经 `/admin/tenants/{org}/break-glass/{id}/approve` 同意后
    /// 限时开窗，否则即便持 content-read token 也 **403**（治「平台裸看」硬伤）。审批/请求端点与本闸无关、恒可用。
    #[serde(default)]
    pub break_glass_content_approval: bool,

    /// 可选：per-org BYOK 覆盖 TOML 文件路径（v2 三态）。env: `FFLOCORE_BYOK_OVERRIDES`。
    /// 文件含 `[[byok_override]] org_id = "…" mode = "enforce"|"exempt"` 列表（见 [`policy::ByokOverrideSeed`]）；
    /// **配了即必须可解析**（fail-fast）。每行覆盖 fleet 级 `byok_enforce`：`enforce` = 该 org 无凭证必 403、
    /// `exempt` = 该 org 始终可回落共享 key；不列入的 org 继承 fleet 默认。运行期可经
    /// `PUT /admin/byok/{org}` 热切（外科改写本文件）。不设 → 空覆盖（全租户继承 fleet）。
    #[serde(default)]
    pub byok_overrides: Option<String>,

    /// 可选：租户上游凭证 TOML 文件路径（P2a.3）。env: `FFLOCORE_TENANT_CREDENTIALS`。
    /// 文件形如 `org → { slot = secret }`（见 [`TenantCredentials`]）。**配了即必须可解析**（fail-fast）；
    /// 不设 → 空映射（请求按 provider 静态 `env::` key 直通，与今日一致）。
    #[serde(default)]
    pub tenant_credentials: Option<String>,

    /// 可选：分层预算 TOML 文件路径（P2b.2）。env: `FFLOCORE_BUDGETS`。
    /// 文件含 `[[budget]]` 列表（见 [`BudgetSeed`]）；配了即必须可解析（fail-fast）；不设 → 无预算（passthrough）。
    #[serde(default)]
    pub budgets: Option<String>,

    /// 可选：告警出口 TOML 文件路径（P2b.6）。env: `FFLOCORE_NOTIFIERS`。
    /// 文件含 `[[notifier]]` 列表（见 [`NotifierSeed`]）；配了即必须可解析（fail-fast）；不设 → 仅 LogNotifier。
    #[serde(default)]
    pub notifiers: Option<String>,

    /// 可选：per-VKey 限流 TOML 文件路径（P2b.3）。env: `FFLOCORE_RATE_LIMITS`。
    /// 文件含 `[[rate_limit]]` 列表（见 [`RateLimitSeed`]）；配了即必须可解析（fail-fast）；不设 → 无限流。
    #[serde(default)]
    pub rate_limits: Option<String>,
    /// 可选：Redis 连接串（P2b.3 限流计数器）。env: `FFLOCORE_REDIS_URL`。
    #[serde(default)]
    pub redis_url: Option<String>,
    /// 可选：模型级**自适应**限速开关（ADR 0018 Layer C'）。env: `FFLOCORE_ADAPTIVE_RATE_LIMIT`（`1`/`true`）。
    /// 开启后，网关从上游 429 反馈里 AIMD 自学习每个模型的许可速率、主动自限（保护上游账号池），零配置。
    /// **默认关 = 零行为变化**；开启须同时配 `FFLOCORE_REDIS_URL`（跨副本学习态），否则 fail-fast。
    #[serde(default)]
    pub adaptive_rate_limit: bool,
    /// 可选：上游 provider **静态** RPM 额度 TOML 文件路径（ADR 0018 Layer C''）。env: `FFLOCORE_UPSTREAM_LIMITS`。
    /// 文件含 `[[upstream_rate_limit]]` 列表（见 [`UpstreamRateLimitSeed`]）：把供应商文档写明的刊例额度
    /// （如 NVIDIA NIM 免费档 40 rpm/key）声明进来，网关按 (provider × 凭证槽) 主动自限、第一发就不超，
    /// 无需先挨一次上游 429 才由 Layer C' 的 AIMD 学到。配了即必须可解析（fail-fast）；不设 → 无静态上游闸。
    /// 开启须同时配 `FFLOCORE_REDIS_URL`（跨副本滑窗），否则 fail-fast。
    #[serde(default)]
    pub upstream_limits: Option<String>,

    /// 控制台 CSP `connect-src` 严格模式（审计 P2-4）。env: `FFLOCORE_CSP_STRICT_CONNECT`（`1`/`true`）。
    /// `true` = 去掉本机 http 例外（`http://localhost:* http://127.0.0.1:*`），仅放行 `'self' https:`——
    /// 用于控制台与网关**分离/远程部署**，收窄 XSS 经 `connect-src` 探测本机端口的面。
    /// **默认关 = 零行为变化**（同机托管控制台跨端口本机 http 直连仍可用，见 `app::CONSOLE_CSP` 注释）。
    #[serde(default)]
    pub csp_strict_connect: bool,

    /// 凭证后端选择（P2b.4）：`file`（默认，收编 `tenant_credentials` TOML）| `vault`（HashiCorp Vault）。
    /// env: `FFLOCORE_SECRETS_BACKEND`。`vault` 时 `vault_addr`/`vault_token` 必填（fail-fast）。
    #[serde(default)]
    pub secrets_backend: Option<String>,
    /// Vault 地址（P2b.4，`secrets_backend=vault` 必填）。env: `FFLOCORE_VAULT_ADDR`。
    #[serde(default)]
    pub vault_addr: Option<String>,
    /// Vault 访问令牌（P2b.4，`secrets_backend=vault` 必填）。env: `FFLOCORE_VAULT_TOKEN`。
    #[serde(default)]
    pub vault_token: Option<SecretValue>,
    /// Vault KV mount（P2b.4，默认 `secret`）。env: `FFLOCORE_VAULT_MOUNT`。
    #[serde(default)]
    pub vault_mount: Option<String>,
    /// Vault 路径前缀（P2b.4，默认 `fflocore-tenants`）。env: `FFLOCORE_VAULT_PREFIX`。
    #[serde(default)]
    pub vault_prefix: Option<String>,
    /// 可选：admin 面 bearer token（P2b.5）。env: `FFLOCORE_ADMIN_TOKEN`。
    /// **未配 → `/admin/*` 全拒 403**（admin 面默认关、零信任，用户拍板）；配了则
    /// `Authorization: Bearer <token>` 常量时比较放行。
    #[serde(default)]
    pub admin_token: Option<String>,
    /// 可选：admin 动作的 actor 标识（P2b.5），落审计的 `actor` 列。env: `FFLOCORE_ADMIN_ACTOR`。
    /// 不设 → 默认 `admin`（见 `AppState::admin_actor`）。
    #[serde(default)]
    pub admin_actor: Option<String>,
    /// 可选：per-role admin bearer token（RBAC，ADR 0009 → 0014）。env: `FFLOCORE_ADMIN_TOKEN_AUDITOR`
    /// / `FFLOCORE_ADMIN_TOKEN_OPERATOR` / `FFLOCORE_ADMIN_TOKEN_SUPERADMIN`。
    /// 旧 `FFLOCORE_ADMIN_TOKEN` 仍兼容（无显式 `_SUPERADMIN` 时映射为 superadmin）。fail-closed 不变：
    /// 全空 → `/admin/*` 全拒 403。**审计=只读监督**（ADR 0014 D4，删 Finance 后）：审计看审计日志 + 看钱
    /// （预算/用量/成本/对账，纯只读）、不看留存内容、不改任何东西；授权按**能力表**判（非单调阈值，见
    /// `admin_auth::required_access`）。
    #[serde(default)]
    pub admin_token_auditor: Option<String>,
    #[serde(default)]
    pub admin_token_operator: Option<String>,
    #[serde(default)]
    pub admin_token_superadmin: Option<String>,

    /// `/metrics` 是否暴露（P3a.1，主端口、无鉴权、靠网络策略）。env: `FFLOCORE_METRICS_ENABLED`。
    /// 默认 `true`；仅显式 `false`/`0`/`no`/`off` 关闭（届时不装 recorder、不注册 `/metrics` 路由）。
    #[serde(default = "default_true")]
    pub metrics_enabled: bool,

    /// OTLP tracing collector gRPC 端点（P3a.2）。env: `FFLOCORE_OTLP_ENDPOINT`。
    /// 未配 → 不导出 span（仅 fmt 日志、零开销）；配了 → 启用 OTLP 导出。
    #[serde(default)]
    pub otlp_endpoint: Option<String>,
    /// OTLP 采样比例（P3a.2，parent-based，越界 clamp `[0,1]`）。env: `FFLOCORE_OTLP_SAMPLE_RATIO`，默认 1.0。
    #[serde(default = "default_sample_ratio")]
    pub otlp_sample_ratio: f64,

    /// 可选：ClickHouse 连接串（P3b.1 内容留存）。env: `FFLOCORE_CLICKHOUSE_URL`。
    /// 形如 `http://user:pass@host:8123/db`；含凭证 → 经 [`SecretValue`] 脱敏（Debug 不泄明文）。
    /// 未配 → 不装 retention sink（留存关、零开销）。
    #[serde(default)]
    pub clickhouse_url: Option<SecretValue>,

    /// 可选：S3/R2 端点（P3b.2 full 档大对象冷存）。env: `FFLOCORE_S3_ENDPOINT`，形如 `http://host:9000`。
    /// 四项（endpoint/bucket/access_key/secret_key）全配齐才装 S3 客户端；缺任一 → full 档降级为 metadata。
    #[serde(default)]
    pub s3_endpoint: Option<String>,
    /// S3/R2 桶名（P3b.2）。env: `FFLOCORE_S3_BUCKET`。
    #[serde(default)]
    pub s3_bucket: Option<String>,
    /// S3/R2 access key（P3b.2）。env: `FFLOCORE_S3_ACCESS_KEY`。
    #[serde(default)]
    pub s3_access_key: Option<String>,
    /// S3/R2 secret key（P3b.2）。env: `FFLOCORE_S3_SECRET_KEY`；经 [`SecretValue`] 脱敏，Debug 不泄明文。
    #[serde(default)]
    pub s3_secret_key: Option<SecretValue>,
    /// S3/R2 region（P3b.2，默认 `us-east-1`；MinIO/R2 任意值即可）。env: `FFLOCORE_S3_REGION`。
    #[serde(default)]
    pub s3_region: Option<String>,

    /// 生成子系统（ADR 0017 切片1b）·Gemini 图像上游 base_url。env: `FFLOCORE_GENMEDIA_GEMINI_BASE_URL`，
    /// 未配 → 用默认 `https://generativelanguage.googleapis.com/v1beta`（bootstrap 兜底；出图 `responseModalities`/
    /// `imageConfig` 是 v1beta 特性，`/v1` 会 400）。**平台级专属上游**——
    /// 生成子系统旁路 TZ 凭证/端点解析，自带上游配置（见 ADR 0017 §3 / D6）。
    #[serde(default)]
    pub genmedia_gemini_base_url: Option<String>,
    /// 生成子系统（ADR 0017 切片1b）·Gemini 图像上游静态 API key（AI Studio `x-goog-api-key`，D5 避开 Vertex
    /// OAuth）。env: `FFLOCORE_GENMEDIA_GEMINI_API_KEY`；经 [`SecretValue`] 脱敏。**配了 key + 配了 S3 才启用**
    /// 生成子系统（缺任一 → 生成端点 503）。vkey 仍管 org 鉴权/归因/计费/审计（BYOK per-org genmedia 留后续）。
    #[serde(default)]
    pub genmedia_gemini_api_key: Option<SecretValue>,

    /// 生成子系统（图像·第二家）·商汤 SenseNova U1/U1.5 图像上游 base_url。env: `FFLOCORE_GENMEDIA_SENSENOVA_BASE_URL`，
    /// 未配 → 用默认 `https://token.sensenova.cn/v1`（bootstrap 兜底）。SenseNova 图像模型此前误接 chat 路由
    /// （上游 `/chat/completions` 404「model is not found」）——它只服务 `/images/generations`，故与 Gemini 并列
    /// 图像 family（同 Seedance/Veo 并列视频 family）。
    #[serde(default)]
    pub genmedia_sensenova_base_url: Option<String>,
    /// 生成子系统（图像·第二家）·SenseNova 图像上游静态 API key（OpenAI 兼容 `Authorization: Bearer`）。
    /// env: `FFLOCORE_GENMEDIA_SENSENOVA_API_KEY`；经 [`SecretValue`] 脱敏。**配了 key + 配了 S3 才启用**该 family
    /// （缺任一 → 该模型请求 503）。vkey 仍管 org 鉴权/归因/计费/审计。
    #[serde(default)]
    pub genmedia_sensenova_api_key: Option<SecretValue>,

    /// 生成子系统（ADR 0017 切片2）·火山方舟 Seedance 视频上游 base_url。env: `FFLOCORE_GENMEDIA_SEEDANCE_BASE_URL`，
    /// 未配 → 用默认 `https://ark.cn-beijing.volces.com/api/v3`（bootstrap 兜底）。**平台级专属上游**——
    /// 视频异步子系统旁路 TZ 凭证/端点解析、自带上游配置（同图像，见 ADR 0017 §3 / D6）。
    #[serde(default)]
    pub genmedia_seedance_base_url: Option<String>,
    /// 生成子系统（ADR 0017 切片2）·Seedance 视频上游静态 ARK API key（`Authorization: Bearer $ARK_KEY`，D5 静态 key）。
    /// env: `FFLOCORE_GENMEDIA_SEEDANCE_API_KEY`；经 [`SecretValue`] 脱敏。**配了 key + 配了 S3 + 配了 DATABASE_URL（job 表）
    /// 才启用**视频子系统（缺任一 → 视频端点 503）。vkey 仍管 org 鉴权/归因/计费/审计。
    #[serde(default)]
    pub genmedia_seedance_api_key: Option<SecretValue>,

    /// 生成子系统（ADR 0017 切片3）·Google Veo 视频上游 base_url。env: `FFLOCORE_GENMEDIA_VEO_BASE_URL`，
    /// 未配 → 用默认 `https://generativelanguage.googleapis.com/v1beta`（bootstrap 兜底）。**平台级专属上游**——
    /// Veo 异步 LRO 子系统旁路 TZ 凭证/端点解析、自带上游配置（同 Seedance/Gemini，见 ADR 0017 §3 / D6）。
    #[serde(default)]
    pub genmedia_veo_base_url: Option<String>,
    /// 生成子系统（ADR 0017 切片3）·Veo 视频上游静态 API key（Gemini AI Studio `x-goog-api-key`，D5 静态 key、避开
    /// Vertex OAuth）。env: `FFLOCORE_GENMEDIA_VEO_API_KEY`；经 [`SecretValue`] 脱敏。**配了 key + 配了 S3 + 配了
    /// DATABASE_URL（job 表）才启用**Veo（缺任一 → 视频端点对该模型 503）。计费按秒（ADR D4）留切片 3b——当前与
    /// Seedance 同走模型库价格核对路径。vkey 仍管 org 鉴权/归因/审计。
    #[serde(default)]
    pub genmedia_veo_api_key: Option<SecretValue>,

    /// 生成子系统（ADR 0017 切片3b·文生音 TTS）·小米 MiMo TTS 上游 base_url。env: `FFLOCORE_GENMEDIA_MIMO_BASE_URL`，
    /// 未配 → 用默认 `https://token-plan-sgp.xiaomimimo.com/v1`（bootstrap 兜底）。MiMo TTS 借 chat-completions wire
    /// 出音频（`{base}/chat/completions`，见 [`fflocore_genmedia::mimo`]）。**平台级专属上游**（同其他 genmedia 家）。
    #[serde(default)]
    pub genmedia_mimo_base_url: Option<String>,
    /// 生成子系统（ADR 0017 切片3b）·MiMo TTS 上游静态 API key（`Authorization: Bearer`，Token Plan key）。
    /// env: `FFLOCORE_GENMEDIA_MIMO_API_KEY`；经 [`SecretValue`] 脱敏。**配了 key + 配了 S3 才启用**音频端点
    /// `POST /v1/genmedia/audio`（缺 → 503）。音频同步、小产物（base64），无需 job 表/DATABASE_URL。MiMo TTS 限时
    /// 免费 → 模型库显式 0 元/字符。vkey 管 org 鉴权/归因/审计；per-org BYOK 覆盖经 slot `genmedia_mimo_api_key`。
    #[serde(default)]
    pub genmedia_mimo_api_key: Option<SecretValue>,

    /// 生成子系统平台级上游配置文件路径（L2a，`FFLOCORE_GENMEDIA_CONFIG`）。`Some` = 配了可写 TOML，boot 期
    /// 其值**覆盖**上面各家 `genmedia_*_api_key`/`base_url`（env 作回退），控制台 `PUT /admin/genmedia/config` 经
    /// `toml_edit` 外科改写此文件 + 热重建 `GenMediaState`（无需重启）；`None` = 仅 env 接入（带外配置、重启生效，
    /// 写端点返 409）。对标 `retention_tiers`/`byok_overrides` 的「env 指向专门文件 + 运行时热切」范式。
    #[serde(default)]
    pub genmedia_config_path: Option<String>,

    /// 全局默认留存档位（P3b.2）：`off`|`metadata`|`full`，默认 `metadata`。env: `FFLOCORE_RETENTION_DEFAULT_TIER`。
    /// 非法值 → bootstrap fail-fast（不静默降级，遵 config 校验纪律）。
    #[serde(default)]
    pub retention_default_tier: Option<String>,
    /// 可选：per-org 留存档位覆盖 TOML 文件路径（P3b.2）。env: `FFLOCORE_RETENTION_TIERS`。
    /// 文件含 `[[retention_tier]]` 列表（见 [`RetentionTierSeed`]）；配了即必须可解析（fail-fast）；
    /// 不设 → 全租户用默认档。
    #[serde(default)]
    pub retention_tiers: Option<String>,
    /// 可选：显式允许留存后端（ClickHouse / S3）用"非本机 http"端点（审计 R2/F12/F33）。
    /// env: `FFLOCORE_RETENTION_ALLOW_INSECURE_HTTP`。**默认 false = 安全默认**：非环回 http 端点会让
    /// CH 凭证 / 留存内容明文上网、S3 SigV4 签名可重放 → 此时留存**降级停用 + warn**（不静默明文外传）。
    /// 置真 = 知情同意在可信内网（如 docker overlay 内 `http://clickhouse:8123`）放行 http。
    #[serde(default)]
    pub retention_allow_insecure_http: bool,
    /// 可选：per-org P5 挖掘 opt-in 授权 TOML 文件路径（P5.2a）。env: `FFLOCORE_P5_MINING_OPTIN`。
    /// 文件含 `[[mining_optin]]` 列表（见 [`policy::MiningOptInSeed`]）；配了即必须可解析（fail-fast）；
    /// 不设 → 空集 = 全租户未 opt-in（导出端点 403）。**与留存档位解耦**（ADR 0011 D4）。
    #[serde(default)]
    pub mining_optin: Option<String>,

    /// 可选：per-org L0 全 prompt 精确指纹缓存 opt-in TOML 文件路径（ADR 0019 D2）。env: `FFLOCORE_EXACT_CACHE`。
    /// 文件含顶层 `ttl_secs` + `[[exact_cache]]` org 列表（见 [`policy::ExactCacheSeed`]）；配了即必须可解析
    /// （fail-fast），且**须配 `FFLOCORE_REDIS_URL`**（缓存跨副本，缺 Redis = boot fail-fast）；不设 → 不装
    /// L0 缓存（零行为变更）。仅缓存确定性请求（`temperature==0`），键强制含 `org_id`（D6 跨租户零命中）。
    #[serde(default)]
    pub exact_cache: Option<String>,

    /// 可选：per-org L1 provider 前缀缓存 opt-in TOML 文件路径（ADR 0019 D3）。env: `FFLOCORE_PREFIX_CACHE`。
    /// 文件含 `[[prefix_cache]]` org 列表（见 [`policy::PrefixCacheSeed`]）；配了即必须可解析（fail-fast）；
    /// 不设 → 不装 L1 前缀缓存编排（零行为变更）。**无需 Redis**——前缀缓存在 provider 侧，FFLOCore仅给
    /// opt-in org 的请求注入控制头/块（anthropic system-prompt-only `cache_control` / openai `prompt_cache_key`）。
    #[serde(default)]
    pub prefix_cache: Option<String>,

    /// 可选：控制台 `dist/` 目录路径（缺口①生产托管）。env: `FFLOCORE_WEBUI_DIR`。
    /// 配了 → 网关把该目录同源托管在 fallback（显式 API 路由先匹配；未知路径 404）。
    /// 不设 → 不挂静态、维持纯 API 行为（与今日一致）。
    #[serde(default)]
    pub webui_dir: Option<PathBuf>,

    /// 可选：guardrail 策略 TOML 文件路径（P3④）。env: `FFLOCORE_GUARDRAIL_POLICIES`。
    /// 文件含 `[[guardrail_policy]]` 列表（见 [`GuardrailPolicySeed`]）；配了即必须可解析（fail-fast）；
    /// 不设 → 不装 guardrail 链（passthrough，零行为变更）。
    #[serde(default)]
    pub guardrail_policies: Option<String>,

    /// 可选：L3 条件路由策略 TOML 文件路径（P3③）。env: `FFLOCORE_ROUTING_POLICIES`。
    /// 文件含 `[[routing_policy]]` 列表（见 [`RoutingPolicySeed`]）；配了即必须可解析（fail-fast）；
    /// 不设 → 不装路由器（`router=None`，passthrough，零行为变更）。
    #[serde(default)]
    pub routing_policies: Option<String>,

    /// L3.2 语义路由 embedder 端点（OpenAI 兼容 `/v1/embeddings` 的 base）。env:
    /// `FFLOCORE_ROUTING_EMBEDDER_ENDPOINT`。**仅当**路由策略含 `[semantic]` 档时需要（缺则 boot fail-fast）。
    #[serde(default)]
    pub routing_embedder_endpoint: Option<String>,
    /// L3.2 embedder model 名。env: `FFLOCORE_ROUTING_EMBEDDER_MODEL`。
    #[serde(default)]
    pub routing_embedder_model: Option<String>,
    /// L3.2 embedder API key（经 [`SecretValue`] 脱敏；boot 期烘焙进 sensitive header，不入日志）。
    /// env: `FFLOCORE_ROUTING_EMBEDDER_KEY`。
    #[serde(default)]
    pub routing_embedder_key: Option<SecretValue>,
    /// L3.2 embedding 缓存上限（content-hash LRU 条目数）。env: `FFLOCORE_ROUTING_EMBEDDER_CACHE`；缺省 1024。
    #[serde(default)]
    pub routing_embedder_cache: Option<usize>,

    /// 数据面推理入口全局并发上限（审计 R7/F15）：在途推理请求（含**整条流式连接的生命周期**）超过
    /// 此数即时 503 卸载、不无界排队。env: `FFLOCORE_MAX_CONCURRENCY`，默认 1024。
    /// **无"不设限"档**（0/非法值回退默认并告警）——上限存在本身就是 DoS 界限，逃逸口会掏空它。
    #[serde(default = "default_max_concurrency")]
    pub max_concurrency: usize,

    /// 流式逐块 idle 超时（秒）（审计 R7/F16）：建流后连续这么久收不到任何块 → 注入脱敏 error 帧并断流，
    /// 不让上游 stall/涓流（provider 侧 slowloris）pin 住 worker/socket/累计器直到连接自然死亡。
    /// env: `FFLOCORE_STREAM_IDLE_TIMEOUT_SECS`，默认 300（容纳 reasoning 模型块间长停顿）；`0` = 关闭。
    #[serde(default = "default_stream_idle_timeout_secs")]
    pub stream_idle_timeout_secs: u64,

    /// 流式总时长上限（秒）（三方安全审计 H-1）：一条流从建立到结束的 wall-clock 硬天花板——超过即注入
    /// 脱敏 error 帧断流。`idle` 只盯块间静默，抓不住「每块都按时来、但永不收尾」的慢速涓流（provider 侧
    /// slowloris 变体）；本闸从建流起算绝对上限补这一缺口。env: `FFLOCORE_STREAM_MAX_DURATION_SECS`，默认
    /// `0` = 关闭（不误杀正常长 reasoning 流；按业务设宽松上限如 1800 兜底）。
    #[serde(default = "default_stream_max_duration_secs")]
    pub stream_max_duration_secs: u64,

    /// 流式 full 档内容累计器字节上限（审计 R7/F16）：跨块累计的 text/reasoning/tool-call 超过此数 →
    /// 该条留存降级 metadata（真实写行，不假称 full）+ `fflocore_sink_failures_total{reason="oversize"}`。
    /// env: `FFLOCORE_RETENTION_STREAM_BYTE_CAP`，默认 8 MiB；`0` = 不设限。
    #[serde(default = "default_retention_stream_byte_cap")]
    pub retention_stream_byte_cap: usize,

    /// 数据面入站请求体字节上限（审计 FINDING-19/B7）：反序列化前的「前门字节闸」，超限即 413
    /// （axum `DefaultBodyLimit`）。默认 2 MiB = axum 隐式默认 → 零行为变化；显式化是为了把这条安全边界从
    /// 「框架隐藏默认」变成「可见、可调、不会被 `DefaultBodyLimit::disable()` 悄悄打开」。运维为视觉 /
    /// 长上下文调大后，下游仍由 `fflocore_ir::IrLimits` 结构界限兜底。env: `FFLOCORE_MAX_REQUEST_BYTES`。
    /// **无"不设限"档**（0/非法回退默认并告警——无界 body 正是 DoS 本身，与 [`parse_max_concurrency`] 同纪律）。
    #[serde(default = "default_max_request_bytes")]
    pub max_request_bytes: usize,

    /// 鉴权缓存（moka）TTL（秒）：vkey→租户解析结果的缓存存活时长，也是停用/改白名单的**最大传播延迟**
    /// （撤销后至多陈旧这么久；多副本 v1 另有 admin 即时失效广播兜底，正常不必等满 TTL）。
    /// env: `FFLOCORE_AUTH_CACHE_TTL_SECS`，默认 30，**夹于 `[1, 86400]`**。短=撤销快但查库频、长=查库省
    /// 但撤销慢；越界回退默认：`0` 会让缓存即时过期→每请求打库放大；极大值（> 24h）既属误配、又超 moka
    /// `time_to_live` 的 1000 年上限会 panic 启动（codex 复核 #155）——两者均回退默认。
    #[serde(default = "default_auth_cache_ttl_secs")]
    pub auth_cache_ttl_secs: u64,
}

/// **手写脱敏 Debug**（审计 F-212）：本结构**刻意不派生** `Debug`。它有六个字段是**明文秘密**：
/// `database_url`（DSN 里带 PG 口令）、`redis_url`（可能带密码）、以及四把 admin token（控制面 bearer
/// 凭据，拿到即可调管理端点）。派生实现会把它们原样打进任何一句 `{:?}`——bootstrap 的排查日志、
/// 配置错误的 `unwrap` 展开、测试断言消息都够得着。
///
/// 其余秘密字段（`vault_token` / `clickhouse_url` / `genmedia_*_api_key` / `routing_embedder_key`）
/// 已经是 [`SecretValue`]，自带脱敏 Debug（`SecretValue(***)`），此处照常透传即可。
///
/// 秘密字段**只透出「配没配」**（`***` / `<none>`）：排障时真正要问的是「这条配置生效了吗」，
/// 而不是「值是什么」。
///
/// ⚠️ **加字段时**：本实现是手写的，新字段不写进来就是**不打印**（不是泄漏）——安全侧失败，
/// 但排障时会少一栏，故新增字段时顺手补一行。
impl std::fmt::Debug for GatewayConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        /// 秘密字段只透出存在性。
        fn presence(v: &Option<String>) -> &'static str {
            if v.is_some() { "***" } else { "<none>" }
        }
        f.debug_struct("GatewayConfig")
            .field("bind", &self.bind)
            .field("tensorzero_config", &self.tensorzero_config)
            .field("request_timeout_secs", &self.request_timeout_secs)
            .field("model_timeout_secs", &self.model_timeout_secs)
            .field("credential_rotation", &self.credential_rotation)
            .field("credential_rotation_file", &self.credential_rotation_file)
            .field("strip_reasoning_history", &self.strip_reasoning_history)
            .field("database_url", &presence(&self.database_url))
            .field("allow_anonymous", &self.allow_anonymous)
            .field("byok_enforce", &self.byok_enforce)
            .field(
                "break_glass_content_approval",
                &self.break_glass_content_approval,
            )
            .field("byok_overrides", &self.byok_overrides)
            .field("tenant_credentials", &self.tenant_credentials)
            .field("budgets", &self.budgets)
            .field("notifiers", &self.notifiers)
            .field("rate_limits", &self.rate_limits)
            .field("redis_url", &presence(&self.redis_url))
            .field("adaptive_rate_limit", &self.adaptive_rate_limit)
            .field("upstream_limits", &self.upstream_limits)
            .field("csp_strict_connect", &self.csp_strict_connect)
            .field("secrets_backend", &self.secrets_backend)
            .field("vault_addr", &self.vault_addr)
            .field("vault_token", &self.vault_token)
            .field("vault_mount", &self.vault_mount)
            .field("vault_prefix", &self.vault_prefix)
            .field("admin_token", &presence(&self.admin_token))
            .field("admin_actor", &self.admin_actor)
            .field("admin_token_auditor", &presence(&self.admin_token_auditor))
            .field(
                "admin_token_operator",
                &presence(&self.admin_token_operator),
            )
            .field(
                "admin_token_superadmin",
                &presence(&self.admin_token_superadmin),
            )
            .field("metrics_enabled", &self.metrics_enabled)
            .field("otlp_endpoint", &self.otlp_endpoint)
            .field("otlp_sample_ratio", &self.otlp_sample_ratio)
            .field("clickhouse_url", &self.clickhouse_url)
            .field("genmedia_gemini_base_url", &self.genmedia_gemini_base_url)
            .field("genmedia_gemini_api_key", &self.genmedia_gemini_api_key)
            .field(
                "genmedia_sensenova_base_url",
                &self.genmedia_sensenova_base_url,
            )
            .field(
                "genmedia_sensenova_api_key",
                &self.genmedia_sensenova_api_key,
            )
            .field(
                "genmedia_seedance_base_url",
                &self.genmedia_seedance_base_url,
            )
            .field("genmedia_seedance_api_key", &self.genmedia_seedance_api_key)
            .field("genmedia_veo_base_url", &self.genmedia_veo_base_url)
            .field("genmedia_veo_api_key", &self.genmedia_veo_api_key)
            .field("genmedia_mimo_base_url", &self.genmedia_mimo_base_url)
            .field("genmedia_mimo_api_key", &self.genmedia_mimo_api_key)
            .field("genmedia_config_path", &self.genmedia_config_path)
            .field("retention_default_tier", &self.retention_default_tier)
            .field("retention_tiers", &self.retention_tiers)
            .field(
                "retention_allow_insecure_http",
                &self.retention_allow_insecure_http,
            )
            .field("mining_optin", &self.mining_optin)
            .field("exact_cache", &self.exact_cache)
            .field("prefix_cache", &self.prefix_cache)
            .field("webui_dir", &self.webui_dir)
            .field("guardrail_policies", &self.guardrail_policies)
            .field("routing_policies", &self.routing_policies)
            .field("routing_embedder_endpoint", &self.routing_embedder_endpoint)
            .field("routing_embedder_model", &self.routing_embedder_model)
            .field("routing_embedder_key", &self.routing_embedder_key)
            .field("routing_embedder_cache", &self.routing_embedder_cache)
            .field("max_concurrency", &self.max_concurrency)
            .field("stream_idle_timeout_secs", &self.stream_idle_timeout_secs)
            .field("stream_max_duration_secs", &self.stream_max_duration_secs)
            .field("retention_stream_byte_cap", &self.retention_stream_byte_cap)
            .field("max_request_bytes", &self.max_request_bytes)
            .field("auth_cache_ttl_secs", &self.auth_cache_ttl_secs)
            .finish()
    }
}

fn default_bind() -> String {
    "0.0.0.0:9999".to_string()
}

fn default_true() -> bool {
    true
}

fn default_sample_ratio() -> f64 {
    1.0
}

fn default_request_timeout_secs() -> u64 {
    120
}

/// 清洗 `request_timeout_secs`：`0` 会让 tower [`TimeoutLayer`](tower_http::timeout::TimeoutLayer) 以 0 秒
/// 预算即时超时——每个请求秒挂（砖网关），且无「关闭超时」语义，视为非法 → 回退默认（正值原样）。与同文件
/// [`clamp_auth_cache_ttl_secs`] / [`parse_max_concurrency`] 的「非法→默认」纪律一致（审计 FINDING-33）。
fn sanitize_request_timeout_secs(n: u64) -> u64 {
    if n == 0 {
        default_request_timeout_secs()
    } else {
        n
    }
}

fn default_max_concurrency() -> usize {
    1024
}

fn default_stream_idle_timeout_secs() -> u64 {
    300
}

fn default_stream_max_duration_secs() -> u64 {
    0 // 关闭：默认不设总时长上限，避免误杀正常长流；按需经 env 开启一个宽松兜底
}

fn default_retention_stream_byte_cap() -> usize {
    8 * 1024 * 1024 // 8 MiB：远超常规响应（<<1 MiB），只拦无界涓流的内存放大
}

fn default_max_request_bytes() -> usize {
    2 * 1024 * 1024 // 2 MiB = axum-core `DEFAULT_LIMIT`：显式化但与现行隐式默认同值（零行为变化）
}

fn default_auth_cache_ttl_secs() -> u64 {
    30
}

/// 鉴权缓存 TTL 上界（秒）：24h。任何真实「撤销传播窗口」都远短于此——超出即误配。
/// 也远低于 moka `time_to_live` 的 1000 年硬上限（`assert!` panic），故顺带堵 codex 复核 #155 的启动 panic。
const MAX_AUTH_CACHE_TTL_SECS: u64 = 86_400;

/// 把鉴权缓存 TTL 夹到 `[1, MAX_AUTH_CACHE_TTL_SECS]`，越界回退默认 30 并告警（codex 复核 #155）：
/// `0` 会让缓存即时过期→每请求打库放大；**极大值**（如 `999999999999`）通过朴素 `>0` 校验后传给
/// `moka::Cache::time_to_live` 会触发「longer than 1000 years」assert panic、网关启动崩溃——两者都属
/// 「非法值」，统一回退默认（兑现字段文档承诺的「非法→默认」契约），不让误配把网关打挂。
fn clamp_auth_cache_ttl_secs(v: u64) -> u64 {
    if (1..=MAX_AUTH_CACHE_TTL_SECS).contains(&v) {
        v
    } else {
        eprintln!(
            "[fflocore-config] 警告：FFLOCORE_AUTH_CACHE_TTL_SECS={v} 越界（须 1..={MAX_AUTH_CACHE_TTL_SECS}），回退默认 {}",
            default_auth_cache_ttl_secs()
        );
        default_auth_cache_ttl_secs()
    }
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            bind: default_bind(),
            tensorzero_config: None,
            request_timeout_secs: default_request_timeout_secs(),
            model_timeout_secs: HashMap::new(),
            credential_rotation: HashMap::new(),
            credential_rotation_file: None,
            strip_reasoning_history: false,
            database_url: None,
            external_origin: None,
            allow_anonymous: false,
            byok_enforce: false,
            break_glass_content_approval: false,
            byok_overrides: None,
            tenant_credentials: None,
            budgets: None,
            notifiers: None,
            rate_limits: None,
            redis_url: None,
            adaptive_rate_limit: false,
            upstream_limits: None,
            csp_strict_connect: false,
            secrets_backend: None,
            vault_addr: None,
            vault_token: None,
            vault_mount: None,
            vault_prefix: None,
            admin_token: None,
            admin_actor: None,
            admin_token_auditor: None,
            admin_token_operator: None,
            admin_token_superadmin: None,
            metrics_enabled: true,
            otlp_endpoint: None,
            otlp_sample_ratio: 1.0,
            clickhouse_url: None,
            s3_endpoint: None,
            s3_bucket: None,
            s3_access_key: None,
            s3_secret_key: None,
            s3_region: None,
            genmedia_gemini_base_url: None,
            genmedia_gemini_api_key: None,
            genmedia_sensenova_base_url: None,
            genmedia_sensenova_api_key: None,
            genmedia_seedance_base_url: None,
            genmedia_seedance_api_key: None,
            genmedia_veo_base_url: None,
            genmedia_veo_api_key: None,
            genmedia_mimo_base_url: None,
            genmedia_mimo_api_key: None,
            genmedia_config_path: None,
            retention_default_tier: None,
            retention_tiers: None,
            retention_allow_insecure_http: false,
            mining_optin: None,
            exact_cache: None,
            prefix_cache: None,
            webui_dir: None,
            guardrail_policies: None,
            routing_policies: None,
            routing_embedder_endpoint: None,
            routing_embedder_model: None,
            routing_embedder_key: None,
            routing_embedder_cache: None,
            max_concurrency: default_max_concurrency(),
            stream_idle_timeout_secs: default_stream_idle_timeout_secs(),
            stream_max_duration_secs: default_stream_max_duration_secs(),
            retention_stream_byte_cap: default_retention_stream_byte_cap(),
            max_request_bytes: default_max_request_bytes(),
            auth_cache_ttl_secs: default_auth_cache_ttl_secs(),
        }
    }
}

/// 解析 `FFLOCORE_METRICS_ENABLED`（审计 R13/F35）：三态——识别 truthy(1/true/yes/on) → 开、
/// falsy(false/0/no/off) → 关、**无法识别 → 按默认开 + 告警**（此前是 deny-list：任意非法值静默保持开启，
/// 想关却拼错的运营方不知情）。`from_env` 在 tracing subscriber 安装前运行，故用 `eprintln!`（subscriber
/// 前也可见，零新依赖）。
fn parse_metrics_enabled(raw: &str) -> bool {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => true,
        "false" | "0" | "no" | "off" => false,
        _ => {
            eprintln!(
                "[fflocore-config] 警告：FFLOCORE_METRICS_ENABLED={raw:?} 取值无法识别，按默认【开启】处理；\
                 如需关闭 /metrics 请用 false/0/no/off（审计 F35）"
            );
            true
        }
    }
}

/// 解析 `FFLOCORE_MAX_CONCURRENCY`（审计 R7/F15）：须为 ≥1 的整数；`0`/非法值**回退默认并告警**
/// （遵 F35/F36 教训不静默）——并发上限是 DoS 界限，不提供"不设限"逃逸口（想放宽就填大数）。
fn parse_max_concurrency(raw: &str) -> usize {
    match raw.trim().parse::<usize>() {
        Ok(n) if n >= 1 => n,
        _ => {
            eprintln!(
                "[fflocore-config] 警告：FFLOCORE_MAX_CONCURRENCY={raw:?} 非法（须 ≥1 整数），\
                 回退默认 {}（审计 R7/F15）",
                default_max_concurrency()
            );
            default_max_concurrency()
        }
    }
}

/// 清洗 `FFLOCORE_MAX_REQUEST_BYTES`：`0` / 非法值回退默认并告警。**无"不设限"档**——无界入站 body 正是
/// DoS（FINDING-19）本身；需更大 body 的部署应显式给出字节数。与 [`parse_max_concurrency`] 同纪律。
fn parse_max_request_bytes(raw: &str) -> usize {
    match raw.trim().parse::<usize>() {
        Ok(n) if n >= 1 => n,
        _ => {
            eprintln!(
                "[fflocore-config] 警告：FFLOCORE_MAX_REQUEST_BYTES={raw:?} 非法（须 ≥1 整数字节数），\
                 回退默认 {}（审计 FINDING-19/B7）",
                default_max_request_bytes()
            );
            default_max_request_bytes()
        }
    }
}

/// 解析可为 `0`（=关闭/不设限）的数值 env：非法值回退默认并告警（遵 F35/F36 教训不静默）。
fn parse_env_number<T: std::str::FromStr + std::fmt::Display + Copy>(
    name: &str,
    raw: &str,
    default: T,
) -> T {
    match raw.trim().parse::<T>() {
        Ok(n) => n,
        Err(_) => {
            eprintln!("[fflocore-config] 警告：{name}={raw:?} 无法解析为整数，回退默认 {default}");
            default
        }
    }
}

/// 解析 `FFLOCORE_MODEL_TIMEOUT_SECS` 形如 `"model-a=300,model-b=600"` → `{model: secs}`。
/// 容错：跳过缺 `=` / 非数 / 空键的畸形项（不 fail-fast，宽进；模型别名不含 `=`/`,`）。
/// 审计 R13/F36：被跳过的畸形项此前**静默**丢弃（拼错分隔符 → 该模型悄悄回落全局超时）；现对每个跳过项
/// 经 `eprintln!` 告警（subscriber 前可见、零依赖），让 typo 可见。空段（尾随逗号）仍静默容忍。
fn parse_model_timeouts(raw: &str) -> HashMap<String, u64> {
    raw.split(',')
        .filter_map(|kv| {
            if kv.trim().is_empty() {
                return None; // 容忍尾随逗号 / 空段，不告警
            }
            let Some((k, v)) = kv.split_once('=') else {
                eprintln!(
                    "[fflocore-config] 警告：FFLOCORE_MODEL_TIMEOUT_SECS 条目 {kv:?} 缺 '='，已跳过（审计 F36）"
                );
                return None;
            };
            let k = k.trim();
            if k.is_empty() {
                eprintln!(
                    "[fflocore-config] 警告：FFLOCORE_MODEL_TIMEOUT_SECS 条目 {kv:?} 键为空，已跳过（审计 F36）"
                );
                return None;
            }
            match v.trim().parse::<u64>() {
                Ok(secs) => Some((k.to_string(), secs)),
                Err(_) => {
                    eprintln!(
                        "[fflocore-config] 警告：FFLOCORE_MODEL_TIMEOUT_SECS 条目 {kv:?} 秒数非法，已跳过（审计 F36）"
                    );
                    None
                }
            }
        })
        .collect()
}

/// 解析 `FFLOCORE_CREDENTIAL_ROTATION` 形如 `"base=slotA|slotB,base2=slotC|slotD"` → `{base: [成员…]}`。
/// 容错同 [`parse_model_timeouts`]：跳过缺 `=`/空键/成员不足 2 的畸形项并 `eprintln!` 告警（凭证 slot 名
/// 字符集为 `[a-z0-9_]`，不含任一分隔符）。成员**保留重复与顺序**——重复出现 = 粗粒度加权，顺序即轮询序。
/// 池间独立性校验（独立审查发现）：某池成员引用了**另一池的 base**（base 是被逐请求覆写的槽，写后读
/// 会令行为随池执行序漂移、跨副本/重启不可复现）→ 丢弃引用方并告警；成员引用池自身 base 合法且推荐。
fn parse_credential_rotation(raw: &str) -> HashMap<String, Vec<String>> {
    let mut pools = parse_credential_rotation_entries(raw);
    let bases: std::collections::HashSet<String> = pools.keys().cloned().collect();
    let offenders: Vec<String> = pools
        .iter()
        .filter(|(base, members)| members.iter().any(|m| m != *base && bases.contains(m)))
        .map(|(base, _)| base.clone())
        .collect();
    for base in offenders {
        eprintln!(
            "[fflocore-config] 警告：FFLOCORE_CREDENTIAL_ROTATION 池 {base:?} 的成员引用了另一池的 base（写后读、行为随池序漂移），该池已跳过"
        );
        pools.remove(&base);
    }
    pools
}

/// [`parse_credential_rotation`] 的逐条解析层（不含池间校验）。
fn parse_credential_rotation_entries(raw: &str) -> HashMap<String, Vec<String>> {
    raw.split(',')
        .filter_map(|kv| {
            if kv.trim().is_empty() {
                return None; // 容忍尾随逗号 / 空段，不告警
            }
            let Some((base, members)) = kv.split_once('=') else {
                eprintln!(
                    "[fflocore-config] 警告：FFLOCORE_CREDENTIAL_ROTATION 条目 {kv:?} 缺 '='，已跳过"
                );
                return None;
            };
            let base = base.trim();
            if base.is_empty() {
                eprintln!(
                    "[fflocore-config] 警告：FFLOCORE_CREDENTIAL_ROTATION 条目 {kv:?} 键为空，已跳过"
                );
                return None;
            }
            let members: Vec<String> = members
                .split('|')
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .map(str::to_string)
                .collect();
            if members.len() < 2 {
                eprintln!(
                    "[fflocore-config] 警告：FFLOCORE_CREDENTIAL_ROTATION 条目 {kv:?} 成员不足 2、无轮换意义，已跳过"
                );
                return None;
            }
            Some((base.to_string(), members))
        })
        .collect()
}

/// **控制台可写**轮换池文件（`FFLOCORE_CREDENTIAL_ROTATION_FILE`）的根结构：单张 `[rotation]` 表，
/// 键 = 池 base（slot 名恒为 bare-key 安全的 `[a-z0-9_]`），值 = 成员槽有序表。
/// `rotation` 缺省 = 空文件（合法，表示「暂无池」）；`deny_unknown_fields` 挡表名写错（`[rotations]`
/// 这类 typo 会让整份池静默失效）。
///
/// 为什么用键表而非 `[[rotation_pool]]` 数组表：控制台写侧要**全量重写**池集，数组表整体替换会连带
/// 吃掉挂在首个表头上的运维注释（toml_edit 把表头前的注释算作该表的 decor）；键表可原地增删键、
/// 表头与其注释一个字节都不动。
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RotationPoolFile {
    #[serde(default)]
    rotation: HashMap<String, Vec<String>>,
}

/// 校验凭证 slot 名：非空 + 仅 `[a-z0-9_]`（与 `dynamic::<slot>` 约定一致，挡 TOML 键注入 / 怪字符）。
fn valid_slot_name(slot: &str) -> bool {
    !slot.is_empty()
        && slot
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// 解析**控制台可写**的轮换池文件（`FFLOCORE_CREDENTIAL_ROTATION_FILE`）：
///
/// ```toml
/// [rotation]
/// sensenova_api_key = ["sensenova_api_key", "sensenova2_api_key"]
/// ```
///
/// 容错口径与 inline env 版 [`parse_credential_rotation`] **故意相反**：env 是运维手写的一行串，畸形项
/// 跳过 + 告警即可；本文件是池的**唯一真源**且由控制台生成，任何畸形都意味着「以为配了、其实没生效」，
/// 故一律 `Err` → bootstrap fail-fast（P0-4：配置坏不静默降级）。
///
/// 校验项：slot 名合法 · 成员 ≥2（不足 2 无轮换意义）· 成员不得引用**另一池的 base**
/// （base 是被逐请求覆写的槽，写后读会令行为随池执行序漂移、跨副本/重启不可复现）。
/// base 天然不重复（TOML 表键重复本就是语法错，由上面的解析层拦下）。
pub fn parse_credential_rotation_toml(raw: &str) -> Result<HashMap<String, Vec<String>>, String> {
    let parsed: RotationPoolFile = toml::from_str(raw).map_err(|e| redact_toml_error(raw, &e))?;
    for (base, members) in &parsed.rotation {
        if !valid_slot_name(base) {
            return Err(format!("池 base {base:?} 非法（须非空且仅 [a-z0-9_]）"));
        }
        if members.len() < 2 {
            return Err(format!(
                "池 {base:?} 成员不足 2，无轮换意义（要停用该池请整条删掉）"
            ));
        }
        for m in members {
            if !valid_slot_name(m) {
                return Err(format!(
                    "池 {base:?} 的成员 {m:?} 非法（须非空且仅 [a-z0-9_]）"
                ));
            }
            if m != base && parsed.rotation.contains_key(m) {
                return Err(format!(
                    "池 {base:?} 的成员 {m:?} 是另一池的 base（写后读、行为随池序漂移）"
                ));
            }
        }
    }
    Ok(parsed.rotation)
}

/// 轮换池文件的空模板（自动初始化时写入）：只有注释，无池 = 不轮换（与未配文件同行为）。
const CREDENTIAL_ROTATION_TEMPLATE: &str = "\
# 凭证轮换池（同 provider 多账号负载均衡）——控制台「凭证」页可直接编辑本文件，改完即时生效、无需重启。
# 键 = 池 base（模型 provider 条目 `dynamic::<base>` 引用的那个槽），值 = 逐请求轮询的成员槽表。
# 成员须 >= 2；含 base 自身 base 那把 key 才参与轮转；同一槽重复出现 = 粗粒度加权。
# 例：
#   sensenova_api_key = [\"sensenova_api_key\", \"sensenova2_api_key\"]

[rotation]
";

/// 从 TOML 文件加载轮换池（`FFLOCORE_CREDENTIAL_ROTATION_FILE`）。读不到 / 解析失败 / 校验不过 →
/// `Err(String)`，由调用方 fail-fast（配了池文件即必须可解析，静默空池会让负载均衡无声消失）。
pub fn load_credential_rotation_file(path: &Path) -> Result<HashMap<String, Vec<String>>, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("读取轮换池文件失败 {}: {e}", path.display()))?;
    parse_credential_rotation_toml(&raw)
        .map_err(|m| format!("解析轮换池文件失败 {}: {m}", path.display()))
}

/// 轮换池文件不存在时初始化为**带格式注释的空模板**（父目录连带创建），已存在则原样不动。
/// 同 [`init_empty_tenant_credentials`] 的理由：它是**控制台代管**的存储而非运维手写策略文件，
/// 全新起栈必然尚无此文件——缺失是常态不是 typo。不设 0600（内容仅槽名，无密钥）。
pub fn init_empty_credential_rotation(path: &Path) -> Result<(), String> {
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
        && !dir.exists()
    {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("创建轮换池文件目录失败 {}: {e}", dir.display()))?;
    }
    // create_new 防 TOCTOU：并发起两个网关时绝不清空对方已写的池；已存在视为成功。
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(mut f) => {
            use std::io::Write;
            f.write_all(CREDENTIAL_ROTATION_TEMPLATE.as_bytes())
                .map_err(|e| format!("写入轮换池模板失败 {}: {e}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(format!("初始化轮换池文件失败 {}: {e}", path.display())),
    }
}

/// 解析布尔型 env：`1`/`true`/`on`/`yes`（大小写不敏感）→ true，其余 → false。
fn parse_bool_flag(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "on" | "yes"
    )
}

/// 把 `toml` 解析错误脱敏为「行:列 + 通用类别」——**绝不回显源 TOML 内容**。
/// 出错行常含 `secret = "..."` / `url = "...?key=TOKEN"` 等主鉴权凭证；`toml` 的 `Display`（`{e}`）
/// 会把整行源码贴进错误（启动 fail-fast panic → 凭证入日志）。本函数只取 `span()` 的行列号，
/// 运维据此定位、内容不外泄；保留 fail-fast（调用方仍据 `Err` 拒绝启动）。grok 复核 P3①。
fn redact_toml_error(raw: &str, err: &toml::de::Error) -> String {
    match err.span() {
        Some(span) => {
            // 用**字节切片**计行列：`span` 是字节偏移，`str` 切片若落在多字节字符（CJK 等）中间会
            // panic——脱敏函数跑在 fail-fast 路径上、绝不能自爆。字节运算无字符边界要求、恒安全。
            let start = span.start.min(raw.len());
            let head = &raw.as_bytes()[..start];
            let line = head.iter().filter(|&&b| b == b'\n').count() + 1;
            let col = head.iter().rev().take_while(|&&b| b != b'\n').count() + 1;
            format!("第 {line} 行第 {col} 列附近语法或结构错误（内容已脱敏，未回显）")
        }
        None => "语法或结构错误（内容已脱敏，未回显）".to_string(),
    }
}

/// 从 TOML 文件加载租户凭证（P2a.3）。读不到 / 解析失败 → `Err(String)`，由调用方 fail-fast。
/// `fflocore-config` 保持 kernel-free：返回中立 [`TenantCredentials`]（`SecretValue`），
/// 包成 `ClientSecretString` 的活在 gateway/L0 边界做。
pub fn load_tenant_credentials(path: &Path) -> Result<TenantCredentials, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("读取租户凭证文件失败 {}: {e}", path.display()))?;
    toml::from_str(&raw).map_err(|e| {
        format!(
            "解析租户凭证 TOML 失败 {}: {}",
            path.display(),
            redact_toml_error(&raw, &e)
        )
    })
}

/// 凭证文件不存在时初始化空文件（父目录连带创建；unix 下新目录 0700、文件 0600），
/// 已存在则原样不动、内容不碰。
///
/// 为什么只有凭证 loader 配自动初始化、budgets/routing 等不配：那些是运维**手写**的策略文件，
/// 路径配了但文件缺失多半是 typo，fail-fast 正确；而凭证文件是**控制台代管**的存储，
/// `.env.example` 默认即指向它，全新起栈必然尚无此文件——缺失是常态不是错误
/// （否则按模板起栈直接 boot panic，codex P2，PR#134）。解析失败仍由 load 侧 fail-fast。
pub fn init_empty_tenant_credentials(path: &Path) -> Result<(), String> {
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
        && !dir.exists()
    {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("创建凭证目录失败 {}: {e}", dir.display()))?;
        // 密钥目录收紧属主独占；仅对我们新建的目录设置,不动既有目录的权限。
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
    }
    // create_new 防 TOCTOU：并发起两个网关时绝不清空对方已写的内容;已存在视为成功。
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(_f) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(format!("初始化空凭证文件失败 {}: {e}", path.display())),
    }
}

/// 顶层 TOML 包装（`[[budget]]` 列表）。
#[derive(Debug, Deserialize)]
struct BudgetsFile {
    #[serde(default)]
    budget: Vec<policy::BudgetSeed>,
}

/// 从 TOML 文件加载预算播种项（P2b.2）。读不到 / 解析失败 → `Err(String)`，调用方 fail-fast。
pub fn load_budgets(path: &Path) -> Result<Vec<policy::BudgetSeed>, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("读取预算文件失败 {}: {e}", path.display()))?;
    let parsed: BudgetsFile = toml::from_str(&raw).map_err(|e| {
        format!(
            "解析预算 TOML 失败 {}: {}",
            path.display(),
            redact_toml_error(&raw, &e)
        )
    })?;
    Ok(parsed.budget)
}

/// 顶层 TOML 包装（`[[notifier]]` 列表）。
#[derive(Debug, Deserialize)]
struct NotifiersFile {
    #[serde(default)]
    notifier: Vec<policy::NotifierSeed>,
}

/// 从 TOML 文件加载告警出口（P2b.6）。读不到 / 解析失败（含未知 flavor）→ `Err`，调用方 fail-fast。
pub fn load_notifiers(path: &Path) -> Result<Vec<policy::NotifierSeed>, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("读取告警出口文件失败 {}: {e}", path.display()))?;
    let parsed: NotifiersFile = toml::from_str(&raw).map_err(|e| {
        format!(
            "解析告警出口 TOML 失败 {}: {}",
            path.display(),
            redact_toml_error(&raw, &e)
        )
    })?;
    Ok(parsed.notifier)
}

/// 顶层 TOML 包装（`[[rate_limit]]` 列表）。
#[derive(Debug, Deserialize)]
struct RateLimitsFile {
    #[serde(default)]
    rate_limit: Vec<policy::RateLimitSeed>,
}

/// 从 TOML 文件加载限流播种项（P2b.3）。读不到 / 解析失败 → `Err(String)`，调用方 fail-fast。
pub fn load_rate_limits(path: &Path) -> Result<Vec<policy::RateLimitSeed>, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("读取限流文件失败 {}: {e}", path.display()))?;
    let parsed: RateLimitsFile = toml::from_str(&raw).map_err(|e| {
        format!(
            "解析限流 TOML 失败 {}: {}",
            path.display(),
            redact_toml_error(&raw, &e)
        )
    })?;
    Ok(parsed.rate_limit)
}

/// 顶层 TOML 包装（`[[upstream_rate_limit]]` 列表）。
#[derive(Debug, Deserialize)]
struct UpstreamLimitsFile {
    #[serde(default)]
    upstream_rate_limit: Vec<policy::UpstreamRateLimitSeed>,
}

/// 从 TOML 文件加载上游 provider 静态 RPM 额度（ADR 0018 Layer C''）。读不到 / 解析失败 → `Err(String)`，
/// 调用方 fail-fast。
///
/// 除 TOML 形态外还做两项**语义**校验（同属「配了即必须对」的 fail-fast 契约——静默吃掉这两种写错，
/// 后果分别是「整个 provider 被永久锁死」和「以为限了 40 实际按另一条生效」，都是无声的）：
/// - `rpm = 0` → 拒：0 意味着该 provider 一发都发不出去，几乎必是手滑（真要停用请从 routing 摘链）。
/// - 同一 provider 重复声明 → 拒：哪条生效取决于装载顺序，无声歧义。
pub fn load_upstream_limits(path: &Path) -> Result<Vec<policy::UpstreamRateLimitSeed>, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("读取上游限速文件失败 {}: {e}", path.display()))?;
    let parsed: UpstreamLimitsFile = toml::from_str(&raw).map_err(|e| {
        format!(
            "解析上游限速 TOML 失败 {}: {}",
            path.display(),
            redact_toml_error(&raw, &e)
        )
    })?;
    let mut seen = std::collections::HashSet::new();
    for s in &parsed.upstream_rate_limit {
        if s.rpm == 0 {
            return Err(format!(
                "上游限速 {}: provider `{}` 的 rpm = 0（该 provider 将一发都发不出去）；\
                 要停用某 provider 请从模型的 routing 链上摘掉它，而非配 0",
                path.display(),
                s.provider
            ));
        }
        if !seen.insert(s.provider.as_str()) {
            return Err(format!(
                "上游限速 {}: provider `{}` 重复声明（哪条生效取决于装载顺序，歧义）；请合并成一条",
                path.display(),
                s.provider
            ));
        }
    }
    Ok(parsed.upstream_rate_limit)
}

/// 顶层 TOML 包装（`[[retention_tier]]` 列表）。
#[derive(Debug, Deserialize)]
struct RetentionTiersFile {
    #[serde(default)]
    retention_tier: Vec<policy::RetentionTierSeed>,
}

/// 从 TOML 文件加载 per-org 留存档位覆盖（P3b.2）。读不到 / 解析失败 → `Err(String)`，调用方 fail-fast。
/// 档位字符串本身的合法性（off/metadata/full）由 gateway bootstrap 经 `RetentionTier::parse` 校验。
/// 同一 org_id 重复声明 → 拒（同 [`load_upstream_limits`]：哪条生效取决于装载顺序，且与
/// 「管理面只改首个匹配行」叠加会产生「改了 A 行、boot 取 B 行」的静默回退——审计 run-1）。
pub fn load_retention_tiers(path: &Path) -> Result<Vec<policy::RetentionTierSeed>, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("读取留存档位文件失败 {}: {e}", path.display()))?;
    let parsed: RetentionTiersFile = toml::from_str(&raw).map_err(|e| {
        format!(
            "解析留存档位 TOML 失败 {}: {}",
            path.display(),
            redact_toml_error(&raw, &e)
        )
    })?;
    let mut seen = std::collections::HashSet::new();
    for s in &parsed.retention_tier {
        if !seen.insert(s.org_id.as_str()) {
            return Err(format!(
                "留存档位 {}: org_id `{}` 重复声明（哪条生效取决于装载顺序，歧义）；请合并成一条",
                path.display(),
                s.org_id
            ));
        }
    }
    Ok(parsed.retention_tier)
}

/// 顶层 TOML 包装（`[[mining_optin]]` 列表）。
#[derive(Debug, Deserialize)]
struct MiningOptInFile {
    #[serde(default)]
    mining_optin: Vec<policy::MiningOptInSeed>,
}

/// 从 TOML 文件加载 per-org P5 挖掘 opt-in 授权（P5.2a）。读不到 / 解析失败 → `Err(String)`，调用方 fail-fast。
/// 文件含 `[[mining_optin]] org_id = "..."` 列表；gateway bootstrap 据此建 `MiningOptInPolicy`。
/// 同一 org_id 重复声明 → 拒（boot 建的是 HashSet、重复行互相吞并；叠加「管理面 opt-out 只删首个匹配行」
/// 会复活被撤销的导出授权——审计 run-1，先例 [`load_upstream_limits`]）。
pub fn load_mining_optin(path: &Path) -> Result<Vec<policy::MiningOptInSeed>, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("读取 P5 挖掘 opt-in 文件失败 {}: {e}", path.display()))?;
    let parsed: MiningOptInFile = toml::from_str(&raw).map_err(|e| {
        format!(
            "解析 P5 挖掘 opt-in TOML 失败 {}: {}",
            path.display(),
            redact_toml_error(&raw, &e)
        )
    })?;
    let mut seen = std::collections::HashSet::new();
    for s in &parsed.mining_optin {
        if !seen.insert(s.org_id.as_str()) {
            return Err(format!(
                "P5 挖掘 opt-in {}: org_id `{}` 重复声明（boot 侧 HashSet 取并集，歧义）；请合并成一条",
                path.display(),
                s.org_id
            ));
        }
    }
    Ok(parsed.mining_optin)
}

/// L0 精确指纹缓存默认 TTL（秒）：缺 `ttl_secs` 时取此值（1h）。确定性请求（temperature==0）响应仅依赖
/// 精确输入 + 模型，无时间相关性；TTL 仅为兜底「模型升级后不无限服务旧响应」，故取较长值。
pub const DEFAULT_EXACT_CACHE_TTL_SECS: u64 = 3600;

/// L0 精确指纹缓存生效配置（ADR 0019 D2）：opt-in org 集 + 缓存条目 TTL。
#[derive(Debug, Clone)]
pub struct ExactCacheSettings {
    /// 缓存条目存活秒数（写回时 `SET ... EX ttl_secs`）。
    pub ttl_secs: u64,
    /// 显式 opt-in L0 缓存的 org_id 集（其它 org 零行为变更）。
    pub orgs: Vec<String>,
}

/// 顶层 TOML 包装（顶层 `ttl_secs` + `[[exact_cache]]` org 列表）。
#[derive(Debug, Deserialize)]
struct ExactCacheFile {
    #[serde(default)]
    ttl_secs: Option<u64>,
    #[serde(default)]
    exact_cache: Vec<policy::ExactCacheSeed>,
}

/// 从 TOML 文件加载 per-org L0 精确指纹缓存 opt-in（ADR 0019 D2）。读不到 / 解析失败 → `Err(String)`，
/// 调用方 fail-fast。文件形如：`ttl_secs = 3600` + `[[exact_cache]] org_id = "FFLO"` 列表。
/// 缺 `ttl_secs` → 回退 [`DEFAULT_EXACT_CACHE_TTL_SECS`]。
pub fn load_exact_cache(path: &Path) -> Result<ExactCacheSettings, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("读取 L0 精确缓存文件失败 {}: {e}", path.display()))?;
    let parsed: ExactCacheFile = toml::from_str(&raw).map_err(|e| {
        format!(
            "解析 L0 精确缓存 TOML 失败 {}: {}",
            path.display(),
            redact_toml_error(&raw, &e)
        )
    })?;
    Ok(ExactCacheSettings {
        ttl_secs: parsed.ttl_secs.unwrap_or(DEFAULT_EXACT_CACHE_TTL_SECS),
        orgs: parsed.exact_cache.into_iter().map(|s| s.org_id).collect(),
    })
}

/// L1 provider 前缀缓存生效配置（ADR 0019 D3）：opt-in org 集（其它 org 零行为变更）。
/// 无 TTL/Redis 字段——前缀缓存生命周期由 provider 侧管（Anthropic ephemeral 默认 5m），FFLOCore仅注入控制。
#[derive(Debug, Clone)]
pub struct PrefixCacheSettings {
    /// 显式 opt-in L1 前缀缓存编排的 org_id 集。
    pub orgs: Vec<String>,
}

/// 顶层 TOML 包装（`[[prefix_cache]]` org 列表）。
#[derive(Debug, Deserialize)]
struct PrefixCacheFile {
    #[serde(default)]
    prefix_cache: Vec<policy::PrefixCacheSeed>,
}

/// 从 TOML 文件加载 per-org L1 前缀缓存 opt-in（ADR 0019 D3）。读不到 / 解析失败 → `Err(String)`，
/// 调用方 fail-fast。文件形如：`[[prefix_cache]] org_id = "FFLO"` 列表。
pub fn load_prefix_cache(path: &Path) -> Result<PrefixCacheSettings, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("读取 L1 前缀缓存文件失败 {}: {e}", path.display()))?;
    let parsed: PrefixCacheFile = toml::from_str(&raw).map_err(|e| {
        format!(
            "解析 L1 前缀缓存 TOML 失败 {}: {}",
            path.display(),
            redact_toml_error(&raw, &e)
        )
    })?;
    Ok(PrefixCacheSettings {
        orgs: parsed.prefix_cache.into_iter().map(|s| s.org_id).collect(),
    })
}

/// 顶层 TOML 包装（`[[byok_override]]` 列表）。
#[derive(Debug, Deserialize)]
struct ByokOverridesFile {
    #[serde(default)]
    byok_override: Vec<policy::ByokOverrideSeed>,
}

/// 从 TOML 文件加载 per-org BYOK 覆盖（v2）。读不到 / 解析失败 → `Err(String)`，调用方 fail-fast。
/// 文件含 `[[byok_override]] org_id = "…" mode = "enforce"|"exempt"` 列表；gateway bootstrap 据此建
/// `ByokOverridePolicy`。非法 mode 串 → serde 解析失败（fail-fast，绝不静默丢覆盖）。
/// 同一 org_id 重复声明 → 拒：boot 侧 HashMap 取「后行胜」，叠加「管理面只改首个匹配行」会让
/// enforce/exempt 在重启后静默回退（审计 run-1，先例 [`load_upstream_limits`]）。
pub fn load_byok_overrides(path: &Path) -> Result<Vec<policy::ByokOverrideSeed>, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("读取 BYOK 覆盖文件失败 {}: {e}", path.display()))?;
    let parsed: ByokOverridesFile = toml::from_str(&raw).map_err(|e| {
        format!(
            "解析 BYOK 覆盖 TOML 失败 {}: {}",
            path.display(),
            redact_toml_error(&raw, &e)
        )
    })?;
    let mut seen = std::collections::HashSet::new();
    for s in &parsed.byok_override {
        if !seen.insert(s.org_id.as_str()) {
            return Err(format!(
                "BYOK 覆盖 {}: org_id `{}` 重复声明（哪条生效取决于装载顺序，歧义）；请合并成一条",
                path.display(),
                s.org_id
            ));
        }
    }
    Ok(parsed.byok_override)
}

/// 单家 genmedia 平台级上游可写配置项（L2a/L2b）：`api_key` / `base_url` / `models` 均可选——缺字段回退
/// env / bootstrap 默认。`api_key` 经 [`SecretValue`]（`Debug` 脱敏、`serde(transparent)` 从明文串反序列化）。
#[derive(Debug, Default, Deserialize)]
pub struct GenMediaUpstreamEntry {
    #[serde(default)]
    pub api_key: Option<SecretValue>,
    #[serde(default)]
    pub base_url: Option<String>,
    /// 该家上游的模型白名单（L2b：出编译期）。`None` / 空数组 → 回退编译期默认 const（向后兼容、现状不变）；
    /// 非空 → **整体替换**该家默认白名单（非追加）。只决定 family 成员，**不动 family→计费口径映射**
    /// （veo 按秒 / seedance 按 token 等仍由 ingress 硬编码）——故配错最多致 provider 不匹配（请求失败），绝不错计费。
    #[serde(default)]
    pub models: Option<Vec<String>>,
}

/// genmedia 平台级上游配置文件（`FFLOCORE_GENMEDIA_CONFIG` 指向，L2a 运行时可写）。五家上游各一表
/// （`[gemini]`/`[sensenova]`/`[seedance]`/`[veo]`/`[mimo]`），每表 `api_key`/`base_url` 可选。控制台
/// `PUT /admin/genmedia/config` 经 `toml_edit` 外科改写此文件 + 热重建 `GenMediaState`。**与 chat 模型探测发现
/// 根本不同**：生成类是固定标的旁路子系统。`sensenova` = 图像 family 第二家（与 `gemini` 并列）。
#[derive(Debug, Default, Deserialize)]
pub struct GenMediaConfigFile {
    #[serde(default)]
    pub gemini: GenMediaUpstreamEntry,
    #[serde(default)]
    pub sensenova: GenMediaUpstreamEntry,
    #[serde(default)]
    pub seedance: GenMediaUpstreamEntry,
    #[serde(default)]
    pub veo: GenMediaUpstreamEntry,
    #[serde(default)]
    pub mimo: GenMediaUpstreamEntry,
}

/// 从 TOML 文件加载 genmedia 平台级上游配置（L2a）。读不到 / 解析失败 → `Err(String)`，调用方据姿态决定
/// fail-fast（boot）或 502（reload）。错误经 [`redact_toml_error`] 脱敏（文件含 `api_key`，绝不回显源 TOML）。
pub fn load_genmedia_config(path: &Path) -> Result<GenMediaConfigFile, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("读取 genmedia 配置文件失败 {}: {e}", path.display()))?;
    toml::from_str(&raw).map_err(|e| {
        format!(
            "解析 genmedia 配置 TOML 失败 {}: {}",
            path.display(),
            redact_toml_error(&raw, &e)
        )
    })
}

/// 顶层 TOML 包装（`[[guardrail_policy]]` 列表）。
#[derive(Debug, Deserialize)]
struct GuardrailPoliciesFile {
    #[serde(default)]
    guardrail_policy: Vec<policy::GuardrailPolicySeed>,
}

/// 从 TOML 文件加载 guardrail 策略（P3④）。读不到 / 解析失败 → `Err(String)`，调用方 fail-fast。
/// 档位字符串本身的合法性（pii_mode / on_failure）由 gateway bootstrap 经 `build_guardrail_policy` 校验。
pub fn load_guardrail_policies(path: &Path) -> Result<Vec<policy::GuardrailPolicySeed>, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("读取 guardrail 策略文件失败 {}: {e}", path.display()))?;
    let parsed: GuardrailPoliciesFile = toml::from_str(&raw).map_err(|e| {
        format!(
            "解析 guardrail 策略 TOML 失败 {}: {}",
            path.display(),
            redact_toml_error(&raw, &e)
        )
    })?;
    Ok(parsed.guardrail_policy)
}

/// 顶层 TOML 包装（`[[routing_policy]]` 列表）。
#[derive(Debug, Deserialize)]
struct RoutingPoliciesFile {
    #[serde(default)]
    routing_policy: Vec<policy::RoutingPolicySeed>,
}

/// 从 TOML 文件加载 L3 条件路由策略（P3③）。读不到 / 解析失败 → `Err(String)`，调用方 fail-fast。
/// `mode` / 条件 `op` / `field` 串的合法性由 gateway bootstrap 经 `build_router` 校验。
pub fn load_routing_policies(path: &Path) -> Result<Vec<policy::RoutingPolicySeed>, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("读取路由策略文件失败 {}: {e}", path.display()))?;
    parse_routing_policies_str(&raw)
        .map_err(|e| format!("解析路由策略 TOML 失败 {}: {e}", path.display()))
}

/// 从 TOML **文本**解析路由策略（无 IO）。控制面 CRUD 端点已持有文件全文时复用，免二次读盘；
/// 解析失败 → `Err`（错误信息已脱敏）。与 [`load_routing_policies`] 共用同一反序列化路径（单一真源）。
/// 同一选择子（org_id 值，无 org_id 视为 `<default>`）重复声明 → 拒：boot/reload 侧 HashMap 取「后行胜」
/// （含默认行覆盖），叠加「管理面只改首个匹配行」会让 off/shadow/live 切换静默失效——审计 run-1，
/// 先例 [`load_upstream_limits`]。
pub fn parse_routing_policies_str(raw: &str) -> Result<Vec<policy::RoutingPolicySeed>, String> {
    let parsed: RoutingPoliciesFile =
        toml::from_str(raw).map_err(|e| redact_toml_error(raw, &e))?;
    let mut seen = std::collections::HashSet::new();
    for s in &parsed.routing_policy {
        let selector = s.org_id.as_deref().unwrap_or("<default>");
        if !seen.insert(selector) {
            return Err(format!(
                "路由策略 org 选择子 `{selector}` 重复声明（哪条生效取决于装载顺序，歧义）；请合并成一条"
            ));
        }
    }
    Ok(parsed.routing_policy)
}

/// 读环境变量、去首尾空白后丢弃空串：缺失或纯空白统一归 `None`
/// （`from_env` 多数可选字段的共用语义，避免逐字段重复 `.ok().filter(...)`）。
fn env_opt(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|s| !s.trim().is_empty())
}

/// 凭证类字段的 **secret-mount 约定**（审计 P0-1：明文凭证迁出 `.env`）：先看 `<KEY>_FILE`——若设了就**读该
/// 文件内容**（`.trim()` 去尾换行；trim 后空 → 视作未配 `None`，同 [`env_opt`] 的空串语义），否则回退读
/// `<KEY>` 明文。让 admin token / DATABASE_URL / S3 / Vault token 等敏感凭证可经 `/run/secrets/`（docker-compose
/// `secrets:` 或 K8s secret 文件挂载）注入，明文不必再驻 `.env` / 进程 environ（`/proc/<pid>/environ` 可读面）。
///
/// **fail-fast**：`<KEY>_FILE` 显式设了却读不到（路径错 / 权限）→ `panic`——boot 期凭证配置错应立刻炸停，
/// 与 `main` 的 bind / tz_config fail-fast 同源；**绝不**静默回退明文或当未配，以免凭证「悄悄消失」误滑入
/// fail-closed（admin 全拒）/ 匿名 passthrough 态。panic 文案只含 `_FILE` 路径与 io 错误，不含任何凭证值。
fn env_opt_or_file(key: &str) -> Option<String> {
    let file_var = format!("{key}_FILE");
    if let Some(path) = env_opt(&file_var) {
        return read_secret_file(&file_var, &path);
    }
    env_opt(key)
}

/// 读 secret 文件、`.trim()` 去尾换行/首尾空白（文件挂载常带尾 `\n`），trim 后空 → `None`（同空 env 语义）。
/// 读失败 → `panic`（见 [`env_opt_or_file`] 的 fail-fast 说明）。抽出为纯函数：可单测文件/trim/空/缺路径四态而
/// 无需改动进程级 env（本 crate 测试不污染全局 env，edition 2024 下 `set_var` 亦不安全）。
fn read_secret_file(file_var: &str, path: &str) -> Option<String> {
    let raw = std::fs::read_to_string(path).unwrap_or_else(|e| {
        panic!("读取 secret 文件失败 {file_var}={path}: {e}（boot fail-fast：勿静默回退明文）")
    });
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// 同 [`env_opt_or_file`]（含 `<KEY>_FILE` secret-mount 约定），但把非空值包进 [`SecretValue`]（凭证类字段，
/// `Debug` 不泄明文）。所有经本助手读入的 env 凭证均自动获得 secret-mount 能力。
fn env_secret(key: &str) -> Option<SecretValue> {
    env_opt_or_file(key).map(SecretValue::new)
}

/// 公开版 [`env_opt_or_file`]（同 `<KEY>_FILE` secret-mount 约定）：供边缘管理端点按需读取一次性凭证，
/// 不必为其在 `GatewayConfig` 加字段（省掉每加一个可选凭证就要改遍全部测试装配点的成本）。
/// 用于低频 admin 动作（如局域网 HTTPS 域名一键同步用的 Cloudflare token）——非启动期核心配置。
pub fn secret_env(key: &str) -> Option<String> {
    env_opt_or_file(key)
}

/// 布尔开关字段：缺失或非真值串回退 `default`（真值集合见 [`parse_bool_flag`]）。
fn env_bool(key: &str, default: bool) -> bool {
    std::env::var(key)
        .ok()
        .map(|s| parse_bool_flag(&s))
        .unwrap_or(default)
}

impl GatewayConfig {
    /// 从环境变量加载（P1.0 最小实现；P2 起支持 TOML 文件 + 热加载）。
    pub fn from_env() -> Self {
        Self {
            bind: std::env::var("FFLOCORE_BIND").unwrap_or_else(|_| default_bind()),
            tensorzero_config: std::env::var("FFLOCORE_TZ_CONFIG").ok(),
            request_timeout_secs: std::env::var("FFLOCORE_REQUEST_TIMEOUT_SECS")
                .ok()
                .and_then(|s| s.parse().ok())
                .map(sanitize_request_timeout_secs) // 0 → 回退默认（0 = 即时超时砖网关，审计 FINDING-33）
                .unwrap_or_else(default_request_timeout_secs),
            model_timeout_secs: std::env::var("FFLOCORE_MODEL_TIMEOUT_SECS")
                .ok()
                .map(|s| parse_model_timeouts(&s))
                .unwrap_or_default(),
            credential_rotation: std::env::var("FFLOCORE_CREDENTIAL_ROTATION")
                .ok()
                .map(|s| parse_credential_rotation(&s))
                .unwrap_or_default(),
            credential_rotation_file: env_opt("FFLOCORE_CREDENTIAL_ROTATION_FILE"),
            strip_reasoning_history: env_bool("FFLOCORE_STRIP_REASONING_HISTORY", false),
            database_url: env_opt_or_file("DATABASE_URL"),
            external_origin: env_opt("FFLOCORE_EXTERNAL_ORIGIN"),
            allow_anonymous: env_bool("FFLOCORE_ALLOW_ANONYMOUS", false),
            byok_enforce: env_bool("FFLOCORE_BYOK_ENFORCE", false),
            break_glass_content_approval: env_bool("FFLOCORE_BREAK_GLASS_CONTENT_APPROVAL", false),
            byok_overrides: env_opt("FFLOCORE_BYOK_OVERRIDES"),
            tenant_credentials: env_opt("FFLOCORE_TENANT_CREDENTIALS"),
            budgets: env_opt("FFLOCORE_BUDGETS"),
            notifiers: env_opt("FFLOCORE_NOTIFIERS"),
            rate_limits: env_opt("FFLOCORE_RATE_LIMITS"),
            redis_url: env_opt_or_file("FFLOCORE_REDIS_URL"),
            adaptive_rate_limit: env_bool("FFLOCORE_ADAPTIVE_RATE_LIMIT", false),
            upstream_limits: env_opt("FFLOCORE_UPSTREAM_LIMITS"),
            csp_strict_connect: env_bool("FFLOCORE_CSP_STRICT_CONNECT", false),
            secrets_backend: env_opt("FFLOCORE_SECRETS_BACKEND"),
            vault_addr: env_opt("FFLOCORE_VAULT_ADDR"),
            vault_token: env_secret("FFLOCORE_VAULT_TOKEN"),
            vault_mount: env_opt("FFLOCORE_VAULT_MOUNT"),
            vault_prefix: env_opt("FFLOCORE_VAULT_PREFIX"),
            admin_token: env_opt_or_file("FFLOCORE_ADMIN_TOKEN"),
            admin_actor: env_opt("FFLOCORE_ADMIN_ACTOR"),
            admin_token_auditor: env_opt_or_file("FFLOCORE_ADMIN_TOKEN_AUDITOR"),
            admin_token_operator: env_opt_or_file("FFLOCORE_ADMIN_TOKEN_OPERATOR"),
            admin_token_superadmin: env_opt_or_file("FFLOCORE_ADMIN_TOKEN_SUPERADMIN"),
            // 默认开；仅显式 false/0/no/off 关。
            metrics_enabled: std::env::var("FFLOCORE_METRICS_ENABLED")
                .ok()
                .map(|s| parse_metrics_enabled(&s))
                .unwrap_or(true),
            otlp_endpoint: env_opt("FFLOCORE_OTLP_ENDPOINT"),
            otlp_sample_ratio: std::env::var("FFLOCORE_OTLP_SAMPLE_RATIO")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(1.0),
            clickhouse_url: env_secret("FFLOCORE_CLICKHOUSE_URL"),
            s3_endpoint: env_opt("FFLOCORE_S3_ENDPOINT"),
            s3_bucket: env_opt("FFLOCORE_S3_BUCKET"),
            s3_access_key: env_opt_or_file("FFLOCORE_S3_ACCESS_KEY"),
            s3_secret_key: env_secret("FFLOCORE_S3_SECRET_KEY"),
            s3_region: env_opt("FFLOCORE_S3_REGION"),
            genmedia_gemini_base_url: env_opt("FFLOCORE_GENMEDIA_GEMINI_BASE_URL"),
            genmedia_gemini_api_key: env_secret("FFLOCORE_GENMEDIA_GEMINI_API_KEY"),
            genmedia_sensenova_base_url: env_opt("FFLOCORE_GENMEDIA_SENSENOVA_BASE_URL"),
            genmedia_sensenova_api_key: env_secret("FFLOCORE_GENMEDIA_SENSENOVA_API_KEY"),
            genmedia_seedance_base_url: env_opt("FFLOCORE_GENMEDIA_SEEDANCE_BASE_URL"),
            genmedia_seedance_api_key: env_secret("FFLOCORE_GENMEDIA_SEEDANCE_API_KEY"),
            genmedia_veo_base_url: env_opt("FFLOCORE_GENMEDIA_VEO_BASE_URL"),
            genmedia_veo_api_key: env_secret("FFLOCORE_GENMEDIA_VEO_API_KEY"),
            genmedia_mimo_base_url: env_opt("FFLOCORE_GENMEDIA_MIMO_BASE_URL"),
            genmedia_mimo_api_key: env_secret("FFLOCORE_GENMEDIA_MIMO_API_KEY"),
            genmedia_config_path: env_opt("FFLOCORE_GENMEDIA_CONFIG"),
            retention_default_tier: env_opt("FFLOCORE_RETENTION_DEFAULT_TIER"),
            retention_tiers: env_opt("FFLOCORE_RETENTION_TIERS"),
            retention_allow_insecure_http: env_bool(
                "FFLOCORE_RETENTION_ALLOW_INSECURE_HTTP",
                false,
            ),
            mining_optin: env_opt("FFLOCORE_P5_MINING_OPTIN"),
            exact_cache: env_opt("FFLOCORE_EXACT_CACHE"),
            prefix_cache: env_opt("FFLOCORE_PREFIX_CACHE"),
            webui_dir: env_opt("FFLOCORE_WEBUI_DIR").map(PathBuf::from),
            guardrail_policies: env_opt("FFLOCORE_GUARDRAIL_POLICIES"),
            routing_policies: env_opt("FFLOCORE_ROUTING_POLICIES"),
            routing_embedder_endpoint: env_opt("FFLOCORE_ROUTING_EMBEDDER_ENDPOINT"),
            routing_embedder_model: env_opt("FFLOCORE_ROUTING_EMBEDDER_MODEL"),
            routing_embedder_key: env_secret("FFLOCORE_ROUTING_EMBEDDER_KEY"),
            routing_embedder_cache: std::env::var("FFLOCORE_ROUTING_EMBEDDER_CACHE")
                .ok()
                .and_then(|s| s.trim().parse().ok()),
            max_concurrency: std::env::var("FFLOCORE_MAX_CONCURRENCY")
                .ok()
                .map(|s| parse_max_concurrency(&s))
                .unwrap_or_else(default_max_concurrency),
            stream_idle_timeout_secs: std::env::var("FFLOCORE_STREAM_IDLE_TIMEOUT_SECS")
                .ok()
                .map(|s| {
                    parse_env_number(
                        "FFLOCORE_STREAM_IDLE_TIMEOUT_SECS",
                        &s,
                        default_stream_idle_timeout_secs(),
                    )
                })
                .unwrap_or_else(default_stream_idle_timeout_secs),
            stream_max_duration_secs: std::env::var("FFLOCORE_STREAM_MAX_DURATION_SECS")
                .ok()
                .map(|s| {
                    parse_env_number(
                        "FFLOCORE_STREAM_MAX_DURATION_SECS",
                        &s,
                        default_stream_max_duration_secs(),
                    )
                })
                .unwrap_or_else(default_stream_max_duration_secs),
            retention_stream_byte_cap: std::env::var("FFLOCORE_RETENTION_STREAM_BYTE_CAP")
                .ok()
                .map(|s| {
                    parse_env_number(
                        "FFLOCORE_RETENTION_STREAM_BYTE_CAP",
                        &s,
                        default_retention_stream_byte_cap(),
                    )
                })
                .unwrap_or_else(default_retention_stream_byte_cap),
            max_request_bytes: std::env::var("FFLOCORE_MAX_REQUEST_BYTES")
                .ok()
                .map(|s| parse_max_request_bytes(&s))
                .unwrap_or_else(default_max_request_bytes),
            auth_cache_ttl_secs: std::env::var("FFLOCORE_AUTH_CACHE_TTL_SECS")
                .ok()
                .map(|s| {
                    parse_env_number(
                        "FFLOCORE_AUTH_CACHE_TTL_SECS",
                        &s,
                        default_auth_cache_ttl_secs(),
                    )
                })
                .map(clamp_auth_cache_ttl_secs) // 0 或越界大值 → 回退默认（兑现「非法→默认」契约，防 moka panic）
                .unwrap_or_else(default_auth_cache_ttl_secs),
        }
    }

    /// 全局请求整体超时（无 per-model 覆盖时的回退值）。
    pub fn request_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.request_timeout_secs)
    }

    /// 指定模型的网关超时：有 per-model 覆盖则用之，否则回退全局默认（P2.0g）。
    pub fn model_timeout(&self, model: &str) -> std::time::Duration {
        match self.model_timeout_secs.get(model) {
            Some(&secs) => std::time::Duration::from_secs(secs),
            None => self.request_timeout(),
        }
    }

    /// tower [`TimeoutLayer`](tower_http::timeout::TimeoutLayer) 的**天花板** = max(全局默认, 所有 per-model 覆盖)。
    /// 外层统一超时按入口热路径装配、看不到 model；故取最大值作兜底上限，确保它**永不抢先**掐断
    /// 有更长 per-model 预算的慢模型（精确的 per-model 超时在 handler 内按模型施加）。
    pub fn max_timeout(&self) -> std::time::Duration {
        let ceiling = self
            .model_timeout_secs
            .values()
            .copied()
            .max()
            .unwrap_or(0)
            .max(self.request_timeout_secs);
        std::time::Duration::from_secs(ceiling)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// 脱敏 Debug（审计 F-212）：六个**明文秘密**字段不得出现在 `{:?}` 里，但「配没配」要看得出来
    /// —— 否则这条 Debug 在排障时等于没用，下一个人又会想着把它派生回去。
    #[test]
    fn gateway_config_debug_redacts_plaintext_secrets() {
        let cfg = GatewayConfig {
            database_url: Some("postgres://u:SUPER-SECRET-PG@127.0.0.1:5432/db".to_string()),
            redis_url: Some("redis://:SUPER-SECRET-REDIS@127.0.0.1:6379/0".to_string()),
            admin_token: Some("SUPER-SECRET-ADMIN".to_string()),
            admin_token_auditor: Some("SUPER-SECRET-AUDITOR".to_string()),
            admin_token_operator: Some("SUPER-SECRET-OPERATOR".to_string()),
            admin_token_superadmin: Some("SUPER-SECRET-SUPERADMIN".to_string()),
            ..Default::default()
        };
        let dbg = format!("{cfg:?}");
        for leak in [
            "SUPER-SECRET-PG",
            "SUPER-SECRET-REDIS",
            "SUPER-SECRET-ADMIN",
            "SUPER-SECRET-AUDITOR",
            "SUPER-SECRET-OPERATOR",
            "SUPER-SECRET-SUPERADMIN",
        ] {
            assert!(
                !dbg.contains(leak),
                "Debug 不得泄露明文秘密（{leak}）：{dbg}"
            );
        }
        assert_eq!(
            dbg.matches("***").count(),
            6,
            "六个明文秘密字段应各留一处脱敏标记：{dbg}"
        );
        assert!(
            dbg.contains("bind") && dbg.contains("max_concurrency"),
            "非秘密字段应照常打印，否则这条 Debug 在排障时没法用：{dbg}"
        );
        // 「没配」与「配了但不显示」必须分得开。
        let unset = format!("{:?}", GatewayConfig::default());
        assert_eq!(unset.matches("<none>").count(), 6, "{unset}");
    }

    #[test]
    fn init_empty_tenant_credentials_bootstraps_fresh_stack_and_is_idempotent() {
        use fflocore_types::OrgId;
        let dir = std::env::temp_dir().join(format!("pcred-init-{}", std::process::id()));
        let path = dir.join("nested").join("tenant-credentials.toml");
        let _ = std::fs::remove_dir_all(&dir);

        // 全新起栈主路径（codex P2,PR#134）：目录+文件全缺 → 连带创建,load 得空凭证不再 panic。
        init_empty_tenant_credentials(&path).expect("缺目录缺文件应初始化成功");
        assert!(path.exists(), "空凭证文件应已创建");
        let creds = load_tenant_credentials(&path).expect("空文件应可解析为空凭证");
        assert!(
            creds.resolve_all(&OrgId("any".into())).is_empty(),
            "空凭证不应解析出任何 slot"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let fmode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(fmode, 0o600, "密钥文件应 0600");
            let dmode = std::fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dmode, 0o700, "新建密钥目录应 0700");
        }

        // 幂等红线：文件已存在（含内容）→ 视为成功且**绝不清空**既有凭证。
        std::fs::write(&path, "[org_a]\nupstream = \"sk-keep\"\n").unwrap();
        init_empty_tenant_credentials(&path).expect("已存在应视为成功");
        let kept = load_tenant_credentials(&path).expect("既有内容应原样可解析");
        assert_eq!(
            kept.resolve_all(&OrgId("org_a".into())).len(),
            1,
            "init 不得清空已有凭证"
        );

        // 解析失败仍 fail-fast：init 只管「不存在」,不给坏文件兜底。
        std::fs::write(&path, "not = [valid").unwrap();
        init_empty_tenant_credentials(&path).expect("已存在(哪怕内容坏)init 仍成功");
        assert!(
            load_tenant_credentials(&path).is_err(),
            "坏 TOML 必须仍由 load 侧报错"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_model_timeouts_reads_pairs_and_skips_malformed() {
        let m = parse_model_timeouts("gpt-4o=30, deepseek-v4-flash=600 ,bad,=5,x=notnum");
        assert_eq!(m.get("gpt-4o"), Some(&30));
        assert_eq!(m.get("deepseek-v4-flash"), Some(&600), "去空格 + 解析");
        assert_eq!(m.len(), 2, "畸形项（缺=/空键/非数）应跳过: {m:?}");
    }

    #[test]
    fn parse_credential_rotation_reads_pools_and_skips_malformed() {
        let m = parse_credential_rotation(
            "sensenova_api_key=sensenova_api_key|sensenova2_api_key| sensenova3_api_key ,bad,=a|b,single=only_one,",
        );
        assert_eq!(m.len(), 1, "畸形项（缺=/空键/成员<2）应跳过: {m:?}");
        assert_eq!(
            m["sensenova_api_key"],
            vec![
                "sensenova_api_key",
                "sensenova2_api_key",
                "sensenova3_api_key"
            ],
            "成员去空格、保序"
        );
    }

    #[test]
    fn parse_credential_rotation_keeps_duplicates_as_weights() {
        let m = parse_credential_rotation("base=a|a|b");
        assert_eq!(m["base"], vec!["a", "a", "b"], "重复成员保留 = 粗粒度加权");
    }

    #[test]
    fn parse_credential_rotation_rejects_cross_pool_base_reference() {
        // 池 c 的成员引用了池 a 的 base（写后读，行为随池序漂移）→ 丢弃池 c，池 a 保留。
        let m = parse_credential_rotation("a=a|b,c=c|a");
        assert_eq!(m.len(), 1, "引用他池 base 的池应被丢弃: {m:?}");
        assert_eq!(m["a"], vec!["a", "b"], "被引用方（自身合法）保留");
        // 互引 → 双双丢弃（确定性，与 HashMap 迭代序无关）。
        let m2 = parse_credential_rotation("a=a|c,c=c|a");
        assert!(m2.is_empty(), "互引池双双丢弃: {m2:?}");
    }

    /// 控制台可写的池文件（`FFLOCORE_CREDENTIAL_ROTATION_FILE`）：合法内容照单全收，成员保序保重复。
    #[test]
    fn parse_credential_rotation_toml_reads_pools_in_order() {
        let m = parse_credential_rotation_toml(
            r#"
# 顶部注释不影响解析
[rotation]
sensenova_api_key = ["sensenova_api_key", "sensenova2_api_key", "sensenova2_api_key"]
qwen_api_key = ["qwen_api_key", "qwen2_api_key"]
"#,
        )
        .expect("合法池文件");
        assert_eq!(m.len(), 2);
        assert_eq!(
            m["sensenova_api_key"],
            vec![
                "sensenova_api_key",
                "sensenova2_api_key",
                "sensenova2_api_key"
            ],
            "成员保序保重复（重复=加权）"
        );
        assert!(
            parse_credential_rotation_toml("")
                .expect("空文件合法")
                .is_empty(),
            "空文件 = 无池（与未配文件同行为）"
        );
    }

    /// 与 inline env 版**故意相反**的容错口径：文件是唯一真源，畸形一律 `Err` 让 bootstrap fail-fast，
    /// 绝不像 env 那样跳过畸形项继续（静默少一个池 = 负载均衡无声消失）。
    #[test]
    fn parse_credential_rotation_toml_rejects_malformed_instead_of_skipping() {
        for (raw, why) in [
            ("[rotation]\na = [\"a\"]\n", "成员不足 2"),
            (
                "[rotation]\na = [\"a\",\"b\"]\na = [\"a\",\"c\"]\n",
                "base 重复（TOML 层就是语法错）",
            ),
            (
                "[rotation]\na = [\"a\",\"b\"]\nc = [\"c\",\"a\"]\n",
                "成员引用他池 base",
            ),
            (
                "[rotation]\n\"A-Key\" = [\"a\",\"b\"]\n",
                "base slot 名非法",
            ),
            ("[rotation]\na = [\"a\",\"B\"]\n", "成员 slot 名非法"),
            (
                "[rotations]\na = [\"a\",\"b\"]\n",
                "表名写错（deny_unknown_fields，否则整份池静默失效）",
            ),
            ("[rotation\na = 1\n", "TOML 语法错"),
        ] {
            assert!(
                parse_credential_rotation_toml(raw).is_err(),
                "应拒绝（{why}）: {raw:?}"
            );
        }
    }

    /// 自动初始化：不存在 → 写带格式注释的空模板且解析得空池；已存在 → 一个字节都不动（防并发起两个网关时互清）。
    #[test]
    fn init_empty_credential_rotation_creates_template_and_never_clobbers() {
        let dir = std::env::temp_dir().join(format!(
            "fflocore-rot-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let path = dir.join("nested").join("credential-rotation.toml");
        init_empty_credential_rotation(&path).expect("首次创建");
        let raw = std::fs::read_to_string(&path).expect("读回");
        assert!(raw.contains("[rotation]"), "模板含空的 [rotation] 表");
        assert!(
            parse_credential_rotation_toml(&raw)
                .expect("模板可解析")
                .is_empty(),
            "模板 = 无池"
        );
        std::fs::write(&path, "[rotation]\na = [\"a\",\"b\"]\n").unwrap();
        init_empty_credential_rotation(&path).expect("已存在视为成功");
        assert!(
            parse_credential_rotation_toml(&std::fs::read_to_string(&path).unwrap())
                .unwrap()
                .contains_key("a"),
            "已存在的池内容原样不动"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r7_dos_limits_defaults() {
        let cfg = GatewayConfig::default();
        assert_eq!(cfg.max_concurrency, 1024, "F15 默认并发上限");
        assert_eq!(cfg.stream_idle_timeout_secs, 300, "F16 默认 idle 超时");
        assert_eq!(cfg.stream_max_duration_secs, 0, "H-1 默认不设总时长上限");
        assert_eq!(
            cfg.retention_stream_byte_cap,
            8 * 1024 * 1024,
            "F16 默认字节上限"
        );
        assert_eq!(
            cfg.max_request_bytes,
            2 * 1024 * 1024,
            "FINDING-19/B7 默认 body 上限 = axum 隐式默认（零行为变化）"
        );
    }

    #[test]
    fn parse_max_concurrency_rejects_zero_and_garbage() {
        assert_eq!(parse_max_concurrency("64"), 64);
        assert_eq!(parse_max_concurrency(" 2048 "), 2048, "容忍空白");
        assert_eq!(parse_max_concurrency("0"), 1024, "0 无'不设限'档，回默认");
        assert_eq!(parse_max_concurrency("abc"), 1024, "非法回默认");
    }

    #[test]
    fn parse_max_request_bytes_rejects_zero_and_garbage() {
        assert_eq!(parse_max_request_bytes("1048576"), 1_048_576);
        assert_eq!(parse_max_request_bytes(" 8388608 "), 8_388_608, "容忍空白");
        assert_eq!(
            parse_max_request_bytes("0"),
            2 * 1024 * 1024,
            "0 无'不设限'档，回默认"
        );
        assert_eq!(
            parse_max_request_bytes("abc"),
            2 * 1024 * 1024,
            "非法回默认"
        );
    }

    #[test]
    fn parse_env_number_falls_back_on_garbage() {
        assert_eq!(parse_env_number("X", "0", 300u64), 0, "0 合法（=关闭）");
        assert_eq!(parse_env_number("X", "120", 300u64), 120);
        assert_eq!(parse_env_number("X", "12s", 300u64), 300, "非法回默认");
    }

    /// codex 复核 #155：鉴权缓存 TTL 夹于 `[1, 86400]`，越界回退默认 30——防 0（打库放大）与极大值
    /// （moka `time_to_live` > 1000 年 assert panic 崩启动）。
    #[test]
    fn auth_cache_ttl_clamps_out_of_range_to_default() {
        assert_eq!(clamp_auth_cache_ttl_secs(30), 30, "范围内原样");
        assert_eq!(clamp_auth_cache_ttl_secs(1), 1, "下界 1 合法");
        assert_eq!(clamp_auth_cache_ttl_secs(86_400), 86_400, "上界 24h 合法");
        assert_eq!(clamp_auth_cache_ttl_secs(0), 30, "0 → 默认（防打库放大）");
        assert_eq!(clamp_auth_cache_ttl_secs(86_401), 30, "超 24h → 默认");
        assert_eq!(
            clamp_auth_cache_ttl_secs(999_999_999_999),
            30,
            "极大值 → 默认（否则 moka time_to_live panic 崩启动）"
        );
    }

    /// 审计 FINDING-33：`request_timeout_secs=0` 让 tower TimeoutLayer 即时超时（每请求秒挂=砖网关），
    /// 无「关闭超时」语义 → 回退默认 120；正值原样。
    #[test]
    fn request_timeout_sanitize_rejects_zero() {
        assert_eq!(sanitize_request_timeout_secs(120), 120, "正值原样");
        assert_eq!(sanitize_request_timeout_secs(1), 1, "1 合法保留");
        assert_eq!(
            sanitize_request_timeout_secs(0),
            default_request_timeout_secs(),
            "0 → 默认（防即时超时砖网关）"
        );
    }

    #[test]
    fn parse_bool_flag_truthy_set() {
        for t in ["1", "true", "TRUE", "on", "Yes"] {
            assert!(parse_bool_flag(t), "{t} 应为 true");
        }
        for f in ["0", "false", "off", "", "x"] {
            assert!(!parse_bool_flag(f), "{f} 应为 false");
        }
    }

    #[test]
    fn parse_metrics_enabled_tristate() {
        // 审计 F35：识别两侧 + 无法识别按默认开（不再静默保持开却让运营方以为关了）。
        for t in ["1", "true", "ON", "yes", "  True "] {
            assert!(parse_metrics_enabled(t), "{t} 应识别为开");
        }
        for f in ["false", "0", "no", "OFF"] {
            assert!(!parse_metrics_enabled(f), "{f} 应识别为关");
        }
        // 无法识别（典型 typo：想关却拼错）→ 按默认开（且 eprintln 告警，不在此断言）。
        for unknown in ["disabled", "fasle", "no!", "2"] {
            assert!(
                parse_metrics_enabled(unknown),
                "{unknown} 无法识别应回默认开"
            );
        }
    }

    #[test]
    fn model_timeout_overrides_else_falls_back_to_global() {
        let mut cfg = GatewayConfig::default(); // request_timeout_secs = 120
        cfg.model_timeout_secs.insert("slow-model".into(), 600);
        assert_eq!(cfg.model_timeout("slow-model"), Duration::from_secs(600));
        assert_eq!(
            cfg.model_timeout("other"),
            Duration::from_secs(120),
            "无覆盖回退全局默认"
        );
    }

    #[test]
    fn max_timeout_is_ceiling_over_global_and_overrides() {
        let cfg = GatewayConfig::default();
        assert_eq!(cfg.max_timeout(), Duration::from_secs(120), "无覆盖 = 全局");

        let mut cfg = GatewayConfig::default();
        cfg.model_timeout_secs.insert("a".into(), 600);
        cfg.model_timeout_secs.insert("b".into(), 60);
        assert_eq!(
            cfg.max_timeout(),
            Duration::from_secs(600),
            "天花板取 max(全局 120, 覆盖 600/60)"
        );
    }

    #[test]
    fn vault_token_redacted_in_config_debug() {
        // codex 复核 P2：vault_token 须经 SecretValue 脱敏，Debug dump 不泄明文。
        let cfg = GatewayConfig {
            vault_token: Some(SecretValue::new("s.SUPERSECRET")),
            ..GatewayConfig::default()
        };
        let dump = format!("{cfg:?}");
        assert!(
            !dump.contains("s.SUPERSECRET"),
            "vault_token 明文泄漏进 Debug: {dump}"
        );
    }

    #[test]
    fn routing_embedder_key_redacted_in_config_debug() {
        // L3.2：embedder API key 须经 SecretValue 脱敏，Debug dump 不泄明文（凭证红线）。
        let cfg = GatewayConfig {
            routing_embedder_key: Some(SecretValue::new("sk-embedder-SECRET")),
            ..GatewayConfig::default()
        };
        let dump = format!("{cfg:?}");
        assert!(
            !dump.contains("sk-embedder-SECRET"),
            "routing_embedder_key 明文泄漏进 Debug: {dump}"
        );
    }

    #[test]
    fn clickhouse_url_redacted_in_config_debug() {
        // P3b.1：CH 连接串含 user:pass，须经 SecretValue 脱敏，Debug dump 不泄明文（ADR 0003 凭证红线）。
        let cfg = GatewayConfig {
            clickhouse_url: Some(SecretValue::new("http://writer:s3cr3t@ch:8123/fflocore")),
            ..GatewayConfig::default()
        };
        let dump = format!("{cfg:?}");
        assert!(
            !dump.contains("s3cr3t"),
            "clickhouse_url 密钥泄漏进 Debug: {dump}"
        );
    }

    #[test]
    fn s3_secret_key_redacted_in_config_debug() {
        // P3b.2：S3 secret key 须经 SecretValue 脱敏，Debug dump 不泄明文（ADR 0003 凭证红线）。
        let cfg = GatewayConfig {
            s3_secret_key: Some(SecretValue::new("AWSSECRETKEY123")),
            ..GatewayConfig::default()
        };
        let dump = format!("{cfg:?}");
        assert!(
            !dump.contains("AWSSECRETKEY123"),
            "s3_secret_key 明文泄漏进 Debug: {dump}"
        );
    }

    #[test]
    fn load_retention_tiers_roundtrips_from_file() {
        let path = std::env::temp_dir().join("fflocore_p3b2_tiers.toml");
        std::fs::write(
            &path,
            r#"
[[retention_tier]]
org_id = "acme"
tier = "full"

[[retention_tier]]
org_id = "ghost"
tier = "off"
"#,
        )
        .unwrap();
        let seeds = load_retention_tiers(&path).expect("应能加载留存档位 TOML");
        assert_eq!(seeds.len(), 2);
        assert_eq!(seeds[0].org_id, "acme");
        assert_eq!(seeds[0].tier, "full");
        assert_eq!(seeds[1].tier, "off");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_retention_tiers_errors_on_bad_toml() {
        let path = std::env::temp_dir().join("fflocore_p3b2_bad_tiers.toml");
        std::fs::write(&path, "this = = not toml").unwrap();
        assert!(
            load_retention_tiers(&path).is_err(),
            "畸形 TOML 应 Err（调用方 fail-fast）"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_mining_optin_roundtrips_from_file() {
        let path = std::env::temp_dir().join("fflocore_p5_2a_optin.toml");
        std::fs::write(
            &path,
            r#"
[[mining_optin]]
org_id = "acme"

[[mining_optin]]
org_id = "globex"
"#,
        )
        .unwrap();
        let seeds = load_mining_optin(&path).expect("应能加载 P5 挖掘 opt-in TOML");
        assert_eq!(seeds.len(), 2);
        assert_eq!(seeds[0].org_id, "acme");
        assert_eq!(seeds[1].org_id, "globex");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_mining_optin_errors_on_bad_toml() {
        let path = std::env::temp_dir().join("fflocore_p5_2a_bad_optin.toml");
        std::fs::write(&path, "this = = not toml").unwrap();
        assert!(
            load_mining_optin(&path).is_err(),
            "畸形 TOML 应 Err（配了即必须可解析，fail-fast）"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_byok_overrides_roundtrips_from_file() {
        use policy::ByokMode;
        let path = std::env::temp_dir().join("fflocore_byok_overrides_test.toml");
        std::fs::write(
            &path,
            r#"
[[byok_override]]
org_id = "paying-corp"
mode = "enforce"

[[byok_override]]
org_id = "internal-test"
mode = "exempt"
"#,
        )
        .unwrap();
        let seeds = load_byok_overrides(&path).expect("应能加载 BYOK 覆盖 TOML");
        assert_eq!(seeds.len(), 2);
        let policy = policy::ByokOverridePolicy::new(seeds);
        // enforce 覆盖：fleet 默认即便关，该 org 仍强制。
        assert!(policy.effective_enforce("paying-corp", false));
        // exempt 覆盖：fleet 默认即便开，该 org 仍豁免。
        assert!(!policy.effective_enforce("internal-test", true));
        // 未列入：继承 fleet 默认（两个方向都验）。
        assert!(policy.effective_enforce("other", true));
        assert!(!policy.effective_enforce("other", false));
        assert_eq!(policy.mode("paying-corp"), Some(ByokMode::Enforce));
        assert_eq!(policy.mode("internal-test"), Some(ByokMode::Exempt));
        assert_eq!(policy.mode("other"), None);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_byok_overrides_errors_on_bad_mode() {
        let path = std::env::temp_dir().join("fflocore_byok_overrides_bad.toml");
        // 非法 mode 串 → serde 解析失败（fail-fast，绝不静默丢覆盖）。
        std::fs::write(
            &path,
            "[[byok_override]]\norg_id = \"x\"\nmode = \"bogus\"\n",
        )
        .unwrap();
        assert!(
            load_byok_overrides(&path).is_err(),
            "非法 mode 应 Err（配了即必须可解析，fail-fast）"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// 审计 run-1 回归：per-org 种子表的重复选择子行必须 fail-fast——boot 侧 HashMap 取「后行胜」，
    /// 叠加管理面「只改首个匹配行」会让 BYOK enforce / 留存档位 / 挖矿授权 / 路由 mode 在重启后
    /// 静默回退（先例：load_upstream_limits 拒重复 provider）。
    #[test]
    fn per_org_seed_loaders_reject_duplicate_selectors() {
        let cases: &[(&str, &str, &str)] = &[
            (
                "byok",
                "[[byok_override]]\norg_id = \"acme\"\nmode = \"exempt\"\n\n[[byok_override]]\norg_id = \"acme\"\nmode = \"enforce\"\n",
                "load_byok_overrides",
            ),
            (
                "tier",
                "[[retention_tier]]\norg_id = \"acme\"\ntier = \"metadata\"\n\n[[retention_tier]]\norg_id = \"acme\"\ntier = \"full\"\n",
                "load_retention_tiers",
            ),
            (
                "mining",
                "[[mining_optin]]\norg_id = \"acme\"\n\n[[mining_optin]]\norg_id = \"acme\"\n",
                "load_mining_optin",
            ),
        ];
        for (name, body, loader) in cases {
            let path = std::env::temp_dir().join(format!("fflocore_dup_seed_{name}.toml"));
            std::fs::write(&path, body).unwrap();
            let err = match *loader {
                "load_byok_overrides" => load_byok_overrides(&path).unwrap_err(),
                "load_retention_tiers" => load_retention_tiers(&path).unwrap_err(),
                _ => load_mining_optin(&path).unwrap_err(),
            };
            assert!(err.contains("重复声明"), "{loader} 应拒重复 org 行：{err}");
            let _ = std::fs::remove_file(&path);
        }
        // routing：同 org_id 重复 + 重复的 org_id 缺省行都要拒（<default> 视为同一选择子）。
        let err = parse_routing_policies_str(
            "[[routing_policy]]\norg_id = \"acme\"\nmode = \"off\"\n\n[[routing_policy]]\norg_id = \"acme\"\nmode = \"live\"\n",
        )
        .unwrap_err();
        assert!(err.contains("重复声明"));
        let err = parse_routing_policies_str(
            "[[routing_policy]]\nmode = \"off\"\n\n[[routing_policy]]\nmode = \"live\"\n",
        )
        .unwrap_err();
        assert!(err.contains("重复声明"), "重复 default 行同样歧义：{err}");
        // 干净文件不受影响：不同 org 各一行 + 单条 default 行 → Ok。
        assert!(parse_routing_policies_str(
            "[[routing_policy]]\norg_id = \"acme\"\nmode = \"off\"\n\n[[routing_policy]]\nmode = \"shadow\"\n"
        )
        .is_ok());
    }

    #[test]
    fn load_genmedia_config_roundtrips_and_redacts_debug() {
        let path = std::env::temp_dir().join("fflocore_l2a_genmedia.toml");
        std::fs::write(
            &path,
            r#"
[gemini]
api_key = "sk-gemini-secret"
base_url = "https://example.test/v1beta"

[seedance]
api_key = "sk-ark"

[veo]
base_url = "https://veo.test/v1beta"
"#,
        )
        .unwrap();
        let cfg = load_genmedia_config(&path).expect("应能加载 genmedia 配置 TOML");
        assert_eq!(
            cfg.gemini.api_key.as_ref().map(|k| k.expose()),
            Some("sk-gemini-secret")
        );
        assert_eq!(
            cfg.gemini.base_url.as_deref(),
            Some("https://example.test/v1beta")
        );
        // 部分字段缺失：seedance 仅 key、veo 仅 base_url、mimo 整表缺（serde default 全空）。
        assert_eq!(
            cfg.seedance.api_key.as_ref().map(|k| k.expose()),
            Some("sk-ark")
        );
        assert!(cfg.seedance.base_url.is_none());
        assert!(cfg.veo.api_key.is_none());
        assert_eq!(cfg.veo.base_url.as_deref(), Some("https://veo.test/v1beta"));
        assert!(cfg.mimo.api_key.is_none() && cfg.mimo.base_url.is_none());
        // api_key 经 SecretValue → 整体 Debug 脱敏（绝不泄漏明文）。
        let dbg = format!("{cfg:?}");
        assert!(
            !dbg.contains("sk-gemini-secret"),
            "Debug 泄漏了明文 key: {dbg}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_genmedia_config_empty_file_all_none() {
        let path = std::env::temp_dir().join("fflocore_l2a_genmedia_empty.toml");
        std::fs::write(&path, "").unwrap();
        let cfg =
            load_genmedia_config(&path).expect("空 genmedia 配置应解析为全空（serde default）");
        assert!(cfg.gemini.api_key.is_none() && cfg.gemini.base_url.is_none());
        assert!(
            cfg.seedance.api_key.is_none()
                && cfg.veo.api_key.is_none()
                && cfg.mimo.api_key.is_none()
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_genmedia_config_bad_toml_errors_redacted() {
        let path = std::env::temp_dir().join("fflocore_l2a_genmedia_bad.toml");
        // 畸形行同时含明文 key——错误信息必须脱敏（绝不回显含 key 的源 TOML 行）。
        std::fs::write(&path, "[gemini]\napi_key = = \"sk-leak-me\"\n").unwrap();
        let err = load_genmedia_config(&path).expect_err("畸形 TOML 应 Err");
        assert!(!err.contains("sk-leak-me"), "错误信息泄漏了明文 key: {err}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_tenant_credentials_roundtrips_from_file() {
        use fflocore_types::OrgId;
        let path = std::env::temp_dir().join("fflocore_p2a3_creds_test.toml");
        std::fs::write(&path, "[acme]\nopenai_api_key = \"sk-acme\"\n").unwrap();

        let creds = load_tenant_credentials(&path).expect("应能从 TOML 文件加载租户凭证");
        let got = creds.resolve_all(&OrgId("acme".to_string()));
        assert_eq!(
            got.get("openai_api_key").map(|s| s.expose()),
            Some("sk-acme")
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_tenant_credentials_errors_on_bad_toml() {
        let path = std::env::temp_dir().join("fflocore_p2a3_bad_creds_test.toml");
        std::fs::write(&path, "this is = = not valid toml").unwrap();
        assert!(
            load_tenant_credentials(&path).is_err(),
            "畸形 TOML 应 Err（调用方 fail-fast）"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_budgets_roundtrips_from_file() {
        let path = std::env::temp_dir().join("fflocore_p2b2_budgets.toml");
        std::fs::write(
            &path,
            r#"
[[budget]]
org_id = "acme"
scope_level = "org"
scope_id = "acme"
amount = "1000.00"
soft_threshold = "0.8"
hard_threshold = "1.0"
reset_window = "monthly"

[[budget]]
org_id = "acme"
scope_level = "team"
scope_id = "eng"
amount = "500.00"
"#,
        )
        .unwrap();

        let seeds = load_budgets(&path).expect("应能加载预算 TOML");
        assert_eq!(seeds.len(), 2);
        assert_eq!(seeds[0].org_id, "acme");
        assert_eq!(seeds[0].scope_level, "org");
        assert_eq!(seeds[0].amount.to_string(), "1000.00");
        assert_eq!(
            seeds[0].soft_threshold.map(|d| d.to_string()),
            Some("0.8".to_string())
        );
        assert_eq!(seeds[1].soft_threshold, None, "缺省阈值为 None");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_budgets_errors_on_bad_toml() {
        let path = std::env::temp_dir().join("fflocore_p2b2_bad_budgets.toml");
        std::fs::write(&path, "this = = not toml").unwrap();
        assert!(
            load_budgets(&path).is_err(),
            "畸形 TOML 应 Err（调用方 fail-fast）"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_notifiers_roundtrips_from_file() {
        let path = std::env::temp_dir().join("fflocore_p2b6_notifiers.toml");
        std::fs::write(
            &path,
            r#"
[[notifier]]
flavor = "feishu"
url = "https://open.feishu.cn/hook/a"
secret = "k"

[[notifier]]
flavor = "wecom"
url = "https://qyapi.weixin.qq.com/send?key=b"
enabled = false
"#,
        )
        .unwrap();
        let seeds = load_notifiers(&path).expect("应能加载 notifiers TOML");
        assert_eq!(seeds.len(), 2);
        assert_eq!(seeds[0].flavor, policy::NotifierFlavor::Feishu);
        assert!(!seeds[1].enabled);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_notifiers_errors_on_bad_toml() {
        let path = std::env::temp_dir().join("fflocore_p2b6_bad_notifiers.toml");
        std::fs::write(
            &path,
            r#"[[notifier]]
flavor = "telegram"
url = "https://x"
"#,
        )
        .unwrap();
        assert!(load_notifiers(&path).is_err(), "未知 flavor → fail-fast");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_rate_limits_roundtrips_from_file() {
        let path = std::env::temp_dir().join("fflocore_p2b3_ratelimits.toml");
        std::fs::write(
            &path,
            r#"
[[rate_limit]]
virtual_key_id = "vk_acme"
rpm = 60
tpm = 100000

[[rate_limit]]
virtual_key_id = "vk_eng"
rpm = 600
"#,
        )
        .unwrap();
        let seeds = load_rate_limits(&path).expect("应能加载限流 TOML");
        assert_eq!(seeds.len(), 2);
        assert_eq!(seeds[0].virtual_key_id, "vk_acme");
        assert_eq!(seeds[0].tpm, Some(100_000));
        assert_eq!(seeds[1].tpm, None, "缺省 tpm 为 None");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_upstream_limits_roundtrips_from_file() {
        let path = std::env::temp_dir().join("fflocore_c2_upstream_limits.toml");
        std::fs::write(
            &path,
            r#"
[[upstream_rate_limit]]
provider = "nvidia"
rpm = 40

[[upstream_rate_limit]]
provider = "sensenova"
rpm = 600
"#,
        )
        .unwrap();
        let seeds = load_upstream_limits(&path).expect("应能加载上游限速 TOML");
        assert_eq!(seeds.len(), 2);
        assert_eq!(seeds[0].provider, "nvidia");
        assert_eq!(seeds[0].rpm, 40);
        assert_eq!(seeds[1].rpm, 600);
        let _ = std::fs::remove_file(&path);
    }

    /// 仓内 dev 配置必须真能被加载器吃下（防「文件改了、字段名对不上、启动才炸」）。
    #[test]
    fn shipped_dev_upstream_limits_file_parses() {
        let path = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../config/upstream-limits.dev.toml"
        ));
        let seeds = load_upstream_limits(path).expect("仓内 dev 上游限速文件应可解析");
        let nvidia = seeds
            .iter()
            .find(|s| s.provider == "nvidia")
            .expect("dev 配置应含 nvidia 条目");
        assert_eq!(nvidia.rpm, 40, "NVIDIA NIM 免费档 = 40 rpm/key");
    }

    #[test]
    fn load_upstream_limits_rejects_zero_rpm() {
        let path = std::env::temp_dir().join("fflocore_c2_upstream_zero.toml");
        std::fs::write(
            &path,
            "[[upstream_rate_limit]]\nprovider = \"nvidia\"\nrpm = 0\n",
        )
        .unwrap();
        let err = load_upstream_limits(&path).expect_err("rpm=0 → fail-fast");
        assert!(err.contains("rpm = 0"), "错误须点名 rpm=0: {err}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_upstream_limits_rejects_duplicate_provider() {
        let path = std::env::temp_dir().join("fflocore_c2_upstream_dup.toml");
        std::fs::write(
            &path,
            r#"
[[upstream_rate_limit]]
provider = "nvidia"
rpm = 40

[[upstream_rate_limit]]
provider = "nvidia"
rpm = 4000
"#,
        )
        .unwrap();
        let err = load_upstream_limits(&path).expect_err("同 provider 重复声明 → fail-fast");
        assert!(err.contains("重复声明"), "错误须点名重复: {err}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_rate_limits_errors_on_bad_toml() {
        let path = std::env::temp_dir().join("fflocore_p2b3_bad_ratelimits.toml");
        std::fs::write(&path, "this = = not toml").unwrap();
        assert!(
            load_rate_limits(&path).is_err(),
            "畸形 TOML 应 Err（调用方 fail-fast）"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// 安全回归（grok 复核 P3①/设计稿 留账⑦）：三个 loader 的解析失败 `Err` **绝不回显**含凭证的源 TOML 行。
    /// 假密钥放在出错行（未闭合字符串）上——旧实现 `{e}`（toml `Display` 含源码片段）会泄露；
    /// 脱敏后只剩「行:列」。同时保留 fail-fast（仍返回 `Err`）。
    #[test]
    fn loaders_redact_credentials_from_parse_errors() {
        let dir = std::env::temp_dir();
        let leak = "LEAKED_SECRET_TOKEN_xyz789";

        // load_notifiers：密钥在 url 的 query 里、出错行未闭合字符串。
        let np = dir.join("fflocore_redact_notifiers.toml");
        std::fs::write(
            &np,
            format!("[[notifier]]\nflavor = \"feishu\"\nurl = \"https://h/hook?key={leak}\n"),
        )
        .unwrap();
        let en = load_notifiers(&np).unwrap_err();
        assert!(
            !en.contains(leak),
            "load_notifiers Err 泄露了 url 密钥: {en}"
        );
        assert!(en.contains("失败"), "仍是 fail-fast 错误: {en}");
        let _ = std::fs::remove_file(&np);

        // load_budgets：密钥放 scope_id、出错行未闭合字符串。
        let bp = dir.join("fflocore_redact_budgets.toml");
        std::fs::write(
            &bp,
            format!("[[budget]]\norg_id = \"acme\"\nscope_level = \"org\"\nscope_id = \"{leak}\n"),
        )
        .unwrap();
        let eb = load_budgets(&bp).unwrap_err();
        assert!(!eb.contains(leak), "load_budgets Err 泄露了内容: {eb}");
        let _ = std::fs::remove_file(&bp);

        // load_tenant_credentials：密钥是上游 API key、出错行未闭合字符串。
        let tp = dir.join("fflocore_redact_creds.toml");
        std::fs::write(&tp, format!("[acme]\nslot_x = \"{leak}\n")).unwrap();
        let et = load_tenant_credentials(&tp).unwrap_err();
        assert!(
            !et.contains(leak),
            "load_tenant_credentials Err 泄露了 API key: {et}"
        );
        let _ = std::fs::remove_file(&tp);

        // 多字节字符（CJK 注释）混在配置里：`redact_toml_error` 用字节切片计行列，
        // 绝不在非字符边界 panic（codex 复核后我补的健壮性回归）。
        let mp = dir.join("fflocore_redact_multibyte.toml");
        std::fs::write(
            &mp,
            format!("[[notifier]]\nflavor = \"feishu\"\n# 备注：告警机器人通道\nurl = \"https://h/hook?key={leak}\n"),
        )
        .unwrap();
        let em = load_notifiers(&mp).unwrap_err(); // 不 panic
        assert!(!em.contains(leak), "多字节场景仍不得泄露密钥: {em}");
        let _ = std::fs::remove_file(&mp);

        // load_rate_limits：密钥放 virtual_key_id、出错行未闭合字符串。
        let rp = dir.join("fflocore_redact_ratelimits.toml");
        std::fs::write(
            &rp,
            format!("[[rate_limit]]\nvirtual_key_id = \"{leak}\nrpm = 60\n"),
        )
        .unwrap();
        let er = load_rate_limits(&rp).unwrap_err();
        assert!(!er.contains(leak), "load_rate_limits Err 泄露了内容: {er}");
        let _ = std::fs::remove_file(&rp);
    }

    #[test]
    fn load_guardrail_policies_parses_array() {
        let dir = std::env::temp_dir();
        let p = dir.join("fflocore_test_guardrail.toml");
        std::fs::write(
            &p,
            r#"
[[guardrail_policy]]
pii_mode = "redact"

[[guardrail_policy]]
org_id = "acme"
pii_mode = "reversible"
jailbreak = true
"#,
        )
        .unwrap();
        let seeds = super::load_guardrail_policies(&p).expect("应解析");
        assert_eq!(seeds.len(), 2);
        assert_eq!(seeds[0].org_id, None);
        assert_eq!(seeds[1].org_id.as_deref(), Some("acme"));
        assert_eq!(seeds[1].pii_mode, "reversible");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn load_routing_policies_parses_array() {
        let dir = std::env::temp_dir();
        let p = dir.join("fflocore_test_routing.toml");
        std::fs::write(
            &p,
            r#"
[[routing_policy]]
mode = "shadow"

[[routing_policy]]
org_id = "acme"
mode = "live"

  [[routing_policy.conditional]]
  name = "cheap-summaries"
  target_model = "gpt-4o-mini"
  when = { type = "tag", key = "task", op = "eq", value = "summarize" }
"#,
        )
        .unwrap();
        let seeds = super::load_routing_policies(&p).expect("应解析路由策略 TOML");
        assert_eq!(seeds.len(), 2);
        assert_eq!(seeds[0].org_id, None);
        assert_eq!(seeds[0].mode, "shadow");
        assert_eq!(seeds[1].org_id.as_deref(), Some("acme"));
        assert_eq!(seeds[1].mode, "live");
        assert_eq!(seeds[1].conditional.len(), 1);
        assert_eq!(seeds[1].conditional[0].target_model, "gpt-4o-mini");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn load_routing_policies_errors_on_bad_toml() {
        let p = std::env::temp_dir().join("fflocore_test_routing_bad.toml");
        // 未知 condition type → fail-fast。
        std::fs::write(
            &p,
            r#"
[[routing_policy]]
mode = "live"

  [[routing_policy.conditional]]
  target_model = "x"
  when = { type = "xor", value = "y" }
"#,
        )
        .unwrap();
        assert!(
            super::load_routing_policies(&p).is_err(),
            "未知 condition type 应解析失败（fail-fast）"
        );
        let _ = std::fs::remove_file(&p);
    }

    // —— secret-mount（`<KEY>_FILE`，审计 P0-1 明文凭证迁出 .env）——
    // 测纯函数 read_secret_file 的文件/trim/空/缺四态；env 接线（env_opt(_FILE)→delegate）极薄、不污染全局 env。

    #[test]
    fn read_secret_file_reads_and_trims_trailing_newline() {
        let p = std::env::temp_dir().join(format!("fflocore_secret_ok_{}", std::process::id()));
        std::fs::write(&p, "s3cr3t-token\n").unwrap(); // 文件挂载常带尾换行
        let got = super::read_secret_file("FFLOCORE_X_FILE", p.to_str().unwrap());
        let _ = std::fs::remove_file(&p);
        assert_eq!(
            got.as_deref(),
            Some("s3cr3t-token"),
            "应读文件内容并 trim 尾换行"
        );
    }

    #[test]
    fn read_secret_file_blank_content_is_none() {
        let p = std::env::temp_dir().join(format!("fflocore_secret_blank_{}", std::process::id()));
        std::fs::write(&p, "   \n\t").unwrap(); // 纯空白 = 未配
        let got = super::read_secret_file("FFLOCORE_X_FILE", p.to_str().unwrap());
        let _ = std::fs::remove_file(&p);
        assert!(
            got.is_none(),
            "纯空白 secret 文件应视作未配 None（同空 env 语义）"
        );
    }

    #[test]
    #[should_panic(expected = "读取 secret 文件失败")]
    fn read_secret_file_missing_path_panics_fail_fast() {
        // `_FILE` 显式指了却读不到 → boot fail-fast panic，绝不静默回退/当未配。
        super::read_secret_file(
            "FFLOCORE_X_FILE",
            "/nonexistent/fflocore/secret/definitely-not-here",
        );
    }
}
