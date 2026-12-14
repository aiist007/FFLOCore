//! 最小 S3/R2 REST 客户端（reqwest + aws-sigv4 手签），镜像 TZ `aws_common::sign_request`
//! （service=s3，不链接 TZ、不引 `aws-sdk-s3`）。full 档把 req/resp/thinking 大对象冷存对象存储。
//!
//! 凭证红线：secret key 持于 [`secrecy::SecretString`]（Debug 脱敏）；签名经 SigV4，绝不入日志。
//! 通用规则（ADR 0003 D4 + S3-specific 修订）：**path-style** URL（`{endpoint}/{bucket}/{key}`，不用
//! virtual-host）；service=`s3`、region 可配（默认 `us-east-1`）；签名设置对齐官方 `aws-sdk-s3`——
//! `XAmzSha256`（S3 强制 `x-amz-content-sha256` header）、`PercentEncodingMode::Single`（S3 单次编码）、
//! `UriPathNormalizationMode::Disabled`（不折叠 key 里的字面 `.`/`..`），见 [`sign_s3`]；**不**手设
//! `host`（签名器从 URL 派生并签）；签的字节/URL 须与实际发送完全一致（MinIO 往返实测验签）。

use aws_credential_types::Credentials;
use aws_sigv4::http_request::{
    PayloadChecksumKind, PercentEncodingMode, SignableBody, SignableRequest, SigningSettings,
    UriPathNormalizationMode, sign,
};
use aws_sigv4::sign::v4;
use aws_smithy_runtime_api::client::identity::Identity;
use secrecy::{ExposeSecret, SecretString};
use std::time::{Duration, SystemTime};

use crate::error::RetentionError;

/// S3 请求总超时（含 PUT 大对象 / GET / DELETE / LIST）。绑死无响应端点（同 CH 的 `CH_REQUEST_TIMEOUT`
/// 思路）；上传大 body 比 CH 元数据慢，故放宽到 30s。超时即 `Transport` 错 → sink 层 warn 降级。
const S3_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// 用 SigV4 给一个 S3 REST 请求签名（mirror TZ `aws_common::sign_request`，service=s3）。
///
/// `extra_headers`：调用方业务 header（如 PUT 的 `content-type`）——**既参与签名**、又随签名结果一并返回
/// （vacant-entry 保留，不被签名 header 覆盖）。返回值是「业务 header + 签名 header（authorization /
/// x-amz-date / x-amz-content-sha256）」的合并 map，直接喂 `reqwest::RequestBuilder::headers`。
pub(crate) fn sign_s3(
    method: &str,
    url: &str,
    body: &[u8],
    access_key: &str,
    secret_key: &str,
    region: &str,
    extra_headers: &reqwest::header::HeaderMap,
) -> Result<reqwest::header::HeaderMap, RetentionError> {
    let creds = Credentials::new(
        access_key.to_string(),
        secret_key.to_string(),
        None,
        None,
        "fflocore-retention",
    );
    let identity: Identity = creds.into();
    // S3-specific 签名设置（对齐官方 `aws-sdk-s3` 的配置，相对 ADR 0003 D4「default() 不改」的修订）：
    //  ① `XAmzSha256`：S3 REST 强制要求 `x-amz-content-sha256` header（缺则 400 Missing/Mismatch）；
    //     default 是 `NoHeader`（TZ 的 Bedrock 用法不需），故须显式开、让签名器算 body SHA256 并签入该 header。
    //  ② `PercentEncodingMode::Single`：S3 对 URI path **单次**编码（非 S3 服务才双编码）；key 含特殊字符时
    //     双编码会签错路径 → SignatureDoesNotMatch。
    //  ③ `UriPathNormalizationMode::Disabled`：S3 key 可含字面 `.`/`..`，绝不折叠规范化（否则改写路径签错）。
    // 我们的 key（org/日期/trace/file.json）皆 unreserved 字符，三项对本档无差异；设置仅为 S3 通用正确性兜底。
    let mut settings = SigningSettings::default();
    settings.payload_checksum_kind = PayloadChecksumKind::XAmzSha256;
    settings.percent_encoding_mode = PercentEncodingMode::Single;
    settings.uri_path_normalization_mode = UriPathNormalizationMode::Disabled;
    let signing_params = v4::SigningParams::builder()
        .identity(&identity)
        .region(region)
        .name("s3")
        .time(SystemTime::now())
        .settings(settings)
        .build()
        .map_err(|e| RetentionError::S3(format!("构建签名参数失败: {e}")))?;

    // 业务 header → (&str, &str) 对，参与规范化签名（须与实际发送一致）。
    let header_pairs: Vec<(&str, &str)> = extra_headers
        .iter()
        .map(|(k, v)| {
            v.to_str()
                .map(|vs| (k.as_str(), vs))
                .map_err(|e| RetentionError::S3(format!("无效 header 值: {e}")))
        })
        .collect::<Result<Vec<_>, _>>()?;

    let signable = SignableRequest::new(
        method,
        url.to_string(),
        header_pairs.into_iter(),
        SignableBody::Bytes(body),
    )
    .map_err(|e| RetentionError::S3(format!("构建可签名请求失败: {e}")))?;

    let (instructions, _sig) = sign(signable, &signing_params.into())
        .map_err(|e| RetentionError::S3(format!("签名失败: {e}")))?
        .into_parts();

    // 保留调用方业务 header（content-type 等）+ 追加签名 header（authorization / x-amz-*）。
    let mut signed = extra_headers.clone();
    for (name, value) in instructions.headers() {
        let header_name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
            .map_err(|e| RetentionError::S3(format!("签名 header 名非法: {e}")))?;
        let header_value = reqwest::header::HeaderValue::from_str(value)
            .map_err(|e| RetentionError::S3(format!("签名 header 值非法: {e}")))?;
        signed.insert(header_name, header_value);
    }
    Ok(signed)
}

