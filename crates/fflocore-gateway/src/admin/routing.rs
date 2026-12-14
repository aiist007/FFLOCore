//! `admin::routing` —— 从 admin.rs 按域拆出（纯移动，无逻辑变更）。
use super::*;

// ──────────────────────────────────────────────────────────────────────────
// P5.2b·F9.3.1 路由离线再校准（`GET /admin/retention/{org}/recalibrate`）。
// 用历史脱敏语料 + 现行语义策略产**重校准提案**（代表性 utterances + 阈值曲线 + rationale），
// **只提案、绝不自动 live**（ADR 0012 D2，运维 review→shadow→灰度）。提案内联脱敏 query 文本（utterances）
// = 留存内容 → 与 replay 同档 **break-glass content-read**（D-PRIV，非 export 的 ReadCatalog）。
// ──────────────────────────────────────────────────────────────────────────

/// `GET /admin/retention/{org}/recalibrate` 的可选 query（取样 scope 收窄 + 上限）。
#[derive(Debug, Default, Deserialize)]
pub struct RecalibrateParams {
    pub team_id: Option<String>,
    pub project_id: Option<String>,
    pub virtual_key_id: Option<String>,
    pub from_ts: Option<String>,
    pub to_ts: Option<String>,
    /// 取样上限（默认 100，clamp 到 [1, 500]）：控制 replay + embed 的离线 I/O 量。
    pub sample_limit: Option<u32>,
}

/// 再校准取样上限默认值（离线分析，replay+embed 每条一次 I/O）。
const RECALIBRATE_DEFAULT_SAMPLE_LIMIT: u32 = 100;

/// 再校准取料扫描页预算上限（keyset 翻页累积合格样本时的页数封顶）：合格性（full 档 + 确证脱敏）是页内
/// 过滤、非 scope 谓词，故须翻页才不漏页外合格样本；封顶防 mixed-tier / 无合格行的 org 退化成全表扫
/// （最多 RECALIBRATE_MAX_SCAN_PAGES × MAX_PAGE 行）。
const RECALIBRATE_MAX_SCAN_PAGES: u32 = 10;

impl RecalibrateParams {
    /// 稳定的 scope 指纹（审计 `target` 后缀，留痕「再校准取了哪个切片」）。仅含已设维。
    fn scope_fingerprint(&self) -> String {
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
        if let Some(v) = &self.from_ts {
            parts.push(format!("from={v}"));
        }
        if let Some(v) = &self.to_ts {
            parts.push(format!("to={v}"));
        }
        if let Some(n) = self.sample_limit {
            parts.push(format!("limit={n}"));
        }
        parts.join("&")
    }

    /// 目标合格样本数（= clamp 后的 sample_limit；翻页累积到此数即停）。
    fn target_samples(&self) -> usize {
        self.sample_limit
            .unwrap_or(RECALIBRATE_DEFAULT_SAMPLE_LIMIT)
            .clamp(1, fflocore_retention::reader::MAX_PAGE) as usize
    }

    /// 构造取料**扫描**查询（收窄维 + 整页 [`MAX_PAGE`](fflocore_retention::reader::MAX_PAGE) 扫描，cursor=None
    /// 起始；无机械启发式——再校准要全量 query 内容）。合格性（full 档 + 确证脱敏）在页内过滤、非 scope 谓词，
    /// 故 limit 取整页、由调用方 keyset 翻页累积够 `target_samples` 为止（codex P2：否则 mixed-tier 首页漏页外合格样本）。
    fn into_scan_query(self, org: String) -> ExportQuery {
        let mut q = RecordQuery::new(org);
        q.team_id = self.team_id;
        q.project_id = self.project_id;
        q.virtual_key_id = self.virtual_key_id;
        q.from_ts = self.from_ts;
        q.to_ts = self.to_ts;
        q.limit = fflocore_retention::reader::MAX_PAGE;
        ExportQuery {
            query: q,
            filter: HeuristicFilter::default(),
        }
    }
}

/// 计再校准 outcome（闭集标签，基数有界；org/类别绝不当 label）。
fn record_recalibrate_outcome(outcome: &'static str) {
    use fflocore_observability::names;
    metrics::counter!(names::MINING_RECALIBRATE_TOTAL, names::L_OUTCOME => outcome).increment(1);
}

/// `GET /admin/retention/{org}/recalibrate`（P5.2b·F9.3.1）：产路由再校准**提案**（不自动 live）。
///
/// **承重边界**：提案内联脱敏 query 文本（utterances）= 留存内容 → break-glass content-read（中间件先判，
/// 含超管无 token 也 403）+ D-OPTIN 挖掘门 + 强制审计 `routing.recalibrate`。embedding 复用现行 embedder
/// （同向量空间）。**只读、零写、绝不改运行策略**。
///
/// 序（break-glass 门由中间件先判）：503（CH/reader/embedder 未配）→ 403 `mining_not_opted_in`（未 opt-in）
/// → 409 `no_semantic_policy`（该 org 无现行语义档，无质心可重算）→ 200 提案 / 502（取料失败）。全路径落审计。
pub async fn recalibrate_routing(
    State(state): State<AppState>,
    // 内容读取两路（见 `search_retention`）：提案内联脱敏 query 内容，与 replay 同档，每次强制落审计——平台
    // break-glass 标 break-glass，租户 Owner 直读本组织标 owner。
    break_glass: Option<Extension<crate::admin_auth::ContentReadGrant>>,
    owner_actor: Option<Extension<crate::admin_auth::AdminActor>>,
    Path(org): Path<String>,
    Query(params): Query<RecalibrateParams>,
) -> Result<Json<fflocore_routing::RecalibrationProposal>, AdminError> {
    let actor = content_read_actor(
        &state,
        break_glass.as_ref().map(|e| &e.0),
        owner_actor.as_ref().map(|e| &e.0),
    );
    let base_target = format!("retention:{org}?{}", params.scope_fingerprint());

    // 落审计 + 计 metric + 返错的统一收口（每个早退路径先留痕）。
    macro_rules! fail {
        ($outcome:expr, $audit_msg:expr, $err:expr) => {{
            audit_retention_read(
                &state,
                "routing.recalibrate",
                &org,
                base_target.clone(),
                AuditResult::Error($audit_msg.to_string()),
                &actor,
            )
            .await;
            record_recalibrate_outcome($outcome);
            return Err($err);
        }};
    }

    // 1) 留存导出底座未配（无 CH）→ 503。
    let Some(exporter) = state.extraction_exporter() else {
        fail!(
            "not_configured",
            "retention 未配置（无 FFLOCORE_CLICKHOUSE_URL）",
            AdminError::with_status(
                StatusCode::SERVICE_UNAVAILABLE,
                "网关未配置内容留存（FFLOCORE_CLICKHOUSE_URL），无语料可再校准。".to_string(),
            )
        );
    };
    // 2) 回放 reader 未配 → 503（取 query 文本须 replay full 档内容）。
    let Some(reader) = state.retention_reader() else {
        fail!(
            "not_configured",
            "retention reader 未配置",
            AdminError::with_status(
                StatusCode::SERVICE_UNAVAILABLE,
                "网关未配置留存回放，无法取 query 文本再校准。".to_string(),
            )
        );
    };
    // 3) embedder 未配 → 503（无法把 query 算成向量重算质心）。
    let Some(embedder) = state.embedder() else {
        fail!(
            "not_configured",
            "embedder 未配置（无语义路由意图）",
            AdminError::with_status(
                StatusCode::SERVICE_UNAVAILABLE,
                "网关未配置 embedder（FFLOCORE_ROUTING_EMBEDDER_*），无法再校准语义质心。"
                    .to_string(),
            )
        );
    };
    // 4) 未 opt-in → 403 mining_not_opted_in（机器可辨于 401/角色 403；先留痕）。
    if !state.mining_optin().is_opted_in(&org) {
        fail!(
            "not_opted_in",
            "org 未 opt-in P5 挖掘",
            AdminError::with_code(
                StatusCode::FORBIDDEN,
                "mining_not_opted_in",
                format!(
                    "org {org} 未开启 P5 数据挖掘（须显式 opt-in，见 FFLOCORE_P5_MINING_OPTIN）。"
                ),
            )
        );
    }
    // 5) 现行语义策略（router 未配 / 该 org 无语义档）→ 409 no_semantic_policy（无质心可重算）。
    let Some(current) = state
        .router()
        .and_then(|r| r.semantic_policy_for(Some(&org)))
    else {
        fail!(
            "no_semantic_policy",
            "该 org 无现行语义路由策略",
            AdminError::with_code(
                StatusCode::CONFLICT,
                "no_semantic_policy",
                format!(
                    "org {org} 无现行语义路由策略（[semantic] 档），无质心可再校准；先配语义路由再来。"
                ),
            )
        );
    };

    // 6) 取料：keyset 翻页 export，按页累积**合格**样本（full 档 + 确证脱敏）直至够 target 或扫满页预算。
    //    合格性是页内过滤（tier/脱敏非 scope 谓词）→ 必须翻页累积，否则 mixed-tier 首页可能漏掉页外合格
    //    样本（codex P2）；页预算 [`RECALIBRATE_MAX_SCAN_PAGES`] 封顶，防无合格行的 org 退化成全表扫。
    let target = params.target_samples();
    let mut eq = params.into_scan_query(org.clone());
    let mut samples: Vec<fflocore_routing::RecalibrationSample> = Vec::new();
    let mut pages_scanned = 0u32;
    'gather: loop {
        let page = match exporter.export(&eq).await {
            Ok(p) => p,
            Err(e) => fail!(
                "error",
                format!("再校准取料失败：{e}"),
                map_retention_err("再校准取料失败", e)
            ),
        };
        pages_scanned += 1;
        let next_cursor = page.next_cursor;
        for row in page.rows {
            // 仅 full 档有 S3 大对象可 replay 出内容；metadata/off 档无内容、跳过（诚实边界）。
            if row.retention_tier != RetentionTier::Full.as_str() {
                continue;
            }
            // 纵深防御（提案内联 query 文本为 utterances）：只取**捕获时确证脱敏**的行——虽 F11 boot 闸已逼
            // full 档 org 启 PII guardrail，但内联内容的端点不单靠上游闸，旧行/未脱敏行（=0，fail-closed）一律跳，
            // 杜绝原始 PII 漏进提案 config。
            if row.redacted_at_capture != 1 {
                continue;
            }
            // 任一取料/解析/embed 失败 → 跳过该样本（best-effort 离线分析，单条失败不毁整批）。
            let Ok(Some(bundle)) = reader.replay(&org, &row.trace_id).await else {
                continue;
            };
            let Some(req_val) = bundle.request else {
                continue;
            };
            let Ok(ir) = serde_json::from_value::<fflocore_ir::IrRequest>(req_val) else {
                continue;
            };
            let Some(query) = fflocore_routing::extract_query(&ir) else {
                continue;
            };
            if let Ok(vector) = embedder.embed(&query).await
                && !vector.is_empty()
            {
                samples.push(fflocore_routing::RecalibrationSample {
                    query_text: query,
                    embedding: vector,
                });
                if samples.len() >= target {
                    break 'gather; // 够数即停（不空耗剩余 replay+embed I/O）。
                }
            }
        }
        // 翻下一页：仍有续页 **且** 未超页预算才继续；否则停（合格样本可能不足 target，rationale 诚实回报）。
        match next_cursor {
            Some(cursor) if pages_scanned < RECALIBRATE_MAX_SCAN_PAGES => {
                eq.query.cursor = Some(cursor);
            }
            _ => break,
        }
    }
    let gathered = samples.len();
    let proposal = fflocore_routing::propose_recalibration(&fflocore_routing::RecalibrationInput {
        current: &current,
        samples,
    });

    // 7) 成功落审计（target 带 scope 指纹 + 实际取样数）+ 计 ok。
    audit_retention_read(
        &state,
        "routing.recalibrate",
        &org,
        format!("{base_target}&samples={gathered}"),
        AuditResult::Ok,
        &actor,
    )
    .await;
    record_recalibrate_outcome("ok");
    Ok(Json(proposal))
}

