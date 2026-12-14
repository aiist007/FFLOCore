//! 最小 ClickHouse HTTP 客户端（reqwest），镜像 TZ `ProductionClickHouseClient` 的安全/请求范式
//! （不链接 TZ）。本 task（1.3）先落 URL sanitize（凭证剥离）；客户端 I/O 由 task 1.4 续上。
//!
//! 凭证红线：`user:pass` 从连接串解析后**剥离**入 sanitized URL（baked `?database=`），凭证转 HTTP
//! header（`X-ClickHouse-User` / `X-ClickHouse-Key`，key 标 sensitive）——绝不入 URL / 日志 / 错误体。

use crate::error::RetentionError;

/// 连接串解析产物：sanitized URL（无凭证、`?database=<db>`）+ 拆出的 user/pass/db。
pub(crate) struct ChUrlParts {
    /// 无 `user:pass`、path 清空、挂 `?database=<db>` 的 URL。
    pub(crate) sanitized_url: String,
    pub(crate) user: Option<String>,
    pub(crate) password: Option<String>,
    pub(crate) database: String,
}

/// 解析 CH 连接串：剥离凭证、提取库名（缺省 `default`）、限 http/https（拒原生 `clickhouse://`）。
pub(crate) fn sanitize_clickhouse_url(raw: &str) -> Result<ChUrlParts, RetentionError> {
    let mut u = url::Url::parse(raw).map_err(|e| RetentionError::BadUrl(e.to_string()))?;
    if !matches!(u.scheme(), "http" | "https") {
        return Err(RetentionError::BadUrl(format!(
            "仅支持 http/https，得到 {}",
            u.scheme()
        )));
    }
    // url crate 的 username()/password() 返 percent-encoded → 解码还原真实凭证。
    let user = (!u.username().is_empty()).then(|| pct_decode(u.username()));
    let password = u.password().map(pct_decode);
    let database = {
        let p = u.path().trim_start_matches('/');
        if p.is_empty() {
            "default".to_string()
        } else {
            p.to_string()
        }
    };
    // 剥离凭证 + path，挂 ?database=（set_username/set_password 对 http 必成功）。
    let _ = u.set_username("");
    let _ = u.set_password(None);
    u.set_path("");
    u.query_pairs_mut()
        .clear()
        .append_pair("database", &database);
    Ok(ChUrlParts {
        sanitized_url: u.to_string(),
        user,
        password,
        database,
    })
}

fn pct_decode(s: &str) -> String {
    percent_encoding::percent_decode_str(s)
        .decode_utf8_lossy()
        .into_owned()
}

/// CH HTTP 请求总超时（含 INSERT / DDL / SELECT / ping）。绑死「配了但无响应的 CH 端点」——
/// 否则 reqwest 默认无总超时：bootstrap `ensure_table().await` 会挂启动、spawned 写会无限堆积，
/// 破坏「旁路非阻塞、写失败仅 warn」契约（codex P2）。超时即 `Transport` 错 → sink 层 warn 丢弃。
const CH_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// 最小 CH HTTP 客户端：`INSERT … FORMAT JSONEachRow` / 任意 SQL / `/ping` / 建表。
///
/// 镜像 TZ `production_clickhouse_client.rs`：凭证经 header（key sensitive）、空行短路、
/// 服务端 `async_insert` 批量 + 落盘确认。本客户端**无自动重试**（TZ 亦无）——传输错误上抛、
/// sink 层 `warn!` 吞掉（对内最终一致）；所有请求受 [`CH_REQUEST_TIMEOUT`] 总超时约束。
pub struct ClickHouseClient {
    http: reqwest::Client,
    /// sanitized + `?database=<db>`；INSERT / SQL 均 POST 此 URL。
    insert_url: String,
    /// `<base>/ping`（无 query）。
    ping_url: String,
}

