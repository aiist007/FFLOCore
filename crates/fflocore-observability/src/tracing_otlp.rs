//! OTLP tracing 设施：组 `Registry + EnvFilter + fmt + OTLP layer` 全局 subscriber（默认禁用导出，
//! 配 `FFLOCORE_OTLP_ENDPOINT` 才启用）。
//!
//! 边界：用裸 `opentelemetry(-otlp)` / `tracing-opentelemetry`，**不依赖 `tensorzero-otel`**（TZ crate）。
//! 0.32/0.33 API 对照在树 `third_party/tensorzero/crates/tensorzero-otel/src/lib.rs`（只读、不链接）。
//! 嵌入 TZ 的 inference span 经同一全局 subscriber 自动接续。

use opentelemetry::trace::TracerProvider as _;
use opentelemetry_otlp::{SpanExporter, WithExportConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::trace::{Sampler, SdkTracerProvider};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

const SERVICE_NAME: &str = "fflocore-gateway";

/// OTLP 导出配置。
#[derive(Clone, Debug)]
pub struct OtelConfig {
    /// collector gRPC 端点；`None` = 不导出（仅 fmt 日志，零网络/零开销）。来自 `FFLOCORE_OTLP_ENDPOINT`。
    pub endpoint: Option<String>,
    /// parent-based 采样比例（越界 clamp 到 `[0,1]`）。来自 `FFLOCORE_OTLP_SAMPLE_RATIO`，默认 `1.0`。
    pub sample_ratio: f64,
}

impl Default for OtelConfig {
    fn default() -> Self {
        // 注意：**不** derive Default——f64 默认 0.0 会「全不采样」；默认应全采样。
        Self {
            endpoint: None,
            sample_ratio: 1.0,
        }
    }
}

/// 持有 `SdkTracerProvider`，`Drop` 时 `shutdown`（flush 末批 span，否则进程退出丢尾批）。
pub struct OtelGuard {
    provider: Option<SdkTracerProvider>,
}

impl Drop for OtelGuard {
    fn drop(&mut self) {
        if let Some(p) = self.provider.take() {
            let _ = p.shutdown();
        }
    }
}

/// parent-based ratio sampler（ratio 越界 clamp 到 `[0,1]`）。
fn ratio_sampler(ratio: f64) -> Sampler {
    Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(ratio.clamp(0.0, 1.0))))
}

/// 端点是否明文传输（`http://`，无 TLS）。OTLP span 含 `org_id`/model/token 计数等——明文出网即泄露面，
/// boot 期据此告警（审计 FINDING-37）。`https://` 等加密 scheme → false。大小写不敏感、容忍前后空白（零拷贝）。
fn endpoint_is_cleartext(endpoint: &str) -> bool {
    let t = endpoint.trim();
    t.as_bytes()
        .get(..b"http://".len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"http://"))
}

/// 脱敏 endpoint 里可能内嵌的凭据（`scheme://user:pass@host` → `scheme://<redacted>@host`）。告警串会进
/// stderr / 日志聚合——不能把 userinfo 明文带出（否则这条「防明文」告警自身成泄漏点）。`@` 只在 authority
/// 段（`://` 后到首个 `/?#` 前）才视为凭据分隔，避免误伤 path/query 里的 `@`；段内取**最后**一个 `@`
/// （RFC 3986 userinfo 以最末 `@` 结尾），故内嵌未编码 `@` 的密码（`user:p@ss@host`）也整段脱净。无凭据 → 原样返回。
fn redact_endpoint_credentials(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        return url.to_string();
    };
    let after_scheme = scheme_end + 3;
    let authority_end = url[after_scheme..]
        .find(['/', '?', '#'])
        .map_or(url.len(), |i| after_scheme + i);
    match url[after_scheme..authority_end].rfind('@') {
        Some(rel_at) => {
            let at = after_scheme + rel_at;
            format!("{}<redacted>@{}", &url[..after_scheme], &url[at + 1..])
        }
        None => url.to_string(),
    }
}

