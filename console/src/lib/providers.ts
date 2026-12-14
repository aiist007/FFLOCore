// 供应商快填预设（「添加模型」与「供应商API KEY」共用同一份，保证两处一致、不漂移）。
//
// base_url 仅预填,点「快填」后仍可手改再探测。token-plan / coding-plan 端点取自各厂商官方文档(2026-06 实证)：
//   小米 MiMo Token Plan(新加坡集群,OpenAI 兼容):token-plan-sgp.xiaomimimo.com/v1(另有 -cn / -ams 集群)
//   智谱 GLM Coding Plan(OpenAI 兼容 coding 专属,非通用 paas/v4):api.z.ai/api/coding/paas/v4
//   Kimi Code(OpenAI 兼容,模型名须 kimi-for-coding):api.kimi.com/coding/v1
//   MiniMax Token Plan(国际,OpenAI 兼容;中国集群为 api.minimaxi.com/v1):api.minimax.io/v1
// DeepSeek 走官方;阿里/火山/腾讯/百度走各自官方 OpenAI 兼容端点(非 coding plan)。
//
// 凭证槽名约定 `<providerId>_api_key`（= 添加模型生成配置的 `api_key_location = "dynamic::<slot>"`），
// 故「供应商API KEY」据 [`providerSlot`] 从同一 providerId 派生槽名,与添加模型落的配置天然对齐。

export interface ProviderPreset {
  label: string;
  baseUrl: string;
  providerId: string;
}

export const PROVIDER_PRESETS: ProviderPreset[] = [
  { label: "DeepSeek", baseUrl: "https://api.deepseek.com", providerId: "deepseek" },
  { label: "Mimo (小米)", baseUrl: "https://token-plan-sgp.xiaomimimo.com/v1", providerId: "mimo" },
  { label: "智谱 (z.ai)", baseUrl: "https://api.z.ai/api/coding/paas/v4", providerId: "zhipu" },
  { label: "Kimi (Moonshot)", baseUrl: "https://api.kimi.com/coding/v1", providerId: "moonshot" },
  { label: "MiniMax", baseUrl: "https://api.minimax.io/v1", providerId: "minimax" },
  { label: "阿里 (通义千问)", baseUrl: "https://dashscope.aliyuncs.com/compatible-mode/v1", providerId: "qwen" },
  { label: "火山 (豆包)", baseUrl: "https://ark.cn-beijing.volces.com/api/v3", providerId: "doubao" },
  { label: "腾讯 (混元)", baseUrl: "https://api.hunyuan.cloud.tencent.com/v1", providerId: "hunyuan" },
  { label: "百度 (文心/千帆)", baseUrl: "https://qianfan.baidubce.com/v2", providerId: "ernie" },
];

/** provider 的凭证槽名（与添加模型生成的 `dynamic::<slot>` 一致）。 */
export function providerSlot(providerId: string): string {
  return `${providerId}_api_key`;
}
