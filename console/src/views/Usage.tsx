import { Fragment, useEffect, useState, type ReactNode } from "react";
import { getCost, getLogs, getOrgs, getTenantTree, getUsage } from "../api/client";
import type { Settings } from "../api/settings";
import type {
  CostBucketEntry,
  CostDimension,
  CostResponse,
  InferenceLogEntry,
  LogsResponse,
  TenantOrgInfo,
  TenantTreeResponse,
  UsageFilters,
  UsageResponse,
  UsageSeriesEntry,
  UsageSummaryBody,
} from "../api/types";
import { Badge, Card, Combobox, Empty, ErrorBox, Field, Spinner } from "../components/ui";
import { buildVkeyLabels } from "../lib/format";

/** 币种符号（账本目前只 usd/cny;未知币种回退原串前缀）。 */
function currencySymbol(currency: string | null | undefined): string {
  switch (currency) {
    case "cny":
      return "¥";
    case "usd":
      return "$";
    default:
      return currency ? `${currency} ` : "";
  }
}

function fmtInt(n: number): string {
  return Number.isFinite(n) ? Math.round(n).toLocaleString("en-US") : "—";
}

/** 成本金额：按币种符号 + 4 位小数（token 单价极小,保留精度）。 */
function fmtCost(currency: string | null, amount: number | null): string {
  if (amount == null) return "—";
  return `${currencySymbol(currency)}${amount.toFixed(4)}`;
}

/** 价源(price_provenance)→中文展示名（仅平台账户可见,见 LogsTable）：
 *  · native_official  → 官网价格（国产原厂官网刊例价）
 *  · seed_models_dev / seed_lite_llm → 公开数据价格（无官网人民币价时取 models.dev / LiteLLM 公开数据,USD）
 *  · closed_loop_probe → 实测校准价（最小闭环实调确认的计费口径）
 *  · 其它/null → 缺价 */
function priceSourceLabel(prov: string): string {
  switch (prov) {
    case "native_official":
      return "官网价格";
    case "seed_models_dev":
    case "seed_lite_llm":
      return "公开数据价格";
    case "closed_loop_probe":
      return "实测校准价";
    default:
      return "缺价";
  }
}

// 模型名 → 厂商展示名（兜底用）。供应商列在「多 key 轮转」时网关归因不到具体 key（provider=NULL），
// 此映射按模型名推断厂商作展示兜底,避免一律 unknown。规则自上而下首个命中即用;推断不出则回退 unknown。
// 新增厂商/模型时在此扩列。
const VENDOR_RULES: { test: RegExp; vendor: string }[] = [
  { test: /(^|\/)mimo|xiaomi/i, vendor: "小米 MiMo" },
  { test: /minimax/i, vendor: "MiniMax" },
  { test: /deepseek/i, vendor: "DeepSeek" },
  { test: /qwen|qwq|tongyi/i, vendor: "通义千问(阿里)" },
  { test: /glm|zhipu|chatglm/i, vendor: "智谱 GLM" },
  { test: /moonshot|kimi/i, vendor: "月之暗面 Kimi" },
  { test: /doubao/i, vendor: "豆包(字节)" },
  { test: /ernie|wenxin/i, vendor: "文心(百度)" },
  { test: /(^|\/)step-/i, vendor: "阶跃星辰" },
  { test: /baichuan/i, vendor: "百川" },
  { test: /(^|\/)yi-|yi-lightning/i, vendor: "零一万物" },
  { test: /spark|generalv/i, vendor: "讯飞星火" },
  { test: /sensenova|sensechat/i, vendor: "商汤" },
  { test: /nemotron/i, vendor: "NVIDIA" },
  { test: /(^|\/)gpt|openai/i, vendor: "OpenAI" },
  { test: /claude|anthropic/i, vendor: "Anthropic" },
  { test: /gemini|gemma/i, vendor: "Google" },
  { test: /mistral|mixtral|magistral/i, vendor: "Mistral" },
  { test: /grok/i, vendor: "xAI" },
  { test: /llama/i, vendor: "Meta Llama" },
];

function vendorForModel(model: string): string | null {
  for (const r of VENDOR_RULES) if (r.test.test(model)) return r.vendor;
  return null;
}

