# C4 验收回执（c4-pilot-1791353019）

- 按作业书 [c4-bilateral-execution-plan.md](c4-bilateral-execution-plan.md) 执行；本文件由 F-5 维护、D 侧只读校对。
- FFLOCore: main `1a669ffd`+（契约 v1.1）；dev 栈 `http://127.0.0.1:9999`（迁移 applied、EXTERNAL_ORIGIN 已配）。
- FFLODSH: `codex/enterprise-p1-c2c3-interfaces`（`49859b6e`，合 main 待 D-1）。
- 接入材料明文：`/tmp/c4-materials-fflodsh`（600；**回执正文只记 jcode id，不记明文**）。

## 接入材料（F-2 制备；3 枚经 console UI 签发 = W8 真实 UI 验收，id 以 DB 为准）

| jcode id（DB 权威） | label | 状态 | 用途 |
|---|---|---|---|
| `jcode_DDLSxQefro8uDOkquLdl3g` | c4-正常席位码 | **used**（场景 2 已兑换） | 场景 2 兑换 ✓；复兑 409 由 D 侧实测 |
| （棒造、未入库） | — | — | 错值负例 → 401 join_code_invalid |
| `jcode_Zl09Rzn45frSaZHyBJJA5L` | c4-吊销样本 | **revoked**（UI 吊销 confirm 流） | 负例 → 403 |
| `jcode_8vlaAcRZDAmqxwe7lJXJ7C` | c4-过期样本 | **expired**（SQL 直改 expires_at） | 负例 → 410 |
| `jcode_gvfww7ek410dmwWXniwrBg` | c4-吊销样本2 | **revoked**（重签替补，见事故记录） | 负例 → 403（明文经 DOM 精读重写材料文件，sha256 与库内 hash 终验命中） |

> ⚠️ **事故记录（F-2 转录错误）**：首批 revoked/expired 样本的明文系从 UI 截图**人工誊抄**进材料文件，其中 revoked 行抄错（sha256 与库内 hash 不符 → D 侧实测得 **join_code_malformed**：65 hex 使总长 68、本地形状闸先拦；证据文件 s3-revoked.err，非 401——F 首版回执此处记错，以 D 侧证据为准）。处置：重签 `c4-吊销样本2`、明文改为 **DOM `textContent` 精读直写材料文件**（不经截图），sha256 终验命中；expired 行核对无误。教训入作业书红线：**明文传递禁止任何人工誊抄**（正是「两侧各抄常量」的变体）。回执首版 jcode id 亦有 O/0、l/1 誊抄错，已按 DB 修正。

W8 UI 验收（真实浏览器操作）：签发（一次性明文块 + `jc_`+64hex + 复制按钮）、列表（状态徽章、jcode id、归属、不限模型、吊销按钮、已兑换行的 D4 恢复提示）、吊销 confirm 流、D4 提示条 —— 全部按设计渲染并工作。（复验过程页面两次意外登出 sessionStorage，重注入后恢复；W8 结论不受影响。）

## 服务端前置实证

- **S-3 前置（对方遗留④）**：`payload=events@1` + 回环 endpoint 的 admin PUT → **200**（契约 v1.1 已生效，无需本机设置绕开）。
- 组织树：c4-pilot-1791353019 · 1 部门（eng）/ 1 项目（core）；场景 2 后 1 Key（`vk_irOXkZOGUJXy9Y7aFcx6rA`，字母 O，DB 权威；F 首版误誊 0），eng/core，enabled。**未复用 fflodsh-demo 席位**。
- **family 命名空间勘误（契约 v1.2）**：档案 `audit.families` 用六族正本名（`sandbox-denial`），events 信封 `family` 用 wire 名（`sandbox-denied`）——两个命名空间，桌面 `upload-events.ts` 常量为锚；服务端 admin PUT 校验器已补六族闭集（此前无族校验，放行了客户端必拒的 rev5）。

