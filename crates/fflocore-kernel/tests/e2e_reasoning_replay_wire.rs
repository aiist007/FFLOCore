//! DeepSeek V4 thinking「多轮必须回传 reasoning_content」—— **wire 级**回归（真实嵌入内核 + 假上游）。
//!
//! 2026-08-23 线上故障冻结：prod 网关 `deepseek-v4-flash` → api.deepseek.com，agent 工具往返一小时
//! 545 发 400 `The reasoning_content in the thinking mode must be passed back to the API.`。
//! 根因**不在**策略表（灰度开关默认关、什么都没剥），而在 origin 打标：OpenAI chat 线入栈的历史
//! `reasoning_content` 无 origin 信息、恒标 `unknown`（`convert/openai_chat.rs`），而 TZ 模型层按
//! `Thought.provider_type` 过滤——`unknown` 不匹配任何真实 provider ⇒ **客户端逐轮回传的 CoT 在出栈时
//! 被丢净**，打到上游的 assistant 消息里根本没有 `reasoning_content`。
//!
//! 故本套不满足于「IR 里节点还在」，而是断言**真正打到上游的请求体**（wiremock 捕获）：
//! 既验命中族真带上了 `reasoning_content`，也验非命中族维持 legacy 丢弃语义（零行为变更）。
//! `e2e_reasoning.rs`（dummy provider，验 strip/keep 整链成功）与本套（假 HTTP 上游，验字节）互补。
//!
//! ⚠️ 嵌入内核要求多线程 runtime（`block_in_place`，见 `TensorZeroKernel::embedded`）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use fflocore_ir::{
    IrContentPart, IrInputItem, IrReasoningNode, IrRequest, IrTool, Role, ToolChoice,
};
use fflocore_kernel::{
    ClientSecretString, KernelOutput, KernelRequest, ReliabilityKernel, Route, TensorZeroKernel,
};
use fflocore_types::ProviderId;
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// 假上游的非流式 OpenAI chat 应答（内容无关，只为让整链跑通到「已发出请求」）。
fn ok_completion() -> Value {
    json!({
        "id": "chatcmpl-mock",
        "object": "chat.completion",
        "created": 0,
        "model": "deepseek-v4-flash",
        "choices": [{
            "index": 0,
            "message": { "role": "assistant", "content": "好的" },
            "finish_reason": "stop"
        }],
        "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 }
    })
}

/// 落一份指向假上游的 TZ 配置：三个模型同挂一条 `type="openai"` provider——`deepseek-v4-flash`
/// （thinking-strict chat 族）、`mimo-v2.5-pro`（非命中，零行为变更对照）、`claude-sonnet-5`
/// （虚拟别名，上游真名 = deepseek-v4-flash，复刻 prod 活配置形态）。
fn write_config(dir: &Path, upstream: &str) -> PathBuf {
    let cfg = format!(
        r#"
[models."deepseek-v4-flash"]
routing = ["mock"]

[models."deepseek-v4-flash".providers.mock]
type = "openai"
model_name = "deepseek-v4-flash"
api_base = "{upstream}/"
api_key_location = {{ default = "dynamic::mock_key", fallback = "env::MOCK_API_KEY" }}

[models."mimo-v2.5-pro"]
routing = ["mock"]

[models."mimo-v2.5-pro".providers.mock]
type = "openai"
model_name = "mimo-v2.5-pro"
api_base = "{upstream}/"
api_key_location = {{ default = "dynamic::mock_key", fallback = "env::MOCK_API_KEY" }}

[models."claude-sonnet-5"]
routing = ["mock"]

[models."claude-sonnet-5".providers.mock]
type = "openai"
model_name = "deepseek-v4-flash"
api_base = "{upstream}/"
api_key_location = {{ default = "dynamic::mock_key", fallback = "env::MOCK_API_KEY" }}
"#
    );
    let file = dir.join("providers.toml");
    std::fs::write(&file, cfg).expect("写配置");
    file
}

/// 唯一临时目录（无 tempfile 依赖；测试末尾自清）。
fn temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("时钟")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("fflocore-replay-wire-{tag}-{nanos}"));
    std::fs::create_dir_all(&dir).expect("建临时目录");
    dir
}

