# ADR 0011 — P5.2a 知识抽取底座（导出 / opt-in / 机械启发式 / provenance 契约）

> 版本：v0.2（Proposed，待评审）｜2026-06-09（v0.1 同日）
> v0.2 变更（吸收 Claude 自审 + grok 三方复核，无 P0）：① D4 加**取证读绕行诚实边界**（P5.1 search 可无 opt-in 捞同款元数据 → opt-in 门控的是「挖掘意图 + provenance 契约」非元数据可见性，硬 enforcement 需 gate 取证读=违 ADR 0016 D5，列开放/pilot-readiness）；② D2/D7 envelope 加 **`source_retention_ttl_days`**（D-TTL 锚点自洽，留存 DDL `INTERVAL 90 DAY` 常量，免上层 TTL 漂移）；③ D7 加 **D-CASCADE 最低集成要求**（上层须轮询/再校验 provenance，删源事件订阅留 GA）；④ D3 加 `MAX_EXCLUDE_REASONS` 界 + output_tokens 非空澄清；⑤ D5 审计 `target` 回显 **filter 指纹**（批量挖掘留痕完整）；⑥ D8 未 opt-in 加**专属错误码** `mining_not_opted_in`（与 RBAC 403 区分）。
> 范围：P5 数据资产化（[`PRD.md`](../PRD.md) 模块⑨ / [`p5-data-asset-prd.md`](../p5-data-asset-prd.md)）的 **P5.2a 知识抽取底座**（F9.2）工程依据。建在 [`ADR 0016`](0016-p5-data-asset-read-layer-and-derivative-governance.md) 读取层之上，落实其 **D7 衍生物治理**与 **D5 取证读 vs 挖掘 opt-in 边界**。
> 决策者：J（用户，2026-06-09 拍两项 P5.2a 设计决策：①导出载荷 = **指针式**轻量；②交付节奏 = **设计先行**纯文档 PR）。提案：本文。承接 ADR 0001/0003/0016「已在树即低成本 + 零-TZ 边界」方法论。
> 关联：[`0016-p5-data-asset-read-layer-and-derivative-governance.md`](0016-p5-data-asset-read-layer-and-derivative-governance.md)（读取层 + 衍生物四不变量，本 ADR 的直接上游）、[`0003-retention-stack-clickhouse-s3.md`](0003-retention-stack-clickhouse-s3.md)（`inference_records` + CH/S3 客户端 = 原料）、[`0009-admin-rbac-role-model.md`](0009-admin-rbac-role-model.md)（导出挂 auditor tier）。

---

## 1. 背景（Context）

P5.1（ADR 0016，并入 main `3e4c911`）补齐了留存语料的**读取 / 检索 / 回放**（`fflocore-retention::reader`：`get_record`/`search`/`replay`，org 强制隔离 + keyset 分页 + 内容回放强制审计）。这是「取证 / 合规读」——auditor 经 RBAC + 审计读任意已留存 trace，是留存系统本职（ADR 0003）。

P5.2a 要在读取层之上建**知识抽取底座**（p5 PRD F9.2）。据立项决策③（**FFLOCore只做数据底座**），FFLOCore侧**只做最小底座**：

- **原始记录导出**（批量、分页、续传）+ **provenance**（四维归因 + 源指针）+ **可选机械启发式过滤**（剔失败调用 / 低 token 等，**纯机械、不做「高质量」语义判断**）。
- 经**稳定、版本化契约**供上层 **Artes / FFLOWork** 消费——上层做 LLM 抽取 / 质量判断 / 结构化 schema，并按 provenance 接 **D7 衍生物治理**（级联删 / TTL）。
- FFLOCore**不存**知识本体、不建知识库前台（决策③）。

P5.2a 与 P5.1 的关键差异（**本 ADR 的核心张力**）：P5.1 读端点是**取证读**（RBAC + 审计门控，**不**要求挖掘授权）；P5.2a 导出是**挖掘动作**（ADR 0016 D5：「F9.2/F9.3 才是 P5 各能力 → 须显式 opt-in」）。故导出在取证读之上**额外**挂 **D-OPTIN 挖掘授权门**（红线 §6.2，「留了存 ≠ 授权挖掘」）。

