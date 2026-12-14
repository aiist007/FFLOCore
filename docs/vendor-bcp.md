# 供应商风险管理 + 轻量业务连续性计划（FFLO·百工 FFLOCore）

> 版本：v1.0｜2026-06-07｜状态：Draft（控制自检框架，**非**第三方审计取证）
> 对应控制：SOC2 **CC9**（风险缓解 —— 供应商风险 + 业务中断）。落实 [`soc2-control-mapping.md`](soc2-control-mapping.md) §3 **G6**。
> 定位：FFLOCore 的关键外部依赖是**上游 LLM provider**。本文给出供应商清单 + 风险分级 + 技术兜底（网关 failover / 多 provider 路由）+ provider 不可用时的轻量切换 SOP。对内私有化场景**可轻量化**（无需正式 SLA 谈判流程，重在切换可执行）。
>
> ⚠️ **不含 A1.2 备份/灾备（PG/CH/S3 备份恢复）** —— 那部分（gap **G7**）依赖 GA 平台化拓扑（k8s/HA），见 backlog E 与 [`deployment.md`](deployment.md)，本文不覆盖。

## 0. 数据驻留前提（重要）

FFLOCore 的**留存与审计**数据落**企业自有** ClickHouse/S3，不出私有边界（见 [`soc2-control-mapping.md`](soc2-control-mapping.md) §2.5 C1）。但**推理请求本身**会把提示内容发往上游 provider —— 这部分**数据驻留由 provider 决定**，是供应商风险的核心维度。Guardrail/PII 脱敏（[`soc2-control-mapping.md`](soc2-control-mapping.md) §2.7）在出栈前对内容做脱敏，降低（非消除）外发敏感数据风险。**租户对数据驻留敏感时，应通过路由策略限定到合规 provider**（见 §3）。

## 1. 供应商清单 + 风险分级

供应商 = `fflocore-providers` 矩阵覆盖的上游（44 家族，[`lib.rs`](../crates/fflocore-providers/src/lib.rs) `MATRIX`）+ discovery 运行期发现的端点（[`fflocore-discovery`](../crates/fflocore-discovery/src/lib.rs)）。按三维分级：

- **关键度**：`主用`（生产默认路由命中）/ `备用`（failover 目标）/ `实验`（仅测试或单租户）。
- **可替代性**：`高`（OpenAI 兼容协议，可热切同协议同类模型）/ `中`（需适配协议或能力）/ `低`（独有能力，难替代）。
- **数据驻留**：`境内`（国产 provider）/ `境外`（海外 provider）/ `自托管`（企业私有部署的开源模型端点）。

> ⚠️ 下表按 provider 族归类示意分级；**具体关键度由各企业按实际默认路由与合规要求填定**（私有化部署人各异）。可替代性按「是否 OpenAI 兼容协议 + 是否有同类替代」估。

| 分组 | 代表 provider 族 | 典型关键度 | 可替代性 | 数据驻留 | 备注 |
|---|---|---|---|---|---|
| 海外前沿 | OpenAI、Anthropic、Google (Gemini)、xAI、Mistral | 主用/备用 | 高（多为兼容协议/有同档替代） | 境外 | 数据出境，合规敏感租户慎用 |
| 国产前沿 | DeepSeek、通义千问 Qwen、智谱 GLM、月之暗面 Kimi、豆包 Doubao、文心 ERNIE、MiniMax | 主用/备用 | 高 | 境内 | 数据驻留国内，合规友好 |
| 聚合/中转层 | OpenRouter、Together、Fireworks、Groq、Novita、Baseten | 备用/实验 | 高（聚合层本身即多后端） | 境外（多） | 聚合层自身即一种 failover，但引入中转方风险 |
| 自托管/私有 | discovery 探测到的 OpenAI 兼容自建端点 | 视部署 | 中 | 自托管 | 数据不出企业边界，可替代性取决于模型 |

**台账维护**：建议各企业基于本表落一份**实际供应商台账**（含联系/计费/合同/默认路由命中），随接入新 provider 更新；本仓库只维护机制层清单（矩阵 + discovery）。

