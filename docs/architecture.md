# FFLO · 百工 FFLOCore — 开发架构蓝图（Rust 路径）

> 版本：v1.0（Rust 蓝图首版）· 日期：2026-06-02
> 状态：**权威开发蓝图** · 适用阶段：P1 起开发的架构依据
> 取代：`FFLOFFLOCore/docs/blueprint.md`（Go 版五层蓝图，方法论可借鉴，技术选型已过时——详见 §9）
> 上游素材：[`rust-feasibility-research.md`](rust-feasibility-research.md)（可行性调查 + 五层蓝图雏形）、[`p0-spike-plan.md`](p0-spike-plan.md)（P0 去风险实测）

---

## 0. 文档定位与既定决策

本文把目前只「嵌在可行性调查报告里」的 Rust 架构升格为**独立、权威的开发蓝图**。它向上承接产品总览中「FFLOCore = 融万模于一殿，构企业 AI 之根基与守护」的中枢层定位（见 `FFLO产品架构总览.md`），向下作为 system-design / tech-doc / task-list 的架构总纲。

**本文聚焦架构层**：分层职责、层间边界、关键选型、数据模型概览。**不写**组件级时序图与完整 schema（留 `system-design.md`），**不写** Rust crate / 依赖图 / 构建细节（留 `tech-doc.md`），相应处会注明「详见 …」。

### 0.1 不可动摇的既定决策（本文所有内容须与之一致）

1. **混合架构** = **TensorZero（Apache-2.0）嵌入作 L4 可靠性内核** + 自建 L0–L3 / L5–L6 企业治理 + **参考 new-api（AGPL，clean-room）协议转换实现**加速。不纯 fork 任一单项目。
2. **L4 嵌入方式已 P0 实测拍板**：走 **spike A（crate 进程内嵌入）**。`ClientBuilderMode::EmbeddedGateway` 可不绑 HTTP 端口、零 infra（ClickHouse/Postgres/Valkey 全可 None）在进程内初始化，并真实触发 provider/variant fallback 梯度。spike B（Docker sidecar + HTTP 包裹）为退路。
3. **TensorZero 原生供给（直接复用）**：provider/variant fallback 梯度、retry + 指数退避 + jitter、流式 fallback、`ClientInferenceParams.credentials` 按请求动态凭证注入、推理级 observability（ClickHouse）。
4. **TensorZero 硬缺口（自建边界）**：入口仅 OpenAI 兼容（无 `/v1/messages`、无 Gemini 入口）、无 RBAC / 多租户、无 Guardrails / PII、无 actor 归因审计、国产 provider 仅 DeepSeek 一家、无语义/降本路由。
5. **许可红线**：Apache-2.0 可嵌入闭源二进制分发（P0 已逐字核验）；new-api 的 AGPL-3.0 代码**仅 clean-room 参考、绝不链接或移植进 Rust 二进制**；专有 IP（语义路由算法 / 可逆 PII 金库）走**独立 sidecar 隔离**。
6. **产品定调**：对内企业定制 · 私有化部署 · **不做对外计费 / 分销**。计费收窄为**对内成本归因 + 部门 / 项目预算管控 + 超预算告警**，可省去面向终端付费方的高精度并发防超卖。

---

## 1. 架构总览

### 1.1 一句话混合策略

> **以 TensorZero 作进程内嵌入的 L4 可靠性承重墙（最难、最易错、确定性最高的复用项），在其外自建 L0–L3 企业入口与治理、L5–L6 计量与审计，全程规避 AGPL —— 让 FFLO 能以自有品牌、闭源二进制把网关交付给企业客户私有部署。**

### 1.2 五大架构原则

- **数据面 / 控制面分离**：数据面（L0–L4 热路径）无状态、可水平扩展、低延迟；控制面（租户 / 预算 / 策略 / 凭证 / 审计）有状态、强一致优先。请求热路径只读控制面的缓存视图（Redis），写路径异步落库，避免治理逻辑拖慢转发。
- **OpenAI 兼容为规范线协议**：内部统一以 OpenAI Chat/Responses 语义为「线协议」基准，其余协议（Anthropic Messages、Gemini）在边缘归一化进出。这也与 L4（TensorZero 入口仅 OpenAI 兼容）天然对齐。
- **中立 IR（hub-and-spoke）做协议枢纽**：所有入口协议先转成一份中立 Intermediate Representation，再由 IR 转出到目标 provider，把适配器复杂度从 O(M×N) 降到 O(M+N)。reasoning / 多模态 / 工具调用 / provider 私有特性都在 IR 上建模。
- **VirtualKey 为治理枢纽**：单一对象同时承载鉴权、成本归因、限流三职责，向上挂租户层级，向下绝不暴露真实 provider 凭证。
- **专有价值物理隔离**：语义路由算法、可逆 PII 金库等专有 IP 与 AGPL 参考边界，都通过 sidecar / IPC 与主网关解耦，既守 IP 又守许可红线。

