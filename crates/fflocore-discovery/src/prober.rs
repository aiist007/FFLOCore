//! `EndpointProber` —— 从单个 base_url 嗅探支持哪些协议端点（D2）。
//!
//! **业界无可 fork 的唯一自建件**（研究结论）：LiteLLM/LobeChat 不嗅探、Higress 是入站路由。
//! 范式照搬 Open WebUI——拉 `/models`（而非计费 chat）、4xx/网络错非致命降级（fail-open）。
//!
//! 流程：归一化 root → **并发**对五类协议后缀做存活探测（GET，`404`=端点缺失、其余=存在）→ 对活端点拉模型库 →
//! 合 [`Resolver`]（种子 + 名字启发式）出「provider 端点 + 逐模型协议/能力」路由表草稿（[`DiscoveryReport`]）。
//!
//! **fail-open 纪律**：探测失败/超时 → `alive=None`（不决断），消费侧回退种子；探测**绝不**当 provider 存活/兼容门禁。
//! **不逐模型计费**：仅端点级存活 + 拉模型库（GET）；无逐模型 chat 探测（研究硬约束，单次 `max_tokens=1` 主动校验留后续）。
//! 用户原例（MiMo）：输入 `https://token-plan-sgp.xiaomimimo.com` → 探出 `/v1`=Chat + `/anthropic`=Anthropic 双活。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use fflocore_types::AuthScheme;
use futures::StreamExt;
use serde::Serialize;

use crate::protocol::{Provenance, WireProtocol};
use crate::resolver::{ResolvedModel, Resolver};

/// 逐模型原生协议主动探测的并发上限（决策③）：有界扇出，不打爆上游 / 不被限流（端点级探测并发
/// 见 [`ENDPOINT_PROBE_CONCURRENCY`]；模型数可达数十，SenseNova 等上游对 8 路突发较敏感）。
const MODEL_PROBE_CONCURRENCY: usize = 3;

/// 逐模型 messages 探测遇到限流/瞬时上游错误时的重试次数上限；4xx 业务拒绝不重试。
const MODEL_PROBE_TRANSIENT_RETRIES: usize = 2;

/// 逐模型 messages 探测的瞬时错误退避时长，与模型库列表探测保持同一秒级窗口。
const MODEL_PROBE_TRANSIENT_BACKOFF: Duration = Duration::from_secs(2);

/// 逐模型 messages 请求的独立总超时。部分上游对最小请求也会在 8 秒边界附近返回成功，
/// 不能沿用端点探活客户端的 8 秒总超时，否则会把慢成功误判为 Undetermined。
const MODEL_PROBE_TIMEOUT: Duration = Duration::from_secs(20);

/// 首轮逐模型探测仍允许有限并发；仅对首轮 `Undetermined` 的模型做恢复探测时降为串行，
/// 避免用恢复流量再次放大上游限流。
const MODEL_PROBE_RECOVERY_CONCURRENCY: usize = 1;

/// 已知 Bearer-only 上游的首轮探测并发上限；SenseNova 对批量 messages 请求更敏感，
/// 降为串行以减少首轮就触发限流的概率，未知上游仍使用通用并发上限。
const MODEL_PROBE_KNOWN_BEARER_CONCURRENCY: usize = 1;

/// 最近一次成功确认的原生模型短期缓存时长。刷新遇到临时 429/超时时保留已确认事实，
/// 但确定性 Unsupported 会立即失效，避免一次抖动把模型从 UI 检测结果中抹掉。
const NATIVE_PROBE_CACHE_TTL: Duration = Duration::from_secs(10 * 60);

static NATIVE_PROBE_CACHE: LazyLock<Mutex<HashMap<u64, (Instant, AuthScheme)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 端点级存活探测的并发上限。原 `join_all` 全发（PROBE_MATRIX ~8 路同时）会触发部分上游的
/// **并发限流**（实测 mimimax.cn：首发 200、其余全 429，连带其后的 `list_models` 也落在 429 窗口
/// 拉空 → 用户看到「无法发现模型」）。有界且**保序**（`buffered` 非 `buffer_unordered`——
/// [`DiscoveryClient::discover`] 按 PROBE_MATRIX 序 zip 解读探测结果）。
const ENDPOINT_PROBE_CONCURRENCY: usize = 3;

/// [`EndpointProber::list_models`] 撞 429（上游限流）时的重试次数上限。重试穷尽仍非 2xx → 空 vec
///（维持 fail-open 纪律：模型库拉取失败绝不阻断发现，仅草稿无模型）。
const LIST_MODELS_429_RETRIES: usize = 2;

/// 每次 429 退避等待时长（限流窗口通常秒级；过长会拖慢 admin 向导的同步响应）。
const LIST_MODELS_429_BACKOFF: Duration = Duration::from_secs(2);

// ───────────────────────── 探测矩阵 ─────────────────────────

/// 一个候选协议端点的探测规格（拼到归一化 root 之后）。
struct ProbeTarget {
    protocol: WireProtocol,
    /// 该协议可用 API base 的后缀（落表用）：如 `/v1`、`/anthropic`、`/v1beta`。
    base_suffix: &'static str,
    /// 存活探测路径（GET）：如 `/v1/models`、`/anthropic/v1/messages`。
    probe_path: &'static str,
    /// 模型库拉取路径；`None` = 该协议不单独拉（复用同 provider 的 OpenAI 兼容 `/v1/models`）。
    list_path: Option<&'static str>,
    auth: AuthScheme,
    /// 探测路径是否为 POST-only 动作端点：GET 404 时补一次空 body POST 复核再定生死。
    /// 部分上游对 POST-only 路径的 GET 直接 404 而非 405（实测商汤 `/v1/messages`）——GET 404 ≠ 路由缺失。
    post_fallback: bool,
}

/// 协议端点探测矩阵（研究范围：文本协议 + 嵌入；不含生图/视频）。
///
/// Anthropic Messages **两种布局都探**：MiMo 同款 `/anthropic` 前缀（用户原例）+ 裸 `/v1/messages`
/// （Anthropic 原生 + 部分国产）——任一存活即判 AnthropicMessages 活（精化-2 补候选）。Responses/Embeddings
/// 是 POST 端点，GET 命中路由返回 4xx（≠404）即判存活。
const PROBE_MATRIX: &[ProbeTarget] = &[
    ProbeTarget {
        protocol: WireProtocol::Chat,
        base_suffix: "/v1",
        probe_path: "/v1/models",
        list_path: Some("/v1/models"),
        auth: AuthScheme::Bearer,
        post_fallback: false,
    },
    // OpenAI 兼容 API **命名空间在前缀下**的布局（DashScope=`/compatible-mode/v1`、Groq=`/openai/v1`）：
    // `normalize_root` 会把这些前缀当后缀剥成 root，故须**显式回拼候选**探测，否则这类厂商一律探不到
    // （裸 `/v1/models` 在其根下是 404；精化-4）。任一存活即判 Chat 活；草稿 `api_base` 由编译器取**实测活端点
    // base**（见 [`crate::compiler::compile_chat_entries`]），自然落在正确前缀上。
    ProbeTarget {
        protocol: WireProtocol::Chat,
        base_suffix: "/compatible-mode/v1",
        probe_path: "/compatible-mode/v1/models",
        list_path: Some("/compatible-mode/v1/models"),
        auth: AuthScheme::Bearer,
        post_fallback: false,
    },
    ProbeTarget {
        protocol: WireProtocol::Chat,
        base_suffix: "/openai/v1",
        probe_path: "/openai/v1/models",
        list_path: Some("/openai/v1/models"),
        auth: AuthScheme::Bearer,
        post_fallback: false,
    },
    ProbeTarget {
        protocol: WireProtocol::Responses,
        base_suffix: "/v1",
        probe_path: "/v1/responses",
        list_path: None,
        auth: AuthScheme::Bearer,
        post_fallback: true,
    },
    ProbeTarget {
        protocol: WireProtocol::Embeddings,
        base_suffix: "/v1",
        probe_path: "/v1/embeddings",
        list_path: None,
        auth: AuthScheme::Bearer,
        post_fallback: true,
    },
    ProbeTarget {
        protocol: WireProtocol::AnthropicMessages,
        base_suffix: "/anthropic",
        probe_path: "/anthropic/v1/messages",
        list_path: Some("/anthropic/v1/models"),
        auth: AuthScheme::ApiKey,
        post_fallback: true,
    },
    // 裸 `/v1/messages` 布局（Anthropic 原生 + 部分国产）：模型库复用 Chat 的 `/v1/models`
    // （Anthropic 原生 `/v1/models` 同形，且若 Chat 端点亦活则其 list 已覆盖），故 list_path=None 避免重复拉取。
    ProbeTarget {
        protocol: WireProtocol::AnthropicMessages,
        base_suffix: "/v1",
        probe_path: "/v1/messages",
        list_path: None,
        auth: AuthScheme::ApiKey,
        post_fallback: true,
    },
    ProbeTarget {
        protocol: WireProtocol::Gemini,
        base_suffix: "/v1beta",
        probe_path: "/v1beta/models",
        list_path: Some("/v1beta/models"),
        auth: AuthScheme::GoogApiKey,
        post_fallback: false,
    },
];

// ───────────────────────── 结果类型 ─────────────────────────

/// 单端点存活探测结论。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EndpointProbe {
    pub protocol: WireProtocol,
    /// 该协议可用 API base（root + 后缀，如 `.../v1`、`.../anthropic`）。
    pub base_url: String,
    /// `Some(true)`=探到存在（非 404）；`Some(false)`=404 缺失；`None`=不确定（网络错/超时，fail-open 回退种子）。
    pub alive: Option<bool>,
    pub status: Option<u16>,
    pub evidence: String,
}

