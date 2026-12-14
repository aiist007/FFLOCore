# ADR 0010 — 协议原生路由（按入口协议选原生上游 vs 一律翻译）

> 版本：v1.0｜2026-06-09｜**状态：Accepted（用户 2026-06-09 拍板三决策：TOML 单一真源 / 默认走原生 / 逐模型主动探测）**
> 范围：发现子系统的「同一上游模型按其原生支持的多协议各落一条上游绑定」+ 网关运行期「按入口协议把基名改写到原生变体」。分三批实现：PR-1（编译地基）/ PR-2（探测 + 添加链路）/ PR-3（调用侧协议感知）。
> 决策者：J（用户，2026-06-09）。提案：本文。承接 [ADR 0007]「L3↔L4 正交、effective model 贯通归因」分层方法论 + [ADR 0003]「零新增传递 crate / 复用同源 parser」方法论。

---

## 1. 背景（Context）

网关是 hub-and-spoke 四协议枢纽（`fflocore-ir`：chat / responses / anthropic messages / gemini 各入口 → 中立 IR → kernel）。**发现子系统**（`fflocore-discovery`）此前只把探测到的上游编译成 `type=openai` 的 chat shim（[`compile_chat_entries`]）——即便探测器（[`EndpointProber`]）实测出某 provider **同时**说 Anthropic Messages（活 `/anthropic` 端点，用户原例 MiMo `/v1`=Chat + `/anthropic`=Anthropic 双活），落库的模型 entry 也**只绑 chat 上游**。

后果：客户端用 **messages 协议**调用这些模型时，网关把请求经 IR **翻译成 chat** 打到上游 `/v1/chat/completions`，而**不是**直打上游原生的 `/anthropic/v1/messages`。绝大多数文本/工具调用场景这没差别，但 Anthropic 特有特性（thinking 签名、`cache_control` 缓存语义等）被挤进 OpenAI chat 适配器、损失保真度——这正是 [P3⑤ provider 无损面] 努力补的方向，但前提是**出站 provider 类型与客户端协议匹配**。

用户诉求：**探测到 messages 端点就标记下来、落库为可走原生 messages 的模型**；客户端用 messages 协议调用时**直打原生端点**，只有上游**没有**原生 messages（如商汤 DeepSeek-V4-Flash 只有 chat）时才退回翻译。

**已锁定约束**（沿用 P2/P3 硬纪律）：

- **边界纪律**：只有 `fflocore-kernel` 可依赖 `tensorzero*`；发现/网关侧绝不 fork TZ。
- **L3↔L4↔协议三层正交**（[ADR 0007] 承此）：L3 选「逻辑模型」、L4（TZ provider 梯度）按可靠性 failover、本层（协议面）选「该模型用哪个 wire 协议的上游适配」。
- **effective model 贯通归因**（[ADR 0007] D 承重面）：路由改写后计费/留存/限流/超时须口径一致、**绝不把内部名泄漏进归因**。
- **发现只推荐**（F1.1）：探测产草稿，管理员审核启用后才落 routing。
- **客户端面稳定**：客户端始终调干净基名（`mimo-v2.5`），内部实现名不外泄。

**关键技术事实**（决定方案形态）：**TZ 的多 provider 选择是 failover，不是协议感知**——一个 TZ model 挂多个 provider 只会按 `routing` 顺序「先试 A 失败再试 B」，无法表达「按客户端协议挑 B」；`ClientInferenceParams` 也只接受 `model_name`/`function_name`，无「指定用哪个 provider」入口。

---

## 2. 决策（Decision）

### D1 — 协议变体模型 + 网关侧协议感知改写，**不**改内核「按协议挑 provider」

一个上游模型按它**原生支持的每种线协议**各编译出一个内部 TZ 模型变体：**基名** = chat 变体（客户端调用名，`type=openai`）；非-chat 原生协议用 **`基名#<协议 token>`**（如 `mimo-v2.5#anthropic`，`type=anthropic` + 自定义 `api_base` 指向上游 `/anthropic`）。客户端始终调基名；**网关据入口协议把基名改写到对应变体**——命中原生变体则路由直打原生端点，否则回落基名（chat 翻译）。

