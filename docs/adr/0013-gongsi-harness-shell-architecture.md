# ADR 0013 — 工肆 FFLOWork harness 外壳架构（自建干净边界 · 可插拔内核 · 岗位清单 UI）

> 版本：v0.3（Proposed，待评审）｜2026-06-11（v0.1/v0.2 同日）
> v0.3 变更：产品 **PRD 已迁出至独立 `fflowork` 仓** `docs/PRD.md`；**本边界 ADR 留 FFLOCore**——它记录 FFLOCore↔FFLOWork 的边界契约（D6 模型出口 / D7 凭证 / D8 多租户 = FFLOCore侧承重边界）；FFLOWork 内部决策（D1–D5 等）后续可在 fflowork 仓另立 ADR 镜像。
> v0.2 变更（codex 审 + Claude 复核后用户拍板）：① **部署拓扑**显式化（新增 §1.3，贯通 D6/D7/D8）——FFLOCore在**企业层**（服务端）、工肆桌面端是其 **API 客户端**，模型治理全在FFLOCore侧，桌面端不内嵌；② D2 内核**调用方式照搬 Hermes / OpenClaw**（CLI vs SDK 待调研，§5 未决①）；③ D9 补 Claude Code 跑非 Anthropic 模型的 ToS 灰区 = **私有部署、用户端自担**。
> 范围：工肆 FFLOWork 产品 PRD（已迁至独立 `fflowork` 仓 `docs/PRD.md`）的工程依据（HOW）。定义工肆 harness app 的外壳形态、内核适配层、岗位工作台渲染、插件信任、沙箱与模型出口的架构边界。
> 决策者：J（用户，2026-06-11 拍板 6 条方向 + 4 项问答）。提案：本文。
> 定调（继承FFLOCore [`PRD.md`](../PRD.md)，不可矛盾）：工肆作为**软件产品**可商业分发 + 私有化部署；**模型访问一律 BYO-key、不转售上游**——守FFLOCore「不做对外计费 / 分销」红线。
> 关联：[`0007-routing-engine-in-process.md`](0007-routing-engine-in-process.md)（语义路由 = 工肆模型出口下游）、[`0009-admin-rbac-role-model.md`](0009-admin-rbac-role-model.md)（多租户 / RBAC 复用源，D8）、[`0010-protocol-native-routing.md`](0010-protocol-native-routing.md)（anthropic 协议原生入口 = Claude Code 内核出口指FFLOCore的基础，D6）、[`0016-p5-data-asset-read-layer-and-derivative-governance.md`](0016-p5-data-asset-read-layer-and-derivative-governance.md)（垂类 RAG 数据源，D7）。

---

## 1. 背景（Context）

FFLOCore已是成熟模型中枢，但无终端形态。工肆 FFLOWork 要做一个「类 Claude Desktop / Codex」的桌面 harness，把岗位 AI 工作台落地，功能对标 Codex、易用性对标 WorkBuddy、harness 形态对标 Hermes / OpenClaw，coding 内核尽量复用 Claude Code 能力，岗位由 skill 包 / 插件定义。

本 ADR 要在两个硬约束下定架构：**①闭源商业可分发**（不能引入 copyleft 传染）；**②尽可能 Rust**（点 6，性能）。

### 1.1 承重事实（已联网核实 2026-06-11，gh api 拉 LICENSE 原文）

- **可闭源内核**：Pi（earendil-works/pi，**MIT**，61k★，是 OpenClaw 的底层 agent 栈）、opencode（anomalyco/opencode，MIT，172k★）、Goose/Aider/Cline/Roo/Continue（Apache-2.0）。
- **闭源雷区**：Cherry Studio / Chatbox / Witsy / Opcode（AGPL/GPL，整体 fork 强制开源）；**Crush（FSL-1.1-MIT，含「竞品禁用」条款——做同类 harness 撞枪口）**；Open WebUI（>50 用户品牌锁）；Lobe Chat（派生需商业授权）。
- **Claude Code**：CLI 专有「保留所有权利」、仓库无源码（不可 fork / 打包二进制）；Python Agent SDK = MIT，TS Agent SDK = 专有；**OAuth 仅限原生应用**，Jan 2026 起服务端封杀第三方借订阅 OAuth；**商业条款 D.4「未经批准不得转售 Services」**。FFLOCore已支持 anthropic 协议原生入口（ADR 0010），故 Claude Code 的 `ANTHROPIC_BASE_URL` 可直指FFLOCore。
- **Claude Code 插件 / skill 格式**：定义 command / skill / agent / hook / MCP，**不含任何 GUI 层**。用户举的金融 / 法律 / PM 三个仓均为纯 skill 集合。

