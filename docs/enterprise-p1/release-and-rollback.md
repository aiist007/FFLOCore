# 企业 P1 发布与回退说明（W9）

- 日期：2026-10-07。状态：**v1**（契约已冻结，本文与 [契约](../enterprise-p1-contract-v1.md) 同步走 revision 前进）。
- 适用：企业 P1 四端点 + 三迁移（0018 org_join_code / 0019 org_profile / 0020 audit_external_event）+ console 接入码/策略档案 UI 的部署、升级、回退。

## 1. 版本矩阵

| 服务端能力 | 引入 | 最低桌面侧 | 备注 |
|---|---|---|---|
| whoami + ops 鉴权回落 + 旧 sandbox snake_case 别名 | phase-a | 现网发送器零改动 | C1 已接 whoami |
| usage since/until + project_id 回显 | phase-a | 可选采纳 | 不传参数行为不变 |
| join code 兑换 + 档案 revision 头 | stage-b（0018/0019） | FFLODSH C2（`codex/enterprise-p1-c2c3-interfaces`） | 兑换限流全局+来源 IP |
| audit/events@1 摄取 | stage-b（0020） | FFLODSH C3（同上） | **档案不下发 events@1 直到 §4 门禁满足** |
| console 接入码/策略档案 UI | W8 | — | 随 dist 热部署 |

**迁移编号为最终**：合入时 origin/main 无其它 0018+ 迁移（已核对），0018–0020 即正式编号；此后新增迁移从 0021 起。

## 2. 部署步骤（升级）

1. 从合入 main 的代码构建 release（`CARGO_TARGET_DIR=~/.cargo-target cargo build --release -p fflocore-gateway`）。
2. 试点部署 `.env` 配 **`FFLOCORE_EXTERNAL_ORIGIN=https://pantheon.fflo.ai:8888`**（2026-10-07 J 拍板）——join 兑换响应的 `profile.url` 由此生成；未配回 `null`（桌面以自身接入 origin 兜底，不算故障）。
3. 启动网关：迁移 0018–0020 **启动期自动应用**（幂等；`/readyz` 的 `db_migrations: applied` 即成功）。**验证覆盖**：空库全量迁移已用临时 PG（testcontainers）实跑通过；既有库升级在 dev 栈真机验证过。
4. console dist 构建后热部署（`rsync -a --delete $WT/console/dist/ $MAIN/console/dist/`，ServeDir 按请求读盘免重启）。
5. 管理员在控制台「接入码」卡片签发试点接入码 → 桌面 C2 流程兑换（vault → profile → org.json，提交点顺序两侧契约锁定）。

## 3. 回退步骤（顺序不能反）

> **铁律：先把档案降回旧模式、再降程序。** 反向顺序会让旧程序读到新档案（旧客户端收到 `events@1` 段会整段拒收 audit 配置）。

1. **降档案**：admin `PUT /admin/tenants/{org}/profile` 把 `audit` 段改回 `payload=sandbox-denied@1` + 旧 endpoint + `chainIdentity=none`（或整段删除 audit 回默认态），`expected_revision` 带当前值 → revision 前进。桌面每趟重取设置，即时生效、无需重启客户端。
2. **降程序**：换回旧 release 二进制重启。**迁移不回滚**（无 down migration）：
   - `org_join_code` / `org_profile` 留存无害（旧程序不读这两张表）；
   - `audit_external_event` 为 append-only 审计史，**必须留存**（见 §5）。
3. 旧程序期间新端点自然消失（404），桌面 C2/C3 功能降级但不崩（兑换/上报走旧路径或明确报「网关版本过旧」）。

## 4. events@1 档案下发门禁（最后一步，谁都不抢跑）

服务端摄取已就绪 ≠ 档案已切换。下发前提**全部满足**后，由管理员 `PUT /admin/tenants/{org}/profile`（`payload=events@1`，`chainIdentity` 按试点定 none/seq-hash@1）发布：

- [ ] FFLODSH C3 全链完成（已落地，待联调回执）；
- [ ] C4 金样本互投回执（TS 实发 → Rust 真路由 → PG 行 → ACK → 水位）；
- [ ] 试点 org 的**全部活跃客户端**已升级到支持 events@1 的版本（一份共享档案无法按客户端降级），或使用独立试点 org；
- [ ] 回退预案演练一遍（§3 步骤 1 可独立执行）。

## 5. 已拍板决议（2026-10-07，J）

1. **`audit_external_event` 保留策略：永久保留 + 访问最小化。** 与 `audit_log` 同纪律——append-only 不清理、不实现 TTL（写入侧 UPDATE/DELETE/TRUNCATE 触发器即护栏）；访问仅限运维 SQL、沿既有授权边界，不新增 admin 读端点。**内容最小化提示**：`payload.detail`/`target` 类字段可能含文件路径或 `remote:host:port`，属审计事实的最小投影；若将来引入清理/TTL，必须连带修订 0020 的 append-only 触发器（专用豁免通道），另立工作项，本批不做。
2. **`FFLOCORE_EXTERNAL_ORIGIN=https://pantheon.fflo.ai:8888`**（见 §2 步骤 2）。
3. **契约冻结 v1**：后续形状修改走 revision 前进。

## 6. 已知边界（发布文档如实声明）

- join 兑换限流为进程内存桶（全局 120/min + 来源 IP 20/min）：**多副本部署时限值 ≈ N×标称**（近似）；精确全局限流需 Redis 桶，另立工作项。
- `whoami`/`usage` 的 401 不能单独区分「未配库」和「无效 key」——排查按 [tenant-401-triage runbook](../runbooks/tenant-401-triage.md)。
- `vkey` 明文无找回路径：遗失只能停用 + 重签（同 runbook §3 结论 2）。
- **回退边界：回环 http 例外与 `events@1` 同在客户端同一批（FFLODSH #908）**（C4 场景 10 实测）。因此：
  - **正式部署（https）**：回退到 #908 之前版本 ⇒ 旧程序读 https 端点、走旧审计路径正常推 ⇒ **降级平稳**（这才是回退的目标形态）。场景 10 已实证「同二进制按档案选发送器、无需换程序」与「旧程序读到不认的形状时整段拒收但不崩」。
  - **dev 栈（http 回环）**：**不存在**「能推且不认 events@1」的中间版本 ⇒ 该环境测不出作业书预期的「旧程序继续用旧路径推」。要在 dev 验此，须给 dev 栈加 TLS（`isLoopbackHost` 例外的反面）或专门造只回退 events@1 的中间构建。**生产回退不受此限**（正式部署必为 https，回环例外不参与）。
  - 推论（写给试点）：**切 events@1 与切 https 端点应视为同一批能力**——任何回退演练都应在与生产同形态（https）的环境上做，或明确标注该条未在 dev 覆盖。
