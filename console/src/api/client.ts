// 网关 HTTP 接线层：健康探针 / 发现向导 / 热重载 / 四协议推理（非流式 + SSE 流式）。
// 所有路径相对网关基址（见 settings.joinUrl）；基址为空时走同源 dev proxy。

import { parseSse } from "./sse";
import { joinUrl, type Settings } from "./settings";
import type {
  AddProviderRequest,
  AddProviderResponse,
  GenMediaStatusResponse,
  GenMediaImageResult,
  GenMediaAudioResult,
  GenMediaVideoJob,
  SetGenMediaConfigRequest,
  AdminCredentialView,
  ApplyDraftResponse,
  AuditFilters,
  DeleteBatchResponse,
  DeleteBudgetResponse,
  DeletedAdminCredentialResponse,
  DeleteModelResponse,
  AuditListResponse,
  BreakGlassView,
  BudgetsResponse,
  CreateBreakGlassBody,
  DeletedBreakGlassResponse,
  IssuedAdminCredentialResponse,
  MeResponse,
  CostDimension,
  CostResponse,
  CredentialsListResponse,
  DeleteCredentialResponse,
  DeleteOrgResponse,
  RotationPoolView,
  SetCredentialResponse,
  AppendConditionalRequest,
  IssuedVkeyResponse,
  IssuedJoinCodeResponse,
  JoinCodeView,
  JoinCodeRevokeResponse,
  OrgProfileResponse,
  LiveModelsResponse,
  CapabilityScanResponse,
  LocalIpCandidate,
  CloudflareDnsSyncResponse,
  LogsResponse,
  ModelsResponse,
  OrgsResponse,
  OverlayExportResponse,
  UploadOverlayRequest,
  UploadOverlayResponse,
  OverlayHistoryResponse,
  RollbackOverlayRequest,
  PlaygroundProtocol,
  ProjectInfo,
  RateLimitsResponse,
  SetRateLimitRequest,
  ReadyzResponse,
  ReloadResponse,
  RemoveProviderResponse,
  RenamedInfo,
  RetentionConfig,
  RetentionDeleteResponse,
  RetentionExportFilters,
  RetentionExportPage,
  RetentionPage,
  RetentionReplayBundle,
  RetentionSearchFilters,
  RetentionSummary,
  RetentionSummaryFilters,
  RetentionTier,
  RoutingMode,
  RoutingStatusResponse,
  SetBudgetPayload,
  SetBudgetResponse,
  SetRoutingResponse,
  TeamInfo,
  TenantOrgInfo,
  TenantTreeResponse,
  UpdateConditionalRequest,
  UpdatedVkeyResponse,
  UpsertCategoryRequest,
  UsageFilters,
  UsageResponse,
  VkeyStateResponse,
} from "./types";

/** 从网关错误信封里抽出人类可读消息（四协议信封形态不一，逐一兜底）。 */
function errorMessage(body: unknown, fallback: string): string {
  if (body && typeof body === "object") {
    const b = body as Record<string, unknown>;
    const err = b.error;
    if (typeof err === "string") return err;
    if (err && typeof err === "object") {
      const m = (err as Record<string, unknown>).message;
      if (typeof m === "string") return m;
    }
  }
  return fallback;
}

/** 提取错误体 `error.type`（机器码，如 `mining_not_opted_in`）；缺失/非对象 → undefined。 */
function errorCode(body: unknown): string | undefined {
  if (body && typeof body === "object") {
    const err = (body as Record<string, unknown>).error;
    if (err && typeof err === "object") {
      const t = (err as Record<string, unknown>).type;
      if (typeof t === "string") return t;
    }
  }
  return undefined;
}

/** 提取错误体 `error.details`（机器可读附注，如删凭证 `credential_in_use` 的引用模型清单 + 该集合指纹）；
 *  缺失 / 类型不符 → undefined（调用方据此退回只展示 message，不臆造清单）。 */
function errorDetails(body: unknown): Record<string, unknown> | undefined {
  if (body && typeof body === "object") {
    const err = (body as Record<string, unknown>).error;
    if (err && typeof err === "object") {
      const details = (err as Record<string, unknown>).details;
      if (details && typeof details === "object") return details as Record<string, unknown>;
    }
  }
  return undefined;
}

/** `error.details.models`：字符串数组才认，否则 undefined。 */
function detailModels(details: Record<string, unknown> | undefined): string[] | undefined {
  const models = details?.models;
  return Array.isArray(models) && models.every((m) => typeof m === "string")
    ? (models as string[])
    : undefined;
}

/** `error.details.models_to_delete`：其中会被**整个删除**的模型（其余只是少一条 failover 路）。 */
function detailModelsToDelete(details: Record<string, unknown> | undefined): string[] | undefined {
  const models = details?.models_to_delete;
  return Array.isArray(models) && models.every((m) => typeof m === "string")
    ? (models as string[])
    : undefined;
}

/** `error.details.reference_version`：服务端下发的定长引用集指纹，确认后原样回带。 */
function detailReferenceVersion(details: Record<string, unknown> | undefined): string | undefined {
  const v = details?.reference_version;
  return typeof v === "string" ? v : undefined;
}

async function readJson(resp: Response): Promise<unknown> {
  const text = await resp.text();
  if (!text) return null;
  try {
    return JSON.parse(text);
  } catch {
    return text;
  }
}

// ───────────────────────── 中继闸错误（缺口②）─────────────────────────

export type GatewayErrorKind =
  | "auth"
  | "forbidden"
  | "budget"
  | "rate_limited"
  | "bad_request"
  | "upstream"
  | "unknown";

/** 网关错误：携 HTTP status + 归类 kind +（429）退避秒数 + 错误体 `error.type` 机器码；
 *  `message` 即面向用户的友好中文。`code` 用于在同一状态码下细辨语义（如 403 mining_not_opted_in vs 角色不足）。 */
export class GatewayError extends Error {
  readonly status: number;
  readonly kind: GatewayErrorKind;
  readonly retryAfterSeconds?: number;
  /** 响应体 `error.type`（后端机器可辨码，如 `mining_not_opted_in`）；缺失 → undefined。 */
  readonly code?: string;
  /** 响应体 `error.details.models`（机器可读模型清单，如删凭证被拒时服务端实际查到的引用模型）。 */
  readonly detailModels?: string[];
  /** 响应体 `error.details.models_to_delete`（其中会被整个删除的模型，其余只是少一条路）。 */
  readonly detailModelsToDelete?: string[];
  /** 响应体 `error.details.reference_version`（该引用集的定长指纹，二次确认时原样回带）。 */
  readonly referenceVersion?: string;

  constructor(
    status: number,
    kind: GatewayErrorKind,
    message: string,
    retryAfterSeconds?: number,
    code?: string,
    detailModels?: string[],
    referenceVersion?: string,
    detailModelsToDelete?: string[],
  ) {
    super(message);
    this.name = "GatewayError";
    this.status = status;
    this.kind = kind;
    this.retryAfterSeconds = retryAfterSeconds;
    this.code = code;
    this.detailModels = detailModels;
    this.referenceVersion = referenceVersion;
    this.detailModelsToDelete = detailModelsToDelete;
  }
}

/** status → (kind, 友好中文前缀)。400/5xx/未知再接上游 message 补充细节。 */
function classifyStatus(status: number): { kind: GatewayErrorKind; base: string } {
  switch (status) {
    case 401:
      return { kind: "auth", base: "鉴权失败：密钥缺失或无效（到「设置」填对应协议的 Key）。" };
    case 403:
      return { kind: "forbidden", base: "无权限：该 Key 无此操作权限，或 admin 门未通过。" };
    case 402:
      return { kind: "budget", base: "预算超限：该用户已达预算硬阈，请联系管理员调额。" };
    case 429:
      return { kind: "rate_limited", base: "请求过频：已达限流（RPM/TPM）。" };
    case 400:
      return { kind: "bad_request", base: "请求有误（通常是模型名或参数问题）。" };
    default:
      return status >= 500
        ? { kind: "upstream", base: `网关或上游错误（HTTP ${status}）。` }
        : { kind: "unknown", base: `请求失败（HTTP ${status}）。` };
  }
}

/** 解析 Retry-After 头（网关 P2b.3 发整数秒）；缺失/非数/负数 → undefined。 */
function parseRetryAfter(resp: Response): number | undefined {
  const raw = resp.headers.get("retry-after");
  if (!raw) return undefined;
  const n = Number.parseInt(raw.trim(), 10);
  return Number.isFinite(n) && n >= 0 ? n : undefined;
}

/** 从网关非 2xx 响应构造 GatewayError：状态友好文案 + 上游 message 补充 + 429 退避。 */
export function gatewayError(resp: Response, body: unknown): GatewayError {
  const { kind, base } = classifyStatus(resp.status);
  const upstream = errorMessage(body, "");
  let message = base;
  if ((kind === "bad_request" || kind === "upstream" || kind === "unknown") && upstream) {
    message = `${base}${upstream}`;
  }
  let retryAfterSeconds: number | undefined;
  if (kind === "rate_limited") {
    retryAfterSeconds = parseRetryAfter(resp);
    if (retryAfterSeconds !== undefined) {
      message = `${base}请 ${retryAfterSeconds} 秒后重试。`;
    }
  }
  return new GatewayError(resp.status, kind, message, retryAfterSeconds, errorCode(body));
}

// ───────────────────────── 健康 / 就绪 ─────────────────────────

export async function getReadyz(s: Settings, signal?: AbortSignal): Promise<ReadyzResponse> {
  const resp = await fetch(joinUrl(s.baseUrl, "/readyz"), { signal });
  if (!resp.ok) throw new Error(`/readyz HTTP ${resp.status}`);
  return (await resp.json()) as ReadyzResponse;
}

export async function getHealthz(s: Settings, signal?: AbortSignal): Promise<boolean> {
  const resp = await fetch(joinUrl(s.baseUrl, "/healthz"), { signal });
  return resp.ok;
}

// ───────────────────────── 控制面：发现向导 ─────────────────────────

/** 控制面 admin 鉴权头：配了 admin token 时附 `Authorization: Bearer`（网关 FFLOCORE_ADMIN_TOKEN 门——
 *  未配 → /admin/* 一律 403，配错 → 401）。仅 /admin/* 用；数据面/健康不带。 */
function adminAuthHeaders(s: Settings): Record<string, string> {
  return s.adminToken ? { authorization: `Bearer ${s.adminToken}` } : {};
}

/** 留存**内容读取**（检索 / 回放 / 读单条）复用 admin GET 管道：平台凭证走 break-glass 令牌
 * （ADR 0014 D-PRIV），租户 Owner 可用自己的管理凭证直读本组织；有 break-glass 令牌时优先使用它。
 * 静态令牌已废弃。为空且无 admin token → 不带 bearer → 后端按未授权 401（或未配 token → 403）。 */
function asContentRead(s: Settings): Settings {
  return { ...s, adminToken: s.contentReadToken || s.adminToken };
}

export async function discoverProvider(
  s: Settings,
  req: AddProviderRequest,
  signal?: AbortSignal,
): Promise<AddProviderResponse> {
  const resp = await fetch(joinUrl(s.baseUrl, "/admin/providers"), {
    method: "POST",
    headers: { "content-type": "application/json", ...adminAuthHeaders(s) },
    body: JSON.stringify(req),
    signal,
  });
  const body = await readJson(resp);
  if (!resp.ok) {
    throw new Error(errorMessage(body, `发现请求失败：HTTP ${resp.status}`));
  }
  return body as AddProviderResponse;
}

/** `GET /admin/genmedia/status`：genmedia（图/视频/音频生成）接入现状只读内省（ReadCatalog 档）。 */
export async function getGenMediaStatus(
  s: Settings,
  signal?: AbortSignal,
): Promise<GenMediaStatusResponse> {
  return adminGetJson<GenMediaStatusResponse>(
    s,
    "/admin/genmedia/status",
    "生成模型接入状态",
    signal,
  );
}

