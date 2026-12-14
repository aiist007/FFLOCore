# ADR 0015 — 归属轴：org 作用域管理凭证（RBAC Step 2）

> 版本：v1.3｜2026-06-14｜**状态：Accepted（方向用户拍板「轻量 org 作用域 token」；Step 2a + 2b（后端 + whoami 前端）+ **2c 后端**（break-glass 内容读取审批 consent flow）已实现，见 §3 / §6 拍板记录；2c 控制台前端 + D-D 汇总财务待后续）**
> 对应控制：SOC2 **CC6.1**（租户作用域逻辑访问）、**CC6.3**（最小权限 / 职责分离）、**CC6.7 / GDPR**（内容访问受控 + 归因留痕）。延伸 [`soc2-control-mapping.md`](../soc2-control-mapping.md) §3 **G3**。
> 前置：[`0014-rbac-tenant-platform-axis-and-finance-role.md`](0014-rbac-tenant-platform-axis-and-finance-role.md)（本 ADR 是其 **Step 2**——0014 §5 D5 明确「归属轴另开 ADR」）、[`0009-admin-rbac-role-model.md`](0009-admin-rbac-role-model.md)（功能轴基线）、[`0005-production-deployment-topology.md`](0005-production-deployment-topology.md)（GA 不过度工程红线）。

## 1. 背景（Context）

ADR 0014 **Step 1**（已并 main `b0f5be0`/PR#164）落地了**功能轴**——能力表 RBAC（审计 / 财务 / 运维 / 超管 + 内容读取 break-glass）。但它刻意**没碰归属轴**，遗留三个结构性事实（均已在代码中核实）：

1. **所有管理凭证都是平台级全局 env token**：`admin_auth.rs` 的 `AdminTokens` 每角色一个 `FFLOCORE_ADMIN_TOKEN_*`，`role_for()` 不带 org 上下文。
2. **管理面的 org 全来自 URL 路径参数**：`app.rs` 的 admin handler 取 `Path(org)`，token 不带租户归属 → **任一 operator/superadmin token 可 CRUD 任意租户**（审计 **F45**，0014 §3 已记）。
3. **审计 actor 只记全局身份**：`admin.rs::audit_admin_action` 落 `<admin_actor>:<role>`（如 `ops-admin:superadmin`），**记不到「哪个客户公司的哪个凭证」**。

**因此「客户公司管理账户」目前不存在**——客户公司仅以**租户记录**（`organization`→`team`→`project`→`virtual_key`）形态存在，无任何登录 / admin 凭证绑定到单个 org。这正是 Step 2 要补的那条轴。

### 1.1 现成可复用的资产（Evidence）

数据面**早已有「凭证绑 org」**的成熟模型，Step 2 直接借它，避免另起炉灶：

| 资产 | 位置 | 复用点 |
|---|---|---|
| vkey → 租户上下文解析 | `auth.rs`：`VirtualKey`(明文) → SHA-256 `key_hash` → `TenantResolver::resolve` → `TenantContext{ org_id, … }` | **同一套「令牌解析出 org」**——管理凭证走同构路径，解析出 `(org_id, 功能角色)` 而非 inference 白名单 |
| moka TTL 热路径缓存 + 整清失效 | `auth.rs`：`DbTenantResolver`（按 `key_hash` 缓存，撤销靠整清零传播延迟） | 管理凭证低频，同款缓存 + 整清失效 |
| 行级隔离存取 | `fflocore-tenancy` `OrgScope`（每查询强制 `WHERE org_id`） | 租户凭证操作天然落在 OrgScope 内 |
| 一次性明文签发 + 仅存 hash + 吊销 | vkey 签发链（`tenant_admin::generate_vkey_id/secret` + `hash_key`） | 管理凭证签发 / 吊销直接照搬铸造原语 |

## 2. 决策（Decision）

### D1 — 管理面引入**两层凭证**：平台级（现有）+ 租户级（新）

