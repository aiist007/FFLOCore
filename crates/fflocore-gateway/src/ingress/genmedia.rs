//! `ingress::genmedia` —— 生成子系统（图像/视频/音频同步生成与轮询，旁路 TZ）。
//! 从 ingress.rs 按域拆出（纯移动，无逻辑变更）；经 `super` 复用 IngressError/Protocol/authorize 等共享项。
use super::*;

/// `POST /v1/genmedia/images` 请求体（网关原生生成形态，D1 协议原生形状优先——专属端点先行去风险，
/// `:generateContent` image 模态分流留后续）。`model` 必填（基名，亦作鉴权白名单/归因键）；`prompt` 必填；
/// `input_images` 非空 = 图生图/编辑。
#[derive(Debug, Clone, serde::Deserialize)]
pub struct GenMediaImageRequest {
    /// 客户端面模型基名（切片1 直作上游实际 id，如 `gemini-3-pro-image`）。
    pub model: String,
    pub prompt: String,
    /// 参考/编辑输入图（内联 base64）。空 = 纯文生图。
    #[serde(default)]
    pub input_images: Vec<GenMediaInputImage>,
    /// 宽高比（如 `16:9`）。`None` = 用上游默认。
    #[serde(default)]
    pub aspect_ratio: Option<String>,
    /// 分辨率档（Gemini：`1K`/`2K`/`4K`）。`None` = 用上游默认。
    #[serde(default)]
    pub image_size: Option<String>,
}

/// 图生图输入参考图（内联 base64，对偶上游 inlineData）。
#[derive(Debug, Clone, serde::Deserialize)]
pub struct GenMediaInputImage {
    pub mime_type: String,
    /// 标准 base64（带 padding），原样透传给上游。
    pub data_base64: String,
}

/// 切片1b 支持的生成模型白名单（D7：仅 Nano Banana Pro 图像同步）。**平台级闸**（codex 复核 P2）：
/// chat 路径靠 TZ 目录拒未知/停用模型，生成面无目录——空 `allowed_models`（放行全部）的 vkey 若不加此闸，
/// 可让平台 Gemini key 打**任意未批模型**、且落无价计量行。故出图前显式核模型在册。**L2b：此为编译期默认白名单，
/// 配置文件 `[gemini].models` 可整体覆盖（运行时热改，见 [`GenMediaModelSets`](crate::state::GenMediaModelSets)）。**
pub(crate) const SUPPORTED_GENMEDIA_MODELS: &[&str] = &["gemini-3-pro-image"];

/// 图像 family 第二家：商汤 SenseNova U1 / U1.5（`sensenova-u1-fast`、`sensenova-u1.5-lite`）。同上「平台级闸」纪律。
/// 这些模型**此前误接 chat 路由**（上游 `/chat/completions` 404「model is not found」）——其 `/v1/models`
/// 元数据 `input_modalities:["text"]`/`output_modalities:["image"]`，只服务 `/images/generations`，
/// 2026-07-04 起归入图像 family（与 Gemini 并列，见 [`ImageFamily`]）。
pub(crate) const SUPPORTED_GENMEDIA_SENSENOVA_MODELS: &[&str] =
    &["sensenova-u1-fast", "sensenova-u1.5-lite"];

/// 切片3b 支持的文生音（TTS）模型白名单（同上「平台级闸」纪律）。小米 MiMo TTS 系列——基础合成 + 声音克隆/设计
/// 共用同一 chat-completions endpoint（见 [`fflocore_genmedia::mimo`]），按 model 区分。
pub(crate) const SUPPORTED_GENMEDIA_AUDIO_MODELS: &[&str] = &[
    "mimo-v2.5-tts",
    "mimo-v2.5-tts-voiceclone",
    "mimo-v2.5-tts-voicedesign",
];

/// S3 产物对象 key：`{org}/genmedia/{id}/{idx}`（org/id 经 [`assert_safe_path_segment`] 写侧校验）。
/// **org 段在前**（codex 复核 P1）：与留存层同前缀根，使 GDPR/租户删除的 `{org}/` 前缀清扫
/// （[`fflocore_retention::GdprEraser::erase_tenant`] 走 `list_prefix("{org}/")`）一并清掉生成产物，绝不留孤儿。
/// 审计 2026-09-23 F-11：写侧同样过白名单——畸形 org slug（如 `acme.`，create_org 此前无字符集约束）
/// 写入成功但取回端点 `is_safe_path_segment` 恒拒 → 产物永久不可取回；fail-closed 拒写而非留坏对象。
pub(crate) fn genmedia_artifact_key(org: &str, id: &str, idx: usize) -> String {
    assert_safe_path_segment(org, "org");
    assert_safe_path_segment(id, "id");
    format!("{org}/genmedia/{id}/{idx}")
}

/// 写侧路径段白名单断言（审计 2026-09-23 F-11）：与读侧 [`is_safe_path_segment`] 同一判据、
/// fail-closed 抛错（绝不静默改写——改写会让写读两侧键错配、对象取不回）。
fn assert_safe_path_segment(s: &str, what: &str) {
    assert!(
        is_safe_path_segment(s),
        "genmedia key {what} 段未通过安全白名单（含非 [A-Za-z0-9_-] 字符或为空）：拒绝写入而非产出不可取回对象"
    );
}

/// 取回端点路径（回客户端的网关签发 URL；vkey + org 域鉴权见 [`genmedia_get_artifact`]）。
pub(crate) fn genmedia_artifact_url(org: &str, id: &str, idx: usize) -> String {
    format!("/v1/genmedia/artifacts/{org}/{id}/{idx}")
}

/// 路径段安全校验（防 S3 key 穿越）：仅允 `[A-Za-z0-9_-]`、非空。org/id 来自客户端取回路径，
/// 不可信——org 进而要与 vkey 推导的 org 比对（域隔离），id 仅约束字符集。租户 slug 天然在此集内。
pub(crate) fn is_safe_path_segment(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// 按魔数嗅探产物 MIME（取回端点 content-type；S3 GET 仅回字节、不带 content-type 元数据，故据产物头几
/// 字节判定）。覆盖常见出图（切片1b）+ 视频（切片2）+ 音频（切片3b TTS）格式；未知 → `application/octet-stream`
/// （浏览器按下载处理，安全默认）。
pub(crate) fn sniff_artifact_mime(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        "image/png"
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else if bytes.starts_with(b"GIF8") {
        "image/gif"
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        // RIFF/WAVE：MiMo TTS 默认产物（切片3b）。与 WEBP 同 RIFF 容器、靠 offset 8..12 区分。
        "audio/wav"
    } else if bytes.starts_with(b"fLaC") {
        "audio/flac"
    } else if bytes.starts_with(b"OggS") {
        // Ogg 容器（Opus/Vorbis）——MiMo `opus` 档落此。
        "audio/ogg"
    } else if bytes.len() >= 8 && &bytes[4..8] == b"ftyp" {
        // ISO BMFF（mp4/mov）box：offset 4..8 = "ftyp"（Seedance 视频产物，切片2）。
        "video/mp4"
    } else if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        "video/webm"
    } else if bytes.starts_with(b"ID3")
        || (bytes.len() >= 2 && bytes[0] == 0xFF && (bytes[1] & 0xE0) == 0xE0)
    {
        // MP3：ID3v2 标签头，或 MPEG 帧同步（0xFF + 高 3 位全 1）。JPEG（0xFF D8 FF）已在前分支拦下。
        "audio/mpeg"
    } else {
        "application/octet-stream"
    }
}

