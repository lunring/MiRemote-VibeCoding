//! 配置管理器 — 管理小米遥控器 2 Pro 配置
//!
//! 配置文件存放于 Tauri 应用数据目录：
//! - xiaomi.json   — 小米遥控器配置
//! - settings.json — 全局设置

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use parking_lot::Mutex;
use tauri::{AppHandle, Manager};

// ============================================================
// 数据类型定义
// ============================================================

/// 按键动作类型
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", content = "value")]
pub enum KeyAction {
    /// 单个虚拟键码
    SingleKey(u16),
    /// 组合键（修饰符 + 键）
    ComboKey(Vec<u16>),
    /// 文本输入
    TextInput(String),
    /// 启动应用
    LaunchApp(String),
    /// 无动作
    None,
}

impl Default for KeyAction {
    fn default() -> Self {
        KeyAction::None
    }
}

/// 触发模式
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum TriggerMode {
    /// 点按开/关型（对应微信输入法的“启动语音输入”）：遥控器按下时点按一次启动，
    /// 松开时再点按一次停止并提交
    Toggle,
    /// 旧版按住模式的配置值，只用于兼容读取。现在的按住模式是 [`TriggerMode::HoldToTalk`]；
    /// 读到旧值一律迁移为 Toggle
    Hold,
    /// 按住说话型（对应微信输入法的“按住说话”）：遥控器按下时按住快捷键，松开时松开
    HoldToTalk,
}

impl Default for TriggerMode {
    fn default() -> Self {
        TriggerMode::Toggle
    }
}

/// 设备配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceConfig {
    /// 按键别名：button_id → 显示名称
    pub button_aliases: HashMap<String, String>,
    /// 按键绑定：button_id → 动作
    pub button_bindings: HashMap<String, KeyAction>,
    /// 语音快捷键
    pub voice_hotkey: Option<Vec<String>>,
    /// 语音触发模式
    #[serde(default)]
    pub trigger_mode: TriggerMode,
    /// 蓝牙地址（仅小米）
    pub bluetooth_address: Option<String>,
    /// 语音增益 dB（对齐 Python gain_db）
    #[serde(default = "default_gain_db")]
    pub gain_db: f32,
    /// 断线重连间隔秒
    #[serde(default = "default_retry_delay")]
    pub retry_delay: f32,
    /// 是否启用语音快捷键
    #[serde(default = "default_true")]
    pub voice_shortcut_enabled: bool,
    /// TV 键就绪延迟秒
    #[serde(default = "default_tv_delay")]
    pub tv_action_ready_delay: f32,
    /// 特殊键抑制
    #[serde(default = "default_true")]
    pub special_key_hook_enabled: bool,
    /// HID Tap
    #[serde(default = "default_true")]
    pub hid_report_tap_enabled: bool,
}

fn default_gain_db() -> f32 {
    10.0
}
fn default_retry_delay() -> f32 {
    3.0
}
fn default_tv_delay() -> f32 {
    2.0
}
fn default_true() -> bool {
    true
}

impl DeviceConfig {
    pub fn new() -> Self {
        Self {
            button_aliases: HashMap::new(),
            button_bindings: HashMap::new(),
            voice_hotkey: Some(vec!["leftctrl".into(), "leftwin".into()]),
            trigger_mode: TriggerMode::Toggle,
            bluetooth_address: None,
            gain_db: default_gain_db(),
            retry_delay: default_retry_delay(),
            voice_shortcut_enabled: true,
            tv_action_ready_delay: default_tv_delay(),
            special_key_hook_enabled: true,
            hid_report_tap_enabled: true,
        }
    }
}

/// 全局设置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobalSettings {
    /// 开机自启
    pub autostart: bool,
    /// 界面语言
    pub language: String,
    /// 最小化到托盘
    pub minimize_to_tray: bool,
}

impl Default for GlobalSettings {
    fn default() -> Self {
        Self {
            autostart: false,
            language: "zh-CN".to_string(),
            minimize_to_tray: true,
        }
    }
}

// ============================================================
// ConfigManager
// ============================================================

pub struct ConfigManager {
    config_dir: PathBuf,
    /// 设备配置内存缓存：按键热路径避免每次读盘+JSON
    device_cache: Mutex<HashMap<String, DeviceConfig>>,
    /// 落盘写入串行锁：前后端多线程并发 save 时避免 tmp/rename 互相踩踏
    io_lock: Mutex<()>,
    /// 唯一临时文件后缀计数器
    tmp_seq: std::sync::atomic::AtomicU64,
}

