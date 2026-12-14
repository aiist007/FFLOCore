//! webhook 投递（P2b.6）：可注入 HTTP 传输 + 请求组装 + WebhookNotifier（fire-and-forget + 有界重试）。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;

use crate::notify::flavor::{SignedParts, WebhookFlavor};
use crate::notify::{BudgetAlert, Notifier};

/// 一次 POST 的结果（**回传状态码与响应体**——body 供各家业务码校验，codex P2①）。
#[derive(Debug, Clone)]
pub struct PostResponse {
    pub status: u16,
    pub body: String,
}

/// 传输层错误（网络 / 超时 / 连接失败）——暂时性，可重试。
#[derive(Debug)]
pub struct TransportError(pub String);

/// 可注入的 HTTP 传输（生产 = reqwest；测试注入 mock 断言 url/body/重试）。
#[async_trait]
pub trait HttpPoster: Send + Sync {
    async fn post(&self, url: &str, body: String) -> Result<PostResponse, TransportError>;
}

/// 把 base body + 签名注入位组装成最终 (url, body_string)。
/// - `Body`：签名串合并进 JSON body 顶层（飞书）。
/// - `Query`：签名作为 query 追加到 URL（钉钉；用 reqwest::Url 做百分号编码，sign 原始 base64 在此被正确编码）。
fn assemble_request(
    base_url: &str,
    body_json: &serde_json::Value,
    signed: &SignedParts,
) -> (String, String) {
    match signed {
        SignedParts::None => (base_url.to_string(), body_json.to_string()),
        SignedParts::Body(fields) => {
            let mut map = body_json.as_object().cloned().unwrap_or_default();
            for (k, v) in fields {
                map.insert(k.clone(), serde_json::Value::String(v.clone()));
            }
            (
                base_url.to_string(),
                serde_json::Value::Object(map).to_string(),
            )
        }
        SignedParts::Query(params) => {
            let url = match reqwest::Url::parse(base_url) {
                Ok(mut u) => {
                    {
                        let mut qp = u.query_pairs_mut();
                        for (k, v) in params {
                            qp.append_pair(k, v);
                        }
                    }
                    u.to_string()
                }
                // URL 不可解析 → 原样（后续 POST 必失败 → 走告警，不在此 panic）。
                Err(_) => base_url.to_string(),
            };
            (url, body_json.to_string())
        }
    }
}

/// 生产 HTTP 传输：reqwest（rustls），单次 10s 超时。
pub struct ReqwestPoster {
    client: reqwest::Client,
}

impl ReqwestPoster {
    pub fn new() -> Self {
        // 禁跟随重定向（SSRF / 密钥外泄，审计 P0-3）：webhook URL 把密钥写在 query（企微 ?key= /
        // 钉钉 ?access_token= / 飞书 hook token）。被劫持 / 误配端点返 30x 时跟随即把含密钥的 URL
        // 重发给重定向目标 → 泄密 + 可被当 SSRF 跳板。飞书 / 钉钉 / 企微 webhook 永不需重定向。
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("reqwest client 构建失败");
        Self { client }
    }
}

impl Default for ReqwestPoster {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl HttpPoster for ReqwestPoster {
    async fn post(&self, url: &str, body: String) -> Result<PostResponse, TransportError> {
        // `without_url()` 剥掉 reqwest 错误里的完整 URL——webhook URL 携密钥（企微 ?key= / 钉钉 ?access_token=
        // / 飞书 hook token），否则错误串进 `tracing::warn` 会泄密入日志（codex 实现复核 P1）。
        let resp = self
            .client
            .post(url)
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .map_err(|e| TransportError(e.without_url().to_string()))?;
        let status = resp.status().as_u16();
        let body = resp
            .text()
            .await
            .map_err(|e| TransportError(e.without_url().to_string()))?;
        Ok(PostResponse { status, body })
    }
}

/// 重试策略：`backoffs` 长度 = 重试次数；总尝试 = `backoffs.len() + 1`。
#[derive(Debug, Clone)]
pub struct RetryPolicy {
    pub backoffs: Vec<Duration>,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        // 3 次尝试：首发 + 2 重试，退避 500ms / 2s。
        Self {
            backoffs: vec![Duration::from_millis(500), Duration::from_secs(2)],
        }
    }
}

