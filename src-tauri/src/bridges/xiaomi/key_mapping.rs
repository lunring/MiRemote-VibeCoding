//! 对齐 Python `handle_direct_hid_report` / `VoiceShortcut` / `_perform_button_action`
//!
//! 遥控器按键 → 读取 xiaomi.json 的 button_bindings / voice_hotkey → 虚拟 HID 优先、SendInput 回退

use crate::bridges::xiaomi::connect;
use crate::bridges::xiaomi::key_log::{button_label, emit_key_phase};
use crate::bridges::xiaomi::tv_gate;
use crate::config::manager::{ConfigManager, DeviceConfig, KeyAction};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};

/// 与 Python `EXTRA_INFO = 0x584D4952` ('XMIR') 一致，供 LL hook 放行虚拟键
pub const EXTRA_INFO: usize = 0x584D_4952;

/// 遥控器 Mic 固件同时暴露的原生键；记事本 F5=插入日期
const VK_F5: u16 = 0x74;
/// 微信输入法在钩子层认出语音快捷键后回注的唤醒键
const VK_NONAME: u32 = 0xFC;

static DIRECT_MARKS: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);
static REPEAT_GEN: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);
static ACTION_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VoiceInjectBackend {
    VirtualHid,
    SendInput,
}

impl VoiceInjectBackend {
    fn label(self) -> &'static str {
        match self {
            Self::VirtualHid => "winuhid",
            Self::SendInput => "sendinput",
        }
    }
}

/// 一次按住会话必须用同一后端按下和释放，并保留按下时的键值，
/// 避免用户在按住期间改配置后产生粘键。
struct VoiceHeldState {
    backend: VoiceInjectBackend,
    vks: Vec<u16>,
}

static VOICE_HELD: Mutex<Option<VoiceHeldState>> = Mutex::new(None);

/// 语音键在 Windows 上常被译成 F5；记事本 F5=插入日期。
/// 短窗 `direct_signal_recent` 盖不住 typematic，故额外 sticky 抑制直到 F5 抬起或截止。
static VOICE_NATIVE_SUPPRESS: AtomicBool = AtomicBool::new(false);
static VOICE_NATIVE_DEADLINE: Mutex<Option<Instant>> = Mutex::new(None);
/// 语音键原生 F5 一个按压周期的处置。按下怎么处理，之后的连发和抬起就怎么处理：
/// 按下已放行却把抬起吞掉，系统键态会卡在 F5 按下（对齐 Python `voice_f5_down_suppressed`）。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum VoiceF5Cycle {
    #[default]
    Idle,
    /// 本轮按下已放行（实体键盘，或关联不上语音键的 F5）
    Passed,
    /// 本轮按下已吞掉
    Suppressed,
}

impl VoiceF5Cycle {
    /// 处置一次 F5 按下（含系统连发）。`correlated` 只在周期开始时求值。
    fn on_down(self, correlated: impl FnOnce() -> bool) -> (Self, bool) {
        match self {
            Self::Idle => {
                if correlated() {
                    (Self::Suppressed, true)
                } else {
                    (Self::Passed, false)
                }
            }
            Self::Passed => (Self::Passed, false),
            Self::Suppressed => (Self::Suppressed, true),
        }
    }

    /// 处置一次 F5 抬起并结束周期，返回是否吞掉。
    fn on_up(self) -> bool {
        self == Self::Suppressed
    }
}

/// 系统连发约 30Hz；两次 F5 事件间隔超过它即视为新的一轮按压，
/// 抬起丢失时据此复位，避免把用户之后按的 F5 当成连发吞掉。
const VOICE_F5_CYCLE_GAP: Duration = Duration::from_millis(250);

static VOICE_F5_STATE: Mutex<(VoiceF5Cycle, Option<Instant>)> =
    Mutex::new((VoiceF5Cycle::Idle, None));

/// 输入法在低级钩子里认出语音快捷键后回注的唤醒键（微信输入法为 VK_NONAME）的到达时间。
/// 仅作诊断：点按后有没有出现，用来区分「输入法没认出组合键」与「认出了但会话没起来」。
static IME_WAKEUP_AT: Mutex<Option<Instant>> = Mutex::new(None);

static INPUT_SESSION_ACTIVE: AtomicBool = AtomicBool::new(false);
static FIRMWARE_VOICE_HELD: AtomicBool = AtomicBool::new(false);
static VOICE_HOOK_APP: Mutex<Option<AppHandle>> = Mutex::new(None);

/// 输入会话（含仅电量）运行中：供 F5 固件泄漏抑制
pub fn set_input_session_active(active: bool) {
    INPUT_SESSION_ACTIVE.store(active, Ordering::Release);
    if active {
        // 新连接会话：允许再发一次 ATVV 失败 F5 提示
        reset_atvv_f5_toast_throttle();
    } else {
        // 连接中断可能收不到最后一个 MIC OFF；主动释放，避免 Ctrl/Win 粘住。
        release_voice_shortcut();
        FIRMWARE_VOICE_HELD.store(false, Ordering::Release);
    }
}

pub fn input_session_active() -> bool {
    INPUT_SESSION_ACTIVE.load(Ordering::Acquire)
}

/// 供 F5 固件回退路径发 UI 事件（ATVV 未订阅时语音键仍走 Windows F5）
pub fn bind_voice_hook_app(app: AppHandle) {
    *VOICE_HOOK_APP.lock() = Some(app);
}

/// ATVV 不可用时，由 special_keys 在吞掉固件 F5 后调用，补齐按键映射区的按下/抬起提示
pub fn on_firmware_voice_key(pressed: bool) {
    if connect::atvv_subscribed() {
        return;
    }
    let Some(app) = VOICE_HOOK_APP.lock().clone() else {
        return;
    };
    if pressed {
        if FIRMWARE_VOICE_HELD.swap(true, Ordering::SeqCst) {
            return;
        }
        mark_direct_signal("voice");
        mark_direct_signal("mic");
        emit_key_phase(&app, "mic", button_label("mic"), true);
        handle_voice(&app, true);
        log::debug!("XIAOMI VOICE UI down (firmware F5 fallback)");
    } else {
        if !FIRMWARE_VOICE_HELD.swap(false, Ordering::SeqCst) {
            return;
        }
        mark_direct_signal("voice");
        mark_direct_signal("mic");
        emit_key_phase(&app, "mic", button_label("mic"), false);
        handle_voice(&app, false);
        log::debug!("XIAOMI VOICE UI up (firmware F5 fallback)");
    }
}

