//! IR 文本遍历：对请求/响应的每个可扫文本节点应用闭包（spec §5.1 walk surface）。
//! 覆盖：instructions + Message.content Text + ToolResult.content Text + ToolCall.arguments
//! 的 JSON 字符串叶子 + **签名安全的 reasoning 文本**（④.1）。

use fflocore_ir::{
    IrContentPart, IrInputItem, IrOutputItem, IrReasoningNode, IrRequest, IrResponse,
};
use serde_json::Value;

/// 对请求里每个可扫 `&mut String` 文本应用 `f`。
pub fn for_each_request_text(req: &mut IrRequest, f: &mut impl FnMut(&mut String)) {
    if let Some(instr) = req.instructions.as_mut() {
        f(instr);
    }
    for item in req.input.iter_mut() {
        match item {
            IrInputItem::Message { content, .. } | IrInputItem::ToolResult { content, .. } => {
                for part in content.iter_mut() {
                    if let IrContentPart::Text { text } = part {
                        f(text);
                    }
                }
            }
            IrInputItem::ToolCall { arguments, .. } => for_each_json_string(arguments, f),
            IrInputItem::Reasoning(node) => walk_reasoning_text(node, f),
        }
    }
}

/// 对响应里每个可扫 `&mut String` 文本应用 `f`（出栈审核/还原用）。
pub fn for_each_response_text(resp: &mut IrResponse, f: &mut impl FnMut(&mut String)) {
    for item in resp.output.iter_mut() {
        match item {
            IrOutputItem::Message { content, .. } => {
                for part in content.iter_mut() {
                    if let IrContentPart::Text { text } = part {
                        f(text);
                    }
                }
            }
            IrOutputItem::ToolCall { arguments, .. } => for_each_json_string(arguments, f),
            IrOutputItem::Reasoning(node) => walk_reasoning_text(node, f),
        }
    }
}

/// reasoning 文本入检测面**仅当无 `signature` 且非 `encrypted`**（签名安全，请求 + 响应两侧一致）：
/// 改带签名 thinking 的 text 会破坏 provider 回传契约（§2.4 KeepWithSignature）→ provider 拒收。
/// `encrypted`（o 系列）不透明、永不碰。**承重**：模型只见脱敏输入 → 带签名 reasoning 不含原始用户 PII
/// （至多含 surrogate 句柄、非敏感），故放过它不构成原始 PII 泄漏（文档化覆盖缺口，spec §5.1）。
fn walk_reasoning_text(node: &mut IrReasoningNode, f: &mut impl FnMut(&mut String)) {
    if node.signature.is_none()
        && node.encrypted.is_none()
        && let Some(text) = node.text.as_mut()
    {
        f(text);
    }
}

/// **只读**遍历请求侧**带签名**且含明文 `text` 的 reasoning（codex P2 / spec §5.1「放过 + 审计」）：
/// 这些节点不可**改写**（破坏 §2.4 KeepWithSignature 回传契约），但应被**检测/审计**——
/// 让「带签名 reasoning 里的 PII 未脱敏直通」这一覆盖缺口可观测（调用方据此打 metric/审计、可选告警）。
/// `encrypted`（o 系列密文）不透明、无可扫明文，跳过。
pub fn for_each_signed_reasoning_text(req: &IrRequest, f: &mut impl FnMut(&str)) {
    for item in &req.input {
        if let IrInputItem::Reasoning(node) = item
            && node.signature.is_some()
            && let Some(text) = node.text.as_deref()
        {
            f(text);
        }
    }
}

/// **只读**遍历请求侧全部 `ImageUrl.url`（审计 2026-09-23 F-08）：URL 不可改写（改了上游取图
/// 必失败），但 query/fragment 里可携带 PII（如 `?email=…&phone=…`）——检测命中记 hit
///（action="unredacted"）让「URL 内 PII 未脱敏直通留存」这一覆盖缺口可观测，与带签名 reasoning
/// 同款「放过 + 审计」语义。
pub fn for_each_request_image_url(req: &IrRequest, f: &mut impl FnMut(&str)) {
    for item in &req.input {
        let content = match item {
            IrInputItem::Message { content, .. } | IrInputItem::ToolResult { content, .. } => {
                content
            }
            _ => continue,
        };
        for part in content {
            if let IrContentPart::ImageUrl { url, .. } = part {
                f(url);
            }
        }
    }
}

