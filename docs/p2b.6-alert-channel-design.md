# P2b.6 告警通道 · 设计稿（预算软阈告警的 webhook 出口）

**卡**：P2b.6 告警通道（见 `docs/p2-plan.md`「P2b.2 留账④」）
**状态**：**实现完成 ✅**（11 Task TDD 全绿，全工作区 275 passed；**双 AI 交叉审查**——codex 双复核共修 4〔设计 2 P2：HttpPoster 回传 body + 业务码校验、sign 收时间源；实现 2：P1 `without_url()` 防 URL 密钥泄露入日志、P2 缺业务码字段不当成功静默吞〕；grok 三方复核 3 P3〔修 1：`NotifierSeed::Debug` 脱敏 url；留账 2：配置加载错误脱敏⑦、失败投递 body 摘要⑧〕）。实现计划见 [`p2b.6-alert-channel-plan.md`](p2b.6-alert-channel-plan.md)。
**依赖**：P2b.2 分层预算的 `Notifier`/`LogNotifier` trait 接缝（`crates/fflocore-metering/src/notify.rs`）+ `DbBudgetEnforcer` 软阈调用点已在 main。
**关系**：**纯 infra 出口**——不碰任何预算判级/闸/账本逻辑，只把已经产生的 `BudgetAlert` 真正发出去；与 cache-write 第 5 维（P2b.1-ext）、限流（P2b.3）正交。kernel-free（`fflocore-metering` 不依赖 `tensorzero*`）。

---

## 1. 问题陈述

P2b.2 已落「软阈触发 → 幂等记 `budget_alert` 表 → 调 `Notifier::notify(BudgetAlert)`」的完整链路，但生产装配点（`crates/fflocore-gateway/src/state.rs:156`）只注入了 `LogNotifier` —— 软阈告警**只打一行结构化日志**，运维不会主动看日志，等于**告警发不出去**。

本卡补上真正的出口：`WebhookNotifier`，把 `BudgetAlert` 推到飞书 / 企业微信 / 钉钉的群机器人。让 P2b.2 的软阈预算告警对运维**实际可达**。

### 可行性（已验证，去风险）

- **依赖零新增供应链面**：`reqwest 0.13`(rustls+json) 已是 workspace 依赖（discovery 取 `/models` 用）；`sha2 0.10` 已是 workspace 依赖；`hmac`/`base64`/`hex` 均已在 `Cargo.lock` 依赖图内（仅需在 crate 显式声明为直接依赖，无新 crate 进树）。`cargo deny check licenses` 守边界。
- **trait 接缝就位**：`Notifier` trait（`async fn notify(&self, alert: BudgetAlert)`，返回 `()`）+ `BudgetAlert{org_id,scope_level,scope_id,budget_id,spent,amount}`（金额已是 `String`，trait 不暴露 `rust_decimal`）已在 main，本卡只加一个 impl。
- **装配点单一**：`state.rs` bootstrap 里 `let notifier: Arc<dyn Notifier> = Arc::new(LogNotifier);` 是唯一注入点，本卡在此换成组合。
- **各家协议公开稳定**：飞书 / 企微 / 钉钉自定义群机器人均为「POST 一段 JSON 到一个 webhook URL」，差异仅 **payload 形状 + 签名方式**两点，可被纯函数完全吸收。

## 2. 目标 / 非目标

**目标**
- 软阈告警经 `WebhookNotifier` 推送到飞书 / 企微 / 钉钉群机器人，文本含 org / scope / 已用 / 预算额度。
- 投递**绝不阻塞请求热路径**（`notify` 在闸内被 `.await`，见 §3.4）。
- 投递失败**不影响请求、不影响其他出口**（隔离），有界重试后仅告警日志。
- 配置经 TOML 文件（`FFLOCORE_NOTIFIERS`），与现有 `FFLOCORE_BUDGETS`/`FFLOCORE_TENANT_CREDENTIALS` 一致；配了即 fail-fast。
- 零行为变更于：`Notifier` trait 签名、`BudgetAlert`、`DbBudgetEnforcer`、预算判级、账本。

