//! Prometheus 指标设施：全局 recorder 安装（生产）+ 指标元数据描述。

use crate::names;
use metrics_exporter_prometheus::{BuildError, PrometheusBuilder, PrometheusHandle};

/// 观测设施装配错误。
#[derive(Debug, thiserror::Error)]
pub enum ObsError {
    #[error("安装 Prometheus recorder 失败（全局已存在？）: {0}")]
    Install(#[from] BuildError),
}

/// 装全局 Prometheus recorder（**全进程仅一次**，仿 TZ `setup_metrics`），返回拉取句柄。
///
/// **须在 tokio 运行时内调用**（`#[tokio::main]` 的 gateway main 满足）：内部 `tokio::spawn` 一个 5s
/// upkeep 循环维护 recorder 状态（histogram 维护 / 状态有界；缺它指标会陈旧/无界增长——见 TZ
/// `setup_metrics` 同款 5s upkeep）。第二次调用会 `Err`（`metrics` 全局 recorder 仅一个）。
pub fn install_prometheus() -> Result<PrometheusHandle, ObsError> {
    let handle = PrometheusBuilder::new().install_recorder()?;
    describe_metrics();
    seed_bounded_series();
    // best-effort 后台 upkeep（不追踪句柄；随进程退出而止）。
    let upkeep = handle.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
        loop {
            tick.tick().await;
            upkeep.run_upkeep();
        }
    });
    Ok(handle)
}

/// 注册指标元数据（help 文本）。装 recorder 后调用一次；无 recorder 时为 no-op。
pub fn describe_metrics() {
    metrics::describe_counter!(
        names::REQUESTS_TOTAL,
        "Total inference requests by protocol and outcome"
    );
    metrics::describe_histogram!(
        names::REQUEST_DURATION_SECONDS,
        "Inference request wall-clock seconds by protocol"
    );
    metrics::describe_counter!(
        names::BUDGET_BLOCKS_TOTAL,
        "Budget hard-threshold 402 blocks by scope level"
    );
    metrics::describe_counter!(
        names::BUDGET_FAILOPEN_TOTAL,
        "Budget gate fail-open degradations by reason (budget_read/redis_pending)"
    );
    metrics::describe_counter!(
        names::ADAPTIVE_FAILOPEN_TOTAL,
        "Adaptive rate gate fail-open degradations by reason (admit/on_upstream_throttle/on_success/snapshot/backed_off_slots)"
    );
    metrics::describe_counter!(
        names::RATE_LIMITED_TOTAL,
        "Rate-limit 429 rejections by metric (rpm/tpm)"
    );
    metrics::describe_counter!(names::AUTH_FAILURES_TOTAL, "Auth rejections by reason");
    metrics::describe_counter!(
        names::CREDENTIAL_FALLBACK_TOTAL,
        "Tenant credential fallbacks to shared env key"
    );
    metrics::describe_gauge!(
        names::DEPENDENCY_UP,
        "Dependency readiness (1=up, 0=down) by dependency"
    );
    metrics::describe_gauge!(
        names::NATIVE_PRICE_STALE,
        "CNY native list-price entries whose as_of is older than the staleness window (or missing)"
    );
    metrics::describe_gauge!(
        names::RELOAD_ROUTER_STALE,
        "Router config stale vs kernel after a partial hot-reload (1=stale, 0=consistent)"
    );
    metrics::describe_counter!(
        names::LOSSY_EXTENSIONS_TOTAL,
        "Provider extension lossy downgrades by node and reason"
    );
    metrics::describe_counter!(
        names::ROUTING_DECISIONS_TOTAL,
        "L3 routing decisions by kind and outcome"
    );
    metrics::describe_counter!(
        names::ROUTING_FALLBACK_TOTAL,
        "L3 routing conservative fallbacks to requested model by reason"
    );
    metrics::describe_histogram!(
        names::ROUTING_CONFIDENCE,
        "L3 semantic routing cosine confidence"
    );
    metrics::describe_counter!(
        names::ROUTING_REROUTE_TOTAL,
        "L3 routing cost-tier shifts by from_tier and to_tier"
    );
    metrics::describe_counter!(
        names::SINK_FAILURES_TOTAL,
        "Fire-and-forget sink (metering/retention) persistence failures by sink and reason"
    );
    metrics::describe_counter!(
        names::UPSTREAM_CONTEXT_OVERFLOW_TOTAL,
        "Prompts rejected by every upstream in the chain for exceeding the context window"
    );
    metrics::describe_counter!(
        names::UPSTREAM_FAILED_ATTEMPTS_TOTAL,
        "Failed upstream attempts by HTTP status code (bounded label)"
    );
    metrics::describe_counter!(
        names::UPSTREAM_400_REASONS_TOTAL,
        "Upstream 400 attempts by reason class (bounded label: safety/rate_limit/context_length/thinking_param/invalid_generic/other; classify-only, never retries)"
    );
    metrics::describe_counter!(
        names::GUARDRAIL_POST_FINISH_DROPPED_TOTAL,
        "Content deltas dropped after the finish chunk under irreversible PII redaction (fail-closed; no labels)"
    );
    metrics::describe_counter!(
        names::REQUEST_BODY_TOO_LARGE_TOTAL,
        "Requests rejected by the gateway front-door body byte limit (413) before deserialization"
    );
}

