# 产品需求文档（PRD）— FFLO·百工 FFLOCore（企业级 LLM 网关 / 路由系统 · Rust 路径）

> 版本：v1.1｜2026-06-09（前版 v1.0｜2026-06-02）
> v1.1 变更（外科手术式对账，**不改对内 / 私有化 / 不对外计费的定调**）：① 模块①/② 补「原生协议变体路由 + `GET /v1/models` 模型发现」（`/v1/models` 已合并 PR #79，原生协议变体路由 in-flight）；② 新增**模块⑨ 数据资产 / 知识沉淀 / 挖掘降本（规划中 · P5）**，并厘清模块⑥「数据沉淀 Vault」当前**仅为合规留存**（默认 metadata 档、无读取 API、分析为非目标）；③ §9 里程碑补 P4 已合并大件 + 新增 P5 行。
> 文档定位：产品需求（WHAT / WHY）。架构、时序、数据模型等实现细节（HOW）由 `architecture.md` / `system-design.md` 承载，本文不展开。
> 定调（不可与之矛盾）：**对内企业定制 · 私有化部署 · 不做对外计费 / 分销 / 订阅**。
> 技术路径（已决策）：**Rust 混合架构 = TensorZero(Apache-2.0) 可靠性内核嵌入复用 + 自建五层治理 + 参考 new-api(AGPL，仅 clean-room) 协议转换**。P0 去风险已完成（许可可闭源分发 GREEN；TensorZero crate 嵌入 spike A 真机跑通）。

---

## 1. 背景与目标

### 1.1 为什么做

企业进入 AI 时代后，员工散落于各类工具与模型之间，调用 LLM 的能力分散、不可控、不可审计。企业 IT / 老板面临四类核心痛点：

1. **多模型难统一**：Claude / GPT / Gemini / DeepSeek / 通义 / 智谱 / Kimi / 豆包等几十家模型，协议各异（OpenAI Chat / Responses / Anthropic Messages / Gemini），接入与切换成本高，且单一供应商不可靠（限流、5xx、区域故障）。
2. **成本不可控、不可归因**：谁、哪个部门、哪个岗位、用哪个模型花了多少钱，缺乏多维度归因；预算无法按部门 / 项目下钻管控，超支无告警。
3. **安全与合规缺口**：上游密钥明文散落、租户之间无隔离、敏感数据 / PII 无脱敏、调用无 actor 级审计留存，无法满足数据主权与合规要求。
4. **私有化交付受阻**：现有 Go 路径（new-api fork）卡在 AGPL-3.0 双授权谈判上，无法合法地把闭源、改造过的网关交付给企业客户私有部署。

FFLOCore 即为解决这四类痛点而生：**一个对内的、私有化部署的企业级 LLM 网关与治理中枢。**

### 1.2 产品愿景

> **FFLOCore — 融 Fuse · 众模之殿**
> 万种大模型如众神归位。算力、用量、数据、安全皆汇于此；融万模于一殿，构企业 AI 之根基与守护。

FFLOCore 是 FFLO·百工三层架构（百艺 Artes 应用层 → 工肆 FFLOWork 工作台层 → FFLOCore 中枢层）中的**最底层中枢**，承担「模型路由 + Token 治理 + 数据沉淀 + 安全审计」。它对员工不可见（员工经工肆 FFLOWork 调用，对网关无感），仅企业管理员 / 老板可见（内嵌于 FFLOWork Work 的 Admin 模式）。

### 1.3 在 Agent 黄金三角中的定位

FFLO 把全球顶级 AI Lab 的「Agent 黄金三角」共识首次在中国市场完整落地。FFLOCore 承载其中的**「顶级模型 Model」**一角：

| 黄金三角 | FFLO 对应层 | 本 PRD 范围 |
|---|---|---|
| **顶级模型 Model** | **FFLOCore**——多顶级模型路由 | ✅ 本文 |
| 顶级 Harness Runtime | 工肆 FFLOWork——企业级 Agent 运行时 | 范围外 |
| 趁手 Skill Library | 百艺 Artes——岗位 skill 包 | 范围外 |

FFLOCore的职责，是把「全球与国产顶级模型」以**统一、可靠、可治理、可审计**的方式，供给上层工肆 FFLOWork 与百艺 Artes 消费——成为企业 AI 的根基与守护。

### 1.4 核心目标

- **统一供给**：以一套网关聚合 40+ 海外与国产模型，对上层提供统一的四协议入口（Chat / Responses / Anthropic / Gemini）。
- **可靠供给**：复用 TensorZero 成熟可靠性内核（有序 fallback + 退避 + jitter + 流式 fallback + 动态凭证注入），把企业自研最难、最易错的一块直接拿来用。
- **可治理**：多租户 RBAC + 分层预算（组织 → 部门 → 项目 → 个人）+ 对内成本多维归因 + 超预算告警。
- **可审计、可合规**：全量调用 actor 级审计留存、分级数据留存、PII 脱敏、GDPR 删除、数据主权。
- **可私有化闭源交付**：基于 Apache-2.0 内核，合法地把闭源、改造过的网关交付给企业客户私有部署，无需披露源码。

