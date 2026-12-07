//! 被动模式地址、Unix/DOS LIST 行与 MLSD 记录解析。纯函数，可独立单测。

use jsh_core::{DomainError, Result};

fn protocol_error(detail: impl Into<String>) -> DomainError {
    DomainError::protocol("ftp", detail)
}

/// 解析 PASV 回复：`227 Entering Passive Mode (h1,h2,h3,h4,p1,p2).`
pub fn parse_pasv(text: &str) -> Result<(String, u16)> {
    let open = text
        .find('(')
        .ok_or_else(|| protocol_error("PASV 回复缺少 '('"))?;
    let close = text[open + 1..]
        .find(')')
        .map(|i| open + 1 + i)
        .ok_or_else(|| protocol_error("PASV 回复缺少 ')'"))?;
    let parts: Vec<&str> = text[open + 1..close].split(',').map(str::trim).collect();
    if parts.len() != 6 {
        return Err(protocol_error(format!(
            "PASV 地址字段数量错误: {}（期望 6）",
            parts.len()
        )));
    }
    let mut nums = [0u8; 6];
    for (i, part) in parts.iter().enumerate() {
        nums[i] = part
            .parse::<u8>()
            .map_err(|_| protocol_error(format!("PASV 地址字段非法: {part}")))?;
    }
    let host = format!("{}.{}.{}.{}", nums[0], nums[1], nums[2], nums[3]);
    let port = u16::from(nums[4]) * 256 + u16::from(nums[5]);
    Ok((host, port))
}

/// 解析 EPSV 回复：`229 Entering Extended Passive Mode (|||port|)`。
///
/// 分隔符为紧跟 `'('` 的字符，端口取括号内按该分隔符切分后的第 4 段（索引 3）：
/// `<d><net-prt><d><net-addr><d><tcp-port><d>`。主机沿用控制连接主机。
pub fn parse_epsv(text: &str) -> Result<u16> {
    let open = text
        .find('(')
        .ok_or_else(|| protocol_error("EPSV 回复缺少 '('"))?;
    let rest = &text[open + 1..];
    let delim = rest
        .chars()
        .next()
        .ok_or_else(|| protocol_error("EPSV 回复缺少分隔符"))?;
    let close = rest
        .find(')')
        .ok_or_else(|| protocol_error("EPSV 回复缺少 ')'"))?;
    let body = &rest[..close];
    let field = body
        .split(delim)
        .nth(3)
        .ok_or_else(|| protocol_error("EPSV 回复缺少端口字段"))?;
    field
        .parse::<u16>()
        .map_err(|_| protocol_error(format!("EPSV 端口非法: {field}")))
}

/// 从 PWD 回复 `257 "/path" is the current directory` 中提取路径。
/// 双写引号 `""` 按 FTP 约定视为转义的字面引号。
pub fn parse_pwd(text: &str) -> Result<String> {
    let start = text
        .find('"')
        .ok_or_else(|| protocol_error("PWD 回复缺少引号路径"))?;
    let body = &text[start + 1..];
    let mut out = String::new();
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        if c == '"' {
            if chars.clone().next() == Some('"') {
                chars.next();
                out.push('"');
                continue;
            }
            return Ok(out);
        }
        out.push(c);
    }
    Err(protocol_error("PWD 回复引号未闭合"))
}

/// 文件条目类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FtpEntryType {
    File,
    Dir,
    Symlink,
    Other,
}

/// Unix `LIST` 输出中的一条记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FtpEntry {
    pub name: String,
    pub kind: FtpEntryType,
    pub size: Option<u64>,
    /// 原始时间戳文本，如 `Jan 01 12:34`。
    pub modified: Option<String>,
    /// 符号链接的目标（`name -> target` 中的 target）。
    pub link_target: Option<String>,
    /// 原始行，便于调试或上层展示。
    pub raw: String,
}

/// 解析常见 Unix `LIST` 行：`-rw-r--r-- 1 owner group 1234 Jan 01 12:34 name`。
///
/// 无法识别的行（如 `total 4`、DOS 风格列表）返回 `None`。
pub fn parse_unix_list_line(line: &str) -> Option<FtpEntry> {
    let raw = line.trim_end_matches(['\r', '\n']);
    if raw.trim().is_empty() || raw.starts_with("total ") {
        return None;
    }
    let mut it = raw.split_whitespace();
    let perm = it.next()?;
    let bytes = perm.as_bytes();
    if bytes.len() < 10 {
        return None;
    }
    let kind = match bytes[0] {
        b'-' => FtpEntryType::File,
        b'd' => FtpEntryType::Dir,
        b'l' => FtpEntryType::Symlink,
        _ => FtpEntryType::Other,
    };
    let _links = it.next()?;
    let _owner = it.next()?;
    let _group = it.next()?;
    let size = it.next()?.parse::<u64>().ok();
    let month = it.next()?;
    let day = it.next()?;
    let time = it.next()?;
    let rest: Vec<&str> = it.collect();
    if rest.is_empty() {
        return None;
    }

    let mut name = rest.join(" ");
    let mut link_target = None;
    if kind == FtpEntryType::Symlink {
        if let Some(pos) = name.find(" -> ") {
            link_target = Some(name[pos + 4..].to_string());
            name = name[..pos].to_string();
        }
    }

    Some(FtpEntry {
        name,
        kind,
        size,
        modified: Some(format!("{month} {day} {time}")),
        link_target,
        raw: raw.to_string(),
    })
}