```
                         解析出                     org 谓词
平台级(我方,env token)  → (功能角色, 无 org)        → 不强制(跨租户;我方运维语义)
租户级(客户,DB 凭证)    → (功能角色, org_id=X)      → 强制 Path org == X,否则 403  ← 修 F45
```

- **平台级**：沿用 0014 的 `FFLOCORE_ADMIN_TOKEN_{AUDITOR,FINANCE,OPERATOR,SUPERADMIN,CONTENT_READ}`，**跨租户**（我方运营方），行为不变。
- **租户级（新）**：DB 持久化、绑定 `(org_id, 功能角色)` 的管理凭证。客户公司用它登录控制台（粘 token），**只能操作自己 org**。

### D2 — 鉴权中间件 `admin_authz` 扩展为「先认凭证来源，再判能力 + org 谓词」

在 Step 1 的 `required_access(method, MatchedPath) → Access` 之上：
1. 解析 presented token：**先比平台 env token**（命中 → 平台主体，跨租户）；**平台未命中再查租户凭证存储**（命中 → 租户主体 `(org_id, role)`）；都不命中 → 401（或 break-glass，见 D6）。先平台后租户，省去平台 token 的一次 DB 往返。
2. 能力判定不变（`role.grants(capability)`，0014 能力表）。
3. **org 谓词**（修 F45）：租户主体对 `TenantScoped` 路由**强制** `principal.org_id == path {org}`，不符 → 403；平台主体不强制（跨租户）。
4. **平台基础设施 / 跨租户 / 强权 / 内容 / 签发租户凭证路由**仅平台凭证可达——租户凭证即便是「运维」也够不着。落地为 `route_scope(method, MatchedPath) → RouteScope{ PlatformOnly | TenantScoped | Shared }`，与 `required_access` 并列的第二张纯函数策略表。

### D3 — 复用 vkey 基础设施做租户凭证的存储 / 签发 / 吊销 / 缓存

- 凭证存 tenancy DB，仅存 `key_hash`（明文只签发时返一次，同 vkey）。
- **存储（拍板=新表）**：新表 `org_admin_credential(id, org_id, role, label, key_hash, disabled, …)`，干净隔离管理凭证与推理 vkey（vkey 表的 `team_id/project_id` NOT NULL FK、`allowed_models` 对管理凭证无意义）。库层 `CHECK (role IN ('auditor','finance','operator'))` 兜底拒越权角色。
- 解析器 `AdminCredentialResolver`（gateway `admin_cred.rs`）返回 `TenantPrincipal{org_id, role, label}`，与 `TenantResolver` **同 store、同 moka TTL 范式**并存；吊销凭证经 `invalidate_auth_cache_local`（与 vkey 缓存一并整清，复用跨副本广播）零传播延迟。

### D4 — 租户级新增 **Owner** 角色，兑现「客户公司自助」（**Step 2b**，本 ADR 仅奠基）

- 功能角色在租户侧复用 0014 三档（审计 / 财务 / 运维；**租户无 superadmin/平台强权**），**2b** 再加一个 **Tenant-Owner**（客户老板）：本 org 最高角色，**可为本 org 签发 / 吊销下级管理凭证**。
- **2a** 由**平台超管 bootstrap** 签发租户凭证（`POST /admin/tenants/{org}/admin-credentials`，route_scope=PlatformOnly）；**2b** 才把签发权下放给 Tenant-Owner（控制台租户登录态）。

### D5 — 审计 actor 记到**租户级**

- 租户凭证动作 → `actor = tenant:<org_id>:<role>:<label>`；平台动作 → `<admin_actor>:<role>`（沿用 0014）。兑现「哪个客户公司、哪个凭证干的」。中间件预算 actor 串、经 `Extension<AdminActor>` 注入 handler（不再在各 handler 据角色拼串）。
- **「具体到人」**（一个公司多人、每人一账户、审计记到自然人）需引入**用户**概念 → 留 **Step 3（登录 / SSO）**；轻量 token 模型下「凭证 = 账户」，actor 精到凭证标签即止。