### 1.3 分层总览图

```
                          ┌─────────────────────────────────────────────┐
   客户端 / 工肆 FFLOWork   │  Chat   Responses   Anthropic /v1/messages   │   四协议入口
   (Work / Code)  ───────▶│         Gemini generateContent               │
                          └───────────────────────┬─────────────────────┘
═══════════════════════════ 数据面（无状态 · 热路径） ═══════════════════╪══════════════════
                                                  ▼
   ┌──── L0 入口 / 边缘 ───────────────────────────────────────────────────────────┐
   │  TLS · 四协议路由 · VirtualKey 鉴权 · trace 注入 · 边缘限流 · SSE 流式         │  自建 (axum/tower)
   └───────────────────────────────────────┬──────────────────────────────────────┘
                                            ▼
   ┌──── L1 协议转换（中立 IR · hub-and-spoke） ──────────────────────────────────┐
   │  provider 协议 ⇄ IR ⇄ provider 协议 · Chat↔Responses 字段映射                │  自建 IR crate
   │  reasoning 按 provider 回传策略 · 私有特性 lossy 标记                          │  (参考 new-api clean-room)
   └───────────────────────────────────────┬──────────────────────────────────────┘
                                            ▼
   ┌──── L2 Guardrails / PII（pre/post · sidecar） ───────────────────────────────┐
   │  pre 脱敏(可逆 AES 金库 / 不可逆 redact·hash) · post 审核 · 越狱检测 · fail-open│  自建 + Presidio sidecar
   └───────────────────────────────────────┬──────────────────────────────────────┘
                                            ▼
   ┌──── L3 路由 & 语义降本 ──────────────────────────────────────────────────────┐
   │  声明式条件路由 · 语义/成本路由(简单→便宜 / 复杂→强) · 决策发 span · 可回落    │  条件路由自建
   │                                                                               │  语义路由 = SR sidecar
   └───────────────────────────────────────┬──────────────────────────────────────┘
                                            ▼
   ┌──── L4 可靠性内核【复用 TensorZero · 进程内嵌入】 ───────────────────────────┐
   │  有序 fallback 梯度 · retry+指数退避+jitter · 流式 fallback · 动态凭证注入     │  ◆ TensorZero crate
   │  EmbeddedGateway：不绑 HTTP · observability 可关 · 零 infra 可跑               │    (P0 spike A 实测)
   └───────────────────────────────────────┬──────────────────────────────────────┘
                                            ▼
                              ┌─────────────────────────┐
                              │   上游 Provider（40+）   │  Claude / GPT / Gemini /
                              │   含国产线 + 自部署       │  DeepSeek / Qwen / Kimi …
                              └─────────────────────────┘

═══════════════════════════ 控制面（有状态） ════════════════════════════════════════════════
   ┌──── L5 计量 / 计费 / 治理 ────────────┐   ┌──── L6 审计 / 留存 / 可观测 ──────────┐
   │ 四维成本归因(账号/应用/模型/provider) │   │ 全量 req/resp/thinking 分级留存         │
   │ 分层预算(Org→Team→Project→VKey)        │   │ (热 ClickHouse / 冷 S3-R2)             │
   │ RPM/TPM 限流 · 超预算告警              │   │ actor 归因审计 · GDPR 删除 · OTLP/Prom │
   └────────────────┬──────────────────────┘   └──────────────────┬───────────────────┘
                    │                                              │
        ┌───────────┴──────────┬──────────────┬───────────────────┴──────┬──────────────┐
     Postgres               Redis          ClickHouse                S3 / R2          KMS / Vault
   (租户/预算/key/策略)  (限流计数·PII金库)  (推理+审计 append-only)  (大body/thinking)  (provider 凭证)
```

---

## 2. 分层详解 L0–L6

每层给出：**职责 / 复用 vs 自建 / 技术选型 / 与 TensorZero 关系**。组件级时序与完整接口契约见 `system-design.md`；crate 选择与版本见 `tech-doc.md`。

### L0 — 入口 / 边缘

> **协议原生路由注脚（[ADR 0010](adr/0010-protocol-native-routing.md)，2026-06-09）**：本层「四协议入口归一化进 IR 翻译」之外另有一条**协议原生**快路——发现期把双协议上游编译成协议变体 `base#<token>`（如 `mimo#anthropic`，`type=anthropic` + `api_base` 直打上游 `/anthropic`），网关据**入口协议**把基名改写到对应原生变体：命中则原生直透（不经 L1 翻译），无变体则回落翻译。详见 L3 注脚。

