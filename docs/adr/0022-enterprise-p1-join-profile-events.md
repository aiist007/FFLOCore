# ADR 0022 — 企业 P1 阶段 B：join code / org profile / audit/events 服务端实施

> 版本：v0.1（**Accepted**——2026-10-06 J 拍板「按契约建议默认值签认开发」；桌面侧 C2/C3 对接确认仍待，故试点/档案切换门禁原样保留）｜2026-10-06
> 范围：契约 D3/D4/D5/D6 的服务端落地（迁移 0018–0020、admin 两组端点、v1 三端点、兑换限流、文档校验器）。**不含** C2/C3 桌面侧、W8 控制台 UI、events 档案切换。
> 决策者：J（用户）。提案：本文 + [契约 §3–§6](../enterprise-p1-contract-v1.md)。承接 [ADR 0021]（阶段 A ops 平面）、ADR 0004（沙箱审计摄取）、[计划 plan_enterprise-P1-fflodsh-20261006] v0.2。

---

## 1. 背景（Context）

阶段 A（whoami/鉴权回落/报文别名/usage 窗口/402 文案）与桌面 C1 完成后，按计划依赖图进入阶段 B：席位接入（W4 join code + W5 profile）与通用摄取首族（W6 audit/events）。计划原文的三处实现缺口（`create_virtual_key` 自行 commit 不可套外层事务；202 noop 不证明持久化；profile 正文白名单不含 revision/fetchedAt）在实现中逐条兑现。

## 2. 决策（Decision）

### 2.1 join code（D3/D4）

- **形状**：`jc_` + 64 lowerhex（复用 `generate_prefixed_secret("jc_")`，32 字节 CSPRNG）；id 为 `jcode_`+22×base62；库内只存 `hash_key(code)`；明文仅签发响应一次，列表出参结构体 `JoinCode` **不含 hash 列**（类型层面杜绝外泄）。
- **有效期**：整数秒 ∈ [3600, 7776000]，handler 拒越界；过期判定用服务端时钟（`expires_at > now()`）。
- **事务内兑换**（计划 W4 缺口修正）：`TenantStore::redeem_join_code` 单事务完成「条件消费 code（`used_at IS NULL AND revoked_at IS NULL AND expires_at > now()`）→ 插席位 vkey（`EXISTS` 层级守，白名单/层级全取自 code 行）→ `vkey.create` + `org.join.redeemed` 审计（actor=code id）」；**不走**自行 commit 的 `create_vkey`。并发双兑靠 UPDATE 行锁 + WHERE 重判（20 并发真 PG 测试：恰 1 成功）；任一失败整事务回滚、code 未消费（hash 撞唯一索引的注入式回滚测试）。
- **错误闭集**：malformed(400)/invalid(401)/revoked(403)/used(409)/expired(410)/backend(503)，判定序 revoked→used→expired 在 store 分类中固定；文案不回显输入 code。
- **限流**：`JoinRateLimiter` 固定 60s 窗（全局 120/min + 来源 IP 20/min，429+Retry-After）；IP 取 `ConnectInfo`（main.rs 补 `into_make_service_with_connect_info`），**不信任 X-Forwarded-For**；内存有界（per-IP 表 10k 上限 + 过期清扫）；多实例各持本地计数 ⇒ 限值仅为近似（红线已注明，精确全局限流需 Redis 桶另立工作项）。
- **响应**：200 + `Cache-Control: no-store`；`profile.url` 由 `FFLOCORE_EXTERNAL_ORIGIN` 生成（不信任 Host/X-Forwarded-Host），未配回 null。

### 2.2 org profile（D5）

