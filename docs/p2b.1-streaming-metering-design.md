# P2b.1 流式计量 · 设计稿（P2b.1 流式顺延项闭合）

**卡**：P2b.1 流式计量（账本 P2b.1 的流式顺延项；见 `docs/p2-plan.md`「P2b.1 留账①」「P2b.2 留账⑤」）
**状态**：设计待评审（codex 复核中）
**依赖**：P2b.1 账本（`MeteringSink`/`UsageEvent`/`DbMeteringSink`/`OrgScope::record_usage`）已在 main。
**关系**：**与预算解耦**——只补账本数据，不碰任何预算/闸代码；与 cache-write 第 5 维（P2b.1-ext）正交。

---

## 1. 问题陈述

P2b.1 账本只在非流式分支（`run_inference` 的 `KernelOutput::NonStreaming`）落 `inference_usage`；
流式分支（`open_stream` → `KernelOutput::Streaming`）的 usage 在 SSE 末 chunk，当时**顺延**。

后果：**纯流式租户的花费在 `inference_usage` 里缺失** → P2b.2 分层预算读时按窗口聚合
`SUM(cost)` 时**看不见流式花费** → 对纯流式租户预算系统性低估。本卡闭合此缺口，使账本（进而预算）
对流式请求与非流式请求一致准确。

### 可行性（已验证，去风险）

- 流式末块**可靠带 usage**：TZ 内嵌推理对所有 OpenAI 兼容上游 provider（azure/openrouter/vllm/sglang/
  deepseek/groq/xai/tgi/openai）在 `request.stream` 时均设 `stream_options.include_usage = true`
  （证据：`third_party/tensorzero/crates/tensorzero-core/src/providers/*.rs` 各 provider `stream_options`
  分支）；Anthropic 流式在 `message_delta`/`message_stop` 天然带 usage。
- IR 已承载：`IrStreamChunk{ id, delta, finish_reason, usage: Option<IrUsage> }`
  （`crates/fflocore-ir/src/ir.rs:247`），内核 `lift_chunk` 已 `usage: c.usage.map(lift_usage)`
  （`crates/fflocore-kernel/src/lift.rs:163,174`）→ 末块的 `usage` 在 IR 层已可见。

## 2. 目标 / 非目标

**目标**
- 流式请求在响应流自然结束时，与非流式同路径落 `inference_usage` 一行（同一 `cost()` / 同一幂等）。
- 零行为变更于：4 个 SSE 合成器、预算/闸、metering crate、非流式路径、passthrough/未配 metering。

**非目标（YAGNI）**
- 不改 metering crate（复用 `UsageEvent`/`MeteringSink` 原样）。
- 不补 provider 维度完整归因（需上游 TZ 暴露 serving provider，留账）。
- 不做 cache-write 第 5 维（独立卡 P2b.1-ext）。
- 不引入流式专用预算实时扣减（预算仍读时聚合；本卡只补账本数据源）。

## 3. 设计

### 3.1 单一撞点 tap（唯一改动点）

唯一改动文件 = `crates/fflocore-gateway/src/ingress.rs` 的 `open_stream`：

1. **在 `KernelRequest::new(Route::Model(model), ir)` 之前**（与 `run_inference` 同款，`ingress.rs:572-581`）
   构造 `metering_ctx`：`state.metering().zip(tenant.as_ref()).map(|(sink, t)| (sink, t.org_id.clone(), model.clone(), t.team_id.0.clone(), t.project_id.0.clone(), t.virtual_key_id.0.clone()))`。
   **必须在此处 clone**——`Route::Model(model)` 会 move 掉 `model`，构造若挪到 `infer` 之后则 `model` 已失、编译不过（codex P3）。
   仅当计量已启用（`Some(sink)`）且解析出租户（`Some(t)`）才计量；passthrough/未鉴权 → `None` → 不计量。
2. `kernel.infer(req)` 取回 `KernelOutput::Streaming(s)` 后，用 `meter_stream(s, ctx)` 给 `s` 套一层
   **`MeteredStream` 流适配器**（`impl Stream`，持 `metering_ctx` + `acc: Option<(id, IrUsage)>` + `recorded`）：
   - `poll_next` 每收一个 chunk **原样透传不改内容**；若该 chunk 带 `Some(usage)`，按 **per-field 取最大**
     累计进 `acc`（见 §3.3 为何累计而非取首块）；
   - 流**自然结束**（`Poll::Ready(None)`）时，若 `acc` 有值则构造
     `UsageEvent { inference_id, …, provider: None, usage: 累计值 }` 并 `tokio::spawn(sink.record(ev))` 一次
     （在 poll 上下文内 spawn，运行时必在）。
3. `Box::pin` 包回 `IrChunkStream` 返回。**4 个 SSE 合成器（chat/gemini/anthropic/responses）零改动**——
   tap 在它们消费之前的内层，每 chunk 先过 tap 再进合成器。

无新 `Drop`、无新 `AppState` 字段、metering crate 零改动；新增 `StreamMeterCtx` + `MeteredStream` + `max_usage` 三个私有项于 `ingress.rs`。

### 3.3 为何累计而非取首块（codex 实现复核 P1）

多家上游一次推理会**跨多个 chunk 报 usage**：OpenAI 兼容单发终块；**Anthropic 流式在 `message_start`
报 input、在 `message_delta` 才报最终 output**（两块各带 usage，证据 `providers/anthropic.rs:1675/1709`）；
累积型上游逐块累加。故「见首块即发」会把 Anthropic 的 input-only 当成终值、漏计 output → **低估花费**。
对齐 TZ 自身口径 `aggregate_usage_from_single_streaming_model_inference`（`usage.rs:71`，**逐字段取最大**：
单终块→该值、累积块→最终累积值、Anthropic 两阶段→各取最大），`meter_stream` 跨块逐字段取最大、流尾落账一次。

