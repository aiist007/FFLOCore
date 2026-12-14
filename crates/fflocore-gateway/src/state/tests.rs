use super::*;

/// P2b.6：`build_notifier` 据 seeds 组装 LogNotifier + 各 enabled webhook（禁用项跳过）。
/// 注入不出网的 mock poster，离线验证装配不 panic、扇出可发。
#[tokio::test]
async fn build_notifier_composes_log_plus_webhooks() {
    let seeds = vec![
        NotifierSeed {
            flavor: NotifierFlavor::Feishu,
            url: "https://h/a".into(),
            secret: Some(fflocore_config::SecretValue::new("s")),
            enabled: true,
        },
        NotifierSeed {
            flavor: NotifierFlavor::Wecom,
            url: "https://h/b".into(),
            secret: None,
            enabled: false, // 禁用项被跳过
        },
    ];
    let poster = Arc::new(NoopPoster);
    let n = build_notifier(&seeds, poster);
    // 不 panic 即装配成功；扇出含 LogNotifier + 1 个启用的 webhook。
    n.notify(fflocore_metering::BudgetAlert {
        org_id: "o".into(),
        scope_level: "team".into(),
        scope_id: "t".into(),
        budget_id: "b".into(),
        spent: "1".into(),
        amount: "1".into(),
    })
    .await;
}

struct NoopPoster;
#[async_trait::async_trait]
impl fflocore_metering::HttpPoster for NoopPoster {
    async fn post(
        &self,
        _url: &str,
        _body: String,
    ) -> Result<fflocore_metering::PostResponse, fflocore_metering::TransportError> {
        Ok(fflocore_metering::PostResponse {
            status: 200,
            body: r#"{"code":0}"#.into(),
        })
    }
}

/// P1.6 验收：`fflocore-providers` 生成的 provider 矩阵配置应能被 TZ 嵌入内核成功加载——
/// 即 emit 出的 provider `type` / `api_base` / `api_key_location = "env::*"` 全部 TZ-合法。
/// 缺失上游 key 不影响加载（`verify_credentials=false`），故离线、无密钥即可跑。
///
/// ⚠️ 嵌入内核要求多线程 runtime（见 `TensorZeroKernel::embedded`）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn builtin_provider_matrix_config_loads_into_embedded_kernel() {
    let cfg = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/providers.toml");
    let built = TensorZeroKernel::embedded(std::path::Path::new(cfg)).await;
    assert!(
        built.is_ok(),
        "provider 矩阵配置应可被嵌入内核加载（schema/provider type/api_base/凭证位置均须 TZ-合法）: {:?}",
        built.err()
    );
}

/// dev 活配置同款守卫：`config/providers.dev.toml` 是 dev 网关的启动配置，坏了直接拒启——
/// 却一直只有生产 providers.toml 有 TZ-加载守卫。routing 梯度 / per-provider `timeouts.*`
/// （failover 超时，2026-08-12 deepseek-v4-flash-0731 补商汤回退链时首次进 dev 文件）等
/// 结构必须 TZ-合法。
///
/// ⚠️ 嵌入内核要求多线程 runtime。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_dev_config_loads_into_embedded_kernel() {
    let cfg = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../config/providers.dev.toml"
    );
    let built = TensorZeroKernel::embedded(std::path::Path::new(cfg)).await;
    assert!(
        built.is_ok(),
        "dev 活配置应可被嵌入内核加载（routing/timeouts/凭证位置均须 TZ-合法），\
         否则 dev 网关下次重启即拒启: {:?}",
        built.err()
    );
}

/// D 线精化验收：热重载用新配置重建内核并原子换上——**成功才换、失败保留旧内核**（fail-safe）。
///
/// ⚠️ 嵌入内核要求多线程 runtime。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_swaps_on_success_and_keeps_old_on_failure() {
    let cfg = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/providers.toml");

    // 起于骨架模式（无配置）：kernel=None。
    let state = AppState::bootstrap(&GatewayConfig::default()).await;
    assert!(state.kernel().is_none(), "默认无配置应为骨架模式");
    assert_eq!(state.kernel_status(), "not_loaded");

    // 热重载到合法配置 → 内核就绪、句柄换上。
    state
        .reload_from_path(Path::new(cfg))
        .await
        .expect("合法 provider 矩阵配置应能重建内核");
    assert!(state.kernel().is_some(), "重载后应有内核句柄");
    assert_eq!(state.kernel_status(), "ready");

    // 再重载到不存在的配置 → 失败，旧内核保留继续服务（句柄仍在、状态不变）。
    let err = state
        .reload_from_path(Path::new("/nonexistent/fflocore-no-such-config.toml"))
        .await;
    assert!(err.is_err(), "不存在的配置应重建失败");
    assert!(
        state.kernel().is_some(),
        "重载失败不得清空旧内核（fail-safe）"
    );
    assert_eq!(state.kernel_status(), "ready", "重载失败不得改动状态");
}

/// 无配置源时 `reload()` 走 NotConfigured（不触网、不构建）。
#[tokio::test]
async fn reload_without_config_path_is_not_configured() {
    let state = AppState::bootstrap(&GatewayConfig::default()).await;
    assert!(
        matches!(state.reload().await, Err(ReloadError::NotConfigured)),
        "无 FFLOCORE_TZ_CONFIG 应返回 NotConfigured"
    );
}

// ---- 实时路由「后台可开」keystone：router 热换 + fail-safe（B1）----

/// 未配路由策略文件 → `reload_router` 返 `Ok(false)`（无可重建），router 保持 None。
#[tokio::test]
async fn reload_router_ok_false_when_no_routing_path() {
    let state = AppState::bootstrap(&GatewayConfig::default()).await;
    assert_eq!(
        state.reload_router().await,
        Ok(false),
        "未配路由策略应 Ok(false)"
    );
    assert!(state.router().is_none(), "未配路由 router 应为 None");
}

/// L2a `reload_genmedia`：未装 S3（无重建上下文）→ Ok(false)（生成子系统无启用前提、无可重建）。
#[tokio::test]
async fn reload_genmedia_ok_false_when_no_s3() {
    let state = AppState::bootstrap(&GatewayConfig::default()).await;
    assert_eq!(
        state.reload_genmedia(),
        Ok(false),
        "未装 S3（无重建上下文）应 Ok(false)"
    );
    assert!(state.genmedia().is_none(), "未配生成子系统应为 None");
}

/// L2b `GenMediaModelSets`：无文件 → 默认 = 编译期 const（向后兼容核心，现状一字不差）。
#[test]
fn genmedia_model_sets_default_equals_const() {
    let sets = GenMediaModelSets::from_config_file(None);
    assert_eq!(sets, GenMediaModelSets::default());
    assert_eq!(sets.image, vec!["gemini-3-pro-image".to_string()]);
    assert_eq!(
        sets.sensenova_image,
        vec![
            "sensenova-u1-fast".to_string(),
            "sensenova-u1.5-lite".to_string()
        ]
    );
    assert!(
        sets.veo.iter().any(|m| m == "veo-3.1-generate-preview"),
        "默认 veo 集含官方模型"
    );
}

/// L2b：某家 `models` 非空 → 整体覆盖该家；其余家缺 → 回退默认 const（per-family 独立）。
#[test]
fn genmedia_model_sets_file_overrides_per_family() {
    let file = fflocore_config::GenMediaConfigFile {
        seedance: fflocore_config::GenMediaUpstreamEntry {
            models: Some(vec!["doubao-custom".to_string()]),
            ..Default::default()
        },
        ..Default::default()
    };
    let sets = GenMediaModelSets::from_config_file(Some(&file));
    assert_eq!(
        sets.seedance,
        vec!["doubao-custom".to_string()],
        "seedance 被整体覆盖"
    );
    let d = GenMediaModelSets::default();
    assert_eq!(sets.image, d.image, "未配的 gemini 回退默认");
    assert_eq!(sets.veo, d.veo, "未配的 veo 回退默认");
}

/// L2b：空 / 全空串 `models` → 回退默认（绝不被空配置清成全拒，防误配致 family 全 400）。
#[test]
fn genmedia_model_sets_empty_falls_back_to_default() {
    let file = fflocore_config::GenMediaConfigFile {
        gemini: fflocore_config::GenMediaUpstreamEntry {
            models: Some(vec!["".to_string(), "   ".to_string()]),
            ..Default::default()
        },
        ..Default::default()
    };
    let sets = GenMediaModelSets::from_config_file(Some(&file));
    assert_eq!(
        sets.image,
        GenMediaModelSets::default().image,
        "全空串应回退默认 const"
    );
}

/// L2b：清洗 = trim + 去空串 + 去重保序（与写侧 `apply_genmedia_toml_models` 一致）。
#[test]
fn genmedia_model_sets_cleans_and_dedups() {
    let file = fflocore_config::GenMediaConfigFile {
        veo: fflocore_config::GenMediaUpstreamEntry {
            models: Some(vec![
                "  veo-x ".to_string(),
                "".to_string(),
                "veo-y".to_string(),
                "veo-x".to_string(),
            ]),
            ..Default::default()
        },
        ..Default::default()
    };
    let sets = GenMediaModelSets::from_config_file(Some(&file));
    assert_eq!(
        sets.veo,
        vec!["veo-x".to_string(), "veo-y".to_string()],
        "trim + 去空串 + 去重保序"
    );
}

/// L2b：`[sensenova].models` 非空 → 整体覆盖 sensenova_image family，gemini（`image`）不受影响（per-family 独立）。
#[test]
fn genmedia_model_sets_sensenova_family_overrides_independently() {
    let file = fflocore_config::GenMediaConfigFile {
        sensenova: fflocore_config::GenMediaUpstreamEntry {
            models: Some(vec!["sensenova-custom".to_string()]),
            ..Default::default()
        },
        ..Default::default()
    };
    let sets = GenMediaModelSets::from_config_file(Some(&file));
    assert_eq!(
        sets.sensenova_image,
        vec!["sensenova-custom".to_string()],
        "sensenova_image 被整体覆盖"
    );
    let d = GenMediaModelSets::default();
    assert_eq!(sets.image, d.image, "未配的 gemini 图像回退默认");
}

/// L2b `is_supported_video`：覆盖 Seedance + Veo 两 family，图像/音频/未知 model 不算视频（submit 400 闸）。
#[test]
fn genmedia_model_sets_is_supported_video_covers_both_families() {
    let sets = GenMediaModelSets {
        image: vec!["img-1".to_string()],
        sensenova_image: vec![],
        audio: vec!["aud-1".to_string()],
        seedance: vec!["s-1".to_string()],
        veo: vec!["v-1".to_string()],
    };
    assert!(sets.is_supported_video("s-1"), "Seedance 成员");
    assert!(sets.is_supported_video("v-1"), "Veo 成员");
    assert!(!sets.is_supported_video("img-1"), "图像非视频");
    assert!(!sets.is_supported_video("aud-1"), "音频非视频");
    assert!(!sets.is_supported_video("unknown"), "未知 model 非视频");
}

