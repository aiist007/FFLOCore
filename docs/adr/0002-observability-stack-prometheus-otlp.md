# ADR 0002 — 可观测栈选型（Prometheus metrics + OTLP tracing）

> 版本：v1.0｜2026-06-06｜**状态：Proposed（待批准；批准后转 Accepted）**
> 范围：P3a「可观测导出」引入的 metrics / tracing 栈选型。批准后作为 **P3a 实现**的工程依据。
> 决策者：J（用户）。提案：本文。承接 [`adr/0001`](0001-data-stack-postgres-sqlx-redis.md) 的「已在树即低成本」方法论。

---

## 1. 背景（Context）

P3a 把网关从「只有 `fmt` 日志」升级为生产级可观测面：Prometheus 指标（`/metrics`）+ OTLP 分布式追踪（span 贯穿 relay）。需定：用哪些库、谁拥有全局观测设施、如何不破「只有 kernel 碰 TZ」的边界、`/metrics` 怎么暴露。

**已锁定约束**：kernel-free（新观测 crate 不碰 `tensorzero*`）；CI 离线绿（只 fmt/clippy/check + cargo-deny）；对内私有化。

**关键发现（已实测 `Cargo.lock`）—— 整套观测栈已在树，边际成本近零：**

| crate | 版本 | 现状 | 来源 |
|---|---|---|---|
| `metrics`（facade） | 0.24.6 | ✅ 在树 | TZ 埋点 |
| `metrics-exporter-prometheus` | 0.18.3 | ✅ 在树 | TZ `setup_metrics` |
| `opentelemetry` / `opentelemetry-otlp` / `opentelemetry_sdk` | 0.32 | ✅ 在树 | TZ otel |
| `opentelemetry-semantic-conventions` | 0.32 | ✅ 在树 | TZ otel |
| `tracing-opentelemetry` | 0.33 | ✅ 在树 | TZ otel bridge |
| `tracing-subscriber` | 0.3.23 | ✅ 在树（gateway 已用） | gateway main |
| `tonic` / `prost`（OTLP grpc 传输） | — | ✅ 在树 | TZ |

**第二关键发现（已核源码）**：嵌入 TZ（`EmbeddedGateway`）**不**自动装全局 metrics recorder / tracing subscriber——`setup_observability`/`setup_metrics` 仅 TZ 自带 HTTP gateway 调用。FFLO gateway 今天已自装 `fmt` subscriber 且与嵌入内核共存无碍即证：**FFLO 拥有全局观测设施**。

→ 选在树 facade + exporter，**pin 复用、零新增直接依赖**；TZ 自身 `metrics::`/`tracing::` 调用顺势流入 FFLO 的 registry/subscriber。

---

## 2. 决策（Decision）

### D1 · 指标 = **`metrics` facade + `metrics-exporter-prometheus`（FFLO 装全局 recorder）**
FFLO 启动期 `PrometheusBuilder::install_recorder()`（仿 TZ `setup_metrics`）拿 `PrometheusHandle`，`/metrics` 调 `handle.render()`。业务埋点用 `metrics::counter!`/`histogram!` facade。**TZ 的 `tensorzero_*` 指标免费流入同一 registry**。

### D2 · 追踪 = **`opentelemetry-otlp` + `tracing-opentelemetry`（自建 layer，不依赖 `tensorzero-otel`）**
`fflocore-observability` 用**裸** otel crate 构造 OTLP 导出 layer（仿 TZ `build_opentelemetry_layer` 的设计意图，**不链接 `tensorzero-otel`** 这个 TZ crate → 守边界）。layer 恒注册、**默认禁用**，配 `FFLOCORE_OTLP_ENDPOINT` 才导出。嵌入 TZ 的 inference span 经同一 subscriber 自动接续。

### D3 · 新 crate = **`fflocore-observability`（kernel-free、零新依赖）**
沿用 P2「每关注点一个 kernel-free crate」范式。只产**设施 + 名字常量**（recorder 安装器 / OTLP layer 构造器 / 指标名常量 + `describe!`），**不含埋点**（埋点用 facade 散在各业务 crate）。

### D4 · `/metrics` 暴露 = **主端口开放 + `FFLOCORE_METRICS_ENABLED` 开关（无鉴权，靠网络策略）**
对齐 TZ 标准 Prometheus 抓取做法（scraper 友好、tokenless）。默认开、可关。指标为聚合值、基数受控 → 敏感度低。**不**挂 admin bearer 门（避免抓取凭证与 reload/add_provider 强权 token 耦合）。若企业要求隔离，设计留专用 `FFLOCORE_METRICS_ADDR` 端口扩展位（顺延）。

