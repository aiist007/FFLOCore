# ADR 0012 — P5.2b 挖掘降本（再校准回灌 / 去重报告 / 语义缓存正确性边界）

> 版本：v0.3（**Accepted**）｜J 于 2026-06-19 拍板 §6 五点｜**2026-06-19 F9.3.3 缓存 spike G1/G2/G3 结果回写 D4**（[结果文档](../superpowers/specs/2026-06-19-p5-2b-semantic-cache-spike-results.md)）｜v0.2 2026-06-09（v0.1 同日）
> **v0.2 架构修订（用户讨论后拍板「外置分析」边界）**：决策③「FFLOCore只做数据底座」收紧为——**重语义分析（embedding / 聚类 / 重算质心 / 建缓存索引 / 近重复）全部外置**（上层 Artes / 外部分析系统消费FFLOCore导出的语料），**FFLOCore只做三件事：① 供料（P5.2a 导出，已实现）② 留存（答案源：CH/S3）③ 执行（热路径应用配置 / 查缓存）**。embedding 本就是外接 API（`OpenAiEmbedder` 调 `/v1/embeddings`，FFLOCore从不本地 embed）。**故 D1/D2 修订**：再校准的**计算**（聚类 / 重算质心）不再落 `fflocore-routing` 内置引擎，而是外部产出重校准 `SemanticPolicySeed` 配置 → FFLOCore**消费**（回灌，config-only D9 本就如此）；去重的**语义/近重复**外置，FFLOCore仅保留对自己 CH 的**机械精确去重**（`GROUP BY 指纹`，与 /metrics 同级）；语义缓存的**索引构建**外置，FFLOCore只做**热路径查 + 返**（缓存答案源自FFLOCore自己留存的响应 = FFLOCore自己的缓存、外部策展）。这比 v0.1 更忠于决策③。详见 §2.0。
> 范围：P5 数据资产化（[`PRD.md`](../PRD.md) 模块⑨ / [`p5-data-asset-prd.md`](../p5-data-asset-prd.md)）的 **P5.2b 挖掘降本**（F9.3）工程依据。建在 [`ADR 0016`](0016-p5-data-asset-read-layer-and-derivative-governance.md) 读取层 + [`ADR 0011`](0011-p5-2a-knowledge-extraction-base.md) 抽取底座之上，**落实 ADR 0016 D8**（语义缓存正确性边界 = 本 ADR + 专属 spike doc）与 **D7 衍生物四不变量**。
> 决策者：J（用户，2026-06-09 拍 P5 三立项决策：①诉求分阶段共建 ②隐私红线=严格租户内+显式 opt-in+脱敏语料+GDPR 级联 ③FFLOCore只做数据底座）。提案：本文。承接 ADR 0001/0003/0007/0016/0011「已在树即低成本 + 零-TZ 边界」方法论。
> 关联：[`0007-routing-engine-in-process.md`](0007-routing-engine-in-process.md)（语义路由 = 再校准回灌目标 + Embedder 复用 + config-only D9 + shadow D5 + 永不 Err D4）、[`0016-p5-data-asset-read-layer-and-derivative-governance.md`](0016-p5-data-asset-read-layer-and-derivative-governance.md)（D7 衍生物治理 + D8 语义缓存 spike 门禁 = 本 ADR 直接上游）、[`0011-p5-2a-knowledge-extraction-base.md`](0011-p5-2a-knowledge-extraction-base.md)（导出 + `MiningOptInPolicy` = 降本语料来源 + opt-in 门控复用）。

---

## 1. 背景（Context）

P5.2a（ADR 0011，已实现）交付了知识抽取**导出底座**：指针式 `ExportPage`（四维 provenance + 源指针 + `source_retention_ttl_days` D-TTL 锚点），per-org `MiningOptInPolicy`（默认 false、与档位解耦）opt-in 门控。P5.2b（p5 PRD §F9.3）要把这份已沉淀语料**用于降本**——让重复 / 近似 / 可降级的请求少花甚至不花上游 token。

p5 PRD §10.1 把降本能力按 **答错风险** 排序，本 ADR 落实这条「安全优先」顺序：

