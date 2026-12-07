//! `text/uri-list` 编解码（RFC 2483）与本地路径 ↔ `file://` URI 转换。
//!
//! 这里全部是纯函数：不访问文件系统、不接触剪贴板，因此在任何平台都能单测。
//! 路径语义显式用 [`PathFlavor`] 参数化，Windows 上也能覆盖 Unix 分支（反之亦然）。
//!
//! 约定：
//! - URI 行以 CRLF（也接受 LF）分隔，`#` 开头为注释行，空行忽略；
//! - 只接受 `file:` URI，其它 scheme 一律过滤；
//! - 百分号转义按 UTF-8 字节解码，非法 `%XX` 视为无效行；
//! - Windows 支持盘符路径与 UNC；Unix 只接受空主机或 `localhost`；
//! - 同一列表内去重（Windows 语义不区分大小写）。

/// 路径语义：决定 `file://` URI 与本地路径的互相转换方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathFlavor {
    Windows,
    Unix,
}

impl PathFlavor {
    /// 当前编译目标的路径语义。
    pub const fn native() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else {
            Self::Unix
        }
    }

    /// Windows 路径不区分大小写（去重与比较用）。
    pub const fn case_insensitive(self) -> bool {
        matches!(self, Self::Windows)
    }
}

fn is_unreserved(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~')
}

/// 百分号编码：保留 RFC 3986 unreserved 字符以及 `keep` 判定为真的字节。
pub fn percent_encode(bytes: &[u8], keep: impl Fn(u8) -> bool) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &byte in bytes {
        if is_unreserved(byte) || keep(byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// 百分号解码为原始字节；`%` 后不是两位十六进制时返回 `None`。
pub fn percent_decode(input: &str) -> Option<Vec<u8>> {
    fn hex(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hi = hex(*bytes.get(index + 1)?)?;
            let lo = hex(*bytes.get(index + 2)?)?;
            out.push(hi << 4 | lo);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    Some(out)
}

/// 本地路径 → `file://` URI；相对路径、空路径、含 NUL 的路径返回 `None`。
pub fn path_to_file_uri(path: &str, flavor: PathFlavor) -> Option<String> {
    if path.is_empty() || path.contains('\0') {
        return None;
    }
    match flavor {
        PathFlavor::Unix => {
            if !path.starts_with('/') {
                return None;
            }
            // 路径分隔符保持原样，其余字节（空格、中文、#、% 等）全部转义。
            Some(format!(
                "file://{}",
                percent_encode(path.as_bytes(), |b| b == b'/')
            ))
        }
        PathFlavor::Windows => windows_path_to_uri(path),
    }
}

fn windows_path_to_uri(path: &str) -> Option<String> {
    // 统一分隔符并去掉 canonicalize 可能留下的 verbatim 前缀。
    let path = path.replace('/', "\\");
    let path = if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        path
    };
    let encode_path =
        |tail: &str| percent_encode(tail.replace('\\', "/").as_bytes(), |b| b == b'/');
    if let Some(rest) = path.strip_prefix(r"\\") {
        // UNC：\\server\share\dir → file://server/share/dir
        let mut parts = rest.splitn(2, '\\');
        let server = parts.next().unwrap_or_default();
        if server.is_empty() {
            return None;
        }
        let tail = parts.next().unwrap_or_default();
        let mut uri = format!("file://{}", percent_encode(server.as_bytes(), |_| false));
        if !tail.is_empty() {
            uri.push('/');
            uri.push_str(&encode_path(tail));
        }
        Some(uri)
    } else {
        // 盘符：C:\dir → file:///C:/dir
        let bytes = path.as_bytes();
        if bytes.len() < 2 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' {
            return None;
        }
        let drive = &path[..2];
        let tail = path[2..].trim_start_matches(['\\', '/']);
        Some(format!("file:///{drive}/{}", encode_path(tail)))
    }
}

/// `file://` URI → 本地路径；非 `file:`、主机不受支持或路径不是绝对路径时返回 `None`。
pub fn file_uri_to_path(uri: &str, flavor: PathFlavor) -> Option<String> {
    let uri = uri.trim();
    if uri.len() < 5 || !uri[..5].eq_ignore_ascii_case("file:") {
        return None;
    }
    // 先去掉 fragment / query，再做百分号解码（文件名里的 # ? 必须是转义形式）。
    let rest = uri[5..].split(['#', '?']).next().unwrap_or_default();
    let (authority, path) = match rest.strip_prefix("//") {
        Some(after) => match after.find('/') {
            Some(index) => (&after[..index], &after[index..]),
            None => (after, ""),
        },
        None => ("", rest),
    };
    let decoded = percent_decode(path)?;
    if decoded.contains(&0) {
        return None;
    }
    let path = String::from_utf8_lossy(&decoded).into_owned();
    match flavor {
        PathFlavor::Unix => {
            if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
                return None;
            }
            path.starts_with('/').then_some(path)
        }
        PathFlavor::Windows => windows_uri_to_path(authority, &path),
    }
}

