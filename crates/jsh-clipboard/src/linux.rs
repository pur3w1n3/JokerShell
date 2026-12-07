//! Linux：按 `WAYLAND_DISPLAY` / `DISPLAY` 选择 Wayland 或 X11。
//!
//! 文件统一使用 `text/uri-list`。自动选择时，如果首选后端不可用（例如 GNOME
//! Wayland 不提供 data-control 协议）且另一个显示环境存在，会回退一次并把两个
//! 错误都写进最终提示。`JSH_CLIPBOARD_BACKEND=x11|wayland` 可强制指定且不回退。

mod wayland;
mod x11;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backend {
    Wayland,
    X11,
}

impl Backend {
    fn name(self) -> &'static str {
        match self {
            Backend::Wayland => "Wayland",
            Backend::X11 => "X11",
        }
    }

    fn env_var(self) -> &'static str {
        match self {
            Backend::Wayland => "WAYLAND_DISPLAY",
            Backend::X11 => "DISPLAY",
        }
    }
}

fn has_env(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| !value.is_empty())
}

fn no_display_error() -> String {
    "没有可用的显示服务器：Wayland 需要 WAYLAND_DISPLAY，X11 需要 DISPLAY".to_string()
}

/// 首选后端与是否允许回退（`JSH_CLIPBOARD_BACKEND` 强制指定时不回退）。
fn preferred() -> Result<(Backend, bool), String> {
    match std::env::var("JSH_CLIPBOARD_BACKEND").ok().as_deref() {
        Some("wayland") => Ok((Backend::Wayland, false)),
        Some("x11") => Ok((Backend::X11, false)),
        Some(other) if !other.is_empty() => Err(format!(
            "未知的 JSH_CLIPBOARD_BACKEND={other}（可选 x11 / wayland，留空表示自动）"
        )),
        _ if has_env("WAYLAND_DISPLAY") => Ok((Backend::Wayland, true)),
        _ if has_env("DISPLAY") => Ok((Backend::X11, true)),
        _ => Err(no_display_error()),
    }
}

/// 在首选后端上执行；自动模式下若另一个显示环境存在则回退一次。
fn dispatch<T>(op: impl Fn(Backend) -> Result<T, String>) -> Result<T, String> {
    let (primary, allow_fallback) = preferred()?;
    match op(primary) {
        Ok(value) => Ok(value),
        Err(primary_error) if allow_fallback => {
            let fallback = match primary {
                Backend::Wayland => Backend::X11,
                Backend::X11 => Backend::Wayland,
            };
            if !has_env(fallback.env_var()) {
                return Err(format!(
                    "{} 剪贴板不可用（{}）：{}",
                    primary.name(),
                    primary.env_var(),
                    primary_error
                ));
            }
            match op(fallback) {
                Ok(value) => Ok(value),
                Err(fallback_error) => Err(format!(
                    "剪贴板不可用（{} 失败：{}；回退 {} 也失败：{}）",
                    primary.name(),
                    primary_error,
                    fallback.name(),
                    fallback_error
                )),
            }
        }
        Err(error) => Err(error),
    }
}

pub fn read_files() -> Result<Vec<String>, String> {
    dispatch(|backend| match backend {
        Backend::Wayland => wayland::read_files(),
        Backend::X11 => x11::read_files(),
    })
}

pub fn write_files(paths: &[String]) -> Result<usize, String> {
    dispatch(|backend| match backend {
        Backend::Wayland => wayland::write_files(paths),
        Backend::X11 => x11::write_files(paths),
    })
}

pub fn read_text() -> Result<Option<String>, String> {
    dispatch(|backend| match backend {
        Backend::Wayland => wayland::read_text(),
        Backend::X11 => x11::read_text(),
    })
}

pub fn write_text(text: &str) -> Result<(), String> {
    dispatch(|backend| match backend {
        Backend::Wayland => wayland::write_text(text),
        Backend::X11 => x11::write_text(text),
    })
}
