//! 指标名常量与有界标签闭集（基数纪律的单一真源）。
//!
//! 🚨 基数纪律：label 只用**有界**维（protocol/provider/model/outcome 闭集）；
//! **绝不**用 trace_id/virtual_key_id/org_id/team_id 当 label——租户级归因走账本（P2b.1）/
//! ClickHouse（P3b），Prometheus 只服务运维聚合。高基数维放 span 属性（P3a.2）。

// ---- 指标名 ----
pub const REQUESTS_TOTAL: &str = "fflocore_requests_total";
pub const REQUEST_DURATION_SECONDS: &str = "fflocore_request_duration_seconds";
pub const BUDGET_BLOCKS_TOTAL: &str = "fflocore_budget_blocks_total";
/// 预算闸 **fail-open 降级**计数（label `reason` 闭集）——预算判定因下游故障无法读取已用额/在途
/// 预留，遂放行（可用性优先于强一致），但这一刻该笔流量**无预算硬闸保护**。
/// - `reason=budget_read`：账本（PG）读四层预算/已用额失败。与鉴权热路径 30s 缓存联动后果最重：
///   PG 故障期内，缓存命中的 vkey 流量**既无预算闸、又无账本行**（计量写同样失败），损失窗口 = 缓存 TTL。
/// - `reason=redis_pending`：多副本分布式在途预留（v2）读 Redis 失败，pending 视为 0；各副本同时
///   fail-open 时突发流量可放大 M 倍（单副本仍有同锁原子预留兜底）。
///
/// 运维告警按 `fflocore_budget_failopen_total` **速率 > 0** 即触发（任一 reason），指示「预算闸正降级运行」。
pub const BUDGET_FAILOPEN_TOTAL: &str = "fflocore_budget_failopen_total";
pub const RATE_LIMITED_TOTAL: &str = "fflocore_rate_limited_total";
/// 上游供应商限速计数（ADR 0018 Layer A）：路由链上**所有** key 都被上游 HTTP 429（独立账号同时被
/// 限）、网关遂回客户端 429 的次数。与 `RATE_LIMITED_TOTAL`（**网关自限**）正交——此计数指"**上游**在
/// 限我们"。运维告警按其**速率 > 0** 即提示「上游配额吃紧，该加 key / 降速 / 配主动自限（Layer C）」。
pub const UPSTREAM_RATE_LIMITED_TOTAL: &str = "fflocore_upstream_rate_limited_total";
/// 上游供应商账户级硬错误计数：路由链上**所有** provider 都因 HTTP 402（账户余额不足 / 额度耗尽 / 欠费）
/// 失败、网关遂回客户端 402 的次数。与 `UPSTREAM_RATE_LIMITED_TOTAL`（限速，瞬时可退避）正交——此计数指
/// "**上游账户欠费**"，非瞬时、重试无用。运维告警按其**速率 > 0** 即提示「某上游账户欠费/额度耗尽，该充值
/// 或摘掉该 provider」。具体 provider 名不当 label（避基数爆炸；查 TZ error 日志定位）。
pub const UPSTREAM_ACCOUNT_ERROR_TOTAL: &str = "fflocore_upstream_account_error_total";
/// 上游模型上下文窗口溢出计数：路由链上**所有** provider 都因 HTTP 400 + 上下文超长错误失败、网关遂回
/// 客户端 400 `context_length_exceeded` 的次数。与 `UPSTREAM_RATE_LIMITED_TOTAL`（瞬时可退避）、
/// `UPSTREAM_ACCOUNT_ERROR_TOTAL`（账户计费）正交——此计数指"**请求装不下**"，重试必然再失败、只能换大
/// 窗口模型或压缩上下文。运维按其**速率 > 0** 即提示「某模型窗口不够用了，该调路由或提醒调用方压缩」。
/// 具体 provider/模型名不当 label（避基数爆炸；查 TZ error 日志定位）。
pub const UPSTREAM_CONTEXT_OVERFLOW_TOTAL: &str = "fflocore_upstream_context_overflow_total";
/// 上游**自称服务的模型**与我们请求的模型不一致（疑被静默换模型）的计数。
///
/// 动机：中转站/聚合平台可以「按贵模型计费、用便宜模型作答」，而客户端看到的 `model` 字段是我们的入口
/// 别名（出栈时统一改写）、账本记的是配置里的上游名——**两处都不是上游自己的说法**。取上游响应原始体里的
/// `model`（`IrResponse::served_model`，需内核开 `include_raw_response`）才能把这个洞补上。
///
/// 口径与限度：
/// - 只比**名字**，且比对前做保守归一（大小写、`vendor/` 前缀、`-YYYYMMDD`/`-latest` 类尾缀）——
///   上游给「更具体的同日版本名」不算换（对齐业界做法：not the same name, however dated or prefixed）。
///   归一规则是**故意从宽**的：宁可漏报，也不要把正常的版本后缀刷成假警报。
/// - 只在**非流式**路径计数：流式侧 TZ 的原始响应走末块人工 chunk 承载，本期未采集
///   （`IrResponse::served_model` 在流式组装里恒 `None`），故本计数**不是**换模型的全量计数。
/// - 模型名**绝不当 label**（基数爆炸）：label 只有 `outcome`（`swapped` / `unavailable`——后者表示
///   上游没给原始响应、无从判断）。具体是谁换的查 TZ 日志与 `/admin/logs` 的账本行。
/// - **分母只含「预期侧已知」的请求**：`Route::Function` 等本就不知预期模型的请求（`expected` 为
///   `None`）一个 label 都不记——它从定义上不在本能力覆盖范围内，记进 `unavailable` 只会把覆盖率
///   缺口记虚。故「`unavailable` / (`swapped` + `unavailable`)」是**在可比对请求上**的覆盖缺口，
///   不是全量请求的覆盖缺口。
pub const UPSTREAM_MODEL_SWAPPED_TOTAL: &str = "fflocore_upstream_model_swapped_total";
/// 上游**失败尝试**的状态码分布：链级失败时，失败树里每个真正发出过请求的叶子按其 HTTP 状态码计一次。
/// 补的是「网关回了 502，但它由什么组成」这个盲区——此前只有 429/402 两个专项计数，5xx/504/连接失败
/// 不可见。label `code` **有界钳位**（白名单 + `1xx`..`5xx` 类桶 + `none` + `server_error`，见 kernel
/// `upstream_code_label` / `SERVER_ERROR_LABEL`），上游行为异常也撑不爆基数。
///
/// 三个特殊标签的语义**互不重叠**，排障时按它们分流：
/// - `server_error` —— 上游回了错，但 TZ 未保留具体码（它把非 {400,401,403,429} 的响应归到不带
///   `status_code` 的 `InferenceServer`）。**5xx / 404 / 529 都落在这里**，要看具体码去 TZ error 日志。
/// - `none` —— 请求发出去了但**没等到状态行**：连接重置 / 状态前超时等传输层失败。
/// - 具体码（`429`/`402`/…）—— 上游明确回了该状态码。
///
/// **口径**：只计**失败**尝试。TZ 吞掉「重试数次后成功」路径上的失败尝试，网关拿不到，故本指标**不是**
/// 全量 attempt 计数、**不可作错误率分母**；分母用 `REQUESTS_TOTAL`（客户端侧、每请求恰一次）。
pub const UPSTREAM_FAILED_ATTEMPTS_TOTAL: &str = "fflocore_upstream_failed_attempts_total";
/// 上游 **400** 失败尝试的**原因分类**（label `reason`，**有界闭集**见 [`UPSTREAM_400_REASONS`]）。
///
/// 动机：companion-gateway 那一批想加「厂商 400 参数级降级」（见 `artifacts/companion-gateway-缺口修复计划-20261001.md` §⑨——
/// 见到已知错误签名就改一次参数重试），但**白名单里放什么必须先有证据**。把本机三份日志共 281 MB
/// （2026-08-20 → 10-02）的上游错误按签名归集后：现网 400 的 `detail` **全集只有三种、全都不含字段级
/// 信息**（通用 invalid 9,385 / 内容策略 690 / 限流 180）⇒ 照原规格做等于空转。本指标先把「上游到底
/// 为什么回 400」变成有界、可告警的序列 —— **只分类：不重试、不改参数、不碰归因/计费/路由**。
///
/// `other` 就是 ⑨ 的**候选白名单来源**：拿它去 TZ 错误日志取原文，一旦冒出可识别的字段级签名
/// （如 `max_tokens must be greater than N`），才谈得上为那一类做参数修正重试；若它一直只是「请求无效」
/// 这类不带字段信息的措辞，证据就一直写着「不值得做」。
///
/// **口径**：与 [`UPSTREAM_FAILED_ATTEMPTS_TOTAL`] 同批叶子、同一条纪律（只计**真发出过请求**的叶子），
/// 差别只是本指标只收 `code="400"` 那一层再按原因细分 ⇒ `sum by (reason)` 是 400 尝试的内部分布，
/// 分母是 `fflocore_upstream_failed_attempts_total{code="400"}`，**不是**全量请求。
/// 上游原文**绝不当 label**（基数爆炸，且错误正文可能载有请求内容）。
pub const UPSTREAM_400_REASONS_TOTAL: &str = "fflocore_upstream_400_reasons_total";

