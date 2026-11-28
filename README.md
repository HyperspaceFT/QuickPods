# QuickPods

[![Built with Claude Code](https://img.shields.io/badge/built%20with-Claude%20Code-D97757)](https://claude.com/claude-code)

Fast AirPods connect / disconnect and battery levels from the Windows tray.
在 Windows 托盘里一键连接 / 断开 AirPods，并显示电量。

> 本项目的代码基本由 AI（Claude Code）编写。驱动行为和连接耗时都在真机上实测过，测量过程见 [probe/README.md](probe/README.md)。
> This project was written largely by AI (Claude Code); driver behaviour and timings were measured on real hardware.

> 早期版本（0.1）。目前只在作者的一台机器上验证过：ASUS ROG Flow X16 + Intel AX211 + AirPods Pro 3。

## 功能

- **左键托盘图标**：连接或断开当前耳机。连接成功后弹出通知，显示用了多少秒。
- **右键托盘图标**：选择耳机、查看连接状态和电量、开关"打开充电盒时自动连接"和"开机启动"、退出。
- **电量**：读取 AirPods 的 BLE 广播（左耳、右耳、充电盒，⚡ 表示正在充电）。只采信信号强于 -70 dBm 的广播，以免读到旁人的 AirPods。
- **打开充电盒时自动连接**（默认关闭）：耳机消失 15 秒以上后再次出现（开盖或取出），就自动连接。默认关闭，因为它也会把正在给手机用的 AirPods 抢过来。

## 为什么比"设置"快

Windows 的耳机音频往往由好几条驱动路径组成：标准蓝牙驱动（`bthenum` / `bthhfenum`），在部分 Intel 笔记本上还有 Intel 智音技术的蓝牙音频卸载（`intelaudio`）。QuickPods 直接给属于这副耳机的**每一个**音频驱动 filter 发送 Windows 的一次性重连命令（`KSPROPSETID_BtAudio`），立体声和免提同时拉起。实测只拉起立体声时，音频会被免提拖住约 12 秒。断开时直接断开蓝牙链路（`IOCTL_BTH_DISCONNECT_DEVICE`），在所有驱动路径上都管用。

测量过程和数据见 [probe/README.md](probe/README.md)。

## 下载

到 [Releases](https://github.com/HyperspaceFT/QuickPods/releases) 下载 `quickpods.exe`，直接运行即可，不需要安装。托盘图标是彩色表示已连接，灰色表示未连接。

程序没有代码签名，第一次运行时 Windows SmartScreen 可能会拦一下，点"更多信息 → 仍要运行"即可。介意的话可以按下面的方法自己编译。

## 构建

需要 Rust（MSVC 工具链）和 Windows 11 SDK。

```powershell
cargo build --release
```

产物是 `target\release\quickpods.exe`（约 300 KB），不需要安装任何运行时。在作者机器上，托盘常驻时私有内存约 3 MB。

## 命令行诊断

```powershell
quickpods --diag                 # 列出耳机、驱动路径、状态，并监听 10 秒 BLE 电量广播
quickpods --connect [名字]        # 连接并打印出声用时
quickpods --disconnect [名字]
```

反馈问题时请附上 `--diag` 的输出。

## 已知限制

- 同型号的 AirPods 靠得很近时，电量可能读到别人的：BLE 广播地址是加密的，要准确识别需要耳机的身份密钥，计划在后续版本实现。
- 降噪 / 通透模式切换需要内核驱动，不在本版本范围内。
- 耳机还被 iPhone 或 Mac 占用时，抢过来的速度由耳机固件决定，实测从约 2.5 秒到 6 秒以上不等。

## 许可证 / License

[GPL-3.0](LICENSE)
