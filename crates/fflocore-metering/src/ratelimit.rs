//! per-VirtualKey RPM/TPM 滑窗限流（kernel-free）：纯函数 + [`RateLimitGate`] trait + [`RedisRateLimiter`]。
//! 设计见 docs/superpowers/specs/2026-06-05-p2b3-rate-limiting-design.md（v3）。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use arc_swap::ArcSwap;
use async_trait::async_trait;
use fflocore_types::VirtualKeyId;

/// 滑动窗口计数器加权估算（spec §4）：`prev × (1 − elapsed_ratio) + curr`。
pub fn weighted_count(prev: u64, curr: u64, elapsed_ratio: f64) -> f64 {
    prev as f64 * (1.0 - elapsed_ratio) + curr as f64
}

/// RPM 拦截判定（spec §4）：含本次 +1，`weighted + 1 > limit`。
pub fn rpm_throttled(weighted: f64, limit: u64) -> bool {
    weighted + 1.0 > limit as f64
}

/// TPM check 拦截判定（spec §4，codex v2 P2）：incr=0 只读，历史已达上限即拦 → `weighted >= limit`。
pub fn tpm_throttled(weighted: f64, limit: u64) -> bool {
    weighted >= limit as f64
}

/// 诚实 Retry-After（spec §6）：从滑窗方程解出最早可重试的秒数；解出小数一律 `ceil` 且正值 clamp≥1；
/// `increment > limit`（单请求量 > 整个限额，永不过）→ `None`（省略 header）。
///
/// `increment` = 本次判定增量（RPM=1.0；TPM check=0.0 但用 1.0 token 的最小诚实下界估算重试时机）。
pub fn honest_retry_after(
    prev: f64,
    curr: f64,
    increment: f64,
    limit: u64,
    elapsed_ratio: f64,
) -> Option<u64> {
    let limit = limit as f64;
    let inc = increment.max(1.0); // 至少 1 的诚实下界（TPM incr=0 时用 1 token 估算何时再有余量）
    if inc > limit {
        return None; // 永远过不去
    }
    const PERIOD: f64 = 60.0;
    // ① 当前窗口内衰减：最早 r0 满足 prev*(1-r0)+curr+inc <= limit。
    //    prev*(1-r0) <= limit-curr-inc → 1-r0 <= (limit-curr-inc)/prev → r0 >= 1-(limit-curr-inc)/prev
    let allowance = limit - curr - inc;
    if prev > 0.0 {
        let r0 = 1.0 - allowance / prev;
        if r0 <= elapsed_ratio {
            return Some(1); // 现在就可行（理论上不该到这——已被判超），保守给 1
        }
        if r0 <= 1.0 {
            let secs = (r0 - elapsed_ratio) * PERIOD;
            return Some(ceil_clamp(secs));
        }
    }
    // ② 当窗内无解（curr 已接近/占满 limit，prev 再衰减也不够）→ 等下一窗：curr 滚成 prev 衰减、curr'=0。
    //    inc<=limit 已保证（inc>limit 早返回 None），故下一窗必有解（codex final P2：不再给「boundary+整窗」过保守值）。
    let wait_to_boundary = (1.0 - elapsed_ratio) * PERIOD;
    if curr > 0.0 {
        // 下一窗：weighted'=curr*(1-r')，要 curr*(1-r')+inc <= limit → r' >= 1-(limit-inc)/curr
        let r1 = (1.0 - (limit - inc) / curr).clamp(0.0, 1.0);
        return Some(ceil_clamp(wait_to_boundary + r1 * PERIOD));
    }
    Some(ceil_clamp(wait_to_boundary.max(1.0)))
}

fn ceil_clamp(secs: f64) -> u64 {
    let s = secs.ceil();
    if s < 1.0 { 1 } else { s as u64 }
}

