# 安全治理制度（FFLO·百工 FFLOCore）

> 版本：v1.0｜2026-06-07｜状态：Draft（控制自检框架，**非**第三方审计取证）
> 对应控制：SOC2 **CC1**（控制环境 —— 治理结构 / 诚信与价值观 / 问责 / 职责分离）。落实 [`soc2-control-mapping.md`](soc2-control-mapping.md) §3 **G1**。
> 定位：本制度给出 FFLOCore 的**角色职责、审批链、职责分离与行为准则**，把分散在各机制里的「谁能做什么、出了事谁负责」成文。FFLOCore 是**对内私有化**的企业 LLM 网关（PRD §1），团队规模小、人员复用度高 —— 角色给的是**职责**而非必然独立岗位，私有化场景**可轻量化**（一人可兼多角色，靠技术控制做补偿）。

## 0. 治理目标与原则

- **目标**：明确控制环境的「人」的一面 —— 角色、问责、行为底线 —— 与已落地的技术控制（访问 CC6 / 监控 CC7 / 审计 CC4）配套，构成完整控制环境。
- **原则**：
  - **最小权限**：任何人只持完成职责所需的最小权限（凭证、admin token、生产访问）。
  - **职责分离（SoD）**：变更的「提出」与「批准」尽量不由同一人独断；私有化下以**评审 + 第二审查者 + 不可改审计**作补偿性控制（见 §3）。
  - **问责可追溯**：特权操作与控制动作经 **append-only 审计**绑定 actor，事后可追溯、不可抵赖。
  - **诚信优先**：合规边界（数据驻留 / 隐私）**不为可用性或交付速度让步**。

## 1. 角色与职责

私有化场景角色可由同一人兼任；下表给**职责**而非必然独立岗位。与 [`runbooks/incident-response.md`](runbooks/incident-response.md) §2 的事件角色对齐（事件期临时升格）。

| 角色 | 主要职责 | 持有的关键权限 |
|---|---|---|
| **平台负责人** | 架构与合规决策、生产部署批准、对外口径、风险处置裁定 | 生产部署、合并裁决、`FFLOCORE_ADMIN_TOKEN` 保管 |
| **开发者** | 实现变更、写测试、本地跑门禁、发起 PR | 仓库写（特性分支）、本地开发环境 |
| **评审者** | PR 评审（正确性 / 隔离不变量 / 安全 / 合规口径）、驱动 codex 第二审查者 | PR 批准 |
| **安全负责人** | 凭证/密钥保管策略、泄漏与审计破坏类事件主理、周期化风险评估召集 | Vault/KMS 管理、安全事件取证 |
| **企业管理员 / 老板（owner）** | 业务影响知情、对外披露授权、合规方向拍板 | 控制台管理面（经 admin token）、业务决策 |

> 私有化最小可行：**平台负责人 + 开发者**两角色即可起步（评审/安全/owner 由平台负责人兼），随团队扩张再拆分。关键是**审批链与审计不可省**（§2/§3）。

## 2. 审批链（谁批准什么）

| 操作类型 | 提出 | 批准 | 留痕（天然证据） |
|---|---|---|---|
| **代码 / 配置变更** | 开发者 PR | 评审者 review + codex 第二审查者净 + 平台负责人点头 | GitHub PR review、codex 日志、merge commit（见 [`change-management.md`](change-management.md)） |
| **生产部署** | 开发者 / 平台负责人 | 平台负责人 | merge commit、镜像 tag、迁移日志 |
| **特权运维操作**（删租户 / GDPR 擦除 = **超管**；配置热重载 / 发现向导 = **运维**） | 运维 / 平台负责人 | 角色 token 持有者（RBAC 最小权限门，ADR 0009；GDPR 强权仅超管） | **append-only 审计**（actor/action/target/result，[`fflocore-audit/lib.rs`](../crates/fflocore-audit/src/lib.rs)） |
| **凭证 / 密钥变更**（provider key 轮换、Vault 配置） | 安全负责人 / 平台负责人 | 安全负责人 | Vault/KMS 操作记录、审计 |
| **新供应商接入** | 开发者 / 平台负责人 | 平台负责人（含数据驻留合规判定） | 供应商台账（[`vendor-bcp.md`](vendor-bcp.md) §4）、PR |

## 3. 职责分离与补偿性控制

理想 SoD 要求「提出者 ≠ 批准者」「开发者 ≠ 生产部署者」。私有化小团队难完全独立分岗，故以下**技术控制作补偿**，使「同一人独断且不留痕」在实践中不可行：

