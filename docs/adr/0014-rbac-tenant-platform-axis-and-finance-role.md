# ADR 0014 — RBAC 二维演进：平台↔租户归属轴 + 财务角色独立 + 内容读取 break-glass

> 版本：v1.0｜2026-06-13｜**状态：Proposed（方向已经用户认可；分期、Step 2 身份层细节待实现时拍）**
> 对应控制：SOC2 **CC5 / CC6.1 / CC6.3**（最小权限 + 职责分离 + 租户作用域访问控制）、**CC6.7 / GDPR**（内容访问受控 + 留痕）。延伸 [`soc2-control-mapping.md`](../soc2-control-mapping.md) §3 **G3**。
> 关联 / 前置：[`0009-admin-rbac-role-model.md`](0009-admin-rbac-role-model.md)（本 ADR 直接接它演进）、[`0016-p5-data-asset-read-layer-and-derivative-governance.md`](0016-p5-data-asset-read-layer-and-derivative-governance.md)（留存内容读取面）、[`0005-production-deployment-topology.md`](0005-production-deployment-topology.md)（GA 不过度工程红线）。

## 1. 背景（Context）

ADR 0009 落地了控制面 RBAC：三级单调角色 `auditor < operator < superadmin`，per-role env token，fail-closed。运行至今（main tip `74c0dd4`）该模型有一个**结构性局限**——它只刻画了**一条轴（功能级：看什么 / 管什么）**，且三个 token 全是**平台级全局 token**：

- `crates/fflocore-gateway/src/admin_auth.rs` 的 `AdminTokens { auditor, operator, superadmin: Option<String> }` 每角色仅一个全局 token，`role_for()` 不带 org 上下文。
- `crates/fflocore-gateway/src/app.rs` 每个 admin handler 的 `org` 全部来自 `Path` 路径参数（`Path(org): Path<String>`），token 本身不带租户归属 → **任何持 operator token 者可 CRUD 任意租户**。
- 审计 actor（`admin.rs::audit_global`）只记单一全局 `admin_actor`（如 `ops-admin:superadmin`）→ **记不到"哪个客户公司的哪个人"**。

**由此暴露三个问题**（本 ADR 要回答的）：

1. **超管该是谁**：超级管理员应是**平台运营方（厂商，即我方）**、可观全平台——这点对，但有合规红线（见 D-PRIV）。
2. **运维 vs 客户老板没有分层**：现在"我方运维"和"被服务公司的老板"压在同一条全局 token 上，客户无法只看自己 org。这是**当前最大缺口**——缺一整条"归属轴"。
3. **审计 ≠ 财务被混在一档**：现 `auditor` 一档同时兼"看钱（cost/usage/reconcile）"和"看审计日志 + 读留存内容"，职责未分离，且把内容读取权裹进了常驻角色。

### 1.1 同行调研（Evidence）

调研 7 个对标产品 + 通用 B2B SaaS IAM 实践，三条结论高度一致：

| 维度 | 业界做法（证据） |
|---|---|
| **平台 vs 租户分层** | Auth0 把 "Organizations(客户租户)" 与 "Tenant(厂商平台层)" 定义为**不同架构层的不同概念**；GitHub `enterprise owner > org owner`；Slack `Org owner / Workspace owner` 两套并存；WorkOS 铁律「每个授权判断必须带租户上下文——不是问 *is admin?* 而是 *is admin **in this tenant**?*」；Kong Konnect / TrueFoundry 用「组织级 vs 资源级」两层。**纯 SaaS（Langfuse/Helicone）单层即可，但"厂商把网关卖给客户公司"的形态必须有这一层。** |
| **厂商访问客户内容** | 主流姿态：平台超管**默认不裸看**租户业务内容。Google Cloud Billing Admin 明确「does **not** give permission to view the project contents」；厂商访问客户数据走 **break-glass**（客户审批 + 限时 + 到期自动回收 + 强制审计），SOC2/GDPR 基线。 |
| **财务 ≠ 审计** | GitHub `Billing Manager` ≠ `Security Manager`；Google Cloud Billing 角色与内容/审计角色解耦；Cloudflare 同时有独立的 `Billing` 角色与 `Audit Logs Viewer` 角色；Langfuse `billing:CRUD`(仅 OWNER) 与 `auditLogs:read` 是不同 scope。**两个 LLM 网关直接对标（LiteLLM/Portkey）反而都没把财务做成一等角色 → 这是FFLOCore可做的差异化、且企业财务/合规部门会买账。** |

> 完整调研结论与来源 URL 见会话记录 [[session-2026-06-13-rbac-research]]（memory）。

## 2. 决策（Decision）

