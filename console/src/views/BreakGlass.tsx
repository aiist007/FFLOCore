import { Fragment, useCallback, useEffect, useState } from "react";
import type { Identity } from "../App";
import {
  approveBreakGlassRequest,
  createBreakGlassRequest,
  denyBreakGlassRequest,
  getOrgs,
  listBreakGlassRequests,
  revokeBreakGlassRequest,
} from "../api/client";
import type { Settings } from "../api/settings";
import type { BreakGlassStatus, BreakGlassView } from "../api/types";
import {
  Badge,
  Card,
  Combobox,
  type ComboboxOption,
  Empty,
  ErrorBox,
  Field,
  Spinner,
} from "../components/ui";

/** 徽章色调（镜像 ui.tsx 未导出的 `Tone`，结构兼容 Badge 的 tone prop）。 */
type BadgeTone = "ok" | "warn" | "err" | "info" | "muted" | "accent";

/** 审批后窗口时长预设（秒）。后端夹 [60, 86400]；break-glass 是限时凭据，给排障常用档位。 */
const TTL_PRESETS: { label: string; secs: number }[] = [
  { label: "1 小时", secs: 3600 },
  { label: "4 小时", secs: 14400 },
  { label: "8 小时", secs: 28800 },
  { label: "24 小时", secs: 86400 },
];

/** 终态映射（不随时间变的状态直接落徽章）。`approved` 不在此表——它要结合 `expires_at` 判 active，见 windowState。 */
const STATUS_BADGE: Record<Exclude<BreakGlassStatus, "approved">, { label: string; tone: BadgeTone }> = {
  pending: { label: "待审批", tone: "warn" },
  denied: { label: "已拒绝", tone: "muted" },
  revoked: { label: "已吊销", tone: "muted" },
  expired: { label: "已过期", tone: "muted" },
};

