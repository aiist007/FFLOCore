// 后端类型在前端的镜像（serde 形态均为 snake_case）。
// 源：crates/fflocore-discovery（protocol/pricing/resolver/prober/feedback）
//     + crates/fflocore-gateway/src/admin.rs + crates/fflocore-types。

export type WireProtocol =
  | "chat"
  | "responses"
  | "anthropic_messages"
  | "gemini"
  | "embeddings";

export type AuthScheme = "bearer" | "api_key" | "goog_api_key";

export type Provenance =
  | "override"
  | "seed_models_dev"
  | "seed_lite_llm"
  | "open_router"
  | "name_heuristic"
  | "probe"
  | "default";

export type Confidence = "low" | "medium" | "high";

export type ReasoningKind = "none" | "plaintext" | "encrypted" | "signed";

export type Currency = "usd" | "cny";

export type PriceProvenance =
  | "native_official"
  | "closed_loop_probe"
  | "seed_models_dev"
  | "seed_lite_llm"
  | "none";

export interface PriceTier {
  kind: string;
  /** 上下文长度档（kind 以 `context_` 起）的绝对档价；峰谷时段档不用此项。 */
  input: number | null;
  output: number | null;
  /** 上下文长度档的缓存读取价；缺失时使用表级 cache_read。 */
  cache_read?: number | null;
  /** 峰谷时段档（kind 以 `peak_`/`offpeak_` 起）的倍率，覆盖所有计费项；上下文档为 null。 */
  multiplier?: number | null;
}

export interface Pricing {
  currency: Currency;
  provenance: PriceProvenance;
  input?: number | null;
  output?: number | null;
  cache_write?: number | null;
  cache_read?: number | null;
  per_tool_call?: number | null;
  /** 生成类按秒计费单价（原值口径，不是每百万 token）。 */
  output_per_second?: number | null;
  /** 生成类按字符计费单价（原值口径，不是每百万 token）。 */
  output_per_character?: number | null;
  tiers?: PriceTier[];
  as_of?: string | null;
  source_url?: string | null;
}

export interface Capability {
  tools: boolean;
  vision: boolean;
  reasoning: ReasoningKind;
  context_window?: number | null;
  max_output?: number | null;
  modalities_in?: string[];
  modalities_out?: string[];
  pricing?: Pricing | null;
}

export interface ResolvedModel {
  provider_id: string;
  model_id: string;
  protocols: WireProtocol[];
  capability: Capability;
  source: Provenance;
  confidence: Confidence;
}

export interface ProviderEndpointEntry {
  protocol: WireProtocol;
  base_url: string;
  auth_scheme: AuthScheme;
  alive: boolean | null;
  status: number | null;
  evidence: string;
  source: Provenance;
}

export interface DiscoveryReport {
  provider_id: string;
  root: string;
  endpoints: ProviderEndpointEntry[];
  live_protocols: WireProtocol[];
  models: ResolvedModel[];
  /** 逐模型主动探测确认的原生协议集(model_id → 原生协议;目前仅 anthropic_messages)。
   *  空/缺省 = 全回落翻译。前端据此给模型标"messages 原生"。 */
  native_protocols?: Record<string, WireProtocol[]>;
}

export interface ReasoningGap {
  model_id: string;
  discovered_reasoning: ReasoningKind;
  hint: string;
}

export interface PriceGap {
  provider_id: string;
  model_id: string;
  hint: string;
}

/** 生成模型的计费与关键能力预检结果（来自 /admin/genmedia/status）。 */
export interface GenMediaModelMetadata {
  model: string;
  ready: boolean;
  pricing_ready: boolean;
  performance_ready: boolean;
  missing: string[];
  pricing?: Pricing | null;
  context_window?: number | null;
  max_output?: number | null;
  modalities_in: string[];
  modalities_out: string[];
}

// ── POST /admin/providers ──
export interface AddProviderRequest {
  base_url: string;
  provider_id?: string;
  api_key?: string;
  api_key_env?: string;
  use_openrouter?: boolean;
}

export interface AddProviderResponse {
  discovery: DiscoveryReport;
  draft_entry_count: number;
  /** 原生协议变体条数(决策③,如 base#anthropic):内部变体、客户端调基名、网关按入口协议改写命中。
   *  0 = 无确认的非-chat 原生协议(全回落翻译)。 */
  native_variant_count: number;
  /** Gemini 原生基名 entry 条数(type=google_ai_studio_gemini):官方 Google AI Studio 端点专属、
   *  Gemini 模型作独立基名(非变体)。0 = 非官方 Google 域 / 未探到 Gemini 活。 */
  gemini_entry_count: number;
  tz_config_fragment: string;
  reasoning_gaps: ReasoningGap[];
  price_gaps: PriceGap[];
  native_price_gaps: PriceGap[];
  note: string;
}

/** GET /admin/genmedia/status：一类生成能力(图/视频/音频)的接入状态。 */
export interface GenMediaCapabilityStatus {
  /** 是否已配上游 provider(平台 env 配齐→bootstrap 装配);false = 该类端点 503。 */
  enabled: boolean;
  /** 支持的有效模型白名单(L2b:默认 = 编译期 const,可经配置文件 [家].models 热改)。 */
  models: string[];
  /** per-org BYOK 凭证 slot 名(「组织上游 Key」页可按 org 覆盖平台 key)。 */
  credential_slot: string;
  /** 平台级上游 env 变量名(L2a 起亦可经配置文件热写)。 */
  platform_env: string;
  /** 当前 effective 上游 base_url(L2a 回显;null = 未显式配、走默认)。**不回显 api_key**。 */
  base_url: string | null;
  /** file 与 env 皆未配时的最终编译期 const 兜底(#203 P2-4:后端单一真源,前端展示/占位用它、不再硬编码)。
   *  env FFLOCORE_GENMEDIA_*_BASE_URL 若设了则体现在 base_url，不在此。 */
  default_base_url: string;
  /** 当前白名单逐模型的价格与关键能力预检结果。 */
  model_metadata: GenMediaModelMetadata[];
  /** 当前白名单中的每个模型是否都通过预检。 */
  model_metadata_ready: boolean;
  /** 该 family 的官方能力/规格入口；具体价格条目另带 pricing.source_url。 */
  metadata_source_url: string;
}

/** GET /admin/genmedia/status：genmedia 接入现状只读内省(哪些生成 provider 启用 + 支持模型 + 配置入口)。 */
export interface GenMediaStatusResponse {
  /** 图像生成(Gemini 出图,同步)。 */
  image: GenMediaCapabilityStatus;
  /** 图像生成 · SenseNova(商汤 U1 Fast / U1.5 Lite,图像 family 第二家,同步)。 */
  image_sensenova: GenMediaCapabilityStatus;
  /** 视频生成 · Seedance(火山方舟,异步 job)。 */
  video_seedance: GenMediaCapabilityStatus;
  /** 视频生成 · Veo(Google AI Studio LRO,异步 job)。 */
  video_veo: GenMediaCapabilityStatus;
  /** 文生音 · MiMo TTS(小米,同步)。 */
  audio: GenMediaCapabilityStatus;
  /** genmedia 子系统是否就绪 = S3 产物中继 + 至少一种生成上游(bootstrap 条件);未就绪→所有端点 503。 */
  subsystem_ready: boolean;
  /** 视频 job 持久化是否就绪(DATABASE_URL;视频端点必需)。 */
  job_store_configured: boolean;
  /** 平台级 key/base_url 是否可运行时热写(L2a,配了 FFLOCORE_GENMEDIA_CONFIG);false=仅 env、写端点 409。 */
  config_writable: boolean;
  note: string;
}

