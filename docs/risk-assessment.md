# 周期化风险评估制度（FFLO·百工 FFLOCore）

> 版本：v1.0｜2026-06-07｜状态：Draft（控制自检框架，**非**第三方审计取证）
> 对应控制：SOC2 **CC2**（沟通与信息）/ **CC3**（风险评估 —— 识别 / 分析 / 应对，含舞弊考量）。落实 [`soc2-control-mapping.md`](soc2-control-mapping.md) §3 **G2**。
> 定位：项目已有**一次性** risk-review（外部审计核实 + 内部 F1–F7 缺口登记，部分已修，PR #29 等），但缺**周期化**评估流程。本制度把它制度化为**可重复执行**的风险评估 + 登记台账 + 沟通流程，**复用既有 risk-review 的 F# 格式**，不另造体系。私有化场景**可轻量化**（季度可缩为半年、台账可与变更/事件复盘合并维护）。

## 0. 目标与范围

- **目标**：定期、可重复地识别 → 分析 → 应对 FFLOCore 的安全/合规/可用性风险，使风险处置可追溯、复用既有证据。
- **范围**：技术（代码 / 依赖 / 配置）、流程（变更 / 访问 / 事件响应）、供应商（上游 provider）、数据与隐私（留存 / PII / 数据驻留）。
- **不含**：上层员工面应用（工肆 FFLOWork / 百艺 Artes）风险归上层；上游 provider 自身风险见 [`vendor-bcp.md`](vendor-bcp.md)。

## 1. 评估节奏（何时评估）

| 触发类型 | 频率 / 条件 | 说明 |
|---|---|---|
| **周期化** | **每季度**（私有化可放宽至**半年**） | 定期全量复扫，不依赖外部事件 |
| **事件驱动** | 重大变更 / 新供应商接入 / 安全事件关闭后 | 复用既有接缝：变更见 [`change-management.md`](change-management.md)、供应商准入见 [`vendor-bcp.md`](vendor-bcp.md) §4、事件复盘改进项见 [`runbooks/incident-response.md`](runbooks/incident-response.md) §5 |
| **外部输入** | 收到外部审计 / 渗透测试 / 依赖 CVE 告警 | 立即登记入台账并定级 |

## 2. 评估输入（从哪取信号）

复用已有信号源，无需新建采集：

- **外部审计 / 渗透报告**：逐条回代码核实（F1–F7 即此产物，见 [`pilot-readiness.md`](pilot-readiness.md) §4 交叉引用）。
- **codex 第二 AI 审查者**：各 PR 的 `review --base main` 历史（独立交叉验证，等价持续控制评估，[`change-management.md`](change-management.md) §3）。
- **依赖与许可**：CI `cargo-deny`（许可红线 + 来源 + advisory），新增 CVE 即风险项。
- **可观测信号**：`/metrics`（鉴权失败 / 预算阻断 / 限流 / `fflocore_sink_failures_total` / 依赖就绪）+ 事件复盘 —— 异常趋势反哺风险识别（指标单一真源 [`names.rs`](../crates/fflocore-observability/src/names.rs)）。
- **事件复盘**：每次事件的 5 Whys 与改进项（[`runbooks/incident-response.md`](runbooks/incident-response.md) §5）直接转化为风险项与处置。

## 3. 风险分析与定级

沿用既有 risk-review 严重度（与审计/codex 口径一致）：

| 严重度 | 含义 | 处置时限（建议） |
|---|---|---|
| **P1 / Critical** | 可直接导致数据/凭证泄漏、跨租户越权、审计破坏、全局不可用 | 立即修复或临时缓解后修复 |
| **P2 / High** | 显著安全/合规弱点，有现实利用路径但有边界 | 当迭代修复 |
| **P3 / Med-Low** | 轻微弱点 / 设计取舍 / 加固项 | 排期修复或文档化接受 |

> **舞弊与滥用考量（CC3.3）**：评估须涵盖恶意内部人（持 admin token 滥用 → 由 append-only 审计兜问责）、凭证撞库/泄漏（→ `fflocore_auth_failures_total` 监控 + 轮换）、计费规避（→ 四层预算 402 + 限流 429）等场景，而非仅外部攻击。

## 4. 风险处置（四选一）