### D1 — RBAC 从一维升为**二维交叉**：归属轴 × 功能轴

```
            功能轴 →  超管          运维/管理        财务            审计          只读
归属轴 ↓
─────────────────────────────────────────────────────────────────────────────────────
平台方(我方)          平台超管      平台运维          (并入平台超管,    平台审计        —
 ·跨租户·             全平台配置     provider/凭证/    看全平台汇总账)    看全平台
                      ·内容走        热重载/基础设施                      admin 审计
                       break-glass

租户方(客户公司)       客户 Owner    客户 IT/Admin     客户财务          客户审计        成员
 ·强制 org 谓词·      (客户老板)     管自己 org 的     看本 org 预算/    看本 org        只读
 ·只见自己·           管本 org 全部   team/key/budget   用量/成本         审计日志
                                                      ·不看内容·
```

- **归属轴（谁的人）** = `Platform`（我方，跨租户）/ `Tenant`（客户公司，强制 org 谓词、只见自己）。**这是本 ADR 新增的轴**——回答问题 1、2。
- **功能轴（看/管什么）** = 沿用并细化 0009：超管 / 运维 / 财务 / 审计 / 只读。**把"财务"从 auditor 拆出来**——回答问题 3。

### D2 — 平台超管 = 我方、可观全平台（确认问题 1）

平台超管是厂商运营方的最高角色，跨所有租户、握不可逆强权（GDPR 删除、BYOK 数据驻留、mining opt-in）。对标 LiteLLM `proxy_admin` / Cloudflare `Super Administrator`。**但受 D-PRIV 红线约束**：可观"配置 / 用量 / 计费 / 审计元数据"，**不含常驻的业务内容读取权**。

### D3 — 平台运维 ≠ 客户老板：拆到不同归属层（确认问题 2）

二者**根本不在同一条轴上**，必须分开：

- **平台运维（Platform-Operator，我方）**：跨租户管**基础设施**——`/admin/providers*`、`/admin/reload`、`/admin/credentials`（全局上游凭证）、`/admin/routing`。不代客户做单租户业务决策（除 onboarding 协助）。
- **客户老板 / IT（Tenant-Owner / Tenant-Admin，客户公司）**：**强制 org 谓词**，管**自己 org 的结构**——team/project、vkey 签发、budget、本 org 路由偏好。只见自己。

> ⚠️ **现状反模式**：ADR 0009 的 `operator` 一档**自身就混了两类**——平台基础设施（providers/credentials/reload）与单租户结构（`/admin/tenants*` 建 org/team/vkey/budget）被同一 token 通吃。本 ADR 的归属轴正是要把后者归还给"客户自己的 admin"。

### D4 — 财务角色独立，与审计分离（确认问题 3）

新增独立功能角色 **财务（Finance）**：看 **预算 / 用量 / 成本 / 对账**（`/admin/budgets`、`/admin/usage`、`/admin/cost`、`/admin/reconcile`），**不看留存内容、不看安全审计明细**。与 **审计（Auditor）**（看审计日志 = 谁在何时干了什么）**互不包含**——二者是功能轴上的平行档，不再单调嵌套。对标 GitHub `Billing Manager` vs `Security Manager`、Google Cloud「Billing Admin 看钱不看内容」。

### D-PRIV — 内容读取从常驻角色摘出，走 break-glass（贯穿两轴的红线）

留存语料的检索 / 读取 / 回放（`/admin/retention/{org}` GET、`/{trace}`、`/replay`，见 `app.rs:70-89`）**当前挂在 auditor 档** → 任何审计 token（superadmin 因单调有序自动继承）可裸读 full 档下用户真实 prompt/输出。这是卖给企业客户过不了安全评审的硬伤。

**决策**：业务内容读取**不再是任何常驻角色的默认能力**，改为受控临时授权（break-glass）：客户授权或工单触发 → 限时窗口 → 到期自动回收 → 强制审计留痕（谁、何时、为何、读了哪个 org 的什么）。default/metadata 档本无内容，仅 full 档受此约束。

### D5 — 分期落地（Phasing）

本 ADR 是**方向 + 目标模型**，不要求一步到位。按 pilot 阶段分两步：

- **Step 1（便宜、不引身份层；本 ADR 批准后即可由独立 session 实施）**：只修**功能轴**——
  1. 把**财务**从 auditor 拆成独立档（看钱不看内容）；
  2. 把**内容读取**从常驻角色摘出，先做到「内容读取需独立显式授权 / 临时 token」（break-glass 的最小形态，完整审批流可后续补）。
  - 范围：`admin_auth.rs` 角色枚举 + `app.rs` 路由分门 + config env，**不动多租户身份**。立即消除"超管/审计裸看内容"合规硬伤。
