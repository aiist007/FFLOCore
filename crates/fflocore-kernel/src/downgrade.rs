//! IR → TensorZero 降级出栈（架构决策 A「kernel 收 IR」，见 docs/tech-doc.md §1.3 / system-design §2.2）。
//!
//! `fflocore-ir` 全程不依赖任何 `tensorzero*`；IR 出栈到 L4 的降级**只**发生在本 crate 内部。
//! 本模块是「降级出栈」的唯一落点：把协议中立的 `IrRequest` 翻译成 TensorZero 的
//! `Input`（system + 按角色分组的消息）+ 采样 / 工具 / JSON 模式参数。
//!
//! 边界纪律：
//! - 会话图（system / 消息 / 工具调用 / 工具结果 / reasoning）+ 采样 + 响应格式：**强类型构造**
//!   ——编译期咬住 TZ 类型，TZ 升级（无 semver）即在这一个 crate 内编译失败、就地修，正是内核
//!   「吸收 TensorZero 不稳定」的职责（§1.3）。
//! - 工具参数（`additional_tools` / `tool_choice`）：经 serde 由 IR 原语构造 `DynamicToolParams`
//!   的 JSON 线格式。TZ 把 `Tool` / `DynamicToolParams` 放在未经 `tensorzero-core` 公开 re-export 的
//!   `tensorzero-inference-types` 里；线格式比「跨 crate 重排的类型路径」更稳，且只从我们自己的受控
//!   原语构造、构造失败显式报错 —— 故此处不为它单独引第二个 TZ crate 依赖（守 P1.1b core-direct）。
//! - reasoning 跨轮回传 keep/strip **策略**（P1.4，§2.4）在出栈**之前**由 `fflocore_ir::reasoning::strip_history`
//!   施加（内核 `infer` 调用，开关默认关）：被剥离的历史 reasoning 节点标 `redacted=true`，本模块
//!   **跳过不出栈任何 Thought**（#27946 的字节级效果）。未剥离节点仍映射为 TZ `Thought` 并带
//!   `provider_type`，让 TensorZero 按目标 provider 再取舍一道（§2.4，第二道防线）。
//! - 内联 base64 图像（`ImageBase64`）出栈为 TZ `File::Base64`（不触网、不写盘；需活配置声明
//!   `[object_storage]`，见 `lower_content_part`）；其余多模态字节 / Blob（ImageBytes / Audio / File）
//!   出栈仍依赖对象存储卸载（P1.6 仅建模、未实装）→ 显式报 `KernelError::Downgrade`，
//!   **绝不静默丢弃**（§2.1 lossy 不静默）。
//! - `extensions`（§2.5 provider 私有特性）/ `previous_response_id`（Responses 有状态会话，P1.2c）
//!   此处暂不出栈，留对应阶段补。

use std::collections::HashMap;

use serde_json::{Value, json};

use fflocore_ir::{
    ExtKind, IrContentPart, IrExtNode, IrInputItem, IrReasoningNode, IrRequest, IrTool, LossyMark,
    LossyReason, ORIGIN_ANY, ResponseFormat, Role as IrRole, SamplingParams,
    ToolChoice as IrToolChoice,
};
use tensorzero_core::endpoints::inference::{ChatCompletionInferenceParams, InferenceParams};
use tensorzero_core::inference::types::{
    File, Input, InputMessage, InputMessageContent, Role as TzRole, System, Text, Thought,
};
use tensorzero_core::tool::{ToolCall, ToolCallWrapper, ToolResult};
use tensorzero_core::variant::JsonMode;

use crate::KernelError;

/// IR 降级出栈的产物：喂给 `ClientInferenceParams` 的各分量（路由句柄 / 凭证 / tags 由内核另行装配）。
pub(crate) struct TzCall {
    /// TensorZero 输入（system + 消息序列）。
    pub input: Input,
    /// 采样 / JSON 模式参数。
    pub params: InferenceParams,
    /// `DynamicToolParams` 的 JSON 线格式；`None` = 用 TZ 默认（无动态工具）。在 `infer` 边界反序列化进字段。
    pub dynamic_tool_params: Option<Value>,
    /// 结构化输出 schema（response_format=json_schema 时透传）。
    pub output_schema: Option<Value>,
    /// provider 专有 extra-body 的 JSON 线格式（P2.0f）：`[{"pointer":"/key","value":..}]`，
    /// `None` = 无。在 `infer` 边界反序列化进 `ClientInferenceParams.extra_body`（`UnfilteredInferenceExtraBody`）。
    pub extra_body: Option<Value>,
    /// P2.3：cache_control 注入指针（最终 Anthropic 线格式 JSON Pointer, 原值）。纯计算、不定去留：
    /// `infer` 按路由 scope 决定——anthropic 协议路由 → 展开为 ModelProvider 形态 extra_body 条目；
    /// 无 scope → 标 lossy `Unsupported`（保留「可观测地丢」语义）。空 = 请求无 cache_control。
    pub cache_pointers: Vec<(String, Value)>,
    /// 仅 anthropic 协议认识的顶层参数（[`ANTHROPIC_ONLY_EXTRA_KEYS`] 命中的 Raw 键，以及
    /// `ThinkingBudget` 的 `adaptive`/`disabled` 配置，均为 `(键, 原值)`）。与 `cache_pointers` /
    /// `disable_thinking_for_forced_tool` 同款「纯收集、不定去留」：`infer` 按 anthropic 路由 scope
    /// 决定——命中 → 展开为 ModelProvider 形态 extra_body 条目（只发 anthropic provider）；无 scope
    /// → 标 lossy `Unsupported`。空 = 请求没带这类参数（零行为变更）。
    pub anthropic_only_extras: Vec<(String, Value)>,
    /// 仅 OpenAI 协议认识的顶层参数（[`OPENAI_ONLY_EXTRA_KEYS`] 命中的 Raw 键，`(键, 原值)`）——
    /// 上面那份的**镜像**：`infer` 按 openai 路由 scope（`KernelRequest.openai_cache_scope`）决定
    /// 去留。空 = 请求没带这类参数（零行为变更）。
    pub openai_only_extras: Vec<(String, Value)>,
    /// 出栈过程中收集的 lossy 标记（§2.5）：纯收集、不发射；内核 `infer` 在调 TZ 前逐条发 warn + counter。
    pub lossy: Vec<LossyMark>,
    /// Anthropic 协议不变式所需事实：本请求**强制指定了工具**（`tool_choice` = required/specific）
    /// 且客户端**没有**显式要 thinking。与 `cache_pointers` 同款「纯计算、不定去留」——由 `infer`
    /// 按 anthropic 路由 scope 决定是否下发 `thinking:{"type":"disabled"}`（见 `merge_thinking_disabled`）。
    pub disable_thinking_for_forced_tool: bool,
    /// 是否流式。
    pub stream: bool,
}

/// 把协议中立的 `IrRequest` 降级为 TensorZero 的输入与推理参数。
pub(crate) fn ir_to_tz(ir: IrRequest) -> Result<TzCall, KernelError> {
    let IrRequest {
        // 路由句柄由 L3 给定（`Route`），不在降级里消费。
        model_hint: _,
        instructions,
        input,
        tools,
        tool_choice,
        response_format,
        sampling,
        stream,
        // Responses 有状态会话锚点 → P1.2c。
        previous_response_id: _,
        // provider 扩展出栈：见 lower_extensions（Raw→extra_body / ThinkingBudget→param / CacheControl→lossy，§2.5）。
        extensions,
    } = ir;

    let mut lossy: Vec<LossyMark> = Vec::new();

    let mut system_text = instructions;
    let (messages, slots) = lower_messages(input, &mut system_text)?;
    let system = system_text.map(System::Text);

    let mut params = InferenceParams::default();
    lower_sampling(&sampling, &mut params.chat_completion);
    let output_schema = lower_response_format(response_format, &mut params.chat_completion);
    let mut dynamic_tool_params = lower_tools(&tools, &tool_choice);
    // P2.3：cache_control 指针计算所需的出栈结构事实（system 单块 / tools 序列 / 消息槽位）。
    let cache_ctx = CacheCtx {
        system_present: system.is_some(),
        tools_len: tools.len(),
        // Anthropic 不支持显式 tool_choice=none：TZ 以「整组不下发 tools」等效之（build_anthropic_tools），
        // 此时 /tools/* 指针无处可落。
        tools_omitted: matches!(tool_choice, IrToolChoice::None),
        slots: &slots,
    };
    let mut cache_pointers: Vec<(String, Value)> = Vec::new();
    // 仅 anthropic / 仅 OpenAI 协议认识的顶层参数：与 cache 指针同样「此处只收集，`infer` 按路由 scope 定去留」。
    let mut anthropic_only_extras: Vec<(String, Value)> = Vec::new();
    let mut openai_only_extras: Vec<(String, Value)> = Vec::new();
    let mut parallel_tool_calls: Option<bool> = None;
    let extra_body = lower_extensions(
        extensions,
        &mut params.chat_completion,
        &cache_ctx,
        &mut cache_pointers,
        &mut anthropic_only_extras,
        &mut openai_only_extras,
        &mut parallel_tool_calls,
        &mut lossy,
    )?;
    // codex 复审（PR #487）：`parallel_tool_calls` 走 TZ 原生 `DynamicToolParams.parallel_tool_calls`
    // （provider 中立，各协议出栈端各按本协议表达），而非 openai-scope extra_body——scope 只覆盖
    // `type=="openai"`，会在 openrouter 等 TZ 原生类型 provider 上静默丢掉客户端显式关并行的约束。
    // DynamicToolParams 字段全可选，无工具请求单设本键也合法。
    if let Some(b) = parallel_tool_calls {
        let dtp = dynamic_tool_params.get_or_insert_with(|| Value::Object(serde_json::Map::new()));
        // lower_tools 产出恒为对象（构造使然）；非对象不可达，静默跳过而非造垃圾键。
        if let Value::Object(m) = dtp {
            m.insert("parallel_tool_calls".to_string(), Value::Bool(b));
        }
    }

    // Anthropic 协议不变式：thinking 开启时 `tool_choice` 不接受 required/specific。此处只记事实
    // ——「强制指定了工具 + 客户端没显式要 thinking」，去留交给 `infer` 按 anthropic scope 判。
    // 判 thinking「客户端显式要」以**出栈参数或 Anthropic-only 配置**为准：thinking_budget_tokens /
    // reasoning_effort 由 TZ 原生参数表达，adaptive/disabled 由 provider-scoped extra-body 表达。
    let explicit_anthropic_thinking = anthropic_only_extras
        .iter()
        .any(|(key, _)| key == "thinking");
    let disable_thinking_for_forced_tool =
        matches!(tool_choice, IrToolChoice::Required | IrToolChoice::Named(_))
            && params.chat_completion.thinking_budget_tokens.is_none()
            && params.chat_completion.reasoning_effort.is_none()
            && !explicit_anthropic_thinking;

    Ok(TzCall {
        input: Input { system, messages },
        params,
        dynamic_tool_params,
        output_schema,
        extra_body,
        cache_pointers,
        anthropic_only_extras,
        openai_only_extras,
        lossy,
        disable_thinking_for_forced_tool,
        stream,
    })
}

/// SEC-INPUT-1（审计，P0-3 顺收）：`extra_body` Raw 透传的**拒绝名单**——这些顶层键会放大成本或篡改网关
/// 受控行为，绝不允许客户端经 extra-body 注入上游（绕过预算闸/路由/白名单）：
/// - `n` / `best_of`：服务端多生成候选 → N×/M× 成本放大；预算闸按单次估算，放大后超支不受控（同族「闸后放大」）；
/// - `model`：篡改上游实际模型 → 绕过入口白名单/路由/计价口径；
/// - `stream`：篡改流式模式 → 破坏网关流/非流分派与计量。
///
/// 注：`model`/`stream` 在 ingress convert（openai_chat）已作建模字段被吃掉、不入 Raw `extra`，此处为纵深防御
/// 兜底（模型结构若变更仍覆盖）；真正有牙的是 `n`/`best_of`（未建模 → 经 serde flatten 进 Raw）。
const EXTRA_BODY_DENY_KEYS: &[&str] = &["n", "best_of", "model", "stream"];

