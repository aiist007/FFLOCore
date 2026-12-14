# 缓存亲和多 key 负载均衡 · 架构蓝图 v2

> **⛔ 结论（2026-08-04 Phase 0 实验后）：对商汤池 NO-GO，本蓝图归档不实施。**
> 实验（scripts/cache_isolation_probe.py，12 轮，7 把物理互异 key——值哈希去重核过，计费字段 `prompt_tokens_details.cached_tokens` 直读）证实商汤 prompt cache **并非严格按 slot 隔离**：每轮唯一 nonce 前缀下，冷发 12/12 全 0（负对照有效）；跨 slot 探针 **6/12 命中 4096 cached tokens**（4 轮出现「同 key 复发 miss、跨 key 反而 hit」）——若按 key 隔离，跨 slot 命中应为 0。**判定依据即此：观察到跨 slot 复用 ⇒ 按 §0 fail-safe 判 NO-GO**，`sensenova=CrossSlotShared(禁用粘性)` 回填矩阵。辅助观察（推断，非定论）：命中率随该前缀累计写入次数上升（第 2/3/4 发 = 58%/50%/83%，非严格单调），且同 key 复发也随机 miss（7/24）——提示形态为后端分片共享缓存、命中主要由落片决定而非 key 身份；但固定 X→X→Y→X 序列使 key 身份与请求序号混淆，「命中与 key 身份完全无关」「RR 完全不损失缓存收益」需同序号 AB/BA 对照才能严格成立，本轮未做（NO-GO 判定不依赖这两条强命题）。本蓝图保留作为：其他 provider 未来实测按 key 隔离时的现成设计 + Phase 0 实验方法模板。
>
> 状态：设计稿（v2，**已归档**）。v1 由 deep-research workflow 产出（105 agent / 22 源 / 25 条声明三票对抗核验），经 codex 0.144.5 对照仓内代码对抗审查判 REDESIGN（3 P0 / 10 P1 / 4 P2）；本 v2 逐条吸收。
> 背景：同模型 7 把商汤 key 已有逐请求 round-robin 轮换（#384）、per-key 失败指标（#390）、per-key AIMD 退避（#395）、轮换跳过退避死 key（#399），压测证实商汤 per-key 独立限流。增量问题：纯 RR 把同一会话打散到 7 个账号，若上游 prompt cache 按 key 隔离则命中被打穿。

## 0. go/no-go 前提（Phase 0 实验闸）

- 已核实：Anthropic prompt cache = **workspace 级**隔离（官方文档明说不按 API key）；OpenAI 官方仅保证「不跨 organization 共享」，**不能反推同 org 内跨 project/key 必共享** → 矩阵标 `Unverified`（codex P1-8）。
- 商汤 SenseNova 粒度无公开文档。Phase 0 实验的结论命名为 **cross-slot cache sharing**（我们只能证明「手里这几把 key 之间是否共享」，无法区分账号/workspace/套餐域哪一层隔离，作 go/no-go 足够；codex P1-9）。
- fail-safe：粒度 Unknown/Unverified 的 provider 一律禁用粘性。若商汤 cross-slot 共享 → 整个功能终止，只留隔离矩阵文档。

## 1. 范围裁剪（v2 关键变化）

**MVP 严格限定单-provider 模型**（codex P0-1）。原因：网关只在 `build_kernel_request` 一次性解析凭证交给 `kernel.infer`，TensorZero 内核内部完成全部 failover/重试，**没有「某次尝试失败后重选 key」的回调**（ingress.rs:438/448、fflocore-kernel/src/lib.rs:629）。混链（如 `deepseek-v4-flash = sensenova→nvidia`，providers.toml:207）下：

- 「failover 重试换 key 绕过粘性」不可实现；
- 混链成功会掩盖首 provider 失败，甚至对选中的 sensenova slot 误记成功（ingress.rs:1174/1183 现状即如此，#395 已知保守面）；
- sensenova 尝试结束时无法准确释放 in-flight。

因此：粘性调度只对 `routing` 长度为 1 且该 provider 属于轮换池的模型启用（如 `sensenova-6.7-flash-lite`）；混链模型硬旁路走现状 RR。**解除此限制的前提是内核契约上浮 per-attempt 事件**（列为 Phase 5 可选项，不做进 MVP）。

