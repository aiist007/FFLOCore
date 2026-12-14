//! 生成能力路由表金样本到 stdout（不加额外换行，须与 `store::to_toml` 逐字一致）。
//!
//! 重新生成委员产物：
//!   cargo run -p fflocore-discovery --example emit_capability_sample > config/discovery/capability_sample.toml
//!
//! 金样本测试 `store::tests::committed_sample_matches_builder` 守护委员文件与构建器不漂移。

fn main() {
    let resolver = fflocore_discovery::Resolver::from_builtin().expect("内置种子应装配");
    let table = fflocore_discovery::store::build_sample_table(&resolver);
    print!(
        "{}",
        fflocore_discovery::store::to_toml(&table).expect("序列化 TOML")
    );
}