/// 与 special_keys F5 抑制策略对齐（测试/文档）
pub const VOICE_F5_SUPPRESS_DEADLINE_MS: u64 = 3_000;

pub fn arm_voice_native_suppress() {
    VOICE_NATIVE_SUPPRESS.store(true, Ordering::Release);
    *VOICE_NATIVE_DEADLINE.lock() =
        Some(Instant::now() + Duration::from_millis(VOICE_F5_SUPPRESS_DEADLINE_MS));
}

pub fn disarm_voice_native_suppress() {
    VOICE_NATIVE_SUPPRESS.store(false, Ordering::Release);
    *VOICE_NATIVE_DEADLINE.lock() = None;
}

pub fn voice_native_suppress_active() -> bool {
    if !VOICE_NATIVE_SUPPRESS.load(Ordering::Acquire) {
        return false;
    }
    let mut g = VOICE_NATIVE_DEADLINE.lock();
    match *g {
        Some(deadline) if Instant::now() <= deadline => true,
        _ => {
            VOICE_NATIVE_SUPPRESS.store(false, Ordering::Release);
            *g = None;
            false
        }
    }
}

fn marks() -> parking_lot::MutexGuard<'static, Option<HashMap<String, Instant>>> {
    let mut g = DIRECT_MARKS.lock();
    if g.is_none() {
        *g = Some(HashMap::new());
    }
    g
}

fn repeats() -> parking_lot::MutexGuard<'static, Option<HashMap<String, u64>>> {
    let mut g = REPEAT_GEN.lock();
    if g.is_none() {
        *g = Some(HashMap::new());
    }
    g
}

/// HID DIRECT 刚触发某键：供 special hook 抑制 Windows 原键
pub fn mark_direct_signal(name: &str) {
    marks().as_mut().unwrap().insert(name.to_string(), Instant::now());
    // 别名同步标记，便于 LL hook 用 Python 键名匹配
    for alt in binding_aliases(name) {
        if *alt != name {
            marks()
                .as_mut()
                .unwrap()
                .insert((*alt).to_string(), Instant::now());
        }
    }
    // 语音键原生多为 F5：提前 sticky 抑制，避免 120ms 后 typematic 漏进记事本
    if name == "mic" || name == "voice" || binding_aliases(name).iter().any(|a| *a == "mic") {
        arm_voice_native_suppress();
    }
}

pub fn direct_signal_recent(name: &str, window: Duration) -> bool {
    let g = marks();
    let Some(m) = g.as_ref() else {
        return false;
    };
    if m.get(name).map(|t| t.elapsed() <= window).unwrap_or(false) {
        return true;
    }
    for alt in binding_aliases(name) {
        if m.get(*alt).map(|t| t.elapsed() <= window).unwrap_or(false) {
            return true;
        }
    }
    false
}

/// 对齐 Python `_wait_for_direct_signal`：F5 可能比 ATVV 0x04 先到
fn wait_for_direct_signal(name: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if direct_signal_recent(name, Duration::from_millis(400)) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    direct_signal_recent(name, Duration::from_millis(400))
}

/// 对齐 Python `_should_suppress_voice_f5`：关联固件 F5 与语音键，避免记事本刷日期时间。
/// 只在一个按压周期的首次按下时做关联判定；连发与抬起沿用该结论。
pub fn should_suppress_voice_f5(down: bool, up: bool) -> bool {
    if !down && !up {
        return false;
    }
    let mut state = VOICE_F5_STATE.lock();
    // 抬起一律按本周期结论处理；只有新的按下才可能在间隔过大时开启新周期
    if down && state.1.map(|t| t.elapsed() > VOICE_F5_CYCLE_GAP).unwrap_or(false) {
        state.0 = VoiceF5Cycle::Idle;
    }
    state.1 = Some(Instant::now());
    if up {
        let suppress = state.0.on_up();
        state.0 = VoiceF5Cycle::Idle;
        return suppress;
    }
    let (cycle, suppress) = state.0.on_down(|| {
        if !input_session_active() {
            return false;
        }
        if voice_native_suppress_active()
            || direct_signal_recent("voice", Duration::from_millis(300))
            || direct_signal_recent("mic", Duration::from_millis(300))
        {
            return true;
        }
        if wait_for_direct_signal("mic", Duration::from_millis(80)) {
            arm_voice_native_suppress();
            return true;
        }
        // Policy B：关联不上则放行（键盘 F5 可用）。ATVV 挂掉时由 toast 提示，不再会话级全吞。
        false
    });
    state.0 = cycle;
    suppress
}

/// 本轮 F5 按压周期是否已在进行中（之后的按下均为系统连发）
pub fn voice_f5_cycle_active() -> bool {
    VOICE_F5_STATE.lock().0 != VoiceF5Cycle::Idle
}

/// 吞掉原生 F5 按下后立即补一个 F5 抬起。
/// 比本进程钩子更晚安装的钩子（如输入法）已经先看到了那次按下，不补抬起的话
/// 它们会把 F5 记成一直按着，直到遥控器松开。
pub fn release_f5_for_downstream_hooks() {
    key_chord(&[VK_F5], true);
}

/// 由特殊键钩子上报：观察到非本进程注入的按键
pub fn note_foreign_injected_key(vk: u32) {
    if vk == VK_NONAME as u32 {
        *IME_WAKEUP_AT.lock() = Some(Instant::now());
    }
}

/// 点按前清空唤醒键记录
fn begin_ime_wakeup_watch() {
    *IME_WAKEUP_AT.lock() = None;
}

