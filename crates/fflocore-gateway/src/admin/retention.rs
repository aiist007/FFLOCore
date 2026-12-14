//! `admin::retention` —— 从 admin.rs 按域拆出，承载内容留存读写与 GDPR 删除任务。
use super::*;

/// 出参：GDPR 删除概览（删除范围 + 级联删的 S3 对象数）。
#[derive(Debug, Serialize)]
pub struct RetentionDeleteResponse {
    /// 删除范围：`tenant`（整租户）/ `trace`（单次推理）。
    pub scope: &'static str,
    pub org_id: String,
    /// trace 级删时为 `Some(trace_id)`，租户级删为 `None`。
    pub trace_id: Option<String>,
    /// 级联删除的 S3 对象数（未配 S3 / metadata 档 → 0）。
    pub s3_objects_deleted: usize,
    pub note: String,
}

/// 租户级删除 query 参数：`?hard=true` → 硬擦除（`mutations_sync=2` 即时物理重写 part，重 IO，ADR 0003 D6）；
/// 默认 lightweight DELETE（掩码即合规，后台 merge 物理清除）。
#[derive(Debug, Default, Deserialize)]
pub struct RetentionDeleteParams {
    #[serde(default)]
    pub hard: bool,
}

/// 在独立 task 中执行不可逆擦除，并在擦除结束后追加 finished 审计。
///
/// handler 只持有该 task 的 JoinHandle；即使外层 `TimeoutLayer` 或客户端断连丢掉 handler
/// future，已 spawn 的擦除仍继续，避免 S3 半删、CH 未删且无审计的半执行状态。
async fn run_detached_erase<F>(
    state: AppState,
    org: String,
    target: String,
    actor: String,
    erase: F,
) -> Result<fflocore_retention::EraseSummary, fflocore_retention::RetentionError>
where
    F: std::future::Future<
            Output = Result<fflocore_retention::EraseSummary, fflocore_retention::RetentionError>,
        > + Send
        + 'static,
{
    tokio::spawn(async move {
        let result = erase.await;
        // 审计 2026-09-23 F-03：擦除成功后清 L0 精确缓存该 org 前缀——CH/S3 已清而 Redis 缓存条目
        // 在 TTL 内仍可命中返回被「擦除」的内容。失败 fail-open（内部已 warn），不影响擦除结果。
        if result.is_ok()
            && let Some(cache) = state.exact_cache()
        {
            cache.purge_org(&org).await;
        }
        let audit_result = match &result {
            Ok(_) => AuditResult::Ok,
            Err(e) => AuditResult::Error(e.to_string()),
        };
        audit_org_action(
            &state,
            &org,
            "retention.delete",
            Some(format!("{target} phase=finished")),
            audit_result,
            &actor,
        )
        .await;
        result
    })
    .await
    .map_err(|e| {
        fflocore_retention::RetentionError::Transport(format!("GDPR 擦除 task 异常结束: {e}"))
    })?
}

/// `DELETE /admin/retention/{org}`：按**租户**删内容留存（CH 元数据 + S3 大对象级联，被遗忘权全量）。
///
/// GDPR 强权动作：经 admin bearer 门（[`crate::admin_auth`]）+ 删除开始/结束均落 P2b.5 审计
///（`action=retention.delete`，target 附 `phase=started|finished`；硬擦除附 `mode=hard`）。实际删除
/// 在独立 task 执行，避免全局 HTTP 超时或客户端断连截断不可逆操作。未配留存（无 CH）→ 409。
pub async fn delete_tenant_retention(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path(org): Path<String>,
    Query(params): Query<RetentionDeleteParams>,
) -> Result<Json<RetentionDeleteResponse>, AdminError> {
    // target 先算（409 未配源留痕与正常路径共用，编码删除范围 + 模式，便于合规检索）。
    let target = if params.hard {
        format!("org={org} mode=hard")
    } else {
        format!("org={org}")
    };
    // 未配留存：privileged 删除**尝试**仍须留痕（与 reload 的未配源审计一致，codex/对抗 P2）——
    // 审计完再回 409，绝不让一次特权删除请求无审计痕迹。
    let Some(eraser) = state.gdpr() else {
        audit_org_action(
            &state,
            &org,
            "retention.delete",
            Some(target),
            AuditResult::Error("retention 未配置（无 FFLOCORE_CLICKHOUSE_URL）".to_string()),
            actor.as_str(),
        )
        .await;
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "网关未配置内容留存（FFLOCORE_CLICKHOUSE_URL），无可删除的留存数据。".to_string(),
        ));
    };
    // 先留 started 审计，再 spawn 不可逆操作；handler 被取消时 task 仍会继续并落 finished。
    audit_org_action(
        &state,
        &org,
        "retention.delete",
        Some(format!("{target} phase=started")),
        AuditResult::Ok,
        actor.as_str(),
    )
    .await;
    let org_for_task = org.clone();
    let actor_for_task = actor.as_str().to_string();
    let state_for_task = state.clone();
    let eraser_for_task = eraser.clone();
    let hard = params.hard;
    let result = run_detached_erase(
        state_for_task,
        org_for_task.clone(),
        target,
        actor_for_task,
        async move {
            if hard {
                eraser_for_task.hard_erase_tenant(&org_for_task).await
            } else {
                eraser_for_task.erase_tenant(&org_for_task).await
            }
        },
    )
    .await;
    match result {
        Ok(summary) => Ok(Json(RetentionDeleteResponse {
            scope: "tenant",
            org_id: org,
            trace_id: None,
            s3_objects_deleted: summary.s3_objects_deleted,
            note: if params.hard {
                "已硬擦除该租户全部内容留存（CH 物理擦除 + S3 大对象级联，被遗忘权）。".to_string()
            } else {
                "已删除该租户全部内容留存（CH 元数据 + S3 大对象级联，被遗忘权）。".to_string()
            },
        })),
        // 删除失败（CH/S3 不可达等）：按下游不可用语义回 502，已落 Error 审计。
        Err(e) => Err(map_retention_err("留存删除失败", e)),
    }
}

/// `DELETE /admin/retention/{org}/{trace}`：按**单次推理（trace）**删内容留存（org 隔离）。
///
/// 同租户级，但谓词带 trace_id（**必带 org_id 守隔离**，绝不退化整租户删）；落审计 target=`org=<org> trace=<trace>`。
pub async fn delete_trace_retention(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path((org, trace)): Path<(String, String)>,
) -> Result<Json<RetentionDeleteResponse>, AdminError> {
    let target = format!("org={org} trace={trace}");
    // 未配留存：特权删除尝试仍留痕再回 409（同租户级，codex/对抗 P2）。
    let Some(eraser) = state.gdpr() else {
        audit_org_action(
            &state,
            &org,
            "retention.delete",
            Some(target),
            AuditResult::Error("retention 未配置（无 FFLOCORE_CLICKHOUSE_URL）".to_string()),
            actor.as_str(),
        )
        .await;
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "网关未配置内容留存（FFLOCORE_CLICKHOUSE_URL），无可删除的留存数据。".to_string(),
        ));
    };
    // 与租户级删除相同：started 先落，擦除放入独立 task，finished 在 task 内落。
    audit_org_action(
        &state,
        &org,
        "retention.delete",
        Some(format!("{target} phase=started")),
        AuditResult::Ok,
        actor.as_str(),
    )
    .await;
    let org_for_task = org.clone();
    let trace_for_task = trace.clone();
    let state_for_task = state.clone();
    let eraser_for_task = eraser.clone();
    let result = run_detached_erase(
        state_for_task,
        org_for_task.clone(),
        target,
        actor.as_str().to_string(),
        async move {
            eraser_for_task
                .erase_trace(&org_for_task, &trace_for_task)
                .await
        },
    )
    .await;
    match result {
        Ok(summary) => Ok(Json(RetentionDeleteResponse {
            scope: "trace",
            org_id: org,
            trace_id: Some(trace),
            s3_objects_deleted: summary.s3_objects_deleted,
            note: "已删除该 trace 的内容留存（CH 行 + S3 大对象级联，被遗忘权）。".to_string(),
        })),
        // 空 trace 守卫（§4 P2「key 共删」）：客户端错误，回 400 而非 502（map_retention_err 恒 502）。
        Err(fflocore_retention::RetentionError::InvalidScope(msg)) => Err(AdminError::with_status(
            StatusCode::BAD_REQUEST,
            format!("留存删除作用域非法：{msg}。"),
        )),
        Err(e) => Err(map_retention_err("留存删除失败", e)),
    }
}

// ──────────────────────────────────────────────────────────────────────────
// P5.1 数据资产读取层 —— GET /admin/retention/*（auditor tier，读取/检索/回放留存语料）。
// 与 superadmin tier 的 DELETE /admin/retention/* 同前缀、方法+tier 区分共存。
// 三端点**全部** org-scoped 落审计（用户拍板③：元数据检索也记；回放无论如何必记）。
// ──────────────────────────────────────────────────────────────────────────

/// org-scoped 留存读审计（用户拍板③，ADR 0016 §6.3 / 0014 D-PRIV）。`org_id=Some(org)` → 进
/// `GET /admin/audit/{org}`，该 org 的 auditor 可见「谁读过本租户语料」。`actor` 由调用方给定——元数据/聚合
/// 读（summary/export）标 `<admin_actor>:<role>`（问责到角色，对齐 delete）；**内容读（检索/读记录/回放）走
/// break-glass，标 `<admin_actor>:break-glass`**（ADR 0014 D-PRIV：内容读取非常驻角色能力，须显式留痕谁破窗）。
pub(crate) async fn audit_retention_read(
    state: &AppState,
    action: &str,
    org: &str,
    target: String,
    result: AuditResult,
    actor: &str,
) {
    if let Some(audit) = state.audit() {
        let ev = AuditEvent {
            org_id: Some(org.to_string()),
            actor: actor.to_string(),
            action: action.to_string(),
            target: Some(target),
            result,
        };
        if let Err(e) = audit.record(ev).await {
            tracing::warn!(error = %e, action, "留存读审计落库失败（读已执行）");
        }
    }
}

/// break-glass 内容读取的审计 actor（ADR 0014 D-PRIV）：`<admin_actor>:break-glass`。Step 1 无身份层，
/// 持 content-read token 者统一记为 break-glass（「谁破窗」精确到具体人随 Step 2 租户身份层补）。
fn break_glass_actor(state: &AppState) -> String {
    format!("{}:break-glass", state.admin_actor())
}

/// 内容读取的审计 actor（ADR 0015 Step 2c→Owner 直读）：内容路由有两条放行路径，来源不同——
/// - **平台 break-glass**（中间件挂 [`ContentReadGrant`](crate::admin_auth::ContentReadGrant)）：标
///   `<admin_actor>:break-glass`（D-PRIV，记「谁破窗」）。
/// - **租户 Owner 直读本组织**（中间件挂 [`AdminActor`](crate::admin_auth::AdminActor)=`tenant:<org>:owner:<label>`）：
///   如实记 owner——读自有组织数据非破窗，不该误标 break-glass。
///
/// 中间件 `admin_authz` 放行内容路由时必插入二者之一；都缺 = 逻辑不可达，回 fail-closed 占位串（宁可
/// 落一条可疑审计、绝不静默漏审计）。
pub(crate) fn content_read_actor(
    state: &AppState,
    break_glass: Option<&crate::admin_auth::ContentReadGrant>,
    owner_actor: Option<&crate::admin_auth::AdminActor>,
) -> String {
    if let Some(grant) = break_glass {
        // 平台 break-glass：标到「谁破窗」= 颁发 key 绑定的请求者（migration 0015，0009 注释预留的「按请求者」落地）；
        // 无请求者（理论不达）→ 回退通用 `<admin_actor>:break-glass`。
        match &grant.0 {
            Some(requester) => format!("break-glass:{requester}"),
            None => break_glass_actor(state),
        }
    } else if let Some(a) = owner_actor {
        a.as_str().to_string()
    } else {
        format!("{}:content-read-unknown", state.admin_actor())
    }
}

