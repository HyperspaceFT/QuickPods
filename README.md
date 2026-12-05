# QuickPods

[![Built with Claude Code](https://img.shields.io/badge/built%20with-Claude%20Code-D97757)](https://claude.com/claude-code)

Fast AirPods connect / disconnect and battery levels from the Windows tray.
在 Windows 托盘里一键连接 / 断开 AirPods，并显示电量。

> 本项目的代码基本由 AI（Claude Code）编写。驱动行为和连接耗时都在真机上实测过，测量过程见 [probe/README.md](probe/README.md)。
> This project was written largely by AI (Claude Code); driver behaviour and timings were measured on real hardware.

> 目前只在作者的一台机器上验证过：ASUS ROG Flow X16 + Intel AX211 + AirPods Pro 3。

## 功能

- **左键托盘图标**：连接或断开当前耳机。
- **全局快捷键**（默认 `Ctrl+Alt+P`）：在任何程序里按下都能连接或断开，可以在设置里更改或关闭。被其他程序占用时会提示。
- **通知卡片**：连接、断开和电量低时，从托盘图标（图标被收起时从"^"）弹出一张卡片，显示耳机名称、用时和电量圆环：两只都拿出时显示这一对，放回充电盒时显示充电盒和这一对，只拿出一只时显示那一只。专注模式或全屏时改用系统通知；关闭了 Windows 的"动画效果"时不播放动画。也可以在设置里一律改用 Windows 自带的通知。卡片内容同时作为 UI Automation 通知发出，供讲述人等读屏软件朗读。
- **右键托盘图标**：选择耳机、查看连接状态和电量、打开设置、退出。
- **玩游戏时改用电脑的麦克风**（默认关闭）：蓝牙耳机一开麦就会切到免提，声音变成单声道的通话音质。打开这个选项后，列表里的程序（默认是 CS2 和三角洲行动）运行时，如果 Windows 的默认麦克风是蓝牙耳机的，就临时换成电脑自带的（也可以指定一个），耳机一直保持立体声；程序退出后换回来。
- **设置**：打开充电盒时自动连接、摘下耳机时暂停播放（实验性）、玩游戏时改用电脑的麦克风、使用 Windows 自带通知、低电量提醒、快捷键、开机启动、在开始菜单中显示、界面语言（跟随系统 / 中文 / English）。设置窗口和右键菜单跟随 Windows 的深色 / 浅色模式。
- **开机启动**用的是登录时运行的计划任务（不需要管理员权限），登录后几秒内就会出现在托盘里。注册表 Run 项里的启动程序要等资源管理器挨个启动，开机程序多时可能要等好几分钟。
- **电量**：读取 AirPods 的 BLE 广播（左耳、右耳、充电盒，⚡ 表示正在充电）。附近有同型号的 AirPods 时，按信号强度和电量读数认出自己的这一副。
- **低电量提醒**（默认开启）：耳机电量降到 20% 和 10% 时各提醒一次。
- **打开充电盒时自动连接**（默认关闭）：耳机消失 15 秒以上后再次出现（开盖或取出），就自动连接。默认关闭，因为它也会把正在给手机用的 AirPods 抢过来。自动连接没连上时不提示，只记在日志里。用托盘图标或快捷键手动断开后，耳机留在附近时不会再被自动连回来，要等它离开（或放回充电盒）一分钟以上再回来，或者重新启动 QuickPods。
- **摘下耳机时暂停播放**（实验性，默认关闭）：通过 Windows 的媒体控制暂停正在播放的应用，戴回后继续。限制见下文。

## 为什么比"设置"快

Windows 的耳机音频往往由好几条驱动路径组成：标准蓝牙驱动（`bthenum` / `bthhfenum`），在部分 Intel 笔记本上还有 Intel 智音技术的蓝牙音频卸载（`intelaudio`）。QuickPods 直接给属于这副耳机的**每一个**音频驱动 filter 发送 Windows 的一次性重连命令（`KSPROPSETID_BtAudio`），立体声和免提同时拉起。实测只拉起立体声时，音频会被免提拖住约 12 秒。断开时直接断开蓝牙链路（`IOCTL_BTH_DISCONNECT_DEVICE`），在所有驱动路径上都管用。

测量过程和数据见 [probe/README.md](probe/README.md)。

## 下载

到 [Releases](https://github.com/HyperspaceFT/QuickPods/releases) 下载 `quickpods.exe`，直接运行即可，不需要安装。运行后会在开始菜单里加一个 QuickPods，可以直接搜索到（设置里可以关掉）。托盘图标是彩色表示已连接，灰色表示未连接。

程序没有代码签名，第一次运行时 Windows SmartScreen 可能会拦一下，点"更多信息 → 仍要运行"即可。介意的话可以按下面的方法自己编译。

从 v1.0.0 起，`quickpods.exe` 由 GitHub Actions 从对应版本的源代码编译并发布（见 [.github/workflows/release.yml](.github/workflows/release.yml)），并附带 GitHub 签名的构建来源证明。可以用 [GitHub CLI](https://cli.github.com/) 验证下载的文件确实出自本仓库的这个流程：

```powershell
gh attestation verify quickpods.exe --repo HyperspaceFT/QuickPods
```

## 构建

需要 Rust（MSVC 工具链）和 Windows 11 SDK。

```powershell
cargo build --release
```

产物是 `target\release\quickpods.exe`（约 660 KB），不需要安装任何运行时。在作者机器上，托盘常驻时私有内存约 3 MB。

## 命令行诊断

```powershell
quickpods --diag [秒数]          # 列出耳机、驱动路径、状态，并监听 BLE 电量广播（默认 10 秒）
quickpods --connect [名字]        # 连接并打印出声用时
quickpods --disconnect [名字]
```

反馈问题时请附上 `--diag` 的输出。日志在 `%LOCALAPPDATA%\QuickPods\quickpods.log`，设置窗口里有"打开日志文件夹"按钮。

开发用的示例：`cargo run --release --example popup_preview -- cards.png` 把各种通知卡片渲染成图片（`--live` 直接在屏幕上弹出）；`cargo run --example ble_raw -- 60` 打印附近所有 Apple BLE 广播（含附近设备的地址，录到的内容不要提交）。

## 已知限制

- 同型号的 AirPods 靠得很近时，仍可能偶尔读到别人的：BLE 广播里没有不靠 Apple 密钥就能读出的身份信息，QuickPods 只能根据信号强度和电量读数推断哪一副是你的。
- 摘下检测不可靠：同一时间只有一只耳机在广播，它会立刻报告自己的摘戴，但另一只的状态常常延迟几十秒甚至不报。iPhone 用的是另一条专用连接，Windows 的公开接口打不开，所以"摘下耳机时暂停播放"标为实验性、默认关闭。
- 降噪 / 通透模式切换需要内核驱动，不在本版本范围内。
- 耳机还被 iPhone 或 Mac 占用时，抢过来的速度由耳机固件决定，实测从约 2.5 秒到 6 秒以上不等。

## 许可证 / License

[GPL-3.0](LICENSE)