pub(crate) async fn remove_provider_inner(
    state: &AppState,
    provider: &str,
    only_alias: Option<&str>,
) -> Result<RemoveProviderResponse, AdminError> {
    let _cfg_guard = CONFIG_WRITE_LOCK.lock().await;
    if provider.is_empty() {
        return Err(AdminError::with_status(
            StatusCode::BAD_REQUEST,
            "provider 名不能为空。".to_string(),
        ));
    }
    let Some(path) = state.tz_config_path().map(|p| p.to_path_buf()) else {
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "网关未配置 FFLOCORE_TZ_CONFIG,无活配置文件可改。".to_string(),
        ));
    };

    let original = tokio::fs::read_to_string(&path).await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("读取活配置失败: {e}"))
    })?;

    let (updated, outcome) =
        remove_provider_from_config(&original, provider, only_alias).map_err(|e| match e {
            RemoveProviderError::Corrupt(m) => AdminError::with_status(
                StatusCode::BAD_GATEWAY,
                format!("现有活配置解析失败,拒绝改动: {m}"),
            ),
            RemoveProviderError::NotFound => AdminError::with_status(
                StatusCode::NOT_FOUND,
                match only_alias {
                    Some(a) => format!("模型「{a}」的链上没有供应商「{provider}」,未做改动。"),
                    None => format!("活配置中无供应商「{provider}」的任何引用,未做改动。"),
                },
            ),
            RemoveProviderError::WouldEmptyModel(a) => AdminError::with_status(
                StatusCode::CONFLICT,
                format!(
                    "「{provider}」是模型「{a}」链上最后一条线路,摘掉等于删掉整个模型——未做改动。\
                     确实要删这个模型请走「删除模型」(它有自己的确认流程)。\
                     若你看到的链不止一条,说明期间已被别处改动,请刷新后重看。"
                ),
            ),
        })?;

    atomic_write_config(&path, &updated).await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("写入活配置失败: {e}"))
    })?;

    match state.reload().await {
        Ok(kernel_status) => {
            let note = if let Some(a) = only_alias
                && outcome.removed_models.is_empty()
            {
                format!(
                    "已从模型「{a}」的 failover 链摘掉供应商「{provider}」并热重载生效（其它模型不受影响）。"
                )
            } else if outcome.removed_models.is_empty() {
                format!(
                    "已从 {} 个模型移除供应商「{provider}」并热重载生效。",
                    outcome.updated_models.len()
                )
            } else {
                format!(
                    "已移除供应商「{provider}」并热重载:{} 个模型保留、{} 个无 provider 的空模型一并删除。",
                    outcome.updated_models.len(),
                    outcome.removed_models.len()
                )
            };
            Ok(RemoveProviderResponse {
                removed_provider: provider.to_string(),
                updated_models: outcome.updated_models,
                removed_models: outcome.removed_models,
                kernel_status,
                note,
            })
        }
        Err(e) => {
            if let Err(rollback_err) = atomic_write_config(&path, &original).await {
                return Err(AdminError::with_status(
                    StatusCode::BAD_GATEWAY,
                    format!("重载失败({e});且回滚活配置失败({rollback_err})——请手动核对配置文件。"),
                ));
            }
            Err(AdminError::with_status(
                StatusCode::BAD_GATEWAY,
                format!("移除后重建内核失败,已回滚活配置(旧内核仍在服务): {e}"),
            ))
        }
    }
}

// `PUT /admin/providers/{alias}/routing`：重排某模型的 provider **failover 顺序**（operator tier）。
// 同模型多 provider 时，`routing = [...]` 数组顺序即 failover 优先级（首个为主、报错/超时依次回退）。本端点用
// `toml_edit` 仅**重写该数组顺序**（保留注释/格式/各 provider 子表）→ 原子写 → 热重载，**重载失败自动回滚**，
// 落审计 `provider.routing`。只**重排**不增删：新顺序须为当前 routing 的排列。
// 注：per-provider failover 超时（`timeouts.*`）随各 provider 子表，重排不迁移——若调换了主 provider，超时调优需另行处理。

/// 重排 routing 的纯逻辑错误（无 IO；HTTP 状态由 handler 收口）。
#[derive(Debug)]
pub(crate) enum ReorderRoutingError {
    /// 活配置非法 TOML（→ 502）。
    Corrupt(String),
    /// 该别名不在活配置 `[models.*]`（→ 404）。
    ModelNotFound,
    /// 该模型无 `routing` 数组或为空（→ 409，无可重排对象）。
    RoutingMissing,
    /// 新顺序不是当前 routing 的排列（增删 / 重复 / 引用不存在的 provider）（→ 400）。
    NotPermutation(String),
    /// routing 引用了无对应 `[models.<alias>.providers.<name>]` 绑定子表的幽灵 provider（配置漂移）（→ 409）。
    ProviderBindingMissing(String),
}

