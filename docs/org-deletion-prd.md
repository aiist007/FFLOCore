# 产品需求文档（PRD）— FFLOCore · 组织（租户）删除

> 状态：草案（待拍板「开放问题」§10 后定稿）
> 作者：本 session 接手「数据流程控制台 / 合规删除」线后，应用户诉求梳理
> 关联：[[0015-tenancy-attribution-axis-org-scoped-admin-credentials]]（归属轴）· [[0014-rbac-tenant-platform-axis-and-finance-role]]（能力轴）· `docs/console-ui-prd.md`（控制台）· P3b 内容留存 / GDPR 删除线

## 1. 背景与目标

### 1.1 为什么做

控制台目前对组织（租户）只有**新建**（`POST /admin/tenants`）与**改名**（`PUT /admin/tenants/{org}`），**没有删除**。运营在真机测试中点了「数据流程 · 合规操作 · 按整组织删除」后发现「组织还在列表里」——因为那个按钮删的是**该组织的留存内容**（GDPR 被遗忘权，清 ClickHouse 行 + S3 冷存对象），**不删组织实体**。组织 / 团队 / 项目 / 密钥 / 预算等关系数据都在 PostgreSQL，按设计不动。

由此暴露真实诉求：**需要一个把组织连同其全部子层级与治理数据一起删除、并从列表移除的功能**。当前缺口导致：
- 测试 / 演示积累的一次性组织（`auth-smoke`、`gui-e2e`、`test-8080`、`routesc-*` 等）无法清理，列表越积越脏；
- 客户离场（offboarding）/ 合同终止时，无标准化的租户注销路径，只能手工 SQL，易漏 CH/S3/配置文件残留。

### 1.2 目标

- 提供一条**平台超管专属**的「删除组织」能力（端点 + 控制台入口），把一个组织在**所有存储层**的足迹一次性、可审计地清除。
- 复用既有删除机制（PG 级联、GDPR eraser、配置外科改写、缓存失效），**零新增对外依赖**。
- 强护栏 + 强确认 + 不可逆告知，避免误删生产租户。

### 1.3 关键认知（务必先对齐）

「删除组织」≠「删除组织的留存内容」。后者已存在（`DELETE /admin/retention/{org}`，见 [admin.rs:delete_tenant_retention](crates/fflocore-gateway/src/admin.rs)）。本 PRD 的「删除组织」是**根实体注销**，留存内容清除是它的一个**子步骤**（复用 eraser）。

## 2. 范围与非目标

### 2.1 In-Scope

- 新端点 `DELETE /admin/tenants/{org}`（superadmin / `Capability::Admin`）。
- 组织根实体删除 + **全存储层级联**（§4 F2）：PG 关系数据、CH/S3 留存内容、配置文件 per-org 行、运行期缓存。
- 强护栏：保留 id 拒删、二次确认、（可选）活跃资源闸。
- 强制审计 `org.delete`（含级联清除摘要）。
- 控制台「用户 / 组织」管理页的删除入口（替代误用「合规删除」）。

### 2.2 Out-of-Scope（明确不做）

- **软删 / 归档 / 停用**（mark-inactive、可恢复）——本期只做硬删（物理移除）。是否引入「停用」档见 §10 D1。
- **批量删除**（一次删多个）——本期单组织；批量留后续。
- **自助删除**（租户 Owner 删自己的组织）——本期平台超管专属；租户自助注销另议（涉及确权 / 冷静期，风险高）。
- **删除子层级的独立端点**（删单个 team/project/vkey）——本 PRD 只管根级删除；vkey 已有 disable/enable，team/project 独立删另开。
- **数据导出 / 备份**（删前打包带走）——若客户 offboarding 需留存导出，复用既有 `exportRetention`，不在本删除流程内强制。

## 3. 用户角色与核心场景

| 角色 | 能力 | 场景 |
|---|---|---|
| 平台超管（Superadmin / `Admin`） | 唯一可删 | ① 清理测试 / 演示组织；② 客户合同终止，注销整租户（含 GDPR 内容清除）；③ 误建组织回滚 |
| 租户 Owner / 运维 | **不可删**（连本组织也不行） | 自助注销不在本期；如需，走工单由平台超管执行 |

核心流程（happy path）：超管在控制台选中目标组织 → 看到「将级联删除 N team / M vkey / 预算 / 留存 X 条」预览 → 二次确认（重输 org_id）→ 提交 → 后端级联清除 + 落审计 → 列表移除 + 回执（清了什么）。

## 4. 功能需求

### F1 删除端点与鉴权

