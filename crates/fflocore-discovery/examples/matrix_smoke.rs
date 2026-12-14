//! 拿真 key 对内置矩阵 shim 逐家烟测可达性 / 鉴权 / 模型名（非生产件，pilot 上线前运营自检用）：
//!   cargo run -p fflocore-discovery --example matrix_smoke
//!
//! 只读 GET `{api_base}models`、不计费、fail-open；凭证从各 entry 的 `api_key_env` 读，
//! 缺则自跳（Skipped::NoKey）。原生项（无 api_base）跳过（Skipped::Native，走 TZ 默认端点不在范围）。
//! 输出：逐家一行人读摘要 + 末尾完整 JSON 报告（结构化、可喂运维流水线）。
use fflocore_discovery::matrix_smoke::{SkipReason, SmokeOutcome, classify_skip, probe_shim};
use fflocore_discovery::{EndpointProber, SmokeRecord, SmokeResult};
use fflocore_providers::MATRIX;

#[tokio::main]
async fn main() {
    let prober = EndpointProber::new().expect("烟测客户端（reqwest，内建超时）");
    let client = prober.client();

    let mut records: Vec<SmokeRecord> = Vec::with_capacity(MATRIX.len());
    let (mut probed, mut skipped_native, mut skipped_nokey) = (0usize, 0usize, 0usize);

    println!("=== 矩阵 shim 可达性烟测（只读 /models，fail-open，env-gated）===\n");
    for entry in MATRIX {
        let key = std::env::var(entry.api_key_env).ok();
        let result = match classify_skip(entry, key.as_deref()) {
            Some(SkipReason::Native) => {
                skipped_native += 1;
                SmokeResult::Skipped(SkipReason::Native)
            }
            Some(SkipReason::NoKey { env }) => {
                skipped_nokey += 1;
                println!("  ⏭  {:<26} 跳过：缺 {env}", entry.alias);
                SmokeResult::Skipped(SkipReason::NoKey { env })
            }
            None => {
                probed += 1;
                let api_base = entry.api_base.expect("shim 必有 api_base");
                let key = key.as_deref().expect("classify_skip None 蕴含 key 存在");
                let outcome = probe_shim(client, api_base, entry.upstream_model, key).await;
                println!(
                    "  {:<3} {:<26} {}",
                    glyph(&outcome),
                    entry.alias,
                    summarize(&outcome, entry.upstream_model)
                );
                SmokeResult::Probed(outcome)
            }
        };
        records.push(SmokeRecord::new(entry, result));
    }

    println!(
        "\n小结：探测 {probed} 家 · 跳过 {skipped_nokey}（缺 key）· 跳过 {skipped_native}（原生不在范围）"
    );
    if probed == 0 {
        println!(
            "（未注入任何 shim 的 *_API_KEY → 全跳过；在 fish 会话内 export 真 key 后重跑可得实测可达报告）"
        );
    }
    println!("\n--- 完整 JSON 报告 ---");
    println!(
        "{}",
        serde_json::to_string_pretty(&records).expect("序列化烟测报告")
    );
}

/// 结论 → 行首图标。
fn glyph(o: &SmokeOutcome) -> &'static str {
    match o {
        SmokeOutcome::Ok { .. } => "✅",
        SmokeOutcome::AuthFailed { .. } => "🔑",
        SmokeOutcome::NoModelList { .. } => "❓",
        SmokeOutcome::Reachable { .. } => "🔗",
        SmokeOutcome::Undecided { .. } => "…",
    }
}

/// 结论 → 人读摘要。
fn summarize(o: &SmokeOutcome, upstream: &str) -> String {
    match o {
        SmokeOutcome::Ok {
            status,
            models_seen,
            model_listed,
        } => {
            let m = if *model_listed {
                format!("模型 `{upstream}` 在库")
            } else {
                format!("⚠️ 模型 `{upstream}` 未在 /models 列出（核对模型名）")
            };
            format!("{status} 可达+鉴权通，{models_seen} 个模型；{m}")
        }
        SmokeOutcome::AuthFailed { status } => format!("{status} 鉴权失败（key 无效/无权限）"),
        SmokeOutcome::NoModelList { status } => format!("{status} 无 /models（base 配错？）"),
        SmokeOutcome::Reachable { status } => format!("{status} 端点可达（非模型库路由）"),
        SmokeOutcome::Undecided { reason } => format!("不决断：{reason}"),
    }
}
