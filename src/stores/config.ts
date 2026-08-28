import { defineStore } from "pinia";
import { ref } from "vue";
import { invoke } from "@tauri-apps/api/core";
import type { DeviceConfig, BridgeType, KeyAction } from "../types";

export const useConfigStore = defineStore("config", () => {
  const configs = ref<Record<BridgeType, DeviceConfig | null>>({
    xiaomi: null,
  });

  const saving = ref(false);
  /** 最近一次保存失败的错误信息；null 表示无待展示错误 */
  const lastSaveError = ref<string | null>(null);

  async function loadConfig(type: BridgeType) {
    try {
      const config = await invoke<DeviceConfig>("get_config", {
        bridgeType: type,
      });
      configs.value[type] = config;
    } catch (e) {
      console.error(`Failed to load ${type} config:`, e);
    }
  }

  // 保存串行链：并发调用按顺序落盘，避免"后完成的旧快照覆盖磁盘上新内容"
  // （IPC 无顺序保证，乱序完成会让 UI 与磁盘配置漂移）。
  let saveQueue: Promise<unknown> = Promise.resolve();

  function saveConfig(type: BridgeType, config: DeviceConfig): Promise<boolean> {
    const run = async (): Promise<boolean> => {
      saving.value = true;
      try {
        await invoke("save_config", { bridgeType: type, config });
        configs.value[type] = config;
        return true;
      } catch (e) {
        console.error(`Failed to save ${type} config:`, e);
        lastSaveError.value = e instanceof Error ? e.message : String(e);
        return false;
      } finally {
        saving.value = false;
      }
    };
    const p = saveQueue.then(run, run);
    // 失败也要继续链：p 已在 run 内部捕获所有异常，不会 reject
    saveQueue = p;
    return p;
  }

  async function updateKeyMapping(
    type: BridgeType,
    buttonId: string,
    action: KeyAction
  ) {
    try {
      await invoke("update_key_mapping", {
        bridgeType: type,
        buttonId,
        action,
      });
      if (configs.value[type]) {
        configs.value[type]!.button_bindings[buttonId] = action;
      }
    } catch (e) {
      console.error(`Failed to update key mapping:`, e);
    }
  }

  return {
    configs,
    saving,
    lastSaveError,
    loadConfig,
    saveConfig,
    updateKeyMapping,
  };
});