## 2. 算法（v2 关键变化：放弃 CH-BL，改 rendezvous hash + slot 闸）

v1 的 CH-BL 负载模型自相矛盾（codex P0-2）：容量上界 ⌈c·m/n⌉ 中 m 若为瞬时 in-flight，全局并发波动会让同一 StickyKey 在主 key/备胎间漂移，恰好破坏亲和。v2 拆成两个正交概念：

1. **稳定主归属 = rendezvous hash（HRW）**：对 (AffinityKey, slot_i) 打分排序得到**该 AffinityKey 专属的确定性候选序列** `[s3, s7, s1, ...]`。天然性质：
   - 序列与全局负载无关 → 无漂移；
   - 每个 AffinityKey 的候选序列是独立伪随机排列 → 溢出落点分散，**天然满足调研结论「溢出必须随机跳、不能环序顺延」**（AAAI 2021：线性顺延级联溢出 vs 随机跳差 12×–118× 额外 miss），无需单独实现 RJ；
   - 增删 slot 只影响以该 slot 为首选的 key（≈1/n），迁移面最小。
2. **溢出/健康闸 = per-slot 并发上限 + AIMD 退避**：沿候选序列取第一个「未被 AIMD 退避（`backed_off_slots`，#399 已有只读探针）且 in-flight < slot_cap」的 slot。全部不可用 → 回落现有「RR+跳退避」路径。
   - `slot_cap` 静态配置起步（如 ceil(观测峰值并发/n)×1.5），Phase 3 数据定版；
   - in-flight **只作并发保护，不作负载均衡信号**（codex P1-10：单计数无法表达长流/大 prompt 的 TPM 差异）；速率维度继续由 AIMD 负责，必要时 Phase 3 加 EWMA 服务时间参考。
   - 竞态说明：`load→compare→increment` 不做全局原子；cap 是软上界（瞬时可能超 1-2），可接受——硬性速率保护在 AIMD 与上游自身限流，cap 只防持续性倾斜。

**降级链**（每一跳确定性）：候选序列首个健康未满 slot → 全序列不可用回落 RR+跳退避 → AIMD `admit` 若在「选择与 admit 的窗口」内拒绝（slot 中途进退避，codex P1-3），**在 ingress 重选下一候选再 admit，最多 n 次**，全拒才对客户端 429（明确写入行为，不改 AIMD 本体）。

## 3. 亲和键与作用域（v2 关键变化）

**AffinityKey = keyed_hash(org_scope, rotation_pool_base, effective_model, sticky_material)**（codex P0-3）：

- `org_scope`：与 AIMD 同口径（org_id 或 `__shared__`；强制 BYOK 下不同 org 同 slot 名是不同物理 key，credentials.rs:350，绝不能混池）；
- `rotation_pool_base`：如 `sensenova_api_key`（成员数组可能含重复实现加权 RR，state.rs:692——**先去重物理 slot 再作候选集**，codex P2-1；MVP 池无重复，去重是防御性）;
- `effective_model`：AIMD 退避键含 model（adaptive.rs:103），亲和作用域必须同阶——一把账号在 A 模型退避不等于 B 模型不可用（codex P1-4）；
- `sticky_material` 三级优先：
  1. 显式 session header：定名 `x-fflocore-affinity`，限长 128、charset `[A-Za-z0-9._-]`，四协议入口统一提取点（handlers.rs 四 handler 目前只透传有限 header，需加一条；codex P1-6）；
  2. `previous_response_id`（IR 已有字段，ir.rs:19/44）：查上一响应的 affinity 映射继承其 slot;
  3. 请求体推导：**MVP 只用「原始稳定前缀哈希」（system prompt + 首条 user message 原文，不做剥离规范化）**——「剥离 system-reminder」不预设进正式规则：上游按真实前缀匹配，路由侧剥离动态段可能把上游互不命中的请求聚到同一 key 白占容量（codex P2-2）；剥离变体只进 shadow 对比，用数据说话。
- 显式 id 一律先混入 org/pool 做 keyed hash（BLAKE3 keyed，进程随机密钥），**原文绝不入日志**。

## 4. 选择时机与生命周期（v2 关键变化）

