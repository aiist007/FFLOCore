# FFLOCore × FFLODSH 企业版 P1 接口契约 v1.2

- 状态：**v1 FROZEN（2026-10-07 冻结）；现行修订 v1.2（见文末修订记录）**。D1/D2/D7 已随 `codex/enterprise-p1-phase-a` 落地；**D3/D4/D5/D6 已随 `codex/enterprise-p1-stage-b` 按 §3–§6 的建议默认值实施**（2026-10-06 J 拍板），服务端已真机验收。桌面侧 C1 已合（claim 切 whoami）、**C2/C3 已随 FFLODSH `codex/enterprise-p1-c2c3-interfaces` 落地**（拍板记录见 §9）。冻结后任何对 §1–§8 形状的修改走 **revision 前进**（v1.1、v1.2…），不静默改；试点/发布门禁照 §6/§8 执行。
- 承接：[合作开发计划](../../artifacts/plan_enterprise-P1-fflodsh-20261006.md)（需求与工作项分解）、[ADR 0021](adr/0021-enterprise-p1-ops-plane-contract.md)（阶段 A 决策）、[ADR 0022](adr/0022-enterprise-p1-join-profile-events.md)（阶段 B 决策）、[发布与回退说明](enterprise-p1/release-and-rollback.md)（W9）。
- 共享金样本：[`docs/enterprise-p1/fixtures/`](enterprise-p1/fixtures/README.md)。**规则：报文形状以 fixture 为准，双侧测试引用同一份文件（C4 起），不在两仓各抄常量。**
- 基线：FFLOCore `codex/enterprise-p1-stage-b`（已变基 origin/main）；FFLODSH `codex/enterprise-p1-c2c3-interfaces`。

---

## 0. 已实现 / 提案 对照（防误读）

| 项 | 状态 | 位置 |
|---|---|---|
| D1 鉴权平面（x-api-key 优先 + 合法头回落） | **已实现** | `ingress::resolve_vkey_tenant`（ops 共用 helper） |
| D1 固定错误信封 `{"error":{message,type,code}}` | **已实现** | `ingress::ops_error_response` + `ingress::enterprise::EnterpriseError` |
| D2 `GET /v1/whoami` | **已实现** | `ingress::whoami`，路由 `/v1/whoami` |
| W2 旧 sandbox snake_case 输入别名 | **已实现** | `SandboxDenialReport` `#[serde(alias)]`；canonical 仍 camelCase |
| D7 `GET /v1/usage` since/until + project_id 回显 | **已实现** | `ingress::vkey_usage` |
| D7 402 文案（真配额耗尽含 `quota exceeded`；缺定价保留诊断） | **已实现** | `ingress::quota_exceeded_message` / `unpriced_block_message` |
| D3 join code 形状/寿命/错误闭集 | **已实现**（按建议默认值签认） | `POST/GET/DELETE /admin/tenants/{org}/join-codes` + `POST /v1/org/join`，迁移 0018 |
| D4 `POST /v1/org/join` 兑换与凭据传递 | **已实现**（按建议默认值签认） | `ingress::org_join`；事务内兑换 `TenantStore::redeem_join_code` |
| D5 `GET /v1/org/profile` + `X-FFLO-Profile-Revision` | **已实现**（按建议默认值签认） | `GET/PUT /admin/tenants/{org}/profile` + `GET /v1/org/profile`，迁移 0019 |
| D6 `POST /v1/audit/events`（仅 sandbox-denied@1） | **已实现**（确认语义按差异条款签认） | `ingress::audit_events`，迁移 0020；202=持久化确认 |

## 1. 鉴权与错误平面（D1，已实现）

### 1.1 ops 租户解析 helper

whoami / usage（后续 profile / events 沿用）经 `resolve_vkey_tenant`：

- 头序固定 **x-api-key → Bearer → x-goog-api-key**（`extract_credential(AuthScheme::ApiKey)`）。多头并存时**先命中的非空头胜**；该凭据无效即 401，**不换另一把继续试**。
- 空 header 值视作未带，回落继续。
- 不过模型白名单闸（ops 面≠模型调用）；停用 → 403。
- 回归矩阵（已测）：x-api-key 单头、双头同值、双头不同值（x-api-key 胜）、首选无效+备用有效（401 不重试）、空头、三合法头各自命中。

