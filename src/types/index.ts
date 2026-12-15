// 前端类型定义

export type BridgeType = "xiaomi";

export type BridgeStatus =
  | "Disconnected"
  | "Connecting"
  | "Connected"
  | "Error"
  | `Error|${string}`
  | `Error: ${string}`;

export interface DeviceInfo {
  bridge_type: BridgeType;
  status: BridgeStatus;
  device_name: string | null;
  device_address: string | null;
  battery_level: number | null;
}

export interface KeyAction {
  type: "SingleKey" | "ComboKey" | "TextInput" | "LaunchApp" | "None";
  value: number | number[] | string | null;
}

/** 语音触发方式，要和微信输入法的“语音输入方式”配对：
 *  Toggle = 点按开/关（输入法选“启动语音输入”）；HoldToTalk = 按住说话（输入法选“按住说话”）。 */
export type TriggerMode = "Toggle" | "HoldToTalk";

export interface DeviceConfig {
  button_aliases: Record<string, string>;
  button_bindings: Record<string, KeyAction>;
  voice_hotkey: string[] | null;
  trigger_mode: TriggerMode;
  bluetooth_address: string | null;
  /** 麦克风增益 dB（对齐 Python gain_db，默认 10） */
  gain_db?: number;
  /** 是否注入语音快捷键（传声与此项无关） */
  voice_shortcut_enabled?: boolean;
}

export interface GlobalSettings {
  autostart: boolean;
  language: string;
  minimize_to_tray: boolean;
}

export interface AudioDevice {
  name: string;
  id: string;
  is_input: boolean;
  is_default: boolean;
}
