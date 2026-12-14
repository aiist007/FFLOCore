# ADR 0017 — 生成类模型接口（图像/视频/音频生成）的网关接入架构

> 版本：v1.0（**Accepted** — 用户 2026-06-15 拍板 §6 五决策：全按推荐 + 默认）｜2026-06-15
> 范围：让网关在现有 chat/文本推理面之外，新增「生成类多模态模型」代理能力——文生图/图生图、文生视频/图生视频、文生音频/语音。三个举例标的（**API 细节已逐家核官方文档，见 §1.2**）：火山方舟 Seedance（视频）、Google Gemini Nano Banana Pro（图像）、Google Veo（视频）。本 ADR 定**架构骨架与五决策**，不含实现码；实现分期见 §7（建议从图像近同步切片起步）。
> 决策者：J（用户）。提案：本文。承接 [ADR 0010]「旁路内核 + 协议原生」方法论、[ADR 0003]「CH/S3 留存层 = 已在树即低成本」、[ADR 0007]「effective model 贯通归因 + 零-TZ 边界」。

---

## 1. 背景（Context）

### 1.1 现状：同步 + token 计费 + 文本协议的 chat 面（已核 file:line）

网关当前是 hub-and-spoke 四协议 chat 枢纽，与生成类模型在**三处根本对不上**：

