//! GDPR 级联删除触库测试（CH + MinIO）。默认 `cargo test` 跳过
//! （`#[cfg_attr(not(feature = "test-containers"), ignore)]` 编译期门）；CI 集成 job 用
//! `cargo test -p fflocore-retention --features test-containers` 让 `fflocore_testsupport` 起临时 ClickHouse + MinIO
//! 真跑。本地复现：设 `FFLOCORE_TEST_CLICKHOUSE_URL` + 四个 `FFLOCORE_TEST_S3_*`（env 优先，缺则 testsupport 起容器）+
//!   `cargo test -p fflocore-retention --test gdpr_delete -- --ignored`。

use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use fflocore_retention::{ClickHouseClient, GdprEraser, RetentionEraser, S3Client};

static TEST_TS: LazyLock<DateTime<Utc>> = LazyLock::new(Utc::now);

/// 本文件 6 个用例共用**同一张** `inference_records`（同进程 → testsupport 的 OnceCell 只起一个 CH
/// 容器），libtest 又默认并行跑 → 它们的 CH mutation 会互相交错。实测（ClickHouse `23.3.8.21-alpine`，
/// 即 `testcontainers_modules` 0.15 钉的默认镜像）：`hard_erase_tenant` 的**重量级**
/// `ALTER TABLE … DELETE` 与并发的**轻量** `DELETE FROM` 相撞时，轻量删会被**静默丢弃**——语句返 200、
/// 行却**永久**留着（40 次采样漏删 2~4 次；再轮询 10s 也不归零，故这是真漏删、不是读延迟）。
/// 去掉并发重量级 ALTER 后同样采样 0/40；生产镜像 `24-alpine`（24.10）同场景 0/100，不受影响。
///
/// 故按「重量级 mutation 与任何其它 mutation 互斥」上锁：`hard_erase_tenant` 用例取 **write**（独占），
/// 其余用例取 **read**（彼此仍并行——轻量删之间实测不相撞）。tokio 的锁不 poison，
/// 某用例 panic 不会连坐其它用例。
static CH_MUTATION_LOCK: LazyLock<tokio::sync::RwLock<()>> =
    LazyLock::new(|| tokio::sync::RwLock::new(()));

/// 「删完 count 应为 N」类断言的收敛等待上限 / 轮询间隔。
const SETTLE_TIMEOUT: Duration = Duration::from_secs(5);
const SETTLE_POLL: Duration = Duration::from_millis(100);

/// 取 CH 客户端 + 建表；env 优先，否则 testsupport 起临时容器；无 Docker 且非 CI 自跳。
async fn ch_or_skip() -> Option<ClickHouseClient> {
    let url = fflocore_testsupport::clickhouse_url().await?;
    let ch = ClickHouseClient::from_url(&url).expect("CH URL 应可解析");
    ch.ensure_table().await.expect("建表应成功");
    Some(ch)
}

/// 取 S3 客户端并幂等自建 bucket；env 优先，否则 testsupport 起临时 MinIO；无 Docker 且非 CI 自跳。
async fn s3_or_skip() -> Option<S3Client> {
    let cfg = fflocore_testsupport::s3_config().await?;
    let s3 = S3Client::new(
        &cfg.endpoint,
        &cfg.bucket,
        &cfg.access_key,
        &cfg.secret_key,
        &cfg.region,
    )
    .expect("S3Client 构造应成功");
    s3.ensure_bucket().await.expect("bucket 幂等自建应成功");
    Some(s3)
}

/// 构一行 metadata 档 JSONEachRow（含可选 s3 keys，full 档级联用）。
fn row(org: &str, trace: &str, req_key: &str, resp_key: &str, thinking_key: &str) -> String {
    serde_json::json!({
        "org_id": org, "ts": TEST_TS.to_rfc3339(), "trace_id": trace, "request_id": "",
        "team_id": "", "project_id": "", "virtual_key_id": "", "model": "m", "provider": "",
        "finish_reason": "stop", "streaming": 0, "input_tokens": 1, "output_tokens": 2,
        "reasoning_tokens": 0, "cached_tokens": 0, "cache_write_tokens": 0, "cost_usd": null,
        "latency_ms": 5, "route_decision": "m",
        "retention_tier": if req_key.is_empty() { "metadata" } else { "full" },
        "req_s3_key": req_key, "resp_s3_key": resp_key, "thinking_s3_key": thinking_key,
    })
    .to_string()
}

