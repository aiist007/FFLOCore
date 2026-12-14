import { useCallback, useEffect, useState } from "react";
import type { Identity } from "../App";
import { getGenMediaStatus, putGenMediaConfig } from "../api/client";
import type { Settings } from "../api/settings";
import type { GenMediaCapabilityStatus, GenMediaStatusResponse } from "../api/types";
import { Badge, Card, ErrorBox, Spinner } from "../components/ui";

/** 一类生成能力的展示元信息（标题 + 上游说明 + L2a 写端点目标 provider）。
 *  默认 base_url 不在此硬编码——由后端 `cap.default_base_url` 单一真源回显（#203 P2-4）。 */
interface CapMeta {
  key: keyof Pick<
    GenMediaStatusResponse,
    "image" | "image_sensenova" | "video_seedance" | "video_veo" | "audio"
  >;
  title: string;
  upstream: string;
  /** PUT /admin/genmedia/config 的目标 provider（L2a 热改）。 */
  provider: "gemini" | "sensenova" | "seedance" | "veo" | "mimo";
}

const CAPS: CapMeta[] = [
  {
    key: "image",
    title: "图像生成",
    upstream: "Gemini 出图（同步）",
    provider: "gemini",
  },
  {
    key: "image_sensenova",
    title: "图像生成 · SenseNova",
    upstream: "商汤 U1 Fast / U1.5 Lite · 图像生成（同步）",
    provider: "sensenova",
  },
  {
    key: "video_seedance",
    title: "视频生成 · Seedance",
    upstream: "火山方舟（异步 job）",
    provider: "seedance",
  },
  {
    key: "video_veo",
    title: "视频生成 · Veo",
    upstream: "Google AI Studio LRO（异步 job）",
    provider: "veo",
  },
  {
    key: "audio",
    title: "文生音 · TTS",
    upstream: "小米 MiMo（同步）",
    provider: "mimo",
  },
];

/** 生成模型（genmedia）接入视图：展示各生成能力启用状态 + 支持模型 + effective base_url（ADR 0017）。
 *  L2a 起——配了 `FFLOCORE_GENMEDIA_CONFIG` 可写文件时，平台超管可在此热改 key/base_url（无需重启）；
 *  否则只读（env 带外配置 + 重启生效）。与「添加模型」的 chat 探测发现不同——生成类是固定标的旁路子系统。 */
export function GenMediaView({
  settings,
  identity,
}: {
  settings: Settings;
  identity: Identity | null;
}) {
  const [status, setStatus] = useState<GenMediaStatusResponse | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // 写端点要 `admin` 能力（仅 superadmin，对齐后端 Access::Capability(Admin)）→ 非超管隐藏编辑入口，
  // 不再「人人可见按钮、点了才 403」（#203 P2-3）。whoami 未解析（加载中 / token 无效）默认不展示编辑区
  // （与 OrgCredentials/BreakGlass 的 `?? false` 同范式）——genmedia 可写配置的网关必带 whoami（两者都晚于
  // 它引入），不存在「旧网关无 /admin/me 却要编辑」的场景；后端仍按 token 强制，UI 仅差展示。
  const canEdit = identity?.capabilities.includes("admin") ?? false;

  const refresh = useCallback(
    (signal?: AbortSignal) => {
      if (!settings.adminToken) {
        setStatus(null);
        setError(null);
        return;
      }
      setLoading(true);
      setError(null);
      getGenMediaStatus(settings, signal)
        .then((s) => {
          if (!signal?.aborted) setStatus(s);
        })
        .catch((e: unknown) => {
          if (!signal?.aborted) {
            setStatus(null);
            setError(e instanceof Error ? e.message : String(e));
          }
        })
        .finally(() => {
          if (!signal?.aborted) setLoading(false);
        });
    },
    [settings],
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
          <h1>添加音视频模型</h1>
        </div>
      </header>

      {!settings.adminToken ? (
        <Card title="需要 Admin Token">
          <p className="note note-warn">
            生成模型接入状态经控制面 admin 门（≥auditor）。请先到「设置」填 <strong>Admin Token</strong>。
          </p>
        </Card>
      ) : error ? (
        <ErrorBox>{error}</ErrorBox>
      ) : loading && !status ? (
        <Spinner label="加载中…" />
      ) : status ? (
        <>
          {!status.subsystem_ready && (
            <Card title="生成子系统未就绪">
              <p className="note note-warn">
                生成子系统需配齐 <strong>S3 产物中继</strong>（<code>FFLOCORE_S3_*</code>）
                <strong>且至少一种生成上游</strong>（<code>FFLOCORE_GENMEDIA_*_API_KEY</code>）——当前缺其一，
                所有生成端点 503。补齐后重启网关。
              </p>
            </Card>
          )}

          {!status.config_writable && (
            <Card title="配置为只读">
              <p className="note">
                未配 <code>FFLOCORE_GENMEDIA_CONFIG</code> 可写文件——平台级 key/base_url 仅经环境变量接入、
                <strong>重启生效</strong>，下方仅展示。配了该文件后平台超管可在此热改（无需重启）。
              </p>
            </Card>
          )}

          {status.config_writable && !canEdit && (
            <Card title="仅可查看">
              <p className="note">
                平台级 key/base_url 及模型白名单的热改为<strong>平台超管专属</strong>（<code>admin</code> 能力）。
                你当前角色可查看接入现状，但不展示编辑入口。
              </p>
            </Card>
          )}

          <div className="grid grid-2">
            {CAPS.map((meta) => (
              <CapabilityCard
                key={meta.key}
                meta={meta}
                cap={status[meta.key]}
                settings={settings}
                configWritable={status.config_writable}
                canEdit={canEdit}
                onSaved={setStatus}
              />
            ))}
          </div>

          <Card title="接入说明">
            <p className="note">{status.note}</p>
            <ul className="note" style={{ marginTop: 8, paddingLeft: 18 }}>
              <li>
                视频 job 持久化：
                <Badge tone={status.job_store_configured ? "ok" : "muted"}>
                  {status.job_store_configured ? "就绪" : "未配（视频端点 503）"}
                </Badge>{" "}
                需 <code>DATABASE_URL</code>。
              </li>
              <li>
                平台级 key/base_url：配了 <code>FFLOCORE_GENMEDIA_CONFIG</code> 时平台超管可热改（无需重启）；
                否则经环境变量带外配置、重启生效。按组织覆盖走「BYOK 设置」页。
              </li>
            </ul>
          </Card>
        </>
      ) : (
        <Card title="暂无数据">
          <p className="muted">未取到生成模型接入状态。</p>
        </Card>
      )}
    </div>
  );
}