/// 纯函数：把 `[models.<alias>]` 的 `routing` 数组重排为 `new_routing`（须为现有 routing 的排列），
/// **保留其余注释/格式**（toml_edit）。Ok(重排后全文) / Err(分级错误)。可单测，无 IO。
pub(crate) fn reorder_routing_in_config(
    original: &str,
    alias: &str,
    new_routing: &[String],
) -> Result<String, ReorderRoutingError> {
    let mut doc: toml_edit::DocumentMut = original
        .parse()
        .map_err(|e: toml_edit::TomlError| ReorderRoutingError::Corrupt(e.to_string()))?;
    let model = doc
        .get_mut("models")
        .and_then(|i| i.as_table_mut())
        .and_then(|t| t.get_mut(alias))
        .and_then(|i| i.as_table_like_mut())
        .ok_or(ReorderRoutingError::ModelNotFound)?;

    let current: Vec<String> = model
        .get("routing")
        .and_then(|i| i.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if current.is_empty() {
        return Err(ReorderRoutingError::RoutingMissing);
    }

    // 校验：新顺序须为当前 routing 的**排列**（同集合、无重复、不增删）。
    let mut want = new_routing.to_vec();
    let mut have = current.clone();
    want.sort();
    have.sort();
    if want != have {
        return Err(ReorderRoutingError::NotPermutation(format!(
            "新顺序须为当前 failover 链 [{}] 的重排（仅排序，不增删 provider）",
            current.join(", ")
        )));
    }

    // 防御:routing 引用的每个 provider 都须有对应的 [models.<alias>.providers.<name>] 绑定子表。
    // 排列校验已保证 new_routing == current,故此处等价于核验活配置自身一致性——若引用了无绑定的
    // 幽灵 provider(配置漂移),fail-closed 拒绝重排,而非写回不一致配置赌热重载能兜。
    let bound = model.get("providers").and_then(|i| i.as_table_like());
    let missing: Vec<&str> = new_routing
        .iter()
        .map(String::as_str)
        .filter(|p| bound.map(|t| !t.contains_key(p)).unwrap_or(true))
        .collect();
    if !missing.is_empty() {
        return Err(ReorderRoutingError::ProviderBindingMissing(
            missing.join(", "),
        ));
    }

    // 重写 routing 数组（保留其余格式）。
    let mut arr = toml_edit::Array::new();
    for p in new_routing {
        arr.push(p.as_str());
    }
    model.insert("routing", toml_edit::value(arr));
    Ok(doc.to_string())
}

// ── 实时降本路由模式开关（B2）：外科式改 `FFLOCORE_ROUTING_POLICIES` 的 `[[routing_policy]]` mode ──

/// `{org}` 路径保留值：指默认策略行（`[[routing_policy]]` 无 `org_id`）。
pub(crate) const DEFAULT_ROUTING_ORG: &str = "default";

/// 合法路由模式（与 `config::RoutingPolicySeed::mode` / `parse_routing_mode` 一致）。
const ROUTING_MODES: [&str; 3] = ["off", "shadow", "live"];

#[derive(Debug)]
pub(crate) enum SetModeError {
    /// 现有路由策略文件解析失败（拒绝改动，旧 router 仍服务）。
    Corrupt(String),
    /// 非法 mode 串（须 off|shadow|live）。
    InvalidMode(String),
    /// 文件无 `[[routing_policy]]`，或无匹配该 org 的策略行（模式开关**不创建**策略，须先 author）。
    PolicyNotFound,
}

/// 在路由策略 TOML 里把匹配 `org` 的 `[[routing_policy]]` 的 `mode` 设为 `mode`（`toml_edit` 保留注释/格式）。
/// `org == "default"` 匹配无 `org_id` 的默认策略行；否则匹配 `org_id == org`。**只改已存在的策略行**
/// （无匹配 → `PolicyNotFound`，开关不凭空建策略）。纯函数：无 I/O，可离线单测。
pub(crate) fn set_mode_in_routing_config(
    original: &str,
    org: &str,
    mode: &str,
) -> Result<String, SetModeError> {
    if !ROUTING_MODES.contains(&mode) {
        return Err(SetModeError::InvalidMode(format!(
            "非法 mode {mode:?}（须 off|shadow|live）"
        )));
    }
    let mut doc: toml_edit::DocumentMut = original
        .parse()
        .map_err(|e: toml_edit::TomlError| SetModeError::Corrupt(e.to_string()))?;
    let policies = doc
        .get_mut("routing_policy")
        .and_then(|i| i.as_array_of_tables_mut())
        .ok_or(SetModeError::PolicyNotFound)?;
    // 审计 run-1：boot/reload 侧 HashMap 对重复选择子取「后行胜」，只改首个匹配行会让
    // off/shadow/live 切换打到陈旧行上静默失效（且跨重启持久）。此处先归一化为单行——
    // 改首个匹配行并删除其余重复行（高索引先删），镜像 set_rate_limit_in_toml 的去重纪律。
    // 配套：加载器 parse_routing_policies_str 已对重复选择子 fail-fast，此处兜住历史遗留文件。
    let matches: Vec<usize> = policies
        .iter()
        .enumerate()
        .filter(|(_, t)| {
            matches!(t.get("org_id").and_then(|v| v.as_str()), Some(o) if o == org)
                || (t.get("org_id").is_none() && org == DEFAULT_ROUTING_ORG)
        })
        .map(|(i, _)| i)
        .collect();
    let Some(&first) = matches.first() else {
        return Err(SetModeError::PolicyNotFound);
    };
    for &i in matches.iter().skip(1).rev() {
        policies.remove(i);
    }
    policies.get_mut(first).expect("first match 命中")["mode"] = toml_edit::value(mode);
    // `policies`（doc 的可变借用）在改写后即结束，方可 `doc.to_string()`（NLL，仿 reorder_routing_in_config）。
    Ok(doc.to_string())
}

/// 新建策略行 toml_edit 错误（纯逻辑，无 IO；HTTP 状态由 handler 收口）。
#[derive(Debug)]
pub(crate) enum CreatePolicyError {
    /// 现有路由策略文件解析失败（拒改，旧 router 续）（→ 502）。
    Corrupt(String),
    /// 非法 mode 串（须 off|shadow|live）（→ 400）。
    InvalidMode(String),
    /// 该 org 已有策略行（不重复建；改模式/规则走对应端点）（→ 409）。
    PolicyExists,
}

/// 为某 org **追加**一个最小 `[[routing_policy]]` 策略行（仅 `org_id` + `mode`，无 conditional/semantic）。
///
/// 与 [`set_mode_in_routing_config`]「不创建策略」相反——这是**显式建行**端点（控制台「为该组织新建策略」）：
/// 空策略合法（`conditional` 缺省空、`semantic` 缺省 None = 纯条件、boot 不需 embedder、零网络，见
/// `RoutingPolicySeed`），mode 决定是否路由；建好后再经条件/语义 CRUD 往里加规则。
/// `org=="default"` → 省略 `org_id`（默认策略行）。已存在该 org 行 → `PolicyExists`（幂等防重）。
/// `toml_edit` 保留既有注释/格式/其他策略行（绝不 serde 往返）。
pub(crate) fn create_policy_in_config(
    original: &str,
    org: &str,
    mode: &str,
) -> Result<String, CreatePolicyError> {
    if !ROUTING_MODES.contains(&mode) {
        return Err(CreatePolicyError::InvalidMode(format!(
            "非法 mode {mode:?}（须 off|shadow|live）"
        )));
    }
    let mut doc: toml_edit::DocumentMut = original
        .parse()
        .map_err(|e: toml_edit::TomlError| CreatePolicyError::Corrupt(e.to_string()))?;
    let policies = doc
        .entry("routing_policy")
        .or_insert_with(|| toml_edit::Item::ArrayOfTables(toml_edit::ArrayOfTables::new()))
        .as_array_of_tables_mut()
        .ok_or_else(|| CreatePolicyError::Corrupt("routing_policy 不是数组表".to_string()))?;
    let exists = policies
        .iter()
        .any(|t| match t.get("org_id").and_then(|v| v.as_str()) {
            Some(o) => o == org,
            None => org == DEFAULT_ROUTING_ORG,
        });
    if exists {
        return Err(CreatePolicyError::PolicyExists);
    }
    let mut row = toml_edit::Table::new();
    // default 行无 org_id（与 set_mode_in_routing_config 的匹配语义一致）。
    if org != DEFAULT_ROUTING_ORG {
        row["org_id"] = toml_edit::value(org);
    }
    row["mode"] = toml_edit::value(mode);
    policies.push(row);
    Ok(doc.to_string())
}

// ── 语义降本档 CRUD（Option A，ADR 0007 D9 首刀）：外科式改 `[[routing_policy].semantic]` 的
//    `score_threshold` 标量 + `[[routing_policy.semantic.categories]]` 数组表。全程 `toml_edit::DocumentMut`
//    保注释/未知字段/其他策略行（绝不 serde 往返）。**只改已存在的策略行 + 已存在的 [semantic] 块**
//    （不凭空建行/建块，与 B2 mode 开关同纪律）。──

/// 语义档 CRUD 的纯逻辑错误（无 IO；HTTP 状态由 handler 收口）。
#[derive(Debug)]
pub(crate) enum SemErr {
    /// 现有路由策略文件解析失败（拒改，旧 router 续）（→ 502）。
    Corrupt(String),
    /// 无 `[[routing_policy]]`，或无匹配该 org 的策略行（不凭空建策略行）（→ 404）。
    PolicyNotFound,
    /// 匹配的策略行无 `[semantic]` 块（不凭空建语义块；须先在 TOML 配）（→ 409）。
    NoSemanticBlock,
    /// 语义块内无该 `name` 类别（→ 404）。
    CategoryNotFound,
    /// 删除会清空 categories（最后一条 → 语义块空 = 非法、永不命中）（→ 409）。
    LastCategory,
    /// 入参非法（阈值越界 / utterances 空 / target_model 空 / tier 非法）（→ 400）。
    InvalidInput(String),
}

/// 导航到匹配 `org` 的 `[[routing_policy]]` 行的 `[semantic]` 子表（可变）。
/// 无 routing_policy / 无匹配行 → `PolicyNotFound`；匹配行无 semantic → `NoSemanticBlock`。
/// （`org == "default"` 匹配无 `org_id` 行，复用 [`DEFAULT_ROUTING_ORG`]，与 [`set_mode_in_routing_config`] 一致。）
fn semantic_table_mut<'d>(
    doc: &'d mut toml_edit::DocumentMut,
    org: &str,
) -> Result<&'d mut toml_edit::Table, SemErr> {
    let policies = doc
        .get_mut("routing_policy")
        .and_then(|i| i.as_array_of_tables_mut())
        .ok_or(SemErr::PolicyNotFound)?;
    let policy = policies
        .iter_mut()
        .find(|t| match t.get("org_id").and_then(|v| v.as_str()) {
            Some(o) => o == org,
            None => org == DEFAULT_ROUTING_ORG,
        })
        .ok_or(SemErr::PolicyNotFound)?;
    policy
        .get_mut("semantic")
        .and_then(|i| i.as_table_mut())
        .ok_or(SemErr::NoSemanticBlock)
}

