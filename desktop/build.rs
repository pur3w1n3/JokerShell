use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=ui");
    println!("cargo:rerun-if-changed=../assets/mascot");
    println!("cargo:rerun-if-changed=../assets/icons/128x128@2x.png");
    println!("cargo:rerun-if-changed=../assets/icons/icon.ico");
    println!("cargo:rerun-if-env-changed=DEP_JSH_TERMINAL_VIEW_UI");
    println!("cargo:rerun-if-env-changed=DEP_SLINT_TERM_UI_UI");

    let terminal_view_ui = std::env::var_os("DEP_JSH_TERMINAL_VIEW_UI").unwrap_or_else(|| {
        panic!(
            "missing DEP_JSH_TERMINAL_VIEW_UI: add `jsh-terminal-view = {{ path = \"../crates/jsh-terminal-view\" }}` \
             as a direct dependency so cargo passes its `links = \"jsh_terminal_view\"` UI path"
        )
    });
    let slint_term_ui = std::env::var_os("DEP_SLINT_TERM_UI_UI").unwrap_or_else(|| {
        panic!(
            "missing DEP_SLINT_TERM_UI_UI: add `slint-term = \"=0.1.0-alpha.3\"` as a direct dependency \
             so cargo passes slint-term's `links = \"slint_term_ui\"` UI path"
        )
    });

    let cfg = slint_build::CompilerConfiguration::new().with_include_paths(vec![
        PathBuf::from(terminal_view_ui),
        PathBuf::from(slint_term_ui),
    ]);
    slint_build::compile_with_config("ui/app.slint", cfg).expect("failed to compile Slint UI");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_windows_icon_and_version();
    }
}

fn find_rc_exe() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("RC") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join("rc.exe");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    let arch = match std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("x86") => "x86",
        _ => "x64",
    };
    let mut roots = Vec::new();
    if let Ok(sdk) = std::env::var("WindowsSdkDir") {
        roots.push(PathBuf::from(sdk).join("bin"));
    }
    roots.push(PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin"));
    roots.push(PathBuf::from(r"C:\Program Files\Windows Kits\10\bin"));
    roots.push(PathBuf::from(r"D:\Windows Kits\10\bin"));
    for root in roots {
        if let Ok(entries) = std::fs::read_dir(&root) {
            let mut versions: Vec<PathBuf> = entries
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.is_dir())
                .collect();
            versions.sort();
            for ver in versions.into_iter().rev() {
                let cand = ver.join(arch).join("rc.exe");
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    None
}

fn embed_windows_icon_and_version() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let icon_path = manifest_dir
        .join("..")
        .join("assets")
        .join("icons")
        .join("icon.ico");
    if !icon_path.is_file() {
        println!("cargo:warning=icon.ico not found at {}", icon_path.display());
        return;
    }
    let Some(rc_exe) = find_rc_exe() else {
        println!("cargo:warning=rc.exe not found; skipping Windows icon/version resource");
        return;
    };
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let rc_file = out_dir.join("jokershell.rc");
    let res_file = out_dir.join("jokershell.res");
    let pkg_ver = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.4".into());
    let nums: Vec<u16> = pkg_ver
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .take(4)
        .map(|s| s.parse::<u16>().unwrap_or(0))
        .collect();
    let v0 = nums.first().copied().unwrap_or(0);
    let v1 = nums.get(1).copied().unwrap_or(0);
    let v2 = nums.get(2).copied().unwrap_or(4);
    let v3 = nums.get(3).copied().unwrap_or(0);
    let escaped_ico = icon_path.to_string_lossy().replace('\\', "\\\\");
    let rc_content = format!(
        "1 ICON \"{escaped_ico}\"\r\n\
         1 VERSIONINFO\r\n\
         FILEVERSION {v0},{v1},{v2},{v3}\r\n\
         PRODUCTVERSION {v0},{v1},{v2},{v3}\r\n\
         FILEOS 0x40004\r\n\
         FILETYPE 0x1\r\n\
         BEGIN\r\n\
           BLOCK \"StringFileInfo\"\r\n\
           BEGIN\r\n\
             BLOCK \"040904B0\"\r\n\
             BEGIN\r\n\
               VALUE \"CompanyName\", \"JokerShell\"\r\n\
               VALUE \"FileDescription\", \"JokerShell\"\r\n\
               VALUE \"FileVersion\", \"{pkg_ver}\"\r\n\
               VALUE \"InternalName\", \"JokerShell\"\r\n\
               VALUE \"OriginalFilename\", \"JokerShell.exe\"\r\n\
               VALUE \"ProductName\", \"JokerShell\"\r\n\
               VALUE \"ProductVersion\", \"{pkg_ver}\"\r\n\
             END\r\n\
           END\r\n\
           BLOCK \"VarFileInfo\"\r\n\
           BEGIN\r\n\
             VALUE \"Translation\", 0x0409, 1200\r\n\
           END\r\n\
         END\r\n"
    );
    std::fs::write(&rc_file, rc_content).expect("failed to write jokershell.rc");
    let status = std::process::Command::new(&rc_exe)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_file)
        .arg(&rc_file)
        .status()
        .expect("failed to run rc.exe");
    assert!(status.success(), "rc.exe failed to compile jokershell.rc");
    println!(
        "cargo:rustc-link-arg-bin=jokershell-desktop={}",
        res_file.display()
    );
}
