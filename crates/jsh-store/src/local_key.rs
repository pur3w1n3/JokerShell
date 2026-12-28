//! 本地自动解锁密钥（DK）持久化：写在程序数据目录的 `vault.key`，不再依赖 OS 凭据库。
//!
//! 历史问题：DK 曾存进系统 keyring，而 keyring 条目可能与磁盘上的保险库数据库不匹配
//! （升级/清库/多份数据目录时尤其常见），导致 `restore_key` 校验失败、反复要求主口令。
//! 现在 DK 与数据库同目录存放，两者始终配套；只有首次设置、改主口令或导出凭证时才
//! 需要重新输入主口令。
//!
//! 安全边界：本文件只依赖文件系统权限保护（Unix 0600；Windows 尽力设只读+隐藏，
//! 不强求 ACL）。因此"能读取程序数据目录即能解锁保险库"，安全性低于与系统登录绑定的
//! OS keyring；如需最高隔离，删除 `vault.key` 并用 `JSH_VAULT_NO_AUTOUNLOCK=1` 关闭自动解锁。

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use jsh_core::{DomainError, Result};
use zeroize::Zeroizing;

/// 自动解锁密钥文件名（位于数据目录下）。
pub const DK_FILE_NAME: &str = "vault.key";

#[cfg(windows)]
const DPAPI_PREFIX: &str = "dpapi:";
#[cfg(windows)]
const DPAPI_ENTROPY: &[u8] = b"jokershell-vault-dk-v1";

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn dk_path(dir: &Path) -> std::path::PathBuf {
    dir.join(DK_FILE_NAME)
}