---

## 2. 范围与非目标

### 2.1 In-Scope（本期及路线图内）

- 对内私有化部署的企业级 LLM 网关 / 路由系统。
- 多模型路由（40+ 国产 + 海外）与四协议转换（Chat / Responses / Anthropic / Gemini，经中立 IR 枢纽）。
- 可靠性 fallback（复用 TensorZero）。
- **对内**多维成本归因（账号 / 应用 / 模型 / provider）+ 分层预算管控（组织 → 部门 → 项目 → 个人）+ 超预算软 / 硬告警 + RPM/TPM 限流。
- 多租户 RBAC 与租户行级隔离、上游密钥入 KMS / Vault。
- 审计留存（actor 级、append-only）、分级内容 / thinking 留存、GDPR 删除。
- Guardrails / PII 脱敏（pre 脱敏 + post 审核）。
- 语义降本路由（简单任务 → 便宜模型，复杂任务 → 强模型）。
- 原生协议变体路由（模型别名钉住下游 provider 原生协议直出）+ OpenAI 兼容 `GET /v1/models` 模型发现。（`/v1/models` 已落地；变体路由开发中。）
- **（P5 路线图）数据资产化**：在合规留存语料之上建读取 / 检索层、企业知识沉淀、挖掘降本（语义缓存 / prompt 去重 / 离线再校准）。见模块⑨ + 独立 PRD [`p5-data-asset-prd.md`](p5-data-asset-prd.md)。

### 2.2 Out-of-Scope（明确不做）

- ❌ **对外计费 / 账单 / 分账 / 订阅 / 分销**：不向企业的终端付费方出账，不做分销控制面。计费线收窄为「对内成本归因 + 部门 / 项目预算管控 + 超预算告警」。
- ❌ **面向终端付费方的高精度并发防超卖**：内部预算管控**最终一致即可**，超用补对账，不做 #18730 级 Lua 原子扣减硬防超卖。（RPM/TPM 限流仍保留，用于防滥用 / 护上游配额。）
- ❌ **员工面工作台 / Agent 运行时 / 岗位 skill 包**：属工肆 FFLOWork 与百艺 Artes，不在本文。
- ❌ **对外 SaaS 多客户计费隔离的商业平台形态**：本产品定调为对内企业定制 + 私有化交付。

---

## 3. 用户角色与核心场景

| 角色 | 可见面 | 与网关的关系 |
|---|---|---|
| **企业管理员 / 老板** | FFLOCore Admin 面（内嵌 FFLOWork Work Admin 模式） | 配置路由 / 配额 / 审计，全局可见 |
| **部门 / 项目负责人** | Admin 面的预算 / 用量视图（受 RBAC 限定其范围） | 管控本部门 / 项目预算与用量 |
| **员工** | 仅工肆 FFLOWork（Work / Code），对网关无感 | 经 FFLOWork 调用模型，由网关代为路由 / 治理 |
| **企业 IT / 运维** | 部署与运维面 | 私有化部署、数据栈运维、密钥管理、可观测 |

### 3.1 企业管理员 / 老板（Admin 面）

- **场景 A1｜统一模型库与路由规则**：管理员在模型库中启用 / 停用模型，配置「按岗位 / 任务 / 成本 / 延迟 / 数据等级动态选模型」的路由规则，无需让员工感知底层模型差异。
- **场景 A2｜可靠性兜底配置**：管理员为关键路径配置 fallback 梯度（主模型失败自动切换到次模型），保障调用不因单一供应商故障而中断。
- **场景 A3｜全局用量 / 成本 / 审计总览**：管理员实时查看全公司用量、成本、错误率、延迟，并可按需调取任意调用的 actor 级审计记录。

### 3.2 部门 / 项目负责人（预算管控）

- **场景 B1｜分层预算设定**：负责人为本部门 / 项目设定周期预算（额度、软 / 硬阈值），超软阈值告警、超硬阈值阻断（402）。
- **场景 B2｜多维成本归因看板**：负责人按账号 / 应用 / 模型 / provider 四个维度查看本部门 / 项目的成本拆解，定位高耗费来源。
- **场景 B3｜超预算告警**：当本部门 / 项目用量逼近 / 超出预算时，负责人收到告警（最终一致，超用补对账）。

### 3.3 员工（经 FFLOWork 调用，对网关无感）