/// 设某 org 现有 `[semantic]` 块的余弦阈值。阈值须 `0 < t <= 1`（与 `validate_semantic_seed` 一致，前置挡）。
pub(crate) fn set_semantic_threshold_in_config(
    original: &str,
    org: &str,
    threshold: f64,
) -> Result<String, SemErr> {
    if !(threshold > 0.0 && threshold <= 1.0) {
        return Err(SemErr::InvalidInput(format!(
            "非法 score_threshold {threshold}（须 0 < t <= 1）"
        )));
    }
    let mut doc: toml_edit::DocumentMut = original
        .parse()
        .map_err(|e: toml_edit::TomlError| SemErr::Corrupt(e.to_string()))?;
    {
        let sem = semantic_table_mut(&mut doc, org)?;
        sem["score_threshold"] = toml_edit::value(threshold);
    }
    Ok(doc.to_string())
}

/// upsert 一个语义类别：按 `name` 找现有 `[[semantic.categories]]` 表 → **字段级原地覆盖**
/// （utterances/target_model/tier，保该表注释与数组顺序）；无则**追加**一张新表。
/// 前置校验 utterances 非空 / target_model 非空 / tier 合法（`fflocore_routing::CostTier::parse`），
/// 不靠 reload 回滚兜输入错（与 `validate_semantic_seed` 同不变量）。
pub(crate) fn upsert_semantic_category_in_config(
    original: &str,
    org: &str,
    name: &str,
    utterances: &[String],
    target_model: &str,
    tier: &str,
) -> Result<String, SemErr> {
    if utterances.iter().all(|u| u.trim().is_empty()) {
        return Err(SemErr::InvalidInput(format!(
            "语义类别 {name:?} 的 utterances 不得为空"
        )));
    }
    if target_model.trim().is_empty() {
        return Err(SemErr::InvalidInput(format!(
            "语义类别 {name:?} 的 target_model 不得为空"
        )));
    }
    if fflocore_routing::CostTier::parse(tier).is_none() {
        return Err(SemErr::InvalidInput(format!(
            "非法 cost tier {tier:?}（须 cheap|strong|unknown）"
        )));
    }
    let mut doc: toml_edit::DocumentMut = original
        .parse()
        .map_err(|e: toml_edit::TomlError| SemErr::Corrupt(e.to_string()))?;
    {
        let sem = semantic_table_mut(&mut doc, org)?;
        let cats = sem
            .entry("categories")
            .or_insert_with(|| toml_edit::Item::ArrayOfTables(toml_edit::ArrayOfTables::new()))
            .as_array_of_tables_mut()
            .ok_or_else(|| SemErr::Corrupt("[semantic].categories 不是数组表".to_string()))?;
        let utter_arr: toml_edit::Array = utterances.iter().map(|u| u.as_str()).collect();
        // 先定位（不可变），再按 index 分支——避免 iter_mut().find() 的临时借用跨到 push（E0499）。
        let existing = cats
            .iter()
            .position(|t| t.get("name").and_then(|v| v.as_str()) == Some(name));
        match existing {
            // 原地覆盖（保注释/顺序），name 不动。
            Some(i) => {
                let cat = cats.get_mut(i).expect("idx 来自 position，必在界内");
                cat["utterances"] = toml_edit::value(utter_arr);
                cat["target_model"] = toml_edit::value(target_model);
                cat["tier"] = toml_edit::value(tier);
            }
            // 追加新表。
            None => {
                let mut cat = toml_edit::Table::new();
                cat["name"] = toml_edit::value(name);
                cat["utterances"] = toml_edit::value(utter_arr);
                cat["target_model"] = toml_edit::value(target_model);
                cat["tier"] = toml_edit::value(tier);
                cats.push(cat);
            }
        }
    }
    Ok(doc.to_string())
}

/// 删除某 org 语义块内 `name` 类别。无该类别 → `CategoryNotFound`；删后会空 → `LastCategory`
/// （空 categories 永不命中、`validate_semantic_seed` 拒空，故拒删最后一条）。
pub(crate) fn delete_semantic_category_in_config(
    original: &str,
    org: &str,
    name: &str,
) -> Result<String, SemErr> {
    let mut doc: toml_edit::DocumentMut = original
        .parse()
        .map_err(|e: toml_edit::TomlError| SemErr::Corrupt(e.to_string()))?;
    {
        let sem = semantic_table_mut(&mut doc, org)?;
        let cats = sem
            .get_mut("categories")
            .and_then(|i| i.as_array_of_tables_mut())
            .ok_or(SemErr::CategoryNotFound)?;
        let idx = cats
            .iter()
            .position(|t| t.get("name").and_then(|v| v.as_str()) == Some(name))
            .ok_or(SemErr::CategoryNotFound)?;
        if cats.len() == 1 {
            return Err(SemErr::LastCategory);
        }
        cats.remove(idx);
    }
    Ok(doc.to_string())
}

/// `PUT /admin/routing/{org}` 入参：目标模式（off|shadow|live）。
#[derive(Debug, Deserialize)]
pub struct SetRoutingModeRequest {
    pub mode: String,
}

/// 语义类别摘要（无 secrets）。含 `utterances` 供控制台编辑（话术非密、基数有界；console 是真源,
/// 不必二次读文件）。
#[derive(Debug, Serialize)]
pub struct RoutingCategorySummary {
    pub name: String,
    pub tier: String,
    pub target_model: String,
    /// 该类别的示例语句（命中标签集；前端编辑话术时回填）。
    pub utterances: Vec<String>,
}

/// 条件路由规则摘要（无 secrets）：忠实回显 `when` 谓词树。
///
/// **C（完整递归编辑）**：`when` 是 [`fflocore_config::ConditionSeed`] 忠实序列化（内部 tag `type` +
/// snake_case，与 TOML 同构、无 secret），任意嵌套 `$and/$or/$not` 树都能完整回显，控制台递归编辑器
/// 可直编（无可编辑性闸；合法性仅由 op/field 校验兜底）。
#[derive(Debug, Serialize)]
pub struct ConditionalRuleSummary {
    /// 规则在该 org `conditional` 数组里的位置（首命中即定的顺序；CRUD 寻址键）。
    pub index: usize,
    pub name: Option<String>,
    pub target_model: String,
    /// 忠实谓词树（控制台递归编辑器还原 / 编辑）。
    pub when: fflocore_config::ConditionSeed,
}

/// `GET`/`PUT /admin/routing/{org}` 出参：当前模式 + 策略摘要（无 secrets）。
#[derive(Debug, Serialize)]
pub struct RoutingStatusResponse {
    pub org_id: String,
    /// "off"|"shadow"|"live"，或 "none"（该 org 无策略行）。
    pub mode: String,
    /// 路由是否已配（`FFLOCORE_ROUTING_POLICIES` 在）。
    pub configured: bool,
    /// 条件路由规则数（= `conditional.len()`；保留供旧前端/摘要展示）。
    pub conditional_rules: usize,
    /// 条件路由规则全量（忠实谓词树，供控制台 CRUD）。
    pub conditional: Vec<ConditionalRuleSummary>,
    pub semantic_categories: Vec<RoutingCategorySummary>,
    pub score_threshold: Option<f32>,
}

/// 读路由策略文件 → 该 org（或 `default`）的现状摘要（GET 与 PUT 改后均复用；无 secrets）。
async fn routing_status_of(
    path: &std::path::Path,
    org: &str,
) -> Result<RoutingStatusResponse, AdminError> {
    let seeds = fflocore_config::load_routing_policies(path).map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("路由策略解析失败: {e}"))
    })?;
    let policy = seeds.iter().find(|s| match &s.org_id {
        Some(o) => o == org,
        None => org == DEFAULT_ROUTING_ORG,
    });
    Ok(match policy {
        Some(p) => RoutingStatusResponse {
            org_id: org.to_string(),
            mode: p.mode.clone(),
            configured: true,
            conditional_rules: p.conditional.len(),
            conditional: p
                .conditional
                .iter()
                .enumerate()
                .map(|(i, r)| ConditionalRuleSummary {
                    index: i,
                    name: r.name.clone(),
                    target_model: r.target_model.clone(),
                    when: r.when.clone(),
                })
                .collect(),
            semantic_categories: p
                .semantic
                .as_ref()
                .map(|s| {
                    s.categories
                        .iter()
                        .map(|c| RoutingCategorySummary {
                            name: c.name.clone(),
                            tier: c.tier.clone(),
                            target_model: c.target_model.clone(),
                            utterances: c.utterances.clone(),
                        })
                        .collect()
                })
                .unwrap_or_default(),
            score_threshold: p.semantic.as_ref().map(|s| s.score_threshold),
        },
        None => RoutingStatusResponse {
            org_id: org.to_string(),
            mode: "none".to_string(),
            configured: true,
            conditional_rules: 0,
            conditional: Vec::new(),
            semantic_categories: Vec::new(),
            score_threshold: None,
        },
    })
}