impl ClickHouseClient {
    /// 从连接串构造：剥离凭证入 sensitive header、baked `?database=`、设连接池/keepalive 超时。
    pub fn from_url(raw: &str) -> Result<Self, RetentionError> {
        let parts = sanitize_clickhouse_url(raw)?;
        let mut headers = reqwest::header::HeaderMap::new();
        if let Some(user) = &parts.user {
            headers.insert(
                "X-ClickHouse-User",
                reqwest::header::HeaderValue::from_str(user)
                    .map_err(|e| RetentionError::BadUrl(e.to_string()))?,
            );
        }
        if let Some(pass) = &parts.password {
            let mut hv = reqwest::header::HeaderValue::from_str(pass)
                .map_err(|e| RetentionError::BadUrl(e.to_string()))?;
            hv.set_sensitive(true); // 从日志 / Debug 脱敏
            headers.insert("X-ClickHouse-Key", hv);
        }
        let http = reqwest::Client::builder()
            .default_headers(headers)
            .timeout(CH_REQUEST_TIMEOUT) // 总超时：所有请求（INSERT/DDL/SELECT/ping）封顶，绝不无限挂
            .pool_idle_timeout(std::time::Duration::from_secs(2))
            .tcp_keepalive(Some(std::time::Duration::from_secs(60)))
            .build()
            .map_err(|e| RetentionError::Transport(e.without_url().to_string()))?;
        // ping url = sanitized base，path=/ping，无 query。
        let mut ping = url::Url::parse(&parts.sanitized_url)
            .map_err(|e| RetentionError::BadUrl(e.to_string()))?;
        ping.set_query(None);
        ping.set_path("/ping");
        // 仅库名（无凭证）——启动期诊断 + 消费已解析的 database 字段。
        tracing::debug!(database = %parts.database, "ClickHouse 留存客户端就绪");
        Ok(Self {
            http,
            insert_url: parts.sanitized_url,
            ping_url: ping.to_string(),
        })
    }

    /// 批量插入 JSONEachRow 行。空切片短路（不发空 INSERT）。
    ///
    /// `table` 限 `&'static str`（编译期字面量）——表名直接拼进 SQL、不参数化，
    /// 收成静态串杜绝运行期外部输入流入表名位置（防未来误用 / SQL 注入面）。
    pub async fn insert_json_each_row(
        &self,
        table: &'static str,
        rows: &[String],
    ) -> Result<(), RetentionError> {
        if rows.is_empty() {
            return Ok(()); // 空短路
        }
        let body = format!(
            "INSERT INTO {table}\nSETTINGS async_insert=1, wait_for_async_insert=1, date_time_input_format='best_effort'\nFORMAT JSONEachRow\n{}",
            rows.join("\n")
        );
        self.post_expect_ok(body).await
    }

    /// 执行任意 SQL（DDL / DELETE / …），POST body=SQL。
    pub async fn execute(&self, sql: String) -> Result<(), RetentionError> {
        self.post_expect_ok(sql).await
    }

    async fn post_expect_ok(&self, body: String) -> Result<(), RetentionError> {
        let resp = self
            .http
            .post(&self.insert_url)
            .body(body)
            .send()
            .await
            .map_err(|e| RetentionError::Transport(e.without_url().to_string()))?;
        if resp.status() == reqwest::StatusCode::OK {
            Ok(())
        } else {
            // 错误体来自 CH 服务端、已无凭证（凭证在 header、未回显）。
            let err = resp.text().await.unwrap_or_default();
            Err(RetentionError::Clickhouse(err))
        }
    }

    /// 健康检查：`GET <base>/ping` 2xx（受客户端总超时 [`CH_REQUEST_TIMEOUT`] 约束）。
    pub async fn ping(&self) -> Result<(), RetentionError> {
        let resp = self
            .http
            .get(&self.ping_url)
            .send()
            .await
            .map_err(|e| RetentionError::Transport(e.without_url().to_string()))?;
        if resp.status().is_success() {
            Ok(())
        } else {
            Err(RetentionError::Clickhouse("ping 非 2xx".into()))
        }
    }

    /// 幂等建表（启动期跑一次）+ 增列迁移（审计 F11）。迁移必须在任何 INSERT 前完成——sink 仅在
    /// `ensure_table` 成功后启用，且 CH `input_format_skip_unknown_fields=0` 下行带新字段、表缺列即拒。
    pub async fn ensure_table(&self) -> Result<(), RetentionError> {
        self.execute(INFERENCE_RECORDS_DDL.to_string()).await?;
        // 旧表补列（新表 CREATE 已含列 → IF NOT EXISTS no-op）；旧行取 DEFAULT 0 = 按「未脱敏」对待
        // （fail-closed：增列前无从证明已脱敏，绝不高估）。
        self.execute(REDACTED_AT_CAPTURE_MIGRATION.to_string())
            .await?;
        // P5.2b·F9.3.2：去重指纹列（旧行 DEFAULT '' → 去重报告排除空指纹，绝不把未算指纹的旧行误聚成簇）。
        self.execute(PROMPT_FINGERPRINT_MIGRATION.to_string())
            .await?;
        // 客户端会话/子代理身份列（旧行 DEFAULT '' → per-session 聚合须排除空 session_id）。
        self.execute(CLIENT_IDENTITY_MIGRATION.to_string()).await?;
        // 首字延迟列（旧行 NULL = 诚实「增列前未采」，**不写 0**——0ms 会被读成「首字瞬时到达」）。
        self.execute(TTFT_MIGRATION.to_string()).await
    }