/// `since` 之后是否观察到输入法回注的唤醒键。`hook_running=false` 表示无从观察。
fn ime_wakeup_key_seen(since: Instant, hook_running: bool) -> &'static str {
    if !hook_running {
        return "unobserved";
    }
    if IME_WAKEUP_AT
        .lock()
        .is_some_and(|t| t >= since)
    {
        "seen"
    } else {
        "none"
    }
}

static ATVV_F5_TOAST_LAST: Mutex<Option<Instant>> = Mutex::new(None);
const ATVV_F5_TOAST_GAP: Duration = Duration::from_secs(60);

fn reset_atvv_f5_toast_throttle() {
    *ATVV_F5_TOAST_LAST.lock() = None;
}

/// N1：会话中且 ATVV 未订阅时，未关联的 F5（多为遥控语音键固件泄漏）→ 系统通知
pub fn on_uncorrelated_f5_down() {
    if !input_session_active() || connect::atvv_subscribed() {
        return;
    }
    {
        let mut last = ATVV_F5_TOAST_LAST.lock();
        if let Some(t) = *last {
            if t.elapsed() < ATVV_F5_TOAST_GAP {
                return;
            }
        }
        *last = Some(Instant::now());
    }
    let Some(app) = VOICE_HOOK_APP.lock().clone() else {
        return;
    };
    use tauri_plugin_notification::NotificationExt;
    log::info!("XIAOMI VOICE F5 toast (atvv down; not suppressed)");
    if let Err(e) = app
        .notification()
        .builder()
        .title("遥控器 ATVV 未连接")
        .body(
            "语音键可能触发系统 F5（如记事本插入日期）。请打开本软件，在小米设置中点击「修复 ATVV 连接」。",
        )
        .show()
    {
        log::warn!("ATVV F5 notification failed: {e}");
    }
}

/// Python / 旧版 UI 键名互认
fn binding_aliases(id: &str) -> &'static [&'static str] {
    match id {
        "up" | "dpad_up" => &["up", "dpad_up"],
        "down" | "dpad_down" => &["down", "dpad_down"],
        "left" | "dpad_left" => &["left", "dpad_left"],
        "right" | "dpad_right" => &["right", "dpad_right"],
        "mic" | "voice" => &["mic", "voice"],
        "volume_mute" | "mute" => &["volume_mute", "mute"],
        _ => &[],
    }
}

fn lookup_action<'a>(config: &'a DeviceConfig, button_id: &str) -> Option<&'a KeyAction> {
    if let Some(a) = config.button_bindings.get(button_id) {
        return Some(a);
    }
    for alt in binding_aliases(button_id) {
        if let Some(a) = config.button_bindings.get(*alt) {
            return Some(a);
        }
    }
    None
}

fn load_xiaomi_config(app: &AppHandle) -> Option<DeviceConfig> {
    let mgr = app.try_state::<ConfigManager>()?;
    mgr.get_device_config("xiaomi").ok()
}

/// 按下遥控器物理键后的统一处理
pub fn on_remote_button(app: &AppHandle, button_id: &str, pressed: bool) {
    if button_id == "voice" || button_id == "mic" {
        mark_direct_signal("voice");
        mark_direct_signal("mic");
        handle_voice(app, pressed);
        return;
    }

    if button_id == "tv" && pressed && !tv_gate::is_ready() {
        log::info!("XIAOMI MAPPING tv blocked_by_gate");
        return;
    }

    if !pressed {
        mark_direct_signal(button_id);
        cancel_repeat(button_id);
        for alt in binding_aliases(button_id) {
            cancel_repeat(alt);
        }
        return;
    }

    let Some(config) = load_xiaomi_config(app) else {
        log::warn!("XIAOMI MAPPING no config manager");
        return;
    };

    let triggered = perform_button_action(&config, button_id);
    log::debug!("XIAOMI MAPPING key={button_id} mapped={triggered} pressed=true");

    if triggered {
        mark_direct_signal(button_id);
        match button_id {
            "back" => start_hold_repeat(
                app.clone(),
                button_id.to_string(),
                Duration::from_millis(280),
                Duration::from_millis(40),
            ),
            "volume_up" | "volume_down" => start_hold_repeat(
                app.clone(),
                button_id.to_string(),
                Duration::from_millis(400),
                Duration::from_millis(120),
            ),
            "up" | "down" | "left" | "right" | "dpad_up" | "dpad_down" | "dpad_left"
            | "dpad_right" => start_hold_repeat(
                app.clone(),
                button_id.to_string(),
                Duration::from_millis(280),
                Duration::from_millis(40),
            ),
            _ => {}
        }
    }
}

fn cancel_repeat(button_id: &str) {
    let mut map = repeats();
    let gen = map
        .as_mut()
        .unwrap()
        .entry(button_id.to_string())
        .or_insert(0);
    *gen = gen.wrapping_add(1);
}

/// 长按重复的绝对上限：release 事件因 BLE 断连/掉包丢失时，
/// repeat 线程若只依赖 gen 号取消会无限注入。正常长按不会超过 30s。
const HOLD_REPEAT_MAX_DURATION: Duration = Duration::from_secs(30);

fn start_hold_repeat(app: AppHandle, button_id: String, delay: Duration, interval: Duration) {
    let gen = {
        let mut map = repeats();
        let e = map.as_mut().unwrap().entry(button_id.clone()).or_insert(0);
        *e = e.wrapping_add(1);
        *e
    };
    // 会话开始时是否处于连接状态：断连（set_input_session_active(false)）后停止重复
    let require_session = input_session_active();
    let deadline = Instant::now() + HOLD_REPEAT_MAX_DURATION;
    std::thread::Builder::new()
        .name(format!("xiaomi-repeat-{button_id}"))
        .spawn(move || {
            std::thread::sleep(delay);
            loop {
                {
                    let map = repeats();
                    if map.as_ref().and_then(|m| m.get(&button_id)).copied() != Some(gen) {
                        break;
                    }
                }
                if require_session && !input_session_active() {
                    log::info!("XIAOMI MAPPING repeat={button_id} stop: input session ended");
                    break;
                }
                if Instant::now() >= deadline {
                    log::warn!(
                        "XIAOMI MAPPING repeat={button_id} stop: held over {HOLD_REPEAT_MAX_DURATION:?} without release"
                    );
                    break;
                }
                if button_id == "tv" && !tv_gate::is_ready() {
                    break;
                }
                if let Some(config) = load_xiaomi_config(&app) {
                    let _ = perform_button_action(&config, &button_id);
                }
                std::thread::sleep(interval);
            }
        })
        .ok();
}

