# Runbook：语义缓存 pilot —— G3 阈值定稿 + shadow 演练（P5.2b F9.3.3 → 实现批次门控）

> 适用：**有真实 opt-in full 档租户语料的环境**。embedder 不是门槛——生产路由/缓存 embedder 就是
> `docker-compose.embedder.yml` 的 Qwen3-0.6B sidecar，dev 起容器即生产同款（§1）。**唯一真前置 = 代表性语料**：
> dev 对 dogfood org 翻 full 档 + 攒够真实流量即可在本机跑完整 §3（步0）；合成集只够方法论演示。
> 关联：ADR [`0012 D4`](../adr/0012-p5-2b-mining-cost-reduction.md)（五护栏）、[`0016 D8`](../adr/0016-p5-data-asset-read-layer-and-derivative-governance.md)（spike 门禁强制）、
> spike [设计](../superpowers/specs/2026-06-09-p5-2b-semantic-cache-spike.md) + [结果](../superpowers/specs/2026-06-19-p5-2b-semantic-cache-spike-results.md)。
> harness：[`scripts/p5-2b-cache-pilot/`](../../scripts/p5-2b-cache-pilot/)（`g3_eval.py` / `g3_golden.json` / `g1_bench.rs`）。
> 姊妹篇：[`routing-drift.md`](routing-drift.md)（语义**路由**漂移与再校准）——本文是语义**缓存**的 live 前门控。

## 0. 一句话 + 硬门控

语义缓存 spike 的 G1（热路径延迟）/ G2（缓存键）已**达标定稿**，但 **G3 生产相似度阈值未定稿、shadow 未演练**
→ ADR 0012 D4 **护栏④（spike 三门禁达标）未满足** → **缓存不得 live、不得动手写 `fflocore-routing::semantic_cache`
生产代码**。本 runbook 是把护栏④补齐的执行步骤：在 pilot 环境跑 **G3 阈值定稿**（§3）+ **shadow 演练**（§5），
**达标的单个白名单类目**才解锁实现批次并灰度 live。

> **绝不跨过这道门**：spike 已实测印证「embedding 余弦单闸不足以保证缓存安全」（§2）。在 G3 阈值 + shadow
> 双双达标前写缓存代码 = 违护栏④，会把答错的缓存命中放进生产。

## 1. 阈值是「语料工件」——缺的只是代表性语料，不是 embedder（2026-06-19 实测纠正）

> 早稿把 embedder 也列为「pilot 才有」的 dev 缺口——**实测纠正**：`docker-compose.embedder.yml` 的
> Qwen3-Embedding-0.6B sidecar **就是生产路由/缓存 embedder**（`.env.prod.example` 配
> `FFLOCORE_ROUTING_EMBEDDER_ENDPOINT=http://embedder:8080` + `MODEL=Qwen3-Embedding-0.6B`，
> `crates/fflocore-routing/src/semantic.rs::OpenAiEmbedder` 打它的 `/v1/embeddings`）。dev 起这个 sidecar
> 即生产同款，针对它定的 τ 就是生产有效（除非生产改用 OpenAI-1536 等他款，那才须重跑）。harness 已对它
> **dress-rehearsal 跑通、bit-for-bit 复现 spike 决定性发现**（正样本 [0.8854,0.9785]/负样本 max 0.9896/
> 无 τ 同时 FP=0 且 recall>0，数据见 [spike 结果文档 §3.3](../superpowers/specs/2026-06-19-p5-2b-semantic-cache-spike-results.md)）。

| 需要 | 现状 |
|---|---|
| 生产同款 embedder | ✅ **已在手**：Qwen3-0.6B sidecar 即生产路由/缓存 embedder（起容器即可，§3 步2） |
| 真实 opt-in **full 档**租户语料 | ⏳ **唯一真缺口**：须真实租户 opt-in full 档（dev 可对 dogfood org 翻 full 档 + 真实流量积累，§3 步0），合成集仅方法论演示 |
| 每候选类目独立 FP/FN 曲线 + 统计显著性 | ⏳ 绑语料量：每候选类目 ≥~50–100 对样本 τ 才可信，达不到的类目不上 |

∴ 阈值是 **语料工件**（非 embedder 工件）。spike §4 已定「阈值为起评值，实测数据回写后定稿」——本 runbook
执行那次定稿。**dev 只要某 org opt-in full 档 + 攒够真实流量，就能在本机跑完整 §3**（embedder 同款、export→replay
管线已验，见 §3 步0）。

## 2. 钉死的设计（照搬，别重新设计）

spike 已把设计钉死（结果文档 §2/§3）。pilot 执行时**直接照搬**：

- **两段缓存键**：① 精确分区键 `(org_id 强制, effective_model, 白名单类目)` 决定扫哪个桶（org 隔离=结构性零命中
  重叠，**非概率**）；② 桶内 query embedding 余弦 ≥ 高阈值（本 runbook 要定的就是这个阈值）。
- **embed 输入 = 路由 `extract_query()`（末条 user 消息）**，与路由同源 → 热路径复用路由那次向量、不二次 embed
  （G1 摊薄前提）。**fingerprint（全量 prompt）作精确 fast-path + 上下文相等守卫，不作 embed 输入**。
