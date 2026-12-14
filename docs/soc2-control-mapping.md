# SOC2 控制项映射 + 证据（FFLO·百工 FFLOCore）

> 版本：v1.0｜2026-06-07｜状态：Draft（控制项自检框架，**非**第三方审计取证）
> 范围：把 **SOC2 Trust Services Criteria（TSC 2017，含 2022 修订）** 逐控制类别映射到 FFLOCore **已落地机制**，给出可验证证据指针，并列出残缺/流程类控制（gap）。落实 [`pilot-readiness.md`](pilot-readiness.md) 行 20（backlog D）。
> 图例：✅ 机制已覆盖 ｜ 🟡 部分覆盖（有缺口/取舍）｜ ⬜ 未覆盖（多为组织/流程类控制，需成文而非编码）。

## 0. 一句话与定位

FFLOCore 是**对内私有化**的企业 LLM 网关（PRD §1，员工无感、仅企业管理员/老板可见）。本文用 SOC2 TSC 作**控制自检框架**：盘清「哪些 SOC2 控制已被产品机制兜住、证据在哪」「哪些是组织/流程缺口、如何补」。

**结论先行**：SOC2 中**技术性控制**（逻辑访问 CC6 / 系统运行监控 CC7 / 保密处置 C1 / 处理完整性 PI1 / 隐私留存与处置 P4·P6）已由产品机制**强覆盖且可举证**；剩余缺口集中在**组织/流程类控制**（控制环境 CC1 / 风险评估 CC3 / 变更管理 CC8 / 可用性备份灾备 A1.2 / 正式访问评审周期 / 供应商管理），这些需**成文流程**而非新代码，且**均非 pilot 阻断**（私有化部署、对内）。

> ⚠️ **边界声明**：本文**不**承诺通过正式 SOC2 Type I/II 审计、**不**替代第三方取证。它是上线前的控制自检与证据索引，供后续正式审计准备复用。证据指针均指向 `main`（tip `cc7aa28`）真实代码/迁移/PR。

## 1. 总览（TSC 类别 → 覆盖状态）

| TSC 类别 | 控制焦点 | FFLOCore 覆盖 | 主要落点 |
|---|---|---|---|
| **CC1** 控制环境 | 治理结构、诚信、问责 | ⬜ 流程 | 组织制度，非产品（§3 G1） |
| **CC2** 沟通与信息 | 内外部沟通、安全策略宣贯 | ⬜ 流程 | 文档/制度（§3 G2） |
| **CC3** 风险评估 | 识别/分析风险、舞弊考量 | 🟡 部分 | 已有 risk-review / 审计报告（§2.3） |
| **CC4** 监控活动 | 控制有效性持续评估 | ✅ 机制 | append-only 审计 + 可观测（§2.4） |
| **CC5** 控制活动 | 控制选型与部署 | 🟡 部分 | 技术控制已部署、政策待成文（§3 G3） |
| **CC6** 逻辑/物理访问 | 鉴权、凭证、最小权限、边界、传输 | ✅ 机制 | 多租户隔离/Vault/admin 门/TLS/安全头（§2.1） |
| **CC7** 系统运行 | 监控、异常检测、事件响应 | 🟡 部分 | 可观测+审计已有；正式 IR 流程待成文（§2.4 / §3 G4） |
| **CC8** 变更管理 | 变更授权/测试/批准 | 🟡 部分 | CI 门禁+PR 评审+codex；审计留痕待成文（§3 G5） |
| **CC9** 风险缓解 | 业务中断、供应商风险 | ⬜ 流程 | 供应商管理/BCP 待成文（§3 G6） |
| **A1** 可用性 | 容量、备份、灾备、恢复测试 | 🟡 部分 | 限流/健康探针/优雅退出已有；备份/DR 待成文（§2.2 / §3 G7） |
| **C1** 保密 | 保密信息识别与处置 | ✅ 机制 | 凭证脱敏/留存分级/数据驻留/GDPR 处置（§2.5） |
| **PI1** 处理完整性 | 完整、准确、及时处理 | ✅ 机制 | 四维计量/四层预算 402/限流 429/计费幂等（§2.6） |
| **P**（P1–P8）隐私 | 通知、选择、收集、留存、处置 | ✅/🟡 | PII 脱敏/留存分级/被遗忘权（§2.7）；隐私通知/同意属上层 FFLOWork |

## 2. 逐控制项映射（已覆盖）