/// 单模型原生协议主动探测判定（决策③）。
///
/// **假阳性危险**（会让该协议调用路由到不存在的死变体），**假阴性安全**（回落 chat 翻译），故判定**严格保守**：
/// **只在 2xx 成功响应（且非 error 信封）才判 `Supported`**（见 [`anthropic_probe_verdict`]）；其余一律不标原生。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeVerdict {
    /// 模型在该原生端点实测可用 → 造原生变体。
    Supported,
    /// 模型在该端点不存在 / 鉴权不足 → 不造变体（回落翻译）。
    Unsupported,
    /// 无法判定（网络错 / 超时 / 瞬时 5xx / 限流）→ 不造变体（fail-open）。
    Undetermined,
}

/// provider 端点条目（落「provider → 协议端点」路由表；`source` 恒为 [`Provenance::Probe`]）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderEndpointEntry {
    pub protocol: WireProtocol,
    pub base_url: String,
    pub auth_scheme: AuthScheme,
    pub alive: Option<bool>,
    pub status: Option<u16>,
    pub evidence: String,
    pub source: Provenance,
}

/// 从端点表选「首选活 Anthropic Messages 端点」：优先 `/anthropic` 前缀布局（更显式、国产网关常见），
/// 否则首个活端点；无活端点 → `None`。**纯函数**——供 [`DiscoveryClient::discover`]（逐模型原生探测的
/// messages URL）与 [`crate::compiler`]（原生变体 `api_base` 推导）共用**同一偏好**，避免端点选择逻辑两处漂移。
pub(crate) fn select_anthropic_endpoint(
    endpoints: &[ProviderEndpointEntry],
) -> Option<&ProviderEndpointEntry> {
    let alive: Vec<&ProviderEndpointEntry> = endpoints
        .iter()
        .filter(|e| e.protocol == WireProtocol::AnthropicMessages && e.alive == Some(true))
        .collect();
    alive
        .iter()
        .find(|e| e.base_url.trim_end_matches('/').ends_with("/anthropic"))
        .or_else(|| alive.first())
        .copied()
}

/// Anthropic 端点 base_url → TZ anthropic `api_base`（messages 父目录；**永远不带 `/messages` 后缀**，由
/// TZ `get_messages_url` 负责 append）。两种布局（见 [`PROBE_MATRIX`]）：`/anthropic`（MiMo 同款前缀）→
/// `{base}/v1/`（→ `/anthropic/v1/messages`）；裸 `/v1`（Anthropic 原生 + 部分国产）→ `{base}/`（已是 v1 目录
/// → `/v1/messages`）。**带尾斜杠**：对齐 chat shim（`{base}/`）与 TZ anthropic 默认基址风格，且 `Url::join`
/// 对带尾斜杠的 base 才是 append 语义（无尾斜杠会替换末段；TZ 虽会先补斜杠兜住，带斜杠更稳健无歧义）。纯函数。
pub(crate) fn messages_api_base(base_url: &str) -> String {
    let b = base_url.trim_end_matches('/');
    if b.ends_with("/anthropic") {
        format!("{b}/v1/")
    } else {
        format!("{b}/")
    }
}

/// 一次发现的完整草稿：provider 端点表 + 活协议集 + 逐模型解析（种子/启发式）。
#[derive(Debug, Clone, Serialize)]
pub struct DiscoveryReport {
    pub provider_id: String,
    pub root: String,
    pub endpoints: Vec<ProviderEndpointEntry>,
    /// 探测到存活（`alive==Some(true)`）的协议集——即「这个 provider 实际会说哪些协议」。
    pub live_protocols: BTreeSet<WireProtocol>,
    /// 从活端点 `/models` 拉到的模型，逐个经 resolver 出协议/能力草稿（model 级仍以种子/名字为主信号）。
    pub models: Vec<ResolvedModel>,
    /// 逐模型**主动探测确认**的原生协议集（决策③）：model_id → 该模型在哪些**非-chat** 原生端点实测可用
    /// （目前仅 [`WireProtocol::AnthropicMessages`]）。compiler 据此产原生变体（[`crate::compiler::compile_native_variants`]），
    /// admin / 前端据此标"messages 原生"。仅当对应原生端点**活** + 调用方**提供 key** 才有内容（无 key → 探不了 →
    /// 空 → 该 provider 全模型回落 chat 翻译）。判定偏保守（假阳性会路由到死变体，假阴性只回落翻译=安全）。
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub native_protocols: BTreeMap<String, BTreeSet<WireProtocol>>,
    /// Anthropic messages 端点**实测可用**的鉴权制式（仅当有模型探通才 `Some`）。`Bearer` = 上游不认
    /// Anthropic 标准 `x-api-key`（如商汤 token 计划回 401「Authorization Not Found」）——此类 provider
    /// 的原生变体在运行时须由内核注入 `Authorization: Bearer` 头（TZ anthropic 适配写死 x-api-key）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anthropic_auth_scheme: Option<AuthScheme>,
    /// 逐 Chat 模型 → 其**来源活 Chat 端点 base**（前缀感知；首个列出该 model 的 Chat 端点胜）。
    /// 多活 Chat 端点（`/v1` ∥ `/openai/v1` ∥ `/compatible-mode/v1`）时，编译器据此**逐模型**取正确
    /// `api_base`，避免把只在前缀端点的模型错配到 `/v1`。纯进程内 discover→compiler 管道用，不入 API 响应。
    #[serde(skip)]
    pub chat_model_bases: BTreeMap<String, String>,
}

// ───────────────────────── 探测器 ─────────────────────────

/// 端点探测器：复用单个 reqwest 客户端（rustls、超时内建）。纯网络、无状态判定。
#[derive(Debug, Clone)]
pub struct EndpointProber {
    client: reqwest::Client,
}

