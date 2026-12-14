# 第三方依赖许可证清单 · THIRD-PARTY-NOTICES

> FFLO·百工 FFLOCore 在 Apache-2.0 下分发（见 [LICENSE](LICENSE) / [NOTICE](NOTICE)）。
> 本文件枚举 workspace 依赖图中**全部第三方 crate** 及其声明的 SPDX 许可证。每个 crate 均可在宽松许可下使用、
> 无 copyleft 义务（多选 `OR` 表达式一律取其宽松项——如 `r-efi` 的 `MIT OR Apache-2.0 OR LGPL-2.1-or-later`
> 取 MIT/Apache）；由 `cargo deny`（见 [deny.toml](deny.toml) `[licenses]` allowlist，不含任何 copyleft）在 CI 强制把关。
>
> **本文件为生成产物**，请勿手改。锁定于当时的 `Cargo.lock`；依赖变更后重新生成：
>
> ```bash
> cargo metadata --format-version 1 --all-features \
>   | jq -r '(.workspace_members) as $ws
>       | [.packages[] | select(.id as $id | ($ws | index($id)) | not)]
>       | sort_by(.name, .version)
>       | .[] | "| `\(.name)` | \(.version) | \(.license // "—") | \(.repository // "—") |"' \
>   >> THIRD-PARTY-NOTICES.md
> ```
>
> 完整逐 crate 许可证**全文**见 **[THIRD-PARTY-LICENSES.html](THIRD-PARTY-LICENSES.html)**（`cargo about` 生成，分发合规用）。
> 本清单是可核验的 SPDX 索引，覆盖当前依赖闭包。
>
> 重新生成全文 bundle（依赖变更后）：
>
> ```bash
> cargo about generate about.hbs -o THIRD-PARTY-LICENSES.html
> ```

共 **594** 个第三方 crate（按名称排序，去重于 name+version）：