/// `GET /admin/retention/{org}` 的可选检索过滤（全部收窄维 + keyset 游标 + limit）。
#[derive(Debug, Default, Deserialize)]
pub struct RetentionSearchParams {
    pub team_id: Option<String>,
    pub project_id: Option<String>,
    pub virtual_key_id: Option<String>,
    pub model: Option<String>,
    pub provider: Option<String>,
    /// CH 时间串闭区间（`YYYY-MM-DD HH:MM:SS.mmm` 或 ISO）。
    pub from_ts: Option<String>,
    pub to_ts: Option<String>,
    pub limit: Option<u32>,
    /// keyset 续传：上页 `next_cursor` 的两段（须成对给）。
    pub cursor_ts: Option<String>,
    pub cursor_trace_id: Option<String>,
}

impl RetentionSearchParams {
    fn into_query(self, org: String) -> RecordQuery {
        let cursor = match (self.cursor_ts, self.cursor_trace_id) {
            (Some(ts), Some(trace_id)) => Some(Cursor { ts, trace_id }),
            _ => None,
        };
        let mut q = RecordQuery::new(org);
        q.team_id = self.team_id;
        q.project_id = self.project_id;
        q.virtual_key_id = self.virtual_key_id;
        q.model = self.model;
        q.provider = self.provider;
        q.from_ts = self.from_ts;
        q.to_ts = self.to_ts;
        if let Some(l) = self.limit {
            q.limit = l;
        }
        q.cursor = cursor;
        q
    }
}

/// `GET /admin/retention/{org}/summary` 查询参数（B3）：复用检索的全部收窄维（无分页语义）+ 桶粒度。
#[derive(Debug, serde::Deserialize)]
pub struct RetentionSummaryParams {
    pub team_id: Option<String>,
    pub project_id: Option<String>,
    pub virtual_key_id: Option<String>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub from_ts: Option<String>,
    pub to_ts: Option<String>,
    /// 时序桶粒度：`hour`（默认）| `day`（沪日界，reader 侧钉死 Asia/Shanghai）。
    pub bucket: Option<Bucket>,
}

impl RetentionSummaryParams {
    fn into_query(self, org: String) -> SummaryQuery {
        let mut scope = RecordQuery::new(org);
        scope.team_id = self.team_id;
        scope.project_id = self.project_id;
        scope.virtual_key_id = self.virtual_key_id;
        scope.model = self.model;
        scope.provider = self.provider;
        scope.from_ts = self.from_ts;
        scope.to_ts = self.to_ts;
        SummaryQuery {
            scope,
            bucket: self.bucket.unwrap_or(Bucket::Hour),
        }
    }
}

/// `GET /admin/retention-config`（B4a）只读内省出参。档位策略 + 挖掘 opt-in + guardrail PII 状态。
/// 较 spec 原型多带 `guardrail.default_pii_active`（默认档 guardrail 是否开 PII）——前端算「full 档却
/// 无 PII 脱敏」警告须知默认值（未列覆盖的 org 适用默认）。全为配置意图快照，无任何用户内容。
#[derive(Debug, Serialize)]
pub struct RetentionConfigResponse {
    /// 默认留存档位（off|metadata|full）。
    pub default_tier: String,
    /// per-org 档位覆盖（已按 org_id 排序）。
    pub overrides: Vec<TierOverrideView>,
    /// 已 opt-in P5 挖掘的 org_id（已排序）。**与档位解耦**。
    pub mining_optin: Vec<String>,
    /// guardrail PII 脱敏状态（默认 + per-org 覆盖）。
    pub guardrail: GuardrailConfigView,
}

#[derive(Debug, Serialize)]
pub struct TierOverrideView {
    pub org_id: String,
    pub tier: String,
}

#[derive(Debug, Serialize)]
pub struct GuardrailConfigView {
    /// 默认 guardrail 是否启用 PII 脱敏（pii_mode≠off）。`false` 含「未配 guardrail」。
    pub default_pii_active: bool,
    /// per-org guardrail PII 覆盖（已按 org_id 排序）。
    pub overrides: Vec<GuardrailOverrideView>,
}

#[derive(Debug, Serialize)]
pub struct GuardrailOverrideView {
    pub org_id: String,
    pub pii_active: bool,
}

/// `GET /admin/retention-config`（B4a）：留存配置只读内省。无 org 参数（全局视图）。auditor 档；**不落审计**
/// （配置元数据读，对齐 `get_models`/`get_live_models` 口径——非用户内容、非检索/回放/导出/删除）。
/// B4b 后改为**活态**：档位/opt-in 反映运行时热切的现行值（见 [`live_retention_config`]）；guardrail PII
/// 状态仍取 boot 快照（M4 不热切 guardrail）。
pub async fn get_retention_config(State(state): State<AppState>) -> Json<RetentionConfigResponse> {
    Json(live_retention_config(&state))
}

/// 一条生成模型的计费与关键能力元数据检查结果。
///
/// 生成模型不走普通 chat 的模型白名单，因此设置页保存模型时必须在这里确认：
/// 计费字段命中该 family 的真实量纲、价格来源可追溯、以及上游声明了网关实际使用的输入/输出模态。
#[derive(Debug, Clone, Serialize)]
pub struct GenMediaModelMetadata {
    pub model: String,
    pub ready: bool,
    pub pricing_ready: bool,
    pub performance_ready: bool,
    /// 缺口键：pricing / pricing_dimension / output_price / pricing_source（官方来源/日期） /
    /// input_modalities / output_modalities / context_window。
    pub missing: Vec<String>,
    pub pricing: Option<fflocore_discovery::Pricing>,
    pub context_window: Option<u32>,
    pub max_output: Option<u32>,
    pub modalities_in: Vec<String>,
    pub modalities_out: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
struct GenMediaMetadataSpec {
    /// 具名 provider 用于取官方能力种子；价格始终另按空 provider 查，和 genmedia 计量 sink 一致。
    capability_provider: &'static str,
    billing_dimension: BillingDimension,
    expected_output_modality: &'static str,
    requires_context_window: bool,
    official_source_url: &'static str,
}

fn genmedia_metadata_spec(provider: &str) -> Option<GenMediaMetadataSpec> {
    Some(match provider {
        "gemini" => GenMediaMetadataSpec {
            capability_provider: "google",
            billing_dimension: BillingDimension::Token,
            expected_output_modality: "image",
            requires_context_window: true,
            official_source_url: "https://ai.google.dev/gemini-api/docs/image-generation",
        },
        "sensenova" => GenMediaMetadataSpec {
            capability_provider: "sensenova",
            billing_dimension: BillingDimension::Token,
            expected_output_modality: "image",
            requires_context_window: true,
            official_source_url: "https://www.sensenova.cn/models",
        },
        "seedance" => GenMediaMetadataSpec {
            capability_provider: "",
            billing_dimension: BillingDimension::Token,
            expected_output_modality: "video",
            // Seedance task API 的网关契约是 prompt/首帧/分辨率/时长，不是 chat context_window。
            requires_context_window: false,
            official_source_url: "https://www.volcengine.com/product/ark",
        },
        "veo" => GenMediaMetadataSpec {
            capability_provider: "google",
            billing_dimension: BillingDimension::PerSecond { has_duration: true },
            expected_output_modality: "video",
            requires_context_window: true,
            official_source_url: "https://ai.google.dev/gemini-api/docs/video",
        },
        "mimo" => GenMediaMetadataSpec {
            capability_provider: "mimo",
            billing_dimension: BillingDimension::PerCharacter,
            expected_output_modality: "audio",
            requires_context_window: true,
            official_source_url: "https://platform.xiaomimimo.com/docs/zh-CN/integration/roocode",
        },
        _ => return None,
    })
}

/// 生成类模型的官网能力/价格来源链接。价格条目自身还会带具体 `pricing.source_url`。
pub(crate) fn genmedia_metadata_source_url(provider: &str) -> &'static str {
    genmedia_metadata_spec(provider)
        .map(|s| s.official_source_url)
        .unwrap_or("")
}

/// 计算一组生成模型的元数据完整性。
///
/// `context_window` 只对仍以 token/context 约束表达输入的模型要求；Seedance 的 task API 没有这个
/// chat 字段，不能为了让检查“看起来完整”而臆造。Veo/TTS 的计费轴分别是每秒/每字符，不能拿 token
/// 价格冒充可计费信号。
pub(crate) fn genmedia_model_metadata(
    provider: &str,
    models: &[String],
    resolver: &Resolver,
) -> Vec<GenMediaModelMetadata> {
    let Some(spec) = genmedia_metadata_spec(provider) else {
        return models
            .iter()
            .map(|model| GenMediaModelMetadata {
                model: model.clone(),
                ready: false,
                pricing_ready: false,
                performance_ready: false,
                missing: vec!["provider".to_string()],
                pricing: None,
                context_window: None,
                max_output: None,
                modalities_in: Vec::new(),
                modalities_out: Vec::new(),
            })
            .collect();
    };

    models
        .iter()
        .map(|model| {
            let capability = resolver.resolve(spec.capability_provider, model).capability;
            // genmedia 旁路的 provider 在预算/sink 中是 None，故这里也必须查空键，不能只看具名能力。
            let pricing = resolver.resolve("", model).capability.pricing;
            let mut missing = Vec::new();

            let pricing_ready = match pricing.as_ref() {
                None => {
                    missing.push("pricing".to_string());
                    false
                }
                Some(p) => {
                    let dimension_ready = dimension_priceable(&spec.billing_dimension, p);
                    if !dimension_ready {
                        missing.push("pricing_dimension".to_string());
                    }
                    // 生成结果是必然发生的主要成本；只有 input 价而没有 output/按秒/按字符价，
                    // 仍属于不完整价目，不能让它通过设置页预检。
                    let output_price_ready = match spec.billing_dimension {
                        BillingDimension::Token => p.output.is_some(),
                        BillingDimension::PerSecond { .. } => p.output_per_second.is_some(),
                        BillingDimension::PerCharacter => p.output_per_character.is_some(),
                    };
                    if !output_price_ready {
                        missing.push("output_price".to_string());
                    }
                    let source_ready = matches!(
                        p.provenance,
                        fflocore_discovery::PriceProvenance::NativeOfficial
                            | fflocore_discovery::PriceProvenance::ClosedLoopProbe
                    ) && p
                        .source_url
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty())
                        && p.as_of.as_deref().is_some_and(|s| !s.trim().is_empty());
                    if !source_ready {
                        missing.push("pricing_source".to_string());
                    }
                    dimension_ready && output_price_ready && source_ready
                }
            };

            let input_ready = capability.modalities_in.iter().any(|m| m == "text");
            if !input_ready {
                missing.push("input_modalities".to_string());
            }
            let output_modality_ready = capability
                .modalities_out
                .iter()
                .any(|m| m == spec.expected_output_modality);
            if !output_modality_ready {
                missing.push("output_modalities".to_string());
            }
            let context_ready =
                !spec.requires_context_window || capability.context_window.is_some();
            if !context_ready {
                missing.push("context_window".to_string());
            }
            let performance_ready = input_ready && output_modality_ready && context_ready;

            GenMediaModelMetadata {
                model: model.clone(),
                ready: pricing_ready && performance_ready,
                pricing_ready,
                performance_ready,
                missing,
                pricing,
                context_window: capability.context_window,
                max_output: capability.max_output,
                modalities_in: capability.modalities_in,
                modalities_out: capability.modalities_out,
            }
        })
        .collect()
}

