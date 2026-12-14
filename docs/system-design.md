# FFLO · 百工 FFLOCore — 系统详细设计（Rust 路径）

> 版本：v1.0（系统设计首版）· 日期：2026-06-02
> 状态：**承接 [`architecture.md`](architecture.md) 的组件级 / schema 级 / 时序级详细设计**
> 上游权威：[`architecture.md`](architecture.md)（五层 L0–L6、数据面/控制面分离、TensorZero 嵌入边界、数据模型概览）

---

## 0. 文档定位

[`architecture.md`](architecture.md) 已定下**分层职责、层间边界、关键选型、数据模型概览**，并在多处注明「详见 `system-design.md`」。本文承接它，把架构蓝图里的 **HOW** 落到三个粒度：

- **组件级**：每层（L0–L6）拆成具体组件 / 模块，给职责与接口签名要点（§1）。
- **schema 级**：协议转换中立 IR 的字段级 typed-enum 建模（§2）；Postgres / ClickHouse 完整 DDL、外键、索引、行级隔离、迁移（§4）。
- **时序级**：典型推理请求贯穿 L0→L6 的时序，含 fallback / guardrail / 计量 / 审计的同步-异步边界（§3）。

**本文不重述** architecture.md 的高层内容（分层意义、复用 vs 自建的战略权衡、AGPL 红线论证、Go 蓝图取代声明——均引用即可）。**本文不写** Rust crate 结构 / 依赖图 / feature gate / 构建（那是 [`tech-doc.md`](tech-doc.md)），**也不做** P1–P4 任务排期（那是 [`task-list.md`](task-list.md)）。

**承接约定**：本文所有设计须与 architecture.md §0.1「不可动摇的既定决策」一致——混合架构、spike A 进程内嵌入、OpenAI 兼容为规范线协议、中立 IR hub-and-spoke、VirtualKey 为治理枢纽、专有 IP 物理隔离、对内定调（不做对外计费 / 分销）。

**术语与缩写**：

| 缩写 | 含义 |
|---|---|
| IR | Intermediate Representation，中立中间表示，协议枢纽载体（§2） |
| VK | VirtualKey，治理枢纽对象（鉴权 + 归因 + 限流三合一） |
| TZ | TensorZero，嵌入作 L4 的可靠性内核 |
| SR | Semantic Router，语义路由 sidecar（L3 专有 IP） |
| CH | ClickHouse，append-only 推理记录 + 审计热存 |
| RLS | Row-Level Security，行级隔离（以 `org_id` 为根） |

---

## 1. 组件分解（L0–L6）

> 接口签名以 **Rust trait / 函数签名要点**给出，表达组件契约的输入输出与错误边界；具体 crate、错误类型定义见 tech-doc.md。命名为设计意图表达，非最终代码。

### 1.0 进程拓扑与组件全景

单进程二进制（spike A）内，数据面与控制面组件共存于一个 `tokio` runtime；两类专有 sidecar（Presidio PII、SR 语义路由）与数据栈（PG / Redis / CH / S3 / KMS）为进程外依赖。

```
┌──────────────────────── fflocore-gateway 单进程二进制 ────────────────────────┐
│  数据面（无状态热路径，tokio async）                                            │
│  ┌────┐  ┌────┐  ┌────┐  ┌────┐  ┌──────────────┐                            │
│  │ L0 │→│ L1 │→│ L2 │→│ L3 │→│ L4 (TZ 嵌入)  │→ provider                    │
│  └────┘  └────┘  └────┘  └────┘  └──────────────┘                            │
│     │       │       │       │           │                                     │
│     └───────┴───────┴───────┴───────────┘  请求上下文 RequestCtx 贯穿全层      │
│                         │                                                       │
│  控制面（有状态）        ▼ 异步事件（mpsc/spawn）                                │
│  ┌──────────────┐  ┌──────────────┐                                          │
│  │ L5 计量/预算 │  │ L6 审计/留存 │   ← 热路径只读 Redis 缓存视图；写异步落库  │
│  └──────────────┘  └──────────────┘                                          │
└───────┬───────────────┬───────────────┬───────────────┬───────────────┬──────┘
   Presidio sidecar   SR sidecar      Postgres        ClickHouse      Redis/S3/KMS
   (L2, 进程外)       (L3, 进程外)    (控制面强一致)  (append-only)
```

**贯穿对象 `RequestCtx`**（在途、非持久化）：从 L0 创建、逐层透传、被 L5/L6 消费。承载 `trace_id`、解析后的 `TenantScope`（org/team/project/vk）、入口协议 wire format、IR 句柄、路由决策、用量计数累加器、计时锚点。

```rust
struct RequestCtx {
    trace_id: TraceId,                 // L0 注入，全层透传 + 落审计/推理记录
    tenant: TenantScope,               // L0 鉴权解析：org_id/team_id/project_id/vk_id
    inbound_format: WireFormat,        // Chat | Responses | AnthropicMessages | Gemini
    ir: Option<IrRequest>,             // L1 归一化产物（§2）
    route_decision: Option<RouteDecision>, // L3 决策（目标模型 + fallback 梯度 + 来源）
    usage: UsageAccumulator,           // L4/L5：input/output/reasoning/cached token
    timings: TimingAnchors,            // 各层进出时间戳，落 latency + span
    lossy_flags: Vec<LossyMark>,       // L1 provider 扩展节点的有损标记
}
```

---

### 1.1 L0 — 入口 / 边缘（自建，axum + tower）

承接 architecture.md §L0：四协议入口、TLS 终止、VirtualKey 鉴权、trace 注入、边缘限流、SSE 流式。组件拆分：

| 组件 | 职责 | 接口签名要点 |
|---|---|---|
| **ProtocolRouter** | 按 path + header 把请求路由到四个入口 handler；识别 `inbound_format` | `fn route(req: &Request) -> WireFormat`（path `/v1/chat/completions`→Chat、`/v1/responses`→Responses、`/v1/messages`→AnthropicMessages、`/v1beta/models/*:generateContent`→Gemini） |
| **AuthLayer**（tower Layer） | 解析 `Authorization: Bearer` / `x-api-key` / `x-goog-api-key`，取明文 key → SHA-256 → 查 VK 缓存视图（Redis，miss 回源 PG）→ 注入 `TenantScope` | `async fn authenticate(headers) -> Result<TenantScope, AuthError>`；校验 VK 状态（enabled / 未过期）、`allowed_models` 白名单 |
| **TraceLayer** | 生成 / 透传 `trace_id`（接受上游 `x-trace-id`，否则生成 UUIDv7）；起根 OTLP span | `fn inject_trace(ctx: &mut RequestCtx)` |
| **EdgeRateLimiter**（tower Layer） | 粗粒度边缘防护（按 VK 的 RPM/TPM 滑窗，Redis）；与 L5 精细预算校验分工：此处只防 DoS 级滥用 | `async fn check(vk_id, est_tokens) -> Result<(), RateLimited>`（超限 429） |
| **SseManager** | SSE 流式连接生命周期 + 背压；把 L4 返回的 token 流转成对应 `inbound_format` 的 SSE 事件帧 | `fn into_sse_stream(ir_stream, fmt: WireFormat) -> impl Stream<Item=Event>` |

**与 TZ 关系**（引用 architecture.md §L0）：L0 完全在 TZ 之外、之前；TZ 不感知入口协议差异。

**鉴权时序要点**：明文 key 永不落库 / 落日志；仅 `key_hash`（SHA-256）参与查找与归因。Redis 缓存视图 TTL 短（如 60s）+ 控制面变更（VK 禁用 / 预算改动）主动失效。

---

### 1.2 L1 — 协议转换（中立 IR · 自建 IR crate）

承接 architecture.md §L1。这是本文 schema 级设计的重心之一——**IR 字段级建模 + Chat↔Responses 完整映射表 + reasoning 回传策略表见 §2**。组件拆分：

| 组件 | 职责 | 接口签名要点 |
|---|---|---|
| **InboundNormalizer**（4 个） | 各入口协议 wire → IR：`ChatNormalizer` / `ResponsesNormalizer` / `AnthropicNormalizer` / `GeminiNormalizer` | `trait InboundNormalizer { fn to_ir(&self, wire: WireRequest) -> Result<IrRequest, ConvError>; }` |
| **OutboundDenormalizer** | IR → TZ 可接受的 OpenAI 兼容 `Input`（出栈到 L4） | `fn ir_to_tz_input(ir: &IrRequest, target: &ModelTarget) -> Result<TzInput, ConvError>` |
| **ResponseSynthesizer** | TZ 归一化响应 → IR 响应 → 出口 wire；含 `output_text` HTTP 层合成、`previous_response_id` 会话拼接 | `fn synthesize(tz_resp, ctx) -> WireResponse` |
| **ReasoningPolicyEngine** | 按 provider 回传策略表（§2.4）决定历史轮 reasoning 节点 keep / strip | `fn resolve_strip(provider: ProviderId, model: &str) -> StripDecision` |
| **ExtensionMapper** | provider 私有特性（`cache_control` / `thinking_budget` / `encrypted_reasoning`）↔ IR 扩展节点 + lossy 标记 | `fn map_extension(node) -> (IrExtNode, Option<LossyMark>)` |

**与 TZ 关系**（引用 architecture.md §L1）：FFLO 的 IR 负责「入口四协议 → OpenAI 兼容」这一段 TZ 不覆盖的部分；TZ 的 provider adaptor 负责「OpenAI 兼容 → 各家线协议」最后一跳。两段拼接，O(M+N)。

---

### 1.3 L2 — Guardrails / PII（自建编排 + Presidio sidecar）

承接 architecture.md §L2：pre 脱敏 + post 审核、可逆 / 不可逆、越狱检测、热路径 fail-open。可逆 PII 金库是专有 IP，逻辑在 sidecar 侧（守 AGPL 边界 + IP）。组件拆分：

| 组件 | 职责 | 接口签名要点 |
|---|---|---|
| **GuardrailChain** | 按 `GuardrailPolicy`（§4.2）编排 pre / post 节点；在 IR 上执行；带超时 + 熔断 + fail-open | `async fn run_pre(ir: &mut IrRequest, policy) -> GuardrailOutcome`；`async fn run_post(ir: &mut IrResponse, policy)` |
| **PresidioClient** | 调 Presidio sidecar 的 analyze / anonymize / deanonymize（契约见 §8.1） | `async fn analyze(text) -> Vec<PiiEntity>`；`async fn anonymize(text, entities) -> (Redacted, VaultRef)`；`async fn deanonymize(text, vault_ref) -> Text` |
| **ReversibleVault** | 可逆脱敏映射存取：surrogate ↔ 原值密文（AES，密钥入 KMS）；映射存 Redis | `async fn store(trace_id, mapping) -> VaultRef`；`async fn restore(vault_ref) -> Mapping` |
| **JailbreakDetector** | 越狱 / 提示注入检测（pre 侧）；命中按策略 block / flag | `async fn detect(ir) -> JailbreakVerdict` |
| **CircuitBreaker** | sidecar 故障熔断；打开时 fail-open（放行但记审计 degraded 事件） | `fn should_fail_open() -> bool` |

