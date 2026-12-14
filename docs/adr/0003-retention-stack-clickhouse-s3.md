# ADR 0003 — 内容留存数据栈选型（ClickHouse 热 + S3/R2 冷 · 分级留存）

> 版本：v1.0｜2026-06-06｜**状态：Accepted（用户已拍三项核心决策；本 ADR 据此细化为工程依据）**
> 范围：P3b「L6 内容留存」首次引入 ClickHouse + 对象存储数据栈。落实 [`p3b-plan.md`](../p3b-plan.md) §2 三项决策，**取代** [`adr/0001`](0001-data-stack-postgres-sqlx-redis.md) D4「ClickHouse 缓到 P3」的占位结论，作为 **P3b.1/2/3 实现**开工的工程依据。
> 决策者：J（用户，2026-06-06 拍板①FFLO 独立 schema ②直接异步批量写 ③reqwest+aws-sigv4）。提案：本文。承接 ADR 0001/0002「已在树即低成本」方法论。

---

## 1. 背景（Context）

P2（多租户治理，并入 main `5c42d91`）把成本账本（P2b.1，四维 token/cost 聚合）与 actor 审计（P2b.5）落到 **Postgres**；P3a（可观测导出，分支 `claude/great-kare-bfb8df`）把网关升级为 metrics + OTLP tracing，贯穿了 `trace_id`（W3C）。P3b 要落地的是**第三类数据**——**全量推理内容的分级留存**（PRD F6.2/6.3/6.4、architecture §L6 146 / §5.4 231）：每次推理的完整 req/resp/thinking 内容档案，供合规留存 / 取证 / 回放。

**与已有持久化的边界（关键，避免重叠）**：

| 数据 | 落库 | 用途 | P3b 态度 |
|---|---|---|---|
| actor 审计（谁对哪个租户资源做了什么） | PG（P2b.5 `audit_log` + 触发器防改） | 合规问责 | **不重做** |
| 四维成本账本（token/cost 聚合） | PG（P2b.1 `inference_usage`） | 计费/预算/限流 | **不重做**；权威成本仍在 PG |
| **全量推理内容记录**（req/resp/thinking） | **CH（热元数据）+ S3/R2（冷大对象）** | **内容档案 / 取证 / 回放 / GDPR** | **P3b 新增** |

→ 留存表是**内容档案**（大体量、读侧偶发取证），与 PG 的**计费聚合**（小体量、读侧高频）用途正交，正是 ADR 0001 D4 触发条件①「全量留存体量压垮 PG / 不该塞 PG」的兑现点。

**已锁定约束**（沿用 P2/P3a 硬纪律）：

- **边界纪律**：只有 `fflocore-kernel` 可依赖 `tensorzero*`；`fflocore-retention` 是零-TZ crate，只产中立结构 / SQL / HTTP 客户端。**不**链接任何 `tensorzero*` crate（含其 clickhouse 模块）。
- **clean-room**：数据模型仅参考设计意图，不移植 AGPL 代码。
- **CI 离线绿**：CI 只 fmt/clippy/check + cargo-deny；触库测试本地门禁，env-gated（PG/Redis 既有范式，P3b 加 ClickHouse/S3 同范式）。
- **凭证红线**：CH / S3 连接串含密钥 → 不入仓、不明文落日志（脱敏 Debug + sanitized URL + sensitive header）。
- **对内最终一致即可**：留存是旁路数据生命周期，非热路径强一致刚需。

**关键发现（已核 `Cargo.lock` + vendored TZ 源 + ClickHouse 官方文档）—— 数据栈依赖全在树，零新增传递 crate：**

| 能力 | crate / 手段 | 现状 | 来源 |
|---|---|---|---|
| CH 写入 | `reqwest` HTTP（**无专用 clickhouse crate**） | ✅ 在树 | TZ 即经 `reqwest` POST CH（`production_clickhouse_client.rs`） |
| S3 签名 | `aws-sigv4` **1.4.4** + `aws-credential-types` 1.2.14 + `aws-smithy-runtime-api` 1.12.3 + `reqwest` | ✅ 在树（TZ 为 Bedrock 拉入 AWS 基座；**`aws-sdk-s3` 不在树**） | TZ `providers/aws_common.rs::sign_request` |
| 序列化 / URL / 密钥 / 时间 | `serde_json` / `url` / `secrecy` / `chrono` / `async-trait` / `tracing` | ✅ 在树 | P2/P3a 既用 |