- **场景 C1｜透明调用**：员工在 FFLOWork Work / Code 中正常使用 AI，请求经其个人 VirtualKey 鉴权后由网关路由到合适模型，员工无需知道用的是哪家模型。
- **场景 C2｜无感降本**：语义降本路由在后台自动把简单请求路由到便宜模型、复杂请求路由到强模型，员工无感、质量不降。
- **场景 C3｜无感合规**：员工输入中的 PII 在 pre 阶段自动脱敏、输出在 post 阶段自动审核，员工无需手动处理。

### 3.4 企业 IT / 运维（私有化部署 / 运维）

- **场景 D1｜单容器 / 私有化部署**：IT 在企业内网用一套部署件（含 PG / Redis / ClickHouse / 对象存储 / KMS）起完整网关，数据不出企业边界。
- **场景 D2｜上游密钥安全托管**：IT 把各 provider 真实密钥录入 KMS / Vault，网关运行时按租户动态注入，密钥绝不明文落库、绝不暴露给员工。
- **场景 D3｜国内网络落地**：IT 在国内网络环境下，经 crates.io 镜像完成构建 / 升级（Rust 路径的运维前提）。

---

## 4. 功能需求（八大模块 + 规划中模块⑨）

> 优先级：**P0** 已完成去风险 / 地基；**P1** MVP；**P2** 多租户治理（关键路径）；**P3** 智能与合规；**P5** 数据资产化（规划中，模块⑨）。
> 来源标注：「复用 TensorZero」= 直接嵌入复用；「自建」= FFLO 自研；「参考 new-api」= clean-room 架构参考（绝不移植 AGPL 代码）。

### 模块① 多模型路由（40+ 国产 + 海外）

| 编号 | 需求 | 优先级 | 来源 | 验收标准 |
|---|---|---|---|---|
| F1.1 | 统一模型库：可启用 / 停用 40+ 海外与国产模型 | P1 | 复用 TensorZero（provider）+ 自建（模型库管理） | Admin 面可见模型清单；启用后可被路由命中 |
| F1.2 | 声明式条件路由：按岗位 / 任务 / 成本 / 延迟 / 数据等级选模型 | P2 | 自建 | 给定请求上下文，命中预期模型；决策落日志 |
| F1.3 | 加权 / 延迟负载均衡 + 渠道冷却 | P1 | 复用 TensorZero | 多渠道按权重 / 延迟分流；故障渠道冷却后恢复 |
| F1.4 | 动态按租户凭证注入（运行时按 VirtualKey 注入真实 provider key） | P1 | 复用 TensorZero（`dynamic::`）+ 自建（租户映射） | 同一模型不同租户用各自密钥；密钥不串租户 |
| F1.5 | 原生协议变体路由：模型别名 `base#protocol` 钉住下游 provider 原生协议直出（如 `mimo-v2.5#anthropic` 走 Anthropic messages） | P3 · 🔣 **in-flight**（开发中，见协议原生路由开发线） | 自建 | 变体命中即以该 provider 原生协议出栈；内部 `#` 变体名不暴露给客户端（已由 `/v1/models` 过滤兜底，见 F2.6） |

### 模块② 协议转换（Chat / Responses / Anthropic / Gemini IR）

| 编号 | 需求 | 优先级 | 来源 | 验收标准 |
|---|---|---|---|---|
| F2.1 | 四协议入口：`/v1/chat/completions`、`/v1/responses`、`/v1/messages`（Anthropic）、Gemini 入口 | P1 | 自建（TensorZero 仅 OpenAI 兼容，是最大缺口） | 四个入口均可收发；SSE 流式可用 |
| F2.2 | 中立 IR 枢纽（hub-and-spoke，O(M+N)）：provider ↔ IR ↔ provider | P1 | 自建（IR crate）+ 参考 new-api（RelayFormat 枚举 clean-room 重写） | 任意入口协议 ↔ 任意下游 provider 互转一致 |
| F2.3 | Chat ↔ Responses 精确映射（`messages→input`、`system→instructions`、`choices→typed output`、`output_text` HTTP 层合成、`previous_response_id` 有状态会话） | P1 | 自建 + 参考 new-api（已原生 Responses，作加固参考） | 一致性测试套（表驱动）全过；有状态会话回放正确 |
| F2.4 | reasoning / thinking 跨轮回传策略表（**按 provider 而异**：DeepSeek-V4-thinking / doubao-thinking 回传，R1 / o 系列剥离） | P1（最高风险，RED 先行） | 自建（策略表）+ 参考 new-api（字段透传） | 复现并通过 #27946 类回归；默认关 = 字节级回退；keep / strip 两侧单测过 |
| F2.5 | provider 非通用特性作 IR 扩展 + lossy 标记（cache_control / thinking_budget / encrypted_reasoning） | P3 | 自建 | IR 往返无损 / 有损可标记；扩展不破坏规范线 |
| F2.6 | OpenAI 兼容模型发现 `GET /v1/models`（vkey 鉴权 + `allowed_models` 白名单交集 + 剔除内部 `#` 变体名） | P3 · ✅ **已合并**（PR #79） | 自建 | 客户端可发现自己可用的模型清单；内部协议变体名不泄露 |