/** 供应商 provider 键（账本 served_by 归因键，如 `mimo`/`xyminimax`/`nvidia`）→ 厂商展示名：复用模型→
 *  厂商规则（provider 键多含厂商名），补 provider 专属键；命中不了回退原键（已是清晰厂商名 / 历史
 *  `unknown` 桶）。后端同厂多 key 归因后（[`mimo`]），供应商维成本归因/明细据此显示「小米 MiMo」而非生硬键。 */
function providerVendorName(provider: string): string {
  const v = vendorForModel(provider);
  if (v) return v;
  if (/^nvidia/i.test(provider)) return "NVIDIA";
  return provider;
}

/** 供应商列展示：有归因 provider → 映射成厂商展示名（`mimo`→「小米 MiMo」；映射不出原样）；provider 为空
 *  （历史多 key 轮转未归因行）→ 按模型名推断厂商兜底（muted + title 标注是推断值），推断不出才 unknown。 */
function providerCell(provider: string | null | undefined, model: string): ReactNode {
  if (provider) {
    const vendor = providerVendorName(provider);
    return vendor === provider ? provider : <span title={`供应商键 ${provider}`}>{vendor}</span>;
  }
  const vendor = vendorForModel(model);
  return vendor ? (
    <span className="muted" title="按模型推断的厂商(多 key 轮转,网关未记录具体服务 key)">
      {vendor}
    </span>
  ) : (
    <span className="muted">unknown</span>
  );
}

/** RFC3339 → 本地 `MM-DD HH:mm:ss`;解析失败回退原串。 */
function fmtAt(iso: string): string {
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso;
  const p = (n: number) => String(n).padStart(2, "0");
  return `${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}:${p(
    d.getSeconds(),
  )}`;
}

/** datetime-local 选值(本地无 tz)→ RFC3339(UTC,带 Z)。空/非法 → undefined。后端按 RFC3339 解析。 */
function localToRfc3339(local: string): string | undefined {
  const t = local.trim();
  if (!t) return undefined;
  const d = new Date(t);
  if (Number.isNaN(d.getTime())) return undefined;
  return d.toISOString();
}

type Bucket = "hour" | "day";
type ChartMode = "grouped" | "aggregate";

const COST_DIMENSIONS: { key: CostDimension; label: string }[] = [
  { key: "model", label: "模型" },
  { key: "provider", label: "供应商" },
  { key: "app", label: "项目(project)" },
  { key: "team", label: "部门(team)" },
  { key: "vkey", label: "密钥(vkey)" },
];

// ───────────────────────── 跨组织聚合（汇总模式 / 合并面板用）─────────────────────────

/** 合并多组织的概览 KPI（token/请求相加；成本按币种分桶相加,绝不跨币种）。 */
function mergeSummary(rs: UsageResponse[]): UsageSummaryBody {
  const acc: UsageSummaryBody = {
    requests: 0,
    input_tokens: 0,
    output_tokens: 0,
    reasoning_tokens: 0,
    cached_tokens: 0,
    cache_write_tokens: 0,
    unpriced_requests: 0,
    cost_by_currency: [],
  };
  const cur = new Map<string, { currency: UsageSummaryBody["cost_by_currency"][number]["currency"]; total_cost: number; requests: number }>();
  for (const r of rs) {
    const s = r.summary;
    acc.requests += s.requests;
    acc.input_tokens += s.input_tokens;
    acc.output_tokens += s.output_tokens;
    acc.reasoning_tokens += s.reasoning_tokens;
    acc.cached_tokens += s.cached_tokens;
    acc.cache_write_tokens += s.cache_write_tokens;
    acc.unpriced_requests += s.unpriced_requests;
    for (const c of s.cost_by_currency) {
      const e = cur.get(c.currency) ?? { currency: c.currency, total_cost: 0, requests: 0 };
      e.total_cost += c.total_cost;
      e.requests += c.requests;
      cur.set(c.currency, e);
    }
  }
  acc.cost_by_currency = [...cur.values()];
  return acc;
}

