# MiRemote-VibeCoding

面向 **小米遥控器 2 Pro** 的 Windows 桥接工具。项目使用 Rust、Tauri 2 和 Vue 3 构建，只保留小米遥控器 2 Pro 的连接、按键映射和微信语音输入能力。

项目仓库：<https://github.com/lunring/MiRemote-VibeCoding>

> [!IMPORTANT]
> 当前版本仅支持 **Windows 10/11 下的微信输入法语音输入**，提供 **点按开/关** 和
> **按住说话** 两种触发方式，默认点按开/关。本软件的“触发方式”必须和微信输入法里的
> “语音输入方式”配对（见下文）。默认快捷键为 `左 Ctrl + 左 Win`。

## 功能

- 通过 Windows BLE 连接小米遥控器 2 Pro
- 将方向、确认、返回、音量、主页、菜单等按键映射为键盘操作
- 接收遥控器 ATVV 麦克风音频并路由至 VB-CABLE
- 支持微信输入法的“启动语音输入”（点按开/关）和“按住说话”两种语音输入方式
- 按下 Mic 开始微信语音输入，松开后保留尾音并停止提交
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
2. 选一种 **语音输入方式**，并在本软件的“触发方式”里选与它配对的那一项：

   | 微信输入法 · 语音输入方式 | 本软件 · 触发方式 | 遥控器语音键的行为 |
   | --- | --- | --- |
   | 启动语音输入 | 点按开/关 | 按下时点按一次快捷键启动，松开时再点按一次停止并提交 |
   | 按住说话 | 按住说话 | 按下时按住快捷键开始录音，松开时松开快捷键结束并提交 |

   两边必须一致。微信输入法停在“启动语音输入”时，按住再松开只算按了一下，会话不会结束（本软件会在松开 8 秒后代为停止并提示）。
3. 微信语音快捷键设为 `左 Ctrl + 左 Win`；如果改用其他快捷键，本软件中的 Mic 映射也必须保持一致。
4. 按下遥控器 Mic 时，本软件确保微信输入法进入语音会话——没有会话就发出快捷键并开始传声；如果发现它已经有一个会话（比如事先用键盘或鼠标开过），会先把它停掉再重新开启。
5. 说话期间持续按住遥控器 Mic；松开时软件保留尾音，确认本次按下的语音会话还在，再结束它。按下时没能唤起的话，松开不会误开一个新会话。

软件通过微信输入法的“语音输入”小窗口判断它有没有正在进行的会话，所以按下的结果始终是“开着”、松开的结果始终是“关着”，不会因为中途用键盘或鼠标开过一次而反过来。

> [!NOTE]
> 按住说话期间快捷键处于按住状态，这时再按遥控器上的其它按键或键盘上的键，会被系统当成组合键（例如快捷键是 `左 Ctrl` 时，“确定”就是 `Ctrl + Enter`）。录音期间请只按着语音键。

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
