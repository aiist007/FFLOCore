//! 语义降本路由（L3.2）：进程内 embedding 路由——类别质心 + 余弦 + 阈值。
//!
//! port semantic-router（Aurelio，MIT）算法的 clean-room Rust 实现：加载期把每类别的示例语句
//! embed → 归一化均值 = 质心；请求期把 query embed → 与各质心点积（= 余弦）取最大类别，≥阈值则路由。
//!
//! **kernel-free**：`Embedder` 经 trait → 配置的 OpenAI 兼容 `/v1/embeddings`（不走 kernel，守零-TZ）。
//! **回落哲学（D4）**：embedder 失败 / 无 query / 低于阈值由 [`crate::CompositeRouter`] 收束成回落入口
//! model（本模块只产「向量 / 分类结果」，不决定回落——回落在 composite）。
//!
//! 设计见 spec §6（语义降本）/§8（embed 指标）/§12（依赖纪律）/ ADR 0007。

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use sha2::{Digest, Sha256};

use crate::CostTier;

/// embedding 获取失败（**绝不冒泡到请求**——[`crate::CompositeRouter`] 据此回落，D4）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmbedError {
    /// 传输层错（超时 / 连接失败）；串已 `.without_url()` 脱去潜在密钥。
    Transport(String),
    /// HTTP 非 2xx（body 来自服务端、无凭证）。
    Http(String),
    /// 响应反序列化失败（坏 JSON / 缺字段）。
    Decode(String),
    /// 服务端返回空 `data` / 空向量。
    Empty,
}

impl fmt::Display for EmbedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EmbedError::Transport(e) => write!(f, "embed transport: {e}"),
            EmbedError::Http(e) => write!(f, "embed http: {e}"),
            EmbedError::Decode(e) => write!(f, "embed decode: {e}"),
            EmbedError::Empty => write!(f, "embed empty"),
        }
    }
}

impl std::error::Error for EmbedError {}

/// 把文本映射为向量（路由基础设施，非用户 relay；不走 kernel 边界，守 crate kernel-free）。
///
/// 默认实现 [`OpenAiEmbedder`]；[`CachingEmbedder`] 装饰任意实现做 content-hash 缓存。测试注入 mock。
#[async_trait]
pub trait Embedder: Send + Sync {
    /// 取 `text` 的 embedding 向量；失败返 [`EmbedError`]（调用方据 D4 回落、不冒泡）。
    async fn embed(&self, text: &str) -> Result<Vec<f32>, EmbedError>;
}

/// 一个语义类别：示例语句加载期 embed → 质心（**已归一化**），请求期 query 向量与之点积 = 余弦。
#[derive(Debug, Clone, PartialEq)]
pub struct SemanticCategory {
    /// 命中标签（可观测；config 定义、基数有界）。
    pub name: String,
    /// 匹配此类别 → 路由到此 model。
    pub target_model: String,
    /// 成本档（ROI 观测：reroute to_tier）。
    pub tier: CostTier,
    /// 示例语句 embedding 的归一化均值（加载期算，见 [`centroid_of`]）。
    pub centroid: Vec<f32>,
}

/// 语义路由策略：类别集 + 最小余弦阈值（低于 → 回落、不强路由）。
#[derive(Debug, Clone, PartialEq)]
pub struct SemanticPolicy {
    pub categories: Vec<SemanticCategory>,
    /// 最小余弦（gateway 校验 `0 < threshold <= 1`，spec §6.2）。
    pub score_threshold: f32,
}

/// 向量 L2 归一化；**零向量保护**：norm==0 → 原样返回（不除零 NaN）。
pub(crate) fn normalize(v: &[f32]) -> Vec<f32> {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        v.iter().map(|x| x / norm).collect()
    } else {
        v.to_vec()
    }
}