- **安全闸两层，主闸不可降级**：
  - **主闸 = 机械类目/关键词排除**（不依赖相似度）：数值 / 时效 / 个性化 / 极性否定 / 工具类等「小变动翻转答案」
    的请求**先排除在缓存外**。spike 实测补充 **numeric（数值）/ polarity（极性）** 为高危必排除类。
  - **二级闸 = cosine 高阈值**：仅在**主闸已机械确认安全的子空间内**（如单轮稳定知识问答）近似匹配挑命中。
- **白名单默认空**（护栏②）= 无桶 = 全不缓存；每类目独立定阈值、独立验净省 > 0 才上。
- **embed 输入仅含末条 user 消息** → 白名单须限「答案由末条 user 消息单独决定」的类目；带 answer-affecting
  的 system/历史/tool 上下文的请求须靠 fingerprint 作上下文相等守卫，或直接排除。

## 3. G3 阈值定稿（pilot 执行）

**目标**：为每个候选白名单类目，找一个相似度阈值 τ 使 **FP=0（零误命中）且 recall 可接受**——并确认它只在
**主闸机械排除后的安全子空间**内取值。

0. **opt-in full 档攒语料**（前置；dev 对 dogfood org 即可做）：缓存语料须是真实 opt-in **full 档**流量、非合成集。
   对某 dogfood org 配 per-org 留存档位 = full + PII guardrail（**F11 闸**：切 full 必先启脱敏，否则 S3 裸存 PII）：
   ```toml
   # config/retention-tiers.dev.toml  →  env FFLOCORE_RETENTION_TIERS
   [[retention_tier]]
   org_id = "<dogfood-org>"
   tier   = "full"
   # config/guardrail-policies.dev.toml  →  env FFLOCORE_GUARDRAIL_POLICIES（满足 F11）
   [[guardrail_policy]]
   org_id   = "<dogfood-org>"
   pii_mode = "redact"
   ```
   重启**完整栈**（`. .env` 含 DATABASE_URL → vkey 鉴权 → org 归因生效）注入这两 env；`GET /admin/retention-config`
   应见该 org `tier=full`+`pii_active=true`。之后该 org 真实流量正文以 full 档落 S3（脱敏 `[REDACTED:CAT]`、
   `redacted_at_capture=1`、`req_s3_key` 非空）。**攒够再做 1–5**：每候选类目 ≥~50–100 对；历史 metadata 行不可回溯升级。
   （已配 tiers 文件的栈可热切：`PUT /admin/retention/{org}/tier {"tier":"full"}`，operator 档。）
1. **备语料**（严格租户内、脱敏）：用 P5.2a 导出取该 org 真实 full 档请求 → replay 脱敏 → 按候选白名单类目分组。
   每条取 `extract_query()` 形态（末条 user 消息），与缓存 embed 输入同域。
   ```bash
   AUTH="authorization: Bearer $FFLOCORE_ADMIN_TOKEN_CONTENT_READ"   # break-glass 内容读
   curl -s -H "$AUTH" "http://127.0.0.1:8080/admin/retention/<org>/export?tier=full&limit=500"   # 指针式元数据
   # 逐条经 replay 取脱敏正文：GET /admin/retention/<org>/<trace>/replay
   ```
   - 构造正样本对（真语义改写，应命中、同答案）+ 负样本对（高表面重叠但答案不同，必不命中），**同语言内**配对
     （跨语言不应命中 = 隐式语言键）。golden 集格式照 [`g3_golden.json`](../../scripts/p5-2b-cache-pilot/g3_golden.json)
     （`positives`/`negatives`，负样本带 `kind` 标陷阱类别）。
2. **配生产 embedder**：起生产同款 Qwen3-0.6B sidecar（= 生产路由/缓存 embedder），暴露 OpenAI 兼容 `/v1/embeddings`：
   ```bash
   docker run -d --name fflocore-embedder -p 18080:8080 -e HF_ENDPOINT=https://hf-mirror.com \
     -v fflocore_embed_models:/models fflocore-embedder:0.1.0 \
     -hf Qwen/Qwen3-Embedding-0.6B-GGUF:Q8_0 --embeddings --pooling last --host 0.0.0.0 --port 8080
   # 首跑联网拉 ~600MB GGUF（CN 走 hf-mirror）；curl :18080/health 返 200 即就绪（~分钟级）
   # 之后 §3 步3 用：EMBED_URL=http://127.0.0.1:18080 EMBED_MODEL=Qwen3-Embedding-0.6B
   ```
3. **跑 eval**（每候选类目一份 golden 集，分别跑）：
   ```bash
   EMBED_URL=http://<embedder-host>:<port> EMBED_MODEL=<生产模型名> \
     python3 scripts/p5-2b-cache-pilot/g3_eval.py <该类目 golden 集>.json
   ```
   输出：正/负样本余弦分布、负样本按陷阱类别 max 余弦、**τ 扫描表（FP%/FN%/recall%）**、最小 FP=0 阈值、
   最危险误命中（余弦最高的负样本）。
