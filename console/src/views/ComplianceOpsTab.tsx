// 数据流程 · 合规操作（B5）：GDPR 被遗忘权——按 trace / 按整租户级联删 CH+S3。**superadmin 专属**
// （服务端 superadmin 档强制;本 tab 仅在视图角色=超管时显示）。删除不可逆,落审计 `retention.delete`。
// 调既有 DELETE 端点（后端能力 P3b.3 早已存在,本 tab 是前端入口）。
import { useEffect, useState } from "react";
import {
  deleteRetentionTenant,
  deleteRetentionTrace,
  getOrgs,
  searchRetention,
} from "../api/client";
import type { Role } from "../App";
import type { Settings } from "../api/settings";
import type { RetentionDeleteResponse } from "../api/types";
import { Badge, Card, Combobox, ErrorBox, type ComboboxOption } from "../components/ui";

/** 把删除 HTTP 错误翻成可读文案（409=未配 CH / 404=trace 不存在 / 403=档不足）。 */
function deleteErrorText(msg: string): string {
  if (/\b409\b/.test(msg)) return "网关未配内容留存（FFLOCORE_CLICKHOUSE_URL），无留存可删。";
  if (/\b404\b/.test(msg)) return "trace 不存在（org / trace_id 不匹配任何留存记录）。";
  if (/\b403\b/.test(msg)) return "权限不足：合规删除需 superadmin 令牌（视图角色对不上真实令牌档）。";
  return msg;
}

/** 删除成功回执卡（scope / s3 对象数 / note + 审计跳转提示）。 */
function DeleteResultCard({ result }: { result: RetentionDeleteResponse }) {
  return (
    <Card title="删除完成">
      <div style={{ display: "flex", flexWrap: "wrap", gap: 8, marginBottom: 8 }}>
        <Badge tone="ok">scope = {result.scope}</Badge>
        <Badge tone="muted">org = {result.org_id}</Badge>
        {result.trace_id && <Badge tone="muted">trace = {result.trace_id}</Badge>}
        <Badge tone="info">S3 对象删除 = {result.s3_objects_deleted}</Badge>
      </div>
      <p className="note" style={{ margin: 0 }}>
        {result.note}
      </p>
      <p className="note" style={{ marginBottom: 0 }}>
        本次删除已记入审计日志（action = <code>retention.delete</code>，可在「治理 · 审计」检索）。
      </p>
    </Card>
  );
}