/// **仅 Anthropic 协议**上游认识的顶层参数：客户端（实测 claude CLI）随 Messages 请求原样带上，经入栈
/// `#[serde(flatten)] extra`（fflocore-ir convert/anthropic）落成 Raw 扩展节点。
///
/// 它们**不能**走 Raw 的常规出栈路径（无 scope 的 `ExtraBody::Always`）——那形态会被注入**链上任意**
/// provider：路由/failover 打到 OpenAI 协议上游（实测 nvidia）时被严校验整请求打回
/// `400 Validation: Unsupported parameter(s): context_management, output_config`，网关再泛化成 502
///（线上累计 600+ 次，横跨 deepseek-v4-flash-0731 / deepseek-v4-pro / deepseek-v4-flash / glm-5.2 /
/// claude-sonnet-5——客户端明明只是带了自家协议的合法参数，却整条链失败）。
///
/// 与 [`EXTRA_BODY_DENY_KEYS`] 的区别 = **条件丢弃 vs 无条件丢弃**：那份是安全闸（任何路由都不许透传，
/// 命中即弃 + lossy `Dropped`）；这份在 anthropic 协议路由上**完全合法、该原样透传**，只在非 anthropic
/// 目标上语义不可达。故不并入 DENY 名单，而是照 cache_control 的老路子——降级层只收集，去留由 `infer`
/// 侧 `merge_anthropic_only_extras` 按 anthropic 路由 scope 定（命中展开成 ModelProvider 形态、只发
/// anthropic provider；无 scope 弃置 + lossy `Unsupported`）。
///
/// **名单是「已证实」而非「全量」**——`MessagesRequest` 未建模的顶层字段都会落同一个 `extra`，本名单外
/// 的键仍走无 scope `Always`。新增键的判据 = **该参数在 Anthropic 官方 OpenAI 兼容面上不被支持**
/// （等价于「注入 OpenAI 协议上游必被拒」）：
/// - `context_management` / `output_config`：生产 400 报错原文直接点名这两个键。
/// - `inference_geo`：数据驻留地参数（`"us"` / `"global"`），官方文档明写「not available through the
///   OpenAI SDK compatibility endpoint」（platform.claude.com/docs/en/manage-claude/data-residency），
///   与上面两个同类；由 codex 独立复审指出、查证官方文档确认后补入。
const ANTHROPIC_ONLY_EXTRA_KEYS: &[&str] =
    &["context_management", "output_config", "inference_geo"];

/// **仅 OpenAI 协议**上游认识的顶层参数——[`ANTHROPIC_ONLY_EXTRA_KEYS`] 的镜像（#481 同族缺口的
/// Responses 入口侧收口）。客户端（实测 codex CLI，Responses 线**每请求恒带**，2026-08-10 本机捕获
/// 证实）原样带上，经入栈 `#[serde(flatten)] extra`（fflocore-ir convert/openai_responses）落成 Raw
/// 扩展节点。走无 scope `Always` 出栈会注入链上**任意** provider——anthropic 协议上游不识这些键，
/// 严校验直接 400（历史实例：deepseek-v4-pro 时代同形状故障）；收进本名单后由 `infer` 侧
/// `merge_openai_only_extras` 按 openai 路由 scope 定去留（命中展开 ModelProvider 形态、只发 openai
/// 协议 provider；无 scope 弃置 + lossy `Unsupported`）。
///
/// 入选判据 = **实测通过最严上游校验**（红相探针 2026-08-10：nvidia NIM 对同请求 400 点名
/// `include`/`reasoning`/`client_metadata`/`prompt_cache_key` 四键，**未点名** `store`——即它在其
/// OpenAI-schema 校验内）**且非 Anthropic 协议参数**（注入 anthropic 上游即 400，故仍须 scope 而非
/// Always）**且 TZ 无原生建模**（有原生建模的走类型化通道，如 `parallel_tool_calls` →
/// `DynamicToolParams`、`reasoning.effort` → `reasoning_effort`，见 codex 复审 PR #487——scope 路径
/// 只覆盖 `type=="openai"`，会在 openrouter 等 TZ 原生类型上丢语义）：
/// - `store`：平台侧持久化开关（codex 恒发 `false` ≡ OpenAI 默认值）。
///
/// **`prompt_cache_key` 有意不入名单**：nvidia 实测 400 点名它（schema 严校验 shim 也拒），任何
/// 转发形态都会把链上含 nvidia 的路由打红；且 cn shim 无 OpenAI 前缀缓存、转发零收益。客户端带的
/// 在 fflocore-ir convert/openai_responses **建模吸收**；网关自身的 opt-in org 级注入
/// （ADR 0019 D3 L1 `merge_prompt_cache_key`）是该键的既有管理面，风险由 per-org opt-in 圈定。
///
/// **名单是「已证实」而非「全量」**（与 anthropic 名单同款声明）：Responses 专属形状的
/// `reasoning`（→ 原生 `reasoning_effort`）/ `include` / `client_metadata` 已在 fflocore-ir
/// convert/openai_responses **建模吸收**、不落 Raw，不归本名单管。
const OPENAI_ONLY_EXTRA_KEYS: &[&str] = &["store"];

/// IR 扩展节点降级出栈（§2.5）：
/// - [`ExtKind::Raw`]：未建模顶层字段 → TZ `extra_body`（P2.0f）。其 object payload 的每个 `(键, 值)`
///   译为一条无 scope 的 `{"pointer":"/<键>","value":<值>}`（对应 TZ `ExtraBody::Always`，注入上游请求体顶层）。
///   命中 [`EXTRA_BODY_DENY_KEYS`] 的键丢弃（SEC-INPUT-1，防闸后放大/篡改）；命中
///   [`ANTHROPIC_ONLY_EXTRA_KEYS`] 的键**不进** `entries`（无 scope 会打到 OpenAI 协议上游 → 400），
///   改收进 `anthropic_only` 由 `infer` 按路由 scope 定去留。
/// - [`ExtKind::ThinkingBudget`]：→ TZ 原生 `chat_completion.thinking_budget_tokens`（W1，Task 4 填）。
/// - [`ExtKind::CacheControl`]：位置化 payload → 上游线 JSON Pointer（P2.3，[`lower_cache_control`]）；
///   去留由 `infer` 按路由 scope 决定，不在此并入 `extra_body`。
/// - [`ExtKind::EncryptedReasoning`]：加密思维链经 `IrReasoningNode`/`lower_reasoning`（W4）出栈，
///   不以扩展节点形态产生；此处不消费。
///
/// 纯收集 lossy（不发射）。空 → `extra_body=None`（零行为变更）。
// #487 起本函数 8 参（>clippy 默认 7）：参数面 = 「一路出栈里各自独立、去留由调用方 `infer` 按路由
// 作用域再定」的几摊收集器（cache 指针 / anthropic-only / openai-only / parallel_tool_calls / lossy），
// 聚成结构体只是把同一批字段换个地方写、并不减少耦合。同 ingress.rs / tenant_admin.rs 等处既有约定。
#[allow(clippy::too_many_arguments)]
fn lower_extensions(
    extensions: Vec<IrExtNode>,
    chat: &mut ChatCompletionInferenceParams,
    cache_ctx: &CacheCtx<'_>,
    cache_pointers: &mut Vec<(String, Value)>,
    anthropic_only: &mut Vec<(String, Value)>,
    openai_only: &mut Vec<(String, Value)>,
    parallel_tool_calls: &mut Option<bool>,
    lossy: &mut Vec<LossyMark>,
) -> Result<Option<Value>, KernelError> {
    let mut entries: Vec<Value> = Vec::new();
    let mut budget_set = false;
    let mut effort_set = false;
    for ext in extensions {
        match ext.kind {
            ExtKind::Raw => {
                if let Value::Object(map) = ext.payload {
                    for (key, value) in map {
                        // SEC-INPUT-1（P0-3 顺收）：`extra_body` Raw 透传是「预算闸后放大」缺口——命中拒绝名单
                        // 的键（成本放大 `n`/`best_of`、路由/模式篡改 `model`/`stream`，见 [`EXTRA_BODY_DENY_KEYS`]）
                        // 绝不注入上游，丢弃 + 记 lossy Dropped（可观测）。
                        if EXTRA_BODY_DENY_KEYS.contains(&key.as_str()) {
                            lossy.push(LossyMark {
                                node: ExtKind::Raw,
                                reason: LossyReason::Dropped,
                                detail: format!(
                                    "extra_body 键 `{key}` 在拒绝名单（防预算闸后成本放大/路由篡改），已丢弃"
                                ),
                            });
                            continue;
                        }
                        // 仅 anthropic 协议认识的顶层参数（`context_management` / `output_config` / `inference_geo`，见
                        // [`ANTHROPIC_ONLY_EXTRA_KEYS`]）：**顺序在 DENY 之后**——无条件丢弃优先，条件
                        // 丢弃兜后（名单若日后与 DENY 相交，安全闸恒赢）。这里只收集不判去留：anthropic
                        // 路由上它们合法该透传，非 anthropic 路由上注入即 400，判据在 `infer` 手里。
                        if ANTHROPIC_ONLY_EXTRA_KEYS.contains(&key.as_str()) {
                            anthropic_only.push((key, value));
                            continue;
                        }
                        // `parallel_tool_calls`（codex Responses 线恒发 `false`——非默认值、有真实
                        // 行为语义）：走 TZ 原生 `DynamicToolParams.parallel_tool_calls`（provider
                        // 中立，openrouter 等非 `type=="openai"` 的 TZ 原生类型也保语义；codex 复审
                        // PR #487 指出 scope 路径会在这类 provider 上静默丢约束）。非 bool 形状 →
                        // lossy `Unsupported`（客户端野值不值得杀请求，但要可观测）。
                        if key == "parallel_tool_calls" {
                            match value {
                                Value::Bool(b) => *parallel_tool_calls = Some(b),
                                other => lossy.push(LossyMark {
                                    node: ExtKind::Raw,
                                    reason: LossyReason::Unsupported,
                                    detail: format!("parallel_tool_calls 非 bool，弃置: {other}"),
                                }),
                            }
                            continue;
                        }
                        // 仅 OpenAI 协议认识的顶层参数（`store`，见 [`OPENAI_ONLY_EXTRA_KEYS`]）：
                        // anthropic 名单的镜像，同样只收集不判去留——openai 路由上合法该透传，
                        // anthropic 路由上注入即 400，判据在 `infer` 手里
                        // （`merge_openai_only_extras` × openai scope）。
                        if OPENAI_ONLY_EXTRA_KEYS.contains(&key.as_str()) {
                            openai_only.push((key, value));
                            continue;
                        }
                        entries.push(json!({
                            "pointer": format!("/{}", json_pointer_escape(&key)),
                            "value": value,
                        }));
                    }
                }
            }
            ExtKind::ThinkingBudget => {
                let was_set = budget_set;
                lower_thinking_budget(&ext.payload, &mut budget_set, chat, lossy)?;
                if !was_set
                    && matches!(
                        ext.payload.get("type").and_then(Value::as_str),
                        Some("disabled" | "adaptive")
                    )
                {
                    anthropic_only
                        .push(("thinking".to_string(), json!({"type": ext.payload["type"]})));
                }
            }
            ExtKind::ReasoningEffort => {
                lower_reasoning_effort(&ext.payload, &mut effort_set, chat, lossy)?;
            }
            ExtKind::CacheControl => {
                lower_cache_control(&ext.payload, cache_ctx, cache_pointers, lossy);
            }
            // 加密思维链经 IrReasoningNode/lower_reasoning（W4）出栈，不以扩展节点形态产生。
            ExtKind::EncryptedReasoning => {}
        }
    }
    Ok((!entries.is_empty()).then_some(Value::Array(entries)))
}

/// P2.3：cache_control 指针计算所需的出栈结构事实。
struct CacheCtx<'a> {
    /// system 是否出栈（TZ anthropic 把 `request.system` 串恒序列化为单元素块数组 → `/system/0`）。
    system_present: bool,
    /// 出栈工具数（`/tools/<i>` 上界；TZ 端 = 我方 additional_tools 序，无静态/provider 工具前缀）。
    tools_len: usize,
    /// `tool_choice=none` ⇒ TZ 整组不下发 tools，工具指针无处可落。
    tools_omitted: bool,
    /// IR item 下标 → 出栈线位置槽（[`lower_messages`] 同趟产出）。
    slots: &'a [Option<ItemSlot>],
}