| 子项 | 能力 | 答错风险 | 本 ADR 决策 |
|---|---|---|---|
| **F9.3.1** | 路由离线再校准（**最先**） | **零**（提案 → shadow → 灰度，永不直接 live） | D2：config-only 回灌 + shadow-first，零新存储 |
| **F9.3.2** | 精确 / 近重复去重 | 低（只读报告，不改写） | D3：只读冗余报告 + 压缩建议 |
| **F9.3.3** | 语义近似缓存（**最后、最硬**） | **高**（缓存 LLM 结果受上下文 / 工具 / 时效 / 非确定性影响） | D4：spike 门禁 + 不可谈判护栏（ADR 0016 D8 落实） |
| **F9.3.4** | 净降本可量化 | — | D5：毛 / 净双栏，接 `inference_usage` + `/metrics` |

ADR 0016 **D7** 已定衍生物四不变量（D-TTL / D-CASCADE / D-ISOLATION / D-OPTIN）；**D8** 已把语义缓存正确性边界 + 热路径延迟**显式推迟**到「P5.2b 专属 spike + ADR」。本 ADR 就是那个 ADR；spike doc 同批交付（[`...p5-2b-semantic-cache-spike.md`](../superpowers/specs/2026-06-09-p5-2b-semantic-cache-spike.md)）。

### 1.1 已锁定约束（沿用 P2/P3/P5.1/P5.2a 硬纪律）

- **零-TZ 边界**：只有 `fflocore-kernel` 依赖 `tensorzero*`；再校准 / 去重 / 缓存全落 kernel-free crate。
- **零新增传递 crate**（Cargo.lock 不变）——语义缓存**若**需新存储介质（外部向量库）另评估、另走 ADR（本 ADR 不预先承诺）。
- **严格租户内**（org_id 强制根）+ **显式 opt-in**（复用 P5.2a `MiningOptInPolicy`，D-OPTIN）+ **仅脱敏语料**（留存本就存 guardrail 脱敏态）。
- **路由永不致请求失败**（ADR 0007 D4）；**shadow 优先**（D5）；**策略 config-only**（D9，不入 DB）。

### 1.2 承重事实（已核源码 2026-06-09）

- 路由决策在 `run_inference`（[`ingress.rs`](../../crates/fflocore-gateway/src/ingress.rs) `state.router().decide(&rreq)`，约 :536），**effective model** 贯通计费 / 留存 / 超时 / `KernelRequest`；`router=None → passthrough`。语义缓存 hook 自然落点 = 路由决策**后**、`kernel.infer`**前**（热路径）。
- 语义路由：`SemanticPolicy { categories: [{ name, target_model, tier, centroid }], score_threshold }`；质心 boot 期由 `centroid_of(utterances embed)` 算（[`semantic.rs`](../../crates/fflocore-routing/src/semantic.rs)）。config 播种 `SemanticPolicySeed { categories: [{ ...utterances }], score_threshold }`（[`policy.rs`](../../crates/fflocore-config/src/policy.rs) :189）。
- `Embedder` / `OpenAiEmbedder` / `CachingEmbedder`（content-hash 有界 LRU、归一化 + 余弦 + `classify`）已在 `fflocore-routing`。
- 语料来源：`RecordMeta`（org / team / project / vkey 四维 + token / cost / `route_decision` / tier + 源指针 trace_id+S3 key），内容经 `replay`（S3 full 档脱敏横幅）；批量经 P5.2a `ExtractionExporter`（`build_export_sql` keyset + 机械启发式）。

---

## 2. 决策（Decision）

### D0 · 边界（v0.2 拍板）= **重分析外置，FFLOCore只「供料 + 留存 + 执行」**

决策③「FFLOCore只做数据底座」收紧为可执行边界，把「分析」一分为三：

