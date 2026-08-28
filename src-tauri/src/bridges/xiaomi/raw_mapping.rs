//! 对齐 Python Raw Input fallback：HID Tap 未启动时，用设备过滤的 Raw Input 映射

use crate::bridges::shared::raw_input::{RawInputBridge, RawInputDeviceType, RawInputEvent};
use crate::bridges::xiaomi::connect::XiaomiRuntime;
use crate::bridges::xiaomi::key_log::{button_label, emit_key_and_map, emit_message, KeyEmitGate};
use crate::bridges::xiaomi::tv_gate;
use crate::config::manager::ConfigManager;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Manager};

/// VK → button_id（与 Python BUTTON_ALIASES / 常见 HID 翻译对应）
fn vk_to_button(vk: u16) -> Option<&'static str> {
    match vk {
        0xAF => Some("volume_up"),
        0xAE => Some("volume_down"),
        0xAD => Some("volume_mute"),
        0x26 => Some("up"),
        0x28 => Some("down"),
        0x25 => Some("left"),
        0x27 => Some("right"),
        0x0D => Some("ok"),
        0xA6 => Some("back"),
        0x24 | 0xAC => Some("home"),
        0x5D => Some("menu"),
        0x1B => Some("power"),
        0xC0 => Some("tv"), // OEM_3 近似
        _ => None,
    }
}

/// 遥控器 Raw Input 句柄集合：按设备接口名中的硬件标识过滤。
/// 空集合表示尚未识别到遥控器——此时丢弃全部事件，
/// 避免把实体键盘的 ESC/方向键当成遥控器动作。
type RemoteHandles = Arc<Mutex<HashSet<u64>>>;

fn refresh_remote_handles(handles: &RemoteHandles, match_tokens: &[String]) -> usize {
    let found: HashSet<u64> = crate::bridges::shared::raw_input::list_keyboard_devices()
        .into_iter()
        .filter(|(_, name)| {
            let lower = name.to_ascii_lowercase();
            match_tokens
                .iter()
                .any(|t| !t.is_empty() && lower.contains(&t.to_ascii_lowercase()))
        })
        .map(|(h, _)| h)
        .collect();
    let n = found.len();
    if let Ok(mut set) = handles.lock() {
        *set = found;
    }
    n
}

/// Tap 未启动且配置允许时启动
pub fn maybe_start_raw_mapping(
    app: AppHandle,
    runtime: Arc<XiaomiRuntime>,
    gate: Arc<KeyEmitGate>,
    hid_tap_started: bool,
    session_gen: u64,
) {
    let config = app
        .try_state::<ConfigManager>()
        .and_then(|m| m.get_device_config("xiaomi").ok());
    // DeviceConfig 暂无 raw_mapping_enabled 字段时默认 true（对齐 Python）
    let raw_enabled = config.as_ref().map(|_| true).unwrap_or(true);
    let tap_enabled = config
        .as_ref()
        .map(|c| c.hid_report_tap_enabled)
        .unwrap_or(true);
    let gadget_missing = !crate::bridges::xiaomi::hid_tap_runtime::gadget_archive_available();
    let fallback_required = tap_enabled && gadget_missing;
    let should = !hid_tap_started && (raw_enabled || fallback_required);
    if !should {
        log::info!(
            "XIAOMI RAW MAPPING skipped tap_started={hid_tap_started} fallback={fallback_required}"
        );
        return;
    }

    emit_message(&app, "Raw Input 旁路已启动（HID Tap 未附着时的按键兜底）");
    std::thread::Builder::new()
        .name("xiaomi-raw-mapping".into())
        .spawn(move || {
            run_raw_mapping(app, runtime, gate, session_gen);
        })
        .ok();
}

