# 备份与恢复 Runbook（FFLO·百工 FFLOCore）

> 版本：v1.0｜2026-06-07｜状态：Draft（控制自检框架，**非**第三方审计取证）
> 对应控制：SOC2 **A1.2**（备份、灾备与恢复测试）。落实 [`soc2-control-mapping.md`](../soc2-control-mapping.md) §3 **G7**（备份策略半幅；HA/集群拓扑半幅见 §5）。
> 定位：FFLOCore 是**对内私有化**的企业 LLM 网关（PRD §1）。本 runbook 把**有状态数据**（PG / ClickHouse / S3）**备什么、多久、怎么恢复、RPO/RTO** 串成一条**可照做**流程；私有化场景**可轻量化**（按企业实际规模裁剪频率与保留期，一人兼多角色）。**逻辑层面与单机 compose 还是 k8s 集群无关**——`pg_dump` / ClickHouse `BACKUP` / S3 版本化在哪跑都一样。

## 0. 适用范围与原则

- **适用**：网关依赖的**有状态后端**——PostgreSQL（账本/租户/预算/审计）、ClickHouse（留存元数据）、S3/MinIO（full 档大对象）的备份与恢复。
- **不适用**：① 网关进程本身**无状态**（自包含镜像，崩溃由编排自动拉起、启动期幂等迁移建表，见 [`deployment.md`](../deployment.md) §3），不需"备份"；② **HA/集群拓扑**（k8s StatefulSet / 副本 / 故障转移 / 跨可用区）见 §5，依赖 GA 平台化，**本 runbook 不展开**。
- **原则**：
  - **按权威性决定是否备份**：权威数据（一旦丢失不可重建：账本、审计、租户配置）必备；可重建/易失数据（Redis 限流窗口）不备（见 §1 取舍）。
  - **恢复优先于备份**：备份只有"恢复演练验证过"才算数（见 §4）——未验证的备份不计入控制有效性。
  - **审计完整性不可破坏**：审计表为 append-only（迁移 0005/0006），备份与恢复全程**不得**绕过其不可改语义（见 §3 校验）。
  - **合规边界**：恢复会让**被遗忘权已删数据复活**——恢复后须**重放 GDPR 删除清单**（见 §3.5），否则违反 P6。

## 1. 备份对象与分级

判定逻辑：**权威性**（数据是否唯一真源、丢失能否重建）决定**是否需备**；体量与读写特征决定**方法**。

| 组件 | 内容 | 权威性 | 需备份? | 频率（建议） | 方法 |
|---|---|---|---|---|---|
| **PostgreSQL** | 成本账本 `inference_usage`、租户 `orgs/teams/projects/virtual_key`、预算 `budget_*`、**审计 `audit_log`（append-only、不可改）** | **权威**（计费/治理/问责唯一真源，不可重建） | **✅ 必备** | 每日逻辑备份 + 可选 WAL 归档/PITR | `pg_dump -Fc`（逻辑）；可选 `pg_basebackup` + `archive_command`（物理 PITR） |
| **ClickHouse** | 留存元数据 `inference_records`（metadata 档；full 档另含 S3 引用 key） | **半权威**（内容档案，部分可重放，见取舍） | 🟡 建议备 | 每日/每周 | native `BACKUP`（CH 内建）或 `clickhouse-backup` 工具；或接受"可重建"取舍 |
| **S3 / MinIO** | full 档大对象 `<org>/<YYYY>/<MM>/<DD>/<trace>/{request,response,thinking}.json` | **权威**（full 档内容唯一副本，删即灭失） | **✅ 必备**（启用 full 档时） | 持续（版本化）+ 可选跨区 | 桶**版本化** + 生命周期策略；可选跨区/异地复制 |
| **Redis** | per-VKey 限流滑窗计数 | **易失·非权威** | **❌ 不备份** | — | 见取舍 |
| 网关进程 / 配置镜像 | 无状态二进制 + `config/`（非密、入库）+ `secrets/`（gitignore） | 可重建（镜像 tag + git） | ❌（git/镜像即"备份"） | — | `config/` 随 git；真实凭证 `secrets/` 由企业密钥管理独立备份（见 §3.4） |

**取舍说明（明确写出，避免误判）**：