fn windows_uri_to_path(authority: &str, path: &str) -> Option<String> {
    if authority.is_empty() || authority.eq_ignore_ascii_case("localhost") {
        let mut path = path.trim_start_matches('/').replace('/', "\\");
        // 老式写法 file:///C|/dir：把盘符后的 `|` 还原成 `:`。
        let bytes = path.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b'|' {
            path.replace_range(1..2, ":");
        }
        let bytes = path.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            Some(path)
        } else {
            None
        }
    } else if authority.len() == 2
        && authority.as_bytes()[0].is_ascii_alphabetic()
        && authority.as_bytes()[1] == b':'
    {
        // 非标准但常见的 file://C:/dir：把主机当成盘符。
        Some(format!(
            "{}{}",
            authority.to_ascii_uppercase(),
            path.replace('/', "\\")
        ))
    } else {
        // UNC：file://server/share/dir → \\server\share\dir
        Some(format!(r"\\{authority}{}", path.replace('/', "\\")))
    }
}

/// 文件路径列表 → `text/uri-list` 文本（每行 CRLF 结尾）。
/// 无法转换成 URI 的条目被跳过（例如相对路径）。
pub fn build_uri_list(paths: &[String], flavor: PathFlavor) -> String {
    let mut out = String::new();
    for path in paths {
        if let Some(uri) = path_to_file_uri(path, flavor) {
            out.push_str(&uri);
            out.push_str("\r\n");
        }
    }
    out
}

/// `text/uri-list` 文本 → 去重后的本地路径列表。
/// 注释行、空行、非 `file:` URI、非本地主机（Unix）与无法解码的行都会被过滤。
pub fn parse_uri_list(text: &str, flavor: PathFlavor) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r').trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(path) = file_uri_to_path(line, flavor) else {
            continue;
        };
        let key = if flavor.case_insensitive() {
            path.to_lowercase()
        } else {
            path.clone()
        };
        if seen.insert(key) {
            out.push(path);
        }
    }
    out
}

/// 字符串级校验（不访问文件系统）：空串、含 NUL、非绝对路径都算无效。
/// 返回 `(有效, 无效)`，均保持输入顺序。
pub fn validate_paths(
    paths: impl IntoIterator<Item = String>,
    flavor: PathFlavor,
) -> (Vec<String>, Vec<String>) {
    let mut valid = Vec::new();
    let mut invalid = Vec::new();
    for raw in paths {
        let path = raw.trim();
        if path.is_empty() || path.contains('\0') || !is_absolute(path, flavor) {
            invalid.push(raw);
        } else {
            valid.push(path.to_string());
        }
    }
    (valid, invalid)
}

