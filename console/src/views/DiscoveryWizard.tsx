import { useEffect, useRef, useState } from "react";
import { applyDraft, discoverProvider, setCredential } from "../api/client";
import type { Settings } from "../api/settings";
import type {
  AddProviderResponse,
  ApplyDraftResponse,
  ProviderEndpointEntry,
  ResolvedModel,
  WireProtocol,
} from "../api/types";
import { Badge, Card, CopyButton, ErrorBox, Field, Spinner } from "../components/ui";
import {
  CONFIDENCE_LABEL,
  PROTOCOL_LABEL,
  PROVENANCE_LABEL,
  REASONING_LABEL,
  confidenceTone,
  fmtCtx,
  formatPricing,
} from "../lib/format";
import { PROVIDER_PRESETS, providerSlot } from "../lib/providers";

interface FormState {
  baseUrl: string;
  providerId: string;
  apiKey: string;
  apiKeyEnv: string;
  useOpenrouter: boolean;
}

const EMPTY: FormState = {
  baseUrl: "",
  providerId: "",
  apiKey: "",
  apiKeyEnv: "",
  useOpenrouter: false,
};

// 快填预设取自共享 `PROVIDER_PRESETS`（与「供应商API KEY」共用一份,保证一致）。
const PRESETS = PROVIDER_PRESETS;

export function DiscoveryWizard({ settings }: { settings: Settings }) {
  const [form, setForm] = useState<FormState>(EMPTY);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [result, setResult] = useState<AddProviderResponse | null>(null);

  const set = <K extends keyof FormState>(k: K, v: FormState[K]) =>
    setForm((f) => ({ ...f, [k]: v }));

  async function run(e: React.FormEvent) {
    e.preventDefault();
    if (!form.baseUrl.trim()) {
      setError("请填写 base_url");
      return;
    }
    setBusy(true);
    setError(null);
    try {
      const resp = await discoverProvider(settings, {
        base_url: form.baseUrl.trim(),
        provider_id: form.providerId.trim() || undefined,
        api_key: form.apiKey.trim() || undefined,
        api_key_env: form.apiKeyEnv.trim() || undefined,
        use_openrouter: form.useOpenrouter,
      });
      setResult(resp);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
      setResult(null);
    } finally {
      setBusy(false);
    }
  }

  return (
    <div className="view">
      <header className="view-head">
        <div>
          <h1>添加模型</h1>
          <p className="view-sub">
            只需提供 base_url（+ api key可选填），网关并发探测多类协议端点、拉模型库、核实
            models.dev / LiteLLM 种子能力与价格，产生可直接添加的配置代码。探测发现的模型需添加模型库后才可使用。
          </p>
        </div>
      </header>

      <Card title="探测输入">
        <form className="form" onSubmit={run}>
          <div className="presets">
            <span className="presets-label">快填：</span>
            {PRESETS.map((p) => (
              <button
                key={p.label}
                type="button"
                className="chip chip-btn"
                onClick={() =>
                  setForm((f) => ({ ...f, baseUrl: p.baseUrl, providerId: p.providerId }))
                }
              >
                {p.label}
              </button>
            ))}
          </div>

          <div className="grid grid-2">
            <Field label="base_url *" hint="可裸 root 或带 /v1、/anthropic、/compatible-mode/v1 等后缀，请核对url确保是上游厂商官方提供的链接">
              <input
                className="input mono"
                placeholder="https://api.example.com"
                value={form.baseUrl}
                onChange={(e) => set("baseUrl", e.target.value)}
                spellCheck={false}
              />
            </Field>
            <Field label="provider_id" hint="供查 models.dev 种子；省略则从 host 派生">
              <input
                className="input mono"
                placeholder="（可选）example"
                value={form.providerId}
                onChange={(e) => set("providerId", e.target.value)}
                spellCheck={false}
              />
            </Field>
            <Field
              label="api_key"
              hint="探测时注入鉴权头；多数 /models 401≠404 仍可探活，省略也行。填了的话，合并模型后会自动存为该供应商的上游 Key（落服务端 secret 后端）。"
            >
              <input
                className="input mono"
                type="password"
                placeholder="（可选）上游凭证（填了合并后自动存为该供应商 Key）"
                value={form.apiKey}
                onChange={(e) => set("apiKey", e.target.value)}
                autoComplete="off"
              />
            </Field>
            <Field label="api_key_env" hint="省略按 provider_id 派生 <UPPER>_API_KEY；同一个provider多账户可以自定义provider_id和key名">
              <input
                className="input mono"
                placeholder="（可选）EXAMPLE_API_KEY"
                value={form.apiKeyEnv}
                onChange={(e) => set("apiKeyEnv", e.target.value)}
                spellCheck={false}
              />
            </Field>
          </div>

          <div className="form-actions">
            <button className="btn btn-primary" type="submit" disabled={busy}>
              {busy ? <Spinner label="探测中…" /> : "开始发现"}
            </button>
            {result && (
              <button
                type="button"
                className="btn btn-ghost"
                onClick={() => {
                  setResult(null);
                  setError(null);
                }}
              >
                清空结果
              </button>
            )}
          </div>
        </form>
      </Card>

      {error && <ErrorBox>{error}</ErrorBox>}

      {result && (
        <DiscoveryResult resp={result} settings={settings} probedApiKey={form.apiKey.trim()} />
      )}
    </div>
  );
}