impl EndpointProber {
    /// 建带连接/总超时的探测客户端。失败 = TLS/系统资源异常（极罕见）。
    pub fn new() -> reqwest::Result<Self> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(4))
            .timeout(Duration::from_secs(8))
            // 审计 R10/F31 配套：禁跟随重定向——SSRF 校验只看原始 host，公网 host 302 → 内网/元数据
            // 即绕过（经典预检查 TOCTOU），且跟随会把探测 key 再发给 Location 目标。判活真值表本就把
            // 3xx 当「路由存在」，不跟随零损失；OpenRouter 目录拉取复用本客户端但 fail-open。
            .redirect(reqwest::redirect::Policy::none())
            // 审计 2026-09-23 F-05：连接期 DNS 钉死（SsrfGuardResolver）——写时 validate_probe_target
            // 只校验一次，权威 DNS TTL=0 的 rebind 可在连接时改答内网/元数据。release 构建恒拒 loopback。
            .dns_resolver(fflocore_net::SsrfGuardResolver::new(
                fflocore_net::production_loopback_blocked(),
            ))
            .user_agent(concat!("fflocore-discovery/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self { client })
    }

    /// 复用内部 reqwest 客户端（供 OpenRouter 目录拉取等同栈复用，避免另起客户端/重复 TLS 握手开销）。
    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    /// 并发探测五类协议端点的存活。`key` 为可选凭证（按各端点制式注入鉴权头）。结果序与 [`PROBE_MATRIX`] 一致
    ///（`buffered` 保序；并发有界防触发上游并发限流，见 [`ENDPOINT_PROBE_CONCURRENCY`]）。
    pub async fn probe(&self, base_url: &str, key: Option<&str>) -> Vec<EndpointProbe> {
        let root = normalize_root(base_url);
        // 先 collect 成 Vec 再进流（join_all 同款）：把带借用参数的闭包类型从返回 future 的类型里剥掉，
        // 否则 axum handler 的 Send/'static 约束检查会撞 rustc HRTB 局限（"FnOnce is not general enough"，
        // 在依赖方 fflocore-gateway 处才编译爆炸）。
        let futs: Vec<_> = PROBE_MATRIX
            .iter()
            .map(|t| self.probe_one(&root, t, key))
            .collect();
        futures::stream::iter(futs)
            .buffered(ENDPOINT_PROBE_CONCURRENCY)
            .collect()
            .await
    }

    async fn probe_one(
        &self,
        root: &str,
        target: &ProbeTarget,
        key: Option<&str>,
    ) -> EndpointProbe {
        let url = format!("{root}{}", target.probe_path);
        let mut req = self.client.get(&url);
        if let Some(k) = key {
            let (h, v) = auth_header(target.auth, k);
            req = req.header(h, v);
        }
        let (alive, status, evidence) = match req.send().await {
            Ok(resp) => {
                let code = resp.status().as_u16();
                // 判活分级（精化-3）：
                //   404         = 路由缺失（端点不存在）           → Some(false)
                //   2xx/3xx/4xx-非404（含 401/403/405/429）= 路由存在（需鉴权 / 方法不符仍证明端点在）→ Some(true)
                //   5xx（502/503/504）= 上游瞬时网关错误（抽风）   → None（不决断）
                // 5xx 是基础设施噪声而非「端点存在」的证据：把它当存活会让 POST-only 端点（/v1/responses、
                // /v1/embeddings）在「活/不活」间闪烁。故与网络错同语义 fail-open（None），消费侧回退种子，
                // 且不计入 live_protocols（见 DiscoveryClient::discover：仅 alive==Some(true) 入集）。
                let alive = if code == 404 {
                    Some(false)
                } else if code >= 500 {
                    None
                } else {
                    Some(true)
                };
                let note = if code >= 500 {
                    "（5xx 瞬时错误，不决断）"
                } else {
                    ""
                };
                if code == 404 && target.post_fallback {
                    // POST-only 动作端点的 GET 404 不可信（部分上游不回 405 直接 404，实测商汤
                    // `/v1/messages`）→ 空 body POST 复核再定生死。空 body 到不了模型，零成本。
                    self.post_fallback_probe(&url, target, key).await
                } else {
                    (alive, Some(code), format!("GET {url} → {code}{note}"))
                }
            }
            // 网络错 / 超时：不决断（fail-open），消费侧回退种子。
            Err(e) => (None, None, format!("GET {url} → error: {}", short_err(&e))),
        };
        EndpointProbe {
            protocol: target.protocol,
            base_url: format!("{root}{}", target.base_suffix),
            alive,
            status,
            evidence,
        }
    }

    /// GET 404 后的 POST 复核（仅 [`ProbeTarget::post_fallback`] 端点）：非 404 即证路由存在
    /// （401/400/422 = 需鉴权/参数校验 → 端点在；判活真值表与 GET 同）。POST 网络错 → 维持 GET 的
    /// 404 判缺失（保守：假阴性只回落翻译，安全）。
    async fn post_fallback_probe(
        &self,
        url: &str,
        target: &ProbeTarget,
        key: Option<&str>,
    ) -> (Option<bool>, Option<u16>, String) {
        let mut req = self.client.post(url).json(&serde_json::json!({}));
        if let Some(k) = key {
            let (h, v) = auth_header(target.auth, k);
            req = req.header(h, v);
        }
        match req.send().await {
            Ok(resp) => {
                let code = resp.status().as_u16();
                let alive = if code == 404 {
                    Some(false)
                } else if code >= 500 {
                    None
                } else {
                    Some(true)
                };
                let note = if code >= 500 {
                    "（5xx 瞬时错误，不决断）"
                } else {
                    ""
                };
                (
                    alive,
                    Some(code),
                    format!("GET {url} → 404；POST 复核 → {code}{note}"),
                )
            }
            Err(e) => (
                Some(false),
                Some(404),
                format!(
                    "GET {url} → 404；POST 复核网络错（{}），维持判缺失",
                    short_err(&e)
                ),
            ),
        }
    }

    /// 对一个活端点拉模型库（GET），解析 OpenAI(`data[].id`) / Gemini(`models[].name`) 两种形态。失败 → 空 vec。
    ///
    /// **429 退避重试**：本调用紧跟端点探测批之后，限流型上游（如 mimimax.cn）常把它一并扣进 429 窗口
    /// → 模型库拉空、草稿 0 模型。撞 429 时短退避（[`LIST_MODELS_429_BACKOFF`]）重试至多
    /// [`LIST_MODELS_429_RETRIES`] 次；重试穷尽或其余任何失败仍 fail-open 回空（不阻断发现）。
    pub async fn list_models(
        &self,
        base_url: &str,
        list_path: &str,
        auth: AuthScheme,
        key: Option<&str>,
    ) -> Vec<String> {
        let url = format!("{}{list_path}", normalize_root(base_url));
        for attempt in 0..=LIST_MODELS_429_RETRIES {
            let mut req = self.client.get(&url);
            if let Some(k) = key {
                let (h, v) = auth_header(auth, k);
                req = req.header(h, v);
            }
            match req.send().await {
                Ok(resp) if resp.status().is_success() => {
                    return match resp.json::<serde_json::Value>().await {
                        Ok(v) => parse_model_ids(&v),
                        Err(_) => Vec::new(),
                    };
                }
                // 429 且还有重试额度 → 退避后再试；其余失败（含末次 429）维持 fail-open 即刻回空。
                Ok(resp) if resp.status().as_u16() == 429 && attempt < LIST_MODELS_429_RETRIES => {
                    tokio::time::sleep(LIST_MODELS_429_BACKOFF).await;
                }
                _ => return Vec::new(),
            }
        }
        Vec::new()
    }

    /// 主动探测某 model 是否在 Anthropic Messages 端点可用（决策③）——激活 prober 早留的「`max_tokens=1`
    /// 主动校验」。发**最小** POST（`max_tokens:1` + 单条 user 文本）到 messages URL，按
    /// [`anthropic_probe_verdict`] 判定。仅在端点活 + 有 key 时由 [`DiscoveryClient::discover`] 调用；
    /// 网络错 / 超时 / 限流 → [`ProbeVerdict::Undetermined`]；瞬时错误最多退避重试两次，仍失败才回落翻译。
    ///
    /// **双鉴权**：先按 Anthropic 标准 `x-api-key`；若被鉴权层拒（401/403——鉴权制式不合 ≠ 模型不可用，
    /// 实测商汤 `/v1/messages` 只认 `Authorization: Bearer`、对 x-api-key 回 401）→ 用 Bearer 重试一次。
    /// 返回 `(判定, 实际可用的鉴权制式)`——制式供端点表/编译器标注（bearer 型 provider 需运行时注入
    /// Authorization 头，TZ anthropic 适配只发 x-api-key）。其余 4xx 判定（404/400/2xx…）与鉴权制式无关，不重试。
    pub async fn probe_model_anthropic(
        &self,
        messages_url: &str,
        model_id: &str,
        key: &str,
    ) -> (ProbeVerdict, AuthScheme) {
        let mut auth = initial_anthropic_auth_scheme(messages_url);
        for attempt in 0..=MODEL_PROBE_TRANSIENT_RETRIES {
            let (verdict, next_auth) = self
                .probe_model_anthropic_once(messages_url, model_id, key, auth)
                .await;
            auth = next_auth;

            if verdict != ProbeVerdict::Undetermined || attempt == MODEL_PROBE_TRANSIENT_RETRIES {
                return (verdict, auth);
            }

            tokio::time::sleep(MODEL_PROBE_TRANSIENT_BACKOFF).await;
        }

        unreachable!("transient probe retry loop always returns on its final attempt")
    }

    /// 单次 messages 探测及鉴权回退，不含瞬时错误重试。恢复轮次复用首轮已经推断出的鉴权制式，
    /// 避免未知 Bearer-only 上游再次从必然失败的 x-api-key 开始；正常探测则由外层负责退避重试。
    async fn probe_model_anthropic_once(
        &self,
        messages_url: &str,
        model_id: &str,
        key: &str,
        mut auth: AuthScheme,
    ) -> (ProbeVerdict, AuthScheme) {
        let (mut verdict, status) = self
            .probe_model_anthropic_with(messages_url, model_id, key, auth)
            .await;
        if auth == AuthScheme::ApiKey
            && verdict == ProbeVerdict::Unsupported
            && matches!(status, Some(401 | 403))
        {
            auth = AuthScheme::Bearer;
            (verdict, _) = self
                .probe_model_anthropic_with(messages_url, model_id, key, auth)
                .await;
        }
        (verdict, auth)
    }

    /// 单次指定鉴权制式的 messages 探测。`anthropic-version` 头恒发（Bearer 型上游忽略之，无害）。
    async fn probe_model_anthropic_with(
        &self,
        messages_url: &str,
        model_id: &str,
        key: &str,
        auth: AuthScheme,
    ) -> (ProbeVerdict, Option<u16>) {
        let body = serde_json::json!({
            "model": model_id,
            "max_tokens": 1,
            "messages": [{"role": "user", "content": "hi"}],
        });
        let (h, v) = auth_header(auth, key);
        match self
            .client
            .post(messages_url)
            .timeout(MODEL_PROBE_TIMEOUT)
            .header(h, v)
            .header("anthropic-version", "2023-06-01")
            .json(&body)
            .send()
            .await
        {
            Ok(r) => {
                let status = r.status().as_u16();
                // 读体仅为 2xx 时识别个别网关的 200+error 信封；读失败按空体（仍能据状态码判定）。
                let text = r.text().await.unwrap_or_default();
                (anthropic_probe_verdict(status, &text), Some(status))
            }
            Err(_) => (ProbeVerdict::Undetermined, None),
        }
    }
}

/// HTTP 状态 + 响应体 → 单模型 Anthropic 探测判定（纯函数，可单测）。**严格保守**（grok PR-2 复核）：假阳性会让
/// messages 调用路由到死变体=危险，假阴性只回落 chat 翻译=安全，故**只有 2xx 成功响应才判 `Supported`**——
/// 我们发的是**最小有效请求**（合法 model + max_tokens=1 + 单条 user），合规端点对可用模型本应回 2xx；绝不据
/// "非模型错"措辞猜成可用（避免中文/各家错误措辞致危险假阳性）。
/// - **2xx** 且体非 error 信封 → `Supported`。
/// - **2xx 但体是 `{"type":"error",…}`**（个别兼容网关 200+error）→ `Unsupported`（不当成功）。
/// - **429 / 5xx** → `Undetermined`（限流 / 上游瞬时网关错，可重试，不决断）。
/// - **其余所有 4xx**（404/401/403/400/422…）→ `Unsupported`（不存在 / 鉴权不足 / 端点拒绝最小有效请求 →
///   一律不标原生、回落翻译）。
fn anthropic_probe_verdict(status: u16, body: &str) -> ProbeVerdict {
    if (200..300).contains(&status) {
        return if body_is_error_envelope(body) {
            ProbeVerdict::Unsupported
        } else {
            ProbeVerdict::Supported
        };
    }
    if status == 429 || status >= 500 {
        return ProbeVerdict::Undetermined;
    }
    ProbeVerdict::Unsupported
}

/// 响应体是否为 Anthropic error 信封（`{"type":"error",…}`）。JSON 解析判 `type=="error"`（稳健、不靠子串）；
/// 非 JSON / 无 `type` → 非 error（2xx 非 JSON 罕见，信状态码）。
fn body_is_error_envelope(body: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("type").and_then(|t| t.as_str()).map(|t| t == "error"))
        .unwrap_or(false)
}

// ───────────────────────── 发现客户端（探测 + 合并核） ─────────────────────────

/// 发现客户端：探测器 + 合并核（种子 / 名字启发式）。产「provider 端点 + 逐模型」路由表草稿。
#[derive(Debug, Clone)]
pub struct DiscoveryClient {
    prober: EndpointProber,
    resolver: Resolver,
}

impl DiscoveryClient {
    /// 用给定 [`Resolver`]（种子 / override 已装配）建发现客户端。
    pub fn new(resolver: Resolver) -> reqwest::Result<Self> {
        Ok(Self {
            prober: EndpointProber::new()?,
            resolver,
        })
    }

