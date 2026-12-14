# 「数据流程」功能说明书与实现计划（控制台 · 内容留存数据线）

> 状态：规格定稿待评审（2026-06-11）。
> 范围：把内容留存子系统（ClickHouse + MinIO，P3b/P5.1 已建后端）做成控制台一等功能——
> 覆盖**存储（档位治理）、调取、查看、汇总、报告、导出、合规删除**全链路的设置与使用入口。
> 关联文档：`docs/adr/0003`（留存写侧）、`docs/adr/0016`（P5.1 读取层）、`docs/adr/0011`（P5.2a 导出）、
> `docs/console-export-design.md`（导出格式原则，本文报告部分对齐之）、`docs/p5-data-asset-prd.md`（P5 定位）。

---

# 第一部分 · 功能说明书

## 1. 定位与边界

**一句话**：「数据流程」是企业管理员观察、治理、利用"流经网关的全部推理数据"的工作台。
后端能力（写入、检索、回放、导出、删除）已全部存在且经审计修复加固，本功能补的是**界面与汇总层**。

### 1.1 三库分工（系统不变量，UI 不得混淆口径）

| 存储 | 内容 | 服务的页面 |
|---|---|---|
| PostgreSQL `inference_usage` | 计费账本：五维 token + 原币种成本 + 归因 | 已有「用量统计」页（不动） |
| ClickHouse `inference_records` | 事件档案：每次推理的元数据 + 路由决策 + 内容引用 | **本功能**（请求日志/汇总/报告） |
| MinIO `fflocore-retention` 桶 | full 档原文冷存：req/resp/thinking JSON 对象 | **本功能**（回放） |

口径红线：**钱以 PG 账本为准，事件以 CH 为准**。两边行数允许不一致（旁路写可降级丢行，
账本是同步对账过的）；报告页凡涉费用必标注数据源。

### 1.2 与现有页面的关系

- 「用量统计」页继续读 PG（`/admin/usage|logs|cost`），不改。
- 「治理 · 审计」页已能按 `retention.*` 动作检索审计（导航描述里"留存待补"即指本功能，`console/src/App.tsx:52`）。
- P5 分工不变：网关只做数据底座，知识库/语料加工的用户体验归 Artes；本功能到"导出供料"为止。

## 2. 数据链路现状（已实现，全部经代码核验）

### 2.1 写入端

每次推理完成后 ingress 用 `tokio::spawn` 旁路落盘（非流式 `ingress.rs:818`，流式 `ingress.rs:1251`），
**不阻塞热路径**。落什么由 per-org 留存档位决定：

| 档位 | ClickHouse | MinIO | 适用 |
|---|---|---|---|
| `off` | 不写 | 不写 | 隐私敏感租户 |
| `metadata` | 写 1 行元数据 | 不写 | **当前全局默认** |
| `full` | 写 1 行（含 S3 引用键） | 写 req/resp/thinking 三对象 | 需取证回放的租户 |

行为细则（含安全闸，均已实现）：

- **档位解析**：`FFLOCORE_RETENTION_DEFAULT_TIER`（默认 `metadata`）+ `FFLOCORE_RETENTION_TIERS`
  指向的 TOML 覆盖文件（`[[retention_tier]] org_id=… tier=…`，loader `fflocore-config/src/lib.rs:510`）。
  当前为**启动期冷配置**，改档需改文件重启（热切是本计划 B4b 的工作）。
- **full 档前置闸**：某 org 配 full 而无 PII guardrail → **网关拒绝启动**
  （`state.rs:1095 validate_full_tier_pii_guardrail`，R9/F11）。
- **诚实降级**：S3 写失败 → 该行降级为 metadata 档真实落行 + `fflocore_sink_failures_total{sink="s3_upload"}`
  指标（`sink.rs:108`）；行内 `retention_tier` 列永远反映"实际存了什么"（`sink.rs:162-174`）。
- **脱敏真值**：`redacted_at_capture` 列持久化捕获时 PII 脱敏是否真实生效（0/1，旧行缺列按 0=未脱敏
  对待，fail-closed 不高估）。
- **S3 对象布局**：`{org_id}/{YYYY}/{MM}/{DD}/{trace_id}/request.json|response.json|thinking.json`
  （`sink.rs:93`）。

### 2.2 存储模型

ClickHouse 表 `fflocore.inference_records`（DDL `clickhouse.rs:309` 附近），UI 相关列：