/// F6/D2（P0-3 起）：生成端点预算闸——鉴权后、触上游前对「有预算 org + 本请求量纲下模型无价（成本未知）」
/// fail-closed 拦，堵无上限烧钱通道（图/音/视频三 handler 共用）。**复用 chat 路径同一 [`BudgetGate`]**：
/// `BlockUnpriced`（org 已配预算但当前量纲无可计价信号）恰是「该花费会以 cost=NULL 落账逃过 SUM、永不触硬阈」
/// 的烧钱场景。映射与 chat 同口径：`Block`/`BlockUnpriced`→402、`BlockDegraded`→503（PG 读预算失败 D1
/// fail-closed）、`Allow`/`Warn`→放行。passthrough（无租户库，`tenant=None`）跳过（无钱可漏，fail-open）。
///
/// **P1-6 收口（承 P0-3 兜底半）——两处此前「保守而非最优」现已正式接上**：
/// 1. **按量纲精细放行**：`dimension` 指明本请求计费量纲（图像 token / 视频 Veo 按秒 / TTS 按字符，见
///    [`BillingDimension`]），闸据此判可计价（[`dimension_priceable`]），而非改前 token-only 一刀切。故 `veo`
///    带 `duration_seconds`（会落非 NULL 按秒成本）不再被误拦 402，而按预算阈值放行/拦截（解 codex ①）；仍
///    严守「不带时长的 Veo = cost=NULL → 拦」不重开烧钱洞。**量纲须与 sink 落账口径对齐**（视频按 family：
///    Veo=按秒、Seedance=token；调用方负责传对）。
/// 2. **同步 genmedia `admit()` 预留**：`reserve=true`（图像/音频同步 handler）走 `admit()` 原子预留 in-flight
///    估算成本（历史最大单笔），返回的 [`BudgetReservation`] 由调用方持到账本行写入后归还，堵「并发有价图像各读
///    同一 pre-spend 快照越硬阈」（解 codex ②）。视频 submit→poll 异步、成本落 poll 请求跨进程，无从在 submit
///    进程内持预留 → `reserve=false` 走纯 `check()`（与 chat 同锁预留不适用异步 job，窄窗硬阈下一请求兜住）。
async fn genmedia_budget_gate(
    state: &AppState,
    tenant: Option<&TenantContext>,
    model: &str,
    provider: Option<String>,
    dimension: BillingDimension,
    reserve: bool,
) -> Result<Option<BudgetReservation>, IngressError> {
    let (Some(gate), Some(t)) = (state.budget_gate(), tenant) else {
        return Ok(None);
    };
    let bctx = BudgetContext {
        org: t.org_id.clone(),
        team: t.team_id.clone(),
        project: t.project_id.clone(),
        vkey: t.virtual_key_id.clone(),
        model: model.to_string(),
        // ★provider 必须与本路径的**计量 sink 落账 provider 同口径**（codex 复审 P2）——否则闸查一处价、
        // sink 落另一处价，破「判可计价 ⟺ 落非 NULL 成本」不变量。由调用方传：图像/视频用
        // `single_provider_for`（旁路 TZ、这些模型不在 chat config 故恒 None、与其 sink 一致）；音频**须显式
        // None**（`mimo-v2.5-tts` 在 TZ chat config 重名会让 `single_provider_for` 误返 `Some("mimo")`，而音频
        // sink 刻意置 None 走 `resolve("", model)` 空键查按字符价——见 audio handler 计量段注释）。
        provider,
        // genmedia 用 concrete 模型名（非 chat claude-* 别名）→ 无别名继承回落，与本文件落账 `upstream_model=None` 同口径。
        upstream_model: None,
        billing_dimension: dimension,
    };
    // 同步 handler（reserve=true）走 admit 原子预留；视频异步 job（reserve=false）走纯 check（无 in-flight 可持）。
    let (decision, reservation) = if reserve {
        gate.admit(&bctx).await
    } else {
        (gate.check(&bctx).await, None)
    };
    match decision {
        Decision::Block { scope_level, .. } => {
            metrics::counter!(names::BUDGET_BLOCKS_TOTAL, names::L_SCOPE => scope_level.to_string())
                .increment(1);
            // 真·配额耗尽：与推理闸同源文案（企业 P1 plan D7，含 quota exceeded 供桌面分类 QUOTA）。
            Err(IngressError::BudgetExceeded(quota_exceeded_message(
                scope_level,
            )))
        }
        Decision::BlockUnpriced { model } => {
            metrics::counter!(names::BUDGET_BLOCKS_TOTAL, names::L_SCOPE => "unpriced")
                .increment(1);
            Err(IngressError::BudgetExceeded(unpriced_block_message(&model)))
        }
        Decision::BlockDegraded { dependency } => {
            metrics::counter!(names::BUDGET_BLOCKS_TOTAL, names::L_SCOPE => "degraded")
                .increment(1);
            tracing::warn!(%dependency, "genmedia 预算闸 fail-closed 拒绝（依赖降级，PG 读预算失败）");
            Err(IngressError::BudgetGateUnavailable)
        }
        Decision::Allow | Decision::Warn(_) => Ok(reservation),
    }
}

/// `POST /v1/genmedia/images` —— 图像同步生成（ADR 0017 切片1b）。
///
/// 链路：vkey 鉴权（org 归因/白名单）→ 调生成子系统出图 → 产物落 S3（D3 转存自家对象存储）→ 计量
/// （D4 图 token 入既有账本，仅成功计）→ 审计（D5 org 维）→ 返回产物取回 URL + 用量。**绝不回显 base64
/// 图字节**（落 S3 回签发 URL，ADR 0017 §3）。生成面旁路 TZ kernel，自带平台级专属上游（base_url/key）。
pub async fn genmedia_create_image(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<GenMediaImageRequest>,
) -> Response {
    genmedia_create_image_inner(&state, &headers, body)
        .await
        .unwrap_or_else(|e| e.into_response_for(Protocol::OpenAi))
}