- **Redis 不备份**：限流滑窗是**易失、非权威**状态，丢失只重置当前窗口的 RPM/TPM 计数（最坏短暂多放行少量请求），不影响计费（账本在 PG）、不影响治理。重启后空窗自然重建，**无需也不应**纳入备份。
- **ClickHouse 的"可重建"取舍**：留存是**旁路数据生命周期、非热路径强一致**（ADR 0003 D2，fire-and-forget）。`inference_records` 的**计费维度**（token/cost）权威副本在 PG 账本（P2b.1），CH 此列可由 PG backfill；**内容引用维度**（S3 key）指向 S3 真实对象。故 CH 元数据丢失时：metadata 档可由 PG 账本部分重放、full 档引用须配合 S3 对象重建索引（见 §3.3）。**体量大、可重建度高 → 备份优先级低于 PG**，企业可按取证需求决定是否备 CH，或仅靠 PG + S3 重建。
- **审计完整性是硬约束**：`audit_log` 是 SOC2 关键证据（[`soc2-control-mapping.md`](../soc2-control-mapping.md) §2.4），双层 append-only 防御（Rust `AuditSink` 不暴露 update/delete + DB 触发器挡改/删/TRUNCATE）。备份须**整表完整**捕获、恢复后**校验连续性**（§3.5），任何"为省空间裁剪审计"都破坏控制。

## 2. 频率 / 保留 / RPO·RTO（私有化建议值）

> 下列为**私有化默认建议**，各企业按业务 SLA、数据体量、合规留存要求调整；表中 RPO/RTO 取**未配 PITR**的逻辑备份口径，配 WAL 归档可大幅收窄 PG 的 RPO。

| 组件 | 备份频率 | 保留期 | RPO（可容忍丢失窗） | RTO（恢复时限） |
|---|---|---|---|---|
| **PostgreSQL** | 每日逻辑 dump（低峰）；可选 WAL 连续归档 | 日备保留 30 天 + 月备异地 12 个月 | ≤ 24h（仅日备）/ ≤ 5min（配 PITR） | ≤ 2h（视库体量） |
| **ClickHouse** | 每日或每周（按取证需求） | 与 CH `TTL` 对齐（默认 90 天，ADR 0003 D5） | ≤ 24h（或接受可重建） | ≤ 4h（大表 RESTORE 较慢） |
| **S3 / MinIO** | 版本化=持续；跨区复制=近实时 | 桶生命周期对齐留存策略（默认 90 天，可调） | ≈ 0（版本化）/ 复制滞后（跨区） | ≤ 1h（对象级，按需取回） |
| **整栈 RTO** | — | — | 取最严组件 | **≤ 4h**（网关无状态秒级拉起，瓶颈在 PG/CH 恢复） |

- **网关无状态 → 整栈 RTO 由数据层主导**：进程崩溃/节点换机由编排自动拉起（镜像 tag 即"备份"），启动期幂等迁移自动建表（[`deployment.md`](../deployment.md) §3）。真正的恢复时间花在 **PG 还原**（账本/审计/租户）上。
- **RPO 收窄手段**：PG 配 `archive_command` 持续归档 WAL + 定期 base backup，可把 PG 的 RPO 从"上次日备"压到分钟级（PITR）；CH/S3 旁路数据按"最终一致"哲学（ADR 0003），RPO 容忍度更高。
- **异地副本**：至少**月备脱离主存储介质/主机**（防同机房灾难）——私有化可简化为"定期拷到另一台机器/对象存储/移动介质"，不强求多可用区（那是 §5 GA 拓扑的事）。

## 3. 恢复流程（逐组件 restore + 恢复后校验）

> 恢复总序：**先恢复权威数据（PG）→ 再恢复留存（S3 对象 → CH 索引）→ 起网关 → 全量校验 → 重放 GDPR 删除清单 → 放量**。全程记录到事件/演练时间线。

### 3.1 PostgreSQL 恢复

1. **停写**：停网关（或置维护态），避免恢复期并发写入污染。
2. **还原**：
   - 逻辑备份：`pg_restore -d <db> --clean --if-exists <dump.fc>`（或新建空库后 `pg_restore -d <db>`）。
   - PITR（配了 WAL 归档）：从 base backup 还原 + 重放 WAL 至目标时间点（`recovery_target_time`）。
3. **迁移版本一致**：还原后由网关 `bootstrap` 启动期幂等迁移补齐（advisory lock 防并发），或核对 sqlx 迁移记录表与代码内嵌迁移（`migrations/0001..0006`）版本一致——**缺版本会导致 schema 漂移**。
4. ⚠️ **审计触发器复核**：逻辑还原**可能不自动重建** `BEFORE UPDATE/DELETE/TRUNCATE` 触发器（取决于 dump 选项）。还原后必须确认迁移 0005/0006 的不可改触发器在位（见 §3.5 校验），否则审计表恢复后失去 append-only 保护。

### 3.2 S3 / MinIO 恢复