/// 计数 helper：`SELECT count() … FORMAT TabSeparated` → usize。
async fn count_org(ch: &ClickHouseClient, org: &str) -> u64 {
    let txt = ch
        .query_with_params(
            "SELECT count() FROM inference_records WHERE org_id = {org:String} FORMAT TabSeparated",
            &[("org", org)],
        )
        .await
        .expect("count 查询应成功");
    txt.trim().parse().expect("count 应为整数")
}

async fn count_trace(ch: &ClickHouseClient, org: &str, trace: &str) -> u64 {
    let txt = ch
        .query_with_params(
            "SELECT count() FROM inference_records WHERE org_id = {org:String} AND trace_id = {tid:String} FORMAT TabSeparated",
            &[("org", org), ("tid", trace)],
        )
        .await
        .expect("count 查询应成功");
    txt.trim().parse().expect("count 应为整数")
}

/// 等 `count_trace` 收敛到 `expected`（最多 [`SETTLE_TIMEOUT`]，每 [`SETTLE_POLL`] 复查一次；
/// 首探即命中就立刻返回，正常路径零额外耗时）。
///
/// 删除后的计数断言一律走此处而非裸 `assert_eq!`：CH lightweight DELETE 实测**是同步的**
/// （23.3 内部钉死同步；24.x 由 `lightweight_deletes_sync` 默认 2 保证），但断言不该押在
/// 「跑哪个 CH 版本、sync 档位是几」上——换版本或有人调低档位，裸断言就会变成随负载翻脸的 flaky。
async fn wait_trace_count(
    ch: &ClickHouseClient,
    org: &str,
    trace: &str,
    expected: u64,
    what: &str,
) {
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        let got = count_trace(ch, org, trace).await;
        if got == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}：等 {SETTLE_TIMEOUT:?} 仍未收敛——count_trace(org={org}, trace={trace}) = {got}，期望 {expected}"
        );
        tokio::time::sleep(SETTLE_POLL).await;
    }
}

/// [`wait_trace_count`] 的整租户版（同样的收敛语义与理由）。
async fn wait_org_count(ch: &ClickHouseClient, org: &str, expected: u64, what: &str) {
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        let got = count_org(ch, org).await;
        if got == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}：等 {SETTLE_TIMEOUT:?} 仍未收敛——count_org(org={org}) = {got}，期望 {expected}"
        );
        tokio::time::sleep(SETTLE_POLL).await;
    }
}

/// Task 3.1：CH scoped delete——trace 级带 org 隔离、租户级清整 org，绝不波及他租户。
#[tokio::test]
#[cfg_attr(not(feature = "test-containers"), ignore)]
async fn ch_scoped_delete_trace_then_tenant_isolated() {
    let _guard = CH_MUTATION_LOCK.read().await; // 与重量级 ALTER 互斥（见 CH_MUTATION_LOCK）
    let Some(ch) = ch_or_skip().await else {
        eprintln!("[skip] 未设 FFLOCORE_TEST_CLICKHOUSE_URL");
        return;
    };
    let ch = Arc::new(ch);
    let (org_a, org_b) = ("gdpr-ch-a", "gdpr-ch-b");
    // 干净起点：清掉历史残留（幂等）。
    let eraser = GdprEraser::new(ch.clone(), None);
    eraser.erase_tenant(org_a).await.unwrap();
    eraser.erase_tenant(org_b).await.unwrap();

    // 插：org-A 两 trace、org-B 一 trace。
    ch.insert_json_each_row(
        "inference_records",
        &[
            row(org_a, "t1", "", "", ""),
            row(org_a, "t2", "", "", ""),
            row(org_b, "t3", "", "", ""),
        ],
    )
    .await
    .expect("插入应成功");

    assert_eq!(count_org(&ch, org_a).await, 2, "org-A 起始 2 行");
    assert_eq!(count_org(&ch, org_b).await, 1, "org-B 起始 1 行");

    // trace 级删 org-A/t1：t1 清零、org-A 仍剩 t2、org-B 不动。
    eraser
        .erase_trace(org_a, "t1")
        .await
        .expect("trace 删应成功");
    wait_trace_count(&ch, org_a, "t1", 0, "t1 应清零").await;
    wait_org_count(&ch, org_a, 1, "org-A 应剩 t2").await;
    // 隔离断言（org-B 全程不该被动）用即时断言：它期望的是「此刻就没被误删」，等待反而会掩盖问题。
    assert_eq!(count_org(&ch, org_b).await, 1, "org-B 不受 trace 删影响");

    // 租户级删 org-A：org-A 清零、org-B 仍在。
    eraser.erase_tenant(org_a).await.expect("租户删应成功");
    wait_org_count(&ch, org_a, 0, "org-A 应清零").await;
    assert_eq!(
        count_org(&ch, org_b).await,
        1,
        "org-B 不受租户删影响（隔离）"
    );

    // 收尾清理。
    eraser.erase_tenant(org_b).await.unwrap();
}

