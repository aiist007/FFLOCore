# 技术实现文档（tech-doc）— FFLO·百工 FFLOCore（Rust 路径）

> 版本：v1.0｜2026-06-02
> 文档定位：**Rust 工程实现层**。架构分层职责见 [`architecture.md`](architecture.md)，组件级时序 / schema / IR 字段映射见 [`system-design.md`](system-design.md)，产品需求见 [`PRD.md`](PRD.md)。
> 本文聚焦：**crate 结构、依赖策略（含 TensorZero 依赖裁剪）、国内网络 / 构建前提、关键 Rust 模式、sidecar 集成、构建 / 发布 / 部署、测试、可观测**。
> 事实依据：[`p0-spike-plan.md`](p0-spike-plan.md) 的 P0 真机实测（本机 rustc/cargo **1.94.1**，2026-06-02）与 `spike-p0-embed/` 探针、`third_party/tensorzero/crates/` workspace 源码核验。

---

## 0. 工程定调（与上游文档一致，不重述）

- L0–L3 / L5–L6 **自建** axum 网关；L4 **嵌入** TensorZero（Apache-2.0，可闭源分发）。分层职责见 architecture.md §2。
- L4 嵌入方式已 P0 拍板 **spike A（crate 进程内嵌入）**，退路 spike B（Docker sidecar + HTTP）。
- **强制工程缓解三条**（本文逐条落地）：① 必配 crates.io 镜像 + `git-fetch-with-cli`；② git 依赖 pin 死 rev；③ 裁 `evaluations`/`optimizers` 依赖线。
- 专有 IP（语义路由算法 / 可逆 PII 金库）走独立 sidecar，AGPL 参考边界与专有逻辑物理隔离。

---

## 1. 代码仓结构（Cargo workspace）

### 1.1 workspace 总览

`FFLOCore/` 自建网关采用单一 Cargo workspace 多 crate 划分。**按"层 = crate"原则**切分，热路径（数据面）crate 与控制面 crate 分离，便于独立编译、测试、裁依赖。TensorZero 以 **git+rev 依赖**接入（安全 R11/F5：Cargo.lock 锁 commit SHA、cargo 构建期强制校验；早期为 `third_party/` vendor 浅克隆 + path 依赖，已废除），**不纳入** FFLO workspace（避免被其 ~38-crate workspace 吸收，spike 探针已用 `[workspace]` 空表证实隔离做法）。

```
FFLOCore/
├── Cargo.toml                  # workspace root（members + workspace.dependencies 统一 pin）
├── .cargo/config.toml          # crates.io 镜像 + git-fetch-with-cli（见 §3，生产沿用探针配置）
├── rust-toolchain.toml         # 锁 1.94 / edition 2024（TensorZero 强制，见 §3.4）
├── deny.toml                   # cargo-deny：许可白名单 + 供应链闸（见 §6.4）
├── crates/
│   ├── fflocore-gateway/       # ◆ 二进制 crate：组装 axum app、main、配置加载、信号处理
│   ├── fflocore-ingress/       # L0：四协议路由、VirtualKey 鉴权、TLS、边缘限流、SSE 连接管理
│   ├── fflocore-ir/            # L1：中立 IR（serde typed enum）+ 四协议↔IR↔OpenAI 兼容转换器
│   ├── fflocore-guardrails/    # L2：guardrail 链编排 + Presidio sidecar 客户端（PII pre/post）
│   ├── fflocore-routing/       # L3：声明式条件路由引擎 + SR sidecar 客户端（语义/降本路由）
│   ├── fflocore-kernel/        # L4：TensorZero 嵌入封装（EmbeddedGateway 生命周期 + 凭证注入适配）
│   ├── fflocore-billing/       # L5：四维成本归因账本、分层预算、RPM/TPM 限流、价目录
│   ├── fflocore-tenancy/       # L5：Org→Team→Project→VKey 模型、行级隔离、RBAC(casbin-rs)、KMS
│   ├── fflocore-audit/         # L6：actor 审计、分级留存、GDPR 删除、ClickHouse/S3 写入
│   ├── fflocore-observability/ # L6：OTLP/Prometheus 接入、span 助手、/metrics
│   ├── fflocore-config/        # 配置即代码：TOML/env 反序列化、校验、热加载（见 §4.5）
│   └── fflocore-types/         # 跨 crate 共享 newtype（OrgId/TraceId/ModelName…）、错误基座
└── third_party/                # （历史）早期 TZ vendor 浅克隆位置；R11 后构建不再消费，残留克隆仅作参考阅读
```

### 1.2 crate 依赖方向（自上而下，禁止反向 / 环）

```
fflocore-gateway(bin)
   ├─→ fflocore-ingress ─→ fflocore-ir ─→ fflocore-routing ─→ fflocore-kernel ─→ (tensorzero-core 嵌入)
   │                          │               │                    │
   │                          └─→ fflocore-guardrails (sidecar 客户端)
   ├─→ fflocore-billing  ─┐
   ├─→ fflocore-tenancy  ─┼─→ fflocore-types（共享类型 / 错误，叶子 crate，不依赖任何 fflocore-*）
   ├─→ fflocore-audit    ─┤
   ├─→ fflocore-observability ─┘
   └─→ fflocore-config
```

- **数据面热路径**：`ingress → ir → routing → kernel`，全程 `async`、无状态、只读控制面缓存视图（Redis）。
- **控制面**：`billing / tenancy / audit` 有状态，挂 Postgres/ClickHouse；热路径只读其 Redis 投影，**写路径异步**（见 §4.6）。
- `fflocore-types` 为叶子 crate（共享 newtype + `thiserror` 错误基座），杜绝循环依赖；所有 crate 可依赖它，它不依赖任何 `fflocore-*`。

### 1.3 与 TensorZero 嵌入 crate 的关系

`fflocore-kernel` 是**唯一**直接依赖 TensorZero 的 crate（隔离爆炸半径：升级 / 替换 / 退 spike B 只动这一个 crate）。它对上暴露 FFLO 自有的稳定接口（`trait ReliabilityKernel`），对下封装 TensorZero 不稳定的 `Client`/`ClientInferenceParams`。其余 crate **不直接** `use tensorzero*`——这样当 TensorZero 出现 break（无 semver，见 §2.1）时，影响面被锁在 `fflocore-kernel`。