- **变更不可独推**：`main` 禁直推、**只经 PR 合并**；CI 三件套门禁 + **codex 第二 AI 审查者**（独立交叉验证）= 自动化的「第二双眼」，即便人评审由提出者兼任，codex 仍是独立复核点（[`change-management.md`](change-management.md) §3）。
- **特权操作 fail-closed + 角色最小权限 + 全留痕**：`/admin/*` bearer 门**默认拒**（未配任何 admin token → 全 403）、token 常量时比较、**角色感知 RBAC**（运维/超管分权、GDPR 删除强权仅超管，ADR 0009，[`admin_auth.rs`](../crates/fflocore-gateway/src/admin_auth.rs)）；所有管理动作落 **append-only 审计**（连库 owner 也改不动、删不掉，迁移 0005/0006，见 [`soc2-control-mapping.md`](soc2-control-mapping.md) §2.4）—— 即便单人持 token，其每次特权动作均不可抵赖、且越权动作被角色门挡下。
- **租户隔离强制**：行级 `OrgScope`（每查询带 `WHERE org_id`，[`soc2-control-mapping.md`](soc2-control-mapping.md) §2.2）使「越权访问他租户数据」需主动绕过收敛成「只需审计此一文件」。

> ✅ **G3 已落地**：admin 面已升级为**多角色 RBAC**（auditor / operator / superadmin，最小权限：GDPR 删除强权仅超管、运维不可越权删数据），config/env per-role token、旧单 token 向后兼容映射超管、fail-closed 不变；auditor 只读视图留后续卡。见 [`adr/0009-admin-rbac-role-model.md`](adr/0009-admin-rbac-role-model.md) + [`soc2-control-mapping.md`](soc2-control-mapping.md) §3 G3。

## 4. 行为准则（Code of Conduct）

面向所有接触 FFLOCore 代码、配置、生产环境与数据的人：

1. **数据最小化**：不必要不调阅租户内容；取证调阅须有事件编号且遵隐私边界（[`runbooks/incident-response.md`](runbooks/incident-response.md) §4）。
2. **凭证不外泄**：真实 provider key / Vault token / 连接串**绝不**入代码、日志、PR、聊天；只落 gitignore 的 `secrets/` 或 Vault/KMS（[`change-management.md`](change-management.md) §4、[`soc2-control-mapping.md`](soc2-control-mapping.md) §2.1）。
3. **合规边界不让步**：数据驻留 / 隐私边界**不为可用性或交付速度妥协** —— 宁可拒服务也不把敏感租户数据切到不合规区（[`vendor-bcp.md`](vendor-bcp.md) §3）。
4. **对事不对人（blameless）**：事件复盘与风险评估聚焦机制改进，不追责个人（[`runbooks/incident-response.md`](runbooks/incident-response.md) §5）。
5. **诚实留痕**：测试失败如实报告、跳过的步骤明说、特权操作不绕审计；已知取舍（fail-open / 单 token）公开文档化而非隐藏。

## 5. 问责与证据

控制环境的「问责」由既有不可篡改证据兜底，无需新建台账：

| 问责维度 | 证据来源 |
|---|---|
| 谁做了哪个特权操作 | **append-only 审计** `audit_log`（actor/action/target/result，不可改不可删） |
| 谁提出/批准了变更 | GitHub PR 作者 / reviewer / merge commit、codex 复核日志 |
| 谁部署了哪个版本 | merge commit、镜像 tag、迁移日志 |
| 控制是否被持续评估 | 周期化风险评估（[`risk-assessment.md`](risk-assessment.md)）+ codex 第二审查者历史 |

## 6. 维护

- 团队扩张 / 角色拆分时回填 §1；新增特权操作类型时回填 §2 审批链。
- 与 [`soc2-control-mapping.md`](soc2-control-mapping.md) §3 G1 口径保持一致；G3（细粒度 RBAC）**已落地**（ADR 0009），§3 缺口段已回填。
- 与 [`change-management.md`](change-management.md)（G5 变更审批）/ [`risk-assessment.md`](risk-assessment.md)（G2 周期评估）/ [`runbooks/incident-response.md`](runbooks/incident-response.md)（G4 事件角色）三份配套文档交叉对齐。

---

*安全治理制度 v1.0｜2026-06-07｜FFLO·百工 FFLOCore · 合规自检（SOC2 G1 / CC1）*