/** `PUT /admin/genmedia/config`（superadmin）：热改某家 genmedia 平台级上游 key/base_url，无需重启。回最新接入状态。 */
export async function putGenMediaConfig(
  s: Settings,
  req: SetGenMediaConfigRequest,
  signal?: AbortSignal,
): Promise<GenMediaStatusResponse> {
  return adminPutJson<GenMediaStatusResponse>(
    s,
    "/admin/genmedia/config",
    req,
    `热改 ${req.provider} 生成上游配置`,
    signal,
  );
}

/** `POST /admin/providers/apply`：把探测草稿合并进活配置并热重载。
 *  dryRun=true 只回「将变更集」预览，不写盘不重载（带 config_version 基线指纹，同 overlay PUT 姿势）；
 *  落地回带 expectedVersion 乐观并发——期间活配置被他人改 → 409 请重新预览，锁定「审的就是落的」。
 *  后端兜底：别名冲突 409、草稿非法 400、重载失败回滚 502（错误文案直接透出给用户）。 */
export async function applyDraft(
  s: Settings,
  fragment: string,
  opts?: { dryRun?: boolean; expectedVersion?: string },
  signal?: AbortSignal,
): Promise<ApplyDraftResponse> {
  return adminPostJson<ApplyDraftResponse>(
    s,
    "/admin/providers/apply",
    {
      fragment,
      ...(opts?.dryRun ? { dry_run: true } : {}),
      ...(opts?.expectedVersion ? { expected_version: opts.expectedVersion } : {}),
    },
    opts?.dryRun ? "预览草稿变更" : "应用草稿",
    signal,
  );
}

/** `DELETE /admin/providers/{alias}`：从活配置移除某模型 + 热重载（排除老旧/不希望被调用的模型）。
 *  后端兜底：别名不存在 404、重载失败回滚 502（错误文案直接透出）。 */
export async function deleteModel(
  s: Settings,
  alias: string,
  signal?: AbortSignal,
): Promise<DeleteModelResponse> {
  const resp = await fetch(joinUrl(s.baseUrl, `/admin/providers/${encodeURIComponent(alias)}`), {
    method: "DELETE",
    headers: { ...adminAuthHeaders(s) },
    signal,
  });
  const body = await readJson(resp);
  if (!resp.ok) {
    throw new Error(errorMessage(body, `删除模型失败：HTTP ${resp.status}`));
  }
  return body as DeleteModelResponse;
}

/** `POST /admin/providers/delete-batch`：批量移除多个模型 + 一次热重载（勾选批量删除）。 */
export async function deleteModelsBatch(
  s: Settings,
  aliases: string[],
  signal?: AbortSignal,
): Promise<DeleteBatchResponse> {
  return adminPostJson<DeleteBatchResponse>(
    s,
    "/admin/providers/delete-batch",
    { aliases },
    "批量删除模型",
    signal,
  );
}

/** `POST /admin/providers/remove-provider`：从所有引用它的模型移除某 provider + 热重载。
 *  某模型移除后无 provider 可路由则整模型一并删；provider 未被引用 → 后端 404。 */
export async function removeProvider(
  s: Settings,
  provider: string,
  alias?: string,
  signal?: AbortSignal,
): Promise<RemoveProviderResponse> {
  return adminPostJson<RemoveProviderResponse>(
    s,
    "/admin/providers/remove-provider",
    // 带 alias = 只从这一个模型的链上摘掉（连带删它的 provider 子表）;不带 = 从所有引用它的模型移除。
    alias ? { provider, alias } : { provider },
    "移除供应商",
    signal,
  );
}

/** `PUT /admin/providers/{alias}/routing`：重排某模型 provider failover 顺序 + 热重载。
 *  `routing` 须为该模型当前 routing 链的排列（仅排序，不增删 provider；后端 400 拒非排列）。 */
export async function setRouting(
  s: Settings,
  alias: string,
  routing: string[],
  signal?: AbortSignal,
): Promise<SetRoutingResponse> {
  const resp = await fetch(
    joinUrl(s.baseUrl, `/admin/providers/${encodeURIComponent(alias)}/routing`),
    {
      method: "PUT",
      headers: { "content-type": "application/json", ...adminAuthHeaders(s) },
      body: JSON.stringify({ routing }),
      signal,
    },
  );
  const body = await readJson(resp);
  if (!resp.ok) {
    // 400 = 非排列；404 = 无此模型；409 = 无 routing 链 / 配置不一致（幽灵 provider）；502 = 重载失败（已回滚）。
    throw new Error(errorMessage(body, `重排 failover 顺序失败：HTTP ${resp.status}`));
  }
  return body as SetRoutingResponse;
}

// ───────────────────────── Claude Desktop 第三方接入 ─────────────────────────

export interface ClaudeDesktop3pMapping {
  alias: string;
  display_name: string;
  target_alias: string;
  context_1m: boolean;
}

export interface ClaudeDesktop3pConfig {
  mappings: ClaudeDesktop3pMapping[];
}

/** `GET /admin/claude-desktop/models`：列 Claude Desktop 3p 模型映射。 */
export async function getClaudeDesktopModels(s: Settings, signal?: AbortSignal): Promise<ClaudeDesktop3pConfig> {
  const resp = await fetch(joinUrl(s.baseUrl, "/admin/claude-desktop/models"), {
    headers: adminAuthHeaders(s),
    signal,
  });
  const body = await readJson(resp);
  if (!resp.ok) throw new Error(errorMessage(body, `获取 Claude Desktop 模型失败：HTTP ${resp.status}`));
  return body as ClaudeDesktop3pConfig;
}

/** `POST /admin/claude-desktop/models`：添加一条 Claude Desktop 3p 映射 + 热重载。 */
export async function addClaudeDesktopModel(
  s: Settings,
  mapping: ClaudeDesktop3pMapping,
  signal?: AbortSignal,
): Promise<ClaudeDesktop3pConfig> {
  const resp = await fetch(joinUrl(s.baseUrl, "/admin/claude-desktop/models"), {
    method: "POST",
    headers: { "content-type": "application/json", ...adminAuthHeaders(s) },
    body: JSON.stringify(mapping),
    signal,
  });
  const body = await readJson(resp);
  if (!resp.ok) throw new Error(errorMessage(body, `添加 Claude Desktop 模型失败：HTTP ${resp.status}`));
  return body as ClaudeDesktop3pConfig;
}

/** `PUT /admin/claude-desktop/models`：批量更新全部 Claude 第三方接入映射（替换式）。 */
export async function updateClaudeDesktopModels(
  s: Settings,
  config: ClaudeDesktop3pConfig,
  signal?: AbortSignal,
): Promise<ClaudeDesktop3pConfig> {
  const resp = await fetch(joinUrl(s.baseUrl, "/admin/claude-desktop/models"), {
    method: "PUT",
    headers: { "content-type": "application/json", ...adminAuthHeaders(s) },
    body: JSON.stringify(config),
    signal,
  });
  const body = await readJson(resp);
  if (!resp.ok) throw new Error(errorMessage(body, `更新 Claude 模型配置失败：HTTP ${resp.status}`));
  return body as ClaudeDesktop3pConfig;
}

/** `DELETE /admin/claude-desktop/models/{target_alias}`：删除一条映射 + 热重载。 */
export async function deleteClaudeDesktopModel(
  s: Settings,
  targetAlias: string,
  signal?: AbortSignal,
): Promise<ClaudeDesktop3pConfig> {
  const resp = await fetch(
    joinUrl(s.baseUrl, `/admin/claude-desktop/models/${encodeURIComponent(targetAlias)}`),
    { method: "DELETE", headers: adminAuthHeaders(s), signal },
  );
  const body = await readJson(resp);
  if (!resp.ok) throw new Error(errorMessage(body, `删除 Claude Desktop 模型失败：HTTP ${resp.status}`));
  return body as ClaudeDesktop3pConfig;
}

// ───────────────────────── Codex 全局配置 ─────────────────────────

export interface CodexConfigResponse {
  written: boolean;
  backed_up: boolean;
  preview: string;
  /** fflocore profile（~/.codex/fflocore.config.toml）当前 model，供下拉回填选中。 */
  profile_model?: string;
  /** 桌面启动器脚本路径（~/Desktop/codex-fflocore.command），双击即持久化 vkey 并启动 fflocore profile。 */
  script_path?: string;
}

/** `GET /admin/codex-config`：读取当前 ~/.codex/config.toml + 备份状态。 */
export async function getCodexConfig(s: Settings, signal?: AbortSignal): Promise<CodexConfigResponse> {
  return adminGetJson<CodexConfigResponse>(s, "/admin/codex-config", "读取 Codex 配置", signal);
}

/** `PUT /admin/codex-config`：一键写入 ~/.codex/config.toml（首次自动备份原文件）。 */
export async function putCodexConfig(
  s: Settings,
  model: string,
  apiKey?: string,
  contextWindow?: number,
  signal?: AbortSignal,
): Promise<CodexConfigResponse> {
  const baseUrl = (s.baseUrl || "http://127.0.0.1:9999").replace(/\/$/, "");
  return adminPutJson<CodexConfigResponse>(s, "/admin/codex-config", { model, base_url: baseUrl, api_key: apiKey || undefined, context_window: contextWindow || undefined }, "写入 Codex 配置", signal);
}

/** `PUT /admin/claude-code-config`：一键写入 `~/.claude/settings.json` env 块。 */
export async function putClaudeCodeConfig(
  s: Settings,
  opts: { apiKey?: string; sonnetModel: string; opusModel: string; haikuModel: string; fableModel: string; sonnetName?: string; opusName?: string; haikuName?: string; fableName?: string; maxContextTokens?: number },
  signal?: AbortSignal,
): Promise<{ written: boolean; backed_up: boolean; script_path?: string }> {
  const baseUrl = (s.baseUrl || "http://127.0.0.1:9999").replace(/\/$/, "");
  return adminPutJson(s, "/admin/claude-code-config", {
    base_url: baseUrl,
    api_key: opts.apiKey || undefined,
    sonnet_model: opts.sonnetModel,
    opus_model: opts.opusModel,
    haiku_model: opts.haikuModel,
    fable_model: opts.fableModel,
    sonnet_name: opts.sonnetName,
    opus_name: opts.opusName,
    haiku_name: opts.haikuName,
    fable_name: opts.fableName,
    max_context_tokens: opts.maxContextTokens || undefined,
  }, "写入 Claude Code 配置", signal);
}

// ───────────────────────── 控制面：上游凭证（全局共享，superadmin）─────────────────────────

/** `GET /admin/credentials`：列已配全局凭证 slot 名（**只名不值**）+ 是否可落盘。 */
export async function listCredentials(
  s: Settings,
  signal?: AbortSignal,
): Promise<CredentialsListResponse> {
  return adminGetJson<CredentialsListResponse>(s, "/admin/credentials", "上游凭证列举", signal);
}

/** `PUT /admin/credentials`：设一条全局共享上游凭证（落盘 + 即时生效）。secret 只上送、不回显。 */
export async function setCredential(
  s: Settings,
  slot: string,
  secret: string,
  signal?: AbortSignal,
): Promise<SetCredentialResponse> {
  const resp = await fetch(joinUrl(s.baseUrl, "/admin/credentials"), {
    method: "PUT",
    headers: { "content-type": "application/json", ...adminAuthHeaders(s) },
    body: JSON.stringify({ slot, secret }),
    signal,
  });
  const body = await readJson(resp);
  if (!resp.ok) {
    // 400 = slot 非法；409 = 后端不可落盘(改用 env/Vault)；502 = 落盘失败。
    throw new Error(errorMessage(body, `设置上游凭证失败：HTTP ${resp.status}`));
  }
  return body as SetCredentialResponse;
}