**非目标（YAGNI）**
- 不泛化成事件型 webhook 子系统（event type + 订阅过滤）。当前唯一生产者是预算软阈；出现第二个生产者（audit/provider 健康/硬阈 402）再抽象。
- 不做富文本 / 交互式卡片（飞书 interactive card 等），v1 用三家通用的**纯文本**消息。
- 不做投递记录持久化表（`budget_alert` 表已是「告警已触发」的审计源；投递结果只进日志）。
- 不做运行时 admin API 增删订阅（需 admin-auth，属 P2b.5）。
- 不做硬阈 402 / 其他事件的 webhook（同上，泛化时再说）。
- 不做 @人 / 关键词 / IP 白名单等各家高级特性（钉钉「关键词」可由运维在群机器人侧配，文本里带固定前缀即可，本卡不强约束）。

## 3. 设计

### 3.1 组件（各单一职责，可独立测试）

全部落在 `fflocore-metering` crate（kernel-free），`notify.rs` 拆为 `notify/` 子模块（`mod.rs` 留 `Notifier`/`BudgetAlert`/`LogNotifier` 不动 + 新增 `webhook.rs`/`flavor.rs`/`composite.rs`），或在 `notify.rs` 内分节——以编译期文件体量定（倾向拆子模块，单文件职责清晰）。

| 组件 | 职责 | 纯/IO |
|---|---|---|
| `WebhookFlavor`（enum：`Feishu`/`Wecom`/`Dingtalk`） | 三个纯函数吸收各家差异：`render_payload(&BudgetAlert) -> serde_json::Value`（JSON 形状）+ `sign(secret, now: DateTime<Utc>) -> SignedParts`（签名，**各家自取时间单位**：飞书秒〔`now.timestamp()`〕/ 钉钉毫秒〔`now.timestamp_millis()`〕——**不在 API 层固化单位**，避免飞书签名被毫秒戳污染〔codex P2②〕）+ `check_success(status, &resp_body) -> Result<(), DeliveryError>`（**判业务成功**：HTTP 2xx **且** body 业务码 OK——飞书 `code==0` / 企微·钉钉 `errcode==0`；否则即失败〔codex P2①〕） | 纯函数 |
| `WebhookTarget` | 一个配置出来的目标：`{ flavor, url, secret: Option<SecretValue>, enabled }` | 数据 |
| `HttpPoster`（trait）+ `ReqwestPoster` | 可注入的 HTTP 传输：`async fn post(url, body) -> Result<PostResponse, TransportError>`，`PostResponse{ status: u16, body: String }`（POST + 单次超时，**回传状态码与响应体**——body 供各家业务码校验〔codex P2①〕，不丢）。测试注入 mock 断言 url/body/签名/重试/业务码判定 | IO（trait 边界） |
| `WebhookNotifier`（impl `Notifier`） | 持 `target` + `poster: Arc<dyn HttpPoster>` + `retry`；`notify()` 把投递整体 `tokio::spawn` 到后台、**立即返回**；后台任务做 render→sign→post→有界重试 | 编排 |
| `CompositeNotifier`（impl `Notifier`） | 持 `Vec<Arc<dyn Notifier>>`，`notify()` 扇出到每个子 notifier（各自隔离） | 编排 |
| config `NotifierSeed` + `load_notifiers(path)` | `FFLOCORE_NOTIFIERS` TOML → `Vec<NotifierSeed>`（在 `fflocore-config`，仿 `load_budgets`/`BudgetSeed`） | IO（文件） |

**装配**（`state.rs`）：bootstrap 读 `FFLOCORE_NOTIFIERS`（若配）→ `load_notifiers`（fail-fast）→ 为每条 enabled seed 建 `WebhookNotifier` → 组装 `CompositeNotifier{ vec![LogNotifier, webhook_1, ...] }` → 作为 `Arc<dyn Notifier>` 喂给 `DbBudgetEnforcer::new`。未配 `FFLOCORE_NOTIFIERS` → 仅 `LogNotifier`（现状不变）。

> 注：`DbBudgetEnforcer` 只在「配了 `DATABASE_URL`+`FFLOCORE_BUDGETS`」时构建。故 webhook 仅在预算闸启用时才有意义（也只有那时才有 `BudgetAlert` 产生），装配天然内聚在同一分支。

### 3.2 各家差异（payload + 签名）

> ⚠️ **精确算法 = Task 0 spike 对官方文档逐字验证后再写**（签名易错，呼应 P2b.1 cached 双计、Anthropic 两阶段 usage 的教训：归一/签名口径必须实证、不凭记忆）。下表为设计意图与结构，spike 校准后落定 golden 向量。

