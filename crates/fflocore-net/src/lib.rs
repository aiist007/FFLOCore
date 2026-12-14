//! 出站 SSRF 守卫（共享，审计 P0-3）：把「目标 IP 是否落黑段」+「出站 URL 是否安全可取」抽成跨 crate
//! 单一真源，供 genmedia 产物下载 / discovery 探测 / 其它出站客户端复用，避免各 crate SSRF 判断各自为政
//! （审计主题 A：出站信任边界债）。
//!
//! 策略（与 fflocore-discovery 原 `ssrf` 一致）：默认放行**公网 + loopback**（本机威胁面窄，且 dev / wiremock
//! 集成测试依赖 `127.0.0.1`）；拒**私网 RFC1918 / 链路本地（含 `169.254.169.254` 云元数据）/ CGNAT `100.64/10` /
//! 唯一本地 / 未指定 / 广播**。解析主机后**逐 IP** 校验（DNS 名 → IP，挡住把私网藏在域名后的写法）。
//!
//! **loopback 生产收紧**（审计 grok 复核 MEDIUM，B5）：放行 loopback 意味着被攻陷上游若把下载 URL 塑形为
//! `127.0.0.1:<port>` 可探本机服务（Redis/metrics/sidecar）。生产经 `FFLOCORE_BLOCK_LOOPBACK_EGRESS=1`（大小写
//! 不敏感 `1`/`true`）**额外拒 loopback 出站**——闭合此面。**默认关 = 放行 loopback、零行为变化**（dev/wiremock
//! 集成测试依赖 `127.0.0.1`；默认开会破坏其基建）。开关在 [`validate_outbound_url`] 内逐次出站校验时生效；测试可
//! 用 [`ip_is_blocked_with`] / [`validate_outbound_url_with`] 显式传策略、绕开进程级 env。
//!
//! **DNS-rebind TOCTOU 闭合**（FINDING-4 残留 / B4）：[`validate_outbound_url`] 在「解析时」校验，但连接时
//! reqwest 默认会**再次**解析，二者间可被 DNS-rebind（校验看到公网 IP、连接落到内网 IP）。
//! [`ssrf_guarded_client_builder`] 用自定义 [`SsrfGuardResolver`] 把「解析 → 逐 IP 黑段校验」钉进**连接期** DNS——
//! reqwest 仅连接本解析器返回的 IP，故连接期实际命中的 IP **必经**黑段校验，rebind 窗口闭合。取「上游响应里的
//! 下载 URL」等**可被攻击者塑形**的出站客户端应经此构造（见 genmedia 产物下载 veo/seedance）；operator 配置的
//! `api_base`（可能合法指向内网）**不**经此，避免误杀内部部署。

use std::net::{IpAddr, SocketAddr};

use reqwest::dns::{Addrs, Name, Resolve, Resolving};

/// DNS 解析超时（预校验与连接期守卫共用）：被攻陷/失灵上游可把出站 host 指向「权威 DNS 永不响应」者，
/// 容器内 OS resolver（resolv.conf 长 timeout/attempts）可能挂很久 → 拖死出站调用链。5s 足够正常解析、
/// 远短于挂死；超时与解析失败同归 [`SsrfError::Unresolvable`]。
const DNS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// 出站目标 IP 是否落 SSRF 黑段。放行**公网 + loopback**；拒私网 / 链路本地 / CGNAT / 唯一本地 / 未指定 / 广播。
/// 等价 `ip_is_blocked_with(ip, false)`（默认放行 loopback）。生产收紧 loopback 见 [`ip_is_blocked_with`]。
pub fn ip_is_blocked(ip: IpAddr) -> bool {
    ip_is_blocked_with(ip, false)
}