### 1.2 已锁定问答（用户 2026-06-11）

岗位 UI = **声明式清单为主 + iframe 逃生舱**；沙箱 = **OS 级起步**；形态 = **桌面单机优先、架构预留多租户**；前端 = **React 生态**。

### 1.3 部署拓扑（用户 2026-06-11 厘清）

FFLOCore部署在**企业层**（服务端）；工肆桌面端是FFLOCore的 **API 客户端**。大模型调用、计费、审核、上游凭证、RBAC 全在**FFLOCore侧**完成，**桌面端不内嵌FFLOCore、不承担模型治理**。下列 D6/D7/D8 据此理解：「复用FFLOCore X」= **经FFLOCore企业层 API 消费 X**，非在桌面端落地 X。

---

## 2. 决策（Decision）

### D0 · 边界 = 自建外壳 + 子进程 / SDK 嵌入内核（不 fork copyleft）

工肆**自建** Tauri 外壳，coding 内核以**子进程 / SDK 调用**方式嵌入。理由：① 整体 fork 任一 AGPL/GPL 桌面壳（Cherry/Chatbox/Opcode）会传染闭源代码；② 子进程 / SDK 边界下，MIT/Apache 内核可保持外壳闭源，义务仅为 NOTICE 署名；③ 自建壳才能做到「岗位插件定制 UI」这种深度定制（fork 别人的壳反而被其 UI 架构绑死）。**禁止**把 Crush（FSL 竞品条款）纳入产品。

### D1 · 外壳技术栈 = Tauri（Rust core）+ React 单份前端

- 桌面 Mac/Win 优先；Tauri 前端本就是 web 技术栈（系统 WebView），**同份 React 前端未来可原样挂 SaaS**，多端一致免费获得。
- 选 React 生态（组件库 / 人手 / iframe 集成最成熟，利插件生态）。
- 点 6（Rust）落点：**后端脊柱全 Rust**（Tauri core + 下列 D2/D5/D7 各引擎）；agent 叶子（Pi=TS、Claude Code=Node、aider=Py）只能子进程，**不强行 Rust 化**；前端是 TS。

### D2 · 内核适配层 = `CodingKernel` trait，默认 Pi，出口指FFLOCore

```rust
pub trait CodingKernel: Send + Sync {
    fn id(&self) -> &str;                                          // "pi"|"opencode"|"claude-code"|"aider"
    async fn spawn(&self, ws: Workspace, cfg: KernelCfg) -> Result<SessionId>;
    async fn send(&self, s: SessionId, msg: UserTurn) -> Result<EventStream>;  // 流式归一事件
    async fn interrupt(&self, s: SessionId) -> Result<()>;
    fn capabilities(&self) -> KernelCaps;
}
```

- 实现把各 agent 原生 stdio / JSON 协议**归一**成统一事件流。**调用方式（CLI 子进程 vs SDK）照搬 Hermes / OpenClaw 既有做法**——它们已验证如何稳定驱动 coding agent，工肆复用其打法、不自创（去风险协议适配脆弱性）；具体 CLI/SDK 形态**待调研**（§5 未决①）。
- **默认对外 = Pi**（MIT + OpenClaw 同源 + skills/themes/MCP 贴岗位 + unified LLM API 指FFLOCore最省事）；备选 opencode；**私有 = Claude Code（BYO-key，热可换）**；aider 备选。
- **D2 不变量**：每个内核启动注入 `base_url = FFLOCore`（接 D6）。Claude Code 经 `ANTHROPIC_BASE_URL → FFLOCore`，**不打包 `claude` 二进制**（只调用户已装的）。
- **Rust 北极星**：长期基于FFLOCore自研纯 Rust agent loop（参考 `pi_agent_rust`，许可证对工肆=纯 MIT，但单人维护不成熟，仅参考）；近期 Pi/opencode 当 shim。

