import { useCallback, useEffect, useRef, useState } from "react";
import { getMe, getReadyz } from "./api/client";
import { loadSettings, saveSettings, type Settings } from "./api/settings";
import type { AdminCapability, MeResponse, ReadyzResponse } from "./api/types";
import { Dot } from "./components/ui";
import { kernelTone } from "./lib/format";
import { GovernanceView } from "./views/Audit";
import { BreakGlassApprovalView } from "./views/BreakGlass";
import { DashboardView } from "./views/Dashboard";
import { DataFlowView } from "./views/DataFlow";
import { ModelsView } from "./views/Models";
import { OrgCredentialsView } from "./views/OrgCredentials";
import { OrgProviderKeysView } from "./views/OrgProviderKeys";
import { PlaygroundView } from "./views/Playground";
import { RoutingView } from "./views/Routing";
import { SettingsView } from "./views/Settings";
import { TenantsView } from "./views/Tenants";
import { UsageView } from "./views/Usage";

export type ViewKey =
  | "dashboard"
  | "models"
  | "routing"
  | "usage"
  | "dataflow"
  | "tenants"
  | "orgcreds"
  | "orgprovkeys"
  | "breakglass"
  | "governance"
  | "playground"
  | "settings";

/** 控制面 RBAC 功能角色(ADR 0009 → 0014 能力表 → 0015 归属轴)。`owner` 是 **Step 2b 租户最高权**(Tenant-Owner,
 *  仅租户侧出现：运维超集 + 自助管本 org 凭证,无平台强权)。手选下拉仅含 3 个平台档(无 owner)——owner 是真实
 *  租户凭证身份、不可「预览」。实际身份由 `GET /admin/me`(whoami)解析所粘 token 得出,服务端按 token 强制鉴权。 */
export type Role = "superadmin" | "operator" | "auditor" | "owner";

/** whoami 解析出的当前身份(粘 token → `GET /admin/me`)。null = 未粘有效 token / 旧网关无此端点 → 回退手选预览。 */
export interface Identity {
  scope: "platform" | "tenant";
  role: Role;
  /** 租户作用域时为该 org(控制台锁定到它);平台为 null。 */
  orgId: string | null;
  label: string | null;
  capabilities: AdminCapability[];
  actor: string;
}

export interface Conn {
  state: "loading" | "ok" | "down";
  ready?: ReadyzResponse;
  error?: string;
}

interface NavDef {
  key: ViewKey;
  label: string;
  icon: string;
  desc: string;
  group: "console" | "orgmgmt" | "tools";
  /** 进入本视图所需能力(对齐后端能力表);null = 无能力门(本地/低敏,未登录也可达,如设置/概览)。
   *  与 `capAny` 互斥：`cap` = 单能力要求，`capAny` = 多能力 OR。至少一个必须提供。 */
  cap?: AdminCapability | null;
  /** 多能力 OR：持其中任一即放行（如 BYOK: Operate ⊕ ManageOrgCredentials 让运维与 Owner 同台）。 */
  capAny?: AdminCapability[];
  /** 视图核心端点为**平台专属**(providers/routing/强权…租户凭证够不着)→ 对**租户身份**隐藏,
   *  避免客户进了满屏 403 的页。平台身份不受此限。 */
  platformOnly?: boolean;
  /** 仅对**租户身份**额外要求的能力(平台身份不受此限)：用于「平台运维 + 租户 Owner 同台、但租户运维/审计
   *  须挡」的页——平台按 `cap`/`capAny` 放行，租户须**另持**本能力(Owner 专属，如 approve_break_glass /
   *  read_content)。如内容读取审批、数据流程(内容读)：平台运营/Owner 进得来，租户运维/审计挡在外。 */
  tenantCap?: AdminCapability;
}

