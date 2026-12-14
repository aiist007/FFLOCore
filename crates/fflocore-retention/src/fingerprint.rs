//! P5.2b·F9.3.2 去重：摄入期 **prompt 指纹**（归一化内容 SHA-256，存哈希非内容）。
//!
//! 决策 A（ADR 0012 §6 ④，J 2026-06-19 拍板）：`inference_records` 加 `prompt_fingerprint` 列，
//! **摄入期**从 [`IrRequest`] 算指纹存一列 → CH 侧 `GROUP BY` 高效 + 隐私（哈希非内容、不需 replay）
//! + **全档可用**（metadata 档也有指纹）。
//!
//! ⚠️ 落点纪律（接手核于 `5f9496d`）：指纹**必须在 ingress 捕获处**（`ir` 在手、move 进内核前）算，
//! **不可**在 [`crate::record::build_ch_row`] 从 `InferenceRecord.request` 算——`request` 仅 full 档填
//! （`ingress.rs` `(tier == RetentionTier::Full).then(|| ir.clone())`），在 build_ch_row 算会让
//! metadata 档指纹恒空、打破决策 A 的「全档可用」（去重最有价值的恰是不存内容的 metadata 廉价档）。
//!
//! 归一化规则（与未来语义缓存键归一化对齐复用，spike §3.1）：
//! - **入指纹**：system instructions + input 消息序列（role + 文本，空白折叠）+ 非文本部件稳定引用
//!   token（image/audio/file 的 mime+uri；内联 base64 图像取 mime + **载荷 SHA-256**，不把数 MB
//!   base64 塞进归一化串）+ 工具调用 name/参数 + 工具结果 content。
//! - **不入指纹**：model（独立列，去重按 `(model, fingerprint)` 分组，与缓存键 model 独立分量对齐）/
//!   采样参数 / 工具**定义** / response_format / stream 标志 / 不透明句柄（tool_call `id`、tool_result
//!   `call_id`——回放历史里的临时句柄，不携语义内容）。
//! - **确定性**：对**同一输入**恒产同指纹——input 顺序保留（消息次序语义相关）；文本空白折叠（连续空白
//!   折单空格 + 去首尾）；`arguments`(serde_json `Value`) 序列化对同一 `Value` 确定（本工作区经特性合一
//!   启用了 `preserve_order` → `Value` 保留 wire 键序，故同一请求体恒同序、同指纹；键序不同的等价 JSON
//!   视为不同——对去重报告是保守的「少合并」，不影响正确性）。

use fflocore_ir::{IrContentPart, IrInputItem, IrRequest, Role};
use serde::Serialize;
use sha2::{Digest, Sha256};

/// 归一化 prompt 内容 → **小写 hex SHA-256**（64 字符）。哈希约定对齐
/// [`fflocore_tenancy::hash_key`]（小写 hex），便于全仓一致。
///
/// 空 prompt 也产真哈希（非空串）——空串哨兵**只**留给「摄入期未算指纹」的旧行（增列前 `DEFAULT ''`、
/// 或非 chat 记录），去重 SQL 据 `prompt_fingerprint != ''` 排除（诚实边界：增列前的行无从补算）。
pub fn prompt_fingerprint(req: &IrRequest) -> String {
    sha256_hex(canonicalize(req).as_bytes())
}