```rust
// crates/fflocore-kernel/src/lib.rs —— 把 TensorZero 不稳定 API 收敛到一个 trait 后
// 端，其余层只依赖这个 FFLO 自有契约，与 TensorZero 升级解耦。
#[async_trait::async_trait]
pub trait ReliabilityKernel: Send + Sync {
    /// 喂 OpenAI 兼容 Input + 动态凭证 + routing 配置，拿回归一化响应 / 流。
    async fn infer(&self, req: KernelRequest) -> Result<KernelOutput, KernelError>;
}

pub struct TensorZeroKernel { client: tensorzero_core::client::Client }
// impl ReliabilityKernel for TensorZeroKernel { ... }  // 见 §2.3 集成骨架
```

---

## 2. TensorZero 依赖策略（本文重点）

### 2.1 为何 git 依赖而非 crates.io，pin rev 写法

P0 已核验：`crates.io/crates/tensorzero` 是 **0.0.0 占位 squat**（非官方发布）；TensorZero 不在 crates.io 发布、`tensorzero-core` **无 semver / 稳定性承诺**。因此：

- **必须 git 依赖并 pin 死 rev**（不能用 `version`，不能用 `branch`/`tag`——tag 可被移动，branch 会漂移）。
- 升级走灰度：换 rev → 跑全量集成 + 一致性测试（§7）→ 灰度上线。预期升级**有 break**，按"功能可用、API 契约不稳定"对待。
- `Cargo.lock` **提交进版本库**（二进制 crate 仓库惯例），锁死整张传递依赖图，保证 CI / 交付可复现。

```toml
# 生产写法（pin 到精确 40 位 commit；占位示例，落地时替换为实际 vendor 的 rev）
# 方案 A（推荐，见 §2.2）：直接依赖 tensorzero-core，砍掉 client 连带的 eval/optimizer 线
tensorzero-core = { git = "https://github.com/tensorzero/tensorzero", package = "tensorzero-core", rev = "<40-hex-commit>" }

# 方案 B（保守，要 client 的便捷封装 + dummy provider 测试链路）：依赖 tensorzero 客户端 crate
# tensorzero = { git = "https://github.com/tensorzero/tensorzero", package = "tensorzero", rev = "<40-hex-commit>" }
```

> ~~生产建议保留 `third_party/` vendor + path 依赖（构建可离线、审计可锁定），git+rev 仅作为同步上游的拉取来源~~——**安全 R11/F5（2026-06-10）已切 git+rev 依赖**：path 形态的"审计可锁定"靠四处注释手工同步、本地内容零校验，实际锁不住；git+rev 由 Cargo.lock 锁 SHA、cargo 构建期强制校验，且 TZ 自带 `durable`/`mime` git 依赖使冷构建本就要连 GitHub，离线论据不成立（热路径有 `~/.cargo/git` 缓存，仍可离线重建）。关键不变：**锁死一个 commit**。（注：冻结探针 `spike-p0-embed/` 仍是 path 依赖——它被 workspace exclude、自带 lockfile，复跑才需要本地 `third_party/` 克隆。）

### 2.2 ~475 crate 依赖图的裁剪方案（核心）

**P0 实测代价**（本机 1.94.1）：`tensorzero` 客户端 crate 连带拉入整个 workspace + 传递依赖 **~475 crate**（475 下载 / 459 check 通过），`cargo check` **3m22s**、full build+run 墙钟 **4m36s**、**debug 二进制 147M**。这是 spike A 的最大代价（供应链 / 审计 / 编译面）。

**裁剪要点（源码核验后的精确结论）**：

#### (a) `tensorzero`（client）crate 硬连 `evaluations` + `tensorzero-optimizers`，且非 feature-gated

核验 `crates/tensorzero-client/Cargo.toml` + `src/lib.rs`：
- 它在 `[dependencies]` 硬依赖 `evaluations`（path）与 `tensorzero-optimizers`（path）；
- `src/lib.rs` 顶部**无条件** `use evaluations::...` / `use tensorzero_optimizers::endpoints::...`（行 5–9、25–27）并 re-export（行 127–130）。

⟹ **只要依赖 `tensorzero` 客户端 crate，就必然编译进 evaluations + optimizers**，无法用 feature 关掉。

#### (b) 但 deno_core/v8 这条最重的线，client crate 默认已经砍掉了

核验依赖传递：
- `evaluations` 的 `default = ["ts-executor-pool"]`，而 `ts-executor-pool` 才是拉入 `deno_core 0.398` + `v8 = "147.0.0"` + `aws-sdk-s3` 的源头；
- **关键**：`tensorzero` client 依赖 `evaluations` 时写了 `default-features = false`，`tensorzero-optimizers` 依赖 `evaluations` 也是 `default-features = false`。

⟹ **走 client crate 默认 feature（不开 `default`、不开 `optimization_tests`）时，deno_core/v8 这条线本就不会进 FFLO 二进制**。147M 的体量主要来自 `tensorzero-core` 自身的重依赖（全套 AWS SDK / `sqlx` / `tonic` / `otel` / `jsonschema` / `clarabel` 凸优化求解器 / `moka` / `redis`），**不是** deno/v8。

#### (c) 推荐方案：`fflocore-kernel` 直接依赖 `tensorzero-core`，绕开 client 的 eval/optimizer 连带

核验 `crates/tensorzero-core/src/lib.rs`：嵌入所需的 **`Client` / `ClientBuilder` / `ClientBuilderMode::EmbeddedGateway` / `ClientInferenceParams` / `InferenceOutput` / `Input` 全部定义在 `tensorzero_core::client`**（client crate 只是 `pub use tensorzero_core::client::{...}` 再导出，见其 lib.rs 行 35–50）。

⟹ FFLO **只需 inference + routing + fallback + 动态凭证**，可让 `fflocore-kernel` **直接依赖 `tensorzero-core`**，从依赖图里彻底剔除 `evaluations` / `tensorzero-optimizers`（及其 `indicatif` / GEPA optimizer / dataset / 评测端点等无关代码），把编译面 / 审计面 / 二进制压下来。导入路径只需从 `tensorzero::X` 改为 `tensorzero_core::client::X`：