/// 入栈位置化 payload（`{markers, system?{value,covers?}, tools?[{index,value}], items?[{item,part?,value,covers?}]}`，
/// 见 fflocore-ir convert/anthropic）→ 最终 Anthropic 线格式 JSON Pointer。
///
/// 指针精度即正确性：TZ `write_json_pointer_with_parent_creation` 对数组越界**报错杀请求**、对缺失
/// 容器造垃圾字段——故任何映射不确定的标记一律弃置并记 lossy `Downgraded`（绝不带病发射）。
/// `markers` 与捕获条目 `covers` 对账：差额 = 入栈侧未捕获（thinking 块 / 折叠 system 消息），同记 lossy。
fn lower_cache_control(
    payload: &Value,
    ctx: &CacheCtx<'_>,
    out: &mut Vec<(String, Value)>,
    lossy: &mut Vec<LossyMark>,
) {
    let markers = payload
        .get("markers")
        .and_then(Value::as_u64)
        .unwrap_or_default() as usize;
    let mut covered = 0usize;
    let mut skipped = 0usize;

    if let Some(sys) = payload.get("system") {
        let covers = sys.get("covers").and_then(Value::as_u64).unwrap_or(1) as usize;
        covered += covers;
        match (ctx.system_present, sys.get("value")) {
            (true, Some(v)) => out.push(("/system/0/cache_control".to_string(), v.clone())),
            // system 缺失（防御：捕获自 system blocks，出栈必有）或 payload 残缺。
            _ => skipped += covers,
        }
    }

    if let Some(tools) = payload.get("tools").and_then(Value::as_array) {
        for t in tools {
            covered += 1;
            let idx = t.get("index").and_then(Value::as_u64).map(|i| i as usize);
            match (ctx.tools_omitted, idx, t.get("value")) {
                (false, Some(i), Some(v)) if i < ctx.tools_len => {
                    out.push((format!("/tools/{i}/cache_control"), v.clone()));
                }
                // tool_choice=none 整组不下发 / 下标越界（防御）。
                _ => skipped += 1,
            }
        }
    }

    if let Some(items) = payload.get("items").and_then(Value::as_array) {
        for m in items {
            let covers = m.get("covers").and_then(Value::as_u64).unwrap_or(1) as usize;
            covered += covers;
            let slot = m
                .get("item")
                .and_then(Value::as_u64)
                .and_then(|i| ctx.slots.get(i as usize))
                .and_then(Option::as_ref);
            match (slot, m.get("value")) {
                // `part < len` 硬闸（codex 复核）：越界指针会被 TZ 报错杀整个请求，
                // 防御性降级为「弃置+lossy」（payload 为内部契约，此闸即纵深保险）。
                (Some(s), Some(v))
                    if m.get("part").and_then(Value::as_u64).unwrap_or(0) < s.len as u64 =>
                {
                    let part = m.get("part").and_then(Value::as_u64).unwrap_or(0) as usize;
                    out.push((
                        format!(
                            "/messages/{}/content/{}/cache_control",
                            s.group,
                            s.start + part
                        ),
                        v.clone(),
                    ));
                }
                // 槽位缺失（item 不产线内容/越界，防御）或 payload 残缺。
                _ => skipped += covers,
            }
        }
    }

    let uncaptured = markers.saturating_sub(covered);
    if uncaptured + skipped > 0 {
        lossy.push(LossyMark {
            node: ExtKind::CacheControl,
            reason: LossyReason::Downgraded,
            detail: format!(
                "cache_control 部分标记不可注入（入栈未捕获 {uncaptured} + 出栈位置不可达 {skipped}），已丢弃"
            ),
        });
    }
}

/// ThinkingBudget 扩展 → TZ 原生预算参数或 anthropic-only extra-body。
/// - `type=enabled`：`budget_tokens` 为有效 Anthropic 预算 → TZ 原生参数（首个生效）。
/// - `type=adaptive|disabled`：由调用方收进 anthropic-only `/thinking` 条目。
/// - 无 `type`：保留旧版 Gemini 等调用方的 budget-only 兼容语义。
/// - 非数字 → `Downgrade`（边界 typed 解析）；`> i32::MAX` → `Downgrade`（不静默截断）。
/// - 多个：首个生效，其余记 lossy `Downgraded`（入栈仅产一个；防御）。
fn lower_thinking_budget(
    payload: &Value,
    budget_set: &mut bool,
    chat: &mut ChatCompletionInferenceParams,
    lossy: &mut Vec<LossyMark>,
) -> Result<(), KernelError> {
    if *budget_set {
        lossy.push(LossyMark {
            node: ExtKind::ThinkingBudget,
            reason: LossyReason::Downgraded,
            detail: "多个 thinking_budget 扩展，仅首个生效".to_string(),
        });
        return Ok(());
    }
    let kind = match payload.get("type") {
        None => None,
        Some(Value::String(kind)) => Some(kind.as_str()),
        Some(v) => {
            return Err(KernelError::Downgrade(format!(
                "thinking_budget type 非字符串: {v}"
            )));
        }
    };
    match kind {
        Some("disabled" | "adaptive") => {
            if payload
                .get("budget_tokens")
                .is_some_and(|value| !value.is_null())
            {
                return Err(KernelError::Downgrade(format!(
                    "thinking type `{}` 不接受 budget_tokens",
                    kind.expect("matched thinking type")
                )));
            }
            *budget_set = true;
            Ok(())
        }
        Some("enabled") => {
            let Some(v) = payload.get("budget_tokens").filter(|v| !v.is_null()) else {
                return Err(KernelError::Downgrade(
                    "thinking type `enabled` requires budget_tokens".to_string(),
                ));
            };
            let n = v.as_u64().ok_or_else(|| {
                KernelError::Downgrade(format!("thinking_budget budget_tokens 非数字: {v}"))
            })?;
            if n < 1024 {
                return Err(KernelError::Downgrade(format!(
                    "thinking enabled budget_tokens 小于最小值 1024: {n}"
                )));
            }
            if let Some(max_tokens) = chat.max_tokens
                && n >= max_tokens as u64
            {
                return Err(KernelError::Downgrade(format!(
                    "thinking enabled budget_tokens ({n}) must be less than max_tokens ({max_tokens})"
                )));
            }
            if n > i32::MAX as u64 {
                return Err(KernelError::Downgrade(format!(
                    "thinking_budget budget_tokens 超出 i32 范围: {n}"
                )));
            }
            chat.thinking_budget_tokens = Some(n as i32);
            *budget_set = true;
            Ok(())
        }
        Some(other) => Err(KernelError::Downgrade(format!(
            "unsupported thinking type `{other}`"
        ))),
        None => match payload.get("budget_tokens") {
            None | Some(Value::Null) => Ok(()),
            Some(v) => {
                let n = v.as_u64().ok_or_else(|| {
                    KernelError::Downgrade(format!("thinking_budget budget_tokens 非数字: {v}"))
                })?;
                if n > i32::MAX as u64 {
                    return Err(KernelError::Downgrade(format!(
                        "thinking_budget budget_tokens 超出 i32 范围: {n}"
                    )));
                }
                chat.thinking_budget_tokens = Some(n as i32);
                *budget_set = true;
                Ok(())
            }
        },
    }
}

/// [`ExtKind::ReasoningEffort`]（OpenAI Responses `reasoning.effort`）→ TZ 原生
/// `chat_completion.reasoning_effort`（跨协议参数，TZ 各协议出栈端各按本协议拼写下发）。
/// 与 [`lower_thinking_budget`] 全同款：入栈 convert 保证 payload 形状（`{"effort": "<str>"}`），
/// 类型兜底仍报 Downgrade（防日后新增生产端破坏契约）；重复扩展仅首个生效 + lossy `Downgraded`。
/// TZ 端 variant 默认值只在请求未带时回填（`inference_params.rs` merge 语义），客户端值天然优先。
fn lower_reasoning_effort(
    payload: &Value,
    effort_set: &mut bool,
    chat: &mut ChatCompletionInferenceParams,
    lossy: &mut Vec<LossyMark>,
) -> Result<(), KernelError> {
    if *effort_set {
        lossy.push(LossyMark {
            node: ExtKind::ReasoningEffort,
            reason: LossyReason::Downgraded,
            detail: "多个 reasoning_effort 扩展，仅首个生效".to_string(),
        });
        return Ok(());
    }
    match payload.get("effort") {
        None | Some(Value::Null) => Ok(()),
        Some(v) => {
            let s = v.as_str().ok_or_else(|| {
                KernelError::Downgrade(format!("reasoning_effort effort 非字符串: {v}"))
            })?;
            chat.reasoning_effort = Some(s.to_string());
            *effort_set = true;
            Ok(())
        }
    }
}

/// RFC 6901 JSON Pointer 转义：`~`→`~0`、`/`→`~1`（顺序不可反，先 `~` 后 `/`）。
/// `pub(crate)`：`infer` 侧 `merge_anthropic_only_extras` 由键现造指针，与本模块共用同一套转义。
pub(crate) fn json_pointer_escape(s: &str) -> String {
    s.replace('~', "~0").replace('/', "~1")
}

/// P2.3：IR item → 出栈线位置槽。`group` = TZ 消息下标（消息级 1:1 直达 Anthropic 线，TZ 不并不丢）；
/// `start` = 该项首块在消息内的**线宽**偏移。线宽 ≠ 内容块数：`Thought` 在 Anthropic 线上是 0/1 块
///（text→thinking、仅 signature→redacted_thinking、全无→丢，TZ `from_content_block` 实证），其余恒 1。
struct ItemSlot {
    group: usize,
    start: usize,
    /// 该项的线宽（块数，`part` 的硬上界）。错误指针会被 TZ 报错**杀整个请求**——
    /// payload 虽是自家内部契约，仍设此闸把「越界注入」降级为「弃置+lossy」（防御纵深）。
    len: usize,
}

/// 分组中间态：TZ 消息 + 累计线宽（[`ItemSlot::start`] 的来源）。
struct Group {
    role: TzRole,
    content: Vec<InputMessageContent>,
    wire_len: usize,
}

/// IR 输入序列 → TZ 消息序列 + 逐项线位置槽（与分组**同趟**产出，所映即所发）：
/// - System 角色消息的文本并入 `system_text`（IR 规范态把 system 放在 `instructions`；此处兜底容错）。
/// - 其余项映射为「(TZ 角色, 内容块)」，再把**相邻同角色**合并为一条消息（对 TZ / 各 provider 更友好）。
/// - `ToolCall` / `Reasoning` 归 assistant；`ToolResult` 归 user（OpenAI 约定）。
/// - 槽位 `None` = 该项不产线内容（system 并入 / redacted reasoning），cache_control 标记不可达。
fn lower_messages(
    items: Vec<IrInputItem>,
    system_text: &mut Option<String>,
) -> Result<(Vec<InputMessage>, Vec<Option<ItemSlot>>), KernelError> {
    // 预扫 tool_call 的 id → name，供 ToolResult 回填 TZ `ToolResult` 必填的 `name`
    //（OpenAI 工具结果只带 tool_call_id、不带 name）。
    let mut tool_names: HashMap<String, String> = HashMap::new();
    for item in &items {
        if let IrInputItem::ToolCall { id, name, .. } = item {
            tool_names.insert(id.clone(), name.clone());
        }
    }

    let mut grouped: Vec<Group> = Vec::new();
    let mut slots: Vec<Option<ItemSlot>> = Vec::with_capacity(items.len());
    for item in items {
        let slot = match item {
            IrInputItem::Message { role, content } => match role {
                IrRole::System => {
                    merge_system(system_text, flatten_text(&content));
                    None
                }
                IrRole::Assistant => {
                    push_grouped(&mut grouped, TzRole::Assistant, lower_content(content)?)
                }
                // User 与（非规范的）Tool 角色消息都归 user。
                IrRole::User | IrRole::Tool => {
                    push_grouped(&mut grouped, TzRole::User, lower_content(content)?)
                }
            },
            IrInputItem::ToolCall {
                id,
                name,
                arguments,
            } => {
                let block = InputMessageContent::ToolCall(ToolCallWrapper::ToolCall(ToolCall {
                    id,
                    name,
                    arguments: args_to_string(&arguments),
                }));
                push_grouped(&mut grouped, TzRole::Assistant, vec![block])
            }
            IrInputItem::ToolResult { call_id, content } => {
                let name = tool_names.get(&call_id).cloned().unwrap_or_default();
                // TZ `ToolResult.result` 是**纯 String**（其 Anthropic provider 也只在 tool_result 内发一个
                // text 块）⇒ 多模态在 tool_result **内部**无法表达。改前 `flatten_text` 只取 Text 分片，
                // 图像等非文本分片**静默蒸发**（无错、无 warn、无 lossy）——违 §2.1「lossy 不静默」，
                // 且「工具回传截图」正是 agentic 识图的主路径。
                //
                // 改为：非文本分片拆成**同一条 user 消息里紧随 tool_result 的独立内容块**。线上即
                // `[{type:tool_result,…},{type:image,…}]`（Anthropic 规范允许的形态）；OpenAI 系
                // provider 则自然拆成「tool 消息 + 随后的 user 图像消息」。
                //
                // 落在**出栈收口**而非各入口适配器：四协议一处覆盖（chat / responses 线的 tool 消息同样
                // 能带图），且 IR 保持「工具结果里确有一张图」的无损表示，降级取舍只发生在这一层。
                // 仍不可表达的字节 / Blob（ImageBytes / Audio / File，P1.6 未实装）由 `lower_content`
                // 显式报错——与它们出现在普通消息里的行为一致，同样不静默丢。
                let (text_parts, rich_parts): (Vec<_>, Vec<_>) = content
                    .into_iter()
                    .partition(|p| matches!(p, IrContentPart::Text { .. }));
                let mut blocks = vec![InputMessageContent::ToolResult(ToolResult {
                    name,
                    result: flatten_text(&text_parts),
                    id: call_id,
                })];
                blocks.extend(lower_content(rich_parts)?);
                push_grouped(&mut grouped, TzRole::User, blocks)
            }
            IrInputItem::Reasoning(node) => {
                // 已被 P1.4 策略表剥离（redacted）的历史 reasoning：不出栈、不回传（lower_reasoning → None）。
                if let Some(block) = lower_reasoning(node) {
                    push_grouped(&mut grouped, TzRole::Assistant, vec![block]);
                }
                // cache_control 不挂 reasoning（Anthropic 不允许、入栈不捕获）→ 槽位恒 None。
                None
            }
        };
        slots.push(slot);
    }

    let messages = grouped
        .into_iter()
        .map(|g| InputMessage {
            role: g.role,
            content: g.content,
        })
        .collect();
    Ok((messages, slots))
}

