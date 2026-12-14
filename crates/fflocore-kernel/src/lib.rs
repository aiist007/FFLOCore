//! `fflocore-kernel` —— L4 可靠性内核。
//!
//! **唯一**直接依赖 TensorZero 的 crate（隔离爆炸半径：升级 / 替换 / 退 spike B 只动这一个 crate，
//! 见 docs/tech-doc.md §1.3）。对上暴露 FFLO 自有稳定契约 `trait ReliabilityKernel`，
//! 对下封装 TensorZero 不稳定的 `Client` / `ClientInferenceParams`（无 semver）。
//!
//! P1.1a：把 P0 探针的直调升格为稳定 L4 接口——`infer(KernelRequest) -> KernelOutput`
//! （非流式 + 流式）、动态凭证注入、FFLO 自有的请求/输出/错误类型、边界类型 re-export。
//! P1.1b（已应用）：生产**直依赖 `tensorzero-core`**（import 走 `tensorzero_core::client::*` /
//! `::endpoints::inference::*`），从生产依赖图剔除 client crate 连带的 `evaluations` / `tensorzero-optimizers` 旁支；
//! `tensorzero`(client, e2e_tests) 降为 dev-dep（解锁 dummy，feature 环须走 client，见 tech-doc §2.2d）。
//! git-rev pin（path→git）待网络条件允许时切，见 tech-doc §2.1。

use std::collections::HashMap;
use std::path::Path;
use std::pin::Pin;

use async_trait::async_trait;
use fflocore_ir::{IrRequest, IrResponse, IrStreamChunk};
use futures::StreamExt;
use tensorzero_core::client::{Client, ClientBuilder, ClientBuilderMode, ClientInferenceParams};
use tensorzero_core::endpoints::inference::InferenceOutput;

// IR → TensorZero 降级出栈（决策 A「kernel 收 IR」）：私有于内核，外部只见 IR 契约。
mod downgrade;
// TensorZero 响应 → IR 上栈（决策 A 响应侧对偶）：同样私有于内核，上层只见 IrResponse。
mod lift;

// ---- 边界类型 re-export ----
// 其余 crate 一律用 `fflocore_kernel::{...}` 而非直接 `use tensorzero*`（隔离爆炸半径，tech-doc §1.3）。
// P1.1b：源已切为 core-direct（`tensorzero_core::*`）；下游用 `fflocore_kernel::*` 不受影响（同一类型）。
// 决策 A 后 TZ 的请求 / 响应 / 流式类型均不出现在内核公共契约（上层请求只说 IR、非流式响应见
// `IrResponse`、流式见 `IrChunkStream`，全经 `lift` 上栈），故不 re-export；仅 `ClientSecretString`
// 作 `KernelRequest.credentials` 的元素类型保留导出。
pub use tensorzero_core::client::ClientSecretString;

/// 中立流式块流（决策 A 响应侧对偶的流式形态）：内核把 TZ chunk 流上栈为 IR chunk 流，上层不见 TZ 类型。
/// 错误已收敛为 `KernelError`（不外泄 TZ 内部错误）。
pub type IrChunkStream =
    Pin<Box<dyn futures::Stream<Item = Result<IrStreamChunk, KernelError>> + Send>>;

/// L4 路由句柄：按 TensorZero 的 model 或 function 触达对应 fallback 梯度。
///
/// L3 选「主模型 + 候选梯度」，L4 在梯度内按可靠性迭代（二者正交，见 architecture L3）。
/// 用 enum 由类型保证 model / function **恰一**（`ClientInferenceParams` 的硬约束）。
#[derive(Debug, Clone)]
pub enum Route {
    /// 直达某 model，命中其 provider routing 梯度。
    Model(String),
    /// 经 function（变体 → model）。P0 fallback 探针即走此路。
    Function(String),
}

/// L4 推理请求（FFLO 自有契约）。
///
/// 决策 A「kernel 收 IR」：内核直接吃 L1 中立 `IrRequest`，IR→TZ `Input` 的降级出栈在内核内部完成
///（见 `downgrade` 模块 / tech-doc §1.3）。是否流式由 `ir.stream` 表达，不再单列字段。
///
/// `Clone`：供网关「上游 429 跨槽重试」在首发前留底本（`infer` 按值消费本结构，失败后拿不回来）。
/// 网关**仅在确有未试过的轮换成员时才 clone**，单-key 模型（绝大多数）零开销；载荷再大也只是一次
/// memcpy（微秒级），相对一次上游推理（秒级）可忽略。
#[derive(Clone)]
pub struct KernelRequest {
    /// 路由句柄（model / function 二选一，由类型互斥保证）。
    pub route: Route,
    /// 协议中立的归一化请求（4 入口协议在 L1 边缘归一化所得）。
    pub ir: IrRequest,
    /// 动态凭证：slot → secret。L5/tenancy 解析 VirtualKey → 从 KMS 取该租户上游 key 后填；
    /// 各 provider 以 `CredentialLocation::Dynamic(slot)` 在请求时解析。
    /// P1 先支持固定 key 直通，真实租户映射留 P1.3。
    pub credentials: HashMap<String, ClientSecretString>,
    /// 成本归因维度透传（账号/应用…），供 L5 聚合。P1 仅透传、不计费。
    pub tags: HashMap<String, String>,
    /// reasoning 跨轮回传策略开关（P1.4，§2.4）：`true` 时出栈前按目标模型剥离/保留历史 reasoning；
    /// **默认 `false` = 字节级回退**（零行为变更），由 L0/L3 canary 灰度逐租户开启。
    pub strip_reasoning_history: bool,
    /// P2.3：cache_control 注入 scope。`None` = 路由目标非 anthropic 协议（指针弃置、标 lossy）。
    /// 协议知识在 L0/L3（网关解析活配置），内核保持协议盲、仅按给定 scope 展开。
    pub cache_scope: Option<CacheControlScope>,
    /// A2：discovery 驱动的 strip 决策预解析（gateway 按 overrides.toml 填入）。
    /// `Some(d)` 跳过名字模式表直接施加 `d`；`None` = 回退名字模式（legacy / 无 discovery 配置）。
    pub strip_decision: Option<fflocore_ir::reasoning::StripDecision>,
    /// 互通：客户端 `anthropic-beta` 头透传 token（网关按白名单过滤后填）。空 = 不透传。
    /// 内核按**与 cache_control 同一** anthropic 协议作用域（`cache_scope`）展开为 `ExtraHeader::ModelProvider`
    /// 条目——非 anthropic 路由（无 scope）自动不下发，failover 混协议链安全。
    pub anthropic_beta: Vec<String>,
    /// ADR 0019 D3 · L1：OpenAI `prompt_cache_key`（opt-in org 提前缀缓存命中率；网关在 ingress 填）。
    /// `None` = 不注入。内核按 `openai_cache_scope` 的 openai 协议 provider 作用域展开为
    /// `ExtraBody::ModelProvider` 形态 `/prompt_cache_key` 条目——provider-scoped，failover 至链上非
    /// openai provider 自动不应用（不把 openai 私有字段打到 anthropic 线格式上）。
    pub prompt_cache_key: Option<String>,
    /// ADR 0019 D3 · L1：`prompt_cache_key` 注入的 openai 协议作用域（路由目标 model + 其 `type="openai"`
    /// provider 名集）。复用 [`CacheControlScope`] 作通用 (model, provider 集) 视图；空/`None` = 不注入。
    pub openai_cache_scope: Option<CacheControlScope>,
    /// 虚拟别名的上游真名（网关按活配置 `upstream_model_for` 填；别名 == 上游时 `None`）。
    /// 供 thinking-strict 判据兜住**别名路由**：prod 活配置里 `claude-sonnet-5` → `deepseek-v4-flash`、
    /// `claude-fable-5` → `deepseek-v4-pro`，路由后模型名不带 deepseek 特征，名字判据看不见它们，
    /// 而上游照样要求多轮回传 reasoning_content。协议/配置知识留在网关，内核只消费给定的名字。
    pub upstream_model_hint: Option<String>,
    /// bearer 型 anthropic 上游（curated host 表，如商汤 token 计划——只认 `Authorization: Bearer`、
    /// 拒 x-api-key，而 TZ anthropic 适配写死 x-api-key）：`(provider 名, 凭证槽, env fallback 名)`
    /// 列表，网关按活配置填（`anthropic_bearer_provider_map`）。内核按 `cache_scope` 同 anthropic
    /// 作用域展开 `ExtraHeader::ModelProvider` 形态 Authorization 条目，头值取 `credentials[槽]`
    /// （本请求已轮换解析的凭证——与多 key 轮换同值同代）；槽未解析（平台 env 部署形态）时回退读
    /// env fallback 变量（与 TZ 自身 x-api-key 的 fallback 同一变量、同一值）。空 = 不注入（零行为变更）。
    pub bearer_auth_providers: Vec<(String, String, Option<String>)>,
}

/// P2.3：cache_control 注入 scope——路由目标模型 + 其 anthropic 协议 provider 名集（TZ 配置键）。
/// 展开为 TZ `ExtraBody::ModelProvider` 形态条目，TZ 端按 `(model_name, provider_name)` 精确过滤：
/// failover 至链上非 anthropic provider 时自动不应用（混协议链安全），指针绝不打到非 Anthropic 线格式上。
#[derive(Debug, Clone)]
pub struct CacheControlScope {
    /// 路由目标 model（TZ 配置键，含 `base#anthropic` 变体形态）。
    pub model_name: String,
    /// 该 model 下 anthropic 协议（`type="anthropic"`）的 provider 名集；空 = 不注入（等同无 scope）。
    pub provider_names: Vec<String>,
}

impl KernelRequest {
    /// 便捷构造：无动态凭证、无 tags、reasoning 策略关、无 cache scope（是否流式取自 `ir.stream`）。
    pub fn new(route: Route, ir: IrRequest) -> Self {
        Self {
            route,
            ir,
            credentials: HashMap::new(),
            tags: HashMap::new(),
            strip_reasoning_history: false,
            cache_scope: None,
            strip_decision: None,
            anthropic_beta: Vec::new(),
            prompt_cache_key: None,
            openai_cache_scope: None,
            upstream_model_hint: None,
            bearer_auth_providers: Vec::new(),
        }
    }
}

/// L4 推理输出：归一化响应 / 流。**决策 A 响应侧对偶**——非流式由 `lift` 上栈为中立 `IrResponse`、
/// 流式上栈为中立 `IrChunkStream`（IR chunk 流），上层只见 IR、全不触达 TZ 类型。
///
/// 两分支体量相近（`IrResponse` 栈占 ~88B、`IrChunkStream` 胖指针 16B，差值远低于 clippy
/// `large_enum_variant` 阈值），故非流式分支无需装箱。
pub enum KernelOutput {
    NonStreaming(IrResponse),
    Streaming(IrChunkStream),
}