/** PUT /admin/genmedia/config 入参(L2a)：改某家 genmedia 平台级上游 key/base_url。 */
export interface SetGenMediaConfigRequest {
  /** 目标上游家。 */
  provider: "gemini" | "sensenova" | "seedance" | "veo" | "mimo";
  /** 新 api_key(明文);非空=设;""=清除(回退默认);省略=不动。 */
  api_key?: string;
  /** 新 base_url;非空 https=设;""=清除;省略=不动。 */
  base_url?: string;
  /** 新模型白名单(L2b);非空数组=整体替换该家;[]=清除(回退编译期默认 const);省略=不动。只增减 family 成员、不动计费口径。 */
  models?: string[];
}

// ───────────────────────── genmedia 推理（模型测试：音视频生成端点，vkey 鉴权）─────────────────────────

/** 生成产物引用：网关签发取回 URL（vkey + org 鉴权，须 authenticated fetch）+ MIME。 */
export interface GenMediaArtifactRef {
  url: string;
  mime_type: string;
}

/** POST /v1/genmedia/images 响应（同步出图）。 */
export interface GenMediaImageResult {
  id: string;
  model: string;
  artifacts: GenMediaArtifactRef[];
  text: string | null;
  usage: { input_tokens?: number; output_tokens?: number; total_tokens?: number };
}

/** POST /v1/genmedia/audio 响应（同步文生音）。 */
export interface GenMediaAudioResult {
  id: string;
  model: string;
  artifact: GenMediaArtifactRef;
  usage: { input_tokens?: number; output_tokens?: number; total_tokens?: number };
}

/** POST /v1/genmedia/videos（submit，202 pending）/ GET /v1/generation/jobs/{id}（poll）统一形态。 */
export interface GenMediaVideoJob {
  id: string;
  /** pending / running / succeeded / failed（后端 job.status 原值）。 */
  status: string;
  model: string;
  usage?: { output_tokens?: number };
  /** 成功时返；mime 在取回端点按魔数嗅探，故仅 url。 */
  artifact?: { url: string };
  /** 失败时返。 */
  error?: string;
}

/** POST /admin/providers/apply：草稿合并进活配置 + 热重载结果。 */
export interface ApplyDraftResponse {
  /** 本次新增的模型别名(活配置原本没有)。 */
  added_models: string[];
  /** 本次扩展的既有模型别名(并入了新 provider 进 routing 链 = 同模型多 provider 共存)。 */
  updated_models: string[];
  /** 已存在故跳过的 alias/provider(重复加,no-op)。 */
  skipped_providers: string[];
  /** 上游名不一致的并链（`alias/provider: 新上游 ≠ 既有上游`）：别名剥厂商前缀后「末段同名」即并链，
   *  同名不同物会 failover 到另一个模型且按既有模型计价 —— 预览里据此人工判断该并还是该取消。 */
  cross_upstream_merges?: string[];
  /** 重载后的 L4 内核状态(成功为 ready；dry-run 预览恒为 "dry-run")。 */
  kernel_status: string;
  note: string;
  /** 本次是否为 dry-run 预览:true = 未写盘未重载,以上各栏是「将变更」而非「已变更」。 */
  dry_run: boolean;
  /** 活配置内容指纹:预览 = 合并基线(落地回带为 expected_version 锁定「审的就是落的」);落地成功 = 新内容指纹。 */
  config_version: string;
}

/** POST /admin/providers/remove-provider：从所有引用它的模型移除某 provider + 热重载结果。 */
export interface RemoveProviderResponse {
  removed_provider: string;
  /** 移除后仍存活的模型(还有其它 provider 可路由)。 */
  updated_models: string[];
  /** 因移除后无 provider 可路由而被整体删除的模型。 */
  removed_models: string[];
  kernel_status: string;
  note: string;
}

/** DELETE /admin/providers/{alias}：从活配置移除某模型 + 热重载结果。 */
export interface DeleteModelResponse {
  /** 被移除的模型别名。 */
  removed: string;
  kernel_status: string;
  note: string;
}

/** POST /admin/providers/delete-batch：批量移除模型 + 一次热重载结果。 */
export interface DeleteBatchResponse {
  /** 实际移除的别名。 */
  removed: string[];
  /** 请求里但活配置中不存在、已跳过的别名。 */
  not_found: string[];
  kernel_status: string;
  note: string;
}

// ── GET /readyz ──
export interface ReadyzResponse {
  status: string;
  kernel: string; // "not_loaded" | "ready" | "degraded: ..."
  phase: string;
}

// ── POST /admin/reload ──
export interface ReloadResponse {
  kernel_status: string;
  note: string;
}

// ── GET /admin/audit/{org} ──
// 源：crates/fflocore-gateway/src/admin.rs（AuditEntry / AuditListResponse）。
// 审计为 append-only、org 行级隔离;auditor tier 只读（RBAC ADR 0009）。

/** 一条审计记录。`actor` 形如 `<admin_actor>:<role>`（如 `ops-admin:superadmin`,问责到角色）。 */
export interface AuditEntry {
  id: number;
  /** 全局 admin 动作 = null;本端点 org-scoped 故恒为该 org。 */
  org_id: string | null;
  actor: string;
  /** 动作名,如 `kernel.reload` / `provider.add` / `retention.delete`。 */
  action: string;
  target: string | null;
  /** 规范结果类别:`ok` | `denied` | `error`。 */
  result: string;
  /** 落库时刻（RFC3339）。 */
  at: string;
}

export interface AuditListResponse {
  org_id: string;
  count: number;
  entries: AuditEntry[];
}

/** 审计检索过滤维（任一维省略 = 不过滤）。 */
export interface AuditFilters {
  actor?: string;
  action?: string;
  target?: string;
  /** 默认 100,网关夹到 [1,1000]。 */
  limit?: number;
}

// ── P1 读侧基座：用量 / 明细 / 成本归因 ──
// 源：crates/fflocore-gateway/src/admin.rs（UsageResponse / LogsResponse / CostResponse）。
// 数据取自 P2b.1 四维成本归因账本（inference_usage）;auditor tier 只读、org 行级隔离。

/** 用量/成本读侧统一过滤（任一维省略 = 不过滤;时间窗 RFC3339 半开 [since, until)）。 */
export interface UsageFilters {
  /** 时间下界（RFC3339,含）。 */
  since?: string;
  /** 时间上界（RFC3339,不含）。 */
  until?: string;
  model?: string;
  provider?: string;
  /** 应用维（project_id）。 */
  project?: string;
  /** 密钥维（virtual_key_id）。 */
  vkey?: string;
}

/** 某币种的成本小计（账本可混 usd/cny,故成本恒按币种分桶,绝不跨币种相加）。 */
export interface CurrencyCostEntry {
  currency: Currency;
  total_cost: number;
  requests: number;
}

/** 用量概览 KPI：token/请求合计 + 缺价行数 + 按币种成本。 */
export interface UsageSummaryBody {
  requests: number;
  input_tokens: number;
  output_tokens: number;
  reasoning_tokens: number;
  cached_tokens: number;
  cache_write_tokens: number;
  /** 缺价行数（D4：未配价不超收,单独计、不混入成本）。 */
  unpriced_requests: number;
  cost_by_currency: CurrencyCostEntry[];
}

/** 用量时序一桶（`bucket` = 该桶起点 RFC3339 瞬时;成本不入时序）。 */
export interface UsageSeriesEntry {
  bucket: string;
  requests: number;
  input_tokens: number;
  output_tokens: number;
}