### 模块③ 可靠性 fallback

| 编号 | 需求 | 优先级 | 来源 | 验收标准 |
|---|---|---|---|---|
| F3.1 | 有序 fallback 梯度（主 → 次模型，429 / 5xx / timeout 触发） | P1 | **复用 TensorZero**（承重墙，已 spike 跑通） | 杀掉主 provider，自动落到次 provider 并返回 |
| F3.2 | 截断指数退避 + jitter（~5 次重试） | P1 | 复用 TensorZero | 重试间隔符合退避 + 抖动；不雪崩上游 |
| F3.3 | 流式 fallback（SSE 流中途切换保留） | P1 | 复用 TensorZero（源码单测背书） | 流式调用主失败后续 token 由次 provider 接续 |
| F3.4 | 多级超时 | P1 | 复用 TensorZero | 连接 / 首字节 / 整体超时分级生效 |

### 模块④ 多维计费 / Token 治理（对内归因 + 预算管控）

> ⚠️ 收窄定调：对内成本归因 + 部门 / 项目预算管控 + 超预算告警，**最终一致即可**；不做对外账单 / 高精度防超卖。

| 编号 | 需求 | 优先级 | 来源 | 验收标准 |
|---|---|---|---|---|
| F4.1 | 每请求 token 计数（input / output / reasoning / cached）+ 成本计算 | P2 | 自建 + 复用 TensorZero（tag_key scoping）| golden 计费用例（含 reasoning / cached token）准确 |
| F4.2 | 四维成本归因（账号 / 应用 / 模型 / provider） | P2 | 自建（数据模型参考 new-api） | 看板按四维拆解；渠道 / 令牌维度可聚合 |
| F4.3 | 分层预算（组织 → 部门 → 项目 → 个人），软阈值告警 / 硬阈值阻断 | P2 | 自建 | 超硬阈值 → 402；超软阈值 → 告警（幂等一次） |
| F4.4 | RPM/TPM 限流（防滥用 / 护上游配额） | P2 | 自建（Redis 滑窗） | 超 RPM/TPM → 429；按 key 隔离 |
| F4.5 | 官方价目录（随二进制分发、开箱官方价计费、零 DB 灌价） | P2 | 自建 | 未配价模型不再走兜底超收；价目录可代码维护 |
| F4.6 | 读侧对账（账面 vs 实付双口径，超用补对账） | P2 | 自建 | 对账 job 产出差异报表；最终一致 |

### 模块⑤ 多租户 RBAC

| 编号 | 需求 | 优先级 | 来源 | 验收标准 |
|---|---|---|---|---|
| F5.1 | 租户层级数据模型：Organization → Team(部门) → Project(岗位) → VirtualKey(个人) | P2 | 自建（TensorZero 仅 namespace 隔离，是硬缺口） | 四层均为预算 / 配额 / 限流执行点 |
| F5.2 | VirtualKey 三合一（鉴权 + 归因 + 限流），持 hash 密钥 / 模型白名单 / 预算 / RPM-TPM / 租户外键 | P2 | 自建 | VirtualKey 绝不暴露真实 provider key |
| F5.3 | 细粒度 RBAC（admin 角色与权限） | P2 | 自建（casbin-rs 等） | 角色权限校验生效；越权被拒 |
| F5.4 | 租户行级隔离（以 org_id 为根强制下钻，所有查询路径覆盖） | P2（High 风险） | 自建 | 跨租户越权读写用例全部被拒 |

### 模块⑥ 审计留存

| 编号 | 需求 | 优先级 | 来源 | 验收标准 |
|---|---|---|---|---|
| F6.1 | actor 级审计（actor / action / target / ts，append-only 不可篡改） | P2 起步 / P3 完善 | 自建（TensorZero 仅推理级 observability，无 actor 归因） | 审计记录不可改；可按 actor / target 检索 |
| F6.2 | 全量 req / resp / thinking 分级留存（off / metadata / full 档位） | P3 | 自建 + 复用 TensorZero（推理 observability / ClickHouse） | 三档位生效；大 body / thinking 入对象存储 |
| F6.3 | 分级留存生命周期（热 ClickHouse / 冷 S3 / 脱敏档） | P3 / P4 | 自建 | 到期清理；冷热分层生效 |
| F6.4 | GDPR 删除（按 tenant / trace_id 级联删 DB + 对象存储） | P3 / P4 | 自建 | 级联删除无残留 |
| F6.5 | 可观测导出（OTLP / Prometheus / Grafana） | P3 | 自建 + 复用 TensorZero | span 贯穿 relay；`/metrics` 可抓 |

