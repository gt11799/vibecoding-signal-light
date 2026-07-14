# Vibecoding Signal Light（ESP32 红绿灯 Fork）

> 给 AI Agent 一个看得见的状态灯：黄灯呼吸 = 在干活，红灯呼吸 = 需要你，绿灯呼吸 = 干完了。

本仓库 fork 自 [starlight36/vibecoding-signal-light](https://github.com/starlight36/vibecoding-signal-light)（MIT License），在其 Rust 运行时（hooks → 常驻 server → 驱动 → 硬件）之上做了一系列修改，把硬件后端换成了廉价的 **ESP32-C3 成品红绿灯**（淘宝"Mini Traffic Light"类产品），并加入 WiFi 无线模式、Claude 桌面客户端支持和一套超时灭灯机制。

## 相对上游的修改

- **硬件后端**：上游只支持 MCP2221A USB-HID。本 fork 新增两个驱动：
  - `esp32-serial` — USB 数据线直连（原生 USB Serial/JTAG，无需驱动程序）；
  - `esp32-tcp` — **WiFi 无线模式**：灯插任意 USB 充电头供电，主机经局域网 TCP 控制。支持 mDNS 域名（`signal-light.local`），mDNS 不可用的网络（企业 AP 常过滤组播）可配 IP，且内置 **ARP 自动发现**——DHCP 换了 IP 后驱动按灯的 MAC 地址自动找回，无需改配置。
- **配套固件**（`firmware/esp32c3/`）：MicroPython 固件，USB 串口与 TCP **双通道同时监听同一行协议**（`R<0-100>Y<0-100>G<0-100>`，绝对亮度百分比，幂等），LEDC 硬件 PWM 呼吸调光，上电自检。
- **灯语重定义**（对齐 [vibesignal](https://github.com/yzhao062/vibesignal) 的语义，闪烁全部改为呼吸）：

  | 灯效 | 含义 |
  |---|---|
  | 黄色呼吸（慢） | Agent 在干活 |
  | 红色呼吸（快） | 需要你批准 / Agent 被阻塞 |
  | 绿色呼吸（慢） | 任务完成 / 等你回复，**1 分钟后自动消失** |
  | 绿色常亮 | 空闲（1 分钟后熄灭） |
  | 全灭 | 正常待机态，任何新事件立即点亮 |

- **超时灭灯机制**（防止陈旧状态永久占灯）：
  - 绿色类状态（done/attention/idle）60 秒无更新自动过期熄灭（`SIGNAL_LIGHT_ATTENTION_STALE_SECONDS` / `SIGNAL_LIGHT_IDLE_SLEEP_SECONDS`）；
  - 黄/红等动画状态 10 分钟无新事件熄灭（`SIGNAL_LIGHT_DISPLAY_SLEEP_SECONDS`）；
  - working 会话 30 分钟无活动、或属主进程退出即被清理（上游已有，保留）。
- **Claude 桌面客户端（Cowork）支持**：桌面 app 不执行 hooks，新增 `cowork-watch` 子命令 tail 其会话 transcript 推断状态（thinking/working/blocked/疑似等审批/完成），带保活与去重，`scripts/install-cowork-watch` 一键装成 LaunchAgent 常驻。注意：仅支持 Cowork（agent 模式）；Chat 普通对话在本地没有可监听的数据源。
- **本机配置分离**：机器相关配置（灯的 IP/MAC、驱动选择）放 `local.env`（gitignored），代码与脚本保持通用，见 `local.env.example`。

## 硬件

任意 ESP32-C3 板 + 三色 LED 均可。参考硬件是带 ESP32-C3 SuperMini 的成品红绿灯，实测接线（**商家文档标注的极性是错的，务必刷完固件跑点灯序列实测**）：

| 通道 | 引脚 | 极性 |
|---|---|---|
| 红 | GPIO1 | 低电平点亮 |
| 黄 | GPIO2 | 低电平点亮 |
| 绿 | GPIO3 | 低电平点亮 |

固件烧录与协议细节见 [`firmware/esp32c3/README.md`](firmware/esp32c3/README.md)。上游的 MCP2221A 后端仍然保留可用（`SIGNAL_LIGHT_DRIVER=mcp2221`），接线方式见上游 README。

## 快速开始

**推荐方式**：把本仓库交给 Claude Code 等 AI 编程助手，让它按照 [`AI-SETUP.md`](AI-SETUP.md) 一键配置——该文档为 AI 编写，包含每一步的验证方法与常见坑。

前置条件：macOS、Rust stable/Cargo，以及真实点灯时使用的 ESP32-C3 红绿灯。没有硬件也可以先完成下方的 dry-run。macOS 尚未安装 Rust 时可执行：

```bash
brew install rust
cargo --version
rustc --version
```

手动路径概要：

```bash
# 1. 烧录固件（详见 firmware/esp32c3/README.md，先备份出厂固件！）
# 2. 构建 Rust 运行时
cargo build --manifest-path native/Cargo.toml --release --locked
# 3. 本机配置
cp local.env.example local.env   # 按需填灯的地址 / MAC / 驱动
# 4. 验证点灯（人工确认颜色与方向）
./scripts/signal-light play working && sleep 5 && ./scripts/signal-light play off
# 5. 接入 Agent
./scripts/install-hooks              # Claude Code / Codex hooks 向导
./scripts/install-cowork-watch       # 可选：Claude 桌面客户端监听（LaunchAgent 常驻）
```

### 无硬件本地试运行

下面的命令不会连接串口、网络或 MCP2221A；它们用于验证构建产物、CLI 和灯效帧序列：

```bash
cargo test --manifest-path native/Cargo.toml --locked
cargo build --manifest-path native/Cargo.toml --release --locked
./scripts/signal-light --help
./scripts/signal-light play working --dry-run
./scripts/signal-light test --dry-run
```

`play ... --dry-run` 会输出一次指定灯效的亮度帧，`test --dry-run` 会输出红 → 黄 → 绿 → 全亮的接线测试序列。

## 传输模式

固件双通道**同时**在线，主机侧任选其一：

| 模式 | 驱动 | 连接 | 适用 |
|---|---|---|---|
| 有线 | `SIGNAL_LIGHT_DRIVER=esp32-serial` | USB 数据线（`/dev/cu.usbmodem*` 自动发现） | 免网络配置，灯挂在电脑上 |
| 无线 | `SIGNAL_LIGHT_DRIVER=esp32-tcp`（默认） | WiFi + TCP 3888 | 灯用充电头供电放任意位置 |

无线模式需要在板上放 `wifi.json`（见 `firmware/esp32c3/wifi.json.example`，含 SSID/密码，不要提交进 git）。灯离线时驱动静默丢帧并按 5 秒退避重连，绝不拖垮 server 或 Agent 的 hooks。

## 配置样例

- 主机配置：复制 [`local.env.example`](local.env.example) 为 gitignored 的 `local.env`，其中分别给出了 WiFi、USB 串口和 MCP2221A 三种模式。
- 板上 WiFi 配置：复制 [`firmware/esp32c3/wifi.json.example`](firmware/esp32c3/wifi.json.example) 为 gitignored 的 `firmware/esp32c3/wifi.json`，再填写真实 SSID 和密码。
- 不要把真实 IP、MAC、SSID、密码或本机路径写回 `*.example` 文件；这些示例文件只保留可公开的占位值。

## 配置参考（环境变量，均可写入 `local.env`）

| 变量 | 默认 | 说明 |
|---|---|---|
| `SIGNAL_LIGHT_DRIVER` | `esp32-tcp`（wrapper 注入） | `mcp2221` / `esp32-serial` / `esp32-tcp` |
| `SIGNAL_LIGHT_TCP_ADDR` | `signal-light.local:3888` | 灯的地址；mDNS 不通时填 `IP:3888` |
| `SIGNAL_LIGHT_LAMP_MAC` | 无 | 灯的 WiFi MAC；设置后 IP 变化可经 ARP 自动找回 |
| `SIGNAL_LIGHT_SERIAL_PORT` | 自动发现 | 有线模式的串口设备路径 |
| `SIGNAL_LIGHT_IDLE_SLEEP_SECONDS` | 600（wrapper 注入 60） | 空闲绿灯多久熄灭 |
| `SIGNAL_LIGHT_ATTENTION_STALE_SECONDS` | 60 | done/等回复的绿呼吸多久过期 |
| `SIGNAL_LIGHT_DISPLAY_SLEEP_SECONDS` | 600 | 黄/红动画无新事件多久熄灭 |
| `SIGNAL_LIGHT_COWORK_*` | 见 `native/src/cowork_watch.rs` | Cowork 监听的轮询/判定阈值 |

提交 runtime 改动前，建议执行与 GitHub Actions 一致的本地检查：

```bash
cargo fmt --manifest-path native/Cargo.toml --check
cargo clippy --manifest-path native/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path native/Cargo.toml --locked
cargo test --manifest-path native/Cargo.toml --release --locked
```

## 故障排查

- **灯不亮**：`./scripts/signal-light status` 看 server 视角 → `arp -a | grep -i <灯的MAC>` 看灯的真实 IP → 看 `~/Library/Application Support/signal-light/server.log`（有 `lamp moved ... found via ARP` 说明自动发现在工作）。
- **灯效反了**（该亮的灭）：板子极性与固件 `ACTIVE_LOW` 不符，改 `firmware/esp32c3/main.py` 里的常量重新部署。
- **hooks 装了灯不动**：hooks 在 Claude Code 会话启动时加载，装之前打开的窗口需要退出重进。
- **维护固件时串口被占**：`pkill -f "signal-light-native server"` 后立即操作（server 会被下个 hook 自动拉回）。

## License

MIT，与上游一致。上游项目：[starlight36/vibecoding-signal-light](https://github.com/starlight36/vibecoding-signal-light)；灯语语义参考 [yzhao062/vibesignal](https://github.com/yzhao062/vibesignal)。