/// 一次投递任务（owned，可搬进后台 spawn）。`secret` 为明文 String——**绝不进日志、不派生 Debug**。
struct DeliveryJob {
    flavor: WebhookFlavor,
    url: String,
    secret: Option<String>,
    poster: Arc<dyn HttpPoster>,
    retry: RetryPolicy,
    alert: BudgetAlert,
}

impl DeliveryJob {
    async fn run(self) {
        let body_json = self.flavor.render_payload(&self.alert);
        let attempts = self.retry.backoffs.len() + 1;
        let mut last_err = String::new();
        for attempt in 0..attempts {
            // 每次尝试用新鲜时间戳重新签名（避免戳过期被拒）。
            let signed = self.flavor.sign(self.secret.as_deref(), Utc::now());
            let (url, body) = assemble_request(&self.url, &body_json, &signed);
            match self.poster.post(&url, body).await {
                Ok(resp) => match self.flavor.check_success(resp.status, &resp.body) {
                    Ok(()) => return, // 送达
                    Err(e) if e.is_transient() => last_err = e.to_string(),
                    Err(e) => {
                        // 业务码失败 / 4xx：配置错，重试无益 → 立即告警（带 errcode），不静默吞（codex P2①）。
                        tracing::warn!(flavor = ?self.flavor, error = %e, "webhook 投递失败（不可重试）");
                        return;
                    }
                },
                Err(e) => last_err = e.0, // 传输错：暂时性
            }
            if attempt + 1 < attempts {
                tokio::time::sleep(self.retry.backoffs[attempt]).await;
            }
        }
        tracing::warn!(flavor = ?self.flavor, error = %last_err, "webhook 投递终失败（重试耗尽）");
    }
}

/// 一个 webhook 出口（impl [`Notifier`]）。`notify` 把投递整体 `tokio::spawn` 后**立即返回**——
/// HTTP/重试全在后台，对热路径开销 ≈ 一次 spawn（热路径不阻塞约束）。
pub struct WebhookNotifier {
    flavor: WebhookFlavor,
    url: String,
    secret: Option<String>,
    poster: Arc<dyn HttpPoster>,
    retry: RetryPolicy,
}

impl WebhookNotifier {
    pub fn new(
        flavor: WebhookFlavor,
        url: String,
        secret: Option<String>,
        poster: Arc<dyn HttpPoster>,
        retry: RetryPolicy,
    ) -> Self {
        Self {
            flavor,
            url,
            secret,
            poster,
            retry,
        }
    }

    /// 同步执行**一次**投递并返回可观测结果（不 spawn、不重试）——供 live 验证 / 诊断确认
    /// 「这条请求是否被上游接受（业务码 0）」。生产热路径用 [`Notifier::notify`]（fire-and-forget、
    /// 失败仅转 warn），无法据此断言；本方法把 render→sign→assemble→post→check_success 串成一次
    /// 可观测投递（codex 复核 P3）。`Err` 串复用 `DeliveryError`/`TransportError` 脱敏 Display，不含 url/secret。
    pub async fn deliver_once(&self, alert: BudgetAlert) -> Result<(), String> {
        let body_json = self.flavor.render_payload(&alert);
        let signed = self.flavor.sign(self.secret.as_deref(), Utc::now());
        let (url, body) = assemble_request(&self.url, &body_json, &signed);
        let resp = self.poster.post(&url, body).await.map_err(|e| e.0)?;
        self.flavor
            .check_success(resp.status, &resp.body)
            .map_err(|e| e.to_string())
    }
}

