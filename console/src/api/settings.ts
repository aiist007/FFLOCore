// 连接设置（持久化分层）：网关基址 + 租户虚拟 key 存 localStorage；admin token 存 sessionStorage。
// 默认基址为空串 = 同源（走 Vite dev proxy 转发到网关）。
//
// 安全取舍（审计 F6/R6；2026-06-10 用户拍板执行原注释「升级路径」）：
// - **baseUrl + gatewayKey（租户 VirtualKey）**：维持 localStorage（刷新/重开标签免重填）。它是网关
//   虚拟 key（可撤销、按白名单限权），非上游 provider 真 key——上游真 key 仅网关侧 Secret 后端持有、
//   永不下发前端。
// - **adminToken（控制面最高权限）**：移 sessionStorage（关标签即失效，收敛暴露窗口）；loadSettings
//   会把旧版 localStorage 里的 adminToken 残留一次性迁移并抹除。
// - **F21**：设置页提供「清除凭证」按钮（走 saveSettings 空值路径：localStorage 重写无凭证记录、
//   sessionStorage removeItem）。
// - **F39**：非空绝对 baseUrl 经 validateBaseUrl 强制 https（localhost/127.0.0.1/[::1] 例外，本地
//   开发直连网关用）——admin token/vkey 经鉴权头发往该地址，明文 http 出网=凭证裸奔。
//   网关侧同步上了 CSP `connect-src 'self' https:`（app.rs），两侧同界。

export interface Settings {
  /** 网关基址；空 = 同源（dev proxy）。例：http://127.0.0.1:9999 */
  baseUrl: string;
  /** 网关外部访问地址（局域网 IP + 端口）：生成给 tenant 用户的配置/脚本时使用。
   *  例：http://192.168.1.34:9999 或 http://100.64.0.1:9999（Tailscale）。空则回退 baseUrl。 */
  gatewayExternalUrl: string;
  /** 网关虚拟 Key（sk_…）。**一把通吃四协议**——按所选协议塞进对应鉴权头（Bearer / x-api-key /
   *  x-goog-api-key）。网关侧 vkey 不绑协议（仅哈希查库 + 模型白名单），故无需按协议各存一把。
   *  非上游 provider key（上游真 key 仅网关侧 Secret 后端持有、永不下发）。 */
  gatewayKey: string;
  /** 控制面 admin token：发现向导 / 热重载 / 用量 / 审计等经 Authorization: Bearer 发送。可填**平台 token**
   *  （FFLOCORE_ADMIN_TOKEN_* 各角色）或**租户管理凭证**（`mk_…`，租户 Owner/运维登录用，「组织凭证」签发）。
   *  ⚠️ 别与调模型的网关 API Key（`sk_…` vkey）混用。**不含留存内容读取**——内容读走下方独立 break-glass 令牌。 */
  adminToken: string;
  /** 留存**内容读取 break-glass 令牌**（每次审批动态颁发的短命 `bgk_…` key，ADR 0014 D-PRIV；
   *  静态 `FFLOCORE_ADMIN_TOKEN_CONTENT_READ` 已废弃）：仅用于「数据流程 · 请求日志」的原文回放 / 检索 / 读单条——任何角色
   *  （含超管）的 admin token 读内容均 403，须另持此令牌。与 adminToken 同存 sessionStorage（关标签即失效）；
   *  为空则内容读取功能停用。 */
  contentReadToken: string;
}

const KEY = "fflocore.settings.v1";
/** adminToken 独立存 sessionStorage（R6：最高权限凭证关标签即失效）。 */
const ADMIN_KEY = "fflocore.admin-token.v1";
/** 内容读取 break-glass 令牌同存 sessionStorage（D-PRIV：内容读取凭证亦最敏感，关标签即失效）。 */
const CONTENT_KEY = "fflocore.content-read-token.v1";

