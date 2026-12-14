//! `FileBackend` —— 收编现有 `TenantCredentials`（启动时全量载入内存的 TOML 路径）。
//!
//! 读：[`resolve_all`](SecretBackend::resolve_all) 走 [`TenantCredentials::resolve_effective`]
//!（全局共享 ⊕ 租户专属）。写：配了文件路径时实现 [`WritableSecretBackend`]，控制台落全局 key——
//! 内存 `RwLock` 改 + **原子落盘**（temp+rename，0600 权限）。未配路径 = 纯内存（写返 `Err`）。
use crate::{SecretBackend, SecretsError, WritableSecretBackend, validate_org_slug};
use async_trait::async_trait;
use fflocore_config::{GLOBAL_CREDENTIAL_SCOPE, SecretValue, TenantCredentials};
use fflocore_types::OrgId;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::RwLock;

/// per-org 写入的 org 守卫：拒绝保留全局作用域 `__global__`（防经 per-org 路径篡改全局共享层——
/// 它本应只由 `set_global` 走）+ 校验 slug 合法（[`validate_org_slug`]：`[a-z0-9_-]`，挡 TOML key 注入）。
/// 二者任一不过 → [`SecretsError::InvalidOrg`]（端点据此回 400）。
fn guard_org_write(org: &str) -> Result<(), SecretsError> {
    if org == GLOBAL_CREDENTIAL_SCOPE {
        return Err(SecretsError::InvalidOrg);
    }
    validate_org_slug(org)
}

/// 文件后端：内存持 [`TenantCredentials`]（`RwLock` 以支持控制台运行期写），可选 TOML 落盘路径。
pub struct FileBackend {
    creds: RwLock<TenantCredentials>,
    /// 落盘路径；`None` = 纯内存（无持久化，写入返 `Err`）。
    path: Option<PathBuf>,
}

impl FileBackend {
    /// 纯内存构造（无落盘路径）：保持既有调用方语义；此实例上的写入会返 `Err`（无持久化目标）。
    pub fn new(creds: TenantCredentials) -> Self {
        Self {
            creds: RwLock::new(creds),
            path: None,
        }
    }

    /// 带落盘路径构造：控制台写入既改内存、又原子落到此 TOML 文件（重启后仍在）。
    pub fn new_persisted(creds: TenantCredentials, path: PathBuf) -> Self {
        Self {
            creds: RwLock::new(creds),
            path: Some(path),
        }
    }