- `DELETE /admin/tenants/{org}`，与既有 `GET`（get_tenant_tree）/ `PUT`（rename_org）**同路径不同方法共存**（沿用 retention `GET`/`DELETE` 先例，见 [app.rs:160-173](crates/fflocore-gateway/src/app.rs)）。
- 能力闸：`Capability::Admin`（**仅 Superadmin**，见 [admin_auth.rs](crates/fflocore-gateway/src/admin_auth.rs) — `Admin => matches!(self, Superadmin)`）。与 GDPR 删除、BYOK 强权同档。
- 查询参数（见 §10 D2/D5 拍板）：`?confirm=<org_id>`（重输确认，服务端比对）；`?purge_content=true|false`（是否同时清 CH/S3 留存）。
- `?dry_run=true`（后补，#341 dry-run 预览线延伸）：只读回级联「将删」计数 + 将拦截落地的护栏清单（`blockers`），不删任何数据；豁免 `confirm`，审计 `org.delete.preview`。上文「级联预览」由此获得服务端权威数据源（不再只靠前端拼组织树）。

### F2 级联范围（本 PRD 核心 · 删 org 须触达的全部存储层）

组织在四个存储层有足迹，PG 之外不在外键覆盖内，须显式处理：

| 层 | 对象 | 现状机制 | 删除处理 |
|---|---|---|---|
| **PG（关系）** | `team` / `project` / `virtual_key` / `budget` / `budget_alert` / `inference_usage` / `org_admin_credential` / `break_glass_request` / `route_policy` | 全部 `org_id … ON DELETE CASCADE`（实测外键已确认） | **单条 `DELETE FROM organization`** 即原子级联清全部子表（store 层 [`delete_org`](crates/fflocore-tenancy/src/store.rs:89) 已实现，现仅测试用） |
| **PG（审计）** | `audit_log` | **无 FK**（migration 0005 去除 audit→org FK） | **保留**——删组织后审计留痕（append-only，合规要求） |
| **CH + S3（留存内容）** | `inference_records` 行 + 冷存对象 | GDPR eraser（[`RetentionEraser`](crates/fflocore-retention/src/gdpr.rs:34) — `erase_tenant`/`hard_erase_tenant`） | 复用 eraser；是否纳入本流程见 D2 |
| **配置文件（env-backed TOML，per-org 行）** | 路由策略 `FFLOCORE_ROUTING_POLICIES` 的 `[[routing_policy]] org_id` 行；BYOK 覆盖 `FFLOCORE_BYOK_OVERRIDES`；留存档位 `FFLOCORE_RETENTION_TIERS`；挖掘 opt-in；上游凭证 `secrets/tenant-credentials.toml` 的 `[<org>]` 表 | 各有 surgical-edit handler（put_byok_override / put_retention_tier / create_routing_policy 等，toml_edit 外科改 + 热重建） | **外科删除该 org 的行 / 表** + 热重建（见 D7：清理 vs 留孤儿） |
| **运行期缓存** | vkey 鉴权缓存（moka）、admin-cred 缓存（moka）、限流状态（Redis per-vkey）、预算闸状态（Redis）、多副本失效广播（pub/sub） | 各写操作已有失效路径（vkey 吊销 / cred 删除复用） | 删 org 须**先捕获其 vkey/cred 哈希**，删后逐一失效 + 多副本广播（见 F6 顺序） |

> ⚠️ 注：`route_policy` PG 表 production 代码**未读写**（路由全走配置文件，见 [policy.rs](crates/fflocore-config/src/policy.rs)）；PG cascade 会顺带清它，但路由的真实状态在配置文件，**仍须外科清文件行**，二者不可只做其一。

### F3 安全护栏

1. **保留 / 系统 id 拒删**：`default`（[`DEFAULT_ROUTING_ORG`](crates/fflocore-gateway/src/admin.rs:3260)，路由默认策略哨兵）、`__global__`（[`GLOBAL_CREDENTIAL_SCOPE`](crates/fflocore-config/src/policy.rs:371)，全局共享凭证作用域）→ 400/403 拒绝。
2. **存在性**：org 不存在 → 404（store `delete_org` 返 `rows_affected==0` 即未删到）。
3. **二次确认**：请求须带 `confirm=<org_id>` 与路径 `{org}` 完全一致，否则 422（防误点 / 防 CSRF 式单参触发）。
4. **（可选）活跃资源闸**（D4）：若组织近 N 天有非零用量 / 有启用中的 vkey，默认拒绝，须 `?force=true` 显式越闸——避免误删在用生产租户。
5. **前端**：危险按钮 + 红色 + 重输 org_id 文本框（**不可用下拉**，重输是刻意摩擦）+ 级联预览（将删 N team / M vkey / 留存 X 条）。