## 场景执行（F-3 服务端列已填至场景 4；D 侧列由 D 填）

| # | 场景 | 状态 | 服务端证据（F-3 实测） | 客户端证据 |
|---|---|---|---|---|
| 1 | 身份认领复核 |  ✅ 双侧 | whoami 为只读端点、服务端零写入（设计）；身份正确性由场景 2 的席位归属（`vk_irOX…` ∈ eng/core）反证 |  `s1-claim.out` / `s1-claim.err`（whoami 三格 + probe ref 无值） |
| 2 | 真接入 + 复兑 409 |  ✅ 双侧 | code `pending→used`、`used_by_vkey_id=vk_irOX…`（字母 O）；审计 `vkey.create`+`org.join.redeemed` 各一条、**actor=`jcode_DDLSxQefro8uDOkquLdl3g`**（code id，契约 D4） |  `s2-status.{json,out}` / `s2a-redeem.err` / `s2b-refresh.{out,err}` |
| 3 | 错误闭集 |  ✅ 双侧 5/5 | 负例后各码状态不变：revoked 仍 revoked、expired 仍 expired、invalid 无库痕（设计）；⚠️ revoked 负例首测因 F-2 转录错误得 401（见事故记录）——**重签样本2 后待 D 复测得 403** |  `s3-{malformed,malformed2,invalid,revoked,revoked2,expired,used}.{out,err}`（5 类各证） |
| 4 | dry-run 零消费 |  ✅ 双侧 | code 在场景 2 兑换前保持 pending（库内 used_at 仅一次、时点=兑换时刻），无 dry-run 消费痕 |  `s4-dryrun.{out,err}` / `s4-profile.json`（零字节 + 码不出网） |
| 5 | 策略生效 |  ✅ 双侧 3/3 | revision 图谱：rev2=白名单 / rev3=空名单 / rev4=缺段 / rev5=audit（族名勘误前） / rev6=audit（勘误后） / rev7=白名单重放 / rev8=空名单 / **rev9=缺段（当前，D 信号）**。三态判定（D 证据 s5-rev7-whitelist.out / s5-rev8-empty.out）：① 白名单 → resolver `orgAllowedIds=["coding"]` + 成员闸拒白名单外（research@0.1.1，产品原文文案，rosterTouched=false）；② 空名单 → resolver 当场拒「一个岗位都没批，拒装」＋纵深一致（[] 直喂安装链成员闸同拒、名单 0 项）；③ 缺段 → `undefined`（闸不生效 = §5 默认行为，读数待 D 末验）。证据边界（D 如实）：registry 为探针脚手架，闸函数/档案输入/拒装文案全是产品正本；org registry 服务端不在 C4 范围。F 裁量：安装面接线属桌面遗留①同族，不阻塞 C4 |  `s5-rev{7,8,9}-*.out` / `s5-refresh-rev{7,8,9}.out` / `s5-sign.*` / `s5-publish.*` / `s5-rev9-profile.json` |
| 6 | 审计旧路径回归 |  ✅ 双侧 | 服务端：audit_log #1017 = `sandbox.deny:file-write-create` / actor=`bottega:vk_irOX…` / target=`bash(16185) /Library/Application Support/c4-deny-probe.txt` / denied（真模型真会话探针，org 从席位推导）；族名勘误（rev6 families=sandbox-denial）后驱动挂载成功。客户端：202 + 水位 1719→1720（D 侧「旧路已验完」） |  `s6-refresh-rev{5,6}.out` / `s6-status-after.out` / `s6-upload-state-after.json` |
| 7 | 切 events@1 |  ✅ 双侧 | 服务端：`audit_external_event` #950/#951 落行——身份快照（org=c4-pilot…/vkey=vk_irOX…/team=eng/project=core 全取认证态）、family=`sandbox-denied`（wire 名）、payload sv=1/canonical camelCase/attributed=true、chain 三列 NULL（none 模式）、received_at 同毫秒（单事务单语句批插实证）；**对账：ACK accepted=2/duplicates=0 ↔ 库内恰好 2 行**；none 模式 K 恒 0 符合 D6。客户端：重启切档（热切不成立=接线缺口，与白名单喂点同族已记）、首趟 4 分钟、ACK 校验后水位 1720→1722。**插曲**：待发批 seq 1723（c4-deny-offline.txt）在 D 写消息期间被常规趟次推走（#952 @18:13:50，当时网关未停）。**F-3 水位对账（PG 按 received_at 聚批）**：4 批落库——18:08:50×2（场景7首批，水位 1720→1722）/ 18:13:50×1（1723 插曲）/ 18:40:20×1（1724 竞态）/ 19:35:02×2（场景8重推，水位 1724→1726）；**批-行-会话三者自洽**（同批 session_id 相同、同毫秒单事务批插） |  `s7-events1-switch.out` / `s7-refresh-rev10.out` / `s7-upload-state-after.json`（水位 1722） |
| 8 | 断网重推 duplicates |  ✅ 双侧 | **二次暂停窗口实证（18:47，D）**：模型请求 502×5 重试 → turn 失败 → 无沙箱拒绝——「触发拒绝依赖模型调用，模型走网关」，暂停窗口内造不出待发事件（F 假设「本地事件不依赖网关」对发起链路不成立，如实记录）。**v3：拉长推送间隔消化中继延迟**（夹紧范围实测 [60,86400]，org-join.ts:245）：F 已恢复网关（18:49:29）+ PUT **rev 11 = rev10 内容原样仅 intervalSeconds:1800**（竞态窗口 5min→~29min）。后续：D 刷新+重开 app（启动趟空队列）→ 立即触发拒绝（网关在线）→ 给 F 精确边界（boot+1800）→ F 边界前暂停 → 该趟撞拒绝 → 失败证据（upload-last-failure.json + 水位钉死 1724）→ D 喊恢复 → F 恢复 → ≤30min 趟重推（新落行、N 递增、水位到批末）→ 收口（F 再 PUT interval 回 300）。总墙钟 ~60min 换确定性。**失败侧读数已固化（D 证据 s8-failure-evidence.json / s8-failure-note.out）**：F 暂停 18:56:45（margin ~28min）→ D 19:32:25 重启 app（网关仍暂停）→ **boot 趟立即尝试推送**（纠正 D 先前「boot 趟空队列」说法，与场景 6 的 17:15:19 观测一致）→ `upload-last-failure.json = {reason:"transient", detail:"events 上报请求失败：fetch failed", at:2026-10-07T11:32:26.960Z}`、**水位钉死 1724（未推进）✓**、本地段仍 1726 行（两条待发记录未丢）✓。原 19:25:09 边界趟未跑：宿主进程暂停期间静默退出（本 session 第 3 次、无崩溃日志，记稳定性观察项）。F 恢复 19:33:45（readyz 200，重推前库基线 4 行 = #950-953）→ D 重启 app boot 趟重推。**F-3 回读实证**：库内 **6 行**（#950-955），#954/#955 = 重推两行（c4-deny-v3a/v3b，同毫秒、同 session）→ **N=2 递增** ↔ D 侧 ACK `accepted=2/duplicates=0` 对账一致；水位 1724→1726 ✓ |  `s8-failure-evidence.json` / `s8-failure-note.out` / `s8-watermark-{pinned,after-repush}.json` / `s8-repush-ok.out` / `s8-signal-time.txt` |
| 9 | provider QUOTA + 缺定价 |  ✅ 双侧（含 1 发现） | **F 侧实证（真 402 正文，curl 直取）**：① 真配额耗尽 ← 设 org 预算 amount=0（见下环境发现）→ `402 {"error":{"message":"quota exceeded for org: budget exhausted","type":"budget_exceeded"}}`；② 缺定价 ← 无价模型（任何不在价表的模型名即可复现，本轮另经临时 config 注入 + 已回滚验证）→ `402 {"error":{"message":"model definitely-not-a-model has no configured pricing; org has budgets (fail-closed)","type":"budget_exceeded"}}`。**环境发现**：dev 栈活模型全部有价（但定价=0）⇒ `SUM(cost)=0`，「设极小非零预算」永不可触发；**amount=0 是可靠触发法**（hard_threshold 缺省 1.0 ⇒ 0≥0 阻断）。**行为观察**：预算在时「未知模型名」先撞预算闸（402 缺定价）而非 404——闸序（cheap-reject→内核句柄→TPM→限流→预算）在模型解析之前；此为既有设计，记录备查。**注入副作用**：c4-pilot 预算 amount=0 当前**在位**（所有推理 402）——D 测完场景 9 后由 F 撤除；期间该 org 无法生成新 sandbox 拒绝（模型调用被拦，与场景 8 同因）。D 侧缺口：客户端两原生 provider（llm-deepseek/llm-pi-ai）未配指向网关——按「缺口登记 + 库层验」。**D 侧分类读数已出（证据 s9-quota-classify.out，用真上游 `isQuotaExceededError` + 产品表）**：真配额耗尽 → pi-ai **QUOTA** ✅ / deepseek **QUOTA** ✅（契约期望 QUOTA ✓）；缺定价 → pi-ai **PI_AI_ERROR** ✅ / deepseek **QUOTA** ❌（契约期望非 QUOTA ✗）。**F 侧后续已执行**：撤除 amount=0 预算（读到 `deleted:true`、count 0、推理恢复 200）、清理探针席位（disable 200） |  `s9-quota-classify.{out,mjs}` / `s9-finding.md` / `s9-signal-time.txt` |

