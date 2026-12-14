use axum::Extension;
use axum::body::{Body, to_bytes};
use axum::extract::{Path, Query, State};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::app::build_router;
use crate::state::AppState;

use super::parse_live_models;

// ───── Claude Desktop 3p 别名白名单校验（防 TOML 键注入）─────

#[test]
fn validate_3p_alias_accepts_normal_model_names() {
    for ok in [
        "claude-opus-4-8",
        "claude-fable-5",
        "claude.sonnet_4",
        "Model-1",
    ] {
        assert!(super::validate_3p_alias(ok).is_ok(), "应接受 {ok}");
    }
}

#[test]
fn validate_3p_alias_rejects_empty_and_toml_breaking_chars() {
    // 空、引号、反斜杠、换行、`#`（TOML 注释 / 内部 #anthropic 后缀）、`/`、空格等一律拒。
    for bad in [
        "",
        "a\"b",
        "a\\b",
        "a\nb",
        "a#anthropic",
        "a/b",
        "a b",
        "[x]",
    ] {
        let err = super::validate_3p_alias(bad);
        assert!(err.is_err(), "应拒绝 {bad:?}");
        assert_eq!(err.unwrap_err().status, StatusCode::BAD_REQUEST);
    }
}

/// `generate_3p_toml_fragment` 的 `#anthropic` 变体必须从源配置读真实 slot 名，
/// 不得从 provider 名（如 "mimo-anthropic"）推导——否则生成 "mimo-anthropic_api_key"
/// 而非正确的 "mimo_api_key"，导致运行时 502（已复现 2026-06-27）。
#[test]
fn generate_3p_fragment_anthropic_key_reads_from_source_not_provider_name() {
    let doc: toml::Value = toml::from_str(
        r#"
[models."mimo-v2.5-pro"]
routing = ["mimo", "mimo-anthropic"]

[models."mimo-v2.5-pro".providers.mimo]
type = "openai"
model_name = "mimo-v2.5-pro"
api_base = "https://token-plan-sgp.xiaomimimo.com/v1/"
api_key_location = { default = "dynamic::mimo_api_key", fallback = "env::MIMO_API_KEY" }

[models."mimo-v2.5-pro".providers.mimo-anthropic]
type = "anthropic"
model_name = "mimo-v2.5-pro"
api_base = "https://token-plan-sgp.xiaomimimo.com/anthropic/v1/"
api_key_location = { default = "dynamic::mimo_api_key", fallback = "env::mimo_api_key" }
"#,
    )
    .unwrap();

    let mapping = super::ClaudeDesktop3pMapping {
        alias: "claude-sonnet-4-6".to_string(),
        display_name: "Claude Sonnet Mimo".to_string(),
        target_alias: "mimo-v2.5-pro".to_string(),
        context_1m: false,
    };

    let frag = super::generate_3p_toml_fragment(&doc, &mapping).expect("应生成片段");

    // 关键断言：#anthropic 变体的 dynamic:: slot 必须是 "mimo_api_key"，
    // 绝不能是从 provider 名推导出的 "mimo-anthropic_api_key"。
    assert!(
        frag.contains("dynamic::mimo_api_key"),
        "#anthropic 变体应含正确 slot: {frag}"
    );
    assert!(
        !frag.contains("dynamic::mimo-anthropic_api_key"),
        "#anthropic 变体不得含错误推导 slot: {frag}"
    );
}

// ───── L2a：genmedia 配置 toml 外科改写（set_genmedia_config_in_toml 纯函数）─────

#[test]
fn builtin_genmedia_models_have_pricing_and_modalities_metadata() {
    let resolver = fflocore_discovery::Resolver::from_builtin().expect("内置模型库应能装配");
    let models = crate::state::GenMediaModelSets::default();
    for (provider, model_ids) in [
        ("gemini", models.image),
        ("sensenova", models.sensenova_image),
        ("seedance", models.seedance),
        ("veo", models.veo),
        ("mimo", models.audio),
    ] {
        let metadata = super::genmedia_model_metadata(provider, &model_ids, &resolver);
        assert!(!metadata.is_empty(), "{provider} 应至少有一个模型");
        for model in metadata {
            assert!(
                model.ready,
                "{provider}/{} 元数据不完整: {:?}",
                model.model, model.missing
            );
        }
    }
}

#[test]
fn builtin_sensenova_u15_lite_has_genmedia_metadata() {
    let resolver = fflocore_discovery::Resolver::from_builtin().expect("内置模型库应能装配");
    let metadata = super::genmedia_model_metadata(
        "sensenova",
        &["sensenova-u1.5-lite".to_string()],
        &resolver,
    );
    assert_eq!(metadata.len(), 1);
    assert!(
        metadata[0].ready,
        "U1.5 Lite 元数据不完整: {:?}",
        metadata[0].missing
    );
    assert_eq!(metadata[0].context_window, Some(262_144));
    assert_eq!(metadata[0].modalities_out, vec!["image"]);
}

#[test]
fn genmedia_metadata_validation_rejects_unknown_model_before_write() {
    let resolver = fflocore_discovery::Resolver::from_builtin().expect("内置模型库应能装配");
    let err = super::validate_genmedia_models("mimo", &["mimo-future-tts".to_string()], &resolver)
        .expect_err("未登记模型不应绕过元数据预检");
    assert_eq!(err.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(err.code, "genmedia_metadata_incomplete");
    assert!(err.message.contains("mimo-future-tts"));
    let details = err.details.expect("应返回机器可读缺口");
    assert_eq!(
        details["official_source_url"],
        "https://platform.xiaomimimo.com/docs/zh-CN/integration/roocode"
    );
    assert_eq!(details["models"][0]["missing"][0], "pricing");
}

#[test]
fn genmedia_metadata_rejects_non_official_price_source() {
    let overrides = fflocore_discovery::Overrides::from_toml_str(
        r#"
[[override]]
provider_id = ""
model_id = "mimo-seeded"
context_window = 8192
modalities_in = ["text"]
modalities_out = ["audio"]
[override.pricing]
currency = "cny"
provenance = "seed_models_dev"
output_per_character = 0.0001
as_of = "2026-09-03"
source_url = "https://models.dev"
"#,
    )
    .expect("覆盖应能解析");
    let resolver = fflocore_discovery::Resolver::from_builtin()
        .expect("内置模型库应能装配")
        .with_overrides(overrides);
    let metadata = super::genmedia_model_metadata("mimo", &["mimo-seeded".to_string()], &resolver);
    assert!(!metadata[0].ready);
    assert!(!metadata[0].pricing_ready);
    assert_eq!(metadata[0].missing, vec!["pricing_source"]);
}

#[test]
fn genmedia_config_toml_creates_table_and_sets_fields() {
    // 空文档 → 创建 [gemini] 表设 api_key + base_url。
    let out = super::set_genmedia_config_in_toml(
        "",
        "gemini",
        Some("sk-new"),
        Some("https://x.test/v1"),
        None,
    )
    .unwrap();
    assert!(out.contains("[gemini]"), "应创建 [gemini] 表: {out}");
    assert!(out.contains("sk-new"));
    assert!(out.contains("https://x.test/v1"));
}

#[test]
fn genmedia_config_toml_updates_and_preserves_other_tables() {
    let original = "[gemini]\napi_key = \"old\"\n\n[seedance]\napi_key = \"keep-ark\"\n";
    // 只改 gemini.api_key（base_url None 不动），seedance 表须保留。
    let out =
        super::set_genmedia_config_in_toml(original, "gemini", Some("new-gemini"), None, None)
            .unwrap();
    assert!(out.contains("new-gemini"));
    assert!(!out.contains("\"old\""), "旧值应被替换: {out}");
    assert!(out.contains("keep-ark"), "其他家表应保留: {out}");
}

#[test]
fn genmedia_config_toml_empty_string_clears_field() {
    let original = "[veo]\napi_key = \"sk-veo\"\nbase_url = \"https://veo.test\"\n";
    // base_url = Some("") → 删该键（回退默认）；api_key None → 不动。
    let out = super::set_genmedia_config_in_toml(original, "veo", None, Some(""), None).unwrap();
    assert!(out.contains("sk-veo"), "未动的 api_key 应保留");
    assert!(!out.contains("base_url"), "base_url 应被清除: {out}");
}

#[test]
fn genmedia_config_toml_none_leaves_untouched() {
    let original = "[mimo]\napi_key = \"sk-mimo\"\n";
    let out = super::set_genmedia_config_in_toml(original, "mimo", None, None, None).unwrap();
    assert!(out.contains("sk-mimo"), "全 None 应原样保留");
}

#[test]
fn genmedia_config_toml_rejects_malformed() {
    assert!(
        super::set_genmedia_config_in_toml("this = = bad toml", "gemini", Some("x"), None, None)
            .is_err(),
        "畸形 TOML 应 Err（拒绝改动，handler 502）"
    );
}

/// 审计 run-1 回归（genmedia-write-parse-error-echo）：genmedia 文件含明文 `api_key`，toml_edit
/// `TomlError` 的 Display 会把出错行源码贴进错误、经 AdminError 进 502 body——解析错误必须只出
/// 行:列 + 通用类别，绝不回显源行（与读路径 redact_toml_error 同口径）。
#[test]
fn genmedia_config_toml_parse_error_is_redacted() {
    // 手改坏 api_key 行（未闭合字符串）：错误 span 落在含密钥的那一行。
    let original = "[gemini]\napi_key = \"sk-live-secret-value\n";
    let err = super::set_genmedia_config_in_toml(original, "gemini", Some("x"), None, None)
        .expect_err("畸形 TOML 应 Err");
    assert!(
        !err.contains("sk-live-secret-value"),
        "错误信息不得回显 api_key 源行: {err}"
    );
    assert!(
        err.contains("已脱敏") && (err.contains("行") || err.contains("列")),
        "错误信息应为行:列 + 脱敏类别: {err}"
    );
}

// ───── L2b：genmedia 模型白名单 toml 数组外科改写（apply_genmedia_toml_models）─────

#[test]
fn genmedia_config_toml_sets_models_array() {
    // 空文档 → 创建 [seedance] 表设 models 数组（L2b）。
    let models = vec!["doubao-a".to_string(), "doubao-b".to_string()];
    let out =
        super::set_genmedia_config_in_toml("", "seedance", None, None, Some(models.as_slice()))
            .unwrap();
    assert!(out.contains("[seedance]"), "应创建表: {out}");
    assert!(out.contains("models"), "应写 models 键: {out}");
    assert!(
        out.contains("doubao-a") && out.contains("doubao-b"),
        "两模型都在: {out}"
    );
}

#[test]
fn genmedia_config_toml_empty_models_clears() {
    let original = "[veo]\nmodels = [\"veo-old\"]\napi_key = \"sk-veo\"\n";
    // Some(空) → 删 models 键（回退编译期默认 const）；api_key 不动。
    let empty: Vec<String> = vec![];
    let out =
        super::set_genmedia_config_in_toml(original, "veo", None, None, Some(empty.as_slice()))
            .unwrap();
    assert!(!out.contains("models"), "空数组应清除 models: {out}");
    assert!(out.contains("sk-veo"), "未动的 api_key 应保留: {out}");
}

#[test]
fn genmedia_config_toml_models_cleaned_dedup() {
    // 清洗 = trim + 去空串 + 去重保序。
    let models = vec![
        "  m-a ".to_string(),
        "".to_string(),
        "m-b".to_string(),
        "m-a".to_string(),
    ];
    let out = super::set_genmedia_config_in_toml("", "gemini", None, None, Some(models.as_slice()))
        .unwrap();
    assert_eq!(out.matches("\"m-a\"").count(), 1, "m-a 去重后仅一次: {out}");
    assert!(out.contains("\"m-b\""), "m-b 应在: {out}");
    assert!(!out.contains("\"\""), "空串应被剔除: {out}");
}

#[test]
fn genmedia_config_toml_models_none_untouched() {
    let original = "[seedance]\nmodels = [\"keep-1\", \"keep-2\"]\n";
    // models None → 已有 models 数组原样保留。
    let out = super::set_genmedia_config_in_toml(original, "seedance", None, None, None).unwrap();
    assert!(
        out.contains("keep-1") && out.contains("keep-2"),
        "None 应保留原 models: {out}"
    );
}

// ───── L2a P2-1：审计保真——改前/改后 TOML 真值比对 vs「请求含字段」（#203 遗留）─────

#[test]
fn genmedia_config_change_detects_only_real_changes() {
    // 前端编辑表单恒发 base_url（值未变），只改了 api_key：base_url_changed 须为 false（修复前用
    // `req.base_url.is_some()` 会误记 true）。models 字段两侧都没有 → 未变。
    let original = "[gemini]\napi_key = \"old\"\nbase_url = \"https://x.test/v1\"\n";
    let updated = "[gemini]\napi_key = \"new\"\nbase_url = \"https://x.test/v1\"\n";
    let c = super::genmedia_config_field_changes(original, updated, "gemini");
    assert!(c.key_changed, "api_key 改了");
    assert!(!c.base_url_changed, "base_url 值没变 → 不应记为 changed");
    assert!(!c.models_changed, "models 两侧都缺 → 未变");
}

#[test]
fn genmedia_config_change_noop_write_reports_nothing() {
    // 幂等写（设为同值）：实际无变化 → 三标志全 false。
    let same = "[seedance]\napi_key = \"k\"\nbase_url = \"https://ark.test\"\nmodels = [\"a\"]\n";
    let c = super::genmedia_config_field_changes(same, same, "seedance");
    assert!(
        !c.key_changed && !c.base_url_changed && !c.models_changed,
        "无差异写不应记任何 changed"
    );
}

#[test]
fn genmedia_config_change_clear_and_models_swap_detected() {
    // 清除 base_url（删键）+ 改 models 成员；api_key 保持 → 仅 base_url/models 记为 changed。
    let original = "[veo]\napi_key = \"k\"\nbase_url = \"https://veo.test\"\nmodels = [\"v1\"]\n";
    let updated = "[veo]\napi_key = \"k\"\nmodels = [\"v2\"]\n";
    let c = super::genmedia_config_field_changes(original, updated, "veo");
    assert!(!c.key_changed, "api_key 未动");
    assert!(c.base_url_changed, "base_url 被清除 = 变化");
    assert!(c.models_changed, "models 成员改了");
}

// ───── ADR 0015 Step 2b：签发者 → 可签发/吊销角色集（D-Owner 签发权=仅下级，纯函数）─────

#[test]
fn issuable_roles_platform_superadmin_includes_owner() {
    use crate::admin_auth::{AdminPrincipal, AdminRole};
    let allowed = super::issuable_roles(&AdminPrincipal::Platform {
        role: AdminRole::Superadmin,
    });
    // 平台超管可签 auditor/operator/owner（bootstrap 租户最高权）。
    assert_eq!(allowed, &["auditor", "operator", "owner"]);
    assert!(allowed.contains(&"owner"), "平台超管可签/吊 owner");
}

#[test]
fn issuable_roles_tenant_owner_subordinate_only() {
    use crate::admin_auth::{AdminPrincipal, AdminRole};
    use fflocore_types::OrgId;
    let allowed = super::issuable_roles(&AdminPrincipal::Tenant {
        role: AdminRole::Owner,
        org: OrgId("acme".into()),
        label: "boss".into(),
    });
    // 租户 Owner 仅可签/吊下级——**不含 owner**（防自我增生）。
    assert_eq!(allowed, &["auditor", "operator"]);
    assert!(!allowed.contains(&"owner"), "Owner 不可签/吊 owner");
}

#[test]
fn issuable_roles_other_principals_empty_failclosed() {
    use crate::admin_auth::{AdminPrincipal, AdminRole};
    use fflocore_types::OrgId;
    // 非超管平台角色 / 非 Owner 租户角色 → 空集（fail-closed；中间件能力门本已挡，此为纵深）。
    for p in [
        AdminPrincipal::Platform {
            role: AdminRole::Operator,
        },
        AdminPrincipal::Platform {
            role: AdminRole::Auditor,
        },
        AdminPrincipal::Tenant {
            role: AdminRole::Operator,
            org: OrgId("acme".into()),
            label: "ops".into(),
        },
        AdminPrincipal::Tenant {
            role: AdminRole::Auditor,
            org: OrgId("acme".into()),
            label: "aud".into(),
        },
    ] {
        assert!(
            super::issuable_roles(&p).is_empty(),
            "{p:?} 不应能签发任何角色"
        );
    }
}

/// BYOK 强制链覆盖闸（#517）：`byok_chain_slots_map` 只收整链 dynamic 可覆盖的模型——槽去重（同槽多
/// provider 只记一次）；裸字符串与 fallback map 两种 `api_key_location` 写法均认；链上任一 provider
/// env-only / 缺 `api_key_location`（走 TZ 类型默认 env）→ 整条不入（强制下 fail-closed 由缺键表达）。
#[test]
fn byok_chain_slots_map_admits_only_fully_dynamic_chains() {
    let doc: toml::Value = toml::from_str(
        r#"
            [models.chain]
            routing = ["a", "b"]
            [models.chain.providers.a]
            type = "openai"
            api_key_location = { default = "dynamic::alpha_api_key", fallback = "env::ALPHA" }
            [models.chain.providers.b]
            type = "openai"
            api_key_location = "dynamic::beta_api_key"
            [models.chain.providers.b2]
            type = "anthropic"
            api_key_location = { default = "dynamic::beta_api_key", fallback = "env::BETA" }
            # —— 链含 env-only provider → 整条不入 ——
            [models.envonly.providers.a]
            type = "openai"
            api_key_location = { default = "dynamic::alpha_api_key", fallback = "env::ALPHA" }
            [models.envonly.providers.legacy]
            type = "openai"
            api_key_location = "env::LEGACY_KEY"
            # —— 缺 api_key_location（走 TZ provider 类型默认 env）→ 不入 ——
            [models.bare.providers.only]
            type = "openai"
            # —— 槽名带尾随空白：TZ 按原文精确查键，闸须逐字记录（不得 trim 归一化）——
            [models.spacey.providers.a]
            type = "openai"
            api_key_location = "dynamic::alpha_api_key "
            "#,
    )
    .unwrap();
    let map = super::byok_chain_slots_map(&doc);
    let mut chain = map.get("chain").cloned().expect("整链 dynamic 应入表");
    chain.sort();
    assert_eq!(
        chain,
        ["alpha_api_key", "beta_api_key"],
        "槽须去重（b 与 b2 同槽只记一次）"
    );
    assert!(
        !map.contains_key("envonly"),
        "链含 env-only provider 须整条不入（强制下 fail-closed）"
    );
    assert!(
        !map.contains_key("bare"),
        "缺 api_key_location（TZ 类型默认 env）须不入"
    );
    assert_eq!(
        map.get("spacey").map(Vec::as_slice),
        Some(["alpha_api_key ".to_string()].as_slice()),
        "带空白槽名须逐字入表（codex P1：trim 会让 org 的 alpha_api_key 误判覆盖原文名，\
         内核查不到原文 → env 回落 fail-open；逐字后 org 永远存不进带空白的槽 → 403 fail-closed）"
    );
}

/// served_by 归因：单 provider 入 map（确定性）；**同厂多 key 轮转**（同 type+同显式 api_base）归
/// 代表 provider（routing 首个）；**异厂 failover**（type/api_base 不一致或缺 api_base）宁缺勿错不入；
/// 缺 providers 子表不入。原生变体名（`base#token`）同规则。
#[test]
fn single_provider_map_single_and_same_vendor_multikey() {
    let doc: toml::Value = toml::from_str(
        r#"
            [models."mimo-v2.5".providers.mimo]
            type = "openai"
            # —— 同厂双 key 轮转：同 type + 同显式 api_base → 归代表（routing 首个）——
            [models."mimo-v2.5-pro"]
            routing = ["mimo", "mimo2"]
            [models."mimo-v2.5-pro".providers.mimo]
            type = "openai"
            api_base = "https://token-plan-sgp.xiaomimimo.com/v1/"
            [models."mimo-v2.5-pro".providers.mimo2]
            type = "openai"
            api_base = "https://token-plan-sgp.xiaomimimo.com/v1/"
            [models."mimo-v2.5#anthropic".providers.mimo-anthropic]
            type = "anthropic"
            # —— 异厂 failover，无 api_base（各走 TZ 默认端点）→ 不可判定同厂 → 不归因 ——
            [models."deepseek-v4-flash".providers.sensenova]
            type = "openai"
            [models."deepseek-v4-flash".providers.nvidia]
            type = "openai"
            # —— 异厂 failover，api_base 不同 → 不归因 ——
            [models."mixed-base"]
            routing = ["a", "b"]
            [models."mixed-base".providers.a]
            type = "openai"
            api_base = "https://a.example.com/v1/"
            [models."mixed-base".providers.b]
            type = "openai"
            api_base = "https://b.example.com/v1/"
            [models."no-providers-table"]
            routing = ["x"]
            "#,
    )
    .unwrap();
    let map = super::single_provider_map(&doc);
    assert_eq!(
        map.get("mimo-v2.5").map(String::as_str),
        Some("mimo"),
        "单 provider 确定性归因"
    );
    assert_eq!(
        map.get("mimo-v2.5-pro").map(String::as_str),
        Some("mimo"),
        "同厂双 key（同 type+同 api_base）→ 归 routing 首个代表 provider"
    );
    assert_eq!(
        map.get("mimo-v2.5#anthropic").map(String::as_str),
        Some("mimo-anthropic"),
        "变体条目同规则入 map（基名归因查不到它，无害）"
    );
    assert_eq!(
        map.get("deepseek-v4-flash"),
        None,
        "异厂 failover 缺 api_base → 不可判定同厂 → 宁缺勿错不归因"
    );
    assert_eq!(
        map.get("mixed-base"),
        None,
        "异厂 failover（api_base 不同）→ 不归因"
    );
    assert_eq!(map.get("no-providers-table"), None, "缺 providers 子表不入");
}

/// 别名价格继承映射：虚拟别名（上游 model_name ≠ alias）入表指向主 provider 上游名；真实模型名
/// 直接路由（upstream == alias）不入表（无需回落）；主 provider = routing 首选命中/否则首个声明；
/// `base#token` 原生变体指向基名（变体按基名计价）。
#[test]
fn upstream_model_map_only_virtual_aliases() {
    let doc: toml::Value = toml::from_str(
            r#"
            # 虚拟别名：claude-sonnet-5 → 主 provider sensenova5 的上游 deepseek-v4-flash
            [models."claude-sonnet-5"]
            routing = ["sensenova5"]
            [models."claude-sonnet-5".providers.sensenova5]
            type = "openai"
            model_name = "deepseek-v4-flash"
            # 真实模型名直接路由：upstream == alias → 不入表
            [models."deepseek-v4-flash".providers.deepseek]
            type = "openai"
            model_name = "deepseek-v4-flash"
            # routing 首选决定主 provider：nvidia 命中 → 取 nvidia 的上游名（非首个声明的 sensenova）
            [models."claude-fable-5"]
            routing = ["nvidia", "sensenova"]
            [models."claude-fable-5".providers.sensenova]
            type = "openai"
            model_name = "sensenova-x"
            [models."claude-fable-5".providers.nvidia]
            type = "openai"
            model_name = "nvidia/nemotron-3-ultra"
            # 原生变体 → 基名（按基名计价）
            [models."deepseek-v4-flash#anthropic".providers.deepseek-anthropic]
            type = "anthropic"
            model_name = "deepseek-v4-flash"
            # 缺 model_name → 不入表（无从解析上游真名）
            [models."no-model-name".providers.p]
            type = "openai"
            "#,
        )
        .unwrap();
    let map = super::upstream_model_map(&doc);
    assert_eq!(
        map.get("claude-sonnet-5").map(String::as_str),
        Some("deepseek-v4-flash"),
        "虚拟别名 → 主 provider 上游真名"
    );
    assert_eq!(
        map.get("deepseek-v4-flash"),
        None,
        "upstream == alias（真实模型名直接路由）→ 不入表"
    );
    assert_eq!(
        map.get("claude-fable-5").map(String::as_str),
        Some("nvidia/nemotron-3-ultra"),
        "主 provider = routing 首选命中者（nvidia），非首个声明"
    );
    assert_eq!(
        map.get("deepseek-v4-flash#anthropic").map(String::as_str),
        Some("deepseek-v4-flash"),
        "原生变体指向基名（按基名计价）"
    );
    assert_eq!(map.get("no-model-name"), None, "缺 model_name → 不入表");
}

/// P2.3 cache_control scope：只收 `type="anthropic"` 的 provider；混协议 failover 链仅收
/// anthropic 成员；纯 openai 条目不入 map（→ 不注入、标 lossy）。
#[test]
fn anthropic_provider_map_filters_by_type() {
    let doc: toml::Value = toml::from_str(
        r#"
            [models."mimo-v2.5".providers.mimo]
            type = "openai"
            [models."mimo-v2.5#anthropic".providers.mimo-anthropic]
            type = "anthropic"
            [models."mixed-chain".providers.a-openai]
            type = "openai"
            [models."mixed-chain".providers.b-anthropic]
            type = "anthropic"
            [models."claude-sonnet-4-5".providers.anthropic]
            type = "anthropic"
            "#,
    )
    .unwrap();
    let map = super::anthropic_provider_map(&doc);
    assert_eq!(map.get("mimo-v2.5"), None, "纯 openai 条目不入");
    assert_eq!(
        map.get("mimo-v2.5#anthropic"),
        Some(&vec!["mimo-anthropic".to_string()]),
        "原生变体入 map"
    );
    assert_eq!(
        map.get("mixed-chain"),
        Some(&vec!["b-anthropic".to_string()]),
        "混协议链只收 anthropic 成员（TZ 端按 provider 过滤，failover 安全）"
    );
    assert_eq!(
        map.get("claude-sonnet-4-5"),
        Some(&vec!["anthropic".to_string()]),
        "官方 Anthropic 基名条目（无变体也可注入）"
    );
}

/// bearer 型 anthropic provider map：只收「anthropic 型 + api_base 命中 curated Bearer host 表 +
/// 声明 dynamic 凭证槽」三条件齐的 provider；官方 Anthropic / 非 bearer host / env-only 槽均不入。
#[test]
fn anthropic_bearer_provider_map_filters_host_and_slot() {
    let doc: toml::Value = toml::from_str(
        r#"
            [models."sensenova-6.7-flash-lite#anthropic".providers.sensenova-anthropic]
            type = "anthropic"
            api_base = "https://token.sensenova.cn/v1/"
            api_key_location = { default = "dynamic::sensenova_api_key", fallback = "env::sensenova_api_key" }
            [models."mimo-v2.5#anthropic".providers.mimo-anthropic]
            type = "anthropic"
            api_base = "https://token-plan-sgp.xiaomimimo.com/anthropic/v1/"
            api_key_location = { default = "dynamic::mimo_api_key", fallback = "env::mimo_api_key" }
            [models."claude-sonnet-4-5".providers.anthropic]
            type = "anthropic"
            [models."sensenova-env-only#anthropic".providers.sensenova-anthropic]
            type = "anthropic"
            api_base = "https://token.sensenova.cn/v1/"
            api_key_location = "env::SENSENOVA_API_KEY"
            [models."sensenova-chat".providers.sensenova]
            type = "openai"
            api_base = "https://token.sensenova.cn/v1/"
            api_key_location = { default = "dynamic::sensenova_api_key" }
            "#,
    )
    .unwrap();
    let map = super::anthropic_bearer_provider_map(&doc);
    assert_eq!(
        map.get("sensenova-6.7-flash-lite#anthropic"),
        Some(&vec![(
            "sensenova-anthropic".to_string(),
            "sensenova_api_key".to_string(),
            Some("sensenova_api_key".to_string())
        )]),
        "商汤 host + dynamic 槽 → 入表（provider 名, 槽, env fallback 名）"
    );
    assert_eq!(map.get("mimo-v2.5#anthropic"), None, "非 bearer host 不入");
    assert_eq!(
        map.get("claude-sonnet-4-5"),
        None,
        "官方 Anthropic（无 api_base）不入"
    );
    assert_eq!(
        map.get("sensenova-env-only#anthropic"),
        None,
        "env-only 槽不入（内核无凭证值可注）"
    );
    assert_eq!(
        map.get("sensenova-chat"),
        None,
        "openai 型不入（哪怕同 host）"
    );
}

#[test]
fn openai_provider_map_filters_by_type() {
    let doc: toml::Value = toml::from_str(
        r#"
            [models."mimo-v2.5".providers.mimo]
            type = "openai"
            [models."mimo-v2.5".providers.mimo2]
            type = "openai"
            [models."mimo-v2.5#anthropic".providers.mimo-anthropic]
            type = "anthropic"
            [models."mixed-chain".providers.a-openai]
            type = "openai"
            [models."mixed-chain".providers.b-anthropic]
            type = "anthropic"
            "#,
    )
    .unwrap();
    let map = super::openai_provider_map(&doc);
    // 国产 OpenAI 兼容 shim 多 key 全收（升序无要求，仅集合相等用 sorted 比对）。
    let mut mimo = map.get("mimo-v2.5").cloned().expect("openai 条目入 map");
    mimo.sort();
    assert_eq!(mimo, vec!["mimo".to_string(), "mimo2".to_string()]);
    assert_eq!(
        map.get("mimo-v2.5#anthropic"),
        None,
        "纯 anthropic 变体不入 openai map"
    );
    assert_eq!(
        map.get("mixed-chain"),
        Some(&vec!["a-openai".to_string()]),
        "混协议链只收 openai 成员（prompt_cache_key 不打到 anthropic 线格式上）"
    );
}

/// 自 P2b.5 起 `/admin/*` 有 bearer 门：测试 app 注入固定 token，各 admin 请求带它放行
///（本组测试验的是 admin handler 行为，鉴权门本身另见 `tests/admin_auth.rs`）。
const TEST_ADMIN_TOKEN: &str = "test-admin-token";

/// 注入 admin token 的测试 state（与 `with_kernel` 同义，额外配 admin token 以过门）。
fn authed_state(
    kernel: Option<std::sync::Arc<dyn fflocore_kernel::ReliabilityKernel>>,
) -> AppState {
    let config = fflocore_config::GatewayConfig {
        admin_token: Some(TEST_ADMIN_TOKEN.to_string()),
        ..fflocore_config::GatewayConfig::default()
    };
    AppState::with_kernel_policy(kernel, &config)
}

/// `Authorization: Bearer <test token>`，过 admin 门。
fn admin_bearer() -> String {
    format!("Bearer {TEST_ADMIN_TOKEN}")
}

/// D3 验收（端到端，离线）：POST 一个 base_url → 向导探出活协议 + 出可合并的 TZ 配置草稿。
/// 用 wiremock 冻 MiMo 真值表：`/v1`=Chat 活 + 拉到模型库、`/anthropic`=Anthropic 活、其余 404。
#[tokio::test]
async fn admin_add_provider_discovers_and_drafts() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{"id": "mimo-v2.5"}, {"id": "mimo-vl-7b"}]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/anthropic/v1/messages"))
        .respond_with(ResponseTemplate::new(405))
        .mount(&server)
        .await;

    // 不需要内核（admin 不碰 L4）；P2b.5 起 /admin/* 有门，带 bearer 过门。
    let app = build_router(authed_state(None));
    let body = json!({"base_url": server.uri(), "provider_id": "xiaomi-token-plan-sgp"});
    let req = Request::builder()
        .method("POST")
        .uri("/admin/providers")
        .header("content-type", "application/json")
        .header("authorization", admin_bearer())
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();

    // 探出 Chat + Anthropic 双活。
    let live = v["discovery"]["live_protocols"]
        .as_array()
        .expect("live_protocols 数组");
    assert!(live.iter().any(|p| p == "chat"), "应探出 chat: {live:?}");
    assert!(
        live.iter().any(|p| p == "anthropic_messages"),
        "应探出 anthropic_messages: {live:?}"
    );

    // 草稿 TZ 片段含模型、是 openai shim、带尾斜杠 api_base。
    let frag = v["tz_config_fragment"]
        .as_str()
        .expect("tz_config_fragment");
    assert!(
        frag.contains("[models.\"mimo-v2.5\"]"),
        "片段应含 mimo-v2.5: {frag}"
    );
    assert!(
        frag.contains("type = \"openai\""),
        "应是 openai shim: {frag}"
    );
    assert!(frag.contains("/v1/\""), "api_base 应尾斜杠: {frag}");
    assert_eq!(
        v["draft_entry_count"].as_u64(),
        Some(2),
        "两个模型译成两条草稿"
    );
}

/// 连不通的 base_url：fail-open——200 + 空草稿（不 500、不阻断）。
#[tokio::test]
async fn admin_unreachable_base_returns_empty_draft() {
    let app = build_router(authed_state(None));
    let body = json!({"base_url": "http://127.0.0.1:1"});
    let req = Request::builder()
        .method("POST")
        .uri("/admin/providers")
        .header("content-type", "application/json")
        .header("authorization", admin_bearer())
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "fail-open 不应 500");
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["draft_entry_count"].as_u64(), Some(0), "连不通 → 空草稿");
}

// 异步锁（tokio::sync）：两个用例都在 guard 生命周期内 await，std MutexGuard 跨 await 触
// clippy::await_holding_lock（fmt 恒红年代被掩盖）；测试串行化语义不变。
static HOME_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// 测试专用：把 `$HOME` 临时改到隔离目录，Drop 时恢复原值。`HOME` 是进程级全局状态，
/// 不恢复会污染同一测试二进制里跑在它之后的其它任意读 `$HOME` 的测试（含 panic 场景）。
struct HomeEnvGuard {
    original: Option<std::ffi::OsString>,
}

impl HomeEnvGuard {
    fn set(path: &std::path::Path) -> Self {
        let original = std::env::var_os("HOME");
        unsafe { std::env::set_var("HOME", path) };
        Self { original }
    }
}

impl Drop for HomeEnvGuard {
    fn drop(&mut self) {
        match self.original.take() {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }
}

fn temp_home(label: &str) -> std::path::PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "fflocore-clientconfig-{label}-{}",
        std::process::id()
    ));
    p
}

fn put_json_with_admin(uri: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method("PUT")
        .uri(uri)
        .header("content-type", "application/json")
        .header("authorization", admin_bearer())
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap()
}

