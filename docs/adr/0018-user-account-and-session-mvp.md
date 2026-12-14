# ADR 0018 — Step 3：自然人 User 元数据（关联到现有凭证，零登录/零 session）

> 版本：v0.2｜2026-06-18｜**状态：Draft / Parked（2026-06-18 用户拍板：先不实施；Step 3.x 另开 ADR 启动时再拾）**
> 对应控制：SOC2 **CC6.1**（自然人级身份与最小权限）、**CC6.3**（职责分离：超管 ≠ 客户老板）、**CC6.7 / GDPR**（自然人邮箱 PII 保护 + 留痕）。
> 前置：[`0015-tenancy-attribution-axis-org-scoped-admin-credentials.md`](0015-tenancy-attribution-axis-org-scoped-admin-credentials.md)（本 ADR 是其 Step 3 的**最小切片**——0015 §3「Step 3 再议」明示占位，本 ADR 取最轻落地：「人到 actor 留痕」即可，登录/session 留后续独立 ADR）、[`0014-rbac-tenant-platform-axis-and-finance-role.md`](0014-rbac-tenant-platform-axis-and-finance-role.md)、[`0009-admin-rbac-role-model.md`](0009-admin-rbac-role-model.md)。
> 不做：密码登录、cookie session、CSRF 闸、邀请 UI、SSO、MFA、首次登录改密、reset 流程。**这些全部留 Step 3.1+ 独立 ADR**。
> 调研：见 `session-2026-06-18-step3-research`（memory，本会话附件）。

## 1. 背景（Context）

0015 落地了归属轴（org 作用域管理凭证 `mk_…`），把"客户公司自助"建起来，但**故意把"自然人"推迟到 Step 3**（0015 D5 末尾 + §3「Step 3 再议」）。当前 actor 实为：
- 平台 5 角色 = env token（常量时比较、零 DB、never expires；`admin_auth.rs:218-250`）。
- 租户 4 角色 = DB 凭证 `mk_…`（仅存 hash，签发返一次；绑 `(org_id, role, label)`）。
- 「一个人同时是平台超管和某租户 Owner」= **两把独立 token**，不是同一人。
- audit actor = `tenant:<org>:<role>:<label>`（租户凭证）或 `<admin_actor>:<role>`（平台 token）——**记不到"哪个自然人"**，只能记到「哪个凭证的哪个标签」。

**因此当前一条硬伤**：客户合规团队追责只能追到「某租户某 label 凭证」，无法追责到「张三是哪个凭证的持有人」（即便 0015 已细化到凭证 label，label 仍是机读标签非人名）。

**本 ADR 范围**（v0.2 收缩后）：(a) 引入「自然人 User」一等公民表 + 成员关系表，(b) 现有 `mk_…` 凭证 + 审计 actor 可选挂 user_id 元数据，(c) email 列加密（PII 保护），(d) 控制台「关联 user 到凭证」管理入口。

**本 ADR 不做**（留 Step 3.1+）：(a) 登录/密码/reset/邀请 UI/session/CSRF/SSO/MFA。**这两条线解耦开干**：本 ADR 解决"人到 actor 留痕"；Step 3.1 解决"自然人如何认证"。

### 1.1 现成可复用资产（Evidence）

| 资产 | 位置 | 复用点 |
|---|---|---|
| `OrgAdminCredential` 表 | `pantheon-tenancy/src/model.rs:78-88` | 加 `owner_user_id UUID NULL FK → user(id)` 可选关联；零破坏现有数据 |
| `audit_log` append-only 表 | `migrations/0005_audit_appendonly.sql` + `0006_audit_no_truncate.sql` | `actor` 列扩长 + 新增 `user_id UUID NULL` 列（向后兼容） |
| OrgScope OrgScope CRUD 范式 | `pantheon-tenancy` store | membership 表用同款 OrgScope 隔离（user 跨 org 须显式 union） |
| audit actor 拼串 | `admin.rs::audit_admin_action` | 升级为三态（平台 env / 租户 mk 无 user / user 优先） |

## 2. 决策（Decision）

