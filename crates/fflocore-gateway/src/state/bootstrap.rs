//! `AppState` 构造装配：生产 `bootstrap()` + 测试构造器（`with_*` / `test_default_inner`）。
//! 拆自 `state.rs`（AppState 审计 P2b，拆文件不拆类型）；`use super::*` 继承父模块全部导入与类型。
use super::*;

/// Redis 命令响应超时：redis-rs `ConnectionManager` 默认 **500ms**，在本机 Docker Desktop
/// 端口转发 + EVAL 排队的高峰尖峰下实测被击穿（429 风暴时段 `error=timed out` → 限速/预算闸
/// fail-open 降级，见 2026-09-03~04 网关日志 6 条 + 轮转前 15 条同类）。统一放宽到 2s：
/// 既消除「排队尖峰 >500ms」的误判，又保留「Redis 真挂」的 fail-open 语义（2s 远小于故障时长）。
/// 连接超时保持 redis-rs 默认 1s（启动期建连，失败走各自的降级/ fail-fast 分支）。
const REDIS_RESPONSE_TIMEOUT: Duration = Duration::from_secs(2);

/// 统一构造 Redis `ConnectionManager`（带上述响应超时）。全部限流/预算/缓存闸共用，
/// 保证超时口径一致——否则各处默认 500ms 各自为政，尖峰误判不可统一观测。
async fn connect_redis(client: redis::Client) -> redis::RedisResult<redis::aio::ConnectionManager> {
    let config = redis::aio::ConnectionManagerConfig::new()
        .set_response_timeout(Some(REDIS_RESPONSE_TIMEOUT));
    redis::aio::ConnectionManager::new_with_config(client, config).await
}

impl AppState {
    /// 启动期装配：按配置尝试构建 L4 内核。
    ///
    /// 设计取舍：内核构建失败**不致命**——网关仍启动、`/healthz` 仍 200、`/readyz` 报 `degraded`，
    /// 保证 P1.0 骨架在任何环境都能起来（默认无配置即 `not_loaded`，零网络/零依赖）。
    /// 同时记录配置路径，供后续 `POST /admin/reload` 免重启热重载（D 线精化）。
    pub async fn bootstrap(config: &GatewayConfig) -> Self {
        let (kernel, status): (Option<Arc<dyn ReliabilityKernel>>, String) =
            match &config.tensorzero_config {
                Some(path) => match TensorZeroKernel::embedded(Path::new(path)).await {
                    Ok(k) => {
                        tracing::info!(config = %path, "L4 内核已嵌入 (ready)");
                        (
                            Some(Arc::new(k) as Arc<dyn ReliabilityKernel>),
                            "ready".to_string(),
                        )
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "L4 内核构建失败，降级运行 (/readyz=degraded)");
                        (None, format!("degraded: {e}"))
                    }
                },
                None => (None, "not_loaded".to_string()),
            };

        // P3 协议原生路由 PR-3：与 kernel 同源算活配置 model alias 集（含 `base#<token>` 原生变体），供协议感知
        // 改写判变体是否存在。无配置路径 → 空集（无变体、改写恒回落基名）。served_by 归因 map +
        // anthropic provider scope map（P2.3）同源同载。
        // A2：discovery 驱动 strip 决策——内置种子 + overrides.toml（编译期内嵌）boot 期加载一次。
        // fail-open：种子损坏 → None（运行期回退名字模式表），绝不拖垮启动。
        // 提前到 catalog 加载前，使 load_model_catalog 可用 resolver 算 context-1m 模型集。
        // 模型库 resolver 共享热槽：内置种子/价表/override + 可选运行期 overlay（详见 [`build_shared_model_library`]）。
        // 包 ArcSwap → 上传 overlay 可热换；计费 sink / 预算闸 / 展示三处 clone 同一句柄，一次换全见（改价免重启）。
        let capability_resolver: Option<SharedResolver> =
            build_shared_model_library().map(|r| Arc::new(ArcSwap::from_pointee(r)));
        // load_model_catalog 需 `&Resolver`：从共享热槽取当前快照 Arc，持有到 catalog 装配完成。
        let resolver_snapshot = capability_resolver.as_ref().map(|s| s.load_full());
        let catalog = match &config.tensorzero_config {
            Some(path) => {
                let catalog =
                    load_model_catalog(Path::new(path), resolver_snapshot.as_deref()).await;
                // grok PR-3 P2：日志打 alias 数量（同 reload）——空集时运维可发现协议感知静默退化。
                tracing::info!(
                    aliases = catalog.aliases.len(),
                    attributable = catalog.single_provider.len(),
                    cacheable = catalog.anthropic_providers.len(),
                    openai_cacheable = catalog.openai_providers.len(),
                    context_1m = catalog.context_1m_base_models.len(),
                    "P3 协议原生路由：活配置 model alias 集已载入"
                );
                catalog
            }
            None => ModelCatalog {
                aliases: Arc::new(HashSet::new()),
                single_provider: Arc::new(HashMap::new()),
                primary_provider: Arc::new(HashMap::new()),
                anthropic_providers: Arc::new(HashMap::new()),
                anthropic_bearer_providers: Arc::new(HashMap::new()),
                openai_providers: Arc::new(HashMap::new()),
                context_1m_base_models: Arc::new(HashSet::new()),
                anthropic_max_output: Arc::new(HashMap::new()),
                effort_levels: Arc::new(HashMap::new()),
                upstream_models: Arc::new(HashMap::new()),
                byok_chain_slots: Arc::new(HashMap::new()),
            },
        };

        // 预解析预算文件（fail-fast、零 DB）——与下方 migrate 解耦：配了 FFLOCORE_BUDGETS 即必须可解析
        // （复刻 notifier_seeds 的「配了即校验」范式，codex P2）。DB 播种留 budget_gate（migrate 之后）。
        // 须先于 migrate：否则 fail-fast 用例（fake DATABASE_URL + 坏预算文件）会先撞 migrate 连库 panic、
        // 改 panic 来源（`bootstrap_with_unloadable_budgets_fails_fast` 期望 "FFLOCORE_BUDGETS"）。
        let budget_seeds: Option<Vec<fflocore_config::BudgetSeed>> =
            config.budgets.as_deref().map(|bpath| {
                fflocore_config::load_budgets(Path::new(bpath)).expect(
                    "FFLOCORE_BUDGETS 解析失败：配了预算即必须可解析（fail-fast，拒绝无闸放行）",
                )
            });

        // 生产部署 bundle：配了 DATABASE_URL 即在启动期**幂等**应用迁移（建表），让 turnkey 栈在全新 PG
        // 即开即用——否则网关照常 boot、/healthz healthy，但首个鉴权/计量请求撞缺表（codex P1）。
        // 幂等：sqlx migrator 跟踪已应用版本 + 迁移期取 PG advisory lock（并发 boot 串行化、安全）。
        // 须先于 seed_budgets（启动期写 DB）。让 tenancy lib.rs 的「启动期幂等应用」注释成真。
        // 启动期迁移的失败语义区分（F0/P0-4）：**配置坏/schema 错保 fail-fast，依赖抖动（PG 一时不可达）
        // 降级起、不 crash-loop**。先 `ping()` 探连通性——暂态连接错（[`TenancyError::is_transient`]）→ 跳过
        // 迁移、降级启动（鉴权请求期 already fail-closed 503，PG 恢复后重启即应用迁移、自愈，对齐同文件
        // adaptive/cache 的软化语义）；PG 可达后 `migrate()` 再失败 = schema/迁移确定性错 → fail-fast；
        // ping 非暂态失败（认证错/库不存在）= 配置坏 → 亦 fail-fast。URL 形态非法早在 connect_lazy fail-fast。
        let mut db_migration_status: &'static str = "disabled";
        if let Some(url) = &config.database_url {
            let store = TenantStore::connect_lazy(url)
                .expect("DATABASE_URL 形态非法：配了租户库即必须可解析（fail-fast）");
            match store.ping().await {
                Ok(()) => {
                    store.migrate().await.expect(
                        "数据库迁移失败：PG 可达但迁移/schema 错（fail-fast，拒绝带缺表启动）",
                    );
                    db_migration_status = "applied";
                    tracing::info!("启动期数据库迁移已应用（DATABASE_URL 已配，幂等）");
                }
                Err(e) if e.is_transient() => {
                    db_migration_status = "degraded: db unreachable";
                    tracing::warn!(
                        error = %e,
                        "启动期 PG 不可达（暂态）→ 跳过迁移、降级启动（鉴权请求期 fail-closed 503；修 PG 后重启应用迁移、自愈，/readyz=degraded）"
                    );
                }
                Err(e) => panic!(
                    "启动期 PG 连接失败（非暂态：认证错/库不存在等配置问题，fail-fast）：{e}"
                ),
            }
        }

        // P2a.2：配了 DATABASE_URL 即启用租户鉴权（惰性连接池，不阻塞启动）。
        // URL 形态非法 → fail-fast（配了租户库就必须可解析，宁可不起也不静默无鉴权）；
        // 库运行期不可达 → 请求期 fail-closed 503（见 ingress::authorize），绝不放行。
        // RBAC Step 2a（ADR 0015）：同一 store（单连接池）同时装配数据面租户解析器 + 管理面租户凭证解析器。
        let (tenant_resolver, admin_cred_resolver): (TenantResolverSlot, AdminCredResolverSlot) =
            match &config.database_url {
                Some(url) => {
                    let store = TenantStore::connect_lazy(url).expect(
                    "DATABASE_URL 形态非法：配了租户库即必须可解析（fail-fast，拒绝无鉴权启动）",
                );
                    tracing::info!(
                        auth_cache_ttl_secs = config.auth_cache_ttl_secs,
                        "P2a.2 租户鉴权 + RBAC Step 2a 租户管理凭证已启用（DATABASE_URL 已配置，惰性连接池）"
                    );
                    let ttl = std::time::Duration::from_secs(config.auth_cache_ttl_secs);
                    (
                        Some(Arc::new(DbTenantResolver::with_ttl(store.clone(), ttl))
                            as Arc<dyn TenantResolver>),
                        Some(Arc::new(DbAdminCredentialResolver::with_ttl(store, ttl))
                            as Arc<dyn AdminCredentialResolver>),
                    )
                }
                None => (None, None),
            };