fn is_absolute(path: &str, flavor: PathFlavor) -> bool {
    match flavor {
        PathFlavor::Unix => path.starts_with('/'),
        PathFlavor::Windows => {
            let bytes = path.as_bytes();
            (bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && matches!(bytes[2], b'\\' | b'/'))
                || path.starts_with(r"\\")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn percent_roundtrip_keeps_reserved_bytes() {
        let raw = "a b/中文#%.txt";
        let encoded = percent_encode(raw.as_bytes(), |b| b == b'/');
        assert_eq!(encoded, "a%20b/%E4%B8%AD%E6%96%87%23%25.txt");
        assert_eq!(percent_decode(&encoded).unwrap(), raw.as_bytes());
        // 非法转义明确失败，不静默吞掉。
        assert!(percent_decode("bad%2").is_none());
        assert!(percent_decode("bad%zz").is_none());
    }

    #[test]
    fn unix_path_uri_roundtrip() {
        let path = "/home/user/我的 文件 #1.txt";
        let uri = path_to_file_uri(path, PathFlavor::Unix).unwrap();
        assert_eq!(
            uri,
            "file:///home/user/%E6%88%91%E7%9A%84%20%E6%96%87%E4%BB%B6%20%231.txt"
        );
        assert_eq!(
            file_uri_to_path(&uri, PathFlavor::Unix).unwrap(),
            "/home/user/我的 文件 #1.txt"
        );
        // localhost 主机接受；远程主机在 Unix 上不映射成本地路径。
        assert_eq!(
            file_uri_to_path("file://localhost/tmp/a", PathFlavor::Unix).unwrap(),
            "/tmp/a"
        );
        assert!(file_uri_to_path("file://server/share/a", PathFlavor::Unix).is_none());
        // 相对路径不能生成 URI。
        assert!(path_to_file_uri("relative/a", PathFlavor::Unix).is_none());
    }

    #[test]
    fn windows_drive_uri_roundtrip() {
        let path = r"C:\Users\张三\Desktop\a b.txt";
        let uri = path_to_file_uri(path, PathFlavor::Windows).unwrap();
        assert_eq!(uri, "file:///C:/Users/%E5%BC%A0%E4%B8%89/Desktop/a%20b.txt");
        assert_eq!(file_uri_to_path(&uri, PathFlavor::Windows).unwrap(), path);
        // 老式 C| 盘符写法与正斜杠都能读。
        assert_eq!(
            file_uri_to_path("file:///C|/tmp/a.txt", PathFlavor::Windows).unwrap(),
            r"C:\tmp\a.txt"
        );
        assert_eq!(
            file_uri_to_path("file:///D:/x/y", PathFlavor::Windows).unwrap(),
            r"D:\x\y"
        );
        // 非标准 file://C:/dir。
        assert_eq!(
            file_uri_to_path("file://C:/dir/a", PathFlavor::Windows).unwrap(),
            r"C:\dir\a"
        );
        // 相对路径/没有盘符的路径拒绝。
        assert!(path_to_file_uri(r"tmp\a.txt", PathFlavor::Windows).is_none());
        assert!(file_uri_to_path("file:///tmp/a", PathFlavor::Windows).is_none());
    }

    #[test]
    fn windows_unc_uri_roundtrip() {
        let uri = path_to_file_uri(r"\\server\share\dir\a.txt", PathFlavor::Windows).unwrap();
        assert_eq!(uri, "file://server/share/dir/a.txt");
        assert_eq!(
            file_uri_to_path(&uri, PathFlavor::Windows).unwrap(),
            r"\\server\share\dir\a.txt"
        );
        // verbatim 前缀被剥掉。
        assert_eq!(
            path_to_file_uri(r"\\?\C:\tmp\a.txt", PathFlavor::Windows).unwrap(),
            "file:///C:/tmp/a.txt"
        );
        assert_eq!(
            path_to_file_uri(r"\\?\UNC\server\share\a.txt", PathFlavor::Windows).unwrap(),
            "file://server/share/a.txt"
        );
    }

    #[test]
    fn uri_list_handles_comments_crlf_and_dedup() {
        let text = "# comment\r\n\r\nfile:///tmp/a%20b.txt\r\nfile:///tmp/a%20b.txt\r\n\
                    http://example.com/x\r\nfile:///tmp/c.txt\r\n";
        assert_eq!(
            parse_uri_list(text, PathFlavor::Unix),
            list(&["/tmp/a b.txt", "/tmp/c.txt"])
        );

        let built = build_uri_list(&list(&["/tmp/a b.txt", "/tmp/c.txt"]), PathFlavor::Unix);
        assert_eq!(built, "file:///tmp/a%20b.txt\r\nfile:///tmp/c.txt\r\n");
        assert_eq!(
            parse_uri_list(&built, PathFlavor::Unix),
            list(&["/tmp/a b.txt", "/tmp/c.txt"])
        );
    }

    #[test]
    fn windows_uri_list_dedups_case_insensitively() {
        let text = "file:///C:/Temp/A.txt\r\nfile:///C:/Temp/a.txt\r\n";
        assert_eq!(
            parse_uri_list(text, PathFlavor::Windows),
            list(&[r"C:\Temp\A.txt"])
        );
        // Unix 语义区分大小写。
        assert_eq!(parse_uri_list(text, PathFlavor::Unix).len(), 2);
    }

    #[test]
    fn malformed_and_non_file_lines_are_filtered() {
        let text = "not-a-uri\nfile://\nfile:///tmp/%zz\nfile:///tmp/ok\n";
        assert_eq!(parse_uri_list(text, PathFlavor::Unix), list(&["/tmp/ok"]));
        assert!(build_uri_list(&[], PathFlavor::Unix).is_empty());
    }

    #[test]
    fn validate_paths_is_pure_and_flavor_aware() {
        let (valid, invalid) = validate_paths(
            list(&["/tmp/a", "relative", "", "bad\0path"]),
            PathFlavor::Unix,
        );
        assert_eq!(valid, list(&["/tmp/a"]));
        assert_eq!(invalid.len(), 3);

        let (valid, invalid) = validate_paths(
            list(&[r"C:\a", r"\\server\share", r"tmp\a"]),
            PathFlavor::Windows,
        );
        assert_eq!(valid, list(&[r"C:\a", r"\\server\share"]));
        assert_eq!(invalid, list(&[r"tmp\a"]));
    }
}