### D5 · OTLP 默认禁用、env 启用
`FFLOCORE_OTLP_ENDPOINT` 未配 → 不导出（零网络/零开销）；`FFLOCORE_OTLP_SAMPLE_RATIO` 默认 1.0（parent-based）。`OtelGuard` 进程退出 flush。

### D6 · 基数纪律（硬约束）
Prometheus label **只用有界维**（protocol / provider / model / outcome 闭集）；**绝不**用 trace_id / virtual_key_id / org_id / team_id 当 label。租户级归因走账本（P2b.1）/ ClickHouse（P3b）；Prometheus 只服务运维聚合。高基数维放 **span 属性**（span 可承）。

---

## 3. 备选与权衡（Alternatives Considered）

| 维度 | 备选 | 否决理由 |
|---|---|---|
| 追踪 layer | **依赖 `tensorzero-otel`**（直接复用其 `build_opentelemetry_layer`） | **破边界红线**（`tensorzero-otel` 是 TZ crate，只有 kernel 可碰）；自建 layer 用在树裸 otel crate 即可，零额外成本 |
| 指标库 | 裸 **`prometheus`** crate（自管 registry） | 放弃 facade → TZ 的 `tensorzero_*` 指标无法流入；`metrics` facade 复用更优、解耦埋点与 exporter |
| 指标库 | **不做 metrics、只 tracing** | F6.5 明列 Prometheus；且 metrics 最直接解锁 P2 留账（fallback/降级 counter） |
| recorder 归属 | 复用 TZ HTTP gateway 的 recorder | 嵌入模式不跑 HTTP gateway、不装 recorder → 必须 FFLO 自装 |
| `/metrics` 鉴权 | admin bearer 门 | 抓取凭证与强权 admin token 耦合（权限偏高）；Prometheus 期望 tokenless/专用 token |
| OTLP 默认开 | 启动即导出 | 无 collector 时空转/报错；默认禁用、env 启用更稳 |

---

## 4. 后果（Consequences）

**正面**
- 依赖边际成本近零：观测栈全在树，pin 复用，cargo-deny 在树即已过；二进制/审计面零膨胀。
- TZ 指标/ span 免费汇入同一栈（facade + 共享 subscriber）。
- 边界守住：`fflocore-observability` 为零-TZ crate，用普通 exporter crate，不破「只有 kernel 碰 TZ」。
- 解锁 P2 留账：credential fallback counter（P2b.4）、依赖降级态 gauge（P2b.3）。

**成本/负面**
- 全局 recorder/subscriber 单例：FFLO 与（未来若变的）嵌入 TZ 行为耦合——实现期需「装失败 → 已存在」兜底 + warn，不 panic。
- `/metrics` 主端口开放依赖部署侧网络策略（私有化内网可接受；文档须强调）。
- OTLP 正确 flush 依赖 `OtelGuard` 生命周期管理（进程退出 drop 时 flush）；漏持有则末批 span 丢。
- 基数纪律靠开发自律 + 回归护栏（断言渲染输出无高基数串）守，非框架强制。

---

## 5. 落地清单（P3a 开工即按此）
1. 新建 `crates/fflocore-observability`（kernel-free）+ 上述依赖（pin 在树版本）；`deny.toml` 复核新直接依赖许可（exporter crate 均 MIT/Apache，在树即已过）。
2. `prometheus::install()` + `/metrics` 路由（`FFLOCORE_METRICS_ENABLED` 开关）；指标名常量 + `describe!`。
3. `build_subscriber`（`Registry + EnvFilter + fmt + otel layer`）取代 `main.rs` 现 `fmt().init()`；`OtelGuard` 持到退出。
4. 各业务点加 facade 埋点（counter/histogram + `#[instrument]` span）；基数守卫回归测试。
5. env-gated OTLP 往返测试（缺 `FFLOCORE_TEST_OTLP_ENDPOINT` 自跳）+ 内存 exporter span 树断言。

---

## 相关文档
| 文档 | 关系 |
|---|---|
| [`p3-plan.md`](../p3-plan.md) | 本 ADR 落实其 P3a 卡的栈选型 |
| [`superpowers/specs/2026-06-06-p3a-observability-export-design.md`](../superpowers/specs/2026-06-06-p3a-observability-export-design.md) | P3a 详细设计（本 ADR 的工程依据） |
| [`architecture.md`](../architecture.md) | §L6 可观测职责（146-148）、§6 技术栈（OTLP/Prometheus/Grafana 263） |
| [`adr/0001`](0001-data-stack-postgres-sqlx-redis.md) | 「已在树即低成本」方法论先例 |

---

*ADR 0002｜v1.0｜2026-06-06｜FFLO·百工 FFLOCore · 可观测栈选型*