**与 TZ 关系**（引用 architecture.md §L2）：完全在 L4 之外、L1 之后 L3 之前；TZ 无 Guardrails / PII。

**fail-open 语义**（对应 PRD F7.1）：安全组件超时 / 熔断时，主链路放行，但向 L6 写一条 `guardrail_degraded` 审计事件 + 打 span。绝不因安全组件故障返回 5xx 阻断业务。

---

### 1.4 L3 — 路由 & 语义降本（条件路由自建 + SR sidecar）

承接 architecture.md §L3：声明式条件路由 + 语义/成本路由、决策发 span、可回落。语义路由算法是全自研空白区 + 专有 IP，跑在 SR sidecar。组件拆分：

| 组件 | 职责 | 接口签名要点 |
|---|---|---|
| **ConditionRouter** | 按 `RoutePolicy`（§4.2）的 `$and/$or` 条件（岗位 / 任务 / 成本 / 延迟 / 数据等级）匹配出候选目标 | `fn evaluate(ctx: &RequestCtx, policy) -> Vec<ModelTarget>` |
| **SemanticRouterClient** | 调 SR sidecar（RouteLLM / vLLM SR）拿「简单→便宜 / 复杂→强」决策（契约见 §8.2） | `async fn classify(ir) -> RouteClass`（含超时 + fail-open 回落） |
| **RouteResolver** | 合成最终 `RouteDecision`：主模型 + fallback 梯度（交给 L4）+ 决策来源（condition / semantic / default） | `fn resolve(...) -> RouteDecision` |
| **ShadowEvaluator** | 语义路由 shadow 模式：旁路计算决策但不生效，落 span 供 A/B 观察（PRD F8.3） | `async fn shadow(ir) -> ShadowRecord` |

**与 TZ 关系**（引用 architecture.md §L3，关键正交关系）：**L3 选「主模型 + 候选梯度」（智能选模），L4 在梯度内按可靠性策略迭代（fallback）**。TZ 的 `ModelConfig.routing: Vec<Arc<str>>` 是 fallback 梯度，不是语义路由——二者正交。`RouteDecision` 的目标模型 + 梯度，正是出栈到 L4 时映射成 TZ `routing` 配置的输入（§5.2）。

---

### 1.5 L4 — 可靠性内核（复用 TensorZero · 进程内嵌入）

承接 architecture.md §L4 与 §3 嵌入边界。**这一层就是 TZ**，FFLO 只做封装与映射。详细集成设计见 §5。组件拆分（均为 FFLO 侧封装，不重写 TZ）：

| 组件 | 职责 | 接口签名要点 |
|---|---|---|
| **TzClientHandle** | 持有进程内 `EmbeddedGateway` 客户端单例（启动期构建一次） | `struct TzClientHandle { client: tensorzero::Client }` |
| **CredentialInjector** | 按 `TenantScope` 从 KMS 解出真实 provider key，构造 `ClientInferenceParams.credentials` | `async fn inject(tenant, target) -> HashMap<String, ClientSecretString>` |
| **InferenceInvoker** | 组装 `ClientInferenceParams`（input + credentials + 动态 model/variant）调 `client.inference` | `async fn infer(params) -> Result<InferenceOutput, TzError>` |
| **StreamInvoker** | 流式路径；保留 TZ 的流式 fallback 语义；向 L0 SseManager 吐 IR token 流 | `fn infer_stream(params) -> impl Stream<Item=Result<IrChunk, TzError>>` |

**与 TZ 关系**（引用 architecture.md §L4）：observability 运行期关（FFLO 自己在 L6 落审计），但仍编译进二进制。嵌入边界、依赖裁剪、spike B 退路见 architecture.md §3 与 tech-doc.md。

---

### 1.6 L5 — 计量 / 计费 / 治理（自建为主）

承接 architecture.md §L5：四维成本归因、分层预算、RPM/TPM、对内最终一致 + 对账。详细落账 / 校验时序见 §6。组件拆分：

| 组件 | 职责 | 接口签名要点 | 同步性 |
|---|---|---|---|
| **BudgetGuard** | 请求**前**分层预算硬阈值预检（任一层 used+pending>hard → 402） | `async fn pre_check(tenant, est_cost) -> Result<(), BudgetExceeded>` | **同步**（拦在出栈前） |
| **TokenCounter** | 从 L4 用量 + 价目录算 input/output/reasoning/cached token 与成本 | `fn compute(usage, model) -> CostBreakdown` | 同步（轻量） |
| **AttributionLedger** | 四维归因（账号 / 应用 / 模型 / provider）落账：写 CH 推理记录 + 增量更新 Budget.used | `async fn record(ctx, cost)` | **异步**（spawn，不拖热路径） |
| **RpmTpmLimiter** | Redis 滑窗 RPM/TPM（与 L0 边缘限流分工：此处按 VK 精细配额） | `async fn check(vk_id, tokens) -> Result<(), RateLimited>`（超 429） | 同步 |
| **PriceCatalog** | 官方价目录（随二进制分发、开箱官方价、零 DB 灌价；未配价不走兜底超收） | `fn ratio(model) -> ModelRatio`（优先级：DB override > 代码目录 > 缺省） | 同步（内存查表） |
| **ReconcileJob** | 读侧对账 job：账面 vs 实付双口径，超用补对账（最终一致） | 定时任务，产出差异报表 | 离线 |

**与 TZ 关系**（引用 architecture.md §L5）：TZ 仅 cost 追踪、无预算执行；分层预算执行点在控制面、由 L5 自建。可借 TZ `tag_key` scoping 做 per-key 用量原语，但分层预算与 FFLO 租户模型强绑定，不复用 TZ namespace 隔离。

**对内定调降级**（引用 PRD §2.2 / F4.x）：内部预算最终一致即可，不做 #18730 级 Lua 原子扣减硬防超卖。`pre_check` 用 `used + pending` 估算拦截硬阈值，`pending` 在落账后回补——并发下允许轻微超用，由 ReconcileJob 补对账。RPM/TPM 仍保留（防滥用 / 护上游配额）。

---

### 1.7 L6 — 审计 / 留存 / 可观测（自建 + 复用 TZ observability 模式）

承接 architecture.md §L6：全量 req/resp/thinking 分级留存、actor 归因审计、GDPR 删除、OTLP/Prometheus。审计事件 schema / 留存策略 / GDPR 流程见 §7。组件拆分：

| 组件 | 职责 | 接口签名要点 | 同步性 |
|---|---|---|---|
| **AuditWriter** | actor 归因审计事件写 CH（append-only，§7.1） | `async fn emit(event: AuditEvent)` | **异步** |
| **ContentRetention** | 全量 req/resp/thinking 分级留存（off / metadata / full 档位）；大 body + thinking 卸载 S3（§7.3） | `async fn persist(ctx, archive_tier)` | **异步** |
| **S3Offloader** | 大对象按引用卸载 S3/R2 + 生命周期；返回引用供 CH 记录 | `async fn offload(blob) -> S3Ref` | 异步 |
| **GdprEraser** | 按 tenant / trace_id 级联删 PG + CH + S3（§7.4） | `async fn erase(scope: EraseScope) -> EraseReport` | 离线（管理操作） |
| **TelemetryExporter** | OTLP span 导出 + Prometheus `/metrics` | `fn export_span(span)`；`/metrics` handler | 异步 |

**与 TZ 关系**（引用 architecture.md §L6）：TZ 写自己的推理 observability 到 CH（可关）；FFLO 在 L6 写自己的 actor 审计 + 内容留存到同栈 CH / S3。数据模型独立，共用基础设施。

**审计写入边界（同步 vs 异步，关键设计）**：
- **业务审计事件**（actor 配置变更、预算修改、密钥操作）：**异步**写（`tokio::spawn` / mpsc channel），不阻塞 admin 响应——但用**有界队列 + 落盘 WAL**保证不丢（审计不可丢是合规底线，区别于推理记录可容忍极少量丢失）。
- **安全相关审计**（鉴权失败、越权拒绝、guardrail block / degraded、预算 402 阻断）：**同步**确保落账后再返回拒绝响应（防「拒绝了但没留痕」）。

---

## 2. 协议转换 / 中立 IR 详细设计

> 承接 architecture.md §L1 与 §5.5「IR（在途，非持久化）」。本节给字段级 typed-enum 建模 + 完整映射表 + reasoning 回传策略表。这是 PRD 模块② F2.1–F2.5 的设计落地，也是 Critical 风险（reasoning #27946）的设计防线。

### 2.1 设计原则

- **OpenAI 兼容为规范线协议**（引用 architecture.md §1.2）：IR 的语义骨架贴近 OpenAI Chat/Responses，其余协议在边缘归一化进出。这与 L4（TZ 入口仅 OpenAI 兼容）天然对齐。
- **hub-and-spoke**：4 入口协议 → IR → OpenAI 兼容（出栈到 TZ），适配器复杂度 O(M+N)。
- **typed enum 全建模**：input、typed output items、reasoning 节点、tool 节点、多模态、provider 扩展，全部 serde typed enum，避免 `serde_json::Value` 透传导致的字段丢失 / 类型漂移。
- **lossy 显式标记**：任何在 IR 往返中无法无损表达的 provider 私有特性，挂 `LossyMark`，不静默丢弃（PRD F2.5）。

### 2.2 IR 核心 typed-enum 建模