/// 内核错误：把 TensorZero 不稳定的内部错误类型收敛于此，不外泄给上游（解耦原则，tech-doc §1.3/§4.4）。
#[derive(Debug, thiserror::Error)]
pub enum KernelError {
    #[error("构建嵌入式 TensorZero 网关失败: {0}")]
    Build(String),
    #[error("推理失败: {0}")]
    Inference(String),
    /// 上游供应商限速（ADR 0018 Layer A）：路由链上**每把** key 都因 HTTP 429 失败（TZ 已按 429 在
    /// 链上轮转，全 429 = 所有独立账号同时被限）。结构化上浮（匹配 TZ `ErrorDetails::InferenceClient`
    /// 的 `status_code==429`，**非**字符串嗅探，遵 P0.3）。入口应映射 **429 + Retry-After**——此前与
    /// 其它内核错误一并 502「上游推理暂不可用」，吞掉上游限速语义、客户端无从正确退避。
    /// `retry_after_secs`：上游若在可结构化提取处给了退避秒数则带上，否则 `None`（不臆造）。
    #[error("上游供应商限速（全链 429）")]
    UpstreamRateLimited { retry_after_secs: Option<u64> },
    /// 上游供应商账户级硬错误（余额不足 / 额度耗尽 / 欠费停用）：路由链上**每把** key 都因 HTTP 402
    /// Payment Required 失败。与 [`UpstreamRateLimited`] 同机同律——结构化上浮（匹配 TZ 叶子
    /// `status_code==402`，**非**字符串嗅探，遵 P0.3），且**全 402 才判**（混合失败回落 `Inference`→502，
    /// 不误报）。入口应映射 **402 + 可操作文案**（充值 / 换模型）——此前与其它内核错误一并 502「上游推理
    /// 暂不可用」，吞掉账户语义、客户端无从自诊（实测把「DeepSeek Insufficient Balance」误当网关/客户端
    /// bug 排查数小时）。402 是账户计费专用码、非瞬时错误，故全链 402 即确定性可操作、值得从 502 里捞出透传。
    #[error("上游供应商账户额度不足（全链 402）")]
    UpstreamAccountError,
    /// 提示词超出上游模型上下文窗口：路由链上**每把** key 都因 HTTP 400 + 上下文超长错误失败。与
    /// [`UpstreamRateLimited`]/[`UpstreamAccountError`] 同机同律——结构化取状态码 + 短语判定、**全链才判**。
    ///
    /// 入口应映射 **400 `context_length_exceeded`**——此前与其它内核错误一并 502「上游推理暂不可用」：
    /// 「这个模型装不下」是**确定性且可操作**的错误（换大窗口模型 / 压缩上下文），被抹成 502 后 SDK 当上游
    /// 故障退避重试到耗尽（每次必然再失败）、成本放大，运维还在 502 曲线上误判「上游挂了」。动机同 P0.3 把
    /// `UnknownModel` 从 502 里捞出、同 `Downgrade` 把客户端输入错误从 502 里捞出。
    #[error("提示词超出上游模型上下文窗口（全链 400）")]
    UpstreamContextOverflow,
    /// 客户端指定的模型名不存在（TZ `UnknownModel`/`ModelNotFound` 结构化上浮）。入口应映射
    /// 404 not_found——此前与其它内核错误一并 502「上游推理暂不可用」，误导运维以为上游全挂（P0.3）。
    #[error("model not found: {0}")]
    UnknownModel(String),
    #[error("IR 降级出栈失败: {0}")]
    Downgrade(String),
    /// 内容安全闸拦截（P3④.2）——**网关注入**进流式 item，内核自身不产生：流式输出审核 best-effort
    /// 杀流时把此 `Err` 注入 `IrChunkStream`，四协议 SSE 合成器据现有 `Err` 分支出 error frame。
    /// payload 仅有界 `&'static str` 类别（绝不含原文/匹配片段）。
    #[error("内容安全策略拦截: {0}")]
    Guardrail(&'static str),
    /// 响应超出**网关自身**的输出侧处理上限，遂不下发（fail-closed，审计 F-114）——同样是网关注入。
    ///
    /// 与 [`Self::Guardrail`] **刻意分开**：那条是内容安全策略的**裁决**，客户端文案也如实这么说；
    /// 这条纯粹是网关的处理边界（例如流式 PII 脱敏必须把 tool-call 参数跨块累计到终块，累计量由上游
    /// 说了算）。混用会让客户端读到「内容违规」的假消息，排障时分不清「模型说了不该说的」与
    /// 「响应太大没法安全处理」。
    ///
    /// payload 只放**有界**类别名（如 `tool_call_arguments`），绝不含原文或体积之外的细节。
    #[error("响应超出网关处理上限: {0}")]
    ResponseTooLarge(&'static str),
}

/// TZ 客户端错误 → `KernelError`：未知模型类（客户端可自纠的 4xx 语义）结构化上浮为
/// [`KernelError::UnknownModel`]，其余收敛 `Inference`（P0.3——避免字符串嗅探，TZ 钉死 rev 下
/// 直接匹配 `ErrorDetails` 变体）。
fn kernel_error_from_tz(e: tensorzero_core::client::TensorZeroError) -> KernelError {
    use tensorzero_core::client::TensorZeroError as TE;
    let inner = match &e {
        TE::Http { source, .. } | TE::Other { source } => Some(&source.0),
        _ => None,
    };
    // 叶集**只收一次**：三个链级判定（429 / 402 / 上下文溢出）与失败尝试打点共用，避免同一失败树被
    // 反复遍历、也保证打点恰好一次。
    let leaves = inner.map(collect_leaves).unwrap_or_default();
    record_failed_attempts(&leaves);
    if let Some(chain_error) = classify_chain_failure(&leaves) {
        return chain_error;
    }
    inner
        .map(tensorzero_core::error::Error::get_details)
        .and_then(classify_tz_details)
        .unwrap_or_else(|| KernelError::Inference(e.to_string()))
}

/// 流式 chunk 错误（内层 [`tensorzero_core::error::Error`]，无客户端包装）同走结构化分类
/// （PR#113 复核 #1：开流/中途两路语义一致）。
fn kernel_error_from_tz_stream(e: tensorzero_core::error::Error) -> KernelError {
    // 流中途的链级失败（429 / 402 / 上下文溢出）与开流路径同律、同一判定核。
    let leaves = collect_leaves(&e);
    record_failed_attempts(&leaves);
    if let Some(chain_error) = classify_chain_failure(&leaves) {
        return chain_error;
    }
    classify_tz_details(e.get_details()).unwrap_or_else(|| KernelError::Inference(e.to_string()))
}

/// 链级失败分类（开流 / 流中途共用）：叶集**全员**指向同一个确定性成因时才上浮，否则 `None`
/// （由调用方收敛 `Inference`→502）。三个判定互斥（同一叶集不可能既全 429 又全 402），故顺序无关。
///
/// 均放在未知模型分类**之前**：它们是链级全失败，非单点模型名错。
fn classify_chain_failure(leaves: &[Leaf]) -> Option<KernelError> {
    // ADR 0018 Layer A：上游全链 429（含多层 fallback 包装）→ 客户端 429 + Retry-After。
    if all_leaves_with_status(leaves, 429) {
        return Some(KernelError::UpstreamRateLimited {
            retry_after_secs: None,
        });
    }
    // 全链 402（账户余额不足 / 额度耗尽）→ 客户端 402 + 可操作文案。
    if all_leaves_with_status(leaves, 402) {
        return Some(KernelError::UpstreamAccountError);
    }
    // 全链 400 且**每个**叶子都自陈上下文超长 → 客户端 400 context_length_exceeded。
    if !leaves.is_empty() && leaves.iter().all(Leaf::is_context_overflow) {
        return Some(KernelError::UpstreamContextOverflow);
    }
    None
}

/// `ErrorDetails` 分类核（开流 [`kernel_error_from_tz`] 与流中途 [`kernel_error_from_tz_stream`]
/// 共用）：未知模型三形态 → `Some(UnknownModel)`，其余 `None`（由调用方收敛 `Inference`）。
/// 上游 429 在调用方经 [`is_upstream_rate_limited`] 先行拦截，不进本函数。
fn classify_tz_details(details: &tensorzero_core::error::ErrorDetails) -> Option<KernelError> {
    use tensorzero_core::error::ErrorDetails;
    match details {
        ErrorDetails::UnknownModel { name } => Some(KernelError::UnknownModel(name.clone())),
        ErrorDetails::ModelNotFound { model_name } => {
            Some(KernelError::UnknownModel(model_name.clone()))
        }
        // 嵌入网关对未知模型实际抛的是 InvalidInferenceTarget（model_table:「Model name 'x' not
        // found in model table」，2026-06-11 真机实测）；从引号提取模型名。子串匹配钉在 TZ 锁死
        // rev 上（R11 git+rev），升 rev 时由 e2e 探测兜底。
        ErrorDetails::InvalidInferenceTarget { message }
            if message.contains("not found in model table") =>
        {
            let name = message.split('\'').nth(1).unwrap_or("unknown").to_string();
            Some(KernelError::UnknownModel(name))
        }
        _ => None,
    }
}

/// 失败树里一个**真正发出过请求**的叶子 provider 错误：链级判定与失败尝试打点的最小事实单元。
#[derive(Debug, Clone, Copy)]
struct Leaf {
    /// 上游 HTTP 状态码；取不到 / 未发出 / 未识别一律 `None`（令各「全 X」判定失败 = 保守落 502）。
    status: Option<u16>,
    /// 叶子的 `message` 是否自陈「提示词超出上下文窗口」（见 [`says_context_overflow`]）。
    context_overflow_phrase: bool,
    /// 状态码为 400 时的**原因分类**（有界闭集，见 [`upstream_400_reason`]）；非 400 一律 `None`。
    ///
    /// 纯观测：只喂 `fflocore_upstream_400_reasons_total`，不参与任何链级判定、不改请求。
    reason_400: Option<&'static str>,
    /// 这一票在失败尝试指标里的 `code` 标签；`None` = 不是一次上游尝试、不计指标。
    ///
    /// **「投不投票」与「算不算一次尝试」是两件事**（codex 复审）：非 provider 错误（未知模型名 /
    /// 输入校验失败）仍要投反对票否决各「全 X」判定（保守纪律不变），但它没打到上游、不该计进
    /// `fflocore_upstream_failed_attempts_total`——否则客户端打错一个模型名就给 `code="none"` 加一次，
    /// 而 `none` 恰是运维当作「连接重置 / 网络层失败」去告警的标签。
    ///
    /// 口径 = **四个 provider 错误变体**（`InferenceClient`/`InferenceServer`/`FatalStreamError`/`Relay`）
    /// 各算一次尝试，其余（`_` 兜底）不算。刻意**不**再细分「本地失败 vs 真发出」——TZ 没有可靠的
    /// 结构判据（实测：`groq.rs:419`、`google_ai_studio_gemini.rs:1249` 对**真实上游 4xx（含 429）**
    /// 同样置 `raw_request: None`，拿它当判据会把这两家的 429 抹成 502、打坏 ADR 0018 Layer A）。
    /// 残留不精确：provider 侧的**本地**校验失败（`aws_common.rs` 缺 region、`anthropic.rs` 工具参数
    /// 非法）会被多计一次；这类失败罕见，且它的标签是具体码（如 `400`），不会像 `none` 那样被误读成
    /// 网络故障。宁可多计这一点，也不接受把真实 429 判丢。
    ///
    /// 顺带一提，`InferenceServer` 才是上游 **5xx / 404 / 529** 的落点（四家 `handle_*_error` 都把
    /// 非 4xx 归到它），漏收它等于这个指标一条 5xx 都看不到——正是它要补的盲区。
    attempt_label: Option<&'static str>,
}

/// `InferenceServer` 叶子的 code 标签。
///
/// 该变体**不带 `status_code` 字段**——TZ 把上游非 {400,401,403,429} 的响应（5xx / 404 / 529 等）
/// 全归到它并丢弃具体码。故这里既不能记 `none`（那是「请求发出但没等到状态行」= 传输层失败，
/// 混进来会让运维把上游 5xx 当成网络故障排查），也不能假装是 `500`（TZ 自己 `status_code()` 的
/// 默认值，非上游真实所回）。用一个专门的标签如实表达「上游回了错，具体码 TZ 没保留」。
const SERVER_ERROR_LABEL: &str = "server_error";

impl Leaf {
    /// 该叶子是否确定性地表示「装不下」：状态码 400 **且** `message` 自陈上下文超长。
    ///
    /// 两个条件缺一不可。只看 400 会把上游参数校验失败（实测如 `Unsupported parameter(s):
    /// context_management, output_config`）误判成上下文溢出；只看短语会被回显请求原文的上游骗到。
    /// 短语只在 `message` 里找、**不碰 `raw_response`**——见 [`says_context_overflow`]。
    fn is_context_overflow(&self) -> bool {
        self.status == Some(400) && self.context_overflow_phrase
    }
}

/// 上游是否自陈「提示词超出上下文窗口」。**只看 `message`，绝不看 `raw_response`。**
///
/// `raw_response` 会回显**客户端自己的输入**：`anthropic.rs:723` 的本地工具参数解析失败带
/// `status_code: Some(400)` 且把那串参数原样放进 `raw_response`——若也匹配它，一个参数里恰好含
/// 「prompt is too long」的畸形工具调用（agent 正在讨论这个错误、或在分析日志）就会被判成上下文
/// 溢出，让客户端去压缩上下文，而请求根本没出网关、压多少次都不会好。
///
/// `message` 没有这个问题、且不损检出（实测四家 handler：`handle_openai_error`、
/// `handle_anthropic_error`、`handle_groq_error`、`handle_google_ai_studio_error` **都把上游响应体
/// 原样放进 `message`**）；而本地失败的 `message` 是固定串（「Tool call arguments must be a JSON
/// object」「No region configured」…），从不回显客户端内容。
///
/// **短语表刻意保守、宁漏勿误**：只收各家**公开错误契约**里确定表示上下文超长的写法——OpenAI 的
/// `error.code = context_length_exceeded` 与其消息「This model's maximum context length is N tokens」，
/// Anthropic 的「prompt is too long」。OpenAI 兼容端点（含多数国产上游）复刻其错误码，故这三条覆盖面
/// 已足；**不**收 `too long` / `context` 这类宽泛子串——它们会在无关的参数校验错误里误命中，而误判的
/// 代价（把一个重试可能成功的瞬时失败判成确定性 400、客户端遂放弃重试）高于漏判（回落既有 502，行为不变）。
///
/// 扩表依据只能是**实测流量**：`fflocore_upstream_failed_attempts_total{code="400"}` 起量而本判定不
/// 触发时，去 TZ 错误日志取该上游原文，确认语义后再加。绝不据猜测添加。
fn says_context_overflow(message: &str) -> bool {
    const PHRASES: &[&str] = &[
        // OpenAI 结构化错误码，OpenAI 兼容端点广泛复刻。
        "context_length_exceeded",
        // OpenAI 错误消息原文。
        "maximum context length",
        // Anthropic Messages API 错误消息原文。
        "prompt is too long",
    ];
    let lowered = message.to_ascii_lowercase();
    PHRASES.iter().any(|p| lowered.contains(p))
}

/// 400 叶子的**原因分类**标签值（有界闭集，取值清单见
/// [`fflocore_observability::names::UPSTREAM_400_REASONS`]；两边漂移由本文件的单测钉住）。
///
/// **为什么要有它**：companion-gateway 那批想加「厂商 400 参数级降级」（见计划 §⑨：见到已知错误签名就改一次参数
/// 重试），可「白名单里放什么」必须先有证据。把本机三份日志共 281 MB（2026-08-20 → 10-02）的上游错误
/// 按签名归集后：现网 400 的 `detail` **全集只有三种、全都不含字段级信息**（通用 invalid 9,385 /
/// 内容策略 690 / 限流 180）⇒ 照原规格做等于空转。本函数先把「上游到底为什么回 400」变成有界、可告警
/// 的序列；`other` 一旦冒出可识别的字段级签名，才谈得上为那一类做参数修正重试。
///
/// **纪律**：
/// - **纯函数、只分类**：不重试、不改参数、不碰归因/计费/路由；也不影响任何链级判定（只喂指标）。
/// - **判序先窄后宽**：`invalid_generic` 的判据（`invalid`）几乎能吞掉其余各类，必须**最后**判。
/// - **绝不上报上游原文**：只回有界标签（基数 + 正文可能载有请求内容）。
/// - **扩表依据只能是实测**：`other` 起量时去 TZ 错误日志取原文，确认语义后再加一类——与
///   [`says_context_overflow`] 同一条纪律，绝不据猜测添加。
fn upstream_400_reason(message: &str) -> &'static str {
    /// 内容安全策略拒答：改参数无用，属内容面。
    const SAFETY: &[&str] = &["safety system", "content policy", "content_policy"];
    /// 上游用 400 表达限流：该退避 / 换账号，不是改参数。
    const RATE_LIMIT: &[&str] = &["rate limit has been exceeded", "rate_limit_exceeded"];
    /// thinking / reasoning effort 的互斥约束 —— 目前唯一一类**参数级可修**的。
    const THINKING: &[&str] = &["invalid thinking type"];

    let lowered = message.to_ascii_lowercase();
    let says = |ps: &[&str]| ps.iter().any(|p| lowered.contains(p));

    if says(SAFETY) {
        return "safety";
    }
    if says(RATE_LIMIT) {
        return "rate_limit";
    }
    // 复用同一条短语表：装不下与「参数错」是两回事（该换大窗口模型，不是改参数）。
    if says_context_overflow(message) {
        return "context_length";
    }
    if says(THINKING) {
        return "thinking_param";
    }
    if lowered.contains("invalid") {
        return "invalid_generic";
    }
    "other"
}

/// 叶集是否**全员**为某个 HTTP 状态码（`want`）——链级「全 429」「全 402」判定共用。
///
/// **全员才判**（codex P2 修正）——TZ 的 `underlying_status_code()` 只取**末**叶状态码，会把"前叶
/// 401/500、末叶 429"的混合失败误判为上游限速、污染 `fflocore_upstream_rate_limited_total`。改为递归
/// 收集**所有**叶子状态码、要求全员一致：混合失败回落 `Inference`→502，不误报。
///
/// **结构化判定**（匹配 status_code 字段，非字符串嗅探，遵 P0.3）；比对 `as_u16()` 避免跨 `http` 版本的
/// `StatusCode` 类型耦合。注意：TZ 自己的 `status_code()` 把 provider 全失败映 **502**（只把它**内部**的
/// `RateLimitExceeded` 映 429），故上游 provider 的 429 不会自动外露——本判定是**有意**把它捞出来透传。
///
/// **为何是「全员」而非「任一」**：混合失败（如前叶 402 欠费、末叶 500 瞬时）里，那条 500 可能重试即通——
/// 若据单个 402 就回 402「请充值」，会误导客户端放弃一次本可成功的重试。全员一致 = 整条链因同一确定性
/// 成因被拒、重试确定无用，此时透传才不误导。402 是账户计费专用状态码（DeepSeek「Insufficient Balance」
/// 实测即 402），provider 不用它表示瞬时故障，故一旦全链 402 即确定性可操作。
///
/// 「每个叶子」的口径 = 每个**真正发出过请求**的叶子：链上没配凭证的 provider 请求从未发出、**弃权**不投票
/// （见 [`collect_leaves`]）。否则一个空壳 provider 就能永久否决判定，把上游 429 打成 502。
/// 全员弃权（叶集空）→ 判定为假：一次上游都没打到，当然不是上游的问题。
fn all_leaves_with_status(leaves: &[Leaf], want: u16) -> bool {
    !leaves.is_empty() && leaves.iter().all(|l| l.status == Some(want))
}

/// 上游失败尝试打点：把叶集里每个**真正发出过请求**的叶子按状态码计数
/// （`fflocore_upstream_failed_attempts_total{code}`）。
///
/// **补的是什么盲区**：此前上游失败只有 429/402 两个专项计数，5xx / 504 / 连接失败的分布完全不可见——
/// 运维只能看到网关回客户端的 502，看不到它由什么组成。有了本指标，与既有
/// `fflocore_requests_total{protocol,outcome}`（客户端侧）对照即得「上游在怎么失败 vs 客户端最终看到了什么」。
///
/// **口径诚实性**：只计**失败**尝试。TZ 在内部吞掉「重试数次后成功」路径上的失败尝试，网关拿不到，
/// 故本指标**不是**全量 attempt 计数、不可用作错误率分母；分母请用 `fflocore_requests_total`。
///
/// **只计真的发出过请求的叶子**（[`Leaf::dispatched`]）：凭证前置失败根本没入票池；非 provider 错误
/// （未知模型名 / 输入校验失败）虽入票池否决判定，但不是一次上游尝试，不计（codex 复审）。
///
/// 每次链级失败恰好调用一次（在两个 `kernel_error_from_tz*` 入口，叶集只收一次），不重复计数。
fn record_failed_attempts(leaves: &[Leaf]) {
    for leaf in leaves.iter().filter_map(|l| l.attempt_label) {
        metrics::counter!(
            fflocore_observability::names::UPSTREAM_FAILED_ATTEMPTS_TOTAL,
            fflocore_observability::names::L_CODE => leaf,
        )
        .increment(1);
    }
    // 400 的那一层再按原因细分（同批叶子、同一条「只计真发出过请求」的纪律；`reason_400` 本就只在
    // provider 错误分支置位，故不会多收）。纯观测：不参与任何判定、不改请求。
    for reason in leaves.iter().filter_map(|l| l.reason_400) {
        metrics::counter!(
            fflocore_observability::names::UPSTREAM_400_REASONS_TOTAL,
            fflocore_observability::names::L_REASON => reason,
        )
        .increment(1);
    }
}

/// 上游状态码 → **有界**标签值。白名单外的码按类钳位（`4xx`/`5xx`/…），未识别叶子记 `none`——
/// 上游行为异常时不至于把 label 基数撑爆（Prometheus 高基数是不可逆的运维事故）。
fn upstream_code_label(status: Option<u16>) -> &'static str {
    /// 值得单独看的码：上游真实会回的那些（限速 / 鉴权 / 计费 / 超时 / 网关类）。表外一律钳到类桶。
    const KNOWN: &[(u16, &str)] = &[
        (400, "400"),
        (401, "401"),
        (402, "402"),
        (403, "403"),
        (404, "404"),
        (408, "408"),
        (409, "409"),
        (413, "413"),
        (422, "422"),
        (429, "429"),
        (500, "500"),
        (502, "502"),
        (503, "503"),
        (504, "504"),
    ];
    let Some(code) = status else { return "none" };
    if let Some((_, label)) = KNOWN.iter().find(|(known, _)| *known == code) {
        return label;
    }
    match code {
        100..=199 => "1xx",
        200..=299 => "2xx",
        300..=399 => "3xx",
        400..=499 => "4xx",
        500..=599 => "5xx",
        _ => "other",
    }
}

