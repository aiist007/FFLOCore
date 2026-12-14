# ADR 0019 — 语义缓存 pilot 终判与分层复用降本架构（agent 流量语义缓存证伪 / 四档复用管线 / 留存→缓存语料）

> 版本：v0.1（**Proposed**）｜2026-06-23｜**独立审查修订（2026-06-23）**：① L0 缓存键须含采样参数 / response_format / max_tokens，**不可直接复用 `prompt_fingerprint`**（已核 `fingerprint.rs:16` + 测试 :221）；② arXiv 2601.06007 降级为非 load-bearing，L1 降本改以各 provider 官方 prompt caching 文档为一手依据。
> **状态二分**：① **pilot 终判（D0）= 既成事实**（两轮真机实测 + 业界深研双向印证，非待拍板）；② **分层复用架构（D1–D6）+ 落地清单 = 待 J 拍板**（提案）。
> 承接：[`ADR 0012`](0012-p5-2b-mining-cost-reduction.md) **D4**（语义缓存五护栏 + G3 门禁：FP=0 才解锁 `semantic_cache`）。本 ADR 是 D4 「pilot 跑 G3 阈值定稿」那一步的**结果落地**——结论是 **agent 流量上 G3 在机制上不可达**，并把 D4 单一「语义缓存」决策**扩展**为一条由安全到激进的分层复用管线。
> 关联：[`0012`](0012-p5-2b-mining-cost-reduction.md)（D4 五护栏 / G2 缓存键 = `extract_query` 末条 user 消息 / G3 spike 定性发现「cosine 单闸不足」）、[`0016`](0016-p5-data-asset-read-layer-and-derivative-governance.md)（D7 衍生物四不变量 / D8 spike 门禁）、[`0007`](0007-routing-engine-in-process.md)（Embedder 复用 / config-only D9 / shadow D5 / 永不 Err D4）。
> 决策者：J（用户）。提案：本文。
> 一手依据：pilot 总结报告 `~/Downloads/语义缓存pilot总结报告-2026-06-23.md`、技术结果 `~/Downloads/2026-06-21-p5-2b-cache-pilot-fflo-results.md`、runbook [`docs/runbooks/semantic-cache-pilot.md`](../runbooks/semantic-cache-pilot.md)、深研报告（深研工作流 wf_5a149db8-298，5 角度 / 18 源 / 84 声明 → 25 三票对抗核验 → 17 确认 / 8 否决）。

---

## 1. 背景（Context）

ADR 0012 **D4** 把 `semantic_cache` 上线卡在 **G3 门禁**——须为每个白名单类目找一个相似度阈值 τ，使**误命中 FP=0 且 recall 可接受**；早期 spike（12+18 手工 golden）只给「cosine 单闸不足」的定性方向，**生产阈值须真实租户语料定稿**。本 ADR 落实「pilot 跑 G3 定稿」这一步。

pilot 把内部 dogfood 组织 **FFLO 翻成 full 档留存**，用其真实流量攒代表性语料，在生产同款 embedder（Qwen3-Embedding-0.6B / 1024 维）上跑 G3，**共两轮**（第一轮后清空、用「实际工作内容」重测）。

### 1.1 承重事实 A — pilot 两轮实测（既成，已核源 + 真机取回）

| 指标 | 第一轮（1285 行 / 805 唯一 query） | 第二轮（1757 行 / 534 唯一 query） |
|---|---|---|
| harness 包装（`<system-reminder>` 等）占比 | ~58% | **86%** |
| extract_query 精确重复率 | 37% | **70%** |
| **hazard：同 extract_query、不同答案** | 40 组 / **219 请求（17%）** | 92 组 / **766 请求（44%）** |
| 最大 hazard 组 | ×30 | **×103** |
| **embedding 余弦近邻对跨指纹（FP）率** | 部分实测 100%（含 cos=0.998） | **τ=0.85→0.99 全段 100% FP**（τ=0.99: 3560 对全 FP） |
| 全 prompt 精确重复（fingerprint fast-path 可安全缓存） | 306 请求（24%） | 609 请求（35%） |

