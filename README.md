# MiRemote-VibeCoding

面向 **小米遥控器 2 Pro** 的 Windows 桥接工具。项目使用 Rust、Tauri 2 和 Vue 3 构建，只保留小米遥控器 2 Pro 的连接、按键映射和微信语音输入能力。

项目仓库：<https://github.com/lunring/MiRemote-VibeCoding>

> [!IMPORTANT]
> 当前版本仅支持 **Windows 10/11 下的微信输入法语音输入**，并固定使用
> **点按开/关**触发方式。请在微信输入法中选择 **“启动语音输入”**，不要选择
> **“按住说话”**。默认快捷键为 `左 Ctrl + 左 Win`。

## 功能

- 通过 Windows BLE 连接小米遥控器 2 Pro
- 将方向、确认、返回、音量、主页、菜单等按键映射为键盘操作
- 接收遥控器 ATVV 麦克风音频并路由至 VB-CABLE
- 固定使用微信输入法“启动语音输入”的点按开/关方式
- 按下 Mic 启动微信语音输入，松开后保留 120ms 尾音并停止提交
- 使用 HID Tap 读取并接管 Windows HID 栈中的部分遥控器报告

## 开发环境

- Windows 10/11 x64
- Node.js 20 或更高版本
- Rust stable（MSVC 工具链）
- Visual Studio C++ Build Tools
- WebView2 Runtime

安装依赖并启动开发版：

```powershell
npm install
npm run tauri:dev
```

构建前端：

```powershell
npm run build
```

构建 Windows 安装包：

```powershell
npm run tauri:build
```

构建产物位于 `src-tauri/target/release/`。主程序名为 `mi-remote-vibecoding.exe`。

## 语音输入说明

输入法应将麦克风设备设置为 **CABLE Output (VB-Audio Virtual Cable)**。

使用前必须先完成以下设置：

1. 打开微信输入法的语音输入设置。
2. 语音输入方式选择 **“启动语音输入”**，不要选择“按住说话”。
3. 将启动语音输入快捷键设为 `左 Ctrl + 左 Win`；如果改用其他快捷键，本软件中的 Mic 映射也必须保持一致。
4. 本软件固定使用“点按开/关”：按下遥控器 Mic 时点按一次快捷键并开始传声。
5. 说话期间持续按住遥控器 Mic；松开时软件保留 120ms 尾音，再点按一次快捷键停止并提交。

这里的“点按开/关”指电脑端快捷键会自动点按两次；说话时仍需持续按住遥控器上的 Mic 按键。

首次启用 HID Tap 时会出现 Windows UAC 提示。管理员权限仅用于把已校验的 Frida Gadget 注入遥控器对应的 `WUDFHost.exe`，以读取和接管必要的 HID 报告。

## 上游仓库

本项目保留以下相关项目的来源与作者信息：

| 项目 | 作者 | 地址 | 上游许可状态 |
| --- | --- | --- | --- |
| Voice VibeCoding（Rust/Tauri Windows） | mwlt | [GitHub](https://github.com/mwlt/Voice_VibeCoding) · [Gitee](https://gitee.com/mwlt/remote-voice-vibe-coding) | MIT License（`Copyright (c) 2026 mwlt`，上游仓库已于 2026-08-28 附 `LICENSE`） |
| remote-bridge-hub（Python Windows） | xxb26553663-star | [GitHub](https://github.com/xxb26553663-star/remote-bridge-hub) | GNU GPL v3 |
| open-voice-bridge（Apple macOS） | nijez | [GitHub](https://github.com/nijez/open-voice-bridge) | GNU GPL v3 |
| Nexus-Prime（Rust Windows） | LightyearXizIl | [GitHub](https://github.com/LightyearXizIl/Nexus-Prime) | MIT |

## 开源许可

MiRemote-VibeCoding 的项目自有源码采用 [MIT License](LICENSE)，版权所有：
`Copyright (c) 2026 lunring`。

MIT 授权只覆盖本项目自有代码和修改。上游代码、第三方库、驱动、二进制资源及素材仍受
各自许可证或版权声明约束，不因本项目采用 MIT 而改变。完整范围与来源见
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。

其中，`mwlt/Voice_VibeCoding` 上游自 2026-08-28 起同样采用 MIT License
（`Copyright (c) 2026 mwlt`）；涉及该上游的内容按上游 MIT 授权执行，再分发时
须同时保留上游的版权与许可声明。