/// 并发 put `n` 个小对象到 `prefix` 下（限并发 64，避免 localhost 套接字风暴）。
async fn put_many(s3: &Arc<S3Client>, prefix: &str, n: usize) {
    let mut set = tokio::task::JoinSet::new();
    for i in 0..n {
        if set.len() >= 64 {
            set.join_next().await.unwrap().unwrap();
        }
        let s3 = s3.clone();
        let key = format!("{prefix}obj-{i:05}.json");
        set.spawn(async move {
            s3.put(&key, b"{}".to_vec(), "application/json")
                .await
                .expect("put 应成功");
        });
    }
    while let Some(r) = set.join_next().await {
        r.unwrap();
    }
}

/// Task 3.2：full 档 trace 级级联——删 tc1 的 3 个 S3 对象 + CH 行；他 trace（tc2）对象/行不动（隔离）。
#[tokio::test]
#[cfg_attr(not(feature = "test-containers"), ignore)]
async fn full_archive_trace_cascade_deletes_s3_and_ch() {
    let _guard = CH_MUTATION_LOCK.read().await; // 与重量级 ALTER 互斥（见 CH_MUTATION_LOCK）
    let (Some(ch), Some(s3)) = (ch_or_skip().await, s3_or_skip().await) else {
        eprintln!("[skip] 未设 CH/S3 测试 env");
        return;
    };
    let ch = Arc::new(ch);
    let s3 = Arc::new(s3);
    let org = "gdpr-s3-cascade";
    let eraser = GdprEraser::new(ch.clone(), Some(s3.clone()));
    eraser.erase_tenant(org).await.unwrap(); // 干净起点

    // tc1：3 个 full 对象（req/resp/thinking）。
    let base = format!("{org}/2026/06/06/tc1");
    let k_req = format!("{base}/request.json");
    let k_resp = format!("{base}/response.json");
    let k_think = format!("{base}/thinking.json");
    for k in [&k_req, &k_resp, &k_think] {
        s3.put(k, b"{}".to_vec(), "application/json")
            .await
            .expect("put 应成功");
    }
    // tc2：1 个对象（隔离对照）。
    let k_other = format!("{org}/2026/06/06/tc2/request.json");
    s3.put(&k_other, b"{}".to_vec(), "application/json")
        .await
        .expect("put 应成功");

    ch.insert_json_each_row(
        "inference_records",
        &[
            row(org, "tc1", &k_req, &k_resp, &k_think),
            row(org, "tc2", &k_other, "", ""),
        ],
    )
    .await
    .expect("插入应成功");

    // 删 tc1：3 个 S3 对象 + CH 行去掉。
    let summary = eraser
        .erase_trace(org, "tc1")
        .await
        .expect("trace 删应成功");
    assert_eq!(summary.s3_objects_deleted, 3, "应删 tc1 的 3 个 S3 对象");
    assert!(s3.get(&k_req).await.unwrap().is_none(), "request 对象应删");
    assert!(
        s3.get(&k_resp).await.unwrap().is_none(),
        "response 对象应删"
    );
    assert!(
        s3.get(&k_think).await.unwrap().is_none(),
        "thinking 对象应删"
    );
    wait_trace_count(&ch, org, "tc1", 0, "CH tc1 行应删").await;

    // 隔离：tc2 的对象与行不受 tc1 删影响（即时断言——期望「此刻没被误删」，等待会掩盖问题）。
    assert!(
        s3.get(&k_other).await.unwrap().is_some(),
        "tc2 对象不受 tc1 删影响（隔离）"
    );
    assert_eq!(count_trace(&ch, org, "tc2").await, 1, "CH tc2 行仍在");

    eraser.erase_tenant(org).await.unwrap(); // 收尾
}

