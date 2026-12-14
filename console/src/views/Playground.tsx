import { useCallback, useEffect, useRef, useState } from "react";
import type { Conn } from "../App";
import {
  createVkey,
  fetchArtifactObjectUrl,
  genMediaAudio,
  genMediaImage,
  genMediaVideoPoll,
  genMediaVideoSubmit,
  getGenMediaStatus,
  getLiveModels,
  getOrgs,
  getTenantTree,
  GatewayError,
  runInference,
  streamInference,
  type InferResult,
} from "../api/client";
import type { Settings } from "../api/settings";
import { getGenMediaModelOptions } from "../lib/genmedia";
import type {
  GenMediaStatusResponse,
  GenMediaVideoJob,
  PlaygroundProtocol,
  ProjectInfo,
  TeamInfo,
  TenantOrgInfo,
} from "../api/types";
import { Badge, Card, CopyButton, ErrorBox, Field, Spinner } from "../components/ui";

const PROTOCOLS: { key: PlaygroundProtocol; label: string; endpoint: string; auth: string }[] = [
  { key: "chat", label: "OpenAI Chat", endpoint: "/v1/chat/completions", auth: "Bearer" },
  { key: "responses", label: "OpenAI Responses", endpoint: "/v1/responses", auth: "Bearer" },
  { key: "anthropic", label: "Anthropic Messages", endpoint: "/v1/messages", auth: "x-api-key / Bearer" },
  { key: "gemini", label: "Gemini", endpoint: "/v1beta/models/{m}:generateContent", auth: "x-goog-api-key" },
];

const DEFAULT_MODEL: Record<PlaygroundProtocol, string> = {
  chat: "deepseek-v4-flash",
  responses: "gpt-4o",
  anthropic: "claude-haiku-4-5",
  gemini: "gemini-2.5-pro",
};

/** 把密钥打码:前 6 位（含 sk_ 前缀）+ 末 4 位,中间省略。空串原样返回。 */
function maskKey(k: string): string {
  if (!k) return "";
  if (k.length <= 12) return "••••";
  return `${k.slice(0, 6)}…${k.slice(-4)}`;
}

