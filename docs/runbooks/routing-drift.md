# Runbook：语义路由漂移监控与再校准（F8.4）

> 适用：开启了 L3 语义降本路由（配了 `FFLOCORE_ROUTING_POLICIES` 且含 `[semantic]` 档）的部署。
> 关联：PRD F8.4、ADR 0007（路由引擎进程内）、`docs/routing-efficiency-benchmark-v2.md`。
> 边界：本 runbook 的「再校准」是**人工流程**。离线再校准**提案器**（历史语料 → 代表性 utterances + 阈值提案）
> 已落 = P5.2b F9.3.1（PR #220/#221，`GET /admin/retention/{org}/recalibrate`，**提案-only / config-only**，
> 不自动改 live，见 `docs/p5-data-asset-prd.md` §7）——本文第 4 步可取它的提案审阅，但批准/应用/shadow 仍人工。

## 1. 为什么会漂移

语义降本路由按「query 嵌入 → 类别质心余弦 → 超阈值改写到便宜模型」决策。两类输入会让它**悄悄失准**：

- **嵌入模型变更**：换 embedder（或其版本 / 量化）后向量空间变了，但质心 / 阈值仍是旧空间标定的 →
  余弦分布整体平移 → 改写决策系统性偏移。这是 codebase-analysis 点名的头号漂移源。
- **流量分布漂移**：业务 query 主题随时间迁移，旧质心不再代表当前「简单 / 复杂」边界。

唯一防线此前是 **shadow 观测纪律**（先 shadow 跑、看 ROI 再切 live）。本 runbook 把它接上**指标告警**，
让漂移可监控、可按流程再校准。

## 2. 漂移信号（指标与告警）

全部用既有 `fflocore_routing_*` 指标（`/metrics` 主端口，`names.rs` 同源），告警规则在
`deploy/helm/fflocore/templates/prometheusrule.yaml` 的 `fflocore-routing-drift` 组（默认随
`monitoring.prometheusRule.enabled` 开关）：

| 告警 | 表达式核心 | 含义 / 动作 |
|---|---|---|
| `FFLOCoreRoutingConfidenceDrift` | `fflocore_routing_confidence` p50 < `routingConfidenceFloor`(0.55) | 分类置信中位数偏低 → 质心 / 阈值与当前嵌入空间脱节，按 §3 重校准 |
| `FFLOCoreRoutingEmbedErrors` | `fflocore_routing_fallback_total{reason="embed_error"}` 持续 >0 | embedder 端点不可用 / 超时 → 语义路由整体回落，降本未生效；**先修 embedder** |
| `FFLOCoreRoutingShadowRerouteHigh` | `decisions{outcome="shadow"}` 占比 > `routingShadowRerouteCeil`(0.9) | shadow 建议改写率异常高 → 策略过激 / 漂移，切 live 前复核 |

无 Prometheus 时直接抓 `/metrics` 手工看：

- `fflocore_routing_decisions_total{kind,outcome}`：outcome ∈ `routed|unchanged|shadow`。
- `fflocore_routing_reroute_total{from_tier,to_tier}`：降档分布。
- `fflocore_routing_embed_seconds`：嵌入延迟直方图（sidecar 健康）。
- `fflocore_routing_confidence`：分类置信直方图（漂移核心信号）。

## 3. 诊断 → 再校准流程（人工）

1. **先排除 embedder 故障**：看 `FFLOCoreRoutingEmbedErrors` / `fflocore_routing_embed_seconds`。embedder
   挂了先修它（`FFLOCORE_ROUTING_EMBEDDER_ENDPOINT`）——置信漂移告警常是它的次生。
2. **切回 shadow**：把该 org 路由 mode 从 live 改 shadow（`PUT /admin/routing/{org}` 或改
   `FFLOCORE_ROUTING_POLICIES`），停止用可疑策略真改写流量。
3. **取证据**：从留存 `route_decision`（`shadow:<req>→<would>`）+ `fflocore_routing_*` 看：改写率、降档
   分布、改写后是否质量回退（人工抽检 / 业务反馈）。
4. **重标定质心 / 阈值**：用近期真实 query 重标 `[semantic]` 的类别质心与相似度阈值（当前为人工：取一批
   代表性 query、按目标分类算质心、调 threshold 使改写率回到合理带）。换 embedder 后**必须**重标。
5. **shadow 验证**：新参数先 shadow 跑一段，确认净降本 + 质量无显著回退，再切 live。
6. **记录基线**：阈值 / 质心变更 + 依据存档——漂移是渐变，需历史基线才能识别下一次。

> ⚠️ 切忌「告警一响就直接调 live 参数」：语义路由改写直接影响出参质量，必须 shadow 先行。D4 回落哲学保证
> 路由子系统永不 Err，但**错误的改写会降质量**——回落不报错不代表决策正确。

## 4. 升级路径（再校准提案器 = P5.2b F9.3.1，已落）

把第 4 步人工再校准的**重算部分**自动化（历史语料离线重算 → 产出代表性 utterances + 阈值曲线**提案**）已落 =
**P5.2b 挖掘降本** F9.3.1（PR #220/#221，`GET /admin/retention/{org}/recalibrate`）。它**提案-only / config-only /
保守阈值 / 样本不足不臆造空 utterances**，**不自动改 live**。故本 runbook 第 4 步现在收敛为「**取提案器输出审阅**
→ 批准写入 `[semantic]` config → shadow 验证 → 切 live」——重算自动化、但批准/应用/shadow 仍人工把关（与 D4
shadow 优先一致）。