/// 深度遍历 TZ 失败树，把每个**真正发出过请求**的叶子 provider 错误收成 [`Leaf`]。穿透四类
/// fallback 包装（`AllRetriesFailed`/`AllVariantsFailed`/`AllCandidatesFailed`/`AllModelProvidersFailed`）；
/// 叶子取 `InferenceClient`/`FatalStreamError`/`Relay` 的结构化 `status_code` + 错误文本。
///
/// 两条收集纪律，方向相反、缺一不可：
/// - **凭证前置失败弃权**：`ApiKeyMissing`/`BadCredentialsPreInference` 请求从未发出 → **不入票池**
///   （空壳 provider 不该否决全 429/全 402 判定，详见分支内注）。
/// - **其余未识别叶子 → `status: None`**（令各「全 X」判定失败 = 保守：宁可漏判落 502，绝不误判）。
fn collect_leaves(err: &tensorzero_core::error::Error) -> Vec<Leaf> {
    let mut out = Vec::new();
    collect_leaves_into(err.get_details(), &mut out);
    out
}

fn collect_leaves_into(details: &tensorzero_core::error::ErrorDetails, out: &mut Vec<Leaf>) {
    use tensorzero_core::error::ErrorDetails;
    match details {
        ErrorDetails::AllRetriesFailed { errors } => {
            for e in errors {
                collect_leaves_into(e.get_details(), out);
            }
        }
        ErrorDetails::AllVariantsFailed { errors } => {
            for e in errors.values() {
                collect_leaves_into(e.get_details(), out);
            }
        }
        ErrorDetails::AllCandidatesFailed { candidate_errors } => {
            for e in candidate_errors.values() {
                collect_leaves_into(e.get_details(), out);
            }
        }
        ErrorDetails::AllModelProvidersFailed { provider_errors } => {
            for e in provider_errors.values() {
                collect_leaves_into(e.get_details(), out);
            }
        }
        // 带结构化 status_code 的 provider 错误（开流前 / 流中途 / relay）。
        ErrorDetails::InferenceClient {
            status_code,
            message,
            ..
        }
        | ErrorDetails::FatalStreamError {
            status_code,
            message,
            ..
        }
        | ErrorDetails::Relay {
            status_code,
            message,
            ..
        } => {
            let status = status_code.map(|s| s.as_u16());
            out.push(Leaf {
                status,
                context_overflow_phrase: says_context_overflow(message),
                // 只有 400 才归类（`then` 是惰性的：非 400 连一次小写分配都不做）。
                reason_400: (status == Some(400)).then(|| upstream_400_reason(message)),
                attempt_label: Some(upstream_code_label(status)),
            });
        }
        // 上游 5xx / 404 / 529 的落点：四家 `handle_*_error` 都把非 4xx 归到这里。**必须单列**——
        // 落进下面的 `_` 兜底就等于失败尝试指标一条 5xx 都收不到，而那正是它要补的盲区。
        // 该变体不带 status_code（TZ 丢弃了上游具体码），故只投反对票、标签用 `server_error`；
        // 也因此永远不可能满足上下文溢出判定（需 status==400），无需求短语。
        ErrorDetails::InferenceServer { .. } => out.push(Leaf {
            status: None,
            context_overflow_phrase: false,
            reason_400: None, // 不带状态码（更不会是 400）
            attempt_label: Some(SERVER_ERROR_LABEL),
        }),
        // 凭证前置失败：请求**从未发出**（TZ 在解析凭证阶段就返回，没打到上游），对「上游是否在限速 /
        // 欠费 / 装不下」零信息量 → **弃权**（不入票池），而非记 `None` 投反对票。否则链上任何一个没配凭证的
        // provider 都会**永久**否决「全 429」「全 402」判定：实测 `deepseek-v4-flash#anthropic` 链上
        // 两个空壳 provider（`deepseek-anthropic`/`nebula-anthropic` 无凭证槽）令叶集恒为
        // `[Some(429), None, None]`，Layer A 全天 0 次触发、上游 429 全被打成误导性 502，客户端拿不到
        // `Retry-After` 无法退避，`feed_adaptive` 也因此收不到 throttle 反馈（AIMD 永不降速）。
        // 弃权也意味着**不计入失败尝试指标**——请求没发出，不是一次上游尝试。
        // 仅豁免这两个**语义上确定未发出请求**的变体；其余未识别叶子仍记 `None` 否决（保守纪律不变——
        // 「发了请求但非 429」必须继续否决，那正是 codex P2 修正要防的混合失败误判）。
        ErrorDetails::ApiKeyMissing { .. } | ErrorDetails::BadCredentialsPreInference { .. } => {}
        // 其余未识别叶子：**投反对票**（`status: None` 令各「全 X」判定失败，保守落 502），但
        // **不算一次上游尝试**——`UnknownModel`/`InvalidInferenceTarget`/输入校验失败这些根本没打到上游。
        _ => out.push(Leaf {
            status: None,
            context_overflow_phrase: false,
            reason_400: None, // 非 provider 错误：不是一次上游尝试，400 归类也无从谈起
            attempt_label: None,
        }),
    }
}

/// P2.3：cache_control 指针 × 路由 scope → extra_body 合并。
///
/// - 指针空：原样返回（零行为变更）。
/// - 有 scope 且 provider 集非空：每条指针 × 每个 provider 展开一条 TZ `ExtraBody::ModelProvider`
///   线格式条目 `{"model_name","provider_name","pointer","value"}`，追加进既有 extra_body 数组
///   （与 P2.0f Raw 的无 scope 条目共存）；按**指针**计注入 counter（不随链长重复）。
/// - 无 scope / provider 集空：指针弃置 + 一条 lossy `Unsupported`（路由目标非 anthropic 协议，
///   prompt caching 语义不可达——沿袭 W2「可观测地丢」）。
fn merge_cache_entries(
    extra_body: Option<serde_json::Value>,
    pointers: Vec<(String, serde_json::Value)>,
    scope: Option<&CacheControlScope>,
    lossy: &mut Vec<fflocore_ir::LossyMark>,
) -> Option<serde_json::Value> {
    use fflocore_ir::{ExtKind, LossyReason};
    if pointers.is_empty() {
        return extra_body;
    }
    let Some(scope) = scope.filter(|s| !s.provider_names.is_empty()) else {
        lossy.push(fflocore_ir::LossyMark {
            node: ExtKind::CacheControl,
            reason: LossyReason::Unsupported,
            detail: format!(
                "cache_control 不注入：路由目标非 anthropic 协议（{} 个断点丢弃）",
                pointers.len()
            ),
        });
        return extra_body;
    };
    let mut entries = match extra_body {
        Some(serde_json::Value::Array(a)) => a,
        // lower_extensions 产出恒为数组；防御兜底不丢既有值。
        Some(other) => vec![other],
        None => Vec::new(),
    };
    for (pointer, value) in pointers {
        let site = if pointer.starts_with("/system") {
            "system"
        } else if pointer.starts_with("/tools") {
            "tools"
        } else {
            "messages"
        };
        metrics::counter!(
            fflocore_observability::names::CACHE_CONTROL_INJECTED_TOTAL,
            fflocore_observability::names::L_SITE => site,
        )
        .increment(1);
        for provider in &scope.provider_names {
            entries.push(serde_json::json!({
                "model_name": scope.model_name,
                "provider_name": provider,
                "pointer": pointer,
                "value": value,
            }));
        }
    }
    Some(serde_json::Value::Array(entries))
}

/// 仅 anthropic 协议认识的顶层参数（`context_management` / `output_config` / `inference_geo`，见 downgrade
/// `ANTHROPIC_ONLY_EXTRA_KEYS`）× 路由 scope → extra_body 合并。与 [`merge_cache_entries`] 同构。
///
/// - 参数空：原样返回（零行为变更——绝大多数请求不带这类参数）。
/// - 有 scope 且 provider 集非空：每个键 × 每个 provider 展开一条 TZ `ExtraBody::ModelProvider` 线格式
///   条目 `{"model_name","provider_name","pointer":"/<键>","value"}`，追加进既有 extra_body 数组。
///   **本修复的要害在此**：ModelProvider 形态让 TZ 端按 `(model_name, provider_name)` 精确过滤，
///   failover 到链上非 anthropic 协议 provider 时**自动不注入**（混协议链安全）；而原先的无 scope
///   `Always` 条目会打到链上任意 provider 上——OpenAI 协议上游（实测 nvidia）严校验直接
///   `400 Unsupported parameter(s): context_management, output_config`，网关泛化 502。
/// - 无 scope / provider 集空：整批弃置 + 一条 lossy `Unsupported`（路由目标非 anthropic 协议，
///   这些参数语义不可达——沿袭 W2「可观测地丢」，与 cache_control 同待遇）。
fn merge_anthropic_only_extras(
    extra_body: Option<serde_json::Value>,
    anthropic_only: Vec<(String, serde_json::Value)>,
    scope: Option<&CacheControlScope>,
    lossy: &mut Vec<fflocore_ir::LossyMark>,
) -> Option<serde_json::Value> {
    use fflocore_ir::{ExtKind, LossyReason};
    if anthropic_only.is_empty() {
        return extra_body;
    }
    let Some(scope) = scope.filter(|s| !s.provider_names.is_empty()) else {
        lossy.push(fflocore_ir::LossyMark {
            // 节点归 Raw：这些键是经 `#[serde(flatten)] extra` 落成 Raw 扩展进来的（非 CacheControl）。
            node: ExtKind::Raw,
            reason: LossyReason::Unsupported,
            detail: format!(
                "仅 anthropic 协议的顶层参数不注入：路由目标非 anthropic 协议（丢弃 {}）",
                anthropic_only
                    .iter()
                    .map(|(k, _)| k.as_str())
                    .collect::<Vec<_>>()
                    .join(" / ")
            ),
        });
        return extra_body;
    };
    let mut entries = match extra_body {
        Some(serde_json::Value::Array(a)) => a,
        // lower_extensions / 上游各 merge_* 产出恒为数组；防御兜底不丢既有值。
        Some(other) => vec![other],
        None => Vec::new(),
    };
    for (key, value) in anthropic_only {
        // 键来自受控名单（当下无 `~` / `/`），仍走与降级层同一套 RFC 6901 转义：名单日后加键即安全。
        let pointer = format!("/{}", downgrade::json_pointer_escape(&key));
        for provider in &scope.provider_names {
            entries.push(serde_json::json!({
                "model_name": scope.model_name,
                "provider_name": provider,
                "pointer": pointer,
                "value": value,
            }));
        }
    }
    Some(serde_json::Value::Array(entries))
}

/// 仅 OpenAI 协议认识的顶层参数（`store` / `parallel_tool_calls`，见 downgrade
/// `OPENAI_ONLY_EXTRA_KEYS`）× openai 路由 scope → extra_body 合并。[`merge_anthropic_only_extras`]
/// 的**镜像**（#481 同族缺口的 Responses 入口侧收口）、与 [`merge_cache_entries`] 同构。
///
/// - 参数空：原样返回（零行为变更——不带这类参数的请求零开销）。
/// - 有 scope 且 provider 集非空：每个键 × 每个 openai 协议 provider 展开一条 TZ
///   `ExtraBody::ModelProvider` 线格式条目——failover 到链上 anthropic 协议 provider 时 TZ 自动
///   不注入（anthropic 上游不识这些键，注入即严校验 400；混协议链安全）。
/// - 无 scope / provider 集空：整批弃置 + 一条 lossy `Unsupported`（路由目标无 openai 协议
///   provider，这些参数语义不可达——沿袭 W2「可观测地丢」）。
fn merge_openai_only_extras(
    extra_body: Option<serde_json::Value>,
    openai_only: Vec<(String, serde_json::Value)>,
    scope: Option<&CacheControlScope>,
    lossy: &mut Vec<fflocore_ir::LossyMark>,
) -> Option<serde_json::Value> {
    use fflocore_ir::{ExtKind, LossyReason};
    if openai_only.is_empty() {
        return extra_body;
    }
    let Some(scope) = scope.filter(|s| !s.provider_names.is_empty()) else {
        lossy.push(fflocore_ir::LossyMark {
            // 节点归 Raw：这些键是经 `#[serde(flatten)] extra` 落成 Raw 扩展进来的（与 anthropic 镜像同款）。
            node: ExtKind::Raw,
            reason: LossyReason::Unsupported,
            detail: format!(
                "仅 OpenAI 协议的顶层参数不注入：路由目标无 openai 协议 provider（丢弃 {}）",
                openai_only
                    .iter()
                    .map(|(k, _)| k.as_str())
                    .collect::<Vec<_>>()
                    .join(" / ")
            ),
        });
        return extra_body;
    };
    let mut entries = match extra_body {
        Some(serde_json::Value::Array(a)) => a,
        // lower_extensions / 上游各 merge_* 产出恒为数组；防御兜底不丢既有值。
        Some(other) => vec![other],
        None => Vec::new(),
    };
    for (key, value) in openai_only {
        // 键来自受控名单（当下无 `~` / `/`），仍走与降级层同一套 RFC 6901 转义：名单日后加键即安全。
        let pointer = format!("/{}", downgrade::json_pointer_escape(&key));
        for provider in &scope.provider_names {
            entries.push(serde_json::json!({
                "model_name": scope.model_name,
                "provider_name": provider,
                "pointer": pointer,
                "value": value,
            }));
        }
    }
    Some(serde_json::Value::Array(entries))
}

/// ADR 0019 D3 · L1：把 OpenAI `prompt_cache_key`（opt-in org）按 openai 协议作用域展开为 TZ
/// `ExtraBody::ModelProvider` 形态条目 `{"model_name","provider_name","pointer":"/prompt_cache_key","value"}`，
/// 追加进既有 extra_body 数组。TZ 端按 `(model_name, provider_name)` 精确过滤：failover 至链上非 openai
/// provider 自动不应用（不把 openai 私有字段打到 anthropic 等线格式上，混协议链安全，同 cache_control 思路）。
///
/// `key=None` / 无 scope / provider 集空 → 原样返回（零行为变更）。每请求注入计一次指标（不随 provider 链长重复）。
fn merge_prompt_cache_key(
    extra_body: Option<serde_json::Value>,
    key: Option<String>,
    scope: Option<&CacheControlScope>,
) -> Option<serde_json::Value> {
    let (Some(key), Some(scope)) = (key, scope.filter(|s| !s.provider_names.is_empty())) else {
        return extra_body;
    };
    let mut entries = match extra_body {
        Some(serde_json::Value::Array(a)) => a,
        // merge_cache_entries / lower_extensions 产出恒为数组；防御兜底不丢既有值。
        Some(other) => vec![other],
        None => Vec::new(),
    };
    metrics::counter!(fflocore_observability::names::PROMPT_CACHE_KEY_INJECTED_TOTAL).increment(1);
    for provider in &scope.provider_names {
        entries.push(serde_json::json!({
            "model_name": scope.model_name,
            "provider_name": provider,
            "pointer": "/prompt_cache_key",
            "value": key,
        }));
    }
    Some(serde_json::Value::Array(entries))
}

/// Anthropic 协议不变式：`tool_choice` = required/specific 与 thinking **不可共存**（Anthropic 官方规范
/// 如此；DeepSeek 等 anthropic 兼容端点同样执行，实测回 400 `The tool_choice parameter does not support
/// being set to required or object in thinking mode`）。
///
/// 坑在于**部分上游默认开 thinking**（实测 deepseek-v4-flash：不带 `thinking` 字段的响应里照样有
/// thinking 块）——客户端只是强制指定了工具、压根没提 thinking，也会撞上，整请求 400 → 网关转 502。
///
/// 故：强制指定工具、且客户端**没有**显式要 thinking 时，按 anthropic 作用域显式下发
/// `thinking:{"type":"disabled"}`，把这条不变式挑明。客户端两样都不损失——它要的是强制工具，
/// thinking 是上游默认而非它所求（实测：显式关 thinking 后强制指定工具即 200）。
/// TZ 的 `AnthropicThinkingConfig` 只有 `enabled`/`adaptive`、无 disabled 变体，故走 extra_body 注入。
///
/// 客户端**显式**要了 thinking（给了 thinking_budget / reasoning_effort，或原生 Anthropic `thinking` 配置）
/// 时不注入：那是两条都明确的真冲突，不替客户端拍板（上游按协议拒，语义正确）。非 anthropic 路由无
/// scope → 原样返回（零行为变更）。
fn merge_thinking_disabled(
    extra_body: Option<serde_json::Value>,
    disable: bool,
    scope: Option<&CacheControlScope>,
) -> Option<serde_json::Value> {
    let (true, Some(scope)) = (disable, scope.filter(|s| !s.provider_names.is_empty())) else {
        return extra_body;
    };
    let mut entries = match extra_body {
        Some(serde_json::Value::Array(a)) => a,
        // 上游各 merge_* 产出恒为数组；防御兜底不丢既有值。
        Some(other) => vec![other],
        None => Vec::new(),
    };
    // codex 复核 P2①：客户端还能经 **OpenAI 面的顶层未建模字段**透传 `thinking`（`#[serde(flatten)]
    // extra` → P2.0f Raw → `/thinking` extra_body 条目），这条路绕过了上面按出栈参数做的判定。
    // TZ 按数组序逐条 write（后者覆写前者），我们的条目在后 ⇒ 会**静默盖掉客户端显式要的 thinking**
    // ——正是本函数声明「不替客户端拍板」要避免的事。故：已有任何条目指向 `/thinking` 就整个让路，
    // 把冲突留给上游按协议裁决。
    if entries
        .iter()
        .any(|e| e.get("pointer").and_then(serde_json::Value::as_str) == Some("/thinking"))
    {
        tracing::debug!(
            model = %scope.model_name,
            "extra_body 已有 /thinking 条目（客户端显式指定）：不注入 disabled，冲突留给上游裁决"
        );
        return Some(serde_json::Value::Array(entries));
    }
    tracing::debug!(
        model = %scope.model_name,
        "tool_choice 强制指定工具且未要 thinking：按 anthropic 作用域下发 thinking=disabled（协议不变式）"
    );
    for provider in &scope.provider_names {
        entries.push(serde_json::json!({
            "model_name": scope.model_name,
            "provider_name": provider,
            "pointer": "/thinking",
            "value": { "type": "disabled" },
        }));
    }
    Some(serde_json::Value::Array(entries))
}