| Crate | Version | License (SPDX) | Repository |
|-------|---------|---------------|------------|
| `ahash` | 0.7.8 | MIT OR Apache-2.0 | https://github.com/tkaitchuck/ahash |
| `ahash` | 0.8.12 | MIT OR Apache-2.0 | https://github.com/tkaitchuck/ahash |
| `aho-corasick` | 1.1.4 | Unlicense OR MIT | https://github.com/BurntSushi/aho-corasick |
| `allocator-api2` | 0.2.21 | MIT OR Apache-2.0 | https://github.com/zakarumych/allocator-api2 |
| `amd` | 0.2.2 | BSD-3-Clause | https://github.com/rwl/amd_order/ |
| `android_system_properties` | 0.1.5 | MIT/Apache-2.0 | https://github.com/nical/android_system_properties |
| `anstream` | 1.0.0 | MIT OR Apache-2.0 | https://github.com/rust-cli/anstyle.git |
| `anstyle` | 1.0.14 | MIT OR Apache-2.0 | https://github.com/rust-cli/anstyle.git |
| `anstyle-parse` | 1.0.0 | MIT OR Apache-2.0 | https://github.com/rust-cli/anstyle.git |
| `anstyle-query` | 1.1.5 | MIT OR Apache-2.0 | https://github.com/rust-cli/anstyle.git |
| `anstyle-wincon` | 3.0.11 | MIT OR Apache-2.0 | https://github.com/rust-cli/anstyle.git |
| `anyhow` | 1.0.102 | MIT OR Apache-2.0 | https://github.com/dtolnay/anyhow |
| `arc-swap` | 1.9.1 | MIT OR Apache-2.0 | https://github.com/vorner/arc-swap |
| `arcstr` | 1.2.0 | Apache-2.0 OR MIT OR Zlib | https://github.com/thomcc/arcstr |
| `arrayref` | 0.3.9 | BSD-2-Clause | https://github.com/droundy/arrayref |
| `arrayvec` | 0.7.6 | MIT OR Apache-2.0 | https://github.com/bluss/arrayvec |
| `assert-json-diff` | 2.0.2 | MIT | https://github.com/davidpdrsn/assert-json-diff.git |
| `async-lock` | 3.4.2 | Apache-2.0 OR MIT | https://github.com/smol-rs/async-lock |
| `async-stream` | 0.3.6 | MIT | https://github.com/tokio-rs/async-stream |
| `async-stream-impl` | 0.3.6 | MIT | https://github.com/tokio-rs/async-stream |
| `async-trait` | 0.1.89 | MIT OR Apache-2.0 | https://github.com/dtolnay/async-trait |
| `atoi` | 2.0.0 | MIT | https://github.com/pacman82/atoi-rs |
| `atomic-waker` | 1.1.2 | Apache-2.0 OR MIT | https://github.com/smol-rs/atomic-waker |
| `autocfg` | 1.5.1 | Apache-2.0 OR MIT | https://github.com/cuviper/autocfg |
| `autopilot-client` | 2026.5.2 | Apache-2.0 | — |
| `aws-config` | 1.8.17 | Apache-2.0 | https://github.com/smithy-lang/smithy-rs |
| `aws-credential-types` | 1.2.14 | Apache-2.0 | https://github.com/smithy-lang/smithy-rs |
| `aws-lc-rs` | 1.17.0 | ISC AND (Apache-2.0 OR ISC) | https://github.com/aws/aws-lc-rs |
| `aws-lc-sys` | 0.41.0 | ISC AND (Apache-2.0 OR ISC) AND Apache-2.0 AND MIT AND BSD-3-Clause AND (Apache-2.0 OR ISC OR MIT) AND (Apache-2.0 OR ISC OR MIT-0) | https://github.com/aws/aws-lc-rs |
| `aws-runtime` | 1.7.4 | Apache-2.0 | https://github.com/smithy-lang/smithy-rs |
| `aws-sdk-sso` | 1.100.0 | Apache-2.0 | https://github.com/awslabs/aws-sdk-rust |
| `aws-sdk-ssooidc` | 1.102.0 | Apache-2.0 | https://github.com/awslabs/aws-sdk-rust |
| `aws-sdk-sts` | 1.105.0 | Apache-2.0 | https://github.com/awslabs/aws-sdk-rust |
| `aws-sigv4` | 1.4.4 | Apache-2.0 | https://github.com/smithy-lang/smithy-rs |
| `aws-smithy-async` | 1.2.14 | Apache-2.0 | https://github.com/smithy-lang/smithy-rs |
| `aws-smithy-eventstream` | 0.60.20 | Apache-2.0 | https://github.com/smithy-lang/smithy-rs |
| `aws-smithy-http` | 0.63.6 | Apache-2.0 | https://github.com/smithy-lang/smithy-rs |
| `aws-smithy-http-client` | 1.1.13 | Apache-2.0 | https://github.com/smithy-lang/smithy-rs |
| `aws-smithy-json` | 0.62.7 | Apache-2.0 | https://github.com/smithy-lang/smithy-rs |
| `aws-smithy-observability` | 0.2.6 | Apache-2.0 | https://github.com/awslabs/smithy-rs |
| `aws-smithy-query` | 0.60.15 | Apache-2.0 | https://github.com/smithy-lang/smithy-rs |
| `aws-smithy-runtime` | 1.11.3 | Apache-2.0 | https://github.com/smithy-lang/smithy-rs |
| `aws-smithy-runtime-api` | 1.12.3 | Apache-2.0 | https://github.com/smithy-lang/smithy-rs |
| `aws-smithy-runtime-api-macros` | 1.0.0 | Apache-2.0 | https://github.com/smithy-lang/smithy-rs |
| `aws-smithy-schema` | 0.1.0 | Apache-2.0 | https://github.com/smithy-lang/smithy-rs |
| `aws-smithy-types` | 1.4.9 | Apache-2.0 | https://github.com/smithy-lang/smithy-rs |
| `aws-smithy-xml` | 0.60.15 | Apache-2.0 | https://github.com/smithy-lang/smithy-rs |
| `aws-types` | 1.3.16 | Apache-2.0 | https://github.com/smithy-lang/smithy-rs |
| `axum` | 0.8.9 | MIT | https://github.com/tokio-rs/axum |
| `axum-core` | 0.5.6 | MIT | https://github.com/tokio-rs/axum |
| `axum-macros` | 0.5.1 | MIT | https://github.com/tokio-rs/axum |
| `backon` | 1.6.0 | Apache-2.0 | https://github.com/Xuanwo/backon |
| `base64` | 0.22.1 | MIT OR Apache-2.0 | https://github.com/marshallpierce/rust-base64 |
| `base64-simd` | 0.8.0 | MIT | https://github.com/Nugine/simd |
| `bit-set` | 0.8.0 | Apache-2.0 OR MIT | https://github.com/contain-rs/bit-set |
| `bit-vec` | 0.8.0 | Apache-2.0 OR MIT | https://github.com/contain-rs/bit-vec |
| `bitflags` | 2.11.1 | MIT OR Apache-2.0 | https://github.com/bitflags/bitflags |
| `bitvec` | 1.0.1 | MIT | https://github.com/bitvecto-rs/bitvec |
| `blake3` | 1.8.5 | CC0-1.0 OR Apache-2.0 OR Apache-2.0 WITH LLVM-exception | https://github.com/BLAKE3-team/BLAKE3 |
| `block-buffer` | 0.10.4 | MIT OR Apache-2.0 | https://github.com/RustCrypto/utils |
| `block-buffer` | 0.12.0 | MIT OR Apache-2.0 | https://github.com/RustCrypto/utils |
| `borrow-or-share` | 0.2.4 | MIT-0 | https://github.com/yescallop/borrow-or-share |
| `borsh` | 1.6.1 | MIT OR Apache-2.0 | https://github.com/near/borsh-rs |
| `borsh-derive` | 1.6.1 | Apache-2.0 | https://github.com/near/borsh-rs |
| `bs58` | 0.5.1 | MIT/Apache-2.0 | https://github.com/Nullus157/bs58-rs |
| `bstr` | 1.12.1 | MIT OR Apache-2.0 | https://github.com/BurntSushi/bstr |
| `built` | 0.8.1 | MIT | https://github.com/lukaslueg/built |
| `bumpalo` | 3.20.3 | MIT OR Apache-2.0 | https://github.com/fitzgen/bumpalo |
| `bytecheck` | 0.6.12 | MIT | https://github.com/djkoloski/bytecheck |
| `bytecheck_derive` | 0.6.12 | MIT | https://github.com/djkoloski/bytecheck |
| `bytecount` | 0.6.9 | Apache-2.0/MIT | https://github.com/llogiq/bytecount |
| `byteorder` | 1.5.0 | Unlicense OR MIT | https://github.com/BurntSushi/byteorder |
| `bytes` | 1.11.1 | MIT | https://github.com/tokio-rs/bytes |
| `bytes-utils` | 0.1.4 | Apache-2.0/MIT | https://github.com/vorner/bytes-utils |
| `cc` | 1.2.63 | MIT OR Apache-2.0 | https://github.com/rust-lang/cc-rs |
| `cfb` | 0.7.3 | MIT | https://github.com/mdsteele/rust-cfb |
| `cfg-if` | 1.0.4 | MIT OR Apache-2.0 | https://github.com/rust-lang/cfg-if |
| `cfg_aliases` | 0.2.1 | MIT | https://github.com/katharostech/cfg_aliases |
| `chacha20` | 0.10.0 | MIT OR Apache-2.0 | https://github.com/RustCrypto/stream-ciphers |
| `chrono` | 0.4.44 | MIT OR Apache-2.0 | https://github.com/chronotope/chrono |
| `clap` | 4.6.1 | MIT OR Apache-2.0 | https://github.com/clap-rs/clap |
| `clap_builder` | 4.6.0 | MIT OR Apache-2.0 | https://github.com/clap-rs/clap |
| `clap_derive` | 4.6.1 | MIT OR Apache-2.0 | https://github.com/clap-rs/clap |
| `clap_lex` | 1.1.0 | MIT OR Apache-2.0 | https://github.com/clap-rs/clap |
| `clarabel` | 0.11.1 | Apache-2.0 | https://github.com/oxfordcontrol/Clarabel.rs |
| `cmake` | 0.1.58 | MIT OR Apache-2.0 | https://github.com/rust-lang/cmake-rs |
| `cmov` | 0.5.4 | Apache-2.0 OR MIT | https://github.com/RustCrypto/utils |
| `colorchoice` | 1.0.5 | MIT OR Apache-2.0 | https://github.com/rust-cli/anstyle.git |
| `combine` | 4.6.7 | MIT | https://github.com/Marwes/combine |
| `concurrent-queue` | 2.5.0 | Apache-2.0 OR MIT | https://github.com/smol-rs/concurrent-queue |
| `console` | 0.16.3 | MIT | https://github.com/console-rs/console |
| `const-oid` | 0.10.2 | Apache-2.0 OR MIT | https://github.com/RustCrypto/formats |
| `constant_time_eq` | 0.4.2 | CC0-1.0 OR MIT-0 OR Apache-2.0 | https://github.com/cesarb/constant_time_eq |
| `core-foundation` | 0.10.1 | MIT OR Apache-2.0 | https://github.com/servo/core-foundation-rs |
| `core-foundation` | 0.9.4 | MIT OR Apache-2.0 | https://github.com/servo/core-foundation-rs |
| `core-foundation-sys` | 0.8.7 | MIT OR Apache-2.0 | https://github.com/servo/core-foundation-rs |
| `cpufeatures` | 0.2.17 | MIT OR Apache-2.0 | https://github.com/RustCrypto/utils |
| `cpufeatures` | 0.3.0 | MIT OR Apache-2.0 | https://github.com/RustCrypto/utils |
| `crc` | 3.4.0 | MIT OR Apache-2.0 | https://github.com/mrhooray/crc-rs.git |
| `crc-catalog` | 2.5.0 | MIT OR Apache-2.0 | https://github.com/akhilles/crc-catalog.git |
| `crc32fast` | 1.5.0 | MIT OR Apache-2.0 | https://github.com/srijs/rust-crc32fast |
| `crossbeam-channel` | 0.5.15 | MIT OR Apache-2.0 | https://github.com/crossbeam-rs/crossbeam |
| `crossbeam-epoch` | 0.9.18 | MIT OR Apache-2.0 | https://github.com/crossbeam-rs/crossbeam |
| `crossbeam-queue` | 0.3.12 | MIT OR Apache-2.0 | https://github.com/crossbeam-rs/crossbeam |
| `crossbeam-utils` | 0.8.21 | MIT OR Apache-2.0 | https://github.com/crossbeam-rs/crossbeam |
| `crypto-common` | 0.1.7 | MIT OR Apache-2.0 | https://github.com/RustCrypto/traits |
| `crypto-common` | 0.2.2 | MIT OR Apache-2.0 | https://github.com/RustCrypto/traits |
| `ctutils` | 0.4.2 | Apache-2.0 OR MIT | https://github.com/RustCrypto/utils |
| `darling` | 0.14.4 | MIT | https://github.com/TedDriggs/darling |
| `darling` | 0.20.11 | MIT | https://github.com/TedDriggs/darling |
| `darling` | 0.23.0 | MIT | https://github.com/TedDriggs/darling |
| `darling_core` | 0.14.4 | MIT | https://github.com/TedDriggs/darling |
| `darling_core` | 0.20.11 | MIT | https://github.com/TedDriggs/darling |
| `darling_core` | 0.23.0 | MIT | https://github.com/TedDriggs/darling |
| `darling_macro` | 0.14.4 | MIT | https://github.com/TedDriggs/darling |
| `darling_macro` | 0.20.11 | MIT | https://github.com/TedDriggs/darling |
| `darling_macro` | 0.23.0 | MIT | https://github.com/TedDriggs/darling |
| `dashmap` | 6.2.1 | MIT | https://github.com/xacrimon/dashmap |
| `data-encoding` | 2.11.0 | MIT | https://github.com/ia0/data-encoding |
| `deadpool` | 0.12.3 | MIT OR Apache-2.0 | https://github.com/bikeshedder/deadpool |
| `deadpool-runtime` | 0.1.4 | MIT OR Apache-2.0 | https://github.com/bikeshedder/deadpool |
| `deranged` | 0.5.8 | MIT OR Apache-2.0 | https://github.com/jhpratt/deranged |
| `derive_builder` | 0.11.2 | MIT/Apache-2.0 | https://github.com/colin-kiegel/rust-derive-builder |
| `derive_builder` | 0.20.2 | MIT OR Apache-2.0 | https://github.com/colin-kiegel/rust-derive-builder |
| `derive_builder_core` | 0.11.2 | MIT/Apache-2.0 | https://github.com/colin-kiegel/rust-derive-builder |
| `derive_builder_core` | 0.20.2 | MIT OR Apache-2.0 | https://github.com/colin-kiegel/rust-derive-builder |
| `derive_builder_macro` | 0.11.2 | MIT/Apache-2.0 | https://github.com/colin-kiegel/rust-derive-builder |
| `derive_builder_macro` | 0.20.2 | MIT OR Apache-2.0 | https://github.com/colin-kiegel/rust-derive-builder |
| `digest` | 0.10.7 | MIT OR Apache-2.0 | https://github.com/RustCrypto/traits |
| `digest` | 0.11.3 | MIT OR Apache-2.0 | https://github.com/RustCrypto/traits |
| `displaydoc` | 0.2.6 | MIT OR Apache-2.0 | https://github.com/yaahc/displaydoc |
| `dotenvy` | 0.15.7 | MIT | https://github.com/allan2/dotenvy |
| `dunce` | 1.0.5 | CC0-1.0 OR MIT-0 OR Apache-2.0 | https://gitlab.com/kornelski/dunce |
| `durable` | 0.1.0 | Apache-2.0 | — |
| `durable-tools-spawn` | 2026.5.2 | Apache-2.0 | — |
| `dyn-clone` | 1.0.20 | MIT OR Apache-2.0 | https://github.com/dtolnay/dyn-clone |
| `either` | 1.16.0 | MIT OR Apache-2.0 | https://github.com/rayon-rs/either |
| `email_address` | 0.2.9 | MIT | https://github.com/johnstonskj/rust-email_address.git |
| `encode_unicode` | 1.0.0 | Apache-2.0 OR MIT | https://github.com/tormol/encode_unicode |
| `encoding_rs` | 0.8.35 | (Apache-2.0 OR MIT) AND BSD-3-Clause | https://github.com/hsivonen/encoding_rs |
| `enum-map` | 2.7.3 | MIT OR Apache-2.0 | https://codeberg.org/xfix/enum-map |
| `enum-map-derive` | 0.17.0 | MIT OR Apache-2.0 | https://codeberg.org/xfix/enum-map |
| `enum_dispatch` | 0.3.13 | MIT OR Apache-2.0 | https://gitlab.com/antonok/enum_dispatch |
| `equivalent` | 1.0.2 | Apache-2.0 OR MIT | https://github.com/indexmap-rs/equivalent |
| `errno` | 0.3.14 | MIT OR Apache-2.0 | https://github.com/lambda-fairy/rust-errno |
| `etcetera` | 0.11.0 | MIT OR Apache-2.0 | https://github.com/lunacookies/etcetera |
| `evaluations` | 2026.5.2 | Apache-2.0 | — |
| `event-listener` | 5.4.1 | Apache-2.0 OR MIT | https://github.com/smol-rs/event-listener |
| `event-listener-strategy` | 0.5.4 | Apache-2.0 OR MIT | https://github.com/smol-rs/event-listener-strategy |
| `evmap` | 11.0.0 | MIT OR Apache-2.0 | https://github.com/jonhoo/evmap.git |
| `fancy-regex` | 0.18.0 | MIT | https://github.com/fancy-regex/fancy-regex |
| `fastrand` | 2.4.1 | Apache-2.0 OR MIT | https://github.com/smol-rs/fastrand |
| `find-msvc-tools` | 0.1.9 | MIT OR Apache-2.0 | https://github.com/rust-lang/cc-rs |
| `fluent-uri` | 0.4.1 | MIT | https://github.com/yescallop/fluent-uri-rs |
| `flume` | 0.12.0 | Apache-2.0/MIT | https://github.com/zesterer/flume |
| `fnv` | 1.0.7 | Apache-2.0 / MIT | https://github.com/servo/rust-fnv |
| `foldhash` | 0.1.5 | Zlib | https://github.com/orlp/foldhash |
| `foldhash` | 0.2.0 | Zlib | https://github.com/orlp/foldhash |
| `form_urlencoded` | 1.2.2 | MIT OR Apache-2.0 | https://github.com/servo/rust-url |
| `fraction` | 0.15.4 | MIT OR Apache-2.0 | https://github.com/dnsl48/fraction.git |
| `fs_extra` | 1.3.0 | MIT | https://github.com/webdesus/fs_extra |
| `funty` | 2.0.0 | MIT | https://github.com/myrrlyn/funty |
| `futures` | 0.3.32 | MIT OR Apache-2.0 | https://github.com/rust-lang/futures-rs |
| `futures-channel` | 0.3.32 | MIT OR Apache-2.0 | https://github.com/rust-lang/futures-rs |
| `futures-core` | 0.3.32 | MIT OR Apache-2.0 | https://github.com/rust-lang/futures-rs |
| `futures-executor` | 0.3.32 | MIT OR Apache-2.0 | https://github.com/rust-lang/futures-rs |
| `futures-intrusive` | 0.5.0 | MIT OR Apache-2.0 | https://github.com/Matthias247/futures-intrusive |
| `futures-io` | 0.3.32 | MIT OR Apache-2.0 | https://github.com/rust-lang/futures-rs |
| `futures-macro` | 0.3.32 | MIT OR Apache-2.0 | https://github.com/rust-lang/futures-rs |
| `futures-sink` | 0.3.32 | MIT OR Apache-2.0 | https://github.com/rust-lang/futures-rs |
| `futures-task` | 0.3.32 | MIT OR Apache-2.0 | https://github.com/rust-lang/futures-rs |
| `futures-util` | 0.3.32 | MIT OR Apache-2.0 | https://github.com/rust-lang/futures-rs |
| `generator` | 0.8.9 | MIT/Apache-2.0 | https://github.com/Xudong-Huang/generator-rs.git |
| `generic-array` | 0.14.7 | MIT | https://github.com/fizyk20/generic-array.git |
| `getrandom` | 0.2.17 | MIT OR Apache-2.0 | https://github.com/rust-random/getrandom |
| `getrandom` | 0.3.4 | MIT OR Apache-2.0 | https://github.com/rust-random/getrandom |
| `getrandom` | 0.4.2 | MIT OR Apache-2.0 | https://github.com/rust-random/getrandom |
| `globset` | 0.4.18 | Unlicense OR MIT | https://github.com/BurntSushi/ripgrep/tree/master/crates/globset |
| `gloo-timers` | 0.3.0 | MIT OR Apache-2.0 | https://github.com/rustwasm/gloo/tree/master/crates/timers |
| `google-cloud-auth` | 1.10.0 | Apache-2.0 | https://github.com/googleapis/google-cloud-rust/tree/main |
| `google-cloud-gax` | 1.10.0 | Apache-2.0 | https://github.com/googleapis/google-cloud-rust/tree/main |
| `google-cloud-rpc` | 1.5.0 | Apache-2.0 | https://github.com/googleapis/google-cloud-rust/tree/main |
| `google-cloud-wkt` | 1.4.0 | Apache-2.0 | https://github.com/googleapis/google-cloud-rust/tree/main |
| `h2` | 0.4.14 | MIT | https://github.com/hyperium/h2 |
| `hashbag` | 0.1.13 | MIT OR Apache-2.0 | https://github.com/jonhoo/hashbag.git |
| `hashbrown` | 0.12.3 | MIT OR Apache-2.0 | https://github.com/rust-lang/hashbrown |
| `hashbrown` | 0.14.5 | MIT OR Apache-2.0 | https://github.com/rust-lang/hashbrown |
| `hashbrown` | 0.15.5 | MIT OR Apache-2.0 | https://github.com/rust-lang/hashbrown |
| `hashbrown` | 0.16.1 | MIT OR Apache-2.0 | https://github.com/rust-lang/hashbrown |
| `hashbrown` | 0.17.1 | MIT OR Apache-2.0 | https://github.com/rust-lang/hashbrown |
| `hashlink` | 0.11.0 | MIT OR Apache-2.0 | https://github.com/kyren/hashlink |
| `heck` | 0.5.0 | MIT OR Apache-2.0 | https://github.com/withoutboats/heck |
| `hermit-abi` | 0.5.2 | MIT OR Apache-2.0 | https://github.com/hermit-os/hermit-rs |
| `hex` | 0.4.3 | MIT OR Apache-2.0 | https://github.com/KokaKiwi/rust-hex |
| `hkdf` | 0.13.0 | MIT OR Apache-2.0 | https://github.com/RustCrypto/KDFs/ |
| `hmac` | 0.13.0 | MIT OR Apache-2.0 | https://github.com/RustCrypto/MACs |
| `hostname` | 0.4.2 | MIT | https://github.com/djc/hostname |
| `http` | 0.2.12 | MIT OR Apache-2.0 | https://github.com/hyperium/http |
| `http` | 1.4.1 | MIT OR Apache-2.0 | https://github.com/hyperium/http |
| `http-body` | 0.4.6 | MIT | https://github.com/hyperium/http-body |
| `http-body` | 1.0.1 | MIT | https://github.com/hyperium/http-body |
| `http-body-util` | 0.1.3 | MIT | https://github.com/hyperium/http-body |
| `http-range-header` | 0.4.2 | MIT | https://github.com/MarcusGrass/parse-range-headers |
| `httparse` | 1.10.1 | MIT OR Apache-2.0 | https://github.com/seanmonstar/httparse |
| `httpdate` | 1.0.3 | MIT OR Apache-2.0 | https://github.com/pyfisch/httpdate |
| `humantime` | 2.3.0 | MIT OR Apache-2.0 | https://github.com/chronotope/humantime |
| `hybrid-array` | 0.4.12 | MIT OR Apache-2.0 | https://github.com/RustCrypto/hybrid-array |
| `hyper` | 1.10.1 | MIT | https://github.com/hyperium/hyper |
| `hyper-rustls` | 0.27.9 | Apache-2.0 OR ISC OR MIT | https://github.com/rustls/hyper-rustls |
| `hyper-timeout` | 0.5.2 | MIT OR Apache-2.0 | https://github.com/hjr3/hyper-timeout |
| `hyper-util` | 0.1.20 | MIT | https://github.com/hyperium/hyper-util |
| `iana-time-zone` | 0.1.65 | MIT OR Apache-2.0 | https://github.com/strawlab/iana-time-zone |
| `iana-time-zone-haiku` | 0.1.2 | MIT OR Apache-2.0 | https://github.com/strawlab/iana-time-zone |
| `icu_collections` | 2.2.0 | Unicode-3.0 | https://github.com/unicode-org/icu4x |
| `icu_locale_core` | 2.2.0 | Unicode-3.0 | https://github.com/unicode-org/icu4x |
| `icu_normalizer` | 2.2.0 | Unicode-3.0 | https://github.com/unicode-org/icu4x |
| `icu_normalizer_data` | 2.2.0 | Unicode-3.0 | https://github.com/unicode-org/icu4x |
| `icu_properties` | 2.2.0 | Unicode-3.0 | https://github.com/unicode-org/icu4x |
| `icu_properties_data` | 2.2.0 | Unicode-3.0 | https://github.com/unicode-org/icu4x |
| `icu_provider` | 2.2.0 | Unicode-3.0 | https://github.com/unicode-org/icu4x |
| `id-arena` | 2.3.0 | MIT/Apache-2.0 | https://github.com/fitzgen/id-arena |
| `ident_case` | 1.0.1 | MIT/Apache-2.0 | https://github.com/TedDriggs/ident_case |
| `idna` | 1.1.0 | MIT OR Apache-2.0 | https://github.com/servo/rust-url/ |
| `idna_adapter` | 1.2.2 | Apache-2.0 OR MIT | https://github.com/hsivonen/idna_adapter |
| `indexmap` | 1.9.3 | Apache-2.0 OR MIT | https://github.com/bluss/indexmap |
| `indexmap` | 2.14.0 | Apache-2.0 OR MIT | https://github.com/indexmap-rs/indexmap |
| `indicatif` | 0.18.4 | MIT | https://github.com/console-rs/indicatif |
| `infer` | 0.19.0 | MIT | https://github.com/bojand/infer |
| `init-tracing-opentelemetry` | 0.38.0 | CC0-1.0 | https://github.com/davidB/tracing-opentelemetry-instrumentation-sdk |
| `ipnet` | 2.12.0 | MIT OR Apache-2.0 | https://github.com/krisprice/ipnet |
| `is_terminal_polyfill` | 1.70.2 | MIT OR Apache-2.0 | https://github.com/polyfill-rs/is_terminal_polyfill |
| `itertools` | 0.11.0 | MIT OR Apache-2.0 | https://github.com/rust-itertools/itertools |
| `itertools` | 0.14.0 | MIT OR Apache-2.0 | https://github.com/rust-itertools/itertools |
| `itoa` | 1.0.18 | MIT OR Apache-2.0 | https://github.com/dtolnay/itoa |
| `jni` | 0.22.4 | MIT OR Apache-2.0 | https://github.com/jni-rs/jni-rs |
| `jni-macros` | 0.22.4 | MIT OR Apache-2.0 | https://github.com/jni-rs/jni-rs |
| `jni-sys` | 0.4.1 | MIT OR Apache-2.0 | https://github.com/jni-rs/jni-sys |
| `jni-sys-macros` | 0.4.1 | MIT OR Apache-2.0 | https://github.com/jni-rs/jni-sys |
| `jobserver` | 0.1.34 | MIT OR Apache-2.0 | https://github.com/rust-lang/jobserver-rs |
| `js-sys` | 0.3.99 | MIT OR Apache-2.0 | https://github.com/wasm-bindgen/wasm-bindgen/tree/master/crates/js-sys |
| `json-pointer` | 0.3.4 | MIT | https://github.com/jmap-rs/json-pointer |
| `jsonschema` | 0.46.5 | MIT | https://github.com/Stranger6667/jsonschema |
| `jsonwebtoken` | 10.4.0 | MIT | https://github.com/Keats/jsonwebtoken |
| `lazy_static` | 1.5.0 | MIT OR Apache-2.0 | https://github.com/rust-lang-nursery/lazy-static.rs |
| `leb128fmt` | 0.1.0 | MIT OR Apache-2.0 | https://github.com/bluk/leb128fmt |
| `left-right` | 0.11.7 | MIT OR Apache-2.0 | https://github.com/jonhoo/left-right.git |
| `libc` | 0.2.186 | MIT OR Apache-2.0 | https://github.com/rust-lang/libc |
| `libsqlite3-sys` | 0.37.0 | MIT | https://github.com/rusqlite/rusqlite |
| `linux-raw-sys` | 0.12.1 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | https://github.com/sunfishcode/linux-raw-sys |
| `litemap` | 0.8.2 | Unicode-3.0 | https://github.com/unicode-org/icu4x |
| `lock_api` | 0.4.14 | MIT OR Apache-2.0 | https://github.com/Amanieu/parking_lot |
| `log` | 0.4.30 | MIT OR Apache-2.0 | https://github.com/rust-lang/log |
| `loom` | 0.7.2 | MIT | https://github.com/tokio-rs/loom |
| `lru-slab` | 0.1.2 | MIT OR Apache-2.0 OR Zlib | https://github.com/Ralith/lru-slab |
| `matchers` | 0.2.0 | MIT | https://github.com/hawkw/matchers |
| `matchit` | 0.8.4 | MIT AND BSD-3-Clause | https://github.com/ibraheemdev/matchit |
| `md-5` | 0.10.6 | MIT OR Apache-2.0 | https://github.com/RustCrypto/hashes |
| `md-5` | 0.11.0 | MIT OR Apache-2.0 | https://github.com/RustCrypto/hashes |
| `memchr` | 2.8.1 | Unlicense OR MIT | https://github.com/BurntSushi/memchr |
| `memo-map` | 0.3.3 | Apache-2.0 | https://github.com/mitsuhiko/memo-map |
| `metrics` | 0.24.6 | MIT | https://github.com/metrics-rs/metrics |
| `metrics-exporter-prometheus` | 0.18.3 | MIT AND Apache-2.0 | https://github.com/metrics-rs/metrics |
| `metrics-util` | 0.20.4 | MIT | https://github.com/metrics-rs/metrics |
| `micromap` | 0.3.0 | MIT | https://github.com/yegor256/micromap |
| `mime` | 0.3.17 | MIT OR Apache-2.0 | https://github.com/hyperium/mime |
| `mime` | 0.4.0-a.0 | MIT | https://github.com/hyperium/mime |
| `mime-parse` | 0.0.0 | MIT | https://github.com/hyperium/mime |
| `mime_guess` | 2.0.5 | MIT | https://github.com/abonander/mime_guess |
| `minijinja` | 2.20.0 | Apache-2.0 | https://github.com/mitsuhiko/minijinja |
| `minijinja-utils` | 2026.5.2 | Apache-2.0 | — |
| `mio` | 1.2.1 | MIT | https://github.com/tokio-rs/mio |
| `moka` | 0.12.15 | (MIT OR Apache-2.0) AND Apache-2.0 | https://github.com/moka-rs/moka |
| `nu-ansi-term` | 0.50.3 | MIT | https://github.com/nushell/nu-ansi-term |
| `num` | 0.4.3 | MIT OR Apache-2.0 | https://github.com/rust-num/num |
| `num-bigint` | 0.4.6 | MIT OR Apache-2.0 | https://github.com/rust-num/num-bigint |
| `num-cmp` | 0.1.0 | MIT/Apache-2.0 | https://github.com/lifthrasiir/num-cmp |
| `num-complex` | 0.4.6 | MIT OR Apache-2.0 | https://github.com/rust-num/num-complex |
| `num-conv` | 0.2.2 | MIT OR Apache-2.0 | https://github.com/jhpratt/num-conv |
| `num-integer` | 0.1.46 | MIT OR Apache-2.0 | https://github.com/rust-num/num-integer |
| `num-iter` | 0.1.45 | MIT OR Apache-2.0 | https://github.com/rust-num/num-iter |
| `num-rational` | 0.4.2 | MIT OR Apache-2.0 | https://github.com/rust-num/num-rational |
| `num-traits` | 0.2.19 | MIT OR Apache-2.0 | https://github.com/rust-num/num-traits |
| `num_cpus` | 1.17.0 | MIT OR Apache-2.0 | https://github.com/seanmonstar/num_cpus |
| `object_store` | 0.13.2 | MIT/Apache-2.0 | https://github.com/apache/arrow-rs-object-store |
| `once_cell` | 1.21.4 | MIT OR Apache-2.0 | https://github.com/matklad/once_cell |
| `once_cell_polyfill` | 1.70.2 | MIT OR Apache-2.0 | https://github.com/polyfill-rs/once_cell_polyfill |
| `openssl-probe` | 0.2.1 | MIT OR Apache-2.0 | https://github.com/rustls/openssl-probe |
| `opentelemetry` | 0.32.0 | Apache-2.0 | https://github.com/open-telemetry/opentelemetry-rust/tree/main/opentelemetry |
| `opentelemetry-aws` | 0.20.0 | Apache-2.0 | https://github.com/open-telemetry/opentelemetry-rust-contrib/tree/main/opentelemetry-aws |
| `opentelemetry-http` | 0.32.0 | Apache-2.0 | https://github.com/open-telemetry/opentelemetry-rust/tree/main/opentelemetry-http |
| `opentelemetry-otlp` | 0.32.0 | Apache-2.0 | https://github.com/open-telemetry/opentelemetry-rust/tree/main/opentelemetry-otlp |
| `opentelemetry-proto` | 0.32.0 | Apache-2.0 | https://github.com/open-telemetry/opentelemetry-rust/tree/main/opentelemetry-proto |
| `opentelemetry-semantic-conventions` | 0.32.0 | Apache-2.0 | https://github.com/open-telemetry/opentelemetry-rust/tree/main/opentelemetry-semantic-conventions |
| `opentelemetry_sdk` | 0.32.1 | Apache-2.0 | https://github.com/open-telemetry/opentelemetry-rust/tree/main/opentelemetry-sdk |
| `outref` | 0.5.2 | MIT | https://github.com/Nugine/outref |
| `parking` | 2.2.1 | Apache-2.0 OR MIT | https://github.com/smol-rs/parking |
| `parking_lot` | 0.12.5 | MIT OR Apache-2.0 | https://github.com/Amanieu/parking_lot |
| `parking_lot_core` | 0.9.12 | MIT OR Apache-2.0 | https://github.com/Amanieu/parking_lot |
| `paste` | 1.0.15 | MIT OR Apache-2.0 | https://github.com/dtolnay/paste |
| `pem` | 3.0.6 | MIT | https://github.com/jcreekmore/pem-rs.git |
| `percent-encoding` | 2.3.2 | MIT OR Apache-2.0 | https://github.com/servo/rust-url/ |
| `pin-project` | 1.1.13 | Apache-2.0 OR MIT | https://github.com/taiki-e/pin-project |
| `pin-project-internal` | 1.1.13 | Apache-2.0 OR MIT | https://github.com/taiki-e/pin-project |
| `pin-project-lite` | 0.2.17 | Apache-2.0 OR MIT | https://github.com/taiki-e/pin-project-lite |
| `pin-utils` | 0.1.0 | MIT OR Apache-2.0 | https://github.com/rust-lang-nursery/pin-utils |
| `pkg-config` | 0.3.33 | MIT OR Apache-2.0 | https://github.com/rust-lang/pkg-config-rs |
| `portable-atomic` | 1.13.1 | Apache-2.0 OR MIT | https://github.com/taiki-e/portable-atomic |
| `potential_utf` | 0.1.5 | Unicode-3.0 | https://github.com/unicode-org/icu4x |
| `powerfmt` | 0.2.0 | MIT OR Apache-2.0 | https://github.com/jhpratt/powerfmt |
| `ppv-lite86` | 0.2.21 | MIT OR Apache-2.0 | https://github.com/cryptocorrosion/cryptocorrosion |
| `prettyplease` | 0.2.37 | MIT OR Apache-2.0 | https://github.com/dtolnay/prettyplease |
| `proc-macro-crate` | 3.5.0 | MIT OR Apache-2.0 | https://github.com/bkchr/proc-macro-crate |
| `proc-macro2` | 1.0.106 | MIT OR Apache-2.0 | https://github.com/dtolnay/proc-macro2 |
| `prost` | 0.14.3 | Apache-2.0 | https://github.com/tokio-rs/prost |
| `prost-derive` | 0.14.3 | Apache-2.0 | https://github.com/tokio-rs/prost |
| `prost-types` | 0.14.3 | Apache-2.0 | https://github.com/tokio-rs/prost |
| `ptr_meta` | 0.1.4 | MIT | https://github.com/djkoloski/ptr_meta |
| `ptr_meta_derive` | 0.1.4 | MIT | https://github.com/djkoloski/ptr_meta |
| `quanta` | 0.12.6 | MIT | https://github.com/metrics-rs/quanta |
| `quick-error` | 1.2.3 | MIT/Apache-2.0 | http://github.com/tailhook/quick-error |
| `quick-xml` | 0.39.4 | MIT | https://github.com/tafia/quick-xml |
| `quinn` | 0.11.9 | MIT OR Apache-2.0 | https://github.com/quinn-rs/quinn |
| `quinn-proto` | 0.11.14 | MIT OR Apache-2.0 | https://github.com/quinn-rs/quinn |
| `quinn-udp` | 0.5.14 | MIT OR Apache-2.0 | https://github.com/quinn-rs/quinn |
| `quote` | 1.0.45 | MIT OR Apache-2.0 | https://github.com/dtolnay/quote |
| `quoted-string` | 0.2.2 | MIT/Apache-2.0 | https://github.com/1aim/quoted-string |
| `r-efi` | 5.3.0 | MIT OR Apache-2.0 OR LGPL-2.1-or-later | https://github.com/r-efi/r-efi |
| `r-efi` | 6.0.0 | MIT OR Apache-2.0 OR LGPL-2.1-or-later | https://github.com/r-efi/r-efi |
| `radium` | 0.7.0 | MIT | https://github.com/bitvecto-rs/radium |
| `rand` | 0.10.1 | MIT OR Apache-2.0 | https://github.com/rust-random/rand |
| `rand` | 0.8.6 | MIT OR Apache-2.0 | https://github.com/rust-random/rand |
| `rand` | 0.9.4 | MIT OR Apache-2.0 | https://github.com/rust-random/rand |
| `rand_chacha` | 0.3.1 | MIT OR Apache-2.0 | https://github.com/rust-random/rand |
| `rand_chacha` | 0.9.0 | MIT OR Apache-2.0 | https://github.com/rust-random/rand |
| `rand_core` | 0.10.1 | MIT OR Apache-2.0 | https://github.com/rust-random/rand_core |
| `rand_core` | 0.6.4 | MIT OR Apache-2.0 | https://github.com/rust-random/rand |
| `rand_core` | 0.9.5 | MIT OR Apache-2.0 | https://github.com/rust-random/rand |
| `rand_xoshiro` | 0.7.0 | MIT OR Apache-2.0 | https://github.com/rust-random/rngs |
| `rapidhash` | 4.4.1 | MIT OR Apache-2.0 | https://github.com/hoxxep/rapidhash |
| `raw-cpuid` | 11.6.0 | MIT | https://github.com/gz/rust-cpuid |
| `redis` | 1.2.2 | BSD-3-Clause | https://github.com/redis-rs/redis-rs |
| `redox_syscall` | 0.5.18 | MIT | https://gitlab.redox-os.org/redox-os/syscall |
| `ref-cast` | 1.0.25 | MIT OR Apache-2.0 | https://github.com/dtolnay/ref-cast |
| `ref-cast-impl` | 1.0.25 | MIT OR Apache-2.0 | https://github.com/dtolnay/ref-cast |
| `referencing` | 0.46.5 | MIT | https://github.com/Stranger6667/jsonschema |
| `regex` | 1.12.3 | MIT OR Apache-2.0 | https://github.com/rust-lang/regex |
| `regex-automata` | 0.4.14 | MIT OR Apache-2.0 | https://github.com/rust-lang/regex |
| `regex-lite` | 0.1.9 | MIT OR Apache-2.0 | https://github.com/rust-lang/regex |
| `regex-syntax` | 0.8.10 | MIT OR Apache-2.0 | https://github.com/rust-lang/regex |
| `rend` | 0.4.2 | MIT | https://github.com/djkoloski/rend |
| `reqwest` | 0.12.28 | MIT OR Apache-2.0 | https://github.com/seanmonstar/reqwest |
| `reqwest` | 0.13.4 | MIT OR Apache-2.0 | https://github.com/seanmonstar/reqwest |
| `reqwest-sse-stream` | 2026.5.2 | Apache-2.0 | — |
| `ring` | 0.17.14 | Apache-2.0 AND ISC | https://github.com/briansmith/ring |
| `rkyv` | 0.7.46 | MIT | https://github.com/rkyv/rkyv |
| `rkyv_derive` | 0.7.46 | MIT | https://github.com/rkyv/rkyv |
| `rust_decimal` | 1.42.0 | MIT | https://github.com/paupino/rust-decimal |
| `rust_decimal_macros` | 1.40.0 | MIT | https://github.com/paupino/rust-decimal |
| `rustc-hash` | 2.1.2 | Apache-2.0 OR MIT | https://github.com/rust-lang/rustc-hash |
| `rustc_version` | 0.4.1 | MIT OR Apache-2.0 | https://github.com/djc/rustc-version-rs |
| `rustix` | 1.1.4 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | https://github.com/bytecodealliance/rustix |
| `rustls` | 0.23.40 | Apache-2.0 OR ISC OR MIT | https://github.com/rustls/rustls |
| `rustls-native-certs` | 0.8.4 | Apache-2.0 OR ISC OR MIT | https://github.com/rustls/rustls-native-certs |
| `rustls-pki-types` | 1.14.1 | MIT OR Apache-2.0 | https://github.com/rustls/pki-types |
| `rustls-platform-verifier` | 0.7.0 | MIT OR Apache-2.0 | https://github.com/rustls/rustls-platform-verifier |
| `rustls-platform-verifier-android` | 0.1.1 | MIT OR Apache-2.0 | https://github.com/rustls/rustls-platform-verifier |
| `rustls-webpki` | 0.103.13 | ISC | https://github.com/rustls/webpki |
| `rustversion` | 1.0.22 | MIT OR Apache-2.0 | https://github.com/dtolnay/rustversion |
| `ryu` | 1.0.23 | Apache-2.0 OR BSL-1.0 | https://github.com/dtolnay/ryu |
| `same-file` | 1.0.6 | Unlicense/MIT | https://github.com/BurntSushi/same-file |
| `schannel` | 0.1.29 | MIT | https://github.com/steffengy/schannel-rs |
| `schemars` | 0.9.0 | MIT | https://github.com/GREsau/schemars |
| `schemars` | 1.2.1 | MIT | https://github.com/GREsau/schemars |
| `schemars_derive` | 1.2.1 | MIT | https://github.com/GREsau/schemars |
| `scoped-tls` | 1.0.1 | MIT/Apache-2.0 | https://github.com/alexcrichton/scoped-tls |
| `scopeguard` | 1.2.0 | MIT OR Apache-2.0 | https://github.com/bluss/scopeguard |
| `seahash` | 4.1.0 | MIT | https://gitlab.redox-os.org/redox-os/seahash |
| `secrecy` | 0.10.3 | Apache-2.0 OR MIT | https://github.com/iqlusioninc/crates/tree/main/secrecy |
| `security-framework` | 3.7.0 | MIT OR Apache-2.0 | https://github.com/kornelski/rust-security-framework |
| `security-framework-sys` | 2.17.0 | MIT OR Apache-2.0 | https://github.com/kornelski/rust-security-framework |
| `semver` | 1.0.28 | MIT OR Apache-2.0 | https://github.com/dtolnay/semver |
| `serde` | 1.0.228 | MIT OR Apache-2.0 | https://github.com/serde-rs/serde |
| `serde-big-array` | 0.5.1 | MIT OR Apache-2.0 | https://github.com/est31/serde-big-array |
| `serde_core` | 1.0.228 | MIT OR Apache-2.0 | https://github.com/serde-rs/serde |
| `serde_derive` | 1.0.228 | MIT OR Apache-2.0 | https://github.com/serde-rs/serde |
| `serde_derive_internals` | 0.29.1 | MIT OR Apache-2.0 | https://github.com/serde-rs/serde |
| `serde_json` | 1.0.150 | MIT OR Apache-2.0 | https://github.com/serde-rs/json |
| `serde_path_to_error` | 0.1.20 | MIT OR Apache-2.0 | https://github.com/dtolnay/path-to-error |
| `serde_spanned` | 0.6.9 | MIT OR Apache-2.0 | https://github.com/toml-rs/toml |
| `serde_spanned` | 1.1.1 | MIT OR Apache-2.0 | https://github.com/toml-rs/toml |
| `serde_urlencoded` | 0.7.1 | MIT/Apache-2.0 | https://github.com/nox/serde_urlencoded |
| `serde_with` | 3.20.0 | MIT OR Apache-2.0 | https://github.com/jonasbb/serde_with/ |
| `serde_with_macros` | 3.20.0 | MIT OR Apache-2.0 | https://github.com/jonasbb/serde_with/ |
| `sha1` | 0.10.6 | MIT OR Apache-2.0 | https://github.com/RustCrypto/hashes |
| `sha1` | 0.11.0 | MIT OR Apache-2.0 | https://github.com/RustCrypto/hashes |
| `sha1_smol` | 1.0.1 | BSD-3-Clause | https://github.com/mitsuhiko/sha1-smol |
| `sha2` | 0.10.9 | MIT OR Apache-2.0 | https://github.com/RustCrypto/hashes |
| `sha2` | 0.11.0 | MIT OR Apache-2.0 | https://github.com/RustCrypto/hashes |
| `sharded-slab` | 0.1.7 | MIT | https://github.com/hawkw/sharded-slab |
| `shlex` | 2.0.1 | MIT OR Apache-2.0 | https://github.com/comex/rust-shlex |
| `signal-hook-registry` | 1.4.8 | MIT OR Apache-2.0 | https://github.com/vorner/signal-hook |
| `signature` | 2.2.0 | Apache-2.0 OR MIT | https://github.com/RustCrypto/traits/tree/master/signature |
| `simd_cesu8` | 1.1.1 | Apache-2.0 OR MIT | https://github.com/seancroach/simd_cesu8 |
| `simdutf8` | 0.1.5 | MIT OR Apache-2.0 | https://github.com/rusticstuff/simdutf8 |
| `simple_asn1` | 0.6.4 | ISC | https://github.com/acw/simple_asn1 |
| `sketches-ddsketch` | 0.3.1 | Apache-2.0 | https://github.com/mheffner/rust-sketches-ddsketch |
| `slab` | 0.4.12 | MIT | https://github.com/tokio-rs/slab |
| `smallvec` | 1.15.1 | MIT OR Apache-2.0 | https://github.com/servo/rust-smallvec |
| `socket2` | 0.6.4 | MIT OR Apache-2.0 | https://github.com/rust-lang/socket2 |
| `spin` | 0.9.8 | MIT | https://github.com/mvdnes/spin-rs.git |
| `sqlx` | 0.9.0 | MIT OR Apache-2.0 | https://github.com/launchbadge/sqlx |
| `sqlx-core` | 0.9.0 | MIT OR Apache-2.0 | https://github.com/launchbadge/sqlx |
| `sqlx-macros` | 0.9.0 | MIT OR Apache-2.0 | https://github.com/launchbadge/sqlx |
| `sqlx-macros-core` | 0.9.0 | MIT OR Apache-2.0 | https://github.com/launchbadge/sqlx |
| `sqlx-mysql` | 0.9.0 | MIT OR Apache-2.0 | https://github.com/launchbadge/sqlx |
| `sqlx-postgres` | 0.9.0 | MIT OR Apache-2.0 | https://github.com/launchbadge/sqlx |
| `sqlx-sqlite` | 0.9.0 | MIT OR Apache-2.0 | https://github.com/launchbadge/sqlx |
| `sse-stream` | 0.2.3 | MIT/Apache-2.0 | https://github.com/4t145/sse-stream/ |
| `stable_deref_trait` | 1.2.1 | MIT OR Apache-2.0 | https://github.com/storyyeller/stable_deref_trait |
| `stringprep` | 0.1.5 | MIT/Apache-2.0 | https://github.com/sfackler/rust-stringprep |
| `strsim` | 0.10.0 | MIT | https://github.com/dguo/strsim-rs |
| `strsim` | 0.11.1 | MIT | https://github.com/rapidfuzz/strsim-rs |
| `strum` | 0.28.0 | MIT | https://github.com/Peternator7/strum |
| `strum_macros` | 0.28.0 | MIT | https://github.com/Peternator7/strum |
| `subtle` | 2.6.1 | BSD-3-Clause | https://github.com/dalek-cryptography/subtle |
| `syn` | 1.0.109 | MIT OR Apache-2.0 | https://github.com/dtolnay/syn |
| `syn` | 2.0.117 | MIT OR Apache-2.0 | https://github.com/dtolnay/syn |
| `sync_wrapper` | 1.0.2 | Apache-2.0 | https://github.com/Actyx/sync_wrapper |
| `synstructure` | 0.13.2 | MIT | https://github.com/mystor/synstructure |
| `system-configuration` | 0.7.0 | MIT OR Apache-2.0 | https://github.com/mullvad/system-configuration-rs |
| `system-configuration-sys` | 0.6.0 | MIT OR Apache-2.0 | https://github.com/mullvad/system-configuration-rs |
| `tagptr` | 0.2.0 | MIT/Apache-2.0 | https://github.com/oliver-giersch/tagptr.git |
| `tap` | 1.0.1 | MIT | https://github.com/myrrlyn/tap |
| `tempfile` | 3.27.0 | MIT OR Apache-2.0 | https://github.com/Stebalien/tempfile |
| `tensorzero` | 2026.5.2 | Apache-2.0 | — |
| `tensorzero-auth` | 2026.5.2 | Apache-2.0 | — |
| `tensorzero-config-paths` | 2026.5.2 | Apache-2.0 | — |
| `tensorzero-core` | 2026.5.2 | Apache-2.0 | — |
| `tensorzero-derive` | 0.0.0 | Apache-2.0 | — |
| `tensorzero-error` | 2026.5.2 | Apache-2.0 | — |
| `tensorzero-http` | 2026.5.2 | Apache-2.0 | — |
| `tensorzero-inference-types` | 2026.5.2 | Apache-2.0 | — |
| `tensorzero-optimizers` | 2026.5.2 | Apache-2.0 | — |
| `tensorzero-otel` | 2026.5.2 | Apache-2.0 | — |
| `tensorzero-overhead` | 2026.5.2 | Apache-2.0 | — |
| `tensorzero-stored-config` | 2026.5.2 | Apache-2.0 | — |
| `tensorzero-types` | 2026.5.2 | Apache-2.0 | — |
| `tensorzero-types-providers` | 2026.5.2 | Apache-2.0 | — |
| `termcolor` | 1.4.1 | Unlicense OR MIT | https://github.com/BurntSushi/termcolor |
| `thiserror` | 1.0.69 | MIT OR Apache-2.0 | https://github.com/dtolnay/thiserror |
| `thiserror` | 2.0.18 | MIT OR Apache-2.0 | https://github.com/dtolnay/thiserror |
| `thiserror-impl` | 1.0.69 | MIT OR Apache-2.0 | https://github.com/dtolnay/thiserror |
| `thiserror-impl` | 2.0.18 | MIT OR Apache-2.0 | https://github.com/dtolnay/thiserror |
| `thread_local` | 1.1.9 | MIT OR Apache-2.0 | https://github.com/Amanieu/thread_local-rs |
| `time` | 0.3.47 | MIT OR Apache-2.0 | https://github.com/time-rs/time |
| `time-core` | 0.1.8 | MIT OR Apache-2.0 | https://github.com/time-rs/time |
| `time-macros` | 0.2.27 | MIT OR Apache-2.0 | https://github.com/time-rs/time |
| `tinystr` | 0.8.3 | Unicode-3.0 | https://github.com/unicode-org/icu4x |
| `tinyvec` | 1.11.0 | Zlib OR Apache-2.0 OR MIT | https://github.com/Lokathor/tinyvec |
| `tinyvec_macros` | 0.1.1 | MIT OR Apache-2.0 OR Zlib | https://github.com/Soveu/tinyvec_macros |
| `tokio` | 1.52.3 | MIT | https://github.com/tokio-rs/tokio |
| `tokio-macros` | 2.7.0 | MIT | https://github.com/tokio-rs/tokio |
| `tokio-rustls` | 0.26.4 | MIT OR Apache-2.0 | https://github.com/rustls/tokio-rustls |
| `tokio-stream` | 0.1.18 | MIT | https://github.com/tokio-rs/tokio |
| `tokio-util` | 0.7.18 | MIT | https://github.com/tokio-rs/tokio |
| `toml` | 0.8.23 | MIT OR Apache-2.0 | https://github.com/toml-rs/toml |
| `toml` | 1.1.2+spec-1.1.0 | MIT OR Apache-2.0 | https://github.com/toml-rs/toml |
| `toml_datetime` | 0.6.11 | MIT OR Apache-2.0 | https://github.com/toml-rs/toml |
| `toml_datetime` | 1.1.1+spec-1.1.0 | MIT OR Apache-2.0 | https://github.com/toml-rs/toml |
| `toml_edit` | 0.22.27 | MIT OR Apache-2.0 | https://github.com/toml-rs/toml |
| `toml_edit` | 0.25.12+spec-1.1.0 | MIT OR Apache-2.0 | https://github.com/toml-rs/toml |
| `toml_parser` | 1.1.2+spec-1.1.0 | MIT OR Apache-2.0 | https://github.com/toml-rs/toml |
| `toml_write` | 0.1.2 | MIT OR Apache-2.0 | https://github.com/toml-rs/toml |
| `toml_writer` | 1.1.1+spec-1.1.0 | MIT OR Apache-2.0 | https://github.com/toml-rs/toml |
| `tonic` | 0.14.6 | MIT | https://github.com/hyperium/tonic |
| `tonic-prost` | 0.14.6 | MIT | https://github.com/hyperium/tonic |
| `tonic-types` | 0.14.6 | MIT | https://github.com/hyperium/tonic |
| `tower` | 0.5.3 | MIT | https://github.com/tower-rs/tower |
| `tower-http` | 0.6.11 | MIT | https://github.com/tower-rs/tower-http |
| `tower-layer` | 0.3.3 | MIT | https://github.com/tower-rs/tower |
| `tower-service` | 0.3.3 | MIT | https://github.com/tower-rs/tower |
| `tracing` | 0.1.44 | MIT | https://github.com/tokio-rs/tracing |
| `tracing-attributes` | 0.1.31 | MIT | https://github.com/tokio-rs/tracing |
| `tracing-core` | 0.1.36 | MIT | https://github.com/tokio-rs/tracing |
| `tracing-futures` | 0.2.5 | MIT | https://github.com/tokio-rs/tracing |
| `tracing-log` | 0.2.0 | MIT | https://github.com/tokio-rs/tracing |
| `tracing-opentelemetry` | 0.33.0 | MIT | https://github.com/tokio-rs/tracing-opentelemetry |
| `tracing-opentelemetry-instrumentation-sdk` | 0.38.0 | CC0-1.0 | https://github.com/davidB/tracing-opentelemetry-instrumentation-sdk |
| `tracing-serde` | 0.2.0 | MIT | https://github.com/tokio-rs/tracing |
| `tracing-subscriber` | 0.3.23 | MIT | https://github.com/tokio-rs/tracing |
| `try-lock` | 0.2.5 | MIT | https://github.com/seanmonstar/try-lock |
| `ts-rs` | 12.0.1 | MIT | https://github.com/Aleph-Alpha/ts-rs |
| `ts-rs-macros` | 12.0.1 | MIT | https://github.com/Aleph-Alpha/ts-rs |
| `typenum` | 1.20.1 | MIT OR Apache-2.0 | https://github.com/paholg/typenum |
| `unicase` | 2.9.0 | MIT OR Apache-2.0 | https://github.com/seanmonstar/unicase |
| `unicode-bidi` | 0.3.18 | MIT OR Apache-2.0 | https://github.com/servo/unicode-bidi |
| `unicode-general-category` | 1.1.0 | Apache-2.0 | https://github.com/yeslogic/unicode-general-category |
| `unicode-ident` | 1.0.24 | (MIT OR Apache-2.0) AND Unicode-3.0 | https://github.com/dtolnay/unicode-ident |
| `unicode-normalization` | 0.1.25 | MIT OR Apache-2.0 | https://github.com/unicode-rs/unicode-normalization |
| `unicode-properties` | 0.1.4 | MIT/Apache-2.0 | https://github.com/unicode-rs/unicode-properties |
| `unicode-width` | 0.2.2 | MIT OR Apache-2.0 | https://github.com/unicode-rs/unicode-width |
| `unicode-xid` | 0.2.6 | MIT OR Apache-2.0 | https://github.com/unicode-rs/unicode-xid |
| `unit-prefix` | 0.5.2 | MIT | https://codeberg.org/commons-rs/unit-prefix |
| `untrusted` | 0.7.1 | ISC | https://github.com/briansmith/untrusted |
| `untrusted` | 0.9.0 | ISC | https://github.com/briansmith/untrusted |
| `url` | 2.5.8 | MIT OR Apache-2.0 | https://github.com/servo/rust-url |
| `urlencoding` | 2.1.3 | MIT | https://github.com/kornelski/rust_urlencoding |
| `utf8_iter` | 1.0.4 | Apache-2.0 OR MIT | https://github.com/hsivonen/utf8_iter |
| `utf8parse` | 0.2.2 | Apache-2.0 OR MIT | https://github.com/alacritty/vte |
| `uuid` | 1.23.2 | Apache-2.0 OR MIT | https://github.com/uuid-rs/uuid |
| `uuid-simd` | 0.8.0 | MIT | https://github.com/Nugine/simd |
| `valuable` | 0.1.1 | MIT | https://github.com/tokio-rs/valuable |
| `vcpkg` | 0.2.15 | MIT/Apache-2.0 | https://github.com/mcgoo/vcpkg-rs |
| `version_check` | 0.9.5 | MIT/Apache-2.0 | https://github.com/SergioBenitez/version_check |
| `vsimd` | 0.8.0 | MIT | https://github.com/Nugine/simd |
| `walkdir` | 2.5.0 | Unlicense/MIT | https://github.com/BurntSushi/walkdir |
| `want` | 0.3.1 | MIT | https://github.com/seanmonstar/want |
| `wasi` | 0.11.1+wasi-snapshot-preview1 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | https://github.com/bytecodealliance/wasi |
| `wasip2` | 1.0.3+wasi-0.2.9 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | https://github.com/bytecodealliance/wasi-rs |
| `wasip3` | 0.4.0+wasi-0.3.0-rc-2026-01-06 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | https://github.com/bytecodealliance/wasi-rs |
| `wasm-bindgen` | 0.2.122 | MIT OR Apache-2.0 | https://github.com/wasm-bindgen/wasm-bindgen |
| `wasm-bindgen-futures` | 0.4.72 | MIT OR Apache-2.0 | https://github.com/wasm-bindgen/wasm-bindgen/tree/master/crates/futures |
| `wasm-bindgen-macro` | 0.2.122 | MIT OR Apache-2.0 | https://github.com/wasm-bindgen/wasm-bindgen/tree/master/crates/macro |
| `wasm-bindgen-macro-support` | 0.2.122 | MIT OR Apache-2.0 | https://github.com/wasm-bindgen/wasm-bindgen/tree/master/crates/macro-support |
| `wasm-bindgen-shared` | 0.2.122 | MIT OR Apache-2.0 | https://github.com/wasm-bindgen/wasm-bindgen/tree/master/crates/shared |
| `wasm-encoder` | 0.244.0 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | https://github.com/bytecodealliance/wasm-tools/tree/main/crates/wasm-encoder |
| `wasm-metadata` | 0.244.0 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | https://github.com/bytecodealliance/wasm-tools/tree/main/crates/wasm-metadata |
| `wasm-streams` | 0.4.2 | MIT OR Apache-2.0 | https://github.com/MattiasBuelens/wasm-streams/ |
| `wasm-streams` | 0.5.0 | MIT OR Apache-2.0 | https://github.com/MattiasBuelens/wasm-streams/ |
| `wasmparser` | 0.244.0 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | https://github.com/bytecodealliance/wasm-tools/tree/main/crates/wasmparser |
| `web-sys` | 0.3.99 | MIT OR Apache-2.0 | https://github.com/wasm-bindgen/wasm-bindgen/tree/master/crates/web-sys |
| `web-time` | 0.2.4 | MIT OR Apache-2.0 | https://github.com/daxpedda/web-time |
| `web-time` | 1.1.0 | MIT OR Apache-2.0 | https://github.com/daxpedda/web-time |
| `webpki-root-certs` | 1.0.7 | CDLA-Permissive-2.0 | https://github.com/rustls/webpki-roots |
| `webpki-roots` | 1.0.7 | CDLA-Permissive-2.0 | https://github.com/rustls/webpki-roots |
| `whoami` | 2.1.2 | Apache-2.0 OR BSL-1.0 OR MIT | https://github.com/ardaku/whoami |
| `winapi` | 0.3.9 | MIT/Apache-2.0 | https://github.com/retep998/winapi-rs |
| `winapi-i686-pc-windows-gnu` | 0.4.0 | MIT/Apache-2.0 | https://github.com/retep998/winapi-rs |
| `winapi-util` | 0.1.11 | Unlicense OR MIT | https://github.com/BurntSushi/winapi-util |
| `winapi-x86_64-pc-windows-gnu` | 0.4.0 | MIT/Apache-2.0 | https://github.com/retep998/winapi-rs |
| `windows-core` | 0.62.2 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| `windows-implement` | 0.60.2 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| `windows-interface` | 0.59.3 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| `windows-link` | 0.2.1 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| `windows-registry` | 0.6.1 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| `windows-result` | 0.4.1 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| `windows-strings` | 0.5.1 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| `windows-sys` | 0.52.0 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| `windows-sys` | 0.60.2 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| `windows-sys` | 0.61.2 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| `windows-targets` | 0.52.6 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| `windows-targets` | 0.53.5 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| `windows_aarch64_gnullvm` | 0.52.6 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| `windows_aarch64_gnullvm` | 0.53.1 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| `windows_aarch64_msvc` | 0.52.6 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| `windows_aarch64_msvc` | 0.53.1 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| `windows_i686_gnu` | 0.52.6 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| `windows_i686_gnu` | 0.53.1 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| `windows_i686_gnullvm` | 0.52.6 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| `windows_i686_gnullvm` | 0.53.1 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| `windows_i686_msvc` | 0.52.6 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| `windows_i686_msvc` | 0.53.1 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| `windows_x86_64_gnu` | 0.52.6 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| `windows_x86_64_gnu` | 0.53.1 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| `windows_x86_64_gnullvm` | 0.52.6 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| `windows_x86_64_gnullvm` | 0.53.1 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| `windows_x86_64_msvc` | 0.52.6 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| `windows_x86_64_msvc` | 0.53.1 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| `winnow` | 0.7.15 | MIT | https://github.com/winnow-rs/winnow |
| `winnow` | 1.0.3 | MIT | https://github.com/winnow-rs/winnow |
| `wiremock` | 0.6.5 | MIT/Apache-2.0 | https://github.com/LukeMathWalker/wiremock-rs |
| `wit-bindgen` | 0.51.0 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | https://github.com/bytecodealliance/wit-bindgen |
| `wit-bindgen` | 0.57.1 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | https://github.com/bytecodealliance/wit-bindgen |
| `wit-bindgen-core` | 0.51.0 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | https://github.com/bytecodealliance/wit-bindgen |
| `wit-bindgen-rust` | 0.51.0 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | https://github.com/bytecodealliance/wit-bindgen |
| `wit-bindgen-rust-macro` | 0.51.0 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | https://github.com/bytecodealliance/wit-bindgen |
| `wit-component` | 0.244.0 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | https://github.com/bytecodealliance/wasm-tools/tree/main/crates/wit-component |
| `wit-parser` | 0.244.0 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | https://github.com/bytecodealliance/wasm-tools/tree/main/crates/wit-parser |
| `writeable` | 0.6.3 | Unicode-3.0 | https://github.com/unicode-org/icu4x |
| `wyz` | 0.5.1 | MIT | https://github.com/myrrlyn/wyz |
| `xmlparser` | 0.13.6 | MIT/Apache-2.0 | https://github.com/RazrFalcon/xmlparser |
| `xxhash-rust` | 0.8.15 | BSL-1.0 | https://github.com/DoumanAsh/xxhash-rust |
| `yoke` | 0.8.2 | Unicode-3.0 | https://github.com/unicode-org/icu4x |
| `yoke-derive` | 0.8.2 | Unicode-3.0 | https://github.com/unicode-org/icu4x |
| `zerocopy` | 0.8.50 | BSD-2-Clause OR Apache-2.0 OR MIT | https://github.com/google/zerocopy |
| `zerocopy-derive` | 0.8.50 | BSD-2-Clause OR Apache-2.0 OR MIT | https://github.com/google/zerocopy |
| `zerofrom` | 0.1.8 | Unicode-3.0 | https://github.com/unicode-org/icu4x |
| `zerofrom-derive` | 0.1.7 | Unicode-3.0 | https://github.com/unicode-org/icu4x |
| `zeroize` | 1.8.2 | Apache-2.0 OR MIT | https://github.com/RustCrypto/utils |
| `zeroize_derive` | 1.4.3 | Apache-2.0 OR MIT | https://github.com/RustCrypto/utils/tree/master/zeroize/derive |
| `zerotrie` | 0.2.4 | Unicode-3.0 | https://github.com/unicode-org/icu4x |
| `zerovec` | 0.11.6 | Unicode-3.0 | https://github.com/unicode-org/icu4x |
| `zerovec-derive` | 0.11.3 | Unicode-3.0 | https://github.com/unicode-org/icu4x |
| `zmij` | 1.0.21 | MIT | https://github.com/dtolnay/zmij |