    /// 同 [`new`](Self::new)，但额外拉 **OpenRouter 在线目录**注入 resolver 作种子兜底（精化-2）。
    ///
    /// **fail-open**：拉不到（网络/超时/非 2xx）= 空目录，行为退化为 [`new`](Self::new)、绝不阻断发现。
    /// 复用探测器同款 reqwest 客户端（同栈、同超时）。低频控制面操作，单次拉全量目录、不计费。
    pub async fn with_openrouter(resolver: Resolver) -> reqwest::Result<Self> {
        let prober = EndpointProber::new()?;
        let catalog = crate::openrouter::OpenRouterCatalog::fetch(prober.client()).await;
        Ok(Self {
            prober,
            resolver: resolver.with_openrouter(catalog),
        })
    }

    /// 从一个 base_url 探测 + 拉模型库 + 合种子/启发式 → 路由表草稿。
    ///
    /// `provider_id` 供 resolver 查种子（未知 provider 传任意串 → 自动落名字启发式 / 默认 Chat）。
    /// `key` 可选；无凭证也能探活（多数 `/models` 会 401，401≠404 仍判存活）。
    pub async fn discover(
        &self,
        provider_id: &str,
        base_url: &str,
        key: Option<&str>,
    ) -> DiscoveryReport {
        let root = normalize_root(base_url);
        let probes = self.prober.probe(base_url, key).await;

        // 端点表 + 活协议集（探测序与 PROBE_MATRIX 对齐，zip 取制式）。
        let mut endpoints = Vec::with_capacity(probes.len());
        let mut live_protocols = BTreeSet::new();
        for (probe, target) in probes.iter().zip(PROBE_MATRIX.iter()) {
            if probe.alive == Some(true) {
                live_protocols.insert(probe.protocol);
            }
            endpoints.push(ProviderEndpointEntry {
                protocol: probe.protocol,
                base_url: probe.base_url.clone(),
                auth_scheme: target.auth,
                alive: probe.alive,
                status: probe.status,
                evidence: probe.evidence.clone(),
                source: Provenance::Probe,
            });
        }

        // 对活端点拉模型库（dedupe union；BTreeSet 顺带稳定排序，利于落表/测试）。
        // 同时逐 Chat 模型记**来源活 Chat 端点 base**（首个列出该 model 的 Chat 端点胜——PROBE_MATRIX 序里
        // `/v1` 先于前缀候选 `/openai/v1`、`/compatible-mode/v1`），供编译器在多活 Chat 布局时逐模型取正确 api_base。
        let mut model_ids: BTreeSet<String> = BTreeSet::new();
        let mut chat_model_bases: BTreeMap<String, String> = BTreeMap::new();
        for (probe, target) in probes.iter().zip(PROBE_MATRIX.iter()) {
            if probe.alive == Some(true)
                && let Some(lp) = target.list_path
            {
                for id in self
                    .prober
                    .list_models(base_url, lp, target.auth, key)
                    .await
                {
                    if target.protocol == WireProtocol::Chat {
                        chat_model_bases
                            .entry(id.clone())
                            .or_insert_with(|| probe.base_url.clone());
                    }
                    model_ids.insert(id);
                }
            }
        }

        // 决策③：逐模型主动探测原生协议——仅当对应原生端点活 + 提供了 key 才探（无 key → 探不了 → 留空、
        // 全回落 chat 翻译）。目前仅 Anthropic Messages：找首个活 anthropic 端点的 messages URL（PROBE_MATRIX
        // 序：`/anthropic` 前缀先于裸 `/v1`），对每个已发现 model 发最小 `max_tokens=1` 探测，`Supported` 入
        // native 集；`Undetermined` 仅在短期缓存中已有成功确认时保留（偏保守，假阴性回落翻译=安全）。
        // 已知 Bearer-only 上游首轮串行；其余并发有界，且首轮 `Undetermined` 另做串行恢复，避免一次限流
        // 把模型永久漏掉。
        let mut native_protocols: BTreeMap<String, BTreeSet<WireProtocol>> = BTreeMap::new();
        let mut anthropic_auth_scheme: Option<AuthScheme> = None;
        if let Some(key) = key {
            // 选首选活 anthropic 端点（与 compiler 的 api_base 推导**同偏好**，见 [`select_anthropic_endpoint`]），
            // messages 探测 URL = `api_base + "messages"`（messages_api_base 已含布局后缀 + 尾斜杠）。
            let anthropic_target = select_anthropic_endpoint(&endpoints).map(|e| {
                (
                    e.base_url.clone(),
                    format!("{}messages", messages_api_base(&e.base_url)),
                )
            });
            if let Some((anthropic_base, url)) = anthropic_target {
                let probe_concurrency = if fflocore_providers::anthropic_needs_bearer(Some(&url)) {
                    MODEL_PROBE_KNOWN_BEARER_CONCURRENCY
                } else {
                    MODEL_PROBE_CONCURRENCY
                };
                let verdicts: Vec<(String, ProbeVerdict, AuthScheme)> =
                    futures::stream::iter(model_ids.iter().cloned())
                        .map(|id| {
                            let url = url.clone();
                            async move {
                                let (v, auth) =
                                    self.prober.probe_model_anthropic(&url, &id, key).await;
                                (id, v, auth)
                            }
                        })
                        .buffer_unordered(probe_concurrency)
                        .collect()
                        .await;
                let recovery_targets: Vec<(String, AuthScheme)> = verdicts
                    .iter()
                    .filter_map(|(id, verdict, auth)| {
                        (*verdict == ProbeVerdict::Undetermined).then_some((id.clone(), *auth))
                    })
                    .collect();
                let recovery_verdicts: Vec<(String, ProbeVerdict, AuthScheme)> =
                    futures::stream::iter(recovery_targets)
                        .map(|(id, auth)| {
                            let url = url.clone();
                            async move {
                                let (v, auth) = self
                                    .prober
                                    .probe_model_anthropic_once(&url, &id, key, auth)
                                    .await;
                                (id, v, auth)
                            }
                        })
                        .buffer_unordered(MODEL_PROBE_RECOVERY_CONCURRENCY)
                        .collect()
                        .await;
                let mut final_verdicts: BTreeMap<String, (ProbeVerdict, AuthScheme)> = verdicts
                    .into_iter()
                    .map(|(id, verdict, auth)| (id, (verdict, auth)))
                    .collect();
                for (id, verdict, auth) in recovery_verdicts {
                    final_verdicts.insert(id, (verdict, auth));
                }
                let (mut saw_api_key, mut saw_bearer) = (false, false);
                for (id, (verdict, auth)) in final_verdicts {
                    let effective_auth = match verdict {
                        ProbeVerdict::Supported => {
                            remember_native_probe(provider_id, &url, &id, key, auth);
                            Some(auth)
                        }
                        ProbeVerdict::Undetermined => {
                            cached_native_probe(provider_id, &url, &id, key)
                        }
                        ProbeVerdict::Unsupported => {
                            forget_native_probe(provider_id, &url, &id, key);
                            None
                        }
                    };
                    if let Some(auth) = effective_auth {
                        match auth {
                            AuthScheme::Bearer => saw_bearer = true,
                            _ => saw_api_key = true,
                        }
                        native_protocols
                            .entry(id)
                            .or_default()
                            .insert(WireProtocol::AnthropicMessages);
                    }
                }
                // 端点级鉴权制式（同端点全模型共用）：标准 x-api-key 优先，仅当只有 Bearer 探通才标
                // Bearer（Bearer = 运行时须注入 Authorization 头，见 report 字段注释）。
                anthropic_auth_scheme = if saw_api_key {
                    Some(AuthScheme::ApiKey)
                } else if saw_bearer {
                    Some(AuthScheme::Bearer)
                } else {
                    None
                };
                // 回写端点表：实测制式落到被选中的 anthropic 端点行（UI 与编译器消费同一份事实，
                // 不再恒显 PROBE_MATRIX 预设的 api_key）。
                if let Some(scheme) = anthropic_auth_scheme
                    && let Some(e) = endpoints.iter_mut().find(|e| {
                        e.protocol == WireProtocol::AnthropicMessages
                            && e.base_url == anthropic_base
                    })
                {
                    e.auth_scheme = scheme;
                }
            }
        }

        // 逐模型经合并核出协议/能力（model 级以种子 / 名字为主信号；端点探测是 provider 级事实）。
        let models = model_ids
            .iter()
            .map(|id| self.resolver.resolve(provider_id, id))
            .collect();

        DiscoveryReport {
            provider_id: provider_id.to_string(),
            root,
            endpoints,
            live_protocols,
            models,
            native_protocols,
            anthropic_auth_scheme,
            chat_model_bases,
        }
    }
}

// ───────────────────────── 纯函数辅助 ─────────────────────────

/// 归一化 base_url 到可重新拼接的 root：去尾斜杠 + 剥离已知协议后缀（[`resolve_strip`] 同款，最长优先）。
///
/// 让用户既能输裸 root（`https://x.com`）也能输带后缀的种子 base（`.../v1`、`.../compatible-mode/v1`），
/// 都归一化回 root 后统一拼五类后缀探测。幂等。
///
/// [`resolve_strip`]: https://docs.rs/  "见 fflocore-ir reasoning/policy.rs 的同款小写 + 优先级分派"
pub fn normalize_root(base: &str) -> String {
    let trimmed = base.trim().trim_end_matches('/');
    // 最长 / 最具体的后缀优先（`/compatible-mode/v1` 先于 `/v1`、`/anthropic/v1` 先于 `/anthropic`）。
    const SUFFIXES: &[&str] = &[
        "/compatible-mode/v1",
        "/openai/v1",
        "/anthropic/v1",
        "/anthropic",
        "/v1beta",
        "/openai",
        "/v1",
    ];
    for suf in SUFFIXES {
        if let Some(stripped) = trimmed.strip_suffix(suf) {
            return stripped.trim_end_matches('/').to_string();
        }
    }
    trimmed.to_string()
}