fn genmedia_model_library_unavailable(models: &[String]) -> Vec<GenMediaModelMetadata> {
    models
        .iter()
        .map(|model| GenMediaModelMetadata {
            model: model.clone(),
            ready: false,
            pricing_ready: false,
            performance_ready: false,
            missing: vec!["model_library".to_string()],
            pricing: None,
            context_window: None,
            max_output: None,
            modalities_in: Vec::new(),
            modalities_out: Vec::new(),
        })
        .collect()
}

fn genmedia_default_models(provider: &str) -> Vec<String> {
    let sets = crate::state::GenMediaModelSets::default();
    match provider {
        "gemini" => sets.image,
        "sensenova" => sets.sensenova_image,
        "seedance" => sets.seedance,
        "veo" => sets.veo,
        "mimo" => sets.audio,
        _ => Vec::new(),
    }
}

fn clean_genmedia_models(raw: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    raw.iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && seen.insert(s.clone()))
        .collect()
}

pub(crate) fn validate_genmedia_models(
    provider: &str,
    models: &[String],
    resolver: &Resolver,
) -> Result<(), AdminError> {
    let gaps: Vec<_> = genmedia_model_metadata(provider, models, resolver)
        .into_iter()
        .filter(|m| !m.ready)
        .collect();
    if gaps.is_empty() {
        return Ok(());
    }
    let summary = gaps
        .iter()
        .map(|m| format!("{}[{}]", m.model, m.missing.join(",")))
        .collect::<Vec<_>>()
        .join("; ");
    Err(AdminError::with_code(
        StatusCode::UNPROCESSABLE_ENTITY,
        "genmedia_metadata_incomplete",
        format!(
            "无法保存 {provider} 模型：生成模型元数据不完整（{summary}）。请先按官网核对价格与能力参数，\
             补入模型库后再保存。"
        ),
    )
    .with_details(json!({
        "provider": provider,
        "official_source_url": genmedia_metadata_source_url(provider),
        "models": gaps,
    })))
}

/// 一类 genmedia 生成能力的接入状态（只读内省）。
#[derive(Debug, Serialize)]
pub struct GenMediaCapabilityStatus {
    /// 是否已配上游 provider（平台 env/配置文件配齐 → bootstrap 装配）。false = 该类端点 503。
    pub enabled: bool,
    /// 支持的**有效**模型白名单（L2b：默认 = 编译期 const，可经平台级配置文件 `[家].models` 热改、无需改代码）。
    pub models: Vec<String>,
    /// per-org BYOK 凭证 slot 名（控制台「组织上游 Key」可按 org 覆盖平台 key）。
    pub credential_slot: &'static str,
    /// 平台级上游 env 变量名（L2a 起亦可经配置文件热写，见 [`GenMediaStatusResponse::config_writable`]）。
    pub platform_env: &'static str,
    /// 当前 effective 上游 base_url（L2a 回显；`None` = 未显式配、走 bootstrap 默认）。**不回显 api_key**（敏感）。
    pub base_url: Option<String>,
    /// file 与 env 皆未配 base_url 时的**最终编译期 const 兜底**（#203 P2-4：后端单一真源回显，前端不再硬编码
    /// 一份）。注意 env `FFLOCORE_GENMEDIA_*_BASE_URL` 一旦设了即体现在 [`base_url`](Self::base_url)，不在此。
    pub default_base_url: &'static str,
    /// 当前白名单逐模型的官方价格与关键能力检查结果。设置页保存模型前也使用同一检查。
    pub model_metadata: Vec<GenMediaModelMetadata>,
    /// 当前白名单中的每个模型是否都通过预检。
    pub model_metadata_ready: bool,
    /// 该 family 的官方能力/规格入口；具体价格条目另带 `pricing.source_url`。
    pub metadata_source_url: &'static str,
}

/// `GET /admin/genmedia/status` 出参：genmedia（图/视频/音频生成）接入现状只读内省。
#[derive(Debug, Serialize)]
pub struct GenMediaStatusResponse {
    /// 图像生成（Gemini 出图，同步）。
    pub image: GenMediaCapabilityStatus,
    /// 图像生成 · SenseNova（商汤 U1 Fast / U1.5 Lite，图像 family 第二家，同步）。
    pub image_sensenova: GenMediaCapabilityStatus,
    /// 视频生成 · Seedance（火山方舟，异步 job）。
    pub video_seedance: GenMediaCapabilityStatus,
    /// 视频生成 · Veo（Google AI Studio LRO，异步 job）。
    pub video_veo: GenMediaCapabilityStatus,
    /// 文生音 · MiMo TTS（小米，同步）。
    pub audio: GenMediaCapabilityStatus,
    /// genmedia 子系统是否就绪 = 配齐 S3 产物中继 **且** 至少一种生成上游（bootstrap 条件）。未就绪 →
    /// 所有生成端点 503。注意非「仅 S3 配了吗」——只配 S3 而无任何上游 key 时本值仍 false（grok review P2）。
    pub subsystem_ready: bool,
    /// 视频 job 持久化是否就绪（`DATABASE_URL`；视频端点必需）。
    pub job_store_configured: bool,
    /// 平台级 key/base_url 是否可运行时热写（L2a，配了 `FFLOCORE_GENMEDIA_CONFIG` 可写文件）。true = 控制台
    /// 「生成模型」页可编辑 + `PUT /admin/genmedia/config` 落盘热切；false = 仅 env 接入（写端点 409）。
    pub config_writable: bool,
    /// 给管理员的说明（接入方式 + 配置入口）。
    pub note: String,
}

/// `GET /admin/genmedia/status`：genmedia 接入现状只读内省（哪些生成 provider 启用 + 支持模型 + effective
/// base_url + 配置入口）。无 org 参数（平台视图）。ReadCatalog 档；**不落审计**（配置元数据读，对齐
/// [`get_retention_config`] 口径）。provider 启用看 bootstrap 是否装配；base_url/config_writable 经
/// [`genmedia_effective_view`](AppState::genmedia_effective_view) 实时算（L2a 可热换）；模型白名单默认编译期固定，
/// 可由配置文件覆盖。
pub async fn get_genmedia_status(State(state): State<AppState>) -> Json<GenMediaStatusResponse> {
    Json(genmedia_status_response(&state))
}

/// 构造 genmedia 接入状态响应（L2a：`GET /admin/genmedia/status` 与 `PUT /admin/genmedia/config` 共用——
/// 写端点改完即回最新状态，前端一次拿到 effective base_url/config_writable 无需二次 GET）。
fn genmedia_status_response(state: &AppState) -> GenMediaStatusResponse {
    let gm = state.genmedia();
    let view = state.genmedia_effective_view();
    // L2b：有效白名单（默认 const + 配置文件 models 覆盖）；status 回显 effective 而非编译期 const。
    let sets = state.genmedia_model_sets();
    let resolver = state.capability_resolver();
    let cap = |provider: &str,
               enabled: bool,
               models: Vec<String>,
               slot: &'static str,
               env: &'static str,
               base_url: Option<String>,
               default_base_url: &'static str|
     -> GenMediaCapabilityStatus {
        let model_metadata = resolver
            .as_deref()
            .map(|r| genmedia_model_metadata(provider, &models, r))
            .unwrap_or_else(|| genmedia_model_library_unavailable(&models));
        let model_metadata_ready =
            !model_metadata.is_empty() && model_metadata.iter().all(|m| m.ready);
        GenMediaCapabilityStatus {
            enabled,
            models,
            credential_slot: slot,
            platform_env: env,
            base_url,
            default_base_url,
            model_metadata,
            model_metadata_ready,
            metadata_source_url: genmedia_metadata_source_url(provider),
        }
    };
    GenMediaStatusResponse {
        image: cap(
            "gemini",
            gm.as_ref().is_some_and(|g| g.image_provider.is_some()),
            sets.image.clone(),
            "genmedia_gemini_api_key",
            "FFLOCORE_GENMEDIA_GEMINI_API_KEY",
            view.gemini_base,
            crate::state::GENMEDIA_DEFAULT_GEMINI_BASE,
        ),
        image_sensenova: cap(
            "sensenova",
            gm.as_ref().is_some_and(|g| g.sensenova_image_provider.is_some()),
            sets.sensenova_image.clone(),
            "genmedia_sensenova_api_key",
            "FFLOCORE_GENMEDIA_SENSENOVA_API_KEY",
            view.sensenova_base,
            crate::state::GENMEDIA_DEFAULT_SENSENOVA_BASE,
        ),
        // 视频端点须 provider **且** job_store（无 job_store→视频端点 503，见 ingress；grok review P2）。
        video_seedance: cap(
            "seedance",
            gm.as_ref()
                .is_some_and(|g| g.video_provider.is_some() && g.job_store.is_some()),
            sets.seedance.clone(),
            "genmedia_seedance_api_key",
            "FFLOCORE_GENMEDIA_SEEDANCE_API_KEY",
            view.seedance_base,
            crate::state::GENMEDIA_DEFAULT_SEEDANCE_BASE,
        ),
        video_veo: cap(
            "veo",
            gm.as_ref()
                .is_some_and(|g| g.veo_provider.is_some() && g.job_store.is_some()),
            sets.veo.clone(),
            "genmedia_veo_api_key",
            "FFLOCORE_GENMEDIA_VEO_API_KEY",
            view.veo_base,
            crate::state::GENMEDIA_DEFAULT_VEO_BASE,
        ),
        audio: cap(
            "mimo",
            gm.as_ref().is_some_and(|g| g.audio_provider.is_some()),
            sets.audio.clone(),
            "genmedia_mimo_api_key",
            "FFLOCORE_GENMEDIA_MIMO_API_KEY",
            view.mimo_base,
            crate::state::GENMEDIA_DEFAULT_MIMO_BASE,
        ),
        // genmedia 整体 Some ⟺ 子系统就绪（bootstrap 要求 S3 + 至少一种上游才 Some）。
        subsystem_ready: gm.is_some(),
        job_store_configured: gm.as_ref().is_some_and(|g| g.job_store.is_some()),
        config_writable: view.config_writable,
        note: "生成类模型经平台级 env（FFLOCORE_GENMEDIA_*_API_KEY + _BASE_URL）或配置文件接入；配了 \
               FFLOCORE_GENMEDIA_CONFIG 可在「生成模型」页热改 key/base_url 及模型白名单（无需重启），否则带外配置 + 重启生效。\
               per-org BYOK key 可在「组织上游 Key」页按 org 覆盖。模型白名单默认编译期固定、可经配置文件 [家].models 热改；
               设置页替换白名单前会按官网模型库预检价格与关键能力参数，缺口需先补录。"
            .to_string(),
    }
}

/// `PUT /admin/genmedia/config` 入参（L2a）：改某家 genmedia 平台级上游 key/base_url。
#[derive(Debug, Deserialize)]
pub struct SetGenMediaConfigRequest {
    /// 目标上游家：`gemini` | `sensenova` | `seedance` | `veo` | `mimo`。
    pub provider: String,
    /// 新 api_key（明文，落盘前不回显）：`Some(非空)`→设；`Some("")`→清除（回退 env/默认）；省略/`None`→不动。
    #[serde(default)]
    pub api_key: Option<String>,
    /// 新 base_url：`Some(非空 https)`→设；`Some("")`→清除（回退默认）；省略/`None`→不动。
    #[serde(default)]
    pub base_url: Option<String>,
    /// 新模型白名单（L2b）：`Some(清洗后非空)`→**整体替换**该家白名单；`Some([])` / 全空串→清除（回退编译期
    /// 默认 const）；省略/`None`→不动。清洗 = trim + 去空串 + 去重保序。**只增减 family 成员，不动计费口径**
    /// 保存前会按模型库核对该 family 的计费量纲、价格来源/日期与关键能力参数；通过后才整体替换白名单。
    /// （veo 按秒 / seedance 按 token 等仍由 ingress 硬编码）。
    #[serde(default)]
    pub models: Option<Vec<String>>,
}

