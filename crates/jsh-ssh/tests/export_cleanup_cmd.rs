//! 导出自动清理命令(供真实容器实弹验证用,默认忽略)。
//! 用 `--nocapture` 打印,拿到与生产完全一致的命令字符串。

use jsh_ssh::server_mod::{audit_status_command, auto_cleanup_command, cleanup_capability_command};

#[test]
fn print_status_command() {
    println!("===AUDIT-STATUS===");
    println!("{}", audit_status_command());
}

#[test]
fn print_cleanup_commands() {
    println!("===CAPABILITY===");
    println!("{}", cleanup_capability_command());
    println!("===CLEANUP-ELEVATED===");
    println!("{}", auto_cleanup_command(true));
}