const DEFAULTS: Settings = {
  baseUrl: "",
  gatewayExternalUrl: "",
  gatewayKey: "",
  adminToken: "",
  contentReadToken: "",
};

/** v1 旧结构：三协议各一把 key（openaiKey/anthropicKey/geminiKey）+ adminToken 曾同存 localStorage。 */
interface LegacySettings {
  openaiKey?: string;
  anthropicKey?: string;
  geminiKey?: string;
}

export function loadSettings(): Settings {
  let fromLocal: Partial<Settings> & LegacySettings = {};
  try {
    let raw = localStorage.getItem(KEY);
    // 2026-08 项目改名 Pantheon→FFLOCore 的一次性迁移：新键缺失时读旧键。
    if (!raw) {
      const legacy = localStorage.getItem("pantheon.settings.v1");
      if (legacy) {
        raw = legacy;
        try {
          localStorage.setItem(KEY, legacy);
        } catch {
          /* 写不进=不迁移，保留旧键待下次加载重试 */
        }
      }
    }
    // 旧键清扫必须**在上面的 if 之外**：清扫原先嵌在 `if (!raw)` 里，于是新键一旦存在整段就被跳过，
    // 旧键再没有任何代码路径删得掉。而两键并存是真实可达的——旧 bundle 的并发标签页下次保存会把
    // `pantheon.settings.v1` 写回来；「旧二进制+双前缀」回滚再前滚同理。旧 blob 里装着 gatewayKey
    // （数据面 vkey），孤儿化 = 一把凭证永久留在 localStorage 且 saveSettings 的「清除凭证」扫不到它。
    // 保留原有安全语义：只有确认新键真落了才删旧键（写失败时不删，下次加载重试）。
    try {
      if (localStorage.getItem(KEY)) localStorage.removeItem("pantheon.settings.v1");
    } catch {
      /* 隐私模式等可能读写不了，忽略 */
    }
    if (raw) fromLocal = JSON.parse(raw) as Partial<Settings> & LegacySettings;
  } catch {
    /* 解析失败按空处理 */
  }
  let adminToken = "";
  let contentReadToken = "";
  try {
    adminToken = sessionStorage.getItem(ADMIN_KEY) ?? "";
    contentReadToken = sessionStorage.getItem(CONTENT_KEY) ?? "";
    // 改名迁移：同标签页刷新时旧键令牌仍在 sessionStorage，搬到新键免重贴。
    if (!adminToken) {
      const l = sessionStorage.getItem("pantheon.admin-token.v1");
      if (l) {
        adminToken = l;
        sessionStorage.setItem(ADMIN_KEY, l);
        sessionStorage.removeItem("pantheon.admin-token.v1");
      }
    }
    if (!contentReadToken) {
      const l = sessionStorage.getItem("pantheon.content-read-token.v1");
      if (l) {
        contentReadToken = l;
        sessionStorage.setItem(CONTENT_KEY, l);
        sessionStorage.removeItem("pantheon.content-read-token.v1");
      }
    }
  } catch {
    /* 隐私模式等可能读不了，忽略 */
  }
  // F39 读侧闸（grok 复核 P1#2）：遗留/被篡改的持久化 baseUrl 若不合规（如旧存的 http 远端），
  // 加载即生效会把凭证持续发往明文目标，直到下次保存才被表单校验拦住——故加载时即校验，
  // 不合规直接降级回同源（空基址），用户须在设置页重填合规地址。
  let baseUrl = fromLocal.baseUrl ?? DEFAULTS.baseUrl;
  const baseUrlErr = validateBaseUrl(baseUrl);
  if (baseUrlErr) {
    console.warn(`已忽略不合规的持久化基址（${baseUrlErr}），回落同源`);
    baseUrl = "";
  }
  const settings: Settings = {
    baseUrl,
    gatewayExternalUrl: fromLocal.gatewayExternalUrl ?? DEFAULTS.gatewayExternalUrl,
    // 向后兼容:旧版三协议字段 → 单 gatewayKey（同一把 vkey 本就通吃,取首个非空即可）。
    gatewayKey:
      fromLocal.gatewayKey ||
      fromLocal.openaiKey ||
      fromLocal.anthropicKey ||
      fromLocal.geminiKey ||
      "",
    adminToken,
    contentReadToken,
  };
  // 一次性迁移（R6）：旧版把 adminToken 存 localStorage——搬去 sessionStorage、**确认真落了**才重写
  // 本地记录抹除残留（grok 复核 P2#1：隐私模式等 session 写失败时若先抹 local，刷新后凭证静默丢失；
  // 落不了就维持旧态，安全姿态不变差、可用性不受损）。
  if (typeof fromLocal.adminToken === "string" && fromLocal.adminToken) {
    if (!settings.adminToken) settings.adminToken = fromLocal.adminToken;
    let sessionPersisted = false;
    try {
      sessionStorage.setItem(ADMIN_KEY, settings.adminToken);
      sessionPersisted = sessionStorage.getItem(ADMIN_KEY) === settings.adminToken;
    } catch {
      /* 写不进=不迁移 */
    }
    if (sessionPersisted) saveSettings(settings);
  }
  return settings;
}