/** `PUT /admin/credentials/rotation`：**全量替换**凭证轮换池（同 provider 多账号负载均衡）。
 *  落盘写 `FFLOCORE_CREDENTIAL_ROTATION_FILE` + 运行时热切，对后续请求即时生效、无需重启。
 *  传 `[]` = 清空所有池（**必须显式传**，字段缺失服务端 422 打回，防手滑静默清空）。
 *  400 = 池非法（成员 <2 / 槽名非法 / 成员引用他池 base）；409 = 网关没配池文件路径（只读 inline env）
 *  或 `expectedVersion` 与服务端现状不符（别人改过，需刷新重编辑）；502 = 读写池文件失败。 */
export async function putCredentialRotation(
  s: Settings,
  pools: RotationPoolView[],
  expectedVersion?: string,
  signal?: AbortSignal,
): Promise<CredentialsListResponse> {
  const resp = await fetch(joinUrl(s.baseUrl, "/admin/credentials/rotation"), {
    method: "PUT",
    headers: { "content-type": "application/json", ...adminAuthHeaders(s) },
    // expected_version = 编辑时看到的那份池集指纹;服务端在配置锁内重算,不符即 409
    // (别人已改过 → 拿陈旧全量表覆盖会静默抹掉对方刚存的池)。
    body: JSON.stringify({ pools, expected_version: expectedVersion }),
    signal,
  });
  const body = await readJson(resp);
  if (!resp.ok) {
    throw new Error(errorMessage(body, `保存轮换池失败：HTTP ${resp.status}`));
  }
  return body as CredentialsListResponse;
}

/** `DELETE /admin/credentials/{slot}`：删一条全局共享凭证（落盘 + 即时生效）。
 *  `cascade=true`：把引用该槽的 provider 从各模型摘掉（无 provider 可路由的模型才整个删），一次热重载；
 *  不带则该槽仍被模型引用时后端 409 `credential_in_use`（`error.details.models` 给出实际引用清单）。
 *  `expectedVersion`：把上一步 409 的 `error.details.reference_version`（引用集定长指纹）原样回带——
 *  服务端在配置锁内重算指纹，与之不符则再 409 要求按新集合重新确认，保证「用户确认过的那批」=
 *  「真正被删的那批」。回带指纹而非整份清单：别名可含逗号/空格，且清单长度无上界（会撑爆请求行）。 */
export async function deleteCredential(
  s: Settings,
  slot: string,
  cascade = false,
  expectedVersion?: string,
  signal?: AbortSignal,
): Promise<DeleteCredentialResponse> {
  const q = new URLSearchParams();
  if (cascade) q.set("cascade", "true");
  if (expectedVersion) q.set("expected_version", expectedVersion);
  const qs = q.toString();
  const path = `/admin/credentials/${encodeURIComponent(slot)}${qs ? `?${qs}` : ""}`;
  const resp = await fetch(joinUrl(s.baseUrl, path), {
    method: "DELETE",
    headers: { ...adminAuthHeaders(s) },
    signal,
  });
  const body = await readJson(resp);
  if (!resp.ok) {
    // 抛 GatewayError 而非裸 Error：保留 status + `error.type` + `error.details`，控制台据
    // 409 `credential_in_use` 走「服务端真值二次确认再级联」流程，而不把它当普通失败。
    const details = errorDetails(body);
    throw new GatewayError(
      resp.status,
      classifyStatus(resp.status).kind,
      errorMessage(body, `删除上游凭证失败：HTTP ${resp.status}`),
      undefined,
      errorCode(body),
      detailModels(details),
      detailReferenceVersion(details),
      detailModelsToDelete(details),
    );
  }
  return body as DeleteCredentialResponse;
}

// ───────────────────────── 控制面：per-org BYOK 上游凭证（Operate + PlatformOnly）─────────────────────────

/** `GET /admin/tenants/{org}/credentials`：列某 org 专属上游凭证 slot 名（**只名不值**）+ 是否可落盘。
 *  与全局 `/admin/credentials` 对偶——per-org 覆盖层（org 自备 key 盖过平台共享 key）。 */
export async function listOrgProviderCredentials(
  s: Settings,
  org: string,
  signal?: AbortSignal,
): Promise<CredentialsListResponse> {
  return adminGetJson<CredentialsListResponse>(
    s,
    `/admin/tenants/${encodeURIComponent(org)}/credentials`,
    `${org} 专属凭证列举`,
    signal,
  );
}

/** `PUT /admin/tenants/{org}/credentials`：设一条 org 专属上游凭证（落盘 + 即时生效）。secret 只上送、不回显。 */
export async function setOrgProviderCredential(
  s: Settings,
  org: string,
  slot: string,
  secret: string,
  signal?: AbortSignal,
): Promise<SetCredentialResponse> {
  return adminPutJson<SetCredentialResponse>(
    s,
    `/admin/tenants/${encodeURIComponent(org)}/credentials`,
    { slot, secret },
    `设置 ${org} 专属凭证`,
    signal,
  );
}

/** `DELETE /admin/tenants/{org}/credentials/{slot}`：删 org 专属凭证（落盘 + 即时生效）。
 *  删后该 org 回落平台共享 key（或强制 BYOK 下 403），不断 key。 */
export async function deleteOrgProviderCredential(
  s: Settings,
  org: string,
  slot: string,
  signal?: AbortSignal,
): Promise<DeleteCredentialResponse> {
  return adminDeleteJson<DeleteCredentialResponse>(
    s,
    `/admin/tenants/${encodeURIComponent(org)}/credentials/${encodeURIComponent(slot)}`,
    `删除 ${org} 专属凭证`,
    signal,
  );
}

// ───────────────────────── 控制面：热重载 ─────────────────────────

export async function reloadKernel(s: Settings, signal?: AbortSignal): Promise<ReloadResponse> {
  const resp = await fetch(joinUrl(s.baseUrl, "/admin/reload"), {
    method: "POST",
    headers: adminAuthHeaders(s),
    signal,
  });
  const body = await readJson(resp);
  if (!resp.ok) {
    // 409 = 未配置 FFLOCORE_TZ_CONFIG；502 = 重建失败（旧内核仍服务）。
    throw new Error(errorMessage(body, `热重载失败：HTTP ${resp.status}`));
  }
  return body as ReloadResponse;
}

// ───────────────────────── 控制面：审计检索（auditor 只读）─────────────────────────

/** `GET /admin/audit/{org}?actor=&action=&target=&limit=`：检索某租户 append-only 审计日志。
 *  经 admin bearer 门（≥auditor）+ 行级隔离;未配审计存储 → 409（无数据,非读失败）。 */
export async function listAudit(
  s: Settings,
  org: string,
  filters: AuditFilters = {},
  signal?: AbortSignal,
): Promise<AuditListResponse> {
  const qs = new URLSearchParams();
  if (filters.actor) qs.set("actor", filters.actor);
  if (filters.action) qs.set("action", filters.action);
  if (filters.target) qs.set("target", filters.target);
  if (filters.limit != null) qs.set("limit", String(filters.limit));
  const query = qs.toString();
  const path = `/admin/audit/${encodeURIComponent(org)}${query ? `?${query}` : ""}`;
  const resp = await fetch(joinUrl(s.baseUrl, path), {
    method: "GET",
    headers: adminAuthHeaders(s),
    signal,
  });
  const body = await readJson(resp);
  if (!resp.ok) {
    // 401/403 = admin 门未过;409 = 网关未配审计存储（无 DATABASE_URL / 租户库）。
    throw new Error(errorMessage(body, `审计检索失败：HTTP ${resp.status}`));
  }
  return body as AuditListResponse;
}

// ───────────────────────── 控制面：用量 / 明细 / 成本（auditor 只读）─────────────────────────

/** 把 UsageFilters 写入 query 串（任一维省略 = 不过滤;空串视作省略）。 */
function appendUsageFilters(qs: URLSearchParams, f: UsageFilters): void {
  if (f.since) qs.set("since", f.since);
  if (f.until) qs.set("until", f.until);
  if (f.model) qs.set("model", f.model);
  if (f.provider) qs.set("provider", f.provider);
  if (f.project) qs.set("project", f.project);
  if (f.vkey) qs.set("vkey", f.vkey);
}

/** 控制面只读 GET：拼 admin bearer 头 + 解析错误信封（401/403 门未过、409 未配库、400 坏参、502 检索失败）。 */
async function adminGetJson<T>(
  s: Settings,
  path: string,
  what: string,
  signal?: AbortSignal,
): Promise<T> {
  const resp = await fetch(joinUrl(s.baseUrl, path), {
    method: "GET",
    headers: adminAuthHeaders(s),
    signal,
  });
  const body = await readJson(resp);
  if (!resp.ok) {
    // GatewayError 而非裸 Error：message 维持原文案（既有调用方只读 message,展示不变），
    // 但携 status 供视图按部署形态分支（如留存 503=未配 CH → 引导卡而非报错红屏）;
    // 携 code（error.type）供同状态码细辨语义（如 B6 导出 403 mining_not_opted_in vs 角色不足）。
    throw new GatewayError(
      resp.status,
      classifyStatus(resp.status).kind,
      errorMessage(body, `${what}失败：HTTP ${resp.status}`),
      undefined,
      errorCode(body),
    );
  }
  return body as T;
}

/** 控制面 admin 写 POST：JSON body + bearer 头 + 解析错误信封（400 校验 / 409 冲突 / 502 库错）。 */
async function adminPostJson<T>(
  s: Settings,
  path: string,
  payload: unknown,
  what: string,
  signal?: AbortSignal,
): Promise<T> {
  const resp = await fetch(joinUrl(s.baseUrl, path), {
    method: "POST",
    headers: { "content-type": "application/json", ...adminAuthHeaders(s) },
    body: JSON.stringify(payload),
    signal,
  });
  const body = await readJson(resp);
  if (!resp.ok) {
    throw new Error(errorMessage(body, `${what}失败：HTTP ${resp.status}`));
  }
  return body as T;
}

async function adminPutJson<T>(
  s: Settings,
  path: string,
  payload: unknown,
  what: string,
  signal?: AbortSignal,
): Promise<T> {
  const resp = await fetch(joinUrl(s.baseUrl, path), {
    method: "PUT",
    headers: { "content-type": "application/json", ...adminAuthHeaders(s) },
    body: JSON.stringify(payload),
    signal,
  });
  const body = await readJson(resp);
  if (!resp.ok) {
    throw new Error(errorMessage(body, `${what}失败：HTTP ${resp.status}`));
  }
  return body as T;
}

/** 控制面 admin 删 DELETE：bearer 头 + 解析错误信封（无 body；404 无此对象 / 409 拒删 / 502 库错）。 */
async function adminDeleteJson<T>(
  s: Settings,
  path: string,
  what: string,
  signal?: AbortSignal,
): Promise<T> {
  const resp = await fetch(joinUrl(s.baseUrl, path), {
    method: "DELETE",
    headers: adminAuthHeaders(s),
    signal,
  });
  const body = await readJson(resp);
  if (!resp.ok) {
    throw new Error(errorMessage(body, `${what}失败：HTTP ${resp.status}`));
  }
  return body as T;
}

/** `GET /admin/usage/{org}`：用量 KPI（按币种成本）+ 时序。`bucket` = hour|day（默认 day）。 */
export async function getUsage(
  s: Settings,
  org: string,
  filters: UsageFilters = {},
  bucket: "hour" | "day" = "day",
  signal?: AbortSignal,
): Promise<UsageResponse> {
  const qs = new URLSearchParams();
  appendUsageFilters(qs, filters);
  qs.set("bucket", bucket);
  const path = `/admin/usage/${encodeURIComponent(org)}?${qs.toString()}`;
  return adminGetJson<UsageResponse>(s, path, "用量概览检索", signal);
}