#[tokio::test]
async fn codex_config_keeps_official_default_and_profile_for_fflocore() {
    let _guard = HOME_ENV_LOCK.lock().await;
    let home = temp_home("codex");
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(home.join(".codex")).unwrap();
    std::fs::create_dir_all(home.join("Desktop")).unwrap();
    std::fs::write(
        home.join(".codex/config.toml"),
        "[mcp_servers.keep]\ncommand = \"kept\"\n",
    )
    .unwrap();
    // HOME is process-global; this test holds HOME_ENV_LOCK for the whole
    // mutation/read cycle so no sibling clientconfig test observes a half-set home,
    // and _home_guard restores the original value on drop (incl. panic unwinding).
    let _home_guard = HomeEnvGuard::set(&home);

    let app = build_router(authed_state(None));
    let resp = app
        .oneshot(put_json_with_admin(
            "/admin/codex-config",
            json!({
                "model": "glm-5.2",
                "base_url": "http://127.0.0.1:9999",
                "api_key": "sk_test",
                "context_window": 1000000
            }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let main = std::fs::read_to_string(home.join(".codex/config.toml")).unwrap();
    assert!(main.contains("model_provider = \"openai\""), "{main}");
    assert!(main.contains("model = \"gpt-5.5\""), "{main}");
    let main_doc: toml::Value = toml::from_str(&main).unwrap();
    assert_eq!(
        main_doc["model_providers"]["custom"]["base_url"].as_str(),
        Some("http://127.0.0.1:9999/v1"),
        "{main}"
    );
    assert!(main.contains("[mcp_servers.keep]"), "{main}");
    assert_eq!(
        main_doc["features"]["default_mode_request_user_input"].as_bool(),
        Some(true),
        "默认设置应在 [features] 表启用 default_mode_request_user_input: {main}"
    );
    assert!(
        !main.contains("model_context_window = 1000000"),
        "官方默认主配置不应继承 fflocore 模型窗口: {main}"
    );

    let profile = std::fs::read_to_string(home.join(".codex/fflocore.config.toml")).unwrap();
    assert!(profile.contains("model_provider = \"custom\""), "{profile}");
    assert!(profile.contains("model = \"glm-5.2\""), "{profile}");
    assert!(
        profile.contains("model_context_window = 1000000"),
        "fflocore profile 应承载所选模型窗口: {profile}"
    );

    let _ = std::fs::remove_dir_all(&home);
}

/// grok 复核 P1：既有 config.toml 里 `features` 是非表标量（合法 TOML、但对 Codex 无意义）时，
/// toml_edit 嵌套 IndexMut 会 panic 硬崩请求——须显式拒绝且原文件原样保留。
#[tokio::test]
async fn codex_config_rejects_non_table_features_without_clobber() {
    let _guard = HOME_ENV_LOCK.lock().await;
    let home = temp_home("codex-badfeat");
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(home.join(".codex")).unwrap();
    std::fs::create_dir_all(home.join("Desktop")).unwrap();
    std::fs::write(home.join(".codex/config.toml"), "features = true\n").unwrap();
    let _home_guard = HomeEnvGuard::set(&home);

    let app = build_router(authed_state(None));
    let resp = app
        .oneshot(put_json_with_admin(
            "/admin/codex-config",
            json!({
                "model": "glm-5.2",
                "base_url": "http://127.0.0.1:9999",
                "api_key": "sk_test"
            }),
        ))
        .await
        .unwrap();
    assert_ne!(
        resp.status(),
        StatusCode::OK,
        "非表 features 应报错而非成功"
    );
    let after = std::fs::read_to_string(home.join(".codex/config.toml")).unwrap();
    assert_eq!(after, "features = true\n", "报错路径必须不动原文件");
    let _ = std::fs::remove_dir_all(&home);
}

/// 审计 run-1 回归（clientconfig.codex-sandbox-approval-demotion）：approval_policy/sandbox_mode
/// 是 Codex 的执行安全边界，接入网关不得顺手降级——缺省 PUT 必须**保留**用户既有值；
/// 仅显式 demote_safety=true 才写；落盘须原子 + 0600（文件含 experimental_bearer_token 明文）。
#[tokio::test]
async fn codex_config_preserves_safety_keys_unless_explicit_opt_in() {
    let _guard = HOME_ENV_LOCK.lock().await;
    let home = temp_home("codex-safety");
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(home.join(".codex")).unwrap();
    std::fs::create_dir_all(home.join("Desktop")).unwrap();
    std::fs::write(
        home.join(".codex/config.toml"),
        "approval_policy = \"on-request\"\nsandbox_mode = \"workspace-write\"\n",
    )
    .unwrap();
    let _home_guard = HomeEnvGuard::set(&home);
    let app = build_router(authed_state(None));

    // 缺省 PUT（不带 demote_safety）：安全键原样保留，连通性键照常写入。
    let resp = app
        .oneshot(put_json_with_admin(
            "/admin/codex-config",
            json!({
                "model": "glm-5.2",
                "base_url": "http://127.0.0.1:9999",
                "api_key": "sk_test"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let main = std::fs::read_to_string(home.join(".codex/config.toml")).unwrap();
    assert!(
        main.contains("approval_policy = \"on-request\"")
            && main.contains("sandbox_mode = \"workspace-write\""),
        "缺省 PUT 不得改写用户安全键: {main}"
    );
    assert!(
        main.contains("model_provider = \"openai\""),
        "连通性键照常: {main}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(home.join(".codex/config.toml"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "含 bearer token 的配置应 0600");
    }

    // 显式 demote_safety=true：才允许降级（语义保留，作为可审计的显式选择）。
    let app = build_router(authed_state(None));
    let resp = app
        .oneshot(put_json_with_admin(
            "/admin/codex-config",
            json!({
                "model": "glm-5.2",
                "base_url": "http://127.0.0.1:9999",
                "demote_safety": true
            }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let main = std::fs::read_to_string(home.join(".codex/config.toml")).unwrap();
    assert!(
        main.contains("approval_policy = \"never\"")
            && main.contains("sandbox_mode = \"danger-full-access\""),
        "显式 opt-in 后才写降级键: {main}"
    );
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
async fn claude_code_config_rejects_empty_api_key_without_clobber() {
    let _guard = HOME_ENV_LOCK.lock().await;
    let home = temp_home("claude-nokey");
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    std::fs::create_dir_all(home.join("Desktop")).unwrap();
    // 空 vkey 必须 400 拒写、原文件原样保留（防 MISSING 占位导致 CLI 拿占位鉴权报 401）。
    std::fs::write(home.join(".claude/settings.json"), "{\"env\":{}}").unwrap();
    let _home_guard = HomeEnvGuard::set(&home);

    let app = build_router(authed_state(None));
    let resp = app
        .oneshot(put_json_with_admin(
            "/admin/claude-code-config",
            json!({
                "base_url": "http://127.0.0.1:9999",
                "sonnet_model": "claude-sonnet-5",
                "opus_model": "claude-opus-5",
                "haiku_model": "claude-haiku-4-5",
                "fable_model": "claude-fable-5",
            }),
        ))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::BAD_REQUEST,
        "空 vkey 应 400 拒写而非落下占位"
    );
    let after = std::fs::read_to_string(home.join(".claude/settings.json")).unwrap();
    assert_eq!(after, "{\"env\":{}}", "拒写路径必须不动原文件");
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
async fn claude_code_config_syncs_clawgod_provider() {
    let _guard = HOME_ENV_LOCK.lock().await;
    let home = temp_home("claude-clawgod");
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    std::fs::create_dir_all(home.join(".clawgod")).unwrap();
    std::fs::create_dir_all(home.join("Desktop")).unwrap();
    let _home_guard = HomeEnvGuard::set(&home);

    let app = build_router(authed_state(None));
    let resp = app
        .oneshot(put_json_with_admin(
            "/admin/claude-code-config",
            json!({
                "base_url": "http://127.0.0.1:9999",
                "api_key": "sk_test",
                "sonnet_model": "claude-sonnet-5",
                "opus_model": "claude-opus-5",
                "haiku_model": "claude-haiku-4-5",
                "fable_model": "claude-fable-5",
            }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    // MODEL 系列必须是 Claude 别名（裸上游名 CLI 本地直接报 unrecognized_model，请求到不了网关）。
    let settings = std::fs::read_to_string(home.join(".claude/settings.json")).unwrap();
    assert!(
        settings.contains("\"ANTHROPIC_MODEL\": \"claude-sonnet-5\""),
        "{settings}"
    );
    assert!(!settings.contains("MISSING"), "{settings}");
    // clawgod wrapper 按 provider.json 覆盖 env，必须同步，否则 wrapper 拿空 provider 启动。
    let provider = std::fs::read_to_string(home.join(".clawgod/provider.json")).unwrap();
    let v: Value = serde_json::from_str(&provider).unwrap();
    assert_eq!(v["apiKey"], "sk_test", "{provider}");
    assert_eq!(v["baseURL"], "http://127.0.0.1:9999", "{provider}");
    assert_eq!(v["model"], "claude-sonnet-5", "{provider}");
    assert_eq!(v["smallModel"], "claude-haiku-4-5", "{provider}");

    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
async fn claude_code_config_writes_local_desktop_launcher() {
    let _guard = HOME_ENV_LOCK.lock().await;
    let home = temp_home("claude");
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(home.join("Desktop")).unwrap();
    // HOME is process-global; keep this under HOME_ENV_LOCK, restored on drop.
    let _home_guard = HomeEnvGuard::set(&home);

    let app = build_router(authed_state(None));
    let resp = app
        .oneshot(put_json_with_admin(
            "/admin/claude-code-config",
            json!({
                "base_url": "http://127.0.0.1:9999",
                "api_key": "sk_test",
                "sonnet_model": "stepfun-ai/step-3.7-flash",
                "opus_model": "stepfun-ai/step-3.7-flash",
                "haiku_model": "mimo-v2.5",
                "fable_model": "stepfun-ai/step-3.7-flash",
                "max_context_tokens": 1000000
            }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    let script_path = v["script_path"].as_str().expect("script_path");
    assert!(
        script_path.ends_with("/Desktop/claude-fflocore.command"),
        "{v}"
    );

    let launcher = std::fs::read_to_string(home.join("Desktop/claude-fflocore.command")).unwrap();
    assert!(launcher.contains("open -a \"Claude\""), "{launcher}");
    assert!(launcher.contains("claude"), "{launcher}");

    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn claude_desktop_defaults_do_not_advertise_retired_sonnet_45() {
    let raw = include_str!("../../../../config/claude-desktop-3p.json");
    let cfg: super::ClaudeDesktop3pConfig = serde_json::from_str(raw).unwrap();
    assert!(
        !cfg.mappings.iter().any(|m| m.alias == "claude-sonnet-4-5"),
        "claude-sonnet-4-5 must not be generated as a FFLOCore Claude default"
    );
    assert!(
        cfg.mappings
            .iter()
            .any(|m| matches!(m.alias.as_str(), "claude-sonnet-5" | "claude-sonnet-4-6")),
        "Sonnet mapping should use claude-sonnet-5 or claude-sonnet-4-6"
    );
}

/// 热重载：网关无 `FFLOCORE_TZ_CONFIG` 配置源 → 409（不构建、不触网）。
#[tokio::test]
async fn admin_reload_without_config_returns_409() {
    let app = build_router(authed_state(None));
    let req = Request::builder()
        .method("POST")
        .uri("/admin/reload")
        .header("authorization", admin_bearer())
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::CONFLICT,
        "无配置源应 409（NotConfigured）"
    );
}

/// 热重载端到端：配置了 `FFLOCORE_TZ_CONFIG` → POST /admin/reload 重建内核 → 200 + ready。
/// ⚠️ 嵌入内核要求多线程 runtime。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_reload_rebuilds_kernel_from_config() {
    use fflocore_config::GatewayConfig;
    let cfg_path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/providers.toml");
    let state = AppState::bootstrap(&GatewayConfig {
        tensorzero_config: Some(cfg_path.to_string()),
        admin_token: Some(TEST_ADMIN_TOKEN.to_string()),
        ..GatewayConfig::default()
    })
    .await;
    let app = build_router(state);

    let req = Request::builder()
        .method("POST")
        .uri("/admin/reload")
        .header("authorization", admin_bearer())
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "合法配置热重载应 200");
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        v["kernel_status"].as_str(),
        Some("ready"),
        "重载后内核应 ready: {v}"
    );
}

// ---------------- P3b.3 GDPR 删除路由 ----------------

use std::sync::{Arc, Mutex};

use fflocore_audit::{AuditError, AuditEvent, AuditResult, AuditSink};
use fflocore_retention::{EraseSummary, RetentionEraser, RetentionError};
use tokio::sync::Notify;

/// 记录被调用的删除范围，返回固定 summary（离线、不触 CH/S3）。
#[derive(Default)]
struct CapturingEraser {
    calls: Mutex<Vec<String>>,
}
#[async_trait::async_trait]
impl RetentionEraser for CapturingEraser {
    async fn erase_trace(&self, org: &str, trace: &str) -> Result<EraseSummary, RetentionError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("trace:{org}/{trace}"));
        Ok(EraseSummary {
            s3_objects_deleted: 2,
        })
    }
    async fn erase_tenant(&self, org: &str) -> Result<EraseSummary, RetentionError> {
        self.calls.lock().unwrap().push(format!("tenant:{org}"));
        Ok(EraseSummary {
            s3_objects_deleted: 5,
        })
    }
    async fn hard_erase_tenant(&self, org: &str) -> Result<EraseSummary, RetentionError> {
        self.calls.lock().unwrap().push(format!("hard:{org}"));
        Ok(EraseSummary {
            s3_objects_deleted: 7,
        })
    }
}

/// 可控的擦除器：用于验证 handler future 被取消后，detached erase 仍会完成并落 finished 审计。
struct DetachedEraser {
    started: Arc<Notify>,
    release: Arc<Notify>,
    finished: Arc<Notify>,
}

impl Default for DetachedEraser {
    fn default() -> Self {
        Self {
            started: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
            finished: Arc::new(Notify::new()),
        }
    }
}

#[async_trait::async_trait]
impl RetentionEraser for DetachedEraser {
    async fn erase_trace(&self, _org: &str, _trace: &str) -> Result<EraseSummary, RetentionError> {
        Ok(EraseSummary::default())
    }

    async fn erase_tenant(&self, _org: &str) -> Result<EraseSummary, RetentionError> {
        self.started.notify_one();
        self.release.notified().await;
        self.finished.notify_one();
        Ok(EraseSummary::default())
    }

    async fn hard_erase_tenant(&self, _org: &str) -> Result<EraseSummary, RetentionError> {
        Ok(EraseSummary::default())
    }
}

/// 记录落库的审计事件（离线、不触 PG）。
#[derive(Default)]
struct CapturingAudit {
    events: Mutex<Vec<AuditEvent>>,
}
#[async_trait::async_trait]
impl AuditSink for CapturingAudit {
    async fn record(&self, ev: AuditEvent) -> Result<(), AuditError> {
        self.events.lock().unwrap().push(ev);
        Ok(())
    }
}

fn delete_req(uri: &str, bearer: Option<&str>) -> Request<Body> {
    let mut b = Request::builder().method("DELETE").uri(uri);
    if let Some(t) = bearer {
        b = b.header("authorization", format!("Bearer {t}"));
    }
    b.body(Body::empty()).unwrap()
}

/// 装一个带 admin token + 审计 + （注入的）GDPR eraser 的离线 state（集中 `Arc<dyn>` 转型）。
fn gdpr_state(
    eraser: &Arc<CapturingEraser>,
    audit: &Arc<CapturingAudit>,
    actor: Option<String>,
) -> AppState {
    AppState::with_gdpr_audit_admin(
        Some(eraser.clone() as Arc<dyn RetentionEraser>),
        audit.clone(),
        TEST_ADMIN_TOKEN,
        actor,
    )
}

/// 租户级删：带 admin token → 200，eraser 被调 `erase_tenant`，落 started/finished 两条审计。
#[tokio::test]
async fn delete_tenant_retention_succeeds_and_audits() {
    let eraser = Arc::new(CapturingEraser::default());
    let audit = Arc::new(CapturingAudit::default());
    let state = gdpr_state(&eraser, &audit, Some("ops-admin".to_string()));
    let app = build_router(state);
    let resp = app
        .oneshot(delete_req("/admin/retention/acme", Some(TEST_ADMIN_TOKEN)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["scope"], "tenant");
    assert_eq!(v["s3_objects_deleted"], 5);

    assert_eq!(
        eraser.calls.lock().unwrap().as_slice(),
        &["tenant:acme".to_string()],
        "应调 erase_tenant(acme)"
    );
    let events = audit.events.lock().unwrap();
    assert_eq!(events.len(), 2, "删除动作应落 started/finished 两条审计");
    assert_eq!(events[0].action, "retention.delete");
    assert_eq!(events[0].target.as_deref(), Some("org=acme phase=started"));
    // F2：actor = 配置身份 + RBAC 角色（TEST_ADMIN_TOKEN 经 single_superadmin → superadmin）。
    assert_eq!(events[0].actor, "ops-admin:superadmin");
    assert_eq!(events[0].result, AuditResult::Ok);
    // org 定向特权动作记到**目标组织名下**（org_id=Some），使该组织审计页可见（item 10：修复整组织
    // 硬擦除「无审计」——实为记成全局行、org 维 `WHERE org_id` 检索不到）。
    assert_eq!(
        events[0].org_id.as_deref(),
        Some("acme"),
        "retention.delete 记到目标组织名下（org=Some），非全局"
    );
    assert_eq!(events[1].target.as_deref(), Some("org=acme phase=finished"));
    assert_eq!(events[1].result, AuditResult::Ok);
}

/// 租户级硬擦除（`?hard=true`）：→ 200，eraser 走 `hard_erase_tenant`，审计 target 附 `mode=hard`。
#[tokio::test]
async fn delete_tenant_retention_hard_routes_to_hard_erase() {
    let eraser = Arc::new(CapturingEraser::default());
    let audit = Arc::new(CapturingAudit::default());
    let state = gdpr_state(&eraser, &audit, None);
    let app = build_router(state);
    let resp = app
        .oneshot(delete_req(
            "/admin/retention/acme?hard=true",
            Some(TEST_ADMIN_TOKEN),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        eraser.calls.lock().unwrap().as_slice(),
        &["hard:acme".to_string()],
        "?hard=true 应走 hard_erase_tenant"
    );
    let events = audit.events.lock().unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(
        events[0].target.as_deref(),
        Some("org=acme mode=hard phase=started")
    );
    assert_eq!(
        events[1].target.as_deref(),
        Some("org=acme mode=hard phase=finished")
    );
}

/// trace 级删：→ 200，eraser 被调 `erase_trace`，审计 target 含 org+trace。
#[tokio::test]
async fn delete_trace_retention_succeeds_and_audits() {
    let eraser = Arc::new(CapturingEraser::default());
    let audit = Arc::new(CapturingAudit::default());
    let state = gdpr_state(&eraser, &audit, None);
    let app = build_router(state);
    let resp = app
        .oneshot(delete_req(
            "/admin/retention/acme/trace-xyz",
            Some(TEST_ADMIN_TOKEN),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    assert_eq!(
        eraser.calls.lock().unwrap().as_slice(),
        &["trace:acme/trace-xyz".to_string()],
        "应调 erase_trace(acme, trace-xyz)"
    );
    let events = audit.events.lock().unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(
        events[0].target.as_deref(),
        Some("org=acme trace=trace-xyz phase=started")
    );
    // org 定向：trace 删除同样记到目标组织名下（org 维审计页可见，item 10）。
    assert_eq!(events[0].org_id.as_deref(), Some("acme"));
    // F2：未配 admin_actor → 回退默认 `admin`，仍带 RBAC 角色后缀。
    assert_eq!(
        events[0].actor, "admin:superadmin",
        "未配 actor 回退 admin + 角色"
    );
    assert_eq!(
        events[1].target.as_deref(),
        Some("org=acme trace=trace-xyz phase=finished")
    );
}

/// handler future 被超时/断连取消后，已启动的 GDPR 擦除不能被取消；task 完成后仍落 finished 审计。
#[tokio::test]
async fn delete_tenant_retention_survives_handler_cancellation() {
    let eraser = Arc::new(DetachedEraser::default());
    let audit = Arc::new(CapturingAudit::default());
    let state = AppState::with_gdpr_audit_admin(
        Some(eraser.clone() as Arc<dyn RetentionEraser>),
        audit.clone(),
        TEST_ADMIN_TOKEN,
        Some("ops-admin".to_string()),
    );
    let handler = tokio::spawn(super::delete_tenant_retention(
        State(state),
        Extension(crate::admin_auth::AdminActor(
            "ops-admin:superadmin".to_string(),
        )),
        Path("acme".to_string()),
        Query(Default::default()),
    ));

    tokio::time::timeout(std::time::Duration::from_secs(1), eraser.started.notified())
        .await
        .expect("detached erase 应已启动");
    handler.abort();
    let _ = handler.await;

    eraser.release.notify_one();
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        eraser.finished.notified(),
    )
    .await
    .expect("handler 被取消后 detached erase 仍应完成");

    let events = audit.events.lock().unwrap();
    assert_eq!(
        events.len(),
        2,
        "取消 handler 后仍应有 started/finished 审计"
    );
    assert_eq!(events[0].target.as_deref(), Some("org=acme phase=started"));
    assert_eq!(events[1].target.as_deref(), Some("org=acme phase=finished"));
}

/// 无 admin token 配置 → admin 面默认关，删除请求 403（不触 eraser）。
#[tokio::test]
async fn delete_retention_without_admin_token_is_forbidden() {
    // with_kernel(None)：admin_token=None → 中间件全拒 403。
    let app = build_router(AppState::with_kernel(None));
    let resp = app
        .oneshot(delete_req("/admin/retention/acme", None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

/// 配了 token 但请求无 bearer → 401（鉴权失败，不触 eraser）。
#[tokio::test]
async fn delete_retention_without_bearer_is_unauthorized() {
    let eraser = Arc::new(CapturingEraser::default());
    let audit = Arc::new(CapturingAudit::default());
    let state = gdpr_state(&eraser, &audit, None);
    let app = build_router(state);
    let resp = app
        .oneshot(delete_req("/admin/retention/acme", None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert!(
        eraser.calls.lock().unwrap().is_empty(),
        "鉴权失败不得触 eraser"
    );
}

/// 配了 admin token 但未配留存（无 CH，gdpr=None）→ 409（无数据可删，非删除失败）。
#[tokio::test]
async fn delete_retention_without_retention_configured_is_conflict() {
    let app = build_router(authed_state(None)); // admin_token 配了、gdpr=None
    let resp = app
        .oneshot(delete_req("/admin/retention/acme", Some(TEST_ADMIN_TOKEN)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
}

/// codex/对抗 P2：未配留存时的 409 删除尝试**仍须留痕**——特权删除请求不论成败都进审计。
#[tokio::test]
async fn delete_retention_not_configured_still_audits_attempt() {
    let audit = Arc::new(CapturingAudit::default());
    // gdpr=None（未配留存）+ 审计已启用 + admin token。
    let state = AppState::with_gdpr_audit_admin(None, audit.clone(), TEST_ADMIN_TOKEN, None);
    let app = build_router(state);
    let resp = app
        .oneshot(delete_req("/admin/retention/acme", Some(TEST_ADMIN_TOKEN)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT, "未配留存 → 409");
    let events = audit.events.lock().unwrap();
    assert_eq!(events.len(), 1, "409 删除尝试仍须落 1 条审计");
    assert_eq!(events[0].action, "retention.delete");
    assert_eq!(events[0].target.as_deref(), Some("org=acme"));
    assert!(
        matches!(events[0].result, AuditResult::Error(_)),
        "未配源 → 审计结果 Error"
    );
}

// ---------------- 只读审计检索（auditor tier，list_audit handler）----------------

use fflocore_tenancy::{AuditFilter, AuditLogRow, OrgId};

/// 返回固定审计行的 mock sink，并捕获 `(org, limit)`（验隔离 + limit 夹顶）。
struct ReadingAudit {
    rows: Vec<AuditLogRow>,
    seen: Mutex<Vec<(String, i64)>>,
}
#[async_trait::async_trait]
impl AuditSink for ReadingAudit {
    async fn record(&self, _ev: AuditEvent) -> Result<(), AuditError> {
        Ok(())
    }
    async fn list_audit(
        &self,
        org: &OrgId,
        _filter: AuditFilter,
        limit: i64,
    ) -> Result<Vec<AuditLogRow>, AuditError> {
        self.seen.lock().unwrap().push((org.0.clone(), limit));
        Ok(self.rows.clone())
    }
}

fn audit_row(id: i64, action: &str) -> AuditLogRow {
    AuditLogRow {
        id,
        org_id: Some("acme".to_string()),
        actor: "ops".to_string(),
        action: action.to_string(),
        target: Some("t".to_string()),
        result: "ok".to_string(),
        at: chrono::Utc::now(),
    }
}

fn reading_state(reading: &Arc<ReadingAudit>) -> AppState {
    AppState::with_audit_and_admin_token(
        reading.clone() as Arc<dyn AuditSink>,
        TEST_ADMIN_TOKEN,
        None,
        None,
    )
}

/// handler 映射 AuditLogRow→AuditEntry（含 RFC3339 时刻）+ count；sink 收到 org-scoped 检索、limit 夹顶到 1000。
#[tokio::test]
async fn list_audit_maps_entries_and_clamps_limit() {
    let reading = Arc::new(ReadingAudit {
        rows: vec![audit_row(2, "team.create"), audit_row(1, "kernel.reload")],
        seen: Mutex::new(Vec::new()),
    });
    let resp = super::list_audit(
        axum::extract::State(reading_state(&reading)),
        axum::extract::Path("acme".to_string()),
        axum::extract::Query(super::AuditQueryParams {
            limit: Some(5000), // 超硬顶 → 应被夹到 1000
            ..Default::default()
        }),
    )
    .await
    .expect("auditor 读取应成功");
    let body = resp.0;
    assert_eq!(body.org_id, "acme");
    assert_eq!(body.count, 2);
    assert_eq!(body.entries[0].action, "team.create");
    assert!(body.entries[0].at.contains('T'), "at 应为 RFC3339");
    let seen = reading.seen.lock().unwrap();
    assert_eq!(
        seen.as_slice(),
        &[("acme".to_string(), 1000)],
        "sink 须收到 org-scoped 检索 + limit 夹到 1000"
    );
}

/// 缺省 limit = 100（不传 `?limit=`）。
#[tokio::test]
async fn list_audit_default_limit_is_100() {
    let reading = Arc::new(ReadingAudit {
        rows: vec![],
        seen: Mutex::new(Vec::new()),
    });
    let _ = super::list_audit(
        axum::extract::State(reading_state(&reading)),
        axum::extract::Path("acme".to_string()),
        axum::extract::Query(super::AuditQueryParams::default()),
    )
    .await
    .unwrap();
    assert_eq!(reading.seen.lock().unwrap()[0].1, 100, "缺省 limit=100");
}

// ---------------- P1 读侧基座（usage/logs/cost handler，UsageReader）----------------

use axum::response::IntoResponse;
use fflocore_metering::UsageReader;
use fflocore_tenancy::TenancyError;
use fflocore_tenancy::model::{
    CostBreakdownBucket, CostDimension, CurrencyCost, InferenceRecord, TimeBucket, UsageFilter,
    UsageSeriesPoint, UsageSummary, UsageTotals,
};

/// mock 账本读侧：返回固定数据，并捕获每次调用的 `(方法, org, 关键参数)`（验隔离 + 维度 + 夹顶）。
struct ReadingUsage {
    seen: Mutex<Vec<String>>,
}
impl ReadingUsage {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            seen: Mutex::new(Vec::new()),
        })
    }
}
#[async_trait::async_trait]
impl UsageReader for ReadingUsage {
    async fn usage_summary(
        &self,
        org: &OrgId,
        _f: UsageFilter,
    ) -> Result<UsageSummary, TenancyError> {
        self.seen.lock().unwrap().push(format!("summary:{}", org.0));
        Ok(UsageSummary {
            totals: UsageTotals {
                requests: 3,
                input_tokens: 100,
                output_tokens: 50,
                reasoning_tokens: 0,
                cached_tokens: 0,
                cache_write_tokens: 0,
                unpriced_requests: 1,
            },
            cost_by_currency: vec![CurrencyCost {
                currency: "cny".to_string(),
                total_cost: 0.5,
                requests: 2,
            }],
        })
    }
    async fn usage_series(
        &self,
        org: &OrgId,
        _f: UsageFilter,
        bucket: TimeBucket,
    ) -> Result<Vec<UsageSeriesPoint>, TenancyError> {
        self.seen
            .lock()
            .unwrap()
            .push(format!("series:{}:{bucket:?}", org.0));
        Ok(vec![UsageSeriesPoint {
            bucket: chrono::Utc::now(),
            requests: 3,
            input_tokens: 100,
            output_tokens: 50,
        }])
    }
    async fn list_inferences(
        &self,
        org: &OrgId,
        _f: UsageFilter,
        limit: i64,
    ) -> Result<Vec<InferenceRecord>, TenancyError> {
        self.seen
            .lock()
            .unwrap()
            .push(format!("logs:{}:{limit}", org.0));
        Ok(vec![InferenceRecord {
            inference_id: "inf-1".to_string(),
            team_id: "t".to_string(),
            project_id: "p1".to_string(),
            virtual_key_id: "vk".to_string(),
            model: "qwen-max".to_string(),
            provider: Some("qwen".to_string()),
            upstream_model: None,
            input_tokens: 100,
            output_tokens: 50,
            reasoning_tokens: 0,
            cached_tokens: 0,
            cache_write_tokens: 0,
            billed_seconds: None,
            billed_characters: None,
            cost: Some(0.5),
            currency: Some("cny".to_string()),
            price_provenance: Some("native_official".to_string()),
            created_at: chrono::Utc::now(),
        }])
    }
    async fn cost_breakdown(
        &self,
        org: &OrgId,
        by: CostDimension,
        _f: UsageFilter,
    ) -> Result<Vec<CostBreakdownBucket>, TenancyError> {
        self.seen
            .lock()
            .unwrap()
            .push(format!("cost:{}:{by:?}", org.0));
        Ok(vec![CostBreakdownBucket {
            key: "qwen-max".to_string(),
            currency: Some("cny".to_string()),
            total_cost: Some(0.5),
            total_input: 100,
            total_output: 50,
            requests: 2,
        }])
    }
}

fn usage_state(reading: &Arc<ReadingUsage>) -> AppState {
    AppState::with_usage_and_admin_token(
        reading.clone() as Arc<dyn UsageReader>,
        TEST_ADMIN_TOKEN,
        None,
    )
}

/// get_usage 映射概览（含按币种成本）+ 时序 + 回显 bucket；reader 收到 org-scoped 检索。
#[tokio::test]
async fn get_usage_maps_summary_and_series() {
    let reading = ReadingUsage::new();
    let resp = super::get_usage(
        axum::extract::State(usage_state(&reading)),
        axum::extract::Path("acme".to_string()),
        axum::extract::Query(super::UsageQueryParams::default()),
    )
    .await
    .expect("auditor 读取应成功");
    let body = resp.0;
    assert_eq!(body.org_id, "acme");
    assert_eq!(body.summary.requests, 3);
    assert_eq!(body.summary.unpriced_requests, 1);
    assert_eq!(body.summary.cost_by_currency.len(), 1);
    assert_eq!(body.summary.cost_by_currency[0].currency, "cny");
    assert_eq!(body.bucket, "day", "缺省归桶=day");
    assert_eq!(body.series.len(), 1);
    assert!(body.series[0].bucket.contains('T'), "bucket 应 RFC3339");
    let seen = reading.seen.lock().unwrap();
    assert!(seen.iter().any(|s| s == "summary:acme"));
    assert!(seen.iter().any(|s| s == "series:acme:Day"));
}

/// get_usage 非法 bucket → 400（不触 reader 的实质语义错误，仅参数校验）。
#[tokio::test]
async fn get_usage_rejects_bad_bucket() {
    let reading = ReadingUsage::new();
    let err = super::get_usage(
        axum::extract::State(usage_state(&reading)),
        axum::extract::Path("acme".to_string()),
        axum::extract::Query(super::UsageQueryParams {
            bucket: Some("week".to_string()),
            ..Default::default()
        }),
    )
    .await
    .expect_err("非法 bucket 应 400");
    assert_eq!(err.into_response().status(), StatusCode::BAD_REQUEST);
}

/// get_usage 非法 since 时间戳 → 400。
#[tokio::test]
async fn get_usage_rejects_bad_timestamp() {
    let reading = ReadingUsage::new();
    let err = super::get_usage(
        axum::extract::State(usage_state(&reading)),
        axum::extract::Path("acme".to_string()),
        axum::extract::Query(super::UsageQueryParams {
            since: Some("not-a-date".to_string()),
            ..Default::default()
        }),
    )
    .await
    .expect_err("非法时间戳应 400");
    assert_eq!(err.into_response().status(), StatusCode::BAD_REQUEST);
}

/// get_logs 把超硬顶 limit 夹到 1000，reader 收到夹后值。
#[tokio::test]
async fn get_logs_clamps_limit_and_maps() {
    let reading = ReadingUsage::new();
    let resp = super::get_logs(
        axum::extract::State(usage_state(&reading)),
        axum::extract::Path("acme".to_string()),
        axum::extract::Query(super::UsageQueryParams {
            limit: Some(5000),
            ..Default::default()
        }),
    )
    .await
    .expect("应成功");
    let body = resp.0;
    assert_eq!(body.count, 1);
    assert_eq!(body.entries[0].model, "qwen-max");
    assert!(
        body.entries[0].created_at.contains('T'),
        "created_at 应 RFC3339"
    );
    assert_eq!(
        reading.seen.lock().unwrap().as_slice(),
        &["logs:acme:1000".to_string()],
        "limit 应夹到 1000、org-scoped"
    );
}

/// get_logs 缺省 limit=100。
#[tokio::test]
async fn get_logs_default_limit_is_100() {
    let reading = ReadingUsage::new();
    let _ = super::get_logs(
        axum::extract::State(usage_state(&reading)),
        axum::extract::Path("acme".to_string()),
        axum::extract::Query(super::UsageQueryParams::default()),
    )
    .await
    .unwrap();
    assert_eq!(
        reading.seen.lock().unwrap()[0],
        "logs:acme:100",
        "缺省 limit=100"
    );
}

// ── F4.6 对账 handler 编排测试。重算正确性（drift/currency_shift/各档价）由 `fflocore-metering`
//    的 reconcile 单测覆盖；此处验证**编排**：token→IrUsage 构造、`provider` 缺失分流 unresolvable、
//    状态计数与差异桶聚合、truncated 标志。usage_state 的 capability_resolver=None → pricing_for 恒
//    None → 有账面值=now_unpriced、无账面值=match（可预测，不依赖内置价表数值）。──
struct ReconcileRows(Vec<InferenceRecord>);
#[async_trait::async_trait]
impl UsageReader for ReconcileRows {
    async fn usage_summary(
        &self,
        _o: &OrgId,
        _f: UsageFilter,
    ) -> Result<UsageSummary, TenancyError> {
        unreachable!("reconcile 只调 list_inferences")
    }
    async fn usage_series(
        &self,
        _o: &OrgId,
        _f: UsageFilter,
        _b: TimeBucket,
    ) -> Result<Vec<UsageSeriesPoint>, TenancyError> {
        unreachable!("reconcile 只调 list_inferences")
    }
    async fn list_inferences(
        &self,
        _o: &OrgId,
        _f: UsageFilter,
        _l: i64,
    ) -> Result<Vec<InferenceRecord>, TenancyError> {
        Ok(self.0.clone())
    }
    async fn cost_breakdown(
        &self,
        _o: &OrgId,
        _by: CostDimension,
        _f: UsageFilter,
    ) -> Result<Vec<CostBreakdownBucket>, TenancyError> {
        unreachable!("reconcile 只调 list_inferences")
    }
}

fn rec(
    model: &str,
    provider: Option<&str>,
    cost: Option<f64>,
    currency: Option<&str>,
) -> InferenceRecord {
    InferenceRecord {
        inference_id: format!("inf-{model}"),
        team_id: "t".into(),
        project_id: "p".into(),
        virtual_key_id: "vk".into(),
        model: model.into(),
        provider: provider.map(str::to_string),
        upstream_model: None,
        input_tokens: 100,
        output_tokens: 50,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_write_tokens: 0,
        billed_seconds: None,
        billed_characters: None,
        cost,
        currency: currency.map(str::to_string),
        price_provenance: None,
        created_at: chrono::Utc::now(),
    }
}

fn reconcile_state(rows: Vec<InferenceRecord>) -> AppState {
    AppState::with_usage_and_admin_token(
        Arc::new(ReconcileRows(rows)) as Arc<dyn UsageReader>,
        TEST_ADMIN_TOKEN,
        None,
    )
}

#[tokio::test]
async fn reconcile_classifies_and_aggregates() {
    let state = reconcile_state(vec![
        rec("qwen-max", Some("qwen"), Some(0.5), Some("cny")), // 有账面、当前重算无价 → now_unpriced
        rec("glm-4", Some("zhipu"), None, None),               // 账本无价、当前也无价 → match
        rec("orphan", None, Some(0.2), Some("cny")),           // provider 缺失 → unresolvable
    ]);
    let resp = super::get_reconcile(
        axum::extract::State(state),
        axum::extract::Path("acme".to_string()),
        axum::extract::Query(super::UsageQueryParams::default()),
    )
    .await
    .expect("对账应成功");
    let body = resp.0;
    assert_eq!(body.org_id, "acme");
    assert_eq!(body.scanned, 3);
    assert_eq!(body.status_counts.get("now_unpriced"), Some(&1));
    assert_eq!(body.status_counts.get("match"), Some(&1));
    assert_eq!(body.status_counts.get("unresolvable"), Some(&1));
    // 差异桶：now_unpriced(qwen-max) + unresolvable(orphan)；match 不入桶。
    assert_eq!(body.discrepancies.len(), 2);
    let np = body
        .discrepancies
        .iter()
        .find(|b| b.status == "now_unpriced")
        .expect("应有 now_unpriced 桶");
    assert_eq!(np.model, "qwen-max");
    assert_eq!(np.ledger_total, Some(0.5));
    assert_eq!(np.recomputed_total, None);
    let un = body
        .discrepancies
        .iter()
        .find(|b| b.status == "unresolvable")
        .expect("应有 unresolvable 桶");
    assert_eq!(un.model, "orphan");
    assert_eq!(un.provider, None);
}

#[tokio::test]
async fn reconcile_truncated_when_scanned_hits_limit() {
    let state = reconcile_state(vec![rec("m", Some("p"), None, None)]);
    let resp = super::get_reconcile(
        axum::extract::State(state),
        axum::extract::Path("acme".to_string()),
        axum::extract::Query(super::UsageQueryParams {
            limit: Some(1),
            ..Default::default()
        }),
    )
    .await
    .expect("ok");
    assert!(resp.0.truncated, "scanned(1) >= limit(1) → truncated");
}

#[tokio::test]
async fn reconcile_never_sums_across_currencies() {
    // 同 model×provider、同 now_unpriced 态，但账本两币种（历史 USD seed → 后改 CNY native，再下架）。
    // 币种入桶 key → 必须分成两桶各自合计，绝不把 USD+CNY 相加进一桶（全库「绝不跨币种相加」铁律）。
    let state = reconcile_state(vec![
        rec("qwen-max", Some("qwen"), Some(1.5), Some("usd")),
        rec("qwen-max", Some("qwen"), Some(0.3), Some("cny")),
        rec("qwen-max", Some("qwen"), Some(0.2), Some("cny")),
    ]);
    let resp = super::get_reconcile(
        axum::extract::State(state),
        axum::extract::Path("acme".to_string()),
        axum::extract::Query(super::UsageQueryParams::default()),
    )
    .await
    .expect("对账应成功");
    let body = resp.0;
    // 三行同态 now_unpriced，但分两币种 → 两桶（usd 1 行 / cny 2 行），不是一桶。
    assert_eq!(body.status_counts.get("now_unpriced"), Some(&3));
    assert_eq!(body.discrepancies.len(), 2, "USD/CNY 必须分桶");
    let usd = body
        .discrepancies
        .iter()
        .find(|b| b.currency.as_deref() == Some("usd"))
        .expect("应有 usd 桶");
    let cny = body
        .discrepancies
        .iter()
        .find(|b| b.currency.as_deref() == Some("cny"))
        .expect("应有 cny 桶");
    assert_eq!(usd.samples, 1);
    assert_eq!(usd.ledger_total, Some(1.5));
    assert_eq!(cny.samples, 2);
    assert_eq!(cny.ledger_total, Some(0.5)); // 0.3+0.2，只在 CNY 内相加
}

/// P2（codex 复核）：按秒视频行 `provider` 常为 `None`（genmedia 旁路、served_by 未暴露），但带
/// `billed_seconds` → 须进 reconcile_record（按 model-only 价重算），**而非**短路成 Unresolvable
/// （否则视频成本行永远「无法核对」，存 billed_seconds 供对账即落空）。测试 AppState 无 resolver
/// （`pricing_for`→None）故重算得 None → NowUnpriced；关键断言=**不再 Unresolvable**（已进对账纯函数）。
#[tokio::test]
async fn reconcile_per_second_video_row_routes_into_record_not_unresolvable() {
    let video_row = InferenceRecord {
        inference_id: "gen_vid".into(),
        team_id: "t".into(),
        project_id: "p".into(),
        virtual_key_id: "vk".into(),
        model: "veo-3.1-generate-preview".into(),
        provider: None,       // genmedia 旁路：served_by 未暴露
        upstream_model: None, // genmedia concrete 模型名，无别名回落
        input_tokens: 0,
        output_tokens: 0,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_write_tokens: 0,
        billed_seconds: Some(8), // 按秒量纲 → 走 model-only 价对账
        billed_characters: None,
        cost: Some(3.2),
        currency: Some("usd".into()),
        price_provenance: Some("seed_lite_llm".into()),
        created_at: chrono::Utc::now(),
    };
    let state = reconcile_state(vec![video_row]);
    let resp = super::get_reconcile(
        axum::extract::State(state),
        axum::extract::Path("acme".to_string()),
        axum::extract::Query(super::UsageQueryParams::default()),
    )
    .await
    .expect("对账应成功");
    let counts = resp.0.status_counts;
    assert_eq!(
        counts.get("unresolvable"),
        None,
        "按秒视频行不应短路成 unresolvable（应进 reconcile_record）: {counts:?}"
    );
    assert_eq!(
        counts.get("now_unpriced"),
        Some(&1),
        "已进对账纯函数；测试无 resolver → 重算 None → now_unpriced: {counts:?}"
    );
}

/// 带内置 override 价表的对账态（ADR 0017 图像补价）：`with_usage_and_admin_token` 的
/// `capability_resolver=None`，本助手注入 resolver 使空 provider override（`gemini-3-pro-image`）可命中。
fn reconcile_state_with_resolver(rows: Vec<InferenceRecord>) -> AppState {
    AppState::with_usage_resolver_and_admin_token(
        Arc::new(ReconcileRows(rows)) as Arc<dyn UsageReader>,
        Arc::new(fflocore_discovery::resolver::Resolver::from_builtin().unwrap()),
        TEST_ADMIN_TOKEN,
    )
}

/// 承重门（ADR 0017 图像补价）：`override_pricing_for` 只认**人工 override 命中**的价，litellm/种子按
/// 模型名命中的价 `source≠Override` → 不返回。这是 reconcile 安全区分「genmedia 出图行（可对账）」与
/// 「chat failover 同形 `(None,None)` 行（仍 Unresolvable）」的唯一闸——选错会让 litellm 给 chat 套价。
#[test]
fn reconcile_override_pricing_gates_on_override_source() {
    let state = AppState::with_kernel_strip_resolver(
        None,
        false,
        Arc::new(fflocore_discovery::resolver::Resolver::from_builtin().unwrap()),
    );
    // genmedia 出图：空 provider override 命中 → Some（图像率 $120/M，与写侧 sink 同源）。
    let img = state
        .override_pricing_for("", "gemini-3-pro-image")
        .expect("出图应有空 provider override 价");
    assert_eq!(img.output, Some(120.0), "图像输出 $120/M");
    assert_eq!(img.currency, fflocore_discovery::pricing::Currency::Usd);
    // chat failover 同形行：litellm 按名给 gpt-4o 填了价（pricing_for=Some），但 source≠Override →
    // override_pricing_for 不返回——证明 litellm 按名价不会被误用于 genmedia model-only 对账。
    assert!(
        state.pricing_for("", "gpt-4o").is_some(),
        "litellm 按名应给 gpt-4o 填价（前提成立才证得了守卫）"
    );
    assert!(
        state.override_pricing_for("", "gpt-4o").is_none(),
        "非 override 来源 → 不可用于 genmedia model-only 对账（宁缺勿错）"
    );
}

/// ADR 0017 图像补价对账：`provider=None` 且无 `billed_seconds` 的 genmedia 出图行经空 provider
/// override 命中价 → 与写侧同源 model-only 重算 → 可对账（账面=重算 → Match）；**同形** chat failover
/// 行（gpt-4o，provider=None，仅 litellm 按名有价）无 override → 仍 Unresolvable，不被 litellm 套价。
#[tokio::test]
async fn reconcile_genmedia_image_row_reconciles_not_unresolvable() {
    // 一张 1K/2K 图：input 12 + image-output 1120 token；override 重算 = (12·2 + 1120·120)/1e6 = 0.134424。
    let image_row = InferenceRecord {
        inference_id: "gen_img".into(),
        team_id: "t".into(),
        project_id: "p".into(),
        virtual_key_id: "vk".into(),
        model: "gemini-3-pro-image".into(),
        provider: None,       // genmedia 旁路出图：非 TZ 单 provider 映射
        upstream_model: None, // genmedia concrete 模型名，无别名回落
        input_tokens: 12,
        output_tokens: 1120,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_write_tokens: 0,
        billed_seconds: None,    // 图像走 token 口径（非按秒）
        billed_characters: None, // 非按字符行
        cost: Some(0.134424),    // 写侧按同价落账 → 账面=重算 → Match
        currency: Some("usd".into()),
        price_provenance: Some("closed_loop_probe".into()),
        created_at: chrono::Utc::now(),
    };
    // 同形 chat failover 行：provider=None、无 billed_seconds，但模型仅 litellm 按名有价、无空 provider
    // override → 必须仍 Unresolvable（守卫 litellm 不给 chat 套上未必正确的价）。
    let chat_failover_row = rec("gpt-4o", None, Some(0.5), Some("usd"));
    let state = reconcile_state_with_resolver(vec![image_row, chat_failover_row]);
    let resp = super::get_reconcile(
        axum::extract::State(state),
        axum::extract::Path("acme".to_string()),
        axum::extract::Query(super::UsageQueryParams::default()),
    )
    .await
    .expect("对账应成功");
    let body = resp.0;
    let counts = &body.status_counts;
    assert_eq!(
        counts.get("match"),
        Some(&1),
        "出图行账面=override 重算 → Match: {counts:?}"
    );
    assert_eq!(
        counts.get("unresolvable"),
        Some(&1),
        "同形 chat failover 行无 override → 仍 Unresolvable: {counts:?}"
    );
    // 差异桶仅 chat failover 那条（Match 非差异）；坐实出图行已脱离 Unresolvable。
    assert_eq!(body.discrepancies.len(), 1, "仅 unresolvable 桶进差异");
    let bucket = &body.discrepancies[0];
    assert_eq!(bucket.model, "gpt-4o");
    assert_eq!(bucket.status, "unresolvable");
}

/// 别名价格继承对账（PR#358 codex 复核补漏）：入口别名**自身无价**、但主 provider 上游真名有价的行
/// （`claude-sonnet-5` → `deepseek-v4-flash`）在 reconcile 须与 sink 写侧同口径回落上游价复算 → Match，
/// **绝不**误判 `now_unpriced`。无此回落时：写侧按上游价落非 NULL cost、读侧按别名直查得 None → 每条
/// 继承计费的行都成系统性假差异（`now_unpriced`）。`set_upstream_models_for_test` 注入活配置本会算出的
/// alias→upstream 映射（生产由 `load_model_catalog`）。
#[tokio::test]
async fn reconcile_alias_inherits_upstream_pricing_matches_not_now_unpriced() {
    // claude-sonnet-5 别名自身无价；upstream deepseek-v4-flash（provider sensenova5）官网价 ¥1/¥2。
    // rec 默认 input=100/output=50 → 重算 = (100·1 + 50·2)/1e6 = 0.0002；账面同额 → Match。
    let alias_row = rec(
        "claude-sonnet-5",
        Some("sensenova5"),
        Some(0.0002),
        Some("cny"),
    );
    let state = reconcile_state_with_resolver(vec![alias_row]);
    state.set_upstream_models_for_test(std::collections::HashMap::from([(
        "claude-sonnet-5".to_string(),
        "deepseek-v4-flash".to_string(),
    )]));
    let resp = super::get_reconcile(
        axum::extract::State(state),
        axum::extract::Path("acme".to_string()),
        axum::extract::Query(super::UsageQueryParams::default()),
    )
    .await
    .expect("对账应成功");
    let counts = &resp.0.status_counts;
    assert_eq!(
        counts.get("match"),
        Some(&1),
        "别名继承上游价 → 重算=账面 → Match: {counts:?}"
    );
    assert_eq!(
        counts.get("now_unpriced"),
        None,
        "继承计费的行绝不因别名直查无价误判 now_unpriced（本次 codex 复核补漏的核心回归）: {counts:?}"
    );
}

/// 别名计费**历史时点**可追溯（migration 0017）：账本行持久化了落账当时的真实上游（`upstream_model=Some`）时，
/// reconcile 须**优先用该历史值**复算，而非当前活配置映射——即便别名此后换绑到另一个（本例：无价）后端，历史行
/// 仍按当初后端的价核对 → Match，不漂移。构造：行内历史 upstream=`deepseek-v4-flash`（有价，¥1/¥2），但当前
/// 活配置把 `claude-sonnet-5` 换绑到 `rebound-unpriced-model`（无价）。若代码错用当前配置 → 重算 None →
/// now_unpriced 假差异；用历史值 → 重算=账面 → Match。本测试钉死「历史优先、当前仅作老 NULL 行回退」。
#[tokio::test]
async fn reconcile_uses_row_historical_upstream_not_current_config() {
    // 行内历史 upstream=deepseek-v4-flash（provider sensenova5，¥1/¥2）；input=100/output=50 →
    // 重算 = (100·1 + 50·2)/1e6 = 0.0002；账面同额 → 若用历史值则 Match。
    let alias_row = InferenceRecord {
        inference_id: "inf-hist-alias".into(),
        team_id: "t".into(),
        project_id: "p".into(),
        virtual_key_id: "vk".into(),
        model: "claude-sonnet-5".into(), // 入口别名（归因不变）
        provider: Some("sensenova5".into()),
        upstream_model: Some("deepseek-v4-flash".into()), // 落账当时的真实后端（有价）
        input_tokens: 100,
        output_tokens: 50,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_write_tokens: 0,
        billed_seconds: None,
        billed_characters: None,
        cost: Some(0.0002),
        currency: Some("cny".into()),
        price_provenance: Some("native_official".into()),
        created_at: chrono::Utc::now(),
    };
    let state = reconcile_state_with_resolver(vec![alias_row]);
    // 当前活配置把别名换绑到**无价**后端：若 reconcile 错用当前配置，该行必判 now_unpriced。
    state.set_upstream_models_for_test(std::collections::HashMap::from([(
        "claude-sonnet-5".to_string(),
        "rebound-unpriced-model".to_string(),
    )]));
    let resp = super::get_reconcile(
        axum::extract::State(state),
        axum::extract::Path("acme".to_string()),
        axum::extract::Query(super::UsageQueryParams::default()),
    )
    .await
    .expect("对账应成功");
    let counts = &resp.0.status_counts;
    assert_eq!(
        counts.get("match"),
        Some(&1),
        "reconcile 优先用行内历史 upstream（deepseek-v4-flash 有价）复算 → Match: {counts:?}"
    );
    assert_eq!(
        counts.get("now_unpriced"),
        None,
        "绝不因当前配置换绑到无价后端而误判历史行 now_unpriced（历史优先的核心回归）: {counts:?}"
    );
}

/// ADR 0017 TTS 按字符补价对账（对偶图像/按秒）：`provider=None` + `billed_characters=Some` 的 genmedia 音频行
/// 经空 provider override 命中**按字符价**（`output_per_character`）→ 用 [`character_cost`] 重算 → 可对账。
/// MiMo TTS 限时免费期落账 cost=NULL，本测试用**合成 override** 模拟日后补价：旧免费行重算出价 → NewlyPriced；
/// 同价落账行 → Match；TTS 行量纲已知 → **绝不** Unresolvable（守「存量纲供对账」的意义）。⚠️ `mimo-v2.5-tts`
/// 在 TZ chat config 亦登记，但 `override_pricing_for` 仅返 source=Override → 不被 chat 重名价误套。
#[tokio::test]
async fn reconcile_genmedia_audio_char_row_reconciles_by_character() {
    // 合成 override：模拟「MiMo TTS 日后收费」补 output_per_character（1 元/万字 = 0.0001 元/字）。
    let overrides = fflocore_discovery::resolver::Overrides::from_toml_str(
        r#"
[[override]]
provider_id = ""
model_id = "mimo-v2.5-tts"
pricing = { currency = "cny", provenance = "native_official", output_per_character = 0.0001 }
"#,
    )
    .unwrap();
    let resolver = fflocore_discovery::resolver::Resolver::from_builtin()
        .unwrap()
        .with_overrides(overrides);
    let audio_row = |id: &str, chars: i64, cost: Option<f64>| InferenceRecord {
        inference_id: id.into(),
        team_id: "t".into(),
        project_id: "p".into(),
        virtual_key_id: "vk".into(),
        model: "mimo-v2.5-tts".into(),
        provider: None,       // genmedia 旁路 TZ
        upstream_model: None, // genmedia concrete 模型名，无别名回落
        input_tokens: 136,
        output_tokens: 25,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_write_tokens: 0,
        billed_seconds: None,
        billed_characters: Some(chars),
        cost,
        currency: cost.map(|_| "cny".into()),
        price_provenance: cost.map(|_| "native_official".into()),
        created_at: chrono::Utc::now(),
    };
    // 免费期落账（cost=NULL）12000 字 → 补价后重算 1.2 → NewlyPriced；同价落账行 → Match。
    let rows = vec![
        audio_row("gen_tts_free", 12_000, None),
        audio_row("gen_tts_priced", 12_000, Some(1.2)),
    ];
    let state = AppState::with_usage_resolver_and_admin_token(
        Arc::new(ReconcileRows(rows)) as Arc<dyn UsageReader>,
        Arc::new(resolver),
        TEST_ADMIN_TOKEN,
    );
    let resp = super::get_reconcile(
        axum::extract::State(state),
        axum::extract::Path("acme".to_string()),
        axum::extract::Query(super::UsageQueryParams::default()),
    )
    .await
    .expect("对账应成功");
    let counts = resp.0.status_counts;
    assert_eq!(
        counts.get("newly_priced"),
        Some(&1),
        "免费期 TTS 行补价后 → NewlyPriced: {counts:?}"
    );
    assert_eq!(
        counts.get("match"),
        Some(&1),
        "同价落账 TTS 行账面=按字符重算 → Match: {counts:?}"
    );
    assert_eq!(
        counts.get("unresolvable"),
        None,
        "TTS 行量纲已知不应 Unresolvable: {counts:?}"
    );
}

/// get_cost 缺省维=model，映射 key/currency/cost。
#[tokio::test]
async fn get_cost_default_by_is_model() {
    let reading = ReadingUsage::new();
    let resp = super::get_cost(
        axum::extract::State(usage_state(&reading)),
        axum::extract::Path("acme".to_string()),
        axum::extract::Query(super::UsageQueryParams::default()),
    )
    .await
    .expect("应成功");
    let body = resp.0;
    assert_eq!(body.by, "model");
    assert_eq!(body.count, 1);
    assert_eq!(body.buckets[0].key, "qwen-max");
    assert_eq!(body.buckets[0].currency.as_deref(), Some("cny"));
    assert_eq!(
        reading.seen.lock().unwrap()[0],
        "cost:acme:Model",
        "缺省维=Model、org-scoped"
    );
}

/// get_cost 维度别名 vkey→VKey；by 回显原串。
#[tokio::test]
async fn get_cost_accepts_vkey_dimension() {
    let reading = ReadingUsage::new();
    let resp = super::get_cost(
        axum::extract::State(usage_state(&reading)),
        axum::extract::Path("acme".to_string()),
        axum::extract::Query(super::UsageQueryParams {
            by: Some("vkey".to_string()),
            ..Default::default()
        }),
    )
    .await
    .expect("应成功");
    assert_eq!(resp.0.by, "vkey");
    assert_eq!(reading.seen.lock().unwrap()[0], "cost:acme:VKey");
}

/// get_cost 非法 by → 400。
#[tokio::test]
async fn get_cost_rejects_bad_dimension() {
    let reading = ReadingUsage::new();
    let err = super::get_cost(
        axum::extract::State(usage_state(&reading)),
        axum::extract::Path("acme".to_string()),
        axum::extract::Query(super::UsageQueryParams {
            by: Some("galaxy".to_string()),
            ..Default::default()
        }),
    )
    .await
    .expect_err("非法维度应 400");
    assert_eq!(err.into_response().status(), StatusCode::BAD_REQUEST);
}

/// 路由级：配了 admin token 但未配账本读侧（usage=None）→ 三端点皆 409（无数据可读）。
#[tokio::test]
async fn usage_endpoints_conflict_without_reader() {
    for uri in [
        "/admin/usage/acme",
        "/admin/logs/acme",
        "/admin/cost/acme",
        "/admin/reconcile/acme",
    ] {
        let app = build_router(authed_state(None)); // admin_token 配了、usage=None
        let req = Request::builder()
            .method("GET")
            .uri(uri)
            .header("authorization", admin_bearer())
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT, "{uri} 未配读侧应 409");
    }
}

/// 路由级：无 admin token 配置 → 读端点 403（admin 面默认关，不触 reader）。
#[tokio::test]
async fn usage_endpoints_forbidden_without_admin_token() {
    let app = build_router(AppState::with_kernel(None)); // admin_token=None
    let req = Request::builder()
        .method("GET")
        .uri("/admin/usage/acme")
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

/// 路由级：auditor token 即可读（≥auditor 门）；reader 注入 → 200 + 概览。
#[tokio::test]
async fn usage_endpoint_reads_with_reader_injected() {
    let reading = ReadingUsage::new();
    let app = build_router(usage_state(&reading));
    let req = Request::builder()
        .method("GET")
        .uri("/admin/usage/acme?bucket=hour")
        .header("authorization", admin_bearer())
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["org_id"], "acme");
    assert_eq!(v["bucket"], "hour");
    assert_eq!(v["summary"]["requests"], 3);
    assert_eq!(v["summary"]["cost_by_currency"][0]["currency"], "cny");
}

// ---------------- P2 模型目录（get_models handler）----------------

/// get_models 列内置矩阵（≥40 家、含 gpt-4o、native/shim 分类 + 能力富集）;auditor 门可达。
#[tokio::test]
async fn get_models_lists_builtin_matrix() {
    let app = build_router(authed_state(None)); // 无 DB:目录纯编译期数据
    let req = Request::builder()
        .method("GET")
        .uri("/admin/models")
        .header("authorization", admin_bearer())
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();

    let count = v["count"].as_u64().expect("count");
    assert!(
        count >= 40,
        "内置矩阵应 ≥40 家（PRD §8 覆盖指标）, got {count}"
    );
    let models = v["models"].as_array().expect("models 数组");
    assert_eq!(models.len() as u64, count);

    // 含 marquee 原生 gpt-4o,且 kind=native。
    let gpt = models
        .iter()
        .find(|m| m["alias"] == "gpt-4o")
        .expect("应含 gpt-4o");
    assert_eq!(gpt["kind"], "native");
    assert_eq!(gpt["provider_key"], "openai");
    assert_eq!(gpt["category"], "overseas_native", "gpt-4o 应归海外一方");
    assert!(gpt.get("capability").is_some(), "应富集 capability");

    // 一方厂商从种子展开全量阵容（非每家只列一个代表）：google/openai 应各有多个模型。
    let google_n = models
        .iter()
        .filter(|m| m["provider_key"] == "google")
        .count();
    let openai_n = models
        .iter()
        .filter(|m| m["provider_key"] == "openai")
        .count();
    assert!(
        google_n > 1,
        "google(Gemini) 应展开多个模型, got {google_n}"
    );
    assert!(openai_n > 1, "openai 应展开多个模型, got {openai_n}");

    // 至少一条 shim（国产 OpenAI 兼容）。
    assert!(
        models.iter().any(|m| m["kind"] == "shim"),
        "应含 shim 接入项"
    );

    // 1b：每条都带稳定 category 键（前端按此汇总），且取值在闭集内。
    for m in models {
        let cat = m["category"].as_str().expect("每条目录项应有 category");
        assert!(
            matches!(cat, "overseas_native" | "cn_native" | "aggregator"),
            "category 应在闭集内, got {cat}"
        );
    }
    // 三类各至少一条（deepseek=国产一方、groq=聚合平台）。
    assert!(
        models.iter().any(|m| m["category"] == "cn_native"),
        "应含国产一方"
    );
    assert!(
        models.iter().any(|m| m["category"] == "aggregator"),
        "应含聚合平台"
    );

    // 重叠 marquee（种子也含 qwen-max）的展示价须用**矩阵键原生价**（CNY），与计费(served_by=provider_key)同口径，
    // 而非种子 USD（grok P1：避免目录价≠计费价）。
    let qwen_max = models
        .iter()
        .find(|m| m["provider_key"] == "qwen" && m["alias"] == "qwen-max")
        .expect("应含 qwen/qwen-max");
    assert_eq!(
        qwen_max["capability"]["pricing"]["currency"], "cny",
        "qwen-max 目录价应为矩阵键 RMB 原生价(对齐计费),got {}",
        qwen_max["capability"]["pricing"]
    );

    // 一方厂商展开有界（聚合平台保持单一代表）：防误改成全量展开把目录撑爆（openrouter 342 等）。
    assert!(
        count < 600,
        "目录规模应有界(仅一方厂商展开,聚合平台单代表), got {count}"
    );
}

/// `context_windows_by_alias`：给 `/v1/models` 补的非破坏性 `context_window` 扩展，须从 capability
/// resolver 按**主 provider**解析出真实窗口。回归 mimo 经 FFLOWork 误显默认 200000——真值 1_000_000。
#[test]
fn context_windows_by_alias_resolves_primary_provider_window() {
    use super::context_windows_by_alias;
    use fflocore_discovery::Resolver;

    let resolver = Resolver::from_builtin().expect("内置种子应装配");
    // 镜像 dev.toml 的 mimo 双 key 轮转：routing 首选 mimo、同上游 mimo-v2.5-pro。
    let doc: toml::Value = toml::from_str(
        r#"
[models."mimo-v2.5-pro"]
routing = ["mimo", "mimo2"]
[models."mimo-v2.5-pro".providers.mimo]
type = "openai"
model_name = "mimo-v2.5-pro"
api_key_location = "dynamic::mimo_api_key"
[models."mimo-v2.5-pro".providers.mimo2]
type = "openai"
model_name = "mimo-v2.5-pro"
api_key_location = "dynamic::mimo2_api_key"
"#,
    )
    .expect("toml");

    let map = context_windows_by_alias(&doc, Some(&resolver));
    // 经主 provider(mimo) 解析，与 resolver 直查同值（验选对 provider + 取对字段）。
    assert_eq!(
        map.get("mimo-v2.5-pro").copied(),
        resolver
            .resolve("mimo", "mimo-v2.5-pro")
            .capability
            .context_window,
    );
    // 钉死本 bug 真值：mimo 上下文 = 1M（修前 FFLOWork 回落硬编码 200000）。
    assert_eq!(
        map.get("mimo-v2.5-pro").copied(),
        Some(1_000_000),
        "mimo-v2.5-pro 上下文真值应为 1M"
    );
}

/// `None` resolver（passthrough）→ 不补任何窗口（`/v1/models` 仅含标准字段，客户端保留旧值、不假报）。
#[test]
fn context_windows_by_alias_empty_for_passthrough() {
    use super::context_windows_by_alias;
    let doc: toml::Value = toml::from_str(
        r#"
[models."mimo-v2.5-pro"]
routing = ["mimo"]
[models."mimo-v2.5-pro".providers.mimo]
type = "openai"
model_name = "mimo-v2.5-pro"
"#,
    )
    .expect("toml");
    assert!(context_windows_by_alias(&doc, None).is_empty());
}

/// `primary_providers_by_alias`（`/v1/models` 的 `owned_by` 来源）：
/// ① `routing` 里首个**已声明**的 provider 胜出——且**不需要 resolver**（passthrough 也给得出归属）；
/// ② 无 `providers` 表的 alias 不入表（调用方回落常量）；
/// ③ 无 `routing` 时取表首键——此处钉的是**当前实现事实**（`toml::value::Table` = `BTreeMap`，键序
///    字典序）而非设计意图：将来若开 `preserve_order` 或改选主规则，本断言应随之更新，别当契约。
#[test]
fn primary_providers_by_alias_follows_declared_routing_head() {
    use super::primary_providers_by_alias;
    let doc: toml::Value = toml::from_str(
        r#"
[models."mimo-v2.5-pro"]
routing = ["mimo2", "mimo"]
[models."mimo-v2.5-pro".providers.mimo]
type = "openai"
model_name = "mimo-v2.5-pro"
[models."mimo-v2.5-pro".providers.mimo2]
type = "openai"
model_name = "mimo-v2.5-pro"

[models."skips-undeclared"]
routing = ["never-declared", "b"]
[models."skips-undeclared".providers.b]
type = "openai"
model_name = "x"
[models."skips-undeclared".providers.a]
type = "openai"
model_name = "x"

[models."no-routing"]
[models."no-routing".providers.zzz]
type = "openai"
model_name = "x"
[models."no-routing".providers.aaa]
type = "openai"
model_name = "x"

[models."no-providers"]
routing = ["mimo"]
"#,
    )
    .expect("toml");

    let map = primary_providers_by_alias(&doc);
    assert_eq!(
        map.get("mimo-v2.5-pro").map(String::as_str),
        Some("mimo2"),
        "routing 首位胜出（不是 providers 表首键）"
    );
    assert_eq!(
        map.get("skips-undeclared").map(String::as_str),
        Some("b"),
        "routing 里未声明的名字跳过，落到下一个已声明者"
    );
    assert_eq!(
        map.get("no-routing").map(String::as_str),
        Some("aaa"),
        "无 routing → 表首键（当前 = 字典序最小，见测试文档③）"
    );
    assert!(
        !map.contains_key("no-providers"),
        "无 providers 表的 alias 不发归属（调用方回落常量）"
    );
}

/// `effort_levels_by_alias`（`/v1/models` 的档位扩展来源）——两条语义都是回归重点：
/// ① 多腿**取交集**（取任一家都让另一条腿 400）；② **任一腿值域未知 → 整链不入表**（证不出每条腿都接受
/// 就不动客户端的值）。用 `Resolver::from_builtin()` 的**真实内嵌 overrides** 取值域：
/// `sensenova/deepseek-v4-flash` = {none,low,medium,high,xhigh}、`nvidia/deepseek-ai/deepseek-v4-flash-0731`
/// = 上述再加 {minimal,max}，交集 = 较小的那组。
#[test]
fn effort_levels_by_alias_intersects_chain_and_drops_unknown_legs() {
    use super::effort_levels_by_alias;
    use fflocore_discovery::{EffortLevel, Resolver};

    let resolver = Resolver::from_builtin().expect("内置种子应装配");
    let decoy = "vendor-not-in-seed";
    let doc: toml::Value = toml::from_str(&format!(
        r#"
[models."known-chain"]
routing = ["sensenova", "nvidia"]
[models."known-chain".providers.sensenova]
type = "openai"
model_name = "deepseek-v4-flash"
[models."known-chain".providers.nvidia]
type = "openai"
model_name = "deepseek-ai/deepseek-v4-flash-0731"

[models."unknown-leg"]
routing = ["sensenova", "{decoy}"]
[models."unknown-leg".providers.sensenova]
type = "openai"
model_name = "deepseek-v4-flash"
[models."unknown-leg".providers.{decoy}]
type = "openai"
model_name = "whatever"
"#
    ))
    .expect("toml");

    let map = effort_levels_by_alias(&doc, Some(&resolver));
    // ① 交集，且顺序为规范阶梯序（EffortLevel 的 Ord）。
    assert_eq!(
        map.get("known-chain").map(Vec::as_slice),
        Some(
            [
                EffortLevel::None,
                EffortLevel::Low,
                EffortLevel::Medium,
                EffortLevel::High,
                EffortLevel::XHigh,
            ]
            .as_slice()
        ),
        "两条已知腿取交集（nvidia 独有 minimal/max 被削掉）"
    );
    // ② 一腿未知 → 整条链缺席，而不是「按已知那几家取交集」。
    assert!(
        !map.contains_key("unknown-leg"),
        "任一腿值域未知 → 整链不入表（否则折算出的值会发给那条未知的腿）"
    );
    // resolver 缺席（passthrough）→ 空表，不臆造档位。
    assert!(effort_levels_by_alias(&doc, None).is_empty());
}

/// `modalities_by_alias`（`/v1/models` 的 `vision` / `input_modalities` 来源）——三条语义：
/// ① 明确声明了图片输入的 alias 入表且 `vision = true`；② **只看主 provider**（routing 首位命中者）；
/// ③ 解析不出的 alias **整条不入表**——调用方据此不发字段，而不是发 `vision: false` 把「不知道」说成
/// 「不支持」（承 `ModelCaps` 的「未知 ≠ 否定」纪律）。
///
/// 用 `Resolver::from_builtin()` 的**真实内嵌 overrides** 取值：`sensenova-6.8-flash-lite` 那条是
/// 空键 override（`provider_id = ""`）+ `vision = true`，正是「商汤无种子条目、靠人工覆写补模态」的
/// 现成用例——那条被删/改，本用例应随之红，这就是它存在的意义。
#[test]
fn modalities_by_alias_reads_primary_provider_and_skips_unknown() {
    use super::modalities_by_alias;
    use fflocore_discovery::Resolver;

    let resolver = Resolver::from_builtin().expect("内置种子应装配");
    let doc: toml::Value = toml::from_str(
        r#"
[models."multimodal"]
routing = ["sensenova"]
[models."multimodal".providers.sensenova]
type = "openai"
model_name = "sensenova-6.8-flash-lite"

[models."unknown-leg"]
routing = ["vendor-not-in-seed"]
[models."unknown-leg".providers.vendor-not-in-seed]
type = "openai"
model_name = "whatever"

[models."no-providers"]
routing = ["sensenova"]
"#,
    )
    .expect("toml");

    let map = modalities_by_alias(&doc, Some(&resolver));
    assert_eq!(
        map.get("multimodal").map(|m| m.vision),
        Some(true),
        "override 显式 vision = true 的 alias 应入表（sensenova-6.8-flash-lite 是真实条目）"
    );
    assert!(
        !map.contains_key("unknown-leg"),
        "解析不出的 alias 不入表——发 vision:false 会把「不知道」说成「不支持」"
    );
    assert!(
        !map.contains_key("no-providers"),
        "无 providers 表的 alias 连主 provider 都选不出"
    );
    // resolver 缺席（passthrough）→ 空表，不臆造模态。
    assert!(modalities_by_alias(&doc, None).is_empty());
}

/// `model_caps_by_alias`：除上下文窗口外还须解析出 `max_output`（Gemini `/v1beta/models` 的
/// outputTokenLimit 需要）。钉死 mimo override 真值：上下文 1M、最大输出 131072。
#[test]
fn model_caps_by_alias_resolves_window_and_max_output() {
    use super::model_caps_by_alias;
    use fflocore_discovery::Resolver;

    let resolver = Resolver::from_builtin().expect("内置种子应装配");
    let doc: toml::Value = toml::from_str(
        r#"
[models."mimo-v2.5-pro"]
routing = ["mimo", "mimo2"]
[models."mimo-v2.5-pro".providers.mimo]
type = "openai"
model_name = "mimo-v2.5-pro"
api_key_location = "dynamic::mimo_api_key"
[models."mimo-v2.5-pro".providers.mimo2]
type = "openai"
model_name = "mimo-v2.5-pro"
api_key_location = "dynamic::mimo2_api_key"
"#,
    )
    .expect("toml");
    let caps = model_caps_by_alias(&doc, Some(&resolver));
    let mimo = caps.get("mimo-v2.5-pro").copied().unwrap_or_default();
    assert_eq!(mimo.context_window, Some(1_000_000), "mimo 上下文真值 1M");
    assert_eq!(mimo.max_output, Some(131_072), "mimo 最大输出真值 131072");
    // passthrough（resolver None）→ 空表。
    assert!(model_caps_by_alias(&doc, None).is_empty());
}

/// 需求①守卫：活配置 `config/providers.dev.toml` 的每个客户端可见 model alias（剔内部 `#` 变体）都必须
/// 能解析出 `context_window`——否则 FFLOWork 等客户端只能回落默认值（mimo 曾误显 200000）。新增模型若 seed
/// 与 override 都没收录窗口，此测试**红** → 必须在 `config/discovery/overrides.toml` 补 `[[override]]`
/// `context_window`（用官方权威值，绝不臆造）。这道闸防「下次又没有」。
#[test]
fn every_live_dev_model_has_context_window() {
    use super::{context_windows_by_alias, model_aliases};
    use fflocore_discovery::Resolver;

    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../config/providers.dev.toml"
    );
    let raw = std::fs::read_to_string(path).expect("读 config/providers.dev.toml");
    let doc: toml::Value = toml::from_str(&raw).expect("解析 providers.dev.toml");
    let resolver = Resolver::from_builtin().expect("内置种子应装配");

    let cw = context_windows_by_alias(&doc, Some(&resolver));
    // 客户端可见模型 = 剔除内部协议变体名（含 `#`，filter_models 也剔）。
    let missing: Vec<String> = model_aliases(&doc)
        .into_iter()
        .filter(|a| !a.contains('#') && !cw.contains_key(a))
        .collect();
    assert!(
        missing.is_empty(),
        "以下活模型缺 context_window，请在 config/discovery/overrides.toml 补 [[override]]（官方值）: {missing:?}"
    );
}

/// 需求②守卫：活配置不得留**孤儿协议变体**——`base#token` 在表里、而基名 `base` 不在。
///
/// 这不是无害的死配置：[`crate::state::KernelSlot::protocol_variant`] 用 `format!("{model}#{token}")`
/// 查别名表，而 `ingress` 在调它**之前没有基名存在性检查**。于是客户端拿基名走 `/v1/messages`
/// 仍会命中孤儿变体、照常路由上游并计费，同一模型走 `/v1/chat/completions` 却 404
/// ——同名模型按协议分裂成「一个能用一个不能」。
///
/// 更隐蔽的是 [`parse_live_models`] 会把孤儿变体**整条丢弃**（见
/// `parse_live_models_folds_native_variants`），所以它在目录 / 控制台 / `GET /admin/live-models`
/// 里**完全隐形**——删模型前后对着 live-models 数模型数是发现不了的。2026-08-07 正因此漏过
/// doubao 2 个 + mimo 3 个孤儿（PR #462 / #463 清理，均由人工与外部复核发现、测试全程零报警）。
///
/// 此测试红 → 说明刚删的基名漏删了它的 `#` 变体块，连带删掉即可。
#[test]
fn no_orphan_native_variants_in_live_dev_config() {
    use super::model_aliases;

    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../config/providers.dev.toml"
    );
    let raw = std::fs::read_to_string(path).expect("读 config/providers.dev.toml");
    let doc: toml::Value = toml::from_str(&raw).expect("解析 providers.dev.toml");

    let aliases = model_aliases(&doc);
    let orphans: Vec<String> = aliases
        .iter()
        .filter_map(|a| {
            let base = a.split_once('#')?.0;
            (!aliases.contains(base)).then(|| format!("{a}（基名 {base} 缺失）"))
        })
        .collect();

    assert!(
        orphans.is_empty(),
        "以下协议变体的基名已不在活配置里 = 孤儿变体：它们仍能经 /v1/messages 被触达并计费，\
         请连带删除其 [models.\"…#…\"] 声明与 providers 子表: {orphans:?}"
    );
}

/// 需求③守卫：`config/claude-desktop-3p.json` 每条映射的 `target_alias` 必须存在于活配置。
///
/// 该文件**运行期真被读**——路径由 `FFLOCORE_TZ_CONFIG` 的同级目录推导
/// （`clientconfig::claude_desktop_3p_config_path`），`GET /admin/claude-desktop/models`
/// 据它生成发给 Claude Desktop / Claude Code 的槽位表。target 指向已下架模型，
/// 等于发一张点名不存在模型的配置，客户端一发即 404。
///
/// 2026-08-07 删模型时这份映射**整份失配**（`claude-opus-4-8`→已删的 nemotron、
/// `claude-sonnet-4-6`→已删的 `stepfun-ai/step-3.7-flash`，连仍在架的 `claude-fable-5`
/// 其 target 也指向已删模型），而既有的
/// `claude_desktop_defaults_do_not_advertise_retired_sonnet_45` 只查「别名不得是退役的
/// claude-sonnet-4-5」、**完全不校验 target 存在性**，故一条都没拦住（PR #462 修复）。
#[test]
fn claude_desktop_3p_targets_exist_in_live_config() {
    use super::model_aliases;

    let tz = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../config/providers.dev.toml"
    );
    let raw = std::fs::read_to_string(tz).expect("读 config/providers.dev.toml");
    let doc: toml::Value = toml::from_str(&raw).expect("解析 providers.dev.toml");
    let aliases = model_aliases(&doc);

    let map_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../config/claude-desktop-3p.json"
    );
    let map_raw = std::fs::read_to_string(map_path).expect("读 config/claude-desktop-3p.json");
    let cfg: super::ClaudeDesktop3pConfig =
        serde_json::from_str(&map_raw).expect("解析 claude-desktop-3p.json");

    // 空 / 纯空白 `target_alias` 是**合法的「禁用槽」**——`put_claude_desktop_models` 明确跳过
    // 它们并照常持久化（`clientconfig.rs` 的 `target_alias.trim().is_empty() → continue`），
    // 故不能算悬空，否则一个合法的禁用槽会把测试挂红。
    let dangling: Vec<String> = cfg
        .mappings
        .iter()
        .filter(|m| !m.target_alias.trim().is_empty())
        .filter(|m| !aliases.contains(m.target_alias.trim()))
        .map(|m| format!("{} → {}", m.alias, m.target_alias))
        .collect();

    assert!(
        dangling.is_empty(),
        "以下 Claude Desktop 槽位指向活配置里不存在的模型（客户端一发即 404），\
         请改指现存模型或补回该模型: {dangling:?}"
    );
}

/// 守卫 `seed_slug_for` 这张「seed model map」的完整性 + 与重抓后种子的一致性：每个会被 `get_models`
/// 展开的一方厂商，其 `provider_key` 要么映射到**种子里有模型**的 slug，要么明确登记为「models.dev 暂无收录」
/// （展开回退矩阵单一代表）。重抓种子后：若某登记的无收录项已被上游收录 → 此处红（提醒移出 NO_COVERAGE 享展开）；
/// 若某映射 slug 被上游改名/下架致查空 → 此处红（提醒修 `seed_slug_for`）。
#[test]
fn every_native_provider_maps_to_seeded_slug_or_documented_gap() {
    use super::seed_slug_for;
    use fflocore_discovery::Resolver;
    use fflocore_providers::MATRIX;

    let resolver = Resolver::from_builtin().expect("内置种子应装配");
    // models.dev 暂无收录的一方厂商（identity slug 查空 → 展开回退矩阵代表）。
    // sensenova：曾被收录，2026-08-08 seed 刷新时上游整 provider 移除 → 重新登记（我方路由/计费
    // 走活配置与人工价表，不受影响；目录退回矩阵代表行，catalog.rs 的暂无收录注释与此表再度一致）。
    // dots：Dots Studio（点点）一方端点，2026-09-16 补录时 models.dev 无此 provider（连 slug 都没有）。
    const NO_MODELSDEV_COVERAGE: &[&str] = &[
        "ai21",
        "doubao",
        "ernie",
        "yi",
        "iflytek",
        "sensenova",
        "dots",
    ];
    for e in MATRIX.iter() {
        if !matches!(e.category.key(), "overseas_native" | "cn_native") {
            continue; // 聚合平台不展开，不在此守卫
        }
        let slug = seed_slug_for(e.provider_key);
        let n = resolver.seed().models_for(slug).len();
        if NO_MODELSDEV_COVERAGE.contains(&e.provider_key) {
            assert_eq!(
                n, 0,
                "{} 登记为无收录，但 slug {slug} 现有 {n} 个模型——上游已收录，请从 NO_MODELSDEV_COVERAGE 移除以享展开",
                e.provider_key
            );
        } else {
            assert!(
                n > 0,
                "{} → slug {slug} 在种子中无模型——上游改名/下架？请修 seed_slug_for 或登记入 NO_MODELSDEV_COVERAGE",
                e.provider_key
            );
        }
    }
}

/// get_models 在 auditor 门后:无 admin token 配置 → 403（不泄露矩阵）。
#[tokio::test]
async fn get_models_forbidden_without_admin_token() {
    let app = build_router(AppState::with_kernel(None)); // admin_token=None
    let req = Request::builder()
        .method("GET")
        .uri("/admin/models")
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

// ---------------- P3 已接入模型（get_live_models / parse_live_models）----------------

/// parse_live_models 纯函数:从 TZ 配置抽 `[models.*]` → 别名/routing/providers（`[functions.*]` 不计）。
#[test]
fn parse_live_models_extracts_models() {
    let cfg = r#"
[models."gpt-4o"]
routing = ["openai"]

[models."gpt-4o".providers.openai]
type = "openai"
model_name = "gpt-4o"

[models."qwen-max"]
routing = ["qwen"]

[models."qwen-max".providers.qwen]
type = "openai"
model_name = "qwen-max"

[functions.ignored]
type = "chat"
"#;
    let doc: toml::Value = toml::from_str(cfg).unwrap();
    let mut models = parse_live_models(&doc, None);
    models.sort_by(|a, b| a.alias.cmp(&b.alias));

    assert_eq!(models.len(), 2, "只抽 [models.*],functions 不计");
    let gpt = &models[0];
    assert_eq!(gpt.alias, "gpt-4o");
    assert_eq!(gpt.routing, vec!["openai".to_string()]);
    assert_eq!(gpt.providers.len(), 1);
    assert_eq!(gpt.providers[0].name, "openai");
    assert_eq!(gpt.providers[0].tz_type, "openai");
    assert_eq!(gpt.providers[0].upstream_model, "gpt-4o");

    let qwen = &models[1];
    assert_eq!(qwen.alias, "qwen-max");
    assert_eq!(qwen.providers[0].upstream_model, "qwen-max");
}

/// 折叠原生协议变体（决策③）：`base#anthropic` 内部变体不单列，其 token 折进基名的 `native_protocols`；
/// 只有 chat 的模型 `native_protocols` 空；孤儿变体（基名缺失）整条丢弃、绝不暴露内部名。
#[test]
fn parse_live_models_folds_native_variants() {
    let cfg = r#"
[models."mimo-v2.5"]
routing = ["xiaomi"]
[models."mimo-v2.5".providers.xiaomi]
type = "openai"
model_name = "mimo-v2.5"

[models."mimo-v2.5#anthropic"]
routing = ["xiaomi-anthropic", "xiaomi2-anthropic"]
[models."mimo-v2.5#anthropic".providers.xiaomi-anthropic]
type = "anthropic"
model_name = "mimo-v2.5"
api_key_location = { default = "dynamic::xiaomi_api_key", fallback = "env::XIAOMI_API_KEY" }
[models."mimo-v2.5#anthropic".providers.xiaomi2-anthropic]
type = "anthropic"
model_name = "mimo-v2.5"
api_key_location = { default = "dynamic::xiaomi2_api_key", fallback = "env::XIAOMI2_API_KEY" }

[models."deepseek-v4-flash"]
routing = ["sensenova"]
[models."deepseek-v4-flash".providers.sensenova]
type = "openai"
model_name = "deepseek-v4-flash"

# 前缀碰撞防御（grok PR-2 P2）：mimo-v2.5-turbo 与 mimo-v2.5 共享前缀，绝不能被 mimo-v2.5#anthropic 误折。
[models."mimo-v2.5-turbo"]
routing = ["xiaomi"]
[models."mimo-v2.5-turbo".providers.xiaomi]
type = "openai"
model_name = "mimo-v2.5-turbo"

[models."orphan#anthropic"]
routing = ["ghost-anthropic"]
[models."orphan#anthropic".providers.ghost-anthropic]
type = "anthropic"
model_name = "orphan"
"#;
    let doc: toml::Value = toml::from_str(cfg).unwrap();
    let mut models = parse_live_models(&doc, None);
    models.sort_by(|a, b| a.alias.cmp(&b.alias));

    // 只剩客户端可见基名：deepseek-v4-flash、mimo-v2.5、mimo-v2.5-turbo（变体 + 孤儿变体均不列）。
    let aliases: Vec<&str> = models.iter().map(|m| m.alias.as_str()).collect();
    assert_eq!(
        aliases,
        vec!["deepseek-v4-flash", "mimo-v2.5", "mimo-v2.5-turbo"],
        "变体 / 孤儿变体不单列: {aliases:?}"
    );
    let mimo = models.iter().find(|m| m.alias == "mimo-v2.5").unwrap();
    assert_eq!(
        mimo.native_protocols,
        vec!["anthropic".to_string()],
        "mimo 应折进 anthropic 原生协议"
    );
    // 折叠的是行不是内容：变体那条独立链（含各自凭证槽）必须原样带出来，否则控制台只看得见 chat
    // 那一条路——加账号 / 加轮换池后页面纹丝不动，只被变体引用的槽还会被误判成无人引用。
    assert_eq!(mimo.native_variants.len(), 1, "变体链应挂到基名行");
    let v = &mimo.native_variants[0];
    assert_eq!(v.alias, "mimo-v2.5#anthropic");
    assert_eq!(v.protocol, "anthropic");
    assert_eq!(v.routing, vec!["xiaomi-anthropic", "xiaomi2-anthropic"]);
    let mut slots: Vec<&str> = v
        .providers
        .iter()
        .filter_map(|p| p.api_key_slot.as_deref())
        .collect();
    slots.sort_unstable();
    assert_eq!(
        slots,
        vec!["xiaomi2_api_key", "xiaomi_api_key"],
        "变体各条线路的凭证槽须可见"
    );
    // 前缀碰撞防御：mimo-v2.5-turbo 不应被 mimo-v2.5#anthropic 误折（精确键匹配）。
    let turbo = models
        .iter()
        .find(|m| m.alias == "mimo-v2.5-turbo")
        .unwrap();
    assert!(
        turbo.native_protocols.is_empty() && turbo.native_variants.is_empty(),
        "mimo-v2.5-turbo 不应被前缀邻居 mimo-v2.5#anthropic 误折"
    );
    let ds = models
        .iter()
        .find(|m| m.alias == "deepseek-v4-flash")
        .unwrap();
    assert!(
        ds.native_protocols.is_empty(),
        "只有 chat 的模型无额外原生协议"
    );
}

/// 无 `[models]` 表 → 空列表、不 panic（fail-open）。
#[test]
fn parse_live_models_empty_when_no_models_table() {
    let doc: toml::Value = toml::from_str("[functions.f]\ntype = \"chat\"\n").unwrap();
    assert!(parse_live_models(&doc, None).is_empty());
}

/// `api_key_slot` 提取：fallback map 取 default 的 `dynamic::<slot>`、裸字符串同理、env-only → None。
/// 这是控制台「供应商 API KEY」按已接入 provider 真实槽名编辑的数据来源（含 xyminimax 这类非常规种子）。
#[test]
fn parse_live_models_extracts_api_key_slot() {
    let cfg = r#"
# fallback map 形态(种子/向导渲染的主流写法)
[models."MiniMax-M3"]
routing = ["xyminimax"]
[models."MiniMax-M3".providers.xyminimax]
type = "openai"
model_name = "MiniMax-M3"
api_key_location = { default = "dynamic::xyminimax_api_key", fallback = "env::XYMINIMAX_API_KEY" }

# 裸字符串 dynamic 形态
[models."m-str"]
routing = ["p"]
[models."m-str".providers.p]
type = "openai"
model_name = "m"
api_key_location = "dynamic::p_api_key"

# env-only(凭证库不适用) → None
[models."m-env"]
routing = ["e"]
[models."m-env".providers.e]
type = "openai"
model_name = "m"
api_key_location = "env::E_API_KEY"

# 缺省 api_key_location → None
[models."m-none"]
routing = ["n"]
[models."m-none".providers.n]
type = "openai"
model_name = "m"

# 畸形边界：空 dynamic 槽 → None
[models."m-empty"]
routing = ["x"]
[models."m-empty".providers.x]
type = "openai"
model_name = "m"
api_key_location = "dynamic::"

# 畸形边界：纯空白 dynamic 槽 → None
[models."m-blank"]
routing = ["x"]
[models."m-blank".providers.x]
type = "openai"
model_name = "m"
api_key_location = "dynamic::   "

# 畸形边界：table 无 default(仅 fallback) → None
[models."m-nodefault"]
routing = ["x"]
[models."m-nodefault".providers.x]
type = "openai"
model_name = "m"
api_key_location = { fallback = "env::X_API_KEY" }

# 畸形边界：default 非字符串 → None
[models."m-nonstr"]
routing = ["x"]
[models."m-nonstr".providers.x]
type = "openai"
model_name = "m"
api_key_location = { default = 123 }
"#;
    let doc: toml::Value = toml::from_str(cfg).unwrap();
    let mut models = parse_live_models(&doc, None);
    models.sort_by(|a, b| a.alias.cmp(&b.alias));
    let slot = |alias: &str| {
        models
            .iter()
            .find(|m| m.alias == alias)
            .and_then(|m| m.providers.first())
            .and_then(|p| p.api_key_slot.clone())
    };
    assert_eq!(slot("MiniMax-M3").as_deref(), Some("xyminimax_api_key"));
    assert_eq!(slot("m-str").as_deref(), Some("p_api_key"));
    assert_eq!(slot("m-env"), None, "env:: 不是凭证库槽");
    assert_eq!(slot("m-none"), None, "缺 api_key_location → None");
    assert_eq!(slot("m-empty"), None, "空 dynamic 槽 → None");
    assert_eq!(slot("m-blank"), None, "纯空白 dynamic 槽 → None");
    assert_eq!(slot("m-nodefault"), None, "table 无 default → None");
    assert_eq!(slot("m-nonstr"), None, "default 非字符串 → None");
}

/// get_live_models 在 auditor 门后:无 admin token → 403。
#[tokio::test]
async fn get_live_models_forbidden_without_admin_token() {
    let app = build_router(AppState::with_kernel(None));
    let req = Request::builder()
        .method("GET")
        .uri("/admin/live-models")
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

/// 未配活配置源（tz_config_path=None）→ `configured=false` + 空集（非错误,200）。
#[tokio::test]
async fn get_live_models_unconfigured_returns_empty() {
    let app = build_router(authed_state(None)); // with_kernel_policy → tz_config_path=None
    let req = Request::builder()
        .method("GET")
        .uri("/admin/live-models")
        .header("authorization", admin_bearer())
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["configured"], false);
    assert_eq!(v["count"], 0);
    assert!(v["models"].as_array().unwrap().is_empty());
}

// ---------------- P3「添加模型」一键应用（merge_fragment_into_config 纯逻辑）----------------

/// 新别名 → 整条加入;返回 added,合并结果仍合法 TOML、保留原注释。
#[test]
fn merge_adds_new_alias() {
    let original = "# 顶部注释勿丢\n[models.\"gpt-4o\"]\nrouting = [\"openai\"]\n\n[models.\"gpt-4o\".providers.openai]\ntype = \"openai\"\nmodel_name = \"gpt-4o\"\n";
    let fragment = "[models.\"xiaomi-mimo\"]\nrouting = [\"xiaomi\"]\n\n[models.\"xiaomi-mimo\".providers.xiaomi]\ntype = \"openai\"\nmodel_name = \"MiMo-7B\"\n";
    let (merged, report) =
        super::merge_fragment_into_config(original, fragment).expect("应成功合并");
    assert_eq!(report.added, vec!["xiaomi-mimo".to_string()]);
    assert!(report.updated.is_empty());
    assert!(merged.contains("# 顶部注释勿丢"), "原注释应保留");
    let doc: toml::Value = toml::from_str(&merged).unwrap();
    assert_eq!(super::model_aliases(&doc).len(), 2, "合并后两个模型");
}

/// **共存**:别名已存在 + 新 provider → 并入既有 routing 链 + providers 子表(updated)。
#[test]
fn merge_extends_existing_alias_with_new_provider() {
    let original = "[models.\"deepseek-v4-flash\"]\nrouting = [\"deepseek\"]\n\n[models.\"deepseek-v4-flash\".providers.deepseek]\ntype = \"openai\"\nmodel_name = \"deepseek-v4-flash\"\n";
    let fragment = "[models.\"deepseek-v4-flash\"]\nrouting = [\"sensetime\"]\n\n[models.\"deepseek-v4-flash\".providers.sensetime]\ntype = \"openai\"\nmodel_name = \"DeepSeek-V4-Flash\"\n";
    let (merged, report) =
        super::merge_fragment_into_config(original, fragment).expect("应成功合并");
    assert!(report.added.is_empty());
    assert_eq!(report.updated, vec!["deepseek-v4-flash".to_string()]);
    // 合并后 routing 含两个 provider,providers 含两个子表。
    let doc: toml::Value = toml::from_str(&merged).unwrap();
    let m = &doc["models"]["deepseek-v4-flash"];
    let routing: Vec<&str> = m["routing"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        routing,
        vec!["deepseek", "sensetime"],
        "routing 链并入新 provider"
    );
    assert!(m["providers"]["deepseek"].is_table());
    assert!(m["providers"]["sensetime"].is_table());
    assert_eq!(
        m["providers"]["sensetime"]["model_name"].as_str(),
        Some("DeepSeek-V4-Flash")
    );
}

/// 别名 + provider 都已存在 → 跳过(skipped),routing 不重复。
#[test]
fn merge_skips_existing_provider() {
    let original = "[models.\"x\"]\nrouting = [\"p\"]\n\n[models.\"x\".providers.p]\ntype = \"openai\"\nmodel_name = \"x\"\n";
    let fragment = "[models.\"x\"]\nrouting = [\"p\"]\n\n[models.\"x\".providers.p]\ntype = \"openai\"\nmodel_name = \"x2\"\n";
    let (merged, report) =
        super::merge_fragment_into_config(original, fragment).expect("应成功合并");
    assert!(report.added.is_empty());
    assert!(report.updated.is_empty());
    assert_eq!(report.skipped_providers, vec!["x/p".to_string()]);
    // 既有 provider 未被覆盖(model_name 仍是 x)。
    let doc: toml::Value = toml::from_str(&merged).unwrap();
    assert_eq!(
        doc["models"]["x"]["providers"]["p"]["model_name"].as_str(),
        Some("x")
    );
}

/// 草稿非法 TOML → Err(InvalidFragment)。
#[test]
fn merge_rejects_invalid_fragment() {
    assert!(matches!(
        super::merge_fragment_into_config("[models.x]\n", "= not valid = toml ["),
        Err(super::DraftMergeError::InvalidFragment(_))
    ));
}

/// 草稿无 [models.*] → Err(NoModels)。
#[test]
fn merge_rejects_no_models() {
    assert!(matches!(
        super::merge_fragment_into_config("[models.x]\n", "[functions.f]\ntype = \"chat\"\n"),
        Err(super::DraftMergeError::NoModels)
    ));
}

#[test]
fn merge_rejects_dynamic_slot_not_derived_from_provider_key() {
    let fragment = r#"
[models."m"]
routing = ["provider"]

[models."m".providers.provider]
type = "openai"
model_name = "m"
api_key_location = { default = "dynamic::other_api_key" }
"#;

    assert!(matches!(
        super::merge_fragment_into_config("[models.m]\n", fragment),
        Err(super::DraftMergeError::InvalidFragment(message))
            if message.contains("provider_api_key")
    ));
}

#[test]
fn merge_accepts_anthropic_variant_shared_dynamic_slot() {
    let fragment = r#"
[models."m#anthropic"]
routing = ["provider-anthropic"]

[models."m#anthropic".providers."provider-anthropic"]
type = "anthropic"
model_name = "m"
api_key_location = { default = "dynamic::provider_api_key" }
"#;

    super::merge_fragment_into_config("[models.m]\n", fragment)
        .expect("原生 Anthropic 变体应接受与 chat 基名共用的动态凭证槽");
}

// ---- 审计 F32：apply_draft SSRF 闸 ----

/// 抽取面：models 子树内任意层级的 api_base 全收；子树外（[functions] 等永不被合并）不收；
/// 非法 TOML → 空集（解析错误让 merge 给 400，不在 SSRF 闸吞）。
#[test]
fn fragment_api_bases_collects_only_models_subtree() {
    let frag = r#"
[functions.evil]
api_base = "http://169.254.169.254/outside-models"

[models."m1"]
routing = ["p1"]

[models."m1".providers.p1]
type = "openai"
api_base = "https://api.example.com/v1/"
model_name = "m1"

[models."m2".providers.p2]
type = "anthropic"
api_base = "http://10.0.0.8/v1"
"#;
    let mut bases = super::fragment_api_bases(frag);
    bases.sort();
    assert_eq!(
        bases,
        vec![
            "http://10.0.0.8/v1".to_string(),
            "https://api.example.com/v1/".to_string(),
        ],
        "models 子树内全收；[functions] 外层不收（merge 永不合并它）"
    );
    assert!(
        super::fragment_api_bases("not = valid = toml").is_empty(),
        "非法 TOML → 空集（让 merge 报 400）"
    );
    assert!(
        super::fragment_api_bases("[models.x]\nrouting = []\n").is_empty(),
        "无 api_base → 空集"
    );
}

/// SSRF 裁决面（IP 字面量主机，无 DNS 依赖）：私网/云元数据 → 403；loopback 放行（R10 取舍）；
/// 非 http(s) scheme → 400。任一坏地址即整体 Err（草稿整拒）。
#[tokio::test]
async fn validate_fragment_probe_targets_blocks_private_allows_loopback() {
    let private = "[models.\"m\".providers.p]\napi_base = \"http://10.0.0.8/v1\"\n";
    let err = super::validate_fragment_probe_targets(private)
        .await
        .expect_err("私网 api_base 必须拒");
    assert_eq!(err.status, axum::http::StatusCode::FORBIDDEN);

    let metadata = "[models.\"m\".providers.p]\napi_base = \"http://169.254.169.254/latest\"\n";
    assert!(
        super::validate_fragment_probe_targets(metadata)
            .await
            .is_err(),
        "云元数据段必须拒"
    );

    let loopback = "[models.\"m\".providers.p]\napi_base = \"http://127.0.0.1:8099/v1\"\n";
    assert!(
        super::validate_fragment_probe_targets(loopback)
            .await
            .is_ok(),
        "loopback 放行（R10：dev/测试用 127.0.0.1，威胁面是私网/元数据段）"
    );

    let bad_scheme = "[models.\"m\".providers.p]\napi_base = \"ftp://host/v1\"\n";
    let err = super::validate_fragment_probe_targets(bad_scheme)
        .await
        .expect_err("非 http(s) 必须拒");
    assert_eq!(err.status, axum::http::StatusCode::BAD_REQUEST);
}

/// F32 端到端（handler 级，无文件/无内核）：SSRF 闸在「未配活配置 409」**之前**跑——
/// 私网 api_base → 403（闸先拦，证明不依赖配置状态）；loopback → 过闸后撞 409（未配
/// FFLOCORE_TZ_CONFIG），证明 loopback 真实放行到下一步。
#[tokio::test]
async fn apply_draft_ssrf_gate_fires_before_config_check() {
    let post = |fragment: &str| {
        let body = json!({ "fragment": fragment });
        Request::builder()
            .method("POST")
            .uri("/admin/providers/apply")
            .header("content-type", "application/json")
            .header("authorization", admin_bearer())
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap()
    };
    let private_frag = "[models.\"evil\"]\nrouting = [\"p\"]\n\n[models.\"evil\".providers.p]\ntype = \"openai\"\napi_base = \"http://169.254.169.254/v1\"\nmodel_name = \"x\"\n";
    let resp = build_router(authed_state(None))
        .oneshot(post(private_frag))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "云元数据 api_base 必须 403（SSRF 闸），而非 409 未配配置"
    );

    let loopback_frag = "[models.\"dev\"]\nrouting = [\"p\"]\n\n[models.\"dev\".providers.p]\ntype = \"openai\"\napi_base = \"http://127.0.0.1:8099/v1\"\nmodel_name = \"d\"\n";
    let resp = build_router(authed_state(None))
        .oneshot(post(loopback_frag))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::CONFLICT,
        "loopback 过 SSRF 闸（R10 取舍）→ 撞未配活配置的 409"
    );
}

/// dry-run 预览:算出「将新增的模型」并回 `dry_run=true` / `kernel_status="dry-run"`,
/// **且活配置文件一字未改**——这是「改前预览」的承重保证(预览无副作用)。
/// ⚠️ bootstrap 嵌入内核要求多线程 runtime（同 [`admin_reload_rebuilds_kernel_from_config`]）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apply_draft_dry_run_previews_without_writing() {
    use fflocore_config::GatewayConfig;
    // 复制 gold sample 到进程内唯一临时文件作**可写**活配置(免 tempfile dev-dep,与 catalog.rs 同口径)。
    let src = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/providers.toml");
    let seed = std::fs::read_to_string(src).expect("读 gold sample");
    let uniq = format!("{:?}-{}", std::thread::current().id(), std::process::id());
    let tmp = std::env::temp_dir().join(format!("fflocore-dryrun-apply-{uniq}.toml"));
    std::fs::write(&tmp, &seed).expect("写临时活配置");

    let state = AppState::bootstrap(&GatewayConfig {
        tensorzero_config: Some(tmp.to_string_lossy().into_owned()),
        admin_token: Some(TEST_ADMIN_TOKEN.to_string()),
        ..GatewayConfig::default()
    })
    .await;
    let app = build_router(state);

    // bootstrap 后、发预览前读一次作基线——隔离出「预览请求本身」是否动文件。
    let baseline = std::fs::read_to_string(&tmp).expect("读基线");

    // 新 alias(不在 gold sample)+ loopback api_base(过 SSRF 闸),dry_run=true。
    let frag = "[models.\"dry-run-probe\"]\nrouting = [\"p\"]\n\n[models.\"dry-run-probe\".providers.p]\ntype = \"openai\"\napi_base = \"http://127.0.0.1:8099/v1\"\nmodel_name = \"x\"\n";
    let body = json!({ "fragment": frag, "dry_run": true });
    let req = Request::builder()
        .method("POST")
        .uri("/admin/providers/apply")
        .header("content-type", "application/json")
        .header("authorization", admin_bearer())
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "dry-run 应 200");
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["dry_run"].as_bool(), Some(true), "应标记为预览: {v}");
    assert_eq!(
        v["kernel_status"].as_str(),
        Some("dry-run"),
        "预览未重载,内核状态应为 dry-run: {v}"
    );
    assert!(
        v["added_models"]
            .as_array()
            .map(|a| a.iter().any(|m| m == "dry-run-probe"))
            .unwrap_or(false),
        "预览应列出将新增的 alias: {v}"
    );

    // 乐观并发闸(codex 复核修):预览回 config_version(合并基线指纹,16 hex);
    // 回带陈旧版本 → 409 预览过期;回带正确版本 → 200 照常。
    let version = v["config_version"]
        .as_str()
        .expect("预览应回 config_version");
    assert_eq!(version.len(), 16, "内容指纹应为 16 hex: {version}");

    let stale = json!({
        "fragment": frag, "dry_run": true, "expected_version": "0000000000000000"
    });
    let req2 = Request::builder()
        .method("POST")
        .uri("/admin/providers/apply")
        .header("content-type", "application/json")
        .header("authorization", admin_bearer())
        .body(Body::from(serde_json::to_vec(&stale).unwrap()))
        .unwrap();
    let resp2 = app.clone().oneshot(req2).await.unwrap();
    assert_eq!(
        resp2.status(),
        StatusCode::CONFLICT,
        "陈旧 expected_version 应 409(预览过期)"
    );

    let bound = json!({
        "fragment": frag, "dry_run": true, "expected_version": version
    });
    let req3 = Request::builder()
        .method("POST")
        .uri("/admin/providers/apply")
        .header("content-type", "application/json")
        .header("authorization", admin_bearer())
        .body(Body::from(serde_json::to_vec(&bound).unwrap()))
        .unwrap();
    let resp3 = app.oneshot(req3).await.unwrap();
    assert_eq!(
        resp3.status(),
        StatusCode::OK,
        "正确 expected_version 应 200(版本绑定成立)"
    );

    // 承重保证:活配置文件一字未改(预览无副作用)。
    let after = std::fs::read_to_string(&tmp).expect("读回临时活配置");
    assert_eq!(after, baseline, "dry-run 绝不应改动活配置文件");
    let _ = std::fs::remove_file(&tmp);
}

/// 高危指标豁免(codex 复核修):`.preview` 后缀(dry-run 只读预览)不计入「谁动了基建」
/// (`ADMIN_HIGHRISK_CHANGE_TOTAL`);真实 provider 写动作照计。
#[test]
fn highrisk_metric_exempts_preview_actions() {
    assert!(super::is_highrisk_admin_action("provider.apply"));
    assert!(super::is_highrisk_admin_action("provider.delete"));
    assert!(
        !super::is_highrisk_admin_action("provider.apply.preview"),
        "preview 未动基建,不该触发高危变更告警"
    );
}

/// remove_model_from_config:移除目标别名(含 providers 子表),保留其余模型 + 注释。
#[test]
fn remove_model_drops_alias_keeps_rest() {
    let original = "# 头注释勿丢\n[models.\"keep-me\"]\nrouting = [\"a\"]\n\n[models.\"keep-me\".providers.a]\ntype = \"openai\"\nmodel_name = \"k\"\n\n[models.\"drop-me\"]\nrouting = [\"b\"]\n\n[models.\"drop-me\".providers.b]\ntype = \"openai\"\nmodel_name = \"d\"\n";
    let (updated, cascaded) =
        super::remove_model_from_config(original, "drop-me").expect("应成功移除");
    assert!(updated.contains("# 头注释勿丢"), "注释应保留");
    assert!(updated.contains("keep-me"), "其余模型应保留");
    assert!(!updated.contains("drop-me"), "目标模型应被移除");
    assert!(cascaded.is_empty(), "无变体时不应报连带移除");
    let doc: toml::Value = toml::from_str(&updated).unwrap();
    assert_eq!(
        super::model_aliases(&doc),
        std::collections::BTreeSet::from(["keep-me".to_string()])
    );
}

/// 删基名必须**连带清掉它的协议原生变体**，否则留下的孤儿变体会让「已删」模型经 `/v1/messages`
/// 仍可达并计费（`protocol_variant` 拼 `base#token` 查表，ingress 在此之前无基名存在性检查）。
/// 2026-08-07 doubao 与 mimo 两次事故的根因即此（PR #462 / #463 事后手工清理）。
#[test]
fn remove_model_cascades_native_variants() {
    let original = "[models.\"keep-me\"]\nrouting = [\"a\"]\n\n[models.\"keep-me#anthropic\"]\nrouting = [\"a\"]\n\n[models.\"drop-me\"]\nrouting = [\"b\"]\n\n[models.\"drop-me#anthropic\"]\nrouting = [\"b\"]\n\n[models.\"drop-me#anthropic\".providers.b]\ntype = \"anthropic\"\nmodel_name = \"d\"\n";
    let (updated, cascaded) =
        super::remove_model_from_config(original, "drop-me").expect("应成功移除");
    assert_eq!(
        cascaded,
        vec!["drop-me#anthropic".to_string()],
        "应如实回报连带移除的变体"
    );

    let doc: toml::Value = toml::from_str(&updated).unwrap();
    let left = super::model_aliases(&doc);
    assert!(!left.contains("drop-me#anthropic"), "孤儿变体必须一并清除");
    assert_eq!(
        left,
        std::collections::BTreeSet::from(["keep-me".to_string(), "keep-me#anthropic".to_string()]),
        "同名前缀之外的模型与变体不得误伤"
    );
}

/// 删凭证槽致 routing 变空而整模型删时，**也必须连带清变体**——变体挂在**另一个**凭证槽上时
/// 不会被本轮摘掉，基名一删它即成孤儿（同一 bug 类的第三处，自查发现，非 #462/#463 覆盖面）。
#[test]
fn remove_slot_providers_cascades_variants_of_emptied_models() {
    // base 只挂 slot-a；其 anthropic 变体挂 slot-b。删 slot-a → base 无路可走被整删，
    // 变体因挂着另一把槽而幸存 → 若不连带清就是孤儿。
    let original = "[models.\"m\"]\nrouting = [\"pa\"]\n\n[models.\"m\".providers.pa]\ntype = \"openai\"\nmodel_name = \"m\"\napi_key_location = { default = \"dynamic::slot-a\" }\n\n[models.\"m#anthropic\"]\nrouting = [\"pb\"]\n\n[models.\"m#anthropic\".providers.pb]\ntype = \"anthropic\"\nmodel_name = \"m\"\napi_key_location = { default = \"dynamic::slot-b\" }\n\n[models.\"keep\"]\nrouting = [\"pb\"]\n\n[models.\"keep\".providers.pb]\ntype = \"anthropic\"\nmodel_name = \"k\"\napi_key_location = { default = \"dynamic::slot-b\" }\n";
    let (updated, outcome) =
        super::remove_slot_providers_from_config(original, "slot-a").expect("应成功");

    assert!(
        outcome.removed_models.contains(&"m".to_string()),
        "无路可走的基名应被删，实际: {:?}",
        outcome.removed_models
    );
    assert!(
        outcome.removed_models.contains(&"m#anthropic".to_string()),
        "基名被删时其变体必须连带清除并如实回报，实际: {:?}",
        outcome.removed_models
    );

    let doc: toml::Value = toml::from_str(&updated).unwrap();
    let left = super::model_aliases(&doc);
    assert!(!left.contains("m#anthropic"), "孤儿变体不得残留");
    assert!(left.contains("keep"), "未受影响的模型不得误伤");
}

/// 写侧闸：路由规则的 `target_model` 打错 / 指向已删模型 → 400 拦在写入前。
///
/// 为什么必须拦在写侧：热路径把 L3 选定的 effective model 直送内核，唯一事后闸
/// `enforce_model_whitelist` 在**空白名单时恒放行任意串**，故悬空 target 不回落、直送内核 →
/// 匹配该规则的流量整批失败。而热路径不能加存在性判据（`*_provider_for` 对混链模型返 None、
/// 会误伤合法目标，PR #460 实测回退），故根治只能在这里。
#[test]
fn routing_write_rejects_unknown_target_model() {
    use crate::state::AppState;

    let aliases: std::collections::HashSet<String> =
        ["live-model".to_string(), "base#anthropic".to_string()]
            .into_iter()
            .collect();
    let state = AppState::with_kernel_aliases(None, aliases);

    // 已接入的别名 → 放行。
    assert_eq!(
        super::routing::validated_target_model(&state, "live-model").as_deref(),
        Ok("live-model"),
        "已接入模型不应被拦"
    );
    // 变体名也在别名集里 → 放行（它确实可路由）。
    assert!(super::routing::validated_target_model(&state, "base#anthropic").is_ok());

    // 打错字 / 已删模型 → 拦，且报错里点名该 target 便于运维定位。
    let err = super::routing::validated_target_model(&state, "typo-model")
        .expect_err("未接入的 target 必须被拦");
    assert!(
        err.contains("typo-model"),
        "报错应点名出错的 target，实际: {err}"
    );

    // ★带首尾空白的 target：校验用 trim 后的串，**落盘也必须是 trim 后的**——
    // 否则「校验通过的是 m、写进配置的是 " m "」，路由按原串精确查表照样悬空，等于自己放行了本要拦的东西。
    assert_eq!(
        super::routing::validated_target_model(&state, "  live-model  ").as_deref(),
        Ok("live-model"),
        "必须返回规范化后的 target 供落盘"
    );

    // 空串不由本闸报错——留给各 `*_in_config` 的既有「不得为空」校验给更贴切的文案。
    assert!(super::routing::validated_target_model(&state, "  ").is_ok());
}

/// 骨架 / 降级模式（别名集为空）→ **跳过校验**，否则运维在内核没起来时完全改不了路由配置。
#[test]
fn routing_write_skips_target_check_when_no_aliases_loaded() {
    use crate::state::AppState;

    let state = AppState::with_kernel_aliases(None, std::collections::HashSet::new());
    assert!(
        super::routing::validated_target_model(&state, "anything-at-all").is_ok(),
        "别名集为空时不得拦写操作"
    );
}

/// 批量删除同样必须连带清变体（与单删同律），且连带项如实计入 `removed`。
#[test]
fn remove_models_batch_cascades_native_variants() {
    let original = "[models.\"a\"]\nrouting = [\"p\"]\n\n[models.\"a#anthropic\"]\nrouting = [\"p\"]\n\n[models.\"b\"]\nrouting = [\"p\"]\n\n[models.\"keep\"]\nrouting = [\"p\"]\n\n[models.\"keep#anthropic\"]\nrouting = [\"p\"]\n";
    let (updated, removed, not_found) =
        super::remove_models_from_config(original, &["a".to_string(), "b".to_string()])
            .expect("应成功");
    assert!(not_found.is_empty());
    assert!(
        removed.contains(&"a#anthropic".to_string()),
        "连带删掉的变体应如实计入 removed，实际: {removed:?}"
    );
    let doc: toml::Value = toml::from_str(&updated).unwrap();
    assert_eq!(
        super::model_aliases(&doc),
        std::collections::BTreeSet::from(["keep".to_string(), "keep#anthropic".to_string()]),
        "未点名的模型及其变体不得误伤"
    );
}

/// 直接删某个变体本身时**不做连带**——只删它，不误伤同基名的其他变体或基名。
#[test]
fn remove_model_variant_does_not_cascade() {
    let original = "[models.\"m\"]\nrouting = [\"a\"]\n\n[models.\"m#anthropic\"]\nrouting = [\"a\"]\n\n[models.\"m#openai\"]\nrouting = [\"a\"]\n";
    let (updated, cascaded) =
        super::remove_model_from_config(original, "m#anthropic").expect("应成功移除");
    assert!(cascaded.is_empty(), "删变体本身不应触发连带");
    let doc: toml::Value = toml::from_str(&updated).unwrap();
    assert_eq!(
        super::model_aliases(&doc),
        std::collections::BTreeSet::from(["m".to_string(), "m#openai".to_string()]),
        "基名与其他变体必须留存"
    );
}

/// 别名不存在 → NotFound(不改动)。
#[test]
fn remove_model_not_found() {
    assert!(matches!(
        super::remove_model_from_config("[models.\"x\"]\nrouting = [\"a\"]\n", "nope"),
        Err(super::RemoveModelError::NotFound)
    ));
}

/// remove_provider_from_config:多 provider 模型移除其一 → routing 删该项、保留另一 provider、模型存活。
/// 对齐用户真实场景:qwen3.7-max 误挂了 nebula + llm-ai-nebula-com 两个同端点 provider,删多余的那个。
#[test]
fn remove_provider_trims_routing_keeps_model() {
    let original = "[models.\"qwen3.7-max\"]\nrouting = [\"dup\", \"nebula\"]\n\n[models.\"qwen3.7-max\".providers.nebula]\ntype = \"openai\"\nmodel_name = \"q\"\n\n[models.\"qwen3.7-max\".providers.dup]\ntype = \"openai\"\nmodel_name = \"q\"\n";
    let (updated, outcome) =
        super::remove_provider_from_config(original, "dup", None).expect("应成功移除");
    assert_eq!(outcome.updated_models, vec!["qwen3.7-max".to_string()]);
    assert!(outcome.removed_models.is_empty());
    assert!(!updated.contains("dup"), "多余 provider 应被剔除");
    let doc: toml::Value = toml::from_str(&updated).unwrap();
    let m = &doc["models"]["qwen3.7-max"];
    assert_eq!(
        m["routing"].as_array().unwrap().len(),
        1,
        "routing 应只剩 nebula"
    );
    assert!(m["providers"]["nebula"].is_table(), "nebula 子表应保留");
}

/// 移除模型的唯一 provider → routing 变空 → 整模型删除。
#[test]
fn remove_provider_drops_emptied_model() {
    let original = "[models.\"keep\"]\nrouting = [\"a\"]\n\n[models.\"keep\".providers.a]\ntype = \"openai\"\nmodel_name = \"k\"\n\n[models.\"solo\"]\nrouting = [\"b\"]\n\n[models.\"solo\".providers.b]\ntype = \"openai\"\nmodel_name = \"s\"\n";
    let (updated, outcome) =
        super::remove_provider_from_config(original, "b", None).expect("应成功移除");
    assert_eq!(outcome.removed_models, vec!["solo".to_string()]);
    assert!(outcome.updated_models.is_empty());
    assert!(!updated.contains("solo"), "无 provider 的空模型应删除");
    assert!(updated.contains("keep"), "其它模型应保留");
}

/// 单模型摘链（`only_alias`）：只动指定模型的 routing + 它自己的 provider 子表，
/// **别的模型引用同名 provider 时一个字节都不许动**——同一 provider 名常挂在多个模型上
/// （生产里 `sensenova1` 同时挂 5 个模型），不限定范围就会顺手改掉别人。
#[test]
fn remove_provider_scoped_to_one_alias_leaves_others_intact() {
    let original = "[models.a]\nrouting = [\"p1\", \"p2\"]\n\n[models.a.providers.p1]\ntype=\"openai\"\nmodel_name=\"a\"\n\n[models.a.providers.p2]\ntype=\"openai\"\nmodel_name=\"a\"\n\n[models.b]\nrouting = [\"p1\"]\n\n[models.b.providers.p1]\ntype=\"openai\"\nmodel_name=\"b\"\n";
    let (updated, outcome) =
        super::remove_provider_from_config(original, "p1", Some("a")).expect("应成功摘链");
    assert_eq!(outcome.updated_models, vec!["a"], "只动模型 a");
    assert!(outcome.removed_models.is_empty());
    assert!(
        updated.contains("[models.b]") && updated.contains("[models.b.providers.p1]"),
        "模型 b 及其 p1 子表原样保留: {updated}"
    );
    assert!(
        !updated.contains("[models.a.providers.p1]"),
        "模型 a 的 p1 子表连带删除（TZ 要求声明的 provider 必须全在 routing 里）"
    );
    // 该模型链上没有这个 provider（但别的模型有）→ NotFound，不静默改别人。
    assert!(matches!(
        super::remove_provider_from_config(original, "p2", Some("b")),
        Err(super::RemoveProviderError::NotFound)
    ));
    // 摘光最后一条 → 拒绝（不升级成删模型，见 scoped_drop_refuses_to_empty_model_but_global_still_may）。
    assert!(matches!(
        super::remove_provider_from_config(original, "p1", Some("b")),
        Err(super::RemoveProviderError::WouldEmptyModel(_))
    ));
}

/// 单模型摘链**绝不升级成删模型**（codex 复核 P1）：摘掉最后一条 → 409 `WouldEmptyModel` 且不写盘。
/// 前端那个「只剩一条时禁用」是客户端快照判断，期间别人摘掉一条就会失效（陈旧草稿仍显示 2 条），
/// 所以不变量必须在服务端。全局移除不受此限——它的语义本就含「删空壳模型」。
#[test]
fn scoped_drop_refuses_to_empty_model_but_global_still_may() {
    let original = "[models.a]\nrouting = [\"p1\"]\n\n[models.a.providers.p1]\ntype=\"openai\"\nmodel_name=\"a\"\n";
    assert!(
        matches!(
            super::remove_provider_from_config(original, "p1", Some("a")),
            Err(super::RemoveProviderError::WouldEmptyModel(ref m)) if m == "a"
        ),
        "单模型摘光 → 409,不静默删模型"
    );
    let (_, outcome) =
        super::remove_provider_from_config(original, "p1", None).expect("全局移除仍可删空壳");
    assert_eq!(outcome.removed_models, vec!["a"], "全局语义不变");
}

/// provider 不被任何模型引用 → NotFound(不改动)。
/// 主 provider 推断（计量归因的最后兜底）：取 failover 链首；确定归因不了的多 provider 模型
/// 才会用到它，从此账本 provider 列不再恒 NULL。**只喂账本，不喂路由**——轮换的 route_provider
/// 仍读 `single_provider_map`（`None` = 混链 → 保守全池轮换）。
#[test]
fn primary_provider_map_takes_chain_head() {
    let doc: toml::Value = toml::from_str(
        "[models.a]\nrouting = [\"sensenova\", \"nvidia\", \"nvidia1\"]\n\
         [models.a.providers.sensenova]\ntype=\"openai\"\nmodel_name=\"m\"\n\
         [models.a.providers.nvidia]\ntype=\"openai\"\nmodel_name=\"m\"\n\
         [models.a.providers.nvidia1]\ntype=\"openai\"\nmodel_name=\"m\"\n\
         [models.b]\nrouting = [\"only\"]\n[models.b.providers.only]\ntype=\"openai\"\nmodel_name=\"m\"\n",
    )
    .expect("fixture");
    let primary = super::primary_provider_map(&doc);
    assert_eq!(
        primary.get("a").map(String::as_str),
        Some("sensenova"),
        "多 provider → 链首（此前 single_provider_map 判异厂 failover 归 None,账本恒空）"
    );
    assert_eq!(primary.get("b").map(String::as_str), Some("only"));
    // 确定归因表的语义不受影响：异厂 failover 仍不给确定归因（轮换的 route_provider 靠这个 None）。
    assert_eq!(
        super::single_provider_map(&doc).get("a"),
        None,
        "确定归因仍留空"
    );
}

#[test]
fn remove_provider_not_found() {
    assert!(matches!(
        super::remove_provider_from_config(
            "[models.\"x\"]\nrouting = [\"a\"]\n\n[models.\"x\".providers.a]\ntype=\"openai\"\nmodel_name=\"x\"\n",
            "ghost",
            None,
        ),
        Err(super::RemoveProviderError::NotFound)
    ));
}

/// models_referencing_slot_in_doc:列出声明 `dynamic::<slot>` 的模型(凭证护栏 + 级联删的数据源)。
#[test]
fn models_referencing_slot() {
    let cfg = "[models.\"m1\"]\nrouting = [\"p\"]\n[models.\"m1\".providers.p]\ntype=\"openai\"\nmodel_name=\"m\"\napi_key_location = { default = \"dynamic::shared_api_key\", fallback = \"env::S\" }\n\n[models.\"m2\"]\nrouting = [\"p\"]\n[models.\"m2\".providers.p]\ntype=\"openai\"\nmodel_name=\"m\"\napi_key_location = \"dynamic::shared_api_key\"\n\n[models.\"m3\"]\nrouting = [\"e\"]\n[models.\"m3\".providers.e]\ntype=\"openai\"\nmodel_name=\"m\"\napi_key_location = \"env::E_API_KEY\"\n";
    let doc: toml::Value = toml::from_str(cfg).unwrap();
    assert_eq!(
        super::models_referencing_slot_in_doc(&doc, "shared_api_key"),
        vec!["m1".to_string(), "m2".to_string()],
        "两个模型引用 shared_api_key"
    );
    assert!(
        super::models_referencing_slot_in_doc(&doc, "nobody_api_key").is_empty(),
        "无人引用 → 空(孤儿可删)"
    );
    assert!(
        super::models_referencing_slot_in_doc(&doc, "env").is_empty(),
        "env:: 不算 dynamic 引用"
    );
}

/// 并链时上游名不一致 → 如实记入 cross_upstream_merges（不拦，但要让人看得见）。
/// 别名归一化后「末段同名」是全部身份信息，同名不同物并链会 failover 到另一个模型且按既有模型计价，
/// 故预览/响应必须点名，人工闸才有据可依。
#[test]
fn merge_flags_cross_upstream_when_alias_matches_but_upstream_differs() {
    // 既有 foo：provider a，上游 a/foo。草稿：同别名 foo、provider b，上游 b/foo（末段同名、全名不同）。
    let original = "[models.\"foo\"]\nrouting = [\"a\"]\n\n[models.\"foo\".providers.a]\ntype = \"openai\"\nmodel_name = \"a/foo\"\n";
    let frag = "[models.\"foo\"]\nrouting = [\"b\"]\n\n[models.\"foo\".providers.b]\ntype = \"openai\"\nmodel_name = \"b/foo\"\n";
    let (merged, report) = super::merge_fragment_into_config(original, frag).expect("应合并成功");
    assert_eq!(report.updated, vec!["foo".to_string()], "既有别名被扩展");
    assert_eq!(
        report.cross_upstream_merges,
        vec!["foo/b: b/foo ≠ a/foo".to_string()],
        "上游名不一致须如实记录"
    );
    assert!(merged.contains("b/foo"), "仍然并链（不拦，只标注）");

    // 上游名逐字相同 → 不该报警（同一模型多渠道的正常情形）。
    let frag_same = "[models.\"foo\"]\nrouting = [\"c\"]\n\n[models.\"foo\".providers.c]\ntype = \"openai\"\nmodel_name = \"a/foo\"\n";
    let (_, report2) = super::merge_fragment_into_config(original, frag_same).expect("应合并成功");
    assert!(
        report2.cross_upstream_merges.is_empty(),
        "上游名一致不该报警: {:?}",
        report2.cross_upstream_merges
    );
}

/// 同 provider 键已存在但上游名不同 → 仍要报冲突（不能只当「已存在、跳过」）。
/// 别名归一化后 `vendor/foo` 撞上既有 `foo` 的同名 provider 时，若先跳过再比对，控制台会把一次真实的
/// 身份冲突显示成 no-op、在盘那条陈旧路径原样留着（codex 复核 P2）。
#[test]
fn merge_flags_cross_upstream_even_when_provider_already_exists() {
    let original = "[models.\"foo\"]\nrouting = [\"nv\"]\n\n[models.\"foo\".providers.nv]\ntype = \"openai\"\nmodel_name = \"old/foo\"\n";
    let frag = "[models.\"foo\"]\nrouting = [\"nv\"]\n\n[models.\"foo\".providers.nv]\ntype = \"openai\"\nmodel_name = \"vendor/foo\"\n";
    let (merged, report) = super::merge_fragment_into_config(original, frag).expect("应合并成功");
    assert_eq!(
        report.skipped_providers,
        vec!["foo/nv".to_string()],
        "同 provider 键仍按既有语义跳过、不覆盖"
    );
    assert_eq!(
        report.cross_upstream_merges,
        vec!["foo/nv: 草稿 vendor/foo ≠ 在盘 old/foo（同 provider 已存在,未改动）".to_string()],
        "上游名不同必须报出来,而不是静默算 no-op"
    );
    assert!(
        merged.contains("old/foo") && !merged.contains("vendor/foo"),
        "在盘定义不被覆盖（只报冲突,不擅自改）"
    );
}

/// remove_slot_providers_from_config：删 key 的级联**只摘该槽那条路**——多路模型存活、少一条 failover；
/// 只有摘完再无 provider 可路由的模型才整个删。这是「删 3 把 key 却把 5 路模型整个删掉」那次回归的守护测试。
#[test]
fn remove_slot_providers_trims_route_keeps_multiroute_model() {
    // multi：商汤(被删槽) + nvidia(健在) → 应只摘掉商汤那条、模型存活。
    // solo：只有商汤一条 → 摘完无路可走 → 整模型删。
    // other：用别的槽 → 一动不动。
    let cfg = concat!(
        "[models.\"multi\"]\nrouting = [\"sensenova\", \"nvidia\"]\n",
        "[models.\"multi\".providers.sensenova]\ntype=\"openai\"\nmodel_name=\"m\"\napi_key_location = { default = \"dynamic::sensenova_api_key\", fallback = \"env::S\" }\n",
        "[models.\"multi\".providers.nvidia]\ntype=\"openai\"\nmodel_name=\"m\"\napi_key_location = \"dynamic::nvidia_api_key\"\n\n",
        "[models.\"solo\"]\nrouting = [\"sensenova\"]\n",
        "[models.\"solo\".providers.sensenova]\ntype=\"openai\"\nmodel_name=\"m\"\napi_key_location = \"dynamic::sensenova_api_key\"\n\n",
        "[models.\"other\"]\nrouting = [\"nvidia\"]\n",
        "[models.\"other\".providers.nvidia]\ntype=\"openai\"\nmodel_name=\"m\"\napi_key_location = \"dynamic::nvidia_api_key\"\n",
    );
    let (updated, outcome) =
        super::remove_slot_providers_from_config(cfg, "sensenova_api_key").expect("应成功摘除");
    assert_eq!(
        outcome.updated_models,
        vec!["multi".to_string()],
        "多路模型只少一条路、必须存活"
    );
    assert_eq!(
        outcome.removed_models,
        vec!["solo".to_string()],
        "单路模型摘完无路可走 → 删"
    );

    let doc: toml::Value = toml::from_str(&updated).expect("摘除后仍是合法 TOML");
    let models = doc
        .get("models")
        .and_then(|m| m.as_table())
        .expect("models 表");
    assert!(models.contains_key("multi"), "multi 必须还在");
    assert!(!models.contains_key("solo"), "solo 应已删");
    assert!(models.contains_key("other"), "用别的槽的模型不受影响");
    let multi = &models["multi"];
    assert_eq!(
        multi["routing"].as_array().unwrap().len(),
        1,
        "multi 的 routing 应只剩 nvidia"
    );
    assert_eq!(multi["routing"][0].as_str(), Some("nvidia"));
    let provs = multi["providers"].as_table().unwrap();
    assert!(
        !provs.contains_key("sensenova"),
        "被删槽的 provider 子表应摘掉"
    );
    assert!(provs.contains_key("nvidia"), "其余 provider 子表保留");
}

/// 无人引用该槽 → NotFound（零改动），与 remove_provider_from_config 同语义。
#[test]
fn remove_slot_providers_not_found_when_unreferenced() {
    let cfg = "[models.\"a\"]\nrouting = [\"nvidia\"]\n[models.\"a\".providers.nvidia]\ntype=\"openai\"\nmodel_name=\"m\"\napi_key_location = \"dynamic::nvidia_api_key\"\n";
    assert!(matches!(
        super::remove_slot_providers_from_config(cfg, "nobody_api_key"),
        Err(super::RemoveProviderError::NotFound)
    ));
}

/// outcome_version:同后果稳定、异后果不同;且**不因拼接歧义撞码**——`["a\nb"]` 与 `["a","b"]` 是两份
/// 不同后果(带转义换行的 TOML 表键合法),指纹必须不同,否则陈旧确认令牌能蒙混过关。
/// 关键性质:**引用集相同但后果不同**(某模型从「少一条路」变成「被整个删」)必须换指纹——这正是
/// 确认闸要拦的那次并发。
#[test]
fn outcome_version_is_stable_and_binds_to_consequence() {
    use super::RemoveProviderOutcome as O;
    let survive = O {
        updated_models: vec!["m".to_string()],
        removed_models: vec![],
    };
    let deleted = O {
        updated_models: vec![],
        removed_models: vec!["m".to_string()],
    };
    assert_eq!(
        super::outcome_version(&survive),
        super::outcome_version(&survive),
        "同后果指纹应稳定"
    );
    assert_ne!(
        super::outcome_version(&survive),
        super::outcome_version(&deleted),
        "同一个模型「少一条路」vs「被删」是不同后果,指纹必须不同（本次 P1 的核心）"
    );
    let joined = O {
        updated_models: vec!["a\nb".to_string()],
        removed_models: vec![],
    };
    let split = O {
        updated_models: vec!["a".to_string(), "b".to_string()],
        removed_models: vec![],
    };
    assert_ne!(
        super::outcome_version(&joined),
        super::outcome_version(&split),
        "别名含换行 vs 两个别名:指纹不得相同"
    );
    assert_eq!(
        super::outcome_version(&O::default()).len(),
        16,
        "空后果也有定长指纹"
    );
    assert_ne!(
        super::outcome_version(&O::default()),
        super::outcome_version(&survive),
        "「什么都不发生」与「有模型被改」指纹不同"
    );
}

/// 原生变体表(`base#anthropic`)按**原始表键**计入引用:不折叠进基名——否则仅被变体引用的槽会被误判
/// 「孤儿」放行删除,级联删也会漏掉变体表、留下引用已消失 key 的空壳模型。
#[test]
fn models_referencing_slot_counts_native_variants() {
    let cfg = "[models.\"mimo-v2.5\"]\nrouting = [\"xiaomi\"]\n[models.\"mimo-v2.5\".providers.xiaomi]\ntype=\"openai\"\nmodel_name=\"mimo-v2.5\"\napi_key_location = \"dynamic::mimo_api_key\"\n\n[models.\"mimo-v2.5#anthropic\"]\nrouting = [\"xiaomi-anthropic\"]\n[models.\"mimo-v2.5#anthropic\".providers.xiaomi-anthropic]\ntype=\"anthropic\"\nmodel_name=\"mimo-v2.5\"\napi_key_location = \"dynamic::mimo_api_key\"\n";
    let doc: toml::Value = toml::from_str(cfg).unwrap();
    assert_eq!(
        super::models_referencing_slot_in_doc(&doc, "mimo_api_key"),
        vec!["mimo-v2.5".to_string(), "mimo-v2.5#anthropic".to_string()],
        "基名 + 原生变体两条表键都算引用(级联删须一并删)"
    );
}

/// reorder_routing_in_config:重排 routing 顺序，保留注释 + 各 provider 子表 + 其余模型。
#[test]
fn reorder_routing_reorders_and_keeps_rest() {
    let original = "# 头注释勿丢\n[models.\"flash\"]\nrouting = [\"sensenova\", \"nvidia\"]\n\n[models.\"flash\".providers.sensenova]\ntype = \"openai\"\nmodel_name = \"f\"\ntimeouts.non_streaming.total_ms = 20000\n\n[models.\"flash\".providers.nvidia]\ntype = \"openai\"\nmodel_name = \"g\"\n\n[models.\"other\"]\nrouting = [\"x\"]\n";
    let updated =
        super::reorder_routing_in_config(original, "flash", &["nvidia".into(), "sensenova".into()])
            .expect("应成功重排");
    // routing 顺序翻转。
    let doc: toml::Value = toml::from_str(&updated).unwrap();
    let routing: Vec<String> = doc["models"]["flash"]["routing"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(routing, vec!["nvidia".to_string(), "sensenova".to_string()]);
    // 注释 + provider 子表（含 timeouts）+ 其余模型未丢。
    assert!(updated.contains("# 头注释勿丢"), "注释应保留");
    assert!(
        updated.contains("total_ms = 20000"),
        "per-provider 超时应保留"
    );
    assert!(updated.contains("[models.\"other\"]"), "其余模型应保留");
}

/// 新顺序非当前 routing 的排列（增 / 删 / 重复）→ NotPermutation（不改动）。
#[test]
fn reorder_routing_rejects_non_permutation() {
    let cfg = "[models.\"m\"]\nrouting = [\"a\", \"b\"]\n";
    // 增加不存在的 provider。
    assert!(matches!(
        super::reorder_routing_in_config(cfg, "m", &["a".into(), "b".into(), "c".into()]),
        Err(super::ReorderRoutingError::NotPermutation(_))
    ));
    // 丢弃一个。
    assert!(matches!(
        super::reorder_routing_in_config(cfg, "m", &["a".into()]),
        Err(super::ReorderRoutingError::NotPermutation(_))
    ));
    // 重复。
    assert!(matches!(
        super::reorder_routing_in_config(cfg, "m", &["a".into(), "a".into()]),
        Err(super::ReorderRoutingError::NotPermutation(_))
    ));
}

/// 模型不存在 → ModelNotFound；模型无 routing → RoutingMissing。
#[test]
fn reorder_routing_not_found_and_missing() {
    assert!(matches!(
        super::reorder_routing_in_config(
            "[models.\"m\"]\nrouting = [\"a\"]\n",
            "nope",
            &["a".into()]
        ),
        Err(super::ReorderRoutingError::ModelNotFound)
    ));
    assert!(matches!(
        super::reorder_routing_in_config("[models.\"m\"]\n", "m", &[]),
        Err(super::ReorderRoutingError::RoutingMissing)
    ));
}

/// routing 引用了无绑定子表的幽灵 provider（配置漂移）→ ProviderBindingMissing（fail-closed,不改动）。
#[test]
fn reorder_routing_rejects_phantom_provider_binding() {
    // routing 含 a、b,但只声明了 a 的 provider 子表(b 是幽灵引用)。
    let cfg = "[models.\"m\"]\nrouting = [\"a\", \"b\"]\n\n[models.\"m\".providers.a]\ntype = \"openai\"\nmodel_name = \"x\"\n";
    // 排列合法(a、b 同集合),但 b 无绑定 → 拒绝并指出 b。
    match super::reorder_routing_in_config(cfg, "m", &["b".into(), "a".into()]) {
        Err(super::ReorderRoutingError::ProviderBindingMissing(m)) => {
            assert!(m.contains('b'), "应指出缺绑定的 provider b,实际:{m}");
            assert!(!m.contains('a'), "a 有绑定不应被列出,实际:{m}");
        }
        other => panic!("应为 ProviderBindingMissing,实际:{other:?}"),
    }
}

// ---------------- 实时路由模式开关（set_mode_in_routing_config，B2）----------------

/// 改 per-org 策略行的 mode（toml_edit 保留其余策略与注释/格式）。
#[test]
fn set_mode_changes_matching_org_keeps_rest() {
    let cfg = "# 路由策略\n[[routing_policy]]\norg_id = \"acme\"\nmode = \"off\"\n\n\
                   [[routing_policy]]\nmode = \"shadow\"\n";
    let out = super::set_mode_in_routing_config(cfg, "acme", "live").expect("应成功");
    assert!(out.contains("mode = \"live\""), "acme 应改为 live:\n{out}");
    assert!(out.contains("org_id = \"acme\""), "org_id 保留");
    assert!(out.contains("# 路由策略"), "注释保留（toml_edit）");
    // 默认策略行（无 org_id）不受影响，仍 shadow。
    assert!(out.contains("mode = \"shadow\""), "默认策略行 mode 不动");
}

/// `org == "default"` 改无 org_id 的默认策略行。
#[test]
fn set_mode_default_targets_org_less_policy() {
    let cfg = "[[routing_policy]]\norg_id = \"acme\"\nmode = \"off\"\n\n\
                   [[routing_policy]]\nmode = \"off\"\n";
    let out = super::set_mode_in_routing_config(cfg, "default", "live").expect("应成功");
    // 默认行（第二个、无 org_id）应改 live；acme 行仍 off。
    let acme_off = out.contains("org_id = \"acme\"\nmode = \"off\"");
    assert!(acme_off, "acme 行应仍 off:\n{out}");
    assert!(out.contains("mode = \"live\""), "默认行应改 live:\n{out}");
}

#[test]
fn set_mode_rejects_invalid_mode() {
    let cfg = "[[routing_policy]]\nmode = \"off\"\n";
    assert!(matches!(
        super::set_mode_in_routing_config(cfg, "default", "turbo"),
        Err(super::SetModeError::InvalidMode(_))
    ));
}

#[test]
fn set_mode_not_found_when_no_matching_policy() {
    // org 无匹配策略行 → PolicyNotFound（开关不创建策略）。
    let cfg = "[[routing_policy]]\norg_id = \"acme\"\nmode = \"off\"\n";
    assert!(matches!(
        super::set_mode_in_routing_config(cfg, "other", "live"),
        Err(super::SetModeError::PolicyNotFound)
    ));
    // 完全无 [[routing_policy]] → 同样 PolicyNotFound。
    assert!(matches!(
        super::set_mode_in_routing_config("# 空\n", "default", "live"),
        Err(super::SetModeError::PolicyNotFound)
    ));
}

#[test]
fn set_mode_rejects_corrupt_toml() {
    assert!(matches!(
        super::set_mode_in_routing_config("garbage {{{", "default", "live"),
        Err(super::SetModeError::Corrupt(_))
    ));
}

// ---------------- 新建策略行（create_policy_in_config，item 10a）----------------

/// 空文件追加 per-org 策略行（org_id + mode；conditional/semantic 缺省合法）。
#[test]
fn create_policy_appends_org_row_to_empty() {
    let out = super::create_policy_in_config("# 路由策略\n", "acme", "off").expect("应成功");
    assert!(out.contains("[[routing_policy]]"), "应追加策略表:\n{out}");
    assert!(out.contains("org_id = \"acme\""), "带 org_id:\n{out}");
    assert!(out.contains("mode = \"off\""), "带 mode:\n{out}");
    assert!(out.contains("# 路由策略"), "注释保留（toml_edit）");
    // 追加的最小策略行可被 config 解析（空 conditional + 无 semantic 合法）。
    let seeds = fflocore_config::parse_routing_policies_str(&out).expect("应可解析");
    assert_eq!(seeds.len(), 1);
    assert_eq!(seeds[0].org_id.as_deref(), Some("acme"));
}

/// `org == "default"` 追加**无 org_id** 的默认策略行。
#[test]
fn create_policy_default_omits_org_id() {
    let out = super::create_policy_in_config("", "default", "shadow").expect("应成功");
    assert!(out.contains("mode = \"shadow\""), "带 mode:\n{out}");
    assert!(!out.contains("org_id"), "默认行不应有 org_id:\n{out}");
}

/// 已存在该 org 行 → PolicyExists（幂等防重，不重复建）。
#[test]
fn create_policy_rejects_existing_org() {
    let cfg = "[[routing_policy]]\norg_id = \"acme\"\nmode = \"off\"\n";
    assert!(matches!(
        super::create_policy_in_config(cfg, "acme", "live"),
        Err(super::CreatePolicyError::PolicyExists)
    ));
    // default 行已存在（无 org_id）→ 同样 PolicyExists。
    let cfg2 = "[[routing_policy]]\nmode = \"off\"\n";
    assert!(matches!(
        super::create_policy_in_config(cfg2, "default", "live"),
        Err(super::CreatePolicyError::PolicyExists)
    ));
}

/// 追加保留既有其他策略行（不覆盖）。
#[test]
fn create_policy_preserves_existing_rows() {
    let cfg = "[[routing_policy]]\norg_id = \"acme\"\nmode = \"live\"\n";
    let out = super::create_policy_in_config(cfg, "beta", "off").expect("应成功");
    assert!(out.contains("org_id = \"acme\""), "acme 行保留:\n{out}");
    assert!(out.contains("org_id = \"beta\""), "beta 行新增:\n{out}");
    let seeds2 = fflocore_config::parse_routing_policies_str(&out).expect("应可解析");
    assert_eq!(seeds2.len(), 2, "两行并存");
}

#[test]
fn create_policy_rejects_invalid_mode() {
    assert!(matches!(
        super::create_policy_in_config("", "acme", "turbo"),
        Err(super::CreatePolicyError::InvalidMode(_))
    ));
}

#[test]
fn create_policy_rejects_corrupt_toml() {
    assert!(matches!(
        super::create_policy_in_config("garbage {{{", "acme", "off"),
        Err(super::CreatePolicyError::Corrupt(_))
    ));
}

// -------- 语义降本档 CRUD（set/upsert/delete_*_in_config，Option A）--------

/// 默认策略行 + acme 行各带 [semantic] 块的 fixture（数组表文件形态，含注释验 roundtrip）。
const SEM_FIXTURE: &str = "# 路由策略\n\
        [[routing_policy]]\nmode = \"shadow\"\n\
        [routing_policy.semantic]\nscore_threshold = 0.8\n\
        [[routing_policy.semantic.categories]]\n# 便宜类\nname = \"simple\"\n\
        utterances = [\"hi\", \"hello\"]\ntarget_model = \"cheap-model\"\ntier = \"cheap\"\n\
        [[routing_policy.semantic.categories]]\nname = \"hard\"\n\
        utterances = [\"prove theorem\"]\ntarget_model = \"strong-model\"\ntier = \"strong\"\n";

#[test]
fn set_semantic_threshold_changes_existing_keeps_comments() {
    let out = super::set_semantic_threshold_in_config(SEM_FIXTURE, "default", 0.9).expect("应成功");
    assert!(
        out.contains("score_threshold = 0.9"),
        "阈值应改 0.9:\n{out}"
    );
    assert!(out.contains("# 路由策略"), "注释保留");
    assert!(
        out.contains("# 便宜类"),
        "类别内注释保留（toml_edit roundtrip）"
    );
    assert!(out.contains("name = \"simple\""), "类别保留");
}

#[test]
fn set_semantic_threshold_rejects_out_of_range() {
    assert!(matches!(
        super::set_semantic_threshold_in_config(SEM_FIXTURE, "default", 1.5),
        Err(super::SemErr::InvalidInput(_))
    ));
    assert!(matches!(
        super::set_semantic_threshold_in_config(SEM_FIXTURE, "default", 0.0),
        Err(super::SemErr::InvalidInput(_))
    ));
}

#[test]
fn semantic_ops_no_block_when_pure_conditional() {
    // 纯条件策略（无 [semantic]）→ NoSemanticBlock（不凭空建块）。
    let cfg = "[[routing_policy]]\nmode = \"shadow\"\n";
    assert!(matches!(
        super::set_semantic_threshold_in_config(cfg, "default", 0.7),
        Err(super::SemErr::NoSemanticBlock)
    ));
    assert!(matches!(
        super::upsert_semantic_category_in_config(
            cfg,
            "default",
            "x",
            &["a".to_string()],
            "m",
            "cheap"
        ),
        Err(super::SemErr::NoSemanticBlock)
    ));
}

#[test]
fn semantic_ops_policy_not_found() {
    // org 无匹配策略行 / 完全无 [[routing_policy]] → PolicyNotFound（不凭空建行）。
    assert!(matches!(
        super::set_semantic_threshold_in_config(SEM_FIXTURE, "ghost", 0.7),
        Err(super::SemErr::PolicyNotFound)
    ));
    assert!(matches!(
        super::delete_semantic_category_in_config("# 空\n", "default", "x"),
        Err(super::SemErr::PolicyNotFound)
    ));
}

#[test]
fn upsert_semantic_category_in_place_keeps_count_and_name() {
    // 覆盖已有 "simple"：target_model/tier/utterances 改、类别数不变、name 不动、注释保留。
    let out = super::upsert_semantic_category_in_config(
        SEM_FIXTURE,
        "default",
        "simple",
        &["yo".to_string()],
        "new-cheap",
        "cheap",
    )
    .expect("应成功");
    assert!(
        out.contains("target_model = \"new-cheap\""),
        "target_model 应改:\n{out}"
    );
    assert!(out.contains("\"yo\""), "utterances 应替换为 yo");
    assert!(!out.contains("cheap-model"), "旧 target_model 应被覆盖");
    assert!(out.contains("# 便宜类"), "原地改保留类别注释");
    // 仍只有 2 个类别（simple 覆盖、hard 在）。
    assert_eq!(
        out.matches("[[routing_policy.semantic.categories]]")
            .count(),
        2
    );
}

#[test]
fn upsert_semantic_category_appends_new() {
    let out = super::upsert_semantic_category_in_config(
        SEM_FIXTURE,
        "default",
        "medium",
        &["explain this".to_string()],
        "mid-model",
        "unknown",
    )
    .expect("应成功");
    assert!(out.contains("name = \"medium\""), "新类别应追加:\n{out}");
    assert!(out.contains("mid-model"));
    assert_eq!(
        out.matches("[[routing_policy.semantic.categories]]")
            .count(),
        3
    );
}

#[test]
fn upsert_semantic_category_rejects_invalid_input() {
    // 空 utterances。
    assert!(matches!(
        super::upsert_semantic_category_in_config(SEM_FIXTURE, "default", "x", &[], "m", "cheap"),
        Err(super::SemErr::InvalidInput(_))
    ));
    // 空 target_model。
    assert!(matches!(
        super::upsert_semantic_category_in_config(
            SEM_FIXTURE,
            "default",
            "x",
            &["a".to_string()],
            "  ",
            "cheap"
        ),
        Err(super::SemErr::InvalidInput(_))
    ));
    // 非法 tier。
    assert!(matches!(
        super::upsert_semantic_category_in_config(
            SEM_FIXTURE,
            "default",
            "x",
            &["a".to_string()],
            "m",
            "turbo"
        ),
        Err(super::SemErr::InvalidInput(_))
    ));
}

#[test]
fn delete_semantic_category_removes_keeps_rest() {
    let out =
        super::delete_semantic_category_in_config(SEM_FIXTURE, "default", "hard").expect("应成功");
    assert!(!out.contains("name = \"hard\""), "hard 应删:\n{out}");
    assert!(out.contains("name = \"simple\""), "simple 保留");
    assert_eq!(
        out.matches("[[routing_policy.semantic.categories]]")
            .count(),
        1
    );
}

#[test]
fn delete_semantic_last_category_refused() {
    // 单类别块删最后一条 → LastCategory（空 categories 非法）。
    let cfg = "[[routing_policy]]\nmode = \"shadow\"\n\
            [routing_policy.semantic]\nscore_threshold = 0.8\n\
            [[routing_policy.semantic.categories]]\nname = \"only\"\n\
            utterances = [\"a\"]\ntarget_model = \"m\"\ntier = \"cheap\"\n";
    assert!(matches!(
        super::delete_semantic_category_in_config(cfg, "default", "only"),
        Err(super::SemErr::LastCategory)
    ));
}

#[test]
fn delete_semantic_category_not_found() {
    assert!(matches!(
        super::delete_semantic_category_in_config(SEM_FIXTURE, "default", "ghost"),
        Err(super::SemErr::CategoryNotFound)
    ));
}

#[test]
fn semantic_ops_reject_corrupt_toml() {
    assert!(matches!(
        super::set_semantic_threshold_in_config("garbage {{{", "default", 0.5),
        Err(super::SemErr::Corrupt(_))
    ));
}

// -------- 条件路由规则 CRUD（append/update/delete_*_in_config，C：完整递归编辑）--------

use fflocore_config::ConditionSeed as Cond;

/// 叶子构造助手。
fn tag(key: &str, op: &str, value: &str) -> Cond {
    Cond::Tag {
        key: key.into(),
        op: op.into(),
        value: value.into(),
    }
}

/// 默认行：规则0=单 Tag、规则1=复杂嵌套（All 含 Not）；含注释验 roundtrip。
const COND_FIXTURE: &str = "# 条件路由\n\
        [[routing_policy]]\nmode = \"live\"\n\
        # 规则0:单叶\n[[routing_policy.conditional]]\nname = \"legal\"\n\
        target_model = \"gpt-4o\"\n\
        when = { type = \"tag\", key = \"role\", op = \"eq\", value = \"legal\" }\n\
        # 规则1:复杂嵌套\n[[routing_policy.conditional]]\nname = \"complex\"\n\
        target_model = \"claude-3\"\n\
        when = { type = \"all\", conditions = [ { type = \"tag\", key = \"role\", op = \"eq\", value = \"eng\" }, { type = \"not\", condition = { type = \"tag\", key = \"task\", op = \"eq\", value = \"trivial\" } } ] }\n";

#[test]
fn append_conditional_creates_array_and_roundtrips_when() {
    // 纯 mode 策略（无 conditional）→ 追加首条自动建数组,when 忠实往返。
    let cfg = "[[routing_policy]]\nmode = \"live\"\n";
    let when = Cond::All {
        conditions: vec![
            tag("role", "eq", "legal"),
            Cond::Model {
                op: "prefix".into(),
                value: "gpt-4".into(),
            },
        ],
    };
    let out = super::append_conditional_rule_in_config(cfg, "default", Some("r0"), "gpt-4o", &when)
        .expect("append 应成功");
    let seeds = fflocore_config::parse_routing_policies_str(&out).expect("parse 应成功");
    let rule = &seeds[0].conditional[0];
    assert_eq!(rule.target_model, "gpt-4o");
    assert_eq!(rule.name.as_deref(), Some("r0"));
    // 忠实往返:序列化前后 when 的 JSON 同构（builder ⇄ parser 对称）。
    assert_eq!(
        serde_json::to_value(&rule.when).unwrap(),
        serde_json::to_value(&when).unwrap(),
    );
}

#[test]
fn append_conditional_appends_keeps_existing_and_comments() {
    let when = tag("data_class", "eq", "secret");
    let out = super::append_conditional_rule_in_config(
        COND_FIXTURE,
        "default",
        None,
        "on-prem-model",
        &when,
    )
    .expect("append 应成功");
    let seeds = fflocore_config::parse_routing_policies_str(&out).expect("parse 应成功");
    assert_eq!(seeds[0].conditional.len(), 3, "原 2 条 + 新 1 条");
    assert_eq!(seeds[0].conditional[2].target_model, "on-prem-model");
    assert!(seeds[0].conditional[2].name.is_none(), "匿名规则无 name");
    assert!(out.contains("# 规则0:单叶"), "注释保留");
    assert!(out.contains("name = \"complex\""), "既有规则保留");
}

#[test]
fn append_conditional_accepts_nested_tree_roundtrips() {
    // C：任意嵌套树（All 含 Not）可提交 → 成功 + 忠实往返（B+ 的 WhenNotEditable 闸已拆）。
    let when = Cond::All {
        conditions: vec![
            tag("a", "eq", "1"),
            Cond::Not {
                condition: Box::new(tag("b", "eq", "2")),
            },
        ],
    };
    let out = super::append_conditional_rule_in_config(COND_FIXTURE, "default", None, "m", &when)
        .expect("C：嵌套树 append 应成功");
    let seeds = fflocore_config::parse_routing_policies_str(&out).expect("parse 应成功");
    let appended = seeds[0].conditional.last().expect("应有新规则");
    assert_eq!(
        serde_json::to_value(&appended.when).unwrap(),
        serde_json::to_value(&when).unwrap(),
        "嵌套树忠实往返"
    );
}

#[test]
fn append_conditional_deep_nested_tree_roundtrips() {
    // C：深嵌套（顶层 not 包 all 包 not 包 any，≥3 层）忠实往返。
    let when = Cond::Not {
        condition: Box::new(Cond::All {
            conditions: vec![
                tag("role", "eq", "legal"),
                Cond::Not {
                    condition: Box::new(Cond::Any {
                        conditions: vec![
                            Cond::Model {
                                op: "prefix".into(),
                                value: "gpt-4".into(),
                            },
                            Cond::Tenant {
                                field: "team".into(),
                                value: "vip".into(),
                            },
                        ],
                    }),
                },
            ],
        }),
    };
    let out = super::append_conditional_rule_in_config(
        "[[routing_policy]]\nmode = \"live\"\n",
        "default",
        Some("deep"),
        "m",
        &when,
    )
    .expect("深嵌套 append 应成功");
    let seeds = fflocore_config::parse_routing_policies_str(&out).expect("parse 应成功");
    assert_eq!(
        serde_json::to_value(&seeds[0].conditional[0].when).unwrap(),
        serde_json::to_value(&when).unwrap(),
    );
}

#[test]
fn append_conditional_double_negation_and_empty_group_roundtrip() {
    // C：not(not(leaf)) 后端宽容 + 忠实往返（文档化 vacuous 容忍，非意外；前端禁空组）。
    // 空 all/any 在写时即拒（不再"后端宽容"），由 validate_condition_seed 抛 InvalidWhen →
    // map_cond_err 转 400；防止写入后下次 rebuild_router 在 parse_route_condition 层 panic。
    let nn = Cond::Not {
        condition: Box::new(Cond::Not {
            condition: Box::new(tag("role", "eq", "x")),
        }),
    };
    let out = super::append_conditional_rule_in_config(
        "[[routing_policy]]\nmode = \"live\"\n",
        "default",
        None,
        "m",
        &nn,
    )
    .expect("not(not) append 应成功");
    let seeds = fflocore_config::parse_routing_policies_str(&out).unwrap();
    assert_eq!(
        serde_json::to_value(&seeds[0].conditional[0].when).unwrap(),
        serde_json::to_value(&nn).unwrap(),
    );

    // 空 All：写时必须拒（vacuous truth → 静默 match-all，写入后 reload 触发 parse panic）。
    let empty_all = Cond::All { conditions: vec![] };
    let err = super::append_conditional_rule_in_config(
        "[[routing_policy]]\nmode = \"live\"\n",
        "default",
        None,
        "m",
        &empty_all,
    )
    .expect_err("空 All 写时必须 400 拒收（vacuous truth 静默 match-all footgun）");
    assert!(
        matches!(err, super::CondErr::InvalidWhen(ref m) if m.contains("All 子条件列表不得为空")),
        "空 All 应得 InvalidWhen，实际：{err:?}",
    );

    // 空 Any：写时同样必须拒（vacuous falsity → 死规则）。
    let empty_any = Cond::Any { conditions: vec![] };
    let err2 = super::append_conditional_rule_in_config(
        "[[routing_policy]]\nmode = \"live\"\n",
        "default",
        None,
        "m",
        &empty_any,
    )
    .expect_err("空 Any 写时必须 400 拒收（vacuous falsity 死规则 footgun）");
    assert!(
        matches!(err2, super::CondErr::InvalidWhen(ref m) if m.contains("Any 子条件列表不得为空")),
        "空 Any 应得 InvalidWhen，实际：{err2:?}",
    );
}

#[test]
fn append_conditional_rejects_bad_op_and_empty_target() {
    assert!(matches!(
        super::append_conditional_rule_in_config(
            COND_FIXTURE,
            "default",
            None,
            "m",
            &tag("role", "bogus", "x"),
        ),
        Err(super::CondErr::InvalidWhen(_))
    ));
    assert!(matches!(
        super::append_conditional_rule_in_config(
            COND_FIXTURE,
            "default",
            None,
            "  ",
            &tag("role", "eq", "x"),
        ),
        Err(super::CondErr::InvalidInput(_))
    ));
}

#[test]
fn append_conditional_rejects_nested_empty_group() {
    // 嵌套空组（外层 All 非空、内层 Any 空）也必须拒——递归校验贯穿整个谓词树。
    let nested = Cond::All {
        conditions: vec![Cond::Any { conditions: vec![] }],
    };
    let err = super::append_conditional_rule_in_config(
        "[[routing_policy]]\nmode = \"live\"\n",
        "default",
        None,
        "m",
        &nested,
    )
    .expect_err("嵌套空 Any 写时必须 400 拒收");
    assert!(
        matches!(err, super::CondErr::InvalidWhen(ref m) if m.contains("Any 子条件列表不得为空")),
        "嵌套空 Any 应得 InvalidWhen，实际：{err:?}",
    );
}

#[test]
fn append_conditional_rejects_empty_leaf_value() {
    // 叶子匹配值空（含纯空白，trim 后空）写时即拒——镜像 boot 期 reject_empty_match_value，避免
    // 写入后下次 rebuild_router 在 parse 层 panic。Tag/Model/Tenant 三类叶子均守，递归贯穿。
    let base = "[[routing_policy]]\nmode = \"live\"\n";
    // ① 空 Tag value
    let err = super::append_conditional_rule_in_config(
        base,
        "default",
        None,
        "m",
        &tag("role", "eq", ""),
    )
    .expect_err("空 Tag value 写时必须 400 拒收");
    assert!(
        matches!(err, super::CondErr::InvalidWhen(ref m) if m.contains("匹配值不得为空")),
        "空 Tag value 应得 InvalidWhen，实际：{err:?}",
    );
    // ② 纯空白 Model value（trim 后为空）
    let err = super::append_conditional_rule_in_config(
        base,
        "default",
        None,
        "m",
        &Cond::Model {
            op: "prefix".into(),
            value: "   ".into(),
        },
    )
    .expect_err("纯空白 Model value 写时必须 400 拒收");
    assert!(
        matches!(err, super::CondErr::InvalidWhen(ref m) if m.contains("匹配值不得为空")),
        "纯空白 Model value 应得 InvalidWhen，实际：{err:?}",
    );
    // ③ 空 Tenant value，嵌套在非空 All 内——递归校验贯穿整个谓词树
    let nested = Cond::All {
        conditions: vec![Cond::Tenant {
            field: "org".into(),
            value: String::new(),
        }],
    };
    let err = super::append_conditional_rule_in_config(base, "default", None, "m", &nested)
        .expect_err("嵌套空 Tenant value 写时必须 400 拒收");
    assert!(
        matches!(err, super::CondErr::InvalidWhen(ref m) if m.contains("匹配值不得为空")),
        "嵌套空 Tenant value 应得 InvalidWhen，实际：{err:?}",
    );
}

#[test]
fn append_conditional_policy_not_found() {
    assert!(matches!(
        super::append_conditional_rule_in_config(
            COND_FIXTURE,
            "ghost",
            None,
            "m",
            &tag("role", "eq", "x"),
        ),
        Err(super::CondErr::PolicyNotFound)
    ));
}

#[test]
fn update_conditional_meta_only_preserves_when_bytes() {
    // when=None → 仅改 name/target_model,when 子树字节不动（对可编辑与复杂规则均适用）。
    let out = super::update_conditional_rule_in_config(
        COND_FIXTURE,
        "default",
        1,
        Some("complex-renamed"),
        "claude-3-5",
        None,
    )
    .expect("meta-only update 应成功");
    assert!(out.contains("target_model = \"claude-3-5\""), "target 改了");
    assert!(out.contains("name = \"complex-renamed\""), "name 改了");
    // 复杂 when 内联表字节原样保留。
    assert!(
        out.contains("when = { type = \"all\", conditions = [ { type = \"tag\""),
        "复杂 when 字节不动:\n{out}"
    );
}

#[test]
fn update_conditional_replaces_when_on_editable_rule() {
    let new_when = tag("role", "neq", "intern");
    let out = super::update_conditional_rule_in_config(
        COND_FIXTURE,
        "default",
        0,
        Some("legal"),
        "gpt-4o",
        Some(&new_when),
    )
    .expect("editable when 替换应成功");
    let seeds = fflocore_config::parse_routing_policies_str(&out).expect("parse 应成功");
    assert_eq!(
        serde_json::to_value(&seeds[0].conditional[0].when).unwrap(),
        serde_json::to_value(&new_when).unwrap(),
    );
}

#[test]
fn update_conditional_replaces_complex_when() {
    // C：规则1 原是复杂嵌套，带 when 改其谓词 → 成功覆盖（B+ 的 WhenReadOnly 闸已拆）；改成另一棵嵌套树验往返。
    let new_when = Cond::Any {
        conditions: vec![
            tag("role", "eq", "x"),
            Cond::Not {
                condition: Box::new(Cond::Model {
                    op: "prefix".into(),
                    value: "gpt".into(),
                }),
            },
        ],
    };
    let out = super::update_conditional_rule_in_config(
        COND_FIXTURE,
        "default",
        1,
        None,
        "claude-3",
        Some(&new_when),
    )
    .expect("C：覆盖复杂规则 when 应成功");
    let seeds = fflocore_config::parse_routing_policies_str(&out).expect("parse 应成功");
    assert_eq!(
        serde_json::to_value(&seeds[0].conditional[1].when).unwrap(),
        serde_json::to_value(&new_when).unwrap(),
        "复杂 when 被新树覆盖且往返"
    );
}

#[test]
fn update_conditional_rule_not_found() {
    assert!(matches!(
        super::update_conditional_rule_in_config(COND_FIXTURE, "default", 9, None, "m", None,),
        Err(super::CondErr::RuleNotFound)
    ));
}

#[test]
fn delete_conditional_removes_keeps_rest() {
    let out = super::delete_conditional_rule_in_config(COND_FIXTURE, "default", 0)
        .expect("delete 应成功");
    let seeds = fflocore_config::parse_routing_policies_str(&out).expect("parse 应成功");
    assert_eq!(seeds[0].conditional.len(), 1, "删一剩一");
    assert_eq!(seeds[0].conditional[0].name.as_deref(), Some("complex"));
}

#[test]
fn delete_conditional_rule_not_found() {
    assert!(matches!(
        super::delete_conditional_rule_in_config(COND_FIXTURE, "default", 5),
        Err(super::CondErr::RuleNotFound)
    ));
    // 无 conditional 的策略行 → RuleNotFound（非凭空报别的错）。
    assert!(matches!(
        super::delete_conditional_rule_in_config(
            "[[routing_policy]]\nmode = \"off\"\n",
            "default",
            0
        ),
        Err(super::CondErr::RuleNotFound)
    ));
}

#[test]
fn conditional_ops_reject_corrupt_toml() {
    assert!(matches!(
        super::delete_conditional_rule_in_config("garbage {{{", "default", 0),
        Err(super::CondErr::Corrupt(_))
    ));
}

/// remove_models_from_config:批量删,分「实删」与「未找到」,保留其余。
#[test]
fn remove_models_batch_partitions_removed_and_not_found() {
    let original = "[models.\"a\"]\nrouting = [\"x\"]\n\n[models.\"b\"]\nrouting = [\"y\"]\n";
    let (updated, removed, not_found) =
        super::remove_models_from_config(original, &["a".to_string(), "missing".to_string()])
            .expect("解析应成功");
    assert_eq!(removed, vec!["a".to_string()]);
    assert_eq!(not_found, vec!["missing".to_string()]);
    assert!(!updated.contains("\"a\""), "a 应被移除");
    assert!(updated.contains("\"b\""), "b 应保留");
}

// ---------------- P3 组织树（get_tenant_tree handler）----------------

use crate::tenant_admin::{TenantAdmin, TenantTree};
use fflocore_tenancy::model::{BudgetScope, Organization, Project, ResetWindow, Team, VirtualKey};
use fflocore_types::{ProjectId, TeamId, VirtualKeyId};
use rust_decimal::Decimal;

/// mock 租户读侧：返回固定组织树（含带 key_hash 的 vkey,验证出帧剔除）。捕获被检索的 org。
struct ReadingTenant {
    seen: Mutex<Vec<String>>,
}
#[async_trait::async_trait]
impl TenantAdmin for ReadingTenant {
    async fn list_orgs(&self) -> Result<Vec<Organization>, fflocore_tenancy::TenancyError> {
        let now = chrono::Utc::now();
        Ok(vec![Organization {
            id: OrgId::from("org_acme".to_string()),
            name: "Acme Corp".to_string(),
            created_at: now,
            updated_at: now,
        }])
    }

    async fn tree(&self, org: &OrgId) -> Result<TenantTree, fflocore_tenancy::TenancyError> {
        self.seen.lock().unwrap().push(org.0.clone());
        let now = chrono::Utc::now();
        Ok(TenantTree {
            org: Some(Organization {
                id: org.clone(),
                name: "Acme Corp".to_string(),
                created_at: now,
                updated_at: now,
            }),
            teams: vec![Team {
                id: TeamId("team-eng".into()),
                org_id: org.clone(),
                name: "Engineering".to_string(),
                created_at: now,
                updated_at: now,
            }],
            projects: vec![Project {
                id: ProjectId("proj-api".into()),
                team_id: TeamId("team-eng".into()),
                org_id: org.clone(),
                name: "API".to_string(),
                created_at: now,
                updated_at: now,
            }],
            vkeys: vec![VirtualKey {
                id: VirtualKeyId("vk-1".into()),
                org_id: org.clone(),
                team_id: TeamId("team-eng".into()),
                project_id: ProjectId("proj-api".into()),
                key_hash: "TOP-SECRET-HASH-must-not-leak".to_string(),
                allowed_models: vec!["gpt-4o".to_string()],
                label: "张三".to_string(),
                disabled: false,
                created_at: now,
                updated_at: now,
            }],
        })
    }

    async fn budgets(
        &self,
        org: &OrgId,
    ) -> Result<Vec<crate::tenant_admin::BudgetStatus>, fflocore_tenancy::TenancyError> {
        self.seen.lock().unwrap().push(format!("budgets:{}", org.0));
        Ok(vec![crate::tenant_admin::BudgetStatus {
            budget: fflocore_tenancy::model::Budget {
                id: "acme:org:acme".to_string(),
                org_id: org.0.clone(),
                scope_level: "org".to_string(),
                scope_id: org.0.clone(),
                amount: Decimal::new(10000, 2), // 100.00
                used: Decimal::ZERO,
                reset_window: Some("monthly".to_string()),
                soft_threshold: Some(Decimal::new(8, 1)), // 0.8
                hard_threshold: Some(Decimal::ONE),
            },
            spent: "42.50".to_string(),
        }])
    }

    async fn create_org(
        &self,
        id: &str,
        name: &str,
    ) -> Result<Organization, fflocore_tenancy::TenancyError> {
        self.seen.lock().unwrap().push(format!("create_org:{id}"));
        let now = chrono::Utc::now();
        Ok(Organization {
            id: OrgId(id.to_string()),
            name: name.to_string(),
            created_at: now,
            updated_at: now,
        })
    }

    async fn create_team(
        &self,
        org: &OrgId,
        id: &str,
        name: &str,
        actor: &str,
    ) -> Result<Team, fflocore_tenancy::TenancyError> {
        self.seen
            .lock()
            .unwrap()
            .push(format!("create_team:{}/{id} by {actor}", org.0));
        let now = chrono::Utc::now();
        Ok(Team {
            id: TeamId(id.to_string()),
            org_id: org.clone(),
            name: name.to_string(),
            created_at: now,
            updated_at: now,
        })
    }

    async fn create_project(
        &self,
        org: &OrgId,
        id: &str,
        team: &str,
        name: &str,
        actor: &str,
    ) -> Result<Project, fflocore_tenancy::TenancyError> {
        self.seen
            .lock()
            .unwrap()
            .push(format!("create_project:{}/{team}/{id} by {actor}", org.0));
        let now = chrono::Utc::now();
        Ok(Project {
            id: ProjectId(id.to_string()),
            team_id: TeamId(team.to_string()),
            org_id: org.clone(),
            name: name.to_string(),
            created_at: now,
            updated_at: now,
        })
    }

    async fn rename_org(
        &self,
        id: &str,
        name: &str,
    ) -> Result<Option<Organization>, fflocore_tenancy::TenancyError> {
        self.seen.lock().unwrap().push(format!("rename_org:{id}"));
        // 镜像生产语义:固定把 "no-such" 当不存在（404 路径可测）。
        if id == "no-such" {
            return Ok(None);
        }
        let now = chrono::Utc::now();
        Ok(Some(Organization {
            id: OrgId(id.to_string()),
            name: name.to_string(),
            created_at: now,
            updated_at: now,
        }))
    }

    async fn delete_org(&self, id: &str) -> Result<bool, fflocore_tenancy::TenancyError> {
        self.seen.lock().unwrap().push(format!("delete_org:{id}"));
        // 镜像生产语义:"no-such" 当不存在（删不到行）。
        Ok(id != "no-such")
    }

    async fn rename_team(
        &self,
        org: &OrgId,
        id: &str,
        name: &str,
        actor: &str,
    ) -> Result<bool, fflocore_tenancy::TenancyError> {
        self.seen
            .lock()
            .unwrap()
            .push(format!("rename_team:{}/{id}={name} by {actor}", org.0));
        Ok(id != "no-such")
    }

    async fn rename_project(
        &self,
        org: &OrgId,
        id: &str,
        name: &str,
        actor: &str,
    ) -> Result<bool, fflocore_tenancy::TenancyError> {
        self.seen
            .lock()
            .unwrap()
            .push(format!("rename_project:{}/{id}={name} by {actor}", org.0));
        Ok(id != "no-such")
    }

    async fn create_vkey(
        &self,
        org: &OrgId,
        team: &str,
        project: &str,
        allowed_models: &[String],
        label: &str,
        actor: &str,
    ) -> Result<(VirtualKey, String), fflocore_tenancy::TenancyError> {
        // id 由服务端铸造（真实走 generate_vkey_id;mock 用固定不透明 id 让断言确定）。
        let id = "vk_mockid";
        self.seen
            .lock()
            .unwrap()
            .push(format!("create_vkey:{}/{id} by {actor}", org.0));
        let now = chrono::Utc::now();
        let vk = VirtualKey {
            id: VirtualKeyId(id.to_string()),
            org_id: org.clone(),
            team_id: TeamId(team.to_string()),
            project_id: ProjectId(project.to_string()),
            key_hash: "MOCK-HASH-not-the-secret".to_string(),
            allowed_models: allowed_models.to_vec(),
            label: label.to_string(),
            disabled: false,
            created_at: now,
            updated_at: now,
        };
        // mock 明文（真实由 generate_vkey_secret 生成;handler 不该泄露 hash,只回此明文）。
        Ok((vk, "sk_mockplaintextsecret".to_string()))
    }

    async fn set_vkey_disabled(
        &self,
        org: &OrgId,
        id: &str,
        disabled: bool,
        actor: &str,
    ) -> Result<bool, fflocore_tenancy::TenancyError> {
        self.seen.lock().unwrap().push(format!(
            "set_vkey_disabled:{}/{id}={disabled} by {actor}",
            org.0
        ));
        // "ghost" 模拟不存在 → 0 行 → false（handler 应 404）。
        Ok(id != "ghost")
    }

    #[allow(clippy::too_many_arguments)]
    async fn update_vkey(
        &self,
        org: &OrgId,
        id: &str,
        team: &str,
        project: &str,
        allowed_models: &[String],
        label: &str,
        actor: &str,
    ) -> Result<Option<VirtualKey>, fflocore_tenancy::TenancyError> {
        self.seen
            .lock()
            .unwrap()
            .push(format!("update_vkey:{}/{id} by {actor}", org.0));
        // "ghost" 模拟本租户无此 key → None（handler 应 404）。
        if id == "ghost" {
            return Ok(None);
        }
        let now = chrono::Utc::now();
        Ok(Some(VirtualKey {
            id: VirtualKeyId(id.to_string()),
            org_id: org.clone(),
            team_id: TeamId(team.to_string()),
            project_id: ProjectId(project.to_string()),
            key_hash: "MOCK-HASH-not-the-secret".to_string(),
            allowed_models: allowed_models.to_vec(),
            label: label.to_string(),
            disabled: false,
            created_at: now,
            updated_at: now,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    async fn set_budget(
        &self,
        org: &OrgId,
        scope: BudgetScope,
        scope_id: &str,
        amount: Decimal,
        _soft: Option<Decimal>,
        _hard: Option<Decimal>,
        _window: ResetWindow,
    ) -> Result<String, fflocore_tenancy::TenancyError> {
        self.seen.lock().unwrap().push(format!(
            "set_budget:{}/{}/{scope_id}={amount} by",
            org.0,
            scope.as_db_str()
        ));
        Ok(format!("{}:{}:{scope_id}", org.0, scope.as_db_str()))
    }

    async fn delete_budget(
        &self,
        org: &OrgId,
        id: &str,
    ) -> Result<bool, fflocore_tenancy::TenancyError> {
        self.seen
            .lock()
            .unwrap()
            .push(format!("delete_budget:{}/{id}", org.0));
        // mock：id 含 "missing" 模拟 404（删不到），否则模拟命中删除。
        Ok(!id.contains("missing"))
    }

    async fn create_admin_credential(
        &self,
        org: &OrgId,
        role: &str,
        label: &str,
        actor: &str,
    ) -> Result<(fflocore_tenancy::model::OrgAdminCredential, String), fflocore_tenancy::TenancyError>
    {
        self.seen.lock().unwrap().push(format!(
            "create_admin_cred:{}/{role}/{label} by {actor}",
            org.0
        ));
        let now = chrono::Utc::now();
        Ok((
            fflocore_tenancy::model::OrgAdminCredential {
                id: "cred-1".to_string(),
                org_id: org.clone(),
                role: role.to_string(),
                label: label.to_string(),
                key_hash: "TOP-SECRET-HASH-must-not-leak".to_string(),
                disabled: false,
                created_at: now,
                updated_at: now,
            },
            "mk_mock_admin_cred_secret".to_string(),
        ))
    }

    async fn list_admin_credentials(
        &self,
        org: &OrgId,
    ) -> Result<Vec<fflocore_tenancy::model::OrgAdminCredential>, fflocore_tenancy::TenancyError>
    {
        self.seen
            .lock()
            .unwrap()
            .push(format!("list_admin_cred:{}", org.0));
        let now = chrono::Utc::now();
        Ok(vec![fflocore_tenancy::model::OrgAdminCredential {
            id: "cred-1".to_string(),
            org_id: org.clone(),
            role: "operator".to_string(),
            label: "ops-team".to_string(),
            key_hash: "TOP-SECRET-HASH-must-not-leak".to_string(),
            disabled: false,
            created_at: now,
            updated_at: now,
        }])
    }

    async fn admin_credential_role(
        &self,
        org: &OrgId,
        id: &str,
    ) -> Result<Option<String>, fflocore_tenancy::TenancyError> {
        self.seen
            .lock()
            .unwrap()
            .push(format!("admin_cred_role:{}/{id}", org.0));
        // 约定：id 含 "owner" → owner 角色（供 Owner 吊销守卫测试），否则 operator。
        let role = if id.contains("owner") {
            "owner"
        } else {
            "operator"
        };
        Ok(Some(role.to_string()))
    }

    async fn delete_admin_credential(
        &self,
        org: &OrgId,
        id: &str,
        actor: &str,
    ) -> Result<bool, fflocore_tenancy::TenancyError> {
        self.seen
            .lock()
            .unwrap()
            .push(format!("delete_admin_cred:{}/{id} by {actor}", org.0));
        Ok(true)
    }

    // ── RBAC Step 2c：break-glass mock 桩 ──

    async fn create_break_glass_request(
        &self,
        org: &OrgId,
        reason: &str,
        requested_by: &str,
        ttl_seconds: i32,
    ) -> Result<fflocore_tenancy::model::BreakGlassRequest, fflocore_tenancy::TenancyError> {
        self.seen.lock().unwrap().push(format!(
            "bg_request:{}/{reason} by {requested_by} ttl={ttl_seconds}",
            org.0
        ));
        Ok(fflocore_tenancy::model::BreakGlassRequest {
            id: "bg-1".to_string(),
            org_id: org.clone(),
            reason: reason.to_string(),
            requested_by: requested_by.to_string(),
            status: "pending".to_string(),
            approved_by: None,
            ttl_seconds,
            requested_at: chrono::Utc::now(),
            decided_at: None,
            expires_at: None,
            key_hash: None,
            key_plaintext: None,
        })
    }

    async fn list_break_glass_requests(
        &self,
        org: &OrgId,
    ) -> Result<Vec<fflocore_tenancy::model::BreakGlassRequest>, fflocore_tenancy::TenancyError>
    {
        self.seen.lock().unwrap().push(format!("bg_list:{}", org.0));
        Ok(vec![])
    }

    async fn get_break_glass_request(
        &self,
        org: &OrgId,
        id: &str,
    ) -> Result<Option<fflocore_tenancy::model::BreakGlassRequest>, fflocore_tenancy::TenancyError>
    {
        self.seen
            .lock()
            .unwrap()
            .push(format!("bg_get:{}/{id}", org.0));
        Ok(None)
    }

    async fn decide_break_glass_request(
        &self,
        org: &OrgId,
        id: &str,
        approve: bool,
        approver: &str,
    ) -> Result<Option<fflocore_tenancy::model::BreakGlassRequest>, fflocore_tenancy::TenancyError>
    {
        self.seen.lock().unwrap().push(format!(
            "bg_decide:{}/{id} approve={approve} by {approver}",
            org.0
        ));
        Ok(None)
    }

    async fn revoke_break_glass_request(
        &self,
        org: &OrgId,
        id: &str,
        actor: &str,
    ) -> Result<bool, fflocore_tenancy::TenancyError> {
        self.seen
            .lock()
            .unwrap()
            .push(format!("bg_revoke:{}/{id} by {actor}", org.0));
        Ok(true)
    }

    async fn has_active_break_glass(
        &self,
        org: &OrgId,
    ) -> Result<bool, fflocore_tenancy::TenancyError> {
        self.seen
            .lock()
            .unwrap()
            .push(format!("bg_active:{}", org.0));
        Ok(false)
    }

    async fn validate_break_glass_key(
        &self,
        org: &OrgId,
        _presented: &str,
    ) -> Result<Option<String>, fflocore_tenancy::TenancyError> {
        self.seen
            .lock()
            .unwrap()
            .push(format!("bg_validate_key:{}", org.0));
        Ok(None)
    }

    async fn expire_stale_break_glass(&self) -> Result<u64, fflocore_tenancy::TenancyError> {
        Ok(0)
    }

    // ── 企业 P1（plan W4/W5/W6）：现有用例只触 tenancy 结构树/凭证面，join-code/profile/events
    //    方法在此给最小 stub（返回空/未命中）；这些端点的专门行为验收在各自测试模块的专用 mock 里。──
    async fn create_join_code(
        &self,
        _org: &OrgId,
        _team: &str,
        _project: &str,
        _allowed_models: &[String],
        _label: &str,
        _expires_in_secs: i64,
        _actor: &str,
    ) -> Result<(fflocore_tenancy::model::JoinCode, String), fflocore_tenancy::TenancyError> {
        Err(fflocore_tenancy::TenancyError::CrossTenant(
            "ReadingTenant stub：join-code 行为验收用专用 mock".to_string(),
        ))
    }

    async fn list_join_codes(
        &self,
        _org: &OrgId,
    ) -> Result<Vec<fflocore_tenancy::model::JoinCode>, fflocore_tenancy::TenancyError> {
        Ok(vec![])
    }

    async fn revoke_join_code(
        &self,
        _org: &OrgId,
        _id: &str,
        _actor: &str,
    ) -> Result<bool, fflocore_tenancy::TenancyError> {
        Ok(false)
    }

    async fn redeem_join_code(
        &self,
        _code: &str,
    ) -> Result<
        (
            fflocore_tenancy::model::JoinCode,
            fflocore_tenancy::model::VirtualKey,
            String,
        ),
        fflocore_tenancy::JoinRedeemError,
    > {
        Err(fflocore_tenancy::JoinRedeemError::Invalid)
    }

    async fn get_org_profile(
        &self,
        _org: &OrgId,
    ) -> Result<Option<fflocore_tenancy::model::OrgProfileRow>, fflocore_tenancy::TenancyError>
    {
        Ok(None)
    }

    async fn put_org_profile(
        &self,
        _org: &OrgId,
        _document_json: &str,
        _expected_revision: Option<i64>,
        _actor: &str,
    ) -> Result<fflocore_tenancy::model::OrgProfileRow, fflocore_tenancy::ProfilePutError> {
        Err(fflocore_tenancy::ProfilePutError::Conflict { current: None })
    }

    async fn ingest_external_events(
        &self,
        _org: &OrgId,
        events: &[fflocore_tenancy::model::NewExternalEvent],
    ) -> Result<(u64, u64), fflocore_tenancy::TenancyError> {
        Ok((events.len() as u64, 0))
    }
}

fn tenant_state(reading: &Arc<ReadingTenant>) -> AppState {
    AppState::with_tenant_admin_and_admin_token(
        reading.clone() as Arc<dyn TenantAdmin>,
        TEST_ADMIN_TOKEN,
        None,
        None, // 无限流闸（rate_limiter=None → status=disabled）
    )
}

/// mock 限流闸:仅 `configured_limits` 有意义（控制台只读内省）;`check`/`record_tokens`
/// 在限流读路径上**不会被调用**,故 unreachable。限额 map 由测试注入。
struct ConfiguredLimitsGate {
    limits: std::collections::HashMap<String, fflocore_metering::RateLimit>,
}
#[async_trait::async_trait]
impl fflocore_metering::RateLimitGate for ConfiguredLimitsGate {
    async fn check(
        &self,
        _ctx: &fflocore_metering::RateLimitContext,
    ) -> fflocore_metering::RateLimitVerdict {
        unreachable!("限流只读视图不调用 check")
    }
    async fn record_tokens(&self, _vkey: &VirtualKeyId, _tokens: u64) {
        unreachable!("限流只读视图不调用 record_tokens")
    }
    fn configured_limits(&self) -> std::collections::HashMap<String, fflocore_metering::RateLimit> {
        self.limits.clone()
    }
}

/// tenant_admin + 注入限流闸（限流读视图的「已启用」路径验收）。
fn tenant_state_with_ratelimit(
    reading: &Arc<ReadingTenant>,
    gate: Arc<dyn fflocore_metering::RateLimitGate>,
) -> AppState {
    AppState::with_tenant_admin_and_admin_token(
        reading.clone() as Arc<dyn TenantAdmin>,
        TEST_ADMIN_TOKEN,
        None,
        Some(gate),
    )
}

/// get_tenant_tree 映射组织树 + **绝不出 key_hash**;reader 收到 org-scoped 检索。
#[tokio::test]
async fn get_tenant_tree_maps_and_omits_key_hash() {
    let reading = Arc::new(ReadingTenant {
        seen: Mutex::new(Vec::new()),
    });
    let app = build_router(tenant_state(&reading));
    let req = Request::builder()
        .method("GET")
        .uri("/admin/tenants/acme")
        .header("authorization", admin_bearer())
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();

    // 安全红线:序列化字节里**绝不**出现 key_hash 字段名或其值。
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(!text.contains("key_hash"), "出帧不得含 key_hash 字段");
    assert!(
        !text.contains("TOP-SECRET-HASH"),
        "出帧不得含 key_hash 值（密钥红线）"
    );

    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["org_id"], "acme");
    assert_eq!(v["org"]["name"], "Acme Corp");
    assert_eq!(v["teams"][0]["id"], "team-eng");
    assert_eq!(v["projects"][0]["team_id"], "team-eng");
    assert_eq!(v["vkeys"][0]["id"], "vk-1");
    assert_eq!(v["vkeys"][0]["allowed_models"][0], "gpt-4o");
    assert_eq!(v["vkeys"][0]["disabled"], false);
    assert_eq!(
        reading.seen.lock().unwrap().as_slice(),
        &["acme".to_string()]
    );
}

/// 路由级:配 admin token 但未配租户库（tenant_admin=None）→ 409。
#[tokio::test]
async fn get_tenant_tree_conflict_without_store() {
    let app = build_router(authed_state(None)); // admin_token 配了、tenant_admin=None
    let req = Request::builder()
        .method("GET")
        .uri("/admin/tenants/acme")
        .header("authorization", admin_bearer())
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
}

/// 路由级:无 admin token → 403（operator 门,组织树不泄露）。
#[tokio::test]
async fn get_tenant_tree_forbidden_without_admin_token() {
    let app = build_router(AppState::with_kernel(None));
    let req = Request::builder()
        .method("GET")
        .uri("/admin/tenants/acme")
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

/// get_budgets 映射四层预算 + 实算已用(货币串保精度);reader 收到 org-scoped 检索。
#[tokio::test]
async fn get_budgets_maps_amount_and_spent() {
    let reading = Arc::new(ReadingTenant {
        seen: Mutex::new(Vec::new()),
    });
    let app = build_router(tenant_state(&reading));
    let req = Request::builder()
        .method("GET")
        .uri("/admin/budgets/acme")
        .header("authorization", admin_bearer())
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["org_id"], "acme");
    assert_eq!(v["count"], 1);
    let b = &v["budgets"][0];
    assert_eq!(b["scope_level"], "org");
    assert_eq!(b["amount"], "100.00", "货币串保 Decimal 精度");
    assert_eq!(b["spent"], "42.50");
    assert_eq!(b["reset_window"], "monthly");
    assert_eq!(b["soft_threshold"], "0.8");
    assert!(
        reading
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|s| s == "budgets:acme"),
        "reader 须收到 org-scoped 预算检索"
    );
}

/// get_budgets 未配租户库 → 409;无 admin token → 403（operator 门）。
#[tokio::test]
async fn get_budgets_conflict_and_forbidden() {
    let app = build_router(authed_state(None)); // tenant_admin=None
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/admin/budgets/acme")
                .header("authorization", admin_bearer())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);

    let app2 = build_router(AppState::with_kernel(None)); // admin_token=None
    let resp2 = app2
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/admin/budgets/acme")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::FORBIDDEN);
}

// ---------------- delete_org dry-run 预览（#341 dry-run 线延伸到最不可逆端点）----------------

/// delete_org dry-run 预览:回级联「将删」计数 + 一次看全拦路护栏(blockers),**且租户库零写入**
/// (mock 捕获全部写动词)——「改前预览」承重保证。预览豁免 confirm;mock 组织有 1 个启用中 vkey、
/// 测试网关未配 CH → 活跃资源闸 + 留存配置闸都该在列。
#[tokio::test]
async fn delete_org_dry_run_previews_without_deleting() {
    let reading = Arc::new(ReadingTenant {
        seen: Mutex::new(Vec::new()),
    });
    let app = build_router(tenant_state(&reading));
    let req = Request::builder()
        .method("DELETE")
        .uri("/admin/tenants/acme?dry_run=true") // 无 confirm(预览豁免)、缺省 purge_content=true、force=false
        .header("authorization", admin_bearer())
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "预览应 200");
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["dry_run"].as_bool(), Some(true), "应标记为预览: {v}");
    assert_eq!(v["teams_deleted"], 1);
    assert_eq!(v["projects_deleted"], 1);
    assert_eq!(v["vkeys_deleted"], 1);
    assert_eq!(v["enabled_vkeys"], 1);
    assert_eq!(
        v["content_purged"], false,
        "未配 CH,落地不会清留存内容: {v}"
    );
    let blockers = v["blockers"].as_array().expect("应回 blockers 数组");
    assert_eq!(blockers.len(), 2, "活跃资源闸 + 留存配置闸都该被列出: {v}");
    assert!(
        blockers
            .iter()
            .any(|b| b.as_str().unwrap_or("").contains("force=true")),
        "应列活跃资源闸: {v}"
    );
    assert!(
        blockers
            .iter()
            .any(|b| b.as_str().unwrap_or("").contains("purge_content=false")),
        "应列留存配置闸: {v}"
    );
    // 承重保证:预览绝不触写动词——mock 只该看到 tree 读("acme"),没有 delete_org:。
    let seen = reading.seen.lock().unwrap();
    assert!(
        seen.iter().all(|s| !s.starts_with("delete_org:")),
        "预览不得删库: {seen:?}"
    );
}

/// 参数补齐(force=true + purge_content=false)后预览 blockers 应清空 = 按此参数落地将放行;
/// 依旧零写入。保留 id(default)预览同拒 400——保留 id 永远不可删,预览它没有意义。
#[tokio::test]
async fn delete_org_dry_run_force_no_purge_clears_blockers() {
    let reading = Arc::new(ReadingTenant {
        seen: Mutex::new(Vec::new()),
    });
    let app = build_router(tenant_state(&reading));
    let req = Request::builder()
        .method("DELETE")
        .uri("/admin/tenants/acme?dry_run=true&force=true&purge_content=false")
        .header("authorization", admin_bearer())
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["dry_run"].as_bool(), Some(true));
    assert_eq!(
        v["blockers"].as_array().map(Vec::len),
        Some(0),
        "force=true + purge_content=false 应无拦路闸: {v}"
    );
    assert_eq!(v["content_purged"], false, "purge_content=false 不清内容");
    assert!(
        reading
            .seen
            .lock()
            .unwrap()
            .iter()
            .all(|s| !s.starts_with("delete_org:")),
        "预览不得删库"
    );

    let reserved = Request::builder()
        .method("DELETE")
        .uri("/admin/tenants/default?dry_run=true")
        .header("authorization", admin_bearer())
        .body(Body::empty())
        .unwrap();
    let resp2 = app.oneshot(reserved).await.unwrap();
    assert_eq!(
        resp2.status(),
        StatusCode::BAD_REQUEST,
        "保留 id 预览同拒(与落地共享闸)"
    );
}

/// 落地路径回归钉子(delete_org 此前无 handler 级测试,借预览 PR 补上):confirm 缺失 → 422;
/// confirm 对但有启用 vkey 且无 force → 409 活跃资源闸。两路都不得触删库。
#[tokio::test]
async fn delete_org_real_path_gates_unchanged() {
    let reading = Arc::new(ReadingTenant {
        seen: Mutex::new(Vec::new()),
    });
    let app = build_router(tenant_state(&reading));

    let no_confirm = Request::builder()
        .method("DELETE")
        .uri("/admin/tenants/acme")
        .header("authorization", admin_bearer())
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(no_confirm).await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::UNPROCESSABLE_ENTITY,
        "落地缺 confirm 应 422(预览豁免不外溢到落地)"
    );

    let confirmed = Request::builder()
        .method("DELETE")
        .uri("/admin/tenants/acme?confirm=acme")
        .header("authorization", admin_bearer())
        .body(Body::empty())
        .unwrap();
    let resp2 = app.oneshot(confirmed).await.unwrap();
    assert_eq!(
        resp2.status(),
        StatusCode::CONFLICT,
        "1 个启用中 vkey 且无 force → 活跃资源闸 409"
    );
    assert!(
        reading
            .seen
            .lock()
            .unwrap()
            .iter()
            .all(|s| !s.starts_with("delete_org:")),
        "被闸拒的请求不得删库"
    );
}

// ---------------- P3 per-VKey 限流规则只读（get_ratelimits handler）----------------

fn vkey_fixture(id: &str, disabled: bool) -> VirtualKey {
    let now = chrono::Utc::now();
    VirtualKey {
        id: VirtualKeyId(id.to_string()),
        org_id: OrgId("acme".into()),
        team_id: TeamId("team-eng".into()),
        project_id: ProjectId("proj-api".into()),
        key_hash: "hash".to_string(),
        allowed_models: vec![],
        label: String::new(),
        disabled,
        created_at: now,
        updated_at: now,
    }
}

/// 纯函数 join:有规则的 vkey 标注 RPM/TPM + configured=true;无规则的 → null + configured=false;
/// 规则只设 RPM 时 TPM 仍 null;保序按树内 vkey。
#[test]
fn build_rate_limit_rules_annotates_configured_only() {
    use fflocore_metering::RateLimit;
    let mut configured = std::collections::HashMap::new();
    configured.insert(
        "vk-1".to_string(),
        RateLimit {
            rpm: Some(60),
            tpm: Some(100_000),
        },
    );
    configured.insert(
        "vk-rpm-only".to_string(),
        RateLimit {
            rpm: Some(10),
            tpm: None,
        },
    );
    let vkeys = vec![
        vkey_fixture("vk-1", false),
        vkey_fixture("vk-rpm-only", false),
        vkey_fixture("vk-unlimited", false), // 无规则
    ];
    let rules = super::build_rate_limit_rules(&vkeys, &configured);
    assert_eq!(rules.len(), 3, "逐 vkey 一条,保序");
    assert_eq!(rules[0].vkey_id, "vk-1");
    assert_eq!(rules[0].rpm, Some(60));
    assert_eq!(rules[0].tpm, Some(100_000));
    assert!(rules[0].configured);
    // 只设 RPM → TPM null,但仍算 configured（有显式规则项）。
    assert_eq!(rules[1].rpm, Some(10));
    assert_eq!(rules[1].tpm, None);
    assert!(rules[1].configured);
    // 无规则 → 双 null + 非 configured。
    assert_eq!(rules[2].rpm, None);
    assert_eq!(rules[2].tpm, None);
    assert!(!rules[2].configured);
}

/// 限流闸已启用:GET 200 + enabled=true + status=ok + 树内 vk-1 标注其 RPM/TPM。
#[tokio::test]
async fn get_ratelimits_enabled_annotates_rules() {
    use fflocore_metering::{RateLimit, RateLimitGate};
    let reading = Arc::new(ReadingTenant {
        seen: Mutex::new(Vec::new()),
    });
    let mut limits = std::collections::HashMap::new();
    limits.insert(
        "vk-1".to_string(),
        RateLimit {
            rpm: Some(120),
            tpm: Some(50_000),
        },
    );
    let gate: Arc<dyn RateLimitGate> = Arc::new(ConfiguredLimitsGate { limits });
    let app = build_router(tenant_state_with_ratelimit(&reading, gate));
    let req = Request::builder()
        .method("GET")
        .uri("/admin/ratelimits/acme")
        .header("authorization", admin_bearer())
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["org_id"], "acme");
    assert_eq!(v["enabled"], true);
    assert_eq!(v["status"], "ok");
    assert_eq!(v["count"], 1);
    let r = &v["rules"][0];
    assert_eq!(r["vkey_id"], "vk-1");
    assert_eq!(r["rpm"], 120);
    assert_eq!(r["tpm"], 50_000);
    assert_eq!(r["configured"], true);
    assert_eq!(r["project_id"], "proj-api");
}

/// 限流闸未启用（rate_limiter=None）:GET 仍 200,但 enabled=false + status=disabled +
/// 树内 vkey 全 configured=false（无规则生效）。
#[tokio::test]
async fn get_ratelimits_disabled_lists_vkeys_without_rules() {
    let reading = Arc::new(ReadingTenant {
        seen: Mutex::new(Vec::new()),
    });
    let app = build_router(tenant_state(&reading));
    let req = Request::builder()
        .method("GET")
        .uri("/admin/ratelimits/acme")
        .header("authorization", admin_bearer())
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["enabled"], false);
    assert_eq!(v["status"], "disabled");
    assert_eq!(v["count"], 1);
    assert_eq!(v["rules"][0]["vkey_id"], "vk-1");
    assert_eq!(v["rules"][0]["configured"], false);
    assert!(v["rules"][0]["rpm"].is_null());
}

/// get_ratelimits 未配租户库 → 409;无 admin token → 403（operator 门）。
#[tokio::test]
async fn get_ratelimits_conflict_and_forbidden() {
    let app = build_router(authed_state(None)); // tenant_admin=None
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/admin/ratelimits/acme")
                .header("authorization", admin_bearer())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);

    let app2 = build_router(AppState::with_kernel(None)); // admin_token=None
    let resp2 = app2
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/admin/ratelimits/acme")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::FORBIDDEN);
}

// ---------------- 阶段二 per-VKey 限流写（put_rate_limit handler + set_rate_limit_in_toml）----------------

/// 测试辅助：从限流 TOML 串里取某 vkey 行是否存在 + 其 rpm/tpm 整数值（对格式鲁棒，不靠字符串拼配）。
fn rl_row(toml_str: &str, vkey: &str) -> (bool, Option<i64>, Option<i64>) {
    let doc: toml_edit::DocumentMut = toml_str.parse().unwrap();
    let Some(rows) = doc.get("rate_limit").and_then(|i| i.as_array_of_tables()) else {
        return (false, None, None);
    };
    for t in rows.iter() {
        if t.get("virtual_key_id").and_then(|v| v.as_str()) == Some(vkey) {
            return (
                true,
                t.get("rpm").and_then(|v| v.as_integer()),
                t.get("tpm").and_then(|v| v.as_integer()),
            );
        }
    }
    (false, None, None)
}

/// 纯函数：空文档追加新行；改已有行；replace 语义清未设指标；两者皆 None 删整行；幂等；保留注释/其他行。
#[test]
fn set_rate_limit_in_toml_upsert_clear_remove() {
    // 空文档 → 追加（设 rpm+tpm）。
    let out = super::set_rate_limit_in_toml("", "vk-a", Some(60), Some(100_000)).unwrap();
    assert_eq!(rl_row(&out, "vk-a"), (true, Some(60), Some(100_000)));

    let original = "# 限流配置\n\
            [[rate_limit]]\n\
            virtual_key_id = \"vk-a\"\n\
            rpm = 10\n\
            tpm = 200\n\n\
            [[rate_limit]]\n\
            virtual_key_id = \"vk-b\"\n\
            rpm = 5\n";

    // 改已有行 + replace 语义（只给 rpm=99 → 删既有 tpm，不再限 TPM）+ 保留注释/其他行。
    let out = super::set_rate_limit_in_toml(original, "vk-a", Some(99), None).unwrap();
    assert!(out.contains("# 限流配置"), "注释保留（toml_edit）");
    assert_eq!(
        rl_row(&out, "vk-a"),
        (true, Some(99), None),
        "rpm 改 99、tpm 被删"
    );
    assert_eq!(rl_row(&out, "vk-b"), (true, Some(5), None), "其他行保留");

    // 改已有行：只给 tpm=300 → 删既有 rpm。
    let out = super::set_rate_limit_in_toml(original, "vk-a", None, Some(300)).unwrap();
    assert_eq!(
        rl_row(&out, "vk-a"),
        (true, None, Some(300)),
        "rpm 被删、tpm=300"
    );

    // 两者皆 None → 移除整行；其他行保留。
    let out = super::set_rate_limit_in_toml(original, "vk-a", None, None).unwrap();
    assert!(!rl_row(&out, "vk-a").0, "vk-a 行被移除");
    assert!(rl_row(&out, "vk-b").0, "vk-b 行保留");

    // 移除不存在 vkey → 幂等（不报错、原行皆在）。
    let out = super::set_rate_limit_in_toml(original, "vk-ghost", None, None).unwrap();
    assert!(
        rl_row(&out, "vk-a").0 && rl_row(&out, "vk-b").0,
        "幂等：原行皆在"
    );
}

/// 纯函数：坏 TOML → Err（handler 映射 502，绝不静默吞）。
#[test]
fn set_rate_limit_in_toml_rejects_bad_toml() {
    assert!(super::set_rate_limit_in_toml("this = = bad", "vk-a", Some(1), None).is_err());
}

/// 纯函数：同 vkey 重复行（历史/手工编辑）→ 改首行 + 删其余，规范化为单行（grok review P2）；
/// 移除时清全部重复行。消除「写侧改首行、reload 取末行」歧义。
#[test]
fn set_rate_limit_in_toml_dedups_duplicate_rows() {
    let dup = "[[rate_limit]]\n\
            virtual_key_id = \"vk-a\"\n\
            rpm = 1\n\n\
            [[rate_limit]]\n\
            virtual_key_id = \"vk-a\"\n\
            rpm = 2\n\n\
            [[rate_limit]]\n\
            virtual_key_id = \"vk-b\"\n\
            rpm = 9\n";
    // upsert vk-a → 仅剩一行(rpm=7) + vk-b 保留。
    let out = super::set_rate_limit_in_toml(dup, "vk-a", Some(7), None).unwrap();
    let doc: toml_edit::DocumentMut = out.parse().unwrap();
    let rows = doc
        .get("rate_limit")
        .and_then(|i| i.as_array_of_tables())
        .unwrap();
    let a_count = rows
        .iter()
        .filter(|t| t.get("virtual_key_id").and_then(|v| v.as_str()) == Some("vk-a"))
        .count();
    assert_eq!(a_count, 1, "重复 vk-a 行应规范化为单行");
    assert_eq!(rl_row(&out, "vk-a"), (true, Some(7), None));
    assert_eq!(
        rl_row(&out, "vk-b"),
        (true, Some(9), None),
        "他 vkey 行保留"
    );
    // 移除 vk-a（皆 None）→ 全部重复行清掉。
    let out2 = super::set_rate_limit_in_toml(dup, "vk-a", None, None).unwrap();
    assert!(!rl_row(&out2, "vk-a").0, "移除应清掉全部重复行");
    assert!(rl_row(&out2, "vk-b").0);
}

/// 写端点上限校验：rpm/tpm 超 i64::MAX → 400（早拒，绝不写出非法 TOML）。
#[tokio::test]
async fn put_rate_limit_overflow_400() {
    use fflocore_metering::RateLimitGate;
    let reading = Arc::new(ReadingTenant {
        seen: Mutex::new(Vec::new()),
    });
    let gate: Arc<dyn RateLimitGate> = Arc::new(ConfiguredLimitsGate {
        limits: std::collections::HashMap::new(),
    });
    let app = build_router(tenant_state_with_ratelimit(&reading, gate));
    let req = Request::builder()
        .method("PUT")
        .uri("/admin/ratelimits/acme")
        .header("authorization", admin_bearer())
        .header("content-type", "application/json")
        // 9300000000000000000 > i64::MAX(9223372036854775807)
        .body(Body::from(
            r#"{"vkey_id":"vk-1","rpm":9300000000000000000}"#,
        ))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

/// 写端点 org 隔离：目标 vkey 不在本组织树 → 404（**先于任何文件 IO**，不泄露他租户 vkey、不让跨租户改）。
#[tokio::test]
async fn put_rate_limit_cross_org_vkey_404() {
    use fflocore_metering::RateLimitGate;
    let reading = Arc::new(ReadingTenant {
        seen: Mutex::new(Vec::new()),
    });
    let gate: Arc<dyn RateLimitGate> = Arc::new(ConfiguredLimitsGate {
        limits: std::collections::HashMap::new(),
    });
    let app = build_router(tenant_state_with_ratelimit(&reading, gate));
    let req = Request::builder()
        .method("PUT")
        .uri("/admin/ratelimits/acme")
        .header("authorization", admin_bearer())
        .header("content-type", "application/json")
        .body(Body::from(r#"{"vkey_id":"vk-ghost","rpm":60}"#))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND, "树外 vkey 应 404");
}

/// 限流子系统未启用（rate_limiter=None）→ PUT 409（无可写规则）。
#[tokio::test]
async fn put_rate_limit_disabled_409() {
    let reading = Arc::new(ReadingTenant {
        seen: Mutex::new(Vec::new()),
    });
    let app = build_router(tenant_state(&reading)); // 无限流闸
    let req = Request::builder()
        .method("PUT")
        .uri("/admin/ratelimits/acme")
        .header("authorization", admin_bearer())
        .header("content-type", "application/json")
        .body(Body::from(r#"{"vkey_id":"vk-1","rpm":60}"#))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
}

/// vkey_id 为空白 → 400（先于 org 隔离拒空）。
#[tokio::test]
async fn put_rate_limit_empty_vkey_400() {
    use fflocore_metering::RateLimitGate;
    let reading = Arc::new(ReadingTenant {
        seen: Mutex::new(Vec::new()),
    });
    let gate: Arc<dyn RateLimitGate> = Arc::new(ConfiguredLimitsGate {
        limits: std::collections::HashMap::new(),
    });
    let app = build_router(tenant_state_with_ratelimit(&reading, gate));
    let req = Request::builder()
        .method("PUT")
        .uri("/admin/ratelimits/acme")
        .header("authorization", admin_bearer())
        .header("content-type", "application/json")
        .body(Body::from(r#"{"vkey_id":"  ","rpm":60}"#))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

/// 无 admin token → 403（operator 门，写端点不放行匿名）。
#[tokio::test]
async fn put_rate_limit_forbidden_without_token() {
    let app = build_router(AppState::with_kernel(None));
    let req = Request::builder()
        .method("PUT")
        .uri("/admin/ratelimits/acme")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"vkey_id":"vk-1","rpm":60}"#))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

// ---------------- P3 租户结构 CRUD 写（create_org/team/project handler）----------------

fn post_json(uri: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .header("authorization", admin_bearer())
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap()
}

// put_json 助手在下方 vkey 测试组已有定义（同模块可见）,此处直接复用。

/// 改部门名:200 + 回执;mock 收到 org-scoped 写 + actor 带角色（同事务审计在 tenancy 侧）。
#[tokio::test]
async fn rename_team_succeeds_and_threads_actor() {
    let reading = Arc::new(ReadingTenant {
        seen: Mutex::new(Vec::new()),
    });
    let app = build_router(tenant_state(&reading));
    let resp = app
        .oneshot(put_json(
            "/admin/tenants/acme/teams/team-eng",
            json!({"name": "平台组"}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v: Value =
        serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(v["id"], "team-eng");
    assert_eq!(v["name"], "平台组");
    assert!(
        reading
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|s| s == "rename_team:acme/team-eng=平台组 by admin:superadmin"),
        "写须 org-scoped + actor 带角色: {:?}",
        reading.seen.lock().unwrap()
    );
}

/// 改 org 名:200 + 返回更新实体（PUT 与 GET 同路径不同方法共存——路由注册回归锚）。
#[tokio::test]
async fn rename_org_succeeds_alongside_get_route() {
    let reading = Arc::new(ReadingTenant {
        seen: Mutex::new(Vec::new()),
    });
    let app = build_router(tenant_state(&reading));
    let resp = app
        .oneshot(put_json("/admin/tenants/acme", json!({"name": "Acme 2"})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v: Value =
        serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(v["id"], "acme");
    assert_eq!(v["name"], "Acme 2");
    assert!(
        reading
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|s| s == "rename_org:acme")
    );
}

/// 改名 404:不存在/他租户行同响应（隔离纪律,不泄露他租户 id 是否存在）。
#[tokio::test]
async fn rename_project_404_when_missing_or_cross_tenant() {
    let reading = Arc::new(ReadingTenant {
        seen: Mutex::new(Vec::new()),
    });
    let app = build_router(tenant_state(&reading));
    let resp = app
        .oneshot(put_json(
            "/admin/tenants/acme/projects/no-such",
            json!({"name": "X"}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

/// 改名空名 → 400（与 create 同校验口径）。
#[tokio::test]
async fn rename_org_rejects_empty_name() {
    let reading = Arc::new(ReadingTenant {
        seen: Mutex::new(Vec::new()),
    });
    let app = build_router(tenant_state(&reading));
    let resp = app
        .oneshot(put_json("/admin/tenants/acme", json!({"name": "  "})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

/// 建部门:201 + 返回实体;mock 收到 org-scoped 写 + **actor 带角色后缀**(F2 问责)。
#[tokio::test]
async fn create_team_succeeds_and_threads_actor() {
    let reading = Arc::new(ReadingTenant {
        seen: Mutex::new(Vec::new()),
    });
    let app = build_router(tenant_state(&reading));
    let resp = app
        .oneshot(post_json(
            "/admin/tenants/acme/teams",
            json!({"id": "team-x", "name": "Team X"}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["id"], "team-x");
    assert_eq!(v["name"], "Team X");
    // TEST token → single_superadmin;actor=None → "admin"。故 actor = "admin:superadmin"。
    assert!(
        reading
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|s| s == "create_team:acme/team-x by admin:superadmin"),
        "写须 org-scoped + actor 带角色: {:?}",
        reading.seen.lock().unwrap()
    );
}

/// 建 org:201 + 返回实体。
#[tokio::test]
async fn create_org_succeeds() {
    let reading = Arc::new(ReadingTenant {
        seen: Mutex::new(Vec::new()),
    });
    let app = build_router(tenant_state(&reading));
    let resp = app
        .oneshot(post_json(
            "/admin/tenants",
            json!({"id": "neworg", "name": "New Org"}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let v: Value =
        serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(v["id"], "neworg");
    assert!(
        reading
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|s| s == "create_org:neworg")
    );
}

/// 建项目:201,team 取自 path。
#[tokio::test]
async fn create_project_succeeds_with_team_in_path() {
    let reading = Arc::new(ReadingTenant {
        seen: Mutex::new(Vec::new()),
    });
    let app = build_router(tenant_state(&reading));
    let resp = app
        .oneshot(post_json(
            "/admin/tenants/acme/teams/team-x/projects",
            json!({"id": "proj-y", "name": "Proj Y"}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    assert!(
        reading
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.starts_with("create_project:acme/team-x/proj-y by admin:superadmin"))
    );
}

/// 空 id → 400（参数校验,不触 reader 写）。
#[tokio::test]
async fn create_team_rejects_empty_id() {
    let reading = Arc::new(ReadingTenant {
        seen: Mutex::new(Vec::new()),
    });
    let app = build_router(tenant_state(&reading));
    let resp = app
        .oneshot(post_json(
            "/admin/tenants/acme/teams",
            json!({"id": "  ", "name": "X"}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert!(reading.seen.lock().unwrap().is_empty(), "校验失败不触写");
}

/// 无 admin token → 403（operator 门,写不执行）。
#[tokio::test]
async fn create_team_forbidden_without_admin_token() {
    let app = build_router(AppState::with_kernel(None));
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/admin/tenants/acme/teams")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"id":"t","name":"T"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

/// 写错误分类:CrossTenant（越权/重复）→ 409;其余 → 502。
#[tokio::test]
async fn map_tenant_write_err_classifies_conflict() {
    use axum::response::IntoResponse;
    let conflict = super::map_tenant_write_err(
        "建部门",
        fflocore_tenancy::TenancyError::CrossTenant("dup".into()),
    );
    assert_eq!(conflict.into_response().status(), StatusCode::CONFLICT);
}

// ---------------- P3 虚拟 Key 签发 + 停用/启用 ----------------

/// 签发 vkey:201 + 返**一次性明文**(非 key_hash);**id 服务端铸造**(请求不带 id);actor 带角色。
#[tokio::test]
async fn create_vkey_returns_plaintext_once_not_hash() {
    let reading = Arc::new(ReadingTenant {
        seen: Mutex::new(Vec::new()),
    });
    let app = build_router(tenant_state(&reading));
    let resp = app
        .oneshot(post_json(
            "/admin/tenants/acme/vkeys",
            // 请求**不含 id**——服务端铸造不透明 id（业务语义在 team_id/project_id）。
            json!({"team_id": "team-eng", "project_id": "proj-api", "allowed_models": ["gpt-4o"]}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    // 安全红线:返回明文 secret,**绝不**返回 key_hash 字段名或 hash 值。
    assert!(text.contains("sk_mockplaintextsecret"), "应返回明文 secret");
    assert!(!text.contains("key_hash"), "不得出 key_hash 字段");
    assert!(!text.contains("MOCK-HASH"), "不得出 hash 值");
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    // id 由服务端返回（mock 铸造 vk_mockid;真实为 vk_+base62）。
    assert_eq!(v["id"], "vk_mockid", "id 服务端铸造、调用方不可指定");
    assert_eq!(v["secret"], "sk_mockplaintextsecret");
    assert_eq!(v["allowed_models"][0], "gpt-4o");
    assert_eq!(v["disabled"], false);
    assert!(
        reading
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|s| s == "create_vkey:acme/vk_mockid by admin:superadmin")
    );
}

/// 停用 vkey:200 disabled=true;启用:200 disabled=false。
#[tokio::test]
async fn disable_then_enable_vkey() {
    let reading = Arc::new(ReadingTenant {
        seen: Mutex::new(Vec::new()),
    });
    let app = build_router(tenant_state(&reading));
    let resp = app
        .oneshot(post_json(
            "/admin/tenants/acme/vkeys/vk-1/disable",
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v: Value =
        serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(v["disabled"], true);

    let app2 = build_router(tenant_state(&reading));
    let resp2 = app2
        .oneshot(post_json(
            "/admin/tenants/acme/vkeys/vk-1/enable",
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    let v2: Value =
        serde_json::from_slice(&to_bytes(resp2.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(v2["disabled"], false);
    assert!(
        reading
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|s| s == "set_vkey_disabled:acme/vk-1=true by admin:superadmin")
    );
}

/// 停用不存在的 vkey（mock "ghost" → 0 行）→ 404。
#[tokio::test]
async fn disable_nonexistent_vkey_is_404() {
    let reading = Arc::new(ReadingTenant {
        seen: Mutex::new(Vec::new()),
    });
    let app = build_router(tenant_state(&reading));
    let resp = app
        .oneshot(post_json(
            "/admin/tenants/acme/vkeys/ghost/disable",
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

/// 签发空 team_id → 400（不触 reader 写）。id 已由服务端铸造,故剩余必填校验为归属字段。
#[tokio::test]
async fn create_vkey_rejects_empty_team() {
    let reading = Arc::new(ReadingTenant {
        seen: Mutex::new(Vec::new()),
    });
    let app = build_router(tenant_state(&reading));
    let resp = app
        .oneshot(post_json(
            "/admin/tenants/acme/vkeys",
            json!({"team_id": "", "project_id": "p"}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert!(reading.seen.lock().unwrap().is_empty(), "校验失败不触写");
}

/// 更新 vkey:200 + 回更新后治理元数据(部门/项目/白名单);**绝不**回明文/hash;actor 带角色。
#[tokio::test]
async fn update_vkey_changes_team_project_models() {
    let reading = Arc::new(ReadingTenant {
        seen: Mutex::new(Vec::new()),
    });
    let app = build_router(tenant_state(&reading));
    let resp = app
            .oneshot(put_json(
                "/admin/tenants/acme/vkeys/vk-1",
                json!({"team_id": "team-ops", "project_id": "proj-bot", "allowed_models": ["claude-sonnet-4-5"]}),
            ))
            .await
            .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(!text.contains("key_hash"), "不得出 key_hash 字段");
    assert!(!text.contains("MOCK-HASH"), "不得出 hash 值");
    assert!(!text.contains("secret"), "更新不回明文");
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["id"], "vk-1");
    assert_eq!(v["team_id"], "team-ops");
    assert_eq!(v["project_id"], "proj-bot");
    assert_eq!(v["allowed_models"][0], "claude-sonnet-4-5");
    assert!(
        reading
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|s| s == "update_vkey:acme/vk-1 by admin:superadmin")
    );
}

/// 更新不存在的 vkey（mock "ghost" → None）→ 404。
#[tokio::test]
async fn update_nonexistent_vkey_is_404() {
    let reading = Arc::new(ReadingTenant {
        seen: Mutex::new(Vec::new()),
    });
    let app = build_router(tenant_state(&reading));
    let resp = app
        .oneshot(put_json(
            "/admin/tenants/acme/vkeys/ghost",
            json!({"team_id": "t", "project_id": "p"}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

/// 更新缺 team_id → 400（校验失败不触写）。
#[tokio::test]
async fn update_vkey_rejects_empty_team() {
    let reading = Arc::new(ReadingTenant {
        seen: Mutex::new(Vec::new()),
    });
    let app = build_router(tenant_state(&reading));
    let resp = app
        .oneshot(put_json(
            "/admin/tenants/acme/vkeys/vk-1",
            json!({"team_id": "", "project_id": "p"}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert!(reading.seen.lock().unwrap().is_empty(), "校验失败不触写");
}

// ---------------- P3 分层预算设值（set_budget handler）----------------

/// 设预算:200 + 返回 id;reader 收到解析后的 scope/amount。
#[tokio::test]
async fn set_budget_upserts_and_parses() {
    let reading = Arc::new(ReadingTenant {
        seen: Mutex::new(Vec::new()),
    });
    let app = build_router(tenant_state(&reading));
    let resp = app
            .oneshot(post_json(
                "/admin/tenants/acme/budgets",
                json!({"scope_level": "project", "scope_id": "proj-api", "amount": "1000.00", "soft_threshold": "0.8", "reset_window": "monthly"}),
            ))
            .await
            .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v: Value =
        serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(v["scope_level"], "project");
    assert_eq!(v["scope_id"], "proj-api");
    assert!(
        reading
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|s| s == "set_budget:acme/project/proj-api=1000.00 by"),
        "reader 须收到解析后的 scope/amount: {:?}",
        reading.seen.lock().unwrap()
    );
}

/// 非法 scope_level / reset_window / 负 amount / 坏货币串 → 400(不触写)。
#[tokio::test]
async fn set_budget_rejects_bad_inputs() {
    let cases = [
        json!({"scope_level": "galaxy", "scope_id": "x", "amount": "1"}),
        json!({"scope_level": "project", "scope_id": "p", "amount": "1", "reset_window": "weekly"}),
        json!({"scope_level": "project", "scope_id": "p", "amount": "-5"}),
        json!({"scope_level": "project", "scope_id": "p", "amount": "not-a-number"}),
        // codex P1：负软/硬阈占比(会令该 scope 流量即刻被阻断)。
        json!({"scope_level": "project", "scope_id": "p", "amount": "100", "hard_threshold": "-0.1"}),
        json!({"scope_level": "project", "scope_id": "p", "amount": "100", "soft_threshold": "-0.5"}),
        // codex P2：org 级 scope_id 与 path org(acme)不符 → 永不生效,拒。
        json!({"scope_level": "org", "scope_id": "wrong-org", "amount": "100"}),
    ];
    for body in cases {
        let reading = Arc::new(ReadingTenant {
            seen: Mutex::new(Vec::new()),
        });
        let app = build_router(tenant_state(&reading));
        let resp = app
            .oneshot(post_json("/admin/tenants/acme/budgets", body.clone()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "应 400: {body}");
        assert!(
            reading.seen.lock().unwrap().is_empty(),
            "校验失败不触写: {body}"
        );
    }
}

/// codex P2：org 级预算 scope_id == path org → 通过(对照上面的不符case)。
#[tokio::test]
async fn set_budget_org_scope_matching_id_ok() {
    let reading = Arc::new(ReadingTenant {
        seen: Mutex::new(Vec::new()),
    });
    let app = build_router(tenant_state(&reading));
    let resp = app
            .oneshot(post_json(
                "/admin/tenants/acme/budgets",
                json!({"scope_level": "org", "scope_id": "acme", "amount": "5000", "hard_threshold": "1.0"}),
            ))
            .await
            .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        reading
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|s| s == "set_budget:acme/org/acme=5000 by")
    );
}

/// 未配租户库 → 409;无 admin token → 403。
#[tokio::test]
async fn set_budget_conflict_and_forbidden() {
    let app = build_router(authed_state(None)); // tenant_admin=None
    let resp = app
        .oneshot(post_json(
            "/admin/tenants/acme/budgets",
            json!({"scope_level": "org", "scope_id": "acme", "amount": "100"}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
}

// ---------------- P3 分层预算删除（delete_budget handler）----------------

fn delete_budget_req(uri: &str) -> Request<Body> {
    Request::builder()
        .method("DELETE")
        .uri(uri)
        .header("authorization", admin_bearer())
        .body(Body::empty())
        .unwrap()
}

/// 删预算命中:200 + deleted=true;reader 收到 (org,id)。
#[tokio::test]
async fn delete_budget_ok() {
    let reading = Arc::new(ReadingTenant {
        seen: Mutex::new(Vec::new()),
    });
    let app = build_router(tenant_state(&reading));
    let resp = app
        .oneshot(delete_budget_req(
            "/admin/tenants/acme/budgets/acme:org:acme",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v: Value =
        serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(v["deleted"], true);
    assert_eq!(v["id"], "acme:org:acme");
    assert!(
        reading
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|s| s == "delete_budget:acme/acme:org:acme"),
        "reader 须收到 (org,id): {:?}",
        reading.seen.lock().unwrap()
    );
}

/// 删不到（他租户/已删）→ 404（mock 据 id 含 "missing" 模拟删不到）。
#[tokio::test]
async fn delete_budget_not_found_404() {
    let reading = Arc::new(ReadingTenant {
        seen: Mutex::new(Vec::new()),
    });
    let app = build_router(tenant_state(&reading));
    let resp = app
        .oneshot(delete_budget_req(
            "/admin/tenants/acme/budgets/acme:org:missing",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

/// 未配租户库 → 409。
#[tokio::test]
async fn delete_budget_conflict_when_no_store() {
    let app = build_router(authed_state(None)); // tenant_admin=None
    let resp = app
        .oneshot(delete_budget_req(
            "/admin/tenants/acme/budgets/acme:org:acme",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
}

// ── 上游凭证端点 ──

#[test]
fn validate_slot_accepts_convention_and_rejects_junk() {
    assert!(super::validate_slot("deepseek_api_key").is_ok());
    assert!(super::validate_slot("qwen3_api_key").is_ok());
    assert!(super::validate_slot("").is_err(), "空 slot 拒");
    assert!(super::validate_slot("DeepSeek").is_err(), "大写拒");
    assert!(super::validate_slot("a key").is_err(), "空格拒");
    assert!(
        super::validate_slot("a.b").is_err(),
        "点号拒（防 TOML key 注入）"
    );
    assert!(super::validate_slot("a=b\nc").is_err(), "换行/等号拒");
}

fn put_json(uri: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method("PUT")
        .uri(uri)
        .header("content-type", "application/json")
        .header("authorization", admin_bearer())
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap()
}

/// 未配可落盘后端（authed_state 无 FFLOCORE_TENANT_CREDENTIALS）→ GET 列空 + writable=false。
#[tokio::test]
async fn credentials_get_lists_empty_when_not_writable() {
    let app = build_router(authed_state(None));
    let req = Request::builder()
        .method("GET")
        .uri("/admin/credentials")
        .header("authorization", admin_bearer())
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["writable"], false, "无文件路径 → 不可落盘");
    assert!(v["slots"].as_array().unwrap().is_empty(), "无凭证 → 空");
}

/// 不可落盘后端 → PUT 合法 slot 返 409（提示走 env/Vault）。
#[tokio::test]
async fn credentials_put_conflict_when_not_writable() {
    let app = build_router(authed_state(None));
    let resp = app
        .oneshot(put_json(
            "/admin/credentials",
            json!({"slot": "deepseek_api_key", "secret": "sk-real-deepseek"}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    // 凭证红线:错误信封绝不回显 secret。
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    assert!(
        !String::from_utf8_lossy(&bytes).contains("sk-real-deepseek"),
        "错误响应不得含密钥明文"
    );
}

/// 不可落盘后端 → DELETE 返 409（删除前置闸 + 落审计,与 set 对称）。
#[tokio::test]
async fn credentials_delete_conflict_when_not_writable() {
    let app = build_router(authed_state(None));
    let req = Request::builder()
        .method("DELETE")
        .uri("/admin/credentials/deepseek_api_key")
        .header("authorization", admin_bearer())
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
}

/// 删 Key = 批量删这把 Key 下面的模型：不带 `cascade` 仍 409 禁删（活配置零改动）；带 `?cascade=true`
/// → 引用该槽的模型（含原生变体表）连同凭证一并消失，用别的槽的模型不受影响。
#[tokio::test]
async fn delete_credential_cascade_removes_referencing_models() {
    use fflocore_config::GatewayConfig;
    let uniq = format!("{:?}-{}", std::thread::current().id(), std::process::id());
    let cfg_path = std::env::temp_dir().join(format!("fflocore-cred-cascade-{uniq}.toml"));
    let creds_path = std::env::temp_dir().join(format!("fflocore-cred-cascade-{uniq}-creds.toml"));
    // doomed / doomed#anthropic：只挂 doomed_api_key 一条路 → 删该 key 时整模型删。
    // multi：同时挂 doomed_api_key 与 keeper_api_key → **只该少一条路、模型必须存活**（回归守护）。
    // keeper：只用 keeper_api_key → 完全不受影响。
    let cfg = "[models.\"doomed\"]\nrouting = [\"p\"]\n\n[models.\"doomed\".providers.p]\ntype = \"openai\"\napi_base = \"http://127.0.0.1:8099/v1\"\nmodel_name = \"m\"\napi_key_location = \"dynamic::doomed_api_key\"\n\n[models.\"doomed#anthropic\"]\nrouting = [\"pa\"]\n\n[models.\"doomed#anthropic\".providers.pa]\ntype = \"anthropic\"\napi_base = \"http://127.0.0.1:8099\"\nmodel_name = \"m\"\napi_key_location = \"dynamic::doomed_api_key\"\n\n[models.\"multi\"]\nrouting = [\"pd\", \"pk\"]\n\n[models.\"multi\".providers.pd]\ntype = \"openai\"\napi_base = \"http://127.0.0.1:8099/v1\"\nmodel_name = \"m\"\napi_key_location = \"dynamic::doomed_api_key\"\n\n[models.\"multi\".providers.pk]\ntype = \"openai\"\napi_base = \"http://127.0.0.1:8099/v1\"\nmodel_name = \"m\"\napi_key_location = \"dynamic::keeper_api_key\"\n\n[models.\"keeper\"]\nrouting = [\"k\"]\n\n[models.\"keeper\".providers.k]\ntype = \"openai\"\napi_base = \"http://127.0.0.1:8099/v1\"\nmodel_name = \"k\"\napi_key_location = \"dynamic::keeper_api_key\"\n";
    std::fs::write(&cfg_path, cfg).expect("写临时活配置");
    std::fs::write(
        &creds_path,
        "[__global__]\ndoomed_api_key = \"sk-doomed\"\nkeeper_api_key = \"sk-keeper\"\n",
    )
    .expect("写临时凭证库");

    let state = AppState::bootstrap(&GatewayConfig {
        tensorzero_config: Some(cfg_path.to_string_lossy().into_owned()),
        tenant_credentials: Some(creds_path.to_string_lossy().into_owned()),
        admin_token: Some(TEST_ADMIN_TOKEN.to_string()),
        ..GatewayConfig::default()
    })
    .await;
    let app = build_router(state);

    // ① 不带 cascade：仍被引用 → 409 且活配置一行没动（旧护栏对非交互调用方保持不变）。
    let req = Request::builder()
        .method("DELETE")
        .uri("/admin/credentials/doomed_api_key")
        .header("authorization", admin_bearer())
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::CONFLICT,
        "被引用且未带 cascade → 409"
    );
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    // 控制台据这两样做「二次确认再级联」：机器码分辨这不是普通 409，消息里列出服务端真要删的那批模型。
    assert_eq!(
        v["error"]["type"].as_str(),
        Some("credential_in_use"),
        "禁删应带专属机器码: {v}"
    );
    let msg = v["error"]["message"].as_str().unwrap_or_default();
    assert!(
        msg.contains("doomed") && msg.contains("doomed#anthropic"),
        "409 消息须列出实际引用的模型(含变体表): {msg}"
    );
    let listed: Vec<&str> = v["error"]["details"]["models"]
        .as_array()
        .expect("须回机器可读的引用模型清单")
        .iter()
        .map(|m| m.as_str().unwrap())
        .collect();
    assert_eq!(
        listed,
        vec!["doomed", "doomed#anthropic", "multi"],
        "details.models = 控制台二次确认要展示的那批: {v}"
    );
    // 其中只有单路的两个会被真删，multi 只是少一条路——两者后果不同，必须分开告知。
    let to_delete: Vec<&str> = v["error"]["details"]["models_to_delete"]
        .as_array()
        .expect("须回哪些模型会被整个删")
        .iter()
        .map(|m| m.as_str().unwrap())
        .collect();
    assert_eq!(
        to_delete,
        vec!["doomed", "doomed#anthropic"],
        "多路的 multi 不该出现在待删清单里: {v}"
    );
    // 定长指纹：控制台确认后原样回带（不回带整份清单——别名可含逗号/空格且长度无上界）。
    let version = v["error"]["details"]["reference_version"]
        .as_str()
        .expect("须回引用集指纹")
        .to_string();
    // 指纹绑的是**后果**（谁少一条路 / 谁被删），不是引用集——引用集不变但某模型的另一条路被删时，
    // 后果变、指纹必变，确认闸才拦得住那次「说好存活却被删」。
    let expected_outcome = super::RemoveProviderOutcome {
        updated_models: vec!["multi".to_string()],
        removed_models: vec!["doomed".to_string(), "doomed#anthropic".to_string()],
    };
    assert_eq!(
        version,
        super::outcome_version(&expected_outcome),
        "指纹须由当前级联后果算出: {v}"
    );
    assert_eq!(
        std::fs::read_to_string(&cfg_path).unwrap(),
        cfg,
        "禁删路径不得改活配置"
    );

    // ②a 带 cascade 但 expected_version 陈旧（模拟确认期间他人动了引用该槽的模型）→ 仍 409 要求按新
    // 集合重新确认，且活配置零改动：确认框展示的那批必须等于真正被删的那批。
    let req = Request::builder()
        .method("DELETE")
        .uri(format!(
            "/admin/credentials/doomed_api_key?cascade=true&expected_version={}",
            // 「以为只会删 doomed 一个」的陈旧后果指纹 → 与当前后果不符 → 必须被拦。
            super::outcome_version(&super::RemoveProviderOutcome {
                updated_models: vec![],
                removed_models: vec!["doomed".to_string()],
            })
        ))
        .header("authorization", admin_bearer())
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::CONFLICT,
        "确认集与当前引用集不符 → 409 重新确认"
    );
    assert_eq!(
        std::fs::read_to_string(&cfg_path).unwrap(),
        cfg,
        "重新确认路径不得改活配置"
    );

    // ② 带 cascade（且 expected_version = 上一步 409 给的指纹，即用户确认的就是这批）：基名 + 变体两条模型连同凭证一并删除，keeper 存活。
    let req = Request::builder()
        .method("DELETE")
        .uri(format!(
            "/admin/credentials/doomed_api_key?cascade=true&expected_version={version}"
        ))
        .header("authorization", admin_bearer())
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "级联删应 200");
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    let removed: Vec<&str> = v["removed_models"]
        .as_array()
        .expect("应回被整个删掉的模型")
        .iter()
        .map(|m| m.as_str().unwrap())
        .collect();
    assert_eq!(
        removed,
        vec!["doomed", "doomed#anthropic"],
        "只有再无 provider 可路由的才整个删（基名 + 原生变体表）: {v}"
    );
    let updated: Vec<&str> = v["updated_models"]
        .as_array()
        .expect("应回只少一条路的模型")
        .iter()
        .map(|m| m.as_str().unwrap())
        .collect();
    assert_eq!(
        updated,
        vec!["multi"],
        "多路模型只摘掉这条路、必须存活: {v}"
    );
    let after = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(
        !after.contains("[models.\"doomed\"]") && !after.contains("[models.\"doomed#anthropic\"]"),
        "引用该 key 的模型应已从活配置消失: {after}"
    );
    assert!(
        after.contains("[models.\"keeper\"]"),
        "用别的槽的模型应存活"
    );
    // 回归核心：multi 仍在，且只剩没被删那把 key 的那条路。
    assert!(
        after.contains("[models.\"multi\"]"),
        "多路模型必须存活（本次回归的核心）: {after}"
    );
    let doc: toml::Value = toml::from_str(&after).expect("摘除后仍是合法 TOML");
    let multi = &doc["models"]["multi"];
    assert_eq!(
        multi["routing"].as_array().unwrap().len(),
        1,
        "multi 应只剩一条路: {after}"
    );
    assert_eq!(
        multi["routing"][0].as_str(),
        Some("pk"),
        "剩下的应是没被删那把 key 的路"
    );
    assert!(
        !multi["providers"].as_table().unwrap().contains_key("pd"),
        "被删槽的 provider 子表应摘掉"
    );

    // 凭证本身也没了（GET 只剩 keeper_api_key）。
    let req = Request::builder()
        .method("GET")
        .uri("/admin/credentials")
        .header("authorization", admin_bearer())
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    let slots: Vec<&str> = v["slots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap())
        .collect();
    assert_eq!(
        slots,
        vec!["keeper_api_key"],
        "被级联删的槽应已从凭证库消失"
    );

    let _ = std::fs::remove_file(&cfg_path);
    let _ = std::fs::remove_file(&creds_path);
}

/// 非法 slot → 400（在可落盘判断之前先校验）。
#[tokio::test]
async fn credentials_put_rejects_invalid_slot() {
    let app = build_router(authed_state(None));
    let resp = app
        .oneshot(put_json(
            "/admin/credentials",
            json!({"slot": "Bad Slot", "secret": "sk"}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

/// 无 admin token → operator 门拦下（401，缺凭证），不进 handler。
#[tokio::test]
async fn credentials_put_unauthorized_without_token() {
    let app = build_router(authed_state(None));
    let req = Request::builder()
        .method("PUT")
        .uri("/admin/credentials")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({"slot": "deepseek_api_key", "secret": "sk"})).unwrap(),
        ))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

// ── B4b 留存档位 / 挖掘 opt-in 热切 ──

#[test]
fn set_tier_override_creates_updates_and_preserves_others() {
    // 空文件 → 追加新行。
    let out = super::set_tier_override_in_config("", "acme", "full").unwrap();
    assert!(out.contains("[[retention_tier]]"));
    assert!(out.contains("org_id = \"acme\""));
    assert!(out.contains("tier = \"full\""));
    // 既有行 + 注释 → 改该行 tier，保留其他行与注释。
    let original = "# 头注释\n[[retention_tier]]\norg_id = \"acme\"\ntier = \"metadata\"\n\n[[retention_tier]]\norg_id = \"globex\"\ntier = \"off\"\n";
    let out = super::set_tier_override_in_config(original, "acme", "full").unwrap();
    assert!(out.contains("# 头注释"), "保留注释");
    assert!(out.contains("tier = \"full\""), "acme 改 full");
    assert!(out.contains("org_id = \"globex\""), "globex 行保留");
    assert!(out.contains("tier = \"off\""), "globex 档位不动");
    // 解析失败 → Err（拒改）。
    assert!(super::set_tier_override_in_config("not = [valid", "x", "off").is_err());
}

#[test]
fn set_mining_optin_adds_removes_idempotent() {
    let out = super::set_mining_optin_in_config("", "acme", true).unwrap();
    assert!(out.contains("[[mining_optin]]"));
    assert!(out.contains("org_id = \"acme\""));
    // 幂等加入（已在不重复）。
    let twice = super::set_mining_optin_in_config(&out, "acme", true).unwrap();
    assert_eq!(twice.matches("org_id = \"acme\"").count(), 1, "不重复追加");
    // 移除。
    let removed = super::set_mining_optin_in_config(&out, "acme", false).unwrap();
    assert!(!removed.contains("org_id = \"acme\""), "移除该行");
    // 移除不存在幂等、解析失败 → Err。
    assert!(super::set_mining_optin_in_config("", "nope", false).is_ok());
    assert!(super::set_mining_optin_in_config("bad = [", "x", true).is_err());
}

/// 审计 run-1 回归（种子重复行）：写方必须把同 org 的重复行规范化为单行 / 全量清除——
/// boot 侧 HashMap/HashSet 取「后行胜」，只改/删首行会让 BYOK enforce、留存档位、挖矿授权
/// 在重启后静默回退或复活（镜像 set_rate_limit_in_toml_dedups_duplicate_rows）。
#[test]
fn per_org_seed_writers_normalize_duplicate_rows() {
    let dup_tier = "[[retention_tier]]\norg_id = \"acme\"\ntier = \"metadata\"\n\n[[retention_tier]]\norg_id = \"acme\"\ntier = \"full\"\n\n[[retention_tier]]\norg_id = \"globex\"\ntier = \"off\"\n";
    let out = super::set_tier_override_in_config(dup_tier, "acme", "full").unwrap();
    let doc: toml_edit::DocumentMut = out.parse().unwrap();
    let rows = doc
        .get("retention_tier")
        .and_then(|i| i.as_array_of_tables())
        .unwrap();
    let acme = rows
        .iter()
        .filter(|t| t.get("org_id").and_then(|v| v.as_str()) == Some("acme"))
        .count();
    assert_eq!(acme, 1, "重复 acme 行应规范化为单行");
    assert!(out.contains("org_id = \"globex\""), "他 org 行保留");
    assert!(out.contains("tier = \"full\""), "acme 落到目标档位");

    // 挖矿 opt-out：重复行必须**全部**移除（boot 建的是「存在即 opt-in」的 HashSet）。
    let dup_mining = "[[mining_optin]]\norg_id = \"acme\"\n\n[[mining_optin]]\norg_id = \"acme\"\n";
    let removed = super::set_mining_optin_in_config(dup_mining, "acme", false).unwrap();
    assert_eq!(
        removed.matches("org_id = \"acme\"").count(),
        0,
        "opt-out 应清掉全部重复行，防重启复活授权"
    );
    // 挖矿 opt-in 幂等路径也顺带归一化重复行。
    let deduped = super::set_mining_optin_in_config(dup_mining, "acme", true).unwrap();
    assert_eq!(deduped.matches("org_id = \"acme\"").count(), 1);

    // BYOK：upsert 归一化为单行；inherit（None）清全部重复行。
    let dup_byok = "[[byok_override]]\norg_id = \"acme\"\nmode = \"exempt\"\n\n[[byok_override]]\norg_id = \"acme\"\nmode = \"enforce\"\n";
    let out = super::set_byok_override_in_config(
        dup_byok,
        "acme",
        Some(fflocore_config::ByokMode::Enforce),
    )
    .unwrap();
    let doc: toml_edit::DocumentMut = out.parse().unwrap();
    let rows = doc
        .get("byok_override")
        .and_then(|i| i.as_array_of_tables())
        .unwrap();
    assert_eq!(
        rows.iter()
            .filter(|t| t.get("org_id").and_then(|v| v.as_str()) == Some("acme"))
            .count(),
        1,
        "重复 byok 行应规范化为单行"
    );
    let removed = super::set_byok_override_in_config(dup_byok, "acme", None).unwrap();
    assert!(
        !removed.contains("org_id = \"acme\""),
        "inherit 应清掉全部重复行"
    );
}

/// 审计 run-1 回归（路由模式开关）：重复选择子行（同 org / 重复 default）必须规范化为单行，
/// 否则 off/shadow/live 切换落在陈旧首行上、live router 仍按末行（后行胜）执行且跨重启持久。
#[test]
fn set_mode_in_routing_config_dedups_duplicate_rows() {
    // 重复 org 行：boot 侧生效的是末行 live；PUT off 应删除陈旧首行、把唯一行改成 off。
    let dup = "[[routing_policy]]\norg_id = \"acme\"\nmode = \"off\"\n\n[[routing_policy]]\norg_id = \"acme\"\nmode = \"live\"\n\n[[routing_policy]]\norg_id = \"globex\"\nmode = \"shadow\"\n";
    let out = super::set_mode_in_routing_config(dup, "acme", "off").unwrap();
    let doc: toml_edit::DocumentMut = out.parse().unwrap();
    let rows = doc
        .get("routing_policy")
        .and_then(|i| i.as_array_of_tables())
        .unwrap();
    let acme_rows: Vec<_> = rows
        .iter()
        .filter(|t| t.get("org_id").and_then(|v| v.as_str()) == Some("acme"))
        .collect();
    assert_eq!(acme_rows.len(), 1, "重复 acme 行应规范化为单行");
    assert_eq!(
        acme_rows[0].get("mode").and_then(|v| v.as_str()),
        Some("off"),
        "唯一保留行必须落到目标 mode"
    );
    assert!(out.contains("org_id = \"globex\""), "他 org 行保留");

    // 重复 default 行（无 org_id）：同样归一化，只留一行且落到目标 mode。
    let dup_default = "[[routing_policy]]\nmode = \"live\"\n\n[[routing_policy]]\nmode = \"off\"\n";
    let out =
        super::set_mode_in_routing_config(dup_default, super::DEFAULT_ROUTING_ORG, "off").unwrap();
    let doc: toml_edit::DocumentMut = out.parse().unwrap();
    let rows = doc
        .get("routing_policy")
        .and_then(|i| i.as_array_of_tables())
        .unwrap();
    assert_eq!(rows.len(), 1, "重复 default 行应规范化为单行");
    assert_eq!(
        rows.iter()
            .next()
            .unwrap()
            .get("mode")
            .and_then(|v| v.as_str()),
        Some("off")
    );

    // 无匹配行仍为 PolicyNotFound（开关不凭空建策略，语义不变）。
    assert!(matches!(
        super::set_mode_in_routing_config(dup, "nope", "off"),
        Err(super::SetModeError::PolicyNotFound)
    ));
}

/// `FFLOCORE_CREDENTIAL_ROTATION_FILE` 是进程级 env，改它的用例须串行（同 [`HOME_ENV_LOCK`] 理由）。
static ROTATION_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// 端到端（走真 router + admin 门）：轮换池 `PUT` 的三种归宿——
/// 未配池文件 → 409（不是静默成功）；配了 → 200 且**落盘 + 热切**双双生效；非法池 → 400 且不落盘。
#[tokio::test]
async fn admin_put_credential_rotation_persists_and_hot_swaps() {
    let _guard = ROTATION_ENV_LOCK.lock().await;
    let pools = json!({"pools": [{
        "base": "sensenova_api_key",
        "members": ["sensenova_api_key", "sensenova2_api_key"],
    }]});

    // ① 未配 FFLOCORE_CREDENTIAL_ROTATION_FILE → 409（池来自只读 inline env，改不了）。
    unsafe { std::env::remove_var("FFLOCORE_CREDENTIAL_ROTATION_FILE") };
    let resp = build_router(authed_state(None))
        .oneshot(put_json_with_admin(
            "/admin/credentials/rotation",
            pools.clone(),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT, "没配池文件应 409");

    // ② 配了文件 → 200；池落盘（启动侧解析器读得回）且运行时已热切（禁删护栏立刻认新成员）。
    let dir = temp_home("rotation");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("credential-rotation.toml");
    std::fs::write(&path, "# 保留我\n").unwrap();
    unsafe { std::env::set_var("FFLOCORE_CREDENTIAL_ROTATION_FILE", &path) };
    let state = authed_state(None);
    let resp = build_router(state.clone())
        .oneshot(put_json_with_admin(
            "/admin/credentials/rotation",
            pools.clone(),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v: Value =
        serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(
        v["rotation_pools"][0]["members"][1].as_str(),
        Some("sensenova2_api_key"),
        "出参回显新池"
    );
    assert_eq!(v["rotation_writable"].as_bool(), Some(true));
    assert_eq!(
        v["rotation"]["sensenova2_api_key"].as_str(),
        Some("sensenova_api_key"),
        "禁删护栏用的成员→base 索引同步刷新"
    );
    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert!(on_disk.contains("# 保留我"), "运维注释不被吃掉");
    assert_eq!(
        fflocore_config::parse_credential_rotation_toml(&on_disk).unwrap()["sensenova_api_key"],
        vec!["sensenova_api_key", "sensenova2_api_key"],
        "落盘内容能被启动侧解析器读回（否则下次重启 fail-fast）"
    );
    assert_eq!(
        state
            .credential_rotation_membership()
            .get("sensenova2_api_key")
            .map(String::as_str),
        Some("sensenova_api_key"),
        "运行时已热切（无需重启）"
    );

    // ③ 非法池（成员不足 2）→ 400，且磁盘上那份好池一个字节不动。
    let resp = build_router(state.clone())
        .oneshot(put_json_with_admin(
            "/admin/credentials/rotation",
            json!({"pools": [{"base": "a_api_key", "members": ["a_api_key"]}]}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        on_disk,
        "校验失败不落盘"
    );

    // ④ 缺 `pools` / 键拼错 → 422 打回，**绝不**被 serde 默认成空表而静默清空全部池（codex P1）。
    for (body, why) in [
        (json!({}), "缺 pools 字段"),
        (json!({"poolz": []}), "键拼错（deny_unknown_fields）"),
    ] {
        let resp = build_router(state.clone())
            .oneshot(put_json_with_admin("/admin/credentials/rotation", body))
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{why} 应打回而非清空"
        );
    }
    assert!(
        !state.credential_rotation_pools().is_empty(),
        "④ 之后池仍在（没被静默清空）"
    );

    // ⑤ 乐观并发：带陈旧 expected_version → 409，池与磁盘均不动；带当前令牌 → 放行（codex P2）。
    let stale = build_router(state.clone())
        .oneshot(put_json_with_admin(
            "/admin/credentials/rotation",
            json!({"pools": [], "expected_version": "deadbeefdeadbeef"}),
        ))
        .await
        .unwrap();
    assert_eq!(stale.status(), StatusCode::CONFLICT, "陈旧令牌应 409");
    assert!(
        !state.credential_rotation_pools().is_empty(),
        "409 后池不动（没被陈旧的全量表抹掉）"
    );
    let current = super::rotation_version(&state.credential_rotation_pools());
    let ok = build_router(state.clone())
        .oneshot(put_json_with_admin(
            "/admin/credentials/rotation",
            json!({"pools": [], "expected_version": current}),
        ))
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK, "令牌相符应放行");
    assert!(
        state.credential_rotation_pools().is_empty(),
        "显式 pools:[] 才是清空的唯一表达"
    );

    unsafe { std::env::remove_var("FFLOCORE_CREDENTIAL_ROTATION_FILE") };
    let _ = std::fs::remove_dir_all(&dir);
}

/// 轮换池写侧（`PUT /admin/credentials/rotation` 的纯函数层）：全量重写 `[rotation]` 表、
/// 保留运维手写的注释、清空 = 留空表；文件被手改坏 → `Err`（拒改而非覆盖）。
#[test]
fn set_rotation_pools_replaces_whole_table_and_keeps_comments() {
    use super::RotationPoolView;
    let pool = |base: &str, members: &[&str]| RotationPoolView {
        base: base.to_string(),
        members: members.iter().map(|s| s.to_string()).collect(),
    };
    let original = "# 运维手写的说明，不该被吃掉\n[rotation]\nold_api_key = [\"old_api_key\", \"old2_api_key\"]\n";
    let out = super::set_rotation_pools_in_config(
        original,
        &[pool(
            "sensenova_api_key",
            &["sensenova_api_key", "sensenova2_api_key"],
        )],
    )
    .unwrap();
    assert!(out.contains("# 运维手写的说明"), "保留注释");
    assert!(!out.contains("old_api_key"), "旧池被全量替换掉（全量语义）");
    assert!(out.contains("sensenova2_api_key"), "新池落盘");
    // 回环：写出来的文件必须能被启动侧解析器读回同一份池（否则下次重启 fail-fast）。
    let back = fflocore_config::parse_credential_rotation_toml(&out).expect("写出的文件可解析");
    assert_eq!(
        back["sensenova_api_key"],
        vec!["sensenova_api_key", "sensenova2_api_key"]
    );
    // 清空 = 删掉整张表（仍是合法空池文件）。
    let cleared = super::set_rotation_pools_in_config(&out, &[]).unwrap();
    assert!(!cleared.contains("sensenova"), "清空后无池");
    assert!(cleared.contains("[rotation]"), "留空表（表头带着运维注释）");
    assert!(cleared.contains("# 运维手写的说明"), "清空也保留注释");
    assert!(
        fflocore_config::parse_credential_rotation_toml(&cleared)
            .unwrap()
            .is_empty()
    );
    // 坏文件 / 被手改成非数组表 → 拒改。
    assert!(super::set_rotation_pools_in_config("bad = [", &[]).is_err());
    assert!(
        super::set_rotation_pools_in_config("rotation = 1\n", &[]).is_err(),
        "类型不对时报错而非静默覆盖运维内容"
    );
}

/// 轮换池写侧校验：写坏配置在**入口**就被 400 拦下，而不是落盘后等下次重启 fail-fast 才炸。
/// 前四条与启动侧解析器逐条对应；最后一条（同一成员跨池）是**写侧独有**的更严一档——
/// 启动侧刻意不加，免得让一份已在跑的池文件下次重启起不来。
#[test]
fn validate_rotation_pools_rejects_same_cases_as_startup_parser() {
    use super::RotationPoolView;
    let pool = |base: &str, members: &[&str]| RotationPoolView {
        base: base.to_string(),
        members: members.iter().map(|s| s.to_string()).collect(),
    };
    // 合法：成员保序保重复。
    let ok = super::validate_rotation_pools(&[pool(
        "a_api_key",
        &["a_api_key", "b_api_key", "b_api_key"],
    )])
    .expect("合法池");
    assert_eq!(ok["a_api_key"].len(), 3, "重复成员保留 = 加权");
    // 两个池各自内部重复同一个成员，但彼此不共用 —— 加权 + 多池并存，必须放行。
    super::validate_rotation_pools(&[
        pool("a_api_key", &["a_api_key", "b_api_key", "b_api_key"]),
        pool("c_api_key", &["c_api_key", "d_api_key", "d_api_key"]),
    ])
    .expect("池内重复 = 加权，不是跨池共用");
    for (pools, why) in [
        (vec![pool("a_api_key", &["a_api_key"])], "成员不足 2"),
        (
            vec![
                pool("a_api_key", &["a_api_key", "b_api_key"]),
                pool("a_api_key", &["a_api_key", "c_api_key"]),
            ],
            "base 重复",
        ),
        (
            vec![
                pool("a_api_key", &["a_api_key", "b_api_key"]),
                pool("c_api_key", &["c_api_key", "a_api_key"]),
            ],
            "成员引用他池 base",
        ),
        (
            vec![pool("A-Key", &["a_api_key", "b_api_key"])],
            "slot 名非法",
        ),
        (
            vec![
                pool("a_api_key", &["a_api_key", "shared_api_key"]),
                pool("c_api_key", &["c_api_key", "shared_api_key"]),
            ],
            "同一非-base 成员横跨两个池（写侧独有）",
        ),
    ] {
        let err = super::validate_rotation_pools(&pools).expect_err(why);
        assert_eq!(err.status, StatusCode::BAD_REQUEST, "{why} 应 400");
    }
}

#[test]
fn set_byok_override_adds_changes_removes_idempotent() {
    use fflocore_config::ByokMode;
    // 追加 enforce。
    let out =
        super::set_byok_override_in_config("", "paying-corp", Some(ByokMode::Enforce)).unwrap();
    assert!(out.contains("[[byok_override]]"));
    assert!(out.contains("org_id = \"paying-corp\""));
    assert!(out.contains("mode = \"enforce\""));
    // 改同一 org 为 exempt（原地改 mode，不重复追加行）。
    let changed =
        super::set_byok_override_in_config(&out, "paying-corp", Some(ByokMode::Exempt)).unwrap();
    assert_eq!(
        changed.matches("org_id = \"paying-corp\"").count(),
        1,
        "改模式不重复追加行"
    );
    assert!(changed.contains("mode = \"exempt\""), "mode 改 exempt");
    assert!(!changed.contains("mode = \"enforce\""), "旧 enforce 被替换");
    // inherit（None）= 移除该 org 行（幂等）。
    let removed = super::set_byok_override_in_config(&out, "paying-corp", None).unwrap();
    assert!(
        !removed.contains("org_id = \"paying-corp\""),
        "inherit 移除该行（回归继承 fleet）"
    );
    // 移除不存在幂等、解析失败 → Err。
    assert!(super::set_byok_override_in_config("", "nope", None).is_ok());
    assert!(super::set_byok_override_in_config("bad = [", "x", Some(ByokMode::Enforce)).is_err());
}

// ── 删组织：配置文件 per-org 行/表外科清除（纯函数）──

#[test]
fn remove_org_rows_in_config_removes_matching_keeps_default_and_others() {
    // 默认行（无 org_id）+ 两个 org 行；删 acme 只动 acme。
    let toml = "[[routing_policy]]\nmode = \"shadow\"\n\
            [[routing_policy]]\norg_id = \"acme\"\nmode = \"live\"\n\
            [[routing_policy]]\norg_id = \"globex\"\nmode = \"off\"\n";
    let (out, n) = super::remove_org_rows_in_config(toml, "routing_policy", "acme").unwrap();
    assert_eq!(n, 1, "删 1 行 acme");
    assert!(!out.contains("acme"), "acme 行已删");
    assert!(out.contains("globex"), "他租户 globex 保留");
    assert!(
        out.contains("mode = \"shadow\""),
        "默认行（无 org_id）保留——不误删平台默认策略"
    );
    // 幂等：再删 acme = 0 行。
    let (_, n2) = super::remove_org_rows_in_config(&out, "routing_policy", "acme").unwrap();
    assert_eq!(n2, 0, "已无 acme，幂等 0");
    // 无此表 → 0；解析失败 → Err。
    assert_eq!(
        super::remove_org_rows_in_config("", "routing_policy", "x")
            .unwrap()
            .1,
        0
    );
    assert!(super::remove_org_rows_in_config("bad = [", "routing_policy", "x").is_err());
}

#[test]
fn remove_org_rows_clears_duplicate_rows() {
    // 同 org 多行（异常态但须全清，不留残行）。
    let toml = "[[byok_override]]\norg_id = \"dup\"\nmode = \"enforce\"\n\
            [[byok_override]]\norg_id = \"dup\"\nmode = \"exempt\"\n";
    let (out, n) = super::remove_org_rows_in_config(toml, "byok_override", "dup").unwrap();
    assert_eq!(n, 2, "重复行全清");
    assert!(!out.contains("dup"));
}

#[test]
fn org_pii_active_prefers_override_else_default() {
    let snap = crate::state::RetentionConfigSnapshot {
        guardrail_default_pii_active: true,
        guardrail_overrides: vec![("acme".to_string(), false)],
        ..Default::default()
    };
    assert!(!super::org_pii_active(&snap, "acme"), "覆盖关 → false");
    assert!(super::org_pii_active(&snap, "other"), "未覆盖 → 默认 true");
}

fn put_tier_req(org: &str, tier: &str) -> Request<Body> {
    Request::builder()
        .method("PUT")
        .uri(format!("/admin/retention/{org}/tier"))
        .header("authorization", admin_bearer())
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({"tier": tier})).unwrap(),
        ))
        .unwrap()
}

/// 非法档位串 → 400（早于 env 检查，确定性）。
#[tokio::test]
async fn put_retention_tier_rejects_bad_tier() {
    let app = build_router(authed_state(None));
    let resp = app.oneshot(put_tier_req("acme", "bogus")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

/// 保留值 default 拒切（默认档是 env，运行期不可热切）→ 400。
#[tokio::test]
async fn put_retention_tier_rejects_default_org() {
    let app = build_router(authed_state(None));
    let resp = app
        .oneshot(put_tier_req("default", "metadata"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

/// full 档前置校验：无 PII guardrail 的 org 拒切 full → 400（复用 F11 闸，早于 sink/env 检查，确定性）。
#[tokio::test]
async fn put_retention_tier_rejects_full_without_pii_guardrail() {
    let app = build_router(authed_state(None));
    let resp = app.oneshot(put_tier_req("acme", "full")).await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::BAD_REQUEST,
        "full 无 PII guardrail → F11 拒切"
    );
}

/// 无运行时 sink（authed_state 不注入留存）→ 档位无处可热换 → 503（codex P2：不写文件、不返假成功，
/// 避免 GET 漂移）。早于 env 检查，故确定性（valid 非 full 档绕过 ①②③ 直达 sink 闸）。
#[tokio::test]
async fn put_retention_tier_returns_503_without_sink() {
    let app = build_router(authed_state(None));
    let resp = app.oneshot(put_tier_req("acme", "metadata")).await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "无 sink → 留存未启用,档位不可热切"
    );
}
