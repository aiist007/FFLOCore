// 数据流程（M1 = B1 请求日志 + B2 详情/回放；M2 = B3 汇总报告）：内容留存读取层（P5.1）的控制台界面。
// 数据源 = ClickHouse inference_records（GET /admin/retention/{org}[/summary]，auditor 只读，后端每次读取落审计）。
// 口径红线：钱以 PG 账本为准（用量页），事件以 CH 为准（本页）——cost_usd 当前恒 null 不展示金额。
// 设计依据：docs/dataflow-console-spec.md（§B1/§B2/§B3）；报告导出对齐 docs/console-export-design.md 原则。

import { Fragment, useEffect, useMemo, useState } from "react";
import {
  exportRetention,
  GatewayError,
  getCost,
  getOrgs,
  getRetentionSummary,
  replayRetention,
  searchRetention,
} from "../api/client";
import type { Settings } from "../api/settings";
import type {
  CostResponse,
  RetentionBucket,
  RetentionCursor,
  RetentionDimRow,
  RetentionExportFilters,
  RetentionHeuristicFilter,
  RetentionRecordMeta,
  RetentionReplayBundle,
  RetentionSearchFilters,
  RetentionSeriesRow,
  RetentionSummary,
  RetentionSummaryFilters,
  RetentionSummaryTotals,
  TenantOrgInfo,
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
import type { Role } from "../App";
import { ComplianceOpsTab } from "./ComplianceOpsTab";
import { RetentionSettingsTab } from "./RetentionSettingsTab";

function fmtInt(n: number): string {
  return Number.isFinite(n) ? Math.round(n).toLocaleString("en-US") : "—";
}

/** 本页时间一律钉死沪时区（spec §2.2：UTC 解析后转 Asia/Shanghai 展示，取证口径与浏览器时区无关）。
 *  Asia/Shanghai 恒 UTC+8（1991 起无夏令时），固定偏移即正确。 */
const SH_OFFSET_MS = 8 * 3600 * 1000;

const p2 = (n: number) => String(n).padStart(2, "0");

/** CH `"YYYY-MM-DD HH:MM:SS.mmm"`（UTC）→ 沪时区 `MM-DD HH:mm:ss`；解析失败回退原串。 */
function fmtChTs(ts: string): string {
  const d = new Date(`${ts.replace(" ", "T")}Z`);
  if (Number.isNaN(d.getTime())) return ts;
  const s = new Date(d.getTime() + SH_OFFSET_MS);
  return `${p2(s.getUTCMonth() + 1)}-${p2(s.getUTCDate())} ${p2(s.getUTCHours())}:${p2(
    s.getUTCMinutes(),
  )}:${p2(s.getUTCSeconds())}`;
}

/** epoch → 沪墙钟 datetime-local 串 `YYYY-MM-DDTHH:mm`（时间窗输入框初值用）。 */
function shanghaiLocalInput(epochMs: number): string {
  const s = new Date(epochMs + SH_OFFSET_MS);
  return `${s.getUTCFullYear()}-${p2(s.getUTCMonth() + 1)}-${p2(s.getUTCDate())}T${p2(
    s.getUTCHours(),
  )}:${p2(s.getUTCMinutes())}`;
}

/** datetime-local 选值（按**沪墙钟**解释，与展示同口径）→ CH UTC 串 `YYYY-MM-DD HH:MM:SS`。
 *  空/非法 → undefined。 */
function shanghaiToChUtc(local: string): string | undefined {
  const m = /^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2})(?::(\d{2}))?$/.exec(local.trim());
  if (!m) return undefined;
  const epoch = Date.UTC(+m[1], +m[2] - 1, +m[3], +m[4], +m[5], +(m[6] ?? "0")) - SH_OFFSET_MS;
  const d = new Date(epoch);
  return `${d.getUTCFullYear()}-${p2(d.getUTCMonth() + 1)}-${p2(d.getUTCDate())} ${p2(
    d.getUTCHours(),
  )}:${p2(d.getUTCMinutes())}:${p2(d.getUTCSeconds())}`;
}

/** datetime-local 沪墙钟输入 → 报告头 ISO8601 `+08:00` 标签（导出口径声明用）;空/非法 → null。 */
function shanghaiIsoLabel(local: string): string | null {
  const m = /^(\d{4}-\d{2}-\d{2})T(\d{2}:\d{2})(?::(\d{2}))?$/.exec(local.trim());
  if (!m) return null;
  return `${m[1]}T${m[2]}:${m[3] ?? "00"}+08:00`;
}

/** 当前时刻 → 沪 ISO8601 `+08:00`（报告生成时间）。 */
function shanghaiNowIso(): string {
  const s = new Date(Date.now() + SH_OFFSET_MS);
  return `${s.getUTCFullYear()}-${p2(s.getUTCMonth() + 1)}-${p2(s.getUTCDate())}T${p2(
    s.getUTCHours(),
  )}:${p2(s.getUTCMinutes())}:${p2(s.getUTCSeconds())}+08:00`;
}

/** 时延展示：CH NULL → "—"（诚实缺值,NULL≠0）;有值取整 ms。 */
function fmtMs(n: number | null): string {
  return n == null ? "—" : fmtInt(n);
}

type RouteTone = "muted" | "info" | "warn" | "accent";
type RouteKind = "direct" | "rewrite" | "shadow" | "fallback";

/** route_decision 按**前缀**解析（对齐 RouteDecision::to_record_string,routing/types.rs:173）：
 *  `shadow:` 影子 / `fallback:` 回落 / 其余带冒号 = 改写 / 裸模型名（无冒号）= 直通。
 *  不存在 "passthrough" 字面量——直通行落的是 effective 模型名本身。 */
function routeKindOf(decision: string): RouteKind {
  if (decision.startsWith("shadow:")) return "shadow";
  if (decision.startsWith("fallback:")) return "fallback";
  if (decision.includes(":")) return "rewrite";
  return "direct";
}

/** 四形态统一呈现（表格徽章/环图/导出共用,单一真源防口径漂移）;color 供自绘图形。 */
const ROUTE_KIND_META: Record<RouteKind, { label: string; tone: RouteTone; color: string }> = {
  direct: { label: "直通", tone: "muted", color: "var(--text-mute)" },
  rewrite: { label: "改写", tone: "info", color: "var(--info)" },
  shadow: { label: "影子", tone: "accent", color: "var(--accent)" },
  fallback: { label: "回落", tone: "warn", color: "var(--warn)" },
};

const ROUTE_KIND_ORDER: RouteKind[] = ["direct", "rewrite", "shadow", "fallback"];

function routeBadge(decision: string): { tone: RouteTone; label: string; title: string } {
  const kind = routeKindOf(decision);
  const meta = ROUTE_KIND_META[kind];
  return {
    tone: meta.tone,
    label: meta.label,
    title: kind === "direct" ? `直通（未改写）：${decision}` : decision,
  };
}

/** 该行有无可回放内容：full 档或任一 S3 引用键非空（降级行 tier 已如实改写,键空即无内容）。 */
function canReplay(r: RetentionRecordMeta): boolean {
  return (
    r.retention_tier === "full" ||
    r.req_s3_key !== "" ||
    r.resp_s3_key !== "" ||
    r.thinking_s3_key !== ""
  );
}

/** 回放内容三栏之一：null = 该档位未留存（诚实降级,不假装有内容）。 */
function ReplayPane({ label, value }: { label: string; value: unknown | null }) {
  return (
    <div>
      <div className="kpi-label" style={{ marginBottom: 4 }}>
        {label}
      </div>
      {value == null ? (
        <p className="note" style={{ margin: 0 }}>
          该档位未留存此内容。
        </p>
      ) : (
        <pre
          className="mono"
          style={{
            margin: 0,
            padding: "8px 10px",
            fontSize: 12,
            whiteSpace: "pre-wrap",
            wordBreak: "break-all",
            maxHeight: 260,
            overflow: "auto",
            background: "var(--surface-2, rgba(127,127,127,.06))",
            borderRadius: 6,
          }}
        >
          {JSON.stringify(value, null, 2)}
        </pre>
      )}
    </div>
  );
}

/** 回放区：脱敏横幅（按行内真值,绝不高估）+ req/resp/thinking 三栏 + 审计留痕提示。 */
function ReplayPanel({ bundle }: { bundle: RetentionReplayBundle }) {
  const rn = bundle.redaction_note;
  return (
    <div className="form" style={{ marginTop: 10 }}>
      {rn.redacted_at_capture ? (
        <p className="note" style={{ margin: 0 }}>
          <Badge tone="ok">已脱敏</Badge> 内容捕获时已按该组织 Guardrail 策略完成 PII 脱敏。
        </p>
      ) : (
        <ErrorBox>
          内容捕获时<strong>未</strong>经 PII 脱敏（该组织当时无 PII Guardrail,或行早于脱敏追踪）——
          请按未脱敏内容对待。
        </ErrorBox>
      )}
      <div className="grid grid-3" style={{ alignItems: "start" }}>
        <ReplayPane label="请求 request" value={bundle.request} />
        <ReplayPane label="响应 response" value={bundle.response} />
        <ReplayPane label="思考 thinking" value={bundle.thinking} />
      </div>
      <p className="note" style={{ margin: 0 }}>
        本次回放已记入审计日志（action = retention.replay,可在「治理 · 审计」检索）。
      </p>
    </div>
  );
}