### 1.2 错误信封

- **新 v1 端点**（whoami 起）固定：

  ```json
  {"error": {"message": "…", "type": "…", "code": "…"}}
  ```

  `code` 闭集：`invalid_api_key`(401) / `forbidden`(403) / `rate_limit_exceeded`(429，带 `Retry-After`) / `backend_error`(5xx) / `invalid_request`(其余 4xx)。内部细节（SQL、凭据、上游错误）不进回包。
- **旧端点**（`/v1/usage`、`/v1/audit/sandbox`）信封保持 Anthropic 形状（`{"type":"error","error":{type,message}}`）不变；扩鉴权与别名不触信封。

### 1.3 端点错误平面（现状实测口径）

| 场景 | whoami | 旧 audit/sandbox | 旧 usage |
|---|---|---|---|
| 无租户 resolver（passthrough） | 401 | 202 noop | 401 |
| 配库但缺/无效凭据 | 401 | 401 | 401 |
| 停用 vkey | 403 | 403 | 403 |
| 身份解析后端故障 | 503 | 503 | 503 |
| 有身份但存储不可用 | 不适用 | 无 sink 202；写失败 500 | 无读侧 500 |

## 2. `GET /v1/whoami`（D2，已实现）

- 鉴权：§1.1。200 体恰四字段（金样本 `whoami-response.json`）：

  ```json
  {
    "org_id": "org-example",
    "virtual_key_id": "vk_example",
    "team_id": "team-example",
    "project_id": "project-example"
  }

  ```

- 全部取自认证态 `TenantContext`；不查用量账本、无白名单闸、无秘密字段、无分页。
- 桌面映射：`org_id → org.json.org.id`、`virtual_key_id → org.json.seat.id`；本机 ref 名沿用 `seat_vkey`，服务端不分配、不回显 ref。
- 边界：whoami 修复的是「身份查询依赖用量 reader」的耦合；未配租户库 / 部署错位 / 停用 key 的 401 是正确行为，不是本端点的缺陷。

## 3. join code（D3，提案——Q1 未签认）

- 明文 **`jc_` + 64 位小写 hex**（256-bit，67 字符）；库内只存 `hash_key(code)`，id 为不透明 `jcode_…`；明文仅签发响应回一次，列表接口永不回 code/hash。
- `expires_in` 整数秒 ∈ [3600, 7776000]；一次性消费与校验同事务；判定顺序 revoked→used→expired。
- 错误闭集（草案，供 fixture 化）：

  | HTTP | code | 语义 |
  |---|---|---|
  | 400 | join_code_malformed | 形状不符 |
  | 401 | join_code_invalid | 未命中 |
  | 403 | join_code_revoked | 已吊销 |
  | 409 | join_code_used | 已兑换 |
  | 410 | join_code_expired | 已过期 |
  | 503 | backend_error | 结果不可确认 |

## 4. `POST /v1/org/join`（D4，提案——Q2 未签认）

- x-api-key 携 code；不进 URL/查询串；200 回 `org / seat / profile` 三段（金样本 `org-join-response.json`，secret 位用假串占位）。响应 `Cache-Control: no-store`。
- 真 secret 为 `sk_`+64hex，只出现一次、只进宿主 vault；**绝不**入 org.json / org-profile.json / 日志 / 错误 / 审计。
- 兑换事务：锁定消费 code + 插 vkey + 记 `used_by_vkey_id` + 审计，整提交或整回滚；并发双兑、吊销竞争须真 PG 测试（W4 验收项）。
- 丢响应恢复：停用 `used_by_vkey_id` 孤儿席位 → 重签 code；仅吊销 code 不停用已签发 vkey。

## 5. `GET /v1/org/profile`（D5，提案）