### 1.1 已锁定约束（沿用 P3/P5.1 硬纪律）

- **零-TZ 边界**：导出落既有 `fflocore-retention`（kernel-free crate），**不**链接任何 `tensorzero*`。
- **零新增传递 crate 为目标**：复用在树 `reqwest`/`serde_json`/`async-trait`（CH 客户端已用）+ P5.1 reader 的 SQL 构造 / 数值护栏 / keyset / `RecordMeta`。不引向量库 / ORM。
- **CI 离线绿**：导出触库测试 env-gated（仿 P5.1 reader 集成测试），默认 `cargo test` 零触库。
- **承重接缝复用**：导出复用 ADR 0016 reader 的 `build_search_sql` 谓词逻辑（org 强制 + 可选收窄 + keyset + 数值护栏）+ `RecordMeta`/`Cursor`/`RecordPage`/`parse_record_page`；opt-in 机制仿 ADR 0003 `RetentionTierPolicy`（per-org TOML override）；受控访问复用 P2b.5 admin-auth + ADR 0009 auditor tier + P5.1 `audit_retention_read`；衍生物治理引 ADR 0016 D7。

### 1.2 P5.0/P5.1 现状对 P5.2a 的含义

| 维度 | 现状（P5.1 后） | 对 P5.2a 的含义 |
|---|---|---|
| **读底座** | `RetentionReader` 三态就位；`build_search_sql`（org 强制 + 可选收窄 + keyset + 数值护栏）+ `parse_record_page` 为 `pub(crate)` 纯函数 | 导出 = 在 search 谓词上 **AND 机械启发式谓词** + 包 provenance envelope；复用 SQL 构造，**不重写隔离 / 注入安全 / keyset** |
| **隔离** | 读侧 org 强制谓词 + team/project 可选收窄已钉死 | 导出**继承**同一隔离（org 不可缺、可收窄），零额外隔离工作 |
| **opt-in** | P5.1 取证读靠 RBAC + 审计，**无显式挖掘 opt-in**（off 档租户无行=空读） | P5.2a **首次落地 D-OPTIN**：per-org 挖掘 opt-in policy，gate 导出端点（与留存档位解耦） |
| **衍生物** | ADR 0016 D7 四不变量已定（前向契约，P5.1 未实现衍生物） | FFLOCore导出**不存**衍生物（决策③）；envelope 强制 provenance 供**上层** Artes 接 D7（级联删 / TTL） |

---

## 2. 决策（Decision）

### D1 · 导出落点 = **`fflocore-retention` 新增 `extract` 模块（`ExtractionExporter` trait + `DbExtractionExporter`）** 〔零新 crate〕

导出是 reader 的「挖掘视角」对偶，落在同一 crate 最低成本：

- 新 `crates/fflocore-retention/src/extract.rs`：`ExtractionExporter` trait（**返 `Result`**，archetype B——导出须把错误浮到调用方，对偶 `RetentionReader`/`RetentionEraser`）。
- `DbExtractionExporter { ch: Arc<ClickHouseClient> }`——**只需 CH**（导出是指针式 = 元数据 + 源指针，**无 S3 内容取回**，D2）；与 reader/sink/gdpr 共享同一 `Arc<ClickHouseClient>`。
- **复用 reader SQL 构造**：把 reader 的「WHERE 谓词构造」（org 强制 + 可选收窄 + keyset）抽为 `pub(crate)` 共享 helper（`push_scope_predicates`），`build_search_sql`（reader）与 `build_export_sql`（extract）共用之 → **单一隔离 / 注入安全真源**，导出只在其上 `AND` 机械启发式谓词（D3）+ 同一 `ORDER BY/LIMIT/FORMAT JSON + 数值护栏`尾。
- **否决**新建独立 crate / 把导出塞进 gateway 自拼 SQL：前者徒增依赖图、后者破封装致 org 谓词易漏（同 ADR 0016 D1）。

### D2 · 导出载荷 = **指针式 envelope（元数据 + 四维归因 + 源指针），内容走既有 `replay`**（用户拍板①）

