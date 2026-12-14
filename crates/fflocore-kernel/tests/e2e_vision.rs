//! 识图（内联 base64 图像）整链回归 —— 真实嵌入内核 + stock dummy provider（离线、无网络、无 key）。
//!
//! 钉住三件曾各自打断识图的事（dsh 客户端报「同一模型纯文本 200、带图 502」的合成根因）：
//!   1. IR `ImageBase64` 出栈为 TZ `File::Base64`（**非** `File::Url`）——走 Url 分支 TZ 会去 GET
//!      一个 `data:` URI，整请求必失败；字节级断言在 `src/downgrade.rs` 单测，此处验整链抵达 provider。
//!   2. 活配置必须声明 `[object_storage]`——TZ 对**任何** File 输入（URL 与内联 base64 皆然）都要求它，
//!      未配即 `ObjectStoreUnconfigured`，网关侧收敛成 502「上游推理暂不可用」且换模型无用。
//!   3. `disabled` 足矣：TZ 不写盘、只把图片字节转给上游（FFLO 的内容留存走自建 ClickHouse）。
//!
//! stock dummy 的 `extract_images` 模型把请求里的 File 块原样序列化进响应文本，故能断言图片**确实**
//! 穿过内核抵达 provider，而不只是「没报错」。
//!
//! ⚠️ 嵌入内核要求多线程 runtime（`block_in_place`，见 `TensorZeroKernel::embedded`）。

use std::path::Path;

use fflocore_ir::{IrContentPart, IrInputItem, IrOutputItem, IrRequest, Role};
use fflocore_kernel::{KernelOutput, KernelRequest, ReliabilityKernel, Route, TensorZeroKernel};

/// 1x1 PNG 的 base64（不带 `data:` 前缀——IR / TZ `Base64File` 的契约）。
const PNG_1X1: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGMAAQAABQABDQottAAAAABJRU5ErkJggg==";

