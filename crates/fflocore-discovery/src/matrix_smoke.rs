//! `matrix_smoke` —— 拿真 key 对内置矩阵的 OpenAI 兼容 shim 逐家烟测**可达性 / 鉴权 / 模型名**（运营就绪）。
//!
//! **为什么需要**：`fflocore-providers::MATRIX` 加载**不校验** base_url/key 连通性（既有 caveat，仅实际调用命中）。
//! 给 pilot 客户上线前需要一个「拿真 key 烟测每家 shim 端点可达 + 鉴权通 + 声明的 `upstream_model` 真实存在」的工具，
//! 把「声明层」与「实测层」对上（与 A 的金样本校准互补，形成「声明 + 实测」闭环）。
//!
//! **范围纪律**：只测 **shim**（`api_base` 非空 = 自定义端点，可达性风险所在）。原生（`api_base=None`，走 TZ 默认
//! 端点及各厂默认鉴权）不在本工具范围（标 [`SkipReason::Native`]）。**只读 GET `{api_base}models`**（拉模型库，
//! 不计费、不发 chat），复用 [`EndpointProber`](crate::EndpointProber) 的 reqwest 客户端（内建超时、rustls）。
//!
//! **fail-open** 语义对齐 [`prober`](crate::prober)：网络错 / 超时 / 5xx = 不决断（[`SmokeOutcome::Undecided`]），
//! 绝不臆造可达/不可达。**env-gated**：凭证从各 entry 的 `api_key_env` 读，缺则自跳（[`SkipReason::NoKey`]），
//! 仿既有触库 env-gated 范式 —— 故 CI / 无 key 环境下本工具退化为「全跳过」，离线单测仍覆盖纯逻辑 + mock 探测。

use fflocore_providers::ModelEntry;
use reqwest::Client;
use serde::Serialize;

use crate::prober::{parse_model_ids, short_err};

/// 单家 shim 的真探测结论（仅在有 key 且为 shim 时产出）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum SmokeOutcome {
    /// GET `/models` 2xx：端点可达 + 鉴权通过（key 有效）。
    /// `model_listed` = 声明的 `upstream_model` 是否出现在返回模型库里（`false` 为软告警：部分厂不全量列模型）。
    Ok {
        status: u16,
        models_seen: usize,
        model_listed: bool,
    },
    /// 401 / 403：端点可达，但 key 被拒（鉴权失败 / key 无效 / 无权限）。
    AuthFailed { status: u16 },
    /// 404：`/models` 端点不存在（base_url 可能配错，或该家不暴露模型库）——可达性未否决，仅模型库不可用。
    NoModelList { status: u16 },
    /// 其余 4xx（405 / 429 等）：端点路由存在（可达），但未取到模型库。
    Reachable { status: u16 },
    /// 网络错 / 超时 / 5xx 瞬时网关错误：不决断（fail-open，对齐 prober），消费侧不应据此判定不可达。
    Undecided { reason: String },
}

/// 跳过原因（非真探测）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "skip", rename_all = "snake_case")]
pub enum SkipReason {
    /// 海外原生（`api_base=None`，走 TZ 默认端点）——不在本烟测工具范围。
    Native,
    /// 缺凭证 env（未注入 key）——env-gated 自跳；`env` 为应注入的变量名。
    NoKey { env: String },
}

/// 一条 entry 的烟测记录（探到 or 跳过）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SmokeResult {
    Probed(SmokeOutcome),
    Skipped(SkipReason),
}

/// 一家 provider 的结构化烟测记录（可序列化为 JSON 报告）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SmokeRecord {
    pub alias: String,
    pub provider_key: String,
    pub upstream_model: String,
    /// shim 的 `api_base`；原生项为空串（不适用）。
    pub api_base: String,
    pub result: SmokeResult,
}

impl SmokeRecord {
    /// 据 entry + 结果构造记录（保留 alias/provider/model/base 供报告定位）。
    pub fn new(entry: &ModelEntry, result: SmokeResult) -> Self {
        Self {
            alias: entry.alias.to_string(),
            provider_key: entry.provider_key.to_string(),
            upstream_model: entry.upstream_model.to_string(),
            api_base: entry.api_base.unwrap_or("").to_string(),
            result,
        }
    }
}

/// 判定一条 entry 是否应跳过真探测（纯函数，env-gated 逻辑核心）。
///
/// - 原生（`api_base=None`）→ [`SkipReason::Native`]（不在范围）；
/// - shim 但 `key` 缺失 / 全空白 → [`SkipReason::NoKey`]（自跳）；
/// - shim 且 key 非空 → `None`（应进入 [`probe_shim`]）。
pub fn classify_skip(entry: &ModelEntry, key: Option<&str>) -> Option<SkipReason> {
    match entry.api_base {
        None => Some(SkipReason::Native),
        Some(_) => match key {
            Some(k) if !k.trim().is_empty() => None,
            _ => Some(SkipReason::NoKey {
                env: entry.api_key_env.to_string(),
            }),
        },
    }
}