fn perform_button_action(config: &DeviceConfig, button_id: &str) -> bool {
    let Some(action) = lookup_action(config, button_id) else {
        return false;
    };
    match action {
        KeyAction::None => false,
        KeyAction::SingleKey(vk) => {
            tap_vks(&[*vk], 20);
            true
        }
        KeyAction::ComboKey(vks) if !vks.is_empty() => {
            tap_vks(vks, 70);
            true
        }
        KeyAction::ComboKey(_) => false,
        KeyAction::TextInput(text) => {
            tap_unicode_text(text);
            true
        }
        KeyAction::LaunchApp(path) => {
            let _ = std::process::Command::new(path).spawn();
            true
        }
    }
}

fn handle_voice(app: &AppHandle, pressed: bool) {
    // 抬起必须优先释放按下时保存的组合键，不能依赖当前配置仍可读取或仍启用。
    if !pressed {
        if let Some(backend) = release_voice_shortcut() {
            log::info!(
                "XIAOMI VOICE SHORTCUT UP backend={}",
                backend.label()
            );
        }
        return;
    }

    let Some(config) = load_xiaomi_config(app) else {
        return;
    };
    if !config.voice_shortcut_enabled {
        log::info!("XIAOMI VOICE shortcut disabled");
        return;
    }
    let vks = resolve_voice_hotkey(&config);
    if vks.is_empty() {
        log::warn!("XIAOMI VOICE shortcut empty");
        return;
    }
    if let Some(backend) = press_voice_shortcut(&vks) {
        log::info!(
            "XIAOMI VOICE SHORTCUT DOWN mode={:?} backend={} vks={vks:?}",
            config.trigger_mode,
            backend.label()
        );
    }
}

/// 修饰键与 F5 逻辑状态快照:读 GetAsyncKeyState 的 L/R Ctrl/Win 和 F5。
/// 用于定位"组合键成员被粘在按下态"——某键粘住时,后续和弦缺少按下边沿,
/// 输入法不识别(表现为按下无效、松开才触发)。F5 粘住同理(遥控 Mic 原生键漏入)。
#[cfg(target_os = "windows")]
fn log_modifier_state(tag: &str) {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    let probe: &[(i32, &str)] = &[
        (0xA2, "LCtrl"),
        (0xA3, "RCtrl"),
        (0x5B, "LWin"),
        (0x5C, "RWin"),
        (VK_F5 as i32, "F5"),
    ];
    let mut down = Vec::new();
    for &(vk, name) in probe {
        if unsafe { GetAsyncKeyState(vk) as u16 } & 0x8000 != 0 {
            down.push(name);
        }
    }
    log::info!(
        "XIAOMI VOICE modifiers {tag}: {}",
        if down.is_empty() { "all-up".into() } else { down.join("+") }
    );
}

#[cfg(not(target_os = "windows"))]
fn log_modifier_state(_tag: &str) {}

/// 点按开/关型输入法：发送一次完整 tap；ATVV 按下和松开边沿各调用一次。
pub fn voice_shortcut_tap(app: &AppHandle, hold_ms: u64) {
    let Some(config) = load_xiaomi_config(app) else {
        return;
    };
    if !config.voice_shortcut_enabled {
        return;
    }
    let vks = resolve_voice_hotkey(&config);
    if vks.is_empty() {
        return;
    }
    // 诊断:记录点按落点的前台进程。若微信未响应点按,据此区分
    // "被前台窗口吞掉(提权窗口/UIPI)"与"输入法自身冷启动未响应"。
    log_foreground_target("XIAOMI VOICE TAP target");
    // 诊断:点按前后的修饰键逻辑状态——若某成员粘在按下态,
    // 和弦缺少按下边沿,微信不会识别。post 状态暴露丢失的 KEYUP。
    log_modifier_state("pre-tap");
    // 若异常遗留了按住状态，先按原后端释放再 tap，避免粘键。
    let _ = release_voice_shortcut();
    begin_ime_wakeup_watch();
    let tap_at = Instant::now();
    let virtual_hid = voice_tap_inject(&vks, hold_ms);
    log_modifier_state("post-tap");
    // 诊断:输入法是否认出了这次组合键——认出后它会回注唤醒键。
    // `none` = 没认出(多半被同时按着的其它键污染)，`seen` 却没唤出则是会话侧的问题。
    let wakeup = ime_wakeup_key_seen(
        tap_at,
        crate::bridges::xiaomi::special_keys::is_hook_armed(),
    );
    log::info!(
        "XIAOMI VOICE SHORTCUT TAP (click) backend={} vks={vks:?} hold_ms={} ime_wakeup_key={wakeup}",
        if virtual_hid { "winuhid" } else { "sendinput" },
        hold_ms.clamp(20, 1_000)
    );
}