/** `GET /admin/logs/{org}`：调用明细（倒序;每行全字段 = 单次 raw 下钻）。`limit` 默认 100、夹 [1,1000]。 */
export async function getLogs(
  s: Settings,
  org: string,
  filters: UsageFilters = {},
  limit = 100,
  signal?: AbortSignal,
): Promise<LogsResponse> {
  const qs = new URLSearchParams();
  appendUsageFilters(qs, filters);
  qs.set("limit", String(limit));
  const path = `/admin/logs/${encodeURIComponent(org)}?${qs.toString()}`;
  return adminGetJson<LogsResponse>(s, path, "用量明细检索", signal);
}

/** `GET /admin/cost/{org}?by=`：按维度 × 币种成本归因。`by` ∈ app|team|vkey|model|provider（默认 model）。 */
export async function getCost(
  s: Settings,
  org: string,
  by: CostDimension = "model",
  filters: UsageFilters = {},
  signal?: AbortSignal,
): Promise<CostResponse> {
  const qs = new URLSearchParams();
  appendUsageFilters(qs, filters);
  qs.set("by", by);
  const path = `/admin/cost/${encodeURIComponent(org)}?${qs.toString()}`;
  return adminGetJson<CostResponse>(s, path, "成本归因检索", signal);
}

// ───────────────────────── 控制面：组织树（P3,operator 只读）─────────────────────────

/** `GET /admin/tenants/{org}`：读某租户组织树(Org→Team→Project→VirtualKey,无 key_hash)。
 *  经 admin bearer 门(≥operator)+ org 行级隔离;未配租户库 → 409。 */
export async function getTenantTree(
  s: Settings,
  org: string,
  signal?: AbortSignal,
): Promise<TenantTreeResponse> {
  const path = `/admin/tenants/${encodeURIComponent(org)}`;
  return adminGetJson<TenantTreeResponse>(s, path, "组织树检索", signal);
}

/** `GET /admin/budgets/{org}`：读某租户四层预算 + 窗口内实算已用。operator 只读 + org 隔离。 */
export async function getBudgets(
  s: Settings,
  org: string,
  signal?: AbortSignal,
): Promise<BudgetsResponse> {
  const path = `/admin/budgets/${encodeURIComponent(org)}`;
  return adminGetJson<BudgetsResponse>(s, path, "预算检索", signal);
}

/** `GET /admin/ratelimits/{org}`：读某租户各 vkey 已配限流规则(RPM/TPM)+ 限流子系统状态。
 *  operator 只读 + org 隔离;纯内存内省(不触 Redis),仅已配规则、无实时滑窗用量。 */
export async function getRateLimits(
  s: Settings,
  org: string,
  signal?: AbortSignal,
): Promise<RateLimitsResponse> {
  const path = `/admin/ratelimits/${encodeURIComponent(org)}`;
  return adminGetJson<RateLimitsResponse>(s, path, "限流规则检索", signal);
}

/** `PUT /admin/ratelimits/{org}`(阶段二,operator + org 隔离)：热改某 vkey 的 RPM/TPM 限额(replace 语义——
 *  rpm/tpm 皆 null 即移除该 vkey 限额、回落不限),落盘 FFLOCORE_RATE_LIMITS + 原子热换,无需重启。
 *  404=vkey 不属本 org / 409=限流子系统未启用或未配可写文件 / 400=vkey 空。返刷新后的规则集。 */
export async function setRateLimit(
  s: Settings,
  org: string,
  req: SetRateLimitRequest,
  signal?: AbortSignal,
): Promise<RateLimitsResponse> {
  const path = `/admin/ratelimits/${encodeURIComponent(org)}`;
  return adminPutJson<RateLimitsResponse>(s, path, req, "限流规则热改", signal);
}

/** `POST /admin/tenants`：建租户根(operator+)。返回已建 org。 */
export async function createOrg(
  s: Settings,
  id: string,
  name: string,
  signal?: AbortSignal,
): Promise<TenantOrgInfo> {
  return adminPostJson<TenantOrgInfo>(s, "/admin/tenants", { id, name }, "建组织", signal);
}

/** `POST /admin/tenants/{org}/teams`：在某租户下建部门(operator+)。 */
export async function createTeam(
  s: Settings,
  org: string,
  id: string,
  name: string,
  signal?: AbortSignal,
): Promise<TeamInfo> {
  const path = `/admin/tenants/${encodeURIComponent(org)}/teams`;
  return adminPostJson<TeamInfo>(s, path, { id, name }, "建部门", signal);
}

/** `POST /admin/tenants/{org}/teams/{team}/projects`：在某部门下建项目(operator+)。 */
export async function createProject(
  s: Settings,
  org: string,
  team: string,
  id: string,
  name: string,
  signal?: AbortSignal,
): Promise<ProjectInfo> {
  const path = `/admin/tenants/${encodeURIComponent(org)}/teams/${encodeURIComponent(team)}/projects`;
  return adminPostJson<ProjectInfo>(s, path, { id, name }, "建项目", signal);
}

/** `PUT /admin/tenants/{org}`：改租户显示名(operator+;name 可改,id/slug 不可改)。404 = org 不存在。 */
export async function renameOrg(
  s: Settings,
  org: string,
  name: string,
  signal?: AbortSignal,
): Promise<TenantOrgInfo> {
  const path = `/admin/tenants/${encodeURIComponent(org)}`;
  return adminPutJson<TenantOrgInfo>(s, path, { name }, "改组织名", signal);
}

/** `DELETE /admin/tenants/{org}`(superadmin,**不可逆**)：删整组织——PG 级联清子层级与治理行 +
 *  (默认)清留存内容 + 配置文件 per-org 行 + 缓存失效。`confirm` 须与 org 一致(422)；有启用 vkey 默认
 *  拒删须 `force`(409)；保留 id default/__global__ 拒删(400)。返回级联删除摘要。见 docs/org-deletion-prd.md。
 *  `dryRun: true` = 只读预览(#343 dry-run 线)：算级联影响面与将拦截落地的 `blockers`,不删任何数据；
 *  预览豁免 `confirm`(正是给输入 confirm 前的人看的),此时 `confirm` 可传空串。 */
export async function deleteOrg(
  s: Settings,
  org: string,
  opts: { confirm: string; purgeContent: boolean; force: boolean; dryRun?: boolean },
  signal?: AbortSignal,
): Promise<DeleteOrgResponse> {
  const qs = new URLSearchParams();
  qs.set("confirm", opts.confirm);
  qs.set("purge_content", String(opts.purgeContent));
  if (opts.force) qs.set("force", "true");
  if (opts.dryRun) qs.set("dry_run", "true");
  const path = `/admin/tenants/${encodeURIComponent(org)}?${qs.toString()}`;
  return adminDeleteJson<DeleteOrgResponse>(
    s,
    path,
    opts.dryRun ? "预览删除组织" : "删除组织",
    signal,
  );
}

/** `PUT /admin/tenants/{org}/teams/{team}`：改部门显示名(operator+)。404 = 不存在或不属于该租户。 */
export async function renameTeam(
  s: Settings,
  org: string,
  team: string,
  name: string,
  signal?: AbortSignal,
): Promise<RenamedInfo> {
  const path = `/admin/tenants/${encodeURIComponent(org)}/teams/${encodeURIComponent(team)}`;
  return adminPutJson<RenamedInfo>(s, path, { name }, "改部门名", signal);
}

/** `PUT /admin/tenants/{org}/projects/{project}`：改项目显示名(operator+;路径扁平同 vkey 路由)。 */
export async function renameProject(
  s: Settings,
  org: string,
  project: string,
  name: string,
  signal?: AbortSignal,
): Promise<RenamedInfo> {
  const path = `/admin/tenants/${encodeURIComponent(org)}/projects/${encodeURIComponent(project)}`;
  return adminPutJson<RenamedInfo>(s, path, { name }, "改项目名", signal);
}

/** `POST /admin/tenants/{org}/budgets`：幂等设置/更新一条分层预算(operator+)。 */
export async function setBudget(
  s: Settings,
  org: string,
  payload: SetBudgetPayload,
  signal?: AbortSignal,
): Promise<SetBudgetResponse> {
  const path = `/admin/tenants/${encodeURIComponent(org)}/budgets`;
  return adminPostJson<SetBudgetResponse>(s, path, payload, "设置预算", signal);
}

/** `DELETE /admin/tenants/{org}/budgets/{id}`：删除一条分层预算(operator+)。`id` = getBudgets 返回的 budget id。 */
export async function deleteBudget(
  s: Settings,
  org: string,
  id: string,
  signal?: AbortSignal,
): Promise<DeleteBudgetResponse> {
  const path = `/admin/tenants/${encodeURIComponent(org)}/budgets/${encodeURIComponent(id)}`;
  return adminDeleteJson<DeleteBudgetResponse>(s, path, "删除预算", signal);
}

/** `POST /admin/tenants/{org}/vkeys`：签发密钥(operator+)。**secret 明文只回一次**。 */
export async function createVkey(
  s: Settings,
  org: string,
  payload: { team_id: string; project_id: string; allowed_models: string[]; label?: string },
  signal?: AbortSignal,
): Promise<IssuedVkeyResponse> {
  const path = `/admin/tenants/${encodeURIComponent(org)}/vkeys`;
  return adminPostJson<IssuedVkeyResponse>(s, path, payload, "签发密钥", signal);
}

/** `POST /admin/tenants/{org}/vkeys/{vkey}/{disable|enable}`：停用/启用密钥(operator+)。 */
export async function setVkeyDisabled(
  s: Settings,
  org: string,
  vkey: string,
  disabled: boolean,
  signal?: AbortSignal,
): Promise<VkeyStateResponse> {
  const action = disabled ? "disable" : "enable";
  const path = `/admin/tenants/${encodeURIComponent(org)}/vkeys/${encodeURIComponent(vkey)}/${action}`;
  return adminPostJson<VkeyStateResponse>(
    s,
    path,
    {},
    disabled ? "停用密钥" : "启用密钥",
    signal,
  );
}

/** `PUT /admin/tenants/{org}/vkeys/{vkey}`：更新密钥的部门/项目/白名单/名称(operator+)。
 *  改不了 key 本身（明文不变;轮换走停用+重签）。返治理元数据,**不含明文/hash**。 */
export async function updateVkey(
  s: Settings,
  org: string,
  vkey: string,
  payload: { team_id: string; project_id: string; allowed_models: string[]; label?: string },
  signal?: AbortSignal,
): Promise<UpdatedVkeyResponse> {
  const path = `/admin/tenants/${encodeURIComponent(org)}/vkeys/${encodeURIComponent(vkey)}`;
  return adminPutJson<UpdatedVkeyResponse>(s, path, payload, "更新密钥", signal);
}

// ─────────────── 企业 P1（plan W4/W5，契约 D3/D5）：join code + 组织策略档案 ───────────────

/** `POST /admin/tenants/{org}/join-codes`：签发一次性席位接入码(operator+)。
 *  **code 明文只回一次**（`jc_`+64hex，服务端仅存 hash）。`expires_in` 为整数秒 ∈ [3600, 7776000]。 */
export async function createJoinCode(
  s: Settings,
  org: string,
  payload: {
    team_id: string;
    project_id: string;
    allowed_models: string[];
    label?: string;
    expires_in: number;
  },
  signal?: AbortSignal,
): Promise<IssuedJoinCodeResponse> {
  const path = `/admin/tenants/${encodeURIComponent(org)}/join-codes`;
  return adminPostJson<IssuedJoinCodeResponse>(s, path, payload, "签发接入码", signal);
}