- **版本化误删/覆盖**：从对象版本历史恢复（删除标记移除 / 取回历史版本）。
- **整桶灾难**：从跨区副本或异地备份回填；保持 `<org>/<YYYY>/<MM>/<DD>/<trace>/` 前缀布局不变（GDPR 按前缀寻址依赖此布局，ADR 0003 D5）。
- **顺序**：S3 对象**先于** CH 索引恢复——CH `inference_records` 存的是 S3 引用 key，先有对象再有索引才能保证引用一致（§3.4 校验）。

### 3.3 ClickHouse 恢复

- **有 CH 备份**：native `RESTORE TABLE inference_records FROM ...`（对应 §1 的 `BACKUP`），或 `clickhouse-backup restore`。
- **无 CH 备份（走可重建取舍）**：
  - metadata 档：由 PG 账本 `inference_usage`（四维 token/cost 权威）重放出元数据行；缺失的延迟/路由决策等非账本字段标空（不伪造）。
  - full 档引用：扫 S3 对象前缀重建 `req/resp/thinking_s3_key` 引用（对象在即引用在）。
  - 记录"CH 由重建而非备份还原"到演练/事件记录，并接受其元数据完整度低于原始（取证可降级）。

### 3.4 凭证 / 配置恢复

- `config/`（非密）随 git 恢复；真实上游 provider key 在 `secrets/`（FileBackend）或 Vault/KMS（P2b.4），**绝不入仓/镜像**——由企业密钥管理体系**独立备份与恢复**（Vault 自身的 snapshot / KMS 托管），不纳入本 runbook 的 PG/CH/S3 流程。
- `FFLOCORE_ADMIN_TOKEN` / DB 口令等编排密钥从企业密钥库恢复（[`deployment.md`](../deployment.md) §2/§6）。

### 3.5 恢复后校验（逐项打勾，缺一不可）

| # | 校验项 | 怎么验 | 通过标准 |
|---|---|---|---|
| 1 | **迁移版本一致** | 核对 sqlx 迁移记录表 vs 代码内嵌 `migrations/0001..0006` | 版本号与校验和全一致、无缺漏 |
| 2 | **审计完整性** | 确认 `audit_log_immutable`（0005）+ `audit_log_no_truncate`（0006）触发器在位；抽样按 `actor/action/target/result` 导出核对时间线连续 | 触发器存在；尝试 `UPDATE/DELETE audit_log` 被拒；记录无可疑断档 |
| 3 | **账本对账** | 抽样按 `org_id` 聚合 `inference_usage` token/cost，与恢复前最近一次月度报表/快照比对 | 已结窗口数据一致（容忍最后 RPO 窗内增量丢失） |
| 4 | **CH↔S3 引用一致** | 抽样 `inference_records` 的 `req/resp/thinking_s3_key`，验对应 S3 对象存在；反向抽 S3 对象验有 CH 引用 | 无悬空引用（CH 指向不存在对象）、无大面积孤儿对象（孤儿处置见 §3.6） |
| 5 | **GDPR 删除清单重放** | 见 §3.6 | 旧备份中曾被删数据全部重新擦除、无复活残留 |
| 6 | **健康/就绪** | `curl <gateway>/healthz` `/readyz`（依赖就绪态）、`/metrics` 可拉取 | `/healthz` 200、`/readyz` `kernel` 已加载、依赖 gauge 正常 |

### 3.6 ⚠️ GDPR↔备份张力：重放删除清单（合规关键步）

**问题**：被遗忘权删除（[`gdpr.rs`](../../crates/fflocore-retention/src/gdpr.rs) `RetentionEraser`）是**当下**对 CH/S3 的物理擦除；但**旧备份里仍含该数据**——从旧备份恢复后，已删数据**复活**，违反 P6。

**处置**：恢复后**重放删除清单**。

1. **取删除清单（来源必须"幸存于恢复点"——关键陷阱）**：GDPR 删除动作落 **PG append-only 审计**（P2b.5，who/when/scope，[`soc2-control-mapping.md`](../soc2-control-mapping.md) §2.7 P6）。但**清单来源不能是被同一次恢复回滚掉的那份审计**，否则恢复点之后的删除记录随之丢失、清单不全：
   - **只恢复 CH/S3、PG 未回滚**（留存层灾难，最常见）：直接用**当前在线** PG `audit_log` 导出 GDPR 删除记录——PG 权威且最新，含全部删除。
   - **PG 自身也回滚到旧点**（PG 灾难）：恢复出的 `audit_log` 同样缺恢复点之后的删除 → **必须**改用**幸存于恢复点的外部来源**：① 比恢复点更新的审计/WAL 归档或外部 append-only/SIEM 导出；② 企业维护的**外部 GDPR 删除登记册**（被遗忘权请求工单——本就是删除的法律驱动来源）。**优先以 PITR 把 PG 恢复到最近一致点**（而非旧快照），从根上避免审计回滚。无任何幸存来源时 **fail-closed**：不得宣告恢复合规完成（宁可挂起也不留复活数据）。