/// `GET /admin/routing/{org}`：读该 org（或 `default`）实时路由现状。未配 `FFLOCORE_ROUTING_POLICIES`
/// → 200 `configured=false`（路由未启用即一种状态，便于前端展示，不报错）。
pub async fn get_routing(
    State(state): State<AppState>,
    Path(org): Path<String>,
) -> Result<Json<RoutingStatusResponse>, AdminError> {
    let Some(path) = state.routing_policies_path().map(|p| p.to_path_buf()) else {
        return Ok(Json(RoutingStatusResponse {
            org_id: org,
            mode: "none".to_string(),
            configured: false,
            conditional_rules: 0,
            conditional: Vec::new(),
            semantic_categories: Vec::new(),
            score_threshold: None,
        }));
    };
    routing_status_of(&path, &org).await.map(Json)
}

/// `PUT /admin/routing/{org}`：切换该 org（或 `default`）实时路由模式（off/shadow/live）。
/// 外科式改 `FFLOCORE_ROUTING_POLICIES` + 热重建路由 + 失败回滚（镜像 [`set_routing_inner`]）。强制落审计。
pub async fn set_routing_mode(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path(org): Path<String>,
    Json(req): Json<SetRoutingModeRequest>,
) -> Result<Json<RoutingStatusResponse>, AdminError> {
    let result = set_routing_mode_inner(&state, &org, &req.mode).await;
    let audit_result = match &result {
        Ok(_) => AuditResult::Ok,
        Err(e) => AuditResult::Error(e.message.clone()),
    };
    audit_routing_action(
        &state,
        &org,
        "routing.set_mode",
        Some(format!("{org}:{}", req.mode)),
        audit_result,
        actor.as_str(),
    )
    .await;
    result.map(Json)
}

/// 模式开关核心（镜像 [`set_routing_inner`]）：未配 503 → 读原文 → `toml_edit` 改 mode（typed err 映射
/// 400/404/502）→ atomic_write → `reload_router` → 失败回滚文件 + 502（旧路由仍服务）。
async fn set_routing_mode_inner(
    state: &AppState,
    org: &str,
    mode: &str,
) -> Result<RoutingStatusResponse, AdminError> {
    let _cfg_guard = CONFIG_WRITE_LOCK.lock().await;
    let Some(path) = state.routing_policies_path().map(|p| p.to_path_buf()) else {
        // 409：与 set_routing_inner「无活配置文件可改」同款语义（全仓 config-mutating 无配置源惯例，grok B2 P2）。
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "网关未配置 FFLOCORE_ROUTING_POLICIES，无路由策略文件可改（实时路由未启用）。"
                .to_string(),
        ));
    };
    let original = tokio::fs::read_to_string(&path).await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("读取路由策略失败: {e}"))
    })?;
    let updated = set_mode_in_routing_config(&original, org, mode).map_err(|e| match e {
        SetModeError::Corrupt(m) => AdminError::with_status(
            StatusCode::BAD_GATEWAY,
            format!("现有路由策略解析失败,拒绝改动: {m}"),
        ),
        SetModeError::InvalidMode(m) => AdminError::with_status(StatusCode::BAD_REQUEST, m),
        SetModeError::PolicyNotFound => AdminError::with_status(
            StatusCode::NOT_FOUND,
            format!(
                "路由策略中无 org「{org}」的策略行（模式开关不创建策略；org=\"default\" 指默认行，须先在 FFLOCORE_ROUTING_POLICIES 配置该策略）。"
            ),
        ),
    })?;
    atomic_write_config(&path, &updated).await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("写入路由策略失败: {e}"))
    })?;
    match state.reload_router().await {
        // path 已确认 Some（与 reload_router 读同一 `routing_policies_path` 字段），故必 `Ok(true)`/`Err`，
        // `Ok(false)`（未配）在此不可达——用 `Ok(_)` 兜住，语义即「重建成功」。
        Ok(_) => routing_status_of(&path, org).await,
        Err(e) => {
            if let Err(rollback_err) = atomic_write_config(&path, &original).await {
                return Err(AdminError::with_status(
                    StatusCode::BAD_GATEWAY,
                    format!(
                        "路由重建失败({e});且回滚失败({rollback_err})——请手动核对 {}。",
                        path.display()
                    ),
                ));
            }
            Err(AdminError::with_status(
                StatusCode::BAD_GATEWAY,
                format!("改 mode 后路由重建失败,已回滚策略文件(旧路由仍服务): {e}"),
            ))
        }
    }
}

/// `POST /admin/routing/{org}` 入参：新建策略行的初始模式（缺省 `off`——建好默认不路由，由管理员显式切开）。
#[derive(Debug, Deserialize)]
pub struct CreateRoutingPolicyRequest {
    #[serde(default = "default_new_policy_mode")]
    pub mode: String,
}

fn default_new_policy_mode() -> String {
    "off".to_string()
}

/// `POST /admin/routing/{org}`：为该 org（或 `default`）**新建**一条路由策略行（控制台「为该组织新建策略」）。
/// 镜像 [`set_routing_mode`]：外科追加 `[[routing_policy]]` + 热重建 + 失败回滚 + 强制审计。建好后即可在本页
/// 切模式、加条件/语义规则。**前提是已配 `FFLOCORE_ROUTING_POLICIES`**（未配 → 409，提示运维先设该 env 指向
/// 可写策略文件——不发明路径）。
pub async fn create_routing_policy(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path(org): Path<String>,
    Json(req): Json<CreateRoutingPolicyRequest>,
) -> Result<Json<RoutingStatusResponse>, AdminError> {
    let result = create_routing_policy_inner(&state, &org, &req.mode).await;
    let audit_result = match &result {
        Ok(_) => AuditResult::Ok,
        Err(e) => AuditResult::Error(e.message.clone()),
    };
    audit_routing_action(
        &state,
        &org,
        "routing.create_policy",
        Some(format!("{org}:{}", req.mode)),
        audit_result,
        actor.as_str(),
    )
    .await;
    result.map(Json)
}

/// 新建策略核心（镜像 [`set_routing_mode_inner`]）：未配文件 409 → 读原文 → `toml_edit` 追加策略行（typed err
/// 映射 502/400/409）→ atomic_write → `reload_router` → 失败回滚文件 + 502（旧路由仍服务）。
async fn create_routing_policy_inner(
    state: &AppState,
    org: &str,
    mode: &str,
) -> Result<RoutingStatusResponse, AdminError> {
    let _cfg_guard = CONFIG_WRITE_LOCK.lock().await;
    let Some(path) = state.routing_policies_path().map(|p| p.to_path_buf()) else {
        // 409：未配策略文件——不发明路径，提示运维先设 FFLOCORE_ROUTING_POLICIES 指向可写文件（D-持久化拍板）。
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "网关未配置 FFLOCORE_ROUTING_POLICIES，无路由策略文件可写。请先让运维将该环境变量指向一份可写的策略文件（可为空文件）并重启，再回此新建策略。"
                .to_string(),
        ));
    };
    let original = tokio::fs::read_to_string(&path).await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("读取路由策略失败: {e}"))
    })?;
    let updated = create_policy_in_config(&original, org, mode).map_err(|e| match e {
        CreatePolicyError::Corrupt(m) => AdminError::with_status(
            StatusCode::BAD_GATEWAY,
            format!("现有路由策略解析失败,拒绝改动: {m}"),
        ),
        CreatePolicyError::InvalidMode(m) => AdminError::with_status(StatusCode::BAD_REQUEST, m),
        CreatePolicyError::PolicyExists => AdminError::with_status(
            StatusCode::CONFLICT,
            format!("路由策略中已有 org「{org}」的策略行（org=\"default\" 指默认行）——改模式/规则请用对应端点，无需重复新建。"),
        ),
    })?;
    atomic_write_config(&path, &updated).await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("写入路由策略失败: {e}"))
    })?;
    match state.reload_router().await {
        Ok(_) => routing_status_of(&path, org).await,
        Err(e) => {
            if let Err(rollback_err) = atomic_write_config(&path, &original).await {
                return Err(AdminError::with_status(
                    StatusCode::BAD_GATEWAY,
                    format!(
                        "路由重建失败({e});且回滚失败({rollback_err})——请手动核对 {}。",
                        path.display()
                    ),
                ));
            }
            Err(AdminError::with_status(
                StatusCode::BAD_GATEWAY,
                format!("新建策略后路由重建失败,已回滚策略文件(旧路由仍服务): {e}"),
            ))
        }
    }
}

// ── 语义降本档 CRUD handlers（Option A）：镜像 set_routing_mode handler/inner，共享读→改→写→reload→回滚骨架 ──

