//! 生成 P1.6 provider 矩阵的 TensorZero 配置到 stdout。
//!
//! 重新生成委员产物：
//!   cargo run -p fflocore-providers --example emit_config > config/providers.toml
//!
//! 金样本测试 `committed_config_matches_emitter` 守护委员文件与矩阵不漂移。
//!
//! 第三方中继（如 mimimax.cn）默认剔除（审计 FINDING-9，防默认部署泄客户 key+正文）；要纳入须显式
//!   FFLOCORE_ALLOW_THIRD_PARTY_RELAY=1 cargo run -p fflocore-providers --example emit_config
//! committed 的 `config/providers.toml` 须保持默认安全态（不设此 env 生成）。

fn main() {
    // opt-in 在生成期（非网关运行期）：默认安全态不含第三方中继。
    let allow_relay = std::env::var("FFLOCORE_ALLOW_THIRD_PARTY_RELAY")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    // 不额外加换行：委员文件须与 `to_tz_toml()` 逐字一致。
    print!("{}", fflocore_providers::to_tz_toml(allow_relay));
}