/// 互通：`anthropic-beta` 透传 token × anthropic 协议作用域 → TZ `ExtraHeader::ModelProvider` 线格式数组
/// `[{"model_name","provider_name","name":"anthropic-beta","value"}]`（infer 边界反序列化进
/// `UnfilteredInferenceExtraHeaders`）。与 cache_control 共用 [`CacheControlScope`]：同一 anthropic
/// provider 集，failover 回落非 anthropic provider 时 TZ 端按 `(model,provider)` 过滤自动不带 beta 头。
///
/// 空 token / 无 scope（路由目标非 anthropic 协议）→ `None`（零行为变更）。多个 beta 逗号合并为单值。
fn build_beta_extra_headers(
    beta: &[String],
    scope: Option<&CacheControlScope>,
) -> Option<serde_json::Value> {
    if beta.is_empty() {
        return None;
    }
    let scope = scope.filter(|s| !s.provider_names.is_empty())?;
    let value = beta.join(",");
    let entries: Vec<serde_json::Value> = scope
        .provider_names
        .iter()
        .map(|provider| {
            serde_json::json!({
                "model_name": scope.model_name,
                "provider_name": provider,
                "name": "anthropic-beta",
                "value": value,
            })
        })
        .collect();
    Some(serde_json::Value::Array(entries))
}

/// bearer 型 anthropic 上游的 `Authorization` 头注入（curated host 表命中，如商汤 token 计划）：
/// TZ anthropic 适配写死 `x-api-key`（钉死 rev anthropic.rs:300/407），此类上游只认
/// `Authorization: Bearer` → 按 (model, provider) 定向追加 `ExtraHeader::ModelProvider` 条目
/// （与 beta 头同通道；failover 至链上非命中 provider 时 TZ 端按名过滤自动不带）。
/// 头值 = `credentials[槽]`——本请求已轮换解析的凭证，与多 key 轮换同值同代。
///
/// 约束与保守面：
/// - 双保险：条目只发给 `scope.provider_names`（活配置 anthropic 协议集）里的 provider——bearer 表与
///   scope 同源解析本应一致，错配时宁缺（回落 x-api-key 行为、上游 401 可观测）勿滥（把头打错 provider）。
/// - 槽未解析（org 无此凭证 / 平台 env 部署形态）→ 回退读 env fallback 变量（与 TZ 自身 x-api-key 的
///   fallback 同一变量同一值，codex P1）；env 也无 → 跳过不注入（维持现状、上游 401 可观测）。
/// - ⚠️ 凭证红线例外点：此处 expose 明文**仅**为填 `ClientInferenceParams.extra_headers`——与
///   `credentials` map 本身同信任域（都只进 TZ 出站层），绝不落日志/不出内核边界。
fn merge_bearer_auth_headers(
    existing: Option<serde_json::Value>,
    bearer_providers: &[(String, String, Option<String>)],
    scope: Option<&CacheControlScope>,
    credentials: &HashMap<String, ClientSecretString>,
) -> Option<serde_json::Value> {
    use secrecy::ExposeSecret;
    let scope = match scope {
        Some(s) if !bearer_providers.is_empty() => s,
        _ => return existing,
    };
    let mut entries = match existing {
        Some(serde_json::Value::Array(a)) => a,
        Some(v) => vec![v],
        None => Vec::new(),
    };
    for (provider, slot, env_fallback) in bearer_providers {
        if !scope.provider_names.iter().any(|p| p == provider) {
            continue;
        }
        let value = match credentials.get(slot) {
            Some(secret) => format!("Bearer {}", secret.0.expose_secret()),
            None => match env_fallback
                .as_deref()
                .and_then(|var| std::env::var(var).ok())
                .filter(|v| !v.is_empty())
            {
                Some(v) => format!("Bearer {v}"),
                None => continue,
            },
        };
        entries.push(serde_json::json!({
            "model_name": scope.model_name,
            "provider_name": provider,
            "name": "authorization",
            "value": value,
        }));
    }
    if entries.is_empty() {
        None
    } else {
        Some(serde_json::Value::Array(entries))
    }
}

/// 发射 provider 特性 lossy 出栈观测（§2.5 / 承 P3a）。基数纪律：label 仅有界 `node`/`reason`，无 trace/租户维。
fn emit_lossy(marks: &[fflocore_ir::LossyMark]) {
    use fflocore_observability::names;
    for m in marks {
        tracing::warn!(
            node = m.node.as_str(),
            reason = m.reason.as_str(),
            detail = %m.detail,
            "provider 特性有损出栈"
        );
        metrics::counter!(
            names::LOSSY_EXTENSIONS_TOTAL,
            names::L_NODE => m.node.as_str(),
            names::L_REASON => m.reason.as_str(),
        )
        .increment(1);
    }
}

/// FFLO 自有的 L4 契约：上层只依赖此 trait，与 TensorZero 升级（无 semver）解耦。
///
/// `#[async_trait]` 使其 dyn-兼容——上层可持 `Arc<dyn ReliabilityKernel>`，便于测试 mock 与退路
///（spike B：Docker sidecar + HTTP 包裹同样可实现本 trait）。
#[async_trait]
pub trait ReliabilityKernel: Send + Sync {
    /// 喂中立 `IrRequest` + 动态凭证 + routing，拿回归一化响应 / 流。
    /// **IR→TZ 降级出栈 + fallback / retry / 退避全在内核内部完成**，上层只说 IR、无需感知 TensorZero。
    async fn infer(&self, req: KernelRequest) -> Result<KernelOutput, KernelError>;
}

/// L4 可靠性内核句柄：进程内嵌入的 TensorZero `EmbeddedGateway`（零外部 infra）。
pub struct TensorZeroKernel {
    client: Client,
}

impl TensorZeroKernel {
    /// 以「进程内嵌入」模式构建内核。
    ///
    /// 与 P0 spike A 同构（逐字取自 `third_party/tensorzero/.../inference_demo` example）：
    /// 不绑 HTTP 监听端口；observability/存储全关（ClickHouse/Postgres/Valkey 传 `None`）；
    /// `verify_credentials = false` 表示构建期不校验上游凭证（不触网，凭证按请求注入）。
    ///
    /// ⚠️ 运行期约束：TensorZero 内核内部使用 `block_in_place`，**必须**跑在多线程 tokio runtime
    ///（`tensorzero-core/src/utils/gateway.rs`）。生产入口 `#[tokio::main]` 默认即 multi-thread 满足；
    /// 测试需显式 `#[tokio::test(flavor = "multi_thread")]`。
    ///
    /// ⚠️ 已知局限（审计 MED #7 · 请求期 provider SSRF）：出站到 `api_base` 的 reqwest 客户端由 TensorZero
    /// 内部 `TensorzeroHttpClient` 经私有 `build_client`（tensorzero-http）构建——**跟随 HTTP 重定向、每请求重新
    /// 解析 DNS、且无 `redirect(none())`**；TZ 未暴露重定向策略或底层 reqwest 客户端的覆盖入口（`with_http_client`
    /// 只接受 TZ 自建的 client 类型，其内部 reqwest 仍由该私有 `build_client` 造）。故经 admin 写时
    /// `validate_probe_target` 校验过的公网 host 若**事后** 302→`169.254.169.254`/RFC1918 或 DNS-rebind，仍可能在
    /// 请求期带租户凭证打到内网。**代码层无法在不 fork TZ 的前提下关闭**——缓解须在网络层（egress 策略禁出站到
    /// 云元数据/私网段，见 `docs/deployment.md` §6）或推动 TZ 上游暴露 redirect 策略。注：发现子系统探针已自行
    /// `redirect::Policy::none()`（discovery `prober.rs`），但本热推理路径不经探针。
    pub async fn embedded(config_file: &Path) -> Result<Self, KernelError> {
        let client = ClientBuilder::new(ClientBuilderMode::EmbeddedGateway {
            config_file: Some(config_file.to_path_buf()),
            clickhouse_url: None,
            postgres_config: None,
            valkey_url: None,
            timeout: None,
            verify_credentials: false,
            allow_batch_writes: false,
        })
        .build()
        .await
        .map_err(|e| KernelError::Build(e.to_string()))?;

        Ok(Self { client })
    }
}

#[async_trait]
impl ReliabilityKernel for TensorZeroKernel {
    async fn infer(&self, req: KernelRequest) -> Result<KernelOutput, KernelError> {
        let KernelRequest {
            route,
            mut ir,
            credentials,
            tags,
            strip_reasoning_history,
            cache_scope,
            strip_decision,
            anthropic_beta,
            prompt_cache_key,
            openai_cache_scope,
            upstream_model_hint,
            bearer_auth_providers,
        } = req;

        // 路由句柄 → ClientInferenceParams 的 function_name / model_name（恰一非空）。
        let (function_name, model_name) = match route {
            Route::Function(f) => (Some(f), None),
            Route::Model(m) => (None, Some(m)),
        };

        // P1.4：出栈前按目标模型施加 reasoning 跨轮回传策略（§2.4）。开关默认关 = 字节级回退；
        // 被剥离的历史 reasoning 标 redacted，downgrade 跳过不回传（堵 #27946）。
        // A2：discovery 驱动时 pre_resolved=Some(d) 跳过名字模式表；None = 回退名字模式（legacy）。
        // 名字模式表的别名兜底（与下方 thinking-strict 判据对称）：discovery 覆写（按别名键）优先；
        // 无覆写时，别名路由改按**上游真名**查表——`resolve_strip` 的语义是「接收回传的目标模型」，
        // 别名只是本地叫法（活配置 claude-sonnet-5 → deepseek-v4-flash，按别名查会落 claude 规则、
        // 把 chat 线无签名的明文 CoT 反向剥净）。上游名缺省（别名 == 上游）时行为与此前逐字节一致。
        let strip_decision = strip_decision.or_else(|| {
            upstream_model_hint
                .as_deref()
                .map(fflocore_ir::reasoning::resolve_strip)
        });
        fflocore_ir::reasoning::strip_history_with_override(
            &mut ir,
            strip_reasoning_history,
            strip_decision,
        );
        // 缺口⑤归一化：thinking-strict 上游（deepseek `#anthropic` 原生路 / DeepSeek V4 chat 路）
        // 拒收「历史里没有 thinking / reasoning」的形态，在 strip 之后补占位 + 归一 origin
        //（剥离后再补，保证最终态结构合法；非命中模型零开销 no-op）。
        // 判据先看路由后模型名，miss 再看上游真名——兜住 `claude-sonnet-5 → deepseek-v4-flash` 这类别名。
        if let Some(m) = &model_name {
            fflocore_ir::reasoning::ensure_tool_call_thinking(
                &mut ir,
                m,
                upstream_model_hint.as_deref(),
            );
        }

        // IR 降级出栈：决策 A 规定降级只在内核内部发生（fflocore-ir 不碰 TensorZero）。
        let downgrade::TzCall {
            input,
            params,
            dynamic_tool_params,
            output_schema,
            extra_body,
            cache_pointers,
            anthropic_only_extras,
            openai_only_extras,
            mut lossy,
            disable_thinking_for_forced_tool,
            stream,
        } = downgrade::ir_to_tz(ir)?;

        // P2.3：cache_control 指针按路由 scope 定去留——anthropic 协议路由展开为 ModelProvider
        // 形态 extra_body 条目（TZ 端按 model+provider 过滤，failover 混协议链安全）；无 scope
        // 标 lossy `Unsupported`（保留「可观测地丢」语义，与注入计数互为镜像）。
        let extra_body =
            merge_cache_entries(extra_body, cache_pointers, cache_scope.as_ref(), &mut lossy);

        // 同款「按路由 scope 定去留」：客户端（claude CLI）带的 `context_management` / `output_config` / `inference_geo`
        // 只有 anthropic 协议上游认——命中 anthropic scope 才展开 ModelProvider 条目（failover 到链上
        // OpenAI 协议 provider 时 TZ 自动不注入），否则弃置 + lossy `Unsupported`。原先它们走 Raw 的无
        // scope `Always` 条目被注入任意 provider，把 nvidia 等严校验上游打成 400 → 网关 502（实测 600+ 次）。
        let extra_body = merge_anthropic_only_extras(
            extra_body,
            anthropic_only_extras,
            cache_scope.as_ref(),
            &mut lossy,
        );

        // 镜像：客户端（codex CLI，Responses 线恒带）的 `store` 只有 OpenAI 协议上游认——命中
        // openai scope 才展开 ModelProvider 条目（failover 到链上 anthropic 协议 provider 时 TZ
        // 自动不注入），否则弃置 + lossy `Unsupported`。原先它走 Raw 的无 scope `Always` 条目注入
        // 任意 provider，严校验上游 400 → 网关 502（#481 同族，Responses 入口侧收口；红相探针
        // 2026-08-10 实测 nvidia 502）。`parallel_tool_calls` 不在此列——它走 TZ 原生
        // DynamicToolParams（downgrade 侧，provider 中立不吃 scope）。
        let extra_body = merge_openai_only_extras(
            extra_body,
            openai_only_extras,
            openai_cache_scope.as_ref(),
            &mut lossy,
        );

        // ADR 0019 D3 · L1：OpenAI `prompt_cache_key` 注入（opt-in org）→ openai 协议作用域展开
        // `ExtraBody::ModelProvider` 形态 `/prompt_cache_key` 条目（provider-scoped，failover 混协议链安全；
        // 非 openai 路由无 scope → 原样返回零行为变更）。
        let extra_body =
            merge_prompt_cache_key(extra_body, prompt_cache_key, openai_cache_scope.as_ref());

        // Anthropic 协议不变式：强制指定工具与 thinking 不共存。客户端没要 thinking 却强制指定工具时，
        // 按 anthropic 作用域显式关 thinking——否则默认开 thinking 的上游（deepseek-v4-flash）直接 400。
        let extra_body = merge_thinking_disabled(
            extra_body,
            disable_thinking_for_forced_tool,
            cache_scope.as_ref(),
        );

        // 互通：`anthropic-beta` 透传 → 与 cache_control 同一 anthropic 协议作用域展开 ExtraHeader 条目
        //（非 anthropic 路由无 scope → None，零行为变更）。
        let extra_headers = build_beta_extra_headers(&anthropic_beta, cache_scope.as_ref());

        // bearer 型 anthropic 上游：同通道追加 `authorization: Bearer <本请求凭证>` 条目（TZ 适配的
        // x-api-key 照发、此类上游忽略之）。非命中（列表空/无 scope）→ 原样透传，零行为变更。
        let extra_headers = merge_bearer_auth_headers(
            extra_headers,
            &bearer_auth_providers,
            cache_scope.as_ref(),
            &credentials,
        );

        // P3⑤：provider 特性有损出栈在 inference span 内发 warn + counter（承 P3a，自动关联 trace）。
        emit_lossy(&lossy);

        let out = self
            .client
            .inference(ClientInferenceParams {
                function_name,
                model_name,
                input,
                params,
                output_schema,
                // 工具参数在此边界由 JSON 线格式反序列化进字段（其类型未经 core 公开 re-export，见 downgrade 模块）。
                dynamic_tool_params: match dynamic_tool_params {
                    Some(v) => serde_json::from_value(v)
                        .map_err(|e| KernelError::Downgrade(format!("工具参数出栈失败: {e}")))?,
                    None => Default::default(),
                },
                // ◆ 动态凭证注入 = 与多租户最契合点（tech-doc §2.3）。
                credentials,
                // tags 透传成本归因维度，供 L5 聚合。
                tags,
                // provider 专有 extra-body 透传（P2.0f）：JSON 线格式反序列化进 UnfilteredInferenceExtraBody。
                extra_body: match extra_body {
                    Some(v) => serde_json::from_value(v)
                        .map_err(|e| KernelError::Downgrade(format!("extra_body 出栈失败: {e}")))?,
                    None => Default::default(),
                },
                // 互通：`anthropic-beta` 透传 → UnfilteredInferenceExtraHeaders（同 extra_body 在此边界反序列化）。
                extra_headers: match extra_headers {
                    Some(v) => serde_json::from_value(v).map_err(|e| {
                        KernelError::Downgrade(format!("extra_headers 出栈失败: {e}"))
                    })?,
                    None => Default::default(),
                },
                stream: Some(stream),
                // 推理 token 明细：TZ 的归一 `Usage` **只有** input/output/cache/cost，不单列 reasoning
                // （见 `lift::lift_usage`）。打开本开关后 TZ 在响应/末块附 `raw_usage`——各 provider
                // **已解析**的 usage JSON（不是整个响应串），我们从中取 OpenAI 系的
                // `completion_tokens_details.reasoning_tokens` 补进 IR。
                // 成本：仅多带一个小 JSON 对象，不改上游请求、不影响计费口径
                //（OpenAI 语义下 completion_tokens 本就含 reasoning，output_tokens 取的正是它）。
                include_raw_usage: true,
                // 上游自称的模型名（见 `lift::vendor_model_from_raw`）：开此开关后 TZ 在响应里附
                // `raw_response`——**各 provider 的原始响应体字符串**（比 raw_usage 大得多，成对的
                // 请求体量级）。我们只从里面取一个 `model` 字段，用来发现「中转站静默换模型」。
                //
                // 成本（诚实记账，未经测量）：每次模型推理多一次响应体字符串的搬运，出栈侧多一次
                // 「单字段结构体」反序列化扫描（不是建整棵 Value 树，见 lift 的注释）。相对一次真实
                // 上游推理属小量，但它是**每请求常付**的——若将来测量显示可观，第一优先的收窄手段是
                // 本开关改由 `KernelRequest` 按需置位（默认关），届时 lift 侧无需改动（`None` 即现状）。
                include_raw_response: true,
                ..Default::default()
            })
            .await
            .map_err(kernel_error_from_tz)?; // fallback/retry/退避全在 TensorZero 内部完成

        match out {
            // 上栈为中立 IrResponse（决策 A：上层不感知 TZ 响应类型，见 `lift`）。
            InferenceOutput::NonStreaming(r) => {
                Ok(KernelOutput::NonStreaming(lift::lift_response(r)))
            }
            // 流式同样上栈：逐块 TZ chunk → IR chunk，TZ 错误收敛为 KernelError。
            InferenceOutput::Streaming(s) => {
                // 流式工具调用按上游稳定 `id` 赋「输出序位」index（OpenAI tool_calls[].index 等需要）。
                // 跨块状态只此一处持有（工具序位 + reasoning signature/redacted 语义）。
                let ir_stream = s
                    .scan(
                        (
                            lift::ToolCallIndexer::default(),
                            lift::ThoughtChunkIndexer::default(),
                        ),
                        |(tool_indexer, thought_indexer), res| {
                            let mapped = res
                                .map(|chunk| {
                                    tool_indexer.stamp(lift::lift_chunk(chunk, thought_indexer))
                                })
                                // 与开流路径同走结构化映射（PR#113 复核 #1）：中途 TZ 错误也按
                                // ErrorDetails 变体分类，不再一律折叠 Inference。
                                .map_err(kernel_error_from_tz_stream);
                            futures::future::ready(Some(mapped))
                        },
                    )
                    .boxed();
                Ok(KernelOutput::Streaming(ir_stream))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    //! 移植并升级自 `spike-p0-embed/src/main.rs`（P0 已实测通过）：经**封装后的 L4 trait `infer`**
    //! 证明「嵌入内核 + fallback 梯度」在无网络、无 key 下离线触发（非流式 + 流式两侧）。
    //! dummy provider 由 dev-dependency 的 `tensorzero` `e2e_tests` feature 解锁（生产 lib 不含）。
    use super::*;
    use fflocore_ir::{IrContentPart, IrInputItem, Role};

    fn fallback_cfg() -> &'static Path {
        // fallback.toml: model `chain` routing=["bad","good"]，bad=dummy(error) 必失败、good=dummy 成功。
        Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/fallback.toml"
        ))
    }

