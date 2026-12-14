//! `ingress::stream` —— 流式响应适配器链（计量 tap / idle 超时 / 内容审查 / PII restore / redact）。
//! 从 ingress.rs 按域拆出（纯移动，无逻辑变更）；经 `super` 复用 StreamMeterCtx/spawn_sink/sink gates 等共享项，
//! 构造器 pub(crate) 供 open_stream（留 ingress.rs）+ 单测调用。
use super::*;

/// 计量 tap 流适配器：透传 IR chunk 不改写，同时按 [`max_usage`] 跨块累计 usage；流**自然结束**
/// （`Poll::Ready(None)`）时若累计到 usage，则经进程级 `TaskTracker` 把 `UsageEvent` 交给 sink 落账本一次
/// （在 poll 上下文内 spawn，运行时必在）。
///
/// 为何累计而非取首块：Anthropic 流式分两次报 usage（`message_start` 仅 input、`message_delta` 才
/// 是最终 output），取首块会漏计 output → 低估花费（codex 实现复核 P1）。
///
/// 客户端中途断流 → 适配器被 drop、不触 `None` 分支 → **`Drop` 兜底结算已累计 usage**（F28，审计
/// R8：上游已真实耗费，绝不因断连漏账，见下方 `Drop` impl）；留存仍只记完整流（内容工件完整性，
/// 与计费语义有意分叉）。provider 归因：`IrStreamChunk` 不带 `served_by`（仅 `IrResponse` 有）→ 由
/// `StreamMeterCtx::provider` 在 handler 期预解析 `single_provider_for`（单 provider 模型确定性归因、
/// failover 链 `None` 宁缺勿错，与非流式同口径）。
struct MeteredStream {
    inner: IrChunkStream,
    /// 计量上下文（`None` = 未配计量；P2b.3 后 metering 可独立于限流存在）。
    ctx: Option<StreamMeterCtx>,
    /// P2b.3：限流回填上下文（`None` = 未配限流）。流尾**无条件** settle 对账（实际 − 预留
    /// 差值入桶）；早期错误/无用量结束由 guard Drop 或显式零结算释放 admission 预留。
    tpm_reservation: TpmReservationGuard,
    /// P3b.1：内容留存上下文（`None` = 未配留存）。流尾按累计 usage 落 CH 元数据一次。
    retention: Option<StreamRetentionCtx>,
    /// `(inference_id, 累计 usage)`；首个带 usage 的块起建立（流内 id 稳定）。
    acc: Option<(String, IrUsage)>,
    /// F28 断流兜底：流内累计「已观测 output 字节」（text + reasoning + tool-call arguments，同
    /// [`estimate_input_tokens`] 字节/4 口径）。上游把逐块 usage 剥到流尾（TZ），断流时 `acc` 恒 None
    /// → 用它估算 output token。**已流过 = 上游确已产出、下界方向**，不超收（D4）。
    observed_output_bytes: usize,
    /// F28 断流兜底：最近见过的 chunk id（断流时无 `acc` 取不到 id，用它作兜底账本行 inference_id；
    /// 空 = 一个块都没到 → 不落兜底账本，见 [`MeteredStream::settle_billing`]）。
    last_id: String,
    /// F28 断流兜底的**上游原始**输出字节计数（由 [`idle_guard_counting`] 在最内层累加、与本 tap 共享）。
    /// 本 tap 位于 redact tap **外层**，故自计的 `observed_output_bytes` 是脱敏**后**文本——占位符
    /// （`[REDACTED:EMAIL]` 等）会撑大短 PII、把上游没产出的 token 算进兜底账（超收）。`None`
    /// （测试直构 / 未接计数器）→ 退回自计值，与改前等价。
    raw_output_bytes: Option<Arc<std::sync::atomic::AtomicUsize>>,
    /// P3b.1：末块 finish_reason（留存记录用；流尾无则空串）。
    finish: Option<FinishReason>,
    /// P3b.2：流式 full 档内容累计（`Some` 仅当留存档位=full）；逐块拼接 text/reasoning/tool-call，
    /// 流尾组装为 `response` 入 S3。非 full 档恒 `None`（不累计、零开销）。
    content_acc: Option<StreamContentAcc>,
    /// 流中曾出现错误。错误后收到的 `None` 仍需结算已观测用量，但不能把不完整响应写入留存。
    saw_error: bool,
    /// 首字延迟打点（⑦ P1-2）：**首个内容增量**到达的时刻（判据见 [`is_first_content_delta`]）。
    /// `None` = 到流尾/断流都没有内容到达（或本流未配留存——不采就不采，不做无用工作）。
    /// 相对时刻在落留存行时才做差（基准 = `StreamRetentionCtx::started`，开流时刻）。
    first_content_at: Option<std::time::Instant>,
    recorded: bool,
}

