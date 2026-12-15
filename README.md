# NetSpeedTray

常驻 Windows 任务栏的实时网速与内存占用显示工具。一个约 300KB 的单文件可执行程序，用 Rust + Win32 API 实现，无任何运行时依赖。

```
(◉ 62%) ↓  1.24MB/s
        ↑   86.5KB/s
```

网速文字左侧有一颗内存占用水球：球内两层波浪水体高度表示已用内存占比，球心显示百分比数字，并按占用率分档变色。整体紧贴在系统托盘区左侧，背景完全透明，不遮挡图标、不抢焦点、鼠标可穿透。

## 下载

从 [Releases](https://github.com/hyjprprr/netspeed-tray/releases) 下载最新的 `netspeed-tray.exe` 直接运行即可，无需安装、无运行时依赖。

## 特性

- **任务栏内嵌显示**：自动定位到 `Shell_TrayWnd` 中的 `TrayNotifyWnd` 左侧，随任务栏移动、分辨率变化、DPI 缩放实时跟随。
- **内存占用水球**：球内两层波浪水体表示已用物理内存占比，约 30fps 流动；球心显示占用率百分比。水体按占用率分三档阶梯变色：0–49% 天蓝、50–79% 橘橙、80–100% 红；深色与浅色主题各有一套颜色，浅色主题加深并带描边以保证清晰。内存占用与网速一样每秒采样一次，采样失败时保留上次值。
- **静默内存清理**：物理内存占用达到 85% 时先做一次诊断，判断压力类型后再决定是否修剪工作集，全程无窗口、无提示。若持续维持在 85% 以上，每 5 分钟尝试一次；跌破 85% 后重置，下次越线立即触发。以下三类情况会跳过清理：内存差额主要来自内核态/内存压缩（修剪进程无效）、提交内存比率超过 90%（修剪工作集不降低提交量）、可修剪候选总量低于 200MB（收益过低）。实际修剪时只针对后台候选进程，排除前台进程及其父链、系统关键进程、虚拟机与当前进程，单轮总时间预算约 2 秒。清理只修剪工作集，不清空 standby 列表、不刷脏页、不结束或挂起任何进程。诊断与清理结果仅在 `--debug` 下写入日志，界面无任何可见变化。
- **全透明文字**：使用分层窗口（`WS_EX_LAYERED`）配合 `UpdateLayeredWindow` 逐像素 alpha 合成，只有文字本身可见。
- **零打扰**：窗口带 `WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_TOPMOST`，不出现在 Alt+Tab，不抢焦点，鼠标穿透。
- **智能隐藏**：
  - 任务栏自动隐藏时隐藏；
  - 前台全屏应用（游戏、视频播放器）运行时自动隐藏，回到桌面后恢复。
- **主题适配**：每 30 秒读取 `SystemUsesLightTheme`，浅色主题用深灰字，深色主题用白字；水球配色同步切换。
- **多显示器 / 高 DPI**：Per-Monitor V2 DPI 感知，字体按当前 DPI 重新创建。
- **单实例**：通过命名互斥量 `Local\NetSpeedTray.SingleInstance` 保证只运行一个实例。
- **开机自启**：写入 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`。

## 使用方法

直接运行 `netspeed-tray.exe` 即可，默认自动注册开机自启。支持以下命令行参数：

| 参数 | 说明 |
| --- | --- |
| `--no-autostart` | 本次启动不注册开机自启（已注册的不会删除） |
| `--uninstall` | 删除注册表中的自启项后退出 |
| `--quit` | 通知已运行的实例退出 |
| `--debug` | 每秒向 `%TEMP%\NetSpeedTray.log` 追加运行日志（窗口位置、DPI、绘制结果等） |

因为程序是 `windows_subsystem = "windows"`，双击运行不会弹出控制台窗口。

## 构建

工具链约定为 GNU 目标，无需安装 MSVC Build Tools 或 MinGW——项目通过 `rust-toolchain.toml` 与 `.cargo/config.toml` 使用 Rust 自带的链接器（`link-self-contained`）。

```bash
cargo build --release
```

产物位于 `target/x86_64-pc-windows-gnu/release/netspeed-tray.exe`。

Release 配置已开启 `strip`、`lto = "fat"`、`opt-level = "z"`、`codegen-units = 1`、`panic = "abort"`，尽量减小体积。

## 实现原理

1. **采样**：每秒调用一次 `GetIfTable2`，汇总所有 `OperStatus == Up` 的网卡（排除回环、隧道以及 NDIS 轻量过滤器伪网卡）的 `InOctets` / `OutOctets`，逐网卡与上次采样做差（计数器重置时跳过）后除以实际时间间隔，得到上/下行速率；同时用 `GlobalMemoryStatusEx` 读取 `dwMemoryLoad` 作为内存占用率。
2. **定位**：找到任务栏窗口 `Shell_TrayWnd` 及其子窗口 `TrayNotifyWnd`，把显示区域放在托盘区左侧并垂直居中；显示器 DPI 用于缩放字号、水球与留白。
3. **绘制**：测量文字尺寸后创建 32bpp DIB，用 GDI 以白色绘制两行文本；在左侧球区直接写入彩色预乘 alpha 像素（圆形描边、两层波浪水体、球心百分比）；再按像素亮度把文字区重建为预乘 alpha 的 ARGB，交给 `UpdateLayeredWindow` 完成透明合成。球区与文字区按 x 坐标分区，互不干扰。
4. **循环**：主循环约每 33ms 重绘一次以驱动波浪动画，采样每秒一次、主题检测每 30 秒一次，均按时间差门控；同时抽空处理窗口消息（`WM_CLOSE` 直接 `ExitProcess`）。每秒采样后若占用率越过 85% 阈值，进入内存清理流程：用 `NtQuerySystemInformation` 的零句柄进程快照统计各进程工作集与整机提交率，按门控判定压力类型，仅对可修剪型压力逐个调用 `K32EmptyWorkingSet` 修剪后台候选进程。

## 目录结构

```
netspeed-tray/
├── Cargo.toml            # 包信息、windows-sys 依赖、release 优化配置
├── Cargo.lock
├── rust-toolchain.toml   # stable-x86_64-pc-windows-gnu
├── .cargo/config.toml    # GNU 目标 + 自包含链接
└── src/
    └── main.rs           # 全部实现（单文件）
```

`main.rs` 内部按注释分为：自启动（注册表）、网速采样、主题检测、主循环与窗口、绘制几个部分。

## 已知限制

- 仅支持 Windows（依赖 Win32 API）。
- 速度单位为二进制 KiB/MiB，超过 1024KB/s 才切换为 MB/s。
- 统计的是所有活动网卡的总量，不是单个网卡或进程的流量。
- 水球显示的是整机物理内存占用率（`dwMemoryLoad`），不是单个进程的占用；无法做悬停提示（窗口鼠标穿透）。
- 内存清理只修剪后台进程的工作集，不降低提交内存、不清空内核缓存，因此对驱动程序或内核池导致的占用无能为力；这类情况诊断会判定为"差额主导"并跳过清理。清理效果可能短暂，应用被重新访问时页面会换回。
- 在任务栏被移动到屏幕左右两侧（垂直任务栏）时，布局未做专门适配。

## 许可

[Apache License 2.0](LICENSE)