        // P2b.4：据 FFLOCORE_SECRETS_BACKEND 选凭证后端（默认 file，收编 P2a.3 的 TenantCredentials TOML）。
        //   - file：配了 FFLOCORE_TENANT_CREDENTIALS 即加载——文件不存在先自动初始化空文件
        //     （控制台代管存储,全新起栈缺失是常态;codex P2,PR#134），解析失败仍 fail-fast（仿 database_url）；未配=空。
        //   - vault：vault_addr/vault_token 必填，缺即 fail-fast（仿 database_url，拒绝无凭证源静默启动）。
        // 凭证轮换池的源（方案 A）：配了 `FFLOCORE_CREDENTIAL_ROTATION_FILE` → **文件是唯一真源**
        // （控制台可写、可热切），inline `FFLOCORE_CREDENTIAL_ROTATION` 被忽略并告警——两处同时生效会
        // 让「控制台删了池、重启又被 env 复活」这类幽灵行为无从排查。未配文件 → 沿用 inline env（只读）。
        // 文件缺失 → 建带注释的空模板（控制台代管存储，仿 tenant_credentials）；读/解析失败 → fail-fast
        // （静默降级成空池 = 负载均衡无声消失、全部流量压回一把 key，正是最不该静默的那类退化）。
        let credential_rotation = match &config.credential_rotation_file {
            Some(path) => {
                let p = Path::new(path);
                if !p.exists() {
                    fflocore_config::init_empty_credential_rotation(p).expect(
                        "FFLOCORE_CREDENTIAL_ROTATION_FILE 初始化失败：配了路径即必须可写（fail-fast）",
                    );
                    tracing::info!(path = %p.display(), "轮换池文件不存在，已自动创建空模板");
                }
                let pools = fflocore_config::load_credential_rotation_file(p).expect(
                    "FFLOCORE_CREDENTIAL_ROTATION_FILE 解析失败：配了池文件即必须可解析（fail-fast）",
                );
                if !config.credential_rotation.is_empty() {
                    tracing::warn!(
                        path = %p.display(),
                        "同时配了 FFLOCORE_CREDENTIAL_ROTATION（inline）与 ..._FILE，已忽略 inline：文件是唯一真源，请把 inline 从 env 删掉"
                    );
                }
                tracing::info!(path = %p.display(), pools = pools.len(), "凭证轮换池源=文件（控制台可写、可热切）");
                pools
            }
            None => config.credential_rotation.clone(),
        };
        // 外包 CachingBackend（moka TTL 30s，仿鉴权热路径）缓解 risk High「每请求查 Vault 延迟」。
        // 可写凭证句柄：仅 file 后端 + 配了文件路径时 Some（控制台可落盘全局共享 key）。
        let mut writable_secrets: Option<Arc<FileBackend>> = None;
        let base_secrets: Arc<dyn SecretBackend> = match config
            .secrets_backend
            .as_deref()
            .unwrap_or("file")
        {
            "file" => match &config.tenant_credentials {
                Some(path) => {
                    let p = Path::new(path);
                    if !p.exists() {
                        fflocore_config::init_empty_tenant_credentials(p).expect(
                            "FFLOCORE_TENANT_CREDENTIALS 空文件初始化失败：配了落盘路径即必须可写（fail-fast）",
                        );
                        tracing::info!(
                            path = %p.display(),
                            "FFLOCORE_TENANT_CREDENTIALS 文件不存在，已自动创建空凭证文件（目录 0700/文件 0600）"
                        );
                    }
                    let creds = fflocore_config::load_tenant_credentials(p).expect(
                        "FFLOCORE_TENANT_CREDENTIALS 解析失败：配了租户凭证即必须可解析（fail-fast）",
                    );
                    tracing::info!(
                        "P2b.4 凭证后端=file（收编 TenantCredentials，可落盘全局共享 key）"
                    );
                    let fb = Arc::new(FileBackend::new_persisted(creds, PathBuf::from(path)));
                    writable_secrets = Some(fb.clone());
                    fb as Arc<dyn SecretBackend>
                }
                None => {
                    tracing::warn!(
                        "P2b.4 凭证后端=file（无 FFLOCORE_TENANT_CREDENTIALS 路径，纯内存，控制台凭证写入不可落盘）；设 FFLOCORE_TENANT_CREDENTIALS=secrets/tenant-credentials.toml 启用落盘"
                    );
                    Arc::new(FileBackend::new(TenantCredentials::new()))
                }
            },
            "vault" => {
                let addr = config
                    .vault_addr
                    .clone()
                    .expect("FFLOCORE_VAULT_ADDR 必填（secrets_backend=vault，fail-fast）");
                // F1：非本机强制 https，否则 Vault token 明文上网。校验失败即 fail-fast
                //（拒绝不安全配置静默启动；错误串不含 addr，守 0 明文红线）。
                validate_vault_addr_scheme(&addr)
                    .expect("FFLOCORE_VAULT_ADDR 传输不安全（非本机必须 https，fail-fast）");
                let token = config
                    .vault_token
                    .clone()
                    .expect("FFLOCORE_VAULT_TOKEN 必填（secrets_backend=vault，fail-fast）");
                let mount = config
                    .vault_mount
                    .clone()
                    .unwrap_or_else(|| "secret".to_string());
                let prefix = config
                    .vault_prefix
                    .clone()
                    .unwrap_or_else(|| "fflocore-tenants".to_string());
                tracing::info!("P2b.4 凭证后端=vault（KV v2，{mount}/{prefix}/<org>）");
                Arc::new(VaultBackend::new(
                    Arc::new(ReqwestVaultHttp::new()),
                    addr,
                    token,
                    mount,
                    prefix,
                ))
            }
            other => panic!("未知 FFLOCORE_SECRETS_BACKEND: {other}（file|vault）"),
        };
        let caching = Arc::new(CachingBackend::new(base_secrets, Duration::from_secs(30)));
        let secrets: Arc<dyn SecretBackend> = caching.clone();
        // 同实例的缓存具体句柄：写全局 key 后据此 invalidate_all（仅 file 可写后端才有意义,但缓存恒在）。
        let secrets_cache: Option<Arc<CachingBackend>> = Some(caching);

        // P2b.1：配了 DATABASE_URL 即启用成本计量（独立惰性连接池，与鉴权同源不同实例）。
        // 价目录（discovery 内置，`from_builtin`）或连接池构建失败 → 仅 warn 停用计量，绝不拖垮启动
        // （对内最终一致：计量是旁路账本，缺它不影响推理热路径，故非致命，区别于 tenant_resolver 的 fail-fast）。
        // 计费 sink 与 A2/预算闸**共享同一** `capability_resolver` 热槽（上传 overlay 后一次热换三处全见）；
        // 不再各自 `from_builtin` 装配独立价表。模型库 resolver 未装配（内置种子损坏）→ 停用计量（推理不受影响）。
        let metering: Option<Arc<dyn MeteringSink>> = match (
            &config.database_url,
            &capability_resolver,
        ) {
            (Some(url), Some(shared)) => match TenantStore::connect_lazy(url) {
                Ok(store) => {
                    tracing::info!("P2b.1 成本计量已启用（DATABASE_URL 已配 + 价目录已加载）");
                    Some(Arc::new(fflocore_metering::DbMeteringSink::new(
                        store,
                        shared.clone(),
                    )) as Arc<dyn MeteringSink>)
                }
                Err(e) => {
                    tracing::warn!(error = %e, "metering 连接池构建失败，停用计量（推理不受影响）");
                    None
                }
            },
            _ => None,
        };

        // P2b.5：配了 DATABASE_URL 即启用 admin 审计（独立惰性连接池，与鉴权/计量同源不同实例）。
        // 连接池构建失败 → 仅 warn 停用审计（不拖垮启动）；审计是旁路账本（落库失败让被审计动作失败，
        // 但**装配**失败不致命，区别 tenant_resolver 的 fail-fast）。无 admin token 时 /admin 全拒、审计自然无触发。
        let audit: Option<Arc<dyn AuditSink>> = match &config.database_url {
            Some(url) => match TenantStore::connect_lazy(url) {
                Ok(store) => {
                    tracing::info!(
                        "P2b.5 admin 审计已启用（DATABASE_URL 已配，同步落 append-only）"
                    );
                    Some(Arc::new(DbAuditSink::new(store)) as Arc<dyn AuditSink>)
                }
                Err(e) => {
                    tracing::warn!(error = %e, "audit 连接池构建失败，停用审计（admin 动作不受影响）");
                    None
                }
            },
            None => None,
        };

        // P1 读侧基座：配了 DATABASE_URL 即启用账本读侧（admin GET /admin/{usage,logs,cost}）。
        // 独立惰性连接池（与计量/审计同源不同实例）；读侧行级隔离仍收口在 OrgScope（UsageReader 委派）。
        // 连接池构建失败 → 仅 warn 停用读侧（admin 读 409，不拖垮启动；推理热路径完全不依赖）。
        let usage: Option<Arc<dyn UsageReader>> = match &config.database_url {
            Some(url) => match TenantStore::connect_lazy(url) {
                Ok(store) => {
                    tracing::info!(
                        "P1 账本读侧已启用（DATABASE_URL 已配，GET /admin/usage|logs|cost）"
                    );
                    Some(Arc::new(DbUsageReader::new(store)) as Arc<dyn UsageReader>)
                }
                Err(e) => {
                    tracing::warn!(error = %e, "usage 读侧连接池构建失败，停用账本读（推理/admin 写不受影响）");
                    None
                }
            },
            None => None,
        };

        // P3 密钥与租户：配了 DATABASE_URL 即启用租户治理读侧（admin GET /admin/tenants/{org}）。
        // 独立惰性连接池（与鉴权/计量/审计同源不同实例）；行级隔离仍收口 OrgScope（TenantAdmin 委派）。
        let tenant_admin: Option<Arc<dyn TenantAdmin>> = match &config.database_url {
            Some(url) => match TenantStore::connect_lazy(url) {
                Ok(store) => {
                    tracing::info!(
                        "P3 租户治理读侧已启用（DATABASE_URL 已配，GET /admin/tenants/{{org}}）"
                    );
                    Some(Arc::new(DbTenantAdmin::new(store)) as Arc<dyn TenantAdmin>)
                }
                Err(e) => {
                    tracing::warn!(error = %e, "tenant_admin 连接池构建失败，停用租户读（推理/admin 写不受影响）");
                    None
                }
            },
            None => None,
        };

        // P2b.6：告警出口一旦配了 FFLOCORE_NOTIFIERS 就**无条件**先校验（坏文件 fail-fast，仿 budgets），
        // 与预算闸是否启用解耦——否则「配了 notifiers 但缺 DATABASE_URL/FFLOCORE_BUDGETS」时坏配置会
        // 静默通过启动，违背「配了即必须可解析」契约（codex 复核 P2）。
        let notifier_seeds: Option<Vec<NotifierSeed>> = config.notifiers.as_deref().map(|npath| {
            fflocore_config::load_notifiers(Path::new(npath))
                .expect("FFLOCORE_NOTIFIERS 解析失败：配了告警出口即必须可解析（fail-fast）")
        });

