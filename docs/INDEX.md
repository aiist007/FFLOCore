# 元枢 Pantheon · 文档地图（INDEX）

> 全部文档的单一导航入口。文档分**对外（external/）**与**对内（internal/）**两大体系。
> 状态标记：🟢 权威现行（长期维护）· 🟡 待刷新（与当前代码可能有偏差）· 📦 历史归档（阶段快照，仅供溯源，不再维护）。
> **事实优先级**：任何文档与代码冲突时**一律以代码为准**。权威事实源 = `crates/pantheon-gateway/src/app.rs::build_router`（路由表）+ `crates/pantheon-config/src/lib.rs::from_env`（配置）。

---

## 0. 文档体系总览

```
README.md                  对外门面 + 全局导航
CHANGELOG.md               版本变更（P0→P3b 里程碑）
docs/
├── INDEX.md               ← 本文件（文档地图）
├── external/              对外 / 交付集（脱敏，面向接入方·客户·合作方）
│   ├── product-overview.md          产品说明书
│   ├── api-integration-guide.md     API 接入指南（开发者 Quickstart）
│   ├── deployment-requirements.md   私有化部署要求
│   ├── security-whitepaper.md       安全与合规白皮书
│   └── faq.md                       常见问题
├── internal/             对内 / 研发运维集
│   └── README.md                    对内导航分区
├── adr/                  架构决策记录（18 篇）
├── runbooks/             运维手册（5 篇）
└── （核心权威文档 + 历史归档，见 §2–§5）
```

**分层定位（HOW 链）**：产品需求 `PRD.md`（WHAT/WHY）→ 架构蓝图 `architecture.md`（分层职责）→ 系统设计 `system-design.md`（组件/schema/时序）→ 技术实现 `tech-doc.md`（crate/依赖/构建）→ 代码级使用说明书 `usage-manual.md`（端点/env 全表）。

---

## 1. 对外 · external/（交付集）

| 文档 | 定位 | 状态 |
|---|---|---|
| [`external/product-overview.md`](external/product-overview.md) | 产品定位、能力总览、四协议兼容、五层治理价值、适用场景（PRD 脱敏提炼） | 🟢 |
| [`external/api-integration-guide.md`](external/api-integration-guide.md) | 接入方开发者 Quickstart：拿 key→改 base_url→四协议调用→流式→错误码→限流/重试 | 🟢 |
| [`external/deployment-requirements.md`](external/deployment-requirements.md) | 私有化部署的环境 / 资源 / 网络 / 依赖前置要求（运维交付） | 🟢 |
| [`external/security-whitepaper.md`](external/security-whitepaper.md) | 数据驻留、BYOK、留存分档、GDPR、加密、SOC2 控制映射（脱敏） | 🟢 |
| [`external/faq.md`](external/faq.md) | 接入方 / 采购方常见问题 | 🟢 |

> 对外集**刻意脱敏**：不含内部安全审计编号、provider 真实名单、内部里程碑、攻击面细节。需要这些时走对内文档。

---

## 2. 对内 · 核心权威文档

### 2.1 产品
| 文档 | 定位 | 状态 |
|---|---|---|
| [`PRD.md`](PRD.md) | 产品需求 v1.1（八大模块 + 规划模块⑨、角色场景、范围/非目标、里程碑） | 🟢 |
| [`console-ui-prd.md`](console-ui-prd.md) | 控制台前端 PRD（子产品） | 🟢 |
| [`org-deletion-prd.md`](org-deletion-prd.md) | 组织删除 / 被遗忘权 PRD（子产品） | 🟢 |
| [`p5-data-asset-prd.md`](p5-data-asset-prd.md) | P5 数据资产 / 知识沉淀 PRD（规划中） | 🟡 规划 |

### 2.2 架构与工程
| 文档 | 定位 | 状态 |
|---|---|---|
| [`architecture.md`](architecture.md) | 权威开发架构蓝图（五层 L0–L6、数据/控制面分离、TZ 嵌入边界） | 🟢 |
| [`system-design.md`](system-design.md) | 系统详细设计（组件/schema/时序）。**6-02 首版，见末尾 P1→P3b 对齐增量** | 🟡 待刷新 |
| [`tech-doc.md`](tech-doc.md) | 技术实现（crate 结构、依赖裁剪、构建/发布、测试、可观测） | 🟢 |
| [`onboarding.md`](onboarding.md) | 工程上手（**英文入口**，新人 mental model） | 🟢 |
| [`model-invocation-pipeline-spec-and-capability-audit.md`](model-invocation-pipeline-spec-and-capability-audit.md) | 模型调用管线规格 + 能力审计 | 🟢 |