```rust
// 方案 A：直接吃 core，绕开 client crate 的 evaluations/optimizers
use tensorzero_core::client::{
    ClientBuilder, ClientBuilderMode, ClientInferenceParams, Input,
};
use tensorzero_core::endpoints::inference::InferenceOutput;
```

| 维度 | 方案 B：依赖 `tensorzero`(client) | 方案 A：依赖 `tensorzero-core`（推荐） |
|---|---|---|
| 入手成本 | 最低（探针即此法，import 路径短） | 略高（import 改走 `tensorzero_core::client::`） |
| 连带 eval/optimizer | **是**（硬编码，无法 feature 关） | **否**（彻底剔除） |
| deno_core/v8 | 默认 feature 下**已不进**（见 (b)） | 同样不进 |
| `dummy` provider 测试链路 | 直接（`features=["e2e_tests"]`，见 (d)） | 需绕路（见 (d) 警告） |
| 二进制 / 编译面 | 基线（~475 crate / 147M debug） | 更小（剔除 eval/optimizer 子图） |
| 适用 | 还想用 client 的 dataset/optimization 便捷方法 | 只要 inference/routing/fallback（FFLO 正是此场景） |

**落地建议**：`fflocore-kernel` 走**方案 A**（直接 `tensorzero-core`）压依赖面；集成测试若要 `dummy` provider 免网，单独引一个 `[dev-dependencies] tensorzero = { ..., features=["e2e_tests"] }` 走方案 B 的链路（见 (d)）。

#### (d) `e2e_tests` 的 dummy provider：feature 链路有"环"，测试要走 client crate

核验：`tensorzero-core` 的 `e2e_tests` feature **forward 到 `tensorzero/e2e_tests`**（即 client crate，其 Cargo.toml 行 13）。这是上游为自测设计的循环转发——意味着**解锁 `dummy` provider 的最干净入口是 client crate 的 `e2e_tests` feature**（探针正是 `tensorzero = { ..., features = ["e2e_tests"] }`，跑通了 STEP 1/2）。

⟹ 取舍：**生产依赖**走方案 A（core，免 eval/optimizer）；**测试依赖**（`[dev-dependencies]`）走 client + `e2e_tests` 以复用 dummy provider 做免网 fallback 测试（§7.2）。二者在同一 workspace 下用 dev-dependency 隔离，互不污染发布产物。

#### (e) observability 运行期可关，但仍编译进二进制

ClickHouse / Postgres / Valkey 在 `EmbeddedGateway` 可全 `None`（探针已证），关闭的是**运行期行为**；对应的 `sqlx` / `redis` / clickhouse 客户端代码**仍编译进二进制**。要真正从编译面剔除，须从上游 feature/依赖入手——目前 `tensorzero-core` 未提供细粒度 feature 关闭这些后端，**这是上游缺口，记为长期裁剪 backlog**（必要时向上游提 PR 或维护 patch）。

#### (f) 裁剪验证手法

```fish
# 看裁剪前后传递 crate 数（A vs B 决策数据点）
cargo tree -e no-dev | rg -c '^'              # 唯一依赖计数近似
cargo tree -e no-dev -i deno_core             # 确认 deno_core 是否进图（方案 A/默认应为空）
cargo tree -e no-dev -i evaluations           # 方案 A 应为空；方案 B 会显示路径
cargo bloat --release --crates                # release 二进制按 crate 体积归因（定位裁剪 ROI）
```

> **P1.1b 实测结果存档**见 [`dependency-baseline.md`](dependency-baseline.md)：方案 A 落地后生产图 453 crate（对照 P0 编译 459）、debug 二进制 147M→129M；eval/optimizer 实测降为 dev-only、deno_core 两侧均缺席——验证 (a)–(d) 预测，并修正「裁掉 eval/optimizer 即显著缩图」的预期（真实收益在二进制体积与审计面，§2.2(e) 的 observability 后端仍是体积大头与长期裁剪 backlog）。

### 2.3 EmbeddedGateway 集成代码骨架（基于探针真实 API）

照 `spike-p0-embed/src/main.rs`（逐字取自官方 `inference_demo` example）与源码核验（`tensorzero-core/src/client/mod.rs`：`ClientBuilderMode::EmbeddedGateway` 行 506、`inference` 行 1247、`ClientInferenceParams.credentials` 见 `client_inference_params.rs`）落地为 `fflocore-kernel`：

```rust
// crates/fflocore-kernel/src/tensorzero_kernel.rs
use std::collections::HashMap;
use tensorzero_core::client::{
    Client, ClientBuilder, ClientBuilderMode, ClientInferenceParams, ClientSecretString, Input,
};
use tensorzero_core::endpoints::inference::InferenceOutput;

pub struct TensorZeroKernel {
    client: Client,
}

impl TensorZeroKernel {
    /// 进程内启动嵌入网关：不绑 HTTP 端口；observability/DB 是否启用由配置驱动。
    /// P0 实测：clickhouse/postgres/valkey 全 None 即可零 infra 跑通（STEP 1 PASS）。
    pub async fn new(cfg: &KernelConfig) -> Result<Self, KernelError> {
        let client = ClientBuilder::new(ClientBuilderMode::EmbeddedGateway {
            config_file: Some(cfg.tensorzero_toml_path.clone()),
            // 运行期可关：FFLO 自己在 L6 落审计，TensorZero observability 默认关。
            clickhouse_url: cfg.clickhouse_url.clone(),     // None => 关推理 observability
            postgres_config: None,                          // 仅 GEPA/durable 需要，FFLO 不用
            valkey_url: None,
            timeout: cfg.embedded_timeout,                  // Option<Duration>，多级超时见 architecture L4
            verify_credentials: false,                      // 启动期不校验上游 key（凭证按请求注入）
            allow_batch_writes: false,
        })
        .build()
        .await
        .map_err(KernelError::Build)?;
        Ok(Self { client })
    }
}

#[async_trait::async_trait]
impl ReliabilityKernel for TensorZeroKernel {
    async fn infer(&self, req: KernelRequest) -> Result<KernelOutput, KernelError> {
        // L1 已把四协议入口归一化为 OpenAI 兼容；这里把 IR 降级出栈为 TensorZero 的 `Input`。
        // 探针证实 serde_json 构造 Input 可直喂（InputMessageContent 是 #[serde(tag="type")]）。
        let input: Input = serde_json::from_value(req.openai_compatible_input)
            .map_err(KernelError::InputDecode)?;

        // ◆ 按请求动态凭证注入 = ClientInferenceParams.credentials（与多租户最契合的一点）。
        // L5/tenancy 解析 VirtualKey → 从 KMS 取该租户上游 key → 填这张 map；
        // 各 provider 以 CredentialLocation::Dynamic(key) 在请求时解析（源码 providers/anthropic.rs:217 等）。
        let mut credentials: HashMap<String, ClientSecretString> = HashMap::new();
        for (slot, secret) in req.dynamic_credentials {
            credentials.insert(slot, ClientSecretString::from(secret));
        }

        let out = self
            .client
            .inference(ClientInferenceParams {
                // L3 已选定主模型 + fallback 梯度，落在 tensorzero.toml 的 model/function；
                // 这里指定 function_name 或 model_name 触达对应 routing 梯度。
                function_name: Some(req.function_name),
                input,
                credentials,
                // tags 透传成本归因维度（账号/应用），供 L5 聚合；stream 由入口请求决定。
                tags: req.tags,
                stream: Some(req.stream),
                ..Default::default()
            })
            .await
            .map_err(KernelError::Inference)?; // fallback/retry/退避全在 TensorZero 内部完成

        match out {
            InferenceOutput::NonStreaming(data) => Ok(KernelOutput::NonStreaming(data)),
            InferenceOutput::Streaming(stream) => Ok(KernelOutput::Streaming(stream)), // 见 §4.3 SSE 透传
        }
    }
}
```