→ `fflocore-retention` **pin 复用在树版本**，须**声明** `aws-sigv4` 等为直接依赖（在树≠可直接 `use`），但**不拉任何新传递 crate**（同 P3a 把在树 otel/metrics 声明为直接依赖的范式）。`aws-sdk-s3` 不在树 → 选它即新增直接依赖**且**拉整套 s3 客户端栈传递 crate，故否决。

---

## 2. 决策（Decision）

### D1 · 接入方式 = **FFLO 独立 ClickHouse schema（共栈、不开 TZ observability）** 〔用户拍板①〕

共用一个 CH 实例，FFLO 建**自己的**留存表 `inference_records`，经 HTTP/reqwest 异步批量写；**不**打开 `EmbeddedGateway.clickhouse_url`（TZ 的推理 observability 默认仍 `None`=关）。

- 理由：对齐 architecture:149「FFLO 在 L6 写自己的内容留存到同栈 CH/S3，二者数据模型独立、共用基础设施」；FFLO 全权掌控 schema / 留存档位 / GDPR 删除钩子；不被 TZ schema 演进绑架。
- TZ observability 作**可选附加**（运维想看 TZ 内核内部推理指标时另开 `clickhouse_url`），默认不开、省一份写入开销——与 P3b 留存目标正交。

### D2 · 写入路径 = **直接异步批量写入器（off 热路径，仿 P2b.1 metering）** 〔用户拍板②〕

响应后把留存记录推入**有界内存缓冲**，按条数/时间 flush 一次 `INSERT … FORMAT JSONEachRow`（HTTP）；off 热路径（`tokio::spawn` 旁路，仿 P2b.1 `DbMeteringSink`）。**否决**「先落 PG 再 ETL」（PG 写放大正是要避免的、多一个 ETL 件、PRD §10.2.1 已倾向直写）。

- **旁路语义（fire-and-forget）**：`RetentionSink::record(&self, rec)` **不返 Result**，写失败仅 `tracing::warn!` 吞掉（对内最终一致），**绝不**回传错误到请求热路径——镜像 `MeteringSink`（archetype A），**非** `AuditSink`（archetype B，返 Result 可阻断动作）。留存是数据生命周期、非合规闸。
- **缓冲丢失边界（文档化）**：进程崩溃丢内存中未 flush 批；对内内容留存可接受（对称 P2b.1「D4 不超收」哲学——宁缺勿错）。CH 侧叠加 `SETTINGS async_insert=1, wait_for_async_insert=1`（服务端批量 + 落盘确认）。
- **批量增量（P3b.1 首切）**：首切以 **CH 服务端 `async_insert` 批量** 为主、客户端**单条直写**（一 record 一 POST，仿 metering per-record 写），崩溃丢失边界收窄至 in-flight 未确认 POST；**客户端内存缓冲为后续优化**（写入量大时再加 count/time flush）。这与「异步批量写」一致——批量发生在 CH 服务端。

### D3 · CH 客户端 = **裸 `reqwest` HTTP（镜像 TZ 模式，零新依赖）**

`fflocore-retention` 自建一个最小 CH HTTP 客户端，**镜像** TZ `ProductionClickHouseClient` 的安全/请求范式（不链接 TZ）：

- **INSERT**：`POST` 到 sanitized URL（`?database=<db>` 已 baked），body = `INSERT INTO inference_records\nSETTINGS async_insert=1, wait_for_async_insert=1, date_time_input_format='best_effort'\nFORMAT JSONEachRow\n{newline-joined JSON rows}`；空行短路（不发空 INSERT）；`200`=成功，否则 body 文本即错误。
- **认证经 header**：`X-ClickHouse-User` / `X-ClickHouse-Key`（key 标 `set_sensitive(true)`）；user:pass 从 URL 解析后**剥离**入 `sanitized_database_url`——**凭证绝不入 URL / 日志 / 错误体**。
- **scheme 限 http/https**（拒原生 `clickhouse://`，HTTP 接口端口 8123/8443）；client 设 `pool_idle_timeout(2s)` + `tcp_keepalive(60s)`（对齐 CH HTTP keep-alive，避连接重置 flake）。
- **健康检查**：`GET <base>/ping` 2xx；删除/计数走 `POST` body=SQL + `?param_<k>=<v>` 绑定参数。

### D4 · S3 客户端 = **`reqwest` + `aws-sigv4` 手签 REST（不引 `aws-sdk-s3`）** 〔用户拍板③〕

