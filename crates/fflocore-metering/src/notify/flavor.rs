//! webhook 各家差异的纯函数吸收层（P2b.6）：payload 形状 / 签名 / 成功码判据。
//! 三家自定义群机器人均「POST 一段 JSON 到一个 URL」，差异仅这三处，全收敛于本文件。

use chrono::{DateTime, Utc};

use crate::notify::BudgetAlert;

/// 三家群机器人风味。各 variant 的差异由本 enum 的三个纯函数吸收。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebhookFlavor {
    Feishu,
    Wecom,
    Dingtalk,
}

/// 签名注入位：各家不同——飞书入 body、钉钉入 query、企微/无密钥不签。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignedParts {
    None,
    /// 合并进 JSON body 顶层（串值）。飞书：timestamp + sign。
    Body(Vec<(String, String)>),
    /// 追加到 URL query。钉钉：timestamp + sign（值为原始 base64，发送时由 URL 构造做百分号编码）。
    Query(Vec<(String, String)>),
}

/// 投递失败分类（决定是否重试）。`Http`/`Malformed` 携**有界响应体摘要**供失败告警诊断
/// （body 是平台的**响应**、非请求 → 不含请求侧 url/secret，记日志安全；grok 复核 留账⑧）。
#[derive(Debug)]
pub enum DeliveryError {
    /// 非 2xx HTTP。5xx 暂时性可重试；4xx 永久（配置错）。`body` = 响应体摘要（常含平台错误详情）。
    Http { status: u16, body: String },
    /// HTTP 2xx 但 body 业务码非 0（飞书 code / 企微·钉钉 errcode），多为 secret/签名/关键词配置错 → 不重试。
    Business { code: i64, msg: String },
    /// HTTP 2xx 但**无法识别业务成功码**（JSON 非法 / 缺 `code`·`StatusCode`·`errcode` 字段）。
    /// 三家成功响应均带该字段，故缺字段 = 非真 API 响应（错端点 / 代理 / 登录 HTML 页）→ 失败、不重试、不静默吞（codex 实现复核 P2）。
    /// `body` = 响应体摘要（疑似页面 / 代理内容，助定位）。
    Malformed { body: String },
}

impl DeliveryError {
    /// 是否暂时性（值得重试）。仅 5xx 算暂时；4xx / 业务码失败 / 无法识别响应均永久。
    pub fn is_transient(&self) -> bool {
        matches!(self, DeliveryError::Http { status, .. } if (500..600).contains(status))
    }
}

impl std::fmt::Display for DeliveryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeliveryError::Http { status, body } if body.is_empty() => write!(f, "HTTP {status}"),
            DeliveryError::Http { status, body } => write!(f, "HTTP {status}: {body}"),
            DeliveryError::Business { code, msg } => write!(f, "业务码 {code}: {msg}"),
            DeliveryError::Malformed { body } if body.is_empty() => {
                write!(f, "2xx 响应无可识别业务码（疑似错端点/代理/非 API 响应）")
            }
            DeliveryError::Malformed { body } => {
                write!(
                    f,
                    "2xx 响应无可识别业务码（疑似错端点/代理/非 API 响应）: {body}"
                )
            }
        }
    }
}

/// 响应体摘要：截前 200 字符、折叠空白为单行——供失败告警诊断。
/// **安全**：这是 webhook 平台的**响应**（如 `{"errcode":310000,"errmsg":"sign not match"}`），
/// 非我们的请求，故不含 `?key=`/签名等凭证。`char_indices` 定位字符边界、绝不切到多字节中间。
fn body_excerpt(body: &str) -> String {
    const MAX_CHARS: usize = 200;
    let (head, truncated) = match body.char_indices().map(|(i, _)| i).nth(MAX_CHARS) {
        Some(byte_idx) => (&body[..byte_idx], true),
        None => (body, false),
    };
    let mut s = head.split_whitespace().collect::<Vec<_>>().join(" ");
    if truncated {
        s.push('…');
    }
    s
}