/** GET /admin/usage/{org}：概览 + 时序。 */
export interface UsageResponse {
  org_id: string;
  summary: UsageSummaryBody;
  /** 时序归桶粒度回显（hour|day）。 */
  bucket: string;
  series: UsageSeriesEntry[];
}

/** 一条调用明细（单行全字段 = 单次 raw metadata 下钻数据）。 */
export interface InferenceLogEntry {
  inference_id: string;
  team_id: string;
  project_id: string;
  virtual_key_id: string;
  model: string;
  provider: string | null;
  /** 该次请求实际路由到的上游真实模型名（影射别名如 `claude-sonnet-5` → `deepseek-v4-flash`）；
   *  `null` = 别名即真名（真实模型直连）或迁移前历史行。对所有账户可见（别名是给客户的便利设置，不对客户保密）。 */
  upstream_model: string | null;
  input_tokens: number;
  output_tokens: number;
  reasoning_tokens: number;
  cached_tokens: number;
  cache_write_tokens: number;
  cost: number | null;
  currency: string | null;
  price_provenance: string | null;
  /** 落账时刻（RFC3339）。 */
  created_at: string;
}

/** GET /admin/logs/{org}：调用明细（倒序）。 */
export interface LogsResponse {
  org_id: string;
  count: number;
  entries: InferenceLogEntry[];
}

/** 成本归因拆分维（账号维=作用域 org 恒定,不入此列）。 */
export type CostDimension = "app" | "team" | "vkey" | "model" | "provider";

/** 成本归因一桶（维度取值 × 币种;缺价行 currency/total_cost = null）。 */
export interface CostBucketEntry {
  key: string;
  currency: string | null;
  total_cost: number | null;
  total_input: number;
  total_output: number;
  requests: number;
}

/** GET /admin/cost/{org}：按维度 × 币种成本归因。 */
export interface CostResponse {
  org_id: string;
  /** 拆分维回显。 */
  by: string;
  count: number;
  buckets: CostBucketEntry[];
}

// ── GET /admin/models（P2 模型与供应商：内置接入矩阵目录）──
// 源：crates/fflocore-gateway/src/admin.rs（ModelCatalogEntry / ModelsResponse）。
// 数据 = 编译期 MATRIX（≥40 家）+ discovery Resolver 富集能力/刊例价;auditor tier 只读、无 DB。

/** provider 接入方式:native（复用 TZ 原生）/ shim（OpenAI 兼容 + 自定义 base_url）。 */
export type ProviderKind = "native" | "shim";

/** 厂商类别（纯展示,目录按此汇总；与 kind 正交）。 */
export type ProviderCategory = "overseas_native" | "cn_native" | "aggregator";

/** 一条模型目录项(复用 Capability 类型,即 discovery 能力 + 刊例价)。 */
export interface ModelCatalogEntry {
  alias: string;
  provider_key: string;
  kind: ProviderKind;
  /** 厂商类别（overseas_native / cn_native / aggregator）。 */
  category: ProviderCategory;
  tz_type: string;
  upstream_model: string;
  api_base: string | null;
  note: string;
  failover_timeout_ms: number | null;
  capability: Capability;
}

/** GET /admin/models：内置接入矩阵目录(去重 provider ≥40)。 */
export interface ModelsResponse {
  count: number;
  models: ModelCatalogEntry[];
}

// ── 模型库 overlay（运行期热加载价表/能力覆盖：改价补价免重建网关）──
// 源：crates/fflocore-gateway/src/admin/catalog.rs（OverlayExportResponse / UploadOverlay*）+
// crates/fflocore-discovery/src/overlay.rs（OverlayDiff / PriceChange）。

/** `GET /admin/model-library/overlay`(operator+ 只读)：当前运行期 overlay 原文 + 元信息。 */
export interface OverlayExportResponse {
  /** 是否配了 overlay 文件路径(FFLOCORE_MODEL_LIBRARY_OVERLAY)；false → content 为模板、上传 409。 */
  configured: boolean;
  /** overlay 文件路径(仅路径,无凭证)；未配为 null。 */
  path: string | null;
  /** 当前 overlay TOML 全文(文件不存在 → 空模板,供首次填写)。 */
  content: string;
  /** content 解析出的价条目数(0 = 空 overlay,纯内置)。 */
  price_count: number;
  override_count: number;
  /** 当前 content 的版本指纹(乐观并发)：上传时回带为 expected_version,期间被他人改则 409。 */
  version: string;
}

/** `PUT /admin/model-library/overlay` 入参：完整 overlay TOML 文本(**替换式**,非增量)。 */
export interface UploadOverlayRequest {
  /** overlay TOML 全文(含 [[price]] / [[override]] 两段)。空串/纯注释 = 清空 overlay(回退纯内置)。 */
  content: string;
  /** 乐观并发(G1)：上次 GET 拿到的 version。不符当前在盘 → 409。 */
  expected_version?: string;
  /** 显式越闸(G1)：未带 expected_version 时强行盲写已有非空 overlay(放弃并发保护)。默认 false。 */
  force?: boolean;
  /** 试运行(G2)：只校验 + 返回 diff,**不写盘、不热换、不审计**。 */
  dry_run?: boolean;
}

/** 价「改动」明细：同 (provider, model) 键的价从 old 改为 new(带新旧全价供肉眼核量级)。 */
export interface PriceChange {
  /** 条目标识 `provider/model`(空 provider 显示为 `""`,醒目其走空键兜底)。 */
  label: string;
  old: Pricing;
  new: Pricing;
}

/** overlay 上传前条目级变更预览(dry-run)：价/override 各 新增/改/删 三栏(删除栏=防静默删安全闸)。 */
export interface OverlayDiff {
  prices_added: string[];
  prices_changed: PriceChange[];
  prices_removed: string[];
  overrides_added: string[];
  overrides_changed: string[];
  overrides_removed: string[];
}

/** `PUT /admin/model-library/overlay` 出参：生效计数 + 落盘路径 + 版本 + 变更预览。 */
export interface UploadOverlayResponse {
  /** 是否已真正落盘热换(false = dry_run 预览,未改任何状态)。 */
  applied: boolean;
  price_count: number;
  override_count: number;
  path: string;
  /** 生效后的版本指纹(dry_run 时 = 当前在盘版本,未变)。下次上传回带做乐观并发。 */
  version: string;
  /** 相对当前在盘 overlay 的条目级变更(新增/改/删)。dry_run 与真实上传都返回。 */
  diff: OverlayDiff;
}

/** overlay 历史一条快照的元信息(G4 回滚选择用)。源：catalog.rs OverlayHistoryEntry。 */
export interface OverlayHistoryEntry {
  /** 内容版本指纹(= 回滚目标键;与 GET overlay 的 version 同口径)。 */
  version: string;
  /** 快照保存时间(unix epoch 毫秒;前端格式化为本地时间)。 */
  saved_at_ms: number;
  /** 快照保存时间(ISO-8601 UTC,后端已格式化)。 */
  saved_at: string;
  /** 该快照解析出的价/override 条目数(回滚前核量级)。 */
  price_count: number;
  override_count: number;
}

/** `GET /admin/model-library/overlay/history`(operator+ 只读)：overlay 历史版本列表 + 当前在盘版本。 */
export interface OverlayHistoryResponse {
  configured: boolean;
  path: string | null;
  /** 当前在盘 overlay 版本(= 列表里哪条是"现在";回滚到它 = no-op)。 */
  current_version: string;
  /** 历史快照,最新在前。空 = 尚无历史(从未二次上传过或刚被清理)。 */
  history: OverlayHistoryEntry[];
}