| 分析类型 | 谁做 | 例 |
|---|---|---|
| **语义/知识分析**（理解内容含义 → 知识库 / 问答 / 检索） | 上层 Artes / 外部 | 把语料提炼成 FAQ |
| **重计算**（embedding / 聚类 / 重算质心 / 建缓存索引 / 近重复） | **外部 / Artes**（消费FFLOCore导出的语料） | 重算路由质心、建缓存索引 |
| **机械聚合**（对FFLOCore自己的库做 SQL 级筛选 / 计数） | **FFLOCore可做**（与 /metrics、计费同性质） | 精确去重 `GROUP BY 指纹`、`route_decision` 分布统计 |
| **实时执行/落地**（应用配置、热路径查缓存） | **必须在FFLOCore**（网关、热路径） | 用便宜模型答、命中缓存直接返 |

**FFLOCore三职责**：① **供料**（P5.2a 导出语料，已实现）② **留存**（答案源 = CH/S3 历史响应）③ **执行**（热路径应用重校准配置 / 查缓存）+ 机械聚合。**embedding 从头到尾外接**（`OpenAiEmbedder` 调外部 `/v1/embeddings`，FFLOCore不本地 embed）。**重计算的"大脑"在外部**，FFLOCore消费其产物（重校准配置 / 缓存索引）。这是下面 D1–D6 的统领边界。

### D1 · 落点 = **复用既有 crate，零新 crate**

| 能力 | 落点 | 形态 |
|---|---|---|
| F9.3.1 再校准 | `fflocore-routing` 新 `recalibrate` 模块 | 纯函数提案器：吃语料样本 +（注入的）`Embedder` → 重算质心 → 产 `SemanticPolicySeed` **提案**（不自动应用）；语料经 `fflocore-retention` 导出 / replay 取 |
| F9.3.2 去重 | `fflocore-retention` 新 `dedup` 模块 | 纯只读分析：content fingerprint 聚合 → 冗余报告 + 压缩建议（无新存储、不改写客户端） |
| F9.3.3 语义缓存 | `fflocore-routing` 新 `semantic_cache` 模块 + gateway ingress hook | hot-path；**存储介质由 spike 定（D4）**；护栏在接缝 |
| 触发 / 出口 | auditor 子 Router admin 端点（仿 P5.2a `export`） | opt-in 门控 + RBAC + **强制审计** |

理由：再校准 / 去重 / 缓存全是网关级职责（p5 PRD F9.3、决策③），落既有 kernel-free crate 边际成本近零；缓存接缝复用 ingress 既有路由决策点。

### D2 · F9.3.1 再校准 = **config-only 回灌 + shadow-first，零新存储**（零答错风险来源）

再校准产物 = **质心 / 阈值 = 路由 config**（ADR 0007 D9 config-only）。离线分析**只产一份重校准的 `SemanticPolicySeed` 提案**（或阈值调整建议），运维 review → **先在 shadow 模式 live**（ADR 0007 D5）→ shadow 既有指标 + 留存语料量化**净**降本 + 质量无显著回退（p5 PRD §8 可测框架：基线 / 阈值 / golden / 统计显著性）→ 达标才灰度 live。

- **零答错风险三重保证**：① 提案**绝不自动 live**（运维显式应用）；② shadow 不影响计费 / 服务（D5）；③ 路由永不 Err（D4，再校准失败 = 回落原 config）。
- **数据前提**（诚实边界）：重算质心需 prompt 内容 → 须 opt-in org **且** full 档留存（内容经 replay 取脱敏文本）；仅 metadata 档的 org 只能做基于 `route_decision` 分布的阈值统计、不能重算质心。
- **衍生物治理（ADR 0016 D-CASCADE）**：质心是**聚合型**衍生物（不暴露个体内容）→ **租户级删** → 失效 / 重算；**trace 级删** → **不强制重算**（de minimis，文档化）。config-only → 无独立存储 → 无独立 TTL（随部署 config 生命周期）。

### D3 · F9.3.2 去重 = **只读冗余报告 + 压缩建议，不自动改写客户端语义**

