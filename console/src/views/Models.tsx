import { type CSSProperties, useCallback, useEffect, useState } from "react";
import type { Identity, Role } from "../App";
import {
  deleteModel,
  deleteModelsBatch,
  getClaudeDesktopModels,
  getCodexConfig,
  getGenMediaStatus,
  getLiveModels,
  getModelLibraryOverlay,
  getModelLibraryOverlayHistory,
  getModels,
  putClaudeCodeConfig,
  putCodexConfig,
  putModelLibraryOverlay,
  rollbackModelLibraryOverlay,
  scanLiveModelCapabilities,
  listCredentials,
  removeProvider,
  setRouting,
  updateClaudeDesktopModels,
} from "../api/client";
import type { ClaudeDesktop3pMapping } from "../api/client";
import { getExternalUrl, type Settings } from "../api/settings";
import { buildClaudeScript, buildCodexScript } from "../lib/launchScripts";
import { packSetupZip } from "../lib/setupZip";
import type {
  Capability,
  CapabilityScanResponse,
  Currency,
  GenMediaCapabilityStatus,
  GenMediaStatusResponse,
  LiveModelEntry,
  LiveModelProvider,
  LiveModelsResponse,
  LiveModelVariant,
  ModelCatalogEntry,
  ModelsResponse,
  OverlayDiff,
  OverlayExportResponse,
  OverlayHistoryEntry,
  Pricing,
  ProviderCategory,
  ProviderKind,
  UploadOverlayResponse,
} from "../api/types";
import { Badge, Card, Empty, ErrorBox, Field, Spinner } from "../components/ui";
import { fmtCtx, formatPricing, REASONING_LABEL } from "../lib/format";
import { CredentialsView } from "./Credentials";
import { DiscoveryWizard } from "./DiscoveryWizard";
import { GenMediaView } from "./GenMedia";

/** 触发浏览器下载一个 Blob（生成的分发安装包用）。 */
function downloadBlobFile(filename: string, blob: Blob) {
  const url = URL.createObjectURL(blob);
  const a = document.createElement("a");
  a.href = url;
  a.download = filename;
  document.body.appendChild(a);
  a.click();
  document.body.removeChild(a);
  URL.revokeObjectURL(url);
}

type KindFilter = "all" | ProviderKind;

const KIND_LABEL: Record<ProviderKind, string> = {
  native: "原生",
  shim: "兼容 shim",
};

/** 模型目录大组顺序（聚合平台末位 + 默认收起）。 */
const CATEGORY_ORDER: ProviderCategory[] = ["cn_native", "overseas_native", "aggregator"];

const CATEGORY_LABEL: Record<ProviderCategory, string> = {
  cn_native: "国产一方厂商",
  overseas_native: "海外一方厂商",
  aggregator: "第三方聚合平台",
};

/** 默认收起的大组（聚合平台条目多，默认折叠）。 */
const DEFAULT_COLLAPSED_CATEGORIES: ProviderCategory[] = ["aggregator"];

/** 第三方聚合平台只保留几个常见的（其余先不放）；聚合平台模型清单太大不一一列出，改给官网链接。
 *  provider_key → 展示名 + 官网（点击查看其模型清单）。键名对齐后端 provider 矩阵（aggregator 类）。 */
const AGGREGATOR_LINKS: Record<string, { label: string; url: string }> = {
  openrouter: { label: "OpenRouter", url: "https://openrouter.ai/models" },
  siliconflow: { label: "SiliconFlow（硅基流动）", url: "https://siliconflow.cn/models" },
  nvidia: { label: "NVIDIA NIM", url: "https://build.nvidia.com/models" },
  together: { label: "Together AI", url: "https://www.together.ai/models" },
  fireworks: { label: "Fireworks AI", url: "https://fireworks.ai/models" },
  groq: { label: "Groq", url: "https://console.groq.com/docs/models" },
  modelscope: { label: "ModelScope（魔搭）", url: "https://modelscope.cn/models" },
  // 2026-09-16 补录：Command Code 聚合端点（api.commandcode.ai）。仅目录展示——其 host 在中继闸
  // `THIRD_PARTY_RELAY_HOSTS` 内，默认渲染（config/providers.toml）不含它，dev 活配置手动引用。
  command: { label: "Command Code", url: "https://commandcode.ai/models" },
};
/** 聚合平台白名单（仅展示这些；不在内的聚合 provider 在「全模型库」隐藏，按用户「其他先不放」）。 */
const AGGREGATOR_ALLOWLIST = new Set(Object.keys(AGGREGATOR_LINKS));

/** 能力 chips:tools / vision / reasoning(非「非推理」时)。 */
function CapabilityChips({ cap }: { cap: Capability }) {
  const c = cap;
  return (
    <span style={{ display: "inline-flex", gap: 4, flexWrap: "wrap" }}>
      {c.tools && <Badge tone="info">tools</Badge>}
      {c.vision && <Badge tone="info">vision</Badge>}
      {c.reasoning !== "none" && <Badge tone="accent">{REASONING_LABEL[c.reasoning]}</Badge>}
      {!c.tools && !c.vision && c.reasoning === "none" && <span className="muted">基础</span>}
    </span>
  );
}

type SortDir = "asc" | "desc";
type SortKey = "alias" | "provider_key" | "kind" | "upstream_model" | "context" | "price" | "note";
type SortState = { key: SortKey; dir: SortDir } | null;

/** 通用比较:数值按大小、字符串按 localeCompare;null 恒置末尾(不随升降序翻面)。 */
function compareSortable(
  a: string | number | null,
  b: string | number | null,
  dir: SortDir,
): number {
  if (a == null && b == null) return 0;
  if (a == null) return 1;
  if (b == null) return -1;
  const cmp =
    typeof a === "number" && typeof b === "number" ? a - b : String(a).localeCompare(String(b));
  return cmp * (dir === "asc" ? 1 : -1);
}

/** 点同列循环 升→降→还原;点新列从升序起。 */
function nextSort<K extends string>(
  s: { key: K; dir: SortDir } | null,
  key: K,
): { key: K; dir: SortDir } | null {
  if (!s || s.key !== key) return { key, dir: "asc" };
  return s.dir === "asc" ? { key, dir: "desc" } : null;
}

/** 取某列排序原值;缺失值统一返回 null(排序时恒置末尾,不随升降序翻面)。 */
function sortValue(m: ModelCatalogEntry, key: SortKey): string | number | null {
  switch (key) {
    case "alias":
      return m.alias;
    case "provider_key":
      return m.provider_key;
    case "kind":
      return m.kind;
    case "upstream_model":
      return m.upstream_model;
    case "context":
      return m.capability.context_window ?? null;
    case "price":
      return m.capability.pricing?.input ?? null; // 按输入刊例价排;混币种时仅比数值
    case "note":
      return m.note || null;
  }
}

/** 可点排序表头(泛型 col 键,两视图复用):每次点击循环 升序 → 降序 → 还原原序。 */
function SortTh<K extends string>({
  label,
  col,
  sort,
  onSort,
  numeric,
}: {
  label: string;
  col: K;
  sort: { key: K; dir: SortDir } | null;
  onSort: (key: K) => void;
  numeric?: boolean;
}) {
  const active = sort?.key === col;
  const arrow = active ? (sort.dir === "asc" ? " ▲" : " ▼") : "";
  const activate = () => onSort(col);
  return (
    <th
      className={numeric ? "num" : undefined}
      style={{ cursor: "pointer", userSelect: "none", whiteSpace: "nowrap" }}
      role="button"
      tabIndex={0}
      onClick={activate}
      onKeyDown={(e) => {
        if (e.key === "Enter" || e.key === " ") {
          e.preventDefault();
          activate();
        }
      }}
      title="点击排序(升→降→还原)"
      aria-sort={active ? (sort.dir === "asc" ? "ascending" : "descending") : "none"}
    >
      {label}
      <span style={{ opacity: active ? 1 : 0.25 }}>{arrow || " ↕"}</span>
    </th>
  );
}

// ───────────────────────── overlay 改价(G3：运行期热加载,免重建网关)─────────────────────────

/** 单模型改价表单态(字符串字段,提交时再转 TOML 字面量)。 */
interface PriceForm {
  provider: string;
  model: string;
  currency: Currency;
  as_of: string;
  source_url: string;
  input: string;
  output: string;
  cache_read: string;
  cache_write: string;
}

const EMPTY_PRICE_FORM: PriceForm = {
  provider: "",
  model: "",
  currency: "cny",
  as_of: "",
  source_url: "",
  input: "",
  output: "",
  cache_read: "",
  cache_write: "",
};

/** 目录行点「改价」带过来的 prefill 载荷:(provider, model) 键 + 现价(若有)。 */
interface PricePrefill {
  provider: string;
  model: string;
  pricing: Pricing | null;
}

/** 数字字段 → TOML 浮点字面量。后端价字段是 f64,TOML 裸整数会被拒 → 整数补 `.0`(亦对齐内置价表风格)。
 *  空 → null(省略该字段);非数字 → null(调用方据此拒绝)。 */
function tomlFloat(v: string): string | null {
  const t = v.trim();
  if (t === "") return null;
  const n = Number(t);
  if (!Number.isFinite(n)) return null;
  return Number.isInteger(n) ? `${n}.0` : String(n);
}

/** 从表单生成一个 `[[price]]` TOML 块。追加进草稿即 upsert(同 (provider,model) 键 last-wins)。
 *  数字字段空则省略;字符串走 JSON.stringify(TOML basic string 兼容其转义)。 */
function buildPriceBlock(f: PriceForm): string {
  const lines = ["[[price]]"];
  // provider/model 是 (provider,model) 键的两半,首尾空格会令键与计费/resolver 查价键不匹配 → 改价静默
  // 不生效,故 trim(与 as_of/source_url 一致)。
  lines.push(`provider = ${JSON.stringify(f.provider.trim())}`);
  lines.push(`model = ${JSON.stringify(f.model.trim())}`);
  lines.push(`currency = ${JSON.stringify(f.currency)}`);
  lines.push(`as_of = ${JSON.stringify(f.as_of.trim())}`);
  lines.push(`source_url = ${JSON.stringify(f.source_url.trim())}`);
  const numeric: [keyof PriceForm, string][] = [
    ["input", "input"],
    ["output", "output"],
    ["cache_read", "cache_read"],
    ["cache_write", "cache_write"],
  ];
  for (const [key, label] of numeric) {
    const lit = tomlFloat(f[key]);
    if (lit !== null) lines.push(`${label} = ${lit}`);
  }
  return lines.join("\n");
}

/** dry-run 变更预览:价/override 各 新增/改/删 三栏。删除栏醒目标红(防替换式上传静默删条目)。 */
function DiffView({ diff }: { diff: OverlayDiff }) {
  const empty =
    diff.prices_added.length === 0 &&
    diff.prices_changed.length === 0 &&
    diff.prices_removed.length === 0 &&
    diff.overrides_added.length === 0 &&
    diff.overrides_changed.length === 0 &&
    diff.overrides_removed.length === 0;
  if (empty) {
    return <p className="muted">与当前在盘 overlay 逐条等价,上传不会改变任何条目。</p>;
  }
  const list = (items: string[]) => (
    <ul style={{ margin: "4px 0 0", paddingLeft: 18 }}>
      {items.map((s) => (
        <li key={s} className="mono" style={{ fontSize: 12 }}>
          {s}
        </li>
      ))}
    </ul>
  );
  return (
    <div style={{ display: "grid", gap: 10 }}>
      {diff.prices_added.length > 0 && (
        <div>
          <Badge tone="ok">价 · 新增 {diff.prices_added.length}</Badge>
          {list(diff.prices_added)}
        </div>
      )}
      {diff.prices_changed.length > 0 && (
        <div>
          <Badge tone="info">价 · 改动 {diff.prices_changed.length}</Badge>
          <ul style={{ margin: "4px 0 0", paddingLeft: 18 }}>
            {diff.prices_changed.map((c) => (
              <li key={c.label} style={{ fontSize: 12 }}>
                <span className="mono">{c.label}</span>：{" "}
                <span className="muted">{formatPricing(c.old) ?? "无价"}</span> →{" "}
                <strong className="mono">{formatPricing(c.new) ?? "无价"}</strong>
              </li>
            ))}
          </ul>
        </div>
      )}
      {diff.prices_removed.length > 0 && (
        <div>
          <Badge tone="err">价 · 删除 {diff.prices_removed.length}（请确认非误删）</Badge>
          {list(diff.prices_removed)}
        </div>
      )}
      {diff.overrides_added.length > 0 && (
        <div>
          <Badge tone="ok">override · 新增 {diff.overrides_added.length}</Badge>
          {list(diff.overrides_added)}
        </div>
      )}
      {diff.overrides_changed.length > 0 && (
        <div>
          <Badge tone="info">override · 改动 {diff.overrides_changed.length}</Badge>
          {list(diff.overrides_changed)}
        </div>
      )}
      {diff.overrides_removed.length > 0 && (
        <div>
          <Badge tone="err">override · 删除 {diff.overrides_removed.length}（请确认非误删）</Badge>
          {list(diff.overrides_removed)}
        </div>
      )}
    </div>
  );
}

/** epoch 毫秒 → 本地时间字符串(历史列表展示)；非法值回退原 ISO。 */
function fmtTs(ms: number, isoFallback: string): string {
  const d = new Date(ms);
  return Number.isNaN(d.getTime()) ? isoFallback : d.toLocaleString();
}

/** overlay 版本历史 + 一键回滚(G4)：列历史快照,每行可 dry-run 预览差异或回滚。回滚走后端同款
 *  校验→diff→写→热换,回滚前自动快照当前版本(可再回滚)。成功后通知父组件刷新导出(避免后续上传用陈旧
 *  expected_version 撞 409)。 */