/// `PUT /admin/genmedia/config`（superadmin）：热改某家 genmedia 平台级上游 key/base_url，无需重启。
/// 外科改写 `FFLOCORE_GENMEDIA_CONFIG` 文件 + `reload_genmedia` 原子热换 + 强制审计 `genmedia.config_change`
/// （**只记 provider + 是否改了 key/base_url，绝不记 key 明文值**）。回最新接入状态（前端免二次 GET）。
pub async fn put_genmedia_config(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Json(req): Json<SetGenMediaConfigRequest>,
) -> Result<Json<GenMediaStatusResponse>, AdminError> {
    let result = set_genmedia_config_inner(&state, &req).await;
    // 审计标志取**实际变更**（改前/改后 TOML 真值比对），而非 `req.field.is_some()`——前端编辑表单恒发 base_url
    // 等字段，用「请求含字段」会把「值没变」误记为 changed（#203 P2-1）。失败路径无落盘/已回滚 → 全 false。
    let (audit_result, change) = match &result {
        Ok((_, change)) => (AuditResult::Ok, *change),
        Err(e) => (
            AuditResult::Error(e.message.clone()),
            GenMediaConfigChange::NONE,
        ),
    };
    // 审计只记 provider + 是否动了 key/base_url/models（**绝不记 key 明文值**）。
    audit_admin_action(
        &state,
        "genmedia.config_change",
        Some(format!(
            "provider={} key_changed={} base_url_changed={} models_changed={}",
            req.provider.trim(),
            change.key_changed,
            change.base_url_changed,
            change.models_changed
        )),
        audit_result,
        actor.as_str(),
    )
    .await;
    result.map(|(status, _)| Json(status))
}

/// 某次 genmedia 配置写**实际**改动了哪些字段（审计保真，#203 P2-1）：与 `req.field.is_some()`（前端编辑表单恒发
/// base_url 等字段）不同，本结构由比对改前/改后 TOML 中目标 provider 表的真实值得出。
#[derive(Debug, Clone, Copy)]
pub(crate) struct GenMediaConfigChange {
    pub(crate) key_changed: bool,
    pub(crate) base_url_changed: bool,
    pub(crate) models_changed: bool,
}

impl GenMediaConfigChange {
    /// 无任何字段变化（失败路径：未落盘或已回滚 → 配置实际未变）。
    const NONE: Self = Self {
        key_changed: false,
        base_url_changed: false,
        models_changed: false,
    };
}

/// 抽 TOML 里某 provider 表的 `(api_key, base_url, models)` 当前值（解析失败 / 无该表 → 全 `None`，安全回退）。
/// 仅供 [`genmedia_config_field_changes`] 比对用——读到 key 值只为判等，绝不外泄/落审计。
fn extract_genmedia_fields(
    doc_str: &str,
    provider: &str,
) -> (Option<String>, Option<String>, Option<Vec<String>>) {
    let Ok(doc) = doc_str.parse::<toml_edit::DocumentMut>() else {
        return (None, None, None);
    };
    let Some(tbl) = doc.get(provider).and_then(|i| i.as_table()) else {
        return (None, None, None);
    };
    let scalar = |k: &str| tbl.get(k).and_then(|v| v.as_str()).map(str::to_string);
    let models = tbl.get("models").and_then(|v| v.as_array()).map(|a| {
        a.iter()
            .filter_map(|e| e.as_str().map(str::to_string))
            .collect::<Vec<_>>()
    });
    (scalar("api_key"), scalar("base_url"), models)
}

/// 比对改前/改后 TOML 中目标 provider 的 `api_key`/`base_url`/`models` **实际值**是否变化（审计保真，#203 P2-1）。
pub(crate) fn genmedia_config_field_changes(
    original: &str,
    updated: &str,
    provider: &str,
) -> GenMediaConfigChange {
    let (o_key, o_base, o_models) = extract_genmedia_fields(original, provider);
    let (u_key, u_base, u_models) = extract_genmedia_fields(updated, provider);
    GenMediaConfigChange {
        key_changed: o_key != u_key,
        base_url_changed: o_base != u_base,
        models_changed: o_models != u_models,
    }
}

/// genmedia 配置热改核心：provider 校验（非五家 400）→ base_url https 校验（400）→ 未配 env 路径 409 →
/// 读原文（不存在则空文档，首次写允许创建）外科改 `[provider]` 表 + `atomic_write_config`（502）→
/// `reload_genmedia` 原子热换（重建失败 502，旧句柄不动）。回最新接入状态。
async fn set_genmedia_config_inner(
    state: &AppState,
    req: &SetGenMediaConfigRequest,
) -> Result<(GenMediaStatusResponse, GenMediaConfigChange), AdminError> {
    let _cfg_guard = CONFIG_WRITE_LOCK.lock().await;
    let provider = req.provider.trim();
    if !matches!(
        provider,
        "gemini" | "sensenova" | "seedance" | "veo" | "mimo"
    ) {
        return Err(AdminError::with_status(
            StatusCode::BAD_REQUEST,
            format!(
                "未知 genmedia provider「{provider}」（须 gemini|sensenova|seedance|veo|mimo）。"
            ),
        ));
    }
    // base_url 若提供且非空，须 https（防误配 + 收窄 SSRF 面，对齐 genmedia 旁路上游姿态）。
    if let Some(b) = req.base_url.as_deref() {
        let b = b.trim();
        if !b.is_empty() && !b.starts_with("https://") {
            return Err(AdminError::with_status(
                StatusCode::BAD_REQUEST,
                "base_url 须以 https:// 开头。".to_string(),
            ));
        }
    }
    let Some(path) = std::env::var("FFLOCORE_GENMEDIA_CONFIG")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(std::path::PathBuf::from)
    else {
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "网关未配置 FFLOCORE_GENMEDIA_CONFIG，无可写生成配置文件（请先建文件并设该 env 重启）。"
                .to_string(),
        ));
    };
    // 只在请求替换模型白名单时做预检；单独轮换 key/base_url 不应被旧配置里的历史模型阻断。
    // 空数组语义是回退编译期默认白名单，因此也按默认模型检查。
    if let Some(raw_models) = req.models.as_deref() {
        let cleaned = clean_genmedia_models(raw_models);
        let models = if cleaned.is_empty() {
            genmedia_default_models(provider)
        } else {
            cleaned
        };
        let resolver = state.capability_resolver().ok_or_else(|| {
            AdminError::with_code(
                StatusCode::SERVICE_UNAVAILABLE,
                "genmedia_metadata_unavailable",
                "网关模型库不可用，无法核对生成模型的价格和能力参数。".to_string(),
            )
        })?;
        validate_genmedia_models(provider, &models, &resolver)?;
    }
    // 文件不存在 → 从空文档起（首次写允许创建；区别 byok/retention 要求文件先在）。
    let original = tokio::fs::read_to_string(&path).await.unwrap_or_default();
    let updated = set_genmedia_config_in_toml(
        &original,
        provider,
        req.api_key.as_deref(),
        req.base_url.as_deref(),
        req.models.as_deref(),
    )
    .map_err(|m| {
        AdminError::with_status(
            StatusCode::BAD_GATEWAY,
            format!("现有 genmedia 配置文件解析失败,拒绝改动: {m}"),
        )
    })?;
    atomic_write_config(&path, &updated).await.map_err(|e| {
        AdminError::with_status(
            StatusCode::BAD_GATEWAY,
            format!("写入 genmedia 配置文件失败: {e}"),
        )
    })?;
    // 热重建：失败则**回滚文件**到改前内容（grok P1）——绝不让磁盘(新)≠运行时(旧)分叉，对齐
    // apply_draft/reload_router 写路径的回滚范式。落盘已成功故 reload 失败罕见（刚写的应能解析）。
    if let Err(m) = state.reload_genmedia() {
        // best-effort 回滚（回滚失败也返原错，不掩盖根因）；回滚后磁盘与运行时同为改前状态，一致。
        let _ = atomic_write_config(&path, &original).await;
        return Err(AdminError::with_status(
            StatusCode::BAD_GATEWAY,
            format!("genmedia 配置热重建失败，已回滚文件: {m}"),
        ));
    }
    let change = genmedia_config_field_changes(&original, &updated, provider);
    Ok((genmedia_status_response(state), change))
}

/// `toml_edit::TomlError` 的**脱敏**映射（审计 run-1：genmedia 文件含明文 `api_key`，`TomlError` 的
/// Display 会把出错行源码贴进错误、经 AdminError 进 502 body 泄密——同文件的读路径
/// `fflocore_config::redact_toml_error` 一直这么做，写路径此前漏了）。同口径：只出行:列 + 通用类别，
/// 绝不回显源行。genmedia 与 tier/mining/byok 四个外科写方共用。
fn redact_toml_edit_error(original: &str, e: toml_edit::TomlError) -> String {
    match e.span() {
        Some(span) => {
            let start = span.start.min(original.len());
            let head = &original.as_bytes()[..start];
            let line = head.iter().filter(|&&b| b == b'\n').count() + 1;
            let col = head.iter().rev().take_while(|&&b| b != b'\n').count() + 1;
            format!("第 {line} 行第 {col} 列附近语法或结构错误（内容已脱敏，未回显）")
        }
        None => "语法或结构错误（内容已脱敏，未回显）".to_string(),
    }
}

/// 在 genmedia 配置 TOML 里设某家 `[provider]` 表的 `api_key`/`base_url`/`models`。标量字段：`Some(非空)`→设值；
/// `Some("")`→删该键（回退 env/默认）；`None`→不动。`models` 数组：`Some(清洗后非空)`→设；`Some(空/全空串)`→删
/// （回退默认 const）；`None`→不动。`toml_edit` 保留注释/格式。仅解析失败 → `Err`（502，已脱敏）。`provider` 已由 handler 校验为五家之一。
pub(crate) fn set_genmedia_config_in_toml(
    original: &str,
    provider: &str,
    api_key: Option<&str>,
    base_url: Option<&str>,
    models: Option<&[String]>,
) -> Result<String, String> {
    let mut doc: toml_edit::DocumentMut = original
        .parse()
        .map_err(|e: toml_edit::TomlError| redact_toml_edit_error(original, e))?;
    let tbl = doc
        .entry(provider)
        .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()))
        .as_table_mut()
        .ok_or_else(|| format!("{provider} 不是表"))?;
    apply_genmedia_toml_field(tbl, "api_key", api_key);
    apply_genmedia_toml_field(tbl, "base_url", base_url);
    apply_genmedia_toml_models(tbl, models);
    Ok(doc.to_string())
}

/// 设/删 toml 表里一个字段：`Some(非空)`→设；`Some("")`（trim 后空）→删；`None`→不动（幂等）。
fn apply_genmedia_toml_field(tbl: &mut toml_edit::Table, key: &str, val: Option<&str>) {
    match val.map(str::trim) {
        Some("") => {
            tbl.remove(key);
        }
        Some(v) => {
            tbl[key] = toml_edit::value(v);
        }
        None => {}
    }
}

