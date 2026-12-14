import { useState } from "react";
import type { Identity } from "../App";
import { getLocalIps, reloadKernel, syncCloudflareDns } from "../api/client";
import type { LocalIpCandidate } from "../api/types";
import { validateBaseUrl, type Settings } from "../api/settings";
import { Badge, Card, ErrorBox, Field, Spinner } from "../components/ui";

/** 身份卡:粘 token 后 whoami 解析出的当前身份（平台/租户、角色、org）。未解析则提示去填令牌。 */
function IdentityCard({ identity }: { identity: Identity | null }) {
  if (!identity) {
    return (
      <Card title="当前身份">
        <p className="note">
          未识别到有效管理身份。填入下方<strong>管理密钥</strong>后，控制台会自动调
          <span className="mono"> GET /admin/me </span>识别你的身份（平台运营 / 组织）、角色与可访问范围。
        </p>
      </Card>
    );
  }
  const scopeLabel = identity.scope === "tenant" ? "组织" : "平台";
  return (
    <Card title="当前身份">
      <div className="form" style={{ gap: 6 }}>
        <div>
          <Badge tone={identity.scope === "tenant" ? "info" : "ok"}>{scopeLabel}</Badge>{" "}
          <Badge tone="muted">{identity.role}</Badge>
          {identity.scope === "tenant" && identity.orgId && (
            <>
              {" "}
              组织 <span className="mono">{identity.orgId}</span>
              {identity.label ? `（${identity.label}）` : ""}
            </>
          )}
        </div>
        <p className="note">
          {identity.scope === "tenant"
            ? "组织身份：仅能操作本组织（跨组织一律 403），导航已按你的角色能力过滤、平台专属页（模型/路由/数据流程）不展示。"
            : "平台身份（我方运营）：跨组织。导航按角色能力过滤，服务端按所粘 token 强制鉴权。"}
        </p>
        <p className="note mono" style={{ opacity: 0.7 }}>
          actor：{identity.actor}
        </p>
      </div>
    </Card>
  );
}