/// 校验 DOS 列表中的时间字段：`HH:MMAM` / `HH:MMPM`（12 小时制）或 `HH:MM`（24 小时制）。
fn valid_dos_time(time: &str) -> bool {
    let upper = time.to_ascii_uppercase();
    let (clock, twelve_hour) = if let Some(prefix) = upper
        .strip_suffix("AM")
        .or_else(|| upper.strip_suffix("PM"))
    {
        (prefix, true)
    } else {
        (upper.as_str(), false)
    };
    let mut parts = clock.split(':');
    let hour: u32 = match parts.next().and_then(|s| s.parse().ok()) {
        Some(h) => h,
        None => return false,
    };
    let minute: u32 = match parts.next().and_then(|s| s.parse().ok()) {
        Some(m) => m,
        None => return false,
    };
    if parts.next().is_some() {
        return false;
    }
    if twelve_hour {
        (1..=12).contains(&hour) && minute < 60
    } else {
        hour < 24 && minute < 60
    }
}

/// 解析 DOS/Windows（IIS）风格 `LIST` 行。
///
/// 支持两种常见格式：
/// - `MM-DD-YY HH:MMAM/PM <DIR|size> name`（IIS，如 `10-20-23  03:15PM  <DIR>  folder`）
/// - `MM-DD-YY HH:MM <DIR|size> name`（部分服务器使用 24 小时制）
///
/// `<DIR>` 判为目录，纯数字判为文件；文件名可含空格。无法识别的行返回 `None`。
pub fn parse_dos_list_line(line: &str) -> Option<FtpEntry> {
    let raw = line.trim_end_matches(['\r', '\n']);
    if raw.trim().is_empty() {
        return None;
    }
    let mut it = raw.split_whitespace();

    let date = it.next()?; // MM-DD-YY
    let time = it.next()?; // HH:MMAM / HH:MM
    let marker = it.next()?; // <DIR> 或文件大小
    let name_parts: Vec<&str> = it.collect();
    if name_parts.is_empty() {
        return None;
    }

    // 日期必须为 MM-DD-YY（容忍 4 位年份），逐段校验以避免误吞 Unix 行。
    let mut date_fields = date.split('-');
    let month = date_fields.next()?;
    let day = date_fields.next()?;
    let year = date_fields.next()?;
    if date_fields.next().is_some() {
        return None;
    }
    let month_n: u32 = month.parse().ok()?;
    let day_n: u32 = day.parse().ok()?;
    let year_n: u32 = year.parse().ok()?;
    if !(1..=12).contains(&month_n) || !(1..=31).contains(&day_n) || year_n == 0 {
        return None;
    }
    if !valid_dos_time(time) {
        return None;
    }

    let (kind, size) = if marker.eq_ignore_ascii_case("<DIR>") {
        (FtpEntryType::Dir, None)
    } else {
        (FtpEntryType::File, Some(marker.parse::<u64>().ok()?))
    };

    Some(FtpEntry {
        name: name_parts.join(" "),
        kind,
        size,
        modified: Some(format!("{date} {time}")),
        link_target: None,
        raw: raw.to_string(),
    })
}

/// 将 MLSD 的 `modify` fact（`YYYYMMDDHHMMSS[.fff]`）格式化为可读时间戳。
fn format_mlsd_time(value: &str) -> Option<String> {
    let digits = value.split('.').next()?;
    if digits.len() != 14 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let year = &digits[0..4];
    let month = &digits[4..6];
    let day = &digits[6..8];
    let hour = &digits[8..10];
    let minute = &digits[10..12];
    let second = &digits[12..14];
    let month_n: u32 = month.parse().ok()?;
    let day_n: u32 = day.parse().ok()?;
    let hour_n: u32 = hour.parse().ok()?;
    let minute_n: u32 = minute.parse().ok()?;
    let second_n: u32 = second.parse().ok()?;
    if !(1..=12).contains(&month_n)
        || !(1..=31).contains(&day_n)
        || hour_n > 23
        || minute_n > 59
        || second_n > 59
    {
        return None;
    }
    Some(format!("{year}-{month}-{day} {hour}:{minute}:{second}"))
}

