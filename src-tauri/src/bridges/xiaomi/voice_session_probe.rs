//! 微信输入法会话状态的外部探针。
//!
//! 微信输入法（点按模式）每开一个语音会话就显示一个顶层窗口——类
//! `wetype.flutter.setting`、标题 `语音输入`，会话结束时消失（收尾时最多再停留约 4 秒）。
//! 它和输入法内部"有没有会话"同步，所以从外部就知道该不该发点按。点按模式的开/关是
//! 切换："按下时它没有会话"这个假设只要被打破一次（键盘或鼠标先开了会话、上一次没停
//! 干净），之后按下全是关、松开全是开。`key_mapping` 的状态感知点按靠这里纠正。
//!
//! 这个窗口只在微信输入法上见过。别的点按型输入法找不到它（[`Snapshot::known`] 恒为
//! false），调用方退回盲点按。

use parking_lot::Mutex;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// 轮询间隔。窗口一般在点按后 15~330ms 出现、停止点按后 0.2~1s 消失，50ms 足够分辨。
const POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot {
    /// `语音输入` 窗口此刻是否可见：输入法有会话，或刚结束还在收尾
    pub visible: bool,
    /// 本轮出现的时间（毫秒，见 [`now_ms`]）；不可见时为 None
    pub shown_at: Option<u64>,
    /// 上一次消失的时间；从没消失过为 None
    pub hidden_at: Option<u64>,
    /// `语音输入` 窗口此刻是否存在（不要求可见）。输入法重启后要等下一次会话才重新创建它
    pub exists: bool,
    /// 进程启动以来是否见过这个窗口
    pub ever_seen: bool,
}

impl Snapshot {
    /// 能否据此判断输入法有没有会话：窗口在（哪怕藏着），或者见过它。
    /// false = 不是微信输入法（或标题变了），调用方只能盲点按。
    pub fn known(&self) -> bool {
        self.exists || self.ever_seen
    }
}

const UNKNOWN: Snapshot = Snapshot {
    visible: false,
    shown_at: None,
    hidden_at: None,
    exists: false,
    ever_seen: false,
};

static STATE: Mutex<Snapshot> = Mutex::new(UNKNOWN);
static STARTED: Mutex<bool> = Mutex::new(false);
static EPOCH: OnceLock<Instant> = OnceLock::new();

/// 进程内相对时间（毫秒）。探针的时间戳和调用方记下的点按时刻都用它。
pub fn now_ms() -> u64 {
    EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// 等待窗口出现/消失的结果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitOutcome {
    /// 条件成立
    Done,
    /// 到时限也没成立，窗口还在原状态
    TimedOut,
    /// `abort` 回调为真：调用方那边已经不需要这个结果了
    Aborted,
}

