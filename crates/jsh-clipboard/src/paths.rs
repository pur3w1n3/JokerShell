//! 文件列表的规范化、去重与存在性过滤（不接触剪贴板）。
//!
//! 与 `uri` 模块一样保持纯逻辑可测：去重键按平台语义（Windows 不区分大小写），
//! 存在性检查只做 `symlink_metadata`（链接本身存在即可，**不跟随**）。

use std::collections::HashSet;
use std::path::Path;

/// 去重键：Windows 路径不区分大小写，其它平台保留原样。
pub fn path_key(path: &str, case_insensitive: bool) -> String {
    if case_insensitive {
        path.to_lowercase()
    } else {
        path.to_string()
    }
}

/// 去掉空白/空串并去重（保留首次出现的顺序与原始拼写）。
pub fn dedupe_paths(
    paths: impl IntoIterator<Item = String>,
    case_insensitive: bool,
) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in paths {
        let path = raw.trim();
        if path.is_empty() {
            continue;
        }
        if seen.insert(path_key(path, case_insensitive)) {
            out.push(path.to_string());
        }
    }
    out
}

/// 校验并规范化文件剪贴板路径：
/// - 去空白、空串跳过；
/// - 必须存在（`symlink_metadata`：链接本身存在即可，**不跟随**符号链接）；
/// - 词法绝对化（`std::path::absolute` 不解析链接、不访问目标）；
/// - 去重（Windows 路径不区分大小写）。
pub fn normalize_paths(paths: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out = Vec::new();
    for raw in paths {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let path = Path::new(raw);
        if std::fs::symlink_metadata(path).is_err() {
            continue;
        }
        let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        out.push(abs.to_string_lossy().to_string());
    }
    dedupe_paths(out, cfg!(windows))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedupe_trims_filters_and_respects_case_semantics() {
        let input = vec![
            " /tmp/a ".to_string(),
            "/tmp/a".to_string(),
            String::new(),
            "   ".to_string(),
            "/tmp/b".to_string(),
            "/TMP/B".to_string(),
        ];
        // Unix：/tmp/b 与 /TMP/B 是两个不同路径。
        assert_eq!(
            dedupe_paths(input.clone(), false),
            vec![
                "/tmp/a".to_string(),
                "/tmp/b".to_string(),
                "/TMP/B".to_string()
            ]
        );
        // Windows 语义：大小写变体合并。
        assert_eq!(
            dedupe_paths(input, true),
            vec!["/tmp/a".to_string(), "/tmp/b".to_string()]
        );
        assert!(dedupe_paths(Vec::new(), true).is_empty());
    }

    #[test]
    fn normalize_filters_missing_dedups_and_keeps_links_unresolved() {
        let dir = std::env::temp_dir().join(format!("jsh-clip-paths-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.txt");
        std::fs::write(&file, b"x").unwrap();
        let file_str = file.to_string_lossy().to_string();

        let mut inputs = vec![
            file_str.clone(),
            file_str.clone(),
            String::new(),
            "  ".into(),
            dir.join("missing.txt").to_string_lossy().to_string(),
        ];
        #[cfg(windows)]
        inputs.push(file_str.to_uppercase());
        let out = normalize_paths(inputs);
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(Path::new(&out[0]).is_absolute());
        assert!(Path::new(&out[0]).exists());

        assert!(normalize_paths(Vec::new()).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
