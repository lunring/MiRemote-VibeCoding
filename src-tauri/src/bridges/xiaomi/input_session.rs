//! 小米输入会话 — 对齐 Python `XiaomiGattHidSession` + ATVV Control
//!
//! - 返回键：HID usage `0xF1`（Windows kbdhid 丢弃）→ GATT HID Report
//! - 音量±：HID usage `0x80`/`0x81`（GATT）或由上层 VK 并行兜底
//! - 语音键：ATVV Control opcode `0x08`/`0x04`/`0x00`

use crate::bridges::xiaomi::ble_bridge::XiaomiButton;
use crate::bridges::xiaomi::connect::{mark_atvv_subscribed, reset_atvv_subscribed, XiaomiRuntime};
use crate::bridges::xiaomi::key_log::{
    button_label, emit_key_and_map, emit_key_phase, emit_message, KeyEmitGate,
};
use crate::bridges::xiaomi::key_mapping;
use crate::config::manager::{ConfigManager, TriggerMode};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};

const HID_SERVICE: u128 = 0x00001812_0000_1000_8000_00805f9b34fb;
const HID_REPORT: u128 = 0x00002a4d_0000_1000_8000_00805f9b34fb;
const HID_REPORT_REFERENCE: u128 = 0x00002908_0000_1000_8000_00805f9b34fb;
const HID_CONTROL_POINT: u128 = 0x00002a4c_0000_1000_8000_00805f9b34fb;
const HID_PROTOCOL_MODE: u128 = 0x00002a4e_0000_1000_8000_00805f9b34fb;

const ATVV_SERVICE: u128 = 0xab5e0001_5a21_4f05_bc7d_af01f617b664;
const ATVV_TX: u128 = 0xab5e0002_5a21_4f05_bc7d_af01f617b664;
const ATVV_AUDIO: u128 = 0xab5e0003_5a21_4f05_bc7d_af01f617b664;
const ATVV_CONTROL: u128 = 0xab5e0004_5a21_4f05_bc7d_af01f617b664;

/// 标准 BLE Battery Service / Battery Level
const BATTERY_SERVICE: u128 = 0x0000180f_0000_1000_8000_00805f9b34fb;
const BATTERY_LEVEL: u128 = 0x00002a19_0000_1000_8000_00805f9b34fb;

const GET_CAPS_V10: [u8; 6] = [0x0A, 0x01, 0x00, 0x00, 0x03, 0x03];

/// 解析 RC003 HID 报告（对齐 Python `handle_direct_hid_report` / `decode_rc003_ioctl_output`）
pub fn parse_hid_usages(payload: &[u8]) -> HashSet<u16> {
    let mut usages = HashSet::new();
    let data: &[u8] = if payload.len() == 9 && payload.starts_with(&[0x01, 0x00, 0x00]) {
        // HidOverGatt IOCTL：3 字节前缀 + 6 字节 usages
        &payload[3..]
    } else if payload.len() == 7 && payload[0] == 1 {
        // 带 report id=1 前缀
        &payload[1..]
    } else if payload.len() >= 6 && payload.len() % 2 == 0 {
        payload
    } else if payload.len() > 6 && (payload.len() - 1) % 2 == 0 && payload[0] <= 0x0F {
        // 其它小 report id 前缀
        &payload[1..]
    } else {
        payload
    };

    if data.is_empty() || data.len() % 2 != 0 {
        return usages;
    }
    for chunk in data.chunks_exact(2) {
        let usage = u16::from_le_bytes([chunk[0], chunk[1]]);
        if usage != 0 {
            usages.insert(usage);
        }
    }
    usages
}

/// 启动 GATT HID + ATVV（阻塞直到 stop）。任一通道成功即可。
pub fn run_input_session(
    app: AppHandle,
    address_u64: u64,
    atvv_interface_id: String,
    runtime: Arc<XiaomiRuntime>,
    gate: Arc<KeyEmitGate>,
    session_gen: u64,
) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        windows_run_input_session(app, address_u64, atvv_interface_id, runtime, gate, session_gen)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (app, address_u64, atvv_interface_id, runtime, gate, session_gen);
        Err("仅支持 Windows".into())
    }
}

/// mark_connecting 之后、会话判定完成之前的任何早退都必须复位 TV gate，
/// 否则 `connecting` 永远为 true，TV 键被屏蔽到下一次成功连接。
#[cfg(target_os = "windows")]
struct TvGateArmed;

#[cfg(target_os = "windows")]
impl TvGateArmed {
    /// 会话已进入主循环（早退窗口结束），解除保护
    fn disarmed(self) {}
}

#[cfg(target_os = "windows")]
impl Drop for TvGateArmed {
    fn drop(&mut self) {
        crate::bridges::xiaomi::tv_gate::reset();
    }
}

