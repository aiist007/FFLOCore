# ADR 0016 — P5 数据资产读取层 + 衍生物存储治理（读取/检索/回放 + 衍生物生命周期/TTL/GDPR 级联）

> **编号订正（2026-06-14）**：本 ADR 原误编为 **0010**，与 [`0010-protocol-native-routing.md`](0010-protocol-native-routing.md) 撞号；为消歧重编为 **0016**（内容与决策日期 2026-06-09 不变）。协议原生路由保留 0010——它被 fflowork 仓 `docs/adr/0001` 跨仓引用锁定。

> 版本：v0.3（**Accepted** — 用户 2026-06-09 拍板 §6 三决策）｜2026-06-09
> v0.3 变更：用户拍板三待决策（§6 决策结论）——①内容回放 = **auditor + 强制审计** ②team/project-scoped 身份 = **否，留 GA** ③元数据检索 = **也落审计**（比初稿默认更严）。状态 Proposed → Accepted。
> v0.2 变更（吸收 Claude 自审 + grok 三方复核；codex 本会话额度用尽）：① D2 加 CH `FORMAT JSON` 数值序列化护栏（u64/Decimal 反序列化陷阱）；② D3 keyset 澄清「显式 ORDER BY 覆盖物理存储序、正确性系于 (ts,trace_id) 全序」（grok 误判 toStartOfHour 致残留 → 实为索引效率非正确性问题，其建议的游标改法反而会引入残留，故不采纳，改强化边界测试）；③ D5 replay 审计精确化（org-scoped、target/actor 格式、调用点、须新增 helper）；④ D6 状态码一致化（NotEnabled→503 / NotFound→404）；⑤ 新增「取证读 vs 挖掘 opt-in」边界澄清（D5）；⑥ §5 落地清单加 lib.rs 增量声明 + 数值往返测试 + keyset 边界测试。
> 范围：P5 数据资产化（[`PRD.md`](../PRD.md) 模块⑨ / [`p5-data-asset-prd.md`](../p5-data-asset-prd.md)）的 **P5.1 读取层地基**首个工程依据。落实 p5 PRD §10.2「衍生物生命周期 = P5.1 ADR **必交付**」与 §6 八条隐私红线。
> 决策者：J（用户，2026-06-09 拍三项立项决策：①诉求分阶段共建读取层 ②隐私红线=严格租户内+显式 opt-in+脱敏语料+GDPR 级联 ③FFLOCore只做数据底座）。提案：本文。承接 ADR 0001/0002/0003「已在树即低成本」方法论与零-TZ 边界纪律。
> 关联：[`0003-retention-stack-clickhouse-s3.md`](0003-retention-stack-clickhouse-s3.md)（留存写侧 = P5 原料来源，本 ADR 是其读侧对偶）、[`0007-routing-engine-in-process.md`](0007-routing-engine-in-process.md)（F9.3 再校准回灌 SemanticPolicy）、[`0009-admin-rbac-role-model.md`](0009-admin-rbac-role-model.md)（读取受控访问挂三级 RBAC）。

---

## 1. 背景（Context）

P3b（ADR 0003，并入 main `71b5ad5`）把全量推理内容**写**进了保险柜：`fflocore-retention` 旁路异步落 CH `inference_records`（热元数据）+ S3（冷大对象 req/resp/thinking），分 off/metadata/full 三档，GDPR 可级联删除。但**留存被刻意设计为「只写不读」**——分析挖掘是其明确非目标（ADR 0003 §1），读侧**只有 `DELETE /admin/retention/*`**（GDPR 被遗忘权），**没有任何读取 / 检索 / 回放出口**。

P5（模块⑨，用户 2026-06-09 立项）要把这份「已在沉淀、无法利用」的语料升级为可挖掘的企业数据资产，分阶段共建：**P5.1 读取层地基 → P5.2a 知识抽取底座 ∥ P5.2b 挖掘降本**。一切建在读取层之上。本 ADR 定 P5.1 读取层的工程依据 + P5.2 衍生物的治理契约（**必须在 P5.1 实现前定，否则衍生物会比原始留存活更久 → 合规/存储黑洞**，p5 PRD §10.2）。