/// 余弦相似度 = 点积（调用方传归一化向量时即余弦）。**维度不等 → 0**（混用不同 embedder model 的
/// 坏配置不致越界 panic、视作不匹配）。
pub(crate) fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() {
        return 0.0;
    }
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// 由各示例语句的 embedding 计算质心 = **逐条归一化 → 求均值 → 再归一化**（port semantic-router）。
/// 空集 → 空向量（调用方 fail-fast 保证 utterances 非空，此处仅防御）。
///
/// `pub`：gateway `build_composite_router` boot 期据此把 embed 的示例语句聚成质心（跨 crate 调用）。
pub fn centroid_of(utterance_vecs: &[Vec<f32>]) -> Vec<f32> {
    if utterance_vecs.is_empty() {
        return Vec::new();
    }
    let dim = utterance_vecs[0].len();
    let mut acc = vec![0.0f32; dim];
    for v in utterance_vecs {
        let nv = normalize(v);
        for (a, x) in acc.iter_mut().zip(nv.iter()) {
            *a += x;
        }
    }
    let n = utterance_vecs.len() as f32;
    for a in acc.iter_mut() {
        *a /= n;
    }
    normalize(&acc)
}

/// 把 query 向量分类到最近质心：归一化 query → 各质心点积取最大；≥`threshold` 返回 `(类别,分数)`，
/// 否则 None（低于阈值 = 不强路由，回落）。平手取首个（稳定）。空类别集 → None。
pub(crate) fn classify<'a>(
    categories: &'a [SemanticCategory],
    query: &[f32],
    threshold: f32,
) -> Option<(&'a SemanticCategory, f32)> {
    let q = normalize(query);
    let mut best: Option<(&SemanticCategory, f32)> = None;
    for cat in categories {
        let score = cosine(&q, &cat.centroid);
        if best.is_none_or(|(_, b)| score > b) {
            best = Some((cat, score));
        }
    }
    best.filter(|(_, s)| *s >= threshold)
}

// ----------------------------------------------------------------------------
// OpenAiEmbedder：reqwest → OpenAI 兼容 /v1/embeddings（总超时 + sensitive key header）。
// ----------------------------------------------------------------------------

/// embedder 请求总超时（仿 retention CH `CH_REQUEST_TIMEOUT` 教训）：否则 reqwest 默认无总超时，
/// boot 期 embed 质心会挂启动、运行期 spawn 的 embed 无限堆积。超时 → `Transport` 错 → composite 回落。
const EMBED_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// embedder 入参字节上限（FINDING-20 纵深防御）：路由 query 原文直送外部 `/v1/embeddings`，正常路由
/// query 至多数 KiB；超此即病态输入（超大 prompt / 注入）。封顶**只截断送出的字节、不改正常流量**
/// （32 KiB 远超任何真实 query，亦在主流 embedding 模型 token 上限之内），把「无界文本外泄给第三方
/// embedder + 请求体资源放大」的暴露面钉死。截断在 UTF-8 字符边界（[`cap_embed_input`]，绝不切碎多字节字符）。
const MAX_EMBED_INPUT_BYTES: usize = 32 * 1024;