- **飞书（自定义机器人）**：`POST {url}` body `{"msg_type":"text","content":{"text": <文案>}}`。可选签名：带 `timestamp`(秒) + `sign`，`sign = base64( HMAC-SHA256( key = "{timestamp}\n{secret}", data = "" ) )`，两者并入 **body 顶层**。无 secret → 不签。
- **钉钉（自定义机器人）**：body `{"msgtype":"text","text":{"content": <文案>}}`。签名：`sign = urlencode( base64( HMAC-SHA256( key = secret, data = "{timestamp}\n{secret}" ) ) )`，`timestamp`(毫秒) 与 `sign` 并入 **URL query**（非 body）。无 secret → URL 原样。
- **企业微信（群机器人）**：body `{"msgtype":"text","text":{"content": <文案>}}`。**无 HMAC**——鉴权靠 URL 自带的 `?key=...`；`secret` 字段对企微留空。

→ 三家差异恰好被 `WebhookFlavor` 的三个纯函数（`render_payload` / `sign` / `check_success`）吸收；主投递循环（取 url+body+query → POST → `check_success` → 重试/告警）共用一份。`sign` 收**时间源**（`DateTime<Utc>`）而非预格式化的毫秒戳，各家自取所需单位（飞书秒 / 钉钉毫秒）——**API 层不固化时间单位**，否则飞书签名会被毫秒戳污染导致拒签〔codex P2②〕。`SignedParts` 让「签名落 body / 落 query / 不签」对投递循环透明。

#### spike 核验（Task 0，已对官方文档逐字确认 ✅）