impl MeteredStream {
    /// 已累计 usage 的**计费结算**（计量落账 + TPM 对账）——自然流尾（`Poll::Ready(None)`）与中途
    /// drop（F28，审计 R8）共用；`recorded` 置位保证幂等。留存**不在此**（内容工件只记完整流，
    /// 见 poll_next 的 None 分支）。返回 `(inference_id, usage)` 供自然流尾的留存记录复用。
    /// `disconnect_fallback`：仅 [`Drop`](MeteredStream::drop)（客户端断流）路径传 `true`——上游真实
    /// usage 从未到达时，用 input 估算 + 已观测 output 估算落一条**下界**兜底行（F28）。正常流尾
    /// （`Poll::Ready(None)`）传 `false`：无 usage 即保持「无用量=不计费」（D4，见
    /// `meter_stream_no_usage_records_nothing`）——正常跑完却无 usage 属上游异常，不臆测。
    fn settle_billing(&mut self, disconnect_fallback: bool) -> Option<(String, IrUsage)> {
        if self.recorded {
            return None;
        }
        // 优先用上游真实 usage（正常流尾累计到）；若从未到达——**断流常态**：TZ 把逐块 usage 剥到流尾，
        // 客户端在流尾前断连时 `acc` 恒 None——且已观测到内容（收到过带 id 的块），用 input 估算 + 已流过
        // output 估算构造一条**下界**兜底账本行（上游确已产出这些 token、成本真实发生，绝不因断连漏账；
        // 宁少勿多不超收，D4）。一个块都没到（`last_id` 空）→ 上游未产出、无可归因 id，不落账。
        let (inference_id, usage) = match self.acc.take() {
            Some(real) => {
                // ⑤ P0-1 测量：按槽记上游**真实**缓存构成。估算兜底那条路（下方 `None` 分支）**不记**——
                // 它把断连的 input 全额计入 `cached_tokens`（见该分支注释），进分母只会造出假命中率。
                if let Some(ctx) = self.ctx.as_ref() {
                    super::record_upstream_cache_by_slot(ctx.rotation_slot.as_deref(), &real.1);
                }
                real
            }
            None => {
                // 正常流尾（非断连）且上游从未给 usage → 「无用量=不计费」（D4，不臆测）。**决策在此终局**：
                // 置 `recorded` 防随后必然发生的 `Drop` 用断连兜底把它翻案成一条估算账——正常跑完的流不该
                // 走断连兜底（兜底只为「客户端提前断开、usage 永远等不到」而设）。
                if !disconnect_fallback {
                    self.recorded = true;
                    self.tpm_reservation.settle(0);
                    return None;
                }
                // 断连但一个块都没到：上游未产出、无可归因 id → 不落账。
                if self.last_id.is_empty() {
                    self.recorded = true;
                    self.tpm_reservation.settle(0);
                    return None;
                }
                // input 估算取 `estimate_input_tokens` 的那一份值：优先计量 ctx；**未配计量但配了限流**时退用
                // admission 预留量（`tpm_reserved`，同一函数同一值）。否则该组合下 input 恒 0 → 下方 settle
                // 会把整份预留退还 → 大提示词可靠断连逃掉 TPM 记账（codex 复核 P2）。
                let input = match (self.ctx.as_ref(), self.tpm_reservation.reserved()) {
                    (Some(c), _) => c.input_estimate,
                    (None, Some(reserved)) => reserved,
                    (None, None) => 0,
                };
                // output 取**上游原始**字节（`raw_output_bytes`，计在 redact tap 之内层）；缺失才退回本 tap
                // 自计的字节——后者是 **redact 之后**的文本，占位符（`[REDACTED:EMAIL]` 等）会撑大短 PII、
                // 把没产出的 token 算进来（codex 复核 P2）。上游产出多少与我方是否脱敏无关，raw 才是真口径。
                let observed = self
                    .raw_output_bytes
                    .as_ref()
                    .map_or(self.observed_output_bytes, |c| {
                        c.load(std::sync::atomic::Ordering::Relaxed)
                    });
                let output = (observed / 4) as u64;
                if input == 0 && output == 0 {
                    self.recorded = true;
                    self.tpm_reservation.settle(0);
                    return None;
                }
                // **全额计入 `cached_tokens`**（而非留 0）：断连时拿不到真实缓存命中构成，而 `cost()` 是
                // `input − cached − cache_write` 按 input 价、`cached` 按更便宜的 `cache_read` 价计。留 0 会把
                // 命中前缀缓存的请求按全价 input 计 → **超收**（cache_read 常为 input 的 1/10，重缓存请求可超
                // 数倍），违背本兜底自称的「宁少勿多」（D4）。全归 cached 可证不超收：真实成本
                // ≥ real_in × cache_read ≥ estimate × cache_read（estimate 是 real_in 的下界）；且模型无
                // `cache_read` 价时 `cached_rate` 自动回落 input 价，与改前等价、不额外少收（codex 复核 P1）。
                // 代价：该兜底行的 cached_tokens 列是「保守归因」而非实测命中，缓存命中率类分析需剔除断连行。
                let usage = IrUsage {
                    input_tokens: input,
                    output_tokens: output,
                    cached_tokens: input,
                    ..Default::default()
                };
                (std::mem::take(&mut self.last_id), usage)
            }
        };
        self.recorded = true;
        // 计量落账（仅当配了计量）：原 P2b.1 路径，改为 `if let Some(ctx)`（ctx 现为 Option）。
        if let Some(ctx) = self.ctx.as_mut() {
            let ev = UsageEvent {
                inference_id: inference_id.clone(), // P3b.1：留存也需 id，故 clone
                org_id: ctx.org_id.clone(),
                team_id: ctx.team_id.clone(),
                project_id: ctx.project_id.clone(),
                virtual_key_id: ctx.virtual_key_id.clone(),
                model: ctx.model.clone(),
                // served_by 归因修复：open_stream 构造 ctx 时预解析（单 provider 才 Some）
                // ——流式归因从恒 None 升级为单 provider 可归因。
                provider: ctx.provider.clone(),
                upstream_model: ctx.upstream_model.clone(),
                usage,
                billed_seconds: None,    // 流式 chat 走 token 口径（非按秒）。
                billed_characters: None, // 流式 chat 非按字符（仅 TTS 按字符）。
                // 开流时刻（ctx 构造时固化），**非此刻的流尾时刻**——见 `StreamMeterCtx::occurred_at`。
                occurred_at: ctx.occurred_at,
            };
            let sink = ctx.sink.clone();
            // F9：预留随账本写入归还（同非流式：record 完成行可见后 drop，无空窗）。
            let reservation = ctx.reservation.take();
            spawn_sink(&METERING_SINK_GATE, "metering", async move {
                sink.record(ev).await;
                drop(reservation);
            });
        }
        // P2b.3：限流 TPM 回填（仅当配了限流）——**无条件**、与上方 metering 解耦（同一 usage）。
        // F27：settle 对账（实际 − admission 预留差值入桶）。
        // billable_tokens：input_tokens 已含 cached/cache_write（TZ 归一），不双计（codex final P2）。
        let tokens = fflocore_metering::billable_tokens(&usage);
        self.tpm_reservation.settle(tokens);
        Some((inference_id, usage))
    }
}

impl Drop for MeteredStream {
    /// F28（审计 R8）：客户端中途断流（适配器被 drop、永不触 `None` 分支）→ 结算已累计 usage。
    /// 上游确已产出这些 token、成本真实发生——「读完大部分内容后故意断 TCP」曾是可重复的成本与
    /// 配额逃逸（无账本行、无 TPM 增量）。与 R7 idle 超时正交：idle 杀流注入 Err 后走 None 分支
    /// （已落账），本路径兜「客户端主动断连」。留存仍只记完整流（见 settle_billing 文档）。
    /// `spawn_sink` 内的任务注册须在 runtime 内——断连 drop 发生在连接任务上（runtime 线程），
    /// 进程关停等 runtime 外路径用 `Handle::try_current` 守卫跳过（Drop 内 panic = abort）。
    fn drop(&mut self) {
        // 断流兜底不再以 `acc.is_some()` 为门槛——`acc` 恒 None 正是断流常态（usage 只在流尾到）；
        // 能否落账、落真实还是下界估算，由 `settle_billing` 内部统一判定（`recorded` 保幂等）。
        if self.recorded {
            return;
        }
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        self.settle_billing(true);
    }
}