/// [`UPSTREAM_400_REASONS_TOTAL`] 的**全部合法取值**（有界闭集；`prometheus::seed_bounded_series`
/// 按它预置 0 线，kernel 侧归类实现有断言钉住「产出必属本集合」—— 两份不会各自漂移）。
///
/// 归类实现见 kernel `upstream_400_reason`（纯函数）。分类刻意按**「拿它怎么办」**切，而不是按措辞切：
/// - `safety` —— 内容安全策略拒答。改参数无用，属内容面。
/// - `rate_limit` —— 上游用 400 表达限流。该退避 / 换账号，**不是**改参数。
/// - `context_length` —— 装不下。该换大窗口模型或压缩上下文，**不是**改参数。
/// - `thinking_param` —— thinking / reasoning effort 的互斥约束。**唯一一类参数级可修**。
/// - `invalid_generic` —— 上游说「请求无效」但**不给字段**。改哪个参数都是猜，⑨ 对这类无解。
/// - `other` —— 未识别措辞。**⑨ 的候选白名单来源**。
pub const UPSTREAM_400_REASONS: &[&str] = &[
    "safety",
    "rate_limit",
    "context_length",
    "thinking_param",
    "invalid_generic",
    "other",
];
/// 模型级自适应限速主动自限计数（ADR 0018 Layer C'）：网关据 AIMD 学习到的许可速率/退避窗**主动**429
/// 一个请求的次数（区别 `RATE_LIMITED_TOTAL` 的 per-vkey 静态自限、`UPSTREAM_RATE_LIMITED_TOTAL` 的上游
/// 透传）。label `reason`=backoff|rate 闭集（退避窗内 / 超学习速率）。**model 绝不当 label**（基数；
/// per-model 学习态走 `GET /admin/adaptive-rate` 内省）。`>0` = 自适应闸正在保护上游。
pub const ADAPTIVE_RATE_THROTTLED_TOTAL: &str = "fflocore_adaptive_rate_throttled_total";
/// 自适应限速闸 **fail-open 降级**计数（ADR 0018 Layer C'）：AIMD 学习态（rate/backoff 键）的 Redis
/// 读写失败、遂放行不学习的次数。label `reason` = 失败上下文（admit/on_upstream_throttle/
/// on_success/snapshot/backed_off_slots 闭集）。与 `BUDGET_FAILOPEN_TOTAL` 同性质——降级期该闸
/// 短暂失明（不退避、不记录 429 反馈），429 风暴高峰最需要它时恰恰容易触发（2026-09-03~04 实测
/// Redis 默认 500ms 响应超时被 Docker 转发层排队尖峰击穿）。运维告警按其**速率 > 0** 即触发。
pub const ADAPTIVE_FAILOPEN_TOTAL: &str = "fflocore_adaptive_failopen_total";
/// 自适应限速**乘性降**计数（ADR 0018 Layer C'）：收到上游 429 反馈、把某模型许可速率砍半的次数
/// （退避窗内的突发去重不计）。`>0` = 正在从上游 429 里学习降速。无 model label（基数）。
pub const ADAPTIVE_RATE_DECREASE_TOTAL: &str = "fflocore_adaptive_rate_decrease_total";
/// 自适应限速**加性升**计数（ADR 0018 Layer C'）：持续成功后回探、把某模型许可速率上调一步的次数。
/// `>0` = 正在回探上游真实额度（稳态会与 decrease 交替形成锯齿）。无 model label（基数）。
pub const ADAPTIVE_RATE_PROBE_TOTAL: &str = "fflocore_adaptive_rate_probe_total";
/// 上游 provider **静态**额度自限计数（ADR 0018 Layer C''）：请求超出配置里声明的该 provider 每 key RPM
/// 硬额度（如 NVIDIA NIM 免费档 40）、被网关主动 429 的次数。区别于 Layer C' 的 `ADAPTIVE_RATE_*`——
/// 那个是从 429 学出来的猜测速率，这个是运营照供应商文档填的已知额度。label `provider` = provider 键
/// （**有界**：只有配了额度的 provider 才会计数，条目数 = 配置行数，非模型/租户维，无基数风险）。
/// `>0` = 该 provider 的 key 已打满、再发就会挨上游 429（该加 key 进轮换池或降并发了）。
pub const UPSTREAM_RPM_THROTTLED_TOTAL: &str = "fflocore_upstream_rpm_throttled_total";
/// 上游缓存维度按**轮换槽**的 token 合计（P0-1 测量：验「凭证轮换是否压低上游 prompt cache 命中」）。
///
/// 三个同名空间计数器（`_input_` / `_read_` / `_write_`）同标签同口径，**比值才是信号**：
/// `rate(read)/rate(input)` = 该槽的缓存读占比；`rate(write)` = 为建立缓存付出去的写量。
/// 典型症状：池内某成员槽 `write` 高而 `read` 低 ⇒ 缓存在 A 槽写下、请求轮到了 B 槽——
/// `state/credentials.rs` 已自承「轮换会破坏上游 per-key prompt cache 的跨请求命中」，**这是该缺口
/// 唯一的实测入口**（没有它，「会话粘性值不值得做」只能靠猜）。
///
/// 口径与限度：
/// - `slot` = 本请求**恰好轮换一个池**时的成员槽名；否则（无轮换 / 混链多池）记 `BASE_SLOT`
///   （沿用 `fflocore_metering::BASE_SLOT` 的既有退化口径，与 `upstream_rpm` / `adaptive` 两处一致——
///   三处若各写一份，同一请求会在三套指标里归属不同槽，无法对账）。
/// - **只记上游真回了用量**的请求：客户端断流的 F28 估算兜底恒 `read=0`，进分母会把命中率拉成假信号。
/// - `input_tokens` **已含** cached/cache_write（TZ 归一约定）——比值即命中占比，**不要再相加**。
/// - 槽名有界（配置里的池成员数），卡基数安全。
pub const UPSTREAM_CACHE_INPUT_TOKENS_TOTAL: &str = "fflocore_upstream_cache_input_tokens_total";
/// 见 [`UPSTREAM_CACHE_INPUT_TOKENS_TOTAL`]（同口径的分子之一：从上游缓存**读出**的量）。
pub const UPSTREAM_CACHE_READ_TOKENS_TOTAL: &str = "fflocore_upstream_cache_read_tokens_total";
/// 见 [`UPSTREAM_CACHE_INPUT_TOKENS_TOTAL`]（同口径的分子之一：为建立上游缓存**写入**的量）。
pub const UPSTREAM_CACHE_WRITE_TOKENS_TOTAL: &str = "fflocore_upstream_cache_write_tokens_total";
/// L0 全 prompt 精确指纹缓存**命中**计数（ADR 0019 D2）：opt-in org 的确定性请求（temperature==0）在
/// Redis 命中缓存、免触上游的次数。`hit/(hit+miss)` = 实测降本命中率（per-org 真实值，pilot 上界 24–35%）。
/// 无 org/model label（基数；per-org 内省走 `GET /admin/cache/exact`）。
pub const EXACT_CACHE_HITS_TOTAL: &str = "fflocore_exact_cache_hits_total";
/// L0 精确缓存**未命中**计数（ADR 0019 D2）：opt-in org 的确定性请求查缓存 miss、透传上游的次数。
pub const EXACT_CACHE_MISSES_TOTAL: &str = "fflocore_exact_cache_misses_total";
/// L0 精确缓存**写回**计数（ADR 0019 D2）：miss 后成功 `SET` 一条 surrogate 态响应的次数。
pub const EXACT_CACHE_STORES_TOTAL: &str = "fflocore_exact_cache_stores_total";
/// L0 精确缓存**按 org 前缀失效**删除的条目数（审计 2026-09-23 F-03）：GDPR 擦除/删组织后
/// `purge_org` 实际 DEL 的条目数；0 + 擦除成功也值得看一眼（可能本来就无条目，也可能 SCAN 失败）。
pub const EXACT_CACHE_PURGES_TOTAL: &str = "fflocore_exact_cache_purges_total";
pub const AUTH_FAILURES_TOTAL: &str = "fflocore_auth_failures_total";
/// 鉴权是否启用（审计 R1）：`1` = 配了 `DATABASE_URL`、入口强制鉴权；`0` = 匿名 passthrough（裸奔，
/// 须显式 `FFLOCORE_ALLOW_ANONYMOUS=true` 才允启动）。让"开放中继"运行态可被监控告警。
pub const AUTH_ENABLED: &str = "fflocore_auth_enabled";
/// 内容留存 sink 是否在役（审计 R2 配套）：`1` = CH sink 活；`0` = 未配 / 传输不安全降级停用 /
/// 建表失败。fail-soft 降级只在 boot 打一条 warn，易被日志聚合吃掉——期望开留存的环境告警
/// `fflocore_retention_active == 0` 即可抓住「全租户留存静默不落」。
pub const RETENTION_ACTIVE: &str = "fflocore_retention_active";
/// CNY 原生刊例价陈旧条数（gauge）：人工维护表的 `as_of` 早于「今天 − 90 天」或缺录入日期的价条数。
/// 厂商调价后人工表会静默漂移、用旧价计费——boot 期评估此 gauge，价表编译期内嵌，重启即重算。
/// 取值：`0`=全新鲜；`>0`=N 条陈旧（该核价）；`-1`=哨兵，内置价表解析失败、陈旧度未知（非健康，
/// 别读作 0）。运维告警按 `fflocore_native_price_stale != 0`，一并抓「有陈旧」与「表损坏」两种不健康。
pub const NATIVE_PRICE_STALE: &str = "fflocore_native_price_stale";
/// 路由器相对内核**配置陈旧**（gauge，热重载半状态可观测）：`reload()` 先原子换内核、再重建路由器；
/// 内核与路由器是**两个独立 ArcSwap**，路由器重建失败仅 `warn` 并**保留旧路由器**（fail-safe，刻意——
/// 坏 embedder 不应挡内核热替换）。后果是「新内核 + 旧路由器」**持续存在直到下次成功 reload**，而非瞬时
/// 窗口——此前只有一条 warn、易被日志聚合吃掉。`1` = 上次整配置 reload 换了内核但路由器重建失败（路由
/// 按旧策略，可能与新内核的模型集错配）；`0` = 内核与路由器一致（reload 双成功 / 路由器单独热切成功 /
/// 未配路由 passthrough / 启动初值）。运维告警按 `fflocore_reload_router_stale == 1`。
pub const RELOAD_ROUTER_STALE: &str = "fflocore_reload_router_stale";
pub const CREDENTIAL_FALLBACK_TOTAL: &str = "fflocore_credential_fallback_total";
/// 凭证后端（Vault 等）**真故障**致请求 fail-closed 的计数（区别 fallback：故障不静默回落共享 key）。
pub const CREDENTIAL_BACKEND_FAILURES_TOTAL: &str = "fflocore_credential_backend_failures_total";
/// BYOK 强制模式（`FFLOCORE_BYOK_ENFORCE`）下，org 无自有上游凭证 → 拒绝回落共享 key、请求 403 的计数。
/// 区别 fallback（那是未开强制、回落共享 key 成功）：此计数代表"按数据驻留口径主动拒绝"的请求量。
pub const CREDENTIAL_BYOK_REJECTED_TOTAL: &str = "fflocore_credential_byok_rejected_total";
/// 方案 A 凭证轮换（`FFLOCORE_CREDENTIAL_ROTATION`）：base slot 被覆写为某池成员的次数。
/// label `slot` = 被选中的成员 slot 名——成员集是运营 env 显式配置的**有界闭集**（如 7 个 sensenova 槽），
/// 不违基数纪律；这是同厂多账号场景下唯一的账号级分配可观测（TZ 不暴露 serving key）。
/// **仅对本请求真正路由到的池打点**（`pool_serves_route` 据 `single_provider_for` 限定）——否则凭证 map 含
/// 全局所有 slot，一个打到 qwen 的请求也会误增 sensenova 池计数。
pub const CREDENTIAL_ROTATION_TOTAL: &str = "fflocore_credential_rotation_total";
/// 方案 A 凭证轮换·**账号级失败**：用了某轮换成员 slot 的请求最终以上游错误告终的次数。
/// label `slot` = 该请求选中的成员 slot；`reason` ∈ {rate_limited, account_error, upstream_error}（有界闭集）。
/// 与 [`CREDENTIAL_ROTATION_TOTAL`] 配对即得每个账号的失败率——判「模型级共享限流 vs per-key 限流」的数据源。
/// 精确性：① 轮换/打点已限定到本请求路由的池（单-provider 模型 exact，见 `CREDENTIAL_ROTATION_TOTAL` 注）；
/// ② 混链池（如 deepseek-v4-flash 的 sensenova+nvidia，`single_provider_for=None`）保守全轮换、且账号 429 被
/// failover 救活时最终为成功、不计入（TZ 吞链内 per-key 429，网关侧不可见）——属低估非误报。
pub const CREDENTIAL_ROTATION_ERROR_TOTAL: &str = "fflocore_credential_rotation_error_total";
/// 方案 A 凭证轮换·**Phase 2 跳过退避成员**：选 key 时因某池成员正处 AIMD 退避窗（承 per-key AIMD #395）而
/// 被避开、改选健康成员的次数。label `slot` = 被跳过的退避成员（同 [`CREDENTIAL_ROTATION_TOTAL`] 的有界闭集）。
/// 与 [`CREDENTIAL_ROTATION_TOTAL`]/[`CREDENTIAL_ROTATION_ERROR_TOTAL`] 合看即得「盲发死 key 被消除」的证据：
/// 正常应观测到某成员被上游 429（error）后短暂进入 skipped、其余成员照常轮换。全员退避时无从跳过 → 不计
/// （退回纯轮询、仍发出由准入闸定夺），故本计数仅反映**确有健康成员可选时**主动避开的死 key。
pub const CREDENTIAL_ROTATION_SKIPPED_TOTAL: &str = "fflocore_credential_rotation_skipped_total";
/// 方案 A 凭证轮换·**上游 429 跨槽重试**：首发被上游限流后，换同池另一把未试过的成员槽重发的次数。
/// label `outcome` ∈ {rescued, exhausted}（有界闭集）——`rescued` = 换槽后拿到非限流结果（含成功与其它
/// 错误，即「这一发不再是被限流打死的」）；`exhausted` = 重试预算/池内可选成员用尽仍是 429。
///
/// 为什么值得单列：它量化的是「池里明明还有健康 key，却被第一次 429 直接判死」这部分损失。实测口径
/// （2026-09-01，商汤 7 账号池）——出现 429 的 5 分钟窗口里恰好一半同窗仍有成功，按 429 计约 31% 落在
/// 「当时确有健康成员」的窗口，即本计数 `rescued` 的理论上界。与 [`CREDENTIAL_ROTATION_ERROR_TOTAL`]
/// 合看：后者按**每次尝试**记，故重试后 error 计数会高于客户端可见失败数——这是预期，不是重复计数。
pub const CREDENTIAL_ROTATION_RETRY_TOTAL: &str = "fflocore_credential_rotation_retry_total";
/// 多副本 v1：本副本经 Redis pub/sub **广播**鉴权缓存失效信号的次数（admin 改/停 vkey 后）。
pub const CACHE_INVALIDATION_PUBLISHED_TOTAL: &str = "fflocore_cache_invalidation_published_total";
/// 多副本 v1：广播失效信号失败的次数（fail-open：本地已失效，仅跨副本传播受损）。
pub const CACHE_INVALIDATION_PUBLISH_FAILURES_TOTAL: &str =
    "fflocore_cache_invalidation_publish_failures_total";