三家算法均与上文设计一致，**无需修正**（2026-06-05 核验）：
- **飞书**（[官方文档](https://open.feishu.cn/document/client-docs/bot-v3/add-custom-bot)）：timestamp **秒**；`sign = base64(HMAC-SHA256(key="{timestamp}\n{secret}", msg=空))`（**string_to_sign 作 key、消息空**，对齐飞书官方 SDK 示例）；timestamp+sign 入 **body 顶层**；成功响应 `{"code":0,"msg":"success"}`（新端点 `code`，老端点 `StatusCode`，本实现两者皆查）。
- **钉钉**（多份权威实现一致）：timestamp **毫秒**；`sign = urlencode(base64(HMAC-SHA256(key=secret, msg="{timestamp}\n{secret}")))`（**secret 作 key、string_to_sign 作消息**，与飞书相反）；timestamp+sign 拼 **URL query**（`?...&timestamp=X&sign=Y`，urlencode 由发送时 URL 构造做）；成功 `{"errcode":0}`。
- **企微**：群机器人**无加签**（鉴权靠 URL 的 `?key=`）；payload `{"msgtype":"text","text":{"content":...}}`；成功 `{"errcode":0}`。

golden 向量（独立 python `hmac` 参考预算，锁进 Task 3 测试）：飞书 `ts=1700000000`/secret=`test-secret` → `mbm4Y4oluIPQ00qlBIhX8vAZ0EKv3nw0LuTb91jPL84=`；钉钉 `ts=1700000000000`/secret=`test-secret` → `BYMqUCZnSqbfPf1GCfZftO7Rg2g6P+Rp3/4+bLNtSGA=`。

**文案**（三家通用纯文本，示例）：
```
[FFLOCore 预算告警] org=acme scope=team:eng 软阈触发
已用 85.00 / 预算 100.00（CNY）
budget_id=acme:team:eng
```

### 3.3 数据流

```
DbBudgetEnforcer::check  (请求热路径, 软超分支, 幂等记表后)
  └─ notifier.notify(BudgetAlert).await        // CompositeNotifier 扇出
       ├─ LogNotifier::notify().await           // 同步瞬时, 审计痕迹 (现状)
       └─ WebhookNotifier::notify().await        // 仅做 tokio::spawn 后立即返回 (不阻塞)
            └─ [后台任务] for target:            // 与请求生命周期解耦
                 render_payload(flavor, alert)
                 → sign(flavor, secret, ts)
                 → POST(url[+query], body) → (status, resp_body)   // 单次超时 ~10s
                 → check_success(status, resp_body)                // 2xx 且业务码 OK 才算成功
                     · 网络错 / 5xx / 超时        → 重试 (≤3 次, 退避 [500ms, 2s])
                     · 200+errcode≠0 (多为配置错) → 不重试, 立即 warn(带 errcode/errmsg)
                 → 终失败 → tracing::warn(target, status, body 摘要)
```

### 3.4 热路径不阻塞（关键正确性约束）

`Notifier::notify` 在 `DbBudgetEnforcer::check`（闸，`infer` 之前）内被 `.await`。`LogNotifier` 瞬时返回，但 webhook 做 HTTP+重试若**同步 await 会把投递延迟（最坏 ~10s×重试）加到用户请求上**。故 `WebhookNotifier::notify` 内部**只 `tokio::spawn` 投递任务后立即返回**，HTTP/重试全在后台任务里跑——`notify` 对热路径的开销 ≈ 一次 spawn。范式与 P2b.1 流式尾部 `tokio::spawn` 落账、P2b.1 账本响应后 `tokio::spawn` 写一致（对内最终一致）。

> 后台任务持有投递所需的全部 owned 数据（target clone + alert clone），不借 `check` 的引用 → spawn 的 `'static` 约束自然满足。

### 3.5 错误处理

- **投递成功判据**：`check_success` 判「HTTP 2xx **且** body 业务码 OK」（飞书 `code==0` / 企微·钉钉 `errcode==0`），二者皆满足才算送达。
- **投递失败**分两类：① **网络错 / 5xx / 超时**（暂时性）→ 有界重试（默认 3 次，退避 `[500ms, 2s]`，单次超时 10s），终失败 `tracing::warn`（含 target 标识 + 最后状态码）；② **业务码失败**（HTTP 200 但 `code/errcode≠0`，多为 secret/签名/关键词配错，重试无益）→ **不重试，立即 `tracing::warn`（带 `errcode`/`errmsg`）**；4xx（400/401）同样配置错、不重试。**关键：绝不把 200+errcode 当成功静默吞掉**——否则 secret 配错时所有告警无声丢失，正是本卡要消灭的故障〔codex P2①〕。
- **扇出隔离**：一个 target 失败/panic 不影响其他 target 和 `LogNotifier`（每 target 独立 spawn 或在任务内 `catch`）。
- **配置**：`FFLOCORE_NOTIFIERS` 配了即 **fail-fast**（文件不可解析 / flavor 非法 → 拒启动，对齐 `FFLOCORE_BUDGETS`，绝不静默无出口）；未配 → 仅 `LogNotifier`。
- **secret 卫生**：`secret` 用 `SecretValue` 包（`Debug` 脱敏，对齐 P2a.3 租户凭证）；签名串、URL 含 secret 的部分**绝不进日志**（日志只记 target 标识 + 状态码）。

### 3.6 配置 schema（`FFLOCORE_NOTIFIERS` TOML 示例）

```toml
[[notifier]]
flavor   = "feishu"                       # feishu | wecom | dingtalk
url      = "https://open.feishu.cn/open-apis/bot/v2/hook/xxxx"
secret   = "xxxxxxxx"                      # 可选；飞书/钉钉用于签名，企微留空
enabled  = true

[[notifier]]
flavor   = "wecom"
url      = "https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=xxxx"
enabled  = true
```

`NotifierSeed{ flavor: String, url: String, secret: Option<SecretValue>, enabled: bool(default true) }`；`load_notifiers` 解析 + 校验 flavor 合法（非法 → Err，fail-fast）。

## 4. 测试策略

- **纯函数 golden（离线）**：每家 `render_payload` 的 JSON 形状；每家 `sign` 的签名向量（用官方文档示例 secret/timestamp 锁定确定性输出——spike 校准后写死）。
- **投递逻辑（离线，注入 mock `HttpPoster`）**：断言投递到正确 url（钉钉含 query 签名）、body 正确、飞书签名进 body；`check_success` 各家业务码 golden（`code/errcode==0` 通过、≠0 失败）；重试次数与退避（注入可控时钟/计数）；**200+errcode≠0 → 不重试 + warn（不静默吞）**；网络错/5xx/超时 → 重试；终失败 warn 不 panic。
- **扇出隔离（离线）**：`CompositeNotifier` 一个子 notifier panic/失败，其他仍收到。
- **config（离线）**：`load_notifiers` TOML 往返 + 坏 TOML / 非法 flavor → Err（仿 `load_budgets` 两测）。
- **真投递**：`#[ignore]` 手动对真实飞书/企微/钉钉机器人验证（仿 `live_smoke`），读 env 取真实 URL。
- **无新触库**（不碰 PG/Redis）。守基线：`cargo fmt -p fflocore-metering -p fflocore-config -p fflocore-gateway` scoped、`clippy --all-targets -D warnings`、`cargo deny check licenses`、全工作区测试绿。

## 5. 留账 / 顺延

- ① 事件型 webhook 泛化（audit/provider 健康/硬阈 402 复用同一分发器）——出现第二个生产者再抽象。
- ② 富文本 / 交互卡片（飞书 interactive、@人）。
- ③ 投递结果持久化 + 重投队列（v1 best-effort，终失败只 warn）。
- ④ 运行时 admin API 增删订阅（待 admin-auth，P2b.5）。
- ⑤ 业务码失败的**重投策略细化**（v1 已校验业务码，失败一律不重试 + warn；若某些 `errcode` 实为暂时性〔限频等〕可细分重试白名单——留待真投递摸清各家 errcode 语义）。
- ⑥ 限频 / 告警风暴抑制（当前幂等键已是「一窗口一次」，天然限频；若多 target × 多层仍噪，再加聚合）。
- ⑦ **配置加载错误脱敏（grok 复核 P3①，跨切面）—— 已修 ✅**：`load_notifiers`/`load_budgets`/`load_tenant_credentials` 原 fail-fast panic 串含 `toml` 原始错误（`Display` 会贴出错输入行）→ 畸形配置时把 `secret=` / `url=...?key=TOKEN` 带进启动日志。**修法**：新增 `redact_toml_error(raw, &toml::de::Error)` 只取 `span()` 的「行:列」、绝不回显源内容，三个 loader 统一接入（保留 fail-fast）。回归测试 `loaders_redact_credentials_from_parse_errors` 把假密钥放出错行、断言三个 loader 的 `Err` 均不含该串。（独立支线分支 `claude/config-loader-redact`，off `d5efb6e`。）
- ⑧ **失败投递的可观测性（grok 复核 P3③）—— 已修 ✅**：`DeliveryError::{Http,Malformed}` 改带**有界响应体摘要**（`Http { status, body }` / `Malformed { body }`），`check_success` 经 `body_excerpt`（截前 200 字符 + 折叠空白单行 + `char_indices` 防多字节切片）填入；`Display` 据此输出 `HTTP 400: {body}` / `... : {body}`，两处 warn（`error = %e`）自动带上平台错误详情（如钉钉 `{"errcode":310000,"errmsg":"sign not match"}`）。**安全**：body 是平台**响应**非请求 → 不含 `?key=`/签名等凭证。`run()` 零改（仍走 `is_transient`/`Display`）。测试：`http_non_2xx_captures_body_excerpt` / `missing_or_malformed_...`(断言摘要) / `body_excerpt_is_bounded_and_single_line`。（支线分支 `worktree-webhook-body-excerpt`，off `2e9bfe9`。）

## 6. 风险

| 严重度 | 风险 | 缓解 |
|---|---|---|
| **Med** | 签名算法记错 / 时间单位错（飞书秒 vs 钉钉毫秒） → 各家拒收（401/sign error） | `sign` 收时间源、各家自取单位（§3.2，codex P2②）；Task 0 spike 对官方文档逐字验证 + golden 向量锁定；`#[ignore]` 真投递兜底 |
| **Med** | 200+errcode 业务失败被当成功静默吞（secret 配错 → 告警全丢） | `check_success` 校验各家业务码、失败即 warn 不静默（§3.5，codex P2①）；golden 锁业务码判定 |
| **Med** | 投递阻塞热路径加延迟 | `notify` 仅 spawn 立即返回（§3.4），golden 断言不 await 网络 |
| **Low** | secret 泄漏进日志 | `SecretValue` 脱敏 + 日志只记 target 标识/状态码 |
| **Low** | 告警风暴（频繁软超） | 幂等键已「一窗口一次」；多 target 噪声留账⑥ |
| **边界** | 新依赖触许可红线 | 复用在树 crate（reqwest/sha2/hmac/base64/hex），`cargo deny` 守；crate 仍零 `tensorzero*` |

---

*版本：v1.1（codex 复核已修 2 P2）｜2026-06-05｜FFLO·百工 FFLOCore · P2b.6 告警通道设计稿*