> 每条：控制要求 → FFLOCore 机制 → **证据指针**（文件 / 迁移 / PR / 测试）→ 状态。证据指针可点开核对。

### 2.1 CC6 逻辑访问控制 — ✅ 机制强覆盖

| 控制 | 要求 | FFLOCore 机制 | 证据 | 状态 |
|---|---|---|---|---|
| **CC6.1** 身份与凭证 | 逻辑访问受保护凭证约束；密钥安全管理 | 入站 VirtualKey → SHA-256 摘要鉴权，明文绝不入库/缓存键/日志；上游 provider key 入 Vault/KMS，按租户运行期动态注入，**0 明文落库** | 鉴权 [`auth.rs`](../crates/fflocore-gateway/src/auth.rs)（VKey→SHA-256，明文不入缓存/日志）；哈希单一真源 [`hash.rs`](../crates/fflocore-tenancy/src/hash.rs)；DB 仅存 `key_hash`（[`0001_tenancy.sql`](../crates/fflocore-tenancy/migrations/0001_tenancy.sql) `virtual_key.key_hash`，注释「真实 provider key 绝不入库」）；凭证后端 [`fflocore-secrets`](../crates/fflocore-secrets/src/lib.rs)（File/Vault/Caching）；按租户解析上游凭证并包成内核边界类型 [`state.rs`](../crates/fflocore-gateway/src/state.rs) `resolve_credentials`（`SecretValue::expose()` 仅此租户凭证路径调用、返回 Debug 脱敏 `ClientSecretString`）。PR #6/#9/#21 | ✅ |
| **CC6.1/6.6** 边界传输 | 凭证/数据传输加密 | Vault 地址**非本机强制 https**（fail-fast，否则 token 明文传输）；全链上游 TLS 走 **rustls**（无 native-tls/openssl 污染） | [`vault.rs`](../crates/fflocore-secrets/src/vault.rs) `validate_vault_addr_scheme`（非 localhost 拒 http）+ 单测 `vault_addr_scheme_enforces_https_except_localhost`；[`Cargo.toml`](../Cargo.toml) `tls-rustls`（reqwest/sqlx 统一 rustls）。PR #29（F1） | ✅ |
| **CC6.2/6.3** 最小权限/越权防护 | 用户仅访问授权资源；防跨边界访问 | Org→Team→Project→VirtualKey 四层；`org_id` 冗余下沉到**每张**治理表，`OrgScope` 强制所有读写带 `WHERE org_id`（「漏一处即跨租户泄漏」收敛成「只需审计此一文件」） | 行级隔离 [`store.rs`](../crates/fflocore-tenancy/src/store.rs) `OrgScope`（每查询 `AND org_id = $`）；[`0001_tenancy.sql`](../crates/fflocore-tenancy/migrations/0001_tenancy.sql)（org_id 下沉注释）。PR #6/#9 | ✅ |
| **CC6.1/6.3** 管理面访问 | 特权操作受控 + 职责分离 | `/admin/*` bearer 门**fail-closed**（未配任何 admin token → 全拒 403）；token **常量时比较**（防 timing 侧信道）；**能力表 RBAC**（ADR 0009 → 0014）：审计/财务/运维/超管按 `required_access` 能力表分门——**财务与审计互不包含**=职责分离（CC6.3），GDPR 删除强权仅 superadmin | [`admin_auth.rs`](../crates/fflocore-gateway/src/admin_auth.rs)（`AdminRole`/`Capability`/`required_access` + 单一 `admin_authz` 门 + 常量时比较）；[`app.rs`](../crates/fflocore-gateway/src/app.rs)（单一子 Router 挂 `admin_authz`）；[`adr/0009-admin-rbac-role-model.md`](adr/0009-admin-rbac-role-model.md)、[`adr/0014-rbac-tenant-platform-axis-and-finance-role.md`](adr/0014-rbac-tenant-platform-axis-and-finance-role.md)。PR #22 起，RBAC 见 §3 G3 | ✅ |
| **CC6.7/GDPR** 内容访问受控 | 业务内容读取受控 + 留痕 | 留存语料检索/读记录/回放走 **break-glass**（ADR 0014 D-PRIV）：**不再是任何常驻角色（含 superadmin）的默认能力**，须独立 content-read token 放行且每次**强制落审计**（actor=break-glass）；default/metadata 档本无内容 | [`admin_auth.rs`](../crates/fflocore-gateway/src/admin_auth.rs)（`Access::ContentRead`/`is_content_read_token`，角色不自动穿过）；[`admin.rs`](../crates/fflocore-gateway/src/admin.rs)（`audit_retention_read` 强制留痕 + `break_glass_actor`）；[`adr/0014-rbac-tenant-platform-axis-and-finance-role.md`](adr/0014-rbac-tenant-platform-axis-and-finance-role.md) | ✅ |
| **CC6.6/6.7** 边界保护 | 防 MIME 嗅探/点击劫持等 | 安全响应头中间件给**所有**响应（含 ServeDir 静态 fallback）注入 `X-Content-Type-Options: nosniff` + `X-Frame-Options: DENY` | [`app.rs`](../crates/fflocore-gateway/src/app.rs) `set_security_headers`/`with_security_headers`（挂最外层覆盖 fallback）。PR #29（F4） | ✅ |