/** `POST /admin/model-library/overlay/rollback`(superadmin) 入参：回滚到某历史版本。 */
export interface RollbackOverlayRequest {
  /** 目标历史版本指纹(history 列表里的 version)。 */
  version: string;
  /** 试运行：只回 diff 预览,不写盘/不热换/不审计。 */
  dry_run?: boolean;
}

// ── GET /admin/live-models（P3 已接入模型：活配置实际声明的可路由模型集）──
// 源：crates/fflocore-gateway/src/admin.rs（LiveModelsResponse 等）。数据 = parse 活配置文件
// (FFLOCORE_TZ_CONFIG) 的 [models.*];auditor tier 只读、无 DB。区别于 /admin/models 的编译期全量矩阵。

/** 活配置里一条模型的某个后端 provider(failover 候选之一)。 */
export interface LiveModelProvider {
  /** 配置 providers.<name> 的 name(路由引用键,多为 MATRIX provider_key)。 */
  name: string;
  /** TZ provider type(如 openai / anthropic / deepseek)。 */
  tz_type: string;
  /** 出栈上游真实模型名。 */
  upstream_model: string;
  /** api_key_location 的 default dynamic::<slot> 槽名(凭证库可填的键);env-only/缺省/非 dynamic → null。 */
  api_key_slot: string | null;
}

/** 基名行下挂的协议原生变体(base#<token>)线路视图:变体不单列成行,但它在活配置里有**自己的**
 *  routing 链与 provider 条目(往往正是同上游多账号那条长链)。 */
export interface LiveModelVariant {
  /** 协议 token(= native_protocols 里的同一个值,如 anthropic)。 */
  protocol: string;
  /** 变体在活配置里的完整别名(base#token);改这条链要按它定位 [models."<alias>"]。 */
  alias: string;
  /** 该变体自己的 failover 顺序(与基名行的 routing 各自独立)。 */
  routing: string[];
  /** 该变体自己的 provider 明细(含各自的 api_key_slot)。 */
  providers: LiveModelProvider[];
}

/** 活配置里一条可路由模型(映射自 [models.<alias>])。 */
export interface LiveModelEntry {
  /** 客户端调用名(= L0 路由键 / TZ 别名)。 */
  alias: string;
  /** failover 顺序的 provider 名列表。 */
  routing: string[];
  providers: LiveModelProvider[];
  /** 能力 + 刊例价(按主 provider 经内置种子富集;miss 留空,不臆造)。 */
  capability: Capability;
  /** 该基名额外原生支持的非-chat 协议 token(决策③,如 ["anthropic"]):由折叠掉的 base#<token> 内部变体推出。
   *  空/缺省 = 仅 chat(其它协议靠翻译)。客户端始终调基名,网关据入口协议自动选原生/翻译。 */
  native_protocols?: string[];
  /** 上述各原生变体的**线路链明细**(与 native_protocols 一一对应、同序)。基名行的 providers 只是 chat
   *  那条路;走 messages 原生的请求实际吃的是这里的链——展示线路/统计凭证槽引用都必须把它算进来。 */
  native_variants?: LiveModelVariant[];
}

/** GET /admin/live-models：活配置声明的已接入可路由模型集。 */
export interface LiveModelsResponse {
  /** 是否配了活配置源(FFLOCORE_TZ_CONFIG)。false → models 空,引导去发现向导接入。 */
  configured: boolean;
  /** 活配置文件路径(仅路径、无凭证);未配为 null。 */
  config_path: string | null;
  /** 当前 L4 内核状态(ready / degraded / not_loaded):提示「文件声明 vs 内核已加载」一致性。 */
  kernel_status: string;
  count: number;
  models: LiveModelEntry[];
}

// 源：crates/fflocore-gateway/src/admin/catalog.rs（CapabilityScanResponse / LiveModelCapabilityGap）。
// 可用模型能力补全扫描：缺窗口查 OpenRouter 在线目录给建议（可自动填、拼成 overlay 片段），
// 缺价同查 OpenRouter 给**建议价**（USD/1M，非原厂官网刊例价；仅建议、须人工核对后经 overlay 上传才生效）。

/** 缺价模型的 OpenRouter 建议价（USD、每百万 token）。仅建议——绝不自动生效，须人工核对官网刊例价。 */
export interface SuggestedPrice {
  /** 恒 "usd"（OpenRouter 报价币种）。国产人民币口径模型不应直接采用。 */
  currency: string;
  input: number;
  output: number;
  cache_read?: number;
  cache_write?: number;
  /** 建议来源（恒 "openrouter"）。 */
  source: string;
}

export interface LiveModelCapabilityGap {
  /** 客户端调用名（TZ 别名）。 */
  alias: string;
  /** 主 provider（routing[0]，否则首个）—— = overlay / 计费查价键。 */
  provider_key: string;
  /** 出栈上游真实模型名（查 OpenRouter / 作 overlay model_id 键）。 */
  upstream_model: string;
  /** 缺上下文窗口。 */
  missing_context: boolean;
  /** 缺价。 */
  missing_price: boolean;
  /** OpenRouter 查到的上下文窗口建议（仅缺窗口且命中时有值；可自动填、无计费风险）。 */
  suggested_context?: number;
  /** OpenRouter 建议价（仅缺价且命中且 input/output 均 >0 时有值；须人工核对官网价后经 overlay 落地）。 */
  suggested_price?: SuggestedPrice;
  /** 说明（建议来源 / 待办性质）。 */
  note: string;
}

export interface CapabilityScanResponse {
  configured: boolean;
  scanned: number;
  gaps: LiveModelCapabilityGap[];
  /** 可自动补窗口（OpenRouter 命中）的条数。 */
  context_fillable: number;
  /** 缺价待人工确认的条数。 */
  price_gap_count: number;
  /** 其中拿到 OpenRouter 建议价的缺价条数（≤ price_gap_count；其余仍须人工查官网）。 */
  price_fillable: number;
  /** 「可自动补窗口」建议拼成的 overlay [[override]] 片段——superadmin 贴进 overlay 草稿 dry-run 后上传即生效。 */
  context_overlay_fragment: string;
  /** 建议价拼成的 overlay [[price]] 片段（USD/1M，**非原厂官网刊例价**）——上传前须逐条人工核对。无建议 → 空串。 */
  price_overlay_fragment: string;
  note: string;
}

// 源：crates/fflocore-gateway/src/admin/network.rs。局域网 HTTPS 域名一键同步：探测本机网卡 IP + 写 Cloudflare DNS。
export interface LocalIpCandidate {
  /** 网卡名（如 en0/en10），同一网段可能有多张卡，需人工分辨该用哪个。 */
  interface: string;
  ip: string;
}

export interface CloudflareDnsSyncResponse {
  zone_id: string;
  zone_name: string;
  record_id: string;
  /** true = 此前无 A 记录、本次新建；false = 改的已有记录。 */
  created: boolean;
  content: string;
}

// ── PUT /admin/providers/{alias}/routing（重排 provider failover 顺序）──

/** PUT /admin/providers/{alias}/routing 出参：重排后的 failover 顺序 + 热重载结果。 */
export interface SetRoutingResponse {
  alias: string;
  /** 重排后的 failover 顺序(首个为主 provider)。 */
  routing: string[];
  kernel_status: string;
  note: string;
}

// ── GET /admin/tenants/{org}（P3 密钥与租户：组织树只读）──
// 源：crates/fflocore-gateway/src/admin.rs（TenantTreeResponse 等）。
// operator tier 只读、org 行级隔离;VirtualKey **绝不含 key_hash**。