### 1.1 P5.0 现状核查结论（2026-06-09 已完成，代码实证）

| 维度 | 现状 | 对 P5.1 的含义 |
|---|---|---|
| **原料** | 开箱默认**全关**（`FFLOCORE_CLICKHOUSE_URL` 未配 → sink=None 一行不记；默认档 `metadata` 不存原文；full 是独立 overlay + 须三步开启） | P5.1 实现前提：试点租户须先**显式开 full**（配额+采样+成本归因，p5 PRD §9.1）。读取层本身不依赖此，但**无米则无可读** |
| **读底座** | **有一半**：CH `query_with_params`（`param_<k>` 参数化 SELECT 防注入，GDPR 在用）+ `query_text` + S3 `get`/`list_prefix` + `inference_records` 模型齐全 | F9.1 是「中等工作量」非从零：复用客户端，**缺**高层读取/检索/回放语义、admin GET 端点、读路径租户隔离封装 |
| **隔离** | 写侧四维归因列齐（org/team/project/vkey）；删侧 org_id **强制谓词**（trace 级绝不退化整租户删，ADR 0003 D6 / codex P1） | 读侧须把同等隔离纪律落到查询层（org 强制 + team/project 可收窄） |
| **隐私** | full 档存的是 **Guardrail 脱敏后**内容（snapshot 在 restore 前，P3④ ④.1） | 天然满足「仅脱敏语料」红线（§6.3）；replay 返回的是脱敏态 |

### 1.2 已锁定约束（沿用 P2/P3 硬纪律）

- **零-TZ 边界**：读取层落在既有 `fflocore-retention`（kernel-free crate），**不**链接任何 `tensorzero*`。
- **零新增传递 crate 为目标**：复用在树 `reqwest`/`serde_json`/`secrecy`/`async-trait`（CH/S3 客户端已用）；不引向量库 / ORM。
- **CI 离线绿**：读侧触库测试 env-gated（仿 P3b `#[ignore]` + 运行期 `ch_or_skip`），默认 `cargo test` 零触库。
- **凭证红线**：CH/S3 连接串脱敏，不入仓 / 不明文落日志。
- **承重接缝复用**：读取复用 ADR 0003 的 `ClickHouseClient`/`S3Client`/`inference_records`；隔离复用 P2a `OrgScope` 范式；受控读取复用 P2b.5 admin-auth + ADR 0009 三级 RBAC + 审计；F9.3 复用 ADR 0007 `Embedder`/`SemanticPolicy`。

---

## 2. 决策（Decision）

### D1 · 读取层落点 = **`fflocore-retention` 新增 `reader` 模块（`RetentionReader` trait + `DbRetentionReader`），与 `GdprEraser` 共享 CH/S3 Arc** 〔零新 crate〕

读侧是写侧/删侧的对偶，落在同一 crate 最低成本、零边界破坏：

- 新 `crates/fflocore-retention/src/reader.rs`：`RetentionReader` trait（**返 `Result`**，archetype B——读取须把错误浮到调用方，**非** fire-and-forget；对偶于 `RetentionEraser`，**不**像 `RetentionSink`）。
- `DbRetentionReader { ch: Arc<ClickHouseClient>, s3: Option<Arc<S3Client>> }`——与 `GdprEraser` 同构（共享同一对客户端 Arc）。S3 为 `Option`：无 S3 配置时 metadata 档仍可读（只 CH 行、无内容回放）。
- **否决**新建独立 crate：读取与写/删共用 CH/S3 客户端 + `inference_records` 模型 + 脱敏 URL 装配，分 crate 徒增重复与依赖图，违「已在树即低成本」。

### D2 · 读取 API 三态（trace 读 / 多维检索 / 回放），全部 **org_id 强制谓词**

```rust
#[async_trait]
pub trait RetentionReader: Send + Sync {
    /// 单 trace 元数据（CH 行，含 S3 key 引用，无大对象）。
    async fn get_record(&self, org_id: &str, trace_id: &str)
        -> Result<Option<RecordMeta>, RetentionError>;

    /// 多维检索（org/team/project/vkey/时间/model/provider 过滤 + keyset 分页）。
    async fn search(&self, q: &RecordQuery)
        -> Result<RecordPage, RetentionError>;

    /// 回放：元数据 + 从 S3 取回 req/resp/thinking（脱敏态），供复盘/抽取。
    async fn replay(&self, org_id: &str, trace_id: &str)
        -> Result<Option<ReplayBundle>, RetentionError>;
}
```