导出**不内联内容**（req/resp/thinking），只给**指针**：上层 Artes 据指针对**选中**的 trace 调既有 `GET …/{trace}/replay` 拉脱敏内容，或直读 S3 key。

```rust
/// 导出一页（版本化契约；复用 P5.1 RecordMeta / Cursor）。
#[derive(serde::Serialize)]
pub struct ExportPage {
    /// 版本化契约标识（上层据此适配；breaking 改版即升）。
    pub schema_version: String,        // "p5.2a.v1"
    /// D-TTL 锚点（grok P1）：源留存 TTL（天）= CH `inference_records` DDL `INTERVAL 90 DAY` 常量。
    /// 上层据此算 `衍生 expiry ≤ ts + source_retention_ttl_days`，免自行推导致与FFLOCore档位漂移。
    pub source_retention_ttl_days: u32,    // 90（DDL 常量，exposed as RETENTION_TTL_DAYS）
    /// 回显本页**实际应用**的机械启发式（可复现 / 可审计；含「未过滤」= 全 None/空）。
    pub applied_filter: HeuristicFilter,
    /// 每行 = RecordMeta：四维归因(org/team/project/vkey) + 源指针(trace_id, req/resp/thinking_s3_key)
    /// + ts(推 TTL) + retention_tier(full 才有内容可 replay)。**provenance 即这些既有字段**，零新结构。
    pub rows: Vec<RecordMeta>,
    /// keyset 续传（None = 末页）；复用 reader keyset，分页无残留。
    pub next_cursor: Option<Cursor>,
}
```

- **provenance = `RecordMeta` 既有字段**（org_id + team/project/vkey + trace_id + ts + retention_tier + 三 S3 key）+ **envelope `source_retention_ttl_days`**（grok P1）→ 上层据 `(org_id, trace_id)` 接 ADR 0016 **D-CASCADE**（删源级联失效衍生知识）、据 `ts + source_retention_ttl_days` 接 **D-TTL**（衍生 expiry ≤ 源 expiry，自洽无漂移）。**不造冗余 Provenance 结构**（薄切）。
- **版本化**（F9.2.2 契约稳定）：`schema_version="p5.2a.v1"` 显式入响应；字段增量 = 兼容、改名 / 删字段 = 升版。
- **否决内容内联**：每页 N 条 → N 次 S3 取对象，热点是 S3 扇出 + 单页延迟，且与「最小底座」张力大（用户拍板①）。内容按需经 `replay` 拉，分摊且复用既有强制审计。

### D3 · 机械启发式过滤 = **SQL-pushed 谓词（min_output_tokens / exclude_finish_reasons），纯机械、可配、默认无过滤、应用项回显**

```rust
/// 机械启发式过滤（**纯机械**：只看 token 数 / finish_reason，**无任何语义「高质量」判断**——后者归上层 Artes）。
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct HeuristicFilter {
    /// 剔「低 token」：仅留 output_tokens ≥ 阈值（None = 不限）。
    pub min_output_tokens: Option<u64>,
    /// 剔「失败调用」：排除这些 finish_reason（如 ["error","content_filter"]；空 = 不排除）。
    pub exclude_finish_reasons: Vec<String>,
}
```