> 现状注记：F6.2 当前实现（P3b）默认 `metadata` 档、**只写不读（无查询 / 回放 API）**、分析挖掘为**明确非目标**——它是合规取证档案。把留存升级为「可挖掘的数据资产」是独立的**模块⑨ / P5**（见 [`p5-data-asset-prd.md`](p5-data-asset-prd.md)）。

### 模块⑦ Guardrails / PII

| 编号 | 需求 | 优先级 | 来源 | 验收标准 |
|---|---|---|---|---|
| F7.1 | 可插拔 Guardrail 链（pre 脱敏 + post 审核） | P3 | 自建（TensorZero 完全无） | 链可配置；fail-open 不致 5xx |
| F7.2 | PII 脱敏：可逆（encrypt → surrogate → decrypt，AES 金库）/ 不可逆（redact / hash / mask） | P3 | 自建 + Presidio sidecar | 可逆往返正确；不可逆不可还原 |
| F7.3 | 越狱 / 内容审核检测 | P3 | 自建 | 越狱样本被拦；正常请求放行 |
| F7.4 | 租户策略绑定（Guardrail 策略按 owner 绑定） | P3 | 自建 | 不同租户应用不同策略 |

> 架构红线：可逆 PII 金库 / 专有算法走 **sidecar**，把 AGPL 边界圈在参考实现之外（专有 IP 不外泄）。

### 模块⑧ 语义降本路由

| 编号 | 需求 | 优先级 | 来源 | 验收标准 |
|---|---|---|---|---|
| F8.1 | 语义 / 成本路由：简单任务 → 便宜模型，复杂任务 → 强模型 | P3 | 自建（全自研空白区，移植 RouteLLM / vLLM SR / FrugalGPT 作分类 sidecar） | A/B 对照下降本且质量不显著下降 |
| F8.2 | 路由决策可回落（失败回落原渠道选择） | P3 | 自建 | 决策失败时回落基线、不中断 |
| F8.3 | 决策落 span / 日志 + shadow → 灰度上线 | P3 | 自建 | 决策可观测；先 shadow 观察真实流量收益再灰度 |
| F8.4 | 漂移监控 | P3 / P4 | 自建 | 路由质量漂移可监控、可再校准 |

### 模块⑨ 数据资产 / 知识沉淀 / 挖掘降本（规划中 · P5）

> 🆕 新增线（2026-06-09，待独立 PRD 立项）。**与模块⑥的边界**：模块⑥把全量 req/resp/thinking 落库是为**取证 / 合规 / GDPR**——当前实现（P3b）默认 `metadata` 档、大对象入 S3 须开 `full` 档、且**只写不读（无查询 / 回放 API），分析挖掘明确列为非目标**。本模块⑨是在该留存语料**之上**新建**数据资产化**能力，把沉淀数据二次利用：使「经验沉淀为企业知识」「靠历史数据省 token」两个产品诉求落地。当前为空白。

| 编号 | 需求 | 优先级 | 来源 | 验收标准 |
|---|---|---|---|---|
| F9.1 | 留存语料读取 / 检索 / 回放 API（填补 P3b「只写不读」缺口） | P5 | 自建 | 可按租户 / trace / 时间 / 模型检索并回放留存内容 |
| F9.2 | 知识沉淀**底座**：高质量问答 / 经验抽取 → 结构化知识条目（带来源 trace + 租户归属），经版本化 API 供上层 Artes / FFLOWork 消费（**FFLOCore不建知识库前台**） | P5 | 自建 | 沉淀语料可聚类 / 抽取为知识条目，经 API 供上层复用 |
| F9.3 | 挖掘降本：语义缓存（近似请求命中免调模型）+ prompt 去重 / 压缩 + 高频模式离线再校准 | P5 | 自建 | A/B 下 token / 成本可量化下降，与实时语义路由（模块⑧）互补而非重叠 |

> ⚠️ 前置条件：(1) 留存须实际开到 `full` 档且 ClickHouse / S3 已配，否则输入 / 输出 / thinking 原文根本未落库；(2) 须先建 F9.1 读取层。**详尽设计见独立 PRD [`p5-data-asset-prd.md`](p5-data-asset-prd.md)**（三项立项决策已拍：诉求分阶段 / 隔离+opt-in+脱敏红线 / FFLOCore只做数据底座）。

---

## 5. Provider 覆盖清单（目标 40+）

> 接入策略（已决策）：**先全量走 OpenAI 兼容 shim（快但有损：无逐厂商鉴权 / 怪癖处理）→ 按一致性测试结果对高频 / 高怪癖厂商升级为原生 Rust adaptor。** 国产线可参考 new-api 已实证的约 37–40 个 adaptor（clean-room）。

### 5.1 TensorZero 原生覆盖（约 18–19 家，开箱）