| 列 | 说明 | UI 注意 |
|---|---|---|
| `ts` | DateTime64(3,'UTC')，读出为 `"YYYY-MM-DD HH:MM:SS.mmm"` 字符串 | **是 UTC**，前端须按 UTC 解析后转 `Asia/Shanghai` 展示 |
| `trace_id` / `request_id` | W3C trace 回退 request_id | trace_id 是详情/回放/删除的主键 |
| `org/team/project/virtual_key_id` | 四维归因 | 词表：vkey 文案用「密钥」 |
| `model` / `provider` / `finish_reason` / `streaming` | 调用事实 | |
| 五维 token 列 | input/output/reasoning/cached/cache_write | |
| `cost_usd` | **恒 NULL**（写侧硬编码不填，`record.rs:158`） | UI 不得展示此列，费用见 §7.1 拍板 |
| `latency_ms` | 端到端延迟 | Nullable，NULL≠0 |
| `ttft_ms` | 首字延迟（流式，开流→首个内容增量） | Nullable，NULL≠0；**非流式恒 NULL**（没有「首字」这个时刻） |
| `route_decision` | 路由决策串，四种形态（`types.rs:173 to_record_string`）：未改写=**裸模型名**、`shadow:<req>→<would>`、`fallback:<reason>:<model>`、改写=`<kind>:<req>→<effective>` | 徽章须按**前缀**解析，不存在 "passthrough" 字面量 |
| `retention_tier` | 该行实际档位 | 徽章展示 |
| `*_s3_key` 三列 | full 档对象引用 | 空串=无内容可回放 |
| `redacted_at_capture` | 捕获时脱敏真值 | 回放横幅数据源 |

当前 dev 栈实况：1445 行 metadata 档（CH 已接，`FFLOCORE_CLICKHOUSE_URL` 已配）；MinIO 已配
（`FFLOCORE_S3_*`）但桶为空——full 档从未对任何 org 开启过。

### 2.3 读取端 API 契约（全部已实现）

权限模型：admin Bearer token + RBAC 三级 `auditor < operator < superadmin`（单调有序，高角色自动
可达低角色路由）。**读=auditor 档，删=superadmin 档**（`app.rs:65-79` / `app.rs:175-187`）。
**每次读写均强制落审计**（含未配置/403 失败路径——先留痕再报错）。

| 端点 | 方法/档 | 功能 | 审计动作 |
|---|---|---|---|
| `/admin/retention/{org}` | GET · auditor | 多维检索元数据，keyset 分页 | `retention.search` |
| `/admin/retention/{org}/{trace}` | GET · auditor | 单 trace 元数据 | `retention.get` |
| `/admin/retention/{org}/{trace}/replay` | GET · auditor | 回放原文（S3 取回）+ 脱敏横幅 | `retention.replay` |
| `/admin/retention/{org}/export` | GET · auditor | 批量导出（指针式，挖掘供料） | `retention.export` |
| `/admin/retention/{org}` | DELETE · superadmin | GDPR 整租户级联删（`?hard=true` 物理擦除） | `retention.delete` |
| `/admin/retention/{org}/{trace}` | DELETE · superadmin | GDPR 单 trace 级联删 | `retention.delete` |

**检索参数**（`admin.rs:407-420`）：`team_id` `project_id` `virtual_key_id` `model` `provider`
`from_ts` `to_ts`（CH 时间串，闭区间）`limit`（clamp ≤ 500，`reader.rs:113`）
`cursor_ts`+`cursor_trace_id`（keyset 续传，须成对）。
响应 `RecordPage = { rows: RecordMeta[], next_cursor: {ts, trace_id} | null }`，
排序固定 `ts DESC, trace_id DESC`，**只能向后翻**（前端如需"上一页"自持游标栈）。

**回放响应** `ReplayBundle`（`reader.rs:251-257`）：

```json
{
  "meta": { "…": "RecordMeta 全列" },
  "request":  null,
  "response": null,
  "thinking": null,
  "redaction_note": {
    "tier": "full",
    "redacted_at_capture": true,
    "note": "content is guardrail-redacted … / content was NOT guardrail-redacted …"
  }
}
```

诚实边界：metadata 档行回放时三内容字段为 null（不假装有内容）；横幅按行内真值标注，
**绝不对未脱敏内容声称已脱敏**。