    /// 把当前内存凭证原子落盘（temp 同目录写 + rename + 0600 权限）。须在持写锁时调用以与改动同步。
    fn persist_locked(&self, creds: &TenantCredentials) -> Result<(), SecretsError> {
        let Some(path) = &self.path else {
            return Err(SecretsError::Backend(
                "未配置可写凭证文件（FFLOCORE_TENANT_CREDENTIALS），无法落盘全局凭证".to_string(),
            ));
        };
        let text = creds
            .to_toml_string()
            .map_err(|e| SecretsError::Backend(format!("凭证序列化失败：{e}")))?;
        // 同目录 temp + rename 保原子；文件名带 pid 免并发 temp 撞名（写已被写锁串行,稳妥再加一层）。
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
        // 0600 须在**创建时**即生效（三方安全审计 M5）：原「先 write 后 set_permissions」在两步之间留一个
        // umask 默认权限（常 0644）的毫秒窗口，同机他用户可在该窗口读到明文 key。unix 用 OpenOptions::mode
        // 建文件即 0600；写后再 set_permissions 兜底「tmp 已存在为宽权限」的极端残留（O_CREAT 不改既有文件
        // 权限），幂等无害。非 unix 无 mode 语义，回退普通写。失败即清理 temp 并上抛。
        #[cfg(unix)]
        {
            use std::io::Write as _;
            use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)
                .map_err(|e| SecretsError::Backend(format!("凭证写临时文件失败：{e}")))?;
            f.write_all(text.as_bytes()).map_err(|e| {
                let _ = std::fs::remove_file(&tmp);
                SecretsError::Backend(format!("凭证写临时文件失败：{e}"))
            })?;
            if let Err(e) = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)) {
                let _ = std::fs::remove_file(&tmp);
                return Err(SecretsError::Backend(format!("凭证文件权限设置失败：{e}")));
            }
        }
        #[cfg(not(unix))]
        std::fs::write(&tmp, text.as_bytes())
            .map_err(|e| SecretsError::Backend(format!("凭证写临时文件失败：{e}")))?;
        std::fs::rename(&tmp, path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            SecretsError::Backend(format!("凭证落盘 rename 失败：{e}"))
        })
    }

    /// 删除某 org 的整张上游凭证表 + 落盘（经 [`persist_locked`](Self::persist_locked) 保 0600 权限 + 同步
    /// 内存）。删组织时清——既消磁盘 at-rest 残留 key，又让同 id 重建的组织不继承旧内存凭证。返回是否确有
    /// 该 org（无 → false，不落盘）。落盘失败回滚内存改动（避免内存/文件不一致）。
    pub async fn remove_org(&self, org: &str) -> Result<bool, SecretsError> {
        // 与 set/delete/list_for_org 一致的保留作用域守卫：拒 `__global__`——删组织绝不能经此清空全局
        // 共享凭证表（它只由 set_global/delete_global 管），否则一次 `remove_org("__global__")` 即抹掉
        // 全体租户共用的上游 key。同时拒非法 slug。防御纵深（审计 FINDING-10）。
        guard_org_write(org)?;
        let mut creds = self
            .creds
            .write()
            .map_err(|_| SecretsError::Backend("凭证锁中毒".to_string()))?;
        let oid = OrgId(org.to_string());
        // 删前快照该 org 子表（落盘失败要回滚）。
        let snapshot = creds.resolve_all(&oid);
        if !creds.remove_org(&oid) {
            return Ok(false); // 无此 org：不落盘
        }
        if let Err(e) = self.persist_locked(&creds) {
            // 回滚内存：把刚删的 org 子表逐 slot 写回（避免内存已删但文件未变的不一致）。
            for (slot, secret) in snapshot {
                creds.insert(oid.clone(), slot, secret);
            }
            return Err(e);
        }
        Ok(true)
    }
}

#[async_trait]
impl SecretBackend for FileBackend {
    async fn resolve_all(&self, org: &OrgId) -> Result<HashMap<String, SecretValue>, SecretsError> {
        // 读锁极短（克隆出 map 即放）；全局共享 ⊕ 租户专属。
        let creds = self
            .creds
            .read()
            .map_err(|_| SecretsError::Backend("凭证锁中毒".to_string()))?;
        Ok(creds.resolve_effective(org))
    }

    async fn resolve_own(&self, org: &OrgId) -> Result<HashMap<String, SecretValue>, SecretsError> {
        // 仅该 org 自己的子表，**排除 `[__global__]` 全局共享层**——BYOK 强制据此判"有无自备凭证"。
        let creds = self
            .creds
            .read()
            .map_err(|_| SecretsError::Backend("凭证锁中毒".to_string()))?;
        Ok(creds.resolve_all(org))
    }

    async fn health_check(&self) -> Result<(), SecretsError> {
        Ok(())
    }
}

#[async_trait]
impl WritableSecretBackend for FileBackend {
    async fn set_global(&self, slot: &str, secret: SecretValue) -> Result<(), SecretsError> {
        let mut creds = self
            .creds
            .write()
            .map_err(|_| SecretsError::Backend("凭证锁中毒".to_string()))?;
        creds.set_global(slot, secret);
        // 落盘失败则回滚内存改动，避免内存/文件不一致（下次重启会丢这次写）。
        if let Err(e) = self.persist_locked(&creds) {
            creds.remove_global(slot);
            return Err(e);
        }
        Ok(())
    }