/** `GET /admin/tenants/{org}/join-codes`：接入码元数据列表（状态 + used_by_vkey_id；**无明文/hash**）。 */
export async function listJoinCodes(
  s: Settings,
  org: string,
  signal?: AbortSignal,
): Promise<JoinCodeView[]> {
  const path = `/admin/tenants/${encodeURIComponent(org)}/join-codes`;
  return adminGetJson<JoinCodeView[]>(s, path, "接入码列表检索", signal);
}

/** `DELETE /admin/tenants/{org}/join-codes/{id}`：吊销接入码（已吊销/不存在/他租户 → 404）。
 *  ⚠️ 吊销**不停用**已兑换出的席位 Key——丢响应恢复须先停用 used_by_vkey_id 指向的席位（契约 D4）。 */
export async function revokeJoinCode(
  s: Settings,
  org: string,
  id: string,
  signal?: AbortSignal,
): Promise<JoinCodeRevokeResponse> {
  const path = `/admin/tenants/${encodeURIComponent(org)}/join-codes/${encodeURIComponent(id)}`;
  return adminDeleteJson<JoinCodeRevokeResponse>(s, path, "吊销接入码", signal);
}

/** `GET /admin/tenants/{org}/profile`：组织策略档案（无自定义行 → 逻辑默认 revision=1，
 *  正文 `{"schemaVersion":1}`——**可读 ≠ 治理已生效**，契约 D5）。 */
export async function getOrgProfile(
  s: Settings,
  org: string,
  signal?: AbortSignal,
): Promise<OrgProfileResponse> {
  const path = `/admin/tenants/${encodeURIComponent(org)}/profile`;
  return adminGetJson<OrgProfileResponse>(s, path, "策略档案读取", signal);
}

/** `PUT /admin/tenants/{org}/profile`：整份校验替换（revision 服务端单调；`expected_revision`
 *  乐观锁，不符 → 409 revision_conflict）。整份替换非补丁：PUT 前必须先 GET。 */
export async function putOrgProfile(
  s: Settings,
  org: string,
  payload: { document: unknown; expected_revision?: number },
  signal?: AbortSignal,
): Promise<OrgProfileResponse> {
  const path = `/admin/tenants/${encodeURIComponent(org)}/profile`;
  return adminPutJson<OrgProfileResponse>(s, path, payload, "保存策略档案", signal);
}

// ───────────────────────── 控制面：模型目录（P2,auditor 只读）─────────────────────────

/** `GET /admin/models`：列网关内置 provider 接入矩阵(≥40 家)+ 能力/刊例价富集。无 DB、纯编译期数据。 */
export async function getModels(s: Settings, signal?: AbortSignal): Promise<ModelsResponse> {
  return adminGetJson<ModelsResponse>(s, "/admin/models", "模型目录检索", signal);
}

/** `GET /admin/live-models`：列活配置(FFLOCORE_TZ_CONFIG)实际声明的可路由模型集。无 DB、parse 配置文件。 */
export async function getLiveModels(s: Settings, signal?: AbortSignal): Promise<LiveModelsResponse> {
  return adminGetJson<LiveModelsResponse>(s, "/admin/live-models", "已接入模型检索", signal);
}

/** `POST /admin/model-library/capability-scan`：扫可用模型缺窗口/缺价。缺窗口查 OpenRouter 在线目录给建议
 *  并拼成 overlay 片段（自动可填）；缺价仅列待办（价进计费、人工确认刊例价）。operator+；只读发现（不写盘、
 *  不热换）——应用窗口建议/补价仍走 overlay PUT。 */
export async function scanLiveModelCapabilities(
  s: Settings,
  signal?: AbortSignal,
): Promise<CapabilityScanResponse> {
  return adminPostJson<CapabilityScanResponse>(
    s,
    "/admin/model-library/capability-scan",
    {},
    "可用模型能力扫描",
    signal,
  );
}

/** `GET /admin/network/local-ips`：列本机所有非回环网卡的 IPv4（局域网 HTTPS 域名同步用）。operator+，只读。 */
export async function getLocalIps(s: Settings, signal?: AbortSignal): Promise<LocalIpCandidate[]> {
  return adminGetJson<LocalIpCandidate[]>(s, "/admin/network/local-ips", "本机网卡 IP 探测", signal);
}

/** `POST /admin/network/cloudflare-dns-sync`：把选定的本机 IP 写进该域名的 Cloudflare DNS A 记录（DNS-only）。
 *  superadmin——改外部 DNS 是强权，网关需配 FFLOCORE_CLOUDFLARE_API_TOKEN 才能用。 */
export async function syncCloudflareDns(
  s: Settings,
  domain: string,
  ip: string,
  signal?: AbortSignal,
): Promise<CloudflareDnsSyncResponse> {
  return adminPostJson<CloudflareDnsSyncResponse>(
    s,
    "/admin/network/cloudflare-dns-sync",
    { domain, ip },
    "局域网 HTTPS 域名同步",
    signal,
  );
}

/** `GET /admin/model-library/overlay`(operator+ 只读)：导出当前运行期模型库 overlay 原文 + 版本指纹。 */
export async function getModelLibraryOverlay(
  s: Settings,
  signal?: AbortSignal,
): Promise<OverlayExportResponse> {
  return adminGetJson<OverlayExportResponse>(
    s,
    "/admin/model-library/overlay",
    "导出模型库 overlay",
    signal,
  );
}

/** `PUT /admin/model-library/overlay`(superadmin)：上传替换式 overlay（改价/补价免重建即生效）。
 *  dry_run=true 只回 diff 预览不落盘；expected_version 乐观并发(不符 409)；force 越闸盲写非空 overlay。 */
export async function putModelLibraryOverlay(
  s: Settings,
  req: UploadOverlayRequest,
  signal?: AbortSignal,
): Promise<UploadOverlayResponse> {
  return adminPutJson<UploadOverlayResponse>(
    s,
    "/admin/model-library/overlay",
    req,
    req.dry_run ? "预览 overlay 变更" : "上传模型库 overlay",
    signal,
  );
}

/** `GET /admin/model-library/overlay/history`(operator+ 只读)：列 overlay 历史版本快照(G4 回滚选择用)。 */
export async function getModelLibraryOverlayHistory(
  s: Settings,
  signal?: AbortSignal,
): Promise<OverlayHistoryResponse> {
  return adminGetJson<OverlayHistoryResponse>(
    s,
    "/admin/model-library/overlay/history",
    "读取 overlay 历史",
    signal,
  );
}

/** `POST /admin/model-library/overlay/rollback`(superadmin)：回滚 overlay 到某历史版本(G4)。
 *  dry_run=true 只回 diff 预览不落盘；出参形态复用 UploadOverlayResponse。 */
export async function rollbackModelLibraryOverlay(
  s: Settings,
  req: RollbackOverlayRequest,
  signal?: AbortSignal,
): Promise<UploadOverlayResponse> {
  return adminPostJson<UploadOverlayResponse>(
    s,
    "/admin/model-library/overlay/rollback",
    req,
    req.dry_run ? "预览 overlay 回滚" : "回滚 overlay 版本",
    signal,
  );
}

/** `GET /admin/orgs`：列全部企业租户 id/name(用量页多选组织;auditor 只读)。 */
export async function getOrgs(s: Settings, signal?: AbortSignal): Promise<OrgsResponse> {
  return adminGetJson<OrgsResponse>(s, "/admin/orgs", "组织清单检索", signal);
}

// ───────────────────────── 控制面：身份内省 + 租户管理凭证（RBAC Step 2b）─────────────────────────

/** `GET /admin/me`：内省当前 admin token 的身份（平台/租户、角色、org、能力集）。控制台「租户登录态」据此
 *  自识身份——单 token 输入框 → 调它 → 自动判平台/租户、按真实角色门控、租户锁定到其 org。
 *  401 = token 缺失/无效（或仅持 content-read break-glass token，非角色身份）；旧网关无此端点 → 404。 */
export async function getMe(s: Settings, signal?: AbortSignal): Promise<MeResponse> {
  return adminGetJson<MeResponse>(s, "/admin/me", "身份内省", signal);
}

/** `GET /admin/tenants/{org}/admin-credentials`：列某 org 的全部租户管理凭证（无 hash/明文）。
 *  能力门 = ManageOrgCredentials（平台超管 ⊕ 租户 Owner）;租户 Owner 经 org 谓词只能列本 org（F45）。 */
export async function listAdminCredentials(
  s: Settings,
  org: string,
  signal?: AbortSignal,
): Promise<AdminCredentialView[]> {
  const path = `/admin/tenants/${encodeURIComponent(org)}/admin-credentials`;
  return adminGetJson<AdminCredentialView[]>(s, path, "列出组织管理凭证", signal);
}

/** `POST /admin/tenants/{org}/admin-credentials`：为某 org 签发一条管理凭证（**明文只回一次**）。
 *  签发权细分：平台超管可签 auditor/operator/owner;租户 Owner 仅可签**下级**（非 owner）→ 越权 400。 */
export async function createAdminCredential(
  s: Settings,
  org: string,
  role: string,
  label: string,
  signal?: AbortSignal,
): Promise<IssuedAdminCredentialResponse> {
  const path = `/admin/tenants/${encodeURIComponent(org)}/admin-credentials`;
  return adminPostJson<IssuedAdminCredentialResponse>(s, path, { role, label }, "签发组织管理凭证", signal);
}

/** `DELETE /admin/tenants/{org}/admin-credentials/{cred}`：吊销某 org 一条管理凭证（+即时失效缓存）。
 *  租户 Owner 不可吊销 owner 凭证（owner 名额由平台超管掌控）→ 403;凭证不存在 → 404。 */
export async function deleteAdminCredential(
  s: Settings,
  org: string,
  cred: string,
  signal?: AbortSignal,
): Promise<DeletedAdminCredentialResponse> {
  const path = `/admin/tenants/${encodeURIComponent(org)}/admin-credentials/${encodeURIComponent(cred)}`;
  return adminDeleteJson<DeletedAdminCredentialResponse>(s, path, "吊销组织管理凭证", signal);
}

// ───────── 控制面：break-glass 内容读取审批（RBAC Step 2c，ADR 0015 D6，consent flow）─────────
// 平台运营发起请求（PlatformOnly/Operate）→ 该租户 Owner 审批（ApproveBreakGlass=仅 Owner）→ 平台获
// TTL 限时绑该 org 的内容读窗口。列出/吊销 TenantScoped/Operate（平台看自己请求、Owner 看本 org 待审）。

/** `POST /admin/tenants/{org}/break-glass`：平台发起一个 break-glass 内容读取请求（pending，待 Owner 审批）。
 *  route_scope=PlatformOnly（仅平台发起）；能力 Operate。`ttl_seconds` 缺省后端取 3600、夹 [60, 86400]。 */
export async function createBreakGlassRequest(
  s: Settings,
  org: string,
  body: CreateBreakGlassBody,
  signal?: AbortSignal,
): Promise<BreakGlassView> {
  const path = `/admin/tenants/${encodeURIComponent(org)}/break-glass`;
  return adminPostJson<BreakGlassView>(s, path, body, "发起 break-glass 请求", signal);
}

/** `GET /admin/tenants/{org}/break-glass`：列某 org 的 break-glass 请求（最近优先）。
 *  TenantScoped/Operate（Owner 看本 org 待审，平台看自己请求状态）。 */
export async function listBreakGlassRequests(
  s: Settings,
  org: string,
  signal?: AbortSignal,
): Promise<BreakGlassView[]> {
  const path = `/admin/tenants/${encodeURIComponent(org)}/break-glass`;
  return adminGetJson<BreakGlassView[]>(s, path, "列出 break-glass 请求", signal);
}

/** `POST /admin/tenants/{org}/break-glass/{id}/approve`：租户 Owner 同意——开启 TTL 限时窗口。
 *  能力 `ApproveBreakGlass`=仅 Owner（平台含超管够不着，consent 须来自租户）。仅作用于 pending（否则 404）。 */