> `tensorzero.toml`（探针 §）以 `[models.<name>.routing = [...]]` 表达 fallback 梯度、`[functions.<fn>.variants.<v>]` 绑模型。FFLO 的做法：L3 路由策略（控制面 `RoutePolicy`）→ 生成 / 选择对应的 TensorZero model/function 配置，再喂 `function_name`。**L3 选「主模型 + 候选梯度」，L4 在梯度内按可靠性迭代**（二者正交，见 architecture.md §L3）。

---

## 3. 国内网络 / 构建前提（本文重点）

### 3.1 问题根因（P0 实测）

直连 crates.io 在本网络环境**建连 ~11.8s/次**；~475 个 crate 的依赖图逐个建连会卡死（P0 前两次 build 即死在此）。这是 **Go 路径不存在的一项硬运维前提**——Rust 依赖图远大、且 crates.io 在国内不稳。

### 3.2 crates.io 镜像配置（探针实测，生产沿用）

`spike-p0-embed/.cargo/config.toml` 实测有效，**生产 `FFLOCore/.cargo/config.toml` 原样沿用**：

```toml
# 直连 crates.io ~12s/连接 → rsproxy.cn 稀疏镜像实测建连 0.2s。
[source.crates-io]
replace-with = "rsproxy-sparse"

[source.rsproxy-sparse]
registry = "sparse+https://rsproxy.cn/index/"   # 稀疏协议(sparse+)，按需拉 index，比 git index 快

[registries.rsproxy]
index = "https://rsproxy.cn/crates.io-index"

[net]
git-fetch-with-cli = true   # 用系统 git 拉 git 依赖（durable / hyperium-mime fork），慢/不稳网络更稳
```

- **实测对照**：配镜像后 ~475 crate **秒级拉取**；`cargo check` 全程 **3m22s**（墙钟 203s，多核并行良好，user 455s）零编译错误。
- 备选镜像：USTC（`mirrors.ustc.edu.cn`）、字节 rsproxy 同源；可按企业内网可达性二选一。
- `git-fetch-with-cli = true` 关键：TensorZero 的 `Cargo.toml` 含两条 **git 依赖**（`durable` = `github.com/tensorzero/durable` pin rev、`mime` = `hyperium/mime` fork pin rev），内置 libgit2 在慢网下易超时，改用系统 `git` 更稳。

### 3.3 git 依赖镜像 / 缓存（CI 落地）

- **git 依赖镜像**：TensorZero 自身的 `durable` / `mime` git 依赖，若 GitHub 在 CI 网络不稳，可在 `.cargo/config.toml` 用 `[source."git+https://github.com/..."]` 的 `replace-with` 指向企业内网 GitLab 镜像（提前 mirror 这两个仓）。
- **离线 / 可复现**：~~保留 `third_party/tensorzero` vendor 浅克隆 + path 依赖~~（R11 已切 git+rev，见 §2.1）——TZ 与 `durable`/`mime` 一样走 cargo git 缓存（`~/.cargo/git`），首拉之后**不经网络**即可重建；配合提交 `Cargo.lock`，crates.io 镜像只在首次 / 新增 crate 时拉。
- **vendor 整图（最强离线）**：`cargo vendor third_party/registry` 把**所有** crates.io 依赖落地到仓内，`.cargo/config.toml` 加 `[source.crates-io] replace-with = "vendored-sources"`。代价是仓体积大；适合需完全离线 / 强审计的私有化交付环境。

### 3.4 toolchain 固定

TensorZero **强制 Rust 1.94 / edition 2024**（workspace `rust-version = "1.94.0"`、`edition = "2024"`；本机 1.94.1 已满足）。FFLO workspace 须 `rust-toolchain.toml` 固定，CI / 开发 / 交付三方一致：

```toml
# FFLOCore/rust-toolchain.toml
[toolchain]
channel = "1.94.1"
components = ["rustfmt", "clippy"]
```

> ⚠️ **第二个镜像前提：rustup 工具链也要走 rsproxy 镜像（P1.0 实测踩坑，务必先配）。** `channel = "1.94.1"`（钉版本号）会让 rustup 去**安装该版本号工具链**——而开发机默认常只装了 `stable`（并无版本号命名的 `1.94.1-…` toolchain），于是触发从国际服 `static.rust-lang.org` **龟速下载**；且 **§3.2 的 rsproxy `crates` 镜像并不覆盖 rustup 工具链**。P0/P1.0 实测对照：`static.rust-lang.org` 10s 超时（845KB 仅下 296KB），而 rsproxy 的 rustup 清单 2.4s、stable 清单 0.58s。修法是给 rustup 也配 rsproxy 镜像，**装一次即可**（定版不会再更新/重下，pin 永久满足）：
>
> ```bash
> export RUSTUP_DIST_SERVER="https://rsproxy.cn"
> export RUSTUP_UPDATE_ROOT="https://rsproxy.cn/rustup"
> rustup toolchain install 1.94.1 --profile minimal -c rustfmt -c clippy
> ```
>
> ⟹ **国内 Rust 路径是「两件套镜像」**：§3.2 的 `crates` 镜像（`.cargo/config.toml`）+ 本节的 `rustup` 镜像（env）。建议把这两个 env 写进开发机 shell profile 与交付文档。

