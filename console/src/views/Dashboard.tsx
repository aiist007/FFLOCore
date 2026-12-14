import { type ReactNode, useCallback, useEffect, useRef, useState } from "react";
import type { Conn, ViewKey } from "../App";
import { getMetrics, getOrgs, getUsage, type GatewayMetrics } from "../api/client";
import type { Settings } from "../api/settings";
import type { CurrencyCostEntry } from "../api/types";
import { Badge, Card, Dot, ErrorBox, Spinner } from "../components/ui";
import { kernelTone } from "../lib/format";

interface MetricsState {
  state: "loading" | "ok" | "disabled" | "down";
  metrics?: GatewayMetrics;
  error?: string;
}

/** 轮询 /metrics（Prometheus 文本）→ 概览 KPI。端点未挂载（404）= disabled,非错误。 */
function useMetrics(settings: Settings): { ms: MetricsState; refresh: () => void } {
  const [ms, setMs] = useState<MetricsState>({ state: "loading" });
  const tick = useRef(0);

  const refresh = useCallback(() => {
    const my = ++tick.current;
    const ctrl = new AbortController();
    const t = setTimeout(() => ctrl.abort(), 6000);
    getMetrics(settings, ctrl.signal)
      .then((metrics) => {
        if (my !== tick.current) return;
        setMs(metrics ? { state: "ok", metrics } : { state: "disabled" });
      })
      .catch((e: unknown) => {
        if (my === tick.current)
          setMs({ state: "down", error: e instanceof Error ? e.message : String(e) });
      })
      .finally(() => clearTimeout(t));
  }, [settings]);

  useEffect(() => {
    refresh();
    const id = setInterval(refresh, 10000);
    return () => clearInterval(id);
  }, [refresh]);

  return { ms, refresh };
}

function fmtInt(n: number): string {
  return Number.isFinite(n) ? Math.round(n).toLocaleString("en-US") : "—";
}

// ───────────────── 成本 KPI（P1 账本读侧 /admin/usage,按币种跨组织聚合）─────────────────

interface CostState {
  /** idle = 未配 admin token(账本读侧在 admin 门后,不发请求)。 */
  state: "idle" | "loading" | "ok" | "down";
  /** 跨全部组织聚合的按币种成本(usd/cny 恒分桶,绝不跨币种相加)。 */
  totals?: CurrencyCostEntry[];
  orgs?: number;
  error?: string;
}

/** 拉账本成本：GET /admin/orgs → 各 org **并行** GET /admin/usage 聚合 cost_by_currency。
 *  需 admin token(auditor+);未配 → idle(卡片提示去设置填)。
 *  新刷新/卸载 abort 旧请求(防卸载后 setState 与旧响应覆盖);单 org 失败跳过不炸全局(grok P2×2)。 */
// `lockedOrg`(RBAC Step 2b)：租户身份只聚合本 org——跳过 `/admin/orgs`(平台专属,租户调会 403 → 成本卡报错)。
function useLedgerCost(
  settings: Settings,
  lockedOrg?: string,
): { cs: CostState; refresh: () => void } {
  const [cs, setCs] = useState<CostState>({ state: "idle" });
  const tick = useRef(0);
  const ctrlRef = useRef<AbortController | null>(null);

  const refresh = useCallback(() => {
    ctrlRef.current?.abort();
    if (!settings.adminToken) {
      setCs({ state: "idle" });
      return;
    }
    const my = ++tick.current;
    const ctrl = new AbortController();
    ctrlRef.current = ctrl;
    setCs((p) => (p.state === "ok" ? p : { state: "loading" }));
    (async () => {
      // 租户身份锁定到本 org;平台身份列全部 org(/admin/orgs)再逐 org 聚合。
      const orgIds = lockedOrg
        ? [lockedOrg]
        : (await getOrgs(settings, ctrl.signal)).orgs.map((o) => o.id);
      // 并行拉各 org 用量(原串行 N+1 随组织数线性变慢);allSettled=单 org 403/超时只少计它,不打翻成本卡。
      const settled = await Promise.allSettled(
        orgIds.map((id) => getUsage(settings, id, {}, "day", ctrl.signal)),
      );
      const sums = new Map<string, CurrencyCostEntry>();
      let okOrgs = 0;
      for (const r of settled) {
        if (r.status !== "fulfilled") continue;
        okOrgs += 1;
        for (const c of r.value.summary.cost_by_currency) {
          const prev = sums.get(c.currency);
          if (prev) {
            prev.total_cost += c.total_cost;
            prev.requests += c.requests;
          } else {
            sums.set(c.currency, { ...c });
          }
        }
      }
      return { totals: [...sums.values()], orgs: okOrgs };
    })()
      .then((r) => {
        if (my === tick.current) setCs({ state: "ok", ...r });
      })
      .catch((e: unknown) => {
        if (ctrl.signal.aborted) return; // 主动 abort(新刷新/卸载)非错误
        if (my === tick.current)
          setCs({ state: "down", error: e instanceof Error ? e.message : String(e) });
      });
  }, [settings, lockedOrg]);

  useEffect(() => {
    refresh();
    return () => ctrlRef.current?.abort();
  }, [refresh]);

  return { cs, refresh };
}