/// `SemErr` → HTTP（Corrupt 502 / PolicyNotFound 404 / NoSemanticBlock 409 / CategoryNotFound 404 /
/// LastCategory 409 / InvalidInput 400），与全仓 config-mutating 端点状态语义对齐。
fn map_sem_err(e: SemErr) -> AdminError {
    match e {
        SemErr::Corrupt(m) => AdminError::with_status(
            StatusCode::BAD_GATEWAY,
            format!("现有路由策略解析失败,拒绝改动: {m}"),
        ),
        SemErr::PolicyNotFound => AdminError::with_status(
            StatusCode::NOT_FOUND,
            "路由策略中无该 org 的策略行（控制台不创建策略；org=\"default\" 指默认行，须先在 FFLOCORE_ROUTING_POLICIES 配置该策略）。"
                .to_string(),
        ),
        SemErr::NoSemanticBlock => AdminError::with_status(
            StatusCode::CONFLICT,
            "该策略行无 [semantic] 语义降本块（控制台不凭空建块）——请先在 FFLOCORE_ROUTING_POLICIES 配置 [routing_policy.semantic] 与至少一个类别。"
                .to_string(),
        ),
        SemErr::CategoryNotFound => {
            AdminError::with_status(StatusCode::NOT_FOUND, "语义块内无该 name 类别。".to_string())
        }
        SemErr::LastCategory => AdminError::with_status(
            StatusCode::CONFLICT,
            "拒删最后一个语义类别（空 categories 会让语义档永不命中、非法）。如需停用语义路由请切 mode=off，或在 TOML 移除整个 [semantic] 块。"
                .to_string(),
        ),
        SemErr::InvalidInput(m) => AdminError::with_status(StatusCode::BAD_REQUEST, m),
    }
}

/// 路由策略文件 mutation 的**共享骨架**（镜像 [`set_routing_mode_inner`]，语义档 / 条件路由 CRUD 共用）：
/// 未配 409 → 读原文 → `produce` 产新 TOML（typed 错误**已映射为 [`AdminError`]**）→ `atomic_write_config`
/// → `reload_router` → 失败回滚文件 + 502（旧路由仍服务）→ 成功回 `routing_status_of` 最新摘要。
/// `produce` 为纯函数闭包（无 IO），各端点把自己的错误（`SemErr`/`CondErr`）在闭包内映射后传入。
async fn apply_routing_file_mutation(
    state: &AppState,
    org: &str,
    produce: impl FnOnce(&str) -> Result<String, AdminError>,
) -> Result<RoutingStatusResponse, AdminError> {
    let _cfg_guard = CONFIG_WRITE_LOCK.lock().await;
    let Some(path) = state.routing_policies_path().map(|p| p.to_path_buf()) else {
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "网关未配置 FFLOCORE_ROUTING_POLICIES，无路由策略文件可改（实时路由未启用）。"
                .to_string(),
        ));
    };
    let original = tokio::fs::read_to_string(&path).await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("读取路由策略失败: {e}"))
    })?;
    let updated = produce(&original)?;
    atomic_write_config(&path, &updated).await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("写入路由策略失败: {e}"))
    })?;
    match state.reload_router().await {
        // path 已确认 Some（与 reload_router 同字段），故必 Ok(true)/Err；Ok(_) 兜「重建成功」。
        Ok(_) => routing_status_of(&path, org).await,
        Err(e) => {
            if let Err(rollback_err) = atomic_write_config(&path, &original).await {
                return Err(AdminError::with_status(
                    StatusCode::BAD_GATEWAY,
                    format!(
                        "路由重建失败({e});且回滚失败({rollback_err})——请手动核对 {}。",
                        path.display()
                    ),
                ));
            }
            Err(AdminError::with_status(
                StatusCode::BAD_GATEWAY,
                format!("改路由策略后路由重建失败,已回滚策略文件(旧路由仍服务): {e}"),
            ))
        }
    }
}

/// 语义档 CRUD 骨架：把 `SemErr` 映射成 HTTP 后委托 [`apply_routing_file_mutation`]（三语义端点复用）。
async fn apply_semantic_mutation(
    state: &AppState,
    org: &str,
    mutate: impl FnOnce(&str) -> Result<String, SemErr>,
) -> Result<RoutingStatusResponse, AdminError> {
    apply_routing_file_mutation(state, org, |orig| mutate(orig).map_err(map_sem_err)).await
}

/// `PUT /admin/routing/{org}/semantic/threshold` 入参：余弦阈值（0 < t <= 1）。
#[derive(Debug, Deserialize)]
pub struct SetSemanticThresholdRequest {
    pub score_threshold: f64,
}

/// `PUT /admin/routing/{org}/semantic/categories/{name}` 入参（`name` 走路径）：话术/目标模型/档位。
#[derive(Debug, Deserialize)]
pub struct UpsertCategoryRequest {
    pub utterances: Vec<String>,
    pub target_model: String,
    pub tier: String,
}

/// `PUT /admin/routing/{org}/semantic/threshold`：设某 org 现有语义块余弦阈值（operator+，强制审计）。
pub async fn set_semantic_threshold(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path(org): Path<String>,
    Json(req): Json<SetSemanticThresholdRequest>,
) -> Result<Json<RoutingStatusResponse>, AdminError> {
    let result = apply_semantic_mutation(&state, &org, |orig| {
        set_semantic_threshold_in_config(orig, &org, req.score_threshold)
    })
    .await;
    let audit_result = match &result {
        Ok(_) => AuditResult::Ok,
        Err(e) => AuditResult::Error(e.message.clone()),
    };
    audit_routing_action(
        &state,
        &org,
        "routing.set_semantic_threshold",
        Some(format!("{org}:{}", req.score_threshold)),
        audit_result,
        actor.as_str(),
    )
    .await;
    result.map(Json)
}

/// 写侧闸：路由规则的 `target_model` 必须是活配置里**已声明**的模型别名，否则 400。
///
/// **为什么必须拦在写侧**：热路径把 L3 选定的 `effective_model` 直送内核，唯一的事后闸
/// `enforce_model_whitelist` 只比对 vkey 白名单、且**空白名单恒放行任意串**（`auth.rs`）——
/// 于是打错字或指向已删模型的 target 不会回落、直送内核 → 匹配该规则的流量**整批失败**，
/// 同时打破 `ingress` 自述的「路由决策永不致请求失败」不变量。
///
/// **为什么不在热路径判**：热路径可用的 `single_provider_for` / `primary_provider_for` 对
/// **混链模型返 `None`**，拿来当存在性判据会误伤合法改写（PR #460 实测挂了 5 个路由测试后回退）。
/// 写侧读的是别名集本身（`has_model_alias`），对混链模型同样为真，是正确判据——故根治只能在这里。
///
/// **别名集为空时跳过**：骨架 / 降级模式下活配置没装载，`has_model_alias` 恒假，此时拦一切
/// 等于把运维锁死在改不了路由配置的状态里，而那种状态下路由本就不生效，拦了纯是添堵。
/// 判据用「别名集是否为空」而非「kernel 是否为 None」——前者才是「有没有东西可校验」的直接事实。
///
/// 返回**规范化（trim 后）**的 target 供落盘：只校验 trim 后的串、却把带空白的原串写进配置，
/// 等于自己放行了本要拦的悬空 target（路由后续按原串精确查表，`" m "` ≠ `"m"`）。
///
/// ⚠️ **必须在 `CONFIG_WRITE_LOCK` 内调用**（即放进 `apply_*_mutation` 的闭包里）：锁外校验与
/// 锁内写入之间，并发的删模型请求可以把 target 删掉并热重载，于是校验通过的规则照样落成悬空。
/// 放进闭包同时解决另一件事——错误经 `result` 流回，才会被 `audit_routing_action` 记成
/// `AuditResult::Error`（这些端点是强制审计的，早返回会让被拒的改动无审计痕迹）。
pub(crate) fn validated_target_model(
    state: &AppState,
    target_model: &str,
) -> Result<String, String> {
    let t = target_model.trim();
    // 空串留给各 `*_in_config` 的既有「不得为空」校验报更贴切的错。
    if !state.has_any_model_alias() || t.is_empty() || state.has_model_alias(t) {
        return Ok(t.to_string());
    }
    Err(format!(
        "target_model「{t}」不在活配置的模型列表里——该规则一旦命中，流量会直送内核并整批失败。\
         请先在「模型」页接入该模型，或改用已接入的别名（GET /admin/live-models 可查）。"
    ))
}

/// `PUT /admin/routing/{org}/semantic/categories/{name}`：upsert（按 name 原地改/追加）语义类别（operator+，强制审计）。
pub async fn upsert_semantic_category(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path((org, name)): Path<(String, String)>,
    Json(req): Json<UpsertCategoryRequest>,
) -> Result<Json<RoutingStatusResponse>, AdminError> {
    let result = apply_semantic_mutation(&state, &org, |orig| {
        let target =
            validated_target_model(&state, &req.target_model).map_err(SemErr::InvalidInput)?;
        upsert_semantic_category_in_config(orig, &org, &name, &req.utterances, &target, &req.tier)
    })
    .await;
    let audit_result = match &result {
        Ok(_) => AuditResult::Ok,
        Err(e) => AuditResult::Error(e.message.clone()),
    };
    audit_routing_action(
        &state,
        &org,
        "routing.upsert_category",
        Some(format!("{org}:{name}")),
        audit_result,
        actor.as_str(),
    )
    .await;
    result.map(Json)
}