### F4 审计

- 强制落 `org.delete`，**无论成功失败**（含 409/502 等失败路径也留痕，对齐 retention 删除「特权删除请求绝不无审计」原则）。
- `target` 编码级联摘要：`org=<id> teams=N vkeys=M content_purged=true s3_objects=K`。
- **审计作用域**见 D3：建议**全局**（`audit_admin_action`，平台级动作；org 已亡，org 维审计页无意义）——区别于 §176 把 org 定向动作落 org 维的口径，删 org 是**销毁租户**的平台动作。

### F5 控制台入口

- 位置：「用户 / 组织」管理页（`Tenants.tsx`）组织行的操作区，新增「删除」危险按钮（与改名并列）。
- 交互：点击 → 弹确认（展示级联预览 + 重输 org_id）→ 调 `DELETE /admin/tenants/{org}` → 成功后从列表移除 + toast 回执。
- 角色门：仅 superadmin 视图可见（前端 `ROLE_CAPS` 含 `admin` 才显示，镜像后端能力闸）。
- **同时修正误导**：在「数据流程 · 合规操作」页的「按整组织删除」标题 / 说明里明确「这是删**留存内容**，不删组织；要删组织去『用户管理』页」，消解本次混淆。

### F6 执行顺序与失败语义（多存储非事务，须定序 + 处理部分失败）

PG cascade 是单事务（原子），但 CH/S3/配置文件/缓存是**跨存储、非事务**，可能部分失败。建议顺序（fail-safe，最重要的内容清除优先、可重试）：

1. **前置校验**：保留 id / 存在性 / confirm / （可选）force 闸。
2. **捕获**：读出该 org 的 vkey 哈希列表、admin-cred 列表（删后失效缓存要用）。
3. **清留存内容**（若 `purge_content`）：eraser 清 CH+S3；失败 → **中止**（不删 PG 行，保留可重试），落 Error 审计。
4. **外科清配置文件行**：routing / byok / retention / mining / tenant-credentials 的该 org 行；best-effort，失败逐条 warn + 计入摘要（不中止——配置残留无安全风险，PG 行已是真相源）。
5. **`DELETE FROM organization`**（PG 原子级联）。
6. **失效缓存**：逐一失效捕获的 vkey/cred + 多副本广播；预算闸 / 限流 Redis key 随 TTL 自然过期或显式清。
7. **落审计** `org.delete`（Ok + 摘要）。

失败映射：留存清除失败 → 502（已落 Error 审计，可重试）；PG 删除失败 → 500；保留 id → 400/403；confirm 不匹配 → 422。

## 5. 与现有能力的接缝（复用优先）

| 复用项 | 来源 | 用途 |
|---|---|---|
| `store.delete_org` | [store.rs:89](crates/fflocore-tenancy/src/store.rs) | PG 根删除 + 级联（已存在，仅需接端点 + 返回级联计数） |
| `RetentionEraser` | [gdpr.rs:34](crates/fflocore-retention/src/gdpr.rs) | CH+S3 内容清除（与 `delete_tenant_retention` 同源） |
| `Capability::Admin` 闸 | [admin_auth.rs](crates/fflocore-gateway/src/admin_auth.rs) | superadmin-only |
| toml_edit 外科改写 + 热重建骨架 | put_byok_override / put_retention_tier / create_routing_policy | 删配置文件 per-org 行 |
| vkey/cred 缓存失效 + 多副本广播 | vkey 吊销 / cred 删除路径 + cache_bus | 删后缓存一致性 |
| 审计 sink | `audit_admin_action` / `audit_org_action` | `org.delete` 落账 |
| 二次确认 + 危险样式 + 级联预览 | `ComplianceOpsTab.tsx`（按整组织删留存）现成范式 | 前端确认交互 |

**净新增**：一个 handler（编排上述）+ 一条路由 + store 层补「返回级联计数」（供回执/审计摘要）+ 配置文件「删 org 行」helper（若 D7 选清理）+ 前端按钮与确认框。无新表、无新外部依赖。

## 6. 数据治理与红线

- **不可逆**：硬删 + 内容物理擦除（hard 档）不可恢复；UI/文档/回执三处明示。
- **审计永存**：`org.delete` 与该 org 历史审计行均**不随删除消失**（audit_log 无 FK，append-only）——监管可追溯「谁在何时删了哪个租户、级联清了什么」。
- **GDPR 对齐**：内容清除复用既有被遗忘权 eraser，满足「彻底删除个人数据」；同时审计只留元数据（org_id/动作/摘要），不留内容。
- **最小权限**：仅 superadmin；租户自助删除明确不做（避免误删 / 恶意删 / 确权缺失）。