/// 客户端逐轮回传形态的多轮历史：`reasoning_content`（origin=unknown）+ assistant 工具调用 + 工具结果 + 当轮 user。
fn history_with_echoed_reasoning() -> Vec<IrInputItem> {
    vec![
        IrInputItem::Message {
            role: Role::User,
            content: vec![IrContentPart::Text {
                text: "看下目录".into(),
            }],
        },
        IrInputItem::Reasoning(IrReasoningNode {
            text: Some("上一轮思维链…".into()),
            encrypted: None,
            signature: None,
            // OpenAI chat 线入栈只能这么标（wire 无 origin 字段）——正是本回归的靶心。
            origin_provider: ProviderId("unknown".into()),
            redacted: false,
        }),
        IrInputItem::ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            arguments: json!({ "cmd": "ls" }),
        },
        IrInputItem::ToolResult {
            call_id: "c1".into(),
            content: vec![IrContentPart::Text {
                text: "a.txt".into(),
            }],
        },
        IrInputItem::Message {
            role: Role::User,
            content: vec![IrContentPart::Text {
                text: "继续".into(),
            }],
        },
    ]
}

/// 历史被裁剪成「裸 tool_call」（CC `/compact` / 跨后端 replay / 该轮由链上别的 provider 产出）。
fn history_with_bare_tool_call() -> Vec<IrInputItem> {
    let mut items = history_with_echoed_reasoning();
    items.remove(1); // 去掉 reasoning 节点
    items
}

fn ir(model: &str, input: Vec<IrInputItem>) -> IrRequest {
    IrRequest {
        model_hint: Some(model.to_string()),
        input,
        tools: vec![IrTool {
            name: "bash".into(),
            description: Some("run".into()),
            parameters: json!({ "type": "object", "properties": {} }),
            strict: false,
        }],
        tool_choice: ToolChoice::Auto,
        ..Default::default()
    }
}

/// 经真实嵌入内核跑一轮（非流式），返回假上游收到的请求体。
async fn upstream_body_of(model: &str, input: Vec<IrInputItem>, tag: &str) -> Value {
    upstream_body_with_hint(model, input, tag, None, false).await
}

/// 同上，另给 `upstream_model_hint`（网关按活配置填的「别名 → 上游真名」）。
async fn upstream_body_with_hint(
    model: &str,
    input: Vec<IrInputItem>,
    tag: &str,
    upstream_hint: Option<&str>,
    strip_history: bool,
) -> Value {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(ok_completion()))
        .mount(&server)
        .await;

    let dir = temp_dir(tag);
    let cfg = write_config(&dir, &server.uri());
    let kernel = TensorZeroKernel::embedded(&cfg)
        .await
        .expect("嵌入内核装配");

    let mut req = KernelRequest::new(Route::Model(model.to_string()), ir(model, input));
    req.credentials = HashMap::from([(
        "mock_key".to_string(),
        ClientSecretString("sk-mock".to_string().into()),
    )]);
    req.upstream_model_hint = upstream_hint.map(str::to_string);
    // 灰度开关默认关——复刻线上形态：没有任何 strip 发生，问题也不在 strip 侧。
    req.strip_reasoning_history = strip_history;
    match kernel.infer(req).await.expect("推理应成功") {
        KernelOutput::NonStreaming(_) => {}
        KernelOutput::Streaming(_) => panic!("非流式请求应返回 NonStreaming"),
    }

    let received = server.received_requests().await.expect("假上游应收到请求");
    let body: Value = serde_json::from_slice(&received[0].body).expect("上游请求体应为 JSON");
    let _ = std::fs::remove_dir_all(&dir);
    body
}

/// 上游请求体里首条带 `tool_calls` 的 assistant 消息。
fn assistant_with_tool_calls(body: &Value) -> &Value {
    body["messages"]
        .as_array()
        .expect("messages 数组")
        .iter()
        .find(|m| m["role"] == "assistant" && m.get("tool_calls").is_some())
        .unwrap_or_else(|| panic!("上游请求体应含带 tool_calls 的 assistant 消息: {body}"))
}

/// 靶心：客户端回传的 CoT 必须真的以 `reasoning_content` 抵达上游（修复前恒被 TZ 按 provider 过滤丢净）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deepseek_v4_chat_passes_echoed_reasoning_content_upstream() {
    let body = upstream_body_of("deepseek-v4-flash", history_with_echoed_reasoning(), "echo").await;
    let assistant = assistant_with_tool_calls(&body);
    assert_eq!(
        assistant["reasoning_content"], "上一轮思维链…",
        "assistant 消息须带回原样明文 reasoning_content: {body}"
    );
}