impl ConfigManager {
    /// 创建配置管理器，自动创建配置目录
    pub fn new(app_handle: AppHandle) -> Result<Self, Box<dyn std::error::Error>> {
        let config_dir = get_config_dir(&app_handle)?;
        fs::create_dir_all(&config_dir)?;
        fs::create_dir_all(config_dir.join("logs")).ok();
        Ok(Self {
            config_dir,
            device_cache: Mutex::new(HashMap::new()),
            io_lock: Mutex::new(()),
            tmp_seq: std::sync::atomic::AtomicU64::new(0),
        })
    }

    pub fn config_dir(&self) -> &PathBuf {
        &self.config_dir
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.config_dir.join("logs")
    }

    /// 获取设备配置文件路径
    fn device_config_path(&self, device: &str) -> PathBuf {
        self.config_dir.join(format!("{}.json", device))
    }

    /// 获取全局设置文件路径
    fn settings_path(&self) -> PathBuf {
        self.config_dir.join("settings.json")
    }

    // ---- 设备配置 ----

    fn load_device_config_from_disk(&self, device: &str) -> Result<DeviceConfig, String> {
        let path = self.device_config_path(device);
        if path.exists() {
            let content = fs::read_to_string(&path)
                .map_err(|e| format!("读取配置失败: {}", e))?;
            let mut config: DeviceConfig = serde_json::from_str(&content)
                .map_err(|e| format!("解析配置失败: {}", e))?;
            if device == "xiaomi" {
                Self::merge_xiaomi_defaults(&mut config);
            }
            Ok(config)
        } else {
            Ok(Self::default_config_for(device))
        }
    }

    /// 获取设备配置（内存缓存；未命中再读盘）
    pub fn get_device_config(&self, device: &str) -> Result<DeviceConfig, String> {
        if let Some(cached) = self.device_cache.lock().get(device).cloned() {
            return Ok(cached);
        }
        let config = self.load_device_config_from_disk(device)?;
        self.device_cache
            .lock()
            .insert(device.to_string(), config.clone());
        Ok(config)
    }

    /// 使缓存失效（外部改文件时可选调用）
    pub fn invalidate_device_config(&self, device: &str) {
        self.device_cache.lock().remove(device);
    }

    /// 对齐 Python schema 升级：补齐缺失的默认绑定/别名，不覆盖用户已有项
    fn merge_xiaomi_defaults(config: &mut DeviceConfig) {
        let defaults = Self::default_config_for("xiaomi");
        for (k, v) in defaults.button_aliases {
            config.button_aliases.entry(k).or_insert(v);
        }
        for (k, v) in defaults.button_bindings {
            config.button_bindings.entry(k).or_insert(v);
        }
        if config.voice_hotkey.as_ref().map(|v| v.is_empty()).unwrap_or(true) {
            config.voice_hotkey = defaults.voice_hotkey;
        }
        // 将旧版默认的右 Alt 映射迁移为本项目的微信默认快捷键。
        // 其他用户自定义组合键保持不变，只要求触发方式固定为 Toggle。
        if matches!(config.button_bindings.get("mic"), Some(KeyAction::SingleKey(0xA5))) {
            let wechat = KeyAction::ComboKey(vec![0xA2, 0x5B]);
            config.button_bindings.insert("mic".into(), wechat.clone());
            config.button_bindings.insert("voice".into(), wechat);
            config.voice_hotkey = Some(vec!["leftctrl".into(), "leftwin".into()]);
        }
        Self::normalize_trigger_mode(config);
    }

    /// 旧版的 Hold 是给别的按住型输入法用的，不还原：读到就迁移为 Toggle。
    /// 微信输入法的“按住说话”用 HoldToTalk。
    fn normalize_trigger_mode(config: &mut DeviceConfig) {
        if config.trigger_mode == TriggerMode::Hold {
            config.trigger_mode = TriggerMode::Toggle;
        }
    }

    /// 生成进程内唯一的临时文件路径（固定 tmp 名在并发保存时会互相覆盖）
    fn unique_tmp_path(&self, target: &PathBuf) -> PathBuf {
        let n = self.tmp_seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        target.with_extension(format!(
            "json.tmp{}.{}",
            std::process::id(),
            n
        ))
    }

