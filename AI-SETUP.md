# AI 一键配置说明（Signal Light）

本文档写给 **AI 编程助手**（Claude Code 等）：用户会把 ESP32-C3 红绿灯插到电脑上，然后让你按本文档把整套系统配置到可用。请严格按步骤执行，**每一步先验证再继续**；标注 🧑 的步骤必须让用户肉眼确认灯效，不能跳过或自行假设结果。

适用环境：macOS（Apple Silicon / Intel），用户已插入 ESP32-C3 红绿灯（USB）。

## 原则

1. 灯效（颜色、亮灭方向）只有人能观察，**每个点灯验证都要向用户提问确认**。
2. 商家的引脚/极性描述不可信，以实测为准。
3. 破坏性操作（擦除固件）前必须先备份。
4. 任何一步验证失败，停下排查，不要带病继续。

## 步骤 1：环境探测

```bash
ls /dev/cu.usbmodem*          # 应出现设备，记下路径，下文记为 $PORT
```
若无设备：让用户确认 USB 线是数据线（非纯充电线）、换个口重插。

```bash
command -v cargo || brew install rust
python3 -m venv /tmp/sl-venv && /tmp/sl-venv/bin/pip install -q pyserial esptool mpremote
```

## 步骤 2：读芯片信息 + 备份出厂固件（必做）

```bash
/tmp/sl-venv/bin/esptool --port $PORT flash-id
```
预期看到 `ESP32-C3`、flash 大小（一般 4MB）和 **MAC 地址——记下来**，后面 WiFi 配置要用。

```bash
mkdir -p ~/Backups
/tmp/sl-venv/bin/esptool --port $PORT read-flash 0 0x400000 ~/Backups/esp32c3-lamp-factory-$(date +%Y%m%d).bin
```
（0x400000 对应 4MB flash，如芯片信息显示不同容量请相应调整。）

## 步骤 3：烧录 MicroPython + 本项目固件

```bash
# 从 micropython.org/download/ESP32_GENERIC_C3/ 获取最新稳定版 bin（curl 下载）
/tmp/sl-venv/bin/esptool --chip esp32c3 --port $PORT erase-flash
/tmp/sl-venv/bin/esptool --chip esp32c3 --port $PORT write-flash -z 0x0 <micropython.bin>
sleep 3
/tmp/sl-venv/bin/mpremote connect $PORT fs cp firmware/esp32c3/main.py :main.py
/tmp/sl-venv/bin/mpremote connect $PORT reset
```
🧑 重启瞬间会跑自检（红→黄→绿各闪 300ms），问用户是否看到。

## 步骤 4：协议与极性验证 🧑

```bash
/tmp/sl-venv/bin/python - <<'EOF'
import serial, time, glob
s = serial.Serial(glob.glob('/dev/cu.usbmodem*')[0], 115200, timeout=2)
time.sleep(2); s.reset_input_buffer()
for name, cmd in [('PING', b'PING\n'), ('只红', b'R100Y0G0\n'), ('只黄', b'R0Y100G0\n'),
                  ('只绿', b'R0Y0G100\n'), ('半亮绿', b'R0Y0G30\n'), ('全灭', b'R0Y0G0\n')]:
    s.write(cmd); s.flush()
    print(name, '->', s.readline().decode().strip())
    time.sleep(3)
s.close()
EOF
```
全部命令应回 `OK`（PING 回 `PONG ...`）。**问用户看到的顺序是否为：红→黄→绿→暗绿→灭**：
- 灯效相反（该亮的灭）→ 改 `firmware/esp32c3/main.py` 的 `ACTIVE_LOW`，重新 cp + reset 后重测；
- 颜色错位 → 调整 `CHANNELS` 里的 GPIO 编号重测；
- 某路始终不亮 → 硬件问题，建议换货（有先例）。

## 步骤 5：（可选，推荐）WiFi 模式