- **生产接入点是 `resolve_credentials_tracked`**（credentials.rs:315/335；`resolve_credentials` 是测试 wrapper——v1 写错，codex P1-1）。
- **两阶段选择**（codex P1-1）：轮换现状发生在 L0 exact-cache 查询之前（ingress.rs:620/641），本地缓存命中的请求会污染亲和映射与 in-flight。v2：
  1. 解析阶段：只解析候选凭证集（保留现有 fail-closed 语义），不选 slot、不动计数；
  2. **L0 miss 后**：AffinityRouter 选 slot、取 affinity lease、覆写 base credential；
  3. AIMD admit（拒则重选，见 §2）→ `kernel.infer`。
- **in-flight 释放挂进流对象**（codex P1-2）：lease guard 塞进 `IdleTimeoutStream`（stream.rs:243/256 已有数据面 permit 同款范式），覆盖自然结束、idle/max-duration 超时、SSE 转换失败、客户端断连；非流式在响应完成点释放。**不允许**栈上 RAII 在 `open_stream` 返回时就释放。

## 5. 亲和映射存储

- 进程内 `bounded map<AffinityKey, AffinityEntry{slot, established_at, last_hit, expires_at}>`：**容量上限 + LRU 淘汰 + 最大 key 长度 + 拒绝/降级计数,随 Phase 2 一起上线**（客户端可控 session id 能撑爆无界 map——v1 放 Phase 4 是错序，codex P1-7）。上限起步 100k 条（每条 <100B，约 10MB）。
- TTL per-provider 可配、与上游 cache TTL 同阶（Phase 0 实测回填）；过期项由 LRU+惰性双路清理。
- 不引 Redis：单实例网关，软状态可丢，重启回 RR 冷启动。

## 6. 控制面（v2 收敛）

- **不假设 PG 表/热生效**（v1 谬误，codex P1-5：轮换配置来自 env→启动固化 `Inner.credential_rotation`，state.rs:757；`/admin/reload` 只换内核目录不重载轮换池，reload.rs:23/49）。
- MVP：隔离矩阵与开关进 **静态配置文件**（gateway config / env，同 `FFLOCORE_CREDENTIAL_ROTATION` 一族），改配置重启生效；`sticky_enabled` 默认 false。热生效/console 管理列 Phase 4+，按需再立项（需新增控制面+ArcSwap 代际一致性设计，不是接线）。
- 初始矩阵：`anthropic=Workspace(禁)`、`openai=Unverified(禁)`、`sensenova=Unknown(待 Phase 0)`、`deepseek=Unknown(无第二把 key，暂不可测)`。

## 7. 观测

- 决策计数 `fflocore_affinity_decision_total{decision=sticky|overflow|fallback_rr|readmit}`；per-slot in-flight gauge；映射占用/淘汰/拒绝计数；TTFT 直方图沿用。
- ClickHouse 明细列命名 **`selected_credential_id`**（非 `upstream_credential_id`）：内核不上浮 attempt，混链成功会吞首败（ingress.rs:1205），只能声称「选择归因」不能声称「实际服务归因」（codex P2-3）。MVP 限单-provider 模型时二者事实等价，命名仍取保守。

## 8. 分阶段执行（v2 重排；codex P2-4）

| Phase | 内容 | 出口条件 |
|---|---|---|
| **P0 · 隔离性实验**（1-2 天） | 见 §9 加固版协议。产出 cross-slot sharing 判定 + TTL + 命中可观测信号清单，回填矩阵 | 商汤按 slot 隔离 → 继续；共享 → 终止归档 |
| **P1 · 键设计 + shadow**（3-5 天，零行为变更） | AffinityKey 全作用域实现+单测（多轮追加/双协议/BYOK 场景）；resolve 层影子计算 would_pick 打指标不采用；同时影子跑「原始前缀 vs 剥离变体」比会话内一致率；**容量/内存仿真**（真实流量键基数→定 map 上限与 slot_cap 起点） | 选定 sticky_material 方案与容量参数 |
| **P2 · AffinityRouter 落地**（~1 周，默认关） | HRW+slot 闸+降级链；**有界映射存储同批上线**；lease 进 IdleTimeoutStream 的取消/流尾/断连测试；admit 拒绝重选路径测试；**只对单-provider 模型门控**；wiremock 覆盖降级链全分支 | clippy/fmt/触库测试绿 + codex 复审过 |
| **P3 · 真机对照**（~1 周） | :9999 商汤池开粘性；同压测脚本开/关对照（TTFT p50/p99、命中信号、slot 负载最大/最小比）；热点会话攻击测试（cap 生效、溢出不级联）；定版 slot_cap/TTL | 收益 ≥ 明确阈值才默认开；否则保持可选 |
| **P4 · 推广**（按需） | 其余 provider 逐家补矩阵；热生效/console 面板立项评估 | — |
| **P5 · 混链解锁**（可选，独立立项） | 内核契约上浮 per-attempt 事件（供 failover 换 key/精确归因/精确 in-flight），影响面大，单独 ADR | — |

