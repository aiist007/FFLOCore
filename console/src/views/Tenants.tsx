import { useCallback, useEffect, useState } from "react";
import {
  createOrg,
  createProject,
  createTeam,
  createJoinCode,
  createVkey,
  deleteBudget,
  deleteOrg,
  getBudgets,
  getOrgProfile,
  getOrgs,
  getRateLimits,
  getTenantTree,
  listJoinCodes,
  putOrgProfile,
  renameOrg,
  renameProject,
  renameTeam,
  revokeJoinCode,
  setBudget,
  setRateLimit,
  setVkeyDisabled,
  updateVkey,
} from "../api/client";
import type { Role } from "../App";
import type { Settings } from "../api/settings";
import type {
  BudgetEntry,
  BudgetsResponse,
  DeleteOrgResponse,
  IssuedJoinCodeResponse,
  IssuedVkeyResponse,
  JoinCodeView,
  OrgProfileResponse,
  ProjectInfo,
  RateLimitRule,
  RateLimitsResponse,
  TeamInfo,
  TenantOrgInfo,
  TenantTreeResponse,
  VirtualKeyInfo,
} from "../api/types";
import {
  Badge,
  Card,
  Combobox,
  CopyButton,
  Empty,
  ErrorBox,
  Field,
  Spinner,
} from "../components/ui";
import { buildVkeyLabels } from "../lib/format";

const SCOPE_LABEL: Record<string, string> = {
  org: "组织",
  team: "部门",
  project: "项目",
  virtual_key: "密钥",
};

const WINDOW_LABEL: Record<string, string> = {
  daily: "日",
  monthly: "月",
};

/** 预算 lookup 键：scope_level + scope_id（与组织树节点一一对齐）。 */
function budgetKey(scopeLevel: string, scopeId: string): string {
  return `${scopeLevel}:${scopeId}`;
}

/** 一条预算的利用率/色调（BudgetTable 与组织树内联共用口径：util≥硬→err、≥软→warn、否则 ok）。 */
function budgetTone(b: BudgetEntry): {
  util: number;
  amount: number;
  spent: number;
  soft: number | null;
  hard: number;
  color: string;
} {
  const amount = Number(b.amount);
  const spent = Number(b.spent);
  const util = amount > 0 ? spent / amount : 0;
  const soft = b.soft_threshold != null ? Number(b.soft_threshold) : null;
  const hard = b.hard_threshold != null ? Number(b.hard_threshold) : 1;
  const tone = util >= hard ? "err" : soft != null && util >= soft ? "warn" : "ok";
  const color =
    tone === "err"
      ? "var(--danger, #e5484d)"
      : tone === "warn"
        ? "var(--forge-yellow, #e8b923)"
        : "var(--atelier-gold, #c9a227)";
  return { util, amount, spent, soft, hard, color };
}

/** 组织树节点右侧的紧凑预算徽标：已用/上限 + 利用率%（按软/硬阈变色）；无预算 → 不渲染。 */
function BudgetInline({ b }: { b: BudgetEntry | undefined }) {
  if (!b) return null;
  const { util, amount, spent, soft, hard, color } = budgetTone(b);
  return (
    <span
      className="mono"
      style={{
        display: "inline-flex",
        alignItems: "center",
        fontSize: 11,
        padding: "1px 8px",
        borderRadius: 999,
        border: `1px solid ${color}`,
        color,
        whiteSpace: "nowrap",
      }}
      title={`预算 ${spent.toFixed(2)} / ${amount.toFixed(2)}（利用率 ${(util * 100).toFixed(1)}%${
        soft != null ? ` · 软阈 ${(soft * 100).toFixed(0)}%` : ""
      } · 硬阈 ${(hard * 100).toFixed(0)}%${
        b.reset_window ? ` · 每${WINDOW_LABEL[b.reset_window] ?? b.reset_window}` : " · 累计"
      }）`}
    >
      预算 {spent.toFixed(2)}/{amount.toFixed(2)} · {(util * 100).toFixed(0)}%
    </span>
  );
}

/** 分层预算表:四层 amount/spent + 利用率进度条(按软/硬阈变色)。
 *  `canManage` 时每行可「编辑」(载入下方设置表单覆盖)/「删除」(DELETE by budget id)。 */