/// 协议鉴权制式 → (HTTP 头名, 头值)。Bearer 需 `Bearer ` 前缀；x-api-key / x-goog-api-key 原值。
fn auth_header(scheme: AuthScheme, key: &str) -> (&'static str, String) {
    match scheme {
        AuthScheme::Bearer => ("authorization", format!("Bearer {key}")),
        AuthScheme::ApiKey => ("x-api-key", key.to_string()),
        AuthScheme::GoogApiKey => ("x-goog-api-key", key.to_string()),
    }
}

/// 已知只接受 Bearer 的 Anthropic 上游直接从 Bearer 开始，避免每个模型先浪费一次必然 401 的
/// `x-api-key` 请求；未知上游仍保留通用的 x-api-key → Bearer 回退逻辑。
fn initial_anthropic_auth_scheme(messages_url: &str) -> AuthScheme {
    if fflocore_providers::anthropic_needs_bearer(Some(messages_url)) {
        AuthScheme::Bearer
    } else {
        AuthScheme::ApiKey
    }
}

/// 发现请求之间复用的原生探测缓存键。把 key 纳入摘要，避免不同凭证之间错误共享权限结论；
/// 摘要值只留在进程内，不把凭证明文写入缓存或日志。
fn native_probe_cache_key(provider_id: &str, messages_url: &str, model_id: &str, key: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    provider_id.hash(&mut hasher);
    messages_url.hash(&mut hasher);
    model_id.hash(&mut hasher);
    key.hash(&mut hasher);
    hasher.finish()
}

fn cached_native_probe(
    provider_id: &str,
    messages_url: &str,
    model_id: &str,
    key: &str,
) -> Option<AuthScheme> {
    let cache_key = native_probe_cache_key(provider_id, messages_url, model_id, key);
    let mut cache = NATIVE_PROBE_CACHE.lock().ok()?;
    let (confirmed_at, auth) = cache.get(&cache_key).copied()?;
    if confirmed_at.elapsed() <= NATIVE_PROBE_CACHE_TTL {
        Some(auth)
    } else {
        cache.remove(&cache_key);
        None
    }
}

fn remember_native_probe(
    provider_id: &str,
    messages_url: &str,
    model_id: &str,
    key: &str,
    auth: AuthScheme,
) {
    let cache_key = native_probe_cache_key(provider_id, messages_url, model_id, key);
    if let Ok(mut cache) = NATIVE_PROBE_CACHE.lock() {
        cache.retain(|_, (confirmed_at, _)| confirmed_at.elapsed() <= NATIVE_PROBE_CACHE_TTL);
        cache.insert(cache_key, (Instant::now(), auth));
    }
}

fn forget_native_probe(provider_id: &str, messages_url: &str, model_id: &str, key: &str) {
    let cache_key = native_probe_cache_key(provider_id, messages_url, model_id, key);
    if let Ok(mut cache) = NATIVE_PROBE_CACHE.lock() {
        cache.remove(&cache_key);
    }
}

/// 解析模型库响应：OpenAI/Anthropic `data[].id` 或 Gemini `models[].name`（剥 `models/` 前缀）。
pub(crate) fn parse_model_ids(v: &serde_json::Value) -> Vec<String> {
    if let Some(arr) = v.get("data").and_then(|d| d.as_array()) {
        return arr
            .iter()
            .filter_map(|m| m.get("id").and_then(|i| i.as_str()).map(str::to_string))
            .filter(|id| is_safe_model_id(id))
            .collect();
    }
    if let Some(arr) = v.get("models").and_then(|d| d.as_array()) {
        return arr
            .iter()
            .filter_map(|m| {
                m.get("name")
                    .and_then(|i| i.as_str())
                    .map(|s| s.strip_prefix("models/").unwrap_or(s).to_string())
            })
            .filter(|id| is_safe_model_id(id))
            .collect();
    }
    Vec::new()
}

/// 上游模型 ID 会进入发现草稿的 TOML alias / `model_name`；拒绝会破坏 TOML 或注入新表的值。
fn is_safe_model_id(id: &str) -> bool {
    !id.is_empty() && !id.chars().any(|c| c == '"' || c == '\\' || c.is_control())
}