impl Stream for MeteredStream {
    type Item = Result<IrStreamChunk, KernelError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        // MeteredStream 各字段皆 Unpin（`Pin<Box<_>>`/普通值），可安全取 &mut。
        let this = self.get_mut();
        match this.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(item)) => {
                if item.is_err() {
                    this.saw_error = true;
                } else if let Ok(chunk) = &item {
                    // F28 断流兜底：每块更新最近非空 id + 累计已观测 output 字节（与 usage 是否到达无关；
                    // 断流时 `acc` 恒 None，靠这两者估算兜底账本行）。
                    if !chunk.id.is_empty() {
                        this.last_id = chunk.id.clone();
                    }
                    for delta in &chunk.delta {
                        this.observed_output_bytes += match delta {
                            IrDelta::Text { text } | IrDelta::Reasoning { text } => text.len(),
                            IrDelta::ReasoningSignature { signature } => signature.len(),
                            IrDelta::RedactedReasoning { data } => data.len(),
                            IrDelta::ToolCall { arguments, .. } => arguments.len(),
                        };
                    }
                    // ⑦ P1-2 首字延迟打点：只在配了留存时采（没处写就不白算）；首个内容增量到达即定，
                    // 之后不再刷新（`is_none()` 守卫）。usage-only 末块 `delta` 为空 → 不会命中。
                    if this.retention.is_some()
                        && this.first_content_at.is_none()
                        && chunk.delta.iter().any(is_first_content_delta)
                    {
                        this.first_content_at = Some(std::time::Instant::now());
                    }
                    if let Some(usage) = chunk.usage {
                        let acc = this
                            .acc
                            .get_or_insert_with(|| (chunk.id.clone(), IrUsage::default()));
                        acc.0 = chunk.id.clone();
                        acc.1 = max_usage(acc.1, usage);
                    }
                    if let Some(fr) = chunk.finish_reason {
                        this.finish = Some(fr); // P3b.1：末块 finish_reason 供留存记录
                    }
                    // P3b.2：full 档逐块累计内容（text/reasoning/tool-call），流尾组装 response 入 S3。
                    if let Some(content) = &mut this.content_acc {
                        for delta in &chunk.delta {
                            content.absorb(delta);
                        }
                    }
                }
                Poll::Ready(Some(item))
            }
            Poll::Ready(None) => {
                let saw_error = this.saw_error;
                if let Some((inference_id, usage)) = this.settle_billing(saw_error) {
                    // P3b.1：流式内容留存——**仅自然流尾**按累计 usage 落 CH 元数据一次（streaming=true、
                    // provider 同 ctx 预解析口径）。断流不落留存：留存是内容工件（回放/挖掘语料），半截
                    // 内容冒充完整响应会误导合规审阅——与计费（F28：断流也结算已耗资源）语义有意分叉。
                    // trace_id/started 已在 open_stream（span 内）捕获。
                    if !saw_error && let Some(rctx) = this.retention.take() {
                        // P3b.2 full 档：把跨块累计的内容组装为 response 入 record（sink 落 S3）。
                        // content_acc 仅 full 档建 → `map` 后 full 恒 `Some(vec)`（空流亦 `Some([])`，与
                        // 非流式 `response=Some(resp.output)` 对称）；非 full → `None`。request 在 open_stream
                        // （move 前）已 clone。
                        // F16（审计 R7）：累计器超字节上限 → 本条**降级 metadata 真实写行**（不假称 full
                        // 却只有半截内容；对齐 P3b.2「S3 未配降级」语义）+ oversize 打点。
                        let mut tier = rctx.tier;
                        let mut request = rctx.request;
                        let response = match this.content_acc.take() {
                            Some(acc) if acc.overflowed => {
                                metrics::counter!(
                                    names::SINK_FAILURES_TOTAL,
                                    names::L_SINK => "retention",
                                    names::L_REASON => "oversize"
                                )
                                .increment(1);
                                tracing::warn!(
                                    "流式 full 档内容超过字节上限，本条降级 metadata（防内存放大）"
                                );
                                tier = RetentionTier::Metadata;
                                request = None;
                                None
                            }
                            Some(acc) => Some(acc.into_response()),
                            None => None,
                        };
                        let rec = InferenceRecord {
                            inference_id,
                            trace_id: rctx.trace_id,
                            request_id: rctx.request_id,
                            org_id: rctx.org_id,
                            team_id: rctx.team_id,
                            project_id: rctx.project_id,
                            virtual_key_id: rctx.virtual_key_id,
                            model: rctx.model.clone(),
                            provider: rctx.provider,
                            finish_reason: this
                                .finish
                                .map(finish_reason_str)
                                .unwrap_or("")
                                .to_string(),
                            streaming: true,
                            usage,
                            latency_ms: Some(rctx.started.elapsed().as_millis() as u64),
                            // ⑦ P1-2：首字延迟 = 开流 → 首个内容增量。基准与 latency_ms **同一个**
                            // `rctx.started`，故两者可比（ttft ≤ latency 恒成立，除非时钟跳变）。
                            ttft_ms: this
                                .first_content_at
                                .map(|t| t.duration_since(rctx.started).as_millis() as u64),
                            route_decision: rctx.route_decision, // P3③ L3 路由决策串
                            tier,                                // P3b.2 档位（oversize 已降级）
                            ts: chrono::Utc::now(),
                            request, // full 档才 Some（open_stream move 前 clone；oversize 已剥）
                            response,
                            redacted_at_capture: rctx.redacted_at_capture, // F11：持久化真实脱敏态
                            // F9.3.2：摄入期指纹（oversize 降级 metadata 仍保留——指纹源自 request、与响应无关）。
                            prompt_fingerprint: rctx.prompt_fingerprint,
                            // 客户端会话身份（open_stream 采于入口；空串=未采到）。
                            session_id: rctx.session_id,
                            subagent: rctx.subagent,
                        };
                        let sink = rctx.sink;
                        spawn_sink(&RETENTION_SINK_GATE, "retention", async move {
                            sink.record(rec).await;
                        });
                    }
                }
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

/// 给 IR chunk 流套一层计量 / 限流回填 tap（见 [`MeteredStream`]）。计量 `meter` 与限流 `ratelimit`
/// **皆 None**（未配 / passthrough）才原样返回；任一为 `Some` 即套 tap（流尾分别落账 / 回填，同一累计 usage）。
/// 无 raw 计数器形态（`raw_output_bytes=None` → 断流兜底退回本 tap 自计字节）。**仅单测直构用**：
/// 生产路径恒经 [`meter_stream_with_raw_output`] 接最内层计数器（见其文档）。
#[cfg(test)]
pub(crate) fn meter_stream(
    stream: IrChunkStream,
    meter: Option<StreamMeterCtx>,
    ratelimit: Option<(Arc<dyn RateLimitGate>, String, u64)>,
    retention: Option<StreamRetentionCtx>,
    // F16（审计 R7）：full 档累计器字节上限（`FFLOCORE_RETENTION_STREAM_BYTE_CAP`；0 = 不设限）。
    full_capture_byte_cap: usize,
) -> IrChunkStream {
    meter_stream_with_raw_output(
        stream,
        meter,
        ratelimit,
        retention,
        full_capture_byte_cap,
        None,
    )
}

/// 同 [`meter_stream`]，另接 [`idle_guard_counting`] 在**最内层**（redact tap 之内）累加的上游原始输出
/// 字节计数——供 F28 断流兜底按**上游真实产出**估算 output，而非按脱敏后文本（占位符会撑大短 PII → 超收）。
/// 生产路径（`open_stream`）走本函数；[`meter_stream`] 保留无计数器形态供单测直构。
pub(crate) fn meter_stream_with_raw_output(
    stream: IrChunkStream,
    meter: Option<StreamMeterCtx>,
    ratelimit: Option<(Arc<dyn RateLimitGate>, String, u64)>,
    retention: Option<StreamRetentionCtx>,
    full_capture_byte_cap: usize,
    raw_output_bytes: Option<Arc<std::sync::atomic::AtomicUsize>>,
) -> IrChunkStream {
    if meter.is_none() && ratelimit.is_none() && retention.is_none() {
        return stream;
    }
    // P3b.2：full 档才累计流式内容（其余档位零开销）。
    let content_acc = retention
        .as_ref()
        .filter(|r| r.tier == RetentionTier::Full)
        .map(|_| StreamContentAcc::with_cap(full_capture_byte_cap));
    Box::pin(MeteredStream {
        inner: stream,
        ctx: meter,
        tpm_reservation: TpmReservationGuard::from_context(ratelimit),
        retention,
        acc: None,
        observed_output_bytes: 0,
        last_id: String::new(),
        raw_output_bytes,
        finish: None,
        content_acc,
        first_content_at: None,
        saw_error: false,
        recorded: false,
    })
}

/// 该流式增量是否算「首个内容」——决定首字延迟（TTFT）何时打点。
///
/// 计入：正文文本、明文推理、已脱敏推理块、工具调用（首片常只带 `name`/`id`，`arguments` 尚空）。
/// **不计入**：`ReasoningSignature`（Anthropic thinking 的 `signature_delta`，是推理块的附随签名、
/// 不是模型吐出的内容）；空载荷（`""`）也不算——按「有内容到达」打点，否则一个空串增量会把 TTFT
/// 记成首字节而非首内容。
///
/// `pub(crate)` 而非私有：判据是行为契约的一部分，单测在 `ingress::tests`（兄弟模块，取不到私有项）。
pub(crate) fn is_first_content_delta(d: &IrDelta) -> bool {
    match d {
        IrDelta::Text { text } | IrDelta::Reasoning { text } => !text.is_empty(),
        IrDelta::RedactedReasoning { data } => !data.is_empty(),
        IrDelta::ToolCall {
            id,
            name,
            arguments,
            ..
        } => {
            !arguments.is_empty()
                || name.as_deref().is_some_and(|n| !n.is_empty())
                || !id.is_empty()
        }
        IrDelta::ReasoningSignature { .. } => false,
    }
}

// ───────────────────────── 流式 idle 超时 + 并发额度随流（审计 R7/F15·F16） ─────────────────────────

/// F16：流式逐块 idle 超时 tap——`open_stream` 的 `tokio::time::timeout` 只兜**流的建立**（首响应），
/// 建流后上游 stall / 涓流（provider 侧 slowloris）曾让 worker、上游 socket、累计器存活到连接自然
/// 死亡。本适配器在**最内层**盯块间隔：连续 `idle` 内无任何块 → 注入一条脱敏 `Err`（四协议 SSE 合成器
/// 现有 `Err` 分支出 error frame，不静默断流）并终止。外层 meter tap 照常见到流尾（`Ready(None)`），
/// 已累计 usage 正常落账（上游确已产出这些 token，不少收）。
///
/// F15：同时持数据面并发 permit——**整条流的生命周期**占一个额度（tower 层 permit 随响应头释放、
/// 罩不住流式 body，故挂在流上）；本适配器 drop（自然结束 / 客户端断开 / idle 超时后被收）即归还。
struct IdleTimeoutStream {
    inner: IrChunkStream,
    /// 块间 idle 上限；[`Duration::ZERO`] = 关闭（仅持 permit、不盯钟）。
    idle: Duration,
    sleep: Pin<Box<tokio::time::Sleep>>,
    /// H-1（三方安全审计）：流式总时长 deadline（wall-clock）；`None` = 不设上限。`idle` 每来一块就重置、
    /// 抓不住「每块按时来、但永不收尾」的慢速涓流，本钟从建流起算、到点即注入脱敏 `Err` 断流，是兜底硬天花板。
    deadline: Option<Pin<Box<tokio::time::Sleep>>>,
    /// 已注入超时 `Err`：下次 poll 直接 `None` 终止（不再碰上游）。
    fired: bool,
    /// F15 并发额度（`None` = 测试直构 / 上游 handler 未启闸）；drop 即归还。
    _permit: Option<tokio::sync::OwnedSemaphorePermit>,
    /// F28 断流兜底：**上游原始**输出字节累加器（与外层 [`MeteredStream`] 共享）。本 tap 在最内层、
    /// 早于 redact tap，故此处所见即上游真实产出；`None` = 未接（测试直构）。
    raw_output_bytes: Option<Arc<std::sync::atomic::AtomicUsize>>,
}

impl Stream for IdleTimeoutStream {
    type Item = Result<IrStreamChunk, KernelError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.fired {
            return Poll::Ready(None);
        }
        // H-1：总时长 deadline 优先于读上游——到点即断，不管上游是否还在产块（idle 钟每块重置、抓不住
        // 「每块按时来、但永不收尾」的慢速涓流，本钟从建流起算兜底）。
        if let Some(dl) = this.deadline.as_mut()
            && dl.as_mut().poll(cx).is_ready()
        {
            this.fired = true;
            tracing::warn!("流式响应超总时长上限，断流");
            return Poll::Ready(Some(Err(KernelError::Inference(
                "流式响应超总时长上限（stream max duration）".to_string(),
            ))));
        }
        match this.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(item)) => {
                // 任何块（含 Err）都重置 idle 钟：钟只盯「上游还活着吗」。
                if !this.idle.is_zero() {
                    this.sleep
                        .as_mut()
                        .reset(tokio::time::Instant::now() + this.idle);
                }
                // F28：在最内层（redact 之前）累加上游**原始**输出字节，供断流兜底按真实产出估算 output。
                if let (Some(counter), Ok(chunk)) = (this.raw_output_bytes.as_ref(), &item) {
                    let n: usize = chunk
                        .delta
                        .iter()
                        .map(|d| match d {
                            IrDelta::Text { text } | IrDelta::Reasoning { text } => text.len(),
                            IrDelta::ReasoningSignature { signature } => signature.len(),
                            IrDelta::RedactedReasoning { data } => data.len(),
                            IrDelta::ToolCall { arguments, .. } => arguments.len(),
                        })
                        .sum();
                    counter.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
                }
                Poll::Ready(Some(item))
            }
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => {
                if !this.idle.is_zero() && this.sleep.as_mut().poll(cx).is_ready() {
                    this.fired = true;
                    tracing::warn!(idle_secs = this.idle.as_secs(), "流式上游 idle 超时，断流");
                    return Poll::Ready(Some(Err(KernelError::Inference(format!(
                        "流式上游连续 {}s 无数据（idle 超时）",
                        this.idle.as_secs()
                    )))));
                }
                Poll::Pending
            }
        }
    }
}