/// L2a `GenMediaUpstreams::overlaid_with`：文件值覆盖 env，文件缺的字段回退 env 初值（向后兼容核心）。
#[test]
fn genmedia_upstreams_file_overlays_env_keeps_missing() {
    let env = GenMediaUpstreams {
        gemini_key: Some(SecretValue::new("env-gemini")),
        gemini_base: Some("https://env.test/gemini".to_string()),
        sensenova_key: None,
        sensenova_base: None,
        seedance_key: Some(SecretValue::new("env-ark")),
        seedance_base: None,
        veo_key: None,
        veo_base: None,
        mimo_key: None,
        mimo_base: None,
    };
    // 文件只配 gemini.base_url + veo.api_key——其余字段/整表缺，应回退 env。
    let path = std::env::temp_dir().join("fflocore_l2a_state_overlay.toml");
    std::fs::write(
        &path,
        "[gemini]\nbase_url = \"https://file.test/gemini\"\n\n[veo]\napi_key = \"file-veo\"\n",
    )
    .unwrap();
    let file = load_genmedia_config(&path).expect("应能解析 genmedia 配置");
    let merged = env.overlaid_with(&file);
    // gemini：base_url 被文件覆盖，api_key 文件缺 → 保留 env。
    assert_eq!(
        merged.gemini_base.as_deref(),
        Some("https://file.test/gemini")
    );
    assert_eq!(
        merged.gemini_key.as_ref().map(|k| k.expose()),
        Some("env-gemini")
    );
    // seedance：文件整表缺 → 全保留 env。
    assert_eq!(
        merged.seedance_key.as_ref().map(|k| k.expose()),
        Some("env-ark")
    );
    // veo：api_key 被文件设，base_url 仍 None。
    assert_eq!(
        merged.veo_key.as_ref().map(|k| k.expose()),
        Some("file-veo")
    );
    assert!(merged.veo_base.is_none());
    let _ = std::fs::remove_file(&path);
}

/// L2a grok P2：文件手写空串 api_key/base_url 应**归一化当缺失**回退 env（防 Some("") 落成坏 provider/URL）。
#[test]
fn genmedia_upstreams_empty_string_falls_back_to_env() {
    let env = GenMediaUpstreams {
        gemini_key: Some(SecretValue::new("env-gemini")),
        gemini_base: Some("https://env.test/gemini".to_string()),
        sensenova_key: None,
        sensenova_base: None,
        seedance_key: None,
        seedance_base: None,
        veo_key: None,
        veo_base: None,
        mimo_key: None,
        mimo_base: None,
    };
    // 文件手写空 api_key + 纯空白 base_url → 归一化当缺失 → 回退 env 初值。
    let path = std::env::temp_dir().join("fflocore_l2a_empty_str.toml");
    std::fs::write(&path, "[gemini]\napi_key = \"\"\nbase_url = \"   \"\n").unwrap();
    let file = load_genmedia_config(&path).expect("应能解析");
    let merged = env.overlaid_with(&file);
    assert_eq!(
        merged.gemini_key.as_ref().map(|k| k.expose()),
        Some("env-gemini"),
        "空 api_key 应回退 env（非 Some(\"\")）"
    );
    assert_eq!(
        merged.gemini_base.as_deref(),
        Some("https://env.test/gemini"),
        "空白 base_url 应回退 env"
    );
    let _ = std::fs::remove_file(&path);
}

/// `rebuild_router`：纯条件策略文件（无语义档）→ 不需 embedder，Ok。
#[tokio::test]
async fn rebuild_router_conditional_only_no_embedder_ok() {
    let path = std::env::temp_dir().join("fflocore-test-routing-conditional.toml");
    std::fs::write(&path, "[[routing_policy]]\nmode = \"shadow\"\n").unwrap();
    assert!(
        rebuild_router(&path, None).await.is_ok(),
        "纯条件策略无需 embedder 应成功"
    );
    let _ = std::fs::remove_file(&path);
}

/// `rebuild_router`：活跃（非 off）语义档但无 embedder → Err（提示配 embedder env，fail-safe 不 panic）。
#[tokio::test]
async fn rebuild_router_active_semantic_without_embedder_errs() {
    let path = std::env::temp_dir().join("fflocore-test-routing-semantic.toml");
    std::fs::write(
        &path,
        "[[routing_policy]]\nmode = \"live\"\n[routing_policy.semantic]\nscore_threshold = 0.8\n\
             [[routing_policy.semantic.categories]]\nname = \"simple\"\ntarget_model = \"cheap\"\n\
             tier = \"cheap\"\nutterances = [\"hi\"]\n",
    )
    .unwrap();
    let err = match rebuild_router(&path, None).await {
        Ok(_) => panic!("活跃语义无 embedder 应失败"),
        Err(e) => e,
    };
    assert!(
        err.contains("embedder"),
        "活跃语义无 embedder 应报 embedder：{err}"
    );
    let _ = std::fs::remove_file(&path);
}

/// `rebuild_router`：坏 TOML → Err（解析失败），不 panic。
#[tokio::test]
async fn rebuild_router_malformed_file_errs() {
    let path = std::env::temp_dir().join("fflocore-test-routing-bad.toml");
    std::fs::write(&path, "this is not valid toml {{{").unwrap();
    assert!(rebuild_router(&path, None).await.is_err(), "坏 TOML 应 Err");
    let _ = std::fs::remove_file(&path);
}

/// keystone：经 bootstrap 配路由策略文件 → router 热换 + fail-safe。改文件后 `reload_router` 换上新策略；
/// 文件坏掉时 `reload_router` 返 Err 且**旧 router 保留**（不清空、请求不断）。
#[tokio::test]
async fn reload_router_swaps_on_success_and_keeps_old_on_failure() {
    let path = std::env::temp_dir().join("fflocore-test-routing-hotswap.toml");
    std::fs::write(&path, "[[routing_policy]]\nmode = \"shadow\"\n").unwrap();
    let config = GatewayConfig {
        routing_policies: Some(path.to_string_lossy().into_owned()),
        ..GatewayConfig::default()
    };
    let state = AppState::bootstrap(&config).await;
    assert!(
        state.router().is_some(),
        "bootstrap 配了路由策略应有 router"
    );

    // 改成另一份合法策略 → 重建成功换上。
    std::fs::write(&path, "[[routing_policy]]\nmode = \"live\"\n").unwrap();
    assert_eq!(
        state.reload_router().await,
        Ok(true),
        "合法策略热换应 Ok(true)"
    );
    assert!(state.router().is_some(), "热换后 router 仍在");

    // 文件坏掉 → 重建失败，旧 router 保留（fail-safe）。
    std::fs::write(&path, "garbage {{{").unwrap();
    assert!(state.reload_router().await.is_err(), "坏策略应 Err");
    assert!(
        state.router().is_some(),
        "重建失败不得清空旧 router（fail-safe）"
    );
    let _ = std::fs::remove_file(&path);
}

/// overlay 热换后，`KernelSlot` 里那几张 **resolver 派生**表必须跟着重算（codex #524 P2）。
///
/// 修复前 `swap_model_library` 只 `store` 了新 resolver：展示侧（直读热槽）立刻见新值，而**请求路径**
/// 读的是槽里 bootstrap/reload 期算好的旧值——改 `max_output` / 值域 / 上下文得等一次无关的全量 reload
/// 或重启才跟上，「上传 overlay 即时生效」这条路对这三件事等于半生效。
/// 用真实 `config/providers.toml` + 内置 overrides 做基线，overlay 只改一处、验请求路径立刻跟上。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overlay_swap_refreshes_resolver_derived_catalog() {
    let cfg = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/providers.toml");
    let config = GatewayConfig {
        tensorzero_config: Some(cfg.to_string()),
        ..GatewayConfig::default()
    };
    let state = AppState::bootstrap(&config).await;
    // 基线（前提不成立则本闸证不了任何东西）：实测值域进了链内交集、目录 max_output 进了 anthropic 兜底表。
    let before_levels = state
        .kernel_generation()
        .effort_levels("deepseek-v4-flash")
        .to_vec();
    assert!(
        before_levels.contains(&fflocore_discovery::EffortLevel::XHigh),
        "基线应含实测值域 xhigh: {before_levels:?}"
    );
    let before_max = state
        .kernel_generation()
        .anthropic_default_max_tokens("claude-sonnet-5");
    assert!(
        before_max.is_some(),
        "基线应有 anthropic 线 max_tokens 兜底值"
    );

    // 一份 overlay 同时动两处：收窄商汤那条腿的值域、改小 claude-sonnet-5 的 max_output。
    let overlay = fflocore_discovery::ModelLibraryOverlay::from_toml_str(
        r#"
[[override]]
provider_id = "sensenova"
model_id = "deepseek-v4-flash"
reasoning_effort_levels = ["none", "low"]

[[override]]
provider_id = "anthropic"
model_id = "claude-sonnet-5"
max_output = 4096
"#,
    )
    .expect("overlay 应可解析");
    state.swap_model_library(overlay).await.expect("热换应成功");

    let after_levels = state
        .kernel_generation()
        .effort_levels("deepseek-v4-flash")
        .to_vec();
    assert_eq!(
        after_levels,
        vec![
            fflocore_discovery::EffortLevel::None,
            fflocore_discovery::EffortLevel::Low
        ],
        "收窄一条腿的值域后，请求路径读到的链内交集应立刻跟着窄（不必等全量 reload）: {after_levels:?}"
    );
    assert_eq!(
        state
            .kernel_generation()
            .anthropic_default_max_tokens("claude-sonnet-5"),
        Some(4096),
        "overlay 改了 max_output，anthropic 线兜底回填值应立刻跟上"
    );
}

/// `POST /admin/reload` 路径：内核与 router **独立**（grok B1 复核 P2）——router 重建失败只 warn、
/// 不让内核 reload 回退。配齐内核配置 + 路由策略 → 改坏路由文件后 `reload()` 仍 Ok（内核重载成功）、
/// 旧 router 保留。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_keeps_router_on_router_rebuild_failure() {
    let cfg = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/providers.toml");
    let rpath = std::env::temp_dir().join("fflocore-test-reload-router-warn.toml");
    std::fs::write(&rpath, "[[routing_policy]]\nmode = \"shadow\"\n").unwrap();
    let config = GatewayConfig {
        tensorzero_config: Some(cfg.to_string()),
        routing_policies: Some(rpath.to_string_lossy().into_owned()),
        ..GatewayConfig::default()
    };
    let state = AppState::bootstrap(&config).await;
    assert!(state.router().is_some(), "配了路由策略应有 router");

    // 改坏路由文件 → reload()：内核重载成功（Ok），router 重建失败仅 warn、旧 router 保留。
    std::fs::write(&rpath, "garbage {{{").unwrap();
    assert!(
        state.reload().await.is_ok(),
        "内核可重载则 reload() 应 Ok（router 失败不阻内核）"
    );
    assert!(
        state.router().is_some(),
        "router 重建失败不得清空旧 router（内核/router 二者独立）"
    );
    let _ = std::fs::remove_file(&rpath);
}