// 导航能力门(对齐 ADR 0014/0015 能力表 + 归属轴 route_scope):
// - cap=null(设置/概览):本地或低敏,未登录也展示(设置是粘 token 的引导入口,必须始终可达)。
// - cap=operate 且 platformOnly:模型配置 / 路由设置 / 数据流程——核心是平台专属端点,租户身份隐藏。
// - cap=operate 非 platformOnly:密钥管理(单租户结构树,租户运维/Owner 可管本 org)、模型测试(审计看不到)。
// - cap=read_finance:用量统计(审计只读监督/运维/Owner/超管)。 cap=read_audit:治理·审计(审计/运维/Owner/超管)。
// - cap=manage_org_credentials:组织凭证(平台超管 ⊕ 租户 Owner 自助管本 org 下级凭证,Step 2b 新增)。
const NAV: NavDef[] = [
  // ── 控制台：日常运营 + 接入/计量/降本配置 ──
  { key: "dashboard", label: "概览", icon: "◈", desc: "健康 · 运营指标", group: "console", cap: null },
  { key: "models", label: "模型配置", icon: "⬡", desc: "已接入 · 添加模型 · APIKEY修改 · 全模型库", group: "console", cap: "operate", platformOnly: true },
  { key: "tenants", label: "密钥管理", icon: "⚿", desc: "密钥管理 · 组织树 · 预算", group: "console", cap: "operate" },
  // 用量/成本/明细/预算 = ReadFinance(ADR 0014 D4,删 Finance 后):审计(只读监督)/运维/Owner/超管可读。
  { key: "usage", label: "用量统计", icon: "▤", desc: "调用明细 · 成本归因", group: "console", cap: "read_finance" },
  // 路由优化紧随用量统计(看完成本顺势调降本)。
  { key: "routing", label: "路由优化", icon: "⇆", desc: "条件路由 · 语义降本 · off / shadow / live", group: "console", cap: "operate", platformOnly: true },
  // BYOK 设置（ADR 0017 D5 写侧 + Stage 3b Owner 自助）：平台运维代租户配 BYOK key（Operate）⊕ 租户 Owner 自助配
  // 本组织 key（ManageOrgCredentials），任一能力可入。TenantScoped 限租户凭证经 org 谓词只能配本 org。
  {
    key: "orgprovkeys",
    label: "BYOK 设置",
    icon: "⊕",
    desc: "组织专属上游 Key 覆盖",
    group: "console",
    capAny: ["operate", "manage_org_credentials"],
    platformOnly: false,
  },

  // ── 组织管理：组织级凭证 / 数据 / 内容 / 审计 ──
  // 组织凭证(Step 2b):Owner 自助签发/吊销本 org 下级凭证 + 平台超管跨租户 bootstrap。
  { key: "orgcreds", label: "组织凭证", icon: "⚷", desc: "签发 · 吊销本组织管理凭证", group: "orgmgmt", cap: "manage_org_credentials" },
  // 数据流程:请求日志/原文回放(内容读)+ 汇总报告 + 留存设置 + 合规删除(超管)。平台运营(operate)可进;
  // 租户侧仅 Owner(tenantCap=read_content,Step 2c→Owner 直读本组织内容)可进,租户运维/审计挡在外。
  { key: "dataflow", label: "数据流程", icon: "≋", desc: "请求日志 · 原文回放 · 汇总报告 · 留存设置 · 合规删除", group: "orgmgmt", cap: "operate", tenantCap: "read_content" },
  // 内容读取(Step 2c,break-glass consent):平台发起读组织内容 → Owner 审批限时窗口。cap=operate 让平台运营
  // (发起)进得来;租户侧 tenantCap=approve_break_glass 仅 Owner(审批方)可见,租户运维/审计挡在外。
  { key: "breakglass", label: "内容读取", icon: "⚒", desc: "申请及获取组织内容", group: "orgmgmt", cap: "operate", tenantCap: "approve_break_glass" },
  // 审计日志 = ReadAudit:审计/Owner/超管可读。**运维不可读**(已移除 read_audit,退出组织治理)→ 运维自动隐藏本项。
  { key: "governance", label: "治理 · 审计", icon: "⛨", desc: "审计日志(Guardrail/限流)", group: "orgmgmt", cap: "read_audit" },

  // ── 工具 ──
  // 模型测试(Playground)= operate 能力门:审计(只读监督)看不到该页;运维/Owner/超管可见(测模型属操作动作)。
  { key: "playground", label: "模型测试", icon: "✦", desc: "多协议直连测试", group: "tools", cap: "operate" },
  { key: "settings", label: "设置", icon: "⚙", desc: "身份 · 令牌 · 网关", group: "tools", cap: null },
];