```rust
// ── 请求侧 IR ──────────────────────────────────────────────
struct IrRequest {
    model_hint: Option<String>,        // 入口请求的 model 字段（L3 可改写）
    instructions: Option<String>,      // 系统指令（Chat system / Responses instructions 归一化于此）
    input: Vec<IrInputItem>,           // 归一化输入序列（messages / input 归一化于此）
    tools: Vec<IrTool>,                // 工具定义
    tool_choice: ToolChoice,           // auto | none | required | named
    response_format: ResponseFormat,   // text | json_object | json_schema(结构化输出)
    sampling: SamplingParams,          // temperature/top_p/max_tokens/stop...
    stream: bool,
    previous_response_id: Option<String>, // Responses 有状态会话锚点（§2.3）
    extensions: Vec<IrExtNode>,        // provider 私有特性 + lossy 标记（§2.5）
}

enum IrInputItem {
    Message { role: Role, content: Vec<IrContentPart> },
    Reasoning(IrReasoningNode),        // reasoning 作 IR 一等节点（§2.4）
    ToolCall { id: String, name: String, arguments: serde_json::Value },
    ToolResult { call_id: String, content: Vec<IrContentPart> },
}

enum Role { System, User, Assistant, Tool }

enum IrContentPart {
    Text(String),
    ImageUrl { url: String, detail: Option<String> },
    ImageBytes { mime: String, data_ref: BlobRef },   // 大对象按引用（避免 IR 内联巨型 base64）
    Audio { mime: String, data_ref: BlobRef },
    File { mime: String, data_ref: BlobRef },
}

// ── reasoning 节点（Critical 风险核心建模）────────────────────
struct IrReasoningNode {
    text: Option<String>,              // 明文 reasoning（DeepSeek-thinking 类）
    encrypted: Option<String>,         // 加密 reasoning（o 系列 encrypted_reasoning）
    signature: Option<String>,         // Anthropic thinking signature
    origin_provider: ProviderId,       // 这段 reasoning 来自哪个 provider（决定回传策略）
    redacted: bool,                    // 是否已被 strip（回退为字节级安全）
}

// ── 响应侧 IR ──────────────────────────────────────────────
struct IrResponse {
    id: String,                        // 响应 id（Responses 会话需要）
    output: Vec<IrOutputItem>,         // typed output items
    usage: IrUsage,                    // input/output/reasoning/cached token
    finish_reason: FinishReason,       // stop | length | tool_calls | content_filter
}

enum IrOutputItem {
    Message { role: Role, content: Vec<IrContentPart> },
    Reasoning(IrReasoningNode),
    ToolCall { id: String, name: String, arguments: serde_json::Value },
}

struct IrUsage {
    input_tokens: u64,
    output_tokens: u64,
    reasoning_tokens: u64,             // 单列计数（计费 / 留存档位都要分）
    cached_tokens: u64,
}

// ── provider 扩展节点 + lossy ──────────────────────────────
struct IrExtNode {
    kind: ExtKind,                     // CacheControl | ThinkingBudget | EncryptedReasoning | Raw
    payload: serde_json::Value,
}
struct LossyMark {
    node: ExtKind,
    reason: LossyReason,               // Unsupported | Downgraded | Dropped
    detail: String,
}
```

### 2.3 Chat ↔ Responses 完整映射表

> 对应 PRD F2.3。双向映射经 IR 中转（Chat→IR→Responses 与 Responses→IR→Chat 各一向）。关键难点四项：`messages→input`、`system→instructions`、`choices→typed output`、`output_text` HTTP 层合成、`previous_response_id` 有状态会话。

| 语义 | OpenAI Chat（`/v1/chat/completions`） | 中立 IR | OpenAI Responses（`/v1/responses`） | 转换要点 |
|---|---|---|---|---|
| 输入序列 | `messages: [{role, content}]` | `input: Vec<IrInputItem::Message>` | `input: [{role, content}]` 或纯文本 | Chat 的 `messages` 与 Responses 的 `input` 归一化为同一 `IrInputItem` 序列；Responses 允许纯字符串 input → 包成单条 user message |
| 系统指令 | `messages[role=system].content` | `instructions: Option<String>` | `instructions` 顶层字段 | **Chat 的 system message ⇄ Responses 的 instructions 字段**；多条 system 合并；出 Chat 时还原为首条 system message |
| 输出 | `choices: [{message, finish_reason}]` | `output: Vec<IrOutputItem>` | `output: [typed items]` | **Chat 的 `choices[].message` ⇄ Responses 的 typed `output` items**；Chat 单 choice 默认；多 choice → 多 IrResponse 变体（n>1 罕见，对内可只支持 n=1） |
| 纯文本便捷字段 | （无，需读 `choices[0].message.content`） | 由 `output` 派生 | `output_text`（便捷聚合字段） | **`output_text` 需在 HTTP 响应层合成**：遍历 `output` 中所有 `Message.Text` part 拼接；非持久化字段，仅出 Responses wire 时计算 |
| 工具定义 | `tools: [{type:function, function}]` | `tools: Vec<IrTool>` | `tools: [{type:function,...}]` | 结构基本同构；Responses 的内置工具（web_search 等）对内默认不暴露，标 lossy 若出现 |
| 工具调用 | `choices[].message.tool_calls` | `IrOutputItem::ToolCall` | `output` 中的 function_call item | Chat 的 tool_calls 数组 ⇄ Responses 的独立 function_call output item |
| 工具结果回填 | `messages[role=tool]` | `IrInputItem::ToolResult` | `input` 中的 function_call_output item | 角色 `tool` ⇄ function_call_output；`tool_call_id` ⇄ `call_id` |
| 结构化输出 | `response_format: {type:json_schema}` | `response_format: JsonSchema` | `text.format: {type:json_schema}` | 字段位置不同，语义同构 |
| 有状态会话 | （无原生，靠客户端回传全量 messages） | `previous_response_id` | `previous_response_id` | **Responses 有状态**：服务端按 `previous_response_id` 拼接历史。对内实现见下「会话状态策略」 |
| reasoning | `choices[].message.reasoning_content`（DeepSeek 类扩展） | `IrReasoningNode` | `output` 中的 reasoning item | 按 §2.4 回传策略表处理 |
| 用量 | `usage: {prompt_tokens, completion_tokens, ...}` | `IrUsage` | `usage: {input_tokens, output_tokens, ...}` | 字段改名映射；reasoning_tokens / cached_tokens 单列保留 |
| 流式 | SSE `chat.completion.chunk`（delta） | `IrChunk` 流 | SSE `response.*` 语义事件 | 流式形态差异大：Chat 是 delta 累积，Responses 是语义事件（`response.output_text.delta` 等）；由 L0 SseManager 按 `inbound_format` 转帧 |

**会话状态策略（`previous_response_id`，对内实现）**：Responses 的有状态会话需服务端记住历史。对内方案——L1 维护轻量会话存储（Redis，key=`response_id`，value=该轮 IR input+output 摘要 + TTL），收到带 `previous_response_id` 的请求时拼接历史 IR input 再出栈。**注意**：拼接历史时，历史轮的 reasoning 节点须经 §2.4 策略表决定 keep / strip（这正是 #27946 的回归点）。

### 2.4 reasoning 按 provider 回传策略表（Critical 风险防线）

> 对应 PRD F2.4（最高风险，RED 先行）+ architecture.md §L1。**这是复现并堵住 LiteLLM #27946 类多轮失败的核心设计**：多轮对话中，把上一轮的 reasoning / thinking 内容**错误地**回传给下一轮，某些 provider 会报错或行为异常；正确做法是**按 provider 决定 keep（回传）还是 strip（剥离）**。

`ReasoningPolicyEngine::resolve_strip(provider, model)` 查下表，对**历史轮**的 `IrReasoningNode` 做处理（当前轮新产生的 reasoning 不受影响，只影响作为下一轮 input 回传的历史 reasoning）：

| Provider / 模型族 | 历史 reasoning 回传策略 | 理由 | StripDecision |
|---|---|---|---|
| **DeepSeek-V4-thinking** 系 | **Keep（回传）** | DeepSeek-thinking 期望多轮携带 `reasoning_content`，回传保持思维连续 | `Keep` |
| **豆包 Doubao-thinking**（volcengine） | **Keep（回传）** | thinking 模型，命名含 `thinking`，与 DeepSeek 同类（PRD §5.2 命名怪癖） | `Keep` |
| **DeepSeek-R1** 系 | **Strip（剥离）** | R1 多轮回传历史 reasoning 触发回归（#27946 同坑） | `StripText` |
| **OpenAI o 系列**（o1/o3/o4...） | **Strip（剥离）** | o 系列 reasoning 加密 / 不可回传；回传 `reasoning_content` 报错 | `StripAll`（含 encrypted） |
| **Anthropic thinking**（带 signature） | **条件 Keep** | Anthropic 要求回传时携带原 `signature`，否则拒；签名缺失则 strip | `KeepWithSignature` else `Strip` |
| **其他 / 未知 provider** | **Strip（默认关）** | **默认关 = 字节级回退**（PRD F2.4 验收：默认关 = 字节级回退）；未知 provider 不冒险回传 | `StripAll`（默认） |

**StripDecision 语义**：

```rust
enum StripDecision {
    Keep,                  // 历史 reasoning 全量回传
    KeepWithSignature,     // 回传但必须带 signature（Anthropic）
    StripText,             // 剥离明文 reasoning，保留占位（redacted=true）
    StripAll,              // 全剥离（含 encrypted/signature）—— 默认安全态
}
```

**设计要点**：
- **默认关**：未在策略表显式 `Keep` 的 provider 一律 strip，等价字节级回退到「不回传 reasoning」的安全行为（PRD F2.4 验收标准）。
- **回归测试锚点**：keep / strip 两侧各有单测；#27946 复现用例必须 100% 通过（PRD §8 成功指标「reasoning 跨轮回传 #27946 类回归 100% 通过」）。
- **策略表可配**：provider→策略映射作配置（不硬编码），新增 provider 默认落入「Strip 默认关」，需显式验证后才改 Keep。
- **与会话状态联动**：§2.3 的 `previous_response_id` 历史拼接、以及 Chat 客户端回传的历史 `messages` 中的 reasoning，都过这张表。

### 2.5 Anthropic /v1/messages 与 Gemini 入口归一化

> 对应 PRD F2.1 / F2.2。TZ 入口仅 OpenAI 兼容，无 `/v1/messages`、无 Gemini 入口——这是最大缺口，全自建（architecture.md §3.2）。Anthropic / Gemini 在 L0 入口归一化进 IR，出栈时降为 OpenAI 兼容喂 TZ。

**Anthropic `/v1/messages` → IR**：

| Anthropic 字段 | IR 映射 | 要点 |
|---|---|---|
| `system`（顶层 string / blocks） | `instructions` | Anthropic 的顶层 system ⇄ IR instructions |
| `messages: [{role, content blocks}]` | `input: Vec<IrInputItem::Message>` | content blocks（text / image / tool_use / tool_result）→ `IrContentPart` / `ToolCall` / `ToolResult` |
| `content[type=thinking]`（+ signature） | `IrReasoningNode{signature}` | thinking block 带 signature，回传策略见 §2.4 `KeepWithSignature` |
| `tools` / `tool_choice` | `IrTool` / `ToolChoice` | 结构映射 |
| `cache_control`（block 级） | `IrExtNode{CacheControl}` + 可能 lossy | provider 扩展节点 |
| `max_tokens`（必填） | `sampling.max_tokens` | Anthropic 必填，Chat 可选 |
| 响应 `content` blocks | `IrOutputItem` | 反向合成出 Anthropic wire |
| 流式 `message_start/content_block_delta/...` | `IrChunk` 流 | SSE 语义事件，L0 转帧 |