/// dummy `extract_images` 把收到的 File 块序列化进响应文本；取出该文本供断言。
fn echoed_text(resp: &fflocore_ir::IrResponse) -> String {
    resp.output
        .iter()
        .filter_map(|o| match o {
            IrOutputItem::Message { content, .. } => Some(content),
            _ => None,
        })
        .flatten()
        .filter_map(|p| match p {
            IrContentPart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn cfg(name: &str) -> std::path::PathBuf {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures")).join(name)
}

/// 一条「文字 + 内联图」的识图请求（客户端识图的典型形状）。
fn vision_request() -> IrRequest {
    IrRequest {
        model_hint: Some("vision-dummy".to_string()),
        input: vec![IrInputItem::Message {
            role: Role::User,
            content: vec![
                IrContentPart::Text {
                    text: "这张图里是什么？".into(),
                },
                IrContentPart::ImageBase64 {
                    mime: "image/png".into(),
                    data: PNG_1X1.into(),
                    detail: None,
                },
            ],
        }],
        ..Default::default()
    }
}

/// 识图整链：内联图经真实嵌入内核抵达 provider，且字节原样（provider 回显里能找回载荷与 mime）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inline_base64_image_reaches_provider_through_real_kernel() {
    let kernel = TensorZeroKernel::embedded(&cfg("vision.toml"))
        .await
        .expect("构建嵌入内核应成功（零 infra）");
    let out = kernel
        .infer(KernelRequest::new(
            Route::Model("vision-dummy".into()),
            vision_request(),
        ))
        .await
        .expect("识图请求应成功（改前：TZ 拿 data: URI 去 GET / 缺 object_storage → 502）");
    let KernelOutput::NonStreaming(resp) = out else {
        panic!("非流式请求应返回 NonStreaming");
    };
    // `extract_images` 把收到的 File 块序列化进文本 → 能在回显里找回载荷即证明图片穿过了整链。
    let echoed = echoed_text(&resp);
    assert!(
        echoed.contains(PNG_1X1),
        "provider 回显应含原样 base64 载荷（图片确实穿过内核）: {echoed}"
    );
    assert!(
        echoed.contains("image/png"),
        "provider 回显应含 mime: {echoed}"
    );
}

/// agentic 识图主路径整链：工具回传的截图在 IR 里**留在 `tool_result` 内**（无损），由出栈收口拆成
/// 同一条 user 消息里紧随 tool_result 的兄弟块后抵达 provider —— 这是 Anthropic 线上允许的
/// `[{type:tool_result,…},{type:image,…}]` 形态。改前它在出栈处被静默丢弃。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tool_result_screenshot_reaches_provider() {
    let kernel = TensorZeroKernel::embedded(&cfg("vision.toml"))
        .await
        .expect("构建嵌入内核应成功");
    let ir = IrRequest {
        model_hint: Some("vision-dummy".to_string()),
        input: vec![
            IrInputItem::ToolCall {
                id: "call_1".into(),
                name: "screenshot".into(),
                arguments: serde_json::json!({}),
            },
            // 图像**留在 tool_result 内**（IR 无损，四协议入口同构）；拆成兄弟块是出栈收口的活。
            IrInputItem::ToolResult {
                call_id: "call_1".into(),
                content: vec![
                    IrContentPart::Text {
                        text: "截图如下".into(),
                    },
                    IrContentPart::ImageBase64 {
                        mime: "image/png".into(),
                        data: PNG_1X1.into(),
                        detail: None,
                    },
                ],
            },
        ],
        ..Default::default()
    };
    let out = kernel
        .infer(KernelRequest::new(Route::Model("vision-dummy".into()), ir))
        .await
        .expect("工具回传截图应成功抵达 provider");
    let KernelOutput::NonStreaming(resp) = out else {
        panic!("非流式请求应返回 NonStreaming");
    };
    assert!(
        echoed_text(&resp).contains(PNG_1X1),
        "provider 回显应含截图载荷（改前该图在入栈处就被丢了）: {}",
        echoed_text(&resp)
    );
}

/// 反向钉子：活配置缺 `[object_storage]` → **同一条**识图请求必失败（TZ `ObjectStoreUnconfigured`，
/// 网关侧收敛成 502）。这条正是 dsh 侧「三个 vision 模型全 502、换模型救不了」的根因；删配置就会红。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn image_fails_without_object_storage_section() {
    let kernel = TensorZeroKernel::embedded(&cfg("vision_no_object_storage.toml"))
        .await
        .expect("缺 object_storage 不影响构建——只在带图请求时才炸（故是运行期陷阱）");
    let Err(err) = kernel
        .infer(KernelRequest::new(
            Route::Model("vision-dummy".into()),
            vision_request(),
        ))
        .await
    else {
        panic!("缺 [object_storage] 时带图请求必失败");
    };
    assert!(
        err.to_string()
            .to_lowercase()
            .contains("object storage is not configured"),
        "失败原因应是对象存储未配置（而非模型/凭证问题）: {err}"
    );
}

/// 纯文本请求在**同一份**缺 object_storage 的配置下照样成功——坐实「纯文本 200 / 带图 502」的分叉
/// 只由 File 输入触发，与模型无关（dsh 侧「换模型救不了」的解释）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_only_succeeds_without_object_storage_section() {
    let kernel = TensorZeroKernel::embedded(&cfg("vision_no_object_storage.toml"))
        .await
        .expect("构建嵌入内核应成功");
    let ir = IrRequest {
        model_hint: Some("vision-dummy".to_string()),
        input: vec![IrInputItem::Message {
            role: Role::User,
            content: vec![IrContentPart::Text { text: "hi".into() }],
        }],
        ..Default::default()
    };
    kernel
        .infer(KernelRequest::new(Route::Model("vision-dummy".into()), ir))
        .await
        .expect("纯文本不含 File 输入，不触发对象存储检查");
}