**最有力实证**：取最大 hazard 组（同一 extract_query、cosine≈1.0），真机取回多个响应——同一句「写个测试试试…」/「task tools haven't been used…」reminder 对应**完全不同**的响应（① Read 文件 ② Bash curl ③ Bash grep / ① OKR ② 销售 OKR ③ 搜工作区）。即缓存按 extract_query 命中也会返错答案，最大组里 29/30、102/103 个请求会被误命中。

**根因**：FFLO full 档流量 = AI 编码 agent / harness 自身的 LLM 调用，**答案由完整对话上下文决定，不是末条 user 消息**；而缓存的 embed 输入恰恰只是末条 user 消息（`extract_query`），对 agent 流量这末条常是 system-reminder / 工具观察等**与答案无关的样板**——「相似 extract_query」与「相同答案」彻底脱钩。**第二轮清空重测后 hazard 不降反升（17%→44%）证明：这与「攒了什么实际工作」无关，是 agent 中介流量的结构属性。攒更多同类流量改变不了结论。**

### 1.2 承重事实 B — 业界深研印证（深研工作流，可引用一手源）

1. **机制同构**：主流方案 embed 的就是「单条问句 / 末条消息」，以单一余弦阈值为唯一命中闸——与FFLOCore `extract_query`（[`types.rs:199`](../../crates/fflocore-routing/src/types.rs) 取末条 user 消息）结构完全一致。GPTCache 默认 `pre_embedding_func=last_content` 返回 `messages[-1].content`；Redis LangCache「embeds **the question**，normalize→search，从不组装完整对话」。来源：[GPTCache](https://github.com/zilliztech/GPTCache)、[GPTCache processor 文档](https://gptcache.readthedocs.io/en/latest/references/processor.html)、[Redis LangCache 教程](https://redis.io/tutorials/semantic-caching-with-redis-langcache/)。
2. **核心假设对 agent/多轮/编码从机制上失效（论文自承）**：arXiv:[2508.18736](https://arxiv.org/pdf/2508.18736)（Kim et al., 2025）在自身系统 Limitation 自承「similar inputs yield similar outputs … does not hold if the output relies heavily on context, which is the case for multi-turn queries」，并实测「coding and debugging … limit the effectiveness of semantic caching」——正是FFLOCore测的弱项域。GPTCache README 亦自承命中有 FP、未命中有 FN。
3. **从工程踩坑升级为安全漏洞**：NDSS 2026《When Cache Poisoning Meets LLM Systems》（[论文 + 公开 artifact](https://www.ndss-symposium.org/ndss-paper/when-cache-poisoning-meets-llm-systems-semantic-cache-poisoning-and-its-countermeasures/)）实证攻击者构造**仅语义相似（非完全相同）**的 query 即可让别的用户取回投毒响应：GPTCache 88% / AWS 82% / Azure 89% / Alibaba 87% 成功率。**FFLOCore是多租户网关，跨用户共享语义缓存即攻击面**——把「100% 跨指纹 FP」从降本失败上升为跨租户安全风险。
4. **agent 长上下文的正确降本杠杆 = 前缀/KV 精确缓存**：**一手依据 = 各 provider 官方 prompt caching 文档**（Anthropic / OpenAI / Google 均提供前缀精确缓存，缓存命中的 input token 大幅折价；**具体折扣口径以官方文档为准、不凭记忆**）——前缀缓存降本是**厂商有据的能力**，不依赖单篇论文。补充佐证（**单篇预印本、本环境未独立核实，下列具体数字不作 load-bearing**）：arXiv:[2601.06007](https://arxiv.org/abs/2601.06007)《Don't Break the Cache》报多轮 web-search agent 上 prompt caching 降本 41–80% / TTFT 改善 13–31%，并指 `system-prompt-only` 块缓存是唯一稳赢策略、naive 全上下文缓存因动态工具调用反而可能增延（GPT-4o +8.8% TTFT）。这与FFLOCore「只有精确去重才安全」同属精确-缓存家族。
5. **「留存→缓存语料」有成型离线理论**：arXiv:[2508.07675](https://arxiv.org/abs/2508.07675) 形式化从历史日志 `(cache_state, query, observed_cost)` 三元组用 **CUCB-SC + Reverse-Greedy** 离线选缓存条目，suboptimality 以 **O(√(m/n))** 随样本量收敛——更多（**正确语料域**的）历史流量可证明地得到更好的预热缓存。并给出比「追求单一 τ 使 FP=0」更聪明的判据 **mismatch-cost 决策**：仅当「重算成本 > embedding 距离 mismatch 成本」才复用（对 agent 流量 mismatch 成本极高 → 判几乎从不复用，与 pilot 一致）。
6. **阈值须 per-category**：arXiv:[2510.26835](https://arxiv.org/pdf/2510.26835)（IBM/Red Hat）单一全局阈值在稠密 embedding 空间产 FP、稀疏空间漏改写 → thresholds/TTL/quota 须按类目而非单一全局值（数字为「theoretical projections」非实测，见 §7 边界）。

### 1.3 承重事实 C — 代码现状（已核 2026-06-23，worktree 源）

- **`semantic_cache` 生产代码 = 零**（`grep -rln semantic_cache crates/` 空）→ ADR 0012 D4 护栏守住，全程未写缓存代码。
- 精确指纹已存在：`prompt_fingerprint`（[`fingerprint.rs:32`](../../crates/fflocore-retention/src/fingerprint.rs)，whitespace fold / 含 instructions / order-sensitive / 排除 model+sampling）；去重报告 `DedupReport`（[`dedup.rs`](../../crates/fflocore-retention/src/dedup.rs)）。
- **诚实纠错**：[`dedup.rs`](../../crates/fflocore-retention/src/dedup.rs) 的 `BoilerplateHint`（:144）**当前是 v1 stub，`boilerplate` 字段恒空**（源码注释 :14「本期 boilerplate 恒空（不假装做了）」+ 测试 :376 断言 `is_empty()`）。**故下文「流量域分类器（agent vs to-C）」须新建，不能直接复用现成 boilerplate 检测**——这是把承重事实写实而非沿用乐观叙事。
- 再校准提案器已存在：`propose_recalibration`（[`recalibrate.rs:177`](../../crates/fflocore-routing/src/recalibrate.rs)，纯函数 / offline / config-only）。
- 语义原语已存在：`cosine`（[`semantic.rs:90`](../../crates/fflocore-routing/src/semantic.rs)）/ `centroid_of`（:101）/ `classify`（:122）；留存读取 [`reader.rs`](../../crates/fflocore-retention/src/reader.rs)。
- embedding 始终外接（`OpenAiEmbedder` 调 `/v1/embeddings`，ADR 0012 D0），pilot 用 Qwen3-0.6B sidecar :18080（生产同款）。

---

## 2. 决策（Decision）

### D0 · 终判（既成事实）= **语义缓存对 agent 中介流量不可行，`semantic_cache` 维持不解锁**

ADR 0012 D4 护栏④（G3）对 FFLO/agent 语料**定性不达标**（pilot 两轮 + 业界深研双向印证：FP 在 τ=0.85→0.99 全段 100%，且是机制属性、非数据量问题、非阈值调参可救）。**结论**：`semantic_cache` 实现批次维持**不解锁、不得 live**（与 ADR 0012 D4 + spike 一致并加强）。**关键洞察**：只要流量经 AI agent 中介，落到网关的就是「上下文重、末条非答案决定性」的流量；**语义缓存这条线对 agent 流量应 park，等出现真实 to-C 单轮问答场景再启**。

### D1 · 把「降本复用」从单一语义缓存拆成**四档复用管线 + 双池隔离**

将 ADR 0012 D4 的单点「语义缓存」扩展为一条**由安全到激进、严格按流量域分池**的复用决策管线（业界与 pilot 双向印证：精确去重与语义相似是 GPTCache 自己框定的两种独立策略，应分开对待）：

```
请求 ─▶ 流量域分流（新建分类器：agent/多轮/工具 → 硬否决 L2）
        ├─ L0 全 prompt 精确指纹 fast-path   ← agent 唯一安全档（FP=0，命中 24–35%）
        ├─ L1 provider prefix/KV 缓存编排    ← agent 长上下文主杠杆（provider 有据的前缀缓存降本）
        ├─ L2 语义缓存（仅 to-C 单轮独立池） ← 条件触发，per-category 阈值 + 命中后二次校验，永不与 agent 混池
        └─ 离线 CUCB-SC 缓存预热             ← 从 full 档留存学习，只喂正确语料域
```

所有语义复用走 **mismatch-cost 决策**（承重事实 B5）而非追求单一 τ 使 FP=0（pilot 证不可达）。

### D2 · L0 = **全 prompt 精确指纹 fast-path（agent 唯一安全档，最先上线）**

把 `prompt_fingerprint`（[`fingerprint.rs:32`](../../crates/fflocore-retention/src/fingerprint.rs)）从「去重报告」升级为**请求期 fast-path**：ingress 热路径算指纹 → Redis `O(1)` 查 → 命中直接返缓存响应、miss 透传后按 TTL 写回。**这不是语义缓存**（GPTCache Exact Match vs Similar Search 两种独立策略），是 agent 流量唯一安全复用（pilot 实测命中 24–35%、FP=0）。开关默认关、opt-in per-org（仿 `FFLOCORE_ROUTING_POLICIES` gate）；`org_id` 强制入键（跨租户绝不命中）。落点 = ADR 0012 §1.2 已锚定的 ingress 路由决策点（`run_inference` 路由决策后、`kernel.infer` 前）。

> ⚠️ **缓存键不可直接复用 `prompt_fingerprint`（独立审查发现，已核 [`fingerprint.rs:16`](../../crates/fflocore-retention/src/fingerprint.rs) 注释 + 测试 :221）**：`prompt_fingerprint` 为「去重报告」**刻意排除采样参数 / response_format / stream**（测试 `fingerprint_excludes_sampling_and_stream`：同内容 temperature 0.1 vs 0.9 → **同指纹**）。但**返响应的缓存**必须区分这些——否则 ① `temperature>0` 调用方本期望随机新样本，命中缓存会**反复返同一条**（静默扼杀输出多样性，如「生成 N 个变体」循环）；② `max_tokens` / `response_format`（JSON mode vs text）不同 → 缓存响应可能截断不同 / 格式错误。**故 L0 缓存键须 = `hash(org_id, effective_model, prompt_fingerprint, 采样参数, response_format, max_tokens)`**（在指纹外补回指纹刻意排除的判别维度），**或**把 L0 收窄到确定性请求（`temperature==0`）。pilot「FP=0」**仅在采样一致 / temperature=0 时成立**（dogfood agent 流量恰多为定采样，故 pilot 内未暴露此边界）——作通用 fast-path **必须先修缓存键，不能直接拿 `prompt_fingerprint` 当键**。

### D3 · L1 = **provider prefix/KV 精确缓存编排（agent 长上下文主杠杆）**

对 agent 长上下文接入各 provider **原生前缀缓存**（Anthropic `cache_control` breakpoints / OpenAI 自动前缀 / Bedrock `cachePoint`），FFLOCore只做缓存控制头/块的**正确注入与能力探测**（build vs reuse = reuse provider 能力）。**`system-prompt-only` 块为默认**（承重事实 B4 唯一稳赢），避免 naive 全上下文缓存触发动态工具调用导致无谓缓存写 + TTFT 退化。多租户边界：`system-prompt` 块可跨租户共享降本，含租户数据的上下文必须按 org 隔离。这是比语义缓存**更适合 agent 流量**的降本杠杆，正面对照 D0。

### D4 · L2 = **语义缓存仅限 to-C 单轮独立池（条件触发，门禁严苛）**

**仅在 Phase 0 确认FFLOCore真实 to-C 单轮问答流量占比可观后**才建；与 agent 流量**绝不混池**：
- **流量域硬否决**：agent/多轮/工具流量一律不进 L2（须**新建**流量域分类器，承重事实 C：现有 `dedup.rs` boilerplate 是恒空 stub，不可直接用）。
- **embed 输入** = `extract_query`（ADR 0012 G2 定稿），但仅对已判定单轮稳定问答的流量。
- **存储** = 进程内线性余弦扫描（pilot G1 实测 dim=1024、N≤2000 时 p99≤2.5ms），规模超 2000/池再评估 Redis VSS / Qdrant（另走 ADR）。
- **阈值** = per-category 从观测分数精确导出（`g3_eval.py`，不写死网格）；**机械类目排除（numeric/polarity 高危类）= 主安全闸**（ADR 0012 G3 定性发现「cosine 单闸不足」不可降级）。
- **命中后二次校验** = 属性守卫 + 可选轻量 LLM-judge（落地成本 / FP 下降数据待 Phase 0 补证，见 §8）。
- **决策规则** = mismatch-cost（承重事实 B5）。
- **灰度** = shadow（只记不返）→ canary → 全量，每档 FP=0 门禁不达标不晋级；承 ADR 0012 D4 五护栏（shadow / 白名单 / kill-switch / 延迟 / D7 四不变量）全部继续生效。

### D5 · 留存→缓存语料 = **离线 CUCB-SC 预热（喂对语料域）**

把 full 档留存系统性变成缓存语料与预热条目（承重事实 B5，O(√(m/n)) 收敛）：ClickHouse 抽 `(cache_state, query, observed_cost)` 三元组 → 按流量域 + per-category 聚类高频 query → 对 **to-C 池**用 CUCB-SC（成本 UCB 悲观估计 + 到达概率经验均值）+ Reverse-Greedy 选缓存条目 → 生成/取回 canonical 答案 → `g3_eval.py` 做 FP=0 门禁 → 灰度入 L2。复用 `propose_recalibration`（[`recalibrate.rs:177`](../../crates/fflocore-routing/src/recalibrate.rs)）纯函数提案器范式（offline / config-only / 保守 / 样本不足不臆造）。**关键前提：只喂正确语料域——agent 流量本身排除（D0），喂错会学出有害缓存条目。** 这直接回答「留存数据怎样变成可用缓存语料」：**agent 留存喂 L0/L1，to-C 留存喂 L2，离线学习让更多正确语料 = 更好缓存。**

### D6 · 多租户安全 = **语义缓存绝不跨用户共享 + 缓存键强制 org_id 前缀**

承重事实 B3（NDSS 投毒）写进硬约束：L2 语义缓存**绝不跨用户共享**（per-org 隔离 = 投毒防护，不只是隐私）；L1 prefix 缓存仅 `system-prompt` 块可跨租户、含租户数据上下文按 org 隔离；L0/L2 所有缓存 key 强制 `org_id` 前缀（结构性零命中重叠，承 ADR 0012 红线 §6.1）。

---

## 3. 备选与权衡（Alternatives Considered）

| 维度 | 备选 | 否决理由 |
|---|---|---|
| agent 流量降本 | 继续给 agent 流量调 τ / 攒更多语料跑 G3 | pilot 两轮证 FP=100% 是机制属性非数据量；第二轮更多语料反更差；业界论文点名 coding/debugging 为弱项域 |
| agent 上下文依赖 | 上「上下文感知 cache key」（GPTCache `all_content` / ContextCache self-attention） | 只换 embed 输入、不消除高余弦近邻 FP；ContextCache（arXiv:2506.22791）是 demonstration 论文未经生产验证；agent mismatch 成本极高，mismatch-cost 规则判几乎从不复用 |
| 阈值策略 | 单一全局 τ（如 LangChain `distance_threshold` / LangCache 默认） | 承重事实 B6：稠密空间产 FP、稀疏空间漏改写 → per-category 不可降级为全局 |
| 向量存储 | 直接上外部向量库（Qdrant/Milvus） | pilot G1 证进程内线性扫描达标；过早引入向量库破「零新依赖」（ADR 0012）；超 2000/池再评估、另走 ADR |
| 缓存框架 | 引入 GPTCache / LangChain Python 栈 | 破零-TZ / kernel-free / 私有化边界；借鉴其「双模式分离」思想，Rust 自建 |
| L2 上线时机 | 不做流量画像直接为 to-C 建池 | to-C 占比未知（§8 open question）；占比过低则 L2 对当前流量无收益、不应开工 |
| 缓存键 | 不含 org_id / 跨用户共享语义缓存 | NDSS 投毒（B3）：跨租户命中 = 泄漏 + 投毒攻击面 |

---

## 4. 后果（Consequences）

### 正面
- 把一个**反复证伪**的方向（agent 语义缓存）正式 park，止损；并给出**真能落地降本**的替代（L0 精确去重 pilot 实测命中 24–35% + L1 provider 前缀缓存，后者降本幅度以官方文档 / 真机实测为准，见 §1.2 B4）。
- ADR 0012 D4 护栏 + spike + pilot 的投入**没有白费**——它正确地拦住了一个会返错答案 + 跨租户投毒的特性上线。
- 「留存数据」价值被重新定位：agent 留存喂 L0/L1，to-C 留存喂 L2，离线学习有理论保证（D5）。
- 多租户安全从隐私升级到投毒防护（D6）。

### 负面 / 缓解
- **L2 语义缓存仍是远期、条件触发**（须真实 to-C 流量）——这是正确性 / 安全的必要取舍，不可省。
- **流量域分类器须新建**（现有 boilerplate 是 stub）——承重事实 C 已写实，避免下个 session 误以为可复用。
- **prefix 缓存各 provider API 形态/计价/TTL 差异大且更新快**——须以官方文档为准、不靠记忆；`system-prompt-only` 默认 + 实测后再放开更激进块放置。

### 中立
- L0/L1/L2 均接缝 / 配置级，对齐 ADR 0007 D9 / 0012 / 0016；GA 控制面实体（shadow 自动晋升等）留后续。

---

## 5. 落地清单（分阶段执行计划）

| Phase | 目标 | 触发 | 复用 / 新建 |
|---|---|---|---|
| **0 · 补证与流量画像** | 闭合 open questions；用真实占比给 D0/D4 定量背书 | 立即 | **✅ 流量画像脚本已新建并跑**（[`scripts/p5-2b-phase0-profile/`](../../scripts/p5-2b-phase0-profile/)：流量域分类器 + 画像统计，FFLO 2438 行实测见 [FINDINGS](../../scripts/p5-2b-phase0-profile/FINDINGS-2026-06-24.md)，**真实 to-C=0 → D4 park 确认**）；⏳ 待补：Portkey/Helicone/Canonical AI/LiteLLM/Vercel 的 primary-source（embed 什么/默认阈值/命中后二次校验）；把 NDSS 投毒威胁写进 runbook |
| **1 · L0 精确指纹 fast-path（MVP）** | 把 FP=0、命中 24–35% 的精确去重升级为请求期 fast-path，立即对 agent 降本 | 立即（不依赖 Phase 0） | **✅ 已实现**（[`exact_cache.rs`](../../crates/fflocore-gateway/src/exact_cache.rs)）：L0 缓存键 = `xc:{org}:{无损哈希}`，哈希 = SHA-256(org + route_model〔含 `#proto` 线变体〕 + anthropic_beta + **整个 IrRequest 的无损 serde 序列化**)。**故意不复用 `prompt_fingerprint`**（它为去重报告折叠空白 + 缺判别维度，对精确缓存是 FP 源——codex 复审 P1 抓出，已改无损整 IR 哈希）；线路/beta 入键（codex P2）；ingress **凭证解析之后**（codex P1：BYOK 403/secrets 503 fail-closed 先于命中）、触内核前 Redis 查（命中按当前请求 gctx `restore` PII 后早返）+ miss 后写 surrogate 态响应；`org_id` 双入键隔离（D6）；env `FFLOCORE_EXACT_CACHE`（opt-in org + TTL，默认关，须配 Redis fail-fast）；3 指标（hits/misses/stores）；内省端点 `GET /admin/cache/exact`；单测 12 + 触库 e2e（**含「同 prompt 异 temperature 不串」+ 无损空白敏感 + 跨 org miss**）。**缓存范围（J 2026-06-24 拍「放宽 temp 闸」）= 所有非流式请求**——键含全采样参数 → 异温度/采样绝不串键、FP 恒=0；取舍：相同 `temperature>0` 请求命中同一条返同一样本（opt-in org 接受，换更高命中率），要新样本应改输入或走流式 |
| **2 · L1 prefix/KV 缓存编排** | 拿 provider 前缀缓存的显著降本（口径以官方文档 + 真机实测为准） | Phase 1 后 | reuse 各 provider 原生前缀缓存 API；新建 `fflocore-providers` 缓存控制注入（`system-prompt-only` 默认 + per-provider 能力探测）+ 降本/TTFT 实测对照 + 多租户隔离边界 |
| **3 · L2 语义缓存（to-C 单轮池）** | 仅 Phase 0 确认 to-C 可观后为独立池建语义缓存 | **条件触发** | **新建**流量域分类器 + 独立池 + per-category 阈值（`g3_eval.py`）+ 命中后二次校验 + mismatch-cost 决策 + shadow/canary 灰度 + 内省 `GET /admin/cache/semantic` |
| **4 · 离线缓存预热与平台化** | 让更多正确语料可证明地得到更好缓存 | Phase 3 后 | reuse `recalibrate.rs` + reader + `g3_eval.py`；新建 CUCB-SC 选择器 + ClickHouse 离线管道 + per-category 阈值/TTL/quota 热加载 + 扩展 runbook |

**Phase 1/2 不依赖 L2**——agent 流量的真实降本（L0+L1）可立即开工，与「语义缓存 park」并行不悖。

---

## 6. 决策结论

**既成事实（D0，无需拍板）**：语义缓存对 agent 中介流量证伪，`semantic_cache` 维持不解锁。ADR 0012 D4 护栏守住（零缓存代码）。

**J 已拍板**：
1. ~~是否采纳「四档复用管线 + 双池隔离」架构（D1）？~~ **采纳**（经「先跑 Phase 0」隐性采纳 + Phase 1 落地）。
2. ~~是否立即开工 **Phase 1（L0 精确指纹 fast-path）**（D2）？~~ **拍「开工」（2026-06-24），✅ 已实现**（见 §5 Phase 1）。开工前必修项（缓存键含采样参数 / format / max_tokens、不裸用 `prompt_fingerprint`）已落地。**缓存范围 J 拍「放宽 temp 闸」= 所有非流式请求**（键含采样 → 异温度不串、FP 恒=0；取舍：相同 temp>0 请求命中返同一样本，opt-in org 接受换更高命中率）——非 D2 ⚠️ 的「收窄到 temperature==0」选项，而取「键含采样」选项 + 接受多样性取舍。
3. 是否把 **L1 provider prefix/KV 缓存**列为 agent 长上下文主降本杠杆（D3）？（Phase 2，未开工）
4. ~~L2 语义缓存是否**只对未来 to-C 流量条件触发**、当前 park（D4）？~~ **park 确认**（Phase 0 实测 FFLO 真实 to-C=0）。

---

## 仍开放（pilot-readiness / 待补证）

1. **竞品命中后二次校验证据**：Portkey/Helicone/Canonical AI/LiteLLM/Vercel AI SDK 各自 embed 什么、默认阈值、是否有生产部署的 LLM-judge/属性过滤二次校验并公开 FP 下降数据——本轮深研未取得 primary-source（仅 Portkey 分类阈值间接佐证）。Phase 0 补。
2. **FFLOCore真实 to-C 单轮问答占比**：决定 L2 是否值得为 to-C 建池——pilot 只测了 dogfood agent 流量，缺 to-C 画像。
   **✅ 部分闭合（FFLO 实测 2026-06-24，[`scripts/p5-2b-phase0-profile/FINDINGS-2026-06-24.md`](../../scripts/p5-2b-phase0-profile/FINDINGS-2026-06-24.md)）**：
   2438 行 full 档全跑 → agent/多轮/工具 **96.8%**，to-C 单轮候选 2.3%（57 条**经逐条手工核证仍是 agent 上下文碎片**，
   非人类 to-C）→ **本环境真实 to-C = 0**，L2 当前零可服务流量、**park 确认（D4 成立）**。顺带独立复现 pilot：
   boilerplate 92.5%、L0 精确重复 29.4%（D2 命中上界）、hazard 74.9%（含 tool 动作口径，同向更强）。
   其它 org opt-in full 档后须 per-org 重跑（dev 仅 FFLO 有 full 数据）。
3. **多租户 prefix 缓存隔离语义**：`system-prompt` 块跨租户共享降本 vs 含租户数据上下文必须隔离的精确边界（Don't-Break-the-Cache 给了 system-prompt-only 策略但未覆盖多租户隔离）。
4. **L2 存储介质上界**：进程内线性扫描超 ~2000/池后是否换 Redis VSS / Qdrant（破零新依赖、另走 ADR）。

---

## 7. 诚实边界（caveats，引用前必读）

- **部分关键源为 arXiv 预印本**：ContextCache(2506.22791) 是 demonstration 论文（机制成立、无生产验证）；类目级阈值论文(2510.26835) 的 15%/3% FP 与 9–17% 降本数字明确标注「theoretical projections」，**非可复现 benchmark，不得当实测值引用**。**Don't-Break-the-Cache(2601.06007)：ID 为 2026-01（非未来日期，但正处本环境知识截止边界），来源仅深研工作流、本环境未独立核实其存在与 41–80% / 13–31% 具体数字 → 不作 load-bearing；L1 降本改以各 provider 官方 prompt caching 文档为一手依据（§1.2 B4）**。NDSS 投毒(2026) 有公开 artifact（`github.com/dequeueing/SemanticCache_Poisoning`），可信度较高。
- **L0「FP=0」有前提（独立审查发现）**：pilot 的 FP=0 是 prompt **内容**精确相同的度量、**未覆盖采样参数差异**（`prompt_fingerprint` 刻意排除采样/`response_format`/`stream`，已核 `fingerprint.rs:16` + 测试 :221）。作通用 fast-path 须把采样参数 / `response_format` / `max_tokens` 纳入缓存键（见 D2 ⚠️），否则 `temperature>0` 场景会反复返同一条、扼杀多样性。**这是 Phase 1 开工前必修项，不是 nice-to-have。**
- **厂商默认阈值有争议**：深研三票对抗核验**枪毙了 8 条声明**（含「LangCache 默认 0.65 且唯一闸=cosine 无 LLM-judge」「GPTCache 默认 0.8 双层 SBERT」「SCALM 0.90 阈值」），本 ADR **未采纳这些具体数字**，只保留被证实的「行业阈值落 0.80–0.99 带」区间。引用单厂商默认值前须再核官方文档。
- **「embed 什么」结论针对各方案默认配置**：开发者可自行传完整对话，但这改变「喂什么」、不消除「高余弦近邻→FP」根因。
- **Redis 口径自相矛盾**：技术文档说语义缓存适合单轮 FAQ，营销博客却向 agent/chatbot 推销——以技术文档为准。
- **L0 命中率 24–35% 来自 pilot FFLO 单组织**：其它租户的精确重复率可能不同，Phase 1 需 per-org 实测。

---

## 相关文档

| 文档 | 关系 |
|---|---|
| [`adr/0012-p5-2b-mining-cost-reduction.md`](0012-p5-2b-mining-cost-reduction.md) | 直接上游：D4 五护栏 + G2 缓存键（`extract_query`）+ G3 spike 定性发现「cosine 单闸不足」；本 ADR = D4「pilot 跑 G3」的结果落地 |
| [`adr/0016-...derivative-governance.md`](0016-p5-data-asset-read-layer-and-derivative-governance.md) | D7 衍生物四不变量（L0/L2 缓存条目须守）+ D8 spike 门禁 |
| [`adr/0007-routing-engine-in-process.md`](0007-routing-engine-in-process.md) | Embedder 复用 + config-only D9 + shadow D5 + 永不 Err D4 |
| [`runbooks/semantic-cache-pilot.md`](../runbooks/semantic-cache-pilot.md) | G3 阈值定稿 / shadow 执行步骤（pilot 复用），Phase 0/3/4 扩展目标 |
| `~/Downloads/语义缓存pilot总结报告-2026-06-23.md` | pilot 两轮终判一手报告（承重事实 A 源）|
| 深研工作流 wf_5a149db8-298 | 业界深研（承重事实 B 源，5 角度 / 18 源 / 17 确认 / 8 否决）|

---

*ADR 0019｜v0.1（**Proposed**，2026-06-23）｜FFLO·百工 FFLOCore · 语义缓存 pilot 终判（agent 流量证伪）+ 四档复用降本架构*