**导出**额外参数（`admin.rs:591-606`）：`min_output_tokens`（剔短回复）、
`exclude_finish_reasons`（逗号分隔，如 `error,content_filter`）。前置 **D-OPTIN 挖掘授权门**：
org 未在 `FFLOCORE_P5_MINING_OPTIN` TOML（`[[mining_optin]] org_id=…`）中显式 opt-in →
`403 code=mining_not_opted_in`。响应 `ExportPage` 是**版本化包络**（`extract.rs:75-89`，非 RecordPage 同构）：
`{ schema_version, source_retention_ttl_days, applied_filter, rows: RecordMeta[], next_cursor }`——
前端须按此解析（provenance=rows 既有四维列+源指针，无内容体——内容走 replay）。

**删除响应**：`{ scope: "tenant"|"trace", org_id, trace_id?, s3_objects_deleted, note }`。
软删=标记删除；`hard=true`=即时物理擦除（重 IO，专属 300s 超时）。
⚠️ `hard` **仅租户级删除支持**——trace 级 handler 不取该参数、恒为软删（`admin.rs:329`），UI 不得在
trace 删除上提供硬擦除开关。

**状态码语义**（UI 错误文案据此分支）：
`503`=网关未配 CH（GET）；`409`=未配 CH（DELETE，无数据可删）；`404`=trace 不存在；
`502`=CH/S3 后端故障；`403 mining_not_opted_in`=导出未授权（区别于角色不足的 403）。

### 2.4 安全不变量（UI 设计须呼应，不得绕过）

1. **org 隔离红线**：一切查询无条件 `WHERE org_id=…`（CH 版 OrgScope），跨租户读结构上不可能；
   全部用户值经 CH `param` 绑定防注入（`reader.rs:132-170`）。
2. **读取留痕**：连"看了谁的语料"本身都是审计事件，org 的 auditor 在审计页可见。
   UI 须在回放界面明示"本次查看已记入审计"——这是给用户的诚实，也是对滥用的威慑。
3. **单页 500 上限**：汇总不能靠前端翻页凑（会放大 CH 压力且不完整），必须走专门聚合端点（B3）。

## 3. 功能面说明（用户视角）

### 3.1 存储治理（设置入口）

管理员在控制台看到并管理"每个组织的数据怎么留"：
全局默认档 + per-org 覆盖清单 + 每 org 的 PII guardrail 状态（full 档前置）+ P5 挖掘 opt-in 状态。
一期只读展示（冷配置现状），二期支持在线改档（见 B4）。

### 3.2 调取与查看（请求日志 + 详情 + 回放）

- **请求日志**：按组织选定后，时间倒序表格展示每次推理事件；过滤维度=部门/项目/密钥/模型/
  供应商/时间窗。列含路由决策与档位徽章。这是 route_decision 全系统首次可视化。
- **详情**：行点开侧抽屉，展示该 trace 全部元数据 + 同 trace 审计跳转。
- **回放**：full 档行提供「回放原文」按钮，三栏展示请求/响应/思考过程 JSON，顶部脱敏横幅
  （绿=捕获时已脱敏 / 橙=未脱敏，按 `redaction_note` 真值），并明示已留痕。

### 3.3 汇总（聚合统计，需新后端端点）

组织级时间窗聚合：调用量/token 总量时序、模型分布、供应商分布、**路由决策分布**（直通 vs 改写
vs shadow 占比）、延迟分位（p50/p95）。回答"这个组织的数据流是什么形状"。

### 3.4 报告（对齐 console-export-design.md 原则）

一键生成期间报告：UTF-8 BOM CSV / Markdown，时间 `Asia/Shanghai`，多币种分行不折算，
缺价 NULL≠0，导出留痕。新增「数据流程」专属预设：**路由 ROI 报告**（shadow 期间路由建议 vs 实际
直通的对比与估算节省——降本路由从 shadow 切 live 的决策证据）。费用列数据源见 §7.1 拍板。

### 3.5 导出（P5 数据资产供料）

带机械启发式过滤的批量导出（JSONL 下载），供 Artes/数据团队做知识抽取、语义缓存、微调集。
未 opt-in 的 org 给出明确开启指引。导出是指针式的——要原文仍走逐 trace 回放（刻意设计，
让"批量拿内容"必须留下逐条审计痕迹）。

### 3.6 合规删除（GDPR 被遗忘权）

superadmin 专属：按 trace / 按整租户删除，软删与硬擦除分开确认；删除结果展示（CH 行 + S3 对象数）；
与审计页 `retention.delete` 记录互跳。

## 4. 现状缺口清单（实现计划要闭合的）

