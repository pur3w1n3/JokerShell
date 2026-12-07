//! OpenSSH known_hosts 兼容性端到端测试。
//! 覆盖：标准行 / base64 公钥 / [host]:port / 逗号多主机 / 通配符 / 否定 /
//! 哈希化主机 / 注释空行 / 旧格式迁移 / 多指纹 / 换行不通过 / 写入格式。

use std::fs;

use jsh_core::HostKeyVerifier;
use jsh_store::KnownHostsStore;

fn store_with(contents: &str) -> (tempfile::TempDir, KnownHostsStore) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("known_hosts");
    fs::write(&path, contents).unwrap();
    let store = KnownHostsStore::open(&path).unwrap();
    (dir, store)
}

#[test]
fn openssh_sha256_line_is_trusted() {
    let (_dir, store) =
        store_with("example.com SHA256:T7SvZ2cslqpPj6nKzitCBHHlpVF3r3MvLwmFL0fk0IE\n");
    assert!(store
        .verify(
            "example.com",
            22,
            "SHA256:T7SvZ2cslqpPj6nKzitCBHHlpVF3r3MvLwmFL0fk0IE"
        )
        .unwrap());
    assert!(!store.verify("example.com", 22, "SHA256:evil").unwrap());
}

#[test]
fn openssh_base64_public_key_line_is_trusted() {
    // OpenSSH 默认存公钥 base64 而非指纹；须换算成 SHA256 指纹再比对。
    let (_dir, store) = store_with(
        "example.com ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ comment\n",
    );
    assert!(store
        .verify(
            "example.com",
            22,
            "SHA256:T7SvZ2cslqpPj6nKzitCBHHlpVF3r3MvLwmFL0fk0IE"
        )
        .unwrap());
    assert!(!store.verify("example.com", 22, "SHA256:evil").unwrap());
}

#[test]
fn nonstandard_port_bracket_form() {
    let (_dir, store) = store_with("[example.com]:2222 SHA256:portkey\n");
    assert!(store.verify("example.com", 2222, "SHA256:portkey").unwrap());
    // 同一主机的 22 端口未被记录：按 TOFU 首次信任，不受影响。
    assert!(store.verify("example.com", 22, "SHA256:other").unwrap());
    // 非 22 端口的错误指纹必须被拒绝。
    assert!(!store.verify("example.com", 2222, "SHA256:evil").unwrap());
}

#[test]
fn comma_separated_hosts() {
    let (_dir, store) = store_with("host1,host2,10.0.0.9 SHA256:shared\n");
    assert!(store.verify("host1", 22, "SHA256:shared").unwrap());
    assert!(store.verify("host2", 22, "SHA256:shared").unwrap());
    assert!(store.verify("10.0.0.9", 22, "SHA256:shared").unwrap());
    // 未列出的主机不属于这条记录（首次出现按 TOFU 独立信任）。
    assert!(store.verify("host3", 22, "SHA256:shared").unwrap());
    assert!(!store.verify("host1", 22, "SHA256:attacker").unwrap());
}

#[test]
fn glob_wildcards() {
    let (_dir, store) = store_with("*.corp.example,web?? SHA256:wild\n");
    assert!(store.verify("db1.corp.example", 22, "SHA256:wild").unwrap());
    assert!(store.verify("web01", 22, "SHA256:wild").unwrap());
    // `web??` 不匹配 `web0`（未命中任何模式，fingerprints 为空）。
    assert!(store.fingerprints("web0", 22).is_empty());
    // 已命中的模式对未登记指纹仍须拒绝。
    assert!(!store.verify("web01", 22, "SHA256:evil").unwrap());
}

#[test]
fn negated_pattern_excludes_host() {
    let (_dir, store) = store_with("*.example,!bad.example SHA256:guarded\n");
    assert!(store.verify("good.example", 22, "SHA256:guarded").unwrap());
    // 否定命中 → 该记录不适用；此主机视为新主机，TOFU 信任另一指纹。
    assert!(store.verify("bad.example", 22, "SHA256:newkey").unwrap());
    // 但原有受保护主机仍只认原指纹。
    assert!(!store.verify("good.example", 22, "SHA256:newkey").unwrap());
}

#[test]
fn hashed_hostnames() {
    // 来自 russh 自带向量：该 |1| 记录的是 example.com（22 端口）。
    let (_dir, store) = store_with(
        "|1|O33ESRMWPVkMYIwJ1Uw+n877jTo=|nuuC5vEqXlEZ/8BXQR7m619W6Ak= SHA256:hashedkey\n",
    );
    assert!(store.verify("example.com", 22, "SHA256:hashedkey").unwrap());
    assert!(store.fingerprint("example.com", 22).as_deref() == Some("SHA256:hashedkey"));
}