| 维度 | 内核按协议挑 provider（否决） | 协议变体 + 网关改写（选定） |
|---|---|---|
| TZ 改动 | 须 fork TZ provider 选择逻辑（failover→协议感知） | **零内核/TZ 改动**（只多几条 TOML 模型 + 网关一层薄改写） |
| 接缝复用 | 无 | 复用既有 L3 「改写 effective model」接缝（[ADR 0007]） |
| 边界纪律 | 破「只有 kernel 碰 TZ、不 fork」红线 | 守红线 |
| 客户端面 | — | 基名稳定、变体内部不可见 |

**依据**：内核既不能按协议选 provider（§1 技术事实），就把「按协议选」上移到**网关侧**——而网关已有这个机制（L3 路由就是在 `run_inference` 把 model 改写成 effective）。TZ 的 anthropic provider 原生支持自定义 `api_base`（实测 `get_messages_url` 补尾斜杠后 join `messages`），故 `type=anthropic` + `api_base={root}/anthropic/v1/` 即让 TZ 原生说 Anthropic Messages 打到上游 `/anthropic` 端点。render 层（`fflocore-providers`）本就能渲染任意 `type` + `api_base`，编译器只是从未产过这种 entry。

### D2 — 调用侧协议改写在 **L3 之后**的正交层（grok PR-3 确认的分层）

`run_inference` / `open_stream` 内顺序：① guardrail.pre → ② **L3 路由**选 effective model（逻辑模型）→ ③ **协议感知改写**：对 effective model + 入口协议的原生 token，查活配置有无 `effective#<token>` 变体，有则改写、无则回落。

**语义**：「L3 先选最终目标模型，协议层再决定该目标用哪个 wire 协议的上游」。若 L3 把请求 reroute 到另一个 base，协议改写按**新 base** 查变体（归因也按 L3 effective）。这是「客户端调基名、内部按需选变体」的正交叠加；未来若要表达「同一 base 的 anthropic 入口走变体 A、chat 入口走 base」之类 per-protocol L3 规则，再扩展本层（当前只看 native_token 存不存在）。

### D3 — 路由目标与归因口径**严格分离**（承 [ADR 0007] effective 贯通面）

协议变体名（带 `#`）**只进 `KernelRequest::Route::Model`**（给 TZ 挑对的 provider 配置、直打原生端点）。计量（`UsageEvent.model`）/ 留存（`InferenceRecord.model`）/ per-model 超时 / 响应体 `model` 回显 / `x-fflocore-*` 路由头 / span model 字段——**一律用客户端面基名**（L3 后的 effective base）。

**反面教训**（与 [ADR 0007] effective 贯通对偶）：归因口径错配是新正确性面——若把内部变体名 `mimo-v2.5#anthropic` 写进账本/指标，客户端的用量报表就会出现它从未调用过的内部名。故接缝把所有归因 ctx 在协议改写**之前** clone（用基名），改写只产 `route_model` 喂 `Route::Model`。新增 `wire_native` span 字段（仅 anthropic 入口 record：true=直打原生 / false=翻译）作可观测，不污染归因维度。

### D4 — 逐模型**主动探测**判原生支持，**严格保守**；默认走原生（用户决策②③）

探测器对每个发现的 model 发一次**最小** `max_tokens=1` POST 到活 anthropic messages 端点（激活 prober 早留的「单次 max_tokens=1 主动校验」），按状态码判定。**严格保守**——**只有 2xx（且非 error 信封）才判 Supported**；429/5xx=Undetermined（瞬时不决断）；其余所有 4xx（404/401/403/400/422）=Unsupported。