- **SQL 下推（非 Rust 后过滤，必守正确性）**：启发式作 `AND output_tokens >= {min_out:UInt64}` / `AND finish_reason != {exf0:String} …` **进 WHERE**，与 keyset 同层 → 翻页**正确无残留**。**绝不**在 Rust 侧 post-filter（会致单页行数不定、keyset 游标错位、漏/重）。`output_tokens` 是 **UInt64 非空**（DDL，失败调用=0）→ `min_output_tokens≥1` 即剔零输出失败，无 NULL 歧义。
- **`exclude_finish_reasons` 有界（grok P2）**：`MAX_EXCLUDE_REASONS=16` 上限，handler 超限拒载（防谓词链膨胀）。
- **filter 须分页周期内恒定（grok P2）**：keyset 游标只在固定 filter 下有效；翻页中途改 `min_output_tokens`/`exclude_finish_reasons` → 旧游标在新 filter 下可漏/重。契约：**一次导出（含续传）周期内 filter 不变**（spec §8 写明，上层须遵守）。
- **值经 param 绑定**（注入安全，沿用 reader 范式）：阈值 / 排除值虽来自可信调用方，仍走 `param_<k>`，SQL 模板只含字面列名。
- **默认无过滤**（诚实，无静默丢）：`HeuristicFilter::default()` = 全空 → 导出 = opt-in 租户全集（等价 search 但带 opt-in 门 + envelope）。调用方按需经 query 参数开启过滤；**本页实际应用的 filter 回显**在 `applied_filter`（含「未过滤」）→ 可复现、可审计、无「悄悄剔了行」黑箱。
- **纯机械红线**（决策③）：底座**只**提供 token / finish_reason 机械过滤。**任何**「高质量 / 有用 / 可复用」语义判断、LLM-as-judge、结构化 schema 抽取**归上层 Artes**——FFLOCore守「中立底座」，不越界做知识工程。

### D4 · D-OPTIN 挖掘授权 = **per-org 挖掘 opt-in policy（仿留存档位 TOML override），与留存档位解耦**

ADR 0016 D5 钉死「取证读 ≠ 可被挖掘」：导出是挖掘动作，须**显式 opt-in**（红线 §6.2）。

- 新 `MiningOptInPolicy`（`fflocore-retention`，仿 `RetentionTierPolicy`）：opt-in org 集合，`is_opted_in(org) -> bool`，**默认 false**（P5 各能力默认关）。
- 新 config seed `MiningOptInSeed { org_id }`（`fflocore-config::policy`，仿 `RetentionTierSeed`）+ loader `load_mining_optin(path) -> Result<Vec<…>, String>`（fail-fast，仿 `load_retention_tiers`）；env `FFLOCORE_P5_MINING_OPTIN`（TOML 文件路径，未配 = 空集 = 全租户未 opt-in）。
- **与留存档位解耦**（关键，D5）：opt-in 是**独立开关**，**不**复用 `retention_tier=full` 作授权信号。一租户可 `full` 留存但**未** opt-in 挖掘 → 留存了、但不授权 P5 导出。`full` 档只决定「有没有内容可 replay」，opt-in 决定「准不准被挖掘导出」。
- **gate 落 gateway handler（非 exporter）**：opt-in 检查 + 审计在导出 handler，`exporter` 保持纯数据访问（中立 crate，不知 opt-in）——对齐 P5.1 reader（隔离 / 审计在 handler，reader 纯查询）。
- **enforcement 边界（诚实，承 ADR 0016 D4）**：opt-in 是 **org 级**（admin token 也 org-agnostic）；team/project 级挖掘授权留 GA。P5.2a opt-in 一开 = 该 org 全部已留存语料可被导出（受 D3 机械过滤 + 上层策略收窄）。
- **⚠️ 取证读绕行诚实边界（grok P1，必须 pilot-readiness 标清）**：P5.1 `GET /admin/retention/{org}`（search，**取证读**，ADR 0016 D5）**无 opt-in 门**即可批量分页捞同款 `RecordMeta`（含 S3 指针）。故 opt-in 门控的**不是元数据可见性**（auditor 经 search 本就能读=既有合规能力），而是「**挖掘意图标注 + provenance 契约交付 + 审计 action 语义**」——导出是唯一交付版本化 provenance envelope（供上层接 D7 级联/TTL）+ 落 `retention.export` 审计的出口。**硬 enforcement**（阻止 auditor 用 search 复刻导出）须 gate **取证读**本身=**违 ADR 0016 D5**（取证/合规读是 auditor 本职、RBAC+审计门控、不要求挖掘授权），超出 P5.2a 薄切。故本边界**文档化为诚实约束**（§6 开放①），不在本期硬堵；若企业合规要求硬隔离取证读与挖掘，另议 search 限流/同 gate（GA）。

### D5 · 受控访问 = **auditor tier + 强制逐次审计（`retention.export`），含 403/503 先留痕**