- **职责**：四协议入口统一接入（OpenAI Chat、OpenAI Responses、Anthropic `/v1/messages`、Gemini `generateContent`）；TLS 终止；VirtualKey 鉴权（解析 `Authorization` / `x-api-key` / `x-goog-api-key`）；trace_id 注入与透传；边缘级限流（粗粒度防护）；SSE 流式连接管理与背压。
- **复用 vs 自建**：**自建**。TensorZero 入口仅 OpenAI 兼容（`/openai/v1/chat/completions` + `/embeddings` + 原生 `/inference`），无 `/v1/messages`、无 Gemini 入口——这是其四大缺口之首，必须自建。
- **技术选型**：`axum` + `tower`（HTTP 路由、中间件栈、限流 / 超时 layer）+ `tokio`——刻意与 TensorZero 同栈，降低 L0↔L4 阻抗。
- **与 TensorZero 关系**：L0 完全在 TensorZero 之外、之前。它把四协议请求归一化后交给 L1，最终由 L4（嵌入的 TensorZero）出栈到 provider。TensorZero 不感知入口协议差异。

### L1 — 协议转换（中立 IR）

- **职责**：provider 协议 ⇄ 中立 IR ⇄ provider 协议的 hub-and-spoke 枢纽。难点三项：① **Chat↔Responses 字段映射**（`messages→input`、`system→instructions`、`choices→typed output`、`output_text` 需 HTTP 层合成、`previous_response_id` 有状态会话）；② **reasoning / thinking 跨轮回传**——作 IR 一等节点，**按 provider 回传策略表**决定回传或剥离（DeepSeek-V4-thinking 要回传，R1 / o 系列剥离），避免 LiteLLM #27946 类多轮失败；③ **provider 私有特性**（`cache_control` / `thinking_budget` / `encrypted_reasoning`）作 IR 扩展节点并带 **lossy 标记**。
- **复用 vs 自建**：**自建 IR crate**（serde typed enum 建模 input / typed output items / reasoning 节点 / tool 节点 / 多模态 / provider 扩展）。**参考 new-api** 已实证的三向格式转换（OpenAI⇄Claude⇄Gemini）的字段映射作 **clean-room 重写**（只读其 `RelayFormat` 设计意图，不抄代码、不链接）。
- **技术选型**：`serde` typed enum 为 IR 载体；转换器按 provider 拆模块。
- **与 TensorZero 关系**：IR 出栈时降级为 TensorZero 能接受的 OpenAI 兼容 `Input` 结构（spike 已验证 `serde_json` 构造 `Input` 可直喂 `client.inference`）。TensorZero 自身的 provider adaptor 负责 OpenAI 兼容 → 各家线协议的最后一跳；FFLO 的 IR 负责入口四协议 → OpenAI 兼容这一段 TensorZero 不覆盖的部分。
  > IR 字段级建模与 Chat↔Responses 完整映射表见 `system-design.md`。

### L2 — Guardrails / PII（sidecar）

> **pilot 实装注脚（[ADR 0006](adr/0006-guardrail-pii-engine.md)，2026-06-07）**：本节原案的「Presidio sidecar + Redis AES 可逆金库 + KMS」是 **GA 形态**。**pilot 实装=进程内 Rust 引擎**（`fflocore-guardrail`，kernel-free）：因对内私有化使「sidecar 进程隔离规避 AGPL/IP 传染」论据不成立 → 零重依赖、零网络跳、零新增传递 crate。可逆 PII 改 **per-request 内存 map + 短句柄、无 AES/Vault**（同进程 pre/post 往返不需加密）。Presidio/ML NER sidecar 作 `GuardrailChain` trait 后门留 GA。

- **职责**：pre（入栈）脱敏 + post（出栈）审核的内容安全闸门。可逆脱敏（encrypt → surrogate → 回程 decrypt，金库存映射）vs 不可逆（redact / hash / mask）；越狱 / 提示注入检测；策略按租户绑定；热路径 **fail-open**（带超时 + 熔断，安全组件故障不阻断主链路，但记审计）。
- **复用 vs 自建**：**自建策略编排 + Presidio sidecar**（PII 识别 / 匿名化 / 去匿名化）。TensorZero 完全无 Guardrails / PII——纯自建边界。
- **技术选型**：Presidio 作 PII 引擎跑在独立 sidecar（Python，经 IPC / 本地 HTTP）；可逆金库映射存 Redis（AES 密钥入 KMS）；guardrail 链在 IR 上执行。
- **与 TensorZero 关系**：完全在 L4 之外、在 L1 之后 L3 之前。**可逆 PII 金库是专有 IP，物理隔离为独立 sidecar**——既守 IP，也把 AGPL 参考与专有逻辑的边界划清。