/** 单类生成能力卡片：像「添加模型」一样直接填 接口地址 + Key + 支持模型（有写权限时表单常驻、无需先点编辑）。
 *  L2a `configWritable` 时开放热改（平台超管专属，非 superadmin 保存返 403）；否则只读展示当前接入态。
 *  保存用写端点返回的最新状态原地刷新。 */
function CapabilityCard({
  meta,
  cap,
  settings,
  configWritable,
  canEdit,
  onSaved,
}: {
  meta: CapMeta;
  cap: GenMediaCapabilityStatus;
  settings: Settings;
  configWritable: boolean;
  canEdit: boolean;
  onSaved: (s: GenMediaStatusResponse) => void;
}) {
  const editable = configWritable && canEdit;
  const [baseUrl, setBaseUrl] = useState(cap.base_url ?? "");
  const [apiKey, setApiKey] = useState("");
  const [clearKey, setClearKey] = useState(false);
  const [modelsText, setModelsText] = useState(cap.models.join("\n"));
  const [saving, setSaving] = useState(false);
  const [err, setErr] = useState<string | null>(null);
  const [savedOk, setSavedOk] = useState(false);

  // 仅当**本卡**的 base_url / 模型实际变化时才重同步字段（按值比较，非整个 status 对象）——否则保存任一类
  // 会刷新整个 genmedia status、令四张卡的 cap 引用全变、把其它卡未保存的输入静默重置（grok High #3）。
  // api_key 永不回显，其清空由 save 成功回调单独处理，不依赖本 effect。
  // eslint-disable-next-line react-hooks/exhaustive-deps
  useEffect(() => {
    setBaseUrl(cap.base_url ?? "");
    setModelsText(cap.models.join("\n"));
    setApiKey("");
    setClearKey(false);
  }, [cap.base_url, cap.models.join("\n")]);

  const save = () => {
    if (saving) return;
    setSaving(true);
    setErr(null);
    setSavedOk(false);
    // base_url 始终发（trim；空=清除回退默认，幂等）；api_key 三态：勾「清除」=发空串清掉（回退 env/默认）、
    // 否则非空才发（空=保持不变，绝不误清）（#203 P2-2：补「清除已存 key」入口）。
    // models 仅当与当前 effective 不同才发（幂等：未改则不写冗余、后端不动）；发空数组 = 清除回退编译期默认。
    const parsedModels = modelsText
      .split("\n")
      .map((s) => s.trim())
      .filter(Boolean);
    // JSON.stringify 保序且不碰撞（join 分隔符可能让两组不同数组误判相等）。
    const modelsChanged = JSON.stringify(parsedModels) !== JSON.stringify(cap.models);
    const keyField = clearKey
      ? { api_key: "" }
      : apiKey.trim()
        ? { api_key: apiKey.trim() }
        : {};
    const req = {
      provider: meta.provider,
      base_url: baseUrl.trim(),
      ...keyField,
      ...(modelsChanged ? { models: parsedModels } : {}),
    };
    putGenMediaConfig(settings, req)
      .then((s) => {
        onSaved(s);
        setApiKey("");
        setClearKey(false);
        setSavedOk(true);
        setTimeout(() => setSavedOk(false), 1800);
      })
      .catch((e: unknown) => {
        setErr(e instanceof Error ? e.message : String(e));
      })
      .finally(() => setSaving(false));
  };

  return (
    <Card
      title={
        <span style={{ display: "flex", alignItems: "center", gap: 8 }}>
          {meta.title}
          <Badge tone={cap.enabled ? "ok" : "muted"}>{cap.enabled ? "已启用" : "未配置"}</Badge>
        </span>
      }
      subtitle={meta.upstream}
    >
      {editable ? (
        // 表单常驻：接口地址 + Key + 支持模型 直接可填，像「添加模型」的填写流程。
        <div className="form" style={{ gap: 8, display: "flex", flexDirection: "column" }}>
          <label className="field-label" style={{ fontSize: 12 }}>
            接口地址 (base_url，留空 = 回退默认)
            <input
              className="input mono"
              type="text"
              value={baseUrl}
              placeholder={cap.default_base_url}
              onChange={(e) => setBaseUrl(e.target.value)}
              disabled={saving}
            />
          </label>
          <label className="field-label" style={{ fontSize: 12 }}>
            API Key（留空 = 保持不变）
            <input
              className="input mono"
              type="password"
              value={apiKey}
              placeholder={
                clearKey
                  ? "（将清除已存 key）"
                  : cap.enabled
                    ? "●●●（已配；输入以替换，留空不改）"
                    : "粘贴上游真 Key"
              }
              autoComplete="new-password"
              onChange={(e) => setApiKey(e.target.value)}
              disabled={saving || clearKey}
            />
          </label>
          <label
            className="field-label"
            style={{ fontSize: 12, display: "flex", alignItems: "center", gap: 6 }}
          >
            <input
              type="checkbox"
              checked={clearKey}
              onChange={(e) => {
                // 勾选即清空已输入的 key（避免取消勾选后残留旧输入误走「替换」而非「清除」）。
                setClearKey(e.target.checked);
                if (e.target.checked) setApiKey("");
              }}
              disabled={saving}
            />
            清除已存 key（回退 env / 默认；如无 env key 则该类停用）
          </label>
          <label className="field-label" style={{ fontSize: 12 }}>
            支持模型（每行一个；留空 = 回退编译期默认）
            <textarea
              className="input mono"
              rows={3}
              value={modelsText}
              placeholder={"每行一个模型 id\n留空 = 回退编译期默认白名单"}
              onChange={(e) => setModelsText(e.target.value)}
              disabled={saving}
            />
          </label>
          <GenMediaMetadataPanel cap={cap} />
          <div className="note muted" style={{ fontSize: 11 }}>
            平台 env：<code>{cap.platform_env}</code> · per-org slot：{" "}
            <code className="mono">{cap.credential_slot}</code>
            <br />
            只想给<strong>特定租户</strong>配专属 key（不全局动）？到「BYOK 设置」按{" "}
            <code className="mono">{cap.credential_slot}</code> 槽单独写，不必改这里。
          </div>
          {err && <ErrorBox>{err}</ErrorBox>}
          <div style={{ display: "flex", gap: 6, alignItems: "center" }}>
            <button
              className="btn btn-primary btn-sm"
              type="button"
              onClick={save}
              disabled={saving}
            >
              {saving ? <Spinner label="保存中…" /> : "保存并热切"}
            </button>
            {savedOk && <span className="note" style={{ fontSize: 12 }}>✅ 已保存</span>}
          </div>
          <p className="note muted" style={{ fontSize: 11 }}>
            平台超管专属（非 superadmin 保存返 403）。保存即落盘 <code>FFLOCORE_GENMEDIA_CONFIG</code> +
            热重建，无需重启。<strong>改支持模型</strong>会先校验模型库中的官网价格与关键能力参数，缺失时拒绝保存；
            通过后只增减该 family 成员，不动计费口径（veo 按秒 / seedance 按 token 等固定硬编码）。
            <strong>勿在途视频 job 期间跨 family 挪同一模型</strong>——其计费量纲与回源 provider 以完成（poll）时白名单为准。
          </p>
        </div>
      ) : (
        // 无写权限（未配可写文件 / 非超管）→ 只读展示当前接入态。
        <div className="form" style={{ gap: 8 }}>
          <div>
            <span className="field-label" style={{ fontSize: 12 }}>
              支持模型
            </span>
            <div className="chips" style={{ marginTop: 4 }}>
              {cap.models.length > 0 ? (
                cap.models.map((m) => (
                  <span key={m} className="chip mono">
                    {m}
                  </span>
                ))
              ) : (
                <span className="muted">—</span>
              )}
            </div>
          </div>
          <GenMediaMetadataPanel cap={cap} />
          <div className="note" style={{ marginTop: 4 }}>
            <div>
              接口地址：<code className="mono">{cap.base_url ?? cap.default_base_url}</code>{" "}
              {cap.base_url === null && <span className="muted">（默认）</span>}
            </div>
            <div style={{ marginTop: 2 }}>
              平台 env：<code>{cap.platform_env}</code> · per-org slot：{" "}
              <code className="mono">{cap.credential_slot}</code>
            </div>
            <div style={{ marginTop: 2 }}>
              只想给<strong>特定租户</strong>配专属 key（不全局动）？到「BYOK 设置」按{" "}
              <code className="mono">{cap.credential_slot}</code> 槽单独写。
            </div>
          </div>
        </div>
      )}
    </Card>
  );
}