/// 把 embedder 入参截到 [`MAX_EMBED_INPUT_BYTES`] 内的最大字符边界（≤ 上限、不切碎 UTF-8）。
/// 正常 query 远小于上限 → 原样返回；仅病态超长输入被截。
fn cap_embed_input(text: &str) -> &str {
    if text.len() <= MAX_EMBED_INPUT_BYTES {
        return text;
    }
    let mut end = MAX_EMBED_INPUT_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// OpenAI 兼容 `/v1/embeddings` 客户端。
///
/// **凭证红线（0 明文）**：key 在构造期烘焙进 reqwest `Authorization: Bearer` **sensitive header**
/// （仿 retention CH `X-ClickHouse-Key`），**本结构不持有明文 key 字段**（无 Debug 泄漏面）。
pub struct OpenAiEmbedder {
    http: reqwest::Client,
    /// `{endpoint}/v1/embeddings`（endpoint 末尾 `/` 已剥）。
    embeddings_url: String,
    model: String,
}

impl fmt::Debug for OpenAiEmbedder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // 不打印 http（含 Authorization header）；url/model 无密钥。
        f.debug_struct("OpenAiEmbedder")
            .field("embeddings_url", &self.embeddings_url)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl OpenAiEmbedder {
    /// 构造：key 烘焙进 sensitive `Authorization` header，设总超时。`key` 即用即弃（不存字段）。
    pub fn new(endpoint: &str, model: &str, key: &str) -> Result<Self, EmbedError> {
        let mut headers = reqwest::header::HeaderMap::new();
        let mut auth = reqwest::header::HeaderValue::from_str(&format!("Bearer {key}"))
            .map_err(|e| EmbedError::Transport(e.to_string()))?;
        auth.set_sensitive(true); // 从日志 / Debug 脱敏
        headers.insert(reqwest::header::AUTHORIZATION, auth);
        let http = reqwest::Client::builder()
            .default_headers(headers)
            .timeout(EMBED_REQUEST_TIMEOUT) // 总超时：embed 请求封顶，绝不无限挂
            // 禁跟随重定向（SSRF，审计 P0-3）：embeddings API 单次 POST 永不需重定向；
            // 禁止跟随挡住「配置端点 30x 跳内网」的 SSRF pivot（query 文本含潜在 PII，见 FINDING-20）。
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| EmbedError::Transport(e.without_url().to_string()))?;
        let base = endpoint.trim_end_matches('/');
        Ok(Self {
            http,
            embeddings_url: format!("{base}/v1/embeddings"),
            model: model.to_string(),
        })
    }
}

#[async_trait]
impl Embedder for OpenAiEmbedder {
    async fn embed(&self, text: &str) -> Result<Vec<f32>, EmbedError> {
        // FINDING-20 纵深防御：query 原文直送第三方 embedder，发出前封顶字节数（病态超长才会触发）。
        let input = cap_embed_input(text);
        let body = serde_json::json!({ "model": self.model, "input": input });
        let resp = self
            .http
            .post(&self.embeddings_url)
            .json(&body)
            .send()
            .await
            .map_err(|e| EmbedError::Transport(e.without_url().to_string()))?;
        if !resp.status().is_success() {
            // 错误体来自服务端、凭证在 header 未回显。
            let err = resp.text().await.unwrap_or_default();
            return Err(EmbedError::Http(err));
        }
        let text = resp
            .text()
            .await
            .map_err(|e| EmbedError::Transport(e.without_url().to_string()))?;
        parse_embedding_response(&text)
    }
}

/// 解析 OpenAI 兼容 embeddings 响应：取 `data[0].embedding`。空 data/向量 → [`EmbedError::Empty`]。
pub(crate) fn parse_embedding_response(body: &str) -> Result<Vec<f32>, EmbedError> {
    #[derive(serde::Deserialize)]
    struct Resp {
        #[serde(default)]
        data: Vec<Item>,
    }
    #[derive(serde::Deserialize)]
    struct Item {
        #[serde(default)]
        embedding: Vec<f32>,
    }
    let parsed: Resp = serde_json::from_str(body).map_err(|e| EmbedError::Decode(e.to_string()))?;
    let vec = parsed
        .data
        .into_iter()
        .next()
        .map(|i| i.embedding)
        .unwrap_or_default();
    if vec.is_empty() {
        return Err(EmbedError::Empty);
    }
    Ok(vec)
}

// ----------------------------------------------------------------------------
// CachingEmbedder：content-hash 有界 LRU 装饰器（摊薄重复 prompt 的延迟/成本）。
// ----------------------------------------------------------------------------

/// 手写有界 LRU（`lru` 不在树 → 守依赖纪律自写，spec §12）：`map` 存向量、`order` 维护 MRU 队尾。
struct LruState {
    map: HashMap<[u8; 32], Vec<f32>>,
    order: VecDeque<[u8; 32]>,
    cap: usize,
}

