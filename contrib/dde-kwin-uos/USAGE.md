# Lan Mouse 使用说明

Windows + Linux 跨设备共用键鼠（Software KVM），基于 patched
[lan-mouse v0.10.0](https://github.com/feschber/lan-mouse) +
自定义 sticky-corners + 半透明边缘 indicator + uinput 注入。

---

## 快速开始

```powershell
cd D:\tools\lan-mouse

# 第一次：进交互向导（4 个问题：SSH 目标 / 方向 / 主机 IP / 端口）
.\connect.ps1

# 之后日常：探到已装已跑，直接重新激活，秒级完成
.\connect.ps1
```

详细帮助：

```powershell
Get-Help .\connect.ps1 -Full
Get-Help .\connect.ps1 -Examples
```

---

## 命令行参数

| 参数 | 默认 | 说明 |
|------|------|------|
| `-Target user@host` | `uos@192.168.137.27` | 远端 SSH 目标。**必须带 `user@`**；传裸 IP 时脚本会用 `-Hostname` 补成 `uos@host` |
| `-Direction left/right/top/bottom` | `left` | 远端机器在 Windows 桌面的哪个方向 |
| `-WinHostIp 192.168.x.x` | `192.168.137.1` | Windows 主机在远端能访问到的 IP（同 WiFi 场景填 Win 的 LAN IP） |
| `-Port 4242` | `4242` | lan-mouse UDP 端口 |
| `-Hostname uos` | `uos` | 远端 hostname（toml 显示用 + 裸 IP 时补 `user@` 的兜底用户名） |
| `-DwellMs N` | `0` | 鼠标到边缘必须停留 N 毫秒才越界（防误触） |
| `-ClipsyncPort N` | `4243` | 剪贴板同步 TCP 端口 |
| `-NoClipsync` | off | 禁用剪贴板同步 daemon |
| `-DemoIndicator` | off | 让 indicator 永久显示（远程截图调试） |
| `-Setup` | — | 强制重跑配置向导 |
| `-Force` | — | 强制覆盖配置：方向被其它远端占用时，移除旧远端、由本次目标接管 |
| `-Rebuild` | — | 远端强制重新打包源码 + 编译（修复损坏的安装 / 拉新 patch） |
| `-ForgetSudo` | — | 清除本远端记住的 sudo 密码（密码改了会自动重问，一般不用） |
| `-Stop` | — | 停止两端 daemon（Windows 本机只有一个 daemon，**所有远端一起断**） |
| `-Disconnect` | — | **只断开选中的这一台远端**（用 `-Remote` / `-Target` 选），其它远端不受影响 |
| `-Remote N/片段` | 第 1 台 | 配置里有多台远端时选连哪台：数字 = `Remotes` 下标（0 起），其它 = 按 IP / Hostname 片段匹配 |

CLI 参数会覆盖 `.connect-config.json` 的值（一次性，不写回）。

### 示例

```powershell
# 最常见：无参，复用上次配置
.\connect.ps1

# Windows 移动热点（ICS）场景
.\connect.ps1 -Target uos@192.168.137.27

# Win 和 UOS 同一个 WiFi（必须带 uos@，且 -WinHostIp 填 Win 的 LAN IP）
.\connect.ps1 -Target uos@10.81.194.113 -WinHostIp 10.81.194.50

# 传裸 IP 也行，会自动补成 uos@10.81.194.113
.\connect.ps1 -Target 10.81.194.113

# UOS 在右边、防误触越界（200ms dwell）
.\connect.ps1 -Direction right -DwellMs 200

# 多台远端：连第 3 台（按 IP 片段选也行：-Remote 192.168.40.66）
.\connect.ps1 -Remote 2

# 只断开其中一台（比如 top 方向那台），其它远端保持连接
.\connect.ps1 -Remote 192.168.40.66 -Disconnect

# 停掉两端 daemon（所有远端一起断）
.\connect.ps1 -Stop

# 远端重拉源码重编（patch 更新后用）
.\connect.ps1 -Force
```

---

## 行为说明

### 越界

把鼠标向 `-Direction` 方向滑出 Windows 屏幕边缘 → 越界到远端。

- `-DwellMs 0`（默认）：碰边即过
- `-DwellMs 200`：必须在边缘"顶住" 200 ms（鼠标可以在边缘上下滑动也行，鼠标静止也算）
- `-DwellMs 500`：500 ms，更稳但也更钝

### 视觉反馈（Indicator）

鼠标贴边时屏幕边缘会显示一个 8×160 的**半透明小条**（layered window，
alpha ~78%），橙色填充进度条从底向上 / 从左向右随 dwell 累计。
dwell 满足时小条消失（鼠标越界），鼠标拉回内部时小条立即消失。

注：截图工具（`Print Screen`、`Win+Shift+S`）默认抓不到 layered window，
要用 `BitBlt + CAPTUREBLT` 才能截到。肉眼直接可见。

`-DemoIndicator` 模式下 indicator 用不透明红色 + 永久显示，方便远程
截屏验证位置/尺寸。

### 回到 Windows

两种方式，任选：

- **推回屏幕边缘**：在远端把光标推到**朝 Windows 的那条边**（UOS 在 Windows 右边 →
  推 UOS 的左边缘），控制权立即回到 Windows，Windows 光标出现在当初越界出去的那条边上
  （往里缩 8 px，不会马上又越界回去）。
- **热键**：按 **右 Alt**（`release_bind = ["KeyRightalt"]`），光标回到 Windows。
- **远端强制断开全局快捷键（兜底）**：默认依次尝试 `Ctrl+Alt+Q` → `Ctrl+Alt+X` → `Ctrl+Shift+Q`（`connect.ps1` 自动在远端桌面环境注册，支持 Deepin 25 / UOS V20 / 银河麒麟 V10 UKUI / GNOME）。
  万一推边和右 Alt 都失效，直接按该快捷键会执行 `~/.local/bin/lan-mouse-disconnect.sh`：先发送 HMAC 签名的 `Enter` 包让 Windows 毫秒级立刻收回光标，再强杀并自动重启一个干净的远端 `lan-mouse` 进程，下次滑过去仍可继续使用。
  若默认备选全被占用，`connect.ps1` 会提示占用项并让你手动输入其他快捷键；注册成功后保存到 `.connect-config.json` 并在结束横幅打印最终快捷键。也可用 `-DisconnectHotkey <快捷键>` 覆盖或 `-DisconnectHotkey none` 跳过。

边缘交回的几个约束（都是为了防误触）：

- 只在 Windows 正操控远端、且最近一次移动是**朝这条边推过去**时才交回；远端本机鼠标碰到边缘、
  或光标本来就停在边上（上次交回时留下的）不会触发。
- 按住鼠标键（拖窗口贴边、拖选文本）或按着键盘键时不交回，松开后再推一下即可。
- 交回走 UDP；万一丢包，只要 Windows 还在往远端发输入就每 50 ms 重发一次，1 秒仍无回应放弃
  （之后再推一次边缘即可）。

原理：远端 config 里 `edge_return_only = true`，lan-mouse 用 layer-shell 在朝 Windows 的边上放
1 px 宽的**被动** barrier——不抓指针、不抓键盘、不转发任何本机输入，只在光标碰到它时给 Windows
发 `Enter`；Windows 收到后照常切回本机并回 `Ack`。需要远端二进制带 `layer_shell_capture`
特性（`connect.ps1 -Rebuild` 已默认加上）、合成器支持 `zwlr_layer_shell_v1`（treeland、KWin
都支持）。远端 `/tmp/lan-mouse.log` 里有 `edge_return_only: passive edge barriers` 即生效；若是
`no backend available`，说明二进制还是旧的，`-Rebuild` 一次。

副作用：那条边最外侧 1 px 被 barrier 覆盖，点在屏幕最左一列像素上的点击会被吞掉（往里一点即可）。

### X11 桌面（银河麒麟 V10、UOS V20 等）

- **边缘液体动画**：X11 会话（daemon 环境里有 `DISPLAY`、没有 `WAYLAND_DISPLAY`）用一个点击穿透的透明
  override-redirect 窗口来画，要求桌面开着合成（`_NET_WM_CM_S0` 有主）、有 SHAPE / RANDR 扩展。
  远端 `/tmp/lan-mouse.log` 出现 `edge fx: x11 overlay, scale N` 即生效；`no x11 overlay (...)` 会写明原因
  （比如没开合成）。
- **推边缘交回 Windows + 双向动画**：远端二进制带 `x11_capture` 特性（`connect.ps1 -Rebuild` 已默认加上；
  纯 Rust `x11rb`，不依赖 `libX11` / `libXtst` 开发包）。通过 XInput2 `XI_RawMotion` + RandR 被动监测光标
  是否贴到朝 Windows 的外边缘，**不抓指针、不建遮挡窗口**，底部任务栏 / 面板的点击不受影响。
  支持 `edge_return_only = true`、交回前 `edge_return_dwell_ms` 停留、以及吸进/摊开/冒出全套动画；
  远端 `/tmp/lan-mouse.log` 出现 `using capture backend: X11` 与 `edge_return_only: passive edge barriers` 即生效。

---

## 文件布局

```
D:\tools\lan-mouse\
├── connect.ps1                       # 主脚本
├── config.toml                       # Windows daemon 配置（脚本自动生成）
├── .connect-config.json              # 用户偏好持久化
├── stdout.log / stderr.log           # lan-mouse Windows daemon 日志
├── clipsync-stdout/stderr.log        # clipsync Windows daemon 日志
├── USAGE.md                          # 本文档
├── bin\
│   ├── lan-mouse.exe                 # patched Windows binary
│   └── clipsync.exe                  # 剪贴板同步 daemon
└── patches\
    ├── uinput.rs                     # UOS 端 emulation backend（指针 + 键盘兜底）
    ├── treeland.rs                   # V25 treeland 后端（键盘走 virtual-keyboard 协议）
    ├── treeland-keyboard-state-notify-unstable-v1.xml  # treeland 锁定键状态协议（input-emulation/protocols/）
    ├── lib.rs                        # input-emulation/src/lib.rs
    ├── error.rs                      # input-emulation/src/error.rs
    ├── input-emulation-Cargo.toml    # 加 uinput / treeland feature
    ├── root-Cargo.toml               # 加 uinput_emulation / treeland_emulation feature
    └── windows-capture.rs            # Windows 端 sticky corners + V 形 indicator

D:\src\
├── lan-mouse-build\                  # patched lan-mouse 源码（target/ 缓存保留）
└── clipsync\                         # clipsync 源码
    ├── Cargo.toml
    └── src\main.rs
```

## 剪贴板同步 (clipsync)

跑 `connect.ps1` 时自动启动两端 clipsync daemon。**双向自动同步文本**：

- Windows 任意 app 按 **Ctrl+C** → ~500ms 内 UOS 剪贴板自动更新
- UOS 任意 GUI app 复制 → ~500ms 内 Windows 剪贴板自动更新
- 不会循环 echo（用 FNV hash 去重）
- 协议：`[u8 type][u32 BE length][N bytes payload]` TLV 帧
- 文本 `type=0x01`；文件用 `0x10` OFFER / `0x11` REVOKE / `0x12` PULL 控制帧（见下文），`0x02` PNG image 预留

**端口**：4243 (TCP)。`-ClipsyncPort N` 可改。`-NoClipsync` 禁用。

### 文件复制粘贴（双向）

文件字节走 UOS 上的数据端口（`--file-data-port`，connect.ps1 默认 4645），两个方向都由 Windows 主动连过去，
握手用 lan-mouse 的认证 key 做 HMAC。

- **UOS 复制 → Windows 粘贴**：Windows 剪贴板上只放文件清单，**粘贴时才按需拉字节**，资源管理器显示
  原生复制进度框。
- **Windows 复制 → UOS 粘贴**：Linux 文件管理器按本地路径粘贴、没有延迟渲染，所以**复制时就把文件推到
  UOS**，落在 `~/.cache/clipsync/incoming/<会话号>/`，收齐后才放上 UOS 剪贴板（同时提供
  `text/uri-list` 和 `x-special/gnome-copied-files`，dde-file-manager 只认后者）。大文件要等传完才能粘贴，
  UOS 日志出现 `files from peer are on clipboard` 即可。
  - 单次总量上限 `--max-incoming-mb`（默认 1024 MiB），超过的复制不传；
  - 只保留最近一次的接收目录，下次复制时清掉旧的；
  - 传输途中又复制了别的，旧的推送会中止，以最新一次为准。

排查看日志：Windows `clipsync-stderr.log` 里的 `local file copy` / `pushed session`，UOS `/tmp/clipsync.log`
里的 `received FILE_OFFER` / `files from peer are on clipboard`。

**协议扩展（图片/文件）**：改 4 个地方
1. `clipsync/src/main.rs::ClipboardItem` enum 加 variant
2. `type_byte()` / `payload()` / `from_frame()` 加分支
3. `read_local_clipboard()` / `write_local_clipboard()` 加平台实现
4. UOS 上 `cargo install --path . --force`，Windows 上 `cargo build --release` + 重新部署

**Linux 端实现**：write 同时调 `xclip`（X11 selection）+ `wl-copy`（Wayland clipboard），让 X
应用和 Wayland 应用都能粘贴；read 优先 `wl-paste`（先 `--list-types`，明确挑文本类型，免得读到图片），
fallback `xclip`。剪贴板里有 `text/uri-list`（复制的是文件）时文本侧跳过，交给文件同步。

**换行符**：线上统一用 LF。Windows 读剪贴板时 CRLF→LF、写剪贴板时 LF→CRLF；两端收到的文本先规范成
LF 再写入（否则 Windows 复制的多行文本粘进 Linux 终端会多出 `\r`，编辑器里显示 `^M`）。

### ⚠️ UOS Wayland 应用复制 → Windows 的限制

**症状**：UOS 上 Qt Wayland 应用（如默认启动的 deepin-editor）按 Ctrl+C 复制后，Windows 这边粘贴
不出来；但 Qt 应用之间（deepin-editor → deepin-terminal）能互相粘贴。

**原因**：

- dde-kwin 5.15 的 Wayland clipboard **没桥接到 X11 selection**（单向：Wayland → X 不同步）
- Wayland 协议要求读 clipboard 的 client 必须有 keyboard focus（安全限制：防止后台进程偷读）
- clipsync daemon 是 nohup 启动的，没 keyboard focus → `wl-paste` 拿不到 Qt Wayland 应用复制的内容
- dde-clipboard-daemon 不暴露 read 接口（只有写入 / Show GUI 这种 method）

**解决方案**：让 Qt 应用启动时用 X11 平台。

**方法 A（已对 deepin-editor 做）**：改 `.desktop` 文件让特定应用走 X11：

```bash
mkdir -p ~/.local/share/applications
cp /usr/share/applications/deepin-editor.desktop ~/.local/share/applications/
sed -i 's|^Exec=\(/usr/bin/\)\?deepin-editor|Exec=env QT_QPA_PLATFORM=xcb deepin-editor|g' \
    ~/.local/share/applications/deepin-editor.desktop
update-desktop-database ~/.local/share/applications
```

重启该应用后，复制走 X11 selection，clipsync 能读到，Windows 端能粘贴。

**方法 B（一次性影响所有 Qt 应用）**：在 `~/.profile` 末尾加：

```bash
export QT_QPA_PLATFORM=xcb
```

注销重新登录后所有 Qt 应用走 X11。**注意**：UOS 桌面 (DDE) 本身是 Qt 应用，全局强制 X11 可能影响
桌面外观（极少出现，但有风险）。建议优先方法 A。

**方法 C（接受现状）**：仅用 X11 应用复制（命令行 `xclip`、Firefox、Chrome 都默认 X11；只有
某些 Qt5/Qt6 应用走 Wayland）。

### 反向同步（Win → UOS）不受此限制

clipsync 写 UOS 时同时调 `xclip` + `wl-copy`，X 应用和 Wayland 应用都能粘贴。Win → UOS 全部
work，无需额外配置。

### deepin V25（treeland）

treeland 是 wlroots 系合成器，支持 `zwlr_data_control_manager_v1` / `ext_data_control_manager_v1`，
后台的 `wl-paste` / `wl-copy` **不需要键盘焦点**就能读写剪贴板，上面 dde-kwin 的单向限制不存在，
双向都能直接用。需要满足两点（`connect.ps1` 已自动处理）：

- **装 `xclip` + `wl-clipboard`**：V25 默认都不装，缺了 clipsync 日志会报
  `spawn xclip/wl-copy: No such file or directory`。`connect.ps1` 检测到缺失时，若已记住该远端
  sudo 密码会自动 `apt-get install`，否则打印手动命令；`-Rebuild` 也会装。
- **图形会话环境变量不能写死**：V25 用户会话是 `WAYLAND_DISPLAY=treeland.socket`、`DISPLAY=:1`、
  `XAUTHORITY=/run/user/<uid>/treeland-xauthority`（`:0` 是登录界面 dde 用户的 Xwayland，连上去读
  不到用户剪贴板）。`connect.ps1` 启动 clipsync 前会从 `systemctl --user show-environment` /
  用户图形进程的 environ 探测真实值，输出 `远端图形会话: ...` 一行可核对。

treeland 的 Wayland ↔ Xwayland 剪贴板桥接本身是通的（X11 应用复制 → `wl-paste` 读得到；Wayland 应用
复制 → 有焦点的 X11 应用能粘贴），但 wlroots 拒绝**没有焦点的 X11 客户端**读剪贴板：后台的
`xclip -o` 一律报 `Error: target ... not available`。所以 V25 上读剪贴板只能靠 `wl-paste`：文本同步本来就
优先 `wl-paste`；文件复制检测（文件管理器复制 → Windows 粘贴）也已改为先查 `wl-paste -t text/uri-list`、
再查 `xclip`。排查时别用 `xclip -o` 判断"剪贴板是空的"。

---

## 远端（Linux）现状

- `~/.cargo/bin/lan-mouse` — patched binary（emulation backend：treeland 会话用 `treeland`，其余 `uinput`）
- `~/.config/lan-mouse/config.toml` — 邻居配置
- `/etc/udev/rules.d/99-uinput-input-group.rules` — `/dev/uinput` 给 input 组 660
- `/etc/NetworkManager/conf.d/wifi-powersave-off.conf` — 关闭 WiFi 省电
- 用户在 `input` 组（uos 已加）

重启后 udev rule + NM config 自动生效，daemon 不会自启
（按需 `.\connect.ps1` 启动）。如需 daemon 自启，可在 UOS 加 systemd user unit
（待你需要时再做）。

---

## 故障排查

### `[1/4] 测试 SSH 连通性` 失败

脚本会区分**网络层**和**认证层**两类问题：

- **认证层（公钥免密没配）**：检测到 `Permission denied` 后会引导你**用密码登录一次**，
  自动把本机 `~/.ssh/id_ed25519.pub`（没有则现场生成）追加到远端 `~/.ssh/authorized_keys`，
  之后所有调用走免密。提示符如下：
  ```
  [!!] 远端未配置公钥免密登录
       现在用密码登录一次、把本机 SSH 公钥拷到远端？(Y/n):
  ```
  输 `Y` 回车 → 提示远端密码 → 输入 → 完成。下次跑就免密了。
- **网络层（连不上）**：Connection refused / timeout / Host unreachable 这类密码救不了，
  脚本直接报错退出。常见原因：
  1. **`-Target` 没带 `user@`**：例如 `-Target 10.81.194.113`。脚本会用 `-Hostname`（默认 `uos`）补成 `uos@10.81.194.113`；如果远端用户不叫 `uos`，必须显式写 `-Target <user>@<ip>`。
  2. **对方不在线 / IP 错 / 防火墙挡 22**：先 `ping <ip>` 确认主机活、`Test-NetConnection <ip> -Port 22` 确认 SSH 端口通。
  3. **known_hosts 冲突**：换了机器但 IP 复用，旧 host key 还在。修法：
     ```powershell
     ssh-keygen -R <ip>
     ```

手动验证 SSH 自己能不能登：
```powershell
ssh -o BatchMode=yes -o ConnectTimeout=5 uos@<ip> "echo ok"
```
能输出 `ok` 就说明免密通了，再回头跑 `connect.ps1`。

### `.\connect.ps1` 卡在 `[1/4] 测试 SSH 连通性` 不返回

通常是远端 ssh 公钥未配置 + 远端 prompt 密码导致 hang。Test-Ssh 内置 10s 硬超时，
正常会自动 `(ssh 连通性测试 10 秒未返回，已强制中断)`。如果连这个都不出，先：

```powershell
ssh-copy-id uos@192.168.137.27
```

### 鼠标越界后 UOS 鼠标卡在 (0,0) 不动

`/dev/uinput` 权限问题。检查：

```powershell
ssh uos@192.168.137.27 'stat -c %a:%U:%G /dev/uinput'
# 应该输出 660:root:input
```

如果不是 `660:root:input`，重跑 `.\connect.ps1 -Rebuild` 会自动修。

### 鼠标能用、键盘完全无效（deepin V25 / treeland）

treeland 0.11 按**设备名**过滤"类型不符"的输入设备：名字含 `Mouse`/`Touchpad`（不分大小写）的
键盘设备、名字含 `Keyboard` 的指针设备会被直接丢弃。旧版 uinput 设备名 `lan-mouse-uinput` 同时带
键盘能力，键盘那一半就被丢了。远端系统日志可见：

```bash
journalctl -b | grep 'Device type mismatch'
# treeland[...]: Device type mismatch - ignoring: "lan-mouse-uinput"
```

现已改名为 `lan-kvm-uinput`。旧远端执行 `.\connect.ps1 -Rebuild` 重编即可；验证：

```bash
grep -A1 'lan-kvm-uinput' /proc/bus/input/devices   # 设备存在
journalctl -b | grep 'Device type mismatch'         # 不应再出现 lan-kvm-uinput
```

### treeland 后端：键盘走 Wayland 协议（V25 默认）

`-Rebuild` 编出的 binary 带 `treeland_emulation` feature，在 treeland 会话里自动选用
`treeland` 后端（daemon 日志 `using emulation backend: treeland`，`connect.ps1` 显示
`treeland backend 启动`）：

| 输入 | 走法 | 说明 |
|------|------|------|
| 键盘 | `zwp_virtual_keyboard_v1` 协议 | waylib 直接把 virtual keyboard 挂到 seat，不经过上面的设备名过滤；照常经过 treeland 快捷键与 fcitx 输入法 |
| CapsLock/NumLock | treeland 私有协议 `treeland_keyboard_state_notify_v1` | virtual keyboard 的锁定状态独立于物理键盘；启动时同步会话当前状态（否则 NumLock 默认关、小键盘打出方向键），之后物理键盘切换也会跟随 |
| 鼠标 | uinput（`lan-kvm-uinput`） | treeland 0.11 **没有** `zwlr_virtual_pointer_manager_v1`，指针只能走 uinput |

- 依赖 daemon 环境里有 `WAYLAND_DISPLAY`：`connect.ps1` 启动 daemon 前会 export 探测到的会话环境；
  拿不到（或非 treeland 会话，如 V20 dde-kwin）时自动退回纯 `uinput` 后端，键盘照样能用。
- treeland 重启 / 注销重登导致 Wayland 连接断开时，键盘临时退回 uinput，空闲时每 5 秒尝试重连。
- 想强制某个后端：UOS 的 `~/.config/lan-mouse/config.toml` 顶层加 `emulation_backend = "uinput"`
  （或 `"treeland"`）。注意 `connect.ps1` 每次会重写该文件，手动加的配置需重新加。
- 键盘注入自测：先在 UOS 上点开一个输入框，再在会话环境里执行
  `LAN_MOUSE_TEST_KEYS=38,30,49 lan-mouse --test-emulation --emulation-backend treeland`，
  会把这些 evdev 键码依次敲进**当前焦点窗口**（`+N` 只按下、`-N` 只松开，如 Shift+A 写 `+42,30,-42`），
  上例应输出 `lan`。

### WiFi 频繁断流

NetworkManager / Win 移动热点的 WiFi 省电问题。`-Rebuild` 重装会重设；
或手动：

```bash
ssh uos@192.168.137.27 'echo "1" | sudo -S nmcli connection modify <你的连接名> 802-11-wireless.powersave 2'
```

### 远端架构不是 amd64/arm64

脚本已自适应（rustup-init 自动选 host）。其他架构（如 mips/loong）不保证能装上 Rust。

---

## 重装/迁移

要在另一台 Windows 上从零部署：

1. 把 `D:\tools\lan-mouse\` 整个目录复制过去
2. 装 [Rust](https://rustup.rs/) + Visual Studio Build Tools（C++ workload）
3. 在新机器上 `cd D:\tools\lan-mouse-build` 后 `cargo build --release --no-default-features` 重编 Windows binary
4. 把 `target\release\lan-mouse.exe` 拷到 `bin\lan-mouse.exe`
5. `.\connect.ps1 -Setup` 跑配置向导
