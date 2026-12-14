# 种子数据源台账（vendored seed data ledger）

> 旁置 `deny.toml` 的数据源许可记录（数据非 crate，`cargo deny` 不扫，故在此留痕）。
> 实测见 [`docs/discovery-d0-spike.md`](../../../docs/discovery-d0-spike.md)。

| 文件 | 上游 | 取回日期 | SPDX | 说明 |
|---|---|---|---|---|
| `models.dev.json` | `https://models.dev/api.json`（repo: sst/models.dev） | 2026-08-08 | **MIT** | GitHub API SPDX 确认 MIT。整库单 blob，逐字 vendor，未改动。181 providers / 6231 模型（2026-08-08 刷新：141→181 家、5167→6231，+1802/−738；该域名歇性 TLS 后被掐，通时抓的）。带入 Anthropic Claude 5 家族（fable-5/opus-5/sonnet-5/haiku-4-5 等 13 条）→ 目录名册缺口闭合。**移除 3 provider：firepass、github-models、sensenova**——sensenova 是我方活跃 provider 但路由/计费走活配置+人工价表不受影响，目录退回矩阵代表行，已重新登记 `NO_MODELSDEV_COVERAGE`；旧 Anthropic 退役名（claude-3-*、opus-4-0/4-1 等）随上游清理移除。刷新使 step-3.7-flash / glm-5.2 / zai-glm-5.2 新标 reasoning=true → 已在 `overrides.toml` 补 `reasoning_replay="strip_text"`（A2 守卫）。含 provider 级 `api`(base_url)+`npm`(协议族)+`env`(key 变量) + 逐模型能力旗标。 |
| `litellm_model_prices.json` | `BerriAI/litellm` 根目录 `model_prices_and_context_window.json` | 2026-08-07 | **MIT** | LICENSE 正文逐字确认 root 内容 MIT（GitHub 报 NOASSERTION 仅因 enterprise/ 双许可头伪影，非 copyleft）。2988 条目（2026-08-07 刷新：2748→2988，+243/−3；移除的 3 条为 fireworks whisper ×2 + `replicateopenai/gpt-oss-20b` 拼写残条，无异常下架）。本次刷新带入 Anthropic Claude 5 家族（fable-5 / opus-5 / sonnet-5）与 OpenAI gpt-5.4/5.5/5.6 家族，input/output/cache 价已逐条对官方定价页核过；**唯一不一致 = `claude-sonnet-5` 快照给的是 introductory 促销价 $2/$10，已在 `config/discovery/overrides.toml` 按刊例价 $3/$15 纠偏**（口径①促销价不录）→ **2026-09-27 复核后撤回该纠偏**：当日官方定价页与 Sonnet 5 概览页均无促销字样、价目就是 $2/$10（5m 写 $2.50 / 1h 写 $4 / 命中 $0.20），override 已改回官网现值，并补记 1h 写入档（`cache_write_1h`，暂不参与计费）。**唯一提供 name-independent 的 Responses/Embeddings 协议信号**（`mode` + `supported_endpoints`）；token 上限因 models.dev 已 100% 覆盖故不取。脏值（`sample_spec` / `mode` 占位串）解析时跳过。 |

🚫 **绝不 vendor / 移植**：new-api、one-api（AGPL）——仅可研究设计意图。

## 刷新摘要账本（digest ledger，审计 run-1 起强制）

两个 blob 直接喂计费（`resolver → metering::cost`），因此**采纳任何新快照 = 先在本表记账**：
[`scripts/update-seeds.sh`](../../../scripts/update-seeds.sh) 只会替换「sha256 已在本表登记」的下载内容；
`scripts/check-seed-digests.py`（CI 与脚本开跑时各跑一次）校验**仓库内 blob 与本表登记一致**——
换 blob 不记账、或记账后忘了提交 blob，都会被拦下。值级变更（价格/旗标）由脚本的值感知 diff 显式打印，
人工闸不再对「原地改价」失明。

| 文件 | sha256 | 上游 ref | 记账日期 |
|---|---|---|---|
| `models.dev.json` | `465120d3c644c3f58323d3c2d0c96d8bc9875e155aec52bf351c314c7196579c` | `https://models.dev/api.json`（live API，无版本化 ref；以记账时人工核价为准） | 2026-10-04 |
| `litellm_model_prices.json` | `960279570fc4d2bdd56258a58ce30d124097cee61fdec6fdc483d4a057a4909b` | `BerriAI/litellm@main`（2026-10-04 快照；后续刷新建议把 ref 换成具体 commit） | 2026-10-04 |

更新方式：两个上游均为持续增长社区库，能力旗标边缘 case 可能不准（如 models.dev#342）。**不定期**按需重抓——跑
[`scripts/update-seeds.sh`](../../../scripts/update-seeds.sh)：它下到临时文件校验 JSON 后**先比对本表摘要**
（新 blob 未记账 → 拒绝替换并打印摘要，人工核价后把新 sha256 记入上表再跑一遍即采纳），随后打印
provider/模型漂移 diff **与值级变更**（价格/旗标原地改动）。跑完务必：① 人工核对 diff（异常下架/锐减/可疑改价
则别采纳、`git checkout` 还原）；② `cargo test -p fflocore-discovery` + `cargo test -p fflocore-gateway --lib get_models every_native_provider_maps_to_seeded_slug_or_documented_gap`
（解析 + 「seed model map」`seed_slug_for` 一致性守卫：上游改名/下架或新收录会让它变红）；③ 回填本表「取回日期」与摘要账本。
**绝不覆盖**人工 curated 的 `config/discovery/native_prices.cn.toml`（国产 RMB 原生价）与 `overrides.toml`（脚本不碰）。