**Gemini `generateContent` → IR**：

| Gemini 字段 | IR 映射 | 要点 |
|---|---|---|
| `systemInstruction` | `instructions` | |
| `contents: [{role, parts}]`（role: user/model） | `input`（model→Assistant） | Gemini 的 `model` 角色 ⇄ IR `Assistant` |
| `parts[].text / inlineData / fileData` | `IrContentPart::Text / ImageBytes / File` | inlineData(base64) 大对象按引用 |
| `parts[].functionCall / functionResponse` | `ToolCall / ToolResult` | ⚠️ 参考 new-api CAVEAT：Gemini→OpenAI function calling 在参考实现不支持，**由 FFLO 自建 IR 补齐**（PRD §5.3 CAVEAT） |
| `tools[].functionDeclarations` | `IrTool` | |
| `generationConfig`（temperature/maxOutputTokens/thinkingConfig） | `sampling` + `IrExtNode{ThinkingBudget}` | `thinkingConfig.thinkingBudget` → 扩展节点 |
| `candidates[].content` | `IrOutputItem` | 反向合成 |
| `usageMetadata`（promptTokenCount/candidatesTokenCount/thoughtsTokenCount） | `IrUsage` | thoughtsTokenCount → reasoning_tokens |

**provider 扩展节点 + lossy 标记汇总**（PRD F2.5，推迟 P4 完善）：

| 扩展 | 来源 provider | IR 表达 | 出栈到 TZ 时 |
|---|---|---|---|
| `cache_control` | Anthropic（prompt caching） | `IrExtNode{CacheControl}` | TZ provider adaptor 支持则透传，否则 `LossyMark{Dropped}` |
| `thinking_budget` | Gemini / 部分 thinking 模型 | `IrExtNode{ThinkingBudget}` | 目标模型支持则映射，否则 `LossyMark{Unsupported}` |
| `encrypted_reasoning` | OpenAI o 系列 | `IrReasoningNode{encrypted}` | 跨轮按 §2.4 `StripAll` 处理 |

---

## 3. 请求时序（L0→L6 贯穿）

> 承接 architecture.md（其分层图只给静态拓扑，本节给动态时序）。给出典型推理请求贯穿全层的时序，标注 fallback 触发、guardrail pre/post、计量落账、审计写入的先后与同步/异步边界。

### 3.1 典型非流式推理请求（成功路径 + fallback）

```mermaid
sequenceDiagram
    autonumber
    participant C as 客户端(FFLOWork)
    participant L0 as L0 入口/边缘
    participant L1 as L1 协议转换(IR)
    participant L2 as L2 Guardrails/PII
    participant SR as Presidio/SR sidecar
    participant L3 as L3 路由
    participant L4 as L4 TZ 内核
    participant P as Provider(主→次)
    participant L5 as L5 计量/预算
    participant L6 as L6 审计/留存
    participant DB as PG/Redis/CH/S3

    C->>L0: HTTP 请求(四协议之一) + key
    L0->>L0: TLS 终止 · ProtocolRouter 识别 inbound_format
    L0->>DB: AuthLayer: key_hash 查 VK 缓存视图(Redis,miss 回 PG)
    L0->>L0: 注入 TenantScope + trace_id(根 span) · 边缘 RPM/TPM 滑窗
    Note over L0: 鉴权失败/边缘超限 → 401/429(同步,L6 记安全审计)

    L0->>L1: RequestCtx(inbound_format, wire)
    L1->>L1: InboundNormalizer: wire → IR
    L1->>L1: ReasoningPolicyEngine: 历史轮 reasoning keep/strip(§2.4)

    L1->>L2: IR(pre)
    L2->>SR: PresidioClient.analyze+anonymize(pre 脱敏)
    Note over L2,SR: sidecar 超时/熔断 → fail-open(放行+记 degraded 审计)
    L2->>DB: ReversibleVault.store(surrogate↔密文, Redis)

    L2->>L3: IR
    L3->>SR: SemanticRouterClient.classify(可 shadow)
    L3->>L3: ConditionRouter + RouteResolver → RouteDecision(主模型+fallback 梯度)
    L3->>L6: 路由决策发 span(异步)

    L3->>L5: BudgetGuard.pre_check(分层硬阈值,同步)
    Note over L5: used+pending>hard → 402(同步阻断,未到上游,L6 记审计)

    L5->>L4: 放行
    L4->>L4: OutboundDenormalizer: IR → TZ OpenAI 兼容 Input
    L4->>DB: CredentialInjector: 按 tenant 从 KMS 解 provider key
    L4->>P: TZ client.inference(主 provider + dynamic credentials)
    P-->>L4: 主 provider 失败(429/5xx/timeout)
    Note over L4,P: TZ 内部 retry(指数退避+jitter) → fallback 梯度落次 provider
    L4->>P: 次 provider(routing 梯度下一跳)
    P-->>L4: 成功响应 + usage

    L4->>L2: IR 响应(post)
    L2->>SR: post 审核 + ReversibleVault.restore(去匿名化)
    L2->>L1: IR 响应
    L1->>L1: ResponseSynthesizer: IR → 出口 wire(output_text 合成/会话拼接)
    L1->>L0: WireResponse
    L0-->>C: HTTP 200 响应

    Note over L5,L6: ↓↓↓ 以下全异步(spawn/mpsc),不阻塞已返回的响应 ↓↓↓
    L4-->>L5: usage 事件
    L5->>L5: TokenCounter(价目录) → CostBreakdown
    L5->>DB: AttributionLedger: 写 CH 推理记录 + 增量更新 Budget.used(异步)
    L5->>L5: 软阈值越线 → 告警(幂等一次)
    L4-->>L6: 内容留存事件
    L6->>DB: ContentRetention: 按档位写 CH(metadata)/S3(大 body+thinking)
    L6->>DB: AuditWriter: actor 审计事件写 CH(append-only,有界队列+WAL)
```

### 3.2 同步 / 异步边界（gopool 式异步对应物）

> Go 参考实现里写路径走 `gopool.Go` 异步（execution-plan.md：「写路径均异步避免拖慢主链路」）。Rust 路径对应物 = `tokio::spawn` / 有界 `mpsc` channel + 后台消费任务。明确边界：

| 阶段 | 同步 / 异步 | 原因 |
|---|---|---|
| L0 鉴权 / 边缘限流 | **同步** | 鉴权失败必须拦在最前；安全前置 |
| L1 IR 归一化 + reasoning 策略 | **同步** | 转换是请求转发的必经路径 |
| L2 guardrail pre / post | **同步**（带超时 + fail-open） | pre 须在出栈前脱敏；post 须在返回前审核；但超时熔断 fail-open 不阻断 |
| L3 路由决策 | **同步**（SR 调用带超时 fail-open） | 决策决定打哪个模型；SR 超时回落默认模型 |
| L5 预算硬阈值预检（`pre_check`） | **同步** | 必须拦在出栈前（402 不能等响应回来再说） |
| L4 TZ 推理 + fallback | **同步** | 主链路核心 |
| L5 落账（CH 写 + Budget 更新） | **异步**（spawn） | 不拖慢已可返回的响应；对内最终一致允许 |
| L5 软阈值告警 | **异步** | 告警非阻塞 |
| L6 内容留存（CH/S3） | **异步** | 大 body / thinking 写慢，绝不拖热路径 |
| L6 业务审计事件 | **异步**（有界队列 + WAL 防丢） | 不阻塞 admin 响应，但审计不可丢 |
| L6 安全审计事件（鉴权失败 / 越权 / block / 402） | **同步** | 防「拒绝了但没留痕」 |

**异步写路径的快照纪律**（对应 Go 参考的「闭包不带 `*gin.Context`」教训，execution-plan.md PR-3.3）：spawn 异步任务前，必须从 `RequestCtx` **取值快照**（owned 数据，如 `trace_id`、`TenantScope`、`CostBreakdown`），不可把借用 / 请求作用域的引用捕获进 `'static` 异步任务——Rust 的所有权模型会在编译期强制这一点（move 语义），比 Go 更安全。

### 3.3 流式请求差异

流式（SSE）与 §3.1 的差异：
- **首字节优先**：L4 `StreamInvoker` 一拿到首 chunk 即开始向 L0 SseManager 吐流，L0 按 `inbound_format` 转帧下发（Chat delta / Responses 语义事件 / Anthropic message events / Gemini chunk）。
- **流式 fallback**（PRD F3.3，复用 TZ）：流中途主 provider 失败，TZ 保留已发 token 并切次 provider 接续——FFLO 不重写此逻辑，透传 TZ 流式 fallback 语义。
- **post guardrail 的流式处理**：post 审核需边流边扫（streaming scanner 模式）；命中敏感内容时按策略截断 / 替换已发不可撤回部分仅能对后续 chunk 生效——这是 fail-open 与流式的固有张力，对内默认 flag 不阻断。
- **用量计量**：流结束（`finish_reason`）后才有完整 usage，落账在流结束的异步收尾里做（同 §3.2）。

---

## 4. 数据库 schema / DDL

> 承接 architecture.md §5（数据模型概览）——其只给字段级要点，本节给完整 DDL、外键、索引、行级隔离、迁移。Postgres 存控制面（强一致），ClickHouse 存 append-only（推理记录 + 审计）。
>
> **clean-room 说明**：表形态参考 Go 实现的设计意图（blueprint.md §核心数据模型、execution-plan.md 的 `Budget(owner_type, owner_id, ...)` / `Team/Project` / `GuardrailPolicy/RoutePolicy(owner_type, owner_id, rules_json)` / `AuditLog(actor, action, target, ts)` / QuotaData 四维聚合），但**重新建模为 Rust + Postgres/ClickHouse 原生 schema，不照抄 GORM 定义**。

### 4.1 Postgres — 租户层级 + 治理对象（控制面强一致）

承接 architecture.md §5.1 租户层级 `Organization ──< Team ──< Project ──< VirtualKey`，每层都是预算 / 配额 / 限流执行点。