#[test]
fn comments_blank_lines_and_inline_comment() {
    let (_dir, store) = store_with(
        "# 头部注释\n\
         \n\
         example.com ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ 这是注释\n\
         \n",
    );
    assert!(store
        .verify(
            "example.com",
            22,
            "SHA256:T7SvZ2cslqpPj6nKzitCBHHlpVF3r3MvLwmFL0fk0IE"
        )
        .unwrap());
}

#[test]
fn legacy_format_is_migrated_without_losing_trust() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("known_hosts");
    fs::write(
        &path,
        "old22.example:22\tSHA256:legacy22\nold2222.example:2222\tSHA256:legacy2222\n",
    )
    .unwrap();
    let store = KnownHostsStore::open(&path).unwrap();
    assert!(store
        .verify("old22.example", 22, "SHA256:legacy22")
        .unwrap());
    assert!(store
        .verify("old2222.example", 2222, "SHA256:legacy2222")
        .unwrap());
    assert!(!store.verify("old22.example", 22, "SHA256:evil").unwrap());

    // 下一次写入会把迁移后的记录以 OpenSSH 语法落盘。
    assert!(store.verify("new.example", 22, "SHA256:new").unwrap());
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains("old22.example SHA256:legacy22"), "{text}");
    assert!(
        text.contains("[old2222.example]:2222 SHA256:legacy2222"),
        "{text}"
    );
}

#[test]
fn multiple_fingerprints_same_host() {
    // OpenSSH 允许同一主机多行（不同密钥类型）。两种指纹都应命中。
    let (_dir, store) = store_with(
        "example.com ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ\n\
         example.com SHA256:SvzqXV/w1JLsbntg1WRzuMw9vHAaDQHjIKLlxH0h1EM\n",
    );
    assert!(store
        .verify(
            "example.com",
            22,
            "SHA256:T7SvZ2cslqpPj6nKzitCBHHlpVF3r3MvLwmFL0fk0IE"
        )
        .unwrap());
    assert!(store
        .verify(
            "example.com",
            22,
            "SHA256:SvzqXV/w1JLsbntg1WRzuMw9vHAaDQHjIKLlxH0h1EM"
        )
        .unwrap());
    assert_eq!(store.fingerprints("example.com", 22).len(), 2);
}

#[test]
fn key_type_change_recorded_key_does_not_false_alarm_but_unknown_key_fails() {
    // 场景：主机换了密钥类型，但新密钥已在 known_hosts 中登记 → 不误报 MITM。
    let (_dir, store) = store_with(
        "example.com ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ\n\
         example.com SHA256:rsa-fingerprint\n",
    );
    assert!(store
        .verify(
            "example.com",
            22,
            "SHA256:T7SvZ2cslqpPj6nKzitCBHHlpVF3r3MvLwmFL0fk0IE"
        )
        .unwrap());
    assert!(store
        .verify("example.com", 22, "SHA256:rsa-fingerprint")
        .unwrap());
    // 完全未登记的指纹 → 拒绝（中间人检测保留）。
    assert!(!store.verify("example.com", 22, "SHA256:attacker").unwrap());
}

#[test]
fn learn_appends_new_fingerprint_without_replacing() {
    let (_dir, store) = store_with("example.com SHA256:first\n");
    assert!(store.verify("example.com", 22, "SHA256:first").unwrap());
    store.learn("example.com", 22, "SHA256:second").unwrap();
    assert!(store.verify("example.com", 22, "SHA256:first").unwrap());
    assert!(store.verify("example.com", 22, "SHA256:second").unwrap());
    assert_eq!(store.fingerprints("example.com", 22).len(), 2);
}

#[test]
fn crlf_and_missing_trailing_newline_are_handled() {
    let (_dir, store) = store_with(
        "a.example SHA256:one\r\n\
         b.example SHA256:two\r\n\
         c.example SHA256:three",
    );
    assert!(store.verify("a.example", 22, "SHA256:one").unwrap());
    assert!(store.verify("b.example", 22, "SHA256:two").unwrap());
    assert!(store.verify("c.example", 22, "SHA256:three").unwrap());
}

#[test]
fn writes_openssh_syntax_with_port_rules_and_is_deterministic() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("known_hosts");
    let store = KnownHostsStore::open(&path).unwrap();
    assert!(store.verify("plain.example", 22, "SHA256:one").unwrap());
    assert!(store.verify("alt.example", 2022, "SHA256:two").unwrap());

    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains("plain.example SHA256:one"), "{text}");
    assert!(text.contains("[alt.example]:2022 SHA256:two"), "{text}");
    // 不得残留旧式 `host:port<TAB>` 或临时文件。
    assert!(!text.contains('\t'), "{text}");
    for entry in fs::read_dir(dir.path()).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(!name.contains(".tmp-"), "残留临时文件: {name}");
    }
}