- 正文 = 组织策略文档：`schemaVersion` + 可选 `memory/positions/audit`；**不含** `revision/fetchedAt/seatCredentialRef/providers`（客户端白名单精确键集 `schemaVersion,memory,positions,providers,audit,org,seat`，段可缺席，键集须为子集）。
- 版本传递：响应头 **`X-FFLO-Profile-Revision: <正整数>`** 必回；正文与 header 同一快照。逻辑默认档案 revision=1（`{"schemaVersion":1}`），首个自定义 PUT 从 2 起单调递增；本期不做 304/ETag。
- 默认档案无岗位白名单、无上报要求——**可读≠治理已生效**。

## 6. `POST /v1/audit/events`（D6，提案——确认语义未签认）

- P1 仅 sandbox-denied 族；`envelopeVersion: "events@1"` + `chainIdentity: none | seq-hash@1`；事件载荷 canonical camelCase（金样本 `audit-events-none.json` / `audit-events-seq-hash.json`）。
- 校验：闭集字段、未知键拒；none 禁 seq/hash/prev；seq-hash@1 三者必填、`sha256:` 前缀保留原形；payload 按 Unicode 标量截 64/64/1024；批次 ≤1000 条且 ≤1MiB；整批校验单事务。
- **确认语义（对指导文的差异，须双方签认）**：仅持久化/去重完成后回 `202 {"accepted":N,"duplicates":K}`（N+K=输入条数）；异常 503，**不回成功 noop**。旧 `/v1/audit/sandbox` 保持 202 noop 不变。
- 切换门禁：C3 完成前档案继续下发旧端点+`sandbox-denied@1`+none；新模式的发布须 org 全量客户端升级或独立试点 org。

## 7. usage 时间窗与 402（D7，已实现）

### 7.1 `GET /v1/usage` 查询参数

- `since` / `until`：RFC3339（建议 UTC `Z` 形；带偏移量须 `%2B` 编码，服务端 UTC 归一化）；半开区间 `[since, until)`。
- 两者**同时缺席**（或无 query）= 累计全量（既有行为）；**同时出现**才有效：`since < until` 且跨度 ≤ 92 天（7948800 秒，边界含）。
- 违例 400（Anthropic 信封 `invalid_request_error`）：单边窗口、同名参数重复、非法格式、倒序、超跨度。消息为固定文案、不回显输入值。未知 query 参数忽略。
- 响应增 `project_id`（取认证态）；filter 同时锁 org + virtual_key_id + project_id（纵深防御）。passthrough 401；无读侧 500。

### 7.2 402 文案（对齐桌面分类器）

桌面 `isQuotaExceededError`（dsh-llm 五正则）按**正文**分类 402。契约：

- 真配额耗尽（`Decision::Block`）：消息 `quota exceeded for {scope}: budget exhausted`——命中正则 `\bquota[\s_-]+exceeded\b` → QUOTA。HTTP 402 + `type: budget_exceeded` 不变。
- 缺定价拒绝（`Decision::BlockUnpriced`）：消息保持 `model {model} has no configured pricing; org has budgets (fail-closed)`——**不含**任何配额措辞，不得被映射为 QUOTA（有预算、只是不可计价）。
- 不新增三协议 402 枚举分支；信封枚举零变更。

## 8. 版本矩阵（C4 联调后定稿，2026-10-07）

| 服务端能力 | 最低客户端 | 备注 |
|---|---|---|
| whoami + ops 鉴权回落 + 旧 sandbox snake_case 别名 | FFLODSH 现网发送器**零改动可用** | C1 已接线 whoami；C4 场景 1 实证 |
| usage since/until + project_id 回显 | 可选采纳；不传参数行为不变 | 无客户端阻塞 |
| join code 兑换（`/v1/org/join`） | C2（`org-join-redeem` + 受控 vault 入口） | C4 场景 2/3/4 实证（真接入 / 错误闭集 5 类 / dry-run 零消费） |
| org profile（含 revision 头） | C2（档案读侧 + `writeOrgJoin`） | C4 场景 5 三态实证（白名单 / 空名单 / 缺段）；**families 用六族正本名（v1.2 勘误）** |
| events@1 摄取（`/v1/audit/events`） | C3（`upload-events` + 整批 ACK 校验） | C4 场景 7/8 实证（切档 / 整批确认 / 断网重推 N 递增）；**档案下发走 §6 门禁** |
| 旧 `/v1/audit/sandbox`（202 noop） | 任何版本（原样保留） | C4 场景 6/10 实证（含旧程序降级不崩） |