| 类别 | provider |
|---|---|
| 海外主流 | OpenAI、Anthropic、Google Gemini / Vertex、AWS Bedrock、Azure OpenAI、Mistral、Cohere、Together、Fireworks、Groq、xAI、OpenRouter 等（以最新 release 为准） |
| 中国源（原生仅一家） | **DeepSeek** |

### 5.2 OpenAI 兼容 shim（先接，有损）

> 国产厂商绝大多数提供 OpenAI 兼容端点，可先经 shim 快速接入；缺点是无逐厂商鉴权与怪癖处理。

| 国产 provider | 备注 |
|---|---|
| 通义 Qwen 系 | OpenAI 兼容；高频，建议优先升级原生 |
| 智谱 GLM | OpenAI 兼容 |
| 文心 一言（百度） | 鉴权怪癖，建议升级原生 |
| Kimi（月之暗面） | OpenAI 兼容 |
| MiniMax | OpenAI 兼容 |
| 零一万物 Yi | OpenAI 兼容 |
| 豆包 Doubao（火山 volcengine） | thinking 模型命名怪癖（名字内含 `thinking`），与 reasoning 策略表联动 |
| 硅基流动 SiliconFlow | 聚合源，OpenAI 兼容 |
| 腾讯混元 | OpenAI 兼容 |
| 小米 MiMo | 已 pilot 验证（官方上游） |

### 5.3 需自建原生 adaptor（按一致性测试结果升级）

- 升级判据：**高频调用** 或 **高怪癖**（逐厂商鉴权 / 非标字段 / function calling 差异 / reasoning 回传差异）。
- 优先级建议：通义 Qwen 系、文心、豆包 Doubao（thinking）等先升级原生，保障无损与计费准确。

> ⚠️ 协议覆盖 CAVEAT：参考 new-api 时，Responses 转换在上游标 🚧、Gemini→OpenAI 不支持 function calling——这些缺口由 FFLO 自建 IR 补齐，不依赖参考实现的完整度。

---

## 6. 非功能需求

| 类别 | 需求 |
|---|---|
| **性能** | 网关自身开销低（TensorZero 自测 <1ms p99@10k QPS，单机 + mock，非端到端）；注意端到端体感主要由 provider 延迟（500–3000ms）决定，网关开销差异不显著。SSE 流式低首字节延迟。 |
| **可用性** | 渠道级冷却 + fallback 保障单供应商故障不中断；P4 目标多区 HA（有状态存储为长板）。 |
| **安全** | 上游密钥入 KMS / Vault，按 id 引用、运行时动态注入，绝不明文落库；VirtualKey 持 hash 密钥，绝不暴露真实 provider key；密钥轮换支持双 key 并存灰度。 |
| **数据隔离** | 租户行级隔离（以 org_id 为根强制下钻），跨租户越权读写被拒。 |
| **合规** | actor 级 append-only 审计、分级留存、GDPR 级联删除、数据主权（数据留企业自有库 / 对象存储，不出企业边界）；P4 对齐 SOC2 控制（流程 + 技术）。 |
| **私有化部署** | 单套部署件起完整数据面 + 控制面（PG + Redis + ClickHouse + S3/R2 + KMS）；可闭源交付企业客户，无需披露源码（Apache-2.0 内核）。 |
| **国内网络前提** | **Rust 路径必须配 crates.io 镜像**（rsproxy.cn / USTC 稀疏镜像）+ `git-fetch-with-cli`，否则约 475 个传递 crate 在国内网络无法落地（直连 crates.io 建连 ~11.8s/次会卡死）。这是 Go 路径不存在的一项运维前提。 |

---

## 7. 约束与依赖

### 7.1 许可红线（已 P0 核验）

- **TensorZero = Apache-2.0**：逐字未改、无隐藏限制性子许可、无 copyleft 依赖污染（cargo-deny CI 强制）。✅ **可嵌入闭源二进制、私有化分发、无需披露源码**（去风险 ① GREEN，HIGH）。
  - 归属义务：二进制分发只需随产品附 Apache-2.0 LICENSE 文本 + 保留版权声明；商标不授予 → FFLO 用自有品牌分发，不得以「TensorZero」名义营销。
  - 律师须最终确认（工程尽调非法律意见）：对精确 pinned commit 跑 `cargo deny check licenses` + `cargo license`（及 UI npm license 扫描）、确认 TensorZero 商标状态、确认各 provider SDK / fixtures 条款。
- **new-api = AGPL-3.0**：其 Go 源码**只能 clean-room 参考**（字段映射 / 渠道管理 / 计费数据模型作架构参考），**绝不链接或移植进 Rust 二进制**，否则触发 AGPL 传染。
- **专有 IP 走 sidecar**：语义路由算法、可逆 PII 金库等专有价值经独立服务 / sidecar、网络 / IPC 解耦，把 AGPL 边界圈在参考实现之外。

