# ADR 0007 — L3 路由引擎形态（进程内 embedding vs SR sidecar）

> 版本：v1.0｜2026-06-07｜**状态：Accepted（用户 2026-06-07 拍板：下一子线=L3 智能路由含语义降本；语义引擎=进程内 embedding 路由）**
> 范围：P3③「L3 路由 & 语义降本」首次落地条件路由 + 语义降本路由。落实 [`p3-l3-intelligent-routing-design`](../superpowers/specs/2026-06-07-p3-l3-intelligent-routing-design.md) §2/§13 决策，**取代** [`architecture.md`](../architecture.md) L3 原案「SR sidecar（Python/vLLM）」的占位选型，作为 **L3.0/L3.1/L3.2 实现**的工程依据。
> 决策者：J（用户，2026-06-07）。提案：本文。承接 [ADR 0006]「对内私有化 → sidecar 论据不成立 → 进程内」先例 + [ADR 0003]「已在树即低成本、零新增传递 crate」方法论。

---

## 1. 背景（Context）

P2（多租户治理）+ P3a/P3b（可观测 + 内容留存）+ P3④（Guardrail/PII，整条 backlog B）已让网关在 pilot 上**无阻断项**。L3 智能路由是 PRD §F8「模块⑧ 语义/降本路由」+ §F1.2「声明式条件路由」——在**确定最终目标模型之前**的智能决策层：① 声明式条件路由（按岗位/任务/成本/延迟/数据等级）② 语义/成本路由（简单→便宜、复杂→强）③ 决策发 span ④ 失败回落。属 GA-tier（**pilot 非阻断**，ROI 未知）。

**architecture.md L3 原案**（120–126 行）写的是「语义路由模型推理走独立 **SR sidecar**（Python/vLLM），主网关经 IPC 调用拿目标模型决策」，移植 RouteLLM（matrix-factorization）/ vLLM Semantic Router（ModernBERT 分类）/ FrugalGPT（级联）算法。本 ADR 偏离该原案，记录依据与边界。

**已锁定约束**（沿用 P2/P3 硬纪律）：

- **边界纪律**：只有 `fflocore-kernel` 可依赖 `tensorzero*`；新 L3 crate `fflocore-routing` 是零-TZ crate，只产中立结构 + 在 `IrRequest` 上读取 / 在中立上下文上决策的纯逻辑。
- **依赖纪律**：「已在树即低成本、零新增传递 crate」（ADR 0003）——宁可复用在树 `reqwest`/`sha2` + 纯 Rust 余弦，也不引重 ML / 线代 SDK。
- **L3↔L4 正交**（kernel `Route` 文档）：L3 选「主模型」，L4（TZ `ModelConfig.routing`）在 provider 梯度内按可靠性迭代——本层只改写 `Route::Model` 目标 model，不碰梯度可靠性。
- **热路径**：路由是**优化层、非闸**——**路由永不致请求失败**（失败=透传基线）；effective model 须贯通计费/留存/限流（成本归因不错配）。
- **凭证 / 基数红线**：metrics **绝不**把 model 名 / 类别名 / 租户 id 当 label（归因走 span 属性 + retention `route_decision`）；embedder key 用 `SecretValue`/secrecy 脱敏。

---

## 2. 决策（Decision）

### D1 — 语义引擎形态：进程内 embedding 路由（可插拔 sidecar 后门），**偏离** architecture「SR sidecar」原案

| 维度 | SR sidecar（原案） | 进程内 embedding（选定） |
|---|---|---|
| 部署 | 独立 Python/vLLM 服务（额外容器 + 网络跳 IPC） | 进程内 crate、零额外运维 |
| 依赖 | 重（ModernBERT/vLLM/torch）+ 跨进程协议 | 在树 `reqwest`/`sha2` + 纯 Rust 余弦，零新增传递 crate |
| 语义机制 | ML 分类器（微调 BERT / matrix-factorization） | embedding 质心 + 余弦 + 阈值（semantic-router 思路） |
| 取向量 | sidecar 内置模型 | `Embedder` trait → 配置的 OpenAI 兼容 `/v1/embeddings`（+缓存） |
| AGPL/IP 隔离 | sidecar 进程隔离论据（守专有路由算法 IP） | **对内私有化 → 论据不成立**（不分发、无 license 传染） |
| 召回/精度 | ML 高精度 | 类别质心余弦（pilot 可接受、shadow 量化收益） |

