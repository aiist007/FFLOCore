// 数据流程 · 留存设置（B4a 只读内省 + B4b 在线热切）：默认档位 + per-org 覆盖 + 挖掘 opt-in + guardrail
// PII 状态。数据取自 `GET /admin/retention-config`。B4b：operator+ 可在线热切 per-org 档位（无需重启）、
// superadmin 可热切挖掘 opt-in 授权。默认档位由 env `FFLOCORE_RETENTION_DEFAULT_TIER` 配置，运行期不可热切。
import { useCallback, useEffect, useState } from "react";
import { getRetentionConfig, setMiningOptIn, setRetentionTier } from "../api/client";
import type { Role } from "../App";
import type { Settings } from "../api/settings";
import type { RetentionConfig, RetentionTier } from "../api/types";
import { Badge, Card, Empty, ErrorBox, Field, Spinner } from "../components/ui";

const TIERS: RetentionTier[] = ["off", "metadata", "full"];

/** 档位徽章色：full=warn（存原文,最敏感）/ metadata=info / off=muted。 */
function tierTone(tier: RetentionTier): "warn" | "info" | "muted" {
  if (tier === "full") return "warn";
  if (tier === "metadata") return "info";
  return "muted";
}

/** 某 org 的生效 PII 脱敏状态（per-org 覆盖优先,否则默认）。 */
function effectivePiiActive(cfg: RetentionConfig, orgId: string): boolean {
  const ov = cfg.guardrail.overrides.find((o) => o.org_id === orgId);
  return ov ? ov.pii_active : cfg.guardrail.default_pii_active;
}