/// 多副本 v1：本副本**收到**失效信号（含他副本广播，可含自回显）并清本地鉴权缓存的次数。
pub const CACHE_INVALIDATION_RECEIVED_TOTAL: &str = "fflocore_cache_invalidation_received_total";
/// 推理档位被折算的次数：客户端送的 `reasoning_effort` 不在路由目标整链的交集值域内，网关按规范阶梯
/// 投影到最近一档（只降不升）后下发。**这是「用户以为在用 max、实际发的是 xhigh」的唯一可见处**——
/// 没有它折算就是黑箱。label `from`/`to` = 阶梯档位名（有界闭集 6×6，无高基数风险）。
pub const REASONING_EFFORT_FOLDED_TOTAL: &str = "fflocore_reasoning_effort_folded_total";
pub const DEPENDENCY_UP: &str = "fflocore_dependency_up";
/// 高危控制面变更计数（ADR 0014 背叛遏制·侦测控制）：operator/超管对**全租户爆炸半径**的配置做
/// 变更/尝试时计数（provider / routing / 凭证 / genmedia key / reload / 限流）——供 PromQL 告警「谁动了
/// 基建」。label `action`=审计动作名（有界闭集，与 audit_log.action 同源，绝不含 org/key 等高基数维）。
/// 与审计日志（事后可查）互补：指标=实时告警，审计=取证。
pub const ADMIN_HIGHRISK_CHANGE_TOTAL: &str = "fflocore_admin_highrisk_change_total";
pub const LOSSY_EXTENSIONS_TOTAL: &str = "fflocore_lossy_extensions_total";
/// P2.1：入栈（ingress）协议归一化有损计数——与出栈 `fflocore_lossy_extensions_total` 互为镜像。
/// label `kind`=unknown_block|tool_reference|server_tool|system_message|non_text_block 闭集、
/// `reason`=downgraded|dropped 闭集；逐站点详情走 convert 层 warn 日志（不当 label，基数受控）。
pub const INGRESS_LOSSY_TOTAL: &str = "fflocore_ingress_lossy_total";
/// P2.3：cache_control 注入计数（label `site`=system|tools|messages 闭集；按指针计，
/// 不随 provider 链长度重复）。与 `fflocore_lossy_extensions_total{node="cache_control"}` 互为镜像。
pub const CACHE_CONTROL_INJECTED_TOTAL: &str = "fflocore_cache_control_injected_total";
/// ADR 0019 D3 · L1：OpenAI `prompt_cache_key` 注入计数（按 opt-in org 的 openai 路由请求计；
/// 无高基数 label）。anthropic system-prompt-only 注入复用上方 `cache_control_injected{site=system}`。
pub const PROMPT_CACHE_KEY_INJECTED_TOTAL: &str = "fflocore_prompt_cache_key_injected_total";
// P3④ Guardrail/PII（基数受控：guardrail/category/action/reason 均有界闭集；绝不含原文/租户高基数维）。
pub const GUARDRAIL_HITS_TOTAL: &str = "fflocore_guardrail_hits_total";
pub const GUARDRAIL_BLOCKS_TOTAL: &str = "fflocore_guardrail_blocks_total";
pub const GUARDRAIL_FAILOPEN_TOTAL: &str = "fflocore_guardrail_failopen_total";
/// 可逆 PII 句柄回显失效（§4 P2）：流式还原后仍残留的完整 `[[PII:CAT:n]]` surrogate（模型回显了
/// 不在 restore 表中的句柄 / 还原映射丢失）被降级为 `[REDACTED:CAT]` 的计数。`!=0` 即还原链有漏，告警。
pub const GUARDRAIL_HANDLE_LEAK_TOTAL: &str = "fflocore_guardrail_handle_leak_total";
/// **不可逆 PII 模式下、终块之后到达的内容通道被丢弃的条数**（审计 F-115）。
///
/// 背景：[`RedactStream`] 的边界缓冲在终块处 flush；此后若上游还发内容通道（`Text` / `Reasoning` /
/// `ToolCall` 参数），它们**既不能**再进已 flush 的 redactor（语义未定义），**也不能原样透传** ——
/// 那等于在「不可逆脱敏」模式下把未脱敏的模型文本直送客户端，是一条 PII 旁路。故一律**丢弃**
/// （fail-closed），并在此计数。
///
/// **口径**：计**被丢掉的 delta 条数**（不是块数）。只放行与 PII 无关的通道：`usage` / `finish_reason`
/// （在块信封上、不经此处）与两个**上游签发的签名/密文**载体（`ReasoningSignature` /
/// `RedactedReasoning`，回放需要且本就不由我们改写）。
///
/// **`!= 0` 说明有上游在终块后追加内容** —— 正常协议不会这么做，值得看一眼是哪家（查该请求的
/// `provider_name`）。无 label：这里要的是「有没有」，具体是哪家去日志里看。
pub const GUARDRAIL_POST_FINISH_DROPPED_TOTAL: &str =
    "fflocore_guardrail_post_finish_dropped_total";