/// 组全局 tracing subscriber 栈（`Registry + EnvFilter + fmt [+ OTLP layer]`）并 `init`。
/// **进程仅一次**（`init` 设全局默认）；由 gateway `main` 启动期调用，返回的 [`OtelGuard`] 须持到进程退出。
///
/// - `endpoint` 未配 → 仅 `fmt + EnvFilter`（取代旧 `fmt().init()`），零 OTLP 开销。
/// - OTLP exporter 构建失败 → **不 panic**（fail-open）：warn + 退化 fmt-only（坏 endpoint 绝不阻断启动）。
pub fn build_subscriber(cfg: &OtelConfig) -> OtelGuard {
    // P3a.2：装 W3C TraceContext 传播器（无条件——即便不导出，网关中间件也据此从入站 `traceparent`
    // 续上游 trace、统一 trace_id）。
    opentelemetry::global::set_text_map_propagator(
        opentelemetry_sdk::propagation::TraceContextPropagator::new(),
    );
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let fmt_layer = tracing_subscriber::fmt::layer();

    let Some(endpoint) = cfg.endpoint.clone() else {
        tracing_subscriber::registry()
            .with(filter)
            .with(fmt_layer)
            .init();
        return OtelGuard { provider: None };
    };

    // 审计 FINDING-37：明文 http:// 端点 → span（含 org_id/model/token 计数）明文出网。不阻断启动
    // （dev/本机 collector 仍可用，遵 fail-open 姿态），仅告警让风险可见——此处 subscriber 尚未 init，
    // tracing 宏会被丢弃（见下方 exporter 失败分支的注释），故用 stderr。生产应改 https:// 或经 mTLS sidecar。
    if endpoint_is_cleartext(&endpoint) {
        eprintln!(
            "[fflocore-observability] 警告：FFLOCORE_OTLP_ENDPOINT={:?} 为明文 http://，\
             OTLP span（含 org_id/model/token 计数）将明文传输；生产应改用 https:// 或经 mTLS sidecar（审计 FINDING-37）。",
            redact_endpoint_credentials(&endpoint)
        );
    }

    let exporter = match SpanExporter::builder()
        .with_tonic()
        .with_endpoint(endpoint.clone())
        .build()
    {
        Ok(e) => e,
        Err(err) => {
            // fail-open：先装 fmt-only subscriber，再 warn（此时已有 subscriber 可收）。
            tracing_subscriber::registry()
                .with(filter)
                .with(fmt_layer)
                .init();
            tracing::warn!(
                error = %err,
                endpoint = %redact_endpoint_credentials(&endpoint), // 同 FINDING-37：endpoint 可能内嵌 user:pass@，脱敏再入日志
                "OTLP exporter 构建失败，退化为 fmt-only tracing（不阻断启动）"
            );
            return OtelGuard { provider: None };
        }
    };

    let provider = SdkTracerProvider::builder()
        .with_sampler(ratio_sampler(cfg.sample_ratio))
        .with_batch_exporter(exporter)
        .with_resource(Resource::builder().with_service_name(SERVICE_NAME).build())
        .build();
    let tracer = provider.tracer(SERVICE_NAME);
    let otel_layer = tracing_opentelemetry::layer().with_tracer(tracer);
    tracing_subscriber::registry()
        .with(filter)
        .with(fmt_layer)
        .with(otel_layer)
        .init();
    OtelGuard {
        provider: Some(provider),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry_sdk::trace::InMemorySpanExporter;

    #[test]
    fn otel_config_default_disables_export_and_full_sampling() {
        let cfg = OtelConfig::default();
        assert!(cfg.endpoint.is_none(), "默认不导出");
        assert_eq!(cfg.sample_ratio, 1.0, "默认全采样（非 derive 的 0.0）");
    }

    /// 审计 FINDING-37：http:// 判明文（大小写/空白不敏感）→ boot 告警；https:// / grpcs:// 判加密。
    #[test]
    fn cleartext_endpoint_detection() {
        assert!(endpoint_is_cleartext("http://collector:4317"));
        assert!(
            endpoint_is_cleartext("  HTTP://Collector:4317  "),
            "大小写 + 前后空白不敏感"
        );
        assert!(!endpoint_is_cleartext("https://collector:4317"));
        assert!(!endpoint_is_cleartext("grpcs://collector:4317"));
        assert!(!endpoint_is_cleartext("éhttp://collector:4317"));
    }

    /// 审计 FINDING-37 P1：告警串脱敏 userinfo（防告警自身泄凭据）；path/query 里的 `@` 不误伤。
    #[test]
    fn redacts_endpoint_userinfo() {
        assert_eq!(
            redact_endpoint_credentials("http://tok:sec@collector:4317"),
            "http://<redacted>@collector:4317"
        );
        assert_eq!(
            redact_endpoint_credentials("https://user@host/path"),
            "https://<redacted>@host/path"
        );
        // 密码内嵌未编码 `@`：取 authority 段最后一个 `@`，整段 userinfo 脱净（不漏密码后缀）。
        assert_eq!(
            redact_endpoint_credentials("http://user:p@ss@host:4317"),
            "http://<redacted>@host:4317"
        );
        assert_eq!(
            redact_endpoint_credentials("http://collector:4317"),
            "http://collector:4317",
            "无凭据原样"
        );
        assert_eq!(
            redact_endpoint_credentials("http://collector:4317/v1?x=a@b"),
            "http://collector:4317/v1?x=a@b",
            "path/query 里的 @ 不误伤"
        );
    }

    /// 经 otel layer 的 `tracing` span 被导出到内存 exporter（scoped subscriber，不碰全局、不触网）。
    /// 证「IR span → otel span」链路通；callsite 名唯一，无并发污染。
    #[test]
    fn span_exported_through_otel_layer() {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let tracer = provider.tracer("test");
        let layer = tracing_opentelemetry::layer().with_tracer(tracer);
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("p3a2_unit_span");
            let _e = span.enter();
        });
        let _ = provider.force_flush();
        let spans = exporter.get_finished_spans().unwrap();
        assert!(
            spans.iter().any(|s| s.name == "p3a2_unit_span"),
            "span 应经 otel layer 导出到内存 exporter"
        );
    }
}
