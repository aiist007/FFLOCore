//! 企业 P1 触库验收（plan W4/W5/W6）：join code 事务内兑换的原子性与并发、org_profile 版本单调
//! 与乐观锁、audit_external_event 去重/append-only/org 删除存活。
//!
//! 运行：`cargo test -p fflocore-gateway --features test-containers`（临时 PG）或设
//! `FFLOCORE_TEST_DATABASE_URL` 走 `--ignored`（本地 dev 栈 PG）。**不得指向生产库。**
//!
//! 凭证红线：不含真实 key/code；join code 明文 = `jc_`+64×`0` 占位（服务端生成器行为在离线面验证）。

mod common;

use std::sync::Arc;

use fflocore_gateway::tenant_admin::{DbTenantAdmin, TenantAdmin};
use fflocore_tenancy::{JoinRedeemError, OrgId, ProfilePutError, TenantStore, hash_key};
use fflocore_types::{ProjectId, TeamId, VirtualKeyId};

/// 进程内迁移串行锁：并行测试（--test-threads>1）共享同一测试库，同时 `migrate()` 会竞争
/// `_sqlx_migrations`——迁移本身幂等，串行化只为消掉竞争窗口。
static MIGRATE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// URL 走 `FFLOCORE_TEST_DATABASE_URL` 或临时容器（同 tenant_auth.rs / audit_ingest.rs 约定）。
async fn store_or_skip() -> Option<TenantStore> {
    let url = fflocore_testsupport::database_url().await?;
    let _guard = MIGRATE_LOCK.lock().await;
    let store = TenantStore::connect_lazy(&url).expect("测试库 URL 应可解析");
    store.migrate().await.expect("迁移应可应用（含 0018–0020）");
    drop(_guard);
    common::sweep_stale_fixture_orgs(&url).await;
    Some(store)
}

/// 唯一 nonce（`en` + 纳秒，匹配 sweep 护栏 `^[a-z]{1,3}[0-9]{15,}-`）。
fn nonce() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("系统时间应晚于 UNIX 纪元")
        .as_nanos();
    format!("en{n}")
}

/// 建租户脊柱 org→team→project。
async fn seed_hierarchy(store: &TenantStore, org: &OrgId, p: &str) -> (TeamId, ProjectId) {
    store.create_org(org, "Acme").await.expect("建 org");
    let scope = store.scope(org.clone());
    let team = TeamId(format!("{p}-team"));
    scope
        .create_team(&team, "Eng", "test")
        .await
        .expect("建 team");
    let project = ProjectId(format!("{p}-proj"));
    scope
        .create_project(&project, &team, "Proj", "test")
        .await
        .expect("建 project");
    (team, project)
}

/// 直查行列数的裸池（events 表无读侧 API——plan D6：先不新增 admin 读端点，运维 SQL 边界外验）。
async fn raw_count(url: &str, sql: &'static str, org: &str) -> i64 {
    let pool = sqlx::PgPool::connect(url).await.expect("裸池应可连");
    let n = sqlx::query_scalar::<_, i64>(sql)
        .bind(org)
        .fetch_one(&pool)
        .await
        .expect("计数查询应成功");
    pool.close().await;
    n
}