export interface TenantOrgInfo {
  id: string;
  name: string;
  created_at: string;
}

/** GET /admin/orgs：全部企业租户清单(用量页多选组织)。 */
export interface OrgsResponse {
  count: number;
  orgs: TenantOrgInfo[];
}

export interface TeamInfo {
  id: string;
  name: string;
  created_at: string;
}

export interface ProjectInfo {
  id: string;
  /** 归属部门。 */
  team_id: string;
  name: string;
  created_at: string;
}

/** 虚拟 Key 治理元数据（**无 key_hash**——后端只存 hash、绝不出帧）。 */
export interface VirtualKeyInfo {
  id: string;
  team_id: string;
  project_id: string;
  /** 模型白名单。 */
  allowed_models: string[];
  /** 人类可读名称/备注（如使用人/用途）；空串 = 未命名。 */
  label: string;
  disabled: boolean;
  created_at: string;
}

/** GET /admin/tenants/{org}：组织树(Org→Team→Project→VirtualKey)。 */
/** PUT 改名回执(team/project;org 改名回完整 TenantOrgInfo)。 */
export interface RenamedInfo {
  id: string;
  name: string;
}

/** `DELETE /admin/tenants/{org}` 回执：级联删除摘要（superadmin/不可逆）。
 *  `dry_run=true` 时各 `*_deleted`/`*_purged`/`*_cleaned` 栏语义变为「落地后将删除/将清除」
 *  （同 `ApplyDraftResponse` 的 dry-run 双语义约定）。 */
export interface DeleteOrgResponse {
  org_id: string;
  teams_deleted: number;
  projects_deleted: number;
  vkeys_deleted: number;
  /** 是否清了留存内容（false = 未配 CH 或 purge_content=false）。预览时 = 落地是否将清除。 */
  content_purged: boolean;
  /** 预览时恒 0——S3 级联删除无只读计数 API，对象数须实删才知。 */
  s3_objects_deleted: number;
  /** 外科清掉的配置文件 per-org 类别数（routing/byok/retention/mining/guardrail/credentials）。 */
  config_rows_cleaned: number;
  note: string;
  /** 本次是否为 dry-run 预览：true = 未删任何数据，以上各栏是「将删除」而非「已删除」。 */
  dry_run: boolean;
  /** 启用中 vkey 数（活跃资源闸口径）。预览时 >0 且未带 force → 落地将被拒（见 blockers）。 */
  enabled_vkeys: number;
  /** 按当前参数落地将被哪些护栏拒绝（原文案）。空 = 落地将放行；真实删除路径恒空。 */
  blockers: string[];
}

export interface TenantTreeResponse {
  org_id: string;
  /** 租户根(null = 该 org 不存在)。 */
  org: TenantOrgInfo | null;
  teams: TeamInfo[];
  projects: ProjectInfo[];
  vkeys: VirtualKeyInfo[];
}

// ── GET /admin/budgets/{org}（P3 分层预算只读）──
// 货币/阈值为 Decimal 转串(保精度),前端 Number() 解析。spent 为账本实算已用(非 used 列)。

/** 一条分层预算 + 窗口内实算已用。 */
export interface BudgetEntry {
  id: string;
  /** 作用域层级：org / team / project / virtual_key。 */
  scope_level: string;
  scope_id: string;
  /** 预算上限(货币串)。 */
  amount: string;
  /** 当前重置窗口内已用(货币串,账本聚合)。 */
  spent: string;
  /** daily / monthly / null(不重置)。 */
  reset_window: string | null;
  /** 软阈占比 0..1(告警);null = 无。 */
  soft_threshold: string | null;
  /** 硬阈占比 0..1(402 阻断);null = 缺省 1.0。 */
  hard_threshold: string | null;
}

/** GET /admin/budgets/{org}：四层预算 + 实算已用。 */
export interface BudgetsResponse {
  org_id: string;
  count: number;
  budgets: BudgetEntry[];
}

/** POST /admin/tenants/{org}/budgets 入参(货币/阈值为串,保精度)。 */
export interface SetBudgetPayload {
  scope_level: string;
  scope_id: string;
  amount: string;
  soft_threshold?: string;
  hard_threshold?: string;
  reset_window?: string;
}

/** POST /admin/tenants/{org}/budgets 出参。 */
export interface SetBudgetResponse {
  id: string;
  scope_level: string;
  scope_id: string;
  note: string;
}

/** DELETE /admin/tenants/{org}/budgets/{id} 出参。 */
export interface DeleteBudgetResponse {
  id: string;
  deleted: boolean;
  note: string;
}

// ── POST /admin/tenants/{org}/vkeys（P3 虚拟 Key 签发 + 停用/启用）──

/** 签发出参:vkey 元数据 + **一次性明文密钥**(secret 只此一次,之后无法再取)。 */
export interface IssuedVkeyResponse {
  id: string;
  team_id: string;
  project_id: string;
  allowed_models: string[];
  /** 人类可读名称/备注；空串 = 未命名。 */
  label: string;
  disabled: boolean;
  created_at: string;
  /** ⚠️ 明文密钥,只在签发时返回一次。 */
  secret: string;
  note: string;
}

/** 停用/启用出参。 */
export interface VkeyStateResponse {
  id: string;
  disabled: boolean;
  note: string;
}

/** 更新出参:治理元数据(**无明文/hash**)。改部门/项目/白名单后回最新态。 */
export interface UpdatedVkeyResponse {
  id: string;
  team_id: string;
  project_id: string;
  allowed_models: string[];
  /** 人类可读名称/备注；空串 = 未命名。 */
  label: string;
  disabled: boolean;
  note: string;
}

// ── 企业 P1（plan W4/W5，契约 D3/D5）：join code 管理 + 组织策略档案 ──

/** `POST /admin/tenants/{org}/join-codes` 签发出参:**明文接入码只此一次**(之后仅存 hash)。 */
export interface IssuedJoinCodeResponse {
  id: string;
  team_id: string;
  project_id: string;
  allowed_models: string[];
  label: string;
  created_at: string;
  /** 有效期截止(服务端时钟判过期)。 */
  expires_at: string;
  /** ⚠️ 明文接入码(`jc_`+64hex),只此一次;经安全渠道交付使用方。 */
  code: string;
  note: string;
}

/** `GET /admin/tenants/{org}/join-codes` 列表项:元数据视图,**结构上无明文/hash 位**。 */
export interface JoinCodeView {
  id: string;
  team_id: string;
  project_id: string;
  allowed_models: string[];
  label: string;
  created_by: string;
  created_at: string;
  expires_at: string;
  used_at: string | null;
  revoked_at: string | null;
  /** 历史关联(不因 vkey 停用清空):丢响应恢复按它定位孤儿席位(契约 D4)。 */
  used_by_vkey_id: string | null;
  /** pending / used / revoked / expired(判定序 revoked → used → expired)。 */
  status: "pending" | "used" | "revoked" | "expired";
}

/** `DELETE /admin/tenants/{org}/join-codes/{id}` 吊销出参。吊销**不停用**已兑换出的席位。 */
export interface JoinCodeRevokeResponse {
  id: string;
  status: "revoked";
  note: string;
}

/** org 策略档案出参(GET/PUT 共用)。`document` 为服务端 JSONB 正则化正文——同 revision 逐字节相同。 */
export interface OrgProfileResponse {
  org_id: string;
  revision: number;
  document: unknown;
  updated_at: string;
}