/// **流式 redact tap 的累计缓冲撞上限**的次数（审计 F-114）。`kind` 闭集 = `tool_call_bytes` |
/// `tool_call_indices`。
///
/// 背景：不可逆 PII 脱敏必须拿到**完整 JSON** 才能只擦字符串叶子，故 tool-call 参数得跨块累计到终块。
/// 而累计量由上游说了算 —— 恶意/失控的上游可以一直喂参数（约 1:1 的内存放大），或一直喂只带 index 的
/// 占位块（约 64:1）。两者撞上限即 **fail-closed**：注入 `KernelError::ResponseTooLarge` 终止该流。
///
/// `!= 0` 说明有上游在灌超量内容 —— 正常模型不会。与 [`GUARDRAIL_POST_FINISH_DROPPED_TOTAL`] 分开记：
/// 那条是「终块之后还在发内容」，这条是「内容总量超限」，两种上游行为不同、处置也不同。
pub const GUARDRAIL_STREAM_BUFFER_EXCEEDED_TOTAL: &str =
    "fflocore_guardrail_stream_buffer_exceeded_total";
// P3③ L3 智能路由（基数受控：kind/outcome/reason/tier 均有界闭集；model 名/类别名/租户绝不当 label，
// 归因走 span 属性 + retention route_decision）。
pub const ROUTING_DECISIONS_TOTAL: &str = "fflocore_routing_decisions_total";
pub const ROUTING_FALLBACK_TOTAL: &str = "fflocore_routing_fallback_total";
pub const ROUTING_CONFIDENCE: &str = "fflocore_routing_confidence";
pub const ROUTING_REROUTE_TOTAL: &str = "fflocore_routing_reroute_total";
// L3.2 语义降本：embedder 延迟直方图 + content-hash 缓存命中/未命中（result 闭集 hit|miss，基数有界）。
pub const ROUTING_EMBED_SECONDS: &str = "fflocore_routing_embed_seconds";
pub const ROUTING_EMBED_CACHE_TOTAL: &str = "fflocore_routing_embed_cache_total";
// P5.2b·F9.3.1 挖掘降本·路由离线再校准（admin 触发计数；outcome 闭集
// ok|not_opted_in|not_configured|no_semantic_policy|error，基数有界；org/类别名绝不当 label，归因走审计）。
pub const MINING_RECALIBRATE_TOTAL: &str = "fflocore_mining_recalibrate_total";
// P5.2b·F9.3.2 挖掘降本·去重冗余报告（admin 触发计数；outcome 闭集 ok|not_opted_in|not_configured|error，
// 基数有界；org/指纹/model 绝不当 label，归因走审计 retention.dedup）。
pub const MINING_DEDUP_TOTAL: &str = "fflocore_mining_dedup_total";
// risk-review F7 / SOC2 gap G8：fire-and-forget 旁路 sink（计量/留存）写失败可观测——PG/CH/S3 不可用时
// 静默丢计费/留存不再无声。基数受控：sink ∈ {metering,retention} 闭集、reason ∈
// {write,serialize,s3_upload,s3_serialize} 闭集；**绝不**含 inference_id/org/租户高基数维（归因走账本/CH）。
pub const SINK_FAILURES_TOTAL: &str = "fflocore_sink_failures_total";
/// 前门 body 字节闸（axum `DefaultBodyLimit` / `FFLOCORE_MAX_REQUEST_BYTES`）拒收计数：入站请求体
/// 超过上限、**反序列化前**即回 413 的次数。**无 label**（基数恒定 = 1）。
///
/// **为什么要它**：此前这条 413 由 axum 直接吐裸文本，既不落日志也不计指标——「有没有人在撞前门闸」
/// 在 `/metrics` 上完全看不到（`requests_total{outcome}` 把它并进 `other`）。2026-09-28 实测：
/// FFLODSH 长会话切模型后界面只显示「超出尺寸」，网关侧零证据，只能靠文案逐字反推。
/// 与 `UPSTREAM_CONTEXT_OVERFLOW_TOTAL`（**上游**模型窗口不够、网关回 400 `context_length_exceeded`）
/// 正交：这条是**网关自己**的入站字节闸，处置是压缩请求体或调大上限，与换模型无关。
pub const REQUEST_BODY_TOO_LARGE_TOTAL: &str = "fflocore_request_body_too_large_total";

