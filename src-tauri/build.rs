use std::process::Command;

fn main() {
    emit_build_id();
    tauri_build::build()
}

/// 构建标识 `<版本>+<git 短提交号>[-dirty]`，写进启动日志和托盘提示。
/// 排查"按了没反应"要先确认跑的是哪个包——已安装目录里常常还是旧构建。
fn emit_build_id() {
    let git = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let version = env!("CARGO_PKG_VERSION");
    // 没有 git（源码包、CI 浅克隆之外的环境）就退化为只有版本号
    let Some(hash) = git(&["rev-parse", "--short=7", "HEAD"]) else {
        println!("cargo:rustc-env=MRVC_BUILD_ID={version}+unknown");
        println!("cargo:rustc-env=MRVC_BUILD_DATE=unknown");
        return;
    };
    let dirty = git(&["status", "--porcelain", "--untracked-files=no"])
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    let date = git(&["log", "-1", "--format=%cd", "--date=short"]).unwrap_or_default();

    let dirty_flag = if dirty { "-dirty" } else { "" };
    println!("cargo:rustc-env=MRVC_BUILD_ID={version}+{hash}{dirty_flag}");
    println!("cargo:rustc-env=MRVC_BUILD_DATE={date}");

    // 提交、切分支、暂存改动都要重新生成（路径相对包根目录）
    for name in ["HEAD", "index"] {
        println!("cargo:rerun-if-changed=../.git/{name}");
    }
    if let Ok(head) = std::fs::read_to_string("../.git/HEAD") {
        if let Some(reference) = head.trim().strip_prefix("ref: ") {
            println!("cargo:rerun-if-changed=../.git/{reference}");
        }
    }
}
