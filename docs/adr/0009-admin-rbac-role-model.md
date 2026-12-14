# ADR 0009 — 控制面 RBAC 角色模型（admin 单 token → 多角色最小权限）

> 版本：v1.0｜2026-06-07｜**状态：Accepted（用户已拍三项核心决策：三级角色 / config-env per-role token / auditor 仅预留）**
> 对应控制：SOC2 **CC5 / CC6.3**（最小权限 + 角色分级访问控制）。落实 [`soc2-control-mapping.md`](../soc2-control-mapping.md) §3 **G3**。
> 关联：[`0005-production-deployment-topology.md`](0005-production-deployment-topology.md)（GA 不过度工程红线）。**编号**：task B 占 0008、本 ADR 用 0009。

## 1. 背景（Context）

控制面 `/admin/*` 现为**单 token fail-closed**（P2b.5，`admin_auth.rs`）：未配 `FFLOCORE_ADMIN_TOKEN` → 全拒 403；配了则 `Authorization: Bearer <token>` 与配置值**常量时比较**放行。当前 admin 面 4 条路由**全是 mutating**，且**同一 token 可做全部动作**——包括 GDPR 被遗忘权删除（`DELETE /admin/retention/*`，强权、不可逆）与日常运维（`POST /admin/reload`、`POST /admin/providers`）混在同一权限级。

| 路由 | 动作 | 风险 |
|---|---|---|
| `POST /admin/providers` | 发现向导出接入草稿（不改活配置） | 低（只读探测 + 草稿） |
| `POST /admin/reload` | 用 `FFLOCORE_TZ_CONFIG` 重建内核热替换 | 中（影响路由，可逆） |
| `DELETE /admin/retention/{org}` | GDPR 按租户级联删 CH+S3 | **高（不可逆强权）** |
| `DELETE /admin/retention/{org}/{trace}` | GDPR 按 trace 删 | **高（不可逆）** |

**问题**：缺最小权限 / 职责分离——给运维一个能 reload 的 token，等于也给了它删全租户数据的能力。SOC2 G3 要求角色分级。`pilot-readiness.md` 标"私有化单 token 可接受、非阻断"，故本 ADR 是 **GA-tier 收敛**，不破坏单 token 向后兼容。

## 2. 决策（Decision）

### D1 — 角色模型：三级单调角色（auditor < operator < superadmin）

> **⏳ 待用户拍**（见文末"待决策点"）。以下为**推荐**。

- **auditor（只读审计员）**：最低权限。**当前 admin 面无只读端点** → auditor 现阶段**可鉴权但不授权任何现有路由**（保留角色、为未来只读视图预留）。见 D6。
- **operator（运维）**：`POST /admin/providers`、`POST /admin/reload`。日常运维，**不含** GDPR 强权。
- **superadmin（超管）**：全部，含 `DELETE /admin/retention/*`（GDPR 被遗忘权）。

角色**单调有序**（auditor ⊂ operator ⊂ superadmin）：高角色自动满足低角色路由的所需级别（superadmin 可 reload，operator 不能删）。每条路由声明**所需最低角色**，请求携带的 token 解析出角色 ≥ 所需则放行，否则 403。

### D2 — 存储方式：config/env token→role 映射（**不引入 DB**）

> **⏳ 待用户拍**（config vs DB）。以下为**推荐**。

沿用现状"admin 门与租户库无关、纯 env token"的设计——RBAC 仍是 config 层，**不建表、不查 PG、零 migration**：

- 每角色一个独立 env：`FFLOCORE_ADMIN_TOKEN_OPERATOR`、`FFLOCORE_ADMIN_TOKEN_SUPERADMIN`、（可选）`FFLOCORE_ADMIN_TOKEN_AUDITOR`。**每 token 不透明、无分隔符解析歧义**（优于单 env 逗号分隔 `role:token`——secret 可能含 `:`/`,`）。
- config 新增结构（如 `AdminTokens { auditor, operator, superadmin: Option<String> }`），各从对应 env `filter(非空)`，仿现有 `admin_token` 加载范式。

**备选 (b)（否决，除非用户要 admin 用户生命周期管理）**：DB-backed `admin_users(token_hash, role)` 表 + migration 0007 + 查库 + 哈希存储 + 撤销/轮换。更接近 GA 多租管理但偏重，违 ADR 0005"不过度工程"；私有化部署 env 注入足够。

### D3 — 向后兼容：旧 `FFLOCORE_ADMIN_TOKEN` = superadmin

保留 `FFLOCORE_ADMIN_TOKEN`：若设置且 `FFLOCORE_ADMIN_TOKEN_SUPERADMIN` 未设 → 旧 token 映射为 **superadmin**（现有单 token 部署升级后行为不变：原 token 仍能做全部动作）。两者都设则以显式 `_SUPERADMIN` 为准（或拒绝启动 fail-fast，见实现）。