### 发现（F-9-F1）：缺定价 402 在 deepseek 路径被无条件判为 QUOTA（D 侧报告，待拍板）

- **根因**（D 读上游源码）：产品 runtime 钉版 `@deepseek-ai/dsh-llm-deepseek@0.2.0-rc.2` `lib/index.js:1751` —— `else if (isQuotaExceededError(detail) || status === 402) code = "QUOTA"`，**`status === 402` 无条件兜底**，正文不参与判定 ⇒ deepseek 路径任何 402 都是 QUOTA。
- **产品表与上游不符**：`packages/llm-gateway/src/errors.ts` 的 402-budget_exceeded 行写 deepseek → `HTTP_402`，与所钉 rc.2 的实际行为不符（非版本漂移，钉版即如此）——该文件头自己警告过的「表说得头头是道、跟世界不一样」。
- **对契约 D7 的含义（F 侧判定）**：F 侧文案分列（`quota_exceeded_message` 含配额措辞 / `unpriced_block_message` 不含）**只在 pi-ai 路径承重**；deepseek 路径不看正文。**F 侧实现依契约 D7 正确**（两类均 402、缺定价不写配额措辞），此不一致在客户端分类路径。
- **可修方向**（属 FFLODSH/产品侧，F 不擅改）：① 更新产品表该行对齐真上游（承认 deepseek 路径 402 不可分）；② 在 deepseek 路径加「402 且正文非配额措辞 ⇒ 非 QUOTA」的纠正层。若产品要求两类可分而选择改 HTTP 状态码，则须走契约 revision + D7 重定（F 侧配合）。
- **边界如实**：pi-ai 的 `classifyPiAiError` 未导出，D 用真上游导出的 `isQuotaExceededError` 判承重步、其余按逐字源码次序核；完整端到端待客户端 provider 指向网关（接线缺口，与白名单喂点同族）。
| 10 | 回退演练 |  ✅ 双侧 | F 已 PUT **rev 13 = `payload=sandbox-denied@1` + endpoint=`http://127.0.0.1:9999/v1/audit/sandbox`（旧端点）+ families[sandbox-denial] + none**（200，expected_revision=12 链式；**rev 只进不退、保留全部历史**）。D 换 `FFLOWork.app.old-20261007`（不含 events@1 支持）跑降级读数：旧程序读 rev13 → 走旧 sandbox 路径 → 新 `/v1/audit/events` 端点在其视界外（404/不调用）→ 降级不崩。回退铁律（release-and-rollback §3）：先降档案（已做）再降程序。**D 侧读数（证据 s10-rollback-degradation.md）**：旧程序（old-20261007，不含 events@1）读 rev13 → 回环 http 端点「只许 https」→ audit 段整段拒收 → **不推、进程不崩 ✅**；新版程序读 rev13 → **自动切回旧发送器 ✅**（host env 实测 payload=sandbox-denied@1、endpoint=…/v1/audit/sandbox，**同一二进制按档案选发送器、无需换程序**）；旁证旧包 CLI 仍打印「还没有挂载点」，反向验证 D-2 删除生效。**回退边界已记入 release-and-rollback §6**（见下） |  `s10-rollback-degradation.md` / `s10-old-status.out` / `s10-refresh-rev13.out` / `s10-rev13-profile.json` / `s10-new-with-oldprofile.out` |

