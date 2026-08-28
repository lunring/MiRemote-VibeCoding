const READ_CHARACTERISTIC_IOCTL = 0x80018483;
const EXPECTED_OUTPUT_LENGTH = 9;
const HEARTBEAT_INTERVAL_MS = 5000;
const RECONNECT_DELAY_MS = 1000;

let host = "127.0.0.1";
let port = 30684;
let connection = null;
let output = null;
let writeChain = Promise.resolve();
let reconnectTimer = null;
let hookInstalled = false;

function asciiBytes(text) {
  const result = [];
  for (let index = 0; index < text.length; index++) {
    result.push(text.charCodeAt(index) & 0xff);
  }
  return result;
}

function hex(pointer, length) {
  if (pointer.isNull() || length <= 0) return "";
  const bytes = pointer.readByteArray(length);
  if (bytes === null) return "";
  const view = new Uint8Array(bytes);
  let result = "";
  for (let index = 0; index < view.length; index++) {
    result += view[index].toString(16).padStart(2, "0");
  }
  return result;
}

function scheduleReconnect() {
  if (reconnectTimer !== null) return;
  reconnectTimer = setTimeout(() => {
    reconnectTimer = null;
    connectToHub();
  }, RECONNECT_DELAY_MS);
}

function markDisconnected(currentOutput) {
  if (output !== currentOutput) return;
  output = null;
  connection = null;
  scheduleReconnect();
}

function emit(payload) {
  const currentOutput = output;
  if (currentOutput === null) {
    scheduleReconnect();
    return;
  }
  const line = JSON.stringify(payload) + "\n";
  writeChain = writeChain
    .then(() => currentOutput.writeAll(asciiBytes(line)))
    .catch(() => markDisconnected(currentOutput));
}

async function connectToHub() {
  if (output !== null) return;
  try {
    const currentConnection = await Socket.connect({
      family: "ipv4",
      host: host,
      port: port
    });
    connection = currentConnection;
    output = currentConnection.output;
    emit({ kind: "ready", pid: Process.id, hook_installed: hookInstalled });
  } catch (_error) {
    connection = null;
    output = null;
    scheduleReconnect();
  }
}

function installHook() {
  if (hookInstalled) return;
  const ntdll = Process.findModuleByName("ntdll.dll");
  const target = ntdll ? ntdll.findExportByName("NtDeviceIoControlFile") : null;
  if (target === null) {
    emit({ kind: "error", message: "NtDeviceIoControlFile export not found" });
    return;
  }
  Interceptor.attach(target, {
    onEnter(args) {
      this.capture = args[5].toUInt32() === READ_CHARACTERISTIC_IOCTL;
      if (this.capture) {
        this.output = args[8];
        this.outputLength = args[9].toUInt32();
      }
    },
    onLeave(retval) {
      if (!this.capture || retval.toUInt32() !== 0 || this.output.isNull()) return;
      try {
        if (this.outputLength === EXPECTED_OUTPUT_LENGTH) {
          emit({
            kind: "gatt_read",
            raw: hex(this.output, this.outputLength)
          });
          // HID Tap 是旁路抄送：Windows 仍会处理同一份报告。
          // hub 已连接时清掉原生 F5（遥控器 Mic）和全部音量 usage，改由应用接管。
          // Mic/F5 必须在进入 Windows 键盘栈前清除，否则微信输入法可能把第一次
          // Ctrl+Win 看成 F5+Ctrl+Win，只在 Mic 松开后的第二次快捷键才响应。
          // onLeave 在返回调用方之前执行，此处修改缓冲有效。
          //
          // 抑制契约：应用侧 LL hook 对音量键只按「200ms 内 hub 刚转发过」的相关
          // 窗口兜底（实体键盘音量键必须保持可用），因此这里的擦除是唯一的设备级
          // 抑制手段：上方转发与下方擦除必须同生共死。任何 usage 读写失败都要
          // 逐项 try/catch 清完剩余项，并向 hub 上报 erase_error，避免整段放弃后
          // 出现「已注入 + 原生漏网」双发。
          if (output !== null) {
            let eraseError = null;
            for (let offset = 3; offset + 1 < EXPECTED_OUTPUT_LENGTH; offset += 2) {
              try {
                const usage = this.output.add(offset).readU16();
                if (
                  usage === 0x003e ||
                  usage === 0x007f ||
                  usage === 0x0080 ||
                  usage === 0x0081 ||
                  usage === 0x00e2 ||
                  usage === 0x00e9 ||
                  usage === 0x00ea
                ) {
                  this.output.add(offset).writeU16(0);
                  if (this.output.add(offset).readU16() !== 0) {
                    throw new Error("usage@" + offset.toString(16) + " not zeroed after write");
                  }
                }
              } catch (error) {
                eraseError = String(error);
              }
            }
            if (eraseError !== null) {
              emit({ kind: "erase_error", message: eraseError });
            }
          }
        }
      } catch (error) {
        emit({ kind: "error", message: String(error) });
      }
    }
  });
  hookInstalled = true;
}

setInterval(() => {
  if (output === null) {
    scheduleReconnect();
  } else {
    emit({ kind: "heartbeat", pid: Process.id });
  }
}, HEARTBEAT_INTERVAL_MS);

rpc.exports = {
  async init(_stage, parameters) {
    host = (parameters && parameters.host) || host;
    port = (parameters && parameters.port) || port;
    installHook();
    await connectToHub();
  }
};

// LoadLibrary 注入后部分 Gadget 版本不会立刻调 init：脚本加载时主动挂钩并连 hub
try {
  installHook();
  connectToHub();
} catch (_error) {
  // init 路径仍会重试
}