const CURRENCY_SYMBOL: Record<string, string> = { usd: "$", cny: "¥" };

/** 成本紧凑显示：≥1 两位小数;小额保 3 位有效数字(刊例价常到 $0.0001 量级)。 */
function fmtCost(c: CurrencyCostEntry): string {
  const sym = CURRENCY_SYMBOL[c.currency] ?? `${c.currency} `;
  const v = c.total_cost;
  return `${sym}${v === 0 ? "0" : v >= 1 ? v.toFixed(2) : Number(v.toPrecision(3))}`;
}

/** 成本 KPI 卡（按 CostState 分态;ok 且无任何币种 = 无已计价流量 → $0）。 */
function CostKpi({ cs }: { cs: CostState }) {
  if (cs.state === "idle") {
    return <Kpi label="成本" value="—" stage="需 token" sub="到「设置」填 Admin Token 后显示(账本读侧)" />;
  }
  if (cs.state === "loading") {
    return <Kpi label="成本" value="…" sub="账本聚合中" />;
  }
  if (cs.state === "down") {
    return <Kpi label="成本" value="—" sub={`账本读取失败:${cs.error ?? "未知错误"}`} />;
  }
  const totals = cs.totals ?? [];
  return (
    <Kpi
      label="成本"
      value={totals.length === 0 ? "$0" : totals.map(fmtCost).join(" + ")}
      sub={undefined}
    />
  );
}

function Kpi({
  label,
  value,
  sub,
  stage,
}: {
  label: ReactNode;
  value: string;
  sub?: string;
  stage?: string;
}) {
  return (
    <div className="kpi">
      <div className="kpi-label">{label}</div>
      <div className="kpi-num">{value}</div>
      {stage ? (
        <div className="kpi-delta">
          <Badge tone="muted">{stage}</Badge>
        </div>
      ) : null}
      {sub ? (
        <p className="stat-target" style={{ marginTop: 6 }}>
          {sub}
        </p>
      ) : null}
    </div>
  );
}

/** 概览 KPI 板:从 /metrics 取真实运营计数（进程累计值）+ 账本成本（P1 读侧,admin 门后）。 */
function KpiBoard({ ms, cs }: { ms: MetricsState; cs: CostState }) {
  if (ms.state === "loading") {
    return (
      <Card title="运营指标" subtitle="来自 /metrics(Prometheus)">
        <Spinner label="拉取指标中…" />
      </Card>
    );
  }
  if (ms.state === "disabled") {
    return (
      <Card title="运营指标" subtitle="来自 /metrics(Prometheus)">
        <p className="note" style={{ margin: 0 }}>
          网关未挂载 <code>/metrics</code> 端点（运维未开 metrics 端口,返回 404）。开启后此处展示
          请求 / 错误 / 限流 / 治理等实时计数。
        </p>
      </Card>
    );
  }
  if (ms.state === "down" || !ms.metrics) {
    return (
      <ErrorBox>
        无法拉取 <code>/metrics</code>（{ms.error ?? "未知错误"}）。概览 KPI 暂不可用。
      </ErrorBox>
    );
  }

  const m = ms.metrics;

  return (
    <>
      <div className="grid grid-4">
        <Kpi label="总请求" value={fmtInt(m.requestsTotal)} sub="多协议入口累计" />
        <Kpi
          label={
            <>
              错误请求 <span className="muted">非 200错误</span>
            </>
          }
          value={fmtInt(m.requestsError)}
        />
        <Kpi label="限流 429" value={fmtInt(m.rateLimited)} sub="RPM/TPM 触发的拒绝" />
        <Kpi
          label="Guardrail 拦截"
          value={fmtInt(m.guardrailBlocks)}
          sub="越狱 / 输出审核 / PII 阻断"
        />
      </div>
      <div className="grid grid-4">
        <CostKpi cs={cs} />
        <Kpi label="预算阻断 402" value={fmtInt(m.budgetBlocks)} sub="分层预算硬阈前置闸" />
        <Kpi
          label={
            <>
              鉴权失败 <span className="muted">401/403 Key错误</span>
            </>
          }
          value={fmtInt(m.authFailed)}
        />
        <Kpi label="Sink 写失败" value={fmtInt(m.sinkFailures)} sub="计量 / 留存旁路落库失败" />
      </div>
    </>
  );
}