#[async_trait]
impl Notifier for WebhookNotifier {
    async fn notify(&self, alert: BudgetAlert) {
        let job = DeliveryJob {
            flavor: self.flavor,
            url: self.url.clone(),
            secret: self.secret.clone(),
            poster: self.poster.clone(),
            retry: self.retry.clone(),
            alert,
        };
        tokio::spawn(async move { job.run().await });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn assemble_none_passes_through() {
        let body = serde_json::json!({"msgtype":"text"});
        let (url, b) = assemble_request("https://h/x", &body, &SignedParts::None);
        assert_eq!(url, "https://h/x");
        assert_eq!(b, r#"{"msgtype":"text"}"#);
    }

    #[test]
    fn assemble_body_merges_sign_into_json_top_level() {
        let body = serde_json::json!({"msg_type":"text","content":{"text":"hi"}});
        let signed = SignedParts::Body(vec![
            ("timestamp".into(), "1700000000".into()),
            ("sign".into(), "abc=".into()),
        ]);
        let (_url, b) = assemble_request("https://h/x", &body, &signed);
        let v: serde_json::Value = serde_json::from_str(&b).unwrap();
        assert_eq!(v["timestamp"], "1700000000");
        assert_eq!(v["sign"], "abc=");
        assert_eq!(v["msg_type"], "text");
    }

    #[test]
    fn assemble_query_appends_url_encoded_sign() {
        let body = serde_json::json!({"msgtype":"text"});
        // base64 含 '+' '/' '=' → 必须被百分号编码。
        let signed = SignedParts::Query(vec![
            ("timestamp".into(), "1700000000000".into()),
            ("sign".into(), "a+b/c=".into()),
        ]);
        let (url, _b) = assemble_request("https://h/robot/send?access_token=tok", &body, &signed);
        assert!(url.contains("access_token=tok"));
        assert!(url.contains("timestamp=1700000000000"));
        assert!(url.contains("sign=a%2Bb%2Fc%3D"), "sign 须 URL 编码: {url}");
    }

    /// 可编程 mock：按序返回预置响应，记录调用次数与最后一次 url/body。
    struct MockPoster {
        responses: Mutex<VecDeque<Result<PostResponse, TransportError>>>,
        calls: AtomicUsize,
        last_url: Mutex<String>,
        last_body: Mutex<String>,
    }
    impl MockPoster {
        fn new(responses: Vec<Result<PostResponse, TransportError>>) -> Arc<Self> {
            Arc::new(Self {
                responses: Mutex::new(responses.into()),
                calls: AtomicUsize::new(0),
                last_url: Mutex::new(String::new()),
                last_body: Mutex::new(String::new()),
            })
        }
        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }
    #[async_trait]
    impl HttpPoster for MockPoster {
        async fn post(&self, url: &str, body: String) -> Result<PostResponse, TransportError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            *self.last_url.lock().unwrap() = url.to_string();
            *self.last_body.lock().unwrap() = body;
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Err(TransportError("mock 用尽".into())))
        }
    }

    fn ok(body: &str) -> Result<PostResponse, TransportError> {
        Ok(PostResponse {
            status: 200,
            body: body.into(),
        })
    }
    fn alert() -> BudgetAlert {
        BudgetAlert {
            org_id: "acme".into(),
            scope_level: "team".into(),
            scope_id: "eng".into(),
            budget_id: "acme:team:eng".into(),
            spent: "85.00".into(),
            amount: "100.00".into(),
        }
    }
    /// 无退避（即时重试），方便测重试计数不真睡。
    fn no_backoff(retries: usize) -> RetryPolicy {
        RetryPolicy {
            backoffs: vec![Duration::ZERO; retries],
        }
    }

