# ADR 0018 — 上游限速韧性（upstream 429 检测 / 反压 / 主动自限）

> 版本：v0.2（**Accepted（部分）** — J 2026-06-22 拍：做 A+B；D2=独立账号。下含一处**实证翻案**，Layer B 内涵据此修正，待 J 复确认 §6 D6）｜2026-06-22（时间为上海 CST/UTC+8）
> 范围：让网关在**被上游供应商限速（HTTP 429）**时，从"静默吞掉、回客户端误导性 502"升级为"识别信号 + 主动自限"。本 ADR 定**方向与决策**，实现分期见 §5。
> 决策者：J（用户）。提案：本文。承接 [ADR 0010]「旁路内核 + 协议原生」红线（**零-TZ 边界**）、[ADR 0007]「effective model 贯通归因」、P2b.3 Redis 滑窗限流（现役，仅 per-vkey）。
> 触发来由：实测 mimo 上游多次 429（证据见 §1.1）；用户判断"是上游限速、非 FFLOCore 自限"——**§1.1 取证证实成立**。

---

## 1. 背景（Context）

### 1.1 实证：mimo 上游确在限速，且与 FFLOCore 自限无关（已取证，时间已按 CST 校正）

网关日志实锤（取证时的落点是 `/tmp/pantheon-gateway.log`——**项目改名前**的文件名；网关日志现落
`~/.fflocore/logs/gateway.log`，且那批历史日志已随 `/tmp` 清理消失，**§1.1 这两条证据不可复跑**，详见附录 ⚠️）：

- **22 条** `Invalid status code: 429 Too Many Requests`（`{"code":"429","message":"Too many requests"}`），全部出在 `provider_name="mimo-anthropic"`（mimo coding-plan SGP 区**协议原生**端点 `token-plan-sgp.xiaomimimo.com/anthropic/v1/`；TZ 的 anthropic 客户端把它标作"error from anthropic server"——**指 mimo 的 anthropic-协议端点，非 `api.anthropic.com`**）。
- 时间窗 **上海 2026-06-22 01:36→02:34 CST**（日志记 UTC `2026-06-21 17:36→18:34Z`；本机 = CST/UTC+8），模型 `mimo-v2.5-pro`、streaming、vkey `vk_qU0…`（FFLO deepresearch）。
- **FFLOCore 自有限流闸的启用时间 = 上海 2026-06-22 16:00 CST**（UTC `08:00Z`；本会话才接通 `FFLOCORE_REDIS_URL`+`FFLOCORE_RATE_LIMITS`，此前 `enabled=false`）。429 早于自限启用 **~14.5 小时** → **不可能**是 FFLOCore 自限，**确系上游限速**。

> 结论：用户判断成立。这些 429 是 mimo 上游（coding plan 配额）的节流，与网关侧 P2b.3 限流闸无关。

### 1.2 实证翻案：TZ **已**按 429 在 key 间轮转——客户端见 429 ＝**两个账号同时被限**（已核 TZ 源码）

复核 TZ 锁死 rev（`d2520b8`）的 `model.rs`：

- `infer`（非流式 [`model.rs:906`]）与 `infer_stream`（流式 [`model.rs:1061`]）**都**对 `routing` 链整体迭代：`for provider_name in &self.routing { … Err(e) => { provider_errors.insert(…); /*继续下一个*/ } }`，**任何**错误（含 429）都 insert 后**继续下一 provider**，**无 early-break**；全失败才返 `AllModelProvidersFailed { provider_errors }`。
- 运行配置 `mimo-v2.5-pro#anthropic` 的 `routing = ["mimo-anthropic","mimo2-anthropic"]` = **两把 key**（mimo / mimo2，独立账号，D2）。流式 429 发生在开流（`peek_first_chunk`，返 `Ok` 前）→ 同样会 failover。

