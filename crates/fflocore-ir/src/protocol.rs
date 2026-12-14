//! `protocol` —— 四协议的**成对 trait**（P2 原型）：入口转换与出站合成各一件，成对性交给类型系统。
//!
//! 背景（`docs/handoffs/claude-ds-recipe-borrowings-20260912.md` §3-P2）：四协议此前各有
//! `to_ir` / `from_ir_response` / `stream_chunk` 三组**自由函数**，谁是入口、谁与谁成对全靠目录与命名
//! 约定，新增协议只能「照猫画虎」。本模块把这三件事收敛为一对 trait：
//! [`ProtocolRequest`]（wire → IR）与 [`ProtocolResponse`]（IR → wire，含流式合成器 [`StreamSynth`]）。
//!
//! 三处设计取舍（原型期定下，改动前先读）：
//!
//! 1. **trait 不叫 `Protocol`**：`crate::Protocol` 已是协议种类枚举（`OpenAiChat`/…/`Gemini`），重名会
//!    逼每个调用点在两个「Protocol」之间消歧。名字取计划里的 `ProtocolRequest`/`ProtocolResponse`。
//! 2. **协议私有参数走 ctx 关联类型**（承 deepseek-recipe 的 `configure_generator` 模式）：Gemini 的
//!    `include_thoughts`、Anthropic 的 `est_input_tokens` 都是「同一协议、不同实例配置」，塞进 trait
//!    主签名会把每个协议拖成一行长参数表。（Responses 的 `previous_response_id` 曾列入考虑，最终判为
//!    **入口侧职责**——`to_ir` 已吸收进 IR，出站合成不需要它，故不在 ctx。）二期迁 Anthropic 时
//!    确认了 `from_ir_response` 与 `stream_synth` 的参数**不总是同一组**（`est_input_tokens` 只有流式有），
//!    故拆成 `RespCtx` / `StreamCtx` 两个关联类型，允许同型（Chat/Gemini/Responses 同型）。
//! 3. **流式合成器统一成 `advance(&mut self, chunk) -> Vec<Frame>`**：Chat 逐块直译（恒 1 帧）、Gemini 可能
//!    0 帧（纯工具累积块）、Anthropic/Responses 一次多帧（事件状态机），`Vec` 是三者的公共形状。
//!
//! 另一处与计划文本的出入：`from_ir_response` **取 `IrResponse` 所有权**（计划草图标的是 `&IrResponse`）。
//! 既有四个自由函数都按值收，改成借用会给每次出站合成加一次 `output` 深拷贝——热路径上白付的代价；
//! 迁移 Anthropic/Responses 时若确有借用需求，再统一改签名（那时是一次性、可 review 的改动）。
//!
//! **行为契约**：本模块只定义形状，不改变任何 wire 行为——各协议的实现一律转调既有自由函数/状态机，
//! 等价性由 `crate::convert::protocol_trait_equivalence` 的用例逐字段比对（同一输入两条路，结果必须相等）；
//! 该套在 crate 内而非 `tests/`，因为自由函数已降级为 `pub(crate)`（见各 convert 模块的「自由函数」段）。

use crate::convert::ConvError;
use crate::ir::{IngressLossyMark, IrRequest, IrResponse, IrStreamChunk};

/// 入口侧：本协议 wire 请求 → 中立 IR。
pub trait ProtocolRequest: Sized {
    /// 本协议入口请求类型（各 `convert::<协议>` 的顶层请求结构）。
    type Wire;

    /// wire → IR，并收集入栈有损标记（网关入口据此发 `fflocore_ingress_lossy_total`）。
    fn to_ir_with_lossy(req: Self::Wire) -> Result<(IrRequest, Vec<IngressLossyMark>), ConvError>;

    /// wire → IR，丢弃有损标记（供不计量的内部路径与测试）。
    fn to_ir(req: Self::Wire) -> Result<IrRequest, ConvError> {
        Self::to_ir_with_lossy(req).map(|(ir, _)| ir)
    }
}

/// 出站侧：中立 IR → 本协议 wire 响应，并给出该协议的流式合成器。
pub trait ProtocolResponse: Sized {
    /// 本协议非流式响应类型。
    type Wire;
    /// 本协议流式帧类型（Chat `chat.completion.chunk` / Gemini 部分 `GenerateContentResponse`
    /// / Anthropic 与 Responses 的 `SseFrame`）。
    type Frame;
    /// **非流式**出站参数（模型名等），由调用方（网关 handler）构造。
    type RespCtx;
    /// **流式**合成参数。与 [`Self::RespCtx`] **允许同型**（Chat / Gemini / Responses 就是同型）；
    /// 单列一个关联类型是因为 Anthropic 的 `est_input_tokens` 只有流式才有——合成一个结构体会逼非流式
    /// 路径填一个永远不被读的 `0`。这是 P2 二期迁 Anthropic 时才看见的，原型期（只有 Chat/Gemini）
    /// 曾把两者合成一个 `Ctx`。
    type StreamCtx;
    /// 本协议流式合成器。
    type Synth: StreamSynth<Frame = Self::Frame>;

    /// IR 响应 → wire 响应（按值收，理由见模块注释）。
    fn from_ir_response(resp: IrResponse, ctx: &Self::RespCtx) -> Self::Wire;

    /// 构造流式合成器。
    fn stream_synth(ctx: &Self::StreamCtx) -> Self::Synth;
}

/// 逐 IR chunk 推进的流式合成器（协议中立的公共形状）。
pub trait StreamSynth {
    /// 本协议流式帧类型。
    type Frame;

    /// 推进一个 IR chunk，产出该 chunk 对应的 0..n 个帧。
    fn advance(&mut self, chunk: &IrStreamChunk) -> Vec<Self::Frame>;
}