/// Task 3.2：租户级 >1000 对象——list 分页取回全部、erase_tenant 批删至**无残留**（兑现「无残留」红线）。
#[tokio::test]
#[cfg_attr(not(feature = "test-containers"), ignore)]
async fn s3_tenant_pagination_no_residue_over_1000() {
    let _guard = CH_MUTATION_LOCK.read().await; // 与重量级 ALTER 互斥（见 CH_MUTATION_LOCK）
    let (Some(ch), Some(s3)) = (ch_or_skip().await, s3_or_skip().await) else {
        eprintln!("[skip] 未设 CH/S3 测试 env");
        return;
    };
    let ch = Arc::new(ch);
    let s3 = Arc::new(s3);
    let org = "gdpr-s3-big";
    let eraser = GdprEraser::new(ch.clone(), Some(s3.clone()));
    eraser.erase_tenant(org).await.unwrap(); // 干净起点

    // 建 1001 对象（>S3 单页 1000 上限 → 强制分页）。
    let prefix = format!("{org}/bulk/");
    put_many(&s3, &prefix, 1001).await;

    // list 分页应取回全部 >1000。
    let listed = s3
        .list_prefix(&format!("{org}/"))
        .await
        .expect("list 应成功");
    assert!(
        listed.len() >= 1001,
        "分页应取回 >1000 全部对象, got {}",
        listed.len()
    );

    // 租户级删：批删全部 S3 对象。
    let summary = eraser.erase_tenant(org).await.expect("租户删应成功");
    assert!(
        summary.s3_objects_deleted >= 1001,
        "应删 >1000 全部对象, deleted {}",
        summary.s3_objects_deleted
    );

    // 无残留：删后前缀 list 为空。
    let after = s3
        .list_prefix(&format!("{org}/"))
        .await
        .expect("list 应成功");
    assert!(
        after.is_empty(),
        "租户级删后前缀应无残留, got {}",
        after.len()
    );
}

/// Task 3.4：幂等——重复删（trace / 租户）不报错；删已删的对象/行均 Ok（被遗忘权可安全重放）。
#[tokio::test]
#[cfg_attr(not(feature = "test-containers"), ignore)]
async fn delete_is_idempotent_on_repeat() {
    let _guard = CH_MUTATION_LOCK.read().await; // 与重量级 ALTER 互斥（见 CH_MUTATION_LOCK）
    let (Some(ch), Some(s3)) = (ch_or_skip().await, s3_or_skip().await) else {
        eprintln!("[skip] 未设 CH/S3 测试 env");
        return;
    };
    let ch = Arc::new(ch);
    let s3 = Arc::new(s3);
    let org = "gdpr-idem";
    let eraser = GdprEraser::new(ch.clone(), Some(s3.clone()));
    eraser.erase_tenant(org).await.unwrap(); // 干净起点

    // full 档单 trace：1 个对象 + CH 行。
    let key = format!("{org}/2026/06/06/ti/request.json");
    s3.put(&key, b"{}".to_vec(), "application/json")
        .await
        .unwrap();
    ch.insert_json_each_row("inference_records", &[row(org, "ti", &key, "", "")])
        .await
        .unwrap();

    // 第一次删：对象 + 行去掉。
    let first = eraser.erase_trace(org, "ti").await.expect("首删应成功");
    assert_eq!(first.s3_objects_deleted, 1);
    wait_trace_count(&ch, org, "ti", 0, "首删后 ti 应清零").await;

    // 第二次删（已删）：幂等 Ok、删 0 对象、count 仍 0。
    let second = eraser
        .erase_trace(org, "ti")
        .await
        .expect("重复删应幂等 Ok");
    assert_eq!(second.s3_objects_deleted, 0, "对象已删 → 0");
    wait_trace_count(&ch, org, "ti", 0, "重复删后 ti 仍应为 0").await;

    // 租户级重复删（空）也幂等。
    eraser.erase_tenant(org).await.expect("空租户删应幂等 Ok");
    wait_org_count(&ch, org, 0, "空租户删后应为 0").await;
}