### 3.5 CI 中的处理（要点）

- runner 注入 `.cargo/config.toml` 镜像（或设 `CARGO_REGISTRIES_*` / `CARGO_NET_GIT_FETCH_WITH_CLI=true` 环境变量）；**自建国内 runner 还须设 `RUSTUP_DIST_SERVER` / `RUSTUP_UPDATE_ROOT` 指向 rsproxy**（见 §3.4 第二件套；GitHub 官方 runner 直连快、无需）。自建 runner 置于国内机房。
- **强缓存**：缓存 `~/.cargo/registry`、`~/.cargo/git`、`target/`（按 `Cargo.lock` hash 做 key）——~475 crate 首次编译 3m22s，缓存命中后增量秒级。
- 用 `sccache`（编译缓存）进一步压多 job 重复编译。
- 编译/测试用 `cargo nextest`（并行更快，TensorZero 自身 CI 即用 nextest）。

---

## 4. 关键 Rust 模式

### 4.1 axum + tower middleware（鉴权 / 限流 / trace）

L0 入口刻意与 TensorZero **同栈**（`axum 0.8` + `tower` + `tokio`，见 workspace deps），降低 L0↔L4 阻抗。中间件以 `tower::Layer` 栈组织，顺序即语义：

```rust
// crates/fflocore-gateway/src/app.rs
use axum::{Router, routing::post};
use tower::ServiceBuilder;
use tower_http::trace::TraceLayer;

pub fn build_app(state: AppState) -> Router {
    Router::new()
        // 四协议入口（注意路由用下划线，避免与上游 API 风格冲突）
        .route("/v1/chat/completions", post(handlers::chat_completions))
        .route("/v1/responses", post(handlers::responses))
        .route("/v1/messages", post(handlers::anthropic_messages))       // Anthropic 入口（TensorZero 缺）
        .route("/v1beta/models/{model}:generateContent", post(handlers::gemini_generate)) // Gemini 入口（缺）
        .layer(
            ServiceBuilder::new()
                .layer(TraceLayer::new_for_http())          // 最外：trace_id 注入 + 贯穿 span
                .layer(axum::middleware::from_fn_with_state(state.clone(), mw::auth_virtualkey)) // 鉴权
                .layer(axum::middleware::from_fn_with_state(state.clone(), mw::edge_rate_limit))  // 边缘限流
                .layer(TimeoutLayer::new(Duration::from_secs(state.cfg.request_timeout_secs)))    // 整体超时
                .layer(RequestBodyLimitLayer::new(state.cfg.max_body_bytes)),
        )
        .with_state(state)
}
```

- **鉴权中间件**：解析 `Authorization` / `x-api-key` / `x-goog-api-key`（三协议各异）→ 校验 VirtualKey hash → 把租户上下文（`OrgId/TeamId/ProjectId/VKeyId`）放进 request extensions，下游 handler / billing / audit 取用。绝不在此处接触真实 provider key。
- **边缘限流**：粗粒度防护（防滥用），精细 RPM/TPM 在 L5（`fflocore-billing`，Redis 滑窗）。
- **trace**：`TraceLayer` + 自有 `trace_id` 注入，贯穿到 L4 与 L6 审计 / OTLP span。

### 4.2 tokio 运行时

- 单一多线程 `#[tokio::main]`（`tokio = { features = ["full"] }`，与 TensorZero 同 runtime，避免双 runtime 冲突）。
- 热路径全 `async`；**CPU 密集 / 阻塞**操作（如本地加密金库大块 AES、同步 KMS SDK）用 `tokio::task::spawn_blocking` 隔离，不堵 reactor。
- 优雅停机：监听 `SIGTERM`，停止收新连接、`drain` 在途流式请求、`flush` 异步落账 / 审计队列（见 §4.6）后退出。

### 4.3 SSE 流式透传

L4（TensorZero）返回 `InferenceOutput::Streaming(InferenceStream)`；L0 把它转成 axum SSE 响应回吐给客户端。**reasoning / thinking chunk 按 provider 回传策略**在 L1 IR 层处理（见 architecture.md §L1，复现 #27946 类回归见 §7.3），L0 仅负责流的透传与背压：

```rust
// crates/fflocore-ingress/src/sse.rs
use axum::response::sse::{Event, Sse};
use futures::StreamExt;

pub fn stream_to_sse(stream: KernelStream) -> Sse<impl futures::Stream<Item = Result<Event, Infallible>>> {
    let body = stream.map(|chunk| match chunk {
        Ok(c) => Ok(Event::default().data(serialize_chunk_for_wire(c))), // 按入口协议格式化（Chat/Responses/Anthropic/Gemini）
        Err(e) => Ok(Event::default().event("error").data(error_to_wire(e))),
    });
    // keep-alive 防中间代理掐断；流中途切换（流式 fallback）由 TensorZero 内部完成，已发 token 保留。
    Sse::new(body).keep_alive(axum::response::sse::KeepAlive::new().interval(Duration::from_secs(15)))
}
```

### 4.4 错误处理

- 每 crate 用 `thiserror` 定义本层错误枚举；跨层用 `From` 转换；`fflocore-types` 放共享错误基座。
- 入口层把内层错误映射为**按协议而异**的 HTTP 响应（OpenAI 风格 `{error:{...}}` vs Anthropic 风格 vs Gemini 风格），并带正确状态码：`402`（超硬预算）、`429`（RPM/TPM 限流 / 上游限流）、`5xx`（上游不可用且 fallback 耗尽）。
- TensorZero 的 `TensorZeroError`（client mod）在 `fflocore-kernel` 收敛为 `KernelError`，不外泄上游内部错误类型（与 §1.3 解耦原则一致）。
- 遵循上游 clippy 红线习惯（workspace lints `unwrap_used=deny` / `panic=deny` / `expect_used=deny`）：热路径**禁 unwrap/panic**，用 `?` + 早返回（`let ... else { return Err(...) }`）。