/// 递归对 JSON 的字符串叶子应用 `f`（ToolCall.arguments）。
///
/// `pub(crate)`：[`crate::stream::StreamRedactor::redact_tool_arguments`] 复用此遍历，对流尾累计成
/// 完整 JSON 的 tool-call 参数**只擦字符串叶子**（数字型 PII 作 JSON number 不被擦坏 JSON），与本文件
/// 非流式 `for_each_response_text` 走 `ToolCall.arguments` 的语义一致。仅放开可见性、零行为变更。
pub(crate) fn for_each_json_string(v: &mut Value, f: &mut impl FnMut(&mut String)) {
    match v {
        Value::String(s) => f(s),
        Value::Array(a) => a.iter_mut().for_each(|x| for_each_json_string(x, f)),
        Value::Object(o) => o.values_mut().for_each(|x| for_each_json_string(x, f)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fflocore_ir::{IrContentPart, IrInputItem, Role};
    use serde_json::json;

    #[test]
    fn walks_instructions_message_and_toolcall_args() {
        let mut req = IrRequest {
            instructions: Some("hi A".into()),
            input: vec![
                IrInputItem::Message {
                    role: Role::User,
                    content: vec![IrContentPart::Text {
                        text: "msg A".into(),
                    }],
                },
                IrInputItem::ToolCall {
                    id: "1".into(),
                    name: "t".into(),
                    arguments: json!({"k": "arg A", "n": 5}),
                },
            ],
            ..Default::default()
        };
        let mut count = 0;
        for_each_request_text(&mut req, &mut |s| {
            *s = s.replace('A', "B");
            count += 1;
        });
        assert_eq!(
            count, 3,
            "instructions + 1 message text + 1 json string leaf"
        );
        assert_eq!(req.instructions.as_deref(), Some("hi B"));
    }

    #[test]
    fn walks_toolresult_text() {
        let mut req = IrRequest {
            input: vec![IrInputItem::ToolResult {
                call_id: "c1".into(),
                content: vec![IrContentPart::Text {
                    text: "result A".into(),
                }],
            }],
            ..Default::default()
        };
        let mut count = 0;
        for_each_request_text(&mut req, &mut |s| {
            *s = s.replace('A', "B");
            count += 1;
        });
        assert_eq!(count, 1, "ToolResult 的 Text 分片应被遍历");
        let IrInputItem::ToolResult { content, .. } = &req.input[0] else {
            panic!()
        };
        let IrContentPart::Text { text } = &content[0] else {
            panic!()
        };
        assert_eq!(text, "result B");
    }

    fn reasoning(
        text: Option<&str>,
        signature: Option<&str>,
        encrypted: Option<&str>,
    ) -> IrReasoningNode {
        IrReasoningNode {
            text: text.map(Into::into),
            encrypted: encrypted.map(Into::into),
            signature: signature.map(Into::into),
            origin_provider: fflocore_types::ProviderId("p".into()),
            redacted: false,
        }
    }

    #[test]
    fn walks_plaintext_reasoning_without_signature() {
        let mut req = IrRequest {
            input: vec![IrInputItem::Reasoning(reasoning(
                Some("think A"),
                None,
                None,
            ))],
            ..Default::default()
        };
        let mut count = 0;
        for_each_request_text(&mut req, &mut |s| {
            *s = s.replace('A', "B");
            count += 1;
        });
        assert_eq!(count, 1, "无签名明文 reasoning 须入检测面");
        let IrInputItem::Reasoning(node) = &req.input[0] else {
            panic!()
        };
        assert_eq!(node.text.as_deref(), Some("think B"));
    }

    #[test]
    fn skips_signed_reasoning() {
        // 带 signature 的 thinking（Anthropic）绝不改 text——破坏回传契约。
        let mut req = IrRequest {
            input: vec![IrInputItem::Reasoning(reasoning(
                Some("secret A"),
                Some("sig-abc"),
                None,
            ))],
            ..Default::default()
        };
        let mut count = 0;
        for_each_request_text(&mut req, &mut |_s| count += 1);
        assert_eq!(count, 0, "带签名 reasoning 不入检测面");
    }

    #[test]
    fn skips_encrypted_reasoning() {
        let mut req = IrRequest {
            input: vec![IrInputItem::Reasoning(reasoning(
                None,
                None,
                Some("enc-blob"),
            ))],
            ..Default::default()
        };
        let mut count = 0;
        for_each_request_text(&mut req, &mut |_s| count += 1);
        assert_eq!(count, 0, "加密 reasoning 不透明、永不碰");
    }

    #[test]
    fn walks_response_reasoning_without_signature() {
        use fflocore_ir::{FinishReason, IrOutputItem, IrResponse, IrUsage};
        let mut resp = IrResponse {
            id: "r1".into(),
            output: vec![IrOutputItem::Reasoning(reasoning(
                Some("out A"),
                None,
                None,
            ))],
            usage: IrUsage::default(),
            finish_reason: FinishReason::Stop,
            served_by: None,
            served_model: None,
        };
        let mut count = 0;
        for_each_response_text(&mut resp, &mut |s| {
            *s = s.replace('A', "B");
            count += 1;
        });
        assert_eq!(count, 1);
        let IrOutputItem::Reasoning(node) = &resp.output[0] else {
            panic!()
        };
        assert_eq!(node.text.as_deref(), Some("out B"));
    }
}
