use fflocore_ir::protocol::ProtocolRequest;
use fflocore_ir::{IrContentPart, IrInputItem, IrRequest, Role};

#[test]
fn probe_openai_tool_message_image_survives() {
    // OpenAI chat 线：tool 消息带图（我们的 wire 类型接受 Parts 数组）
    let req: fflocore_ir::convert::openai_chat::ChatRequest = serde_json::from_value(serde_json::json!({
        "model":"m",
        "messages":[
            {"role":"assistant","tool_calls":[{"id":"c1","type":"function","function":{"name":"shot","arguments":"{}"}}]},
            {"role":"tool","tool_call_id":"c1","content":[
                {"type":"text","text":"截图："},
                {"type":"image_url","image_url":{"url":"data:image/png;base64,QUJD"}}
            ]}
        ]
    })).expect("parse");
    let (ir, lossy) =
        fflocore_ir::convert::openai_chat::ChatProtocol::to_ir_with_lossy(req).expect("to_ir");
    for it in &ir.input {
        if let IrInputItem::ToolResult { content, .. } = it {
            println!("ToolResult 内分片: {:?}", content);
        }
        if let IrInputItem::Message { role, content } = it {
            println!("Message({role:?}) 分片: {content:?}");
        }
    }
    println!("lossy: {lossy:?}");
    let _ = (
        IrRequest::default(),
        Role::User,
        IrContentPart::Text {
            text: String::new(),
        },
    );
}