/// 把有界 label 指标的 canonical 序列**预置为 0**。装 recorder 后调用一次。
///
/// 为什么必要：Prometheus 的 `rate()` 在一个**从未被 increment 过**的计数器上返回「无数据」，
/// 而不是 0。于是「这台机器今天一次上游 429 都没有」与「这个指标根本没上报/抓取挂了」在告警规则里
/// **长得一模一样**——健康的零被当成失联。预置后两者才可区分（前者恒 0 线，后者仍无数据）。
///
/// 只预置**真会出现**的那几个标签，不是整张白名单：TZ 把上游非 4xx 的响应全归到不带状态码的
/// `InferenceServer`（见 kernel `SERVER_ERROR_LABEL`），所以 `500`/`504` 在本指标上**永不出现**——
/// 预置它们会造出一条永远为 0 的假线，反而误导排障。
pub fn seed_bounded_series() {
    // 429=上游限速（Layer A）· 402=账户欠费 · 400=含上下文溢出 · server_error=上游 5xx/404/529
    // · none=发出但没等到状态行（传输层失败）。
    for code in ["429", "402", "400", "server_error", "none"] {
        metrics::counter!(names::UPSTREAM_FAILED_ATTEMPTS_TOTAL, names::L_CODE => code)
            .increment(0);
    }
    // 400 原因分类：**整张闭集都预置**（与上面 code 的取舍不同，理由也相反）——六个值**都能**被
    // kernel 的归类函数产出（不像 `500`/`504` 那样在结构上不可能出现），所以每一个 0 线都是真话。
    // 这里尤其不能漏预置 `other`：它是「⑨ 的候选白名单还空着」这个结论的唯一证据面，而「没数据」
    // 会把「今天没有未识别措辞」和「抓取挂了」混成一件事。
    for reason in names::UPSTREAM_400_REASONS {
        metrics::counter!(names::UPSTREAM_400_REASONS_TOTAL, names::L_REASON => *reason)
            .increment(0);
    }
    // 「终块后内容被丢」同样要预置 0：这是个**应当恒为 0** 的信号，而 `rate()` 在从未采样过的计数器上
    // 返回「无数据」——不预置的话，「没有上游乱发」与「抓取挂了」在告警规则里长得一模一样。
    metrics::counter!(names::GUARDRAIL_POST_FINISH_DROPPED_TOTAL).increment(0);
    // 同理：累计缓冲撞上限也是**应当恒为 0** 的信号（两个 kind 都预置）。
    for kind in ["tool_call_bytes", "tool_call_indices"] {
        metrics::counter!(names::GUARDRAIL_STREAM_BUFFER_EXCEEDED_TOTAL, names::L_KIND => kind)
            .increment(0);
    }
}

#[cfg(test)]
mod tests {
    use crate::names;
    use metrics_exporter_prometheus::PrometheusBuilder;