### D3 · 岗位 UI = `workbench.toml` 声明式渲染 + iframe 逃生舱

- **断层根因**：Claude Code 插件格式无 UI 层，必须扩一层。对每个插件目录加**可选** `workbench.toml`（meta / theme / layout / quick_actions / output_renderers / data_sources / permissions / 可选 custom_panel）。
- **声明式为主**：Workbench Engine（Rust）解析 manifest → 驱动前端用**内置组件库白名单**渲染（file_tree / chat / diff_viewer / terminal / data_grid / canvas …）。保证 WorkBuddy 级一致 + 安全 + 高效。
- **iframe 逃生舱**：声明式覆盖不了时，插件声明 `custom_panel`（沙箱 iframe + 权限白名单）。
- **D3 不变量**：① 热门岗位（金融 / 法律 / PM）的 manifest 由工肆出**第一方版本**（社区包不带）；② 无 manifest 的插件从 skill / command **自动推导默认工作台**兜底，绝不空白。

### D4 · 插件信任 = 权限清单 + 安装授权 + 签名

- 复用 **Claude Code plugin/skill 格式**为岗位技能单元。安装来源：from-git（MVP）→ registry（P4）。
- **每插件必带权限清单**（FS / 网络 / 密钥 / MCP）；**安装时授权弹窗**；该清单**同时喂沙箱**（D5）与凭证发放（D7）。
- 签名 / 校验 / 热更 / 干净卸载。**D4 不变量**：未授权能力的调用一律拒绝（fail-closed），不静默放行。

### D5 · 沙箱 = OS 级起步（隔离边界 = 插件权限清单）

- agent 的 FS / shell / 网络执行受 OS 级隔离：macOS seatbelt / `sandbox-exec`，Windows AppContainer / Job objects。
- 隔离参数由 D4 权限清单驱动；越权拒绝 + 提示。
- **升级路径预留**：后续可切每会话容器 / 轻量 VM（金融 / 法律高敏场景）。本期不做（用户问答锁 OS 级起步）。

### D6 · 模型出口 = 全指FFLOCore（唯一 chokepoint）

- 内核 / MCP / 直连请求**全部经FFLOCore的企业层 API**（桌面端不内嵌FFLOCore，见 §1.3）。由此计费（P2b）/ 限流（P2b.3）/ 留存（P3b）/ 审计 / 护栏（P3④）在**FFLOCore侧**天然覆盖工肆全部模型调用，**工肆零重造**。
- Claude Code 经 anthropic 协议原生入口（ADR 0010）指FFLOCore；clawgod 翻译职责被FFLOCore吸收，少一外部依赖。
- **D6 不变量**：工肆不开任何绕过FFLOCore的模型直连旁路。

### D7 · 凭证 / MCP Host / RAG = 复用FFLOCore

- **上游模型凭证 / 计费 / 审核 / RBAC 在FFLOCore企业层**（P2b.4/P2b.5/ADR 0009），桌面端经 API 消费、**不落上游 Key**；仅插件 / MCP / 本地连接器所需**非模型凭证**（如 github token）按需落桌面端 KMS。
- **MCP Host**（Rust，桌面端）：管理插件携带的 MCP server 生命周期 + 沙箱 + per-岗位启停。
- 垂类 RAG 复用FFLOCore P5 读取层（ADR 0016-p5）。

### D8 · 多租户 = 后端预留、前端单机优先

- 前端先单机态；多租户 / RBAC（ADR 0009 三级角色）本就在**FFLOCore企业层**，工肆桌面端经其 API 消费，前端留组织 / 成员 / 共享岗位的 UI 接口**不点亮**。避免首期背多租户 UI 的重量。

### D9 · 许可证 / 商业边界（硬纪律）