/// 历史被裁到裸 tool_call：补的占位 thinking 同样要以 `reasoning_content` 抵达上游（否则照样 400）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deepseek_v4_chat_placeholder_reaches_upstream() {
    let body = upstream_body_of("deepseek-v4-flash", history_with_bare_tool_call(), "bare").await;
    let assistant = assistant_with_tool_calls(&body);
    assert_eq!(
        assistant["reasoning_content"], "(earlier reasoning not retained)",
        "裸 tool_call 历史须补占位 reasoning_content: {body}"
    );
}

/// 零行为变更守卫：非 thinking-strict 目标维持 legacy 语义——外来（origin=unknown）reasoning 仍被丢弃，
/// 不因本次修复给所有上游平白多塞一个 `reasoning_content` 字段。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_thinking_strict_target_still_drops_foreign_reasoning() {
    let body = upstream_body_of("mimo-v2.5-pro", history_with_echoed_reasoning(), "legacy").await;
    let assistant = assistant_with_tool_calls(&body);
    assert!(
        assistant.get("reasoning_content").is_none(),
        "非命中模型不应带 reasoning_content（legacy 丢弃语义）: {body}"
    );
}

/// 别名兜底：路由后名字（`claude-sonnet-5`）不带 deepseek 特征，靠网关给的上游真名判族——
/// prod 活配置里 CC 走的就是这类别名，漏判即同样 400。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn alias_routed_to_deepseek_v4_still_passes_reasoning_content() {
    let body = upstream_body_with_hint(
        "claude-sonnet-5",
        history_with_echoed_reasoning(),
        "alias",
        Some("deepseek-v4-flash"),
        false,
    )
    .await;
    let assistant = assistant_with_tool_calls(&body);
    assert_eq!(
        assistant["reasoning_content"], "上一轮思维链…",
        "别名路由到 V4 上游时同样须回传 reasoning_content: {body}"
    );
}

/// 线上真实形态（同一 user 轮内多次工具往返，其中若干段客户端没回传 reasoning）：出栈后**该轮里每条**
/// assistant 消息都必须带 `reasoning_content`——2026-08-23 直连探针实测，缺一条即 400（探针 L）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_assistant_message_in_turn_carries_reasoning_content() {
    let mut input = history_with_echoed_reasoning();
    input.pop(); // 去掉收尾 user，复刻 agent 循环「以 tool 结果收尾」的形态
    // 追加第二次工具往返，且**不带** reasoning（客户端漏回传 / 由链上别的 provider 产出）。
    input.push(IrInputItem::ToolCall {
        id: "c2".into(),
        name: "bash".into(),
        arguments: json!({ "cmd": "cat a.txt" }),
    });
    input.push(IrInputItem::ToolResult {
        call_id: "c2".into(),
        content: vec![IrContentPart::Text { text: "hi".into() }],
    });

    let body = upstream_body_of("deepseek-v4-flash", input, "multi").await;
    let assistants: Vec<&Value> = body["messages"]
        .as_array()
        .expect("messages 数组")
        .iter()
        .filter(|m| m["role"] == "assistant")
        .collect();
    assert_eq!(
        assistants.len(),
        2,
        "两次工具往返 → 两条 assistant 消息: {body}"
    );
    assert_eq!(
        assistants[0]["reasoning_content"], "上一轮思维链…",
        "第一段：客户端回传的原文: {body}"
    );
    assert_eq!(
        assistants[1]["reasoning_content"], "(earlier reasoning not retained)",
        "第二段：缺失处补占位，不能留裸 tool_calls: {body}"
    );
}

/// 灰度开关**开**时的别名路由：名字模式表须按上游真名判（deepseek-v4 → Keep），而非按别名落 claude
/// 规则（KeepWithSignature → chat 线无签名明文被剥净 → 真 CoT 静默换成占位）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn alias_with_strip_canary_on_keeps_real_reasoning() {
    let body = upstream_body_with_hint(
        "claude-sonnet-5",
        history_with_echoed_reasoning(),
        "alias-strip",
        Some("deepseek-v4-flash"),
        true,
    )
    .await;
    let assistant = assistant_with_tool_calls(&body);
    assert_eq!(
        assistant["reasoning_content"], "上一轮思维链…",
        "开关开 + 别名路由：真实 CoT 不得被剥成占位: {body}"
    );
}
