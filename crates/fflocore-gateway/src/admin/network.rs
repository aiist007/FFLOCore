//! `admin::network` —— 局域网 HTTPS 域名一键同步：探测本机非回环网卡 IPv4 + 写 Cloudflare DNS A 记录。
//!
//! 背景（docs/deployment.md §6.2）：局域网 HTTPS 接入靠 DNS-01，A 记录须手动指向网关主机局域网 IP；
//! 主机多网卡（Wi-Fi/有线）、DHCP 又会让 IP 漂移，纯手改 Cloudflare 控制台容易「改错网卡/漏改」（真发生过：
//! DHCP 换 IP 后忘改记录，局域网设备连不上，见记忆 `lan-https-caddy-dns01-cloudflare`）。这里给一条
//! 「探测候选 IP → 管理员确认 → 一键写 DNS」的路径，减少手抄错误面，但选哪个 IP 仍由管理员决定
//! （多网卡时机器没法替人猜该用哪一张，猜错静默生效比报错更危险）。
use super::*;
use std::net::Ipv4Addr;
use std::time::Duration;

const CLOUDFLARE_API_BASE: &str = "https://api.cloudflare.com/client/v4";

/// `GET /admin/network/local-ips` 出参元素：本机一张非回环网卡的 IPv4。
#[derive(Debug, Serialize)]
pub struct LocalIpCandidate {
    /// 网卡名（如 `en0`/`en10`），供管理员分辨 Wi-Fi/有线/虚拟网卡——同一网段可能有多张卡，
    /// 机器没法替人猜该用哪个（見上）。
    pub interface: String,
    pub ip: String,
}

/// `GET /admin/network/local-ips`：列本机所有非回环 IPv4 候选。纯读本机网卡表，无网络调用。
pub async fn get_local_ips() -> Json<Vec<LocalIpCandidate>> {
    let candidates = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|iface| !iface.is_loopback())
        .filter_map(|iface| match iface.ip() {
            std::net::IpAddr::V4(v4) => Some(LocalIpCandidate {
                interface: iface.name,
                ip: v4.to_string(),
            }),
            std::net::IpAddr::V6(_) => None,
        })
        .collect();
    Json(candidates)
}

/// `POST /admin/network/cloudflare-dns-sync` 入参。
#[derive(Debug, Deserialize)]
pub struct CloudflareDnsSyncRequest {
    /// 完整域名（如 `fflocore.fflo.ai`）——用于逐级剥离最左 label 探测归属 zone。
    pub domain: String,
    /// 目标 IPv4（管理员从 [`get_local_ips`] 候选里选定的）。
    pub ip: String,
}

/// `POST /admin/network/cloudflare-dns-sync` 出参。
#[derive(Debug, Serialize)]
pub struct CloudflareDnsSyncResponse {
    pub zone_id: String,
    pub zone_name: String,
    pub record_id: String,
    /// `true` = 该域名此前没有 A 记录、本次新建；`false` = 改的已有记录。
    pub created: bool,
    pub content: String,
}

#[derive(Deserialize)]
struct CfError {
    message: String,
}

#[derive(Deserialize)]
struct CfListEnvelope<T> {
    success: bool,
    #[serde(default)]
    errors: Vec<CfError>,
    #[serde(default)]
    result: Vec<T>,
}

#[derive(Deserialize)]
struct CfSingleEnvelope<T> {
    success: bool,
    #[serde(default)]
    errors: Vec<CfError>,
    result: Option<T>,
}

#[derive(Deserialize, Default)]
struct CfZone {
    id: String,
    name: String,
}

#[derive(Deserialize, Default)]
struct CfDnsRecord {
    id: String,
}

fn cf_errors_message(errors: &[CfError]) -> String {
    if errors.is_empty() {
        "Cloudflare 未给出具体错误信息".to_string()
    } else {
        errors
            .iter()
            .map(|e| e.message.as_str())
            .collect::<Vec<_>>()
            .join("; ")
    }
}

fn cf_client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(4))
        .timeout(Duration::from_secs(10))
        // 固定 api.cloudflare.com、无用户可控 URL，SSRF 面为零；禁跟随重定向仅为一致性卫生
        // （同 discovery EndpointProber 惯例），非该端点强需求。
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("fflocore-gateway/", env!("CARGO_PKG_VERSION")))
        .build()
}

/// 从完整域名逐级剥离最左 label 试探 zone 归属——Cloudflare `/zones?name=` 只精确匹配 zone 名，
/// 不认子域名（`fflocore.fflo.ai` 查不到，得查 `fflo.ai`）。先试域名本身（覆盖「LAN_HTTPS_DOMAIN
/// 直接填 zone 顶点」这种没有子域名前缀的配置），查不到再逐次去掉最左一段，直到只剩两段为止，
/// 不试单段（TLD 不可能是 zone 名，试了也白试）。
fn zone_candidates(domain: &str) -> Vec<String> {
    let labels: Vec<&str> = domain.split('.').filter(|s| !s.is_empty()).collect();
    let stop = labels.len().saturating_sub(1);
    (0..stop).map(|skip| labels[skip..].join(".")).collect()
}