```sql
-- ═══════════════ 租户层级（PRD F5.1）═══════════════

-- Organization：企业租户根。行级隔离以 org_id 为根强制下钻（§4.3）
CREATE TABLE organization (
    id            UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    name          TEXT NOT NULL,
    status        TEXT NOT NULL DEFAULT 'active',  -- active | suspended | deleted
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    deleted_at    TIMESTAMPTZ                       -- 软删除（GDPR 级联前的标记，§7.4）
);

-- Team（部门）：层级中间执行点
CREATE TABLE team (
    id            UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    org_id        UUID NOT NULL REFERENCES organization(id) ON DELETE CASCADE,
    parent_id     UUID REFERENCES team(id) ON DELETE CASCADE,  -- 支持部门树（可选层级）
    name          TEXT NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    deleted_at    TIMESTAMPTZ
);
CREATE INDEX idx_team_org ON team(org_id);

-- Project（岗位）：层级中间执行点
CREATE TABLE project (
    id            UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    org_id        UUID NOT NULL REFERENCES organization(id) ON DELETE CASCADE,  -- 冗余 org_id 便于行级隔离直接过滤
    team_id       UUID NOT NULL REFERENCES team(id) ON DELETE CASCADE,
    name          TEXT NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    deleted_at    TIMESTAMPTZ
);
CREATE INDEX idx_project_org ON project(org_id);
CREATE INDEX idx_project_team ON project(team_id);

-- VirtualKey（个人）：治理枢纽——鉴权 + 归因 + 限流三合一（PRD F5.2 / architecture.md §5.2）
CREATE TABLE virtual_key (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    org_id          UUID NOT NULL REFERENCES organization(id) ON DELETE CASCADE,  -- 冗余 org_id
    team_id         UUID NOT NULL REFERENCES team(id) ON DELETE CASCADE,
    project_id      UUID NOT NULL REFERENCES project(id) ON DELETE CASCADE,
    key_hash        BYTEA NOT NULL,            -- SHA-256(明文 key)，绝不存明文
    key_prefix      TEXT NOT NULL,             -- 明文前若干位（如 sk-pan-xxxx）供 UI 识别/检索，非密钥
    name            TEXT,
    allowed_models  TEXT[] NOT NULL DEFAULT '{}',  -- 模型白名单（空=全允许由上层策略管）
    rpm             INTEGER,                   -- 每分钟请求数限制（NULL=不限）
    tpm             BIGINT,                    -- 每分钟 token 限制
    status          TEXT NOT NULL DEFAULT 'active',  -- active | disabled | expired
    expires_at      TIMESTAMPTZ,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    deleted_at      TIMESTAMPTZ
);
CREATE UNIQUE INDEX idx_vk_key_hash ON virtual_key(key_hash);  -- 鉴权主查找路径
CREATE INDEX idx_vk_org ON virtual_key(org_id);
CREATE INDEX idx_vk_project ON virtual_key(project_id);
-- 注：VirtualKey 绝不持有真实 provider key（真实凭证在 KMS，§4.4）

-- ═══════════════ 治理对象（architecture.md §5.5）═══════════════

-- Budget：分层预算执行（PRD F4.3）。owner 多态指向 org/team/project/vk 任一层
CREATE TABLE budget (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    org_id          UUID NOT NULL REFERENCES organization(id) ON DELETE CASCADE,  -- 冗余便于行级隔离
    owner_type      TEXT NOT NULL,            -- 'org' | 'team' | 'project' | 'vk'
    owner_id        UUID NOT NULL,            -- 指向对应层级对象 id（多态，应用层校验一致性）
    period          TEXT NOT NULL,            -- 'daily' | 'weekly' | 'monthly' | 'custom'
    limit_quota     NUMERIC(20,6) NOT NULL,   -- 额度（成本单位，如人民币元）
    used_quota      NUMERIC(20,6) NOT NULL DEFAULT 0,  -- 已用（异步累加，最终一致）
    soft_threshold  NUMERIC(5,4) NOT NULL DEFAULT 0.8,  -- 软阈值占比（越线告警）
    hard_threshold  NUMERIC(5,4) NOT NULL DEFAULT 1.0,  -- 硬阈值占比（越线 402 阻断）
    alert_state     SMALLINT NOT NULL DEFAULT 0,  -- 0=正常 1=已软告警（幂等一次）
    reset_at        TIMESTAMPTZ NOT NULL,     -- 下次重置时间点
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX idx_budget_owner ON budget(owner_type, owner_id, period);  -- 一个 owner 一个 period 一条
CREATE INDEX idx_budget_org ON budget(org_id);

-- RoutePolicy：L3 路由策略（PRD F1.2 / F8.x）
CREATE TABLE route_policy (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    org_id          UUID NOT NULL REFERENCES organization(id) ON DELETE CASCADE,
    owner_type      TEXT NOT NULL,            -- 策略绑定层级
    owner_id        UUID NOT NULL,
    rules_json      JSONB NOT NULL,           -- 声明式条件($and/$or：岗位/任务/成本/延迟/数据等级)+目标模型/梯度
    semantic_enabled BOOLEAN NOT NULL DEFAULT false,  -- 语义路由开关（默认关，shadow→灰度）
    enabled         BOOLEAN NOT NULL DEFAULT true,
    priority        INTEGER NOT NULL DEFAULT 0,  -- 多策略命中时的优先级
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX idx_route_policy_owner ON route_policy(owner_type, owner_id);
CREATE INDEX idx_route_policy_org ON route_policy(org_id);

-- GuardrailPolicy：L2 内容安全策略（PRD F7.4）
CREATE TABLE guardrail_policy (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    org_id          UUID NOT NULL REFERENCES organization(id) ON DELETE CASCADE,
    owner_type      TEXT NOT NULL,
    owner_id        UUID NOT NULL,
    pre_rules_json  JSONB NOT NULL DEFAULT '[]',  -- pre 脱敏规则（可逆/不可逆 + PII 实体类型）
    post_rules_json JSONB NOT NULL DEFAULT '[]',  -- post 审核规则
    reversible      BOOLEAN NOT NULL DEFAULT false,  -- 可逆(AES 金库) vs 不可逆(redact/hash)
    jailbreak_check BOOLEAN NOT NULL DEFAULT true,
    fail_open       BOOLEAN NOT NULL DEFAULT true,   -- 热路径 fail-open 开关
    mode            TEXT NOT NULL DEFAULT 'enforce', -- enforce | flag(只标记不阻断) | off
    enabled         BOOLEAN NOT NULL DEFAULT true,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX idx_guardrail_policy_owner ON guardrail_policy(owner_type, owner_id);
CREATE INDEX idx_guardrail_policy_org ON guardrail_policy(org_id);

-- ReasoningPolicy：reasoning 回传策略表持久化（§2.4，可配）
CREATE TABLE reasoning_policy (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    provider_id     TEXT NOT NULL,            -- provider 标识（deepseek/openai/anthropic/volcengine...）
    model_pattern   TEXT NOT NULL,            -- 模型匹配（精确名或前缀/正则）
    strip_decision  TEXT NOT NULL DEFAULT 'strip_all',  -- keep|keep_with_signature|strip_text|strip_all（默认关=strip_all）
    note            TEXT,
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX idx_reasoning_policy ON reasoning_policy(provider_id, model_pattern);

-- AdminUser + RBAC（PRD F5.3，casbin-rs 策略可另存或用 casbin 自己的存储适配器）
CREATE TABLE admin_user (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    org_id          UUID NOT NULL REFERENCES organization(id) ON DELETE CASCADE,
    email           TEXT NOT NULL,
    role            TEXT NOT NULL,            -- org_admin | team_lead | project_lead | viewer
    scope_team_id   UUID REFERENCES team(id),     -- team_lead 的管辖范围
    scope_project_id UUID REFERENCES project(id),  -- project_lead 的管辖范围
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX idx_admin_user_org ON admin_user(org_id);
```

**价目录**（PriceCatalog，PRD F4.5）：官方价目录**随二进制分发、代码维护**（不灌 DB），故**不建表**——以代码内静态结构 + 可选 DB override 表（`model_price_override`，未配则用代码目录、不走兜底超收）。DB override 表从略（结构同 `model / input_ratio / output_ratio / cached_ratio`）。

### 4.2 ClickHouse — append-only（推理记录 + 审计）

承接 architecture.md §5.4 推理记录 + §L6 审计。CH 列存、append-only、高吞吐写入，与 TZ 原生栈对齐。

```sql
-- ═══════════════ 推理记录（architecture.md §5.4，append-only）═══════════════
-- 每次推理一条，供 L5 读侧四维聚合 + L6 审计检索
CREATE TABLE inference_record (
    trace_id        UUID,
    ts              DateTime64(3) DEFAULT now64(3),
    -- 四维归因（PRD F4.2：账号/应用/模型/provider）+ 租户层级
    org_id          UUID,
    team_id         UUID,
    project_id      UUID,
    vk_id           UUID,
    app_tag         LowCardinality(String),   -- 应用维度（来自 tag_key/header）
    model           LowCardinality(String),   -- 模型维度
    provider        LowCardinality(String),   -- provider 维度
    -- 用量（input/output/reasoning/cached 分列，计费精确）
    input_tokens    UInt64,
    output_tokens   UInt64,
    reasoning_tokens UInt64,
    cached_tokens   UInt64,
    cost            Decimal(20,6),            -- 成本（价目录算出）
    -- 可靠性 / 路由可观测
    latency_ms      UInt32,
    ttft_ms         Nullable(UInt32),
    route_decision  String,                   -- L3 决策来源（condition/semantic/default + 目标模型）
    fallback_hops   UInt8,                     -- fallback 跳数（0=主命中）
    final_provider  LowCardinality(String),   -- 实际命中的 provider（fallback 后）
    status          LowCardinality(String),   -- ok | error | budget_blocked | rate_limited
    -- 大对象引用（§7.3）
    content_ref     String,                   -- S3 引用（大 body+thinking 卸载，空=未留存或 inline）
    archive_tier    LowCardinality(String)    -- off | metadata | full
)
ENGINE = MergeTree
PARTITION BY toYYYYMM(ts)                      -- 按月分区，便于冷热分层 + 生命周期 TTL
ORDER BY (org_id, ts, trace_id)                -- 主排序键含 org_id：行级隔离 + 租户查询高效
TTL toDateTime(ts) + INTERVAL 6 MONTH TO VOLUME 'cold';  -- 热数据到期转冷卷（§7.3）

-- ═══════════════ actor 审计事件（PRD F6.1，append-only 不可篡改）═══════════════
CREATE TABLE audit_log (
    id              UUID DEFAULT generateUUIDv4(),
    ts              DateTime64(3) DEFAULT now64(3),
    org_id          UUID,                      -- 租户根（行级隔离）
    -- actor 归因四元组：谁(actor)、何时(ts)、对哪个资源(target)、做了什么(action)
    actor_type      LowCardinality(String),    -- admin | system | vk
    actor_id        String,                    -- admin_user.id / vk.id / 'system'
    action          LowCardinality(String),    -- create|update|delete|budget_block|auth_fail|guardrail_block|key_rotate|gdpr_erase...
    target_type     LowCardinality(String),    -- budget | virtual_key | route_policy | inference | channel_key...
    target_id       String,
    result          LowCardinality(String),    -- success | denied | error
    trace_id        UUID,                      -- 关联推理请求（若由请求触发）
    detail          String,                    -- JSON 细节（变更前后 diff / 拒绝原因）
    source_ip       String
)
ENGINE = MergeTree
PARTITION BY toYYYYMM(ts)
ORDER BY (org_id, ts, actor_id)                -- 按 org + actor 检索高效（PRD F6.1 可按 actor/target 检索）
TTL toDateTime(ts) + INTERVAL 24 MONTH;        -- 审计长留存（合规）
-- 不可篡改：仅 INSERT，应用层禁 UPDATE/DELETE（GDPR 删除走专门流程 §7.4，且删除本身记审计）
```