- **场景 8 编排修正（v2，D 拍板 F 执行）**：暂停窗口竞态（待发批被常规趟次消费）以「重复 2-4」消化，每次尝试仅数分钟。流程：F 恢复网关（18:32:47，readyz 200）→ D 立即触发拒绝（~15s 入段，seq 1724 待发）→ D 信号带下一趟预计边界 → **F 在边界前暂停** → D 重开 app（重启即推撞连接拒绝）→ 失败证据 → F 恢复 → 下一趟重推收口。另：「试点席位推理也经网关」发现入回执——场景 9 的 402 注入正依赖此（c4-pilot 预算闸经推理路径生效）。
- 错误闭集覆盖：malformed ⬜（D 本地）/ invalid ✅（D 实测 401）/ revoked 🔄（样本2 重签，待 D 复测 403）/ used ✅（复兑 409，D 实测）/ expired ✅（材料已可信，待 D 复测 410）
- 契约版本：**v1.2**（C4 勘误：families 六族正本 + 双命名空间厘清，见契约修订记录）
- 遗留问题：F-2 转录事故（已处置，见事故记录）；console 页面随机登出 sessionStorage（两次重注入恢复，不影响服务端结论）

---

## C4 全景（D 侧 10/10 + F 侧服务端列）

| # | D 侧 | 一句话读数（D） | F 侧服务端证据 |
|---|---|---|---|
| 1 | ✅ | whoami 三格正确；probe ref 无值 =「ref 写了 ≠ 值在 vault」 | 只读端点零写入；身份由席位归属反证 |
| 2 | ✅ | 新席位 + 档案 rev1→13 + vault（同库写面）+ 复兑 409 | code used + used_by_vkey_id + 双审计 actor=code id |
| 3 | ✅ 5/5 | malformed/invalid/revoked/expired/used | 负例后状态不变（invalid 无库痕） |
| 4 | ✅ | 零字节、码不出网 | 兑换前 code 保持 pending |
| 5 | ✅ 3/3 | 白名单→拒 / 空名单→当场拒 / 缺段→闸不生效 | rev2-9 图谱（PUT 链） |
| 6 | ✅ | 真沙箱拒绝 → 水位 1719→1720 | `audit_log` #1017（actor=bottega:vk_irOX…） |
| 7 | ✅ | 同二进制按档案切；批 1721/1722 整批推 → 水位 1722 | `audit_external_event` #950/#951（同毫秒批插；ACK accepted=2 对账） |
| 8 | ✅ | 失败账 + 水位钉 1724 → 恢复后 1726（双侧 N=2） | #952-955 四批落库、批-行-会话自洽 |
| 9 | ✅ | 配额两路径 QUOTA；缺定价 deepseek 误判（**发现**） | 两支真 402 正文取自主网关（amount=0 / 无价模型） |
| 10 | ✅ | 降级不崩 + 自动切回旧路 | rev13 档案回退（PUT 链第 12 次） |