// ---- label key ----
pub const L_PROTOCOL: &str = "protocol";
pub const L_OUTCOME: &str = "outcome";
pub const L_SCOPE: &str = "scope";
pub const L_METRIC: &str = "metric";
pub const L_REASON: &str = "reason";
pub const L_DEPENDENCY: &str = "dependency";
pub const L_NODE: &str = "node";
pub const L_GUARDRAIL: &str = "guardrail";
pub const L_KIND: &str = "kind";
pub const L_FROM_TIER: &str = "from_tier";
pub const L_TO_TIER: &str = "to_tier";
pub const L_RESULT: &str = "result";
pub const L_SINK: &str = "sink";
pub const L_SITE: &str = "site";
pub const L_SLOT: &str = "slot";
/// 上游 HTTP 状态码 label（**有界**：白名单码 + 类桶 + `none`，见 kernel `upstream_code_label`）。
pub const L_CODE: &str = "code";
/// provider 键 label（仅用于**有界**集合：配了静态额度的 provider，条目数 = 配置行数）。
pub const L_PROVIDER: &str = "provider";

/// 请求 outcome 闭集（基数受控；映射到 `&'static str`）。
///
/// 由网关按响应 HTTP status 归类（每请求恰一次，见 gateway `outcome_from_status`）：
/// 2xx=Ok / 401·403=AuthFailed / 402=BudgetBlocked / 429=RateLimited / 400=BadRequest /
/// 5xx=KernelError / 其余=Other。闭集保证 `outcome` label 基数有界。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    AuthFailed,
    BudgetBlocked,
    RateLimited,
    BadRequest,
    KernelError,
    Other,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::AuthFailed => "auth_failed",
            Outcome::BudgetBlocked => "budget_blocked",
            Outcome::RateLimited => "rate_limited",
            Outcome::BadRequest => "bad_request",
            Outcome::KernelError => "kernel_error",
            Outcome::Other => "other",
        }
    }
}