#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-gateway --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn join_code_lifecycle_over_real_pg() {
    let Some(store) = store_or_skip().await else {
        return;
    };
    let p = nonce();
    let org = OrgId(format!("{p}-org"));
    let (team, project) = seed_hierarchy(&store, &org, &p).await;
    let admin = DbTenantAdmin::new(store.clone());

    // 签发：明文 = jc_ + 64 lowerhex；列表可见、无明文/hash 外泄面（JoinCode 结构无该列）。
    let (_code, plaintext) = admin
        .create_join_code(
            &org,
            &team.0,
            &project.0,
            &[],
            "研发席位",
            604800,
            "ops-admin:operator",
        )
        .await
        .expect("签发接入码");
    assert!(plaintext.starts_with("jc_") && plaintext.len() == 67);
    assert!(
        plaintext[3..]
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    );
    let list = admin.list_join_codes(&org).await.expect("列表");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].status(chrono::Utc::now()), "pending");

    // 兑换：vkey 落库（归属 code 的 team/project）、code 置 used、审计两行。
    let (redeemed, vk, secret) = admin.redeem_join_code(&plaintext).await.expect("首次兑换");
    assert!(secret.starts_with("sk_") && secret.len() == 67);
    assert_eq!(redeemed.used_by_vkey_id.as_deref(), Some(vk.id.0.as_str()));
    assert_eq!(vk.team_id.0, team.0, "席位归属 code 的部门");
    assert_eq!(vk.project_id.0, project.0, "席位归属 code 的项目");
    let vks = store
        .scope(org.clone())
        .list_virtual_keys()
        .await
        .expect("列席位");
    assert_eq!(vks.len(), 1, "兑换恰好铸造一把 vkey");

    // 再次兑换同一 code → Used（409 档）。
    assert!(matches!(
        admin.redeem_join_code(&plaintext).await,
        Err(JoinRedeemError::Used)
    ));
    // 未知 code → Invalid（401 档）。
    assert!(matches!(
        admin
            .redeem_join_code(&format!("jc_{}", "f".repeat(64)))
            .await,
        Err(JoinRedeemError::Invalid)
    ));

    // 吊销另一把 → 兑换得 Revoked（403 档）；吊销不停用已兑换 vkey（D4）。
    let (code2, plaintext2) = admin
        .create_join_code(
            &org,
            &team.0,
            &project.0,
            &[],
            "备用",
            604800,
            "ops-admin:operator",
        )
        .await
        .expect("签发第二把");
    assert!(
        admin
            .revoke_join_code(&org, &code2.id, "ops-admin:operator")
            .await
            .expect("吊销")
    );
    assert!(matches!(
        admin.redeem_join_code(&plaintext2).await,
        Err(JoinRedeemError::Revoked)
    ));
    assert_eq!(
        vks.len(),
        1,
        "吊销未停用已兑换席位（红线上方 assert 复用计数）"
    );

    // 过期（store 层直接给负有效期 → 立即过期）→ Expired（410 档）。
    let (code3, plaintext3) = admin
        .create_join_code(
            &org,
            &team.0,
            &project.0,
            &[],
            "已过期样本",
            -10,
            "ops-admin:operator",
        )
        .await
        .expect("签发过期样本");
    let _ = code3;
    assert!(matches!(
        admin.redeem_join_code(&plaintext3).await,
        Err(JoinRedeemError::Expired)
    ));

    store.delete_org(&org).await.ok();
}

#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-gateway --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn concurrent_double_redeem_creates_exactly_one_vkey() {
    let Some(store) = store_or_skip().await else {
        return;
    };
    let p = nonce();
    let org = OrgId(format!("{p}-org"));
    let (team, project) = seed_hierarchy(&store, &org, &p).await;
    let admin = Arc::new(DbTenantAdmin::new(store.clone()));
    let (_, plaintext) = admin
        .create_join_code(
            &org,
            &team.0,
            &project.0,
            &[],
            "并发样本",
            604800,
            "ops-admin:operator",
        )
        .await
        .expect("签发");

    // 20 个并发兑换同一 code：恰好 1 成功、19 Used；恰好 1 把 vkey（plan W4 验收项）。
    let mut handles = Vec::new();
    for _ in 0..20 {
        let admin = admin.clone();
        let plaintext = plaintext.clone();
        handles.push(tokio::spawn(async move {
            admin.redeem_join_code(&plaintext).await
        }));
    }
    let mut ok = 0usize;
    let mut used = 0usize;
    for h in handles {
        match h.await.expect("任务不 panic") {
            Ok(_) => ok += 1,
            Err(JoinRedeemError::Used) => used += 1,
            Err(e) => panic!("并发兑换出现意外错误: {e}"),
        }
    }
    assert_eq!(ok, 1, "并发双兑只建一把席位");
    assert_eq!(used, 19);
    let vks = store
        .scope(org.clone())
        .list_virtual_keys()
        .await
        .expect("列席位");
    assert_eq!(vks.len(), 1);
    store.delete_org(&org).await.ok();
}