`fflocore-retention` 自建 ~40 行 S3 签名 helper，**镜像** TZ `aws_common.rs::sign_request`（aws-sigv4 1.4.4 版本正确 API）：

- 流程：`Credentials::new(ak, sk, None, None, "fflocore")` → `Identity` → `v4::SigningParams::builder().identity().region("us-east-1").name("s3").time(now).settings(SigningSettings::default()).build()` → `SignableRequest::new(method, url, header_pairs, SignableBody::Bytes(&body))?`（**返 Result，须 `?`**）→ `sign(req, &params.into())?.into_parts()` → 把 `instructions.headers()` 拷入 `reqwest::HeaderMap`（vacant-entry 保留调用方 header）→ `client.put(url).headers(signed).body(body).send()`。
- **MinIO/R2/S3 通用规则**：**path-style**（`http://host:port/<bucket>/<key>`，**不**用 virtual-host）；service=`s3`、region=`us-east-1`；`SigningSettings::default()`（`PercentEncodingMode::Double`）S3 正确、**不**改；**不**手设 `Host` / `x-amz-content-sha256`（签名器自动派生并签）；**签的字节/URL 必须与实际发送完全一致**（含 query string）；list-by-prefix=`GET /<bucket>?list-type=2&prefix=<org>/...`。
- 配 `aws-sigv4`/`aws-credential-types`/`aws-smithy-runtime-api` 为**直接依赖**（在树版本 pin），零新传递 crate；header 类型走 `reqwest::header::*` 避免 http crate 双版本 skew。

### D5 · 数据模型 = **CH `inference_records`（MergeTree）+ S3 分级布局 + off/metadata/full 三档**

**CH 表（append-only、按天分区、ORDER BY 升序基数）**：

```sql
CREATE TABLE IF NOT EXISTS inference_records
(
    org_id            String              CODEC(ZSTD(1)),
    ts                DateTime64(3, 'UTC') CODEC(Delta, ZSTD(1)),
    trace_id          String              CODEC(ZSTD(1)),
    request_id        String              CODEC(ZSTD(1)),
    team_id           String              CODEC(ZSTD(1)),
    project_id        String              CODEC(ZSTD(1)),
    virtual_key_id    String              CODEC(ZSTD(1)),
    model             LowCardinality(String),
    provider          LowCardinality(String),
    finish_reason     LowCardinality(String),
    streaming         UInt8,
    input_tokens      UInt64,
    output_tokens     UInt64,
    reasoning_tokens  UInt64,
    cached_tokens     UInt64,
    cache_write_tokens UInt64,
    cost_usd          Nullable(Decimal(18, 9)),
    latency_ms        Nullable(UInt32),
    route_decision    String,
    retention_tier    LowCardinality(String),   -- 'metadata' | 'full'（off => 不落行）
    req_s3_key        String,                   -- full 档才填，否则 ''
    resp_s3_key       String,
    thinking_s3_key   String
)
ENGINE = MergeTree
PARTITION BY toYYYYMMDD(ts)
ORDER BY (org_id, toStartOfHour(ts), trace_id)
TTL toDateTime(ts) + INTERVAL 90 DAY
SETTINGS ttl_only_drop_parts = 1, index_granularity = 8192;
```

- **类型纪律**（CH 文档复核）：`org_id`/`trace_id`/`request_id`/`virtual_key_id` 高基数→`String`；`model`/`provider`/`finish_reason`/`retention_tier` 低基数枚举→`LowCardinality`（**绝不**把 trace_id 套 LowCardinality）；`ts`=`DateTime64(3,'UTC')`；tokens=`UInt64`（对齐 `IrUsage` u64，免 cast）；`cost_usd`=`Nullable(Decimal)`（缺价存 NULL 不伪造 0，守 P2b.1「NULL≠0」不变量）。
- **ORDER BY (org_id, toStartOfHour(ts), trace_id)**：低基数 org_id 在前驱动主索引 + 压缩；高基数 trace_id 殿后。匹配 GDPR 删除谓词（org_id / org_id+trace_id）。
- **TTL + `ttl_only_drop_parts=1`**：到期按整 part/分区丢（与按天分区对齐，省整 part 重写）；90 天为默认，可调。

**S3/R2 布局**：`s3://<bucket>/<org_id>/<YYYY>/<MM>/<DD>/<trace_id>/{request,response,thinking}.json`
- org 前缀利于 GDPR 按租户前缀批删 + 生命周期策略；trace 段使单条可寻址（GDPR 单条擦除不波及他 trace）。

