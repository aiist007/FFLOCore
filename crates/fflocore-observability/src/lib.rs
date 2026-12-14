//! `fflocore-observability` —— L6 可观测设施（kernel-free）。
//!
//! 纯「设施 + 名字常量」：Prometheus recorder 安装器、指标名常量（OTLP tracing layer 留 P3a.2）。
//! **不含埋点**——业务代码用 facade（`metrics::counter!` / `#[tracing::instrument]`）直接发，
//! 任意 crate 无需反向依赖本 crate 或 gateway。
//!
//! 边界红线：用裸 `metrics`/`metrics-exporter-prometheus` 三方 crate（非 `tensorzero*`），
//! **绝不依赖 `tensorzero-otel`** 等 TZ crate——守「只有 kernel 碰 TZ」。

pub mod names;
mod prometheus;
pub use prometheus::{ObsError, describe_metrics, install_prometheus};

mod tracing_otlp;
pub use tracing_otlp::{OtelConfig, OtelGuard, build_subscriber};