    /// 最小 IR：单条 user 文本 "ping"（等价于旧探针直喂的 OpenAI 兼容 Input，经内核降级出栈）。
    fn ping_ir() -> IrRequest {
        IrRequest {
            input: vec![IrInputItem::Message {
                role: Role::User,
                content: vec![IrContentPart::Text {
                    text: "ping".into(),
                }],
            }],
            ..Default::default()
        }
    }

    // ───────────────────── P2.3：merge_cache_entries（scope 展开） ─────────────────────

    #[test]
    fn cache_entries_scoped_and_accepted_by_tz() {
        use serde_json::json;
        let scope = CacheControlScope {
            model_name: "mimo-v2.5#anthropic".into(),
            provider_names: vec!["mimo-anthropic".into()],
        };
        let mut lossy = Vec::new();
        let merged = merge_cache_entries(
            // 与 P2.0f Raw 的无 scope 条目共存。
            Some(json!([{"pointer": "/chat_template_kwargs", "value": {"thinking": false}}])),
            vec![
                (
                    "/system/0/cache_control".to_string(),
                    json!({"type": "ephemeral"}),
                ),
                (
                    "/messages/3/content/2/cache_control".to_string(),
                    json!({"type": "ephemeral", "ttl": "1h"}),
                ),
            ],
            Some(&scope),
            &mut lossy,
        )
        .expect("有指针必有 extra_body");
        assert_eq!(
            merged,
            json!([
                {"pointer": "/chat_template_kwargs", "value": {"thinking": false}},
                {"model_name": "mimo-v2.5#anthropic", "provider_name": "mimo-anthropic",
                 "pointer": "/system/0/cache_control", "value": {"type": "ephemeral"}},
                {"model_name": "mimo-v2.5#anthropic", "provider_name": "mimo-anthropic",
                 "pointer": "/messages/3/content/2/cache_control",
                 "value": {"type": "ephemeral", "ttl": "1h"}},
            ]),
            "ModelProvider 形态条目追加在 Raw 条目之后"
        );
        assert!(lossy.is_empty(), "scope 命中 → 不丢不标");
        // 关键硬证：该线格式须被 TZ `UnfilteredInferenceExtraBody` 接受且按 ModelProvider 解析
        //（infer 边界 from_value 不失败 ⇒ TZ 端 (model, provider) 过滤生效，failover 混协议链安全）。
        let parsed: tensorzero_core::inference::types::extra_body::UnfilteredInferenceExtraBody =
            serde_json::from_value(merged).expect("TZ 应接受 ModelProvider 形态 extra_body");
        assert_eq!(parsed.as_slice().len(), 3);
        assert!(
            matches!(
                &parsed.as_slice()[1],
                tensorzero_core::inference::types::extra_body::DynamicExtraBody::ModelProvider {
                    model_name, provider_name: Some(p), ..
                } if model_name == "mimo-v2.5#anthropic" && p == "mimo-anthropic"
            ),
            "须解析为 ModelProvider 变体（而非 Always——否则失去 provider 过滤、混协议链不安全）"
        );
    }

    #[test]
    fn cache_entries_multi_provider_fanout() {
        use serde_json::json;
        let scope = CacheControlScope {
            model_name: "m#anthropic".into(),
            provider_names: vec!["p1".into(), "p2".into()],
        };
        let mut lossy = Vec::new();
        let merged = merge_cache_entries(
            None,
            vec![(
                "/system/0/cache_control".to_string(),
                json!({"type": "ephemeral"}),
            )],
            Some(&scope),
            &mut lossy,
        )
        .expect("展开");
        let arr = merged.as_array().expect("数组");
        assert_eq!(arr.len(), 2, "每 provider 一条（TZ 端按命中者应用）");
        assert_eq!(arr[0]["provider_name"], "p1");
        assert_eq!(arr[1]["provider_name"], "p2");
    }

    // ─────────────── ADR 0019 D3 L1：merge_prompt_cache_key（openai scope 展开） ───────────────

    #[test]
    fn prompt_cache_key_scoped_and_accepted_by_tz() {
        use serde_json::json;
        let scope = CacheControlScope {
            model_name: "mimo-v2.5".into(),
            provider_names: vec!["mimo".into(), "mimo2".into()],
        };
        // 与既有 extra_body（如 cache_control ModelProvider 条目）共存：openai key 追加在后。
        let prior = json!([{"model_name":"x","provider_name":"y",
            "pointer":"/system/0/cache_control","value":{"type":"ephemeral"}}]);
        let merged = merge_prompt_cache_key(Some(prior), Some("FFLO".into()), Some(&scope))
            .expect("有 key + scope → 必有 extra_body");
        let arr = merged.as_array().expect("数组");
        assert_eq!(
            arr.len(),
            3,
            "原 1 条 + 每 openai provider 一条 /prompt_cache_key"
        );
        assert_eq!(arr[1]["pointer"], "/prompt_cache_key");
        assert_eq!(arr[1]["value"], "FFLO");
        assert_eq!(arr[1]["provider_name"], "mimo");
        assert_eq!(arr[2]["provider_name"], "mimo2");
        // 硬证：该线格式被 TZ 接受且解析为 ModelProvider（provider-scoped，failover 混协议链安全——
        // openai 私有字段绝不打到 anthropic 等线格式上）。
        let parsed: tensorzero_core::inference::types::extra_body::UnfilteredInferenceExtraBody =
            serde_json::from_value(merged).expect("TZ 应接受 ModelProvider 形态 extra_body");
        assert!(
            matches!(
                &parsed.as_slice()[1],
                tensorzero_core::inference::types::extra_body::DynamicExtraBody::ModelProvider {
                    model_name, provider_name: Some(p), ..
                } if model_name == "mimo-v2.5" && p == "mimo"
            ),
            "prompt_cache_key 须 ModelProvider-scoped（而非 Always）"
        );
    }

    // ────────── Anthropic 协议不变式：强制指定工具 ⇒ 关 thinking（merge_thinking_disabled） ──────────

    #[test]
    fn thinking_disabled_scoped_and_accepted_by_tz() {
        use serde_json::json;
        let scope = CacheControlScope {
            model_name: "deepseek-v4-flash#anthropic".into(),
            provider_names: vec!["deepseek-anthropic".into(), "nebula-anthropic".into()],
        };
        // 与既有 extra_body 条目共存：/thinking 追加在后。
        let prior = json!([{"model_name":"x","provider_name":"y",
            "pointer":"/system/0/cache_control","value":{"type":"ephemeral"}}]);
        let merged = merge_thinking_disabled(Some(prior), true, Some(&scope))
            .expect("强制指定工具 + anthropic scope → 必有 extra_body");
        let arr = merged.as_array().expect("数组");
        assert_eq!(
            arr.len(),
            3,
            "原 1 条 + 每 anthropic provider 一条 /thinking"
        );
        assert_eq!(arr[1]["pointer"], "/thinking");
        assert_eq!(
            arr[1]["value"],
            json!({"type": "disabled"}),
            "线格式须是 Anthropic 官方的 thinking 关闭形态"
        );
        assert_eq!(arr[1]["provider_name"], "deepseek-anthropic");
        assert_eq!(arr[2]["provider_name"], "nebula-anthropic");
        // 硬证：TZ 接受该线格式且解析为 ModelProvider——failover 回落非 anthropic provider 时自动
        // 不下发（不把 anthropic 私有字段打到 openai 线格式上，混协议链安全）。
        let parsed: tensorzero_core::inference::types::extra_body::UnfilteredInferenceExtraBody =
            serde_json::from_value(merged).expect("TZ 应接受 ModelProvider 形态 extra_body");
        assert!(
            matches!(
                &parsed.as_slice()[1],
                tensorzero_core::inference::types::extra_body::DynamicExtraBody::ModelProvider {
                    model_name, provider_name: Some(p), ..
                } if model_name == "deepseek-v4-flash#anthropic" && p == "deepseek-anthropic"
            ),
            "thinking=disabled 须 ModelProvider-scoped（而非 Always）"
        );
    }

    #[test]
    fn thinking_disabled_yields_to_explicit_client_thinking() {
        use serde_json::json;
        // codex 复核 P2①：客户端经 OpenAI 面顶层未建模字段透传 thinking → P2.0f Raw 的 /thinking
        // 条目。TZ 按数组序覆写，我们若追加就会静默盖掉它 —— 必须整个让路。
        let scope = CacheControlScope {
            model_name: "m".into(),
            provider_names: vec!["p".into()],
        };
        let prior =
            json!([{"pointer": "/thinking", "value": {"type": "enabled", "budget_tokens": 4096}}]);
        let merged =
            merge_thinking_disabled(Some(prior.clone()), true, Some(&scope)).expect("有值");
        assert_eq!(
            merged, prior,
            "已有 /thinking → 原样返回，绝不追加 disabled"
        );
        // 其它指针不受影响，照常注入（别把让路做成一刀切）。
        let other = json!([{"pointer": "/chat_template_kwargs", "value": {"thinking": false}}]);
        let merged = merge_thinking_disabled(Some(other), true, Some(&scope)).expect("有值");
        let arr = merged.as_array().expect("数组");
        assert_eq!(arr.len(), 2, "非 /thinking 的既有条目不挡注入");
        assert_eq!(arr[1]["pointer"], "/thinking");
    }

    #[test]
    fn thinking_disabled_noop_when_not_forced_or_unscoped() {
        let scope = CacheControlScope {
            model_name: "m".into(),
            provider_names: vec!["p".into()],
        };
        // 没强制指定工具 → 绝不碰上游 thinking（零行为变更，别误伤正常的 thinking 请求）。
        assert!(merge_thinking_disabled(None, false, Some(&scope)).is_none());
        // 非 anthropic 路由（无 scope / provider 集空）→ 原样返回：anthropic 私有字段不外流。
        assert!(merge_thinking_disabled(None, true, None).is_none());
        let empty = CacheControlScope {
            model_name: "m".into(),
            provider_names: vec![],
        };
        assert!(merge_thinking_disabled(None, true, Some(&empty)).is_none());
    }

    #[test]
    fn prompt_cache_key_noop_when_absent_or_unscoped() {
        use serde_json::json;
        let scope = CacheControlScope {
            model_name: "m".into(),
            provider_names: vec!["p".into()],
        };
        // key=None → 原样返回（零行为变更）。
        assert_eq!(
            merge_prompt_cache_key(Some(json!([{"a":1}])), None, Some(&scope)),
            Some(json!([{"a":1}])),
            "无 key → 不注入、原样返回"
        );
        // 无 openai scope（非 openai 路由）→ 不注入。
        assert_eq!(
            merge_prompt_cache_key(None, Some("FFLO".into()), None),
            None,
            "无 openai scope → 不注入"
        );
        // 空 provider 集 → 不注入。
        let empty = CacheControlScope {
            model_name: "m".into(),
            provider_names: vec![],
        };
        assert!(merge_prompt_cache_key(None, Some("FFLO".into()), Some(&empty)).is_none());
    }

    #[test]
    fn cache_entries_without_scope_marks_unsupported_and_keeps_extra_body() {
        use fflocore_ir::{ExtKind, LossyReason};
        use serde_json::json;
        let mut lossy = Vec::new();
        let raw = json!([{"pointer": "/k", "value": 1}]);
        let merged = merge_cache_entries(
            Some(raw.clone()),
            vec![(
                "/system/0/cache_control".to_string(),
                json!({"type": "ephemeral"}),
            )],
            None,
            &mut lossy,
        );
        assert_eq!(
            merged,
            Some(raw),
            "无 scope：指针弃置、既有 extra_body 原样"
        );
        assert_eq!(lossy.len(), 1);
        assert_eq!(lossy[0].node, ExtKind::CacheControl);
        assert_eq!(
            lossy[0].reason,
            LossyReason::Unsupported,
            "沿袭 W2 可观测地丢"
        );

        // provider 集空 = 等同无 scope（防御）。
        let mut lossy2 = Vec::new();
        let empty_scope = CacheControlScope {
            model_name: "m".into(),
            provider_names: vec![],
        };
        let merged2 = merge_cache_entries(
            None,
            vec![(
                "/tools/0/cache_control".to_string(),
                json!({"type": "ephemeral"}),
            )],
            Some(&empty_scope),
            &mut lossy2,
        );
        assert!(merged2.is_none());
        assert_eq!(lossy2.len(), 1);
    }

    #[test]
    fn no_cache_pointers_is_zero_change() {
        let mut lossy = Vec::new();
        assert!(merge_cache_entries(None, vec![], None, &mut lossy).is_none());
        assert!(lossy.is_empty(), "无指针 → 零行为变更");
    }

    // ────── 仅 anthropic 协议的顶层参数按路由 scope 定去留（merge_anthropic_only_extras） ──────