// ── 上游凭证（全局共享，网关持密；superadmin）──
// GET /admin/credentials（列已配 slot 名，0 明文）· PUT /admin/credentials（设一条）·
// DELETE /admin/credentials/{slot}（删一条）。落盘走 file 后端 [__global__] 表 + 即时生效。

/** GET /admin/credentials：已配全局凭证 slot 名（**只名不值**）+ 是否可落盘。 */
export interface CredentialsListResponse {
  /** 后端是否可落盘(file + 配了 FFLOCORE_TENANT_CREDENTIALS);false 时 slots 恒空。 */
  writable: boolean;
  /** 已配全局凭证 slot 名(排序,无值)。 */
  slots: string[];
  /**
   * 凭证轮换池成员映射:`成员 slot → 池 base`。轮换成员不被模型 config 直接引用(运行时才由轮换覆写
   * 基槽在用),故据此标为「轮换成员 → base」而非「未被引用」、并禁用删除。无轮换 → 空对象。
   */
  rotation?: Record<string, string>;
  /** 活轮换池(base 排序、成员保序)——轮换池编辑器的渲染源;与 `rotation` 是同份数据的两种投影。 */
  rotation_pools?: RotationPoolView[];
  /** 轮换池能否从控制台改(= 网关配了 FFLOCORE_CREDENTIAL_ROTATION_FILE);false = 只读 inline env。 */
  rotation_writable?: boolean;
  /** 当前池集的乐观并发令牌(16 hex)。保存轮换池时原样回带,不符即 409——防两个编辑者互相静默覆盖。 */
  rotation_version?: string;
  note: string;
}

/**
 * 一个凭证轮换池(同 provider 多账号负载均衡)：base 槽 + 逐请求轮询的成员槽有序表。
 * 与模型的 routing 链是**两套机制**——链是顺序 failover(链首吃全部流量、其余报错后接力),
 * 池才是逐请求 round-robin 的负载均衡(换的是 base 槽的**值**,候选条目一个不变)。
 */
export interface RotationPoolView {
  /** 基槽名 = 模型 provider 条目 `dynamic::<base>` 引用的那个槽;运行时其值被覆写为某成员的值。 */
  base: string;
  /** 成员槽有序表(>=2);顺序即轮询序,重复出现 = 粗粒度加权。含 base 自身 base 那把 key 才参与轮转。 */
  members: string[];
}

/** PUT /admin/credentials 出参（**不含** secret）。 */
export interface SetCredentialResponse {
  slot: string;
  note: string;
}

/** DELETE /admin/credentials/{slot} 出参。 */
export interface DeleteCredentialResponse {
  slot: string;
  /** 级联时摘掉这条线路后**仍存活**的模型（还有别的 provider 可路由）。 */
  updated_models?: string[];
  /** 级联时**被整个删除**的模型（摘掉这条线路后已无 provider 可路由）。 */
  removed_models?: string[];
  note: string;
}

// ── GET /admin/ratelimits/{org}（P3 per-VKey 限流规则只读）──
// 限流是 config 驱动(FFLOCORE_RATE_LIMITS + Redis)、无 DB 表;读侧从限流闸纯内存内省**已配规则**,
// 不含 Redis 实时滑窗用量(本片只读范围)。规则按 vkey id 全局键控,仅对本 org 树内 vkey 标注(org 隔离)。

/** 一条 per-VKey 已配限流规则。 */
export interface RateLimitRule {
  vkey_id: string;
  team_id: string;
  project_id: string;
  /** vkey 自身是否已停用(停用键限额无实际意义,仅展示上下文)。 */
  disabled: boolean;
  /** RPM 上限;null = 不限。 */
  rpm: number | null;
  /** TPM 上限;null = 不限。 */
  tpm: number | null;
  /** 是否有显式限流配置项(区分「显式配了但某指标无上限」vs「根本无规则」)。 */
  configured: boolean;
}

/** GET /admin/ratelimits/{org}：本租户各 vkey 已配限流规则 + 限流子系统状态。 */
export interface RateLimitsResponse {
  org_id: string;
  /** 限流闸是否启用(配了 FFLOCORE_REDIS_URL + FFLOCORE_RATE_LIMITS)。 */
  enabled: boolean;
  /** 限流子系统健康文案(与 /readyz 同源):ok / degraded: redis unreachable / disabled。 */
  status: string;
  count: number;
  rules: RateLimitRule[];
}

/** PUT /admin/ratelimits/{org} 入参(阶段二)：设某 vkey 的 RPM/TPM 限额。replace 语义——
 *  提供的 rpm/tpm 即新完整规则;两者皆 null → 移除该 vkey 限额行(回落不限)。 */
export interface SetRateLimitRequest {
  vkey_id: string;
  /** 新 RPM 上限;null = 不限该指标。 */
  rpm: number | null;
  /** 新 TPM 上限;null = 不限该指标。 */
  tpm: number | null;
}

// ── GET/PUT /admin/routing/{org}（实时降本路由模式开关，B2/B3）──
// 源：crates/fflocore-gateway/src/admin.rs（RoutingStatusResponse / RoutingCategorySummary / SetRoutingModeRequest）。
// operator tier；{org} 保留值 "default" 指 FFLOCORE_ROUTING_POLICIES 里无 org_id 的默认策略行。
// 语义降本档（类别 + 余弦阈值）可经控制台 CRUD 编辑（Option A）；条件路由规则的编辑仍在 TOML（留 GA）。

/** 实时路由模式（可经 PUT 热切，免重启）：
 *  off=不路由(直连原模型,不降本) / shadow=影子(embed 算余弦、记录决策但不真改写不改计费,供观测调参) /
 *  live=真降本(过阈值即按 target_model 改写路由)。读到 "none" = 该 org 无策略行(不可切,须先在 TOML 配置)。 */
export type RoutingMode = "off" | "shadow" | "live";

/** 语义类别摘要（无 secrets）。含 utterances 供控制台编辑（话术非密、基数有界）。 */
export interface RoutingCategorySummary {
  name: string;
  /** ROI 观测标签:cheap | strong | unknown。 */
  tier: string;
  /** 命中该类别时改写到的目标模型(便宜/强模型)。 */
  target_model: string;
  /** 该类别示例语句（命中标签集；编辑话术时回填）。 */
  utterances: string[];
}

/** 条件路由谓词树（与后端 ConditionSeed 同构：内部 tag `type` + snake_case，递归）。
 *  叶子=tag(归因标签)/model(入口模型名)/tenant(租户维)；分支=all($and)/any($or)/not($not)。
 *  op=eq|neq|prefix|contains|in；tenant.field=org|team|project|virtual_key。 */
export type Condition =
  | { type: "all"; conditions: Condition[] }
  | { type: "any"; conditions: Condition[] }
  | { type: "not"; condition: Condition }
  | { type: "tag"; key: string; op: string; value: string }
  | { type: "model"; op: string; value: string }
  | { type: "tenant"; field: string; value: string };

/** 条件路由规则摘要（无 secrets）：忠实 when 树。
 *  C（完整递归编辑）：控制台递归编辑器可直编任意嵌套 when（无可编辑性闸）。 */
export interface ConditionalRuleSummary {
  /** 规则在该 org conditional 数组里的位置（首命中即定的顺序；CRUD 寻址键）。 */
  index: number;
  name: string | null;
  target_model: string;
  /** 忠实谓词树（递归编辑器还原 / 编辑）。 */
  when: Condition;
}

/** POST /admin/routing/{org}/conditional 入参：新规则（when 必填、任意嵌套树）。 */
export interface AppendConditionalRequest {
  name?: string | null;
  target_model: string;
  when: Condition;
}

