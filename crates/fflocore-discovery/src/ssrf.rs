//! 审计 R10/F31：探测目标 SSRF 防护（discovery 适配层）。
//!
//! `POST /admin/providers` 取运营方任意 `base_url` 交探针**主动发请求**，可达环回 / 私网 / 链路本地 /
//! 云元数据（`169.254.169.254`）——泄漏 / 钓鱼来的 operator token 可把网关当 SSRF 代理侦察内网。
//!
//! 「目标 IP 黑段判定 + 出站 URL 安全校验」的**单一真源**在 [`fflocore_net`]（跨 crate 复用：genmedia 产物下载 /
//! discovery 探测 / 其它出站客户端共用一份黑段规则，防各自为政与规则漂移——审计 P0-3 / grok LOW）。本模块只做
//! discovery 侧适配：把 [`fflocore_net::SsrfError`] 映射成 [`ProbeTargetError`]，供 admin 映射具体 HTTP 状态码。
//! 放行策略（公网 + loopback）、CGNAT/元数据等黑段、以及残留取舍（loopback 暴露面、DNS-rebinding TOCTOU 窗口）
//! 详见 [`fflocore_net`] 模块文档。
//!
//! 注：不再从本模块再导出 `ip_is_blocked`——无任何调用方经 `fflocore_discovery` 用它（直接 `fflocore_net::`
//! 即可），多余再导出只会让 discovery 的语义版本被 `fflocore_net` 签名牵连（评审 PR#200 P2）。

/// `base_url` 校验失败原因（供 admin 映射 HTTP 状态码）。镜像 [`fflocore_net::SsrfError`]，
/// 保留 discovery 自有错误类型以隔离 admin 层的 HTTP 映射契约（见 gateway `map_probe_target_err`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeTargetError {
    /// 非法 URL。
    BadUrl,
    /// scheme 非 http/https。
    BadScheme,
    /// 主机无法解析。
    Unresolvable,
    /// 解析到的某 IP 落 SSRF 黑段。
    Blocked,
}

impl From<fflocore_net::SsrfError> for ProbeTargetError {
    fn from(e: fflocore_net::SsrfError) -> Self {
        match e {
            fflocore_net::SsrfError::BadUrl => Self::BadUrl,
            fflocore_net::SsrfError::BadScheme => Self::BadScheme,
            fflocore_net::SsrfError::Unresolvable => Self::Unresolvable,
            fflocore_net::SsrfError::Blocked => Self::Blocked,
        }
    }
}

/// 校验运营方 `base_url` 可安全探测：委托 [`fflocore_net::validate_outbound_url`]（要求 http(s) +
/// 解析主机后**所有** IP 均非黑段）。返回 `Err` 供调用方映射 4xx；错误枚举不含 url（守凭证红线）。
pub async fn validate_probe_target(base_url: &str) -> Result<(), ProbeTargetError> {
    fflocore_net::validate_outbound_url(base_url)
        .await
        .map_err(ProbeTargetError::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_every_ssrf_error_variant() {
        // 锁死映射：任一变体错配都会让 admin 回错 HTTP 码（如 Blocked 须 → 403）。
        use fflocore_net::SsrfError as S;
        assert_eq!(ProbeTargetError::from(S::BadUrl), ProbeTargetError::BadUrl);
        assert_eq!(
            ProbeTargetError::from(S::BadScheme),
            ProbeTargetError::BadScheme
        );
        assert_eq!(
            ProbeTargetError::from(S::Unresolvable),
            ProbeTargetError::Unresolvable
        );
        assert_eq!(
            ProbeTargetError::from(S::Blocked),
            ProbeTargetError::Blocked
        );
    }

    #[tokio::test]
    async fn validate_rejects_blocked_ip_literals() {
        // 委托后行为不变：内网 / 元数据 / CGNAT 字面量仍判 Blocked（IP 字面量解析不触网络 DNS）。
        for u in [
            "http://169.254.169.254/latest/meta-data/iam/",
            "http://10.0.0.5:8080",
            "https://192.168.1.10",
            "http://100.64.0.1/", // CGNAT 100.64/10
        ] {
            assert_eq!(
                validate_probe_target(u).await,
                Err(ProbeTargetError::Blocked),
                "{u} 应判 Blocked"
            );
        }
        // IPv6 字面量：`url::host_str()` 带方括号（`[fe80::1]`），`lookup_host` 无法当 IP 解析 → 落
        // `Unresolvable`（而非 `Blocked`）。安全属性仍成立——**一律被拒、绝不放行**（私网/元数据 IPv6
        // 字面量进不来）。DNS 名→IPv6 私网的真实绕过路径由 `ip_is_blocked` 按解析出的 `IpAddr` 拦截
        // （fc00::/fe80::/v4-mapped 见 fflocore_net 单测）。这里只钉死「字面量绝不放行」这条回归网。
        for u in [
            "http://[fe80::1]:8080",            // IPv6 链路本地
            "http://[fc00::1]/",                // IPv6 唯一本地
            "http://[::ffff:169.254.169.254]/", // v4-mapped 元数据
        ] {
            assert!(
                validate_probe_target(u).await.is_err(),
                "{u} 不得放行（须被拒）"
            );
        }
    }

    #[tokio::test]
    async fn validate_allows_loopback_and_public_literal() {
        // loopback 放行（本地 dev / wiremock 测试依赖）；公网放行。
        assert!(validate_probe_target("http://127.0.0.1:1").await.is_ok());
        assert!(validate_probe_target("http://8.8.8.8:443").await.is_ok());
    }

    #[tokio::test]
    async fn validate_rejects_bad_scheme_and_url() {
        assert_eq!(
            validate_probe_target("ftp://example.com").await,
            Err(ProbeTargetError::BadScheme)
        );
        assert_eq!(
            validate_probe_target("not a url").await,
            Err(ProbeTargetError::BadUrl)
        );
    }
}