/// 同 [`ip_is_blocked`]，但 `block_loopback=true` 时**额外拒 loopback**（`127.0.0.0/8` / `::1` /
/// v4-mapped `::ffff:127.x`）。生产经 `FFLOCORE_BLOCK_LOOPBACK_EGRESS` 开启（见 [`validate_outbound_url`]）：
/// 闭合「被攻陷上游借 `127.0.0.1:<port>` 探本机服务（Redis/metrics/sidecar）」面。
/// `block_loopback=false`（默认）= 放行 loopback、零行为变化（dev/wiremock 依赖 `127.0.0.1`）。
pub fn ip_is_blocked_with(ip: IpAddr, block_loopback: bool) -> bool {
    // loopback 收紧（默认关）：先于其它判定。`IpAddr::is_loopback()` 覆盖 V4 `127/8` 与 V6 `::1`；
    // v4-mapped 的 `::ffff:127.x` 由下方 V6 分支解映射后递归命中（递归透传 `block_loopback`）。
    if block_loopback && ip.is_loopback() {
        return true;
    }
    match ip {
        IpAddr::V4(v4) => {
            // CGNAT 100.64.0.0/10（RFC 6598，第二字节 64..=127）：`is_private()` **不含**，但运营商 /
            // k8s pod 网络常用此段 → 不挡会留 SSRF 内网侦察口。`is_shared()` 仍 unstable，手判。
            let o = v4.octets();
            v4.is_private()            // 10/8, 172.16/12, 192.168/16
                || v4.is_link_local()  // 169.254/16（含 169.254.169.254 云元数据）
                || o[0] == 0           // 0.0.0.0/8（This Host）
                || v4.is_broadcast()   // 255.255.255.255
                || v4.is_documentation()
                || (o[0] == 100 && (64..=127).contains(&o[1])) // 100.64/10 CGNAT
                || o[0] >= 224 // 224/4 组播
                || o[0] >= 240 // 240/4 保留类 E
                || (o[0] == 198 && (18..=19).contains(&o[1])) // 198.18/15 基准测试网
        }
        IpAddr::V6(v6) => {
            if v6.is_unspecified() {
                return true;
            }
            // IPv4-mapped（`::ffff:a.b.c.d`）→ 按内嵌 v4 判（防绕过）。
            if let Some(m) = v6.to_ipv4_mapped() {
                return ip_is_blocked_with(IpAddr::V4(m), block_loopback);
            }
            let segments = v6.segments();
            // NAT64 64:ff9b::/96 与 6to4 2002::/16 都把 IPv4 嵌进 IPv6。递归套用 IPv4
            // 黑段规则，挡住 `64:ff9b::a00:1` / `2002:0a00:0001::` 等绕过写法，同时不误杀
            // 映射到公网 IPv4 的地址。
            if segments[..6] == [0x0064, 0xff9b, 0, 0, 0, 0] {
                let embedded = IpAddr::V4(std::net::Ipv4Addr::new(
                    (segments[6] >> 8) as u8,
                    segments[6] as u8,
                    (segments[7] >> 8) as u8,
                    segments[7] as u8,
                ));
                return ip_is_blocked_with(embedded, block_loopback);
            }
            if segments[0] == 0x2002 {
                let embedded = IpAddr::V4(std::net::Ipv4Addr::new(
                    (segments[1] >> 8) as u8,
                    segments[1] as u8,
                    (segments[2] >> 8) as u8,
                    segments[2] as u8,
                ));
                return ip_is_blocked_with(embedded, block_loopback);
            }
            // IPv4-compatible（`::a.b.c.d`，已废弃但仍可能被底层 socket 接受）→ 按内嵌 v4 判。
            // 排除 `::` 与 `::1`，它们由上面的 unspecified / loopback 策略独立处理。
            if segments[..6] == [0, 0, 0, 0, 0, 0] && (segments[6] != 0 || segments[7] > 1) {
                let embedded = IpAddr::V4(std::net::Ipv4Addr::new(
                    (segments[6] >> 8) as u8,
                    segments[6] as u8,
                    (segments[7] >> 8) as u8,
                    segments[7] as u8,
                ));
                return ip_is_blocked_with(embedded, block_loopback);
            }
            let seg0 = segments[0];
            (seg0 & 0xfe00) == 0xfc00       // fc00::/7 唯一本地
                || (seg0 & 0xffc0) == 0xfe80 // fe80::/10 链路本地
        }
    }
}