- **org_id 强制**：`get_record`/`replay` 把 org_id 作必填首参；`RecordQuery` 的 org_id 必填（非 `Option`）。每条 SQL **无条件** `WHERE org_id = {org:String}`（CH 版 `OrgScope`，对齐 ADR 0003 D6 删侧「org 谓词绝不缺省」）。跨租户读 = 结构上不可能（D5 测试钉死）。
- **typed 解析 + 数值序列化护栏（grok/自审 P1，必守）**：SELECT 以 `FORMAT JSON` 取回，`serde_json` 反序列化为中立 `RecordMeta`（对偶写侧 `InferenceRecord`）；列名/类型对齐 `inference_records` DDL。**CH `FORMAT JSON` 默认把 `UInt64` 引号包成字符串**（`output_format_json_quote_64bit_integers=1`）、Decimal 输出裸数字 → 直接 `u64`/`Option<String>` 反序列化**会炸**。故 reader 的 SELECT **显式带** `SETTINGS output_format_json_quote_64bit_integers=0, output_format_json_quote_decimals=1`（u64 走裸数字、serde_json u64 路径精确到 u64::MAX；Decimal 引号成字符串、`Option<String>` 保精度守 NULL≠0）。**P5.1.0 必交付** env-gated 往返测试，用真实大数值（>2^53 tokens + 多位小数 cost + NULL cost）钉死。
- **回放脱敏标注（诚实边界）**：留存存的就是脱敏态（§1.1），`replay` 返回的内容**本就脱敏**；标注的是「本租户在捕获时所应用的 guardrail 策略 + 留存档位」**横幅级**元数据，**非逐字段红action diff**（留存未存红action 来源 diff → 逐字段标注做不到，列为后续增强）。

### D3 · 检索分页 = **keyset 游标（按 `(ts, trace_id)` 降序），非 OFFSET** 〔无残留〕

检索用 **keyset 分页**：游标 = 上页末行 `(ts, trace_id)`，下页 `WHERE org_id = {} AND (ts, trace_id) < ({cursor_ts}, {cursor_tid}) ORDER BY ts DESC, trace_id DESC LIMIT {n}`。

- **正确性系于显式 ORDER BY、非物理存储序（grok P1 澄清）**：表的 `ORDER BY (org_id, toStartOfHour(ts), trace_id)` 是**物理存储/主索引序**；SELECT 的**显式** `ORDER BY ts DESC, trace_id DESC` **覆盖**之，结果集按 `(ts, trace_id)` 全序排列 → keyset 在该全序上**正确无残留**（已用跨小时边界 3 行算例验证）。`toStartOfHour` 桶**只影响索引剪枝粒度（小时级）、不影响正确性**（读非热路径、可接受，D9）。**否决**「游标改 `(toStartOfHour(ts), trace_id)`」：那样桶内只比 trace_id、丢子小时序 → **反而漏行残留**（这是 grok 建议改法的真陷阱，故不采纳）。
- **前提**：`(ts, trace_id)` 须为**全序**（trace_id 在 org 内唯一）；`get_record` 用 `LIMIT 1`（trace_id 唯一假设，重复则取最新 ts）。
- 否决 `LIMIT/OFFSET`：大 OFFSET 在 CH 上昂贵且并发写下不稳定（漏/重）。keyset 稳定、无残留（对齐 ADR 0003 GDPR `list_prefix` 的「分页无残留」纪律）。
- `RecordPage { rows: Vec<RecordMeta>, next_cursor: Option<Cursor> }`；`next_cursor=None` 即末页。
- **测试钉死（AC3 强化）**：env-gated CH 测试须覆盖**跨小时边界**翻页 + **同 ts 不同 trace_id** ties，断言翻页拼接 = 原始写入集（无重无漏）。

### D4 · 租户细粒度隔离 = **org 硬不变量 + team/project 作「可收窄的强制谓词」**（红线 §6.7 的读侧落地）