/// 半状态可观测（codebase-analysis §4 P2）：`reload()` 换了内核但路由器重建失败 → gauge
/// `fflocore_reload_router_stale` 置 1（持久半状态，非瞬时）；随后成功的 `reload_router` 归 0。
/// 局部 recorder + current-thread `block_on`（与 `credential_fallback_increments_counter` 同款，确保
/// facade 打点被局部 recorder 收）。
#[test]
fn reload_router_failure_sets_stale_gauge_then_clears() {
    use metrics_exporter_prometheus::PrometheusBuilder;
    let cfg = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/providers.toml");
    let rpath = std::env::temp_dir().join("fflocore-test-reload-stale-gauge.toml");
    std::fs::write(&rpath, "[[routing_policy]]\nmode = \"shadow\"\n").unwrap();
    let config = GatewayConfig {
        tensorzero_config: Some(cfg.to_string()),
        routing_policies: Some(rpath.to_string_lossy().into_owned()),
        ..GatewayConfig::default()
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let state = rt.block_on(AppState::bootstrap(&config));

    let recorder = PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    metrics::with_local_recorder(&recorder, || {
        // 改坏路由文件 → reload()：内核 Ok、路由器重建失败 → gauge 置 1（半状态）。
        std::fs::write(&rpath, "garbage {{{").unwrap();
        rt.block_on(async {
            assert!(state.reload().await.is_ok(), "内核可重载则 reload() 应 Ok");
        });
        assert!(
            handle.render().contains("fflocore_reload_router_stale 1"),
            "内核换、路由器失败 → 半状态 gauge 须置 1: {}",
            handle.render()
        );

        // 修好路由文件 → reload_router() 成功 → gauge 归 0（重新一致）。
        std::fs::write(&rpath, "[[routing_policy]]\nmode = \"shadow\"\n").unwrap();
        rt.block_on(async {
            assert_eq!(state.reload_router().await, Ok(true), "修好后应重建成功");
        });
        assert!(
            handle.render().contains("fflocore_reload_router_stale 0"),
            "路由器重新一致 → 半状态 gauge 须归 0: {}",
            handle.render()
        );
    });
    let _ = std::fs::remove_file(&rpath);
}

/// P2b.3：未配 redis/rate_limits → 无限流闸（passthrough），/readyz 报 disabled。
#[tokio::test]
async fn rate_limiter_none_when_unconfigured() {
    let st = AppState::with_kernel(None);
    assert!(
        st.rate_limiter().is_none(),
        "未配 redis/rate_limits → 无闸 passthrough"
    );
    assert_eq!(st.rate_limiter_status(), "disabled");
}

/// P3b.1：未配 FFLOCORE_CLICKHOUSE_URL → 无留存 sink（passthrough）；注入后经 getter 可取出。
#[test]
fn retention_none_when_unconfigured_some_when_injected() {
    use fflocore_retention::{InferenceRecord, RetentionSink};

    let st = AppState::with_kernel(None);
    assert!(
        st.retention().is_none(),
        "未配 FFLOCORE_CLICKHOUSE_URL → 无留存 sink"
    );

    struct NoopRetention;
    #[async_trait::async_trait]
    impl RetentionSink for NoopRetention {
        async fn record(&self, _rec: InferenceRecord) {}
    }
    let st = AppState::with_kernel_resolver_retention(None, None, Arc::new(NoopRetention));
    assert!(
        st.retention().is_some(),
        "注入的留存 sink 应可经 getter 取出"
    );
}

/// P2b.2：未配 DATABASE_URL/预算 → 无预算闸（passthrough，零行为变更）。
#[tokio::test]
async fn bootstrap_without_budgets_has_no_gate() {
    let state = AppState::bootstrap(&GatewayConfig::default()).await;
    assert!(
        state.budget_gate().is_none(),
        "未配 DATABASE_URL/预算 → 无预算闸（passthrough）"
    );
}

/// P2b.2（codex 复核 P1）：配了 FFLOCORE_BUDGETS 但文件不可加载 → **fail-fast**（拒绝无闸放行）。
#[tokio::test]
#[should_panic(expected = "FFLOCORE_BUDGETS")]
async fn bootstrap_with_unloadable_budgets_fails_fast() {
    let cfg = GatewayConfig {
        database_url: Some("postgres://u:p@127.0.0.1:5432/db".into()),
        budgets: Some("/nonexistent/fflocore-no-such-budgets.toml".into()),
        ..GatewayConfig::default()
    };
    let _ = AppState::bootstrap(&cfg).await; // 预算文件读不到 → expect panic
}

/// codex 复核 P2：配了 FFLOCORE_NOTIFIERS（非法文件）即使**没配预算闸**也须 fail-fast——
/// 否则坏的告警出口配置会静默通过启动，违背「配了即必须可解析」契约（修前 notifier 校验
/// 嵌在预算闸分支内，无 DATABASE_URL/FFLOCORE_BUDGETS 时根本不加载、坏文件被静默吞）。
#[tokio::test]
#[should_panic(expected = "FFLOCORE_NOTIFIERS")]
async fn bootstrap_with_unloadable_notifiers_fails_fast() {
    let cfg = GatewayConfig {
        // 故意不配 database_url/budgets：codex P2 的场景正是「无预算闸却配了告警出口」。
        notifiers: Some("/nonexistent/fflocore-no-such-notifiers.toml".into()),
        ..GatewayConfig::default()
    };
    let _ = AppState::bootstrap(&cfg).await; // 告警出口文件读不到 → expect panic
}

/// P2b.3（codex final P2）：配了 FFLOCORE_RATE_LIMITS 但缺 DATABASE_URL → **fail-fast**。
/// 否则 authorize 恒 passthrough、tenant=None，限流闸永不触发 → 配了即静默失效。
#[tokio::test]
#[should_panic(expected = "DATABASE_URL")]
async fn bootstrap_rate_limits_without_database_url_fails_fast() {
    let cfg = GatewayConfig {
        redis_url: Some("redis://127.0.0.1:6379".into()),
        rate_limits: Some("/nonexistent/fflocore-no-such-ratelimits.toml".into()),
        // 故意不配 database_url：限流无租户解析会静默失效。
        ..GatewayConfig::default()
    };
    let _ = AppState::bootstrap(&cfg).await; // 缺 DATABASE_URL → fail-fast panic
}

/// P2b.4：AppState 据 OrgId **异步**解析凭证，只取该 org 自己的 slot（经 FileBackend；边界包 ClientSecretString）。
#[tokio::test]
async fn resolve_credentials_async_only_that_org() {
    use fflocore_config::SecretValue;

    let mut creds = TenantCredentials::new();
    creds.insert(
        OrgId("acme".to_string()),
        "acme_slot",
        SecretValue::new("sk-acme"),
    );
    creds.insert(
        OrgId("globex".to_string()),
        "globex_slot",
        SecretValue::new("sk-globex"),
    );

    let state = AppState::with_kernel_resolver_credentials(None, None, Arc::new(creds));

    // acme：只拿到 acme_slot（值已包成 ClientSecretString，断言只看 key 集即可证不串）。
    // FileBackend 恒 `Ok`（无后端故障），故 `.unwrap()` 安全（F0 后返回 Result）。
    let acme = state
        .resolve_credentials(&OrgId("acme".to_string()))
        .await
        .unwrap();
    assert_eq!(
        acme.keys().cloned().collect::<Vec<_>>(),
        vec!["acme_slot".to_string()],
        "acme 只注入自己的 slot，绝不含 globex_slot"
    );

    // 未知 org → `Ok(空)`（合法无凭证，非故障）。
    assert!(
        state
            .resolve_credentials(&OrgId("ghost".to_string()))
            .await
            .unwrap()
            .is_empty(),
        "未配置的 org 解析为 Ok(空)"
    );
}

/// P3a.1：org 无凭证回落记 `fflocore_credential_fallback_total`（兑现 P2b.4「metric 顺延」留账）。
/// 局部 recorder + current-thread `block_on`（同线程，确保 facade 打点被局部 recorder 收）。
#[test]
fn credential_fallback_increments_counter() {
    use metrics_exporter_prometheus::PrometheusBuilder;
    let recorder = PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let state =
        AppState::with_kernel_resolver_credentials(None, None, Arc::new(TenantCredentials::new()));
    metrics::with_local_recorder(&recorder, || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let _ = state.resolve_credentials(&OrgId("ghost".to_string())).await;
        });
    });
    assert!(
        handle
            .render()
            .contains("fflocore_credential_fallback_total"),
        "org 无凭证回落须记 counter"
    );
}

/// 测试侧读 `ClientSecretString` 明文：借 TZ 为客户端请求序列化实现的 `Serialize`（生产侧仍 Debug 脱敏）。
fn secret_of(v: &ClientSecretString) -> String {
    serde_json::to_value(v)
        .unwrap()
        .as_str()
        .unwrap()
        .to_string()
}

/// **P0-1/⑥ 会话粘性**：同一会话反复请求 → 钉在**同一个**池成员上（这才是不砸 per-key 缓存的前提）；
/// 不同会话 → 散到不同成员上（负载仍要分散）；**没有会话 id → 行为逐字退回原来的每请求轮询**。
///
/// 反向对照（写这条时验过）：把 `session_sticky_cursor` 的调用换成原来的裸 `fetch_add` →
/// 第一条断言（同会话同成员）立刻失败 —— 因为轮询每请求换一个成员，正是要修的那个行为。
#[tokio::test]
async fn credential_rotation_is_sticky_per_session() {
    use fflocore_config::SecretValue;

    let mut creds = TenantCredentials::new();
    creds.set_global("sensenova_api_key", SecretValue::new("sk-sensenova-1"));
    creds.set_global("sensenova2_api_key", SecretValue::new("sk-sensenova-2"));
    let rotation = HashMap::from([(
        "sensenova_api_key".to_string(),
        vec![
            "sensenova_api_key".to_string(),
            "sensenova2_api_key".to_string(),
        ],
    )]);
    let state =
        AppState::with_secrets_rotation(Arc::new(FileBackend::new(creds)), &rotation, false);
    let org = OrgId("acme".to_string());

    // ① 同一会话：连发 6 次，每次都必须选中同一个成员。
    let mut chosen_by_a = Vec::new();
    for _ in 0..6 {
        let (_, rotated) = state
            .resolve_credentials_tracked(&org, Some("sensenova"), "", "sess-A")
            .await
            .unwrap();
        assert_eq!(rotated.len(), 1, "本请求只该轮换 sensenova 这一个池");
        chosen_by_a.push(rotated[0].chosen.clone());
    }
    assert!(
        chosen_by_a.windows(2).all(|w| w[0] == w[1]),
        "同一会话必须钉在同一成员上，实得 {chosen_by_a:?}"
    );

    // ② **没有会话 id**：必须退回原来的每请求轮询（旧行为逐字保留）——两次相邻请求会换成员。
    let mut chosen_no_session = Vec::new();
    for _ in 0..4 {
        let (_, rotated) = state
            .resolve_credentials_tracked(&org, Some("sensenova"), "", "")
            .await
            .unwrap();
        chosen_no_session.push(rotated[0].chosen.clone());
    }
    assert_ne!(
        chosen_no_session[0], chosen_no_session[1],
        "无会话 id 时应仍是每请求轮询（旧行为不许变）：{chosen_no_session:?}"
    );

    // ③ 不同会话：整体要散到两个成员上（粘性不等于把所有人钉到同一个账号）。
    let mut seen = std::collections::HashSet::new();
    for i in 0..32 {
        let (_, rotated) = state
            .resolve_credentials_tracked(&org, Some("sensenova"), "", &format!("sess-{i}"))
            .await
            .unwrap();
        seen.insert(rotated[0].chosen.clone());
    }
    assert_eq!(
        seen.len(),
        2,
        "32 个会话应散到池里两个成员上，实得 {seen:?}"
    );
}