### D6 — break-glass 内容读取在归属轴下（**Step 2c**）

- **2a**：留存内容读（retention search/record/replay）仍为**平台专属** break-glass（route_scope=PlatformOnly，租户够不着），D-PRIV 不破。
- **2c（定向用户拍板 = consent flow，本 PR 已实现）**：治 ADR §1.1 / D-PRIV 的「**平台裸看**」硬伤——**平台读某租户留存内容须该租户 Owner 同意**。平台运营（排障/支持）→ 发 break-glass 请求（`POST /admin/tenants/{org}/break-glass`，route_scope=PlatformOnly）→ 该租户 **Owner 审批**（`POST .../{id}/approve`，能力 `ApproveBreakGlass`=**仅 Owner**，平台含超管刻意够不着，防自我审批）→ 平台获一个 **TTL 限时、绑该 org 的内容读窗口**（默认 1h，夹 [1min, 24h]）。开 `FFLOCORE_BREAK_GLASS_CONTENT_APPROVAL` 后，平台读本 org 内容须该窗口 **active**（`admin_authz` content-read 闸前置查 `has_active_break_glass`），否则即便持 content-read token 也 **403**。**到期自动回收**=`expires_at` 惰性过期（active 判定不计过期行）+ 周期 reaper 标 `expired`（状态/审计干净）。**不发租户级 content-read 凭证**（content-read token 仍是平台 env token、不分发）——授权 = 「该 org 有 active 窗口」，避免分发新密钥；Step 3 引自然人后可细化「按请求者」。**默认关 = 现状**（2a 行为不变），开关后才闭合裸看。全程落审计（`break_glass.request|approve|deny|revoke`）。

## 3. 分期（Phasing，Step 2 内部）