/// 解析 RFC 3659 MLSD 数据行：`type=file;size=123;modify=20231020131500; name.txt`。
///
/// facts 与文件名以第一个空格分隔，文件名可含空格；fact 名大小写不敏感。
/// 识别 `type` / `size` / `modify` / `UNIX.mode` / `unique`，其余 facts 忽略。
pub fn parse_mlsd_line(line: &str) -> Option<FtpEntry> {
    let raw = line.trim_end_matches(['\r', '\n']);
    let trimmed = raw.trim_start();
    let (facts_str, name) = trimmed.split_once(' ')?;
    if name.is_empty() {
        return None;
    }

    let mut kind = FtpEntryType::Other;
    let mut size = None;
    let mut modified = None;
    let mut link_target = None;
    let mut saw_type = false;
    let mut saw_fact = false;
    let mut symlink_by_mode = false;

    for fact in facts_str.split(';') {
        let fact = fact.trim();
        if fact.is_empty() {
            continue;
        }
        let (key, value) = match fact.split_once('=') {
            Some(kv) => kv,
            None => continue,
        };
        saw_fact = true;
        let value = value.trim();
        if key.eq_ignore_ascii_case("type") {
            saw_type = true;
            let lower = value.to_ascii_lowercase();
            if lower == "file" {
                kind = FtpEntryType::File;
            } else if lower == "dir" || lower == "cdir" || lower == "pdir" {
                kind = FtpEntryType::Dir;
            } else if lower == "link" || lower.starts_with("os.unix=") {
                kind = FtpEntryType::Symlink;
                // `OS.unix=slink:/target` / `OS.unix=symlink:/target` 携带链接目标。
                if let Some(pos) = value.find("link:") {
                    link_target = Some(value[pos + "link:".len()..].to_string());
                }
            } else {
                kind = FtpEntryType::Other;
            }
        } else if key.eq_ignore_ascii_case("size") {
            size = value.parse::<u64>().ok();
        } else if key.eq_ignore_ascii_case("modify") {
            modified = format_mlsd_time(value);
        } else if key.eq_ignore_ascii_case("unix.mode") {
            // Unix mode 以八进制给出，S_IFLNK = 0120000 表示符号链接。
            if let Ok(mode) = u32::from_str_radix(value, 8) {
                if mode & 0o170_000 == 0o120_000 {
                    symlink_by_mode = true;
                }
            }
        }
        // `unique`、`perm`、`sizd`、`create` 等 fact 目前无需使用，忽略即可。
    }

    if !saw_fact {
        return None;
    }
    if symlink_by_mode {
        kind = FtpEntryType::Symlink;
    } else if !saw_type && size.is_some() {
        // 少数服务器省略 type，按是否存在 size 推断为文件。
        kind = FtpEntryType::File;
    }

    Some(FtpEntry {
        name: name.to_string(),
        kind,
        size,
        modified,
        link_target,
        raw: raw.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pasv_address() {
        let (host, port) = parse_pasv("227 Entering Passive Mode (192,168,1,2,20,80).").unwrap();
        assert_eq!(host, "192.168.1.2");
        assert_eq!(port, 5200); // 20 * 256 + 80
    }

    #[test]
    fn epsv_port() {
        assert_eq!(
            parse_epsv("229 Entering Extended Passive Mode (|||2121|)").unwrap(),
            2121
        );
        assert_eq!(parse_epsv("229 EPSV (!!!4567!!)").unwrap(), 4567);
    }

    #[test]
    fn malformed_passive_replies() {
        assert!(parse_pasv("227 no address").is_err());
        assert!(parse_pasv("227 (1,2,3,4,5)").is_err());
        assert!(parse_pasv("227 (1,2,3,4,x,6)").is_err());
        assert!(parse_epsv("229 no delimiter").is_err());
        assert!(parse_epsv("229 (|||abc|)").is_err());
    }

    #[test]
    fn pwd_quoted_path() {
        assert_eq!(
            parse_pwd("257 \"/pub/docs\" is current").unwrap(),
            "/pub/docs"
        );
        assert_eq!(parse_pwd("257 \"/a\"\"b\" created").unwrap(), "/a\"b");
        assert!(parse_pwd("257 no quotes").is_err());
    }

    #[test]
    fn unix_list_file_and_dir() {
        let file = parse_unix_list_line("-rw-r--r-- 1 root root 1234 Jan 01 12:34 hello.txt\r\n")
            .expect("文件行应可解析");
        assert_eq!(file.name, "hello.txt");
        assert_eq!(file.kind, FtpEntryType::File);
        assert_eq!(file.size, Some(1234));
        assert_eq!(file.modified.as_deref(), Some("Jan 01 12:34"));

        let dir = parse_unix_list_line("drwxr-xr-x 2 root root 4096 Dec 31  2024 my folder")
            .expect("目录行应可解析");
        assert_eq!(dir.name, "my folder");
        assert_eq!(dir.kind, FtpEntryType::Dir);
    }

    #[test]
    fn unix_list_symlink_and_noise() {
        let link = parse_unix_list_line("lrwxrwxrwx 1 root root 7 Jan 01 12:34 latest -> release")
            .expect("链接行应可解析");
        assert_eq!(link.kind, FtpEntryType::Symlink);
        assert_eq!(link.name, "latest");
        assert_eq!(link.link_target.as_deref(), Some("release"));

        assert!(parse_unix_list_line("total 4").is_none());
        assert!(parse_unix_list_line("").is_none());
        assert!(parse_unix_list_line("garbage").is_none());
    }

    #[test]
    fn dos_list_dir_and_file_with_ampm() {
        let dir = parse_dos_list_line("10-20-23  03:15PM       <DIR>          folder")
            .expect("IIS 目录行应可解析");
        assert_eq!(dir.name, "folder");
        assert_eq!(dir.kind, FtpEntryType::Dir);
        assert_eq!(dir.size, None);
        assert_eq!(dir.modified.as_deref(), Some("10-20-23 03:15PM"));

        let file = parse_dos_list_line("10-20-23  03:15PM                12345 file.txt")
            .expect("IIS 文件行应可解析");
        assert_eq!(file.name, "file.txt");
        assert_eq!(file.kind, FtpEntryType::File);
        assert_eq!(file.size, Some(12345));
    }

    #[test]
    fn dos_list_24h_and_spaced_name() {
        let entry = parse_dos_list_line("04-05-2024  09:07      512   my report final.txt\r\n")
            .expect("24 小时制 + 含空格文件名应可解析");
        assert_eq!(entry.name, "my report final.txt");
        assert_eq!(entry.kind, FtpEntryType::File);
        assert_eq!(entry.size, Some(512));
        assert_eq!(entry.modified.as_deref(), Some("04-05-2024 09:07"));
    }

    #[test]
    fn dos_list_rejects_noise() {
        assert!(parse_dos_list_line("").is_none());
        assert!(parse_dos_list_line("total 4").is_none());
        assert!(parse_dos_list_line("13-20-23  03:15PM  <DIR> bad").is_none());
        assert!(parse_dos_list_line("10-20-23  25:15PM  12 bad").is_none());
        assert!(parse_dos_list_line("10-20-23  03:15PM  notanumber file").is_none());
        assert!(parse_dos_list_line("10-20-23  03:15PM  <DIR>").is_none());
    }

    #[test]
    fn mlsd_file_dir_and_modify() {
        let file = parse_mlsd_line("type=file;size=123;modify=20231020131500; name.txt")
            .expect("MLSD 文件行应可解析");
        assert_eq!(file.name, "name.txt");
        assert_eq!(file.kind, FtpEntryType::File);
        assert_eq!(file.size, Some(123));
        assert_eq!(file.modified.as_deref(), Some("2023-10-20 13:15:00"));

        let dir = parse_mlsd_line("Type=dir; name").expect("MLSD 目录行应可解析");
        assert_eq!(dir.name, "name");
        assert_eq!(dir.kind, FtpEntryType::Dir);
        assert_eq!(dir.size, None);
    }

    #[test]
    fn mlsd_symlink_and_unique() {
        let link = parse_mlsd_line(
            "type=OS.unix=slink:/pub/target;UNIX.mode=120777;unique=abc123; latest",
        )
        .expect("MLSD 链接行应可解析");
        assert_eq!(link.name, "latest");
        assert_eq!(link.kind, FtpEntryType::Symlink);
        assert_eq!(link.link_target.as_deref(), Some("/pub/target"));

        let mode_link = parse_mlsd_line("type=file;UNIX.mode=120777; link-by-mode")
            .expect("UNIX.mode 判符号链接");
        assert_eq!(mode_link.kind, FtpEntryType::Symlink);
    }

    #[test]
    fn mlsd_spaced_name_and_noise() {
        let entry = parse_mlsd_line("type=file;size=9;modify=20240101000000; my report.txt\r\n")
            .expect("含空格文件名应可解析");
        assert_eq!(entry.name, "my report.txt");
        assert_eq!(entry.size, Some(9));
        assert!(parse_mlsd_line("").is_none());
        assert!(parse_mlsd_line("type=file;size=1").is_none()); // 无文件名
        assert!(parse_mlsd_line("total 4").is_none()); // 无 facts
    }
}