### D1 — 「自然人 User」一等公民 + (user, org) 成员关系表

```
user(id UUID PK, email_encrypted BYTEA, email_hash TEXT UNIQUE, display_name TEXT, status TEXT, created_at, last_login_at NULL, …)
membership(id, user_id FK, org_id, role TEXT CHECK IN ('auditor','finance','operator','owner'), status TEXT, granted_by_user_id NULL, granted_at, revoked_at NULL, UNIQUE(user_id, org_id))
```

- **user 跨 org 可绑定多角色**：1 user ↔ N membership ↔ N org（数据模型允许，**但本 ADR 不引「登录后切 org」**——登录本身就不做）。
- **email**：
  - 邮箱是 PII → 列加密（D-PRIV §5）。
  - 唯一性查 = `email_hash = SHA-256(lower(trim(email)))`，单独列 + UNIQUE 索引；密文本身无索引。
  - `status ∈ {active, disabled}`（无 locked——失败计数要登录才需要，本 ADR 不做登录故不需要）。
- **membership.role** = 4 档租户角色（`auditor|finance|operator|owner`；**不含 superadmin**——平台超管走 env token 独立通道，不进 user 表）。
- **membership.status** ∈ `{active, revoked}`。
- **「我方运营方」单一**：user 表**不**带 `platform_id` 维度；多运营方 ABAC 留 Step 3.x。
- **membership 关系来源**（拍板）：
  - 由「Owner 关联 user 到凭证」动作触发：Owner 选 user + role → 创建 membership + 把 `OrgAdminCredential.owner_user_id` 填上（**单动作完成**）。
  - 也可独立「只挂 membership 不挂凭证」（user 仅作为元数据存在，不一定立即签凭证）。
  - **不做「主动邀请」**（D4 邀请 UI 留 Step 3.1）。

### D2 — 现有 `mk_…` 凭证可选关联 user（最小摩擦）

- `OrgAdminCredential` 加 `owner_user_id UUID NULL FK → user(id)`（**不 NOT NULL**——历史凭证零回归）。
- 关联语义：
  - `owner_user_id` 填 → actor 升级为 `user:<id>:<email>`（D5 优先）。
  - `owner_user_id` 空 → actor 仍为 `tenant:<org>:<role>:<label>`（不变）。
- 控制台入口（Owner/平台超管）：
  - 列本 org 凭证时，每行「持有人」列：已挂 user 显 email+display_name；未挂显「未关联」+ 「关联 user」按钮。
  - 「关联 user」= 单表单：选已有 user（按 email 查重）或「新建 user」（填 email+display_name）→ 落 user 行（如新建）+ membership + 凭证 `owner_user_id` 更新，**一气呵成**。
  - 「解除关联」按钮：清 `owner_user_id`（user/membership 行保留——user 仍可被其他凭证关联）。
- 平台超管跨租户可关联（同 bootstrap 签发权限），Owner 仅本 org（F45 同源）。

### D3 — audit actor 三态升级（最小代价闭合「人到 actor 留痕」）

- 现有 audit_log：
  - `actor` 列扩长到 `VARCHAR(256)`（当前长度视现状定，**若已够**则不动；如需扩则一并 ALTER）。
  - 新增 `user_id UUID NULL` 列（向后兼容：旧行 NULL）。
- 拼串规则（handler 层统一函数 `audit_actor_for(principal)`）：
  - 平台 env token → `<admin_actor>:<role>`（不变）。
  - 租户 mk 凭证 `owner_user_id` 非空 → `user:<id>:<email>`（**新，优先**）。
  - 租户 mk 凭证 `owner_user_id` 空 → `tenant:<org>:<role>:<label>`（不变，回退）。
- 既有 `audit_admin_action` / `audit_org_action` / `store audit_in_tx` 三套写法（见 memory [[audit-global-vs-org-scope-gap]]）**不动调用点**，仅改其内部 actor 串生成 → 升级到三态函数。**零调用点回归**。
- **`/admin/me` 升级**：返 `MeResponse { scope, role, org_id, label, user_id?, user_email?, capabilities, actor }`——user 身份时填 `user_id/user_email`（其他身份不填）。
- **break-glass 审批 actor**（0015 D6）：从 `tenant:<org>:owner:<label>` 升级为 `user:<id>:<email>`（owner 凭证已挂 user 时），未挂回退 label。**修一处串生成函数即可**，无审批流改动。

