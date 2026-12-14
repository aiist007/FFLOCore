import { useCallback, useEffect, useMemo, useState } from "react";
import { getOrgs, getTenantTree, listAudit } from "../api/client";
import type { Settings } from "../api/settings";
import type {
  AuditEntry,
  AuditListResponse,
  TenantOrgInfo,
  TenantTreeResponse,
} from "../api/types";
import { Badge, Card, Combobox, Empty, ErrorBox, Field, Spinner } from "../components/ui";
import { buildVkeyLabels } from "../lib/format";

/** result 规范类别 → 语义色调（防篡改感:denied/error 高亮,ok 收敛）。 */
function resultTone(result: string): "ok" | "warn" | "err" | "muted" {
  switch (result) {
    case "ok":
      return "ok";
    case "denied":
      return "warn";
    case "error":
      return "err";
    default:
      return "muted";
  }
}

const RESULT_LABEL: Record<string, string> = {
  ok: "成功",
  denied: "拒绝",
  error: "失败",
};

/** actor 形如 `<who>:<role>`(F2 问责到角色);拆出 who + role chip,无冒号则整体作 who。 */
function splitActor(actor: string): { who: string; role: string | null } {
  const i = actor.lastIndexOf(":");
  if (i < 0) return { who: actor, role: null };
  return { who: actor.slice(0, i), role: actor.slice(i + 1) };
}