/// `DELETE /admin/routing/{org}/semantic/categories/{name}`：删语义类别（拒删最后一条；operator+，强制审计）。
pub async fn delete_semantic_category(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path((org, name)): Path<(String, String)>,
) -> Result<Json<RoutingStatusResponse>, AdminError> {
    let result = apply_semantic_mutation(&state, &org, |orig| {
        delete_semantic_category_in_config(orig, &org, &name)
    })
    .await;
    let audit_result = match &result {
        Ok(_) => AuditResult::Ok,
        Err(e) => AuditResult::Error(e.message.clone()),
    };
    audit_routing_action(
        &state,
        &org,
        "routing.delete_category",
        Some(format!("{org}:{name}")),
        audit_result,
        actor.as_str(),
    )
    .await;
    result.map(Json)
}

// ── 条件路由规则 CRUD（C：完整递归编辑，ADR 0007 D9）：外科式增/改/删 `[[routing_policy.conditional]]` 规则。
//    `when` 是递归布尔谓词树——「正确性炸弹」是「不可静默销毁嵌套树」。**C：控制台递归编辑器可直编任意
//    `$and/$or/$not` 嵌套树**（B+ 的可编辑性闸已拆，见 ADR 0007 D9）——安全不再靠闸，而由「忠实递归编辑器
//    无损往返 + 后端 `validate_condition_seed` 校验 op/field 合法 + 往返测试」兜底。空 `all`/`any`（vacuous
//    真/假）后端写时 400 拒收（前端已禁、后端同守，避免写入后下次 rebuild_router 在 parse 层 panic）；
//    toml_edit 全程外科改，保其余策略行/注释。──

/// 递归校验谓词树（镜像 boot 期 `parse_route_condition` 的 fail-fast，但**返 Err 非 panic**）：未知
/// op/field、空 `All`/`Any` 子条件列表、空叶子匹配值 → `InvalidWhen`（→ 400）。结构合法性由 serde
/// 反序列化保证（未知 `type` 已解析失败）。
pub(crate) fn validate_condition_seed(c: &fflocore_config::ConditionSeed) -> Result<(), CondErr> {
    use fflocore_config::ConditionSeed as C;
    // 叶子匹配值非空守卫（镜像 boot 期 `reject_empty_match_value`，但返 Err 非 panic）：空值在
    // prefix/contains 下恒真 match-all、在 eq/in 下死规则——均配置错误。写时拒，避免写入后下次
    // rebuild_router 在 parse 层 panic。
    let reject_empty_value = |value: &str| -> Result<(), CondErr> {
        if value.trim().is_empty() {
            return Err(CondErr::InvalidWhen(
                "匹配值不得为空（空值恒真 match-all 或死规则）".into(),
            ));
        }
        Ok(())
    };
    match c {
        C::All { conditions } => {
            if conditions.is_empty() {
                return Err(CondErr::InvalidWhen(
                    "All 子条件列表不得为空（vacuous truth 恒真 → 静默 match-all）".into(),
                ));
            }
            for sub in conditions {
                validate_condition_seed(sub)?;
            }
            Ok(())
        }
        C::Any { conditions } => {
            if conditions.is_empty() {
                return Err(CondErr::InvalidWhen(
                    "Any 子条件列表不得为空（vacuous falsity 恒假 → 死规则）".into(),
                ));
            }
            for sub in conditions {
                validate_condition_seed(sub)?;
            }
            Ok(())
        }
        C::Not { condition } => validate_condition_seed(condition),
        C::Tag { op, value, .. } | C::Model { op, value, .. } => {
            fflocore_routing::MatchOp::parse(op).ok_or_else(|| {
                CondErr::InvalidWhen(format!("非法匹配算子 {op:?}（eq|neq|prefix|contains|in）"))
            })?;
            reject_empty_value(value)?;
            Ok(())
        }
        C::Tenant { field, value } => {
            fflocore_routing::TenantField::parse(field).ok_or_else(|| {
                CondErr::InvalidWhen(format!(
                    "非法租户维 {field:?}（org|team|project|virtual_key）"
                ))
            })?;
            reject_empty_value(value)?;
            Ok(())
        }
    }
}

/// 把谓词树递归构造成 `toml_edit` **内联表**值（`when = { type = "all", conditions = [ {..} ] }` 形态，
/// 与现有示例风格一致、与 serde 反序列化同构）。确定性、不依赖 serde 的 table-vs-inline 启发式。
fn condition_seed_to_inline_value(c: &fflocore_config::ConditionSeed) -> toml_edit::Value {
    use fflocore_config::ConditionSeed as C;
    use toml_edit::{Array, InlineTable, Value};
    let mut t = InlineTable::new();
    match c {
        C::All { conditions } | C::Any { conditions } => {
            let ty = if matches!(c, C::All { .. }) {
                "all"
            } else {
                "any"
            };
            t.insert("type", Value::from(ty));
            let mut arr = Array::new();
            for sub in conditions {
                arr.push(condition_seed_to_inline_value(sub));
            }
            t.insert("conditions", Value::Array(arr));
        }
        C::Not { condition } => {
            t.insert("type", Value::from("not"));
            t.insert("condition", condition_seed_to_inline_value(condition));
        }
        C::Tag { key, op, value } => {
            t.insert("type", Value::from("tag"));
            t.insert("key", Value::from(key.as_str()));
            t.insert("op", Value::from(op.as_str()));
            t.insert("value", Value::from(value.as_str()));
        }
        C::Model { op, value } => {
            t.insert("type", Value::from("model"));
            t.insert("op", Value::from(op.as_str()));
            t.insert("value", Value::from(value.as_str()));
        }
        C::Tenant { field, value } => {
            t.insert("type", Value::from("tenant"));
            t.insert("field", Value::from(field.as_str()));
            t.insert("value", Value::from(value.as_str()));
        }
    }
    Value::InlineTable(t)
}

/// 条件路由 CRUD 的纯逻辑错误（无 IO；HTTP 状态由 [`map_cond_err`] 收口）。
#[derive(Debug)]
pub(crate) enum CondErr {
    /// 现有路由策略文件解析失败（拒改，旧 router 续）（→ 502）。
    Corrupt(String),
    /// 无 `[[routing_policy]]`，或无匹配该 org 的策略行（不凭空建策略行）（→ 404）。
    PolicyNotFound,
    /// 该 org 的条件路由规则不存在（索引越界 / 该 org 无 `conditional`）（→ 404）。
    RuleNotFound,
    /// 谓词树 op/field 非法（→ 400）。
    InvalidWhen(String),
    /// 入参非法（target_model 空等）（→ 400）。
    InvalidInput(String),
}

/// `CondErr` → HTTP（Corrupt 502 / PolicyNotFound 404 / RuleNotFound 404 /
/// InvalidWhen·InvalidInput 400），与全仓 config-mutating 端点状态语义对齐。
pub(crate) fn map_cond_err(e: CondErr) -> AdminError {
    match e {
        CondErr::Corrupt(m) => AdminError::with_status(
            StatusCode::BAD_GATEWAY,
            format!("现有路由策略解析失败,拒绝改动: {m}"),
        ),
        CondErr::PolicyNotFound => AdminError::with_status(
            StatusCode::NOT_FOUND,
            "路由策略中无该 org 的策略行（控制台不创建策略；org=\"default\" 指默认行，须先在 FFLOCORE_ROUTING_POLICIES 配置该策略）。"
                .to_string(),
        ),
        CondErr::RuleNotFound => AdminError::with_status(
            StatusCode::NOT_FOUND,
            "该 org 的条件路由规则不存在（索引越界，或该 org 无 conditional 规则）。".to_string(),
        ),
        CondErr::InvalidWhen(m) => AdminError::with_status(StatusCode::BAD_REQUEST, m),
        CondErr::InvalidInput(m) => AdminError::with_status(StatusCode::BAD_REQUEST, m),
    }
}

/// 导航到匹配 `org` 的 `[[routing_policy]]` 行表（可变）。无 routing_policy / 无匹配行 → `PolicyNotFound`。
/// （`org == "default"` 匹配无 `org_id` 行，复用 [`DEFAULT_ROUTING_ORG`]，与 [`semantic_table_mut`] 一致。）
fn policy_table_mut<'d>(
    doc: &'d mut toml_edit::DocumentMut,
    org: &str,
) -> Result<&'d mut toml_edit::Table, CondErr> {
    let policies = doc
        .get_mut("routing_policy")
        .and_then(|i| i.as_array_of_tables_mut())
        .ok_or(CondErr::PolicyNotFound)?;
    policies
        .iter_mut()
        .find(|t| match t.get("org_id").and_then(|v| v.as_str()) {
            Some(o) => o == org,
            None => org == DEFAULT_ROUTING_ORG,
        })
        .ok_or(CondErr::PolicyNotFound)
}

/// 设/清规则的 `name`（None 或空白 → 移除 name 键，规则匿名时 label 回退 target_model）。
fn set_or_clear_rule_name(rule: &mut toml_edit::Table, name: Option<&str>) {
    match name.map(str::trim).filter(|n| !n.is_empty()) {
        Some(n) => rule["name"] = toml_edit::value(n),
        None => {
            rule.remove("name");
        }
    }
}

