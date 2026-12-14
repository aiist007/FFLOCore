//! P2b.4：证 TensorZero 的真实 config 加载器接受 `fflocore-providers` 渲染的 fallback map 形态
//! （`api_key_location = { default = "dynamic::<slot>", fallback = "env::<VAR>" }`，14 条矩阵全量）。
//!
//! 这是 plan Task 5 Step 7 的「TZ 真接受该 TOML」确定入口：把 [`fflocore_providers::to_tz_toml`]
//! 写盘后经 [`TensorZeroKernel::embedded`]（`verify_credentials=false`，零网络、零 key）构建——
//! 构建成功 = TZ 反序列化 `CredentialLocationWithFallback`（default=Dynamic、fallback=Env）通过。
//!
//! ⚠️ 嵌入内核要求多线程 runtime（`block_in_place`，见 `TensorZeroKernel::embedded`）。
use fflocore_kernel::TensorZeroKernel;
use std::io::Write;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tz_accepts_rendered_dynamic_fallback_config() {
    let rendered = fflocore_providers::to_tz_toml(false);
    // 前置自检：确认渲染确实是 fallback map 形态（非旧 env:: 单值）。
    assert!(
        rendered.contains(
            r#"api_key_location = { default = "dynamic::openai_api_key", fallback = "env::OPENAI_API_KEY" }"#
        ),
        "渲染应为 dynamic::<slot>+env:: fallback map"
    );

    // 写到进程私有临时文件（零新依赖，用 std::env::temp_dir）。
    let mut path = std::env::temp_dir();
    path.push(format!(
        "fflocore-p2b4-providers-{}.toml",
        std::process::id()
    ));
    {
        let mut f = std::fs::File::create(&path).expect("应能创建临时配置文件");
        f.write_all(rendered.as_bytes()).expect("应能写入配置");
    }

    // TZ EmbeddedGateway 真加载（verify_credentials=false，不触网、不要 key）：
    // 构建成功即证明 fallback map 被 TZ config 反序列化接受。
    let result = TensorZeroKernel::embedded(&path).await;

    // 清理临时文件（不影响断言）。
    let _ = std::fs::remove_file(&path);

    result.expect("TZ 应接受 dynamic::<slot>+env:: fallback map 配置（14 条矩阵全量）");
}