/// 最小 S3/R2 客户端：path-style REST（PUT/GET/DELETE/LIST），每请求经 [`sign_s3`] 手签。
///
/// secret key 持于 [`SecretString`]（Debug 脱敏）；手写 `Debug` 仅露 endpoint/bucket/region，绝不露 ak/sk。
pub struct S3Client {
    http: reqwest::Client,
    /// 无尾斜杠的端点（如 `http://localhost:9000` 或 `https://s3.us-east-1.amazonaws.com`）。
    endpoint: String,
    bucket: String,
    access_key: String,
    secret_key: SecretString,
    region: String,
}

impl std::fmt::Debug for S3Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // ak/sk 绝不入 Debug（凭证红线）。
        f.debug_struct("S3Client")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .finish_non_exhaustive()
    }
}

impl S3Client {
    /// 构造客户端（设总超时）。`endpoint` 尾斜杠会被去除。
    pub fn new(
        endpoint: &str,
        bucket: &str,
        access_key: &str,
        secret_key: &str,
        region: &str,
    ) -> Result<Self, RetentionError> {
        let http = reqwest::Client::builder()
            .timeout(S3_REQUEST_TIMEOUT)
            .build()
            .map_err(|e| RetentionError::Transport(e.without_url().to_string()))?;
        Ok(Self {
            http,
            endpoint: endpoint.trim_end_matches('/').to_string(),
            bucket: bucket.to_string(),
            access_key: access_key.to_string(),
            secret_key: SecretString::from(secret_key.to_string()),
            region: region.to_string(),
        })
    }

    /// 幂等确保 bucket 存在（path-style `PUT {endpoint}/{bucket}`，空 body 手签）。
    ///
    /// 主要供触库集成测试在临时 MinIO 上自建 bucket（testcontainers 起的 MinIO 不预建 bucket）；生产 bucket
    /// 由运维预置，本方法幂等无害、不改任何现有热路径。视 2xx **或** `409 Conflict`
    /// （`BucketAlreadyOwnedByYou` / `BucketAlreadyExists`）为成功——bucket 已在即达目的。
    pub async fn ensure_bucket(&self) -> Result<(), RetentionError> {
        let url = format!("{}/{}", self.endpoint, self.bucket);
        let signed = sign_s3(
            "PUT",
            &url,
            b"",
            &self.access_key,
            self.secret_key.expose_secret(),
            &self.region,
            &reqwest::header::HeaderMap::new(),
        )?;
        let resp = self
            .http
            .put(&url)
            .headers(signed)
            .send()
            .await
            .map_err(|e| RetentionError::Transport(e.without_url().to_string()))?;
        if resp.status().is_success() || resp.status() == reqwest::StatusCode::CONFLICT {
            Ok(())
        } else {
            Err(RetentionError::S3(format!(
                "PUT bucket {} -> {}",
                self.bucket,
                resp.status()
            )))
        }
    }

