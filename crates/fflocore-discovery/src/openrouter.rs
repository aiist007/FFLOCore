//! OpenRouter `/api/v1/models` 在线兜底目录（免鉴权、只读、免费）——D 线精化-2。
//!
//! 研究结论（已对抗式验证）：国产原始 `/v1/models` 不保证返回能力字段，但 **OpenRouter 的归一化目录可靠**。
//! 故种子（models.dev）**miss** 时，用 OpenRouter 补能力旗标（vision/tools/reasoning/context/limit），
//! 排在名字启发式**之上**、vendored 种子**之下**（[`crate::protocol::Provenance::OpenRouter`]）。
//!
//! **fail-open 纪律**：拉取失败 / 超时 / 解析异常 → **空目录**（等同未启用，回退原有名字启发式），绝不阻断发现。
//! **不计费**：单次免鉴权 GET 拉全量目录（非逐模型 chat 探测，守研究硬约束）。
//! **tolerant 解析**：字段缺失 / 类型异常逐条跳过，不因个别脏条目失败整体。

use std::collections::BTreeMap;

use serde_json::Value;

/// OpenRouter 官方目录端点（免鉴权 GET）。
const DEFAULT_URL: &str = "https://openrouter.ai/api/v1/models";

/// 2xx 目录响应体的最大读取量（审计 run-1，对偶 genmedia F-12 纪律）：真实目录 ~个位 MiB，
/// 32 MiB 留足余量。此前 `resp.json::<Value>()` 无上限——客户端只有 8s 超时这个时间 bound，
/// 半可信/被劫持的固定端点可在窗口内灌爆网关堆。超限按拉取失败处理（fail-open 空目录）。
const MAX_CATALOG_BODY_BYTES: usize = 32 * 1024 * 1024;

/// 一个模型的 OpenRouter 能力旗标（裸名索引；字段对齐 [`crate::protocol::Capability`]）。
///
/// `reasoning_flag` 仅表「是否 reasoning 模型」，**载体 kind**（Plaintext/Signed/…）仍由 resolver 按 provider 协议族 +
/// 名字定（与 models.dev 种子的 `reasoning_flag` 同款处理，保持判定一致）。
///
/// 价格字段：**USD 每百万 token**（OpenRouter 原始 `pricing` 是 per-token，此处已 ×1e6，对齐 litellm 归一口径）。
/// 仅供「缺价扫描建议」参考——OpenRouter 是归一目录、**非原厂官网刊例价**，绝不自动进计费。
/// 注：含 f64 故**不**派生 `Eq`（f64 不满足全序等价）。
#[derive(Debug, Clone, PartialEq)]
pub struct OpenRouterCaps {
    pub tools: bool,
    pub vision: bool,
    pub reasoning_flag: bool,
    pub context_window: Option<u32>,
    pub max_output: Option<u32>,
    pub modalities_in: Vec<String>,
    pub modalities_out: Vec<String>,
    /// 输入价（USD / 1M token）← `pricing.prompt`。
    pub price_input: Option<f64>,
    /// 输出价（USD / 1M token）← `pricing.completion`。
    pub price_output: Option<f64>,
    /// 缓存读价（USD / 1M token）← `pricing.input_cache_read`。
    pub price_cache_read: Option<f64>,
    /// 缓存写价（USD / 1M token）← `pricing.input_cache_write`。
    pub price_cache_write: Option<f64>,
}

/// OpenRouter 在线目录（裸模型名 → 能力）。空 = 未拉 / 拉取失败（fail-open）。
#[derive(Debug, Clone, Default)]
pub struct OpenRouterCatalog {
    caps: BTreeMap<String, OpenRouterCaps>,
}

impl OpenRouterCatalog {
    /// 拉取官方 OpenRouter 目录（免鉴权）。任何失败（网络/超时/非 2xx/解析）→ 空目录（fail-open）。
    pub async fn fetch(client: &reqwest::Client) -> Self {
        Self::fetch_from(client, DEFAULT_URL).await
    }