/** 合并多组织的时序（同一桶起点相加）。 */
function mergeSeries(rs: UsageResponse[]): UsageSeriesEntry[] {
  const m = new Map<string, UsageSeriesEntry>();
  for (const r of rs) {
    for (const p of r.series) {
      const e = m.get(p.bucket) ?? {
        bucket: p.bucket,
        requests: 0,
        input_tokens: 0,
        output_tokens: 0,
      };
      e.requests += p.requests;
      e.input_tokens += p.input_tokens;
      e.output_tokens += p.output_tokens;
      m.set(p.bucket, e);
    }
  }
  return [...m.values()].sort((a, b) => a.bucket.localeCompare(b.bucket));
}

/** 合并多组织的成本归因桶（同 维度取值×币种 相加；缺价桶 total_cost 保持 null）。 */
function mergeCost(rs: CostResponse[]): CostBucketEntry[] {
  const m = new Map<string, CostBucketEntry>();
  for (const r of rs) {
    for (const b of r.buckets) {
      const k = `${b.key}\u0000${b.currency ?? ""}`;
      const e =
        m.get(k) ??
        ({
          key: b.key,
          currency: b.currency,
          total_cost: null,
          total_input: 0,
          total_output: 0,
          requests: 0,
        } as CostBucketEntry);
      if (b.total_cost != null) e.total_cost = (e.total_cost ?? 0) + b.total_cost;
      e.total_input += b.total_input;
      e.total_output += b.total_output;
      e.requests += b.requests;
      m.set(k, e);
    }
  }
  return [...m.values()].sort((a, b) => (b.total_cost ?? -1) - (a.total_cost ?? -1));
}

/** KPI 板:用量概览(token/请求合计 + 缺价 + 按币种成本)。 */
function UsageKpis({ summary: s }: { summary: UsageSummaryBody }) {
  return (
    <div className="grid grid-4">
      <div className="kpi">
        <div className="kpi-label">总请求</div>
        <div className="kpi-num">{fmtInt(s.requests)}</div>
        <p className="stat-target" style={{ marginTop: 6 }}>
          含缺价 {fmtInt(s.unpriced_requests)} 条
        </p>
      </div>
      <div className="kpi">
        <div className="kpi-label">输入 token</div>
        <div className="kpi-num">{fmtInt(s.input_tokens)}</div>
        <p className="stat-target" style={{ marginTop: 6 }}>
          缓存读 {fmtInt(s.cached_tokens)} · 写 {fmtInt(s.cache_write_tokens)}
        </p>
      </div>
      <div className="kpi">
        <div className="kpi-label">输出 token</div>
        <div className="kpi-num">{fmtInt(s.output_tokens)}</div>
      </div>
      <div className="kpi">
        <div className="kpi-label">成本(按币种)</div>
        {s.cost_by_currency.length === 0 ? (
          <div className="kpi-num">—</div>
        ) : (
          s.cost_by_currency.map((c) => (
            <div className="kpi-num" key={c.currency} style={{ fontSize: 22 }}>
              {currencySymbol(c.currency)}
              {c.total_cost.toFixed(2)}
            </div>
          ))
        )}
        <p className="stat-target" style={{ marginTop: 6 }}>
          缺价行不计入(不超收)
        </p>
      </div>
    </div>
  );
}

/** 时序趋势:逐桶请求量自绘柱状(避免引图表库;成本不入时序,趋势看量)。 */
function UsageTrend({ series, bucket }: { series: UsageSeriesEntry[]; bucket: string }) {
  if (series.length === 0) return <Empty>当前过滤条件下无时序数据。</Empty>;
  const max = Math.max(...series.map((p) => p.requests), 1);
  return (
    <div>
      <div className="bars" title="单位请求量">
        {series.map((p) => (
          <div
            key={p.bucket}
            className="b"
            style={{ height: `${Math.max(2, (p.requests / max) * 100)}%` }}
            title={`${fmtAt(p.bucket)} · ${fmtInt(p.requests)} 请求 · 输入 ${fmtInt(
              p.input_tokens,
            )} / 输出 ${fmtInt(p.output_tokens)} token`}
          />
        ))}
      </div>
      <p className="note" style={{ marginTop: 8 }}>
        共 {series.length} 单位（{bucket === "hour" ? "按小时" : "按自然日"} · Asia/Shanghai）· 峰值{" "}
        {fmtInt(max)} 请求/单位。悬停看每单位明细。
      </p>
    </div>
  );
}