- 内核仅用 🟢 permissive（Pi/opencode MIT；Aider/Cline/Goose/Roo/Continue Apache）。**禁** fork AGPL/GPL（Cherry/Chatbox/Witsy/Opcode）；**禁** Crush（FSL 竞品条款）；避开 OpenHands `enterprise/`、Tabby `ee/`。
- **模型访问一律 BYO-key**，不转售上游 / 不 token 分销；不打包 Claude Code 二进制。
- **Claude Code 跑非 Anthropic 模型**（经FFLOCore / clawgod 翻译）是 ToS 灰区：**仅限私有部署、风险由用户端自担**；对外默认内核走 Pi/opencode、不涉此。
- 产品命名 / 品牌不得用 Pi / opencode / Continue 等他方商标，仅 NOTICE 署名。
- **D9 复核纪律**：fork / 引入任一组件前，重新 `gh api repos/OWNER/REPO/license` 核实当前 LICENSE（许可证近一年多变动频繁，本 ADR 的核实日 = 2026-06-11）。

---

## 3. 后果（Consequences）

### 正面

- 闭源边界干净（D0/D9）：外壳闭源 + permissive 内核子进程，零 copyleft 传染。
- FFLOCore复用最大化（D6/D7/D8）：计费 / 限流 / 留存 / 护栏 / 凭证 / 审计 / 多租户全部下沉，工肆只做壳 + 岗位层。
- 岗位可扩展（D3/D4）：第三方按 `workbench.toml` 即产出岗位工作台；技能复用 Claude Code 生态。
- 合规清晰（D9）：BYO-key 避开 Anthropic 转售红线，守FFLOCore定调。

### 负面 / 代价

- **点 6 不彻底**：agent 内核（Pi/CC/aider）非 Rust，只能子进程；真·Rust 内核是长期目标（D2 北极星），非首期。
- **第一方 manifest 成本**（D3）：热门岗位包要工肆补 UI 清单，社区包不带。
- **声明式组件库的表达力上限**：复杂岗位 UI 可能频繁触发 iframe 逃生舱，增加审核 / 安全面（D3/D5 张力）。
- **沙箱 OS 级的隔离强度有限**（D5）：金融 / 法律强隔离需后续容器 / VM。

### 风险与缓解

| 风险 | 缓解 |
|---|---|
| Pi/opencode 等上游许可证 / 维护变动 | D9 复核纪律：引入前重核 LICENSE + 固定 commit SHA |
| Claude Code 凭证政策再变（Anthropic 持续收紧） | 私有内核默认 BYO-key；订阅经 Agent SDK 仅个人非池化用途；构建期重核政策 |
| iframe 逃生舱成为安全缺口 | 严格权限白名单 + 父窗通信审计；逃生舱占比设监控阈 |
| 自建外壳工期 > fork | 用 Tauri + 成熟 React 组件库压缩 P0；先 coding/ECC 自产自销打样 |

---

## 4. 备选方案（Alternatives Considered）

- **整体 fork 一个桌面壳**（LibreChat / Jan / AnythingLLM 均 permissive，可闭源）：上线更快，但被其 UI 架构绑死，做不动「岗位插件定制 UI」这一核心差异化；明星壳里很多又是 AGPL/GPL。→ 驳回，选 D0 自建。
- **岗位 UI 走微前端 / 全 JS bundle 注入**：最灵活，但安全 / 一致性 / 审核成本高，丢 WorkBuddy 级一致感。→ 驳回，选 D3 声明式为主。
- **每会话容器 / VM 沙箱**：隔离最强，但桌面端太重、启动慢。→ 本期驳回，D5 OS 级起步 + 预留升级。
- **内核直接绑死 Claude Code**：功能最强，但 CLI 专有 + 转售红线 + 凭证收紧，对外产品风险高。→ 驳回，选 D2 可插拔 + 对外 Pi 默认。

---

## 5. 未决（Open Questions，留后续 spike / ADR）

1. **内核调用方式（CLI vs SDK）= 先调研 Hermes / OpenClaw 怎么驱动 coding agent，照搬其稳定做法**（P0 前完成；去风险 D2 协议适配脆弱性）。
2. 首个对外内核终定 Pi vs opencode（P0 实测后定）。
3. iframe 逃生舱权限模型细化（剪贴板 / 网络 / 父窗通信白名单）。
4. 插件签名信任链（自建 registry vs sigstore）。
5. 垂类 RAG 数据驻留合规（本地索引 vs 经FFLOCore P5）。
6. 离线可用性边界（本地模型经FFLOCore）。