impl LruState {
    fn new(cap: usize) -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            cap: cap.max(1),
        }
    }

    /// 命中则提升为 MRU（移到队尾）并返回向量克隆。
    fn get(&mut self, key: &[u8; 32]) -> Option<Vec<f32>> {
        let hit = self.map.get(key).cloned()?;
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
        self.order.push_back(*key);
        Some(hit)
    }

    /// 插入（已存在则更新 + 提升）；越容量淘汰队首（LRU）。
    fn put(&mut self, key: [u8; 32], vec: Vec<f32>) {
        if self.map.insert(key, vec).is_some()
            && let Some(pos) = self.order.iter().position(|k| *k == key)
        {
            self.order.remove(pos);
        }
        self.order.push_back(key);
        while self.order.len() > self.cap {
            if let Some(old) = self.order.pop_front() {
                self.map.remove(&old);
            }
        }
    }
}

/// 缓存装饰器：content-hash → 向量的有界 LRU。命中跳网络（记 `cache{hit}`）；未命中计时调 inner
/// （记 `embed_seconds` + `cache{miss}`）。**仅缓向量、不缓推理结果**（spec §0.2）。
///
/// 锁不跨 await：get（锁→查→解锁）→ await inner → put（锁→插）。并发同 key 双取良性（幂等、浪费一次）。
pub struct CachingEmbedder {
    inner: std::sync::Arc<dyn Embedder>,
    state: Mutex<LruState>,
}

impl fmt::Debug for CachingEmbedder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachingEmbedder").finish_non_exhaustive()
    }
}

impl CachingEmbedder {
    pub fn new(inner: std::sync::Arc<dyn Embedder>, cap: usize) -> Self {
        Self {
            inner,
            state: Mutex::new(LruState::new(cap)),
        }
    }
}

fn content_hash(text: &str) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(text.as_bytes());
    h.finalize().into()
}