**ClickHouse 写入路径**（PRD §10.1 开放问题、execution-plan.md §0.1 开放决策）：
- **方案 (a) 直接批量写入器**（推荐，贴近 architecture.md「与 TZ 原生栈对齐」原意）：FFLO 侧用 ClickHouse 原生 client 批量异步写入（攒批 + 定时 flush），与 TZ 自己写 observability 到 CH 共用基础设施但表独立。
- **方案 (b) 先 PG 再 ETL**：先落 PG 再异步 ETL 进 CH（退路，若直写运维不可接受）。
- **本设计采用 (a)**；最终待 P3 前定（PRD §10.1）。CH 写入封装在 L5 `AttributionLedger` / L6 `ContentRetention` 的异步路径里（§3.2），攒批降低写放大。

### 4.3 行级隔离方案（以 org_id 为根强制下钻）

> 承接 architecture.md §5.1 + PRD F5.4（High 风险）：以 `org_id` 为根强制下钻，覆盖所有查询路径，漏一处即跨租户泄漏。这是 PRD §10.1 标注的 High 风险，Go 参考实现的最大遗漏面（execution-plan.md §0.1：「无全局行级 Scope 钩子，每个资源各自 `Where`，漏一处=泄漏」）。**Rust 路径用类型系统 + 强制 repository 层把这件事做成「漏不掉」**。

**设计要点（三道防线）**：

1. **冗余 `org_id` 到每张业务表**：team / project / virtual_key / budget / route_policy / guardrail_policy 都冗余 `org_id`（见 §4.1 DDL），使行级过滤无需 JOIN 即可直接 `WHERE org_id = ?`；CH 的 `inference_record` / `audit_log` 把 `org_id` 放进 `ORDER BY` 主键前缀，过滤高效。

2. **类型强制的租户作用域**（Rust 优于 Go 的关键）：所有数据访问经统一 repository 层，查询入口强制携带 `TenantScope`：

```rust
// 不可绕过的租户作用域令牌——由 L0 鉴权产出，repository 方法签名强制要求
struct TenantScope { org_id: OrgId, /* team/project/vk 视调用方权限收窄 */ }

trait ScopedRepository {
    // 所有查询方法签名都吃 &TenantScope —— 编译期强制：没有 scope 就查不了库
    async fn find_budgets(&self, scope: &TenantScope, owner: OwnerRef) -> Result<Vec<Budget>>;
    async fn find_virtual_keys(&self, scope: &TenantScope) -> Result<Vec<VirtualKey>>;
    // ...每个资源同理
}
```

   - 没有 `TenantScope` 就调不到 repository 查询方法（编译期阻断），杜绝 Go 里「忘了加 `Where(org_id)`」类遗漏。
   - repository 实现内部统一拼 `WHERE org_id = scope.org_id`（+ 按权限收窄 team/project），调用方无法绕过。

3. **Postgres RLS 兜底**（纵深防御）：对关键表开启 PG 原生 Row-Level Security policy，以会话变量 `app.current_org` 强制过滤——即使应用层 repository 出现疏漏，DB 层再兜一道：

```sql
ALTER TABLE virtual_key ENABLE ROW LEVEL SECURITY;
CREATE POLICY rls_vk_org ON virtual_key
    USING (org_id = current_setting('app.current_org')::uuid);
-- 每请求事务开始时 SET LOCAL app.current_org = '<鉴权得到的 org_id>'
-- 对 budget / route_policy / guardrail_policy / team / project 同理
```

4. **越权用例全覆盖测试**（PRD §8 成功指标「跨租户越权用例 0 通过」）：每个资源的跨租户读 / 写各一组否定用例，CI 强制——任何新增资源 / 查询路径必须配套越权拒绝测试。

### 4.4 Provider 凭证（入 KMS，库内按 id 引用）

承接 architecture.md §5.3 + PRD F1.4 / D2 / §6 安全。真实 provider key 绝不明文落库。

```sql
-- provider 凭证元数据表：库内只存 KMS 引用 + 指纹，绝无明文/密文本体
CREATE TABLE provider_credential (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    org_id          UUID NOT NULL REFERENCES organization(id) ON DELETE CASCADE,
    provider        LowCardinality(String) NOT NULL,  -- openai | anthropic | deepseek...（按租户可多套）
    kms_key_ref     TEXT NOT NULL,            -- KMS/Vault 中的密钥引用 id（运行时按此解出真实 key）
    key_fingerprint BYTEA,                    -- HMAC 指纹（供检索/去重，非明文匹配）
    rotation_state  TEXT NOT NULL DEFAULT 'active',  -- active | rotating（双 key 并存灰度）| retired
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    rotated_at      TIMESTAMPTZ
);
CREATE INDEX idx_provider_cred_org ON provider_credential(org_id);
```

**运行时注入**（引用 architecture.md §5.3 + §L4）：L4 `CredentialInjector` 按 `TenantScope` + 目标 provider 查 `provider_credential.kms_key_ref` → 从 KMS 解出真实 key → 经 TZ `ClientInferenceParams.credentials` 以 `CredentialLocation::Dynamic(key)` 按请求注入。**解出的明文 key 仅在内存、随请求生命周期，不落任何持久层 / 日志**。缓存层（若有）缓存解密明文避免每请求打 KMS，但带短 TTL + 轮换失效（对应 execution-plan.md PR-2.4 教训：缓存解密明文 + 轮换支持双 key 灰度）。

### 4.5 迁移策略

- **工具**：`sqlx::migrate!`（编译期校验的版本化迁移）或 `refinery`，单一 migration owner（对应 execution-plan.md「指定单一 migration owner」教训）。
- **追加式**：列只追加不删改（drop 列须经独立废弃周期）；大表加列离峰预迁移（对应 execution-plan.md「大表加列需启动期迁移」）。
- **CH 与 PG 分治**：PG 走结构化迁移；CH 表用 `ON CLUSTER`（多副本时）+ 物化视图按需，schema 变更走 `ALTER TABLE ... ADD COLUMN`（CH 加列廉价）。
- **行级隔离不可后补遗漏**：新增任何业务表，迁移 PR 必须同时（a）冗余 `org_id`、（b）注册进 `ScopedRepository`、（c）配 RLS policy、（d）补越权否定用例——四件套缺一不可（防 §4.3 的 High 风险）。

---

## 5. TensorZero 嵌入集成设计

> 承接 architecture.md §3（嵌入边界）+ §L4 + p0-spike-plan.md（实测 API）。本节给 L4 如何封装实测的 `EmbeddedGateway` + `ClientInferenceParams`，以及「租户路由策略 → TZ variant/provider 配置」映射层，并给 spike B 退路的接口对等设计。

### 5.1 EmbeddedGateway 进程内初始化（L4 封装）

基于 p0-spike-plan.md 实测：`ClientBuilderMode::EmbeddedGateway { config_file, clickhouse_url, postgres_config, valkey_url, timeout, verify_credentials, allow_batch_writes }` 进程内构建、不绑 HTTP 端口、observability 可全 None。

```rust
// 启动期构建一次，全进程单例（TzClientHandle）
async fn build_tz_client(cfg: &FFLOCoreConfig) -> Result<tensorzero::Client> {
    tensorzero::ClientBuilder::new(ClientBuilderMode::EmbeddedGateway {
        config_file: Some(cfg.tz_config_path.clone()),  // TZ model/provider/variant 配置（§5.2 生成）
        clickhouse_url: None,    // observability 运行期关——FFLO 在 L6 自落审计（architecture.md §L4）
        postgres_config: None,   // FFLO 自管控制面（PG），不复用 TZ 的
        valkey_url: None,        // FFLO 自管 Redis
        timeout: Some(cfg.infer_timeout),
        verify_credentials: false,  // 动态凭证按请求注入，不在启动期校验
        allow_batch_writes: false,
    }).build().await
}
```

**设计要点**：
- **单例**：`Client` 构建一次存入 `TzClientHandle`，全请求共享（构建涉及解析配置 + 初始化 provider adaptor，不可每请求重建）。
- **observability 全关**：CH/PG/Valkey 全 None——TZ 不写自己的 observability，FFLO 在 L6 用自己的数据模型落审计 / 推理记录（§4.2）。这与 architecture.md §L4「observability 运行期可关，但仍编译进二进制」一致。
- **配置来源**：`tz_config_path` 指向的 TZ 配置由 §5.2 映射层从 FFLO 控制面（RoutePolicy + provider_credential）生成。

### 5.2 「租户路由策略 → TZ variant/provider 配置」映射层

> 这是 L4 与控制面之间的关键适配层（architecture.md §7 模块②「仅租户策略 → routing 的配置映射」）。FFLO 的治理语义（RoutePolicy / 租户 / 模型白名单）→ TZ 的 `ModelConfig.routing` 梯度 + provider 配置。

**两段职责切分（引用 architecture.md §L3 正交关系）**：
- **L3 决定 `RouteDecision`**：主模型 + fallback 梯度（候选模型有序列表）+ 决策来源。这是「智能选模」。
- **L4 把 `RouteDecision` 映射成 TZ inference 调用**：目标 model + routing 梯度 → TZ `ClientInferenceParams` 的 model_name / variant 选择。这是「可靠性执行」。

**映射设计**：

| FFLO 概念 | TZ 概念 | 映射方式 |
|---|---|---|
| `RouteDecision.primary_model` + `fallback_gradient: Vec<Model>` | `ModelConfig.routing: Vec<Arc<str>>` | FFLO 候选梯度有序列表 → TZ routing 数组（主→次顺序）。p0 实测 `routing=["bad","good"]` 真实触发 |
| 模型 → provider 绑定 | TZ `[models.X.providers.Y]` 配置 | 每个 FFLO 模型映射到 TZ 的一个或多个 provider 条目 |
| 按租户的真实 provider key | `ClientInferenceParams.credentials` + `CredentialLocation::Dynamic` | §4.4 / §5.3 动态注入，**不写进 TZ 静态配置** |
| 加权 / 延迟 LB + 渠道冷却（PRD F1.3） | TZ variant 权重 / fallback | 复用 TZ variant 机制 |

