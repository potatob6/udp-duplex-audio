# udp-duplex-audio

Windows 上的**双向 UDP 音频传输**小工具，两端都只传**未压缩 PCM**（48 kHz / 立体声 / 16-bit）：

```text
┌──────────── client ────────────┐            ┌──────────── server ────────────┐
│ 麦克风 ──采集──► 48k/2/i16 ────┼── UDP ────►│ 抖动缓冲 ──播放──► CABLE Input │
│                                │            │                                │
│ 扬声器 ◄─播放── 48k/2/i16 ◄────┼── UDP ◄────│ 系统声音回环采集 ◄── 系统播放设备 │
└────────────────────────────────┘            └────────────────────────────────┘
                                                    CABLE Output 可被其他软件当麦克风
```

- **server**：把运行 server 的机器上的系统声音（WASAPI loopback）发给客户端播放；同时接收客户端的
  麦克风，写入虚拟声卡的播放端（默认自动找 VB-Cable 的 “CABLE Input”）。
- **client**：采集客户端所在机器的麦克风发给 server；接收 server 的系统声音并播放。
- **client 不写磁盘**：不保存、不缓存、不创建文件；只读取 exe 同目录的
  `config.cfg` 和可选提示音 WAV（不存在也不创建），所有运行状态只在内存和网络中。