问用户要 WiFi 名称和密码（提示：密码只写入板上文件，不进 git）。注意 MicroPython 不支持 802.1X 企业认证网络。

```bash
cat > firmware/esp32c3/wifi.json <<EOF
{"ssid": "<SSID>", "password": "<PASSWORD>", "hostname": "signal-light", "port": 3888}
EOF
/tmp/sl-venv/bin/mpremote connect $PORT fs cp firmware/esp32c3/wifi.json :wifi.json
/tmp/sl-venv/bin/mpremote connect $PORT reset && sleep 12
ping -c 2 signal-light.local        # mDNS 通则直接可用
arp -a | grep -i "<步骤2记下的MAC>"  # mDNS 不通时用它找灯的 IP
```
用找到的地址做 TCP 验证（把 HOST 换成 `signal-light.local` 或 IP）：
```bash
/tmp/sl-venv/bin/python -c "
import socket
s = socket.create_connection(('HOST', 3888), timeout=5)
s.sendall(b'PING\n'); print(s.recv(64))
s.sendall(b'R0Y0G100\n'); print(s.recv(64)); import time; time.sleep(2)
s.sendall(b'R0Y0G0\n'); print(s.recv(64)); s.close()"
```
🧑 绿灯应亮 2 秒。若 TCP 命令响应超时但 ping 正常，检查固件是否为本仓库版本（含 WiFi 省电修复）。

## 步骤 6：构建 Rust 运行时 + 本机配置

```bash
cargo test --manifest-path native/Cargo.toml     # 应全部通过
cargo build --manifest-path native/Cargo.toml --release
cp local.env.example local.env
```
编辑 `local.env`：
- WiFi 模式：`SIGNAL_LIGHT_TCP_ADDR`（mDNS 通就用默认域名，否则填 `IP:3888`）+ `SIGNAL_LIGHT_LAMP_MAC`（步骤 2 的 MAC，IP 漂移后可自动找回）；
- 有线模式：`SIGNAL_LIGHT_DRIVER=esp32-serial`。

## 步骤 7：完整链路验证 🧑

```bash
./scripts/signal-light play working && sleep 6
./scripts/signal-light play permission && sleep 6
./scripts/signal-light play attention && sleep 6
./scripts/signal-light play off && ./scripts/signal-light status
```
问用户是否依次看到：黄色呼吸 → 红色快呼吸 → 绿色呼吸 → 熄灭。status 的 `display_signal` 应为 `off`。

## 步骤 8：接入 Agent

```bash
./scripts/install-hooks        # 向导式安装 Claude Code / Codex hooks（写前自动备份）
```
提醒用户：① 已打开的 Claude Code 会话要退出重进才生效；② Codex 需在其会话里执行 `/hooks` 信任一次。

可选，Claude 桌面客户端（仅 Cowork/agent 模式）：
```bash
./scripts/install-cowork-watch   # LaunchAgent 常驻，卸载加 --uninstall
```

## 步骤 9：真实场景收尾验证 🧑

让用户在接入的 Agent 里随便发起一个任务，确认：干活时黄呼吸 → 任务结束绿呼吸约 1 分钟 → 自动熄灭。全灭是正常待机态。

## 常见坑速查

| 症状 | 原因/处理 |
|---|---|
| 灯全程不亮但 status 正常 | 灯地址不对：`arp -a` 按 MAC 找 IP 填入 local.env；查 server.log |
| 部署固件时串口报错 multiple access | server 占着串口：`pkill -f "signal-light-native server"` 后立即操作 |
| WiFi 延迟大/丢包/mDNS 失效 | 固件需含 `wlan.config(pm=PM_NONE)`（本仓库版本已含） |
| 灯长期黄/绿不灭 | 看 status 里哪个会话挂着；超时参数见 README 配置表 |
| Claude 桌面 Chat 模式不亮灯 | 设计如此：Chat 无本地数据源，仅 Cowork 支持 |