/// 方案 A 路由归属限定（独立审查发现）：轮换只作用于本请求真正路由到的池。凭证 map 含全局所有 slot，
/// 若不限定，打到 qwen 的请求也会轮换 sensenova 池、误记账号用量/失败。route_provider=Some("qwen") →
/// sensenova 池整体跳过（base 值不动、无选中 slot）；Some("sensenova") → 正常轮换。
#[tokio::test]
async fn credential_rotation_scoped_to_route_provider() {
    use fflocore_config::SecretValue;

    let mut creds = TenantCredentials::new();
    creds.set_global("sensenova_api_key", SecretValue::new("sk-sensenova-1"));
    creds.set_global("sensenova2_api_key", SecretValue::new("sk-sensenova-2"));
    let rotation = HashMap::from([(
        "sensenova_api_key".to_string(),
        vec![
            "sensenova_api_key".to_string(),
            "sensenova2_api_key".to_string(),
        ],
    )]);
    let state =
        AppState::with_secrets_rotation(Arc::new(FileBackend::new(creds)), &rotation, false);
    let org = OrgId("acme".to_string());

    // 路由到 qwen（非 sensenova）→ sensenova 池不参与：base 值保持原样、无选中 slot。
    for _ in 0..3 {
        let (map, rotated) = state
            .resolve_credentials_tracked(&org, Some("qwen"), "", "")
            .await
            .unwrap();
        assert!(rotated.is_empty(), "非本请求路由的池不应轮换: {rotated:?}");
        assert_eq!(
            secret_of(&map["sensenova_api_key"]),
            "sk-sensenova-1",
            "打到 qwen 的请求绝不轮换 sensenova 池的 base 值"
        );
    }

    // 路由到 sensenova → 正常轮换（base 值被成员覆写、有选中 slot）。
    let (_, rotated) = state
        .resolve_credentials_tracked(&org, Some("sensenova"), "", "")
        .await
        .unwrap();
    assert_eq!(
        rotated
            .iter()
            .map(|p| p.chosen.as_str())
            .collect::<Vec<_>>(),
        vec!["sensenova_api_key"],
        "路由到 sensenova 的请求正常轮换本池"
    );
    // 快照随选中槽一并回传（ingress 跨槽重试据此换 key，不事后反查活状态——见 `RotatedPool` 文档）。
    assert_eq!(
        rotated[0].base, "sensenova_api_key",
        "回传被覆写的 base 槽名"
    );
    assert!(
        rotated[0].members.len() >= 2,
        "回传该池成员表快照，供换 key 时选未试过的成员: {:?}",
        rotated[0].members
    );
}

/// 方案 A（`FFLOCORE_CREDENTIAL_ROTATION`）：resolve 末端按池成员**逐请求轮询**覆写 base slot 值——
/// 6 次解析依次拿到 sk-1/sk-2/sk-3/sk-1/…（成员声明序），成员 slot 本身原样保留（TZ 忽略未引用 slot）。
#[tokio::test]
async fn credential_rotation_round_robins_present_members() {
    use fflocore_config::SecretValue;

    let mut creds = TenantCredentials::new();
    creds.set_global("sensenova_api_key", SecretValue::new("sk-1"));
    creds.set_global("sensenova2_api_key", SecretValue::new("sk-2"));
    creds.set_global("sensenova3_api_key", SecretValue::new("sk-3"));
    let rotation = HashMap::from([(
        "sensenova_api_key".to_string(),
        vec![
            "sensenova_api_key".to_string(),
            "sensenova2_api_key".to_string(),
            "sensenova3_api_key".to_string(),
        ],
    )]);
    let state =
        AppState::with_secrets_rotation(Arc::new(FileBackend::new(creds)), &rotation, false);

    let mut seen = Vec::new();
    for _ in 0..6 {
        let map = state
            .resolve_credentials(&OrgId("acme".to_string()))
            .await
            .unwrap();
        assert_eq!(map.len(), 3, "成员 slot 原样保留（TZ 忽略未引用 slot）");
        seen.push(secret_of(&map["sensenova_api_key"]));
    }
    assert_eq!(
        seen,
        vec!["sk-1", "sk-2", "sk-3", "sk-1", "sk-2", "sk-3"],
        "base slot 值按成员声明序逐请求轮询"
    );
}

/// `credential_rotation_membership`：池全部成员（含 base 自身）→ base 映射，供**禁删护栏**（拦轮换成员误删）
/// 与控制台「轮换成员」标注。池外 slot 不在映射（不受护栏影响）。
#[tokio::test]
async fn credential_rotation_membership_maps_all_members_to_base() {
    use fflocore_config::SecretValue;

    let mut creds = TenantCredentials::new();
    creds.set_global("sensenova_api_key", SecretValue::new("sk-1"));
    creds.set_global("sensenova2_api_key", SecretValue::new("sk-2"));
    let rotation = HashMap::from([(
        "sensenova_api_key".to_string(),
        vec![
            "sensenova_api_key".to_string(),
            "sensenova2_api_key".to_string(),
        ],
    )]);
    let state =
        AppState::with_secrets_rotation(Arc::new(FileBackend::new(creds)), &rotation, false);

    let m = state.credential_rotation_membership();
    assert_eq!(
        m.get("sensenova_api_key").map(String::as_str),
        Some("sensenova_api_key"),
        "base 自身也算成员 → 映射到 base"
    );
    assert_eq!(
        m.get("sensenova2_api_key").map(String::as_str),
        Some("sensenova_api_key"),
        "轮换成员 → 映射到池 base（禁删护栏据此拦）"
    );
    assert_eq!(m.get("qwen_api_key"), None, "池外 slot 不在映射");
}

/// 控制台热切（`PUT /admin/credentials/rotation` → [`AppState::swap_credential_rotation`]）：
/// 换池对**后续请求**即时生效——新成员进轮换、被删的池不再轮换、禁删护栏同步跟着变，全程无需重启。
/// 游标继承（同 base）也在此钉死：换池不把轮询重置回成员 0，否则频繁编辑会把流量偏压在头几把 key 上。
#[tokio::test]
async fn swap_credential_rotation_takes_effect_without_restart() {
    use fflocore_config::SecretValue;

    let mut creds = TenantCredentials::new();
    creds.set_global("sensenova_api_key", SecretValue::new("sk-1"));
    creds.set_global("sensenova2_api_key", SecretValue::new("sk-2"));
    creds.set_global("sensenova3_api_key", SecretValue::new("sk-3"));
    // 起手只有 base+2 两把在池里。
    let rotation = HashMap::from([(
        "sensenova_api_key".to_string(),
        vec![
            "sensenova_api_key".to_string(),
            "sensenova2_api_key".to_string(),
        ],
    )]);
    let state =
        AppState::with_secrets_rotation(Arc::new(FileBackend::new(creds)), &rotation, false);
    let org = OrgId("acme".to_string());
    let seen_before = state.resolve_credentials(&org).await.unwrap();
    assert_eq!(
        secret_of(&seen_before["sensenova_api_key"]),
        "sk-1",
        "游标 0 → 首个成员"
    );
    assert_eq!(
        state
            .credential_rotation_membership()
            .get("sensenova3_api_key"),
        None,
        "热切前 3 号不在池、不受禁删护栏保护"
    );

    // 控制台把 3 号加进池（落盘那步在 admin 层，这里只验运行时热切这一半）。
    state.swap_credential_rotation(&HashMap::from([(
        "sensenova_api_key".to_string(),
        vec![
            "sensenova_api_key".to_string(),
            "sensenova2_api_key".to_string(),
            "sensenova3_api_key".to_string(),
        ],
    )]));
    assert_eq!(
        state
            .credential_rotation_membership()
            .get("sensenova3_api_key")
            .map(String::as_str),
        Some("sensenova_api_key"),
        "新成员即时受禁删护栏保护（无需重启）"
    );
    let mut seen = std::collections::HashSet::new();
    for _ in 0..3 {
        let map = state.resolve_credentials(&org).await.unwrap();
        seen.insert(secret_of(&map["sensenova_api_key"]).to_string());
    }
    assert_eq!(
        seen,
        ["sk-1", "sk-2", "sk-3"].map(String::from).into(),
        "三把 key 都轮到 = 新成员即时进轮换；且游标继承（未归零重来）故三次恰好覆盖全池"
    );

    // 清空池：不再轮换、护栏也随之解除（否则控制台删了池，key 却永远删不掉）。
    state.swap_credential_rotation(&HashMap::new());
    assert!(
        state.credential_rotation_membership().is_empty(),
        "池清空 → 护栏解除"
    );
    for _ in 0..2 {
        let map = state.resolve_credentials(&org).await.unwrap();
        assert_eq!(
            secret_of(&map["sensenova_api_key"]),
            "sk-1",
            "无池 → base 槽回到自己的值，不再被覆写"
        );
    }
}

/// 池成员未在解析结果中在场（凭证文件缺 slot 的运维中间态）→ 在场成员 <2，no-op，base 值不动。
#[tokio::test]
async fn credential_rotation_noop_when_members_absent() {
    use fflocore_config::SecretValue;

    let mut creds = TenantCredentials::new();
    creds.set_global("sensenova_api_key", SecretValue::new("sk-1")); // 只有 base 在场
    let rotation = HashMap::from([(
        "sensenova_api_key".to_string(),
        vec![
            "sensenova_api_key".to_string(),
            "sensenova2_api_key".to_string(),
        ],
    )]);
    let state =
        AppState::with_secrets_rotation(Arc::new(FileBackend::new(creds)), &rotation, false);

    for _ in 0..2 {
        let map = state
            .resolve_credentials(&OrgId("acme".to_string()))
            .await
            .unwrap();
        assert_eq!(
            secret_of(&map["sensenova_api_key"]),
            "sk-1",
            "缺成员 → 不轮换"
        );
    }
}

/// 软 BYOK 不变量（独立审查 HIGH 发现的修复钉死）：**非强制** org 自备了池 base slot →
/// 该池整体跳过轮换，org 自备 key 100% 生效——绝不被全局共享成员盖回（「org 自备 key 盖过
/// 平台 key」，policy.rs resolve_effective 明文语义）。
#[tokio::test]
async fn credential_rotation_skips_pool_when_org_owns_base() {
    use fflocore_config::SecretValue;

    let mut creds = TenantCredentials::new();
    creds.set_global("sensenova_api_key", SecretValue::new("sk-shared-1"));
    creds.set_global("sensenova2_api_key", SecretValue::new("sk-shared-2"));
    creds.insert(
        OrgId("acme".to_string()),
        "sensenova_api_key",
        SecretValue::new("sk-own"),
    );
    let rotation = HashMap::from([(
        "sensenova_api_key".to_string(),
        vec![
            "sensenova_api_key".to_string(),
            "sensenova2_api_key".to_string(),
        ],
    )]);
    let state =
        AppState::with_secrets_rotation(Arc::new(FileBackend::new(creds)), &rotation, false);

    for _ in 0..4 {
        let map = state
            .resolve_credentials(&OrgId("acme".to_string()))
            .await
            .unwrap();
        assert_eq!(
            secret_of(&map["sensenova_api_key"]),
            "sk-own",
            "org 自备 base → 池跳过，自备 key 绝不被全局成员盖回"
        );
    }
    // 无自备 slot 的 org 不受影响，照常轮换。
    let mut seen = Vec::new();
    for _ in 0..2 {
        let map = state
            .resolve_credentials(&OrgId("globex".to_string()))
            .await
            .unwrap();
        seen.push(secret_of(&map["sensenova_api_key"]));
    }
    assert_eq!(
        seen,
        vec!["sk-shared-1", "sk-shared-2"],
        "全局池 org 照常轮换"
    );
}