### D-PRIV — email 列加密

- email 是 PII（GDPR Art. 4(1)），**列级加密**。
- **选型**（待 3.0a 开工时二次拍板）：
  - **方案 A：app 端 AES-GCM-256**（推荐）——密钥从 env `PANTHEON_USER_EMAIL_KEY`（base64，32B）读；user_crypto 模块封 `encrypt/decrypt`；tenant store 加 `email_encrypted BYTEA`。**无外部依赖**、可控、**密钥泄露影响面 = 全部 email 解密**（env 管控）。
  - **方案 B：pgsodium**——列级透明加密；解密对 app 透明，索引**必须**用 deterministic 加密或 hash 旁路；引入 pgcrypto/pgsodium 扩展依赖，部署时需 superuser 装扩展。
- **默认推 A**：实现量小、依赖零、与 ADR 0005「不过度工程」一致；密钥轮换 = 双写期 + 重加密脚本（留 3.x）。
- **hash 用于唯一性/索引**：`email_hash = SHA-256(lower(trim(email)))` 单独列 + UNIQUE 索引；恢复 email 须解 `email_encrypted`。
- **audit log / API 响应**：除 user 自查（`/admin/me` 返 `user_email` OK）外，其他接口返 email 一律 `***@***.tld` 掩码（与 0015 me 接口一致处理，**新加掩码规则**）。

### D-鉴权闸改造

- **零改造**。`admin_authz` / `AdminCredentialResolver` / `OrgScope` **完全不动**——本 ADR 不引新认证路径，user 仅为元数据层。
- `/admin/me` 升级是**纯序列化层**加字段（`user_id?` / `user_email?` 来自 `me` 查询时关联 `OrgAdminCredential.owner_user_id`）。
- actor 升级是**纯拼串函数改造**，调用点不动。
- 唯一新增的 HTTP 端点 = 「关联 user 到凭证 / 解除关联 / 列 user」一组（见 §3 3.0a 切片），全部走既有 `admin_authz`（TenantScoped + `ManageOrgCredentials` 能力门）。

## 3. 分期（Phasing）—— 最小切片

- **3.0a · Schema + 关联闸 + actor 升级**（一次性 PR）：
  1. `migrations/0014_users.sql`：user / membership 两表 + `OrgAdminCredential.owner_user_id` 列（nullable FK）；CHECK 约束；email_hash UNIQUE 索引。
  2. `pantheon-tenancy/src/{model,store}.rs`：User / Membership model + OrgScope CRUD（user 全局唯一、membership OrgScope 隔离）。
  3. `pantheon-gateway/src/user_crypto.rs`（新）：AES-GCM-256 encrypt/decrypt 纯函数 + 启动期校验 env key（32B 强校验，缺/坏 → fail-fast）。
  4. `pantheon-gateway/src/admin.rs`：新增 4 端点（`GET /admin/users` 按 email 查 / `POST /admin/tenants/{org}/credentials/{cred}/associate-user` body `{user_id, role}` 关联 + 创建 membership / `POST .../disassociate-user` 解除 + 隐式「创建 user」端点 `POST /admin/users` body `{email, display_name}` 平台超管）；均走 `TenantScoped` + `ManageOrgCredentials` 闸。
  5. `pantheon-gateway/src/audit.rs`：抽 `actor_for(principal, ctx)` 纯函数 → 三态生成；`audit_admin_action` / `audit_org_action` / `audit_in_tx` 全部改用；`audit_log` 表加 `user_id UUID NULL` 列 + `actor` 长度扩。
  6. `admin.rs::get_me`：返 `user_id?` / `user_email?`（来自凭证 `owner_user_id` 反查 + decrypt）。
  7. `admin.rs::break_glass`（0015 D6）：审批 actor 走新 `actor_for`（自动升级）。
  8. console `console/src/views/OrgCredentials.tsx`：每行「持有人」列 + 「关联 user」「解除关联」「新建 user」弹层；按 `ManageOrgCredentials` 闸显隐。
  9. console `console/src/api/client.ts`：4 个新 API 封装。
  10. 单测：user_crypto 单元 + actor_for 矩阵 18 例（3 凭证态 × 3 串形态 × 2 鉴权形态）+ 4 端点 鉴权矩阵 + get_me 升级 + break_glass actor 升级。
  11. 真机端到端：建 user → 关联 owner 凭证 → actor 升级 `user:…` → 解除关联 → actor 回退 `tenant:…` → 列 user 边界 → 跨 org 403 → email 加密落盘 `SELECT email_encrypted FROM "user"` 是 bytea。
