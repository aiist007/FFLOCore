# benches/ —— 路由效率基准 harness

复现 [`docs/routing-efficiency-benchmark-v2.md`](../docs/routing-efficiency-benchmark-v2.md) 的脚本与原始结果。
方法纪律见该报告 §0：只报自测绝对值、每个吞吐点核 `Non-2xx=0`、不做跨厂商对比。

## 前置

- `wrk`（`brew install wrk`；脚本缺则自动装或回退 `ab`）
- `python3`（L2）
- Rust toolchain（编译网关与 mock 上游）
- 真实链路档（L1/L2/pilot）需一个**已在跑的网关/pilot**（默认 `http://localhost:9999`）；
  pilot 起法见 memory `pilot-local-build-smoke` 与下文「pilot 配置」。

## 四档

| 档 | 脚本 | 对象 | 测什么 |
|---|---|---|---|
| **L0/L3** 纯代理 + 治理层增量 | `run_bench.sh` | 本机 native 网关 ↔ native mock（loopback） | 代理开销吞吐/延迟；guardrail/auth/限流逐层增量 |
| **L1** 真实单模型延迟 | `run_all_models_bench.sh` | 已跑的 pilot `:9999` | 各真模型端到端延迟（网关占比 <1%） |
| **L2** 语义路由质量 | `bench_v2_routing.py` | 已跑的 pilot `:9999` | 唯一标注 prompt（simple/complex/ambiguous）逐请求读 `x-fflocore-*` 路由头判定路由正确性 |
| pilot 真实链路 | `run_pilot_bench.sh` | 已跑的 pilot `:9999` | 本地 qwen + 语义路由真实链路吞吐/路由 metric |

```bash
# L0/L3（自起 native 网关 + mock，跑完自清）
bash benches/run_bench.sh

# L1 / pilot（需 pilot 已在 :9999）
bash benches/run_all_models_bench.sh
bash benches/run_pilot_bench.sh

# L2 路由质量（需 pilot 已在 :9999，且开 L3 语义路由）
python3 benches/bench_v2_routing.py            # 默认 http://localhost:9999
python3 benches/bench_v2_routing.py http://host:port
```

## 关键文件

- `mock-llm/` —— 0ms OpenAI 兼容 mock 上游（axum）。**独立 crate**（根 `Cargo.toml` 已 `exclude`，自带 `Cargo.lock`，不入生产依赖图）。`run_bench.sh` 会自行 `cargo run --release` 起它。
- `bench_provider.toml` —— 把网关指向本机 mock（`run_bench.sh` 经 `FFLOCORE_TZ_CONFIG` 加载）。
- `chat.lua` / `chat_stream.lua` —— L0 wrk 脚本（非流式 / SSE）。鉴权头是占位 `Bearer bench-key`（passthrough 不校验）。
- `pilot-routing.toml` —— L2 所用的 L3 语义路由策略（simple→qwen / complex→mimo / `score_threshold=0.45`）。读懂 L2 结果需对照它。
- `results/` —— 本版全部原始结果（`v2/` = L0/L3 + routing.json；`pilot/` = pilot 真实链路）。

## pilot 配置（不入仓的部分）

L1/L2/pilot 档打的是一个**已在跑的 pilot 容器**（passthrough 无鉴权 + L3 语义路由 live + 4 真模型，含本地 qwen）。其 provider 配置 = `config/providers.toml` + 追加一个本地 qwen shim（`api_base` 指向本机 llama.cpp），含真 key，**不入仓**；起法见 memory `pilot-local-build-smoke`。路由策略即本目录的 `pilot-routing.toml`。

> ⚠️ 注意：响应体 `model` 字段回显的是**请求的** model；实际路由结果看非流式响应的 `x-fflocore-selected-model` 等头、`/metrics` 的 `fflocore_routing_*`、或日志 `selected_model`。