**依据**：FFLO FFLOCore 是**对内私有化**部署（见 [[fflo-fflocore-overview]]），「sidecar 进程隔离以守专有路由算法 IP / 规避 AGPL 传染」这一原案核心论据**不成立**（无对外分发）——与 [ADR 0006] guardrail 引擎同款判断。进程内 embedding 路由零重依赖、pilot 最快落地、满足 F8.1。语义算法用 **semantic-router（Aurelio，MIT）**的 clean-room 思路（类别示例语句 → 质心 → 余弦匹配 + 置信阈值），**cost tier**（cheap/strong）概念折叠自 **RouteLLM（Apache-2.0）**供 ROI 观测；二者均 permissive license、仅参考算法意图、零移植代码。

**sidecar/ML 不是被否决，是被降级为「未来后端」**：`Embedder`/`Router` 是 trait——ML 分类器 sidecar 可作另一 `Router`/`Embedder` 实现接入（`async` 编排 + 超时已留后门）；GA 若需高精度分类（vLLM SR 已把分类层做成 Rust/Candle，验证方向可行），新增 `SidecarRouter: Router` 即可，不改热路径接缝。

### D4 — 回落哲学：**路由永不致请求失败**（`decide` 不返 `Result`）

`Router::decide` 签名**不返 `Err`**（类型层保证不冒泡）。任何内部不确定性——条件无匹配 / 语义余弦低于阈值 / `Embedder` 超时或 HTTP 错 / 向量空 / 反序列化失败——一律**保守回落到入口 model**（客户端请求的那个），置 `kind=Fallback{reason}`、发 `fflocore_routing_fallback_total{reason}`、不改变请求成败。

**反面教训**（与 guardrail D4 对偶）：guardrail 是「fail-open 不放 PII」，路由是「fail-open 必回落基线」——优化层绝不能反过来变成可用性风险或选到一个未经请求的离谱模型。路由失败的代价应等于「没开路由」，仅此而已。

### D5 — shadow 优先（F8.3）：mode off/shadow/live per-org，shadow 不影响计费

mode 三态 per-policy（默认 + per-org）：`off`（passthrough）/ `shadow`（算决策 + 发 span/metric，但 `effective=requested` **不改写**）/ `live`（改写）。**默认 shadow**——PRD 反复强调「语义路由 ROI 未知 → 先 shadow 观察**真实流量**收益再灰度」。

**承重**：shadow 下 effective=requested → 计费/留存/kernel 全走 requested model（与未改写完全一致），`shadow_would_route`（本会路由到的 model）+ `reroute_total{from_tier,to_tier}` 仅进 span/metric——**绝不**因 shadow 影响真实计费（未实际调用 would-route 模型）。这让 ops 能在零风险下量化「若 live 会省多少」。

### D6 — embedding 来源：`Embedder` trait，不走 kernel

语义路由需 query 向量，但 `fflocore-routing` 是 kernel-free crate（不依赖 `fflocore-kernel`）。决策：定义 `Embedder` trait，默认 `OpenAiEmbedder`（reqwest → 配置的 OpenAI 兼容 `/v1/embeddings` endpoint + key）。

- **embedding 是路由基础设施、非用户 relay**：kernel 是用户推理 relay 的边界（4 协议 → IR → TZ）；路由自身为做决策而取的 embedding 是 infra 调用，与用户 relay 解耦——故不走 kernel 边界，crate 保持 kernel-free。
- **总超时**（仿 [ADR 0003] retention CH 客户端 `CH_REQUEST_TIMEOUT` 教训）：embedder reqwest 客户端必带总超时，避免挂启动 / 堆 spawn；超时 → D4 回落。
- **content-hash 缓存**（`sha2`）：有界 LRU 摊薄重复/相似 prompt 的延迟与成本；仅缓向量、**不缓推理结果**（语义缓存 out of scope）。
- key 用 `SecretValue`/secrecy 脱敏（守 0 明文 key 红线）。