### 2.2 CC7 系统运行（监控/异常） — 🟡 部分（监控✅，正式 IR 流程⬜）

| 控制 | 要求 | FFLOCore 机制 | 证据 | 状态 |
|---|---|---|---|---|
| **CC7.2** 异常监控 | 监控系统组件、检测异常 | Prometheus `/metrics`（请求/预算阻断/限流/鉴权失败/凭证回退/依赖就绪 gauge）+ OTLP tracing（span 贯穿 relay，含 kernel_infer，续 W3C traceparent）；基数受控（trace_id/vkey/org **绝不**当 label） | 指标名单一真源 [`names.rs`](../crates/fflocore-observability/src/names.rs)；[`prometheus.rs`](../crates/fflocore-observability/src/prometheus.rs)/[`tracing_otlp.rs`](../crates/fflocore-observability/src/tracing_otlp.rs)；`/healthz`·`/readyz`（依赖就绪态 gauge）[`app.rs`](../crates/fflocore-gateway/src/app.rs)。PR #23（P3a） | ✅ |
| **CC7.3/7.4** 事件评估/响应 | 安全事件评估与响应流程 | 技术信号齐备（指标+审计+健康探针）；**正式事件响应 SOP / 升级矩阵 / 演练记录待成文** | — | 🟡（流程缺口 §3 G4） |

### 2.3 CC3/CC4 风险评估与监控 — 🟡 部分

| 控制 | 要求 | FFLOCore 机制 | 证据 | 状态 |
|---|---|---|---|---|
| **CC4.1** 控制有效性评估 | 持续/独立评估控制 | actor 级 append-only 审计（控制动作留痕）+ 多轮独立代码审查（codex 第二 AI 审查者）已制度化 | 审计见 §2.4；codex 复核见各 PR 历史（如 [`git log`] `fix(...): codex P1/P2`）。[`pilot-readiness.md`](pilot-readiness.md) §4 | ✅（审计/复核）｜🟡（无周期性正式控制评审计划） |
| **CC3.1–3.4** 风险识别/舞弊 | 识别分析风险含舞弊 | 已有外部审计核实 + 内部 risk-review（F1–F7 缺口已登记并部分修复） | [`audit-remediation`]（F1–F5 已修，PR #29）；[`pilot-readiness.md`](pilot-readiness.md) §2.2「留账」/§4 | 🟡（一次性，非周期化流程，§3 G2） |

### 2.4 CC4 审计不可改（append-only） — ✅ 机制强覆盖（SOC2 关键证据）

| 控制 | 要求 | FFLOCore 机制 | 证据 | 状态 |
|---|---|---|---|---|
| 审计完整性/不可否认 | 审计记录不可篡改、不可删除 | **双层防御**：① Rust 层 `AuditSink` **绝不暴露** update/delete，actor 级同步落库（区别计量 fire-and-forget，合规可断言、失败可阻断动作）② DB 层迁移触发器：`BEFORE UPDATE OR DELETE`（行级，连表 owner 也挡）+ `BEFORE TRUNCATE`（语句级，堵 DDL 擦除）；去 CASCADE FK 使审计史长于 org 生命周期 | [`fflocore-audit/lib.rs`](../crates/fflocore-audit/src/lib.rs)（`AuditSink` 不暴露 update/delete；`AuditEvent` actor/action/target/result；同步 `Result`）；[`0005_audit_appendonly.sql`](../crates/fflocore-tenancy/migrations/0005_audit_appendonly.sql)（`audit_log_immutable` BEFORE UPDATE/DELETE + DROP FK + org_id 放宽 nullable）；[`0006_audit_no_truncate.sql`](../crates/fflocore-tenancy/migrations/0006_audit_no_truncate.sql)（`audit_log_no_truncate` BEFORE TRUNCATE）。PR #22 | ✅ |

