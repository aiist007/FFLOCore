import { useCallback, useEffect, useRef, useState } from "react";
import {
  deleteOrgProviderCredential,
  getOrgs,
  listOrgProviderCredentials,
  setOrgProviderCredential,
} from "../api/client";
import type { Settings } from "../api/settings";
import {
  Badge,
  Card,
  Combobox,
  type ComboboxOption,
  ErrorBox,
  Field,
  Spinner,
} from "../components/ui";

/** 常用 genmedia 槽预设（datalist 提示；手填任意槽亦可）。 */
const GENMEDIA_SLOTS = [
  "genmedia_gemini_api_key",
  "genmedia_mimo_api_key",
  "genmedia_seedance_api_key",
  "genmedia_veo_api_key",
];

/** 常用普通 LLM 槽预设（Stage 3b Owner 自助场景：平台 provider 矩阵的常规 key）。 */
const LLM_SLOTS = [
  "openai_api_key",
  "anthropic_api_key",
  "deepseek_api_key",
  "groq_api_key",
  "mistral_api_key",
  "xai_api_key",
  "together_api_key",
  "fireworks_api_key",
];

/** 合并的 slot 预设（datalist 一次性提示）。手填任意 slot 也可（如未来新加 provider）。 */
const ALL_KEY_SLOTS = [...GENMEDIA_SLOTS, ...LLM_SLOTS];

/** per-org BYOK 上游 Key 管理（ADR 0017 D5 写侧 + Stage 3b Owner 自助）。
 *  平台运维（Operate）⊕ 租户 Owner（ManageOrgCredentials）均可管理本 org 上游凭证。
 *  tenant 身份（lockedOrg）→ org 锁本组织、隐藏选 org UI；platform 身份→ 自由选 org。 */