## 7. 里程碑 / 分期

- **M1 后端**：端点 + handler 编排（PG 级联 + 内容清除 + 配置清理 + 缓存失效）+ 护栏 + 审计 + 触库 e2e（建 org→填子层级→删→验四层皆净 + 审计行）。
- **M2 前端**：Tenants 页删除按钮 + 级联预览 + 二次确认 + 回执；修正合规删除页误导文案。
- **M3 真机验证**：dev 栈端到端（删一个有完整子层级 + 留存内容的组织，核 PG/CH/S3/配置/缓存五层皆净、审计落全局、保留 id 拒删、confirm 闸生效）。

> 单 PR 可含 M1+M2（后端为主），M3 真机验证随 PR。规模不大（复用度高），不必拆多 PR。

## 8. 成功指标

- 删一个组织后：PG 五类子表 0 残留、CH `inference_records` 该 org 0 行、S3 该 org 前缀 0 对象、配置文件无该 org 行、列表移除——**一次操作全净**。
- 误删防护：保留 id / confirm 不符 / （可选）活跃资源 三类拦截 100% 生效。
- 审计：每次删除（含失败）必有 `org.delete` 行 + 可读级联摘要。

## 9. 前置依赖

- 无新外部依赖。依赖现有 PG（CASCADE 已就位）、CH/S3（留存栈）、配置文件热重建、缓存失效与多副本广播。
- dev 栈需 PG/CH/S3 全起（验级联），见 [[fflocore-dev-stack]]。

## 10. 开放问题 / 待决策（请拍板）

- **D1 软删 vs 硬删**：本期只做硬删（物理移除，匹配「从列表删掉」诉求 + 现模型无软删基建）。是否要先加一档「停用 / 归档」（可恢复、阻新用量）作为删前缓冲？**建议**：本期硬删 + 强确认；「停用」按需后补。
- **D2 内容清除是否纳入删 org 流程**：删 org 是否自动清 CH/S3 留存（`purge_content` 默认 true），还是要求「先删留存、再删 org」？**建议**：默认 `purge_content=true`（一步到位，offboarding 干净），但保留 `=false` 选项（已单独清过 / 想留内容做他用的边界）。
- **D3 审计作用域**：`org.delete` 落**全局**（平台级动作，org 已亡）还是 org 维？**建议**：全局（`audit_admin_action`）——与 §176「org 定向动作落 org 维」区分，删 org 是销毁租户的平台动作，且 org 维审计页随 org 消失无处可看。
- **D4 活跃资源闸**：是否对「近 N 天有用量 / 有启用 vkey」的组织默认拒删、须 `force=true` 越闸？**建议**：加（默认拒 + force 越闸），防误删在用生产租户；N 取 30 天。
- **D5 确认形态**：重输 org_id（`confirm` 参数）够不够，还是要求输入固定字样如 `DELETE`？**建议**：重输 org_id（与合规删除页一致，体验统一）。
- **D6 是否需要 ADR**：删 org 涉及跨存储级联编排 + 审计作用域口径，是否值得一篇 ADR 0017 记录决策？**建议**：本 PRD + 在 §10 定稿决策即可；若 D1/D3 有争议再升 ADR。
- **D7 配置文件残留**：删 org 时是否外科清其在 routing/byok/retention/credentials 文件里的行，还是留作无害孤儿（PG 行已是真相源）？**建议**：清理（避免文件越积越脏 + tenant-credentials 残留上游 key 是安全隐患，**必须清**）。
- **D8 租户自助删除**：是否开放租户 Owner 删自己的组织？**建议**：本期不开放（确权 / 冷静期 / 误删风险），仅平台超管。

## 相关文档

- ADR 0014 RBAC 能力轴（[docs/adr/0014-rbac-tenant-platform-axis-and-finance-role.md](docs/adr/0014-rbac-tenant-platform-axis-and-finance-role.md)）
- ADR 0015 归属轴 · org 作用域凭证（[docs/adr/0015-tenancy-attribution-axis-org-scoped-admin-credentials.md](docs/adr/0015-tenancy-attribution-axis-org-scoped-admin-credentials.md)）
- 控制台 PRD（[docs/console-ui-prd.md](docs/console-ui-prd.md)）
- 数据流程控制台 spec（[docs/dataflow-console-spec.md](docs/dataflow-console-spec.md)）
- P3b 内容留存 / GDPR 删除（[docs/p3b-plan.md](docs/p3b-plan.md)）