async fn genmedia_create_image_inner(
    state: &AppState,
    headers: &HeaderMap,
    body: GenMediaImageRequest,
) -> Result<Response, IngressError> {
    let model = body.model.trim().to_string();
    if model.is_empty() {
        return Err(IngressError::MissingModel);
    }
    // vkey 鉴权（org 归因/白名单/tags）。生成端点是网关原生面——vkey 经 `Authorization: Bearer` 呈递，
    // 与 `/v1/chat/completions` 一致。passthrough（无租户库）→ tenant=None（dev：不归因/不计量/不审计）。
    let (_tags, tenant) = authorize(state, headers, AuthScheme::Bearer, &model).await?;

    // 平台级模型闸 + family 判定（codex P2 + 仿视频 L2b review P1）：鉴权后核——model 须在任一有效图像白名单内
    // （Gemini/SenseNova，L2b 可热改），否则 400（不触上游、不落无价计量行）。命中即定 family，据此选 provider/凭证 slot。
    let model_sets = state.genmedia_model_sets();
    let Some(image_family) = ImageFamily::from_model(&model_sets, &model) else {
        return Err(IngressError::GenMedia(
            fflocore_genmedia::GenerationError::BadRequest(format!(
                "不支持的生成模型 {model}（当前支持 Gemini {:?} / SenseNova {:?}）",
                model_sets.image, model_sets.sensenova_image
            )),
        ));
    };

    // 防刷（codex P1）：生成是昂贵上游调用，须与 chat 路径同受准入控制。**仅认 per-vkey RPM**——图像 token
    // 出栈才知、无法预估 TPM（`estimated_tokens=0` 让 check 退化为只读 RPM 判）；`Throttled{Tpm}` 视作放行。
    if let (Some(gate), Some(t)) = (state.rate_limiter(), tenant.as_ref()) {
        let rctx = RateLimitContext {
            vkey: t.virtual_key_id.clone(),
            estimated_tokens: 0,
        };
        if let RateLimitVerdict::Throttled {
            metric: RateMetric::Rpm,
            retry_after_secs,
        } = gate.check(&rctx).await
        {
            metrics::counter!(names::RATE_LIMITED_TOTAL, names::L_METRIC => "rpm").increment(1);
            return Err(IngressError::RateLimited {
                scope: "rpm".to_string(),
                retry_after_secs,
            });
        }
    }

    // 预算闸（F6/D2 起，P1-6 收口）：图像按 **token** 计费（gemini USD 刊例价 / sensenova 0 元均可计价 →
    // 放行按价计费；无价图像模型 → BlockUnpriced 402）。同步 handler 走 `admit()` 原子预留（codex ②），
    // 返回的 reservation 持到账本行写入后归还（见下方 metering spawn），堵并发有价图像越硬阈。
    let budget_reservation = genmedia_budget_gate(
        state,
        tenant.as_ref(),
        &model,
        state.single_provider_for(&model), // 与图像 sink 落账 provider 同口径（gemini/sensenova 不在 chat config → None）。
        BillingDimension::Token,
        true,
    )
    .await?;

    let Some(gm) = state.genmedia() else {
        return Err(IngressError::GenMediaUnavailable);
    };
    // per-org BYOK 凭证解析（ADR 0017 D5）：org 自备上游 key → 覆盖平台 key；无 + 强制 → 403；无 + 非强制 →
    // 平台 key（None）。passthrough（无租户库）→ None（平台 key）。在 data_permit 前解析——强制拒绝不占并发额度。
    // 须先于 provider 选择：平台未配 key 时凭它即席构造 BYOK provider（见下）。
    let genmedia_cred = match tenant.as_ref() {
        Some(t) => {
            state
                .resolve_genmedia_credential(&t.org_id, image_family.credential_slot())
                .await?
        }
        None => None,
    };
    // 图像 provider：据 family 选对应家；平台 baked-in（配了平台 key）→ 用之；平台无 key 但本 org 自备 BYOK →
    // 按 BYOK 即席构造；两者皆无 → 503（该家未部署 / 本 org 与平台均未配该家图像 key）。
    let image_provider = match image_family {
        ImageFamily::Gemini => state.genmedia_image_provider_for(&gm, genmedia_cred.as_ref()),
        ImageFamily::SenseNova => {
            state.genmedia_sensenova_image_provider_for(&gm, genmedia_cred.as_ref())
        }
    }
    .ok_or(IngressError::GenMediaUnavailable)?;

    // F15（审计 R7）：数据面并发额度——昂贵出图调用须受全局并发上限罩护（耗尽即时 503 卸载、不排队）。
    // 持 permit 到本函数返回（罩住 generate + S3 产物上传）。
    let _data_permit = state.data_permit().ok_or(IngressError::Overloaded)?;

    let gen_req = ImageGenerationRequest {
        prompt: body.prompt,
        input_images: body
            .input_images
            .into_iter()
            .map(|i| InputImage {
                mime_type: i.mime_type,
                data_base64: i.data_base64,
            })
            .collect(),
        aspect_ratio: body.aspect_ratio,
        image_size: body.image_size,
    };
    // 计费墙钟（同 `UsageEvent::occurred_at`）：**在调上游之前**固化。出图 + S3 上传可耗数十秒，若在
    // 落账处才取 now()，一个 08:59 发起、09:05 才出图的请求会被按高峰计而上游按平时收 = 超收（违 D4）。
    let occurred_at = chrono::Utc::now();
    let outcome = image_provider
        .generate_image(&model, &gen_req, genmedia_cred.as_ref().map(|c| c.expose()))
        .await
        .map_err(IngressError::GenMedia)?;

    // inference_id = **服务端生成**的不透明随机主键（codex P2）：绝不用客户端可控的 `x-request-id`——否则
    // 产物 S3 key 与计量账本主键被客户端操控，重用同 id 会覆盖他人产物 + `ON CONFLICT` 吞掉重复出图的计费。
    // 每次出图一把新 id（与 chat 路径每调用一 `resp.id` 同理，无客户端幂等语义）。
    let inference_id = crate::tenant_admin::generate_prefixed_id("gen_");
    // org 服务端从 vkey 推导（绝不信客户端）；passthrough（无租户库，dev 单租户）→ 用非空哨兵 `local`，
    // 使产物 key 与取回 URL 自洽（空 org 段会让取回路由 `{org}` 匹配失败）。生产恒有真 org，不走此回退。
    const PASSTHROUGH_ORG: &str = "local";
    let org = tenant
        .as_ref()
        .map(|t| t.org_id.0.clone())
        .unwrap_or_else(|| PASSTHROUGH_ORG.to_string());

    // 产物落 S3（D3）：逐张解码字节上传，回客户端网关取回 URL（绝不内联 base64 图）。
    let mut artifacts_json = Vec::with_capacity(outcome.artifacts.len());
    for (idx, art) in outcome.artifacts.iter().enumerate() {
        let key = genmedia_artifact_key(&org, &inference_id, idx);
        gm.s3
            .put(&key, art.bytes.clone(), &art.mime_type)
            .await
            .map_err(|e| {
                tracing::warn!(error = %e, "genmedia 产物落 S3 失败");
                IngressError::Internal("生成产物存储失败")
            })?;
        artifacts_json.push(json!({
            "url": genmedia_artifact_url(&org, &inference_id, idx),
            "mime_type": art.mime_type,
        }));
    }

    // 计量（D4）：图 token 映射 `IrUsage.output_tokens` 入既有账本——仅当计量启用 + 解析出租户。
    // provider 归因复用活配置单 provider 映射：genmedia 出图非 TZ 单 provider 映射 → `None`；sink 据此走
    // `resolve("", model)` 查价，命中 overrides.toml 按空 provider 键入的 `gemini-3-pro-image` USD 刊例价
    // （输入 $2/M、图像输出 $120/M）→ cost 非 NULL（ADR 0017 图像补价）。其余 genmedia 模型无价仍 None（D4 不兜底）。
    if let Some((sink, t)) = state.metering().zip(tenant.as_ref()) {
        let provider = state.single_provider_for(&model);
        let usage = IrUsage {
            input_tokens: outcome.usage.input_tokens,
            output_tokens: outcome.usage.output_tokens,
            ..Default::default()
        };
        let ev = UsageEvent {
            inference_id: inference_id.clone(),
            org_id: t.org_id.clone(),
            team_id: t.team_id.0.clone(),
            project_id: t.project_id.0.clone(),
            virtual_key_id: t.virtual_key_id.0.clone(),
            model: model.clone(),
            provider,
            // genmedia 用 concrete 模型名（非 chat claude-* 别名）→ 无别名继承需求；置 None 零行为变更
            // （查价维持 `resolve("", model)` 命中图像 USD 刊例价的既有口径）。
            upstream_model: None,
            usage,
            billed_seconds: None, // 图像同步生成走 token 口径（非按秒），现状不变。
            billed_characters: None, // 图像非按字符（仅 TTS 按字符）。
            // 调上游前固化的请求时刻（见上方 `occurred_at` 定义处），非出图完成时刻。
            occurred_at,
        };
        // P1-6：预留随账本写入归还——record 完成（行可见）后 drop，预留→账本行无空窗（同 chat 路径）。
        let reservation = budget_reservation;
        spawn_sink(&METERING_SINK_GATE, "metering", async move {
            sink.record(ev).await;
            drop(reservation);
        });
    }

    // 审计（D5，org 维）：产物已生成 + 落库成功后记一条——**best-effort**（产物已实际产生，审计写失败
    // 仅 warn、不回滚已出图，避免客户端重试触发重复计费的上游再调）。
    if let (Some(audit), Some(t)) = (state.audit(), tenant.as_ref()) {
        let ev = AuditEvent {
            org_id: Some(t.org_id.0.clone()),
            actor: format!("vkey:{}", t.virtual_key_id.0),
            action: "genmedia.image.generate".to_string(),
            target: Some(model.clone()),
            result: AuditResult::Ok,
        };
        if let Err(e) = audit.record(ev).await {
            tracing::warn!(error = %e, "genmedia 审计落库失败（产物已生成）");
        }
    }

    Ok((
        StatusCode::OK,
        Json(json!({
            "id": inference_id,
            "model": outcome.model,
            "artifacts": artifacts_json,
            "text": outcome.text,
            "usage": {
                "input_tokens": outcome.usage.input_tokens,
                "output_tokens": outcome.usage.output_tokens,
                "total_tokens": outcome.usage.total_tokens,
            },
        })),
    )
        .into_response())
}

/// `GET /v1/genmedia/artifacts/{org}/{id}/{idx}` —— 取回生成产物（ADR 0017 切片1b）。
///
/// vkey 鉴权 + **org 域隔离**（配了租户库则强制 caller org == path org，绝不跨租户）→ S3 取对象 → 流式
/// 返回 + content-type 按魔数嗅探。未配租户库（dev passthrough）→ 不鉴权（无 org 可比对）。
pub async fn genmedia_get_artifact(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, id, idx)): Path<(String, String, u32)>,
) -> Response {
    genmedia_get_artifact_inner(&state, &headers, org, id, idx)
        .await
        .unwrap_or_else(|e| e.into_response_for(Protocol::OpenAi))
}

async fn genmedia_get_artifact_inner(
    state: &AppState,
    headers: &HeaderMap,
    org: String,
    id: String,
    idx: u32,
) -> Result<Response, IngressError> {
    // 路径段净化（防 S3 key 穿越）——org/id 来自客户端 URL，校验前绝不拼 key。
    if !is_safe_path_segment(&org) || !is_safe_path_segment(&id) {
        return Err(IngressError::BadPath);
    }
    // vkey 鉴权 + org 域隔离：配了租户库 → fail-closed，caller org 须等于 path org（绝不跨租户取产物）。
    if let Some(resolver) = state.tenant_resolver() {
        let raw = parse_any_credential(headers).ok_or(IngressError::Unauthorized)?;
        let ctx = resolver.resolve(&raw).await?;
        if ctx.org_id.0 != org {
            return Err(IngressError::Forbidden("无权访问其他组织的生成产物"));
        }
    }
    let Some(gm) = state.genmedia() else {
        return Err(IngressError::GenMediaUnavailable);
    };
    let permit = state.data_permit().ok_or(IngressError::Overloaded)?;
    let key = genmedia_artifact_key(&org, &id, idx as usize);
    let Some(mut response) = gm.s3.get_stream(&key).await.map_err(|e| {
        tracing::warn!(error = %e, "genmedia 产物取回失败");
        IngressError::Internal("生成产物取回失败")
    })?
    else {
        return Err(IngressError::GenMediaNotFound);
    };

    // 只预取一个很小的前缀用于魔数嗅探；已预取的 chunk 原样接回后续流，避免丢字节。
    let mut prefix = Vec::with_capacity(12);
    let mut prefetched = Vec::new();
    while prefix.len() < 12 {
        let Some(chunk) = response.chunk().await.map_err(|e| {
            tracing::warn!(error = %e, "genmedia 产物前缀读取失败");
            IngressError::Internal("生成产物取回失败")
        })?
        else {
            break;
        };
        prefix.extend_from_slice(&chunk);
        prefetched.push(chunk);
    }
    let mime = sniff_artifact_mime(&prefix);
    let stream = futures::stream::iter(prefetched.into_iter().map(Ok::<_, reqwest::Error>))
        .chain(response.bytes_stream());
    let body_stream =
        futures::stream::unfold((stream, permit), |(mut stream, permit)| async move {
            match stream.next().await {
                Some(item) => Some((item, (stream, permit))),
                None => {
                    drop(permit);
                    None
                }
            }
        });
    Ok((
        [(header::CONTENT_TYPE, mime)],
        axum::body::Body::from_stream(body_stream),
    )
        .into_response())
}

// ──────────────────── 生成子系统：文生音 TTS 同步（ADR 0017 切片3b）────────────────────