    /// 从指定 URL 拉取（测试指向 wiremock；生产走 [`fetch`](Self::fetch)）。失败 → 空目录。
    pub async fn fetch_from(client: &reqwest::Client, url: &str) -> Self {
        match client.get(url).send().await {
            Ok(resp) if resp.status().is_success() => {
                // 有界读取（审计 run-1）：Content-Length 预检 + 流式累计硬帽，超限走既有 fail-open。
                if let Some(len) = resp.content_length()
                    && len > MAX_CATALOG_BODY_BYTES as u64
                {
                    return Self::default();
                }
                let mut body: Vec<u8> = Vec::with_capacity(1024 * 1024);
                let mut resp = resp;
                loop {
                    let remaining = MAX_CATALOG_BODY_BYTES.saturating_sub(body.len());
                    if remaining == 0 {
                        return Self::default(); // 超限 = 拉取失败（fail-open，不部分解析）
                    }
                    match resp.chunk().await {
                        Ok(Some(chunk)) => {
                            let take = remaining.min(chunk.len());
                            body.extend_from_slice(&chunk[..take]);
                            if take < chunk.len() {
                                break; // 已达硬帽，余量丢弃
                            }
                        }
                        Ok(None) => break,
                        Err(_) => return Self::default(),
                    }
                }
                match serde_json::from_slice::<Value>(&body) {
                    Ok(v) => Self::from_value(&v),
                    Err(_) => Self::default(),
                }
            }
            // 非 2xx / 网络错 / 超时：fail-open。
            _ => Self::default(),
        }
    }

    /// 从已取回的 `/api/v1/models` JSON body 构造目录（供测试 / D4 从缓存 blob 离线重建）。
    /// 形如 `{ "data": [ { id, context_length, architecture{input_modalities,…}, supported_parameters, top_provider{…} } ] }`。
    pub fn from_value(v: &Value) -> Self {
        let Some(arr) = v.get("data").and_then(Value::as_array) else {
            return Self::default();
        };
        let mut caps = BTreeMap::new();
        for m in arr {
            let Some(id) = m.get("id").and_then(Value::as_str) else {
                continue; // 无 id 无法索引，跳过。
            };
            let arch = m.get("architecture");
            let modalities_in = string_vec(arch.and_then(|a| a.get("input_modalities")));
            let modalities_out = string_vec(arch.and_then(|a| a.get("output_modalities")));
            let supported = m.get("supported_parameters");
            let pricing = m.get("pricing");
            let entry = OpenRouterCaps {
                // tools / function calling：supported_parameters 含 "tools"。
                tools: arr_contains(supported, "tools"),
                // 视觉：输入模态含 image。
                vision: modalities_in.iter().any(|s| s == "image"),
                // reasoning：supported_parameters 含 "reasoning"（部分模型用 "include_reasoning"）。
                reasoning_flag: arr_contains(supported, "reasoning")
                    || arr_contains(supported, "include_reasoning"),
                // 上下文窗口：顶层 context_length 优先，回退 top_provider.context_length。
                context_window: u32_field(m.get("context_length")).or_else(|| {
                    u32_field(
                        m.get("top_provider")
                            .and_then(|tp| tp.get("context_length")),
                    )
                }),
                max_output: u32_field(
                    m.get("top_provider")
                        .and_then(|tp| tp.get("max_completion_tokens")),
                ),
                modalities_in,
                modalities_out,
                // 价（per-token USD → 每百万）：0 值保真（free 路由 / 未定价由调用方判，解析层不过滤）。
                price_input: usd_per_million(pricing.and_then(|p| p.get("prompt"))),
                price_output: usd_per_million(pricing.and_then(|p| p.get("completion"))),
                price_cache_read: usd_per_million(pricing.and_then(|p| p.get("input_cache_read"))),
                price_cache_write: usd_per_million(
                    pricing.and_then(|p| p.get("input_cache_write")),
                ),
            };
            caps.insert(bare_name(id), entry);
        }
        Self { caps }
    }

    /// 查某模型的 OpenRouter 能力（裸名、大小写不敏感；OpenRouter id 形如 `vendor/model`）。
    pub fn caps_for(&self, model_id: &str) -> Option<&OpenRouterCaps> {
        self.caps.get(&bare_name(model_id))
    }