    /// 保存设备配置（写临时文件 → sync → rename；并更新缓存）
    pub fn save_device_config(&self, device: &str, config: &DeviceConfig) -> Result<(), String> {
        let mut config = config.clone();
        if device == "xiaomi" {
            Self::normalize_trigger_mode(&mut config);
            crate::bridges::xiaomi::key_mapping::sync_voice_from_mic_binding(&mut config);
        }
        let path = self.device_config_path(device);
        let content = serde_json::to_string_pretty(&config)
            .map_err(|e| format!("序列化配置失败: {}", e))?;

        let _io = self.io_lock.lock();
        let tmp_path = self.unique_tmp_path(&path);
        {
            let mut file = fs::File::create(&tmp_path)
                .map_err(|e| format!("写入临时文件失败: {}", e))?;
            file.write_all(content.as_bytes())
                .map_err(|e| format!("写入临时文件失败: {}", e))?;
            file.sync_all()
                .map_err(|e| format!("同步临时文件失败: {}", e))?;
        }

        let rename_result = fs::rename(&tmp_path, &path);
        if let Err(e) = rename_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("替换配置文件失败: {}", e));
        }

        self.device_cache
            .lock()
            .insert(device.to_string(), config);
        Ok(())
    }

    // ---- 全局设置 ----

    pub fn get_global_settings(&self) -> Result<GlobalSettings, String> {
        let path = self.settings_path();
        if path.exists() {
            let content = fs::read_to_string(&path)
                .map_err(|e| format!("读取设置失败: {}", e))?;
            serde_json::from_str(&content)
                .map_err(|e| format!("解析设置失败: {}", e))
        } else {
            Ok(GlobalSettings::default())
        }
    }

    pub fn save_global_settings(&self, settings: &GlobalSettings) -> Result<(), String> {
        let path = self.settings_path();

        let content = serde_json::to_string_pretty(settings)
            .map_err(|e| format!("序列化设置失败: {}", e))?;

        let _io = self.io_lock.lock();
        let tmp_path = self.unique_tmp_path(&path);
        fs::write(&tmp_path, &content)
            .map_err(|e| format!("写入临时文件失败: {}", e))?;

        if let Err(e) = fs::rename(&tmp_path, &path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("替换设置文件失败: {}", e));
        }

        Ok(())
    }

    // ---- 默认配置 ----

    /// 返回小米遥控器 2 Pro 的默认按键映射
    fn default_config_for(device: &str) -> DeviceConfig {
        match device {
            "xiaomi" => DeviceConfig {
                button_aliases: Self::xiaomi_button_aliases(),
                button_bindings: Self::xiaomi_default_bindings(),
                voice_hotkey: Some(vec!["leftctrl".into(), "leftwin".into()]),
                trigger_mode: TriggerMode::Toggle,
                bluetooth_address: None,
                gain_db: 10.0,
                retry_delay: 3.0,
                voice_shortcut_enabled: true,
                tv_action_ready_delay: 2.0,
                special_key_hook_enabled: true,
                hid_report_tap_enabled: true,
            },
            _ => DeviceConfig::new(),
        }
    }

    // ---- 小米遥控器默认按键 ----
    fn xiaomi_button_aliases() -> HashMap<String, String> {
        let mut m = HashMap::new();
        m.insert("power".into(), "电源".into());
        m.insert("volume_up".into(), "音量+".into());
        m.insert("volume_down".into(), "音量-".into());
        m.insert("up".into(), "上".into());
        m.insert("down".into(), "下".into());
        m.insert("left".into(), "左".into());
        m.insert("right".into(), "右".into());
        m.insert("dpad_up".into(), "上".into());
        m.insert("dpad_down".into(), "下".into());
        m.insert("dpad_left".into(), "左".into());
        m.insert("dpad_right".into(), "右".into());
        m.insert("ok".into(), "确定".into());
        m.insert("back".into(), "返回".into());
        m.insert("home".into(), "主页".into());
        m.insert("menu".into(), "菜单".into());
        m.insert("mic".into(), "语音".into());
        m.insert("voice".into(), "语音".into());
        m.insert("volume_mute".into(), "静音".into());
        m.insert("mute".into(), "静音".into());
        m.insert("tv".into(), "TV".into());
        m
    }

    fn xiaomi_default_bindings() -> HashMap<String, KeyAction> {
        // 对齐 Python DEFAULT_BUTTON_BINDINGS
        let mut m = HashMap::new();
        m.insert("power".into(), KeyAction::SingleKey(0x1B)); // Esc
        m.insert("mic".into(), KeyAction::ComboKey(vec![0xA2, 0x5B])); // Left Ctrl + Left Win
        m.insert("up".into(), KeyAction::SingleKey(0x26));
        m.insert("down".into(), KeyAction::SingleKey(0x28));
        m.insert("left".into(), KeyAction::SingleKey(0x25));
        m.insert("right".into(), KeyAction::SingleKey(0x27));
        m.insert("ok".into(), KeyAction::SingleKey(0x0D));
        m.insert("back".into(), KeyAction::SingleKey(0x08));
        m.insert("volume_up".into(), KeyAction::SingleKey(0xAF));
        m.insert("volume_down".into(), KeyAction::SingleKey(0xAE));
        m.insert("home".into(), KeyAction::ComboKey(vec![0x5B, 0x44])); // Win+D
        m.insert("menu".into(), KeyAction::ComboKey(vec![0x10, 0x79])); // Shift+F10
        m.insert("tv".into(), KeyAction::ComboKey(vec![0x12, 0x1B])); // Alt+Esc
        m.insert("volume_mute".into(), KeyAction::SingleKey(0xAD));
        // 兼容旧 UI id
        m.insert("dpad_up".into(), KeyAction::SingleKey(0x26));
        m.insert("dpad_down".into(), KeyAction::SingleKey(0x28));
        m.insert("dpad_left".into(), KeyAction::SingleKey(0x25));
        m.insert("dpad_right".into(), KeyAction::SingleKey(0x27));
        m.insert("voice".into(), KeyAction::ComboKey(vec![0xA2, 0x5B]));
        m.insert("mute".into(), KeyAction::SingleKey(0xAD));
        m
    }

}

