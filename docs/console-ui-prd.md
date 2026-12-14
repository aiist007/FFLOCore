# FFLOCore 控制台 — 产品蓝图 / PRD(前端控制台)

> **定位**:这是控制台前端的**可逐步实现的蓝图**。功能底账与对标分析见 [`console-ui-plan.md`](./console-ui-plan.md)(Codex 实证 + Claude 复核);本文聚焦**做什么、分几步、每步多大、先做哪个小闭环**。
> **设计规范**:视觉一切遵 `FFLO_FFLOCore_设计交接` 单文件(深色 canonical · 工肆金点睛 · Bloomberg Terminal 高信息密度 · 数字 mono+tabular · 字形非 emoji)。
> **承载位置**:**全新前端 `console/`**(Vite+React+TS)。老 `webui/` 已弃用、保持不动(见另一 session 记录);新 console 复用 FFLO 设计系统 + API 协议逻辑 + 同源托管(网关 `FFLOCORE_WEBUI_DIR` 指向 `console/dist` 即可,网关无需改)。
> 版本 0.1 · 2026-06-07

---

## 0. 决策记录(本 PRD 的前提,已拍板)

| # | 决策 | 结论 |
|---|---|---|
| D1 | config 驱动能力的编辑方式 | **先只读展示 + 配置生成器**;预算/限流等关键项逐步补 CRUD;**路由条件树编辑器**最重,放最后(P5) |
| D2 | 阶段顺序 | **MVP 小闭环先行**(只用现有端点),再 P1→P5 渐进;读侧先于写侧,租户 CRUD 最重排后 |
| D3 | 租户自助门户 | **本期不做**,只做管理三角色(admin token);租户登录/账户体系列 **GA 路线图** |

---

## 1. 背景与目标

- **现状**:网关 pilot 功能已闭环(22 能力面),但前端只有 4 个运维自用视图,且与后端丰富能力严重不匹配;现有视觉是临时风格,需按 FFLO 交接重做。
- **目标**:做一个**企业治理控制台** —— 管理员能看 token 花在哪、模型路由到哪、谁在用、合不合规;运维能接入供应商、调预算限流、查审计。**先让 pilot 用起来,再逐步长全。**
- **非目标(本期)**:租户最终用户自助门户、对外计费结算、多区 HA 可视化。

---

## 2. 用户与角色

控制面只有 **admin bearer token + 三级 RBAC**(无租户用户登录,见 plan §2):

| 角色 | 能力 | 对应 PRD 人物 |
|---|---|---|
| **superadmin** | 全部,含 GDPR 删除 / RBAC 令牌 | 企业管理员/老板(3.1) |
| **operator** | 管理面除强权删除(供应商/预算/限流/路由/告警) | IT/运维(3.4)、部门负责人(3.2,经预算面) |
| **auditor** | 只读:概览 / 用量 / 审计日志 | 审计/合规 |
| ~~tenant~~ | (路线图,本期灰显或不出) | 员工(3.3,经 FFLOWork 无感,无 UI 需求) |

---

## 3. 信息架构(7 块 · RBAC 分视图)

1. **概览** — 健康/内核 + KPI 行 + 趋势 + 治理事件
2. **模型与供应商** — 模型目录(启停)· 供应商/渠道(发现向导)· 路由与可靠性(fallback/冷却/L3)
3. **用量与成本** — 调用明细(过滤 + raw 下钻)· 四维归因 · 五维计费 · 可观测计数
4. **密钥与租户** — 虚拟 Key(额度/告警/模型白名单)· 组织树 · 分层预算
5. **治理** — Guardrail/PII · 限流 · 告警通道 · 审计日志 · 留存/GDPR
6. **Playground** — 四协议对话
7. **设置** — 连接 · 热重载 · RBAC 令牌说明

---

## 4. 功能分解 + 工作量估算(核心:大中小)

> 口径:**S** ≤2 人日 · **M** 3–5 · **L** 6–10 · **XL** >10。FE=前端 / BE=后端(后端=要新建的读/写 API)。估算为粗略量级,非承诺。🟢=可直接接现有端点。