/// `POST /v1/genmedia/audio` 请求体。`model` 必填（基名/白名单/归因键）；`text` 必填（要合成的文本）。
/// `voice`/`audio_format`/`style` 可空（用上游默认）。与图像同属近同步小产物（ADR 0017 §4）。
#[derive(Debug, Clone, serde::Deserialize)]
pub struct GenMediaAudioRequest {
    /// 客户端面模型基名（直作上游实际 id，如 `mimo-v2.5-tts`）。
    pub model: String,
    /// 要朗读/合成的文本（必填）。
    pub text: String,
    /// 音色：基础合成传预置音色名（如 `冰糖`/`Chloe`）；`mimo-v2.5-tts-voiceclone` 传参考音频
    /// data URI（`data:{mime};base64,<样本>`）。`None` = 上游默认。
    #[serde(default)]
    pub voice: Option<String>,
    /// 音频格式档（`wav`/`mp3`/`pcm16` 等）。`None` = provider 默认（`wav`）。
    #[serde(default)]
    pub audio_format: Option<String>,
    /// 自然语言指令（不被朗读）。基础合成 = 风格/情绪；`mimo-v2.5-tts-voicedesign` = 音色描述。`None` = 无。
    #[serde(default)]
    pub style: Option<String>,
}

/// `POST /v1/genmedia/audio` —— 文生音（TTS）同步合成（ADR 0017 切片3b）。
///
/// 链路同图像（切片1b）：vkey 鉴权 → 白名单闸 → RPM 防刷 → per-org BYOK 凭证解析 → 调上游合成 → 音频落 S3
/// （D3 转存自家对象存储）→ 计量（D4 token 形状入既有账本，MiMo TTS 按字符且免费期显式 0 价）→ 审计（D5 org 维）
/// → 返回产物取回 URL + 用量。**绝不回显 base64 音频字节**（落 S3 回签发 URL）。
pub async fn genmedia_create_audio(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<GenMediaAudioRequest>,
) -> Response {
    genmedia_create_audio_inner(&state, &headers, body)
        .await
        .unwrap_or_else(|e| e.into_response_for(Protocol::OpenAi))
}

async fn genmedia_create_audio_inner(
    state: &AppState,
    headers: &HeaderMap,
    body: GenMediaAudioRequest,
) -> Result<Response, IngressError> {
    let model = body.model.trim().to_string();
    if model.is_empty() {
        return Err(IngressError::MissingModel);
    }
    let (_tags, tenant) = authorize(state, headers, AuthScheme::Bearer, &model).await?;

    // 平台级模型闸（同图像，codex P2）：鉴权后核——model 须在有效音频白名单内（L2b：入口 load 一次），否则 400
    // （不触上游、不落计量行）。
    let model_sets = state.genmedia_model_sets();
    if !model_sets.audio.iter().any(|m| m == &model) {
        return Err(IngressError::GenMedia(
            fflocore_genmedia::GenerationError::BadRequest(format!(
                "不支持的文生音模型 {model}（当前支持 {:?}）",
                model_sets.audio
            )),
        ));
    }

    // 防刷（同图像）：仅认 per-vkey RPM（音频 token 出栈才知，无法预估 TPM）。
    if let (Some(gate), Some(t)) = (state.rate_limiter(), tenant.as_ref()) {
        let rctx = RateLimitContext {
            vkey: t.virtual_key_id.clone(),
            estimated_tokens: 0,
        };
        if let RateLimitVerdict::Throttled {
            metric: RateMetric::Rpm,
            retry_after_secs,
        } = gate.check(&rctx).await
        {
            metrics::counter!(names::RATE_LIMITED_TOTAL, names::L_METRIC => "rpm").increment(1);
            return Err(IngressError::RateLimited {
                scope: "rpm".to_string(),
                retry_after_secs,
            });
        }
    }

    // 预算闸（F6/D2 起，P1-6 收口）：TTS 按**字符**计费——配了 `output_per_character` 即可计价放行、按字符
    // 落账（当前 MiMo 限时免费以显式 0 价登记）。同步 handler 走 `admit()` 预留（codex ②），
    // reservation 持到账本行写入后归还（见下方 metering spawn）。
    let budget_reservation = genmedia_budget_gate(
        state,
        tenant.as_ref(),
        &model,
        None, // ★须 None★：与音频 sink 同口径——`mimo-v2.5-tts` 在 TZ chat config 重名，`single_provider_for`
        // 会误返 `Some("mimo")`，而音频 sink 刻意 provider=None 走 `resolve("", model)` 查按字符价；传 None
        // 才让闸与 sink 都命中空键的 `output_per_character`（codex 复审 P2：否则启用按字符价后有预算 org 误 402）。
        BillingDimension::PerCharacter,
        true,
    )
    .await?;

    let Some(gm) = state.genmedia() else {
        return Err(IngressError::GenMediaUnavailable);
    };
    // 音频端点须配了 TTS provider（仅图像/视频部署 → audio_provider None → 503）。
    let Some(audio_provider) = gm.audio_provider.as_ref() else {
        return Err(IngressError::GenMediaUnavailable);
    };

    // per-org BYOK 凭证解析（同图像，ADR 0017 D5）：org 自备 → 覆盖；无 + 强制 → 403；无 + 非强制 / passthrough → 平台 key。
    let genmedia_cred = match tenant.as_ref() {
        Some(t) => {
            state
                .resolve_genmedia_credential(
                    &t.org_id,
                    genmedia_credential_slot(&model_sets, &model),
                )
                .await?
        }
        None => None,
    };

    // F15（审计 R7）：合成是昂贵上游调用，持 permit 罩住（generate + S3 上传）。
    let _data_permit = state.data_permit().ok_or(IngressError::Overloaded)?;

    let gen_req = AudioGenerationRequest {
        text: body.text,
        voice: body.voice,
        audio_format: body.audio_format,
        style: body.style,
    };
    // 计费墙钟：**在调上游之前**固化（同出图路径）——合成 + 上传耗时可跨越时段边界，落账处取 now() 会超收。
    let occurred_at = chrono::Utc::now();
    let outcome = audio_provider
        .generate_audio(&model, &gen_req, genmedia_cred.as_ref().map(|c| c.expose()))
        .await
        .map_err(IngressError::GenMedia)?;

    // inference_id 服务端生成（同图像，绝不信客户端 x-request-id）；org 从 vkey 推导（passthrough → `local`）。
    let inference_id = crate::tenant_admin::generate_prefixed_id("gen_");
    const PASSTHROUGH_ORG: &str = "local";
    let org = tenant
        .as_ref()
        .map(|t| t.org_id.0.clone())
        .unwrap_or_else(|| PASSTHROUGH_ORG.to_string());

    // 产物落 S3（D3）：单条音频，回客户端网关取回 URL（绝不内联 base64 音频）。
    let key = genmedia_artifact_key(&org, &inference_id, 0);
    gm.s3
        .put(
            &key,
            outcome.artifact.bytes.clone(),
            &outcome.artifact.mime_type,
        )
        .await
        .map_err(|e| {
            tracing::warn!(error = %e, "genmedia 音频产物落 S3 失败");
            IngressError::Internal("生成产物存储失败")
        })?;

    // 计量（D4）：文生音 TTS 业界按**朗读文本字符数**计费（非 token），故落 billed_characters = 朗读文本字符数
    // （Unicode 标量计数；同步 handler 直接捕获，文本就在手——不像视频拆 submit→poll）；token 仍记入既有账本供
    // 用量 KPI。计量分流走按字符维度（billed_seconds=None）：MiMo 当前限时免费，模型库以显式 0 元/字符登记；付费后
    // 只需更新空 provider 键的官方单价即可生效（对偶 Seedance/图像补价）。
    // provider **恒 None**（genmedia 旁路 TZ）：reconcile 据「空 provider」识别 genmedia 行 + 走 overrides 空 provider
    // 键查价（见 admin.rs `get_reconcile`）。**不可**用 `single_provider_for`——`mimo-v2.5-tts` 在 TZ chat config 亦有
    // 登记，会误返 `Some("mimo")`，使该行被 reconcile 当普通 chat 行误判 Unresolvable（图像/视频模型不在 chat config 故
    // single_provider_for 天然返 None；音频模型与 chat 重名故须显式置 None）。
    if let Some((sink, t)) = state.metering().zip(tenant.as_ref()) {
        let provider: Option<String> = None;
        let billed_characters = gen_req.text.chars().count() as u64;
        let usage = IrUsage {
            input_tokens: outcome.usage.input_tokens,
            output_tokens: outcome.usage.output_tokens,
            ..Default::default()
        };
        let ev = UsageEvent {
            inference_id: inference_id.clone(),
            org_id: t.org_id.clone(),
            team_id: t.team_id.0.clone(),
            project_id: t.project_id.0.clone(),
            virtual_key_id: t.virtual_key_id.0.clone(),
            model: model.clone(),
            provider,
            // 音频 TTS：上方已刻意 provider=None 防 mimo 重名误判；别名继承同样不适用，置 None。
            upstream_model: None,
            usage,
            billed_seconds: None,
            billed_characters: Some(billed_characters),
            // 调上游前固化的请求时刻（见上方 `occurred_at` 定义处），非合成完成时刻。
            occurred_at,
        };
        // P1-6：预留随账本写入归还——record 完成后 drop（同图像/chat 路径）。
        let reservation = budget_reservation;
        spawn_sink(&METERING_SINK_GATE, "metering", async move {
            sink.record(ev).await;
            drop(reservation);
        });
    }

    // 审计（D5，org 维）：best-effort（产物已生成，审计写失败仅 warn）。
    if let (Some(audit), Some(t)) = (state.audit(), tenant.as_ref()) {
        let ev = AuditEvent {
            org_id: Some(t.org_id.0.clone()),
            actor: format!("vkey:{}", t.virtual_key_id.0),
            action: "genmedia.audio.generate".to_string(),
            target: Some(model.clone()),
            result: AuditResult::Ok,
        };
        if let Err(e) = audit.record(ev).await {
            tracing::warn!(error = %e, "genmedia 音频审计落库失败（产物已生成）");
        }
    }

    Ok((
        StatusCode::OK,
        Json(json!({
            "id": inference_id,
            "model": outcome.model,
            "artifact": {
                "url": genmedia_artifact_url(&org, &inference_id, 0),
                "mime_type": outcome.artifact.mime_type,
            },
            "usage": {
                "input_tokens": outcome.usage.input_tokens,
                "output_tokens": outcome.usage.output_tokens,
                "total_tokens": outcome.usage.total_tokens,
            },
        })),
    )
        .into_response())
}