const METADATA_GAP_LABELS: Record<string, string> = {
  pricing: "价格",
  pricing_dimension: "计费维度",
  output_price: "输出价格",
  pricing_source: "价格来源/日期",
  input_modalities: "输入模态",
  output_modalities: "输出模态",
  context_window: "上下文窗口",
  model_library: "模型库",
  provider: "生成 family",
};

function metadataGapLabel(gap: string): string {
  return METADATA_GAP_LABELS[gap] ?? gap;
}

function formatMetadataPrice(
  pricing: GenMediaCapabilityStatus["model_metadata"][number]["pricing"],
): string {
  if (!pricing) return "价格缺失";
  const currency = pricing.currency.toUpperCase();
  if (pricing.output_per_character != null) {
    return `输出 ${pricing.output_per_character} ${currency}/字符`;
  }
  if (pricing.output_per_second != null) {
    return `输出 ${pricing.output_per_second} ${currency}/秒`;
  }
  const parts: string[] = [];
  if (pricing.input != null) parts.push(`入 ${pricing.input}`);
  if (pricing.output != null) parts.push(`出 ${pricing.output}`);
  return parts.length > 0 ? `${parts.join(" / ")} ${currency}/百万 token` : "价格缺失";
}

/** 设置页与只读状态共用的生成模型元数据面板：展示已登记的官网价格/能力，并提前暴露保存缺口。 */
function GenMediaMetadataPanel({ cap }: { cap: GenMediaCapabilityStatus }) {
  const metadata = cap.model_metadata ?? [];
  const incomplete = metadata.filter((m) => !m.ready);
  const ready = cap.models.length > 0 && cap.model_metadata_ready;
  return (
    <div
      className="note"
      style={{
        border: "1px solid var(--border)",
        borderRadius: 6,
        padding: "7px 9px",
        fontSize: 11,
      }}
    >
      <div style={{ display: "flex", alignItems: "center", gap: 6 }}>
        <strong>模型库价格/能力</strong>
        <Badge tone={ready ? "ok" : "warn"}>{ready ? "已核对" : "需补录"}</Badge>
        {cap.metadata_source_url && (
          <a href={cap.metadata_source_url} target="_blank" rel="noreferrer">
            官网规格
          </a>
        )}
      </div>
      {metadata.length === 0 ? (
        <div className="muted" style={{ marginTop: 4 }}>
          暂无模型；保存模型前网关会按官方来源校验价格和能力参数。
        </div>
      ) : (
        <div style={{ display: "flex", flexDirection: "column", gap: 4, marginTop: 5 }}>
          {metadata.map((item) => {
            const gaps = item.missing.map(metadataGapLabel).join("、");
            const modalities = `${item.modalities_in.join("/") || "—"} → ${item.modalities_out.join("/") || "—"}`;
            const context = item.context_window != null ? `上下文 ${item.context_window}` : "上下文 —";
            const source = item.pricing?.source_url;
            return (
              <div key={item.model}>
                <span className="mono">{item.model}</span>{" "}
                <span className="muted">
                  {formatMetadataPrice(item.pricing)} · {modalities} · {context}
                </span>{" "}
                {source && (
                  <a href={source} target="_blank" rel="noreferrer">
                    价格来源
                  </a>
                )}
                {!item.ready && <span className="note note-warn">（缺：{gaps}）</span>}
              </div>
            );
          })}
        </div>
      )}
      {incomplete.length > 0 && (
        <div className="note note-warn" style={{ marginTop: 5 }}>
          保存前会再次执行同一检查；请先在「全模型库」补入带官网来源和日期的价格/能力覆盖。
        </div>
      )}
    </div>
  );
}
