# ADR 0021 — 企业 P1 ops 平面契约基线（whoami / ops 鉴权回落 / 报文别名 / usage 窗口 / 402 文案）

> 版本：v0.1（**Accepted（仅 §3 范围）**——D3/D4/D5/D6 仍为提案，见 [契约草稿](../enterprise-p1-contract-v1.md) 状态表）｜2026-10-06
> 范围：企业版 P1 阶段 A（计划 W1/W2/W3）的服务端接口决策：ops 端点鉴权回落、`GET /v1/whoami`、旧 sandbox 报文 snake_case 别名、`GET /v1/usage` 时间窗与 project_id 回显、402 文案对齐桌面分类器。**不含** join/profile/events（Q1/Q2 未签认，不实施）。
> 决策者：J（用户）。提案：本 ADR。承接 [合作开发计划 plan_enterprise-P1-fflodsh-20261006](../../artifacts/plan_enterprise-P1-fflodsh-20261006.md) v0.2（双仓代码核对修订版）、ADR 0004（沙箱审计摄取）、ADR 0015（租户归因轴）。
> 触发来由：FFLODSH P1 指导文 + 401 事件。双仓代码核对实锤三处缺口：桌面 sandbox 报文 snake_case 与 Rust camelCase 撞名（真实报文 422）；`resolve_vkey_tenant` 只认 x-api-key（仅发 Bearer 的桌面部署 401）；`budget exceeded for …` 文案在桌面 `isQuotaExceededError` 五正则下全不中（402 误判 PI_AI_ERROR 而非 QUOTA）。

---

## 1. 背景（Context）

企业席位链路「管理员签发 join code → 桌面取得席位 vkey → 拉组织策略 → 用量/审计上报」依赖四个 v1 端点。计划 v0.2 审校结论：**不能按「服务端四端点上线即闭环」排工**，先修既有链路可用性（whoami、报文兼容、鉴权回落、402 分类），join/profile/events 按契约签认后实施。本 ADR 只记录阶段 A 已实施并有测试覆盖的决策。

## 2. 决策（Decision）

### 2.1 ops 鉴权：保留 x-api-key 优先，增加合法头回落

- ops 共用解析 helper（`ingress::resolve_vkey_tenant`）从只认 `x-api-key` 改为 `extract_credential(AuthScheme::ApiKey)`：固定序 **x-api-key → Bearer → x-goog-api-key**。
- **先命中的非空头胜；该凭据无效即 401，不换另一把继续试**——多把凭据轮试会把「首选无效+备用有效」变成隐式旁路（停用的首选配有效备用即可绕停用语义）。回归矩阵入测试。
- 落选方案：改用 `parse_any_credential`（Bearer 优先）——会改变归因语义与既有双头行为，且与 D1 的首选序要求相悖；原文声称 x-api-key 优先但该函数实际 Bearer 优先（计划 P1 缺口之一），不复用、不修改其语义。

### 2.2 `GET /v1/whoami` fail-closed

- 200 恰四字段（org/vkey/team/project，全取自 `TenantContext`）；不查用量账本、无白名单闸、无秘密字段。
- **passthrough（未配租户库）→ 401**，不做旧 sandbox 式 202 noop——身份端点没有「无从归属就假装成功」的合理语义，noop 会让桌面把未配库部署当成功接入（401 事件复盘的直接教训）。
- 错误信封为固定 `{"error":{message,type,code}}`，`code` 供桌面映射（`invalid_api_key`/`forbidden`/`backend_error`/…）；后续 v1 端点沿用 `ops_error_response`。旧端点信封**不改**。

### 2.3 旧 sandbox 报文：snake_case 输入别名

- `SandboxDenialReport` 的 `schema_version`/`root_pid` 加 `#[serde(alias = "…")]`：桌面发送器（FFLODSH `upload.ts`）实际发 snake_case，此前真实报文反序列化失败——**两侧单测各自通过不能证明互通**（计划 P0 表第一行）。
- canonical 仍 camelCase（文档/响应口径不变）；单词字段两形同名不受影响。新 audit/events 端点不再走「服务端猜别名」路线，形状由契约 fixture 锁定。

### 2.4 usage 时间窗：both-or-none + 92 天上限

- `since/until` 同时缺席=累计（既有行为零变更）；同时出现须 RFC3339、UTC 归一化、`since < until`、跨度 ≤ 92 天；单边/重复参数/倒序/超跨 → 400 固定文案（不回显输入值）。
- 落选方案：单边窗口取默认起点——把「客户端漏传」翻译成「大窗口查询」，语义不可控且绕过上限保护。
- 校验在鉴权**之后**（不向未认证方泄露校验行为）；400 走旧端点 Anthropic 信封（不顺带改信封）。
- 响应增 `project_id` 回显（取认证态），filter 同时锁 org+vkey+project（纵深防御，零查询口径变更——vkey 本就唯一归属一个 project）。

### 2.5 402 文案：真配额耗尽与缺定价分列

- `Decision::Block` 消息改为 `quota exceeded for {scope}: budget exhausted`（`quota_exceeded_message`），命中桌面 `isQuotaExceededError` 正则 `\bquota[\s_-]+exceeded\b` → 402 被正确判为 QUOTA；推理与 genmedia 两处闸同源。
- `Decision::BlockUnpriced` 消息**保持**配置诊断措辞（`unpriced_block_message`），不得含配额词汇——它有预算、只是模型不可计价；误判 QUOTA 会把「去配预算/换模型」误导成「去充值」。
- 落选方案：全部 402 统一 quota 文案——混淆两类原因，违背 D7「不机械改成额度用完」；信封枚举（`budget_exceeded`）零变更、不新增三协议 402 分支。

## 3. 影响与后果（Consequences）

- **已实现**（`codex/enterprise-p1-phase-a`）：§2 全部五项，测试覆盖 whoami 错误平面/鉴权矩阵、snake_case 别名（单元 + 路由两级）、Bearer 回落（sandbox/usage）、usage 窗口边界（恰 92 天通过、+1 秒拒绝）、402 双文案正则验证。
- **未实施**（提案，禁按本 ADR 开工）：join code（Q1）、org/join 兑换（Q2）、org/profile 与 revision header、audit/events 新信封与确认语义。对应契约章节标注「提案」。
- 迁移/编号：本阶段零迁移；后续 0018–0020 编号合入时重新分配。
- 交接：桌面 C1 可立即接线 whoami（现网发送器零改动即兼容）；C4 联调时以 [`docs/enterprise-p1/fixtures/`](../enterprise-p1/fixtures/README.md) 为唯一报文真源。
- 风险：`parse_usage_window` 为手写 query 解析（percent-decode 最小实现）——若未来参数面扩大到复杂类型，应换 `serde_urlencoded` 并保留错误信封；本项目前明确不变量：**错误面不回显输入、鉴权先于校验**。