> 需要先安装虚拟声卡（推荐 [VB-Cable](https://vb-audio.com/Cable/)），它不是本程序
> 能代替的：Windows 要求有一个“麦克风设备”供其它软件选择，只有驱动级虚拟声卡才能
> 提供这个设备。安装后：server 写 `CABLE Input`，其它软件把麦克风选为 `CABLE Output`。

## 功能与限制

- 传输格式固定：48 kHz、双声道、16-bit 有符号整数（小端交错）；**不压缩、不编码**。
- 每包 240 帧 = **5 ms**，整包 988 字节，低于常见 MTU，避免 IP 分片。
- 单向码率约 **1.536 Mbps**，双向合计约 **3.07 Mbps**；适合局域网/有线网络。
- 接收端有抖动缓冲：默认 server 60 ms、client 80 ms，可命令行调整。
- `--stats` 会显示麦克风/系统声音的峰值电平（dBFS）和收包统计，便于排查“没声音”。
- 丢包补静音、重复包丢弃、迟到包丢弃、乱序重排；缓冲积压超限时丢旧数据，避免
  延迟无限增长。
- 设备采样率不是 48 kHz 时（例如 44.1 kHz 麦克风）使用线性插值重采样；设备混音格式
  为 16/24/32-bit 整数或 32-bit 浮点时都会转换。**这不属于压缩**。
- client 支持全局热键：默认 `F9` 屏蔽麦克风发送（继续发送静音包），`F10` 屏蔽扬声器
  播放（仍然接收音频流）；可用 `config.cfg` 或命令行改写。
- 屏蔽/恢复麦克风时可播放本地提示音：自动使用系统已安装的 TeamSpeak 3 女声
  `sound_muted.wav` / `sound_resumed.wav`（只读，不随本项目分发），找不到时使用内置提示音。
- client 剪贴板同步：用 Windows `AddClipboardFormatListener` 事件驱动监听（不轮询比较），
  把文字和图像剪贴板内容通过 TCP 同步到 server 的剪贴板；server 同时把新内容留档到
  `%USERPROFILE%\Documents\udp-duplex-audio`（文字 `text-{时间戳}.txt`，图像 `image-{时间戳}.png`）。
- client 以**系统托盘**方式运行：不显示控制台窗口；右键托盘图标可选择“显示信息”
  （查看完整运行日志）或“退出”（结束整个程序）。
- client 可选读取 exe 同目录的 `hotkeys.txt`，把其中的全局热键经 TCP 发到 server；
  server 在运行它的机器上注入对应键盘事件，让注册了这些热键的程序收到 `WM_HOTKEY`。
- client 可选配置截图热键（`config.cfg` 的 `screenshot`）：截取整个主屏幕并写入本机剪贴板，
  同时播放独立的短提示音；截图只写入剪贴板，不写盘。
- UDP 只承载音频；热键和剪贴板复用同一个 TCP 端口（不同帧类型）。
- client 读取 **client.exe 同目录**的 `config.cfg`（`mute_mic` / `mute_speaker` /
  `ip_port`，以及可选的 `mute_sound` / `unmute_sound` / `screenshot`），优先级为命令行 > config.cfg；
  文件不存在也不会创建。
- 同一时刻只服务一个客户端；新的握手会切换到新客户端。
- 没有加密、没有身份认证、没有 NAT 穿透；只建议在可信局域网使用，公网需自行
  VPN/端口映射并注意风险。
- 不做回声消除：client 用外放时，麦克风会拾取到服务器声音，建议戴耳机。
- 需要 Windows 10/11；音频部分基于 WASAPI 共享模式。

## 构建

要求 Rust 1.85+（项目使用 edition 2024）。

```powershell
cargo build --release
# 产物：
#   target\release\server.exe
#   target\release\client.exe
```

依赖：`wasapi`（WASAPI 绑定）、`windows`（Win32 API）和 `image`（PNG/BMP 编解码）。

## 安装虚拟声卡

1. 安装 [VB-Cable](https://vb-audio.com/Cable/)（免费版即可），按提示重启。
2. 安装后 Windows 会出现：
   - 播放设备：`CABLE Input (VB-Audio Virtual Cable)` —— **server 写这里**；
   - 录音设备：`CABLE Output (VB-Audio Virtual Cable)` —— **其它软件选这里当麦克风**。
3. 不需要把 `CABLE Input` 设为系统默认播放设备；server 通过 `--output` 精确选择它。
   如果把它设为默认设备，server 的系统声音回环可能采到自己的虚拟麦克风，产生回声。
4. VB-Cable 安装器有时会把 `CABLE Input` / `CABLE Output` 设成系统默认设备。建议安装后
   到“设置 → 系统 → 声音”把默认播放设备改回扬声器、默认录音设备改回真实麦克风，
   只在需要的软件里单独选择 `CABLE Output`。

VoiceMeeter 用户也可以工作：server 会自动匹配 `VoiceMeeter Input` / `VoiceMeeter VAIO`，
也可以用 `--output` 指定具体设备。

## 使用

### server（被连接的一端）

```powershell
# 默认监听 UDP 40000；自动找 CABLE Input；
# 回环采集 Windows 默认播放设备，并自动跟随默认设备切换
.\server.exe

# 常用：指定端口 + 每 5 秒打印统计
.\server.exe --port 40000 --stats

# 先看看系统里有哪些设备
.\server.exe --list-devices

# 指定虚拟麦克风输出与系统声音来源
.\server.exe --output "CABLE Input" --loopback "扬声器"

# 机器上没有虚拟声卡时，先临时输出到默认播放设备（客户端麦克风会从扬声器出来）
.\server.exe --output default
```

启动后会打印 server 可连接的 IP，例如：

```text
监听 UDP 0.0.0.0:40000；客户端可连接 192.168.1.10:40000
```

把 `192.168.1.10:40000` 告诉客户端。若客户端连不上，先放行 Windows 防火墙 UDP/TCP 入站：

```powershell
# 管理员 PowerShell：放行 UDP 音频和 TCP 剪贴板/远程热键（二者使用同一端口号）
netsh advfirewall firewall add rule name="udp-duplex-audio server UDP" ^
  dir=in action=allow protocol=UDP localport=40000
netsh advfirewall firewall add rule name="udp-duplex-audio server TCP" ^
  dir=in action=allow protocol=TCP localport=40000
```

### client（发起连接的一端）

client 是 Windows GUI 程序，双击后**不显示控制台窗口**，只出现在系统托盘：

- 右键托盘图标 → **显示信息**：打开只读窗口，显示与原来 CLI 相同的运行日志；
- 右键托盘图标 → **退出**：删除托盘图标并结束整个 client 进程。

```powershell
# 直接双击或从命令行启动，均不会弹出控制台
.\client.exe --server 192.168.1.10:40000

# --help / --version / --list-devices 改用对话框显示
.\client.exe --help
```

client 启动后先握手（每 250 ms 发一次 HELLO，默认 5 秒超时），成功后开始双向传输。
运行中每 2 秒发一次心跳 HELLO，服务器会回 ACCEPT；服务器重启后客户端能自动重新接上。

在 Zoom / Discord / 游戏语音里，把**麦克风**选为 `CABLE Output (VB-Audio Virtual Cable)`，
即可把客户端麦克风送进这些软件。

### client 配置文件 config.cfg

client 会读取 **client.exe 同目录**的 `config.cfg`（只读；文件不存在也不会创建）：
```ini
# 切换屏蔽麦克风发送：屏蔽后仍然发静音包，保持时间轴和连接
mute_mic=F9

# 切换屏蔽扬声器播放：仍然接收并消费音频流，只是不输出声音
mute_speaker=F10

# 服务器地址（端口默认 40000）
ip_port=192.168.1.10:40000

# 可选：自定义麦克风屏蔽/恢复提示音（相对路径按 exe 所在目录解析）
# mute_sound=sound_muted.wav
# unmute_sound=sound_resumed.wav

# 可选：主屏幕截图快捷键；不配置就不启用截图功能（没有默认值）
# screenshot=Alt+X
```

- 键名不区分大小写，空行和 `#` / `;` 注释行忽略；值两端可带引号。
- 优先级：**显式命令行参数 > config.cfg > 默认值**。
- 热键未在命令行和配置中出现时，默认 `F9` / `F10`；`screenshot` 没有默认值，未配置则不启用截图。
- `ip_port` 没有默认值；命令行和配置都没有时，client 会报错并提示提供方式。
- 热键支持 `F1`..`F24`、字母/数字、`Ctrl`/`Alt`/`Shift`/`Win` 组合，以及
  `Space`、`Tab`、`Enter`、`Esc`、方向键等常用键名，例如 `Ctrl+Alt+M`。
- 热键是 Windows 全局热键；注册失败（被其它程序占用）只打印警告，不影响音频传输。

对应的命令行参数：`--mute-mic <热键>`、`--mute-speaker <热键>`、`--server <地址>`、
`--mute-sound <WAV>`、`--unmute-sound <WAV>`、`--screenshot <热键>`。

### 屏幕截图

在 `config.cfg` 中配置（或通过 `--screenshot` 指定）：

```ini
screenshot=Alt+X
```

- 按下快捷键后，client 用 Windows GDI 截取**整个主屏幕**，并把图像写入本机剪贴板；
- 截图没有默认快捷键；未配置 `screenshot` 时不会注册截图热键，日志会提示截图功能未启用；
- 截图完成后播放一段独立的短提示音（单音 1320 Hz，80 ms，与静音/恢复提示音不同）；
- 截图只写入剪贴板，随后由已有的剪贴板同步链路发送给 server；client 不写盘；
- 截图使用主屏幕物理分辨率，高 DPI 下会切换线程 DPI 感知。

### 远程热键 hotkeys.txt

client 会读取 **client.exe 同目录**的 `hotkeys.txt`（只读；不存在也不会创建）。
文件每行一个热键，空行和 `#` 注释行忽略，例如：

```text
# 这些热键会在 client 端注册
Ctrl+Alt+P
Ctrl+P
```

- client 注册这些全局热键；按下后通过 **TCP** 把热键文本发给 server；
- server 使用 `SendInput` 在运行它的机器上注入对应键盘事件，让 server 上注册了该热键的程序收到
  `WM_HOTKEY`；
- 热键和剪贴板复用同一个 TCP 端口，但使用独立的 `HKEY` 帧；UDP 仍然只传音频；
- 热键文件由用户手动创建，client 不会写或修改它；
- 同一台机器同时运行 client/server 时，client 会短暂抑制刚发送的热键，避免 server
  注入后再次触发 client 形成回环。

注意：`SendInput` 产生的是真实键盘输入，也会作用于 server 当前焦点窗口；不要配置
会执行危险操作的热键。没有身份认证，只建议在可信局域网使用。以管理员权限运行的
程序可能受 UIPI 限制而收不到注入；安全桌面组合（如 Ctrl+Alt+Del）也无法注入。

### 麦克风提示音

按 F9 屏蔽/恢复麦克风时，client 会在**客户端本地播放**一段提示音（不会发送到服务器）：

1. 命令行 `--mute-sound` / `--unmute-sound` 指定的 WAV；
2. `config.cfg` 的 `mute_sound` / `unmute_sound`；
3. 自动探测系统已安装的 TeamSpeak 3 女声包（只读使用，不随本项目分发）：
   兼容 `sound_muted.wav` / `sound_resumed.wav`、`mute.wav` / `unmute.wav`，
   以及 `default_female`、`default`、`default_speech` 声音包；
4. 以上都没有时，使用程序内置的两段短提示音（降调=静音，升调=恢复）。

截图成功写入剪贴板后会播放独立的单音提示音：1320 Hz、80 ms，与静音/恢复的两音提示音不同。

提示音只支持 PCM/浮点 WAV（TS3 的 WAV 是 16-bit PCM，可直接使用）。提示音会和远端
声音混在一起从同一个播放设备输出；提示音属于本地操作反馈，**即使屏蔽扬声器也会播放**。
TS3 的音频文件版权归 TeamSpeak Systems，本项目**不打包、不复制**它们，只在系统已安装
TS3 时读取；你也可以把两个 WAV 放到 client.exe 同目录，或通过参数指定路径。

### 剪贴板同步

client 会把客户端剪贴板内容同步到 server（单向 client → server）：

- 监听方式：创建隐藏窗口并调用 `AddClipboardFormatListener`，在
  `WM_CLIPBOARDUPDATE` 事件里读取当前剪贴板；**由系统事件驱动，不轮询、不做定时比较**。
- 支持内容：
  - 文字：`CF_UNICODETEXT`；
  - 图像：`CF_DIB`，没有时用 `CF_DIBV5`（保留原始 DIB 字节，server 用相同格式写回）。
- 传输：client 与 server 的 **TCP 端口与 UDP 音频端口相同**（默认 40000），帧带长度和
  session 校验；图像几百 KB 到几十 MB 也不会被 UDP 分片影响。server 端 TCP 绑定失败时
  只禁用剪贴板，音频照常工作。
- 启动时同步一次当前剪贴板，之后只同步变化；同一台机器同时运行 client/server 时，
  client 用“上次发送内容”去重，避免 server 写剪贴板又触发 client 的无限回环。
- server 留档：每收到一帧新剪贴板内容，会在 `%USERPROFILE%\Documents\udp-duplex-audio` 下保存：
  - 文字：`text-{时间戳}.txt`，UTF-8；
  - 图像：`image-{时间戳}.png`（CF_DIB / CF_DIBV5 解码后保存为 PNG）；
  - 时间戳使用本地时间，格式 `YYYYMMDD-HHMMSS-mmm`，同毫秒重名时追加 `-1`、`-2`；
  - 目录不存在会自动创建；文字和图像同时存在时各保存一份；
  - 保存失败只记录错误，不影响剪贴板写入和音频传输。
- 限制：文字最大 8 MB，图像最大 64 MB；只支持 Windows 标准文字/DIB 图像格式，
  纯 `CF_BITMAP` 或文件拖放（`CF_HDROP`）不处理。
- 安全：没有认证，仅 session 校验，且剪贴板内容不加密；server 留档文件也包含完整的
  剪贴板内容，请自行清理 `%USERPROFILE%\Documents\udp-duplex-audio`，建议只在可信局域网使用，
  复制密码等敏感内容时请先停止 client。

在 client 复制文字或图片，到 server 上直接 Ctrl+V 即可。

### 参数

server：

| 参数 | 默认 | 说明 |
| --- | --- | --- |
| `--port <端口>` | 40000 | UDP 音频 / TCP 剪贴板与远程热键监听端口 |
| `--output <子串>` | 自动找虚拟声卡 | 虚拟麦克风对应的播放设备；`default` 表示系统默认播放设备 |
| `--loopback <子串>` | 系统默认播放设备（自动跟随） | 采集哪个播放设备的系统声音；不指定时跟随 Windows 默认播放设备，切换后约 1 秒自动重建采集；指定名称后固定 |
| `--buffer-ms <毫秒>` | 60 | 客户端麦克风的抖动缓冲，20..500 |
| `--stats` | 关 | 每 5 秒打印收发统计 |
| `--low-cpu` | 关 | 低 CPU 模式：系统声音每 20 ms 批量发送 4 个 5 ms 包，默认关闭 |
| `--list-devices` | — | 列出活动播放/采集设备后退出 |

client：

| 参数 | 默认 | 说明 |
| --- | --- | --- |
| `--server <地址>` | config.cfg 的 `ip_port` | 服务器 `IP[:端口]`，也支持第一个位置参数；与配置二者必填其一 |
| `--input <子串>` | 系统默认录音设备 | 麦克风采集设备 |
| `--output <子串>` | 系统默认播放设备 | 远端声音播放设备 |
| `--mute-mic <热键>` | config.cfg / `F9` | 切换屏蔽麦克风发送（继续发静音包） |
| `--mute-speaker <热键>` | config.cfg / `F10` | 切换屏蔽扬声器播放（仍然接收音频） |
| `--mute-sound <WAV>` | 自动找 TS3 女声/内置 | 屏蔽麦克风提示音文件 |
| `--unmute-sound <WAV>` | 自动找 TS3 女声/内置 | 恢复麦克风提示音文件 |
| `--buffer-ms <毫秒>` | 80 | 下行抖动缓冲，20..500 |
| `--max-buffer-ms <毫秒>` | 500 | 下行最大积压，超过就丢旧数据，100..2000 |
| `--connect-timeout-ms <毫秒>` | 5000 | 握手超时，500..60000 |
| `--stats` | 关 | 每 5 秒记录一次统计（在托盘“显示信息”窗口查看） |
| `--low-cpu` | 关 | 低 CPU 模式：麦克风每 20 ms 批量发送 4 个 5 ms 包，默认关闭 |
| `--list-devices` | — | 列出活动播放/采集设备后退出 |

`--input` / `--output` / `--loopback` 都按**名称子串**匹配（不区分大小写），匹配到多个
会报错并列出候选；写得更具体即可。

## 延迟与调优

典型端到端延迟约 100~150 ms，构成大致为：

- 5 ms 打包；
- server/client 抖动缓冲（60/80 ms）；
- 设备共享模式周期（通常 10 ms，回环采集和播放各一次）；
- 网络（局域网通常 < 5 ms）。

想要更低延迟：减小 `--buffer-ms`（例如 40/50），但 Wi-Fi 抖动大时更容易断音。
想要更稳：加大到 100/150。UDP 丢包会被补成静音，不会让程序退出。

`--low-cpu` 是可选的低 CPU 模式：默认每 10 ms 发送 2 个 5 ms 包；开启后改为每 20 ms
发送 4 个 5 ms 包，发送线程唤醒次数减半，代价是增加约 15 ms 的音频延迟。默认不开启，
只有显式传入 `--low-cpu` 才生效；server 和 client 可以分别开启。

## 无写盘说明

client 的代码路径中没有任何写文件操作：

- 只**读取** client.exe 同目录的 `config.cfg`、`hotkeys.txt` 和提示音 WAV；文件不存在时
  直接使用默认值或跳过，**不会创建**这些文件，也不会创建日志、缓存或录音文件；
- 剪贴板内容只在内存和 TCP 中处理，不在 client 落盘；server 会按上文在
  `%USERPROFILE%\Documents\udp-duplex-audio` 留档；
- 运行日志保存在内存（最多 5000 行），只在托盘的“显示信息”窗口查看，不写日志文件；
- 不写录音文件、不写缓存；
- 所有音频/抖动/会话状态都在内存里。

仓库里的 `tests/client_no_disk.rs` 会静态扫描 client 及其依赖模块的源码，禁止
`std::fs::write`、`File::create`、`OpenOptions`、`tempfile`、`remove_file` 等写盘调用，
只允许读取配置。配置读取本身还有“文件不存在返回 `None` 且不创建”的单元测试。

> Windows 自身（DLL 加载、系统日志、DNS 缓存、音频驱动等）可能产生系统级文件访问，
> 这不属于本程序的行为。client 的代码不打开或创建任何普通数据文件（可执行文件与
> 系统 DLL 由 Windows 加载器读取）。

## 协议

所有报文共用一个 24 字节头（小端）：

| 偏移 | 长度 | 字段 |
| --- | --- | --- |
| 0 | 4 | magic = `RTAU` |
| 4 | 1 | version = 1 |
| 5 | 1 | kind：1=HELLO，2=ACCEPT，3=AUDIO，4=BYE |
| 6 | 2 | flags（保留 0） |
| 8 | 4 | session（客户端随机会话号） |
| 12 | 4 | seq（每方向独立递增） |
| 16 | 8 | frame_start（该包第一帧在 48 kHz 时间轴上的绝对帧号） |

AUDIO 在头后追加 4 字节：`frames: u16` + 保留 `u16`，之后是 `frames * 2` 个
交错立体声 i16 采样。正常每包 240 帧 → 960 字节 PCM → 整包 988 字节。

TCP 控制通道（与 UDP 同端口）用 magic 区分两种帧：

- `CLIP`：剪贴板帧（24 字节头 + 文字/图像）；
- `HKEY`：远程热键帧（16 字节头：magic、版本、保留、session、文本长度 + UTF-8 热键文本）。

- HELLO：client → server，`session` 为本次客户端会话号；每 250 ms 重发直到收到 ACCEPT，
  之后每 2 秒发一次心跳。
- ACCEPT：server → client，回显 `session`；server 收到 HELLO 就回，作为心跳应答。
- AUDIO：双向使用；server 下行用同一 `session`；接收端校验 `session` 和源地址。
- BYE：预留（正常退出直接关闭进程，不强制发送）。

接收端以 `frame_start` 重排/去重/补静音；`seq` 只用于统计和调试。

## 实现要点

- WASAPI 共享模式，统一按设备**混音格式**打开，然后在内存里转换，不依赖
  `AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM`（回环采集下不保证可用）。
- 系统声音回环：对播放设备调用 `IAudioClient::Initialize(..., Direction::Capture)`，
  由 wasapi crate 加上 `AUDCLNT_STREAMFLAGS_LOOPBACK`。
- 采集/播放都在独立线程，事件驱动；设备拔出或音频服务重启时每 2 秒重试，主程序不退出。
- 发送线程每 10 ms 唤醒一次，连续发 2 个 5 ms 包（仍为 200 包/秒），减少定时唤醒；
  启动时调用 `timeBeginPeriod(2)` 把 Windows 定时器精度从默认约 15.6 ms 提高到 2 ms，
  足够 10 ms 的发送节奏，同时把系统定时器中断次数减半。
- 抖动缓冲用 `BTreeMap<帧号, PCM>`，播放线程按设备节奏取帧；长时间运行由
  backlog 上限控制延迟，不累积。
- 44.1 kHz 等非 48 kHz 设备用带相位保持的线性重采样；采集/播放两侧的取帧数量
  按实际消耗计算，不会每个回调多取固定几帧造成漂移。

## 测试

```powershell
cargo test
```

测试覆盖：

- 协议编解码、损坏包拒绝、MTU 上限；
- 抖动缓冲：预缓冲、乱序、重复、丢包补静音、迟到丢弃、积压裁剪、重置；
- PCM 转换：i16/i24/i32/f32、单声道/立体声、44.1k ↔ 48k 重采样、播放帧数精确性；
- `config.cfg`：键值解析、注释/引号、重复键、文件不存在时返回空且不创建文件；
- 提示音：PCM/浮点 WAV 解码、44.1k→48k 重采样、提示音混音与结束；
- 热键解析：功能键、修饰键组合、非法格式拒绝；
- 剪贴板帧：文字+图像编解码、损坏/空帧拒绝、大小限制；
- UDP 环回集成测试：握手 + 50 包音频 → 解析 → 抖动缓冲 → 帧序逐帧校验；
- `client_no_disk`：静态检查 client 只读取配置，不含任何写文件/创建目录 API。

涉及真实音频设备、系统托盘和剪贴板的功能建议在 Windows 桌面环境手动验证。

## 常见问题

**server 报“没有找到虚拟麦克风设备”**

安装 VB-Cable，或用 `--output <名称子串>` 指定；`--list-devices` 查看准确名称。
`--output default` 只能用于临时测试，不会产生虚拟麦克风。

**client 连不上 / 一直提示服务器无响应**

- 先启动 server，再启动 client；
- 确认 IP、端口、`--server` 写法（IPv6 用 `[::1]:40000`）；
- 服务器端 Windows 防火墙放行 UDP 和 TCP 入站；
- 两台机器是否在同一网段/允许 UDP 与 TCP。

**client 有声音但对方听不到麦克风**

- Windows 设置 → 隐私 → 麦克风，允许桌面应用访问；
- `--list-devices` 确认默认录音设备；用 `--input` 指定；
- 在语音软件里把麦克风选为 `CABLE Output`；
- 服务器端 `--stats` 看“上行收包”是否在增长。

**听到自己的回声/啸叫**

- server 的 `--output`（虚拟声卡）不要和 `--loopback`（系统声音来源）是同一个设备；
  发现相同时 server 会直接拒绝启动，避免回授；
- server 默认跟随 Windows 默认播放设备；如果默认设备被切换成 `CABLE Input`，
  为避免回授会保留当前采集设备并记录警告，请把默认播放设备设回扬声器；
- 关闭 Windows 的“侦听此设备”；
- client 用外放时，麦克风会拾取扬声器里的服务器声音；戴耳机或使用回声消除软件。

**声音断续**

- Wi-Fi 抖动大时加大 `--buffer-ms`；
- 确认没有其它程序占满 CPU/网络；
- 单向 1.5 Mbps，双向约 3 Mbps，检查链路。

**只支持 Windows 吗？**

当前音频层基于 WASAPI，只构建 Windows 版本；协议本身与平台无关。

## 目录

```text
src/
  lib.rs        日志、常量、2ms 定时器
  protocol.rs   UDP 报文格式、会话号
  jitter.rs     抖动缓冲（重排/丢包/积压）
  audio.rs      PCM 格式、重采样、环形缓冲
  clipboard.rs  剪贴板监听、TCP 同步、DIB/文字帧
  config.rs     只读 config.cfg 解析
  hotkey.rs     全局热键注册与消息循环
  hotkey_net.rs 远程热键 TCP 帧
  logging.rs    内存日志（client 无控制台）
  server_store.rs server 剪贴板留档（文字/PNG，仅 server 编译）
  tray.rs       系统托盘、右键菜单、信息窗口
  prompt.rs     麦克风提示音（WAV/TS3/内置）
  device.rs     WASAPI 枚举、采集/播放线程
  net.rs        UDP socket、地址解析
  bin/server.rs server 主程序
  bin/client.rs client 主程序
tests/
  udp_roundtrip.rs    UDP 端到端
  client_no_disk.rs   client 零写盘静态检查
```