async fn find_zone(
    client: &reqwest::Client,
    token: &str,
    domain: &str,
) -> Result<CfZone, AdminError> {
    for candidate in zone_candidates(domain) {
        let resp = client
            .get(format!("{CLOUDFLARE_API_BASE}/zones"))
            .query(&[("name", candidate.as_str())])
            .bearer_auth(token)
            .send()
            .await
            .map_err(|e| {
                AdminError::with_status(
                    StatusCode::BAD_GATEWAY,
                    format!("Cloudflare zones 查询失败: {e}"),
                )
            })?;
        let parsed: CfListEnvelope<CfZone> = resp.json().await.map_err(|e| {
            AdminError::with_status(
                StatusCode::BAD_GATEWAY,
                format!("Cloudflare zones 响应解析失败: {e}"),
            )
        })?;
        if !parsed.success {
            return Err(AdminError::with_status(
                StatusCode::BAD_GATEWAY,
                format!(
                    "Cloudflare zones 查询报错: {}",
                    cf_errors_message(&parsed.errors)
                ),
            ));
        }
        if let Some(zone) = parsed.result.into_iter().next() {
            return Ok(zone);
        }
    }
    Err(AdminError::with_status(
        StatusCode::NOT_FOUND,
        format!(
            "域名 {domain} 在此 Cloudflare 账号下找不到归属 zone（token 需有 Zone Read 权限，且该域名要在 token 可见的账号内）"
        ),
    ))
}

/// `POST /admin/network/cloudflare-dns-sync`（superadmin）：给定完整域名 + 目标 IP，找归属 zone、找/建
/// A 记录、写入新 IP，并落 append-only 审计（同 genmedia/overlay 等平台级强写端点口径——DNS 指向被谁改到
/// 哪个 IP，事后必须可追溯）。
///
/// ⚠️ **只对裸机部署（docs/deployment.md §6.2）有意义**：容器化部署（`docker-compose.prod.yml`）下
/// [`get_local_ips`] 探测到的是**容器网络 namespace 内**的地址（如 Docker bridge `eth0`），不是宿主机
/// LAN IP，选它同步会把 DNS 指向局域网设备连不到的地址（codex 复核 P2）——本按钮不做部署形态探测/拦截，
/// 管理员需自行确认是在裸机场景使用（同该场景其余手动步骤一样，没有自动兜底）。
pub async fn sync_cloudflare_dns(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Json(req): Json<CloudflareDnsSyncRequest>,
) -> Result<Json<CloudflareDnsSyncResponse>, AdminError> {
    let result = sync_cloudflare_dns_inner(&req).await;
    let audit_result = match &result {
        Ok(_) => AuditResult::Ok,
        Err(e) => AuditResult::Error(e.message.clone()),
    };
    audit_admin_action(
        &state,
        "network.cloudflare_dns_sync",
        Some(format!("domain={} ip={}", req.domain.trim(), req.ip)),
        audit_result,
        actor.as_str(),
    )
    .await;
    result.map(Json)
}