4. **判读 + 定稿**：
   - 找「FP=0 且 recall>0 的最小 τ」。**若该类目在机械排除后仍无 τ 能同时 FP=0 且 recall>0**（正负样本余弦带
     重叠，如 spike 演示集所示）→ **该类目不入白名单**（cosine 二级闸在此子空间仍失效）。
   - 阈值取保守端（宁可 recall 低、FP 必须 0）。记录每类目的 τ、FP/FN/recall、样本量、置信区间。
   - **统计显著性**：样本太少（单类目 golden 对数过小）则 τ 不可信 → 补语料或暂不上该类目。
5. **G1 按生产 embedder 重测延迟**（维度变则延迟变）：
   ```bash
   rustc -O scripts/p5-2b-cache-pilot/g1_bench.rs -o /tmp/g1 && /tmp/g1
   ```
   确认在该 embedder 维度 + 预期单桶 N（白名单类目 per-org 分桶，推断数百量级）下 p99 仍在 miss 路径预算内
   （spike 基线：dim=1536 / N≤2000 → p99 ≤ ~2.5ms）；**单桶 N 超 ~5000 须复评**（接近 miss 路径预算）。

> **诚实门控**：G3 定稿的是「该类目在该生产 embedder 下的安全阈值」，不是「cosine 通用安全」。换 embedder 必重跑。

## 4. 净降本口径（验证净 > 0，按类目）

spike 结果 §4 定稿公式：**净 token 省 = 毛省 −（增量 embed 成本 + 缓存查询开销）**，报表**毛/净双栏**。

- **embedding 摊薄前提**：仅对**已走语义兜底路径（已 embed）**的请求挂缓存 → 增量 embed = 0 → 净省 ≈ 毛省。
  走**条件路由命中**（不 embed）或无语义档的请求若要缓存，须把二次 embed 计入净额、按类目验证净 > 0。
  **定稿建议**：缓存初期只覆盖「走语义兜底路径」的请求。
- **每候选白名单类目独立算净省，净 ≤ 0 的类目不上**。
- 成色 = `realized`（命中即省），与去重 `advisory` / 再校准 `projected` **三色不可加总**（F9.3.4 度量口径，
  ADR 0012 D5）。缓存上线批次补 `MINING_CACHE_*` 指标（命中率/净省/误命中），shadow 期即可发射。

## 5. Shadow 演练（live 前最后一关，G3 阈值定稿之后）

护栏① shadow 优先。**前提**：已机械类目排除 + 已定 G3 阈值 + opt-in 租户**真实流量**。

1. **只观测不返缓存**：缓存查询照跑（记命中 / 相似度分布 / 若命中会返哪条历史响应），但**热路径仍调上游** →
   把缓存命中与上游**真实答案**对比 → 量化**真实误命中率**（「若当时返缓存会不会答错」），而非 golden 集近似。
2. **观测指标**（shadow 期发射）：命中率、命中时余弦分布、对比上游的疑似误命中率、各白名单类目分桶净省估算。
3. **晋升门**：某类目 shadow 量化「误命中率 < 阈值 + 净省 > 0」→ 运维**显式**灰度该类目 live（**绝不自动**）。
   未达标的类目留在 shadow 或下白名单。

> ⚠️ 与 routing-drift 同纪律：**回落不报错 ≠ 决策正确**。缓存答错是静默的质量事故，shadow 是唯一能在 live 前
> 用真实流量抓住它的关。

## 6. 晋升 = 解锁实现批次（达标后才动代码）

G3 阈值定稿（§3）+ shadow 达标（§5）→ 护栏④满足 → **此时才**解锁 `fflocore-routing::semantic_cache` 实现批次：

- 照搬 spike 钉死的设计（§2 + 结果文档 §2），**别重新设计**。
- 红线（实现批次全程守）：零-TZ（缓存落 `fflocore-routing`，kernel-free）/ 零新增传递 crate（进程内线性扫描，
  不引外部向量库，Cargo.lock 不变）/ org_id 强制入缓存键 / 机械类目排除是主安全闸 / 缓存存哈希+向量非明文内容 /
  不引 LLM judge 上热路径 / 避让 `crates/fflocore-genmedia/`。
- **逐类目灰度**，全局 kill-switch（护栏③），默认白名单空（护栏②）。

## 7. 检查清单（pilot 执行前逐项确认）

- [ ] 有真实 opt-in **full 档**租户语料（P5.2a 导出 + replay 脱敏，严格租户内）
- [ ] 生产同款 embedder 起栈、`/v1/embeddings` 可达
- [ ] 每候选白名单类目独立 golden 集（正/负样本，负样本覆盖五类对抗陷阱）
- [ ] `g3_eval.py` 出每类目 FP/FN 曲线 → 定稿 τ（FP=0）或该类目不上
- [ ] `g1_bench.rs` 按生产 embedder 维度重测，单桶 N 预算内
- [ ] 每类目净省 > 0（毛/净双栏，embedding 摊薄前提核对）
- [ ] shadow 演练：真实流量、对比上游、真实误命中率 < 阈值
- [ ] 全部达标的类目才灰度 live；**未达标前绝不写 `semantic_cache` 生产代码**