**配置生成时机**：
- **静态部分**（模型→provider 拓扑、routing 梯度骨架）：从 RoutePolicy + 模型库生成 `tz_config`，启动期加载 + 控制面变更时热重载（重建 `Client` 或用 TZ 支持的动态配置接口）。
- **动态部分**（按租户的真实 key、按请求的 model 选择）：每请求经 `ClientInferenceParams` 注入，不进静态配置（避免租户凭证落配置文件）。

```rust
// L4 每请求组装（InferenceInvoker）
async fn build_inference_params(
    decision: &RouteDecision,
    tenant: &TenantScope,
    ir_input: TzInput,
) -> ClientInferenceParams {
    ClientInferenceParams {
        model_name: Some(decision.primary_model.clone()),  // L3 选定主模型
        // routing 梯度由 tz_config 中该 model 的 ModelConfig.routing 提供（静态骨架）
        input: ir_input,                                    // L1 OutboundDenormalizer 产物
        credentials: CredentialInjector::inject(tenant, &decision.primary_model).await,  // 动态租户凭证
        stream: ir_input.stream,
        // ...其余 sampling/tags 透传
        tags: build_tags(tenant),  // tag_key scoping（借 TZ per-key 用量原语，architecture.md §L5）
    }
}
```

### 5.3 动态凭证注入（与多租户最契合点）

引用 p0-spike-plan.md：动态凭证是 TZ 与 FFLO 多租户最契合的一点（`providers/anthropic.rs:217` 等以 `CredentialLocation::Dynamic(key)` 解析）。设计落地见 §4.4「运行时注入」——`CredentialInjector` 是 L4 与 KMS 之间的桥，把 `provider_credential.kms_key_ref` 解出的明文 key 放进 `ClientInferenceParams.credentials` 的 `HashMap<String, ClientSecretString>`，TZ 各 provider adaptor 按 `Dynamic(key)` 取用。**同一模型不同租户用各自密钥，密钥不串租户**（PRD F1.4 验收标准）。

### 5.4 spike B（进程包裹）退路的接口对等设计

> 承接 architecture.md §3.3：spike B 是退路（TZ 作 Docker sidecar + HTTP 包裹），何时退守见 §3.3。本节给「接口对等」设计——使 L4 封装可在 A/B 间切换而不动 L0–L3。

**关键设计：L4 封装隐藏在 trait 后，A/B 两实现对等**：

```rust
// L0–L3 只依赖这个 trait，不感知 TZ 是进程内 crate 还是 HTTP sidecar
#[async_trait]
trait ReliabilityKernel {
    async fn infer(&self, params: InferenceRequest) -> Result<InferenceOutput, KernelError>;
    fn infer_stream(&self, params: InferenceRequest)
        -> BoxStream<'_, Result<IrChunk, KernelError>>;
}

// spike A（默认）：进程内 TZ crate
struct EmbeddedKernel { client: tensorzero::Client }
// spike B（退路）：HTTP 调用下游 tensorzero/gateway 容器
struct SidecarKernel { http: reqwest::Client, base_url: Url }

impl ReliabilityKernel for EmbeddedKernel { /* 调 client.inference */ }
impl ReliabilityKernel for SidecarKernel { /* POST /inference, 解析 SSE */ }
```

- **`InferenceRequest` / `InferenceOutput` 是 FFLO 自有 DTO**（不直接暴露 `ClientInferenceParams` 给上层），两实现各自映射——A 映射到 crate API，B 序列化成 TZ 的 HTTP `/inference` 请求体。
- **功能等价**（architecture.md §3.3）：fallback / retry / 流式 / 动态凭证在两实现里行为一致；B 的代价是多一跳网络 + 多一个部署件。
- **切换点**：启动期按配置选 `EmbeddedKernel` 或 `SidecarKernel` 注入；L0–L3 代码零改。这把「长期是否维持 crate 深嵌 vs 退回 sidecar」（PRD §10.2 开放问题 5）变成一个可逆的注入决策。

---

## 6. 计量 / 计费 / 预算设计

> 承接 architecture.md §L5 + PRD 模块④（F4.1–F4.6）。对内定调：四维归因 + 分层预算 + 超预算告警，最终一致 + 对账。

### 6.1 四维归因落账模型

> PRD F4.2：四维 = 账号 / 应用 / 模型 / provider。落账写 CH `inference_record`（§4.2），读侧按四维 + 租户层级聚合。

| 维度 | 来源 | CH 列 |
|---|---|---|
| 账号（who） | VK → org/team/project | `org_id` / `team_id` / `project_id` / `vk_id` |
| 应用（which app） | 请求 tag / header（借 TZ `tag_key` scoping） | `app_tag` |
| 模型（which model） | L3 决策选定 | `model` |
| provider（which upstream） | L4 实际命中（fallback 后） | `provider` / `final_provider` |

**落账流程**（异步，§3.2）：L4 返回后，`TokenCounter` 用 `IrUsage`（input/output/reasoning/cached 分列）+ `PriceCatalog` 算 `CostBreakdown` → `AttributionLedger` 异步写一条 `inference_record` + 增量 `UPDATE budget SET used_quota = used_quota + cost`。reasoning / cached token 单列计价（PRD F4.1 golden 计费用例须含 reasoning/cached）。

### 6.2 分层预算校验时序（任一层超限 → 402）

> PRD F4.3：组织 → 部门 → 项目 → 个人，软阈值告警 / 硬阈值阻断。

**预检（同步，请求前，§3.1 步骤 BudgetGuard.pre_check）**：

```
对请求归属的每一层 owner（vk → project → team → org，自底向上）：
  查该层 Budget（Redis 缓存视图，miss 回 PG）
  若 used_quota + pending_est > limit_quota × hard_threshold：
    → 返回 402 budget_exceeded（拦在出栈前，未到上游）
    → L6 同步记审计（actor=vk, action=budget_block, target=该层 budget）
  否则放行到下一层校验
全部层通过 → 出栈到 L4
```

- **`pending_est`**：本请求的预估成本（按 max_tokens × 价目录粗估），用于并发期间的乐观拦截；响应回来后用实际成本回补 `used_quota`、释放 `pending`。
- **对内最终一致降级**（PRD §2.2 / F4.x）：不做 #18730 级 Lua 原子扣减硬防超卖。`pre_check` 用 `used + pending` 估算，并发下允许轻微超用，由 §6.4 对账补正。硬阈值阻断准确率目标 100%（PRD §8）指的是稳态下，不是并发瞬时严格。

**结算（异步，响应后）**：实际成本写 CH + 更新 Budget.used；若 `used / limit` 越过 `soft_threshold` 且 `alert_state == 0` → 发告警 + 置 `alert_state = 1`（幂等一次，PRD F4.3「告警一次」）。

### 6.3 RPM / TPM 限流（Redis 滑窗）

> PRD F4.4：防滥用 / 护上游配额（非对外防超卖）。

- **算法**：Redis 滑动窗口（sorted set 按时间戳，或固定窗口计数器）；按 VK 的 `rpm` / `tpm` 配额。
- **两道限流分工**：L0 `EdgeRateLimiter`（粗粒度 DoS 防护）+ L5 `RpmTpmLimiter`（按 VK 精细配额）。超 RPM/TPM → 429（按 key 隔离，PRD F4.4 验收）。
- **TPM 的 token 估算**：请求前按 max_tokens 估、响应后用实际 token 校准窗口计数（与预算 pending 类似的乐观模式）。

### 6.4 对内最终一致 + 对账 job

> PRD F4.6：账面 vs 实付双口径，超用补对账。

- **ReconcileJob**（离线定时）：对账「账面成本」（CH `inference_record` 聚合）vs「实付成本」（若有上游账单 / 实际计费口径）→ 产出差异报表。
- **超用补对账**：并发期间预算轻微超用（§6.2 最终一致的代价）由对账 job 识别 + 补记，不在热路径做硬扣减。
- **价目录守护**（PRD F4.5）：`PriceCatalog` 随二进制分发官方价，未配价模型不走兜底超收（对应 Go 参考的 mimo 77× 超收 bug 类，execution-plan.md PR-A1）——这是结构性消灭「漏配价走兜底」的设计。

---

## 7. 审计 / 留存 / 合规设计

> 承接 architecture.md §L6 + PRD 模块⑥（F6.1–F6.5）。actor 审计 schema 见 §4.2 `audit_log`；本节给事件语义、分级留存、GDPR 流程、S3 卸载引用模型。

### 7.1 actor 审计事件 schema（append-only）

> schema DDL 见 §4.2 `audit_log`。核心 = actor / action / target / ts 四元组（PRD F6.1 + architecture.md §5.5）。

**事件语义**：

| 字段 | 语义 | 取值要点 |
|---|---|---|
| `actor_type` + `actor_id` | 谁 | admin（admin_user.id）/ vk（virtual_key.id）/ system |
| `action` | 做了什么 | 配置类（create/update/delete）+ 安全类（auth_fail/budget_block/guardrail_block/key_rotate/gdpr_erase） |
| `target_type` + `target_id` | 对哪个资源 | budget / virtual_key / route_policy / guardrail_policy / inference / channel_key |
| `ts` | 何时 | DateTime64(3) |
| `result` | 结果 | success / denied / error |
| `org_id` | 租户根 | 行级隔离 + 按租户检索 |
| `detail` | 细节 | 变更前后 diff（配置类）/ 拒绝原因（安全类） |

**不可篡改保证**：CH `audit_log` 仅 INSERT；应用层禁 UPDATE/DELETE（GDPR 删除走 §7.4 专门流程，且删除操作本身记一条 `action=gdpr_erase` 审计）。写入边界见 §1.7 / §3.2——安全相关审计同步落账，配置类审计异步（有界队列 + WAL 防丢）。

### 7.2 留存档位（off / metadata / full）

> PRD F6.2：三档位。`virtual_key` / `guardrail_policy` 或全局配置决定档位，落 `inference_record.archive_tier`。

| 档位 | 留存内容 | 存储 |
|---|---|---|
| **off** | 不留内容，仅四维 + 用量 + 成本（计量必需） | CH `inference_record`（无 content_ref） |
| **metadata** | + 元数据（模型 / 路由决策 / token / 截断摘要） | CH（content_ref 空或小摘要） |
| **full** | + 全量 req/resp/thinking | 大 body+thinking 卸载 S3（content_ref 指向），CH 存引用 |

### 7.3 分级留存生命周期（热 CH / 冷 S3 / 脱敏档）

> PRD F6.3 + architecture.md §L6：热数据 ClickHouse、冷数据 / 大对象 S3 生命周期、全量 vs 脱敏档。

