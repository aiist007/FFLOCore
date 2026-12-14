import { useCallback, useEffect, useState } from "react";
import type { Identity } from "../App";
import {
  createAdminCredential,
  deleteAdminCredential,
  getOrgs,
  listAdminCredentials,
} from "../api/client";
import type { Settings } from "../api/settings";
import type { AdminCredentialView, IssuedAdminCredentialResponse } from "../api/types";
import {
  Badge,
  Card,
  Combobox,
  type ComboboxOption,
  CopyButton,
  Empty,
  ErrorBox,
  Field,
  Spinner,
} from "../components/ui";

/** 租户管理凭证角色标签。 */
const ROLE_LABEL: Record<string, string> = {
  auditor: "审计员（只读监督）",
  operator: "运维（本组织结构写）",
  owner: "Owner（组织主）",
};

/** 据当前身份算**可签发/吊销的角色集**（与后端 `issuable_roles` 对齐，纯前端预过滤；后端仍多重强制）：
 *  平台超管 = auditor/operator/**owner**（bootstrap 租户最高权）；租户 Owner = 仅**下级**（不含 owner，
 *  防自我增生）。其余主体 = 空集（理论上能力门已挡）。 */
function issuableRoles(identity: Identity | null): string[] {
  if (!identity) return [];
  if (identity.scope === "platform" && identity.role === "superadmin")
    return ["auditor", "operator", "owner"];
  if (identity.scope === "tenant" && identity.role === "owner")
    return ["auditor", "operator"];
  return [];
}