    async fn delete_global(&self, slot: &str) -> Result<bool, SecretsError> {
        let mut creds = self
            .creds
            .write()
            .map_err(|_| SecretsError::Backend("凭证锁中毒".to_string()))?;
        if !creds.remove_global(slot) {
            return Ok(false); // 无此 slot：不落盘、回 false（端点 → 404）
        }
        self.persist_locked(&creds)?; // 落盘失败上抛（内存已删,但未持久化→下次重启复现,可重试删）
        Ok(true)
    }

    async fn list_global(&self) -> Result<Vec<String>, SecretsError> {
        let creds = self
            .creds
            .read()
            .map_err(|_| SecretsError::Backend("凭证锁中毒".to_string()))?;
        Ok(creds.global_slots())
    }

    async fn set_for_org(
        &self,
        org: &str,
        slot: &str,
        secret: SecretValue,
    ) -> Result<(), SecretsError> {
        guard_org_write(org)?;
        let oid = OrgId(org.to_string());
        let mut creds = self
            .creds
            .write()
            .map_err(|_| SecretsError::Backend("凭证锁中毒".to_string()))?;
        // 覆盖语义：旧值（若有）快照下来，落盘失败时回滚到旧状态（无旧值则删掉新加的 slot）。
        let prev = creds.resolve_all(&oid).remove(slot);
        creds.insert(oid.clone(), slot, secret);
        if let Err(e) = self.persist_locked(&creds) {
            match prev {
                Some(v) => creds.insert(oid, slot, v),
                None => {
                    creds.remove_org_slot(&oid, slot);
                }
            }
            return Err(e);
        }
        Ok(())
    }

    async fn delete_for_org(&self, org: &str, slot: &str) -> Result<bool, SecretsError> {
        guard_org_write(org)?;
        let oid = OrgId(org.to_string());
        let mut creds = self
            .creds
            .write()
            .map_err(|_| SecretsError::Backend("凭证锁中毒".to_string()))?;
        let prev = creds.resolve_all(&oid).remove(slot);
        if !creds.remove_org_slot(&oid, slot) {
            return Ok(false); // 无此 slot：不落盘、回 false（端点 → 404）
        }
        if let Err(e) = self.persist_locked(&creds) {
            // 回滚内存：把刚删的 slot 写回（避免内存已删但文件未变的不一致）。
            if let Some(v) = prev {
                creds.insert(oid, slot, v);
            }
            return Err(e);
        }
        Ok(true)
    }

