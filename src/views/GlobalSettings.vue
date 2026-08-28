<script setup lang="ts">
import { ref, onMounted } from "vue";
import { invoke } from "@tauri-apps/api/core";
import { open as openUrl } from "@tauri-apps/plugin-shell";
import type { GlobalSettings } from "../types";

const settings = ref<GlobalSettings>({
  autostart: false,
  language: "zh-CN",
  minimize_to_tray: true,
});

const saved = ref(true);
const saving = ref(false);
const saveError = ref("");

const upstreams = [
  {
    name: "Voice VibeCoding",
    detail: "Rust + Tauri Windows 上游",
    author: "mwlt",
    license: "上游未附 LICENSE，版权与授权以原仓库声明为准",
    links: [
      { label: "GitHub", url: "https://github.com/mwlt/Voice_VibeCoding" },
      { label: "Gitee", url: "https://gitee.com/mwlt/remote-voice-vibe-coding" },
    ],
  },
  {
    name: "remote-bridge-hub",
    detail: "Python Windows 上游",
    author: "xxb26553663-star",
    license: "GNU GPL v3",
    links: [
      { label: "GitHub", url: "https://github.com/xxb26553663-star/remote-bridge-hub" },
    ],
  },
  {
    name: "open-voice-bridge",
    detail: "Apple macOS 上游",
    author: "nijez",
    license: "GNU GPL v3",
    links: [
      { label: "GitHub", url: "https://github.com/nijez/open-voice-bridge" },
    ],
  },
  {
    name: "Nexus-Prime",
    detail: "Rust Windows 相关实现",
    author: "LightyearXizIl",
    license: "MIT",
    links: [
      { label: "GitHub", url: "https://github.com/LightyearXizIl/Nexus-Prime" },
    ],
  },
];

onMounted(async () => {
  try {
    settings.value = await invoke<GlobalSettings>("get_global_settings");
  } catch (e) {
    console.error("Failed to load settings:", e);
  }
});

async function saveSettings() {
  saving.value = true;
  saveError.value = "";
  try {
    await invoke("save_global_settings", { settings: settings.value });
    saved.value = true;
  } catch (e) {
    console.error("Failed to save settings:", e);
    saved.value = false;
    saveError.value = e instanceof Error ? e.message : String(e);
  } finally {
    saving.value = false;
  }
}

function onSettingChange() {
  saved.value = false;
}

async function openExternal(url: string) {
  try {
    await openUrl(url);
  } catch (e) {
    console.warn("open url failed:", e);
    window.open(url, "_blank");
  }
}
</script>

<template>
  <div class="page">
    <header class="page-header">
      <h2>⚙️ 全局设置</h2>
      <button
        class="btn btn-primary"
        :disabled="saved || saving"
        @click="saveSettings"
      >
        {{ saving ? "保存中..." : saved ? "已保存" : "保存设置" }}
      </button>
    </header>

    <p v-if="saveError" class="save-error">保存失败：{{ saveError }}（设置未写入磁盘）</p>

    <div class="page-body">
      <section class="card">
        <h3>通用</h3>

        <div class="setting-row">
          <div class="setting-info">
            <span class="setting-label">开机自启</span>
            <span class="setting-desc">Windows 启动时自动运行 MiRemote-VibeCoding</span>
          </div>
          <label class="toggle">
            <input
              v-model="settings.autostart"
              type="checkbox"
              @change="onSettingChange"
            />
            <span class="toggle-slider"></span>
          </label>
        </div>

        <div class="setting-row">
          <div class="setting-info">
            <span class="setting-label">最小化到托盘</span>
            <span class="setting-desc">
              关闭窗口时隐藏到托盘；关闭此项后，关窗即退出软件
            </span>
          </div>
          <label class="toggle">
            <input
              v-model="settings.minimize_to_tray"
              type="checkbox"
              @change="onSettingChange"
            />
            <span class="toggle-slider"></span>
          </label>
        </div>

        <div class="setting-row">
          <div class="setting-info">
            <span class="setting-label">界面语言</span>
            <span class="setting-desc">选择应用程序的显示语言</span>
          </div>
          <select
            v-model="settings.language"
            class="form-select"
            @change="onSettingChange"
          >
            <option value="zh-CN">简体中文</option>
            <option value="zh-TW">繁體中文</option>
            <option value="en">English</option>
          </select>
        </div>
      </section>

      <section class="card">
        <h3>关于</h3>
        <div class="about-grid">
          <div class="about-item">
            <span class="about-label">应用名称</span>
            <span class="about-value">MiRemote-VibeCoding</span>
          </div>
          <div class="about-item">
            <span class="about-label">支持设备</span>
            <span class="about-value">小米遥控器 2 Pro</span>
          </div>
          <div class="about-item">
            <span class="about-label">语音输入范围</span>
            <span class="about-value">Windows 微信输入法 · 启动语音输入 · 点按开/关</span>
          </div>
          <div class="about-item">
            <span class="about-label">技术栈</span>
            <span class="about-value">Rust + Tauri 2 + Vue 3</span>
          </div>
          <div class="about-item">
            <span class="about-label">项目自有源码许可</span>
            <span class="about-value">MIT License · Copyright © 2026 lunring</span>
          </div>
          <div class="about-item">
            <span class="about-label">本项目仓库</span>
            <button
              type="button"
              class="text-link"
              @click="openExternal('https://github.com/lunring/MiRemote-VibeCoding')"
            >
              github.com/lunring/MiRemote-VibeCoding
            </button>
          </div>
        </div>
      </section>

      <section class="card">
        <h3>上游仓库与开源说明</h3>
        <p class="upstream-intro">
          项目自有源码采用 MIT License。下列上游代码、第三方组件及资源继续遵循其原仓库的
          LICENSE 或版权声明，不包含在本项目自有源码的 MIT 再授权范围内。
        </p>
        <div class="upstream-grid">
          <article v-for="upstream in upstreams" :key="upstream.name" class="upstream-item">
            <div class="upstream-head">
              <strong>{{ upstream.name }}</strong>
              <span>{{ upstream.detail }}</span>
            </div>
            <dl>
              <div>
                <dt>作者</dt>
                <dd>{{ upstream.author }}</dd>
              </div>
              <div>
                <dt>许可</dt>
                <dd>{{ upstream.license }}</dd>
              </div>
            </dl>
            <div class="upstream-links">
              <button
                v-for="link in upstream.links"
                :key="link.url"
                type="button"
                class="text-link"
                @click="openExternal(link.url)"
              >
                {{ link.label }} · {{ link.url }}
              </button>
            </div>
          </article>
        </div>
      </section>
    </div>
  </div>