### 4.5 配置即代码

- 配置用 `serde` + TOML 反序列化（与 TensorZero 的 `tensorzero.toml` 风格一致），`fflocore-config` 统一加载 + 校验（启动期 fail-fast：缺必填项 / 非法值直接拒绝启动）。
- 分层：FFLO 网关自身配置（端口 / 超时 / 数据栈连接 / sidecar 地址 / 限流默认值）+ TensorZero 子配置（`tensorzero.toml`：models/providers/functions/routing 梯度）。
- 敏感值（DB 口令 / KMS 凭据）**不入配置文件**，走 env / KMS 引用（见 §6.5）；配置里只放 KMS 中的 key id。
- 热加载：路由策略 / 预算阈值 / guardrail 策略等控制面对象存 Postgres，运行时改库 + 失效 Redis 缓存即生效，不重启进程。

### 4.6 async 写路径（异步落账 / 审计，仅扣费预检同步）

**数据面 / 控制面分离的工程落地**（architecture.md §1.2）：

- **同步（在热路径阻塞）**：仅**扣费预检** —— 请求前读 Redis 预算 / 限流窗口，超硬阈值 `402`、超 RPM/TPM `429`。这是唯一必须同步的治理点（防超预算放行）。对内定调下**最终一致即可**，不做 Lua 原子硬防超卖（PRD §2.2）。
- **异步（不堵热路径）**：token 计数落账、四维成本归因、actor 审计、推理记录写 ClickHouse、大 body/thinking 写 S3 —— 全部经 `tokio::sync::mpsc` 投递到后台 writer task 批量落库。请求返回**不等**这些写完成。

```rust
// 热路径只发预检 + 投递事件，不等落库
let decision = billing.precheck(&tenant_ctx, &est_tokens).await?;   // 同步：超预算/限流即拒
if let Decision::Reject(code) = decision { return Err(code.into()); }

let out = kernel.infer(req).await?;                                 // L4 推理（fallback 内部完成）

// 异步：投递账单/审计事件到后台 batch writer（mpsc，背压有界），请求立即返回
let _ = events_tx.try_send(UsageEvent::from(&tenant_ctx, &out));    // 落账 + 归因
let _ = audit_tx.try_send(AuditEvent::inference(&tenant_ctx, &out)); // actor 审计
Ok(out)
```

- 后台 writer 批量写（ClickHouse 批量插入器）；进程退出前 drain 队列（§4.2 优雅停机）。
- 有界 channel + 丢弃 / 降级策略：审计 / 落账队列满时按策略（阻塞短时 / 落本地 WAL / 计数告警），避免反压拖垮热路径。

---

## 5. Sidecar 集成（Presidio / SR）

专有 IP（可逆 PII 金库算法、语义路由算法）与 AGPL 参考边界都经 sidecar 物理隔离（architecture.md §4）。Rust 侧统一封装为**带超时熔断 + fail-open 的客户端**。

### 5.1 统一 sidecar 客户端模式（超时 / 熔断 / fail-open）

```rust
// crates/fflocore-guardrails/src/sidecar.rs（SR sidecar 同构）
pub struct SidecarClient {
    http: reqwest::Client,        // 复用 TensorZero 同款 reqwest（连接池）
    base: url::Url,               // 本地 sidecar：http://127.0.0.1:<port> 或 unix socket
    breaker: CircuitBreaker,      // 连续失败 N 次 → 打开，半开探测恢复
    timeout: Duration,            // 热路径强约束（如 PII 50ms / SR 30ms）
}

impl SidecarClient {
    /// fail-open：sidecar 故障/超时不阻断主链路，但记审计 + 计 metric（architecture.md §L2）。
    pub async fn analyze(&self, payload: &PiiRequest) -> Outcome {
        if self.breaker.is_open() {
            metrics::counter!("sidecar_skipped_breaker_open").increment(1);
            return Outcome::FailOpen;                       // 熔断打开：直接放行（带审计）
        }
        match tokio::time::timeout(self.timeout, self.post(payload)).await {
            Ok(Ok(resp)) => { self.breaker.on_success(); Outcome::Ok(resp) }
            Ok(Err(e))   => { self.breaker.on_failure(); audit::sidecar_error(&e); Outcome::FailOpen }
            Err(_elapsed)=> { self.breaker.on_failure(); metrics::counter!("sidecar_timeout").increment(1); Outcome::FailOpen }
        }
    }
}
```

### 5.2 Presidio（PII，L2）

- **协议**：本地 HTTP（Presidio analyzer / anonymizer 默认 REST）或 gRPC；sidecar 跑 Python（Presidio 引擎）。
- **可逆金库**：encrypt → surrogate → 回程 decrypt 的**映射存 Redis**，AES 密钥入 KMS。**可逆金库是专有 IP，逻辑放 sidecar / 主网关受控侧**，把 AGPL 参考与专有逻辑边界划清。
- **fail-open**：pre 脱敏 / post 审核失败时按 §5.1 放行 + 审计（安全组件故障不阻断业务，但留痕）。

### 5.3 RouteLLM / vLLM Semantic Router（语义路由，L3）

- **协议**：本地 HTTP/gRPC；sidecar 跑 Python / vLLM（移植 RouteLLM 强弱二元 matrix-factorization、vLLM SR 的 ModernBERT 分类、FrugalGPT 级联算法）。
- 主网关经 sidecar 客户端拿"目标模型"决策；**决策失败 fail-open 回落基线模型**（PRD F8.2）。
- **上线节奏**：先 shadow（影子流量观察真实收益）→ 灰度（architecture.md §L3 / PRD §10）。
- **专有 IP**：语义路由算法在 sidecar，主网关只持决策接口。

---

## 6. 构建 / 发布 / 部署

### 6.1 debug vs release（实测）

| profile | 体积 / 耗时（P0 实测或预期） | 用途 |
|---|---|---|
| `dev`（debug） | **debug 二进制 147M**（含 debuginfo 未优化）；`cargo check` 3m22s / build+run 4m36s | 本地开发 / 探针 |
| `release` | 显著小于 debug（strip + opt）但仍偏大（反映 ~475-crate 重图，裁剪后更小，见 §2.2） | 集成 / 预发 |
| `performance`（上游已定义 `lto="fat"` + `codegen-units=1`） | 体积最小 / 运行最快 / **编译最慢** | 私有化交付正式产物 |