> **结论（翻案）**：**轮转已由 TZ 免费提供**。客户端那次吃到 429，是因为 **mimo 与 mimo2 两个独立账号在那一小时高峰里被同时打满**——不是"没轮转"。
> ⇒ 原 Layer B「**构建** key 间轮转」**冗余**。真正缺的不是轮转，而是 §2 重订的 B'：**冷却（不再硬打已知被限的 key）** + 运营层**加更多独立账号 key** + 预防层（Layer C）。

### 1.3 现状：上游 429 的处理在两个轴上欠佳（已核 file:line）

| 轴 | 现状（已核） | 问题 |
|---|---|---|
| **信号外露** | 全链失败 `AllModelProvidersFailed` 经 fflocore `classify_tz_details` **未识别** → 收敛 `KernelError::Inference(String)`（[`kernel/lib.rs:163`](../../crates/fflocore-kernel/src/lib.rs#L163)）→ 映射 **HTTP 502 `upstream_error`**（[`ingress.rs:4001`](../../crates/fflocore-gateway/src/ingress.rs#L4001)）。上游 429/`Retry-After` 语义**全丢** | 客户端拿误导性 502、无 `Retry-After`，无法正确退避；运维排障看不出"被限速" |
| **预防 / 反压** | 无。被限的 key 每个请求仍被 TZ 硬打一遍（mimo 429→mimo2 429→fail）。P2b.3 限流闸 key 是 **vkey**（[`ratelimit.rs:124`](../../crates/fflocore-metering/src/ratelimit.rs#L124)），**不感知上游 key 额度**；provider/catalog **无任何上游 RPM/TPM 数据**（已 grep 证空，无自动发现） | 高峰期对已限账号继续加压（反而更难恢复）；网关无法主动避免打爆上游 |

### 1.4 锁定约束（沿用既有红线）

- **零-TZ 边界**（[ADR 0010]）：上游 429 埋在 TZ `AllModelProvidersFailed→ErrorDetails::InferenceClient{status_code}` 里。处理一律落 **fflocore 接缝**（kernel 错误分类 / ingress 映射 / 限流闸），**绝不** fork TZ 改其 failover/retry。
- **流式不可回退**：SSE 起头后（status 已发 200）不能再 failover；429-at-open（首字节前）TZ 已能 failover，流中 429 只能作错误事件外露。
- **无上游限额自动发现**（已核）：上游真实 RPM/TPM 无数据源 → 主动自限（Layer C）数字只能**人工登记**。
- **归因/计费/审计不破**：429 路径仍须正确落账（失败不计费、审计可见）。

---

## 2. 设计空间（据 §1.2 翻案重订）

### Layer A — 信号外露（client-facing 正确性，**已确认结构化可行**）

上游 429 → 客户端 **429 + `Retry-After`**，取代现在的 502。

- **已核可行（无字符串嗅探）**：TZ `ErrorDetails::InferenceClient { message, status_code: Option<StatusCode>, provider_type, raw_request, raw_response }`（[`tensorzero-error/lib.rs:618`]）**结构化携带** `status_code`。在 `classify_tz_details` 增配：识别 `AllModelProvidersFailed.provider_errors` 里的 `InferenceClient{status_code==429}`（全部/主导失败为 429 时）→ 新 `KernelError::UpstreamRateLimited{ retry_after }`；ingress 映射 `IngressError`→429。**符合 P0.3「匹配结构化变体、不嗅探消息」纪律**。
- `Retry-After`：上游响应头是否带，待核（§4）；`raw_response` 是否含响应头未定 → 无则给保守默认秒数。

### Layer B' — 反应：按 key 冷却（**轮转已由 TZ 提供，本层只补冷却**）

> 原 B「构建轮转」据 §1.2 删除（TZ 已做）。本层只补 TZ 不做的：**别再硬打已知被限的 key**。

- 上游 429 命中 provider-key K → Redis 标记 K **冷却**（= `Retry-After` 秒，跨副本）。fflocore 在**把请求交给 TZ 前**按冷却态**临时收缩该模型的 routing**（跳过冷却中的 key），冷却到期自动恢复。
- **价值**：高峰期不再对已被限账号继续加压（利于其恢复）、失败更快（少一次注定 429 的往返）。**与"保护上游"目标正向一致**。
- **代价/张力**：routing 收缩须在 fflocore 侧动态构造交给 TZ 的模型句柄（TZ 拥有链迭代，fflocore 只能在入口前调整传入集）——属中等改动；若全部 key 都在冷却 → fail-fast 返 429（优于硬打）。
- **坦白**：鉴于 TZ 已 failover，本层是**优化非必需**——它省的是"每请求多打一次注定失败的 key"。值不值得做，见 §6 D6。

### ~~Layer C（手动版）~~ — 已否决（J 2026-06-22）

> 手动填"每把上游 key 的 RPM/TPM"对用户太麻烦、且上游不公开稳定额度、改套餐即漂 → **不做**。

### Layer C'（自适应版）— 从 Layer A 的 429 反馈**自学习**上游额度，零配置（J 推荐方向）

**核心**：Layer A 已经在**精确检测每把上游 key 的 429**（这是免费拿到的信号）。把它**记录**下来，下次据此**主动给该 key 降速/退避**——上游限额由观测**自动推断**，运维**不填任何数字**。

- **机制（建议 AIMD，仿 TCP 拥塞控制）**：每个 provider-key 维护一个**自适应许可速率**（Redis，跨副本）。
  - 收到上游 429（Layer A 信号）→ **乘性降**（如砍半）该 key 的许可速率 + 打一个 `Retry-After`/退避窗（期间入口前跳过该 key，TZ 仍会 failover 到其它独立账号 key）。
  - 持续成功一段 → **加性升**（缓慢回探），逼近但不越过上游真实额度。
  - 稳态即收敛到"刚好不触发上游 429"的速率——**自动发现**，无需人工。
- **复用**：现役 P2b.3 Redis 滑窗限流器（[`ratelimit.rs`]）的滑窗计数 + 诚实 Retry-After 纯函数被
  [`adaptive.rs`] 复用；学习态（per-model 许可速率 + 退避窗）单独存 Redis、被 429 反馈动态写而非静态配置；
  Layer A 的 `UpstreamRateLimited` 即喂给它的反馈源。
- **冷却天然内含**：429 后降速 + 退避窗 = 之前 Layer B' 想做的"别再硬打死 key"，在这里作为副产物免费得到。
- **取舍**：自适应有"探测期"（回探时偶尔再触发一次 429 才知道又到顶）——可接受（远好过手动且永远过时的数字）；冷启动无历史时退化为 Layer A（碰到才学）。
- **⚠️ 粒度=模型（非 per-key，实现期定）**：TZ 拥有 routing 链迭代、网关无法在请求期选/跳某把上游 key
  （零-TZ 边界 ADR 0010 — 热路径 `KernelRequest::new(Route::Model(m))` 不带 per-request credentials，TZ 读
  自有配置选 key）。故网关只能在它**唯一**控制的接缝——入口准入——按 **effective model** 自限（保护该模型
  名下整个上游账号池），而非精细到单 key。429 反馈信号里**带** provider 归属（可学更细），但执行止于模型级。
- **状态**：✅ **已实现（本分支 Layer C'，Phase 3）**——见 §5 P3 行与 §8 实现记录。**默认关**
  （`FFLOCORE_ADAPTIVE_RATE_LIMIT`），开启须配 `FFLOCORE_REDIS_URL`（fail-fast）。

### 运营层（零代码，最高即时杠杆）

既然 TZ 已轮转、且 key 是独立账号：**往 routing 链加更多独立账号 key**（mimo3/mimo4…）即线性扩聚合吞吐。这是高峰被双限时**最便宜**的缓解，无需任何代码。

---

## 3. 推荐路线（据翻案修订，待 J 复确认 D6）

1. **Phase 1 = Layer A**（✅ 本期实现）：上游 429 → 客户端 429+Retry-After + 指标。纯正确性修复，止住误导性 502，并作为 Layer C' 的反馈源。
2. ~~Phase 2 = Layer B' 冷却~~：**跳过**（J 拍）——其价值已被 Layer C' 的"429 后降速+退避窗"吸收。
3. **Phase 3 = Layer C'（自适应）**：从 Layer A 的 429 反馈自学习上游额度、AIMD 自调速。✅ **已实现（本分支）**，默认关、模型级、零配置。这是"保护上游"的正解。
4. **运营即时**：加更多独立账号 key（零代码），随时可做。

> 一句话：A=别再骗客户端（✅ 做了）；C'=从被限的教训里自动学会别再被限（认可、待实现）；加 key=最便宜的扩容。**轮转不用写——TZ 已给；上游额度不用填——Layer C' 自己学。**

---

## 4. 待核状态（多数已坐实，余 1 条）

| # | 问题 | 状态 |
|---|---|---|
| 1 | TZ 是否按上游 429 failover（非仅超时）？ | ✅ **已核 YES**（`model.rs:906/1061` 全链 continue-on-error，含 429；流式开流前亦然） |
| 2 | KernelError/ErrorDetails 是否结构化暴露上游状态码？ | ✅ **已核 YES**（`ErrorDetails::InferenceClient{status_code:Option<StatusCode>}`，`tensorzero-error/lib.rs:618`） |
| 3 | mimo 双 key 是否独立账号？ | ✅ **已答（J）独立账号**；不推荐同账号双 key 充轮转 |
| 4 | mimo 上游 429 是否带 `Retry-After` 头？`raw_response` 是否含头？ | ⏳ **未核**（影响 Layer A 是透传还是给默认秒数；实现 Layer A 时先验） |

---

## 5. 分期（Phasing）

| 期 | 内容 | 依赖/门控 | 规模 | 状态 |
|---|---|---|---|---|
| P1 | Layer A：识别上游全链 429→`KernelError::UpstreamRateLimited`→ingress 429+Retry-After+指标 | — | 小 | ✅ **已实现**（本分支）：复用 TZ `Error::underlying_status_code()` 结构化判 429（kernel）→`IngressError` 映 429/`rate_limit_error`（三协议）+ `Retry-After` 透传 + `fflocore_upstream_rate_limited_total` 指标；`cargo build`/`clippy --workspace`/单测全绿。⏳ 真机端到端（真上游 429→客户端 429）待 D7 |
| P2 | Layer B' 冷却 | **跳过**（J 拍 D6=(b)，已被 C' 吸收） | — | ⛔ 不做 |
| P3 | Layer C'（自适应）：429 反馈→AIMD 自调**每模型**许可速率（新 `adaptive.rs` 复用 P2b.3 滑窗计数 + 学习态另存 Redis），零配置 | D8 | 中（复用滑窗） | ✅ **已实现（本分支）**：`FFLOCORE_ADAPTIVE_RATE_LIMIT` 默认关；准入闸（入口按 effective model 自限→429+Retry-After）+ AIMD 反馈（成功 AI / 上游 429 MD + 退避去重）+ `GET /admin/adaptive-rate` 内省 + 3 新指标；spike 收敛模拟 + Redis 触库 + ingress 集成测试 + 真机 8097 smoke 全绿。**粒度=模型**（非 per-key，零-TZ 边界） |
| P4 | Layer C''（静态）：按 provider 声明**已知**上游额度（`FFLOCORE_UPSTREAM_LIMITS` TOML），入口按 (凭证池 × provider × 凭证槽) 滑窗自限 | D4（翻案，见下） | 小（复用滑窗） | ✅ **已实现**：默认关；准入闸（超额→429+Retry-After）+ `fflocore_upstream_rpm_throttled_total{provider}` + `/readyz` 的 `upstream_rate_limiter`；仓内 `config/upstream-limits.dev.toml` 首条 = NVIDIA NIM 免费档 40 rpm/key。粒度=**凭证池 × provider × 凭证槽**（额度按账号计：per-org BYOK 各租户独立、轮换池 N 把 key ≈ N×额度）。**闸序排在 C' 之后**：两闸都只在放行时计数，先跑者会被后跑者的拒绝污染，而静态桶（40）被污染远重于 AIMD 桶（起始 6000） |
| ops | routing 链加更多独立账号 key | — | 零代码 | ⏭️ 随时 |

---

## 6. 决策（Decisions）

- **D1 范围** ✅：J 拍 **A + B**。（A 不变；B 内涵据 §1.2 翻案 → 见 D6）
- **D2 mimo 双 key 配额性质** ✅：**独立账号**；**不推荐同一账号两把 key 充轮转**（已记为接入纪律）。
- **D3 上游耗尽时客户端行为** ✅：**透传 429+Retry-After**（=Layer A，已实现）。
- **D4 手动 Layer C（填上游 RPM/TPM）是否做** ✅：**否**（J：对用户太麻烦、上游额度难获取且会漂）。
  - **D4' 部分翻案（2026-08-05，J 拍）** ✅：**做，但收窄成 opt-in 的 Layer C''**。原否决的三条理由只对「要求**每个**用户为**每个模型**填全额度」成立；额度**确实知道**时（NVIDIA NIM 免费档官方写明 40 rpm/key），坚持只靠 AIMD 学就必须**白挨一次上游 429**——那一次 429 打到真实客户端，还把学习态打进退避窗。收窄办法逐条对上原顾虑：**默认关 + 不填即行为完全不变**（对"太麻烦"）；**按 provider 而非按模型/按 vkey 填**，一条覆盖该 provider 全部模型（对"难获取"——只需查一次供应商文档）；**漂了就是 Layer C' 的活**，静态闸只是把已知下界前移，真额度变化仍由上游 429 → AIMD 兜底（对"会漂"）。二者叠加、都过才放行。
- **D6（翻案后 B 的去留）** ✅：(b) **跳过冷却**——其价值已被 Layer C' 吸收。
- **D7 Layer A 真机端到端验证** ✅：J 拍**用最新网关（main+Layer A）重启 + 由本会话跑测试**（见 §7 实测记录）。
- **D8（新）Layer C' 自适应**：设计方向 J **认可**（"碰到限流就记录，下次用来保护上游 key"）；✅ **已实现（本分支）**——spike AIMD 参数已先行（`adaptive.rs` 纯函数 + 收敛模拟测试定下 decrease=0.5/step=15rpm/probe=15s/max=6000rpm）；执行**粒度=模型**（零-TZ 边界令 per-key 不可达，见 §2 Layer C' 末条）；默认关、可逆。

---

## 7. 实测记录（Layer A 真机端到端，2026-06-22）

D7 兑现：用 main(`bd27a42`)+Layer A 重建 release 二进制、重启生产网关（8080，PID 脱离会话），并跑确定性端到端验证——

- **手法**：本地起一个**恒返 HTTP 429** 的 mock 上游 + 一个匿名旁路网关（8099，零 DB、不碰 8080），单模型经 TZ openai provider 打 mock。这样**确定性**走通真实代码路径（TZ→`InferenceClient{429}`→`underlying_status_code()`→`KernelError::UpstreamRateLimited`→ingress 429），不依赖 mimo 当下是否真在限速、零真上游 token。
- **结果**：
  - 非流式：客户端得 **`HTTP 429`** + `{"error":{"type":"rate_limit_error","message":"上游供应商限速，请稍后重试"}}`（**改前=误导性 502 upstream_error**）。
  - 流式（`stream:true`，即真 mimo 事故场景）：同样 **429 + rate_limit_error**（开流前 429 直接出状态码，不变成假的 200+错误帧）。
  - 指标 `fflocore_upstream_rate_limited_total` 注册并自增（懒注册：首次 429 才出现在 `/metrics`）。
- **未触真 mimo**：本验证用 mock 确定性证明代码路径；生产 8080 已是 Layer A 二进制，**下次 mimo 真限速时客户端将自动得到 429 而非 502**（自然兑现，无需再压测烧 token）。

## 8. 实现记录（Layer C' 自适应，2026-06-22）

D8 兑现：在 `fflocore-metering` 新增 [`adaptive.rs`]，并接入网关入口。**默认关、零行为变化**。

- **spike（先行）**：纯函数 `aimd_decrease`/`aimd_increase` + 闭环收敛模拟单测——给未知真实额度 `ceiling`，证明
  许可速率收敛成围绕 ceiling 的锯齿（不跑飞 / 不锁死 / 峰值逼近 ceiling），据此定 spike 默认参数：
  `decrease_factor=0.5`、`increase_step=15 rpm/probe`、`probe_window=15s`、`max_rate=6000 rpm`、`min_rate=1`、`backoff=5s`。
- **机制**：每模型在 Redis 维护 `permit_rate` + 退避窗 + 滑窗计数（`{enc(model)}` hash tag）。准入（admit）：退避
  窗内 / 超 `permit_rate`（滑窗 weighted+1）→ 429 + 诚实 Retry-After。反馈：上游 429（Layer A 的
  `UpstreamRateLimited`）→ 乘性降 + 退避窗（**退避窗内的并发突发 429 去重、不二次砍半**，防过冲砸地板）；
  成功 → 按回探窗加性升。三脚本均 Lua 原子、跨副本。
- **接缝**：入口在**凭证解析 + 数据面额度之后、触内核前** cheap-reject（非流式 `run_inference` + 流式 `open_stream`
  两路对称）——只有真要打上游的请求才消耗滑窗额度（本地 403/503/Overloaded 失败不污染）。反馈经有界 `spawn_sink`
  fire-and-forget 不拖热路径；超时/非 429 错误不喂。`FFLOCORE_ADAPTIVE_RATE_LIMIT` 开关（默认关）+ 须配
  `FFLOCORE_REDIS_URL`：URL 形态非法（配置错）= fail-fast；Redis **启动期不可达**（运行态故障）= warn + 停用本闸
  （网关照常起、/readyz 显 disabled，不把 opt-in 闸升成硬启动依赖；修 Redis 后重启生效）。
- **键控 = (凭证池 scope, 模型)**：`scope` 据**实际解析出的 `req.credentials`** 判定——非空（per-org BYOK）= `org_id`
  池（一租户被 429 只降它自己的池，不殃及用别的 key 的其它租户）；空（回落共享 env key）/ passthrough = `__shared__`
  池（同一上游 key 的多租户共享学习信号、合力护池）。复合 id `scope\u{1}model` hex 编码入 Redis 键。**已知残留**
  （安全方向）：admin 配的**全局共享 slot**（`/admin/credentials`，resolve_all 下非空）会被判 org 池 → 多租户共享该
  全局 key 时各自孤立学习（过度隔离、不跨租户污染，只是共享池保护稍弱）；env 回落与 per-org BYOK 两类主流部署判定准确。
- **可观测**：3 新指标（`fflocore_adaptive_rate_throttled_total{reason=backoff|rate}` / `_decrease_total` /
  `_probe_total`，**无 model label**，基数受控）+ `GET /admin/adaptive-rate`（ReadCatalog 只读内省，列每 scope×model
  学习到的 permit_rate/退避）+ /readyz `adaptive_rate_limiter` 状态 + `dependency_up{dependency=adaptive_rate_limiter}`。
- **验证**：spike 收敛模拟 + Redis 触库 15（admit/降/升/退避去重/**更长 Retry-After 延长退避**/snapshot/懒清理/
  不索引未校验名/fail-open）+ ingress 集成 4（准入 429 / 成功喂 AI / 上游 429 喂 MD / **scope 据凭证判定**）+ **真机
  smoke**（8097：种低速率→真 `/v1/chat` 得 429+Retry-After[非 404=证准入早于内核]→`/admin/adaptive-rate` 见 scope×model
  学习态；**dead-Redis 启动不 panic**=warn+disabled 照常起；缺 Redis URL 必 fail-fast panic）全绿。
- **边界**：执行**粒度=模型**（非 per-key，零-TZ 边界，见 §2 Layer C' 末条）；流中途 429（`FatalStreamError`）
  best-effort 不喂反馈（v1，开流 429 与非流式已覆盖大头）；运营加更多独立账号 key 仍是最便宜的零代码扩容。
- **codex 三轮复审**：共 7 项 P1/P2（每轮 2/2/3）全修——见本仓 commit 说明（admit 不索引未校验名 + 懒清理 / 超长
  Retry-After TTL / (scope,model) 双维防跨租户污染 / 准入下移 / scope 据实际凭证池 / 退避中延长 / dead-Redis 不 boot-panic）。

## 附录 · 证据块（可粘贴复跑）

```bash
# 本地目录已于 2026-08-10 随项目改名一并改为 FFLOCore（旧名 `…/myapps202602/Pantheon` 曾一度
# 刻意保留、后由用户决定跟进；旧路径现为指向新目录的兼容软链，可能随时移除，别依赖它）。
# 仍**刻意保留旧名**的是：`COMPOSE_PROJECT_NAME=rustpantheon`、docker 容器前缀 `rustpantheon-`、
# PG/CH/MinIO 库名与卷名、`~/.pantheon/` 监控目录、域名 `pantheon.fflo.ai`——这些指向既有数据/线上资源。
MAIN=/Users/dev/Downloads/myapps202602/FFLOCore
TZ=/Users/dev/.cargo/git/checkouts/tensorzero-7bad1c7513e8ee6b/d2520b8/crates/tensorzero-core/src/model.rs

# ⚠️⚠️ §1.1 这三条**已不可复跑，且会静默假阴**——取证用的 `/tmp/pantheon-gateway.log` /
#   `/tmp/pantheon-gateway-release.log`（均为改名前落点）已随 /tmp 清理消失；网关日志现落
#   `~/.fflocore/logs/gateway.log`，里面只有 2026-08 之后的记录，没有 2026-06 那批 429。
#   ⇒ 跑下面三条只会得 **0 命中 / No such file**，**绝不能据此读成「当时没发生过 429」**。
#   §1.1 的结论以本文当时记录的取证为准；要重新取证只能等新的 429 复现。
LOG=~/.fflocore/logs/gateway.log     # 当前落点（非取证时那份）
# grep -c 'Invalid status code: 429 Too Many Requests' $LOG
# grep -E 'tensorzero_error.*429 Too Many' $LOG | grep -oE '2026-[0-9T:.-]+Z' | sort | sed -n '1p;$p'
# grep -oE '2026-[0-9T:.-]+Z' /tmp/pantheon-gateway-release.log | head -1   # 自限启用 08:00Z=16:00CST
# §1.2 TZ 全链 continue-on-error（含 429）→ 轮转已免费
sed -n '1061,1148p' $TZ | grep -nE 'for provider_name|Err\(error\)|provider_errors.insert|return Ok|AllModelProvidersFailed'
# ⚠️ 同样已失效：`mimo-v2.5-pro#anthropic` 已被 #463 从活配置清掉（孤儿原生变体），此 grep 现恒空——
#    空 ≠「当时没配两把 key」。要看当年配置：git show <当时的sha>:config/providers.dev.toml
grep -n -A2 'mimo-v2.5-pro#anthropic"\]' $MAIN/config/providers.dev.toml   # routing=两把 key（历史）
# §4#2 status_code 结构化
sed -n '618,625p' /Users/dev/.cargo/git/checkouts/tensorzero-7bad1c7513e8ee6b/d2520b8/crates/tensorzero-error/src/lib.rs
```