/// 进程级 loopback 出站收紧策略：读 `FFLOCORE_BLOCK_LOOPBACK_EGRESS`（`1`/`true`，大小写不敏感 → 拒 loopback），
/// 只读一次（`OnceLock`，env 启动期静态）。默认 `false` = 放行 loopback（dev/wiremock 集成测试依赖 `127.0.0.1`、
/// 零行为变化）；生产建议置 `1`（无 loopback 出站正当需求时收紧）。
fn loopback_egress_blocked() -> bool {
    static BLOCKED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *BLOCKED.get_or_init(|| {
        std::env::var("FFLOCORE_BLOCK_LOOPBACK_EGRESS")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
    })
}

/// 生产收紧策略（审计 2026-09-23 F-04）：**release 构建恒拒绝 loopback 出站**，debug 构建（dev/测试）
/// 沿用进程级 env 策略（wiremock 集成测试跑在 `127.0.0.1` 上，不能一刀切）。
/// 单一事实源：genmedia 下载客户端与逐跳校验、discovery 探测器都从本函数取策略，
/// 不再各自读 env——部署件漏设 `FFLOCORE_BLOCK_LOOPBACK_EGRESS` 时 release 二进制仍收紧。
/// 显式逃生口：release 下设 `FFLOCORE_ALLOW_LOOPBACK_EGRESS=1`（genmedia 上游确在本机自托管时）。
pub fn production_loopback_blocked() -> bool {
    if cfg!(debug_assertions) {
        return loopback_egress_blocked();
    }
    static ALLOWED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    !ALLOWED.get_or_init(|| {
        std::env::var("FFLOCORE_ALLOW_LOOPBACK_EGRESS")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
    })
}

/// 出站 URL 校验失败原因（不含 url——错误串可能进日志，守凭证红线）。
///
/// **刻意不加 `#[non_exhaustive]`**：下游（如 `fflocore_discovery` 的 `From<SsrfError>`）按穷举 `match`
/// 映射变体——`non_exhaustive` 会逼其加 `_` 兜底，反而失掉「新增变体时编译期强制更新各映射」的保护。
/// 新增变体时直接改各下游 `From` impl（编译器会逐处点出）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SsrfError {
    /// 非法 URL。
    BadUrl,
    /// scheme 非 http/https。
    BadScheme,
    /// 主机无法解析。
    Unresolvable,
    /// 解析到的某 IP 落 SSRF 黑段。
    Blocked,
}

impl std::fmt::Display for SsrfError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            SsrfError::BadUrl => "非法 URL",
            SsrfError::BadScheme => "scheme 非 http/https",
            SsrfError::Unresolvable => "主机无法解析",
            SsrfError::Blocked => "目标 IP 落内网黑段（私网/链路本地/元数据/CGNAT）",
        };
        f.write_str(s)
    }
}

impl std::error::Error for SsrfError {}

/// 校验出站 URL 安全可取：要求 http(s) scheme + 解析主机后**所有** IP 均非黑段。
/// 错误枚举不含 url（守凭证红线）。取任意上游响应里的 URL（如产物下载地址）前调用此函数挡 SSRF。
/// loopback 默认放行，生产经 `FFLOCORE_BLOCK_LOOPBACK_EGRESS=1` 收紧（见模块文档「loopback 生产收紧」）。
pub async fn validate_outbound_url(raw: &str) -> Result<(), SsrfError> {
    validate_outbound_url_with(raw, loopback_egress_blocked()).await
}

