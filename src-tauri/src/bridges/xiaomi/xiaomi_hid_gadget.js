// WUDFHost 把 I/O 请求缓冲交回内核反射器（WUDFRd.sys）的内部 IOCTL，并非读
// GATT 特征。输入 8 字节 = {u32 请求标识, u8 方向（1=内核→用户态，2=用户态→
// 内核），u8 缓冲序号}（据反汇编 WUDFHost.exe / WUDFRd.sys）。遥控器输入报告
// （9 字节：01 00 00 + usage×3）走「用户态 → 内核」方向：内核在本调用返回前
// 就把它拷进 HID 读取请求，onLeave 里再改缓冲影响不到 Windows。
const WUDF_BUFFER_TRANSFER_IOCTL = 0x80018483;
const EXPECTED_OUTPUT_LENGTH = 9;
const HEARTBEAT_INTERVAL_MS = 5000;
const RECONNECT_DELAY_MS = 1000;

let host = "127.0.0.1";
let port = 30684;
let connection = null;
let output = null;
// connectToHub 会同时从顶层代码和 rpc.exports.init 进入，只允许一个连接在途
let connecting = false;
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
  // 两个入口同时进来时后到的直接返回：否则会建出两条连接，后一条顶掉前一条，
  // hub 却还附着在被顶掉的那条上，等它被回收就断开（实测每次启动首个连接
  // 约 100ms 即断，疑似就是这个原因）。
  if (output !== null || connecting) return;
  connecting = true;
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
  } finally {
    connecting = false;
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
      this.capture = args[5].toUInt32() === WUDF_BUFFER_TRANSFER_IOCTL;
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
          // Mic/F5 必须在进入 Windows 键盘栈前清除，否则微信输入法可能把第一次
          // Ctrl+Win 看成 F5+Ctrl+Win，只在 Mic 松开后的第二次快捷键才响应。
          //
          // 但下面的擦除拦不住任何键：内核在调用返回前已把缓冲拷走，onLeave 里
          // 再清 usage 改的只是 WUDFHost 自己用完的副本（实测每次按 Mic，原生 F5
          // 都照常到达应用键盘钩子）。原生 F5 与音量键实际都会进入 Windows，拦截
          // 靠应用侧 LL hook：F5 按 ATVV 信号关联后吞掉，音量只按「200ms 内 hub
          // 刚转发过」的相关窗吞（实体键盘音量键必须保持可用）。
          // 要做真正的设备级抑制只能在 onEnter 改（仅「用户态 → 内核」方向，
          // 未实测），且 onLeave 仍须把原始报告转发给 hub——音量/方向键的映射
          // 依赖它。擦除代码暂时保留，erase_error 只说明写入失败，没有它也不
          // 代表原生键没漏进 Windows。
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