/// 给内核 IR chunk 流套 idle 超时 + 把 F15 并发 permit 挂上流（见 [`IdleTimeoutStream`]）。
/// 套在**最内层**（redact / meter / moderate / restore 之前）：idle 钟只量上游产出间隔。
/// 无 raw 计数器形态。**仅单测直构用**：生产路径恒经 [`idle_guard_counting`]（见其文档）。
#[cfg(test)]
pub(crate) fn idle_guard(
    stream: IrChunkStream,
    idle: Duration,
    max_duration: Duration,
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
) -> IrChunkStream {
    idle_guard_counting(stream, idle, max_duration, permit, None)
}

/// 同 [`idle_guard`]，另接一个**上游原始输出字节**累加器：本 tap 在最内层（早于 redact tap），故此处
/// 所见即上游真实产出，供 [`meter_stream_with_raw_output`] 的 F28 断流兜底按真实产出估算 output token
/// （按脱敏后文本会因占位符撑大短 PII 而超收）。生产路径（`open_stream`）走本函数。
pub(crate) fn idle_guard_counting(
    stream: IrChunkStream,
    idle: Duration,
    max_duration: Duration,
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
    raw_output_bytes: Option<Arc<std::sync::atomic::AtomicUsize>>,
) -> IrChunkStream {
    let sleep = Box::pin(tokio::time::sleep(idle));
    // H-1：总时长 deadline（`ZERO` = 关闭）。idle 钟每来一块就重置、抓不住慢速涓流，本钟从建流起算绝对上限。
    let deadline = (!max_duration.is_zero()).then(|| Box::pin(tokio::time::sleep(max_duration)));
    Box::pin(IdleTimeoutStream {
        inner: stream,
        idle,
        sleep,
        deadline,
        fired: false,
        _permit: permit,
        raw_output_bytes,
    })
}