// ──────────────────── 生成子系统：视频异步 job（ADR 0017 切片2）────────────────────

/// `POST /v1/genmedia/videos` 请求体（网关原生生成形态）。`model`+`prompt` 必填；图生视频按家给首帧——
/// `first_frame_image_url`（Seedance，URL）或 `first_frame_image_inline`（Veo，inline base64），二选一。
#[derive(Debug, Clone, serde::Deserialize)]
pub struct GenMediaVideoRequest {
    /// 客户端面模型基名（切片2 直作上游实际 id，如 `doubao-seedance-2-0-260128`）。
    pub model: String,
    pub prompt: String,
    /// 宽高比（如 `16:9`/`adaptive`）。`None` = 用上游默认。
    #[serde(default)]
    pub aspect_ratio: Option<String>,
    /// 分辨率档（如 `720p`/`1080p`）。`None` = 用上游默认。
    #[serde(default)]
    pub resolution: Option<String>,
    /// 时长（秒）。Veo 必须显式提供；Seedance 的 `None` 使用上游默认。
    #[serde(default)]
    pub duration_seconds: Option<u32>,
    /// 首帧参考图 URL（图生视频；须公网可达，上游自取）。`None` = 纯文生视频。**Seedance 用此**（Veo 不接受 URL）。
    #[serde(default)]
    pub first_frame_image_url: Option<String>,
    /// 首帧参考图**内联 base64**（图生视频）。`None` = 纯文生视频。**Veo 用此**（Seedance 用 URL）。
    #[serde(default)]
    pub first_frame_image_inline: Option<GenMediaInputImage>,
    /// 是否打水印（默认 false）。
    #[serde(default)]
    pub watermark: bool,
}

/// 支持的视频生成模型白名单（同图像白名单理由，codex P2）：生成面无 TZ 目录拒未知/停用模型，须出栈前显式核
/// 模型在册，防平台 key 打任意未批模型 + 落无价计量行。**按家分组**以路由到对应 provider（family→计费口径由
/// ingress 硬编码，见 `billed_seconds`）。**L2b：此为编译期默认，配置文件 `[seedance]` / `[veo]` 各自 `models` 可覆盖。**
///
/// 切片2 火山方舟 Seedance（task API）。`-1-0-pro-fast-` 为 v1.0 轻量变体（真机验证标的，task=T2V/I2V，
/// wire 契约：`content` 数组 + 顶层 `resolution/ratio/duration/watermark`，图生视频 `image_url` 带 `role:first_frame`）。
pub(crate) const SEEDANCE_VIDEO_MODELS: &[&str] = &[
    "doubao-seedance-2-0-260128",
    "doubao-seedance-1-0-pro-fast-251015",
];
/// 切片3 Google Veo（Gemini AI Studio LRO）。3b-ii 按秒计费已接：成功计量时 `duration_seconds × output_per_second`
/// （litellm `output_cost_per_second`）折进 `inference_usage.cost`；客户端未传时长 → cost NULL（不臆测）。
pub(crate) const VEO_VIDEO_MODELS: &[&str] = &["veo-3.1-generate-preview"];

/// 视频计费/路由 **family**（Seedance vs Veo）。**L2b review P1 彻底解的核心抽象**：family 决定
/// routing（哪家 provider）/ 凭证 slot / 计费口径（Veo 按秒 vs Seedance 按 token），三者本就 1:1 同源。
/// submit 时据**当时**有效白名单 [`VideoFamily::from_model`] 定、随 job 行持久（`billing_family` 列）；
/// poll 时据**持久值** [`VideoFamily::parse`] 复原（而非 poll 时实时白名单）→ 在途 job 对跨 family 热改免疫。
/// **family 标识（`seedance`/`veo`）硬编码、稳定**——L2b 只数据化「哪个模型属哪家」，绝不数据化「哪家什么口径」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VideoFamily {
    Seedance,
    Veo,
}

impl VideoFamily {
    /// 持久串（落 `generation_job.billing_family`；poll 据此复原 family）。与 0013 migration CHECK 一致。
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Seedance => "seedance",
            Self::Veo => "veo",
        }
    }

    /// 从持久串复原（poll 路径）。未知/旧值 → `None`（poll 回退实时白名单推导，见 `genmedia_get_job_inner`）。
    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "seedance" => Some(Self::Seedance),
            "veo" => Some(Self::Veo),
            _ => None,
        }
    }

    /// 据**有效白名单**定模型 family（submit 路径，结果持久进 job 行）。模型不在任一视频集 → `None`。
    /// **veo 优先**——与 cross-family 误配告警（[`GenMediaModelSets::warn_video_family_conflicts`]）一致。
    pub(crate) fn from_model(sets: &GenMediaModelSets, model: &str) -> Option<Self> {
        if sets.veo.iter().any(|m| m == model) {
            Some(Self::Veo)
        } else if sets.seedance.iter().any(|m| m == model) {
            Some(Self::Seedance)
        } else {
            None
        }
    }

    /// **per-org BYOK 凭证 slot 名**（org 自备该家上游 key 存于 tenant-credentials 的此键下）。各家一把独立平台
    /// key（`FFLOCORE_GENMEDIA_*`），故 BYOK 覆盖亦按家分 slot。
    pub(crate) fn credential_slot(self) -> &'static str {
        match self {
            Self::Seedance => "genmedia_seedance_api_key",
            Self::Veo => "genmedia_veo_api_key",
        }
    }

    /// 是否**按秒计费**（仅 Veo `durationSeconds × 每秒价`；Seedance 按输出视频 token 计）。计费口径硬编码
    /// （L2b 铁律），故配错最多 provider 不匹配请求失败，绝不静默错计费。
    pub(crate) fn bills_per_second(self) -> bool {
        matches!(self, Self::Veo)
    }
}

/// 图像 family（Gemini vs SenseNova）。仿 [`VideoFamily`]，但图像同步单次返回、**无 job 持久化**，
/// 故无需 `as_str`/`parse`（无跨请求状态要复原）——每次请求据**当时**有效白名单实时判定即可。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImageFamily {
    Gemini,
    SenseNova,
}

impl ImageFamily {
    /// 据有效白名单定模型 family。模型不在任一图像集 → `None`。**gemini 优先**——与 cross-family 误配告警
    /// （[`GenMediaModelSets::warn_image_family_conflicts`]）一致。
    pub(crate) fn from_model(sets: &GenMediaModelSets, model: &str) -> Option<Self> {
        if sets.image.iter().any(|m| m == model) {
            Some(Self::Gemini)
        } else if sets.sensenova_image.iter().any(|m| m == model) {
            Some(Self::SenseNova)
        } else {
            None
        }
    }

    /// **per-org BYOK 凭证 slot 名**（同 [`VideoFamily::credential_slot`] 语义）。
    pub(crate) fn credential_slot(self) -> &'static str {
        match self {
            Self::Gemini => "genmedia_gemini_api_key",
            Self::SenseNova => "genmedia_sensenova_api_key",
        }
    }
}

/// 据 family 选视频 provider（各家上游 wire 不同但共用 job/中继/回源范式）。对应 provider 未装（仅配了另一家）
/// → `None`（handler 报 503）。family 由调用方据有效白名单（submit）或持久 job 行（poll）确定，故此处不再碰白名单。
fn video_provider_for(
    gm: &GenMediaState,
    family: VideoFamily,
) -> Option<&Arc<dyn VideoGenerationProvider>> {
    match family {
        VideoFamily::Veo => gm.veo_provider.as_ref(),
        VideoFamily::Seedance => gm.video_provider.as_ref(),
    }
}