**分级档位（per-tenant 策略，默认 `metadata`）**：
- `off` → 不落任何记录（CH 无行、S3 无对象）；
- `metadata` → 落 CH 记录（无内容、`req/resp/thinking_s3_key=''`）；
- `full` → 落 CH 记录 + req/resp/thinking 大对象入 S3、CH 存引用 key。

**承重接缝（已就位，零返工接入）**：P3a.2 `trace_id`（W3C）→ 留存主键（**回退**：无 OTLP layer 时 span 的 otel `trace_id` 可能为 0 → 回退 `x-request-id` header，见 D6 gotcha）；P2b.1 `IrUsage`（Copy，5×u64）→ tokens 维（**陷阱**：`input_tokens` 已含 cached+cache_write，不可二次相加）；P2a `TenantContext`（`OrgId(String)` 等 newtype，`.0` 取内）→ 四维归因；`IrResponse.output: Vec<IrOutputItem>`（Message/Reasoning/ToolCall）→ resp+thinking 内容。

### D6 · GDPR 级联删除 = **CH lightweight DELETE（scoped）+ S3 对象/前缀删 + 落审计**

GDPR「被遗忘权」按删除粒度分谓词/前缀（codex P1 复核：trace 级**绝不**退化为整租户删）：

- **trace 级**（删单次推理）：读 CH 行的 `req/resp/thinking_s3_key` → 删这些 S3 对象 → CH `DELETE FROM inference_records WHERE org_id = {org:String} AND trace_id = {tid:String}`（org_id 谓词守隔离）。
- **租户级**（删整个 org）：S3 删 `<org_id>/` 前缀（list-by-prefix 分页删）→ CH `DELETE FROM inference_records WHERE org_id = {org:String}`。
- **删除语义**：默认用 **lightweight DELETE**（`DELETE FROM …`）——经 `_row_exists` 掩码、**默认同步**（`lightweight_deletes_sync` 默认开，测试可即刻 `SELECT count()` 断言），后续 merge 物理清除。**真正的内容**（大 body/thinking）在 **S3 是真删**（DELETE 对象即物理移除）；CH 仅存元数据+引用，掩码即达实务合规。
- **硬擦除补充路径**（合规审计要求物理重写 part 时）：`ALTER TABLE inference_records DELETE WHERE … SETTINGS mutations_sync = 2`（阻塞至全副本擦除）——重 IO、仅 admin 批量用，**不**上热路径。
- **append-only 与删除的张力**：留存本是 append-only，GDPR 删除是合规刚需例外——经**受控 admin 路径**执行，**删除动作本身落 P2b.5 PG 审计**（who/when/scope），谓词参数化（`{name:String}`）防注入。

### D7 · dev 栈 = **docker-compose 加 ClickHouse + MinIO；触库测试 env-gated**

- `docker-compose.yml` 加 **ClickHouse**（官方镜像，HTTP 8123）+ **MinIO**（S3 兼容，仿 R2/S3）；`.env.example` 加 `FFLOCORE_CLICKHOUSE_URL` / S3 端点+桶+AK/SK（**不含真实密钥**）。
- 触库集成测试**双 gate**（仿 P2 `store_or_skip`）：`#[ignore = "env-gated：需 docker compose up + FFLOCORE_TEST_CLICKHOUSE_URL"]` + 运行期 `let Some(ch) = ch_or_skip().await else { return; };`（缺 `FFLOCORE_TEST_CLICKHOUSE_URL` / `FFLOCORE_TEST_S3_*` 自跳）；默认 `cargo test` 零触库、离线绿。

### D8 · 配置 + 装配 = **GatewayConfig seed + AppState `Option<Arc<dyn RetentionSink>>`（旁路非致命）**

- config：`GatewayConfig` 加 `pub retention: Option<String>`（TOML 文件路径）+ CH/S3 连接 env；`load_retention(path) -> Result<Vec<RetentionSeed>, String>`（镜像 `load_rate_limits`：`XxxFile` wrapper + `toml::from_str` + `redact_toml_error`）；含 DSN 的 seed 给**手写脱敏 Debug**（仿 `NotifierSeed`），绝不打印裸连接串。
- AppState：`Inner` 加 `retention: Option<Arc<dyn RetentionSink>>`，`bootstrap` 按 config 构造（**旁路→失败 warn+None 非致命**，让网关仍起；但若加闸式校验须置于 match arm **外**无条件 fail-fast，遵 P2b.6 codex 教训）；加 `pub fn retention(&self)` getter + `#[cfg(test)] with_…_retention(…)` 注入构造器。
- ingress：非流式（`KernelOutput::NonStreaming(resp)` arm）与流式（`MeteredStream` 尾 `Poll::Ready(None)`）**两处**各加独立 `if let Some(...)` 旁路 `tokio::spawn(retention.record(rec))`；**move 前**克隆 `IrRequest`/`model`/trace_id（`KernelRequest::new` 会 move）；enable-gate 同 metering（`state.retention().zip(tenant.as_ref())`，passthrough/dev 跳过）。