### 3.2 数据流

```
open_stream → infer → IrChunkStream
   → [MeteredStream：每 chunk 透传 + per-field 最大累计 usage；流尾 spawn sink.record(UsageEvent{..,provider:None,累计 usage})]
   → 各协议 scan/map 合成器 → SSE 帧
```

落账本走 P2b.1 既有链：`UsageEvent → DbMeteringSink::record`（查价 `Resolver::resolve` → `cost()` →
`OrgScope::record_usage` append-only）→ 与非流式**同一条路、同一幂等**（`inference_id` UNIQUE +
`ON CONFLICT DO NOTHING`，迁移 `0002`）。

## 4. 正确性与边界

| 场景 | 行为 | 依据 |
|---|---|---|
| provider 维度 | 恒 `None`（NULL） | `IrStreamChunk` 无 `served_by`（仅 `IrResponse` 有）；与非流式多数 NULL 一致，文档化 |
| 上游中途出错/不吐 usage | `acc` 永 None → **不落行** | 对称 P2b.1 D4：无用量=不计费，绝不臆造零成本行 |
| client 中途断流 | `MeteredStream` 被 drop、不触 `None` 分支 → **不落账** | 只记完整完成的流；与上游计费分歧属固有不可观测，绝不超收 |
| cached 双计口径 | 复用 P2b.1 已修正 `cost()` | TZ `input_tokens` 已含 cached 的约定自动继承，不重蹈双计 |
| passthrough / 未配 metering | `meter_stream(ctx=None)` → 原样返回内核流 | 零行为变更，离线基线不破 |
| 幂等/重试 | `inference_id`(=chunk.id) UNIQUE + ON CONFLICT | 与非流式同键，流式重试不重复计费 |

**usage 累计语义**：见 §3.3——`MeteredStream` 跨块**逐字段取最大**累计（对齐 TZ
`aggregate_usage_from_single_streaming_model_inference`），流自然结束落账一次。单终块上游取到的就是该值；
Anthropic 两阶段（input@message_start + output@message_delta）取各字段最大得完整总量；累积型上游取最终累积值。

## 5. 测试（两层，全离线）

> **可测性接缝**：tap 抽成独立函数 `meter_stream(stream, Option<StreamMeterCtx>) -> IrChunkStream`
> （`StreamMeterCtx` = 落账所需维度），离线测直接调它、用 `CapturingSink`，不必起 HTTP。

**A. `meter_stream` 隔离单测**（`ingress.rs` `#[cfg(test)]`，喂 `futures::stream::iter` 合成 chunk 流，
复用现有 `CapturingSink`——扩其捕获串含 `provider`+`input_tokens`+`output_tokens` 以便断言，扩为追加字段、
既有 `metering_records_after_response` 的 `.contains` 断言不破）：
- 末块带 `Some(usage)`（input=10/output=5）→ 消费完流 → sink 收到**恰一条** `UsageEvent`，维度
  （inference_id=chunk.id / model / project）正确、`provider == None`、usage 透传无误；且流原样透传。
- **Anthropic 两阶段累计回归**（codex P1）：message_start 形态（input=10,output=1）+ 中途无 usage 块 +
  message_delta 形态（output=20）→ 落账**一条**、**逐字段取最大**（input=10,output=20；取首块会得 output=1）。
- **无 usage** 的流 → sink **零落账**。
- `ctx == None`（未配计量/passthrough）→ 流原样透传、零落账。

**B. HTTP 级装配 e2e**（`ingress.rs` `#[cfg(test)]`，仿非流式 `metering_records_after_response`）：
- `with_kernel_resolver_metering(MockStreamKernel(含 usage 末块), MockResolver, CapturingSink)` →
  POST `/v1/chat/completions`（`stream:true`，bearer `tenant-acme`）→ 读完 SSE body（驱动流→tap）→
  轮询 sink 得**恰一条**、project=`p`。证 `open_stream` 全链路装配（tenant→ctx→tap→sink）端到端通。

**不做触库 e2e**（YAGNI + 不重复覆盖）：`UsageEvent → DbMeteringSink → OrgScope::record_usage → PG`
落库 + `ON CONFLICT` 幂等已由 P2b.1 触库测试（`record_usage_isolates_and_dedups`）证过，流式喂的是
**同一个 `UsageEvent`、同一个 `DbMeteringSink`**，DB 层无任何流式特有行为；上面 A/B 两层已完整覆盖
流式新增逻辑（tap + 装配）。与既有测试架构一致（gateway→DbMeteringSink→PG 端到端非流式亦未触库测，
非本卡缺口）。

## 6. 影响面

- 改动：`crates/fflocore-gateway/src/ingress.rs`（`StreamMeterCtx` + `meter_stream` + `open_stream` 接线 +
  `CapturingSink` 捕获串扩字段 + A/B 两层单测）；顶层 use 补 `Arc`/`OrgId`/`MeteringSink`/`UsageEvent`。
- 文档：本设计稿 + 计划 + `docs/p2-plan.md` P2b.1 进度块补「流式计量闭合」。
- 不动：metering/tenancy/discovery/ir/kernel/config 等所有其它 crate（**无新迁移、无新触库测试文件**）。

## 7. 留账（顺延，不在本卡）

- provider 维度完整归因（待上游 TZ 暴露 serving provider）。
- cache-write 第 5 维（P2b.1-ext）。
- client 在 usage 块前断流的「部分用量」估算（固有不可观测，不做）。