export function saveSettings(s: Settings): void {
  try {
    // 显式构造：adminToken 绝不写入 localStorage（R6），旧 legacy 字段亦不回流。
    localStorage.setItem(KEY, JSON.stringify({ baseUrl: s.baseUrl, gatewayExternalUrl: s.gatewayExternalUrl, gatewayKey: s.gatewayKey }));
    // 同步清掉改名前的旧键：F21「一键清除全部凭证」走的就是本函数，若不在这里扫，旧 blob 里的
    // gatewayKey 会在用户看到「已清除」之后依然留在 localStorage 里——安全承诺与实际行为不符。
    localStorage.removeItem("pantheon.settings.v1");
  } catch {
    /* 隐私模式等可能写不进，忽略 */
  }
  try {
    if (s.adminToken) sessionStorage.setItem(ADMIN_KEY, s.adminToken);
    else sessionStorage.removeItem(ADMIN_KEY);
  } catch {
    /* 同上 */
  }
  try {
    if (s.contentReadToken) sessionStorage.setItem(CONTENT_KEY, s.contentReadToken);
    else sessionStorage.removeItem(CONTENT_KEY);
  } catch {
    /* 同上 */
  }
}

/** 获取网关外部访问地址（生成给 tenant 用户的配置用）：优先 gatewayExternalUrl，回退 baseUrl。 */
export function getExternalUrl(s: Settings): string {
  return (s.gatewayExternalUrl || s.baseUrl || "http://127.0.0.1:9999").replace(/\/$/, "");
}

/** F39：基址校验——空=同源合法；绝对地址须可解析且 http(s)；除本机（localhost/127.0.0.1/[::1]）外
 *  强制 https。返回错误文案；null=合法。 */
export function validateBaseUrl(baseUrl: string): string | null {
  const trimmed = baseUrl.trim();
  if (!trimmed) return null;
  let url: URL;
  try {
    url = new URL(trimmed);
  } catch {
    return "基址须为完整绝对地址（如 https://gateway.example.com）或留空走同源";
  }
  if (url.protocol === "https:") return null;
  if (url.protocol !== "http:") return "基址仅支持 http(s) 协议";
  const localHosts = ["localhost", "127.0.0.1", "[::1]"];
  if (localHosts.includes(url.hostname)) return null;
  return "非本机地址必须使用 https——凭证经鉴权头发往该地址，明文 http 等于裸奔";
}

/** 拼接基址 + 路径；基址为空时返回相对路径（同源代理）。 */
export function joinUrl(baseUrl: string, path: string): string {
  if (!baseUrl) return path;
  return baseUrl.replace(/\/+$/, "") + path;
}