    /// path-style 对象 URL：`{endpoint}/{bucket}/{key}`（key 前导斜杠去重）。
    fn object_url(&self, key: &str) -> String {
        format!(
            "{}/{}/{}",
            self.endpoint,
            self.bucket,
            key.trim_start_matches('/')
        )
    }

    /// 上传对象（PUT）。`body` 既参与签名、又作请求体（签字节须与发送一致）。
    pub async fn put(
        &self,
        key: &str,
        body: Vec<u8>,
        content_type: &str,
    ) -> Result<(), RetentionError> {
        let url = self.object_url(key);
        let mut extra = reqwest::header::HeaderMap::new();
        extra.insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_str(content_type)
                .map_err(|e| RetentionError::S3(format!("非法 content-type: {e}")))?,
        );
        let signed = sign_s3(
            "PUT",
            &url,
            &body,
            &self.access_key,
            self.secret_key.expose_secret(),
            &self.region,
            &extra,
        )?;
        let resp = self
            .http
            .put(&url)
            .headers(signed)
            .body(body)
            .send()
            .await
            .map_err(|e| RetentionError::Transport(e.without_url().to_string()))?;
        if resp.status().is_success() {
            Ok(())
        } else {
            // 仅状态码，不回显响应体——与 GET/DELETE/LIST 一致 + 守 ADR 0003 防御性「错误体不入日志」。
            Err(RetentionError::S3(format!(
                "PUT {key} -> {}",
                resp.status()
            )))
        }
    }

    /// 取对象（GET）。`404` → `Ok(None)`（不存在，非错误，供 GDPR 幂等）。
    pub async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, RetentionError> {
        let url = self.object_url(key);
        let signed = sign_s3(
            "GET",
            &url,
            b"",
            &self.access_key,
            self.secret_key.expose_secret(),
            &self.region,
            &reqwest::header::HeaderMap::new(),
        )?;
        let resp = self
            .http
            .get(&url)
            .headers(signed)
            .send()
            .await
            .map_err(|e| RetentionError::Transport(e.without_url().to_string()))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(RetentionError::S3(format!(
                "GET {key} -> {}",
                resp.status()
            )));
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| RetentionError::Transport(e.without_url().to_string()))?;
        Ok(Some(bytes.to_vec()))
    }

    /// 取对象响应流（GET）。`404` → `Ok(None)`；成功响应体交由调用方流式转发，避免整对象进内存。
    pub async fn get_stream(&self, key: &str) -> Result<Option<reqwest::Response>, RetentionError> {
        let url = self.object_url(key);
        let signed = sign_s3(
            "GET",
            &url,
            b"",
            &self.access_key,
            self.secret_key.expose_secret(),
            &self.region,
            &reqwest::header::HeaderMap::new(),
        )?;
        let resp = self
            .http
            .get(&url)
            .headers(signed)
            .send()
            .await
            .map_err(|e| RetentionError::Transport(e.without_url().to_string()))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(RetentionError::S3(format!(
                "GET {key} -> {}",
                resp.status()
            )));
        }
        Ok(Some(resp))
    }

    /// 删对象（DELETE）。S3 对不存在的 key 也返 2xx（幂等）；`404` 一并视作已删（幂等无残留）。
    pub async fn delete(&self, key: &str) -> Result<(), RetentionError> {
        let url = self.object_url(key);
        let signed = sign_s3(
            "DELETE",
            &url,
            b"",
            &self.access_key,
            self.secret_key.expose_secret(),
            &self.region,
            &reqwest::header::HeaderMap::new(),
        )?;
        let resp = self
            .http
            .delete(&url)
            .headers(signed)
            .send()
            .await
            .map_err(|e| RetentionError::Transport(e.without_url().to_string()))?;
        if resp.status().is_success() || resp.status() == reqwest::StatusCode::NOT_FOUND {
            Ok(())
        } else {
            Err(RetentionError::S3(format!(
                "DELETE {key} -> {}",
                resp.status()
            )))
        }
    }

    /// 按前缀列**全部**对象 key（`GET /{bucket}?list-type=2&prefix=<prefix>`，解析 ListBucketResult XML）。
    /// **分页直至无残留**：S3 ListObjectsV2 单页上限 1000，截断时回 `NextContinuationToken`——本方法循环
    /// 续传直到末页，保证租户级 GDPR 删除拿到前缀下每一个对象（>1000 也不漏，兑现「无残留」，ADR 0003 D6）。
    /// 用 `url` crate 构 query 保证签名串与发送串一致。
    pub async fn list_prefix(&self, prefix: &str) -> Result<Vec<String>, RetentionError> {
        let mut keys = Vec::new();
        let mut continuation: Option<String> = None;
        loop {
            let mut u = reqwest::Url::parse(&format!("{}/{}", self.endpoint, self.bucket))
                .map_err(|e| RetentionError::S3(format!("非法 bucket URL: {e}")))?;
            {
                let mut qp = u.query_pairs_mut();
                qp.append_pair("list-type", "2");
                qp.append_pair("prefix", prefix);
                if let Some(token) = &continuation {
                    qp.append_pair("continuation-token", token);
                }
            }
            // 用 Url 的规范字符串同时喂签名与发送——杜绝 query 编码歧义导致的 SignatureDoesNotMatch。
            let url = u.to_string();
            let signed = sign_s3(
                "GET",
                &url,
                b"",
                &self.access_key,
                self.secret_key.expose_secret(),
                &self.region,
                &reqwest::header::HeaderMap::new(),
            )?;
            let resp = self
                .http
                .get(u)
                .headers(signed)
                .send()
                .await
                .map_err(|e| RetentionError::Transport(e.without_url().to_string()))?;
            if !resp.status().is_success() {
                return Err(RetentionError::S3(format!(
                    "LIST {prefix} -> {}",
                    resp.status()
                )));
            }
            let xml = resp
                .text()
                .await
                .map_err(|e| RetentionError::Transport(e.without_url().to_string()))?;
            keys.extend(parse_list_keys(&xml));
            match parse_next_continuation_token(&xml) {
                Some(token) => continuation = Some(token), // 还有下一页，带 token 续传
                None => break,                             // 末页（IsTruncated=false / 无 token）
            }
        }
        Ok(keys)
    }
}