/// 软 BYOK 不变量·镜像方向：非强制 org 自备了池**成员** slot → 该池同样整体跳过——
/// org 私 key 绝不被轮进平台 base 条目的流量。
#[tokio::test]
async fn credential_rotation_skips_pool_when_org_owns_member() {
    use fflocore_config::SecretValue;

    let mut creds = TenantCredentials::new();
    creds.set_global("sensenova_api_key", SecretValue::new("sk-shared-1"));
    creds.insert(
        OrgId("acme".to_string()),
        "sensenova2_api_key",
        SecretValue::new("sk-own-2"),
    );
    let rotation = HashMap::from([(
        "sensenova_api_key".to_string(),
        vec![
            "sensenova_api_key".to_string(),
            "sensenova2_api_key".to_string(),
        ],
    )]);
    let state =
        AppState::with_secrets_rotation(Arc::new(FileBackend::new(creds)), &rotation, false);

    for _ in 0..4 {
        let map = state
            .resolve_credentials(&OrgId("acme".to_string()))
            .await
            .unwrap();
        assert_eq!(
            secret_of(&map["sensenova_api_key"]),
            "sk-shared-1",
            "org 自备成员 → 池跳过，私 key 绝不被轮进平台 base 条目"
        );
    }
}

/// BYOK 强制 org 走 `resolve_own`（排除全局层）→ 全局池成员不在场、轮换自然 no-op——**绝不把全局
/// 共享 key 轮进 BYOK org**（数据驻留红线）。org 自备 base slot 原值保留。
#[tokio::test]
async fn credential_rotation_never_injects_global_members_into_byok_org() {
    use fflocore_config::SecretValue;

    let mut creds = TenantCredentials::new();
    creds.set_global("sensenova_api_key", SecretValue::new("sk-shared-1"));
    creds.set_global("sensenova2_api_key", SecretValue::new("sk-shared-2"));
    creds.insert(
        OrgId("acme".to_string()),
        "sensenova_api_key",
        SecretValue::new("sk-own"),
    );
    let rotation = HashMap::from([(
        "sensenova_api_key".to_string(),
        vec![
            "sensenova_api_key".to_string(),
            "sensenova2_api_key".to_string(),
        ],
    )]);
    let state = AppState::with_secrets_rotation(Arc::new(FileBackend::new(creds)), &rotation, true);

    for _ in 0..2 {
        let map = state
            .resolve_credentials(&OrgId("acme".to_string()))
            .await
            .unwrap();
        assert_eq!(
            map.keys().cloned().collect::<Vec<_>>(),
            vec!["sensenova_api_key".to_string()],
            "BYOK 强制只注入自备 slot"
        );
        assert_eq!(
            secret_of(&map["sensenova_api_key"]),
            "sk-own",
            "全局共享 key 绝不轮进 BYOK org"
        );
    }
}

/// 轮换施加时记 `fflocore_credential_rotation_total{slot=<被选成员>}`——同厂多账号场景下
/// 账号级分配的唯一可观测点（TZ 不暴露 serving key）。
#[test]
fn credential_rotation_increments_counter_with_slot_label() {
    use fflocore_config::SecretValue;
    use metrics_exporter_prometheus::PrometheusBuilder;

    let recorder = PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let mut creds = TenantCredentials::new();
    creds.set_global("sensenova_api_key", SecretValue::new("sk-1"));
    creds.set_global("sensenova2_api_key", SecretValue::new("sk-2"));
    let rotation = HashMap::from([(
        "sensenova_api_key".to_string(),
        vec![
            "sensenova_api_key".to_string(),
            "sensenova2_api_key".to_string(),
        ],
    )]);
    let state =
        AppState::with_secrets_rotation(Arc::new(FileBackend::new(creds)), &rotation, false);
    metrics::with_local_recorder(&recorder, || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let _ = state.resolve_credentials(&OrgId("acme".to_string())).await;
        });
    });
    let out = handle.render();
    assert!(
        out.contains("fflocore_credential_rotation_total")
            && out.contains("slot=\"sensenova_api_key\""),
        "轮换须记带 slot label 的 counter: {out}"
    );
}

/// F0（pilot 前复审，codex 捞）：secrets 后端**真故障** → `resolve_credentials` 返 `Err`（fail-closed，
/// 不静默回落共享 key）+ 记 `fflocore_credential_backend_failures_total`（区别 `Ok(空)` 的合法无凭证回落）。
#[test]
fn credential_backend_failure_fails_closed_and_counts() {
    use async_trait::async_trait;
    use fflocore_config::SecretValue;
    use fflocore_secrets::SecretsError;
    use metrics_exporter_prometheus::PrometheusBuilder;

    /// 恒返 `Err(Backend)` 的 secrets 后端，模拟 Vault 不可达。
    struct FailingBackend;
    #[async_trait]
    impl SecretBackend for FailingBackend {
        async fn resolve_all(
            &self,
            _org: &OrgId,
        ) -> Result<HashMap<String, SecretValue>, SecretsError> {
            Err(SecretsError::Backend("simulated vault outage".into()))
        }
        async fn health_check(&self) -> Result<(), SecretsError> {
            Err(SecretsError::Backend("down".into()))
        }
    }

    let recorder = PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let state = AppState::with_kernel_resolver_secrets(None, None, Arc::new(FailingBackend), false);
    metrics::with_local_recorder(&recorder, || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let r = state.resolve_credentials(&OrgId("acme".to_string())).await;
            assert!(
                r.is_err(),
                "后端真故障须 fail-closed 返 Err，绝不静默回落共享 key"
            );
        });
    });
    let out = handle.render();
    assert!(
        out.contains("fflocore_credential_backend_failures_total"),
        "后端故障须记 backend_failures counter: {out}"
    );
    assert!(
        !out.contains("fflocore_credential_fallback_total"),
        "后端故障**不得**记为 fallback（那是合法无凭证的语义）: {out}"
    );
}

/// BYOK 强制（`FFLOCORE_BYOK_ENFORCE`）：org 无自有凭证 → `resolve_credentials` 返
/// `Err(CredentialError::ByokRequired)`（入口转 403），**不回落共享 key**，且记 byok_rejected counter、
/// **不**记 fallback counter（区别强制关时的回落语义）。
#[test]
fn byok_enforce_rejects_org_without_credentials() {
    use metrics_exporter_prometheus::PrometheusBuilder;
    let recorder = PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    // 强制开 + 空凭证后端：任何 org 都无自有凭证。
    let state = AppState::with_kernel_resolver_secrets(
        None,
        None,
        Arc::new(FileBackend::new(TenantCredentials::new())),
        true,
    );
    metrics::with_local_recorder(&recorder, || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let r = state.resolve_credentials(&OrgId("acme".to_string())).await;
            assert!(
                matches!(r, Err(CredentialError::ByokRequired)),
                "BYOK 强制下无自有凭证须返 ByokRequired（403），绝不回落共享 key"
            );
        });
    });
    let out = handle.render();
    assert!(
        out.contains("fflocore_credential_byok_rejected_total"),
        "BYOK 拒绝须记 byok_rejected counter: {out}"
    );
    assert!(
        !out.contains("fflocore_credential_fallback_total"),
        "BYOK 拒绝**不得**记为 fallback（那是强制关时的回落语义）: {out}"
    );
}

/// BYOK 强制开但 org **有**自有凭证 → 正常注入该 org slot（强制只拦"无凭证"，不误伤有凭证租户）。
#[tokio::test]
async fn byok_enforce_passes_org_with_own_credentials() {
    use fflocore_config::SecretValue;
    let mut creds = TenantCredentials::new();
    creds.insert(
        OrgId("acme".to_string()),
        "acme_slot",
        SecretValue::new("sk-acme"),
    );
    let state =
        AppState::with_kernel_resolver_secrets(None, None, Arc::new(FileBackend::new(creds)), true);
    let acme = state
        .resolve_credentials(&OrgId("acme".to_string()))
        .await
        .expect("有自有凭证的 org 在强制模式下仍应成功");
    assert_eq!(
        acme.keys().cloned().collect::<Vec<_>>(),
        vec!["acme_slot".to_string()],
        "强制模式不改有凭证租户的注入语义"
    );
}

/// BYOK 强制回归（codex P1）：配了 `[__global__]` 全局共享层、但 org **无自备** slot →
/// 仍须 403 拒绝。`resolve_all`（effective=全局⊕自有）会因全局层返非空、误判"有凭证"绕过强制；
/// 必须走 `resolve_own`（排除全局层）才正确。本测钉死该行为，防回归。
#[test]
fn byok_enforce_rejects_when_only_global_shared_credential() {
    use fflocore_config::SecretValue;
    use metrics_exporter_prometheus::PrometheusBuilder;
    let recorder = PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    // 只有全局共享层，无任何 org 自有 slot。
    let mut creds = TenantCredentials::new();
    creds.set_global("shared_slot", SecretValue::new("sk-shared"));
    let state =
        AppState::with_kernel_resolver_secrets(None, None, Arc::new(FileBackend::new(creds)), true);
    metrics::with_local_recorder(&recorder, || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let r = state.resolve_credentials(&OrgId("acme".to_string())).await;
            assert!(
                matches!(r, Err(CredentialError::ByokRequired)),
                "全局共享层不算自备凭证，BYOK 强制下无自有 slot 的 org 仍须 403"
            );
        });
    });
    let out = handle.render();
    assert!(
        out.contains("fflocore_credential_byok_rejected_total"),
        "全局层绕过被堵后仍须记 byok_rejected counter: {out}"
    );
}

/// BYOK v2 per-org **enforce** 覆盖：fleet 默认**关**时，被标 enforce 的 org 无自有凭证 → 仍 403
/// （即便有全局共享可回落）；同栈下**未覆盖**的 org 继承 fleet 关、正常回落（不 403）。
/// 证 per-org 覆盖能在 fleet 关时单独对付费 org 开强制（商业化数据驻留主场景）。
#[test]
fn byok_per_org_enforce_overrides_fleet_off() {
    use fflocore_config::{ByokMode, ByokOverridePolicy, ByokOverrideSeed, SecretValue};
    use metrics_exporter_prometheus::PrometheusBuilder;
    let recorder = PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let mut creds = TenantCredentials::new();
    creds.set_global("shared_slot", SecretValue::new("sk-shared"));
    let state = AppState::with_kernel_resolver_secrets(
        None,
        None,
        Arc::new(FileBackend::new(creds)),
        false, // fleet OFF
    );
    state.swap_byok_overrides(ByokOverridePolicy::new([ByokOverrideSeed {
        org_id: "paying-corp".to_string(),
        mode: ByokMode::Enforce,
    }]));
    metrics::with_local_recorder(&recorder, || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let r = state
                .resolve_credentials(&OrgId("paying-corp".to_string()))
                .await;
            assert!(
                matches!(r, Err(CredentialError::ByokRequired)),
                "per-org enforce 须在 fleet 关时也对无自有凭证 org 403（不回落全局共享）"
            );
            let r2 = state
                .resolve_credentials(&OrgId("other-org".to_string()))
                .await;
            assert!(
                r2.is_ok(),
                "未覆盖 org 继承 fleet 关 → 回落共享 key（不 403）"
            );
        });
    });
    let out = handle.render();
    assert!(
        out.contains("fflocore_credential_byok_rejected_total"),
        "per-org enforce 拒绝须记 byok_rejected counter: {out}"
    );
}