function OverlayHistory({
  settings,
  currentVersion,
  reloadKey,
  onRolledBack,
}: {
  settings: Settings;
  currentVersion: string | null;
  reloadKey: number;
  onRolledBack: () => void;
}) {
  const [history, setHistory] = useState<OverlayHistoryEntry[] | null>(null);
  const [loading, setLoading] = useState(false);
  const [err, setErr] = useState<string | null>(null);
  const [msg, setMsg] = useState<string | null>(null);
  const [busyVersion, setBusyVersion] = useState<string | null>(null); // 哪条在预览/回滚中
  const [preview, setPreview] = useState<{ version: string; diff: OverlayDiff } | null>(null);

  const load = useCallback(
    (signal?: AbortSignal) => {
      setLoading(true);
      setErr(null);
      getModelLibraryOverlayHistory(settings, signal)
        .then((res) => setHistory(res.history))
        .catch((e: unknown) => {
          if (signal?.aborted) return;
          setErr(e instanceof Error ? e.message : String(e));
        })
        .finally(() => {
          if (!signal?.aborted) setLoading(false);
        });
    },
    [settings],
  );

  // reloadKey 变化（父组件上传/回滚后 bump）→ 重新拉历史。
  useEffect(() => {
    const ctrl = new AbortController();
    load(ctrl.signal);
    return () => ctrl.abort();
  }, [load, reloadKey]);

  const runPreview = (version: string) => {
    setBusyVersion(version);
    setErr(null);
    setMsg(null);
    rollbackModelLibraryOverlay(settings, { version, dry_run: true })
      .then((res) => setPreview({ version, diff: res.diff }))
      .catch((e: unknown) => setErr(e instanceof Error ? e.message : String(e)))
      .finally(() => setBusyVersion(null));
  };

  const doRollback = (entry: OverlayHistoryEntry) => {
    if (
      !window.confirm(
        `回滚到版本 ${entry.version}（${entry.saved_at}）——替换式落盘并热换，计费 / 预算闸 / 展示即时生效。` +
          "\n当前版本会先存入历史，可再回滚。确定?",
      )
    ) {
      return;
    }
    setBusyVersion(entry.version);
    setErr(null);
    setMsg(null);
    rollbackModelLibraryOverlay(settings, { version: entry.version })
      .then((res) => {
        setMsg(
          `已回滚到 ${res.version}：价 ${res.price_count} 条 · override ${res.override_count} 条`,
        );
        setPreview(null);
        load(); // 刷新历史（被替换的当前版本现进历史）
        onRolledBack(); // 通知父刷新导出（version/草稿对齐回滚后状态）
      })
      .catch((e: unknown) => setErr(e instanceof Error ? e.message : String(e)))
      .finally(() => setBusyVersion(null));
  };

  return (
    <Card
      title="版本历史 / 一键回滚（G4）"
      subtitle="每次上传前自动快照被替换的版本（保留最近 20 版）；可预览差异后回滚"
      actions={
        <button className="btn btn-ghost btn-sm" onClick={() => load()} disabled={loading}>
          {loading ? <Spinner label="加载…" /> : "↻ 刷新"}
        </button>
      }
    >
      {err && <ErrorBox>{err}</ErrorBox>}
      {msg && (
        <div
          style={{
            marginBottom: 8,
            padding: "8px 12px",
            background: "var(--ok-soft)",
            border: "1px solid var(--ok-line)",
            color: "var(--ok)",
            borderRadius: 6,
            fontSize: 13,
          }}
        >
          ✓ {msg}
        </div>
      )}
      {history && history.length === 0 && (
        <Empty>暂无历史版本——首次上传后、第二次上传起会自动留存被替换的版本。</Empty>
      )}
      {history && history.length > 0 && (
        <table className="table">
          <thead>
            <tr>
              <th>版本</th>
              <th>保存时间</th>
              <th>条目</th>
              <th style={{ textAlign: "right" }}>操作</th>
            </tr>
          </thead>
          <tbody>
            {history.map((h) => {
              const isCurrent = h.version === currentVersion;
              const rowBusy = busyVersion === h.version;
              return (
                <tr key={`${h.saved_at_ms}-${h.version}`}>
                  <td className="mono">
                    {h.version}
                    {isCurrent && (
                      <span style={{ marginLeft: 6 }}>
                        <Badge tone="ok">当前</Badge>
                      </span>
                    )}
                  </td>
                  <td className="muted">{fmtTs(h.saved_at_ms, h.saved_at)}</td>
                  <td>
                    价 {h.price_count} · override {h.override_count}
                  </td>
                  <td style={{ textAlign: "right", whiteSpace: "nowrap" }}>
                    <button
                      className="btn btn-ghost btn-sm"
                      onClick={() => runPreview(h.version)}
                      disabled={rowBusy || isCurrent}
                      title={isCurrent ? "已是当前版本" : "预览回滚到此版本的差异（dry-run）"}
                    >
                      👁 预览
                    </button>{" "}
                    <button
                      className="btn btn-sm"
                      onClick={() => doRollback(h)}
                      disabled={rowBusy || isCurrent || !settings.adminToken}
                      title={isCurrent ? "已是当前版本，无需回滚" : "回滚到此版本（superadmin）"}
                    >
                      {rowBusy ? <Spinner label="…" /> : "↩ 回滚"}
                    </button>
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      )}
      {preview && (
        <Card
          title={`回滚预览（dry-run）→ ${preview.version}`}
          subtitle="回滚到此版本相对当前的条目级变更；删除栏请逐条确认非误删"
        >
          <DiffView diff={preview.diff} />
        </Card>
      )}
    </Card>
  );
}

/** overlay 改价管理(superadmin)：单模型表单(实时成本预览)→ 生成 [[price]] 追加进可见 TOML 草稿 →
 *  dry-run 六栏 diff 预览 → 乐观并发上传(expected_version)。改价/补价免重建网关即对计费/预算/展示生效。 */
function OverlayManager({
  settings,
  prefill,
  onPrefillConsumed,
}: {
  settings: Settings;
  prefill: PricePrefill | null;
  onPrefillConsumed: () => void;
}) {
  const [exp, setExp] = useState<OverlayExportResponse | null>(null);
  const [draft, setDraft] = useState("");
  const [form, setForm] = useState<PriceForm>(EMPTY_PRICE_FORM);
  const [busy, setBusy] = useState(false); // 载入 / 上传 in-flight
  const [previewing, setPreviewing] = useState(false); // dry-run in-flight
  const [scanBusy, setScanBusy] = useState(false); // 缺价建议扫描 in-flight
  const [loadErr, setLoadErr] = useState<string | null>(null);
  const [formErr, setFormErr] = useState<string | null>(null);
  const [actionErr, setActionErr] = useState<string | null>(null);
  const [actionMsg, setActionMsg] = useState<string | null>(null);
  const [preview, setPreview] = useState<UploadOverlayResponse | null>(null);
  const [historyReloadKey, setHistoryReloadKey] = useState(0); // 上传/回滚后 bump → 历史卡刷新

  const load = useCallback(
    (signal?: AbortSignal) => {
      setBusy(true);
      setLoadErr(null);
      getModelLibraryOverlay(settings, signal)
        .then((res) => {
          setExp(res);
          setDraft(res.content);
          setPreview(null);
          setActionMsg(null);
          setActionErr(null);
        })
        .catch((e: unknown) => {
          if (signal?.aborted) return;
          setLoadErr(e instanceof Error ? e.message : String(e));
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

  // 目录行点「改价」→ 用该行 (provider, model) + 现价填表单,随后清除 prefill(避免重复触发)。
  useEffect(() => {
    if (!prefill) return;
    const p = prefill.pricing;
    setForm({
      provider: prefill.provider,
      model: prefill.model,
      currency: p?.currency ?? "cny",
      as_of: p?.as_of ?? "",
      source_url: p?.source_url ?? "",
      input: p?.input != null ? String(p.input) : "",
      output: p?.output != null ? String(p.output) : "",
      cache_read: p?.cache_read != null ? String(p.cache_read) : "",
      cache_write: p?.cache_write != null ? String(p.cache_write) : "",
    });
    setFormErr(null);
    onPrefillConsumed();
  }, [prefill, onPrefillConsumed]);

  const updField = (k: Exclude<keyof PriceForm, "currency">, v: string) =>
    setForm((f) => ({ ...f, [k]: v }));

  const dirty = exp != null && draft !== exp.content;

  // 表单 → 追加一个 [[price]] 块进草稿(同键 last-wins,故重复改同模型功能无碍,草稿可见可手删旧块)。
  const addToDraft = () => {
    if (!form.model.trim()) {
      setFormErr("模型名(model)必填。");
      return;
    }
    if (!form.as_of.trim()) {
      setFormErr("录价日期(as_of)必填——计费基准须可追溯。");
      return;
    }
    if (!form.source_url.trim()) {
      setFormErr("来源链接(source_url)必填——计费基准须可追溯。");
      return;
    }
    if (tomlFloat(form.input) === null && tomlFloat(form.output) === null) {
      setFormErr("至少填一个价格(输入或输出 /1M),且须为数字。");
      return;
    }
    setFormErr(null);
    const block = buildPriceBlock(form);
    setDraft((d) => (d.trimEnd() ? `${d.trimEnd()}\n\n${block}\n` : `${block}\n`));
    setPreview(null); // 草稿已变,旧预览作废
    setActionMsg(null);
    setActionErr(null);
  };

  const runPreview = () => {
    setPreviewing(true);
    setActionErr(null);
    setActionMsg(null);
    putModelLibraryOverlay(settings, { content: draft, dry_run: true })
      .then((res) => setPreview(res))
      .catch((e: unknown) => setActionErr(e instanceof Error ? e.message : String(e)))
      .finally(() => setPreviewing(false));
  };

  const apply = () => {
    if (!exp) return;
    if (
      !window.confirm(
        "上传将替换式落盘并热换——计费 / 预算闸 / 展示三处即时生效(免重建)。确定上传?",
      )
    ) {
      return;
    }
    setBusy(true);
    setActionErr(null);
    setActionMsg(null);
    putModelLibraryOverlay(settings, { content: draft, expected_version: exp.version })
      .then((res) => {
        setActionMsg(
          `已上传生效：价 ${res.price_count} 条 · override ${res.override_count} 条 · 新版本 ${res.version}`,
        );
        setPreview(res);
        // 更新本地版本/基线,使紧接的二次上传用新 version 做乐观并发(无需手动重新导出)。
        setExp((prev) =>
          prev
            ? {
                ...prev,
                version: res.version,
                content: draft,
                price_count: res.price_count,
                override_count: res.override_count,
              }
            : prev,
        );
        // 上传成功 → 被替换的旧版本已进历史,刷新历史卡。
        setHistoryReloadKey((k) => k + 1);
      })
      .catch((e: unknown) => setActionErr(e instanceof Error ? e.message : String(e)))
      .finally(() => setBusy(false));
  };

  const reExport = () => {
    if (dirty && !window.confirm("草稿有未上传的改动,重新导出会丢弃它们。确定?")) return;
    load();
  };

  // 扫可用模型的缺价模型 → 把 OpenRouter 建议价片段一次性追加进草稿(同 addToDraft 的 upsert 语义)。
  // 建议价非原厂官网刊例价:带入只是省去手敲,仍须逐条核对 + dry-run 预览 + 上传闸才生效。
  const pullPriceSuggestions = () => {
    setScanBusy(true);
    setActionErr(null);
    setActionMsg(null);
    scanLiveModelCapabilities(settings)
      .then((res) => {
        if (!res.configured || !res.price_overlay_fragment) {
          setActionMsg(
            `扫描 ${res.scanned} 个可用模型:无缺价模型或 OpenRouter 无可用建议(缺价共 ${res.price_gap_count} 条)`,
          );
          return;
        }
        const frag = res.price_overlay_fragment;
        // **前插**而非追加:overlay 同 (provider,model) 键 last-wins,建议块排最前 → 草稿里既有的
        // 人工修正块/手填块永远在其后胜出。若追加,重复点「带入」会把人工核对过的数值静默打回
        // OpenRouter 原始值,且 dry-run「新增」栏不显示数值、看不出被顶(复审 P1-1)。
        setDraft((d) => (d.trim() ? `${frag}\n\n${d.trimStart()}` : `${frag}\n`));
        setPreview(null); // 草稿已变,旧预览作废
        setActionMsg(
          `已带入 ${res.price_fillable} 条缺价建议(USD/1M,OpenRouter)——请逐条人工核对官网刊例价,dry-run 预览后再上传`,
        );
      })
      .catch((e: unknown) => setActionErr(e instanceof Error ? e.message : String(e)))
      .finally(() => setScanBusy(false));
  };

  const inNum = tomlFloat(form.input);
  const outNum = tomlFloat(form.output);
  const sym = form.currency === "cny" ? "¥" : "$";

  return (
    <Card
      title="overlay 改价 / 补价（运行期热加载）"
      subtitle="改价、补价、接新中转站模型——上传后免重建网关即对计费 / 预算闸 / 展示同步生效"
      actions={<Badge tone="warn">superadmin 写入</Badge>}
    >
      <div id="overlay-manager" style={{ scrollMarginTop: 12 }} />

      {!settings.adminToken && (
        <ErrorBox>
          未配置 <strong>Admin Token</strong>。overlay 上传经 superadmin bearer 门,请到「设置」填入网关
          <code>FFLOCORE_ADMIN_TOKEN</code>。
        </ErrorBox>
      )}
      {loadErr && <ErrorBox>{loadErr}</ErrorBox>}

      {exp && !exp.configured && (
        <ErrorBox>
          网关未配置 <code>FFLOCORE_MODEL_LIBRARY_OVERLAY</code>，无可写 overlay 文件——上传会 409。请设该
          env 指向可写 TOML 并重启一次再用。
        </ErrorBox>
      )}

      {exp && (
        <p className="view-sub" style={{ marginTop: 0 }}>
          当前 overlay：价 <strong>{exp.price_count}</strong> 条 · override{" "}
          <strong>{exp.override_count}</strong> 条 · 版本 <code>{exp.version}</code>
          {exp.path && (
            <>
              {" "}
              · <span className="mono">{exp.path}</span>
            </>
          )}
        </p>
      )}

      {/* ① 单模型改价表单 + 实时成本预览 */}
      <Card title="① 单模型改价" subtitle="填一个模型的价 → 加入下方草稿（同键覆盖，last-wins）">
        <div className="grid grid-2">
          <Field label="provider" hint='厂商键（矩阵 provider_key）；中转站单 provider 可留空 "" 走空键兜底'>
            <input
              className="input mono"
              value={form.provider}
              placeholder="如 qwen / glm（可空）"
              spellCheck={false}
              onChange={(e) => updField("provider", e.target.value)}
            />
          </Field>
          <Field label="model" hint="上游模型名（= 目录「上游模型」列）">
            <input
              className="input mono"
              value={form.model}
              placeholder="如 qwen-max"
              spellCheck={false}
              onChange={(e) => updField("model", e.target.value)}
            />
          </Field>
          <Field label="币种">
            <select
              className="input"
              value={form.currency}
              onChange={(e) => setForm((f) => ({ ...f, currency: e.target.value as Currency }))}
            >
              <option value="cny">人民币 CNY（¥）</option>
              <option value="usd">美元 USD（$）</option>
            </select>
          </Field>
          <Field label="录价日期 as_of" hint="如 2026-06-29（必填，计费基准可追溯）">
            <input
              className="input mono"
              value={form.as_of}
              placeholder="2026-06-29"
              spellCheck={false}
              onChange={(e) => updField("as_of", e.target.value)}
            />
          </Field>
          <Field label="输入价 /1M" hint="每百万 input tokens 价（原厂官网刊例价）">
            <input
              className="input mono"
              value={form.input}
              placeholder="如 8.0"
              inputMode="decimal"
              spellCheck={false}
              onChange={(e) => updField("input", e.target.value)}
            />
          </Field>
          <Field label="输出价 /1M" hint="每百万 output tokens 价">
            <input
              className="input mono"
              value={form.output}
              placeholder="如 28.0"
              inputMode="decimal"
              spellCheck={false}
              onChange={(e) => updField("output", e.target.value)}
            />
          </Field>
          <Field label="缓存读价 /1M（可选）">
            <input
              className="input mono"
              value={form.cache_read}
              inputMode="decimal"
              spellCheck={false}
              onChange={(e) => updField("cache_read", e.target.value)}
            />
          </Field>
          <Field label="缓存写价 /1M（可选）">
            <input
              className="input mono"
              value={form.cache_write}
              inputMode="decimal"
              spellCheck={false}
              onChange={(e) => updField("cache_write", e.target.value)}
            />
          </Field>
        </div>
        <Field label="来源链接 source_url" hint="原厂官网价格页（必填，计费基准可追溯）">
          <input
            className="input mono"
            value={form.source_url}
            placeholder="https://provider.example.com/pricing"
            spellCheck={false}
            onChange={(e) => updField("source_url", e.target.value)}
          />
        </Field>

        {/* 实时成本预览：核量级，防 /1M vs /1、每万字 vs 每字符填错（差千倍） */}
        {(inNum !== null || outNum !== null) && (
          <div
            style={{
              marginTop: 6,
              fontSize: 13,
              display: "flex",
              gap: 16,
              flexWrap: "wrap",
              padding: "8px 12px",
              background: "var(--accent-soft)",
              border: "1px solid var(--line)",
              borderRadius: 6,
            }}
          >
            <span>
              成本预览：100 万 tokens ={" "}
              {inNum !== null && (
                <>
                  输入 <strong>{sym}{form.input.trim()}</strong>
                </>
              )}
              {inNum !== null && outNum !== null && " · "}
              {outNum !== null && (
                <>
                  输出 <strong>{sym}{form.output.trim()}</strong>
                </>
              )}
            </span>
            <span className="muted">
              （每 1K tokens ≈
              {inNum !== null && ` 入 ${sym}${(Number(form.input) / 1000).toPrecision(3)}`}
              {outNum !== null && ` 出 ${sym}${(Number(form.output) / 1000).toPrecision(3)}`}
              ，量级不对请检查单位）
            </span>
          </div>
        )}

        {formErr && <ErrorBox>{formErr}</ErrorBox>}
        <div style={{ display: "flex", gap: 8, marginTop: 10 }}>
          <button className="btn btn-primary btn-sm" onClick={addToDraft} disabled={busy}>
            ↓ 加入草稿
          </button>
          <button
            className="btn btn-ghost btn-sm"
            onClick={() => {
              setForm(EMPTY_PRICE_FORM);
              setFormErr(null);
            }}
            disabled={busy}
          >
            清空表单
          </button>
        </div>
      </Card>

      {/* ② 可见 overlay TOML 草稿（替换式全文，可直接手改） */}
      <Field
        label={`② overlay 草稿（替换式全文 TOML）${dirty ? " · 有未上传改动" : ""}`}
        hint="表单「加入草稿」会在此追加 [[price]] 块；也可直接手改。上传 = 替换式落盘"
      >
        <textarea
          className="input mono"
          rows={12}
          value={draft}
          spellCheck={false}
          onChange={(e) => {
            setDraft(e.target.value);
            setPreview(null); // 草稿变了,旧预览/上传结果均作废,避免误导
            setActionMsg(null);
            setActionErr(null);
          }}
        />
      </Field>

      {/* ③ 预览 + 上传 */}
      <div style={{ display: "flex", gap: 8, flexWrap: "wrap", marginTop: 4 }}>
        {/* 预览/上传/重导/带入四者互斥 in-flight(复审 P2-3):任一在途时其余禁点,防「diff 与草稿错位」的陈旧预览。 */}
        <button
          className="btn btn-ghost btn-sm"
          onClick={runPreview}
          disabled={busy || previewing || scanBusy}
        >
          {previewing ? <Spinner label="预览中…" /> : "👁 预览变更（dry-run）"}
        </button>
        <button
          className="btn btn-primary btn-sm"
          onClick={apply}
          disabled={busy || previewing || scanBusy || !exp?.configured || !settings.adminToken}
        >
          {busy ? <Spinner label="上传中…" /> : "⬆ 上传生效（乐观并发）"}
        </button>
        <button
          className="btn btn-ghost btn-sm"
          onClick={reExport}
          disabled={busy || previewing || scanBusy}
        >
          ↻ 重新导出（弃改）
        </button>
        <button
          className="btn btn-ghost btn-sm"
          onClick={pullPriceSuggestions}
          disabled={busy || scanBusy || previewing}
          title="扫描缺价的可用模型，把 OpenRouter 建议价（USD/1M，非官网刊例价）作 [[price]] 块前插进草稿；须逐条人工核对后再 dry-run 上传"
        >
          {scanBusy ? <Spinner label="扫描中…" /> : "🧩 一键带入缺价建议"}
        </button>
      </div>

      {actionErr && <ErrorBox>{actionErr}</ErrorBox>}
      {actionMsg && (
        <div
          style={{
            marginTop: 8,
            padding: "8px 12px",
            background: "var(--ok-soft)",
            border: "1px solid var(--ok-line)",
            color: "var(--ok)",
            borderRadius: 6,
            fontSize: 13,
          }}
        >
          ✓ {actionMsg}
        </div>
      )}

      {preview && (
        <Card
          title={preview.applied ? "已生效 · 本次变更" : "变更预览（dry-run，未落盘）"}
          subtitle="价 / override 各 新增 / 改动 / 删除；删除栏请逐条确认非误删"
        >
          <DiffView diff={preview.diff} />
        </Card>
      )}

      {/* ④ 版本历史 / 一键回滚（G4）：每次上传前自动快照被替换的版本，可预览后回滚。 */}
      {exp?.configured && (
        <OverlayHistory
          settings={settings}
          currentVersion={exp?.version ?? null}
          reloadKey={historyReloadKey}
          onRolledBack={() => load()}
        />
      )}
    </Card>
  );
}

/** 内置接入矩阵目录:浏览/筛选 ≥40 家 provider 的接入项 + 能力/刊例价。 */
function ModelCatalog({ settings, role }: { settings: Settings; role: Role }) {
  const [data, setData] = useState<ModelsResponse | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const [q, setQ] = useState("");
  const [kind, setKind] = useState<KindFilter>("all");
  const [sort, setSort] = useState<SortState>(null);
  // 折叠态:大组键 `cat:<category>` / provider 键 `prov:<category>:<provider>`。默认收起聚合平台大组。
  const [collapsed, setCollapsed] = useState<Set<string>>(
    () => new Set(DEFAULT_COLLAPSED_CATEGORIES.map((c) => `cat:${c}`)),
  );
  // 点供应商名快捷跳转:展开其所在大组 + 该供应商分组,渲染后滚动定位到对应表区。
  const [pendingScroll, setPendingScroll] = useState<string | null>(null);
  // superadmin 行内改价:点某行「改价」→ 用该行 (provider, model) + 现价填 OverlayManager 表单并滚到其卡片。
  const [pricePrefill, setPricePrefill] = useState<PricePrefill | null>(null);
  const editPrice = (m: ModelCatalogEntry) => {
    setPricePrefill({
      provider: m.provider_key,
      model: m.upstream_model,
      pricing: m.capability.pricing ?? null,
    });
    document.getElementById("overlay-manager")?.scrollIntoView({ behavior: "smooth", block: "start" });
  };

  const onSort = (key: SortKey) => setSort((s) => nextSort(s, key));
  const toggle = (key: string) =>
    setCollapsed((s) => {
      const next = new Set(s);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });

  // 跳到某供应商:确保其大组与该供应商分组都展开,再标记待滚动锚点。
  const jumpToProvider = (cat: ProviderCategory, pk: string) => {
    setCollapsed((s) => {
      const next = new Set(s);
      next.delete(`cat:${cat}`);
      next.delete(`prov:${cat}:${pk}`);
      return next;
    });
    setPendingScroll(`catalog-prov-${cat}-${pk}`);
  };

  const load = useCallback(
    (signal?: AbortSignal) => {
      setBusy(true);
      setError(null);
      getModels(settings, signal)
        .then((res) => setData(res))
        .catch((e: unknown) => {
          if (signal?.aborted) return; // 卸载/重渲染触发的 abort 不是真错误(同 Playground 惯例)
          setData(null);
          setError(e instanceof Error ? e.message : String(e));
        })
        .finally(() => {
          if (signal?.aborted) return; // 被取消的请求不回写 busy,避免覆盖后继请求状态
          setBusy(false);
        });
    },
    [settings],
  );

  useEffect(() => {
    const ctrl = new AbortController();
    load(ctrl.signal);
    return () => ctrl.abort();
  }, [load]);

  // 待跳转锚点出现后(展开态已提交渲染)平滑滚动定位,然后清除标记。
  useEffect(() => {
    if (!pendingScroll) return;
    const id = pendingScroll;
    const raf = requestAnimationFrame(() => {
      document.getElementById(id)?.scrollIntoView({ behavior: "smooth", block: "start" });
      setPendingScroll(null);
    });
    return () => cancelAnimationFrame(raf);
  }, [pendingScroll]);

  const term = q.trim().toLowerCase();
  const rows = (data?.models ?? []).filter((m) => {
    // 聚合平台只留白名单几家（其余「先不放」）。一方厂商（cn/overseas_native）不受此限。
    if (m.category === "aggregator" && !AGGREGATOR_ALLOWLIST.has(m.provider_key)) return false;
    if (kind !== "all" && m.kind !== kind) return false;
    if (!term) return true;
    return (
      m.alias.toLowerCase().includes(term) ||
      m.provider_key.toLowerCase().includes(term) ||
      m.upstream_model.toLowerCase().includes(term)
    );
  });

  // 分组:大组(category 固定序、聚合末位) → provider(字典序) → 模型[](当前排序在 provider 组内生效)。
  const groups = CATEGORY_ORDER.map((cat) => {
    const catRows = rows.filter((m) => m.category === cat);
    const provKeys = [...new Set(catRows.map((m) => m.provider_key))].sort((a, b) =>
      a.localeCompare(b),
    );
    const providers = provKeys.map((pk) => {
      const pkRows = catRows.filter((m) => m.provider_key === pk);
      const ordered = sort
        ? [...pkRows].sort((a, b) =>
            compareSortable(sortValue(a, sort.key), sortValue(b, sort.key), sort.dir),
          )
        : pkRows;
      return { pk, rows: ordered };
    });
    return { cat, modelCount: catRows.length, providerCount: provKeys.length, providers };
  }).filter((g) => g.modelCount > 0);

  // 搜索时强制全展开（命中项始终可见）；否则按 collapsed 折叠态。
  const searching = term.length > 0;
  const isCatOpen = (cat: ProviderCategory) => searching || !collapsed.has(`cat:${cat}`);
  const isProvOpen = (cat: ProviderCategory, pk: string) =>
    searching || !collapsed.has(`prov:${cat}:${pk}`);
  const collapseAll = () => setCollapsed(new Set(CATEGORY_ORDER.map((c) => `cat:${c}`)));
  const expandAll = () => setCollapsed(new Set());

  return (
    <div className="view">
      <header className="view-head">
        <div>
          <h1>全模型库</h1>
          <p className="view-sub">
            网关内置的 provider 接入矩阵(编译期,经发现种子富集能力/官方价格)。按厂商类别汇总、组内可按
            供应商折叠;这是「网关认得怎么接」的全集,运行期实际可路由集由 <code>FFLOCORE_TZ_CONFIG</code>
            活配置决定(热重载后生效)。
          </p>
        </div>
        <Badge tone="info">auditor+ 只读</Badge>
      </header>

      {!settings.adminToken && (
        <ErrorBox>
          未配置 <strong>Admin Token</strong>。全模型库经控制面 admin bearer 门(≥auditor),请到
          「设置」填入网关的 <code>FFLOCORE_ADMIN_TOKEN</code>。
        </ErrorBox>
      )}

      <Card
        title="筛选"
        subtitle={data ? `共 ${data.count} 个接入项 · 命中 ${rows.length}` : "加载中…"}
        actions={
          <div className="chips">
            {(["all", "native", "shim"] as KindFilter[]).map((k) => (
              <button
                key={k}
                className={`chip-btn ${kind === k ? "is-active" : ""}`}
                onClick={() => setKind(k)}
              >
                {k === "all" ? "全部" : KIND_LABEL[k as ProviderKind]}
              </button>
            ))}
          </div>
        }
      >
        <div className="grid grid-2">
          <Field label="搜索" hint="按别名 / provider / 上游模型名(搜索时自动全展开)">
            <input
              className="input mono"
              placeholder="如 gpt / qwen / claude"
              value={q}
              onChange={(e) => setQ(e.target.value)}
              spellCheck={false}
            />
          </Field>
          <div style={{ display: "flex", alignItems: "flex-end", gap: 8 }}>
            <button className="btn btn-ghost btn-sm" onClick={expandAll} disabled={searching}>
              全部展开
            </button>
            <button className="btn btn-ghost btn-sm" onClick={collapseAll} disabled={searching}>
              全部收起
            </button>
            <button className="btn btn-ghost btn-sm" onClick={() => load()} disabled={busy}>
              {busy ? <Spinner label="刷新中…" /> : "↻ 刷新"}
            </button>
          </div>
        </div>
      </Card>

      {error && <ErrorBox>{error}</ErrorBox>}

      {role === "superadmin" && (
        <OverlayManager
          settings={settings}
          prefill={pricePrefill}
          onPrefillConsumed={() => setPricePrefill(null)}
        />
      )}

      {data &&
        (rows.length === 0 ? (
          <Empty>无匹配的接入项。</Empty>
        ) : (
          groups.map((g) => {
            const open = isCatOpen(g.cat);
            return (
              <Card key={g.cat}>
                <div style={{ display: "flex", alignItems: "center", gap: 10, flexWrap: "wrap" }}>
                  <button
                    type="button"
                    onClick={() => toggle(`cat:${g.cat}`)}
                    disabled={searching}
                    style={{
                      display: "flex",
                      alignItems: "center",
                      gap: 10,
                      background: "none",
                      border: "none",
                      cursor: searching ? "default" : "pointer",
                      padding: 0,
                      textAlign: "left",
                      color: "inherit",
                    }}
                  >
                    <span style={{ width: 14, fontSize: 13 }}>{open ? "▾" : "▸"}</span>
                    <strong style={{ fontSize: 14 }}>{CATEGORY_LABEL[g.cat]}</strong>
                    <Badge tone="muted">
                      {g.cat === "aggregator"
                        ? `${g.providerCount} 个平台 · 清单见官网`
                        : `${g.providerCount} 家 · ${g.modelCount} 模型`}
                    </Badge>
                  </button>
                  {/* 一方厂商:可点供应商展开其分组并滚动定位到模型表区;聚合平台不列表故不渲染跳转 chips。 */}
                  {g.cat !== "aggregator" && (
                    <div className="chips" style={{ flex: 1 }}>
                      {g.providers.map((p) => (
                        <button
                          key={p.pk}
                          type="button"
                          className="chip-btn mono"
                          title={`跳到 ${p.pk}（${p.rows.length} 个模型）`}
                          onClick={() => jumpToProvider(g.cat, p.pk)}
                        >
                          {p.pk}
                        </button>
                      ))}
                    </div>
                  )}
                </div>

                {open &&
                  (g.cat === "aggregator" ? (
                    // 聚合平台：模型清单太大不一一列出，改给官网链接（点击查看）。
                    <div className="entries" style={{ marginTop: 10 }}>
                      {g.providers.map((p) => {
                        const link = AGGREGATOR_LINKS[p.pk];
                        return (
                          <a
                            key={p.pk}
                            className="entry"
                            href={link?.url}
                            target="_blank"
                            rel="noopener noreferrer"
                          >
                            <span className="entry-icon">↗</span>
                            <span className="entry-body">
                              <span className="entry-title">{link?.label ?? p.pk}</span>
                              <span className="entry-desc">
                                <span className="mono">{p.pk}</span> · 经网关接入，模型清单太大不一一列出 —— 点击查看官网模型库。
                              </span>
                            </span>
                            <span className="entry-go">↗</span>
                          </a>
                        );
                      })}
                    </div>
                  ) : (
                  <div className="table-wrap" style={{ marginTop: 10 }}>
                    <table className="table">
                      <thead>
                        <tr>
                          <SortTh label="别名(调用名)" col="alias" sort={sort} onSort={onSort} />
                          <SortTh label="供应商" col="provider_key" sort={sort} onSort={onSort} />
                          <SortTh label="接入" col="kind" sort={sort} onSort={onSort} />
                          <SortTh
                            label="上游模型"
                            col="upstream_model"
                            sort={sort}
                            onSort={onSort}
                          />
                          <th>能力</th>
                          <SortTh label="上下文" col="context" sort={sort} onSort={onSort} numeric />
                          <SortTh label="官方价格 /1M" col="price" sort={sort} onSort={onSort} />
                          <SortTh label="备注" col="note" sort={sort} onSort={onSort} />
                        </tr>
                      </thead>
                      {g.providers.map((p) => {
                        const provOpen = isProvOpen(g.cat, p.pk);
                        return (
                          <tbody key={p.pk}>
                            <tr
                              id={`catalog-prov-${g.cat}-${p.pk}`}
                              style={{ cursor: searching ? "default" : "pointer", scrollMarginTop: 12 }}
                              onClick={() => !searching && toggle(`prov:${g.cat}:${p.pk}`)}
                            >
                              <td
                                colSpan={8}
                                style={{
                                  background: "rgba(127,127,127,0.07)",
                                  fontWeight: 600,
                                }}
                              >
                                <span style={{ width: 14, display: "inline-block" }}>
                                  {provOpen ? "▾" : "▸"}
                                </span>
                                <span className="mono">{p.pk}</span>
                                <span
                                  className="muted"
                                  style={{ marginLeft: 8, fontWeight: 400 }}
                                >
                                  {p.rows.length} 个模型
                                </span>
                              </td>
                            </tr>
                            {provOpen &&
                              p.rows.map((m) => {
                                const price = formatPricing(m.capability.pricing);
                                return (
                                  <tr key={`${m.provider_key}:${m.alias}`}>
                                    <td className="mono">{m.alias}</td>
                                    <td className="mono">{m.provider_key}</td>
                                    <td>
                                      <Badge tone={m.kind === "native" ? "ok" : "muted"}>
                                        {KIND_LABEL[m.kind]}
                                      </Badge>
                                    </td>
                                    <td className="mono nowrap">{m.upstream_model}</td>
                                    <td>
                                      <CapabilityChips cap={m.capability} />
                                    </td>
                                    <td className="num mono">
                                      {fmtCtx(m.capability.context_window)}
                                    </td>
                                    <td className="mono">
                                      {price ?? <span className="muted">—</span>}
                                      {role === "superadmin" && (
                                        <button
                                          type="button"
                                          className="btn btn-ghost btn-sm"
                                          style={{ marginLeft: 8 }}
                                          title="改价 / 补价（overlay 热加载，免重建网关）"
                                          onClick={() => editPrice(m)}
                                        >
                                          改价
                                        </button>
                                      )}
                                    </td>
                                    <td>
                                      {m.note ? (
                                        <span title={m.note} style={{ fontSize: 11 }}>
                                          {m.note.length > 28 ? `${m.note.slice(0, 28)}…` : m.note}
                                        </span>
                                      ) : (
                                        <span className="muted">—</span>
                                      )}
                                    </td>
                                  </tr>
                                );
                              })}
                          </tbody>
                        );
                      })}
                    </table>
                  </div>
                  ))}
              </Card>
            );
          })
        ))}
      <MediaModelsSection settings={settings} />
    </div>
  );
}

/** 音视频生成能力元信息（全模型库只读展示用；接入/热改在「添加音视频模型」页）。 */
const MEDIA_CAPS: {
  key: keyof Pick<
    GenMediaStatusResponse,
    "image" | "image_sensenova" | "video_seedance" | "video_veo" | "audio"
  >;
  title: string;
  upstream: string;
}[] = [
  { key: "image", title: "图像生成", upstream: "Gemini 出图（同步）" },
  {
    key: "image_sensenova",
    title: "图像生成 · SenseNova",
    upstream: "商汤 U1 Fast / U1.5 Lite · 图像生成（同步）",
  },
  { key: "video_seedance", title: "视频生成 · Seedance", upstream: "火山方舟（异步 job）" },
  { key: "video_veo", title: "视频生成 · Veo", upstream: "Google AI Studio（异步 job）" },
  { key: "audio", title: "文生音 · TTS", upstream: "小米 MiMo（同步）" },
];

/** 音视频生成模型区块：全模型库纳入生成类（ADR 0017）。只读展示各能力的启用态 + 支持模型；
 *  生成类是固定标的旁路子系统，与上方 chat 接入矩阵不同，接入/热改在「添加音视频模型」页。 */
function MediaModelsSection({ settings }: { settings: Settings }) {
  const [status, setStatus] = useState<GenMediaStatusResponse | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (!settings.adminToken) {
      setStatus(null);
      setError(null);
      return;
    }
    const ctrl = new AbortController();
    setBusy(true);
    getGenMediaStatus(settings, ctrl.signal)
      .then((s) => {
        if (!ctrl.signal.aborted) setStatus(s);
      })
      .catch((e: unknown) => {
        if (!ctrl.signal.aborted) {
          setStatus(null);
          setError(e instanceof Error ? e.message : String(e));
        }
      })
      .finally(() => {
        if (!ctrl.signal.aborted) setBusy(false);
      });
    return () => ctrl.abort();
  }, [settings]);

  // 未配 admin token：上方 chat 矩阵已提示去「设置」填 token，这里不重复提示，直接不渲染。
  if (!settings.adminToken) return null;

  return (
    <Card
      title="音视频生成模型"
      subtitle="图像 / 视频 / 文生音等生成类模型（ADR 0017）；接入与热改在「添加音视频模型」页。"
    >
      {busy && !status ? (
        <Spinner label="加载中…" />
      ) : error ? (
        <ErrorBox>{error}</ErrorBox>
      ) : status ? (
        <div className="table-wrap">
          <table className="table">
            <thead>
              <tr>
                <th>能力</th>
                <th>上游</th>
                <th>状态</th>
                <th>支持模型</th>
              </tr>
            </thead>
            <tbody>
              {MEDIA_CAPS.map((meta) => {
                const cap: GenMediaCapabilityStatus = status[meta.key];
                return (
                  <tr key={meta.key}>
                    <td>
                      <strong>{meta.title}</strong>
                    </td>
                    <td className="muted">{meta.upstream}</td>
                    <td>
                      <Badge tone={cap.enabled ? "ok" : "muted"}>
                        {cap.enabled ? "已启用" : "未配置"}
                      </Badge>
                    </td>
                    <td>
                      {cap.models.length > 0 ? (
                        <span style={{ display: "inline-flex", gap: 4, flexWrap: "wrap" }}>
                          {cap.models.map((m) => (
                            <span key={m} className="chip mono">
                              {m}
                            </span>
                          ))}
                        </span>
                      ) : (
                        <span className="muted">—</span>
                      )}
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      ) : null}
    </Card>
  );
}

type LiveSortKey = "alias" | "routing" | "provider" | "context" | "price";

/** 「可用模型」列排序原值;缺失值置末。routing/provider 按主(首个)排。 */
function liveSortValue(m: LiveModelEntry, key: LiveSortKey): string | number | null {
  switch (key) {
    case "alias":
      return m.alias;
    case "routing":
      return m.routing[0] ?? null;
    case "provider":
      return m.providers[0]?.name ?? null;
    case "context":
      return m.capability.context_window ?? null;
    case "price":
      return m.capability.pricing?.input ?? null;
  }
}

/** 凭证面快照：轮换池(基槽 → 成员表) + 凭证库已存槽集。整体为 `null` 表示**没取到**——
 *  auditor 档 token 读 `/admin/credentials` 会 403，此时绝不能把「没取到」当成「没有池」下断言。 */
interface CredsSnapshot {
  pools: Record<string, string[]>;
  slots: Set<string>;
}

/** 一条线路的展示行:provider 名 · 协议类型 · 上游模型 · **它取哪把凭证槽**。
 *  槽是轮换池基槽时标 `池×N`（N=池内配置成员数）并在 hover 里列出成员——否则「新增了轮换池 / 往池里加了账号」在本页
 *  完全看不出来(池是凭证层概念,只在「凭证」页有痕迹),用户只能靠记忆判断线路背后有几把 key。 */
function ProviderLine({
  p,
  creds,
  index,
}: {
  p: LiveModelProvider;
  /** 凭证面快照；`null` = **没取到**(无 Operate 权限 / 读取失败)，与「取到了、确认没池」是两回事。 */
  creds: CredsSnapshot | null;
  index?: number;
}) {
  const slot = p.api_key_slot;
  const pool = creds && slot ? creds.pools[slot] : undefined;
  // **只报配置事实，不断言运行时**（codex 复审 P2）：成员数按池里原样的条目数（重复出现是刻意的粗粒度
  // 加权，去重反而失真）；至于本次请求真轮到哪把，取决于运行期解析出的凭证 map（org 自备 BYOK / Vault /
  // 全局文件三层），前端看不到——`/admin/credentials` 的 `slots` 只是**全局文件后端**那一层，拿它判
  // 「可用几把」在 Vault / BYOK 部署下会把正常的池说成没生效。故仅在能看见全局库时给一句不下结论的提示。
  const unlisted = pool && creds ? [...new Set(pool)].filter((m) => !creds.slots.has(m)) : [];
  const title = !creds
    ? `凭证槽 ${slot}：轮换池状态未知(凭证面未取到——需 Operate 权限,或本次读取失败)`
    : !pool
      ? `凭证槽 ${slot}：未配轮换池,这条线路固定用这一把 key`
      : `凭证轮换池基槽 ${slot}：池内配置 ${pool.length} 条成员 —— ${pool.join("、")}` +
        `（同一槽重复出现 = 粗粒度加权）。运行时逐请求覆写基槽为其中一位成员的值；具体轮到哪把取决于` +
        `本次请求解析到的凭证（org 自备 / Vault / 全局库三层），本页只反映配置。` +
        (creds.slots.size > 0 && unlisted.length > 0
          ? `\n注意：${unlisted.join("、")} 未出现在全局凭证库里——可能由 org 自备 / Vault 提供，也可能是漏填。`
          : "");
  return (
    <span className="mono" style={{ fontSize: 11 }}>
      {index !== undefined && <span className="muted">{index}. </span>}
      {p.name} · {p.tz_type} · {p.upstream_model}
      {slot && (
        <span className="muted" title={title}>
          {" · "}
          {slot}
          {!creds ? " (池?)" : pool && ` 池×${pool.length}`}
        </span>
      )}
    </span>
  );
}

/** 变体链按 routing 顺序(= failover 先后)排;声明了却不在 routing 里的条目置末(TZ 本不允许,防御性保留)。 */
function providersInRoutingOrder(v: LiveModelVariant): LiveModelProvider[] {
  const rank = (name: string) => {
    const i = v.routing.indexOf(name);
    return i < 0 ? v.routing.length : i;
  };
  return [...v.providers].sort((a, b) => rank(a.name) - rank(b.name));
}

/** 可用模型:已配置(FFLOCORE_TZ_CONFIG)实际声明、当前能被路由命中的模型集。 */
// `aliasRefreshKey`：递增即触发重新拉取「可用模型」——供保存 Claude Desktop 别名映射后,让本表与
// ClaudeCodeSection 一并刷新(否则改了别名映射/价格/上下文,本表要手动点刷新或整页刷新才更新)。
function LiveModels({
  settings,
  aliasRefreshKey = 0,
}: {
  settings: Settings;
  aliasRefreshKey?: number;
}) {
  const [data, setData] = useState<LiveModelsResponse | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [sort, setSort] = useState<{ key: LiveSortKey; dir: SortDir } | null>(null);
  const onSort = (key: LiveSortKey) => setSort((s) => nextSort(s, key));
  // 删除:点击先要求行内二次确认,确认后调 DELETE + 重新拉取。
  const [confirmAlias, setConfirmAlias] = useState<string | null>(null);
  const [deleting, setDeleting] = useState(false);
  const [delError, setDelError] = useState<string | null>(null);

  // 重排 failover 顺序:点「排序」进入行内编辑,↑↓ 调序,保存调 PUT（仅重排不增删）。
  // 排序错误独立于删除错误(setRoutingError),两类操作的反馈互不串台。
  const [reorderAlias, setReorderAlias] = useState<string | null>(null);
  const [draftRouting, setDraftRouting] = useState<string[]>([]);
  const [savingRouting, setSavingRouting] = useState(false);
  const [routingError, setRoutingError] = useState<string | null>(null);
  // 「摘掉」的行内二次确认目标(provider 名);与排序草稿分开——摘掉是立即写配置,不进草稿。
  const [dropTarget, setDropTarget] = useState<string | null>(null);
  // 轮换池成员映射(成员槽 → 池 base)：判断某条线路的 Key 是否已在池里轮换,据此给「收敛轮换链」入口。
  const [rotation, setRotation] = useState<Record<string, string>>({});
  // 凭证面快照(池展开 + 已存槽集)：Provider 列据此把「一条线路」如实展示成「背后有几把 key」——
  // 只显示基槽名的话,加池/加账号后本页毫无变化,看不出凭证层已经变了。**`null` = 没取到**,
  // 与「取到了、确认没池」严格区分(codex 复核 P2:auditor 档读不到凭证面,不能据此断言「无池」)。
  const [creds, setCreds] = useState<CredsSnapshot | null>(null);
  // 展开中的原生变体链(变体别名表)：默认全收起,多账号链动辄七八条,全摊开会把表撑爆。
  const [openVariants, setOpenVariants] = useState<string[]>([]);
  // 批量收敛的行内二次确认目标(模型别名) + 进度文案。
  const [convergeAlias, setConvergeAlias] = useState<string | null>(null);
  const [convergeProgress, setConvergeProgress] = useState<string | null>(null);

  // 变更(重排/删除)后刷新「可用模型」:成功则更新列表;失败返回错误信息(供「已生效但刷新失败」提示),
  // 不写入列表级 error——避免让用户误以为变更本身失败(变更已落盘+热重载,只是没拉回最新视图)。
  async function refreshAfterMutation(): Promise<string | null> {
    try {
      const res = await getLiveModels(settings);
      setData(res);
      return null;
    } catch (e) {
      return e instanceof Error ? e.message : String(e);
    }
  }

  function startReorder(m: LiveModelEntry) {
    setReorderAlias(m.alias);
    setDraftRouting([...m.routing]);
    setConfirmAlias(null);
    setRoutingError(null);
    setDropTarget(null);
  }
  function moveRouting(idx: number, dir: -1 | 1) {
    setDraftRouting((cur) => {
      const j = idx + dir;
      if (j < 0 || j >= cur.length) return cur;
      const next = [...cur];
      [next[idx], next[j]] = [next[j], next[idx]];
      return next;
    });
  }
  async function saveReorder(alias: string) {
    setSavingRouting(true);
    setRoutingError(null);
    try {
      await setRouting(settings, alias, draftRouting);
      setReorderAlias(null);
      const refreshErr = await refreshAfterMutation(); // 拉回热重载后的 routing 顺序
      if (refreshErr) {
        setRoutingError(
          `failover 顺序已保存并热重载生效,但刷新列表失败(请手动刷新核对):${refreshErr}`,
        );
      }
    } catch (e) {
      setRoutingError(e instanceof Error ? e.message : String(e));
    } finally {
      setSavingRouting(false);
    }
  }

  /** 某模型链上「Key 已在轮换池里、因而多余」的线路。
   *
   *  判「多余」的前提是**本模型链上确实有该池基槽那条**——成员的 Key 只有经基槽条目才会被轮到；
   *  没有基槽条目时，这条成员就是该模型**唯一**能用到那把 Key 的路，摘掉是真丢一条可用线路
   *  （池是全局的，并不保证每个模型都引用了基槽；codex 复核 P1）。
   *
   *  满足前提后它才是多余：同一把 Key 既在池里逐请求轮换、又作独立候选挂在链上 → 账号级 failover
   *  退化成同一把 Key 重试，且模型变多 provider 后计费归因掉到「链首推断」。基槽那条自身永远保留
   *  （它才是吃轮换的入口）；别家 provider 不在池里，是真 failover 备份，也保留。 */
  function pooledExtras(m: LiveModelEntry): string[] {
    const routed = m.providers.filter((p) => m.routing.includes(p.name));
    const routedSlots = new Set(routed.map((p) => p.api_key_slot).filter(Boolean));
    return routed
      .filter((p) => {
        const slot = p.api_key_slot;
        if (!slot) return false;
        const base = rotation[slot];
        // 不在任何池 → 留；它自己就是基槽（rotation 把 base 也映射到自身）→ 留。
        if (!base || base === slot) return false;
        // 关键前提：本模型链上有基槽那条，这把 Key 才已经在被轮换，此条方为多余。
        return routedSlots.has(base);
      })
      .map((p) => p.name);
  }

  /** 一键收敛：把上述多余线路逐条摘掉，只留基槽那条(+别家 provider 原样保留)。
   *  逐条调 scoped remove-provider——**非原子**：每步各自落盘 + 热重载，中途失败则停在该步，
   *  已摘的不回滚（每步本身都是完整合法的配置变更，停在半路不会留下坏配置）。报进度到 UI。 */
  async function convergeChain(m: LiveModelEntry) {
    const extras = pooledExtras(m);
    setSavingRouting(true);
    setRoutingError(null);
    let done = 0;
    try {
      // 动手前**重新拉一次池成员**并按新映射重算：页面加载后别人若改过池（移走某成员 / 换了基槽），
      // 缓存的 rotation 会把一条已经不再多余的线路当成可摘，删掉就是真丢一条可用路（codex 复核 P2）。
      // 与确认框里展示的那批不一致 → 中止并要求按新状态重新确认，绝不拿陈旧判断做破坏性操作。
      const fresh = await listCredentials(settings)
        .then((c) => c.rotation ?? {})
        .catch(() => null);
      if (fresh === null) {
        setRoutingError("无法确认轮换池当前状态（凭证面读取失败），未做任何改动——请刷新后重试。");
        return;
      }
      const routedNow = m.providers.filter((p) => m.routing.includes(p.name));
      const routedSlotsNow = new Set(routedNow.map((p) => p.api_key_slot).filter(Boolean));
      const recomputed = routedNow
        .filter((p) => {
          const slot = p.api_key_slot;
          if (!slot) return false;
          const base = fresh[slot];
          return !!base && base !== slot && routedSlotsNow.has(base);
        })
        .map((p) => p.name);
      if (recomputed.join(",") !== extras.join(",")) {
        setRotation(fresh);
        setConvergeAlias(null);
        setRoutingError(
          `轮换池在你确认前被改动过（现在该摘的是：${recomputed.join("、") || "无"}），未做任何改动。请按新状态重新确认。`,
        );
        return;
      }
      for (const prov of extras) {
        setConvergeProgress(`正在摘 ${prov}（${done + 1}/${extras.length}）…`);
        await removeProvider(settings, prov, m.alias);
        done += 1;
      }
      setConvergeAlias(null);
      setConvergeProgress(null);
      setReorderAlias(null);
      const refreshErr = await refreshAfterMutation();
      if (refreshErr) {
        setRoutingError(`已摘掉 ${done} 条并热重载生效,但刷新列表失败(请手动刷新核对):${refreshErr}`);
      }
    } catch (e) {
      const msg = e instanceof Error ? e.message : String(e);
      setRoutingError(
        `已摘掉 ${done}/${extras.length} 条,第 ${done + 1} 条失败:${msg}。其余未动,可刷新后重试。`,
      );
      setConvergeProgress(null);
      void refreshAfterMutation();
    } finally {
      setSavingRouting(false);
    }
  }

  /** 把某 provider 从**单个模型**的 failover 链摘掉(立即落配置 + 热重载)。
   *  与「排序」的草稿语义刻意不同:排序是纯排列、可反复调完再保存;摘掉是破坏性且会连带删 provider
   *  子表(TZ 要求声明的 provider 必须全在 routing 里),故走行内二次确认 + 立即生效。 */
  async function dropProvider(alias: string, provider: string) {
    setSavingRouting(true);
    setRoutingError(null);
    try {
      const res = await removeProvider(settings, provider, alias);
      setDropTarget(null);
      setReorderAlias(null); // 链变了,草稿作废——退出排序态,让用户看热重载后的真实链
      const refreshErr = await refreshAfterMutation();
      if (refreshErr) {
        setRoutingError(`${res.note}但刷新列表失败(请手动刷新核对):${refreshErr}`);
      }
    } catch (e) {
      setRoutingError(e instanceof Error ? e.message : String(e));
    } finally {
      setSavingRouting(false);
    }
  }

  async function removeModel(alias: string) {
    setDeleting(true);
    setDelError(null);
    try {
      await deleteModel(settings, alias);
      setConfirmAlias(null);
      setSelected((cur) => cur.filter((a) => a !== alias));
      const refreshErr = await refreshAfterMutation();
      if (refreshErr) {
        setDelError(`模型「${alias}」已删除并热重载生效,但刷新列表失败(请手动刷新核对):${refreshErr}`);
      }
    } catch (e) {
      setDelError(e instanceof Error ? e.message : String(e));
    } finally {
      setDeleting(false);
    }
  }

  // 批量勾选删除。
  const [selected, setSelected] = useState<string[]>([]);
  const [confirmBatch, setConfirmBatch] = useState(false);
  const [batchBusy, setBatchBusy] = useState(false);

  function toggleSelect(alias: string) {
    setSelected((cur) => (cur.includes(alias) ? cur.filter((a) => a !== alias) : [...cur, alias]));
  }

  async function removeBatch() {
    setBatchBusy(true);
    setDelError(null);
    try {
      const res = await deleteModelsBatch(settings, selected);
      setConfirmBatch(false);
      setSelected([]);
      const refreshErr = await refreshAfterMutation();
      const notes: string[] = [];
      if (res.not_found.length > 0) {
        notes.push(`${res.not_found.length} 个不存在已跳过:${res.not_found.join(", ")}`);
      }
      if (refreshErr) {
        notes.push(`刷新列表失败(请手动刷新核对):${refreshErr}`);
      }
      if (notes.length > 0) {
        setDelError(`已删 ${res.removed.length} 个;${notes.join(";")}`);
      }
    } catch (e) {
      setDelError(e instanceof Error ? e.message : String(e));
    } finally {
      setBatchBusy(false);
    }
  }

  // 能力补全扫描：查缺窗口/缺价的模型，缺窗口经 OpenRouter 给窗口建议、缺价经 OpenRouter 给建议价
  // （各拼成一份 overlay 片段；建议价非官网刊例价，须人工核对后上传）。
  const [scan, setScan] = useState<CapabilityScanResponse | null>(null);
  const [scanning, setScanning] = useState(false);
  const [scanError, setScanError] = useState<string | null>(null);
  // 两个片段各有复制按钮 → 记「复制的是哪个」，避免共用布尔令两个按钮同时显示「✓ 已复制」。
  const [copiedKey, setCopiedKey] = useState<"context" | "price" | null>(null);

  async function runScan() {
    setScanning(true);
    setScanError(null);
    setCopiedKey(null);
    try {
      setScan(await scanLiveModelCapabilities(settings));
    } catch (e) {
      setScan(null);
      setScanError(e instanceof Error ? e.message : String(e));
    } finally {
      setScanning(false);
    }
  }

  async function copyFragment(key: "context" | "price", text: string) {
    try {
      await navigator.clipboard.writeText(text);
      setCopiedKey(key);
    } catch {
      setCopiedKey(null);
    }
  }

  const load = useCallback(
    (signal?: AbortSignal) => {
      setBusy(true);
      setError(null);
      // 池成员映射（成员槽 → 池 base）+ 凭证面快照 best-effort：拿不到只是不显示「收敛轮换链」入口、
      // 池规模标注降级为「未知」，绝不挡住模型列表本身（凭证面 403/未配 admin token 都可能拿不到）。
      listCredentials(settings, signal)
        .then((c) => {
          setRotation(c.rotation ?? {});
          setCreds({
            pools: Object.fromEntries((c.rotation_pools ?? []).map((p) => [p.base, p.members])),
            slots: new Set(c.slots ?? []),
          });
        })
        .catch(() => {
          setRotation({});
          setCreds(null); // 没取到 ≠ 没有池：ProviderLine 据此只说「未知」，不下断言
        });
      getLiveModels(settings, signal)
        .then((res) => setData(res))
        .catch((e: unknown) => {
          if (signal?.aborted) return; // 卸载/重渲染触发的 abort 不是真错误
          setData(null);
          setError(e instanceof Error ? e.message : String(e));
        })
        .finally(() => {
          if (signal?.aborted) return;
          setBusy(false);
        });
    },
    [settings],
  );

  useEffect(() => {
    const ctrl = new AbortController();
    load(ctrl.signal);
    return () => ctrl.abort();
  }, [load, aliasRefreshKey]);

  const models = data?.models ?? [];
  const sortedModels = sort
    ? [...models].sort((a, b) =>
        compareSortable(liveSortValue(a, sort.key), liveSortValue(b, sort.key), sort.dir),
      )
    : models;

  return (
    <div className="view">
      <header className="view-head">
        <div>
          <h1>可用模型</h1>
        </div>
        <Badge tone="info">auditor+ 只读</Badge>
      </header>

      {!settings.adminToken && (
        <ErrorBox>
          未配置 <strong>Admin Token</strong>。已接入模型经控制面 admin bearer 门(≥auditor),请到「设置」填入
          网关的 <code>FFLOCORE_ADMIN_TOKEN</code>。
        </ErrorBox>
      )}

      <Card
        title="已配置"
        subtitle={
          data ? (data.configured ? `共 ${data.count} 个可用模型` : "未配置模型源") : "加载中…"
        }
        actions={
          <span style={{ display: "inline-flex", gap: 6 }}>
            <button
              className="btn btn-ghost btn-sm"
              onClick={runScan}
              disabled={scanning || !settings.adminToken}
              title="扫描缺上下文/缺价的可用模型：缺窗口经 OpenRouter 自动给建议，缺价列出待人工补官网刊例价"
            >
              {scanning ? <Spinner label="扫描中…" /> : "🔎 扫描补全缺失"}
            </button>
            <button className="btn btn-ghost btn-sm" onClick={() => load()} disabled={busy}>
              {busy ? <Spinner label="刷新中…" /> : "↻ 刷新"}
            </button>
          </span>
        }
      >
        {data && (
          <div className="grid grid-2">
            <Field label="配置文件">
              <span className="mono">
                {data.config_path ?? <span className="muted">未配置</span>}
              </span>
            </Field>
            <Field label="AI 中枢状态">
              <Badge tone={data.kernel_status === "ready" ? "ok" : "warn"}>
                {data.kernel_status}
              </Badge>
            </Field>
          </div>
        )}
      </Card>

      {error && <ErrorBox>{error}</ErrorBox>}
      {delError && <ErrorBox>{delError}</ErrorBox>}
      {routingError && <ErrorBox>{routingError}</ErrorBox>}
      {scanError && <ErrorBox>{scanError}</ErrorBox>}

      {scan && (
        <Card
          title="能力补全扫描"
          subtitle={scan.note}
          actions={
            <button
              className="btn btn-ghost btn-sm"
              onClick={() => setScan(null)}
              title="收起扫描结果"
            >
              收起
            </button>
          }
        >
          {scan.gaps.length === 0 ? (
            <Empty>所有可用模型的上下文与价格都已齐全，无需补全。</Empty>
          ) : (
            <>
              <table className="table">
                <thead>
                  <tr>
                    <th>模型</th>
                    <th>主 provider</th>
                    <th>上下文</th>
                    <th>价格</th>
                    <th>说明</th>
                  </tr>
                </thead>
                <tbody>
                  {scan.gaps.map((g) => (
                    <tr key={g.alias}>
                      <td className="mono">{g.alias}</td>
                      <td className="mono muted">{g.provider_key || "—"}</td>
                      <td>
                        {!g.missing_context ? (
                          <Badge tone="ok">已有</Badge>
                        ) : g.suggested_context != null ? (
                          <Badge tone="info">建议 {fmtCtx(g.suggested_context)}</Badge>
                        ) : (
                          <Badge tone="warn">缺（未命中）</Badge>
                        )}
                      </td>
                      <td>
                        {!g.missing_price ? (
                          <Badge tone="ok">已有</Badge>
                        ) : g.suggested_price ? (
                          <Badge tone="info">
                            建议 ${g.suggested_price.input}/${g.suggested_price.output} /1M
                          </Badge>
                        ) : (
                          <Badge tone="warn">缺价</Badge>
                        )}
                      </td>
                      <td className="muted" style={{ fontSize: 12 }}>
                        {g.note}
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>

              {scan.context_overlay_fragment && (
                <Field
                  label={`上下文窗口建议（${scan.context_fillable} 条，OpenRouter 在线目录）`}
                  hint="窗口无计费风险、可自动填。把下方片段贴进「全模型库」页的 overlay 草稿，dry-run 核对后上传即生效（superadmin，热加载免重建）。"
                >
                  <textarea
                    className="input mono"
                    readOnly
                    rows={Math.min(12, scan.context_fillable * 4 + 1)}
                    value={scan.context_overlay_fragment}
                    spellCheck={false}
                    onFocus={(e) => e.currentTarget.select()}
                  />
                  <button
                    className="btn btn-ghost btn-sm"
                    style={{ marginTop: 6 }}
                    onClick={() => copyFragment("context", scan.context_overlay_fragment)}
                  >
                    {copiedKey === "context" ? "✓ 已复制" : "复制片段"}
                  </button>
                </Field>
              )}

              {scan.price_overlay_fragment && (
                <Field
                  label={`价格建议（${scan.price_fillable} 条，OpenRouter，USD/1M）`}
                  hint="⚠️ 价格直接进计费——建议价来自 OpenRouter 归一目录，非原厂官网刊例价；上传前须逐条人工核对官网价，国产人民币口径模型勿直接采用 USD 建议。贴进「全模型库」页 overlay 草稿 dry-run 后上传（superadmin）。"
                >
                  <textarea
                    className="input mono"
                    readOnly
                    rows={Math.min(14, scan.price_fillable * 9 + 1)}
                    value={scan.price_overlay_fragment}
                    spellCheck={false}
                    onFocus={(e) => e.currentTarget.select()}
                  />
                  <button
                    className="btn btn-ghost btn-sm"
                    style={{ marginTop: 6 }}
                    onClick={() => copyFragment("price", scan.price_overlay_fragment)}
                  >
                    {copiedKey === "price" ? "✓ 已复制" : "复制片段"}
                  </button>
                </Field>
              )}

              {scan.price_gap_count > 0 && (
                <p className="muted" style={{ fontSize: 12, marginTop: 10 }}>
                  共 <strong>{scan.price_gap_count}</strong> 个模型缺价。
                  {scan.price_fillable > 0 && (
                    <>
                      其中 <strong>{scan.price_fillable}</strong> 条已有 OpenRouter 建议价：可用上方片段，
                      或到「全模型库」页点「🧩 一键带入缺价建议」直接写进 overlay 草稿——但建议价非官网刊例价，
                      务必逐条核对官网后再上传。
                    </>
                  )}
                  {scan.price_gap_count > scan.price_fillable && (
                    <>
                      {" "}
                      其余 <strong>{scan.price_gap_count - scan.price_fillable}</strong>{" "}
                      条 OpenRouter 无可用报价，需人工查官网刊例价：到「全模型库」页用对应模型的「改价」按钮填写后上传（superadmin）。
                    </>
                  )}
                </p>
              )}
            </>
          )}
        </Card>
      )}

      {data && !data.configured && (
        <Empty>
          网关未配置模型源(<code>FFLOCORE_TZ_CONFIG</code>),当前为 passthrough / dummy 内核,无可用模型。
          到「添加模型」探测上游 → 合并配置 → 「设置」热重载,即可在此看到你接入的模型。
        </Empty>
      )}

      {data &&
        data.configured &&
        (models.length === 0 ? (
          <Empty>配置已加载,但未声明任何 [models.*] 模型。</Empty>
        ) : (
          <Card
            title="模型列表"
            subtitle="点击表头排序;勾选可批量删除;多 provider 模型点「排序」可调 Provider 优先级(首个为主),并可逐条「✕ 摘掉」某条线路(只影响本模型);链上有已在轮换池里的 Key 时会出现「收敛轮换链」一键摘除。Provider 列每条线路后标它取的凭证槽,`池×N` = 该槽是轮换池基槽、池内配置了 N 条成员(hover 看成员表;运行时轮到哪把取决于本次请求解析到的凭证);「原生链」可展开看 messages 原生协议走的另一条链"
            actions={
              selected.length === 0 ? null : !confirmBatch ? (
                <button
                  className="btn btn-sm"
                  style={{ color: "var(--err)" }}
                  disabled={!settings.adminToken}
                  onClick={() => {
                    setConfirmBatch(true);
                    setDelError(null);
                  }}
                >
                  删除所选 ({selected.length})
                </button>
              ) : (
                <span style={{ display: "inline-flex", gap: 6, alignItems: "center" }}>
                  <span className="muted" style={{ fontSize: 12 }}>
                    删除选中 {selected.length} 个模型?
                  </span>
                  <button
                    className="btn btn-sm"
                    style={{ color: "var(--err)" }}
                    disabled={batchBusy}
                    onClick={removeBatch}
                  >
                    {batchBusy ? <Spinner label="删除中…" /> : "确认删除"}
                  </button>
                  <button
                    className="btn btn-ghost btn-sm"
                    disabled={batchBusy}
                    onClick={() => setConfirmBatch(false)}
                  >
                    取消
                  </button>
                </span>
              )
            }
          >
            <div className="table-wrap">
              <table className="table">
                <thead>
                  <tr>
                    <th style={{ width: 32 }}>
                      <input
                        type="checkbox"
                        title="全选/取消"
                        checked={selected.length === sortedModels.length && sortedModels.length > 0}
                        onChange={(e) =>
                          setSelected(e.target.checked ? sortedModels.map((m) => m.alias) : [])
                        }
                      />
                    </th>
                    <SortTh label="别名(调用名)" col="alias" sort={sort} onSort={onSort} />
                    <SortTh label="Provider" col="provider" sort={sort} onSort={onSort} />
                    <SortTh label="Provider优先级" col="routing" sort={sort} onSort={onSort} />
                    <th>能力</th>
                    <SortTh label="上下文" col="context" sort={sort} onSort={onSort} numeric />
                    <SortTh label="官方价格 /1M" col="price" sort={sort} onSort={onSort} />
                    <th>操作</th>
                  </tr>
                </thead>
                <tbody>
                  {sortedModels.map((m) => {
                    const price = formatPricing(m.capability.pricing);
                    return (
                      <tr key={m.alias}>
                        <td>
                          <input
                            type="checkbox"
                            checked={selected.includes(m.alias)}
                            onChange={() => toggleSelect(m.alias)}
                          />
                        </td>
                        <td className="mono">
                          {m.alias}
                          {m.native_protocols && m.native_protocols.length > 0 && (
                            <span
                              style={{ marginLeft: 6 }}
                              title="该模型支持原生 messages：用 messages 协议调用时直打原生端点，不经 chat 翻译"
                            >
                              <Badge tone="ok">+ messages 原生</Badge>
                            </span>
                          )}
                        </td>
                        <td>
                          {m.providers.length === 0 ? (
                            <span className="muted">—</span>
                          ) : (
                            <div style={{ display: "flex", flexDirection: "column", gap: 2 }}>
                              {m.providers.map((p) => (
                                <ProviderLine key={p.name} p={p} creds={creds} />
                              ))}
                            </div>
                          )}
                          {/* 原生变体链：走 messages 原生协议的请求吃的是**另一条**链(基名行的 providers 只是
                              chat 那条路)。默认收起——多账号链动辄七八条,展开才看得到各自的槽与池。 */}
                          {(m.native_variants ?? []).map((v) => {
                            const open = openVariants.includes(v.alias);
                            return (
                              <div key={v.alias} style={{ marginTop: 4 }}>
                                <button
                                  className="btn btn-ghost btn-sm"
                                  style={{ fontSize: 11, padding: "0 4px" }}
                                  title={`${v.alias}：客户端用 ${v.protocol} 协议调本模型时走的独立 failover 链,与上面的 chat 链各自独立配置`}
                                  onClick={() =>
                                    setOpenVariants((s) =>
                                      s.includes(v.alias)
                                        ? s.filter((a) => a !== v.alias)
                                        : [...s, v.alias],
                                    )
                                  }
                                >
                                  {open ? "▾" : "▸"} {v.protocol} 原生链 · {v.providers.length} 条
                                </button>
                                {open && (
                                  <div
                                    style={{
                                      display: "flex",
                                      flexDirection: "column",
                                      gap: 2,
                                      marginLeft: 10,
                                    }}
                                  >
                                    {providersInRoutingOrder(v).map((p, i) => (
                                      <ProviderLine key={p.name} p={p} creds={creds} index={i + 1} />
                                    ))}
                                  </div>
                                )}
                              </div>
                            );
                          })}
                        </td>
                        <td className="mono">
                          {reorderAlias === m.alias ? (
                            <div style={{ display: "flex", flexDirection: "column", gap: 4 }}>
                              {draftRouting.map((p, i) => (
                                <span
                                  key={p}
                                  style={{ display: "inline-flex", gap: 4, alignItems: "center" }}
                                >
                                  <span className="muted" style={{ width: 18 }}>
                                    {i + 1}.
                                  </span>
                                  <span>{p}</span>
                                  {i === 0 && <Badge tone="ok">主</Badge>}
                                  <button
                                    className="btn btn-ghost btn-sm"
                                    disabled={i === 0 || savingRouting}
                                    title="上移(更优先)"
                                    onClick={() => moveRouting(i, -1)}
                                  >
                                    ↑
                                  </button>
                                  <button
                                    className="btn btn-ghost btn-sm"
                                    disabled={i === draftRouting.length - 1 || savingRouting}
                                    title="下移(更靠后)"
                                    onClick={() => moveRouting(i, 1)}
                                  >
                                    ↓
                                  </button>
                                  {/* 摘掉这一条:与「排序」的草稿语义不同——立即写配置 + 热重载(不进草稿),
                                      故单独二次确认。只作用于本模型,同名 provider 在别的模型上不受影响。 */}
                                  <button
                                    className="btn btn-ghost btn-sm"
                                    style={dropTarget === p ? { color: "var(--err)" } : undefined}
                                    disabled={draftRouting.length <= 1 || savingRouting}
                                    title={
                                      draftRouting.length <= 1
                                        ? "这是最后一条线路,摘掉等于删掉整个模型——请改用右侧「删除」"
                                        : `把 ${p} 从本模型的 failover 链摘掉(立即生效;其它模型引用同名 provider 不受影响)`
                                    }
                                    onClick={() => {
                                      if (dropTarget === p) void dropProvider(m.alias, p);
                                      else setDropTarget(p);
                                    }}
                                  >
                                    {dropTarget === p ? "确认摘掉" : "✕ 摘掉"}
                                  </button>
                                </span>
                              ))}
                            </div>
                          ) : m.routing.length > 0 ? (
                            m.routing.join(" → ")
                          ) : (
                            <span className="muted">—</span>
                          )}
                        </td>
                        <td>
                          <CapabilityChips cap={m.capability} />
                        </td>
                        <td className="num mono">{fmtCtx(m.capability.context_window)}</td>
                        <td className="mono">{price ?? <span className="muted">—</span>}</td>
                        <td>
                          {reorderAlias === m.alias ? (
                            <span
                              style={{ display: "inline-flex", gap: 6, alignItems: "center" }}
                            >
                              <button
                                className="btn btn-sm"
                                disabled={savingRouting}
                                onClick={() => saveReorder(m.alias)}
                              >
                                {savingRouting ? <Spinner label="保存中…" /> : "保存顺序"}
                              </button>
                              <button
                                className="btn btn-ghost btn-sm"
                                disabled={savingRouting}
                                onClick={() => {
                                  setReorderAlias(null);
                                  setDropTarget(null);
                                }}
                              >
                                取消
                              </button>
                            </span>
                          ) : confirmAlias === m.alias ? (
                            <span
                              style={{ display: "inline-flex", gap: 6, alignItems: "center" }}
                            >
                              <button
                                className="btn btn-sm"
                                style={{ color: "var(--err)" }}
                                disabled={deleting}
                                onClick={() => removeModel(m.alias)}
                              >
                                {deleting ? <Spinner label="删除中…" /> : "确认删除"}
                              </button>
                              <button
                                className="btn btn-ghost btn-sm"
                                disabled={deleting}
                                onClick={() => setConfirmAlias(null)}
                              >
                                取消
                              </button>
                            </span>
                          ) : (
                            <span
                              style={{ display: "inline-flex", gap: 6, alignItems: "center" }}
                            >
                              {/* 一键收敛：链上有「Key 已在轮换池里」的多余条目才出现。同一把 Key 既在池里
                                  轮换、又作独立候选挂链上 = 账号级 failover 退化成同 Key 重试,应只留基槽那条。 */}
                              {(() => {
                                const extras = pooledExtras(m);
                                if (extras.length === 0) return null;
                                const confirming = convergeAlias === m.alias;
                                return (
                                  <button
                                    className="btn btn-ghost btn-sm"
                                    style={confirming ? { color: "var(--err)" } : undefined}
                                    disabled={!settings.adminToken || savingRouting}
                                    title={
                                      `这些线路的 Key 已在轮换池里逐请求轮换,不该再作独立候选挂在链上` +
                                      `（会让账号级 failover 退化成同一把 Key 重试）：${extras.join("、")}。` +
                                      `点击摘掉它们,只留基槽那条(别家 provider 原样保留)。`
                                    }
                                    onClick={() => {
                                      if (confirming) void convergeChain(m);
                                      else {
                                        setConvergeAlias(m.alias);
                                        setRoutingError(null);
                                      }
                                    }}
                                  >
                                    {confirming
                                      ? convergeProgress ?? `确认摘掉 ${extras.length} 条`
                                      : `收敛轮换链 (${extras.length})`}
                                  </button>
                                );
                              })()}
                              {m.routing.length > 1 && (
                                <button
                                  className="btn btn-ghost btn-sm"
                                  disabled={!settings.adminToken}
                                  title="重排该模型的 provider failover 顺序(首个为主,报错/超时依次回退;热重载生效)"
                                  onClick={() => startReorder(m)}
                                >
                                  排序
                                </button>
                              )}
                              <button
                                className="btn btn-ghost btn-sm"
                                disabled={!settings.adminToken}
                                title="从配置移除该模型(热重载生效),用于排除老旧/不希望被调用的模型"
                                onClick={() => {
                                  setConfirmAlias(m.alias);
                                  setDelError(null);
                                }}
                              >
                                删除
                              </button>
                            </span>
                          )}
                        </td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
          </Card>
        ))}
    </div>
  );
}

/** 「可用模型」视图底部嵌入 Claude Desktop 3p 配置。 */
function LiveModelsWithDesktop({ settings }: { settings: Settings }) {
  const [vkey, setVkey] = useState("");
  const [aliasRefreshKey, setAliasRefreshKey] = useState(0);
  // LiveModels 自带 .view（max-width:1180px + margin:0 auto），在块级上下文中自行居中。
  // 下方接入区用独立同宽容器（不套进同一 flex 列），避免 flex 子项 auto-margin 缩窄模型列表宽度，
  // 导致接入卡片与模型列表卡片宽度不一致。
  return (
    <>
      <LiveModels settings={settings} aliasRefreshKey={aliasRefreshKey} />
      <div style={{ maxWidth: 1180, margin: "16px auto 0", display: "flex", flexDirection: "column", gap: 16 }}>
        <ClaudeDesktop3pSection settings={settings} onSaved={() => setAliasRefreshKey((k) => k + 1)} />
        <div>
          <h3 style={{ margin: "0 0 4px", fontSize: 14, fontWeight: 600, color: "var(--text)" }}>网关 vkey（Claude Code / Codex 共用）</h3>
          <input
            className="input mono"
            type="password"
            style={{ width: "100%", marginTop: 4 }}
            placeholder="sk_… 填入后下方两个卡片的配置自动填入"
            value={vkey}
            onChange={(e) => setVkey(e.target.value)}
          />
        </div>
        <div style={{ display: "grid", gridTemplateColumns: "minmax(0, 1fr) minmax(0, 1fr)", gap: 16, alignItems: "stretch" }}>
          <ClaudeCodeSection settings={settings} vkey={vkey} aliasRefreshKey={aliasRefreshKey} />
          <CodexDesktopSection settings={settings} vkey={vkey} />
        </div>
      </div>
    </>
  );
}

type Tab = "catalog" | "live" | "discover" | "credentials" | "genmedia";

/** Claude Desktop 接入：可编辑的 claude-* 别名列表，每个可选映射模型 + 1M 开关。
 *  同时服务 Claude Desktop 3p 和 Claude Code CLI（同一 URL / Key / 模型配置）。 */
const DEFAULT_CLAUDE_MAPPINGS = [
  { alias: "claude-opus-5", display_name: "Claude Opus 5", target_alias: "", context_1m: true },
  { alias: "claude-sonnet-5", display_name: "Claude Sonnet 5", target_alias: "", context_1m: true },
  { alias: "claude-fable-5", display_name: "Claude Fable 5", target_alias: "", context_1m: true },
  { alias: "claude-haiku-4-5", display_name: "Claude Haiku 4.5", target_alias: "", context_1m: true },
];

function ClaudeDesktop3pSection({ settings, onSaved }: { settings: Settings; onSaved?: () => void }) {
  const [liveModels, setLiveModels] = useState<string[]>([]);
  const [rows, setRows] = useState<ClaudeDesktop3pMapping[]>([]);
  const [busy, setBusy] = useState(false);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [saved, setSaved] = useState(false);

  const load = useCallback(
    (signal?: AbortSignal) => {
      setBusy(true);
      setError(null);
      Promise.all([getClaudeDesktopModels(settings, signal), getLiveModels(settings, signal)])
        .then(([cfg, live]) => {
          if (signal?.aborted) return;
          setLiveModels(live.models.map((m) => m.alias));
          if (cfg.mappings.length > 0) {
            setRows(cfg.mappings);
          } else {
            setRows(DEFAULT_CLAUDE_MAPPINGS.map((d) => ({ ...d })));
          }
        })
        .catch((e: unknown) => {
          if (signal?.aborted) return;
          setError(e instanceof Error ? e.message : String(e));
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

  function updateRow(idx: number, patch: Partial<ClaudeDesktop3pMapping>) {
    setRows((cur) => cur.map((r, i) => (i === idx ? { ...r, ...patch } : r)));
    setSaved(false);
  }

  function addRow() {
    setRows((cur) => [...cur, { alias: "", display_name: "", target_alias: "", context_1m: true }]);
    setSaved(false);
  }

  function removeRow(idx: number) {
    setRows((cur) => cur.filter((_, i) => i !== idx));
    setSaved(false);
  }

  async function handleSave() {
    setSaving(true);
    setError(null);
    setSaved(false);
    try {
      const mappings = rows.filter((r) => r.alias && r.target_alias);
      await updateClaudeDesktopModels(settings, { mappings });
      setSaved(true);
      onSaved?.();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setSaving(false);
    }
  }

  if (!settings.adminToken) return null;

  return (
    <Card
      title="Claude Desktop 接入"
      subtitle="为 Claude Desktop / Claude Code CLI 3p 模式生成模型别名。同一 URL、同一 Key、同一模型配置。"
    >
      {error && <ErrorBox>{error}</ErrorBox>}

      <div className="table-wrap">
        <table className="table">
          <thead>
            <tr>
              <th>Claude 模型名</th>
              <th>显示名</th>
              <th>实际请求模型</th>
              <th title="由模型上下文窗口自动判定（≥1M 即注入 beta），非手动开关">1M 上下文 (自动)</th>
              <th style={{ width: 48 }}></th>
            </tr>
          </thead>
          <tbody>
            {rows.map((row, idx) => (
              <tr key={idx}>
                <td>
                  <input
                    className="input mono"
                    style={{ width: "100%" }}
                    placeholder="claude-opus-5"
                    value={row.alias}
                    onChange={(e) => updateRow(idx, { alias: e.target.value })}
                  />
                </td>
                <td>
                  <input
                    className="input"
                    style={{ width: "100%" }}
                    placeholder="Claude Opus 4.8"
                    value={row.display_name}
                    onChange={(e) => updateRow(idx, { display_name: e.target.value })}
                  />
                </td>
                <td>
                  <select
                    className="input mono"
                    style={{ width: "100%" }}
                    value={row.target_alias}
                    onChange={(e) => updateRow(idx, { target_alias: e.target.value })}
                  >
                    <option value="">— 禁用 —</option>
                    {liveModels.map((a) => (
                      <option key={a} value={a}>{a}</option>
                    ))}
                  </select>
                </td>
                <td
                  style={{ textAlign: "center" }}
                  title="由 resolver 解析的上下文窗口自动判定（≥1M 注入 context-1m beta），不可手动设置"
                >
                  {row.context_1m ? "✓" : "—"}
                </td>
                <td>
                  <button
                    className="btn btn-ghost btn-sm"
                    style={{ color: "var(--err)" }}
                    title="删除此行"
                    onClick={() => removeRow(idx)}
                  >
                    ✕
                  </button>
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>

      <div style={{ display: "flex", gap: 10, alignItems: "center", marginTop: 10 }}>
        <button className="btn btn-ghost btn-sm" onClick={addRow}>
          + 添加模型
        </button>
        <div style={{ flex: 1 }} />
        <button className="btn btn-sm" disabled={saving} onClick={handleSave}>
          {saving ? <Spinner label="保存中…" /> : "保存配置"}
        </button>
        {saved && <Badge tone="ok">已保存并热重载</Badge>}
        <button className="btn btn-ghost btn-sm" onClick={() => load()} disabled={busy}>
          ↻ 刷新
        </button>
      </div>
      <p className="muted" style={{ fontSize: 11, marginTop: 6 }}>
        API URL: <code>{settings.baseUrl || "http://127.0.0.1:9999"}</code> ·
        Claude Desktop 3p / Claude Code CLI 填此 URL + 网关 Key，Model 选上方配置的 Claude 模型名即可。
        1M 上下文：网关按模型实际上下文窗口（≥1M）自动注入 <code>context-1m-2025-08-07</code> beta header，无需手动勾选；此列为只读展示，保存后刷新即反映真实判定。
      </p>
    </Card>
  );
}

/** Claude Code 接入：生成 ~/.claude/settings.json env 块，一键导入或复制。
 *  真实模型名从「Claude Desktop 接入」已保存的映射读取（如 glm-5.2[1M]）。 */
function ClaudeCodeSection({ settings, vkey, aliasRefreshKey }: { settings: Settings; vkey: string; aliasRefreshKey: number }) {
  const [copied, setCopied] = useState(false);
  const [saving, setSaving] = useState(false);
  const [written, setWritten] = useState(false);
  const [backedUp, setBackedUp] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [mappings, setMappings] = useState<ClaudeDesktop3pMapping[]>([]);
  const [scriptPath, setScriptPath] = useState<string | null>(null);

  const load = useCallback(
    (signal?: AbortSignal) => {
      if (!settings.adminToken) return;
      getClaudeDesktopModels(settings, signal)
        .then((cfg) => {
          if (signal?.aborted) return;
          if (cfg.mappings.length > 0) setMappings(cfg.mappings);
        })
        .catch(() => { /* 忽略 */ });
    },
    [settings],
  );

  useEffect(() => {
    const ctrl = new AbortController();
    load(ctrl.signal);
    return () => ctrl.abort();
  }, [load, aliasRefreshKey]);

  // MODEL 系列必须填 **Claude 别名**（alias），绝不填裸上游名（target_alias）：
  // CLI 在发请求前本地校验模型 ID，裸名（如 glm-5.3-flash）直接报 unrecognized_model，
  // 请求根本到不了网关；网关侧按 alias 路由（3p 映射 + providers TOML），alias 进、裸名出。
  // 绝不拼 [1M] 后缀：[1M] 仅 UI 展示用，拼进模型名会被网关当字面模型名查表、查不到而路由失败；
  // 1M 上下文改由下方 env 的 CLAUDE_CODE_MAX_CONTEXT_TOKENS + DISABLE_COMPACT 表达。
  function resolveModel(keyword: string, fallback: string): string {
    const m = mappings.find((r) => r.alias.includes(keyword));
    return m?.alias || fallback;
  }
  function resolveName(keyword: string, fallback: string): string {
    const m = mappings.find((r) => r.alias.includes(keyword));
    return m?.alias || fallback;
  }

  // 兜底值须是**网关活配置里现存的 Claude 别名**（与下方 NAME 兜底一一对应）：
  // 无保存映射时生成的客户端配置会直接点名它们。MODEL 系列填裸上游名或已下架名，
  // CLI 在发请求前就报 unrecognized_model（请求到不了网关），或网关查表不到而路由失败。
  const sonnetModel = resolveModel("sonnet", "claude-sonnet-5");
  const opusModel = resolveModel("opus", "claude-opus-5");
  const haikuModel = resolveModel("haiku", "claude-haiku-4-5");
  const fableModel = resolveModel("fable", "claude-fable-5");
  const sonnetName = resolveName("sonnet", "claude-sonnet-5");
  const opusName = resolveName("opus", "claude-opus-5");
  const haikuName = resolveName("haiku", "claude-haiku-4-5");
  const fableName = resolveName("fable", "claude-fable-5");

  const baseUrl = getExternalUrl(settings);

  // 选中的 4 个模型里若有 1M 档，注入客户端侧上下文窗口开关。
  // CLAUDE_CODE_MAX_CONTEXT_TOKENS 必须搭配 DISABLE_COMPACT 才生效（官方：缺后者则空转）。
  // 值用官方 1M 配方常量 1_000_000：claude-desktop mapping 只回派生布尔 context_1m
  //（见后端 ClaudeDesktop3pMapping），不带逐模型窗口数值，故不臆造数据源、直接用配方值。
  const picked = ["sonnet", "opus", "haiku", "fable"]
    .map((k) => mappings.find((r) => r.alias.includes(k)))
    .filter((m): m is ClaudeDesktop3pMapping => !!m && !!m.target_alias);
  const has1m = picked.some((m) => m.context_1m);
  const maxCtx = 1_000_000;
  const contextEnv: Record<string, string> = has1m
    ? { CLAUDE_CODE_MAX_CONTEXT_TOKENS: String(maxCtx), DISABLE_COMPACT: "1" }
    : {};

  // env 块单一来源：预览、复制、分发脚本共用。vkey 用占位时仅供预览，下载脚本要求真 vkey。
  const envObj: Record<string, string> = {
    ANTHROPIC_BASE_URL: baseUrl,
    ANTHROPIC_AUTH_TOKEN: vkey || "<你的 vkey>",
    ANTHROPIC_MODEL: sonnetModel,
    ANTHROPIC_DEFAULT_SONNET_MODEL: sonnetModel,
    ANTHROPIC_DEFAULT_OPUS_MODEL: opusModel,
    ANTHROPIC_DEFAULT_HAIKU_MODEL: haikuModel,
    ANTHROPIC_DEFAULT_FABLE_MODEL: fableModel,
    ANTHROPIC_DEFAULT_SONNET_MODEL_NAME: sonnetName,
    ANTHROPIC_DEFAULT_OPUS_MODEL_NAME: opusName,
    ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME: haikuName,
    ANTHROPIC_DEFAULT_FABLE_MODEL_NAME: fableName,
    ...contextEnv,
    CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS: "1",
    ENABLE_TOOL_SEARCH: "true",
  };
  const previewJson = JSON.stringify({ env: envObj }, null, 2);

  // 分发安装包（首选）：zip 内脚本带执行位，用户解压后双击即合并写 ~/.claude/settings.json + 启动。
  const handleDownloadScript = (kind: "code" | "desktop") => {
    if (!vkey) return;
    const script = buildClaudeScript({ kind, env: envObj });
    const { filename, blob } = packSetupZip({
      baseName: kind === "desktop" ? "claude-desktop-fflocore-setup" : "claude-code-fflocore-setup",
      appLabel: kind === "desktop" ? "Claude Desktop" : "Claude Code",
      script,
    });
    downloadBlobFile(filename, blob);
  };

  async function handleApply() {
    setSaving(true);
    setError(null);
    try {
      const resp = await putClaudeCodeConfig(settings, {
        apiKey: vkey || undefined,
        sonnetModel,
        opusModel,
        haikuModel,
        fableModel,
        sonnetName: sonnetName,
        opusName: opusName,
        haikuName: haikuName,
        fableName: fableName,
        maxContextTokens: has1m ? maxCtx : undefined,
      });
      setWritten(true);
      setBackedUp(resp.backed_up);
      setScriptPath(resp.script_path ?? null);
      setTimeout(() => setWritten(false), 3000);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setSaving(false);
    }
  }

  const handleCopy = async () => {
    try {
      await navigator.clipboard.writeText(previewJson);
      setCopied(true);
      setTimeout(() => setCopied(false), 2000);
    } catch { /* clipboard fail */ }
  };

  if (!settings.adminToken) return null;

  return (
    <Card
      title="Claude Code / Claude Desktop 接入"
      subtitle="首选：下载安装包(zip)发给用户，解压后双击即自动写 ~/.claude/settings.json + 启动；两者共享同一份 ccswitch 风格 env 配置"
    >
      <div style={{ display: "flex", flexDirection: "column", height: "100%" }}>
        {error && <ErrorBox>{error}</ErrorBox>}
        <pre
          className="mono"
          style={{
            background: "var(--bg2)",
            padding: 12,
            borderRadius: 6,
            fontSize: 11,
            lineHeight: 1.5,
            whiteSpace: "pre-wrap",
            overflowWrap: "anywhere",
            border: "1px solid var(--border)",
            flex: 1,
            minHeight: 0,
            overflowY: "auto",
          }}
        >
          {previewJson}
        </pre>

        {/* 首选：下载安装包（Claude Code / Claude Desktop 各一份；vkey 内嵌，解压后双击）。 */}
        <div style={{ display: "flex", gap: 10, alignItems: "center", marginTop: 10, flexWrap: "wrap" }}>
          <button
            className="btn btn-sm btn-primary"
            onClick={() => handleDownloadScript("code")}
            disabled={!vkey}
            title={!vkey ? "先填入该用户的 vkey（会内嵌进脚本）" : "下载 Claude Code 安装包（解压后双击）"}
          >
            ⬇ Claude Code 安装包
          </button>
          <button
            className="btn btn-sm btn-primary"
            onClick={() => handleDownloadScript("desktop")}
            disabled={!vkey}
            title={!vkey ? "先填入该用户的 vkey（会内嵌进脚本）" : "下载 Claude Desktop 安装包（解压后双击）"}
          >
            ⬇ Claude Desktop 安装包
          </button>
        </div>
        <p className="muted" style={{ fontSize: 11, margin: "6px 0 0" }}>
          经微信等传给用户，解压后<strong>双击即可</strong>；浏览器/飞书下载的首次双击若被拦，
          到 系统设置→隐私与安全性 点「仍要打开」（包内附说明，终端 bash 方式也仍可用）。
        </p>

        {/* 次选：仅当网关与本机同机时，直接写本机 ~/.claude。 */}
        <div style={{ display: "flex", gap: 10, alignItems: "center", marginTop: 8, flexWrap: "wrap" }}>
          <button className="btn btn-ghost btn-sm" onClick={handleApply} disabled={saving || !vkey} title={!vkey ? "先填入该用户的 vkey（空 vkey 会被服务端拒绝，避免落下占位）" : "写入本机 ~/.claude/settings.json"}>
            {saving ? <Spinner label="写入中…" /> : "导入到本机 ~/.claude/（仅网关同机）"}
          </button>
          <button className="btn btn-ghost btn-sm" onClick={handleCopy}>
            {copied ? "已复制 ✓" : "复制配置"}
          </button>
          {written && <Badge tone="ok">已写入{backedUp ? "（原文件已备份）" : ""}</Badge>}
        </div>

        {scriptPath && (
          <div
            style={{
              marginTop: 10,
              padding: "8px 12px",
              background: "var(--ok-soft)",
              border: "1px solid var(--ok-line)",
              color: "var(--ok)",
              borderRadius: 6,
              fontSize: 12,
            }}
          >
            ✓ 已在桌面生成启动器 <span className="mono">{scriptPath}</span>
            —— 双击即打开 Claude.app（路由配置已写入 <code>~/.claude/settings.json</code>）。
          </div>
        )}
      </div>
    </Card>
  );
}

/** Codex 第三方接入：选定模型后一键写入 `~/.codex/config.toml`。 */
function CodexDesktopSection({ settings, vkey }: { settings: Settings; vkey: string }) {
  const [liveModels, setLiveModels] = useState<string[]>([]);
  const [modelCtxMap, setModelCtxMap] = useState<Map<string, number>>(new Map());
  const [selectedModel, setSelectedModel] = useState("");
  const [busy, setBusy] = useState(false);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [copied, setCopied] = useState<"" | "config" | "profile" | "cmd">("");
  const [written, setWritten] = useState(false);
  const [backedUp, setBackedUp] = useState(false);
  const [scriptPath, setScriptPath] = useState<string | null>(null);

  const load = useCallback(
    (signal?: AbortSignal) => {
      if (!settings.adminToken) return;
      setBusy(true);
      setError(null);
      Promise.all([getLiveModels(settings, signal), getModels(settings, signal)])
        .then(([live, catalog]) => {
          if (signal?.aborted) return;
          const aliases = live.models.map((m) => m.alias);
          setLiveModels(aliases);
          if (aliases.length > 0) setSelectedModel(aliases[0]);
          const ctxMap = new Map<string, number>();
          for (const m of catalog.models) {
            const ctx = m.capability?.context_window;
            if (ctx && ctx > 0) ctxMap.set(m.alias, ctx);
          }
          setModelCtxMap(ctxMap);
        })
        .catch((e: unknown) => {
          if (signal?.aborted) return;
          setError(e instanceof Error ? e.message : String(e));
        })
        .finally(() => {
          if (!signal?.aborted) setBusy(false);
        });
      getCodexConfig(settings, signal)
        .then((cfg) => {
          if (signal?.aborted) return;
          setBackedUp(cfg.backed_up);
          // 主配置顶层 model 现固定 gpt-5.5（官方默认），不能当作接入模型选中；
          // 下拉回填用 fflocore profile 的 model（fflocore.config.toml）。
          if (cfg.profile_model) setSelectedModel(cfg.profile_model);
        })
        .catch(() => { /* 忽略 */ });
    },
    [settings],
  );

  useEffect(() => {
    const ctrl = new AbortController();
    load(ctrl.signal);
    return () => ctrl.abort();
  }, [load]);

  const baseUrl = getExternalUrl(settings);
  const codexBaseUrl = `${baseUrl}/v1`;
  const ctxWindow = modelCtxMap.get(selectedModel);
  // fflocore profile 顶层 model_context_window 才是 Codex 真正读取的窗口字段；provider 块的 context_window 不被
  // Codex 识别（默认忽略、--strict-config 下报错）。主配置保持官方默认，不写 fflocore 模型窗口。
  const ctxLine = ctxWindow ? `\nmodel_context_window = ${ctxWindow}` : "";
  // ① 主配置：Codex.app 默认官方 OpenAI + gpt-5.5，保留登录态；fflocore 作为额外 custom provider 并存，
  //    凭据明文写入 experimental_bearer_token（FFLOCore私有化部署，明文落盘风险可接受；换来配置不受
  //    「GUI 不继承 shell env」影响、重启不失效）。
  //    requires_openai_auth=false：显式关掉 OpenAI 密钥前缀校验，否则网关 vkey 会被拒。
  const previewToml = `approval_policy = "never"
sandbox_mode = "danger-full-access"
model_provider = "openai"
model = "gpt-5.5"
disable_response_storage = true

[features]
default_mode_request_user_input = true

[model_providers.custom]
name = "fflocore"
base_url = "${codexBaseUrl}"
wire_api = "responses"
experimental_bearer_token = "${vkey || "<你的 vkey>"}"
requires_openai_auth = false`;
  // ② fflocore profile：`codex --profile fflocore` 时叠加覆盖主配置，把 provider 切到 custom(fflocore)、
  //    模型和窗口设为页面选定的接入模型；其余设置继承主配置。
  const profileToml = `model_provider = "custom"
model = "${selectedModel || "<模型名>"}"${ctxLine}`;

  async function handleApply() {
    if (!selectedModel) return;
    setSaving(true);
    setError(null);
    try {
      const resp = await putCodexConfig(settings, selectedModel, vkey || undefined, ctxWindow);
      setWritten(true);
      setBackedUp(resp.backed_up);
      setScriptPath(resp.script_path ?? null);
      setTimeout(() => setWritten(false), 3000);
    } catch (e: unknown) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setSaving(false);
    }
  }

  const handleCopy = async (which: "config" | "profile" | "cmd", text: string) => {
    try {
      await navigator.clipboard.writeText(text);
      setCopied(which);
      setTimeout(() => setCopied(""), 2000);
    } catch { /* clipboard fail */ }
  };

  // 分发安装包（首选）：zip 内脚本带执行位，用户解压后双击即完成配置 + 启动。
  const handleDownloadScript = () => {
    if (!selectedModel || !vkey) return;
    const script = buildCodexScript({ baseUrl, vkey, model: selectedModel, contextWindow: ctxWindow });
    // 文件名带模型名：避免多次下载同名文件、误跑到旧模型的脚本（别名里的 / 等转为 -）。
    const safe = selectedModel.replace(/[^a-zA-Z0-9._-]/g, "-");
    const { filename, blob } = packSetupZip({
      baseName: `codex-fflocore-${safe}-setup`,
      appLabel: "Codex",
      script,
    });
    downloadBlobFile(filename, blob);
  };

  if (!settings.adminToken) return null;

  const preStyle: CSSProperties = {
    background: "var(--bg2)",
    padding: 12,
    borderRadius: 6,
    fontSize: 11,
    lineHeight: 1.5,
    whiteSpace: "pre-wrap",
    overflowWrap: "anywhere",
    maxHeight: 220,
    overflowY: "auto",
    border: "1px solid var(--border)",
  };

  return (
    <Card
      title="Codex 第三方接入"
      subtitle="首选：下载安装包(zip)发给用户，解压后双击即自动配置；Codex.app 保持官方默认，CLI 用 fflocore profile"
    >
      {error && <ErrorBox>{error}</ErrorBox>}

      <div style={{ marginBottom: 12 }}>
        <label className="muted" style={{ fontSize: 12 }}>
          fflocore 接入模型（写入 <code>--profile fflocore</code>）
        </label>
        <select
          className="input mono"
          style={{ width: "100%", marginTop: 4 }}
          value={selectedModel}
          disabled={busy}
          onChange={(e) => setSelectedModel(e.target.value)}
        >
          {liveModels.length === 0 && (
            <option value="">{busy ? "加载中…" : "无可用模型"}</option>
          )}
          {liveModels.map((a) => (
            <option key={a} value={a}>{a}</option>
          ))}
        </select>
        <p className="muted" style={{ fontSize: 11, margin: "6px 0 0" }}>
          配置后 Codex.app 仍走官方账号与 <code>gpt-5.5</code>；需要经FFLOCore调用此模型时使用
          <code>codex --profile fflocore</code>。
        </p>
      </div>

      <label className="muted" style={{ fontSize: 12 }}>① ~/.codex/config.toml</label>
      <pre className="mono" style={preStyle}>
        {previewToml}
      </pre>

      <label className="muted" style={{ fontSize: 12, marginTop: 8, display: "block" }}>
        ② ~/.codex/fflocore.config.toml（profile）
      </label>
      <pre className="mono" style={{ ...preStyle, maxHeight: 80 }}>
        {profileToml}
      </pre>

      <p className="muted" style={{ fontSize: 11, margin: "8px 0 0" }}>
        vkey 已明文写进上面的 config.toml，填了 vkey 后一键导入会在<strong>桌面</strong>生成
        <code>codex-fflocore.command</code>——双击它即<strong>打开 Codex.app</strong>，无需额外注入凭据。
      </p>

      {/* 首选：下载安装包（在用户机器上配置 + 启动，vkey 内嵌，解压后双击）。 */}
      <div style={{ display: "flex", gap: 10, alignItems: "center", marginTop: 10, flexWrap: "wrap" }}>
        <button
          className="btn btn-sm btn-primary"
          onClick={handleDownloadScript}
          disabled={!selectedModel || !vkey}
          title={!vkey ? "先在上方填入该用户的 vkey（会内嵌进脚本）" : "下载配置+启动一体安装包（解压后双击），发给用户"}
        >
          ⬇ 下载安装包（发给用户）
        </button>
      </div>
      <p className="muted" style={{ fontSize: 11, margin: "6px 0 0" }}>
        经微信等传给用户，解压后<strong>双击即可</strong>；浏览器/飞书下载的首次双击若被拦，
        到 系统设置→隐私与安全性 点「仍要打开」（包内附说明，终端 bash 方式也仍可用）。
      </p>

      {/* 次选：仅当网关与本机同机时，直接写本机 ~/.codex。 */}
      <div style={{ display: "flex", gap: 10, alignItems: "center", marginTop: 8, flexWrap: "wrap" }}>
        <button className="btn btn-ghost btn-sm" onClick={handleApply} disabled={saving || !selectedModel}>
          {saving ? <Spinner label="写入中…" /> : "导入到本机 ~/.codex/（仅网关同机）"}
        </button>
        <button className="btn btn-ghost btn-sm" onClick={() => handleCopy("config", previewToml)}>
          {copied === "config" ? "已复制 ✓" : "复制配置"}
        </button>
        {written && <Badge tone="ok">已写入两文件{backedUp ? "（原 config 已备份）" : ""}</Badge>}
      </div>

      {scriptPath && (
        <div
          style={{
            marginTop: 10,
            padding: "8px 12px",
            background: "var(--ok-soft)",
            border: "1px solid var(--ok-line)",
            color: "var(--ok)",
            borderRadius: 6,
            fontSize: 12,
          }}
        >
          ✓ 已在桌面生成启动器 <span className="mono">{scriptPath}</span>
          —— 双击运行即打开 Codex.app（凭据已在 config.toml 里，无需额外注入）。
        </div>
      )}
    </Card>
  );
}

/** 模型与供应商:已接入 + 添加模型 + APIKEY修改(供应商上游凭证) + 全模型库。
 *  `identity` 仅透传给「生成模型」tab(GenMediaView)按能力门控热改入口(#203 P2-3)。 */
export function ModelsView({
  settings,
  identity,
  role,
}: {
  settings: Settings;
  identity: Identity | null;
  role: Role;
}) {
  const [tab, setTab] = useState<Tab>("live");
  return (
    <>
      <div className="chips" style={{ padding: "2px 0 10px" }}>
        <button
          className={`chip-btn ${tab === "discover" ? "is-active" : ""}`}
          onClick={() => setTab("discover")}
        >
          添加LLM模型
        </button>
        <button
          className={`chip-btn ${tab === "genmedia" ? "is-active" : ""}`}
          onClick={() => setTab("genmedia")}
        >
          添加音视频模型
        </button>
        <button
          className={`chip-btn ${tab === "live" ? "is-active" : ""}`}
          onClick={() => setTab("live")}
        >
          可用模型
        </button>
        <button
          className={`chip-btn ${tab === "credentials" ? "is-active" : ""}`}
          onClick={() => setTab("credentials")}
        >
          APIKEY修改
        </button>
        <button
          className={`chip-btn ${tab === "catalog" ? "is-active" : ""}`}
          style={{ marginLeft: "auto" }}
          onClick={() => setTab("catalog")}
        >
          全模型库
        </button>
      </div>
      {tab === "live" && <LiveModelsWithDesktop settings={settings} />}
      {tab === "discover" && <DiscoveryWizard settings={settings} />}
      {tab === "credentials" && <CredentialsView settings={settings} />}
      {tab === "genmedia" && <GenMediaView settings={settings} identity={identity} />}
      {tab === "catalog" && <ModelCatalog settings={settings} role={role} />}
    </>
  );
}