读取层提供**机制**（可下钻到 team/project 的范围读），策略（谁可跨部门读）归上层（决策③）+ RBAC：

- **org 级**：硬不变量，永远强制（D2）。
- **team/project 级**：`RecordQuery` 含 `team_id: Option`、`project_id: Option`、`virtual_key_id: Option`。当调用方传入时，**作额外强制谓词 AND 进 WHERE**（param 绑定）；读取层**只会收窄、绝不悄悄放宽**。
- **四维归因全暴露**：每行返回 org/team/project/vkey 归因（满足红线 §6.7「F9.1 检索按四维归因与过滤」）。
- **P5.1 enforcement 边界（诚实）**：现 admin token 是 **org 级**（ADR 0009 三角色不绑 team/project）。P5.1 一个 auditor token 读 `GET /admin/retention/{org}` 看到的是**整 org**。「跨部门用户访问阻断」（红线 §6.7 防 HR/法务横向泄露）由**上层 Artes/FFLOWork 的用户级范围 + 审计**承担——读取层把 team/project 收窄做成**纯加法**（传 restriction 即生效），不是重架构。**细粒度身份绑定（team/project-scoped token）列为 GA 前向项**（§6 决策结论②，用户拍板留 GA）。

### D5 · 受控读取 = **挂 ADR 0009 三级 RBAC + 落审计**，元数据读=auditor，内容回放=auditor 但**强制逐次审计**

读敏感语料本身是受控动作（p5 PRD F9.1.5 / 红线 §6.5）。复用既有 `route_layer` 分 tier 子 Router（ADR 0009 D5）：

| 端点 | 动作 | 所需角色 | 审计 |
|---|---|---|---|
| `GET /admin/retention/{org}` | 多维检索（元数据，含 S3 key 引用，**无内容体**） | **auditor**（最低，对齐 usage/audit 只读） | **必记**（用户拍板③）`action=retention.search` |
| `GET /admin/retention/{org}/{trace}` | 单 trace 元数据 | **auditor** | **必记** `action=retention.get` |
| `GET /admin/retention/{org}/{trace}/replay` | 回放 req/resp/thinking（**实际脱敏内容**） | **auditor**（取证/合规是 auditor 本职，ADR 0003「留存=取证/回放」）+ **强制逐次落审计** | **必记**（actor + org + trace + 时间，落 P2b.5 PG `audit_log`） |

- **读=只读** → 语义归 auditor（最小权限）。内容回放虽最敏感，但属取证/合规（auditor 域），故同 tier、**每次访问强制审计**。**用户拍板③后元数据检索也落审计**（search/get/replay 三端点全记），追溯谁查过哪些租户语料。
- **强删除仍仅 superadmin**（GDPR `DELETE`，不变）。
- ✅ **用户拍板（2026-06-09）**：内容回放 = **auditor + 强制审计**（不上提 operator/forensic）；**元数据检索（search/get）也落审计**（比初稿默认更严，见 §6 决策结论）。
- **审计精确化（grok P2，必守）**：现 `audit_retention_read` **方法不存在**、且现有 `audit_admin_action`（`admin.rs`）是 **org_id 常为 None 的全局风格** → 回放审计须**新增 org-scoped 写**（内联 `OrgScope::record_audit` 或新 helper），调用点在**成功取到 `ReplayBundle` 之后、返回之前**；`action=retention.replay`、`target=retention:{org}/{trace}`、`actor=admin:{role}`（角色后缀对齐 `admin.rs` 既有 `admin:auditor` 模式 + ADR 0009）。**更严选项（推荐留意）**：审计「访问尝试」（在存在性短路**之前**记一次），使 404 也留痕，对齐本项目 GDPR「先留痕」教训——但最低要求是**成功披露内容必记**。
- **取证读 vs 挖掘 opt-in 边界（澄清，避免误把档位当授权）**：F9.1 读端点是**取证/合规读**（留存系统本职，ADR 0003），由 **RBAC + 审计**门控，**不**额外要求 P5 挖掘 opt-in；红线 §6.2「显式 opt-in」真正门控的是 **F9.2/F9.3 的挖掘/衍生物消费方**（导出建知识、建缓存、再校准）——它们才是「P5 各能力」。即：能取证读 ≠ 可被挖掘。挖掘 opt-in 在衍生层强制（D7 D-OPTIN）。若某租户连取证读也要禁，可叠加 per-org P5 读开关（开放项，见 spec §9）。