/** 展开行：全列详情 + 回放（按需拉取）。详情直接用检索行数据,免重复请求与审计噪音。 */
function DetailRow({
  settings,
  org,
  row,
  colSpan,
}: {
  settings: Settings;
  org: string;
  row: RetentionRecordMeta;
  colSpan: number;
}) {
  const [replayBusy, setReplayBusy] = useState(false);
  const [replayErr, setReplayErr] = useState<string | null>(null);
  const [bundle, setBundle] = useState<RetentionReplayBundle | null>(null);
  const replayable = canReplay(row);

  async function doReplay() {
    setReplayBusy(true);
    setReplayErr(null);
    try {
      setBundle(await replayRetention(settings, org, row.trace_id));
    } catch (err) {
      setReplayErr(err instanceof Error ? err.message : String(err));
    } finally {
      setReplayBusy(false);
    }
  }

  const kv: [string, string][] = [
    ["request_id", row.request_id],
    ["部门 team", row.team_id],
    ["项目 project", row.project_id],
    ["密钥 vkey", row.virtual_key_id],
    ["finish_reason", row.finish_reason],
    ["流式", row.streaming ? "是" : "否"],
    ["缓存读 / 写", `${fmtInt(row.cached_tokens)} / ${fmtInt(row.cache_write_tokens)}`],
  ];

  return (
    <tr className="raw-row">
      <td colSpan={colSpan} style={{ background: "var(--surface-2, rgba(127,127,127,.04))" }}>
        <div style={{ padding: "12px 16px" }}>
          <div
            className="mono"
            style={{ display: "flex", alignItems: "center", gap: 8, marginBottom: 8, fontSize: 12 }}
          >
            trace_id：{row.trace_id}
            <CopyButton text={row.trace_id} />
          </div>
          <div className="grid grid-4" style={{ gap: 8 }}>
            {kv.map(([k, v]) => (
              <div key={k}>
                <span className="kpi-label">{k}</span>
                <div className="mono" style={{ fontSize: 12 }}>
                  {v || <span className="muted">—</span>}
                </div>
              </div>
            ))}
          </div>

          <div style={{ marginTop: 12 }}>
            {replayable ? (
              bundle ? (
                <ReplayPanel bundle={bundle} />
              ) : (
                <div style={{ display: "flex", alignItems: "center", gap: 10 }}>
                  <button className="btn btn-primary btn-sm" onClick={doReplay} disabled={replayBusy}>
                    {replayBusy ? <Spinner label="取回原文…" /> : "回放原文"}
                  </button>
                  <span className="note">回放会从冷存取回完整请求/响应,并记入审计日志。</span>
                </div>
              )
            ) : (
              <p className="note" style={{ margin: 0 }}>
                metadata 档仅留元数据,无原文可回放——full 档（per-org 留存档位）才冷存完整内容。
              </p>
            )}
            {replayErr && <ErrorBox>{replayErr}</ErrorBox>}
          </div>
        </div>
      </td>
    </tr>
  );
}

// ───────────────────────── M2 · 汇总报告（B3 前端段）─────────────────────────

/**
 * token 总量 = input + output（与后端 TOKENS_SUM、以及网关回客户端的 `usage.total_tokens` 同口径）。
 *
 * 刻意不加 cached / cache_write / reasoning：这三列是明细子集不是独立量纲——`input_tokens` 已含前两者
 * （TZ 归一），`output_tokens` 已含 reasoning（OpenAI `completion_tokens` ⊃ 其 details）。加进来就是把
 * 同一批 token 数两遍，缓存命中率高的流量能虚高近一倍。
 */
function sumTokens(t: RetentionSummaryTotals): number {
  return t.input_tokens + t.output_tokens;
}

/** 汇总 KPI 板（对齐用量页 UsageKpis 形态;费用卡换时延卡——本页不展示金额）。 */
function SummaryKpis({ totals: t }: { totals: RetentionSummaryTotals }) {
  return (
    <div className="grid grid-4">
      <div className="kpi">
        <div className="kpi-label">调用量</div>
        <div className="kpi-num">{fmtInt(t.calls)}</div>
        <p className="stat-target" style={{ marginTop: 6 }}>
          token 总量 {fmtInt(sumTokens(t))}（输入+输出）
        </p>
      </div>
      <div className="kpi">
        <div className="kpi-label">输入 token</div>
        <div className="kpi-num">{fmtInt(t.input_tokens)}</div>
        <p className="stat-target" style={{ marginTop: 6 }}>
          缓存读 {fmtInt(t.cached_tokens)} · 写 {fmtInt(t.cache_write_tokens)}
        </p>
      </div>
      <div className="kpi">
        <div className="kpi-label">输出 token</div>
        <div className="kpi-num">{fmtInt(t.output_tokens)}</div>
      </div>
      <div className="kpi">
        <div className="kpi-label">平均时延 ms</div>
        <div className="kpi-num">{fmtMs(t.avg_latency_ms)}</div>
        <p className="stat-target" style={{ marginTop: 6 }}>
          p50 {fmtMs(t.p50_latency_ms)} · p95 {fmtMs(t.p95_latency_ms)}
        </p>
      </div>
    </div>
  );
}

/** 调用时序：逐桶自绘柱状（沿用用量页 .bars 形态,避免引图表库）。
 *  bucket 已是沪本地时间串（后端 formatDateTime 钉死 Asia/Shanghai）,直接展示**不再换算**。 */
function SummaryTrend({
  series,
  bucket,
}: {
  series: RetentionSeriesRow[];
  bucket: RetentionBucket;
}) {
  if (series.length === 0) return <Empty>当前过滤条件下无时序数据。</Empty>;
  const max = Math.max(...series.map((p) => p.calls), 1);
  return (
    <div>
      <div className="bars" title="单位调用量">
        {series.map((p) => (
          <div
            key={p.bucket}
            className="b"
            style={{ height: `${Math.max(2, (p.calls / max) * 100)}%` }}
            title={`${p.bucket}（沪） · ${fmtInt(p.calls)} 调用 · ${fmtInt(p.tokens)} token`}
          />
        ))}
      </div>
      <p className="note" style={{ marginTop: 8 }}>
        共 {series.length} 桶（{bucket === "hour" ? "按小时" : "按自然日"} · Asia/Shanghai）· 峰值{" "}
        {fmtInt(max)} 调用/桶。悬停看每桶明细。
      </p>
    </div>
  );
}

/** 单维分布横向条形（model/provider/route_decision 共用;route 行附形态徽章）。 */
function DimBars({ rows, route = false }: { rows: RetentionDimRow[]; route?: boolean }) {
  if (rows.length === 0) return <Empty>当前过滤条件下无数据。</Empty>;
  const max = Math.max(...rows.map((r) => r.calls), 1);
  return (
    <div
      style={{ display: "flex", flexDirection: "column", gap: 8, maxHeight: 320, overflow: "auto" }}
    >
      {rows.map((r) => {
        const rb = route ? routeBadge(r.key) : null;
        return (
          <div key={r.key}>
            <div style={{ display: "flex", alignItems: "center", gap: 8, fontSize: 12 }}>
              {rb && <Badge tone={rb.tone}>{rb.label}</Badge>}
              <span
                className="mono"
                style={{
                  flex: 1,
                  minWidth: 0,
                  overflow: "hidden",
                  textOverflow: "ellipsis",
                  whiteSpace: "nowrap",
                }}
                title={r.key}
              >
                {r.key}
              </span>
              <span className="mono muted" style={{ whiteSpace: "nowrap", fontSize: 11 }}>
                {fmtInt(r.calls)} 调用 · {fmtInt(r.tokens)} token
              </span>
            </div>
            <div style={{ height: 6, borderRadius: 3, background: "var(--graphite-hi)", marginTop: 3 }}>
              <div
                style={{
                  width: `${Math.max(1.5, (r.calls / max) * 100)}%`,
                  height: "100%",
                  borderRadius: 3,
                  background: "var(--atelier-gold)",
                  opacity: 0.85,
                }}
              />
            </div>
          </div>
        );
      })}
      {rows.length >= 50 && (
        <p className="note" style={{ margin: 0 }}>
          仅展示调用量 Top 50（后端上限）,长尾未列出。
        </p>
      )}
    </div>
  );
}

/** 环图分段（形态聚合;环图与导出共用）。 */
interface RouteSeg {
  label: string;
  color: string;
  calls: number;
}

/** 路由形态聚合：raw 决策串按前缀归并四形态;分布维 Top 50 截断时,
 *  余量按「其他」诚实补足（不让已示形态占比虚高）。 */
function routeMix(data: RetentionSummary): { segs: RouteSeg[]; denom: number } {
  const byKind = new Map<RouteKind, number>();
  let shown = 0;
  for (const r of data.by_route_decision) {
    const k = routeKindOf(r.key);
    byKind.set(k, (byKind.get(k) ?? 0) + r.calls);
    shown += r.calls;
  }
  const segs: RouteSeg[] = [];
  for (const k of ROUTE_KIND_ORDER) {
    const calls = byKind.get(k) ?? 0;
    if (calls > 0) {
      segs.push({ label: ROUTE_KIND_META[k].label, color: ROUTE_KIND_META[k].color, calls });
    }
  }
  const rest = Math.max(0, data.totals.calls - shown);
  if (rest > 0) segs.push({ label: "其他（未入 Top 50）", color: "var(--line-strong)", calls: rest });
  // totals 与分布是两条 SQL,窗口尾部并发写入可使 shown 略大——取大者为分母,占比恒 ≤100%。
  const denom = Math.max(data.totals.calls, shown);
  return { segs, denom };
}

/** 路由形态占比环图（自绘 SVG strokeDasharray 分段;配色与表格徽章同源）。 */
function RouteDonut({ data }: { data: RetentionSummary }) {
  const { segs, denom } = routeMix(data);
  if (denom === 0) return <Empty>当前过滤条件下无调用。</Empty>;
  const R = 42;
  const C = 2 * Math.PI * R;
  let acc = 0;
  return (
    <div style={{ display: "flex", alignItems: "center", gap: 18, flexWrap: "wrap" }}>
      <svg width="132" height="132" viewBox="0 0 120 120" role="img" aria-label="路由形态占比">
        <circle cx="60" cy="60" r={R} fill="none" stroke="var(--graphite-hi)" strokeWidth="15" />
        {segs.map((s) => {
          const frac = s.calls / denom;
          const el = (
            <circle
              key={s.label}
              cx="60"
              cy="60"
              r={R}
              fill="none"
              stroke={s.color}
              strokeWidth="15"
              strokeDasharray={`${frac * C} ${C}`}
              strokeDashoffset={-acc * C}
              transform="rotate(-90 60 60)"
            >
              <title>{`${s.label} · ${fmtInt(s.calls)} 调用 · ${((s.calls / denom) * 100).toFixed(1)}%`}</title>
            </circle>
          );
          acc += frac;
          return el;
        })}
        <text
          x="60"
          y="57"
          textAnchor="middle"
          fill="var(--text)"
          fontSize="16"
          fontWeight="700"
          fontFamily="var(--mono)"
        >
          {fmtInt(denom)}
        </text>
        <text x="60" y="73" textAnchor="middle" fill="var(--text-mute)" fontSize="10" fontFamily="var(--mono)">
          调用
        </text>
      </svg>
      <div style={{ display: "flex", flexDirection: "column", gap: 6, minWidth: 200, flex: 1 }}>
        {segs.map((s) => (
          <div key={s.label} style={{ display: "flex", alignItems: "center", gap: 8, fontSize: 12 }}>
            <span
              style={{ width: 9, height: 9, borderRadius: "50%", background: s.color, flexShrink: 0 }}
            />
            <span style={{ flex: 1 }}>{s.label}</span>
            <span className="mono">{fmtInt(s.calls)}</span>
            <span className="mono muted" style={{ width: 56, textAlign: "right" }}>
              {((s.calls / denom) * 100).toFixed(1)}%
            </span>
          </div>
        ))}
      </div>
    </div>
  );
}