### L3 — 路由 & 语义降本

> **pilot 实装注脚（[ADR 0007](adr/0007-routing-engine-in-process.md)，2026-06-07）**：本节原案的「SR sidecar（Python/vLLM + ModernBERT/RouteLLM 分类器）」是 **GA 形态**。**pilot 实装=进程内 Rust 引擎**（`fflocore-routing`，kernel-free）：条件路由=声明式规则引擎（自建）；语义降本=**进程内 embedding 路由**（类别质心 + 余弦 + 阈值，port semantic-router MIT 思路；query 向量经 `Embedder` trait → 配置的 OpenAI 兼容 `/v1/embeddings`，不走 kernel）。因对内私有化使「sidecar 进程隔离规避 AGPL/IP 传染」论据不成立 → 零重 ML 依赖、零新增传递 crate。路由**永不致请求失败**（`decide` 不返 Err、失败回落入口 model）；**shadow 优先**（ROI 未知，默认 shadow、不影响计费）。SR sidecar / ML 分类器作 `Router`/`Embedder` trait 后门留 GA。

> **协议原生路由注脚（[ADR 0010](adr/0010-protocol-native-routing.md)，2026-06-09）**：协议原生路由=**L3 之后的正交协议面**——L3 选「打哪个模型」，协议面再据**入口协议**决定该模型走原生变体直透还是 L1 翻译（发现编译变体 `base#<token>`、网关改写基名→原生变体、否则翻译；变体名只进路由键、计费/归因全用基名）。详见 L0 注脚。

- **职责**：在确定最终目标模型 / provider 前的智能决策层。① **声明式条件路由**（按岗位 / 任务 / 成本 / 延迟 / 数据等级，$and/$or 条件）；② **语义 / 成本路由**（简单请求→便宜模型、复杂请求→强模型）；③ 每次路由决策发 OTLP span（可观测 + 可回放）；④ 失败可保守回落到默认模型。
- **复用 vs 自建**：**条件路由自建**；**语义路由是全自研空白区**（所有被调查的 Rust 项目均无现成实现）——移植 RouteLLM（强 / 弱二元，matrix-factorization）/ vLLM Semantic Router（ModernBERT 分类）/ FrugalGPT（级联）算法，跑在 **SR sidecar**。
- **技术选型**：条件路由规则引擎自建（策略即代码 / 策略表）；语义路由模型推理走独立 SR sidecar（Python / vLLM），主网关经 IPC 调用拿「目标模型」决策。
- **与 TensorZero 关系**：L3 决定「打哪个模型 / 哪条 routing 梯度」，再把决策交给 L4 执行。TensorZero 的 `ModelConfig.routing: Vec<Arc<str>>` 是 fallback 梯度（可靠性），不是语义路由（智能选模）——二者正交：L3 选「主模型 + 候选梯度」，L4 负责在梯度内按可靠性策略迭代。
  > 语义路由 ROI 未知，建议先 shadow 观察真实流量收益再灰度；上线节奏见 `task-list.md`。

### L4 — 可靠性内核【复用 TensorZero · 进程内嵌入】

- **职责**：企业自研最难、最易出错的一块——有序 fallback 梯度 + retry（指数退避 + jitter，~5 次）+ 多级超时 + **流式 fallback**（流中途失败保留已发与切换）+ **按请求动态凭证注入**。这是整个架构的**承重墙**。
- **复用 vs 自建**：**直接复用 TensorZero**（确定性最高的复用项）。P0 已实测：
  - `ClientBuilderMode::EmbeddedGateway { config_file, clickhouse_url, postgres_config, valkey_url, … }` 进程内初始化，**不绑 HTTP 端口、ClickHouse/Postgres/Valkey 全 None 可跑**；
  - fallback 梯度 `routing = ["bad","good"]` 真实触发（primary 失败 → 自动落次选 → 返回响应），运行时实证非纸面；
  - 动态凭证 = `ClientInferenceParams.credentials: HashMap<String, ClientSecretString>`，各 provider 以 `CredentialLocation::Dynamic(key)` 在请求时解析——**与 FFLO 多租户按租户注入上游 key 最契合**。
- **技术选型**：`tensorzero` 客户端 crate，git 依赖 pin 死 rev（未发 crates.io、无 semver 承诺，按「功能可用、API 契约不稳定」对待，升级走灰度）。
- **与 TensorZero 关系**：这一层**就是** TensorZero。FFLO 把它当作进程内库链接，喂 OpenAI 兼容 `Input` + 动态凭证 + routing 配置，拿回归一化响应 / 流。observability 运行期可关（FFLO 自己在 L6 落审计），但仍编译进二进制。
  > 嵌入边界、依赖图裁剪、退路 spike B 见 §3；crate 依赖与构建细节见 `tech-doc.md`。