**依据**：假阳性会让 messages 调用路由到不存在的死变体（**危险**），假阴性只回落 chat 翻译（**安全**）。我们发的是合法最小请求，合规端点对可用模型本应回 2xx；绝不据「非模型错」措辞猜成可用（避免中文/各家错误措辞致危险假阳性，grok PR-2 P1）。探测仅在 anthropic 端点**活** + 调用方**提供 key** 时跑（有界并发 `buffer_unordered(8)`）；无 key → 探不了 → 空集 → 该 provider 全模型回落翻译。**默认走原生**（用户决策②）：双协议 provider 的 messages 调用默认命中原生变体（行为变更，需回归既有 messages 调用）。

### D5 — 命名约定单一真源；变体对客户端不可见

`base#<token>` 命名约定定义在 **`fflocore-providers`**（`NATIVE_VARIANT_SEP='#'` / `native_variant_alias` / `parse_native_variant_alias`），discovery 编译出栈、gateway 协议解析正向构造候选名再查活配置——**encode 一处、两侧共用**，避免分隔符/token 漂移。客户端永不见变体：`/v1/models`（`filter_models`）剔除含 `#` 的 alias、`/admin/live-models`（`fold_native_variants`）把 `base#token` 折回基名的 `native_protocols` 字段并移除变体行。**前置约束**：基名必须作为独立 alias 在活配置声明（否则变体被滤后客户端完全看不到该模型）——`compile_native_variants` 守门「只为有 chat 基名的模型造变体」保证之。

### D6 — 变体存在性查**活配置 alias 集**（避免死变体路由）；与 kernel 同源热替换

网关只在活配置**真实声明**了 `model#<token>`（= 当前 kernel 加载的 TZ toml 里有 `[models."model#token"]`）时才改写。alias 集（`KernelSlot.model_aliases`）与 kernel **同源、原子热替换**（reload 经 `load_model_aliases` 重算、随新 kernel `store`）；读路径 `ArcSwap.load()` 无锁。`load_model_aliases` 复用 `admin::model_aliases` 解析（与 `/admin/live-models`、PR-1 compiler 同一 parser）→ **单一真源**：compiler 产变体 → discovery 探测后写活配置 → admin 暴露 → kernel 加载 → `protocol_variant` 查，全链同一 toml/同一 parser。读/解析失败 → **空集 fail-soft**（协议感知退化为恒回落翻译，绝不挡启动/热路径/在途请求；reload/bootstrap 日志打 alias 数量供运维发现静默退化）。

---

## 3. 后果（Consequences）

### 正面

- **零内核 / 零 TZ 改动、零新增传递 crate**：只多几条 TOML 模型 + 网关一层薄改写（复用 L3 接缝 + providers render + admin parser）；`fflocore-providers` 仅加约定纯函数，`fflocore-discovery` 仅加探测/编译纯逻辑。
- **真保真度收益**：anthropic 变体走 TZ 原生 anthropic 适配 + 上游 `/anthropic` 端点，protocol-specific 特性落到正确适配器（不再挤进 chat shim）。
- **客户端面稳定 + 归因干净**：客户端只调基名、内部变体不外泄、账本/指标不含变体名。
- **去风险分批**：PR-1 编译地基纯 additive（不接运行期）；PR-2 探测+落库；PR-3 调用侧——各自门禁绿、grok 独立复核。
- **未知不冒险**：探测严格保守 + 变体存在性守门 + 默认基名仍在 → 最坏退化为「没开协议路由 = 翻译」，不引可用性风险。

### 负面 / 缓解