### D6 · admin 端点装配 = **auditor-tier 子 Router 加三条 GET（含一条 replay 强制审计）**

`app.rs` 现有 `admin_auditor_routes`（audit/usage/logs/cost/models/orgs，挂 `require_auditor`）。P5.1 在此 tier 加：

```rust
// admin_auditor_routes 内追加：
.route("/admin/retention/{org}", get(admin::search_retention))
.route("/admin/retention/{org}/{trace}", get(admin::get_retention_record))
.route("/admin/retention/{org}/{trace}/replay", get(admin::replay_retention))
```

- 与现 superadmin-tier 的 `DELETE /admin/retention/{org}[/{trace}]` **路径前缀共存、方法+tier 区分**（GET=auditor 读 / DELETE=superadmin 删）。
- handler 复用 `state.retention_reader()`（新 getter，对偶 `state.retention()`）；`replay_retention` 内成功路径显式 org-scoped 审计（见 D5，落 PG `audit_log`）。
- AppState 装配：`Inner` 加 `retention_reader: Option<Arc<dyn RetentionReader>>`，`bootstrap` 在配了 CH 时构造（**与写侧 sink 同源 CH/S3 Arc**，省一份连接）；未配 → `None` → 端点返 **503（`NotEnabled`，功能未启用）**，fail-soft 不致启动失败（仿 ADR 0003 D8 旁路装配）；**trace 不存在 → 404（`NotFound`）**（状态码一致：503=未启用 / 404=不存在 / 401=无 token / 403=角色不足）。

### D7 · 衍生物存储治理（P5.2 前向契约，本 ADR **必交付**）= **四条不变量，绑定一切「内容承载型衍生物」**

P5.2a/b 会产出衍生物。先按"是否承载可还原的个体内容"分两类，治理强度不同：

| 衍生物 | 类型 | 内容承载 | 存储归宿 |
|---|---|---|---|
| **再校准产物**（F9.3.1：类别质心 / 阈值） | 聚合量（embedding 均值，不可还原个体） | **否**（聚合） | 回灌 ADR 0007 `SemanticPolicy` config（config-only，复用 D9 of 0007）；记 provenance=trace 窗口 + 计算时间戳 |
| **去重/冗余报告**（F9.3.2） | 分析输出（建议，不自动改写） | **取决于是否含摘录**：默认只引 trace_id + 聚合统计 → 否；若含原文摘录 → 是 | 临时产物；含摘录则按内容承载型治理 |
| **语义缓存条目**（F9.3.3：embedding→缓存响应） | 缓存的响应 = 派生自具体源交互 | **是** | **存储介质 + 正确性边界留 P5.2b spike+ADR（D8）**；但治理不变量现在定 |
| **知识抽取产物**（F9.2） | FFLOCore侧只导出原料 + provenance，**知识本体存上层 Artes**（决策③） | FFLOCore侧 N/A（不存知识，只供 API） | FFLOCore不建知识库存储；导出带四维归因 + 源指针供上层级联 |

**四条治理不变量（任一内容承载型衍生物必守，违背即阻断）**：

- **D-TTL（防衍生物比源活更久）**：每个内容承载型衍生物带源 provenance（org_id + 源 trace_id(s)）+ TTL **≤ 源 trace 的留存 TTL**（ADR 0003 默认 90 天，可调）。衍生物**永不**比其源活更久。
- **D-CASCADE（GDPR 级联到衍生物，红线 §6.4）**：删源（trace/租户）级联失效所有内容承载型衍生物——复用 ADR 0003 D6 范式（按 provenance 谓词删）。**聚合型**（质心）：租户级删 → 失效/重算；trace 级删 → **不强制重算**（聚合不暴露个体内容、de minimis，文档化）。
- **D-ISOLATION（红线 §6.7）**：衍生物带四维归因，默认尊重 team/project 边界；跨部门复用须上层显式策略 + 审计。
- **D-OPTIN（红线 §6.2）**：衍生物只对显式 opt-in 的租户产出；未 opt-in = 只留存不挖掘。