/// 设/删 toml 表里 `models` 字符串数组（L2b）：`None`→不动（幂等）；清洗（trim + 去空串 + 去重保序，与
/// [`fflocore_config`] 加载侧 `from_config_file` 一致）后**空**→删该键（回退编译期默认 const）；非空→整体设。
pub(crate) fn apply_genmedia_toml_models(tbl: &mut toml_edit::Table, models: Option<&[String]>) {
    let Some(raw) = models else {
        return; // None = 不动
    };
    let cleaned = clean_genmedia_models(raw);
    if cleaned.is_empty() {
        tbl.remove("models"); // 空 → 清除，回退默认
    } else {
        let mut arr = toml_edit::Array::new();
        for m in cleaned {
            arr.push(m);
        }
        tbl["models"] = toml_edit::value(arr);
    }
}

/// 组装**活态**留存配置视图（B4b）：
/// - 档位：优先读活 sink 的 `tier_policy_snapshot()`（反映热切），无 sink 回落 boot 快照；
/// - opt-in：读活 `mining_optin()`（反映热切）；
/// - guardrail：取 boot 快照（M4 不热切 guardrail，boot 值即现行）。
fn live_retention_config(state: &AppState) -> RetentionConfigResponse {
    let snap = state.retention_config();
    let (default_tier, mut overrides) =
        match state.retention().and_then(|s| s.tier_policy_snapshot()) {
            Some(p) => {
                let ov = p
                    .org_overrides()
                    .map(|(org, tier)| TierOverrideView {
                        org_id: org.to_string(),
                        tier: tier.as_str().to_string(),
                    })
                    .collect::<Vec<_>>();
                (p.default_tier().as_str().to_string(), ov)
            }
            None => (
                snap.default_tier.clone(),
                snap.tier_overrides
                    .iter()
                    .map(|(org_id, tier)| TierOverrideView {
                        org_id: org_id.clone(),
                        tier: tier.clone(),
                    })
                    .collect(),
            ),
        };
    overrides.sort_by(|a, b| a.org_id.cmp(&b.org_id));
    let mut mining_optin: Vec<String> = state
        .mining_optin()
        .opted_in_orgs()
        .map(str::to_string)
        .collect();
    mining_optin.sort();
    RetentionConfigResponse {
        default_tier,
        overrides,
        mining_optin,
        guardrail: GuardrailConfigView {
            default_pii_active: snap.guardrail_default_pii_active,
            overrides: snap
                .guardrail_overrides
                .iter()
                .map(|(org_id, pii_active)| GuardrailOverrideView {
                    org_id: org_id.clone(),
                    pii_active: *pii_active,
                })
                .collect(),
        },
    }
}

/// 该 org **生效** guardrail 的 PII 脱敏是否已开（B4b full 档前置校验 / 前端「裸奔」警告共用）。据 B4a 快照
/// （guardrail 不可热切，boot 值即现行）：per-org 覆盖优先，否则默认。`false` 含「未配 guardrail」。
pub(crate) fn org_pii_active(snap: &RetentionConfigSnapshot, org: &str) -> bool {
    snap.guardrail_overrides
        .iter()
        .find(|(o, _)| o == org)
        .map(|(_, active)| *active)
        .unwrap_or(snap.guardrail_default_pii_active)
}

/// 该 org 当前**生效**档位串（审计 from→to / 前端回显用）：优先活 sink 策略，无 sink 回落 boot 快照。
fn current_org_tier(state: &AppState, org: &str) -> String {
    match state.retention().and_then(|s| s.tier_policy_snapshot()) {
        Some(p) => p.resolve(org).as_str().to_string(),
        None => {
            let snap = state.retention_config();
            snap.tier_overrides
                .iter()
                .find(|(o, _)| o == org)
                .map(|(_, t)| t.clone())
                .unwrap_or_else(|| snap.default_tier.clone())
        }
    }
}

/// `PUT /admin/retention/{org}/tier` 入参：目标留存档位（off|metadata|full）。
#[derive(Debug, Deserialize)]
pub struct SetRetentionTierRequest {
    pub tier: String,
}

/// `PUT /admin/retention/{org}/mining-optin` 入参：是否授权该 org 被 P5 挖掘导出。
#[derive(Debug, Deserialize)]
pub struct SetMiningOptInRequest {
    pub opted_in: bool,
}

/// `PUT /admin/retention/{org}/tier`（B4b，operator 档）：运行时热切某 org 的 per-org 留存档位（off/metadata/full），
/// 无需重启。强制审计 `retention.tier_change`（target=`org:from→to`）。`{org}` **不接受** `default`——默认档由
/// env `FFLOCORE_RETENTION_DEFAULT_TIER` 配置、运行期不可热切（改 env 重启）。
pub async fn put_retention_tier(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path(org): Path<String>,
    Json(req): Json<SetRetentionTierRequest>,
) -> Result<Json<RetentionConfigResponse>, AdminError> {
    // from 在变更前快照（无论成败均落审计 from→to，证伪「悄悄改了什么」）。
    let from = current_org_tier(&state, &org);
    let result = set_retention_tier_inner(&state, &org, &req.tier).await;
    let audit_result = match &result {
        Ok(_) => AuditResult::Ok,
        Err(e) => AuditResult::Error(e.message.clone()),
    };
    audit_org_action(
        &state,
        &org,
        "retention.tier_change",
        Some(format!("org={org} {from}→{}", req.tier)),
        audit_result,
        actor.as_str(),
    )
    .await;
    result.map(Json)
}

/// 档位热切核心（镜像 `set_routing_mode_inner` 读→改→写骨架）：校验档位/org → full 档前置校验 →
/// 无 sink 503（不写文件，避免「写了但 GET 仍旧值」漂移）→ 未配 env 路径 409 → 读原文外科改 +
/// `atomic_write_config`（失败 502）→ 运行时换策略。换策略为 infallible store，无 reload 回滚需求；
/// sink 已先校验存在，故成功写后 GET 必反映新值。
async fn set_retention_tier_inner(
    state: &AppState,
    org: &str,
    tier_str: &str,
) -> Result<RetentionConfigResponse, AdminError> {
    let _cfg_guard = CONFIG_WRITE_LOCK.lock().await;
    // ① 档位串合法性。
    let tier = RetentionTier::parse(tier_str).ok_or_else(|| {
        AdminError::with_status(
            StatusCode::BAD_REQUEST,
            format!("非法留存档位 {tier_str:?}（须 off|metadata|full）。"),
        )
    })?;
    // ② org 非空、且非保留值 default（默认档是 env，运行期不可热切）。
    if org.trim().is_empty() {
        return Err(AdminError::with_status(
            StatusCode::BAD_REQUEST,
            "org_id 不得为空。".to_string(),
        ));
    }
    if org == DEFAULT_ROUTING_ORG {
        return Err(AdminError::with_status(
            StatusCode::BAD_REQUEST,
            "默认留存档位由 FFLOCORE_RETENTION_DEFAULT_TIER 配置（env，须重启生效）；此端点只热切 per-org 覆盖，不接受保留值「default」。"
                .to_string(),
        ));
    }
    // ③ full 档前置校验（复用 boot F11 闸为 per-org 运行期判断）：无 PII guardrail 拒切 full，绝不留「切了
    //    full 但 S3 裸存 PII、回放标已脱敏」窗口。
    if tier == RetentionTier::Full && !org_pii_active(state.retention_config(), org) {
        return Err(AdminError::with_status(
            StatusCode::BAD_REQUEST,
            format!(
                "审计 F11：切 org「{org}」到 full 档要求其已启用 PII guardrail（pii_mode≠off），否则 S3 存原始 \
                 PII 而回放标「已脱敏」=合规误判。请先为其配置 FFLOCORE_GUARDRAIL_POLICIES（pii_mode=redact/mask/\
                 hash/reversible），或选 metadata/off 档。"
            ),
        ));
    }
    // ④ 无运行时 sink（未配 CH / CH 启动期不可达）→ 档位无处可热换（`resolve_tier` 永不被调用）。
    //    **不写文件、不返假成功**：否则会落「写了文件但 `live_retention_config` 回落 boot 快照、GET 仍旧值」
    //    的漂移（codex P2）。返 503（对齐 export 端点「无 CH→503」语义），引导走「改文件 + 重启」预配置路径。
    let Some(sink) = state.retention() else {
        return Err(AdminError::with_status(
            StatusCode::SERVICE_UNAVAILABLE,
            "内容留存未启用（无 FFLOCORE_CLICKHOUSE_URL / CH 启动期不可达），档位无运行时可热切。\
             如需预配置请直接改 FFLOCORE_RETENTION_TIERS 文件并重启网关。"
                .to_string(),
        ));
    };
    // ⑤ 未配档位覆盖文件路径 → 409（与 routing 未配策略文件同语义）。
    let Some(path) = std::env::var("FFLOCORE_RETENTION_TIERS")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(std::path::PathBuf::from)
    else {
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "网关未配置 FFLOCORE_RETENTION_TIERS，无档位覆盖文件可改（请先建文件并设该 env 重启）。"
                .to_string(),
        ));
    };
    // ⑥ 读原文 → 外科改该 org 行（无则追加）→ atomic_write。
    let original = tokio::fs::read_to_string(&path).await.map_err(|e| {
        AdminError::with_status(
            StatusCode::BAD_GATEWAY,
            format!("读取档位覆盖文件失败: {e}"),
        )
    })?;
    let updated = set_tier_override_in_config(&original, org, tier.as_str()).map_err(|m| {
        AdminError::with_status(
            StatusCode::BAD_GATEWAY,
            format!("现有档位覆盖文件解析失败,拒绝改动: {m}"),
        )
    })?;
    atomic_write_config(&path, &updated).await.map_err(|e| {
        AdminError::with_status(
            StatusCode::BAD_GATEWAY,
            format!("写入档位覆盖文件失败: {e}"),
        )
    })?;
    // ⑦ 运行时换策略（对新请求即时生效；sink 已在 ④ 校验存在，故 swap 后 GET 必反映新值——无漂移）。
    let base = sink
        .tier_policy_snapshot()
        .unwrap_or_else(|| RetentionTierPolicy::uniform(RetentionTier::Metadata));
    sink.swap_tier_policy(base.with_org_override(org, tier));
    Ok(live_retention_config(state))
}

/// `PUT /admin/retention/{org}/mining-optin`（B4b，superadmin 档——§7.2 拍板：opt-in 属授权动作升档）：
/// 运行时热切某 org 的 P5 挖掘导出授权，无需重启。强制审计 `retention.mining_optin_change`（target=`org:bool`）。
pub async fn put_retention_mining_optin(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path(org): Path<String>,
    Json(req): Json<SetMiningOptInRequest>,
) -> Result<Json<RetentionConfigResponse>, AdminError> {
    let result = set_mining_optin_inner(&state, &org, req.opted_in).await;
    let audit_result = match &result {
        Ok(_) => AuditResult::Ok,
        Err(e) => AuditResult::Error(e.message.clone()),
    };
    audit_org_action(
        &state,
        &org,
        "retention.mining_optin_change",
        Some(format!("org={org} opted_in={}", req.opted_in)),
        audit_result,
        actor.as_str(),
    )
    .await;
    result.map(Json)
}

