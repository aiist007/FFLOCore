# 事件响应 Runbook（FFLO·百工 FFLOCore）

> 版本：v1.0｜2026-06-07｜状态：Draft（控制自检框架，**非**第三方审计取证）
> 对应控制：SOC2 **CC7.3 / CC7.4**（安全事件评估与响应）。落实 [`soc2-control-mapping.md`](../soc2-control-mapping.md) §3 **G4**。
> 定位：FFLOCore 是**对内私有化**的企业 LLM 网关（PRD §1）。本 runbook 把**已就绪的技术信号**（指标 / 审计 / 健康探针 / 告警通道）串成一条**可照做**的事件响应流程；私有化场景**可轻量化**（无需 24/7 SRE 轮值，按企业实际规模裁剪角色）。

## 0. 适用范围与原则

- **适用**：网关可用性事件、数据/凭证泄漏、审计完整性破坏、合规阻断（预算/限流/Guardrail 异常）、上游 provider 大面积不可用。
- **不适用**：上游 provider 自身的事件由其负责（见 [`vendor-bcp.md`](../vendor-bcp.md) 切换 SOP）；员工面应用（工肆 FFLOWork / 百艺 Artes）事件归上层。
- **原则**：① 先止损、后定因（contain before root-cause）；② 复盘**对事不对人**（blameless）；③ 取证优先用**不可篡改的 append-only 审计日志**与指标快照，不靠口述。

## 1. 事件分级（Severity）

判定取**最高**命中项。分级决定通知范围与响应时限（私有化场景时限为建议值，按企业 SLA 调整）。

| 级别 | 定义 | 判定标准（命中任一即归此级） | 响应时限（建议） |
|---|---|---|---|
| **Sev1** 严重 | 全局不可用 / 数据或凭证泄漏 / 审计完整性破坏 | 网关整体不可用（`/healthz` 持续非 200 或内核 `not_loaded`）；上游 provider key / 租户凭证疑似外泄；审计日志被改写/删除迹象；跨租户数据越权 | 立即（≤15 min 响应、≤1h 止损） |
| **Sev2** 高 | 部分降级 / 单租户或单 provider 受影响 / 静默丢账 | 单 provider 持续 5xx 触发路由 fallback 飙升；限流器降级（Redis 不可达，`/readyz` `rate_limiter: degraded`）；`fflocore_sink_failures_total` 持续增长（计费/留存静默丢失）；单租户预算/限流异常阻断 | ≤1h 响应、≤4h 缓解 |
| **Sev3** 低 | 轻微 / 无客户影响 / 单点告警 | 偶发鉴权失败毛刺、单次软阈预算告警、可观测指标轻微异常但请求成功率正常 | 次工作日处理 |

> 升级/降级：止损过程中影响面扩大（如单租户演变为全局）即**就高重判**并按新级别重发通知。

## 2. 通知 / 升级矩阵

私有化场景角色可由同一人兼任；矩阵给出**职责**而非必然独立岗位。

| 角色 | 职责 | Sev1 | Sev2 | Sev3 |
|---|---|---|---|---|
| **值班工程师**（on-call） | 首接、止损、取证、拉群 | 立即 | 立即 | 知会 |
| **平台负责人** | 决策、对外口径、资源调度 | 立即 | ≤1h | 复盘时 |
| **企业管理员 / 老板**（owner） | 业务影响知情、对外披露授权 | 立即 | 受影响时知会 | 否 |
| **安全负责人** | 泄漏/审计破坏类事件主理、取证合规 | 泄漏类立即 | 安全相关时 | 否 |

**通知通道（复用既有告警基建）**：
- 群机器人（飞书 / 企业微信 / 钉钉）——已落地 `WebhookNotifier` / `CompositeNotifier`（[`notify`](../../crates/fflocore-metering/src/notify.rs)，P2b.6），软阈预算告警即经此扇出；事件通知复用同一群即可。
- 升级路径：群机器人未在响应时限内得到接手确认 → 电话/直接联系平台负责人 → owner。

## 3. 响应流程（detect → triage → contain → eradicate → recover → close）

1. **检测（detect）**：来源 = Prometheus 告警规则、`/readyz` 探针、群机器人告警、用户/管理员上报。记录**首次发现时间**（进时间线）。
2. **定级与拉群（triage）**：按 §1 定级 → 按 §2 通知 → 建临时事件群，指定**事件指挥**（IC，通常即值班工程师）。
3. **止损（contain）**：参 §3.1 决策树。优先**可逆**手段（切路由策略、降级档位、隔离租户/凭证），避免不可逆删除。
4. **根除（eradicate）**：定位根因后修复（回滚变更见 [`change-management.md`](../change-management.md) §6 / 轮换凭证 / 修配置）。
5. **恢复（recover）**：分阶段放量，盯 `/readyz`、`fflocore_requests_total{outcome}`、错误率回落至基线。
6. **关闭（close）**：影响消除且观测稳定 ≥1 个观察窗 → 宣告关闭 → 排期复盘（§5）。

### 3.1 常见止损决策（按信号选动作）