</template>

<style scoped>
.page {
  width: 100%;
  max-width: none;
  box-sizing: border-box;
}

.page-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  margin-bottom: 20px;
}

.page-header h2 {
  margin: 0;
  font-size: 20px;
  font-weight: 600;
}

.save-error {
  margin: -8px 0 16px;
  padding: 8px 12px;
  border-radius: 6px;
  background: rgba(220, 53, 69, 0.12);
  color: #c0392b;
  font-size: 13px;
}

.page-body {
  display: flex;
  flex-direction: column;
  gap: 16px;
  width: 100%;
}

.card {
  padding: 20px;
  border: 1px solid var(--border);
  border-radius: var(--radius);
  background: var(--card-bg);
}

.card h3 {
  margin: 0 0 16px;
  font-size: 15px;
  font-weight: 600;
}

.setting-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 12px 0;
  border-bottom: 1px solid var(--border);
}

.setting-row:last-child {
  border-bottom: none;
}

.setting-info {
  display: flex;
  flex-direction: column;
  gap: 2px;
}

.setting-label {
  font-size: 14px;
  font-weight: 500;
}

.setting-desc,
.about-label {
  font-size: 12px;
  color: var(--text-secondary);
}

.form-select {
  padding: 6px 12px;
  border: 1px solid var(--border);
  border-radius: 6px;
  background: var(--card-bg);
  font-size: 13px;
}

.toggle {
  position: relative;
  display: inline-block;
  width: 44px;
  height: 24px;
  flex-shrink: 0;
}

.toggle input {
  display: none;
}

.toggle-slider {
  position: absolute;
  inset: 0;
  border-radius: 12px;
  background: #cbd5e1;
  cursor: pointer;
  transition: background 0.2s ease;
}

.toggle-slider::before {
  content: "";
  position: absolute;
  top: 3px;
  left: 3px;
  width: 18px;
  height: 18px;
  border-radius: 50%;
  background: white;
  transition: transform 0.2s ease;
}

.toggle input:checked + .toggle-slider {
  background: var(--primary);
}

.toggle input:checked + .toggle-slider::before {
  transform: translateX(20px);
}

.btn {
  padding: 8px 16px;
  border: none;
  border-radius: 6px;
  font-size: 13px;
  font-weight: 500;
  cursor: pointer;
}

.btn:disabled {
  opacity: 0.6;
  cursor: not-allowed;
}

.btn-primary {
  color: #fff;
  background: var(--primary);
}

.about-grid {
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: 14px 24px;
}

.about-item {
  display: flex;
  min-width: 0;
  flex-direction: column;
  align-items: flex-start;
  gap: 4px;
}

.about-value {
  font-size: 13px;
  font-weight: 500;
}

.upstream-intro {
  margin: -4px 0 16px;
  color: var(--text-secondary);
  font-size: 13px;
  line-height: 1.6;
}

.upstream-grid {
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: 12px;
}

.upstream-item {
  min-width: 0;
  padding: 14px;
  border: 1px solid var(--border);
  border-radius: 8px;
  background: color-mix(in srgb, var(--card-bg) 92%, var(--primary) 8%);
}

.upstream-head {
  display: flex;
  flex-direction: column;
  gap: 3px;
}

.upstream-head strong {
  font-size: 14px;
}

.upstream-head span {
  color: var(--text-secondary);
  font-size: 12px;
}

.upstream-item dl {
  display: flex;
  flex-direction: column;
  gap: 5px;
  margin: 12px 0;
}

.upstream-item dl div {
  display: grid;
  grid-template-columns: 44px minmax(0, 1fr);
  gap: 8px;
  font-size: 12px;
  line-height: 1.5;
}

.upstream-item dt {
  color: var(--text-secondary);
}

.upstream-item dd {
  margin: 0;
}

.upstream-links {
  display: flex;
  flex-direction: column;
  align-items: flex-start;
  gap: 5px;
}

.text-link {
  max-width: 100%;
  padding: 0;
  border: none;
  background: transparent;
  color: var(--primary);
  font-size: 12px;
  line-height: 1.45;
  text-align: left;
  overflow-wrap: anywhere;
  cursor: pointer;
}

.text-link:hover {
  text-decoration: underline;
}

@media (max-width: 760px) {
  .about-grid,
  .upstream-grid {
    grid-template-columns: 1fr;
  }
}
</style>