/// VirtualKeyId → Redis key 安全编码（spec §4）：hex 编码,保证「不同 vkey→不同 key、同→同」双射,
/// 且结果不含 `:`（不污染 key 分隔符）,杜绝含 `:` 的裸 vkey 跨桶碰撞破坏租户隔离。
pub fn encode_vkey(vkey: &str) -> String {
    let mut out = String::with_capacity(vkey.len() * 2);
    for b in vkey.as_bytes() {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// TPM 计费 token（spec §5 / P2b.1-ext cache-write 卡的 TZ 归一约定）：`IrUsage.input_tokens` **已含**
/// cached + cache_write，`output_tokens`（OpenAI 系 = `completion_tokens`）**已含** reasoning——两侧的
/// 明细字段都是同一批 token 的分解，故一律不重复加（对齐 cost.rs 双扣/不加口径）。
pub fn billable_tokens(usage: &fflocore_ir::IrUsage) -> u64 {
    usage.input_tokens + usage.output_tokens
}

/// Anthropic 视觉 token 的 patch 边长（px）：一张图的开销 = `⌈w/28⌉ × ⌈h/28⌉` 个 28×28 patch。
const IMAGE_PATCH_PX: u32 = 28;
/// **标准分辨率档**的两条上限（最长边 px / 视觉 token 数）；高分档（Claude 4.7+）是 2576 / 4784。
///
/// 取标准档而非高分档是刻意的：同一张图在标准档的 token 数**恒 ≤** 高分档——不超限时两档相同，
/// 超限时标准档缩得更狠。故它是跨 Anthropic 模型的下界，符合本函数「宁少勿多、不超收」（D4）。
const IMAGE_STD_MAX_EDGE: u32 = 1568;
const IMAGE_STD_MAX_VISUAL_TOKENS: u32 = 1568;
/// 拿不到宽高时每张图计入的保守 token 下界（远端 URL / 非受支持格式 / 图头落在前缀之外 /
/// base64 解不开）。取 50 是改前的全局常数，保留作回退值：它对任何真实尺寸都不超收。
const IMAGE_TOKENS_FLOOR: u32 = 50;
/// 解图头最多吃多少 base64 字符（≈72 KiB 原始字节）。PNG/GIF/WebP 的宽高在头几十字节内，JPEG 的
/// `SOFn` 可能排在 EXIF/ICC 之后，72 KiB 覆盖真实流量。上界存在的理由是 **PERF**：本函数在 admission
/// 热路径上、每请求都跑，不能为一张 10 MB 内联图做全量 base64 解码。
const IMAGE_HEADER_B64_PREFIX: usize = 96 * 1024;

/// 一张 `width × height` 图的视觉 token 数（不做缩放判断，调用方先过 [`resized_size`]）。
fn visual_tokens(width: u32, height: u32) -> u32 {
    width
        .div_ceil(IMAGE_PATCH_PX)
        .saturating_mul(height.div_ceil(IMAGE_PATCH_PX))
}

/// 该尺寸是否同时满足标准档的边长与视觉 token 两条上限（上游 `fits` 的等价实现）。
///
/// 全程 `saturating_*`：宽高是**图头里的裸 u32**（`imagesize` 原样透出、不校验），
/// 攻击者可声明 `0xFFFFFFFF` —— 裸乘会 debug 溢出 panic / release 回绕成小数值假装 fits。
/// 饱和后极端值恒判 false（= 不 fits），语义正确。
fn fits_std_tier(width: u32, height: u32) -> bool {
    width
        .div_ceil(IMAGE_PATCH_PX)
        .saturating_mul(IMAGE_PATCH_PX)
        <= IMAGE_STD_MAX_EDGE
        && height
            .div_ceil(IMAGE_PATCH_PX)
            .saturating_mul(IMAGE_PATCH_PX)
            <= IMAGE_STD_MAX_EDGE
        && visual_tokens(width, height) <= IMAGE_STD_MAX_VISUAL_TOKENS
}

/// 上游对超限图的缩放结果（标准档）。**照搬官方参考实现**（vision-coordinates「How Claude resizes
/// and pads images」）：保持长宽比、沿长边二分找最大可行尺寸，短边按长宽比反算且**四舍六入五取偶**
/// （上游在 .5 平局处取偶邻居，用「五入」会算出不同尺寸）。已 fits 的原样返回。
///
/// ⚠️ 不能按「缩到边长上限」手算：1920×1080 缩的是 1456×819 而**不是** 1568×882——真正卡住的
/// 通常是视觉 token 上限而非边长上限。两条上限缺一都会算错。
fn resized_size(width: u32, height: u32) -> (u32, u32) {
    if fits_std_tier(width, height) {
        return (width, height);
    }
    // 竖图转置后按同一套逻辑算，再把结果转置回去（上游同款递归，深度恒 1）。
    if height > width {
        let (w, h) = resized_size(height, width);
        return (h, w);
    }
    let aspect = f64::from(width) / f64::from(height);
    let short_edge = |long_edge: u32| -> u32 {
        ((f64::from(long_edge) / aspect).round_ties_even() as u32).max(1)
    };
    // 沿长边二分：`lo` 恒 fits（1×1 必然 fits），`hi` 恒不 fits（入口已判 width 不 fits）。
    let (mut lo, mut hi) = (1u32, width);
    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        if fits_std_tier(mid, short_edge(mid)) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    (lo, short_edge(lo))
}

/// 从内联图的 base64 载荷里取宽高。只解**前缀**（见 [`IMAGE_HEADER_B64_PREFIX`]）、只读图头不解像素。
/// 任何一步失败（截断处没覆盖到图头 / 非受支持格式 / 含换行等非法 base64 / 宽高为 0）→ `None`，
/// 调用方回退 [`IMAGE_TOKENS_FLOOR`]，与改前行为一致。
fn inline_image_dimensions(data: &str) -> Option<(u32, u32)> {
    use base64::Engine as _;
    // base64 每 4 字符 → 3 字节：截断点必须落在 4 的倍数上，否则整块解码失败。
    let prefix_len = data.len().min(IMAGE_HEADER_B64_PREFIX) / 4 * 4;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&data.as_bytes()[..prefix_len])
        .ok()?;
    let size = imagesize::blob_size(&bytes).ok()?;
    let width = u32::try_from(size.width).ok()?;
    let height = u32::try_from(size.height).ok()?;
    (width > 0 && height > 0).then_some((width, height))
}

/// 图像 token 的口径。**同一张图在两个口径下差一个数量级**，选错方向就会出事，故显式建模而非埋默认值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageTokenBasis {
    /// **保守常数**（[`IMAGE_TOKENS_FLOOR`]），不看宽高。用于 **provider 未定**的路径
    /// （TPM admission 预留、F28 断流兜底账本）。
    ///
    /// ⚠️ **别在这里改成「按宽高算」——哪怕是「跨几家取 min」也不行。** 本网关的识图流量经
    /// OpenAI 兼容 / Anthropic 兼容协议路由到 **40+ 家上游**（sensenova / deepseek / qwen / zhipu /
    /// doubao / hunyuan …，见 `fflocore-providers` 的 `provider_key` 表），各家图像计费口径不同
    /// 且大多无公开文档。枚举两三家西方厂商算出的「下界」**不是这个路由面的下界**：任何一家比它
    /// 便宜，F28 兜底账本就超收（违 D4「宁少勿多」）。
    ///
    /// 要让这条路径变准，唯一正确的解是**把路由选中的 model 传进来、按那一家的口径算**
    /// （三个调用点其实都拿得到 model，缺的是 model→计费口径的映射）；在那之前保持常数。
    ProviderAgnosticFloor,
    /// **按宽高算的代表性视觉 token 数**，用 Anthropic 公开的 patch 公式（标准档）作参考实现。
    /// 目前只给 `/v1/messages/count_tokens` 用。
    ///
    /// ⚠️ **别把它读成「这条路由是 Anthropic」**——那个理由站不住，本网关的
    /// `/v1/messages` 线同样服务 `deepseek-v4-flash#anthropic` / `glm-5.2#anthropic` 这类
    /// **非 Anthropic 后端的原生变体**（ADR 0010），活配置里 19 个模型只有 4 个真是 Anthropic。
    /// 明知如此仍对所有路由用同一条公式，是**权衡后的选择**，依据三条：
    /// 1. 该端点是**上下文余量估算、不计费** ⇒ 错的方向只影响 CC 何时 auto-compact，不影响钱；
    /// 2. 各识图模型的量级相近（1080p 截图普遍几百~一千几百 token），用任一家的真实公式都在
    ///    2 倍以内；而回退常数 50 对**每一家**都错 20~30 倍——那正是本次要修的病；
    /// 3. 「按路由模型选公式」才是正解，但它需要一张 **model→图像计费口径** 的映射表，
    ///    而网关路由面有 40+ 家上游、多数无公开口径。**在那张表做出来之前，
    ///    「非 Anthropic 就退回常数」等于让修复对主力流量失效**（CC 经本网关打的多是 deepseek/glm）。
    ///
    /// ⇒ 要动这里，先做那张映射表；别只把非 Anthropic 路由打回常数。
    AnthropicStandard,
}

/// 单个图像分片的视觉 token 估算。
fn image_part_tokens(part: &fflocore_ir::IrContentPart, basis: ImageTokenBasis) -> u32 {
    use fflocore_ir::IrContentPart;
    let is_image = matches!(
        part,
        IrContentPart::ImageBase64 { .. } | IrContentPart::ImageUrl { .. }
    );
    if !is_image {
        return 0;
    }
    let ImageTokenBasis::AnthropicStandard = basis else {
        return IMAGE_TOKENS_FLOOR;
    };
    match part {
        // `detail=low` 是客户端**显式**点的省钱档（恒定小额、不随分辨率涨）：按宽高算会高估。
        IrContentPart::ImageBase64 { detail, .. } | IrContentPart::ImageUrl { detail, .. }
            if detail
                .as_deref()
                .is_some_and(|d| d.eq_ignore_ascii_case("low")) =>
        {
            IMAGE_TOKENS_FLOOR
        }
        IrContentPart::ImageBase64 { data, .. } => {
            inline_image_dimensions(data).map_or(IMAGE_TOKENS_FLOOR, |(w, h)| {
                let (rw, rh) = resized_size(w, h);
                // ⚠️ `.max(FLOOR)` 不能删：小图的 patch 数可以低到 1（28×28 = 1×1），那对**真** Anthropic
                // 后端是准的，但本端点也服务 `*#anthropic` 等非 Anthropic 路由，而别家对小图有硬底
                // （Gemini 恒 258）。不夹的话小图会从改前的 50 掉到 1 = **比改前更不保守**，
                // 让 CC 的 auto-compact 判断反而退步——这是本次唯一朝「更不保守」方向的回退面，故夹住。
                // 代价：真 Anthropic 路由上小图报 50 而非真值（最多虚报 49 token）。该端点不计费，
                // 且虚报方向 = CC 略早 compact，安全。
                visual_tokens(rw, rh).max(IMAGE_TOKENS_FLOOR)
            })
        }
        // 远端图的字节不在 IR 里（只有 URL），拿不到宽高 → 只能保持常数下界。
        _ => IMAGE_TOKENS_FLOOR,
    }
}

/// F27（审计 R8）：入口请求的 token 估算（admission 预留量）——`instructions` + 各消息 `Text` 分片 +
/// tool_result `Text` + tool_call `arguments`（序列化长）的字节数 ÷ 4，**外加**每张图像一个
/// 保守常数（[`IMAGE_TOKENS_FLOOR`]，**不看宽高**，理由见下）。不含 output 侧（未知）——
/// **低估方向**：预留是下界，实际用量靠 settle 对账补齐；目的只是让并发突发在 admission 即互相
/// 可见，非精确计数。
///
/// 本函数是 **provider 无关**的（调用点在路由定下家之前/之外），故图像走
/// [`ImageTokenBasis::ProviderAgnosticFloor`]——**每张恒计 50，不看宽高**。
/// ⚠️ **别在这里改成按宽高算**（连「跨几家取 min」也不行）：它同时喂 F28 断流兜底**账本**，
/// 而本网关路由到 40+ 家上游、各家图像口径不同，任何一家比估算值便宜就是超收（违 D4）。
/// 完整理由见 [`ImageTokenBasis::ProviderAgnosticFloor`]。
/// 协议已确定是 Anthropic 的地方（`count_tokens`）请用 [`estimate_input_tokens_anthropic`]。
pub fn estimate_input_tokens(ir: &fflocore_ir::IrRequest) -> u64 {
    estimate_input_tokens_with(ir, ImageTokenBasis::ProviderAgnosticFloor)
}