### 7.2 TensorZero 嵌入依赖（已 P0 决策走 spike A）

- **走 spike A（crate 嵌入）**：`ClientBuilderMode::EmbeddedGateway`，进程内零 infra 可跑，fallback 梯度真机触发（已实测）。
- **强制缓解三条**：
  1. 必配 crates.io 镜像 + `git-fetch-with-cli`（见 §6 国内网络前提）。
  2. **git 依赖 pin 死 rev**：TensorZero 未发布 crates.io（占位 squat 0.0.0）、`tensorzero-core` 无 semver / 稳定性承诺 → 锁版本、升级走灰度、预期 break。
  3. P1 裁依赖图：若只需 inference + routing + fallback，直接依赖 `tensorzero-core` 或用 feature 砍掉 optimizer / eval 线（deno_core 等），压减约 475-crate 图（减小二进制 / 审计 / 编译面）。
- **退路 spike B**：若供应链 / 编译重量在 CI / 交付中不可接受、或需硬 semver 契约 → TensorZero 作下游进程（Docker sidecar），L0–L3 在前包裹（功能等价，多一跳网络 / 部署件）。

### 7.3 数据栈依赖

- Postgres（租户 / 预算 / key / 策略）+ Redis（限流 / 计数 / PII 金库）+ ClickHouse（推理 + 审计 append-only）+ S3/R2（大 body / thinking）+ KMS/Vault（凭证）——与 TensorZero 原生栈对齐。
- ⚠️ 待决策：ClickHouse 写入路径（直接批量写入器 vs 先 PG 再 ETL），见 §10。

---

## 8. 成功指标

| 维度 | 指标 |
|---|---|
| **覆盖** | 接入 provider 数 ≥ 40（海外 + 国产）；四协议入口全部可用并通过一致性测试。 |
| **可靠性** | 单供应商故障时 fallback 成功率 ≥ 99%；reasoning 跨轮回传 #27946 类回归 100% 通过。 |
| **性能** | 网关自身 p99 开销在可接受阈值内（以 spike B 真实压测基线为准，非厂商自测值）；流式首字节延迟达标。 |
| **治理** | 四维成本归因覆盖 100% 调用；分层预算硬阈值阻断准确率 100%；跨租户越权用例 0 通过（全部被拒）。 |
| **合规** | actor 审计覆盖 100% 调用且不可篡改；GDPR 删除级联无残留；密钥 0 明文落库。 |
| **降本（P3）** | 语义降本路由在真实流量 A/B 下达成可量化 token / 成本下降，且质量指标无显著回退。 |
| **交付** | 可闭源私有化交付企业客户、无需披露源码（许可合规存档完成）。 |

---

## 9. 里程碑

> 五层 = L0 入口/边缘 · L1 协议转换(IR) · L2 Guardrails/PII · L3 路由 & 语义降本 · L4 可靠性内核(复用 TensorZero) · L5 计量/计费/治理 · L6 审计/留存/可观测。

| 阶段 | 目标 | 关键交付 | 状态 |
|---|---|---|---|
| **P0｜基座决策与去风险**（1–2 周） | 验证许可可闭源分发 + TensorZero 可嵌入性 | 许可合规备忘（GREEN）· spike A 嵌入探针真机跑通（进程内零 infra + fallback 触发）· 构建成本数据（~475 crate）· A/B 决策（走 A） | ✅ **已完成** |
| **P1｜MVP**（3–5 周） | 补最大缺口：四协议 IR 入口 + 多 provider + 复用可靠性 + reasoning 策略表 | L0 四协议入口网关（axum/tower）· L1 IR crate · L4 接 TensorZero 嵌入内核 · #27946 类回归测试 · provider 接入矩阵 + 一致性报告 | ✅ **已完成**（44 家矩阵 PR #30，一致性 + live 烟测 PR #42/#44/#47） |
| **P2｜多租户治理**（4–6 周，关键路径） | 补 RBAC / 多租户 / 计费缺口 | L5：Org→Team→Project→VKey 层级 + 行级隔离 + casbin-rs · 四维账本 + 分层预算 + RPM/TPM · KMS + dynamic 注入 · 官方价目录 · L6 actor 审计起步 | ✅ **已完成**（除 F4.6 读侧对账未建；细粒度 RBAC PR #46/#50） |
| **P3｜智能与合规**（5–7 周，3 路并行） | Guardrails/PII + 语义降本路由 + 审计可观测 | L2 Guardrail 链 + Presidio sidecar · L3 语义路由（shadow → 灰度）· L6 actor 审计 + 内容留存 + OTLP/Prometheus/Grafana | ✅ **已完成**（Guardrail/路由均进程内自建，ADR 0006/0007；除 F8.4 漂移监控为部分） |
| **P4｜加固与平台化**（4–8 周首切） | 生产级合规 / 自助 / HA | 分级留存 + GDPR/SOC2 · IR 扩展（cache_control / thinking_budget）· 自助 UI · 多区 HA | 🔵 **大部分完成**（分级留存/GDPR/SOC2 控制映射+流程文档/IR 无损面/控制台并入 main/GA 平台化/生产部署 bundle 均 ✅；**多区 HA 未做**；F4.6 读侧对账未建） |
| **P5｜数据资产化**（规划中） | 把合规留存语料升级为可挖掘的数据资产 | 留存读取/检索层（F9.1）· 知识沉淀企业知识库（F9.2）· 挖掘降本：语义缓存 + prompt 去重 + 离线再校准（F9.3） | 🆕 **PRD 已立**（[`p5-data-asset-prd.md`](p5-data-asset-prd.md) v0.1；对应模块⑨；分期 P5.0 核查→P5.1 读取层→P5.2a 知识∥P5.2b 降本） |

