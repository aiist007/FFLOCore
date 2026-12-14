# ADR 0006 — Guardrail/PII 引擎形态（进程内 Rust vs Presidio sidecar）

> 版本：v1.0｜2026-06-07｜**状态：Accepted（用户 2026-06-07 拍板五项核心决策；本 ADR 据此细化为 P3④ 实现依据）**
> 范围：P3④「L2 内容安全闸（Guardrails/PII）」首次落地内容检测/脱敏引擎。落实 [`p3-guardrail-pii-design`](../superpowers/specs/2026-06-07-p3-guardrail-pii-design.md) §2/§12 决策，**取代** [`architecture.md`](../architecture.md) L2 原案「Presidio sidecar」的占位选型，作为 **④.0/④.1/④.2 实现**的工程依据。
> 决策者：J（用户，2026-06-07 拍板：①引擎=进程内 Rust ②一份 spec 涵盖整条 B ③可逆 PII=per-request 内存 map 无 AES ④fail-open 只保可用性不放 PII ⑤内部=可组合小单元链）。提案：本文。承接 ADR 0003「已在树即低成本、零新增传递 crate」方法论。

---

## 1. 背景（Context）

P2（多租户治理）与 P3a/P3b（可观测 + 内容留存）把网关补齐了治理与数据生命周期。pilot 上线前的**唯一合规阻断项**（backlog B）是 PRD §F7「模块⑦ Guardrails/PII」——在热路径上对请求/响应内容做 **PII 脱敏**（可逆/不可逆）+ **越狱/输出审核**，并按租户绑定策略。

**architecture.md L2 原案**（111–116 行）写的是「Presidio sidecar」（微软开源 PII NER 服务，独立进程，gRPC/HTTP 调用）。本 ADR 偏离该原案，记录依据与边界。

**已锁定约束**（沿用 P2/P3a/P3b 硬纪律）：

- **边界纪律**：只有 `fflocore-kernel` 可依赖 `tensorzero*`；新 L2 crate `fflocore-guardrail` 是零-TZ crate，只产中立结构 + 在 `IrRequest`/`IrResponse` 上执行的纯逻辑。
- **依赖纪律**：「已在树即低成本、零新增传递 crate」（ADR 0003 方法论）——宁可复用在树 `regex`/`sha2` 也不引重 NER/crypto SDK。
- **热路径**：最终一致 / **fail-open 不致 5xx**（旁路数据生命周期 spawn 范式不同——guardrail 是**热路径同步**改写，但故障降级而非冒泡）。
- **凭证红线**：metrics/审计**绝不**把原文 / 句柄 / 高基数维（org_id）当 label；可逆明文仅在 per-request 内存活到请求结束。

---

## 2. 决策（Decision）

### D1 — 引擎形态：进程内 Rust（可插拔 trait 留 sidecar 后门），**偏离** architecture「Presidio sidecar」原案

| 维度 | Presidio sidecar（原案） | 进程内 Rust（选定） |
|---|---|---|
| 部署 | 独立 Python 服务（额外容器 + 网络跳） | 进程内、零额外运维 |
| 依赖 | 重（spaCy/NER 模型）+ 跨进程协议 | 在树 `regex`/`sha2`，零新增传递 crate |
| 热路径延迟 | 网络往返（每请求 ≥1 RTT） | 纯 CPU 内（regex/校验），无 I/O |
| AGPL/IP 隔离 | sidecar 进程隔离论据（避免 license 传染） | **对内私有化 → 论据不成立**（不分发、无 license 传染风险） |
| 召回率 | ML NER 高召回 | 规则/校验中召回（pilot 可接受、有界类别白名单） |

**依据**：FFLO FFLOCore 是**对内私有化**部署（见 [[fflo-fflocore-overview]] 产品定调），「sidecar 进程隔离以规避 AGPL/IP 传染」这一原案核心论据**不成立**（无对外分发）。进程内方案零重依赖、pilot 最快落地、满足 F7.1–7.4。**召回率**用有界类别白名单（email/phone/卡号 Luhn/身份证/IP/key）+ 校验函数降误报来弥补；ML 高召回分类器留 GA。

**sidecar 不是被否决，是被降级为「未来后端」**：`Guardrail`/`GuardrailChain` 是 trait，sidecar 可作另一实现接入（`async` 编排已留超时包壳后门）；GA 若需 ML NER，新增 `PresidioChain: GuardrailChain` 即可，不改热路径接缝。

### D3 — 可逆 PII：**per-request 内存 map + 短句柄，无 AES/Vault/crypto crate**

可逆脱敏（surrogate → 还原）的语义边界是**单请求 req→模型→resp 往返**（pre 替换 PII 为句柄、post 从同一 `GuardrailContext.restore` 还原）。pre/post 同请求、同进程、同内存 → **不需要**外部状态 / 自包含密文 / 加密：

- 明文本就在进程内（请求即明文进网关），加密它再在同进程解密是**纯仪式**、不增加任何机密性。
- 句柄 `[[PII:EMAIL:1]]` → 原文的映射存 `HashMap<String,String>`，请求结束即 `drop`（明文不持久化）。

**化解的冲突**：引 AEAD/crypto crate（如 `aes-gcm`）会新增传递 crate 且引入密钥管理/轮换问题——与依赖纪律（ADR 0003）冲突且零收益。「存储日志后再去标识化重识别」是**另一特性**（跨请求金库 + KMS），out of scope（见 spec §0.2）。

### D4 — fail-open 哲学：**只保可用性，绝不原样放 PII**