export function OrgProviderKeysView({
  settings,
  lockedOrg,
}: {
  settings: Settings;
  lockedOrg?: string;
}) {
  const [org, setOrg] = useState(lockedOrg ?? "");
  const [orgOptions, setOrgOptions] = useState<ComboboxOption[]>([]);

  const [writable, setWritable] = useState<boolean | null>(null);
  const [slots, setSlots] = useState<string[]>([]);
  const [loading, setLoading] = useState(false);
  const [loadErr, setLoadErr] = useState<string | null>(null);
  // 单调递增请求号：防手动 ↻ 或 onChanged 并发时旧响应覆盖新响应（同 Credentials.tsx 模式）。
  const reqIdRef = useRef(0);

  // tenant 身份：org 锁本组织、不取 org 列表（也调不通 /admin/orgs）。
  useEffect(() => {
    if (!settings.adminToken || lockedOrg) {
      setOrgOptions([]);
      return;
    }
    const ctrl = new AbortController();
    getOrgs(settings, ctrl.signal)
      .then((res) => setOrgOptions(res.orgs.map((o) => ({ value: o.id, label: o.name }))))
      .catch(() => {
        if (!ctrl.signal.aborted) setOrgOptions([]);
      });
    return () => ctrl.abort();
  }, [settings, lockedOrg]);

  const refresh = useCallback(
    (signal?: AbortSignal) => {
      const orgId = org.trim();
      if (!orgId || !settings.adminToken) {
        setWritable(null);
        setSlots([]);
        setLoadErr(null);
        return;
      }
      const id = ++reqIdRef.current;
      const stale = () => signal?.aborted || id !== reqIdRef.current;
      // 切 org 或 refresh 开始即清旧数据，避免残影误导运维。
      setSlots([]);
      setWritable(null);
      setLoading(true);
      setLoadErr(null);
      listOrgProviderCredentials(settings, orgId, signal)
        .then((res) => {
          if (stale()) return;
          setWritable(res.writable);
          setSlots(res.slots);
        })
        .catch((e: unknown) => {
          if (!stale()) {
            setSlots([]);
            setLoadErr(e instanceof Error ? e.message : String(e));
          }
        })
        .finally(() => {
          if (!stale()) setLoading(false);
        });
    },
    [settings, org],
  );

  useEffect(() => {
    const ctrl = new AbortController();
    refresh(ctrl.signal);
    return () => ctrl.abort();
  }, [refresh]);

  return (
    <div className="view">
      <header className="view-head">
        <div>
          <h1>BYOK 设置</h1>
        </div>
        <Badge tone="warn">平台运维专属</Badge>
      </header>

      {!settings.adminToken && (
        <ErrorBox>
          未配置<strong>管理密钥</strong>。请到「设置」填入 Admin Token（operator 或超管）。
        </ErrorBox>
      )}

      {settings.adminToken && (
        <>
          <Card title="目标组织">
            <Field
              label="组织 ID（org_id）"
              hint={lockedOrg ? "本组织凭证（tenant 身份锁本组织）" : "选择或手填要配置专属上游 Key 的租户 org_id"}
            >
              <Combobox
                value={org}
                onChange={setOrg}
                options={orgOptions}
                placeholder="org_id"
                mono
                disabled={Boolean(lockedOrg)}
                ariaLabel="目标组织 org_id"
              />
            </Field>
          </Card>

          {org.trim() && (() => {
            // 归一 trim：子组件一律拿 orgId，不受输入框末尾空白影响写端点。
            const orgId = org.trim();
            return (
            <>
              {writable === false && (
                <Card title="当前不可落盘">
                  <p className="note note-warn">
                    网关未配置可落盘凭证后端（<code>FFLOCORE_TENANT_CREDENTIALS</code>
                    ）。无法经控制台写入；请改用环境变量（
                    <code>FFLOCORE_GENMEDIA_&lt;PROVIDER&gt;_API_KEY</code>
                    ）或 Vault 带外配置，或设置后重启网关。
                  </p>
                </Card>
              )}

              <Card
                title={`${orgId} 专属上游 Key`}
                subtitle="已配槽名（只名不值，密钥永不回显）"
                actions={
                  <button
                    className="btn btn-ghost btn-sm"
                    type="button"
                    onClick={() => refresh()}
                    disabled={loading}
                  >
                    {loading ? <Spinner label="刷新中…" /> : "↻ 刷新"}
                  </button>
                }
              >
                {loadErr && <ErrorBox>{loadErr}</ErrorBox>}
                {loading && slots.length === 0 ? (
                  <Spinner label="加载中…" />
                ) : slots.length === 0 ? (
                  <p className="muted">
                    该租户当前无专属上游 Key——走平台共享 Key。
                    在下方「设置专属 Key」填入后，该租户的上游请求将切换到自备 Key。
                  </p>
                ) : (
                  <div className="table-wrap">
                    <table className="table">
                      <thead>
                        <tr>
                          <th>凭证槽 (slot)</th>
                          <th style={{ width: 90 }}>状态</th>
                          <th style={{ width: 220 }}>操作</th>
                        </tr>
                      </thead>
                      <tbody>
                        {slots.map((slot) => (
                          <OrgSlotRow
                            key={slot}
                            slot={slot}
                            org={orgId}
                            settings={settings}
                            disabled={writable === false}
                            onChanged={refresh}
                          />
                        ))}
                      </tbody>
                    </table>
                  </div>
                )}
              </Card>

              <SetOrgKeyCard
                org={orgId}
                settings={settings}
                disabled={writable === false}
                onSaved={refresh}
              />
            </>
            );
          })()}
        </>
      )}
    </div>
  );
}

