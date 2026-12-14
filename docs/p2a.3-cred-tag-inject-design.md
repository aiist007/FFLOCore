# P2a.3 设计 · 凭证 + tag 注入产线化

> 状态：**已批准设计，待写实现计划**（brainstorming 产物）
> 日期：2026-06-04 · 分支：`claude/peaceful-banzai-bd6b56`
> 权威范围卡：[`docs/p2-plan.md`](./p2-plan.md) 「P2a.3 · 凭证 + tag 注入产线化」（2d · med · 依赖 P2a.2 + P1.3）
> 接力背景：`/tmp/fflocore-p2a3-handoff.md`（§2 死靶子 / §3 D1–D4）

## 0. 一句话

把 P2a.2 解出的租户 `OrgId` 接到 P1.3 的 `TenantCredentials.resolve`，产线化 **auth → OrgId → resolve → 注入 `KernelRequest.credentials` + 补 model 归因 tag** 这条链，闭合 `ingress.rs:316` 的「留 P2a.3」锚点。

## 1. 范围与非目标

**做（本卡）**
- ingress 解析出的 `OrgId` → `TenantCredentials.resolve_all(org)` → 包装成 `ClientSecretString` → 填 `KernelRequest.credentials`（两个注入位）。
- 补 **model** 归因 tag（叠加既有 org/team/project）。
- `TenantCredentials` 具体装进 `AppState`，从 config/env（一个 TOML 文件）加载。
- 双层测试证「密钥不串租户」(F1.4)。

**不做（顺延，代码/文档留注）**
- `secrets` trait + KMS/Vault 后端 → **P2b.4**。
- 生产 provider 矩阵从 `env::<VAR>` 迁 `dynamic::<slot>` → **P2b.4**（本卡仅用测试 fixture provider 证管道）。
- **app** tag（VirtualKey schema 当前无此字段）→ VKey 扩列或 P2b。
- **provider** tag（TZ 路由梯度内部推理后才定，gateway 推理前不知）→ P2b.1 账本从 `IrUsage` 回填。

## 2. 设计决策（D1–D4 结论 + 依据）

| 决策 | 结论 | 依据 |
|---|---|---|
| **D2 凭证后端落点** | **具体直装**：`TenantCredentials` 直接进 `AppState`（仿 `tenant_resolver`），不引 trait | 贴卡片 2d 薄接缝 + 最小改动；trait+KMS 是 P2b.4 的活，现在抽象是过早泛化 |
| **D3 补哪些 tag** | **只补 model** | model 是 gateway 边界唯一新确定维度；app/provider 可得性不足，硬塞会溢出薄接缝 |
| **D1 注入范围** | **纯接缝 + 测试 provider 证**；slot 来源用 **(b) 注入该 org 全部 slot** | 不碰线上 key 配置；`resolve_all` 只读目标 org 子表、未用 slot 被 TZ 忽略，无需推理前知道选了哪个 provider |
| **D4 e2e 策略** | **双层**：`CredCapturingKernel` 离线证不串 + 真实嵌入 TZ smoke | 仿 P2a.2 的「离线捕获 + 真 TZ」双层；离线层是 F1.4 红线硬证，真 TZ 层满足验收「经真实 TZ 内核 e2e」 |
| **结构性接缝（方案 A）** | `authorize()` 返回 `(tags, Option<OrgId>)`，注入位据 OrgId 解析凭证 | 最小——注入位只需 OrgId；`None`=passthrough。（备选 B：返回 `Option<TenantContext>` 更面向未来，但现在多 surface 不需要的，不选） |

## 3. 改动清单（外科手术式）