- **热（CH）**：近期 `inference_record` + `audit_log`，按月分区（§4.2 `PARTITION BY toYYYYMM(ts)`）。
- **冷（CH TO VOLUME → S3）**：CH `TTL ... TO VOLUME 'cold'`（§4.2）把过期分区移到冷卷；超长期大对象本就在 S3。
- **大对象（S3/R2）**：full 档位的 req/resp/thinking 卸载 S3，按 §7.5 引用模型。
- **全量 vs 脱敏档**：脱敏档存经 L2 anonymize 后的内容（PII 已替换），供合规场景；全量档存原文（访问受 RBAC 严格限制）。
- **生命周期**：S3 lifecycle policy 按档位设保留期 + 到期清理；CH TTL 到期 drop 分区。

### 7.4 GDPR 级联删除流程

> PRD F6.4：按 tenant / trace_id 级联删 DB + 对象存储，无残留。`GdprEraser::erase`（§1.7，离线管理操作）。

```mermaid
sequenceDiagram
    autonumber
    participant A as Admin(授权)
    participant G as GdprEraser
    participant PG as Postgres
    participant CH as ClickHouse
    participant S3 as S3/R2
    participant AU as audit_log

    A->>G: erase(scope: org_id | trace_id)
    G->>AU: 先记审计(action=gdpr_erase, result=started)
    G->>S3: 1. 删 content_ref 指向的所有大对象(按 scope 查 CH 拿引用清单)
    G->>CH: 2. 删 inference_record(WHERE org_id/trace_id) — ALTER TABLE DELETE(mutation)
    G->>CH: 3. 删该 scope 的内容留存(脱敏档/全量档)
    G->>PG: 4. 级联删租户对象(org→team→project→vk→budget...,ON DELETE CASCADE)
    Note over G,PG: org 软删先置 deleted_at,确认后硬删(防误删)
    G->>AU: 末记审计(action=gdpr_erase, result=success, detail=删除计数)
    G-->>A: EraseReport(各层删除条数,残留校验)
```

**要点**：
- **删除顺序**：先 S3（大对象）→ CH（推理记录 + 内容）→ PG（租户对象，靠 `ON DELETE CASCADE` 级联）。先删引用目标再删引用，避免孤儿。
- **审计悖论处理**：删除操作本身记审计（`gdpr_erase` 事件保留在 audit_log，不被自身删除——审计是合规要求的「删除证据」）；但被删租户的**业务审计内容**按 scope 一并清理。
- **残留校验**：`EraseReport` 含各层删除计数 + 残留扫描（确认无遗漏，PRD F6.4「无残留」验收）。
- **行级隔离复用**：删除的 scope 过滤复用 §4.3 的 `org_id` 下钻，确保不误删他租户。

### 7.5 大 body / thinking 卸载 S3 的引用模型

> architecture.md §5.4：大 body + thinking 按引用入 S3/R2 + 留存档位。

- **卸载判据**：body / thinking 超阈值（如 > 32KB）或 full 档位时卸载 S3；小内容可 inline（视档位）。
- **引用结构**：`inference_record.content_ref` = S3 对象 key（如 `fflocore/<org_id>/<yyyy-mm>/<trace_id>.json`），CH 只存引用 + 元数据，不存大对象本体。
- **写入非原子**（execution-plan.md PR-3.3 教训）：S3 写与 CH 行写非原子 → 可能产生孤儿对象（S3 有、CH 无）；用 reconcile job 周期扫描 S3 与 CH 引用对账清理孤儿。
- **快照纪律**（§3.2）：异步卸载前从 `RequestCtx` 取 owned 快照（body/thinking 内容、trace_id、org_id），不捕获请求作用域引用。
- **读取**：审计 / 调取时按 `content_ref` 从 S3 取回，访问受 RBAC + 行级隔离双重管控。

---

## 8. Guardrails / PII 与语义路由 sidecar 接口

> 承接 architecture.md §L2 / §L3 + §4 红线（专有 IP 走 sidecar 隔离）。本节给 Presidio 与 SR sidecar 的调用契约、超时 / 熔断 / fail-open。两者均进程外，经本地 HTTP / IPC。

### 8.1 Presidio sidecar 调用契约（L2）

> PRD F7.2 + architecture.md §L2：可逆（encrypt→surrogate→decrypt，金库）/ 不可逆（redact/hash/mask）。**可逆金库逻辑在 sidecar 侧**（守 AGPL 边界 + 专有 IP，architecture.md §4.3）。

| 操作 | 契约 | 调用方 / 时机 | 返回 |
|---|---|---|---|
| **analyze** | `POST /analyze { text, entities?, language }` | L2 pre（GuardrailChain.run_pre） | `[{entity_type, start, end, score}]`（PII 实体定位） |
| **anonymize** | `POST /anonymize { text, analyzer_results, anonymizers }` | L2 pre（脱敏） | `{ anonymized_text, items, vault_ref? }`（可逆时含金库引用） |
| **deanonymize** | `POST /deanonymize { anonymized_text, vault_ref }` | L2 post（去匿名化，回程还原） | `{ text }`（原值还原） |

**可逆 vs 不可逆**：
- **可逆**：anonymize 时 sidecar 把「surrogate ↔ 原值密文（AES，key 入 KMS）」映射存金库（FFLO 侧 `ReversibleVault` 存 Redis），返回 `vault_ref`；post 阶段 deanonymize 按 `vault_ref` 还原（PRD F7.2 可逆往返正确）。
- **不可逆**：redact / hash / mask，无金库、不可还原（PRD F7.2 不可逆不可还原）。

**超时 / 熔断 / fail-open**（PRD F7.1 + architecture.md §L2）：

| 机制 | 设计 |
|---|---|
| 超时 | 每次 sidecar 调用带超时（如 pre 200ms）；超时视作组件不可用 |
| 熔断 | `CircuitBreaker`（§1.3）：连续失败 N 次打开熔断，半开探测恢复 |
| **fail-open** | 熔断打开 / 超时 → **放行主链路**（不阻断业务），但向 L6 写 `guardrail_degraded` 审计 + 打 span（PRD F7.1「fail-open 不致 5xx」）。安全降级可观测、可追责 |

### 8.2 RouteLLM / vLLM SR sidecar 调用契约（L3）

> PRD F8.1 + architecture.md §L3：语义路由是全自研空白区 + 专有 IP，移植 RouteLLM / vLLM SR / FrugalGPT 算法跑在 SR sidecar。**路由算法在 sidecar 侧**（守 IP + AGPL 边界）。

| 操作 | 契约 | 调用方 / 时机 | 返回 |
|---|---|---|---|
| **classify** | `POST /classify { prompt_features, candidate_models, policy }` | L3（SemanticRouterClient.classify） | `{ route_class: simple\|complex, target_model, confidence }` |
| **shadow**（同 classify，旁路） | 同上，但结果不生效 | L3 shadow 模式（PRD F8.3） | 同上，仅落 span 供 A/B |

**超时 / 熔断 / fail-open**（PRD F8.2 + architecture.md §10 High 风险「热路径延迟」）：

| 机制 | 设计 |
|---|---|
| 超时 | classify 带紧超时（路由决策在热路径，如 50–100ms）；超时即放弃语义决策 |
| 熔断 | 同 §8.1 CircuitBreaker |
| **fail-open（回落）** | SR 超时 / 熔断 → **回落到 RoutePolicy 的默认模型 / 原渠道选择**（PRD F8.2「失败回落原渠道选择，不中断」），落 span 标记回落原因 |
| shadow → 灰度 | 语义路由 ROI 未知（PRD §10.2 / architecture.md §L3）：先 shadow 观察真实流量收益 → 再灰度开 `route_policy.semantic_enabled`。漂移监控（PRD F8.4）跟踪决策质量 |

**与 L4 的衔接**：SR 返回的 `target_model` 进 `RouteDecision`，经 §5.2 映射层成为 TZ inference 的 model 选择；SR 只决定「打哪个模型」，不碰 fallback 梯度（梯度仍由 RoutePolicy / TZ routing 提供）。

---

## 9. 相关文档

| 文档 | 内容 | 关系 |
|---|---|---|
| [`PRD.md`](PRD.md) | 产品需求：目标、范围、34 条功能需求（F1.1–F8.4）、验收标准、成功指标 | 本文是 PRD 各功能需求的 HOW 落地（WHAT/WHY → HOW） |
| [`architecture.md`](architecture.md) | 系统架构：五层 L0–L6 分层、数据面/控制面分离、TensorZero 嵌入拓扑、数据模型概览、AGPL 边界 | **本文的直接上游**：架构定边界，本文补组件/schema/时序级细节（多处「详见 system-design.md」即本文） |
| [`tech-doc.md`](tech-doc.md) | 技术细节：Rust crate 清单与版本、TensorZero 依赖图裁剪与 feature gate、pinned rev、crates.io 镜像、构建/CI、KMS 集成 | 本文留给它的实现细节见 §10「留给 tech-doc 的边界」 |
| [`task-list.md`](task-list.md) | 任务分解：P1–P4 阶段任务、依赖、里程碑、语义路由灰度节奏 | 本文给「怎么设计」，task-list 给「按什么顺序做」 |

**上游素材**：[`rust-feasibility-research.md`](rust-feasibility-research.md)（可行性调查 + 协议转换难点 + 数据模型细节）· [`p0-spike-plan.md`](p0-spike-plan.md)（P0 去风险实测：EmbeddedGateway + ClientInferenceParams API 实证）。

---

## 10. 留给 tech-doc.md 的实现细节（边界声明）

本文止于设计，以下实现细节明确留给 [`tech-doc.md`](tech-doc.md)，本文不展开：

- **Rust crate 选型与版本**：axum/tower/tokio 版本、serde 派生、sqlx/clickhouse client、redis、casbin-rs、reqwest 等具体 crate 与 feature。
- **TensorZero 依赖图裁剪**：~475 crate 图的 feature gate 砍 optimizer/eval 线、直接依赖 `tensorzero-core` 的可行性、pinned git rev 选择。
- **crates.io 镜像与构建**：rsproxy.cn / USTC 稀疏镜像配置、`git-fetch-with-cli`、CI 构建矩阵、二进制裁剪。
- **KMS 集成实现**：AWS KMS / GCP / Vault adapter 的具体 SDK 调用、本地 env AES-GCM 退化、缓存解密明文的 TTL 策略。
- **错误类型体系**：各层 Error enum 定义、HTTP 状态码映射（401/402/429/5xx）的具体实现。
- **sidecar 部署形态**：Presidio / SR sidecar 的容器化、IPC vs 本地 HTTP 端口、健康检查。
- **序列化细节**：IR typed-enum 的 serde tag 约定、wire 格式的精确字段名兼容（含各 provider 版本差异）。

---

*版本 v1.0 | 2026-06-02 | FFLO · 百工 FFLOCore · 系统详细设计（承接 architecture.md）*