### D8 · 语义缓存正确性边界 + 热路径延迟 = **本 ADR 不决定实现，列 spike 门禁 + 不可谈判护栏（P5.2b 专属 spike+ADR）**

这是 P5 最硬开放问题（p5 PRD §10.1）：缓存 LLM 结果受上下文/工具/时效/非确定性影响，有**答错风险**；且响应路径做相似度匹配会引入**热路径延迟**（与 F9.1 读取层**正交**——读取层是 admin/离线路径、延迟宽松；语义缓存在**热路径**、延迟敏感）。

- 本 ADR **明确不决定**：存储介质（进程内 LRU vs CH/PG/Redis vs 外部向量库——后者须 ADR 评估）、相似度阈值、过期策略、缓存键设计。**这些必须先 spike**。
- 本 ADR **现在锁死护栏**（任何 P5.2b 设计必满足，源自 p5 PRD §10）：
  1. **shadow 优先**：先 shadow（算命中但仍走上游、对比答案）观察真实命中率与正确性，再 per-org 灰度 live（仿 ADR 0007 D5）。
  2. **极保守白名单**：仅**明确安全的只读类目**可缓存；默认全关、可全局 kill-switch。
  3. **上线前必 spike**：热路径延迟（相似度匹配开销）+ 缓存键设计 + 正确性 eval（基线/阈值/golden/统计显著性，p5 PRD §8）达标才 live。
  4. **净降本度量**：命中收益须减去 embedding/缓存自身开销（毛/净双栏，红线外的 ROI 诚实，F9.3.4）。
  5. **D7 四不变量**：缓存条目是内容承载型 → TTL≤源 + 级联 + 隔离 + opt-in。
- 产出：P5.2b 开工前交付 `docs/superpowers/specs/...semantic-cache-spike.md` + ADR 00XX（语义缓存正确性边界）。

### D9 · F9.1 读取层**不在热路径** = 延迟预算宽松，复用 CH OLAP 本职

读取/检索/回放是 admin/离线路径（取证、抽取批、降本分析），**非**用户推理热路径。CH 是 OLAP 引擎、检索是其本职；S3 回放是 per-object GET。故 F9.1 无热路径延迟红线（与 D8 语义缓存的热路径敏感**严格区分**）。读取层的 AC 是**正确性 + 隔离 + 无残留 + 审计**，非延迟 spike。

---

## 3. 备选与权衡（Alternatives Considered）

| 维度 | 备选 | 否决/不选理由 |
|---|---|---|
| 读取层落点 | **新建独立 read crate** | 与写/删共用 CH/S3 客户端 + 模型 + 脱敏装配，分 crate 徒增重复与依赖图；落 `fflocore-retention` 零边界破坏（D1） |
| 读取 API 语义 | **直接暴露 `query_with_params` 给 gateway** | 破封装：gateway 须自拼 SQL + 自管 org 谓词 + 自防注入 → org 隔离易漏；高层 trait 把隔离/分页/脱敏标注收口（D2） |
| 分页 | **LIMIT/OFFSET** | 大 OFFSET 在 CH 昂贵 + 并发写下漏/重；keyset 稳定无残留（D3） |
| 隔离粒度 | **读取层硬编码 team/project token 绑定** | 现 admin token 是 org 级（ADR 0009）；硬绑需新身份模型（GA）。读取层做成「可收窄强制谓词」+ 上层 enforce，纯加法演进（D4） |
| 内容回放 tier | **superadmin** | superadmin 是不可逆强权（GDPR 删）；回放是只读取证、属 auditor 域；上提到 superadmin 违最小权限（D5） |
| 内容回放审计 | **不记**（同 usage 读） | 内容回放暴露实际脱敏 prompt/响应、敏感度远高于 token 计数；强制逐次审计是合规留痕刚需（D5、红线 §6.5） |
| 衍生物 TTL | **独立 TTL（可比源长）** | 直接制造「衍生物比源活更久」合规黑洞（p5 PRD §10.2 警示）；TTL≤源是硬不变量（D7 D-TTL） |
| 再校准产物存储 | **新建 CH/PG 表** | 质心/阈值本质是路由 config（ADR 0007 D9 config-only）；回灌 config 零新存储（D7） |
| 语义缓存 | **本 ADR 直接定实现** | 正确性边界 + 热路径延迟是 P5 最硬问题、未 spike 不能定（盲定 = 答错风险/延迟风险上热路径）；列 spike 门禁（D8） |
| 知识抽取存储 | **FFLOCore自建知识库存储** | 违决策③（知识库 UX/存储归上层 Artes）；FFLOCore只导出原料 + provenance 供 API（D7） |