fn record_video_usage(
    state: &AppState,
    org: &str,
    id: &str,
    job: &fflocore_tenancy::GenerationJob,
    family: VideoFamily,
    usage: &fflocore_genmedia::GenerationUsage,
) {
    let Some(sink) = state.metering() else {
        return;
    };
    let billed_seconds = if family.bills_per_second() {
        job.duration_seconds.and_then(|s| u64::try_from(s).ok())
    } else {
        None
    };
    let ev = UsageEvent {
        inference_id: id.to_string(),
        org_id: OrgId(org.to_string()),
        team_id: job.team_id.clone(),
        project_id: job.project_id.clone(),
        virtual_key_id: job.virtual_key_id.clone(),
        model: job.model.clone(),
        provider: state.single_provider_for(&job.model),
        upstream_model: None,
        usage: IrUsage {
            output_tokens: usage.output_tokens,
            ..Default::default()
        },
        billed_seconds,
        billed_characters: None,
        occurred_at: job.created_at,
    };
    spawn_sink(&METERING_SINK_GATE, "metering", async move {
        sink.record(ev).await;
    });
}

fn record_genmedia_sink_failure(reason: &'static str) {
    metrics::counter!(
        names::SINK_FAILURES_TOTAL,
        names::L_SINK => "retention",
        names::L_REASON => reason
    )
    .increment(1);
}

/// genmedia 模型 → **per-org BYOK 凭证 slot 名**（图像/音频端点用；视频端点改走 [`VideoFamily::credential_slot`]
/// 以据持久 family 而非实时白名单）。视频/图像 family 各委托其枚举避免重复；音频 → mimo slot；均未命中
/// （不在册模型）→ 回退 gemini 默认 slot（准入闸已在此之前拒绝，实际不会触发，仅防御性回退）。返回的 slot 交
/// [`AppState::resolve_genmedia_credential`]：org 自备该 slot → 覆盖平台 key；无 → 平台 key（或强制下 403）。
fn genmedia_credential_slot(sets: &GenMediaModelSets, model: &str) -> &'static str {
    if let Some(family) = VideoFamily::from_model(sets, model) {
        family.credential_slot()
    } else if sets.audio.iter().any(|m| m == model) {
        "genmedia_mimo_api_key"
    } else if let Some(family) = ImageFamily::from_model(sets, model) {
        family.credential_slot()
    } else {
        "genmedia_gemini_api_key"
    }
}

/// 视频产物下载字节上限（ADR 0017 D3：防大对象灌内存/撑爆存储）。256 MiB——远超常规 5~10s 短视频，
/// 超限 provider 报 `ArtifactTooLarge` → 502（不把超大 mp4 拉进内存）。
const MAX_VIDEO_ARTIFACT_BYTES: u64 = 256 * 1024 * 1024;

pub(crate) fn poll_error_terminal_status(
    e: &fflocore_genmedia::GenerationError,
) -> Option<&'static str> {
    match e {
        fflocore_genmedia::GenerationError::Upstream { status, .. }
            if *status == 404 || *status == 410 =>
        {
            Some("expired")
        }
        _ => None,
    }
}

fn visible_genmedia_upstream_error(e: &fflocore_genmedia::GenerationError) -> bool {
    match e {
        fflocore_genmedia::GenerationError::Upstream { status, .. } => {
            *status == 400 || *status == 429
        }
        _ => false,
    }
}

pub(crate) fn artifact_delivery_terminal(e: &fflocore_genmedia::GenerationError) -> bool {
    matches!(
        e,
        fflocore_genmedia::GenerationError::Upstream { status: 403, .. }
            | fflocore_genmedia::GenerationError::Upstream { status: 404, .. }
            | fflocore_genmedia::GenerationError::ArtifactTooLarge { .. }
            | fflocore_genmedia::GenerationError::NoArtifact
            | fflocore_genmedia::GenerationError::Decode(_)
    )
}

fn video_delivery_failure_detail(e: &fflocore_genmedia::GenerationError) -> &'static str {
    match e {
        fflocore_genmedia::GenerationError::ArtifactTooLarge { .. } => "生成产物超过网关大小上限",
        _ => "生成产物下载失败",
    }
}

/// job 有效窗口（天）≈ Seedance task 7 天窗口。超期未达终态 → 惰性回源时落 `expired`（上游 ref 多半已失效）。
const VIDEO_JOB_TTL_DAYS: i64 = 7;

/// `POST /v1/genmedia/videos` —— 视频异步生成 submit（ADR 0017 切片2）。
///
/// 链路：vkey 鉴权（org 归因/白名单）→ RPM 防刷 → 调子系统 submit 上游 → 落 PG `generation_job`（`pending`，
/// 持上游 ref 内部映射）→ 审计（org 维 `genmedia.video.submit`）→ 立即回**网关 job_id**（`202 pending`）。
/// 客户端尔后轮询 `GET /v1/generation/jobs/{id}`（惰性回源）。**绝不外泄上游 task id/URL**。
pub async fn genmedia_create_video(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<GenMediaVideoRequest>,
) -> Response {
    genmedia_create_video_inner(&state, &headers, body)
        .await
        .unwrap_or_else(|e| e.into_response_for(Protocol::OpenAi))
}