/// reqwest 错误精简（避免把超长底层链写进 evidence）。
pub(crate) fn short_err(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "timeout".to_string()
    } else if e.is_connect() {
        "connect failed".to_string()
    } else {
        "request failed".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// 端点条目 fixture（仅填端点选择逻辑关心的字段）。
    fn ep(base_url: &str, protocol: WireProtocol, alive: Option<bool>) -> ProviderEndpointEntry {
        ProviderEndpointEntry {
            protocol,
            base_url: base_url.to_string(),
            auth_scheme: AuthScheme::Bearer,
            alive,
            status: None,
            evidence: String::new(),
            source: Provenance::Probe,
        }
    }

    #[test]
    fn messages_api_base_both_layouts() {
        // /anthropic 前缀布局 → 追加 /v1/（带尾斜杠；TZ 再补 messages → /anthropic/v1/messages）。
        assert_eq!(
            messages_api_base("https://x.com/anthropic"),
            "https://x.com/anthropic/v1/"
        );
        assert_eq!(
            messages_api_base("https://x.com/anthropic/"),
            "https://x.com/anthropic/v1/"
        );
        // 裸 /v1 布局（已是 v1 目录）→ 仅补尾斜杠（TZ 补 messages → /v1/messages）。
        assert_eq!(messages_api_base("https://x.com/v1"), "https://x.com/v1/");
    }

    #[test]
    fn select_anthropic_endpoint_prefers_anthropic_layout_then_first_alive() {
        let root = "https://x.com";
        // 多活 anthropic：优先 /anthropic 前缀（即便它在表里靠后）。
        let eps = vec![
            ep(&format!("{root}/v1"), WireProtocol::Chat, Some(true)),
            ep(
                &format!("{root}/v1"),
                WireProtocol::AnthropicMessages,
                Some(true),
            ),
            ep(
                &format!("{root}/anthropic"),
                WireProtocol::AnthropicMessages,
                Some(true),
            ),
        ];
        assert_eq!(
            select_anthropic_endpoint(&eps).unwrap().base_url,
            format!("{root}/anthropic"),
            "优先 /anthropic 前缀布局"
        );

        // 无 /anthropic 前缀 → 回落首个活 anthropic（裸 /v1）。
        let eps = vec![ep(
            &format!("{root}/v1"),
            WireProtocol::AnthropicMessages,
            Some(true),
        )];
        assert_eq!(
            select_anthropic_endpoint(&eps).unwrap().base_url,
            format!("{root}/v1")
        );

        // 死端点 / 非 anthropic 协议不入选 → None。
        let eps = vec![
            ep(
                &format!("{root}/anthropic"),
                WireProtocol::AnthropicMessages,
                Some(false),
            ),
            ep(&format!("{root}/v1"), WireProtocol::Chat, Some(true)),
            ep(&format!("{root}/v1beta"), WireProtocol::Gemini, Some(true)),
        ];
        assert!(
            select_anthropic_endpoint(&eps).is_none(),
            "无活 anthropic → None"
        );
    }

    /// 重构守门：改用 [`select_anthropic_endpoint`] 后，messages 探测 URL 与旧 `{root}{probe_path}` 派生**字面等价**。
    #[test]
    fn anthropic_messages_url_matches_legacy_probe_path() {
        let root = "https://x.com";
        // /anthropic 布局：base_url={root}/anthropic → {root}/anthropic/v1/messages（= 旧 PROBE_MATRIX probe_path）。
        let eps = vec![ep(
            &format!("{root}/anthropic"),
            WireProtocol::AnthropicMessages,
            Some(true),
        )];
        let e = select_anthropic_endpoint(&eps).unwrap();
        assert_eq!(
            format!("{}messages", messages_api_base(&e.base_url)),
            format!("{root}/anthropic/v1/messages")
        );
        // 裸 /v1 布局：base_url={root}/v1 → {root}/v1/messages。
        let eps = vec![ep(
            &format!("{root}/v1"),
            WireProtocol::AnthropicMessages,
            Some(true),
        )];
        let e = select_anthropic_endpoint(&eps).unwrap();
        assert_eq!(
            format!("{}messages", messages_api_base(&e.base_url)),
            format!("{root}/v1/messages")
        );
    }

    #[test]
    fn normalize_root_strips_known_suffixes() {
        // 用户原例：MiMo 种子 base 带 /v1 → 归一化回裸 root（再拼 /v1、/anthropic 探测）。
        assert_eq!(
            normalize_root("https://token-plan-sgp.xiaomimimo.com/v1"),
            "https://token-plan-sgp.xiaomimimo.com"
        );
        assert_eq!(normalize_root("https://x.com/anthropic/"), "https://x.com");
        assert_eq!(
            normalize_root("https://dashscope.aliyuncs.com/compatible-mode/v1"),
            "https://dashscope.aliyuncs.com"
        );
        assert_eq!(
            normalize_root("https://generativelanguage.googleapis.com/v1beta"),
            "https://generativelanguage.googleapis.com"
        );
        // /v1beta 不应被 /v1 误剥。
        assert!(normalize_root("https://g.com/v1beta").ends_with("g.com"));
        // 裸 root 原样（含去尾斜杠）。
        assert_eq!(
            normalize_root("https://new.vendor.com"),
            "https://new.vendor.com"
        );
        assert_eq!(
            normalize_root("https://new.vendor.com/"),
            "https://new.vendor.com"
        );
    }

    #[test]
    fn parse_model_ids_both_shapes() {
        let openai =
            serde_json::json!({"data": [{"id": "gpt-4.1"}, {"id": "text-embedding-3-large"}]});
        assert_eq!(
            parse_model_ids(&openai),
            vec!["gpt-4.1", "text-embedding-3-large"]
        );
        let gemini = serde_json::json!({"models": [{"name": "models/gemini-2.5-pro"}]});
        assert_eq!(parse_model_ids(&gemini), vec!["gemini-2.5-pro"]);
        assert!(parse_model_ids(&serde_json::json!({"junk": 1})).is_empty());
    }

    #[test]
    fn parse_model_ids_discards_toml_unsafe_values() {
        let response = serde_json::json!({
            "data": [
                {"id": "safe-model"},
                {"id": ""},
                {"id": "quote\"model"},
                {"id": "slash\\model"},
                {"id": "line\nmodel"}
            ]
        });

        assert_eq!(parse_model_ids(&response), vec!["safe-model"]);
    }

    #[test]
    fn auth_header_per_scheme() {
        assert_eq!(
            auth_header(AuthScheme::Bearer, "sk"),
            ("authorization", "Bearer sk".to_string())
        );
        assert_eq!(
            auth_header(AuthScheme::ApiKey, "k"),
            ("x-api-key", "k".to_string())
        );
        assert_eq!(
            auth_header(AuthScheme::GoogApiKey, "g"),
            ("x-goog-api-key", "g".to_string())
        );
    }

    #[test]
    fn known_sensenova_messages_host_starts_with_bearer() {
        assert_eq!(
            initial_anthropic_auth_scheme("https://token.sensenova.cn/v1/messages"),
            AuthScheme::Bearer
        );
        assert_eq!(
            initial_anthropic_auth_scheme("https://token.sensenova.ai/v1/messages"),
            AuthScheme::Bearer
        );
        assert_eq!(
            initial_anthropic_auth_scheme("http://127.0.0.1/v1/messages"),
            AuthScheme::ApiKey
        );
    }

    /// `list_models` 撞 429（限流型上游,如 mimimax.cn 对探测批突发限流）→ 短退避重试后拉到模型库。
    /// 冻「429 → 退避 → 200」回归：探测批触发的限流窗口不再让草稿空着「无法发现模型」。
    #[tokio::test]
    async fn list_models_retries_after_429_then_succeeds() {
        let server = MockServer::start().await;
        // 首发 429（恰 1 次,模拟限流窗口）;窗口过后 200 列出模型。
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(429))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": "MiniMax-M3"}]
            })))
            .mount(&server)
            .await;

        let prober = EndpointProber::new().expect("探测客户端");
        let ids = prober
            .list_models(&server.uri(), "/v1/models", AuthScheme::Bearer, None)
            .await;
        assert_eq!(
            ids,
            vec!["MiniMax-M3".to_string()],
            "429 退避重试后应拉到模型库"
        );
    }

    /// 429 持续不退（重试穷尽）→ 仍 fail-open 回空 vec（不挂死、不报错,草稿无模型但发现不中断）。
    #[tokio::test]
    async fn list_models_fail_open_when_429_persists() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(429))
            .mount(&server)
            .await;

        let prober = EndpointProber::new().expect("探测客户端");
        let ids = prober
            .list_models(&server.uri(), "/v1/models", AuthScheme::Bearer, None)
            .await;
        assert!(ids.is_empty(), "重试穷尽仍 429 → fail-open 空 vec: {ids:?}");
    }

    /// 逐模型 messages 探测撞到瞬时 429 后应重试；否则本次发现会把该模型误显示为仅 Chat。
    #[tokio::test]
    async fn model_probe_retries_after_transient_429_then_succeeds() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(429))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"type": "message", "content": []})),
            )
            .mount(&server)
            .await;

        let prober = EndpointProber::new().expect("探测客户端");
        let result = prober
            .probe_model_anthropic(
                &format!("{}/v1/messages", server.uri()),
                "sensenova-test-model",
                "test-key",
            )
            .await;

        assert_eq!(
            result,
            (ProbeVerdict::Supported, AuthScheme::ApiKey),
            "瞬时 429 后应重试并识别为 messages 原生"
        );
    }

    /// messages 探测持续 429 时应重试穷尽后 fail-open，不 panic，也不误标原生协议。
    #[tokio::test]
    async fn model_probe_fails_open_when_429_persists() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(429))
            .mount(&server)
            .await;

        let prober = EndpointProber::new().expect("探测客户端");
        let result = prober
            .probe_model_anthropic(
                &format!("{}/v1/messages", server.uri()),
                "sensenova-test-model",
                "test-key",
            )
            .await;

        assert_eq!(
            result,
            (ProbeVerdict::Undetermined, AuthScheme::ApiKey),
            "持续 429 重试穷尽后应 fail-open"
        );
    }

    /// 某些国产网关的最小 messages 请求耗时接近 8 秒；不能沿用端点探活的总超时，
    /// 否则成功响应会被误判为 Undetermined，且每次刷新漏掉的模型不固定。
    #[tokio::test]
    async fn model_probe_allows_slow_success_response() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(8_500))
                    .set_body_json(serde_json::json!({
                        "id": "msg_slow",
                        "type": "message",
                        "content": [{"type": "text", "text": "."}]
                    })),
            )
            .mount(&server)
            .await;

        let prober = EndpointProber::new().expect("探测客户端");
        let (verdict, _) = prober
            .probe_model_anthropic_with(
                &format!("{}/v1/messages", server.uri()),
                "sensenova-slow-model",
                "test-key",
                AuthScheme::Bearer,
            )
            .await;

        assert_eq!(
            verdict,
            ProbeVerdict::Supported,
            "慢但成功的 messages 响应不应因端点探活超时而漏检"
        );
    }

    /// 首轮并发探测把某个模型推入限流窗口后，后续应以低并发恢复该模型，
    /// 不应把本次暂时无法判定的模型永久当成仅 Chat。
    #[tokio::test]
    async fn discover_recovers_undetermined_model_after_initial_probe_pass() {
        use wiremock::matchers::{body_partial_json, header};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": "sensenova-retry-model"}]
            })))
            .mount(&server)
            .await;
        // 裸 /v1/messages 的 GET 404 后，空 body POST 用 x-api-key 复核端点存在。
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("x-api-key", "test-key"))
            .respond_with(ResponseTemplate::new(401))
            .expect(2)
            .mount(&server)
            .await;
        // 首轮三次 Bearer 探测都遇到 429；恢复轮次才返回成功。
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("authorization", "Bearer test-key"))
            .and(body_partial_json(serde_json::json!({
                "model": "sensenova-retry-model"
            })))
            .respond_with(ResponseTemplate::new(429))
            .up_to_n_times(3)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("authorization", "Bearer test-key"))
            .and(body_partial_json(serde_json::json!({
                "model": "sensenova-retry-model"
            })))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"type": "message", "content": []})),
            )
            .mount(&server)
            .await;

        let client = DiscoveryClient::new(Resolver::from_builtin().expect("种子")).expect("客户端");
        let report = client
            .discover("sensenova", &server.uri(), Some("test-key"))
            .await;

        assert!(
            report
                .native_protocols
                .get("sensenova-retry-model")
                .is_some_and(|p| p.contains(&WireProtocol::AnthropicMessages)),
            "初轮 429 后应通过恢复轮次识别 Messages: {:?}",
            report.native_protocols
        );
    }

    #[test]
    fn native_probe_cache_is_scoped_to_provider_endpoint_model_and_key() {
        let provider_id = "cache-test-provider";
        let messages_url = "https://cache-test.example/v1/messages";
        let model_id = "cache-test-model";
        let key = "cache-test-key";

        forget_native_probe(provider_id, messages_url, model_id, key);
        assert_eq!(
            cached_native_probe(provider_id, messages_url, model_id, key),
            None
        );

        remember_native_probe(provider_id, messages_url, model_id, key, AuthScheme::Bearer);
        assert_eq!(
            cached_native_probe(provider_id, messages_url, model_id, key),
            Some(AuthScheme::Bearer)
        );
        assert_eq!(
            cached_native_probe(provider_id, messages_url, model_id, "another-key"),
            None,
            "不同凭证不能共享原生能力结论"
        );

        forget_native_probe(provider_id, messages_url, model_id, key);
        assert_eq!(
            cached_native_probe(provider_id, messages_url, model_id, key),
            None
        );
    }

    /// Bearer 回退后重试时应继续使用 Bearer，不应再次发送已知无效的 x-api-key 请求。
    #[tokio::test]
    async fn model_probe_preserves_bearer_auth_across_retries() {
        use wiremock::matchers::header;

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("x-api-key", "test-key"))
            .respond_with(ResponseTemplate::new(401))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("authorization", "Bearer test-key"))
            .respond_with(ResponseTemplate::new(429))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("authorization", "Bearer test-key"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"type": "message", "content": []})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let prober = EndpointProber::new().expect("探测客户端");
        let result = prober
            .probe_model_anthropic(
                &format!("{}/v1/messages", server.uri()),
                "sensenova-test-model",
                "test-key",
            )
            .await;

        assert_eq!(
            result,
            (ProbeVerdict::Supported, AuthScheme::Bearer),
            "Bearer 回退后应沿用 Bearer 重试"
        );
        server.verify().await;
    }

    /// 冻 MiMo 真值表：`/v1`=Chat 活（拉到模型库）+ `/anthropic`=Anthropic 活；Responses/Embeddings/Gemini 缺失。
    /// 这是用户原例的端到端回归：输入一个 base_url → 探出双端点 → 拉模型库 → 出路由表草稿。
    #[tokio::test]
    async fn mimo_dual_endpoint_truth_table() {
        let server = MockServer::start().await;
        // /v1/models：Chat 存活信号 + 模型库。
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": "mimo-v2.5"}, {"id": "mimo-vl-7b"}]
            })))
            .mount(&server)
            .await;
        // /anthropic/v1/messages 是 POST 端点；GET 命中路由返回 405（≠404）= 存活。
        Mock::given(method("GET"))
            .and(path("/anthropic/v1/messages"))
            .respond_with(ResponseTemplate::new(405))
            .mount(&server)
            .await;
        // 未 mount 的路径（/v1/responses、/v1/embeddings、/v1beta/models）→ wiremock 默认 404 = 缺失。

        let client =
            DiscoveryClient::new(Resolver::from_builtin().expect("内置种子")).expect("探测客户端");
        let report = client
            .discover("xiaomi-token-plan-sgp", &server.uri(), Some("test-key"))
            .await;

        assert!(
            report.live_protocols.contains(&WireProtocol::Chat),
            "应探出 Chat: {:?}",
            report.live_protocols
        );
        assert!(
            report
                .live_protocols
                .contains(&WireProtocol::AnthropicMessages),
            "应探出 Anthropic（/anthropic 405）: {:?}",
            report.live_protocols
        );
        assert!(
            !report.live_protocols.contains(&WireProtocol::Responses),
            "Responses 404 不应判存活"
        );
        assert!(
            !report.live_protocols.contains(&WireProtocol::Embeddings),
            "Embeddings 404 不应判存活"
        );
        assert!(
            !report.live_protocols.contains(&WireProtocol::Gemini),
            "Gemini 404 不应判存活"
        );

        // 模型库已从 /v1/models 拉到并经 resolver 出草稿。
        let ids: Vec<&str> = report.models.iter().map(|m| m.model_id.as_str()).collect();
        assert!(ids.contains(&"mimo-v2.5"), "应拉到 mimo-v2.5: {ids:?}");
        assert!(ids.contains(&"mimo-vl-7b"), "应拉到 mimo-vl-7b: {ids:?}");

        // 端点表落了 Chat 的可用 base = root + /v1，且来源标 Probe。
        let chat = report
            .endpoints
            .iter()
            .find(|e| e.protocol == WireProtocol::Chat)
            .expect("应有 Chat 端点条目");
        assert!(
            chat.base_url.ends_with("/v1"),
            "Chat base_url 应以 /v1 收尾: {}",
            chat.base_url
        );
        assert_eq!(chat.alive, Some(true));
        assert_eq!(chat.source, Provenance::Probe);
        assert_eq!(chat.auth_scheme, AuthScheme::Bearer);
    }

    /// 审计 R10/F31 配套：探测**绝不跟随重定向**——SSRF 校验只看原始 host，跟随 302 可被引到
    /// 内网/元数据（预检查 TOCTOU）。302 本身按「路由存在」判活（真值表 3xx=Some(true)），
    /// 但 Location 目标必须零请求。
    #[tokio::test]
    async fn probe_does_not_follow_redirects() {
        let lure = MockServer::start().await; // 模拟「重定向去处」（真实攻击=内网/元数据）
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0) // 核心断言：探测器绝不向 Location 目标发请求（drop 时校验）
            .mount(&lure)
            .await;

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/v1/models", lure.uri()).as_str()),
            )
            .mount(&server)
            .await;

        let prober = EndpointProber::new().expect("探测客户端");
        let probes = prober.probe(&server.uri(), None).await;
        let chat = probes
            .iter()
            .find(|p| p.protocol == WireProtocol::Chat)
            .expect("应有 Chat 探测条目");
        assert_eq!(chat.alive, Some(true), "302=路由存在,仍判活");
        assert_eq!(chat.status, Some(302), "应回报 302 本身,而非跟随后的终态");
        lure.verify().await; // 显式校验 0 请求
    }

    /// fail-open：根本连不通的 base → 所有探测 `alive=None`（不决断），不 panic、不阻断、不臆造存活。
    #[tokio::test]
    async fn unreachable_base_is_fail_open() {
        let client =
            DiscoveryClient::new(Resolver::from_builtin().expect("内置种子")).expect("探测客户端");
        // 127.0.0.1:1 几乎必然连接被拒（ECONNREFUSED 即时返回，不等超时）。
        let report = client.discover("ghost", "http://127.0.0.1:1", None).await;
        assert!(report.live_protocols.is_empty(), "连不通不应判任何协议存活");
        assert!(
            report.endpoints.iter().all(|e| e.alive != Some(true)),
            "全端点应非存活（None 或 Some(false)）"
        );
        assert!(report.models.is_empty(), "拉不到模型库");
    }

    /// 精化-2：Anthropic **裸 `/v1/messages` 布局**（无 `/anthropic` 前缀）也应探出 AnthropicMessages 活。
    /// 冻一个 provider：`/v1/messages` 405（POST 端点存活）、`/anthropic` 缺失（404）→ 仍判 Anthropic 活。
    #[tokio::test]
    async fn anthropic_bare_v1_messages_layout_detected() {
        let server = MockServer::start().await;
        // 裸 /v1/messages：GET 命中 POST 路由 405（≠404）= 存活。
        Mock::given(method("GET"))
            .and(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(405))
            .mount(&server)
            .await;
        // /v1/models 空库（证明 Anthropic 判活不依赖模型库）。/anthropic/* 未 mount → 404 缺失。
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": []})))
            .mount(&server)
            .await;

        let client =
            DiscoveryClient::new(Resolver::from_builtin().expect("内置种子")).expect("探测客户端");
        let report = client.discover("ghost", &server.uri(), None).await;

        assert!(
            report
                .live_protocols
                .contains(&WireProtocol::AnthropicMessages),
            "裸 /v1/messages 布局应探出 Anthropic 活: {:?}",
            report.live_protocols
        );
        // 端点表应含一条 base 收尾 `/v1` 的 Anthropic 活候选（区别于 `/anthropic` 候选）。
        assert!(
            report
                .endpoints
                .iter()
                .any(|e| e.protocol == WireProtocol::AnthropicMessages
                    && e.base_url.ends_with("/v1")
                    && e.alive == Some(true)),
            "应有 base 收尾 /v1 的 Anthropic 活端点: {:?}",
            report.endpoints
        );
    }

    /// 精化-3：上游 **5xx 瞬时网关错误** 不应判端点存活（区别于 4xx「端点存在」）。
    /// 冻一个 provider：`/v1/responses` 502（POST-only 端点的瞬时抽风）→ `alive==None`、不入 live_protocols；
    /// 对照 `/anthropic/v1/messages` 405（方法不符=端点存在）仍判活、`/v1/models` 200 Chat 仍判活。
    /// 复现用户原例（mimimax.cn 502↔404 闪烁）的回归闸：5xx 时为不决断，不再误判为支持。
    #[tokio::test]
    async fn transient_5xx_is_undecided_not_live() {
        let server = MockServer::start().await;
        // Chat 活 + 空模型库（证明正常 2xx 路径不受影响）。
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": []})))
            .mount(&server)
            .await;
        // /v1/responses 上游抽风 502（POST-only 端点的瞬时网关错误）→ 不应判活。
        Mock::given(method("GET"))
            .and(path("/v1/responses"))
            .respond_with(ResponseTemplate::new(502))
            .mount(&server)
            .await;
        // /anthropic/v1/messages 405（方法不符，端点存在）→ 仍应判活（4xx-非404）。
        Mock::given(method("GET"))
            .and(path("/anthropic/v1/messages"))
            .respond_with(ResponseTemplate::new(405))
            .mount(&server)
            .await;
        // 未 mount 的路径（/v1/embeddings、/v1/messages、/v1beta/models、/anthropic/v1/models）→ 404 缺失。

        let client =
            DiscoveryClient::new(Resolver::from_builtin().expect("内置种子")).expect("探测客户端");
        let report = client.discover("ghost", &server.uri(), None).await;

        // Responses 端点：502 → alive==None（不决断），状态仍记 502，不入 live_protocols。
        let responses_ep = report
            .endpoints
            .iter()
            .find(|e| e.protocol == WireProtocol::Responses)
            .expect("应有 Responses 端点条目");
        assert_eq!(
            responses_ep.alive, None,
            "5xx 应判不决断 None，而非 Some(true): {responses_ep:?}"
        );
        assert_eq!(responses_ep.status, Some(502), "状态码仍应记录为 502");
        assert!(
            !report.live_protocols.contains(&WireProtocol::Responses),
            "5xx 瞬时错误不应使 Responses 进入 live_protocols: {:?}",
            report.live_protocols
        );

        // 对照：405 的 Anthropic 与 200 的 Chat 仍判活（4xx/2xx 不受本次改动影响）。
        assert!(
            report
                .live_protocols
                .contains(&WireProtocol::AnthropicMessages),
            "405 端点（方法不符=存在）仍应判活: {:?}",
            report.live_protocols
        );
        assert!(
            report.live_protocols.contains(&WireProtocol::Chat),
            "200 /v1/models 的 Chat 仍应判活: {:?}",
            report.live_protocols
        );
    }

    /// 精化-4：OpenAI 兼容 API **命名空间在前缀下**的厂商（DashScope `/compatible-mode/v1`、Groq `/openai/v1`）
    /// 也应探出 Chat 活 + 从前缀端点拉到模型库。冻 DashScope 同款真值表：`/compatible-mode/v1/models` 200
    /// （活 + 模型库），裸 `/v1/models` 404（根下无）——证明不靠裸 `/v1`，而是显式前缀候选探到。
    #[tokio::test]
    async fn prefixed_compat_layout_discovered() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/compatible-mode/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": "qwen-max"}, {"id": "qwen-plus"}]
            })))
            .mount(&server)
            .await;
        // 裸 /v1/models 未 mount → 404（根下无），证明发现不依赖裸 /v1。

        let client =
            DiscoveryClient::new(Resolver::from_builtin().expect("内置种子")).expect("探测客户端");
        let report = client.discover("alibaba", &server.uri(), None).await;

        assert!(
            report.live_protocols.contains(&WireProtocol::Chat),
            "compatible-mode 布局应探出 Chat 活: {:?}",
            report.live_protocols
        );
        let ids: Vec<&str> = report.models.iter().map(|m| m.model_id.as_str()).collect();
        assert!(
            ids.contains(&"qwen-max") && ids.contains(&"qwen-plus"),
            "应从 /compatible-mode/v1/models 拉到模型: {ids:?}"
        );
        // 活 Chat 端点 base 应落在 /compatible-mode/v1（供编译器取作正确 api_base）。
        let chat = report
            .endpoints
            .iter()
            .find(|e| e.protocol == WireProtocol::Chat && e.alive == Some(true))
            .expect("应有活 Chat 端点");
        assert!(
            chat.base_url.ends_with("/compatible-mode/v1"),
            "活 Chat base 应落 /compatible-mode/v1: {}",
            chat.base_url
        );
    }

    /// 精化-5（codex 复核 PR #24）：discover 须**逐 Chat 模型记来源端点 base**——多活 Chat 布局
    /// （`/v1` 列 alpha、`/openai/v1` 列 beta）时，`chat_model_bases` 应分别落各自前缀，
    /// 供编译器逐模型取正确 api_base（否则只在前缀端点的 beta 会被错配成 `/v1`）。
    #[tokio::test]
    async fn discover_records_per_chat_endpoint_model_base() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"data": [{"id": "alpha"}]})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/openai/v1/models"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"data": [{"id": "beta"}]})),
            )
            .mount(&server)
            .await;
        // 其余路径未 mount → 404。

        let client =
            DiscoveryClient::new(Resolver::from_builtin().expect("内置种子")).expect("探测客户端");
        let report = client.discover("multi", &server.uri(), None).await;

        let base_of = |id: &str| report.chat_model_bases.get(id).cloned();
        // alpha 来自 /v1（注意排除 /openai/v1 也 ends_with "/v1"）。
        assert!(
            base_of("alpha").is_some_and(|b| b.ends_with("/v1") && !b.ends_with("/openai/v1")),
            "alpha 应记 /v1 来源端点 base: {:?}",
            base_of("alpha")
        );
        assert!(
            base_of("beta").is_some_and(|b| b.ends_with("/openai/v1")),
            "beta 应记 /openai/v1 来源端点 base（不被并成 /v1）: {:?}",
            base_of("beta")
        );
    }

    // ───────── 决策③：逐模型原生协议主动探测 ─────────

    #[test]
    fn anthropic_probe_verdict_by_status_and_body() {
        // 2xx（非 error 信封）→ Supported（唯一正信号）。
        assert_eq!(anthropic_probe_verdict(200, ""), ProbeVerdict::Supported);
        assert_eq!(
            anthropic_probe_verdict(200, r#"{"type":"message","content":[]}"#),
            ProbeVerdict::Supported
        );
        assert_eq!(anthropic_probe_verdict(201, "{}"), ProbeVerdict::Supported);
        // 2xx 但体是 error 信封（个别网关 200+error）→ Unsupported（不当成功）。
        assert_eq!(
            anthropic_probe_verdict(200, r#"{"type":"error","error":{"message":"x"}}"#),
            ProbeVerdict::Unsupported
        );
        // 所有 4xx → Unsupported（404/401/403/400/422；严格保守，绝不据"非模型错"猜成可用）。
        for s in [400u16, 401, 403, 404, 422] {
            assert_eq!(
                anthropic_probe_verdict(s, r#"{"error":{"message":"whatever"}}"#),
                ProbeVerdict::Unsupported,
                "{s} 应判 Unsupported（回落翻译=安全）"
            );
        }
        // 中文 / 非常规错误措辞也照样 Unsupported（不再靠脆弱启发式）——这正是 P1 修复的关键。
        assert_eq!(
            anthropic_probe_verdict(400, "该模型不支持 messages 协议"),
            ProbeVerdict::Unsupported
        );
        // 429 / 5xx → Undetermined（限流 / 瞬时网关错，不决断）。
        assert_eq!(anthropic_probe_verdict(429, ""), ProbeVerdict::Undetermined);
        assert_eq!(anthropic_probe_verdict(503, ""), ProbeVerdict::Undetermined);
        assert_eq!(anthropic_probe_verdict(502, ""), ProbeVerdict::Undetermined);
    }

    /// 决策③：discover 对每个发现的 model 主动探测 Anthropic 端点——200 的入 native 集、404 的不入。
    #[tokio::test]
    async fn discover_probes_models_for_native_anthropic() {
        use wiremock::matchers::{body_partial_json, header, method, path};
        let server = MockServer::start().await;
        // Chat 端点活 + 模型库（两个模型）。
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": "mimo-good"}, {"id": "mimo-bad"}]
            })))
            .mount(&server)
            .await;
        // Anthropic 端点活（GET messages → 405）。
        Mock::given(method("GET"))
            .and(path("/anthropic/v1/messages"))
            .respond_with(ResponseTemplate::new(405))
            .mount(&server)
            .await;
        // 逐模型 POST 探测：mimo-good → 200（可用，且校验带 x-api-key）、mimo-bad → 404（不存在）。
        Mock::given(method("POST"))
            .and(path("/anthropic/v1/messages"))
            .and(header("x-api-key", "test-key"))
            .and(body_partial_json(serde_json::json!({"model": "mimo-good"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "msg_1", "content": [{"type": "text", "text": "."}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/anthropic/v1/messages"))
            .and(body_partial_json(serde_json::json!({"model": "mimo-bad"})))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                "type": "error", "error": {"type": "not_found_error", "message": "model not found"}
            })))
            .mount(&server)
            .await;

        let client = DiscoveryClient::new(Resolver::from_builtin().expect("种子")).expect("客户端");
        let report = client
            .discover("xiaomi", &server.uri(), Some("test-key"))
            .await;

        assert!(
            report
                .native_protocols
                .get("mimo-good")
                .is_some_and(|s| s.contains(&WireProtocol::AnthropicMessages)),
            "mimo-good 应被探出 anthropic 原生: {:?}",
            report.native_protocols
        );
        assert!(
            !report.native_protocols.contains_key("mimo-bad"),
            "mimo-bad（404）不应入 native 集: {:?}",
            report.native_protocols
        );
    }

    /// 无 key → 根本不探（native 集空），即便 anthropic 端点活（探测需鉴权头，无 key 探不了）。
    #[tokio::test]
    async fn discover_without_key_skips_native_probe() {
        use wiremock::matchers::{method, path};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"data": [{"id": "m1"}]})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/anthropic/v1/messages"))
            .respond_with(ResponseTemplate::new(405))
            .mount(&server)
            .await;
        let client = DiscoveryClient::new(Resolver::from_builtin().unwrap()).unwrap();
        let report = client.discover("x", &server.uri(), None).await;
        assert!(
            report.native_protocols.is_empty(),
            "无 key 不应主动探测原生协议: {:?}",
            report.native_protocols
        );
    }

    /// 商汤形态全链（2026-08-04 实测复刻）：裸 `/v1/messages` 布局 + **GET 恒 404（POST-only 路由）** +
    /// **只认 `Authorization: Bearer`（x-api-key → 401）**。三个修复一次覆盖：
    /// ① 端点探活 GET 404 后 POST 复核判活；② 模型探针 x-api-key 401 → Bearer 重试；
    /// ③ 实测鉴权制式回写 report（`anthropic_auth_scheme`）与端点表行。
    #[tokio::test]
    async fn discover_sensenova_shape_bearer_only_post_only_messages() {
        use fflocore_types::AuthScheme;
        use wiremock::matchers::{body_partial_json, header, method, path};
        let server = MockServer::start().await;
        // Chat 端点活 + 模型库。
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": "sn-good"}, {"id": "sn-bad"}]
            })))
            .mount(&server)
            .await;
        // GET /v1/messages 未 mount → 404（商汤对 POST-only 路径的 GET 不回 405 直接 404）。
        // Bearer + 合法模型 → 200（Anthropic message 响应）。
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("authorization", "Bearer test-key"))
            .and(body_partial_json(serde_json::json!({"model": "sn-good"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "msg_1", "type": "message", "content": [{"type": "text", "text": "."}]
            })))
            .mount(&server)
            .await;
        // x-api-key（含探活空 body POST 与模型探针首次尝试）→ 401「Authorization Not Found」。
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("x-api-key", "test-key"))
            .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
                "error": {"code": 16, "message": "Authorization Not Found"}
            })))
            .mount(&server)
            .await;
        // sn-bad 的 Bearer 重试未 mount → 404 → Unsupported（不入 native 集）。

        let client = DiscoveryClient::new(Resolver::from_builtin().expect("种子")).expect("客户端");
        let report = client
            .discover("sensenova", &server.uri(), Some("test-key"))
            .await;

        // ① 裸 /v1 anthropic 端点：GET 404 但 POST 复核 401 → 判活；/anthropic 前缀布局全 404 → 判死。
        let bare = report
            .endpoints
            .iter()
            .find(|e| e.protocol == WireProtocol::AnthropicMessages && e.base_url.ends_with("/v1"))
            .expect("裸 /v1 anthropic 端点行");
        assert_eq!(bare.alive, Some(true), "POST 复核应判活: {}", bare.evidence);
        let prefixed = report
            .endpoints
            .iter()
            .find(|e| {
                e.protocol == WireProtocol::AnthropicMessages && e.base_url.ends_with("/anthropic")
            })
            .expect("/anthropic 前缀端点行");
        assert_eq!(prefixed.alive, Some(false), "前缀布局确实缺失应判死");
        // ② 双鉴权：sn-good 经 Bearer 重试探通入 native 集；sn-bad（Bearer 下 404）不入。
        assert!(
            report
                .native_protocols
                .get("sn-good")
                .is_some_and(|s| s.contains(&WireProtocol::AnthropicMessages)),
            "sn-good 应经 Bearer 重试探出原生: {:?}",
            report.native_protocols
        );
        assert!(!report.native_protocols.contains_key("sn-bad"));
        // ③ 实测制式回写：report 级 + 端点表行都应标 Bearer（UI/编译器同一份事实）。
        assert_eq!(report.anthropic_auth_scheme, Some(AuthScheme::Bearer));
        assert_eq!(
            bare.auth_scheme,
            AuthScheme::Bearer,
            "端点行制式应被实测覆写"
        );
    }
}
