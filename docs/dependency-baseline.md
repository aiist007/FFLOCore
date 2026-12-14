# 依赖裁剪基线（dependency-baseline）— FFLO·百工 FFLOCore（Rust 路径）

> 版本：v1.0｜2026-06-02
> 文档定位：**P1.1 验收要求的「裁剪前后对照基线」存档**（task-list P1.1：「产出裁剪前后对照基线：`cargo tree`、二进制体积、`cargo check` 墙钟，对照 P0 的 475 crate / 147M」）。
> 上游分析：[`tech-doc.md`](tech-doc.md) §2.2「~475 crate 依赖图的裁剪方案」给出**预测**；本文用 P1.1b 落地后的**实测**验证 / 修正之。
> 量测环境：本机 rustc/cargo **1.94.1**、darwin（与 [`p0-spike-plan.md`](p0-spike-plan.md) P0 同机），2026-06-02。

---

## 0. 一句话结论

`fflocore-kernel` 走 **tech-doc §2.2 方案 A（生产直依赖 `tensorzero-core`，`tensorzero`(client) 降 `[dev-dependencies]`）** 已落地并验证：

- **生产二进制不再链接 `evaluations` / `tensorzero-optimizers` 代码**（实测仅存在于 dev-dep）；
- 生产二进制 debug 体积 **147M → 129M（−18M，约 −12%）**，且这是在**新增了整套 axum/tower Web 栈**之后取得的净下降；
- 但 **crate 图收缩有限**（生产唯一依赖 453，对照 P0 编译 459 仅少几个）——因为最重的 `deno_core/v8` 线**本就不在图里**（client crate 默认已 gate 掉，印证 §2.2(b)），二进制重量主要来自 `tensorzero-core` 自身的 AWS SDK / `sqlx` / `tonic` / `otel` / `clarabel` 等（§2.2(e)），非 eval/optimizer。

⟹ **core-direct 的真实收益 = 生产二进制体积 + 审计/许可面收敛，而非编译 crate 数量。**

---

## 1. 量测数据（裁剪后 vs P0 裁剪前）

| 维度 | P0 裁剪前（spike，client + `e2e_tests`） | P1.1b 裁剪后（生产：gateway，core-direct） | 命令 / 出处 |
|---|---|---|---|
| 唯一依赖 crate（生产图，`-e no-dev`） | ~475 下载 / **459 编译**（[`p0-spike-plan.md`](p0-spike-plan.md)） | **453** | `cargo tree -p fflocore-gateway -e no-dev -f "{p}" --prefix none \| sed 's/ (\*)$//' \| sort -u \| wc -l` |
| `evaluations` / `tensorzero-optimizers` 在生产图 | **是**（client crate 硬连，§2.2(a)） | **否**（仅 dev-dep，见 §2） | `cargo tree -p fflocore-gateway -e no-dev -i evaluations` → 空 |
| `deno_core` / `v8` 在生产图 | 否（default feature 下本就不进，§2.2(b)） | 否 | `cargo tree -p fflocore-gateway -e no-dev -i deno_core` → 空 |
| 生产二进制体积（debug） | 147M（spike 二进制） | **129M**（`fflocore-gateway`） | `cargo build -p fflocore-gateway && ls -lh target/debug/fflocore-gateway` |
| `cargo check` 墙钟（冷，全量） | **3m22s**（P0 实测） | 未重测（见 §3） | `cargo clean && time cargo check` |
| `cargo check` / build 墙钟（暖，增量） | — | ~10s（仅 kernel+gateway 2 crate 重编：实测 9.76s） | `cargo build -p fflocore-gateway` |

> 体积口径一致性：P0 的 147M 与本文 129M **均为 debug**，可直接对照。release 体积 + `cargo bloat --release --crates` 的按 crate ROI 归因留作后续（见 §3）。

---

## 2. 被移出生产图、收敛到 dev-only 的依赖线

P1.1b 把 `tensorzero`(client) 从生产依赖降为 `fflocore-kernel` 的 `[dev-dependencies]`（仅为解锁 `dummy` provider 的免网 fallback 测试，见 tech-doc §2.2(d)）。随之**只在 dev/test 编译、不进生产二进制**的依赖线：

```
tensorzero (client)            ← 连带↓（§2.2(a) 硬编码，无法 feature 关）
  ├─ evaluations               ← 评测端点 / dataset
  └─ tensorzero-optimizers     ← GEPA 等优化器
     + CLI / 进度条族：console、indicatif、unit-prefix、unicode-width、tempfile、rustix、paste(proc-macro)
```

验证（生产图为空、含 dev 才出现）：

```fish
cargo tree -p fflocore-gateway -e no-dev -i evaluations          # 生产：空
cargo tree -p fflocore-kernel              -i evaluations          # 含 dev：显示 tensorzero(client) → evaluations 路径
```

---

## 3. 与 tech-doc §2.2 预测的对账 + 裁剪 backlog

**已验证的预测**：
- §2.2(a) client crate 硬连 eval/optimizer 且非 feature-gated —— ✅ 故必须走 core-direct 才能剔除；
- §2.2(b) deno_core/v8 在 default feature 下本就不进图 —— ✅ 两侧均无；
- §2.2(c) `tensorzero-core` 暴露嵌入所需全部类型（`Client`/`ClientBuilder`/`ClientInferenceParams`/`InferenceOutput`/`Input`）—— ✅ kernel 已 import 走 `tensorzero_core::client::*` / `::endpoints::inference::*`；
- §2.2(d) dummy provider 经 client crate `e2e_tests` 走 dev-dep —— ✅ 内核 2 个 fallback 集成测试据此离线通过。

**需修正的预期**：task-list P1.1 原设「裁掉 eval/optimizer → 连带砍掉 deno_core/durable-tools，依赖图较 475 *显著* 下降」。实测**依赖图仅小幅下降（459→453）**——因 deno_core 这条最重的线在裁剪前就已不在图内（§2.2(b)）。**真实收益体现在二进制体积（−18M）与审计/许可面**，而非 crate 数。

**裁剪 backlog（长期，上游缺口）**：
- §2.2(e)：observability 后端（`sqlx` / `redis` / clickhouse 客户端）运行期可全 `None` 关闭，但**仍编译进二进制**；`tensorzero-core` 暂无细粒度 feature 关闭这些后端 → 记为上游 PR / patch backlog（这是 129M 中的大头之一）。
- release 二进制体积 + `cargo bloat --release --crates` 的按 crate ROI 归因待补（定位下一步裁剪靶点）。

---

## 相关文档（同目录）

| 文档 | 关联 |
|---|---|
| [`tech-doc.md`](tech-doc.md) §2.2 | 依赖裁剪方案（预测）；本文为其实测对账 |
| [`task-list.md`](task-list.md) P1.1 | 验收项「裁剪前后对照基线」由本文存档 |
| [`p0-spike-plan.md`](p0-spike-plan.md) | P0 裁剪前基线来源（475/459/147M/3m22s） |

---

*版本：v1.0｜2026-06-02｜FFLO·百工 FFLOCore · 依赖裁剪基线（P1.1b core-direct 实测存档）*