export async function approveBreakGlassRequest(
  s: Settings,
  org: string,
  id: string,
  signal?: AbortSignal,
): Promise<BreakGlassView> {
  const path = `/admin/tenants/${encodeURIComponent(org)}/break-glass/${encodeURIComponent(id)}/approve`;
  return adminPostJson<BreakGlassView>(s, path, {}, "审批 break-glass 请求", signal);
}

/** `POST /admin/tenants/{org}/break-glass/{id}/deny`：租户 Owner 拒绝一个 pending 请求。能力同审批。 */
export async function denyBreakGlassRequest(
  s: Settings,
  org: string,
  id: string,
  signal?: AbortSignal,
): Promise<BreakGlassView> {
  const path = `/admin/tenants/${encodeURIComponent(org)}/break-glass/${encodeURIComponent(id)}/deny`;
  return adminPostJson<BreakGlassView>(s, path, {}, "拒绝 break-glass 请求", signal);
}

/** `DELETE /admin/tenants/{org}/break-glass/{id}`：提前终止一个 pending/approved 请求（Owner 撤回同意 /
 *  平台撤回请求），窗口立即关闭。TenantScoped/Operate。不存在/已终态 → 404。 */
export async function revokeBreakGlassRequest(
  s: Settings,
  org: string,
  id: string,
  signal?: AbortSignal,
): Promise<DeletedBreakGlassResponse> {
  const path = `/admin/tenants/${encodeURIComponent(org)}/break-glass/${encodeURIComponent(id)}`;
  return adminDeleteJson<DeletedBreakGlassResponse>(s, path, "吊销 break-glass 请求", signal);
}

// ───────────────────────── 控制面：数据流程 · 内容留存读取（P5.1,auditor 只读）─────────────────────────

/** `GET /admin/retention/{org}`：多维检索留存元数据(org 强制隔离 + keyset 分页;每次检索后端落审计)。
 *  兜底:503 = 网关未配 CH(无留存可检索,后端中文文案直接透出);502 = CH 检索失败。 */
export async function searchRetention(
  s: Settings,
  org: string,
  f: RetentionSearchFilters = {},
  signal?: AbortSignal,
): Promise<RetentionPage> {
  const qs = new URLSearchParams();
  if (f.team_id) qs.set("team_id", f.team_id);
  if (f.project_id) qs.set("project_id", f.project_id);
  if (f.virtual_key_id) qs.set("virtual_key_id", f.virtual_key_id);
  if (f.model) qs.set("model", f.model);
  if (f.provider) qs.set("provider", f.provider);
  if (f.from_ts) qs.set("from_ts", f.from_ts);
  if (f.to_ts) qs.set("to_ts", f.to_ts);
  if (f.limit != null) qs.set("limit", String(f.limit));
  // keyset 续传须成对回传(reader 按 (ts,trace_id) 元组比较)。
  if (f.cursor) {
    qs.set("cursor_ts", f.cursor.ts);
    qs.set("cursor_trace_id", f.cursor.trace_id);
  }
  const q = qs.toString();
  const path = `/admin/retention/${encodeURIComponent(org)}${q ? `?${q}` : ""}`;
  // 检索归内容读取(break-glass)：search 会暴露存了哪些语料,Step 1 起挂 ContentRead 而非角色档。
  return adminGetJson<RetentionPage>(asContentRead(s), path, "留存检索", signal);
}

/** `GET /admin/retention/{org}/{trace}/replay`：回放原文(S3 取回 req/resp/thinking + 脱敏横幅)。
 *  最敏感读、后端**每次强制落审计**;metadata 档行三内容字段 null(诚实降级)。404 = trace 不存在。 */
export async function replayRetention(
  s: Settings,
  org: string,
  trace: string,
  signal?: AbortSignal,
): Promise<RetentionReplayBundle> {
  const path = `/admin/retention/${encodeURIComponent(org)}/${encodeURIComponent(trace)}/replay`;
  // 原文回放是最敏感内容读取(break-glass)；走 content-read 令牌,后端每次强制落审计 actor=break-glass。
  return adminGetJson<RetentionReplayBundle>(asContentRead(s), path, "留存回放", signal);
}

/** `GET /admin/retention/{org}/summary`：留存聚合汇总(B3,聚合下推 CH,单页 500 翻页凑不出完整口径)。
 *  totals + 模型/供应商/路由决策三维分布(各 Top 50) + 时序;auditor 档,每次查询后端落审计。
 *  503 = 网关未配 CH(与检索同语义,引导卡而非报错)。 */
export async function getRetentionSummary(
  s: Settings,
  org: string,
  f: RetentionSummaryFilters = {},
  signal?: AbortSignal,
): Promise<RetentionSummary> {
  const qs = new URLSearchParams();
  if (f.team_id) qs.set("team_id", f.team_id);
  if (f.project_id) qs.set("project_id", f.project_id);
  if (f.virtual_key_id) qs.set("virtual_key_id", f.virtual_key_id);
  if (f.model) qs.set("model", f.model);
  if (f.provider) qs.set("provider", f.provider);
  if (f.from_ts) qs.set("from_ts", f.from_ts);
  if (f.to_ts) qs.set("to_ts", f.to_ts);
  if (f.bucket) qs.set("bucket", f.bucket);
  const q = qs.toString();
  const path = `/admin/retention/${encodeURIComponent(org)}/summary${q ? `?${q}` : ""}`;
  return adminGetJson<RetentionSummary>(s, path, "留存汇总", signal);
}

/** `GET /admin/retention/{org}/export`(B6,auditor + org 须 P5 挖掘 opt-in)：批量导出元数据 + provenance
 *  指针式(无内容体,原文仍走逐 trace replay,使「批量拿内容」必留逐条审计痕迹)。机械启发式
 *  `min_output_tokens`/`exclude_finish_reasons` 与 keyset 同层下推。
 *  503 = 未配 CH;403 code=`mining_not_opted_in` = 该 org 未 opt-in(区别于角色不足的 403,见 GatewayError.code)。
 *  每页导出后端落 `retention.export` 审计(target 带 filter 指纹)。 */
export async function exportRetention(
  s: Settings,
  org: string,
  f: RetentionExportFilters = {},
  signal?: AbortSignal,
): Promise<RetentionExportPage> {
  const qs = new URLSearchParams();
  if (f.team_id) qs.set("team_id", f.team_id);
  if (f.project_id) qs.set("project_id", f.project_id);
  if (f.virtual_key_id) qs.set("virtual_key_id", f.virtual_key_id);
  if (f.model) qs.set("model", f.model);
  if (f.provider) qs.set("provider", f.provider);
  if (f.from_ts) qs.set("from_ts", f.from_ts);
  if (f.to_ts) qs.set("to_ts", f.to_ts);
  if (f.limit != null) qs.set("limit", String(f.limit));
  if (f.min_output_tokens != null) qs.set("min_output_tokens", String(f.min_output_tokens));
  if (f.exclude_finish_reasons) qs.set("exclude_finish_reasons", f.exclude_finish_reasons);
  // keyset 续传须成对回传(同 search;后端 ExportSearchParams 取 cursor_ts/cursor_trace_id)。
  if (f.cursor) {
    qs.set("cursor_ts", f.cursor.ts);
    qs.set("cursor_trace_id", f.cursor.trace_id);
  }
  const q = qs.toString();
  const path = `/admin/retention/${encodeURIComponent(org)}/export${q ? `?${q}` : ""}`;
  return adminGetJson<RetentionExportPage>(s, path, "留存导出", signal);
}

/** `GET /admin/retention-config`(B4a)：留存配置只读内省(默认档位 + per-org 覆盖 + 挖掘 opt-in +
 *  guardrail PII 状态)。auditor 档、无 org 参数、不落审计——展示配置意图,与 CH 是否在线无关。 */
export async function getRetentionConfig(
  s: Settings,
  signal?: AbortSignal,
): Promise<RetentionConfig> {
  return adminGetJson<RetentionConfig>(s, "/admin/retention-config", "留存配置", signal);
}

/** `DELETE /admin/retention/{org}`(B5,superadmin)：GDPR 整租户级联删 CH+S3。
 *  `hard=true` 物理擦除(重 IO,专属 300s 超时);否则软删标记。409 = 网关未配 CH(无留存可删)。 */
export async function deleteRetentionTenant(
  s: Settings,
  org: string,
  hard: boolean,
  signal?: AbortSignal,
): Promise<RetentionDeleteResponse> {
  const path = `/admin/retention/${encodeURIComponent(org)}${hard ? "?hard=true" : ""}`;
  return adminDeleteJson<RetentionDeleteResponse>(s, path, "整组织留存删除", signal);
}

/** `DELETE /admin/retention/{org}/{trace}`(B5,superadmin)：GDPR 单 trace 级联删。**恒为软删**
 *  (后端 trace 级不取 hard 参数)。404 = trace 不存在;409 = 网关未配 CH。 */
export async function deleteRetentionTrace(
  s: Settings,
  org: string,
  trace: string,
  signal?: AbortSignal,
): Promise<RetentionDeleteResponse> {
  const path = `/admin/retention/${encodeURIComponent(org)}/${encodeURIComponent(trace)}`;
  return adminDeleteJson<RetentionDeleteResponse>(s, path, "单 trace 留存删除", signal);
}

/** `PUT /admin/retention/{org}/tier`(B4b,operator)：运行时热切某 org 的 per-org 留存档位(off/metadata/full)。
 *  400=非法档位 / 保留值 default(默认档是 env 不可热切) / full 档无 PII guardrail(F11);409=未配
 *  FFLOCORE_RETENTION_TIERS。返刷新后的活配置(`GET /admin/retention-config` 同形)。 */
export async function setRetentionTier(
  s: Settings,
  org: string,
  tier: RetentionTier,
  signal?: AbortSignal,
): Promise<RetentionConfig> {
  const path = `/admin/retention/${encodeURIComponent(org)}/tier`;
  return adminPutJson<RetentionConfig>(s, path, { tier }, "留存档位热切", signal);
}

/** `PUT /admin/retention/{org}/mining-optin`(B4b,superadmin)：运行时热切某 org 的 P5 挖掘导出授权。
 *  409=未配 FFLOCORE_P5_MINING_OPTIN。返刷新后的活配置。 */
export async function setMiningOptIn(
  s: Settings,
  org: string,
  optedIn: boolean,
  signal?: AbortSignal,
): Promise<RetentionConfig> {
  const path = `/admin/retention/${encodeURIComponent(org)}/mining-optin`;
  return adminPutJson<RetentionConfig>(s, path, { opted_in: optedIn }, "挖掘授权热切", signal);
}

// ───────────────────────── 控制面：实时降本路由模式开关（B2/B3,operator）─────────────────────────

/** `GET /admin/routing/{org}`：读某 org（或保留值 `"default"`）实时路由现状（模式 + 策略摘要,无 secrets）。
 *  operator+；未配 `FFLOCORE_ROUTING_POLICIES` → 200 `configured=false`（路由未启用即一种状态,不报错）。 */
export async function getRouting(
  s: Settings,
  org: string,
  signal?: AbortSignal,
): Promise<RoutingStatusResponse> {
  const path = `/admin/routing/${encodeURIComponent(org)}`;
  return adminGetJson<RoutingStatusResponse>(s, path, "路由现状检索", signal);
}

/** `PUT /admin/routing/{org}`：热切某 org（或 `"default"`）实时路由模式（off/shadow/live;免改文件免重启）。
 *  后端改 `FFLOCORE_ROUTING_POLICIES` + 热重建路由 + 失败回滚。兜底（错误文案直接透出）：
 *  409 = 未配路由策略文件（实时路由未启用）；400 = 非法 mode；404 = 该 org 无策略行（开关不创建策略）；
 *  502 = 现有策略解析失败 / 写入失败 / 路由重建失败（已回滚,旧路由仍服务）。 */