---

## 3. 备选与权衡（Alternatives Considered）

| 维度 | 备选 | 否决/不选理由 |
|---|---|---|
| 接入方式 | **复用 TZ CH observability**（开 `clickhouse_url` 吃 TZ schema） | TZ schema 是其内部观测、无 off/metadata/full 档、无租户级 GDPR 钩子、不含 FFLO actor 归因，被 TZ 版本绑架（D1） |
| 写入路径 | **先落 PG 再 ETL 进 CH** | PG 写放大（全量内容塞 PG 正是要避免的）、多 ETL 件 + 延迟；PRD §10.2.1 已倾向直写（D2） |
| S3 客户端 | **`aws-sdk-s3`** | 人体工学好但**不在树**→新增直接依赖**且**拉整套 s3 客户端栈传递 crate；手签 ~40 行可控、零新传递 crate（D4）。仅当手签维护成本不可接受再重评 |
| CH 客户端 | 专用 `clickhouse`/`klickhouse` crate | **不在树**→新传递 crate；TZ 即证 reqwest HTTP `INSERT JSONEachRow` 足够简单（D3） |
| CH 客户端 | 链接 TZ 的 `ProductionClickHouseClient` | **破边界红线**（TZ crate 只有 kernel 可碰）；镜像其范式自建即可，零额外成本 |
| GDPR 删除 | 一律 `ALTER TABLE DELETE` mutation | 重 IO、异步、队列阻塞；lightweight DELETE 同步即时掩码足够（大内容在 S3 真删），mutation 仅留硬擦除补充路径（D6） |
| 旁路语义 | `record() -> Result` 阻断热路径 | 留存是数据生命周期非合规闸；阻断热路径违背「off 热路径」与最终一致（D2，镜像 metering 非 audit） |
| 留存成本 | CH 表内实时 resolve cost | 增 resolver 耦合；权威成本已在 PG 账本（P2b.1），CH `cost_usd` 列 P3b.1 先存 NULL，留后续 backfill/JOIN（降耦合、守 NULL≠0） |
| 测试 | testcontainers 默认即跑 | 加 Docker-at-test 前提 + dev-dep，与既有 env-gated `#[ignore]` 惯例不一致；沿用 D7 双 gate（同 ADR 0001 D6） |

---

## 4. 后果（Consequences）

**正面**
- 依赖边际成本近零：CH 走在树 `reqwest`、S3 走在树 `aws-sigv4`，**零新增传递 crate**；cargo-deny 在树即已过；二进制/审计面零膨胀。
- 边界守住：`fflocore-retention` 为零-TZ crate，不链接 TZ clickhouse/otel crate；CH/S3 全自建中立客户端。
- 承重接缝零返工：trace_id（P3a.2）/IrUsage（P2b.1）/TenantContext（P2a）/IrResponse 直接接入；写入旁路完全镜像已验证的 metering spawn。
- 体量分流：全量内容入 CH+S3，PG 账本/审计保持小而快；兑现 ADR 0001 D4 触发条件①。
- GDPR 可级联：CH scoped delete + S3 前缀删 + 落审计，按粒度无残留。