导出是批量挖掘读，敏感度对齐 search（元数据 + 指针，**无内容体**）但**多一道挖掘语义** → auditor tier（最小权限，对齐 P5.1 search/get）+ **强制审计**：

| 端点 | 动作 | 所需角色 | opt-in 门 | 审计 |
|---|---|---|---|---|
| `GET /admin/retention/{org}/export` | 批量导出（元数据 + provenance + 机械过滤，**无内容体**） | **auditor** | **是**（D4） | **必记** `action=retention.export`（含 403 未授权 / 503 未配 **先留痕**） |

- **审计回显 filter 指纹（grok P2，批量挖掘留痕完整）**：`target=retention:{org}` 后缀 **filter 指纹**（收窄维 + 机械过滤 + limit + cursor，如 `retention:{org}?team=hr&min_out=50&excl=error&limit=500`），使审计可答「谁导出了**哪个切片**」——批量挖掘比单次 search 更需精确留痕；result 反映成功 / 403 / 503；对齐 P5.1「全落审计」+「未配也先留痕」纪律。
- **403 vs 503 也审计**（先留痕）：未 opt-in（403）/ 未配 CH（503）均在短路前 / 后落一次审计 → 「谁试图导出未授权 / 未配租户」可追溯。

### D6 · 端点装配 = **auditor 子 Router 加 `GET /admin/retention/{org}/export`**（matchit 静态优先，与 `{trace}` 共存）

`app.rs` `admin_auditor_routes` 内追加：

```rust
.route("/admin/retention/{org}/export", get(admin::export_retention))
```

- 与 P5.1 三 GET（`/{org}`、`/{org}/{trace}`、`/{org}/{trace}/replay`）+ superadmin `DELETE` **路径前缀共存**。matchit 0.8（axum 0.8.9）**静态段优先于 param**：第三段字面 `export` → 命中 `export` handler；任意 trace_id → 命中 `{trace}` handler（trace_id 是 UUID / request-id，不会是字面 `export`）。**AC 验证**路由解析（`export` 命中导出、任意 trace 命中 get），若 matchit 拒绝静态 / param 同级 sibling 则回退 `/admin/retention-export/{org}`。
- handler 复用 `state.extraction_exporter()`（新 getter，对偶 `state.retention_reader()`）+ `state.mining_optin()`（opt-in policy）；未配 CH → 503 `NotEnabled`、未 opt-in → 403 `Forbidden`，均 fail-soft 不致启动失败。

### D7 · 衍生物治理 = **FFLOCore侧导出不存衍生物（决策③）；envelope 强制 provenance 供上层接 ADR 0016 D7 四不变量**

P5.2a FFLOCore侧的「衍生物」边界（承 ADR 0016 D7 表「知识抽取产物」行）：

- **FFLOCore侧 N/A**：导出**不在FFLOCore存**任何知识 / 衍生物——知识本体（抽取产物 / 结构化 schema）存**上层 Artes**（决策③）。FFLOCore只**供原料 + provenance**。
- **跨产品契约（开放问题④）**：上层 Artes 消费导出时**必须**按 envelope 的 provenance（`org_id` + `trace_id` + 四维 + `ts`）落实 ADR 0016 **四不变量**——**D-TTL**（衍生 TTL ≤ 源 trace 留存 TTL）/ **D-CASCADE**（删源 → 级联失效衍生知识）/ **D-ISOLATION**（衍生带四维 + 尊重 team/project）/ **D-OPTIN**（仅 opt-in 租户产出，FFLOCore侧已在导出端点 enforce）。本 ADR 把此契约写明，供 P5.2a/上层对齐；FFLOCore侧的 enforcement 点是 **D-OPTIN（导出门，D4）** + **provenance 完整披露**（envelope）。
- **GDPR 级联对齐**：源 trace 经 `DELETE /admin/retention/{org}/{trace}`（ADR 0016 GDPR）删除后，FFLOCore侧导出自然不再返回该行；上层须据同一 `(org, trace)` 级联失效其衍生知识（上层责任，本契约约束）。
- **D-CASCADE 最低集成要求（grok P1，防僵尸衍生物）**：删源是FFLOCore侧单边动作、**无删源事件推送**给上层 → 上层 Artes 若不联动则留**僵尸衍生知识**（源已删、衍生仍在）。本契约定**最低要求**：上层须**周期性再校验** provenance——对已存衍生知识的 `(org, trace)` 重查FFLOCore（`get_record` 返 `None` = 源已删 → 失效该衍生物），或随其自身 GDPR 流程联动。**删源事件订阅/推送**（FFLOCore主动通知上层）= **GA 增强**（本期FFLOCore只提供「可再校验」的 `get_record` 出口，不主动推）。pilot-readiness 须标「衍生物级联依赖上层再校验、非FFLOCore推送」。