| 维度 | 现状（已核） | 生成类模型需要 |
|---|---|---|
| 入口端点 | 仅 chat 类：`/v1/chat/completions`·`/v1/responses`·`/v1/messages`·`/v1beta/models/{model}:generateContent`（[`app.rs:266-283`](../../crates/fflocore-gateway/src/app.rs#L266)）。**无 `/v1/images\|videos\|audio` 任何生成端点** | 新端点族（各家原生形态或 OpenAI 兼容生成端点） |
| 请求生命周期 | 同步 req→resp（+ SSE 流）。`gemini_generate`（[`ingress.rs:328`](../../crates/fflocore-gateway/src/ingress.rs#L328)）把请求转 **chat-text IR**（`gemini::to_ir`），`inline_data`（多模态）在 IR 层即拒 **400**（测试 `gemini_inline_data_is_unsupported_400`，注释明说「内联多模态出栈依赖对象存储 P1.6」**未建**）。**无 async job 机制** | **异步任务**：submit→拿 task_id/operation→轮询 status→取产物（视频 11s~6min） |
| 产物 | JSON / SSE 文本 | **二进制产物**（mp4/png/wav），上游多以**有时效 URL**返回（Seedance 24h、Veo 2 天） |
| 计费 | 纯 token：`input+output+reasoning`（[`ratelimit.rs:85`](../../crates/fflocore-metering/src/ratelimit.rs#L85)） | **新维度**：视频按秒/分辨率/音频、图像按张/分辨率档、音频按字符/秒 |
| 内核 | TZ kernel 面向 chat 推理 | 生成类大概率**旁路 kernel**（参考 [ADR 0010] 旁路翻译先例） |

**结论**：现有 chat 转发链路（`to_ir → run_inference → from_ir`）对生成类**整条走不通**——既不是文本 IR、又可能异步、产物是二进制。生成面是**新子系统**，但鉴权（vkey）/归因（org）/审计/对象存储（S3）等**承重接缝可复用**。

### 1.2 三标的官方 API 事实（已核，2026-06-15，带出处）

| 维度 | **Nano Banana Pro**（图像） | **Seedance**（视频） | **Veo**（视频） |
|---|---|---|---|
| 真实 model id | `gemini-3-pro-image`（GA；`-preview` 已弃用） | `doubao-seedance-2-0-260128`（2.0）/1.x 兜底 | `veo-3.1-generate-preview`(Gemini)/`-001`(Vertex) |
| 请求 | `POST …/models/{m}:generateContent`，image 作输出模态 | `POST …/api/v3/contents/generations/tasks` | `POST …/models/{m}:predictLongRunning` |
| **同步/异步** | ✅**同步**单次返回 | ❌**异步**：submit→`GET …/tasks/{id}` 轮询（`status`∈queued/running/succeeded/failed/cancelled/expired） | ❌**异步 LRO**：Gemini `GET {operation.name}`、Vertex `POST :fetchPredictOperation`，看 `done` |
| 产物 | base64 inline（`candidates[].content.parts[].inline_data`） | mp4 URL（`content.video_url`），**TOS 24h 过期** | 视频 URI **2 天过期**/或 base64/或落 GCS（`storageUri`） |
| 鉴权 | `x-goog-api-key`（AI Studio）/ Vertex OAuth | `Authorization: Bearer $ARK_KEY`（同 chat provider） | `x-goog-api-key`（Gemini）/ Vertex OAuth |
| 计费 | 按输出图 token（1K/2K=$0.134、4K=$0.24/张），仅 Pro 含 thinking 实收偏高 | 按 token（`usage.completion_tokens`，**仅成功计**，有最低用量兜底） | **按秒**（Veo3.1 标准 720p/1080p $0.40/s、4K $0.60/s），仅成功计 |
| 与该家 chat 接口 | generateContent 同源（但输出模态不同） | **不同套**：chat 走 OpenAI 兼容层、视频走专属 task API | 不同套：LRO 异步 |

> 出处：火山方舟文档 `volcengine.com/docs/82379/{1520757,1521309,1544106,1330626}`；Gemini `ai.google.dev/gemini-api/docs/{image-generation,video,pricing}`；Vertex `cloud.google.com/vertex-ai/generative-ai/docs/*`。
>
> **两类划分（贯穿全 ADR）**：**图像=同步、小产物（base64）、与 chat 高度同构**；**视频=异步 job、二进制大产物（过期 URL）、计费维度全新**。Nano Banana Pro 是最便宜的「生成面骨架」验证标的；Seedance/Veo 才引入异步 job 生命周期这块硬骨头。

### 1.3 已锁定约束（沿用 P2/P3/P5 硬纪律）

- **零-TZ 边界**：生成子系统落 kernel-free crate（仿 `fflocore-retention`），**绝不**链接 `tensorzero*`、绝不 fork TZ。
- **零新增传递 crate 为目标**：复用在树 `reqwest`/`serde_json`/`secrecy`/`async-trait`/`sqlx`（PG）/CH·S3 客户端；不引新媒体处理/编解码库（产物**透传不转码**）。
- **承重接缝复用**：vkey 鉴权（P2a/P2b.4）+ org 归因（`OrgScope`）+ 审计（P2b.5）+ 对象存储（[ADR 0003] `S3Client`）+ 计量账本（`fflocore-metering`）+ 限流（P2b.3 Redis）。
- **不裸字节直通**（[ADR 0010] 红线）：必须解析到「计费 + 产物中继 + 审计」所需字段，绝不 raw proxy（否则计费/审计/留存全失效）。
- **CI 离线绿**：触上游/触库测试 env-gated（仿 P3b `#[ignore]` + `ch_or_skip`），默认 `cargo test` 零触外。
- **客户端面稳定 + 归因干净**（承 [ADR 0007]）：客户端调干净基名；账本/指标/审计一律用基名，内部变体名不外泄。

---

## 2. 决策（Decision，对应 handoff 五决策 D1-D5 + 新增 D6 落点 / D7 分期）

> 状态 **Accepted**（用户 2026-06-15 拍板 §6，全按推荐 + 默认）：以下为选定方案 + 依据 + 备选。

### D1 · 入口协议形态 = **协议原生形状优先（逐家原生端点）**，OpenAI 兼容统一面留后续可选

对外暴露**贴近各家原生 API 形状**的生成端点，网关解析关键字段（计费/产物）后旁路转发；**不**强求把三家翻译成一套 OpenAI 兼容端点。

| 方案 | 取舍 |
|---|---|
| **OpenAI 兼容统一**（`/v1/images/generations`+`/v1/videos`，一律翻译） | 生成类**无统一标准**（视频尤甚：Seedance task vs Veo LRO 形状迥异），翻译层重且有损；图像虽有 OpenAI `images` 先例但 Nano Banana 走 generateContent ⇒ 仍需翻译。**否决为首选**，留作后续薄翻译层（仅图像子集） |
| **协议原生形状优先**（选定） | 沿用 [ADR 0010]「默认走原生」哲学；翻译风险最小；图像可**直接扩现有 `:generateContent` 路径**（放开 image 模态），视频按各家原生 task/LRO 形状新建端点 |

**落地形态**：
- **图像（Gemini 系）**：扩 `gemini_generate`（[`ingress.rs:328`](../../crates/fflocore-gateway/src/ingress.rs#L328)）支持 `responseModalities:["IMAGE"]`——不再对 image 输出/`inline_data` 输入一律 400，改走生成子系统出图（解析 `inline_data` 产物）。
- **视频（Seedance）**：新端点族（如 `POST /v1/generation/video`，body 贴 Seedance `content` 形状或网关中立形状——见 D2）。
- **客户端面统一 job 句柄**：无论哪家，submit 回**网关签发的 job_id**（不外泄上游 `id`/operation name）；归因/计费/审计全用基名 + job_id。

### D2 · 同步 vs 异步 = **统一「生成 job」资源抽象，同步是异步的退化**；job 状态落 **PG 新表**

一切生成请求**创建一个 job**，带生命周期 `pending → running → succeeded / failed / expired`：
- **同步标的（图像）** = job 在 handler 内**立即解析完成**（await 上游同步响应 → 落 `succeeded` → 内联回产物引用）。客户端可一次拿到结果，**无需轮询**（但 job 行仍写库，供审计/计费/留存对齐）。
- **异步标的（视频）** = submit **立即**回 `job_id`（`pending`）；网关持有上游 `id`/operation name（**内部映射，不外泄**）；客户端轮询 `GET /v1/generation/jobs/{job_id}`（网关统一形状）拿 status + 完成后的产物 URL。
- **轮询驱动**：默认**客户端轮询网关 + 网关惰性回源**（命中 `pending/running` 时网关代查上游一次、更新本地 job 行）；可选**网关后台轮询循环**（带 backoff，submit 后自动拉到终态）——后者复用现有 `tokio::spawn` 旁路范式，二选一见 §6 待拍板。
- **job 状态存哪 = PG 新表 `generation_jobs`**（org/team/project/vkey 四维归因 + 基名 + 上游 ref + status + 产物 S3 key + cost + 时间戳 + TTL）。复用现有 sqlx 迁移链（新 migration）。**否决** Redis（job 需持久 + 审计对齐，非临时态）/ CH（CH 是 OLAP 写多读少，job 是事务态读写）。

> **承重正确性**：上游 ref（Seedance `id` 7 天窗 / Veo operation 短时效）与网关 job_id **解耦**——网关 job 行是规格真源，上游 ref 仅用于回源轮询；上游 ref 过期后 job 仍可查（落终态或 `expired`）。

### D3 · 产物中继 = **默认下载→自家 S3→回签名 URL**（透传 URL 作可选降级）

二进制产物（mp4/wav）与图像（base64）**默认转存到网关自有对象存储**（复用 [ADR 0003] `S3Client`/MinIO），回客户端**网关签名 URL**：

| 策略 | 取舍 |
|---|---|
| **透传上游 URL** | 最简、零存储；但上游 URL **会过期**（Seedance 24h、Veo 2 天）⇒ 客户端拿到死链；无法按字节计费/留存。仅作**显式降级选项** |
| **下载→自家 S3→签名 URL**（选定默认） | 可控、可留存、链接稳定、可按字节计费；代价=存储/带宽，网关变媒体中继（大对象过境）。**必带**：流式下载、产物**大小上限**、S3 抖动降级（仿 [ADR 0003] full→metadata 降级范式） |

- **图像 base64**：同样落 S3（base64 单张 1K~4K 可达数 MB，塞进 JSON/审计/日志会爆）⇒ 解码落 S3 + 回签名 URL；**绝不**把 base64 图灌进文本审计/日志。
- **产物 TTL**：绑 job 行的 TTL（默认对齐留存 90 天，可调），到期 S3 级联清（复用 [ADR 0003] GDPR 级联范式）。
- **Vertex `storageUri`**：Veo-Vertex 可直接落客户 GCS——视为「上游已转存」的特例，网关记 gcsUri 引用即可（不重复下载），留 Vertex 接入时定。

### D4 · 计费维度建模 = **扩 `fflocore-metering` 支持非 token 维度**，价表新增生成类结构，**仅成功计费**

生成成本 = `f(model, 产物规格)`，三种单位并存：

| 标的 | 计费单位 | 价表维度 |
|---|---|---|
| Seedance | token（`completion_tokens`） | model × 分辨率档 × 是否含视频输入 × 有/无声 |
| Nano Banana Pro | 输出图 token（按分辨率跳档；读 usage 真值，含 thinking） | model × {1K/2K 同价, 4K} |
| Veo | **秒**（`durationSeconds` × 每秒价） | model × 分辨率 × 是否含音频 |

- **统一账本口径**：新增 `GenerationUsage`（或扩 `UsageEvent` 加生成变体），记 `unit ∈ {Token, ImageCount(tier), Seconds(spec)}` + 数量 + 单价 + 四维归因 + job_id。沿用「**计量按真值、仅成功计费**」纪律（三家都只在成功时收费；失败 job **不记账**，对偶 [ADR 0003] 写侧降级）。
- **价表**：人民币原生价表（[[native-price-keying]]）+ models.dev 价表均**只有 token 维度**，须新增「生成类定价结构」（按秒/按张档）。Seedance 走 token 可大体复用，图像/视频按档需扩。
- **预算/限流**：现预算闸是货币额（Decimal）——生成成本折算货币后**天然接入预算**；限流 RPM 可复用，TPM/按秒按张是新配额维（按需扩，非首期阻塞）。

### D5 · 鉴权/配额/审计 = **复用 vkey + org + 审计 + S3 + 预算**；新机制仅 **Vertex OAuth 刷新**

| 面 | 复用度 | 说明 |
|---|---|---|
| vkey 鉴权 | ✅ 直接复用 | 一把 vkey 通吃；上游凭证解析复用 BYOK：Seedance `Bearer ARK_KEY`、Gemini `x-goog-api-key` 都贴现有 api-key 模型 |
| org/team/project/vkey 归因 | ✅ 直接复用 | job 行带四维，对齐 chat 账本 |
| 审计（P2b.5） | ✅ 复用 | job submit / 产物访问 可落审计（org 维，复用 `OrgScope` 写法）；敏感度类比留存回放（[ADR 0016] D5） |
| 对象存储（[ADR 0003]） | ✅ 复用 | 产物中继 S3（D3） |
| 预算（P2b.2） | ✅ 复用 | 成本折货币后接现有预算闸 |
| 限流（P2b.3） | ⚠️ 部分 | RPM 复用；生成专属配额（jobs/min、秒/月）按需扩 |
| **Vertex OAuth** | ❌ **新机制** | Vertex 走 1h 过期的 `gcloud`/服务账号 access token，需**刷新机制**——现有凭证体系全是静态 key。**首期避开**：图像/视频先走 Gemini AI Studio（`x-goog-api-key` 静态）+ Seedance（Bearer 静态）；Vertex 路径列后续 |

### D6 · 落点 = **新 kernel-free crate `fflocore-genmedia`（命名待定）+ `GenerationProvider` trait**，旁路 TZ kernel

生成子系统**旁路 TZ kernel**（生成类不入 chat 推理；比 [ADR 0010] 的「旁路翻译」更彻底）：
- 新 crate `fflocore-genmedia`（仿 `fflocore-retention` 零-TZ）：`GenerationProvider` trait（per-vendor 实现：`SeedanceProvider`/`GeminiImageProvider`/`VeoProvider`），各自负责 submit/poll/产物解析；中立 `GenerationJob`/`GenerationRequest`/`Artifact` 类型。
- gateway 侧新 `ingress` handler（提交 + 轮询）调子系统，落 PG job + S3 产物 + metering 账本 + 审计。
- **否决**塞进 `fflocore-ir`/kernel：生成既非文本 IR、又异步，硬塞破 chat 抽象 + 触 TZ 边界。**否决**纯 gateway 模块（无独立 crate）：子系统含上游 HTTP 客户端 + job 状态机 + 产物逻辑，独立 crate 守零-TZ 边界更干净（同 `fflocore-retention`）。

### D7 · 分期 = **图像近同步切片先行（tracer bullet）→ 异步视频补 job 生命周期**

先打通**一个最简标的端到端**再泛化（**不**一上来抽象三家）：

1. **切片 1（图像，同步）**：Nano Banana Pro。新出图路径（扩 `:generateContent` 或新端点）→ vkey 鉴权复用 → 调上游同步 → base64 产物落 S3 回签名 URL → 最简计费（图 token/按张）→ 审计 → 同步返回。**验证「生成面骨架」成立**（鉴权/产物中继/计费/审计/job 行同步态）。
2. **切片 2（视频，异步）**：Seedance **或** Veo（择一）。引入 submit→poll job 生命周期、PG `generation_jobs`、上游 ref 映射、产物下载转存、按秒/token 计费、`expired` 态。
3. **切片 3+**：泛化第三家、OpenAI 兼容薄翻译层（图像）、Vertex OAuth 路径、按字节/配额扩维、音频生成。

> **⚠️ 与用户诉求的张力（待拍板，§6-5）**：用户点名「视频类」，而本分期建议**图像先行**（去风险最便宜）。若优先级是视频，可跳过切片 1 直接建切片 2 的异步 job 子系统（第一刀更重、但直取最有价值的架构）。

---

## 3. 架构概览

```
客户端 (vkey)
   │  ① submit  POST /v1/generation/{image|video}  (或扩 :generateContent)
   ▼
[gateway ingress: 生成 handler]
   ├─ vkey 鉴权 / org 归因           (复用 P2a/P2b.4)
   ├─ 解析请求 → 中立 GenerationRequest
   ├─ 上游凭证解析 (BYOK)            (复用)
   ▼
[fflocore-genmedia: GenerationProvider]   ← 旁路 TZ kernel
   ├─ submit 上游 (Seedance task / generateContent / Veo LRO)
   ├─ 同步标的: 立即解析产物 → succeeded
   └─ 异步标的: 回上游 ref → job=pending
   ▼
[持久化 + 中继]
   ├─ PG generation_jobs  (job_id ↔ 上游 ref, status, 四维归因, cost, TTL)
   ├─ S3 产物转存 → 签名 URL          (复用 ADR 0003 S3Client)
   ├─ metering 账本 (仅成功)          (扩 fflocore-metering)
   └─ 审计 (org 维)                   (复用 P2b.5)
   ▼
客户端 ② (异步) GET /v1/generation/jobs/{job_id} → 轮询 status + 产物签名 URL
```

**job 状态机**：`pending → running → succeeded | failed | expired`（同步标的直接 `→ succeeded/failed`；`expired` = 上游 ref 过期或超 TTL 未达终态）。

---

## 4. 后果（Consequences）

**正面**
- **承重接缝高复用**：vkey/org/审计/S3/预算/限流大半直接复用，依赖边际成本低（**目标零新增传递 crate**，仅新建一个 kernel-free crate）。
- **边界守住**：生成子系统旁路 TZ、落 kernel-free crate，零-TZ 红线不破。
- **去风险分期**：图像同步切片先验骨架（最小产物、最大复用），异步视频再补硬骨头；每切片独立门禁绿 + 可三方复核（仿 [ADR 0010] PR-1/2/3）。
- **产物可控**：默认转存自家 S3 ⇒ 链接稳定、可留存、可按字节计费，规避上游 URL 过期。
- **计费诚实**：仅成功计费 + 按真值（usage/秒/档）+ 折货币接现有预算，口径与 chat 账本一致。

**负面 / 缓解**
- **网关变媒体中继**：大对象（视频 mp4）过境占带宽/存储 ⇒ 必带流式下载 + 大小上限 + S3 抖动降级；超大产物可考虑「透传 URL + 异步后台转存」折中（留实现期定）。
- **异步 job 是新复杂度面**：状态机 + 持久化 + 轮询/超时/重试 + 上游 ref 时效 ⇒ 新一类正确性测试（状态迁移、过期、并发轮询幂等）。
- **Vertex OAuth 刷新缺失**：首期避开（走 AI Studio 静态 key + Seedance Bearer）；企业 Vertex 路径需补 1h token 刷新机制（列后续）。
- **价表/计量扩维**：原生价表 + models.dev 只有 token 维 ⇒ 须新增生成类定价结构（按秒/按张档），计量账本加非 token 变体。
- **标的可用性**：Seedance 2.0 / Veo `-preview` 等需真实 key 实测 GA 可用性（接入前用自有 key 验，1.x/GA id 作兜底）；model id 别名↔实际 id 走映射（[[native-price-keying]] 同源）。

**中立**
- 生成端点与 chat 入口**共存不互扰**：新 handler 独立路由，chat 链路零改动（图像切片仅**放开** `:generateContent` 的 image 模态分支，非重写）。
- 音频生成（TTS/语音）本 ADR 仅纳入范围声明，具体标的/形状留实现期（与图像同属近同步小产物，骨架可复用）。

---

## 5. 备选方案（Alternatives Considered）

| 维度 | 备选 | 否决理由 |
|---|---|---|
| 入口协议 | OpenAI 兼容统一翻译（首选） | 生成类无统一标准、视频形状迥异、翻译重且有损；改协议原生优先（D1） |
| 请求模型 | 仅同步（不建 job 抽象） | 视频必异步（11s~6min）⇒ 同步必超时；统一 job 抽象、同步是退化（D2） |
| job 状态存储 | Redis / CH | job 需持久 + 审计对齐 + 事务读写；PG 最贴（D2） |
| 产物 | 一律透传上游 URL | 上游 URL 过期（24h/2d）⇒ 死链、不可计费/留存；默认转存 S3（D3） |
| 计费 | 强塞 token 模型 | 视频按秒、图像按档，token 套不进；扩 metering 非 token 维（D4） |
| 凭证 | 首期就上 Vertex OAuth | OAuth 1h 刷新是新机制、非首期阻塞；先走静态 key 路径（D5） |
| 落点 | 塞 fflocore-ir/kernel | 破 chat IR 抽象 + 触 TZ 边界；新 kernel-free crate 旁路（D6） |
| 落点 | 纯 gateway 模块无独立 crate | 子系统含上游客户端 + 状态机 + 产物逻辑，独立 crate 守边界更干净（D6） |
| 起步 | 一上来抽象三家 / 视频先行 | tracer bullet 应先打通最简标的（图像同步）；三家差异大、过早抽象易错（D7，视频先行留待拍板 §6-5） |
| 转发 | 裸字节直通上游 | 绕过计费/审计/留存（[ADR 0010] 红线）；须解析到计费+产物字段（§1.3 约束） |

---

## 6. 决策结论（2026-06-15 用户拍板）

> 五个真分叉用户已逐条拍板，全选**推荐 + 默认**；其余项（D6 落点、计费仅成功计、产物默认转存等）按推荐执行。状态 Proposed → **Accepted**。

1. **D1 入口协议 = 协议原生形状优先**（图像扩 `:generateContent`、视频建原生端点），OpenAI 兼容统一面留后续。
2. **D2 轮询驱动 = 客户端轮询网关 + 网关惰性回源**（默认）。网关后台自动轮询留可选后续。
3. **D3 产物中继 = 默认下载转存自家 S3 + 签名 URL**（透传上游 URL 仅作显式降级）。
4. **D5 凭证 = 首期只走静态 key**（Gemini AI Studio `x-goog-api-key` + Seedance Bearer），避开 Vertex OAuth；Vertex 路径留后续。
5. **D7 起步切片 = 图像近同步先行**（Nano Banana Pro，去风险最便宜）→ 再上异步视频。

> 五决策已回填 §2/§7。状态 Proposed → **Accepted**。

---

## 7. 落地清单（拍板后按此开工，分期）

**切片 1 · 图像同步（Nano Banana Pro）**
1. `fflocore-genmedia` crate（kernel-free）：`GenerationProvider` trait + `GeminiImageProvider` + 中立 `GenerationRequest`/`GenerationJob`/`Artifact`；submit 同步 + 产物解析（`inline_data`）。
2. gateway：放开 `:generateContent` image 模态（或新端点）+ 生成 handler（vkey 鉴权复用、调子系统、落 S3、计量、审计、同步返回）。
3. PG migration `generation_jobs`（即便同步也写行，供审计/计费/留存对齐）。
4. metering 扩非 token 维（图 token/按张）+ 价表加图像档。
5. S3 产物落地（解码 base64 → 落桶 → 签名 URL）+ 大小上限 + 抖动降级。
6. 测试：env-gated 触上游（自有 key）+ 触库（PG/S3）；产物中继往返；计费仅成功；审计落账；CI 离线绿。

**切片 2 · 视频异步（Seedance 或 Veo）**
7. `SeedanceProvider`/`VeoProvider`：submit→poll，上游 ref 映射，状态机 `pending→running→终态`。
8. gateway：`POST /v1/generation/video` submit + `GET /v1/generation/jobs/{id}` 轮询；惰性回源（或后台轮询，按 §6-2）。
9. 产物下载转存（mp4 流式 + 大小上限）；`expired` 态；按秒/token 计费。
10. 测试：状态迁移、过期、并发轮询幂等、产物转存、失败不计费。

**切片 3b · 文生音 TTS（小米 MiMo）·已实现（2026-06-16 真机核）**
- 标的 = 小米 MiMo `mimo-v2.5-tts` 系列（`platform.xiaomimimo.com`）。**wire 非 OpenAI `/v1/audio/speech`**——MiMo TTS 借 **chat-completions** 出音频：要朗读的文本放 `messages[].role="assistant"` content、`audio:{format,voice}` 触发 TTS 模态、风格指令放 `user`（不被朗读）；产物 base64 内联在 `choices[].message.audio.data`（**非** hex/二进制流）；鉴权 `Authorization: Bearer`（Token Plan key）；错误走标准 HTTP 码。**真机核实**（真 Token Plan key）：T2A 返 200、产物为 24kHz mono PCM16 WAV，落 S3、可取回。
- 落点 = 新 `AudioGenerationProvider`（同步，仿图像近同步小产物，ADR §4「音频在范围内」）+ `MimoTtsProvider`；gateway 新端点 `POST /v1/genmedia/audio`（vkey 鉴权/白名单/RPM/per-org BYOK/数据面门复用图像路径）→ 解码 base64 → 落 S3 回取回 URL → 计量（token 口径入既有账本，`usage.{prompt,completion}_tokens`）→ 审计 `genmedia.audio.generate`。
- 计费 = **MiMo TTS 限时免费**（Token Plan 0x credit）→ 当前以显式 0 元/字符登记（免费不等于缺价）。

**切片 3b-ii · TTS 按字符计费维度（D4 非 token 维度扩展）·已实现（2026-06-16，预埋基建，当前免费休眠）**
- 动机 = TTS 业界按朗读**文本字符数**计费而非 token；对偶视频按秒（切片 3b-i / migration 0011）补齐第三计费维度。
- 维度链（与按秒同构）：`Pricing.output_per_character`（discovery，每字符原值）→ [`character_cost(chars, p)`](../../crates/fflocore-metering/src/cost.rs)（与 token `cost`/`is_priceable` 互斥，守「is_priceable ⟺ token cost=Some」不变量）→ `UsageEvent.billed_characters` → 计量 sink 计价**三选一**（有秒→generation_cost、有字符→character_cost、否则 token cost）→ `inference_usage.billed_characters` 列（migration `0012_per_character_billing`，additive/nullable/向后兼容）→ reconcile 据量纲按字符重算。
- 量纲捕获 = 音频 handler 落 `billed_characters = 朗读文本 Unicode 字符数`（同步 handler 文本在手，不拆 submit→poll）；provider 恒 None（genmedia 旁路 TZ）；token 仍记入账本供用量 KPI。
- **当前免费**：MiMo TTS 限时免费 → `config/discovery/overrides.toml` 具名键与空 provider 键均显式登记 `output_per_character = 0`，并带官网来源/日期；收费后更新该字段即可。**一旦行落 billed_characters 即锁按字符维度**，缺价不回落 token 价误 billing（方向安全，对偶「误记 billed_seconds 绕过 token 价」守卫）。
- **更新路径（收费后，零代码改）**：按官网更新 overrides.toml 空 provider 键的每字符刊例价即可生效（同 Seedance #190/#191 / 图像补价）；旧免费行经 reconcile 标 NewlyPriced。模板见 overrides.toml 末段注释。

**全局 · per-org BYOK genmedia（D5 落实）·已实现（2026-06-16 真机核）**
- 兑现 D5「上游凭证解析复用 BYOK」：三个生成 trait 方法（图像/视频/音频）加 `credential: Option<&str>` per-call 覆盖参；`Some`=org 自备 key 覆盖 baked-in 平台 key、`None`=平台级 key。gateway `resolve_genmedia_credential(org, slot)` 用 secrets 后端 `resolve_own`（排除全局共享层）+ `effective_byok_enforce`：org 自备该家 slot（`genmedia_{gemini,seedance,veo,mimo}_api_key`）→ 覆盖；无 + 非强制 → 平台 key；无 + 强制 → 403（数据驻留口径，**不回落**平台共享 key，同 chat 强制分支）；后端故障 → 503 fail-closed。**真机核实**：org 自备【坏】genmedia key → 上游 401/502（证明覆盖真注入）；无自备 org → 平台 key 成功。per-org key 经 tenant-credentials TOML org 段配（同 chat BYOK，MVP 不新增 admin 端点）。

**D-阶段三 3b（2026-06-18，PR #216 ✅）· per-org 写端点 + Owner 自助**
- 拍板：per-org 上游凭证**写端点**（`PUT /admin/tenants/{org}/credentials`）从「平台代租户配」放开到「平台运维（Operate）⊕ 租户 Owner（ManageOrgCredentials）」双能力门。TenantScoped 限 Owner 经 org 谓词只能配本 org（F45），平台超管跨租户不变。
- Owner slot 白名单：仅允许 `*_api_key` / `*_api_base`（防 Owner 注入任意 key-value 污染凭证 map；平台凭证不受此约束）。
- 前端 `OrgProviderKeys` 视图对 tenant Owner 解锁（org 锁本组织、不取 org 列表），凭证槽 datalist 扩到 8 个 LLM provider（openai/anthropic/deepseek/groq/mistral/xai/together/fireworks）。
- **3a per-org base_url 暂不做**（TZ vendored 代码不入仓、改 TZ 走 upstream PR 单独排期）；文档此位占位。

**全程**：`cargo fmt`/`clippy -D warnings`/`cargo deny`（若新增直接依赖）；commit per-task；接入前用真实 key 实测标的 GA 可用性；每切片三方复核（codex）后并 main。

---

## 相关文档

| 文档 | 关系 |
|---|---|
| [`adr/0010-protocol-native-routing.md`](0010-protocol-native-routing.md) | 旁路内核 + 协议原生 + effective 归因方法论（本 ADR 承「默认走原生 / 不裸字节直通」） |
| [`adr/0003-retention-stack-clickhouse-s3.md`](0003-retention-stack-clickhouse-s3.md) | S3/MinIO 对象存储 + GDPR 级联 + 抖动降级（产物中继复用） |
| [`adr/0016-p5-data-asset-read-layer-and-derivative-governance.md`](0016-p5-data-asset-read-layer-and-derivative-governance.md) | kernel-free crate 范式 + org-scoped 审计 + 内容访问审计（生成审计/产物治理类比） |
| [`adr/0007-routing-engine-in-process.md`](0007-routing-engine-in-process.md) | 零-TZ 边界 + effective model 贯通归因 |
| [`PRD.md`](../PRD.md) | 多协议枢纽 + provider 接入（生成类是新模态扩展，上游需求待回填） |

---

*ADR 0017｜v1.0｜2026-06-15｜FFLO·百工 FFLOCore · 生成类模型接口架构（**Accepted** — 用户拍板 §6 五决策，全按推荐 + 默认）*