export function SettingsView({
  settings,
  onSave,
  onRefresh,
  identity,
}: {
  settings: Settings;
  onSave: (s: Settings) => void;
  onRefresh: () => void;
  identity: Identity | null;
}) {
  const [draft, setDraft] = useState<Settings>(settings);
  const [saved, setSaved] = useState(false);
  const [cleared, setCleared] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const set = <K extends keyof Settings>(k: K, v: Settings[K]) =>
    setDraft((d) => ({ ...d, [k]: v }));

  function save() {
    // F39：非空绝对基址强制 https（本机例外）——凭证经鉴权头发往该地址，不放行明文 http。
    const err = validateBaseUrl(draft.baseUrl);
    if (err) {
      setError(err);
      return;
    }
    setError(null);
    onSave(draft);
    setSaved(true);
    setTimeout(() => setSaved(false), 1500);
    onRefresh();
  }

  // F21：一键清除全部凭证（gatewayKey + adminToken + 内容读取 break-glass；保留 baseUrl 便于重连）。
  // 走 saveSettings 空值路径：localStorage 重写为无凭证记录、sessionStorage removeItem。
  function clearCredentials() {
    const next: Settings = { ...draft, gatewayKey: "", adminToken: "", contentReadToken: "" };
    setDraft(next);
    setError(null);
    onSave(next);
    setCleared(true);
    setTimeout(() => setCleared(false), 1500);
    onRefresh(); // 连接状态立即按清除后的凭证重判（grok 复核 P2#3）
  }

  return (
    <div className="view">
      <header className="view-head">
        <div>
          <h1>设置</h1>
          <p className="view-sub">本页信息仅存于本地不外发。 基址留空默认本地。</p>
        </div>
      </header>

      <IdentityCard identity={identity} />

      <Card title="网关连接">
        <div className="form">
          <Field
            label="本机地址 (baseUrl)"
            hint="留空走同源 dev proxy（→ http://127.0.0.1:9999）；填绝对地址则直连，需网关放开 CORS"
          >
            <input
              className="input mono"
              placeholder="（留空 = 同源）http://127.0.0.1:9999"
              value={draft.baseUrl}
              onChange={(e) => set("baseUrl", e.target.value)}
              spellCheck={false}
            />
          </Field>
          <Field
            label="局域网访问地址 (gatewayExternalUrl)"
            hint="生成给客户/租户的一键配置脚本时使用的地址（「可用模型」页分发脚本的 ANTHROPIC_BASE_URL 等取自此处）；留空则回退用上方 baseUrl。局域网 IP 或域名均可，例：https://fflocore.example.com:8443 或 http://192.168.1.34:9999"
          >
            <input
              className="input mono"
              placeholder="（留空 = 回退 baseUrl）https://fflocore.example.com:8443"
              value={draft.gatewayExternalUrl}
              onChange={(e) => set("gatewayExternalUrl", e.target.value)}
              spellCheck={false}
            />
          </Field>
          <LanIpSyncPanel settings={draft} gatewayExternalUrl={draft.gatewayExternalUrl} />
          <Field
            label="管理密钥"
            hint="经 Authorization: Bearer 发送，用于 /admin/* 控制面。可填平台 token（FFLOCORE_ADMIN_TOKEN_*）或组织管理凭证（mk_… 开头，组织 Owner/运维登录用，「组织凭证」签发）。⚠️ 别和调模型的网关 API Key（sk_…）混用。"
          >
            <input
              className="input mono"
              type="password"
              placeholder="平台 token 或组织管理凭证 mk_…"
              value={draft.adminToken}
              onChange={(e) => set("adminToken", e.target.value)}
              autoComplete="off"
            />
          </Field>
          <Field
            label="内容读取令牌 (break-glass key)"
            hint="仅用于「数据流程 · 请求日志」的原文回放 / 检索。平台读租户内容须经「内容读取」页发起请求 → 该组织 Owner 审批 → 在自己的申请记录里取回一把 bgk_… key，粘到此处即可读，**窗口过期自动失效**。平台及非 Owner 角色的管理密钥不能读留存内容；组织 Owner 的管理密钥可直读本组织（D-PRIV，每次读强制落审计）。留空则平台内容读取停用。"
          >
            <input
              className="input mono"
              type="password"
              placeholder="bgk_…（审批后从申请记录取回；不读留存原文时留空）"
              value={draft.contentReadToken}
              onChange={(e) => set("contentReadToken", e.target.value)}
              autoComplete="off"
            />
          </Field>
          <p className="note">
            <strong>网关 API Key</strong>（格式 <span className="mono">sk_…</span>），<strong>1 个 API Key 适配多种协议</strong>：
            「模型测试」/ 你的应用调哪个协议（Chat / Responses / Messages / Gemini），
            就由它自动判断对应鉴权头（Bearer / x-api-key / x-goog-api-key）。网关侧 vkey <strong>不绑协议</strong>
            （仅按哈希查库 + 模型白名单）。<strong>这里不是 provider 提供的 API Key</strong>，先到「密钥管理」
            <strong>签发</strong>一个再填到这里。
          </p>
          <Field
            label="密钥 API Key（sk_ 开头）"
            hint="同一把 key 用于 Chat / Responses / Messages / Gemini;按调用协议自动选鉴权头"
          >
            <input
              className="input mono"
              type="password"
              placeholder="sk_…（网关密钥）"
              value={draft.gatewayKey}
              onChange={(e) => set("gatewayKey", e.target.value)}
              autoComplete="off"
            />
          </Field>
          {error && <ErrorBox>{error}</ErrorBox>}
          <div className="form-actions">
            <button className="btn btn-primary" onClick={save}>
              {saved ? "已保存 ✓" : "保存设置"}
            </button>
            <button
              className="btn"
              onClick={clearCredentials}
              title="清除本浏览器存储的管理密钥与网关 API Key（保留基址）"
            >
              {cleared ? "已清除 ✓" : "清除凭证"}
            </button>
          </div>
        </div>
      </Card>

      {/* 热重载是平台专属（PlatformOnly）——租户身份调会 403，故对租户隐藏。 */}
      {identity?.scope !== "tenant" && <ReloadCard settings={settings} onRefresh={onRefresh} />}
    </div>
  );
}