- **Step 2（客户要自助时再做，大改、单独规划）**：引入**归属轴**身份层——org 作用域 token / 客户登录，让客户 Owner/IT/财务/审计各拿自己 org 的钥匙；审计 actor 记到「租户 + 具体人」。

## 3. 后果（Consequences）

**正面**
- 合规对齐：消除"平台方常驻裸看客户内容"硬伤（CC6.7/GDPR）；财务/审计职责分离（CC6.3）；为租户作用域访问铺路（CC6.1）。
- 差异化：独立财务角色是 LiteLLM/Portkey 都缺的，对企业财务/合规部门有售点。
- 分期可控：Step 1 纯功能轴、手术范围小、零身份层改动；Step 2 才碰大架构。

**负面 / 缓解**
- 功能轴角色从 3 增至 5（加财务、把内容读取独立）→ 角色数仍少而粗（业界警惕 role explosion，5 个远未到风险线），per-role env 管理负担可控；私有化单超管部署仍可退化。
- 财务与审计从"单调嵌套"变"平行档"→ 授权中间件需支持"按能力放行"而非纯"角色 ≥ 阈值"；Step 1 实现需扩展 `authorize_at_least` 语义（或加一层 capability 映射）。
- Step 2 引入租户身份层是显著工作量（org 作用域 token、登录/SSO、审计 actor 改造、17+ 构造点波及）→ 故明确推迟到客户自助诉求出现，单独 ADR。

**中立**
- Step 1 不依赖租户库（与 0009/P2b.5 一致）；Step 2 才可能需要租户身份存储。

## 4. 备选方案（Alternatives Considered）

1. **维持 0009 三级单调**：不满足问题 1/2/3，且留内容裸看硬伤；否决（本 ADR 即为补此）。
2. **只拆财务、不碰归属轴**：解决问题 3 但留问题 2（客户仍无自助层）；作为 **Step 1** 采纳，非终态。
3. **一步到位上完整租户身份 + SSO**：正确但重，违 ADR 0005 与 pilot 阶段；故拆成 Step 2 推迟。
4. **细到 per-route capability / ABAC**：业界建议留到出现真实冲突需求再上（WorkOS：多数租户从不需要自定义角色）；当前粗粒度内置角色足够，否决。
5. **内容读取保留在审计角色 + 仅靠审计日志事后追**：事后追 ≠ 事前最小权限，过不了 break-glass 合规预期；否决，改 D-PRIV 事前授权。

## 5. 同步动作（批准后）

- **Step 1（独立 session 实施，见配套 handoff）**：
  - `admin_auth.rs`：功能轴加 `Finance` 档；授权语义从"纯单调 ≥"扩到支持平行能力；内容读取改独立授权。
  - `app.rs`：`/admin/{usage,cost,reconcile,budgets}` 归财务档；`/admin/audit` 留审计档；`/admin/retention/*` 内容读取（search/record/replay）从 auditor 子 Router 摘出，挂独立 break-glass 门。
  - config：加 `FFLOCORE_ADMIN_TOKEN_FINANCE`（+ 内容读取临时授权机制）。
  - 测试矩阵：财务可读钱不可读内容 / 审计可读日志不可读钱 / 内容读取无授权 →403 / break-glass 授权后放行且落审计。
  - `soc2-control-mapping.md` §3 G3 + CC6.7 行回链本 ADR。
- **Step 2**：另开 ADR（租户身份层）。

## 6. 待决策点（实现时拍）

- **D-A**：财务与审计是"平行平行档"还是"在某个公共只读基线上叠能力"？（影响 `authorize_at_least` 是否要改为 capability-based）
- **D-B**：内容读取 break-glass 的最小形态——Step 1 先用「独立的一次性 / 短时 content-read token」，还是直接做「审批 + TTL + 自动回收」全流程？（默认推荐 Step 1 先最小形态，全流程随 Step 2 租户层补）
- **D-C**：Step 2 归属轴身份来源——org 作用域 bearer token（轻）vs 客户登录/SSO（重，对接 console 自助）。
- **D-D**：平台超管是否保留一个「全平台汇总财务视图」（看跨租户总账，但仍不看内容）。

## 相关文档
- [`0009-admin-rbac-role-model.md`](0009-admin-rbac-role-model.md)（前置）｜[`soc2-control-mapping.md`](../soc2-control-mapping.md) §3 G3｜[`security-governance.md`](../security-governance.md)（角色职责对齐）
- 实现落点：`crates/fflocore-gateway/src/{admin_auth.rs,app.rs}`、`crates/fflocore-config/src/lib.rs`
- 调研来源：memory [[session-2026-06-13-rbac-research]]