/** 成本归因表(维度 × 币种)。`keyLabel`：维度取值的展示映射（供应商维把 provider 键映射成厂商名;
 *  其余维度不传 = 原样）。 */
function CostTable({
  buckets,
  keyLabel,
}: {
  buckets: CostBucketEntry[];
  keyLabel?: (k: string) => string;
}) {
  if (buckets.length === 0) {
    return <Empty>当前过滤条件下无成本数据。</Empty>;
  }
  return (
    <div className="table-wrap">
      <table className="table">
        <thead>
          <tr>
            <th>维度取值</th>
            <th>币种</th>
            <th className="num">成本</th>
            <th className="num">输入 token</th>
            <th className="num">输出 token</th>
            <th className="num">请求</th>
          </tr>
        </thead>
        <tbody>
          {buckets.map((b, i) => {
            const label = keyLabel ? keyLabel(b.key) : b.key;
            return (
            <tr key={`${b.key}:${b.currency ?? "null"}:${i}`}>
              <td className="mono" title={label !== b.key ? b.key : undefined}>
                {label}
              </td>
              <td>
                {b.currency ? (
                  <Badge tone="info">{b.currency}</Badge>
                ) : (
                  <Badge tone="muted">缺价</Badge>
                )}
              </td>
              <td className="num mono">{fmtCost(b.currency, b.total_cost)}</td>
              <td className="num mono">{fmtInt(b.total_input)}</td>
              <td className="num mono">{fmtInt(b.total_output)}</td>
              <td className="num mono">{fmtInt(b.requests)}</td>
            </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}

/** 单条明细的 raw metadata 下钻面板(展开行,对标 OpenRouter View Raw Metadata)。 */
function LogRawPanel({ entry, colSpan }: { entry: InferenceLogEntry; colSpan: number }) {
  return (
    <tr className="raw-row">
      <td
        colSpan={colSpan}
        style={{ background: "var(--surface-2, rgba(255,255,255,.02))", padding: 0 }}
      >
        <pre
          className="mono"
          style={{
            margin: 0,
            padding: "12px 16px",
            fontSize: 12,
            whiteSpace: "pre-wrap",
            wordBreak: "break-all",
            maxHeight: 320,
            overflow: "auto",
          }}
        >
          {JSON.stringify(entry, null, 2)}
        </pre>
      </td>
    </tr>
  );
}

type TaggedLog = InferenceLogEntry & { __org: string };

/** 调用明细表(倒序;点行展开 raw metadata 下钻)。多组织时显示组织列；
 *  `showPriceSource`：价源(计费口径来源)列仅平台运营账户可见,客户(租户)账户隐去。
 *  「实际后端」列(影射别名背后的真实上游模型)对所有账户常显——别名是给客户的便利设置,不对客户保密,
 *  客户也能看清 `claude-sonnet-5` 实际路由到的后端。 */
function LogsTable({
  entries,
  showOrg,
  showPriceSource,
}: {
  entries: TaggedLog[];
  showOrg: boolean;
  showPriceSource: boolean;
}) {
  const [open, setOpen] = useState<string | null>(null);
  if (entries.length === 0) {
    return <Empty>当前过滤条件下无调用明细。</Empty>;
  }
  const colSpan = 7 + (showOrg ? 1 : 0) + (showPriceSource ? 1 : 0);
  return (
    <div className="table-wrap">
      <table className="table">
        <thead>
          <tr>
            <th>时刻</th>
            {showOrg && <th>组织</th>}
            <th>模型</th>
            <th>实际后端</th>
            <th>供应商</th>
            <th className="num">输入</th>
            <th className="num">输出</th>
            <th className="num">成本</th>
            {showPriceSource && <th>价源</th>}
          </tr>
        </thead>
        <tbody>
          {entries.map((e) => {
            const id = `${e.__org}:${e.inference_id}`;
            const isOpen = open === id;
            return (
              <Fragment key={id}>
                <tr
                  onClick={() => setOpen(isOpen ? null : id)}
                  style={{ cursor: "pointer" }}
                  title="点击展开明细"
                >
                  <td className="mono nowrap">
                    {isOpen ? "▾ " : "▸ "}
                    {fmtAt(e.created_at)}
                  </td>
                  {showOrg && <td className="mono">{e.__org}</td>}
                  <td className="mono">{e.model}</td>
                  <td className="mono">
                    {e.upstream_model ? (
                      <span title={`影射别名 ${e.model} 实际路由到 ${e.upstream_model}`}>
                        {e.upstream_model}
                      </span>
                    ) : (
                      <span className="muted" title="别名即真名（真实模型直连）或迁移前历史行">
                        —
                      </span>
                    )}
                  </td>
                  <td className="mono">{providerCell(e.provider, e.model)}</td>
                  <td className="num mono">{fmtInt(e.input_tokens)}</td>
                  <td className="num mono">{fmtInt(e.output_tokens)}</td>
                  <td className="num mono">{fmtCost(e.currency, e.cost)}</td>
                  {showPriceSource && (
                    <td>
                      {e.price_provenance ? (
                        <span title={e.price_provenance}>
                          {priceSourceLabel(e.price_provenance)}
                        </span>
                      ) : (
                        <Badge tone="muted">缺价</Badge>
                      )}
                    </td>
                  )}
                </tr>
                {isOpen && <LogRawPanel entry={e} colSpan={colSpan} />}
              </Fragment>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}

interface OrgResult {
  org: string;
  usage: UsageResponse;
  logs: LogsResponse;
  cost: CostResponse;
}

interface Loaded {
  perOrg: OrgResult[];
  /** 产生本结果的查询快照（orgs + 过滤）。切换成本维时复用快照、不读表单实时值,避免错配。 */
  orgs: string[];
  filters: UsageFilters;
}

/** 用量与成本视图(P1 读侧基座):多选组织 → 用量 KPI + 趋势(分组/汇总) + 成本归因 + 调用明细 raw 下钻。
 *  数据取自 P2b.1 四维成本归因账本;经 admin bearer 门(≥auditor)+ org 行级隔离(逐组织检索后前端合并)。 */
export function UsageView({ settings, lockedOrg }: { settings: Settings; lockedOrg?: string }) {
  // 组织清单（多选）+ 已选集合。`lockedOrg`(RBAC Step 2b)：租户身份锁定到本 org——清单固定为本 org、
  // 默认已选,且跳过 `/admin/orgs`(平台专属,租户调会 403)。
  const [orgList, setOrgList] = useState<TenantOrgInfo[]>([]);
  const [orgsError, setOrgsError] = useState<string | null>(null);
  const [selectedOrgs, setSelectedOrgs] = useState<string[]>(lockedOrg ? [lockedOrg] : []);

  const [model, setModel] = useState("");
  const [provider, setProvider] = useState("");
  const [project, setProject] = useState("");
  const [vkey, setVkey] = useState("");
  const [since, setSince] = useState("");
  const [until, setUntil] = useState("");
  const [bucket, setBucket] = useState<Bucket>("day");
  const [limit, setLimit] = useState(100);
  const [by, setBy] = useState<CostDimension>("model");
  const [mode, setMode] = useState<ChartMode>("grouped");

  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [data, setData] = useState<Loaded | null>(null);
  // vkey id → 备注名(成本归因按密钥维时把裸 id 译成可读名)。best-effort:无 operator 权限读组织树时为空,回退裸 id。
  const [vkeyLabels, setVkeyLabels] = useState<Map<string, string>>(new Map());

  // 拉组织清单（多选源）。需 admin token + 用户库;拉不到则提示。
  // 锁定 org(租户身份)：清单固定为本 org、默认已选,跳过 /admin/orgs(租户调会 403)。
  useEffect(() => {
    if (lockedOrg) {
      setOrgList([{ id: lockedOrg, name: lockedOrg, created_at: "" }]);
      setSelectedOrgs([lockedOrg]);
      setOrgsError(null);
      return;
    }
    if (!settings.adminToken) {
      setOrgList([]);
      return;
    }
    const ctrl = new AbortController();
    getOrgs(settings, ctrl.signal)
      .then((res) => {
        setOrgList(res.orgs);
        setOrgsError(null);
      })
      .catch((e: unknown) => {
        if (ctrl.signal.aborted) return;
        setOrgList([]);
        setOrgsError(e instanceof Error ? e.message : String(e));
      });
    return () => ctrl.abort();
  }, [settings, lockedOrg]);

  function toggleOrg(id: string) {
    setSelectedOrgs((cur) => (cur.includes(id) ? cur.filter((o) => o !== id) : [...cur, id]));
  }

  // 过滤框下拉建议:跨多次检索**累积**已观测到的去重值(无 API 枚举,以观测值为源;无结果时为空、回退
  // 手填)。累积而非随单次结果收窄——否则按某值过滤后结果只剩该值、下拉塌成一项,「选过一个就无法换选」
  // (须先手动清空);累积后整列始终在,选了仍可直接下拉重选。
  const [suggest, setSuggest] = useState<{
    models: string[];
    providers: string[];
    projects: string[];
    vkeys: string[];
  }>({ models: [], providers: [], projects: [], vkeys: [] });
  useEffect(() => {
    if (!data) return;
    const entries = data.perOrg.flatMap((r) => r.logs.entries);
    const merge = (prev: string[], vals: (string | null | undefined)[]) =>
      Array.from(new Set([...prev, ...vals.filter((v): v is string => !!v)])).sort();
    setSuggest((prev) => ({
      models: merge(
        prev.models,
        entries.map((e) => e.model),
      ),
      providers: merge(
        prev.providers,
        entries.map((e) => e.provider),
      ),
      projects: merge(
        prev.projects,
        entries.map((e) => e.project_id),
      ),
      vkeys: merge(
        prev.vkeys,
        entries.map((e) => e.virtual_key_id),
      ),
    }));
  }, [data]);

  /** 把表单读成 UsageFilters（空串 = 不过滤）。 */
  function filters(): UsageFilters {
    return {
      model: model.trim() || undefined,
      provider: provider.trim() || undefined,
      project: project.trim() || undefined,
      vkey: vkey.trim() || undefined,
      since: localToRfc3339(since),
      until: localToRfc3339(until),
    };
  }

  async function search() {
    const orgs = [...selectedOrgs];
    if (orgs.length === 0) {
      setError("请至少勾选一个组织 —— 用量按组织行级隔离,须指定检索哪些组织。");
      return;
    }
    setBusy(true);
    setError(null);
    const f = filters();
    try {
      const perOrg = await Promise.all(
        orgs.map(async (o) => {
          const [usage, logs, cost] = await Promise.all([
            getUsage(settings, o, f, bucket),
            getLogs(settings, o, f, limit),
            getCost(settings, o, by, f),
          ]);
          return { org: o, usage, logs, cost } as OrgResult;
        }),
      );
      setData({ perOrg, orgs, filters: f });
      // vkey 备注名(best-effort,与主检索解耦):auditor 无 operator 权限读组织树时静默回退裸 id。
      void Promise.allSettled(orgs.map((o) => getTenantTree(settings, o))).then((trees) => {
        const ok = trees
          .filter((t): t is PromiseFulfilledResult<TenantTreeResponse> => t.status === "fulfilled")
          .map((t) => t.value);
        setVkeyLabels(buildVkeyLabels(ok));
      });
    } catch (err) {
      setData(null);
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  }

  /** 切换成本拆分维:用查询快照(data.orgs/filters)逐组织重取成本并更新,不读表单实时值。 */
  async function refetchCost(nextBy: CostDimension) {
    setBy(nextBy);
    if (!data) return;
    try {
      const costs = await Promise.all(
        data.orgs.map((o) => getCost(settings, o, nextBy, data.filters)),
      );
      setData((d) =>
        d ? { ...d, perOrg: d.perOrg.map((r, i) => ({ ...r, cost: costs[i] })) } : d,
      );
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    }
  }

  // 合并面板（成本归因 + 调用明细恒跨组织合并;KPI/趋势按 mode 分组或汇总）。
  const mergedCost = data ? mergeCost(data.perOrg.map((r) => r.cost)) : [];
  const mergedLogs: TaggedLog[] = data
    ? data.perOrg
        .flatMap((r) => r.logs.entries.map((e) => ({ ...e, __org: r.org })))
        .sort((a, b) => b.created_at.localeCompare(a.created_at))
        .slice(0, limit)
    : [];
  const multi = (data?.orgs.length ?? 0) > 1;

  return (
    <div className="view">
      <header className="view-head">
        <div>
          <h1>用量统计</h1>
          <p className="view-sub">
            勾选一个或多个组织,读出用量 KPI、时序趋势、成本归因与逐次调用明细。多组织可
            <strong>分组对比</strong>或<strong>汇总</strong>。
          </p>
        </div>
        <Badge tone="info">auditor+ 只读</Badge>
      </header>

      {!settings.adminToken && (
        <ErrorBox>
          未配置 <strong>Admin Token</strong>。用量检索须经控制面 admin bearer 门(≥auditor),请到
          「设置」填入网关的 <code>FFLOCORE_ADMIN_TOKEN</code>。
        </ErrorBox>
      )}

      <Card
        title="检索条件"
        subtitle="勾选组织(可多选);其余为可选等值/时间窗过滤"
      >
        <div className="form">
          <Field
            label="组织(可多选,必选其一)"
            hint={orgsError ? `组织清单拉取失败：${orgsError}` : "勾选要检索的组织"}
          >
            {orgList.length === 0 ? (
              <p className="muted" style={{ margin: 0 }}>
                {settings.adminToken
                  ? orgsError
                    ? "无法拉取组织清单(需配置组织库 DATABASE_URL)。"
                    : "暂无组织。"
                  : "填入 Admin Token 后加载组织清单。"}
              </p>
            ) : (
              <>
                <div className="chips" style={{ marginBottom: 8 }}>
                  <button
                    className="chip-btn"
                    onClick={() => setSelectedOrgs(orgList.map((o) => o.id))}
                  >
                    全选
                  </button>
                  <button className="chip-btn" onClick={() => setSelectedOrgs([])}>
                    清空
                  </button>
                  <span className="muted" style={{ fontSize: 12, alignSelf: "center" }}>
                    已选 {selectedOrgs.length}/{orgList.length}
                  </span>
                </div>
                <div style={{ display: "flex", flexWrap: "wrap", gap: 8 }}>
                  {orgList.map((o) => {
                    const on = selectedOrgs.includes(o.id);
                    return (
                      <label
                        key={o.id}
                        className={`chip-btn ${on ? "is-active" : ""}`}
                        style={{ cursor: "pointer", display: "inline-flex", gap: 6, alignItems: "center" }}
                      >
                        <input type="checkbox" checked={on} onChange={() => toggleOrg(o.id)} />
                        <span className="mono">{o.id}</span>
                        {o.name && (
                          <span className="muted" style={{ fontSize: 11 }}>
                            {o.name}
                          </span>
                        )}
                      </label>
                    );
                  })}
                </div>
              </>
            )}
          </Field>

          <div className="grid grid-3">
            <Field label="模型（可选）" hint="检索后可下拉选已出现的值">
              <Combobox
                value={model}
                onChange={setModel}
                options={suggest.models.map((v) => ({ value: v }))}
                placeholder="（不填 = 不过滤）"
                mono
                onEnter={search}
                ariaLabel="模型"
              />
            </Field>
            <Field label="供应商（可选）" hint="NULL provider 用 unknown 过滤;检索后可下拉选">
              <Combobox
                value={provider}
                onChange={setProvider}
                options={suggest.providers.map((v) => ({ value: v }))}
                placeholder="（不填 = 不过滤）"
                mono
                onEnter={search}
                ariaLabel="供应商"
              />
            </Field>
            <Field label="项目 project（可选）" hint="检索后可下拉选已出现的值">
              <Combobox
                value={project}
                onChange={setProject}
                options={suggest.projects.map((v) => ({ value: v }))}
                placeholder="（不填 = 不过滤）"
                mono
                onEnter={search}
                ariaLabel="项目 project"
              />
            </Field>
          </div>
          <div className="grid grid-3">
            <Field label="密钥 vkey（可选）" hint="检索后可下拉选已出现的值">
              <Combobox
                value={vkey}
                onChange={setVkey}
                options={suggest.vkeys.map((v) => ({ value: v }))}
                placeholder="（不填 = 不过滤）"
                mono
                onEnter={search}
                ariaLabel="密钥 vkey"
              />
            </Field>
            <Field label="时序单位" hint="趋势粒度">
              <select
                className="input"
                value={bucket}
                onChange={(e) => setBucket(e.target.value as Bucket)}
              >
                <option value="day">按自然日</option>
                <option value="hour">按小时</option>
              </select>
            </Field>
            <Field label="明细条数上限" hint="默认 100,夹到 [1,1000];多组织时为合并后总条数">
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
          <div className="grid grid-3">
            <Field label="起">
              <input
                className="input"
                type="datetime-local"
                value={since}
                onChange={(e) => setSince(e.target.value)}
                onKeyDown={(e) => e.key === "Enter" && search()}
              />
            </Field>
            <Field label="止">
              <input
                className="input"
                type="datetime-local"
                value={until}
                onChange={(e) => setUntil(e.target.value)}
                onKeyDown={(e) => e.key === "Enter" && search()}
              />
            </Field>
          </div>
          <div className="form-actions">
            <button className="btn btn-primary" onClick={search} disabled={busy}>
              {busy ? <Spinner label="检索中…" /> : "检索用量"}
            </button>
          </div>
        </div>
      </Card>

      {error && <ErrorBox>{error}</ErrorBox>}

      {data && (
        <>
          <Card
            title="用量概览与趋势"
            subtitle={`${data.orgs.length} 个组织 · 单位请求量`}
            actions={
              multi ? (
                <div className="chips">
                  <button
                    className={`chip-btn ${mode === "grouped" ? "is-active" : ""}`}
                    onClick={() => setMode("grouped")}
                  >
                    分组对比
                  </button>
                  <button
                    className={`chip-btn ${mode === "aggregate" ? "is-active" : ""}`}
                    onClick={() => setMode("aggregate")}
                  >
                    汇总
                  </button>
                </div>
              ) : null
            }
          >
            {!multi || mode === "aggregate" ? (
              <>
                <UsageKpis summary={mergeSummary(data.perOrg.map((r) => r.usage))} />
                <div style={{ marginTop: 16 }}>
                  <UsageTrend series={mergeSeries(data.perOrg.map((r) => r.usage))} bucket={bucket} />
                </div>
              </>
            ) : (
              <div style={{ display: "flex", flexDirection: "column", gap: 20 }}>
                {data.perOrg.map((r) => (
                  <div key={r.org}>
                    <div style={{ marginBottom: 8 }}>
                      <Badge tone="info">{r.org}</Badge>
                    </div>
                    <UsageKpis summary={r.usage.summary} />
                    <div style={{ marginTop: 12 }}>
                      <UsageTrend series={r.usage.series} bucket={bucket} />
                    </div>
                  </div>
                ))}
              </div>
            )}
          </Card>

          <Card
            title="成本归因"
            subtitle={
              multi
                ? "跨所选组织合并;账本可混币种,成本恒按币种分组(不跨币种相加);缺价行单列"
                : "账本可混币种,成本恒按币种分组(不跨币种相加);缺价行单列"
            }
            actions={
              <div className="chips">
                {COST_DIMENSIONS.map((d) => (
                  <button
                    key={d.key}
                    className={`chip-btn ${by === d.key ? "is-active" : ""}`}
                    onClick={() => refetchCost(d.key)}
                  >
                    {d.label}
                  </button>
                ))}
              </div>
            }
          >
            <CostTable
              buckets={mergedCost}
              keyLabel={
                by === "provider"
                  ? providerVendorName
                  : by === "vkey"
                    ? (k) => vkeyLabels.get(k) ?? k
                    : undefined
              }
            />
          </Card>

          <Card
            title="调用明细"
            subtitle={`命中 ${mergedLogs.length} 条（时间倒序${
              multi ? "、跨组织合并" : ""
            }）· 点击任意行展开明细`}
          >
            <LogsTable entries={mergedLogs} showOrg={multi} showPriceSource={!lockedOrg} />
          </Card>
        </>
      )}
    </div>
  );
}