/// genmedia per-org BYOK 凭证解析（ADR 0017 D5）三态：① org 自备该 slot → Ok(Some)；
/// ② 非强制 + 无该 slot → Ok(None)（调用方回落平台 env key）；③ 完全无自备的 org（非强制）→ Ok(None)。
#[tokio::test]
async fn resolve_genmedia_credential_tristate() {
    use fflocore_config::SecretValue;
    let mut creds = TenantCredentials::new();
    creds.insert(
        OrgId("acme".to_string()),
        "genmedia_gemini_api_key",
        SecretValue::new("acme-gemini-key"),
    );
    let state = AppState::with_kernel_resolver_secrets(
        None,
        None,
        Arc::new(FileBackend::new(creds)),
        false, // fleet OFF
    );
    // ① org 自备该 slot → Some(key)（per-call 覆盖平台 key）。
    let r = state
        .resolve_genmedia_credential(&OrgId("acme".to_string()), "genmedia_gemini_api_key")
        .await
        .expect("自备 slot 应 Ok");
    assert_eq!(
        r.as_ref().map(|s| s.expose()),
        Some("acme-gemini-key"),
        "org 自备 genmedia key 应原样返回"
    );
    // ② 非强制 + 该 org 无该家（veo）slot → None（回落平台 key）。
    let r2 = state
        .resolve_genmedia_credential(&OrgId("acme".to_string()), "genmedia_veo_api_key")
        .await
        .expect("非强制无该 slot 应 Ok(None)");
    assert!(r2.is_none(), "非强制 + 无该家 key → None（回落平台 key）");
    // ③ 非强制 + 完全无自备凭证的 org → None。
    let r3 = state
        .resolve_genmedia_credential(&OrgId("other".to_string()), "genmedia_gemini_api_key")
        .await
        .expect("非强制无凭证 org 应 Ok(None)");
    assert!(r3.is_none());
}

/// genmedia BYOK **强制**：org 无该 slot → 403（不回落平台/全局共享 key，数据驻留口径，同 chat 强制分支）。
/// 钉死「全局共享层不算自备」——`resolve_own` 排除全局层，故配了全局 `genmedia_*` 仍对强制 org 403。
#[tokio::test]
async fn resolve_genmedia_credential_enforce_rejects_without_own_key() {
    use fflocore_config::{ByokMode, ByokOverridePolicy, ByokOverrideSeed, SecretValue};
    let mut creds = TenantCredentials::new();
    creds.set_global(
        "genmedia_gemini_api_key",
        SecretValue::new("shared-platform"),
    );
    let state = AppState::with_kernel_resolver_secrets(
        None,
        None,
        Arc::new(FileBackend::new(creds)),
        false, // fleet OFF
    );
    state.swap_byok_overrides(ByokOverridePolicy::new([ByokOverrideSeed {
        org_id: "paying-corp".to_string(),
        mode: ByokMode::Enforce,
    }]));
    let r = state
        .resolve_genmedia_credential(&OrgId("paying-corp".to_string()), "genmedia_gemini_api_key")
        .await;
    assert!(
        matches!(r, Err(CredentialError::ByokRequired)),
        "强制 org 无自备 genmedia key → 403（全局共享层不算自备，不回落）"
    );
}

/// BYOK v2 per-org **exempt** 覆盖：fleet 默认**开**时，被标 exempt 的 org 即便无自有凭证仍回落
/// 全局共享 key（不 403）；同栈下**未覆盖**的 org 继承 fleet 开、无凭证仍 403。
/// 证 per-org 覆盖能在 fleet 开时对内部/测试 org 单独豁免。
#[tokio::test]
async fn byok_per_org_exempt_overrides_fleet_on() {
    use fflocore_config::{ByokMode, ByokOverridePolicy, ByokOverrideSeed, SecretValue};
    let mut creds = TenantCredentials::new();
    creds.set_global("shared_slot", SecretValue::new("sk-shared"));
    let state = AppState::with_kernel_resolver_secrets(
        None,
        None,
        Arc::new(FileBackend::new(creds)),
        true, // fleet ON
    );
    state.swap_byok_overrides(ByokOverridePolicy::new([ByokOverrideSeed {
        org_id: "internal-test".to_string(),
        mode: ByokMode::Exempt,
    }]));
    let map = state
        .resolve_credentials(&OrgId("internal-test".to_string()))
        .await
        .expect("per-org exempt 须在 fleet 开时仍回落共享 key，不 403");
    assert!(
        map.contains_key("shared_slot"),
        "exempt org 应注入全局共享 slot（回落语义）"
    );
    let r2 = state.resolve_credentials(&OrgId("acme".to_string())).await;
    assert!(
        matches!(r2, Err(CredentialError::ByokRequired)),
        "未覆盖 org 继承 fleet 开 → 无自有凭证仍 403"
    );
}

/// P3④：build_guardrail_policy 对非法 pii_mode 串 fail-fast（拒绝静默无闸放行）。
#[test]
#[should_panic(expected = "非法 pii_mode")]
fn build_guardrail_policy_fail_fast_on_bad_mode() {
    let seeds = vec![fflocore_config::GuardrailPolicySeed {
        org_id: None,
        pii_mode: "bogus".into(),
        pii_categories: Vec::new(),
        jailbreak: false,
        output_moderation: false,
        on_failure: "redact_or_block".into(),
    }];
    let _ = build_guardrail_policy(&seeds);
}

/// P3④：默认行 + per-org 覆盖正确解析（覆盖优先、缺则默认）。
#[test]
fn build_guardrail_policy_default_and_override() {
    let seeds = vec![
        fflocore_config::GuardrailPolicySeed {
            org_id: None,
            pii_mode: "off".into(),
            pii_categories: Vec::new(),
            jailbreak: false,
            output_moderation: false,
            on_failure: "redact_or_block".into(),
        },
        fflocore_config::GuardrailPolicySeed {
            org_id: Some("acme".into()),
            pii_mode: "redact".into(),
            pii_categories: Vec::new(),
            jailbreak: false,
            output_moderation: false,
            on_failure: "block".into(),
        },
    ];
    let p = build_guardrail_policy(&seeds);
    assert_eq!(
        p.resolve("acme").pii_mode,
        fflocore_guardrail::PiiMode::Redact
    );
    assert_eq!(
        p.resolve("acme").on_failure,
        fflocore_guardrail::FailureMode::Block
    );
    assert_eq!(
        p.resolve("ghost").pii_mode,
        fflocore_guardrail::PiiMode::Off
    );
}

/// P3④.1：mask/hash/reversible 全部实装，解析为对应 PiiMode（不再 fail-fast）。
#[test]
fn build_guardrail_policy_accepts_all_modes() {
    for (s, expect) in [
        ("mask", fflocore_guardrail::PiiMode::Mask),
        ("hash", fflocore_guardrail::PiiMode::Hash),
        ("reversible", fflocore_guardrail::PiiMode::Reversible),
    ] {
        let seeds = vec![fflocore_config::GuardrailPolicySeed {
            org_id: None,
            pii_mode: s.into(),
            pii_categories: Vec::new(),
            jailbreak: false,
            output_moderation: false,
            on_failure: "redact_or_block".into(),
        }];
        assert_eq!(
            build_guardrail_policy(&seeds).resolve("any").pii_mode,
            expect
        );
    }
}

/// P3④.1：pii_categories 子集正确解析；缺省 = 全集。
#[test]
fn build_guardrail_policy_category_subset() {
    let seeds = vec![fflocore_config::GuardrailPolicySeed {
        org_id: None,
        pii_mode: "redact".into(),
        pii_categories: vec!["email".into(), "ip".into()],
        jailbreak: false,
        output_moderation: false,
        on_failure: "redact_or_block".into(),
    }];
    let p = build_guardrail_policy(&seeds);
    assert_eq!(
        p.resolve("any").pii_categories,
        fflocore_guardrail::PiiCategories::Only(vec![
            fflocore_guardrail::PiiCategory::Email,
            fflocore_guardrail::PiiCategory::Ip,
        ])
    );
}

/// P3④.1：非法 pii_category 串 fail-fast（拒绝静默放过该类别 PII）。
#[test]
#[should_panic(expected = "非法 pii_category")]
fn build_guardrail_policy_fail_fast_on_bad_category() {
    let seeds = vec![fflocore_config::GuardrailPolicySeed {
        org_id: None,
        pii_mode: "redact".into(),
        pii_categories: vec!["ssn".into()],
        jailbreak: false,
        output_moderation: false,
        on_failure: "redact_or_block".into(),
    }];
    let _ = build_guardrail_policy(&seeds);
}

/// P3④.2：越狱/输出审核单元已实装——jailbreak/output_moderation=true 不再 fail-fast，解析为开关。
#[test]
fn build_guardrail_policy_accepts_jailbreak_and_moderation() {
    let seeds = vec![fflocore_config::GuardrailPolicySeed {
        org_id: None,
        pii_mode: "off".into(),
        pii_categories: Vec::new(),
        jailbreak: true,
        output_moderation: true,
        on_failure: "redact_or_block".into(),
    }];
    let p = build_guardrail_policy(&seeds);
    assert!(p.resolve("any").jailbreak, "jailbreak 开关须解析为 true");
    assert!(
        p.resolve("any").output_moderation,
        "output_moderation 开关须解析为 true"
    );
    // 纯越狱/审核（PII off）也须被视作活跃链（短路修正）。
    assert!(p.resolve("any").is_active());
}

// ---- 审计 F11：full 档 × PII guardrail boot 交叉校验 ----

/// 构造 OrgGuardrailPolicy 速记（仅 pii_mode 维度，其余默认）。
fn pii_policy(mode: fflocore_guardrail::PiiMode) -> fflocore_guardrail::OrgGuardrailPolicy {
    fflocore_guardrail::OrgGuardrailPolicy {
        pii_mode: mode,
        ..Default::default()
    }
}

#[test]
fn f11_default_full_without_guardrail_rejected() {
    let tiers = RetentionTierPolicy::uniform(RetentionTier::Full);
    let err = validate_full_tier_pii_guardrail(&tiers, None)
        .expect_err("默认档 full 而未配 guardrail 必须拒启");
    assert!(err.contains("F11"), "错误信息应引审计 F11: {err}");
}

#[test]
fn f11_default_full_with_default_pii_on_passes() {
    let tiers = RetentionTierPolicy::uniform(RetentionTier::Full);
    let g = fflocore_guardrail::GuardrailPolicy::new(
        pii_policy(fflocore_guardrail::PiiMode::Redact),
        HashMap::new(),
    );
    assert!(validate_full_tier_pii_guardrail(&tiers, Some(&g)).is_ok());
}