- **精确重复**：按**归一化内容指纹**（SHA-256，复用既有 sha2）聚合 → 给「同指纹出现 N 次 / 累计 token / 累计成本」，识别完全重复请求。**指纹取法推荐 A（摄入期 `prompt_fingerprint` 列）**——`inference_records` 加一列、摄入期算 SHA 存**哈希非内容** → CH 侧 `GROUP BY` 高效 + 隐私（不需 replay 内容）+ **全档可用**（metadata 档也有指纹）；代价 = 本期**唯一** additive schema 变更（CH `ALTER TABLE ADD COLUMN` + sink 写一列、不破既有行）。replay 取内容（B）作零-schema 备选（贵、仅 full 档）。详见 spec §3.2。
- **高频样板 / 近重复**：保守机械识别（高频 system prompt 片段 / 长公共前缀）→ **压缩建议**；可选用 `Embedder` 余弦做近似聚类（opt-in、离线、显式阈值）。
- **红线**：**不**自动改写客户端 prompt（改写客户端语义有风险）；只产**报告**供上层 / 运维人工优化。
- 产物 = 报告（导出、无新存储）。AC：冗余报告 + 压缩建议；不破客户端语义。

### D4 · F9.3.3 语义缓存正确性边界 = **spike 门禁 + 不可谈判护栏**（承 ADR 0016 D8 并细化为可执行检查项：shadow 优先 / 极保守白名单 / 全局 kill-switch / spike 达标 / D7 四不变量）

> 核心决策。实现细节 / 量化 eval 见同批 spike doc；**本节定护栏 = 不可谈判**。

**五条不可谈判护栏**（任一缺失 = 不得 live）：

1. **shadow 优先**：缓存先只**观测**（命中率 / 相似度分布 / 若命中则会返哪条）——**不返缓存内容**；shadow 量化潜在收益与误命中率后才考虑 live。
2. **极保守类目白名单**：仅**明确安全只读**类目可缓存；**默认空 = 全不缓存**；含工具调用 / 时效敏感 / 个性化上下文的请求**永不**缓存。
3. **全局 kill-switch**：单一开关一关全关（运维 / 事故止损）。
4. **上线前必 spike 达标**（D8）：① 热路径延迟（相似度匹配开销 + 延迟预算）；② 缓存键设计；③ 正确性 eval（基线 / 阈值 / golden / 统计显著性，p5 PRD §8）——三者达标才 live。
5. **D7 四不变量**：缓存条目是**内容承载型**衍生物 → TTL ≤ 源（D-TTL）+ 删源级联失效（D-CASCADE）+ 四维隔离（D-ISOLATION）+ 仅 opt-in（D-OPTIN）。

**缓存键设计原则**：`(org_id 强制 + effective_model + 白名单类目 + 归一化 prompt 的 embedding)`。**org_id 入键 = 跨租户绝不命中**（红线 §6.1）；相似度阈值**远高于**路由阈值（缓存答错代价 ≫ 路由降级代价，spike 量化）。**（embed 输入域已由下「spike 结果回写」G2 定稿为路由 `extract_query`＝末条 user 消息，本行「归一化 prompt 的 embedding」以彼为准。）**

**过期**：TTL ≤ 源 retention（D-TTL，默认 90 天）+ 类目级时效（时效敏感类目不入白名单）。

**延迟红线**：相似度匹配在**热路径** → spike 必量化（线性扫描 vs ANN；进程内 LRU vs 外部向量库）。与 F9.1 读取层**正交**——读取层是 admin / 离线路径、延迟宽松（ADR 0016 D9），缓存在热路径、延迟敏感。