    /// 执行 SQL 并返回响应 body 文本（SELECT 读取；POST body=SQL）。供 e2e 断言用。
    pub async fn query_text(&self, sql: String) -> Result<String, RetentionError> {
        let resp = self
            .http
            .post(&self.insert_url)
            .body(sql)
            .send()
            .await
            .map_err(|e| RetentionError::Transport(e.without_url().to_string()))?;
        if resp.status() == reqwest::StatusCode::OK {
            resp.text()
                .await
                .map_err(|e| RetentionError::Transport(e.without_url().to_string()))
        } else {
            let err = resp.text().await.unwrap_or_default();
            Err(RetentionError::Clickhouse(err))
        }
    }

    /// 把参数绑成 CH HTTP `param_<name>=<value>` 查询串挂到 `insert_url`（已含 `?database=`）。
    /// **注入防线**：值经 `url` crate percent-encode 入 query，SQL 里以 `{name:Type}` 类型化引用、
    /// 由 CH 服务端绑定——org_id/trace_id 等绝不字符串拼接进 SQL（GDPR scoped DELETE 的命脉，ADR 0003 D6）。
    fn url_with_params(&self, params: &[(&str, &str)]) -> Result<reqwest::Url, RetentionError> {
        let mut u = reqwest::Url::parse(&self.insert_url)
            .map_err(|e| RetentionError::BadUrl(e.to_string()))?;
        {
            let mut qp = u.query_pairs_mut();
            for (k, v) in params {
                qp.append_pair(&format!("param_{k}"), v);
            }
        }
        Ok(u)
    }

    /// 执行**参数化** SQL（DELETE 等写动作），值经 [`url_with_params`](Self::url_with_params) 类型绑定防注入。
    /// `200`=成功，否则 CH 服务端错误体（已无凭证）即错。供 GDPR lightweight scoped 删除用（受默认
    /// [`CH_REQUEST_TIMEOUT`] 10s 约束——掩码删除快，足够）。
    pub async fn post_with_params(
        &self,
        sql: &str,
        params: &[(&str, &str)],
    ) -> Result<(), RetentionError> {
        self.post_with_params_inner(sql, params, None).await
    }

    /// 同 [`post_with_params`](Self::post_with_params)，但以 `timeout` **覆盖**客户端默认 10s 总超时。
    /// 供 hard-erase 的 `ALTER TABLE … DELETE … mutations_sync=2`——该 mutation **阻塞至物理擦除完成**，
    /// 大租户可能远超 10s；用默认会让「服务端仍在跑」的 mutation 误报客户端超时失败（codex/对抗复核）。
    /// 即便如此仍有上界：超 `timeout` 后 mutation 仍在 CH 端继续，调用方须把超时视作「已提交、待完成」、
    /// 事后以 count 复核，而非确定性失败。
    pub async fn post_with_params_with_timeout(
        &self,
        sql: &str,
        params: &[(&str, &str)],
        timeout: std::time::Duration,
    ) -> Result<(), RetentionError> {
        self.post_with_params_inner(sql, params, Some(timeout))
            .await
    }

    async fn post_with_params_inner(
        &self,
        sql: &str,
        params: &[(&str, &str)],
        timeout: Option<std::time::Duration>,
    ) -> Result<(), RetentionError> {
        let url = self.url_with_params(params)?;
        let mut req = self.http.post(url).body(sql.to_string());
        if let Some(t) = timeout {
            req = req.timeout(t); // 覆盖客户端默认总超时（mutation 阻塞远超 10s）
        }
        let resp = req
            .send()
            .await
            .map_err(|e| RetentionError::Transport(e.without_url().to_string()))?;
        if resp.status() == reqwest::StatusCode::OK {
            Ok(())
        } else {
            Err(RetentionError::Clickhouse(
                resp.text().await.unwrap_or_default(),
            ))
        }
    }