| 文件 | 改动 |
|---|---|
| `crates/fflocore-config/src/policy.rs` | 加 `TenantCredentials::resolve_all(&OrgId) -> HashMap<String, SecretValue>`（返回该 org 全部 slot 的克隆；**不串租户**：只读目标 org 子表，未知 org → 空）+ 单测 |
| `crates/fflocore-config/src/lib.rs` | `GatewayConfig` 加 `tenant_credentials: Option<String>`（TOML 文件路径），env `FFLOCORE_TENANT_CREDENTIALS`；`from_env()` / `Default` 同步（照 `database_url` 模板）+ 加载单测 |
| `crates/fflocore-gateway/src/state.rs` | `Inner` 加 `credentials: Arc<TenantCredentials>`；`bootstrap` 读文件→`toml::from_str`（**解析失败 fail-fast**，仿 `database_url` 的 `expect`，无配置 → 空 `TenantCredentials::new()`）；加 `pub fn resolve_credentials(&self, org: &OrgId) -> HashMap<String, ClientSecretString>`（**唯一** `SecretValue::expose()` 边界，在此包 TZ 类型）；`#[cfg(test)]` 装配 ctor 初始化该字段并新增可注入指定凭证的形态 |
| `crates/fflocore-gateway/src/ingress.rs` | `authorize()` 返回 `(HashMap<String,String>, Option<OrgId>)`；补 model tag；4 个调用点（`:54/:71/:90/:125`）解构为 `let (tags, org) = …`；`run_inference`(`:143`) / `open_stream`(`:180`) 加 `org: Option<OrgId>` 参，`Some` 时在构造 `KernelRequest` 后 `req.credentials = state.resolve_credentials(&org)`（注入位 `:154–156` / `:190–192`）；删/改 `:316` 锚点注释 |

## 4. 数据流（闭合 auth→OrgId→resolve→inject 环）

```
入站 VirtualKey
  → authorize()                       # ingress.rs，已有
      ├─ 解析 TenantContext            # tenant_resolver.resolve（P2a.2，已有）
      ├─ 注入 org/team/project/model tag
      └─ 返回 (tags, Some(ctx.org_id)) # ← 新：surface OrgId（方案 A）
  → run_inference / open_stream(org)
      → state.resolve_credentials(org) # gateway/L0 边界
          → TenantCredentials.resolve_all(org)        # 中立 SecretValue map（config 层，kernel-free）
          → ClientSecretString::from(sv.expose())     # 包 TZ 类型（仅此处 expose）
      → req.credentials = …
  → kernel.infer(req)                  # 各 provider 以 dynamic::<slot> 消费注入凭证
```

## 5. 错误处理 / 边界纪律

- **org 已知但无该 org 凭证** → `resolve_all` 返回空 → `req.credentials` 空 → **优雅回退到 provider 静态 `env::` key（即今日行为）**，不报错。这是本卡「纯接缝」下生产路径的默认状态（矩阵未迁 `dynamic::`）。
- **凭证文件存在但解析失败** → 启动 fail-fast（配了即必须可解析，仿 `database_url`）；未配置 → 空映射，passthrough。
- **凭证红线**：`SecretValue::expose()` 仅在 `resolve_credentials` 一处调用；`req.credentials` 元素是 Debug 脱敏的 `ClientSecretString`；tags 永不含密文；仓库/日志只出现 `env::<VAR>` 名；测试用占位串（`sk-acme` 之类）。
- **边界依赖**：`fflocore-config` 保持 kernel-free（产中立 `SecretValue`）；`ClientSecretString` 包装只在 gateway（`state.rs` 已依赖 `fflocore_kernel`）。
- **passthrough**（无 `DATABASE_URL` → `tenant_resolver=None`）→ `org=None` → 不注入，与 P1 一致。

## 6. 测试计划（D4 双层）