        // 多副本分布式预算预留（v2）：配了 FFLOCORE_REDIS_URL 即尝试建连接，传给预算闸；
        // 连接失败 warn + fallback 进程内（非 fail-fast：预留精度降级但预算闸本身仍工作）。
        // 限流闸在后续步骤另行建连（fail-fast 语义，两者语义不同，分开处理）。
        let budget_redis: Option<redis::aio::ConnectionManager> = match &config.redis_url {
            Some(url) => match redis::Client::open(url.as_str()) {
                Ok(client) => match connect_redis(client).await {
                    Ok(conn) => {
                        tracing::info!(
                            "预算分布式预留：Redis 连接已建（多副本 in-flight pending 协调）"
                        );
                        Some(conn)
                    }
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            "预算 Redis 连接失败，fallback 进程内预留（单实例语义）"
                        );
                        None
                    }
                },
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "FFLOCORE_REDIS_URL 格式非法（预算 Redis），fallback 进程内预留"
                    );
                    None
                }
            },
            None => None,
        };

        // P2b.2：配了 DATABASE_URL + FFLOCORE_BUDGETS 即启用分层预算闸。
        // **配了 FFLOCORE_BUDGETS 就是运维「开启硬预算」的信号** → 连接串/预算文件不可解析时 **fail-fast**
        // （仿 database_url/tenant_credentials），绝不静默无闸放行（codex 复核 P1：否则配置错即所有请求绕过硬限）。
        // 个别预算行播种失败（如引用未建的 org）由 `seed_budgets` 逐项 warn（数据态、非配置态）。
        let budget_gate: Option<Arc<dyn BudgetGate>> = match (&config.database_url, &budget_seeds) {
            (Some(url), Some(seeds)) => {
                let store = TenantStore::connect_lazy(url).expect(
                    "DATABASE_URL 形态非法：配了预算即必须可解析（fail-fast，拒绝无闸放行）",
                );
                // F0/P0-4：仅在 PG 启动期可达（迁移已应用）时才播种预算——否则每行写都要等满 5s 池超时才
                // warn 跳过，`rows×5s` 会把「PG 不可达降级快起」拖成慢启动、变相 crash-loop（codex 复核）。
                // 降级态跳过播种：预算闸仍照常装配（惰性 store、PG 恢复即读到），播种待重启补（同迁移语义）。
                if db_migration_status == "applied" {
                    seed_budgets(&store, seeds).await;
                } else {
                    tracing::warn!(
                        "PG 启动期不可达（degraded）→ 跳过预算播种（避免逐行 5s 池超时拖慢降级启动；预算闸仍装配、PG 恢复后重启补播种）"
                    );
                }
                // 预校验过的告警出口（配了即已 fail-fast）→ 装配；不设 → 仅 LogNotifier。
                let notifier: Arc<dyn Notifier> = match &notifier_seeds {
                    Some(nseeds) => {
                        let enabled = nseeds.iter().filter(|s| s.enabled).count();
                        tracing::info!(count = enabled, "P2b.6 告警 webhook 已启用");
                        build_notifier(nseeds, Arc::new(ReqwestPoster::new()))
                    }
                    None => Arc::new(LogNotifier),
                };
                tracing::info!(count = seeds.len(), "P2b.2 分层预算已启用（预算已播种）");
                // F10（审计 R8）：闸持**共享**价目录热槽（与 metering sink / 展示同一 `capability_resolver`
                // 句柄，判定/计价同口径，上传 overlay 后一并热换）。配了预算即「开启硬预算」信号 → 价目录未
                // 装配（内置种子损坏）也 fail-fast（缺它无法堵 NULL-cost 绕预算）。
                let resolver = capability_resolver
                    .clone()
                    .expect("价目录加载失败：配了预算即必须可计价（fail-fast，拒绝未定价绕预算）");
                // 全局 fail-closed 开关（默认 false）：D1（F25）下**仅裁定冷缓存/未知 org**——「已知有预算」的
                // org 在 PG 读失败时恒 fail-closed（不静默漏钱）、「已知无预算」的 org 恒 fail-open，均无视此开关。
                let budget_fail_closed = std::env::var("FFLOCORE_BUDGET_FAIL_CLOSED")
                    .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                    .unwrap_or(false);
                Some(Arc::new(
                    DbBudgetEnforcer::new(
                        store,
                        notifier,
                        "cny".to_string(),
                        resolver,
                        budget_redis,
                    )
                    .with_fail_closed(budget_fail_closed),
                ) as Arc<dyn BudgetGate>)
            }
            // 无预算闸：BudgetAlert 仅由预算软阈产生，故 notifier 无触发源。若仍配了告警出口，文件已
            // 校验合法，但此处显式 warn——不静默掩盖「告警配了却永不触发」的误配置（codex 复核 P2）。
            _ => {
                if notifier_seeds.is_some() {
                    tracing::warn!(
                        "已配置 FFLOCORE_NOTIFIERS 但未启用预算闸（缺 DATABASE_URL/FFLOCORE_BUDGETS）：\
                         告警出口已校验，但软阈告警无触发源、不会发出"
                    );
                }
                None
            }
        };
        // F9 余项（grok 复核 R8 P3）：配了预算闸但计量 sink 未启用（价目录/连接池构建失败）→ 账本
        // 永无新行、窗口已用恒旧值、F9 预留无落账可对——预算闸形同虚设。显式 warn 不静默掩盖。
        if budget_gate.is_some() && metering.is_none() {
            tracing::warn!(
                "已启用预算闸但计量 sink 未启用（见上方 metering 构建告警）：\
                 花费不再入账本，预算窗口已用将停止增长、硬阈不会随新流量触发"
            );
        }

        // P2b.3：配了 FFLOCORE_REDIS_URL + FFLOCORE_RATE_LIMITS 即启用限流闸。
        // fail-fast 契约（提到 match 外、无条件）：配了限流文件却缺 redis_url，或文件不可解析 → panic，
        // 绝不静默无闸放行（P2b.6 codex 第三轮教训）。
        if config.rate_limits.is_some() && config.redis_url.is_none() {
            panic!(
                "配了 FFLOCORE_RATE_LIMITS 却缺 FFLOCORE_REDIS_URL：限流无 Redis 无法生效（fail-fast）"
            );
        }
        // 限流闸经 ingress 要求 Some(tenant)，而 tenant 由 authorize 经 DATABASE_URL 的 TenantResolver 解析；
        // 缺 DATABASE_URL → authorize 恒 passthrough(tenant=None) → 限流闸永不触发 → 配了即静默失效（codex final P2）。
        if config.rate_limits.is_some() && config.database_url.is_none() {
            panic!(
                "配了 FFLOCORE_RATE_LIMITS 却缺 DATABASE_URL：限流需租户解析(VKey) 才能生效，否则静默失效（fail-fast）"
            );
        }
        // ADR 0018 Layer C'：自适应限速学习态跨副本存 Redis，缺 redis_url 无法生效 → fail-fast（同 P2b.3
        // 教训：绝不静默无闸放行）。**与 per-VKey 限流独立**：自适应是 per-model、不依赖租户解析，故不要求
        // DATABASE_URL（匿名 passthrough 部署也能保护上游账号池）。
        if config.adaptive_rate_limit && config.redis_url.is_none() {
            panic!(
                "配了 FFLOCORE_ADAPTIVE_RATE_LIMIT 却缺 FFLOCORE_REDIS_URL：自适应限速学习态需 Redis 跨副本，无法生效（fail-fast）"
            );
        }
        // ADR 0018 Layer C''：上游 provider 静态 RPM 闸的滑窗计数存 Redis，缺 redis_url 无法生效 → fail-fast
        // （同上：绝不静默无闸放行）。**与 per-VKey 限流不同、不要求 DATABASE_URL**：本闸按 (provider × 凭证槽)
        // 键控、与租户解析无关，匿名 passthrough 部署同样保护上游账号额度（同自适应闸）。
        if config.upstream_limits.is_some() && config.redis_url.is_none() {
            panic!(
                "配了 FFLOCORE_UPSTREAM_LIMITS 却缺 FFLOCORE_REDIS_URL：上游静态限速滑窗需 Redis 跨副本，无法生效（fail-fast）"
            );
        }
        // ADR 0019 D2：L0 精确缓存存 Redis，缺 redis_url 无法生效 → fail-fast（同上：绝不静默无缓存放行）。
        // 与限流独立：L0 仅缓存 opt-in org 的确定性请求，命中是优化，但「配了缓存却缺 Redis」是配置错（fail-fast）。
        if config.exact_cache.is_some() && config.redis_url.is_none() {
            panic!(
                "配了 FFLOCORE_EXACT_CACHE 却缺 FFLOCORE_REDIS_URL：L0 精确缓存需 Redis 跨副本，无法生效（fail-fast）"
            );
        }
        let (rate_limiter, rate_limiter_degraded): (
            Option<Arc<dyn RateLimitGate>>,
            Option<Arc<std::sync::atomic::AtomicBool>>,
        ) = match (&config.redis_url, &config.rate_limits) {
            (Some(url), Some(rpath)) => {
                let seeds = load_rate_limits(Path::new(rpath))
                    .expect("FFLOCORE_RATE_LIMITS 解析失败：配了即必须可解析（fail-fast）");
                let client = redis::Client::open(url.as_str())
                    .expect("FFLOCORE_REDIS_URL 形态非法（fail-fast）");
                // fail-closed 开关（默认 false=fail-open 向后兼容）：Redis 不可达时拒绝而非放行。
                let rl_fail_closed = std::env::var("FFLOCORE_RATELIMIT_FAIL_CLOSED")
                    .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                    .unwrap_or(false);
                // 启动期 Redis 连接失败语义区分（F0/P0-4，与 PG 侧 is_transient 对称）：
                // ① fail-closed 意图（FFLOCORE_RATELIMIT_FAIL_CLOSED）下任何连接失败 → fail-fast（静默 fail-open
                //    违背保护意图；宁可不起，改回 fail-open 或修 Redis 再起）。
                // ② 暂态不可达（连接被拒 / 超时 / 断连 / IO 错，运行态抖动）→ 默认 fail-open 模式对齐同文件
                //    adaptive/cache：warn + 降级停用本闸（网关照常起、fail-open；修 Redis 后重启生效），并置
                //    degraded 标志=true 让 /readyz 显「degraded: redis unreachable」（非误导的 disabled）。
                // ③ 确定性失败（认证错 / ACL 拒 / 配置错，非暂态）= 配置坏 → fail-fast（不静默 fail-open 绕限流）。
                // 形态非法（URL 拼错）早在上方 `redis::Client::open` fail-fast。
                match connect_redis(client).await {
                    Ok(conn) => {
                        let limits = seeds
                            .into_iter()
                            .map(|s| {
                                (
                                    s.virtual_key_id,
                                    RateLimit {
                                        rpm: s.rpm,
                                        tpm: s.tpm,
                                    },
                                )
                            })
                            .collect();
                        let limiter =
                            RedisRateLimiter::new(conn, limits).with_fail_closed(rl_fail_closed);
                        let degraded = limiter.degraded_flag();
                        tracing::info!(
                            fail_closed = rl_fail_closed,
                            "P2b.3 限流闸已启用（per-VKey RPM/TPM）"
                        );
                        (
                            Some(Arc::new(limiter) as Arc<dyn RateLimitGate>),
                            Some(degraded),
                        )
                    }
                    // ① fail-closed 意图下任何连接失败 → fail-fast。
                    Err(e) if rl_fail_closed => panic!(
                        "配了限流 + FFLOCORE_RATELIMIT_FAIL_CLOSED 但启动期 Redis 连接失败：无法保证 fail-closed 限流（fail-fast；改回 fail-open 或修 Redis 再起）：{e}"
                    ),
                    // ② 暂态不可达（连接被拒/超时/断连/IO 错）→ fail-open 模式降级停用、网关照常起。
                    Err(e)
                        if e.is_connection_refusal()
                            || e.is_timeout()
                            || e.is_connection_dropped()
                            || e.is_io_error() =>
                    {
                        tracing::warn!(
                            error = %e,
                            "配了限流但启动期 Redis 暂态不可达（fail-open 模式）→ 限流降级停用（网关照常起、fail-open；修 Redis 后重启生效，/readyz=degraded）"
                        );
                        // degraded 标志=true：/readyz 显 degraded（区别未配的 disabled），limiter=None 即 fail-open。
                        (
                            None,
                            Some(Arc::new(std::sync::atomic::AtomicBool::new(true))),
                        )
                    }
                    // ③ 确定性失败（认证/ACL/配置错，非暂态）= 配置坏 → fail-fast，不静默 fail-open 绕限流。
                    Err(e) => panic!(
                        "配了限流但启动期 Redis 连接确定性失败（认证/ACL/配置错，非暂态依赖抖动，fail-fast）：{e}"
                    ),
                }
            }
            _ => (None, None),
        };

        // ADR 0018 Layer C'：模型级自适应限速闸（开关 + Redis 双备才装；缺 redis_url 已在上方 fail-fast）。
        // 用独立 ConnectionManager（与限流闸不共享句柄，互不影响连接健康）。AIMD 参数本期取 spike 默认。
        // **形态非法（URL 拼错）= 配置错 → fail-fast**；但 **Redis 启动期不可达（运行态故障）→ 不 panic**
        // （codex P2）：自适应是 opt-in 的 best-effort 保护、运行期本就 fail-open 降级，不该把 Redis 一时不可达
        // 升级成硬启动依赖把整个网关拖垮。遂 warn + 停用本闸（/readyz 显 disabled），网关照常起；待运维修
        // Redis 后重启即生效（区别运行期：已装的闸遇 Redis 抖动是 degraded fail-open、自愈）。
        let adaptive_rate_limiter: Option<Arc<dyn AdaptiveRateGate>> = match (
            config.adaptive_rate_limit,
            &config.redis_url,
        ) {
            (true, Some(url)) => {
                let client = redis::Client::open(url.as_str())
                    .expect("FFLOCORE_REDIS_URL 形态非法（fail-fast）");
                match connect_redis(client).await {
                    Ok(conn) => {
                        tracing::info!(
                            "ADR 0018 Layer C' 自适应限速闸已启用（per-model AIMD，从上游 429 反馈自学习）"
                        );
                        Some(
                            Arc::new(RedisAdaptiveLimiter::new(conn, AimdParams::default()))
                                as Arc<dyn AdaptiveRateGate>,
                        )
                    }
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            "FFLOCORE_ADAPTIVE_RATE_LIMIT=1 但启动期 Redis 不可达 → 自适应限速停用（网关照常起、fail-open；修 Redis 后重启生效）"
                        );
                        None
                    }
                }
            }
            _ => None,
        };

        // ADR 0018 Layer C''：上游 provider 静态 RPM 闸（配了 `FFLOCORE_UPSTREAM_LIMITS` + Redis 双备才装；
        // 缺 redis_url 已在上方 fail-fast）。独立 ConnectionManager（与限流/自适应/缓存各闸不共享句柄）。
        // 启动期 Redis 不可达的取舍逐字同自适应闸：**形态非法 = 配置错 → fail-fast**；**运行态不可达 → warn +
        // 停用本闸**（网关照常起、fail-open；修 Redis 后重启生效）。
        let upstream_rate_limiter: Option<Arc<dyn UpstreamRateGate>> = match (
            &config.upstream_limits,
            &config.redis_url,
        ) {
            (Some(path), Some(url)) => {
                let seeds = fflocore_config::load_upstream_limits(Path::new(path))
                    .expect("FFLOCORE_UPSTREAM_LIMITS 解析失败：配了即必须可解析（fail-fast）");
                let client = redis::Client::open(url.as_str())
                    .expect("FFLOCORE_REDIS_URL 形态非法（fail-fast）");
                match connect_redis(client).await {
                    Ok(conn) => {
                        let limits: std::collections::HashMap<String, u64> =
                            seeds.into_iter().map(|s| (s.provider, s.rpm)).collect();
                        tracing::info!(
                            providers = limits.len(),
                            "ADR 0018 Layer C'' 上游静态限速闸已启用（per-provider × 凭证槽 RPM 硬额度）"
                        );
                        Some(Arc::new(RedisUpstreamRateLimiter::new(conn, limits))
                            as Arc<dyn UpstreamRateGate>)
                    }
                    Err(e) => {
                        // 不 panic（同自适应闸：opt-in 保护不该升级成硬启动依赖），但**必须可见**——
                        // `upstream_limits_configured` 会让 /readyz 报 degraded 而非 disabled（codex P2）。
                        tracing::warn!(
                            error = %e,
                            "配了 FFLOCORE_UPSTREAM_LIMITS 但启动期 Redis 不可达 → 上游静态限速停用（网关照常起、fail-open；/readyz 显 degraded；修 Redis 后重启生效）"
                        );
                        None
                    }
                }
            }
            _ => None,
        };

        // ADR 0019 D2：L0 全 prompt 精确指纹缓存闸（配了 `FFLOCORE_EXACT_CACHE` + Redis 双备才装；缺 redis_url
        // 已在上方 fail-fast）。独立 ConnectionManager（与限流/自适应闸不共享句柄）。**形态非法 = 配置错 →
        // fail-fast**；但 **Redis 启动期不可达（运行态故障）→ 不 panic**（同自适应：缓存是 opt-in 优化、运行期
        // fail-open，不该把 Redis 一时不可达升级成硬启动依赖）：warn + 停用本闸（/admin/cache/exact 显 disabled），
        // 网关照常起；修 Redis 后重启即生效。
        let exact_cache: Option<Arc<dyn crate::exact_cache::ExactCache>> = match (
            &config.exact_cache,
            &config.redis_url,
        ) {
            (Some(path), Some(url)) => {
                let settings = fflocore_config::load_exact_cache(Path::new(path))
                    .expect("FFLOCORE_EXACT_CACHE 解析失败：配了即必须可解析（fail-fast）");
                let client = redis::Client::open(url.as_str())
                    .expect("FFLOCORE_REDIS_URL 形态非法（fail-fast）");
                match connect_redis(client).await {
                    Ok(conn) => {
                        tracing::info!(
                            ttl_secs = settings.ttl_secs,
                            opted_in = settings.orgs.len(),
                            "ADR 0019 D2 L0 精确指纹缓存已启用（per-org opt-in，仅缓存确定性请求 temperature==0）"
                        );
                        Some(Arc::new(crate::exact_cache::RedisExactCache::new(
                            conn,
                            settings.orgs,
                            settings.ttl_secs,
                        ))
                            as Arc<dyn crate::exact_cache::ExactCache>)
                    }
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            "FFLOCORE_EXACT_CACHE 配了但启动期 Redis 不可达 → L0 精确缓存停用（网关照常起、fail-open；修 Redis 后重启生效）"
                        );
                        None
                    }
                }
            }
            _ => None,
        };

        // ADR 0019 D3 · L1：per-org 前缀缓存编排 opt-in（**无需 Redis**——前缀缓存在 provider 侧）。配了即必须
        // 可解析（fail-fast，复刻 exact_cache/budgets「配了即校验」范式）；不设 → None（零行为变化）。
        let prefix_cache: Option<Arc<std::collections::HashSet<String>>> =
            config.prefix_cache.as_ref().map(|path| {
                let settings = fflocore_config::load_prefix_cache(Path::new(path))
                    .expect("FFLOCORE_PREFIX_CACHE 解析失败：配了即必须可解析（fail-fast）");
                tracing::info!(
                    opted_in = settings.orgs.len(),
                    "ADR 0019 D3 L1 provider 前缀缓存编排已启用（per-org opt-in：anthropic system-prompt-only cache_control + openai prompt_cache_key）"
                );
                Arc::new(
                    settings
                        .orgs
                        .into_iter()
                        .collect::<std::collections::HashSet<String>>(),
                )
            });

        // 多副本 v1：跨副本鉴权缓存失效广播（§4 P1）。配了 `FFLOCORE_REDIS_URL` 即启用（**独立于限流**——
        // 多副本部署即便不限流也要撤销即时跨副本）。**fail-open**：Redis 连不上 → 停用广播（None）而非 panic
        // （广播是优化，本地失效 + ≤TTL 兜底仍在；单副本/无 Redis = None，零行为变化）。`client` 留作订阅者源。
        let (invalidation_publisher, invalidation_client): (
            Option<Arc<crate::cache_bus::InvalidationPublisher>>,
            Option<redis::Client>,
        ) = match &config.redis_url {
            Some(url) => match redis::Client::open(url.as_str()) {
                Ok(client) => match connect_redis(client.clone()).await {
                    Ok(conn) => {
                        tracing::info!("多副本 v1：跨副本鉴权缓存失效广播已启用（Redis pub/sub）");
                        (
                            Some(Arc::new(crate::cache_bus::InvalidationPublisher::new(conn))),
                            Some(client),
                        )
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "Redis 连接失败：跨副本缓存失效广播停用（fail-open，本地失效仍生效）");
                        (None, None)
                    }
                },
                Err(e) => {
                    tracing::warn!(error = %e, "FFLOCORE_REDIS_URL 形态非法：跨副本缓存失效广播停用（fail-open）");
                    (None, None)
                }
            },
            None => (None, None),
        };

        // P3b.2 留存档位策略：先解析默认档 + per-org 覆盖。**config 校验 fail-fast 无条件、提到 CH 连接
        // match 外**（遵 P2b.6 codex 教训：闸式校验不得藏在连接 match arm 内静默过）：非法档位串 → panic。
        let retention_tier_policy = build_retention_tier_policy(config);

        // P3④ guardrail 策略先建（链装配在下方）：F11 boot 校验须在留存装配前交叉核对两份独立配置。
        // **config fail-fast**（无条件、提到任何 match 外，仿 retention-tier/notifier 教训）：文件不可解析 /
        // 非法档位串 → panic（拒绝静默无闸放行）。
        let guardrail_policy: Option<fflocore_guardrail::GuardrailPolicy> =
            config.guardrail_policies.as_deref().map(|path| {
                let seeds = fflocore_config::load_guardrail_policies(Path::new(path))
                    .expect("FFLOCORE_GUARDRAIL_POLICIES 解析失败：配了即必须可解析（fail-fast）");
                let policy = build_guardrail_policy(&seeds);
                tracing::info!(count = seeds.len(), "P3④ guardrail 链已启用");
                policy
            });

        // 审计 2026-09-23 F-07：guardrail「配了链但没内容」= 安全控制静默失效——默认策略三开关全关
        //（pii_mode=Off / jailbreak=false / output_moderation=false，见 guardrail/policy.rs），未列入
        // 策略文件的 org 全部落默认即无防护，而上面那条 info 仍打「链已启用」，运营方会误以为有防护。
        // 按 fail-toward-visible：未配置策略文件、或默认策略三开关全关时都 warn。
        // panic 与否留给运营方拍板（改默认值/强制全量覆盖是行为变更，不在此刀）。
        match guardrail_policy.as_ref() {
            None => tracing::warn!(
                "FFLOCORE_GUARDRAIL_POLICIES 未配置：guardrail 链不装配，全部流量无 PII 脱敏/越狱/输出审核（这不是『链已启用』）"
            ),
            Some(p) => {
                let d = p.default_policy();
                if matches!(d.pii_mode, fflocore_guardrail::PiiMode::Off)
                    && !d.jailbreak
                    && !d.output_moderation
                {
                    tracing::warn!(
                        "guardrail 默认策略三开关全关：未列入策略文件的 org 将无 PII 脱敏/越狱/输出审核（如需全量覆盖请为每个 org 提供 per-org 条目或改默认 seed）"
                    );
                }
            }
        }

        // 审计 F11：full 档 × 无 PII guardrail → 拒启（fail-closed）。**无条件跑**（不依赖 CH 是否
        // 连上/是否配了 CH——危险的是配置组合本身：一旦补上 CH URL 即开口）。
        if let Err(e) =
            validate_full_tier_pii_guardrail(&retention_tier_policy, guardrail_policy.as_ref())
        {
            panic!("{e}");
        }

        // B4a：趁档位/guardrail 策略仍在手时快照只读内省视图（下方分别移入 RetentionSink/GuardrailChain
        // trait 对象后即不可枚举）。挖掘 opt-in 名单在档位移入 sink 后才建，故 `set_mining` 稍后补齐。
        let mut retention_config_snapshot = RetentionConfigSnapshot::capture_policies(
            &retention_tier_policy,
            guardrail_policy.as_ref(),
        );

        // P3b.2 S3 客户端（full 档大对象冷存）：四项 env（endpoint/bucket/access_key/secret_key）全配齐才装；
        // 缺任一 → None（full 档运行期降级为 metadata，warn 提示）。S3 构造失败亦 warn+None（非致命）。
        let s3_client = build_retention_s3_client(config);
        if let Some(s3) = &s3_client
            && let Err(e) = s3.ensure_bucket().await
        {
            tracing::warn!(error = %e, "S3 留存 bucket 创建/确认失败，full 档可能无法写入");
        }

        // P3b.1/2 内容留存：配了 FFLOCORE_CLICKHOUSE_URL 即建 CH 客户端 + 建表（叠加 S3）。旁路语义
        // →非致命：连接串无效 / 建表失败（CH 不可达）一律 warn + None 停用，绝不挡网关启动或拖热路径
        // （镜像 metering 的连接失败即停用姿态；fail-fast 纪律不适用于旁路数据生命周期）。
        // 先拿到（或 None）共享的 `Arc<ClickHouseClient>`，再派生留存 sink（旁路写）与 GDPR eraser
        // （admin 路径同步级联删）——二者**同源**（共享 CH/S3 句柄），仅写/删语义不同。
        let retention_ch: Option<Arc<ClickHouseClient>> = match &config.clickhouse_url {
            // 审计 R2/F12：非本机 http 端点 → CH 密码 + 全租户留存内容明文上网 → 降级停用留存（遵 fail-soft
            // 纪律：不挡启动、不静默明文外传）。可信内网（docker overlay）设 FFLOCORE_RETENTION_ALLOW_INSECURE_HTTP=true 放行。
            Some(url)
                if fflocore_retention::check_retention_transport(
                    url.expose(),
                    config.retention_allow_insecure_http,
                )
                .is_err() =>
            {
                tracing::warn!(
                    "ClickHouse 端点传输不安全（非本机 http），停用留存——CH 凭证与留存内容不会明文上网；\
                     确在可信内网请设 FFLOCORE_RETENTION_ALLOW_INSECURE_HTTP=true（审计 R2）"
                );
                None
            }
            Some(url) => match ClickHouseClient::from_url(url.expose()) {
                Ok(ch) => {
                    let ch = Arc::new(ch);
                    match ch.ensure_table().await {
                        Ok(()) => Some(ch),
                        Err(e) => {
                            tracing::warn!(error = %e, "留存建表失败（CH 不可达？停用留存，启动与推理不受影响）");
                            None
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "ClickHouse 连接串无效，停用留存（推理不受影响）");
                    None
                }
            },
            None => None,
        };
        let retention: Option<Arc<dyn RetentionSink>> = retention_ch.clone().map(|ch| {
            let mut sink = DbRetentionSink::new(ch).with_tier_policy(retention_tier_policy);
            if let Some(s3) = &s3_client {
                sink = sink.with_s3(s3.clone());
            }
            Arc::new(sink) as Arc<dyn RetentionSink>
        });
        // P5.1 读取层：与 retention/gdpr 同源（共享 CH/S3 句柄），读取/检索/回放留存语料。
        let reader: Option<Arc<dyn RetentionReader>> = retention_ch.clone().map(|ch| {
            Arc::new(DbRetentionReader::new(ch, s3_client.clone())) as Arc<dyn RetentionReader>
        });
        // P5.2a 知识抽取导出：与 reader 同源 CH 句柄（指针式、无 S3）；批量导出元数据 + provenance 供上层挖掘。
        let extraction_exporter: Option<Arc<dyn ExtractionExporter>> = retention_ch
            .clone()
            .map(|ch| Arc::new(DbExtractionExporter::new(ch)) as Arc<dyn ExtractionExporter>);
        // P5.2b·F9.3.2 去重：与 reader/exporter 同源 CH 句柄；机械精确去重（GROUP BY 指纹）→ 冗余报告。
        let dedup_analyzer: Option<Arc<dyn DedupAnalyzer>> = retention_ch
            .clone()
            .map(|ch| Arc::new(DbDedupAnalyzer::new(ch)) as Arc<dyn DedupAnalyzer>);
        // P5.2a D-OPTIN：per-org 挖掘授权（与留存档位解耦）；未配 → 空集 = 全租户未 opt-in（导出 403）。
        let mining_optin = build_mining_optin_policy(config);
        retention_config_snapshot.set_mining(&mining_optin); // B4a：补齐 opt-in 名单
        // BYOK v2：per-org 覆盖（enforce/exempt）覆盖 fleet 级 byok_enforce；未配 → 空覆盖 = 全租户继承 fleet。
        let byok_overrides = build_byok_override_policy(config);
        let gdpr: Option<Arc<dyn RetentionEraser>> = retention_ch
            .map(|ch| Arc::new(GdprEraser::new(ch, s3_client.clone())) as Arc<dyn RetentionEraser>);

        // P3④：配了 FFLOCORE_GUARDRAIL_POLICIES 即启用 guardrail 链（策略已在上方先建 + F11 校验）。
        let guardrail: Option<Arc<dyn fflocore_guardrail::GuardrailChain>> =
            guardrail_policy.map(|policy| {
                Arc::new(fflocore_guardrail::BuiltinChain::new(policy))
                    as Arc<dyn fflocore_guardrail::GuardrailChain>
            });

        // P3③ L3：配了 FFLOCORE_ROUTING_POLICIES 即激活路由。**config fail-fast**（仿 guardrail）：解析/校验/
        // embed 失败 → panic（`rebuild_router` 的 Err 经 `.expect`）。embedder 按 env **无条件**建并存（实时路由
        // 后台可开：供 off→shadow 热翻档复用，见 [`try_build_embedder`]）；路由策略路径存进 `Inner` 作热重建源。
        let embedder = try_build_embedder(config);
        let routing_policies_path = config.routing_policies.as_deref().map(PathBuf::from);
        let router: Option<Arc<dyn fflocore_routing::Router>> = match &routing_policies_path {
            Some(path) => Some(rebuild_router(path, embedder.as_ref()).await.expect(
                "FFLOCORE_ROUTING_POLICIES 装配失败（解析/校验/embed，配了即须可用，fail-fast）",
            )),
            None => None,
        };

        // ADR 0017 生成子系统：平台级专属上游 + 产物中继 S3。**S3 是公共前提**（产物须能转存自家对象存储，D3）；
        // 其上图像（切片1b）/视频（切片2）各自独立启用——配了对应 api_key 才装该 provider，视频另需 `DATABASE_URL`
        // 持久 job 态。任一启用即 `Some`（缺的那类端点各自 503）。旁路非致命：provider 构造失败一律 warn + None，
        // 绝不挡启动（同 S3/留存姿态）。
        // ADR 0017 生成子系统（L2a：抽 build_genmedia_state + 配置文件覆盖 env + 可热换）。
        let genmedia_env = GenMediaUpstreams::from_config(config);
        // boot 期：配了文件且存在则加载一次（同时喂 L2a upstreams 覆盖 + L2b 白名单覆盖）；解析失败 warn 回退
        // （旁路非致命，绝不挡启动）。
        let genmedia_file: Option<GenMediaConfigFile> = match config.genmedia_config_path.as_deref()
        {
            Some(path) if Path::new(path).exists() => match load_genmedia_config(Path::new(path)) {
                Ok(file) => Some(file),
                Err(e) => {
                    tracing::warn!(error = %e, "genmedia 配置文件解析失败，回退 env 初值 + 默认白名单（boot 不致命）");
                    None
                }
            },
            _ => None,
        };
        // 文件覆盖 env（缺字段回退 env）。
        let genmedia_upstreams = match &genmedia_file {
            Some(file) => genmedia_env.overlaid_with(file),
            None => genmedia_env.clone(),
        };
        // L2b 有效白名单：文件某家 models 非空则覆盖该家，缺/空回退编译期 const 默认（向后兼容）。
        let genmedia_model_sets = GenMediaModelSets::from_config_file(genmedia_file.as_ref());
        genmedia_model_sets.warn_video_family_conflicts(); // grok P2-a：cross-family 误配 boot 期告警
        genmedia_model_sets.warn_image_family_conflicts(); // 同上，图像 family（gemini/sensenova）
        let genmedia: Option<Arc<GenMediaState>> = match &s3_client {
            Some(s3) => {
                build_genmedia_state(&genmedia_upstreams, config.database_url.as_deref(), s3)
            }
            None => {
                if genmedia_upstreams.gemini_key.is_some()
                    || genmedia_upstreams.seedance_key.is_some()
                    || genmedia_upstreams.veo_key.is_some()
                    || genmedia_upstreams.mimo_key.is_some()
                {
                    tracing::warn!("配了生成 api_key 但 S3 未装（产物无处中继），生成子系统停用");
                }
                None
            }
        };
        // L2a 热重建上下文：仅有 S3（启用前提）才 Some；reload_genmedia 据此重读文件 + 复用 S3/db 重建。
        let genmedia_rebuild = s3_client.as_ref().map(|s3| GenMediaRebuildCtx {
            config_path: config.genmedia_config_path.as_ref().map(PathBuf::from),
            s3: s3.clone(),
            database_url: config.database_url.clone(),
            env_fallback: genmedia_env,
        });

        let state = Self {
            inner: Arc::new(Inner {
                kernel: ArcSwap::from_pointee(KernelSlot {
                    kernel,
                    status,
                    model_aliases: catalog.aliases,
                    single_provider: catalog.single_provider,
                    primary_provider: catalog.primary_provider,
                    anthropic_providers: catalog.anthropic_providers,
                    anthropic_bearer_providers: catalog.anthropic_bearer_providers,
                    openai_providers: catalog.openai_providers,
                    context_1m_base_models: catalog.context_1m_base_models,
                    anthropic_max_output: catalog.anthropic_max_output,
                    effort_levels: catalog.effort_levels,
                    upstream_models: catalog.upstream_models,
                    byok_chain_slots: catalog.byok_chain_slots,
                }),
                tz_config_path: config.tensorzero_config.as_deref().map(PathBuf::from),
                request_timeout: config.request_timeout(),
                model_timeouts: config.model_timeout_secs.clone(),
                max_timeout: config.max_timeout(),
                strip_reasoning_history: config.strip_reasoning_history,
                byok_enforce: config.byok_enforce,
                break_glass_content_approval: config.break_glass_content_approval,
                tenant_resolver,
                admin_cred_resolver,
                secrets,
                writable_secrets,
                secrets_cache,
                credential_rotation: RotationPool::build_swap(&credential_rotation),
                metering,
                budget_gate,
                rate_limiter,
                rate_limiter_degraded,
                db_migration_status,
                rate_limits_path: config.rate_limits.as_deref().map(PathBuf::from),
                adaptive_rate_limiter,
                upstream_rate_limiter,
                upstream_limits_configured: config.upstream_limits.is_some(),
                exact_cache,
                prefix_cache,
                admin_tokens: AdminTokens::from_config(config),
                admin_actor: config.admin_actor.clone(),
                audit,
                retention,
                gdpr,
                reader,
                extraction_exporter, // P5.2a：与 reader 同源 CH（指针式导出）
                dedup_analyzer,      // P5.2b·F9.3.2：与 reader/exporter 同源 CH（机械去重报告）
                mining_optin: ArcSwap::from_pointee(mining_optin), // P5.2a：D-OPTIN 授权（与档位解耦）；B4b：可热切
                byok_overrides: ArcSwap::from_pointee(byok_overrides), // BYOK v2：per-org 覆盖 fleet 强制；可热切
                invalidation_publisher, // 多副本 v1：跨副本鉴权缓存失效广播（None=未配/连不上 Redis，fail-open）
                retention_config: retention_config_snapshot, // B4a：留存配置只读快照
                guardrail,
                router: ArcSwap::from_pointee(RouterSlot { router }), // L3 可热换槽（未配 → None）
                routing_policies_path, // 热重建源（reload_router / 模式开关）
                embedder,              // 按 env 建并存，供热翻档复用
                usage,        // P1：据 DATABASE_URL 装配账本读侧（未配 → None，admin 读 409）
                tenant_admin, // P3：据 DATABASE_URL 装配租户治理读侧（未配 → None，admin 读 409）
                // 企业 P1：join 兑换限流闸（恒启用；契约 D4 的防刷面）。
                join_gate: Arc::new(crate::ingress::JoinRateLimiter::default()),
                // 企业 P1：外部 origin（join 响应 profile.url 生成源；不信任 Host 头）。
                external_origin: config.external_origin.clone(),
                limits: DataPlaneLimits::from_config(config), // 审计 R7：数据面 DoS 界限
                capability_resolver,                          // A2：discovery 驱动 strip 决策
                genmedia: ArcSwapOption::new(genmedia), // ADR 0017；L2a 可热换槽（未配 → empty）
                genmedia_models: ArcSwap::from_pointee(genmedia_model_sets), // L2b 有效白名单（默认 const + 文件覆盖）
                genmedia_rebuild, // L2a 热重建上下文（无 S3 → None，reload no-op）
            }),
        };
        // 多副本 v1：配了 Redis 即起跨副本失效订阅者（AppState 就绪后 spawn，随进程存活；连接 fail-open 已在上方处理）。
        if let Some(client) = invalidation_client {
            crate::cache_bus::spawn_invalidation_subscriber(state.clone(), client);
        }
        state
    }

    /// 测试支撑装配的**单一字段真源**：产出全字段默认 [`Inner`]（内核由参数、其余治理字段由 `config` 派生、
    /// 所有可注入依赖 `None`/默认）。下方各 `with_*` 测试构造器经 struct-update（`..`）只覆盖各自关心的少数
    /// 字段——新增 `Inner` 字段只需在此加一行默认值，而非改遍每个构造器（收敛前为 ~24 份全字段字面量）。
    ///
    /// 生产装配走 [`bootstrap`](Self::bootstrap)（独立全字段字面量，字段皆真值，不经此工厂）。本工厂仅供测试/
    /// 集成测试支撑构造器，故**非 `#[cfg(test)]`**——`tests/` 里若干非 test-gated 构造器（如
    /// [`with_audit_and_admin_token`](Self::with_audit_and_admin_token)）亦调用。行为与收敛前逐份字面量等价：
    /// `AdminTokens::from_config(&GatewayConfig::default())` / `DataPlaneLimits::from_config(&GatewayConfig::default())`
    /// 分别等于其 `::default()`，且 `GatewayConfig::default().admin_actor == None`。
    fn test_default_inner(
        kernel: Option<Arc<dyn ReliabilityKernel>>,
        config: &GatewayConfig,
    ) -> Inner {
        let status = match &kernel {
            Some(_) => "ready",
            None => "not_loaded",
        }
        .to_string();
        Inner {
            kernel: ArcSwap::from_pointee(KernelSlot::new(kernel, status)),
            tz_config_path: None,
            request_timeout: config.request_timeout(),
            model_timeouts: config.model_timeout_secs.clone(),
            max_timeout: config.max_timeout(),
            strip_reasoning_history: config.strip_reasoning_history,
            byok_enforce: config.byok_enforce,
            break_glass_content_approval: config.break_glass_content_approval,
            tenant_resolver: None,
            admin_cred_resolver: None,
            secrets: Arc::new(FileBackend::new(TenantCredentials::new())),
            writable_secrets: None,
            secrets_cache: None,
            credential_rotation: RotationPool::build_swap(&config.credential_rotation),
            metering: None,
            budget_gate: None,
            rate_limiter: None,
            rate_limiter_degraded: None,
            db_migration_status: "disabled",
            rate_limits_path: None,
            adaptive_rate_limiter: None,
            upstream_rate_limiter: None,
            upstream_limits_configured: false,
            exact_cache: None,
            prefix_cache: None,
            admin_tokens: AdminTokens::from_config(config),
            admin_actor: config.admin_actor.clone(),
            audit: None,
            retention: None,
            gdpr: None,
            reader: None,
            extraction_exporter: None,
            dedup_analyzer: None,
            mining_optin: ArcSwap::from_pointee(MiningOptInPolicy::default()),
            byok_overrides: ArcSwap::from_pointee(ByokOverridePolicy::default()),
            invalidation_publisher: None,
            retention_config: RetentionConfigSnapshot::default(),
            guardrail: None,
            router: ArcSwap::from_pointee(RouterSlot { router: None }),
            routing_policies_path: None,
            embedder: None,
            usage: None,
            tenant_admin: None,
            join_gate: Arc::new(crate::ingress::JoinRateLimiter::default()),
            external_origin: None,
            limits: DataPlaneLimits::from_config(config),
            capability_resolver: None,
            genmedia: ArcSwapOption::empty(),
            genmedia_models: ArcSwap::from_pointee(GenMediaModelSets::default()),
            genmedia_rebuild: None,
        }
    }

    /// 测试装配：mock 内核 + 显式注入 model alias 集（P3 PR-3 协议感知改写验收：`protocol_variant` 据此判
    /// `base#<token>` 变体是否存在）。复用 [`with_kernel`](Self::with_kernel) 再把 alias 集换进热槽位。
    #[cfg(test)]
    pub fn with_kernel_aliases(
        kernel: Option<Arc<dyn ReliabilityKernel>>,
        model_aliases: HashSet<String>,
    ) -> Self {
        let state = Self::with_kernel(kernel);
        let slot = state.inner.kernel.load();
        state.inner.kernel.store(Arc::new(KernelSlot {
            kernel: slot.kernel.clone(),
            status: slot.status.clone(),
            model_aliases: Arc::new(model_aliases),
            single_provider: slot.single_provider.clone(),
            primary_provider: Arc::new(HashMap::new()),
            anthropic_providers: slot.anthropic_providers.clone(),
            anthropic_bearer_providers: slot.anthropic_bearer_providers.clone(),
            openai_providers: slot.openai_providers.clone(),
            context_1m_base_models: slot.context_1m_base_models.clone(),
            anthropic_max_output: slot.anthropic_max_output.clone(),
            effort_levels: slot.effort_levels.clone(),
            upstream_models: slot.upstream_models.clone(),
            byok_chain_slots: slot.byok_chain_slots.clone(),
        }));
        state
    }

    /// 测试装配：在现有槽位上注入别名价格继承映射（`alias → 上游真名`），保留其余字段——供
    /// reconcile / 计费继承路径测试构造「虚拟别名」态（生产由 `load_model_catalog` 从活配置算）。
    #[cfg(test)]
    pub(crate) fn set_upstream_models_for_test(&self, upstream_models: HashMap<String, String>) {
        let slot = self.inner.kernel.load();
        self.inner.kernel.store(Arc::new(KernelSlot {
            kernel: slot.kernel.clone(),
            status: slot.status.clone(),
            model_aliases: slot.model_aliases.clone(),
            single_provider: slot.single_provider.clone(),
            primary_provider: Arc::new(HashMap::new()),
            anthropic_providers: slot.anthropic_providers.clone(),
            anthropic_bearer_providers: slot.anthropic_bearer_providers.clone(),
            openai_providers: slot.openai_providers.clone(),
            context_1m_base_models: slot.context_1m_base_models.clone(),
            anthropic_max_output: slot.anthropic_max_output.clone(),
            effort_levels: slot.effort_levels.clone(),
            upstream_models: Arc::new(upstream_models),
            byok_chain_slots: slot.byok_chain_slots.clone(),
        }));
    }

    /// 测试装配：在 [`with_kernel_aliases`](Self::with_kernel_aliases) 基础上再注入 P2.3
    /// anthropic provider scope map（cache_control 注入路径验收用）。
    #[cfg(test)]
    pub fn with_kernel_aliases_and_cache_scopes(
        kernel: Option<Arc<dyn ReliabilityKernel>>,
        model_aliases: HashSet<String>,
        anthropic_providers: HashMap<String, Vec<String>>,
    ) -> Self {
        let state = Self::with_kernel_aliases(kernel, model_aliases);
        let slot = state.inner.kernel.load();
        state.inner.kernel.store(Arc::new(KernelSlot {
            kernel: slot.kernel.clone(),
            status: slot.status.clone(),
            model_aliases: slot.model_aliases.clone(),
            single_provider: slot.single_provider.clone(),
            primary_provider: Arc::new(HashMap::new()),
            anthropic_providers: Arc::new(anthropic_providers),
            anthropic_bearer_providers: slot.anthropic_bearer_providers.clone(),
            openai_providers: slot.openai_providers.clone(),
            context_1m_base_models: slot.context_1m_base_models.clone(),
            anthropic_max_output: slot.anthropic_max_output.clone(),
            effort_levels: slot.effort_levels.clone(),
            upstream_models: slot.upstream_models.clone(),
            byok_chain_slots: slot.byok_chain_slots.clone(),
        }));
        state
    }

    /// 直接注入内核句柄装配（测试 mock / spike-B 退路；生产走 [`bootstrap`](Self::bootstrap)）。
    /// 现仅入口/控制面测试用作 mock 注入点，故 `cfg(test)`；无配置路径故 [`reload`](Self::reload) 不可用。
    #[cfg(test)]
    pub fn with_kernel(kernel: Option<Arc<dyn ReliabilityKernel>>) -> Self {
        Self::with_kernel_policy(kernel, &GatewayConfig::default())
    }

    /// 测试装配，显式带治理策略（P2.0 e/g 验收用：注入 strip 灰度 / per-model 超时）。
    /// 与 [`bootstrap`](Self::bootstrap) 同源——由 [`GatewayConfig`] 派生治理字段，但不构建真实内核。
    #[cfg(test)]
    pub fn with_kernel_policy(
        kernel: Option<Arc<dyn ReliabilityKernel>>,
        config: &GatewayConfig,
    ) -> Self {
        Self {
            inner: Arc::new(Self::test_default_inner(kernel, config)),
        }
    }

    /// 测试装配：注入 mock 内核 + （可选）mock 租户解析器（P2a.2 验收：ingress 401/403 映射 / tag 注入 / passthrough）。
    /// 默认治理策略（无 per-model 超时 / strip 关）；解析器为 `None` 即 passthrough、`Some` 即强制鉴权。
    #[cfg(test)]
    pub fn with_kernel_resolver(
        kernel: Option<Arc<dyn ReliabilityKernel>>,
        resolver: Option<Arc<dyn TenantResolver>>,
    ) -> Self {
        Self::with_kernel_resolver_credentials(kernel, resolver, Arc::new(TenantCredentials::new()))
    }

    /// 测试装配：mock 内核 + mock 解析器 + 注入指定租户凭证（P2a.3 验收：按 OrgId 注入、不串租户）。
    #[cfg(test)]
    pub fn with_kernel_resolver_credentials(
        kernel: Option<Arc<dyn ReliabilityKernel>>,
        resolver: Option<Arc<dyn TenantResolver>>,
        credentials: Arc<TenantCredentials>,
    ) -> Self {
        // P2b.4：把注入的 TenantCredentials 收编为 FileBackend（trait 抽象，测试侧仍按 OrgId 注入）。
        Self::with_kernel_resolver_secrets(
            kernel,
            resolver,
            Arc::new(FileBackend::new((*credentials).clone())),
            false, // BYOK 强制默认关（现状回落语义；强制路径见 byok_enforce_rejects_org_without_credentials）
        )
    }

    /// 测试装配：mock 内核 + mock 解析器 + 注入任意凭证后端（P2b.4 验收：async resolve / vault 形态）。
    #[cfg(test)]
    pub fn with_kernel_resolver_secrets(
        kernel: Option<Arc<dyn ReliabilityKernel>>,
        resolver: Option<Arc<dyn TenantResolver>>,
        secrets: Arc<dyn SecretBackend>,
        byok_enforce: bool,
    ) -> Self {
        let config = GatewayConfig::default();
        Self {
            inner: Arc::new(Inner {
                byok_enforce,
                tenant_resolver: resolver,
                secrets,
                ..Self::test_default_inner(kernel, &config)
            }),
        }
    }

    /// 测试装配：同 [`with_kernel_resolver_secrets`](Self::with_kernel_resolver_secrets)，另从 TZ 配置
    /// 文件装载模型目录进热槽（BYOK 链覆盖闸 e2e 用——闸读 KernelSlot 目录判整链槽集，仅注内核不装
    /// 目录则强制 org 恒 403 fail-closed，正路径无从验证）。
    #[cfg(test)]
    pub async fn with_kernel_resolver_secrets_catalog(
        kernel: Option<Arc<dyn ReliabilityKernel>>,
        resolver: Option<Arc<dyn TenantResolver>>,
        secrets: Arc<dyn SecretBackend>,
        byok_enforce: bool,
        config_path: &Path,
    ) -> Self {
        let state = Self::with_kernel_resolver_secrets(kernel, resolver, secrets, byok_enforce);
        let catalog = load_model_catalog(config_path, None).await;
        let slot = state.inner.kernel.load();
        state.inner.kernel.store(Arc::new(KernelSlot {
            kernel: slot.kernel.clone(),
            status: slot.status.clone(),
            model_aliases: catalog.aliases,
            single_provider: catalog.single_provider,
            primary_provider: catalog.primary_provider,
            anthropic_providers: catalog.anthropic_providers,
            anthropic_bearer_providers: catalog.anthropic_bearer_providers,
            openai_providers: catalog.openai_providers,
            context_1m_base_models: catalog.context_1m_base_models,
            anthropic_max_output: catalog.anthropic_max_output,
            effort_levels: catalog.effort_levels,
            upstream_models: catalog.upstream_models,
            byok_chain_slots: catalog.byok_chain_slots,
        }));
        state
    }

    /// 测试装配：注入凭证后端 + 方案 A 凭证轮换池（+ BYOK 强制开关）。
    /// 验收面：[`resolve_credentials`](Self::resolve_credentials) 末端逐请求轮询覆写 base slot。
    #[cfg(test)]
    pub fn with_secrets_rotation(
        secrets: Arc<dyn SecretBackend>,
        rotation: &HashMap<String, Vec<String>>,
        byok_enforce: bool,
    ) -> Self {
        let config = GatewayConfig::default();
        Self {
            inner: Arc::new(Inner {
                secrets,
                credential_rotation: RotationPool::build_swap(rotation),
                byok_enforce,
                ..Self::test_default_inner(None, &config)
            }),
        }
    }

    /// 测试装配：mock 内核 + （可选）mock 解析器 + 注入计量 sink（P2b.1 验收：响应后异步落账本）。
    /// 与 [`with_kernel_resolver`](Self::with_kernel_resolver) 同源，额外把 `metering` 置为注入的 sink；
    /// 凭证默认空（计量验收不依赖上游凭证）。
    #[cfg(test)]
    pub fn with_kernel_resolver_metering(
        kernel: Option<Arc<dyn ReliabilityKernel>>,
        resolver: Option<Arc<dyn TenantResolver>>,
        metering: Arc<dyn MeteringSink>,
    ) -> Self {
        let config = GatewayConfig::default();
        Self {
            inner: Arc::new(Inner {
                tenant_resolver: resolver,
                metering: Some(metering),
                ..Self::test_default_inner(kernel, &config)
            }),
        }
    }

    /// 与 [`with_kernel_resolver_metering`](Self::with_kernel_resolver_metering) 同源，额外把 `retention`
    /// 置为注入的 sink；用于 ingress 留存旁路验收（P3b.1 Task 1.8/1.9）。
    #[cfg(test)]
    pub fn with_kernel_resolver_retention(
        kernel: Option<Arc<dyn ReliabilityKernel>>,
        resolver: Option<Arc<dyn TenantResolver>>,
        retention: Arc<dyn RetentionSink>,
    ) -> Self {
        let config = GatewayConfig::default();
        Self {
            inner: Arc::new(Inner {
                tenant_resolver: resolver,
                retention: Some(retention),
                ..Self::test_default_inner(kernel, &config)
            }),
        }
    }

    /// 测试装配：mock 内核 + mock 解析器 + 注入预算闸（P2b.2 验收：402/告警）。
    #[cfg(test)]
    pub fn with_kernel_resolver_budget(
        kernel: Option<Arc<dyn ReliabilityKernel>>,
        resolver: Option<Arc<dyn TenantResolver>>,
        budget_gate: Arc<dyn BudgetGate>,
    ) -> Self {
        let config = GatewayConfig::default();
        Self {
            inner: Arc::new(Inner {
                tenant_resolver: resolver,
                budget_gate: Some(budget_gate),
                ..Self::test_default_inner(kernel, &config)
            }),
        }
    }

    /// 测试装配：mock 内核 + （可选）mock 解析器 + 注入限流闸（P2b.3 验收：429 + Retry-After）。
    /// 与 [`with_kernel_resolver_budget`](Self::with_kernel_resolver_budget) 同源，额外把 `rate_limiter`
    /// 置为注入的闸；降级标志不接（测试用 mock 闸自决 verdict，不经 Redis）。
    #[cfg(test)]
    pub fn with_kernel_resolver_ratelimit(
        kernel: Option<Arc<dyn ReliabilityKernel>>,
        resolver: Option<Arc<dyn TenantResolver>>,
        rate_limiter: Arc<dyn RateLimitGate>,
    ) -> Self {
        let config = GatewayConfig::default();
        Self {
            inner: Arc::new(Inner {
                tenant_resolver: resolver,
                rate_limiter: Some(rate_limiter),
                ..Self::test_default_inner(kernel, &config)
            }),
        }
    }

    /// 与 [`with_kernel_resolver_ratelimit`](Self::with_kernel_resolver_ratelimit) 同源，改注入
    /// **自适应限速闸**（ADR 0018 Layer C'）；测试用 mock 闸自决 verdict，不经 Redis。
    #[cfg(test)]
    pub fn with_kernel_resolver_adaptive(
        kernel: Option<Arc<dyn ReliabilityKernel>>,
        resolver: Option<Arc<dyn TenantResolver>>,
        adaptive_rate_limiter: Arc<dyn AdaptiveRateGate>,
    ) -> Self {
        let config = GatewayConfig::default();
        Self {
            inner: Arc::new(Inner {
                tenant_resolver: resolver,
                adaptive_rate_limiter: Some(adaptive_rate_limiter),
                ..Self::test_default_inner(kernel, &config)
            }),
        }
    }

    /// 与 [`with_kernel_resolver_adaptive`](Self::with_kernel_resolver_adaptive) 同源，改注入**上游
    /// provider 静态限速闸**（ADR 0018 Layer C''）+ `alias → 唯一 provider` 归因表——本闸据该表判本请求
    /// 打向哪个 provider，**表里查不到即整闸跳过**（生产由 `load_model_catalog` 从活配置算）。
    /// 测试用 mock 闸自决 verdict，不经 Redis。
    ///
    /// 恒置 `upstream_limits_configured = true`（本构造器语义就是「配了 `FFLOCORE_UPSTREAM_LIMITS`」），
    /// 故 `upstream_rate_limiter = None` 恰好复现「配了但启动期 Redis 不可达」那条降级路径。
    /// `adaptive_rate_limiter` 可选：同时注入才能验两闸的**先后次序**（静态须在自适应之后）。
    #[cfg(test)]
    pub fn with_kernel_resolver_upstream_rpm(
        kernel: Option<Arc<dyn ReliabilityKernel>>,
        resolver: Option<Arc<dyn TenantResolver>>,
        upstream_rate_limiter: Option<Arc<dyn UpstreamRateGate>>,
        adaptive_rate_limiter: Option<Arc<dyn AdaptiveRateGate>>,
        single_provider: HashMap<String, String>,
    ) -> Self {
        let config = GatewayConfig::default();
        let state = Self {
            inner: Arc::new(Inner {
                tenant_resolver: resolver,
                upstream_rate_limiter,
                upstream_limits_configured: true,
                adaptive_rate_limiter,
                ..Self::test_default_inner(kernel, &config)
            }),
        };
        let slot = state.inner.kernel.load();
        state.inner.kernel.store(Arc::new(KernelSlot {
            kernel: slot.kernel.clone(),
            status: slot.status.clone(),
            model_aliases: slot.model_aliases.clone(),
            single_provider: Arc::new(single_provider),
            primary_provider: Arc::new(HashMap::new()),
            anthropic_providers: slot.anthropic_providers.clone(),
            anthropic_bearer_providers: slot.anthropic_bearer_providers.clone(),
            openai_providers: slot.openai_providers.clone(),
            context_1m_base_models: slot.context_1m_base_models.clone(),
            anthropic_max_output: slot.anthropic_max_output.clone(),
            effort_levels: slot.effort_levels.clone(),
            upstream_models: slot.upstream_models.clone(),
            byok_chain_slots: slot.byok_chain_slots.clone(),
        }));
        state
    }

    /// 测试装配（ingress 上游 429 **跨槽重试**验收）：mock 内核 + 凭证后端 + 方案 A 轮换池 +
    /// `single_provider` 映射 + 可选静态额度闸。
    ///
    /// 为什么要这个组合：重试开闸有三个前提（恰好轮换一个池 / 路由是单-provider / 池身份唯一），
    /// 前两个分别要凭证轮换与 `single_provider` 才成立——现有构造器各只给其一。`single_provider` 里
    /// **没有**的模型名即混链语义（`single_provider_for → None`），据此可在同一装置里对照验「混链不重试」。
    /// 静态额度闸用于验「重试轮被**本地**闸挡住时改试下一把候选，而非就此放弃」。
    #[cfg(test)]
    pub fn with_rotation_retry_harness(
        kernel: Option<Arc<dyn ReliabilityKernel>>,
        resolver: Option<Arc<dyn TenantResolver>>,
        secrets: Arc<dyn SecretBackend>,
        rotation: &HashMap<String, Vec<String>>,
        single_provider: HashMap<String, String>,
        upstream_rate_limiter: Option<Arc<dyn UpstreamRateGate>>,
    ) -> Self {
        let config = GatewayConfig::default();
        let state = Self {
            inner: Arc::new(Inner {
                tenant_resolver: resolver,
                secrets,
                credential_rotation: RotationPool::build_swap(rotation),
                upstream_limits_configured: upstream_rate_limiter.is_some(),
                upstream_rate_limiter,
                ..Self::test_default_inner(kernel, &config)
            }),
        };
        let slot = state.inner.kernel.load();
        state.inner.kernel.store(Arc::new(KernelSlot {
            kernel: slot.kernel.clone(),
            status: slot.status.clone(),
            model_aliases: slot.model_aliases.clone(),
            single_provider: Arc::new(single_provider),
            primary_provider: Arc::new(HashMap::new()),
            anthropic_providers: slot.anthropic_providers.clone(),
            anthropic_bearer_providers: slot.anthropic_bearer_providers.clone(),
            openai_providers: slot.openai_providers.clone(),
            context_1m_base_models: slot.context_1m_base_models.clone(),
            anthropic_max_output: slot.anthropic_max_output.clone(),
            effort_levels: slot.effort_levels.clone(),
            upstream_models: slot.upstream_models.clone(),
            byok_chain_slots: slot.byok_chain_slots.clone(),
        }));
        state
    }

    /// 测试支撑装配（P2b.5 admin 审计验收）：注入 mock 审计 sink + admin(superadmin) token（+ 可选 admin
    /// actor）。**非 `#[cfg(test)]`**——集成测试（`tests/`）需可见以注入 `CapturingAuditSink`；无内核/库依赖、
    /// 全程离线。`_content_read` 仅为调用方兼容保留并**忽略**——静态 content-read token 已废弃（migration 0015，
    /// 内容读改走每次审批动态颁发的 break-glass key）。
    pub fn with_audit_and_admin_token(
        audit: Arc<dyn AuditSink>,
        admin_token: impl Into<String>,
        admin_actor: Option<String>,
        _content_read: Option<&str>,
    ) -> Self {
        let config = GatewayConfig::default();
        let admin_tokens = AdminTokens::from_config(&GatewayConfig {
            admin_token_superadmin: Some(admin_token.into()),
            ..GatewayConfig::default()
        });
        Self {
            inner: Arc::new(Inner {
                admin_tokens,
                admin_actor,
                audit: Some(audit),
                ..Self::test_default_inner(None, &config)
            }),
        }
    }

    /// 测试支撑装配（ADR 0004 沙箱审计摄取）：同时配 `tenant_resolver` + `audit`，使
    /// `POST /v1/audit/sandbox` 走「vkey 解析 → org-scoped 落库」全链路。**非 `#[cfg(test)]`**——
    /// 集成测试需可见以注入 mock resolver + `CapturingAuditSink`（离线）或 `DbTenantResolver` +
    /// `DbAuditSink`（触库 e2e）。`tenant_resolver = None` 模拟 dev passthrough（端点 noop 接受）。
    ///
    /// `#[doc(hidden)]`：测试支撑，非生产 API 面（code-review 建议⑤——不进 rustdoc 公开面、不被误当装配入口）。
    #[doc(hidden)]
    pub fn with_resolver_and_audit(
        tenant_resolver: Option<Arc<dyn TenantResolver>>,
        audit: Arc<dyn AuditSink>,
    ) -> Self {
        let config = GatewayConfig::default();
        Self {
            inner: Arc::new(Inner {
                tenant_resolver,
                audit: Some(audit),
                ..Self::test_default_inner(None, &config)
            }),
        }
    }

    /// 测试支撑装配（ADR 0004 ③ 审计写限流）：[`with_resolver_and_audit`](Self::with_resolver_and_audit)
    /// 之上再注入 `rate_limiter`，验 `POST /v1/audit/sandbox` 走 per-vkey RPM 防刷闸（429）。
    /// 同样 `#[doc(hidden)]`（测试支撑，非生产装配入口）。
    #[doc(hidden)]
    pub fn with_resolver_audit_ratelimit(
        tenant_resolver: Option<Arc<dyn TenantResolver>>,
        audit: Arc<dyn AuditSink>,
        rate_limiter: Arc<dyn RateLimitGate>,
    ) -> Self {
        let config = GatewayConfig::default();
        Self {
            inner: Arc::new(Inner {
                tenant_resolver,
                rate_limiter: Some(rate_limiter),
                audit: Some(audit),
                ..Self::test_default_inner(None, &config)
            }),
        }
    }

    /// 测试支撑装配（B2 实时路由模式开关 happy-path 验收）：在 [`with_audit_and_admin_token`](Self::with_audit_and_admin_token)
    /// 基础上**额外配 `routing_policies_path`**（指向一份临时策略文件），使 `get_routing`/`set_routing_mode`
    /// 走「已配」分支——PUT 改文件 → `reload_router` 热重建生效 → 强制落审计 `Ok`，GET 读现状。
    /// **非 `#[cfg(test)]`**——集成测试需可见以注入 `CapturingAuditSink` + 临时策略文件。
    ///
    /// `embedder = None`（与 `with_audit_and_admin_token` 同），故策略文件须为**纯条件档**（无活跃语义），
    /// 否则 PUT 后 `reload_router` 因缺 embedder 失败回滚（语义档热换的失败路径已由 state 单测覆盖）。
    /// router 初始 `None`：GET 直读文件、PUT 后 `reload_router` 据 `routing_policies_path` 重建并热换。
    pub fn with_routing_audit_admin(
        routing_policies_path: impl Into<PathBuf>,
        audit: Arc<dyn AuditSink>,
        admin_token: impl Into<String>,
        admin_actor: Option<String>,
    ) -> Self {
        let config = GatewayConfig::default();
        Self {
            inner: Arc::new(Inner {
                admin_tokens: AdminTokens::single_superadmin(admin_token),
                admin_actor,
                audit: Some(audit),
                routing_policies_path: Some(routing_policies_path.into()),
                ..Self::test_default_inner(None, &config)
            }),
        }
    }

    /// 测试支撑装配（P1 账本读侧验收）：注入 mock [`UsageReader`] + admin token（+ 可选 actor）。
    /// **非 `#[cfg(test)]`**——集成测试需可见以注入 mock reader；无内核/库依赖、全程离线。
    /// token 经 `single_superadmin`（超管自然 ≥auditor 可达只读端点）。
    pub fn with_usage_and_admin_token(
        usage: Arc<dyn UsageReader>,
        admin_token: impl Into<String>,
        admin_actor: Option<String>,
    ) -> Self {
        let config = GatewayConfig::default();
        Self {
            inner: Arc::new(Inner {
                admin_tokens: AdminTokens::single_superadmin(admin_token),
                admin_actor,
                usage: Some(usage),
                ..Self::test_default_inner(None, &config)
            }),
        }
    }

    /// 测试装配（vkey 自查用量端点 `GET /v1/usage` 验收）：mock [`TenantResolver`]（vkey 鉴权）+
    /// 读侧 [`UsageReader`]（用量/成本）同在。**非 `#[cfg(test)]`**——集成测试需可见以注入 mock；
    /// 无 admin token（vkey 平面不走 admin 门）、无内核/库依赖、全程离线。
    pub fn with_resolver_and_usage(
        resolver: Arc<dyn TenantResolver>,
        usage: Arc<dyn UsageReader>,
    ) -> Self {
        let config = GatewayConfig::default();
        Self {
            inner: Arc::new(Inner {
                tenant_resolver: Some(resolver),
                usage: Some(usage),
                ..Self::test_default_inner(None, &config)
            }),
        }
    }

    /// 测试装配（企业 P1 v1 端点离线验收，plan W4/W5/W6）：`TenantResolver`（profile/events 的
    /// vkey 鉴权；join 不用）、[`TenantAdmin`] mock（兑换/档案/摄取）、join 限流闸（小限值验 429）、
    /// 推理限流闸（events RPM 路径）四项**均可选**——按用例需要组合，缺省走 test_default_inner。
    /// `external_origin` 可注入（join 响应 profile.url 生成源验收）。
    #[doc(hidden)]
    pub fn with_enterprise_test_stack(
        resolver: Option<Arc<dyn TenantResolver>>,
        tenant_admin: Option<Arc<dyn TenantAdmin>>,
        join_gate: Option<Arc<crate::ingress::JoinRateLimiter>>,
        rate_limiter: Option<Arc<dyn RateLimitGate>>,
        external_origin: Option<String>,
    ) -> Self {
        let config = GatewayConfig::default();
        Self {
            inner: Arc::new(Inner {
                tenant_resolver: resolver,
                tenant_admin,
                join_gate: join_gate
                    .unwrap_or_else(|| Arc::new(crate::ingress::JoinRateLimiter::default())),
                rate_limiter,
                external_origin,
                ..Self::test_default_inner(None, &config)
            }),
        }
    }

    /// 测试装配（F4.6 对账 + ADR 0017 图像补价）：用量读侧 + **能力 resolver**（含内置 override 价表）。
    /// `with_usage_and_admin_token` 的 `capability_resolver=None` 使 `pricing_for`/`override_pricing_for`
    /// 恒 `None`（重算不出价）；本构造器注入 resolver，供 `get_reconcile` 验「genmedia 出图行经空 provider
    /// override 命中价 → 可对账（非 `Unresolvable`）」与「chat failover 同形行无 override 仍 `Unresolvable`」。
    #[cfg(test)]
    pub fn with_usage_resolver_and_admin_token(
        usage: Arc<dyn UsageReader>,
        capability_resolver: Arc<fflocore_discovery::resolver::Resolver>,
        admin_token: impl Into<String>,
    ) -> Self {
        let config = GatewayConfig::default();
        Self {
            inner: Arc::new(Inner {
                admin_tokens: AdminTokens::single_superadmin(admin_token),
                usage: Some(usage),
                capability_resolver: Some(Arc::new(ArcSwap::new(capability_resolver))),
                ..Self::test_default_inner(None, &config)
            }),
        }
    }

    /// 测试支撑装配（P3 租户治理读侧验收）：注入 mock [`TenantAdmin`] + admin token（+ 可选 actor）。
    /// **非 `#[cfg(test)]`**——集成测试需可见以注入 mock；无内核/库依赖、全程离线。
    /// token 经 `single_superadmin`（超管自然 ≥operator 可达租户读端点）。
    /// `rate_limiter`：可选注入限流闸（限流只读视图验收用）；`Some` 时同步置 `rate_limiter_degraded`
    /// 为「未降级」标志，使 [`rate_limiter_status`](Self::rate_limiter_status) 返回 `ok`（镜像生产
    /// bootstrap：限流闸与降级标志成对装配）。
    pub fn with_tenant_admin_and_admin_token(
        tenant_admin: Arc<dyn TenantAdmin>,
        admin_token: impl Into<String>,
        admin_actor: Option<String>,
        rate_limiter: Option<Arc<dyn RateLimitGate>>,
    ) -> Self {
        let config = GatewayConfig::default();
        let rate_limiter_degraded = rate_limiter
            .as_ref()
            .map(|_| Arc::new(std::sync::atomic::AtomicBool::new(false)));
        Self {
            inner: Arc::new(Inner {
                rate_limiter,
                rate_limiter_degraded,
                admin_tokens: AdminTokens::single_superadmin(admin_token),
                admin_actor,
                tenant_admin: Some(tenant_admin),
                ..Self::test_default_inner(None, &config)
            }),
        }
    }

    /// 测试支撑装配（P3b.3 GDPR 删除路由验收）：注入 mock GDPR eraser + 审计 sink + admin token。
    /// **非 `#[cfg(test)]`**——集成测试（`tests/`）需可见以注入 `CapturingEraser`/`CapturingAuditSink`；
    /// 无内核/库依赖、全程离线。与 [`with_audit_and_admin_token`](Self::with_audit_and_admin_token) 同款，
    /// 额外注入 GDPR eraser。`gdpr=None` 模拟「未配留存但审计已启用」（验 409 仍留痕）。
    pub fn with_gdpr_audit_admin(
        gdpr: Option<Arc<dyn RetentionEraser>>,
        audit: Arc<dyn AuditSink>,
        admin_token: impl Into<String>,
        admin_actor: Option<String>,
    ) -> Self {
        let config = GatewayConfig::default();
        Self {
            inner: Arc::new(Inner {
                admin_tokens: AdminTokens::single_superadmin(admin_token),
                admin_actor,
                audit: Some(audit),
                gdpr,
                ..Self::test_default_inner(None, &config)
            }),
        }
    }

    /// 测试装配：注入 P5.1 读取层 reader + 审计 sink + admin(superadmin) token。**非 `#[cfg(test)]`**——
    /// `tests/` 集成测试需可见以注入 mock reader + CapturingAuditSink。`_content_read_token` 仅为调用方兼容
    /// 保留并**忽略**——静态 content-read token 已废弃（migration 0015，内容读改走审批动态 break-glass key）。
    pub fn with_reader_audit_admin(
        reader: Arc<dyn RetentionReader>,
        audit: Arc<dyn AuditSink>,
        admin_token: impl Into<String>,
        _content_read_token: impl Into<String>,
    ) -> Self {
        let config = GatewayConfig::default();
        let admin_tokens = AdminTokens::from_config(&GatewayConfig {
            admin_token_superadmin: Some(admin_token.into()),
            ..GatewayConfig::default()
        });
        Self {
            inner: Arc::new(Inner {
                admin_tokens,
                audit: Some(audit),
                reader: Some(reader),
                ..Self::test_default_inner(None, &config)
            }),
        }
    }

    /// 测试装配：注入 P5.2a 导出 exporter + opt-in 授权集 + 审计 sink + admin token
    /// （验 GET /admin/retention/{org}/export：opt-in 门 403 / 导出 200 / 落 retention.export 审计）。
    /// **非 `#[cfg(test)]`**——`tests/` 集成测试需可见以注入 mock exporter + opt-in 集 + CapturingAuditSink。
    pub fn with_exporter_optin_audit_admin(
        exporter: Arc<dyn ExtractionExporter>,
        opted_in_orgs: impl IntoIterator<Item = String>,
        audit: Arc<dyn AuditSink>,
        admin_token: impl Into<String>,
    ) -> Self {
        let config = GatewayConfig::default();
        Self {
            inner: Arc::new(Inner {
                admin_tokens: AdminTokens::single_superadmin(admin_token),
                audit: Some(audit),
                extraction_exporter: Some(exporter),
                mining_optin: ArcSwap::from_pointee(MiningOptInPolicy::new(opted_in_orgs)),
                ..Self::test_default_inner(None, &config)
            }),
        }
    }

    /// 测试装配：注入 P5.2b 去重 analyzer + opt-in 授权集 + 审计 sink + admin token
    /// （验 GET /admin/retention/{org}/dedup：opt-in 门 403 / 报告 200 / 落 retention.dedup 审计）。
    /// **非 `#[cfg(test)]`**——`tests/` 集成测试需可见以注入 mock analyzer + opt-in 集 + CapturingAuditSink。
    pub fn with_dedup_optin_audit_admin(
        analyzer: Arc<dyn DedupAnalyzer>,
        opted_in_orgs: impl IntoIterator<Item = String>,
        audit: Arc<dyn AuditSink>,
        admin_token: impl Into<String>,
    ) -> Self {
        let config = GatewayConfig::default();
        Self {
            inner: Arc::new(Inner {
                admin_tokens: AdminTokens::single_superadmin(admin_token),
                audit: Some(audit),
                dedup_analyzer: Some(analyzer),
                mining_optin: ArcSwap::from_pointee(MiningOptInPolicy::new(opted_in_orgs)),
                ..Self::test_default_inner(None, &config)
            }),
        }
    }

    /// 测试装配：mock 内核 + （可选）mock 解析器 + 注入 guardrail 链（P3④ ingress 验收：pre 脱敏 / post / block）。
    /// **非 `#[cfg(test)]`**——ingress lib 测试 + `tests/` 集成测试均需可见以注入 mock 链。与
    /// `with_kernel_resolver_retention`（`#[cfg(test)]`，故此处不作 intra-doc 链接）同源，额外把 `guardrail` 置为注入的链。
    pub fn with_kernel_resolver_guardrail(
        kernel: Option<Arc<dyn ReliabilityKernel>>,
        resolver: Option<Arc<dyn TenantResolver>>,
        guardrail: Arc<dyn fflocore_guardrail::GuardrailChain>,
    ) -> Self {
        let config = GatewayConfig::default();
        Self {
            inner: Arc::new(Inner {
                tenant_resolver: resolver,
                guardrail: Some(guardrail),
                ..Self::test_default_inner(kernel, &config)
            }),
        }
    }

    /// 测试装配：guardrail + metering + rate limiter 的组合接缝，用于验证输出拦截仍完成计量结算。
    #[cfg(test)]
    pub fn with_kernel_resolver_guardrail_metering_ratelimit(
        kernel: Option<Arc<dyn ReliabilityKernel>>,
        resolver: Option<Arc<dyn TenantResolver>>,
        guardrail: Arc<dyn fflocore_guardrail::GuardrailChain>,
        metering: Arc<dyn MeteringSink>,
        rate_limiter: Arc<dyn RateLimitGate>,
    ) -> Self {
        let config = GatewayConfig::default();
        Self {
            inner: Arc::new(Inner {
                tenant_resolver: resolver,
                guardrail: Some(guardrail),
                metering: Some(metering),
                rate_limiter: Some(rate_limiter),
                ..Self::test_default_inner(kernel, &config)
            }),
        }
    }

    /// 测试装配：mock 内核 + （可选）mock 解析器 + 注入 L3 router（P3③ ingress 接缝验收：reroute/shadow/
    /// effective model 贯通）。**非 `#[cfg(test)]`**——ingress lib 测试 + `tests/` 集成测试均需可见。与
    /// [`with_kernel_resolver_guardrail`](Self::with_kernel_resolver_guardrail) 同源，额外把 `router` 置为注入的路由器。
    pub fn with_kernel_resolver_router(
        kernel: Option<Arc<dyn ReliabilityKernel>>,
        resolver: Option<Arc<dyn TenantResolver>>,
        router: Arc<dyn fflocore_routing::Router>,
    ) -> Self {
        let config = GatewayConfig::default();
        Self {
            inner: Arc::new(Inner {
                tenant_resolver: resolver,
                router: ArcSwap::from_pointee(RouterSlot {
                    router: Some(router),
                }),
                ..Self::test_default_inner(kernel, &config)
            }),
        }
    }

    /// 测试装配：mock 内核 + strip 灰度开关 + 注入 discovery capability resolver（A2 验收：
    /// overrides.toml 的 `reasoning_replay` 覆写贯通到 `KernelRequest.strip_decision`）。
    /// **非 `#[cfg(test)]`**——同 [`with_kernel_resolver_router`](Self::with_kernel_resolver_router) 理由。
    pub fn with_kernel_strip_resolver(
        kernel: Option<Arc<dyn ReliabilityKernel>>,
        strip_reasoning_history: bool,
        capability_resolver: Arc<fflocore_discovery::resolver::Resolver>,
    ) -> Self {
        let config = GatewayConfig::default();
        Self {
            inner: Arc::new(Inner {
                strip_reasoning_history,
                capability_resolver: Some(Arc::new(ArcSwap::new(capability_resolver))),
                ..Self::test_default_inner(kernel, &config)
            }),
        }
    }

    /// 测试装配（ADR 0017 切片1b）：注入生成子系统 + 可选租户解析器 / 计量 / 审计 sink，供
    /// `/v1/genmedia/*` 端点 wiremock 网关级验收（假 Gemini 上游 + 假 S3）。kernel 留 None——生成面旁路
    /// kernel，端点不触推理。
    #[cfg(test)]
    pub fn with_genmedia(
        resolver: Option<Arc<dyn TenantResolver>>,
        genmedia: Option<Arc<GenMediaState>>,
        metering: Option<Arc<dyn MeteringSink>>,
        audit: Option<Arc<dyn AuditSink>>,
    ) -> Self {
        let config = GatewayConfig::default();
        Self {
            inner: Arc::new(Inner {
                tenant_resolver: resolver,
                metering,
                audit,
                genmedia: ArcSwapOption::new(genmedia),
                ..Self::test_default_inner(None, &config)
            }),
        }
    }
}