/// 注入一次语音快捷键点按（不含配置读取）。返回 true 表示走了虚拟 HID。
///
/// 按下批次固定带一个前置 F5 抬起。遥控器 Mic 固件会同时发原生 F5，而微信输入法
/// 只要认为 F5 还按着就不把 Ctrl+Win 当语音快捷键（按下沿不唤出、松开才唤出）。
/// SendInput 路径把 F5 抬起与组合键按下放进同一批：同一批事件在系统输入队列里
/// 连续，漏入的原生 F5（含系统连发）插不进两者之间。单独的 F5 抬起不触发任何动作。
pub fn voice_tap_inject(vks: &[u16], hold_ms: u64) -> bool {
    let hold_ms = hold_ms.clamp(20, 1_000);
    // 虚拟 HID 是独立设备，无法与 SendInput 同批：抬起紧挨在提交报告之前
    if crate::bridges::xiaomi::hid_injector::tap_vks_with(vks, hold_ms, || {
        key_chord(&[VK_F5], true)
    }) {
        let _ = ACTION_SEQ.fetch_add(1, Ordering::Relaxed);
        return true;
    }
    if has_alt_modifier(vks) {
        key_chord(&[VK_F5], true);
        inject_alt_chord_via_message(vks, hold_ms);
        let _ = ACTION_SEQ.fetch_add(1, Ordering::Relaxed);
        return false;
    }
    key_chord_after_release(&[VK_F5], vks);
    std::thread::sleep(Duration::from_millis(hold_ms.max(1)));
    key_chord(vks, true);
    let _ = ACTION_SEQ.fetch_add(1, Ordering::Relaxed);
    log::debug!("XIAOMI MAPPING inject voice SendInput vks={vks:?} hold_ms={hold_ms}");
    false
}

/// 记录前台窗口所属进程;进程句柄打不开通常意味着前台是提权窗口,
/// 此时 SendInput 注入会被 UIPI 静默丢弃——这是"快捷键发了但输入法没反应"的可判定原因。
#[cfg(target_os = "windows")]
fn log_foreground_target(label: &str) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            log::info!("{label}: no foreground window");
            return;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let mut proc_name = "<unknown>".to_string();
        let mut elevated_hint = false;
        if pid != 0 {
            match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                Ok(handle) => {
                    let mut buf = [0u16; 512];
                    let mut len = buf.len() as u32;
                    if windows::Win32::System::Threading::QueryFullProcessImageNameW(
                        handle,
                        windows::Win32::System::Threading::PROCESS_NAME_FORMAT(0),
                        windows::core::PWSTR(buf.as_mut_ptr()),
                        &mut len,
                    )
                    .is_ok()
                    {
                        let full = String::from_utf16_lossy(&buf[..len as usize]);
                        proc_name = full
                            .rsplit('\\')
                            .next()
                            .unwrap_or(&full)
                            .to_string();
                    }
                    let _ = CloseHandle(handle);
                }
                Err(_) => {
                    elevated_hint = true;
                    proc_name = "<access-denied>".to_string();
                }
            }
        }
        log::info!(
            "{label}: pid={pid} proc={proc_name}{}",
            if elevated_hint {
                " (前台疑似提权窗口,SendInput 会被 UIPI 丢弃)"
            } else {
                ""
            }
        );
    }
}

#[cfg(not(target_os = "windows"))]
fn log_foreground_target(label: &str) {
    let _ = label;
}

/// 按住型快捷键按下：优先用虚拟 HID，让只接受物理键盘状态的输入法也能识别。
/// 返回实际使用的后端；已有按住会话时返回 None。
/// 两条路径都先补发 F5 抬起，原因见 `voice_tap_inject`。
fn press_voice_shortcut(vks: &[u16]) -> Option<VoiceInjectBackend> {
    let mut held = VOICE_HELD.lock();
    if held.is_some() {
        return None;
    }

    let backend = match crate::bridges::xiaomi::hid_injector::press_with(vks, || {
        key_chord(&[VK_F5], true)
    }) {
        Ok(()) => VoiceInjectBackend::VirtualHid,
        Err(e) => {
            log::debug!("XIAOMI VOICE WinUHid hold unavailable; SendInput fallback: {e}");
            // 整组组合键在同一批 SendInput 中按下，与已验证可唤起微信的普通映射路径一致。
            key_chord_after_release(&[VK_F5], vks);
            VoiceInjectBackend::SendInput
        }
    };
    *held = Some(VoiceHeldState {
        backend,
        vks: vks.to_vec(),
    });
    Some(backend)
}

/// 释放当前按住型快捷键。按下和释放严格使用同一后端。
fn release_voice_shortcut() -> Option<VoiceInjectBackend> {
    let state = VOICE_HELD.lock().take()?;
    match state.backend {
        VoiceInjectBackend::VirtualHid => {
            if let Err(e) = crate::bridges::xiaomi::hid_injector::release(&state.vks) {
                log::warn!("XIAOMI VOICE WinUHid release failed: {e}");
                // 尽力补一个系统级 KEYUP，降低异常情况下的粘键风险。
                key_chord(&state.vks, true);
            }
        }
        VoiceInjectBackend::SendInput => key_chord(&state.vks, true),
    }
    Some(state.backend)
}

/// ATVV opcode 路径调用（对齐 VoiceShortcut.press/release/tap）
pub fn voice_from_atvv(app: &AppHandle, opcode: u8) {
    match opcode {
        0x04 => on_remote_button(app, "mic", true),
        0x00 => on_remote_button(app, "mic", false),
        _ => {}
    }
}

fn resolve_voice_hotkey(config: &DeviceConfig) -> Vec<u16> {
    // 对齐 Python voice_hotkey_from_configs：界面上的 mic 按键映射优先于 voice_hotkey 字段
    if let Some(action) = config.button_bindings.get("mic") {
        if let Some(vks) = action_to_vks(action) {
            return vks;
        }
    }
    if let Some(action) = config.button_bindings.get("voice") {
        if let Some(vks) = action_to_vks(action) {
            return vks;
        }
    }
    if let Some(keys) = &config.voice_hotkey {
        let mut out = Vec::new();
        for k in keys {
            if let Some(vk) = name_to_vk(k) {
                out.push(vk);
            }
        }
        if !out.is_empty() {
            return out;
        }
    }
    vec![0xA5] // 默认右 Alt
}

fn action_to_vks(action: &KeyAction) -> Option<Vec<u16>> {
    match action {
        KeyAction::SingleKey(vk) => Some(vec![*vk]),
        KeyAction::ComboKey(vks) if !vks.is_empty() => Some(vks.clone()),
        _ => None,
    }
}