/** RFC3339 → `YYYY-MM-DD HH:mm`（本地时区）；解析失败回退原串。 */
function fmtAt(iso: string | null): string {
  if (!iso) return "—";
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso;
  const p = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}`;
}

/** 秒 → 人类可读时长（如 3600 → "1 小时"，5400 → "1 小时 30 分"）。静态语境用（档位 / 确认框 / 窗口时长列）。 */
function fmtDuration(secs: number): string {
  if (secs < 60) return `${secs} 秒`;
  const h = Math.floor(secs / 3600);
  const m = Math.floor((secs % 3600) / 60);
  if (h > 0) return m > 0 ? `${h} 小时 ${m} 分` : `${h} 小时`;
  return `${m} 分`;
}

/** 秒 → 倒计时时钟串（H:MM:SS 或 MM:SS）。专给 approved 窗口的**实时剩余**用——
 *  与 fmtDuration（分钟粒度的静态时长文案）区分：倒计时每秒走，须显示到秒。 */
function fmtCountdown(secs: number): string {
  const s = Math.max(0, secs);
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const sec = s % 60;
  const p = (n: number) => String(n).padStart(2, "0");
  return h > 0 ? `${h}:${p(m)}:${p(sec)}` : `${p(m)}:${p(sec)}`;
}

/**
 * 综合 `status` + `expires_at` 算出 `approved` 行该显示的徽章。只在 `status === "approved"` 时调用
 * （其余状态走 STATUS_BADGE 静态表）。
 *
 * 为什么不能只看 `status`：后端 reaper 每 60s 才把过期窗口标 `expired`，所以会有一段「status 仍是
 * `approved`、但 `expires_at` 已过」的窗口期。后端授权热路径用的是 `has_active_break_glass`
 * （`status='approved' AND expires_at > now()`）——前端展示与之对齐：`expires_at` 已过即显示「已过期」，
 * 否则会出现「UI 显示窗口开着、平台实际读内容却 403」的撒谎式不一致。
 *
 * active 时展示剩余有效时长倒计时：组件每秒 tick `now` 驱动重渲染（见下方 hasActiveWindow gated interval），
 * 剩余时长实时递减、`expires_at` 一到即翻「已过期」，不靠手刷。
 *
 * @param req approved 状态的 break-glass 请求（expires_at 在 approved 时非 null）
 * @param now  当前时刻（毫秒，组件 now state 每秒更新；传入便于测试 / 避免每行重复取 now）
 * @returns 该行状态徽章的文案与色调
 */
function windowState(req: BreakGlassView, now: number): { label: string; tone: BadgeTone } {
  const exp = req.expires_at ? new Date(req.expires_at).getTime() : 0;
  // 与后端 has_active_break_glass 判据对齐：窗口已过期（或 expires_at 缺失/不可解析）→ 已过期。
  if (!exp || exp <= now) return { label: "已过期", tone: "muted" };
  const remainSecs = Math.floor((exp - now) / 1000);
  return { label: `窗口开启 · 剩 ${fmtCountdown(remainSecs)}`, tone: "ok" };
}

/** 算某行的状态徽章：approved 走 windowState（活态判定），其余走静态表。 */
function statusBadge(req: BreakGlassView, now: number): { label: string; tone: BadgeTone } {
  if (req.status === "approved") return windowState(req, now);
  return STATUS_BADGE[req.status];
}

/** break-glass 内容读取审批（RBAC Step 2c，ADR 0015 D6，consent flow）。**双视角**同构于 OrgCredentials：
 *  - 平台运营（scope=platform，operate）：发起请求（选目标 org + 事由 + 窗口时长）、看自己请求状态 +
 *    **审批后取回颁发的内容读 key**（仅本人可见、窗口内有效）、可撤回。
 *  - 租户 Owner（scope=tenant，approve_break_glass）：审批 / 拒绝本组织待审请求、可撤回已批窗口。
 *  migration 0015：审批时**动态铸一把短命 key** 给原请求者（取代静态 env token），窗口过期自动失效。 */
export function BreakGlassApprovalView({
  settings,
  identity,
  lockedOrg,
}: {
  settings: Settings;
  identity: Identity | null;
  lockedOrg?: string;
}) {
  // 平台手填 / 下拉选目标 org（要读哪个组织）；组织身份锁定本 org。
  const [org, setOrg] = useState(lockedOrg ?? "");
  useEffect(() => {
    if (lockedOrg) setOrg(lockedOrg);
  }, [lockedOrg]);

  // 目标组织下拉候选（平台运营选要读取内容的组织,仍可手填）。组织身份锁定本 org 故不拉。
  const [orgOptions, setOrgOptions] = useState<ComboboxOption[]>([]);
  useEffect(() => {
    if (lockedOrg || !settings.adminToken) {
      setOrgOptions([]);
      return;
    }
    const ctrl = new AbortController();
    getOrgs(settings, ctrl.signal)
      .then((res) => setOrgOptions(res.orgs.map((o) => ({ value: o.id, label: o.name }))))
      .catch(() => {
        if (!ctrl.signal.aborted) setOrgOptions([]); // 拉取失败静默回退手填
      });
    return () => ctrl.abort();
  }, [settings, lockedOrg]);

  const [rows, setRows] = useState<BreakGlassView[] | null>(null);
  const [listErr, setListErr] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  // 发起表单（仅平台）。
  const [reason, setReason] = useState("");
  const [ttl, setTtl] = useState<number>(TTL_PRESETS[0].secs);
  const [requesting, setRequesting] = useState(false);
  const [requestErr, setRequestErr] = useState<string | null>(null);

  // 行级动作进行中标记（按 id），避免双击重复提交、并精确 disable 该行按钮。
  const [acting, setActing] = useState<string | null>(null);
  const [actErr, setActErr] = useState<string | null>(null);

  // 当前时刻（毫秒）——驱动 approved 窗口的实时倒计时。见下方 gated interval。
  const [now, setNow] = useState(() => Date.now());

  const load = useCallback(
    async (signal?: AbortSignal) => {
      if (!org.trim()) {
        setRows(null);
        setListErr(null);
        return;
      }
      setBusy(true);
      setListErr(null);
      try {
        const res = await listBreakGlassRequests(settings, org.trim(), signal);
        setRows(res);
      } catch (e) {
        if (signal?.aborted) return;
        setRows(null);
        setListErr(e instanceof Error ? e.message : String(e));
      } finally {
        setBusy(false);
      }
    },
    [settings, org],
  );

  useEffect(() => {
    const ctrl = new AbortController();
    void load(ctrl.signal);
    return () => ctrl.abort();
  }, [load]);

  // 实时倒计时：approved 窗口的「剩 X」须随时间递减、到期即翻「已过期」，不靠手刷。
  // 仅在「存在 active approved 窗口」时开 interval——没有可倒计时的行就不空转。最后一个窗口
  // 过期那一 tick，hasActiveWindow 翻 false，effect cleanup 自动 clearInterval（自停，零常驻定时器）。
  const hasActiveWindow =
    rows?.some(
      (r) => r.status === "approved" && !!r.expires_at && new Date(r.expires_at).getTime() > now,
    ) ?? false;
  useEffect(() => {
    if (!hasActiveWindow) return;
    const timer = window.setInterval(() => setNow(Date.now()), 1000);
    return () => window.clearInterval(timer);
  }, [hasActiveWindow]);

  async function submitRequest() {
    if (requesting) return; // 防重入：Enter keydown 绕过按钮 disabled，慢网络下连按会重复发请求 + 审计行
    if (!org.trim()) {
      setRequestErr("请先指定目标组织 org_id。");
      return;
    }
    if (!reason.trim()) {
      setRequestErr("请填写读取事由（reason，进审计、供 Owner 审批判断，如工单号）。");
      return;
    }
    setRequesting(true);
    setRequestErr(null);
    try {
      await createBreakGlassRequest(settings, org.trim(), { reason: reason.trim(), ttl_seconds: ttl });
      setReason("");
      await load();
    } catch (e) {
      setRequestErr(e instanceof Error ? e.message : String(e));
    } finally {
      setRequesting(false);
    }
  }

  async function runAction(id: string, action: () => Promise<unknown>) {
    setActing(id);
    setActErr(null);
    try {
      await action();
      await load();
    } catch (e) {
      setActErr(e instanceof Error ? e.message : String(e));
    } finally {
      setActing(null);
    }
  }

  function approve(req: BreakGlassView) {
    if (!window.confirm(`确认审批：同意平台在 ${fmtDuration(req.ttl_seconds)}内读取本组织留存内容？`)) return;
    void runAction(req.id, () => approveBreakGlassRequest(settings, org.trim(), req.id));
  }
  function deny(req: BreakGlassView) {
    if (!window.confirm("确认拒绝该请求？平台将无法读取本组织内容。")) return;
    void runAction(req.id, () => denyBreakGlassRequest(settings, org.trim(), req.id));
  }
  function revoke(req: BreakGlassView) {
    const what = req.status === "approved" ? "立即关闭窗口（平台不再可读）" : "撤回该请求";
    if (!window.confirm(`确认吊销？将${what}。`)) return;
    void runAction(req.id, () => revokeBreakGlassRequest(settings, org.trim(), req.id));
  }

  const isPlatform = identity?.scope === "platform";
  const isTenant = identity?.scope === "tenant";
  // 审批/拒绝：能力 approve_break_glass（仅 Owner）。发起/吊销/列出：operate。
  const canApprove = identity?.capabilities.includes("approve_break_glass") ?? false;
  const canOperate = identity?.capabilities.includes("operate") ?? false;
  // 未登录（无 whoami）→ 回退：两区都允许尝试，由后端按 token 强制（与既有「预览」范式一致）。
  const showRequestForm = isPlatform || !identity;

  return (
    <div className="view">
      <header className="view-head">
        <div>
          <h1>内容读取</h1>
          <p className="view-sub">
            要读该组织的留存内容（排障 / 支持）须经该组织<strong>最高管理员同意</strong>，获一个限时窗口（默认
            1 小时）。
            {isTenant
              ? "你是本组织最高管理员——下方可审批 / 拒绝读取请求，或随时撤回已批准的窗口。"
              : isPlatform
                ? "你是平台运营——可对目标组织发起读取请求，待其最高管理员同意后获限时读窗口。"
                : null}
          </p>
        </div>
        <Badge tone="info">{isTenant ? "审批" : isPlatform ? "发起" : "内容读取"}</Badge>
      </header>

      {!settings.adminToken && (
        <ErrorBox>
          未配置<strong>管理密钥</strong>。请到「设置」填入你的管理令牌（平台运营 token 或组织 Owner 凭证）。
        </ErrorBox>
      )}

      <Card title="目标组织">
        <Field
          label="组织 ID（org_id）"
          hint={
            isTenant
              ? "已锁定到你的登录组织（只能审批本组织的请求，跨组织一律 403）"
              : "平台运营填要读取内容的目标组织 org_id"
          }
        >
          <Combobox
            value={org}
            onChange={setOrg}
            options={orgOptions}
            placeholder="org_id"
            disabled={!!lockedOrg}
            mono
            ariaLabel="目标组织 org_id"
          />
        </Field>
      </Card>

      {showRequestForm && org.trim() && (
        <Card
          title="发起读取请求"
          subtitle="提交后进入待审批，须目标组织 Owner 同意才开启读窗口。事由会进审计并展示给 Owner。"
        >
          <div className="form">
            <Field label="读取事由 reason" hint="为何要读（工单号 / 排障描述），供 Owner 判断是否同意">
              <input
                className="input"
                placeholder="如：SUP-1234 排查客户报告的回放乱码"
                value={reason}
                onChange={(e) => setReason(e.target.value)}
                onKeyDown={(e) => e.key === "Enter" && submitRequest()}
                spellCheck={false}
                autoComplete="off"
              />
            </Field>
            <Field label="窗口时长" hint="Owner 审批后窗口的有效期；到期自动关闭，期间平台才可读本组织内容">
              <select className="input" value={ttl} onChange={(e) => setTtl(Number(e.target.value))}>
                {TTL_PRESETS.map((p) => (
                  <option key={p.secs} value={p.secs}>
                    {p.label}
                  </option>
                ))}
              </select>
            </Field>
            {requestErr && <ErrorBox>{requestErr}</ErrorBox>}
            <div className="form-actions">
              <button className="btn btn-primary" onClick={submitRequest} disabled={requesting}>
                {requesting ? <Spinner label="提交中…" /> : "发起请求"}
              </button>
            </div>
          </div>
        </Card>
      )}

      <Card
        title="读取请求"
        subtitle={isTenant ? "本组织收到的平台读取请求（最近优先）" : "对本目标组织的读取请求（最近优先）"}
        actions={
          org.trim() ? (
            <button className="btn btn-ghost btn-sm" onClick={() => load()} disabled={busy}>
              {busy ? <Spinner label="刷新中…" /> : "↻ 刷新"}
            </button>
          ) : undefined
        }
      >
        {listErr && <ErrorBox>{listErr}</ErrorBox>}
        {actErr && <ErrorBox>{actErr}</ErrorBox>}
        {!org.trim() ? (
          <Empty>请先在上方指定组织 org_id。</Empty>
        ) : rows === null ? (
          busy ? (
            <Spinner label="加载中…" />
          ) : (
            <Empty>暂无数据。</Empty>
          )
        ) : rows.length === 0 ? (
          <Empty>本组织还没有任何内容读取请求。</Empty>
        ) : (
          <div className="table-wrap">
            <table className="table">
              <thead>
                <tr>
                  <th>状态</th>
                  <th>事由</th>
                  <th>发起方</th>
                  <th>审批方</th>
                  <th>窗口时长</th>
                  <th>到期</th>
                  <th>发起时刻</th>
                  <th style={{ width: 160 }}>操作</th>
                </tr>
              </thead>
              <tbody>
                {rows.map((req) => {
                  const badge = statusBadge(req, now);
                  const isPending = req.status === "pending";
                  // 撤回（DELETE→status=revoked）的语义边界：
                  //  - approved 行：平台或 Owner 都可提前关窗（access-reducing）。
                  //  - pending 行：仅**非审批方**（平台撤回自己的请求）可撤回；Owner 是审批方，应走「拒绝」
                  //    （status=denied，明确的 consent 决定）而非「吊销」（status=revoked），否则审计语义被污染。
                  const canRevokeRow =
                    canOperate && (req.status === "approved" || (isPending && !canApprove));
                  return (
                    <Fragment key={req.id}>
                      <tr>
                        <td>
                          <Badge tone={badge.tone}>{badge.label}</Badge>
                        </td>
                        <td title={req.reason}>{req.reason}</td>
                        <td className="mono nowrap">{req.requested_by}</td>
                        <td className="mono nowrap">{req.approved_by ?? "—"}</td>
                        <td className="nowrap">{fmtDuration(req.ttl_seconds)}</td>
                        <td className="mono nowrap">{fmtAt(req.expires_at)}</td>
                        <td className="mono nowrap">{fmtAt(req.requested_at)}</td>
                        <td>
                          <div style={{ display: "flex", gap: 6, flexWrap: "wrap" }}>
                            {canApprove && isPending && (
                              <>
                                <button
                                  className="btn btn-primary btn-sm"
                                  onClick={() => approve(req)}
                                  disabled={acting === req.id}
                                >
                                  审批
                                </button>
                                <button
                                  className="btn btn-ghost btn-sm"
                                  onClick={() => deny(req)}
                                  disabled={acting === req.id}
                                >
                                  拒绝
                                </button>
                              </>
                            )}
                            {canRevokeRow && (
                              <button
                                className="btn btn-ghost btn-sm"
                                onClick={() => revoke(req)}
                                disabled={acting === req.id}
                              >
                                吊销
                              </button>
                            )}
                            {!canApprove && !canRevokeRow && <span className="note">—</span>}
                          </div>
                        </td>
                      </tr>
                      {/* 内容读取 key（migration 0015）：仅原请求者本人 + approved 行时后端才回显。粘到「设置 ·
                          内容读取令牌」处即可读本组织内容，窗口过期自动失效。 */}
                      {req.break_glass_key && (
                        <tr>
                          <td colSpan={8} style={{ background: "var(--surface-2, rgba(0,0,0,0.035))" }}>
                            <div
                              style={{
                                display: "flex",
                                alignItems: "center",
                                gap: 8,
                                flexWrap: "wrap",
                              }}
                            >
                              <Badge tone="accent">内容读取 key</Badge>
                              <code className="mono" style={{ userSelect: "all" }}>
                                {req.break_glass_key}
                              </code>
                              <button
                                className="btn btn-ghost btn-sm"
                                onClick={() => {
                                  void navigator.clipboard?.writeText(req.break_glass_key ?? "");
                                }}
                              >
                                复制
                              </button>
                              <span className="note">
                                粘到「设置 · 内容读取令牌」处即可读本组织内容；窗口过期自动失效，仅你本人可见。
                              </span>
                            </div>
                          </td>
                        </tr>
                      )}
                    </Fragment>
                  );
                })}
              </tbody>
            </table>
          </div>
        )}
      </Card>
    </div>
  );
}