export async function setRoutingMode(
  s: Settings,
  org: string,
  mode: RoutingMode,
  signal?: AbortSignal,
): Promise<RoutingStatusResponse> {
  const path = `/admin/routing/${encodeURIComponent(org)}`;
  return adminPutJson<RoutingStatusResponse>(s, path, { mode }, "切换路由模式", signal);
}

/** `POST /admin/routing/{org}`：为该 org（或 default）新建一条路由策略行（初始 mode，缺省 off）。
 *  错误文案直接透出：409 = 未配 FFLOCORE_ROUTING_POLICIES（须运维先设可写文件）/ 该 org 已有策略行；
 *  400 = 非法 mode；502 = 重建失败已回滚。 */
export async function createRoutingPolicy(
  s: Settings,
  org: string,
  mode: RoutingMode = "off",
  signal?: AbortSignal,
): Promise<RoutingStatusResponse> {
  const path = `/admin/routing/${encodeURIComponent(org)}`;
  return adminPostJson<RoutingStatusResponse>(s, path, { mode }, "新建路由策略", signal);
}

/** `PUT /admin/routing/{org}/semantic/threshold`：设某 org 现有语义块余弦阈值（0 < t <= 1）。
 *  错误文案直接透出：409 = 未配 / 该策略行无 [semantic] 块；404 = 无策略行；400 = 阈值越界；502 = 重建失败已回滚。 */
export async function setSemanticThreshold(
  s: Settings,
  org: string,
  scoreThreshold: number,
  signal?: AbortSignal,
): Promise<RoutingStatusResponse> {
  const path = `/admin/routing/${encodeURIComponent(org)}/semantic/threshold`;
  return adminPutJson<RoutingStatusResponse>(
    s,
    path,
    { score_threshold: scoreThreshold },
    "设置语义阈值",
    signal,
  );
}

/** `PUT /admin/routing/{org}/semantic/categories/{name}`：upsert（按 name 原地改/追加）语义类别。
 *  400 = utterances 空 / target_model 空 / tier 非法；409 = 无 [semantic] 块；404 = 无策略行。 */
export async function upsertSemanticCategory(
  s: Settings,
  org: string,
  name: string,
  payload: UpsertCategoryRequest,
  signal?: AbortSignal,
): Promise<RoutingStatusResponse> {
  const path = `/admin/routing/${encodeURIComponent(org)}/semantic/categories/${encodeURIComponent(name)}`;
  return adminPutJson<RoutingStatusResponse>(s, path, payload, "保存语义类别", signal);
}

/** `DELETE /admin/routing/{org}/semantic/categories/{name}`：删语义类别。
 *  409 = 拒删最后一条（空 categories 非法）；404 = 无此类别 / 无策略行。 */
export async function deleteSemanticCategory(
  s: Settings,
  org: string,
  name: string,
  signal?: AbortSignal,
): Promise<RoutingStatusResponse> {
  const path = `/admin/routing/${encodeURIComponent(org)}/semantic/categories/${encodeURIComponent(name)}`;
  return adminDeleteJson<RoutingStatusResponse>(s, path, "删除语义类别", signal);
}

/** `POST /admin/routing/{org}/conditional`：追加一条条件路由规则（`when` 须可编辑形状）。
 *  400 = target_model 空 / when 非可编辑形状 / op·field 非法；404 = 无策略行；502 = 重建失败已回滚。 */
export async function appendConditionalRule(
  s: Settings,
  org: string,
  payload: AppendConditionalRequest,
  signal?: AbortSignal,
): Promise<RoutingStatusResponse> {
  const path = `/admin/routing/${encodeURIComponent(org)}/conditional`;
  return adminPostJson<RoutingStatusResponse>(s, path, payload, "新增条件路由规则", signal);
}

/** `PUT /admin/routing/{org}/conditional/{idx}`：改第 idx 条规则。
 *  `when` 省略 = 仅改 name/target_model（保全复杂树）；含 `when` = 改条件（仅可编辑规则,否则 409）。
 *  409 = 改只读(复杂嵌套)规则的 when；400 = 提交形状非法；404 = 规则不存在；502 = 重建失败已回滚。 */
export async function updateConditionalRule(
  s: Settings,
  org: string,
  idx: number,
  payload: UpdateConditionalRequest,
  signal?: AbortSignal,
): Promise<RoutingStatusResponse> {
  const path = `/admin/routing/${encodeURIComponent(org)}/conditional/${idx}`;
  return adminPutJson<RoutingStatusResponse>(s, path, payload, "保存条件路由规则", signal);
}

/** `DELETE /admin/routing/{org}/conditional/{idx}`：删第 idx 条规则。404 = 规则不存在。 */
export async function deleteConditionalRule(
  s: Settings,
  org: string,
  idx: number,
  signal?: AbortSignal,
): Promise<RoutingStatusResponse> {
  const path = `/admin/routing/${encodeURIComponent(org)}/conditional/${idx}`;
  return adminDeleteJson<RoutingStatusResponse>(s, path, "删除条件路由规则", signal);
}

// ───────────────────────── 概览：/metrics（Prometheus 文本）─────────────────────────

/** 一条 Prometheus 样本：指标名 + label 键值 + 数值。 */
export interface MetricSample {
  name: string;
  labels: Record<string, string>;
  value: number;
}

/** 概览 KPI 摘要：从原始样本聚合出的运营计数（计数器为进程累计值）。 */
export interface GatewayMetrics {
  /** 原始样本（保留备查/扩展）。 */
  samples: MetricSample[];
  /** 四协议入口请求总数（fflocore_requests_total 各 outcome 之和）。 */
  requestsTotal: number;
  /** 成功（outcome=ok）。 */
  requestsOk: number;
  /** 非 ok 的 outcome 之和（错误/限流/预算/鉴权失败等）。 */
  requestsError: number;
  /** 按 outcome 细分:ok / auth_failed / budget_blocked / rate_limited / bad_request / kernel_error / other。 */
  byOutcome: Record<string, number>;
  /** 按 protocol 细分。 */
  byProtocol: Record<string, number>;
  /** 返回 429 的请求数（outcome=rate_limited）。 */
  rateLimited: number;
  /** 鉴权失败请求数（outcome=auth_failed,即 401/403）。 */
  authFailed: number;
  /** 预算硬阈阻断（fflocore_budget_blocks_total）。 */
  budgetBlocks: number;
  /** Guardrail 拦截（fflocore_guardrail_blocks_total,按 reason 之和）。 */
  guardrailBlocks: number;
  /** 计量/留存等 sink 写失败（fflocore_sink_failures_total）。 */
  sinkFailures: number;
  /** 依赖就绪态（fflocore_dependency_up gauge,1=up）:kernel / rate_limiter。 */
  dependencyUp: Record<string, boolean>;
}

/** 极简 Prometheus exposition 解析:逐行取 `name{labels} value`,跳过注释/直方图分桶/空行。 */
export function parsePrometheus(text: string): MetricSample[] {
  const out: MetricSample[] = [];
  for (const rawLine of text.split("\n")) {
    const line = rawLine.trim();
    if (!line || line.startsWith("#")) continue;
    // 拆出可选的 {labels} 段:首个 `{` 到匹配 `}`。
    const braceStart = line.indexOf("{");
    let name: string;
    let labels: Record<string, string> = {};
    let rest: string;
    if (braceStart >= 0) {
      const braceEnd = line.indexOf("}", braceStart);
      if (braceEnd < 0) continue; // 畸形行,跳过
      name = line.slice(0, braceStart).trim();
      labels = parseLabels(line.slice(braceStart + 1, braceEnd));
      rest = line.slice(braceEnd + 1).trim();
    } else {
      const sp = line.indexOf(" ");
      if (sp < 0) continue;
      name = line.slice(0, sp).trim();
      rest = line.slice(sp + 1).trim();
    }
    // value 为该行第一个 token（其后可能跟时间戳,忽略）。
    const valToken = rest.split(/\s+/)[0];
    const value = Number(valToken);
    if (!name || !Number.isFinite(value)) continue;
    out.push({ name, labels, value });
  }
  return out;
}