fn vks_to_hotkey_names(vks: &[u16]) -> Vec<String> {
    vks.iter()
        .map(|&vk| match vk {
            0xA2 => "leftctrl".into(),
            0xA3 => "rightctrl".into(),
            0x11 => "ctrl".into(),
            0xA0 => "leftshift".into(),
            0xA1 => "rightshift".into(),
            0x10 => "shift".into(),
            0xA4 => "leftalt".into(),
            0xA5 => "rightalt".into(),
            0x12 => "alt".into(),
            0x5B => "leftwin".into(),
            0x5C => "rightwin".into(),
            0x20 => "space".into(),
            0x0D => "enter".into(),
            0x08 => "backspace".into(),
            0x1B => "esc".into(),
            other if (0x41..=0x5A).contains(&other) => {
                ((other as u8) as char).to_ascii_lowercase().to_string()
            }
            other if (0x30..=0x39).contains(&other) => {
                char::from(b'0' + (other - 0x30) as u8).to_string()
            }
            other if (0x70..=0x7B).contains(&other) => format!("f{}", other - 0x6F),
            other => format!("vk_{other:02x}"),
        })
        .collect()
}

/// 保存前：mic 映射同步到 voice_hotkey / voice 别名（对齐 Python 保存逻辑）
pub fn sync_voice_from_mic_binding(config: &mut DeviceConfig) {
    let mic = config
        .button_bindings
        .get("mic")
        .cloned()
        .or_else(|| config.button_bindings.get("voice").cloned());
    let Some(action) = mic else {
        return;
    };
    let Some(vks) = action_to_vks(&action) else {
        return;
    };
    config.voice_hotkey = Some(vks_to_hotkey_names(&vks));
    config.button_bindings.insert("mic".into(), action.clone());
    config.button_bindings.insert("voice".into(), action);
}

fn name_to_vk(name: &str) -> Option<u16> {
    let n = name.trim().to_ascii_lowercase().replace(' ', "");
    match n.as_str() {
        "backspace" => Some(0x08),
        "tab" => Some(0x09),
        "enter" | "return" => Some(0x0D),
        "shift" => Some(0x10),
        "ctrl" | "control" => Some(0x11),
        "alt" => Some(0x12),
        "esc" | "escape" => Some(0x1B),
        "space" => Some(0x20),
        "left" => Some(0x25),
        "up" => Some(0x26),
        "right" => Some(0x27),
        "down" => Some(0x28),
        "home" => Some(0x24),
        "f10" => Some(0x79),
        "d" => Some(0x44),
        "win" | "leftwin" | "lwin" => Some(0x5B),
        "rightwin" | "rwin" => Some(0x5C),
        "leftshift" => Some(0xA0),
        "rightshift" => Some(0xA1),
        "leftctrl" => Some(0xA2),
        "rightctrl" => Some(0xA3),
        "leftalt" => Some(0xA4),
        "rightalt" | "ralt" | "rmenu" => Some(0xA5),
        "volume_mute" | "volumemute" => Some(0xAD),
        "volume_down" | "volumedown" => Some(0xAE),
        "volume_up" | "volumeup" => Some(0xAF),
        other if other.len() == 1 => {
            let c = other.chars().next()?.to_ascii_uppercase();
            if c.is_ascii_alphanumeric() {
                Some(c as u16)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn is_extended(vk: u16) -> bool {
    matches!(
        vk,
        0x21 | 0x22 | 0x23 | 0x24 | 0x25 | 0x26 | 0x27 | 0x28 | 0x2C | 0x2D | 0x2E | 0x5B
            | 0x5C | 0x5D | 0xA3 | 0xA5 | 0xAD | 0xAE | 0xAF | 0xB0 | 0xB1 | 0xB2 | 0xB3
            | 0xB7
    )
}

fn is_alt_modifier(vk: u16) -> bool {
    matches!(vk, 0x12 | 0xA4 | 0xA5) // VK_MENU, VK_LMENU, VK_RMENU
}

fn has_alt_modifier(vks: &[u16]) -> bool {
    vks.iter().any(|&vk| is_alt_modifier(vk))
}

pub fn tap_vks(vks: &[u16], hold_ms: u64) -> bool {
    // 音量/静音：优先走 SendInput 的 VK_VOLUME_*（系统音量最稳）
    // 计算器等其它键：先试 WinUHid（含 consumer），再回落 SendInput
    let is_volume = vks.len() == 1 && matches!(vks[0], 0xAD | 0xAE | 0xAF);
    if !is_volume {
        if crate::bridges::xiaomi::hid_injector::tap_vks(vks, hold_ms) {
            let _ = ACTION_SEQ.fetch_add(1, Ordering::Relaxed);
            return true;
        }
    }

    // Alt 组合键（如 Alt+Space, Alt+S）：使用 SendMessage(WM_KEYDOWN) 注入，
    // 避免 SendInput 触发 WM_SYSKEYDOWN → 系统菜单/全局热键
    if has_alt_modifier(vks) {
        inject_alt_chord_via_message(vks, hold_ms);
        let _ = ACTION_SEQ.fetch_add(1, Ordering::Relaxed);
        return false;
    }

    // 完整组合键一次性送入同一批 SendInput，复用普通按键映射的已验证路径。
    key_chord(vks, false);
    std::thread::sleep(Duration::from_millis(hold_ms.max(1)));
    key_chord(vks, true);
    let _ = ACTION_SEQ.fetch_add(1, Ordering::Relaxed);
    log::debug!("XIAOMI MAPPING inject SendInput vks={vks:?} hold_ms={hold_ms} volume={is_volume}");
    false
}

/// 通过 SendMessage(WM_KEYDOWN/WM_KEYUP) 注入 Alt 组合键。
///
/// 与 SendInput 不同，SendMessage 投递的是 WM_KEYDOWN（非 WM_SYSKEYDOWN），
/// Windows 不会将其解释为系统键，因此 Alt+Space 不会弹出系统菜单、
/// Alt+S 不会触发全局热键。
#[cfg(target_os = "windows")]
fn inject_alt_chord_via_message(vks: &[u16], hold_ms: u64) {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, SendMessageTimeoutW, SMTO_NORMAL, WM_KEYDOWN, WM_KEYUP,
    };
    use windows::Win32::Foundation::HWND;

    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd == HWND(std::ptr::null_mut()) {
        // 无前台窗口，回退 SendInput
        log::warn!("XIAOMI MAPPING alt_chord: no foreground window, fallback SendInput");
        crate::bridges::xiaomi::special_keys::arm_alt_chord();
        key_chord(vks, false);
        std::thread::sleep(Duration::from_millis(hold_ms.max(1)));
        key_chord(vks, true);
        crate::bridges::xiaomi::special_keys::disarm_alt_chord();
        return;
    }

    // 武装特殊键钩子：若回调仍触发则抑制（双保险）
    crate::bridges::xiaomi::special_keys::arm_alt_chord();

    // 按下：正序发送 WM_KEYDOWN
    for &vk in vks {
        let lparam = make_key_lparam(vk, false);
        unsafe {
            let _ = SendMessageTimeoutW(
                hwnd,
                WM_KEYDOWN,
                windows::Win32::Foundation::WPARAM(vk as usize),
                windows::Win32::Foundation::LPARAM(lparam as isize),
                SMTO_NORMAL,
                500,
                None,
            );
        }
    }

    std::thread::sleep(Duration::from_millis(hold_ms.max(1)));

    // 释放：逆序发送 WM_KEYUP
    for &vk in vks.iter().rev() {
        let lparam = make_key_lparam(vk, true);
        unsafe {
            let _ = SendMessageTimeoutW(
                hwnd,
                WM_KEYUP,
                windows::Win32::Foundation::WPARAM(vk as usize),
                windows::Win32::Foundation::LPARAM(lparam as isize),
                SMTO_NORMAL,
                500,
                None,
            );
        }
    }

    crate::bridges::xiaomi::special_keys::disarm_alt_chord();
    log::debug!(
        "XIAOMI MAPPING inject alt_chord via SendMessage vks={vks:?} hold_ms={hold_ms}"
    );
}

/// 构造 WM_KEYDOWN/WM_KEYUP 的 lParam
#[cfg(target_os = "windows")]
fn make_key_lparam(vk: u16, key_up: bool) -> u32 {
    use windows::Win32::UI::Input::KeyboardAndMouse::{MapVirtualKeyW, MAPVK_VK_TO_VSC};

    let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as u32;
    let mut lparam: u32 = (scan & 0xFF) << 16;

    // bit 24: extended key flag
    if is_extended(vk) {
        lparam |= 1 << 24;
    }

    if key_up {
        // bit 30: previous key state (was down)
        // bit 31: transition state (being released)
        lparam |= (1 << 30) | (1 << 31);
    }

    // repeat count = 1 (bits 0-15 保持 1)
    lparam |= 1;

    lparam
}

#[cfg(not(target_os = "windows"))]
fn inject_alt_chord_via_message(vks: &[u16], hold_ms: u64) {
    // 非 Windows 回退
    key_chord(vks, false);
    std::thread::sleep(Duration::from_millis(hold_ms.max(1)));
    key_chord(vks, true);
}

fn tap_unicode_text(text: &str) {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP,
            KEYEVENTF_UNICODE, VIRTUAL_KEY,
        };
        for ch in text.encode_utf16() {
            let inputs = [
                INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: ch,
                            dwFlags: KEYEVENTF_UNICODE,
                            time: 0,
                            dwExtraInfo: EXTRA_INFO,
                        },
                    },
                },
                INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: ch,
                            dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                            time: 0,
                            dwExtraInfo: EXTRA_INFO,
                        },
                    },
                },
            ];
            unsafe {
                let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = text;
    }
}

