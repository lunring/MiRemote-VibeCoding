//! 对齐 Python `XiaomiSpecialKeyHook`：抑制遥控器原生气
//!
//! 仅在「刚收到同键 HID direct / ATVV 信号」时吞掉 Windows 翻译的原 VK。

use crate::bridges::xiaomi::key_mapping::{
    direct_signal_recent, on_uncorrelated_f5_down, release_f5_for_downstream_hooks,
    should_suppress_voice_f5, voice_f5_cycle_active, EXTRA_INFO,
};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};
use std::time::Duration;

static RUNNING: AtomicBool = AtomicBool::new(false);
static HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);
static HID_TAP_READY: AtomicBool = AtomicBool::new(false);
static HOOK_ENABLED: AtomicBool = AtomicBool::new(true);

/// 遥控器正在注入 Alt 开头的组合键（如 Alt+Space, Alt+S），
/// 由 key_mapping 在 key_chord 注入前设置、注入后清除。
/// 钩子检测到此标志时，对带 EXTRA_INFO 的 Alt/Space 等系统键也进行特殊处理：
/// 吞掉原始的 WM_SYSKEYDOWN（防止系统菜单），改用 WM_KEYDOWN 放行。
static ALT_CHORD_ACTIVE: AtomicBool = AtomicBool::new(false);

/// 通知钩子：即将注入 Alt 组合键（key_mapping 在 SendInput 之前调用）
pub fn arm_alt_chord() {
    ALT_CHORD_ACTIVE.store(true, Ordering::Release);
}

/// 通知钩子：Alt 组合键注入完毕（key_mapping 在 SendInput 之后调用）
pub fn disarm_alt_chord() {
    ALT_CHORD_ACTIVE.store(false, Ordering::Release);
}

fn alt_chord_active() -> bool {
    ALT_CHORD_ACTIVE.load(Ordering::Acquire)
}

#[cfg(target_os = "windows")]
static HOOK_PTR: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

/// HID Tap 已验证 IO（可捕获返回/音量）后置 true
pub fn set_hid_tap_ready(ready: bool) {
    HID_TAP_READY.store(ready, Ordering::Release);
    log::info!("XIAOMI SPECIAL KEY hid_tap_ready={ready}");
}

pub fn hid_tap_ready() -> bool {
    HID_TAP_READY.load(Ordering::Acquire)
}

pub fn set_hook_enabled(enabled: bool) {
    HOOK_ENABLED.store(enabled, Ordering::Release);
}

/// 诊断/录入：钩子线程是否在跑
pub fn is_hook_running() -> bool {
    RUNNING.load(Ordering::Acquire)
}

/// LL 钩子是否已 SetWindowsHookEx 成功（比 RUNNING 更准）
pub fn is_hook_armed() -> bool {
    #[cfg(target_os = "windows")]
    {
        !HOOK_PTR.load(Ordering::Acquire).is_null()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// 录入开始时确保常驻 LL 钩子在跑（即使配置曾关掉抑制钩子）
pub fn ensure_hook_for_capture() {
    HOOK_ENABLED.store(true, Ordering::Release);
    start_special_key_hook();
}

pub fn start_special_key_hook() {
    if !HOOK_ENABLED.load(Ordering::Acquire) {
        log::info!("XIAOMI SPECIAL KEY hook disabled by config");
        return;
    }
    if RUNNING.swap(true, Ordering::AcqRel) {
        return;
    }
    std::thread::Builder::new()
        .name("xiaomi-special-keys".into())
        .spawn(|| {
            #[cfg(target_os = "windows")]
            hook_loop();
            RUNNING.store(false, Ordering::Release);
            HOOK_THREAD_ID.store(0, Ordering::Release);
        })
        .ok();
    log::info!("XIAOMI SPECIAL KEY hook starting");
}

pub fn stop_special_key_hook() {
    HID_TAP_READY.store(false, Ordering::Release);
    if !RUNNING.swap(false, Ordering::AcqRel) {
        return;
    }
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};
        let tid = HOOK_THREAD_ID.load(Ordering::Acquire);
        if tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, None, None);
            }
        }
    }
    log::info!("XIAOMI SPECIAL KEY hook stop requested");
}