impl WebhookFlavor {
    /// 渲染各家文本消息 body（纯文本卡，三家通用文案）。
    pub fn render_payload(&self, alert: &BudgetAlert) -> serde_json::Value {
        let text = format!(
            "[FFLOCore 预算告警] org={} scope={}:{} 软阈触发\n已用 {} / 预算 {}\nbudget_id={}",
            alert.org_id,
            alert.scope_level,
            alert.scope_id,
            alert.spent,
            alert.amount,
            alert.budget_id
        );
        match self {
            WebhookFlavor::Feishu => serde_json::json!({
                "msg_type": "text",
                "content": { "text": text }
            }),
            WebhookFlavor::Wecom | WebhookFlavor::Dingtalk => serde_json::json!({
                "msgtype": "text",
                "text": { "content": text }
            }),
        }
    }

    /// 各家签名。收**时间源**而非预格式化戳——各家自取单位（飞书秒 / 钉钉毫秒），
    /// **不在 API 层固化单位**（codex P2②：否则飞书会被毫秒戳污染拒签）。
    pub fn sign(&self, secret: Option<&str>, now: DateTime<Utc>) -> SignedParts {
        match (self, secret) {
            (WebhookFlavor::Feishu, Some(s)) => {
                let ts = now.timestamp(); // 秒
                let string_to_sign = format!("{ts}\n{s}");
                // 飞书：key = string_to_sign，data = 空。
                let digest = hmac_sha256(string_to_sign.as_bytes(), b"");
                SignedParts::Body(vec![
                    ("timestamp".into(), ts.to_string()),
                    ("sign".into(), base64_standard(&digest)),
                ])
            }
            (WebhookFlavor::Dingtalk, Some(s)) => {
                let ts = now.timestamp_millis(); // 毫秒
                let string_to_sign = format!("{ts}\n{s}");
                // 钉钉：key = secret，data = string_to_sign。
                let digest = hmac_sha256(s.as_bytes(), string_to_sign.as_bytes());
                SignedParts::Query(vec![
                    ("timestamp".into(), ts.to_string()),
                    ("sign".into(), base64_standard(&digest)),
                ])
            }
            // 企微无加签；任何家缺 secret 也不签。
            _ => SignedParts::None,
        }
    }