/// **只支持 DNS-only（`proxied=false`）**——局域网 HTTPS 场景若走 Cloudflare 代理会返回其边缘 IP，
/// 局域网设备连不上（同 docs/deployment.md §6.2 既有约束）；新建/更新记录均强制不代理（codex 复核 P2：
/// 若已有记录原本 `proxied=true` 只改 `content` 不改这个开关，端点会报「成功」但客户端仍解析到 Cloudflare
/// 边缘 IP、局域网连不上——本按钮唯一用途就是让 LAN HTTPS 生效，不是通用 DNS 编辑器，强制关代理是本按钮
/// 语义的一部分，不是「悄悄改了管理员的设置」）。
async fn sync_cloudflare_dns_inner(
    req: &CloudflareDnsSyncRequest,
) -> Result<CloudflareDnsSyncResponse, AdminError> {
    let token = fflocore_config::secret_env("FFLOCORE_CLOUDFLARE_API_TOKEN").ok_or_else(|| {
        AdminError::with_status(
            StatusCode::SERVICE_UNAVAILABLE,
            "网关未配置 FFLOCORE_CLOUDFLARE_API_TOKEN（或 _FILE），无法调用 Cloudflare API"
                .to_string(),
        )
    })?;
    let domain = req.domain.trim().to_string();
    if domain.is_empty() {
        return Err(AdminError::with_status(
            StatusCode::BAD_REQUEST,
            "domain 不能为空".to_string(),
        ));
    }
    req.ip.parse::<Ipv4Addr>().map_err(|_| {
        AdminError::with_status(StatusCode::BAD_REQUEST, format!("{} 不是合法 IPv4", req.ip))
    })?;

    let client =
        cf_client().map_err(|e| AdminError::internal(format!("构建 HTTP 客户端失败: {e}")))?;
    let zone = find_zone(&client, &token, &domain).await?;

    let list_resp = client
        .get(format!(
            "{CLOUDFLARE_API_BASE}/zones/{}/dns_records",
            zone.id
        ))
        .query(&[("name", domain.as_str()), ("type", "A")])
        .bearer_auth(&token)
        .send()
        .await
        .map_err(|e| {
            AdminError::with_status(
                StatusCode::BAD_GATEWAY,
                format!("Cloudflare dns_records 查询失败: {e}"),
            )
        })?;
    let existing: CfListEnvelope<CfDnsRecord> = list_resp.json().await.map_err(|e| {
        AdminError::with_status(
            StatusCode::BAD_GATEWAY,
            format!("Cloudflare dns_records 响应解析失败: {e}"),
        )
    })?;
    if !existing.success {
        return Err(AdminError::with_status(
            StatusCode::BAD_GATEWAY,
            format!(
                "Cloudflare dns_records 查询报错: {}",
                cf_errors_message(&existing.errors)
            ),
        ));
    }

    let (record_id, created) = if let Some(rec) = existing.result.into_iter().next() {
        let resp = client
            .patch(format!(
                "{CLOUDFLARE_API_BASE}/zones/{}/dns_records/{}",
                zone.id, rec.id
            ))
            .bearer_auth(&token)
            .json(&serde_json::json!({ "content": req.ip, "proxied": false }))
            .send()
            .await
            .map_err(|e| {
                AdminError::with_status(
                    StatusCode::BAD_GATEWAY,
                    format!("Cloudflare 记录更新失败: {e}"),
                )
            })?;
        let parsed: CfSingleEnvelope<CfDnsRecord> = resp.json().await.map_err(|e| {
            AdminError::with_status(
                StatusCode::BAD_GATEWAY,
                format!("Cloudflare 更新响应解析失败: {e}"),
            )
        })?;
        if !parsed.success {
            return Err(AdminError::with_status(
                StatusCode::BAD_GATEWAY,
                format!(
                    "Cloudflare 记录更新报错: {}",
                    cf_errors_message(&parsed.errors)
                ),
            ));
        }
        (rec.id, false)
    } else {
        let resp = client
            .post(format!(
                "{CLOUDFLARE_API_BASE}/zones/{}/dns_records",
                zone.id
            ))
            .bearer_auth(&token)
            .json(&serde_json::json!({
                "type": "A",
                "name": domain,
                "content": req.ip,
                "ttl": 300,
                "proxied": false,
            }))
            .send()
            .await
            .map_err(|e| {
                AdminError::with_status(
                    StatusCode::BAD_GATEWAY,
                    format!("Cloudflare 记录创建失败: {e}"),
                )
            })?;
        let parsed: CfSingleEnvelope<CfDnsRecord> = resp.json().await.map_err(|e| {
            AdminError::with_status(
                StatusCode::BAD_GATEWAY,
                format!("Cloudflare 创建响应解析失败: {e}"),
            )
        })?;
        if !parsed.success {
            return Err(AdminError::with_status(
                StatusCode::BAD_GATEWAY,
                format!(
                    "Cloudflare 记录创建报错: {}",
                    cf_errors_message(&parsed.errors)
                ),
            ));
        }
        let rec = parsed
            .result
            .ok_or_else(|| AdminError::internal("Cloudflare 创建响应缺 result".to_string()))?;
        (rec.id, true)
    };

    Ok(CloudflareDnsSyncResponse {
        zone_id: zone.id,
        zone_name: zone.name,
        record_id,
        created,
        content: req.ip.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zone_candidates_three_labels_tries_full_domain_then_two_label_suffix() {
        assert_eq!(
            zone_candidates("fflocore.fflo.ai"),
            vec!["fflocore.fflo.ai".to_string(), "fflo.ai".to_string()]
        );
    }

    #[test]
    fn zone_candidates_two_labels_tries_itself() {
        assert_eq!(zone_candidates("fflo.ai"), vec!["fflo.ai".to_string()]);
    }

    #[test]
    fn zone_candidates_four_labels_walks_up_from_full_domain() {
        assert_eq!(
            zone_candidates("a.b.fflo.ai"),
            vec![
                "a.b.fflo.ai".to_string(),
                "b.fflo.ai".to_string(),
                "fflo.ai".to_string()
            ]
        );
    }

    #[test]
    fn zone_candidates_single_label_yields_nothing() {
        assert!(zone_candidates("ai").is_empty());
    }
}