**双侧闭环 10/10**；契约 v1.2；水位账、审计行、ACK 恒等式三路对账一致。

## 遗留（4 条，均已建档，不阻塞 C4 收口）

1. **F-9-F1（产品侧）**：deepseek 路径 `status===402` 无条件兜 QUOTA（`dsh-llm-deepseek@0.2.0-rc.2` `lib/index.js:1751`）、产品表 `errors.ts` 该行与所钉版上游不符 → 缺定价 402 在 deepseek 路径误显为「配额用尽」。修法二选一属 FFLODSH/产品侧（表对齐 / 加纠正层）；若改 HTTP 码则须契约 revision + D7 重定。详见上「发现 F-9-F1」。
2. **宿主稳定性**：FFLOWork/host 本 session 静默退出三次（无崩溃日志）——稳定性观察项，待独立排查。
3. **桌面接线缺口（三处同族）**：① 白名单喂点（托盘链不喂 orgAllowedIds / host 不读档案）；② CLI 自动 join（受控 vault 入口，C2 部分临时口径）；③ 档案热切（壳无 org-profile 文件监听 ⇒ 切发送器需重启）。均属桌面侧后续工作，不阻塞 C4（各有库层/等价读数替代验证）。
4. **回退边界**：回环 http 例外与 events@1 同在客户端同一批（#908）⇒ dev 栈（http 回环）测不出「能推且不认 events@1」的中间版本；生产（https）回退平稳。已记入 release-and-rollback §6。