---

## 10. 风险与开放问题

### 10.1 风险

| 严重度 | 风险 | 涉及模块 | 缓解 |
|---|---|---|---|
| **Critical** | reasoning 跨轮回传错配 / #27946 回归（爆炸半径 = 所有 reasoning 模型 × 多轮） | ② 协议转换 | RED 先行；按 provider 策略表；开关默认关 = 字节级回退；canary |
| **Critical** | AGPL 专有 IP 外泄（金库 / 路由算法随参考实现暴露） | ⑦ Guardrails / ⑧ 语义路由 | 专有逻辑走 sidecar / IPC 解耦；new-api 仅 clean-room 参考 |
| **High** | 租户行级隔离遗漏 = 跨租户泄漏（每个资源各自 `Where(org_id)`，漏一处即泄漏） | ⑤ 多租户 | 以 org_id 为根强制下钻；越权用例全覆盖；全资源隔离是大型后续工作 |
| **High** | TensorZero 供应链 / 升级风险（未发 crates.io、无 semver、~475 crate 图） | L4 内核 | pin 死 rev；裁依赖图；升级灰度；spike B 兜底 |
| **High** | Guardrail / 语义路由热路径延迟 | ⑦ / ⑧ | 超时 + 熔断 + fail-open；保守阈值；span 埋点 |
| **Medium** | 计费漂移（对内最终一致，超用补对账） | ④ 计费 | 对账 job；golden 计费用例；shadow billing（不做硬防超卖） |
| **Medium** | OpenAI 兼容 shim 有损（逐厂商鉴权 / 怪癖未处理） | ① / ⑤ provider | 一致性测试驱动，对高频 / 高怪癖厂商升级原生 adaptor |
| **Medium** | 国内网络拉不动依赖 | 构建 / 运维 | 强制 crates.io 镜像 + `git-fetch-with-cli`（生产沿用） |

### 10.2 开放问题（需进一步决策）

1. **ClickHouse 写入路径**：直接批量写入器（贴近原意）vs 先落 PG 再 ETL 进 ClickHouse？P3 前定；在此之前 ClickHouse 在 dev 栈作「预留」。
2. **国产 provider 升级节奏**：哪些厂商先升级原生 adaptor？以一致性测试 + 调用频次数据驱动。
3. **语义降本路由 ROI**：所有被调查 Rust 项目均无现成实现，需全自研——建议先 shadow 观察真实流量收益再灰度，避免过早投入。
4. **IR 无损建模边界**：如何无损建模各家差异特性（cache_control / thinking_budget / encrypted_reasoning）？推迟到 P4 作 IR 扩展 + lossy 标记。
5. **TensorZero 嵌入深度**：长期是否维持 crate 深度嵌入（spike A），还是在维护成本不可接受时退回 sidecar（spike B）？随升级体验复评。

---

## 相关文档（同目录）

- `architecture.md` — 系统架构（五层 L0–L6 分层、数据面 / 控制面分离、TensorZero 嵌入拓扑、AGPL 边界）。
- `system-design.md` — 系统设计（时序、核心数据模型 Organization→Team→Project→VirtualKey、IR schema、各模块详细设计）。
- `tech-doc.md` — 技术文档（crate 选型、依赖图裁剪、镜像与构建、KMS 集成等工程细节）。
- `task-list.md` — 任务清单（P1–P4 实施卡、批次排程、退出标准）。
- 上游输入：`rust-feasibility-research.md`（Rust 路径可行性调查）、`p0-spike-plan.md`（P0 去风险结论 + A/B 决策）、`../../FFLO产品架构总览.md`（产品愿景与三层架构）。

---

*版本：v1.1｜2026-06-09（前版 v1.0｜2026-06-02）｜FFLO·百工 FFLOCore · 产品需求文档（Rust 路径）*
