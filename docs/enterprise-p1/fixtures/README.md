# 企业 P1 共享金样本（cross-repo fixtures）

两仓（FFLOCore / FFLODSH）报文形状的唯一真源。**规则：直接测试「本仓输出 → 对端输入」，两侧各自抄常量视为违规**（C4 联调起强制；在此之前本目录是契约 [enterprise-p1-contract-v1.md](../enterprise-p1-contract-v1.md) 的机器可读附件）。

| 文件 | 状态 | 方向 | 说明 |
|---|---|---|---|
| `sandbox-report-camelcase.json` | 已实现（canonical） | 桌面 → 网关 | 旧 `/v1/audit/sandbox` canonical 形状（camelCase） |
| `sandbox-report-desktop-snake-case.json` | 已实现（别名兼容） | 桌面 → 网关 | FFLODSH `upload.ts` 实际线形（`schema_version`/`root_pid`）——兼容修复的对照样本 |
| `whoami-response.json` | 已实现 | 网关 → 桌面 | D2 身份四字段；`virtual_key_id → org.json.seat.id` |
| `ops-error-envelope.json` | 已实现 | 网关 → 桌面 | D1 新端点固定错误信封（401 样本；`code` 闭集见契约 §1.2） |
| `usage-response.json` | 已实现 | 网关 → 桌面 | D7 usage 出参（含 `project_id`；窗口查询规则见契约 §7.1） |
| `org-profile-default.json` | 提案（D5 未实施） | 网关 → 桌面 | 逻辑默认档案 revision=1（可读≠治理已生效） |
| `org-profile-configured.json` | 提案（D5 未实施） | 网关 → 桌面 | 已配置档案样本（顶层键 ⊆ 客户端白名单） |
| `org-join-response.json` | 提案（D4 未实施） | 网关 → 桌面 | 兑换 200 形状；secret 位为**假串占位** |
| `audit-events-none.json` | 提案（D6 未实施） | 桌面 → 网关 | events@1 + chainIdentity none（无链字段） |
| `audit-events-seq-hash.json` | 提案（D6 未实施） | 桌面 → 网关 | events@1 + seq-hash@1（`sha256:` 前缀保留原形） |

## 秘密红线（对全部 fixture 生效）

- 一切真实凭证不入库：join code 写 `jc_` + 64 个 `0` 的占位、vkey 写 `sk_` + 64 个 `0`、席位回体 secret 写 `EXAMPLE_ONLY_NOT_A_REAL_CREDENTIAL`。
- 有真 secret 的响应（org-join-response）本身与 vault 是授权秘密落点——fixture 只描述形状；对这两处不做「必须没有 secret」的错误断言，做的是**除授权落点外零出现**的扫描（C4 验收）。
- 错误样本（`ops-error-envelope.json`）不得回显输入值（code/time/路径等）。