### 2.3 使用说明（管理员 + 用户）
| 文档 | 定位 | 状态 |
|---|---|---|
| [`usage-manual.md`](usage-manual.md) | **代码级使用说明书**（A 管理员手册：部署/48 env/RBAC/端点全表/租户/预算/限流/留存/GDPR；B 用户手册：四协议/流式/错误码）。对外接入指南的事实源 | 🟢 |

### 2.4 部署与运维
| 文档 | 定位 | 状态 |
|---|---|---|
| [`deployment.md`](deployment.md) | 生产部署手册（Compose pilot + Helm GA + 供应链 + 硬化 + 监控告警 checklist） | 🟢 |
| [`runbooks/`](runbooks/) | 运维手册 ×5：`backup-recovery`、`incident-response`、`multi-region-ha`、`routing-drift`、`semantic-cache-pilot` | 🟢 |
| [`change-management.md`](change-management.md) | 变更管理流程 | 🟢 |
| [`pilot-readiness.md`](pilot-readiness.md) | pilot 上线就绪度核对 | 🟡 |

### 2.5 安全与合规
| 文档 | 定位 | 状态 |
|---|---|---|
| [`security-governance.md`](security-governance.md) | 安全治理制度（角色职责、审批链、职责分离、问责） | 🟢 |
| [`soc2-control-mapping.md`](soc2-control-mapping.md) | SOC2 控制项映射 + 证据索引 + Gap 清单 | 🟢 |
| [`risk-assessment.md`](risk-assessment.md) | 风险评估 | 🟢 |
| [`vendor-bcp.md`](vendor-bcp.md) | 供应商 / 业务连续性计划 | 🟢 |

---

## 3. 对内 · 架构决策记录（ADR）

`adr/` 共 18 篇，按编号递增。关键：

| ADR | 主题 |
|---|---|
| 0001–0003 | 数据栈（PG/sqlx/Redis）、可观测栈（Prometheus/OTLP）、留存栈（ClickHouse/S3） |
| 0004–0005 | 控制台静态托管、生产部署拓扑 |
| 0006–0007 | Guardrail PII 引擎、进程内路由引擎 |
| 0008 | GA 平台镜像供应链 + Helm |
| 0009 / 0014 | Admin RBAC 角色模型（0014 演进：财务/审计互不包含 + 内容读取正交） |
| 0010 | 协议原生路由 |
| 0011–0012 / 0016 | P5 知识抽取、挖掘降本、数据资产读层与衍生治理 |
| 0013 | 工肆 harness shell 架构 |
| 0015 | 租户归因轴 / org-scoped 管理凭证 |
| 0017 | 生成类模型接口架构 |
| 0018 | 用户账户与会话 MVP |

---

## 4. 对内 · 历史归档（📦 阶段快照，仅供溯源）

> 以下为开发过程产物——阶段计划、设计快照、一次性审计 / 基准报告。**不再维护**，反映当时状态；现行事实以 §2 权威文档 + 代码为准。

**阶段计划 / 设计**：`p0-spike-plan`、`p1.7-*`（depgraph-baseline / provider-consistency / nvidia-minimax-retest）、`p2-plan`、`p2a.3-cred-tag-inject-{design,plan}`、`p2b.1-*`（metering-ledger / streaming-metering）、`p2b.2-hierarchical-budget-{design,plan}`、`p2b.6-alert-channel-{design,plan}`、`p3-plan`、`p3b-plan`、`superpowers/plans/` + `superpowers/specs/`（各批次开发计划与设计快照）。

**审计 / 分析报告**：`security-risk-audit-2026-06-10`（45 项发现，usage-manual 多处 inline 引用其编号）、`codebase-analysis-2026-06-11`、`codebase-audit-workflow-report`、`session-habits-and-risks-report`、`atomic-audit-2026-06-17/`、`security-fixes-handoff`。

**基准 / 验证 / 调研**：`rust-feasibility-research`（可行性调查，architecture 的上游素材）、`routing-efficiency-benchmark-report` + `-v2`、`provider-smoke-verification`、`discovery-d0-spike`、`dependency-baseline`、`cc-interop-messages-repair-report`。

**控制台设计**：`console-ui-plan`、`console-export-design`、`dataflow-console-spec`（现行 PRD 见 §2.1 `console-ui-prd`）。

**其他**：`task-list`（开发任务流水）。

> 根目录 `HANDOFF.md` = 会话交接（最新运行态，root 未跟踪，非交付文档）。

---

## 5. 维护约定

1. **新增对外文档** → 放 `external/`，必须脱敏（无审计编号 / provider 名单 / 内部里程碑），并在 §1 登记。
2. **新增阶段产物**（plan/spike/audit）→ 完成后归 §4 历史归档，不混入 §2 权威区。
3. **权威文档刷新** → 更新顶部「对应代码 SHA / 日期」，与代码对齐。
4. 文档互链用相对路径，便于 GitHub / 本地双渲染。