### 2.5 C1 保密 — ✅ 机制强覆盖

| 控制 | 要求 | FFLOCore 机制 | 证据 | 状态 |
|---|---|---|---|---|
| **C1.1** 保密信息保护 | 识别并保护保密信息 | 上游 key/Vault token/CH·S3 连接串全程 `SecretValue`/`secrecy::SecretString`（Debug/日志脱敏）；CH URL `sanitize` + `set_sensitive`；S3 凭证 SigV4 签名绝不入日志 | [`state.rs`](../crates/fflocore-gateway/src/state.rs) `resolve_credentials`（`ClientSecretString` 脱敏）；[`clickhouse.rs`](../crates/fflocore-retention/src/clickhouse.rs) `sanitize_clickhouse_url`+`set_sensitive`；[`s3.rs`](../crates/fflocore-retention/src/s3.rs)（SecretString/SigV4）。PR #21/#23/#29 | ✅ |
| **C1.1** 数据驻留 | 保密数据不出企业边界 | 推理内容留存落**企业自有** ClickHouse/S3（per-tenant 三档 off/metadata/full）；数据不出私有边界 | [`sink.rs`](../crates/fflocore-retention/src/sink.rs)（三档 + `resolve_tier`）。PR #23 | ✅ |
| **C1.2** 保密信息处置 | 不再需要时安全处置 | GDPR 级联删除（见 §2.7）；CH lightweight DELETE / hard-erase `mutations_sync=2` 物理擦除 | [`gdpr.rs`](../crates/fflocore-retention/src/gdpr.rs)。PR #23 | ✅ |

### 2.6 PI1 处理完整性 — ✅ 机制强覆盖

| 控制 | 要求 | FFLOCore 机制 | 证据 | 状态 |
|---|---|---|---|---|
| **PI1.1–1.5** 完整/准确/及时 | 处理完整准确、配额受控 | 四维成本归因账本（含流式逐字段取最大累计 + cache-write 第 5 维 provider-aware 双扣防双计、缺价 NULL 不超收、幂等 ON CONFLICT）；四层预算硬阈 **402 入口前置闸**（infer 前）；per-VKey **限流 429 + 诚实 Retry-After** | 预算 [`budget.rs`](../crates/fflocore-metering/src/budget.rs)（任一层硬超即 Block）+ 入口闸 [`ingress.rs`](../crates/fflocore-gateway/src/ingress.rs)（402 在 infer 前）；限流 [`ratelimit.rs`](../crates/fflocore-metering/src/ratelimit.rs)（RPM/TPM 滑窗 + `honest_retry_after`）+ ingress 429；计量迁移 [`0002`](../crates/fflocore-tenancy/migrations/0002_inference_usage.sql)/[`0004`](../crates/fflocore-tenancy/migrations/0004_inference_usage_cache_write.sql)、预算 [`0003`](../crates/fflocore-tenancy/migrations/0003_budget_enforcement.sql)。PR #10/#11/#12/#18/#20 | ✅ |

### 2.7 隐私 P — ✅/🟡

| 控制 | 要求 | FFLOCore 机制 | 证据 | 状态 |
|---|---|---|---|---|
| **P4** 使用/留存/处置 | 个人信息按策略留存与处置 | per-tenant 三档留存 + PII 脱敏（pre 入栈 redact/mask/hash + 可逆 surrogate；6 类检测 email/phone/卡号〔Luhn〕/身份证〔mod-11〕/IP/api-key，校验降误报） | 留存 [`sink.rs`](../crates/fflocore-retention/src/sink.rs)；PII 检测 [`detect.rs`](../crates/fflocore-guardrail/src/detect.rs)（`PiiCategory` 6 类）+ 改写 [`transform.rs`](../crates/fflocore-guardrail/src/transform.rs)（redact/mask/hash/reversible）；入口接缝 [`ingress.rs`](../crates/fflocore-gateway/src/ingress.rs)（guardrail.pre 在 retention clone 前脱敏、留存存脱敏后请求）。PR #33/#34/#35 | ✅ |
| **P6** 被遗忘权/删除 | 按主体请求删除个人信息 | GDPR 按 trace/租户级联删 CH 元数据 + S3 大对象，**无残留**；返 `Result`（失败可断言、落审计）；admin bearer 门 + 删除留痕；孤儿 fail-closed | [`gdpr.rs`](../crates/fflocore-retention/src/gdpr.rs)（`RetentionEraser` erase_trace/erase_tenant/hard_erase；scoped 参数化 DELETE 防注入；S3→CH 删序；admin 门+审计）。PR #23 | ✅ |
| **P1/P2** 通知/同意 | 隐私通知与同意采集 | **属上层工肆 FFLOWork / 百艺 Artes**（员工面），网关无感、不在本产品范围 | PRD §1/§3.3（员工经 FFLOWork 调用、对网关无感） | ⬜（范围外，上层负责） |