/** RFC3339 → `YYYY-MM-DD HH:mm:ss`(本地时区);解析失败回退原串。 */
function fmtAt(iso: string): string {
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso;
  const p = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(
    d.getMinutes(),
  )}:${p(d.getSeconds())}`;
}

function AuditTable({
  data,
  vkeyLabels,
}: {
  data: AuditListResponse;
  /** vkey id → 备注名;target 命中某 vkey id 时把裸 id 译成可读名(无 → 回退裸 target)。 */
  vkeyLabels: Map<string, string>;
}) {
  if (data.entries.length === 0) {
    return <Empty>该组织在当前过滤条件下无审计记录。</Empty>;
  }
  return (
    <div className="table-wrap">
      <table className="table">
        <thead>
          <tr>
            <th style={{ width: 40 }}>#</th>
            <th>时刻</th>
            <th>执行者 · 角色</th>
            <th>动作</th>
            <th>目标</th>
            <th>结果</th>
          </tr>
        </thead>
        <tbody>
          {data.entries.map((e: AuditEntry) => {
            const { who, role } = splitActor(e.actor);
            return (
              <tr key={e.id}>
                <td className="num">{e.id}</td>
                <td className="mono nowrap">{fmtAt(e.at)}</td>
                <td>
                  <span className="mono">{who}</span>
                  {role && (
                    <>
                      {" "}
                      <Badge tone="info">{role}</Badge>
                    </>
                  )}
                </td>
                <td>
                  <span className="mono">{e.action}</span>
                </td>
                <td className="mono">
                  {e.target == null ? (
                    "—"
                  ) : vkeyLabels.get(e.target) ? (
                    <>
                      <span style={{ fontWeight: 600 }}>{vkeyLabels.get(e.target)}</span>{" "}
                      <span className="muted" style={{ fontSize: 11 }}>
                        {e.target}
                      </span>
                    </>
                  ) : (
                    e.target
                  )}
                </td>
                <td>
                  <Badge tone={resultTone(e.result)}>{RESULT_LABEL[e.result] ?? e.result}</Badge>
                </td>
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}

/** 治理视图:当前可接的只读能力 = append-only 审计日志检索(auditor tier)。
 *  `lockedOrg`(RBAC Step 2b):租户身份登录时锁定到本 org——组织输入固定为本 org 且跳过 `/admin/orgs`
 *  (该端点平台专属,租户调会 403)。平台身份不传,沿用手填 + 组织下拉。 */
export function GovernanceView({
  settings,
  lockedOrg,
}: {
  settings: Settings;
  lockedOrg?: string;
}) {
  const [org, setOrg] = useState(lockedOrg ?? "");
  const [actor, setActor] = useState("");
  const [action, setAction] = useState("");
  const [target, setTarget] = useState("");
  const [limit, setLimit] = useState(100);

  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [data, setData] = useState<AuditListResponse | null>(null);
  // vkey id → 备注名(审计 target 命中 vkey 时译成可读名)。best-effort:无 operator 权限读组织树时为空,回退裸 target。
  const [vkeyLabels, setVkeyLabels] = useState<Map<string, string>>(new Map());

  // 组织下拉:列全部用户(GET /admin/orgs,auditor+ 只读)供「检索条件」直接选,免手填 org_id。
  // 拉取失败 / 未配 token / 暂无用户 → 回退手填(fail-open,不挡用)。
  const [orgList, setOrgList] = useState<TenantOrgInfo[]>([]);
  const [orgsError, setOrgsError] = useState<string | null>(null);

  // 租户身份锁定 org 时强制同步(身份在已停留本视图时才解析出来的情形)。
  useEffect(() => {
    if (lockedOrg) setOrg(lockedOrg);
  }, [lockedOrg]);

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

  // actor / action / target 下拉建议:从已检索结果里抽取去重值(无 API 枚举,故以观测值为源;仍可手填)。
  const suggest = useMemo(() => {
    const uniq = (vals: (string | null | undefined)[]) =>
      Array.from(new Set(vals.filter((v): v is string => !!v))).sort();
    const entries = data?.entries ?? [];
    return {
      actors: uniq(entries.map((e) => e.actor)),
      actions: uniq(entries.map((e) => e.action)),
      targets: uniq(entries.map((e) => e.target)),
    };
  }, [data]);

  async function search() {
    if (!org.trim()) {
      setError("请填写组织 ID（org_id）—— 审计按组织行级隔离,须指定要检索哪个组织。");
      return;
    }
    setBusy(true);
    setError(null);
    try {
      const res = await listAudit(settings, org.trim(), {
        actor: actor.trim() || undefined,
        action: action.trim() || undefined,
        target: target.trim() || undefined,
        limit,
      });
      setData(res);
      // vkey 备注名(best-effort,与主检索解耦):auditor 无 operator 权限读组织树时静默回退裸 target。
      void getTenantTree(settings, org.trim())
        .then((tree: TenantTreeResponse) => setVkeyLabels(buildVkeyLabels([tree])))
        .catch(() => setVkeyLabels(new Map()));
    } catch (err) {
      setData(null);
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  }

  return (
    <div className="view">
      <header className="view-head">
        <div>
          <h1>治理 · 审计日志</h1>
          <p className="view-sub">
            检索某组织的轨迹（重启 / Provider 接入 / 留存删除等控制面动作）。 读取本身不落审计、不破坏追加不变量。
          </p>
        </div>
        <Badge tone="info">auditor+ 只读</Badge>
      </header>

      {!settings.adminToken && (
        <ErrorBox>
          未配置 <strong>Admin Token</strong>。审计检索须经控制面 admin bearer 门(≥auditor),
          请到「设置」填入网关的 <code>FFLOCORE_ADMIN_TOKEN</code>。
        </ErrorBox>
      )}

      <Card title="检索条件">
        <div className="form">
          <div className="grid grid-2">
            <Field
              label="组织 ID（org_id,必填）"
              hint={
                lockedOrg
                  ? "已锁定到当前登录组织（组织身份,只能检索本组织）"
                  : orgsError
                    ? `组织清单拉取失败,仍可手填:${orgsError}`
                    : orgList.length > 0
                      ? "从现有组织下拉选择,或直接手填 org_id"
                      : settings.adminToken
                        ? "暂无可列组织,可直接手填 org_id"
                        : "填入 Admin Token 后可列出现有组织(也可直接手填)"
              }
            >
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
            <Field label="执行者 actor（可选）" hint="如 ops-admin:superadmin;检索后可下拉选已出现的值">
              <Combobox
                value={actor}
                onChange={setActor}
                options={suggest.actors.map((v) => ({ value: v }))}
                placeholder="（不填 = 不过滤）"
                mono
                onEnter={search}
                ariaLabel="执行者 actor"
              />
            </Field>
          </div>
          <div className="grid grid-3">
            <Field label="动作 action（可选）" hint="如 kernel.reload / retention.delete;检索后可下拉选已出现的值">
              <Combobox
                value={action}
                onChange={setAction}
                options={suggest.actions.map((v) => ({ value: v }))}
                placeholder="（不填 = 不过滤）"
                mono
                onEnter={search}
                ariaLabel="动作 action"
              />
            </Field>
            <Field label="目标 target（可选）" hint="检索后可下拉选已出现的值">
              <Combobox
                value={target}
                onChange={setTarget}
                options={suggest.targets.map((v) => ({ value: v }))}
                placeholder="（不填 = 不过滤）"
                mono
                onEnter={search}
                ariaLabel="目标 target"
              />
            </Field>
            <Field label="条数上限 limit" hint="默认 100,夹到 [1,1000]">
              <input
                className="input mono"
                type="number"
                min={1}
                max={1000}
                value={limit}
                onChange={(e) => setLimit(Number(e.target.value) || 100)}
              />
            </Field>
          </div>
          <div className="form-actions">
            <button className="btn btn-primary" onClick={search} disabled={busy}>
              {busy ? <Spinner label="检索中…" /> : "检索审计"}
            </button>
          </div>
        </div>
      </Card>

      {error && <ErrorBox>{error}</ErrorBox>}

      {data && (
        <Card
          title="审计记录"
          subtitle={`组织 ID ${data.org_id} · 命中 ${data.count} 条（时间倒序）`}
        >
          <AuditTable data={data} vkeyLabels={vkeyLabels} />
        </Card>
      )}
    </div>
  );
}