2. **重放整本登记册（幂等，避开"算增量"陷阱）**：GDPR 擦除是**幂等**的——对已不存在的数据再 `erase_trace`/`erase_tenant` 是 no-op、无残留。故恢复后**重放全部仍有效的擦除请求**，而非脆弱地计算"恢复点之后的增量"；逐 scope 走受控 admin 擦除路径删 CH 元数据 + S3 大对象，scoped 参数化（`org_id` 谓词守隔离），**无残留**。
3. **留痕**：重放本身**再次落审计**（避免"恢复绕过了删除"成为合规盲区），并记入演练/事件时间线。

> 这是 append-only 留存与"被遗忘权删除"的固有张力（ADR 0003 D6）：删除是 append-only 的合规刚需例外，**恢复必须把这个例外一并重放**。

## 4. 恢复演练（Drill）

> 备份未经恢复验证不算控制有效（§0 原则）。至少**每半年一次**恢复演练（私有化可与变更/维护窗合并），用**非生产环境**从真实备份还原并跑 §3.5 校验，验证本 runbook 可照做、RPO/RTO 达标。

**演练步骤**：取最近备份 → 在隔离环境还原 PG/CH/S3 → 起网关 → 跑 §3.5 全部 6 项校验 + §3.6 重放 → 记录实际 RTO/RPO 与发现的差距 → 差距转改进项归档。

**演练记录**（占位表，每次追加一行并归档）：

| 日期 | 演练范围（PG/CH/S3/全栈） | 用的备份时间点 | 实测 RTO | 实测 RPO | 校验结果（§3.5 各项） | 发现的差距 | 改进项链接 |
|---|---|---|---|---|---|---|---|
| _待首次演练_ | 例：PG 日备 + S3 版本回滚 + GDPR 重放 | | | | | | |

**演练记录模板**（仿事件复盘，[`runbooks/incident-response.md`](incident-response.md) §5）：

```markdown
# 恢复演练记录 — <范围>（<日期>）

- 演练范围：PG / ClickHouse / S3 / 全栈
- 使用备份：<备份方式 + 时间点>
- 目标：RPO ≤ __，RTO ≤ __

## 时间线（UTC+8 Asia/Shanghai）
| 时间 | 动作 | 结果/观察 |
|---|---|---|
|  |  |  |

## 校验结果（§3.5）
- [ ] 迁移版本一致
- [ ] 审计完整性（触发器在位 + 时间线连续）
- [ ] 账本对账
- [ ] CH↔S3 引用一致
- [ ] GDPR 删除清单已重放
- [ ] 健康/就绪

## 实测 vs 目标
- 实测 RTO：__（目标 __）｜实测 RPO：__（目标 __）

## 发现的差距与改进项（owner + 截止）
| # | 差距 | 改进项 | Owner | 截止 | 状态 |
|---|---|---|---|---|---|
```

## 5. 与 GA / HA 拓扑的关系（边界，不展开）

本 runbook 只覆盖**备份/恢复策略**（部署无关：备什么、多久、怎么恢复、RPO/RTO）。**高可用与灾备拓扑**——k8s StatefulSet、副本、自动故障转移、跨可用区/多活——属 GA 平台化范畴，**不在此展开**，见 [`adr/0005-production-deployment-topology.md`](../adr/0005-production-deployment-topology.md)（现有部署拓扑）与 GA 拓扑（**backlog E / ADR 0008，进行中**）/ [`deployment.md`](../deployment.md)。两者互补：HA 拓扑降低**故障频率与切换时间**，本 runbook 保证**最坏情况下数据可恢复**。

## 6. 维护

- 新增有状态后端 / 调整留存策略时回填 §1 备份对象表与 §2 RPO·RTO。
- 与 [`soc2-control-mapping.md`](../soc2-control-mapping.md) §2.2（A1 可用性现状）/ §3 G7 口径保持一致。
- 每次恢复演练或真实恢复事件后，回填 §4 演练记录并将差距落为改进项。
- GA 平台化（backlog E / ADR 0008）落地后，回填 §5 指向其 HA 拓扑文档。

---

*备份与恢复 Runbook v1.0｜2026-06-07｜FFLO·百工 FFLOCore · 合规自检（SOC2 G7 / A1.2）*