    async fn list_for_org(&self, org: &str) -> Result<Vec<String>, SecretsError> {
        guard_org_write(org)?;
        let creds = self
            .creds
            .read()
            .map_err(|_| SecretsError::Backend("凭证锁中毒".to_string()))?;
        Ok(creds.org_slots(&OrgId(org.to_string())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fflocore_config::TenantCredentials;
    use fflocore_types::OrgId;

    fn creds() -> TenantCredentials {
        toml::from_str(
            r#"
[acme]
openai_api_key = "sk-acme"
[globex]
anthropic_api_key = "sk-globex"
"#,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn file_backend_returns_only_that_orgs_slots() {
        let b = FileBackend::new(creds());
        let acme = b
            .resolve_all(&OrgId::from("acme".to_string()))
            .await
            .unwrap();
        assert_eq!(
            acme.keys().cloned().collect::<Vec<_>>(),
            vec!["openai_api_key".to_string()]
        );
        assert_eq!(acme["openai_api_key"].expose(), "sk-acme");
        let none = b
            .resolve_all(&OrgId::from("nobody".to_string()))
            .await
            .unwrap();
        assert!(none.is_empty());
    }

    #[tokio::test]
    async fn global_credential_resolves_for_every_org() {
        let dir = std::env::temp_dir().join(format!("pcred-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("creds.toml");
        let pb = FileBackend::new_persisted(creds(), path.clone());
        pb.set_global("deepseek_api_key", SecretValue::new("sk-gw"))
            .await
            .unwrap();

        // 任意 org（含 nobody）都拿到全局 key；acme 仍叠加自己的 openai_api_key。
        let nobody = pb
            .resolve_all(&OrgId::from("nobody".to_string()))
            .await
            .unwrap();
        assert_eq!(nobody["deepseek_api_key"].expose(), "sk-gw");
        let acme = pb
            .resolve_all(&OrgId::from("acme".to_string()))
            .await
            .unwrap();
        assert_eq!(acme["deepseek_api_key"].expose(), "sk-gw");
        assert_eq!(acme["openai_api_key"].expose(), "sk-acme");

        // resolve_own **排除**全局层（BYOK 强制据此判"有无自备凭证"）：
        // nobody 无自有 slot → 空（即便配了全局 deepseek key）；acme 仅见自己的 openai_api_key。
        let nobody_own = pb
            .resolve_own(&OrgId::from("nobody".to_string()))
            .await
            .unwrap();
        assert!(
            nobody_own.is_empty(),
            "resolve_own 须排除全局共享层：无自有 slot 的 org 应为空，实得 {:?}",
            nobody_own.keys().collect::<Vec<_>>()
        );
        let acme_own = pb
            .resolve_own(&OrgId::from("acme".to_string()))
            .await
            .unwrap();
        assert_eq!(
            acme_own.keys().cloned().collect::<Vec<_>>(),
            vec!["openai_api_key".to_string()],
            "resolve_own 只含 org 自有 slot、不含全局 deepseek_api_key"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn set_global_persists_to_file_and_survives_reload() {
        let dir = std::env::temp_dir().join(format!("pcred2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("creds.toml");

        let b = FileBackend::new_persisted(TenantCredentials::new(), path.clone());
        b.set_global("openai_api_key", SecretValue::new("sk-persist"))
            .await
            .unwrap();
        assert_eq!(
            b.list_global().await.unwrap(),
            vec!["openai_api_key".to_string()]
        );

        // 模拟重启:用同文件新建后端,全局 key 还在。
        let reloaded: TenantCredentials =
            toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let b2 = FileBackend::new_persisted(reloaded, path.clone());
        let got = b2
            .resolve_all(&OrgId::from("any".to_string()))
            .await
            .unwrap();
        assert_eq!(got["openai_api_key"].expose(), "sk-persist");

        // 0600 权限(unix)。
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "凭证文件应 0600");
        }

        // 删除 + 落盘 + 404 语义。
        assert!(b2.delete_global("openai_api_key").await.unwrap());
        assert!(
            !b2.delete_global("openai_api_key").await.unwrap(),
            "再删返 false"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn write_without_path_errs_and_does_not_corrupt_memory() {
        let b = FileBackend::new(creds()); // 无路径
        let err = b
            .set_global("x_api_key", SecretValue::new("sk"))
            .await
            .unwrap_err();
        assert!(matches!(err, SecretsError::Backend(_)), "无路径写应 Err");
        // 回滚:内存未留下 x_api_key。
        assert!(
            b.list_global().await.unwrap().is_empty(),
            "失败写不得污染内存"
        );
    }

    /// 删 org（删组织清凭证用）：内存即时移除该 org + 落盘保 0600 + 他 org 与全局保留 + 幂等 false。
    #[tokio::test]
    async fn remove_org_purges_org_keeps_others_and_preserves_perms() {
        let dir = std::env::temp_dir().join(format!("pcred-rmorg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("creds.toml");
        let mut c = creds(); // [acme]/[globex]
        c.set_global("shared_api_key", SecretValue::new("sk-global"));
        let b = FileBackend::new_persisted(c, path.clone());

        // 删 acme：内存即时移除。
        assert!(b.remove_org("acme").await.unwrap(), "acme 确有 → true");
        assert!(
            b.resolve_own(&OrgId::from("acme".to_string()))
                .await
                .unwrap()
                .is_empty(),
            "acme 自有凭证已清（同 id 重建不继承旧 key）"
        );
        // 他 org + 全局共享保留。
        let globex = b
            .resolve_own(&OrgId::from("globex".to_string()))
            .await
            .unwrap();
        assert_eq!(
            globex["anthropic_api_key"].expose(),
            "sk-globex",
            "他 org 保留"
        );
        let any = b
            .resolve_all(&OrgId::from("acme".to_string()))
            .await
            .unwrap();
        assert_eq!(any["shared_api_key"].expose(), "sk-global", "全局共享保留");

        // 落盘后文件不含 acme 的 key + 0600。
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(!on_disk.contains("sk-acme"), "磁盘 at-rest 残留 key 已清");
        assert!(on_disk.contains("sk-global"), "全局 key 仍在盘");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "删 org 后凭证文件仍 0600（不降权）");
        }
        // 幂等：再删返 false、不落盘。
        assert!(!b.remove_org("acme").await.unwrap(), "再删返 false");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 防御纵深（FINDING-10）：`remove_org` 拒保留作用域 `__global__` 与非法 slug——删组织绝不能经此
    /// 清空全体租户共用的全局凭证表（与 set/delete/list_for_org 守卫一致）。
    #[tokio::test]
    async fn remove_org_rejects_reserved_global_scope_and_bad_slug() {
        let dir = std::env::temp_dir().join(format!("pcred-rmglobal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("creds.toml");
        let mut c = creds(); // [acme]/[globex]
        c.set_global("shared_api_key", SecretValue::new("sk-global"));
        let b = FileBackend::new_persisted(c, path.clone());

        for bad in ["__global__", "Bad Org", "evil/../x", ""] {
            assert!(
                matches!(b.remove_org(bad).await, Err(SecretsError::InvalidOrg)),
                "remove_org({bad:?}) 应 InvalidOrg（守卫拒绝）"
            );
        }
        // 全局共享凭证仍在（未被 remove_org("__global__") 误删）+ 他 org 保留。
        let any = b
            .resolve_all(&OrgId::from("anyorg".to_string()))
            .await
            .unwrap();
        assert_eq!(
            any["shared_api_key"].expose(),
            "sk-global",
            "全局共享层不被 remove_org 抹除"
        );
        assert!(
            b.remove_org("acme").await.unwrap(),
            "合法 org 删除不受守卫影响"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// per-org BYOK 写：设/列/删某 org 专属 slot，落盘存活，覆盖语义，不串全局/他 org，删空清条目，404 幂等。
    #[tokio::test]
    async fn per_org_credential_set_list_delete_roundtrip() {
        let dir = std::env::temp_dir().join(format!("pcred-org-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("creds.toml");
        let mut c = creds(); // [acme] openai / [globex] anthropic
        c.set_global("shared_api_key", SecretValue::new("sk-global"));
        let b = FileBackend::new_persisted(c, path.clone());

        // 设 acme 一条专属 BYOK key（覆盖语义：acme 本无 mimo slot → 新增）。
        b.set_for_org(
            "acme",
            "genmedia_mimo_api_key",
            SecretValue::new("sk-acme-mimo"),
        )
        .await
        .unwrap();
        // 列只见 acme 自有 slot（不含全局 shared_api_key）+ 排序。
        assert_eq!(
            b.list_for_org("acme").await.unwrap(),
            vec![
                "genmedia_mimo_api_key".to_string(),
                "openai_api_key".to_string()
            ],
            "list_for_org 排序且排除全局共享层"
        );
        // resolve_effective（经 resolve_all）能拿到新写的 per-org key（覆盖生效）。
        let eff = b
            .resolve_all(&OrgId::from("acme".to_string()))
            .await
            .unwrap();
        assert_eq!(eff["genmedia_mimo_api_key"].expose(), "sk-acme-mimo");
        // 他 org 完全不受影响。
        assert!(
            b.list_for_org("globex").await.unwrap() == vec!["anthropic_api_key".to_string()],
            "他 org 凭证不被 per-org 写串扰"
        );

        // 覆盖：同 slot 再写换值。
        b.set_for_org(
            "acme",
            "genmedia_mimo_api_key",
            SecretValue::new("sk-acme-mimo-2"),
        )
        .await
        .unwrap();
        let eff2 = b
            .resolve_all(&OrgId::from("acme".to_string()))
            .await
            .unwrap();
        assert_eq!(eff2["genmedia_mimo_api_key"].expose(), "sk-acme-mimo-2");

        // 落盘存活：用同文件新建后端，per-org key 还在；磁盘明文不含全局 sniff（仅校验 key 串在盘）。
        let reloaded: TenantCredentials =
            toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let b2 = FileBackend::new_persisted(reloaded, path.clone());
        assert_eq!(
            b2.list_for_org("acme").await.unwrap(),
            vec![
                "genmedia_mimo_api_key".to_string(),
                "openai_api_key".to_string()
            ]
        );

        // 删 acme 的 mimo slot：true；再删 false（404 语义）；openai 仍在（删 slot 非删 org）。
        assert!(
            b2.delete_for_org("acme", "genmedia_mimo_api_key")
                .await
                .unwrap()
        );
        assert!(
            !b2.delete_for_org("acme", "genmedia_mimo_api_key")
                .await
                .unwrap(),
            "再删返 false"
        );
        assert_eq!(
            b2.list_for_org("acme").await.unwrap(),
            vec!["openai_api_key".to_string()],
            "删单 slot 不触其余"
        );
        // 全局共享层不被 per-org 删触及。
        let any = b2
            .resolve_all(&OrgId::from("acme".to_string()))
            .await
            .unwrap();
        assert_eq!(any["shared_api_key"].expose(), "sk-global");

        // 删到空 → org 条目自动清（list 返空）。
        assert!(b2.delete_for_org("acme", "openai_api_key").await.unwrap());
        assert!(
            b2.list_for_org("acme").await.unwrap().is_empty(),
            "删空后 org 条目清，list 返空"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 保留作用域守卫：per-org 写 / 删 / 列均拒绝 `__global__`（防经 per-org 路径篡改全局共享层）+ 拒非法 slug。
    #[tokio::test]
    async fn per_org_credential_rejects_reserved_scope_and_bad_slug() {
        let dir = std::env::temp_dir().join(format!("pcred-org-guard-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("creds.toml");
        let b = FileBackend::new_persisted(TenantCredentials::new(), path.clone());

        for org in ["__global__", "Bad Org", "evil/../x", ""] {
            let set = b
                .set_for_org(org, "x_api_key", SecretValue::new("sk"))
                .await;
            assert!(
                matches!(set, Err(SecretsError::InvalidOrg)),
                "set_for_org({org:?}) 应 InvalidOrg"
            );
            let del = b.delete_for_org(org, "x_api_key").await;
            assert!(
                matches!(del, Err(SecretsError::InvalidOrg)),
                "delete_for_org({org:?}) 应 InvalidOrg"
            );
            let list = b.list_for_org(org).await;
            assert!(
                matches!(list, Err(SecretsError::InvalidOrg)),
                "list_for_org({org:?}) 应 InvalidOrg"
            );
        }
        // 守卫拒写后，全局层与文件均未被污染（__global__ 经 set_global 仍正常）。
        b.set_global("ok_api_key", SecretValue::new("sk-ok"))
            .await
            .unwrap();
        assert_eq!(
            b.list_global().await.unwrap(),
            vec!["ok_api_key".to_string()]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
