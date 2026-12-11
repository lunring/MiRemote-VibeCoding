//! 对齐 Python `hid_report_tap.py`：TCP hub + 解码 HidOverGatt IOCTL 报告
//!
//! 生产路径：监听 30684 → UAC 注入 Frida Gadget 到 RC003 的 WUDFHost →
//! 钩 NtDeviceIoControlFile(0x80018483) → 转发返回/音量等 usage。
//!
//! 生命周期：进程级单例。桥接重启不拆 hub；仅应用退出或配置禁用时 `stop_and_join`。

use crate::bridges::xiaomi::ble_bridge::XiaomiButton;
use crate::bridges::xiaomi::hid_tap_injector::launch_elevated_injector;
use crate::bridges::xiaomi::hid_tap_runtime::{
    find_rc003_hidogatt_host_pid, gadget_archive_available, hid_tap_port,
};
use crate::bridges::xiaomi::key_log::{button_label, emit_key_and_map, emit_message, KeyEmitGate};
use crate::bridges::xiaomi::special_keys;
use parking_lot::Mutex;
use serde::Deserialize;
use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tauri::AppHandle;

const FORWARDED: &[u16] = &[
    0x00F1, 0x0028, 0x0035, 0x004A, 0x004F, 0x0050, 0x0051, 0x0052, 0x0065, 0x0066, 0x007F,
    0x0080, 0x0081,
];

/// 附着/首包 IO 后短冷静期：只同步按键状态，不注入（避免连接抖动误触）
const INPUT_GRACE: Duration = Duration::from_millis(800);
static INPUT_GRACE_UNTIL: Mutex<Option<Instant>> = Mutex::new(None);

fn arm_input_grace() {
    *INPUT_GRACE_UNTIL.lock() = Some(Instant::now() + INPUT_GRACE);
    tap_log(&format!(
        "XIAOMI HID TAP input grace {}ms",
        INPUT_GRACE.as_millis()
    ));
}

fn in_input_grace() -> bool {
    let mut g = INPUT_GRACE_UNTIL.lock();
    match *g {
        Some(until) if Instant::now() < until => true,
        Some(_) => {
            *g = None;
            false
        }
        None => false,
    }
}

struct HidTapController {
    stop: Arc<AtomicBool>,
    gate: Arc<Mutex<Arc<KeyEmitGate>>>,
    join: Option<JoinHandle<()>>,
}

static CONTROLLER: OnceLock<Mutex<Option<HidTapController>>> = OnceLock::new();

fn controller_slot() -> &'static Mutex<Option<HidTapController>> {
    CONTROLLER.get_or_init(|| Mutex::new(None))
}

#[derive(Deserialize)]
struct HubMessage {
    kind: String,
    #[serde(default)]
    raw: String,
    #[serde(default)]
    message: String,
}

fn tap_log(msg: &str) {
    log::info!("{msg}");
    let path = std::env::temp_dir().join("remote-bridge-hid-tap.log");
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{}", msg);
    }
}

pub fn decode_rc003_ioctl_output(data: &[u8]) -> Option<&[u8]> {
    if data.len() == 9 && data.starts_with(&[0x01, 0x00, 0x00]) {
        Some(&data[3..9])
    } else {
        None
    }
}

fn payload_usages(payload: &[u8]) -> HashSet<u16> {
    let mut set = HashSet::new();
    if payload.len() != 6 {
        return set;
    }
    for chunk in payload.chunks_exact(2) {
        let usage = u16::from_le_bytes([chunk[0], chunk[1]]);
        if usage != 0 {
            set.insert(usage);
        }
    }
    set
}

fn sleep_interruptible(stop: &AtomicBool, total: Duration) {
    let step = Duration::from_millis(50);
    let deadline = Instant::now() + total;
    while Instant::now() < deadline {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let remain = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(remain.min(step));
    }
}