/// 折叠空白：连续空白（含换行 / Tab / unicode 空白）折为单空格 + 去首尾。
fn fold_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn role_str(role: Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

/// 归一化中间形（serde 序列化 → 哈希输入）。内部标签确保各变体不混淆、空字段不与别的变体碰撞。
#[derive(Serialize)]
#[serde(tag = "k")]
enum FpItem {
    /// system instructions（顶层）。
    Sys { text: String },
    /// 一条消息（role + 多模态部件序列）。
    Msg {
        role: &'static str,
        parts: Vec<FpPart>,
    },
    /// 模型工具调用（不透明 `id` 不入；name + 归一化参数入）。
    ToolCall {
        name: String,
        args: serde_json::Value,
    },
    /// 工具结果回填（不透明 `call_id` 不入；content 部件入）。
    ToolResult { parts: Vec<FpPart> },
    /// reasoning 历史节点：仅占位标记（内容不入——模型生成、隐私 + de minimis）。
    Reasoning,
}

#[derive(Serialize)]
#[serde(tag = "p")]
enum FpPart {
    Text {
        t: String,
    },
    ImageUrl {
        url: String,
    },
    /// 内联 base64 图像：入指纹的是**载荷的 SHA-256**，不是载荷本身——同一张图恒同摘要（确定性不变），
    /// 又不把数 MB base64 塞进归一化串（指纹是热路径，每请求算一次）。
    InlineImage {
        mime: String,
        sha256: String,
    },
    Blob {
        kind: &'static str,
        mime: String,
        uri: String,
    },
}

/// 小写 hex SHA-256（同 [`prompt_fingerprint`] 的哈希约定）。
fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut acc, b| {
            let _ = write!(acc, "{b:02x}");
            acc
        })
}

fn parts_of(content: &[IrContentPart]) -> Vec<FpPart> {
    content
        .iter()
        .map(|p| match p {
            IrContentPart::Text { text } => FpPart::Text { t: fold_ws(text) },
            IrContentPart::ImageUrl { url, .. } => FpPart::ImageUrl { url: url.clone() },
            IrContentPart::ImageBase64 { mime, data, .. } => FpPart::InlineImage {
                mime: mime.clone(),
                sha256: sha256_hex(data.as_bytes()),
            },
            IrContentPart::ImageBytes { mime, data_ref } => FpPart::Blob {
                kind: "image",
                mime: mime.clone(),
                uri: data_ref.uri.clone(),
            },
            IrContentPart::Audio { mime, data_ref } => FpPart::Blob {
                kind: "audio",
                mime: mime.clone(),
                uri: data_ref.uri.clone(),
            },
            IrContentPart::File { mime, data_ref } => FpPart::Blob {
                kind: "file",
                mime: mime.clone(),
                uri: data_ref.uri.clone(),
            },
        })
        .collect()
}