/** 已配置槽行：支持内联更新 Key 和删除（删后该 org 回落平台共享 key）。 */
function OrgSlotRow({
  slot,
  org,
  settings,
  disabled,
  onChanged,
}: {
  slot: string;
  org: string;
  settings: Settings;
  disabled: boolean;
  onChanged: () => void;
}) {
  const [editing, setEditing] = useState(false);
  const [secret, setSecret] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [confirmingDelete, setConfirmingDelete] = useState(false);

  async function save() {
    if (!secret) return;
    setBusy(true);
    setError(null);
    try {
      await setOrgProviderCredential(settings, org, slot, secret);
      setSecret("");
      setEditing(false);
      onChanged();
    } catch (e: unknown) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  }

  async function del() {
    setBusy(true);
    setError(null);
    try {
      await deleteOrgProviderCredential(settings, org, slot);
      setConfirmingDelete(false);
      onChanged();
    } catch (e: unknown) {
      setError(e instanceof Error ? e.message : String(e));
      setConfirmingDelete(false);
    } finally {
      setBusy(false);
    }
  }

  return (
    <tr>
      <td className="mono">{slot}</td>
      <td>
        <Badge tone="ok">已配置</Badge>
      </td>
      <td>
        {editing ? (
          <div style={{ display: "flex", flexDirection: "column", gap: 6 }}>
            <input
              className="input mono"
              type="password"
              placeholder="新 Key（上游真密钥）"
              value={secret}
              onChange={(e) => setSecret(e.target.value)}
              onKeyDown={(e) => e.key === "Enter" && save()}
              autoComplete="off"
              disabled={busy}
              // eslint-disable-next-line jsx-a11y/no-autofocus
              autoFocus
            />
            <div style={{ display: "flex", gap: 6 }}>
              <button
                className="btn btn-primary btn-sm"
                type="button"
                onClick={save}
                disabled={busy || !secret}
              >
                {busy ? <Spinner label="保存中…" /> : "保存"}
              </button>
              <button
                className="btn btn-ghost btn-sm"
                type="button"
                onClick={() => {
                  setEditing(false);
                  setSecret("");
                  setError(null);
                }}
                disabled={busy}
              >
                取消
              </button>
            </div>
          </div>
        ) : confirmingDelete ? (
          <div style={{ display: "flex", gap: 6, alignItems: "center" }}>
            <span className="muted" style={{ fontSize: 12 }}>
              删后回落平台共享 Key，确认？
            </span>
            <button
              className="btn btn-danger btn-sm"
              type="button"
              onClick={del}
              disabled={busy}
            >
              {busy ? "…" : "确认删"}
            </button>
            <button
              className="btn btn-ghost btn-sm"
              type="button"
              onClick={() => setConfirmingDelete(false)}
              disabled={busy}
            >
              取消
            </button>
          </div>
        ) : (
          <div style={{ display: "flex", gap: 6 }}>
            <button
              className="btn btn-ghost btn-sm"
              type="button"
              onClick={() => {
                setEditing(true);
                setError(null);
              }}
              disabled={disabled}
            >
              更新 Key
            </button>
            <button
              className="btn btn-ghost btn-sm"
              type="button"
              onClick={() => {
                setConfirmingDelete(true);
                setError(null);
              }}
              disabled={disabled}
            >
              删除
            </button>
          </div>
        )}
        {error && <ErrorBox>{error}</ErrorBox>}
      </td>
    </tr>
  );
}

/** 新增 / 设置一条 per-org 上游 Key（也可用于更新已有槽）。 */
function SetOrgKeyCard({
  org,
  settings,
  disabled,
  onSaved,
}: {
  org: string;
  settings: Settings;
  disabled: boolean;
  onSaved: () => void;
}) {
  const [slot, setSlot] = useState("");
  const [secret, setSecret] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [ok, setOk] = useState<string | null>(null);

  async function save() {
    const s = slot.trim();
    if (!s || !secret) return;
    setBusy(true);
    setError(null);
    setOk(null);
    try {
      const res = await setOrgProviderCredential(settings, org, s, secret);
      setOk(res.note);
      setSlot("");
      setSecret("");
      onSaved();
    } catch (e: unknown) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  }

  return (
    <Card
      title="设置专属 Key"
      subtitle="新增槽或覆盖已有槽的 Key；保存后即时生效，密钥仅存服务端"
    >
      <div className="form">
        <div className="grid grid-2">
          <Field
            label="凭证槽 (slot)"
            hint="约定格式 genmedia_<provider>_api_key；可手填任意槽名"
          >
            <Combobox
              value={slot}
              onChange={setSlot}
              options={ALL_KEY_SLOTS.map((s) => ({ value: s }))}
              placeholder="deepseek_api_key / genmedia_gemini_api_key …"
              disabled={disabled}
              mono
              ariaLabel="凭证槽 slot"
            />
          </Field>
          <Field label="上游真 Key" hint="厂商密钥；保存后仅存服务端、不回显">
            <input
              className="input mono"
              type="password"
              placeholder="sk-… 或 Bearer …"
              value={secret}
              onChange={(e) => setSecret(e.target.value)}
              onKeyDown={(e) => e.key === "Enter" && save()}
              autoComplete="off"
              disabled={disabled}
            />
          </Field>
        </div>
        <div className="form-actions">
          <button
            className="btn btn-primary"
            type="button"
            onClick={save}
            disabled={busy || disabled || !slot.trim() || !secret}
          >
            {busy ? <Spinner label="保存中…" /> : "保存 Key"}
          </button>
        </div>
        {error && <ErrorBox>{error}</ErrorBox>}
        {ok && (
          <p className="note" style={{ marginTop: 8 }}>
            ✅ {ok}
          </p>
        )}
      </div>
    </Card>
  );
}