### D8 · 状态码 = **503（未配 CH）→ 403（未 opt-in）→ 200/502；空集 = 200 空页（非 404）**

检查序（均先 / 后落审计）：

1. `extraction_exporter()` = `None`（未配 CH）→ **503 `NotEnabled`**（无留存可导出）。
2. `mining_optin().is_opted_in(org)` = false → **403 `Forbidden`** + **专属错误码 `mining_not_opted_in`**（响应体 `code` 字段，grok P2）：与 401 无 token / 403 角色不足在自动化监控上**机器可辨**（不仅靠 message）；此 403 = **租户未 opt-in 挖掘**（非调用方权限不足）。
3. 导出查询失败 → **502 `BadGateway`**（已留痕）。
4. **空结果 = 200 空 `ExportPage`（`rows=[]`, `next_cursor=None`）**，**非 404**——导出是集合语义（对齐 search），空集是合法结果。

---

## 3. 备选与权衡（Alternatives Considered）

| 维度 | 备选 | 否决 / 不选理由 |
|---|---|---|
| 导出落点 | 新建独立 export crate | 与 reader 共用 CH 客户端 + SQL 构造 + `RecordMeta`，分 crate 徒增重复 / 依赖图（D1） |
| 导出载荷 | **内容内联**（每行带 req/resp/thinking） | 每页 N 次 S3 扇出 + 单页延迟 + 与「最小底座」张力；指针式复用既有 replay 拉内容（用户拍板①，D2） |
| 启发式过滤 | **Rust 侧 post-filter** | 破 keyset：单页行数不定 / 游标错位 / 漏重；须 SQL 下推与 keyset 同层（D3） |
| 启发式范围 | 在FFLOCore做「高质量」语义判断 / LLM-judge | 越「中立底座」、是知识工程 → 归上层 Artes（决策③）；FFLOCore只纯机械 token/finish_reason（D3） |
| 默认过滤 | 默认剔失败 / 低 token | 静默丢行违「无静默截断」诚实纪律；默认无过滤 + 调用方按需 + 回显 applied_filter（D3） |
| opt-in 信号 | **复用 `retention_tier=full` 作挖掘授权** | 违 ADR 0016 D5「留存 ≠ 授权挖掘」；档位决定「有无内容」、opt-in 决定「准不准挖掘」，须解耦（D4） |
| opt-in 落点 | gate 在 exporter 内 | 破 crate 中立（exporter 不应知授权）；gate 在 handler、exporter 纯查询（D4，对齐 P5.1 reader） |
| 知识存储 | FFLOCore自建知识库存储 | 违决策③（知识 UX / 存储归上层）；FFLOCore只导出原料 + provenance（D7） |
| 导出空集 | 404 NotFound | 导出是集合语义；空集是合法 200 空页（对齐 search，D8） |

---

## 4. 后果（Consequences）

**正面**
- 依赖边际成本近零：导出复用在树 CH 客户端 + reader SQL 构造 / 数值护栏 / keyset / `RecordMeta`/`parse_record_page` + admin-auth/RBAC/审计 + 留存档位 policy 范式；**零新增传递 crate**。
- 边界守住：导出落 `fflocore-retention`（零-TZ），不链接 TZ；exporter 纯数据访问、opt-in/审计在 handler（crate 中立）。
- **D-OPTIN 首次落地**：ADR 0016 红线 §6.2「显式 opt-in」从「前向契约」变「可执行机制」——挖掘授权与留存档位解耦、有 enforcement 点。
- 隔离 / 注入安全 / keyset **零重写**：导出 SQL 与 reader 共享谓词 helper（单一真源），机械过滤只加谓词。
- 薄切守纪律：FFLOCore只导出原料 + provenance（指针式）、不存知识、纯机械过滤——「中立底座」边界清晰，知识工程留上层（决策③）。
- provenance 契约前置：上层 Artes 接 D7 四不变量有明确字段依据（`(org, trace, ts, 四维)`），跨产品级联 / TTL 有据可循。

