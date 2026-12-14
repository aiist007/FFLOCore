//! `fflocore-gateway` —— L0 入口二进制：axum app 组装、配置加载、信号处理。
//!
//! P1.0（本卡）：`/healthz`（存活）+ `/readyz`（就绪，附 L4 内核状态）+ tower 中间件骨架
//! （trace span / request-id 注入 / 超时 / 粗粒度防护占位）+ 可选嵌入 L4 内核 + 优雅退出。
//! 与 L4 同栈 tokio runtime。
//! P1.5：接入四协议路由（`/v1/chat/completions`、`/v1/responses`、`/v1/messages`、Gemini）+ SSE 流式。

use std::net::SocketAddr;

// 模块自 lib 暴露（见 lib.rs）；bin 与集成测试共用同一套 app/state，零行为差异。
use fflocore_gateway::{admin_auth, app, state};

#[tokio::main]
async fn main() {
    let config = fflocore_config::GatewayConfig::from_env();
    // P3a.2：组全局 tracing subscriber（fmt + 可选 OTLP 导出层；默认禁用，配 FFLOCORE_OTLP_ENDPOINT 启用）。
    // `_otel_guard` 须持到 main 结束——Drop 时 shutdown/flush 尾批 span（否则末批 span 丢）。
    let _otel_guard =
        fflocore_observability::build_subscriber(&fflocore_observability::OtelConfig {
            endpoint: config.otlp_endpoint.clone(),
            sample_ratio: config.otlp_sample_ratio,
        });

    // 审计 R1/F1：无 DATABASE_URL = 推理面零鉴权 passthrough（连带跳过预算 / 限流 / 计量 / 审计 / 按租户
    // 凭证注入），等于"开放 LLM 中继"——任意匿名调用者用运营方上游 key 免费推理。安全默认 = fail-fast 拒启动，
    // 除非运营方显式 FFLOCORE_ALLOW_ANONYMOUS=true 知情同意（dev / 骨架 / 离线）。turnkey compose 恒配
    // DATABASE_URL，不受影响。注意：本闸只在生产入口 `main`，不污染 `AppState::with_kernel*` 测试构造路径。
    if config.database_url.is_none() && !config.allow_anonymous {
        panic!(
            "拒绝启动：未配置 DATABASE_URL → 推理面将【零鉴权放行】(开放中继，任意匿名调用者消费上游凭证，\
             无预算 / 限流 / 计量 / 审计)。生产必须设 DATABASE_URL；确需匿名 dev / 离线模式请显式设 \
             FFLOCORE_ALLOW_ANONYMOUS=true (fail-fast，审计 R1)"
        );
    }
    if config.database_url.is_none() {
        tracing::warn!(
            "⚠️ 匿名 passthrough 模式 (FFLOCORE_ALLOW_ANONYMOUS=true 且无 DATABASE_URL)：所有调用者无需 \
             VirtualKey 即可消费上游凭证，且无预算 / 限流 / 计量 / 审计。仅限 dev / 离线，切勿生产暴露 (审计 R1)"
        );
    }

    // SEC-SECRET-1 / AUTHZ-ROLE-MULTIMATCH-5：弱 / 占位 / 角色撞值的 admin 凭证 → fail-fast（同上
    // DATABASE_URL / ALLOW_ANONYMOUS 闸，仅生产入口 `main`，**不污染** `with_kernel*` 测试装配路径）。dev /
    // 离线确需弱凭证请显式 FFLOCORE_ALLOW_WEAK_SECRETS=1|true|on|yes 降级为 warn（真值集对齐 config 的
    // parse_bool_flag / 姊妹闸 FFLOCORE_ALLOW_ANONYMOUS，不再裸 == "true"）。判据见 strength_violations。
    let allow_weak = std::env::var("FFLOCORE_ALLOW_WEAK_SECRETS").is_ok_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes"
        )
    });
    admin_auth::enforce_admin_token_strength(
        &admin_auth::AdminTokens::from_config(&config),
        allow_weak,
    );

    let state = state::AppState::bootstrap(&config).await;

    // RBAC Step 2c（ADR 0015 D6）：起 break-glass 窗口 reaper（每 60s 标过期窗口；配了租户库才起）。
    state.spawn_break_glass_reaper();

    let addr: SocketAddr = config
        .bind
        .parse()
        .unwrap_or_else(|e| panic!("非法监听地址 FFLOCORE_BIND={:?}: {e}", config.bind));

    let router = app::build_router(state.clone());

    // P3a.1：配 FFLOCORE_METRICS_ENABLED（默认 true）→ 装全局 Prometheus recorder（全进程一次，
    // 内含 5s upkeep）+ 挂 /metrics 子 Router。recorder 安装失败仅 warn、绝不阻断启动（观测旁路、fail-open）。
    let router = if config.metrics_enabled {
        match fflocore_observability::install_prometheus() {
            Ok(handle) => {
                tracing::info!("P3a.1 /metrics 已暴露（主端口，无鉴权）");
                router.merge(app::metrics_router(handle))
            }
            Err(e) => {
                tracing::warn!(error = %e, "Prometheus recorder 安装失败，/metrics 不可用（不阻断启动）");
                router
            }
        }
    } else {
        tracing::info!("FFLOCORE_METRICS_ENABLED=false，/metrics 不暴露");
        router
    };

    // 审计 R1：把鉴权启用态暴露为 gauge（recorder 装好后设；未装则 no-op）。`1` = 强制鉴权，
    // `0` = 匿名 passthrough 裸奔——运维据此告警"网关无鉴权运行"。
    metrics::gauge!(fflocore_observability::names::AUTH_ENABLED).set(
        if config.database_url.is_some() {
            1.0
        } else {
            0.0
        },
    );
    // 审计 R2 配套：留存 sink 在役态 gauge——fail-soft 降级（传输不安全 / 建表失败）只有 boot 一条
    // warn，此后整个进程生命周期静默；期望开留存的环境告警 `== 0` 即可抓住「留存不落」。
    metrics::gauge!(fflocore_observability::names::RETENTION_ACTIVE).set(
        if state.retention().is_some() {
            1.0
        } else {
            0.0
        },
    );
    // 热重载半状态 gauge 初值：bootstrap 已据同源配置一致地建好内核+路由器，启动即健康（0）。
    // 运行期 `reload()` 换了内核但路由器重建失败时置 1（半状态持续到下次成功 reload），运维告警 `== 1`。
    metrics::gauge!(fflocore_observability::names::RELOAD_ROUTER_STALE).set(0.0);
    // P1（codebase-analysis §4「钱路径」）：CNY 原生刊例价是人工维护表，厂商调价后会静默漂移、
    // 继续按旧价计费。boot 期按各条 `as_of` 计陈旧（早于「今天 − 90 天」或缺录入日期）→ gauge
    // `fflocore_native_price_stale`（运维告警 `> 0`）+ 逐条 warn 指明该核哪个 provider/model。价表
    // 编译期内嵌、boot 评估即够（重启即重算；与 AUTH_ENABLED/RETENTION_ACTIVE 同为 boot 期一次性闸）。
    {
        const STALE_AFTER_DAYS: i64 = 90;
        // load_builtin 失败（内置表损坏）**绝不**当「0 条陈旧/健康」上报——那会在原生计价恰好不可用
        // 时让 gauge 读作全新鲜，正好打脸本功能的 fail-toward-visible 承诺（codex P2）。编译期内嵌 +
        // builtin_*_parses 测试本应拦坏表，但若 CI 闸失效漏过：此处置哨兵 -1（陈旧度未知）+ error 日志，
        // 运维告警按 `fflocore_native_price_stale != 0`（同时抓 >0 陈旧 与 -1 表损坏两种不健康）。
        match fflocore_discovery::NativePriceTable::load_builtin() {
            Ok(table) => {
                let cutoff = (chrono::Utc::now().date_naive()
                    - chrono::Duration::days(STALE_AFTER_DAYS))
                .format("%Y-%m-%d")
                .to_string();
                let stale = table.stale_entries(&cutoff);
                metrics::gauge!(fflocore_observability::names::NATIVE_PRICE_STALE)
                    .set(stale.len() as f64);
                if !stale.is_empty() {
                    for s in &stale {
                        tracing::warn!(
                            provider = %s.provider,
                            model = %s.model,
                            as_of = s.as_of.as_deref().unwrap_or("<未录入>"),
                            %cutoff,
                            "CNY 原生价陈旧——核对厂商现价后更新 config/discovery/native_prices.cn.toml 的 as_of"
                        );
                    }
                    tracing::warn!(
                        stale = stale.len(),
                        total = table.len(),
                        stale_after_days = STALE_AFTER_DAYS,
                        "原生价过期告警：{}/{} 条陈旧（gauge fflocore_native_price_stale）",
                        stale.len(),
                        table.len()
                    );
                }
            }
            Err(e) => {
                metrics::gauge!(fflocore_observability::names::NATIVE_PRICE_STALE).set(-1.0);
                tracing::error!(
                    error = %e,
                    "CNY 原生价表解析失败——过期监控失效，gauge fflocore_native_price_stale 置 -1 哨兵（陈旧度未知，非健康）"
                );
            }
        }
    }

    // 缺口①：配 FFLOCORE_WEBUI_DIR → 把控制台 dist/ 挂为同源静态托管（fallback）。
    // 镜像上面 /metrics 的条件挂载法；未配则不挂、维持纯 API 行为。
    let router = match &config.webui_dir {
        Some(dir) => {
            if dir.is_dir() {
                tracing::info!(dir = %dir.display(), "缺口① 控制台静态托管已挂载（同源）");
            } else {
                // fail-soft：仍挂载、仍启动，但诚实告警——否则「已挂载」日志会误导（ServeDir 会对所有路径返 404）。
                tracing::warn!(dir = %dir.display(), "FFLOCORE_WEBUI_DIR 指向的目录不存在/不可读，控制台静态托管将对所有路径返回 404（不阻断启动）");
            }
            app::with_webui(router, dir.clone())
        }
        None => router,
    };

    // F4：安全响应头挂最外层（API + 静态全覆盖）——必须在 with_webui/metrics 合并之后，否则覆盖不到
    // 后挂的 ServeDir fallback（见 app::with_security_headers 注释）。
    let router = app::with_security_headers(router, config.csp_strict_connect);

    tracing::info!(%addr, kernel = state.kernel_status(), "fflocore-gateway 启动 (P1.0 骨架)");

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .unwrap_or_else(|e| panic!("绑定监听地址 {addr} 失败: {e}"));

    axum::serve(
        listener,
        // 企业 P1（契约 D4）：携带 ConnectInfo——`POST /v1/org/join` 的兑换限流按**来源套接字 IP**
        // 分桶（不信任 X-Forwarded-For 等可伪造头）。本机直连部署（现网形态）下这是真实来源；
        // 若前置反代，所有连接同源 ⇒ IP 闸退化为全局闸（仍是安全方向的多挡一）。
        router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .expect("服务运行错误");

    fflocore_gateway::ingress::wait_for_sink_tasks().await;
}

/// 优雅退出信号：SIGINT（Ctrl-C，本地）+ SIGTERM（容器编排 `docker stop`/k8s）。
/// 任一到达即触发 axum `with_graceful_shutdown`，排空在途请求后退出（非被 SIGKILL 硬杀）。
async fn shutdown_signal() {
    let ctrl_c = async {
        match tokio::signal::ctrl_c().await {
            Ok(()) => Some(()),
            Err(error) => {
                tracing::error!(%error, "注册 Ctrl-C 处理器失败，将继续等待 SIGTERM");
                std::future::pending::<Option<()>>().await
            }
        }
    };

    #[cfg(unix)]
    let terminate = async {
        let mut sig = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("注册 SIGTERM 处理器失败");
        sig.recv().await;
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => tracing::info!("收到 SIGINT，优雅退出"),
        _ = terminate => tracing::info!("收到 SIGTERM，优雅退出"),
    }
}