## 3. Gap 清单（残缺/部分覆盖 → 现状 + 建议 + pilot 阻断性）

> 预期**全部非 pilot 阻断**（对内私有化部署；pilot 闭环已达成，见 [`pilot-readiness.md`](pilot-readiness.md) §3）。多为**组织/流程类控制**，需成文流程而非新代码。

| # | 控制 | 现状 | 建议补缺 | pilot 阻断? |
|---|---|---|---|---|
| **G1** | CC1 控制环境 | 无成文治理结构/职责分离/行为准则 | **✅ 已成文** → [`security-governance.md`](security-governance.md)（角色职责 + 审批链 + 职责分离补偿性控制 + 行为准则 + 问责证据；私有化可轻量、一人兼多角色） | 否（组织流程） |
| **G2** | CC2/CC3 沟通与周期性风险评估 | 有一次性 risk-review + 外部审计修复（F1–F5），但无**周期化**风险评估流程 | **✅ 已成文** → [`risk-assessment.md`](risk-assessment.md)（季度/半年节奏 + 事件驱动触发 + 复用 F# 台账模板〔含 F1–F7 基线〕 + 四类处置 + 沟通；复用现有 risk-review 格式） | 否 |
| **G3** | CC5/CC6.3/CC6.7 细粒度 RBAC | admin 面原为**单 token**（fail-closed），无角色分级/最小权限细分 | **✅ 已落地（ADR 0014 Step 1）** → 能力表 RBAC：**财务从审计拆出独立成档**（看钱不看日志/内容，CC6.3 职责分离）+ 审计/运维/超管；**留存内容读取摘出常驻角色走 break-glass**（CC6.7：含 superadmin 都不裸看内容、强制留痕）。授权按 `required_access` 能力表（非单调阈值）；旧单 token 向后兼容映射 superadmin（**唯一刻意变化**：读内容须另配 content-read token）、fail-closed 不变。归属轴（强制 org 谓词，CC6.1 租户作用域）留 ADR 0014 Step 2。见 [`adr/0009-admin-rbac-role-model.md`](adr/0009-admin-rbac-role-model.md)、[`adr/0014-rbac-tenant-platform-axis-and-finance-role.md`](adr/0014-rbac-tenant-platform-axis-and-finance-role.md) + [`admin_auth.rs`](../crates/fflocore-gateway/src/admin_auth.rs) | 否（GA-tier） |
| **G4** | CC7.3/7.4 事件响应 | 技术信号齐备（指标/审计/探针），无成文 **IR SOP / 升级矩阵 / 演练记录** | **✅ 已成文** → [`runbooks/incident-response.md`](runbooks/incident-response.md)（分级 Sev1–3 / 通知升级矩阵 / 取证步骤 / 复盘模板 / 桌面演练占位） | 否 |
| **G5** | CC8 变更管理 | 有 CI 三件套门禁 + PR 评审 + codex 第二审查者 + 分阶段 commit 史，但无**成文变更管理政策** | **✅ 已成文** → [`change-management.md`](change-management.md)（把既有实践成文为政策：授权/测试/批准/部署/回滚证据链；CI/PR/codex/git 即天然证据） | 否 |
| **G6** | CC9 供应商/BCP | 无供应商风险管理（上游 LLM provider）/ 业务连续性计划成文 | **✅ 已成文** → [`vendor-bcp.md`](vendor-bcp.md)（provider 清单 + 三维风险分级 + L3/矩阵/discovery 技术兜底 + 切换 SOP；BCP 轻量化） | 否 |
| **G7** | A1.2 备份/灾备 | 限流/健康探针/优雅退出（SIGTERM）已有可用性技术控制 | **✅ 已成文（备份策略半幅）** → [`runbooks/backup-recovery.md`](runbooks/backup-recovery.md)（PG `pg_dump`/PITR、CH `BACKUP`/可重建、S3 版本化备份对象分级 + RPO/RTO + 逐组件恢复 + 审计完整性/账本对账/**GDPR 删除清单重放**校验 + 演练模板）；**HA/集群拓扑半幅**（k8s/副本/故障转移）见 backlog E / ADR 0008 | 否（备份策略已成文；HA 拓扑 GA-tier，依赖 backlog E） |
| **G8** | 横切：sink 失败可观测 | 计量/留存 fail-and-forget 失败仅 `tracing::warn!`、**无 Prometheus counter**（PG/CH 不可用时静默丢计费/留存） | 加结构化 metric（risk-review F7）使静默丢失可观测；预算/限流 fail-open 为已文档化取舍 | 否（强烈建议，[`pilot-readiness.md`](pilot-readiness.md) §3） |

## 4. 证据索引（机制 → 落点汇总）

> 供正式审计准备直接引用。所有路径相对仓库根、指向 `main`（tip `cc7aa28`）。

| 控制域 | 关键文件 / 迁移 | PR | 测试/可验证点 |
|---|---|---|---|
| 审计不可改 | `fflocore-audit/src/lib.rs`、`migrations/0005_audit_appendonly.sql`、`0006_audit_no_truncate.sql` | #22 | `audit_event_builds_and_result_str`；触发器 `audit_log is append-only` |
| 行级隔离 | `fflocore-tenancy/src/store.rs`（`OrgScope`）、`migrations/0001_tenancy.sql` | #6/#9 | 越权矩阵（P2 退出闸） |
| 鉴权/哈希 | `fflocore-gateway/src/auth.rs`、`fflocore-tenancy/src/hash.rs` | #6/#9 | 明文不入缓存键/日志 |
| 凭证 Vault/KMS | `fflocore-secrets/src/{lib,vault,file,cache}.rs`、`state.rs`（`resolve_credentials` 按租户注入） | #21 | `vault_addr_scheme_enforces_https_except_localhost`；0 明文落库 |
| admin 门 | `fflocore-gateway/src/admin_auth.rs` | #22 | fail-closed 403 + 常量时比较 |
| 安全头/TLS | `fflocore-gateway/src/app.rs`（`with_security_headers`）、`Cargo.toml`（`tls-rustls`） | #29 | nosniff + X-Frame-Options DENY 覆盖 fallback |
| 计量/预算/限流 | `fflocore-metering/src/{cost,budget,ratelimit}.rs`、`ingress.rs`、`migrations/0002–0004` | #10/#11/#12/#18/#20 | 402 入口闸 / 429 + Retry-After / golden 计费 |
| 留存分级/驻留 | `fflocore-retention/src/{sink,record,clickhouse,s3}.rs` | #23 | 三档 `resolve_tier`；CH URL 脱敏 |
| GDPR 删除 | `fflocore-retention/src/gdpr.rs` | #23 | 级联无残留 + admin 门 + 审计 |
| 可观测 | `fflocore-observability/src/{names,prometheus,tracing_otlp}.rs`、`app.rs`（`/metrics`·`/readyz`） | #23 | 基数守卫；`/metrics` 200/关开关 404 |
| PII/Guardrail | `fflocore-guardrail/src/{detect,transform,denylist,chain}.rs`、`ingress.rs` | #33/#34/#35 | 6 类 PII 检测；脱敏在留存 clone 前 |

## 5. 维护

- 新机制并入 / gap 补缺时回填本表对应行 + 证据指针。
- 与 [`pilot-readiness.md`](pilot-readiness.md) 行 20 状态同步（合并本卡后该行 ⬜→✅/部分）。
- 正式 SOC2 审计准备启动时，以 §4 证据索引为底座补取证（截图/配置导出/演练记录）。

---

## 相关文档

| 文档 | 关系 |
|---|---|
| [`pilot-readiness.md`](pilot-readiness.md) | 就绪度全景（行 20=本卡）；§2.3 合规缺口、§4 风险 |
| [`PRD.md`](PRD.md) | F5 多租户 / F6 留存·审计·可观测 / F7 guardrail·PII / §1 私有化定位 |
| [`architecture.md`](architecture.md) | L5/L6 分层职责（治理/合规/留存/审计） |
| [`adr/0005-production-deployment-topology.md`](adr/0005-production-deployment-topology.md) | 部署拓扑（密钥/迁移/Vault 硬化路径） |

---

*SOC2 控制项映射 v1.0｜2026-06-07｜FFLO·百工 FFLOCore · 合规自检（backlog D）*