## 2. 技术兜底（已落地，failover 的底座）

供应商风险的第一道缓解是**网关本身的多 provider 能力**，已是技术现实而非纸面计划：

- **多 provider 路由（L3）**：[`fflocore-routing`](../crates/fflocore-routing/src/lib.rs)（`ConditionalRouter` 条件路由 + `CompositeRouter` 语义降本，shadow/live 模式，永不 Err、全回落兜底；见 [`adr/0007`](adr/0007-routing-engine-in-process.md)）。可按条件/语义把流量导向不同 provider，是切换的执行抓手。**默认关**，配了才激活。
- **provider 矩阵（44 家族）**：[`lib.rs`](../crates/fflocore-providers/src/lib.rs) `MATRIX` —— 大量 provider 走 OpenAI 兼容协议，**同协议可热切**（改路由目标/租户默认 model 即可），无需改代码。
- **自动发现（discovery）**：[`fflocore-discovery`](../crates/fflocore-discovery/src/lib.rs)（离线种子优先 + 最小成本探测兜底，fail-open）—— 新 provider 接入成本低，扩大可替代池。
- **可观测信号**：`fflocore_routing_fallback_total` / `fflocore_requests_total{outcome="kernel_error"}` 是 provider 故障的早期指标（见 [`runbooks/incident-response.md`](runbooks/incident-response.md) §3.1）。

## 3. provider 不可用切换 SOP（轻量 BCP）

provider 大面积故障按事件处理（[`runbooks/incident-response.md`](runbooks/incident-response.md) 定级，通常 Sev2）。切换步骤：

1. **检测**：`fflocore_routing_fallback_total` / 单 provider `kernel_error` 比例飙升，或上游状态页公告。
2. **评估**：确认是 provider 侧故障（非本网关），定位受影响 provider 族与租户。
3. **切换**：
   - 已配 L3 路由：调整路由策略/条件，把命中流量导向**备用同类 provider**（优先同数据驻留区，合规敏感租户**不得**切到境外）。
   - 未配 L3 路由：临时改受影响租户的默认 model 指向备用 provider（同协议优先）。
4. **通知**：经群机器人（[`notify`](../crates/fflocore-metering/src/notify.rs)）周知受影响租户/管理员，说明降级与预计恢复。
5. **恢复**：上游恢复后盯 `fflocore_routing_fallback_total` 回落、错误率回基线，再撤回临时路由。
6. **记录**：切换与恢复进事件复盘时间线（供应商事件累积频次反哺 §1 关键度重估）。

> **降级取舍**：切到能力更弱/更贵的备用 provider 是可接受的临时降级；合规边界（数据驻留）**不可为可用性让步** —— 宁可拒绝服务也不把敏感租户数据切到不合规区。

## 4. 供应商准入（接入新 provider 前）

接入新上游 provider 前做轻量评估并记入台账：

| 检查项 | 关注 |
|---|---|
| 协议兼容性 | 是否 OpenAI 兼容（决定可替代性与接入成本） |
| 数据驻留 | 境内/境外/自托管；是否满足目标租户合规要求 |
| 数据使用条款 | 是否用提示数据训练；保留期；是否可关闭 |
| 凭证管理 | key 入 Vault/KMS，按租户注入，**0 明文落库**（[`soc2-control-mapping.md`](soc2-control-mapping.md) §2.1） |
| 可用性历史 | 状态页 / 历史故障，估关键度 |

## 5. 维护

- 接入/下线 provider、调整默认路由时更新 §1 台账与关键度。
- 与 [`soc2-control-mapping.md`](soc2-control-mapping.md) §3 G6 口径保持一致；A1.2 备份/灾备（G7）由 backlog E 单独成文。
- 供应商事件累积后，定期（建议半年）重估关键度与可替代性。

---

*供应商风险管理 + 轻量 BCP v1.0｜2026-06-07｜FFLO·百工 FFLOCore · 合规自检（SOC2 G6 / CC9）*