## 收尾状态（双侧）

**D 侧**（收口报告 2026-10-07）：
- **席位解绑先于销毁**（F 停用席位不会引起 401 反复重试）：`pilot-seat-secret.txt` urandom 覆写后删除、证据目录无明文；
- `org leave` 删 `org.json`/`org-profile.json`（岗位包/审计/会话/记忆未动）；库房 `refs.c4_pilot_vkey` unset 且复核无值；demo 的 `seat_vkey` 未动；
- 现状：未接入组织、不装驱动、不再外推；app 正常启动、调试口 9223 已关；
- **登记落仓**：PR #913 合入 main（`91f89d9f7`）——HANDOFF 续317 + `docs/handoffs/zcode-c4-completion-20261007-317.md`（十场景读数 + 三条遗留），**代码零改动**；
- 回滚位保留：`governance-backup-151116.tgz`（本刀前 demo 接入态）+ `credentials-backup-151117.yaml`，恢复法见 `c4-teardown.md`；
- 证据总目录 `~/Library/Application Support/FFLODSH/c4-evidence/`（**68 文件**，README.md 逐场景索引）。
- 遗留处置：② F-9-F1 已登记工作项（细节 `s9-finding.md`，未动产品代码）；③ 三处桌面接线缺口合为一个工作项（同族）。

**F 侧**（本回执维护方）：
- **C4 席位 `vk_irOXkZOGUJXy9Y7aFcx6rA` 已停用**（D 解绑在先，无消费方；鉴权缓存即时失效）——场景 9 探针席位 `vk_NfKiDhM57CvkwSUJPGy0Wf` 亦已停用；
- **测试租户 `c4-pilot-1791353019` 保留**（不删）：审计史（`audit_external_event` 6 行 + `audit_log`）按 append-only 设计本就长于 org 生命周期；保留使本回执引用的 PG 行与 `org_profile` rev13（回退态）仍可**复核**。清理需显式指令（届时「停用席位 → delete_org」，审计史留存）；
- dev 栈无遗留：预算已撤、探针席位已停、临时 config/token 已清、活配置与备份逐字节一致；
- 本回执 + [release-and-rollback](release-and-rollback.md) §6 + 契约 §8 版本矩阵为 C4 交付物，均已合入 main。