/// 拼模型库 URL：矩阵不变量保证 `api_base` 以 `/` 结尾（TZ openai provider 同款 URL-join 语义），
/// 直接 `{api_base}models`；为稳健起见对缺尾斜杠补一刀。
pub fn models_url(api_base: &str) -> String {
    if api_base.ends_with('/') {
        format!("{api_base}models")
    } else {
        format!("{api_base}/models")
    }
}

/// 声明的 `upstream_model` 是否出现在返回模型 id 列表里（去空白 + 大小写不敏感的精确匹配）。
///
/// 故意用精确匹配求确定性：`false` 不等于「模型不可用」（有的厂 `/models` 不全量列出），仅作软告警提示运维核对模型名。
pub fn model_listed(listed: &[String], upstream: &str) -> bool {
    let want = upstream.trim().to_ascii_lowercase();
    listed.iter().any(|m| m.trim().to_ascii_lowercase() == want)
}

/// 对单个 shim 端点发一次只读探测（GET `{api_base}models`，Bearer 注入 key），按状态码分级出 [`SmokeOutcome`]。
///
/// 复用传入的 reqwest 客户端（内建超时）。不计费、不发 chat。fail-open：网络错 / 5xx → [`SmokeOutcome::Undecided`]。
pub async fn probe_shim(
    client: &Client,
    api_base: &str,
    upstream_model: &str,
    key: &str,
) -> SmokeOutcome {
    let url = models_url(api_base);
    match client.get(&url).bearer_auth(key).send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            if (200..300).contains(&status) {
                let models = match resp.json::<serde_json::Value>().await {
                    Ok(v) => parse_model_ids(&v),
                    Err(_) => Vec::new(),
                };
                SmokeOutcome::Ok {
                    status,
                    models_seen: models.len(),
                    model_listed: model_listed(&models, upstream_model),
                }
            } else if status == 401 || status == 403 {
                SmokeOutcome::AuthFailed { status }
            } else if status == 404 {
                SmokeOutcome::NoModelList { status }
            } else if status >= 500 {
                SmokeOutcome::Undecided {
                    reason: format!("upstream {status}（瞬时网关错误，不决断）"),
                }
            } else {
                SmokeOutcome::Reachable { status }
            }
        }
        Err(e) => SmokeOutcome::Undecided {
            reason: short_err(&e),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fflocore_providers::{MATRIX, ProviderKind};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn shim_entry() -> ModelEntry {
        // 镜像一条典型 shim（带 api_base + key env），用于纯逻辑测试。
        *MATRIX
            .iter()
            .find(|e| e.alias == "qwen-max")
            .expect("MATRIX 应含 qwen-max")
    }

    fn native_entry() -> ModelEntry {
        *MATRIX
            .iter()
            .find(|e| e.alias == "gpt-4o")
            .expect("MATRIX 应含 gpt-4o")
    }

    #[test]
    fn classify_skip_native_shim_and_missing_key() {
        // 原生（api_base=None）→ Native。
        assert_eq!(
            classify_skip(&native_entry(), Some("k")),
            Some(SkipReason::Native)
        );
        // shim 无 key → NoKey（带 env 名）。
        let shim = shim_entry();
        assert_eq!(
            classify_skip(&shim, None),
            Some(SkipReason::NoKey {
                env: shim.api_key_env.to_string()
            })
        );
        // shim 空白 key 也算缺。
        assert_eq!(
            classify_skip(&shim, Some("   ")),
            Some(SkipReason::NoKey {
                env: shim.api_key_env.to_string()
            })
        );
        // shim 有 key → 不跳过（进入真探测）。
        assert_eq!(classify_skip(&shim, Some("sk-real")), None);
    }

    #[test]
    fn models_url_joins_with_and_without_trailing_slash() {
        assert_eq!(models_url("https://x.com/v1/"), "https://x.com/v1/models");
        // 缺尾斜杠也稳健补一刀（矩阵不变量本应带，但防御）。
        assert_eq!(models_url("https://x.com/v1"), "https://x.com/v1/models");
    }

    #[test]
    fn model_listed_exact_case_insensitive() {
        let listed = vec!["Qwen-Max".to_string(), "qwen-plus".to_string()];
        assert!(model_listed(&listed, "qwen-max"));
        assert!(model_listed(&listed, " QWEN-MAX ")); // 去空白 + 大小写不敏感
        assert!(!model_listed(&listed, "qwen-turbo"));
        assert!(!model_listed(&[], "anything"));
    }

    #[test]
    fn matrix_has_shim_targets_and_natives() {
        // sanity：矩阵确实既有 shim（有 api_base）也有原生（无），否则本工具无意义。
        let shims = MATRIX.iter().filter(|e| e.api_base.is_some()).count();
        let natives = MATRIX
            .iter()
            .filter(|e| e.kind == ProviderKind::NativeViaKernel)
            .count();
        assert!(shims > 0, "矩阵应有 shim 目标");
        assert!(natives > 0, "矩阵应有原生项（被 Skipped::Native）");
    }

    /// 2xx + 模型库含声明模型 → Ok{model_listed:true}；含其他模型则 model_listed:false。
    #[tokio::test]
    async fn probe_2xx_reports_model_listed() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": "qwen-max"}, {"id": "qwen-plus"}]
            })))
            .mount(&server)
            .await;
        let client = Client::new();
        let base = format!("{}/v1/", server.uri());

        let hit = probe_shim(&client, &base, "qwen-max", "sk").await;
        assert_eq!(
            hit,
            SmokeOutcome::Ok {
                status: 200,
                models_seen: 2,
                model_listed: true
            }
        );

        let miss = probe_shim(&client, &base, "qwen-turbo", "sk").await;
        assert_eq!(
            miss,
            SmokeOutcome::Ok {
                status: 200,
                models_seen: 2,
                model_listed: false
            }
        );
    }

    /// 401/403 → AuthFailed（端点可达、key 被拒）。
    #[tokio::test]
    async fn probe_401_is_auth_failed() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let client = Client::new();
        let base = format!("{}/v1/", server.uri());
        assert_eq!(
            probe_shim(&client, &base, "m", "bad-key").await,
            SmokeOutcome::AuthFailed { status: 401 }
        );
    }

    /// 404 → NoModelList（端点不暴露模型库 / base 配错）。
    #[tokio::test]
    async fn probe_404_is_no_model_list() {
        let server = MockServer::start().await;
        // 不 mount /v1/models → wiremock 默认 404。
        let client = Client::new();
        let base = format!("{}/v1/", server.uri());
        assert_eq!(
            probe_shim(&client, &base, "m", "sk").await,
            SmokeOutcome::NoModelList { status: 404 }
        );
    }

    /// 405 等其余 4xx → Reachable（路由存在但非模型库）。
    #[tokio::test]
    async fn probe_405_is_reachable() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(405))
            .mount(&server)
            .await;
        let client = Client::new();
        let base = format!("{}/v1/", server.uri());
        assert_eq!(
            probe_shim(&client, &base, "m", "sk").await,
            SmokeOutcome::Reachable { status: 405 }
        );
    }

    /// 5xx → Undecided（fail-open，不判可达/不可达）。
    #[tokio::test]
    async fn probe_5xx_is_undecided() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let client = Client::new();
        let base = format!("{}/v1/", server.uri());
        match probe_shim(&client, &base, "m", "sk").await {
            SmokeOutcome::Undecided { .. } => {}
            other => panic!("5xx 应判 Undecided，实得 {other:?}"),
        }
    }

    /// 连不通 → Undecided（fail-open，对齐 prober）。
    #[tokio::test]
    async fn probe_unreachable_is_undecided() {
        let client = Client::new();
        // 127.0.0.1:1 几乎必然 ECONNREFUSED（即时返回）。
        match probe_shim(&client, "http://127.0.0.1:1/v1/", "m", "sk").await {
            SmokeOutcome::Undecided { .. } => {}
            other => panic!("连不通应判 Undecided，实得 {other:?}"),
        }
    }

    /// 结构化记录可序列化为 JSON 报告（含 tag 字段，便于运维消费）。
    #[test]
    fn record_serializes_to_json() {
        let entry = shim_entry();
        let rec = SmokeRecord::new(
            &entry,
            SmokeResult::Probed(SmokeOutcome::Ok {
                status: 200,
                models_seen: 3,
                model_listed: true,
            }),
        );
        let json = serde_json::to_value(&rec).expect("应可序列化");
        assert_eq!(json["alias"], "qwen-max");
        // SmokeResult 外部 tag + rename_all=snake_case → 变体键小写（probed/skipped）。
        assert_eq!(json["result"]["probed"]["outcome"], "ok");
        assert_eq!(json["result"]["probed"]["model_listed"], true);

        let skipped = SmokeRecord::new(&native_entry(), SmokeResult::Skipped(SkipReason::Native));
        let sjson = serde_json::to_value(&skipped).expect("应可序列化");
        assert_eq!(sjson["result"]["skipped"]["skip"], "native");
    }
}