/// 挖掘 opt-in 热切核心：org 非空 → 未配 env 路径 409 → 读原文外科增/删行 + `atomic_write_config`（失败 502）
/// → 运行时换授权（infallible store）。
async fn set_mining_optin_inner(
    state: &AppState,
    org: &str,
    opted_in: bool,
) -> Result<RetentionConfigResponse, AdminError> {
    let _cfg_guard = CONFIG_WRITE_LOCK.lock().await;
    if org.trim().is_empty() || org == DEFAULT_ROUTING_ORG {
        return Err(AdminError::with_status(
            StatusCode::BAD_REQUEST,
            "org_id 不得为空或保留值「default」。".to_string(),
        ));
    }
    let Some(path) = std::env::var("FFLOCORE_P5_MINING_OPTIN")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(std::path::PathBuf::from)
    else {
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "网关未配置 FFLOCORE_P5_MINING_OPTIN，无挖掘授权文件可改（请先建文件并设该 env 重启）。"
                .to_string(),
        ));
    };
    let original = tokio::fs::read_to_string(&path).await.map_err(|e| {
        AdminError::with_status(
            StatusCode::BAD_GATEWAY,
            format!("读取挖掘授权文件失败: {e}"),
        )
    })?;
    let updated = set_mining_optin_in_config(&original, org, opted_in).map_err(|m| {
        AdminError::with_status(
            StatusCode::BAD_GATEWAY,
            format!("现有挖掘授权文件解析失败,拒绝改动: {m}"),
        )
    })?;
    atomic_write_config(&path, &updated).await.map_err(|e| {
        AdminError::with_status(
            StatusCode::BAD_GATEWAY,
            format!("写入挖掘授权文件失败: {e}"),
        )
    })?;
    state.swap_mining_optin(state.mining_optin().with_org(org, opted_in));
    Ok(live_retention_config(state))
}

/// 在留存档位 TOML（`[[retention_tier]]` 数组表）里把 `org` 行的 `tier` 设为目标值；无该 org 行则**追加**
/// （设 per-org 档是本职操作，与条件路由「往策略行加规则」同性质）。`toml_edit` 保留注释/格式。
/// 仅解析失败 → `Err`（handler 映射 502）。`tier` 已由 handler 经 `RetentionTier::parse` 校验。
pub(crate) fn set_tier_override_in_config(
    original: &str,
    org: &str,
    tier: &str,
) -> Result<String, String> {
    let mut doc: toml_edit::DocumentMut = original
        .parse()
        .map_err(|e: toml_edit::TomlError| redact_toml_edit_error(original, e))?;
    let rows = doc
        .entry("retention_tier")
        .or_insert_with(|| toml_edit::Item::ArrayOfTables(toml_edit::ArrayOfTables::new()))
        .as_array_of_tables_mut()
        .ok_or_else(|| "retention_tier 不是数组表".to_string())?;
    let matches: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, t)| t.get("org_id").and_then(|v| v.as_str()) == Some(org))
        .map(|(i, _)| i)
        .collect();
    match matches.first() {
        Some(&first) => {
            // 规范化为单行（审计 run-1）：boot 侧 HashMap 取「后行胜」，若只改首行而留重复行，
            // 管理面的档位变更会在重启后被旧行静默回退。镜像 set_rate_limit_in_toml 的去重纪律。
            for &i in matches.iter().skip(1).rev() {
                rows.remove(i);
            }
            rows.get_mut(first).expect("position 命中")["tier"] = toml_edit::value(tier);
        }
        None => {
            let mut row = toml_edit::Table::new();
            row["org_id"] = toml_edit::value(org);
            row["tier"] = toml_edit::value(tier);
            rows.push(row);
        }
    }
    Ok(doc.to_string())
}

/// 在挖掘 opt-in TOML（`[[mining_optin]]` 数组表）里增/删 `org` 行。`opted_in=true`→确保行在（追加，幂等）；
/// `false`→移除匹配行（幂等）。`toml_edit` 保留注释/格式。仅解析失败 → `Err`（handler 映射 502）。
pub(crate) fn set_mining_optin_in_config(
    original: &str,
    org: &str,
    opted_in: bool,
) -> Result<String, String> {
    let mut doc: toml_edit::DocumentMut = original
        .parse()
        .map_err(|e: toml_edit::TomlError| redact_toml_edit_error(original, e))?;
    let rows = doc
        .entry("mining_optin")
        .or_insert_with(|| toml_edit::Item::ArrayOfTables(toml_edit::ArrayOfTables::new()))
        .as_array_of_tables_mut()
        .ok_or_else(|| "mining_optin 不是数组表".to_string())?;
    let matches: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, t)| t.get("org_id").and_then(|v| v.as_str()) == Some(org))
        .map(|(i, _)| i)
        .collect();
    match (opted_in, matches.first()) {
        (true, None) => {
            let mut row = toml_edit::Table::new();
            row["org_id"] = toml_edit::value(org);
            rows.push(row);
        }
        (true, Some(_)) => {
            // 已在，幂等；顺带规范化为单行（审计 run-1）：boot 建的是 HashSet，重复行虽不改变
            // 授权结果，但会让本函数的 opt-out「删首个匹配行」漏删余行、重启后复活授权。
            for &i in matches.iter().skip(1).rev() {
                rows.remove(i);
            }
        }
        (false, Some(_)) => {
            // 移除**全部**匹配行：boot 侧是「存在即 opt-in」，只删首行时余行会在重启后复活授权。
            for &i in matches.iter().rev() {
                rows.remove(i);
            }
        }
        (false, None) => {} // 不在，幂等
    }
    Ok(doc.to_string())
}

// ───────────────────────── BYOK per-org 覆盖（v2 三态）─────────────────────────

/// `PUT /admin/byok/{org}` 入参（v2 三态）。
#[derive(Debug, Deserialize)]
pub struct SetByokRequest {
    /// `"enforce"` | `"exempt"` | `"inherit"`（inherit = 清除该 org 覆盖、回归继承 fleet 默认）。
    pub mode: String,
}

/// per-org BYOK 覆盖单条（GET / PUT 响应）。
#[derive(Debug, Serialize)]
pub struct ByokOverrideEntry {
    pub org_id: String,
    /// `"enforce"` | `"exempt"`。
    pub mode: String,
}

/// `GET /admin/byok` / `PUT /admin/byok/{org}` 响应：fleet 默认 + 全部 per-org 覆盖（org_id 排序）。
#[derive(Debug, Serialize)]
pub struct ByokOverridesResponse {
    /// fleet 级 `FFLOCORE_BYOK_ENFORCE`（per-org 未覆盖时的继承值）。
    pub fleet_enforce: bool,
    /// 全部显式 per-org 覆盖（按 org_id 排序，稳定展示/对账）。
    pub overrides: Vec<ByokOverrideEntry>,
    pub note: String,
}

/// 据当前运行态策略组装 BYOK 覆盖视图（fleet 默认 + 排序后的 per-org 覆盖）。
fn live_byok_overrides(state: &AppState) -> ByokOverridesResponse {
    let policy = state.byok_overrides();
    let mut overrides: Vec<ByokOverrideEntry> = policy
        .iter()
        .map(|(org, mode)| ByokOverrideEntry {
            org_id: org.to_string(),
            mode: mode.as_str().to_string(),
        })
        .collect();
    overrides.sort_by(|a, b| a.org_id.cmp(&b.org_id));
    ByokOverridesResponse {
        fleet_enforce: state.byok_enforce(),
        overrides,
        note: "per-org 覆盖优先于 fleet 默认：enforce=无自有凭证必 403、exempt=始终可回落共享 key、未列入=继承 fleet。"
            .to_string(),
    }
}

/// `GET /admin/byok`（superadmin）：内省 fleet 默认 + 全部 per-org BYOK 覆盖（只读配置元数据，不落审计）。
pub async fn get_byok_overrides(State(state): State<AppState>) -> Json<ByokOverridesResponse> {
    Json(live_byok_overrides(&state))
}

/// `PUT /admin/byok/{org}`（superadmin）：热切某 org 的 BYOK 覆盖（enforce/exempt/inherit），无需重启。
/// 外科改写 `FFLOCORE_BYOK_OVERRIDES` 文件 + 运行时换策略 + 强制审计 `byok.override_change`。
pub async fn put_byok_override(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path(org): Path<String>,
    Json(req): Json<SetByokRequest>,
) -> Result<Json<ByokOverridesResponse>, AdminError> {
    let result = set_byok_override_inner(&state, &org, &req.mode).await;
    let audit_result = match &result {
        Ok(_) => AuditResult::Ok,
        Err(e) => AuditResult::Error(e.message.clone()),
    };
    audit_org_action(
        &state,
        &org,
        "byok.override_change",
        Some(format!("org={org} mode={}", req.mode.trim())),
        audit_result,
        actor.as_str(),
    )
    .await;
    result.map(Json)
}

/// BYOK 覆盖热切核心：org 非空且非保留 `default` → 解析模式（非法 400）→ 未配 env 路径 409 →
/// 读原文外科增/改/删行 + `atomic_write_config`（失败 502）→ 运行时换策略（infallible store）。
async fn set_byok_override_inner(
    state: &AppState,
    org: &str,
    mode: &str,
) -> Result<ByokOverridesResponse, AdminError> {
    let _cfg_guard = CONFIG_WRITE_LOCK.lock().await;
    if org.trim().is_empty() || org == DEFAULT_ROUTING_ORG {
        return Err(AdminError::with_status(
            StatusCode::BAD_REQUEST,
            "org_id 不得为空或保留值「default」。".to_string(),
        ));
    }
    // inherit = 清除覆盖（回归继承 fleet）；enforce/exempt = 设覆盖。非法值 400。
    let target: Option<ByokMode> = match mode.trim().to_ascii_lowercase().as_str() {
        "inherit" => None,
        other => Some(
            ByokMode::parse(other)
                .map_err(|m| AdminError::with_status(StatusCode::BAD_REQUEST, m))?,
        ),
    };
    let Some(path) = std::env::var("FFLOCORE_BYOK_OVERRIDES")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(std::path::PathBuf::from)
    else {
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "网关未配置 FFLOCORE_BYOK_OVERRIDES，无 per-org BYOK 覆盖文件可改（请先建文件并设该 env 重启）。"
                .to_string(),
        ));
    };
    let original = tokio::fs::read_to_string(&path).await.map_err(|e| {
        AdminError::with_status(
            StatusCode::BAD_GATEWAY,
            format!("读取 BYOK 覆盖文件失败: {e}"),
        )
    })?;
    let updated = set_byok_override_in_config(&original, org, target).map_err(|m| {
        AdminError::with_status(
            StatusCode::BAD_GATEWAY,
            format!("现有 BYOK 覆盖文件解析失败,拒绝改动: {m}"),
        )
    })?;
    atomic_write_config(&path, &updated).await.map_err(|e| {
        AdminError::with_status(
            StatusCode::BAD_GATEWAY,
            format!("写入 BYOK 覆盖文件失败: {e}"),
        )
    })?;
    state.swap_byok_overrides(state.byok_overrides().with_org(org, target));
    Ok(live_byok_overrides(state))
}

/// 在 BYOK 覆盖 TOML（`[[byok_override]]` 数组表）里设/删 `org` 行。`Some(mode)`→确保行在并设 `mode`
/// （追加或改，幂等）；`None`(inherit)→移除匹配行（幂等）。`toml_edit` 保留注释/格式。仅解析失败 → `Err`
/// （handler 映射 502）。`mode` 已由 handler 经 `ByokMode::parse` 校验。
pub(crate) fn set_byok_override_in_config(
    original: &str,
    org: &str,
    mode: Option<ByokMode>,
) -> Result<String, String> {
    let mut doc: toml_edit::DocumentMut = original
        .parse()
        .map_err(|e: toml_edit::TomlError| redact_toml_edit_error(original, e))?;
    let rows = doc
        .entry("byok_override")
        .or_insert_with(|| toml_edit::Item::ArrayOfTables(toml_edit::ArrayOfTables::new()))
        .as_array_of_tables_mut()
        .ok_or_else(|| "byok_override 不是数组表".to_string())?;
    let matches: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, t)| t.get("org_id").and_then(|v| v.as_str()) == Some(org))
        .map(|(i, _)| i)
        .collect();
    match (mode, matches.first()) {
        (Some(m), Some(&first)) => {
            // 规范化为单行（审计 run-1）：boot 侧 HashMap 取「后行胜」，只改首行会让 enforce/exempt
            // 在重启后被旧重复行静默回退（数据驻留门失效）。镜像 set_rate_limit_in_toml 的去重纪律。
            for &i in matches.iter().skip(1).rev() {
                rows.remove(i);
            }
            rows.get_mut(first).expect("position 命中")["mode"] = toml_edit::value(m.as_str());
        }
        (Some(m), None) => {
            let mut row = toml_edit::Table::new();
            row["org_id"] = toml_edit::value(org);
            row["mode"] = toml_edit::value(m.as_str());
            rows.push(row);
        }
        (None, Some(_)) => {
            // inherit = 清除覆盖：移除**全部**匹配行，防余行在重启后复活旧模式。
            for &i in matches.iter().rev() {
                rows.remove(i);
            }
        }
        (None, None) => {} // 不在，幂等
    }
    Ok(doc.to_string())
}