/** PUT /admin/routing/{org}/conditional/{idx} 入参：when 省略=仅改 name/target_model（保全原树字节）。 */
export interface UpdateConditionalRequest {
  name?: string | null;
  target_model: string;
  when?: Condition | null;
}

/** PUT /admin/routing/{org}/semantic/threshold 入参：余弦阈值（0 < t <= 1）。 */
export interface SetSemanticThresholdRequest {
  score_threshold: number;
}

/** PUT /admin/routing/{org}/semantic/categories/{name} 入参（name 走路径）。 */
export interface UpsertCategoryRequest {
  utterances: string[];
  target_model: string;
  tier: string;
}

/** GET/PUT /admin/routing/{org}：当前模式 + 策略摘要（无 secrets）。 */
export interface RoutingStatusResponse {
  org_id: string;
  /** "off"|"shadow"|"live"，或 "none"（该 org 无策略行）。 */
  mode: string;
  /** 路由是否已配（FFLOCORE_ROUTING_POLICIES 在）。false → 实时路由未启用。 */
  configured: boolean;
  /** 条件路由规则条数（= conditional.length；保留供摘要展示）。 */
  conditional_rules: number;
  /** 条件路由规则全量（忠实谓词树，供控制台 CRUD）。 */
  conditional: ConditionalRuleSummary[];
  /** 语义降本类别（cheap/strong → target_model）。 */
  semantic_categories: RoutingCategorySummary[];
  /** 语义路由余弦阈值（过阈即路由）;无语义档为 null。 */
  score_threshold: number | null;
}

// ── Playground 协议标签 ──
export type PlaygroundProtocol = "chat" | "responses" | "anthropic" | "gemini";

// ── 数据流程（内容留存读取层 P5.1,auditor 只读）──

/** CH `inference_records` 一行元数据（对齐后端 RecordMeta,reader.rs）。 */
export interface RetentionRecordMeta {
  org_id: string;
  /** CH DateTime64(3,'UTC') 串,如 `"2026-06-11 01:41:49.883"`——**UTC**,展示须转沪时区。 */
  ts: string;
  trace_id: string;
  request_id: string;
  team_id: string;
  project_id: string;
  virtual_key_id: string;
  model: string;
  provider: string;
  finish_reason: string;
  /** 0/1。 */
  streaming: number;
  input_tokens: number;
  output_tokens: number;
  reasoning_tokens: number;
  cached_tokens: number;
  cache_write_tokens: number;
  /** 写侧当前恒 null(费用在 PG 账本,见用量页);Decimal 引号串保精度。 */
  cost_usd: string | null;
  latency_ms: number | null;
  /** 路由决策串,四形态:裸模型名(未改写)/`shadow:`/`fallback:`/`<kind>:`,按前缀解析。 */
  route_decision: string;
  /** 该行实际档位 off|metadata|full(降级后反映实存)。 */
  retention_tier: string;
  req_s3_key: string;
  resp_s3_key: string;
  thinking_s3_key: string;
  /** 捕获时 PII 脱敏是否真实生效(0/1;旧行缺列=0 按未脱敏对待)。 */
  redacted_at_capture: number;
}

/** keyset 续传游标(上页末行 ts+trace_id,须成对回传)。 */
export interface RetentionCursor {
  ts: string;
  trace_id: string;
}

/** GET /admin/retention/{org} 一页(rows 按 ts 倒序;next_cursor=null 即末页)。 */
export interface RetentionPage {
  rows: RetentionRecordMeta[];
  next_cursor: RetentionCursor | null;
}

/** 留存检索过滤(全部可选收窄;时间为 CH UTC 串闭区间)。 */
export interface RetentionSearchFilters {
  team_id?: string;
  project_id?: string;
  virtual_key_id?: string;
  model?: string;
  provider?: string;
  from_ts?: string;
  to_ts?: string;
  /** 单页上限,后端 clamp ≤500。 */
  limit?: number;
  cursor?: RetentionCursor;
}

/** 回放脱敏横幅(按行内持久化真值,绝不高估)。 */
export interface RetentionRedactionNote {
  tier: string;
  redacted_at_capture: boolean;
  note: string;
}

/** GET …/{trace}/replay 回放包:metadata 档行三内容字段为 null(诚实降级)。 */
export interface RetentionReplayBundle {
  meta: RetentionRecordMeta;
  request: unknown | null;
  response: unknown | null;
  thinking: unknown | null;
  redaction_note: RetentionRedactionNote;
}

/** 汇总时序桶粒度(B3):hour 整点对齐,day 按沪自然日(后端钉死 Asia/Shanghai)。 */
export type RetentionBucket = "hour" | "day";

/** 汇总总量行:calls=0 时三项时延为 null(CH NULL → 诚实缺值,NULL≠0)。 */
export interface RetentionSummaryTotals {
  calls: number;
  input_tokens: number;
  output_tokens: number;
  reasoning_tokens: number;
  cached_tokens: number;
  cache_write_tokens: number;
  avg_latency_ms: number | null;
  p50_latency_ms: number | null;
  p95_latency_ms: number | null;
}

/** 单维分布行(model/provider/route_decision 共用):tokens=五维 token 总和。
 *  按 calls 降序、每维 Top 50(后端 MAX_DIM_ROWS 上限,超出截断)。 */
export interface RetentionDimRow {
  key: string;
  calls: number;
  tokens: number;
}

/** 时序行:bucket 是**沪时区本地时间串**(hour=`YYYY-MM-DD HH:00:00`/day=`YYYY-MM-DD`),
 *  与检索行的 UTC ts 不同——直接展示,不得再做时区换算。 */
export interface RetentionSeriesRow {
  bucket: string;
  calls: number;
  tokens: number;
}

/** 留存档位(off=不留/metadata=仅元数据/full=含原文冷存)。 */
export type RetentionTier = "off" | "metadata" | "full";

/** per-org 档位覆盖行。 */
export interface RetentionTierOverride {
  org_id: string;
  tier: RetentionTier;
}

/** per-org guardrail PII 覆盖行(pii_active=该 org 是否启用 PII 脱敏)。 */
export interface RetentionGuardrailOverride {
  org_id: string;
  pii_active: boolean;
}

/** guardrail PII 脱敏状态(默认 + per-org 覆盖)。default_pii_active=false 含「未配 guardrail」。 */
export interface RetentionGuardrailConfig {
  default_pii_active: boolean;
  overrides: RetentionGuardrailOverride[];
}

/** `GET /admin/retention-config`(B4a)：留存配置只读内省。boot 期快照——展示配置意图,与 CH 是否在线无关。
 *  auditor tier 只读、无 org 参数(全局视图)。**热切档位是 B4b(未做)**,本视图纯只读。 */
export interface RetentionConfig {
  default_tier: RetentionTier;
  overrides: RetentionTierOverride[];
  mining_optin: string[];
  guardrail: RetentionGuardrailConfig;
}

/** `DELETE /admin/retention/{org}[/{trace}]`(B5,superadmin)删除回执。
 *  scope=tenant 时 trace_id 缺省;hard=true(仅租户级)物理擦除,否则软删标记。 */
export interface RetentionDeleteResponse {
  scope: "tenant" | "trace";
  org_id: string;
  trace_id?: string | null;
  s3_objects_deleted: number;
  note: string;
}

/** GET /admin/retention/{org}/summary 响应(B3,一次请求全返)。 */
export interface RetentionSummary {
  totals: RetentionSummaryTotals;
  by_model: RetentionDimRow[];
  by_provider: RetentionDimRow[];
  by_route_decision: RetentionDimRow[];
  series: RetentionSeriesRow[];
}