| # | 缺口 | 证据 | 闭合批次 |
|---|---|---|---|
| G1 | console 无任何留存 UI（仅审计页文案提及） | `console/src/views/` 无对应视图 | B1/B2 |
| G2 | route_decision 无任何展示面 | 仅 CH 列 + 响应头 | B1/B3 |
| G3 | CH 无聚合端点（汇总只能逐页拉，≤500/页） | `app.rs` 无 summary 路由 | B3 |
| G4 | `cost_usd` 恒 NULL，CH 侧无费用 | `record.rs:158` | §7.1 拍板 |
| G5 | 档位/opt-in 是冷配置，无内省与热切 API | `state.rs:243-268`，对比 routing 已有热切 | B4 |
| G6 | full 档从未真实启用，MinIO 链路未经真流量验证 | 桶为空 | B4 runbook |

---

# 第二部分 · 实现计划

## 5. 信息架构

### 5.1 导航与页内结构

新增导航项（`console/src/App.tsx` NAV 表）：

```
key: "dataflow"  label: "数据流程"  group: "console"  roles: ALL
desc: "请求日志 · 回放 · 汇总报告 · 留存设置"
```

页内四个 tab（按角色渐进露出，与后端 RBAC 一一对应）：

| Tab | 内容 | 可见角色 | 可操作角色 |
|---|---|---|---|
| 请求日志 | 检索表格 + 详情/回放抽屉 | ALL（读=auditor 档） | 同左 |
| 汇总报告 | 聚合图表 + 报告导出 | ALL | 同左 |
| 留存设置 | 档位/opt-in/guardrail 状态 | ALL 只读 | operator+ 可改（B4b 后） |
| 合规操作 | GDPR 删除 | 仅 superadmin | 仅 superadmin |

### 5.2 复用锚点（先查重，不重造）

- 组织选择器：复用用量页的 `/admin/orgs` 数据源与组件形态。
- API 客户端：沿用 `console/src/api/client.ts` 既有模式（单把 gatewayKey + admin token，#77 模型）。
- 抽屉/徽章/表格样式：沿用 Usage/Audit 视图既有组件风格。
- 热切后端：照抄 routing 热切已验证的「解析→外科改写→atomic_write→重建→失败回滚→强制审计」骨架
  （`admin.rs set_routing_mode` 一族）。
- 词表（全局，必对齐）：虚拟Key→**密钥**、租户→组织/用户（文案）、连接设置→**设置**。

## 6. 分批实施

### B1 · 请求日志（纯前端，零后端改动，最先做）

新建 `console/src/views/DataFlow.tsx`：

- 组织选择 → `GET /admin/retention/{org}` 列表，默认近 24h、limit 100。
- 过滤栏：模型/供应商（下拉，选项取自当前页去重）+ 部门/项目/密钥（输入）+ 时间窗（快捷 1h/24h/7d/自定义）。
- 列：时间（沪时区）、trace_id（截断可复制）、模型、供应商、in/out tokens、延迟、
  **路由决策徽章**（按前缀解析串值：裸模型名/无冒号=直通·灰，`shadow:`=影子·accent，
  `fallback:`=回落·警示，其余 `<kind>:`=改写·蓝）、**档位徽章**（metadata=灰 / full=绿）、
  脱敏标记、流式标记。
- 分页：keyset 单向 →「加载更多」追加 + 客户端游标栈实现「回到上一页」。
- 空态/错误态按 §2.3 状态码分支：503 给"未配置留存"引导文案而非报错红屏。

验收：dev 栈 1445 行真数据可检索翻页；过滤维度逐一生效；时区显示正确（UTC 串 +8 校验）。

### B2 · 详情 + 回放抽屉（纯前端）

- 行点开 → 详情区直接用**检索已返回的行数据**（搜索响应即全列，免重复请求与审计噪音；
  `GET …/{trace}` 单条端点留给未来深链场景）+ 提示可去「治理 · 审计」按 trace 筛读取记录。
- full 档且 `*_s3_key` 非空 → 「回放原文」按钮 → `…/replay`：
  - 顶部脱敏横幅：`redacted_at_capture=true` 绿色"内容捕获时已按租户策略脱敏"；
    false 橙色"内容捕获时**未**脱敏，按未脱敏对待"（直译后端 note 语义，不美化）。
  - 三栏折叠 JSON 视图（request/response/thinking，null 栏显示"该档位未留存内容"）。
  - 底部常驻提示："本次回放已记入审计日志"。