// ──────────────── M2 · 报告导出（一期纯客户端,对齐 console-export-design.md 原则）────────────────

/** 汇总查询快照：导出报告头与图表数据必须取自同一次查询（表单随后可能被改动）。 */
interface SummarySnapshot {
  org: string;
  filters: RetentionSummaryFilters;
  bucket: RetentionBucket;
  /** 报告头期间标签（沪 ISO8601+08:00;null = 未设界）。 */
  fromLabel: string | null;
  toLabel: string | null;
}

/** CSV 单元格转义（RFC4180）;null/undefined → 空串（缺值导出为空,不填 0）。 */
function csvCell(v: string | number | null | undefined): string {
  if (v == null) return "";
  const s = String(v);
  return /[",\r\n]/.test(s) ? `"${s.replace(/"/g, '""')}"` : s;
}

function csvRow(...cells: (string | number | null | undefined)[]): string {
  return cells.map(csvCell).join(",");
}

/** Markdown 表格单元格：转义管道符;null → "—"（缺值口径与 CSV 一致）。 */
function mdCell(v: string | number | null | undefined): string {
  if (v == null) return "—";
  return String(v).replace(/\|/g, "\\|");
}

/** 报告公共口径声明（CSV/Markdown 同源;export-design 原则：口径必须随文件走）。 */
const REPORT_CAVEATS: string[] = [
  "数据源=事件档案（ClickHouse inference_records,旁路写允许降级丢行）;费用以 PG 账本为准,本报告不含金额",
  "时区=Asia/Shanghai（UTC+8）;时延缺值（NULL）导出为空/—,不按 0 计",
  "分布维各取调用量 Top 50（后端上限）;溢出部分在「路由形态占比」按「其他」列示",
];

function bucketLabel(b: RetentionBucket): string {
  return b === "hour" ? "按小时" : "按自然日";
}

function periodLabel(snap: SummarySnapshot): string {
  return `${snap.fromLabel ?? "（不设下界）"} ～ ${snap.toLabel ?? "（至今）"}`;
}

/** 报告头的过滤条件行（导出元数据=过滤条件,export-design 原则）。 */
function filterRows(snap: SummarySnapshot): [string, string][] {
  const f = snap.filters;
  const all: [string, string | undefined][] = [
    ["模型", f.model],
    ["供应商", f.provider],
    ["部门 team", f.team_id],
    ["项目 project", f.project_id],
    ["密钥 vkey", f.virtual_key_id],
  ];
  return all.filter((kv): kv is [string, string] => Boolean(kv[1]));
}

/** 文件名期间段：`2026-06-10T15:30+08:00` → `20260610-1530`;未设界 → fallback。 */
function fileStamp(label: string | null, fallback: string): string {
  if (!label) return fallback;
  return label.slice(0, 16).replace(/[-:]/g, "").replace("T", "-");
}

function summaryFileName(snap: SummarySnapshot, ext: string): string {
  return `fflocore-dataflow-summary_${snap.org}_${fileStamp(snap.fromLabel, "all")}_${fileStamp(
    snap.toLabel,
    "now",
  )}.${ext}`;
}

/** 汇总报告 CSV（UTF-8 BOM + CRLF,Excel 直开不乱码;分节单文件——报告预设而非数据馈送）。 */
function buildSummaryCsv(snap: SummarySnapshot, data: RetentionSummary): string {
  const t = data.totals;
  const lines: string[] = [];
  lines.push(csvRow("报告", "数据流程汇总报告"));
  lines.push(csvRow("组织", snap.org));
  lines.push(csvRow("期间", periodLabel(snap)));
  lines.push(csvRow("桶粒度", `${bucketLabel(snap.bucket)}（Asia/Shanghai）`));
  lines.push(csvRow("生成时间", shanghaiNowIso()));
  for (const [k, v] of filterRows(snap)) lines.push(csvRow(`过滤·${k}`, v));
  for (const c of REPORT_CAVEATS) lines.push(csvRow("口径", c));
  lines.push("");
  lines.push(csvRow("[总量]"));
  lines.push(
    csvRow(
      "调用量",
      "输入 token",
      "输出 token",
      "缓存读 token",
      "缓存写 token",
      "token 总量",
      "平均时延 ms",
      "P50 时延 ms",
      "P95 时延 ms",
    ),
  );
  lines.push(
    csvRow(
      t.calls,
      t.input_tokens,
      t.output_tokens,
      t.cached_tokens,
      t.cache_write_tokens,
      sumTokens(t),
      t.avg_latency_ms,
      t.p50_latency_ms,
      t.p95_latency_ms,
    ),
  );
  lines.push("");
  lines.push(csvRow(`[时序 · ${bucketLabel(snap.bucket)}]`));
  lines.push(csvRow("时间（沪）", "调用量", "token 总量"));
  for (const p of data.series) lines.push(csvRow(p.bucket, p.calls, p.tokens));
  lines.push("");
  lines.push(csvRow("[模型分布 · Top 50]"));
  lines.push(csvRow("模型", "调用量", "token 总量"));
  for (const r of data.by_model) lines.push(csvRow(r.key, r.calls, r.tokens));
  lines.push("");
  lines.push(csvRow("[供应商分布 · Top 50]"));
  lines.push(csvRow("供应商", "调用量", "token 总量"));
  for (const r of data.by_provider) lines.push(csvRow(r.key, r.calls, r.tokens));
  lines.push("");
  lines.push(csvRow("[路由决策分布 · Top 50]"));
  lines.push(csvRow("路由决策", "形态", "调用量", "token 总量"));
  for (const r of data.by_route_decision) {
    lines.push(csvRow(r.key, ROUTE_KIND_META[routeKindOf(r.key)].label, r.calls, r.tokens));
  }
  lines.push("");
  lines.push(csvRow("[路由形态占比]"));
  lines.push(csvRow("形态", "调用量", "占比 %"));
  const { segs, denom } = routeMix(data);
  for (const s of segs) {
    lines.push(csvRow(s.label, s.calls, ((s.calls / denom) * 100).toFixed(1)));
  }
  // 前缀 UTF-8 BOM（export-design 铁律：Excel 直开中文不乱码）。
  return `\uFEFF${lines.join("\r\n")}\r\n`;
}

/** 汇总报告 Markdown（管理层汇报形态,结构对齐 export-design 预设 3 的报告头/KPI/附口径）。 */
function buildSummaryMarkdown(snap: SummarySnapshot, data: RetentionSummary): string {
  const t = data.totals;
  const L: string[] = [];
  L.push("# 数据流程汇总报告", "");
  L.push(`- 组织：${snap.org}`);
  L.push(`- 期间：${periodLabel(snap)}`);
  L.push(`- 桶粒度：${bucketLabel(snap.bucket)}（Asia/Shanghai）`);
  L.push(`- 生成时间：${shanghaiNowIso()}`);
  for (const [k, v] of filterRows(snap)) L.push(`- 过滤·${k}：${v}`);
  for (const c of REPORT_CAVEATS) L.push(`- 口径：${c}`);
  L.push("", "## 总量", "");
  L.push("| 指标 | 值 |", "| --- | ---: |");
  L.push(`| 调用量 | ${fmtInt(t.calls)} |`);
  L.push(`| 输入 token | ${fmtInt(t.input_tokens)} |`);
  L.push(`| 输出 token | ${fmtInt(t.output_tokens)} |`);
  L.push(`| 缓存读 token | ${fmtInt(t.cached_tokens)} |`);
  L.push(`| 缓存写 token | ${fmtInt(t.cache_write_tokens)} |`);
  L.push(`| token 总量（输入+输出） | ${fmtInt(sumTokens(t))} |`);
  L.push(`| 平均时延 ms | ${mdCell(t.avg_latency_ms)} |`);
  L.push(`| P50 时延 ms | ${mdCell(t.p50_latency_ms)} |`);
  L.push(`| P95 时延 ms | ${mdCell(t.p95_latency_ms)} |`);
  L.push("", `## 时序（${bucketLabel(snap.bucket)} · Asia/Shanghai）`, "");
  if (data.series.length === 0) {
    L.push("（无数据）");
  } else {
    L.push("| 时间（沪） | 调用量 | token 总量 |", "| --- | ---: | ---: |");
    for (const p of data.series) L.push(`| ${mdCell(p.bucket)} | ${fmtInt(p.calls)} | ${fmtInt(p.tokens)} |`);
  }
  const dimSection = (title: string, head: string, rows: RetentionDimRow[]) => {
    L.push("", `## ${title}（Top 50）`, "");
    if (rows.length === 0) {
      L.push("（无数据）");
      return;
    }
    L.push(`| ${head} | 调用量 | token 总量 |`, "| --- | ---: | ---: |");
    for (const r of rows) L.push(`| ${mdCell(r.key)} | ${fmtInt(r.calls)} | ${fmtInt(r.tokens)} |`);
  };
  dimSection("模型分布", "模型", data.by_model);
  dimSection("供应商分布", "供应商", data.by_provider);
  L.push("", "## 路由决策分布（Top 50）", "");
  if (data.by_route_decision.length === 0) {
    L.push("（无数据）");
  } else {
    L.push("| 路由决策 | 形态 | 调用量 | token 总量 |", "| --- | --- | ---: | ---: |");
    for (const r of data.by_route_decision) {
      L.push(
        `| ${mdCell(r.key)} | ${ROUTE_KIND_META[routeKindOf(r.key)].label} | ${fmtInt(r.calls)} | ${fmtInt(r.tokens)} |`,
      );
    }
  }
  L.push("", "## 路由形态占比", "");
  const { segs, denom } = routeMix(data);
  if (denom === 0) {
    L.push("（无调用）");
  } else {
    L.push("| 形态 | 调用量 | 占比 |", "| --- | ---: | ---: |");
    for (const s of segs) {
      L.push(`| ${mdCell(s.label)} | ${fmtInt(s.calls)} | ${((s.calls / denom) * 100).toFixed(1)}% |`);
    }
  }
  return `${L.join("\n")}\n`;
}

/** Blob 触发浏览器下载（一期纯客户端导出,零后端;见 console-export-design.md §三）。 */
function downloadText(filename: string, mime: string, text: string): void {
  const url = URL.createObjectURL(new Blob([text], { type: mime }));
  const a = document.createElement("a");
  a.href = url;
  a.download = filename;
  a.click();
  URL.revokeObjectURL(url);
}

// ──────────────── M5 · B6 导出（JSONL 供料,指针式;原文仍走逐 trace replay）────────────────

/** 一次导出封顶页数（每页 ≤500 行）：触顶仍有游标 = 提示收窄,绝不无界拉爆 CH / 浏览器内存。 */
const MAX_EXPORT_PAGES = 50;
/** 每页拉满（后端 clamp ≤500）：少翻页 = 少审计噪音 + 少往返。 */
const EXPORT_PAGE_LIMIT = 500;

/** 一次导出的结果摘要（导出后回执卡用;manifest 同源）。 */
interface ExportResult {
  rows: number;
  pages: number;
  /** 触顶截断（仍有 next_cursor）= 切片未导全,须收窄过滤。 */
  truncated: boolean;
  schemaVersion: string;
  ttlDays: number;
  appliedFilter: RetentionHeuristicFilter | null;
}

function exportFileName(org: string): string {
  return `fflocore-dataflow-export_${org}_${fileStamp(shanghaiNowIso(), "now")}.jsonl`;
}

// ──────────────── M5 · 路由 ROI 报告（shadow→live 决策证据 + PG 账本估算节省）────────────────

/** shadow 决策串 `shadow:<from>→<to>` → {from,to}；非 shadow / 格式异常 → null。
 *  箭头 U+2192,对齐后端 RouteDecision::to_record_string（routing/types.rs:169）。 */
function parseShadowPair(key: string): { from: string; to: string } | null {
  if (!key.startsWith("shadow:")) return null;
  const body = key.slice("shadow:".length);
  const i = body.indexOf("→");
  if (i < 0) return null;
  const from = body.slice(0, i);
  const to = body.slice(i + 1);
  return from && to ? { from, to } : null;
}

/** 一条 shadow 建议（影子模式下「本会路由到 to」但实际直通 from;calls/tokens 取自汇总 by_route_decision）。 */
interface ShadowRow {
  raw: string;
  from: string;
  to: string;
  calls: number;
  tokens: number;
}

/** 从汇总抽 shadow 行,按调用量降序（决策证据：量大的建议先看）。 */
function shadowRows(data: RetentionSummary): ShadowRow[] {
  const out: ShadowRow[] = [];
  for (const r of data.by_route_decision) {
    const p = parseShadowPair(r.key);
    if (p) out.push({ raw: r.key, from: p.from, to: p.to, calls: r.calls, tokens: r.tokens });
  }
  return out.sort((a, b) => b.calls - a.calls);
}

/** 每模型每币种「每调用混合均价」(PG total_cost / requests)。用 calls 基数（CH/PG 同口径）相乘估金额——
 *  calls 无口径歧义，两侧恒同（CH/PG 的 token 列现已同为 input+output，但金额估算沿用 calls 基数不变）。
 *  CostResponse 已按 key×currency 分桶,直接取均价。 */
type UnitByCurrency = Map<string, number>;
function perCallUnitCosts(cost: CostResponse): Map<string, UnitByCurrency> {
  const m = new Map<string, UnitByCurrency>();
  for (const b of cost.buckets) {
    if (b.currency == null || b.total_cost == null || b.requests <= 0) continue;
    const byCur = m.get(b.key) ?? new Map<string, number>();
    byCur.set(b.currency, b.total_cost / b.requests);
    m.set(b.key, byCur);
  }
  return m;
}

/** PG 同期实际花费（每币种合计,基线"现在花多少"）。 */
function periodSpend(cost: CostResponse): Map<string, number> {
  const m = new Map<string, number>();
  for (const b of cost.buckets) {
    if (b.currency == null || b.total_cost == null) continue;
    m.set(b.currency, (m.get(b.currency) ?? 0) + b.total_cost);
  }
  return m;
}

/** 单对金额估算（按币种）；正=节省,负=切 live 反而更贵。 */
interface PairSaving {
  currency: string;
  amount: number;
}

/** shadow 行 + 金额估算。`estimable=false` = from/to 任一在 PG 缺单价或无共同币种 → 不估金额（非零节省）。 */
interface ShadowRoi extends ShadowRow {
  savings: PairSaving[];
  estimable: boolean;
}

/** 给 shadow 行附金额估算（units=null 表示未拉 PG 账本,全不估）。 */
function annotateRoi(rows: ShadowRow[], units: Map<string, UnitByCurrency> | null): ShadowRoi[] {
  return rows.map((r) => {
    if (!units) return { ...r, savings: [], estimable: false };
    const fromU = units.get(r.from);
    const toU = units.get(r.to);
    if (!fromU || !toU) return { ...r, savings: [], estimable: false };
    const savings: PairSaving[] = [];
    for (const [cur, fromPerCall] of fromU) {
      const toPerCall = toU.get(cur);
      if (toPerCall == null) continue;
      savings.push({ currency: cur, amount: r.calls * (fromPerCall - toPerCall) });
    }
    return { ...r, savings, estimable: savings.length > 0 };
  });
}

/** 汇总每币种总估算节省（仅 estimable 行）。 */
function totalSavings(rows: ShadowRoi[]): Map<string, number> {
  const m = new Map<string, number>();
  for (const r of rows) {
    for (const s of r.savings) m.set(s.currency, (m.get(s.currency) ?? 0) + s.amount);
  }
  return m;
}

/** 金额展示：保 2–6 位小数（单价常为分级小数,过度截断会归零失真）。 */
function fmtMoney(n: number): string {
  return n.toLocaleString("en-US", { minimumFractionDigits: 2, maximumFractionDigits: 6 });
}

/** 每币种金额 Map → `"12.34 usd · 5.00 cny"`;空 → "—"。 */
function fmtMoneyMap(m: Map<string, number>): string {
  if (m.size === 0) return "—";
  return Array.from(m.entries())
    .map(([cur, amt]) => `${fmtMoney(amt)} ${cur}`)
    .join(" · ");
}

/** ROI 报告快照：决策证据（恒有）+ 金额（拉 PG 账本后才有）。导出与卡片共用同一份数据。 */
interface RoiReport {
  org: string;
  fromLabel: string | null;
  toLabel: string | null;
  totalCalls: number;
  rows: ShadowRoi[];
  /** shadow 调用合计。 */
  shadowCalls: number;
  /** 是否已拉 PG 账本（决定金额段是否成文）。 */
  costFetched: boolean;
  spend: Map<string, number> | null;
  savings: Map<string, number>;
}

const ROI_CAVEATS: string[] = [
  "shadow 行=影子模式下「本会路由到 to」但实际直通 from 的调用（route_decision 前缀 shadow:）;切 live 后这些将改写至 to",
  "估算节省=调用数 ×（from 每调用均价 − to 每调用均价）;每调用均价取自 PG 账本同期实际花费 / 请求数（非刊例价,§7.1）",
  "每调用均价是混合粗略代理（含输入/输出/缓存,且 shadow 调用未必为均值体量）;币种不折算,跨币种对不估",
  "to 模型在影子模式从未真打 → 同期 PG 账本常无其计费数据 → 该对标「无同期账本单价不估」（是不可估,非零节省）",
  "单价取自该组织同期全量 PG 账本（按模型）,不随汇总的部门/项目/密钥/模型过滤收窄——单价是模型级属性,全量更稳",
  "费用口径=PG 账本;事件量口径=CH 事件档案;两者行数允许不一致",
];

function roiFileName(r: RoiReport): string {
  return `fflocore-dataflow-roi_${r.org}_${fileStamp(r.fromLabel, "all")}_${fileStamp(
    r.toLabel,
    "now",
  )}`;
}

/** ROI 报告 CSV（UTF-8 BOM + CRLF;决策证据恒有,金额段仅在已拉账本时成文）。 */
function buildRoiCsv(r: RoiReport): string {
  const ratio = r.totalCalls > 0 ? (r.shadowCalls / r.totalCalls) * 100 : 0;
  const L: string[] = [];
  L.push(csvRow("报告", "路由 ROI 报告（shadow→live 决策证据）"));
  L.push(csvRow("组织", r.org));
  L.push(csvRow("期间", `${r.fromLabel ?? "（不设下界）"} ～ ${r.toLabel ?? "（至今）"}`));
  L.push(csvRow("生成时间", shanghaiNowIso()));
  L.push(csvRow("总调用量", r.totalCalls));
  L.push(csvRow("shadow 建议调用量", r.shadowCalls));
  L.push(csvRow("建议改写占比 %", ratio.toFixed(1)));
  L.push(
    csvRow("同期实际花费(PG)", r.costFetched && r.spend ? fmtMoneyMap(r.spend) : "未拉取 PG 账本"),
  );
  L.push(
    csvRow("估算总节省", r.costFetched ? fmtMoneyMap(r.savings) : "未拉取 PG 账本（决策证据见下表）"),
  );
  for (const c of ROI_CAVEATS) L.push(csvRow("口径", c));
  L.push("");
  L.push(csvRow("[shadow 建议明细 · 按调用量降序]"));
  L.push(csvRow("原模型 from", "建议模型 to", "调用量", "token 总量", "估算节省", "金额可估"));
  for (const row of r.rows) {
    const sav = r.costFetched
      ? row.estimable
        ? row.savings.map((s) => `${fmtMoney(s.amount)} ${s.currency}`).join(" · ")
        : "无同期账本单价不估"
      : "—";
    L.push(
      csvRow(row.from, row.to, row.calls, row.tokens, sav, r.costFetched ? (row.estimable ? "是" : "否") : "—"),
    );
  }
  // 前缀 UTF-8 BOM（export-design 铁律：Excel 直开中文不乱码）。
  return `\uFEFF${L.join("\r\n")}\r\n`;
}

/** ROI 报告 Markdown（管理层汇报形态;shadow→live 决策证据 + 估算节省）。 */
function buildRoiMarkdown(r: RoiReport): string {
  const ratio = r.totalCalls > 0 ? (r.shadowCalls / r.totalCalls) * 100 : 0;
  const L: string[] = [];
  L.push("# 路由 ROI 报告（shadow→live 决策证据）", "");
  L.push(`- 组织：${r.org}`);
  L.push(`- 期间：${r.fromLabel ?? "（不设下界）"} ～ ${r.toLabel ?? "（至今）"}`);
  L.push(`- 生成时间：${shanghaiNowIso()}`);
  L.push(`- 总调用量：${fmtInt(r.totalCalls)}`);
  L.push(`- shadow 建议调用量：${fmtInt(r.shadowCalls)}`);
  L.push(`- 建议改写占比：${ratio.toFixed(1)}%`);
  L.push(
    `- 同期实际花费（PG 账本）：${r.costFetched && r.spend ? fmtMoneyMap(r.spend) : "未拉取 PG 账本"}`,
  );
  L.push(`- 估算总节省：${r.costFetched ? fmtMoneyMap(r.savings) : "未拉取 PG 账本（决策证据见下表）"}`);
  for (const c of ROI_CAVEATS) L.push(`- 口径：${c}`);
  L.push("", "## shadow 建议明细（按调用量降序）", "");
  if (r.rows.length === 0) {
    L.push("（当前期间无 shadow 建议——路由未在影子模式运行,或无差异建议）");
  } else {
    L.push("| 原模型 from | 建议模型 to | 调用量 | token 总量 | 估算节省 |", "| --- | --- | ---: | ---: | ---: |");
    for (const row of r.rows) {
      const sav = r.costFetched
        ? row.estimable
          ? row.savings.map((s) => `${fmtMoney(s.amount)} ${s.currency}`).join(" · ")
          : "无同期账本单价不估"
        : "—";
      L.push(`| ${mdCell(row.from)} | ${mdCell(row.to)} | ${fmtInt(row.calls)} | ${fmtInt(row.tokens)} | ${sav} |`);
    }
  }
  return `${L.join("\n")}\n`;
}

/** 产生当前结果集的查询快照：翻页/回放沿用,避免表单改动导致游标错配（对齐 Usage 的 Loaded 模式）。 */
interface Snapshot {
  org: string;
  filters: RetentionSearchFilters;
}

/** 数据流程视图（M1+M2）：共用一套收窄维表单,双 tab 切「请求日志」（keyset 检索 + 详情/回放）
 *  与「汇总报告」（CH 聚合 + 报告导出）。 */
export function DataFlowView({
  settings,
  role,
  lockedOrg,
}: {
  settings: Settings;
  role: Role;
  /** 租户 Owner 登录态：锁定到本组织（Step 2c→Owner 直读本组织内容）；平台身份为 undefined。 */
  lockedOrg?: string;
}) {
  // 租户 Owner 是唯一能进数据流程的租户角色（导航 tenantCap=read_content 已挡掉租户运维/审计）。据此锁 org
  // 到本组织、隐藏平台专属 tab（留存设置读全局 retention-config / 合规删除均平台专属，owner 会 403）。
  const isOwner = role === "owner";
  const [orgList, setOrgList] = useState<TenantOrgInfo[]>([]);
  const [orgsError, setOrgsError] = useState<string | null>(null);

  const [tab, setTab] = useState<"logs" | "summary" | "settings" | "compliance">(
    "logs",
  );

  const [org, setOrg] = useState(lockedOrg ?? "");
  const [model, setModel] = useState("");
  const [provider, setProvider] = useState("");
  const [team, setTeam] = useState("");
  const [project, setProject] = useState("");
  const [vkey, setVkey] = useState("");
  // 默认近 24h（spec §B1）：无界首查会扫全留存期、丢日分区裁剪——默认必须有下界,截止留空=至今。
  const [from, setFrom] = useState(() => shanghaiLocalInput(Date.now() - 24 * 3600 * 1000));
  const [to, setTo] = useState("");
  const [limit, setLimit] = useState(100);
  const [bucket, setBucket] = useState<RetentionBucket>("hour");

  const [busy, setBusy] = useState(false);
  const [moreBusy, setMoreBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  /** 503 = 网关未配 CH：是部署形态不是故障,引导卡而非报错红屏（spec §B1 错误态分支）。 */
  const [unconfigured, setUnconfigured] = useState(false);
  const [rows, setRows] = useState<RetentionRecordMeta[]>([]);
  const [cursor, setCursor] = useState<RetentionCursor | null>(null);
  const [snap, setSnap] = useState<Snapshot | null>(null);
  const [openTrace, setOpenTrace] = useState<string | null>(null);

  // 汇总 tab 独立结果态（与日志 tab 不串扰;两 tab 可各持一份已加载结果来回切看）。
  const [sumBusy, setSumBusy] = useState(false);
  const [sumError, setSumError] = useState<string | null>(null);
  const [sumUnconfigured, setSumUnconfigured] = useState(false);
  const [sumData, setSumData] = useState<RetentionSummary | null>(null);
  const [sumSnap, setSumSnap] = useState<SummarySnapshot | null>(null);

  // B6 导出（请求日志 tab）：两个机械启发式 + 翻页累积态;绑当前检索快照（snap）的切片。
  const [exMinOut, setExMinOut] = useState("");
  const [exExclude, setExExclude] = useState("");
  const [exBusy, setExBusy] = useState(false);
  const [exError, setExError] = useState<string | null>(null);
  /** 403 mining_not_opted_in：该 org 未开启 P5 挖掘授权——引导卡而非报错（区别于角色 403）。 */
  const [exNotOptedIn, setExNotOptedIn] = useState(false);
  const [exResult, setExResult] = useState<ExportResult | null>(null);

  // 路由 ROI（汇总报告 tab）：决策证据从 sumData 现算;金额需另拉 PG 同期账本（绑 sumSnap 期间）。
  const [roiCost, setRoiCost] = useState<CostResponse | null>(null);
  const [roiCostBusy, setRoiCostBusy] = useState(false);
  const [roiCostErr, setRoiCostErr] = useState<string | null>(null);

  // 组织清单（datalist 选择源,拉不到可手填——对齐审计页模式）。Owner 锁定本组织 → 不拉全局清单
  //（GET /admin/orgs 平台专属,owner 会 403）。
  useEffect(() => {
    if (!settings.adminToken || lockedOrg) {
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

  // Owner 登录态：org 锁定到本组织（随 lockedOrg 同步；后端 F45 谓词也强制只能读本组织）。
  useEffect(() => {
    if (lockedOrg) setOrg(lockedOrg);
  }, [lockedOrg]);

  // 过滤建议：从已加载行抽取去重值（以观测值为源,无结果时回退手填）。
  const suggest = useMemo(() => {
    const uniq = (vals: string[]) => Array.from(new Set(vals.filter(Boolean))).sort();
    return {
      models: uniq(rows.map((r) => r.model)),
      providers: uniq(rows.map((r) => r.provider)),
      teams: uniq(rows.map((r) => r.team_id)),
      projects: uniq(rows.map((r) => r.project_id)),
      vkeys: uniq(rows.map((r) => r.virtual_key_id)),
    };
  }, [rows]);

  /** 共享收窄维（请求日志与汇总同一套表单切出两种视图,口径天然一致）。 */
  function readDims() {
    return {
      model: model.trim() || undefined,
      provider: provider.trim() || undefined,
      team_id: team.trim() || undefined,
      project_id: project.trim() || undefined,
      virtual_key_id: vkey.trim() || undefined,
      from_ts: shanghaiToChUtc(from),
      to_ts: shanghaiToChUtc(to),
    };
  }

  function readFilters(): RetentionSearchFilters {
    return { ...readDims(), limit };
  }

  async function search() {
    const o = org.trim();
    if (!o) {
      setError("请填写组织 ID（org_id）—— 留存按组织行级隔离,须指定检索哪个组织。");
      return;
    }
    setBusy(true);
    setError(null);
    setUnconfigured(false);
    setOpenTrace(null);
    // 新检索 = 新切片：清掉上轮导出回执/错误/未授权态（导出绑 snap,口径须随切片走）。
    setExResult(null);
    setExError(null);
    setExNotOptedIn(false);
    const filters = readFilters();
    try {
      const page = await searchRetention(settings, o, filters);
      setRows(page.rows);
      setCursor(page.next_cursor);
      setSnap({ org: o, filters });
    } catch (err) {
      setRows([]);
      setCursor(null);
      setSnap(null);
      if (err instanceof GatewayError && err.status === 503) {
        setUnconfigured(true);
      } else {
        setError(err instanceof Error ? err.message : String(err));
      }
    } finally {
      setBusy(false);
    }
  }

  /** 汇总查询（B3）：聚合下推 CH 一次全返,无分页语义;错误态独立,不与日志 tab 串扰。 */
  async function summarize() {
    const o = org.trim();
    if (!o) {
      setSumError("请填写组织 ID（org_id）—— 留存按组织行级隔离,须指定汇总哪个组织。");
      return;
    }
    setSumBusy(true);
    setSumError(null);
    setSumUnconfigured(false);
    // 新汇总 = 新期间：上轮拉的 PG 账本作废（金额须随期间走,否则口径漂移）。
    setRoiCost(null);
    setRoiCostErr(null);
    const filters: RetentionSummaryFilters = { ...readDims(), bucket };
    try {
      const data = await getRetentionSummary(settings, o, filters);
      setSumData(data);
      setSumSnap({
        org: o,
        filters,
        bucket,
        fromLabel: shanghaiIsoLabel(from),
        toLabel: shanghaiIsoLabel(to),
      });
    } catch (err) {
      setSumData(null);
      setSumSnap(null);
      if (err instanceof GatewayError && err.status === 503) {
        setSumUnconfigured(true);
      } else {
        setSumError(err instanceof Error ? err.message : String(err));
      }
    } finally {
      setSumBusy(false);
    }
  }

  /** 表单回车触发当前 tab 的查询。 */
  function runActive() {
    if (tab === "logs") {
      search();
    } else {
      summarize();
    }
  }

  /** keyset 单向续传：沿查询快照 + 上页游标追加（「加载更多」）。 */
  async function loadMore() {
    if (!snap || !cursor) return;
    setMoreBusy(true);
    setError(null);
    try {
      const page = await searchRetention(settings, snap.org, { ...snap.filters, cursor });
      setRows((cur) => [...cur, ...page.rows]);
      setCursor(page.next_cursor);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setMoreBusy(false);
    }
  }

  /** B6 导出当前切片：用检索快照 snap 的收窄维 + 两机械启发式,循环翻页 export（封顶 MAX_EXPORT_PAGES）,
   *  客户端拼 JSONL（首行 manifest + 每行一条记录）下载。403 mining_not_opted_in → 引导卡。 */
  async function doExport() {
    if (!snap) return;
    const raw = exMinOut.trim();
    let minOut: number | undefined;
    if (raw !== "") {
      const n = Number(raw);
      if (!Number.isInteger(n) || n < 0) {
        setExError("min_output_tokens 须为非负整数（剔 output_tokens 低于此值的低 token 调用）。");
        return;
      }
      minOut = n;
    }
    setExBusy(true);
    setExError(null);
    setExNotOptedIn(false);
    setExResult(null);
    const base: RetentionExportFilters = {
      ...snap.filters,
      limit: EXPORT_PAGE_LIMIT,
      cursor: undefined,
      min_output_tokens: minOut,
      exclude_finish_reasons: exExclude.trim() || undefined,
    };
    const all: RetentionRecordMeta[] = [];
    let cur: RetentionCursor | null = null;
    let pages = 0;
    let applied: RetentionHeuristicFilter | null = null;
    let schemaVersion = "";
    let ttlDays = 0;
    try {
      do {
        const page = await exportRetention(settings, snap.org, {
          ...base,
          cursor: cur ?? undefined,
        });
        all.push(...page.rows);
        applied = page.applied_filter;
        schemaVersion = page.schema_version;
        ttlDays = page.source_retention_ttl_days;
        cur = page.next_cursor;
        pages += 1;
      } while (cur && pages < MAX_EXPORT_PAGES);
      const truncated = Boolean(cur);
      // 首行 manifest（provenance 随文件走：版本/TTL/启发式/期间/计数）+ 每行一条记录（纯 JSONL 供料）。
      const manifest = {
        _manifest: true,
        schema_version: schemaVersion,
        source_retention_ttl_days: ttlDays,
        org_id: snap.org,
        applied_filter: applied,
        from_ts: snap.filters.from_ts ?? null,
        to_ts: snap.filters.to_ts ?? null,
        exported_rows: all.length,
        pages,
        truncated,
        generated_at: shanghaiNowIso(),
      };
      const lines = [JSON.stringify(manifest), ...all.map((r) => JSON.stringify(r))];
      downloadText(
        exportFileName(snap.org),
        "application/x-ndjson;charset=utf-8",
        `${lines.join("\n")}\n`,
      );
      setExResult({ rows: all.length, pages, truncated, schemaVersion, ttlDays, appliedFilter: applied });
    } catch (err) {
      if (err instanceof GatewayError && err.status === 403 && err.code === "mining_not_opted_in") {
        setExNotOptedIn(true);
      } else if (err instanceof GatewayError && err.status === 503) {
        setExError("网关未配置内容留存（FFLOCORE_CLICKHOUSE_URL），无留存可导出。");
      } else {
        setExError(err instanceof Error ? err.message : String(err));
      }
    } finally {
      setExBusy(false);
    }
  }

  /** ROI 金额段：拉 PG 同期账本（按模型,全量不收窄——单价是模型级属性）。失败/403 不挡决策证据,仅金额缺位。 */
  async function fetchRoiCost() {
    if (!sumSnap) return;
    setRoiCostBusy(true);
    setRoiCostErr(null);
    try {
      const cost = await getCost(settings, sumSnap.org, "model", {
        since: sumSnap.fromLabel ?? undefined,
        until: sumSnap.toLabel ?? undefined,
      });
      setRoiCost(cost);
    } catch (err) {
      setRoiCost(null);
      setRoiCostErr(err instanceof Error ? err.message : String(err));
    } finally {
      setRoiCostBusy(false);
    }
  }

  // ROI 派生数据（决策证据恒算自 sumData;金额随 roiCost 在则附）。
  const roiUnits = useMemo(() => (roiCost ? perCallUnitCosts(roiCost) : null), [roiCost]);
  const roiBase = useMemo(() => (sumData ? shadowRows(sumData) : []), [sumData]);
  const roiRows = useMemo(() => annotateRoi(roiBase, roiUnits), [roiBase, roiUnits]);
  const roiShadowCalls = useMemo(() => roiBase.reduce((a, r) => a + r.calls, 0), [roiBase]);
  const roiReport: RoiReport | null = useMemo(() => {
    if (!sumSnap || !sumData) return null;
    return {
      org: sumSnap.org,
      fromLabel: sumSnap.fromLabel,
      toLabel: sumSnap.toLabel,
      totalCalls: sumData.totals.calls,
      rows: roiRows,
      shadowCalls: roiShadowCalls,
      costFetched: roiCost != null,
      spend: roiCost ? periodSpend(roiCost) : null,
      savings: totalSavings(roiRows),
    };
  }, [sumSnap, sumData, roiRows, roiShadowCalls, roiCost]);

  const colSpan = 8;

  return (
    <div className="view">
      <header className="view-head">
        <div>
          <h1>数据流程</h1>
          <p className="view-sub">
            内容留存事件档案（ClickHouse）：请求日志 · 路由决策 · 原文回放 · 汇总报告。
            费用口径在「用量统计」（PG 账本）,本页不展示金额。
          </p>
        </div>
        <Badge tone="info">数据生命周期(operator+) · 内容读取须 break-glass · 读取留痕</Badge>
      </header>

      {!settings.adminToken && (
        <ErrorBox>
          未配置 <strong>Admin Token</strong>。留存管理须经控制面 admin bearer 门,
          请到「设置」填入网关的 <code>FFLOCORE_ADMIN_TOKEN</code>（或对应角色 token）。
        </ErrorBox>
      )}

      {/* ADR 0014 D-PRIV：平台侧检索/回放=内容读取走 break-glass,非角色能力,缺内容令牌会 403。
          但组织 Owner 直读本组织内容是常驻能力(Step 2c→Owner 直读),不依赖该令牌 → 对 owner 不提示。 */}
      {tab === "logs" && settings.adminToken && !settings.contentReadToken && !isOwner && (
        <ErrorBox>
          检索 / 原文回放属<strong>内容读取</strong>，须独立的 <strong>内容读取令牌 (break-glass)</strong>——
          平台侧任何角色（含超管）的管理密钥读留存内容均 403（ADR 0014 D-PRIV）。静态令牌已废弃：请到
          <strong>「内容读取」</strong>页对本组织发起请求 → 该组织 Owner 审批 → 在申请记录里取回一把
          <code>bgk_…</code> key，粘到「设置」的<strong>内容读取令牌</strong>即可读（窗口过期自动失效）；汇总报告 / 留存设置等元数据不受此限。
        </ErrorBox>
      )}

      {/* tab（spec §5.1 页内结构）：请求日志(B1/B2) / 汇总报告(B3) / 留存设置(B4a 内省 + B4b 热切) /
          合规操作(B5,superadmin 专属——非超管视图角色不渲染该 tab,服务端再以 superadmin 档强制)。 */}
      <div
        className="protocol-tabs"
        style={{
          gridTemplateColumns: `repeat(${role === "superadmin" ? 4 : isOwner ? 2 : 3}, minmax(0, 1fr))`,
          maxWidth: role === "superadmin" ? 900 : isOwner ? 480 : 720,
        }}
      >
        <button
          type="button"
          className={`ptab${tab === "logs" ? " is-active" : ""}`}
          onClick={() => setTab("logs")}
        >
          <span className="ptab-label">请求日志</span>
          <span className="ptab-endpoint">检索 · 详情 · 回放</span>
        </button>
        <button
          type="button"
          className={`ptab${tab === "summary" ? " is-active" : ""}`}
          onClick={() => setTab("summary")}
        >
          <span className="ptab-label">汇总报告</span>
          <span className="ptab-endpoint">聚合统计 · 导出</span>
        </button>
        {/* 留存设置读全局 retention-config（平台专属）→ 对租户 Owner 隐藏（owner 会 403）。 */}
        {!isOwner && (
          <button
            type="button"
            className={`ptab${tab === "settings" ? " is-active" : ""}`}
            onClick={() => setTab("settings")}
          >
            <span className="ptab-label">留存设置</span>
            <span className="ptab-endpoint">档位 · opt-in · guardrail（operator+ 可热切）</span>
          </button>
        )}
        {role === "superadmin" && (
          <button
            type="button"
            className={`ptab${tab === "compliance" ? " is-active" : ""}`}
            onClick={() => setTab("compliance")}
          >
            <span className="ptab-label">合规操作</span>
            <span className="ptab-endpoint">GDPR 删除（superadmin）</span>
          </button>
        )}
      </div>

      {!isOwner && tab === "settings" && <RetentionSettingsTab settings={settings} role={role} />}
      {tab === "compliance" && (
        <ComplianceOpsTab settings={settings} role={role} />
      )}

      {(tab === "logs" || tab === "summary") && (
        <Card title="检索条件">
        <div className="form">
          <div className="grid grid-3">
            <Field
              label="组织 ID（org_id,必填）"
              hint={
                orgsError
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
                mono
                onEnter={runActive}
                ariaLabel="组织 org_id"
              />
            </Field>
            <Field label="模型（可选）" hint="检索后可下拉选已出现的值">
              <Combobox
                value={model}
                onChange={setModel}
                options={suggest.models.map((v) => ({ value: v }))}
                placeholder="（不填 = 不过滤）"
                mono
                onEnter={runActive}
                ariaLabel="模型"
              />
            </Field>
            <Field label="供应商（可选）" hint="检索后可下拉选已出现的值">
              <Combobox
                value={provider}
                onChange={setProvider}
                options={suggest.providers.map((v) => ({ value: v }))}
                placeholder="（不填 = 不过滤）"
                mono
                onEnter={runActive}
                ariaLabel="供应商"
              />
            </Field>
          </div>
          <div className="grid grid-3">
            <Field label="部门 team（可选）">
              <Combobox
                value={team}
                onChange={setTeam}
                options={suggest.teams.map((v) => ({ value: v }))}
                placeholder="（不填 = 不过滤）"
                mono
                onEnter={runActive}
                ariaLabel="部门 team"
              />
            </Field>
            <Field label="项目 project（可选）">
              <Combobox
                value={project}
                onChange={setProject}
                options={suggest.projects.map((v) => ({ value: v }))}
                placeholder="（不填 = 不过滤）"
                mono
                onEnter={runActive}
                ariaLabel="项目 project"
              />
            </Field>
            <Field label="密钥 vkey（可选）">
              <Combobox
                value={vkey}
                onChange={setVkey}
                options={suggest.vkeys.map((v) => ({ value: v }))}
                placeholder="（不填 = 不过滤）"
                mono
                onEnter={runActive}
                ariaLabel="密钥 vkey"
              />
            </Field>
          </div>
          <div className="grid grid-3">
            <Field label="起始时间" hint="沪时区（Asia/Shanghai）;默认近 24h,清空=不设下界">
              <input
                className="input"
                type="datetime-local"
                value={from}
                onChange={(e) => setFrom(e.target.value)}
              />
            </Field>
            <Field label="截止时间（可选）" hint="沪时区;留空=至今">
              <input
                className="input"
                type="datetime-local"
                value={to}
                onChange={(e) => setTo(e.target.value)}
              />
            </Field>
            {tab === "logs" ? (
              <Field label="每页条数 limit" hint="默认 100,后端上限 500">
                <input
                  className="input mono"
                  type="number"
                  min={1}
                  max={500}
                  value={limit}
                  onChange={(e) => setLimit(Number(e.target.value) || 100)}
                />
              </Field>
            ) : (
              <Field label="时序桶粒度" hint="hour=整点对齐 / day=沪自然日;汇总无分页语义">
                <select
                  className="input mono"
                  value={bucket}
                  onChange={(e) => setBucket(e.target.value as RetentionBucket)}
                >
                  <option value="hour">hour（按小时）</option>
                  <option value="day">day（按自然日）</option>
                </select>
              </Field>
            )}
          </div>
          <div className="form-actions">
            {tab === "logs" ? (
              <button className="btn btn-primary" onClick={search} disabled={busy}>
                {busy ? <Spinner label="检索中…" /> : "检索留存"}
              </button>
            ) : (
              <button className="btn btn-primary" onClick={summarize} disabled={sumBusy}>
                {sumBusy ? <Spinner label="聚合中…" /> : "生成汇总"}
              </button>
            )}
          </div>
        </div>
        </Card>
      )}

      {tab === "logs" && error && <ErrorBox>{error}</ErrorBox>}

      {tab === "logs" && unconfigured && (
        <Card title="留存未启用">
          <Empty>
            网关未配置内容留存（<code>FFLOCORE_CLICKHOUSE_URL</code>），当前没有事件档案可检索。
            配置 ClickHouse 并重启网关后，新推理将按各组织留存档位（off / metadata / full）自动落档，
            本页即可检索。
          </Empty>
        </Card>
      )}

      {tab === "logs" && snap && (
        <Card
          title="留存事件"
          subtitle={`组织 ID ${snap.org} · 已加载 ${rows.length} 条（时间倒序）· 点行展开详情/回放`}
        >
          {rows.length === 0 ? (
            <Empty>当前过滤条件下无留存记录。</Empty>
          ) : (
            <div className="table-wrap">
              <table className="table">
                <thead>
                  <tr>
                    <th>时刻（沪）</th>
                    <th>模型</th>
                    <th>供应商</th>
                    <th className="num">输入</th>
                    <th className="num">输出</th>
                    <th className="num">时延 ms</th>
                    <th>路由</th>
                    <th>档位</th>
                  </tr>
                </thead>
                <tbody>
                  {rows.map((r) => {
                    const isOpen = openTrace === r.trace_id;
                    const rb = routeBadge(r.route_decision);
                    return (
                      <Fragment key={r.trace_id}>
                        <tr
                          onClick={() => setOpenTrace(isOpen ? null : r.trace_id)}
                          style={{ cursor: "pointer" }}
                          title="点击展开详情"
                        >
                          <td className="mono nowrap">
                            {isOpen ? "▾ " : "▸ "}
                            {fmtChTs(r.ts)}
                          </td>
                          <td className="mono">{r.model}</td>
                          <td className="mono">
                            {r.provider || <span className="muted">unknown</span>}
                          </td>
                          <td className="num mono">{fmtInt(r.input_tokens)}</td>
                          <td className="num mono">{fmtInt(r.output_tokens)}</td>
                          <td className="num mono">
                            {r.latency_ms == null ? "—" : fmtInt(r.latency_ms)}
                          </td>
                          <td title={rb.title}>
                            <Badge tone={rb.tone}>{rb.label}</Badge>
                          </td>
                          <td>
                            <Badge tone={r.retention_tier === "full" ? "ok" : "muted"}>
                              {r.retention_tier}
                            </Badge>
                          </td>
                        </tr>
                        {isOpen && (
                          <DetailRow
                            settings={settings}
                            org={snap.org}
                            row={r}
                            colSpan={colSpan}
                          />
                        )}
                      </Fragment>
                    );
                  })}
                </tbody>
              </table>
            </div>
          )}
          {cursor && (
            <div className="form-actions" style={{ marginTop: 10 }}>
              <button className="btn" onClick={loadMore} disabled={moreBusy}>
                {moreBusy ? <Spinner label="加载中…" /> : "加载更多（keyset 续传）"}
              </button>
            </div>
          )}
        </Card>
      )}

      {/* B6 导出当前切片（P5 数据资产供料）：带现有过滤 + 两机械启发式,循环翻页 export 拼 JSONL 下载。
          指针式——无内容体,要原文仍走逐 trace 回放（刻意设计:批量拿内容必留逐条审计痕迹）。 */}
      {tab === "logs" && snap && (
        <Card
          title="导出当前切片（JSONL 供料）"
          subtitle="带上当前检索的组织/过滤/时间窗 + 两个机械启发式;循环翻页拉取,客户端拼 JSONL 下载（指针式·无内容体）"
        >
          <div className="form">
            <div className="grid grid-2">
              <Field
                label="min_output_tokens（可选）"
                hint="剔「低 token 调用」:仅留 output_tokens ≥ 此值;留空=不限"
              >
                <input
                  className="input mono"
                  type="number"
                  min={0}
                  placeholder="（不填 = 不剔低 token）"
                  value={exMinOut}
                  onChange={(e) => setExMinOut(e.target.value)}
                />
              </Field>
              <Field
                label="exclude_finish_reasons（可选）"
                hint="剔指定 finish_reason,逗号分隔（如 error,content_filter）;留空=不剔"
              >
                <input
                  className="input mono"
                  placeholder="error,content_filter"
                  value={exExclude}
                  onChange={(e) => setExExclude(e.target.value)}
                  spellCheck={false}
                  autoComplete="off"
                />
              </Field>
            </div>
            <div className="form-actions">
              <button className="btn btn-primary" onClick={doExport} disabled={exBusy}>
                {exBusy ? <Spinner label="导出中（翻页累积）…" /> : "导出当前切片（JSONL）"}
              </button>
            </div>
            <p className="note" style={{ margin: 0 }}>
              导出按 keyset 翻页累积,封顶 {MAX_EXPORT_PAGES} 页（每页 {EXPORT_PAGE_LIMIT} 行,约{" "}
              {fmtInt(MAX_EXPORT_PAGES * EXPORT_PAGE_LIMIT)} 行）;触顶会提示收窄。每页导出后端落
              retention.export 审计（target 带过滤指纹）。文件首行为 manifest（版本/TTL/启发式/计数）,
              其余每行一条记录。原文不在导出内——逐 trace「回放」才取回（留逐条审计痕迹）。
            </p>
          </div>

          {exError && <ErrorBox>{exError}</ErrorBox>}

          {exNotOptedIn && (
            <ErrorBox>
              该组织（{snap.org}）<strong>未开启 P5 数据挖掘授权</strong>,导出被拒（403
              mining_not_opted_in）。需在网关 <code>FFLOCORE_P5_MINING_OPTIN</code> 文件为该 org
              显式 opt-in；
              {role === "superadmin"
                ? "或在本页「留存设置」tab 为该组织打开「挖掘授权」开关（superadmin 可在线热切）。"
                : "在线开启须 superadmin 角色（「留存设置」tab 的挖掘授权开关）。"}
            </ErrorBox>
          )}

          {exResult && (
            <div className="form" style={{ marginTop: 4 }}>
              <p className="note" style={{ margin: 0 }}>
                <Badge tone="ok">已导出</Badge> {fmtInt(exResult.rows)} 条 · {exResult.pages} 页 ·
                schema {exResult.schemaVersion || "—"} · 源留存 TTL {exResult.ttlDays} 天。
                {exResult.appliedFilter &&
                  (exResult.appliedFilter.min_output_tokens != null ||
                    exResult.appliedFilter.exclude_finish_reasons.length > 0) && (
                    <>
                      {" "}
                      已应用启发式：
                      {exResult.appliedFilter.min_output_tokens != null &&
                        `min_output_tokens=${exResult.appliedFilter.min_output_tokens} `}
                      {exResult.appliedFilter.exclude_finish_reasons.length > 0 &&
                        `exclude=${exResult.appliedFilter.exclude_finish_reasons.join(",")}`}
                    </>
                  )}
              </p>
              {exResult.truncated && (
                <ErrorBox>
                  已达导出页上限（{MAX_EXPORT_PAGES} 页 / 约{" "}
                  {fmtInt(MAX_EXPORT_PAGES * EXPORT_PAGE_LIMIT)} 行）,本切片<strong>未导全</strong>。
                  请收窄时间窗或过滤条件后再导,确保拿到完整切片。
                </ErrorBox>
              )}
            </div>
          )}
        </Card>
      )}

      {tab === "summary" && (
        <>
          {sumError && <ErrorBox>{sumError}</ErrorBox>}

          {sumUnconfigured && (
            <Card title="留存未启用">
              <Empty>
                网关未配置内容留存（<code>FFLOCORE_CLICKHOUSE_URL</code>），当前没有事件档案可汇总。
                配置 ClickHouse 并重启网关后，新推理将按各组织留存档位（off / metadata / full）
                自动落档，本页即可汇总。
              </Empty>
            </Card>
          )}

          {!sumSnap && !sumUnconfigured && !sumError && (
            <Card title="汇总报告">
              <Empty>
                设定组织与时间窗后点「生成汇总」——聚合在 ClickHouse 侧完成,
                不受请求日志单页 500 行上限影响。
              </Empty>
            </Card>
          )}

          {sumSnap && sumData && (
            <>
              <p className="note" style={{ margin: 0 }}>
                组织 ID {sumSnap.org} · {periodLabel(sumSnap)} · {bucketLabel(sumSnap.bucket)}。
                每次汇总查询已记入审计日志（action = retention.summary,可在「治理 · 审计」检索）。
              </p>

              <SummaryKpis totals={sumData.totals} />

              <Card title="调用时序" subtitle={`${bucketLabel(sumSnap.bucket)} · Asia/Shanghai`}>
                <SummaryTrend series={sumData.series} bucket={sumSnap.bucket} />
              </Card>

              <div className="grid grid-2" style={{ alignItems: "start" }}>
                <Card title="路由形态占比" subtitle="直通 / 改写 / 影子 / 回落（按 route_decision 前缀归并）">
                  <RouteDonut data={sumData} />
                </Card>
                <Card title="路由决策分布" subtitle="原始决策串 · 调用量 Top 50">
                  <DimBars rows={sumData.by_route_decision} route />
                </Card>
              </div>

              <div className="grid grid-2" style={{ alignItems: "start" }}>
                <Card title="模型分布" subtitle="调用量 Top 50">
                  <DimBars rows={sumData.by_model} />
                </Card>
                <Card title="供应商分布" subtitle="调用量 Top 50">
                  <DimBars rows={sumData.by_provider} />
                </Card>
              </div>

              <Card
                title="导出报告"
                subtitle="纯客户端生成,导出当前已加载的聚合结果（CSV 带 UTF-8 BOM,Excel 直开不乱码）"
                actions={
                  <div style={{ display: "flex", gap: 8 }}>
                    <button
                      className="btn btn-sm"
                      onClick={() =>
                        downloadText(
                          summaryFileName(sumSnap, "csv"),
                          "text/csv;charset=utf-8",
                          buildSummaryCsv(sumSnap, sumData),
                        )
                      }
                    >
                      导出 CSV
                    </button>
                    <button
                      className="btn btn-sm"
                      onClick={() =>
                        downloadText(
                          summaryFileName(sumSnap, "md"),
                          "text/markdown;charset=utf-8",
                          buildSummaryMarkdown(sumSnap, sumData),
                        )
                      }
                    >
                      导出 Markdown
                    </button>
                  </div>
                }
              >
                <p className="note" style={{ margin: 0 }}>
                  报告头随附数据口径：事件档案（CH）非计费账本,不含金额;时区 Asia/Shanghai;
                  时延缺值导出为空/—,不按 0 计;分布维 Top 50 截断在「路由形态占比」按「其他」列示。
                </p>
              </Card>

              {/* 路由 ROI 报告预设（spec §3.4 / §6 B3）：shadow→live 决策证据 + PG 账本估算节省。
                  决策证据恒算自汇总（shadow: 前缀行）;金额段须另拉 PG 同期账本（§7.1 拍板 B:费用只从 PG 取）。 */}
              {roiReport && (
                <Card
                  title="路由 ROI（shadow → live 决策证据）"
                  subtitle="影子模式下「本会路由到的更省模型」vs 实际直通的对比 + 估算节省——切 live 的决策依据"
                  actions={
                    <div style={{ display: "flex", gap: 8 }}>
                      <button
                        className="btn btn-sm"
                        onClick={() =>
                          downloadText(
                            `${roiFileName(roiReport)}.csv`,
                            "text/csv;charset=utf-8",
                            buildRoiCsv(roiReport),
                          )
                        }
                      >
                        导出 ROI CSV
                      </button>
                      <button
                        className="btn btn-sm"
                        onClick={() =>
                          downloadText(
                            `${roiFileName(roiReport)}.md`,
                            "text/markdown;charset=utf-8",
                            buildRoiMarkdown(roiReport),
                          )
                        }
                      >
                        导出 ROI Markdown
                      </button>
                    </div>
                  }
                >
                  <div className="grid grid-3">
                    <div className="kpi">
                      <div className="kpi-label">shadow 建议调用量</div>
                      <div className="kpi-num">{fmtInt(roiReport.shadowCalls)}</div>
                      <p className="stat-target" style={{ marginTop: 6 }}>
                        总调用 {fmtInt(roiReport.totalCalls)}
                      </p>
                    </div>
                    <div className="kpi">
                      <div className="kpi-label">建议改写占比</div>
                      <div className="kpi-num">
                        {roiReport.totalCalls > 0
                          ? `${((roiReport.shadowCalls / roiReport.totalCalls) * 100).toFixed(1)}%`
                          : "—"}
                      </div>
                      <p className="stat-target" style={{ marginTop: 6 }}>
                        切 live 后将改写至更省模型
                      </p>
                    </div>
                    <div className="kpi">
                      <div className="kpi-label">估算总节省</div>
                      <div className="kpi-num" style={{ fontSize: 18 }}>
                        {roiReport.costFetched ? fmtMoneyMap(roiReport.savings) : "—"}
                      </div>
                      <p className="stat-target" style={{ marginTop: 6 }}>
                        {roiReport.costFetched && roiReport.spend
                          ? `同期实际花费 ${fmtMoneyMap(roiReport.spend)}`
                          : "拉取 PG 同期账本后估算"}
                      </p>
                    </div>
                  </div>

                  {roiBase.length === 0 ? (
                    <Empty>
                      当前期间无 shadow 建议——路由未在影子模式运行,或影子建议与实际一致（无差异）。
                      决策证据需路由处于 shadow 模式且产生差异建议才有数据。
                    </Empty>
                  ) : (
                    <>
                      <div style={{ display: "flex", alignItems: "center", gap: 10, marginTop: 4 }}>
                        <button
                          className="btn btn-sm"
                          onClick={fetchRoiCost}
                          disabled={roiCostBusy}
                        >
                          {roiCostBusy ? (
                            <Spinner label="拉取 PG 账本…" />
                          ) : roiReport.costFetched ? (
                            "重拉 PG 账本"
                          ) : (
                            "估算金额节省（拉 PG 同期账本）"
                          )}
                        </button>
                        <span className="note">
                          金额按 §7.1 口径取自 PG 账本（每模型「每调用均价」× 调用数估算,非刊例价）。
                        </span>
                      </div>
                      {roiCostErr && <ErrorBox>PG 账本拉取失败,金额无法估算（决策证据仍有效）：{roiCostErr}</ErrorBox>}

                      <div className="table-wrap" style={{ marginTop: 8 }}>
                        <table className="table">
                          <thead>
                            <tr>
                              <th>原模型 from</th>
                              <th>建议模型 to（更省）</th>
                              <th className="num">调用量</th>
                              <th className="num">token 总量</th>
                              <th className="num">估算节省</th>
                            </tr>
                          </thead>
                          <tbody>
                            {roiRows.map((r) => (
                              <tr key={r.raw}>
                                <td className="mono">{r.from}</td>
                                <td className="mono">{r.to}</td>
                                <td className="num mono">{fmtInt(r.calls)}</td>
                                <td className="num mono">{fmtInt(r.tokens)}</td>
                                <td className="num mono">
                                  {!roiReport.costFetched ? (
                                    <span className="muted">—</span>
                                  ) : r.estimable ? (
                                    r.savings
                                      .map((s) => `${fmtMoney(s.amount)} ${s.currency}`)
                                      .join(" · ")
                                  ) : (
                                    <span className="muted" title="from/to 任一在同期 PG 账本无单价,或无共同币种">
                                      无账本单价不估
                                    </span>
                                  )}
                                </td>
                              </tr>
                            ))}
                          </tbody>
                        </table>
                      </div>
                      <p className="note" style={{ marginTop: 8 }}>
                        估算节省 = 调用数 ×（from 每调用均价 − to 每调用均价）。<strong>to 模型在影子模式从未真打</strong>,
                        同期 PG 账本常无其单价 → 标「无账本单价不估」（是不可估,非零节省）。每调用均价是混合粗略代理,
                        币种不折算。费用口径=PG 账本,事件量口径=CH——两者行数允许不一致。
                      </p>
                    </>
                  )}
                </Card>
              )}
            </>
          )}
        </>
      )}
    </div>
  );
}