fn wait_port_free(port: u16) {
    for _ in 0..50 {
        match TcpListener::bind(("127.0.0.1", port)) {
            Ok(listener) => {
                drop(listener);
                return;
            }
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    tap_log(&format!(
        "XIAOMI HID TAP port {port} still busy after stop wait"
    ));
}

/// 进程级确保 HID Tap hub 在跑；已运行则只刷新 gate，不二次 bind。
pub fn ensure_started(app: AppHandle, gate: Arc<KeyEmitGate>) -> bool {
    if !gadget_archive_available() {
        emit_message(
            &app,
            "HID Tap 不可用：缺少 Frida Gadget（返回/音量键依赖此通道）",
        );
        tap_log("XIAOMI HID TAP unavailable verified_gadget_not_installed");
        return false;
    }

    let mut slot = controller_slot().lock();
    if let Some(ctrl) = slot.as_mut() {
        *ctrl.gate.lock() = gate;
        tap_log("XIAOMI HID TAP ensure_started reuse (singleton)");
        return true;
    }

    special_keys::set_hid_tap_ready(false);

    let stop = Arc::new(AtomicBool::new(false));
    let gate_slot = Arc::new(Mutex::new(gate));
    let stop_run = Arc::clone(&stop);
    let gate_run = Arc::clone(&gate_slot);
    let app2 = app.clone();

    let join = std::thread::Builder::new()
        .name("xiaomi-hid-tap-hub".into())
        .spawn(move || run_hub(app2, gate_run, stop_run))
        .ok();

    if join.is_none() {
        tap_log("XIAOMI HID TAP hub thread spawn failed");
        return false;
    }

    *slot = Some(HidTapController {
        stop,
        gate: gate_slot,
        join,
    });

    emit_message(
        &app,
        "HID Tap 已启动（首次需允许 UAC，以捕获返回/音量键）",
    );
    tap_log("XIAOMI HID TAP hub thread spawned (singleton)");
    true
}

/// 显式停止 hub 并等待端口释放。桥接重启不要调用；应用退出 / 配置禁用时调用。
pub fn stop_and_join() {
    let ctrl = {
        let mut slot = controller_slot().lock();
        slot.take()
    };
    let Some(ctrl) = ctrl else {
        return;
    };

    tap_log("XIAOMI HID TAP stop_and_join requested");
    ctrl.stop.store(true, Ordering::SeqCst);
    special_keys::set_hid_tap_ready(false);

    if let Some(handle) = ctrl.join {
        let _ = handle.join();
    }

    wait_port_free(hid_tap_port());
    tap_log("XIAOMI HID TAP stop_and_join done");
}

pub fn is_running() -> bool {
    controller_slot().lock().is_some()
}

/// 还没确认 Gadget 在不在时，等它敲门的时间。电脑重启后它确实不在，别让 UAC 来得太慢。
const RESIDENT_PROBE: Duration = Duration::from_millis(2500);
/// 已确认驻留（或已注入过）后，等它（重新）连上的时间。Gadget 要到心跳写失败（5s）
/// 再等重连（1s）才发现连接已断，窗口必须盖住这段恢复时间。
const ATTACH_WAIT: Duration = Duration::from_secs(10);

/// 本进程对当前 HostPid 的附着进度：决定每轮监听前要不要先探测、要不要申请注入。
///
/// `resident` 一旦置位就保持到 HostPid 变化：Gadget 自己敲过门，证明它确实还住在
/// WUDFHost 里，之后无论怎么断线都不必再申请注入。此前探测成功只打一条日志、不记
/// 状态，首个连接一断（实测每次启动约 100ms 就断）下一轮又只给 2.5s；而 Gadget 最长
/// 要约 6s 才回来，错过就被当成"不在"，白弹一次 UAC。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct AttachState {
    host_pid: Option<u32>,
    /// Gadget 自己连上来过
    resident: bool,
    /// 本进程已为这个 HostPid 申请过注入（每个 HostPid 只弹一次 UAC）
    injection_requested: bool,
}

impl AttachState {
    /// 对齐 HostPid；变了（WUDFHost 重启，Gadget 随之消失）则全部作废，返回旧 pid。
    fn sync_host(&mut self, pid: u32) -> Option<u32> {
        if self.host_pid == Some(pid) {
            return None;
        }
        let old = self.host_pid;
        *self = Self {
            host_pid: Some(pid),
            ..Self::default()
        };
        old
    }

    /// 还没在这个 HostPid 上见到 Gadget、也没为它注入过：值得先探测，探测不到才注入
    fn is_unconfirmed(&self) -> bool {
        !self.resident && !self.injection_requested
    }

    fn on_resident_detected(&mut self) {
        self.resident = true;
    }

    fn on_injection_requested(&mut self) {
        self.injection_requested = true;
    }
}

/// 非阻塞 accept：有挂起的连接就设好读超时并返回，没有则返回 None。
fn accept_pending(listener: &TcpListener) -> std::io::Result<Option<TcpStream>> {
    match listener.accept() {
        Ok((stream, _)) => {
            let _ = stream.set_read_timeout(Some(Duration::from_millis(1000)));
            let _ = stream.set_nonblocking(false);
            Ok(Some(stream))
        }
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
        Err(e) => Err(e),
    }
}

/// 在 `budget` 内等 Gadget 连上来。等待期间 HostPid 变了则置 `host_changed` 并返回 None。
fn wait_for_client(
    listener: &TcpListener,
    stop: &AtomicBool,
    host_pid: u32,
    budget: Duration,
    host_changed: &mut bool,
) -> Option<TcpStream> {
    let deadline = Instant::now() + budget;
    while !stop.load(Ordering::SeqCst) && Instant::now() < deadline {
        if find_rc003_hidogatt_host_pid() != Some(host_pid) {
            *host_changed = true;
            return None;
        }
        match accept_pending(listener) {
            Ok(Some(stream)) => return Some(stream),
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => {
                tap_log(&format!("XIAOMI HID TAP accept: {e}"));
                return None;
            }
        }
    }
    if stop.load(Ordering::SeqCst) {
        return None;
    }
    // 截止后再收一次：连接可能恰好排在截止瞬间。直接丢 listener 会把它重置，而 Gadget
    // 要到下一次心跳写失败才会发现（最长约 6s），这段空档按键全丢。
    accept_pending(listener).ok().flatten()
}

/// 对齐 Python `XiaomiHidReportTap._run`：bind → 注入一次 → accept 超时则续听，不反复清 injection 标记
fn run_hub(app: AppHandle, gate_slot: Arc<Mutex<Arc<KeyEmitGate>>>, stop: Arc<AtomicBool>) {
    let port = hid_tap_port();
    let active = Arc::new(Mutex::new(HashSet::<u16>::new()));
    let mut attach = AttachState::default();
    let mut found_announced: Option<u32> = None;
    let mut injection_fail_count: u32 = 0;
    let mut last_wait_log = Instant::now() - Duration::from_secs(60);
    let mut last_bind_fail_log = Instant::now() - Duration::from_secs(60);
    let retry = Duration::from_secs(2);
    let heartbeat_timeout = Duration::from_secs(20);

    tap_log(&format!("XIAOMI HID TAP hub loop start port={port}"));

    while !stop.load(Ordering::SeqCst) {
        let Some(pid) = find_rc003_hidogatt_host_pid() else {
            if last_wait_log.elapsed() >= Duration::from_secs(15) {
                last_wait_log = Instant::now();
                emit_message(
                    &app,
                    "HID Tap 等待 RC003 WUDFHost（请确认遥控器已配对且开机）",
                );
                tap_log("XIAOMI HID TAP waiting_for_rc003_host (HostPid registry miss — not normal when remote is connected)");
            }
            sleep_interruptible(&stop, retry);
            continue;
        };
        // HostPid 变化 = WUDFHost 重启过：驻留的 Gadget 随之消失，之前的判断全部作废
        if let Some(old) = attach.sync_host(pid) {
            tap_log(&format!(
                "XIAOMI HID TAP host pid changed old={old} new={pid}"
            ));
            special_keys::set_hid_tap_ready(false);
        }
        // 找到 HostPid 后只打一次（避免刷屏）
        if found_announced != Some(pid) {
            found_announced = Some(pid);
            tap_log(&format!("XIAOMI HID TAP found_host pid={pid}"));
            emit_message(&app, &format!("已找到 RC003 WUDFHost pid={pid}，准备注入…"));
        }

        let listener = match TcpListener::bind(("127.0.0.1", port)) {
            Ok(l) => {
                let _ = l.set_nonblocking(true);
                l
            }
            Err(e) => {
                tap_log(&format!("XIAOMI HID TAP bind {port} failed: {e}"));
                // 单例下本进程不应再开第二个 hub；此处失败几乎总是其它进程占用
                if last_bind_fail_log.elapsed() >= Duration::from_secs(8) {
                    last_bind_fail_log = Instant::now();
                    emit_message(
                        &app,
                        &format!(
                            "HID Tap 端口 {port} 被其它进程占用（请关闭其它 RemoteBridge 实例）: {e}"
                        ),
                    );
                    crate::bridges::xiaomi::conflict_guard::notify_hid_tap_bind_failed(
                        port,
                        &e.to_string(),
                    );
                }
                sleep_interruptible(&stop, retry);
                continue;
            }
        };

        // 还没确认 Gadget 在不在时，先给它一段时间敲门：它住在 WUDFHost（系统进程）里，
        // 应用重启后仍在，并以 ~1s 周期主动重连 hub。连上即证明无需再注入，跳过 UAC——
        // 只有 WUDFHost 重启过（如电脑重启）后才真正需要新的 UAC 注入。
        let mut client: Option<TcpStream> = None;
        let mut host_changed = false;
        if attach.is_unconfirmed() {
            client = wait_for_client(&listener, &stop, pid, RESIDENT_PROBE, &mut host_changed);
            if client.is_some() {
                attach.on_resident_detected();
                emit_message(&app, "HID Tap：Gadget 已驻留（WUDFHost 未重启），跳过 UAC 注入");
                tap_log("XIAOMI HID TAP resident gadget detected; skip UAC injection");
            }
        }
        // 等待期间 WUDFHost 换了进程：手里的 pid 已过期，注入/附着都不做，下一轮按新 pid 重来
        if host_changed {
            attach = AttachState::default();
            special_keys::set_hid_tap_ready(false);
            drop(listener);
            continue;
        }

        // 每个 HostPid 只请求一次 UAC 注入；UAC 被拒或连续失败后不再重试，
        // 避免每 2s 重弹一次系统授权窗口。重试入口：HostPid 变化（遥控器重连）
        // 或重启应用/桥接（hub 线程重建）。正在退出时也不申请：探测因停止而中断
        // 不是"没等到"，否则退出途中还会弹一次授权。
        if client.is_none() && attach.is_unconfirmed() && !stop.load(Ordering::SeqCst) {
            match launch_elevated_injector(pid) {
                Ok(true) => {
                    attach.on_injection_requested();
                    injection_fail_count = 0;
                    emit_message(
                        &app,
                        &format!("已请求注入 WUDFHost pid={pid}（若弹出 UAC 请允许）"),
                    );
                    tap_log(&format!("XIAOMI HID TAP injection requested pid={pid}"));
                }
                Ok(false) => {
                    attach.on_injection_requested();
                    emit_message(
                        &app,
                        "UAC 注入被拒绝，返回/音量键将无效；Windows 原生音量仍可用。重连遥控器或重启本软件后可再次授权",
                    );
                    tap_log("XIAOMI HID TAP UAC declined; skip until host pid changes");
                    drop(listener);
                    sleep_interruptible(&stop, retry);
                    continue;
                }
                Err(e) => {
                    injection_fail_count += 1;
                    tap_log(&format!(
                        "XIAOMI HID TAP injection error (attempt {injection_fail_count}): {e}"
                    ));
                    if injection_fail_count >= 3 {
                        attach.on_injection_requested();
                        injection_fail_count = 0;
                        emit_message(
                            &app,
                            &format!(
                                "HID Tap 注入连续失败，已暂停重试：{e}。重连遥控器或重启本软件后可重试"
                            ),
                        );
                    } else {
                        emit_message(&app, &format!("HID Tap 注入失败({injection_fail_count}): {e}"));
                    }
                    drop(listener);
                    sleep_interruptible(&stop, retry);
                    continue;
                }
            }
        }

        // 对齐 Python：accept 超时则 continue，保留注入/驻留标记
        // （探测期已连上驻留 Gadget 则直接进入附着态，不再等待）
        if client.is_none() {
            client = wait_for_client(&listener, &stop, pid, ATTACH_WAIT, &mut host_changed);
        }

        let Some(mut stream) = client else {
            if host_changed {
                attach = AttachState::default();
                special_keys::set_hid_tap_ready(false);
            }
            // 超时：不重置标记，下一轮继续 listen（Gadget 可能仍在连）
            drop(listener);
            continue;
        };

        let peer = stream
            .peer_addr()
            .map(|a| a.to_string())
            .unwrap_or_else(|_| "?".to_string());
        emit_message(
            &app,
            &format!("HID Tap 已附着 pid={pid}，请按返回/音量键验证"),
        );
        tap_log(&format!(
            "XIAOMI HID TAP ATTACHED pid={pid} peer={peer} awaiting_io=true forwarded={}",
            FORWARDED.len()
        ));
        let attached_at = Instant::now();
        arm_input_grace();

        let mut buffer = Vec::new();
        let mut last_heartbeat = Instant::now();
        let mut io_announced = false;
        let mut tmp = [0u8; 65536];

        while !stop.load(Ordering::SeqCst) {
            if find_rc003_hidogatt_host_pid() != Some(pid) {
                tap_log(&format!("XIAOMI HID TAP HOST CHANGED old_pid={pid}"));
                attach = AttachState::default();
                special_keys::set_hid_tap_ready(false);
                break;
            }

            match stream.read(&mut tmp) {
                Ok(0) => {
                    // 诊断：断开时若还有排队的连接，说明 Gadget 一次发了多个 connect。
                    // 实测每次启动首个连接约 100ms 就断，疑似就是这个原因，记下来取证。
                    if let Ok(Some(extra)) = accept_pending(&listener) {
                        let extra_peer = extra
                            .peer_addr()
                            .map(|a| a.to_string())
                            .unwrap_or_default();
                        tap_log(&format!(
                            "XIAOMI HID TAP extra queued connection on disconnect peer={extra_peer}"
                        ));
                    }
                    tap_log(&format!(
                        "XIAOMI HID TAP client disconnected after_ms={}",
                        attached_at.elapsed().as_millis()
                    ));
                    break;
                }
                Ok(n) => {
                    buffer.extend_from_slice(&tmp[..n]);
                    while let Some(pos) = buffer.iter().position(|&b| b == b'\n') {
                        let line = buffer.drain(..=pos).collect::<Vec<u8>>();
                        let line = &line[..line.len().saturating_sub(1)];
                        if let Ok(text) = std::str::from_utf8(line) {
                            if let Ok(msg) = serde_json::from_str::<HubMessage>(text) {
                                match msg.kind.as_str() {
                                    "heartbeat" | "ready" => {
                                        last_heartbeat = Instant::now();
                                        if msg.kind == "ready" && !io_announced {
                                            emit_message(
                                                &app,
                                                "HID Tap Gadget 已就绪（等待按键 IO）",
                                            );
                                        }
                                    }
                                    "gatt_read" => {
                                        if let Some(data) = decode_hex(msg.raw.trim()) {
                                            if !data.is_empty() {
                                                if !io_announced {
                                                    io_announced = true;
                                                    special_keys::set_hid_tap_ready(true);
                                                    arm_input_grace();
                                                    emit_message(
                                                        &app,
                                                        "HID Tap 就绪：返回/音量信号可捕获",
                                                    );
                                                    tap_log(&format!(
                                                        "XIAOMI HID TAP READY pid={pid} io_verified=true"
                                                    ));
                                                }
                                                let gate = Arc::clone(&gate_slot.lock());
                                                handle_ioctl(&app, &gate, &active, &data);
                                            }
                                        }
                                    }
                                    "error" => {
                                        tap_log(&format!(
                                            "XIAOMI HID TAP hook_error={}",
                                            msg.message
                                        ));
                                        emit_message(
                                            &app,
                                            &format!("HID Tap 钩子错误: {}", msg.message),
                                        );
                                    }
                                    "erase_error" => {
                                        // Gadget 在 onLeave 里改缓冲本来就拦不住原生键（内核在
                                        // 调用返回前已拷走报告），这条只说明写入它自己那份
                                        // 副本失败。没有它原生键同样会漏进 Windows，拦截靠
                                        // LL hook 的相关窗口；这里仅记录。
                                        log::warn!(
                                            "XIAOMI HID TAP erase_error={}",
                                            msg.message
                                        );
                                        tap_log(&format!(
                                            "XIAOMI HID TAP erase_error={}",
                                            msg.message
                                        ));
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut => {}
                Err(e) => {
                    tap_log(&format!("XIAOMI HID TAP recv: {e}"));
                    break;
                }
            }

            if last_heartbeat.elapsed() >= heartbeat_timeout {
                tap_log(&format!("XIAOMI HID TAP UNHEALTHY pid={pid}"));
                emit_message(&app, "HID Tap 心跳超时，重新注入");
                attach = AttachState::default();
                special_keys::set_hid_tap_ready(false);
                break;
            }
        }

        release_active(&active);
        drop(listener);
        if !stop.load(Ordering::SeqCst) {
            sleep_interruptible(&stop, Duration::from_millis(400));
        }
    }

    special_keys::set_hid_tap_ready(false);
    tap_log("XIAOMI HID TAP hub loop exit");
}

fn release_active(active: &Mutex<HashSet<u16>>) {
    active.lock().clear();
}

fn handle_ioctl(
    app: &AppHandle,
    gate: &KeyEmitGate,
    active: &Mutex<HashSet<u16>>,
    data: &[u8],
) {
    let Some(payload) = decode_rc003_ioctl_output(data) else {
        return;
    };
    let usages = payload_usages(payload);
    if usages.contains(&0x003E) {
        // 仅记录，不再映射：Mic 的真实边沿由 ATVV control 0x04/0x00 唯一驱动。
        // Gadget 的擦除拦不住这个 F5（内核在调用返回前已拷走报告），它会照常
        // 到达键盘栈，由 special_keys 的 LL hook 关联 ATVV 信号后吞掉。
        tap_log("XIAOMI HID TAP native voice F5 usage=0x003E not_blocked_at_device_level");
    }
    let forwarded: HashSet<u16> = FORWARDED.iter().copied().collect();
    let next: HashSet<u16> = usages
        .into_iter()
        .filter(|u| forwarded.contains(u))
        .collect();

    let mut guard = active.lock();
    if next == *guard {
        return;
    }
    // 冷静期内只同步状态，避免附着抖动当成真实按键注入
    if in_input_grace() {
        *guard = next;
        return;
    }
    let pressed: Vec<u16> = next.difference(&guard).copied().collect();
    let released: Vec<u16> = guard.difference(&next).copied().collect();
    *guard = next;
    drop(guard);

    for usage in pressed {
        let btn = XiaomiButton::from_hid_usage(usage);
        let id = btn.to_button_id();
        if id == "unknown" {
            continue;
        }
        // gate 挡住 = 短窗重复边沿：不偷偷注入，保持日志与行为一致
        if !gate.try_emit(id) {
            continue;
        }
        emit_key_and_map(app, id, button_label(id), true);
        tap_log(&format!(
            "XIAOMI HID TAP key={id} usage=0x{usage:04X} down raw={}",
            encode_hex(data)
        ));
    }
    for usage in released {
        let btn = XiaomiButton::from_hid_usage(usage);
        let id = btn.to_button_id();
        if id == "unknown" {
            continue;
        }
        emit_key_and_map(app, id, button_label(id), false);
        tap_log(&format!("XIAOMI HID TAP key={id} usage=0x{usage:04X} up"));
    }
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if s.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let hi = from_hex_digit(bytes[i])?;
        let lo = from_hex_digit(bytes[i + 1])?;
        out.push((hi << 4) | lo);
        i += 2;
    }
    Some(out)
}

fn from_hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn encode_hex(data: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(data.len() * 2);
    for &b in data {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0xf) as usize] as char);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::{accept_pending, AttachState};
    use std::net::TcpListener;

    #[test]
    fn resident_gadget_is_never_injected_again() {
        // 首次见到这个 HostPid：先探测，探测不到才注入
        let mut state = AttachState::default();
        assert_eq!(state.sync_host(3408), None);
        assert!(state.is_unconfirmed());
        // 探测期 Gadget 敲了门：它确实驻留着
        state.on_resident_detected();
        assert!(
            !state.is_unconfirmed(),
            "之后断线重连也不能再申请注入"
        );
        assert_eq!(state.sync_host(3408), None);
        assert!(!state.is_unconfirmed());
    }

    #[test]
    fn injection_requested_stops_repeated_uac() {
        // 电脑重启后确实没有 Gadget：注入一次之后不再重复弹窗，只等它连上来
        let mut state = AttachState::default();
        assert_eq!(state.sync_host(3408), None);
        assert!(state.is_unconfirmed());
        state.on_injection_requested();
        assert!(!state.is_unconfirmed());
    }

    #[test]
    fn host_pid_change_forgets_everything() {
        // WUDFHost 重启：驻留的 Gadget 随之消失，新进程要重新探测/注入
        let mut state = AttachState::default();
        assert_eq!(state.sync_host(3408), None);
        state.on_resident_detected();
        assert_eq!(state.sync_host(5000), Some(3408));
        assert!(state.is_unconfirmed());
    }

    #[test]
    fn accept_pending_is_none_without_a_queued_connection() {
        // 截止后的补收和断开时的诊断都靠它在没有连接时安静返回，不能报错或阻塞
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        assert!(matches!(accept_pending(&listener), Ok(None)));
    }
}