    /// 预置的 canonical 序列必须在**零流量**时就已存在——否则告警分不清「健康的零」与「指标失联」。
    #[test]
    fn seeded_series_exist_before_any_traffic() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, super::seed_bounded_series);
        let out = handle.render();
        for code in ["429", "402", "400", "server_error", "none"] {
            assert!(
                out.contains(&format!(
                    "fflocore_upstream_failed_attempts_total{{code=\"{code}\"}} 0"
                )),
                "canonical 序列 code={code} 应以 0 出现: {out}"
            );
        }
        // 不预置永不出现的码（TZ 把上游 5xx 归到不带状态码的 InferenceServer）。
        assert!(
            !out.contains("code=\"500\""),
            "不得造出永远为 0 的假线: {out}"
        );
        // 400 原因分类：**整张闭集**都预置（六个值都能被归类函数产出，理由与上面相反）。
        // 尤其 `other`：它的「从 0 变正」就是「⑨ 的候选白名单来了」这个信号本身。
        for reason in names::UPSTREAM_400_REASONS {
            assert!(
                out.contains(&format!(
                    "fflocore_upstream_400_reasons_total{{reason=\"{reason}\"}} 0"
                )),
                "400 原因闭集 {reason} 应以 0 出现: {out}"
            );
        }
        // 「终块后内容被丢」是个**应当恒为 0** 的信号：不预置的话，「没有上游乱发」与「抓取挂了」
        // 在告警规则里长得一模一样。
        assert!(
            out.contains("fflocore_guardrail_post_finish_dropped_total 0"),
            "零异常信号应以 0 预置: {out}"
        );
        for kind in ["tool_call_bytes", "tool_call_indices"] {
            assert!(
                out.contains(&format!(
                    "fflocore_guardrail_stream_buffer_exceeded_total{{kind=\"{kind}\"}} 0"
                )),
                "累计上限信号 {kind} 应以 0 预置: {out}"
            );
        }
    }

    /// 用 `build_recorder()` + `with_local_recorder` 局部装配（不碰全局 `install_recorder`，
    /// 避开全进程 once），facade 打点 → `render()` 断言文本含指标名与 label。
    #[test]
    fn local_recorder_renders_counter_with_labels() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            metrics::counter!(
                names::REQUESTS_TOTAL,
                names::L_PROTOCOL => "chat",
                names::L_OUTCOME => "ok",
            )
            .increment(1);
        });
        let out = handle.render();
        assert!(
            out.contains("fflocore_requests_total"),
            "render 应含指标名: {out}"
        );
        assert!(
            out.contains("protocol=\"chat\""),
            "render 应含 protocol label: {out}"
        );
        assert!(
            out.contains("outcome=\"ok\""),
            "render 应含 outcome label: {out}"
        );
    }

    #[test]
    fn lossy_extensions_counter_renders_with_node_and_reason() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            metrics::counter!(
                names::LOSSY_EXTENSIONS_TOTAL,
                names::L_NODE => "cache_control",
                names::L_REASON => "unsupported",
            )
            .increment(1);
        });
        let out = handle.render();
        assert!(
            out.contains("fflocore_lossy_extensions_total"),
            "render 应含 lossy 指标名: {out}"
        );
        assert!(
            out.contains("node=\"cache_control\""),
            "应含 node label: {out}"
        );
        assert!(
            out.contains("reason=\"unsupported\""),
            "应含 reason label: {out}"
        );
    }

    /// F7/G8：sink 失败计数渲染含 sink + reason label（基数有界闭集）。
    #[test]
    fn sink_failures_counter_renders_with_sink_and_reason() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            metrics::counter!(
                names::SINK_FAILURES_TOTAL,
                names::L_SINK => "metering",
                names::L_REASON => "write",
            )
            .increment(1);
            metrics::counter!(
                names::SINK_FAILURES_TOTAL,
                names::L_SINK => "retention",
                names::L_REASON => "s3_upload",
            )
            .increment(1);
        });
        let out = handle.render();
        assert!(
            out.contains("fflocore_sink_failures_total"),
            "render 应含 sink 失败指标名: {out}"
        );
        assert!(out.contains("sink=\"metering\""), "应含 sink label: {out}");
        assert!(
            out.contains("reason=\"s3_upload\""),
            "应含 reason label: {out}"
        );
    }

    /// 预算 fail-open 降级计数渲染含 reason label（基数有界闭集 budget_read/redis_pending）。
    #[test]
    fn budget_failopen_counter_renders_with_reason() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            metrics::counter!(
                names::BUDGET_FAILOPEN_TOTAL,
                names::L_REASON => "budget_read",
            )
            .increment(1);
            metrics::counter!(
                names::BUDGET_FAILOPEN_TOTAL,
                names::L_REASON => "redis_pending",
            )
            .increment(1);
        });
        let out = handle.render();
        assert!(
            out.contains("fflocore_budget_failopen_total"),
            "render 应含预算 fail-open 指标名: {out}"
        );
        assert!(
            out.contains("reason=\"budget_read\""),
            "应含 budget_read reason label: {out}"
        );
        assert!(
            out.contains("reason=\"redis_pending\""),
            "应含 redis_pending reason label: {out}"
        );
    }

    /// 热重载半状态 gauge：1=路由器陈旧、0=一致（无 label，基数恒定）。
    #[test]
    fn reload_router_stale_gauge_renders() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            metrics::gauge!(names::RELOAD_ROUTER_STALE).set(1.0);
        });
        let out = handle.render();
        assert!(
            out.contains("fflocore_reload_router_stale"),
            "render 应含热重载半状态 gauge: {out}"
        );
        assert!(
            out.contains("fflocore_reload_router_stale 1"),
            "gauge 值应为 1（陈旧）: {out}"
        );
    }

    /// 基数守卫（回归护栏）：render 输出绝不含高基数串（trace_id/org_id 等不应出现为 label）。
    #[test]
    fn render_has_no_high_cardinality_labels() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            metrics::counter!(names::REQUESTS_TOTAL, names::L_OUTCOME => "ok").increment(1);
        });
        let out = handle.render();
        for forbidden in ["trace_id", "virtual_key_id", "org_id", "team_id"] {
            assert!(
                !out.contains(forbidden),
                "指标不得含高基数 label {forbidden}: {out}"
            );
        }
    }
}