**成本 / 负面（须纳入开发清单）**
- **org 级 enforcement**（承 ADR 0016 D4）：opt-in 一开 = 该 org 全部已留存语料可被导出；team/project 级挖掘授权留 GA。须在 `pilot-readiness` 标清。
- **上层契约依赖**（D7）：D-CASCADE / D-TTL 在**上层 Artes** enforce（FFLOCore侧只 D-OPTIN + provenance 披露）；若上层不接契约 → 衍生知识可能比源活更久（合规风险**转移到上层**，须跨产品对齐，开放问题④）。
- reader SQL 共享 helper 重构（`push_scope_predicates`）触及既有 `build_search_sql`：须 behavior-preserving（P5.1 既有 reader 测试全绿守门）。
- 导出读放大：大租户全量导出靠 keyset + limit clamp 兜底分页（非热路径，ADR 0016 D9 可接受）。
- 审计量增：每次导出落一次 PG 审计（含 403/503）——对内合规可接受。

---

## 5. 落地清单（P5.2a 开工即按此 → 见 [`superpowers/specs/2026-06-09-p5-2a-knowledge-extraction-base-design.md`](../superpowers/specs/2026-06-09-p5-2a-knowledge-extraction-base-design.md)）

1. **reader SQL 重构（DRY 前置）**：抽 `push_scope_predicates(&mut sql, &mut params, &RecordQuery)`（org 强制 + 可选收窄 + keyset，**不含** ORDER/LIMIT/FORMAT 尾）；`build_search_sql` 改用之（behavior-preserving，既有 reader 测试守门）。
2. **`fflocore-retention::extract`**：`ExtractionExporter` trait（返 Result）+ `DbExtractionExporter{ch}` + `ExportQuery{query: RecordQuery, filter: HeuristicFilter}` + `ExportPage{schema_version, source_retention_ttl_days, applied_filter, rows, next_cursor}` + `HeuristicFilter`（`MAX_EXCLUDE_REASONS=16` 界）+ `RETENTION_TTL_DAYS=90` / `EXPORT_SCHEMA_VERSION` 常量；`build_export_sql` = `push_scope_predicates` + 机械启发式谓词（param 绑定）+ 同 reader 尾（**数值护栏 SETTINGS**）；解析复用 `parse_record_page`。**同步 `lib.rs`** 加 `pub mod extract;` + `pub use`。env-gated CH 往返测试。
3. **`MiningOptInPolicy`**（`fflocore-retention`，仿 `RetentionTierPolicy`）+ `MiningOptInSeed`（`config::policy`，仿 `RetentionTierSeed`）+ `load_mining_optin`（fail-fast）+ config `mining_optin: Option<String>` / env `FFLOCORE_P5_MINING_OPTIN`。
4. **AppState 装配**：`extraction_exporter: Option<Arc<dyn ExtractionExporter>>`（与 reader 同源 CH Arc）+ `mining_optin: MiningOptInPolicy`（boot 加载）+ getter + `#[cfg(test)] with_…` 注入。
5. **admin 端点**：auditor 子 Router 加 `export_retention`；序 = 503（未配）→ 403 + `code=mining_not_opted_in`（未 opt-in）→ 查询；`ExportSearchParams::into_export_query`（收窄维 + 机械过滤 + keyset，`exclude_finish_reasons` 超 `MAX_EXCLUDE_REASONS` 拒载）；全路径 org-scoped 落 `audit_retention_read`（`action=retention.export`，`target` 带 **filter 指纹**，含 403/503 先留痕）。
6. **provenance / 治理契约写入 spec**：上层 Artes 消费须接 ADR 0016 D7 四不变量（D-TTL/D-CASCADE/D-ISOLATION/D-OPTIN）；FFLOCore侧 enforce D-OPTIN + provenance 完整披露。
7. **可测 AC**：导出正确性 / org 隔离继承 / 机械过滤 SQL 下推 / keyset 无残留 / opt-in 门（403）/ 未配（503）/ 空集 200 / 审计落库 / 注入安全（确定性触库测试，**非** eval/golden——后者属 F9.3）。
8. **全程**：`cargo fmt -p fflocore-retention -p fflocore-config -p fflocore-gateway` scoped、`clippy --all-targets -D warnings`、`cargo deny check`（若新增直接依赖）；commit per-task；CI 离线绿。