| 功能区 | FE | BE | 现有端点 | 备注 |
|---|---:|---:|---|---|
| **设计系统 + 组件库 + 应用骨架**(P0) | **L** | S | 🟢 同源托管已就绪 | FFLO token 落 CSS 变量 + 基础组件(卡/表/KPI/用量条/侧栏/抽屉)+ RBAC 门控壳 |
| 概览(健康 + /metrics 解析 KPI + 趋势) | M | S | 🟢 `/healthz` `/readyz` `/metrics` | 花费(¥)需 usage API,先用 /metrics 出请求/错误/限流/guardrail 真实计数 |
| Playground(四协议增强) | S | — | 🟢 `/v1/*` | 现有,迁新设计 |
| 供应商发现向导 | S | — | 🟢 `POST /admin/providers` `/admin/reload` | 现有,迁新设计 |
| 审计日志(只读检索) | M | S | 🟢 `GET /admin/audit/{org}` | 端点已有,前端新建 |
| 设置(连接/热重载/RBAC 令牌) | S | — | 🟢 `/admin/reload` | 现有,扩 RBAC 说明 |
| 用量明细 + 单次下钻(raw metadata) | L | M | 🟠 | BE:`GET /admin/logs`(过滤 + 单条详情);对标 OpenRouter Activity |
| 四维成本归因 + 五维计费 | M | M | 🟠 | BE:`GET /admin/usage`/`/cost`(聚合账本) |
| 模型目录(浏览/筛选/启停) | M | M | 🟠 | BE:`GET /admin/models`(44 矩阵)+ 启停写;可先静态打包矩阵 JSON 兜底 |
| 供应商/渠道列表 + 状态 | M | S–M | 🟠 | BE:`GET /admin/channels` |
| 路由与可靠性(只读:拓扑/冷却/L3 规则) | M | M | 🔵 | BE:config 只读 GET;编辑见下 |
| 分层预算(四层进度 + 告警 + 读/设) | M | M | 🟠 | BE:`GET/PUT /admin/budgets` |
| 限流(per-VKey 读/设 + 实时) | S–M | M | 🟠 | BE:`GET/PUT /admin/ratelimits` |
| 虚拟 Key 管理(建/命名/白名单/额度/告警/禁用轮换) | L | L | 🟠 | BE:`/admin/vkeys` CRUD + **一次性明文** |
| 组织树(Org→Team→Project CRUD) | L | XL | 🟠 | BE:租户 CRUD 全套(后端面最大) |
| 告警通道(飞书/企微/钉钉 + 测试投递) | S | S–M | 🔵 | BE:notifier 读/设 + 测试 |
| Guardrail/PII 策略(展示/编辑) | M | M | 🔵 | BE:guardrail policy 读/设 |
| 留存档位(per-tenant) | S | M | 🔵 | BE:retention tier 读/设 |
| GDPR 删除(仅超管,二次确认) | S | — | 🟢 `DELETE /admin/retention/*` | 端点已有 |
| 可观测面(关键 metric 渲染 + trace 链接) | M | S–M | 🟢/🟠 | 渲染 /metrics + 外链 Grafana/Jaeger |
| **路由条件树可视化编辑器**(P5) | **XL** | L | 🔵 | 最硬骨头:递归 AND/OR/NOT 构建器 + 语义降本子表单 |
| 〔路线图〕租户自助账户体系 | XL | XL | — | 登录/SSO/双视角/数据范围;GA 单独立项 |

---

## 5. 分阶段交付

| 阶段 | 内容 | FE 量级 | BE 量级 | 价值 |
|---|---|---:|---:|---|
| **MVP「小闭环」** | 设计系统 + 骨架 + RBAC + 概览/Playground/发现/审计/设置(**全用现有端点,零后端阻塞**) | L | ~S | pilot 立即可用的运维闭环 + 正确视觉 |
| **P1 读侧基座** | 用量明细 + 下钻 + 四维归因 + 五维计费 | L | M | 老板/财务看花费(产品核心价值) |
| **P2 模型与供应商** | 模型目录 + 启停 + 渠道列表 + 路由/可靠性只读 | M | M | 接入与路由可视 |
| **P3 密钥与租户** | VKey 管理 + 组织树 + 预算 + 限流(写侧最重) | XL | XL | 自助治理闭环 |
| **P4 治理写侧** | 告警通道 + Guardrail + 留存 + GDPR(审计已在 MVP) | M | M | 合规可配 |
| **P5 进阶** | 路由条件树编辑器 + 可观测深度 | XL | L | 智能路由可视编辑 |
| **GA 路线图** | 租户自助门户(需后端身份系统) | XL | XL | 对租户开放 |