fn key_chord(vks: &[u16], key_up: bool) {
    send_chord(&[], vks, key_up);
}

/// `leading_release` 全部抬起，紧接着 `vks` 按下——放进同一次 SendInput。
/// 同一批事件在系统输入队列里连续，任何别的按键事件都插不进两者之间。
fn key_chord_after_release(leading_release: &[u16], vks: &[u16]) {
    send_chord(leading_release, vks, false);
}

#[cfg(target_os = "windows")]
use windows::Win32::UI::Input::KeyboardAndMouse;

#[cfg(target_os = "windows")]
fn key_input(vk: u16, key_up: bool) -> KeyboardAndMouse::INPUT {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        MapVirtualKeyW, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
        KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC, VIRTUAL_KEY,
    };

    let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as u16;
    let mut flags = if is_extended(vk) {
        KEYEVENTF_EXTENDEDKEY
    } else {
        Default::default()
    };
    if key_up {
        flags |= KEYEVENTF_KEYUP;
    }
    KeyboardAndMouse::INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: EXTRA_INFO,
            },
        },
    }
}

/// 一批键盘事件：`leading_release` 抬起在前，`vks` 随后按下（抬起时逆序）
#[cfg(target_os = "windows")]
fn build_chord_inputs(
    leading_release: &[u16],
    vks: &[u16],
    key_up: bool,
) -> Vec<KeyboardAndMouse::INPUT> {
    let mut inputs: Vec<KeyboardAndMouse::INPUT> =
        Vec::with_capacity(leading_release.len() + vks.len());
    for &vk in leading_release {
        inputs.push(key_input(vk, true));
    }
    let iter: Box<dyn Iterator<Item = &u16>> = if key_up {
        Box::new(vks.iter().rev())
    } else {
        Box::new(vks.iter())
    };
    for &vk in iter {
        inputs.push(key_input(vk, key_up));
    }
    inputs
}