### L5 — 计量 / 计费 / 治理

- **职责**：① 每请求 token 计数（input / output / reasoning / cached）+ 成本核算；② **四维成本归因**（账号 / 应用 / 模型 / provider）；③ **分层预算**（Organization → Team → Project → VirtualKey，任一层超限即阻断或告警）；④ RPM / TPM 限流（Redis 滑窗，超限 402 预算 / 429 限流）；⑤ 读侧成本报表与对账。**对内定调**下重心是归因 + 预算管控 + 超预算告警，可降级面向付费方的高精度并发防超卖。
- **复用 vs 自建**：**自建为主**。部分借 TensorZero 的 `tag_key` scoping 做 per-key 用量原语，但 TensorZero **只有 cost 追踪、无预算执行**（对抗验证已否决「TensorZero 提供预算上限 / 告警」）——预算、分层、四维归因均自建。数据模型**参考 new-api** 的四维计费地基（clean-room）。
- **技术选型**：Postgres 存租户 / 预算 / 策略；Redis 存限流计数器与预算窗口；ClickHouse 存 append-only 推理记录供读侧聚合。写路径异步（不拖慢热路径）。
- **与 TensorZero 关系**：TensorZero 的 per-key 限流原语（model_inference / token / cost 资源）可作底层计数参考，但 FFLO 的分层预算执行点在控制面、由 L5 自建——因为治理层与 FFLO 租户模型强绑定，无法直接复用 TensorZero 的 namespace 隔离。

### L6 — 审计 / 留存 / 可观测

- **职责**：① 全量 req / resp / thinking 内容分级留存（热数据 ClickHouse、冷数据 / 大对象 S3-R2 生命周期、全量 vs 脱敏档位）；② **actor 归因审计**（谁、何时、对哪个租户资源做了什么，append-only）；③ GDPR 删除 / 数据主权；④ OTLP + Prometheus 指标导出 + Grafana。
- **复用 vs 自建**：推理级 observability **复用 TensorZero** 的 ClickHouse 模式（异步可观测）；**actor 归因审计 / GDPR / SOC2 控制自建**——TensorZero 仅有推理级 observability、无用户归因审计（第四大缺口）。
- **技术选型**：ClickHouse（热推理 + 审计）；S3 / R2（大 body + thinking，按引用 + 生命周期）；OpenTelemetry SDK 打 span；Prometheus `/metrics` + Grafana 看板。
- **与 TensorZero 关系**：TensorZero 写自己的推理 observability 到 ClickHouse（可关）；FFLO 在 L6 写自己的 actor 审计 + 内容留存到同栈 ClickHouse / S3。二者数据模型独立，共用基础设施。
  > 分级留存策略、审计事件 schema、GDPR 删除流程见 `system-design.md`。

---

## 3. TensorZero 嵌入边界

### 3.1 复用什么（嵌入即得）

| 能力 | TensorZero 载体 | P0 证据 |
|---|---|---|
| provider / variant fallback 梯度 | `ModelConfig.routing: Vec<Arc<str>>` 顺序迭代 | 单测 `test_model_config_infer_stream_routing_fallback`；spike A 运行时触发 |
| retry + 指数退避 + jitter | `utils/retries.rs` | 源码核验 |
| 流式 fallback | `model.rs`（流式路径） | 源码单测背书 |
| 按请求动态凭证注入 | `ClientInferenceParams.credentials` + `CredentialLocation::Dynamic` | `providers/anthropic.rs:217` 等解析 |
| 推理级 observability | EmbeddedGateway → ClickHouse（可关） | `EmbeddedGateway` 字段 |

### 3.2 不用什么（FFLO 自建，TensorZero 缺口）

- 入口协议：TensorZero 仅 OpenAI 兼容 → **四协议 IR 入口自建（L0/L1）**。
- RBAC / 多租户 / 组织团队模型：TensorZero 仅模型 namespace 隔离、UI auth "coming soon" → **租户层级 + 行级隔离 + RBAC 自建（L5）**。
- Guardrails / PII → **自建 + Presidio sidecar（L2）**。
- actor 归因审计 → **自建（L6）**。
- 语义 / 降本路由 → **自建 + SR sidecar（L3）**。
- 国产 provider：原生仅 DeepSeek → 其余先走 OpenAI 兼容 shim，按一致性测试结果对高频 / 高怪癖厂商逐家升级原生 adaptor。