**回退边界**（C4 场景 10 实测）：回环 http 例外与 events@1 **同在客户端同一批**（FFLODSH #908）⇒ dev 栈（http 回环）测不出「能推且不认 events@1」的中间版本；**生产（https）回退平稳**。详见 [release-and-rollback §6](release-and-rollback.md)。

## 9. 待确认清单（冻结 v1 的前置）

1. **Q1**（join code 形状/寿命/闭集）——§3 全部内容。
2. **Q2**（席位回体形状 / 自动凭据入口）——§4 全部内容；入口形式由桌面团队落设计。
3. profile 版本承载（header 方案 §5）——须跑通客户端 `writeOrgJoin` 真实写面。
4. events 确认语义（§6 差异条款）——指导文 noop 要求与本契约冲突，须双方签认。
5. fixture 双仓接线方式（C4：直接互投，而非各抄常量）。

> **桌面侧拍板（2026-10-07，FFLODSH C2/C3 落地时补记，答 Q2 的「入口形式」一格）**：C2 的 vault 自动写入受控入口落**桌面壳侧受控入口**形状——不复用岗位可调用的通用 `KEYCHAIN_SET` 写方法（不扩岗位权限），凭据值仍只进壳的 safeStorage 库房、只挂在 `org.json.seatCredentialRef` 名下的那一格。壳侧入口落地前，CLI 提供临时口径：`org join --emit-secret` 把兑换回包里的凭据明文经 stdout 交付一次、由设置页粘进库房，再以 `org join --refresh-profile`（vkey 走 stdin）补完 profile 与 `org.json`；提交点顺序（vault → profile → org.json）两侧共用，**该临时流程不得称为自动 join**（建议书 §1.6 口径）。C3 判别位与链身份闭集已扩至 `events@1` / `seq-hash@1` 并落地批量发送器（整批 ACK 校验后推进水位），金样本以 FFLODSH `contracts/enterprise-p1/fixtures/` 的字节拷贝互投、有对正本的漂移绊线。

---

## 修订记录

- **v1.1（2026-10-07）**：§5 `audit.endpoint` 增**回环 http 例外**——host ∈ {`127.0.0.1`, `localhost`, `[::1]`} 时允许 `http`（dev 联调指向本机网关；与桌面 `isLoopbackHost` 闭集逐字对齐：去括号小写后三值），出本机仍 https-only；userinfo/query/fragment 禁令对回环同样适用。动因：C4 联调中桌面端四处闸（claim/join/档案 audit 段端点/adapter 传输层）已放行回环 http，服务端 admin PUT 校验器未同步——管理员无法下发指向本机网关的档案。服务端实现 `admin/enterprise.rs::validate_org_audit_section`，离线测试 `admin_profile_accepts_loopback_http_endpoint_only`。

- **v1.2（2026-10-07，C4 联调勘误）**：§5 `audit.families` 的**正本 = 客户端 `@fflo/audit` `AUDIT_FAMILIES` 六族**：`tool-policy / approval / sandbox-denial / egress-refusal / usage / tool-result`。**`families`（档案采集选择器，本机族名 `sandbox-denial`）与 events 信封 `family`（wire 名 `sandbox-denied`）是两个命名空间**——桌面 `upload-events.ts` 常量锚 `EVENTS_UPLOAD_SANDBOX_FAMILY='sandbox-denied'` / `EVENTS_UPLOAD_SANDBOX_PAYLOAD_VERSION='sandbox-denied@1'` 不变。v1/v1.1 样例误把 wire 名写进档案 families（客户端按设计整段拒收），金样本 `org-profile-configured.json` 已同步勘误；服务端 admin PUT 校验器补齐六族闭集（此前无族校验、放行了客户端必拒的档案）。
