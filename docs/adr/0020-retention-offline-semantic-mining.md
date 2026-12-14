# ADR 0020 · 留存语料离线语义挖掘管线（Clio 式摘要→聚类）——提案

- 状态：**Proposed**（提案，待 J 拍板；本 ADR 不解锁任何生产代码改动）
- 日期：2026-08-02
- 承接：ADR 0011（P5.2a 抽取底座）· ADR 0012（挖掘降本 D0 边界 + 五护栏）·
  ADR 0016（D7 衍生物治理）· ADR 0019（语义缓存终判 + 四档架构）
- 输入：研究启动书 `docs/retention-semantic-value-research-charter.md`（#435）·
  可行性矩阵 `docs/retention-semantic-value-feasibility-2026-08-02.md` ·
  Phase 0 重跑实测 `scripts/p5-2b-phase0-profile/FINDINGS-2026-08-02.md`

## 1. 背景（为什么是聚类、为什么是现在）

六周留存 42,609 行已超出人工消化能力，而本轮研究的两个实证恰好合流：

1. **反面**：语义缓存对 agent 流量三度证伪（hazard 稳态 58.1%），真实 to-C ≈ 0
   ——「留存→缓存」这条最直觉的价值路死了（ADR 0019 D0/D4，本轮再确认）。
2. **正面**：业界对 agent/trace 语料的标准解法不是缓存，是**摘要先行的聚类洞察**
   （LangSmith Insights 两段式、Anthropic Clio/OpenClio facet 摘要→层级聚类，
   均手工核验；成本锚 $1–2/1k 线程）。它 embed 的是 LLM 摘要而非末条消息，
   **不触发 D0 陷阱**；它不代答，**无返错成本**。

且聚类产物在本仓有三个现成消费方：运营洞察（本轮拆桶核证就是手工版）、
路由再校准（提案器 recalibrate.rs:177 + 取料端点 admin/routing.rs:257 **全链已并 main**，
但端点现 embed `extract_query` 末条消息——对 agent 语料正是 boilerplate 陷阱，
摘要簇是其语料升级路径）、L1 前缀缓存收益评估（L1 已上线 #263 `37dce86`，
簇级画像量化其实际覆盖与调优空间）。

## 2. 决策（提案内容）

### D1 形态：离线批处理 harness，FFLOCore生产代码零改动

管线落 `scripts/`（与 p5-2b-phase0-profile 并列），纯离线只读：
取料走 P5.2a 导出（`ExtractionExporter::export`，extract.rs:109）+ replay 拉脱敏正文
（reader.rs:262-285）。不建常驻服务、不建向量索引服务、不进热路径。
这与 ADR 0012 D0「重分析外置」一致——外置到 scripts 层，而非塞进网关。

### D2 管线：摘要先行，绝不 embed 原始消息

```
per-trace 便宜 LLM 摘要（任务描述 ≤50 字 + facet：任务类/工具用量/结局）
  → embed 摘要（外接 sidecar，同 pilot；cap≤2KB 防 OOM）
  → HDBSCAN（min_cluster_size≈10）→ 层级聚簇
  → 便宜 LLM 打簇标签（每簇采样 ≤50 条摘要）
  → 产物：簇标签+计数+token/成本画像（聚合型）；簇代表摘要样本（内容承载型）
```

红线：**embed 输入永远是摘要，不是 extract_query / 原文**——D0 三度证伪的就是后者。
摘要模型用国产便宜池（成本对照锚 $1–2/1k 线程）。

### D3 治理接线（不可谈判，全部沿用既有闸）

- **opt-in 门**：跑批前置校验 `MiningOptInPolicy`（extract.rs:41-73，默认 false）——
  未 opt-in 的 org 只留存不挖掘，harness 直接拒跑。
- **D7 四不变量**（ADR 0016）：摘要/embedding/簇代表样本 = 内容承载型衍生物 →
  带 provenance（org_id+trace_id）、TTL ≤ 源 90 天、删源级联失效、org 隔离；
  簇标签+计数 = 聚合型，豁免部分不变量但仍 org 内。