/// `GET /admin/retention/{org}/summary`（B3）：聚合汇总（totals + 三维分布 + 时序），聚合下推 CH
/// （检索单页 ≤500 靠翻页凑会放大 CH 压力且不完整）。auditor 档 + 落 `retention.summary` 审计。
/// 未配留存 → 503；聚合失败 → 502（已留痕）。
pub async fn get_retention_summary(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path(org): Path<String>,
    Query(params): Query<RetentionSummaryParams>,
) -> Result<Json<RetentionSummary>, AdminError> {
    // summary = 元数据/聚合（非内容体），ReadCatalog 档可读 → 审计标角色（ADR 0014）。
    let actor = actor.as_str().to_string();
    let Some(reader) = state.retention_reader() else {
        // 未配留存：读取尝试仍留痕再回 503（对齐 search/get/replay 的 not-configured 审计口径）。
        audit_retention_read(
            &state,
            "retention.summary",
            &org,
            format!("retention:{org}/summary"),
            AuditResult::Error("retention 未配置（无 FFLOCORE_CLICKHOUSE_URL）".to_string()),
            &actor,
        )
        .await;
        return Err(AdminError::with_status(
            StatusCode::SERVICE_UNAVAILABLE,
            "网关未配置内容留存（FFLOCORE_CLICKHOUSE_URL），无留存可汇总。".to_string(),
        ));
    };
    let q = params.into_query(org.clone());
    let result = reader.summary(&q).await;
    let audit_result = match &result {
        Ok(_) => AuditResult::Ok,
        Err(e) => AuditResult::Error(e.to_string()),
    };
    audit_retention_read(
        &state,
        "retention.summary",
        &org,
        format!("retention:{org}/summary"),
        audit_result,
        &actor,
    )
    .await;
    result
        .map(Json)
        .map_err(|e| map_retention_err("留存汇总失败", e))
}

/// `GET /admin/retention/{org}`：多维检索留存元数据（org 强制隔离 + keyset 分页 + 落审计）。
/// 未配留存 → 503；检索失败 → 502（已留痕）。
pub async fn search_retention(
    State(state): State<AppState>,
    // 内容读取两路（ADR 0015 Step 2c→Owner 直读）：平台 break-glass 挂 `ContentReadGrant`、租户 Owner 直读本
    // 组织挂 `AdminActor`；中间件 admin_authz 必给其一（租户运维/审计、平台无 token 角色在中间件已 403）。
    break_glass: Option<Extension<crate::admin_auth::ContentReadGrant>>,
    owner_actor: Option<Extension<crate::admin_auth::AdminActor>>,
    Path(org): Path<String>,
    Query(params): Query<RetentionSearchParams>,
) -> Result<Json<RecordPage>, AdminError> {
    let actor = content_read_actor(
        &state,
        break_glass.as_ref().map(|e| &e.0),
        owner_actor.as_ref().map(|e| &e.0),
    );
    let Some(reader) = state.retention_reader() else {
        // 未配留存：读取尝试仍留痕再回 503（先留痕，对齐 delete 侧 not-configured 审计；grok P2）。
        audit_retention_read(
            &state,
            "retention.search",
            &org,
            format!("retention:{org}"),
            AuditResult::Error("retention 未配置（无 FFLOCORE_CLICKHOUSE_URL）".to_string()),
            &actor,
        )
        .await;
        return Err(AdminError::with_status(
            StatusCode::SERVICE_UNAVAILABLE,
            "网关未配置内容留存（FFLOCORE_CLICKHOUSE_URL），无留存可检索。".to_string(),
        ));
    };
    let q = params.into_query(org.clone());
    let result = reader.search(&q).await;
    let audit_result = match &result {
        Ok(_) => AuditResult::Ok,
        Err(e) => AuditResult::Error(e.to_string()),
    };
    audit_retention_read(
        &state,
        "retention.search",
        &org,
        format!("retention:{org}"),
        audit_result,
        &actor,
    )
    .await;
    result
        .map(Json)
        .map_err(|e| map_retention_err("留存检索失败", e))
}

/// `GET /admin/retention/{org}/{trace}`：读单 trace 元数据（org+trace 隔离 + 落审计）。
/// 未配 → 503；不存在 → 404；读失败 → 502。审计记访问尝试（含未命中，先留痕）。
pub async fn get_retention_record(
    State(state): State<AppState>,
    // 内容读取两路（见 `search_retention`）：平台 break-glass ⊕ 租户 Owner 直读本组织。
    break_glass: Option<Extension<crate::admin_auth::ContentReadGrant>>,
    owner_actor: Option<Extension<crate::admin_auth::AdminActor>>,
    Path((org, trace)): Path<(String, String)>,
) -> Result<Json<RecordMeta>, AdminError> {
    let actor = content_read_actor(
        &state,
        break_glass.as_ref().map(|e| &e.0),
        owner_actor.as_ref().map(|e| &e.0),
    );
    let Some(reader) = state.retention_reader() else {
        // 未配留存：读取尝试仍留痕再回 503（先留痕，grok P2）。
        audit_retention_read(
            &state,
            "retention.get",
            &org,
            format!("retention:{org}/{trace}"),
            AuditResult::Error("retention 未配置（无 FFLOCORE_CLICKHOUSE_URL）".to_string()),
            &actor,
        )
        .await;
        return Err(AdminError::with_status(
            StatusCode::SERVICE_UNAVAILABLE,
            "网关未配置内容留存（FFLOCORE_CLICKHOUSE_URL），无留存可读。".to_string(),
        ));
    };
    let result = reader.get_record(&org, &trace).await;
    let audit_result = match &result {
        Ok(_) => AuditResult::Ok,
        Err(e) => AuditResult::Error(e.to_string()),
    };
    audit_retention_read(
        &state,
        "retention.get",
        &org,
        format!("retention:{org}/{trace}"),
        audit_result,
        &actor,
    )
    .await;
    match result {
        Ok(Some(meta)) => Ok(Json(meta)),
        Ok(None) => Err(AdminError::with_status(
            StatusCode::NOT_FOUND,
            format!("未找到 trace {trace}（org={org}）"),
        )),
        Err(e) => Err(map_retention_err("留存读取失败", e)),
    }
}

/// `GET /admin/retention/{org}/{trace}/replay`：回放 req/resp/thinking（**实际脱敏内容** + 脱敏横幅）。
/// 最敏感读、**每次强制落审计**（含未命中，先留痕）。未配 → 503；不存在 → 404；读失败 → 502。
pub async fn replay_retention(
    State(state): State<AppState>,
    // 内容读取两路（见 `search_retention`）：最敏感读（实际脱敏内容回放），每次强制落审计——平台 break-glass
    // 标 break-glass，租户 Owner 直读本组织标 owner。
    break_glass: Option<Extension<crate::admin_auth::ContentReadGrant>>,
    owner_actor: Option<Extension<crate::admin_auth::AdminActor>>,
    Path((org, trace)): Path<(String, String)>,
) -> Result<Json<ReplayBundle>, AdminError> {
    let actor = content_read_actor(
        &state,
        break_glass.as_ref().map(|e| &e.0),
        owner_actor.as_ref().map(|e| &e.0),
    );
    let Some(reader) = state.retention_reader() else {
        // 未配留存：回放尝试仍留痕再回 503（内容回放尤须留痕，grok P2）。
        audit_retention_read(
            &state,
            "retention.replay",
            &org,
            format!("retention:{org}/{trace}"),
            AuditResult::Error("retention 未配置（无 FFLOCORE_CLICKHOUSE_URL）".to_string()),
            &actor,
        )
        .await;
        return Err(AdminError::with_status(
            StatusCode::SERVICE_UNAVAILABLE,
            "网关未配置内容留存（FFLOCORE_CLICKHOUSE_URL），无留存可回放。".to_string(),
        ));
    };
    let result = reader.replay(&org, &trace).await;
    let audit_result = match &result {
        Ok(_) => AuditResult::Ok,
        Err(e) => AuditResult::Error(e.to_string()),
    };
    audit_retention_read(
        &state,
        "retention.replay",
        &org,
        format!("retention:{org}/{trace}"),
        audit_result,
        &actor,
    )
    .await;
    match result {
        Ok(Some(bundle)) => Ok(Json(bundle)),
        Ok(None) => Err(AdminError::with_status(
            StatusCode::NOT_FOUND,
            format!("未找到 trace {trace}（org={org}）"),
        )),
        Err(e) => Err(map_retention_err("留存回放失败", e)),
    }
}

// ──────────────────────────────────────────────────────────────────────────
// P5.2a 知识抽取导出（F9.2）：`GET /admin/retention/{org}/export`（auditor tier）。
// 取证读（search/get/replay）之上**多一道 D-OPTIN 挖掘授权门**（ADR 0011 D4，红线 §6.2）；
// 指针式（元数据 + 四维 provenance + 源指针，无内容体，内容走 replay）；机械启发式过滤（纯机械）。
// 序：503（未配 CH）→ 403 `mining_not_opted_in`（未 opt-in）→ 200 空页可 / 502；全路径 org-scoped 落审计。
// ──────────────────────────────────────────────────────────────────────────

/// `GET /admin/retention/{org}/export` 的可选 query（收窄维 + keyset + 机械启发式过滤）。
#[derive(Debug, Default, Deserialize)]
pub struct ExportSearchParams {
    pub team_id: Option<String>,
    pub project_id: Option<String>,
    pub virtual_key_id: Option<String>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub from_ts: Option<String>,
    pub to_ts: Option<String>,
    pub limit: Option<u32>,
    pub cursor_ts: Option<String>,
    pub cursor_trace_id: Option<String>,
    /// 机械启发式：剔 `output_tokens < 阈值`（低 token）。
    pub min_output_tokens: Option<u64>,
    /// 机械启发式：剔指定 finish_reason（逗号分隔，如 `error,content_filter`；上限 [`MAX_EXCLUDE_REASONS`]）。
    pub exclude_finish_reasons: Option<String>,
}

impl ExportSearchParams {
    /// 解析逗号分隔的 `exclude_finish_reasons`（去空白 / 空项；超 [`MAX_EXCLUDE_REASONS`] → `Err`）。
    fn parse_exclude_reasons(&self) -> Result<Vec<String>, AdminError> {
        let reasons: Vec<String> = match &self.exclude_finish_reasons {
            Some(s) => s
                .split(',')
                .map(|r| r.trim())
                .filter(|r| !r.is_empty())
                .map(|r| r.to_string())
                .collect(),
            None => Vec::new(),
        };
        if reasons.len() > MAX_EXCLUDE_REASONS {
            return Err(AdminError::with_status(
                StatusCode::BAD_REQUEST,
                format!(
                    "exclude_finish_reasons 超上限（{} > {MAX_EXCLUDE_REASONS}）",
                    reasons.len()
                ),
            ));
        }
        Ok(reasons)
    }

