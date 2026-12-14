// 展示用的标签映射与格式化（把后端 snake_case 枚举译成可读中文 + 货币格式）。

import type {
  Confidence,
  Currency,
  Pricing,
  Provenance,
  ReasoningKind,
  TenantTreeResponse,
  WireProtocol,
} from "../api/types";

/** 从一个或多个组织树构建 vkey id → 备注名(label) 映射(空 label 跳过)。
 *  供「限流 / 分层预算 / 成本归因-按密钥 / 审计」等只带 vkey id 的视图把 id 译成可读名;
 *  树缺失/无 label 时返回空 map,调用方回退裸 id。 */
export function buildVkeyLabels(
  trees: Array<TenantTreeResponse | null | undefined>,
): Map<string, string> {
  const m = new Map<string, string>();
  for (const t of trees) {
    for (const k of t?.vkeys ?? []) {
      const label = k.label?.trim();
      if (label) m.set(k.id, label);
    }
  }
  return m;
}

export const PROTOCOL_LABEL: Record<WireProtocol, string> = {
  chat: "Chat",
  responses: "Responses",
  anthropic_messages: "Anthropic",
  gemini: "Gemini",
  embeddings: "Embeddings",
};

export const PROVENANCE_LABEL: Record<Provenance, string> = {
  override: "人工覆盖",
  seed_models_dev: "种子·models.dev",
  seed_lite_llm: "种子·LiteLLM",
  open_router: "OpenRouter",
  name_heuristic: "名字启发式",
  probe: "端点探测",
  default: "默认回退",
};

export const REASONING_LABEL: Record<ReasoningKind, string> = {
  none: "非推理",
  plaintext: "明文思维链",
  encrypted: "加密推理",
  signed: "带签名推理",
};

export const CONFIDENCE_LABEL: Record<Confidence, string> = {
  low: "低",
  medium: "中",
  high: "高",
};

/** 置信度 → 语义色调 token。 */
export function confidenceTone(c: Confidence): "ok" | "warn" | "muted" {
  return c === "high" ? "ok" : c === "medium" ? "warn" : "muted";
}

/** 内核状态文案 → 语义色调（ready=ok / not_loaded=muted / degraded=err）。 */
export function kernelTone(status: string): "ok" | "warn" | "err" | "muted" {
  if (status === "ready") return "ok";
  if (status.startsWith("degraded")) return "err";
  return "muted";
}

/** 上下文窗口 → 人类档位标签。
 *
 *  各厂商官方窗口值本就不统一：十进制派（Claude 200000、GPT-4o 128000、DeepSeek 1000000）与
 *  二进制派（Llama 131072、多数开源 262144、Gemini 1048576）并存。存储层按各家官方精确整数保留，
 *  此处只做**展示就近归一**——把两派都收敛成行业口头说法（128K / 256K / 1M），避免朴素 ÷1000
 *  把原值暴露（1000000→"1000K"、131072→"131K"）。 */
export function fmtCtx(n: number | null | undefined): string {
  if (n == null) return "—";
  if (n < 1000) return String(n);
  if (n >= 1_000_000) {
    const mib = n / 1_048_576; // 2^20 整数倍 → 纯 M（1048576→1M, 2097152→2M）
    if (Number.isInteger(mib)) return `${mib}M`;
    return `${+(n / 1_000_000).toFixed(1)}M`; // 十进制 1M 类（1000000/1047576→1M, 1500000→1.5M）
  }
  // <1M：十进制(128000)与二进制(131072) 两派四舍五入后都落在 8 的倍数档。优先二进制候选
  // 仅当它是 8 的倍数而十进制候选不是（131072→128K, 262144→256K, 204800→200K）；否则用十进制
  // （128000→128K, 200000→200K, 100000→100K）。注意 128000/1024=125 恰为整数，故不能靠整除判别。
  const byDec = Math.round(n / 1000);
  const byBin = Math.round(n / 1024);
  if (byBin % 8 === 0 && byDec % 8 !== 0) return `${byBin}K`;
  return `${byDec}K`;
}

const CURRENCY_SYMBOL: Record<Currency, string> = { usd: "$", cny: "¥" };

/** 价格简表：「输入 / 输出（每百万 token）」。无价返回 null。 */
export function formatPricing(pr: Pricing | null | undefined): string | null {
  if (!pr) return null;
  const sym = CURRENCY_SYMBOL[pr.currency] ?? "";
  const parts: string[] = [];
  if (pr.input != null) parts.push(`入 ${sym}${pr.input}`);
  if (pr.output != null) parts.push(`出 ${sym}${pr.output}`);
  if (parts.length === 0 && pr.tiers && pr.tiers.length > 0) {
    return `${pr.tiers.length} 档分价`;
  }
  if (parts.length === 0) return null;
  // 峰谷时段档：基价之外还有分时倍率，不标出来会让人以为全天一个价。
  const peak = pr.tiers?.find((t) => /^(off)?peak_/.test(t.kind) && t.multiplier != null);
  const suffix = peak ? ` · 分时 ${peak.multiplier}×` : "";
  return parts.join(" · ") + " /1M" + suffix;
}

export const PRICE_PROVENANCE_LABEL: Record<string, string> = {
  native_official: "原生官方价",
  closed_loop_probe: "闭环探测价",
  seed_models_dev: "种子·models.dev",
  seed_lite_llm: "种子·LiteLLM",
  none: "无",
};