/// ④.2 滑窗保留字节数：须 > 任何输出审核 denylist pattern 的最大匹配长度（denylist 皆 < 128 字符）。
const MOD_SCAN_OVERLAP: usize = 256;

/// 把扫描缓冲截到尾部 `MOD_SCAN_OVERLAP` 字节附近（char-boundary 安全），保留跨块命中所需上下文，
/// 避免对持续增长的全文反复扫（O(n²)）。仅在**未命中**后调用（已扫前缀可丢，尾部 overlap 留作下块上下文）。
fn truncate_scan_buf(buf: &mut String) {
    if buf.len() <= MOD_SCAN_OVERLAP {
        return;
    }
    let mut cut = buf.len() - MOD_SCAN_OVERLAP;
    while cut < buf.len() && !buf.is_char_boundary(cut) {
        cut += 1;
    }
    buf.drain(..cut);
}

/// ④.2 流式输出审核 tap（spec §5.4，**best-effort 杀流**）：累计响应文本/思维增量（有界滑窗），命中
/// 输出审核 denylist → 注入 `Err(KernelError::Guardrail)` + 杀后续（四协议 SSE 合成器据 `Err` 分支出
/// error frame）。**已发字节撤不回**——文档化"部分合规"。可逆还原 boundary-buffer 仍 defer（句柄直通）。
///
/// **保守过拦语义（deliberate，codex ④.2 P2 复核确认）**：命中是在**累计缓冲**上判定的，故触发命中的
/// 整块被丢弃（不转发）——若某块把正常文本 + 违规短语批在一起，该块内的正常前缀也一并被拦。这对安全
/// 审核闸是**正确的安全方向**（drop more not less）：同块前缀往往是有害内容的引子；且命中可能起始于上一块
/// 已发出的 overlap 尾巴、当前块无"干净前缀"可切。绝不**漏拦**（全缓冲含 trigger 必被扫到），唯一代价
/// 是同块 benign 文本的过拦。已**完整收到**的前序块此前已转发——故"命中块之前"的内容客户端已见。
///
/// 仅当 org 启用 `output_moderation` 时套（见 [`moderate_stream`] / `open_stream`）；未启用零开销。
struct ModeratedStream {
    inner: IrChunkStream,
    /// 待扫缓冲（尾部保留 overlap 以捕获跨块命中；见 [`truncate_scan_buf`]）。
    scan_buf: String,
    /// 命中后置位：下个 poll 直接结束（杀后续）。
    tripped: bool,
}

impl Stream for ModeratedStream {
    type Item = Result<IrStreamChunk, KernelError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.tripped {
            return Poll::Ready(None); // 已注入 error frame，杀后续。
        }
        match this.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                // 文本 / 思维 / tool-call 参数增量全入审核面（F23：参数同为模型输出，违规内容可借
                // 工具调用参数绕过文本审核——如把 payload 塞进 JSON 字符串字段）。
                for delta in &chunk.delta {
                    match delta {
                        IrDelta::Text { text } | IrDelta::Reasoning { text } => {
                            this.scan_buf.push_str(text)
                        }
                        // signature / redacted data are opaque provider carriers, not user-visible text;
                        // do not run output moderation on them.
                        IrDelta::ReasoningSignature { .. } | IrDelta::RedactedReasoning { .. } => {}
                        IrDelta::ToolCall { arguments, .. } => this.scan_buf.push_str(arguments),
                    }
                }
                if fflocore_guardrail::output_moderation_flagged(&this.scan_buf) {
                    this.tripped = true;
                    metrics::counter!(names::GUARDRAIL_BLOCKS_TOTAL, names::L_REASON => "output_moderation")
                        .increment(1);
                    // 注入 guardrail Err → 四协议 SSE 出 content_policy_violation error frame。
                    // 触发命中的整块**不转发**（保守过拦，见 struct 文档）——不在 Err 前先 yield 本块。
                    return Poll::Ready(Some(Err(KernelError::Guardrail("output_moderation"))));
                }
                truncate_scan_buf(&mut this.scan_buf);
                Poll::Ready(Some(Ok(chunk)))
            }
            // 上游 Err / 流结束 / Pending：原样透传（审核 tap 不改写正常块）。
            other => other,
        }
    }
}

/// 给 IR chunk 流套输出审核 tap（④.2）。仅在 org 启用 `output_moderation` 时调用（外层包裹 `meter_stream`
/// 结果——杀流即丢内层计量/留存 tap：计量经 `MeteredStream` 的 `Drop` 兜底仍结算已累计 usage（F28，
/// 被拦内容也已耗上游资源），留存不落（被拦内容不入留存库）。
pub(crate) fn moderate_stream(stream: IrChunkStream) -> IrChunkStream {
    Box::pin(ModeratedStream {
        inner: stream,
        scan_buf: String::new(),
        tripped: false,
    })
}

/// P3④ 流式可逆 PII 还原 tap（spec §5.3 流式对偶；boundary-buffer 见 [`fflocore_guardrail::StreamRestorer`]）：
/// 把响应流里的 surrogate 句柄 `[[PII:CAT:n]]` 还原回原文，**仅改回客户端那一份**。套在 `meter_stream`
/// （留存据此存 surrogate 态）+ `moderate_stream`（审核扫 surrogate 态）**外层**——与非流式「snapshot 后才
/// restore」定序一致。句柄可能跨 SSE 块切分，故逐通道（text / reasoning）边界缓冲、流尾 flush 残留。
/// 工具调用参数按 index 维护独立边界缓冲，安全片段增量发出，跨块句柄仅扣留到可判定时。
/// 仅 reversible 且还原表非空时套（见 [`open_stream`]），否则零开销。
struct RestoreStream {
    inner: IrChunkStream,
    restorer: fflocore_guardrail::StreamRestorer,
    /// 最近见过的 chunk id（流尾兜底 flush 的合成块复用，保持流内 id 稳定）。
    last_id: String,
    /// 已见过的 tool-call index 顺序；参数正文由 `StreamRestorer` 按 index 做边界缓冲。
    tool_calls: Vec<StreamToolCall>,
    /// 终止信号（终块 finish_reason / 上游 Err / 上游结束）已处理 → 不再缓冲、不再二次 flush。
    flushed: bool,
}