export function ComplianceOpsTab({ settings, role }: { settings: Settings; role: Role }) {
  // 按 trace 删（恒软删）
  const [traceOrg, setTraceOrg] = useState("");
  const [trace, setTrace] = useState("");
  // 按整租户删
  const [tenantOrg, setTenantOrg] = useState("");
  const [hard, setHard] = useState(false);
  const [confirmOrg, setConfirmOrg] = useState("");

  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [result, setResult] = useState<RetentionDeleteResponse | null>(null);

  // 组织下拉候选（GET /admin/orgs，auditor+ 只读）：免手填 org_id，仍可手填（清单可能不完备）；拉取失败静默回退。
  const [orgOptions, setOrgOptions] = useState<ComboboxOption[]>([]);
  useEffect(() => {
    if (!settings.adminToken) {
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
  }, [settings]);

  // trace 下拉候选：选定组织后拉该组织近 50 条留存 trace（GET /admin/retention/{org}，走 content-read 令牌）。
  // 无 content-read 令牌 / 拉取失败 → 留空，Combobox 退化为纯手填（保留原行为）。
  const [traceOptions, setTraceOptions] = useState<ComboboxOption[]>([]);
  useEffect(() => {
    const org = traceOrg.trim();
    if (!org || !settings.contentReadToken) {
      setTraceOptions([]);
      return;
    }
    const ctrl = new AbortController();
    searchRetention(settings, org, { limit: 50 }, ctrl.signal)
      .then((page) =>
        setTraceOptions(
          page.rows.map((r) => ({ value: r.trace_id, label: `${r.model} · ${r.ts.slice(0, 19)}` })),
        ),
      )
      .catch(() => {
        if (!ctrl.signal.aborted) setTraceOptions([]);
      });
    return () => ctrl.abort();
  }, [settings, traceOrg]);

  if (role !== "superadmin") {
    return (
      <ErrorBox>
        合规删除（GDPR 被遗忘权）<b>仅 superadmin 档可用</b>。请在左下角把视图角色切到「超级管理员」，
        并确保「设置」里填的是 superadmin 令牌。
      </ErrorBox>
    );
  }

  if (!settings.adminToken) {
    return (
      <ErrorBox>
        合规删除需要 superadmin Admin Token。请到「设置」填入网关的 <code>FFLOCORE_ADMIN_TOKEN</code>。
      </ErrorBox>
    );
  }

  async function run(fn: () => Promise<RetentionDeleteResponse>) {
    setBusy(true);
    setError(null);
    setResult(null);
    try {
      setResult(await fn());
    } catch (e: unknown) {
      setError(deleteErrorText(e instanceof Error ? e.message : "删除失败"));
    } finally {
      setBusy(false);
    }
  }

  const traceReady = traceOrg.trim() !== "" && trace.trim() !== "";
  const tenantReady = tenantOrg.trim() !== "" && confirmOrg.trim() === tenantOrg.trim();

  return (
    <div className="form">
      <ErrorBox>
        ⚠ 危险操作：删除<b>不可逆</b>，级联清除 ClickHouse 行 + S3 冷存对象。仅用于 GDPR 被遗忘权履约，
        每次删除均落审计。
      </ErrorBox>

      <Card title="按 trace 删除（单条 · 恒为软删）">
        <p className="note" style={{ marginTop: 0 }}>
          删除单个 trace 的留存语料（CH 行标记删除 + S3 对象级联清除）。trace 级<b>恒为软删</b>
          （后端不提供硬擦除）。
        </p>
        <div className="grid grid-2">
          <label className="field">
            <span className="field-label">组织 ID（org_id）</span>
            <Combobox
              value={traceOrg}
              onChange={setTraceOrg}
              options={orgOptions}
              placeholder="选择或输入 org_id"
              mono
              ariaLabel="组织 org_id"
            />
          </label>
          <label className="field">
            <span className="field-label">trace_id</span>
            <Combobox
              value={trace}
              onChange={setTrace}
              options={traceOptions}
              placeholder="选择或输入 trace_id"
              mono
              ariaLabel="trace_id"
            />
          </label>
        </div>
        <button
          type="button"
          className="btn btn-danger"
          disabled={busy || !traceReady}
          onClick={() =>
            run(() => deleteRetentionTrace(settings, traceOrg.trim(), trace.trim()))
          }
        >
          {busy ? "删除中…" : "软删除该 trace"}
        </button>
      </Card>

      <Card title="按整组织删除留存内容（清空该组织全部留存 · 危险）">
        <p className="note" style={{ marginTop: 0 }}>
          级联删除该组织<b>全部留存内容</b>（ClickHouse 行 + S3 冷存对象）。软删=标记删除；
          <b>硬擦除</b>=即时物理重写（重 IO，专属 300s 超时）——仅组织级提供此开关。
        </p>
        <p className="note" style={{ marginTop: 0 }}>
          ⚠ 这只清<b>留存内容</b>，<b>不删除组织本身</b>——组织、团队、密钥、预算仍保留，组织也仍在列表里。
          要彻底删除组织实体，请到「用户管理」页用「删除组织」。
        </p>
        <label className="field">
          <span className="field-label">组织 ID（org_id）</span>
          <Combobox
            value={tenantOrg}
            onChange={(v) => {
              setTenantOrg(v);
              setConfirmOrg("");
            }}
            options={orgOptions}
            placeholder="选择或输入 org_id"
            mono
            ariaLabel="组织 org_id"
          />
        </label>
        <label
          className="check"
          style={{ display: "flex", alignItems: "center", gap: 8, margin: "10px 0" }}
        >
          <input type="checkbox" checked={hard} onChange={(e) => setHard(e.target.checked)} />
          <span>
            <b>硬擦除</b>（物理重写，不可恢复）。不勾选 = 软删（标记删除）。
          </span>
        </label>
        <label className="field">
          <span className="field-label">
            二次确认：再次输入 org_id 原文（与上方一致才可删除）
          </span>
          <input
            className="input mono"
            placeholder="重新键入上方 org_id"
            value={confirmOrg}
            onChange={(e) => setConfirmOrg(e.target.value)}
          />
        </label>
        <button
          type="button"
          className="btn btn-danger"
          disabled={busy || !tenantReady}
          onClick={() =>
            run(() => deleteRetentionTenant(settings, tenantOrg.trim(), hard))
          }
        >
          {busy
            ? "删除中…"
            : hard
              ? "硬擦除整组织留存（不可恢复）"
              : "软删除整组织留存"}
        </button>
      </Card>

      {error && <ErrorBox>{error}</ErrorBox>}
      {result && <DeleteResultCard result={result} />}
    </div>
  );
}