**spike 结果回写（2026-06-19，详见 [`spike 结果文档`](../superpowers/specs/2026-06-19-p5-2b-semantic-cache-spike-results.md)）**：
- **G1 延迟（扫描核实测达标）**：进程内有界 LRU + 线性余弦扫描**核**，per-org 白名单类目现实规模（N≤~2000, dim=1536）p99 ≤ ~2.5ms、命中净省压倒性为正 → **介质 = 进程内线性扫描，零新依赖成立**（备选表「外部向量库」继续否决）。**「达标」限定扫描核**；端到端热路径（分区查找 + LRU 锁竞争 + fast-path）待实现批次压测。单桶 N 须靠 LRU 上界 + per-org/per-category 分桶钉低位（推断数百、待 pilot 验证），超 ~5000 复评。
- **G2 缓存键（定稿）**：两段键——精确分区键 `(org_id, effective_model, 白名单类目)`（org 隔离=结构性零命中重叠）+ 桶内 query embedding 余弦。**embed 输入 = 路由 `extract_query()`（末条 user 消息）**（与路由同源以摊薄 embedding），fingerprint（全量 prompt）作精确 fast-path + 上下文相等守卫、**非** embed 输入。**约束**：embed 输入仅末条 user 消息 → 白名单须限「答案由末条 user 消息单独决定」的类目；team/project 同 org 暂共桶（org 级先行）。
- **G3 正确性（演示性实测，定性发现）**：演示性实测（Qwen3-Embedding-0.6B + 12+18 手工 golden）**表明** **cosine 相似度单闸不足以保证缓存安全**——正/负样本余弦带重叠（数值类近重复如「100 vs 1000 美元」cos 0.99 > 真改写最低 0.89）。∴ 上文护栏②「机械类目/关键词排除」是**主安全闸、不可降级**，cosine 仅作「已机械确认安全类目内」的**二级过滤**；排除分类法**补充 numeric（数值特定）/ polarity（极性否定）** 为高危必排除类。**这是定性方向非生产定论**：**生产相似度阈值仍须 pilot 定稿**（真实 opt-in full 档租户语料 + 生产 embedder）。
- **门禁总判定**：G1/G2 达标，但 **G3 生产阈值未定稿 + shadow 未演练** → 护栏④ 未全达标 → **缓存仍不得 live、不解锁 `semantic_cache` 实现批次**。下一步在 pilot 环境跑 G3 阈值定稿 + shadow，**达标的单个类目**才灰度。

### D5 · 净降本度量（F9.3.4）= **毛 / 净双栏**

**净 token 下降 = 毛省 −（抽取 + embedding + 缓存 / 再校准自身开销）**。报表**毛 / 净双栏** + 挖矿成本占比。接既有 `inference_usage`（计量账本）+ `/metrics`（observability）。新指标族 `fflocore_mining_*`（闭集标签）：再校准 shadow 收益、去重冗余量、缓存命中 / 净省 / 误命中。**绝不**只报毛省（掩盖挖矿成本 = 虚假 ROI）。

**phase-1 实现（2026-06-19，dedup advisory rollup）**：F9.3.4 按「节省成色」分阶段成代码——成色维 `maturity ∈ {advisory, projected, realized}`：**去重 = `advisory`**（FFLOCore只产报告不改写 prompt、节省须客户端自行去重才兑现）、**再校准 = `projected`**（须 shadow 才量化得到收益）、**缓存 = `realized`**（命中即省，但门控未 live）。**三色不可加总为「总降本」**。当前唯一有真实可算数据的是去重 → `DedupReport.rollup`（簇数 / 冗余请求数 `Σ(count−1)` / advisory 可省 token `Σ floor(total_input×(count−1)/count)`）随 `GET /admin/retention/{org}/dedup` 返回；报告 `truncated`（簇被 LIMIT 截）时 rollup 标 `is_lower_bound`（真实可省 ≥ 本值）。去重**净 ≈ 毛**——唯一挖矿成本 = CH SQL 聚合 = 近零 infra（非 token 计量）→「绝不只报毛省」在此 = **诚实声明成本近零、非隐藏**（故无独立 net 列）。**advisory 不进 `/metrics`**：admin 拉取式 per-org 快照进 Prometheus 会陈旧撒谎、且违反「org 绝不当 label」→ **API 响应体为权威**；`/metrics` 维持 outcome 计数器（`fflocore_mining_dedup_total{outcome}`），未来 cache `realized` 才接热路径 counter。**完整三能力毛/净矩阵 = 路线图**，待 shadow（projected）+ cache live（realized）；同类 LLM 网关（LiteLLM/Helicone/Langfuse/CF/Kong）realized 走 counter/请求头/仪表盘、advisory 走报表 API 而非连续时序，本设计与之一致。

### D6 · **opt-in 统一门控**（复用 P5.2a，D-OPTIN）

三能力全经 P5.2a `MiningOptInPolicy` 门控：未 opt-in 的 org **不被**再校准 / 去重 / 缓存（= 只留存不挖掘）。gate 落 gateway 接缝 / 端点（exporter / router / cache 保持中立、不知 opt-in，对齐 P5.2a 范式）。