/// 同 [`validate_outbound_url`]，但显式传入 loopback 收紧策略（绕开进程级 env，供测试 / 调用方自定）。
pub async fn validate_outbound_url_with(raw: &str, block_loopback: bool) -> Result<(), SsrfError> {
    let url = url::Url::parse(raw).map_err(|_| SsrfError::BadUrl)?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(SsrfError::BadScheme);
    }
    let port = url.port_or_known_default().unwrap_or(443);
    // URL crate 已经把 IPv4/IPv6 字面量解析成 IpAddr；直接判定，避免把裸 IPv6 交给
    // `lookup_host((host, port))` 时被误当作无效主机。只有域名才需要 DNS 解析。
    let addrs: Vec<IpAddr> = match url.host().ok_or(SsrfError::BadUrl)? {
        url::Host::Ipv4(ip) => vec![IpAddr::V4(ip)],
        url::Host::Ipv6(ip) => vec![IpAddr::V6(ip)],
        url::Host::Domain(host) => {
            tokio::time::timeout(DNS_TIMEOUT, tokio::net::lookup_host((host, port)))
                .await
                .map_err(|_| SsrfError::Unresolvable)?
                .map_err(|_| SsrfError::Unresolvable)?
                .map(|sa| sa.ip())
                .collect()
        }
    };
    let mut any = false;
    for ip in addrs {
        any = true;
        if ip_is_blocked_with(ip, block_loopback) {
            return Err(SsrfError::Blocked);
        }
    }
    if any {
        Ok(())
    } else {
        Err(SsrfError::Unresolvable)
    }
}

/// SSRF 守卫 DNS 解析器（B4 / FINDING-4 残留）：实现 [`reqwest::dns::Resolve`]，把「解析 → 逐 IP 黑段校验」
/// 钉进**连接期** DNS。reqwest 仅连接本解析器返回的地址，故连接期实际命中的 IP 必经 [`ip_is_blocked_with`]——
/// 闭合 [`validate_outbound_url`]「解析时校验、连接时 reqwest 再解析」之间的 DNS-rebind TOCTOU 窗口。
///
/// 语义与 [`validate_outbound_url`] **一致**：解析到的**任一** IP 落黑段 → 整条解析失败（连接被拒），
/// 而非「过滤掉坏 IP 保留好 IP」——与预校验同口径，避免「校验放行、连接却落坏 IP」的语义裂缝。
pub struct SsrfGuardResolver {
    block_loopback: bool,
}

impl SsrfGuardResolver {
    /// `block_loopback` 见 [`ip_is_blocked_with`]（生产经 `FFLOCORE_BLOCK_LOOPBACK_EGRESS` 收紧）。
    pub fn new(block_loopback: bool) -> Self {
        Self { block_loopback }
    }
}

impl std::fmt::Debug for SsrfGuardResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SsrfGuardResolver")
            .field("block_loopback", &self.block_loopback)
            .finish()
    }
}

/// 连接期 DNS 守卫核心（供 [`SsrfGuardResolver`] 复用、单测可用 IP 字面量主机离线直打）：解析主机后逐 IP
/// 黑段校验。语义同 [`validate_outbound_url`]：任一 IP 落黑段 → `Err(Blocked)`；无解析结果 → `Err(Unresolvable)`。
/// 端口用 `0` 仅满足 `lookup_host` 签名；返回 `SocketAddr` 的端口由 reqwest 连接器按目标 URI 端口改写
/// （与默认 GaiResolver 同——解析器只管主机 → IP）。
async fn resolve_guarded(host: &str, block_loopback: bool) -> Result<Vec<SocketAddr>, SsrfError> {
    // 连接期解析同样加 [`DNS_TIMEOUT`] 兜底（与预校验对称）：rebind 后的恶意 host 可能让连接期 lookup 挂住，
    // 不能只靠调用方的总请求超时（可能远长于 5s）兜底。
    let resolved: Vec<SocketAddr> =
        tokio::time::timeout(DNS_TIMEOUT, tokio::net::lookup_host((host, 0u16)))
            .await
            .map_err(|_| SsrfError::Unresolvable)? // 超时
            .map_err(|_| SsrfError::Unresolvable)? // 解析失败
            .collect();
    if resolved.is_empty() {
        return Err(SsrfError::Unresolvable);
    }
    for sa in &resolved {
        if ip_is_blocked_with(sa.ip(), block_loopback) {
            return Err(SsrfError::Blocked);
        }
    }
    Ok(resolved)
}

impl Resolve for SsrfGuardResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        let block_loopback = self.block_loopback;
        Box::pin(async move {
            resolve_guarded(&host, block_loopback)
                .await
                .map(|addrs| Box::new(addrs.into_iter()) as Addrs)
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)
        })
    }
}