/** 汇总过滤(检索收窄维去分页语义 + 桶粒度;limit/cursor 在汇总下无意义)。 */
export interface RetentionSummaryFilters {
  team_id?: string;
  project_id?: string;
  virtual_key_id?: string;
  model?: string;
  provider?: string;
  from_ts?: string;
  to_ts?: string;
  bucket?: RetentionBucket;
}

/** 机械启发式过滤回显（**纯机械**：只看 token 数 / finish_reason，无语义判断）。对齐后端 HeuristicFilter（extract.rs:76）。 */
export interface RetentionHeuristicFilter {
  /** 剔低 token：仅留 output_tokens >= 阈值（null = 不限）。 */
  min_output_tokens: number | null;
  /** 剔失败调用：排除这些 finish_reason（空 = 不排除）。 */
  exclude_finish_reasons: string[];
}

/** `GET /admin/retention/{org}/export`(B6)入参：检索收窄维 + keyset + 两个机械启发式。
 *  时间为 CH UTC 串闭区间（同检索）;cursor 成对回传。 */
export interface RetentionExportFilters {
  team_id?: string;
  project_id?: string;
  virtual_key_id?: string;
  model?: string;
  provider?: string;
  from_ts?: string;
  to_ts?: string;
  /** 单页上限，后端 clamp ≤500。 */
  limit?: number;
  cursor?: RetentionCursor;
  /** 机械启发式：剔 output_tokens < 阈值。 */
  min_output_tokens?: number;
  /** 机械启发式：剔指定 finish_reason（逗号分隔，如 `error,content_filter`）。 */
  exclude_finish_reasons?: string;
}

/** 导出一页（版本化包络，对齐后端 ExportPage extract.rs:92）。
 *  provenance = rows 既有四维列 + 源指针（trace_id / *_s3_key），**无内容体**——原文仍走逐 trace replay。 */
export interface RetentionExportPage {
  /** 版本化契约标识（EXPORT_SCHEMA_VERSION）。 */
  schema_version: string;
  /** D-TTL 锚点：上层据 `ts + 此值` 算衍生 expiry，免与FFLOCore档位漂移。 */
  source_retention_ttl_days: number;
  /** 回显本页实际应用的机械启发式（可复现 / 可审计）。 */
  applied_filter: RetentionHeuristicFilter;
  rows: RetentionRecordMeta[];
  /** keyset 续传（null = 末页）。 */
  next_cursor: RetentionCursor | null;
}

// ───────────────────────── RBAC Step 2b：身份内省 whoami + 租户管理凭证 ─────────────────────────

/** 控制面能力机器名（对齐后端 `Capability::as_str`，ADR 0014/0015 能力表单一真源）。前端据此门控导航/动作。 */
export type AdminCapability =
  | "read_catalog"
  | "read_audit"
  | "read_finance"
  | "operate"
  | "manage_org_credentials"
  | "approve_break_glass"
  | "read_content"
  | "admin";

/** `GET /admin/me` 出参：当前 admin token 解析出的身份（**不含任何 token/hash**）。
 *  控制台「租户登录态」据它自识身份：scope=tenant 则锁定到 org_id、按 role/capabilities 门控；
 *  scope=platform 为我方运营、跨租户。 */
export interface MeResponse {
  /** 凭证来源：`"platform"`（env token，跨租户）/ `"tenant"`（DB 凭证，绑 org）。 */
  scope: "platform" | "tenant";
  /** 功能角色：auditor / operator / owner / superadmin。 */
  role: "auditor" | "operator" | "owner" | "superadmin";
  /** 租户作用域时为该 org；平台凭证为 null。 */
  org_id: string | null;
  /** 租户凭证标签；平台凭证为 null。 */
  label: string | null;
  /** 本角色授予的能力机器名集（服务端真源，前端据此门控）。 */
  capabilities: AdminCapability[];
  /** 审计 actor 串（展示/排障用）。 */
  actor: string;
}

/** `GET /admin/tenants/{org}/admin-credentials` 单条出参（无 hash/明文，对齐后端 AdminCredentialView）。 */
export interface AdminCredentialView {
  id: string;
  org_id: string;
  role: string;
  label: string;
  disabled: boolean;
  created_at: string;
}

/** `POST /admin/tenants/{org}/admin-credentials` 出参：凭证元数据 + **一次性明文**（对齐后端 IssuedAdminCredentialResponse）。 */
export interface IssuedAdminCredentialResponse {
  id: string;
  org_id: string;
  role: string;
  label: string;
  disabled: boolean;
  created_at: string;
  /** ⚠️ 明文凭证——只在签发时返回一次，请立即保存交付。 */
  secret: string;
  note: string;
}

/** `DELETE /admin/tenants/{org}/admin-credentials/{cred}` 出参（对齐后端 DeletedAdminCredentialResponse）。 */
export interface DeletedAdminCredentialResponse {
  id: string;
  note: string;
}

// ───────────────────── RBAC Step 2c：break-glass 内容读取审批（ADR 0015 D6，consent flow）─────────────────────

/** break-glass 请求生命周期状态（对齐后端 store 取值，单一真源）：
 *  - `pending`：平台已发起、待该租户 Owner 审批；
 *  - `approved`：Owner 同意 → 开启 TTL 限时窗口（须再看 `expires_at` 判断是否仍 active）；
 *  - `denied`：Owner 拒绝（终态）；
 *  - `revoked`：任一方提前吊销，窗口立即关闭（终态）；
 *  - `expired`：approved 窗口到期、reaper 已回收（终态）。 */
export type BreakGlassStatus = "pending" | "approved" | "denied" | "revoked" | "expired";

/** break-glass 请求视图（对齐后端 `BreakGlassView`）。`break_glass_key`（migration 0015）= 审批时铸的内容读
 *  key 明文——**仅对原请求者本人回显**且**仅 approved 行**（窗口内取回；过期/拒绝/吊销/他人视角省略该字段）。 */
export interface BreakGlassView {
  id: string;
  org_id: string;
  /** 平台为何要读（排障工单号/事由），进审计、供 Owner 审批判断。 */
  reason: string;
  /** 发起方审计 actor（平台运营）。 */
  requested_by: string;
  status: BreakGlassStatus;
  /** 审批/拒绝方审计 actor（租户 Owner）；未决则为 null。 */
  approved_by: string | null;
  /** 审批后窗口时长（秒），已夹到 [60, 86400]。 */
  ttl_seconds: number;
  requested_at: string;
  /** 审批/拒绝/吊销时刻；pending 则为 null。 */
  decided_at: string | null;
  /** approved 时的窗口到期时刻（RFC3339）；其余状态为 null。 */
  expires_at: string | null;
  /** 颁发的内容读 key 明文：仅原请求者 + approved 行才有（后端按查看者身份决定是否回显）。粘到「内容读取令牌」
   *  处即可读本组织内容；窗口过期自动失效。其余情况后端省略本字段（undefined）。 */
  break_glass_key?: string;
}

/** `POST /admin/tenants/{org}/break-glass` 入参（对齐后端 CreateBreakGlassRequestBody）。 */
export interface CreateBreakGlassBody {
  reason: string;
  /** 审批后窗口时长（秒）；缺省后端取 3600，夹 [60, 86400]。 */
  ttl_seconds?: number;
}

/** `DELETE /admin/tenants/{org}/break-glass/{id}` 出参（对齐后端 DeletedBreakGlassResponse）。 */
export interface DeletedBreakGlassResponse {
  id: string;
  note: string;
}