---

## 3. 后果（Consequences）

### 正面

- **零新增传递 crate**：`reqwest`（retention 已直接声明、在树）+ `sha2`（tenancy/guardrail 已用、在 `workspace.dependencies`）+ 纯 Rust 余弦点积（不引 ndarray/nalgebra）；`serde_json`/`async-trait`/`tracing`/`metrics`/`fflocore-types` 既用。`cargo tree -p fflocore-routing` 断言零新 crate 名（ADR 0003 范式）。
- **热路径零 ML 依赖**：条件路由纯 CPU 无 I/O；语义路由仅一次可缓存的 embedding HTTP（默认 shadow，ROI 验证后才进 live 影响延迟）。
- **去风险分批**：L3.1 条件路由确定性、零 embedding，可独立交付（数据等级/岗位硬约束先落地）；L3.2 语义降本默认 shadow，ROI 不确定不上生产。
- **GA 可演进**：SR sidecar / ML 分类器作 `Router`/`Embedder` trait 后门，不改热路径接缝即可接入（vLLM SR 已验证 Rust/Candle 分类可行）。

### 负面 / 缓解

- **语义精度低于 ML 分类器**：embedding 质心 + 余弦不如微调 BERT。**缓解**：默认 shadow 量化真实收益再灰度；类别示例语句可迭代；GA 接 sidecar 后端。
- **embedding 加一次 HTTP（延迟 + 成本）**：每语义请求多一跳。**缓解**：content-hash 缓存 + 总超时 + 默认 shadow（ROI = 推理省钱净 embedding 开销，shadow 先量化为正再 live）。
- **脱敏后文本做语义匹配**：路由排在 guardrail.pre 后（合规：不基于原始 PII），redact 占位可能轻微扰动匹配。**缓解**：占位极稀疏、不显著影响整体意图匹配；合规收益 > 精度损耗。
- **effective model 贯通是新正确性面**：路由改写 model 后，计费/留存/限流回填/per-model 超时都须用 effective model（非 requested），否则成本归因错配。**缓解**：接缝把 effective_model 在所有 ctx 构造前产出（spec §3.4）+ 专项贯通测试（live reroute 后归因到 effective）。

### 中立

- 租户策略 config-only（默认 + per-org 覆盖，boot fail-fast；仿 `GuardrailPolicy`/`RetentionTierPolicy`），不入 DB；architecture §243 的 `RoutePolicy` 控制面 DB 实体留 GA。
- 既有 `config::RoutePolicy{model,primary,fallbacks}`（model→provider 梯度）是 **L4 适配**，与本层（选 model）互补不冲突——其「声明式按租户/标签选梯度本体留 P2」即本层条件路由兑现的部分。

---

## 4. 备选方案（Alternatives Considered）

| 方案 | 否决理由 |
|---|---|
| **SR sidecar（architecture 原案，Python/vLLM + ModernBERT）** | 对内私有化使 IP/AGPL 隔离论据失效；重依赖（torch/vLLM）+ 网络跳 + 额外运维，pilot ROI 低（路由收益本就未知）。降级为未来 trait 后端。 |
| **RouteLLM matrix-factorization / BERT 微调分类器（进程内）** | 需偏好训练数据（Arena/LLM-judge 增广）+ 训练管线 + 重 ML 推理栈；pilot 无训练数据、违依赖纪律。cost-tier 概念已折叠为类别属性。 |
| **FrugalGPT 级联（cheap→打分→升级）** | 二次推理 + 打分器加延迟/成本/复杂度；与「降本」初衷张力大。pilot 单跳 embedding 路由。 |
| **`decide` 返 `Result`（路由可失败冒泡）** | 把优化层变成可用性风险（D4）；类型层不返 Err 才能保证「路由失败 = 没开路由」。 |
| **语义路由默认 live** | ROI 未知就改生产流量 model，违 PRD「先 shadow」+ 可能质量回退。默认 shadow（D5）。 |
| **embedding 走 kernel（复用 relay）** | kernel 是用户 relay 边界；路由 infra embedding 走 kernel 会让 routing crate 反依赖 kernel（破 kernel-free 边界）。Embedder trait 解耦（D6）。 |