fn run_raw_mapping(
    app: AppHandle,
    runtime: Arc<XiaomiRuntime>,
    gate: Arc<KeyEmitGate>,
    session_gen: u64,
) {
    let mut bridge = RawInputBridge::new();
    let app2 = app.clone();
    let gate2 = Arc::clone(&gate);

    // 设备匹配标识：小米 2 Pro 硬件 token（与 connect.rs 的接口识别一致）
    // + 配置蓝牙地址（部分接口名会带 MAC，去掉分隔符后比对）
    let mut match_tokens: Vec<String> = vec![
        crate::bridges::xiaomi::connect::XIAOMI_2_PRO_HARDWARE_TOKEN.to_string(),
    ];
    let address_token = app
        .try_state::<ConfigManager>()
        .and_then(|m| m.get_device_config("xiaomi").ok())
        .and_then(|c| c.bluetooth_address)
        .map(|a| a.replace([':', '-'], "").to_ascii_lowercase())
        .unwrap_or_default();
    if !address_token.is_empty() {
        match_tokens.push(address_token);
    }

    let remote_handles: RemoteHandles = Arc::new(Mutex::new(HashSet::new()));
    let handles_for_cb = Arc::clone(&remote_handles);
    let handles_for_loop = Arc::clone(&remote_handles);

    let mut last_down: HashMap<u16, bool> = HashMap::new();

    if let Err(e) = bridge.start(move |ev: RawInputEvent| {
        if ev.device_type != RawInputDeviceType::Keyboard {
            return;
        }
        // 只认遥控器设备的事件：识别不到遥控器时宁可不动，也不能把
        // 实体键盘的 ESC/方向键映射成遥控器动作
        let matched = {
            let set = handles_for_cb
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            !set.is_empty() && set.contains(&ev.device_handle)
        };
        if !matched {
            return;
        }
        let Some(id) = vk_to_button(ev.usage_id) else {
            return;
        };
        if id == "tv" && !tv_gate::is_ready() {
            return;
        }
        let was = last_down.get(&ev.usage_id).copied().unwrap_or(false);
        if ev.pressed && !was {
            if gate2.try_emit(id) {
                emit_key_and_map(&app2, id, button_label(id), true);
                log::info!("XIAOMI RAW MAP key={id} vk=0x{:02X} down", ev.usage_id);
            } else {
                log::debug!(
                    "XIAOMI RAW MAP gated drop key={id} vk=0x{:02X}",
                    ev.usage_id
                );
            }
        } else if !ev.pressed && was {
            crate::bridges::xiaomi::key_mapping::on_remote_button(&app2, id, false);
        }
        last_down.insert(ev.usage_id, ev.pressed);
    }) {
        log::warn!("XIAOMI RAW MAPPING start failed: {e}");
        emit_message(&app, &format!("Raw Input 启动失败: {e}"));
        return;
    }

    let found = refresh_remote_handles(&handles_for_loop, &match_tokens);
    if found == 0 {
        log::warn!("XIAOMI RAW MAPPING: 未在 Raw Input 中识别到遥控器设备（硬件 token 不匹配），兜底映射暂不生效");
        emit_message(&app, "Raw Input 未能识别遥控器设备，按键兜底暂不生效");
    } else {
        log::info!("XIAOMI RAW MAPPING READY device_handles={found}");
    }

    let mut last_refresh = std::time::Instant::now();
    let mut last_empty_log = std::time::Instant::now() - std::time::Duration::from_secs(60);
    while !runtime.should_stop()
        && runtime.session_gen.load(Ordering::SeqCst) == session_gen
    {
        std::thread::sleep(std::time::Duration::from_millis(200));
        // 设备重连后 hDevice 会变：周期刷新遥控器句柄集合
        if last_refresh.elapsed() >= std::time::Duration::from_secs(3) {
            last_refresh = std::time::Instant::now();
            let found = refresh_remote_handles(&handles_for_loop, &match_tokens);
            if found == 0 && last_empty_log.elapsed() >= std::time::Duration::from_secs(30) {
                last_empty_log = std::time::Instant::now();
                log::warn!("XIAOMI RAW MAPPING: Remote Input device set empty; fallback mapping inactive");
            }
        }
    }
    bridge.stop();
}