/// 同 [`estimate_input_tokens`]，但图像**按宽高**算（解图头 → Anthropic patch 公式，标准档）。
///
/// 只给 `/v1/messages/count_tokens` 用——CC 每次请求前的预飞，拿返回值判 auto-compact。
/// 那里给常数会把余量报大，正是要修的病；而该端点**不计费**，不存在超收风险。
/// 同一张 1920×1080 截图：本函数给 **1560**，[`estimate_input_tokens`] 给 50。
///
/// ⚠️ 它**也会**作用在 `*#anthropic` 这类非 Anthropic 后端的路由上——这是权衡后的选择而非疏漏，
/// 三条依据与「要改先做什么」见 [`ImageTokenBasis::AnthropicStandard`]。
///
/// ⚠️ 即便在本口径下，以下三类仍回退常数 50（**下界方向**）：
/// - **远端 URL 图**（`ImageUrl`）的字节不在 IR 里，拿不到宽高；
/// - `detail=low`——客户端显式点的省钱档，按宽高算会高估；
/// - 图头落在解码前缀之外、或格式不在 JPEG/PNG/GIF/WebP 之内。
pub fn estimate_input_tokens_anthropic(ir: &fflocore_ir::IrRequest) -> u64 {
    estimate_input_tokens_with(ir, ImageTokenBasis::AnthropicStandard)
}

fn estimate_input_tokens_with(ir: &fflocore_ir::IrRequest, basis: ImageTokenBasis) -> u64 {
    use fflocore_ir::{IrContentPart, IrInputItem};
    // 文本字节 + 图像（图像项返回的是**已折算的 token 数 × 4**，好与文本一起在末尾整除 4）。
    let text_len = |content: &[IrContentPart]| -> usize {
        content
            .iter()
            .map(|p| match p {
                IrContentPart::Text { text } => text.len(),
                _ => image_part_tokens(p, basis) as usize * 4,
            })
            .sum()
    };
    // PERF：只要 tool_call `arguments` 序列化后的**字节数**，无需内容——把 serde 流进一个只累加长度的
    // sink，免为每个 tool_call 落地一个整串 JSON 堆 String（agent 流量 tool_call 参数可极大）。
    fn json_serialized_len(v: &serde_json::Value) -> usize {
        struct CountingWriter(usize);
        impl std::io::Write for CountingWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0 += buf.len();
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut counter = CountingWriter(0);
        // Value 恒可序列化，失败实质不可达；回退 0（估算保守，同旧行为的下界方向）。
        let _ = serde_json::to_writer(&mut counter, v);
        counter.0
    }
    let mut bytes = ir.instructions.as_deref().map_or(0, str::len);
    for item in &ir.input {
        match item {
            IrInputItem::Message { content, .. } => bytes += text_len(content),
            IrInputItem::ToolResult { content, .. } => bytes += text_len(content),
            IrInputItem::ToolCall { arguments, .. } => bytes += json_serialized_len(arguments),
            IrInputItem::Reasoning(_) => {}
        }
    }
    (bytes / 4) as u64
}

/// 单个 vkey 的限额（None = 该指标不限）。
#[derive(Debug, Clone, Copy)]
pub struct RateLimit {
    pub rpm: Option<u64>,
    pub tpm: Option<u64>,
}

/// 限流闸上下文（per-VKey）。照抄 BudgetContext 范式（budget.rs:89-95）。
pub struct RateLimitContext {
    pub vkey: VirtualKeyId,
    /// F27（审计 R8）：admission 预留的估算 token（入口请求文本估算，见 [`estimate_input_tokens`]）。
    /// `0` = 不预留（TPM 退化为只读判历史——估算缺失时的回退，与旧行为一致）。
    pub estimated_tokens: u64,
}

/// 哪个指标触发限流。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateMetric {
    Rpm,
    Tpm,
}

/// 限流判定。`retry_after_secs = None` → 无诚实界限、省略 Retry-After header（spec §6）。
#[derive(Debug, Clone)]
pub enum RateLimitVerdict {
    Allow,
    Throttled {
        metric: RateMetric,
        retry_after_secs: Option<u64>,
    },
}

/// 限流闸抽象（gateway 经 `dyn` 注入；离线可 mock）。照抄 BudgetGate（budget.rs:98-102）。
#[async_trait]
pub trait RateLimitGate: Send + Sync {
    /// 请求前:RPM 原子 +1 判 / TPM 只读历史判。任一超 → Throttled。
    async fn check(&self, ctx: &RateLimitContext) -> RateLimitVerdict;
    /// 响应后(仅 TPM):无条件把实际 token 回填 TPM 桶（与 metering 解耦,失败仅 warn）。
    async fn record_tokens(&self, vkey: &VirtualKeyId, tokens: u64);
    /// F27（审计 R8）：响应后/流尾**对账**——admission 已预留 `reserved`，此处只入差值
    /// `actual − reserved`（可负，桶内 clamp ≥ 0），预留+对账合计恰为实际用量、不双计。
    /// 默认实现 = 全额回填（不支持预留的实现：check 未预留 → 对账即全额）。
    async fn settle_tokens(&self, vkey: &VirtualKeyId, actual: u64, reserved: u64) {
        let _ = reserved;
        self.record_tokens(vkey, actual).await;
    }
    /// 控制台只读内省:返回当前装配的「per-VKey 限流规则」副本（vkey id → RPM/TPM 上限）。
    /// **纯读、不触 Redis**（仅返回**当前生效**的规则——经 [`reload_limits`](RateLimitGate::reload_limits)
    /// 热换后反映新值,非实时滑窗用量）。默认空（mock/未实现 → 视作无规则）;生产 [`RedisRateLimiter`]
    /// 返回其 `limits` map 克隆。
    fn configured_limits(&self) -> HashMap<String, RateLimit> {
        HashMap::new()
    }

    /// 运行时**原子热换**整张 per-VKey 规则表（阶段二：`PUT /admin/ratelimits/{org}` 改 RPM/TPM 后,
    /// 网关重读 `FFLOCORE_RATE_LIMITS` 文件并整体替换,免重启）。默认 no-op（mock/未实现忽略）;生产
    /// [`RedisRateLimiter`] 原子 `store`。**与 [`check`](RateLimitGate::check) 并发安全**：check 在入口
    /// `load` 一次快照、持有到本次判定结束,热换只对**后续**请求生效,不会撕裂在途判定。
    /// 注：同一请求的 `check` 与 [`settle_tokens`](RateLimitGate::settle_tokens) 是**两次独立 load**,热换落在
    /// 二者之间时 settle 按新规则——TPM 对账至多偏差单请求量、≤2 分钟窗口随桶自愈（与 fail-open 降级同性质,benign）。
    fn reload_limits(&self, new: HashMap<String, RateLimit>) {
        let _ = new;
    }
}

/// check 脚本（spec §4，逐字照搬）:KEYS[1]=key_prefix ARGV[1]=limit ARGV[2]=ttl ARGV[3]=incr_by。
/// 回 {allowed(0/1), weighted, prev, curr, ratio}。RPM incr=1(判+增) / TPM incr=0(只读判)。
const CHECK_LUA: &str = r#"
local t = redis.call('TIME'); local now = tonumber(t[1])
local minute = math.floor(now / 60); local ratio = (now % 60) / 60
local ck = KEYS[1]..':'..minute; local pk = KEYS[1]..':'..(minute - 1)
local prev = tonumber(redis.call('GET', pk) or '0')
local curr = tonumber(redis.call('GET', ck) or '0')
local weighted = prev * (1 - ratio) + curr
local over
if tonumber(ARGV[3]) > 0 then over = (weighted + tonumber(ARGV[3]) > tonumber(ARGV[1]))
else over = (weighted >= tonumber(ARGV[1])) end
if over then
  return {0, tostring(weighted), tostring(prev), tostring(curr), tostring(ratio)}
