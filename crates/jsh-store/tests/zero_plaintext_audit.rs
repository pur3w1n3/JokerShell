//! 凭证零明文落盘审计（docs/00 §4、docs/04 阶段 6）。
//! 验证：即便配置了带凭证的连接，SQLite 文件中也不出现任何秘密字节。

use std::sync::Arc;

use jsh_core::{ConnectionProfile, Credential, CredentialRef, Protocol, Secret};
use jsh_store::{AppStore, InMemoryCredentialStore, SqliteStore};

#[test]
fn credentials_never_appear_in_sqlite_file() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("jokershell-audit.db");

    let secret_value = "SUPER_SECRET_AUDIT_VALUE_9f3a";
    let username = "audit-user";

    {
        let sqlite = Arc::new(SqliteStore::open(&db_path).unwrap());
        // 测试环境用内存凭证仓储代替 keyring；关键点是 SQLite 只存引用。
        let creds = Arc::new(InMemoryCredentialStore::default());
        let store = AppStore::new(sqlite.clone(), sqlite, creds);

        let mut profile = ConnectionProfile::new("audit", Protocol::Ssh, "10.0.0.1", 22);
        let cred = Credential {
            username: username.into(),
            secret: Secret::Password(secret_value.into()),
        };
        profile.credential_ref = CredentialRef::new("jokershell:profile:audit-1");
        store
            .put_credential(&profile.credential_ref, &cred)
            .unwrap();
        store.upsert_profile(&profile).unwrap();

        // 结构化数据里只有 credential_ref，不含明文秘密。
        let stored = store.profile(profile.id).unwrap();
        assert_eq!(stored.credential_ref.as_str(), "jokershell:profile:audit-1");
    }

    // 读取 SQLite 文件原始字节，断言秘密与用户名都不出现。
    let bytes = std::fs::read(&db_path).expect("读取数据库文件");
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        !text.contains(secret_value),
        "SQLite 文件中出现了明文密码！违反零明文落盘约束"
    );
    assert!(
        !text.contains(username),
        "SQLite 文件中出现了凭证用户名！凭证应只存密钥环引用"
    );
    // credential_ref 本身作为引用允许存在（它不含秘密）。
    assert!(text.contains("jokershell:profile:audit-1"));
}