fn send_chord(leading_release: &[u16], vks: &[u16], key_up: bool) {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::UI::Input::KeyboardAndMouse::{SendInput, INPUT};

        let inputs = build_chord_inputs(leading_release, vks, key_up);
        if !inputs.is_empty() {
            unsafe {
                let sent = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
                if sent as usize != inputs.len() {
                    log::warn!(
                        "XIAOMI MAPPING SendInput incomplete phase={} requested={} sent={} error={:?}",
                        if key_up { "up" } else { "down" },
                        inputs.len(),
                        sent,
                        windows::Win32::Foundation::GetLastError()
                    );
                } else {
                    log::debug!(
                        "XIAOMI MAPPING SendInput ok phase={} sent={sent}",
                        if key_up { "up" } else { "down" }
                    );
                }
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (leading_release, vks, key_up);
    }
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::{build_chord_inputs, VoiceF5Cycle, EXTRA_INFO, VK_F5};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
    };

    fn parts(input: &INPUT) -> (u16, KEYBD_EVENT_FLAGS, usize) {
        // INPUT_0 是 union，读取成员需要 unsafe
        unsafe {
            let ki = input.Anonymous.ki;
            (ki.wVk.0 as u16, ki.dwFlags, ki.dwExtraInfo)
        }
    }

    fn vks(inputs: &[INPUT]) -> Vec<u16> {
        inputs.iter().map(|i| parts(i).0).collect()
    }

    #[test]
    fn voice_chord_batch_releases_f5_right_before_keys_down() {
        // 语音点按的按下批次：F5 抬起排在最前、与组合键同批提交（一次 SendInput），
        // 遥控器漏入的原生 F5 连发才插不进两者之间
        let built = build_chord_inputs(&[VK_F5], &[0xA2, 0x5B], false);
        assert_eq!(vks(&built), vec![0x74, 0xA2, 0x5B]);
        assert_eq!(parts(&built[0]).1, KEYEVENTF_KEYUP, "F5 must be a bare release");
        for input in &built[1..] {
            assert!(!parts(input).1.contains(KEYEVENTF_KEYUP), "chord must be pressed");
        }
        assert!(
            parts(&built[2]).1.contains(KEYEVENTF_EXTENDEDKEY),
            "LWin is an extended key"
        );
    }

    #[test]
    fn plain_chord_keeps_original_order() {
        // 普通映射路径（无前置抬起）行为不变：按下正序、抬起逆序
        let down = build_chord_inputs(&[], &[0xA2, 0x5B], false);
        let up = build_chord_inputs(&[], &[0xA2, 0x5B], true);
        assert_eq!(vks(&down), vec![0xA2, 0x5B]);
        assert!(
            down
                .iter()
                .all(|i| !parts(i).1.contains(KEYEVENTF_KEYUP))
        );
        assert_eq!(vks(&up), vec![0x5B, 0xA2]);
        assert!(up.iter().all(|i| parts(i).1.contains(KEYEVENTF_KEYUP)));
        assert!(build_chord_inputs(&[], &[], false).is_empty());
    }

    #[test]
    fn every_injected_event_carries_extra_info() {
        let built = build_chord_inputs(&[VK_F5], &[0x5B], false);
        assert!(built.iter().all(|i| parts(i).2 == EXTRA_INFO));
    }

    #[test]
    fn voice_f5_cycle_keeps_down_and_up_decisions_consistent() {
        // 首次按下关联上 → 吞掉；连发与抬起沿用该结论
        let (cycle, suppress) = VoiceF5Cycle::Idle.on_down(|| true);
        assert_eq!((cycle, suppress), (VoiceF5Cycle::Suppressed, true));
        assert!(cycle.on_up());

        // 首次按下放行（实体键盘 / 关联不上）→ 连发与抬起都必须照样放行，
        // 否则系统键态会卡在 F5 按下
        let (cycle, suppress) = VoiceF5Cycle::Idle.on_down(|| false);
        assert_eq!((cycle, suppress), (VoiceF5Cycle::Passed, false));
        let (cycle, repeat) = cycle.on_down(|| true);
        assert_eq!((cycle, repeat), (VoiceF5Cycle::Passed, false));
        assert!(!cycle.on_up());
    }

    #[test]
    fn voice_f5_cycle_correlates_only_at_cycle_start() {
        // 周期开始后不再求值关联：期间即使出现语音信号，连发仍按首次结论处理
        let mut asked = 0;
        let correlated = || {
            asked += 1;
            true
        };
        let (cycle, _) = VoiceF5Cycle::Idle.on_down(correlated);
        let _ = cycle.on_down(|| panic!("repeat must not re-correlate"));
        assert_eq!(asked, 1);
    }

    #[test]
    fn voice_f5_cycle_ends_on_release() {
        let (cycle, _) = VoiceF5Cycle::Idle.on_down(|| true);
        assert!(cycle.on_up());
        // 抬起之后回到 Idle：孤立的抬起不吞
        assert!(!VoiceF5Cycle::Idle.on_up());
    }

    /// 真机 + 微信输入法（启动语音输入快捷键设为 左Ctrl+左Win）下手动运行：
    /// 会向桌面真实注入两次 Ctrl+Win 点按，把输入法的语音会话开一次再关一次（净状态不变），
    /// 以输入法回注的唤醒键为判据，确认它认得「F5 抬起与组合键同批」的按下序列。
    /// 本机实测：停止请求在组合键抬起时生效，距开始 0.5–2.2s 均被接受，这里取 1.5s。
    ///
    /// 运行: cargo test --lib voice_tap_is_recognized_by_ime -- --ignored --nocapture
    #[test]
    #[ignore = "注入真实按键，需在装有微信输入法的桌面上手动运行"]
    fn voice_tap_is_recognized_by_ime() {
        use crate::bridges::xiaomi::special_keys::{
            is_hook_armed, start_special_key_hook, stop_special_key_hook,
        };
        use super::{begin_ime_wakeup_watch, ime_wakeup_key_seen, voice_tap_inject};
        use std::time::{Duration, Instant};

        start_special_key_hook();
        std::thread::sleep(Duration::from_millis(300));
        assert!(is_hook_armed(), "需要特殊键钩子在跑才能观察输入法的唤醒键");
        for _ in 0..2 {
            begin_ime_wakeup_watch();
            let tap_at = Instant::now();
            voice_tap_inject(&[0xA2, 0x5B], 200);
            assert_eq!(
                ime_wakeup_key_seen(tap_at, true),
                "seen",
                "输入法没有认出带前置 F5 抬起的同批组合键"
            );
            std::thread::sleep(Duration::from_millis(1500));
        }
        stop_special_key_hook();
    }
}