---

## 4. 后果（Consequences）

**正面**
- 依赖边际成本近零：读取复用在树 CH/S3 客户端、`serde_json`、admin-auth/RBAC、审计、OrgScope 范式；**零新增传递 crate**（语义缓存若需新存储另走 D8 spike+ADR）。
- 边界守住：读取层落 `fflocore-retention`（零-TZ），不链接 TZ。
- 填补「只写不读」缺口：留存语料终于有受控读取出口（取证/复盘/抽取/降本分析的共同地基）。
- 隔离纪律一致：读侧 org 强制谓词对偶删侧、keyset 无残留对偶 `list_prefix`、内容读强制审计、衍生物四不变量——隐私红线（§6）有工程落点。
- auditor 角色"落地"：ADR 0009 预留的 auditor 终于有内容读对象（接 PR#50 audit 读后第二个 auditor 用途）。
- 衍生物治理前置：P5.2 实现前契约已定，杜绝「衍生物比源活更久」黑洞。

**成本/负面（须纳入开发清单）**
- 回放脱敏标注是**横幅级非逐字段**（留存未存红action diff，D2 诚实边界）；逐字段需写侧增存红action 来源，列后续增强。
- P5.1 enforcement 是 **org 级**（team/project 收窄是机制、身份绑定留 GA，D4）；红线 §6.7 的「跨部门用户阻断」此阶段靠上层 + 审计，须在 spec/pilot-readiness 标清。**另**：admin token 是 **org-agnostic**（全局角色、不绑租户）——一个 auditor 可经 path `{org}` 读**任意** org（与既有 `GET /admin/audit|usage/{org}` 同信任模型，对内单企业平台 admin 全租户可见=设计如此），故内容回放强制审计是该信任模型下的留痕兜底。
- 语义缓存（最高诉求之一）**被 D8 推迟到 spike**：P5.2b 启动前多一道 spike+ADR，节奏拉长——但这是正确性/延迟正确取舍，不可省。
- CH 检索读放大：大租户多维检索须靠 `ORDER BY` 主索引 + keyset；超大窗口检索延迟须实测（非热路径、可接受，D9）。
- 读侧触库测试新增 env-gated 集（CH+MinIO 往返），本地门禁多一类（CI 离线不受影响）。

---

## 5. 落地清单（P5.1 开工即按此 → 见 [`superpowers/specs/2026-06-09-p5-1-data-asset-read-layer-design.md`](../superpowers/specs/2026-06-09-p5-1-data-asset-read-layer-design.md)）