- **「原生」≠ 原始字节直通**：仍经 IR → TZ 内部表示 → anthropic 适配器序列化（无裸字节透传）；收益是**上游 wire 协议匹配客户端协议**。真正裸直通会绕过内核（计费/Guardrail/预算/留存全失效），**否决**。
- **探测有成本/可能假阴性**：N 模型 × 1 微请求（`max_tokens=1`，仅添加时跑一次、有界并发）；严格保守可能漏判（端点对最小请求 400 的合规模型），代价=回落翻译（安全）+ 管理员审核草稿时可见 + 可重试发现。
- **默认走原生是行为变更**（用户决策②）：现有 messages 调用从翻译切到原生上游，需对双协议 provider 端到端回归。
- **anthropic-only 模型（无 chat 基名）本期不产变体**：`compile_native_variants` 守门防孤儿（apply 后 live-models 会隐藏内部名致「加了却看不见」）。代价=纯 anthropic 模型暂无法接入；「anthropic 直接当基名」的编译路径留后续。
- **上游鉴权头差异（PR-3 实测点）**：上游 `/anthropic` 走 `x-api-key` 还是 `Authorization: Bearer` 须真机验一次（TZ anthropic provider 默认发 `x-api-key`），否则原生路径 401。

### 中立

- 协议改写是 config-driven 派生（活配置 toml 即真源），不入新 DB 表（用户决策①：TOML 单一真源 + 命名约定即绑定表，避免 DB↔TOML 同步负担）。
- 目前仅实现 Anthropic Messages 原生；Gemini/Responses 原生按相同模式扩展（`PROTO_TOKEN_*` 常量 + handler 传 token + compiler api_base 选择），增量小。

---

## 4. 备选方案（Alternatives Considered）

| 方案 | 否决理由 |
|---|---|
| **内核按入口协议挑 provider**（一个 model 挂 chat+anthropic 两 provider，按协议选） | TZ provider 选择是 failover 非协议感知、`ClientInferenceParams` 无「指定 provider」入口 → 须 fork TZ，破「只有 kernel 碰 TZ、不 fork」红线。 |
| **裸字节直通**（同协议请求绕过 IR 直接代理到上游） | 绕过整个内核 → 计费/Guardrail/预算/留存/路由全失效；保真收益不值这代价。 |
| **乐观改写 + 内核兜底**（总试变体，kernel「模型不存在」错则回退基名） | TZ 未知模型错是 `Inference(String)`、须脆弱串匹配；命中变体但上游故障会被误回退；miss 时双往返。改用「查活配置 alias 集」精确守门（D6）。 |
| **新建 DB 表维护协议绑定** | 内核 TOML 驱动 → DB 须与活配置 toml 同步、多一套迁移 + 一致性逻辑。用户决策①选 TOML 单一真源 + 命名约定即绑定表。 |
| **探测判定宽松**（400/422 非「模型不存在」措辞即判支持） | 中文/各家错误措辞致危险假阳性 → messages 调用路由到死变体（grok PR-2 P1）。改严格保守（2xx-only，D4）。 |
| **协议改写在 L3 之前** | L3 可能 reroute 到别的 base，须对**最终**目标查变体；改写排 L3 之后（D2）。 |

---

## 5. 同步动作

- [`architecture.md`](../architecture.md)：L0/L3 段加注脚「协议原生路由=L3 之后的正交协议面（本 ADR 0010）：发现编译协议变体 `base#<token>`、网关据入口协议改写到原生变体、否则翻译」。
- [`p3-plan.md`](../p3-plan.md)：provider 无损面/路由子线补「协议原生路由已实现（PR-1/2/3）」。
- 后续：上游 `/anthropic` 鉴权头真机验证（PR-3 实测点）；Gemini/Responses 原生扩展；anthropic-only 模型「直接当基名」编译路径。

---

## 相关文档

| 文档 | 关系 |
|---|---|
| [`adr/0007`](0007-routing-engine-in-process.md) | L3↔L4 正交 + effective model 贯通归因（本 ADR 承此分层 + 归因纪律，协议面是 L3 之后的正交叠加） |
| [`adr/0003`](0003-retention-stack-clickhouse-s3.md) | 「零新增传递 crate」+ 复用同源 parser + 总超时教训方法论 |
| [`PRD.md`](../PRD.md) | 四协议枢纽 + provider 接入 + 无损面诉求 |

---

*ADR 0010 协议原生路由 v1.0｜2026-06-09｜FFLO·百工 FFLOCore · 智能与合规（Rust 路径）*