- **3.0b · 文档 + ADR 收口**：`docs/usage-manual.md` 新增「持有人关联」章节、`soc2-control-mapping.md` §3 G3 回链本 ADR、0015 §6「待决策点」清账（Step 3 元数据部分已结）、CLAUDE.md 项目阶段号更新。

## 4. 备选方案（Alternatives Considered）

1. **不引 user 表、维持现状**：「人到 actor 留痕」硬伤继续；客户合规团队无法追责到自然人；否决。
2. **一步到位上完整登录/session/SSO**：正确但重（认证框架 / 会话 / 控制台登录流 / 邀请 / SSO 集成），违 ADR 0005 与 pilot 节奏；用户已明确"先不开发密码登录"；走 Step 3.1 独立 ADR。
3. **服务账号与 User 合一**：服务账号无邮箱无密码、不走邀请；本 ADR 也不做服务账号（不在范围）；留 Step 3.x。
4. **MFA / 2FA**：本 ADR 不引（无登录 = 无 MFA 必要）；超管仍是 env token 独立通道。
5. **pgsodium 加密**：依赖外部扩展、部署时需 superuser 装 pgcrypto；与 ADR 0005「不过度工程」不符；本 ADR 默认 A。
6. **关联 UI 走 Modal 表单 vs 单独页**：本 ADR 走 Modal（凭证行内联编辑，UX 紧凑）；单页「人员管理」留 Step 3.1（登录后会有「我的人」「我的设备」场景才需要）。
7. **「同 user 可切 org」**：本 ADR 不做——1 active org per session 不适用本场景（无 session）；Step 3.1 再说。
8. **break-glass 审批 actor 强升级（owner 未挂 user 时拒绝审批）**：过严、与 0015「未挂 user 时回退 label」不符；本 ADR 走温和升级（能升级就升级、不能回退）。
9. **审计 actor 升级时改 audit_log 表结构改大（如加 `user_id` 索引）**：本 ADR 最小动 = 加 nullable 列 + 不加索引（按需加，量小时不急）；如审计查 user_id 频繁再做。

## 5. 后果（Consequences）

**正面**
- 闭合 0015 §3「Step 3 再议」中"人到 actor 留痕"硬伤；客户合规团队可追责到自然人。
- email PII 列加密（CC6.7/GDPR）。
- 极小回归面：鉴权闸 / `mk_…` 凭证 / 现有 audit 调用点 **零改动**。
- 为 Step 3.1 登录/session 留好 schema 桩（user/membership 表已就位，关联闸成熟）。

**负面 / 缓解**
- 引入 user / membership 两表 + email 加密模块 = **轻量改造**（< 一周）。
- 关联 UI 需 Owner 主动操作才能生效（不能「自动追溯」）——这是 v0.2 收缩后的代价；Step 3.1 引登录/邀请时把"创建 user 自动化"补齐。
- 邮箱列加密 = 「按 email 前缀搜」「按 domain 聚合」失效——本仓不需要（关联按精确 email + 唯一 hash 索引），可接受。
- 历史 `mk_…` 凭证 `owner_user_id` 全空 = 行为不变（actor 仍 `tenant:…`）；需要客户合规主动迁。