### D4 — fail-closed 不变 + 常量时比较保留

- **无任何 admin token 配置**（三个 `_ROLE` env 与旧 `FFLOCORE_ADMIN_TOKEN` 全空）→ `/admin/*` **全拒 403**（零信任默认关，不变）。
- token 解析：presented token 对**每个已配 token** 做手写**常量时比较**（零新依赖，沿用 `constant_time_eq`），匹配到则取其角色。错 token / 无 Authorization → 401；角色不足 → 403。

### D5 — 路由分组承载角色（axum `route_layer` 隔离子 Router）

沿用现有"admin 路由独立子 Router + `route_layer`"模式（`route_layer` 作用于整个子 Router，挂主 Router 会误伤 `/v1`——实测教训已记在 `app.rs`）。按所需角色**分两个 admin 子 Router**：

- **operator-tier 子 Router**（providers + reload）→ 挂 require≥operator 中间件。
- **superadmin-tier 子 Router**（retention delete ×2）→ 挂 require≥superadmin 中间件。

两子 Router 各 `route_layer` 自己的角色门，再 `.merge` 入主 Router，共享同一 `AppState`。

### D6 — auditor 只读端点：本卡仅预留角色、不加新端点

auditor 现无可读对象（4 路由全 mutating；观测走独立 `/metrics` 无鉴权、审计在 DB）。**推荐本卡只在角色枚举里预留 auditor**（可配 token、可鉴权，但所有现存路由需 ≥operator 故 auditor 一律 403），**不新增** `GET /admin/*` 只读端点——保持手术范围最小。只读审计视图是干净的后续卡。

> **⏳ 待用户拍**：是否本卡顺手加一个最小只读端点（如 `GET /admin/audit/recent`）让 auditor 有实际用途？默认**否**（预留即可）。

## 3. 后果（Consequences）

**正面**
- 最小权限 + 职责分离：运维 token 无法执行 GDPR 不可逆删除；强权收敛到 superadmin。闭合 SOC2 §3 G3。
- 零 DB / 零 migration / 零新依赖；向后兼容单 token 部署无感升级。

**负面 / 缓解**
- 多 token 管理负担（运维需发多个 env）→ 私有化可只配 superadmin（退化为现状）；文档给清。
- 常量时比较改为"对多个候选逐一比较"：匹配即停会经 timing 泄露"命中第几个候选"（即命中哪个角色）——**角色非机密**，可接受；如要严格可对全部候选恒比较（实现注明取舍）。
- auditor 暂无端点 → 角色"空转"，但为未来留接口、不增当前面。

**中立**
- admin 仍不依赖租户库（与 P2b.5 设计一致）。

## 4. 备选方案（Alternatives Considered）

1. **维持单 token**（现状）：private 可接受但不满足 G3 角色分级；否决（本 ADR 即为补此）。
2. **DB-backed admin_users（D2 备选 b）**：过重，违 ADR 0005；私有化无需。
3. **单 env 逗号分隔 `role:token,...`**：分隔符与 secret 冲突风险；否决，改 per-role env（D2）。
4. **细到 per-route capability（非角色）**：灵活但复杂、配置爆炸；私有化三角色足够，否决。

## 5. 同步动作（批准后）

- config 加 `AdminTokens`（per-role env + 旧 token 兼容）；`state` 持有角色映射 + 角色感知 getter。
- `admin_auth.rs` 升级为角色感知中间件（参数化所需最低角色）；`app.rs` admin 路由分 operator/superadmin 两 tier 子 Router。
- 测试矩阵：角色 × 路由（operator 打删 →403、superadmin→放行、错 token→401、无 token→403 全拒、旧单 token=superadmin 向后兼容）。
- `soc2-control-mapping.md` §3 **G3 行**标"✅ 已落地"+ 回链本 ADR / `admin_auth.rs`。
- **不动** `pilot-readiness.md`（doc-sync 暂缓至 task B 后）。

## 决策结论（2026-06-07 用户拍板）

1. **角色集** = **三级 auditor/operator/superadmin**（auditor 预留、现阶段授权为空）。
2. **存储** = **config/env per-role token**（无 DB、无 migration、无新依赖；旧 `FFLOCORE_ADMIN_TOKEN`=superadmin 向后兼容）。
3. **auditor 只读端点** = 本卡**只预留角色、不加新端点**；只读审计视图留干净的后续卡。

## 相关文档
- [`soc2-control-mapping.md`](../soc2-control-mapping.md) §3 G3 ｜ [`security-governance.md`](../security-governance.md)（G1 角色职责，与本 RBAC 对齐）
- `crates/fflocore-gateway/src/{admin_auth.rs,app.rs}`、`crates/fflocore-config/src/lib.rs`（实现落点）
- task 卡：`/tmp/fflocore-task-S1-rbac.md`