end
if tonumber(ARGV[3]) > 0 then
  redis.call('INCRBY', ck, ARGV[3]); redis.call('EXPIRE', ck, ARGV[2])
end
return {1, tostring(weighted), tostring(prev), tostring(curr), tostring(ratio)}
"#;

/// record 脚本（spec §4，仅 TPM,无条件 INCRBY 永不 throttle）:KEYS[1]=key_prefix ARGV[1]=ttl ARGV[2]=tokens。
const RECORD_LUA: &str = r#"
local t = redis.call('TIME'); local minute = math.floor(tonumber(t[1]) / 60)
local ck = KEYS[1]..':'..minute
redis.call('INCRBY', ck, ARGV[2]); redis.call('EXPIRE', ck, ARGV[1])
return 1
"#;

/// F27 对账脚本（审计 R8）:差值入当前分钟桶（可负）、桶内 clamp ≥ 0。预留与对账可能落不同分钟桶
/// （请求跨分钟）:预留桶留高估值随窗自然衰减、当前桶 clamp 防负——偏保守方向（不少限）。
/// KEYS[1]=key_prefix ARGV[1]=ttl ARGV[2]=delta（i64,可负）。
const RECONCILE_LUA: &str = r#"
local t = redis.call('TIME'); local minute = math.floor(tonumber(t[1]) / 60)
local ck = KEYS[1]..':'..minute
local v = redis.call('INCRBY', ck, ARGV[2])
if v < 0 then redis.call('SET', ck, '0') end
redis.call('EXPIRE', ck, ARGV[1])
return 1
"#;

const TTL_SECS: u64 = 120;

/// fail-closed 拒绝时建议的 Retry-After（秒）：Redis 不可达是瞬时降级，给小退避值引导客户端短退重试。
const FAIL_CLOSED_RETRY_SECS: u64 = 5;

/// 生产实现：Redis 滑窗计数。照抄 DbBudgetEnforcer 范式（budget.rs:105-175）。
/// **key 含 `{enc(vkey)}` hash tag**（spec §4，Cluster slot 预留）；v1 假设单实例/主从。
pub struct RedisRateLimiter {
    conn: redis::aio::ConnectionManager,
    /// vkey 明文 → 限额。[`ArcSwap`] 支持运行时整表原子热换（阶段二 `reload_limits`）——`check`/`record`/
    /// `settle` 各 `load` 一次快照、持有到本次操作结束（单次内一致），热换只对后续请求生效。
    limits: ArcSwap<HashMap<String, RateLimit>>,
    /// 最近一次是否 fail-open（Redis 不可达）——/readyz 暴露降级态（spec §6）。
    degraded: Arc<AtomicBool>,
    /// fail-closed 开关（默认 false=fail-open）：Redis 不可达时拒绝（Throttled）而非放行。由
    /// `FFLOCORE_RATELIMIT_FAIL_CLOSED` 经网关注入——配了限额的 vkey 在依赖故障时改拒绝（安全 vs
    /// 可用性取舍），默认仍 fail-open 向后兼容。
    fail_closed: bool,
}

impl RedisRateLimiter {
    pub fn new(conn: redis::aio::ConnectionManager, limits: HashMap<String, RateLimit>) -> Self {
        Self {
            conn,
            limits: ArcSwap::from_pointee(limits),
            degraded: Arc::new(AtomicBool::new(false)),
            fail_closed: false,
        }
    }

    /// fail-closed 模式开关（链式）：true=Redis 不可达时拒绝而非放行。
    pub fn with_fail_closed(mut self, fail_closed: bool) -> Self {
        self.fail_closed = fail_closed;
        self
    }

    /// /readyz 用：当前是否处于 fail-open 降级。
    pub fn degraded_flag(&self) -> Arc<AtomicBool> {
        self.degraded.clone()
    }

    fn bucket_prefix(vkey: &str, metric: &str) -> String {
        // {enc(vkey)} hash tag 让同 vkey 的 curr/prev 桶落同 slot（spec §4）。
        format!("rl:{{{}}}:{}", encode_vkey(vkey), metric)
    }

    /// 跑 check 脚本,回 (allowed, prev, curr, ratio);Redis 错 → None（调用方 fail-open）。
    async fn run_check(
        &self,
        prefix: &str,
        limit: u64,
        incr_by: u64,
    ) -> Option<(bool, f64, f64, f64)> {
        let mut conn = self.conn.clone();
        let res: redis::RedisResult<Vec<String>> = redis::Script::new(CHECK_LUA)
            .key(prefix)
            .arg(limit)
            .arg(TTL_SECS)
            .arg(incr_by)
            .invoke_async(&mut conn)
            .await;
        match res {
            Ok(v) if v.len() == 5 => {
                let allowed = v[0] == "1";
                let prev = v[2].parse().unwrap_or(0.0);
                let curr = v[3].parse().unwrap_or(0.0);
                let ratio = v[4].parse().unwrap_or(0.0);
                self.degraded.store(false, Ordering::Relaxed);
                Some((allowed, prev, curr, ratio))
            }
            Ok(_) => None,
            Err(e) => {
                // 边沿降噪:仅状态翻转时 warn（spec §6）。
                if !self.degraded.swap(true, Ordering::Relaxed) {
                    tracing::warn!(error = %e, "限流 Redis 不可达，fail-open 放行（降级）");
                }
                None
            }
        }
    }
}

#[async_trait]
impl RateLimitGate for RedisRateLimiter {
    /// 返回**当前生效**的限额 map 克隆（控制台只读内省;纯内存,不触 Redis;反映 `reload_limits` 热换）。
    fn configured_limits(&self) -> HashMap<String, RateLimit> {
        self.limits.load().as_ref().clone()
    }

    /// 原子整表热换（阶段二写端点 + reload）：换上新 map,后续 `check`/`record`/`settle` 立即按新规则。
    fn reload_limits(&self, new: HashMap<String, RateLimit>) {
        self.limits.store(Arc::new(new));
    }

    async fn check(&self, ctx: &RateLimitContext) -> RateLimitVerdict {
        // 入口 `load` 一次快照、持有到本次判定结束（单请求内一致；并发 reload 只影响后续请求）。
        let limits = self.limits.load();
        let Some(rl) = limits.get(&ctx.vkey.0) else {
            return RateLimitVerdict::Allow; // 未配限额 → 放行
        };
        // RPM:原子 +1 判（incr=1）。
        if let Some(limit) = rl.rpm {
            let prefix = Self::bucket_prefix(&ctx.vkey.0, "rpm");
            match self.run_check(&prefix, limit, 1).await {
                Some((allowed, prev, curr, ratio)) if !allowed => {
                    return RateLimitVerdict::Throttled {
                        metric: RateMetric::Rpm,
                        retry_after_secs: honest_retry_after(prev, curr, 1.0, limit, ratio),
                    };
                }
                Some(_) => {} // 放行，继续看 TPM。
                // Redis 不可达：fail_closed → 拒绝（不放行）；否则 fail-open 继续看 TPM。
                None if self.fail_closed => {
                    return RateLimitVerdict::Throttled {
                        metric: RateMetric::Rpm,
                        retry_after_secs: Some(FAIL_CLOSED_RETRY_SECS),
                    };
                }
                None => {}
            }
        }
        // TPM（F27 审计 R8）:admission 原子「判+预留」估算 token（同 RPM 模式——旧 incr=0 只读判
        // 历史让并发突发全读 below-limit 桶全放行，超额 ≈ 并发×单请求 token）。流尾/响应后由
        // [`settle_tokens`](RateLimitGate::settle_tokens) 按实际用量对账差值。估算=0 → 退化为只读判
        // （与旧行为一致，作估算缺失的回退）。
        if let Some(limit) = rl.tpm {
            let prefix = Self::bucket_prefix(&ctx.vkey.0, "tpm");
            let est = ctx.estimated_tokens;
            match self.run_check(&prefix, limit, est).await {
                Some((allowed, prev, curr, ratio)) if !allowed => {
                    return RateLimitVerdict::Throttled {
                        metric: RateMetric::Tpm,
                        retry_after_secs: honest_retry_after(prev, curr, est as f64, limit, ratio),
                    };
                }
                Some(_) => {}
                // Redis 不可达：fail_closed → 拒绝；否则 fail-open 放行。
                None if self.fail_closed => {
                    return RateLimitVerdict::Throttled {
                        metric: RateMetric::Tpm,
                        retry_after_secs: Some(FAIL_CLOSED_RETRY_SECS),
                    };
                }
                None => {}
            }
        }
        RateLimitVerdict::Allow
    }