export function PlaygroundView({
  settings,
  conn,
  onSave,
}: {
  settings: Settings;
  conn: Conn;
  onSave: (s: Settings) => void;
}) {
  // 测试模式：文本对话（四协议）/ 音视频生成（genmedia 图/音/视频）。
  const [mode, setMode] = useState<"text" | "media">("text");
  const [protocol, setProtocol] = useState<PlaygroundProtocol>("chat");
  const [model, setModel] = useState(DEFAULT_MODEL.chat);
  const [system, setSystem] = useState("");
  const [userText, setUserText] = useState("用一句话介绍你自己。");
  const [maxTokens, setMaxTokens] = useState(512);
  const [temperature, setTemperature] = useState(0.7);
  const [stream, setStream] = useState(false);

  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // 本次错误是否为 401 鉴权失败（据此在响应区给「签发测试 Key」自助入口）。
  const [authError, setAuthError] = useState(false);
  const [output, setOutput] = useState("");
  const [usage, setUsage] = useState<InferResult["usage"] | null>(null);
  const [elapsed, setElapsed] = useState<number | null>(null);
  // 测试通过后快照「测的是哪个协议+模型」,据此展示给其他应用的接入配置(不随表单后续编辑变)。
  const [lastRun, setLastRun] = useState<{ protocol: PlaygroundProtocol; model: string } | null>(
    null,
  );
  const abortRef = useRef<AbortController | null>(null);

  // 已添加(可用)模型别名,供模型下拉选择;拉不到不影响手填(静默)。
  const [liveModels, setLiveModels] = useState<string[]>([]);
  const loadModels = useCallback(
    (signal?: AbortSignal) => {
      if (!settings.adminToken) {
        setLiveModels([]);
        return;
      }
      getLiveModels(settings, signal)
        .then((res) => setLiveModels(res.models.map((m) => m.alias)))
        .catch(() => {
          /* 需 admin token / 网关在线;拉不到则仅手填,静默 */
        });
    },
    [settings],
  );
  useEffect(() => {
    const ctrl = new AbortController();
    loadModels(ctrl.signal);
    return () => ctrl.abort();
  }, [loadModels]);

  const kernelReady = conn.ready?.kernel === "ready";

  function pickProtocol(p: PlaygroundProtocol) {
    setProtocol(p);
    setModel(DEFAULT_MODEL[p]);
  }

  async function send(e: React.FormEvent) {
    e.preventDefault();
    if (!userText.trim()) return;
    const ctrl = new AbortController();
    abortRef.current = ctrl;
    setBusy(true);
    setError(null);
    setAuthError(false);
    setOutput("");
    setUsage(null);
    setElapsed(null);
    setLastRun(null);
    const t0 = performance.now();
    const params = {
      protocol,
      model: model.trim(),
      system,
      userText,
      maxTokens,
      temperature,
    };
    try {
      if (stream) {
        await streamInference(settings, params, (chunk) => setOutput((o) => o + chunk), ctrl.signal);
      } else {
        const res = await runInference(settings, params, ctrl.signal);
        setOutput(res.text);
        setUsage(res.usage);
      }
      setLastRun({ protocol, model: params.model }); // 测试通过 → 记录可展示接入配置
      setElapsed(Math.round(performance.now() - t0));
    } catch (err) {
      if (!ctrl.signal.aborted) {
        setError(err instanceof Error ? err.message : String(err));
        setAuthError(err instanceof GatewayError && err.kind === "auth");
      }
    } finally {
      setBusy(false);
      abortRef.current = null;
    }
  }

  function stop() {
    abortRef.current?.abort();
    setBusy(false);
  }

  return (
    <div className="view">
      <header className="view-head">
        <div>
          <h1>多协议模型测试</h1>
          <p className="view-sub">
            多种入口协议共用同一枢纽，可测试任意一种协议直连网关验证链路；也可测试音视频生成模型。
          </p>
        </div>
      </header>

      <div className="chips" style={{ padding: "2px 0 10px" }}>
        <button
          className={`chip-btn ${mode === "text" ? "is-active" : ""}`}
          onClick={() => setMode("text")}
          type="button"
        >
          文本对话
        </button>
        <button
          className={`chip-btn ${mode === "media" ? "is-active" : ""}`}
          onClick={() => setMode("media")}
          type="button"
        >
          音视频生成
        </button>
      </div>

      {mode === "media" ? (
        <MediaTestPanel settings={settings} />
      ) : (
        <>
      {!kernelReady && (
        <ErrorBox>
          L4 内核当前非 ready（{conn.ready?.kernel ?? "网关不可达"}）。推理入口会回 503；
          请先以 <code>FFLOCORE_TZ_CONFIG=config/providers.toml</code> 启动网关，或在「设置」热重载。
        </ErrorBox>
      )}

      <div className="protocol-tabs">
        {PROTOCOLS.map((p) => (
          <button
            key={p.key}
            className={`ptab ${protocol === p.key ? "is-active" : ""}`}
            onClick={() => pickProtocol(p.key)}
            type="button"
          >
            <span className="ptab-label">{p.label}</span>
            <span className="ptab-endpoint mono">{p.endpoint}</span>
            <span className="ptab-auth">{p.auth}</span>
          </button>
        ))}
      </div>

      <div className="grid grid-pg">
        <Card title="请求">
          <form className="form" onSubmit={send}>
            <Field
              label="模型 (model)"
              hint={
                liveModels.length > 0
                  ? `从 ${liveModels.length} 个已添加模型选择,或选「其它」手填`
                  : "暂无已添加模型(或未配 Admin Token);可手填,或到「添加模型」接入后点 ↻ 刷新"
              }
            >
              <div style={{ display: "flex", gap: 8 }}>
                <select
                  className="input"
                  style={{ flex: 1 }}
                  value={liveModels.includes(model) ? model : "__custom__"}
                  onChange={(e) => setModel(e.target.value === "__custom__" ? "" : e.target.value)}
                >
                  {liveModels.map((m) => (
                    <option key={m} value={m}>
                      {m}
                    </option>
                  ))}
                  <option value="__custom__">
                    {liveModels.length > 0 ? "其它(手填)…" : "（手填模型名）"}
                  </option>
                </select>
                <button
                  type="button"
                  className="btn btn-ghost btn-sm"
                  onClick={() => loadModels()}
                  title="刷新已添加模型列表(添加模型后点此)"
                >
                  ↻
                </button>
              </div>
              {!liveModels.includes(model) && (
                <input
                  className="input mono"
                  style={{ marginTop: 6 }}
                  value={model}
                  onChange={(e) => setModel(e.target.value)}
                  spellCheck={false}
                  placeholder="手填模型名(= config/providers.toml 里 [models.*] 的键)"
                />
              )}
            </Field>
            <Field label="System / 指令" hint="可空">
              <textarea
                className="input area area-sm"
                value={system}
                onChange={(e) => setSystem(e.target.value)}
                placeholder="（可选）系统提示"
              />
            </Field>
            <Field label="用户消息">
              <textarea
                className="input area"
                value={userText}
                onChange={(e) => setUserText(e.target.value)}
              />
            </Field>
            <div className="grid grid-3">
              <Field label="max_tokens" hint="输出长度上限;仅测连通可保持默认。">
                <input
                  className="input mono"
                  type="number"
                  min={1}
                  value={maxTokens}
                  onChange={(e) => setMaxTokens(Number(e.target.value))}
                />
              </Field>
              <Field label="temperature" hint="采样随机性 0..2,越高越发散;仅测连通一般无需改">
                <input
                  className="input mono"
                  type="number"
                  step={0.1}
                  min={0}
                  max={2}
                  value={temperature}
                  onChange={(e) => setTemperature(Number(e.target.value))}
                />
              </Field>
              <Field label="模式" hint="勾选 = SSE 流式(逐 token,验流式中继链路);不勾 = 一次性 JSON。注意:流式下不回显 token 用量">
                <label className="checkbox checkbox-inline">
                  <input
                    type="checkbox"
                    checked={stream}
                    onChange={(e) => setStream(e.target.checked)}
                  />
                  <span>SSE 流式</span>
                </label>
              </Field>
            </div>
            <div className="form-actions">
              {busy ? (
                <button className="btn btn-danger" type="button" onClick={stop}>
                  ■ 停止
                </button>
              ) : (
                <button className="btn btn-primary" type="submit">
                  发送
                </button>
              )}
            </div>
          </form>
        </Card>

        <Card
          title="响应"
          actions={
            <div className="resp-meta">
              {elapsed != null && <Badge tone="muted">{elapsed} ms</Badge>}
              {usage?.inputTokens != null && (
                <Badge tone="info">in {usage.inputTokens}</Badge>
              )}
              {usage?.outputTokens != null && (
                <Badge tone="info">out {usage.outputTokens}</Badge>
              )}
            </div>
          }
        >
          {error && <ErrorBox>{error}</ErrorBox>}
          {authError && (
            <AuthErrorPanel
              settings={settings}
              onSave={onSave}
              onCleared={() => {
                setAuthError(false);
                setError(null);
              }}
            />
          )}
          {!error && !output && !busy && <p className="muted">发送后在此显示模型响应。</p>}
          {busy && !output && <Spinner label="等待首个 token…" />}
          {output && <div className="output">{output}</div>}
        </Card>
      </div>

      {lastRun && !error && (
        <IntegrationGuide protocol={lastRun.protocol} model={lastRun.model} settings={settings} />
      )}
        </>
      )}
    </div>
  );
}