export function DashboardView({
  conn,
  settings,
  onRefresh,
  onGo,
  lockedOrg,
}: {
  conn: Conn;
  settings: Settings;
  onRefresh: () => void;
  onGo: (v: ViewKey) => void;
  /** 租户身份锁定 org：成本卡只聚合本 org(跳过平台专属 /admin/orgs)。 */
  lockedOrg?: string;
}) {
  const { ms, refresh: refreshMetrics } = useMetrics(settings);
  const { cs, refresh: refreshCost } = useLedgerCost(settings, lockedOrg);
  const kernel = conn.ready?.kernel ?? "—";
  const phase = conn.ready?.phase ?? "—";
  const reachable = conn.state === "ok";

  const refreshAll = useCallback(() => {
    onRefresh();
    refreshMetrics();
    refreshCost();
  }, [onRefresh, refreshMetrics, refreshCost]);

  return (
    <div className="view">
      <header className="view-head">
        <div>
          <h1>概览</h1>
          <p className="view-sub">网关连通性、可靠性以及核心运营指标。</p>
        </div>
        <button className="btn btn-ghost" onClick={refreshAll}>
          ↻ 刷新
        </button>
      </header>

      <KpiBoard ms={ms} cs={cs} />

      <div className="grid grid-2">
        <Card title="网关连接">
          <div className="stat">
            <Dot tone={reachable ? "ok" : conn.state === "loading" ? "muted" : "err"} />
            <span className="stat-value">
              {reachable ? "正常" : conn.state === "loading" ? "探测中…" : "不可达"}
            </span>
          </div>
          {settings.baseUrl && <p className="stat-target">{settings.baseUrl}</p>}
        </Card>

        <Card title="模型库">
          <div className="stat">
            <Dot tone={reachable ? kernelTone(kernel) : "muted"} />
            <span className="stat-value">{reachable ? kernel : "—"}</span>
          </div>
          <p className="stat-target">
            {kernel === "ready"
              ? ""
              : kernel === "not_loaded"
                ? "骨架模式:未配置 FFLOCORE_TZ_CONFIG"
                : kernel.startsWith("degraded")
                  ? "降级:内核构建失败"
                  : "—"}
          </p>
        </Card>
      </div>

      {!reachable && conn.state === "down" && (
        <ErrorBox>
          无法连到网关（{conn.error}）。请确认网关已在 <code>:9999</code> 运行
          （<code>FFLOCORE_TZ_CONFIG=config/providers.toml cargo run -p fflocore-gateway</code>）,
          或到「设置」改基址。
        </ErrorBox>
      )}

      <Card title="核心能力">
        <div className="entries">
          <button className="entry" onClick={() => onGo("models")}>
            <span className="entry-icon">⚲</span>
            <span className="entry-body">
              <span className="entry-title">模型配置</span>
              <span className="entry-desc">
                自动探活协议端点、拉模型库、合能力/价格。
              </span>
            </span>
            <span className="entry-go">→</span>
          </button>

          <button className="entry" onClick={() => onGo("tenants")}>
            <span className="entry-icon">⚿</span>
            <span className="entry-body">
              <span className="entry-title">密钥管理</span>
              <span className="entry-desc">
                按组织树(组织 → 部门 → 项目)签发/停用 API Key,调模型白名单、分层预算与限流。
              </span>
            </span>
            <span className="entry-go">→</span>
          </button>

          <button className="entry" onClick={() => onGo("playground")}>
            <span className="entry-icon">✦</span>
            <span className="entry-body">
              <span className="entry-title">模型测试</span>
              <span className="entry-desc">
                以 OpenAI Chat / Responses / Anthropic / Gemini 任一协议直连网关。
              </span>
            </span>
            <span className="entry-go">→</span>
          </button>
        </div>
      </Card>

      <div className="legend">
        <span className="legend-item">
          <Badge tone="ok">ready</Badge> 内核就绪
        </span>
        <span className="legend-item">
          <Badge tone="info">{reachable ? phase : "—"}</Badge> 运行阶段
        </span>
      </div>
    </div>
  );
}