fn hex_bytes(bytes: &[u8]) -> Zeroizing<String> {
    let mut s = Zeroizing::new(String::with_capacity(bytes.len() * 2));
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn unhex_bytes(text: &str) -> Option<Zeroizing<Vec<u8>>> {
    if text.is_empty() || text.len() % 2 != 0 || !text.is_ascii() {
        return None;
    }
    let mut out = Zeroizing::new(Vec::with_capacity(text.len() / 2));
    for chunk in text.as_bytes().chunks_exact(2) {
        let hi = (chunk[0] as char).to_digit(16)?;
        let lo = (chunk[1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

/// DK → 64 位小写 hex（使用 Zeroizing 防止离开作用域后明文残留堆内存）。
#[cfg(any(not(windows), test))]
fn hex(bytes: &[u8; 32]) -> Zeroizing<String> {
    hex_bytes(bytes)
}

/// 64 位 hex → DK。非 ASCII 直接拒绝：按字节切分前必须确认落在 UTF-8 字符边界上，
/// 否则 `as_bytes()` 的 `chunks_exact(2)` 会把多字节字符切开（此处安全，但仍显式防御）。
fn unhex(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.is_ascii() {
        return None;
    }
    let bytes = unhex_bytes(text)?;
    let arr: &[u8; 32] = bytes.as_slice().try_into().ok()?;
    Some(*arr)
}

#[cfg(windows)]
fn dpapi_protect(plain: &[u8; 32]) -> Result<Vec<u8>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: plain.len() as u32,
        pbData: plain.as_ptr() as *mut u8,
    };
    let entropy_blob = CRYPT_INTEGER_BLOB {
        cbData: DPAPI_ENTROPY.len() as u32,
        pbData: DPAPI_ENTROPY.as_ptr() as *mut u8,
    };
    let mut out_blob = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    let ok = unsafe {
        CryptProtectData(
            &in_blob,
            std::ptr::null(),
            &entropy_blob,
            std::ptr::null_mut(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if ok == 0 || out_blob.pbData.is_null() {
        return Err(DomainError::storage(format!(
            "Windows DPAPI 加密本地 DK 失败: {}",
            std::io::Error::last_os_error()
        )));
    }
    let slice = unsafe { std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize) };
    let protected = slice.to_vec();
    unsafe {
        LocalFree(out_blob.pbData as _);
    }
    Ok(protected)
}

#[cfg(windows)]
fn dpapi_unprotect(cipher: &[u8]) -> Option<[u8; 32]> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };
    if cipher.is_empty() {
        return None;
    }
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: cipher.len() as u32,
        pbData: cipher.as_ptr() as *mut u8,
    };
    let entropy_blob = CRYPT_INTEGER_BLOB {
        cbData: DPAPI_ENTROPY.len() as u32,
        pbData: DPAPI_ENTROPY.as_ptr() as *mut u8,
    };
    let mut out_blob = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    let ok = unsafe {
        CryptUnprotectData(
            &in_blob,
            std::ptr::null_mut(),
            &entropy_blob,
            std::ptr::null_mut(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if ok == 0 || out_blob.pbData.is_null() {
        return None;
    }
    let slice = unsafe { std::slice::from_raw_parts_mut(out_blob.pbData, out_blob.cbData as usize) };
    let result: Option<[u8; 32]> = slice.try_into().ok();
    // 释放系统缓冲区前先清零明文密钥。
    for b in slice.iter_mut() {
        *b = 0;
    }
    unsafe {
        LocalFree(out_blob.pbData as _);
    }
    result
}

fn encode_dk_for_disk(key: &[u8; 32]) -> Result<Zeroizing<String>> {
    #[cfg(windows)]
    {
        let blob = dpapi_protect(key)?;
        let hex_blob = hex_bytes(&blob);
        let mut out = Zeroizing::new(String::with_capacity(DPAPI_PREFIX.len() + hex_blob.len()));
        out.push_str(DPAPI_PREFIX);
        out.push_str(&hex_blob);
        Ok(out)
    }
    #[cfg(not(windows))]
    {
        Ok(hex(key))
    }
}

/// 临时文件路径：与最终文件同目录，保证 rename 是同一文件系统内的原子替换。
fn temp_path(dir: &Path) -> std::path::PathBuf {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    dir.join(format!(
        ".{DK_FILE_NAME}.tmp-{}-{ns}-{seq}",
        std::process::id()
    ))
}

/// 把 32 字节 DK 以 64 位 hex 写入 `dir/vault.key`。
/// 先写临时文件再 rename：Unix 上替换是原子的，杜绝读到半截文件；
/// Windows 上只读属性会妨碍覆盖，先去掉属性并删除旧文件再 rename（原子性降级，
/// 但进程崩溃最多留下临时文件，不会留下损坏的 DK）。
pub fn save_dk(dir: &Path, key: &[u8; 32]) -> Result<()> {
    fs::create_dir_all(dir).map_err(|e| DomainError::storage(format!("创建数据目录失败: {e}")))?;

    let target = dk_path(dir);
    let tmp = temp_path(dir);

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // 创建瞬间就是 0600，不存在短暂的可读窗口。
        options.mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_ATTRIBUTE_HIDDEN：尽力降低被误删/误读的概率（非安全边界）。
        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
        options.attributes(FILE_ATTRIBUTE_HIDDEN);
    }

    {
        let mut file = options
            .open(&tmp)
            .map_err(|e| DomainError::storage(format!("创建临时 DK 文件失败: {e}")))?;
        let encoded = encode_dk_for_disk(key)?;
        file.write_all(encoded.as_bytes())
            .map_err(|e| DomainError::storage(format!("写入 DK 失败: {e}")))?;
        file.sync_all()
            .map_err(|e| DomainError::storage(format!("刷新 DK 文件失败: {e}")))?;
    }

    #[cfg(windows)]
    if target.exists() {
        // 旧文件若带只读属性则 rename 会失败；尽力清除属性并删除。
        if let Ok(meta) = fs::metadata(&target) {
            let mut perms = meta.permissions();
            // 仅 Windows 分支（cfg(windows)），Unix 不会编译到此句；为覆盖旧文件清除只读属性。
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            let _ = fs::set_permissions(&target, perms);
        }
        let _ = fs::remove_file(&target);
    }

    fs::rename(&tmp, &target)
        .map_err(|e| DomainError::storage(format!("替换 DK 文件失败: {e}")))?;

    #[cfg(windows)]
    {
        // 尽力设置只读（隐藏属性已在创建时设置）。Windows 权限模型下这只是"防误操作"，
        // 无法阻止同用户进程读取；真正的安全边界见模块文档。
        if let Ok(meta) = fs::metadata(&target) {
            let mut perms = meta.permissions();
            perms.set_readonly(true);
            let _ = fs::set_permissions(&target, perms);
        }
    }

    Ok(())
}

/// 读取 `dir/vault.key` 并解析出 DK；文件缺失、损坏、权限不足均返回 None（由调用方
/// 降级为要求输入主口令），绝不 panic。
pub fn load_dk(dir: &Path) -> Option<[u8; 32]> {
    let raw = Zeroizing::new(fs::read_to_string(dk_path(dir)).ok()?);
    let trimmed = raw.trim();
    #[cfg(windows)]
    if let Some(hex_blob) = trimmed.strip_prefix(DPAPI_PREFIX) {
        let cipher = unhex_bytes(hex_blob)?;
        return dpapi_unprotect(&cipher);
    }
    let dk = unhex(trimmed)?;
    // 兼容旧版明文 hex：在 Windows 上首次读取成功后透明升级为 DPAPI 加密落盘。
    #[cfg(windows)]
    {
        let _ = save_dk(dir, &dk);
    }
    Some(dk)
}

/// 清除本地 DK（下次启动需重新输入主口令）。
///
/// Windows 上 `save_dk` 会给 `vault.key` 设置只读属性，直接 `remove_file` 会失败；
/// 先清只读属性再删除。文件本来就不存在视为成功；其它删除失败必须上报，
/// 否则 `vault_lock` 会误报锁定成功而磁盘上仍保留可自动解锁的 DK。
pub fn clear_dk(dir: &Path) -> Result<()> {
    let path = dk_path(dir);
    if !path.exists() {
        return Ok(());
    }
    #[cfg(windows)]
    {
        if let Ok(meta) = fs::metadata(&path) {
            if meta.permissions().readonly() {
                let mut perms = meta.permissions();
                #[allow(clippy::permissions_set_readonly_false)]
                perms.set_readonly(false);
                let _ = fs::set_permissions(&path, perms);
            }
        }
    }
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(DomainError::storage(format!("清除本地 DK 文件失败: {e}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_load_clear_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_dk(dir.path()).is_none());

        let key = [0xa5u8; 32];
        save_dk(dir.path(), &key).unwrap();
        assert_eq!(load_dk(dir.path()), Some(key));

        // 再写一次不同的 DK，验证覆盖（rename）路径。
        let key2 = [0x5au8; 32];
        save_dk(dir.path(), &key2).unwrap();
        assert_eq!(load_dk(dir.path()), Some(key2));
        let on_disk = fs::read_to_string(dir.path().join(DK_FILE_NAME)).unwrap();
        #[cfg(windows)]
        {
            assert!(
                on_disk.starts_with(DPAPI_PREFIX),
                "Windows 下 vault.key 应以 DPAPI 密文落盘"
            );
            assert!(
                !on_disk.contains(hex(&key2).as_str()),
                "Windows 下 vault.key 不得包含明文 hex"
            );
        }
        #[cfg(not(windows))]
        assert_eq!(on_disk, hex(&key2).as_str());

        // Windows 上 save_dk 会把文件设为只读；clear_dk 必须先清属性再删除。
        clear_dk(dir.path()).unwrap();
        assert!(load_dk(dir.path()).is_none());
        // 再次清除（文件不存在）必须幂等成功。
        clear_dk(dir.path()).unwrap();

        // 目录尚未创建时也应能保存（创建目录），随后正常回读。
        let nested = dir.path().join("nested");
        save_dk(&nested, &key).unwrap();
        assert_eq!(load_dk(&nested), Some(key));
    }

    #[test]
    fn corrupted_file_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(DK_FILE_NAME), b"not-a-dk").unwrap();
        assert!(load_dk(dir.path()).is_none());

        // 非 ASCII 的 64 字节内容不得触发 panic（与 keyring_store 的回归用例同因）。
        let bad = format!("{}a", "你".repeat(21));
        assert_eq!(bad.len(), 64);
        fs::write(dir.path().join(DK_FILE_NAME), bad).unwrap();
        assert!(load_dk(dir.path()).is_none());

        // 合法长度但含非 hex 字符同样拒绝。
        fs::write(dir.path().join(DK_FILE_NAME), "g".repeat(64)).unwrap();
        assert!(load_dk(dir.path()).is_none());
    }

    #[test]
    #[cfg(windows)]
    fn legacy_plaintext_hex_loads_and_upgrades_to_dpapi() {
        let dir = tempfile::tempdir().unwrap();
        let key = [0x42u8; 32];
        fs::write(dir.path().join(DK_FILE_NAME), hex(&key).as_bytes()).unwrap();
        assert_eq!(load_dk(dir.path()), Some(key));
        let upgraded = fs::read_to_string(dir.path().join(DK_FILE_NAME)).unwrap();
        assert!(upgraded.starts_with(DPAPI_PREFIX));
        assert_eq!(load_dk(dir.path()), Some(key));
        // 篡改 DPAPI 密文应返回 None 而不是 panic。
        let _ = clear_dk(dir.path());
        fs::write(dir.path().join(DK_FILE_NAME), "dpapi:deadbeef").unwrap();
        assert!(load_dk(dir.path()).is_none());
    }

    #[test]
    #[cfg(unix)]
    fn dk_file_is_owner_only_on_unix() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        save_dk(dir.path(), &[0x11u8; 32]).unwrap();
        let mode = fs::metadata(dir.path().join(DK_FILE_NAME))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