// ============================================================
// 辅助函数
// ============================================================

/// 获取配置目录路径
fn get_config_dir(app_handle: &AppHandle) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let appdata = app_handle
        .path()
        .app_data_dir()
        .map_err(|e| format!("无法获取应用数据目录: {}", e))?;
    Ok(appdata)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_xiaomi_config() {
        let config = ConfigManager::default_config_for("xiaomi");
        assert!(config.button_aliases.contains_key("mic"));
        assert!(config.button_aliases.contains_key("tv"));
        assert!(config.button_bindings.contains_key("volume_up"));
        assert_eq!(
            config.voice_hotkey,
            Some(vec!["leftctrl".to_string(), "leftwin".to_string()])
        );
        assert_eq!(config.trigger_mode, TriggerMode::Toggle);
    }

    #[test]
    fn test_legacy_hold_right_alt_migrates_to_wechat_toggle() {
        let mut config = ConfigManager::default_config_for("xiaomi");
        config
            .button_bindings
            .insert("mic".into(), KeyAction::SingleKey(0xA5));
        config
            .button_bindings
            .insert("voice".into(), KeyAction::SingleKey(0xA5));
        config.voice_hotkey = Some(vec!["rightalt".into()]);
        config.trigger_mode = TriggerMode::Hold;

        ConfigManager::merge_xiaomi_defaults(&mut config);

        assert_eq!(config.trigger_mode, TriggerMode::Toggle);
        assert_eq!(
            config.button_bindings.get("mic"),
            Some(&KeyAction::ComboKey(vec![0xA2, 0x5B]))
        );
        assert_eq!(
            config.voice_hotkey,
            Some(vec!["leftctrl".to_string(), "leftwin".to_string()])
        );
    }

    #[test]
    fn test_hold_to_talk_is_kept_but_bare_legacy_hold_migrates() {
        let mut config = ConfigManager::default_config_for("xiaomi");
        config.trigger_mode = TriggerMode::HoldToTalk;
        ConfigManager::merge_xiaomi_defaults(&mut config);
        assert_eq!(config.trigger_mode, TriggerMode::HoldToTalk);
        ConfigManager::normalize_trigger_mode(&mut config);
        assert_eq!(
            config.trigger_mode,
            TriggerMode::HoldToTalk,
            "保存时不能把按住说话改回点按"
        );

        // 没有旧右 Alt 映射的旧版 Hold 同样迁移
        config.trigger_mode = TriggerMode::Hold;
        ConfigManager::normalize_trigger_mode(&mut config);
        assert_eq!(config.trigger_mode, TriggerMode::Toggle);
    }

    #[test]
    fn test_global_settings_default() {
        let settings = GlobalSettings::default();
        assert!(!settings.autostart);
        assert_eq!(settings.language, "zh-CN");
        assert!(settings.minimize_to_tray);
    }

    #[test]
    fn test_key_action_serialization() {
        let action = KeyAction::SingleKey(0x41);
        let json = serde_json::to_string(&action).unwrap();
        let decoded: KeyAction = serde_json::from_str(&json).unwrap();
        assert_eq!(action, decoded);

        let combo = KeyAction::ComboKey(vec![0x11, 0x41]);
        let json = serde_json::to_string(&combo).unwrap();
        let decoded: KeyAction = serde_json::from_str(&json).unwrap();
        assert_eq!(combo, decoded);
    }
}