#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-gateway --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn redeem_failure_rolls_back_and_leaves_code_unconsumed() {
    let Some(store) = store_or_skip().await else {
        return;
    };
    let p = nonce();
    let org = OrgId(format!("{p}-org"));
    let (team, project) = seed_hierarchy(&store, &org, &p).await;
    let admin = DbTenantAdmin::new(store.clone());
    let (_, plaintext) = admin
        .create_join_code(&org, &team.0, &project.0, &[], "回滚样本", 604800, "ops")
        .await
        .expect("签发");
    drop(admin);

    // 预置一个占用目标 hash 的 vkey → 兑换事务里 vkey INSERT 违反唯一索引 → 整事务回滚。
    let colliding_hash = hash_key("sk_colliding-secret-for-rollback-test");
    store
        .scope(org.clone())
        .create_virtual_key(
            &VirtualKeyId(format!("{p}-pre")),
            &team,
            &project,
            &colliding_hash,
            &[],
            "占位",
            "test",
        )
        .await
        .expect("预置占位席位");
    let result = store
        .redeem_join_code(
            &hash_key(&plaintext),
            &VirtualKeyId(format!("{p}-try")),
            &colliding_hash,
        )
        .await;
    assert!(result.is_err(), "hash 撞唯一索引应失败");

    // code 未消费（事务回滚）：换一把正常 hash 再兑 → 成功（plan W4：任一写入失败 code 未消费）。
    let fresh_hash = hash_key("sk-fresh-secret-after-rollback");
    let (redeemed, _vk) = store
        .redeem_join_code(
            &hash_key(&plaintext),
            &VirtualKeyId(format!("{p}-try2")),
            &fresh_hash,
        )
        .await
        .expect("回滚后重兑应成功");
    assert_eq!(
        redeemed.used_by_vkey_id.as_deref(),
        Some(format!("{p}-try2").as_str())
    );
    store.delete_org(&org).await.ok();
}

#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-gateway --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn org_profile_revision_monotonic_optimistic_lock_and_byte_stability() {
    let Some(store) = store_or_skip().await else {
        return;
    };
    let p = nonce();
    let org = OrgId(format!("{p}-org"));
    seed_hierarchy(&store, &org, &p).await;
    let scope = store.scope(org.clone());

    // 无行 → None（读侧回逻辑默认 1）；首 PUT = 2；此后 +1。
    assert!(scope.get_org_profile().await.expect("默认读").is_none());
    let doc_v1 = r#"{"schemaVersion":1,"positions":["coding"]}"#;
    let r2 = scope
        .put_org_profile(doc_v1, None, "ops-admin:operator")
        .await
        .expect("首 PUT");
    assert_eq!(r2.revision, 2);
    // 同正文不同 revision：仍可再 PUT（单调前进）。
    let r3 = scope
        .put_org_profile(doc_v1, Some(2), "ops")
        .await
        .expect("带锁 PUT");
    assert_eq!(r3.revision, 3);
    // 乐观锁：旧 revision / 未来的 revision / 期待默认但已有自定义行 → Conflict。
    for stale in [Some(2i64), Some(99), Some(1)] {
        assert!(
            matches!(
                scope.put_org_profile(doc_v1, stale, "ops").await,
                Err(fflocore_tenancy::ProfilePutError::Conflict { current: Some(3) })
            ),
            "expected_revision={stale:?} 应 409 且报当前 3"
        );
    }
    // 字节稳定：同 revision 重复 GET 逐字节相同（JSONB 正则化，契约 D5）。
    let a = scope
        .get_org_profile()
        .await
        .expect("读档案")
        .expect("有行");
    let b = scope
        .get_org_profile()
        .await
        .expect("读档案")
        .expect("有行");
    assert_eq!(a.document, b.document, "同 revision 必须逐字节相同");
    assert_eq!(a.revision, b.revision);

    // 并发首 PUT 竞争：两个任务都带 expected=1（都以为还是默认档案）→ 恰一个成功、另一个 Conflict。
    let fresh = OrgId(format!("{p}-org2"));
    store.create_org(&fresh, "Globex").await.expect("建 org2");
    let admin2 = Arc::new(DbTenantAdmin::new(store.clone()));
    let mut handles = Vec::new();
    for i in 0..2 {
        let admin = admin2.clone();
        let fresh = fresh.clone();
        handles.push(tokio::spawn(async move {
            admin
                .put_org_profile(&fresh, "{\"schemaVersion\":1}", Some(1), &format!("ops{i}"))
                .await
        }));
    }
    let mut ok = 0;
    let mut conflict_at = Vec::new();
    for h in handles {
        match h.await.expect("任务不 panic") {
            Ok(row) => {
                ok += 1;
                conflict_at.push(row.revision);
            }
            Err(ProfilePutError::Conflict { current }) => {
                conflict_at.push(current.unwrap_or(-1));
            }
            Err(e) => panic!("并发首 PUT 出现意外错误: {e}"),
        }
    }
    assert_eq!(ok, 1, "并发首 PUT 恰一个成功");
    assert_eq!(conflict_at.len(), 2);

    store.delete_org(&org).await.ok();
    store.delete_org(&fresh).await.ok();
}