    /// codex 复核 P3：`deliver_once` 同步单次投递返回**可观测结果**——业务成功 → Ok、
    /// 业务失败 → Err（带 errcode），供 live 验证断言「上游是否真接受」，不像 notify() 静默吞。
    #[tokio::test]
    async fn deliver_once_returns_observable_result() {
        // 业务成功（errcode 0）→ Ok。
        let okp = MockPoster::new(vec![ok(r#"{"errcode":0}"#)]);
        let n = WebhookNotifier::new(
            WebhookFlavor::Wecom,
            "https://h/send?key=k".into(),
            None,
            okp,
            no_backoff(0),
        );
        assert!(n.deliver_once(alert()).await.is_ok(), "业务码 0 → Ok");

        // 业务失败（errcode 非 0）→ Err 且可观测（含 errcode），不静默。
        let badp = MockPoster::new(vec![ok(r#"{"errcode":310000,"errmsg":"sign not match"}"#)]);
        let n2 = WebhookNotifier::new(
            WebhookFlavor::Dingtalk,
            "https://h/send".into(),
            Some("s".into()),
            badp,
            no_backoff(0),
        );
        let err = n2.deliver_once(alert()).await.unwrap_err();
        assert!(
            err.contains("310000"),
            "业务失败应可观测（含 errcode）: {err}"
        );
    }

    #[tokio::test]
    async fn delivers_once_on_business_success() {
        let poster = MockPoster::new(vec![ok(r#"{"errcode":0}"#)]);
        let job = DeliveryJob {
            flavor: WebhookFlavor::Wecom,
            url: "https://h/send?key=k".into(),
            secret: None,
            poster: poster.clone(),
            retry: no_backoff(2),
            alert: alert(),
        };
        job.run().await;
        assert_eq!(poster.calls(), 1, "成功一次即停");
        assert!(poster.last_body.lock().unwrap().contains("org=acme"));
    }

    #[tokio::test]
    async fn retries_on_5xx_then_succeeds() {
        let poster = MockPoster::new(vec![
            Ok(PostResponse {
                status: 503,
                body: "".into(),
            }),
            ok(r#"{"errcode":0}"#),
        ]);
        let job = DeliveryJob {
            flavor: WebhookFlavor::Wecom,
            url: "https://h/send?key=k".into(),
            secret: None,
            poster: poster.clone(),
            retry: no_backoff(2),
            alert: alert(),
        };
        job.run().await;
        assert_eq!(poster.calls(), 2, "5xx 重试后第二次成功");
    }

    #[tokio::test]
    async fn business_failure_does_not_retry() {
        let poster = MockPoster::new(vec![
            ok(r#"{"errcode":310000,"errmsg":"sign not match"}"#),
            ok(r#"{"errcode":0}"#), // 不应被消费
        ]);
        let job = DeliveryJob {
            flavor: WebhookFlavor::Dingtalk,
            url: "https://h/send".into(),
            secret: Some("s".into()),
            poster: poster.clone(),
            retry: no_backoff(2),
            alert: alert(),
        };
        job.run().await;
        assert_eq!(poster.calls(), 1, "业务码失败（配置错）不重试，只告警");
    }

    #[tokio::test]
    async fn transport_error_exhausts_retries() {
        let poster = MockPoster::new(vec![
            Err(TransportError("conn refused".into())),
            Err(TransportError("conn refused".into())),
            Err(TransportError("conn refused".into())),
        ]);
        let job = DeliveryJob {
            flavor: WebhookFlavor::Wecom,
            url: "https://h/send?key=k".into(),
            secret: None,
            poster: poster.clone(),
            retry: no_backoff(2), // 1 + 2 = 3 次尝试
            alert: alert(),
        };
        job.run().await; // 终失败仅 warn，不 panic
        assert_eq!(poster.calls(), 3, "暂时性错误用尽 3 次尝试");
    }

    #[tokio::test]
    async fn feishu_signs_into_body_when_secret_present() {
        let poster = MockPoster::new(vec![ok(r#"{"code":0}"#)]);
        let job = DeliveryJob {
            flavor: WebhookFlavor::Feishu,
            url: "https://open.feishu.cn/hook/x".into(),
            secret: Some("test-secret".into()),
            poster: poster.clone(),
            retry: no_backoff(0),
            alert: alert(),
        };
        job.run().await;
        let body = poster.last_body.lock().unwrap().clone();
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(v.get("sign").is_some(), "飞书带 secret → body 含 sign");
        assert!(v.get("timestamp").is_some());
    }

    /// codex 实现复核 P1 回归：传输失败时错误串**不得含 webhook URL 的密钥**（`without_url` 剥除）。
    /// 连 `127.0.0.1:1`（必拒、即时、离线、无网络出口）模拟传输失败。
    #[tokio::test]
    async fn reqwest_poster_transport_error_omits_url_secret() {
        let poster = ReqwestPoster::new();
        let err = poster
            .post("http://127.0.0.1:1/hook?key=SUPERSECRET", "{}".into())
            .await
            .expect_err("连 127.0.0.1:1 必失败");
        assert!(
            !err.0.contains("SUPERSECRET"),
            "传输错误串不得泄露 URL 密钥: {}",
            err.0
        );
    }
}