---

## 3. 备选与权衡（Alternatives Considered）

| 维度 | 备选 | 否决理由 |
|---|---|---|
| 再校准产物存储 | 新建 CH/PG 表存质心 | 质心 / 阈值本质是路由 config（ADR 0007 D9）；回灌 config **零新存储**（D7）；建表 = 制造独立 TTL 漂移风险 |
| 再校准应用 | 离线分析**直接** live 路由 config | 违「零答错风险」：未 shadow 验证即 live = 盲改路由；提案 + shadow + 运维 review 是安全代价 |
| 去重处置 | **自动改写**客户端 prompt | 改写客户端语义有正确性风险（红线）；只给报告 / 建议，处置权留客户端 / 上层 |
| 语义缓存 | 本 ADR **直接定**实现 | ADR 0016 D8：未 spike 不能盲定（答错 / 延迟上热路径）；列 spike 门禁（D4） |
| 缓存存储 | 直接上**外部向量库**（Qdrant / Milvus 等） | 破「零新依赖」+ 新部署面；**留 spike 评估**（若证明进程内不够才上、且另走 ADR） |
| 缓存键 | 不含 org_id | 跨租户命中泄漏（红线 §6.1）；org_id 强制入键 |
| 度量 | 只报**毛省** | 掩盖挖矿成本 = 虚假 ROI；毛 / 净双栏（D5） |

---

## 4. 后果（Consequences）

### 正面
- 降本能力按**安全排序**落地：再校准（零风险）先行立竿见影，缓存（高风险）被 spike 门禁守住。
- 再校准 / 去重**零新存储 / 零新 crate**：复用 routing Embedder / centroid_of + retention 导出 + sha2 + config 回灌。
- 缓存正确性 / 延迟由 spike + shadow + 白名单 + kill-switch 多重守门，绝不盲上热路径。
- 净 / 毛双栏度量杜绝虚假 ROI。

### 负面 / 缓解
- **语义缓存节奏拉长**（spike + 本 ADR + shadow + 灰度）——这是正确性 / 延迟正确取舍，**不可省**（ADR 0016 D8 已承诺）。
- **再校准需运维 review**（非全自动）——零答错风险的必要代价；可在 GA 加「shadow 达标自动灰度」流水线（留后续）。
- **缓存若需外部向量库**则破「零新依赖」——由 spike 决定并另走 ADR 评估（本 ADR 不预先承诺存储介质）。

### 中立
- 再校准 / 去重 / 缓存均 config / 接缝级，不入 DB 控制面（对齐 ADR 0007 D9 / 0016）；GA 的控制面实体（如 shadow 自动晋升）留后续。

---

## 5. 落地清单（P5.2b 开工即按此 → 见 [`superpowers/specs/2026-06-09-p5-2b-mining-cost-reduction-design.md`](../superpowers/specs/2026-06-09-p5-2b-mining-cost-reduction-design.md)）

1. **再校准（先行，零风险）**：`fflocore-routing::recalibrate`（纯提案器：语料样本 + Embedder → `SemanticPolicySeed` 提案）+ admin 触发端点（opt-in + RBAC + 审计）+ shadow 验证口径 + `fflocore_mining_recalibrate_*` 指标。
2. **去重**：`fflocore-retention::dedup`（content fingerprint 聚合 → 冗余报告）+ admin 端点 + `fflocore_mining_dedup_*` 指标。
3. **语义缓存**：先交付 spike doc（**本批同交**）→ 三门禁达标后 `semantic_cache` 模块 + ingress hook + 五护栏（shadow / 白名单 / kill-switch / 延迟 / D7）。
4. **度量**：`fflocore_mining_*` 指标族 + **毛 / 净双栏**报表口径（接 `inference_usage` + `/metrics`）。
5. **治理**：三能力实现须引用 D7 四不变量 + D-OPTIN；缓存条目级联失效（D-CASCADE）用例。

---

## 6. 决策结论（**已拍板 → Accepted**，J 2026-06-19）