    pub fn len(&self) -> usize {
        self.caps.len()
    }

    pub fn is_empty(&self) -> bool {
        self.caps.is_empty()
    }
}

/// 去 `vendor/` 前缀（OpenRouter id 形如 `anthropic/claude-...`）并小写化（与 litellm `bare_name` 同款）。
fn bare_name(name: &str) -> String {
    name.rsplit('/').next().unwrap_or(name).to_ascii_lowercase()
}

/// JSON 数组 → `Vec<String>`（仅取字符串元素；非数组 → 空）。
fn string_vec(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// JSON 字符串数组是否含某值。
fn arr_contains(v: Option<&Value>, needle: &str) -> bool {
    v.and_then(Value::as_array)
        .is_some_and(|a| a.iter().any(|x| x.as_str() == Some(needle)))
}

/// JSON 数值 → `u32`（越界 / 非整 → None，不臆造）。
fn u32_field(v: Option<&Value>) -> Option<u32> {
    v.and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
}

/// OpenRouter pricing 字段（per-token USD，官方给字符串如 "0.000003"，tolerant 兼容裸数字）→ 每百万 token。
/// 非有限 / 负值 → None（不臆造）；×1e6 后按 1e-6 精度取整，消浮点噪音（2e-7×1e6 → 0.2 而非 0.200000…4）。
fn usd_per_million(v: Option<&Value>) -> Option<f64> {
    let per_token = v.and_then(|x| {
        x.as_str()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .or_else(|| x.as_f64())
    })?;
    if !per_token.is_finite() || per_token < 0.0 {
        return None;
    }
    let per_million = (per_token * 1_000_000.0 * 1e6).round() / 1e6;
    // ×1e12 中间量可溢出成 inf(如 "1e300")——serde 会把 inf 序列化成 null 污染 TS number,乘后再守一道。
    per_million.is_finite().then_some(per_million)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 真实 schema（取自实测 openrouter.ai/api/v1/models 一条 Claude 条目）解析正确。
    #[test]
    fn parses_real_schema_shape() {
        let v = serde_json::json!({
            "data": [{
                "id": "anthropic/claude-opus-4.8-fast",
                "context_length": 1000000,
                "architecture": {
                    "modality": "text+image+file->text",
                    "input_modalities": ["text", "image", "file"],
                    "output_modalities": ["text"]
                },
                "top_provider": {"context_length": 1000000, "max_completion_tokens": 128000},
                "supported_parameters": ["reasoning", "tools", "max_tokens", "stop"],
                "pricing": {
                    "prompt": "0.000003",
                    "completion": "0.000015",
                    "input_cache_read": "0.0000003"
                }
            }]
        });
        let cat = OpenRouterCatalog::from_value(&v);
        let c = cat
            .caps_for("claude-opus-4.8-fast")
            .expect("应按裸名索引到");
        assert!(c.tools, "supported_parameters 含 tools");
        assert!(c.vision, "input_modalities 含 image → vision");
        assert!(c.reasoning_flag, "supported_parameters 含 reasoning");
        assert_eq!(c.context_window, Some(1_000_000));
        assert_eq!(c.max_output, Some(128_000));
        assert!(c.modalities_in.iter().any(|s| s == "file"));
        // pricing 是 per-token 字符串 → 每百万 token（×1e6，精度噪音已消）。
        assert_eq!(c.price_input, Some(3.0), "prompt 0.000003/token → $3/1M");
        assert_eq!(
            c.price_output,
            Some(15.0),
            "completion 0.000015/token → $15/1M"
        );
        assert_eq!(
            c.price_cache_read,
            Some(0.3),
            "input_cache_read 0.0000003/token → $0.3/1M"
        );
        assert_eq!(
            c.price_cache_write, None,
            "无 input_cache_write → None，不臆造"
        );
    }

    /// pricing tolerant：脏字符串 / 负值 / 缺 pricing → None（不臆造）；JSON 裸数字也能解析。
    #[test]
    fn pricing_tolerant_and_rejects_dirty_values() {
        let v = serde_json::json!({
            "data": [
                {"id": "x/dirty", "pricing": {"prompt": "abc", "completion": "-1"}},
                {"id": "x/no-pricing"},
                {"id": "x/bare-number", "pricing": {"prompt": 2e-7, "completion": -1}},
                {"id": "x/huge", "pricing": {"prompt": "1e300"}}
            ]
        });
        let cat = OpenRouterCatalog::from_value(&v);
        let dirty = cat.caps_for("dirty").expect("脏价条目仍应入目录");
        assert_eq!(dirty.price_input, None, "非数字串 abc → None");
        assert_eq!(dirty.price_output, None, "负值 -1 → None，不臆造负价");
        let none = cat
            .caps_for("no-pricing")
            .expect("无 pricing 条目仍应入目录");
        assert_eq!(none.price_input, None);
        assert_eq!(none.price_output, None);
        let bare = cat.caps_for("bare-number").expect("裸数字条目应入目录");
        assert_eq!(
            bare.price_input,
            Some(0.2),
            "JSON 裸数字 2e-7/token → $0.2/1M"
        );
        assert_eq!(bare.price_output, None, "裸数字负值 → None");
        let huge = cat.caps_for("huge").expect("天文数字条目仍应入目录");
        assert_eq!(
            huge.price_input, None,
            "×1e12 中间量溢出成 inf → None,不产出非有限价"
        );
    }

    /// 大小写 + vendor 前缀归一：`OpenAI/GPT-4o` 与查询 `gpt-4o` 命中同一条。
    #[test]
    fn bare_name_normalizes_vendor_and_case() {
        assert_eq!(bare_name("anthropic/Claude-3"), "claude-3");
        assert_eq!(bare_name("gpt-4o"), "gpt-4o");
        let v = serde_json::json!({"data": [{"id": "OpenAI/GPT-4o", "supported_parameters": ["tools"]}]});
        assert!(
            OpenRouterCatalog::from_value(&v)
                .caps_for("gpt-4o")
                .is_some()
        );
    }

    /// 非 reasoning / 无 image：旗标应为 false（不臆造）。
    #[test]
    fn flags_default_false_when_absent() {
        let v = serde_json::json!({
            "data": [{"id": "x/plain-model", "architecture": {"input_modalities": ["text"]}, "supported_parameters": ["max_tokens"]}]
        });
        let c = OpenRouterCatalog::from_value(&v)
            .caps_for("plain-model")
            .unwrap()
            .clone();
        assert!(!c.tools);
        assert!(!c.vision);
        assert!(!c.reasoning_flag);
        assert_eq!(c.context_window, None);
        assert_eq!(c.price_input, None, "无 pricing → 四价字段全 None");
        assert_eq!(c.price_output, None);
        assert_eq!(c.price_cache_read, None);
        assert_eq!(c.price_cache_write, None);
    }

    /// tolerant：缺 data / 脏结构 → 空目录（不 panic）。
    #[test]
    fn missing_data_yields_empty() {
        assert!(OpenRouterCatalog::from_value(&serde_json::json!({"junk": 1})).is_empty());
        assert!(OpenRouterCatalog::from_value(&serde_json::json!([])).is_empty());
    }

    /// fetch fail-open：非 2xx → 空目录。
    #[tokio::test]
    async fn fetch_non_2xx_is_empty() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let client = reqwest::Client::new();
        let cat = OpenRouterCatalog::fetch_from(&client, &server.uri()).await;
        assert!(cat.is_empty(), "5xx 应 fail-open 成空目录");
    }

    /// fetch 成功：解析进目录。
    #[tokio::test]
    async fn fetch_success_parses_catalog() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": "vendor/cool-model", "supported_parameters": ["tools", "reasoning"],
                          "architecture": {"input_modalities": ["text", "image"]}}]
            })))
            .mount(&server)
            .await;
        let client = reqwest::Client::new();
        let cat = OpenRouterCatalog::fetch_from(&client, &server.uri()).await;
        let c = cat.caps_for("cool-model").expect("应拉到并解析");
        assert!(c.tools && c.vision && c.reasoning_flag);
    }
}