#[cfg(target_os = "windows")]
fn load_hook() -> windows::Win32::UI::WindowsAndMessaging::HHOOK {
    use windows::Win32::UI::WindowsAndMessaging::HHOOK;
    HHOOK(HOOK_PTR.load(Ordering::Acquire))
}

#[cfg(target_os = "windows")]
fn store_hook(h: windows::Win32::UI::WindowsAndMessaging::HHOOK) {
    HOOK_PTR.store(h.0, Ordering::Release);
}

/// 判断 vk 是否属于 Alt 按下时会被 Windows 系统拦截的组合键成员。
/// 包括 Alt 本身 + Space / F4 / Tab / Esc / 字母键等可能被全局热键占用的键。
#[cfg(target_os = "windows")]
fn is_alt_system_key(vk: u32) -> bool {
    // Alt 修饰键本身
    matches!(
        vk,
        0x12 | 0xA4 | 0xA5 | // VK_MENU, VK_LMENU, VK_RMENU
        0x20 | // VK_SPACE → Alt+Space 系统菜单
        0x73 | // VK_F4   → Alt+F4 关闭窗口
        0x09 | // VK_TAB  → Alt+Tab 任务切换
        0x1B    // VK_ESCAPE → Alt+Esc 切换窗口
    ) || (0x41u32..=0x5A).contains(&vk) // A-Z 可能被注册为全局热键
       || (0x30u32..=0x39).contains(&vk) // 0-9 可能被注册为全局热键
}