### 3.3 嵌入方式（spike A 已验证；spike B 退路）

- **主方案 spike A（crate 进程内嵌入）—— 已实测可行、推荐**：`tensorzero` 客户端 crate 以 path/git 依赖链接进 FFLO 二进制，EmbeddedGateway 进程内起、零 infra 可跑、fallback 真实触发。优点：把可靠性内核以进程内库直接复用，无额外网络跳 / 部署件。
- **退路 spike B（Docker sidecar + HTTP 包裹）**：跑官方 `tensorzero/gateway` 容器作下游进程，L0–L3 在前包裹经 HTTP 调用。**何时退守**：若 §3.4 的供应链 / 编译重量在 CI / 交付中不可接受，或需要硬 semver 契约。功能等价，代价是多一跳网络 + 多一个部署件。

### 3.4 依赖图 ~475 crate 的裁剪策略

P0 实测：`tensorzero` 客户端 crate 连带拉入整个 workspace + 传递依赖 **~475 crate**（含 `deno_core` / 全套 AWS SDK / `sqlx` / `tonic` / `otel`），`cargo check` 3m22s、full build 4m36s、debug 二进制 147M——这是 spike A 的**最大代价**（供应链 / 审计 / 编译面）。裁剪方向：

- **砍 evaluations / optimizers 线**：`tensorzero` 客户端 crate 连带拉入 `evaluations` / `tensorzero-optimizers`（→ `deno_core` 等重依赖）。FFLO 只需 inference + routing + fallback，可直接依赖 `tensorzero-core` 或用 feature gate 砍掉 optimizer / eval 线，把 475-crate 图压下来。
- **observability 运行期关、但仍编译进二进制**：ClickHouse / Postgres / Valkey 可 None 关闭运行期行为，裁剪需从依赖 feature 入手而非仅运行期开关。
- **国内网络前提**：必配 crates.io 镜像（rsproxy.cn 稀疏镜像 / USTC）+ `git-fetch-with-cli`——否则直连 crates.io ~12s/连接，475 crate 拉不动。这是 Go 路径不存在的一项运维前提。
  > 具体 feature gate、pinned rev、镜像配置见 `tech-doc.md`。

---

## 4. 许可与 IP 红线

P0 已逐字核验，三条红线为架构硬约束：

1. **TensorZero = Apache-2.0，可嵌入闭源分发**（HIGH 置信）。根 LICENSE 逐字未改的 Apache-2.0；全仓无 `license-key / enterprise-only / feature_gate / paywall` 命中；`crates/deny.toml` allow-list 无 GPL/AGPL/LGPL（弱 copyleft MPL-2.0 仅当修改 MPL 文件本身才需公开该文件，不污染专有代码）；无 NOTICE 文件 → §4(d) N/A。**FFLO 可合法地把闭源、改造过、内嵌 TensorZero 的网关交付企业客户私有部署，无需披露源码**。归属义务仅：随产品附 Apache-2.0 文本 + 保留改过源码的版权声明；商标（§6 不授予）→ 可用 FFLO 自有品牌，但不得以「TensorZero」名义营销 / 暗示背书。
2. **new-api = AGPL-3.0，仅 clean-room 参考、不链接**。其字段映射 / 渠道管理 / 计费数据模型可作架构参考，但**绝不把 AGPL 代码链接或移植进 Rust 二进制**，否则触发 AGPL 传染。这是相对 Go blueprint（以 AGPL fork 为底座、需谈双授权）的**根本性去风险**。
3. **专有 IP 走独立 sidecar 隔离**。语义路由算法（L3）、可逆 PII 金库（L2）等 FFLO 专有价值一律走独立服务 / sidecar，经网络 · IPC 与网关解耦——既守 IP，也确保 AGPL 参考边界与专有逻辑物理分离。

> ⚠️ 律师须对实际 vendor 的精确 pinned commit 跑 `cargo deny check licenses` + `cargo license`（含 UI npm 扫描），确认零 GPL/AGPL、清点任何 MPL-2.0 文件、确认各 provider SDK / fixtures 自带条款（工程尽调，非法律意见）。

---

## 5. 核心数据模型（概览）

> 仅给字段级要点与对象职责。完整 DDL / 索引 / 迁移留 `system-design.md`。

### 5.1 租户层级（每层都是预算 / 配额 / 限流执行点）

```
Organization ──< Team(部门) ──< Project(岗位) ──< VirtualKey(个人)
```

- **Organization**：企业租户根。一个企业租户对应一套隔离边界；行级隔离以 `org_id` 为根强制下钻，越权用例须全覆盖（防跨租户泄漏）。
- **Team（部门）/ Project（岗位）**：承载层级与分层预算的中间执行点。
- **VirtualKey（个人）**：见 §5.2 枢纽。