| 信号 | 可能原因 | 止损动作 |
|---|---|---|
| `/healthz` 非 200 / 进程退出 | 崩溃、OOM、依赖硬故障 | 重启（容器编排自动拉起，SIGTERM 优雅退出已就绪 [`main.rs`](../../crates/fflocore-gateway/src/main.rs)）；查依赖 |
| `/readyz` 内核 `not_loaded`/`degraded` | TZ 内核未加载 / provider 配置坏 | 回滚最近 provider 配置变更；查 `config/providers.toml` |
| `fflocore_dependency_up{dependency="rate_limiter"}=0` | Redis 不可达（限流 fail-open 降级） | 恢复 Redis；降级期 RPM 硬闸失效属已知取舍，盯滥用 |
| 单 provider 5xx / `fflocore_routing_fallback_total` 飙升 | 上游 provider 故障 | 走 [`vendor-bcp.md`](../vendor-bcp.md) 切换 SOP（改路由策略/租户默认 model） |
| `fflocore_auth_failures_total` 异常激增 | 凭证泄漏 / 撞库 / 配置错误 | 疑泄漏即轮换受影响 VirtualKey / provider key；查审计 actor |
| `fflocore_sink_failures_total{sink}` 持续增长 | PG/CH/S3 不可用，计费/留存静默丢 | 恢复后端存储；评估丢账窗口（见 §4 取证）；预算/限流 fail-open 为已文档化取舍 |
| 疑似跨租户数据越权 | 隔离缺陷 | **Sev1**：隔离受影响租户，停相关路径，全量取证后再修 |

## 4. 取证步骤（forensics）

事件全程**边止损边留痕**，取证素材优先取**不可篡改**来源。

1. **审计日志（首要、不可篡改）**：`audit_log` 表为 **append-only 双层防御** —— Rust 层 `AuditSink` 不暴露 update/delete（[`fflocore-audit/lib.rs`](../../crates/fflocore-audit/src/lib.rs)），DB 层迁移 `0005`（`BEFORE UPDATE/DELETE` 行级触发器，连表 owner 也挡）+ `0006`（`BEFORE TRUNCATE`）。按 `actor` / `action` / `target` / `result` / 时间窗导出，作为**特权操作与控制动作的权威时间线**。
2. **指标快照**：第一时间 `curl <gateway>/metrics` 存档（Prometheus 文本格式，[`names.rs`](../../crates/fflocore-observability/src/names.rs) 为指标单一真源）。关键序列：`fflocore_requests_total{outcome}`、`fflocore_auth_failures_total`、`fflocore_budget_blocks_total`、`fflocore_rate_limited_total`、`fflocore_credential_fallback_total`、`fflocore_sink_failures_total{sink,reason}`、`fflocore_dependency_up{dependency}`、`fflocore_guardrail_blocks_total`、`fflocore_routing_fallback_total`。若已接 Prometheus/TSDB 则取事件窗历史曲线。
3. **就绪态快照**：`curl <gateway>/readyz` 存档（body 含 `kernel` / `rate_limiter` 状态字符串）。
4. **分布式追踪**：按 `trace_id` 在 OTLP 后端关联跨组件链路（span 贯穿 relay/kernel_infer，续 W3C `traceparent`）；与留存表 `inference_records.trace_id` 互查。
5. **内容留存**：按需查企业自有 ClickHouse `inference_records` / S3 full 档（per-tenant 三档，[`sink.rs`](../../crates/fflocore-retention/src/sink.rs)）。⚠️ 取证调阅须遵隐私边界；与被遗忘权删除（[`gdpr.rs`](../../crates/fflocore-retention/src/gdpr.rs)）存在张力 —— 进行中事件的取证可临时挂起对相关 trace 的删除，事件关闭后恢复处置。
6. **丢账评估**：若 `fflocore_sink_failures_total` 在事件窗增长，记录窗口与受影响 sink（计费可能少计、留存可能缺档），复盘中评估补偿口径。

> 取证产物（导出文件/截图/快照）随事件编号归档，供复盘与后续正式审计准备复用。

## 5. 复盘（Postmortem）模板

事件关闭后 **5 个工作日内**完成。**对事不对人**。

```markdown
# Postmortem — <事件简述>（<事件编号>）

- 级别：Sev_  ｜ 状态：已关闭
- 发现时间 / 止损时间 / 关闭时间：
- 事件指挥（IC）：
- 影响面：受影响租户/请求量/时长/是否涉数据或凭证

## 时间线（UTC+8 Asia/Shanghai）
| 时间 | 事件/动作 | 信号来源（指标/审计/探针/上报） |
|---|---|---|
|  |  |  |

## 根因分析（5 Whys）
- 直接原因：
- 根本原因：
- 为何未更早检测到：

## 影响评估
- 可用性 / 数据完整性 / 计费准确性（是否有 sink 丢账窗）/ 合规：

## 解决与恢复
- 止损动作 / 根除动作 / 回滚证据（PR / git revert / 镜像 tag）：

## 改进项（owner + 截止日）
| # | 改进项 | 类型（检测/预防/响应/文档） | Owner | 截止 | 状态 |
|---|---|---|---|---|---|

## 经验教训
-
```

## 6. 桌面演练（Tabletop）记录

至少**每半年一次**桌面演练（私有化场景可与变更窗合并），验证本 runbook 可照做。占位表，每次演练追加一行并归档复盘：

| 日期 | 演练场景 | 参与者 | 发现的差距 | 改进项链接 |
|---|---|---|---|---|
| _待首次演练_ | 例：主用 provider 全量 5xx / Redis 宕导致限流降级 / 凭证疑似泄漏 | | | |

## 7. 维护

- 新增技术信号（指标/探针/审计字段）时回填 §3.1 与 §4。
- 与 [`soc2-control-mapping.md`](../soc2-control-mapping.md) §2.2（CC7 监控现状）/ §2.4（审计不可改）口径保持一致。
- 演练与真实事件的复盘改进项落地后，回填对应章节。

---

*事件响应 Runbook v1.0｜2026-06-07｜FFLO·百工 FFLOCore · 合规自检（SOC2 G4 / CC7.3·7.4）*