    /// 判业务成功：HTTP 2xx **且** body 业务码**存在且为 0**（飞书 code/StatusCode、企微·钉钉 errcode）。
    /// 关键：① 200+码≠0 → 失败（不静默吞），否则 secret 配错时告警无声丢失（codex 设计复核 P2①）；
    /// ② 2xx 但**缺码字段**（JSON 非法 / HTML 登录页 / 错端点）→ `Malformed` 失败，**不当成功静默吞**
    /// （三家成功响应必带该字段，缺即非真 API 响应；codex 实现复核 P2②）。
    pub fn check_success(&self, status: u16, body: &str) -> Result<(), DeliveryError> {
        if !(200..300).contains(&status) {
            return Err(DeliveryError::Http {
                status,
                body: body_excerpt(body),
            });
        }
        let v: serde_json::Value = serde_json::from_str(body).unwrap_or(serde_json::Value::Null);
        // 业务成功码：**必须存在**（None = 非真 API 响应 → Malformed）。
        let code: Option<i64> = match self {
            WebhookFlavor::Feishu => v
                .get("code")
                .and_then(|c| c.as_i64())
                .or_else(|| v.get("StatusCode").and_then(|c| c.as_i64())),
            WebhookFlavor::Wecom | WebhookFlavor::Dingtalk => {
                v.get("errcode").and_then(|c| c.as_i64())
            }
        };
        let msg = match self {
            WebhookFlavor::Feishu => v.get("msg"),
            WebhookFlavor::Wecom | WebhookFlavor::Dingtalk => v.get("errmsg"),
        }
        .and_then(|m| m.as_str())
        .unwrap_or("")
        .to_string();
        match code {
            Some(0) => Ok(()),
            Some(code) => Err(DeliveryError::Business { code, msg }),
            None => Err(DeliveryError::Malformed {
                body: body_excerpt(body),
            }),
        }
    }
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;
    let mut mac = <Hmac<Sha256>>::new_from_slice(key).expect("HMAC 接受任意长度 key");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn base64_standard(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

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

    #[test]
    fn feishu_payload_is_text_msg() {
        let v = WebhookFlavor::Feishu.render_payload(&alert());
        assert_eq!(v["msg_type"], "text");
        let text = v["content"]["text"].as_str().unwrap();
        assert!(text.contains("org=acme"));
        assert!(text.contains("已用 85.00 / 预算 100.00"));
        assert!(text.contains("budget_id=acme:team:eng"));
    }

    #[test]
    fn wecom_and_dingtalk_share_text_shape() {
        for f in [WebhookFlavor::Wecom, WebhookFlavor::Dingtalk] {
            let v = f.render_payload(&alert());
            assert_eq!(v["msgtype"], "text");
            assert!(v["text"]["content"].as_str().unwrap().contains("org=acme"));
        }
    }

    #[test]
    fn feishu_sign_matches_golden() {
        // golden 由独立参考（python hmac）预算：key="{ts_s}\n{secret}", data=空。
        let now = Utc.timestamp_opt(1_700_000_000, 0).single().unwrap();
        match WebhookFlavor::Feishu.sign(Some("test-secret"), now) {
            SignedParts::Body(fields) => {
                let ts = &fields.iter().find(|(k, _)| k == "timestamp").unwrap().1;
                let sign = &fields.iter().find(|(k, _)| k == "sign").unwrap().1;
                assert_eq!(ts, "1700000000", "飞书时间戳用秒");
                assert_eq!(sign, "mbm4Y4oluIPQ00qlBIhX8vAZ0EKv3nw0LuTb91jPL84=");
            }
            _ => panic!("飞书签名应入 body"),
        }
    }

    #[test]
    fn dingtalk_sign_matches_golden() {
        // golden：key=secret, data="{ts_ms}\n{secret}"；timestamp 用毫秒。
        let now = Utc.timestamp_opt(1_700_000_000, 0).single().unwrap();
        match WebhookFlavor::Dingtalk.sign(Some("test-secret"), now) {
            SignedParts::Query(params) => {
                let ts = &params.iter().find(|(k, _)| k == "timestamp").unwrap().1;
                let sign = &params.iter().find(|(k, _)| k == "sign").unwrap().1;
                assert_eq!(ts, "1700000000000", "钉钉时间戳用毫秒");
                assert_eq!(sign, "BYMqUCZnSqbfPf1GCfZftO7Rg2g6P+Rp3/4+bLNtSGA=");
            }
            _ => panic!("钉钉签名应入 query"),
        }
    }

    #[test]
    fn no_secret_or_wecom_is_unsigned() {
        let now = Utc.timestamp_opt(1_700_000_000, 0).single().unwrap();
        assert!(matches!(
            WebhookFlavor::Feishu.sign(None, now),
            SignedParts::None
        ));
        assert!(matches!(
            WebhookFlavor::Wecom.sign(Some("k"), now),
            SignedParts::None
        ));
    }

    #[test]
    fn http_non_2xx_captures_body_excerpt() {
        // 4xx 带响应体 → 摘要被捕获（留账⑧：失败告警能看到平台实际说了啥）。
        let e = WebhookFlavor::Feishu
            .check_success(400, r#"{"code":40001,"msg":"invalid token"}"#)
            .unwrap_err();
        match &e {
            DeliveryError::Http { status: 400, body } => {
                assert!(body.contains("invalid token"), "响应体摘要应入错误: {body}")
            }
            _ => panic!("应为 Http"),
        }
        assert!(
            e.to_string().contains("invalid token"),
            "Display 含 body 摘要: {e}"
        );
        // 空响应体 → Display 不带冒号尾巴。
        assert_eq!(
            WebhookFlavor::Feishu
                .check_success(500, "")
                .unwrap_err()
                .to_string(),
            "HTTP 500"
        );
        // 5xx 暂时性、4xx 永久。
        assert!(
            WebhookFlavor::Feishu
                .check_success(503, "")
                .unwrap_err()
                .is_transient()
        );
        assert!(
            !WebhookFlavor::Feishu
                .check_success(401, "")
                .unwrap_err()
                .is_transient()
        );
    }

    #[test]
    fn feishu_business_code_zero_is_ok() {
        assert!(
            WebhookFlavor::Feishu
                .check_success(200, r#"{"code":0,"msg":"success"}"#)
                .is_ok()
        );
        // 老端点字段。
        assert!(
            WebhookFlavor::Feishu
                .check_success(200, r#"{"StatusCode":0}"#)
                .is_ok()
        );
    }

    /// codex 实现复核 P2②：2xx 但无可识别业务码（缺字段 / 非法 JSON / HTML 登录页 / 错端点）
    /// → `Malformed` 失败，**不当成功静默吞**（三家成功响应必带 code/errcode）。
    #[test]
    fn missing_or_malformed_2xx_body_is_failure_not_success() {
        // 缺字段（空对象）。
        assert!(matches!(
            WebhookFlavor::Feishu.check_success(200, "{}"),
            Err(DeliveryError::Malformed { .. })
        ));
        assert!(matches!(
            WebhookFlavor::Wecom.check_success(200, "{}"),
            Err(DeliveryError::Malformed { .. })
        ));
        // 非 JSON（如代理 / 登录 HTML 页）→ Malformed，body 摘要助定位（留账⑧）。
        let e = WebhookFlavor::Dingtalk
            .check_success(200, "<html>login required</html>")
            .unwrap_err();
        match &e {
            DeliveryError::Malformed { body } => {
                assert!(body.contains("login required"), "摘要助定位: {body}")
            }
            _ => panic!("应为 Malformed"),
        }
        // Malformed 不重试（永久）。
        assert!(!e.is_transient());
    }

    /// 留账⑧：body 摘要**有界**（超长截断带省略号）+ 折叠空白为**单行**（日志友好）。
    #[test]
    fn body_excerpt_is_bounded_and_single_line() {
        let long = "x".repeat(500);
        let s = WebhookFlavor::Wecom
            .check_success(502, &long)
            .unwrap_err()
            .to_string();
        assert!(s.contains('…'), "超长响应应截断: {s}");
        assert!(
            s.chars().count() < 260,
            "摘要应有界: {} chars",
            s.chars().count()
        );

        let multiline = WebhookFlavor::Wecom
            .check_success(500, "line1\nline2\nline3")
            .unwrap_err()
            .to_string();
        assert!(!multiline.contains('\n'), "多行应折叠为单行: {multiline}");
    }

    #[test]
    fn feishu_nonzero_code_is_business_failure_not_transient() {
        let e = WebhookFlavor::Feishu
            .check_success(200, r#"{"code":19021,"msg":"sign match fail"}"#)
            .unwrap_err();
        assert!(matches!(e, DeliveryError::Business { code: 19021, .. }));
        assert!(!e.is_transient(), "业务码失败（多为配置错）不重试");
    }

    #[test]
    fn wecom_dingtalk_use_errcode() {
        assert!(
            WebhookFlavor::Wecom
                .check_success(200, r#"{"errcode":0,"errmsg":"ok"}"#)
                .is_ok()
        );
        let e = WebhookFlavor::Dingtalk
            .check_success(200, r#"{"errcode":310000,"errmsg":"sign not match"}"#)
            .unwrap_err();
        assert!(matches!(e, DeliveryError::Business { code: 310000, .. }));
    }
}