    #[test]
    fn anthropic_only_extras_scoped_and_accepted_by_tz() {
        use serde_json::json;
        let scope = CacheControlScope {
            model_name: "claude-sonnet-5#anthropic".into(),
            provider_names: vec!["claude-anthropic".into(), "nebula-anthropic".into()],
        };
        let mut lossy = Vec::new();
        let merged = merge_anthropic_only_extras(
            None,
            vec![(
                "context_management".to_string(),
                json!({"edits": [{"type": "clear_tool_uses_20250919"}]}),
            )],
            Some(&scope),
            &mut lossy,
        )
        .expect("有参数 + anthropic scope → 必有 extra_body");
        assert_eq!(
            merged,
            json!([
                {"model_name": "claude-sonnet-5#anthropic", "provider_name": "claude-anthropic",
                 "pointer": "/context_management",
                 "value": {"edits": [{"type": "clear_tool_uses_20250919"}]}},
                {"model_name": "claude-sonnet-5#anthropic", "provider_name": "nebula-anthropic",
                 "pointer": "/context_management",
                 "value": {"edits": [{"type": "clear_tool_uses_20250919"}]}},
            ]),
            "每 anthropic provider 一条 ModelProvider 形态 /context_management（键 → 指针）"
        );
        assert!(lossy.is_empty(), "scope 命中 → 不丢不标");
        // 关键硬证：TZ 接受该线格式且解析为 **ModelProvider**——本修复要害正在于此，failover 回落链上
        // 非 anthropic provider 时自动不注入；若退化成 Always 就又会把 nvidia 打成 400 → 502。
        let parsed: tensorzero_core::inference::types::extra_body::UnfilteredInferenceExtraBody =
            serde_json::from_value(merged).expect("TZ 应接受 ModelProvider 形态 extra_body");
        assert_eq!(parsed.as_slice().len(), 2);
        assert!(
            matches!(
                &parsed.as_slice()[0],
                tensorzero_core::inference::types::extra_body::DynamicExtraBody::ModelProvider {
                    model_name, provider_name: Some(p), pointer, ..
                } if model_name == "claude-sonnet-5#anthropic"
                    && p == "claude-anthropic"
                    && pointer == "/context_management"
            ),
            "须解析为 ModelProvider 变体（而非 Always——否则失去 provider 过滤、OpenAI 协议上游 400）"
        );
    }

    #[test]
    fn anthropic_only_extras_dropped_without_scope() {
        use fflocore_ir::{ExtKind, LossyReason};
        use serde_json::json;
        let mut lossy = Vec::new();
        // 既有的良性 Raw Always 条目原样保留，anthropic 专属键整批弃置。
        let raw = json!([{"pointer": "/chat_template_kwargs", "value": {"thinking": false}}]);
        let merged = merge_anthropic_only_extras(
            Some(raw.clone()),
            vec![
                ("context_management".to_string(), json!({"edits": []})),
                ("output_config".to_string(), json!({"effort": "low"})),
            ],
            None,
            &mut lossy,
        );
        assert_eq!(
            merged,
            Some(raw),
            "非 anthropic 路由：参数弃置、既有 extra_body 原样"
        );
        // 有牙的断言：键**根本不出现在**出栈线格式里（不是只数条数）——这正是上游 400 的字面来源。
        let wire = serde_json::to_string(&merged).expect("序列化");
        assert!(
            !wire.contains("context_management") && !wire.contains("output_config"),
            "两个键都不许出现在 extra_body 线格式里: {wire}"
        );
        assert_eq!(lossy.len(), 1, "整批一条 lossy（不按键刷屏）");
        assert_eq!(
            lossy[0].node,
            ExtKind::Raw,
            "经 flatten extra 进来的 → 归 Raw 节点"
        );
        assert_eq!(
            lossy[0].reason,
            LossyReason::Unsupported,
            "沿袭 W2 可观测地丢"
        );
        assert!(
            lossy[0].detail.contains("context_management")
                && lossy[0].detail.contains("output_config"),
            "detail 须指名丢了哪些键（排障靠它）: {}",
            lossy[0].detail
        );

        // provider 集空 = 等同无 scope（防御，与 merge_cache_entries 同）。
        let mut lossy2 = Vec::new();
        let empty_scope = CacheControlScope {
            model_name: "m".into(),
            provider_names: vec![],
        };
        assert!(
            merge_anthropic_only_extras(
                None,
                vec![("output_config".to_string(), json!({"effort": "low"}))],
                Some(&empty_scope),
                &mut lossy2,
            )
            .is_none()
        );
        assert_eq!(lossy2.len(), 1);
    }

    #[test]
    fn unlisted_raw_keys_keep_unscoped_always_path() {
        use serde_json::json;
        use tensorzero_core::inference::types::extra_body::DynamicExtraBody;
        // 不误伤：不在名单里的未建模键（`foo`）在**两种 scope 下**都仍是原来的无 scope Always 条目。
        let foo = json!({"pointer": "/foo", "value": {"bar": 1}});
        let scope = CacheControlScope {
            model_name: "claude-sonnet-5#anthropic".into(),
            provider_names: vec!["claude-anthropic".into()],
        };

        // ① 有 anthropic scope：foo 原封不动在前，anthropic 专属条目追加在后。
        let mut lossy = Vec::new();
        let merged = merge_anthropic_only_extras(
            Some(json!([foo])),
            vec![("context_management".to_string(), json!({"edits": []}))],
            Some(&scope),
            &mut lossy,
        )
        .expect("有 scope → 有值");
        let arr = merged.as_array().expect("数组").clone();
        assert_eq!(arr.len(), 2, "原 1 条 + 每 anthropic provider 一条");
        assert_eq!(
            arr[0], foo,
            "foo 条目一字未改（不加 model_name/provider_name）"
        );
        let parsed: tensorzero_core::inference::types::extra_body::UnfilteredInferenceExtraBody =
            serde_json::from_value(merged).expect("TZ 应接受该 extra_body");
        assert!(
            matches!(
                &parsed.as_slice()[0],
                DynamicExtraBody::Always { pointer, .. } if pointer == "/foo"
            ),
            "foo 须仍解析为 Always（走原路径、行为不变）"
        );
        assert!(
            matches!(
                &parsed.as_slice()[1],
                DynamicExtraBody::ModelProvider { pointer, .. } if pointer == "/context_management"
            ),
            "只有名单内的键改走 ModelProvider"
        );
        assert!(lossy.is_empty());

        // ② 无 scope：foo 依旧原样（弃置只针对名单内的键，不牵连别的 Raw 条目）。
        let mut lossy2 = Vec::new();
        let merged2 = merge_anthropic_only_extras(
            Some(json!([foo])),
            vec![("context_management".to_string(), json!({"edits": []}))],
            None,
            &mut lossy2,
        );
        assert_eq!(merged2, Some(json!([foo])), "foo 原样透传，行为不变");
        assert_eq!(lossy2.len(), 1, "只为名单内的键记 lossy");

        // ③ 无名单内的键 = 零行为变更（绝大多数请求走这条）。
        let mut lossy3 = Vec::new();
        assert_eq!(
            merge_anthropic_only_extras(Some(json!([foo])), vec![], None, &mut lossy3),
            Some(json!([foo]))
        );
        assert!(merge_anthropic_only_extras(None, vec![], None, &mut lossy3).is_none());
        assert!(lossy3.is_empty(), "无参数 → 零行为变更、不记 lossy");
    }

    /// 端到端接线：`ir_to_tz`（分流）→ `merge_anthropic_only_extras`（定去留）两段合起来跑。
    ///
    /// 两个独立复审都点到同一处：此前只测了两段各自的行为，**没测组合**——接线接错（如 `infer` 忘了
    /// 传 `anthropic_only_extras`）时单测仍全绿，只有编译级覆盖。本测试钉死这两段**组合后**的最终线格式（注意：仍不覆盖 `infer` 生产调用点本身——调用点被删或误传空表时本测试照样绿，那一层靠人工核验）。
    #[test]
    fn anthropic_only_extras_end_to_end_from_ir_to_wire() {
        use serde_json::json;
        let make_ir = || fflocore_ir::IrRequest {
            extensions: vec![fflocore_ir::IrExtNode {
                kind: fflocore_ir::ExtKind::Raw,
                payload: json!({
                    "context_management": {"edits": []},
                    "inference_geo": "us",
                    "chat_template_kwargs": {"thinking": false}
                }),
            }],
            ..Default::default()
        };
        let scope = CacheControlScope {
            model_name: "deepseek-v4-flash#anthropic".into(),
            provider_names: vec!["sensenova-anthropic".into()],
        };

        // ① anthropic 路由：两个专属键 → ModelProvider（只发 anthropic provider）；
        //    名单外的 nvidia NIM 专用 `chat_template_kwargs` 仍走无 scope Always（不误伤）。
        let tz = downgrade::ir_to_tz(make_ir()).expect("降级");
        let mut lossy = Vec::new();
        let wire = merge_anthropic_only_extras(
            tz.extra_body,
            tz.anthropic_only_extras,
            Some(&scope),
            &mut lossy,
        )
        .expect("必有 extra_body");
        assert_eq!(
            wire,
            json!([
                {"pointer": "/chat_template_kwargs", "value": {"thinking": false}},
                {"model_name": "deepseek-v4-flash#anthropic", "provider_name": "sensenova-anthropic",
                 "pointer": "/context_management", "value": {"edits": []}},
                {"model_name": "deepseek-v4-flash#anthropic", "provider_name": "sensenova-anthropic",
                 "pointer": "/inference_geo", "value": "us"},
            ]),
            "整条链最终线格式：名单内 provider-scoped、名单外保持 Always"
        );
        assert!(lossy.is_empty(), "anthropic 路由无损");

        // ② 非 anthropic 路由：两个专属键整体不出现在线上（正是上游 400 的字面来源），
        //    名单外的键照常透传，且丢弃可观测。
        let tz2 = downgrade::ir_to_tz(make_ir()).expect("降级");
        let mut lossy2 = Vec::new();
        let wire2 = merge_anthropic_only_extras(
            tz2.extra_body,
            tz2.anthropic_only_extras,
            None,
            &mut lossy2,
        )
        .expect("名单外的键仍在");
        let s = wire2.to_string();
        assert!(
            !s.contains("context_management") && !s.contains("inference_geo"),
            "非 anthropic 路由绝不注入专属键（否则 OpenAI 协议上游 400 → 网关 502）：{s}"
        );
        assert!(s.contains("chat_template_kwargs"), "名单外的键不受牵连");
        assert_eq!(lossy2.len(), 1, "整批弃置记一条 lossy");
        assert_eq!(lossy2[0].node, fflocore_ir::ExtKind::Raw);
        assert_eq!(lossy2[0].reason, fflocore_ir::LossyReason::Unsupported);
    }

    #[test]
    fn anthropic_thinking_mode_end_to_end_from_ir_to_wire() {
        let ir = fflocore_ir::IrRequest {
            extensions: vec![fflocore_ir::IrExtNode {
                kind: fflocore_ir::ExtKind::ThinkingBudget,
                payload: serde_json::json!({"type": "adaptive", "budget_tokens": null}),
            }],
            ..Default::default()
        };
        let scope = CacheControlScope {
            model_name: "claude-sonnet#anthropic".into(),
            provider_names: vec!["claude".into()],
        };
        let tz = downgrade::ir_to_tz(ir).expect("降级");
        let mut lossy = Vec::new();
        let wire = merge_anthropic_only_extras(
            tz.extra_body,
            tz.anthropic_only_extras,
            Some(&scope),
            &mut lossy,
        )
        .expect("adaptive thinking 应有 provider-scoped extra-body");
        assert_eq!(
            wire,
            serde_json::json!([{
                "model_name": "claude-sonnet#anthropic",
                "provider_name": "claude",
                "pointer": "/thinking",
                "value": {"type": "adaptive"}
            }])
        );
        assert!(lossy.is_empty());
    }

    // ────── 仅 OpenAI 协议的顶层参数按路由 scope 定去留（merge_openai_only_extras，anthropic 镜像） ──────

    #[test]
    fn openai_only_extras_scoped_and_accepted_by_tz() {
        use serde_json::json;
        let scope = CacheControlScope {
            model_name: "glm-5.2".into(),
            provider_names: vec!["zhipu-openai".into(), "nvidia-openai".into()],
        };
        let mut lossy = Vec::new();
        let merged = merge_openai_only_extras(
            None,
            vec![("store".to_string(), json!(false))],
            Some(&scope),
            &mut lossy,
        )
        .expect("有参数 + openai scope → 必有 extra_body");
        assert_eq!(
            merged,
            json!([
                {"model_name": "glm-5.2", "provider_name": "zhipu-openai",
                 "pointer": "/store", "value": false},
                {"model_name": "glm-5.2", "provider_name": "nvidia-openai",
                 "pointer": "/store", "value": false},
            ]),
            "每 openai provider 一条 ModelProvider 形态 /store（键 → 指针）"
        );
        assert!(lossy.is_empty(), "scope 命中 → 不丢不标");
        // 关键硬证（与 anthropic 镜像同款）：TZ 解析为 **ModelProvider**——failover 回落链上
        // anthropic 协议 provider 时自动不注入；若退化成 Always 就把 OpenAI 私有键打到 anthropic
        // 线格式上 → 严校验 400 → 网关 502。
        let parsed: tensorzero_core::inference::types::extra_body::UnfilteredInferenceExtraBody =
            serde_json::from_value(merged).expect("TZ 应接受 ModelProvider 形态 extra_body");
        assert_eq!(parsed.as_slice().len(), 2);
        assert!(
            matches!(
                &parsed.as_slice()[0],
                tensorzero_core::inference::types::extra_body::DynamicExtraBody::ModelProvider {
                    model_name, provider_name: Some(p), pointer, ..
                } if model_name == "glm-5.2"
                    && p == "zhipu-openai"
                    && pointer == "/store"
            ),
            "须解析为 ModelProvider 变体（而非 Always——否则失去 provider 过滤、anthropic 上游 400）"
        );
    }

    #[test]
    fn openai_only_extras_dropped_without_scope() {
        use fflocore_ir::{ExtKind, LossyReason};
        use serde_json::json;
        let mut lossy = Vec::new();
        // 既有的良性 Raw Always 条目原样保留，OpenAI 专属键整批弃置。
        let raw = json!([{"pointer": "/chat_template_kwargs", "value": {"thinking": false}}]);
        let merged = merge_openai_only_extras(
            Some(raw.clone()),
            vec![("store".to_string(), json!(false))],
            None,
            &mut lossy,
        );
        assert_eq!(
            merged,
            Some(raw),
            "无 openai 协议 provider：参数弃置、既有 extra_body 原样"
        );
        // 有牙的断言：键**根本不出现在**出栈线格式里——这正是 anthropic 上游 400 的字面来源。
        let wire = serde_json::to_string(&merged).expect("序列化");
        assert!(
            !wire.contains("store"),
            "键不许出现在 extra_body 线格式里: {wire}"
        );
        assert_eq!(lossy.len(), 1, "整批一条 lossy（不按键刷屏）");
        assert_eq!(
            lossy[0].node,
            ExtKind::Raw,
            "经 flatten extra 进来的 → 归 Raw 节点"
        );
        assert_eq!(
            lossy[0].reason,
            LossyReason::Unsupported,
            "沿袭 W2 可观测地丢"
        );
        assert!(
            lossy[0].detail.contains("store"),
            "detail 须指名丢了哪些键（排障靠它）: {}",
            lossy[0].detail
        );

        // provider 集空 = 等同无 scope（防御，与 anthropic 镜像同）。
        let mut lossy2 = Vec::new();
        let empty_scope = CacheControlScope {
            model_name: "m".into(),
            provider_names: vec![],
        };
        assert!(
            merge_openai_only_extras(
                None,
                vec![("store".to_string(), json!(false))],
                Some(&empty_scope),
                &mut lossy2,
            )
            .is_none()
        );
        assert_eq!(lossy2.len(), 1);
    }