// ───────────────────── 401 自助:谨慎签发测试 Key(带部门/项目分配,同自建流程)─────────────────────

/** 数据面 fail-closed:缺/错密钥 → 401。此面板让管理员**像自建 Key 一样**点选组织/部门/项目 +
 *  可选白名单后再签发,避免一键静默灌出宽权废 Key;签发后填进「设置」单 Key 字段 + 显眼展示一次性明文。 */
function AuthErrorPanel({
  settings,
  onSave,
  onCleared,
}: {
  settings: Settings;
  onSave: (s: Settings) => void;
  onCleared: () => void;
}) {
  if (!settings.adminToken) {
    return (
      <div style={{ marginTop: 10 }}>
        <p className="note note-warn">
          数据面已强鉴权（fail-closed）。请先到「设置」填好 <strong>Admin Token</strong> 再回来签发测试
          Key；或到「密钥管理」自行签发一枚密钥，填进「设置」的网关密钥框。
        </p>
      </div>
    );
  }
  return (
    <div style={{ marginTop: 10 }}>
      <p className="note">
        数据面已强鉴权（fail-closed）：缺 / 错密钥 → 401，与选哪个模型无关。
        可在下方<strong>像自建 Key 一样</strong>指定归属再签发一枚（同一把通吃四协议），自动填入「设置」。
      </p>
      <IssueKeyForm settings={settings} onSave={onSave} onCleared={onCleared} />
    </div>
  );
}