引擎/单元 panic/超时（基础设施级故障）→ 该单元**降级到最强可用保护**（可逆 surrogate 不可用 → 退不可逆 redact → 仍不能 → 按租户 `on_failure`：默认 `redact_or_block` = 能 redact 就 redact、彻底不能就 **Block 而非放行**），链继续、落 metric + 审计，**绝不冒泡成 5xx**。

**反面教训**：对开了 PII 的租户「取不到 key → raw pass」= 把合规控制变成**泄漏放大器**。fail-open 保「不 5xx」，**不**保「放过未脱敏 PII」。仅与 PII 无关的单元（如越狱规则崩）才纯 fail-open 放行 + 审计。

### D5 — 内部结构：**可组合小 guardrail 单元 + config 有序链**

每条 guardrail（PII 规则集 / 越狱规则 / 输出审核）= 实现窄**同步**接口的小单元（regex/校验皆 CPU 内）；`GuardrailChain` 负责异步编排（fail-open 包壳 / 未来 sidecar 后端）+ per-org 策略解析。单元可独立开关 / 测试 / 度量命中率，契合 F7.1「可插拔链」。per-request `GuardrailContext` 是窄通道（仅可逆 surrogate 需要），不污染 stateless 单元。

---

## 3. 后果（Consequences）

### 正面

- **零新增传递 crate**：`regex`（原纯 TZ transitive，提升为 fflocore 直接依赖、精确 pin）+ `sha2` 0.10（tenancy key_hash 已用、在 `workspace.dependencies`）；`serde_json`/`async-trait`/`tracing` 既用。`cargo tree -p fflocore-guardrail` 断言零新 crate 名（ADR 0003 范式）。
- **热路径零网络跳**：PII 检测/脱敏纯 CPU，不引入 sidecar RTT。
- **GA 可演进**：sidecar/ML NER 作 trait 后门，不改热路径接缝即可接入。

### 负面 / 缓解

- **规则中召回**（vs ML NER 高召回）：pilot 接受；有界类别白名单 + 校验降误报；缺口文档化。**缓解**：GA 接 `PresidioChain` 后端。
- **可逆逐字回显脆弱**（D6，见 spec §5.3）：reasoning/JSON/tool/截断/安全改写会破坏句柄逐字回显 → 退化为不可逆 redact、不报错。**可逆是增益、不是合规主保证**；不可逆 redact/mask 是可靠主力。
- **带签名 reasoning 不可改**（spec §5.1 + ④.1 精化）：Anthropic thinking 带 `signature`——改 text 会破坏签名 → provider 拒收回传（破 KeepWithSignature 契约）。故 reasoning 文本**仅当 `signature.is_none()`** 才入**改写**检测面（请求 + 响应两侧一致）；带签名段**放过但审计**——请求侧带签名 reasoning 内若检出 PII，记 `fflocore_guardrail_hits_total{action="unredacted"}`（覆盖缺口可观测、ops 可告警），不改写、不阻断（spec §5.1「放过 + 审计」）。**承重事实**：模型只见脱敏输入 → 响应侧新生成的带签名 reasoning 不可能含**原始用户 PII**（至多含 surrogate 句柄，非敏感），故响应侧无需审计；请求侧历史签名 reasoning（pre-guardrail 遗留）是唯一残留风险，审计使其可见。

### 中立

- 租户策略 config-only（默认 + per-org 覆盖，boot fail-fast；仿 `RetentionTierPolicy`），不入 DB；DB 绑定留后续。

---

## 4. 备选方案（Alternatives Considered）

| 方案 | 否决理由 |
|---|---|
| **Presidio sidecar**（architecture 原案） | 对内私有化使 AGPL/IP 隔离论据失效；重依赖 + 网络跳 + 额外运维，pilot ROI 低。降级为未来 trait 后端。 |
| **可逆 PII 用 AEAD 自包含密文** | 同进程 pre/post 加密零收益（明文本就在进程内）；新增 crypto crate + 密钥轮换，违依赖纪律（D3）。 |
| **fail-open 全放行**（含 PII 单元故障 raw pass） | 把合规控制变泄漏放大器（D4）；以可用性之名牺牲合规，不可接受。 |

---

## 5. 同步动作

- [`architecture.md`](../architecture.md) L2 段加注脚：「pilot 实装=进程内 Rust（本 ADR 0006）；Presidio/ML NER sidecar 作 trait 后门留 GA」。
- spec [`p3-guardrail-pii-design`](../superpowers/specs/2026-06-07-p3-guardrail-pii-design.md) §2 决策表 = 本 ADR D1/D3/D4/D5 的展开来源（双向引用）。

---

## 相关文档

| 文档 | 关系 |
|---|---|
| [`PRD.md`](../PRD.md) | §F7 模块⑦ Guardrails/PII（F7.1–7.4） |
| [`architecture.md`](../architecture.md) | L2 分层职责（111–116，原案 Presidio sidecar；本 ADR 偏离） |
| [`p3-guardrail-pii-design`](../superpowers/specs/2026-06-07-p3-guardrail-pii-design.md) | 贯通设计 spec（§2 决策 / §3 架构 / §5 PII 引擎 / §12 本 ADR 占位） |
| [`adr/0003`](0003-retention-stack-clickhouse-s3.md) | 「已在树即低成本、零新增传递 crate」方法论来源 |

---

*ADR 0006 Guardrail/PII 引擎形态 v1.0｜2026-06-07｜FFLO·百工 FFLOCore · 智能与合规（Rust 路径）*
