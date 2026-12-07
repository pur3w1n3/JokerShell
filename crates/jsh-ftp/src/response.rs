//! FTP 控制连接响应码解析（RFC 959 §4.2）。

/// 一条（可能多行的）FTP 回复。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FtpResponse {
    /// 三位状态码，如 `220`、`530`。
    pub code: u16,
    /// 首行状态文本（已去掉状态码与分隔符）。
    pub text: String,
    /// 多行回复的每一行文本；单行回复只含一项。
    pub lines: Vec<String>,
}

impl FtpResponse {
    /// 1xx：肯定性预备回复，后面还有后续回复。
    pub fn is_preliminary(&self) -> bool {
        (100..200).contains(&self.code)
    }

    /// 2xx：命令成功。
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.code)
    }

    /// 4xx/5xx：暂时性/永久性否定回复。
    pub fn is_negative(&self) -> bool {
        self.code >= 400
    }
}

/// 解析单行 FTP 回复：`NNN<sep>text`。
///
/// `sep` 为 `' '` 表示回复结束，`'-'` 表示多行回复继续。
/// 非 ASCII 的分隔符视为非法。
pub fn parse_ftp_line(line: &str) -> Option<(u16, char, &str)> {
    let bytes = line.as_bytes();
    if bytes.len() < 4 || !bytes[0..3].iter().all(u8::is_ascii_digit) || !bytes[3].is_ascii() {
        return None;
    }
    let code: u16 = std::str::from_utf8(&bytes[0..3]).ok()?.parse().ok()?;
    let sep = bytes[3] as char;
    let text = line[4..].trim();
    Some((code, sep, text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_single_line_success() {
        let resp = FtpResponse {
            code: 220,
            text: "Welcome".into(),
            lines: vec!["Welcome".into()],
        };
        assert!(resp.is_success());
        assert!(!resp.is_negative());
        assert_eq!(
            parse_ftp_line("220 Welcome\r\n"),
            Some((220, ' ', "Welcome"))
        );
    }

    #[test]
    fn parse_multiline_response() {
        let first = parse_ftp_line("211-Features").expect("首行应可解析");
        let last = parse_ftp_line("211 END").expect("末行应可解析");
        assert_eq!(first, (211, '-', "Features"));
        assert_eq!(last, (211, ' ', "END"));
        // 多行中每一行的 code 必须一致（由 read_response 校验）。
        assert_eq!(first.0, last.0);
    }

    #[test]
    fn parse_negative_and_preliminary() {
        let (code, _, text) = parse_ftp_line("530 Login incorrect.").expect("应可解析");
        let resp = FtpResponse {
            code,
            text: text.into(),
            lines: vec![text.into()],
        };
        assert!(resp.is_negative());
        assert_eq!(resp.code, 530);

        let (code, _, _) = parse_ftp_line("150 Opening data connection").expect("应可解析");
        let resp = FtpResponse {
            code,
            text: String::new(),
            lines: Vec::new(),
        };
        assert!(resp.is_preliminary());
    }

    #[test]
    fn reject_malformed_lines() {
        assert_eq!(parse_ftp_line("22 ok"), None);
        assert_eq!(parse_ftp_line("xx ok"), None);
        assert_eq!(parse_ftp_line("220"), None);
    }
}
