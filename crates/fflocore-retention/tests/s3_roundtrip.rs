//! S3/MinIO 触库测试。默认 `cargo test` 跳过（`#[cfg_attr(not(feature = "test-containers"), ignore)]` 编译期门）；
//! CI 集成 job 用 `cargo test -p fflocore-retention --features test-containers` 让 `fflocore_testsupport` 起临时
//! MinIO 真跑（bucket 由 `ensure_bucket` 幂等自建）。本地复现：设四个 `FFLOCORE_TEST_S3_*`（env 优先，缺则
//! testsupport 起容器）+ `cargo test -p fflocore-retention --test s3_roundtrip -- --ignored`。

use fflocore_retention::S3Client;

/// 取 S3 客户端并幂等自建 bucket；env 优先，否则 testsupport 起临时 MinIO；无 Docker 且非 CI 返 `None`。region 缺省 us-east-1。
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

#[tokio::test]
#[cfg_attr(not(feature = "test-containers"), ignore)]
async fn put_get_list_delete_roundtrip() {
    let Some(s3) = s3_or_skip().await else {
        eprintln!("[skip] 无 MinIO（缺 FFLOCORE_TEST_S3_* 且无 Docker）：跳过 MinIO 触库测试");
        return;
    };
    let key = "org-rt/2026/06/06/trace-rt/request.json";
    let body = br#"{"hello":"s3"}"#.to_vec();

    s3.put(key, body.clone(), "application/json")
        .await
        .expect("put 应成功");

    let got = s3.get(key).await.expect("get 应成功").expect("对象应存在");
    assert_eq!(got, body, "get 内容应等于 put 的 body");

    let keys = s3.list_prefix("org-rt/").await.expect("list 应成功");
    assert!(
        keys.iter().any(|k| k == key),
        "list 应含刚 put 的 key: {keys:?}"
    );

    s3.delete(key).await.expect("delete 应成功");
    assert!(
        s3.get(key).await.expect("get 应成功").is_none(),
        "删后 get 应 404 → None"
    );

    // 幂等：删不存在的 key 不报错。
    s3.delete(key).await.expect("重复 delete 应幂等成功");
}