---

## 6. MVP「小闭环」详规(本次实现目标)

**原则**:只用**已存在的 🟢 端点**,零后端新增 → 不被后端阻塞,几天内可交付 pilot 一个**好看且能用**的控制台。

**范围(5 视图 + 骨架):**
1. **设计系统**:把 FFLO token 落成 `webui` 的 CSS 变量(深色默认 + 浅色翻转)+ 基础组件(卡片/按钮/数据表/chip/KPI 卡/用量条/侧栏/顶栏/抽屉/状态字形)。
2. **应用骨架 + RBAC**:7 视图导航壳 + 顶栏(角色/连接/时间范围)+ **角色门控**(填 admin token → 探测可达 tier → 按角色显隐导航;未配/不可达 fail-soft)。
3. **概览**:`/healthz` `/readyz`(健康+内核态)+ **解析 `/metrics`** 出真实运营计数(请求数/时延/错误/限流 429/Guardrail 命中/sink 失败/依赖状态)做 KPI 卡 + 简易趋势。`¥花费`等账本类指标标"待 P1"。
4. **Playground**:四协议对话(迁现有实现到新设计)。
5. **模型与供应商 → 供应商发现向导**:`POST /admin/providers` 出草稿(迁现有)+ 跳「设置」热重载;模型目录可选用**静态打包的 44 矩阵 JSON**(从 `fflocore-providers` 生成)做只读浏览。
6. **治理 → 审计日志**:`GET /admin/audit/{org}`(新建只读检索表,防篡改感视觉)。
7. **设置**:连接(基址/admin token)+ 热重载(`POST /admin/reload`)+ RBAC 令牌说明。

**MVP 交付标准**:`npm run build` 产物经 `FFLOCORE_WEBUI_DIR` 同源托管;深色 FFLO 视觉;三角色门控实测;上述端点真实连通;typecheck/CI 绿。

**MVP 明确不含**:用量/成本/预算/限流/VKey/租户 CRUD/Guardrail 编辑/告警配置/路由编辑(均需后端,进 P1+)。

---

## 7. 后端 API 附录(P1+ 要新建,供后续排期)

> MVP 不碰。按阶段补,遵现有 admin RBAC tier + OrgScope 行级隔离 + 审计。

- **读类**:`GET /admin/usage`(KPI+时序聚合)· `GET /admin/logs`(明细+单条 raw)· `GET /admin/cost`(四维归因)· `GET /admin/budgets` · `GET /admin/ratelimits` · `GET /admin/models` · `GET /admin/channels` · `GET /admin/config/{routing,guardrail,notifiers,retention}`(只读)· 留存记录查询。
- **写/CRUD 类**:`/admin/{orgs,teams,projects,vkeys}` · budget/ratelimit 设值 · guardrail/notifier/routing/retention 策略(或"改配置+热重载"轻方案)。
- **横切**:所有写操作落审计;读按 org 过滤;沿用 fail-fast 校验。

---

## 8. 里程碑 / 成功指标

- **M1(MVP)**:同源托管的 FFLO 控制台上线,运维可完成"接入供应商→热重载→Playground 验证→看健康/运营计数→查审计"闭环。
- **M2(P1)**:管理员能在控制台看到按 model/provider/vkey 过滤的调用明细 + 四维花费。
- **M3(P3)**:管理员能在控制台自助建租户/VKey、设预算/限流。
- **指标**:pilot 客户管理员可独立完成上述操作零需工程介入;界面通过 FFLO 设计自检(深色/金/mono/密度)。

---

## 9. 风险与开放问题

1. **/metrics 解析**:Prometheus 文本前端解析需一个轻量 parser;计数器名需与 `fflocore-observability` 对齐(实现时核名)。
2. **后端 API 是 P1+ 大头**:~11 项能力零接口,前端排期受后端 API 节奏制约(已在估算分列 FE/BE)。
3. **config 编辑生效语义**:只读+热重载 vs CRUD 写回,需在每个治理页讲清"改完是否要重载"。
4. **图表库选型**:轻量(uPlot/自绘 SVG)vs Recharts,MVP 概览趋势可先自绘,避免引重依赖。
5. **租户自助**:GA 才做,需先定后端身份方案(自建账户 vs 接 IdP),出独立 ADR。