#[cfg(target_os = "windows")]
fn windows_run_input_session(
    app: AppHandle,
    address_u64: u64,
    atvv_interface_id: String,
    runtime: Arc<XiaomiRuntime>,
    gate: Arc<KeyEmitGate>,
    session_gen: u64,
) -> Result<(), String> {
    use windows::core::GUID;
    use windows::Devices::Bluetooth::GenericAttributeProfile::{
        GattCharacteristic, GattCommunicationStatus, GattDeviceService,
    };
    use windows::Devices::Bluetooth::{BluetoothCacheMode, BluetoothConnectionStatus, BluetoothLEDevice};
    use windows::Foundation::TypedEventHandler;
    use crate::bridges::xiaomi::tv_gate;
    use crate::bridges::xiaomi::voice_pcm;
    use crate::config::manager::ConfigManager;
    use tauri::Manager;

    tv_gate::mark_connecting();
    let tv_gate_guard = TvGateArmed;
    reset_atvv_subscribed();

    // 会话代数：由 start_key_logger 在每次连接时分配并递增，断连回调也会递增。
    // 本线程在代数变化时退出，保证断线重连后旧线程不会无限存活。
    let my_gen = session_gen;

    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(
            None,
            windows::Win32::System::Com::COINIT_MULTITHREADED,
        );
    }

    let cfg = app
        .try_state::<ConfigManager>()
        .and_then(|m| m.get_device_config("xiaomi").ok());
    let gain_db = cfg.as_ref().map(|c| c.gain_db).unwrap_or(10.0);
    let tv_delay = cfg
        .as_ref()
        .map(|c| c.tv_action_ready_delay)
        .unwrap_or(2.0);

    let device = BluetoothLEDevice::FromBluetoothAddressAsync(address_u64)
        .map_err(|e| format!("input session open: {e}"))?
        .get()
        .map_err(|e| format!("input session get: {e}"))?;

    // 唤醒窗口竞态：长时间闲置的遥控器被按键唤醒后，FromBluetoothAddressAsync
    // 打开成功但链路仍在建立中，此刻读 ConnectionStatus 会合法地报 Disconnected。
    // 旧逻辑单次判定即 Err，白白多等一轮重连（用户感知为"第二次按键才生效"）。
    // 这里等待至多 ~2.6s 让链路就绪；状态读取失败则放行，交由后续服务发现验证。
    let mut link_ready = false;
    for attempt in 0..13 {
        match device.ConnectionStatus() {
            Ok(BluetoothConnectionStatus::Connected) => {
                link_ready = true;
                if attempt > 0 {
                    log::info!("XIAOMI input session: link became ready after {attempt} polls");
                }
                break;
            }
            Ok(_) => std::thread::sleep(Duration::from_millis(200)),
            Err(e) => {
                log::warn!("XIAOMI input session: read ConnectionStatus failed ({e}); proceed");
                link_ready = true;
                break;
            }
        }
    }
    if !link_ready {
        return Err("遥控器尚未就绪（唤醒等待超时）".into());
    }

    let runtime_conn = Arc::clone(&runtime);
    let conn_token = device
        .ConnectionStatusChanged(&TypedEventHandler::new(
            move |sender: &Option<BluetoothLEDevice>, _args| {
                if let Some(dev) = sender {
                    if let Ok(status) = dev.ConnectionStatus() {
                        if status == BluetoothConnectionStatus::Disconnected {
                            log::warn!("Xiaomi remote disconnected (input session)");
                            runtime_conn.running.store(false, Ordering::SeqCst);
                            // 递增会话代数：本代数的 input-session / vk-poll /
                            // raw-mapping 线程随即退出并执行清理（含释放粘住的语音快捷键）
                            runtime_conn.session_gen.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                }
                Ok(())
            },
        ))
        .map_err(|e| format!("ConnectionStatusChanged: {e}"))?;

    runtime.running.store(true, Ordering::SeqCst);

    let services = device
        .GetGattServicesWithCacheModeAsync(BluetoothCacheMode::Uncached)
        .map_err(|e| e.to_string())?
        .get()
        .map_err(|e| e.to_string())?;
    if services.Status().ok() != Some(GattCommunicationStatus::Success) {
        return Err("GATT 服务发现失败".into());
    }
    let services = services.Services().map_err(|e| e.to_string())?;
    let count = services.Size().map_err(|e| e.to_string())?;

    let hid_guid = GUID::from_u128(HID_SERVICE);
    let atvv_guid = GUID::from_u128(ATVV_SERVICE);
    let battery_guid = GUID::from_u128(BATTERY_SERVICE);
    let report_guid = GUID::from_u128(HID_REPORT);
    let report_ref_guid = GUID::from_u128(HID_REPORT_REFERENCE);
    let protocol_guid = GUID::from_u128(HID_PROTOCOL_MODE);
    let control_point_guid = GUID::from_u128(HID_CONTROL_POINT);

    let mut hid_service: Option<GattDeviceService> = None;
    let mut atvv_service: Option<GattDeviceService> = None;
    let mut battery_service: Option<GattDeviceService> = None;
    for i in 0..count {
        let svc = services.GetAt(i).map_err(|e| e.to_string())?;
        let uuid = svc.Uuid().map_err(|e| e.to_string())?;
        if uuid == hid_guid {
            hid_service = Some(svc);
        } else if uuid == atvv_guid {
            atvv_service = Some(svc);
        } else if uuid == battery_guid {
            battery_service = Some(svc);
        }
    }

    let active_usages: Arc<Mutex<HashSet<u16>>> = Arc::new(Mutex::new(HashSet::new()));
    let mut tokens: Vec<(
        GattCharacteristic,
        windows::Foundation::EventRegistrationToken,
    )> = Vec::new();
    let mut hid_ok = false;
    let mut atvv_ok = false;

    // 默认跳过 GATT HID：Windows Microsoft HID 独占时 Open/CCCD 会抢占设备，
    // 导致原生音量失效且又收不到报告。生产路径用 HID Tap（对齐 Python 注释）。
    // 仅当显式设置 REMOTE_BRIDGE_XIAOMI_FORCE_GATT_HID=1 时尝试（Windows HID 关闭时的 fallback）。
    let force_gatt_hid = std::env::var("REMOTE_BRIDGE_XIAOMI_FORCE_GATT_HID")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);

    if force_gatt_hid {
        if let Some(hid) = hid_service.as_ref() {
            try_subscribe_gatt_hid(
                &app,
                hid,
                &gate,
                &active_usages,
                &mut tokens,
                &mut hid_ok,
                protocol_guid,
                control_point_guid,
                report_guid,
                report_ref_guid,
            );
        } else {
            log::warn!("FORCE_GATT_HID set but HID service not found");
        }
    } else {
        log::info!(
            "Skip GATT HID open (use HID Tap for back/volume); set \
             REMOTE_BRIDGE_XIAOMI_FORCE_GATT_HID=1 only if Windows HID is disabled"
        );
        emit_message(
            &app,
            "跳过 GATT HID（避免抢占 Windows 音量；返回/音量走 HID Tap）",
        );
    }

    // ---- ATVV Control：语音键（对齐 v1.3.3：FromId 优先，再地址路径）----
    let mut last_atvv_fail: Option<AtvvFailReason> = None;
    for attempt in 0..8 {
        if atvv_ok {
            break;
        }
        if attempt > 0 {
            log::info!("ATVV subscribe retry attempt={attempt}");
            std::thread::sleep(Duration::from_millis(500));
        }

        // 1) 发现阶段 AQS 接口 FromId（连接时已 Open 过，成功率最高）
        if !atvv_interface_id.is_empty() {
            match subscribe_atvv_from_interface(
                &app,
                &atvv_interface_id,
                &gate,
                &mut tokens,
                gain_db,
            ) {
                Ok(true) => {
                    atvv_ok = true;
                    emit_message(&app, "ATVV 语音键/音频已订阅（FromId）");
                }
                Ok(false) => {
                    let reason = AtvvFailReason::chars_incomplete();
                    log_atvv_fail("FromId", &reason, attempt);
                    last_atvv_fail = Some(reason);
                }
                Err(e) => {
                    let reason = AtvvFailReason::from_error(&e);
                    log_atvv_fail("FromId", &reason, attempt);
                    if attempt == 0 {
                        emit_message(
                            &app,
                            &format!("ATVV FromId 失败，回退地址打开: {}", reason.label),
                        );
                    }
                    last_atvv_fail = Some(reason);
                }
            }
        }

        // 2) 回退：设备枚举到的 ATVV 服务（地址路径）
        if !atvv_ok {
            if let Some(atvv) = atvv_service.as_ref() {
                match subscribe_atvv_service(&app, atvv, &gate, &mut tokens, gain_db) {
                    Ok(true) => {
                        atvv_ok = true;
                        emit_message(&app, "ATVV 语音键/音频已订阅");
                    }
                    Ok(false) => {
                        let reason = AtvvFailReason::chars_incomplete();
                        log_atvv_fail("address-path", &reason, attempt);
                        last_atvv_fail = Some(reason);
                    }
                    Err(e) => {
                        let reason = AtvvFailReason::from_error(&e);
                        log_atvv_fail("address-path", &reason, attempt);
                        last_atvv_fail = Some(reason);
                    }
                }
            } else if atvv_interface_id.is_empty() {
                let reason = AtvvFailReason::service_missing();
                log_atvv_fail("address-path", &reason, attempt);
                last_atvv_fail = Some(reason);
            }
        }
    }

    if atvv_ok {
        mark_atvv_subscribed(true);
        log::info!("ATVV subscribe ok after diagnostics");
    }

    // ---- Battery Level（0x180F / 0x2A19）----
    // 与 ATVV 解耦：语音通道失败时仍应能显示电量
    let mut battery_ch: Option<GattCharacteristic> = None;
    let mut last_battery: Option<u8> = None;
    if let Some(batt) = battery_service.as_ref() {
        match setup_battery_monitor(&app, batt, &mut tokens) {
            Ok(ch) => {
                if let Some(level) = read_battery_level(&ch) {
                    publish_battery(&app, level, &mut last_battery, true);
                }
                battery_ch = Some(ch);
            }
            Err(e) => {
                log::warn!("XIAOMI BATTERY setup failed: {e}");
                emit_message(&app, &format!("电量读取失败: {e}"));
            }
        }
    } else {
        log::info!("XIAOMI BATTERY service 0x180F not found on device");
    }

    if !atvv_ok {
        if battery_ch.is_none() {
            tv_gate::reset();
            return Err(
                "无法订阅 ATVV 通知（语音键依赖 ATVV；返回/音量依赖 HID Tap）".into(),
            );
        }
        log::warn!("ATVV subscribe failed; continuing for battery monitor");
        let reason = last_atvv_fail.unwrap_or_else(AtvvFailReason::unknown);
        log::warn!(
            "ATVV FAIL code={} recoverable={} hint={}",
            reason.code,
            reason.recoverable,
            reason.hint
        );
        emit_message(
            &app,
            &format!(
                "ATVV 不可用：{}（{}；电量仍会刷新；{}）",
                reason.label,
                reason.code,
                if reason.recoverable {
                    "将后台重试，或请重连"
                } else {
                    "请重连遥控器"
                }
            ),
        );
        crate::bridges::xiaomi::conflict_guard::notify_atvv_failed(&format!(
            "{} ({})",
            reason.label, reason.code
        ));
    }

    let mode = match (hid_ok, atvv_ok) {
        (true, true) => "GATT HID+ATVV",
        (true, false) => "GATT HID",
        (false, true) => "ATVV（语音+音频）",
        _ if battery_ch.is_some() => "Battery",
        _ => "GATT",
    };
    emit_message(&app, &format!("输入会话已启动 ({mode})"));
    log::info!(
        "Input session running mode={mode} atvv={atvv_ok} battery={} subscriptions={}",
        battery_ch.is_some(),
        tokens.len()
    );
    if atvv_ok {
        tv_gate::mark_ready(Duration::from_secs_f32(tv_delay.max(0.0)));
        // 同步预热一次；失败则后台继续重试
        if let Err(e) = voice_pcm::ensure_started() {
            log::warn!("VB-CABLE PCM not ready yet: {e}");
            emit_message(
                &app,
                &format!("语音音频：VB-CABLE 未就绪（{e}）；快捷键仍可用"),
            );
            voice_pcm::warmup_async();
        }
    } else if battery_ch.is_some() {
        tv_gate::mark_ready(Duration::from_secs_f32(tv_delay.max(0.0)));
    }

    crate::bridges::xiaomi::key_mapping::set_input_session_active(true);
    // 早退窗口结束：此后 tv_gate 由 mark_ready / 正常退出路径管理
    tv_gate_guard.disarmed();

    let mut since_batt = Instant::now();
    let mut since_pcm_warm = Instant::now();
    let mut since_atvv_retry = Instant::now();
    // 链路状态轮询:断链回调可能在系统睡眠/唤醒期间丢失,轮询兜底。
    // 仅状态变化时记录,断链时走与回调相同的清理路径。
    let mut last_link_poll = Instant::now();
    let mut last_link_connected: Option<bool> = None;
    while !runtime.should_stop() && runtime.session_gen.load(Ordering::SeqCst) == my_gen {
        std::thread::sleep(Duration::from_millis(200));
        if last_link_poll.elapsed() >= Duration::from_secs(1) {
            last_link_poll = Instant::now();
            if let Ok(status) = device.ConnectionStatus() {
                let connected = status == BluetoothConnectionStatus::Connected;
                if last_link_connected != Some(connected) {
                    log::info!(
                        "XIAOMI input session: BLE link {}",
                        if connected { "Connected" } else { "Disconnected" }
                    );
                    last_link_connected = Some(connected);
                    if !connected {
                        log::warn!(
                            "XIAOMI input session: link lost detected by poll; end session for reconnect"
                        );
                        runtime.running.store(false, Ordering::SeqCst);
                        runtime.session_gen.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }
        }
        // 语音会话看门狗：遥控器 MIC OFF(0x00) 因 BLE 掉包丢失时，
        // 组合键会一直卡在按住状态且下次按下被 remote_pressed 去重吞掉。
        // 按下后 5s 内既无音频也无 ATVV 控制包 → 强制走一次正常释放。
        check_voice_watchdog(&app, &gate);
        if !atvv_ok && since_atvv_retry.elapsed() >= Duration::from_secs(3) {
            since_atvv_retry = Instant::now();
            if let Some(atvv) = atvv_service.as_ref() {
                match subscribe_atvv_service(&app, atvv, &gate, &mut tokens, gain_db) {
                    Ok(true) => {
                        atvv_ok = true;
                        mark_atvv_subscribed(true);
                        emit_message(&app, "ATVV 语音键/音频已订阅（后台重试成功）");
                        log::info!("ATVV subscribe recovered on periodic retry");
                        tv_gate::mark_ready(Duration::from_secs_f32(tv_delay.max(0.0)));
                        if let Err(e) = voice_pcm::ensure_started() {
                            log::warn!("VB-CABLE PCM not ready after ATVV retry: {e}");
                            voice_pcm::warmup_async();
                        }
                    }
                    Ok(false) => {
                        log::debug!(
                            "ATVV periodic retry: {}",
                            AtvvFailReason::chars_incomplete().code
                        );
                    }
                    Err(e) => {
                        let reason = AtvvFailReason::from_error(&e);
                        log::debug!(
                            "ATVV periodic retry still failing code={} raw={e}",
                            reason.code
                        );
                    }
                }
            }
        }
        // 会话中保持 PCM 通路预热（路由重启后自动恢复）
        if atvv_ok
            && !voice_pcm::is_ready()
            && since_pcm_warm.elapsed() >= Duration::from_secs(2)
        {
            since_pcm_warm = Instant::now();
            voice_pcm::warmup_async();
        }
        if let Some(ch) = battery_ch.as_ref() {
            // 首次已读；之后每 45s 轮询，并在启动后 3s 再读一次（提高 UI 首次可见性）
            let due = since_batt.elapsed() >= Duration::from_secs(45)
                || (last_battery.is_none() && since_batt.elapsed() >= Duration::from_secs(3));
            if due {
                since_batt = Instant::now();
                if let Some(level) = read_battery_level(ch) {
                    publish_battery(&app, level, &mut last_battery, false);
                }
            }
        }
    }

    voice_pcm::stop();
    crate::bridges::xiaomi::key_mapping::set_input_session_active(false);
    tv_gate::reset();
    mark_atvv_subscribed(false);
    let _ = device.RemoveConnectionStatusChanged(conn_token);
    runtime.running.store(false, Ordering::SeqCst);
    for (ch, token) in tokens {
        let _ = ch.RemoveValueChanged(token);
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn publish_battery(app: &AppHandle, level: u8, last: &mut Option<u8>, force_log: bool) {
    use crate::bridges::{BridgeState, BridgeType};
    use tauri::Manager;

    let changed = last.map(|v| v != level).unwrap_or(true);
    *last = Some(level);
    if let Some(state) = app.try_state::<BridgeState>() {
        state.update_device_info(BridgeType::Xiaomi, None, None, Some(level));
    }
    if force_log || changed {
        emit_message(app, &format!("电量 {level}%"));
        log::info!("XIAOMI BATTERY level={level}%");
    }
}

#[cfg(target_os = "windows")]
fn setup_battery_monitor(
    app: &AppHandle,
    service: &windows::Devices::Bluetooth::GenericAttributeProfile::GattDeviceService,
    tokens: &mut Vec<(
        windows::Devices::Bluetooth::GenericAttributeProfile::GattCharacteristic,
        windows::Foundation::EventRegistrationToken,
    )>,
) -> Result<
    windows::Devices::Bluetooth::GenericAttributeProfile::GattCharacteristic,
    String,
> {
    use windows::core::GUID;
    use windows::Devices::Bluetooth::BluetoothCacheMode;
    use windows::Devices::Bluetooth::GenericAttributeProfile::{
        GattCharacteristic, GattClientCharacteristicConfigurationDescriptorValue,
        GattCommunicationStatus, GattOpenStatus, GattSharingMode,
    };
    use windows::Foundation::TypedEventHandler;
    use windows::Storage::Streams::DataReader;
    use tauri::Manager;

    match service.OpenAsync(GattSharingMode::SharedReadOnly) {
        Ok(op) => match op.get() {
            Ok(status)
                if status == GattOpenStatus::Success
                    || status == GattOpenStatus::AlreadyOpened => {}
            Ok(status) => log::warn!("XIAOMI BATTERY OpenAsync status={status:?}"),
            Err(e) => log::warn!("XIAOMI BATTERY OpenAsync: {e}"),
        },
        Err(e) => log::warn!("XIAOMI BATTERY OpenAsync unavailable: {e}"),
    }

    let level_guid = GUID::from_u128(BATTERY_LEVEL);
    let result = service
        .GetCharacteristicsForUuidWithCacheModeAsync(level_guid, BluetoothCacheMode::Uncached)
        .map_err(|e| format!("Battery GetCharacteristics: {e}"))?
        .get()
        .map_err(|e| format!("Battery GetCharacteristics get: {e}"))?;
    if result.Status().ok() != Some(GattCommunicationStatus::Success) {
        return Err(format!("Battery characteristics status={:?}", result.Status()));
    }
    let chars = result
        .Characteristics()
        .map_err(|e| format!("Battery Characteristics: {e}"))?;
    if chars.Size().unwrap_or(0) == 0 {
        return Err("Battery Level characteristic missing".into());
    }
    let ch = chars
        .GetAt(0)
        .map_err(|e| format!("Battery GetAt: {e}"))?;

    // 通知：电量变化时刷新 UI（可选，失败仍可轮询读）
    let app2 = app.clone();
    let handler = TypedEventHandler::new(
        move |_sender: &Option<GattCharacteristic>,
              args: &Option<
            windows::Devices::Bluetooth::GenericAttributeProfile::GattValueChangedEventArgs,
        >| {
            if let Some(args) = args {
                if let Ok(buf) = args.CharacteristicValue() {
                    if let Ok(reader) = DataReader::FromBuffer(&buf) {
                        let len = reader.UnconsumedBufferLength().unwrap_or(0);
                        if len > 0 {
                            let mut data = [0u8; 1];
                            if reader.ReadBytes(&mut data).is_ok() {
                                let level = data[0].min(100);
                                if let Some(state) = app2.try_state::<crate::bridges::BridgeState>()
                                {
                                    state.update_device_info(
                                        crate::bridges::BridgeType::Xiaomi,
                                        None,
                                        None,
                                        Some(level),
                                    );
                                }
                                emit_message(&app2, &format!("电量 {level}%"));
                                log::info!("XIAOMI BATTERY notify level={level}%");
                            }
                        }
                    }
                }
            }
            Ok(())
        },
    );
    if let Ok(token) = ch.ValueChanged(&handler) {
        let cccd_ok = ch
            .WriteClientCharacteristicConfigurationDescriptorAsync(
                GattClientCharacteristicConfigurationDescriptorValue::Notify,
            )
            .and_then(|op| op.get())
            .map(|s| s == GattCommunicationStatus::Success)
            .unwrap_or(false);
        if cccd_ok {
            tokens.push((ch.clone(), token));
            log::info!("XIAOMI BATTERY notify subscribed");
        } else {
            let _ = ch.RemoveValueChanged(token);
            log::info!("XIAOMI BATTERY notify unsupported; will poll");
        }
    }

    Ok(ch)
}

#[cfg(target_os = "windows")]
fn read_battery_level(
    ch: &windows::Devices::Bluetooth::GenericAttributeProfile::GattCharacteristic,
) -> Option<u8> {
    use windows::Devices::Bluetooth::BluetoothCacheMode;
    use windows::Devices::Bluetooth::GenericAttributeProfile::GattCommunicationStatus;
    use windows::Storage::Streams::DataReader;

    let result = ch
        .ReadValueWithCacheModeAsync(BluetoothCacheMode::Uncached)
        .ok()?
        .get()
        .ok()?;
    if result.Status().ok() != Some(GattCommunicationStatus::Success) {
        return None;
    }
    let buf = result.Value().ok()?;
    let reader = DataReader::FromBuffer(&buf).ok()?;
    let len = reader.UnconsumedBufferLength().unwrap_or(0);
    if len == 0 {
        return None;
    }
    let mut data = [0u8; 1];
    reader.ReadBytes(&mut data).ok()?;
    Some(data[0].min(100))
}

/// Windows HID 关闭时的可选 GATT HID fallback（默认不调用）
#[cfg(target_os = "windows")]
fn try_subscribe_gatt_hid(
    app: &AppHandle,
    hid: &windows::Devices::Bluetooth::GenericAttributeProfile::GattDeviceService,
    gate: &Arc<KeyEmitGate>,
    active_usages: &Arc<Mutex<HashSet<u16>>>,
    tokens: &mut Vec<(
        windows::Devices::Bluetooth::GenericAttributeProfile::GattCharacteristic,
        windows::Foundation::EventRegistrationToken,
    )>,
    hid_ok: &mut bool,
    protocol_guid: windows::core::GUID,
    control_point_guid: windows::core::GUID,
    report_guid: windows::core::GUID,
    report_ref_guid: windows::core::GUID,
) {
    use windows::Devices::Bluetooth::GenericAttributeProfile::{
        GattCharacteristic, GattCharacteristicProperties,
        GattClientCharacteristicConfigurationDescriptorValue, GattCommunicationStatus,
        GattSharingMode,
    };
    use windows::Devices::Bluetooth::BluetoothCacheMode;
    use windows::Foundation::TypedEventHandler;
    use windows::Storage::Streams::DataReader;

    // 对齐 Python：只用 SharedReadOnly；绝不 SharedReadAndWrite（会抢占）
    if let Err(e) = hid
        .OpenAsync(GattSharingMode::SharedReadOnly)
        .and_then(|op| op.get())
    {
        log::warn!("HID DIRECT open SharedReadOnly failed: {e}");
        emit_message(app, "GATT HID 无法 SharedReadOnly（Windows HID 可能独占）");
        return;
    }

    match hid.GetCharacteristicsWithCacheModeAsync(BluetoothCacheMode::Uncached) {
        Ok(op) => match op.get() {
            Ok(chars_result)
                if chars_result.Status().ok() == Some(GattCommunicationStatus::Success) =>
            {
                if let Ok(chars) = chars_result.Characteristics() {
                    let n = chars.Size().unwrap_or(0);
                    for i in 0..n {
                        let Ok(ch) = chars.GetAt(i) else { continue };
                        let Ok(uuid) = ch.Uuid() else { continue };
                        let props = ch
                            .CharacteristicProperties()
                            .unwrap_or(GattCharacteristicProperties(0));

                        if uuid == protocol_guid
                            && (props.contains(GattCharacteristicProperties::Write)
                                || props.contains(
                                    GattCharacteristicProperties::WriteWithoutResponse,
                                ))
                        {
                            write_gatt_byte(&ch, 1, "protocol_report_mode");
                            continue;
                        }
                        if uuid == control_point_guid
                            && (props.contains(GattCharacteristicProperties::Write)
                                || props.contains(
                                    GattCharacteristicProperties::WriteWithoutResponse,
                                ))
                        {
                            write_gatt_byte(&ch, 1, "exit_suspend");
                            continue;
                        }

                        if uuid != report_guid {
                            continue;
                        }
                        let can_notify = props.contains(GattCharacteristicProperties::Notify)
                            || props.contains(GattCharacteristicProperties::Indicate);
                        if !can_notify {
                            continue;
                        }

                        let (report_id, report_type) =
                            read_report_reference(&ch, report_ref_guid);
                        if report_type != 0 && report_type != 1 {
                            continue;
                        }

                        let app2 = app.clone();
                        let usages2 = Arc::clone(active_usages);
                        let gate2 = Arc::clone(gate);
                        let handler = TypedEventHandler::new(
                            move |_sender: &Option<GattCharacteristic>,
                                  args: &Option<
                                windows::Devices::Bluetooth::GenericAttributeProfile::GattValueChangedEventArgs,
                            >| {
                                if let Some(args) = args {
                                    if let Ok(buf) = args.CharacteristicValue() {
                                        if let Ok(reader) = DataReader::FromBuffer(&buf) {
                                            let len = reader
                                                .UnconsumedBufferLength()
                                                .unwrap_or(0)
                                                as usize;
                                            let mut data = vec![0u8; len];
                                            let _ = reader.ReadBytes(&mut data);
                                            handle_hid_payload(
                                                &app2, &usages2, &gate2, &data,
                                            );
                                        }
                                    }
                                }
                                Ok(())
                            },
                        );

                        let cccd = if props.contains(GattCharacteristicProperties::Notify) {
                            GattClientCharacteristicConfigurationDescriptorValue::Notify
                        } else {
                            GattClientCharacteristicConfigurationDescriptorValue::Indicate
                        };

                        if let Ok(token) = ch.ValueChanged(&handler) {
                            match ch
                                .WriteClientCharacteristicConfigurationDescriptorAsync(cccd)
                                .and_then(|op| op.get())
                            {
                                Ok(status) if status == GattCommunicationStatus::Success => {
                                    tokens.push((ch.clone(), token));
                                    *hid_ok = true;
                                    log::info!(
                                        "Subscribed HID report id={report_id} type={report_type}"
                                    );
                                }
                                Ok(status) => {
                                    let _ = ch.RemoveValueChanged(token);
                                    log::warn!("HID CCCD write failed status={status:?}");
                                }
                                Err(e) => {
                                    let _ = ch.RemoveValueChanged(token);
                                    log::warn!("HID CCCD write error: {e}");
                                }
                            }
                        }
                    }
                }
                if !*hid_ok {
                    log::warn!("HID DIRECT unavailable no_input_reports");
                    let _ = hid.Close();
                }
            }
            Ok(_) => {
                log::warn!(
                    "HID DIRECT unavailable characteristics_status; windows_hid_active=true"
                );
                let _ = hid.Close();
            }
            Err(e) => log::warn!("HID GetCharacteristics failed: {e}"),
        },
        Err(e) => log::warn!("HID GetCharacteristicsAsync failed: {e}"),
    }
}

/// ATVV 订阅失败分类（写入日志 / UI；便于区分可自愈与需用户操作）
#[derive(Debug, Clone)]
struct AtvvFailReason {
    /// 机器可读：access_denied / unreachable / protocol_error / fromid_null / …
    code: &'static str,
    /// 短中文标签
    label: &'static str,
    /// 处理建议
    hint: &'static str,
    /// 后台重试/重连是否可能恢复
    recoverable: bool,
}

impl AtvvFailReason {
    fn unknown() -> Self {
        Self {
            code: "unknown",
            label: "未知错误",
            hint: "查看 app.log 中 ATVV FAIL 行",
            recoverable: true,
        }
    }

    fn service_missing() -> Self {
        Self {
            code: "service_missing",
            label: "设备上未发现 ATVV 服务",
            hint: "确认已配对小米 2 Pro，并靠近电脑后重连",
            recoverable: false,
        }
    }

    fn chars_incomplete() -> Self {
        Self {
            code: "chars_incomplete",
            label: "ATVV 特征不完整（缺 Control）",
            hint: "固件/缓存异常，尝试断开蓝牙后重连",
            recoverable: true,
        }
    }

    fn from_error(err: &str) -> Self {
        let lower = err.to_ascii_lowercase();
        // Windows GattCommunicationStatus: Success=0 Unreachable=1 ProtocolError=2 AccessDenied=3
        if err.contains("GattCommunicationStatus(3)")
            || lower.contains("accessdenied")
            || lower.contains("access denied")
        {
            return Self {
                code: "access_denied",
                label: "GATT 拒绝访问（特征被占用）",
                hint: "常见于 HID Tap/WUDFHost 抢占；软件会先停 Tap 再订、并后台重试",
                recoverable: true,
            };
        }
        if err.contains("GattCommunicationStatus(1)") || lower.contains("unreachable") {
            return Self {
                code: "unreachable",
                label: "遥控器 GATT 不可达",
                hint: "请靠近电脑、确认遥控器未休眠后重连",
                recoverable: true,
            };
        }
        if err.contains("GattCommunicationStatus(2)") || lower.contains("protocolerror") {
            return Self {
                code: "protocol_error",
                label: "GATT 协议错误",
                hint: "链路抖动；软件会重试，仍失败请重连",
                recoverable: true,
            };
        }
        if lower.contains("fromid") && (err.contains("0x00000000") || lower.contains("null") || err.contains("操作成功完成"))
        {
            return Self {
                code: "fromid_null",
                label: "FromId 返回空服务对象",
                hint: "接口路径失效或服务未就绪；会改走地址路径并重试",
                recoverable: true,
            };
        }
        if lower.contains("cccd") {
            return Self {
                code: "cccd_failed",
                label: "无法写入 Notify（CCCD）",
                hint: "通知订阅被拒，多与 AccessDenied 同类；后台会重试",
                recoverable: true,
            };
        }
        if lower.contains("getcharacteristics") {
            return Self {
                code: "get_chars_failed",
                label: "读取 ATVV 特征失败",
                hint: "见具体 GattCommunicationStatus；软件已做 Uncached→Cached 回退",
                recoverable: true,
            };
        }
        Self {
            code: "other",
            label: "ATVV 订阅失败",
            hint: "详见日志原文",
            recoverable: true,
        }
    }
}

fn log_atvv_fail(path: &str, reason: &AtvvFailReason, attempt: u32) {
    log::warn!(
        "ATVV FAIL path={path} attempt={attempt} code={} recoverable={} label={} hint={}",
        reason.code,
        reason.recoverable,
        reason.label,
        reason.hint
    );
}

#[cfg(target_os = "windows")]
fn describe_gatt_comm_status(
    status: Option<windows::Devices::Bluetooth::GenericAttributeProfile::GattCommunicationStatus>,
) -> &'static str {
    use windows::Devices::Bluetooth::GenericAttributeProfile::GattCommunicationStatus;
    match status {
        Some(GattCommunicationStatus::Success) => "Success(0)",
        Some(GattCommunicationStatus::Unreachable) => "Unreachable(1)=遥控器不可达",
        Some(GattCommunicationStatus::ProtocolError) => "ProtocolError(2)=协议错误",
        Some(GattCommunicationStatus::AccessDenied) => "AccessDenied(3)=特征被占用/拒绝访问",
        Some(_) => "UnknownStatus",
        None => "StatusUnavailable",
    }
}

#[cfg(target_os = "windows")]
fn subscribe_atvv_from_interface(
    app: &AppHandle,
    interface_id: &str,
    gate: &Arc<KeyEmitGate>,
    tokens: &mut Vec<(
        windows::Devices::Bluetooth::GenericAttributeProfile::GattCharacteristic,
        windows::Foundation::EventRegistrationToken,
    )>,
    gain_db: f32,
) -> Result<bool, String> {
    use windows::core::HSTRING;
    use windows::Devices::Bluetooth::GenericAttributeProfile::{
        GattDeviceService, GattSharingMode,
    };

    let id = HSTRING::from(interface_id);
    let service = GattDeviceService::FromIdAsync(&id)
        .map_err(|e| format!("ATVV FromIdAsync: {e}"))?
        .get()
        .map_err(|e| format!("ATVV FromId get: {e}"))?;

    // 对齐 v1.3.3：FromId 后显式 Open（SharedReadOnly 优先）
    let _ = service
        .OpenAsync(GattSharingMode::SharedReadOnly)
        .and_then(|op| op.get())
        .or_else(|_| {
            service
                .OpenAsync(GattSharingMode::SharedReadAndWrite)
                .and_then(|op| op.get())
        });

    subscribe_atvv_service(app, &service, gate, tokens, gain_db)
}

/// ATVV 语音会话共享状态
struct AtvvVoiceState {
    decoder: crate::bridges::xiaomi::adpcm_decoder::AdpcmDecoder,
    streaming: bool,
    pending: Vec<u8>,
    frame_size: usize,
    pending_sync: Option<(i32, i32)>,
    gain_db: f32,
    frames: u64,
    /// 遥控语音键当前是否按下
    remote_pressed: bool,
    /// 最近一次会话活动时间（按下边沿 / 音频包 / ATVV 控制包），看门狗依据
    session_activity: Option<Instant>,
}

/// 当前活跃的语音会话状态（subscribe_atvv_service 每次订阅时更新），
/// 供主循环里的看门狗跨订阅访问
#[cfg(target_os = "windows")]
static ACTIVE_VOICE_STATE: Mutex<Option<Arc<Mutex<AtvvVoiceState>>>> = Mutex::new(None);

/// 语音会话无活动（无音频包、无 ATVV 控制包）超过此时长即强制释放。
/// 正常说话期间 ATVV 以 ~50 包/秒持续推送；5s 完全静默意味着
/// MIC OFF(0x00) 已丢失（BLE 掉包/遥控器关机），会话已无法正常结束。
#[cfg(target_os = "windows")]
const VOICE_WATCHDOG_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(target_os = "windows")]
fn check_voice_watchdog(app: &AppHandle, gate: &Arc<KeyEmitGate>) {
    let Some(state) = ACTIVE_VOICE_STATE
        .lock()
        .ok()
        .and_then(|slot| slot.clone())
    else {
        return;
    };
    let stale = match state.lock() {
        Ok(st) => {
            st.remote_pressed
                && st
                    .session_activity
                    .map(|t| t.elapsed() >= VOICE_WATCHDOG_TIMEOUT)
                    .unwrap_or(false)
        }
        Err(_) => return,
    };
    if !stale {
        return;
    }
    log::warn!("XIAOMI ATVV watchdog: no MIC OFF within {VOICE_WATCHDOG_TIMEOUT:?}; force release");
    emit_message(
        app,
        "语音会话超时：未收到松开事件，已强制结束（防止快捷键卡住）",
    );
    on_voice_remote_release(app, gate, &state);
}

fn voice_trigger_is_toggle(app: &AppHandle) -> bool {
    app.try_state::<ConfigManager>()
        .and_then(|m| m.get_device_config("xiaomi").ok())
        .map(|c| matches!(c.trigger_mode, TriggerMode::Toggle))
        .unwrap_or(false)
}

#[cfg(target_os = "windows")]
fn atvv_write_tx(
    tx: &windows::Devices::Bluetooth::GenericAttributeProfile::GattCharacteristic,
    bytes: &[u8],
    label: &str,
) {
    use windows::Devices::Bluetooth::GenericAttributeProfile::GattWriteOption;
    use windows::Storage::Streams::DataWriter;
    if let Ok(writer) = DataWriter::new() {
        if writer.WriteBytes(bytes).is_ok() {
            if let Ok(buf) = writer.DetachBuffer() {
                let _ = tx.WriteValueWithOptionAsync(&buf, GattWriteOption::WriteWithoutResponse);
                log::info!("ATVV {label} sent");
            }
        }
    }
}

/// 点击开/关型输入法在遥控器松开后继续播放尾帧，再关闭输入法会话。
/// 与 Python 参考实现保持一致，避免最后一个字被截断。
const VOICE_TOGGLE_DRAIN_MS: u64 = 120;
/// 点按开/关模式的一次完整快捷键保持时间（按住模式清场用的停止点按也用它）。70ms 在本机
/// 微信输入法上可能被漏识别；200ms 更接近人工点按，同时仍远短于一次正常说话会话。
const VOICE_TOGGLE_TAP_HOLD_MS: u64 = 200;
/// 按住说话模式松开快捷键前留给尾音的时间。点按模式是 120ms 排空 + 200ms 点按保持，
/// 输入法实际在松开后约 320ms 才停；这里取中，别把最后一个字截掉，也别多录太久环境音。
const VOICE_HOLD_DRAIN_MS: u64 = 150;

/// WinRT 的 ValueChanged 回调可能落在不同线程。用 ticket 保证 MIC ON/OFF 严格按
/// 到达顺序执行，避免上一轮的停止 TAP 穿插到下一轮启动 TAP 中间。
/// ticket 在回调线程上领（到达顺序在这里定），处理放到独立线程：点按模式要等输入法
/// 会话窗口出现/消失，可能长达数秒，不能占着 WinRT 回调线程。
static VOICE_EDGE_NEXT: AtomicU64 = AtomicU64::new(0);
static VOICE_EDGE_SERVING: Mutex<u64> = Mutex::new(0);
static VOICE_EDGE_READY: Condvar = Condvar::new();

/// 已经处理过的按下/松开数。松开后的异步核对靠它发现"用户已经又开始一轮"。
static VOICE_GESTURE: AtomicU64 = AtomicU64::new(0);
/// 松开已经到达、但还没轮到它处理（前一个按下处理还在跑）。让还在长等待里的
/// 按下处理尽快收手。
static VOICE_RELEASE_QUEUED: AtomicBool = AtomicBool::new(false);
/// 这次按下开始处理的时刻（`voice_session_probe::now_ms`）；松开时据此判断
/// 输入法的会话是不是这次按下启动的。
static VOICE_PRESSED_AT_MS: parking_lot::Mutex<Option<u64>> = parking_lot::Mutex::new(None);
/// 这次按下处理时配置的是哪种模式。松开按它走，中途改了设置也不会两头上不一样。
static VOICE_PRESSED_TOGGLE: AtomicBool = AtomicBool::new(true);

struct VoiceEdgeTurn {
    ticket: u64,
}

fn take_voice_edge_ticket() -> u64 {
    VOICE_EDGE_NEXT.fetch_add(1, Ordering::Relaxed)
}

fn wait_voice_edge_ticket(ticket: u64) -> VoiceEdgeTurn {
    let mut serving = VOICE_EDGE_SERVING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    while *serving != ticket {
        serving = VOICE_EDGE_READY
            .wait(serving)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
    VoiceEdgeTurn { ticket }
}

impl Drop for VoiceEdgeTurn {
    fn drop(&mut self) {
        let mut serving = VOICE_EDGE_SERVING
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *serving == self.ticket {
            *serving = serving.wrapping_add(1);
            VOICE_EDGE_READY.notify_all();
        }
    }
}

/// 轮到 `ticket` 时在独立线程上执行 `body`。
fn run_voice_edge(ticket: u64, body: impl Fn() + Send + Clone + 'static) {
    let worker = body.clone();
    let spawned = std::thread::Builder::new()
        .name("voice-edge".into())
        .spawn(move || {
            let _edge_turn = wait_voice_edge_ticket(ticket);
            worker();
        });
    if spawned.is_err() {
        // 起不了线程就原地处理，总比丢了这次按下/松开强
        let _edge_turn = wait_voice_edge_ticket(ticket);
        body();
    }
}

fn notify_voice_phase(app: &AppHandle, gate: &KeyEmitGate, pressed: bool) {
    if pressed {
        let _ = gate.try_emit("mic");
    }
    emit_key_phase(app, "mic", button_label("mic"), pressed);
}

fn reset_pcm_session(state: &Arc<Mutex<AtvvVoiceState>>, clear_frames: bool) {
    use crate::bridges::xiaomi::voice_pcm;
    if let Ok(mut st) = state.lock() {
        st.streaming = true;
        st.pending.clear();
        st.decoder.reset_with(0, 0);
        st.pending_sync = None;
        if clear_frames {
            st.frames = 0;
        }
    }
    voice_pcm::clear();
}

/// 遥控语音键按下：传声 + 按模式注入快捷键
fn on_voice_remote_press(
    app: &AppHandle,
    gate: &Arc<KeyEmitGate>,
    state: &Arc<Mutex<AtvvVoiceState>>,
) {
    let ticket = take_voice_edge_ticket();
    let (app, gate, state) = (app.clone(), Arc::clone(gate), Arc::clone(state));
    run_voice_edge(ticket, move || {
        voice_remote_press(app.clone(), gate.clone(), state.clone())
    });
}

fn voice_remote_press(app: AppHandle, gate: Arc<KeyEmitGate>, state: Arc<Mutex<AtvvVoiceState>>) {
    VOICE_GESTURE.fetch_add(1, Ordering::SeqCst);
    VOICE_RELEASE_QUEUED.store(false, Ordering::Release);
    let toggle = voice_trigger_is_toggle(&app);
    {
        let Ok(mut st) = state.lock() else {
            return;
        };
        if st.remote_pressed {
            log::info!("XIAOMI ATVV VOICE_DOWN ignored: session already active (duplicate edge)");
            return;
        }
        st.remote_pressed = true;
        st.session_activity = Some(Instant::now());
    }

    reset_pcm_session(&state, true);
    notify_voice_phase(&app, &gate, true);
    if !crate::bridges::xiaomi::voice_pcm::is_ready() {
        crate::bridges::xiaomi::voice_pcm::warmup_async();
    }
    crate::bridges::xiaomi::voice_meter::set_session(true);

    // 两种模式都要让输入法进入"有会话"，也都不能假定按下时它没有会话（键盘/鼠标先开了、
    // 上一次没收完尾）：先清场，再看着会话窗口确认启动，没起来重来一次。
    // 点按开/关：点按一次，200ms 后松开；遥控器仍按住时仅继续传输音频。
    // 按住说话：快捷键一直按住到遥控器松开。
    let pressed_at = crate::bridges::xiaomi::voice_session_probe::now_ms();
    *VOICE_PRESSED_AT_MS.lock() = Some(pressed_at);
    VOICE_PRESSED_TOGGLE.store(toggle, Ordering::Release);
    let mode = if toggle { "toggle-mode" } else { "hold-mode" };
    log::info!("XIAOMI ATVV AUDIO_START {mode} → ensure IME session ON begin");
    // 遥控器固件在按下 Mic 的同时发原生 F5，微信输入法只要认为 F5 还按着就不认
    // Ctrl+Win。两种模式都把 F5 抬起与组合键按下放进同一批输入，原生 F5（含系统连发）
    // 插不进两者之间。HID Tap 在 WUDFHost 层的擦除并不生效，原生 F5 会照常进入键盘栈，
    // 靠 special_keys 的 LL hook 关联 ATVV 后吞掉。
    use crate::bridges::xiaomi::key_mapping::VoiceStart;
    let abort = || VOICE_RELEASE_QUEUED.load(Ordering::Acquire);
    let started = if toggle {
        key_mapping::voice_session_ensure_on(&app, VOICE_TOGGLE_TAP_HOLD_MS, abort)
    } else {
        key_mapping::voice_hold_start(&app, VOICE_TOGGLE_TAP_HOLD_MS, abort)
    };
    let outcome = match started {
        Some(VoiceStart::Started) => "ON (confirmed)",
        Some(VoiceStart::Blind) => "ON (unverified: no IME session window known)",
        Some(VoiceStart::Failed) => "NOT started",
        Some(VoiceStart::Aborted) => "NOT started (remote released early)",
        None => "no tap (voice shortcut disabled)",
    };
    log::info!("XIAOMI ATVV AUDIO_START {mode} → session {outcome}");
    match started {
        Some(VoiceStart::Started) if toggle => hint_if_ime_is_hold_to_talk(
            app.clone(),
            Arc::clone(&state),
            VOICE_GESTURE.load(Ordering::SeqCst),
        ),
        Some(VoiceStart::Failed) => emit_message(
            &app,
            "语音输入没有启动：重试后仍没看到输入法的语音窗口。若微信输入法已改为“按住说话”，请把本软件的“触发方式”也改成“按住说话”",
        ),
        _ => {}
    }
}

/// 点按模式下，启动点按之后会话窗口很快就自己消失、而遥控器还按着：输入法多半设在
/// "按住说话"——对它来说点按就是按下即松开，会话刚开始就结束。提醒用户把本软件的
/// 触发方式也改成按住说话。最多两分钟提示一次。
fn hint_if_ime_is_hold_to_talk(app: AppHandle, state: Arc<Mutex<AtvvVoiceState>>, gesture: u64) {
    use crate::bridges::xiaomi::voice_session_probe::{self as probe, WaitOutcome};
    /// 点按模式的正常会话会一直开到遥控器松开；输入法在"按住说话"时点按后半秒内就结束
    const QUICK_END: Duration = Duration::from_millis(1_500);
    const HINT_GAP: Duration = Duration::from_secs(120);
    static LAST_HINT: parking_lot::Mutex<Option<Instant>> = parking_lot::Mutex::new(None);

    let spawned = std::thread::Builder::new()
        .name("voice-quick-end-hint".into())
        .spawn(move || {
            let released = || VOICE_GESTURE.load(Ordering::SeqCst) != gesture;
            if probe::wait_hidden(QUICK_END, &released) != WaitOutcome::Done {
                return;
            }
            let still_pressed = state.lock().map(|st| st.remote_pressed).unwrap_or(false);
            if !still_pressed {
                return;
            }
            let now = Instant::now();
            let due = LAST_HINT
                .lock()
                .is_none_or(|last| now.duration_since(last) >= HINT_GAP);
            if due {
                *LAST_HINT.lock() = Some(now);
                log::info!(
                    "XIAOMI VOICE toggle press: IME session ended by itself while the remote is still held (IME probably in hold-to-talk mode); hinting"
                );
                emit_message(
                    &app,
                    "语音会话刚开始就结束了：微信输入法的语音输入方式似乎是“按住说话”。请把本软件的“触发方式”也改成“按住说话”",
                );
            }
        });
    if spawned.is_err() {
        log::debug!("XIAOMI VOICE toggle press: could not start the quick-end hint thread");
    }
}

/// 遥控语音键抬起：排空尾帧、结束传声，再按模式点按停止或释放快捷键
fn on_voice_remote_release(
    app: &AppHandle,
    gate: &Arc<KeyEmitGate>,
    state: &Arc<Mutex<AtvvVoiceState>>,
) {
    // 先登记再排队：前一个按下处理可能还在等输入法的会话启动，它该就此收手
    VOICE_RELEASE_QUEUED.store(true, Ordering::Release);
    let ticket = take_voice_edge_ticket();
    let (app, gate, state) = (app.clone(), Arc::clone(gate), Arc::clone(state));
    run_voice_edge(ticket, move || {
        voice_remote_release(app.clone(), gate.clone(), state.clone())
    });
}

fn voice_remote_release(app: AppHandle, gate: Arc<KeyEmitGate>, state: Arc<Mutex<AtvvVoiceState>>) {
    use crate::bridges::xiaomi::voice_pcm;
    VOICE_GESTURE.fetch_add(1, Ordering::SeqCst);
    VOICE_RELEASE_QUEUED.store(false, Ordering::Release);
    let toggle = VOICE_PRESSED_TOGGLE.load(Ordering::Acquire);
    {
        let Ok(mut st) = state.lock() else {
            return;
        };
        if !st.remote_pressed {
            // 孤立松开:对应的按下从未到达(唤醒丢键/链路抖动的典型特征)。
            // 该日志是"按下丢失"判定链的最后一环——0x04 无入口日志 + 本条 = 固件没发。
            log::info!("XIAOMI ATVV VOICE_UP ignored: no active session (press edge was never received)");
            return;
        }
        st.remote_pressed = false;
        // 这里先不关闭 streaming、也不清 pending：松开后的尾帧仍需在 drain 窗口内解码并送出。
    }

    let drain_ms = if toggle {
        VOICE_TOGGLE_DRAIN_MS
    } else {
        VOICE_HOLD_DRAIN_MS
    };
    std::thread::sleep(Duration::from_millis(drain_ms));

    // drain 完成后真正封口；此后迟到的音频包（未按下状态）会被 handle_atvv_audio 丢弃。
    if let Ok(mut st) = state.lock() {
        st.streaming = false;
        st.pending.clear();
    }
    voice_pcm::end_session();

    notify_voice_phase(&app, &gate, false);

    if toggle {
        // 点按开/关：尾音与音频会话均结束后，让输入法回到"没有会话"。
        // 只在会话是这次按下启动的时候才点停止：按下没能启动时盲目点一下反而会开一个
        // 没人停的空会话，下一次按下又把它关掉——按下/松开从此全反。
        let pressed_at = VOICE_PRESSED_AT_MS.lock().take().unwrap_or(0);
        log::info!(
            "XIAOMI ATVV AUDIO_STOP toggle-mode → ensure IME session OFF begin drain_ms={drain_ms} hold_ms={VOICE_TOGGLE_TAP_HOLD_MS}"
        );
        if let Some(stop_tap_at) =
            key_mapping::voice_session_ensure_off(&app, VOICE_TOGGLE_TAP_HOLD_MS, pressed_at)
        {
            log::info!("XIAOMI ATVV AUDIO_STOP toggle-mode → stop tap sent");
            verify_voice_session_stopped(
                app.clone(),
                stop_tap_at,
                VOICE_GESTURE.load(Ordering::SeqCst),
                false,
            );
        } else {
            log::info!("XIAOMI ATVV AUDIO_STOP toggle-mode → stop tap skipped");
        }
    } else {
        // 按住说话：松开快捷键，输入法随之结束会话。记下这个时刻，下一次按下才能把
        // 还在收尾的这个会话认成"收尾中"（等它消失），而不是去停它。
        key_mapping::note_voice_stop_action();
        let stop_at = crate::bridges::xiaomi::voice_session_probe::now_ms();
        key_mapping::on_remote_button(&app, "mic", false);
        log::info!("XIAOMI ATVV AUDIO_STOP hold-mode → hotkey released drain_ms={drain_ms}");
        verify_voice_session_stopped(
            app.clone(),
            stop_at,
            VOICE_GESTURE.load(Ordering::SeqCst),
            true,
        );
    }

    crate::bridges::xiaomi::key_mapping::disarm_voice_native_suppress();
    crate::bridges::xiaomi::voice_meter::set_session(false);
}

/// 松开的停止动作（点按模式的停止点按 / 按住模式的松开快捷键，时刻为 `stop_at`）发出后，
/// 异步核对输入法会话真的结束了。
///
/// 不占语音边沿：等的这几秒里用户可能已经再次按下。到时限会话窗口还在、且它仍是停止
/// 动作之前出现的那个（不是用户用键盘另开的），才补发一次停止点按；期间有过新的
/// 按下/松开就作废，交给那一轮处理。
///
/// 按住模式下这一步还兜一个底：微信输入法停在"启动语音输入"（点按开/关）方式时，按住
/// 再松开只算按了一下，会话不会结束（2026-12-15 实测）。这时代为停止并提示用户去改
/// 输入法的设置。
fn verify_voice_session_stopped(app: AppHandle, stop_at: u64, gesture: u64, hold: bool) {
    use crate::bridges::xiaomi::voice_session_probe::{self as probe, WaitOutcome};
    /// 正常停止后窗口 1 秒内消失，带文字最长约 4 秒
    const VERIFY_WAIT: Duration = Duration::from_secs(8);

    let spawned = std::thread::Builder::new()
        .name("voice-stop-verify".into())
        .spawn(move || {
            let superseded = || VOICE_GESTURE.load(Ordering::SeqCst) != gesture;
            match probe::wait_hidden(VERIFY_WAIT, &superseded) {
                WaitOutcome::Done => {
                    log::info!("XIAOMI VOICE release: IME session closed after stop");
                    return;
                }
                WaitOutcome::Aborted => return,
                WaitOutcome::TimedOut => {}
            }
            let visible = probe::snapshot();
            if !visible.visible || visible.shown_at.is_some_and(|t| t >= stop_at) {
                log::info!(
                    "XIAOMI VOICE release: the visible IME session is not the one we stopped; leaving it"
                );
                return;
            }
            log::warn!(
                "XIAOMI VOICE release: IME session still active {}s after stop; sending a stop tap",
                VERIFY_WAIT.as_secs()
            );
            let ticket = take_voice_edge_ticket();
            let _edge_turn = wait_voice_edge_ticket(ticket);
            if superseded() {
                return;
            }
            if key_mapping::voice_stop_tap(&app, VOICE_TOGGLE_TAP_HOLD_MS, "release-stop-retry")
                .is_none()
            {
                return;
            }
            if hold {
                emit_message(
                    &app,
                    "松开语音键后输入法的语音会话没有结束，已代为停止。请把微信输入法的语音输入方式改成“按住说话”",
                );
            }
            if probe::wait_hidden(VERIFY_WAIT, &superseded) == WaitOutcome::Done {
                log::info!("XIAOMI VOICE release: IME session closed after the retried stop tap");
            } else {
                log::warn!(
                    "XIAOMI VOICE release: IME session STILL active after the retried stop tap"
                );
            }
        });
    if spawned.is_err() {
        log::warn!("XIAOMI VOICE release: could not start the stop-verify thread");
    }
}

#[cfg(target_os = "windows")]
fn subscribe_atvv_service(
    app: &AppHandle,
    atvv: &windows::Devices::Bluetooth::GenericAttributeProfile::GattDeviceService,
    gate: &Arc<KeyEmitGate>,
    tokens: &mut Vec<(
        windows::Devices::Bluetooth::GenericAttributeProfile::GattCharacteristic,
        windows::Foundation::EventRegistrationToken,
    )>,
    gain_db: f32,
) -> Result<bool, String> {
    use windows::core::GUID;
    use windows::Devices::Bluetooth::GenericAttributeProfile::{
        GattCharacteristic, GattClientCharacteristicConfigurationDescriptorValue,
        GattCommunicationStatus, GattSharingMode, GattWriteOption,
    };
    use windows::Devices::Bluetooth::BluetoothCacheMode;
    use windows::Foundation::TypedEventHandler;
    use windows::Storage::Streams::{DataReader, DataWriter};

    // 对齐 v1.3.3：订阅前 Open（SharedReadOnly 优先；Exclusive 仅作最后手段）
    let _ = atvv
        .OpenAsync(GattSharingMode::SharedReadOnly)
        .and_then(|op| op.get())
        .or_else(|_| {
            atvv.OpenAsync(GattSharingMode::SharedReadAndWrite)
                .and_then(|op| op.get())
        })
        .or_else(|_| {
            atvv.OpenAsync(GattSharingMode::Exclusive)
                .and_then(|op| op.get())
        });

    let tx_guid = GUID::from_u128(ATVV_TX);
    let audio_guid = GUID::from_u128(ATVV_AUDIO);
    let atvv_control_guid = GUID::from_u128(ATVV_CONTROL);

    let chars_result = atvv
        .GetCharacteristicsWithCacheModeAsync(BluetoothCacheMode::Uncached)
        .map_err(|e| e.to_string())?
        .get()
        .map_err(|e| e.to_string())?;
    let chars_result = if chars_result.Status().ok() == Some(GattCommunicationStatus::Success) {
        chars_result
    } else {
        log::warn!(
            "ATVV GetCharacteristics uncached status={}, retry cached",
            describe_gatt_comm_status(chars_result.Status().ok())
        );
        atvv
            .GetCharacteristicsWithCacheModeAsync(BluetoothCacheMode::Cached)
            .map_err(|e| e.to_string())?
            .get()
            .map_err(|e| e.to_string())?
    };
    if chars_result.Status().ok() != Some(GattCommunicationStatus::Success) {
        return Err(format!(
            "ATVV GetCharacteristics status failed: {}",
            describe_gatt_comm_status(chars_result.Status().ok())
        ));
    }
    let chars = chars_result.Characteristics().map_err(|e| e.to_string())?;
    let n = chars.Size().unwrap_or(0);
    let mut tx: Option<GattCharacteristic> = None;
    let mut audio: Option<GattCharacteristic> = None;
    let mut control: Option<GattCharacteristic> = None;
    for i in 0..n {
        let Ok(ch) = chars.GetAt(i) else { continue };
        let Ok(uuid) = ch.Uuid() else { continue };
        if uuid == tx_guid {
            tx = Some(ch);
        } else if uuid == audio_guid {
            audio = Some(ch);
        } else if uuid == atvv_control_guid {
            control = Some(ch);
        }
    }

    let Some(control) = control else {
        return Ok(false);
    };

    let voice_state = Arc::new(Mutex::new(AtvvVoiceState {
        decoder: crate::bridges::xiaomi::adpcm_decoder::AdpcmDecoder::new_ima(),
        streaming: false,
        pending: Vec::new(),
        frame_size: 120,
        pending_sync: None,
        gain_db,
        frames: 0,
        remote_pressed: false,
        session_activity: None,
    }));
    // 注册到全局槽位：主循环看门狗据此检测 MIC OFF 丢失
    if let Ok(mut slot) = ACTIVE_VOICE_STATE.lock() {
        *slot = Some(Arc::clone(&voice_state));
    }

    let app2 = app.clone();
    let gate2 = Arc::clone(gate);
    let tx_for_mic = tx.clone();
    let voice_ctrl = Arc::clone(&voice_state);
    let handler = TypedEventHandler::new(
        move |_sender: &Option<GattCharacteristic>,
              args: &Option<
            windows::Devices::Bluetooth::GenericAttributeProfile::GattValueChangedEventArgs,
        >| {
            if let Some(args) = args {
                if let Ok(buf) = args.CharacteristicValue() {
                    if let Ok(reader) = DataReader::FromBuffer(&buf) {
                        let len = reader.UnconsumedBufferLength().unwrap_or(0) as usize;
                        let mut data = vec![0u8; len];
                        let _ = reader.ReadBytes(&mut data);
                        handle_atvv_control(
                            &app2,
                            &gate2,
                            &voice_ctrl,
                            tx_for_mic.as_ref(),
                            &data,
                        );
                    }
                }
            }
            Ok(())
        },
    );

    let token = control
        .ValueChanged(&handler)
        .map_err(|e| format!("ATVV ValueChanged: {e}"))?;
    let cccd_status = control
        .WriteClientCharacteristicConfigurationDescriptorAsync(
            GattClientCharacteristicConfigurationDescriptorValue::Notify,
        )
        .and_then(|op| op.get());
    let cccd_ok = matches!(cccd_status, Ok(GattCommunicationStatus::Success));
    if !cccd_ok {
        let _ = control.RemoveValueChanged(token);
        return Err(format!(
            "ATVV CCCD notify failed: {}",
            describe_gatt_comm_status(cccd_status.ok())
        ));
    }
    tokens.push((control.clone(), token));
    log::info!("Subscribed ATVV control characteristic");

    // 订阅 AUDIO 特征 → ADPCM → VB-CABLE
    if let Some(audio_ch) = audio {
        let voice_audio = Arc::clone(&voice_state);
        let audio_handler = TypedEventHandler::new(
            move |_sender: &Option<GattCharacteristic>,
                  args: &Option<
                windows::Devices::Bluetooth::GenericAttributeProfile::GattValueChangedEventArgs,
            >| {
                if let Some(args) = args {
                    if let Ok(buf) = args.CharacteristicValue() {
                        if let Ok(reader) = DataReader::FromBuffer(&buf) {
                            let len = reader.UnconsumedBufferLength().unwrap_or(0) as usize;
                            let mut data = vec![0u8; len];
                            let _ = reader.ReadBytes(&mut data);
                            handle_atvv_audio(&voice_audio, &data);
                        }
                    }
                }
                Ok(())
            },
        );
        if let Ok(audio_token) = audio_ch.ValueChanged(&audio_handler) {
            let audio_cccd = audio_ch
                .WriteClientCharacteristicConfigurationDescriptorAsync(
                    GattClientCharacteristicConfigurationDescriptorValue::Notify,
                )
                .and_then(|op| op.get())
                .map(|s| s == GattCommunicationStatus::Success)
                .unwrap_or(false);
            if audio_cccd {
                tokens.push((audio_ch.clone(), audio_token));
                log::info!("Subscribed ATVV audio characteristic");
                emit_message(app, "ATVV 麦克风音频已订阅 → VB-CABLE");
            } else {
                let _ = audio_ch.RemoveValueChanged(audio_token);
                log::warn!("ATVV audio CCCD failed");
            }
        }
    } else {
        log::warn!("ATVV audio characteristic not found");
    }

    if let Some(tx) = tx {
        if let Ok(writer) = DataWriter::new() {
            if writer.WriteBytes(&GET_CAPS_V10).is_ok() {
                if let Ok(buf) = writer.DetachBuffer() {
                    let _ = tx
                        .WriteValueWithOptionAsync(&buf, GattWriteOption::WriteWithoutResponse)
                        .and_then(|op| op.get());
                    log::info!("ATVV GET_CAPS sent");
                }
            }
        }
    }
    Ok(true)
}

fn handle_atvv_audio(state: &Arc<Mutex<AtvvVoiceState>>, payload: &[u8]) {
    use crate::bridges::xiaomi::adpcm_decoder::postprocess;
    use crate::bridges::xiaomi::voice_pcm;

    let Ok(mut st) = state.lock() else {
        return;
    };
    // 任何到达的音频包都视为会话活动（看门狗依据）
    st.session_activity = Some(Instant::now());
    if !st.streaming {
        if st.remote_pressed {
            // 按键已按下但 streaming 尚未置位时，音频首帧可直接入流
            st.streaming = true;
            st.pending.clear();
        } else {
            // 松开后的零星包 / 噪声包：直接丢弃。
            // 旧版会在这里隐式重启会话（session=implicit_audio_race），把 streaming
            // 置回 true 后无人再关闭，音频会持续解码写入 VB-CABLE。
            return;
        }
    }
    st.pending.extend_from_slice(payload);
    while st.pending.len() >= st.frame_size {
        let frame_size = st.frame_size;
        let frame: Vec<u8> = st.pending.drain(..frame_size).collect();
        if let Some((pred, idx)) = st.pending_sync.take() {
            st.decoder.reset_with(pred, idx);
        }
        let samples = st.decoder.decode_bytes(&frame);
        let samples = postprocess(&samples, st.gain_db);
        voice_pcm::push_16k(&samples);
        st.frames += 1;
        if st.frames == 1 || st.frames == 10 || st.frames % 200 == 0 {
            let (sent, drop) = voice_pcm::stats();
            log::debug!(
                "XIAOMI ATVV AUDIO frames={} sent={} drop={}",
                st.frames,
                sent,
                drop
            );
        }
    }
}

fn handle_atvv_control(
    app: &AppHandle,
    gate: &Arc<KeyEmitGate>,
    state: &Arc<Mutex<AtvvVoiceState>>,
    tx: Option<&windows::Devices::Bluetooth::GenericAttributeProfile::GattCharacteristic>,
    payload: &[u8],
) {
    if payload.is_empty() {
        return;
    }
    match payload[0] {
        0x08 => {
            key_mapping::mark_direct_signal("voice");
            key_mapping::mark_direct_signal("mic");
            if let Some(tx) = tx {
                atvv_write_tx(tx, &[0x0C, 0x00], "MIC_OPEN");
            }
            log::info!("XIAOMI ATVV MIC_OPEN request opcode=0x08");
        }
        0x04 => {
            // 入口日志放在去重之前：判定"按键是否到达电脑"以此为准
            log::info!("XIAOMI ATVV VOICE_DOWN opcode=0x04 received");
            key_mapping::mark_direct_signal("voice");
            key_mapping::mark_direct_signal("mic");
            on_voice_remote_press(app, gate, state);
        }
        0x00 => {
            log::info!("XIAOMI ATVV VOICE_UP opcode=0x00 received");
            on_voice_remote_release(app, gate, state);
        }
        0x0A if payload.len() >= 7 => {
            let predictor = i16::from_be_bytes([payload[4], payload[5]]) as i32;
            let step_index = payload[6] as i32;
            if let Ok(mut st) = state.lock() {
                st.pending.clear();
                st.pending_sync = Some((predictor, step_index));
                st.session_activity = Some(Instant::now());
            }
            log::info!("XIAOMI ATVV AUDIO_SYNC predictor={predictor} step={step_index}");
        }
        0x0B if payload.len() >= 7 => {
            let frame_size = u16::from_be_bytes([payload[5], payload[6]]) as usize;
            if let Ok(mut st) = state.lock() {
                if frame_size > 0 {
                    st.frame_size = frame_size.clamp(20, 512);
                }
                st.session_activity = Some(Instant::now());
            }
            log::info!("XIAOMI ATVV CAPS received frame_size={frame_size}");
        }
        0x0B => log::info!("XIAOMI ATVV CAPS received"),
        other => log::debug!("XIAOMI ATVV opcode=0x{other:02X}"),
    }
}

#[cfg(target_os = "windows")]
fn write_gatt_byte(
    ch: &windows::Devices::Bluetooth::GenericAttributeProfile::GattCharacteristic,
    value: u8,
    label: &str,
) {
    use windows::Devices::Bluetooth::GenericAttributeProfile::GattWriteOption;
    use windows::Storage::Streams::DataWriter;

    if let Ok(writer) = DataWriter::new() {
        if writer.WriteBytes(&[value]).is_ok() {
            if let Ok(buf) = writer.DetachBuffer() {
                match ch
                    .WriteValueWithOptionAsync(&buf, GattWriteOption::WriteWithoutResponse)
                    .and_then(|op| op.get())
                {
                    Ok(_) => log::info!("HID write {label}={value}"),
                    Err(e) => log::warn!("HID write {label} failed: {e}"),
                }
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn read_report_reference(
    ch: &windows::Devices::Bluetooth::GenericAttributeProfile::GattCharacteristic,
    report_ref_guid: windows::core::GUID,
) -> (u8, u8) {
    use windows::Devices::Bluetooth::BluetoothCacheMode;
    use windows::Devices::Bluetooth::GenericAttributeProfile::GattCommunicationStatus;
    use windows::Storage::Streams::DataReader;

    let Ok(op) = ch.GetDescriptorsWithCacheModeAsync(BluetoothCacheMode::Uncached) else {
        return (0, 0);
    };
    let Ok(result) = op.get() else {
        return (0, 0);
    };
    if result.Status().ok() != Some(GattCommunicationStatus::Success) {
        return (0, 0);
    }
    let Ok(descriptors) = result.Descriptors() else {
        return (0, 0);
    };
    let n = descriptors.Size().unwrap_or(0);
    for i in 0..n {
        let Ok(desc) = descriptors.GetAt(i) else { continue };
        let Ok(uuid) = desc.Uuid() else { continue };
        if uuid != report_ref_guid {
            continue;
        }
        let Ok(read_op) = desc.ReadValueWithCacheModeAsync(BluetoothCacheMode::Uncached) else {
            continue;
        };
        let Ok(value_result) = read_op.get() else { continue };
        if value_result.Status().ok() != Some(GattCommunicationStatus::Success) {
            continue;
        }
        let Ok(buf) = value_result.Value() else { continue };
        let Ok(reader) = DataReader::FromBuffer(&buf) else { continue };
        let len = reader.UnconsumedBufferLength().unwrap_or(0) as usize;
        let mut data = vec![0u8; len];
        let _ = reader.ReadBytes(&mut data);
        if data.len() >= 2 {
            return (data[0], data[1]);
        }
    }
    (0, 0)
}

fn handle_hid_payload(
    app: &AppHandle,
    active: &Arc<Mutex<HashSet<u16>>>,
    gate: &KeyEmitGate,
    payload: &[u8],
) {
    let usages = parse_hid_usages(payload);
    let Ok(mut guard) = active.lock() else {
        return;
    };
    let pressed: Vec<u16> = usages.difference(&guard).copied().collect();
    let released: Vec<u16> = guard.difference(&usages).copied().collect();
    *guard = usages;
    drop(guard);

    for usage in pressed {
        let btn = match usage {
            0x00E9 => XiaomiButton::VolumeUp,
            0x00EA => XiaomiButton::VolumeDown,
            0x00E2 => XiaomiButton::Mute,
            other => XiaomiButton::from_hid_usage(other),
        };
        let id = btn.to_button_id();
        if id == "unknown" {
            log::debug!("HID usage 0x{usage:04X} ignored");
            continue;
        }
        if gate.try_emit(id) {
            emit_key_and_map(app, id, button_label(id), true);
        } else {
            key_mapping::on_remote_button(app, id, true);
        }
        log::info!("XIAOMI HID key={id} usage=0x{usage:04X}");
    }
    for usage in released {
        let btn = XiaomiButton::from_hid_usage(usage);
        let id = btn.to_button_id();
        if id != "unknown" {
            emit_key_and_map(app, id, button_label(id), false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_hid_usages, VOICE_TOGGLE_DRAIN_MS, VOICE_TOGGLE_TAP_HOLD_MS};

    #[test]
    fn toggle_keeps_tail_audio_before_stop() {
        assert_eq!(VOICE_TOGGLE_DRAIN_MS, 120);
    }

    #[test]
    fn toggle_tap_is_long_enough_for_ime_hotkey() {
        assert!(VOICE_TOGGLE_TAP_HOLD_MS >= 200);
    }

    #[test]
    fn parse_six_byte_usages() {
        // back=0xF1, vol+=0x80
        let data = [0xF1u8, 0x00, 0x80, 0x00, 0x00, 0x00];
        let u = parse_hid_usages(&data);
        assert!(u.contains(&0x00F1));
        assert!(u.contains(&0x0080));
    }

    #[test]
    fn parse_report_id_prefix() {
        let data = [0x01u8, 0xF1, 0x00, 0x81, 0x00, 0x00, 0x00];
        let u = parse_hid_usages(&data);
        assert!(u.contains(&0x00F1));
        assert!(u.contains(&0x0081));
    }

    #[test]
    fn parse_hidogatt_prefix() {
        let data = [0x01u8, 0x00, 0x00, 0xF1, 0x00, 0x00, 0x00, 0x00, 0x00];
        let u = parse_hid_usages(&data);
        assert!(u.contains(&0x00F1));
    }
}