| 处置 | 适用 | 留痕 |
|---|---|---|
| **修复（remediate）** | P1/P2 及可低成本消除的 P3 | PR + codex 复核 + 回归测试（如 F1–F5，PR #29） |
| **接受（accept）** | 文档化的设计取舍 | 显式记录理由（如预算/限流 **fail-open**、admin **单 token**、CI 不跑测试靠本地 —— 均已公开文档化，非隐藏） |
| **转移（transfer）** | 依赖外部能力的风险 | 供应商合同/条款、数据驻留约束（[`vendor-bcp.md`](vendor-bcp.md)） |
| **规避（avoid）** | 不接受的风险路径 | 移除功能 / 拒绝接入（如不合规 provider 不纳入敏感租户路由） |

> 原则：**接受的风险必须显式文档化**（理由 + owner + 复评周期），不得静默放任。这与行为准则「诚实留痕」一致（[`security-governance.md`](security-governance.md) §4）。

## 5. 风险登记台账（模板）

每次评估维护一份台账（复用 F# 编号格式，与 audit-remediation / pilot-readiness §4 同构，可点开核对位置）。**模板如下，每轮评估追加/更新行**：

```markdown
## 风险评估台账 — <YYYY-Q_> / <YYYY-H_>（评估人：__｜日期：__）

| 编号 | 风险 | 位置（文件:行 / 流程） | 严重度 | 现状 | 处置（修复/接受/转移/规避） | Owner | 复评 | 状态 |
|---|---|---|---|---|---|---|---|---|
| F_ |  |  | P_ |  |  |  |  | 开放/已修/已接受 |
```

**已有基线（截至 main `d6014fd`，供续接）**：

| 编号 | 风险 | 严重度 | 处置 | 状态 |
|---|---|---|---|---|
| F1 | Vault 不强制 HTTPS（token 可明文传输） | P2 | 修复（fail-fast 校验 scheme） | 已修（PR #29） |
| F2/F2b | S3 / CH transport 错误泄露完整 URL | P3 | 修复（`.without_url()` 脱敏） | 已修（PR #29） |
| F3 | Kernel 错误透传 TZ 内部细节给客户端 | P3 | 修复（错误分类脱敏） | 已修（PR #29） |
| F4 | 无安全响应头（nosniff / X-Frame-Options） | P3 | 修复（安全头中间件覆盖 fallback） | 已修（PR #29） |
| F5 | 预算告警时区不一致（UTC vs Asia/Shanghai） | P3 | 修复（窗口对齐 chrono-tz） | 已修（PR #29） |
| F6 | 控制台凭证存 localStorage（XSS→泄露虚拟 key） | P3 | 文档化（存的是网关虚拟 key，非上游真 key；待 UX 取舍拍板） | 接受/在途 |
| F7 | fire-and-forget sink 失败无结构化 metric | P3→建议 | 修复（`fflocore_sink_failures_total{sink,reason}`） | 已修（PR #40） |

> 详细核实证据见 [`pilot-readiness.md`](pilot-readiness.md) §4 与历史 audit-remediation 记录；本表为续接基线，下轮周期评估在此之上增删。

## 6. 沟通（CC2）

- **内部宣贯**：评估结论与高危项经群机器人（飞书 / 企微 / 钉钉，复用 [`notify`](../crates/fflocore-metering/src/notify.rs)）或团队渠道周知相关角色（角色见 [`security-governance.md`](security-governance.md) §1）。
- **对上汇报**：P1/P2 项与处置计划报平台负责人 / owner。
- **安全策略可达**：本制度与 [`security-governance.md`](security-governance.md) / [`change-management.md`](change-management.md) / [`runbooks/incident-response.md`](runbooks/incident-response.md) 同置 `docs/`，是团队可查的安全策略基线。

## 7. 维护

- 每轮周期评估后追加台账（§5），更新风险状态；处置完成回填来源文档（如 PR / 复盘）。
- 与 [`soc2-control-mapping.md`](soc2-control-mapping.md) §2.3（CC3/CC4 现状）/ §3 G2 口径保持一致。
- 新增信号源（指标 / 探针 / 审计字段 / 依赖告警）时回填 §2 输入清单。

---

*周期化风险评估制度 v1.0｜2026-06-07｜FFLO·百工 FFLOCore · 合规自检（SOC2 G2 / CC2·CC3）*