#[cfg(target_os = "windows")]
fn hook_loop() {
    use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, GetMessageW, SetWindowsHookExW, TranslateMessage,
        UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT, MSG, WH_KEYBOARD_LL,
    };

    unsafe extern "system" fn proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        let hook = load_hook();
        if code >= 0 {
            let info = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            let flags = info.flags.0;
            let vk = info.vkCode;
            let msg = wparam.0 as u32;
            let injected = info.dwExtraInfo == EXTRA_INFO || (flags & 0x10) != 0;
            // 诊断:输入法认出语音快捷键后会回注唤醒键（非本进程注入）。
            // 记下到达时间,语音点据此判断输入法到底认没认出这次组合键。
            if injected && info.dwExtraInfo != EXTRA_INFO {
                crate::bridges::xiaomi::key_mapping::note_foreign_injected_key(vk);
            }

            // 快捷键录入：最优先吞掉全部物理键（含 WM_SYSKEY* / Alt+Space / Win 热键）
            // 必须在 CallNextHookEx 之前；第二套短生命周期钩子不可靠（易被超时静默卸掉）
            if crate::bridges::shared::shortcut_capture::try_swallow_capture_key(vk, msg, injected)
            {
                return LRESULT(1);
            }

            // Alt 和弦注入中：即使是注入键（带 EXTRA_INFO），
            // 也不能直接放行 Alt/Space 等系统键 —— 否则会触发系统菜单。
            // 这里走抑制路径，让调用方（key_mapping）通过 WM_KEYDOWN 路径
            // 单独投递按键，避免 WM_SYSKEYDOWN。
            if alt_chord_active()
                && injected
                && is_alt_system_key(vk)
            {
                log::info!("XIAOMI SPECIAL KEY alt_chord suppressed vk=0x{vk:02X}");
                return LRESULT(1);
            }

            if injected {
                return CallNextHookEx(hook, code, wparam, lparam);
            }

            let scan = info.scanCode;
            let down = msg == 0x0100 || msg == 0x0104;
            let up = msg == 0x0101 || msg == 0x0105;
            // 对齐 Python：音量键与其它键一致，只在 recent 信号窗口内抑制。
            // Gadget 的擦除拦不住遥控器原生音量（内核先拷走了报告），原生音量
            // 每按都会到达这里，这个相关窗口就是唯一的拦截；窗口外一律透传，
            // 否则实体键盘的音量键会被吞。原生事件若抢在 hub 标记之前到达，
            // 会与注入叠成双格（2026-12-09 实测原生 F5 相对 hub 处理同一报告
            // 为 -1~+6ms，多数情况下窗口能覆盖；音量双格尚未复现）。
            let suppress = match vk {
                0xAF if should_suppress_volume_native(
                    0xAF,
                    direct_signal_recent("volume_up", Duration::from_millis(200)),
                ) => Some("volume_up"),
                0xAE if should_suppress_volume_native(
                    0xAE,
                    direct_signal_recent("volume_down", Duration::from_millis(200)),
                ) => Some("volume_down"),
                0xAD if should_suppress_volume_native(
                    0xAD,
                    direct_signal_recent("volume_mute", Duration::from_millis(200))
                        || direct_signal_recent("mute", Duration::from_millis(200)),
                ) => Some("volume_mute"),
                0xA6 if direct_signal_recent("back", Duration::from_millis(250)) => Some("back"),
                0x24 | 0xAC
                    if direct_signal_recent("home", Duration::from_millis(250)) =>
                {
                    Some("home")
                }
                0x5D if direct_signal_recent("menu", Duration::from_millis(250)) => Some("menu"),
                0x0D if direct_signal_recent("ok", Duration::from_millis(200)) => Some("ok"),
                0x25 if direct_signal_recent("left", Duration::from_millis(200))
                    || direct_signal_recent("dpad_left", Duration::from_millis(200)) =>
                {
                    Some("left")
                }
                0x27 if direct_signal_recent("right", Duration::from_millis(200))
                    || direct_signal_recent("dpad_right", Duration::from_millis(200)) =>
                {
                    Some("right")
                }
                0x26 if direct_signal_recent("up", Duration::from_millis(200))
                    || direct_signal_recent("dpad_up", Duration::from_millis(200)) =>
                {
                    Some("up")
                }
                0x28 if direct_signal_recent("down", Duration::from_millis(200))
                    || direct_signal_recent("dpad_down", Duration::from_millis(200)) =>
                {
                    Some("down")
                }
                // TV: OEM_3 + scan 0x29
                0xC0 if scan == 0x29 && direct_signal_recent("tv", Duration::from_millis(250)) => {
                    Some("tv")
                }
                // Power: Sleep / 0xFF / scan 0x5E
                0x5F | 0xFF if direct_signal_recent("power", Duration::from_millis(250)) => {
                    Some("power")
                }
                _ if scan == 0x5E && direct_signal_recent("power", Duration::from_millis(250)) => {
                    Some("power")
                }
                0x74 if !injected && (down || up) => {
                    // 走到这里说明遥控器 Mic 的原生 F5 已越过 HID Tap 到达键盘钩子层。
                    // 周期内的系统连发不再逐条记录。
                    let first_down = down && !voice_f5_cycle_active();
                    if should_suppress_voice_f5(down, up) {
                        if first_down {
                            log::info!(
                                "XIAOMI VOICE TRACE native F5 DOWN reached keyboard hook; swallowed"
                            );
                        }
                        // 比本钩子晚安装的钩子（如输入法）已经先看到了这次按下。
                        // 立即补一个 F5 抬起,避免它把 F5 记成按住——微信输入法只要
                        // 认为 F5 还按着就不认 Ctrl+Win。
                        if down {
                            release_f5_for_downstream_hooks();
                            // 按住模式按下快捷键前要等这一刻：F5↓ 落在单独的修饰键后面
                            // 会被输入法当成组合键（Ctrl+F5），不当成按住说话
                            crate::bridges::xiaomi::key_mapping::note_native_f5_down();
                        }
                        crate::bridges::xiaomi::key_mapping::on_firmware_voice_key(down);
                        Some("voice_f5")
                    } else {
                        if down {
                            on_uncorrelated_f5_down();
                        }
                        None
                    }
                }
                _ => None,
            };

            if let Some(name) = suppress {
                if down || up {
                    log::info!("XIAOMI SPECIAL KEY {name} original_suppressed vk=0x{vk:02X}");
                    return LRESULT(1);
                }
            }
        }
        CallNextHookEx(hook, code, wparam, lparam)
    }

    unsafe {
        HOOK_THREAD_ID.store(GetCurrentThreadId(), Ordering::Release);
        let hook = match SetWindowsHookExW(WH_KEYBOARD_LL, Some(proc), None, 0) {
            Ok(h) => h,
            Err(e) => {
                log::error!("SetWindowsHookExW failed: {e}");
                return;
            }
        };
        store_hook(hook);
        log::info!(
            "XIAOMI SPECIAL KEYS READY mapping=configurable \
             repeat=back,volume,direction suppress_original=device-correlated"
        );
        let mut msg = MSG::default();
        while RUNNING.load(Ordering::Acquire) {
            let ret = GetMessageW(&mut msg, None, 0, 0);
            if ret.0 == -1 || ret.0 == 0 {
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        // 先清空再 Unhook，避免卸载窗口期回调读到悬空句柄语义
        let hook = load_hook();
        store_hook(HHOOK(std::ptr::null_mut()));
        if !hook.is_invalid() {
            let _ = UnhookWindowsHookEx(hook);
        }
    }
}

/// 音量键原生事件是否应被吞掉（避免与 SendInput 注入叠成系统双格）。
///
/// 仅当 200ms 相关窗口内遥控器刚按下过该音量键时吞掉。
/// Gadget 在 WUDFHost 层的擦除并不生效（内核先拷走了报告），到达 Windows 的
/// 原生音量既可能来自遥控器也可能来自实体键盘，只能靠相关窗口区分；按
/// `tap_ready` 无条件吞会系统级失效用户的物理音量键，因此不作为抑制条件。
///
/// ```
/// use remote_bridge_hub_lib::bridges::xiaomi::special_keys::should_suppress_volume_native;
///
/// // 200ms 窗口内遥控器刚触发过：吞掉可能漏网的原生气，防双格
/// assert!(should_suppress_volume_native(0xAF, true));
/// assert!(should_suppress_volume_native(0xAE, true));
/// assert!(should_suppress_volume_native(0xAD, true));
/// // 无近期信号：透传（实体键盘音量键必须可用）
/// assert!(!should_suppress_volume_native(0xAF, false));
/// // 非音量键不受影响
/// assert!(!should_suppress_volume_native(0x26, true));
/// assert!(!should_suppress_volume_native(0x0D, false));
/// ```
pub fn should_suppress_volume_native(vk: u16, recent_signal: bool) -> bool {
    let is_volume = matches!(vk, 0xAF | 0xAE | 0xAD); // VK_VOLUME_UP / VK_VOLUME_DOWN / VK_VOLUME_MUTE
    is_volume && recent_signal
}

#[cfg(test)]
mod tests {
    use super::should_suppress_volume_native;

    #[test]
    fn volume_suppressed_on_recent_signal() {
        // 200ms 窗口内有遥控器信号：吞掉漏网原生气，防止与注入叠加成双格
        assert!(should_suppress_volume_native(0xAF, true));
        assert!(should_suppress_volume_native(0xAE, true));
        assert!(should_suppress_volume_native(0xAD, true));
    }

    #[test]
    fn volume_passthrough_without_recent_signal() {
        // 无近期信号必须透传：Gadget 的擦除并不生效，此时到达的原生音量无法
        // 区分是实体键盘还是时序上漏网的遥控器，吞掉会导致用户音量键失效
        assert!(!should_suppress_volume_native(0xAF, false));
        assert!(!should_suppress_volume_native(0xAE, false));
        assert!(!should_suppress_volume_native(0xAD, false));
    }

    #[test]
    fn non_volume_keys_never_affected() {
        // 方向键 0x26/0x28、OK 0x0D、返回 0xA6 不受音量判定影响
        assert!(!should_suppress_volume_native(0x26, true));
        assert!(!should_suppress_volume_native(0x28, true));
        assert!(!should_suppress_volume_native(0x0D, false));
        assert!(!should_suppress_volume_native(0xA6, true));
    }
}