    /// 端到端接线（anthropic 镜像同款）：`ir_to_tz`（分流）→ `merge_openai_only_extras`（定去留）
    /// 组合后钉最终线格式。IR 形状 = codex CLI Responses 线实测恒发、且 nvidia 校验实测放行的两键
    /// （2026-08-10 本机捕获 + 红相探针）+ 名单外键（不误伤对照）。注意：仍不覆盖 `infer` 生产
    /// 调用点本身——那一层靠人工核验。
    #[test]
    fn openai_only_extras_end_to_end_from_ir_to_wire() {
        use serde_json::json;
        let make_ir = || fflocore_ir::IrRequest {
            extensions: vec![fflocore_ir::IrExtNode {
                kind: fflocore_ir::ExtKind::Raw,
                payload: json!({
                    "store": false,
                    "parallel_tool_calls": false,
                    "chat_template_kwargs": {"thinking": false}
                }),
            }],
            ..Default::default()
        };
        let scope = CacheControlScope {
            model_name: "glm-5.2".into(),
            provider_names: vec!["zhipu-openai".into()],
        };

        // ① openai 路由：`store` → ModelProvider（只发 openai provider）；`parallel_tool_calls`
        //    → TZ 原生 DynamicToolParams（codex 复审 PR #487：provider 中立，不走 scope）；
        //    名单外的 `chat_template_kwargs` 仍走无 scope Always（不误伤）。
        let tz = downgrade::ir_to_tz(make_ir()).expect("降级");
        assert_eq!(
            tz.dynamic_tool_params,
            Some(json!({"parallel_tool_calls": false})),
            "parallel_tool_calls 落 TZ 原生 DynamicToolParams（无工具请求单设本键合法）"
        );
        let mut lossy = Vec::new();
        let wire = merge_openai_only_extras(
            tz.extra_body,
            tz.openai_only_extras,
            Some(&scope),
            &mut lossy,
        )
        .expect("必有 extra_body");
        assert_eq!(
            wire,
            json!([
                {"pointer": "/chat_template_kwargs", "value": {"thinking": false}},
                {"model_name": "glm-5.2", "provider_name": "zhipu-openai",
                 "pointer": "/store", "value": false},
            ]),
            "整条链最终线格式：名单内 provider-scoped、名单外保持 Always、原生参数不进 extra_body"
        );
        assert!(lossy.is_empty(), "openai 路由无损");

        // ② 无 openai 协议 provider（如纯 anthropic 链 / openrouter 等 TZ 原生类型）：`store`
        //    不出现在线上且丢弃可观测；`parallel_tool_calls` 走原生通道**不受 scope 影响**
        //    （codex P1 的要害：约束在非 openai 类型 provider 上也不许丢）；名单外的键照常透传。
        let tz2 = downgrade::ir_to_tz(make_ir()).expect("降级");
        assert_eq!(
            tz2.dynamic_tool_params,
            Some(json!({"parallel_tool_calls": false})),
            "无 openai scope 时原生通道照常携带（不随 scope 丢约束）"
        );
        let mut lossy2 = Vec::new();
        let wire2 =
            merge_openai_only_extras(tz2.extra_body, tz2.openai_only_extras, None, &mut lossy2)
                .expect("名单外的键仍在");
        let s = wire2.to_string();
        assert!(
            !s.contains("\"/store\""),
            "无 openai scope 绝不注入专属键（否则 anthropic 上游 400 → 网关 502）：{s}"
        );
        assert!(s.contains("chat_template_kwargs"), "名单外的键不受牵连");
        assert_eq!(lossy2.len(), 1, "整批弃置记一条 lossy");
        assert_eq!(lossy2[0].node, fflocore_ir::ExtKind::Raw);
        assert_eq!(lossy2[0].reason, fflocore_ir::LossyReason::Unsupported);

        // ③ 非 bool 的 parallel_tool_calls：弃置 + lossy 可观测（野值不杀请求、也绝不透传）。
        let ir_bad = fflocore_ir::IrRequest {
            extensions: vec![fflocore_ir::IrExtNode {
                kind: fflocore_ir::ExtKind::Raw,
                payload: json!({"parallel_tool_calls": "yes"}),
            }],
            ..Default::default()
        };
        let tz3 = downgrade::ir_to_tz(ir_bad).expect("降级");
        assert!(tz3.dynamic_tool_params.is_none(), "野值不进原生通道");
        assert!(tz3.extra_body.is_none(), "野值也不落 extra_body");
        assert_eq!(tz3.lossy.len(), 1, "弃置可观测");
        assert_eq!(tz3.lossy[0].reason, fflocore_ir::LossyReason::Unsupported);
    }

    /// `reasoning.effort` 走**原生参数**载体而非 extra_body：ReasoningEffort 扩展降级为 TZ
    /// `chat_completion.reasoning_effort`（各协议出栈端按本协议拼写下发），extra_body 不出现
    /// `reasoning` 形状（Responses 专属形状注入 Chat/anthropic 线即 400）。重复扩展仅首个生效。
    #[test]
    fn reasoning_effort_ext_lowers_to_native_param_not_extra_body() {
        use serde_json::json;
        let ir = fflocore_ir::IrRequest {
            extensions: vec![fflocore_ir::IrExtNode {
                kind: fflocore_ir::ExtKind::ReasoningEffort,
                payload: json!({"effort": "xhigh"}),
            }],
            ..Default::default()
        };
        let tz = downgrade::ir_to_tz(ir).expect("降级");
        assert_eq!(
            tz.params.chat_completion.reasoning_effort.as_deref(),
            Some("xhigh"),
            "effort → TZ 原生 reasoning_effort"
        );
        assert!(tz.extra_body.is_none(), "不落 extra_body（原生参数载体）");
        assert!(tz.openai_only_extras.is_empty());
        assert!(tz.lossy.is_empty());

        // 重复扩展：仅首个生效 + lossy Downgraded（与 thinking_budget 同款）。
        let ir2 = fflocore_ir::IrRequest {
            extensions: vec![
                fflocore_ir::IrExtNode {
                    kind: fflocore_ir::ExtKind::ReasoningEffort,
                    payload: json!({"effort": "low"}),
                },
                fflocore_ir::IrExtNode {
                    kind: fflocore_ir::ExtKind::ReasoningEffort,
                    payload: json!({"effort": "high"}),
                },
            ],
            ..Default::default()
        };
        let tz2 = downgrade::ir_to_tz(ir2).expect("降级");
        assert_eq!(
            tz2.params.chat_completion.reasoning_effort.as_deref(),
            Some("low")
        );
        assert_eq!(tz2.lossy.len(), 1);
        assert_eq!(tz2.lossy[0].reason, fflocore_ir::LossyReason::Downgraded);
    }

    // ───────────────────── 互通：build_beta_extra_headers（anthropic-beta 透传） ─────────────────────

    #[test]
    fn beta_headers_scoped_and_accepted_by_tz() {
        let scope = CacheControlScope {
            model_name: "claude#anthropic".into(),
            provider_names: vec!["claude-anthropic".into()],
        };
        let json = build_beta_extra_headers(
            &[
                "interleaved-thinking-2025-05-14".to_string(),
                "context-1m-2025-08-07".to_string(),
            ],
            Some(&scope),
        )
        .expect("有 beta + scope → Some");
        // 关键硬证：线格式须被 TZ `UnfilteredInferenceExtraHeaders` 接受且按 ModelProvider 解析
        //（infer 边界 from_value 不失败 ⇒ TZ 端 (model, provider) 过滤生效，failover 混协议链安全）。
        let parsed: tensorzero_core::inference::types::extra_headers::UnfilteredInferenceExtraHeaders =
            serde_json::from_value(json).expect("TZ 应接受 ModelProvider 形态 extra_headers");
        assert_eq!(parsed.as_slice().len(), 1);
        assert!(
            matches!(
                &parsed.as_slice()[0],
                tensorzero_core::inference::types::extra_headers::DynamicExtraHeader::ModelProvider {
                    model_name, provider_name: Some(p), name, value
                } if model_name == "claude#anthropic"
                    && p == "claude-anthropic"
                    && name == "anthropic-beta"
                    // 多 beta 逗号合并为单值。
                    && value == "interleaved-thinking-2025-05-14,context-1m-2025-08-07"
            ),
            "须解析为 ModelProvider 变体、header=anthropic-beta、value 逗号合并"
        );
    }

    #[test]
    fn beta_headers_multi_provider_fanout() {
        let scope = CacheControlScope {
            model_name: "m#anthropic".into(),
            provider_names: vec!["p1".into(), "p2".into()],
        };
        let json = build_beta_extra_headers(&["context-1m-2025-08-07".to_string()], Some(&scope))
            .expect("展开");
        let arr = json.as_array().expect("数组");
        assert_eq!(arr.len(), 2, "每 provider 一条（failover 链上命中者应用）");
        assert_eq!(arr[0]["provider_name"], "p1");
        assert_eq!(arr[1]["provider_name"], "p2");
        assert_eq!(arr[0]["name"], "anthropic-beta");
    }

    #[test]
    fn beta_headers_none_without_anthropic_scope() {
        // 非 anthropic 路由（无 scope / provider 集空）→ None（beta 头无意义，不下发）。
        assert!(
            build_beta_extra_headers(&["context-1m-2025-08-07".to_string()], None).is_none(),
            "无 scope → None"
        );
        let empty = CacheControlScope {
            model_name: "m".into(),
            provider_names: vec![],
        };
        assert!(
            build_beta_extra_headers(&["context-1m-2025-08-07".to_string()], Some(&empty))
                .is_none(),
            "provider 集空 → None"
        );
    }

    #[test]
    fn beta_headers_none_when_empty_tokens() {
        let scope = CacheControlScope {
            model_name: "m#anthropic".into(),
            provider_names: vec!["p".into()],
        };
        assert!(
            build_beta_extra_headers(&[], Some(&scope)).is_none(),
            "无 beta token → None（零行为变更）"
        );
    }

    // ⚠️ 必须多线程 runtime（见 `embedded` 说明）；`#[tokio::test]` 默认单线程会 panic。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn infer_nonstreaming_fallback_fires_offline() {
        let kernel = TensorZeroKernel::embedded(fallback_cfg())
            .await
            .expect("构建嵌入内核应成功（零 infra）");

        // 主 dummy provider(model_name="error") 必失败；成功即证明 fallback 梯度落到了次 provider。
        let out = kernel
            .infer(KernelRequest::new(
                Route::Function("test_fallback".to_string()),
                ping_ir(),
            ))
            .await
            .expect("非流式推理应经 fallback（bad -> good）成功");

        // 已由 lift 上栈为中立 IrResponse（决策 A 响应侧对偶）：id 必填 = 上栈确实跑过。
        let KernelOutput::NonStreaming(resp) = out else {
            panic!("非流式应返回 NonStreaming");
        };
        assert!(!resp.id.is_empty(), "上栈后的 IrResponse 应带 inference id");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn infer_streaming_fallback_establishes_stream() {
        let kernel = TensorZeroKernel::embedded(fallback_cfg())
            .await
            .expect("构建嵌入内核应成功");

        // 流式意图由 IR 表达（决策 A 后 KernelRequest 不再单列 stream）。
        let mut ir = ping_ir();
        ir.stream = true;
        let req = KernelRequest::new(Route::Function("test_fallback".to_string()), ir);

        // stream=true：主 provider 失败后由次 provider 接续，应建立流式输出。
        let out = kernel
            .infer(req)
            .await
            .expect("流式推理应建立成功（fallback 后由次 provider 接续）");

        let KernelOutput::Streaming(mut stream) = out else {
            panic!("stream=true 应返回 Streaming");
        };
        // 拉首块证明 TZ chunk 已逐块上栈为中立 IrStreamChunk（id 必填 = 上栈跑过）。
        let first = stream
            .next()
            .await
            .expect("流式应至少有一块")
            .expect("首块不应是错误");
        assert!(!first.id.is_empty(), "上栈后的 IrStreamChunk 应带 id");
    }