/// 返回一个已装 [`SsrfGuardResolver`]（按进程级 `FFLOCORE_BLOCK_LOOPBACK_EGRESS` 策略）的 reqwest
/// [`reqwest::ClientBuilder`]——调用方链上自己的 `.timeout(..)` / `.redirect(..)` 后 `.build()`。
///
/// **用途**：构造取「上游响应里的下载 URL」等**可被攻击者塑形**的出站客户端（genmedia 产物下载 veo/seedance），
/// 连接期 IP 校验闭合 DNS-rebind TOCTOU（B4）。**勿**用于 operator 配置的 `api_base`（可能合法指向内网代理 / 自托管
/// 上游）——那条路径不取攻击者可控 URL、且收紧会误杀内部部署，仍走裸 [`reqwest::Client::builder`]。
///
/// **两层缺一不可，调用方必须先过 [`validate_outbound_url`] 预校验**（非可选，codex 复审 P2）：本 resolver 只在
/// reqwest **需要 DNS 解析**时介入，而 hyper-util 对**已是 IP 字面量**的 host（`http://10.0.0.1/` /
/// `http://169.254.169.254/`）走 `SocketAddrs::try_parse` 直连、**跳过 resolver**（`connect/http.rs`「If the host
/// is already an IP addr」分支）。故本构造闭合的是**域名**目标的连接期 DNS-rebind 窗口；**IP 字面量目标只靠预校验拦**
/// （IP 字面量无 rebind 可言，预校验即足）。两层分工：预校验拦 IP 字面量黑段 + 域名「校验时→内网」；resolver 拦域名的
/// 「校验时公网→连接时内网」rebind。genmedia 下载逐跳两层都做（`validate_outbound_url` + 本守卫客户端）。
///
/// **必须禁代理**（`.no_proxy()`）：reqwest 默认按 `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY` 环境启用系统代理。
/// 一旦走代理，reqwest 连接的是**代理** host（自定义 resolver 只校验代理 IP），目标下载 URL 的主机改由**代理**
/// 解析 → DNS-pinning 失效、rebind 窗口重开（codex 复审 P1）。直连才能让本 resolver 对实际连接的目标 IP 权威。
/// 代价：强制经 egress 代理出站的部署，下载会直连（genmedia 产物本就走公网 CDN / 签名存储 URL，直连是常态；
/// 强代理出站环境应在网络层另做 SSRF 过滤）。仅影响下载客户端，不动 operator 的 api_base 路径。
pub fn ssrf_guarded_client_builder() -> reqwest::ClientBuilder {
    ssrf_guarded_client_builder_with(loopback_egress_blocked())
}