- **呈现层只给聚合**（Clio 范式）：报告默认只含簇标签/计数/成本画像；
  下钻单条须走既有内容读授权（Owner 直读 / break-glass），harness 不另开旁路。
- **跨租户零共享**：per-org 独立跑、独立产物（NDSS 2026 / ADR 0019 D6 同源）。

### D4 产物消费优先级

1. **运营洞察报告**（即时价值）：burn 大户簇、失败模式簇、压测/自动化流量自动识别
   （把 08-02 拆桶的手工判据固化成簇特征：单日尖峰/单 vkey 集中/高浓度）。
2. **路由再校准语料升级**（联动）：现有取料端点（admin/routing.rs:257）embed 的是
   `extract_query`——agent 语料下即 boilerplate 陷阱；簇代表摘要可替换/补充其样本源
   （`ProposedCategory` 形态，recalibrate.rs:80-91）。仅当 L3 路由在生产启用后才有
   消费方，排期与矩阵候选 5 绑定。
3. **L1 收益评估**（观测面）：L1 已上线（#263）；簇级 input_tokens/boilerplate 画像
   → 按 workload 评估 L1 实际覆盖与调优空间。

### D5 流量构成门（复用，不新建）

聚类的 to-C 面（意图挖掘服务终端用户产品）与 L2/FAQ 同门冻结：
真实 to-C 占比以 **Phase 0 画像 + 拆桶核证**为准（面值占比不可采信——08-02 教训），
门槛维持 ADR 0019 D4 的「可观 to-C」判据。本 ADR 的「做」只覆盖 agent 面。

## 3. 不做什么（边界）

- 不做在线语义检索/向量索引服务（矩阵候选 2，缓；若将来做，本管线的摘要+embedding
  是其中间产物，届时另起 ADR）。
- 不碰 `semantic_cache`（ADR 0012 护栏④原样有效，L2 维持 park）。
- 不做跨租户任何形态的语义聚合（含「全平台热点话题」类产品想象）。
- 不在FFLOCore内做 LLM 摘要调用的常驻编排——批处理由 harness 自带（可走FFLOCore网关发请求，
  但那是普通计费流量，不是新代码路径）。

## 4. 后果

- 正：留存数据首次产生缓存之外的语义价值出口；拆桶核证从手工变管线；
  路由再校准/L1 两条线获得现成语料源；零生产代码风险。
- 负：批处理有真实 LLM 成本（按 29k 稳态行、每线程一次摘要，粗估低于 $60/全量一次，
  增量跑更低 `(未核，首跑后回填实数)`）；衍生物生命周期管理（TTL/级联）增加运营面。
- 若 J 否决：矩阵回写「park」，留存线维持纯留存+精确去重现状，无其他改动。

## 5. 核验块

```bash
P=$(git rev-parse --show-toplevel); git -C $P fetch origin main -q
# 地基：提案器/导出/opt-in 门/读层四件套仍在（能力声明的 file:line 锚）
git -C $P grep -n "pub fn propose_recalibration" origin/main -- crates/fflocore-routing/src/recalibrate.rs
git -C $P grep -n "impl ExtractionExporter" origin/main -- crates/fflocore-retention/src/extract.rs || \
  git -C $P grep -n "ExtractionExporter" origin/main -- crates/fflocore-retention/src/extract.rs | head -2
git -C $P grep -n "MiningOptInPolicy" origin/main -- crates/fflocore-retention/src/extract.rs | head -2
# 红线仍守：semantic_cache 零生产代码
git -C $P grep -l "semantic_cache" origin/main -- 'crates/**' || echo "L2 仍 park"
# 本提案状态：若已开工应有 scripts/ 下新目录（空=仍是提案）
ls $P/scripts/ | grep -i "mining\|clio\|cluster" || echo "提案未开工，与 Proposed 状态一致"
```