**成本/负面（须纳入开发清单）**
- 本地多两项运维前提：`docker-compose` 加 ClickHouse + MinIO（类比 PG/Redis，一次性配置）。
- 手签 S3 须守「签的字节/URL 与发送完全一致」「path-style」「不手设 Host/content-sha256」——错则 `SignatureDoesNotMatch`；以 golden + env-gated MinIO 往返锁死。
- 缓冲崩溃丢未 flush 批（D2 文档化边界）；流式中途断连不落记录（对称 metering D4）。
- **流式全量 body 入 S3 成本高**：流尾 `MeteredStream` tap 当前只累计 usage、不累计输出文本/思维链；full 档要捕获流式响应体须额外跨块累计 delta（非流式无此成本）。→ **P3b.2 先支持非流式 full 档 + 流式 metadata 档；流式 full 档（累计 delta 入 S3）作 P3b.2 内显式子任务或顺延，文档标注**。
- 思维链敏感性：reasoning 可能加密（OpenAI o-series `encrypted`）/ 签名（Anthropic `signature`）；full 档存原始 thinking 入 S3 有数据敏感含义——按 `origin_provider` 决定留存策略，加密块原样存（不解密）。
- trace_id 可能为 0：未配 `FFLOCORE_OTLP_ENDPOINT` 时 otel layer 未装，span 无 otel `trace_id`（零值）→ 必须回退 `x-request-id`，写库前校验非零。
- CH 写入无自动重试（TZ 亦无）；`async_insert=1, wait_for_async_insert=1` 给服务端落盘确认，但传输错误吞掉仅 warn——监控靠 metrics（可选留存 counter，经 `metrics::counter!` facade，**不**依赖 observability crate）。
- 许可：aws-sigv4 / aws-* / reqwest 均宽松（Apache-2.0/MIT），在树即已过；落地仍跑 `cargo deny check licenses` 复核**新增直接依赖**边。

---

## 5. 落地清单（P3b.1/2/3 开工即按此 → 见 [`plans/2026-06-06-p3b-content-retention`](../superpowers/plans/2026-06-06-p3b-content-retention.md)）

1. **P3b.1 · CH 写入脊柱**：新建 `crates/fflocore-retention`（kernel-free，workspace member）；CH HTTP 客户端（reqwest，镜像 TZ 安全范式）+ `inference_records` DDL（迁移随客户端 ensure_table）+ `RetentionSink`（fire-and-forget）+ `DbRetentionSink`（CH 写）+ `InferenceRecord` 中立结构 + 有界缓冲异步批量 flush；config seed + AppState 装配 + ingress 非流式旁路 spawn（metadata 档）。dev 栈加 ClickHouse；env-gated 触库测试 + 基数/序列化 golden。
2. **P3b.2 · S3 大对象 + full 档**：S3 签名 helper（reqwest+aws-sigv4）+ PUT/GET/DELETE/list-prefix；full 档把 req/resp/thinking 入 S3 + CH 存引用 key；per-tenant `retention_tier` 策略（config/库）；非流式 full 档先行，流式 full 档（累计 delta）显式子任务/顺延。dev 栈加 MinIO；env-gated S3 往返 + 签名 golden。
3. **P3b.3 · GDPR 级联删除**：admin 路径按 tenant/trace_id 删 CH（lightweight DELETE scoped）+ S3（对象/前缀）；删除动作落 P2b.5 审计；硬擦除补充路径（mutations_sync=2）；幂等 + 无残留验收。
4. **全程**：`cargo fmt -p fflocore-retention` scoped、`clippy --all-targets -D warnings`、`cargo deny check licenses` 复核新增直接依赖；commit per-task；CI 离线绿（触库测试默认不跑）。

---

## 相关文档

| 文档 | 关系 |
|---|---|
| [`p3b-plan.md`](../p3b-plan.md) | 本 ADR 落实其 §2 三项决策；本 ADR 批准后该 plan 转 Accepted |
| [`p3-plan.md`](../p3-plan.md) | P3 子线全景；本 ADR 是 ①b 子线数据栈依据 |
| [`adr/0001`](0001-data-stack-postgres-sqlx-redis.md) | 数据栈范式来源 + D4「CH 缓到 P3」被本 ADR 兑现/取代 |
| [`adr/0002`](0002-observability-stack-prometheus-otlp.md) | trace_id（W3C）接缝来源；「已在树即低成本」方法论同源 |
| [`architecture.md`](../architecture.md) | §L6 留存职责（146-149）、§5.4 推理记录 CH（231-233）、§6 技术栈（CH/S3 258-259） |
| [`PRD.md`](../PRD.md) | F6.2/6.3/6.4（分级留存/生命周期/GDPR）、§10.2.1（CH 写入路径开放问题，本 ADR D2 闭合） |
| [`superpowers/plans/2026-06-06-p3b-content-retention.md`](../superpowers/plans/2026-06-06-p3b-content-retention.md) | 本 ADR 的逐 task TDD 实现计划 |

---

*ADR 0003｜v1.0｜2026-06-06｜FFLO·百工 FFLOCore · 内容留存数据栈（ClickHouse 热 + S3/R2 冷 · 分级留存）*