function DiscoveryResult({
  resp,
  settings,
  probedApiKey,
}: {
  resp: AddProviderResponse;
  settings: Settings;
  probedApiKey: string;
}) {
  const d = resp.discovery;
  const liveCount = d.live_protocols.length;
  const aliveEndpoints = d.endpoints.filter((e) => e.alive === true).length;

  return (
    <>
      <Card
        title={
          <span>
            发现结果 · <span className="mono">{d.provider_id}</span>
          </span>
        }
        subtitle={<span className="mono">{d.root}</span>}
      >
        <div className="summary">
          <Stat n={liveCount} label="活协议" />
          <Stat n={aliveEndpoints} label="活端点" />
          <Stat n={d.models.length} label="发现模型" />
          <Stat n={resp.draft_entry_count} label="草稿条目" tone="accent" />
          {resp.native_variant_count > 0 && (
            <Stat n={resp.native_variant_count} label="原生变体" tone="accent" />
          )}
          {resp.gemini_entry_count > 0 && (
            <Stat n={resp.gemini_entry_count} label="Gemini 原生" tone="accent" />
          )}
        </div>
        <div className="live-protocols">
          {liveCount === 0 ? (
            <span className="muted">未探到任何活协议（连不通或全 404，已 fail-open 返回空草稿）。</span>
          ) : (
            d.live_protocols.map((p) => {
              const eps = d.endpoints.filter((e) => e.protocol === p && e.alive === true);
              const onlySuspect = eps.length > 0 && eps.every(isFalsePositive);
              return (
                <Badge key={p} tone={onlySuspect ? "warn" : "ok"}>
                  {PROTOCOL_LABEL[p]}
                  {onlySuspect ? " ?" : ""}
                </Badge>
              );
            })
          )}
        </div>
      </Card>

      {d.endpoints.length > 0 && <EndpointsTable endpoints={d.endpoints} />}
      {d.models.length > 0 && <ModelsTable models={d.models} native={d.native_protocols} />}

      <GapsSection resp={resp} />

      <Card
        title="添加到本地模型库"
        subtitle="勾选要加入的模型，并重启；也可展开代码库以复制原始配置手动添加"
        actions={resp.tz_config_fragment ? <CopyButton text={resp.tz_config_fragment} /> : null}
      >
        {resp.tz_config_fragment ? (
          <ApplyDraft
            fragment={resp.tz_config_fragment}
            settings={settings}
            providerId={d.provider_id}
            probedApiKey={probedApiKey}
          />
        ) : (
          <p className="muted">无可合并片段（仅译 Chat/OpenAI 兼容路径，本次未发现可译模型）。</p>
        )}
      </Card>
    </>
  );
}