async fn genmedia_create_video_inner(
    state: &AppState,
    headers: &HeaderMap,
    body: GenMediaVideoRequest,
) -> Result<Response, IngressError> {
    let model = body.model.trim().to_string();
    if model.is_empty() {
        return Err(IngressError::MissingModel);
    }
    let (_tags, tenant) = authorize(state, headers, AuthScheme::Bearer, &model).await?;

    // 平台级模型闸 + family 判定（codex P2 + L2b review P1）：鉴权后核——model 须在任一有效视频白名单内
    // （Seedance/Veo，L2b 可热改），否则 400（不触上游、不落 job/计量行）。命中即定 family（**submit 时**固化，
    // 随 job 行持久 → poll 据此而非 poll 时实时白名单选 provider/slot/计费口径，在途 job 对跨 family 热改免疫）。
    let model_sets = state.genmedia_model_sets();
    let Some(family) = VideoFamily::from_model(&model_sets, &model) else {
        return Err(IngressError::GenMedia(
            fflocore_genmedia::GenerationError::BadRequest(format!(
                "不支持的视频生成模型 {model}（当前支持 Seedance {:?} / Veo {:?}）",
                model_sets.seedance, model_sets.veo
            )),
        ));
    };

    if family == VideoFamily::Veo && body.duration_seconds.is_none() {
        return Err(IngressError::GenMedia(
            fflocore_genmedia::GenerationError::BadRequest(
                "Veo 视频请求必须显式提供 duration_seconds".into(),
            ),
        ));
    }

    // 防刷（同图像）：仅认 per-vkey RPM（视频 token 出栈才知，无法预估 TPM）。
    if let (Some(gate), Some(t)) = (state.rate_limiter(), tenant.as_ref()) {
        let rctx = RateLimitContext {
            vkey: t.virtual_key_id.clone(),
            estimated_tokens: 0,
        };
        if let RateLimitVerdict::Throttled {
            metric: RateMetric::Rpm,
            retry_after_secs,
        } = gate.check(&rctx).await
        {
            metrics::counter!(names::RATE_LIMITED_TOTAL, names::L_METRIC => "rpm").increment(1);
            return Err(IngressError::RateLimited {
                scope: "rpm".to_string(),
                retry_after_secs,
            });
        }
    }

    // 预算闸（F6/D2 起，P1-6 收口）：视频计费量纲**按 family**——Veo 按秒（必须显式提供 `duration_seconds`）；
    // Seedance 按**输出视频 token**（与 sink
    // 落账 `billed_seconds=None` 走 token cost 的口径一致——**务必对齐**：若对 Seedance 也传按秒量纲，其无
    // `output_per_second` 会被误判无价 402、回归 token 计价）。视频 submit→poll 异步、成本落后续 poll 请求跨进程，
    // 无从在此 submit 进程内持 `admit()` 预留 → `reserve=false` 走纯 `check()`（窄窗硬阈由 poll 时下一请求兜住）。
    // `has_duration` 对齐 sink 实际按秒计费所读的**持久化时长**（`i32::try_from` 后落 job 行、poll 读回）——
    // 而非裸 `is_some()`：越 i32 的时长（不现实）落库为 NULL → sink cost=NULL，故此处也判不可计价、不放行，
    // 让「闸判可计价 ⟺ sink 落非 NULL 成本」严格成立，不留越界时长的烧钱缝（与下方 job 行 duration_seconds 同式）。
    let video_dimension = if family.bills_per_second() {
        BillingDimension::PerSecond {
            has_duration: body
                .duration_seconds
                .and_then(|s| i32::try_from(s).ok())
                .is_some(),
        }
    } else {
        BillingDimension::Token
    };
    // provider 与视频 sink 落账同口径：`single_provider_for`（seedance/veo 不在 chat config → None、走空键查价）。
    genmedia_budget_gate(
        state,
        tenant.as_ref(),
        &model,
        state.single_provider_for(&model),
        video_dimension,
        false,
    )
    .await?;

    let Some(gm) = state.genmedia() else {
        return Err(IngressError::GenMediaUnavailable);
    };
    // 视频端点须配齐 job 存储（无 DATABASE_URL → 503）+ 该模型对应家的 provider（仅装了另一家 → 503）。
    let Some(job_store) = gm.job_store.as_ref() else {
        return Err(IngressError::GenMediaUnavailable);
    };
    let Some(video_provider) = video_provider_for(&gm, family) else {
        return Err(IngressError::GenMediaUnavailable);
    };

    // per-org BYOK 凭证解析（同图像，ADR 0017 D5）：org 自备 → 覆盖；无 + 强制 → 403；无 + 非强制 / passthrough → 平台 key。
    let genmedia_cred = match tenant.as_ref() {
        Some(t) => {
            state
                .resolve_genmedia_credential(&t.org_id, family.credential_slot())
                .await?
        }
        None => None,
    };

    // F15（审计 R7）：submit 是昂贵上游调用，持 permit 罩住。
    let _data_permit = state.data_permit().ok_or(IngressError::Overloaded)?;

    let gen_req = VideoGenerationRequest {
        prompt: body.prompt,
        aspect_ratio: body.aspect_ratio,
        resolution: body.resolution,
        duration_seconds: body.duration_seconds,
        first_frame_image_url: body.first_frame_image_url,
        first_frame_image_inline: body.first_frame_image_inline.map(|i| InputImage {
            mime_type: i.mime_type,
            data_base64: i.data_base64,
        }),
        watermark: body.watermark,
    };
    let upstream_ref = video_provider
        .submit_video(&model, &gen_req, genmedia_cred.as_ref().map(|c| c.expose()))
        .await
        .map_err(IngressError::GenMedia)?;

    // job_id = 服务端不透明随机主键（codex P2，同图像）：绝不用客户端可控值。客户端唯一可见句柄。
    let job_id = crate::tenant_admin::generate_prefixed_id("gen_");
    // 四维归因 + org（passthrough 无租户库 → 哨兵 `local`，使 job FK/取回路由自洽；生产恒有真租户）。
    const PASSTHROUGH: &str = "local";
    let (org, team, project, vkey) = match tenant.as_ref() {
        Some(t) => (
            t.org_id.0.clone(),
            t.team_id.0.clone(),
            t.project_id.0.clone(),
            t.virtual_key_id.0.clone(),
        ),
        None => (
            PASSTHROUGH.to_string(),
            PASSTHROUGH.to_string(),
            PASSTHROUGH.to_string(),
            PASSTHROUGH.to_string(),
        ),
    };
    let new_job = fflocore_tenancy::NewGenerationJob {
        job_id: job_id.clone(),
        team_id: team,
        project_id: project,
        virtual_key_id: vkey,
        model: model.clone(),
        upstream_ref: upstream_ref.0.clone(),
        // 按秒计费量纲（ADR 0017 D4）：落请求时长，success 时读回计费（poll 不回实际时长，故取请求值；
        // 未指定 → NULL → 无从按秒计 → cost NULL，不臆测默认时长）。i32 越界（不应发生）→ None 同样安全。
        duration_seconds: body.duration_seconds.and_then(|s| i32::try_from(s).ok()),
        // submit-time family 固化（L2b review P1）：poll 据此而非实时白名单选 provider/slot/计费口径。
        billing_family: Some(family.as_str().to_string()),
        expires_at: chrono::Utc::now() + chrono::Duration::days(VIDEO_JOB_TTL_DAYS),
    };
    job_store
        .scope(OrgId(org.clone()))
        .insert_generation_job(&new_job)
        .await
        .map_err(|e| {
            tracing::warn!(error = %e, "genmedia 视频 job 落库失败");
            IngressError::Internal("生成 job 持久化失败")
        })?;

    // 审计（D5，org 维）：submit 一条。best-effort（job 已落库，审计写失败仅 warn）。
    if let (Some(audit), Some(t)) = (state.audit(), tenant.as_ref()) {
        let ev = AuditEvent {
            org_id: Some(t.org_id.0.clone()),
            actor: format!("vkey:{}", t.virtual_key_id.0),
            action: "genmedia.video.submit".to_string(),
            target: Some(model.clone()),
            result: AuditResult::Ok,
        };
        if let Err(e) = audit.record(ev).await {
            tracing::warn!(error = %e, "genmedia 视频 submit 审计落库失败");
        }
    }

    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "id": job_id, "status": "pending", "model": model })),
    )
        .into_response())
}

/// 视频 job 的客户端响应 JSON（绝不外泄上游 ref/URL；succeeded 回网关取回 URL）。
fn video_job_response(id: &str, org: &str, job: &fflocore_tenancy::GenerationJob) -> Response {
    let mut body = json!({ "id": id, "status": job.status, "model": job.model });
    match job.status.as_str() {
        "succeeded" => {
            body["usage"] = json!({ "output_tokens": job.output_tokens });
            if job.artifact_s3_key.is_some() {
                // 回网关取回 URL（vkey + org 域鉴权见 genmedia_get_artifact）；idx 恒 0（单产物）。
                body["artifact"] = json!({ "url": genmedia_artifact_url(org, id, 0) });
            }
        }
        "failed" => {
            if let Some(d) = &job.error_detail {
                body["error"] = json!(d);
            }
        }
        _ => {}
    }
    (StatusCode::OK, Json(body)).into_response()
}

/// `GET /v1/generation/jobs/{id}` —— 轮询视频 job（ADR 0017 切片2，**网关惰性回源**，D2）。
///
/// vkey 鉴权 → org 域查 job（跨租户查不到 → 404）→ 已终态直接回；非终态则**代查上游一次**、更新本地 job 行：
/// running→标 running；succeeded→**下载产物转存自家 S3**（流式 + 大小上限，D3）→ 终态化（**仅赢得迁移者计费**，
/// 防并发重复计费，仅成功计 D4）；failed/expired→落终态。上游 ref 过期/本地超 TTL → `expired`（仍可查）。
pub async fn genmedia_get_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    genmedia_get_job_inner(&state, &headers, id)
        .await
        .unwrap_or_else(|e| e.into_response_for(Protocol::OpenAi))
}