- metadata 档行按钮置灰 + tooltip 解释档位差异（自然引导用户理解档位价值）。

验收：对 dev 栈 metadata 行验证 null 诚实展示；mock/触库验证 full 行三栏渲染与横幅两态。

### B3 · 汇总与报告（后端新增 1 端点 + 前端图表）

**后端** `GET /admin/retention/{org}/summary`（auditor 档，落 `retention.summary` 审计）：

- 参数：`from_ts`/`to_ts`/`bucket=hour|day` + 复用全部收窄维。
- SQL 复用 `push_scope_predicates`（org 红线/注入安全单一真源，`reader.rs:132`）+ GROUP BY，
  数值护栏 SETTINGS 同款；一次请求返回：
  `totals`（calls + 五维 token 和 + avg/p50/p95 latency）、`by_model[]`、`by_provider[]`、
  `by_route_decision[]`、`series[]`（按 bucket 时序）。
- 离线单测锁 SQL 形态与解析；env-gated 触库测试验真值。

**前端**「汇总报告」tab：KPI 卡 + 时序图 + 三个分布条形 + 路由决策占比环图；
「导出报告」按一期纯客户端方案产 CSV/Markdown（对齐 console-export-design.md 的 BOM/时区/口径原则），
新增**路由 ROI 预设**：列 shadow 决策数、建议改写占比、（费用口径按 §7.1 拍板结果）估算节省。

验收：聚合数与直查 CH 一致（抽样核对）；报告文件 Excel 直开不乱码。

### B4 · 留存设置（后端内省端点 + 热切改造）

**B4a 只读内省**（小后端）：`GET /admin/retention-config`（auditor 档）返回
`{ default_tier, overrides: [{org_id, tier}], mining_optin: [org_id…], guardrail: [{org_id, pii_active}] }`
——⚠️ 非纯内省可达：档位策略 boot 后已移入 `Arc<dyn RetentionSink>`（trait 仅暴露 `resolve_tier`）、
opt-in 名单在 `MiningOptInPolicy` 内私有（仅 `is_opted_in`）、guardrail 是 trait 对象不可枚举
（`state.rs:1078` 局部变量移交）。实现须二选一：boot 装配时在 AppState **额外保留三份配置快照**
（小的 state 装配改造，推荐），或请求时重读两个 TOML 文件。零存储改动。前端「留存设置」tab 表格化展示 +
full 档行若 guardrail 缺失显示阻断警告（解释 boot 闸）。

**B4b 档位热切**（重后端，独立 PR）：`PUT /admin/retention/{org}/tier`（operator 档）：

- 骨架照抄 routing 热切：解析 `FFLOCORE_RETENTION_TIERS` 文件 → 外科改该 org 行 →
  `atomic_write` → 运行时换策略 → 失败回滚文件 + 502（旧策略续服务）→ 强制审计
  （`retention.tier_change`，target 带 from→to）。
- 运行时换法：`DbRetentionSink.tier_policy` 由纯字段改 `ArcSwap<RetentionTierPolicy>`，
  AppState 持同一句柄；新档位对**新请求**即时生效（ingress 捕获时解析档位的现行为天然兼容）。
- **full 档前置校验**：目标 org 无 PII guardrail → 400 拒切（把 boot 闸逻辑复用为 per-org 运行期校验），
  绝不留"切了 full 但裸奔"窗口。
- 未配 `FFLOCORE_RETENTION_TIERS` 路径时 PUT → 409 引导先建文件（与 routing 未配策略文件同语义）。

**full 档首启 runbook**（随 B4 文档化）：建测试 org → 配 PII guardrail → 切 full →
打真流量 → 验证 MinIO 对象产生、回放三栏有内容、横幅=已脱敏、S3 故障注入降级 metadata 行 +
`sink_failures` 指标——闭合 G6。

### B5 · 合规操作（前端为主）

- superadmin 专属 tab：按 trace 删（输入 trace_id，**恒为软删**——后端无 hard 参数）/ 按租户删
  （**输入 org_id 原文确认**，二次确认弹窗，硬擦除开关仅此级提供并解释差异：软删=标记，
  硬擦=物理重写重 IO）。
- 调 DELETE 端点，结果卡展示 `s3_objects_deleted` 与 note；附"在审计中查看删除记录"跳转。
- 409（未配 CH）按"无留存可删"文案处理。

### B6 · 导出入口（前端为主）