function IssueKeyForm({
  settings,
  onSave,
  onCleared,
}: {
  settings: Settings;
  onSave: (s: Settings) => void;
  onCleared: () => void;
}) {
  const [orgs, setOrgs] = useState<TenantOrgInfo[]>([]);
  const [org, setOrg] = useState("");
  const [teams, setTeams] = useState<TeamInfo[]>([]);
  const [projects, setProjects] = useState<ProjectInfo[]>([]);
  const [team, setTeam] = useState("");
  const [project, setProject] = useState("");
  const [models, setModels] = useState("");
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);
  // 签发成功 → 一次性明文(显眼展示,只此一次)。
  const [secret, setSecret] = useState<string | null>(null);

  // 载入组织清单,默认选第一个。
  useEffect(() => {
    const ctrl = new AbortController();
    setLoading(true);
    getOrgs(settings, ctrl.signal)
      .then((res) => {
        setOrgs(res.orgs);
        setOrg((cur) => cur || res.orgs[0]?.id || "");
      })
      .catch((e: unknown) => {
        if (!ctrl.signal.aborted) setErr(e instanceof Error ? e.message : String(e));
      })
      .finally(() => {
        if (!ctrl.signal.aborted) setLoading(false);
      });
    return () => ctrl.abort();
    // 只依赖鉴权相关字段:签发成功后 onSave 改的是 gatewayKey,不应触发重拉(否则 loading 闪一下、
    // 把刚弹出的一次性明文卡盖成 Spinner)。getOrgs 仅用到 baseUrl + adminToken。
  }, [settings.baseUrl, settings.adminToken]);

  // org 变 → 载入该用户的部门/项目,默认选首个部门 + 其下首个项目。
  useEffect(() => {
    if (!org) return;
    const ctrl = new AbortController();
    getTenantTree(settings, org, ctrl.signal)
      .then((tree) => {
        setTeams(tree.teams);
        setProjects(tree.projects);
        const t0 = tree.teams[0]?.id ?? "";
        setTeam(t0);
        const p0 = tree.projects.find((p) => p.team_id === t0) ?? tree.projects[0];
        setProject(p0?.id ?? "");
      })
      .catch((e: unknown) => {
        if (!ctrl.signal.aborted) setErr(e instanceof Error ? e.message : String(e));
      });
    return () => ctrl.abort();
  }, [settings.baseUrl, settings.adminToken, org]);

  const projectsForTeam = projects.filter((p) => !team || p.team_id === team);

  async function issue() {
    setBusy(true);
    setErr(null);
    setSecret(null);
    try {
      if (!org) throw new Error("请先选择组织。无组织请到「密钥管理」新建。");
      if (!team || !project) {
        throw new Error("该组织下还没有部门/项目。请先到「密钥管理」补建,再回来签发。");
      }
      const allowed_models = models
        .split(",")
        .map((m) => m.trim())
        .filter(Boolean);
      // id 由服务端铸造（不透明、无业务语义）；前端不再生成/提交 id。
      const issued = await createVkey(settings, org, {
        team_id: team,
        project_id: project,
        allowed_models,
      });
      onSave({ ...settings, gatewayKey: issued.secret }); // 填入单 Key 字段(四协议通用)
      setSecret(issued.secret);
    } catch (e) {
      setErr(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  }

  if (loading) return <Spinner label="载入组织…" />;

  if (secret) {
    return (
      <div
        className="card"
        style={{ borderColor: "var(--forge-yellow, #e8b923)", marginTop: 8 }}
      >
        <div className="card-body">
          <h2 className="card-title">✅ 测试 Key 已签发并填入「设置」——明文只显示这一次</h2>
          <p className="view-sub" style={{ marginTop: 4 }}>
            已填进网关密钥框,直接重新「发送」即可。请同时复制保存：
            <strong>关闭后无法再取</strong>,服务端只存 hash。
          </p>
          <div
            style={{
              display: "flex",
              alignItems: "center",
              gap: 10,
              marginTop: 8,
              padding: "10px 12px",
              background: "var(--surface-2, rgba(255,255,255,.04))",
              borderRadius: 6,
            }}
          >
            <code className="mono" style={{ fontSize: 13, wordBreak: "break-all", flex: 1 }}>
              {secret}
            </code>
            <CopyButton text={secret} label="复制明文" />
          </div>
          <div className="form-actions">
            <button
              className="btn btn-ghost btn-sm"
              onClick={() => {
                setSecret(null);
                onCleared();
              }}
            >
              我已保存,关闭
            </button>
          </div>
        </div>
      </div>
    );
  }

  return (
    <div className="form" style={{ marginTop: 8 }}>
      <div className="grid grid-2">
        <Field label="组织">
          <select className="input" value={org} onChange={(e) => setOrg(e.target.value)}>
            {orgs.length === 0 && <option value="">（无组织,请去「密钥管理」新建）</option>}
            {orgs.map((o) => (
              <option key={o.id} value={o.id}>
                {o.name}（{o.id}）
              </option>
            ))}
          </select>
        </Field>
      </div>
      <div className="grid grid-2">
        <Field label="部门">
          <select
            className="input"
            value={team}
            onChange={(e) => {
              setTeam(e.target.value);
              const p0 = projects.find((p) => p.team_id === e.target.value);
              setProject(p0?.id ?? "");
            }}
          >
            {teams.length === 0 && <option value="">（无部门）</option>}
            {teams.map((t) => (
              <option key={t.id} value={t.id}>
                {t.name}（{t.id}）
              </option>
            ))}
          </select>
        </Field>
        <Field label="项目">
          <select className="input" value={project} onChange={(e) => setProject(e.target.value)}>
            {projectsForTeam.length === 0 && <option value="">（无项目）</option>}
            {projectsForTeam.map((p) => (
              <option key={p.id} value={p.id}>
                {p.name}（{p.id}）
              </option>
            ))}
          </select>
        </Field>
      </div>
      <Field label="模型白名单（逗号分隔,空=不限）" hint="测试 Key 可留空放行任意模型;生产 Key 建议收窄">
        <input
          className="input mono"
          placeholder="（空 = 不限制）"
          value={models}
          onChange={(e) => setModels(e.target.value)}
          spellCheck={false}
        />
      </Field>
      {err && <ErrorBox>{err}</ErrorBox>}
      <div className="form-actions">
        <button
          className="btn btn-primary btn-sm"
          type="button"
          onClick={issue}
          disabled={busy || !org}
        >
          {busy ? <Spinner label="签发中…" /> : "签发并填入设置"}
        </button>
      </div>
    </div>
  );
}

// ───────────────────────── 接入配置（测试通过后:给其他应用怎么配）─────────────────────────

/** curl / 请求头里给密钥占位的哨兵;渲染时按「是否揭示」替换成真值或打码值。 */
const KEY_TOKEN = "__FFLOCORE_VKEY__";

interface Integration {
  protoKey: string;
  protoLabel: string;
  baseUrl: string;
  endpoint: string;
  headers: { k: string; v: string }[];
  keyValue: string;
  keyMissing: boolean;
  params: { k: string; desc: string }[];
  curl: string;
}

/** 据「测过的」协议+模型 + 当前连接设置,算出其他应用接入网关该用的 base_url / 端点 / 鉴权 / 参数 + curl。
 *  与 Playground 实际发出的请求(client.ts buildRequest)对齐。key = 网关密钥(非上游 provider 真 key)。
 *  请求头/curl 里 key 处统一填 KEY_TOKEN 哨兵,渲染时再替换(默认打码,按需揭示)。 */
function buildIntegration(protocol: PlaygroundProtocol, model: string, s: Settings): Integration {
  const gw = (s.baseUrl ? s.baseUrl.replace(/\/+$/, "") : "") || window.location.origin;
  const proto = PROTOCOLS.find((p) => p.key === protocol);
  const protoLabel = proto ? proto.label : protocol;
  const q = (v: string) => `'${v}'`; // curl 单引号包裹
  const key = s.gatewayKey;
  const keyValue = key || "<网关密钥>";

  switch (protocol) {
    case "chat": {
      const endpoint = `${gw}/v1/chat/completions`;
      return {
        protoKey: protocol,
        protoLabel,
        baseUrl: `${gw}/v1`,
        endpoint,
        headers: [
          { k: "Authorization", v: `Bearer ${KEY_TOKEN}` },
          { k: "Content-Type", v: "application/json" },
        ],
        keyValue,
        keyMissing: !key,
        params: [
          { k: "model", desc: model },
          { k: "max_tokens", desc: "可选,输出上限" },
          { k: "temperature", desc: "可选,采样温度" },
          { k: "stream", desc: "可选,true = SSE 流式" },
        ],
        curl: [
          `curl ${endpoint} \\`,
          `  -H ${q(`Authorization: Bearer ${KEY_TOKEN}`)} \\`,
          `  -H ${q("Content-Type: application/json")} \\`,
          `  -d ${q(
            JSON.stringify({
              model,
              messages: [{ role: "user", content: "你好" }],
              max_tokens: 512,
            }),
          )}`,
        ].join("\n"),
      };
    }
    case "responses": {
      const endpoint = `${gw}/v1/responses`;
      return {
        protoKey: protocol,
        protoLabel,
        baseUrl: `${gw}/v1`,
        endpoint,
        headers: [
          { k: "Authorization", v: `Bearer ${KEY_TOKEN}` },
          { k: "Content-Type", v: "application/json" },
        ],
        keyValue,
        keyMissing: !key,
        params: [
          { k: "model", desc: model },
          { k: "input", desc: "用户输入(字符串或结构化)" },
          { k: "max_output_tokens", desc: "可选,输出上限(Responses 线专用名)" },
          { k: "stream", desc: "可选,true = SSE 流式" },
        ],
        curl: [
          `curl ${endpoint} \\`,
          `  -H ${q(`Authorization: Bearer ${KEY_TOKEN}`)} \\`,
          `  -H ${q("Content-Type: application/json")} \\`,
          `  -d ${q(JSON.stringify({ model, input: "你好", max_output_tokens: 512 }))}`,
        ].join("\n"),
      };
    }
    case "anthropic": {
      const endpoint = `${gw}/v1/messages`;
      return {
        protoKey: protocol,
        protoLabel,
        baseUrl: gw, // Anthropic SDK base_url = 网关根;SDK 自动补 /v1/messages
        endpoint,
        headers: [
          { k: "x-api-key", v: KEY_TOKEN },
          { k: "anthropic-version", v: "2023-06-01" },
          { k: "Content-Type", v: "application/json" },
        ],
        keyValue,
        keyMissing: !key,
        params: [
          { k: "model", desc: model },
          { k: "max_tokens", desc: "必填,输出上限" },
          { k: "temperature", desc: "可选,采样温度" },
          { k: "stream", desc: "可选,true = SSE 流式" },
        ],
        curl: [
          `curl ${endpoint} \\`,
          `  -H ${q(`x-api-key: ${KEY_TOKEN}`)} \\`,
          `  -H ${q("anthropic-version: 2023-06-01")} \\`,
          `  -H ${q("Content-Type: application/json")} \\`,
          `  -d ${q(
            JSON.stringify({
              model,
              max_tokens: 1024,
              messages: [{ role: "user", content: "你好" }],
            }),
          )}`,
        ].join("\n"),
      };
    }
    case "gemini": {
      const endpoint = `${gw}/v1beta/models/${model}:generateContent`;
      return {
        protoKey: protocol,
        protoLabel,
        baseUrl: `${gw}/v1beta`,
        endpoint,
        headers: [
          { k: "x-goog-api-key", v: KEY_TOKEN },
          { k: "Content-Type", v: "application/json" },
        ],
        keyValue,
        keyMissing: !key,
        params: [
          { k: "model（在 URL 路径里）", desc: model },
          { k: "generationConfig.temperature", desc: "可选,采样温度" },
          { k: "generationConfig.maxOutputTokens", desc: "可选,输出上限" },
        ],
        curl: [
          `curl ${endpoint} \\`,
          `  -H ${q(`x-goog-api-key: ${KEY_TOKEN}`)} \\`,
          `  -H ${q("Content-Type: application/json")} \\`,
          `  -d ${q(
            JSON.stringify({ contents: [{ role: "user", parts: [{ text: "你好" }] }] }),
          )}`,
        ].join("\n"),
      };
    }
  }
}

function IntegrationGuide({
  protocol,
  model,
  settings,
}: {
  protocol: PlaygroundProtocol;
  model: string;
  settings: Settings;
}) {
  const it = buildIntegration(protocol, model, settings);
  // 默认打码(回显本地已存的 key,非服务端下发);点「显示」临时揭示。
  const [revealed, setRevealed] = useState(false);
  const masked = it.keyMissing ? it.keyValue : maskKey(it.keyValue);
  // 把哨兵替换为真值或打码值(展示用 real=revealed;复制 curl 用 real=true 保证可跑)。
  const fill = (str: string, real: boolean) => str.split(KEY_TOKEN).join(real ? it.keyValue : masked);

  const rows: { k: string; v: string; mono?: boolean }[] = [
    { k: "网关地址（base_url）", v: it.baseUrl, mono: true },
    { k: "请求端点", v: `POST ${it.endpoint}`, mono: true },
    { k: "模型名（model）", v: model, mono: true },
    ...it.headers.map((h) => ({ k: `请求头 · ${h.k}`, v: fill(h.v, revealed), mono: true })),
  ];
  return (
    <Card
      title={`✅ 接入配置 · 把「${model}」给其他应用调用`}
      subtitle={`基于刚才通过的 ${it.protoLabel} 测试。其他应用按下表配置即可经网关调用同一模型。`}
      actions={
        !it.keyMissing ? (
          <button
            type="button"
            className="btn btn-ghost btn-sm"
            onClick={() => setRevealed((r) => !r)}
            title={revealed ? "隐藏密钥" : "显示密钥"}
          >
            {revealed ? "🙈 隐藏 Key" : "👁 显示 Key"}
          </button>
        ) : undefined
      }
    >
      <div className="table-wrap">
        <table className="table">
          <tbody>
            {rows.map((r) => (
              <tr key={r.k}>
                <td style={{ whiteSpace: "nowrap", color: "var(--text-dim)" }}>{r.k}</td>
                <td className={r.mono ? "mono" : undefined} style={{ wordBreak: "break-all" }}>
                  {r.v}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>

      {it.protoKey === "anthropic" && (
        <p className="muted" style={{ fontSize: 11, marginTop: 6 }}>
          鉴权头兼容：按 <code>Bearer</code> → <code>x-api-key</code> → <code>x-goog-api-key</code> 顺序尝试，先命中者胜。
          Claude Desktop / Claude Code CLI 用 <code>Bearer</code> 即可，无需改 <code>x-api-key</code>。
        </p>
      )}

      {it.keyMissing && (
        <p className="note note-warn" style={{ marginTop: 10 }}>
          ⚠ 当前「设置」未填网关密钥,上表 / curl 用了占位符 <code>&lt;网关密钥&gt;</code>。请到
          「密钥管理」<strong>签发一个密钥</strong> 给目标应用,再替换占位符。
        </p>
      )}

      <details style={{ marginTop: 10 }}>
        <summary style={{ cursor: "pointer", color: "var(--text-dim)" }}>curl连接测试</summary>
        <div style={{ marginTop: 8 }}>
          <CopyButton text={fill(it.curl, true)} label="复制 curl" />
        </div>
        <pre className="code" style={{ marginTop: 8 }}>
          {fill(it.curl, revealed)}
        </pre>
      </details>
    </Card>
  );
}

// ───────────────────────── 音视频生成测试（genmedia：图 / 文生音 / 视频）─────────────────────────

type MediaKind = "image" | "audio" | "video";

const MEDIA_KINDS: { key: MediaKind; label: string; sync: boolean }[] = [
  { key: "image", label: "图像生成", sync: true },
  { key: "audio", label: "文生音 TTS", sync: true },
  { key: "video", label: "视频生成", sync: false },
];

const MEDIA_DEFAULT_MODEL: Record<MediaKind, string> = {
  image: "gemini-3-pro-image",
  audio: "mimo-v2.5-tts",
  video: "",
};

function fmtMediaUsage(u: {
  input_tokens?: number;
  output_tokens?: number;
  total_tokens?: number;
}): string {
  const parts: string[] = [];
  if (u.input_tokens != null) parts.push(`in ${u.input_tokens}`);
  if (u.output_tokens != null) parts.push(`out ${u.output_tokens}`);
  if (u.total_tokens != null) parts.push(`total ${u.total_tokens}`);
  return parts.join(" · ") || "—";
}

interface MediaPreview {
  url: string; // object URL（已鉴权拉取）
}

/** 音视频生成测试面板：图/文生音同步直出，视频异步 submit + 轮询；产物经 vkey 鉴权取回后内联预览。 */
function MediaTestPanel({ settings }: { settings: Settings }) {
  const [kind, setKind] = useState<MediaKind>("image");
  const [model, setModel] = useState(MEDIA_DEFAULT_MODEL.image);
  const [prompt, setPrompt] = useState("一只在月球上弹吉他的柴犬，电影感打光");
  const [text, setText] = useState("你好，这是一段文字转语音的测试。");
  const [voice, setVoice] = useState("");
  const [audioFormat, setAudioFormat] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [usageText, setUsageText] = useState<string | null>(null);
  const [previews, setPreviews] = useState<MediaPreview[]>([]);
  const [job, setJob] = useState<GenMediaVideoJob | null>(null);
  const [elapsed, setElapsed] = useState<number | null>(null);
  const objUrlsRef = useRef<string[]>([]);
  // 同步生成请求（图/音/视频 submit）的 abort 句柄：切 kind / 卸载 / 新请求时 abort 旧的（#4）。
  const genAbortRef = useRef<AbortController | null>(null);

  // 当前 kind 可选的模型白名单（来自 /admin/genmedia/status）。图像合并 Gemini+SenseNova，视频合并两家。
  const [genStatus, setGenStatus] = useState<GenMediaStatusResponse | null>(null);
  // 单 in-flight + 单调 reqId：mount 与手动 ↻ 共用, 防旧响应覆盖新响应
  // (grok 二审新 P1-2；同 OrgProviderKeys refresh 范式)。
  const genStatusReqRef = useRef(0);
  const genStatusAbortRef = useRef<AbortController | null>(null);
  const fetchGenStatus = useCallback(() => {
    if (!settings.adminToken) {
      setGenStatus(null);
      return;
    }
    genStatusAbortRef.current?.abort();
    const ctrl = new AbortController();
    genStatusAbortRef.current = ctrl;
    const my = ++genStatusReqRef.current;
    getGenMediaStatus(settings, ctrl.signal)
      .then((s) => {
        if (my !== genStatusReqRef.current || ctrl.signal.aborted) return;
        setGenStatus(s);
      })
      .catch(() => {
        if (my !== genStatusReqRef.current || ctrl.signal.aborted) return;
        setGenStatus(null);
      });
  }, [settings]);
  useEffect(() => {
    fetchGenStatus();
    return () => genStatusAbortRef.current?.abort();
  }, [fetchGenStatus]);

  const modelOptions = getGenMediaModelOptions(kind, genStatus);
  const kindEnabled: boolean = (() => {
    if (!genStatus) return false;
    if (kind === "image") return genStatus.image.enabled || genStatus.image_sensenova.enabled;
    if (kind === "audio") return genStatus.audio.enabled;
    return genStatus.video_seedance.enabled || genStatus.video_veo.enabled;
  })();

  // P1-a: genStatus 异步到 / 切 kind 后, 若当前 model 不在新白名单且白名单非空 → 校正为白名单 first.
  // 只依赖 [genStatus, kind]（不挂 modelOptions, 每次合并都会生成新数组）+ setModel 函数式取最新 model，
  // 避免 stale closure。
  useEffect(() => {
    if (!genStatus) return;
    const opts = getGenMediaModelOptions(kind, genStatus);
    if (opts.length === 0) return;
    setModel((cur) => (opts.includes(cur) ? cur : opts[0]));
  }, [genStatus, kind]);

  const noKey = !settings.gatewayKey;

  const revokeAll = useCallback(() => {
    objUrlsRef.current.forEach((u) => URL.revokeObjectURL(u));
    objUrlsRef.current = [];
  }, []);
  // 卸载时：abort 在途生成请求 + 释放所有 object URL（防泄漏 / 防卸载后 setState）。
  useEffect(
    () => () => {
      genAbortRef.current?.abort();
      revokeAll();
    },
    [revokeAll],
  );

  // 产物取回端点（vkey + org 鉴权）→ object URL 预览。单个失败跳过；全部失败给出错误提示（#5）。
  const loadPreviews = useCallback(
    async (refs: { url: string }[], signal: AbortSignal) => {
      const out: MediaPreview[] = [];
      for (const r of refs) {
        try {
          const obj = await fetchArtifactObjectUrl(settings, r.url, signal);
          objUrlsRef.current.push(obj);
          out.push({ url: obj });
        } catch {
          /* 单产物取回失败：跳过，下方汇总判断 */
        }
      }
      if (signal.aborted) return;
      setPreviews(out);
      if (refs.length > 0 && out.length === 0) {
        setError("产物已生成，但取回失败（鉴权 / 网络）。请检查网关 API Key 或稍后重试。");
      }
    },
    [settings],
  );

  function resetResult() {
    setError(null);
    setUsageText(null);
    setJob(null);
    setElapsed(null);
    revokeAll();
    setPreviews([]);
  }

  function pickKind(k: MediaKind) {
    genAbortRef.current?.abort();
    setKind(k);
    // 默认选新 kind 白名单的 first 模型（若有）；保留手填或非白名单旧值（用户可能正打了自定义）。
    setModel((cur) => {
      const fallback = MEDIA_DEFAULT_MODEL[k] || "";
      const opts = getGenMediaModelOptions(k, genStatus);
      if (opts.length > 0 && !opts.includes(cur)) return opts[0];
      return cur || fallback;
    });
    resetResult();
  }

  async function generate(e: React.FormEvent) {
    e.preventDefault();
    if (busy) return;
    genAbortRef.current?.abort();
    const ctrl = new AbortController();
    genAbortRef.current = ctrl;
    setBusy(true);
    resetResult();
    const t0 = performance.now();
    try {
      if (kind === "image") {
        const res = await genMediaImage(settings, { model: model.trim(), prompt }, ctrl.signal);
        if (ctrl.signal.aborted) return;
        setUsageText(fmtMediaUsage(res.usage));
        setElapsed(Math.round(performance.now() - t0));
        await loadPreviews(res.artifacts, ctrl.signal);
      } else if (kind === "audio") {
        const res = await genMediaAudio(
          settings,
          {
            model: model.trim(),
            text,
            voice: voice.trim() || undefined,
            audio_format: audioFormat.trim() || undefined,
          },
          ctrl.signal,
        );
        if (ctrl.signal.aborted) return;
        setUsageText(fmtMediaUsage(res.usage));
        setElapsed(Math.round(performance.now() - t0));
        await loadPreviews([res.artifact], ctrl.signal);
      } else {
        // 视频：异步 submit → 立即返 job，下方轮询 effect 接管。
        const submitted = await genMediaVideoSubmit(
          settings,
          { model: model.trim(), prompt },
          ctrl.signal,
        );
        if (ctrl.signal.aborted) return;
        setJob(submitted);
      }
    } catch (err) {
      if (!ctrl.signal.aborted) setError(err instanceof Error ? err.message : String(err));
    } finally {
      if (genAbortRef.current === ctrl) genAbortRef.current = null;
      setBusy(false);
    }
  }

  // 视频 job 轮询：仅按 job.id 订阅（不随每次 poll 的状态更新重订阅）；setTimeout 自调度——立即首拉（#6）、
  // 链式间隔避免 setInterval 重叠（#7）、终态停止。只更新 job / failed 置错；产物取回交给下方独立 effect（#1）。
  useEffect(() => {
    if (!job || (job.status !== "pending" && job.status !== "running")) return;
    const ctrl = new AbortController();
    const jobId = job.id;
    let cancelled = false;
    let timer: ReturnType<typeof setTimeout> | null = null;
    const tick = async () => {
      try {
        const next = await genMediaVideoPoll(settings, jobId, ctrl.signal);
        if (cancelled || ctrl.signal.aborted) return;
        setJob(next);
        if (next.status === "failed") setError(next.error ?? "视频生成失败");
        if (next.status === "pending" || next.status === "running") {
          timer = setTimeout(tick, 3000);
        }
      } catch {
        if (!cancelled) timer = setTimeout(tick, 3000); // 瞬时失败：下一拍重试
      }
    };
    void tick(); // 立即首拉，不空等 3s
    return () => {
      cancelled = true;
      if (timer) clearTimeout(timer);
      ctrl.abort();
    };
    // 故意按 job?.id 订阅（非整个 job）：轮询期每次 setJob 不重订阅，单条链式轮询不被打断。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [job?.id, settings]);

  // 视频成功 → 用独立 AbortController 取回产物预览（不受轮询 effect cleanup 的 abort 影响，修 #1）。
  useEffect(() => {
    if (job?.status !== "succeeded" || !job.artifact) return;
    const ctrl = new AbortController();
    if (job.usage) setUsageText(`输出 ${job.usage.output_tokens ?? "—"} tokens`);
    void loadPreviews([{ url: job.artifact.url }], ctrl.signal);
    return () => ctrl.abort();
  }, [job, loadPreviews]);

  return (
    <div className="grid grid-pg">
      <Card title="请求">
        <div className="protocol-tabs" style={{ marginBottom: 4 }}>
          {MEDIA_KINDS.map((k) => (
            <button
              key={k.key}
              type="button"
              className={`ptab ${kind === k.key ? "is-active" : ""}`}
              onClick={() => pickKind(k.key)}
            >
              <span className="ptab-label">{k.label}</span>
              <span className="ptab-auth">{k.sync ? "同步" : "异步 job"}</span>
            </button>
          ))}
        </div>

        {noKey && (
          <ErrorBox>
            音视频生成走数据面 vkey 鉴权。请先到「设置」填网关 API Key（<code>sk_…</code>），
            或到「文本对话」用 401 自助签发一枚。
          </ErrorBox>
        )}

        <form className="form" onSubmit={generate}>
          <Field
            label="模型 (model)"
            hint={
              !settings.adminToken
                ? "需 Admin Token 才拉模型白名单(去「设置」填);可手填模型名"
                : modelOptions.length > 0
                  ? `从 ${modelOptions.length} 个白名单模型选择,或选「其它」手填`
                  : "当前能力未配置白名单(网关未启用或未配该类上游);可手填上游模型 id"
            }
          >
            {settings.adminToken && modelOptions.length > 0 ? (
              <div style={{ display: "flex", gap: 8 }}>
                <select
                  className="input"
                  style={{ flex: 1 }}
                  value={
                    modelOptions.includes(model) ? model : "__custom__"
                  }
                  onChange={(e) =>
                    setModel(e.target.value === "__custom__" ? "" : e.target.value)
                  }
                >
                  {modelOptions.map((m) => (
                    <option key={m} value={m}>
                      {m}
                    </option>
                  ))}
                  <option value="__custom__">其它(手填)…</option>
                </select>
                <button
                  type="button"
                  className="btn btn-ghost btn-sm"
                  onClick={fetchGenStatus}
                  title="刷新 genmedia 模型白名单(添加音视频模型后点此)"
                  aria-label="刷新 genmedia 模型白名单"
                >
                  ↻
                </button>
              </div>
            ) : null}
            {(modelOptions.length === 0 ||
              !modelOptions.includes(model)) && (
              <input
                className="input mono"
                style={{ marginTop: settings.adminToken && modelOptions.length > 0 ? 6 : 0 }}
                value={model}
                onChange={(e) => setModel(e.target.value)}
                spellCheck={false}
                placeholder={
                  modelOptions.length > 0
                    ? "手填模型名"
                    : kind === "image"
                      ? "gemini-3-pro-image"
                      : kind === "audio"
                        ? "mimo-v2.5-tts"
                        : "Seedance / Veo 上游模型 id"
                }
              />
            )}
            {!kindEnabled && settings.adminToken && (
              <p className="note" style={{ marginTop: 6, fontSize: 12 }}>
                平台未配该能力上游 key。若本组织已在「BYOK 设置」配了专属 key，可直接测试（走自备
                key）；否则到「添加音视频模型」配平台 key，或先配 BYOK 后再试。
              </p>
            )}
          </Field>

          {kind === "audio" ? (
            <>
              <Field label="文本（要合成的内容）">
                <textarea
                  className="input area"
                  value={text}
                  onChange={(e) => setText(e.target.value)}
                />
              </Field>
              <div className="grid grid-2">
                <Field label="音色 voice（可空）" hint="预置音色名；voiceclone 传参考音频 data URI">
                  <input
                    className="input"
                    value={voice}
                    onChange={(e) => setVoice(e.target.value)}
                    placeholder="（可选）如 冰糖 / Chloe"
                  />
                </Field>
                <Field label="格式 audio_format（可空）" hint="wav / mp3 / pcm16…默认 wav">
                  <input
                    className="input mono"
                    value={audioFormat}
                    onChange={(e) => setAudioFormat(e.target.value)}
                    placeholder="（可选）wav"
                    spellCheck={false}
                  />
                </Field>
              </div>
            </>
          ) : (
            <Field label="提示词 prompt">
              <textarea
                className="input area"
                value={prompt}
                onChange={(e) => setPrompt(e.target.value)}
              />
            </Field>
          )}

          <div className="form-actions">
            <button
              className="btn btn-primary"
              type="submit"
              disabled={
                busy ||
                noKey ||
                !model.trim()
                // 不再因平台 kindEnabled=false 硬禁用：本组织若配了 BYOK 专属 key，平台无 key 也能跑
                // （后端 genmedia_image_provider_for 即席构造）；两者皆无时后端返 503，上方 note 已提示。
              }
            >
              {busy ? (
                <Spinner label="生成中…" />
              ) : kind === "video" ? (
                "提交生成任务"
              ) : (
                "生成"
              )}
            </button>
          </div>
        </form>
      </Card>

      <Card
        title="结果"
        actions={
          <div className="resp-meta">
            {elapsed != null && <Badge tone="muted">{elapsed} ms</Badge>}
            {usageText && <Badge tone="info">{usageText}</Badge>}
          </div>
        }
      >
        {error && <ErrorBox>{error}</ErrorBox>}

        {kind === "video" && job && (
          <p className="note">
            任务 <span className="mono">{job.id}</span> · 状态{" "}
            <Badge
              tone={
                job.status === "succeeded" ? "ok" : job.status === "failed" ? "err" : "muted"
              }
            >
              {job.status}
            </Badge>
            {(job.status === "pending" || job.status === "running") && (
              <>
                {" "}
                <Spinner label="轮询中…" />
              </>
            )}
          </p>
        )}

        {busy && previews.length === 0 && <Spinner label="生成中…" />}
        {!busy && !error && previews.length === 0 && !job && (
          <p className="muted">填写后点「生成」，结果在此显示。</p>
        )}

        {previews.length > 0 && (
          <div style={{ display: "flex", flexDirection: "column", gap: 10 }}>
            {previews.map((p, i) => (
              <div key={i}>
                {kind === "image" && (
                  // eslint-disable-next-line jsx-a11y/img-redundant-alt
                  <img src={p.url} alt="生成图像" style={{ maxWidth: "100%", borderRadius: 6 }} />
                )}
                {kind === "audio" && (
                  // eslint-disable-next-line jsx-a11y/media-has-caption
                  <audio controls src={p.url} style={{ width: "100%" }} />
                )}
                {kind === "video" && (
                  // eslint-disable-next-line jsx-a11y/media-has-caption
                  <video controls src={p.url} style={{ maxWidth: "100%", borderRadius: 6 }} />
                )}
              </div>
            ))}
          </div>
        )}
      </Card>
    </div>
  );
}