/** RFC3339 → `YYYY-MM-DD HH:mm`（本地时区）；解析失败回退原串。 */
function fmtAt(iso: string): string {
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso;
  const p = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}`;
}

/** 组织凭证视图（RBAC Step 2b，ADR 0015 D4）：客户公司 **Tenant-Owner 自助**签发 / 列出 / 吊销本组织的下级
 *  管理凭证；平台超管亦可经此跨租户 bootstrap（含签发 owner）。
 *  - 平台超管：手填 org（bootstrap 任意租户），可签 auditor/operator/owner。
 *  - 租户 Owner：锁定本组织（lockedOrg），仅可签 / 吊**下级**（不可碰 owner——owner 名额由平台超管掌控）。 */
export function OrgCredentialsView({
  settings,
  identity,
  lockedOrg,
}: {
  settings: Settings;
  identity: Identity | null;
  lockedOrg?: string;
}) {
  // 平台超管手填 / 下拉选 org（bootstrap 任意组织）；租户 Owner 锁定本 org。
  const [org, setOrg] = useState(lockedOrg ?? "");
  useEffect(() => {
    if (lockedOrg) setOrg(lockedOrg);
  }, [lockedOrg]);

  // 组织下拉候选（平台超管 bootstrap 时方便选现有组织,仍可手填新 org）。租户身份锁定本 org 故不拉。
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

  const [creds, setCreds] = useState<AdminCredentialView[] | null>(null);
  const [listErr, setListErr] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const roles = issuableRoles(identity);
  const [role, setRole] = useState<string>(roles[0] ?? "operator");
  const [label, setLabel] = useState("");
  const [issuing, setIssuing] = useState(false);
  const [issued, setIssued] = useState<IssuedAdminCredentialResponse | null>(null);
  const [issueErr, setIssueErr] = useState<string | null>(null);

  // 身份变更后,把选中角色收敛进当前可签集（避免残留越权选项）。
  useEffect(() => {
    if (roles.length > 0 && !roles.includes(role)) setRole(roles[0]);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [identity]);

  const load = useCallback(
    async (signal?: AbortSignal) => {
      if (!org.trim()) {
        setCreds(null);
        setListErr(null);
        return;
      }
      setBusy(true);
      setListErr(null);
      try {
        const res = await listAdminCredentials(settings, org.trim(), signal);
        setCreds(res);
      } catch (e) {
        if (signal?.aborted) return;
        setCreds(null);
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

  async function issue() {
    if (!org.trim()) {
      setIssueErr("请先指定组织 org_id。");
      return;
    }
    if (!label.trim()) {
      setIssueErr("请填写凭证标签（label，进审计 actor，如 ops-team）。");
      return;
    }
    setIssuing(true);
    setIssueErr(null);
    setIssued(null);
    try {
      const res = await createAdminCredential(settings, org.trim(), role, label.trim());
      setIssued(res);
      setLabel("");
      await load();
    } catch (e) {
      setIssueErr(e instanceof Error ? e.message : String(e));
    } finally {
      setIssuing(false);
    }
  }

  async function revoke(cred: AdminCredentialView) {
    if (!window.confirm(`确认吊销凭证 ${cred.label}（${cred.role}）？吊销后该凭证立即失效、不可恢复。`)) {
      return;
    }
    setBusy(true);
    setListErr(null);
    try {
      await deleteAdminCredential(settings, org.trim(), cred.id);
      await load();
    } catch (e) {
      setListErr(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  }

  const canManage = identity?.capabilities.includes("manage_org_credentials") ?? false;
  const isTenant = identity?.scope === "tenant";

  return (
    <div className="view">
      <header className="view-head">
        <div>
          <h1>组织凭证</h1>
          <p className="view-sub">
            为本组织签发 / 吊销管理凭证（绑组织 + 功能角色，明文只在签发时返回一次）。
            {isTenant
              ? "你是 Owner——可自助管理本组织的下级凭证（审计 / 财务 / 运维），不可签发 owner。"
              : "平台超管：可跨组织 bootstrap 任意组织的凭证（含 owner）。"}
          </p>
        </div>
        <Badge tone="info">{isTenant ? "Owner 自助" : "平台 bootstrap"}</Badge>
      </header>

      {!settings.adminToken && (
        <ErrorBox>
          未配置<strong>管理密钥</strong>。请到「设置」填入你的管理令牌（平台超管 token 或组织 Owner 凭证）。
        </ErrorBox>
      )}

      {settings.adminToken && !canManage && (
        <ErrorBox>
          当前身份无<strong>组织凭证管理</strong>能力（仅组织 Owner 与平台超管可签发 / 吊销）。
        </ErrorBox>
      )}

      <Card title="目标组织">
        <Field
          label="组织 ID（org_id）"
          hint={
            isTenant
              ? "已锁定到你的登录组织（只能管理本组织凭证，跨组织一律 403）"
              : "平台超管可填任意组织 org_id 进行 bootstrap"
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

      {canManage && org.trim() && (
        <Card title="签发新凭证" subtitle="明文凭证只在签发时返回一次，请立即复制保存交付。">
          <div className="form">
            <div className="grid grid-2">
              <Field label="角色" hint="决定该凭证可访问的能力（审计 / 财务 / 运维 / Owner）">
                <select
                  className="input"
                  value={role}
                  onChange={(e) => setRole(e.target.value)}
                  disabled={roles.length === 0}
                >
                  {roles.map((r) => (
                    <option key={r} value={r}>
                      {ROLE_LABEL[r] ?? r}
                    </option>
                  ))}
                </select>
              </Field>
              <Field label="标签 label" hint="人类可读名,进审计 actor（如 ops-team）">
                <input
                  className="input"
                  placeholder="ops-team"
                  value={label}
                  onChange={(e) => setLabel(e.target.value)}
                  onKeyDown={(e) => e.key === "Enter" && issue()}
                  spellCheck={false}
                  autoComplete="off"
                />
              </Field>
            </div>
            {issueErr && <ErrorBox>{issueErr}</ErrorBox>}
            <div className="form-actions">
              <button className="btn btn-primary" onClick={issue} disabled={issuing}>
                {issuing ? <Spinner label="签发中…" /> : "签发凭证"}
              </button>
            </div>
            {issued && (
              <div className="card" style={{ borderColor: "var(--forge-yellow, #e8b923)" }}>
                <div className="card-body">
                  <h2 className="card-title">⚠️ 凭证已签发——明文只显示这一次</h2>
                  <p className="view-sub" style={{ marginTop: 4 }}>
                    {ROLE_LABEL[issued.role] ?? issued.role}（{issued.label}）。请立即复制保存并交付，
                    <strong>关闭后无法再取</strong>，服务端只存 hash；遗失只能吊销后重签。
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
                        `角色: ${ROLE_LABEL[issued.role] ?? issued.role}`,
                        `标签: ${issued.label}`,
                        `组织: ${issued.org_id}`,
                      ].join("\n")}
                      label="复制凭证"
                    />
                  </div>
                  <div className="form-actions">
                    <button className="btn btn-ghost btn-sm" onClick={() => setIssued(null)}>
                      我已保存,关闭
                    </button>
                  </div>
                </div>
              </div>
            )}
          </div>
        </Card>
      )}

      <Card
        title="本组织凭证"
        actions={
          org.trim() ? (
            <button className="btn btn-ghost btn-sm" onClick={() => load()} disabled={busy}>
              {busy ? <Spinner label="刷新中…" /> : "↻ 刷新"}
            </button>
          ) : undefined
        }
      >
        {listErr && <ErrorBox>{listErr}</ErrorBox>}
        {!org.trim() ? (
          <Empty>请先在上方指定组织 org_id。</Empty>
        ) : creds === null ? (
          busy ? (
            <Spinner label="加载中…" />
          ) : (
            <Empty>暂无数据。</Empty>
          )
        ) : creds.length === 0 ? (
          <Empty>本组织还没有任何管理凭证。可在上方「签发新凭证」创建。</Empty>
        ) : (
          <div className="table-wrap">
            <table className="table">
              <thead>
                <tr>
                  <th>标签</th>
                  <th>角色</th>
                  <th>状态</th>
                  <th>创建时刻</th>
                  <th>凭证 ID</th>
                  <th style={{ width: 80 }}>操作</th>
                </tr>
              </thead>
              <tbody>
                {creds.map((c) => {
                  // 租户 Owner 不可吊销 owner 凭证（owner 名额由平台超管掌控）——前端预隐藏吊销按钮，后端仍守卫。
                  const canRevoke = roles.includes(c.role);
                  return (
                    <tr key={c.id}>
                      <td>{c.label}</td>
                      <td>
                        <Badge tone={c.role === "owner" ? "warn" : "info"}>
                          {ROLE_LABEL[c.role] ?? c.role}
                        </Badge>
                      </td>
                      <td>
                        <Badge tone={c.disabled ? "muted" : "ok"}>
                          {c.disabled ? "已停用" : "启用"}
                        </Badge>
                      </td>
                      <td className="mono nowrap">{fmtAt(c.created_at)}</td>
                      <td className="mono">{c.id}</td>
                      <td>
                        {canRevoke ? (
                          <button
                            className="btn btn-ghost btn-sm"
                            onClick={() => revoke(c)}
                            disabled={busy}
                          >
                            吊销
                          </button>
                        ) : (
                          <span className="note" title="owner 名额由平台超管掌控">
                            —
                          </span>
                        )}
                      </td>
                    </tr>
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