**中立**
- 登录 / session / CSRF / 邀请 UI / SSO / MFA / 首次登录改密 / reset 流程 — 全部留 Step 3.1+ 独立 ADR。
- 服务账号独立 `service_account` 表留 Step 3.x。
- 多运营方 ABAC / platform_id 留 Step 3.x。

## 6. 待决策点 → **拍板记录（2026-06-18，本会话 v0.2）**

- **D-范围**：✅ **v0.2 收缩**——只上 user 表 + 关联元数据 + actor 升级，**不做登录/session/CSRF/邀请 UI/SSO/MFA**。理由 = 用户 2026-06-18 拍板"先不开发密码登录"。
- **D-存储（D1）**：✅ **新表 user + membership**（两表），非扩 mk 表。理由见 §4 备选 1。
- **D-凭证关联（D2）**：✅ **`OrgAdminCredential.owner_user_id` nullable FK**，不强制绑；行为变更 = 仅 audit actor 串从 `tenant:…` 升级为 `user:…`。
- **D-关联发起人（D2）**：✅ **仅 Owner + 平台超管**（`ManageOrgCredentials` 能力门）；Owner 仅本 org（F45 同源）。
- **D-关联操作（D2）**：✅ **单表单** = 选已有 user（按 email 查重）或新建 user → 一气呵成落 user + membership + 凭证 `owner_user_id`。**不做独立「只挂 membership 不挂凭证」**（避免孤立 user 不可见）。
- **D-解除关联（D2）**：✅ **仅清 `owner_user_id`**，user/membership 行保留（user 可被其他凭证再关联）。
- **D-actor 升级（D3）**：✅ **三态并存**（平台 env / 租户 mk 无 user / user 优先），audit_log 加 `user_id` 列 nullable 向后兼容；旧行 actor 串不变。
- **D-break-glass 审批 actor（D3）**：✅ **温和升级**（owner 凭证已挂 user 时 `user:…`、未挂回退 label）。
- **D-/admin/me 升级（D3）**：✅ **加 `user_id?` / `user_email?` 字段**，user 身份时填、其他身份不填；前端只读不改。
- **D-鉴权闸改造**：✅ **零改造**。
- **D-PRIV 加密（D-PRIV）**：⏸ **默认推 A（app 端 AES-GCM-256，env 持钥）**，3.0a 开工时二次拍板。
- **D-membership 关系来源**：✅ **不引「主动邀请」**（D4 邀请 UI 留 Step 3.1），关联由 Owner/平台超管在控制台手动发起。
- **D-org 切换**：✅ **不适用**（无 session = 无「切 org」概念）；Step 3.1 再说。
- **D-平台超管与 user**：✅ **解耦**——平台超管仍是 env token 独立通道，不进 user 表。
- **D-服务账号**：✅ **独立 `service_account` 表，留 Step 3.x**，本 ADR 不引。
- **D-API 兼容**：✅ **既有所有端点行为不变**（除 actor 串可能升级、me 接口多两字段）；既有 `mk_…` 凭证 / Bearer admin token 完全保留。

## 相关文档

- [`0015-tenancy-attribution-axis-org-scoped-admin-credentials.md`](0015-tenancy-attribution-axis-org-scoped-admin-credentials.md)（前置 Step 2）｜[`0014-rbac-tenant-platform-axis-and-finance-role.md`](0014-rbac-tenant-platform-axis-and-finance-role.md)（前置 Step 1）｜[`0009-admin-rbac-role-model.md`](0009-admin-rbac-role-model.md)（功能轴基线）
- [`soc2-control-mapping.md`](../soc2-control-mapping.md) §3 G3
- 实现落点：`crates/pantheon-tenancy/{migrations/0014_users.sql, src/{model,store}.rs}`、`crates/pantheon-gateway/src/{user_crypto,admin,audit}.rs`、`console/src/{views/OrgCredentials.tsx, api/client.ts}`
- 调研：memory `session-2026-06-18-step3-research`（本会话附件，继承自 handoff 摸底报告）
- Step 3.1+ 留待独立 ADR：登录 / session / CSRF / 邀请 / SSO / MFA / 首次登录改密 / reset