- 「请求日志」tab 内"导出当前切片"：带上现有过滤 + `min_output_tokens`/`exclude_finish_reasons`
  两个启发式输入 → 循环翻页 `…/export`（封顶 N 页，超出提示收窄条件）→ 客户端拼 JSONL 下载。
- `403 mining_not_opted_in` → 引导卡："该组织未开启 P5 数据挖掘授权，需在
  `FFLOCORE_P5_MINING_OPTIN` 文件显式 opt-in"（B4b 之后可做成开关）。

## 7. 拍板项（实现前需决策）

### 7.1 报告里的费用口径（G4）

| 方案 | 做法 | 代价 | 建议 |
|---|---|---|---|
| **B（先行）** | 报告费用部分继续从 PG `/admin/cost` 取同期间数据，CH 只出非货币维度；报告双口径标注 | 零迁移零写侧改动；trace 级费用缺位 | **推荐先行** |
| A（增强） | 写侧捕获时计价：CH 加 `cost`+`currency` 两列（一次 ALTER），retention 落行时复用计价 | 写侧与 metering 双计价耦合（双扣/分档教训需重防）；迁移 | B 跑通后再评 |
| C | 前端按刊例价现算 | 双真源口径漂移 | 拒绝 |

### 7.2 B4b 热切的范围

只做档位热切，还是连 `mining_optin` 一起做成 PUT？建议一起（同文件外科改写骨架，边际成本低），
但 opt-in 属授权动作，建议升 superadmin 档。

## 8. 里程碑与依赖

| 里程碑 | 批次 | 依赖 | 体量 |
|---|---|---|---|
| M1 日志+回放可用 | B1+B2 | 无（后端全就绪） | 1 个前端 PR |
| M2 汇总上线 | B3 | M1 | 1 后端 + 1 前端 PR |
| M3 设置只读+合规 | B4a+B5 | M1 | 1 PR |
| M4 档位热切 | B4b | M3、§7.2 拍板 | 1 个重后端 PR |
| M5 导出+ROI 报告 | B6+B3 报告 | M2、§7.1 拍板 | 1 PR |

顺序理由：M1 零后端风险、立刻让 1445 行存量数据可见，是全链路的"眼睛"；
热切（M4）最重且有安全闸改造，放在只读链路全部验证之后。

## 9. 测试与验收

- **离线单测**：summary SQL 构造/解析纯函数；前端游标栈、时区转换、横幅两态分支。
- **env-gated 触库**（沿用现有 CH+MinIO docker 栈模式）：summary 真值、热切生效与回滚、
  full 档写→回放 roundtrip。
- **冒烟**：dev 栈过一遍 B1-B6 用户路径；审计页核对每步都落了对应 `retention.*` 事件。
- **安全复核**：B4b 出 PR 时按惯例过一次对抗复核（热切涉及配置文件写 + 安全闸放行逻辑）。

## 10. 未来入口（本功能预留的扩展位）

- **语义缓存面板**（P5.2b spike 之后）：命中率/省钱卡片挂「汇总报告」tab。
- **Artes 供料管道状态**：导出消费方回执（需 Artes 侧定义）。
- **回放 → 模型测试**：回放抽屉加"在 Playground 重放此请求"（改模型对比回答）。
- **留存健康卡**：`fflocore_sink_failures_total` 接入概览页（写入丢行可观测）。
- **漂移监控**（F8.4 余项）：CH 行数 vs PG 账本行数对账卡。

---

## 核验块（接手先跑）

```bash
M=/Users/dev/Downloads/myapps202602/FFLOCore; git -C $M fetch origin main -q
# G1「console 无留存 UI」——出现 DataFlow 视图则 B1 已做，本计划相应批次作废
ls $M/console/src/views/ | grep -i 'dataflow\|retention' || echo "G1 确未做"
# G3「无 summary 端点」——命中则 B3 后端已做
git -C $M grep -n 'retention/{org}/summary\|retention_summary' origin/main -- crates/ || echo "G3 确未做"
# G4「cost_usd 恒 NULL」——record.rs 写侧仍硬编码 None 则成立
git -C $M grep -n 'cost_usd: None' origin/main -- crates/fflocore-retention/src/record.rs
# G5「无档位热切」——命中 PUT tier 路由则 B4b 已做
git -C $M grep -n 'retention.*tier' origin/main -- crates/fflocore-gateway/src/app.rs || echo "G5 确未做"
# 读侧四端点存在性（本文 §2.3 能力声明的根据）
git -C $M grep -n 'admin/retention' origin/main -- crates/fflocore-gateway/src/app.rs
```
