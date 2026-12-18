//! 隐藏子进程的控制台窗口（Windows）。
//!
//! 主程序是 GUI 子系统（`#![windows_subsystem = "windows"]`），自身没有控制台；
//! 直接 spawn `icacls` / `netstat` / `powershell` / `cmd` 这类控制台程序时，
//! Windows 会为每个子进程新开一个控制台窗口（表现为屏幕快速闪黑框）。
//! 统一在 spawn 前调用 [`hide`] 加上 `CREATE_NO_WINDOW`。

use std::process::Command;

/// 让该命令不创建控制台窗口（非 Windows 平台为空操作）。
pub fn hide(cmd: &mut Command) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = cmd;
    }
}