/// 内容块的 Anthropic 线宽（TZ `from_content_block` 的字节级事实，P2.3 槽位算偏移用）。
fn wire_width(c: &InputMessageContent) -> usize {
    match c {
        // text→thinking（1）、仅 signature→redacted_thinking（1）、全无→丢（0）。
        InputMessageContent::Thought(t) => usize::from(t.text.is_some() || t.signature.is_some()),
        _ => 1,
    }
}

/// 把一组内容块追加到分组序列：与上一条同角色则合并，否则新起一条。空内容不产生消息。
/// 返回该组块的线位置槽（组下标 + 追加前的线宽偏移）；空内容 → `None`。
fn push_grouped(
    grouped: &mut Vec<Group>,
    role: TzRole,
    mut content: Vec<InputMessageContent>,
) -> Option<ItemSlot> {
    if content.is_empty() {
        return None;
    }
    let add: usize = content.iter().map(wire_width).sum();
    let last_idx = grouped.len().saturating_sub(1);
    if let Some(last) = grouped.last_mut()
        && last.role == role
    {
        let slot = ItemSlot {
            group: last_idx,
            start: last.wire_len,
            len: add,
        };
        last.content.append(&mut content);
        last.wire_len += add;
        return Some(slot);
    }
    grouped.push(Group {
        role,
        content,
        wire_len: add,
    });
    Some(ItemSlot {
        group: grouped.len() - 1,
        start: 0,
        len: add,
    })
}

/// IR 内容分片 → TZ 内容块。
fn lower_content(parts: Vec<IrContentPart>) -> Result<Vec<InputMessageContent>, KernelError> {
    parts.into_iter().map(lower_content_part).collect()
}

fn lower_content_part(part: IrContentPart) -> Result<InputMessageContent, KernelError> {
    match part {
        IrContentPart::Text { text } => Ok(InputMessageContent::Text(Text { text })),
        IrContentPart::ImageUrl { url, detail } => {
            // 不变式（最后一道防线）：`data:` URI **绝不**可以落 TZ `File::Url`——TZ 会对它发 HTTP GET，
            // reqwest 直接 `BadScheme` → 整轮推理失败 → 客户端收 502「上游推理暂不可用」并被 SDK 当上游
            // 故障退避重试到耗尽。入栈处 `IrContentPart::from_image_url` 已把 `data:…;base64,…` 分流到
            // `ImageBase64`；能走到这里的只剩**解析不了**的 data URI（非 base64 编码如
            // `data:image/svg+xml,%3Csvg…`、或 `;base64` 前混入空格）——那是客户端输入问题，报
            // `Downgrade`（→ 400 invalid_request，见 ingress/error.rs）而不是让它伪装成上游故障。
            if url
                .as_bytes()
                .get(..5)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"data:"))
            {
                return Err(KernelError::Downgrade(
                    "内联 data: URI 图像须是 `data:<mime>;base64,<载荷>` 形态（非 base64 编码的 data URI 不支持）"
                        .to_string(),
                ));
            }
            // 由我们自己的原语构造 TZ `File`（其 `url::Url` / `MediaType` / `Detail` 未经 core 公开
            // re-export，且 `Detail` 为 lowercase 枚举，正好吃 IR 的 "low"/"high"/"auto"）。
            let mut v = json!({ "file_type": "url", "url": url });
            if let Some(d) = detail {
                v["detail"] = Value::String(d);
            }
            let file: File = serde_json::from_value(v)
                .map_err(|e| KernelError::Downgrade(format!("image_url 出栈失败: {e}")))?;
            Ok(InputMessageContent::File(file))
        }
        // 内联 base64 图像 → TZ `File::Base64`：`LazyFile::Base64` 既不触网也不下载，各 provider
        // 自行重编码（OpenAI 系 → `data:` URI、Anthropic → `source.base64`）。**不**能走上面的
        // `file_type=url` 分支——那条 TZ 会去 GET 这个 URL，喂 `data:` URI 必然整请求失败。
        //
        // ⚠️ 运行期前提：TZ 对**任何** `File` 输入（Url / Base64 皆然）都要求配置 `[object_storage]`，
        // 否则在 `into_lazy_resolved_input_message` 就地 `ObjectStoreUnconfigured`（→ 502）。FFLO 不做
        // 观测性文件留存，故活配置里须显式写 `[object_storage] type = "disabled"`（见 config/providers*.toml）。
        IrContentPart::ImageBase64 { mime, data, detail } => {
            let mut v = json!({ "file_type": "base64", "data": data });
            // 空 mime = 客户端未给：省略字段让 TZ 按魔数嗅探（`Base64File::new` 的 infer 分支）。
            if !mime.is_empty() {
                v["mime_type"] = Value::String(mime);
            }
            if let Some(d) = detail {
                v["detail"] = Value::String(d);
            }
            let file: File = serde_json::from_value(v)
                .map_err(|e| KernelError::Downgrade(format!("内联 base64 图像出栈失败: {e}")))?;
            Ok(InputMessageContent::File(file))
        }
        // 字节 / Blob 多模态依赖对象存储卸载（P1.6 仅建模未实装）：显式报错，不静默丢。
        IrContentPart::ImageBytes { .. }
        | IrContentPart::Audio { .. }
        | IrContentPart::File { .. } => Err(KernelError::Downgrade(
            "多模态字节 / Blob 出栈依赖对象存储卸载（P1.6 仅建模、未实装）".to_string(),
        )),
    }
}

/// IR reasoning 一等节点 → TZ `Thought`；**已被 P1.4 策略剥离（`redacted`）则返回 `None`、不出栈**。
///
/// `provider_type` 置为来源 provider：TZ 据此在目标 provider 匹配时保留、否则 warn 后丢弃（§2.4），
/// 故来源未知（如规范线把 `reasoning_content` 标为 `unknown`）时对任何真实 provider 都不会回传——
/// 正是「来源未知默认 strip」的安全侧。FFLO 自有的 per-provider keep/strip 策略表见
/// `fflocore_ir::reasoning`（P1.4，在 `infer` 出栈前已施加）。
fn lower_reasoning(node: IrReasoningNode) -> Option<InputMessageContent> {
    // P1.4：被策略表剥离的历史 reasoning 不回传任何 Thought（#27946 的字节级效果）。
    if node.redacted {
        return None;
    }
    let IrReasoningNode {
        text,
        encrypted,
        signature,
        origin_provider,
        redacted: _,
    } = node;

    // W4：TZ 三 provider（OpenAI Responses / Anthropic redacted / OpenRouter）多轮回传均从 `Thought.signature`
    // 取加密/签名**数据**；OpenRouter 额外要 `extra_data.encrypted==true`（bool）才按加密重建、否则误当明文
    // reasoning（content.rs:243 注释 + openrouter.rs `is_encrypted` / responses.rs:1014 / anthropic.rs:836）。
    // IR 两字段按来源承载不同语义，故按 (signature, encrypted) 分派出栈：
    let (tz_signature, extra_data) = match (signature, encrypted) {
        // Anthropic thinking：仅 signature（签名），无加密标志。
        (sig @ Some(_), None) => (sig, None),
        // OpenAI o 系列入栈：原始加密数据落 `encrypted`、无 signature → 数据移入 signature + 标 encrypted。
        (None, Some(data)) => (Some(data), Some(json!({ "encrypted": true }))),
        // OpenRouter 回传：lift 把 `Thought.signature`(数据)→IR.signature、`extra_data`(flag 对象)→IR.encrypted(串)。
        // 数据已在 signature；把 encrypted 串**解析回** extra_data 对象（保 `encrypted:true` bool + format），
        // 否则 OpenRouter `is_encrypted` 读不到 → 误重建为明文 reasoning（codex P1）。非对象则兜底标 encrypted。
        (Some(sig), Some(enc)) => {
            let extra = serde_json::from_str::<Value>(&enc)
                .ok()
                .filter(|v| v.is_object())
                .unwrap_or_else(|| json!({ "encrypted": true }));
            (Some(sig), Some(extra))
        }
        // 纯明文 reasoning（DeepSeek-thinking 等）：text 已单独透传，无 signature/extra_data。
        (None, None) => (None, None),
    };

    // `ORIGIN_ANY` 哨兵 → `provider_type=None`：TZ 语义「无 provider_type 的 Thought 对所有 provider
    // 通用」，不被模型层 provider 过滤丢弃。由 `reasoning::ensure_tool_call_thinking` 的 chat 族归一化
    // 产生（wire 无 origin、上游却要求回传 reasoning_content 的场景），其余 origin 一律照旧按来源打标。
    let provider_type = (origin_provider.0 != ORIGIN_ANY).then_some(origin_provider.0);

    Some(InputMessageContent::Thought(Thought {
        text,
        signature: tz_signature,
        summary: None,
        provider_type,
        extra_data,
    }))
}

/// IR 采样参数 → TZ chat-completion 参数（缺省不覆盖 provider 默认）。
fn lower_sampling(s: &SamplingParams, p: &mut ChatCompletionInferenceParams) {
    p.temperature = s.temperature;
    p.top_p = s.top_p;
    p.max_tokens = s.max_tokens;
    if !s.stop.is_empty() {
        p.stop_sequences = Some(s.stop.clone());
    }
}

/// IR 响应格式 → TZ `json_mode` + 可选 `output_schema`。
fn lower_response_format(
    rf: ResponseFormat,
    p: &mut ChatCompletionInferenceParams,
) -> Option<Value> {
    match rf {
        ResponseFormat::Text => None,
        ResponseFormat::JsonObject => {
            p.json_mode = Some(JsonMode::On);
            None
        }
        ResponseFormat::JsonSchema { schema, strict } => {
            p.json_mode = Some(if strict.unwrap_or(false) {
                JsonMode::Strict
            } else {
                JsonMode::On
            });
            Some(schema)
        }
    }
}