const ROLE_LABEL: Record<Role, string> = {
  superadmin: "超级管理员",
  operator: "运维",
  auditor: "审计员(只读)",
  owner: "Owner(组织主)",
};
const ROLE_SCOPE: Record<Role, string> = {
  superadmin: "全部模块,含 GDPR 删除 / RBAC 令牌。内容回放仍须 break-glass 令牌。",
  operator: "管理面除强权删除(模型/路由/密钥/预算写/留存档位)。内容回放须 break-glass 令牌。",
  auditor: "只读监督:审计日志 + 用量/成本(只读) + 目录。不改任何东西、不测模型、不看留存正文。",
  owner: "本组织最高权:密钥/组织树/预算 + 用量·审计只读 + 自助管本组织管理凭证。无平台强权、不碰路由。",
};

/** 各手选角色的能力集(镜像后端 `AdminRole::grants`,仅用于**未登录**时手选预览的导航门;
 *  登录后一律以 whoami 返回的 `identity.capabilities` 为准)。 */
const ROLE_CAPS: Record<Role, AdminCapability[]> = {
  superadmin: ["read_catalog", "read_audit", "read_finance", "operate", "manage_org_credentials", "admin"],
  // 运维：移除 read_audit（退出组织治理，用户拍板）；仍保留 read_finance（用量/成本）。
  operator: ["read_catalog", "read_finance", "operate"],
  auditor: ["read_catalog", "read_audit", "read_finance"],
  // Owner：运维超集 + 自管本组织凭证 + 审批 break-glass + 直读本组织内容（Step 2c→Owner 直读）。
  owner: ["read_catalog", "read_audit", "read_finance", "operate", "manage_org_credentials", "approve_break_glass", "read_content"],
};

/** 导航项对当前身份是否可见。无身份(未登录)→ 回退手选角色预览(保持既有引导,平台默认不限 platformOnly)。 */
function navVisible(n: NavDef, identity: Identity | null, manualRole: Role): boolean {
  if (!identity) {
    if (n.capAny) return n.capAny.some((c) => ROLE_CAPS[manualRole].includes(c));
    return n.cap == null || ROLE_CAPS[manualRole].includes(n.cap);
  }
  // 多能力 OR：持任一即过；单能力 cap 不变。
  if (n.capAny) {
    if (!n.capAny.some((c) => identity.capabilities.includes(c))) return false;
  } else if (n.cap != null && !identity.capabilities.includes(n.cap)) {
    return false;
  }
  // 租户身份:核心平台专属的视图隐藏(否则满屏 403)。
  if (identity.scope === "tenant" && n.platformOnly) return false;
  // 租户身份额外能力门:平台不受限(已按 cap 放行);租户须另持 tenantCap(Owner 专属能力)——
  // 否则租户运维/审计能看到只有 Owner 用得了的页(内容读取审批、数据流程内容读)。
  if (identity.scope === "tenant" && n.tenantCap && !identity.capabilities.includes(n.tenantCap)) {
    return false;
  }
  return true;
}