/// 追加一条新条件路由规则到该 org 的 `conditional` 数组（**首次追加自动建数组**——往已存在策略行加规则是
/// 本 CRUD 的本职，非凭空建策略）。前置校验 target 非空 + op/field 合法（C：任意嵌套树可提交，不靠 reload 兜输入错）。
pub(crate) fn append_conditional_rule_in_config(
    original: &str,
    org: &str,
    name: Option<&str>,
    target_model: &str,
    when: &fflocore_config::ConditionSeed,
) -> Result<String, CondErr> {
    if target_model.trim().is_empty() {
        return Err(CondErr::InvalidInput(
            "条件路由规则 target_model 不得为空".to_string(),
        ));
    }
    validate_condition_seed(when)?;
    let mut doc: toml_edit::DocumentMut = original
        .parse()
        .map_err(|e: toml_edit::TomlError| CondErr::Corrupt(e.to_string()))?;
    {
        let policy = policy_table_mut(&mut doc, org)?;
        let rules = policy
            .entry("conditional")
            .or_insert_with(|| toml_edit::Item::ArrayOfTables(toml_edit::ArrayOfTables::new()))
            .as_array_of_tables_mut()
            .ok_or_else(|| CondErr::Corrupt("conditional 不是数组表".to_string()))?;
        let mut rule = toml_edit::Table::new();
        set_or_clear_rule_name(&mut rule, name);
        rule["target_model"] = toml_edit::value(target_model);
        rule["when"] = toml_edit::value(condition_seed_to_inline_value(when));
        rules.push(rule);
    }
    Ok(doc.to_string())
}

/// 改第 `idx` 条规则。`when=Some` → 覆盖其谓词（C：任意嵌套树，仅校验 op/field 合法）；`when=None` → 仅外科
/// 改 name/target_model，**when 子树字节不动**（双语义：省 when 保全原树字节，含手写注释/格式）。
pub(crate) fn update_conditional_rule_in_config(
    original: &str,
    org: &str,
    idx: usize,
    name: Option<&str>,
    target_model: &str,
    when: Option<&fflocore_config::ConditionSeed>,
) -> Result<String, CondErr> {
    if target_model.trim().is_empty() {
        return Err(CondErr::InvalidInput(
            "条件路由规则 target_model 不得为空".to_string(),
        ));
    }
    if let Some(w) = when {
        validate_condition_seed(w)?;
    }
    let mut doc: toml_edit::DocumentMut = original
        .parse()
        .map_err(|e: toml_edit::TomlError| CondErr::Corrupt(e.to_string()))?;
    {
        let policy = policy_table_mut(&mut doc, org)?;
        let rules = policy
            .get_mut("conditional")
            .and_then(|i| i.as_array_of_tables_mut())
            .ok_or(CondErr::RuleNotFound)?;
        let rule = rules.get_mut(idx).ok_or(CondErr::RuleNotFound)?;
        set_or_clear_rule_name(rule, name);
        rule["target_model"] = toml_edit::value(target_model);
        if let Some(w) = when {
            rule["when"] = toml_edit::value(condition_seed_to_inline_value(w));
        }
    }
    Ok(doc.to_string())
}

/// 删第 `idx` 条规则（无「拒删最后一条」限制：空 `conditional` 合法=该 org 无条件路由，落语义/回落）。
pub(crate) fn delete_conditional_rule_in_config(
    original: &str,
    org: &str,
    idx: usize,
) -> Result<String, CondErr> {
    let mut doc: toml_edit::DocumentMut = original
        .parse()
        .map_err(|e: toml_edit::TomlError| CondErr::Corrupt(e.to_string()))?;
    {
        let policy = policy_table_mut(&mut doc, org)?;
        let rules = policy
            .get_mut("conditional")
            .and_then(|i| i.as_array_of_tables_mut())
            .ok_or(CondErr::RuleNotFound)?;
        if idx >= rules.len() {
            return Err(CondErr::RuleNotFound);
        }
        rules.remove(idx);
    }
    Ok(doc.to_string())
}

/// `POST /admin/routing/{org}/conditional` 入参：新规则（`when` 必填、任意嵌套树，仅 op/field 须合法）。
#[derive(Debug, Deserialize)]
pub struct AppendConditionalRequest {
    #[serde(default)]
    pub name: Option<String>,
    pub target_model: String,
    pub when: fflocore_config::ConditionSeed,
}

/// `PUT /admin/routing/{org}/conditional/{idx}` 入参：`when` 可省（省=仅改 name/target_model，保全复杂树）。
#[derive(Debug, Deserialize)]
pub struct UpdateConditionalRequest {
    #[serde(default)]
    pub name: Option<String>,
    pub target_model: String,
    #[serde(default)]
    pub when: Option<fflocore_config::ConditionSeed>,
}

/// `POST /admin/routing/{org}/conditional`：追加一条条件路由规则（operator+，强制审计）。
pub async fn append_conditional_rule(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path(org): Path<String>,
    Json(req): Json<AppendConditionalRequest>,
) -> Result<Json<RoutingStatusResponse>, AdminError> {
    let result = apply_routing_file_mutation(&state, &org, |orig| {
        let target = validated_target_model(&state, &req.target_model)
            .map_err(|m| AdminError::with_status(StatusCode::BAD_REQUEST, m))?;
        append_conditional_rule_in_config(orig, &org, req.name.as_deref(), &target, &req.when)
            .map_err(map_cond_err)
    })
    .await;
    let audit_result = match &result {
        Ok(_) => AuditResult::Ok,
        Err(e) => AuditResult::Error(e.message.clone()),
    };
    audit_routing_action(
        &state,
        &org,
        "routing.append_conditional",
        Some(format!(
            "{org}:{}",
            req.name.as_deref().unwrap_or(&req.target_model)
        )),
        audit_result,
        actor.as_str(),
    )
    .await;
    result.map(Json)
}

/// `PUT /admin/routing/{org}/conditional/{idx}`：改第 idx 条规则（双语义：含 when=覆盖谓词(任意嵌套树)/不含=仅改
/// name/target_model 保全原树字节；operator+，强制审计）。
pub async fn update_conditional_rule(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path((org, idx)): Path<(String, usize)>,
    Json(req): Json<UpdateConditionalRequest>,
) -> Result<Json<RoutingStatusResponse>, AdminError> {
    let result = apply_routing_file_mutation(&state, &org, |orig| {
        let target = validated_target_model(&state, &req.target_model)
            .map_err(|m| AdminError::with_status(StatusCode::BAD_REQUEST, m))?;
        update_conditional_rule_in_config(
            orig,
            &org,
            idx,
            req.name.as_deref(),
            &target,
            req.when.as_ref(),
        )
        .map_err(map_cond_err)
    })
    .await;
    let audit_result = match &result {
        Ok(_) => AuditResult::Ok,
        Err(e) => AuditResult::Error(e.message.clone()),
    };
    audit_routing_action(
        &state,
        &org,
        "routing.update_conditional",
        Some(format!("{org}:#{idx}")),
        audit_result,
        actor.as_str(),
    )
    .await;
    result.map(Json)
}

/// `DELETE /admin/routing/{org}/conditional/{idx}`：删第 idx 条规则（operator+，强制审计）。
pub async fn delete_conditional_rule(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path((org, idx)): Path<(String, usize)>,
) -> Result<Json<RoutingStatusResponse>, AdminError> {
    let result = apply_routing_file_mutation(&state, &org, |orig| {
        delete_conditional_rule_in_config(orig, &org, idx).map_err(map_cond_err)
    })
    .await;
    let audit_result = match &result {
        Ok(_) => AuditResult::Ok,
        Err(e) => AuditResult::Error(e.message.clone()),
    };
    audit_routing_action(
        &state,
        &org,
        "routing.delete_conditional",
        Some(format!("{org}:#{idx}")),
        audit_result,
        actor.as_str(),
    )
    .await;
    result.map(Json)
}

/// 入参：新 failover 顺序（provider 名有序列表，须为现有 routing 的排列）。
#[derive(Debug, Deserialize)]
pub struct SetRoutingRequest {
    pub routing: Vec<String>,
}

/// 出参：重排结果。
#[derive(Debug, Serialize)]
pub struct SetRoutingResponse {
    pub alias: String,
    /// 重排后的 failover 顺序（首个为主 provider）。
    pub routing: Vec<String>,
    pub kernel_status: String,
    pub note: String,
}

/// `PUT /admin/providers/{alias}/routing`：重排某模型 provider failover 顺序 + 热重载（operator tier）。
pub async fn set_routing(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path(alias): Path<String>,
    Json(req): Json<SetRoutingRequest>,
) -> Result<Json<SetRoutingResponse>, AdminError> {
    let result = set_routing_inner(&state, &alias, &req.routing).await;
    let audit_result = match &result {
        Ok(_) => AuditResult::Ok,
        Err(e) => AuditResult::Error(e.message.clone()),
    };
    audit_admin_action(
        &state,
        "provider.routing",
        Some(alias.clone()),
        audit_result,
        actor.as_str(),
    )
    .await;
    result.map(Json)
}