/// IR 工具 + 工具选择 → `DynamicToolParams` 的 JSON 线格式。无工具且选择为 Auto 时返回 `None`（用 TZ 默认）。
fn lower_tools(tools: &[IrTool], choice: &IrToolChoice) -> Option<Value> {
    let has_choice = !matches!(choice, IrToolChoice::Auto);
    if tools.is_empty() && !has_choice {
        return None;
    }

    let mut dtp = serde_json::Map::new();
    if !tools.is_empty() {
        // TZ `Tool::Function`（tag `type="function"`）：description 必填（IR 缺省补空串）、parameters 为 JSON Schema。
        let additional: Vec<Value> = tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "name": t.name,
                    "description": t.description.clone().unwrap_or_default(),
                    "parameters": t.parameters,
                    // P1.3 官方 opt-in 语义：strict 原样透传（TZ FunctionTool.strict，缺省 false）。
                    // TZ 自身的参数校验本就非致命（校验失败丢 parsed、保 raw，kernel lift 已显式回退
                    // raw_arguments）；此字段决定的是发给支持 strict 的上游时是否要求其严格模式。
                    "strict": t.strict,
                })
            })
            .collect();
        dtp.insert("additional_tools".to_string(), Value::Array(additional));
    }
    // TZ `ToolChoice`（rename_all = "lowercase"；`Specific` 为元组变体 → `{"specific": name}`）。
    let tc = match choice {
        IrToolChoice::Auto => None,
        IrToolChoice::None => Some(json!("none")),
        IrToolChoice::Required => Some(json!("required")),
        IrToolChoice::Named(name) => Some(json!({ "specific": name })),
    };
    if let Some(tc) = tc {
        dtp.insert("tool_choice".to_string(), tc);
    }
    Some(Value::Object(dtp))
}

