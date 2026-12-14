# 控制台数据导出设计（用量统计 / 审计）

> 状态：设计稿待拍板（2026-06-10）。实现分两期：一期前端纯客户端 CSV（零后端改动），二期后端流式导出端点。

## 设计原则

- **按使用场景预设格式**，不做万能自定义导出器：每个预设对应一类真实读者（财务、部门负责人、合规审计员、安全应急）。
- **CSV 一律 UTF-8 带 BOM**（Excel 直开中文不乱码），时间统一 `Asia/Shanghai`（与预算窗口口径一致）+ ISO8601。
- **多币种分行不混算**：CNY/USD 各自成行，绝不汇率折算（与账本 `cost_by_currency` 口径一致）。
- **缺价 NULL ≠ 0**：成本列空 = 该行无刊例价未计费（与计量 D4「缺价 NULL 不超收」一致），报告附口径说明。
- **导出本身留痕**：二期后端导出须落审计（`usage.export` / `audit.export`），导出元数据（过滤条件、行数、校验和）随文件交付。

## 一、用量统计导出

### 预设 1：调用明细 CSV —— 场景：技术排查、按笔对账

文件名 `fflocore-usage-detail_{org}_{from}_{to}.csv`，数据源 `GET /admin/logs`。

| 列 | 说明 |
|---|---|
| 时间 | ISO8601 +08:00 |
| trace_id | 关联留存/审计 |
| 部门 / 项目 / 密钥 | 四维归因（org 在文件名/报告头） |
| 模型 | 客户端调用名（基名） |
| served_by | 实际服务 provider（failover 后真实渠道） |
| 协议 | chat / responses / anthropic / gemini |
| 输入 tokens / 缓存读 / 缓存写 / 输出 tokens / 推理 tokens | 五维计量 |
| 币种 / 成本 | 缺价留空不填 0 |
| 状态 | ok / 4xx / 5xx |
| 时延 ms | 端到端 |

### 预设 2：成本汇总 CSV —— 场景：财务月结、部门分摊（chargeback）

文件名 `fflocore-cost-summary_{org}_{dim}_{from}_{to}.csv`，数据源 `GET /admin/cost`（维度=部门/项目/密钥/模型/provider 五选一，沿用现有 `COST_DIMENSIONS`）。

| 列 | 说明 |
|---|---|
| {维度值} | 如部门 id + 名称 |
| 请求数 | |
| 输入 / 输出 tokens | |
| 缓存命中率 % | 缓存读 ÷ 输入 |
| 币种 / 成本 | 多币种分行 |
| 成本占比 % | 同币种内占比 |

### 预设 3：月度用量报告（Markdown，可转 PDF）—— 场景：管理层汇报

结构：

1. **报告头**：期间 / 组织 / 生成时间 / 数据口径声明（账本实算、缺价行不计入成本、时区）
2. **KPI 摘要**：总请求、总成本（分币种）、环比上期、Top 5 部门、Top 5 模型
3. **成本趋势**：按日成本表（沿用现有 day 桶时序）
4. **治理事件**：预算软阈告警次数、402 硬阻断、429 限流、Guardrail 拦截（来自 /metrics 计数器）
5. **附录**：缺价模型清单（提示补价）、口径与免责声明

## 二、审计导出

### 预设 4：审计明细 CSV —— 场景：合规定期取证

文件名 `fflocore-audit_{org}_{from}_{to}.csv`，数据源 `GET /admin/audit/{org}`。

| 列 | 说明 |
|---|---|
| id | 单调主键，断号可检 |
| 时刻 | ISO8601 +08:00 |
| org | 空 = 全局动作（org.create 等） |
| 执行者 / 角色 | actor（含 admin:superadmin 形态） |
| 动作 | action（org.* / vkey.* / budget.* / provider.* / retention.*） |
| 目标 | target |
| 结果 | ok / denied / error |

**取证完整性**：伴生 `*.manifest.json`（导出时间、过滤条件、行数、文件 SHA-256）——审计表本身 append-only（触发器堵改删），manifest 让导出件离库后仍可验真。

### 预设 5：合规审计报告（Markdown）—— 场景：安全事件回溯 / 周期审计

1. **报告头**：期间 / 范围 / 导出人 / manifest 摘要
2. **动作分布**：按 action 前缀聚合计数（org/vkey/budget/provider/retention/routing）
3. **敏感操作清单**：全部删除类（model.delete、retention 擦除、vkey 停用）逐条列出
4. **异常清单**：result ≠ ok 的事件全列（denied 优先）
5. **断号检查**：id 序列空洞报告（无空洞 = 完整）

## 三、实现分期

| 期 | 内容 | 改动面 |
|---|---|---|
| 一期 | Usage/Audit 视图加「导出 CSV」按钮：把当前已拉取的过滤结果在前端转 CSV（Blob 下载，UTF-8 BOM） | 仅 console，零后端 |
| 二期 | `GET /admin/{usage,audit}/export`：服务端流式全量导出（绕过 limit 截断）、manifest 校验和、导出落审计 | 网关 + 审计 |
| 三期（可选） | 月度报告生成器：按预设 3/5 模板出 Markdown，挂定时任务投递 webhook | 独立任务 |

一期注意：当前 `/admin/audit` limit 上限 1000、logs 也有分页——前端导出须在按钮旁注明「当前导出为已加载的 N 行（过滤后）」，全量导出留二期。