    /// 执行**参数化** SELECT 并返回响应 body 文本（GDPR trace 级先读 S3 引用 key；计数断言）。
    /// 值绑定同 [`post_with_params`](Self::post_with_params)（防注入）。
    pub async fn query_with_params(
        &self,
        sql: &str,
        params: &[(&str, &str)],
    ) -> Result<String, RetentionError> {
        let url = self.url_with_params(params)?;
        let resp = self
            .http
            .post(url)
            .body(sql.to_string())
            .send()
            .await
            .map_err(|e| RetentionError::Transport(e.without_url().to_string()))?;
        if resp.status() == reqwest::StatusCode::OK {
            resp.text()
                .await
                .map_err(|e| RetentionError::Transport(e.without_url().to_string()))
        } else {
            Err(RetentionError::Clickhouse(
                resp.text().await.unwrap_or_default(),
            ))
        }
    }
}

/// `inference_records` DDL（ADR 0003 §D5）。MergeTree·按天分区·低基数枚举·缺价 `Nullable`·TTL 整 part 丢。
pub const INFERENCE_RECORDS_DDL: &str = r#"CREATE TABLE IF NOT EXISTS inference_records
(
    org_id String CODEC(ZSTD(1)),
    ts DateTime64(3, 'UTC') CODEC(Delta, ZSTD(1)),
    trace_id String CODEC(ZSTD(1)),
    request_id String CODEC(ZSTD(1)),
    team_id String CODEC(ZSTD(1)),
    project_id String CODEC(ZSTD(1)),
    virtual_key_id String CODEC(ZSTD(1)),
    model LowCardinality(String),
    provider LowCardinality(String),
    finish_reason LowCardinality(String),
    streaming UInt8,
    input_tokens UInt64,
    output_tokens UInt64,
    reasoning_tokens UInt64,
    cached_tokens UInt64,
    cache_write_tokens UInt64,
    cost_usd Nullable(Decimal(18, 9)),
    latency_ms Nullable(UInt32),
    ttft_ms Nullable(UInt32),
    route_decision String,
    retention_tier LowCardinality(String),
    req_s3_key String,
    resp_s3_key String,
    thinking_s3_key String,
    redacted_at_capture UInt8 DEFAULT 0,
    prompt_fingerprint String DEFAULT '',
    session_id String DEFAULT '',
    subagent String DEFAULT ''
)
ENGINE = MergeTree
PARTITION BY toYYYYMMDD(ts)
ORDER BY (org_id, toStartOfHour(ts), trace_id)
TTL toDateTime(ts) + INTERVAL 90 DAY
SETTINGS ttl_only_drop_parts = 1, index_granularity = 8192"#;

/// 审计 F11 增列迁移：已有部署的表无 `redacted_at_capture` 列（`IF NOT EXISTS` 幂等）。
/// 旧行 DEFAULT 0 = 诚实「未知按未脱敏」——reader 据此绝不对增列前的内容声称已脱敏。
pub const REDACTED_AT_CAPTURE_MIGRATION: &str = "ALTER TABLE inference_records \
     ADD COLUMN IF NOT EXISTS redacted_at_capture UInt8 DEFAULT 0";

/// P5.2b·F9.3.2 去重增列迁移：已有部署的表无 `prompt_fingerprint` 列（`IF NOT EXISTS` 幂等）。
/// 旧行 DEFAULT '' = 诚实「增列前无从补算指纹」——去重报告据 `prompt_fingerprint != ''` 排除空指纹行
/// （绝不把一批「未算指纹」的旧行误聚成一个巨型「重复簇」）。本期**唯一** additive schema 变更（ADR 0012 §6 ④）。
pub const PROMPT_FINGERPRINT_MIGRATION: &str = "ALTER TABLE inference_records \
     ADD COLUMN IF NOT EXISTS prompt_fingerprint String DEFAULT ''";