/// 同 [`ssrf_guarded_client_builder`]，但调用方显式指定是否拒绝 loopback。
/// 客户端提供的 URL 应传 `true`；genmedia 等保留 dev/wiremock loopback 兼容性的调用方可传 `false`。
pub fn ssrf_guarded_client_builder_with(block_loopback: bool) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .no_proxy()
        .dns_resolver(SsrfGuardResolver::new(block_loopback))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_private_linklocal_metadata_cgnat_uniquelocal() {
        for ip in [
            "10.0.0.1",
            "172.16.5.4",
            "192.168.1.1",
            "169.254.169.254", // 云元数据
            "0.0.0.0",
            "0.0.0.1",                // 0.0.0.0/8 This Host
            "100.64.0.1",             // CGNAT 下界（RFC 6598）
            "100.127.255.255",        // CGNAT 上界
            "fc00::1",                // 唯一本地
            "fe80::1",                // 链路本地
            "::ffff:169.254.169.254", // v4-mapped 元数据
            "::ffff:10.0.0.1",        // v4-mapped 私网
            "::10.0.0.1",             // IPv4-compatible 私网
            "64:ff9b::a00:1",         // NAT64 内嵌 10.0.0.1
            "2002:0a00:0001::",       // 6to4 内嵌 10.0.0.1
            "240.0.0.1",              // IPv4 保留类 E
            "198.18.0.1",             // IPv4 基准测试网
            "224.0.0.1",              // IPv4 组播
        ] {
            assert!(ip_is_blocked(ip.parse().unwrap()), "{ip} 应被拒");
        }
    }

    #[test]
    fn allows_public_and_loopback() {
        for ip in [
            "8.8.8.8",
            "1.1.1.1",
            "127.0.0.1",
            "::1",
            "100.63.255.255",       // CGNAT 下界外（公网）——边界不误杀
            "100.128.0.1",          // CGNAT 上界外（公网）
            "64:ff9b::808:808",     // NAT64 内嵌 8.8.8.8
            "2002:0808:0808::",     // 6to4 内嵌 8.8.8.8
            "::8.8.8.8",            // IPv4-compatible 公网
            "2001:4860:4860::8888", // 公网 IPv6
        ] {
            assert!(!ip_is_blocked(ip.parse().unwrap()), "{ip} 应放行");
        }
    }

    #[tokio::test]
    async fn validate_rejects_blocked_ip_literals() {
        // IP 字面量不触网络 DNS。
        for u in [
            "http://169.254.169.254/latest/meta-data/iam/",
            "http://10.0.0.5:8080",
            "https://192.168.1.10",
            "http://100.64.0.1/", // CGNAT
        ] {
            assert_eq!(
                validate_outbound_url(u).await,
                Err(SsrfError::Blocked),
                "{u} 应判 Blocked"
            );
        }
    }

    #[tokio::test]
    async fn validate_allows_loopback_and_public_literal() {
        // loopback 放行（dev/wiremock 依赖，见模块文档取舍）；公网放行。
        assert!(validate_outbound_url("http://127.0.0.1:1/x").await.is_ok());
        assert!(validate_outbound_url("https://8.8.8.8:443/y").await.is_ok());
    }

    #[tokio::test]
    async fn validate_rejects_bad_scheme_and_url() {
        assert_eq!(
            validate_outbound_url("ftp://example.com").await,
            Err(SsrfError::BadScheme)
        );
        assert_eq!(
            validate_outbound_url("file:///etc/passwd").await,
            Err(SsrfError::BadScheme)
        );
        assert_eq!(
            validate_outbound_url("not a url").await,
            Err(SsrfError::BadUrl)
        );
        assert_eq!(
            validate_outbound_url("http://[fd00::1]/").await,
            Err(SsrfError::Blocked)
        );
        assert!(
            validate_outbound_url("https://[2001:4860:4860::8888]/")
                .await
                .is_ok()
        );
    }

    // —— B5：loopback 生产收紧（FFLOCORE_BLOCK_LOOPBACK_EGRESS） ——

    #[test]
    fn block_loopback_rejects_loopback_v4_v6_and_mapped() {
        // block_loopback=true：127/8、::1、v4-mapped ::ffff:127.x 全拒。
        for ip in [
            "127.0.0.1",
            "127.255.255.254",  // 127/8 内
            "::1",              // IPv6 loopback
            "::ffff:127.0.0.1", // v4-mapped loopback（解映射后递归命中）
            "::127.0.0.1",      // IPv4-compatible loopback
        ] {
            assert!(
                ip_is_blocked_with(ip.parse().unwrap(), true),
                "{ip} 在 block_loopback=true 下应被拒"
            );
            // 默认（false）仍放行，零行为变化。
            assert!(
                !ip_is_blocked(ip.parse().unwrap()),
                "{ip} 在默认策略下应放行"
            );
        }
    }

    #[test]
    fn block_loopback_does_not_overblock_public() {
        // 收紧 loopback 不误伤公网。
        for ip in ["8.8.8.8", "1.1.1.1", "100.128.0.1"] {
            assert!(
                !ip_is_blocked_with(ip.parse().unwrap(), true),
                "{ip} 是公网，block_loopback=true 下仍应放行"
            );
        }
    }

    #[test]
    fn block_loopback_still_rejects_private_and_metadata() {
        // 收紧 loopback 不削弱既有黑段（私网/元数据/CGNAT）。
        for ip in ["10.0.0.1", "169.254.169.254", "100.64.0.1", "fc00::1"] {
            assert!(
                ip_is_blocked_with(ip.parse().unwrap(), true),
                "{ip} 在 block_loopback=true 下仍应被拒"
            );
        }
    }

    #[test]
    fn blocks_ipv4_compatible_private_and_loopback_when_restricted() {
        assert!(ip_is_blocked("::10.0.0.1".parse().unwrap()));
        assert!(ip_is_blocked_with("::127.0.0.1".parse().unwrap(), true));
        assert!(!ip_is_blocked_with("::127.0.0.1".parse().unwrap(), false));
    }

    #[tokio::test]
    async fn validate_with_block_loopback_rejects_loopback_literal() {
        // 显式策略：收紧时 loopback URL 判 Blocked；默认放行（零行为变化）。
        assert_eq!(
            validate_outbound_url_with("http://127.0.0.1:6379/", true).await,
            Err(SsrfError::Blocked),
            "收紧时 loopback 出站应判 Blocked"
        );
        assert!(
            validate_outbound_url_with("http://127.0.0.1:6379/", false)
                .await
                .is_ok(),
            "默认策略下 loopback 出站应放行"
        );
        // 公网在收紧策略下仍放行。
        assert!(
            validate_outbound_url_with("https://8.8.8.8:443/y", true)
                .await
                .is_ok(),
            "收紧策略下公网出站仍应放行"
        );
    }

    // —— B4：连接期 DNS 守卫（SsrfGuardResolver / resolve_guarded） ——
    // 用 IP 字面量作 host → lookup_host 不触网络、确定性离线（同既有 validate_* 字面量测试）。

    #[tokio::test]
    async fn resolve_guarded_rejects_blocked_ip_hosts() {
        // 连接期解析到黑段 IP → 整条解析失败（Blocked），reqwest 无从连接 → 闭合 rebind。
        for h in [
            "10.0.0.1",
            "169.254.169.254", // 云元数据
            "192.168.1.1",
            "100.64.0.1", // CGNAT
        ] {
            assert_eq!(
                resolve_guarded(h, false).await,
                Err(SsrfError::Blocked),
                "{h} 解析应判 Blocked（连接被拒）"
            );
        }
    }

    #[tokio::test]
    async fn resolve_guarded_allows_public_and_returns_ip() {
        // 公网放行，且返回的 addr 即解析到的公网 IP（reqwest 据此连接、不再二次解析）。
        let addrs = resolve_guarded("8.8.8.8", false).await.expect("公网应放行");
        assert!(!addrs.is_empty());
        assert!(
            addrs.iter().all(|sa| sa.ip().to_string() == "8.8.8.8"),
            "返回地址应为解析到的公网 IP"
        );
    }

    #[tokio::test]
    async fn resolve_guarded_loopback_policy() {
        // block_loopback=true 拒 loopback；默认 false 放行（零行为变化，dev/wiremock 依赖）。
        assert_eq!(
            resolve_guarded("127.0.0.1", true).await,
            Err(SsrfError::Blocked),
            "收紧时 loopback 解析应判 Blocked"
        );
        assert!(
            resolve_guarded("127.0.0.1", false).await.is_ok(),
            "默认策略下 loopback 解析应放行"
        );
        // 收紧策略不误伤公网。
        assert!(
            resolve_guarded("8.8.8.8", true).await.is_ok(),
            "收紧策略下公网解析仍应放行"
        );
    }

    #[test]
    fn ssrf_guarded_client_builder_builds() {
        // 构造器能产出可用 Client（装了自定义 resolver 不影响 build）。
        assert!(
            ssrf_guarded_client_builder().build().is_ok(),
            "SSRF-safe 客户端应能正常 build"
        );
    }

    // 注（codex 复审 P2）：刻意**不**写「客户端 GET 内网 IP 字面量应失败」式端到端测试——hyper-util 对
    // IP 字面量 host 走 `SocketAddrs::try_parse` 跳过 resolver 直连，该断言会因「连接被拒」假绿、并不证明守卫
    // 生效（误导）。守卫的真实执法（域名 → 黑段 IP 拒解析）由上面 `resolve_guarded_*` 单测直证；IP 字面量目标
    // 由调用方**强制**的 [`validate_outbound_url`] 预校验拦（见该函数文档「两层缺一不可」契约）。
}