1. **`fflocore-retention::reader`**：`RetentionReader` trait（返 Result）+ `DbRetentionReader`（共享 CH/S3 Arc）+ 中立 `RecordMeta`/`RecordQuery`/`RecordPage`/`Cursor`/`ReplayBundle`；`get_record`（LIMIT 1）/`search`（keyset）/`replay`；**所有 SQL org_id 强制谓词** + team/project/vkey/时间/model/provider 可选收窄；`FORMAT JSON` typed 解析**带 `SETTINGS output_format_json_quote_64bit_integers=0, output_format_json_quote_decimals=1`**（D2 护栏）。**同步更新 `lib.rs`**：追加 `pub mod reader;` + `pub use` 导出中立类型（grok P2，`fflocore-retention/src/lib.rs` 有逐 task 增量声明纪律，漏改则 cargo check 红）。env-gated CH+MinIO 往返测试**含大数值/Decimal/NULL cost**（D2 钉死）。
2. **隔离 + 分页负测（D3/D5 钉死）**：跨 org 读全拒（结构上 org 谓词不可缺）；传 team/project restriction 即收窄；keyset 分页无残留——**含跨小时边界 + 同 ts 不同 trace_id ties**（D3 强化，仿 GDPR 测试）。
3. **AppState 装配**：`retention_reader: Option<Arc<dyn RetentionReader>>` + `bootstrap`（与写侧同源 CH/S3 Arc）+ `retention_reader()` getter + `#[cfg(test)] with_…` 注入。
4. **admin GET 端点**：auditor-tier 子 Router 加三条（search/get/replay）；**三端点全部** org-scoped 落 P2b.5 审计（用户拍板③，`retention.search`/`.get`/`.replay`，须新增 org-scoped 写 helper，见 D5）；未配 CH → 503 `NotEnabled` / trace 缺 → 404 fail-soft；handler error 走既有 `AdminError`。
5. **隐私 enforcement**：opt-in gate（仅 opt-in 租户可被读取挖掘，复用留存档位/per-org 开关范式）；replay 返回脱敏态 + 档位/策略横幅标注。
6. **可测 AC 框架（spec 定义）**：读取层 = 正确性/隔离/无残留/审计（确定性触库测试，**非** eval/golden——后者属 F9.3 降本质量，留 P5.2b）。
7. **衍生物治理契约写入 spec**：P5.2a/b 实现须引用 D7 四不变量 + D8 语义缓存 spike 门禁。
8. **全程**：`cargo fmt -p fflocore-retention` scoped、`clippy --all-targets -D warnings`、`cargo deny check`（若新增直接依赖）；commit per-task；CI 离线绿。

---

## 6. 决策结论（2026-06-09 用户拍板）

1. **内容回放 RBAC tier = auditor + 强制逐次审计**（不上提 operator / forensic）。取证/合规是 auditor 本职，每次内容披露强制落 PG 审计留痕已足（D5）。
2. **team/project-scoped 身份 = 否，留 GA**。P5.1 做 **org 级 enforcement**；team/project 收窄做成纯机制（传 restriction 即生效）；身份绑定（需新身份模型 / DB / token 体系）留 GA。红线 §6.7「跨部门用户阻断」此阶段靠上层 Artes/FFLOWork + 审计（D4，须在 `pilot-readiness` 标清边界）。
3. **元数据检索也落审计**（比初稿默认更严）。`search`（`retention.search`）/`get`（`retention.get`）/`replay`（`retention.replay`）**三端点全部** org-scoped 落 PG `audit_log`，可追溯谁查过哪些租户的语料（含内容回放）。代价=审计写量增，对内合规可接受。

> 三决策已回填 D5 表（审计列全标必记）+ 落地清单。状态 Proposed → **Accepted**。

---

## 相关文档

| 文档 | 关系 |
|---|---|
| [`p5-data-asset-prd.md`](../p5-data-asset-prd.md) | 本 ADR 落实其 §10.2（衍生物 ADR 必交付）+ §6（八红线）+ §7（P5.1 读取层） |
| [`PRD.md`](../PRD.md) | 模块⑨ 数据资产化（本 ADR 的上游需求） |
| [`adr/0003-retention-stack-clickhouse-s3.md`](0003-retention-stack-clickhouse-s3.md) | 写/删侧 = P5 原料来源；本 ADR 是其读侧对偶（复用 CH/S3 客户端 + 模型 + GDPR 范式） |
| [`adr/0007-routing-engine-in-process.md`](0007-routing-engine-in-process.md) | F9.3 再校准回灌 `SemanticPolicy`（config-only）；语义缓存复用 `Embedder` |
| [`adr/0009-admin-rbac-role-model.md`](0009-admin-rbac-role-model.md) | 读取受控访问挂三级 RBAC（auditor 读 / superadmin 删）；本 ADR 给 auditor 内容读对象 |
| [`superpowers/specs/2026-06-09-p5-1-data-asset-read-layer-design.md`](../superpowers/specs/2026-06-09-p5-1-data-asset-read-layer-design.md) | 本 ADR 的逐 task 实现设计 spec |

---

*ADR 0016｜v0.3｜2026-06-09｜FFLO·百工 FFLOCore · P5 数据资产读取层 + 衍生物存储治理（**Accepted** — 用户拍板 §6 三决策；已过 Claude 自审 + grok 三方复核）*