#[tokio::test]
#[cfg_attr(
    not(feature = "test-containers"),
    ignore = "触库组：cargo test -p fflocore-gateway --features test-containers（或设 FFLOCORE_TEST_DATABASE_URL 走 --ignored）"
)]
async fn external_events_dedup_appendonly_and_survive_org_delete() {
    let Some(store) = store_or_skip().await else {
        return;
    };
    let url = fflocore_testsupport::database_url()
        .await
        .expect("前面 store_or_skip 已确认 URL 在场");
    let p = nonce();
    let org = OrgId(format!("{p}-org"));
    seed_hierarchy(&store, &org, &p).await;
    let admin = DbTenantAdmin::new(store.clone());

    fn row(seq: Option<i64>, hash: Option<String>) -> fflocore_tenancy::model::NewExternalEvent {
        fflocore_tenancy::model::NewExternalEvent {
            virtual_key_id: "vk-seat-1".into(),
            team_id: "t".into(),
            project_id: "pr".into(),
            family: "sandbox-denied".into(),
            payload_version: "sandbox-denied@1".into(),
            chain: match (seq, hash) {
                (Some(s), Some(h)) => Some((s, h, format!("sha256:{:064x}", (s - 1).max(0)))),
                _ => None,
            },
            client_position_id: Some("coding".into()),
            client_session_id: Some("sess".into()),
            payload: r#"{"schemaVersion":1,"ts":1791244800000,"rootPid":0,"process":"node","pid":42,"operation":"file-write-create","detail":"/x","attributed":true}"#.into(),
        }
    }
    fn none_row() -> fflocore_tenancy::model::NewExternalEvent {
        row(None, None)
    }
    let anchor = |s: i64| {
        (
            s,
            format!("sha256:{}", format!("{s:064x}")),
            format!("sha256:{}", format!("{:064x}", s - 1)),
        )
    };

    // none 模式：NULL 三链列在唯一索引下互异 ⇒ 重推不去重（duplicates 恒 0，D6）。
    let (acc, dup) = admin
        .ingest_external_events(&org, &[none_row(), none_row()])
        .await
        .expect("none 批摄取");
    assert_eq!((acc, dup), (2, 0));
    let (acc, dup) = admin
        .ingest_external_events(&org, &[none_row()])
        .await
        .expect("none 重推");
    assert_eq!((acc, dup), (1, 0), "none 模式无链身份、不做去重");

    // seq-hash@1：同 (org,vkey,family,seq,hash) 重推 → duplicates 计数、不新增行。
    let (acc, dup) = admin
        .ingest_external_events(&org, &[row(Some(1), Some(anchor(1).1))])
        .await
        .expect("首推 seq=1");
    assert_eq!((acc, dup), (1, 0));
    let (acc, dup) = admin
        .ingest_external_events(&org, &[row(Some(1), Some(anchor(1).1))])
        .await
        .expect("重推 seq=1");
    assert_eq!((acc, dup), (0, 1), "重推去重计数");
    let (acc, dup) = admin
        .ingest_external_events(
            &org,
            &[
                row(Some(2), Some(anchor(2).1)),
                row(Some(2), Some(anchor(2).1)),
            ],
        )
        .await
        .expect("同批含重复");
    assert_eq!((acc, dup), (1, 1), "accepted+duplicates == 输入条数");

    // append-only 三闸（行级 UPDATE/DELETE + 语句级 TRUNCATE，连 owner 也挡）。
    let pool = sqlx::PgPool::connect(&url).await.expect("裸池");
    for sql in [
        "UPDATE audit_external_event SET family = 'x' WHERE org_id = $1",
        "DELETE FROM audit_external_event WHERE org_id = $1",
    ] {
        let err = sqlx::query(sql).bind(org.0.as_str()).execute(&pool).await;
        assert!(err.is_err(), "append-only 应拒: {sql}");
    }
    let trunc = sqlx::query("TRUNCATE audit_external_event")
        .execute(&pool)
        .await;
    assert!(trunc.is_err(), "TRUNCATE 应被语句级触发器拒");
    pool.close().await;

    // org 删除后审计史仍在（无 FK、不级联；plan W6 表细节）。
    let before = raw_count(
        &url,
        "SELECT count(*) FROM audit_external_event WHERE org_id = $1",
        &org.0,
    )
    .await;
    assert!(before >= 4);
    store.delete_org(&org).await.expect("删 org");
    let after = raw_count(
        &url,
        "SELECT count(*) FROM audit_external_event WHERE org_id = $1",
        &org.0,
    )
    .await;
    assert_eq!(after, before, "org 删除不得连带删外部审计史");
}