---

## 5. 同步动作

- [`architecture.md`](../architecture.md) L3 段加注脚：「pilot 实装=进程内 embedding 路由（本 ADR 0007）；SR sidecar / ML 分类器作 `Router`/`Embedder` trait 后门留 GA」。
- spec [`p3-l3-intelligent-routing-design`](../superpowers/specs/2026-06-07-p3-l3-intelligent-routing-design.md) §2 决策表 = 本 ADR D1/D4/D5/D6 的展开来源（双向引用）。
- [`p3-plan.md`](../p3-plan.md) §1③ / §4③ 子线状态更新为「设计完成、分批实现中」。

---

## 6. 更新记录

### 2026-06-10 · 条件路由 `when` 谓词编辑器 B+ → C（完整递归编辑）

控制台条件路由规则 CRUD 的 `when` 编辑器从 **B+**（PR #94：扁平编辑器只能表达「单叶 / 非空扁平 all\|any of 叶子 / 顶层 not 包上述」，复杂嵌套树由后端 `when_editable` 闸判只读、仅 TOML 可改）升到 **C**（递归编辑器直编任意 `$and/$or/$not` 嵌套树）。

- **拆掉的闸**：append/update 处的三道 `when_editable` 提交闸（拒非 B+ 形状提交 / 拒改复杂规则的 when）+ GET 响应的 `when_editable` 字段及其判定助手；对应 `CondErr::WhenReadOnly`/`WhenNotEditable` 一并移除。`validate_condition_seed`（op/field 合法性，递归）**保留**。
- **为何安全**：B+ 闸的存在理由是「扁平编辑器无法表达嵌套树 → 禁它碰，防静默压平/销毁」（「永不静默销毁嵌套树」的工程兑现）。换成**忠实递归编辑器**后该风险消失——递归编辑器无损加载/回写任意树。残余风险由五道兜底：① 递归编辑器忠实往返；② 前端递归校验（叶必填、禁空组）；③ 后端 `validate_condition_seed` 校验 op/field；④ 后端往返测试（嵌套树 POST/PUT → toml_edit → parse 同构）；⑤ 前端 typecheck + Playwright 真点验。
- **宽严不对称**：空 `all`/`any`（vacuous 真/假）后端宽容（与 runtime `Condition::eval` 语义一致、与「文件即真相」兼容），前端编辑器禁止（footgun）。
- **不变**：寻址用 index；双语义 PUT（含 when=覆盖谓词 / 不含=仅改 name/target 保全原树字节）保留；toml_edit 全程外科改；零新增传递 crate。

---

## 相关文档

| 文档 | 关系 |
|---|---|
| [`PRD.md`](../PRD.md) | §F8 模块⑧ 语义/降本路由（F8.1–8.4）+ §F1.2 条件路由 |
| [`architecture.md`](../architecture.md) | L3 分层职责（120–126，原案 SR sidecar；本 ADR 偏离）+ L3↔L4 正交 |
| [`p3-l3-intelligent-routing-design`](../superpowers/specs/2026-06-07-p3-l3-intelligent-routing-design.md) | 贯通设计 spec（§2 决策 / §3 架构 / §5 条件 / §6 语义 / §13 本 ADR 占位） |
| [`adr/0006`](0006-guardrail-pii-engine.md) | 「对内私有化 → sidecar 论据不成立 → 进程内」先例（本 ADR 承此判断） |
| [`adr/0003`](0003-retention-stack-clickhouse-s3.md) | 「零新增传递 crate」+ reqwest 手用 + 总超时教训来源 |

---

*ADR 0007 L3 路由引擎形态 v1.0｜2026-06-07｜FFLO·百工 FFLOCore · 智能与合规（Rust 路径）*