/// 启动后台轮询（幂等）。不启动也能用 [`refresh`] 按需采样，但那样只有采样的瞬间
/// 才知道状态，记不准别的途径（键盘、鼠标）开的会话是什么时候出现的。
pub fn start() {
    let mut started = STARTED.lock();
    if *started {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("voice-session-probe".into())
        .spawn(|| loop {
            refresh();
            std::thread::sleep(POLL_INTERVAL);
        });
    match spawned {
        Ok(_) => *started = true,
        // 下次有人调 start() 再试
        Err(e) => log::error!("XIAOMI VOICE IME session probe could not start: {e}"),
    }
}

/// 最近一次采样的结果（不触发新采样）
pub fn snapshot() -> Snapshot {
    *STATE.lock()
}

/// 立即采样一次。点按前后用它，不依赖轮询相位。
pub fn refresh() -> Snapshot {
    record(window_state())
}

/// 等窗口出现，且出现时刻不早于 `not_before`。收尾中的旧窗口出现得更早，不算——
/// 输入法的会话是切换，不能对着它再点。
pub fn wait_visible_since(
    not_before: u64,
    timeout: Duration,
    abort: &impl Fn() -> bool,
) -> WaitOutcome {
    wait_until(timeout, abort, |s| {
        s.visible && s.shown_at.is_some_and(|t| t >= not_before)
    })
}

/// 等窗口消失。带文字的会话在停止点按后还要收尾几秒，时限要给够。
pub fn wait_hidden(timeout: Duration, abort: &impl Fn() -> bool) -> WaitOutcome {
    wait_until(timeout, abort, |s| !s.visible)
}

fn wait_until(
    timeout: Duration,
    abort: &impl Fn() -> bool,
    done: impl Fn(Snapshot) -> bool,
) -> WaitOutcome {
    let deadline = Instant::now() + timeout;
    loop {
        if abort() {
            return WaitOutcome::Aborted;
        }
        if done(refresh()) {
            return WaitOutcome::Done;
        }
        if Instant::now() >= deadline {
            return WaitOutcome::TimedOut;
        }
        std::thread::sleep(POLL_INTERVAL / 2);
    }
}

fn record(state: Option<bool>) -> Snapshot {
    let mut st = STATE.lock();
    *st = transition(*st, state, now_ms());
    *st
}

/// 一次采样引起的状态变化：`state` 为 `Some(可见性)`，窗口不存在为 `None`。纯函数，便于测试。
fn transition(prev: Snapshot, state: Option<bool>, now: u64) -> Snapshot {
    let visible = state == Some(true);
    let mut next = Snapshot {
        exists: state.is_some(),
        ..prev
    };
    match (prev.visible, visible) {
        (false, true) => {
            next.shown_at = Some(now);
            next.hidden_at = None;
            next.ever_seen = true;
        }
        (true, false) => {
            next.shown_at = None;
            next.hidden_at = Some(now);
        }
        _ => {}
    }
    next.visible = visible;
    next
}

#[cfg(target_os = "windows")]
fn window_state() -> Option<bool> {
    use windows::core::w;
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, IsWindowVisible};

    // 各次会话复用同一个 HWND（实测），窗口存在不代表有会话，要看可见性
    let hwnd = unsafe { FindWindowW(w!("wetype.flutter.setting"), w!("语音输入")) }.ok()?;
    if hwnd.0.is_null() {
        return None;
    }
    Some(unsafe { IsWindowVisible(hwnd) }.as_bool())
}

#[cfg(not(target_os = "windows"))]
fn window_state() -> Option<bool> {
    None
}

#[cfg(test)]
mod tests {
    use super::{transition, UNKNOWN};

    #[test]
    fn first_appearance_is_timestamped_and_marks_ever_seen() {
        let s = transition(UNKNOWN, Some(true), 100);
        assert!(s.visible);
        assert_eq!(s.shown_at, Some(100));
        assert!(s.ever_seen);
    }

    #[test]
    fn hiding_clears_shown_at_and_hiding_again_retimestamps() {
        let shown = transition(UNKNOWN, Some(true), 100);
        let hidden = transition(shown, Some(false), 400);
        assert!(!hidden.visible);
        assert_eq!(hidden.shown_at, None, "不可见时不该留下出现时刻");
        assert_eq!(hidden.hidden_at, Some(400));
        assert!(hidden.ever_seen, "见过一次就一直算见过");

        let again = transition(hidden, Some(true), 900);
        assert_eq!(again.shown_at, Some(900), "再次出现要按新时刻记");
        assert_eq!(again.hidden_at, None);
    }

    #[test]
    fn unchanged_sample_keeps_original_timestamps() {
        let shown = transition(UNKNOWN, Some(true), 100);
        assert_eq!(transition(shown, Some(true), 250).shown_at, Some(100));
        assert_eq!(transition(UNKNOWN, None, 250), UNKNOWN);
    }

    #[test]
    fn a_hidden_window_still_counts_as_known() {
        // 输入法还没开过会话，窗口已经建好只是藏着：从第一次按下起就能核对状态
        let s = transition(UNKNOWN, Some(false), 250);
        assert!(!s.visible);
        assert!(s.known());
    }

    #[test]
    fn ime_restart_does_not_drop_back_to_blind_taps() {
        // 输入法重启后旧句柄没了，新窗口要到下一次会话才建：见过就仍按已知处理
        let shown = transition(UNKNOWN, Some(true), 100);
        let hidden = transition(shown, Some(false), 400);
        let gone = transition(hidden, None, 500);
        assert!(!gone.exists);
        assert!(gone.known());
        // 窗口重新出现时是正常的"出现"转移
        assert_eq!(transition(gone, Some(true), 700).shown_at, Some(700));
    }
}