---

## 6. 待决策 / 开放问题

> 用户已拍板（2026-06-09）：①导出载荷 = **指针式**（D2）；②交付节奏 = **设计先行**纯文档 PR。

仍开放：

0. **取证读绕行硬 enforcement（grok P1，pilot-readiness 必标）**：opt-in 门控挖掘意图 + provenance 契约，但元数据经 P5.1 search（取证读）本就可读（ADR 0016 D5 设计如此）。硬隔离取证读与挖掘需 gate 取证读=违 D5，超 P5.2a 薄切 → 列 GA（如 search 限流 / 挖掘专用身份 / 取证读独立审计告警）。本期文档化诚实边界（D4）。
1. **导出契约版本化策略细节**：`schema_version` 升版规则（增量兼容 / 改名升版）已定 v1；与上层 Artes 的契约协商（字段子集 / 权限）是跨产品协调点（p5 PRD 开放问题④），P5.2a 先交付 v1、上层接入时再迭代。
1b. **批量导出速率 / 配额护栏（grok P2）**：本期靠 `MAX_PAGE=500` 分页 + 上层拉取节奏；导出 QPS / 日配额留后续（大租户高频翻页防滥用）。
2. **opt-in 粒度**：P5.2a = org 级（D4）；team/project 级挖掘授权随 ADR 0016 D4「细粒度身份」留 GA。
3. **二次防护（红线 §6.8）**：「多条脱敏记录可重构敏感模式」的导出二次扫描 / 人工抽检，P5.2a 先不做（导出是元数据 + 指针、无内容体，重构风险低于内容内联）；高敏租户的导出二次防护列后续增强。
4. **F9.3 挖掘降本**：与本 ADR 正交（P5.2b，语义缓存须先 spike，ADR 0016 D8）。

---

## 相关文档

| 文档 | 关系 |
|---|---|
| [`adr/0016-p5-data-asset-read-layer-and-derivative-governance.md`](0016-p5-data-asset-read-layer-and-derivative-governance.md) | 直接上游：读取层（导出复用 reader SQL）+ D7 衍生物四不变量（本 ADR 供上层接）+ D5 取证读 vs 挖掘 opt-in 边界 |
| [`p5-data-asset-prd.md`](../p5-data-asset-prd.md) | F9.2 需求 + §6 八红线（§6.2 opt-in / §6.4 级联 / §6.7 四维 / §6.8 二次防护）+ 决策③（FFLOCore只做底座） |
| [`adr/0003-retention-stack-clickhouse-s3.md`](0003-retention-stack-clickhouse-s3.md) | `inference_records` + CH 客户端（原料）；`RetentionTierPolicy`/`load_retention_tiers`（opt-in policy 仿之） |
| [`adr/0009-admin-rbac-role-model.md`](0009-admin-rbac-role-model.md) | 导出挂 auditor tier（最小权限读 + 强制审计） |
| [`superpowers/specs/2026-06-09-p5-2a-knowledge-extraction-base-design.md`](../superpowers/specs/2026-06-09-p5-2a-knowledge-extraction-base-design.md) | 本 ADR 的逐 task 实现设计 spec |

---

*ADR 0011｜v0.1（Proposed）｜2026-06-09｜FFLO·百工 FFLOCore · P5.2a 知识抽取底座（导出 / opt-in / 机械启发式 / provenance 契约；待 Claude 自审 + 第三方复核）*
