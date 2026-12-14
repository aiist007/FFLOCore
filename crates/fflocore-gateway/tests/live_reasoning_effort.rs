//! live 探针：上游到底认不认 `reasoning_effort`，以及认了有没有**实际效果**。
//!
//! 起因：opencode 给 `@ai-sdk/openai-compatible` 提供商的档位是**客户端硬编码**的
//! （`a0 = ["low","medium","high"]`，模型 id 含 `deepseek-v4` 时再 push `"max"`），
//! 不是从上游能力声明里读的。所以完全可能出现「opencode 让你选 max、上游根本不认」。
//! 网关这段已实证透明（见 `reasoning_effort_wire.rs`：发什么上游就收到什么，TZ 侧
//! `Option<String>` 不校验值域），剩下的唯一变量就是**上游端点自己怎么处理**。
//!
//! 本套是**探针不是断言**：真值未知，故只硬断言「基线（不带 effort）必须成功」——基线通了才说明
//! key/路由健康、后面的读数有意义；各档位的结果**如实打印**成一张表交人判读，不预设哪种是对的。
//!
//! **单 provider 隔离**（关键）：不能直接用 `config/providers.toml` 的 `deepseek-v4-flash`——那是
//! 商汤主 / nvidia 备的回退链，商汤若因 `reasoning_effort` 报 400，TZ 会自动回退到 nvidia 拿回 200，
//! 把答案盖掉。故本套现写单 provider 临时配置，一家一家问。
//!
//! 也**不设 per-provider 超时**（生产配置给商汤挂了 20s）：高档位推理本就慢，这里要测的是端点的
//! 回答而不是我们的超时。外层仍有网关默认 120s 兜底。
//!
//! **默认跳过**（`#[ignore]`）。显式复现：
//!   `cargo test -p fflocore-gateway --test live_reasoning_effort -- --ignored --nocapture`
//! 缺对应 key env 即自跳过（打印提示后返回、不失败）。
//!
//! **凭证红线**：key 仅来自进程 env，本文件不含任何 key 值。
//!
//! ⚠️ 嵌入内核要求多线程 runtime（`block_in_place`，见 `TensorZeroKernel::embedded`）。

use std::sync::atomic::{AtomicU32, Ordering};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use fflocore_config::GatewayConfig;
use fflocore_gateway::app::build_router;
use fflocore_gateway::state::AppState;

/// 待探的档位值。`low`/`medium`/`high` 是 opencode 的 `a0`，`max` 是它对 deepseek-v4 额外 push 的那个
/// ——正是「来路存疑、最需要实证」的一个。
const EFFORT_VALUES: &[&str] = &["low", "medium", "high", "max"];

/// 探针模型别名（配置里现写，与生产别名同名但**只挂一个 provider**）。
const PROBE_MODEL: &str = "effort-probe";

/// 单 provider 临时 TZ 配置：`(api_base, 上游模型名, key env 变量名)`。
fn write_config(api_base: &str, model_name: &str, key_env: &str) -> String {
    let toml = format!(
        r#"
[models."{PROBE_MODEL}"]
routing = ["probe"]
[models."{PROBE_MODEL}".providers.probe]
type = "openai"
model_name = "{model_name}"
api_base = "{api_base}"
api_key_location = "env::{key_env}"
"#
    );
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("fflocore_effort_probe_{n}.toml"));
    std::fs::write(&path, toml).expect("write temp tz config");
    path.to_string_lossy().into_owned()
}

async fn bootstrap_app(config_path: &str) -> Router {
    let config = GatewayConfig {
        tensorzero_config: Some(config_path.to_string()),
        ..Default::default()
    };
    let state = AppState::bootstrap(&config).await;
    assert_eq!(state.kernel_status(), "ready", "探针配置应加载为 ready");
    build_router(state)
}

/// 单次探测读数。
struct Probe {
    status: StatusCode,
    /// assistant 正文长度（字符）。
    text_len: usize,
    /// `reasoning_content` 长度（字符）——DeepSeek 类扩展；0 = 上游没回思维链。
    reasoning_len: usize,
    /// `usage.completion_tokens_details.reasoning_tokens`——档位是否**真的**改变了推理量，看这个。
    reasoning_tokens: u64,
    /// 非 200 时的错误原文（截断），供判读是「参数不认」还是别的故障。
    error: String,
}

/// 打一轮 `/v1/chat/completions`；`effort=None` 即基线（不带该字段）。
async fn probe_once(config_path: &str, effort: Option<&str>) -> Probe {
    let app = bootstrap_app(config_path).await;
    let mut body = json!({
        "model": PROBE_MODEL,
        // 给一道需要动脑的题：档位若真生效，reasoning_tokens 应随之变化；
        // 「回一个词」那种题上游可能压根不推理，读数全 0 就分辨不出差异了。
        "messages": [{"role": "user", "content": "一个正整数各位数字之和为 2026，且能被 9 整除。这样的数最小是多少？简述推导。"}]
    });
    if let Some(e) = effort {
        body["reasoning_effort"] = json!(e);
    }
    let req = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("authorization", "Bearer live-effort-probe")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let msg = &v["choices"][0]["message"];
    Probe {
        status,
        text_len: msg["content"].as_str().unwrap_or_default().chars().count(),
        reasoning_len: msg["reasoning_content"]
            .as_str()
            .unwrap_or_default()
            .chars()
            .count(),
        reasoning_tokens: v["usage"]["completion_tokens_details"]["reasoning_tokens"]
            .as_u64()
            .unwrap_or(0),
        error: if status == StatusCode::OK {
            String::new()
        } else {
            let s = v.to_string();
            s.chars().take(240).collect()
        },
    }
}

