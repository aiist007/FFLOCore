# FFLOCore 代码库关联图谱 & 优化清单

> 生成：2026-07-03 · 基线：main（含 #352 admin-mcp 双宿主）· 18 个一等 crate + console 前端
> 用途：**修某功能时先查此表秒定位入口**（Part 2）；评估架构/效率优化时看 Part 6。
> 说明：本文取代旧 `GRAPH_REPORT.md`（那版停在「16 crate」、含 REDACTED 残留）。第三方 `third_party/tensorzero`、`.claude/worktrees/` 不在测绘范围。

---

## Part 0 · 怎么用这张图

1. **要改一个用户可见的功能** → 直接跳 [Part 2 功能→文件索引](#part-2--功能--文件-快速定位索引)，按路由/能力名找到 handler 与核心逻辑位置。
2. **要理解一次请求怎么走** → [Part 3 单请求生命周期](#part-3--单请求生命周期热路径逐站)。
3. **在 ingress.rs / state.rs / admin 这种巨型文件里迷路** → [Part 4 巨型文件内部地图](#part-4--巨型文件内部地图)。
4. **不确定某类逻辑归哪个 crate** → [Part 5 每-crate 速查卡](#part-5--每-crate-速查卡)。
5. **想知道哪里可优化** → [Part 6 优化机会清单](#part-6--优化机会清单已核实)。

---

## Part 1 · 分层架构 & crate 依赖图

分层：L0 入口 → L1 协议归一 → L2 内容安全 → L3 路由 → L4 可靠性内核（唯一碰 TensorZero）→ L5 身份/计量/凭证 → L6 审计/可观测/留存。

```mermaid
graph TD
    subgraph L0[L0 入口]
      GW[fflocore-gateway<br/>43k 行·axum 二进制·编排一切]
    end
    subgraph L1[L1 协议]
      IR[fflocore-ir<br/>中立 IR + 4 协议转换器]
    end
    subgraph L2L3[L2/L3 治理]
      GUARD[fflocore-guardrail<br/>PII/越狱链]
      ROUTE[fflocore-routing<br/>条件+语义降本]
    end
    subgraph L4[L4 内核]
      KERNEL[fflocore-kernel<br/>ReliabilityKernel·封 TZ]
    end
    subgraph L5[L5 身份/计量/凭证]
      TEN[fflocore-tenancy<br/>Org/Team/Proj/VKey·PG]
      MET[fflocore-metering<br/>四维成本账本]
      SEC[fflocore-secrets<br/>凭证后端·moka]
    end
    subgraph L6[L6 审计/观测/留存]
      AUD[fflocore-audit]
      OBS[fflocore-observability]
      RET[fflocore-retention<br/>CH+S3 分级留存]
    end
    subgraph BASE[基础/子系统]
      TYPES[fflocore-types 叶子]
      CFG[fflocore-config]
      NET[fflocore-net·SSRF 守卫]
      PROV[fflocore-providers·矩阵]
      DISC[fflocore-discovery·端点探测]
      GEN[fflocore-genmedia·图/视/音·旁路 TZ]
      MCP[fflocore-admin-mcp·控制面 MCP]
    end

    GW --> IR & GUARD & ROUTE & KERNEL & TEN & MET & SEC & AUD & OBS & RET & DISC & GEN & CFG & PROV & TYPES
    KERNEL --> IR & OBS & PROV & TYPES
    GUARD --> IR & TYPES
    ROUTE --> IR & OBS
    MET --> IR & DISC & TEN & OBS & TYPES
    RET --> IR & OBS & TYPES
    DISC --> IR & PROV & NET & TYPES
    GEN --> NET
    SEC --> CFG & TYPES
    AUD --> TEN
    CFG --> TYPES
    PROV --> TYPES
    IR --> TYPES
    MCP -.HTTP 调网关.-> GW
```

**枢纽节点（改动放射面最大）**：
- `fflocore-types`（被全员依赖）— 改这里影响面最大，慎动。
- `fflocore-ir`（被 8 crate 依赖）— 所有协议转换必经；接第 5 种协议就在这。
- `fflocore-kernel`（唯一依赖 TZ）— 升 TZ rev 的爆炸半径隔离点。
- `fflocore-gateway`（依赖全员）— 一切在此汇合、装配、起停。
- `fflocore-observability`（被 4 crate 依赖）— 指标名常量单一真源，改名要跨 crate 同步。

---

## Part 2 · 功能 → 文件 快速定位索引

> 主干来自路由装配 [`app.rs:38`](../crates/fflocore-gateway/src/app.rs)（`build_router`）。所有 handler 在 `ingress`（客户端面）或 `admin`（控制面）。

### 2.1 客户端推理面（`/v1/*`、vkey 鉴权）

| 功能 | 路由 | Handler | 核心逻辑 |
|---|---|---|---|
| OpenAI Chat | `POST /v1/chat/completions` | `ingress::chat_completions` [ingress.rs:67](../crates/fflocore-gateway/src/ingress.rs) | → `run_inference` [ingress.rs:2112](../crates/fflocore-gateway/src/ingress.rs) |
| OpenAI Responses | `POST /v1/responses` | `ingress::responses` [ingress.rs:108] | → `run_inference` |
| Anthropic Messages | `POST /v1/messages` | `ingress::anthropic_messages` [ingress.rs:233] | → `run_inference`（`native_token="anthropic"`）|
| Anthropic 计 token | `POST /v1/messages/count_tokens` | `ingress::anthropic_count_tokens` [ingress.rs:294] | 本地估算 |
| Gemini 生成 | `POST /v1beta/models/{action}` | `ingress::gemini_generate` [ingress.rs:341] | → `run_inference` |
| 模型发现（OpenAI/Anthropic）| `GET /v1/models` | `ingress::list_models` [ingress.rs:408] | 按 `allowed_models` 白名单过滤 |
| 模型发现（Gemini）| `GET /v1beta/models` | `ingress::gemini_list_models` [ingress.rs:472] | |
| 流式 SSE 出栈 | （上述 stream=true）| `ingress::open_stream` [ingress.rs:3693] | 5 层流适配器，见 Part 4 |
| 沙箱越权审计摄取 | `POST /v1/audit/sandbox` | `ingress::audit_sandbox` [ingress.rs:688] | vkey→org 服务端推导落审计 |
| vkey 自查用量/¥成本 | `GET /v1/usage` | `ingress::vkey_usage` [ingress.rs:750] | filter 锁本 vkey |
| 生成·图像（同步）| `POST /v1/genmedia/images` | `ingress::genmedia_create_image` [ingress.rs:900] | 旁路 TZ→上游→S3 |
| 生成·视频（异步）| `POST /v1/genmedia/videos` | `ingress::genmedia_create_video` [ingress.rs:1480] | job 落 PG，轮询回源 |
| 生成·音频 TTS | `POST /v1/genmedia/audio` | `ingress::genmedia_create_audio` [ingress.rs:1166] | 同步合成→S3 |
| 生成·取产物 | `GET /v1/genmedia/artifacts/{org}/{id}/{idx}` | `ingress::genmedia_get_artifact` [ingress.rs:1095] | org 域隔离 |
| 生成·查 job | `GET /v1/generation/jobs/{id}` | `ingress::genmedia_get_job` [ingress.rs:1662] | 惰性回源 |
| vkey 鉴权入口 | （所有 /v1）| `ingress::authorize` [ingress.rs:4205] | 凭证解析 [ingress.rs:4292] |

### 2.2 控制面（`/admin/*`，单一 `admin_authz` RBAC 门 [admin_auth.rs](../crates/fflocore-gateway/src/admin_auth.rs)）

能力表（谁能调哪个）在 `admin_auth::required_access`；handler 实现按主题分散在 `admin/` 子模块：

| 主题（改这类事看这里）| 子模块 | 代表端点 |
|---|---|---|
| 模型目录 / live-models / overlay 热改价 / 能力扫描 | [admin/catalog.rs](../crates/fflocore-gateway/src/admin/catalog.rs) | `GET /admin/models`、`PUT /admin/model-library/overlay`、`POST .../capability-scan` |
| Provider 发现向导 / 加删模型 / failover 顺序 / 热重载 | [admin/discovery.rs](../crates/fflocore-gateway/src/admin/discovery.rs) + `admin/mod.rs`（`apply_draft`/`reload`）| `POST /admin/providers`、`POST /admin/providers/apply`、`POST /admin/reload` |
| 实时降本路由（模式开关 / 语义档 / 条件规则 CRUD）| [admin/routing.rs](../crates/fflocore-gateway/src/admin/routing.rs) | `PUT /admin/routing/{org}`、`.../semantic/*`、`.../conditional/*` |
| 留存（档位热切 / 挖掘 opt-in / 内容读 break-glass / GDPR 删）| [admin/retention.rs](../crates/fflocore-gateway/src/admin/retention.rs) | `PUT /admin/retention/{org}/tier`、`GET/DELETE /admin/retention/{org}` |
| 租户 CRUD（org/team/project/vkey/改名）| [admin/tenancy.rs](../crates/fflocore-gateway/src/admin/tenancy.rs) | `POST /admin/tenants`、`.../vkeys` |
| 财务（用量/成本/对账/预算读）| [admin/finance.rs](../crates/fflocore-gateway/src/admin/finance.rs) | `GET /admin/usage|cost|reconcile|budgets/{org}` |
| 限流规则读写 | [admin/limits.rs](../crates/fflocore-gateway/src/admin/limits.rs) | `GET/PUT /admin/ratelimits/{org}` |
| 上游凭证（全局 / per-org BYOK）| [admin/credentials.rs](../crates/fflocore-gateway/src/admin/credentials.rs) | `PUT /admin/credentials`、`.../tenants/{org}/credentials` |
| 局域网 HTTPS（网卡 IP / Cloudflare DNS）| [admin/network.rs](../crates/fflocore-gateway/src/admin/network.rs) | `GET /admin/network/local-ips`、`POST .../cloudflare-dns-sync` |
| RBAC（租户管理凭证 / break-glass 审批 / whoami）| [admin/rbac.rs](../crates/fflocore-gateway/src/admin/rbac.rs) | `.../admin-credentials`、`.../break-glass/*`、`GET /admin/me` |
| 客户端分发配置（Codex / Claude Desktop）| [admin/clientconfig.rs](../crates/fflocore-gateway/src/admin/clientconfig.rs) | `PUT /admin/codex-config`、`.../claude-code-config` |
| BYOK 覆盖 / 缓存内省 / 自适应限速内省 | `admin/mod.rs` | `PUT /admin/byok/{org}`、`GET /admin/cache/exact|prefix`、`GET /admin/adaptive-rate` |

### 2.3 横切能力 → 归属

| 想改的东西 | 去哪 |
|---|---|
| 加/改一个**协议**（第 5 种）| `fflocore-ir/src/convert/`（converter）+ `ingress` 入口 handler + `app.rs` 路由 |
| 加/改**计价**（人民币原生价/上下文档）| `fflocore-metering`（`native_price.rs` + 价表 include_str）— 见 skill `fflocore-model-onboarding` |
| 加/改**预算闸**逻辑 | `fflocore-tenancy`（budget gate）+ `run_inference` 调用点 [ingress.rs:2170] |
| 加/改**限流** | `fflocore-metering`（`ratelimit.rs` RPM/TPM、`adaptive.rs` AIMD）+ [ingress.rs:2136/2428] |
| 加/改**PII/越狱**规则 | `fflocore-guardrail`（`detect.rs` PII、`denylist.rs` 越狱）|
| 加/改**留存字段/档位** | `fflocore-retention` + `InferenceRecord` 构造 [ingress.rs:2532] |
| 加/改**上游凭证后端** | `fflocore-secrets`（`SecretBackend` trait）|
| 加/改**SSRF/出站安全** | `fflocore-net`（单一真源，discovery+genmedia 共用）|
| 加/改**指标名** | `fflocore-observability/src/names.rs`（跨 crate 同步）|

---

## Part 3 · 单请求生命周期（热路径，逐站）

一次 `POST /v1/chat/completions` 的完整链路（核心在 `run_inference` [ingress.rs:2112](../crates/fflocore-gateway/src/ingress.rs)）：

```
tower 中间件 (app.rs)      body-size 闸 → 超时兜底 → request-id → trace span → metrics 埋点
  ↓
handler chat_completions   解析 wire JSON → IR (fflocore-ir to_ir)
  ↓
authorize (ingress:4205)   提取凭证 → tenant_resolver 解析 TenantContext（org/team/proj/vkey）
  ↓ ── run_inference 内闸门严格定序（每一步都是 cheap-reject 前置）──
1. 限流闸        RPM/TPM（ingress:2136）— metering::ratelimit
2. 预算闸        分层预算 admit + 原子预留（ingress:2170）— tenancy budget gate
3. guardrail.pre PII 脱敏 + 越狱拦（ingress:2209）— guardrail chain
4. 路由决策      条件+语义（ingress:2230）— routing::decide；失败回落入口 model
5. 凭证解析      per-org/BYOK→env fallback（ingress:2372）— secrets（fail-closed 503/403）
6. L0 精确缓存   opt-in org 命中早返（ingress:2384）— exact_cache
7. L1 前缀缓存   注入 provider 原生缓存断点（ingress:2411）
8. 数据面 permit 并发额度 Semaphore（ingress:2423）— 耗尽 503 不排队
9. 自适应准入    AIMD 滑窗（ingress:2428）— metering::adaptive
10. 内核推理     kernel.infer + per-model 超时（ingress:2442）— TensorZero
  ↓ 响应后（NonStreaming arm，均经 spawn_sink 有界旁路不拖热路径）：
11. guardrail.post 输出审核 + 留存 snapshot（surrogate 态）+ restore（还客户端 PII）
12. L0 缓存写回   spawn（ingress:2476）
13. 计量落账      spawn METERING_SINK（ingress:2490）→ 归还预留
14. TPM 回填      spawn RATELIMIT_SINK（ingress:2519）
15. 留存落 CH/S3  spawn RETENTION_SINK（ingress:2528）
  ↓
IR → wire 出栈（fflocore-ir）→ 客户端
```

**流式差异**：`out` 为 `KernelOutput::Streaming` 时走 `open_stream` [ingress.rs:3693]，计量/留存/限流回填在流**尾**结算（见 `MeteredStream`/`StreamMeterCtx`）。
**旁路 spawn**：11–15 全部 `spawn_sink`（有界 Semaphore + 写失败仅 warn），不阻塞响应返回。

---

## Part 4 · 巨型文件内部地图

这几个文件太大、是「迅速定位」的最大障碍。下面给内部锚点（也是 Part 6 OPT-1 的拆分依据）。

### `ingress.rs`（11.6k 行）— 按职责分块
| 区段 | 行 | 内容 |
|---|---|---|
| 协议 handler | 67–527 | chat/responses/anthropic/gemini/list_models |
| 凭证/审计工具 | 563–748 | `parse_any_credential`、`audit_sandbox`、`vkey_usage` |
| genmedia 全套 | 803–1920 | 图/视/音 create + get + 工具（占 ~1.1k 行）|
| **推理核心** | **2112–2567** | **`run_inference`** — 全部闸门 + 非流式落账 |
| 流式适配器 ×5 | 2589–3690 | `MeteredStream`/`IdleTimeoutStream`/`ModeratedStream`/`RestoreStream`/`RedactStream` |
| `open_stream` | 3693–4033 | 流式主编排 |
| SSE 编解码 | 4034–4205 | `chat_sse`/`gemini_sse`/`anthropic_sse`/`responses_sse` |
| `authorize` + 错误映射 | 4205–4622 | 鉴权 + KernelError→协议错误信封 |

### `state.rs`（6.3k 行）— `AppState`（[state.rs:203]）
- 内核热槽 `ArcSwap<KernelSlot>` [state.rs:563]（读无锁）；router 热槽同款。
- 查找表全是 `Arc<HashMap>`/`Arc<HashSet>`（`single_provider`/`anthropic_providers`/`context_1m_base_models`…）— clone 只增引用计数。
- 234 个方法（访问器 + bootstrap + 热重载 `reload_*`）。genmedia state 构建 [state.rs:449]。

### `admin/mod.rs`（5.8k 行）+ 子模块
- `mod.rs` 是 handler 汇聚 + 共享工具；主题实现散在 11 个子模块（见 Part 2.2）。
- 反复出现的写模式：`读 config 文件 → toml_edit 外科改 → 写盘 → reload_X → 失败回滚 → 落审计`（OPT-2）。

---

## Part 5 · 每-crate 速查卡

| crate | 一句话 | 改这类事看这里 | 关键类型/入口 |
|---|---|---|---|
| **types** | 跨 crate newtype + 错误基座（叶子）| 加共享 id/错误 | `OrgId`/`TeamId`/`ProjectId`/`VirtualKeyId` |
| **config** | TOML/env 反序列化 + 校验 | 加配置项 | `GatewayConfig`、各 `load_*`（`std::fs` 读，仅启动/reload）|
| **net** | 出站 SSRF 守卫（单一真源）| 出站安全 | `validate_outbound_url`、`SsrfGuardResolver` |
| **providers** | 接入矩阵→TZ TOML 渲染 | 加 provider 矩阵条目 | `OwnedModelEntry`、`MatrixCompiler` |
| **ir** | 中立 IR + 4 协议转换器 | 协议转换/reasoning 回传 | `IrRequest`/`IrResponse`/`IrStreamChunk`、`convert/`、`reasoning` |
| **kernel** | 唯一封 TZ 的 crate | 换/升可靠性内核 | `trait ReliabilityKernel`、`TensorZeroKernel`、`KernelRequest` |
| **guardrail** | PII/越狱链（进程内）| 加检测规则 | `GuardrailChain`、`detect.rs`(PII)、`denylist.rs`(越狱) |
| **routing** | 条件+语义降本（进程内 embed）| 路由策略 | `trait Router`、`extract_query`、`RouteDecision` |
| **tenancy** | Org/Team/Project/VKey + 预算（PG）| 身份/预算/迁移 | `TenantStore`、budget gate、`migrations/*.sql`（0001–0016）|
| **metering** | 四维成本账本 + 限流 | 计价/限流 | `UsageEvent`、`cost()`、`native_price.rs`、`ratelimit.rs`、`adaptive.rs` |
| **secrets** | 上游凭证后端 + moka 缓存 | 凭证后端 | `trait SecretBackend`、`FileBackend`/`VaultBackend` |
| **audit** | append-only actor 审计 | 审计事件 | `AuditEvent`、org 维 + 全局 |
| **observability** | metrics/tracing 设施 | 加指标名 | `names.rs`（常量真源）|
| **retention** | CH+S3 分级留存 + GDPR | 留存字段/档位/删 | `InferenceRecord`、`RetentionTier`、`gdpr.rs` |
| **discovery** | 端点探测 + 模型→协议/能力表 | 接新端点/能力 | `MatrixCompiler`、seed 别名映射 |
| **genmedia** | 图/视/音上游（旁路 TZ）| 生成上游 | `ImageGenerationProvider` 等 trait |
| **admin-mcp** | 控制面 MCP（只读+dry-run）| MCP 工具面 | 8 只读 + 2 预览工具，经 HTTP 调网关 |

---

## Part 6 · 优化机会清单（19-单元 fleet 全量审计 + 对抗性复核）

> 前提结论：**热路径工程质量高**（无跨-await 锁、arc-swap 无锁读、大 clone 有 opt-in 闸）。但全量逐行审计推翻了「毫无性能毛病」的初判——挖出真正的**热路径 N+1、逐请求多余分配、SSRF 守卫覆盖不全**等。以下每条均对抗性复核过（file:line 已现场重读）；🔴=独立二次核实（原自动复核证据串位）。
> 编号：`SEC`安全 · `PERF`效率 · `ARCH`结构/DRY · `FE`前端。严重度按「触发频率 × 影响」排。

### 🛡 安全（最高优先）

**SEC-1 · 策略决策（非直接修）· SSRF 连接期 DNS 守卫的覆盖边界** 🔴 ⚖️
> ⚠️ **fleet 原判 HIGH「守卫被绕过」，主控二核后降级为策略决策**——fleet 与初版 grep 都漏看了 `ssrf_guarded_client_builder` 紧邻的一条**反向设计说明**（[net/lib.rs:213-231](../crates/fflocore-net/src/lib.rs) 文档注释）：作者**刻意**只对「取上游响应里的下载 URL 等**攻击者可塑形**的出站」用守卫（genmedia 产物下载），并明文写「**勿**用于 operator 配置的 `api_base`……收紧会误杀内部部署，仍走裸 `reqwest::Client::builder`」。

事实层（准确）：守卫只用在 genmedia 2 个下载路径（[veo.rs:62](../crates/fflocore-genmedia/src/veo.rs)、[seedance.rs:55](../crates/fflocore-genmedia/src/seedance.rs)）；webhook/CH/S3/Vault/embedder 都建裸 `reqwest::Client`。但按作者威胁模型，这些**都是运维/管理员配置的 URL**，属被显式排除的一类，非「疏漏」。
- CH/S3/Vault/embedder = 平台运维自配的基础设施 URL → 与设计意图一致，**不动**。
- 🎯 **[webhook.rs:78](../crates/fflocore-metering/src/notify/webhook.rs)** = 唯一边界情形：告警 webhook URL 由**组织管理员**（多租户下比平台运维低一档信任）配置。恶意 org 管理员可指向 `169.254.169.254`/内网，把网关当 SSRF 跳板。**但**该 client 已设 `redirect(none())`（[webhook.rs:80](../crates/fflocore-metering/src/notify/webhook.rs)，防密钥外泄），缺的只是连接期 IP 黑段；且很多企业跑**内网**飞书/钉钉代理，套黑段会破坏合法部署。

**决策点（留给你）**：org 管理员配的 webhook URL 是否允许打内网？
- 若视 org 管理员为半可信租户 → 给 webhook 套 `ssrf_guarded_client_builder()`（metering 加 `fflocore-net` 依赖），代价=禁内网 webhook 端点。
- 若视 org 管理员为可信运维（当前语义）→ 维持现状，内网 webhook 是特性。
**未实施**——盲套会违背 net 层显式设计并可能破坏内网部署。

**SEC-2 · MEDIUM · kernel→TZ 内部 client 跟随重定向、无 `redirect(none())`**（[kernel/lib.rs:437](../crates/fflocore-kernel/src/lib.rs)）
TZ 的 `TensorzeroHttpClient` 每请求重解析 DNS 且跟随 302，admin 校验过的公网 host 可在**请求期** 302 到 `169.254.169.254`/RFC1918 或 DNS-rebind。代码注释已如实记录此已知局限。
建议：注释保留（正确且承重）；确保它引用的补偿控制（`docs/deployment.md §6` 出网防火墙挡云元数据/私网段）在部署里**真的启用**；跟踪上游 TZ 暴露 redirect 策略。

### ⚡ 效率 · 逐请求热路径

**PERF-1 · HIGH · 预算闸 N+1 串行查询** 🔴（[metering/budget.rs:360](../crates/fflocore-metering/src/budget.rs)）
每个**计价请求**对最多 4 个预算层（org/team/project/vkey）逐个 `await spent_and_max_in_window`（各是一次 `SUM(cost)` 聚合往返），串行叠加延迟。**这纠正了旧版「热路径无 N+1」的误判。**
建议：`futures::future::try_join_all` 让 4 层聚合并发，把 N 次往返压成 1 次延迟。

**PERF-2 · MEDIUM · 预算窗口 spend 每请求重扫 ledger、无缓存**（[tenancy/store.rs:1035](../crates/fflocore-tenancy/src/store.rs)）
`spent_and_max_in_window` 每层每请求对 `inference_usage` 全新 `SUM(cost)` 扫描；Redis 只跟 in-flight 预留，committed 基数每次现算。单租户持续高流量下反复扫同一窗口。
建议：给 committed 窗口 spend 加 1–5s TTL 缓存（复用 moka/Redis），Redis pending delta 叠其上，保正确性。

**PERF-3 · MEDIUM · 计价每请求解析两次**（[metering/budget.rs:339](../crates/fflocore-metering/src/budget.rs) + [metering/sink.rs:65](../crates/fflocore-metering/src/sink.rs)）
预算闸（只读 `is_priceable`）与响应后 sink（读 `.pricing`）各调一次 `resolve()`，各建一个完整 `ResolvedModel`（含 Capability + modality Vec clone）随即丢弃。
建议：给 `Resolver` 加轻量 `pricing_for(provider,model) -> Option<&Pricing>`，两处都调它，跳过 Capability 构造。

**PERF-4 · MEDIUM · `estimate_input_tokens` 序列化 tool-call 只为量长度**（[metering/ratelimit.rs:109](../crates/fflocore-metering/src/ratelimit.rs)）
准入热路径上对每个 `IrInputItem::ToolCall` 做 `arguments.to_string().len()`——把整个 JSON Value 序列化成堆 String 只为读字节数再丢。agent 流量 tool-call 巨大。
建议：`serde_json::to_writer` 进一个只累加字节数的 `CountingWriter`，或按 Value 结构估算，免 String 落地。

**PERF-5 · MEDIUM · `allowed_models` 每次 auth 命中深 clone**（[gateway/auth.rs:55](../crates/fflocore-gateway/src/auth.rs)）
`TenantContext::from(&VirtualKey)` 在**每次 resolve 返回**（含 100% moka 缓存命中）跑 `Arc::new(vk.allowed_models.clone())`，深拷整个白名单 `Vec<String>`。缓存本已持 `Arc<VirtualKey>`。
建议：把 `VirtualKey.allowed_models` 改 `Arc<Vec<String>>`，`from` 变成 `Arc::clone`（引用计数增），零深拷。

**PERF-6 · MEDIUM · L0 缓存键把整个 IR serde 成 String 再 hash**（[gateway/exact_cache.rs:82](../crates/fflocore-gateway/src/exact_cache.rs)）
`cache_key` 对整个归一 IR（instructions+input+tools+extensions）`serde_json::to_string` 落一个堆 String，只为喂给 Sha256。agent 大 prompt 白分配。
建议：`serde_json::to_writer` 直接流进一个 `impl io::Write` 的 Sha256 适配器，去掉整请求 String。

**PERF-7 · MEDIUM · `openai_chat::to_ir` 按值收却按引用迭代、clone 每个串**（[ir/convert/openai_chat.rs:278](../crates/fflocore-ir/src/convert/openai_chat.rs)）
`req: ChatRequest` 按值传入但 `for msg in &req.messages`，逼得逐请求 clone：`reasoning_content`、`tc.id`/`function.name`、`content_to_parts` 里每个文本/图片串。
建议：`for msg in req.messages` 消费 owned，`content_to_parts`/`flatten_text` 按值收 `ChatContent`，串 move 不 clone。

**PERF-8 · MEDIUM · discovery 价表逐查建 tuple + `models_for` O(n)×44 全扫**（[discovery/seed.rs:176](../crates/fflocore-discovery/src/seed.rs) / [183](../crates/fflocore-discovery/src/seed.rs)）
价表/seed 键为 `BTreeMap<(String,String),_>`，每次查建 owned tuple；`models_for` 全 ~5015 条扫描 + 逐条 clone String，admin 目录构建在 44 provider 上循环调 → ~220k 次比较。
建议：tuple key 天然 provider-first 有序，用 `models.range((p,"")..).take_while(|(pp,_)| pp==p)` 拿 O(log n+k)；查表用 `Borrow` 免建 owned tuple。

**PERF-9 · LOW · `single_provider_for` 非流式后段查两次** 🔴（[ingress.rs:2494 & 2543](../crates/fflocore-gateway/src/ingress.rs)）
计量事件与留存 record 各解析一次同一 effective model 的 provider。
建议：kernel 返回后提一次 `let attributed_provider = …`，两处复用。

**PERF-10 · MEDIUM · `extract_query` 纯条件路由部署也每请求分配**（[ingress.rs:2232](../crates/fflocore-gateway/src/ingress.rs) / [routing types.rs:199](../crates/fflocore-routing/src/types.rs)）
只要 `router()=Some` 就无条件调 `extract_query`（反扫 IR + Vec collect + join 新 String），即使没有任何语义档、query 永不被用。
建议：boot 时算 `router_uses_query`（仅当存在 active 语义档才 true），据此 gate 掉该调用。

### ⚡ 效率 · 旁路/非核心路径

**PERF-11 · MEDIUM · full 档 3 个 S3 PUT 串行**（[retention/sink.rs:167](../crates/fflocore-retention/src/sink.rs)）
`upload_full_objects` 串行 await request→response→thinking 三个独立 PUT（各一次 HTTP+SigV4，最长 30s），full 档 record 延迟 2–3×。
建议：`tokio::join!` 三个 `put_json`，签名 CPU 廉价且线程安全，纯并发收益。

**PERF-12 · MEDIUM · GDPR S3 逐对象删除**（[retention/gdpr.rs:171 & 135](../crates/fflocore-retention/src/gdpr.rs)）
被遗忘权按租户/trace 级联删时 `for key in &keys { s3.delete(key).await? }` 一次一往返；大 full 档租户上千对象。
建议：用 S3 `DeleteObjects` 批量（≤1000/次）或 `buffer_unordered(N)` 有界并发。

**PERF-13 · MEDIUM · `genmedia_effective_view` 图像生成路径同步 fs 读 + toml 重解析**（[state.rs:4042](../crates/fflocore-gateway/src/state.rs)）
图像生成 BYOK 回退路径上 `load_genmedia_config`（`std::fs::read_to_string` + `toml::from_str`）同步阻塞异步 runtime。**修正旧版「std::fs 仅在启动/reload」**——此处在请求路径。
建议：boot + `reload_genmedia` 时把 effective `GenMediaUpstreams`（或 4 个 base_url）存进 `ArcSwap`，view 走 `.load()` 快照读。

**PERF-14 · MEDIUM · genmedia 下载 buf 已知 Content-Length 仍 `Vec::new()`**（[seedance.rs:230](../crates/fflocore-genmedia/src/seedance.rs) / [veo.rs:262](../crates/fflocore-genmedia/src/veo.rs)）
刚读过 `content_length()` 做超限守卫，紧接着 `Vec::new()` 累加多 MB 视频 → ~log2(size) 次重分配 + memcpy。
建议：`Vec::with_capacity(content_length.min(max_bytes))`（clamp 防离谱值）。

**PERF-15 · MEDIUM · guardrail 流式 detect 重扫 + restore 双扫**（[guardrail/stream.rs:124](../crates/fflocore-guardrail/src/stream.rs) + [guardrail/chain.rs:198](../crates/fflocore-guardrail/src/chain.rs)）
`StreamRedactor::feed` 每 chunk 对 carry 跑 `detect()`（7 regex）2–3 次（越界检查 + prefix 脱敏 + flush）；`restore` 对每个 handle 做 `contains()`+`replace()` 双扫 + realloc，即使无 PII。
建议：`detect(carry)` 算一次复用 spans；restore 去掉冗余 `contains` 守卫（`replace` 本就 Cow no-op），或先 `if !s.contains("[[PII:") { return }` 快速短路。

**PERF-16 · MEDIUM · admin 预算状态列表 N+1**（[gateway/tenant_admin.rs:377](../crates/fflocore-gateway/src/tenant_admin.rs)）
`budgets()` 载全部预算行后逐行 `spent_in_window` 串行 await。admin 只读，紧迫度低于 PERF-1。
建议：一次 `GROUP BY` 聚合，或 `join_all` 并发。

### 🏗 结构 / DRY / 可维护性

**ARCH-1 · HIGH · `run_inference` 与 `open_stream` 重复 ~250 行闸门链**（[ingress.rs:2136](../crates/fflocore-gateway/src/ingress.rs) vs [3713](../crates/fflocore-gateway/src/ingress.rs)）
整条 pre-kernel 准入链（tpm 估算/限流/预算 4 arm/guardrail.pre/路由+白名单+改写/protocol_variant/cache_scope/context-1m/凭证/prefix-cache）在非流式与流式两函数里逐字重复。改一处漏另一处是真实风险。
建议：抽 `async fn admit_and_dispatch(...) -> Result<(KernelRequest, GateCarry), IngressError>` 返回构好的 KernelRequest + ctx 束，两路共用。

**ARCH-2 · HIGH · `delete_org` preview 与 apply 两份手动同步的 cleanup 列表**（[admin/tenancy.rs:908 vs 952](../crates/fflocore-gateway/src/admin/tenancy.rs)）
预览数 5 个 `(env,table)` 对 + 凭证检查，apply 又手写**同样** 5 对 + 各自 live-swap。唯一防漂移的是两处手同步 → 加一个删除类别就可能预览与实删不一致（预览说删 5 类、实际删 6 类）。
建议：单一真源 `const ORG_CONFIG_CATEGORIES: &[(&str,&str)]`，预览与 apply 都由它驱动。

**ARCH-3 · HIGH（导航）· 巨型文件**
`ingress.rs` 11.6k、`state.rs` 6.3k、`ir` 7.2k——「修功能难定位」头号根因。**修正**：`admin/mod.rs` 5.8k 里 **96% 是单个 `#[cfg(test)] mod tests`**（[238–5846](../crates/fflocore-gateway/src/admin/mod.rs)），生产码仅 1–237。
建议：① `ingress.rs` 按 Part 4 分块拆（handlers/inference/stream/genmedia/auth）；② `admin/mod.rs` 的测试挪进对应子模块（catalog/tenancy/routing…）。均纯移动、零行为变更、golden 可护。

**ARCH-4 · MEDIUM · config 11 个 `load_*()` 近乎复制**（[config/lib.rs:694…](../crates/fflocore-config/src/lib.rs)）
`load_budgets/notifiers/rate_limits/retention_tiers/…` 共享同样 6 行体（read→map_err→from_str→redact）。
建议：泛型 `fn load_toml<T: DeserializeOwned>(path, what) -> Result<T,String>`，各 loader 变一行。

**ARCH-5 · MEDIUM · admin 写-handler 样板重复 + 已有骨架未复用**
`routing.rs` 已有 `apply_routing_file_mutation`（[routing.rs:1044](../crates/fflocore-gateway/src/admin/routing.rs)：锁→路径→读→改→原子写→reload→失败回滚）——但**只自己用**；`clientconfig.rs` 三处（[276/353/460](../crates/fflocore-gateway/src/admin/clientconfig.rs)）逐字重复 write→reload→rollback；`retention.rs` 4 个 param 结构复制 7 字段 scope 块（[234…](../crates/fflocore-gateway/src/admin/retention.rs)）；`admin_auth.rs` `Capability`/`AnyCapability` 两 arm 各 35 行仅谓词不同（[548](../crates/fflocore-gateway/src/admin_auth.rs)）。
建议：把 `apply_routing_file_mutation` 泛化为 `apply_config_file_mutation(path, reload_fn, produce)` 共享骨架；retention 抽 `ScopeFilter`（`#[serde(flatten)]`）；authz 两 arm 折成一个谓词。**回滚/审计正确性收敛到一处**（漏回滚/漏审计是这类代码最常见 bug）。

**ARCH-6 · LOW · 死 pub API `required_env_keys()`** 🔴（[providers/lib.rs:944](../crates/fflocore-providers/src/lib.rs)）
全工作区仅 2 个测试调用者，无生产调用。
建议：接进它本该服务的凭证/env 覆盖检查，或删掉，或至少降 `pub(crate)`。

**ARCH-7 · LOW · 2 个 clippy 告警（测试代码）** + **5 层流适配器**（保留）
`admin/mod.rs:835/893` 的 `HOME_ENV_LOCK` 跨 await 在 `#[tokio::test]` 里（非生产）→ 加 `#[allow]` 或改 `tokio::sync::Mutex` 使 clippy 归零。`MeteredStream→IdleTimeout→Moderated→Restore→Redact` 5 层各有独立职责，**建议保留**（合并牺牲清晰度），仅记录为有意分层。

### 🖥 前端（console）

**FE-1 · MEDIUM · 无 code-splitting，全 UI 一个 ~490KB 包**（[console/src/App.tsx:7](../console/src/App.tsx)）
静态 import 全部 13 个顶层视图（Models 2700 行、DataFlow 1947、Tenants 2083、Playground 1297），无任何 `React.lazy`/`import()`，vite 无 manualChunks。
建议：把重的少首屏视图（Models/DataFlow/Tenants/Playground/Routing）改 `React.lazy`+`<Suspense>`，初始 JS 砍一半以上。

**FE-2 · MEDIUM · `Usage.tsx` 无 `useMemo`，每次渲染重算跨-org 合并**（[console/src/views/Usage.tsx:624](../console/src/views/Usage.tsx)）
`mergeCost`/`mergeLogs`/`mergeSummary`/`mergeSeries` 在组件体与 JSX 内联跑，主题切换/下拉开合/任一 useState 变都重算。
建议：`useMemo` keyed on `[data]`（`mergedLogs` 加 `[data,limit]`），照抄本仓 `DataFlow.tsx:1058` 已有范式。

### ✅ 已核实为「干净」（别再花时间查这些）

- **热路径无跨-await 锁**：clippy 实证 + `AppState` 走 `Arc<HashMap>`+`ArcSwap` 无锁读。
- **guardrail PII regex 已缓存**：`detect.rs`+`denylist.rs` 均 `OnceLock<Vec<Regex>>`，无逐请求重编译。
- **大 clone 有闸**：`resp.clone()`（L0 写回）/`ir.clone()`（full 档留存）均 opt-in/Full 档条件闸住，有意权衡。
- **计量/留存/限流回填全走有界 spawn**：`spawn_sink`+Semaphore，不拖热路径响应返回。
- ⚠️ **已被推翻的旧「干净」判断**：「无热路径 N+1」→ 见 PERF-1；「std::fs 仅在启动/reload」→ 见 PERF-13。全量审计比 grep 更可靠。

---

## Part 7 · 覆盖度与方法

- **图谱（Part 1–5）**：高置信。crate 边取自 `Cargo.toml`；功能索引取自 `app.rs` 路由装配全文 + fleet 各单元 `feature_index`；ingress/state/app 逐行读。
- **优化（Part 6）**：**19-单元多智能体全量审计**（每单元逐行读 + 对抗性复核，共 40 agent / 3.9M token / ~18min）+ `cargo clippy --workspace` 实跑。每条发现现场重读 file:line；🔴 标记项因原自动复核证据串位，已由主控**独立二次 grep 核实**（SSRF 覆盖、死代码调用者、预算闸循环体、single_provider 双查）。
- **未覆盖**：console 仅做了要点 pass（FE-1/FE-2 已足代表）；`third_party/tensorzero`、`.claude/worktrees/` 按设计排除；63 条 low-severity 发现未逐条对抗复核（多为局部微优化，本文只收 high/medium 已核实项）。
- **落地状态**：✅ **PERF-1 已实施**（[budget.rs:358](../crates/fflocore-metering/src/budget.rs) 改 `join_all` 并发；clippy 干净 + 90 单测过）。⚖️ **SEC-1 转为决策待定**（见上，盲改会违背 net 层设计）。
- **后续顺序建议**：ARCH-1 / ARCH-3（拆 `ingress.rs`、挪 admin 测试）兑现「迅速定位」；PERF-3/4/5/6（逐请求微分配，低风险高频）批量收；FE-1/2 前端按需。