    #[test]
    fn emit_lossy_increments_counter_with_node_and_reason() {
        use fflocore_ir::{ExtKind, LossyMark, LossyReason};
        use metrics_exporter_prometheus::PrometheusBuilder;

        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let marks = vec![LossyMark {
            node: ExtKind::CacheControl,
            reason: LossyReason::Unsupported,
            detail: "cache_control 逐块注入需位置建模，本子线未实装".into(),
        }];
        metrics::with_local_recorder(&recorder, || emit_lossy(&marks));
        let out = handle.render();
        assert!(
            out.contains("fflocore_lossy_extensions_total"),
            "应发 lossy 指标: {out}"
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

    /// bearer 型 anthropic 上游的 Authorization 注入（纯函数）：与 beta 头共通道追加、按 scope 定向、
    /// 头值取本请求凭证；不在 scope / 缺槽 / 空列表 / 无 scope 一律不注入（保守面）。
    #[test]
    fn bearer_auth_headers_injected_for_scoped_provider() {
        let scope = CacheControlScope {
            model_name: "sensenova-6.7-flash-lite#anthropic".into(),
            provider_names: vec!["sensenova-anthropic".into()],
        };
        let mut creds = HashMap::new();
        creds.insert(
            "sensenova_api_key".to_string(),
            ClientSecretString("sk-rotated".into()),
        );
        let bearer = vec![(
            "sensenova-anthropic".to_string(),
            "sensenova_api_key".to_string(),
            None,
        )];

        // 与 beta 条目共通道：既有数组保留在前、bearer 条目追加其后。
        let existing = build_beta_extra_headers(&["context-1m-2025-08-07".into()], Some(&scope));
        let merged = merge_bearer_auth_headers(existing, &bearer, Some(&scope), &creds)
            .expect("应产出合并数组");
        let arr = merged.as_array().expect("线格式应为数组");
        assert_eq!(arr.len(), 2, "beta 1 条 + bearer 1 条");
        assert_eq!(arr[1]["name"], "authorization");
        assert_eq!(
            arr[1]["value"], "Bearer sk-rotated",
            "头值 = 本请求凭证明文"
        );
        assert_eq!(arr[1]["provider_name"], "sensenova-anthropic");
        assert_eq!(arr[1]["model_name"], "sensenova-6.7-flash-lite#anthropic");

        // 无 beta 时独立成数组。
        let solo = merge_bearer_auth_headers(None, &bearer, Some(&scope), &creds)
            .expect("独立注入也应产出数组");
        assert_eq!(solo.as_array().unwrap().len(), 1);

        // 保守面：provider 不在 scope / 槽未解析且无 env / 空列表 / 无 scope → 不注入（None 维持 None）。
        let other = vec![("nvidia".to_string(), "nvidia_api_key".to_string(), None)];
        assert!(merge_bearer_auth_headers(None, &other, Some(&scope), &creds).is_none());
        let missing_slot = vec![(
            "sensenova-anthropic".to_string(),
            "absent_slot".to_string(),
            None,
        )];
        assert!(merge_bearer_auth_headers(None, &missing_slot, Some(&scope), &creds).is_none());
        assert!(merge_bearer_auth_headers(None, &[], Some(&scope), &creds).is_none());
        assert!(merge_bearer_auth_headers(None, &bearer, None, &creds).is_none());

        // env fallback（codex P1：平台 env 部署形态）：槽未解析但声明了 fallback 变量 → 读 env 注入。
        // 变量名取唯一值避免并行测试互扰；edition 2024 下 set_var 为 unsafe（单测进程内可控）。
        let var = "FFLOCORE_TEST_BEARER_ENV_FALLBACK_XK9";
        unsafe { std::env::set_var(var, "sk-from-env") };
        let with_env = vec![(
            "sensenova-anthropic".to_string(),
            "absent_slot".to_string(),
            Some(var.to_string()),
        )];
        let merged = merge_bearer_auth_headers(None, &with_env, Some(&scope), &creds)
            .expect("env fallback 应注入");
        assert_eq!(merged.as_array().unwrap()[0]["value"], "Bearer sk-from-env");
        unsafe { std::env::remove_var(var) };
    }

    // ────────── ADR 0018 Layer A：全 429/402 判定与「凭证前置失败弃权」 ──────────

    mod upstream_status_classification {
        use tensorzero_core::error::{Error, ErrorDetails};

        /// 一个**真发出过请求**的叶子。`status_code` 用 `parse()` 借结构体字段做类型推导拿到
        /// `http::StatusCode`，免为一个测试把 `http` 拉成本 crate 的依赖。
        fn dispatched(code: &str) -> Error {
            dispatched_saying(code, &format!("upstream said {code}"))
        }

        /// 同上，但可指定上游错误原文（上下文溢出判定要读文本）。
        fn dispatched_saying(code: &str, message: &str) -> Error {
            Error::new(ErrorDetails::Relay {
                message: message.to_string(),
                raw_response: vec![],
                raw_chunk: None,
                status_code: Some(code.parse().expect("测试状态码可解析")),
            })
        }

        /// 判定入口：叶集只收一次，与生产路径 [`classify_chain_failure`] 同源。
        fn leaves(e: &Error) -> Vec<super::super::Leaf> {
            super::super::collect_leaves(e)
        }

        fn is_rate_limited(e: &Error) -> bool {
            super::super::all_leaves_with_status(&leaves(e), 429)
        }

        fn is_account_error(e: &Error) -> bool {
            super::super::all_leaves_with_status(&leaves(e), 402)
        }

        /// 会被计进 `fflocore_upstream_failed_attempts_total` 的标签序列（= 真发出过请求的叶子）。
        fn attempt_labels(e: &Error) -> Vec<&'static str> {
            leaves(e).iter().filter_map(|l| l.attempt_label).collect()
        }

        /// 会被计进 `fflocore_upstream_400_reasons_total` 的标签序列（= 400 且真发出过请求的叶子）。
        fn leaf_reasons(e: &Error) -> Vec<&'static str> {
            leaves(e).iter().filter_map(|l| l.reason_400).collect()
        }

        fn attempts(e: &Error) -> usize {
            attempt_labels(e).len()
        }

        fn is_context_overflow(e: &Error) -> bool {
            matches!(
                super::super::classify_chain_failure(&leaves(e)),
                Some(super::super::KernelError::UpstreamContextOverflow)
            )
        }

        /// 一个**请求从未发出**的叶子：链上配了 provider 但没有凭证。
        fn no_credentials(provider: &str) -> Error {
            Error::new(ErrorDetails::ApiKeyMissing {
                provider_name: provider.to_string(),
                message: "No credentials are set".to_string(),
            })
        }

        fn chain(leaves: Vec<(&str, Error)>) -> Error {
            Error::new(ErrorDetails::AllModelProvidersFailed {
                provider_errors: leaves
                    .into_iter()
                    .map(|(name, e)| (name.to_string(), e))
                    .collect(),
            })
        }

        /// 回归：真实线上形态——链首上游 429，其后两个 provider 因没配凭证根本没发出请求。
        /// 修前叶集为 `[Some(429), None, None]` → 判定失败 → 上游 429 被打成误导性 502
        /// （实测 `deepseek-v4-flash#anthropic` 全天 Layer A 0 次触发）；修后空壳叶子弃权 → 判定成立。
        #[test]
        fn credentialless_leaves_abstain_and_do_not_defeat_all_429() {
            let e = chain(vec![
                ("sensenova-anthropic", dispatched("429")),
                ("deepseek-anthropic", no_credentials("Anthropic")),
                ("nebula-anthropic", no_credentials("Anthropic")),
            ]);
            assert!(
                is_rate_limited(&e),
                "唯一发出过的请求是 429 → 应判为上游限速"
            );
        }

        /// 402 侧同构：欠费叶子 + 空壳叶子 → 仍判为上游账户级错误。
        #[test]
        fn credentialless_leaves_abstain_and_do_not_defeat_all_402() {
            let e = chain(vec![
                ("deepseek-anthropic", dispatched("402")),
                ("nebula-anthropic", no_credentials("Anthropic")),
            ]);
            assert!(is_account_error(&e));
        }

        /// 保守纪律不可回退（codex P2 修正的初衷）：**发出过**请求但非 429 的叶子必须继续否决判定，
        /// 否则「前叶 500 瞬时、末叶 429」会被误报成上游限速、误导客户端放弃可成功的重试。
        #[test]
        fn dispatched_non_429_leaf_still_defeats() {
            let e = chain(vec![
                ("a", dispatched("500")),
                ("b", dispatched("429")),
                ("c", no_credentials("Anthropic")),
            ]);
            assert!(
                !is_rate_limited(&e),
                "混合失败仍须回落 502，不得因引入弃权而误判"
            );
        }

        /// 全员弃权（整条链都没配凭证）→ 一次上游都没打到，当然不是上游限速/欠费，落 502。
        #[test]
        fn all_credentialless_is_neither_rate_limit_nor_account_error() {
            let e = chain(vec![
                ("deepseek-anthropic", no_credentials("Anthropic")),
                ("nebula-anthropic", no_credentials("Anthropic")),
            ]);
            assert!(!is_rate_limited(&e));
            assert!(!is_account_error(&e));
        }

        /// 单 provider 链（配置收敛后的目标形态）：叶集 `[Some(429)]` → 判定成立。
        #[test]
        fn single_provider_429_is_rate_limited() {
            let e = chain(vec![("sensenova-anthropic", dispatched("429"))]);
            assert!(is_rate_limited(&e));
        }

        /// 上下文溢出主路径：全链 400 且每个叶子都自陈超长 → 上浮 `UpstreamContextOverflow`
        /// （客户端遂得 400 `context_length_exceeded`，取代此前误导性的 502）。
        #[test]
        fn all_400_saying_too_long_is_context_overflow() {
            let e = chain(vec![
                (
                    "openai",
                    dispatched_saying(
                        "400",
                        "This model's maximum context length is 128000 tokens, however you requested 190000",
                    ),
                ),
                (
                    "anthropic",
                    dispatched_saying("400", "prompt is too long: 250000 tokens > 200000 maximum"),
                ),
            ]);
            assert!(is_context_overflow(&e));
        }

        /// 结构化错误码形态（OpenAI 兼容端点广泛复刻）同样命中。
        #[test]
        fn structured_error_code_is_context_overflow() {
            let e = chain(vec![(
                "shim",
                dispatched_saying("400", r#"{"error":{"code":"context_length_exceeded"}}"#),
            )]);
            assert!(is_context_overflow(&e));
        }

        /// **只看 400 不够**：上游参数校验失败也是 400（实测如 `Unsupported parameter(s)`），
        /// 判成「装不下」会让客户端去压缩上下文——压多少次都不会好。须回落既有 502。
        #[test]
        fn plain_400_without_phrase_is_not_context_overflow() {
            let e = chain(vec![(
                "nvidia",
                dispatched_saying(
                    "400",
                    "Unsupported parameter(s): context_management, output_config",
                ),
            )]);
            assert!(!is_context_overflow(&e));
        }

        /// **只看短语不够**：429 限速响应里回显了含该短语的请求原文时，必须仍判为限速——
        /// 否则一次可退避的瞬时失败会被打成确定性 400、客户端放弃重试。
        #[test]
        fn phrase_without_400_stays_rate_limited() {
            let e = chain(vec![(
                "shim",
                dispatched_saying("429", "rate limited; echo: prompt is too long"),
            )]);
            assert!(is_rate_limited(&e), "429 优先，短语不得改写状态码语义");
            assert!(!is_context_overflow(&e));
        }

        /// 保守纪律：混合失败（一条 400 超长 + 一条 500 瞬时）不得判为上下文溢出——那条 500
        /// 重试可能即通，回 400 会误导客户端放弃。
        #[test]
        fn mixed_failure_is_not_context_overflow() {
            let e = chain(vec![
                ("a", dispatched_saying("400", "prompt is too long")),
                ("b", dispatched("500")),
            ]);
            assert!(!is_context_overflow(&e));
        }

        /// 空壳 provider 弃权口径对上下文溢出同样成立（与 429/402 一致）。
        #[test]
        fn credentialless_leaves_abstain_for_context_overflow() {
            let e = chain(vec![
                ("openai", dispatched_saying("400", "prompt is too long")),
                ("nebula-anthropic", no_credentials("Anthropic")),
            ]);
            assert!(is_context_overflow(&e));
        }

        /// 全员弃权 → 一次上游都没打到，不是上下文溢出（同 429/402 口径）。
        #[test]
        fn all_credentialless_is_not_context_overflow() {
            let e = chain(vec![("nebula-anthropic", no_credentials("Anthropic"))]);
            assert!(!is_context_overflow(&e));
        }

        /// 失败尝试打点的 label 基数必须有界：白名单原样、其余按类钳位、未识别叶子记 `none`。
        /// Prometheus 高基数是不可逆的运维事故，故这条闭集须被钉住。
        #[test]
        fn upstream_code_label_is_bounded() {
            use super::super::upstream_code_label as label;
            assert_eq!(label(Some(429)), "429");
            assert_eq!(label(Some(400)), "400");
            assert_eq!(label(Some(504)), "504");
            // 白名单外 → 按类钳位，不泄漏原始码。
            assert_eq!(label(Some(418)), "4xx");
            assert_eq!(label(Some(599)), "5xx");
            assert_eq!(label(Some(302)), "3xx");
            assert_eq!(label(Some(999)), "other");
            // 未识别叶子（无状态码）。
            assert_eq!(label(None), "none");
        }

        /// 400 原因分类：**先窄后宽**、未识别落 `other`、产出**必属有界闭集**。
        ///
        /// 闭集断言不是形式主义：`prometheus::seed_bounded_series` 按
        /// `names::UPSTREAM_400_REASONS` 预置 0 线，若归类函数能产出集合外的值，面板上就会同时出现
        /// 「一条永远为 0 的预置线」和「一条没预置的真线」，而后者在健康/失联的判读里更含糊。
        #[test]
        fn upstream_400_reason_is_bounded_and_narrow_first() {
            use super::super::upstream_400_reason as reason;
            use fflocore_observability::names::UPSTREAM_400_REASONS;

            // 逐条都取自**实测原文**：前三条是本机 281 MB 日志里现网 400 的 `detail` 全集，
            // 第四条是历史高频（08-20→08-28 共 837 次，此后 0 次），第五条走复用短语表。
            assert_eq!(
                reason("The request is invalid. Check the request and try again."),
                "invalid_generic"
            );
            assert_eq!(
                reason(
                    "Your request was rejected as a result of our safety system. \
                     Your prompt may contain text that is not allowed by our safety system."
                ),
                "safety"
            );
            assert_eq!(
                reason("The request rate limit has been exceeded. Please try again later."),
                "rate_limit"
            );
            assert_eq!(
                reason(
                    "invalid thinking type, only be disabled when reasoning effort is none \
                     and enabled when reasoning effort is not none"
                ),
                "thinking_param",
                "含 invalid 子串 —— 必须先于 invalid_generic 判出来（判序钉死）"
            );
            assert_eq!(
                reason("prompt is too long: 250000 tokens > 200000 maximum"),
                "context_length",
                "复用 says_context_overflow 的短语表，不另起一份"
            );
            // 未识别措辞 → `other`（= ⑨ 的候选白名单来源），**不**误报成别的类。
            assert_eq!(reason("boom"), "other");
            assert_eq!(reason(""), "other");
            // 大小写不敏感（各家大小写不一）。
            assert_eq!(reason("INVALID THINKING TYPE"), "thinking_param");

            // 闭集 + **满射**：六个取值都能产出 —— 这正是 `seed_bounded_series` 敢整张预置的理由。
            let produced: std::collections::BTreeSet<&str> = [
                "our safety system",
                "rate limit has been exceeded",
                "maximum context length",
                "invalid thinking type",
                "The request is invalid.",
                "boom",
            ]
            .iter()
            .map(|m| reason(m))
            .collect();
            assert_eq!(
                produced,
                UPSTREAM_400_REASONS.iter().copied().collect(),
                "归类产出与 names::UPSTREAM_400_REASONS 不一致（闭集漂移）"
            );
        }

        /// 400 叶子带上原因分类；**非 400 一律不带**（分类只服务 400 那一层）。
        #[test]
        fn upstream_400_reason_is_carried_by_400_leaves_only() {
            let e = chain(vec![(
                "dots",
                dispatched_saying(
                    "400",
                    "The request is invalid. Check the request and try again.",
                ),
            )]);
            assert_eq!(leaf_reasons(&e), vec!["invalid_generic"]);

            // 429 / 500 不进 400 原因指标（它们各自的 code 已由 failed_attempts 覆盖）。
            assert!(leaf_reasons(&chain(vec![("sensenova", dispatched("429"))])).is_empty());
            assert!(leaf_reasons(&chain(vec![("openai", dispatched("500"))])).is_empty());
            // 未识别措辞的 400 也照样收 —— 落 `other` 才是我们要看的信号，不能静默丢弃。
            assert_eq!(
                leaf_reasons(&chain(vec![("dots", dispatched_saying("400", "boom"))])),
                vec!["other"]
            );
        }

        /// 弃权叶子**不计入**失败尝试：请求从未发出，不是一次上游尝试。
        #[test]
        fn credentialless_leaves_are_not_counted_as_attempts() {
            let e = chain(vec![
                ("openai", dispatched("500")),
                ("nebula-anthropic", no_credentials("Anthropic")),
            ]);
            assert_eq!(attempts(&e), 1, "只有真发出过的那次算一次尝试");
        }

        /// 回归（codex 复审 P2）：非 provider 错误**投反对票但不算一次上游尝试**。
        ///
        /// 客户端打错一个模型名根本没打到上游，若计进失败尝试就会给 `code="none"` 加一次——
        /// 而 `none` 恰是运维当作「连接重置 / 网络层失败」去告警的标签，一个拼写错误就能拉响
        /// 传输故障告警。同时「否决各全 X 判定」这条保守纪律必须原样保留。
        #[test]
        fn non_provider_errors_vote_but_are_not_attempts() {
            let e = Error::new(ErrorDetails::UnknownModel {
                name: "nope-9".to_string(),
            });
            assert_eq!(attempts(&e), 0, "没打到上游，不是一次上游尝试");
            assert_eq!(leaves(&e).len(), 1, "但仍投票（否决全 X 判定）");
            assert!(!is_rate_limited(&e));
            assert!(!is_account_error(&e));
            assert!(!is_context_overflow(&e));
        }

        /// 真发出过但没等到状态行（传输层失败）**是**一次上游尝试，且正该记 `none`——
        /// 与上一条共同钉死 `none` 这个标签的语义边界。
        #[test]
        fn dispatched_without_status_is_an_attempt_labelled_none() {
            let e = chain(vec![(
                "openai",
                Error::new(ErrorDetails::Relay {
                    message: "connection reset by peer".to_string(),
                    raw_response: vec![],
                    raw_chunk: None,
                    status_code: None,
                }),
            )]);
            assert_eq!(attempt_labels(&e), vec!["none"]);
        }

        /// TZ 对**本地**（未出网关）校验失败也用 `InferenceClient`：实测 `anthropic.rs:723` 工具参数
        /// 解析失败带 `status_code: Some(400)`，`message` 是固定串，而把**客户端自己的参数**原样放进
        /// `raw_response`。
        fn local_validation_failure(echoed_input: &str) -> Error {
            Error::new(ErrorDetails::InferenceClient {
                message: "Tool call arguments must be a JSON object".to_string(),
                status_code: Some("400".parse().expect("测试状态码可解析")),
                provider_type: "anthropic".to_string(),
                api_type: tensorzero_core::inference::types::ApiType::ChatCompletions,
                raw_request: None,
                raw_response: Some(echoed_input.to_string()),
            })
        }

        /// 回归（codex P2·第二轮）：短语只在 `message` 里找，**绝不看 `raw_response`**。
        ///
        /// 危险形态：客户端发来一个畸形工具调用，参数里恰好含「prompt is too long」（agent 正在讨论
        /// 这个错误、或在分析日志）。TZ 本地解析失败 → `InferenceClient{status:400,
        /// raw_response:<客户端参数原样>}`。若匹配 `raw_response`，网关会回 `context_length_exceeded`
        /// 让客户端去压缩上下文——而请求根本没出网关，压多少次都不会好。
        #[test]
        fn client_echo_in_raw_response_is_not_context_overflow() {
            let e = chain(vec![(
                "anthropic",
                local_validation_failure(r#"{"note": "prompt is too long"#),
            )]);
            assert!(
                !is_context_overflow(&e),
                "客户端自己的输入被回显，不是上游的判词"
            );
        }

        /// 回归（codex P1·第三轮）：**`raw_request` 不能当「是否发出过」的判据**。
        ///
        /// `groq.rs:419` / `google_ai_studio_gemini.rs:1249` 对**真实上游 4xx（含 429）**同样置
        /// `raw_request: None`。曾据它抹掉状态码 ⇒ 这两家的全链 429 会从客户端 429 退回误导性 502，
        /// 客户端拿不到 Retry-After 无法退避、AIMD 也收不到 throttle 反馈——正是 ADR 0018 Layer A
        /// 要解决的那个问题原样复发。
        fn upstream_4xx_without_raw_request(code: &str) -> Error {
            Error::new(ErrorDetails::InferenceClient {
                message: r#"{"error":{"message":"Rate limit reached"}}"#.to_string(),
                status_code: Some(code.parse().expect("测试状态码可解析")),
                provider_type: "groq".to_string(),
                api_type: tensorzero_core::inference::types::ApiType::ChatCompletions,
                raw_request: None,
                raw_response: Some("body".to_string()),
            })
        }

        #[test]
        fn upstream_429_without_raw_request_is_still_rate_limited() {
            let e = chain(vec![("groq", upstream_4xx_without_raw_request("429"))]);
            assert!(is_rate_limited(&e), "groq/gemini 的真 429 不得被抹成 502");
            assert_eq!(attempt_labels(&e), vec!["429"]);
        }

        /// 同上，上下文溢出侧：这两家的真 400 溢出也必须照常判出。
        #[test]
        fn upstream_overflow_without_raw_request_is_still_overflow() {
            let e = chain(vec![(
                "gemini",
                Error::new(ErrorDetails::InferenceClient {
                    message: "prompt is too long: 250000 tokens > 200000 maximum".to_string(),
                    status_code: Some("400".parse().expect("测试状态码可解析")),
                    provider_type: "google_ai_studio_gemini".to_string(),
                    api_type: tensorzero_core::inference::types::ApiType::ChatCompletions,
                    raw_request: None,
                    raw_response: Some("body".to_string()),
                }),
            )]);
            assert!(is_context_overflow(&e));
        }

        /// 回归（codex 复审 P2·第二轮）：上游 5xx 走的是 `InferenceServer`（TZ 把非 {400,401,403,429}
        /// 全归到它并**丢弃具体码**）。漏收它，这个指标就一条 5xx 都看不到——正是它要补的盲区。
        /// 标签用 `server_error` 而非 `none`：后者是「发出但没等到状态行」的传输层失败，混起来会让
        /// 运维把上游 5xx 当网络故障排查。
        #[test]
        fn upstream_server_error_is_counted_as_server_error_label() {
            let e = chain(vec![(
                "openai",
                Error::new(ErrorDetails::InferenceServer {
                    message: "503 Service Unavailable".to_string(),
                    provider_type: "openai".to_string(),
                    api_type: tensorzero_core::inference::types::ApiType::ChatCompletions,
                    // groq/gemini 对真实上游响应同样置 None——故不作判据（codex P1·第三轮）。
                    raw_request: None,
                    raw_response: Some("503 Service Unavailable".to_string()),
                }),
            )]);
            assert_eq!(attempt_labels(&e), vec!["server_error"]);
            // 仍投反对票：不带状态码 ⇒ 各「全 X」判定一律失败，保守落 502。
            assert!(!is_rate_limited(&e));
            assert!(!is_account_error(&e));
            assert!(!is_context_overflow(&e));
        }
    }
}