/// 跑完整档位矩阵并打印报告。硬断言仅「基线成功」——其余如实记录。
async fn run_effort_matrix(label: &str, api_base: &str, model_name: &str, key_env: &str) {
    let config_path = write_config(api_base, model_name, key_env);

    let base = probe_once(&config_path, None).await;
    assert_eq!(
        base.status,
        StatusCode::OK,
        "[{label}] 基线（不带 reasoning_effort）就失败了——key 失效 / 端点变更 / 上游故障，\
         此时各档位读数无意义: {}",
        base.error
    );

    eprintln!("\n[live] ═══ {label} · reasoning_effort 档位矩阵 ═══");
    eprintln!("[live] 上游: {api_base}  模型: {model_name}");
    eprintln!(
        "[live] {:<10} {:<6} {:>8} {:>10} {:>10}",
        "effort", "状态", "正文字", "思维链字", "推理token"
    );
    eprintln!(
        "[live] {:<10} {:<6} {:>8} {:>10} {:>10}",
        "(基线)",
        base.status.as_u16(),
        base.text_len,
        base.reasoning_len,
        base.reasoning_tokens
    );

    let mut accepted = Vec::new();
    let mut rejected = Vec::new();
    for effort in EFFORT_VALUES {
        let p = probe_once(&config_path, Some(effort)).await;
        eprintln!(
            "[live] {:<10} {:<6} {:>8} {:>10} {:>10}",
            effort,
            p.status.as_u16(),
            p.text_len,
            p.reasoning_len,
            p.reasoning_tokens
        );
        if p.status == StatusCode::OK {
            accepted.push((*effort, p.reasoning_tokens));
        } else {
            eprintln!("[live]   └─ 错误原文: {}", p.error);
            rejected.push(*effort);
        }
    }

    // 判读提示（不作断言——真值未知，交人定夺）。
    eprintln!("[live] ── 判读 ──");
    if !rejected.is_empty() {
        eprintln!("[live] ❌ 被拒档位: {rejected:?} —— 上游不认这些值，客户端选了就是 502。");
    }
    if !accepted.is_empty() {
        let tokens: Vec<u64> = accepted.iter().map(|(_, t)| *t).collect();
        let all_same = tokens.windows(2).all(|w| w[0] == w[1]);
        let all_zero = tokens.iter().all(|t| *t == 0);
        eprintln!("[live] ✅ 被接受档位: {:?}", accepted);
        if all_zero {
            eprintln!(
                "[live] ⚠️  全部档位 reasoning_tokens=0：上游没回推理量明细，\
                 无法据此判断档位是否真生效（可能被静默忽略）。"
            );
        } else if all_same {
            eprintln!(
                "[live] ⚠️  各档位 reasoning_tokens 完全相同：疑似**收下但忽略**（200 不等于生效）。"
            );
        } else {
            eprintln!("[live] ✅ 各档位 reasoning_tokens 有差异：档位**真的**在改变推理量。");
        }
    }
    eprintln!();
}

/// 商汤 token 计划端点（`deepseek-v4-flash` 生产回退链的**主** provider）。
/// 这是要回答的那个问题：opencode 硬编码 push 上来的 `"max"`，商汤到底认不认。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "live: 需 SENSENOVA_API_KEY + 网络；默认跳过，用 --ignored 显式复现"]
async fn live_sensenova_deepseek_v4_flash_effort_matrix() {
    if std::env::var("SENSENOVA_API_KEY")
        .map(|s| s.trim().is_empty())
        .unwrap_or(true)
    {
        eprintln!("[live] 跳过 sensenova 档位矩阵：SENSENOVA_API_KEY 未设");
        return;
    }
    run_effort_matrix(
        "sensenova / deepseek-v4-flash",
        "https://token.sensenova.cn/v1/",
        "deepseek-v4-flash",
        "SENSENOVA_API_KEY",
    )
    .await;
}

/// 英伟达 NIM 端点（同模型的**备** provider）。两家对照才能分清「模型不支持」还是「这家端点不支持」。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "live: 需 NVIDIA_API_KEY + 网络；默认跳过，用 --ignored 显式复现"]
async fn live_nvidia_deepseek_v4_flash_effort_matrix() {
    if std::env::var("NVIDIA_API_KEY")
        .map(|s| s.trim().is_empty())
        .unwrap_or(true)
    {
        eprintln!("[live] 跳过 nvidia 档位矩阵：NVIDIA_API_KEY 未设");
        return;
    }
    // ⚠️ 端点名带 `-0731`：无后缀版已于 2026-08-07 EOL（实测 `410 Gone`），NIM `/v1/models` 现只列 -0731。
    // 与 `config/providers.toml` 的 nvidia provider 保持同名——两处是独立字面量，改一处务必改另一处。
    run_effort_matrix(
        "nvidia / deepseek-ai/deepseek-v4-flash-0731",
        "https://integrate.api.nvidia.com/v1/",
        "deepseek-ai/deepseek-v4-flash-0731",
        "NVIDIA_API_KEY",
    )
    .await;
}