fn canonicalize(req: &IrRequest) -> String {
    let mut items: Vec<FpItem> = Vec::new();
    if let Some(sys) = &req.instructions {
        items.push(FpItem::Sys { text: fold_ws(sys) });
    }
    for it in &req.input {
        match it {
            IrInputItem::Message { role, content } => items.push(FpItem::Msg {
                role: role_str(*role),
                parts: parts_of(content),
            }),
            IrInputItem::ToolCall {
                name, arguments, ..
            } => items.push(FpItem::ToolCall {
                name: name.clone(),
                args: arguments.clone(),
            }),
            IrInputItem::ToolResult { content, .. } => items.push(FpItem::ToolResult {
                parts: parts_of(content),
            }),
            IrInputItem::Reasoning(_) => items.push(FpItem::Reasoning),
        }
    }
    // 这些类型全可序列化（无非字符串键、无 NaN），失败实质不可达；回退空串仅防御性（不 panic 热路径）。
    serde_json::to_string(&items).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use fflocore_ir::{IrContentPart, IrInputItem, IrRequest, Role, SamplingParams};

    fn user_msg(text: &str) -> IrInputItem {
        IrInputItem::Message {
            role: Role::User,
            content: vec![IrContentPart::Text { text: text.into() }],
        }
    }

    fn req_with(input: Vec<IrInputItem>) -> IrRequest {
        IrRequest {
            input,
            ..Default::default()
        }
    }

    /// 形态不变量：恒 64 位小写 hex + 确定性（同输入同指纹）。
    #[test]
    fn fingerprint_is_deterministic_lowercase_hex() {
        let r = req_with(vec![user_msg("hello world")]);
        let a = prompt_fingerprint(&r);
        assert_eq!(a.len(), 64, "SHA-256 hex 恒 64 字符");
        assert_eq!(a, prompt_fingerprint(&r), "确定性：同输入同指纹");
        assert!(
            a.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "应全为小写 hex"
        );
    }

    /// 空白折叠：内部连续空白 / 首尾空白归一 → 同指纹（spec §3.2 空白折叠）。
    #[test]
    fn fingerprint_folds_whitespace() {
        let base = prompt_fingerprint(&req_with(vec![user_msg("hello world")]));
        assert_eq!(
            base,
            prompt_fingerprint(&req_with(vec![user_msg("hello   world")])),
            "连续空白折叠"
        );
        assert_eq!(
            base,
            prompt_fingerprint(&req_with(vec![user_msg("  hello\n\tworld  ")])),
            "换行/Tab/首尾空白折叠"
        );
    }

    /// 不同内容 → 不同指纹。
    #[test]
    fn fingerprint_differs_on_content() {
        assert_ne!(
            prompt_fingerprint(&req_with(vec![user_msg("hello")])),
            prompt_fingerprint(&req_with(vec![user_msg("goodbye")])),
        );
    }

    /// model 不入指纹（独立列，去重按 `(model, fingerprint)` 分组）——同内容异 model → 同指纹。
    #[test]
    fn fingerprint_excludes_model() {
        let mut a = req_with(vec![user_msg("same content")]);
        a.model_hint = Some("gpt-4o".into());
        let mut b = req_with(vec![user_msg("same content")]);
        b.model_hint = Some("claude-opus".into());
        assert_eq!(
            prompt_fingerprint(&a),
            prompt_fingerprint(&b),
            "model 不参与指纹"
        );
    }

    /// 采样参数 / stream 标志不入指纹——只认对话内容。
    #[test]
    fn fingerprint_excludes_sampling_and_stream() {
        let mut a = req_with(vec![user_msg("same content")]);
        a.sampling = SamplingParams {
            temperature: Some(0.1),
            ..Default::default()
        };
        a.stream = false;
        let mut b = req_with(vec![user_msg("same content")]);
        b.sampling = SamplingParams {
            temperature: Some(0.9),
            ..Default::default()
        };
        b.stream = true;
        assert_eq!(prompt_fingerprint(&a), prompt_fingerprint(&b));
    }

    /// system instructions 入指纹——不同 system → 不同指纹。
    #[test]
    fn fingerprint_includes_instructions() {
        let mut a = req_with(vec![user_msg("q")]);
        a.instructions = Some("you are helpful".into());
        let mut b = req_with(vec![user_msg("q")]);
        b.instructions = Some("you are terse".into());
        assert_ne!(prompt_fingerprint(&a), prompt_fingerprint(&b));
    }

    /// 消息顺序语义相关 → 调换顺序应不同指纹。
    #[test]
    fn fingerprint_is_order_sensitive() {
        let ab = req_with(vec![user_msg("a"), user_msg("b")]);
        let ba = req_with(vec![user_msg("b"), user_msg("a")]);
        assert_ne!(prompt_fingerprint(&ab), prompt_fingerprint(&ba));
    }

    /// 空 prompt 仍产真 64-hex（非空串哨兵）——空串哨兵只留给摄入期未算指纹的旧行。
    #[test]
    fn empty_prompt_yields_real_hash_not_sentinel() {
        let fp = prompt_fingerprint(&IrRequest::default());
        assert_eq!(fp.len(), 64);
        assert!(!fp.is_empty());
    }

    /// 非文本部件（图片 url）入指纹——异图 → 异指纹。
    #[test]
    fn fingerprint_distinguishes_image_refs() {
        let img = |url: &str| {
            req_with(vec![IrInputItem::Message {
                role: Role::User,
                content: vec![IrContentPart::ImageUrl {
                    url: url.into(),
                    detail: None,
                }],
            }])
        };
        assert_ne!(
            prompt_fingerprint(&img("https://a/x.png")),
            prompt_fingerprint(&img("https://a/y.png")),
        );
    }
}