每层都可挂 Budget + RPM/TPM 配额；任一层超限即在 L5 阻断（402 预算 / 429 限流）或告警。

### 5.2 VirtualKey（治理枢纽）

单一对象三合一：**鉴权单元 + 成本归因单元 + 限流单元**。字段要点：

- `key_hash`（存哈希，不存明文）、`allowed_models`（模型白名单）、`budget`（额度 + 重置窗口）、`rpm` / `tpm`（限流）、`org_id` / `team_id` / `project_id`（租户外键）。
- **绝不暴露 / 持有真实 provider key**——真实凭证在 KMS，运行时经 L4 `dynamic::` 按租户注入。

### 5.3 Provider 凭证（入 KMS）

- 真实 provider key 存 KMS / Vault，库内**按 id 引用**。
- 运行时 L4 经 `ClientInferenceParams.credentials` 以 `CredentialLocation::Dynamic(key)` 按租户注入——P0 已证实这是 TensorZero 与多租户最契合的一点。

### 5.4 推理记录（ClickHouse · append-only）

每次推理一条 append-only 记录，字段要点：`trace_id` / `key_hash` / `org-team-project` / `app tag` / `model` / `provider` / `tokens(in/out/reasoning/cached)` / `cost` / `latency` / `route_decision` / 时间戳。大 body + thinking 按引用入 S3/R2 + 留存档位。供 L5 读侧聚合 + L6 审计。

### 5.5 控制面治理对象（要点）

| 对象 | 职责 | 字段要点 |
|---|---|---|
| **Budget** | 分层预算执行 | 归属层级外键、额度、已用、重置窗口、软 / 硬阈值 |
| **AuditLog** | actor 归因审计（append-only） | actor、动作、目标资源、租户、时间、结果 |
| **RoutePolicy** | L3 路由策略 | 条件（岗位 / 任务 / 成本 / 延迟 / 数据等级）、目标模型 / 梯度、语义路由开关 |
| **GuardrailPolicy** | L2 内容安全策略 | 租户绑定、pre / post 规则、可逆 vs 不可逆、越狱检测开关、fail-open 配置 |
| **IR（在途，非持久化）** | 协议枢纽载体 | 归一化 input、typed output items、reasoning 节点(+回传策略)、tool / 结构化 / 多模态节点、provider 扩展(`cache_control` / `thinking_budget` / `encrypted_reasoning`) + lossy 标记 |

---

## 6. 技术栈

> 选型原则、版本、crate 清单见 `tech-doc.md`；此处给架构级技术栈骨架。

| 维度 | 选型 | 说明 |
|---|---|---|
| 语言 / 运行时 | **Rust** + `tokio` | 与 L4（TensorZero）同栈；强制 Rust 1.94 / edition 2024 |
| HTTP / 中间件 | `axum` + `tower` | L0 入口、限流 / 超时 / trace layer；与 TensorZero 同栈降低阻抗 |
| 可靠性内核 | **TensorZero crate**（嵌入） | L4，git 依赖 pin rev |
| 关系库 | **Postgres** | 租户 / 预算 / key / 策略（控制面强一致） |
| 缓存 / 计数 | **Redis** | 限流计数器、预算窗口、可逆 PII 金库映射 |
| 分析库 | **ClickHouse** | 推理记录 + actor 审计（append-only），与 TensorZero 原生栈对齐 |
| 对象存储 | **S3 / R2** | 大 body + thinking 留存 + 生命周期 |
| 密钥管理 | **KMS / Vault** | provider 凭证按 id 引用，运行时动态注入 |
| PII 引擎 | **Presidio sidecar** | L2 识别 / 匿名化 / 去匿名化（独立进程） |
| 语义路由 | **RouteLLM / vLLM Semantic Router sidecar** | L3 简单 / 复杂分类（独立进程，移植算法） |
| 可观测 | **OpenTelemetry + Prometheus + Grafana** | L6 span / 指标 / 看板 |
| **国内网络前提** | **crates.io 镜像（rsproxy.cn / USTC）+ `git-fetch-with-cli`** | 否则 ~475 crate 依赖图拉不动（Go 路径不存在的运维前提） |

---

## 7. 模块 → 层映射（复用 vs 自建）

承接产品总览三大模块（模型路由 Routes / Token 治理 Quotas / 数据沉淀 Vault），细化为八大工程模块落层：