/** 轮询 /readyz,反映网关连通性 + L4 内核状态。 */
function useConnection(settings: Settings): { conn: Conn; refresh: () => void } {
  const [conn, setConn] = useState<Conn>({ state: "loading" });
  const tick = useRef(0);

  const refresh = useCallback(() => {
    const my = ++tick.current;
    const ctrl = new AbortController();
    const t = setTimeout(() => ctrl.abort(), 6000);
    getReadyz(settings, ctrl.signal)
      .then((ready) => {
        if (my === tick.current) setConn({ state: "ok", ready });
      })
      .catch((e: unknown) => {
        if (my === tick.current)
          setConn({ state: "down", error: e instanceof Error ? e.message : String(e) });
      })
      .finally(() => clearTimeout(t));
  }, [settings]);

  useEffect(() => {
    refresh();
    const id = setInterval(refresh, 5000);
    return () => clearInterval(id);
  }, [refresh]);

  return { conn, refresh };
}

/** 粘了 admin token 后调 `GET /admin/me` 内省身份。token/基址变即重解析;空 token / 401 / 旧网关 404 → null
 *  (回退手选预览)。不轮询(身份低频,只随 token 变)。 */
function useIdentity(settings: Settings): Identity | null {
  const [identity, setIdentity] = useState<Identity | null>(null);
  const tick = useRef(0);

  useEffect(() => {
    const my = ++tick.current;
    if (!settings.adminToken) {
      setIdentity(null);
      return;
    }
    const ctrl = new AbortController();
    getMe(settings, ctrl.signal)
      .then((me: MeResponse) => {
        if (my !== tick.current) return;
        setIdentity({
          scope: me.scope,
          role: me.role,
          orgId: me.org_id,
          label: me.label,
          capabilities: me.capabilities,
          actor: me.actor,
        });
      })
      .catch(() => {
        // 401(token 无效/仅 break-glass)/404(旧网关无 whoami)/网络错 → 回退手选预览。
        if (my === tick.current) setIdentity(null);
      });
    return () => ctrl.abort();
  }, [settings]);

  return identity;
}

const ALL_VIEWS: ViewKey[] = [
  "dashboard", "models", "routing", "usage", "dataflow",
  "tenants", "orgcreds", "orgprovkeys", "breakglass", "governance",
  "playground", "settings",
];

/**
 * 2026-08 项目改名 Pantheon→FFLOCore 的一次性键迁移：新键缺失时回退读旧 `pantheon.*` 键，
 * 读到即搬到新键。旧键**无条件**清（新键已存在时也清）——清扫若只挂在「迁移分支」里，新键一旦
 * 存在旧键就再没有代码路径删得掉，会永久残留（settings.ts 的同类清扫踩过这个坑）。
 * 调用方均已包在 try/catch 里（隐私模式下 localStorage 会抛）。
 */
function readMigrated(key: string, legacyKey: string): string | null {
  const current = localStorage.getItem(key);
  if (current !== null) {
    localStorage.removeItem(legacyKey);
    return current;
  }
  const legacy = localStorage.getItem(legacyKey);
  if (legacy === null) return null;
  localStorage.setItem(key, legacy);
  localStorage.removeItem(legacyKey);
  return legacy;
}

