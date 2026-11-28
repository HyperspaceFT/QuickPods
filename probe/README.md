# QuickPods probe（测速原型）

用来测：**绕过"设置"、直接让音频驱动发起蓝牙重连**，AirPods 要多久才能出声，并和"设置"里点"连接"做对比。

它直接用 Windows 自带的 C# 编译器（.NET Framework 4.x）构建，**不需要安装任何东西**。正式的 QuickPods 应用不会用这套代码，这里只是验证思路、收集数据。

## 构建

```powershell
.\build.cmd
```

产物：`bin\quickpods-probe.exe`（约 30 KB）。

## 命令

| 命令 | 作用 |
|---|---|
| `quickpods-probe list [-v]` | 列出已配对的蓝牙音频设备、型号 PID、当前连接状态；`-v` 显示驱动 filter 和各个音频端点 |
| `quickpods-probe connect [目标] [--stereo-only]` | 通过驱动发起连接，并按毫秒打出时间线 |
| `quickpods-probe disconnect [目标]` | 用同样的方式断开 |
| `quickpods-probe bench [目标] [-n 5] [--gap 3] [--stereo-only]` | 反复"断开 → 等待 → 连接"，最后输出最小 / 中位数 / 最大耗时 |
| `quickpods-probe watch [目标]` | 只观察不操作：在"设置"里点"连接"的同时按回车，用来测"设置"本身要多久 |
| `quickpods-probe dump` | 打印所有音频端点及其驱动 filter（用于反馈 bug） |

`目标` 可以是 `list` 里的序号，也可以是设备名的一部分；只配对了一副 Apple 耳机时可以省略。

`--stereo-only` 只连立体声（A2DP），不连通话（HFP），用来对比通话通道会不会拖慢连接。

`--all-filters` 把命令也发给看起来已残留的驱动路径（Intel 卸载机器上必须加，否则发不到 `bthenum`）。

`--acl` 断开时直接断蓝牙链路，不走音频驱动（Intel 卸载驱动不支持立体声断开命令）。

## 建议的测法

1. 先测基准：运行 `quickpods-probe watch 2`，打开"设置 → 蓝牙"，点"连接"的同时按回车。看 `>>> audio ready` 那一行的毫秒数。重复几次。
2. 再测直连：`quickpods-probe bench 2 -n 5`，再跑一次 `quickpods-probe bench 2 -n 5 --stereo-only`。
3. 分两种场景各测一次：
   - iPhone 蓝牙关闭（耳机空闲）——测 Windows 自身的速度上限；
   - iPhone 蓝牙打开，耳机断开后可能会自动回连 iPhone——测"从 iPhone 抢过来"的速度。

## 输出里要看什么

- `reconnect ... via intelaudio -> 0x00000000 OK`：驱动接受了重连命令。如果是 `0x8...` 开头的错误码，说明这条驱动路径不支持，请把整段输出贴出来。
- `ACL link up`：蓝牙底层链路连上的时间。
- `stereo active` 和 `>>> audio ready`：立体声端点可用，也就是能出声了，这是主要指标。
- `hands-free active`：通话通道连上的时间。

## 已知情况

- 这台机器用的是 **Intel 智音技术蓝牙音频卸载**（Intel SST Bluetooth offload）：实际在用的音频端点挂在 `intelaudio` 驱动下，`bthenum` 下的那个是旧的残留端点。probe 按蓝牙设备的 container ID 把端点归到一起，所以两种驱动路径都能识别。
- 卸载驱动没有明确标出哪个端点是通话端点，这里按"麦克风端点，或名字里带 `Hands-Free`"来判断。
- 2026-11-27 在作者机器（AirPods Pro 3，Intel BT 驱动 24.40.10.3）上实测（`bench 2 --acl --all-filters --timeout 60`）：
  - Intel 卸载的立体声 filter 拒绝 BtAudio 命令（`0x80070001`），通话 filter 接受。
  - `bthenum` 的立体声 filter 只在耳机断开时才存在（连接时打开它返回 `0x80070003`），断开状态下它接受重连命令。
  - 断开（`--acl`）约 0.3 秒；蓝牙链路 0.4–3.3 秒就连上，但立体声端点要再等约 21 秒才出现，合计 22–25 秒。`--stereo-only` 也一样。
  - 在设备管理器里禁用"适用于蓝牙® 音频的英特尔® 智音技术"并重启后，耳机改走 `bthenum`（`bench 2 -n 3 --timeout 60`）：
    驱动重连命令被接受，**1.2–1.9 秒出声**（链路 0.5–1.3 秒，立体声再过约 0.6 秒）。驱动断开命令也能用了，用 `--acl` 断开的结果一样。
  - **更正**：同一次重启里，用户早先手动禁用的 AirPods "Hands-Free AG"（免提，`_HCIBYPASS_`）也一起生效了（问题代码 22，ConfigFlags=1）。所以麦克风不可用是因为免提被禁用，不是卸载导致的；上面的提速也同时改了两个条件。
  - 对照实验（卸载**开**、免提**禁用**，`bench 2 -n 3 --acl --all-filters --timeout 60`）：**1.8–2.4 秒出声**。
  - 结论：约 21 秒的等待来自免提通话（HFP）这一侧，不是 Intel 卸载；卸载最多慢 0.5 秒左右。
  - 重新启用免提（卸载开、免提开，麦克风端点 active）：
    - 同时对立体声（`bthenum`）和免提（`intelaudio` 免提 filter）发重连：**3.1–4.7 秒出声**，免提紧随其后约 0.25 秒。
    - 只对立体声发重连（`--stereo-only`）：**13.1–14.6 秒**。免提开启时，不主动拉起免提，立体声会被拖住约 12 秒。
  - 所以最初的 22–25 秒是"免提已标记禁用但未重启生效"的异常状态造成的。正常状态下的关键是**立体声和免提两条路径都要主动发起重连**。