/// 从 S3 `ListBucketResult` XML 抽取 `<Key>...</Key>`（最小手解析，零 xml 依赖）。
/// S3 XML 转义有限的实体（`&amp;`/`&lt;`/`&gt;`/`&quot;`/`&apos;`），逐个还原。
fn parse_list_keys(xml: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<Key>") {
        let after = &rest[start + "<Key>".len()..];
        match after.find("</Key>") {
            Some(end) => {
                keys.push(xml_unescape(&after[..end]));
                rest = &after[end + "</Key>".len()..];
            }
            None => break,
        }
    }
    keys
}

/// 抽 `<NextContinuationToken>...</NextContinuationToken>`（S3 仅在 `IsTruncated=true` 时回此元素）。
/// 有 → 还有下一页（带 token 续传）；无 → 末页。token 是 base64（无 XML 特殊字符），仍走 unescape 兜底。
fn parse_next_continuation_token(xml: &str) -> Option<String> {
    let start = xml.find("<NextContinuationToken>")? + "<NextContinuationToken>".len();
    let end = xml[start..].find("</NextContinuationToken>")?;
    let token = xml_unescape(xml[start..start + end].trim());
    (!token.is_empty()).then_some(token)
}

fn xml_unescape(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 空串的 SHA256（payload hash）——签名器对空 body 派生此值并签入 `x-amz-content-sha256`。
    const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    #[test]
    fn sign_s3_put_adds_sigv4_headers_without_manual_host() {
        let signed = sign_s3(
            "PUT",
            "http://minio:9000/bucket/org/2026/06/06/trace/request.json",
            b"",
            "AKIDEXAMPLE",
            "secretkey",
            "us-east-1",
            &reqwest::header::HeaderMap::new(),
        )
        .expect("签名应成功");

        let auth = signed
            .get("authorization")
            .expect("应有 authorization")
            .to_str()
            .unwrap();
        assert!(auth.starts_with("AWS4-HMAC-SHA256"), "SigV4 授权头: {auth}");
        assert!(
            auth.contains("/us-east-1/s3/aws4_request"),
            "credential scope 含 s3/us-east-1: {auth}"
        );
        assert!(signed.contains_key("x-amz-date"), "应有 x-amz-date");
        let sha = signed
            .get("x-amz-content-sha256")
            .expect("应有 content-sha256")
            .to_str()
            .unwrap();
        assert_eq!(sha, EMPTY_SHA256, "空 body 的 payload hash = 空串 SHA256");
        // 签名器从 URL 派生并签 host，但**不**把 host 作为新增 header 回吐（我们也不手设）。
        assert!(!signed.contains_key("host"), "不手设 host: {signed:?}");
    }

    #[test]
    fn sign_s3_preserves_business_headers_and_hashes_body() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "content-type",
            reqwest::header::HeaderValue::from_static("application/json"),
        );
        let signed = sign_s3(
            "PUT",
            "http://minio:9000/bucket/k",
            br#"{"hello":"world"}"#,
            "AK",
            "SK",
            "us-east-1",
            &headers,
        )
        .expect("签名应成功");

        assert_eq!(
            signed.get("content-type").unwrap().to_str().unwrap(),
            "application/json",
            "业务 header 须保留"
        );
        assert!(signed.contains_key("authorization"), "应有签名头");
        let sha = signed
            .get("x-amz-content-sha256")
            .unwrap()
            .to_str()
            .unwrap();
        assert_eq!(sha.len(), 64, "SHA256 hex 长 64: {sha}");
        assert_ne!(sha, EMPTY_SHA256, "非空 body 的 hash ≠ 空串 hash");
    }

    #[test]
    fn parse_list_keys_extracts_and_unescapes() {
        let xml = r#"<?xml version="1.0"?><ListBucketResult>
            <Contents><Key>org-1/2026/06/06/t1/request.json</Key><Size>10</Size></Contents>
            <Contents><Key>org-1/2026/06/06/t1/a&amp;b.json</Key></Contents>
        </ListBucketResult>"#;
        let keys = parse_list_keys(xml);
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0], "org-1/2026/06/06/t1/request.json");
        assert_eq!(keys[1], "org-1/2026/06/06/t1/a&b.json", "XML 实体应还原");
    }

    #[test]
    fn parse_list_keys_empty_when_no_keys() {
        assert!(parse_list_keys("<ListBucketResult></ListBucketResult>").is_empty());
    }

    #[test]
    fn parse_next_continuation_token_present_only_when_truncated() {
        let truncated = r#"<ListBucketResult>
            <IsTruncated>true</IsTruncated>
            <NextContinuationToken>1ueGcxLPRx1Tr/X=</NextContinuationToken>
            <Contents><Key>org/a.json</Key></Contents>
        </ListBucketResult>"#;
        assert_eq!(
            parse_next_continuation_token(truncated).as_deref(),
            Some("1ueGcxLPRx1Tr/X="),
            "截断页应抽出续传 token"
        );
        let last = r#"<ListBucketResult>
            <IsTruncated>false</IsTruncated>
            <Contents><Key>org/b.json</Key></Contents>
        </ListBucketResult>"#;
        assert_eq!(
            parse_next_continuation_token(last),
            None,
            "末页无续传 token → None（终止分页）"
        );
    }

    #[test]
    fn s3_client_debug_redacts_credentials() {
        let c = S3Client::new("http://m:9000/", "bkt", "AKID", "SUPERSECRET", "us-east-1").unwrap();
        let dbg = format!("{c:?}");
        assert!(!dbg.contains("AKID"), "access_key 不得入 Debug: {dbg}");
        assert!(
            !dbg.contains("SUPERSECRET"),
            "secret_key 不得入 Debug: {dbg}"
        );
        assert!(dbg.contains("bkt"), "bucket 可见便于排错: {dbg}");
    }

    #[test]
    fn s3_object_url_is_path_style() {
        let c = S3Client::new("http://m:9000/", "bkt", "a", "b", "us-east-1").unwrap();
        assert_eq!(
            c.object_url("/org/2026/k.json"),
            "http://m:9000/bkt/org/2026/k.json",
            "path-style + 去前导斜杠"
        );
    }

    /// F2：传输错误（连接失败）经 `without_url` 脱敏——错误串不含 endpoint/bucket（0 明文红线）。
    /// 指向不可达端口（连接拒绝快速失败，不触 30s 超时），bucket 取可识别串以坐实未泄露。
    #[tokio::test]
    async fn s3_transport_error_redacts_url() {
        let c = S3Client::new(
            "http://127.0.0.1:1",
            "secret-bucket-xyz",
            "ak",
            "sk",
            "us-east-1",
        )
        .unwrap();
        let err = c
            .put("org/k.json", b"x".to_vec(), "application/json")
            .await
            .expect_err("不可达端点应失败");
        let s = err.to_string();
        assert!(
            !s.contains("secret-bucket-xyz"),
            "传输错误不得含 bucket/URL: {s}"
        );
        assert!(!s.contains("127.0.0.1:1"), "传输错误不得含 endpoint: {s}");
    }
}