/** 解析 `k="v",k2="v2"` label 串（值带双引号,含转义 `\"` / `\\`）。 */
function parseLabels(seg: string): Record<string, string> {
  const labels: Record<string, string> = {};
  // 逐对匹配 key="value";value 内允许转义引号。
  const re = /([a-zA-Z_][a-zA-Z0-9_]*)="((?:\\.|[^"\\])*)"/g;
  let m: RegExpExecArray | null;
  while ((m = re.exec(seg)) !== null) {
    labels[m[1]] = m[2].replace(/\\(["\\n])/g, (_s, c) => (c === "n" ? "\n" : c));
  }
  return labels;
}

/** 在样本里按指标名求和（可选 label 过滤）。 */
function sumMetric(
  samples: MetricSample[],
  name: string,
  match?: (labels: Record<string, string>) => boolean,
): number {
  let acc = 0;
  for (const s of samples) {
    if (s.name === name && (!match || match(s.labels))) acc += s.value;
  }
  return acc;
}

/** 把原始样本聚合成概览 KPI 摘要。 */
export function summarizeMetrics(samples: MetricSample[]): GatewayMetrics {
  const byOutcome: Record<string, number> = {};
  const byProtocol: Record<string, number> = {};
  for (const s of samples) {
    if (s.name !== "fflocore_requests_total") continue;
    const oc = s.labels.outcome ?? "other";
    const pr = s.labels.protocol ?? "unknown";
    byOutcome[oc] = (byOutcome[oc] ?? 0) + s.value;
    byProtocol[pr] = (byProtocol[pr] ?? 0) + s.value;
  }
  const requestsTotal = Object.values(byOutcome).reduce((a, b) => a + b, 0);
  const requestsOk = byOutcome.ok ?? 0;

  const dependencyUp: Record<string, boolean> = {};
  for (const s of samples) {
    if (s.name === "fflocore_dependency_up" && s.labels.dependency) {
      dependencyUp[s.labels.dependency] = s.value >= 1;
    }
  }

  return {
    samples,
    requestsTotal,
    requestsOk,
    requestsError: requestsTotal - requestsOk,
    byOutcome,
    byProtocol,
    rateLimited: byOutcome.rate_limited ?? 0,
    authFailed: byOutcome.auth_failed ?? 0,
    budgetBlocks: sumMetric(samples, "fflocore_budget_blocks_total"),
    guardrailBlocks: sumMetric(samples, "fflocore_guardrail_blocks_total"),
    sinkFailures: sumMetric(samples, "fflocore_sink_failures_total"),
    dependencyUp,
  };
}

/** 拉 `/metrics` 文本并聚合;端点未启用（404）→ null（非错误,概览据此提示“未启用”）。 */
export async function getMetrics(
  s: Settings,
  signal?: AbortSignal,
): Promise<GatewayMetrics | null> {
  const resp = await fetch(joinUrl(s.baseUrl, "/metrics"), { signal });
  if (resp.status === 404) return null; // /metrics 子路由未挂载（运维未开 metrics 端口）
  if (!resp.ok) throw new Error(`/metrics HTTP ${resp.status}`);
  const text = await resp.text();
  return summarizeMetrics(parsePrometheus(text));
}

// ───────────────────────── 数据面：四协议推理 ─────────────────────────

export interface InferParams {
  protocol: PlaygroundProtocol;
  model: string;
  system: string;
  userText: string;
  maxTokens: number;
  temperature: number | null;
}

export interface InferUsage {
  inputTokens?: number;
  outputTokens?: number;
  totalTokens?: number;
}

export interface InferResult {
  text: string;
  usage: InferUsage;
  raw: unknown;
}

/** 各协议的 path / 鉴权头 / 请求体构造。 */
function buildRequest(s: Settings, p: InferParams, stream: boolean): {
  path: string;
  headers: Record<string, string>;
  body: unknown;
} {
  const headers: Record<string, string> = { "content-type": "application/json" };
  switch (p.protocol) {
    case "chat": {
      if (s.gatewayKey) headers["authorization"] = `Bearer ${s.gatewayKey}`;
      const messages = [
        ...(p.system ? [{ role: "system", content: p.system }] : []),
        { role: "user", content: p.userText },
      ];
      const body: Record<string, unknown> = { model: p.model, messages, stream };
      if (p.temperature != null) body.temperature = p.temperature;
      if (p.maxTokens > 0) body.max_tokens = p.maxTokens;
      return { path: "/v1/chat/completions", headers, body };
    }
    case "responses": {
      if (s.gatewayKey) headers["authorization"] = `Bearer ${s.gatewayKey}`;
      const body: Record<string, unknown> = { model: p.model, input: p.userText, stream };
      if (p.system) body.instructions = p.system;
      if (p.temperature != null) body.temperature = p.temperature;
      // Responses 线协议用 max_output_tokens（非 Chat 的 max_tokens），见 fflocore-ir openai_responses。
      if (p.maxTokens > 0) body.max_output_tokens = p.maxTokens;
      return { path: "/v1/responses", headers, body };
    }
    case "anthropic": {
      if (s.gatewayKey) headers["x-api-key"] = s.gatewayKey;
      headers["anthropic-version"] = "2023-06-01";
      const body: Record<string, unknown> = {
        model: p.model,
        max_tokens: p.maxTokens > 0 ? p.maxTokens : 1024,
        messages: [{ role: "user", content: p.userText }],
        stream,
      };
      if (p.system) body.system = p.system;
      if (p.temperature != null) body.temperature = p.temperature;
      return { path: "/v1/messages", headers, body };
    }
    case "gemini": {
      if (s.gatewayKey) headers["x-goog-api-key"] = s.gatewayKey;
      const action = stream ? "streamGenerateContent" : "generateContent";
      const body: Record<string, unknown> = {
        contents: [{ role: "user", parts: [{ text: p.userText }] }],
      };
      if (p.system) body.systemInstruction = { parts: [{ text: p.system }] };
      // Gemini 采样参数走 generationConfig（temperature / maxOutputTokens），见 fflocore-ir gemini。
      const generationConfig: Record<string, unknown> = {};
      if (p.temperature != null) generationConfig.temperature = p.temperature;
      if (p.maxTokens > 0) generationConfig.maxOutputTokens = p.maxTokens;
      if (Object.keys(generationConfig).length > 0) body.generationConfig = generationConfig;
      return {
        path: `/v1beta/models/${encodeURIComponent(p.model)}:${action}`,
        headers,
        body,
      };
    }
  }
}

/** 非流式：解析各协议响应为统一 { text, usage }。 */
export async function runInference(
  s: Settings,
  p: InferParams,
  signal?: AbortSignal,
): Promise<InferResult> {
  const { path, headers, body } = buildRequest(s, p, false);
  const resp = await fetch(joinUrl(s.baseUrl, path), {
    method: "POST",
    headers,
    body: JSON.stringify(body),
    signal,
  });
  const raw = await readJson(resp);
  if (!resp.ok) {
    throw gatewayError(resp, raw);
  }
  return { text: extractText(p.protocol, raw), usage: extractUsage(p.protocol, raw), raw };
}

/** 流式：逐 SSE 记录抽取文本增量，回调上屏；返回最终全文。 */
export async function streamInference(
  s: Settings,
  p: InferParams,
  onDelta: (chunk: string) => void,
  signal?: AbortSignal,
): Promise<string> {
  const { path, headers, body } = buildRequest(s, p, true);
  const resp = await fetch(joinUrl(s.baseUrl, path), {
    method: "POST",
    headers,
    body: JSON.stringify(body),
    signal,
  });
  if (!resp.ok || !resp.body) {
    const raw = await readJson(resp);
    throw gatewayError(resp, raw);
  }
  let acc = "";
  for await (const rec of parseSse(resp.body, signal)) {
    if (rec.data === "[DONE]") break;
    // 流中途错误帧（Chat/Gemini：event:error；事件型协议同名）。
    if (rec.event === "error") {
      const obj = tryParse(rec.data);
      throw new Error(errorMessage(obj, "上游流式错误"));
    }
    const piece = extractStreamDelta(p.protocol, rec.event, rec.data);
    if (piece) {
      acc += piece;
      onDelta(piece);
    }
  }
  return acc;
}

// ───────────────────────── genmedia 推理（模型测试：vkey 鉴权直连生成端点）─────────────────────────

/** vkey 鉴权头（数据面：网关 API Key 作 Bearer；与 chat 测试同一把 key）。 */
function vkeyJsonHeaders(s: Settings): Record<string, string> {
  const h: Record<string, string> = { "content-type": "application/json" };
  if (s.gatewayKey) h["authorization"] = `Bearer ${s.gatewayKey}`;
  return h;
}

export interface GenMediaImageParams {
  model: string;
  prompt: string;
  aspect_ratio?: string;
  image_size?: string;
}

/** POST /v1/genmedia/images（同步出图）。 */
export async function genMediaImage(
  s: Settings,
  p: GenMediaImageParams,
  signal?: AbortSignal,
): Promise<GenMediaImageResult> {
  const resp = await fetch(joinUrl(s.baseUrl, "/v1/genmedia/images"), {
    method: "POST",
    headers: vkeyJsonHeaders(s),
    body: JSON.stringify(p),
    signal,
  });
  const raw = await readJson(resp);
  if (!resp.ok) throw gatewayError(resp, raw);
  return raw as GenMediaImageResult;
}

export interface GenMediaAudioParams {
  model: string;
  text: string;
  voice?: string;
  audio_format?: string;
  style?: string;
}

/** POST /v1/genmedia/audio（同步文生音 TTS）。 */
export async function genMediaAudio(
  s: Settings,
  p: GenMediaAudioParams,
  signal?: AbortSignal,
): Promise<GenMediaAudioResult> {
  const resp = await fetch(joinUrl(s.baseUrl, "/v1/genmedia/audio"), {
    method: "POST",
    headers: vkeyJsonHeaders(s),
    body: JSON.stringify(p),
    signal,
  });
  const raw = await readJson(resp);
  if (!resp.ok) throw gatewayError(resp, raw);
  return raw as GenMediaAudioResult;
}

/** POST /v1/genmedia/videos（异步 submit，立即返 job）。 */
export async function genMediaVideoSubmit(
  s: Settings,
  p: { model: string; prompt: string },
  signal?: AbortSignal,
): Promise<GenMediaVideoJob> {
  const resp = await fetch(joinUrl(s.baseUrl, "/v1/genmedia/videos"), {
    method: "POST",
    headers: vkeyJsonHeaders(s),
    body: JSON.stringify(p),
    signal,
  });
  const raw = await readJson(resp);
  if (!resp.ok) throw gatewayError(resp, raw);
  return raw as GenMediaVideoJob;
}

/** GET /v1/generation/jobs/{id}（轮询视频 job 状态）。 */
export async function genMediaVideoPoll(
  s: Settings,
  jobId: string,
  signal?: AbortSignal,
): Promise<GenMediaVideoJob> {
  const headers: Record<string, string> = {};
  if (s.gatewayKey) headers["authorization"] = `Bearer ${s.gatewayKey}`;
  const resp = await fetch(
    joinUrl(s.baseUrl, `/v1/generation/jobs/${encodeURIComponent(jobId)}`),
    { headers, signal },
  );
  const raw = await readJson(resp);
  if (!resp.ok) throw gatewayError(resp, raw);
  return raw as GenMediaVideoJob;
}

/** 取回生成产物（vkey + org 鉴权）→ Blob → object URL（供 <img>/<audio>/<video> 内联或下载）。
 *  调用方负责在不用时 URL.revokeObjectURL 释放。 */
export async function fetchArtifactObjectUrl(
  s: Settings,
  artifactUrl: string,
  signal?: AbortSignal,
): Promise<string> {
  const headers: Record<string, string> = {};
  if (s.gatewayKey) headers["authorization"] = `Bearer ${s.gatewayKey}`;
  const resp = await fetch(joinUrl(s.baseUrl, artifactUrl), { headers, signal });
  if (!resp.ok) {
    const raw = await readJson(resp);
    throw gatewayError(resp, raw);
  }
  const blob = await resp.blob();
  return URL.createObjectURL(blob);
}

// ───────────────────────── 各协议响应/增量提取 ─────────────────────────

function tryParse(s: string): unknown {
  try {
    return JSON.parse(s);
  } catch {
    return null;
  }
}

function asObj(v: unknown): Record<string, unknown> | null {
  return v && typeof v === "object" ? (v as Record<string, unknown>) : null;
}

function extractText(proto: PlaygroundProtocol, raw: unknown): string {
  const o = asObj(raw);
  if (!o) return "";
  switch (proto) {
    case "chat": {
      const choices = o.choices as any[] | undefined;
      return choices?.[0]?.message?.content ?? "";
    }
    case "responses": {
      if (typeof o.output_text === "string") return o.output_text;
      // 兜底：output[].content[].text 拼接。
      const out = o.output as any[] | undefined;
      return (
        out
          ?.flatMap((item) => (item?.content as any[]) ?? [])
          .map((c) => c?.text ?? "")
          .join("") ?? ""
      );
    }
    case "anthropic": {
      const content = o.content as any[] | undefined;
      return content?.map((c) => c?.text ?? "").join("") ?? "";
    }
    case "gemini": {
      const cands = o.candidates as any[] | undefined;
      const parts = cands?.[0]?.content?.parts as any[] | undefined;
      return parts?.map((pt) => pt?.text ?? "").join("") ?? "";
    }
  }
}

function extractUsage(proto: PlaygroundProtocol, raw: unknown): InferUsage {
  const o = asObj(raw);
  if (!o) return {};
  switch (proto) {
    case "chat":
    case "responses": {
      const u = asObj(o.usage);
      if (!u) return {};
      return {
        inputTokens: num(u.prompt_tokens) ?? num(u.input_tokens),
        outputTokens: num(u.completion_tokens) ?? num(u.output_tokens),
        totalTokens: num(u.total_tokens),
      };
    }
    case "anthropic": {
      const u = asObj(o.usage);
      if (!u) return {};
      return { inputTokens: num(u.input_tokens), outputTokens: num(u.output_tokens) };
    }
    case "gemini": {
      const u = asObj(o.usageMetadata);
      if (!u) return {};
      return {
        inputTokens: num(u.promptTokenCount),
        outputTokens: num(u.candidatesTokenCount),
        totalTokens: num(u.totalTokenCount),
      };
    }
  }
}

function extractStreamDelta(
  proto: PlaygroundProtocol,
  event: string | null,
  data: string,
): string {
  const obj = asObj(tryParse(data));
  if (!obj) return "";
  switch (proto) {
    case "chat": {
      const choices = obj.choices as any[] | undefined;
      return choices?.[0]?.delta?.content ?? "";
    }
    case "responses": {
      // 事件型：仅消费 output_text.delta 的增量，避免与 done 全文重复。
      if (event === "response.output_text.delta") {
        return typeof obj.delta === "string" ? obj.delta : "";
      }
      return "";
    }
    case "anthropic": {
      // content_block_delta + text_delta。
      if (event === "content_block_delta") {
        const d = asObj(obj.delta);
        if (d && d.type === "text_delta" && typeof d.text === "string") return d.text;
      }
      return "";
    }
    case "gemini": {
      const cands = obj.candidates as any[] | undefined;
      const parts = cands?.[0]?.content?.parts as any[] | undefined;
      return parts?.map((pt) => pt?.text ?? "").join("") ?? "";
    }
  }
}

function num(v: unknown): number | undefined {
  return typeof v === "number" && Number.isFinite(v) ? v : undefined;
}