/// IR `ToolCall.arguments`（`Value`）→ TZ `ToolCall.arguments`（JSON 字符串）。
fn args_to_string(v: &Value) -> String {
    match v {
        // 已是字符串则原样（避免给 JSON 串再裹一层引号）。
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// 取内容分片里的文本并拼接（用于 system 并入 / 工具结果文本化）。非文本分片此处忽略。
fn flatten_text(parts: &[IrContentPart]) -> String {
    parts
        .iter()
        .filter_map(|p| match p {
            IrContentPart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 把一段文本并入 system（已有则换行追加）。
fn merge_system(system_text: &mut Option<String>, addition: String) {
    if addition.is_empty() {
        return;
    }
    match system_text {
        Some(existing) => {
            existing.push('\n');
            existing.push_str(&addition);
        }
        None => *system_text = Some(addition),
    }
}

#[cfg(test)]
mod tests {
    //! 降级出栈是「IR 边界错则全链路返工」的最后一道闸（与 ir.rs 的往返测对称）：这里**不**起 TZ runtime，
    //! 只对纯函数 `ir_to_tz` 断言 IR→TZ 的字段级映射，快、稳、可在 CI 常驻。
    use super::*;
    use fflocore_types::ProviderId;

    fn user_text(text: &str) -> IrInputItem {
        IrInputItem::Message {
            role: IrRole::User,
            content: vec![IrContentPart::Text { text: text.into() }],
        }
    }

    // ───────────────────── P2.0f：extra-body 透传 ─────────────────────

    #[test]
    fn raw_extension_lowers_to_extra_body_accepted_by_tz() {
        let ir = IrRequest {
            input: vec![user_text("hi")],
            extensions: vec![IrExtNode {
                kind: ExtKind::Raw,
                payload: json!({"chat_template_kwargs": {"thinking": false}}),
            }],
            ..Default::default()
        };
        let tz = ir_to_tz(ir).expect("降级");
        let eb = tz.extra_body.expect("Raw 扩展应产 extra_body");
        assert_eq!(
            eb,
            json!([{"pointer": "/chat_template_kwargs", "value": {"thinking": false}}]),
            "每个未建模顶层键 → 一条无 scope 的 {{pointer,value}}"
        );
        // 关键硬证：该线格式须能被 TZ 的 `UnfilteredInferenceExtraBody` 接受
        //（即 `infer` 边界 `from_value` 不会失败、出栈合法）。
        let parsed: tensorzero_core::inference::types::extra_body::UnfilteredInferenceExtraBody =
            serde_json::from_value(eb).expect("TZ 应接受该 extra_body 线格式");
        assert!(!parsed.is_empty(), "应有一条 extra_body 项");
    }

    #[test]
    fn raw_extension_denies_cost_amplifying_keys() {
        // SEC-INPUT-1（P0-3 顺收）：`extra_body` Raw 透传是「预算闸后放大」缺口——`n`/`best_of` 令服务端
        // 多生成放大成本（闸按单次估算，放大后超支不受控），`model`/`stream` 篡改路由/模式。拒绝名单命中即
        // 丢弃、不透传上游、记 lossy Dropped；良性 provider 专有键（如 chat_template_kwargs）照常透传。
        let ir = IrRequest {
            input: vec![user_text("hi")],
            extensions: vec![IrExtNode {
                kind: ExtKind::Raw,
                payload: json!({
                    "n": 8,
                    "best_of": 16,
                    "model": "gpt-4o-mini",
                    "stream": true,
                    "chat_template_kwargs": {"thinking": false}
                }),
            }],
            ..Default::default()
        };
        let tz = ir_to_tz(ir).expect("降级");
        let eb = tz.extra_body.expect("良性键仍应产 extra_body");
        assert_eq!(
            eb,
            json!([{"pointer": "/chat_template_kwargs", "value": {"thinking": false}}]),
            "拒绝名单键（n/best_of/model/stream）全被丢弃，仅良性键透传上游"
        );
        let dropped = tz
            .lossy
            .iter()
            .filter(|m| m.node == ExtKind::Raw && m.reason == LossyReason::Dropped)
            .count();
        assert_eq!(dropped, 4, "4 个拒绝键各记一条 Dropped lossy（可观测）");
    }

    #[test]
    fn anthropic_only_keys_diverted_from_unscoped_extra_body() {
        // 线上 502 根因：claude CLI 带的 `context_management`/`output_config` 经 Raw 出栈成**无 scope**
        // 的 Always 条目 → 注入链上任意 provider → OpenAI 协议上游（nvidia）严校验
        // `400 Unsupported parameter(s)` → 网关 502。降级层的职责是把它们**分流出 entries**、只收集，
        // 去留交 `infer` 按 anthropic scope 定（此处不判、不丢、不记 lossy）。
        let ir = IrRequest {
            input: vec![user_text("hi")],
            extensions: vec![IrExtNode {
                kind: ExtKind::Raw,
                payload: json!({
                    "context_management": {"edits": [{"type": "clear_tool_uses_20250919"}]},
                    "output_config": {"effort": "low"},
                    "chat_template_kwargs": {"thinking": false}
                }),
            }],
            ..Default::default()
        };
        let tz = ir_to_tz(ir).expect("降级");
        assert_eq!(
            tz.extra_body,
            Some(json!([{"pointer": "/chat_template_kwargs", "value": {"thinking": false}}])),
            "anthropic 专属键绝不进无 scope entries；不在名单的未建模键照走原路径（不误伤）"
        );
        assert_eq!(
            tz.anthropic_only_extras,
            vec![
                (
                    "context_management".to_string(),
                    json!({"edits": [{"type": "clear_tool_uses_20250919"}]})
                ),
                ("output_config".to_string(), json!({"effort": "low"})),
            ],
            "两个键原值收进 anthropic_only_extras（键序 = payload 遍历序）"
        );
        assert!(
            tz.lossy.is_empty(),
            "降级层只收集不定去留 → 此处不记 lossy（记与不记由 infer 按 scope 判）"
        );
    }

    #[test]
    fn no_raw_extension_yields_no_extra_body() {
        let ir = IrRequest {
            input: vec![user_text("hi")],
            ..Default::default()
        };
        assert!(
            ir_to_tz(ir).expect("降级").extra_body.is_none(),
            "无扩展 → 无 extra_body（零行为变更）"
        );
    }

    #[test]
    fn no_extension_yields_empty_lossy() {
        let ir = IrRequest {
            input: vec![user_text("hi")],
            ..Default::default()
        };
        let tz = ir_to_tz(ir).expect("降级");
        assert!(tz.lossy.is_empty(), "无扩展 → 无 lossy（零行为变更）");
        assert!(tz.extra_body.is_none());
    }

    #[test]
    fn thinking_budget_lowers_to_tz_param() {
        let ir = IrRequest {
            input: vec![user_text("hi")],
            extensions: vec![IrExtNode {
                kind: ExtKind::ThinkingBudget,
                payload: json!({"budget_tokens": 2048}),
            }],
            ..Default::default()
        };
        let tz = ir_to_tz(ir).expect("降级");
        assert_eq!(
            tz.params.chat_completion.thinking_budget_tokens,
            Some(2048),
            "thinking_budget → TZ 原生字段"
        );
        assert!(tz.lossy.is_empty());
        assert!(tz.extra_body.is_none(), "ThinkingBudget 不进 extra_body");
    }

    #[test]
    fn anthropic_thinking_modes_lower_to_scoped_extra_body() {
        for kind in ["disabled", "adaptive"] {
            let ir = IrRequest {
                input: vec![user_text("hi")],
                extensions: vec![IrExtNode {
                    kind: ExtKind::ThinkingBudget,
                    payload: json!({"type": kind, "budget_tokens": null}),
                }],
                ..Default::default()
            };
            let tz = ir_to_tz(ir).expect("降级");
            assert_eq!(
                tz.anthropic_only_extras,
                vec![("thinking".to_string(), json!({"type": kind}))],
                "{kind} 必须保留为 Anthropic-only thinking 配置"
            );
            assert!(!tz.disable_thinking_for_forced_tool);
        }
    }

    /// 构造「有工具 + 指定 tool_choice（+ 可选 thinking 预算）」的降级产物。
    fn tz_with_choice(choice: IrToolChoice, budget: Option<i64>) -> TzCall {
        let ir = IrRequest {
            input: vec![user_text("hi")],
            tools: vec![IrTool {
                name: "add".into(),
                description: None,
                parameters: json!({"type": "object"}),
                strict: false,
            }],
            tool_choice: choice,
            extensions: budget
                .map(|b| {
                    vec![IrExtNode {
                        kind: ExtKind::ThinkingBudget,
                        payload: json!({ "budget_tokens": b }),
                    }]
                })
                .unwrap_or_default(),
            ..Default::default()
        };
        ir_to_tz(ir).expect("降级")
    }

    #[test]
    fn forced_tool_choice_without_thinking_requests_thinking_disabled() {
        // Anthropic 协议不变式：required/specific 与 thinking 不共存。客户端强制指定工具、又没要
        // thinking ⇒ 记下「该关 thinking」，供 infer 按 anthropic scope 注入（默认开 thinking 的
        // 上游如 deepseek-v4-flash 否则直接 400 → 网关 502）。
        assert!(
            tz_with_choice(IrToolChoice::Named("add".into()), None)
                .disable_thinking_for_forced_tool,
            "specific 工具"
        );
        assert!(
            tz_with_choice(IrToolChoice::Required, None).disable_thinking_for_forced_tool,
            "required"
        );
    }

    #[test]
    fn non_forced_or_explicit_thinking_leaves_thinking_alone() {
        // 不强制指定 → 与不变式无关，绝不动上游 thinking（auto/none 本就合法）。
        assert!(
            !tz_with_choice(IrToolChoice::Auto, None).disable_thinking_for_forced_tool,
            "auto"
        );
        assert!(
            !tz_with_choice(IrToolChoice::None, None).disable_thinking_for_forced_tool,
            "none"
        );
        // 客户端**显式**要了 thinking + 强制指定 = 两条都明确的真冲突，不替它拍板关 thinking。
        assert!(
            !tz_with_choice(IrToolChoice::Named("add".into()), Some(2048))
                .disable_thinking_for_forced_tool,
            "显式 thinking 预算在场"
        );
        // 边界：带了 ThinkingBudget 节点但预算为 null（no-op，TZ 侧不会填 thinking）——仍按「没要
        // thinking」处理，否则这类请求会漏掉注入、继续 400。
        assert!(
            tz_with_choice(IrToolChoice::Named("add".into()), None)
                .disable_thinking_for_forced_tool,
        );
        let ir = IrRequest {
            input: vec![user_text("hi")],
            tool_choice: IrToolChoice::Named("add".into()),
            extensions: vec![IrExtNode {
                kind: ExtKind::ThinkingBudget,
                payload: json!({"budget_tokens": null}),
            }],
            ..Default::default()
        };
        assert!(
            ir_to_tz(ir).expect("降级").disable_thinking_for_forced_tool,
            "budget=null 是 no-op，等同没要 thinking"
        );
    }

    #[test]
    fn thinking_budget_null_is_noop() {
        // thinking 启用但未给预算（Anthropic 可产 {"budget_tokens": null}）→ 无可透传、非错误。
        let ir = IrRequest {
            input: vec![user_text("hi")],
            extensions: vec![IrExtNode {
                kind: ExtKind::ThinkingBudget,
                payload: json!({"budget_tokens": null}),
            }],
            ..Default::default()
        };
        let tz = ir_to_tz(ir).expect("降级");
        assert_eq!(tz.params.chat_completion.thinking_budget_tokens, None);
        assert!(tz.lossy.is_empty());
    }

    #[test]
    fn explicit_enabled_thinking_without_budget_is_rejected() {
        let ir = IrRequest {
            input: vec![user_text("hi")],
            sampling: SamplingParams {
                max_tokens: Some(2048),
                ..Default::default()
            },
            extensions: vec![IrExtNode {
                kind: ExtKind::ThinkingBudget,
                payload: json!({"type": "enabled", "budget_tokens": null}),
            }],
            ..Default::default()
        };
        assert!(matches!(
            ir_to_tz(ir),
            Err(KernelError::Downgrade(message)) if message.contains("requires budget_tokens")
        ));
    }

    #[test]
    fn thinking_budget_overflow_is_downgrade_error() {
        let ir = IrRequest {
            input: vec![user_text("hi")],
            extensions: vec![IrExtNode {
                kind: ExtKind::ThinkingBudget,
                payload: json!({"budget_tokens": (i32::MAX as u64) + 1}),
            }],
            ..Default::default()
        };
        assert!(
            matches!(ir_to_tz(ir), Err(KernelError::Downgrade(_))),
            "> i32::MAX 显式报错、不静默截断"
        );
    }

    #[test]
    fn thinking_budget_non_numeric_is_downgrade_error() {
        let ir = IrRequest {
            input: vec![user_text("hi")],
            extensions: vec![IrExtNode {
                kind: ExtKind::ThinkingBudget,
                payload: json!({"budget_tokens": "lots"}),
            }],
            ..Default::default()
        };
        assert!(matches!(ir_to_tz(ir), Err(KernelError::Downgrade(_))));
    }

    #[test]
    fn multiple_thinking_budget_first_wins_rest_lossy() {
        let ir = IrRequest {
            input: vec![user_text("hi")],
            extensions: vec![
                IrExtNode {
                    kind: ExtKind::ThinkingBudget,
                    payload: json!({"budget_tokens": 1024}),
                },
                IrExtNode {
                    kind: ExtKind::ThinkingBudget,
                    payload: json!({"budget_tokens": 4096}),
                },
            ],
            ..Default::default()
        };
        let tz = ir_to_tz(ir).expect("降级");
        assert_eq!(
            tz.params.chat_completion.thinking_budget_tokens,
            Some(1024),
            "首个生效"
        );
        assert_eq!(tz.lossy.len(), 1);
        assert_eq!(tz.lossy[0].node, ExtKind::ThinkingBudget);
        assert_eq!(tz.lossy[0].reason, LossyReason::Downgraded);
    }

    // ───────────────────── P2.3：cache_control 指针计算 ─────────────────────

    #[test]
    fn cache_control_without_positions_downgraded_lossy() {
        // 仅总数无坐标（如标记全在 thinking 块/折叠 system 消息上）→ 零指针 + 一条 Downgraded。
        let ir = IrRequest {
            input: vec![user_text("hi")],
            extensions: vec![IrExtNode {
                kind: ExtKind::CacheControl,
                payload: json!({"markers": 2}),
            }],
            ..Default::default()
        };
        let tz = ir_to_tz(ir).expect("降级");
        assert!(tz.cache_pointers.is_empty(), "无坐标 → 无指针");
        assert_eq!(tz.lossy.len(), 1);
        assert_eq!(tz.lossy[0].node, ExtKind::CacheControl);
        assert_eq!(tz.lossy[0].reason, LossyReason::Downgraded);
        assert!(
            tz.extra_body.is_none(),
            "cache 指针不在降级层进 extra_body（去留由 infer 按 scope 定）"
        );
    }

    #[test]
    fn cache_pointers_full_mapping_system_tools_messages() {
        // system + 工具 + 消息三类指针端到端：消息侧覆盖「相邻同角色合并」（两个 user 项并组，
        // 第二项 part 偏移叠加）与 tool 环（ToolCall/ToolResult 单块项）。
        let ir = IrRequest {
            instructions: Some("sys".into()),
            input: vec![
                user_text("t0"), // item0 → 组0 起点0（2 块：t0 与下一项合并）
                user_text("t1"), // item1 → 组0 起点1（标记 part=0 → /messages/0/content/1）
                IrInputItem::ToolCall {
                    id: "c1".into(),
                    name: "f".into(),
                    arguments: json!({}),
                }, // item2 → 组1 起点0
                IrInputItem::ToolResult {
                    call_id: "c1".into(),
                    content: vec![IrContentPart::Text { text: "r".into() }],
                }, // item3 → 组2 起点0
            ],
            tools: vec![IrTool {
                name: "f".into(),
                description: None,
                parameters: json!({"type": "object"}),
                strict: false,
            }],
            extensions: vec![IrExtNode {
                kind: ExtKind::CacheControl,
                payload: json!({
                    "markers": 4,
                    "system": {"value": {"type": "ephemeral", "ttl": "1h"}},
                    "tools": [{"index": 0, "value": {"type": "ephemeral"}}],
                    "items": [
                        {"item": 1, "part": 0, "value": {"type": "ephemeral"}},
                        {"item": 3, "value": {"type": "ephemeral"}}
                    ]
                }),
            }],
            ..Default::default()
        };
        let tz = ir_to_tz(ir).expect("降级");
        assert_eq!(
            tz.cache_pointers,
            vec![
                (
                    "/system/0/cache_control".to_string(),
                    json!({"type": "ephemeral", "ttl": "1h"})
                ),
                (
                    "/tools/0/cache_control".to_string(),
                    json!({"type": "ephemeral"})
                ),
                (
                    "/messages/0/content/1/cache_control".to_string(),
                    json!({"type": "ephemeral"})
                ),
                (
                    "/messages/2/content/0/cache_control".to_string(),
                    json!({"type": "ephemeral"})
                ),
            ],
            "system 单块 / 工具按 IrTool 下标 / 合并组内 part 叠加 / tool_result 单块"
        );
        assert!(tz.lossy.is_empty(), "全部可注入 → 无 lossy");
        assert!(tz.extra_body.is_none());
    }

    #[test]
    fn cache_pointer_offsets_account_for_thought_wire_width() {
        // 同组前置 Thought 的线宽（text→thinking=1）须计入偏移；redacted（不出栈=0 宽）不占位。
        let reasoning = |redacted: bool| {
            IrInputItem::Reasoning(IrReasoningNode {
                text: Some("hm".into()),
                encrypted: None,
                signature: None,
                origin_provider: ProviderId("anthropic".into()),
                redacted,
            })
        };
        let tool_call = IrInputItem::ToolCall {
            id: "c1".into(),
            name: "f".into(),
            arguments: json!({}),
        };
        let ext = |marker_item: usize| {
            vec![IrExtNode {
                kind: ExtKind::CacheControl,
                payload: json!({
                    "markers": 1,
                    "items": [{"item": marker_item, "value": {"type": "ephemeral"}}]
                }),
            }]
        };

        // 未剥离：assistant 组 = [Thought(1 宽), ToolCall] → 标记落 /messages/0/content/1。
        let tz = ir_to_tz(IrRequest {
            input: vec![reasoning(false), tool_call.clone()],
            extensions: ext(1),
            ..Default::default()
        })
        .expect("降级");
        assert_eq!(
            tz.cache_pointers[0].0, "/messages/0/content/1/cache_control",
            "前置 thinking 线宽=1 计入偏移"
        );

        // 已剥离（redacted）：Thought 不出栈 → ToolCall 起点 0 → /messages/0/content/0。
        let tz = ir_to_tz(IrRequest {
            input: vec![reasoning(true), tool_call],
            extensions: ext(1),
            ..Default::default()
        })
        .expect("降级");
        assert_eq!(
            tz.cache_pointers[0].0, "/messages/0/content/0/cache_control",
            "redacted reasoning 0 宽不占位"
        );
        assert!(tz.lossy.is_empty());
    }

    /// codex 复审提的核验点：ToolResult 带图后**多出的兄弟块**必须计入同组后续 item 的偏移。
    /// `push_grouped` 的 `add` 是按**实际块 vec** 算（非按 IR item 类型硬编码 ToolResult=1），
    /// 故追加兄弟块会自动把后续 item 的 `start` 往后推——本例把这个不变式钉死：
    /// 同一条 user 消息 = [ToolResult, File(图), Text(后续消息)]，标记打在 item#2 上应落 content/2。
    #[test]
    fn cache_pointer_offset_accounts_for_tool_result_sibling_blocks() {
        let with_image = |img: bool| {
            let mut content = vec![IrContentPart::Text {
                text: "截图：".into(),
            }];
            if img {
                content.push(IrContentPart::ImageBase64 {
                    mime: "image/png".into(),
                    data: "QUJD".into(),
                    detail: None,
                });
            }
            IrRequest {
                input: vec![
                    IrInputItem::ToolResult {
                        call_id: "c1".into(),
                        content,
                    },
                    // 同角色（user）后续消息 → 与上一条并进同一 group，标记打在它身上。
                    IrInputItem::Message {
                        role: IrRole::User,
                        content: vec![IrContentPart::Text {
                            text: "接着说".into(),
                        }],
                    },
                ],
                extensions: vec![IrExtNode {
                    kind: ExtKind::CacheControl,
                    payload: json!({
                        "markers": 1,
                        "items": [{"item": 1, "value": {"type": "ephemeral"}}]
                    }),
                }],
                ..Default::default()
            }
        };

        // 无图：user 组 = [ToolResult] + [Text] → 后续消息起点 1。
        let tz = ir_to_tz(with_image(false)).expect("降级");
        assert_eq!(
            tz.cache_pointers[0].0, "/messages/0/content/1/cache_control",
            "ToolResult 占 1 宽"
        );

        // 带图：user 组 = [ToolResult, File] + [Text] → 后续消息起点 **2**（兄弟块计入偏移）。
        let tz = ir_to_tz(with_image(true)).expect("降级");
        assert_eq!(
            tz.cache_pointers[0].0, "/messages/0/content/2/cache_control",
            "ToolResult 的图像兄弟块必须计入同组后续 item 的偏移（否则指针错位、TZ 报错杀请求）"
        );
        assert!(tz.lossy.is_empty(), "指针可达，不应记 lossy");
    }

    #[test]
    fn cache_tool_pointer_dropped_when_tool_choice_none() {
        // Anthropic 无显式 tool_choice=none：TZ 整组不下发 tools → /tools 指针无处落，
        // 弃置记 Downgraded；system 指针照常。
        let ir = IrRequest {
            instructions: Some("sys".into()),
            input: vec![user_text("hi")],
            tools: vec![IrTool {
                name: "f".into(),
                description: None,
                parameters: json!({}),
                strict: false,
            }],
            tool_choice: IrToolChoice::None,
            extensions: vec![IrExtNode {
                kind: ExtKind::CacheControl,
                payload: json!({
                    "markers": 2,
                    "system": {"value": {"type": "ephemeral"}},
                    "tools": [{"index": 0, "value": {"type": "ephemeral"}}]
                }),
            }],
            ..Default::default()
        };
        let tz = ir_to_tz(ir).expect("降级");
        assert_eq!(
            tz.cache_pointers,
            vec![(
                "/system/0/cache_control".to_string(),
                json!({"type": "ephemeral"})
            )],
            "工具指针弃置、system 保留"
        );
        assert_eq!(tz.lossy.len(), 1);
        assert_eq!(tz.lossy[0].reason, LossyReason::Downgraded);
    }

    #[test]
    fn cache_pointer_part_out_of_bounds_dropped_not_emitted() {
        // 防御纵深（codex 复核）：payload 为内部契约，但 part 越界的指针会被 TZ 报错杀整个请求
        // ——硬闸降级为「弃置+lossy」，绝不带病发射。
        let ir = IrRequest {
            input: vec![user_text("hi")],
            extensions: vec![IrExtNode {
                kind: ExtKind::CacheControl,
                payload: json!({
                    "markers": 1,
                    "items": [{"item": 0, "part": 99, "value": {"type": "ephemeral"}}]
                }),
            }],
            ..Default::default()
        };
        let tz = ir_to_tz(ir).expect("降级");
        assert!(tz.cache_pointers.is_empty(), "越界 part 不得出厂");
        assert_eq!(tz.lossy.len(), 1);
        assert_eq!(tz.lossy[0].reason, LossyReason::Downgraded);
    }

    #[test]
    fn cache_marker_covers_reconciles_against_markers_total() {
        // covers 折叠对账：tool_result 外层+内层折叠 covers=2 + system covers=2，总 markers=4
        // 全覆盖 → 无 lossy；可注入指针恰两条。
        let ir = IrRequest {
            instructions: Some("sys".into()),
            input: vec![IrInputItem::ToolResult {
                call_id: "c1".into(),
                content: vec![IrContentPart::Text { text: "r".into() }],
            }],
            extensions: vec![IrExtNode {
                kind: ExtKind::CacheControl,
                payload: json!({
                    "markers": 4,
                    "system": {"value": {"type": "ephemeral"}, "covers": 2},
                    "items": [{"item": 0, "value": {"type": "ephemeral"}, "covers": 2}]
                }),
            }],
            ..Default::default()
        };
        let tz = ir_to_tz(ir).expect("降级");
        assert_eq!(tz.cache_pointers.len(), 2);
        assert!(tz.lossy.is_empty(), "covers 对账齐平 → 无 lossy");
    }

    #[test]
    fn json_pointer_escapes_slash_and_tilde() {
        // RFC 6901：先 `~`→`~0`，后 `/`→`~1`。
        assert_eq!(json_pointer_escape("a/b~c"), "a~1b~0c");
    }

    #[test]
    fn instructions_become_system_text() {
        let ir = IrRequest {
            instructions: Some("be terse".into()),
            input: vec![user_text("hi")],
            ..Default::default()
        };
        let tz = ir_to_tz(ir).expect("降级");
        assert!(
            matches!(tz.input.system, Some(System::Text(ref s)) if s == "be terse"),
            "instructions → System::Text"
        );
        assert_eq!(tz.input.messages.len(), 1);
        assert_eq!(tz.input.messages[0].role, TzRole::User);
        assert!(matches!(
            tz.input.messages[0].content[0],
            InputMessageContent::Text(ref t) if t.text == "hi"
        ));
    }

    #[test]
    fn system_role_message_merges_into_system() {
        let ir = IrRequest {
            instructions: Some("base".into()),
            input: vec![
                IrInputItem::Message {
                    role: IrRole::System,
                    content: vec![IrContentPart::Text {
                        text: "extra".into(),
                    }],
                },
                user_text("hi"),
            ],
            ..Default::default()
        };
        let tz = ir_to_tz(ir).expect("降级");
        assert!(
            matches!(tz.input.system, Some(System::Text(ref s)) if s == "base\nextra"),
            "system 角色消息文本应并入 system"
        );
        assert_eq!(tz.input.messages.len(), 1, "system 不留在 messages");
    }

    #[test]
    fn tool_call_and_result_map_and_coalesce() {
        let ir = IrRequest {
            input: vec![
                user_text("calc 1+1"),
                IrInputItem::ToolCall {
                    id: "call_1".into(),
                    name: "add".into(),
                    arguments: json!({"a": 1, "b": 1}),
                },
                IrInputItem::ToolResult {
                    call_id: "call_1".into(),
                    content: vec![IrContentPart::Text { text: "2".into() }],
                },
            ],
            ..Default::default()
        };
        let tz = ir_to_tz(ir).expect("降级");
        // user(text) | assistant(tool_call) | user(tool_result) —— 三条，无相邻同角色可并。
        assert_eq!(tz.input.messages.len(), 3);

        assert_eq!(tz.input.messages[1].role, TzRole::Assistant);
        match &tz.input.messages[1].content[0] {
            InputMessageContent::ToolCall(ToolCallWrapper::ToolCall(tc)) => {
                assert_eq!(tc.id, "call_1");
                assert_eq!(tc.name, "add");
                assert_eq!(tc.arguments, r#"{"a":1,"b":1}"#, "arguments → JSON 串");
            }
            other => panic!("期望 ToolCall，得到 {other:?}"),
        }

        assert_eq!(tz.input.messages[2].role, TzRole::User);
        match &tz.input.messages[2].content[0] {
            InputMessageContent::ToolResult(tr) => {
                assert_eq!(tr.id, "call_1");
                assert_eq!(tr.name, "add", "name 由前序 tool_call 回填");
                assert_eq!(tr.result, "2");
            }
            other => panic!("期望 ToolResult，得到 {other:?}"),
        }
    }

    #[test]
    fn consecutive_same_role_messages_coalesce() {
        let ir = IrRequest {
            input: vec![user_text("part1"), user_text("part2")],
            ..Default::default()
        };
        let tz = ir_to_tz(ir).expect("降级");
        assert_eq!(tz.input.messages.len(), 1, "相邻同角色合并为一条");
        assert_eq!(
            tz.input.messages[0].content.len(),
            2,
            "两段文本并入同一条消息"
        );
    }

    #[test]
    fn origin_any_sentinel_lowers_to_unscoped_thought() {
        // chat 族 thinking-strict 归一化（DeepSeek V4 官方端点）产物：origin=ORIGIN_ANY → 出栈
        // provider_type=None。TZ 模型层「无 provider_type 的 Thought 对所有 provider 通用」，
        // 不被过滤 ⇒ 明文真的以 assistant `reasoning_content` 抵达上游（否则上游 400）。
        let ir = IrRequest {
            input: vec![IrInputItem::Reasoning(IrReasoningNode {
                text: Some("上一轮思维链…".into()),
                encrypted: None,
                signature: None,
                origin_provider: ProviderId(ORIGIN_ANY.into()),
                redacted: false,
            })],
            ..Default::default()
        };
        let tz = ir_to_tz(ir).expect("降级");
        match &tz.input.messages[0].content[0] {
            InputMessageContent::Thought(th) => {
                assert_eq!(th.provider_type, None, "哨兵须出栈为不限 provider");
                assert_eq!(th.text.as_deref(), Some("上一轮思维链…"));
            }
            other => panic!("期望 Thought，得到 {other:?}"),
        }
    }

    #[test]
    fn openrouter_encrypted_roundtrip_preserves_signature_and_flag() {
        // codex P1 回归：OpenRouter 多轮回传经 lift 后节点同时带 signature(加密数据) 与 encrypted(extra_data
        // flag 的串形态 `{"encrypted":true,"format":..}`)。出栈须保 signature=数据 + 把 flag 解析回 extra_data，
        // 否则 OpenRouter `is_encrypted` 读不到 → 误重建为明文 reasoning。
        let lifted_extra = json!({ "encrypted": true, "format": "opaque" }).to_string();
        let ir = IrRequest {
            input: vec![IrInputItem::Reasoning(IrReasoningNode {
                text: None,
                encrypted: Some(lifted_extra),
                signature: Some("BLOB".into()),
                origin_provider: ProviderId("openrouter".into()),
                redacted: false,
            })],
            ..Default::default()
        };
        let tz = ir_to_tz(ir).expect("降级");
        match &tz.input.messages[0].content[0] {
            InputMessageContent::Thought(th) => {
                assert_eq!(
                    th.signature.as_deref(),
                    Some("BLOB"),
                    "加密数据留在 signature（TZ 三 provider 取数据处）"
                );
                assert_eq!(
                    th.provider_type.as_deref(),
                    Some("openrouter"),
                    "provider_type=来源，交由 TZ 按目标 provider 取舍"
                );
                let extra = th.extra_data.as_ref().expect("OpenRouter flag 须保留");
                assert_eq!(
                    extra.get("encrypted"),
                    Some(&json!(true)),
                    "encrypted=true 须是 bool（OpenRouter is_encrypted as_bool 读取）"
                );
                assert_eq!(
                    extra.get("format"),
                    Some(&json!("opaque")),
                    "format 一并保留供 OpenRouter 重建"
                );
            }
            other => panic!("期望 Thought，得到 {other:?}"),
        }
        assert!(tz.lossy.is_empty(), "正常往返非有损，不产 lossy");
    }

    #[test]
    fn encrypted_reasoning_maps_to_signature_with_flag() {
        // OpenAI/OpenRouter 节点（有 encrypted、无 signature）：加密数据落 signature + extra_data.encrypted=true。
        let ir = IrRequest {
            input: vec![IrInputItem::Reasoning(IrReasoningNode {
                text: None,
                encrypted: Some("ENC".into()),
                signature: None,
                origin_provider: ProviderId("openai".into()),
                redacted: false,
            })],
            ..Default::default()
        };
        let tz = ir_to_tz(ir).expect("降级");
        match &tz.input.messages[0].content[0] {
            InputMessageContent::Thought(th) => {
                assert_eq!(
                    th.signature.as_deref(),
                    Some("ENC"),
                    "加密数据落 signature（TZ 取数据处）"
                );
                assert_eq!(
                    th.extra_data.as_ref().and_then(|v| v.get("encrypted")),
                    Some(&json!(true)),
                    "extra_data.encrypted=true（bool 标志，供 OpenRouter is_encrypted 重建）"
                );
            }
            other => panic!("期望 Thought，得到 {other:?}"),
        }
        assert!(tz.lossy.is_empty());
    }

    #[test]
    fn anthropic_signature_reasoning_unchanged() {
        // Anthropic 节点（有 signature、无 encrypted）：signature 原样、extra_data None（无回归）。
        let ir = IrRequest {
            input: vec![IrInputItem::Reasoning(IrReasoningNode {
                text: Some("hmm".into()),
                encrypted: None,
                signature: Some("SIG".into()),
                origin_provider: ProviderId("anthropic".into()),
                redacted: false,
            })],
            ..Default::default()
        };
        let tz = ir_to_tz(ir).expect("降级");
        match &tz.input.messages[0].content[0] {
            InputMessageContent::Thought(th) => {
                assert_eq!(th.signature.as_deref(), Some("SIG"));
                assert!(th.extra_data.is_none(), "signature 来源不置 encrypted 标志");
            }
            other => panic!("期望 Thought，得到 {other:?}"),
        }
        assert!(tz.lossy.is_empty());
    }

    #[test]
    fn redacted_reasoning_is_not_lowered_to_thought() {
        // P1.4：被策略表剥离（redacted）的历史 reasoning 不出栈任何 Thought —— #27946 的字节级效果。
        let ir = IrRequest {
            input: vec![
                IrInputItem::Reasoning(IrReasoningNode {
                    text: None,
                    encrypted: None,
                    signature: None,
                    origin_provider: ProviderId("deepseek".into()),
                    redacted: true,
                }),
                user_text("继续"),
            ],
            ..Default::default()
        };
        let tz = ir_to_tz(ir).expect("降级");
        assert_eq!(
            tz.input.messages.len(),
            1,
            "redacted reasoning 不产生 assistant 消息"
        );
        assert_eq!(tz.input.messages[0].role, TzRole::User);
        assert!(
            tz.input.messages[0]
                .content
                .iter()
                .all(|c| !matches!(c, InputMessageContent::Thought(_))),
            "出栈结果中不得含任何 Thought"
        );
    }

    #[test]
    fn strip_history_then_downgrade_drops_reasoning_for_strip_side() {
        // 端到端（出栈前 P1.4 strip + 降级）：strip 侧目标模型（R1）→ 历史 reasoning 不出栈任何 Thought。
        let mut ir = IrRequest {
            model_hint: Some("deepseek-reasoner".into()),
            input: vec![
                IrInputItem::Reasoning(IrReasoningNode {
                    text: Some("上一轮思维链".into()),
                    encrypted: None,
                    signature: None,
                    origin_provider: ProviderId("deepseek".into()),
                    redacted: false,
                }),
                user_text("继续"),
            ],
            ..Default::default()
        };
        fflocore_ir::reasoning::strip_history(&mut ir, true);
        let tz = ir_to_tz(ir).expect("降级");
        assert!(
            tz.input.messages.iter().all(|m| m
                .content
                .iter()
                .all(|c| !matches!(c, InputMessageContent::Thought(_)))),
            "strip 侧历史 reasoning 不得出栈（#27946）"
        );
    }

    #[test]
    fn strip_disabled_keeps_reasoning_thought_byte_passthrough() {
        // 默认关：同一 strip 侧 IR + 开关关 → Thought 照常出栈（出栈层的字节级回退）。
        let mut ir = IrRequest {
            model_hint: Some("deepseek-reasoner".into()),
            input: vec![IrInputItem::Reasoning(IrReasoningNode {
                text: Some("保留".into()),
                encrypted: None,
                signature: None,
                origin_provider: ProviderId("deepseek".into()),
                redacted: false,
            })],
            ..Default::default()
        };
        fflocore_ir::reasoning::strip_history(&mut ir, false); // 关 = 字节级回退
        let tz = ir_to_tz(ir).expect("降级");
        assert!(
            tz.input.messages.iter().any(|m| m
                .content
                .iter()
                .any(|c| matches!(c, InputMessageContent::Thought(_)))),
            "关闭策略 → 历史 reasoning 照常出栈为 Thought"
        );
    }

    #[test]
    fn sampling_and_json_schema_map_to_params() {
        let ir = IrRequest {
            input: vec![user_text("hi")],
            sampling: SamplingParams {
                temperature: Some(0.5),
                max_tokens: Some(128),
                stop: vec!["END".into()],
                ..Default::default()
            },
            response_format: ResponseFormat::JsonSchema {
                schema: json!({"type": "object"}),
                strict: Some(true),
            },
            ..Default::default()
        };
        let tz = ir_to_tz(ir).expect("降级");
        let cc = &tz.params.chat_completion;
        assert_eq!(cc.temperature, Some(0.5));
        assert_eq!(cc.max_tokens, Some(128));
        assert_eq!(cc.stop_sequences.as_deref(), Some(&["END".to_string()][..]));
        assert_eq!(cc.json_mode, Some(JsonMode::Strict), "json_schema → Strict");
        assert_eq!(tz.output_schema, Some(json!({"type": "object"})));
    }

    #[test]
    fn non_strict_json_schema_uses_json_mode_on() {
        let ir = IrRequest {
            input: vec![user_text("hi")],
            response_format: ResponseFormat::JsonSchema {
                schema: json!({"type": "object"}),
                strict: Some(false),
            },
            ..Default::default()
        };
        let tz = ir_to_tz(ir).expect("降级");
        assert_eq!(
            tz.params.chat_completion.json_mode,
            Some(JsonMode::On),
            "strict=false 不应被硬编码为 Strict"
        );
    }

    #[test]
    fn tools_lower_to_dynamic_tool_params_json() {
        let ir = IrRequest {
            input: vec![user_text("hi")],
            tools: vec![IrTool {
                name: "add".into(),
                description: None,
                parameters: json!({"type": "object"}),
                strict: false,
            }],
            tool_choice: IrToolChoice::Named("add".into()),
            ..Default::default()
        };
        let tz = ir_to_tz(ir).expect("降级");
        let dtp = tz.dynamic_tool_params.expect("有工具 → Some");
        assert_eq!(dtp["additional_tools"][0]["type"], "function");
        assert_eq!(dtp["additional_tools"][0]["name"], "add");
        assert_eq!(
            dtp["additional_tools"][0]["description"], "",
            "IR 缺省 description → 空串（TZ FunctionTool.description 必填）"
        );
        assert_eq!(
            dtp["additional_tools"][0]["strict"], false,
            "缺省宽容（官方语义：校验 opt-in，P1.3）"
        );
        assert_eq!(dtp["tool_choice"]["specific"], "add");
    }

    #[test]
    fn strict_opt_in_forwarded_to_tz() {
        // P1.3：客户端显式 strict:true → 透传 TZ FunctionTool.strict（由支持的上游执行严格模式）。
        let ir = IrRequest {
            input: vec![user_text("hi")],
            tools: vec![IrTool {
                name: "add".into(),
                description: None,
                parameters: json!({"type": "object"}),
                strict: true,
            }],
            ..Default::default()
        };
        let tz = ir_to_tz(ir).expect("降级");
        let dtp = tz.dynamic_tool_params.expect("有工具 → Some");
        assert_eq!(dtp["additional_tools"][0]["strict"], true);
    }

    #[test]
    fn no_tools_no_choice_yields_none() {
        let ir = IrRequest {
            input: vec![user_text("hi")],
            ..Default::default()
        };
        let tz = ir_to_tz(ir).expect("降级");
        assert!(
            tz.dynamic_tool_params.is_none(),
            "无工具 + Auto → 不下发动态工具"
        );
        assert!(
            tz.params.chat_completion.json_mode.is_none(),
            "默认 Text 不设 json_mode"
        );
    }

    #[test]
    fn image_url_lowers_to_file() {
        let ir = IrRequest {
            input: vec![IrInputItem::Message {
                role: IrRole::User,
                content: vec![IrContentPart::ImageUrl {
                    url: "https://example.com/a.png".into(),
                    detail: Some("low".into()),
                }],
            }],
            ..Default::default()
        };
        let tz = ir_to_tz(ir).expect("降级");
        assert!(
            matches!(
                tz.input.messages[0].content[0],
                InputMessageContent::File(_)
            ),
            "image_url → File"
        );
    }

    /// 内联 base64 图像 → TZ `File::Base64`（**不是** `File::Url`）：走 Url 分支会让 TZ 去 GET 一个
    /// `data:` URI，整请求失败（识图 502 的根因）。断言线格式落 `file_type=base64` + 原样载荷。
    #[test]
    fn image_base64_lowers_to_tz_base64_file() {
        let ir = IrRequest {
            input: vec![IrInputItem::Message {
                role: IrRole::User,
                content: vec![IrContentPart::ImageBase64 {
                    // "ABC" 的 base64（内容无所谓，只要是合法 base64）。
                    mime: "image/png".into(),
                    data: "QUJD".into(),
                    detail: Some("high".into()),
                }],
            }],
            ..Default::default()
        };
        let tz = ir_to_tz(ir).expect("降级");
        let InputMessageContent::File(file) = &tz.input.messages[0].content[0] else {
            panic!("内联 base64 图像应出栈为 File 块");
        };
        let v = serde_json::to_value(file).expect("ser");
        assert_eq!(v["file_type"], "base64", "必须是 base64 文件、不是 url");
        assert_eq!(v["mime_type"], "image/png");
        assert_eq!(v["data"], "QUJD", "载荷原样透传（不带 data: 前缀）");
        assert_eq!(v["detail"], "high", "detail 透传");
    }

    /// mime 空串（客户端 data URI 未给 mediatype）→ 省略 `mime_type`，由 TZ 按魔数嗅探。
    #[test]
    fn image_base64_without_mime_defers_to_tz_sniffing() {
        let ir = IrRequest {
            input: vec![IrInputItem::Message {
                role: IrRole::User,
                content: vec![IrContentPart::ImageBase64 {
                    mime: String::new(),
                    // 1x1 PNG 的头几字节，够 `infer` 认出 image/png。
                    data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGMAAQAABQABDQottAAAAABJRU5ErkJggg==".into(),
                    detail: None,
                }],
            }],
            ..Default::default()
        };
        let tz = ir_to_tz(ir).expect("降级");
        let InputMessageContent::File(file) = &tz.input.messages[0].content[0] else {
            panic!("内联 base64 图像应出栈为 File 块");
        };
        let v = serde_json::to_value(file).expect("ser");
        assert_eq!(v["file_type"], "base64");
        assert_eq!(v["mime_type"], "image/png", "TZ 按魔数嗅探补齐 mime");
    }

    /// 不变式：`data:` URI 绝不落 `File::Url`。入栈已把可解析的 base64 data URI 分流走，剩下的
    /// （非 base64 编码 data URI 等）报 `Downgrade` → **400**，而不是让 TZ 去 GET 它换来一个伪装成
    /// 上游故障的 502（SDK 会对 502 退避重试到耗尽）。
    #[test]
    fn unparsable_data_uri_is_400_not_upstream_502() {
        for url in [
            // 非 base64 编码的 data URI（合法且常见：内联 SVG）。
            "data:image/svg+xml,%3Csvg%2F%3E",
            // `;base64` 前混入空格 → 入栈解析不到，回退成 ImageUrl。
            "data:image/png; base64,QUJD",
            // scheme 大小写不敏感，同样必须挡住。
            "DATA:image/svg+xml,%3Csvg%2F%3E",
        ] {
            let ir = IrRequest {
                input: vec![IrInputItem::Message {
                    role: IrRole::User,
                    content: vec![IrContentPart::ImageUrl {
                        url: url.to_string(),
                        detail: None,
                    }],
                }],
                ..Default::default()
            };
            assert!(
                matches!(ir_to_tz(ir), Err(KernelError::Downgrade(_))),
                "`{url}` 应报 Downgrade（→400），不得作为 File::Url 交给 TZ 去 GET"
            );
        }
    }

    #[test]
    fn non_ascii_image_url_prefix_is_rejected_without_panicking() {
        let ir = IrRequest {
            input: vec![IrInputItem::Message {
                role: IrRole::User,
                content: vec![IrContentPart::ImageUrl {
                    url: "图片地址".into(),
                    detail: None,
                }],
            }],
            ..Default::default()
        };
        assert!(matches!(ir_to_tz(ir), Err(KernelError::Downgrade(_))));
    }

    /// tool_result 里的图像**不得静默蒸发**：拆成同一条 user 消息里紧随 tool_result 的独立 File 块。
    /// 改前 `flatten_text` 只取 Text 分片 ⇒ 图无错无 warn 无 lossy 地消失（违 §2.1），而「工具回传截图」
    /// 是 agentic 识图主路径。本例的 IR 形态正是 **OpenAI chat 线** tool 消息带图归一化的产物
    /// （Anthropic 线同构）——降级落在出栈收口，四协议一处覆盖。
    #[test]
    fn tool_result_image_becomes_sibling_block_not_dropped() {
        let ir = IrRequest {
            input: vec![
                IrInputItem::ToolCall {
                    id: "c1".into(),
                    name: "shot".into(),
                    arguments: json!({}),
                },
                IrInputItem::ToolResult {
                    call_id: "c1".into(),
                    content: vec![
                        IrContentPart::Text {
                            text: "截图：".into(),
                        },
                        IrContentPart::ImageBase64 {
                            mime: "image/png".into(),
                            data: "QUJD".into(),
                            detail: None,
                        },
                    ],
                },
            ],
            ..Default::default()
        };
        let tz = ir_to_tz(ir).expect("降级");
        // ToolCall 归 assistant、ToolResult 归 user ⇒ 末条是那条 user 消息。
        let last = tz.input.messages.last().expect("应有 user 消息");
        assert_eq!(
            last.content.len(),
            2,
            "tool_result 块 + 图像块并列在同一条消息"
        );
        let InputMessageContent::ToolResult(tr) = &last.content[0] else {
            panic!("首块应是 tool_result，实得 {:?}", last.content[0]);
        };
        assert_eq!(tr.result, "截图：", "文本仍进 tool_result.result");
        let InputMessageContent::File(file) = &last.content[1] else {
            panic!(
                "次块应是图像 File，实得 {:?}（改前这里图被静默丢了）",
                last.content[1]
            );
        };
        let v = serde_json::to_value(file).expect("ser");
        assert_eq!(v["file_type"], "base64");
        assert_eq!(v["data"], "QUJD", "图片载荷原样抵达 provider");
    }

    /// tool_result 里**仍不可表达**的字节 / Blob（P1.6 未实装）照样显式报错，不因为它在
    /// tool_result 内就退回静默丢——与它出现在普通消息里的行为一致。
    #[test]
    fn tool_result_unsupported_blob_still_errors() {
        let ir = IrRequest {
            input: vec![IrInputItem::ToolResult {
                call_id: "c1".into(),
                content: vec![IrContentPart::Audio {
                    mime: "audio/mpeg".into(),
                    data_ref: fflocore_ir::BlobRef {
                        uri: "s3://b/k".into(),
                    },
                }],
            }],
            ..Default::default()
        };
        assert!(
            matches!(ir_to_tz(ir), Err(KernelError::Downgrade(_))),
            "tool_result 内的 Blob 多模态应显式报错、不静默丢"
        );
    }

    #[test]
    fn image_bytes_is_explicit_downgrade_error() {
        let ir = IrRequest {
            input: vec![IrInputItem::Message {
                role: IrRole::User,
                content: vec![IrContentPart::ImageBytes {
                    mime: "image/png".into(),
                    data_ref: fflocore_ir::BlobRef {
                        uri: "s3://b/k".into(),
                    },
                }],
            }],
            ..Default::default()
        };
        assert!(
            matches!(ir_to_tz(ir), Err(KernelError::Downgrade(_))),
            "字节多模态应显式报错、不静默丢"
        );
    }
}