export function App() {
  const [settings, setSettings] = useState<Settings>(() => loadSettings());
  const [view, setView] = useState<ViewKey>(() => {
    try {
      const saved = readMigrated("fflocore.view", "pantheon.view") as ViewKey;
      if (saved && ALL_VIEWS.includes(saved)) {
        // platformOnly 页面 identity 加载前渲染会触发 403 请求，跳过恢复。
        const def = NAV.find((n) => n.key === saved);
        if (!def?.platformOnly) return saved;
      }
    } catch { /* 隐私模式等读不了,忽略 */ }
    return "dashboard";
  });
  const [manualRole, setManualRole] = useState<Role>("superadmin");
  // 移动端侧栏抽屉开合(手机入口)。桌面侧栏常驻、此状态无副作用;窄屏由 CSS 转为离屏抽屉。
  const [navOpen, setNavOpen] = useState(false);
  // 默认浅色;记住用户上次选择(localStorage,缺省即浅色)。
  const [light, setLight] = useState<boolean>(() => {
    try {
      return (readMigrated("fflocore.theme", "pantheon.theme") ?? "light") !== "dark";
    } catch {
      return true;
    }
  });
  const { conn, refresh } = useConnection(settings);
  const identity = useIdentity(settings);

  const updateSettings = useCallback((s: Settings) => {
    setSettings(s);
    saveSettings(s);
  }, []);

  useEffect(() => {
    try { localStorage.setItem("fflocore.view", view); } catch { /* ignore */ }
  }, [view]);

  useEffect(() => {
    document.documentElement.classList.toggle("light", light);
    try {
      localStorage.setItem("fflocore.theme", light ? "light" : "dark");
    } catch {
      /* 隐私模式等写不进,忽略 */
    }
  }, [light]);

  // 移动端抽屉:切换视图后自动收起;打开时按 Esc 关闭(可访问性 + 防止抽屉挡住内容)。
  useEffect(() => {
    setNavOpen(false);
  }, [view]);
  useEffect(() => {
    if (!navOpen) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setNavOpen(false);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [navOpen]);

  // 生效角色:登录则用 whoami 真实角色,否则用手选预览。
  const effectiveRole: Role = identity?.role ?? manualRole;
  // 租户身份锁定 org:org-scoped 视图据此跳过 /admin/orgs(平台专属、租户 403)、直接定到本 org。
  const lockedOrg = identity?.scope === "tenant" ? (identity.orgId ?? undefined) : undefined;

  // 身份/角色变更后,若当前视图不可见,回退到概览。
  const visibleNav = NAV.filter((n) => navVisible(n, identity, manualRole));
  useEffect(() => {
    if (!visibleNav.some((n) => n.key === view)) setView("dashboard");
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [identity, manualRole]);

  const kernel = conn.ready?.kernel ?? (conn.state === "down" ? "不可达" : "…");
  const pillTone =
    conn.state === "down" ? "err" : conn.state === "loading" ? "muted" : kernelTone(kernel);

  const groups: { id: "console" | "orgmgmt" | "tools"; label: string }[] = [
    { id: "console", label: "控制台" },
    { id: "orgmgmt", label: "组织管理" },
    { id: "tools", label: "工具" },
  ];

  return (
    <div className="shell">
      {/* 移动端顶栏:仅窄屏显示(CSS 控制),汉堡按钮开合侧栏抽屉——手机入口。 */}
      <header className="topbar">
        <button
          type="button"
          className="topbar-burger"
          aria-label={navOpen ? "关闭导航菜单" : "打开导航菜单"}
          aria-expanded={navOpen}
          onClick={() => setNavOpen((v) => !v)}
        >
          ☰
        </button>
        <div className="topbar-brand">
          <span className="topbar-mark">枢</span>
          <span className="topbar-name">FFLOCore</span>
        </div>
      </header>

      {/* 抽屉打开时的半透明遮罩(仅移动端),点击关闭。 */}
      {navOpen && (
        <div
          className="nav-backdrop"
          aria-hidden="true"
          onClick={() => setNavOpen(false)}
        />
      )}

      <aside className={`sidebar ${navOpen ? "is-open" : ""}`}>
        <div className="brand">
          <div className="brand-mark">枢</div>
          <div className="brand-text">
            <div className="brand-name">FFLOCore</div>
            <div className="brand-tag">企业级AI中枢</div>
          </div>
        </div>

        <nav className="nav">
          {groups.map((g) => {
            const items = visibleNav.filter((n) => n.group === g.id);
            if (items.length === 0) return null;
            return (
              <div key={g.id}>
                <div className="nav-group-label">{g.label}</div>
                {items.map((item) => (
                  <button
                    key={item.key}
                    className={`nav-item ${view === item.key ? "is-active" : ""}`}
                    onClick={() => {
                      setView(item.key);
                      setNavOpen(false);
                    }}
                  >
                    <span className="nav-icon">{item.icon}</span>
                    <span className="nav-meta">
                      <span className="nav-label">{item.label}</span>
                      <span className="nav-desc">{item.desc}</span>
                    </span>
                  </button>
                ))}
              </div>
            );
          })}
        </nav>

        <div className="sidebar-foot">
          {identity ? (
            // 已登录(whoami 解析成功):展示真实身份,不再手选——服务端按所粘 token 强制鉴权。
            <div className="role-tag">
              <b>
                {identity.scope === "tenant" ? "组织" : "平台"} · {ROLE_LABEL[identity.role]}
              </b>
              {identity.scope === "tenant" && identity.orgId && (
                <>
                  <br />
                  组织 <b>{identity.orgId}</b>
                  {identity.label ? `(${identity.label})` : ""} · 已锁定到本组织
                </>
              )}
              <br />
              {ROLE_SCOPE[identity.role]}
            </div>
          ) : (
            // 未登录(未粘有效 token / 旧网关):回退手选角色预览(仅过滤菜单,实际鉴权仍由服务端按 token 强制)。
            <>
              <label className="field" style={{ gap: 5 }}>
                <span className="field-label" style={{ fontSize: 11 }}>
                  管理角色(预览)
                </span>
                <select
                  className="input"
                  value={manualRole}
                  onChange={(e) => setManualRole(e.target.value as Role)}
                  style={{ padding: "6px 10px", fontSize: 12.5 }}
                >
                  <option value="superadmin">超级管理员</option>
                  <option value="operator">运维</option>
                  <option value="auditor">审计员(只读)</option>
                </select>
              </label>
              <div className="role-tag">
                <b>{ROLE_LABEL[manualRole]}</b> · {ROLE_SCOPE[manualRole]}
                <br />
                未粘有效令牌,菜单按预览角色过滤;粘 token 后将自动识别真实身份。
              </div>
            </>
          )}

          <div className="conn-pill">
            <span className="conn-kernel">模型库</span>
            <span className="conn-status">
              <Dot tone={pillTone} />
              {kernel}
            </span>
            {/* 基址仅在显式配置时展示;同源托管(基址空)不渲染占位横线 */}
            {settings.baseUrl && <span className="conn-target">{settings.baseUrl}</span>}
          </div>

          <button className="btn btn-ghost btn-sm" onClick={() => setLight((v) => !v)}>
            {light ? "◐ 切深色" : "◑ 切浅色"}
          </button>
        </div>
      </aside>

      <main className="content">
        {view === "dashboard" && (
          <DashboardView
            conn={conn}
            settings={settings}
            onRefresh={refresh}
            onGo={setView}
            lockedOrg={lockedOrg}
          />
        )}
        {view === "models" && (
          <ModelsView settings={settings} identity={identity} role={effectiveRole} />
        )}
        {view === "routing" && <RoutingView settings={settings} />}
        {view === "playground" && (
          <PlaygroundView settings={settings} conn={conn} onSave={updateSettings} />
        )}
        {view === "settings" && (
          <SettingsView
            settings={settings}
            onSave={updateSettings}
            onRefresh={refresh}
            identity={identity}
          />
        )}
        {view === "governance" && <GovernanceView settings={settings} lockedOrg={lockedOrg} />}
        {view === "usage" && <UsageView settings={settings} lockedOrg={lockedOrg} />}
        {view === "dataflow" && (
          <DataFlowView settings={settings} role={effectiveRole} lockedOrg={lockedOrg} />
        )}
        {view === "tenants" && (
          <TenantsView settings={settings} lockedOrg={lockedOrg} role={effectiveRole} />
        )}
        {view === "orgcreds" && (
          <OrgCredentialsView settings={settings} identity={identity} lockedOrg={lockedOrg} />
        )}
        {view === "orgprovkeys" && (
          <OrgProviderKeysView settings={settings} lockedOrg={lockedOrg} />
        )}
        {view === "breakglass" && (
          <BreakGlassApprovalView settings={settings} identity={identity} lockedOrg={lockedOrg} />
        )}
      </main>
    </div>
  );
}