impl RestoreStream {
    fn flush_tool_calls(&mut self) -> Vec<IrDelta> {
        let tool_calls = std::mem::take(&mut self.tool_calls);
        let mut out = Vec::new();
        for tool in tool_calls {
            let arguments = self.restorer.flush_tool_arguments(tool.index);
            if arguments.is_empty() {
                continue;
            }
            out.push(IrDelta::ToolCall {
                index: tool.index,
                id: String::new(),
                name: None,
                arguments,
            });
        }
        out
    }
}

impl Stream for RestoreStream {
    type Item = Result<IrStreamChunk, KernelError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            match this.inner.as_mut().poll_next(cx) {
                Poll::Ready(Some(Ok(mut chunk))) => {
                    // flushed 后（终块已过 / 异常终止）原样透传——绝不再缓冲（句柄残留将无处可吐）。
                    // ⚠️ 与 [`RedactStream`] 的**故意不对称**：那边透传等于泄 PII，故必须丢内容通道；
                    // 这边透传的后果只是「没还原」（客户端看到 surrogate 句柄），不构成泄露。
                    // 要修的是保真度，收益小、风险在 restorer 的 flush 语义上，故本刀不动（审计 F-115 只点了
                    // 泄露侧）。若将来要修，先在 [`fflocore_guardrail::StreamRestorer`] 上钉一条
                    // 「flush 后仍可完成整句柄替换」的用例。
                    if this.flushed {
                        return Poll::Ready(Some(Ok(chunk)));
                    }
                    this.last_id = chunk.id.clone();
                    let mut new_delta = Vec::with_capacity(chunk.delta.len());
                    for delta in chunk.delta.drain(..) {
                        match delta {
                            IrDelta::Text { text } => {
                                let out = this.restorer.feed_text(&text);
                                if !out.is_empty() {
                                    new_delta.push(IrDelta::Text { text: out });
                                }
                            }
                            IrDelta::Reasoning { text } => {
                                let out = this.restorer.feed_reasoning(&text);
                                if !out.is_empty() {
                                    new_delta.push(IrDelta::Reasoning { text: out });
                                }
                            }
                            IrDelta::ReasoningSignature { signature } => {
                                new_delta.push(IrDelta::ReasoningSignature { signature });
                            }
                            IrDelta::RedactedReasoning { data } => {
                                new_delta.push(IrDelta::RedactedReasoning { data });
                            }
                            IrDelta::ToolCall {
                                index,
                                id,
                                name,
                                arguments,
                            } => {
                                let slot = match this
                                    .tool_calls
                                    .iter_mut()
                                    .find(|tool| tool.index == index)
                                {
                                    Some(slot) => slot,
                                    None => {
                                        this.tool_calls.push(StreamToolCall {
                                            index,
                                            id: String::new(),
                                            name: None,
                                            arguments: String::new(),
                                        });
                                        let Some(slot) = this.tool_calls.last_mut() else {
                                            continue;
                                        };
                                        slot
                                    }
                                };
                                if !id.is_empty() {
                                    slot.id = id.clone();
                                }
                                if name.is_some() {
                                    slot.name = name.clone();
                                }
                                let restored_arguments = if arguments.is_empty() {
                                    String::new()
                                } else {
                                    this.restorer.feed_tool_arguments(index, &arguments)
                                };
                                if !id.is_empty()
                                    || name.is_some()
                                    || !restored_arguments.is_empty()
                                {
                                    new_delta.push(IrDelta::ToolCall {
                                        index,
                                        id,
                                        name,
                                        arguments: restored_arguments,
                                    });
                                }
                            }
                        }
                    }
                    // 终块（带 finish_reason）= 不会再有文本（IR 契约：finish 仅末块）→ 此刻 flush 残留扣留
                    // 字节并入本块（排在 finish 携带块内），避免 flush 文本落到 finish 之后乱序。
                    if chunk.finish_reason.is_some() {
                        let r = this.restorer.flush_reasoning();
                        if !r.is_empty() {
                            new_delta.push(IrDelta::Reasoning { text: r });
                        }
                        let t = this.restorer.flush_text();
                        if !t.is_empty() {
                            new_delta.push(IrDelta::Text { text: t });
                        }
                        new_delta.extend(this.flush_tool_calls());
                        this.flushed = true;
                    }
                    chunk.delta = new_delta;
                    // 变空块（无增量 + 无 finish + 无 usage）= 全被扣留 → 跳过、再 poll（不发空帧）。
                    if chunk.delta.is_empty()
                        && chunk.finish_reason.is_none()
                        && chunk.usage.is_none()
                    {
                        continue;
                    }
                    return Poll::Ready(Some(Ok(chunk)));
                }
                Poll::Ready(Some(Err(e))) => {
                    // 上游/审核注入 Err（如 ④.2 杀流）→ 流终止：丢弃扣留字节（绝不在 error frame 后再吐
                    // 残留 PII），置 flushed 防 None 路径再 flush。
                    this.tool_calls.clear();
                    this.flushed = true;
                    return Poll::Ready(Some(Err(e)));
                }
                Poll::Ready(None) => {
                    // 上游自然结束但无 finish_reason 终块（异常 / 简短流）→ 兜底 flush 残留为合成块。
                    if !this.flushed {
                        this.flushed = true;
                        let r = this.restorer.flush_reasoning();
                        let t = this.restorer.flush_text();
                        let tool_deltas = this.flush_tool_calls();
                        let mut delta = Vec::new();
                        if !r.is_empty() {
                            delta.push(IrDelta::Reasoning { text: r });
                        }
                        if !t.is_empty() {
                            delta.push(IrDelta::Text { text: t });
                        }
                        delta.extend(tool_deltas);
                        if !delta.is_empty() {
                            return Poll::Ready(Some(Ok(IrStreamChunk {
                                id: this.last_id.clone(),
                                delta,
                                finish_reason: None,
                                usage: None,
                            })));
                        }
                    }
                    return Poll::Ready(None);
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

/// 给 IR chunk 流套可逆 PII 还原 tap（见 [`RestoreStream`]）。
pub(crate) fn restore_stream(
    stream: IrChunkStream,
    restorer: fflocore_guardrail::StreamRestorer,
) -> IrChunkStream {
    Box::pin(RestoreStream {
        inner: stream,
        restorer,
        last_id: String::new(),
        tool_calls: Vec::new(),
        flushed: false,
    })
}

/// F1（pilot 前复审）流式不可逆 PII 出栈 redact tap（承非流式 `chain.post` 的 redact）：text/reasoning 逐通道
/// 边界缓冲——喂入先对「已settle」前缀不可逆 redact 后发出、扣留尾部可能半个 PII 的字节待下块；**tool-call 参数**
/// 跨块 JSON 分片按 index 累计成完整 JSON、**不增量发出**，流尾解析后只擦字符串叶子再整发完整 delta（见
/// [`fflocore_guardrail::StreamRedactor::redact_tool_arguments`] + [`RedactStream::flush_tool_calls`]）——补齐
/// F1 留的 tool-call defer，与非流式 `walk::for_each_response_text` 走 `ToolCall.arguments` 语义对称。套在
/// `meter_stream` **最内层**——meter/retention 据此存脱敏内容、moderate 扫脱敏内容（对齐非流式「post redact 后
/// snapshot」）。结构镜像 [`RestoreStream`]，仅 feed/flush 改为 redact 语义。仅不可逆模式套（见 [`open_stream`]），
/// 否则零开销（tool-call 仍增量流式、不缓冲）。
struct RedactStream {
    inner: IrChunkStream,
    redactor: fflocore_guardrail::StreamRedactor,
    last_id: String,
    /// 跨块 tool-call 参数累计（按 index 聚合：首片带 id/name、后续追加 arguments）——流尾 redact 后整发。
    /// 复用 [`StreamContentAcc`] 同款 [`StreamToolCall`] 累计口径。
    tool_calls: Vec<StreamToolCall>,
    /// 上表里累计的**参数字节数**（审计 F-114 的上限判据；flush 时随表一起清零）。
    tool_call_bytes: usize,
    /// 终止信号已处理 → 不再缓冲、不再二次 flush。
    flushed: bool,
}

/// 流式 redact tap 累计 **tool-call 参数**的字节上限（审计 F-114）。
///
/// **为什么需要**：不可逆脱敏必须拿到**完整 JSON** 才能只擦字符串叶子（按片 flat-redact 会把「电话作
/// JSON 数字」擦成非法 token），所以参数只能跨块累计到终块 —— 而累计多少**由上游说了算**。恶意或失控的
/// 上游可以一直喂参数、永不给终块，把网关内存按约 **1:1**（收到的字节 ≈ 占用的字节）放大。
///
/// **取值 8 MiB**：与本仓既有的流式累计上限 `FFLOCORE_RETENTION_STREAM_BYTE_CAP` 的默认值对齐
/// （那条管留存快照累计器，同一类量级）。⚠️ **这是判断，不是测量** —— 没测过真实 tool-call 参数的分布；
/// 若哪天有正当请求撞上它，把它提升为配置项是机械改动（照 `retention_stream_byte_cap` 走一遍即可）。
///
/// **超限的动作是 fail-closed**（终止流 + 计数）：三个备选都不成 —— 丢参数继续流会**静默破坏**客户端的
/// 工具调用；原样透传是 **PII 旁路**（正是 F-115 那条）；截断后 flat-redact 等于交给客户端一段非法 JSON。
pub(crate) const TOOL_CALL_ARGS_BYTE_CAP: usize = 8 * 1024 * 1024;

/// 同一条保护的另一半：**被追踪的 tool-call index 个数**上限（审计 F-114）。
///
/// 只带 `index` 的块（无 id/name/arguments）也会建一条占位 —— 那条路径**按字节拦不住**：约 16 字节的
/// 输入就能换来约 64 字节常驻（约 64:1 放大）。真实响应不会有几百个并行 tool call，512 是宽裕上界。
pub(crate) const TOOL_CALL_INDEX_CAP: usize = 512;

impl RedactStream {
    /// 撞上限（审计 F-114）→ **终止本流**：记一次计数、清掉累计缓冲、置 `flushed`，返回该注入的错误。
    ///
    /// **清缓冲与置 `flushed` 一个都不能省**（写这条时被用例抓到过）：只 `return Err` 的话，下一轮
    /// `Poll::Ready(None)` 的兜底 flush 会把**已经攒下的那批参数**再吐出去 —— error frame 之后又冒出一大块
    /// 内容；而置了 `flushed`，[`passthrough_after_flush`] 那条 F-115 分支就接管，后续再来的内容通道
    /// 一律被丢弃。与既有「上游/审核注入 Err」分支同一纪律。
    fn abort_over_cap(&mut self, kind: &'static str, category: &'static str) -> KernelError {
        metrics::counter!(
            names::GUARDRAIL_STREAM_BUFFER_EXCEEDED_TOTAL,
            names::L_KIND => kind,
        )
        .increment(1);
        self.tool_calls.clear();
        self.tool_call_bytes = 0;
        self.flushed = true;
        KernelError::ResponseTooLarge(category)
    }

    /// 流尾把累计的 tool-call 参数 redact 后整发为完整 `IrDelta::ToolCall`（每 index 一条、按 index 升序）。
    /// 跳过纯空占位（无 id/name/arguments 的残块——上游乱序/截断会留下纯 index 占位，与
    /// [`StreamContentAcc::into_response`] 同口径过滤）。`redact_tool_arguments` 解析完整 JSON 后只擦字符串叶子
    /// （解析失败 flat 兜底），保证不漏发原始 PII 且不破坏 JSON。
    fn flush_tool_calls(&mut self) -> Vec<IrDelta> {
        let mut tcs = std::mem::take(&mut self.tool_calls);
        self.tool_call_bytes = 0; // 与表同生共死：清空即释放（F-114 的上限判据也据此复位）
        tcs.sort_by_key(|t| t.index);
        let mut out = Vec::new();
        for tc in tcs {
            if tc.id.is_empty() && tc.name.is_none() && tc.arguments.is_empty() {
                continue;
            }
            let arguments = self.redactor.redact_tool_arguments(&tc.arguments);
            out.push(IrDelta::ToolCall {
                index: tc.index,
                id: tc.id,
                name: tc.name,
                arguments,
            });
        }
        out
    }
}

impl Stream for RedactStream {
    type Item = Result<IrStreamChunk, KernelError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            match this.inner.as_mut().poll_next(cx) {
                Poll::Ready(Some(Ok(mut chunk))) => {
                    if this.flushed {
                        // 审计 F-115：终块已过（或上游已报错终止）**还收到块** ⇒ 上游协议异常。
                        // 此前这里原样透传 —— 在「不可逆脱敏」模式下，那等于把**未脱敏**的模型文本
                        // 直送客户端与 meter/retention，是一条 PII 旁路（已用反向对照坐实：旧行为下
                        // 终块后的手机号原样出现在客户端流里，而块内的那个已被脱敏）。
                        // 也不能反过来接着喂 redactor：它的两条边界缓冲在终块处已经 flush，
                        // 再喂没有定义好的语义。故**内容通道一律丢弃**（fail-closed），只放行与 PII
                        // 无关的通道（见 [`passthrough_after_flush`]），并计数留痕。
                        let before = chunk.delta.len();
                        chunk.delta.retain(passthrough_after_flush);
                        let dropped = before - chunk.delta.len();
                        if dropped > 0 {
                            metrics::counter!(names::GUARDRAIL_POST_FINISH_DROPPED_TOTAL)
                                .increment(dropped as u64);
                        }
                        // 全丢光且无其它载荷 → 不发空帧（与本函数其余分支同一口径）。
                        if chunk.delta.is_empty()
                            && chunk.finish_reason.is_none()
                            && chunk.usage.is_none()
                        {
                            continue;
                        }
                        return Poll::Ready(Some(Ok(chunk)));
                    }
                    this.last_id = chunk.id.clone();
                    let mut new_delta = Vec::with_capacity(chunk.delta.len());
                    for delta in chunk.delta.drain(..) {
                        match delta {
                            IrDelta::Text { text } => {
                                let out = this.redactor.feed_text(&text);
                                if !out.is_empty() {
                                    new_delta.push(IrDelta::Text { text: out });
                                }
                            }
                            IrDelta::Reasoning { text } => {
                                let out = this.redactor.feed_reasoning(&text);
                                if !out.is_empty() {
                                    new_delta.push(IrDelta::Reasoning { text: out });
                                }
                            }
                            IrDelta::ReasoningSignature { signature } => {
                                new_delta.push(IrDelta::ReasoningSignature { signature });
                            }
                            IrDelta::RedactedReasoning { data } => {
                                new_delta.push(IrDelta::RedactedReasoning { data });
                            }
                            // tool-call 参数跨块 JSON 分片：按 index 累计成完整 JSON、**不增量发出**（按片
                            // flat-redact 会破坏 JSON，如电话作 JSON 数字被擦成非法 token）。流尾经
                            // `flush_tool_calls` 解析→只擦字符串叶子→整发完整 redacted delta。复用
                            // `StreamContentAcc::absorb` 的累计口径（首片带 id/name、后续追加 arguments）。
                            IrDelta::ToolCall {
                                index,
                                id,
                                name,
                                arguments,
                            } => {
                                // F-114 上限①：参数累计的字节上限。**先判后加**，超了就不收这一片 ——
                                // 宁可终止也不让内存跟着上游的量走（三个备选为何都不行见常量处注释）。
                                // 两处上限都**在拿可变借用之前**判：`abort_over_cap` 要清 `tool_calls`，
                                // 与 `slot` 的可变借用在 Rust 里不能并存。
                                if this.tool_call_bytes.saturating_add(arguments.len())
                                    > TOOL_CALL_ARGS_BYTE_CAP
                                {
                                    return Poll::Ready(Some(Err(this.abort_over_cap(
                                        "tool_call_bytes",
                                        "tool_call_arguments",
                                    ))));
                                }
                                // F-114 上限②：只带 index 的块也会建占位 —— 这条路径按字节拦不住
                                // （约 16 字节输入 ≈ 64 字节常驻），故单独设 index 个数上限。
                                let is_new_index =
                                    !this.tool_calls.iter().any(|t| t.index == index);
                                if is_new_index && this.tool_calls.len() >= TOOL_CALL_INDEX_CAP {
                                    return Poll::Ready(Some(Err(this.abort_over_cap(
                                        "tool_call_indices",
                                        "tool_call_indices",
                                    ))));
                                }
                                let slot =
                                    match this.tool_calls.iter_mut().find(|t| t.index == index) {
                                        Some(s) => s,
                                        None => {
                                            this.tool_calls.push(StreamToolCall {
                                                index,
                                                id: String::new(),
                                                name: None,
                                                arguments: String::new(),
                                            });
                                            // 刚 push 必有 last；防御性兜底（审计 P1-2）——万一为空
                                            // 则跳过本畸形 delta（continue 外层 for），不 panic 整个流 worker。
                                            let Some(slot) = this.tool_calls.last_mut() else {
                                                continue;
                                            };
                                            slot
                                        }
                                    };
                                if !id.is_empty() {
                                    slot.id = id;
                                }
                                if name.is_some() {
                                    slot.name = name;
                                }
                                this.tool_call_bytes += arguments.len();
                                slot.arguments.push_str(&arguments);
                            }
                        }
                    }
                    // 终块（带 finish_reason）→ flush 残留扣留（排在 finish 携带块内、避免落到 finish 之后乱序）。
                    if chunk.finish_reason.is_some() {
                        let r = this.redactor.flush_reasoning();
                        if !r.is_empty() {
                            new_delta.push(IrDelta::Reasoning { text: r });
                        }
                        let t = this.redactor.flush_text();
                        if !t.is_empty() {
                            new_delta.push(IrDelta::Text { text: t });
                        }
                        // 累计的 tool-call 经 redact 整发（排在 text/reasoning flush 之后；四协议合成器对
                        // 一次性完整 tool-call delta 均正确出帧——spike 验证）。
                        new_delta.extend(this.flush_tool_calls());
                        this.flushed = true;
                    }
                    chunk.delta = new_delta;
                    // 变空块（全被扣留 + 无 finish + 无 usage）→ 跳过、再 poll（不发空帧）。
                    if chunk.delta.is_empty()
                        && chunk.finish_reason.is_none()
                        && chunk.usage.is_none()
                    {
                        continue;
                    }
                    return Poll::Ready(Some(Ok(chunk)));
                }
                Poll::Ready(Some(Err(e))) => {
                    // 上游/审核注入 Err → 流终止：丢弃扣留字节 + 累计的 tool-call（绝不在 error frame 后吐残留 PII），
                    // 置 flushed。
                    this.tool_calls.clear();
                    this.flushed = true;
                    return Poll::Ready(Some(Err(e)));
                }
                Poll::Ready(None) => {
                    // 上游自然结束但无 finish 终块 → 兜底 flush 残留为合成块（已 redact）。
                    if !this.flushed {
                        this.flushed = true;
                        let r = this.redactor.flush_reasoning();
                        let t = this.redactor.flush_text();
                        let tool_deltas = this.flush_tool_calls();
                        let mut delta = Vec::new();
                        if !r.is_empty() {
                            delta.push(IrDelta::Reasoning { text: r });
                        }
                        if !t.is_empty() {
                            delta.push(IrDelta::Text { text: t });
                        }
                        delta.extend(tool_deltas);
                        if !delta.is_empty() {
                            return Poll::Ready(Some(Ok(IrStreamChunk {
                                id: this.last_id.clone(),
                                delta,
                                finish_reason: None,
                                usage: None,
                            })));
                        }
                    }
                    return Poll::Ready(None);
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

/// 终块之后仍**放行**的 delta 通道：只有上游**签发的签名 / 密文**载体。
///
/// 判据 = 「该通道是否承载**模型生成的明文**」。`Text` / `Reasoning` / `ToolCall` 参数都承载明文，
/// 而 redactor 在终块处已 flush ⇒ 它们只能被丢弃（见 [`RedactStream::poll_next`] 的 F-115 分支）。
/// `ReasoningSignature` / `RedactedReasoning` 是上游给的不透明载荷：回放需要、本就不由我们改写
/// （顺带一提，`RedactedReasoning.data` 是**上游加密过的**内容，网关侧没有密钥也无从判定里面有没有
/// PII —— 那是它按设计就该原样透传的理由，不是疏漏）。
///
/// 用**白名单**而不是「排除那三种」：将来 `IrDelta` 加了新通道，默认落到「丢弃」这一侧 ——
/// 安全侧失败。这条与 `names::GUARDRAIL_POST_FINISH_DROPPED_TOTAL` 的口径必须一致。
fn passthrough_after_flush(d: &IrDelta) -> bool {
    matches!(
        d,
        IrDelta::ReasoningSignature { .. } | IrDelta::RedactedReasoning { .. }
    )
}

/// 给 IR chunk 流套不可逆 PII 出栈 redact tap（见 [`RedactStream`]）。
pub(crate) fn redact_stream(
    stream: IrChunkStream,
    redactor: fflocore_guardrail::StreamRedactor,
) -> IrChunkStream {
    Box::pin(RedactStream {
        inner: stream,
        redactor,
        last_id: String::new(),
        tool_calls: Vec::new(),
        tool_call_bytes: 0,
        flushed: false,
    })
}