- 正文 = `schemaVersion` + 可选 `memory/positions/audit`（顶层键集 ⊆ 此四键；服务端不生成 providers/org/seat——身份走 whoami/join）。校验器与客户端 `resolveOrgAuditPolicy` 逐条对齐：audit 六键闭集、endpoint 绝对 https 无 userinfo/query/fragment、`intervalSeconds`/`maxFactsPerRun` **服务端拒越界**（客户端才夹紧）、payload/chainIdentity 联动（sandbox-denied@1→none；events@1→none/seq-hash@1）、秘密前缀扫描（辅助面）。
- 版本传递：**正文不含 revision/fetchedAt**；必回响应头 `X-FFLO-Profile-Revision`（正整数，权威版本）。无自定义行 → 逻辑默认 revision=1 的 `{"schemaVersion":1}`（不入库）；首个自定义 PUT = 2，此后事务内 +1；`expected_revision` 乐观锁（不符 409 revision_conflict，报当前值）。
- 可复现序列化：document 存 JSONB，读侧统一 `document::text`（PG 正则形）⇒ 同 revision 逐字节相同（真 PG 断言）。
- admin PUT 频发竞争的并发首 PUT（两任务都带 expected=1）恰一成功、另一方 Conflict 报对手 revision（真 PG 断言）。

### 2.3 audit/events（D6）

- P1 仅 sandbox-denied 族；`envelopeVersion=events@1` + `chainIdentity ∈ {none, seq-hash@1}`；事件与载荷 `deny_unknown_fields` 闭集校验；seq ∈ [1, 2^53−1]、hash/prev 保留 `sha256:`+64lowerhex 原形；none 禁链字段（应用层 + DB CHECK「三列同有同无」双闸）；positionId/sessionId ≤256 char；payload canonical camelCase 重排 + 客户端串按 Unicode 标量截 64/64/1024（截断不拒）。
- **确认语义（对指导文 noop 要求的差异，已签认）**：仅持久化/去重完成后回 `202 {"accepted":N,"duplicates":K}`（N+K=输入条数，真 PG 断言）；摄取存储故障 503 且绝不携带 accepted——**不回成功 noop**。旧 `/v1/audit/sandbox` 202 noop 原样保留，两端口径不同是契约明文。
- 存储：`audit_external_event` 身份四列认证态快照 TEXT **不加 FK**（org 删除后审计史存活——真 PG 断言）；append-only 三闸（UPDATE/DELETE/TRUNCATE 触发器）实测皆拒；seq-hash 去重唯一索引 `(org_id,virtual_key_id,family,chain_seq,chain_hash)` + `ON CONFLICT DO NOTHING`（PG NULL 互异 ⇒ none 模式不去重——真 PG 断言）。
- 批量摄取为**单事务单语句**（unnest 列式绑定）；批量上限 ≤1000 条且 ≤1MiB（超限 413）；RPM 闸与旧 sandbox 同款（TPM 不连坐）。
- **切换门禁不变**：C3 完成且试点 org 全量客户端升级前，档案继续下发 sandbox-denied@1+none；admin PUT 可接受 events@1 值是为阶段 C 切换备位，不是切档信号。

### 2.4 权限与工程面

- 五条 admin 路由（join-codes ×3、profile ×2）按 **Operate 能力显式登记**于 `required_access`（穷尽性护栏测试表同步），TenantScoped 范围由既有 `tenants/{org}` 兜底覆盖；未登记路由保持 fail-closed 超管。
- `admin/enterprise.rs` / `ingress/enterprise.rs` 按域分文件；`EnterpriseError` 独立于 `IngressError`（契约闭集不与推理错误共享枚举面）；`From<IngressError>` 只映射鉴权三态（401/403/503）。
- 测试双层：离线 18 例（`tests/enterprise.rs`，mock TenantAdmin 脚本化）+ 触库 5 例（`tests/enterprise_db.rs`，需 `--features test-containers` 或 `FFLOCORE_TEST_DATABASE_URL`；并行测试的 migrate 竞争用进程内锁串行化）。

## 3. 影响与后果（Consequences）

- 迁移 0018–0020 编号按合入时重排；均无 down migration（0019/0020 删行即数据毁损，回退=停用端点保留表）。
- 丢响应恢复口径（契约 D4）依赖 `used_by_vkey_id` 历史关联（不加 FK、不随 vkey 停用清空）——运维先停用孤儿席位再重签 code。
- 桌面侧待办：C2（兑换→vault→profile 接线）、C3（events 发送器 + 整批 ACK 水位）；双方 C4 金样本联调以 `docs/enterprise-p1/fixtures/` 为唯一真源。
- 已知边界：join 限流多实例近似；audit_external_event 无 TTL（PG 外部审计不受 P3b CH TTL 管，发布前须按计划 §六 落访问人群/保留策略）。