    /// 稳定的 filter 指纹（审计 `target` 后缀，留痕「导出了哪个切片」，grok P2）。仅含已设维。
    fn fingerprint(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(v) = &self.team_id {
            parts.push(format!("team={v}"));
        }
        if let Some(v) = &self.project_id {
            parts.push(format!("project={v}"));
        }
        if let Some(v) = &self.virtual_key_id {
            parts.push(format!("vkey={v}"));
        }
        if let Some(v) = &self.model {
            parts.push(format!("model={v}"));
        }
        if let Some(v) = &self.provider {
            parts.push(format!("provider={v}"));
        }
        if let Some(v) = &self.from_ts {
            parts.push(format!("from={v}"));
        }
        if let Some(v) = &self.to_ts {
            parts.push(format!("to={v}"));
        }
        if let Some(n) = self.min_output_tokens {
            parts.push(format!("min_out={n}"));
        }
        if let Some(v) = &self.exclude_finish_reasons {
            parts.push(format!("excl={v}"));
        }
        if let Some(l) = self.limit {
            parts.push(format!("limit={l}"));
        }
        if self.cursor_ts.is_some() || self.cursor_trace_id.is_some() {
            parts.push("cursor=1".to_string());
        }
        parts.join("&")
    }

    /// 构造 [`ExportQuery`]（收窄维 + keyset 复用 search 思路 + 机械启发式过滤）。
    fn into_export_query(self, org: String, exclude_finish_reasons: Vec<String>) -> ExportQuery {
        let cursor = match (self.cursor_ts, self.cursor_trace_id) {
            (Some(ts), Some(trace_id)) => Some(Cursor { ts, trace_id }),
            _ => None,
        };
        let mut q = RecordQuery::new(org);
        q.team_id = self.team_id;
        q.project_id = self.project_id;
        q.virtual_key_id = self.virtual_key_id;
        q.model = self.model;
        q.provider = self.provider;
        q.from_ts = self.from_ts;
        q.to_ts = self.to_ts;
        if let Some(l) = self.limit {
            q.limit = l;
        }
        q.cursor = cursor;
        ExportQuery {
            query: q,
            filter: HeuristicFilter {
                min_output_tokens: self.min_output_tokens,
                exclude_finish_reasons,
            },
        }
    }
}

/// `GET /admin/retention/{org}/export`：批量导出元数据 + provenance（指针式，无内容体）供上层挖掘。
/// 序：503（未配）→ 403 `mining_not_opted_in`（未 opt-in）→ 200 `ExportPage`（含空页）/ 502；
/// 全路径 org-scoped 落 `retention.export` 审计（`target` 带 filter 指纹；403/503 先留痕）。
pub async fn export_retention(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path(org): Path<String>,
    Query(params): Query<ExportSearchParams>,
) -> Result<Json<ExportPage>, AdminError> {
    // export = 指针式元数据 + provenance（无内容体，内容走 break-glass replay），ReadCatalog 档 → 审计标角色。
    let actor = actor.as_str().to_string();
    let fp = params.fingerprint();
    let target = format!("retention:{org}?{fp}");

    // 1) 未配 CH → 503（先留痕）。
    let Some(exporter) = state.extraction_exporter() else {
        audit_retention_read(
            &state,
            "retention.export",
            &org,
            target,
            AuditResult::Error("retention 未配置（无 FFLOCORE_CLICKHOUSE_URL）".to_string()),
            &actor,
        )
        .await;
        return Err(AdminError::with_status(
            StatusCode::SERVICE_UNAVAILABLE,
            "网关未配置内容留存（FFLOCORE_CLICKHOUSE_URL），无留存可导出。".to_string(),
        ));
    };

    // 2) 未 opt-in → 403 + code=mining_not_opted_in（先留痕；机器可辨于 401/角色 403）。
    if !state.mining_optin().is_opted_in(&org) {
        audit_retention_read(
            &state,
            "retention.export",
            &org,
            target,
            AuditResult::Error("org 未 opt-in P5 挖掘".to_string()),
            &actor,
        )
        .await;
        return Err(AdminError::with_code(
            StatusCode::FORBIDDEN,
            "mining_not_opted_in",
            format!("org {org} 未开启 P5 数据挖掘（须显式 opt-in，见 FFLOCORE_P5_MINING_OPTIN）。"),
        ));
    }

    // 3) 校验机械启发式（超 MAX_EXCLUDE_REASONS → 400，先留痕）。
    let exclude_reasons = match params.parse_exclude_reasons() {
        Ok(r) => r,
        Err(e) => {
            audit_retention_read(
                &state,
                "retention.export",
                &org,
                target,
                AuditResult::Error("exclude_finish_reasons 超上限".to_string()),
                &actor,
            )
            .await;
            return Err(e);
        }
    };

    // 4) 导出 + 落审计（成功 / 502 均记，target 带 filter 指纹）。
    let eq = params.into_export_query(org.clone(), exclude_reasons);
    let result = exporter.export(&eq).await;
    let audit_result = match &result {
        Ok(_) => AuditResult::Ok,
        Err(e) => AuditResult::Error(e.to_string()),
    };
    audit_retention_read(
        &state,
        "retention.export",
        &org,
        target,
        audit_result,
        &actor,
    )
    .await;
    result
        .map(Json)
        .map_err(|e| map_retention_err("留存导出失败", e))
}

// ──────────────────────────────────────────────────────────────────────────
// P5.2b·F9.3.2 去重冗余报告（`GET /admin/retention/{org}/dedup`）。
// 机械精确去重（CH `GROUP BY` 指纹 → 同指纹簇 + 计数 + 累计 token + 代表 trace 指针）。**只哈希 + 计数 +
// 指针、无内容内联** → 与 export 同档 **ReadCatalog + TenantScoped**（≠ recalibrate 内联脱敏内容的
// break-glass）。序：503（未配）→ 403 `mining_not_opted_in`（未 opt-in）→ 200 报告（含空）/ 502。
// 只读、零写、**绝不改写客户端 prompt**（ADR 0012 D3 红线）。
// ──────────────────────────────────────────────────────────────────────────

/// `GET /admin/retention/{org}/dedup` 的可选 query（收窄维 + 重复阈值 + 簇数上限）。
#[derive(Debug, Default, Deserialize)]
pub struct DedupParams {
    pub team_id: Option<String>,
    pub project_id: Option<String>,
    pub virtual_key_id: Option<String>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub from_ts: Option<String>,
    pub to_ts: Option<String>,
    /// 簇数上限（clamp 到 MAX_PAGE；满簇 → 报告 `truncated=true`）。
    pub limit: Option<u32>,
    /// 只报 `count >= min_count` 的簇（下限 2；缺省 = 2）。
    pub min_count: Option<u64>,
}

impl DedupParams {
    /// 稳定 filter 指纹（审计 `target` 后缀，留痕「去重分析了哪个切片」）。仅含已设维。
    fn fingerprint(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(v) = &self.team_id {
            parts.push(format!("team={v}"));
        }
        if let Some(v) = &self.project_id {
            parts.push(format!("project={v}"));
        }
        if let Some(v) = &self.virtual_key_id {
            parts.push(format!("vkey={v}"));
        }
        if let Some(v) = &self.model {
            parts.push(format!("model={v}"));
        }
        if let Some(v) = &self.provider {
            parts.push(format!("provider={v}"));
        }
        if let Some(v) = &self.from_ts {
            parts.push(format!("from={v}"));
        }
        if let Some(v) = &self.to_ts {
            parts.push(format!("to={v}"));
        }
        if let Some(l) = self.limit {
            parts.push(format!("limit={l}"));
        }
        if let Some(n) = self.min_count {
            parts.push(format!("min_count={n}"));
        }
        parts.join("&")
    }

    /// 构造 [`DedupQuery`]（org 强制 + 可选收窄 + 阈值）。
    fn into_dedup_query(self, org: String) -> DedupQuery {
        let mut dq = DedupQuery::new(org);
        dq.query.team_id = self.team_id;
        dq.query.project_id = self.project_id;
        dq.query.virtual_key_id = self.virtual_key_id;
        dq.query.model = self.model;
        dq.query.provider = self.provider;
        dq.query.from_ts = self.from_ts;
        dq.query.to_ts = self.to_ts;
        if let Some(l) = self.limit {
            dq.query.limit = l;
        }
        if let Some(n) = self.min_count {
            dq.min_count = n;
        }
        dq
    }
}

/// 计去重 outcome（闭集标签，基数有界；org/指纹/model 绝不当 label）。
fn record_dedup_outcome(outcome: &'static str) {
    use fflocore_observability::names;
    metrics::counter!(names::MINING_DEDUP_TOTAL, names::L_OUTCOME => outcome).increment(1);
}

/// `GET /admin/retention/{org}/dedup`（P5.2b·F9.3.2）：机械精确去重冗余报告（指针式、无内容内联）。
/// 序：503（未配）→ 403 `mining_not_opted_in`（未 opt-in）→ 200 `DedupReport`（含空）/ 502；
/// 全路径 org-scoped 落 `retention.dedup` 审计（`target` 带 filter 指纹；403/503 先留痕）。
pub async fn dedup_retention(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path(org): Path<String>,
    Query(params): Query<DedupParams>,
) -> Result<Json<DedupReport>, AdminError> {
    // dedup = 指纹哈希 + 聚合计数 + 代表指针（**无内容内联**）→ ReadCatalog 档（同 export，非 break-glass）。
    let actor = actor.as_str().to_string();
    let fp = params.fingerprint();
    let target = format!("retention:{org}?{fp}");

    // 1) 未配 CH → 503（先留痕）。
    let Some(analyzer) = state.dedup_analyzer() else {
        audit_retention_read(
            &state,
            "retention.dedup",
            &org,
            target,
            AuditResult::Error("retention 未配置（无 FFLOCORE_CLICKHOUSE_URL）".to_string()),
            &actor,
        )
        .await;
        record_dedup_outcome("not_configured");
        return Err(AdminError::with_status(
            StatusCode::SERVICE_UNAVAILABLE,
            "网关未配置内容留存（FFLOCORE_CLICKHOUSE_URL），无留存可去重。".to_string(),
        ));
    };

    // 2) 未 opt-in → 403 + code=mining_not_opted_in（先留痕；机器可辨于 401/角色 403）。
    if !state.mining_optin().is_opted_in(&org) {
        audit_retention_read(
            &state,
            "retention.dedup",
            &org,
            target,
            AuditResult::Error("org 未 opt-in P5 挖掘".to_string()),
            &actor,
        )
        .await;
        record_dedup_outcome("not_opted_in");
        return Err(AdminError::with_code(
            StatusCode::FORBIDDEN,
            "mining_not_opted_in",
            format!("org {org} 未开启 P5 数据挖掘（须显式 opt-in，见 FFLOCORE_P5_MINING_OPTIN）。"),
        ));
    }

    // 3) 去重分析 + 落审计（成功 / 502 均记，target 带 filter 指纹）。
    let dq = params.into_dedup_query(org.clone());
    let result = analyzer.analyze(&dq).await;
    let audit_result = match &result {
        Ok(_) => AuditResult::Ok,
        Err(e) => AuditResult::Error(e.to_string()),
    };
    audit_retention_read(
        &state,
        "retention.dedup",
        &org,
        target,
        audit_result,
        &actor,
    )
    .await;
    record_dedup_outcome(if result.is_ok() { "ok" } else { "error" });
    result
        .map(Json)
        .map_err(|e| map_retention_err("留存去重分析失败", e))
}