发布产物建议 `release` + `strip = true` + `panic = "abort"`（减体积）；对性能敏感的正式交付用上游 `performance` profile（接受长编译）。

### 6.2 编译耗时优化

- 强缓存 `~/.cargo` + `target/`（§3.5）；`sccache`。
- 开发期用**方案 A**（依赖 `tensorzero-core`，剔除 eval/optimizer 子图，§2.2）减少编译单元。
- 增量编译（dev 默认）；CI 拆 job（check / clippy / test 并行）。
- `cargo nextest` 跑测试（并行、比 `cargo test` 快）。

### 6.3 私有化交付打包

- **单容器 / compose 一套起**（PRD 场景 D1）：网关二进制 + 数据栈（§6.6）。
- 交付物：FFLO 自有品牌二进制（Apache §6 不授商标，**不得以 TensorZero 名义营销**）+ **随附 Apache-2.0 LICENSE 文本**（§4 归属义务）+ 保留改过源码的版权声明。
- **无需披露源码**（Apache §4 允许 Object form 分发）——这是转 Rust 的核心战略收益（architecture.md §8）。

### 6.4 许可合规闸（cargo-deny）

落地 `FFLOCore/deny.toml`（参考 TensorZero 的 `crates/deny.toml`），CI 强制：

```toml
# FFLOCore/deny.toml（要点）
[licenses]
version = 2
allow = ["Apache-2.0","MIT","BSD-3-Clause","BSD-2-Clause","ISC","Zlib","Unicode-3.0","MPL-2.0","BSL-1.0","CC0-1.0","MIT-0","Apache-2.0 WITH LLVM-exception","CDLA-Permissive-2.0"]
# 红线：白名单内无 GPL/AGPL/LGPL。MPL-2.0 弱 copyleft（仅改 MPL 文件本身才需公开该文件，不污染专有代码）。

[bans]
deny = [{ name = "native-tls" }, { name = "openssl" }, { name = "openssl-sys" }]  # 与上游一致，统一用 rustls/aws-lc-rs

[sources]
allow-git = ["https://github.com/hyperium/mime", "https://github.com/tensorzero/durable"]  # TensorZero 的两条 git 依赖
unknown-git = "deny"
```

> ⚠️ 律师须对**实际 vendor 的精确 pinned commit** 跑 `cargo deny check licenses` + `cargo license`（含 UI npm 扫描），确认零 GPL/AGPL、清点任何 MPL-2.0 文件、确认各 provider SDK / fixtures 自带条款（工程尽调，非法律意见）。CI 把 `cargo deny check` 设为合并闸。

### 6.5 KMS / Vault 凭证

- provider 真实 key **入 KMS / Vault，库内按 id 引用**，绝不明文落库（PRD §6 安全）。
- 运行时：`fflocore-tenancy` 解析 VirtualKey → 查租户↔上游凭证映射 → 从 KMS 取明文 → 填 `ClientInferenceParams.credentials`（§2.3），各 provider 以 `CredentialLocation::Dynamic(key)` 在请求时解析。
- 凭证只在内存短驻（`secrecy::SecretString` 包裹，离开作用域 zeroize），不写日志 / 不入审计明文。
- 密钥轮换：双 key 并存灰度（PRD §6）。

### 6.6 docker-compose 数据栈

dev / 私有化数据面一套起（PRD §7.3，与 TensorZero 原生栈对齐）：

```yaml
# deploy/docker-compose.yml（要点）
services:
  postgres:   { image: postgres:17 }        # 租户/预算/key/策略（控制面强一致）
  redis:      { image: redis:7 }            # 限流计数 / 预算窗口 / 可逆 PII 金库映射
  clickhouse: { image: clickhouse/clickhouse-server } # 推理记录 + actor 审计（append-only）
  minio:      { image: minio/minio }        # S3/R2 兼容：大 body + thinking 留存
  # KMS：生产用云 KMS / HashiCorp Vault；dev 可用 Vault dev-mode 容器
  presidio-analyzer:   { image: mcr.microsoft.com/presidio-analyzer }   # L2 PII sidecar
  presidio-anonymizer: { image: mcr.microsoft.com/presidio-anonymizer }
  # sr-sidecar:        自建镜像（RouteLLM/vLLM），L3 语义路由
  fflocore-gateway:    { build: ., depends_on: [postgres, redis, clickhouse, minio] }
```

> ⚠️ ClickHouse 写入路径（直接批量写入器 vs 先 PG 再 ETL）为开放问题（PRD §10.2），P3 前定；在此之前 ClickHouse 在 dev 栈作"预留"。

---

## 7. 测试策略

### 7.1 单测 / 集成测试

- **单测**：每 crate 内 `#[cfg(test)]`，覆盖 IR 转换、路由规则、预算判定、错误映射等纯逻辑。
- **集成测试**：`tests/` 下黑盒打 axum app（`tower::ServiceExt::oneshot` 不起真端口，或 `axum-test`），覆盖四协议入口 → IR → kernel 全链路。
- 工具：`cargo nextest`（并行）；断言可引 `googletest`（上游同款风格）。

### 7.2 fallback 用 dummy provider（e2e_tests feature，探针已示范）

P0 探针已跑通的**免网 fallback 测法**直接沿用为回归测试（`spike-p0-embed` 即模板）：

- `[dev-dependencies] tensorzero = { git=..., rev=..., features = ["e2e_tests"] }` 解锁内置 `dummy` provider（§2.2 (d)：dummy 链路最干净的入口是 client crate 的 `e2e_tests`，**仅测试依赖**，不污染生产产物）。
- 测试用 `tensorzero.toml`：`routing = ["bad","good"]`，`bad` = dummy `model_name="error"`（必失败）→ `good` = dummy（成功）。
- 断言：`inference` 成功返回 ⟹ 证明 fallback 梯度在进程内真实触发（探针 STEP 2 实测：primary dummy `error` 失败 → 落 `good` → 返回响应 + usage/finish_reason）。
- **零网络 / 零 API key / 零 ClickHouse/Postgres/Valkey**（探针 STEP 1：全 None 进程内初始化）。