> **关键集成点修正**：handoff §3 D4 建议「扩 `tests/e2e_conformance.rs`」。实测发现该文件是 **integration test（`tests/`）**，只能用**公开** API（`AppState::bootstrap` + `build_router`），而 bootstrap 的租户解析器只能由真实 `DATABASE_URL` 装配——**离线拿不到租户上下文**（passthrough）。注入要测「按 OrgId 解析」必须有 mock resolver，而 mock 注入走 `#[cfg(test)]` 装配 ctor，**integration test 看不到 cfg(test) 项**。故**两层均落在 gateway crate 内的 `#[cfg(test)]` 单测**（嵌入 TZ 内核在 cfg(test) 里跑已有先例：`state.rs:241` `builtin_provider_matrix_config_loads_into_embedded_kernel`）。

- **Layer 1 — `CredCapturingKernel`（离线，主证「不串租户」）**
  仿 `ingress.rs:1216` 的 `TagCapturingKernel` 加一个 mock 内核，在 `KernelRequest` 边界记录 `req.credentials`。用 cfg(test) 装配（mock 内核 + mock resolver 解析两个 org + 注入两 org 凭证）跑两个不同 VKey 请求 → 断言各请求 `req.credentials` 拿到**自己 org 的 key、互不串**。确定性、不触网，是 F1.4 红线硬证。
- **Layer 2 — 真实嵌入 TZ smoke**
  用 `TensorZeroKernel::embedded(<dynamic dummy fixture>)`（真实 TZ + dummy provider，离线）+ mock resolver + 注入凭证，跑请求 → 断言注入凭证经真实 TZ 路径 **200 不报错**。新增 fixture `tests/fixtures/e2e_dummy_dynamic.toml`（或在内嵌配置里）含一个 `api_key_location = "dynamic::<slot>"` 的 dummy provider。
- **补充单测**：`resolve_all`（不串租户 + 未知 org 空 + 该 org 全 slot）；`tenant_credentials` TOML 加载（含 fail-fast 形态）。

**验证命令**（仓库约定，离线全绿基线 `211 passed`，本卡 +N）：
```bash
env -u DATABASE_URL cargo test --workspace 2>&1 | rg "test result:|error\[|panicked|FAILED" | tail -40
cargo clippy -p fflocore-gateway -p fflocore-config --all-targets -- -D warnings
cargo fmt -p fflocore-gateway -p fflocore-config            # scoped，勿 --all
cargo deny check licenses bans                              # 本卡大概率零新依赖
```

## 7. 风险 / 实现期确认

1. **TZ dummy 是否支持 `api_key_location = "dynamic::"`**：若不支持，Layer 2 退化为「注入凭证后真实 TZ 仍 200」的 smoke（值级「不串」由 Layer 1 兜底）；或换一个支持 dynamic 的最简内置 provider。handoff §3 D4 已许可此强度折中。
2. **`ClientSecretString::from(...)` 构造签名**：实现期确认入参类型（`String` / `&str`）与是否需 `.into()`。
3. **model tag 进 passthrough 路径**：现有 `TagCapturingKernel` tag 断言需相应更新（预期）。若决定 passthrough 不变，则改为只在租户路径补 model tag——**当前设计：无条件补**（每次推理带 model 维度，利于 L5 聚合）。
4. **worktree 缺 `third_party`**：开工前 `ln -s …/FFLOCore/third_party third_party` 才能编译；**不入提交**。
5. **`with_kernel_resolver` 签名变更**：加 credentials 注入会触及既有 P2a.2 测试调用点（传空 `TenantCredentials`），机械更新。

## 8. 验收对照（卡片 §148）

| 验收项 | 由谁满足 |
|---|---|
| 同模型不同租户用各自上游 key、**密钥不串租户（F1.4）** | Layer 1 `CredCapturingKernel` + `resolve_all` 单测 |
| 每次推理带全 tags | authorize 补 model（叠加既有 org/team/project） |
| 经真实 TZ 内核 e2e | Layer 2 真实嵌入 TZ smoke |

## 9. 收尾

- 实现 → 本地验证全绿（含 Layer 1/2）→ `codex-review` 独立审 → 开 PR → 按用户指令合并。
- 更新 `docs/p2-plan.md` 的 P2a.3 进度块 + 项目记忆。