#[async_trait]
impl Embedder for CachingEmbedder {
    async fn embed(&self, text: &str) -> Result<Vec<f32>, EmbedError> {
        use fflocore_observability::names;
        let key = content_hash(text);
        // 命中：锁内查 + 提升，锁不跨 await。
        if let Some(hit) = self.state.lock().expect("lru lock poisoned").get(&key) {
            metrics::counter!(names::ROUTING_EMBED_CACHE_TOTAL, names::L_RESULT => "hit")
                .increment(1);
            return Ok(hit);
        }
        // 未命中：计时 inner（真实 embed 成本）。
        let started = std::time::Instant::now();
        let vec = self.inner.embed(text).await?;
        metrics::histogram!(names::ROUTING_EMBED_SECONDS).record(started.elapsed().as_secs_f64());
        metrics::counter!(names::ROUTING_EMBED_CACHE_TOTAL, names::L_RESULT => "miss").increment(1);
        self.state
            .lock()
            .expect("lru lock poisoned")
            .put(key, vec.clone());
        Ok(vec)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // ---- 纯原语（Task 1）----

    #[test]
    fn normalize_unit_and_zero() {
        // 单位向量归一化后不变。
        let n = normalize(&[1.0, 0.0, 0.0]);
        assert!((n[0] - 1.0).abs() < 1e-6 && n[1].abs() < 1e-6);
        // 任意向量归一化后 norm≈1。
        let n = normalize(&[3.0, 4.0]);
        let norm = (n[0] * n[0] + n[1] * n[1]).sqrt();
        assert!((norm - 1.0).abs() < 1e-6);
        // 零向量 → 零向量（不 NaN）。
        let z = normalize(&[0.0, 0.0]);
        assert_eq!(z, vec![0.0, 0.0]);
        assert!(z.iter().all(|x| !x.is_nan()));
    }

    #[test]
    fn cosine_directions_and_dim_mismatch() {
        let a = normalize(&[1.0, 0.0]);
        assert!((cosine(&a, &a) - 1.0).abs() < 1e-6, "同向=1");
        let b = normalize(&[0.0, 1.0]);
        assert!(cosine(&a, &b).abs() < 1e-6, "正交=0");
        let c = normalize(&[-1.0, 0.0]);
        assert!((cosine(&a, &c) + 1.0).abs() < 1e-6, "反向=-1");
        // 维度不等 → 0（不 panic）。
        assert_eq!(cosine(&[1.0, 0.0, 0.0], &[1.0, 0.0]), 0.0);
    }

    #[test]
    fn cap_embed_input_passes_normal_text() {
        // 正常 query（远小于上限）原样返回。
        let s = "route this query to the cheap model";
        assert_eq!(cap_embed_input(s), s);
        // 恰好等于上限也原样返回（边界不截）。
        let exact = "a".repeat(MAX_EMBED_INPUT_BYTES);
        assert_eq!(cap_embed_input(&exact).len(), MAX_EMBED_INPUT_BYTES);
    }

    #[test]
    fn cap_embed_input_truncates_oversized() {
        // 病态超长输入被截到上限（全 ASCII → 正好切到上限）。
        let big = "a".repeat(MAX_EMBED_INPUT_BYTES + 5_000);
        let capped = cap_embed_input(&big);
        assert_eq!(capped.len(), MAX_EMBED_INPUT_BYTES);
    }

    #[test]
    fn cap_embed_input_never_splits_utf8() {
        // 用 3 字节字符填到跨上限边界，确认截断点落在字符边界、不切碎多字节字符。
        let n = MAX_EMBED_INPUT_BYTES / 3 + 2;
        let s: String = "好".repeat(n); // 每字符 3 字节
        assert!(s.len() > MAX_EMBED_INPUT_BYTES);
        let capped = cap_embed_input(&s);
        assert!(capped.len() <= MAX_EMBED_INPUT_BYTES);
        // 截断点是字符边界 → 全部仍是完整的 '好'（切碎会留半个字符）。
        assert!(capped.chars().all(|c| c == '好'));
        // 回退至多 2 字节（上限非 3 的倍数时）。
        assert!(MAX_EMBED_INPUT_BYTES - capped.len() < 3);
    }

    fn cat(name: &str, target: &str, tier: CostTier, centroid: &[f32]) -> SemanticCategory {
        SemanticCategory {
            name: name.into(),
            target_model: target.into(),
            tier,
            centroid: normalize(centroid),
        }
    }

    #[test]
    fn classify_nearest_above_threshold() {
        let cats = vec![
            cat("a", "model-a", CostTier::Cheap, &[1.0, 0.0]),
            cat("b", "model-b", CostTier::Strong, &[0.0, 1.0]),
        ];
        // query 接近 a。
        let (hit, score) = classify(&cats, &[0.9, 0.1], 0.5).expect("应命中 a");
        assert_eq!(hit.name, "a");
        assert!(score > 0.9);
        // query 在中间（45°，余弦≈0.707），阈值 0.8 → 不命中。
        assert!(classify(&cats, &[1.0, 1.0], 0.8).is_none(), "低于阈值回落");
        // 阈值 0.5 → 命中（取较大者，平手取首个）。
        assert!(classify(&cats, &[1.0, 1.0], 0.5).is_some());
        // 空类别集 → None。
        assert!(classify(&[], &[1.0, 0.0], 0.0).is_none());
    }

    #[test]
    fn centroid_is_normalized_mean() {
        // 两条同向语句 → 质心与其同向、单位长。
        let c = centroid_of(&[vec![2.0, 0.0], vec![5.0, 0.0]]);
        assert!((c[0] - 1.0).abs() < 1e-6 && c[1].abs() < 1e-6);
        // 正交两条 → 质心在 45°、单位长。
        let c = centroid_of(&[vec![1.0, 0.0], vec![0.0, 1.0]]);
        let norm = (c[0] * c[0] + c[1] * c[1]).sqrt();
        assert!((norm - 1.0).abs() < 1e-6);
        assert!((c[0] - c[1]).abs() < 1e-6);
        // 空 → 空（防御）。
        assert!(centroid_of(&[]).is_empty());
    }

    // ---- OpenAiEmbedder 响应解析（Task 2，纯）----

    #[test]
    fn parse_embedding_response_cases() {
        let ok = r#"{"data":[{"embedding":[0.1,0.2,0.3]}]}"#;
        assert_eq!(parse_embedding_response(ok).unwrap(), vec![0.1, 0.2, 0.3]);
        // 空 data → Empty。
        assert_eq!(
            parse_embedding_response(r#"{"data":[]}"#),
            Err(EmbedError::Empty)
        );
        // 空 embedding → Empty。
        assert_eq!(
            parse_embedding_response(r#"{"data":[{"embedding":[]}]}"#),
            Err(EmbedError::Empty)
        );
        // 坏 JSON → Decode。
        assert!(matches!(
            parse_embedding_response("not json"),
            Err(EmbedError::Decode(_))
        ));
    }

    fn debug_does_not_leak() {
        // OpenAiEmbedder Debug 不含 key（key 仅在 sensitive header）。
        let e = OpenAiEmbedder::new(
            "https://api.example.com",
            "text-embedding-3-small",
            "sk-SECRET",
        )
        .unwrap();
        let dbg = format!("{e:?}");
        assert!(!dbg.contains("sk-SECRET"), "key 泄漏进 Debug: {dbg}");
    }

    #[test]
    fn openai_embedder_debug_redacts_key() {
        debug_does_not_leak();
    }

    // ---- CachingEmbedder（Task 2）----

    /// 计调用次数、返固定向量的 mock。
    struct CountingEmbedder {
        calls: AtomicUsize,
        vec: Vec<f32>,
    }
    #[async_trait]
    impl Embedder for CountingEmbedder {
        async fn embed(&self, _text: &str) -> Result<Vec<f32>, EmbedError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.vec.clone())
        }
    }

    #[tokio::test]
    async fn caching_skips_inner_on_hit() {
        let inner = Arc::new(CountingEmbedder {
            calls: AtomicUsize::new(0),
            vec: vec![1.0, 2.0],
        });
        let cache = CachingEmbedder::new(inner.clone(), 8);
        assert_eq!(cache.embed("hello").await.unwrap(), vec![1.0, 2.0]);
        assert_eq!(cache.embed("hello").await.unwrap(), vec![1.0, 2.0]);
        assert_eq!(
            inner.calls.load(Ordering::SeqCst),
            1,
            "命中跳网络：inner 仅 1 次"
        );
        // 不同文本各调 inner。
        cache.embed("world").await.unwrap();
        assert_eq!(inner.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn caching_evicts_lru_over_capacity() {
        let inner = Arc::new(CountingEmbedder {
            calls: AtomicUsize::new(0),
            vec: vec![0.0],
        });
        let cache = CachingEmbedder::new(inner.clone(), 2);
        cache.embed("a").await.unwrap(); // [a]
        cache.embed("b").await.unwrap(); // [a,b]
        cache.embed("c").await.unwrap(); // [b,c]（a 淘汰）
        assert_eq!(inner.calls.load(Ordering::SeqCst), 3);
        // a 已淘汰 → 再 embed a 须再调 inner。
        cache.embed("a").await.unwrap();
        assert_eq!(inner.calls.load(Ordering::SeqCst), 4, "LRU 淘汰：a 须重取");
        // c 仍在缓存（b 此时被淘汰）→ 命中不调 inner。
        cache.embed("c").await.unwrap();
        assert_eq!(inner.calls.load(Ordering::SeqCst), 4, "c 仍命中");
    }
}