J 拍板五点（整体采纳，逐条）：① 落点 = 复用既有 crate 零新 crate（D1）✅；② 再校准 = config-only 回灌 + shadow-first 提案器（D2，不自动 live）✅；③ 去重 = 只读报告不自动改写（D3）✅；④ **去重指纹取法 = A（摄入期 `prompt_fingerprint` 列，本期唯一 additive schema 变更）**（D3）✅；⑤ 语义缓存 = spike 门禁 + 五护栏（D4，spike 达标前不写缓存代码）✅。

**实现顺序（安全优先）**：F9.3.1 再校准（零答错风险）先行 → F9.3.2 去重（决策④ A）→ F9.3.3 缓存（spike 后）。F9.3.1 自身分两刀：**P5.2b.1 纯提案器**（`fflocore-routing::recalibrate`，纯函数 + 单测，本刀）→ P5.2b.2 admin 端点（exporter+replay 取料 + 共享 Embedder + opt-in 门 + 审计 + 指标，下一刀）。

---

## 仍开放（pilot-readiness / GA 候选）

0. **再校准自动晋升流水线**：本期 shadow 达标后**运维手动**灰度 live；「shadow 净降本 + 质量达标 → 自动灰度」流水线留 GA（需控制面 + 自动 eval gate）。
1. **缓存存储介质**：spike 若证明进程内 LRU 延迟 / 容量不够 → 外部向量库（破零新依赖、另走 ADR）；本 ADR 不预判。
2. **去重近重复算法**：精确指纹先行；embedding 近似聚类（opt-in、离线）作可选增强；MinHash / SimHash 等更省算法留后续。
3. **再校准数据前提**：仅 metadata 档的 org 不能重算质心（无内容可 embed）——只做阈值统计；full 档 + opt-in 才完整再校准（诚实边界，pilot-readiness 标注）。
4. **team/project 级降本隔离硬 enforcement**：本期 org 级（D6）；细粒度随 ADR 0016 D4「细粒度身份」留 GA（D-ISOLATION 默认尊重边界、跨部门复用须上层显式授权）。

---

## 相关文档

| 文档 | 关系 |
|---|---|
| [`adr/0016-p5-data-asset-read-layer-and-derivative-governance.md`](0016-p5-data-asset-read-layer-and-derivative-governance.md) | 直接上游：**D8**（语义缓存 spike 门禁 = 本 ADR 落实）+ **D7**（衍生物四不变量，三能力须守）+ D9（读取层不在热路径、与缓存热路径正交） |
| [`adr/0007-routing-engine-in-process.md`](0007-routing-engine-in-process.md) | 再校准回灌目标（`SemanticPolicy` 质心 / 阈值）+ Embedder 复用 + config-only（D9）+ shadow（D5）+ 永不 Err（D4） |
| [`adr/0011-p5-2a-knowledge-extraction-base.md`](0011-p5-2a-knowledge-extraction-base.md) | 降本语料来源（`ExtractionExporter` 导出 + replay）+ `MiningOptInPolicy`（opt-in 门控复用）+ D-TTL 锚点 |
| [`p5-data-asset-prd.md`](../p5-data-asset-prd.md) | F9.3 需求（安全优先排序）+ §8 可测框架 + §10.1 语义缓存最硬 + §6 八红线 |
| [`superpowers/specs/2026-06-09-p5-2b-semantic-cache-spike.md`](../superpowers/specs/2026-06-09-p5-2b-semantic-cache-spike.md) | **D8 强制交付**：语义缓存正确性 / 延迟 / 缓存键 / eval spike（缓存代码上线前门禁） |
| [`superpowers/specs/2026-06-09-p5-2b-mining-cost-reduction-design.md`](../superpowers/specs/2026-06-09-p5-2b-mining-cost-reduction-design.md) | 本 ADR 的逐 task 实现设计 spec（再校准 / 去重先行，缓存 spike 后） |

---

*ADR 0012｜v0.3（**Accepted**，J 拍板 2026-06-19）｜v0.1 2026-06-09｜FFLO·百工 FFLOCore · P5.2b 挖掘降本（再校准回灌 / 去重报告 / 语义缓存正确性边界）*