## 9. Phase 0 实验协议（加固版；codex P1-9）

- 模型：`sensenova-6.7-flash-lite`（单-provider、成本低）；端点 `https://token.sensenova.cn/v1/chat/completions`，Bearer 裸 key；`max_tokens=4`、`temperature=0`、非流式（总时延≈prefill 时延，消除输出长度噪声）。前置校验：**所有 slot 的物理 key 值互异**（值去重，重复即退出——否则跨 slot 结论无效）。
- Prompt：**每轮唯一 nonce 置于最前** + ~4k token 稳定长文（nonce 在首 → 整轮前缀全新，杜绝跨轮污染）。
- 每轮序列：① key X 首发（冷基线）→ ② 确认 ① 完整返回后 key X 复发（同 key 热基线）→ ③ key Y 复发（跨 slot 探针）→ ④ key X 三发（仍热对照）。
- **X/Y 每轮从池中独立随机抽取**（轮间自然覆盖正反方向）；默认 12 轮。已知局限：固定 X→X→Y→X 序列使 key 身份与请求序号混淆，若需严格证明「命中与 key 身份无关」须补同序号 AB/BA 对照组。若无计费缓存字段、仅靠时延判定：加大到 15+ 轮，脚本输出配对差值（Δ=③−②）的中位数与符号计数作弱判定，严格结论需另做配对检验。
- 优先信号：response usage 全量 JSON 落盘找缓存字段（cached_tokens / prompt_cache_hit 类）；无字段则时延统计兜底。
- TTL 探测（仅当缓存信号存在）：热 key 按 1/5/15/30/60 min 重发找消失点。
- 判定：② 显著快于 ①（或计费显示命中）= 缓存存在；③ ≈ ① 且 ④ ≈ ② = **按 slot 隔离（go）**；③ ≈ ② = cross-slot 共享（no-go）；② ≈ ① = 商汤无 prompt cache（同为 no-go，粘性无意义）。

## 10. codex 审查追溯表

| codex 发现 | v2 处置 |
|---|---|
| P0-1 内核无 attempt 回调，混链换 key 不可行 | §1 MVP 限单-provider；混链硬旁路；解锁列 P5 |
| P0-2 CH-BL 负载模型漂移 | §2 弃 CH-BL，HRW 稳定归属 + 独立 slot 闸 |
| P0-3 作用域缺 org/pool/model | §3 AffinityKey 四元组 + AIMD 同口径 |
| P1-1 接入点错 + L0 顺序 | §4 resolve_credentials_tracked + L0 miss 后两阶段 |
| P1-2 in-flight 释放 | §4 lease 进 IdleTimeoutStream |
| P1-3 admit 窗口 | §2 admit 拒绝重选下一候选（≤n 次） |
| P1-4 退避=容量0 表述过大 | §3 亲和作用域含 model，与 AIMD 同阶 |
| P1-5 PG 表不存在 | §6 静态配置+重启生效，热生效另立项 |
| P1-6 session 入口不闭合 | §3 定名/限长/charset/keyed-hash/previous_response_id |
| P1-7 容量上限太晚 | §5+§8 有界存储随 P2 上线 |
| P1-8 OpenAI 证据不足 | §0/§6 标 Unverified |
| P1-9 实验方法 | §9 唯一 nonce/正反对照/配对检验/命名 cross-slot |
| P1-10 in-flight 非负载信号 | §2 只作并发保护 |
| P2-1 成员重复 | §3 去重物理 slot |
| P2-2 剥离规范化 | §3 MVP 原始前缀，剥离只进 shadow |
| P2-3 归因命名 | §7 selected_credential_id |
| P2-4 Phase 错序 | §8 重排（有界存储→P2、混链→P5） |