/// 客户端会话/子代理身份增列迁移（`IF NOT EXISTS` 幂等；additive，不动 ORDER BY / 分区）。
/// 旧行 DEFAULT '' = 诚实「增列前无从补采」——per-session 聚合须 `session_id != ''` 排除空值
///（同 `prompt_fingerprint` 纪律：绝不把一批「没身份」的旧行聚成一个巨型假会话）。
///
/// 两列**都用 `String`、都不用 `LowCardinality`**：值由客户端直接提供、网关不做白名单校验，
/// 故基数无任何强制上界（会话数随时间无上界；`subagent` 虽**通常**是少量固定名字，但没有东西拦着
/// 客户端逐请求发不同值）。LowCardinality 一旦被高基数写坏，字典退化成全表唯一值、更慢更占。
pub const CLIENT_IDENTITY_MIGRATION: &str = "ALTER TABLE inference_records \
     ADD COLUMN IF NOT EXISTS session_id String DEFAULT '', \
     ADD COLUMN IF NOT EXISTS subagent String DEFAULT ''";

/// 首字延迟增列迁移（`IF NOT EXISTS` 幂等；additive，不动 ORDER BY / 分区）。
/// 旧行留 **NULL** 而非 DEFAULT 0：`0` 在指标语义上是「首字瞬时到达」，会污染 p50/p95 的分母；
/// NULL 才是「增列前未采」的诚实表达（同 `cost_usd` 的 `NULL ≠ 0` 纪律）。
pub const TTFT_MIGRATION: &str =
    "ALTER TABLE inference_records ADD COLUMN IF NOT EXISTS ttft_ms Nullable(UInt32)";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_creds_into_headers_and_extracts_db() {
        let p = sanitize_clickhouse_url("http://writer:s3cr3t@ch.internal:8123/fflocore").unwrap();
        assert_eq!(p.user.as_deref(), Some("writer"));
        assert_eq!(p.password.as_deref(), Some("s3cr3t"));
        assert_eq!(p.database, "fflocore");
        // sanitized url 不得含 user:pass，且带 ?database=
        assert!(!p.sanitized_url.contains("s3cr3t"));
        assert!(!p.sanitized_url.contains("writer"));
        assert!(p.sanitized_url.contains("database=fflocore"));
    }

    #[test]
    fn sanitize_defaults_db_and_rejects_non_http() {
        let p = sanitize_clickhouse_url("http://ch:8123/").unwrap();
        assert_eq!(p.database, "default");
        assert!(sanitize_clickhouse_url("clickhouse://ch:9000/db").is_err()); // 拒原生 scheme
    }

    #[test]
    fn sanitize_percent_decodes_special_chars_in_creds() {
        // 含 @ 的密码须 percent-encode 入串（p%40ss = p@ss），解析后还原。
        let p = sanitize_clickhouse_url("http://a%40b:p%40ss@h:8123/db").unwrap();
        assert_eq!(p.user.as_deref(), Some("a@b"));
        assert_eq!(p.password.as_deref(), Some("p@ss"));
    }

    #[test]
    fn url_with_params_appends_param_prefix_and_preserves_database() {
        let ch = ClickHouseClient::from_url("http://writer:pw@ch:8123/fflocore").unwrap();
        let u = ch
            .url_with_params(&[("org", "acme"), ("tid", "trace-1")])
            .unwrap();
        let q = u.query().unwrap();
        assert!(q.contains("database=fflocore"), "保留 ?database=: {q}");
        assert!(q.contains("param_org=acme"), "org 绑成 param_org: {q}");
        assert!(q.contains("param_tid=trace-1"), "tid 绑成 param_tid: {q}");
    }

    #[test]
    fn url_with_params_percent_encodes_injection_attempt() {
        // 注入防线：恶意值里的 SQL 元字符 / 分隔符进 query 时被 percent-encode，
        // 绝不破坏 query 结构、更不会落进 SQL（SQL 里只有 {name:Type} 占位）。
        let ch = ClickHouseClient::from_url("http://ch:8123/db").unwrap();
        let evil = "x' OR 1=1; DROP TABLE inference_records--&param_org=y";
        let u = ch.url_with_params(&[("org", evil)]).unwrap();
        let q = u.query().unwrap();
        // 单引号、分号、& 均被编码；不产生第二个 param_org（注入被中和）。
        assert!(q.contains("param_org=x%27"), "单引号应 percent-encode: {q}");
        assert_eq!(
            q.matches("param_org=").count(),
            1,
            "注入值里的 &param_org= 不得分裂出第二个参数: {q}"
        );
    }
}