- **2a · 后端归属轴骨架**（**本 PR 已实现**）：租户凭证存储（新表 `org_admin_credential`）+ `AdminCredentialResolver` + `admin_authz` 两层 + org 谓词强制（**修 F45**）+ 审计 actor 租户化（D5）+ 平台/租户能力细分（`route_scope`）+ **平台超管签发/列出/吊销**租户凭证端点。
- **2b · 客户自助**：
  - **后端（本 PR 已实现）**：Tenant-Owner 角色（D4）——本 org **最高权**=运维超集（结构写 / 留存档位 / 读财务+审计）+ 自助**签发 / 列出 / 吊销本 org 下级凭证**（`Capability::ManageOrgCredentials`，能力门只 Owner/平台超管够得着）。`route_scope` 把签发端点改 `TenantScoped` 让 Owner 经 org 谓词限本 org（平台超管仍跨租户 bootstrap）。**签发权细分（D-Owner 拍板）**：平台超管可签 auditor/finance/operator/**owner**（bootstrap 租户最高权）；租户 Owner **仅可签 / 吊下级**（不可签 / 吊 owner——防自我增生，owner 名额由平台超管掌控）。**routing 仍平台专属**（降本路由偏好恒属我方运维）。migration `0008` 放开库层 CHECK 纳入 owner。
  - **前端（本 PR 已实现）**：控制台「租户登录态」走 **whoami 身份自动识别**（D-控制台 拍板）——新增内省端点 `GET /admin/me`（route_scope=Shared / 能力 ReadCatalog，任一有效角色可读自己，回 `{scope, role, org_id, label, capabilities, actor}`；break-glass content-read token 非角色 → 401）。控制台保持**单 token 输入框**：粘 token → 调 `/admin/me` → 自动判**平台 vs 租户**：①导航按**真实能力**门控（取代旧「手选角色预览」下拉，旧下拉仅在 whoami 不可用/旧网关时回退）；②**租户身份锁定到本 org**（org-scoped 视图跳过平台专属的 `/admin/orgs`、固定到 `org_id`，平台专属页 models/routing/dataflow 隐藏）；③新增**「组织凭证」视图**——Owner 自助签发/列出/吊销本 org 下级凭证（调既有 `/admin/tenants/{org}/admin-credentials`，前端按 whoami 身份预过滤可签角色 = 与后端 `issuable_roles` 对齐：Owner 仅下级、平台超管含 owner）。**「多租户切换」按 1 token=1 org 模型不做**（租户凭证天然绑单一 org，平台运营仍走既有路径参数跨租户）。
- **2c · break-glass 内容读取审批（后端，本 PR 已实现）**：consent flow（D6）——新表 `break_glass_request`（migration `0009`）+ tenancy store（OrgScope CRUD：request/list/approve/deny/revoke + `has_active_break_glass` 授权查 + 全局 reaper `expire_stale_break_glass`）+ `TenantAdmin` 加 7 方法 + 5 端点（`POST|GET /admin/tenants/{org}/break-glass`、`POST .../{id}/{approve|deny}`、`DELETE .../{id}`）+ 新能力 `Capability::ApproveBreakGlass`（**唯一超管非超集**，仅 Owner，consent 须租户）+ `admin_authz` content-read 闸（开关后查 active 窗口）+ 周期 reaper（main 起，每 60s）+ config 闸 `FFLOCORE_BREAK_GLASS_CONTENT_APPROVAL`（默认关）。前端控制台（请求/审批 UI）+ 平台汇总财务视图（D-D）留后续。
- **2c · 可选（留后续）**：break-glass 控制台前端（平台发起 + Owner 审批 UI）；平台跨租户汇总财务视图（D-D，ADR 建议出现真实诉求再做）。
- **Step 3（再议）**：真用户账户 + 登录页 + 会话 + OIDC/SAML SSO（自然人级审计、密码 / 联合登录）。

## 4. 备选方案（Alternatives Considered）

1. **维持 Step 1（纯平台全局 token）+ 审计事后追**：不满足客户自助 / 最小权限按 org / F45 闭合；否决。
2. **一步到位上完整登录 / SSO**：正确但重（认证框架 / 会话 / 控制台登录流 / 用户目录），违 ADR 0005 与 pilot 节奏；推迟到 Step 3。
3. **per-route ABAC / 自定义角色**：业界建议留到出现真实冲突再上（WorkOS：多数租户从不需要自定义角色）；当前粗粒度内置角色 + 一条归属轴足够，否决。
4. **平台 token 也强制 org**（多运营方）：当前单运营方（我方）跨租户是刻意语义；留作 D-待决策点，不在 Step 2 默认范围。
5. **扩展 `virtual_key` 表加 scope/role 列**（vs 新表）：最小改动但撑大 vkey 语义、admin 行 team/project NOT NULL FK 要塞占位值、热路径解析要分流 scope；否决，取新表（见 §6 D-存储）。

## 5. 后果（Consequences）

**正面**
- 兑现「客户公司管理账户」奠基（2a 平台签发 → 2b 客户自助）；最小权限按 org（CC6.1/6.3）；**F45 闭合**（租户凭证强制 org 谓词）；审计可归因到租户（CC6.7）。
- 复用数据面成熟的「凭证绑 org」资产（D3），工程量级**中等**而非重写。

**负面 / 缓解**
- 引入租户凭证存储（DB schema + 签发 / 吊销 / 缓存）+ 鉴权中间件双层分支 + 控制台租户登录态（2b）。
- 「Operate」能力需细分平台 vs 租户（`route_scope`），否则租户运维会越权碰平台基础设施——**本 ADR 最易出错处，已逐路由核 + 矩阵单测 + fail-closed 默认 PlatformOnly**。
- `AppState` 加 `admin_cred_resolver`（同 `tenant_resolver` 范式，波及 ~19 构造点，同 0014 负面项）。

**中立**
- Step 2 依赖租户库（与数据面 vkey 同库、同连接池）；不引入会话 / SSO（那是 Step 3）。

## 6. 待决策点 → **拍板记录（2026-06-14，实现 2a 时定）**

- **D-存储（D3）**：✅ **新表 `org_admin_credential`**（非扩展 `virtual_key`）。理由见 §4 备选 5。
- **D-能力细分（D2.4）**：✅ **租户运维 = 本 org 结构写（team/project/vkey/budget）+ 留存档位 + 读财务/审计**；平台基础设施（providers / 全局+单租户 routing / credentials / reload / BYOK / GDPR 删除 / mining-optin / 跨租户 orgs 列表 / 建租户根 / break-glass 内容 / 签发租户凭证）**平台专属**。**`routing/{org}` 保守归平台专属**（租户自助调路由偏好留作 D-Owner 在 2b 再议）。
- **D-D**：✅ **推迟**（平台跨租户汇总财务视图非 2a；出现真实诉求再在 2c 加，避免过度工程）。
- **D-Owner 权界（2b，2026-06-14 用户拍板）**：✅ **运维超集 + 自管本 org 凭证**——Owner = 租户 operator 全部能力（结构写 / 留存档位 / 读财务+审计）+ `ManageOrgCredentials`（签发/列出/吊销本 org 凭证）。**routing/{org} 仍平台专属**（不放给 Owner；降本路由偏好恒属我方运维）。
- **D-Owner 签发权（2b，2026-06-14 用户拍板）**：✅ **仅下级**——Owner 只能签发/吊销 operator/finance/auditor，**不可签/吊 owner**（防自我增生 / 水平提权；owner 名额仍由平台超管 bootstrap）。执法在 gateway handler 签发白名单 + 吊销前角色守卫，库层 CHECK（migration 0008 纳入 owner）+ 能力表多重兜底。
- **D-控制台（2b 前端，2026-06-14 用户拍板）**：✅ **whoami 身份自动识别**（选项 A）——单 token 输入框 + 新增 `GET /admin/me` 内省，控制台据返回的 `{scope, role, org_id, capabilities}` 自动判平台/租户、锁定租户到本 org、按真实能力门控导航、Owner 见「组织凭证」自助面板。否决「显式平台/租户双登录入口」（更重、仍需 whoami）与「仅加 Owner 面板不识身份」（租户体验粗糙、易填错 org）。**「多租户切换」不做**（1 token=1 org，租户凭证天然绑单一 org）。
- **D-2c 定向（break-glass 定向，2026-06-14 用户拍板）**：✅ **平台读租户内容需租户审批（consent flow，选项 1）**——治「平台裸看」硬伤：平台运营发起请求 → 该租户 Owner 审批 → 平台获 TTL 限时、绑 org 的内容读窗口。否决「租户自助读本 org 内容（平台审批）」（选项 2，与硬伤动机相反）与「双向都做」（过度）。新能力 `ApproveBreakGlass` **仅 Owner**（consent 须来自租户，平台含超管刻意够不着、防自我审批）；强制走 config 闸 `FFLOCORE_BREAK_GLASS_CONTENT_APPROVAL`（默认关 = 现状，开后才闭合裸看，向后兼容）。
- **D-平台 token org 化**：留 **Step 3**（多运营方 ABAC，当前单运营方跨租户是刻意语义）。

## 相关文档
- [`0014-rbac-tenant-platform-axis-and-finance-role.md`](0014-rbac-tenant-platform-axis-and-finance-role.md)（Step 1，前置）｜[`0009-admin-rbac-role-model.md`](0009-admin-rbac-role-model.md)｜[`soc2-control-mapping.md`](../soc2-control-mapping.md) §3 G3
- 实现：`crates/fflocore-tenancy/migrations/{0007_org_admin_credential,0009_break_glass_request}.sql`、`crates/fflocore-tenancy/src/{model,store}.rs`、`crates/fflocore-gateway/src/{admin_cred,admin_auth,tenant_admin,state,admin,app,main}.rs`