export function RetentionSettingsTab({ settings, role }: { settings: Settings; role: Role }) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [cfg, setCfg] = useState<RetentionConfig | null>(null);

  // B4b 热切：operator+ 可改档位，superadmin 可改挖掘授权（视图角色只是 UI gate，服务端 token 才是真闸）。
  const canEditTier = role === "operator" || role === "superadmin";
  const canEditOptIn = role === "superadmin";
  const [mutating, setMutating] = useState(false);
  const [mutError, setMutError] = useState<string | null>(null);
  const [newOrg, setNewOrg] = useState("");
  const [newTier, setNewTier] = useState<RetentionTier>("metadata");
  const [newOptInOrg, setNewOptInOrg] = useState("");

  const load = useCallback(
    (signal?: AbortSignal) => {
      if (!settings.adminToken) {
        setCfg(null);
        return;
      }
      setBusy(true);
      setError(null);
      getRetentionConfig(settings, signal)
        .then((res) => {
          setCfg(res);
          setError(null);
        })
        .catch((e: unknown) => {
          if (signal?.aborted) return;
          setError(e instanceof Error ? e.message : "留存配置拉取失败");
        })
        .finally(() => {
          if (!signal?.aborted) setBusy(false);
        });
    },
    [settings],
  );

  useEffect(() => {
    const ctrl = new AbortController();
    load(ctrl.signal);
    return () => ctrl.abort();
  }, [load]);

  // 热切动作：成功即用返回的活配置刷新（handler 返 `GET /admin/retention-config` 同形）。
  async function mutate(fn: () => Promise<RetentionConfig>) {
    setMutating(true);
    setMutError(null);
    try {
      setCfg(await fn());
    } catch (e: unknown) {
      setMutError(e instanceof Error ? e.message : "操作失败");
    } finally {
      setMutating(false);
    }
  }

  if (!settings.adminToken) {
    return (
      <ErrorBox>
        留存设置需要 Admin Token（auditor 档即可查看；改档需 operator+）。请到「设置」填入网关的{" "}
        <code>FFLOCORE_ADMIN_TOKEN</code>。
      </ErrorBox>
    );
  }

  if (busy && !cfg) return <Spinner label="读取留存配置…" />;
  if (error) return <ErrorBox>{error}</ErrorBox>;
  if (!cfg) return <Empty>暂无留存配置。</Empty>;

  // full 档却无 PII 脱敏的 org（boot 闸 F11 本应拦下,出现即配置漂移——红色阻断警告解释）。
  const fullTierOrgs = cfg.overrides.filter((o) => o.tier === "full");
  const defaultIsFull = cfg.default_tier === "full";

  /** 档位下拉：full 选项在该 org PII 未开时禁用（前端预判，后端 F11 闸兜底）。 */
  function tierSelect(orgId: string, current: RetentionTier) {
    const piiOk = effectivePiiActive(cfg!, orgId);
    return (
      <select
        className="input mono"
        style={{ maxWidth: 140 }}
        value={current}
        disabled={mutating}
        onChange={(e) => mutate(() => setRetentionTier(settings, orgId, e.target.value as RetentionTier))}
      >
        {TIERS.map((t) => (
          <option key={t} value={t} disabled={t === "full" && !piiOk}>
            {t}
            {t === "full" && !piiOk ? "（需先开 PII）" : ""}
          </option>
        ))}
      </select>
    );
  }

  return (
    <div className="form">
      <p className="note" style={{ marginTop: 0 }}>
        留存档位决定每个组织落什么内容（off=不留 / metadata=仅元数据 / full=含原文冷存）。
        {canEditTier ? (
          <>
            {" "}
            档位变更<b>在线热切、即时生效</b>（无需重启，仅 per-org 覆盖可改）。
          </>
        ) : (
          <>
            {" "}
            当前视图角色<b>只读</b>——改档需 operator+ 角色 + 令牌。
          </>
        )}
      </p>

      {mutError && <ErrorBox>{mutError}</ErrorBox>}

      <Card title="默认留存档位">
        <div style={{ display: "flex", alignItems: "center", gap: 10 }}>
          <Badge tone={tierTone(cfg.default_tier)}>{cfg.default_tier}</Badge>
          <span className="note">
            未在下方「per-org 覆盖」中列出的组织一律适用此档。默认档由 env{" "}
            <code>FFLOCORE_RETENTION_DEFAULT_TIER</code> 配置，<b>不可在线热切</b>（改 env 重启生效）；
            本页只热切 per-org 覆盖。
            {defaultIsFull && (
              <>
                {" "}
                默认即 full：所有未覆盖组织都冷存原文，须默认 guardrail 开启 PII 脱敏（boot 闸 F11）。
              </>
            )}
          </span>
        </div>
      </Card>

      <Card title={`per-org 档位覆盖（${cfg.overrides.length}）`}>
        {cfg.overrides.length === 0 ? (
          <Empty>无 per-org 覆盖，全部组织适用默认档位。</Empty>
        ) : (
          <div className="table-wrap">
          <table className="table">
            <thead>
              <tr>
                <th>组织 ID</th>
                <th>留存档位</th>
                <th>PII 脱敏（full 档要求）</th>
              </tr>
            </thead>
            <tbody>
              {cfg.overrides.map((o) => {
                const pii = effectivePiiActive(cfg, o.org_id);
                return (
                  <tr key={o.org_id}>
                    <td className="mono">{o.org_id}</td>
                    <td>
                      {canEditTier ? (
                        tierSelect(o.org_id, o.tier)
                      ) : (
                        <Badge tone={tierTone(o.tier)}>{o.tier}</Badge>
                      )}
                    </td>
                    <td>
                      {o.tier === "full" ? (
                        pii ? (
                          <Badge tone="ok">PII 脱敏已开</Badge>
                        ) : (
                          <Badge tone="err">⚠ full 档却无 PII 脱敏</Badge>
                        )
                      ) : (
                        <span className="note">—（非 full 档不要求）</span>
                      )}
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
          </div>
        )}
        {fullTierOrgs.some((o) => !effectivePiiActive(cfg, o.org_id)) && (
          <ErrorBox>
            存在 full 档但无 PII 脱敏的组织——此组合本应被启动闸（F11）拦下，出现即配置漂移，请核对
            guardrail 配置后重启网关。
          </ErrorBox>
        )}
        {canEditTier && (
          <div className="grid grid-3" style={{ marginTop: 12, alignItems: "end" }}>
            <label className="field">
              <span className="field-label">新增/设置覆盖 · 组织 ID</span>
              <input
                className="input mono"
                placeholder="org_id"
                value={newOrg}
                onChange={(e) => setNewOrg(e.target.value)}
              />
            </label>
            <label className="field">
              <span className="field-label">档位</span>
              <select
                className="input mono"
                value={newTier}
                onChange={(e) => setNewTier(e.target.value as RetentionTier)}
              >
                {TIERS.map((t) => (
                  <option key={t} value={t}>
                    {t}
                  </option>
                ))}
              </select>
            </label>
            <button
              type="button"
              className="btn"
              disabled={mutating || newOrg.trim() === ""}
              onClick={() =>
                mutate(async () => {
                  const res = await setRetentionTier(settings, newOrg.trim(), newTier);
                  setNewOrg("");
                  return res;
                })
              }
            >
              {mutating ? "热切中…" : "设置覆盖"}
            </button>
          </div>
        )}
      </Card>

      <Card title="Guardrail PII 脱敏状态">
        <Field label="默认 guardrail PII 脱敏">
          {cfg.guardrail.default_pii_active ? (
            <Badge tone="ok">已启用（pii_mode ≠ off）</Badge>
          ) : (
            <Badge tone="muted">未启用 / 未配 guardrail</Badge>
          )}
        </Field>
        {cfg.guardrail.overrides.length > 0 && (
          <div className="table-wrap">
          <table className="table">
            <thead>
              <tr>
                <th>组织 ID</th>
                <th>PII 脱敏</th>
              </tr>
            </thead>
            <tbody>
              {cfg.guardrail.overrides.map((o) => (
                <tr key={o.org_id}>
                  <td className="mono">{o.org_id}</td>
                  <td>
                    {o.pii_active ? (
                      <Badge tone="ok">已启用</Badge>
                    ) : (
                      <Badge tone="muted">关闭</Badge>
                    )}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
          </div>
        )}
        <p className="note" style={{ marginBottom: 0 }}>
          guardrail PII 状态<b>不在本页热切</b>（M4 范围）——它由 <code>FFLOCORE_GUARDRAIL_POLICIES</code>
          配置、重启生效；此处展示现行值供 full 档前置校验参考。
        </p>
      </Card>

      <Card title={`P5 挖掘授权 opt-in（${cfg.mining_optin.length}）`}>
        <p className="note" style={{ marginTop: 0 }}>
          <b>与留存档位解耦</b>——「留了存 ≠ 授权挖掘」。仅下列组织显式 opt-in 后，其留存语料才可经
          导出端点供数据挖掘；默认全部未 opt-in。
          {canEditOptIn ? (
            <>
              {" "}
              授权变更<b>在线热切、即时生效</b>（superadmin）。
            </>
          ) : (
            <>
              {" "}
              授权变更需 <b>superadmin</b> 角色 + 令牌（授权属强权动作）。
            </>
          )}
        </p>
        {cfg.mining_optin.length === 0 ? (
          <Empty>无组织 opt-in 挖掘（默认全关）。</Empty>
        ) : (
          <div style={{ display: "flex", flexWrap: "wrap", gap: 8 }}>
            {cfg.mining_optin.map((org) => (
              <span key={org} style={{ display: "inline-flex", alignItems: "center", gap: 4 }}>
                <Badge tone="accent">{org}</Badge>
                {canEditOptIn && (
                  <button
                    type="button"
                    className="btn btn-sm"
                    disabled={mutating}
                    onClick={() => mutate(() => setMiningOptIn(settings, org, false))}
                    title="撤销该组织的挖掘授权"
                  >
                    撤销
                  </button>
                )}
              </span>
            ))}
          </div>
        )}
        {canEditOptIn && (
          <div className="grid grid-2" style={{ marginTop: 12, alignItems: "end" }}>
            <label className="field">
              <span className="field-label">授权组织挖掘 · 组织 ID</span>
              <input
                className="input mono"
                placeholder="org_id"
                value={newOptInOrg}
                onChange={(e) => setNewOptInOrg(e.target.value)}
              />
            </label>
            <button
              type="button"
              className="btn"
              disabled={mutating || newOptInOrg.trim() === ""}
              onClick={() =>
                mutate(async () => {
                  const res = await setMiningOptIn(settings, newOptInOrg.trim(), true);
                  setNewOptInOrg("");
                  return res;
                })
              }
            >
              {mutating ? "热切中…" : "授权挖掘"}
            </button>
          </div>
        )}
      </Card>
    </div>
  );
}