function ReloadCard({ settings, onRefresh }: { settings: Settings; onRefresh: () => void }) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [status, setStatus] = useState<string | null>(null);

  async function reload() {
    setBusy(true);
    setError(null);
    setStatus(null);
    try {
      const res = await reloadKernel(settings);
      setStatus(res.kernel_status);
      onRefresh();
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  }

  return (
    <Card>
      <div className="reload-row">
        <button className="btn btn-primary" onClick={reload} disabled={busy}>
          {busy ? <Spinner label="重启中…" /> : "↻ 重启"}
        </button>
        {status && (
          <span className="reload-result">
            内核状态：<Badge tone={status === "ready" ? "ok" : "warn"}>{status}</Badge>
          </span>
        )}
      </div>
      {error && <ErrorBox>{error}</ErrorBox>}
    </Card>
  );
}

/** 局域网 HTTPS 域名一键同步：探测本机非回环网卡 IP，管理员选一个后写进 Cloudflare DNS A 记录。
 *  对应 docs/deployment.md §6.2——DHCP 换 IP 后手改 DNS 记录容易漏改/改错网卡，这里给个更不容易出错的路径，
 *  但选哪个 IP 仍需人工点一下（多网卡时机器猜不出该用哪张，见 crates/fflocore-gateway/src/admin/network.rs）。 */
function LanIpSyncPanel({
  settings,
  gatewayExternalUrl,
}: {
  settings: Settings;
  gatewayExternalUrl: string;
}) {
  const [ips, setIps] = useState<LocalIpCandidate[] | null>(null);
  const [probing, setProbing] = useState(false);
  const [syncingIp, setSyncingIp] = useState<string | null>(null);
  const [result, setResult] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  const domain = (() => {
    try {
      return new URL(gatewayExternalUrl).hostname || null;
    } catch {
      return null;
    }
  })();

  async function probe() {
    setProbing(true);
    setError(null);
    setResult(null);
    try {
      setIps(await getLocalIps(settings));
    } catch (err) {
      setIps(null);
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setProbing(false);
    }
  }

  async function syncTo(ip: string) {
    if (!domain) return;
    setSyncingIp(ip);
    setError(null);
    setResult(null);
    try {
      const res = await syncCloudflareDns(settings, domain, ip);
      setResult(
        `${res.created ? "已新建" : "已更新"} ${res.zone_name} 下的 A 记录 → ${res.content}`,
      );
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setSyncingIp(null);
    }
  }

  return (
    <div style={{ marginTop: 4 }}>
      <button className="btn btn-ghost btn-sm" onClick={probe} disabled={probing || !domain}>
        {probing ? <Spinner label="探测中…" /> : "🌐 探测本机 IP 并同步到 Cloudflare"}
      </button>
      {!domain && (
        <p className="note" style={{ marginTop: 4 }}>
          先在上方填局域网访问地址（含域名，如 https://fflocore.example.com:8888）才能同步。
        </p>
      )}
      {ips && ips.length === 0 && <p className="note">未探测到非回环网卡 IPv4。</p>}
      {ips && ips.length > 0 && (
        <div style={{ display: "flex", flexWrap: "wrap", gap: 6, marginTop: 6 }}>
          {ips.map((c) => (
            <button
              key={c.interface + c.ip}
              className="btn btn-ghost btn-sm mono"
              onClick={() => syncTo(c.ip)}
              disabled={syncingIp !== null}
              title={`把 ${domain} 的 Cloudflare A 记录改成这个 IP`}
            >
              {syncingIp === c.ip ? <Spinner label="同步中…" /> : `${c.interface} · ${c.ip}`}
            </button>
          ))}
        </div>
      )}
      {result && (
        <p className="note" style={{ color: "var(--ok, green)" }}>
          ✓ {result}
        </p>
      )}
      {error && <ErrorBox>{error}</ErrorBox>}
    </div>
  );
}