async fn genmedia_get_job_inner(
    state: &AppState,
    headers: &HeaderMap,
    id: String,
) -> Result<Response, IngressError> {
    if !is_safe_path_segment(&id) {
        return Err(IngressError::BadPath);
    }
    // vkey 鉴权 → org + vkey（配了租户库 fail-closed；passthrough 无库 → 哨兵 `local`，与 submit 自洽）。
    let (org, vkey) = if let Some(resolver) = state.tenant_resolver() {
        let raw = parse_any_credential(headers).ok_or(IngressError::Unauthorized)?;
        let ctx = resolver.resolve(&raw).await?;
        (ctx.org_id.0, Some(ctx.virtual_key_id))
    } else {
        ("local".to_string(), None)
    };

    let Some(gm) = state.genmedia() else {
        return Err(IngressError::GenMediaUnavailable);
    };
    // 有效白名单：仅供 **legacy 在途 job**（0013 迁移前落库、`billing_family=NULL`）回退推导 family——L2b review
    // P1 彻底解后，新 job 的 family 据持久 `billing_family` 复原、不再碰实时白名单（在途 job 免疫跨 family 热改）。
    // 入口 `load` 一次，单请求内一致，免受并发 reload 影响。
    let model_sets = state.genmedia_model_sets();
    // job 存储是读 job 的前提；provider 仅非终态回源时才需（按 job.model 选家，见下），故此处先只取 store。
    let Some(job_store) = gm.job_store.as_ref() else {
        return Err(IngressError::GenMediaUnavailable);
    };
    let scope = job_store.scope(OrgId(org.clone()));
    let Some(job) = scope.get_generation_job(&id).await.map_err(|e| {
        tracing::warn!(error = %e, "genmedia 视频 job 读取失败");
        IngressError::Internal("生成 job 读取失败")
    })?
    else {
        return Err(IngressError::GenMediaNotFound);
    };

    let cur = fflocore_genmedia::JobStatus::parse(&job.status);
    // 已终态：直接回当前态，绝不回源（上游 ref 可能已过期）。
    if matches!(cur, Some(s) if s.is_terminal()) {
        return Ok(video_job_response(&id, &org, &job));
    }
    // 非终态但本地有效窗口已过 → 落 expired（上游 ref 多半已失效，无从回源）。
    if chrono::Utc::now() > job.expires_at {
        if let Err(e) = scope
            .finalize_generation_job_terminal(&id, "expired", Some("job 有效窗口已过"))
            .await
        {
            tracing::warn!(error = %e, job = %id, "视频 job 落 expired 失败（下次轮询重试）");
        }
        let refreshed = scope
            .get_generation_job(&id)
            .await
            .ok()
            .flatten()
            .unwrap_or(job);
        return Ok(video_job_response(&id, &org, &refreshed));
    }

    // 非终态须回源——据**持久 job 行的 family**（submit 时固化）选 provider / 凭证 slot / 计费口径，使在途 job
    // 对跨 family 热改免疫（L2b review P1 彻底解）。0013 迁移前的历史在途 job `billing_family=NULL` → 回退实时
    // 白名单推导（无从追溯其 submit-time family，与本修前现状一字不差）；既无持久 family、model 又已不在任一视频集 → 503。
    let Some(family) = job
        .billing_family
        .as_deref()
        .and_then(VideoFamily::parse)
        .or_else(|| VideoFamily::from_model(&model_sets, &job.model))
    else {
        return Err(IngressError::GenMediaUnavailable);
    };
    // 该家 provider 未装（如配置变更后只剩另一家）→ 503。
    let Some(video_provider) = video_provider_for(&gm, family) else {
        return Err(IngressError::GenMediaUnavailable);
    };

    // per-org BYOK 凭证解析（ADR 0017 D5）：poll/download 在独立轮询请求中发生，据 job 所属 org 重解析该家凭证
    // （submit 时已验过；org 中途撤 key 则此处 403，行为一致）。passthrough（vkey=None）→ None（平台 key）。
    let genmedia_cred = if vkey.is_some() {
        state
            .resolve_genmedia_credential(&OrgId(org.clone()), family.credential_slot())
            .await?
    } else {
        None
    };
    let cred_ref = genmedia_cred.as_ref().map(|c| c.expose());

    // 防刷：惰性回源会**对上游发起调用**，客户端高频轮询会放大成上游 DoS——故回源前过 per-vkey RPM 闸
    // （同 submit/图像「生成是昂贵上游调用须受准入控制」纪律）。仅认 RPM（轮询无 token 预估）；终态早返路径
    // 不计闸（只读本地、不触上游）。passthrough（无 vkey）不限。
    if let (Some(gate), Some(vk)) = (state.rate_limiter(), vkey.as_ref()) {
        let rctx = RateLimitContext {
            vkey: vk.clone(),
            estimated_tokens: 0,
        };
        if let RateLimitVerdict::Throttled {
            metric: RateMetric::Rpm,
            retry_after_secs,
        } = gate.check(&rctx).await
        {
            metrics::counter!(names::RATE_LIMITED_TOTAL, names::L_METRIC => "rpm").increment(1);
            return Err(IngressError::RateLimited {
                scope: "rpm".to_string(),
                retry_after_secs,
            });
        }
    }

    // 惰性回源：代查上游一次。回源失败（瞬时）→ 不腐化 job，回当前态（客户端续轮询）。
    let poll = match video_provider
        .poll_job(
            &fflocore_genmedia::UpstreamJobRef(job.upstream_ref.clone()),
            cred_ref,
        )
        .await
    {
        Ok(p) => p,
        Err(e) => {
            if let Some(terminal_status) = poll_error_terminal_status(&e) {
                let finalized = match scope
                    .finalize_generation_job_terminal(
                        &id,
                        terminal_status,
                        Some("上游任务已过期或不存在"),
                    )
                    .await
                {
                    Ok(won) => won,
                    Err(finalize_err) => {
                        record_genmedia_sink_failure("write");
                        tracing::warn!(
                            error = %finalize_err,
                            job = %id,
                            "视频 job 过期终态化失败（下次轮询重试）"
                        );
                        return Ok(video_job_response(&id, &org, &job));
                    }
                };
                if finalized {
                    tracing::info!(job = %id, "视频 job 已因上游任务不可用落 expired");
                }
                let refreshed = scope
                    .get_generation_job(&id)
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or(job);
                return Ok(video_job_response(&id, &org, &refreshed));
            }
            if visible_genmedia_upstream_error(&e) {
                return Err(IngressError::GenMedia(e));
            }
            tracing::warn!(error = %e, job = %id, "视频 job 回源轮询失败，保持当前态");
            return Ok(video_job_response(&id, &org, &job));
        }
    };

    use fflocore_genmedia::JobStatus as Js;
    match poll.status {
        Js::Pending => {} // 仍 pending，无需写库
        Js::Running => {
            if let Err(e) = scope.mark_generation_job_running(&id).await {
                tracing::warn!(error = %e, job = %id, "视频 job 标记 running 失败（下次轮询重试）");
            }
        }
        Js::Failed | Js::Expired => {
            if let Err(e) = scope
                .finalize_generation_job_terminal(&id, poll.status.as_str(), poll.detail.as_deref())
                .await
            {
                tracing::warn!(error = %e, job = %id, "视频 job 落终态失败（下次轮询重试）");
            }
        }
        Js::Succeeded => {
            if let Some(art) = poll.artifact {
                // F15：下载大对象前持 permit 罩住（流式 + 大小上限在 provider 内）。
                let _permit = state.data_permit().ok_or(IngressError::Overloaded)?;
                let downloaded = match video_provider
                    .download_artifact(&art.video_url, MAX_VIDEO_ARTIFACT_BYTES, cred_ref)
                    .await
                {
                    Ok(downloaded) => downloaded,
                    Err(e) if artifact_delivery_terminal(&e) => {
                        tracing::warn!(error = %e, job = %id, "视频产物下载失败，落 failed");
                        let finalized = match scope
                            .finalize_generation_job_terminal(
                                &id,
                                "failed",
                                Some(video_delivery_failure_detail(&e)),
                            )
                            .await
                        {
                            Ok(won) => won,
                            Err(finalize_err) => {
                                record_genmedia_sink_failure("write");
                                tracing::warn!(
                                    error = %finalize_err,
                                    job = %id,
                                    "视频产物下载失败后的 job 终态化失败（下次轮询重试）"
                                );
                                return Ok(video_job_response(&id, &org, &job));
                            }
                        };
                        if finalized {
                            record_video_usage(state, &org, &id, &job, family, &art.usage);
                        }
                        let refreshed = scope
                            .get_generation_job(&id)
                            .await
                            .ok()
                            .flatten()
                            .unwrap_or(job);
                        return Ok(video_job_response(&id, &org, &refreshed));
                    }
                    Err(e) => return Err(IngressError::GenMedia(e)),
                };
                let key = genmedia_artifact_key(&org, &id, 0);
                if let Err(e) = gm
                    .s3
                    .put(&key, downloaded.bytes, &downloaded.mime_type)
                    .await
                {
                    record_genmedia_sink_failure("s3_upload");
                    let finalized = match scope
                        .finalize_generation_job_terminal(&id, "failed", Some("生成产物存储失败"))
                        .await
                    {
                        Ok(won) => won,
                        Err(finalize_err) => {
                            record_genmedia_sink_failure("write");
                            // S3 已确认失败，但 PG 未能落失败终态；仍提交一次幂等 usage 事件，避免平台已付费而
                            // 租户无账可查。inference_id 是主键，后续重试不会产生重复账单。
                            record_video_usage(state, &org, &id, &job, family, &art.usage);
                            tracing::warn!(
                                error = %finalize_err,
                                job = %id,
                                "视频产物存储失败且 job 终态化失败"
                            );
                            return Err(IngressError::Internal("生成 job 状态更新失败"));
                        }
                    };
                    if finalized {
                        record_video_usage(state, &org, &id, &job, family, &art.usage);
                    }
                    tracing::warn!(error = %e, job = %id, "genmedia 视频产物落 S3 失败");
                    let refreshed = scope
                        .get_generation_job(&id)
                        .await
                        .ok()
                        .flatten()
                        .unwrap_or(job);
                    return Ok(video_job_response(&id, &org, &refreshed));
                }
                // 条件式终态化：并发轮询只有**一个** won=true → 仅它计费（防重复计费，仅成功计 D4）。
                let won = match scope
                    .finalize_generation_job_succeeded(&id, &key, art.usage.output_tokens as i64)
                    .await
                {
                    Ok(won) => won,
                    Err(e) => {
                        record_genmedia_sink_failure("write");
                        // S3 已成功但 PG 状态写失败；usage 使用 job id 幂等落账，避免平台已付费而租户不扣费。
                        record_video_usage(state, &org, &id, &job, family, &art.usage);
                        tracing::warn!(error = %e, "genmedia 视频 job 终态化失败");
                        return Err(IngressError::Internal("生成 job 状态更新失败"));
                    }
                };
                if won {
                    record_video_usage(state, &org, &id, &job, family, &art.usage);
                    // 审计（D5，org 维）：成功一条。
                    if let Some(audit) = state.audit() {
                        let ev = AuditEvent {
                            org_id: Some(org.clone()),
                            actor: format!("vkey:{}", job.virtual_key_id),
                            action: "genmedia.video.succeed".to_string(),
                            target: Some(job.model.clone()),
                            result: AuditResult::Ok,
                        };
                        if let Err(e) = audit.record(ev).await {
                            tracing::warn!(error = %e, "genmedia 视频 succeed 审计落库失败");
                        }
                    }
                }
            } else {
                // 上游报成功却无产物 = 异常 → 落 failed（不计费）。
                if let Err(e) = scope
                    .finalize_generation_job_terminal(&id, "failed", Some("上游成功但无产物"))
                    .await
                {
                    tracing::warn!(error = %e, job = %id, "视频 job 落 failed 失败（下次轮询重试）");
                }
            }
        }
    }

    // 读回最新态返回。
    let refreshed = scope
        .get_generation_job(&id)
        .await
        .ok()
        .flatten()
        .unwrap_or(job);
    Ok(video_job_response(&id, &org, &refreshed))
}