/** 草稿里一个模型块（一段可独立合并的 `[models."alias"]` + 其 providers 子表）。 */
interface DraftModel {
  alias: string;
  upstream: string; // 主 provider 的 model_name（仅展示用）
  block: string; // 该模型的 TOML 表行（基名 + 其原生变体块；仅表头+键值,无注释,可单独合并)
  nativeProtocols: string[]; // 折进本基名的原生协议 token（如 ["anthropic"]）；空 = 仅 chat
}

/** 把渲染出的 TZ 草稿按 `[models."alias"]` 边界拆成逐模型块（与 render_owned 输出格式对齐）。
 *  仅提取表行(表头+键值),丢注释/分区/空行 —— 拼回的子片段仍是合法 TOML,可只合并选中的模型。
 *  **折叠原生变体**(决策③)：`base#token` 是内部变体(与基名同源、客户端只调基名),其块**并入基名块**、
 *  token 记为基名的原生协议,不作独立可选行。孤儿变体(基名缺失)兜底仍单列,避免静默漏配。 */
function parseDraftModels(fragment: string): DraftModel[] {
  const order: string[] = [];
  const lines = new Map<string, string[]>();
  const upstream = new Map<string, string>();
  let current: string | null = null;
  for (const raw of fragment.split("\n")) {
    const t = raw.trim();
    const m = t.match(/^\[models\."(.+?)"\]$/); // [models."alias"]
    const p = t.match(/^\[models\."(.+?)"\.providers\./); // [models."alias".providers.x]
    if (m || p) {
      current = (m ?? p)![1];
      if (!lines.has(current)) {
        lines.set(current, []);
        order.push(current);
      }
      lines.get(current)!.push(raw);
      continue;
    }
    if (t.startsWith("[")) {
      current = null; // 其它表(如 functions) → 结束当前模型归属
      continue;
    }
    if (current && t !== "" && !t.startsWith("#")) {
      lines.get(current)!.push(raw);
      const mm = t.match(/^model_name\s*=\s*"(.+?)"/);
      if (mm && !upstream.has(current)) upstream.set(current, mm[1]);
    }
  }
  // 基名 = 非变体 + 孤儿变体(基名不在草稿里的)；变体并入基名。
  const baseOrder = order.filter((alias) => {
    const sep = alias.lastIndexOf("#");
    return !(sep > 0 && lines.has(alias.slice(0, sep)));
  });
  return baseOrder.map((alias) => {
    const variants = order.filter((a) => a.startsWith(`${alias}#`));
    const block = [alias, ...variants].map((a) => lines.get(a)!.join("\n")).join("\n\n");
    return {
      alias,
      upstream: upstream.get(alias) ?? "",
      block,
      nativeProtocols: variants.map((a) => a.slice(alias.length + 1)),
    };
  });
}

/** 勾选要加入本地模型库的模型 → 合并选中项进活配置并热重载(二次确认)。后端做冲突检测/原子写/重载失败回滚。
 *  合并成功后内联给出「为该供应商填上游 Key」——槽名 = `<provider_id>_api_key`(与合并配置落的 `dynamic::<slot>` 一致),
 *  闭合「接入 → 填 Key → 可调用」一条龙,不用再跳去「供应商 API KEY」页重输槽名。 */
function ApplyDraft({
  fragment,
  settings,
  providerId,
  probedApiKey,
}: {
  fragment: string;
  settings: Settings;
  providerId: string;
  probedApiKey: string;
}) {
  const models = parseDraftModels(fragment);
  const [selected, setSelected] = useState<string[]>(() => models.map((m) => m.alias));
  const [busy, setBusy] = useState(false);
  const [confirming, setConfirming] = useState(false);
  // 预览快照:res 与**当时所选子集的 fragment 原文**成对存——确认落地发快照原文而非重算,
  // 杜绝「预览在途时改勾选 → 落地未经预览的集合」(codex P2;审的就是落的)。
  const [preview, setPreview] = useState<{ res: ApplyDraftResponse; fragment: string } | null>(
    null,
  );
  const [result, setResult] = useState<ApplyDraftResponse | null>(null);
  const [error, setError] = useState<string | null>(null);

  // 新一次发现(fragment 变)→ 默认全选 + 清结果。
  useEffect(() => {
    setSelected(parseDraftModels(fragment).map((m) => m.alias));
    setResult(null);
    setError(null);
    setConfirming(false);
    setPreview(null);
  }, [fragment]);

  // 勾选变化 → 预览作废(预览是对「当时所选子集」算的,子集变了必须重新预览)。
  useEffect(() => {
    setPreview(null);
    setConfirming(false);
  }, [selected]);

  function toggle(alias: string) {
    setSelected((cur) => (cur.includes(alias) ? cur.filter((a) => a !== alias) : [...cur, alias]));
  }

  function selectedFragment(): string {
    return models
      .filter((m) => selected.includes(m.alias))
      .map((m) => m.block)
      .join("\n\n");
  }

  // 第一步:dry-run 预览——服务端在同一把配置锁下真实算「将变更集」,不写盘不重载(#341/#343 dry-run 线)。
  // fragment 在发起时快照,与响应成对入 preview——落地永远用这份快照,勾选后续怎么变都不影响已审内容。
  async function runPreview() {
    const fragment = selectedFragment();
    setBusy(true);
    setError(null);
    try {
      const res = await applyDraft(settings, fragment, { dryRun: true });
      setPreview({ res, fragment });
      setConfirming(true);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  }

  // 第二步:确认落地——发**预览快照的 fragment 原文**(非重算)+回带 config_version 做乐观并发:
  // 内容与基线双绑定,期间活配置被他人改 → 409 重新预览。
  async function run() {
    if (!preview) return;
    setBusy(true);
    setError(null);
    try {
      const res = await applyDraft(settings, preview.fragment, {
        expectedVersion: preview.res.config_version,
      });
      setResult(res);
      setConfirming(false);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      // 落地被拒(版本冲突/别名冲突等)→ 预览已不可信,退回第一步重新预览。
      setConfirming(false);
      setPreview(null);
    } finally {
      setBusy(false);
    }
  }

  if (result) {
    return (
      <div>
        <p className="note" style={{ marginTop: 8 }}>
          <Badge tone="ok">已生效</Badge>{" "}
          {result.added_models.length > 0 && <>新增 {result.added_models.join(", ")}；</>}
          {result.updated_models.length > 0 && (
            <>为既有模型并入 provider（共存）：{result.updated_models.join(", ")}；</>
          )}
          {result.skipped_providers.length > 0 && (
            <>已存在跳过：{result.skipped_providers.join(", ")}；</>
          )}
          内核 {result.kernel_status}。到「已接入」即可看到。
        </p>
        {(result.cross_upstream_merges?.length ?? 0) > 0 && (
          <p className="note note-warn">
            ⚠️ 以下并链的<strong>上游模型名与既有不一致</strong>——若并错了，请到「已接入」把该 provider
            从这个模型移除：
            <br />
            {result.cross_upstream_merges?.map((m) => (
              <code key={m} className="mono" style={{ display: "block" }}>
                {m}
              </code>
            ))}
          </p>
        )}
        <InlineSetKey providerId={providerId} settings={settings} probedApiKey={probedApiKey} />
      </div>
    );
  }

  if (models.length === 0) {
    return <p className="muted">草稿无可合并的模型。</p>;
  }

  return (
    <div style={{ marginTop: 4 }}>
      <div className="chips" style={{ marginBottom: 8 }}>
        {/* busy(预览/应用在途)时禁用勾选变更——配合 fragment 快照双保险,杜绝审与落内容漂移(codex P2)。 */}
        <button
          className="chip-btn"
          onClick={() => setSelected(models.map((m) => m.alias))}
          disabled={busy}
        >
          全选
        </button>
        <button className="chip-btn" onClick={() => setSelected([])} disabled={busy}>
          清空
        </button>
        <span className="muted" style={{ fontSize: 12, alignSelf: "center" }}>
          已选 {selected.length}/{models.length}
        </span>
      </div>

      <div className="table-wrap">
        <table className="table">
          <thead>
            <tr>
              <th style={{ width: 32 }}>
                <input
                  type="checkbox"
                  title="全选/取消"
                  checked={selected.length === models.length}
                  disabled={busy}
                  onChange={(e) => setSelected(e.target.checked ? models.map((m) => m.alias) : [])}
                />
              </th>
              <th>模型别名(调用名)</th>
              <th>上游模型</th>
              <th>原生协议</th>
            </tr>
          </thead>
          <tbody>
            {models.map((m) => (
              <tr
                key={m.alias}
                style={{ cursor: "pointer" }}
                onClick={() => !busy && toggle(m.alias)}
              >
                <td>
                  <input
                    type="checkbox"
                    checked={selected.includes(m.alias)}
                    disabled={busy}
                    onChange={() => toggle(m.alias)}
                    onClick={(e) => e.stopPropagation()}
                  />
                </td>
                <td className="mono">{m.alias}</td>
                <td className="mono">{m.upstream || <span className="muted">—</span>}</td>
                <td>
                  {m.nativeProtocols.length > 0 ? (
                    <span title="该模型支持原生 messages：用 messages 协议调用时直打原生端点，不经 chat 翻译">
                      <Badge tone="ok">+ messages 原生</Badge>
                    </span>
                  ) : (
                    <span className="muted" title="仅 chat；用 messages 协议调用时由网关翻译">
                      chat
                    </span>
                  )}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>

      <div style={{ marginTop: 10 }}>
        {!confirming || !preview ? (
          <button
            className="btn btn-primary btn-sm"
            onClick={runPreview}
            disabled={!settings.adminToken || selected.length === 0 || busy}
          >
            {busy ? <Spinner label="预览中…" /> : <>⬇ 加入本地模型库（{selected.length}）</>}
          </button>
        ) : (
          <div style={{ display: "flex", gap: 8, alignItems: "center", flexWrap: "wrap" }}>
            <span className="muted" style={{ fontSize: 12 }}>
              预览（未写盘）：
              {preview.res.added_models.length > 0 && (
                <>将新增 {preview.res.added_models.join(", ")}；</>
              )}
              {preview.res.updated_models.length > 0 && (
                <>为既有模型并入 provider（共存）：{preview.res.updated_models.join(", ")}；</>
              )}
              {preview.res.skipped_providers.length > 0 && (
                <>已存在跳过：{preview.res.skipped_providers.join(", ")}；</>
              )}
              {preview.res.added_models.length === 0 && preview.res.updated_models.length === 0 ? (
                <>所选模型均已在活配置中，无可加入。</>
              ) : (
                <>确认后合并进活配置并热重载（期间配置被他人改动会拒绝并要求重新预览）。</>
              )}
            </span>
            {(preview.res.cross_upstream_merges?.length ?? 0) > 0 && (
              // 并链的上游模型名与既有不一致：别名剥厂商前缀后「末段同名」即并链，同名不同物会让请求
              // failover 到另一个模型、且按既有模型计价。确认前必须让人看见，否则这道人工闸形同虚设。
              <p className="note note-warn" style={{ width: "100%", margin: "4px 0 0" }}>
                ⚠️ <strong>请先确认确系同一模型再落地</strong>：以下并链的上游模型名与既有不一致，
                并错会让请求 failover 到另一个模型、且按既有模型的价计费。
                <br />
                {preview.res.cross_upstream_merges?.map((m) => (
                  <code key={m} className="mono" style={{ display: "block" }}>
                    {m}
                  </code>
                ))}
              </p>
            )}
            {(preview.res.added_models.length > 0 || preview.res.updated_models.length > 0) && (
              <button className="btn btn-primary btn-sm" onClick={run} disabled={busy}>
                {busy ? <Spinner label="应用中…" /> : "确认加入"}
              </button>
            )}
            <button
              className="btn btn-ghost btn-sm"
              onClick={() => {
                setConfirming(false);
                setPreview(null);
              }}
              disabled={busy}
            >
              取消
            </button>
          </div>
        )}
      </div>

      {!settings.adminToken && (
        <p className="note" style={{ marginTop: 6 }}>
          需先在「设置」填 Admin Token 才能写配置。
        </p>
      )}
      {error && (
        <div style={{ marginTop: 8 }}>
          <ErrorBox>{error}</ErrorBox>
        </div>
      )}

      <details style={{ marginTop: 10 }}>
        <summary style={{ cursor: "pointer", color: "var(--text-dim)" }}>
          查看 / 复制原始 TOML 草稿（手动合并用）
        </summary>
        <pre className="code" style={{ marginTop: 8 }}>
          {fragment}
        </pre>
      </details>
    </div>
  );
}

/** 合并成功后给新接入供应商落上游 Key（槽 = `<provider_id>_api_key`，与落盘配置的 `dynamic::<slot>` 对齐）。
 *  若「探测输入」里填了 api_key（probedApiKey），合并后**自动落盘一次**（匹配「填了 key 就该存」的直觉）；
 *  否则给内联输入框手动填。保存仅落服务端 secret 后端、不回显；不填则该供应商模型调用会因缺凭证 502。 */
function InlineSetKey({
  providerId,
  settings,
  probedApiKey,
}: {
  providerId: string;
  settings: Settings;
  probedApiKey: string;
}) {
  const slot = providerSlot(providerId);
  const [secret, setSecret] = useState(probedApiKey);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [done, setDone] = useState(false);
  // 本次成功是否来自「探测时填的 key 自动落盘」（决定成功文案）。
  const [autoSaved, setAutoSaved] = useState(probedApiKey.length > 0);
  const autoTried = useRef(false);

  async function persist(value: string) {
    if (!value) return;
    setBusy(true);
    setError(null);
    try {
      await setCredential(settings, slot, value);
      setSecret(""); // 落盘后即清，不留 DOM
      setDone(true);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      setAutoSaved(false); // 自动失败 → 回落手动重试
    } finally {
      setBusy(false);
    }
  }

  // 探测时填了 key → 合并成功后自动落盘一次（autoTried 守卫确保仅一次；persist 闭包捕获本次稳定的 settings/slot）。
  useEffect(() => {
    if (probedApiKey && !autoTried.current) {
      autoTried.current = true;
      void persist(probedApiKey);
    }
  }, [probedApiKey]);

  if (done) {
    return (
      <p className="note" style={{ marginTop: 10 }}>
        <Badge tone="ok">已存上游 Key</Badge>{" "}
        {autoSaved ? "已把探测时填写的 Key 自动" : ""}保存到槽 <code>{slot}</code>，即时生效，现在就能在
        「Playground」或测试页用这家的模型了。
      </p>
    );
  }

  return (
    <div style={{ marginTop: 12, paddingTop: 10, borderTop: "1px solid var(--line)" }}>
      <Field
        label={`为该供应商填上游 Key（槽 ${slot}）`}
        hint="厂商真实密钥（如 sk-…）；保存仅落服务端 secret 后端、不回显。不填则该供应商模型调用会因缺凭证 502。"
      >
        <div style={{ display: "flex", gap: 8 }}>
          <input
            className="input mono"
            type="password"
            placeholder="sk-…（上游 provider 真 Key）"
            value={secret}
            onChange={(e) => setSecret(e.target.value)}
            autoComplete="off"
            disabled={busy}
            style={{ flex: 1 }}
          />
          <button
            className="btn btn-primary"
            type="button"
            onClick={() => persist(secret)}
            disabled={busy || !secret}
          >
            {busy ? <Spinner label="保存中…" /> : "存 Key"}
          </button>
        </div>
      </Field>
      {error && <ErrorBox>{error}</ErrorBox>}
    </div>
  );
}

function Stat({ n, label, tone }: { n: number; label: string; tone?: "accent" }) {
  return (
    <div className={`summary-stat ${tone === "accent" ? "is-accent" : ""}`}>
      <span className="summary-n">{n}</span>
      <span className="summary-l">{label}</span>
    </div>
  );
}

/** alive=true 但状态码是 5xx：上游瞬时网关错误（≠404）被「非 404 即存活」规则误判为端点存活。 */
function isFalsePositive(e: ProviderEndpointEntry): boolean {
  return e.alive === true && e.status != null && e.status >= 500;
}

function aliveCell(e: ProviderEndpointEntry) {
  if (isFalsePositive(e))
    return (
      <span
        title={`上游返回 ${e.status}（5xx 瞬时网关错误，非 404）。按「非 404 即存活」规则被判为活，但 5xx 是服务器抽风、并非端点存在的证据 —— 可能是误判。建议重试发现，以多次结果取交集为准。`}
      >
        <Badge tone="warn">活? · {e.status}</Badge>
      </span>
    );
  if (e.alive === true) return <Badge tone="ok">活</Badge>;
  if (e.alive === false) return <Badge tone="muted">404</Badge>;
  return <Badge tone="warn">不确定</Badge>;
}

function EndpointsTable({ endpoints }: { endpoints: ProviderEndpointEntry[] }) {
  return (
    <Card title="协议端点" subtitle="并发探活：404=端点缺失；2xx/401/403/405=路由存在=活；5xx 瞬时错误也会被判活（可能误判，见下）；网络错=不确定（fail-open）">
      <div className="table-wrap">
        <table className="table">
          <thead>
            <tr>
              <th>协议</th>
              <th>存活</th>
              <th>状态码</th>
              <th>API base</th>
              <th>鉴权</th>
              <th>证据</th>
            </tr>
          </thead>
          <tbody>
            {endpoints.map((e, i) => (
              <tr key={i} className={e.alive === true ? "row-live" : ""}>
                <td>{PROTOCOL_LABEL[e.protocol]}</td>
                <td>{aliveCell(e)}</td>
                <td className="mono">{e.status ?? "—"}</td>
                <td className="mono nowrap">{e.base_url}</td>
                <td className="mono">{e.auth_scheme}</td>
                <td className="mono evidence">{e.evidence}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      {endpoints.some(isFalsePositive) && (
        <p className="note note-warn">
          ⚠ 标「活?」的端点：上游返回 5xx 瞬时错误（≠404），按「非 404 即存活」规则被判为活，
          很可能是网关抽风导致的误判（端点未必真实存在）。建议重试发现、以多次结果交集为准。
        </p>
      )}
    </Card>
  );
}

function ModelsTable({
  models,
  native,
}: {
  models: ResolvedModel[];
  native?: Record<string, WireProtocol[]>;
}) {
  return (
    <Card
      title="发现模型"
      subtitle="逐模型经合并核出协议/能力（种子 + 名字启发式为主信号）；「+ messages 原生」= 主动探测确认可走原生 messages"
    >
      <div className="table-wrap">
        <table className="table">
          <thead>
            <tr>
              <th>模型</th>
              <th>协议</th>
              <th>能力</th>
              <th>上下文</th>
              <th>价格 /1M</th>
              <th>来源</th>
              <th>置信</th>
            </tr>
          </thead>
          <tbody>
            {models.map((m) => {
              const cap = m.capability;
              const price = formatPricing(cap.pricing);
              return (
                <tr key={m.model_id}>
                  <td className="mono">{m.model_id}</td>
                  <td>
                    <div className="chips">
                      {m.protocols.map((p) => (
                        <span key={p} className="chip">
                          {PROTOCOL_LABEL[p]}
                        </span>
                      ))}
                      {native?.[m.model_id]?.includes("anthropic_messages") && (
                        <span
                          className="chip chip-cap"
                          title="主动探测确认：用 messages 协议调用时直打原生端点，不经 chat 翻译"
                        >
                          + messages 原生
                        </span>
                      )}
                    </div>
                  </td>
                  <td>
                    <div className="chips">
                      {cap.tools && <span className="chip chip-cap">tools</span>}
                      {cap.vision && <span className="chip chip-cap">vision</span>}
                      {cap.reasoning !== "none" && (
                        <span className="chip chip-cap">{REASONING_LABEL[cap.reasoning]}</span>
                      )}
                      {!cap.tools && !cap.vision && cap.reasoning === "none" && (
                        <span className="muted">—</span>
                      )}
                    </div>
                  </td>
                  <td className="mono">
                    {fmtCtx(cap.context_window)}
                  </td>
                  <td className="mono">{price ?? <span className="muted">无</span>}</td>
                  <td>
                    <Badge tone="info">{PROVENANCE_LABEL[m.source]}</Badge>
                  </td>
                  <td>
                    <Badge tone={confidenceTone(m.confidence)}>{CONFIDENCE_LABEL[m.confidence]}</Badge>
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      </div>
    </Card>
  );
}

function GapsSection({ resp }: { resp: AddProviderResponse }) {
  const { reasoning_gaps, price_gaps, native_price_gaps } = resp;
  const total = reasoning_gaps.length + price_gaps.length + native_price_gaps.length;
  if (total === 0) {
    return (
      <Card title="覆盖缺口">
        <p className="muted">无缺口：reasoning 策略、价格、RMB 原生价均已覆盖发现的模型。</p>
      </Card>
    );
  }
  return (
    <Card title={`覆盖缺口 · ${total}`} subtitle="发现向导的回喂提示：合并配置前建议先补齐">
      {reasoning_gaps.length > 0 && (
        <GapList
          tone="warn"
          title={`reasoning 策略缺口 · ${reasoning_gaps.length}`}
          desc="判为明文/带签名 reasoning 但 P1.4 策略表落默认 StripAll，多轮回传有 #27946 隐患"
          items={reasoning_gaps.map((g) => ({
            key: g.model_id,
            head: g.model_id,
            tag: REASONING_LABEL[g.discovered_reasoning],
            body: g.hint,
          }))}
        />
      )}
      {price_gaps.length > 0 && (
        <GapList
          tone="muted"
          title={`价格缺口 · ${price_gaps.length}`}
          desc="种子 + LiteLLM 均无价位，建议在模型页补官方价格"
          items={price_gaps.map((g) => ({
            key: `${g.provider_id}/${g.model_id}`,
            head: `${g.provider_id} / ${g.model_id}`,
            body: g.hint,
          }))}
        />
      )}
      {native_price_gaps.length > 0 && (
        <GapList
          tone="info"
          title={`应补 RMB 原生价 · ${native_price_gaps.length}`}
          desc="同厂已登记原生价但本模型缺 RMB，建议补国产官网原生价"
          items={native_price_gaps.map((g) => ({
            key: `${g.provider_id}/${g.model_id}`,
            head: `${g.provider_id} / ${g.model_id}`,
            body: g.hint,
          }))}
        />
      )}
    </Card>
  );
}

function GapList({
  tone,
  title,
  desc,
  items,
}: {
  tone: "warn" | "muted" | "info";
  title: string;
  desc: string;
  items: { key: string; head: string; tag?: string; body: string }[];
}) {
  return (
    <div className="gap-group">
      <div className="gap-group-head">
        <Badge tone={tone}>{title}</Badge>
        <span className="muted">{desc}</span>
      </div>
      <ul className="gap-list">
        {items.map((it) => (
          <li key={it.key} className="gap-item">
            <div className="gap-item-head">
              <span className="mono">{it.head}</span>
              {it.tag && <span className="chip chip-cap">{it.tag}</span>}
            </div>
            <p className="gap-item-body">{it.body}</p>
          </li>
        ))}
      </ul>
    </div>
  );
}