    async fn record_tokens(&self, vkey: &VirtualKeyId, tokens: u64) {
        let limits = self.limits.load();
        let Some(rl) = limits.get(&vkey.0) else {
            return;
        };
        if rl.tpm.is_none() || tokens == 0 {
            return;
        }
        let prefix = Self::bucket_prefix(&vkey.0, "tpm");
        let mut conn = self.conn.clone();
        let res: redis::RedisResult<i64> = redis::Script::new(RECORD_LUA)
            .key(&prefix)
            .arg(TTL_SECS)
            .arg(tokens)
            .invoke_async(&mut conn)
            .await;
        if let Err(e) = res
            && !self.degraded.swap(true, Ordering::Relaxed)
        {
            tracing::warn!(error = %e, "限流 TPM 回填失败（降级，fail-open）");
        }
    }

    /// F27：对账（admission 预留 → 实际用量）。差值 `actual − reserved` 入桶（可负、桶内 clamp≥0），
    /// 预留+对账合计恰为实际、不双计。`actual=0` 且有预留也要跑（把预留还回去——区别于
    /// `record_tokens` 的 0 即跳过）。降级（Redis 不可达）时 check 未预留而对账带 reserved 会
    /// 少计差值——fail-open 姿态下可接受（窗口 ≤2 分钟自愈）。
    async fn settle_tokens(&self, vkey: &VirtualKeyId, actual: u64, reserved: u64) {
        let limits = self.limits.load();
        let Some(rl) = limits.get(&vkey.0) else {
            return;
        };
        if rl.tpm.is_none() {
            return;
        }
        let delta = actual as i64 - reserved as i64;
        if delta == 0 {
            return;
        }
        let prefix = Self::bucket_prefix(&vkey.0, "tpm");
        let mut conn = self.conn.clone();
        let res: redis::RedisResult<i64> = redis::Script::new(RECONCILE_LUA)
            .key(&prefix)
            .arg(TTL_SECS)
            .arg(delta)
            .invoke_async(&mut conn)
            .await;
        if let Err(e) = res
            && !self.degraded.swap(true, Ordering::Relaxed)
        {
            tracing::warn!(error = %e, "限流 TPM 对账失败（降级，fail-open）");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weighted_decays_previous_window() {
        // prev=100,curr=0,半窗 → 50
        assert!((weighted_count(100, 0, 0.5) - 50.0).abs() < 1e-9);
        // 窗口起点 ratio=0 → prev 全计
        assert!((weighted_count(100, 0, 0.0) - 100.0).abs() < 1e-9);
        // 窗口末 ratio→1 → prev 衰减殆尽，仅 curr
        assert!((weighted_count(100, 7, 1.0) - 7.0).abs() < 1e-9);
    }

    #[test]
    fn rpm_throttle_allows_exactly_limit() {
        // RPM 拦 = weighted + 1 > limit；limit=60：weighted=59 放、60 拦
        assert!(!rpm_throttled(59.0, 60));
        assert!(rpm_throttled(60.0, 60));
    }

    #[test]
    fn tpm_throttle_blocks_when_history_at_limit() {
        // TPM 拦 = weighted >= limit（codex v2 P2：正好满即拦下一个）
        assert!(!tpm_throttled(99_999.0, 100_000));
        assert!(tpm_throttled(100_000.0, 100_000), "正好满应拦");
        assert!(tpm_throttled(100_001.0, 100_000));
    }

    #[test]
    fn retry_after_current_window_decay() {
        // prev=120,curr=0,limit=100,ratio=0,incr=1(RPM)：需 prev*(1-r) <= 99 → r >= 1-99/120=0.175 → 0.175*60≈10.5s → ceil=11
        let r = honest_retry_after(120.0, 0.0, 1.0, 100, 0.0).unwrap();
        assert_eq!(r, 11);
    }

    #[test]
    fn retry_after_rolls_to_next_window_when_curr_heavy() {
        // TPM：prev=0,curr=250000(2.5×),limit=100000,ratio=0.75,incr=0
        // 当窗 r→1 时 weighted=curr*(1-r)→0 但要等 curr 滚成 prev 再衰减；解出应 > 当窗剩余(0.25*60=15s)
        let r = honest_retry_after(0.0, 250_000.0, 0.0, 100_000, 0.75).unwrap();
        assert!(r > 15, "重 curr 桶滚动后仍需更久, got {r}");
    }

    #[test]
    fn retry_after_none_when_increment_exceeds_limit() {
        // 单请求增量 > 整个 limit：永不过 → None（省略 header）
        assert_eq!(honest_retry_after(0.0, 0.0, 100_001.0, 100_000, 0.0), None);
    }

    #[test]
    fn retry_after_clamps_positive_fraction_to_one() {
        // 解出 0.3s 的正延迟 → ceil/clamp ≥ 1（防 Retry-After:0 立即二次 429）
        let r = honest_retry_after(101.0, 0.0, 1.0, 100, 0.0).unwrap();
        assert!(r >= 1, "正小数延迟须 clamp≥1, got {r}");
    }

    #[test]
    fn retry_after_solves_next_window_when_curr_alone_exceeds() {
        // codex final P2：prev=0,curr=60(当窗已占满),limit=60,ratio=0.5 → 当窗无解,等下一窗 curr 滚成 prev 衰减。
        // 正确 = boundary(30s) + curr 衰减到容纳 1 个的 r1*60(≈1s) ≈ 31s,而非旧兜底「boundary+整窗」=90s。
        let r = honest_retry_after(0.0, 60.0, 1.0, 60, 0.5).unwrap();
        assert!(
            (31..=32).contains(&r),
            "等下一窗衰减≈31s(浮点 ceil 可能 32),远小于旧兜底 90s, got {r}"
        );
    }

    #[test]
    fn billable_tokens_excludes_all_detail_subsets() {
        // TZ 归一:input_tokens 已含 cached+cache_write,output_tokens 已含 reasoning——两侧的明细字段
        // 都是同一批 token 的分解,一律不重复加(否则双计、过早限流;cached 侧 codex final P2、
        // reasoning 侧 #524 三审 P1)。
        let u = fflocore_ir::IrUsage {
            input_tokens: 1000,
            output_tokens: 200,
            reasoning_tokens: 50,
            cached_tokens: 800,
            cache_write_tokens: 100,
        };
        assert_eq!(
            billable_tokens(&u),
            1200,
            "1000+200,不再加 cached(800)/cache_write(100)/reasoning(50)"
        );
    }

    /// 造一张**只有图头**的合法 PNG（24 字节：8 字节签名 + IHDR 长度/类型 + 大端宽高），base64 后
    /// 塞进 `ImageBase64.data`。imagesize 只读到 0x18 为止，故无需 IHDR 正文与 CRC。
    fn png_header_b64(width: u32, height: u32) -> String {
        use base64::Engine as _;
        let mut bytes = Vec::with_capacity(24);
        bytes.extend_from_slice(b"\x89PNG\r\n\x1a\n"); // 签名
        bytes.extend_from_slice(&13u32.to_be_bytes()); // IHDR 长度
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes()); // 偏移 0x10
        bytes.extend_from_slice(&height.to_be_bytes()); // 偏移 0x14
        base64::engine::general_purpose::STANDARD.encode(&bytes)
    }

    /// 缩放/计数规则钉死在**官方参考实现的公开数值**上（vision-coordinates「How Claude resizes and
    /// pads images」的两个正文例子 + vision「Resolution and token cost」表的标准档列）。
    /// 这些是外部契约：上游改档位或改 patch 尺寸时，这个测试是第一个报警的地方。
    #[test]
    fn image_visual_tokens_match_official_reference() {
        // 正文明写的两个缩放结果——**不能按「缩到边长上限」手算**（1920×1080 是 1456×819 而非 1568×882）。
        assert_eq!(resized_size(1920, 1080), (1456, 819), "16:9 截图");
        assert_eq!(resized_size(1075, 1520), (924, 1307), "A4@130DPI 竖版扫描");
        // 未超限的原样返回（两条上限都没碰到）。
        assert_eq!(resized_size(200, 200), (200, 200));
        assert_eq!(resized_size(1092, 1092), (1092, 1092));

        // 官方表格「标准档 tokens」列逐行核对。
        let tokens = |w: u32, h: u32| {
            let (rw, rh) = resized_size(w, h);
            visual_tokens(rw, rh)
        };
        assert_eq!(tokens(200, 200), 64, "0.04MP");
        assert_eq!(tokens(1000, 1000), 1296, "1MP");
        assert_eq!(tokens(1092, 1092), 1521, "1.19MP");
        assert_eq!(tokens(1920, 1080), 1560, "2.07MP");
        assert_eq!(tokens(2000, 1500), 1564, "3MP");
        assert_eq!(tokens(3840, 2160), 1560, "8.29MP");
        // 缩放后恒不超标准档预算——这条守住「跨模型下界」的前提。
        // 末两组是**敌意图头**：宽高来自图头裸 u32、无人校验，早期版本会在这里整数溢出。
        for (w, h) in [
            (8000, 8000),
            (8000, 100),
            (100, 8000),
            (1, 1),
            (1, 4000),
            (u32::MAX, u32::MAX),
            (u32::MAX, 1),
        ] {
            let (rw, rh) = resized_size(w, h);
            assert!(
                visual_tokens(rw, rh) <= IMAGE_STD_MAX_VISUAL_TOKENS,
                "{w}x{h} 缩到 {rw}x{rh} 仍超预算"
            );
        }
    }

    /// 🔴 codex 复审两轮发现的回归守卫：**provider 未定的路径恒计常数，不看宽高**。
    ///
    /// 它同时喂 F28 断流兜底账本，而本网关经 OpenAI/Anthropic 兼容协议路由到 40+ 家上游、
    /// 各家图像口径不同 ⇒ 任何「按宽高算」（哪怕是跨几家取 min）都可能比某家真实开销高 = 超收。
    /// 这条测试就是拦「有人觉得这里也该变准」的闸。
    #[test]
    fn provider_agnostic_basis_ignores_dimensions() {
        use fflocore_ir::IrContentPart;
        // 尺寸从 1×1 到 8K，通用口径一律 50——**与宽高完全无关**。
        for (w, h) in [
            (1, 1),
            (200, 200),
            (1000, 1000),
            (1920, 1080),
            (3840, 2160),
            (8000, 8000),
        ] {
            let part = IrContentPart::ImageBase64 {
                mime: "image/png".into(),
                data: png_header_b64(w, h),
                detail: None,
            };
            assert_eq!(
                image_part_tokens(&part, ImageTokenBasis::ProviderAgnosticFloor),
                IMAGE_TOKENS_FLOOR,
                "{w}x{h}: provider 未定时不得按宽高算"
            );
            // 同一张图在 Anthropic 口径下**必须**给出实数——否则本次修复等于没做。
            assert!(
                image_part_tokens(&part, ImageTokenBasis::AnthropicStandard) > 0,
                "{w}x{h}: Anthropic 口径应给出实数"
            );
        }
    }

    /// 图像 token 随分辨率增长——这是本次修复的核心行为，改前一张 1920×1080 截图恒计 50。
    /// 只在**协议已确定是 Anthropic** 的口径上成立（`count_tokens` 端点走它）。
    #[test]
    fn estimate_input_tokens_scales_inline_images_by_resolution() {
        use fflocore_ir::{IrContentPart, IrInputItem, IrRequest, Role};
        let one_image = |data: String, detail: Option<String>| IrRequest {
            input: vec![IrInputItem::Message {
                role: Role::User,
                content: vec![IrContentPart::ImageBase64 {
                    mime: "image/png".into(),
                    data,
                    detail,
                }],
            }],
            ..Default::default()
        };
        let png_1080p = png_header_b64(1920, 1080);
        // Anthropic 口径：1920×1080 截图 = 1560 token，而非改前的常数 50。
        assert_eq!(
            estimate_input_tokens_anthropic(&one_image(png_1080p.clone(), None)),
            1560
        );
        // 同一请求走通用（provider 未定）口径仍是 50——两个口径必须分得清。
        assert_eq!(
            estimate_input_tokens(&one_image(png_1080p.clone(), None)),
            IMAGE_TOKENS_FLOOR as u64
        );
        // 小图按实际尺寸走低（200×200 = 64，仍高于常数下界故不被夹）。
        assert_eq!(
            estimate_input_tokens_anthropic(&one_image(png_header_b64(200, 200), None)),
            64
        );
        // ★本次修复**不得让任何一张图比改前更不保守**：极小图的 patch 数低到 1（28×28），
        // 但本端点也服务非 Anthropic 路由（别家对小图有硬底，Gemini 恒 258）⇒ 夹在常数下界上。
        for (w, h) in [(1, 1), (28, 28), (100, 100), (196, 196)] {
            assert_eq!(
                estimate_input_tokens_anthropic(&one_image(png_header_b64(w, h), None)),
                IMAGE_TOKENS_FLOOR as u64,
                "{w}x{h}: 小图不得掉到改前（恒 50）之下"
            );
        }
        // `detail=low` 是客户端点的省钱档：按宽高算会高估，故连 Anthropic 口径也保持常数。
        assert_eq!(
            estimate_input_tokens_anthropic(&one_image(png_1080p, Some("low".into()))),
            IMAGE_TOKENS_FLOOR as u64
        );
        // 解不出宽高（非图像载荷）→ 回退常数下界，与改前行为一致。
        assert_eq!(
            estimate_input_tokens_anthropic(&one_image("QUJD".repeat(1000), None)),
            IMAGE_TOKENS_FLOOR as u64
        );
    }

    /// F27：估算器口径钉死——instructions + 消息/tool_result Text 分片 + tool_call arguments 字节 ÷ 4；
    /// **拿不到宽高的图每张计 50 token 下界**；reasoning 节点不计（低估方向：预留是下界，settle 对账补齐）。
    #[test]
    fn estimate_input_tokens_counts_text_bytes_over_four() {
        use fflocore_ir::{IrContentPart, IrInputItem, IrRequest, Role};
        let ir = IrRequest {
            instructions: Some("aaaa".into()), // 4 字节
            input: vec![
                IrInputItem::Message {
                    role: Role::User,
                    content: vec![
                        IrContentPart::Text {
                            text: "12345678".into(), // 8 字节
                        },
                        IrContentPart::ImageUrl {
                            url: "https://example.com/very-long-url-not-counted".into(),
                            detail: None,
                        },
                    ],
                },
                IrInputItem::ToolResult {
                    call_id: "c1".into(),
                    content: vec![IrContentPart::Text {
                        text: "bbbb".into(), // 4 字节
                    }],
                },
            ],
            ..Default::default()
        };
        // 文本 (4 + 8 + 4) / 4 = 4，外加 1 张图 × 50 token 下界 = 54。
        // 注意 URL 长度**不**计入（图按张计，不按 URL 字节）。
        assert_eq!(estimate_input_tokens(&ir), 54);
        // 空请求 → 0（估算缺失回退：TPM 只读判）。
        assert_eq!(estimate_input_tokens(&IrRequest::default()), 0);
    }

    /// 识图流量不得再按 0 token 计——它同时决定 TPM admission 预留、F28 断流兜底账本行，以及
    /// Anthropic `count_tokens` 端点的返回值（CC 的 auto-compact 判据）。
    #[test]
    fn estimate_input_tokens_counts_inline_images() {
        use fflocore_ir::{IrContentPart, IrInputItem, IrRequest, Role};
        let with_images = IrRequest {
            input: vec![IrInputItem::Message {
                role: Role::User,
                content: vec![
                    IrContentPart::Text {
                        text: "这是什么".into(), // 12 字节（中文 3 字节/字）
                    },
                    IrContentPart::ImageBase64 {
                        mime: "image/png".into(),
                        data: png_header_b64(1000, 1000), // 1MP：Anthropic 口径 1296，通用口径 50
                        detail: None,
                    },
                    IrContentPart::ImageBase64 {
                        mime: "image/png".into(),
                        data: "QUJD".into(), // 解不出图头 → 回退 50
                        detail: None,
                    },
                ],
            }],
            ..Default::default()
        };
        // 通用（provider 未定）口径：12/4 = 3 文本 + 2 张图 × 50 = 103，与改前逐字一致。
        assert_eq!(estimate_input_tokens(&with_images), 103);
        // Anthropic 口径：3 + 1296（1000×1000）+ 50（宽高未知回退）= 1349。两个口径必须分得清。
        assert_eq!(estimate_input_tokens_anthropic(&with_images), 1349);
    }

    #[test]
    fn encode_vkey_is_injective_and_collision_free() {
        // 含 ':' 的对抗 vkey 不与他人桶碰撞（spec §4 key 隔离）
        let a = encode_vkey("vk:rpm:0");
        let b = encode_vkey("vk");
        assert_ne!(a, b);
        // 同 vkey → 同编码（双射）
        assert_eq!(encode_vkey("vk_acme"), encode_vkey("vk_acme"));
        // 编码结果不含 ':'（不会污染 key 分隔符）
        assert!(!a.contains(':'));
    }

    #[test]
    fn rate_limit_lookup_none_means_unlimited() {
        use std::collections::HashMap;
        let mut m: HashMap<String, RateLimit> = HashMap::new();
        m.insert(
            "vk_acme".into(),
            RateLimit {
                rpm: Some(60),
                tpm: None,
            },
        );
        assert!(m.contains_key("vk_acme"));
        assert!(!m.contains_key("vk_unknown"), "未列 vkey → 无限额放行");
        let rl = m.get("vk_acme").unwrap();
        assert_eq!(rl.rpm, Some(60));
        assert_eq!(rl.tpm, None);
    }

    // ── Redis 触库（env-gated；缺 FFLOCORE_TEST_REDIS_URL 自跳过）──
    async fn test_limiter(limits: Vec<(&str, RateLimit)>) -> Option<RedisRateLimiter> {
        let url = std::env::var("FFLOCORE_TEST_REDIS_URL").ok()?;
        let client = redis::Client::open(url).ok()?;
        let conn = redis::aio::ConnectionManager::new(client).await.ok()?;
        let map = limits
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        Some(RedisRateLimiter::new(conn, map))
    }
    fn vk(s: &str) -> VirtualKeyId {
        VirtualKeyId(s.to_string())
    }
    /// 每次运行唯一的 vkey 后缀（仿 budget_enforcement.rs::nonce）：桶名带 120s TTL，固定 vkey
    /// 会让 120s 内的二次运行撞上残留计数 → 非幂等。用纳秒级 nonce 隔离每次运行的桶。
    fn nonce() -> String {
        use std::time::{SystemTime, UNIX_EPOCH};
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时间应晚于 UNIX 纪元")
            .as_nanos();
        format!("{n}")
    }

    #[tokio::test]
    #[ignore = "需 FFLOCORE_TEST_REDIS_URL"]
    async fn rpm_throttles_after_limit() {
        let key = format!("vk_rpm_{}", nonce());
        let Some(g) = test_limiter(vec![(
            key.as_str(),
            RateLimit {
                rpm: Some(3),
                tpm: None,
            },
        )])
        .await
        else {
            return;
        };
        let ctx = RateLimitContext {
            vkey: vk(&key),
            estimated_tokens: 0,
        };
        let mut allowed = 0;
        for _ in 0..5 {
            if matches!(g.check(&ctx).await, RateLimitVerdict::Allow) {
                allowed += 1;
            }
        }
        assert_eq!(allowed, 3, "limit=3 → 恰放行 3 个");
    }

    #[tokio::test]
    #[ignore = "需 FFLOCORE_TEST_REDIS_URL"]
    async fn tpm_throttles_after_backfill() {
        let key = format!("vk_tpm_{}", nonce());
        let Some(g) = test_limiter(vec![(
            key.as_str(),
            RateLimit {
                rpm: None,
                tpm: Some(100),
            },
        )])
        .await
        else {
            return;
        };
        let ctx = RateLimitContext {
            vkey: vk(&key),
            estimated_tokens: 0,
        };
        assert!(
            matches!(g.check(&ctx).await, RateLimitVerdict::Allow),
            "桶空先放行"
        );
        g.record_tokens(&vk(&key), 100).await; // 回填到满
        assert!(
            matches!(
                g.check(&ctx).await,
                RateLimitVerdict::Throttled {
                    metric: RateMetric::Tpm,
                    ..
                }
            ),
            "历史已满（>=limit）→ 下个请求拦（codex v2 P2 边界）"
        );
    }

    #[tokio::test]
    #[ignore = "需 FFLOCORE_TEST_REDIS_URL"]
    async fn keys_isolated_across_vkeys() {
        let n = nonce();
        let key_a = format!("vk_iso_a_{n}");
        let key_b = format!("vk_iso_b_{n}");
        let Some(g) = test_limiter(vec![
            (
                key_a.as_str(),
                RateLimit {
                    rpm: Some(1),
                    tpm: None,
                },
            ),
            (
                key_b.as_str(),
                RateLimit {
                    rpm: Some(1),
                    tpm: None,
                },
            ),
        ])
        .await
        else {
            return;
        };
        let ctx_a = RateLimitContext {
            vkey: vk(&key_a),
            estimated_tokens: 0,
        };
        let _ = g.check(&ctx_a).await; // 用掉 a 的额度
        assert!(
            matches!(
                g.check(&RateLimitContext {
                    vkey: vk(&key_b),
                    estimated_tokens: 0
                })
                .await,
                RateLimitVerdict::Allow
            ),
            "b 不受 a 影响"
        );
    }

    #[tokio::test]
    #[ignore = "需 FFLOCORE_TEST_REDIS_URL"]
    async fn colliding_vkey_does_not_share_bucket() {
        // 含 ':' 的对抗 vkey 不与他人桶碰撞（spec §4 / completeness P1）。
        // 两 vkey 共享同一 nonce 前缀、仅差一段 ':' 后缀 —— 朴素拼接会撞桶，hex 编码必须不撞。
        let n = nonce();
        let key_colliding = format!("{n}:rpm:0");
        let key_bare = n.clone();
        let Some(g) = test_limiter(vec![
            (
                key_colliding.as_str(),
                RateLimit {
                    rpm: Some(1),
                    tpm: None,
                },
            ),
            (
                key_bare.as_str(),
                RateLimit {
                    rpm: Some(1),
                    tpm: None,
                },
            ),
        ])
        .await
        else {
            return;
        };
        let _ = g
            .check(&RateLimitContext {
                vkey: vk(&key_colliding),
                estimated_tokens: 0,
            })
            .await;
        assert!(
            matches!(
                g.check(&RateLimitContext {
                    vkey: vk(&key_bare),
                    estimated_tokens: 0
                })
                .await,
                RateLimitVerdict::Allow
            ),
            "编码后含 ':' 的 vkey 不污染别人的桶"
        );
    }

    #[tokio::test]
    #[ignore = "需 FFLOCORE_TEST_REDIS_URL"]
    async fn concurrent_admissions_respect_limit_atomically() {
        // Lua 原子性核心证明:limit+K 并发只放行 limit 个（spec §8）。
        let key = format!("vk_conc_{}", nonce());
        let Some(g) = test_limiter(vec![(
            key.as_str(),
            RateLimit {
                rpm: Some(10),
                tpm: None,
            },
        )])
        .await
        else {
            return;
        };
        let g = Arc::new(g);
        let mut handles = Vec::new();
        for _ in 0..30 {
            let g = g.clone();
            let key = key.clone();
            handles.push(tokio::spawn(async move {
                let ctx = RateLimitContext {
                    vkey: vk(&key),
                    estimated_tokens: 0,
                };
                matches!(g.check(&ctx).await, RateLimitVerdict::Allow)
            }));
        }
        let mut allowed = 0;
        for h in handles {
            if h.await.unwrap() {
                allowed += 1;
            }
        }
        assert_eq!(allowed, 10, "并发 30 打 limit=10 → 恰 10 个 Allow（原子）");
    }

    /// F27（审计 R8）：TPM admission 原子预留——估算 token 在 check 时即入桶（同 RPM 模式），
    /// 后续 admit 立刻可见。旧行为（incr=0 只读 + 事后回填）下三个 admit 全读 below-limit
    /// 历史桶全放行（突发超额 ≈ 并发 × 单请求 token）。limit=1000、估算 400/请求：
    /// #1 过（0+400 入桶）、#2 过（400+400 入桶）、#3 拦（800+400 > 1000）。
    #[tokio::test]
    #[ignore = "需 FFLOCORE_TEST_REDIS_URL"]
    async fn tpm_admission_reserves_estimate_atomically() {
        let key = format!("vk_tpmres_{}", nonce());
        let Some(g) = test_limiter(vec![(
            key.as_str(),
            RateLimit {
                rpm: None,
                tpm: Some(1000),
            },
        )])
        .await
        else {
            return;
        };
        let ctx = RateLimitContext {
            vkey: vk(&key),
            estimated_tokens: 400,
        };
        let mut verdicts = Vec::new();
        for _ in 0..3 {
            verdicts.push(matches!(g.check(&ctx).await, RateLimitVerdict::Allow));
        }
        assert_eq!(
            verdicts,
            vec![true, true, false],
            "估算 400×3 打 limit=1000：前两个预留共 800，第三个 800+400>1000 应拦"
        );
    }

    /// F27：settle 对账——实际用量 − 预留差值入桶（预留+对账合计 = 实际，不双计不漏计）。
    /// 预留 400、实际 100 → settle 后桶应为 100：再 admit 估算 850（100+850≤1000）应过；
    /// 若桶仍是 400（未对账）则 400+850>1000 会误拦；继而 admit 估算 950（950+950>1000... 100+950>1000）应拦，
    /// 证明桶非空也非双计（500/800 等错误值会让两个断言至少一个翻车）。
    #[tokio::test]
    #[ignore = "需 FFLOCORE_TEST_REDIS_URL"]
    async fn tpm_settle_reconciles_to_actual_usage() {
        let key = format!("vk_tpmrec_{}", nonce());
        let Some(g) = test_limiter(vec![(
            key.as_str(),
            RateLimit {
                rpm: None,
                tpm: Some(1000),
            },
        )])
        .await
        else {
            return;
        };
        // admission 预留 400。
        let ctx = RateLimitContext {
            vkey: vk(&key),
            estimated_tokens: 400,
        };
        assert!(matches!(g.check(&ctx).await, RateLimitVerdict::Allow));
        // 实际只用了 100 → 对账（差值 -300 入桶，桶 400→100）。
        g.settle_tokens(&vk(&key), 100, 400).await;
        // 桶=100：估算 850 应过（100+850 ≤ 1000）。
        let ctx_850 = RateLimitContext {
            vkey: vk(&key),
            estimated_tokens: 850,
        };
        assert!(
            matches!(g.check(&ctx_850).await, RateLimitVerdict::Allow),
            "对账后桶应回落到实际 100（400 未对账会误拦 850）"
        );
        // 桶=950（100+刚预留的 850）：估算 100 应拦（950+100 > 1000），证明桶确有累计、非清零。
        let ctx_100 = RateLimitContext {
            vkey: vk(&key),
            estimated_tokens: 100,
        };
        assert!(
            matches!(
                g.check(&ctx_100).await,
                RateLimitVerdict::Throttled {
                    metric: RateMetric::Tpm,
                    ..
                }
            ),
            "950+100>1000 应拦（桶被清零/漏计会误放）"
        );
    }

    /// 阶段二：`reload_limits` 原子整表热换——换后 `configured_limits` 反映新值,且 `check` 按新限额执行
    /// （证明 check 读的是热换后的快照,而非构造期旧值）。rpm 5→1 后第 2 个请求即被拦；再换空表 → 放行。
    #[tokio::test]
    #[ignore = "需 FFLOCORE_TEST_REDIS_URL"]
    async fn reload_limits_hot_swaps_rules() {
        let key = format!("vk_reload_{}", nonce());
        let Some(g) = test_limiter(vec![(
            key.as_str(),
            RateLimit {
                rpm: Some(5),
                tpm: None,
            },
        )])
        .await
        else {
            return;
        };
        // 初始：configured_limits 反映 rpm=5。
        assert_eq!(g.configured_limits().get(&key).and_then(|r| r.rpm), Some(5));
        // 热换成 rpm=1。
        let mut new = HashMap::new();
        new.insert(
            key.clone(),
            RateLimit {
                rpm: Some(1),
                tpm: None,
            },
        );
        g.reload_limits(new);
        assert_eq!(
            g.configured_limits().get(&key).and_then(|r| r.rpm),
            Some(1),
            "configured_limits 应反映热换后的新值"
        );
        // check 现按 rpm=1：第 1 个放行、其余拦（证明 check 读热换后快照而非旧 rpm=5）。
        let ctx = RateLimitContext {
            vkey: vk(&key),
            estimated_tokens: 0,
        };
        let mut allowed = 0;
        for _ in 0..3 {
            if matches!(g.check(&ctx).await, RateLimitVerdict::Allow) {
                allowed += 1;
            }
        }
        assert_eq!(allowed, 1, "热换 rpm=1 后恰放行 1 个");
        // 热换成空表（移除该 vkey 规则）→ 无限额放行。
        g.reload_limits(HashMap::new());
        assert!(
            matches!(g.check(&ctx).await, RateLimitVerdict::Allow),
            "移除规则后无限额放行"
        );
        assert!(g.configured_limits().is_empty(), "热换空表后无规则");
    }

    #[tokio::test]
    #[ignore = "需 FFLOCORE_TEST_REDIS_URL"]
    async fn fail_open_on_bad_redis() {
        // 指向坏地址 → check 放行 + degraded 置位。
        let client = redis::Client::open("redis://127.0.0.1:6390").unwrap(); // 无人监听
        let Ok(conn) = redis::aio::ConnectionManager::new(client).await else {
            return;
        };
        let mut m = HashMap::new();
        m.insert(
            "vk_fo".to_string(),
            RateLimit {
                rpm: Some(1),
                tpm: None,
            },
        );
        let g = RedisRateLimiter::new(conn, m);
        assert!(
            matches!(
                g.check(&RateLimitContext {
                    vkey: vk("vk_fo"),
                    estimated_tokens: 0
                })
                .await,
                RateLimitVerdict::Allow
            ),
            "Redis 挂 → fail-open"
        );
        assert!(g.degraded_flag().load(Ordering::Relaxed), "degraded 置位");
    }

    #[tokio::test]
    #[ignore = "需 FFLOCORE_TEST_REDIS_URL"]
    async fn fail_closed_on_bad_redis() {
        // 同坏地址 + fail_closed → check 拒绝（Throttled）而非放行（A2 安全 vs 可用性取舍）。
        let client = redis::Client::open("redis://127.0.0.1:6390").unwrap(); // 无人监听
        let Ok(conn) = redis::aio::ConnectionManager::new(client).await else {
            return;
        };
        let mut m = HashMap::new();
        m.insert(
            "vk_fc".to_string(),
            RateLimit {
                rpm: Some(1),
                tpm: None,
            },
        );
        let g = RedisRateLimiter::new(conn, m).with_fail_closed(true);
        assert!(
            matches!(
                g.check(&RateLimitContext {
                    vkey: vk("vk_fc"),
                    estimated_tokens: 0
                })
                .await,
                RateLimitVerdict::Throttled {
                    metric: RateMetric::Rpm,
                    ..
                }
            ),
            "Redis 挂 + fail_closed → 拒绝（不放行）"
        );
        assert!(g.degraded_flag().load(Ordering::Relaxed), "degraded 置位");
    }
}