#[test]
fn f11_org_override_full_without_guardrail_rejected() {
    let mut by_org = HashMap::new();
    by_org.insert("acme".to_string(), RetentionTier::Full);
    let tiers = RetentionTierPolicy::new(RetentionTier::Metadata, by_org);
    let err = validate_full_tier_pii_guardrail(&tiers, None)
        .expect_err("org 覆盖 full 而未配 guardrail 必须拒启");
    assert!(err.contains("acme"), "错误信息应点名违规 org: {err}");
}

#[test]
fn f11_org_override_full_with_org_pii_off_rejected() {
    // guardrail 默认 PII 开，但 acme 被 per-org 覆盖关掉——而 acme 档位是 full。
    let mut tiers_by_org = HashMap::new();
    tiers_by_org.insert("acme".to_string(), RetentionTier::Full);
    let tiers = RetentionTierPolicy::new(RetentionTier::Metadata, tiers_by_org);
    let mut g_overrides = HashMap::new();
    g_overrides.insert(
        "acme".to_string(),
        pii_policy(fflocore_guardrail::PiiMode::Off),
    );
    let g = fflocore_guardrail::GuardrailPolicy::new(
        pii_policy(fflocore_guardrail::PiiMode::Redact),
        g_overrides,
    );
    assert!(
        validate_full_tier_pii_guardrail(&tiers, Some(&g)).is_err(),
        "acme full 档 + guardrail 覆盖 pii=off → 拒启"
    );
}

#[test]
fn f11_org_override_full_inherits_default_pii_passes() {
    let mut by_org = HashMap::new();
    by_org.insert("acme".to_string(), RetentionTier::Full);
    let tiers = RetentionTierPolicy::new(RetentionTier::Off, by_org);
    let g = fflocore_guardrail::GuardrailPolicy::new(
        pii_policy(fflocore_guardrail::PiiMode::Mask),
        HashMap::new(),
    );
    assert!(validate_full_tier_pii_guardrail(&tiers, Some(&g)).is_ok());
}

#[test]
fn f11_default_full_guardrail_org_pii_off_rejected() {
    // 交叉位：档位默认 full（acme 无档位覆盖）× guardrail 把 acme PII 关掉 → acme 仍 full 且未脱敏。
    let tiers = RetentionTierPolicy::uniform(RetentionTier::Full);
    let mut g_overrides = HashMap::new();
    g_overrides.insert(
        "acme".to_string(),
        pii_policy(fflocore_guardrail::PiiMode::Off),
    );
    let g = fflocore_guardrail::GuardrailPolicy::new(
        pii_policy(fflocore_guardrail::PiiMode::Redact),
        g_overrides,
    );
    let err = validate_full_tier_pii_guardrail(&tiers, Some(&g))
        .expect_err("默认 full × guardrail org 覆盖 pii=off → 拒启");
    assert!(err.contains("acme"), "应点名 acme: {err}");
}

#[test]
fn f11_jailbreak_only_is_not_pii_cover() {
    // 越狱/输出审核不改写内容——不算 PII 兜底（is_active 不等于会脱敏）。
    let tiers = RetentionTierPolicy::uniform(RetentionTier::Full);
    let g = fflocore_guardrail::GuardrailPolicy::new(
        fflocore_guardrail::OrgGuardrailPolicy {
            pii_mode: fflocore_guardrail::PiiMode::Off,
            jailbreak: true,
            output_moderation: true,
            ..Default::default()
        },
        HashMap::new(),
    );
    assert!(
        validate_full_tier_pii_guardrail(&tiers, Some(&g)).is_err(),
        "纯越狱/审核链不脱敏，full 档仍须拒启"
    );
}

#[test]
fn f11_metadata_and_off_tiers_need_no_guardrail() {
    // 非 full 档不存内容大对象，无 F11 面——metadata/off 任意组合不该拦。
    let mut by_org = HashMap::new();
    by_org.insert("acme".to_string(), RetentionTier::Off);
    let tiers = RetentionTierPolicy::new(RetentionTier::Metadata, by_org);
    assert!(validate_full_tier_pii_guardrail(&tiers, None).is_ok());
}

// ---- P3③ L3.1 build_router ----

use fflocore_config::{ConditionSeed, ConditionalRuleSeed, RoutingPolicySeed};
use fflocore_routing::Router as _; // decide() 是 trait 方法，须引入作用域

fn routing_seed(
    org: Option<&str>,
    mode: &str,
    rules: Vec<ConditionalRuleSeed>,
) -> RoutingPolicySeed {
    RoutingPolicySeed {
        org_id: org.map(|s| s.to_string()),
        mode: mode.to_string(),
        conditional: rules,
        semantic: None,
    }
}

fn tag_rule(target: &str, key: &str, op: &str, value: &str) -> ConditionalRuleSeed {
    ConditionalRuleSeed {
        name: None,
        target_model: target.to_string(),
        when: ConditionSeed::Tag {
            key: key.into(),
            op: op.into(),
            value: value.into(),
        },
    }
}

#[tokio::test]
async fn build_router_happy_live_rewrites() {
    // 合法 seed → 装配不 panic；live 命中改写 effective。
    let seeds = vec![routing_seed(
        None,
        "live",
        vec![tag_rule("gpt-4o-mini", "task", "eq", "summarize")],
    )];
    let router = build_router(&seeds);
    let tags: std::collections::HashMap<String, String> =
        [("task".to_string(), "summarize".to_string())]
            .into_iter()
            .collect();
    let d = router
        .decide(&fflocore_routing::RouteRequest {
            requested_model: "gpt-4",
            org_id: None,
            team_id: None,
            project_id: None,
            virtual_key_id: None,
            tags: &tags,
            query: None,
        })
        .await;
    assert_eq!(d.effective_model, "gpt-4o-mini");
    assert_eq!(d.kind, fflocore_routing::DecisionKind::Conditional);
}

#[test]
#[should_panic(expected = "非法 routing mode")]
fn build_router_rejects_bad_mode() {
    let _ = build_router(&[routing_seed(None, "bogus", vec![])]);
}

#[test]
#[should_panic(expected = "非法路由条件 op")]
fn build_router_rejects_bad_op() {
    let _ = build_router(&[routing_seed(
        None,
        "live",
        vec![tag_rule("x", "role", "regex", "legal")],
    )]);
}

#[test]
#[should_panic(expected = "非法 Tenant field")]
fn build_router_rejects_bad_tenant_field() {
    let rule = ConditionalRuleSeed {
        name: None,
        target_model: "x".into(),
        when: ConditionSeed::Tenant {
            field: "department".into(),
            value: "legal".into(),
        },
    };
    let _ = build_router(&[routing_seed(None, "live", vec![rule])]);
}

#[test]
#[should_panic(expected = "target_model 不得为空")]
fn build_router_rejects_empty_target() {
    let _ = build_router(&[routing_seed(
        None,
        "live",
        vec![tag_rule("  ", "role", "eq", "legal")],
    )]);
}

#[test]
#[should_panic(expected = "匹配值不得为空")]
fn build_router_rejects_empty_tag_value() {
    // F-32a：空 Tag value（含纯空白，trim 后空）→ prefix/contains 恒真 match-all，fail-fast。
    let _ = build_router(&[routing_seed(
        None,
        "live",
        vec![tag_rule("gpt-4o", "role", "prefix", "  ")],
    )]);
}

#[test]
#[should_panic(expected = "匹配值不得为空")]
fn build_router_rejects_empty_model_value() {
    // F-32a：空 Model value → contains("") 恒真 match-all，fail-fast。
    let rule = ConditionalRuleSeed {
        name: None,
        target_model: "gpt-4o".into(),
        when: ConditionSeed::Model {
            op: "contains".into(),
            value: String::new(),
        },
    };
    let _ = build_router(&[routing_seed(None, "live", vec![rule])]);
}

#[test]
#[should_panic(expected = "匹配值不得为空")]
fn build_router_rejects_empty_tenant_value() {
    // F-32a：空 Tenant value → 死规则（鉴权后 org/team id 非空恒不命中），fail-fast。
    let rule = ConditionalRuleSeed {
        name: None,
        target_model: "gpt-4o".into(),
        when: ConditionSeed::Tenant {
            field: "org".into(),
            value: String::new(),
        },
    };
    let _ = build_router(&[routing_seed(None, "live", vec![rule])]);
}

#[test]
#[should_panic(expected = "All 子条件列表不得为空")]
fn build_router_rejects_empty_all_conditions() {
    // F-32a 缺口：空 All → vacuous truth 恒真（注释承认），静默 match-all，fail-fast。
    let rule = ConditionalRuleSeed {
        name: None,
        target_model: "gpt-4o".into(),
        when: ConditionSeed::All { conditions: vec![] },
    };
    let _ = build_router(&[routing_seed(None, "live", vec![rule])]);
}

#[test]
#[should_panic(expected = "Any 子条件列表不得为空")]
fn build_router_rejects_empty_any_conditions() {
    // F-32a 缺口：空 Any → vacuous falsity 恒假，永不命中 = 死规则，fail-fast。
    let rule = ConditionalRuleSeed {
        name: None,
        target_model: "gpt-4o".into(),
        when: ConditionSeed::Any { conditions: vec![] },
    };
    let _ = build_router(&[routing_seed(None, "live", vec![rule])]);
}

// ---- P3③ L3.2 build_embedder + build_composite_router ----

use fflocore_config::{SemanticCategorySeed, SemanticPolicySeed};

/// 返固定向量的 mock embedder（避免触网）。
struct StubEmbedder(Vec<f32>);
#[async_trait::async_trait]
impl fflocore_routing::Embedder for StubEmbedder {
    async fn embed(&self, _t: &str) -> Result<Vec<f32>, fflocore_routing::EmbedError> {
        Ok(self.0.clone())
    }
}

/// 永远失败的 embedder（boot fail-fast 路径）。
struct DeadEmbedder;
#[async_trait::async_trait]
impl fflocore_routing::Embedder for DeadEmbedder {
    async fn embed(&self, _t: &str) -> Result<Vec<f32>, fflocore_routing::EmbedError> {
        Err(fflocore_routing::EmbedError::Transport("down".into()))
    }
}

fn semantic_seed(
    org: Option<&str>,
    mode: &str,
    cats: Vec<SemanticCategorySeed>,
    threshold: f32,
) -> RoutingPolicySeed {
    RoutingPolicySeed {
        org_id: org.map(|s| s.to_string()),
        mode: mode.to_string(),
        conditional: Vec::new(),
        semantic: Some(SemanticPolicySeed {
            categories: cats,
            score_threshold: threshold,
        }),
    }
}

fn cat_seed(name: &str, target: &str, tier: &str, utterances: &[&str]) -> SemanticCategorySeed {
    SemanticCategorySeed {
        name: name.into(),
        utterances: utterances.iter().map(|s| s.to_string()).collect(),
        target_model: target.into(),
        tier: tier.into(),
    }
}

