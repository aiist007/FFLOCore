# 变更管理政策（FFLO·百工 FFLOCore）

> 版本：v1.0｜2026-06-07｜状态：Draft（控制自检框架，**非**第三方审计取证）
> 对应控制：SOC2 **CC8**（变更管理 —— 授权 / 测试 / 批准 / 部署 / 回滚）。落实 [`soc2-control-mapping.md`](soc2-control-mapping.md) §3 **G5**。
> 定位：本政策**把项目既有实践成文为可审计政策**，**不引入新流程**。所有控制环节都有**天然落地的证据**（GitHub PR / CI run / codex 复核日志 / git 提交史），本文只是把「证据在哪、谁负责」写清楚。私有化、对内、小团队场景可轻量化执行。

## 0. 适用范围

- **覆盖**：网关代码、控制台前端、数据库迁移（`migrations/`）、依赖（`Cargo.toml` / `Cargo.lock` / `console/package*.json`）、CI 与部署配置、文档。
- **基线分支**：`main` 为唯一生产基线，**只经 PR 合并推进**，禁止直推。特性分支命名 `claude/<topic>`。

## 1. 变更生命周期与天然证据

每个变更走「**授权 → 测试 → 批准 → 部署 → 回滚（可用）**」五环，每环都有不可绕过的证据沉淀。

| 环节 | 做法（既有实践） | 天然证据 | 位置 |
|---|---|---|---|
| **授权** | 变更前明确意图与范围（issue / task 文档 / PR 描述）；从 `main` 切特性分支 | PR 标题/正文、分支名、关联 issue | GitHub PR、`git log` |
| **测试** | 本地跑全工作区门禁（`cargo fmt`/`clippy`/`check`/`test` + 触库 e2e）；CI 跑三件套（见 §2，CI 不跑测试，测试靠本地，属已知取舍） | 本地测试输出、CI run 三 job 状态 | 终端记录、GitHub Actions |
| **批准** | PR 至少一名评审 + **codex 第二 AI 审查者** `review --base main`（独立交叉验证） | PR review、codex 复核日志（PR 描述/提交信息常记 `fix(...): codex P1/P2`） | GitHub PR review、提交史 |
| **部署** | merge 到 `main`（合并保留分阶段 commit 史）；自包含镜像 + turnkey compose 一键起栈；启动期幂等迁移 | merge commit、镜像 tag、迁移日志 | `git log`、[`deployment.md`](deployment.md)、[`adr/0005`](adr/0005-production-deployment-topology.md) |
| **回滚** | `git revert` / 重新部署上一镜像 tag；迁移设计为幂等、可重入 | revert commit、上一镜像 tag、分阶段史便于二分定位 | `git log` |

## 2. CI 门禁（自动化变更控制）

CI 在 **`push` 到 `main`** 与 **所有 `pull_request`** 触发（[`.github/workflows/ci.yml`](../.github/workflows/ci.yml)）。**任一 job 红即阻断合并**。

| Job | 检查 | 命令 | 把关什么 |
|---|---|---|---|
| **check** | 格式 / 静态检查 / 编译 | `cargo fmt --all --check`；`cargo clippy --workspace --all-targets -- -D warnings`；`cargo check --workspace --all-targets` | 风格一致、零 clippy 警告（`-D warnings`）、全工作区可编译 |
| **license-guard** | 许可红线 | `cargo-deny check licenses` | **零 GPL/AGPL** 传染性许可（clean-room 红线，见各 crate clean-room 注释） |
| **console** | 前端类型 / 构建 | `npm ci`→`npm run typecheck`→`npm run build`（Node 20） | 控制台 TypeScript 类型与可构建（CI 干净安装才暴露本地假绿，见过 `@types/node` 缺 devDep 的教训） |

> 注：CI **不跑测试也不校验 markdown** —— 单元/集成/触库测试靠**本地**执行（GitHub runner 无 PG/CH/Redis/MinIO，且 vendored TensorZero 须 clone）。这是项目既定取舍，纯文档变更因此天然过 CI。

## 3. 评审与第二审查者

- **人评审**：PR 须经至少一名评审，关注正确性 / 隔离不变量（`org_id` scope）/ 安全（凭证脱敏、admin 门）/ 合规口径。
- **codex 第二 AI 审查者**：合并前用 codex CLI `review --base main` 做一次**独立**非交互审查，再由主开发批判性复核其发现、给可否 merge 判断。这是项目反复执行的实践（多卡均记录「codex N 轮收敛」「修 P1/P2」），等价于 SOC2 的**独立复核**控制点。
- **收敛标准**：codex review **净**（无 actionable P1/P2）+ CI 三 job 全绿 + 用户/负责人点头 → 方可 merge。

## 4. 变更分类与对应严格度

| 类型 | 示例 | 额外要求 |
|---|---|---|
| **代码** | crate 逻辑、网关接缝 | 全门禁 + 本地测试 + codex 复核 |
| **数据库迁移** | `migrations/000X_*.sql` | 幂等/可重入；启动期自动跑（boot-migrate）；append-only 表的不可改触发器**不得绕过**（迁移 0005/0006，见 [`soc2-control-mapping.md`](soc2-control-mapping.md) §2.4） |
| **依赖** | 新增/升级 crate / npm 包 | 过 `cargo-deny`（许可 + 来源）；尽量零新增传递 crate（项目偏好）；`Cargo.lock` 入审 |
| **配置 / 部署** | `config/`、compose、CI、镜像 | 红线：真实凭证只落 gitignore 的 `secrets/`，**绝不**入 `config/`/镜像（[`deployment.md`](deployment.md) §2） |
| **文档** | `docs/**` | 链接 resolve、口径与机制一致；天然过 CI |

## 5. 紧急变更（emergency change）

- 适用：Sev1/Sev2 事件止损（见 [`runbooks/incident-response.md`](runbooks/incident-response.md)）。
- 仍走 PR + CI，但可**事后补评审**：先合并止损、24h 内补 codex 复核与正式 review，并在事件复盘的「解决与恢复」中记录回滚/前滚证据链。
- 紧急变更须在复盘中标注，避免成为绕过门禁的常态。

## 6. 回滚

- **代码**：`git revert <merge-commit>`（合并保留分阶段 commit 史，便于二分定位坏改动）→ 重走 PR/CI。
- **部署**：重新部署上一已知良好镜像 tag；compose `up -d` 幂等。
- **迁移**：迁移设计为**仅向前、幂等**（不写破坏性 down）；回滚靠重部署旧镜像 + 数据兼容性评估，必要时数据修复脚本单独走变更流程。
- **回滚证据**：revert commit / 镜像 tag / 复盘记录共同构成回滚证据链。

## 7. 维护

- CI job 增减、评审实践变化时回填 §2/§3。
- 与 [`soc2-control-mapping.md`](soc2-control-mapping.md) §2.4（审计不可改）/ §3 G5 口径保持一致。

---

*变更管理政策 v1.0｜2026-06-07｜FFLO·百工 FFLOCore · 合规自检（SOC2 G5 / CC8）*