| # | 模块 | 落在层 | 复用 | 自建 |
|---|---|---|---|---|
| ① | 协议转换（IR） | L1 | new-api 字段映射（clean-room 参考） | IR crate、reasoning 回传策略表、provider 扩展 + 能力协商 |
| ② | 可靠性 fallback | L4 | **TensorZero（直接复用）** | 仅租户策略 → routing 的配置映射 |
| ③ | 语义 / 成本路由 | L3 | RouteLLM / vLLM SR / FrugalGPT 算法 | 真实流量 A/B + 漂移监控 + SR sidecar 集成（专有 IP） |
| ④ | 多维计费 / 计量 | L5 | new-api 四维计费地基（clean-room 参考）；TensorZero `tag_key` 用量原语 | 四维归因账本、读侧对账、财务导出 |
| ⑤ | 财务 / 预算 | L5 | — | 分层预算 + RPM/TPM（Redis 402/429）、预算燃尽告警 |
| ⑥ | Guardrails / PII | L2 | **Presidio sidecar** | guardrail 链编排、可逆 PII 金库（专有 IP）、租户策略绑定 |
| ⑦ | 审计 / 留存 | L6 | TensorZero ClickHouse observability 模式 | actor 归因审计、分级留存（S3 生命周期）、GDPR / SOC2 |
| ⑧ | 安全 / 多租户 | L5（+ L0 鉴权） | TensorZero 动态凭证注入；KMS | 租户层级 + 行级隔离、admin RBAC（casbin-rs）、密钥轮换 |

---

## 8. 与 Go 蓝图的关系（取代声明）

**本文取代 `FFLOFFLOCore/docs/blueprint.md`**（Go 版五层蓝图）。Go 蓝图的五层架构方法论（统一抽象 + hub-and-spoke IR + 可靠性原语 + 多租户治理 + 语义降本路由、数据面 / 控制面分离、OpenAI 兼容线协议、VirtualKey 枢纽）**仍然成立并被本文继承**；被取代的是技术选型与底座路径。关键差异：

| 维度 | Go 蓝图（被取代） | 本 Rust 蓝图 |
|---|---|---|
| **底座 / 可靠性内核** | new-api（Go）fork，渠道级重试，模型级 fallback 仍需自建 | **TensorZero 嵌入**，原生模型级 fallback + 退避 + jitter + 流式 fallback |
| **许可** | **AGPL-3.0**，对外分发需谈双授权（卡在谈判） | **Apache-2.0**（TensorZero），可闭源分发——根本性去风险 |
| **语言 / 运行时** | Go | **Rust** + axum/tower/tokio（与内核同栈） |
| **协议转换** | new-api 代码直接 fork 改造 | 自建 IR crate，new-api 仅 **clean-room 参考**（规避 AGPL） |
| **专有 IP 边界** | 圈在 new-api fork 内（fork 本身仍 AGPL、客户可见） | 走独立 sidecar 隔离（语义路由 / PII 金库），AGPL 不沾专有逻辑 |
| **国产 provider** | new-api 原生覆盖 40 家 | TensorZero 仅 DeepSeek → 先 OpenAI 兼容 shim，逐家升级原生 adaptor（一项明确的工作量回退） |
| **运维前提** | 标准 Go 构建 | 需 crates.io 镜像 + `git-fetch-with-cli`（~475 crate 依赖图） |

**战略要点**：转 Rust 最大的真实收益**不是性能而是许可**——TensorZero 的 Apache-2.0 让 FFLO 能以自有品牌闭源分发给企业客户私有部署，而 Go 路径卡在 new-api 的 AGPL 双授权谈判上。代价是放弃 new-api 已 PILOT 跑通的实现、并自建国产 provider 原生接入。此权衡已拍板走 Rust（对外分发为刚需），P0 spike 已坐实可行性。

---

## 9. 相关文档

| 文档 | 内容 |
|---|---|
| [`PRD.md`](PRD.md) | 产品需求：目标、范围、用户、功能清单、验收标准 |
| [`system-design.md`](system-design.md) | 系统设计：组件级时序图、完整数据库 schema / DDL、接口契约、IR 字段级映射、审计事件 schema、GDPR 删除流程 |
| [`tech-doc.md`](tech-doc.md) | 技术细节：Rust crate 清单与版本、TensorZero 依赖图裁剪与 feature gate、pinned rev、crates.io 镜像配置、构建 / CI |
| [`task-list.md`](task-list.md) | 任务分解：P1–P4 阶段任务、依赖、里程碑、语义路由灰度节奏 |

**上游素材**：[`rust-feasibility-research.md`](rust-feasibility-research.md)（可行性调查 + 五层蓝图雏形）· [`p0-spike-plan.md`](p0-spike-plan.md)（P0 去风险实测 + A/B 决策）

---

*版本 v1.0 | 2026-06-02 | FFLO · 百工 FFLOCore · Rust 开发架构蓝图（取代 Go 版 blueprint.md）*