```rust
// crates/fflocore-kernel/tests/fallback.rs（模板取自 spike-p0-embed/src/main.rs）
#[tokio::test]
async fn fallback_gradient_fires_in_process() {
    let client = ClientBuilder::new(ClientBuilderMode::EmbeddedGateway {
        config_file: Some(test_toml_path("fallback.toml")), // routing = ["bad","good"]
        clickhouse_url: None, postgres_config: None, valkey_url: None,
        timeout: None, verify_credentials: false, allow_batch_writes: false,
    }).build().await.expect("embedded gateway");

    let input: Input = serde_json::from_value(serde_json::json!({
        "messages": [{ "role": "user", "content": [{ "type": "text", "text": "ping" }] }]
    })).unwrap();

    let res = client.inference(ClientInferenceParams {
        function_name: Some("test_fallback".into()), input, ..Default::default()
    }).await.expect("primary fails -> fallback to good succeeds");
    assert!(matches!(res, InferenceOutput::NonStreaming(_)));
}
```

### 7.3 复现 #27946 的回归测试（reasoning 跨轮回传）

最高风险项（PRD F2.4 / §10.1 Critical，爆炸半径 = 所有 reasoning 模型 × 多轮）。回归测试落在 `fflocore-ir`：

- **表驱动**：每个 provider × {keep / strip} 一组用例，断言多轮 reasoning 回传 / 剥离符合**按 provider 回传策略表**（DeepSeek-V4-thinking / doubao-thinking 回传；R1 / o 系列剥离）。
- **默认关 = 字节级回退**：策略表未命中时按字节透传，断言与不经 IR 改写的字节一致（防止默认行为引入回归）。
- 用 dummy provider + 录制的多轮 fixture 重放，断言第二轮请求体不含被错误回传的 reasoning（即复现 #27946 的失败条件并验证已修复）。

### 7.4 一致性测试

- **协议一致性**：四协议入口 ⇄ IR ⇄ 各 provider 互转的表驱动套件（PRD F2.2/F2.3），断言任意入口 ↔ 任意下游往返语义一致；`previous_response_id` 有状态会话回放正确。
- **OpenAI 兼容 shim 有损点**：对走 shim 的国产 provider，标注已知有损项（逐厂商鉴权 / 怪癖），用一致性结果驱动"哪些升级原生 adaptor"（PRD §5.3）。
- **golden 计费用例**：含 reasoning / cached token 的账单准确性（PRD F4.1）。

---

## 8. 可观测（OTLP / Prometheus）

- **OTLP**：`fflocore-observability` 用 OpenTelemetry SDK 打 span，贯穿 L0→L4→L6（`trace_id` 从入口注入，§4.1）；L3 每次路由决策发 span（PRD F8.3）。导出走 OTLP（与 TensorZero 同 `opentelemetry 0.32` 线，避免版本撕裂）。
- **Prometheus**：暴露 `/metrics`（`metrics` + `metrics-exporter-prometheus`，上游同款）；关键指标：QPS / p99 延迟（网关自身开销）、fallback 触发率、上游错误率、sidecar 超时 / 熔断计数、预算阻断 / 限流计数、异步落账队列深度。
- **Grafana** 看板消费 Prometheus + ClickHouse（推理 / 审计聚合）。
- **TensorZero 自身 observability 默认关**（FFLO 在 L6 自落审计，§2.3 `clickhouse_url: None`）；若开，二者写同栈 ClickHouse、数据模型独立（architecture.md §L6）。
- 注意：网关自身开销低（TensorZero 自测 <1ms p99@10k QPS，单机 mock，**非端到端**），端到端体感主要由 provider 延迟（500–3000ms）决定；可观测重点放在 fallback / 错误 / 治理事件而非纠结网关微秒级开销（PRD §6）。

---

## 9. 工程风险点（实现层）

| 风险 | 触发 | 缓解（本文落地点） |
|---|---|---|
| TensorZero break（无 semver） | 升级 rev | 影响面锁在 `fflocore-kernel`（§1.3 trait 封装）；pin 死 rev；升级灰度 + 全量一致性测试；spike B 兜底 |
| 依赖图重（~475 crate / 147M debug） | 编译 / 审计 / 体积 | 方案 A 直依赖 `tensorzero-core` 剔除 eval/optimizer（§2.2）；`cargo bloat` 归因；强缓存 + sccache |
| observability 后端仍编译进二进制 | 即使运行期关 | 上游缺细粒度 feature，记长期裁剪 backlog（§2.2 (e)） |
| 国内网络拉不动依赖 | CI / 交付构建 | crates.io 镜像 + `git-fetch-with-cli`（§3）；cargo git 缓存热路径离线（R11 后）；自建国内 runner |
| reasoning 跨轮回传 #27946 | 多轮 reasoning | RED 先行表驱动回归（§7.3）；默认关 = 字节级回退；canary |
| sidecar 热路径延迟 | PII/SR 调用 | 超时 + 熔断 + fail-open（§5.1）；保守阈值；span 埋点 |
| 凭证泄漏 | 日志 / 审计明文 | `secrecy::SecretString` + zeroize；KMS 按 id 引用；不写日志（§6.5） |
| AGPL 传染 | 误链接 new-api 代码 | new-api 仅 clean-room 参考、绝不链接；`cargo deny` 许可闸（§6.4）；专有 IP 走 sidecar |

---

## 相关文档

| 文档 | 内容 |
|---|---|
| [`PRD.md`](PRD.md) | 产品需求：目标、范围、八大模块功能清单、验收标准、非功能需求（国内网络前提） |
| [`architecture.md`](architecture.md) | 开发架构蓝图：L0–L6 分层职责、数据面/控制面分离、TensorZero 嵌入边界、许可/IP 红线 |
| [`system-design.md`](system-design.md) | 系统设计：组件级时序、完整 DDL/schema、IR 字段级映射、审计事件 schema、GDPR 删除流程 |
| [`task-list.md`](task-list.md) | 任务分解：P1–P4 阶段任务、依赖、里程碑、语义路由灰度节奏 |

**上游素材**：[`p0-spike-plan.md`](p0-spike-plan.md)（P0 去风险实测 + A/B 决策）·[`rust-feasibility-research.md`](rust-feasibility-research.md)（Rust 路径可行性调查）·`spike-p0-embed/`（实跑通的嵌入探针）

---

*版本 v1.0｜2026-06-02｜FFLO·百工 FFLOCore · 技术实现文档（Rust 工程实现层）*