function BudgetTable({
  data,
  canManage,
  writing,
  vkeyLabels,
  onEdit,
  onDelete,
}: {
  data: BudgetsResponse;
  canManage: boolean;
  writing: boolean;
  /** vkey id → 备注名;密钥维预算行用它把裸 id 译成可读名(无 → 回退 id)。 */
  vkeyLabels: Map<string, string>;
  onEdit: (b: BudgetEntry) => void;
  onDelete: (b: BudgetEntry) => void;
}) {
  if (data.budgets.length === 0) {
    return <Empty>该组织未配置分层预算（FFLOCORE_BUDGETS 播种）。</Empty>;
  }
  return (
    <div className="table-wrap">
      <table className="table">
        <thead>
          <tr>
            <th>层级</th>
            <th>作用域</th>
            <th>窗口</th>
            <th className="num">已用 / 上限</th>
            <th style={{ width: 220 }}>利用率</th>
            {canManage && <th>操作</th>}
          </tr>
        </thead>
        <tbody>
          {data.budgets.map((b: BudgetEntry) => {
            const amount = Number(b.amount);
            const spent = Number(b.spent);
            const util = amount > 0 ? spent / amount : 0;
            const soft = b.soft_threshold != null ? Number(b.soft_threshold) : null;
            const hard = b.hard_threshold != null ? Number(b.hard_threshold) : 1;
            const tone =
              util >= hard ? "err" : soft != null && util >= soft ? "warn" : "ok";
            const barColor =
              tone === "err"
                ? "var(--danger, #e5484d)"
                : tone === "warn"
                  ? "var(--forge-yellow, #e8b923)"
                  : "var(--atelier-gold, #c9a227)";
            return (
              <tr key={b.id}>
                <td>
                  <Badge tone="info">{SCOPE_LABEL[b.scope_level] ?? b.scope_level}</Badge>
                </td>
                <td className="mono">
                  {b.scope_level === "virtual_key" && vkeyLabels.get(b.scope_id) ? (
                    <>
                      <span style={{ fontWeight: 600 }}>{vkeyLabels.get(b.scope_id)}</span>{" "}
                      <span className="muted" style={{ fontSize: 11 }}>
                        {b.scope_id}
                      </span>
                    </>
                  ) : (
                    b.scope_id
                  )}
                </td>
                <td>{b.reset_window ? `每${WINDOW_LABEL[b.reset_window] ?? b.reset_window}` : "累计"}</td>
                <td className="num mono">
                  {spent.toFixed(2)} / {amount.toFixed(2)}
                </td>
                <td>
                  <div
                    style={{
                      position: "relative",
                      height: 10,
                      background: "var(--surface-2, rgba(255,255,255,.06))",
                      borderRadius: 5,
                      overflow: "hidden",
                    }}
                    title={`${(util * 100).toFixed(1)}%${soft != null ? ` · 软阈 ${(soft * 100).toFixed(0)}%` : ""} · 硬阈 ${(hard * 100).toFixed(0)}%`}
                  >
                    <div
                      style={{
                        width: `${Math.min(util * 100, 100)}%`,
                        height: "100%",
                        background: barColor,
                      }}
                    />
                  </div>
                  <span className="mono" style={{ fontSize: 11 }}>
                    {(util * 100).toFixed(1)}%
                  </span>
                </td>
                {canManage && (
                  <td>
                    <div style={{ display: "flex", gap: 6 }}>
                      <button
                        className="btn btn-ghost btn-sm"
                        onClick={() => onEdit(b)}
                        disabled={writing}
                        title="载入下方「设置预算」表单,改完点设置即覆盖(幂等 upsert)"
                      >
                        编辑
                      </button>
                      <button
                        className="btn btn-ghost btn-sm"
                        onClick={() => onDelete(b)}
                        disabled={writing}
                        title="删除该条预算"
                      >
                        删除
                      </button>
                    </div>
                  </td>
                )}
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}

/** per-VKey 限流规则表:逐 vkey 标注已配 RPM/TPM(无规则=不限)。不含 Redis 实时滑窗用量。
 *  阶段二：`canEdit` 且限流已启用时,每行可行内热改 RPM/TPM(留空=不限)并保存(PUT /admin/ratelimits/{org})。 */
function RateLimitTable({
  data,
  canEdit,
  writing,
  vkeyLabels,
  onSave,
}: {
  data: RateLimitsResponse;
  canEdit: boolean;
  writing: boolean;
  /** vkey id → 备注名;每行密钥单元用它把裸 id 译成可读名(无 → 回退 id)。 */
  vkeyLabels: Map<string, string>;
  onSave: (vkeyId: string, rpm: number | null, tpm: number | null) => Promise<boolean>;
}) {
  if (data.rules.length === 0) {
    return <Empty>该组织暂无密钥,无限流规则可标注。</Empty>;
  }
  const editable = canEdit && data.enabled;
  return (
    <div className="table-wrap">
      <table className="table">
        <thead>
          <tr>
            <th>密钥</th>
            <th>项目</th>
            <th className="num">RPM</th>
            <th className="num">TPM</th>
            <th>{editable ? "操作" : "规则"}</th>
          </tr>
        </thead>
        <tbody>
          {data.rules.map((r: RateLimitRule) => (
            <RateLimitRow
              // 服务端值入 key：保存成功(值变)→重挂、输入框刷新到新值;保存失败(值不变)→不重挂、保留用户输入。
              key={`${r.vkey_id}:${r.rpm ?? "x"}:${r.tpm ?? "x"}`}
              rule={r}
              label={vkeyLabels.get(r.vkey_id)}
              editable={editable}
              writing={writing}
              onSave={onSave}
            />
          ))}
        </tbody>
      </table>
    </div>
  );
}

/** 限流规则一行：只读展示,或(editable)行内编辑 RPM/TPM + 保存。留空=不限;非负整数校验;无改动/非法禁存。 */
function RateLimitRow({
  rule,
  label,
  editable,
  writing,
  onSave,
}: {
  rule: RateLimitRule;
  /** vkey 备注名;有则首行加粗显示、id 降为副标。 */
  label?: string;
  editable: boolean;
  writing: boolean;
  onSave: (vkeyId: string, rpm: number | null, tpm: number | null) => Promise<boolean>;
}) {
  const [rpm, setRpm] = useState(rule.rpm != null ? String(rule.rpm) : "");
  const [tpm, setTpm] = useState(rule.tpm != null ? String(rule.tpm) : "");
  const [saving, setSaving] = useState(false);

  const vkeyCell = (
    <td className="mono">
      {label ? (
        <>
          <span style={{ fontWeight: 600 }}>{label}</span>{" "}
          <span className="muted" style={{ fontSize: 11 }}>
            ⚿ {rule.vkey_id}
          </span>
        </>
      ) : (
        <>⚿ {rule.vkey_id}</>
      )}
      {rule.disabled && <span className="muted"> (已停用)</span>}
    </td>
  );
  const rowStyle = rule.disabled ? { opacity: 0.5 } : undefined;

  if (!editable) {
    return (
      <tr style={rowStyle}>
        {vkeyCell}
        <td className="mono muted">{rule.project_id}</td>
        <td className="num mono">
          {rule.rpm != null ? rule.rpm.toLocaleString() : <span className="muted">不限</span>}
        </td>
        <td className="num mono">
          {rule.tpm != null ? rule.tpm.toLocaleString() : <span className="muted">不限</span>}
        </td>
        <td>
          {rule.configured ? <Badge tone="info">已配</Badge> : <Badge tone="muted">无规则</Badge>}
        </td>
      </tr>
    );
  }

  // 解析输入：空白 → null(不限);非负整数 → number;非法 → undefined(禁存)。
  const parseLimit = (s: string): number | null | undefined => {
    const t = s.trim();
    if (t === "") return null;
    if (!/^\d+$/.test(t)) return undefined;
    return Number(t);
  };
  const rpmVal = parseLimit(rpm);
  const tpmVal = parseLimit(tpm);
  const valid = rpmVal !== undefined && tpmVal !== undefined;
  const dirty = (rule.rpm ?? null) !== (rpmVal ?? null) || (rule.tpm ?? null) !== (tpmVal ?? null);

  const numInput = (val: string, set: (v: string) => void) => (
    <input
      className="input mono"
      type="text"
      inputMode="numeric"
      style={{ height: 26, fontSize: 12, width: 96, padding: "2px 8px", textAlign: "right" }}
      value={val}
      placeholder="不限"
      onChange={(e) => set(e.target.value)}
      disabled={writing || saving}
      spellCheck={false}
    />
  );

  async function save() {
    if (!valid || !dirty) return;
    setSaving(true);
    try {
      await onSave(rule.vkey_id, rpmVal ?? null, tpmVal ?? null);
    } finally {
      setSaving(false);
    }
  }

  return (
    <tr style={rowStyle}>
      {vkeyCell}
      <td className="mono muted">{rule.project_id}</td>
      <td className="num">{numInput(rpm, setRpm)}</td>
      <td className="num">{numInput(tpm, setTpm)}</td>
      <td>
        <button
          className="btn btn-primary btn-sm"
          onClick={save}
          disabled={writing || saving || !valid || !dirty}
        >
          {saving ? "保存中…" : "保存"}
        </button>
        {!valid && (
          <span className="muted" style={{ marginLeft: 6, fontSize: 11 }}>
            须为非负整数或留空
          </span>
        )}
      </td>
    </tr>
  );
}

/** RFC3339 → 本地 `YYYY-MM-DD`;解析失败回退原串。 */
function fmtDate(iso: string): string {
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso;
  const p = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())}`;
}

/** vkey 预算补丁：`undefined`=不动预算 / `null`=删除该 vkey 预算 / 对象=upsert（amount 必填，阈值/窗口可空）。 */
type BudgetPatch =
  | { amount: string; soft?: string; hard?: string; window?: string }
  | null
  | undefined;

interface VkeyOps {
  onToggle: (id: string, disabled: boolean) => void;
  /** 返成败:行内编辑器据此决定是否收起(失败不收,留原位纠错)。`budget` 见 [`BudgetPatch`]。 */
  onEdit: (
    id: string,
    payload: {
      team_id: string;
      project_id: string;
      allowed_models: string[];
      label: string;
      budget?: BudgetPatch;
    },
  ) => Promise<boolean>;
  /** 本用户全部部门 / 项目,供编辑时改归属用下拉。 */
  teams: TeamInfo[];
  projects: ProjectInfo[];
  busy: boolean;
}

/** 某项目下的密钥列表(白名单 / 启停 / 预算 / 时刻;**无 key_hash**)。`ops` 提供停用/启用 + 编辑(改部门/项目/白名单/预算)。
 *  `budgetByKey` 提供 `virtual_key:<id>` → 该 vkey 预算（树内联显示 + 编辑预填）。 */
function VKeyList({
  vkeys,
  ops,
  budgetByKey,
}: {
  vkeys: VirtualKeyInfo[];
  ops: VkeyOps;
  budgetByKey: Map<string, BudgetEntry>;
}) {
  const [editingId, setEditingId] = useState<string | null>(null);
  if (vkeys.length === 0) {
    return <p className="note" style={{ margin: "4px 0 0 18px" }}>（无密钥）</p>;
  }
  return (
    <div className="table-wrap" style={{ marginTop: 6 }}>
      <table className="table">
        <thead>
          <tr>
            <th>密钥</th>
            <th>状态</th>
            <th>模型白名单</th>
            <th>预算</th>
            <th>创建</th>
            <th>操作</th>
          </tr>
        </thead>
        <tbody>
          {vkeys.map((k) =>
            editingId === k.id ? (
              <VKeyEditRow
                key={k.id}
                vkey={k}
                ops={ops}
                budget={budgetByKey.get(budgetKey("virtual_key", k.id))}
                onDone={() => setEditingId(null)}
              />
            ) : (
              <tr key={k.id}>
                <td>
                  {k.label ? (
                    <div style={{ fontWeight: 600, marginBottom: 2 }}>{k.label}</div>
                  ) : (
                    <div className="muted" style={{ fontSize: 11, marginBottom: 2 }}>（未命名）</div>
                  )}
                  <div className="mono">⚿ {k.id}</div>
                  <div style={{ display: "flex", gap: 4, marginTop: 3, flexWrap: "wrap" }}>
                    {ops.teams.find((t) => t.id === k.team_id) && (
                      <Badge tone="muted">部门:{ops.teams.find((t) => t.id === k.team_id)!.name}</Badge>
                    )}
                    {ops.projects.find((p) => p.id === k.project_id) && (
                      <Badge tone="muted">项目:{ops.projects.find((p) => p.id === k.project_id)!.name}</Badge>
                    )}
                  </div>
                </td>
                <td>
                  {k.disabled ? (
                    <Badge tone="err">已停用</Badge>
                  ) : (
                    <Badge tone="ok">启用</Badge>
                  )}
                </td>
                <td>
                  {k.allowed_models.length === 0 ? (
                    <span className="muted">全部（无限制）</span>
                  ) : (
                    <span style={{ display: "inline-flex", gap: 4, flexWrap: "wrap" }}>
                      {k.allowed_models.map((m) => (
                        <Badge key={m} tone="info">
                          {m}
                        </Badge>
                      ))}
                    </span>
                  )}
                </td>
                <td>
                  {budgetByKey.get(budgetKey("virtual_key", k.id)) ? (
                    <BudgetInline b={budgetByKey.get(budgetKey("virtual_key", k.id))} />
                  ) : (
                    <span className="muted" style={{ fontSize: 11 }}>未设</span>
                  )}
                </td>
                <td className="mono nowrap">{fmtDate(k.created_at)}</td>
                <td style={{ display: "flex", gap: 6 }}>
                  <button
                    className="btn btn-ghost btn-sm"
                    onClick={() => setEditingId(k.id)}
                    disabled={ops.busy}
                  >
                    编辑
                  </button>
                  <button
                    className="btn btn-ghost btn-sm"
                    onClick={() => ops.onToggle(k.id, !k.disabled)}
                    disabled={ops.busy}
                  >
                    {k.disabled ? "启用" : "停用"}
                  </button>
                </td>
              </tr>
            ),
          )}
        </tbody>
      </table>
    </div>
  );
}

/** vkey 行内编辑器:改部门 / 项目 / 模型白名单 / **本 vkey 预算**(明文不可改;轮换走停用+重签)。
 *  保存调 updateVkey;预算填了即 upsert、清空了(原有则删)。预算上限留空且原无预算=不动。 */
function VKeyEditRow({
  vkey,
  ops,
  budget,
  onDone,
}: {
  vkey: VirtualKeyInfo;
  ops: VkeyOps;
  budget: BudgetEntry | undefined;
  onDone: () => void;
}) {
  const [team, setTeam] = useState(vkey.team_id);
  const [project, setProject] = useState(vkey.project_id);
  const [label, setLabel] = useState(vkey.label);
  const [models, setModels] = useState(vkey.allowed_models.join(", "));
  // 预算字段预填现值（无预算则空，新增预算窗口默认每月；已有累计预算保留累计）。
  const [bAmount, setBAmount] = useState(budget ? budget.amount : "");
  const [bSoft, setBSoft] = useState(budget?.soft_threshold ?? "");
  const [bHard, setBHard] = useState(budget?.hard_threshold ?? "");
  const [bWindow, setBWindow] = useState(budget ? (budget.reset_window ?? "none") : "monthly");
  const projectsForTeam = ops.projects.filter((p) => !team || p.team_id === team);

  function budgetPatch(): BudgetPatch {
    const amt = bAmount.trim();
    if (amt) {
      return {
        amount: amt,
        soft: bSoft.trim() || undefined,
        hard: bHard.trim() || undefined,
        window: bWindow,
      };
    }
    // 上限留空：原本有预算 → 删除该 vkey 预算；原本无 → 不动。
    return budget ? null : undefined;
  }

  async function save() {
    const allowed_models = models
      .split(",")
      .map((m) => m.trim())
      .filter(Boolean);
    // 只在写成功后收起编辑器;失败则留在原位,错误经父级消息展示,用户可改后重试(grok 复核 P2)。
    const ok = await ops.onEdit(vkey.id, {
      team_id: team,
      project_id: project,
      allowed_models,
      label: label.trim(),
      budget: budgetPatch(),
    });
    if (ok) onDone();
  }

  const numStyle = { width: 88, height: 26, fontSize: 12, padding: "2px 8px" } as const;

  return (
    <tr>
      <td className="mono">⚿ {vkey.id}</td>
      <td colSpan={3}>
        <div style={{ display: "flex", gap: 6, flexWrap: "wrap" }}>
          <input
            className="input"
            style={{ width: "auto", minWidth: 120 }}
            value={label}
            onChange={(e) => setLabel(e.target.value)}
            placeholder="名称(如使用人/用途)"
            spellCheck={false}
          />
          <select
            className="input"
            style={{ width: "auto" }}
            value={team}
            onChange={(e) => {
              setTeam(e.target.value);
              const p0 = ops.projects.find((p) => p.team_id === e.target.value);
              setProject(p0?.id ?? "");
            }}
          >
            {ops.teams.map((t) => (
              <option key={t.id} value={t.id}>
                部门:{t.name}
              </option>
            ))}
          </select>
          <select
            className="input"
            style={{ width: "auto" }}
            value={project}
            onChange={(e) => setProject(e.target.value)}
          >
            {projectsForTeam.length === 0 && <option value="">（无项目）</option>}
            {projectsForTeam.map((p) => (
              <option key={p.id} value={p.id}>
                项目:{p.name}
              </option>
            ))}
          </select>
          <input
            className="input mono"
            style={{ flex: 1, minWidth: 160 }}
            value={models}
            onChange={(e) => setModels(e.target.value)}
            placeholder="模型白名单(逗号分隔,空=不限)"
            spellCheck={false}
          />
        </div>
        {/* 预算行：上限留空=不设/清除该 vkey 预算；填了=按软/硬阈 upsert。 */}
        <div style={{ display: "flex", gap: 6, flexWrap: "wrap", alignItems: "center", marginTop: 6 }}>
          <span className="muted" style={{ fontSize: 12 }}>预算</span>
          <input
            className="input mono"
            style={{ ...numStyle, width: 110 }}
            value={bAmount}
            onChange={(e) => setBAmount(e.target.value)}
            placeholder="上限(空=不设)"
            spellCheck={false}
          />
          <select
            className="input"
            style={{ width: "auto", height: 26, fontSize: 12, padding: "2px 8px" }}
            value={bWindow}
            onChange={(e) => setBWindow(e.target.value)}
          >
            <option value="monthly">每月</option>
            <option value="daily">每日</option>
            <option value="none">累计</option>
          </select>
          <input
            className="input mono"
            style={numStyle}
            value={bSoft}
            onChange={(e) => setBSoft(e.target.value)}
            placeholder="软阈"
            spellCheck={false}
          />
          <input
            className="input mono"
            style={numStyle}
            value={bHard}
            onChange={(e) => setBHard(e.target.value)}
            placeholder="硬阈"
            spellCheck={false}
          />
          {budget && !bAmount.trim() && (
            <span className="muted" style={{ fontSize: 11 }}>留空保存=删除该 vkey 预算</span>
          )}
        </div>
      </td>
      <td className="mono nowrap">{fmtDate(vkey.created_at)}</td>
      <td style={{ display: "flex", gap: 6 }}>
        <button
          className="btn btn-primary btn-sm"
          onClick={save}
          disabled={ops.busy || !team || !project}
        >
          保存
        </button>
        <button className="btn btn-ghost btn-sm" onClick={onDone} disabled={ops.busy}>
          取消
        </button>
      </td>
    </tr>
  );
}

/** 树内联改名控制器（org/team/project 共用;一次只编辑一个节点）。
 *  name 是展示字段可改;id（slug）是账本/审计归因键**不可改**——填错只能删了重建。 */
interface RenameCtl {
  active: { kind: "org" | "team" | "project"; id: string; name: string } | null;
  start: (kind: "org" | "team" | "project", id: string, name: string) => void;
  change: (name: string) => void;
  submit: () => void;
  cancel: () => void;
  busy: boolean;
}

/** 名称 + 改名入口：命中编辑态切内联输入（Enter 保存 / Esc 取消）,否则名称旁挂 ✎。 */
function NameWithRename({
  kind,
  id,
  name,
  bold = false,
  rename,
}: {
  kind: "org" | "team" | "project";
  id: string;
  name: string;
  bold?: boolean;
  rename: RenameCtl;
}) {
  const act = rename.active;
  if (act && act.kind === kind && act.id === id) {
    return (
      <span style={{ display: "inline-flex", alignItems: "center", gap: 6 }}>
        <input
          className="input mono"
          style={{ height: 26, fontSize: 12, width: 200, padding: "2px 8px" }}
          value={act.name}
          autoFocus
          onChange={(e) => rename.change(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter") rename.submit();
            if (e.key === "Escape") rename.cancel();
          }}
          disabled={rename.busy}
          spellCheck={false}
        />
        <button className="btn btn-primary btn-sm" onClick={rename.submit} disabled={rename.busy}>
          保存
        </button>
        <button className="btn btn-ghost btn-sm" onClick={rename.cancel} disabled={rename.busy}>
          取消
        </button>
      </span>
    );
  }
  return (
    <span style={{ display: "inline-flex", alignItems: "center", gap: 4 }}>
      <span className="mono" style={bold ? { fontWeight: 600 } : undefined}>
        {name}
      </span>
      <button
        className="btn btn-ghost btn-sm"
        style={{ padding: "0 6px", lineHeight: 1.4 }}
        title="改显示名（id/slug 是归因键,不可改）"
        onClick={() => rename.start(kind, id, name)}
        disabled={rename.busy}
      >
        ✎
      </button>
    </span>
  );
}

/** 一个部门下的项目（每项目挂其密钥）。`budgetByKey` 提供项目自身 + 其下 vkey 的预算用量。 */
function ProjectBlock({
  project,
  vkeys,
  ops,
  rename,
  budgetByKey,
}: {
  project: ProjectInfo;
  vkeys: VirtualKeyInfo[];
  ops: VkeyOps;
  rename: RenameCtl;
  budgetByKey: Map<string, BudgetEntry>;
}) {
  return (
    <div style={{ margin: "10px 0 0 18px", paddingLeft: 12, borderLeft: "1px solid var(--hairline, #2a2a2a)" }}>
      <div style={{ display: "flex", alignItems: "center", gap: 8 }}>
        <span className="mono">▤</span>
        <NameWithRename kind="project" id={project.id} name={project.name} rename={rename} />
        <span className="mono muted" style={{ fontSize: 11 }}>
          {project.id}
        </span>
        <Badge tone="muted">{vkeys.length} key</Badge>
        <BudgetInline b={budgetByKey.get(budgetKey("project", project.id))} />
      </div>
      <VKeyList vkeys={vkeys} ops={ops} budgetByKey={budgetByKey} />
    </div>
  );
}

/** 组织树:组织根 → 部门 → 项目 → 密钥嵌套。`ops` 提供 vkey 停用/启用,`rename` 提供三层改名,
 *  `budgets` 提供四层预算用量（按 scope_level:scope_id 内联到对应节点右侧）。 */
function TenantTree({
  data,
  ops,
  rename,
  budgets,
}: {
  data: TenantTreeResponse;
  ops: VkeyOps;
  rename: RenameCtl;
  budgets: BudgetEntry[];
}) {
  const budgetByKey = new Map<string, BudgetEntry>(
    budgets.map((b) => [budgetKey(b.scope_level, b.scope_id), b]),
  );
  const projectsByTeam = new Map<string, ProjectInfo[]>();
  for (const p of data.projects) {
    const arr = projectsByTeam.get(p.team_id) ?? [];
    arr.push(p);
    projectsByTeam.set(p.team_id, arr);
  }
  const vkeysByProject = new Map<string, VirtualKeyInfo[]>();
  for (const k of data.vkeys) {
    const arr = vkeysByProject.get(k.project_id) ?? [];
    arr.push(k);
    vkeysByProject.set(k.project_id, arr);
  }

  const empty = data.teams.length === 0 && data.projects.length === 0 && data.vkeys.length === 0;

  return (
    <div>
      {/* 组织根行:树空时也渲染——组织改名入口不依赖子结构存在。 */}
      {data.org && (
        <div style={{ display: "flex", alignItems: "center", gap: 8, marginBottom: 14 }}>
          <span className="mono" style={{ fontWeight: 600 }}>
            ⛁
          </span>
          <NameWithRename kind="org" id={data.org_id} name={data.org.name} bold rename={rename} />
          <span className="mono muted" style={{ fontSize: 11 }}>
            {data.org_id}
          </span>
          <Badge tone="muted">组织</Badge>
          <BudgetInline b={budgetByKey.get(budgetKey("org", data.org_id))} />
        </div>
      )}
      {empty ? (
        <Empty>该组织暂无部门 / 项目 / 密钥。</Empty>
      ) : (
        data.teams.map((team) => {
          const projects = projectsByTeam.get(team.id) ?? [];
          return (
            <div key={team.id} style={{ marginBottom: 16 }}>
              <div style={{ display: "flex", alignItems: "center", gap: 8 }}>
                <span className="mono" style={{ fontWeight: 600 }}>
                  ⬡
                </span>
                <NameWithRename kind="team" id={team.id} name={team.name} bold rename={rename} />
                <span className="mono muted" style={{ fontSize: 11 }}>
                  {team.id}
                </span>
                <Badge tone="muted">{projects.length} 项目</Badge>
                <BudgetInline b={budgetByKey.get(budgetKey("team", team.id))} />
              </div>
              {projects.length === 0 ? (
                <p className="note" style={{ margin: "4px 0 0 18px" }}>（无项目）</p>
              ) : (
                projects.map((p) => (
                  <ProjectBlock
                    key={p.id}
                    project={p}
                    vkeys={vkeysByProject.get(p.id) ?? []}
                    ops={ops}
                    rename={rename}
                    budgetByKey={budgetByKey}
                  />
                ))
              )}
            </div>
          );
        })
      )}
    </div>
  );
}

/** 密钥管理视图:读 + 管某用户组织树(Org→Team→Project→VirtualKey)——新建/编辑(改部门/项目/白名单)/停用。
 *  经 admin bearer 门(≥operator)+ org 行级隔离;密钥不含 key_hash(明文仅签发时回显一次)。 */
export function TenantsView({
  settings,
  lockedOrg,
  role,
}: {
  settings: Settings;
  lockedOrg?: string;
  role: Role;
}) {
  const [org, setOrg] = useState(lockedOrg ?? "");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [data, setData] = useState<TenantTreeResponse | null>(null);
  const [budgets, setBudgets] = useState<BudgetsResponse | null>(null);
  const [rateLimits, setRateLimits] = useState<RateLimitsResponse | null>(null);

  // 删除组织（superadmin，不可逆）：展开确认面板 + 重输 org_id 二次确认 + 清留存/强制开关。
  const [showDelete, setShowDelete] = useState(false);
  const [delConfirm, setDelConfirm] = useState("");
  const [delPurge, setDelPurge] = useState(true);
  const [delForce, setDelForce] = useState(false);
  // 预览快照(#343 dry-run 线,姿势同 DiscoveryWizard)：res 与**发起时的参数(org/purge/force)**成对存——
  // 确认落地发快照参数而非重读勾选,杜绝「预览在途时改勾选 → 落地未经预览的参数组合」(审的就是落的)。
  const [delPreview, setDelPreview] = useState<{
    res: DeleteOrgResponse;
    params: { org: string; purgeContent: boolean; force: boolean };
  } | null>(null);

  // 勾选/组织树变化 → 预览作废(预览是对「当时参数+当时树」算的)。依赖 data **对象引用**而非
  // org_id 字符串:同 org 下页内其它写操作(建部门/签发密钥等)经 runWrite 刷新树也换引用,一并
  // 作废——否则陈旧预览下落地会删掉未展示的资源(codex P2)。他端并发漂移由服务端落地重闸兜底。
  useEffect(() => {
    setDelPreview(null);
  }, [delPurge, delForce, data]);

  // 组织下拉:列全部用户(GET /admin/orgs,auditor+ 只读)供「检索条件」直接选现有用户,免手填 org_id。
  // 拉取失败 / 未配 token / 暂无用户 → 回退手填输入框(fail-open,不挡用)。
  const [orgList, setOrgList] = useState<TenantOrgInfo[]>([]);
  const [orgsError, setOrgsError] = useState<string | null>(null);

  const loadOrgs = useCallback(
    (signal?: AbortSignal) => {
      // 锁定 org(租户身份)：跳过 /admin/orgs(平台专属、租户 403),组织已固定为本 org。
      if (lockedOrg || !settings.adminToken) {
        setOrgList([]);
        setOrgsError(null);
        return;
      }
      getOrgs(settings, signal)
        .then((res) => {
          setOrgList(res.orgs);
          setOrgsError(null);
        })
        .catch((e: unknown) => {
          if (signal?.aborted) return; // 卸载/重渲染触发的 abort 不是真错误
          setOrgList([]);
          setOrgsError(e instanceof Error ? e.message : String(e));
        });
    },
    [settings, lockedOrg],
  );

  useEffect(() => {
    const ctrl = new AbortController();
    loadOrgs(ctrl.signal);
    return () => ctrl.abort();
  }, [loadOrgs]);

  // 租户身份锁定 org 时强制同步(身份在已停留本视图时才解析出来的情形)。
  useEffect(() => {
    if (lockedOrg) setOrg(lockedOrg);
  }, [lockedOrg]);

  // 建用户结构表单。
  const [newOrgId, setNewOrgId] = useState("");
  const [newOrgName, setNewOrgName] = useState("");
  const [newTeamId, setNewTeamId] = useState("");
  const [newTeamName, setNewTeamName] = useState("");
  const [newProjId, setNewProjId] = useState("");
  const [newProjName, setNewProjName] = useState("");
  const [newProjTeam, setNewProjTeam] = useState("");
  const [writing, setWriting] = useState(false);

  // 签发密钥表单 + 一次性明文。
  const [vkLabel, setVkLabel] = useState("");
  const [vkTeam, setVkTeam] = useState("");
  const [vkProject, setVkProject] = useState("");
  const [vkModels, setVkModels] = useState("");
  const [issued, setIssued] = useState<IssuedVkeyResponse | null>(null);
  // 签发时可选的该 vkey 预算（上限留空=不设；窗口默认每月，软/硬阈可空）。
  const [vkBudget, setVkBudget] = useState("");
  const [vkBudgetWindow, setVkBudgetWindow] = useState("monthly");
  const [vkBudgetSoft, setVkBudgetSoft] = useState("");
  const [vkBudgetHard, setVkBudgetHard] = useState("");

  // 设置预算表单。
  const [bScope, setBScope] = useState("org");
  const [bScopeId, setBScopeId] = useState("");
  const [bAmount, setBAmount] = useState("");
  const [bSoft, setBSoft] = useState("");
  const [bHard, setBHard] = useState("");
  const [bWindow, setBWindow] = useState("monthly");

  /** 加载某 org 的树 + 预算 + 限流规则。 */
  async function load(o: string) {
    const [tree, budgetRes, rateLimitRes] = await Promise.all([
      getTenantTree(settings, o),
      getBudgets(settings, o),
      getRateLimits(settings, o),
    ]);
    setData(tree);
    setBudgets(budgetRes);
    setRateLimits(rateLimitRes);
  }

  async function search() {
    if (!org.trim()) {
      setError("请填写组织 ID（org_id）—— 组织按行级隔离,须指定要检索哪个组织。");
      return;
    }
    setBusy(true);
    setError(null);
    setNotice(null);
    try {
      await load(org.trim());
    } catch (err) {
      setData(null);
      setBudgets(null);
      setRateLimits(null);
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  }

  /** 写操作包装:清提示 → 执行 → 成功提示 + 刷新目标 org 树 → 错误冒泡。
   *  `refreshOrg` 显式传刷新目标(建 org 时传新 id——`setOrg` 是异步的,闭包里的 `org`
   *  仍是旧值,不能据它刷新,codex 复核 P2);省略则刷当前 `org` 字段。 */
  async function runWrite(action: () => Promise<string>, refreshOrg?: string): Promise<boolean> {
    setWriting(true);
    setError(null);
    setNotice(null);
    try {
      const msg = await action();
      setNotice(msg);
      const target = (refreshOrg ?? org).trim();
      if (target) await load(target);
      return true;
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
      return false;
    } finally {
      setWriting(false);
    }
  }

  async function onCreateOrg() {
    if (!newOrgId.trim() || !newOrgName.trim()) {
      setError("建组织：id 与名称均必填。");
      return;
    }
    const id = newOrgId.trim();
    await runWrite(async () => {
      await createOrg(settings, id, newOrgName.trim());
      setNewOrgId("");
      setNewOrgName("");
      setOrg(id); // 建好即切到该 org（刷新目标经 refreshOrg=id 显式传,不靠此异步 set）
      loadOrgs(); // 刷新检索下拉,纳入刚建的用户
      return `已建组织 ${id}。`;
    }, id);
  }

  /** 第一步:dry-run 预览删除影响——服务端只读算级联影响面(将删部门/项目/密钥数、留存清除与否、
   *  配置类别数)与按当前参数**将拦截落地的护栏**(`blockers`),不删任何数据(#343)。预览豁免 confirm
   *  (正是给输入 confirm 前的人看的)。参数在发起时快照,与响应成对入 delPreview——落地永远用这份快照。 */
  async function onPreviewDeleteOrg() {
    const loadedOrg = data?.org_id;
    if (!loadedOrg) return;
    const params = { org: loadedOrg, purgeContent: delPurge, force: delForce };
    setWriting(true);
    setError(null);
    setNotice(null);
    try {
      const res = await deleteOrg(settings, params.org, {
        confirm: "",
        purgeContent: params.purgeContent,
        force: params.force,
        dryRun: true,
      });
      setDelPreview({ res, params });
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setWriting(false);
    }
  }

  /** 第二步:删整组织（superadmin，不可逆）——发**预览快照的参数原文**(非重读勾选)。服务端落地时
   *  重读组织树、按原序重闸(活跃资源闸/留存配置闸),预览后状态漂移(如新启用了 vkey)仍会被拒,无需
   *  版本回带。不走 runWrite：删后组织已不存在,不能 reload（会 404），故清树 + 重置搜索 + 刷下拉,
   *  并以回执汇报级联清除结果。绑快照 org（非可变搜索框）。 */
  async function onDeleteOrg() {
    if (!delPreview) return;
    const { org: targetOrg, purgeContent, force } = delPreview.params;
    setWriting(true);
    setError(null);
    setNotice(null);
    try {
      const r = await deleteOrg(settings, targetOrg, {
        confirm: delConfirm.trim(),
        purgeContent,
        force,
      });
      // 组织已删:清当前树 + 重置搜索/确认态 + 刷新下拉（不 reload 已删 org）。
      setData(null);
      setBudgets(null);
      setRateLimits(null);
      setOrg("");
      setShowDelete(false);
      setDelConfirm("");
      setDelForce(false);
      setDelPurge(true);
      setDelPreview(null);
      loadOrgs();
      setNotice(
        `已删除组织 ${r.org_id}：${r.teams_deleted} 部门 / ${r.projects_deleted} 项目 / ` +
          `${r.vkeys_deleted} 密钥；留存内容${
            r.content_purged ? `已清(S3 ${r.s3_objects_deleted} 对象)` : "未清"
          }；配置文件清 ${r.config_rows_cleaned} 类。审计已记录(action=org.delete)。`,
      );
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
      // 落地被拒(护栏/确认不符等)→ 预览已不可信,退回第一步重新预览。
      setDelPreview(null);
    } finally {
      setWriting(false);
    }
  }

  // 对**已载组织树**的写一律绑 data.org_id(已加载用户),不读可变搜索字段 org——
  // 否则载入 A 后编辑搜索框、再点树内/表单写,会打到改后的 org 值(404/冲突,甚至错用户;codex 复核 P2)。

  async function onCreateTeam() {
    const loadedOrg = data?.org_id;
    if (!loadedOrg || !newTeamId.trim() || !newTeamName.trim()) {
      setError("建部门：需先检索某 org，且 id 与名称必填。");
      return;
    }
    await runWrite(async () => {
      const t = await createTeam(settings, loadedOrg, newTeamId.trim(), newTeamName.trim());
      setNewTeamId("");
      setNewTeamName("");
      return `已在 ${loadedOrg} 下建部门 ${t.id}。`;
    }, loadedOrg);
  }

  async function onCreateProject() {
    const loadedOrg = data?.org_id;
    if (!loadedOrg || !newProjTeam.trim() || !newProjId.trim() || !newProjName.trim()) {
      setError("建项目：需 org、部门、id 与名称均填。");
      return;
    }
    await runWrite(async () => {
      const p = await createProject(
        settings,
        loadedOrg,
        newProjTeam.trim(),
        newProjId.trim(),
        newProjName.trim(),
      );
      setNewProjId("");
      setNewProjName("");
      return `已在部门 ${newProjTeam.trim()} 下建项目 ${p.id}。`;
    }, loadedOrg);
  }

  async function onCreateVkey() {
    const loadedOrg = data?.org_id;
    if (!loadedOrg || !vkTeam.trim() || !vkProject.trim()) {
      setError("签发密钥：需 org、部门、项目均填。");
      return;
    }
    const allowed_models = vkModels
      .split(",")
      .map((m) => m.trim())
      .filter(Boolean);
    const budgetAmount = vkBudget.trim();
    await runWrite(async () => {
      // id 由服务端铸造（不透明、无业务语义）；前端不再生成/提交 id。
      const res = await createVkey(settings, loadedOrg, {
        team_id: vkTeam.trim(),
        project_id: vkProject.trim(),
        allowed_models,
        label: vkLabel.trim(),
      });
      // 先回显一次性明文并清表单——**绝不能被后续 setBudget 失败吞掉**（密钥已铸造、明文只此一次，
      // 预算操作失败不该让用户永久丢 key；claude -p 审查 H1）。
      setIssued(res);
      setVkLabel("");
      setVkModels("");
      setVkBudget("");
      setVkBudgetSoft("");
      setVkBudgetHard("");
      let budgetNote = "";
      // 填了上限即给新 vkey 设预算（scope=virtual_key，绑真实 id）；预算失败软提示、不回滚已签发的 key。
      if (budgetAmount) {
        try {
          await setBudget(settings, loadedOrg, {
            scope_level: "virtual_key",
            scope_id: res.id,
            amount: budgetAmount,
            soft_threshold: vkBudgetSoft.trim() || undefined,
            hard_threshold: vkBudgetHard.trim() || undefined,
            reset_window: vkBudgetWindow,
          });
          budgetNote = `，预算上限 ${budgetAmount}`;
        } catch (e) {
          budgetNote = `（密钥已签发，但设预算失败：${
            e instanceof Error ? e.message : String(e)
          }，可稍后在下方「设置预算」补设）`;
        }
      }
      return `已签发密钥 ${res.id}${budgetNote}。明文见下方（只此一次）。`;
    }, loadedOrg);
  }

  /** 停用/启用某 vkey,完成后刷新树。绑已载用户 data.org_id(非可变搜索字段)。 */
  async function onToggleVkey(id: string, disabled: boolean) {
    const loadedOrg = data?.org_id;
    if (!loadedOrg) return;
    await runWrite(async () => {
      await setVkeyDisabled(settings, loadedOrg, id, disabled);
      return `已${disabled ? "停用" : "启用"}密钥 ${id}。`;
    }, loadedOrg);
  }

  /** 编辑某 vkey 的部门/项目/白名单 + 本 vkey 预算(改不了 key 明文),完成后刷新树。绑已载用户 data.org_id。
   *  `budget`：undefined=不动 / null=删该 vkey 预算 / 对象=upsert。返成败:行内编辑器据此决定是否收起。 */
  async function onEditVkey(
    id: string,
    payload: {
      team_id: string;
      project_id: string;
      allowed_models: string[];
      label: string;
      budget?: BudgetPatch;
    },
  ): Promise<boolean> {
    const loadedOrg = data?.org_id;
    if (!loadedOrg) return false;
    const { budget, ...vkeyPayload } = payload;
    return runWrite(async () => {
      await updateVkey(settings, loadedOrg, id, vkeyPayload);
      // vkey 属性已落库不可回滚；预算为次要操作——失败软提示并明确「属性已更新、仅预算失败」，
      // 不让用户误以为整次编辑失败而盲目重试（claude -p 审查 #2）。
      let budgetNote = "";
      try {
        if (budget === null) {
          // budget id 与后端派生同口径：{org}:virtual_key:{vkey_id}（store.rs 实测一致）。
          await deleteBudget(settings, loadedOrg, `${loadedOrg}:virtual_key:${id}`);
          budgetNote = "，已删除其预算";
        } else if (budget) {
          await setBudget(settings, loadedOrg, {
            scope_level: "virtual_key",
            scope_id: id,
            amount: budget.amount,
            soft_threshold: budget.soft,
            hard_threshold: budget.hard,
            reset_window: budget.window,
          });
          budgetNote = "，已更新其预算";
        }
      } catch (e) {
        budgetNote = `；但预算操作失败：${e instanceof Error ? e.message : String(e)}`;
      }
      return `已更新密钥 ${id}（部门/项目/白名单${budgetNote}）。`;
    }, loadedOrg);
  }

  async function onSetBudget() {
    const loadedOrg = data?.org_id;
    if (!loadedOrg || !bScopeId.trim() || !bAmount.trim()) {
      setError("设置预算：需 org、作用域 id、金额。");
      return;
    }
    await runWrite(async () => {
      await setBudget(settings, loadedOrg, {
        scope_level: bScope,
        scope_id: bScopeId.trim(),
        amount: bAmount.trim(),
        soft_threshold: bSoft.trim() || undefined,
        hard_threshold: bHard.trim() || undefined,
        reset_window: bWindow,
      });
      setBScopeId("");
      setBAmount("");
      return `已设置 ${bScope} 级预算（${bScopeId.trim()}）。`;
    }, loadedOrg);
  }

  /** 编辑预算 = 把该行载入下方「设置预算」表单(同作用域键),用户改完点设置即覆盖(后端幂等 upsert)。
   *  纯前端预填,不发请求;reset_window 为 null(累计)映射成表单的 "none"。 */
  function onEditBudget(b: BudgetEntry) {
    setBScope(b.scope_level);
    setBScopeId(b.scope_id);
    setBAmount(b.amount);
    setBSoft(b.soft_threshold ?? "");
    setBHard(b.hard_threshold ?? "");
    setBWindow(b.reset_window ?? "none");
    setError(null);
    setNotice(
      `已载入${SCOPE_LABEL[b.scope_level] ?? b.scope_level}级预算（${b.scope_id}）到下方「设置预算」,改完点设置即覆盖。`,
    );
  }

  /** 删除一条预算(DELETE by budget id)。confirm 二次确认 → runWrite → 成功刷新树。绑已载 data.org_id。 */
  async function onDeleteBudget(b: BudgetEntry) {
    const loadedOrg = data?.org_id;
    if (!loadedOrg) return;
    const label = SCOPE_LABEL[b.scope_level] ?? b.scope_level;
    if (
      !window.confirm(
        `确认删除${label}级预算（${b.scope_id}）？删除后该作用域不再受此预算限制(若预算闸已启用)。`,
      )
    ) {
      return;
    }
    await runWrite(async () => {
      await deleteBudget(settings, loadedOrg, b.id);
      return `已删除${label}级预算（${b.scope_id}）。`;
    }, loadedOrg);
  }

  /** 阶段二：行内热改某 vkey 的 RPM/TPM(replace 语义;rpm/tpm 皆 null=移除限额回落不限)。走 runWrite → 成功刷新树。 */
  async function onSaveRateLimit(
    vkeyId: string,
    rpm: number | null,
    tpm: number | null,
  ): Promise<boolean> {
    const loadedOrg = data?.org_id;
    if (!loadedOrg) return false;
    return runWrite(async () => {
      await setRateLimit(settings, loadedOrg, { vkey_id: vkeyId, rpm, tpm });
      const desc =
        [rpm != null ? `RPM=${rpm}` : null, tpm != null ? `TPM=${tpm}` : null]
          .filter(Boolean)
          .join(" · ") || "不限";
      return `已更新密钥 ${vkeyId} 限流：${desc}。`;
    }, loadedOrg);
  }

  // 限流行内编辑仅对 Operate 能力角色开放(superadmin/operator/owner);auditor 只读(后端仍是执法边界)。
  const canEditRateLimit = role === "superadmin" || role === "operator" || role === "owner";
  // 预算写(set/delete)= Operate 能力(运维/Owner/超管),镜像后端 RBAC。
  const canManageBudget = role === "superadmin" || role === "operator" || role === "owner";

  const vkeyOps: VkeyOps = {
    onToggle: onToggleVkey,
    onEdit: onEditVkey,
    teams: data?.teams ?? [],
    projects: data?.projects ?? [],
    busy: writing,
  };

  // 树内联改名（org/team/project;name 可改,id/slug 不可改）。
  const [renaming, setRenaming] = useState<RenameCtl["active"]>(null);

  async function onRename() {
    const r = renaming;
    if (!r) return;
    if (!r.name.trim()) {
      setError("名称不能为空。");
      return;
    }
    const o = (data?.org_id ?? org).trim();
    const name = r.name.trim();
    const ok = await runWrite(async () => {
      if (r.kind === "org") {
        await renameOrg(settings, o, name);
      } else if (r.kind === "team") {
        await renameTeam(settings, o, r.id, name);
      } else {
        await renameProject(settings, o, r.id, name);
      }
      return `已改名${SCOPE_LABEL[r.kind]}（${r.id}）→ ${name}`;
    }, o);
    if (ok) {
      setRenaming(null);
      // 组织名也出现在「检索条件」下拉,改名后同步刷新清单。
      if (r.kind === "org") loadOrgs();
    }
  }

  const renameCtl: RenameCtl = {
    active: renaming,
    start: (kind, id, name) => setRenaming({ kind, id, name }),
    change: (name) => setRenaming((cur) => (cur ? { ...cur, name } : cur)),
    submit: () => {
      void onRename();
    },
    cancel: () => setRenaming(null),
    busy: writing,
  };

  // 已载组织里启用中的密钥数（删除「活跃资源闸」：>0 时须勾「强制删除」才放行，镜像后端 force 闸）。
  const enabledVkeyCount = data?.vkeys.filter((v) => !v.disabled).length ?? 0;
  const delConfirmMatches = !!data?.org_id && delConfirm.trim() === data.org_id;

  return (
    <div className="view">
      <header className="view-head">
        <div>
          <h1>密钥管理</h1>
          <p className="view-sub">
            管理 API Key 与其归属组织树(组织 → 部门 → 项目 → API Key)：<strong>新建</strong> API Key、
            <strong>修改</strong>归属部门/项目、调整<strong>模型白名单</strong>、<strong>停用</strong> API Key
            (失效但保留账本/审计归因)。
          </p>
        </div>
        <Badge tone="info">operator+</Badge>
      </header>

      {!settings.adminToken && (
        <ErrorBox>
          未配置 <strong>Admin Token</strong>。组织管理须经控制面 admin bearer 门(≥operator),请到
          「设置」填入网关的 <code>FFLOCORE_ADMIN_TOKEN</code>。
        </ErrorBox>
      )}

      <Card title="检索条件">
        <div className="form">
          <Field
            label="组织 ID（org_id,必填）"
            hint={
              lockedOrg
                ? "已锁定到当前登录组织（组织身份,只能管理本组织）"
                : orgsError
                  ? `组织清单拉取失败,仍可手填:${orgsError}`
                  : orgList.length > 0
                    ? "从现有组织下拉选择,或直接手填 org_id"
                    : settings.adminToken
                      ? "暂无组织,可在下方「新建组织」创建(或手填)"
                      : "填入 Admin Token 后可列出现有组织(也可直接手填 org_id)"
            }
          >
            {/* Combobox：列现有组织做下拉,同时保留手填——/admin/orgs 对 auditor 可能不完备
                (权限子集/新建未可见/外部创建),手填是必要退路(grok P2)。组织身份(lockedOrg)则禁改、固定本 org。 */}
            <Combobox
              value={org}
              onChange={setOrg}
              options={orgList.map((o) => ({ value: o.id, label: o.name }))}
              placeholder="org_id"
              disabled={!!lockedOrg}
              mono
              onEnter={search}
              ariaLabel="组织 org_id"
            />
          </Field>
          <div className="form-actions">
            <button className="btn btn-primary" onClick={search} disabled={busy}>
              {busy ? <Spinner label="检索中…" /> : "检索组织树"}
            </button>
          </div>
        </div>
      </Card>

      {/* 新建组织根 = POST /admin/tenants（平台专属）。租户身份(lockedOrg)够不着 → 隐藏,免展示必 403 的动作。
          下方建部门/项目/签发密钥/预算均为单租户结构（TenantScoped）,Owner/运维可管本 org,故保留。 */}
      {!lockedOrg && (
      <Card title="新建组织">
        <div className="form">
          <div className="grid grid-2">
            <Field label="组织 ID（org_id,唯一）">
              <input
                className="input mono"
                placeholder="acme-corp"
                value={newOrgId}
                onChange={(e) => setNewOrgId(e.target.value)}
                spellCheck={false}
              />
            </Field>
            <Field label="组织名称">
              <input
                className="input"
                placeholder="公司或子公司或大事业部名称"
                value={newOrgName}
                onChange={(e) => setNewOrgName(e.target.value)}
              />
            </Field>
          </div>
          <div className="form-actions">
            <button className="btn" onClick={onCreateOrg} disabled={writing || !settings.adminToken}>
              {writing ? <Spinner label="提交中…" /> : "建组织"}
            </button>
          </div>
        </div>
      </Card>
      )}

      {error && <ErrorBox>{error}</ErrorBox>}
      {notice && (
        <div className="card">
          <div className="card-body">
            <p className="note" style={{ margin: 0 }}>
              ✓ {notice}
            </p>
          </div>
        </div>
      )}

      {data && (
        <Card
          title={data.org ? `${data.org.name}` : `组织 ${data.org_id}`}
          subtitle={
            data.org
              ? `org ${data.org_id} · 创建于 ${fmtDate(data.org.created_at)} · ${data.teams.length} 部门 / ${data.projects.length} 项目 / ${data.vkeys.length} Key`
              : `org ${data.org_id}（组织根记录不存在,仅列历史子结构）`
          }
        >
          <TenantTree
            data={data}
            ops={vkeyOps}
            rename={renameCtl}
            budgets={budgets?.budgets ?? []}
          />
        </Card>
      )}

      {data && (
        <Card
          title="新建部门 / 项目"
          subtitle={`在 ${data.org_id} 下建子结构(operator+;审计同事务落)`}
        >
          <div className="form">
            <div className="grid grid-3">
              <Field label="新部门 ID">
                <input
                  className="input mono"
                  placeholder="team-eng"
                  value={newTeamId}
                  onChange={(e) => setNewTeamId(e.target.value)}
                  spellCheck={false}
                />
              </Field>
              <Field label="新部门名">
                <input
                  className="input"
                  placeholder="研发部"
                  value={newTeamName}
                  onChange={(e) => setNewTeamName(e.target.value)}
                />
              </Field>
              <div style={{ display: "flex", alignItems: "flex-end" }}>
                <button className="btn" onClick={onCreateTeam} disabled={writing}>
                  {writing ? <Spinner label="提交中…" /> : "建部门"}
                </button>
              </div>
            </div>
            <div className="grid grid-4" style={{ marginTop: 8 }}>
              <Field label="归属部门">
                <select
                  className="input"
                  value={newProjTeam}
                  onChange={(e) => setNewProjTeam(e.target.value)}
                >
                  <option value="">（选部门）</option>
                  {data.teams.map((t) => (
                    <option key={t.id} value={t.id}>
                      {t.name}（{t.id}）
                    </option>
                  ))}
                </select>
              </Field>
              <Field label="新项目 ID">
                <input
                  className="input mono"
                  placeholder="proj-api"
                  value={newProjId}
                  onChange={(e) => setNewProjId(e.target.value)}
                  spellCheck={false}
                />
              </Field>
              <Field label="新项目名">
                <input
                  className="input"
                  placeholder="API 网关"
                  value={newProjName}
                  onChange={(e) => setNewProjName(e.target.value)}
                />
              </Field>
              <div style={{ display: "flex", alignItems: "flex-end" }}>
                <button
                  className="btn"
                  onClick={onCreateProject}
                  disabled={writing || data.teams.length === 0}
                >
                  {writing ? <Spinner label="提交中…" /> : "建项目"}
                </button>
              </div>
            </div>
            {data.teams.length === 0 && (
              <p className="note" style={{ marginTop: 6 }}>
                该组织暂无部门,先建一个部门才能挂项目。
              </p>
            )}
          </div>
        </Card>
      )}

      {data && (
        <Card
          title="签发密钥"
          subtitle="生成一个密钥(operator+)。明文只在签发时返回一次,服务端仅存 hash。"
        >
          <div className="form">
            <Field label="名称（可空,如使用人/用途）" hint="便于在列表里分辨这把 key 是谁/做什么的">
              <input
                className="input"
                placeholder="如 张三 / 数据分析脚本"
                value={vkLabel}
                onChange={(e) => setVkLabel(e.target.value)}
                spellCheck={false}
              />
            </Field>
            <div className="grid grid-3">
              <Field label="部门">
                <select
                  className="input"
                  value={vkTeam}
                  onChange={(e) => setVkTeam(e.target.value)}
                >
                  <option value="">（选部门）</option>
                  {data.teams.map((t) => (
                    <option key={t.id} value={t.id}>
                      {t.name}（{t.id}）
                    </option>
                  ))}
                </select>
              </Field>
              <Field label="项目">
                <select
                  className="input"
                  value={vkProject}
                  onChange={(e) => setVkProject(e.target.value)}
                >
                  <option value="">（选项目）</option>
                  {data.projects
                    .filter((p) => !vkTeam || p.team_id === vkTeam)
                    .map((p) => (
                      <option key={p.id} value={p.id}>
                        {p.name}（{p.id}）
                      </option>
                    ))}
                </select>
              </Field>
              <Field label="模型白名单（逗号分隔,空=不限）">
                <input
                  className="input mono"
                  placeholder="gpt-4o, claude-sonnet-5"
                  value={vkModels}
                  onChange={(e) => setVkModels(e.target.value)}
                  spellCheck={false}
                />
              </Field>
            </div>
            {/* 该 vkey 的预算（可选）：上限留空=不设；填了即按软/硬阈给新 key 设密钥级预算。 */}
            <div className="grid grid-4">
              <Field label="预算上限（人民币,可空）" hint="留空=该 vkey 不设预算">
                <input
                  className="input mono"
                  placeholder="如 100.00"
                  value={vkBudget}
                  onChange={(e) => setVkBudget(e.target.value)}
                  spellCheck={false}
                />
              </Field>
              <Field label="重置窗口">
                <select
                  className="input"
                  value={vkBudgetWindow}
                  onChange={(e) => setVkBudgetWindow(e.target.value)}
                >
                  <option value="monthly">每月</option>
                  <option value="daily">每日</option>
                  <option value="none">累计（不重置）</option>
                </select>
              </Field>
              <Field label="软阈占比（0..1,可空）" hint="达此比例告警">
                <input
                  className="input mono"
                  placeholder="0.8"
                  value={vkBudgetSoft}
                  onChange={(e) => setVkBudgetSoft(e.target.value)}
                  spellCheck={false}
                />
              </Field>
              <Field label="硬阈占比（0..1,可空）" hint="达此比例 402 阻断;空=1.0">
                <input
                  className="input mono"
                  placeholder="1.0"
                  value={vkBudgetHard}
                  onChange={(e) => setVkBudgetHard(e.target.value)}
                  spellCheck={false}
                />
              </Field>
            </div>
            <div className="form-actions">
              <button
                className="btn btn-primary"
                onClick={onCreateVkey}
                disabled={writing || data.projects.length === 0}
              >
                {writing ? <Spinner label="签发中…" /> : "签发密钥"}
              </button>
            </div>
            {data.projects.length === 0 && (
              <p className="note" style={{ marginTop: 6 }}>
                该组织暂无项目,先建部门+项目才能签发 Key。
              </p>
            )}
          </div>
        </Card>
      )}

      {issued && (
        <div className="card" style={{ borderColor: "var(--forge-yellow, #e8b923)" }}>
          <div className="card-body">
            <h2 className="card-title">⚠️ 密钥已签发——明文只显示这一次</h2>
            <p className="view-sub" style={{ marginTop: 4 }}>
              请立即复制保存并交付使用方。<strong>关闭后无法再取</strong>,服务端只存 hash;遗失只能停用后重新签发。
            </p>
            <div
              style={{
                display: "flex",
                alignItems: "center",
                gap: 10,
                marginTop: 8,
                padding: "10px 12px",
                background: "var(--surface-2, rgba(255,255,255,.04))",
                borderRadius: 6,
              }}
            >
              <code className="mono" style={{ fontSize: 13, wordBreak: "break-all", flex: 1 }}>
                {issued.secret}
              </code>
              <CopyButton
                text={[
                  issued.secret,
                  "",
                  `密钥名: ${issued.id}`,
                  `部门: ${issued.team_id}`,
                  `项目: ${issued.project_id}`,
                  issued.allowed_models.length === 0
                    ? "模型: 不限"
                    : `模型: ${issued.allowed_models.join(", ")}`,
                ].join("\n")}
                label="复制明文"
              />
            </div>
            <p className="note" style={{ marginTop: 8 }}>
              ⚠️ 界面各处显示的 Key ID（
              <span className="mono">{issued.id}</span>
              ，形如 <code>vk_…</code>）只是<strong>标识</strong>,不是凭据;鉴权用的是上方一次性显示的{" "}
              <code>sk_…</code> 明文。
            </p>
            <p className="note" style={{ marginTop: 8 }}>
              {issued.label && (
                <>
                  名称 <strong>{issued.label}</strong> ·{" "}
                </>
              )}
              Key <span className="mono">{issued.id}</span> · 部门{" "}
              <span className="mono">{issued.team_id}</span> · 项目{" "}
              <span className="mono">{issued.project_id}</span> ·{" "}
              {issued.allowed_models.length === 0
                ? "模型不限"
                : `白名单 ${issued.allowed_models.join(", ")}`}
              。
            </p>
            <div className="form-actions">
              <button className="btn btn-ghost btn-sm" onClick={() => setIssued(null)}>
                我已保存,关闭
              </button>
            </div>
          </div>
        </div>
      )}

      {budgets && (
        <Card
          title="分层预算"
          subtitle={`四层预算设置(组织/部门/项目/密钥)，下级预算总和不能超过上级预算，如果上级不设预算则下级预算不受限制。`}
        >
          <BudgetTable
            data={budgets}
            canManage={canManageBudget}
            writing={writing}
            vkeyLabels={buildVkeyLabels([data])}
            onEdit={onEditBudget}
            onDelete={onDeleteBudget}
          />
        </Card>
      )}

      {/* 企业 P1（plan W4/W8，契约 D3/D4）：一次性席位接入码——签发/一次性明文/元数据列表/吊销。 */}
      {data && (
        <JoinCodesCard
          settings={settings}
          org={data.org_id}
          teams={data.teams}
          projects={data.projects}
          canManage={canManageBudget}
        />
      )}

      {/* 企业 P1（plan W5/W8，契约 D5）：组织策略档案——整份编辑 + revision 乐观锁 + 服务端校验错误透出。 */}
      {data && <OrgProfileCard settings={settings} org={data.org_id} canManage={canManageBudget} />}

      {data && (
        <Card title="设置预算">
          <div className="form">
            <div className="grid grid-4">
              <Field label="作用域层级">
                <select className="input" value={bScope} onChange={(e) => setBScope(e.target.value)}>
                  <option value="org">组织</option>
                  <option value="team">部门</option>
                  <option value="project">项目</option>
                  <option value="virtual_key">密钥</option>
                </select>
              </Field>
              <Field
                label="作用域 ID"
                hint={
                  bScope === "org"
                    ? "org 级必须填组织自身 id（填别的后端会拒绝）"
                    : `填要限的那个${SCOPE_LABEL[bScope]}的 id（树中名称旁的等宽小字）——填错不报错但预算永不命中,请用下拉建议`
                }
              >
                {/* 候选取自已加载的组织树:预算按 id 关联归因维,这里给真实存在的 id 防笔误。 */}
                <Combobox
                  value={bScopeId}
                  onChange={setBScopeId}
                  options={(bScope === "org"
                    ? [data.org_id]
                    : bScope === "team"
                      ? data.teams.map((t) => t.id)
                      : bScope === "project"
                        ? data.projects.map((p) => p.id)
                        : data.vkeys.map((k) => k.id)
                  ).map((v) => ({ value: v }))}
                  placeholder={bScope === "org" ? data.org_id : `${SCOPE_LABEL[bScope]} id`}
                  mono
                  ariaLabel="预算作用域 id"
                />
              </Field>
              <Field label="预算上限（人民币）">
                <input
                  className="input mono"
                  placeholder="1000.00"
                  value={bAmount}
                  onChange={(e) => setBAmount(e.target.value)}
                  spellCheck={false}
                />
              </Field>
              <Field label="重置窗口">
                <select className="input" value={bWindow} onChange={(e) => setBWindow(e.target.value)}>
                  <option value="monthly">每月</option>
                  <option value="daily">每日</option>
                  <option value="none">累计（不重置）</option>
                </select>
              </Field>
            </div>
            <div className="grid grid-4">
              <Field label="软阈占比（0..1,可空）" hint="达此比例告警">
                <input
                  className="input mono"
                  placeholder="0.8"
                  value={bSoft}
                  onChange={(e) => setBSoft(e.target.value)}
                  spellCheck={false}
                />
              </Field>
              <Field label="硬阈占比（0..1,可空）" hint="达此比例 402 阻断;空=1.0">
                <input
                  className="input mono"
                  placeholder="1.0"
                  value={bHard}
                  onChange={(e) => setBHard(e.target.value)}
                  spellCheck={false}
                />
              </Field>
              <div style={{ display: "flex", alignItems: "flex-end" }}>
                <button className="btn" onClick={onSetBudget} disabled={writing}>
                  {writing ? <Spinner label="提交中…" /> : "设置预算"}
                </button>
              </div>
            </div>
          </div>
        </Card>
      )}

      {rateLimits && (
        <Card
          title="限流规则（per-VKey RPM/TPM）"
          subtitle={
            rateLimits.enabled
              ? `${canEditRateLimit ? "行内可热改" : "已配规则只读"} · 限流子系统 ${rateLimits.status} · ${rateLimits.rules.filter((r) => r.configured).length}/${rateLimits.count} 个 Key 已配限流`
              : `限流未启用 · 列出 ${rateLimits.count} 个 Key 供参考`
          }
        >
          {!rateLimits.enabled && (
            <p className="note" style={{ marginTop: 0 }}>
              限流闸未装配,下列规则均不生效。启用需在网关配置 <code>FFLOCORE_REDIS_URL</code> +{" "}
              <code>FFLOCORE_RATE_LIMITS</code>(per-VKey RPM/TPM 播种)。
            </p>
          )}
          {rateLimits.enabled && rateLimits.status !== "ok" && (
            <ErrorBox>
              限流子系统降级：<code>{rateLimits.status}</code>(Redis 不可达,当前 fail-open 放行)。
            </ErrorBox>
          )}
          <RateLimitTable
            data={rateLimits}
            canEdit={canEditRateLimit}
            writing={writing}
            vkeyLabels={buildVkeyLabels([data])}
            onSave={onSaveRateLimit}
          />
        </Card>
      )}

      {/* 危险操作·删除组织：置于页面最后（操作不可逆，远离日常操作以防误触）。 */}
      {data && data.org && role === "superadmin" && (
        <Card
          title="危险操作 · 删除组织"
          subtitle="不可逆。级联删除该组织全部子层级与治理数据,并(默认)清除留存内容。仅超级管理员可用。"
        >
          <ErrorBox>
            ⚠ 这会删除<b>组织实体本身</b>(连同部门 / 项目 / 密钥 / 预算 / 管理凭证 / break-glass 记录),
            <b>不可恢复</b>;审计记录保留(action=<code>org.delete</code>)。
          </ErrorBox>
          {!showDelete ? (
            <button
              type="button"
              className="btn btn-danger"
              disabled={writing}
              onClick={() => {
                setShowDelete(true);
                setDelConfirm("");
                setDelForce(false);
                setDelPurge(true);
                setDelPreview(null); // 重开面板不沿用旧预览(组织树可能已变,重新看影响面)
              }}
            >
              删除组织 {data.org_id}…
            </button>
          ) : (
            <div className="form">
              <p className="note" style={{ marginTop: 0 }}>
                将级联删除：<b>{data.teams.length}</b> 部门 · <b>{data.projects.length}</b> 项目 ·{" "}
                <b>{data.vkeys.length}</b> 密钥（其中 <b>{enabledVkeyCount}</b> 个启用中）· 预算 ·
                管理凭证 · break-glass 记录。
              </p>
              {/* writing(预览/删除在途)时禁用勾选变更——配合参数快照双保险,杜绝审与落参数漂移
                  (同 DiscoveryWizard codex P2 修法)。勾选变化经 effect 自动作废已有预览。 */}
              <label
                className="check"
                style={{ display: "flex", alignItems: "center", gap: 8, margin: "6px 0" }}
              >
                <input
                  type="checkbox"
                  checked={delPurge}
                  disabled={writing}
                  onChange={(e) => setDelPurge(e.target.checked)}
                />
                <span>
                  同时清除留存内容（ClickHouse 行 + S3 冷存对象，GDPR 被遗忘权）。取消勾选 =
                  只删实体、保留内容。
                </span>
              </label>
              {enabledVkeyCount > 0 && (
                <label
                  className="check"
                  style={{ display: "flex", alignItems: "center", gap: 8, margin: "6px 0" }}
                >
                  <input
                    type="checkbox"
                    checked={delForce}
                    disabled={writing}
                    onChange={(e) => setDelForce(e.target.checked)}
                  />
                  <span>
                    <b>强制删除</b>：该组织有 {enabledVkeyCount} 个启用中的密钥（疑似在用），
                    须勾选此项才能删除（活跃资源闸）。
                  </span>
                </label>
              )}
              {!delPreview ? (
                // 第一步:先预览——服务端只读算级联影响面与拦路护栏,看清楚再输 confirm(#343)。
                <div style={{ display: "flex", gap: 8 }}>
                  <button
                    type="button"
                    className="btn btn-danger"
                    disabled={writing}
                    onClick={onPreviewDeleteOrg}
                  >
                    {writing ? <Spinner label="预览中…" /> : "预览删除影响"}
                  </button>
                  <button
                    type="button"
                    className="btn btn-ghost"
                    disabled={writing}
                    onClick={() => {
                      setShowDelete(false);
                      setDelConfirm("");
                      setDelForce(false);
                      setDelPreview(null);
                    }}
                  >
                    取消
                  </button>
                </div>
              ) : (
                // 第二步:服务端预览已出——落地将发本快照参数(非重读勾选);blockers 非空 = 落地必被拒,
                // 不给确认入口(调整上方选项自动作废预览,重新预览)。
                <>
                  <p className="note">
                    <Badge tone={delPreview.res.blockers.length > 0 ? "warn" : "info"}>
                      服务端预览
                    </Badge>{" "}
                    将删除 <b>{delPreview.res.teams_deleted}</b> 部门 ·{" "}
                    <b>{delPreview.res.projects_deleted}</b> 项目 ·{" "}
                    <b>{delPreview.res.vkeys_deleted}</b> 密钥（其中{" "}
                    <b>{delPreview.res.enabled_vkeys}</b> 个启用中）；留存内容
                    {delPreview.res.content_purged ? "将清除（CH+S3）" : "保留不动"}；配置文件将清{" "}
                    {delPreview.res.config_rows_cleaned} 类。
                  </p>
                  {delPreview.res.blockers.length > 0 ? (
                    <ErrorBox>
                      按当前选项落地将被以下护栏拒绝（调整上方选项后重新预览）：
                      <ul style={{ margin: "6px 0 0", paddingLeft: 18 }}>
                        {delPreview.res.blockers.map((b) => (
                          <li key={b}>{b}</li>
                        ))}
                      </ul>
                    </ErrorBox>
                  ) : (
                    <Field label={`二次确认：重新输入 org_id 原文「${data.org_id}」`}>
                      <input
                        className="input mono"
                        placeholder={data.org_id}
                        value={delConfirm}
                        onChange={(e) => setDelConfirm(e.target.value)}
                        spellCheck={false}
                        autoComplete="off"
                      />
                    </Field>
                  )}
                  <div style={{ display: "flex", gap: 8 }}>
                    {delPreview.res.blockers.length === 0 && (
                      <button
                        type="button"
                        className="btn btn-danger"
                        disabled={
                          writing || !delConfirmMatches || (enabledVkeyCount > 0 && !delForce)
                        }
                        onClick={onDeleteOrg}
                      >
                        {writing ? <Spinner label="删除中…" /> : "永久删除此组织"}
                      </button>
                    )}
                    <button
                      type="button"
                      className="btn btn-ghost"
                      disabled={writing}
                      onClick={onPreviewDeleteOrg}
                    >
                      重新预览
                    </button>
                    <button
                      type="button"
                      className="btn btn-ghost"
                      disabled={writing}
                      onClick={() => {
                        setShowDelete(false);
                        setDelConfirm("");
                        setDelForce(false);
                        setDelPreview(null);
                      }}
                    >
                      取消
                    </button>
                  </div>
                </>
              )}
            </div>
          )}
        </Card>
      )}
    </div>
  );
}

// ───────────── 企业 P1（plan W4/W5/W8，契约 D3/D4/D5）：接入码 + 组织策略档案 ─────────────

const JOIN_CODE_EXPIRES_OPTIONS: Array<{ value: number; label: string }> = [
  { value: 3600, label: "1 小时" },
  { value: 86400, label: "1 天" },
  { value: 604800, label: "7 天（默认）" },
  { value: 2592000, label: "30 天" },
  { value: 7776000, label: "90 天（上限）" },
];

const JOIN_CODE_STATUS_TONE: Record<JoinCodeView["status"], "ok" | "info" | "warn" | "muted"> = {
  pending: "info",
  used: "ok",
  revoked: "muted",
  expired: "warn",
};
const JOIN_CODE_STATUS_LABEL: Record<JoinCodeView["status"], string> = {
  pending: "待兑换",
  used: "已兑换",
  revoked: "已吊销",
  expired: "已过期",
};

/** 接入码卡片：签发（明文只此一次）+ 元数据列表 + 吊销。
 *  语义红线（契约 D3/D4）：明文 `jc_…` 只在签发块显示这一次；列表结构上无明文/hash；
 *  **吊销不停用已兑换出的席位**——丢响应恢复按 used_by_vkey_id 先停用孤儿席位再重签；
 *  模型白名单空 = 不限（沿用 vkey 语义，UI 明示而非暗示）。 */
function JoinCodesCard({
  settings,
  org,
  teams,
  projects,
  canManage,
}: {
  settings: Settings;
  org: string;
  teams: TeamInfo[];
  projects: ProjectInfo[];
  canManage: boolean;
}) {
  const [codes, setCodes] = useState<JoinCodeView[] | null>(null);
  const [issued, setIssued] = useState<IssuedJoinCodeResponse | null>(null);
  const [label, setLabel] = useState("");
  const [team, setTeam] = useState("");
  const [project, setProject] = useState("");
  const [models, setModels] = useState("");
  const [expiresIn, setExpiresIn] = useState(604800);
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);

  const reload = useCallback(async () => {
    try {
      setCodes(await listJoinCodes(settings, org));
      setErr(null);
    } catch (e) {
      setErr(e instanceof Error ? e.message : String(e));
    }
  }, [settings, org]);

  useEffect(() => {
    setIssued(null);
    setNotice(null);
    void reload();
  }, [reload]);

  async function onIssue() {
    if (!team || !project) {
      setErr("部门与项目必选——接入码绑定归属，兑换出的席位 Key 就落在这两格。");
      return;
    }
    setBusy(true);
    setErr(null);
    setNotice(null);
    try {
      const allowed = models
        .split(",")
        .map((m) => m.trim())
        .filter(Boolean);
      const res = await createJoinCode(settings, org, {
        team_id: team,
        project_id: project,
        allowed_models: allowed,
        label: label.trim(),
        expires_in: expiresIn,
      });
      setIssued(res);
      setLabel("");
      await reload();
    } catch (e) {
      setErr(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  }

  async function onRevoke(id: string) {
    if (
      !window.confirm(
        `吊销接入码 ${id}？\n\n未兑换的即刻失效；已兑换出的席位 Key 不受影响（吊销不能用来回收席位）。`,
      )
    ) {
      return;
    }
    setBusy(true);
    setErr(null);
    setNotice(null);
    try {
      const res = await revokeJoinCode(settings, org, id);
      setNotice(res.note);
      await reload();
    } catch (e) {
      setErr(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  }

  return (
    <Card
      title="接入码（join code）"
      subtitle="给桌面端兑换席位 Key 的一次性码（企业 P1）。明文只在签发时显示一次，服务端仅存 hash。"
    >
      {err && <ErrorBox>{err}</ErrorBox>}
      {notice && <p className="note">{notice}</p>}
      {canManage && (
        <div className="form">
          <div className="grid grid-4">
            <Field label="名称（可空）" hint="便于在列表里分辨这枚码发给谁/做什么用">
              <input
                className="input"
                placeholder="如 研发部试点席位"
                value={label}
                onChange={(e) => setLabel(e.target.value)}
                spellCheck={false}
              />
            </Field>
            <Field label="部门">
              <select className="input" value={team} onChange={(e) => setTeam(e.target.value)}>
                <option value="">（选部门）</option>
                {teams.map((t) => (
                  <option key={t.id} value={t.id}>
                    {t.name}（{t.id}）
                  </option>
                ))}
              </select>
            </Field>
            <Field label="项目">
              <select className="input" value={project} onChange={(e) => setProject(e.target.value)}>
                <option value="">（选项目）</option>
                {projects
                  .filter((p) => !team || p.team_id === team)
                  .map((p) => (
                    <option key={p.id} value={p.id}>
                      {p.name}（{p.id}）
                    </option>
                  ))}
              </select>
            </Field>
            <Field label="有效期">
              <select
                className="input"
                value={expiresIn}
                onChange={(e) => setExpiresIn(Number(e.target.value))}
              >
                {JOIN_CODE_EXPIRES_OPTIONS.map((o) => (
                  <option key={o.value} value={o.value}>
                    {o.label}
                  </option>
                ))}
              </select>
            </Field>
          </div>
          <div className="grid grid-2" style={{ marginTop: 8 }}>
            <Field
              label="模型白名单（逗号分隔,可空）"
              hint="⚠️ 留空 = 不限模型（全部允许），不是默认限制；兑换出的席位沿用该白名单"
            >
              <input
                className="input mono"
                placeholder="留空 = 不限；或 gpt-4o, claude-sonnet-5"
                value={models}
                onChange={(e) => setModels(e.target.value)}
                spellCheck={false}
              />
            </Field>
            <div style={{ display: "flex", alignItems: "flex-end" }}>
              <button className="btn btn-primary" onClick={onIssue} disabled={busy}>
                {busy ? <Spinner label="签发中…" /> : "签发接入码"}
              </button>
            </div>
          </div>
          {teams.length === 0 && (
            <p className="note" style={{ marginTop: 6 }}>
              该组织暂无部门，先建部门+项目才能签发接入码。
            </p>
          )}
        </div>
      )}

      {issued && (
        <div
          className="card"
          style={{ borderColor: "var(--forge-yellow, #e8b923)", marginTop: 10 }}
        >
          <div className="card-body">
            <h2 className="card-title">⚠️ 接入码已签发——明文只显示这一次</h2>
            <p className="view-sub" style={{ marginTop: 4 }}>
              请立即复制并经<b>安全渠道</b>交付使用方（不要走群聊/邮件明文）。
              <strong>关闭后无法再取</strong>,服务端仅存 hash;兑换一次即失效;过期/吊销后需重签。
            </p>
            <div
              style={{
                display: "flex",
                alignItems: "center",
                gap: 10,
                marginTop: 8,
                padding: "10px 12px",
                background: "var(--surface-2, rgba(255,255,255,.04))",
                borderRadius: 6,
              }}
            >
              <code className="mono" style={{ fontSize: 13, wordBreak: "break-all", flex: 1 }}>
                {issued.code}
              </code>
              <CopyButton text={issued.code} label="复制接入码" />
            </div>
            <p className="note" style={{ marginTop: 8 }}>
              名称 <strong>{issued.label || "（未命名）"}</strong> · 归属{" "}
              <span className="mono">
                {issued.team_id}/{issued.project_id}
              </span>{" "}
              · 有效期至 <span className="mono">{fmtDate(issued.expires_at)}</span>
            </p>
            <div className="form-actions">
              <button className="btn btn-ghost btn-sm" onClick={() => setIssued(null)}>
                我已保存,关闭
              </button>
            </div>
          </div>
        </div>
      )}

      {codes === null ? (
        <p className="note">接入码列表加载中…</p>
      ) : codes.length === 0 ? (
        <Empty>该组织还没有接入码。签发一枚,桌面端用它在设置页完成组织认领。</Empty>
      ) : (
        <div style={{ marginTop: 10, overflowX: "auto" }}>
          <table className="table">
            <thead>
              <tr>
                <th>状态</th>
                <th>名称</th>
                <th>归属（部门/项目）</th>
                <th>签发</th>
                <th>有效期至</th>
                <th>兑换出的席位</th>
                {canManage && <th>操作</th>}
              </tr>
            </thead>
            <tbody>
              {codes.map((c) => (
                <tr key={c.id}>
                  <td>
                    <Badge tone={JOIN_CODE_STATUS_TONE[c.status]}>
                      {JOIN_CODE_STATUS_LABEL[c.status]}
                    </Badge>
                  </td>
                  <td>
                    {c.label || "（未命名）"}
                    <div className="mono" style={{ fontSize: 11, opacity: 0.7 }}>
                      {c.id}
                    </div>
                  </td>
                  <td className="mono" style={{ fontSize: 12 }}>
                    {c.team_id}/{c.project_id}
                    {c.allowed_models.length === 0 ? (
                      <div style={{ opacity: 0.7 }}>不限模型</div>
                    ) : (
                      <div style={{ opacity: 0.7 }}>白名单 {c.allowed_models.length} 项</div>
                    )}
                  </td>
                  <td>
                    {fmtDate(c.created_at)}
                    <div style={{ fontSize: 11, opacity: 0.7 }}>{c.created_by}</div>
                  </td>
                  <td>{fmtDate(c.expires_at)}</td>
                  <td>
                    {c.used_by_vkey_id ? (
                      <span className="mono" style={{ fontSize: 12 }}>
                        {c.used_by_vkey_id}
                      </span>
                    ) : (
                      "—"
                    )}
                  </td>
                  {canManage && (
                    <td>
                      {c.status === "pending" && (
                        <button
                          className="btn btn-ghost btn-sm"
                          disabled={busy}
                          onClick={() => onRevoke(c.id)}
                        >
                          吊销
                        </button>
                      )}
                    {c.status === "used" && (
                      <span style={{ fontSize: 11, opacity: 0.7 }}>
                        丢响应恢复:先停用该席位再重签
                      </span>
                    )}
                    </td>
                  )}
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </Card>
  );
}

/** 组织策略档案卡片（plan W5/W8，契约 D5）：整份 JSON 编辑 + revision 乐观锁。
 *  服务端为整份校验替换（未知键/越界/联动不符直接 400 报人读理由）；
 *  `expected_revision` 不符 → 409 revision_conflict（他人已保存）——刷新后再改。 */
function OrgProfileCard({
  settings,
  org,
  canManage,
}: {
  settings: Settings;
  org: string;
  canManage: boolean;
}) {
  const [profile, setProfile] = useState<OrgProfileResponse | null>(null);
  const [draft, setDraft] = useState("");
  const [dirty, setDirty] = useState(false);
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);

  const reload = useCallback(async () => {
    try {
      const res = await getOrgProfile(settings, org);
      setProfile(res);
      setDraft(JSON.stringify(res.document, null, 2));
      setDirty(false);
      setErr(null);
    } catch (e) {
      setErr(e instanceof Error ? e.message : String(e));
    }
  }, [settings, org]);

  useEffect(() => {
    setProfile(null);
    setNotice(null);
    setDraft("");
    setDirty(false);
    void reload();
  }, [reload]);

  async function onSave() {
    // 客户端先过一道 JSON 解析（服务端会再整份校验语义;两道都过才落库）。
    let parsed: unknown;
    try {
      parsed = JSON.parse(draft);
    } catch (e) {
      setErr(`正文不是合法 JSON:${e instanceof Error ? e.message : String(e)}`);
      return;
    }
    if (!profile) {
      setErr("档案尚未加载,请先刷新。");
      return;
    }
    setBusy(true);
    setErr(null);
    setNotice(null);
    try {
      const res = await putOrgProfile(settings, org, {
        document: parsed,
        expected_revision: profile.revision,
      });
      setProfile(res);
      setDraft(JSON.stringify(res.document, null, 2));
      setDirty(false);
      setNotice(`已保存,revision 前进到 ${res.revision}。同 revision 正文逐字节相同,桌面端按响应头取版本。`);
    } catch (e) {
      const msg = e instanceof Error ? e.message : String(e);
      setErr(
        msg.includes("revision_conflict") || msg.includes("已被他人更新")
          ? `${msg}`
          : msg,
      );
    } finally {
      setBusy(false);
    }
  }

  function onRefresh() {
    if (dirty && !window.confirm("有未保存的修改,刷新将丢弃——继续?")) return;
    void reload();
  }

  const isDefault = profile?.revision === 1;

  return (
    <Card
      title="组织策略档案"
      subtitle="岗位白名单 / 记忆策略 / 审计上报要求的组织级正本。整份替换;保存即 revision 前进,被他人先保存会 409。"
    >
      {err && <ErrorBox>{err}</ErrorBox>}
      {notice && <p className="note">{notice}</p>}
      {profile === null ? (
        <p className="note">档案加载中…</p>
      ) : (
        <>
          <p className="note" style={{ marginBottom: 8 }}>
            当前 <strong>revision {profile.revision}</strong>
            （更新于 {fmtDate(profile.updated_at)}）。
            {isDefault && (
              <>
                {" "}
                ⚠️ 这是<b>逻辑默认档案</b>(尚无自定义配置):无岗位白名单、无上报要求——
                <b>可读 ≠ 治理已生效</b>,试点前必须实际配置 positions 等治理要求。
              </>
            )}
          </p>
          <textarea
            className="input mono"
            style={{ minHeight: 260, fontFamily: "var(--mono, monospace)" }}
            value={draft}
            spellCheck={false}
            readOnly={!canManage}
            onChange={(e) => {
              setDraft(e.target.value);
              setDirty(true);
            }}
          />
          {canManage && (
            <div className="form-actions" style={{ marginTop: 8 }}>
              <button className="btn btn-primary" onClick={onSave} disabled={busy || !dirty}>
                {busy ? <Spinner label="保存中…" /> : "保存（整份替换）"}
              </button>
              <button className="btn btn-ghost" onClick={onRefresh} disabled={busy}>
                {dirty ? "刷新（放弃修改）" : "刷新"}
              </button>
              {!isDefault && (
                <span style={{ fontSize: 12, opacity: 0.7 }}>
                  保存前服务端会整份校验:未知键/越界/联动不符会被拒并给理由。
                </span>
              )}
            </div>
          )}
        </>
      )}
    </Card>
  );
}