/// Task 3.4：硬擦除补充路径——`mutations_sync=2` 即时物理擦除（ADR 0003 D6）；删后 count 0、无残留。
#[tokio::test]
#[cfg_attr(not(feature = "test-containers"), ignore)]
async fn hard_erase_tenant_physically_removes_and_no_residue() {
    // **独占**：本用例是全文件唯一发重量级 `ALTER TABLE … DELETE` 的——它与并发轻量删相撞会让后者
    // 静默漏删（见 CH_MUTATION_LOCK），故必须与其它用例串行。
    let _guard = CH_MUTATION_LOCK.write().await;
    let (Some(ch), Some(s3)) = (ch_or_skip().await, s3_or_skip().await) else {
        eprintln!("[skip] 未设 CH/S3 测试 env");
        return;
    };
    let ch = Arc::new(ch);
    let s3 = Arc::new(s3);
    let org = "gdpr-hard";
    let eraser = GdprEraser::new(ch.clone(), Some(s3.clone()));
    eraser.hard_erase_tenant(org).await.unwrap(); // 干净起点

    let key = format!("{org}/2026/06/06/th/request.json");
    s3.put(&key, b"{}".to_vec(), "application/json")
        .await
        .unwrap();
    ch.insert_json_each_row("inference_records", &[row(org, "th", &key, "", "")])
        .await
        .unwrap();
    assert_eq!(count_org(&ch, org).await, 1, "起始 1 行");

    let summary = eraser.hard_erase_tenant(org).await.expect("硬擦除应成功");
    assert_eq!(summary.s3_objects_deleted, 1, "S3 对象应删");
    // mutations_sync=2 阻塞至物理擦除完成 → 即刻 count 0。
    assert_eq!(count_org(&ch, org).await, 0, "硬擦除后 CH 应 0 行");
    let after = s3.list_prefix(&format!("{org}/")).await.unwrap();
    assert!(after.is_empty(), "硬擦除后 S3 前缀应无残留");
}

/// codex P1：CH 行引用 S3 对象但运行期未配 S3（配置漂移）→ **拒删**（不留孤儿），CH 行保留可重试；
/// 而无引用的 metadata-only 行在无 S3 时仍能正常删（守卫不误伤）。本测试仅需 CH（不需 S3）。
#[tokio::test]
#[cfg_attr(not(feature = "test-containers"), ignore)]
async fn refuses_delete_when_s3_unconfigured_but_rows_reference_objects() {
    let _guard = CH_MUTATION_LOCK.read().await; // 与重量级 ALTER 互斥（见 CH_MUTATION_LOCK）
    let Some(ch) = ch_or_skip().await else {
        eprintln!("[skip] 未设 FFLOCORE_TEST_CLICKHOUSE_URL");
        return;
    };
    let ch = Arc::new(ch);
    let org = "gdpr-orphan-guard";
    let clear = |c: Arc<ClickHouseClient>| async move {
        // 直接 CH 删（绕过 eraser 守卫，参数化）——清干净起点 / 收尾。
        c.post_with_params(
            "DELETE FROM inference_records WHERE org_id = {org:String}",
            &[("org", org)],
        )
        .await
        .unwrap();
    };
    clear(ch.clone()).await;

    let eraser = GdprEraser::new(ch.clone(), None); // **无 S3**，模拟配置漂移丢失

    // 守卫不误伤：metadata-only 行（无 S3 引用）在无 S3 时仍能正常删。
    ch.insert_json_each_row("inference_records", &[row(org, "tmeta", "", "", "")])
        .await
        .unwrap();
    eraser
        .erase_trace(org, "tmeta")
        .await
        .expect("metadata-only trace 无 S3 也应能删");
    wait_trace_count(&ch, org, "tmeta", 0, "metadata-only trace 删后应清零").await;

    // 关键：full 档引用行 + 无 S3 → 拒删，CH 行保留（不删索引、不留孤儿，待配齐 S3 后重试）。
    ch.insert_json_each_row(
        "inference_records",
        &[row(org, "torphan", "k/req.json", "", "")],
    )
    .await
    .unwrap();
    assert!(
        eraser.erase_trace(org, "torphan").await.is_err(),
        "引用对象却无 S3 → 拒删"
    );
    assert_eq!(
        count_trace(&ch, org, "torphan").await,
        1,
        "拒删后 CH 行保留（不留孤儿、可重试）"
    );
    assert!(
        eraser.erase_tenant(org).await.is_err(),
        "租户级亦拒删（有引用行 + 无 S3）"
    );
    assert_eq!(count_org(&ch, org).await, 1, "拒删后 CH 行保留");

    clear(ch.clone()).await; // 收尾
}