#[tokio::test]
async fn build_composite_router_happy_semantic_routes() {
    // 合法语义档 + stub embedder → live 命中改写。
    let embedder: Arc<dyn fflocore_routing::Embedder> = Arc::new(StubEmbedder(vec![1.0, 0.0]));
    let seeds = vec![semantic_seed(
        None,
        "live",
        vec![cat_seed("cheap", "mini", "cheap", &["hello", "hi there"])],
        0.8,
    )];
    let router = build_composite_router(&seeds, &embedder)
        .await
        .expect("合法语义档应装配成功");
    let tags = std::collections::HashMap::new();
    let d = router
        .decide(&fflocore_routing::RouteRequest {
            requested_model: "gpt-4",
            org_id: None,
            team_id: None,
            project_id: None,
            virtual_key_id: None,
            tags: &tags,
            query: Some("anything"),
        })
        .await;
    assert_eq!(d.effective_model, "mini");
    assert_eq!(d.kind, fflocore_routing::DecisionKind::Semantic);
}

#[tokio::test]
async fn build_composite_router_embed_failure_is_err() {
    // embedder 不可达 → Err（bootstrap 据此 fail-fast，不静默装坏路由器）。
    let embedder: Arc<dyn fflocore_routing::Embedder> = Arc::new(DeadEmbedder);
    let seeds = vec![semantic_seed(
        None,
        "live",
        vec![cat_seed("c", "m", "cheap", &["x"])],
        0.5,
    )];
    let r = build_composite_router(&seeds, &embedder).await;
    assert!(r.is_err(), "embed 失败须返 Err（boot fail-fast）");
}

#[tokio::test]
async fn build_composite_router_off_semantic_does_not_embed() {
    // codex P2：off-mode 语义档为暂存死配 → 不 embed（即便 embedder 不可达也装配成功）。
    let embedder: Arc<dyn fflocore_routing::Embedder> = Arc::new(DeadEmbedder);
    let seeds = vec![semantic_seed(
        None,
        "off",
        vec![cat_seed("c", "m", "cheap", &["x"])],
        0.5,
    )];
    let r = build_composite_router(&seeds, &embedder).await;
    assert!(
        r.is_ok(),
        "off-mode 语义档不应 embed（不依赖可用 embedder）"
    );
}

fn sem_seed(cats: Vec<SemanticCategorySeed>, threshold: f32) -> SemanticPolicySeed {
    SemanticPolicySeed {
        categories: cats,
        score_threshold: threshold,
    }
}

// validate_semantic_seed：纯配置校验（无网络），对**所有** mode（含 off 暂存档）无条件调用 → 坏配置即暴露
// （codex P2 轮2）。**现返 Result**（非 panic）：boot 期 rebuild_router `.expect` 落 fail-fast、reload 期
// 据 Err 保留旧 router（fail-safe）。各测试钉死非法面 = Err（含对应文案）、合法面 = Ok。
#[test]
fn validate_semantic_rejects_empty_utterances() {
    let err =
        validate_semantic_seed(&sem_seed(vec![cat_seed("c", "m", "cheap", &[])], 0.5)).unwrap_err();
    assert!(err.contains("utterances 不得为空"), "{err}");
}

#[test]
fn validate_semantic_rejects_bad_threshold() {
    let err = validate_semantic_seed(&sem_seed(vec![cat_seed("c", "m", "cheap", &["x"])], 1.5))
        .unwrap_err();
    assert!(err.contains("非法 score_threshold"), "{err}");
}

#[test]
fn validate_semantic_rejects_bad_tier() {
    let err = validate_semantic_seed(&sem_seed(vec![cat_seed("c", "m", "premium", &["x"])], 0.5))
        .unwrap_err();
    assert!(err.contains("非法 cost tier"), "{err}");
}

#[test]
fn validate_semantic_rejects_empty_categories() {
    // 空类别集 → 永不命中的 no-op 坏配置（codex P2）。
    let err = validate_semantic_seed(&sem_seed(Vec::new(), 0.5)).unwrap_err();
    assert!(err.contains("categories 不得为空"), "{err}");
}

#[test]
fn validate_semantic_rejects_empty_target_model() {
    // 空 target → live 命中改写成 ""（codex P1）。
    let err = validate_semantic_seed(&sem_seed(vec![cat_seed("c", "  ", "cheap", &["x"])], 0.5))
        .unwrap_err();
    assert!(err.contains("target_model 不得为空"), "{err}");
}

#[test]
fn validate_semantic_accepts_valid() {
    // 合法档（含 tier 缺省 unknown 等价显式 unknown）→ Ok。
    validate_semantic_seed(&sem_seed(
        vec![cat_seed("c", "m", "unknown", &["a", "b"])],
        1.0,
    ))
    .expect("合法语义档应通过校验");
}

#[test]
#[should_panic(expected = "FFLOCORE_ROUTING_EMBEDDER_ENDPOINT 必填")]
fn build_embedder_fail_fast_when_env_missing() {
    // 语义档需要 embedder，但 endpoint/model/key 未配 → fail-fast（拒绝静默无 embedder 启动）。
    let _ = build_embedder(&GatewayConfig::default());
}

/// P3 PR-3：协议感知改写——活配置有 `base#token` 变体才返回它（→ 原生），否则 None（→ 翻译）。
#[test]
fn protocol_variant_resolves_only_existing_variant() {
    let aliases = HashSet::from([
        "mimo-v2.5".to_string(),
        "mimo-v2.5#anthropic".to_string(),
        "deepseek-v4-flash".to_string(), // 只有 chat 基名、无变体
    ]);
    let state = AppState::with_kernel_aliases(None, aliases);
    // 有原生变体 → 改写到变体（直打原生端点）。
    assert_eq!(
        state.protocol_variant("mimo-v2.5", "anthropic").as_deref(),
        Some("mimo-v2.5#anthropic")
    );
    // 只有 chat 基名、无变体 → None（回落翻译）。
    assert_eq!(
        state.protocol_variant("deepseek-v4-flash", "anthropic"),
        None
    );
    // 未知模型 → None。
    assert_eq!(state.protocol_variant("ghost", "anthropic"), None);
    // 前缀邻居不误命中（mimo-v2.5-turbo#anthropic 不在集 → None）。
    assert_eq!(state.protocol_variant("mimo-v2.5-turbo", "anthropic"), None);
}

/// 空 alias 集（无活配置 / 降级槽位）→ 协议改写恒回落基名（None）。
#[test]
fn protocol_variant_empty_aliases_never_routes_native() {
    let state = AppState::with_kernel_aliases(None, HashSet::new());
    assert_eq!(state.protocol_variant("mimo-v2.5", "anthropic"), None);
}

/// B4a：留存配置快照如实捕获档位（默认 + per-org 已按 org_id 排序）+ guardrail PII 状态 + 挖掘 opt-in。
#[test]
fn retention_config_snapshot_captures_tiers_guardrail_and_mining() {
    let mut by_org = HashMap::new();
    by_org.insert("acme".to_string(), RetentionTier::Full);
    by_org.insert("beta".to_string(), RetentionTier::Off);
    let tiers = RetentionTierPolicy::new(RetentionTier::Metadata, by_org);

    let gr_default = fflocore_guardrail::OrgGuardrailPolicy {
        pii_mode: fflocore_guardrail::PiiMode::Redact,
        ..Default::default()
    };
    let mut gr_overrides = HashMap::new();
    gr_overrides.insert(
        "gamma".to_string(),
        fflocore_guardrail::OrgGuardrailPolicy {
            pii_mode: fflocore_guardrail::PiiMode::Off,
            ..Default::default()
        },
    );
    let guardrail = fflocore_guardrail::GuardrailPolicy::new(gr_default, gr_overrides);

    let mut snap = RetentionConfigSnapshot::capture_policies(&tiers, Some(&guardrail));
    snap.set_mining(&MiningOptInPolicy::new(["acme".to_string()]));

    assert_eq!(snap.default_tier, "metadata");
    assert_eq!(
        snap.tier_overrides,
        vec![
            ("acme".to_string(), "full".to_string()),
            ("beta".to_string(), "off".to_string()),
        ],
        "per-org 档位覆盖须按 org_id 排序"
    );
    assert!(
        snap.guardrail_default_pii_active,
        "默认 redact → PII 视为开"
    );
    assert_eq!(snap.guardrail_overrides, vec![("gamma".to_string(), false)]);
    assert_eq!(snap.mining_optin, vec!["acme".to_string()]);
}

/// B4a：无 guardrail（未配 FFLOCORE_GUARDRAIL_POLICIES）→ 默认 PII 视为关、无覆盖；off 档如实回显。
#[test]
fn retention_config_snapshot_no_guardrail_defaults_pii_off() {
    let tiers = RetentionTierPolicy::new(RetentionTier::Off, HashMap::new());
    let snap = RetentionConfigSnapshot::capture_policies(&tiers, None);
    assert_eq!(snap.default_tier, "off");
    assert!(snap.tier_overrides.is_empty());
    assert!(!snap.guardrail_default_pii_active);
    assert!(snap.guardrail_overrides.is_empty());
    assert!(snap.mining_optin.is_empty());
}

/// 识图守卫（正/反）：`[object_storage]` 在场判 true、缺席判 false（缺席时同时打 WARN）。
///
/// 反向那半是重点——它就是 2026-09-01 那次事故的形状：活配置被裁剪、该段被一并删掉，
/// 于是**一切带图请求**在网关内部就地失败并被兜底成 502「上游推理暂不可用」，
/// 伪装成上游故障、换模型无用（详见 `warn_if_object_storage_missing` 的文档注释）。
#[test]
fn object_storage_guard_detects_missing_section() {
    let with: toml::Value = toml::from_str(
        r#"
[models.m]
routing = ["p"]
[object_storage]
type = "disabled"
"#,
    )
    .expect("fixture 应可解析");
    let without: toml::Value = toml::from_str(
        r#"
[models.m]
routing = ["p"]
"#,
    )
    .expect("fixture 应可解析");

    assert!(warn_if_object_storage_missing(
        Path::new("with.toml"),
        &with
    ));
    assert!(!warn_if_object_storage_missing(
        Path::new("without.toml"),
        &without
    ));
}

/// 仓库 `config/` 下的活配置必须都声明 `[object_storage]`——评审期就拦住「把该段删掉的配置合进来」。
///
/// 运行期守卫只在启动/热重载时打一条 WARN（会被淹在日志里），这条测试是它的评审期对偶：
/// 事故当天主仓某分支的快照提交里正好缺这段，若被并进 main，坑会原样回来。
///
/// ⚠️ 读的是**工作区**的文件而非 `git show HEAD:` 的 blob：CI 上二者一致（就是评审闸），
/// 本地把 dev 配置改窄时它会先红——这正是想要的信号（那份配置一上线识图就整类挂）。
#[test]
fn repo_provider_configs_declare_object_storage() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crates/<pkg> 上两级 = 仓库根")
        .to_path_buf();
    for name in ["providers.toml", "providers.dev.toml"] {
        let p = repo.join("config").join(name);
        let raw =
            std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("读不到 {}: {e}", p.display()));
        let doc: toml::Value =
            toml::from_str(&raw).unwrap_or_else(|e| panic!("{} 不是合法 TOML: {e}", p.display()));
        assert!(
            doc.get("object_storage").is_some(),
            "{} 缺 [object_storage]：带图/带文件请求会整类 502「上游推理暂不可用」。\
             不做 TZ 侧文件留存就补 `[object_storage]` + `type = \"disabled\"`",
            p.display()
        );
    }
}
