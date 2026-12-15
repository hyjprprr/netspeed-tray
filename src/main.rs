#![windows_subsystem = "windows"]

//! NetSpeedTray —— 常驻 Windows 任务栏的实时网速显示。
//!
//! 实现方式：
//!   * 一个无边框、置顶、不抢焦点、鼠标穿透的分层窗口（WS_EX_LAYERED）；
//!   * 紧贴系统托盘区（Shell_TrayWnd -> TrayNotifyWnd）左侧定位，随任务栏移动；
//!   * 每秒用 GetIfTable2 采样一次网卡收发字节数，计算上下行速率；
//!   * 用 GDI 把两行文字画进 32bpp DIB，再按亮度生成 alpha，交给
//!     UpdateLayeredWindow 做逐像素透明合成，文字背景完全透明；
//!   * 写 HKCU\...\Run 实现开机自启，互斥量保证单实例。

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::NetworkManagement::IpHelper::{FreeMibTable, GetIfTable2, MIB_IF_TABLE2};
use windows_sys::Wdk::System::SystemInformation::{
    NtQuerySystemInformation, SystemProcessInformation,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::ProcessStatus::K32EmptyWorkingSet;
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::{
    CreateMutexW, ExitProcess, GetCurrentProcessId, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SET_QUOTA,
};
use windows_sys::Win32::System::WindowsProgramming::SYSTEM_PROCESS_INFORMATION;
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const CLASS_NAME: &str = "NetSpeedTrayOverlay";
const WINDOW_TITLE: &str = "NetSpeedTray";
const MUTEX_NAME: &str = "Local\\NetSpeedTray.SingleInstance";
const RUN_VALUE_NAME: &str = "NetSpeedTray";

/// 字号（逻辑像素，96 DPI 下）。
const FONT_PX: f64 = 12.0;

/// 水球直径（逻辑像素，96 DPI 下）与球/文字间距。
const BALL_DIAMETER_PX: f64 = 28.0;
const BALL_GAP_PX: f64 = 6.0;
/// 每秒重绘帧数（波浪动画），对应约 33ms 一帧。
const FRAME_MS: u64 = 33;
/// 采样间隔（毫秒）。
const SAMPLE_MS: u64 = 1000;
/// 主题检测间隔（毫秒）。
const THEME_MS: u64 = 30_000;

// --- 内存清理门控 ---------------------------------------------------------
/// 触发清理的内存占用率阈值（百分比）。
const CLEANUP_TRIGGER_PCT: u32 = 85;
/// 持续高压时两次尝试之间的冷却时间。
const CLEANUP_COOLDOWN: Duration = Duration::from_millis(5 * 60 * 1000);
/// 提交率上限：超过则修剪工作集无效，跳过清理。
const COMMIT_LIMIT_PCT: f64 = 90.0;
/// 可修剪候选工作集总量下限（字节）：低于此值收益过低，跳过清理。
const MIN_TRIMMABLE_BYTES: u64 = 200 * 1024 * 1024;
/// 判定"进程工作集总和远低于使用中内存"的比例：低于该比例视为差额主导。
/// 进程工作集总和 / 使用中物理内存 < 该值 → 差额主要来自内核态/压缩。
const WS_DOMINANCE_RATIO: f64 = 0.6;
/// 单轮清理的总时间预算。
const CLEANUP_BUDGET: Duration = Duration::from_millis(2000);

/// 水体颜色 (R, G, B)，按占用率分档、按主题区分。
/// 低占用天蓝（正常）、中占用橘橙（注意）、高占用红（告警）。
/// 浅色主题使用加深色值以在浅色任务栏上保持清晰。
const WATER_LOW_DARK: (u32, u32, u32) = (56, 189, 248); // 天蓝 sky-400
const WATER_MID_DARK: (u32, u32, u32) = (249, 115, 22); // 橘橙 orange-500
const WATER_HIGH_DARK: (u32, u32, u32) = (248, 113, 113); // 红 red-400
const WATER_LOW_LIGHT: (u32, u32, u32) = (2, 132, 199); // 深天蓝 sky-600
const WATER_MID_LIGHT: (u32, u32, u32) = (234, 88, 12); // 深橘橙 orange-600
const WATER_HIGH_LIGHT: (u32, u32, u32) = (220, 38, 38); // 深红 red-600

/// 按占用率与主题选择水体颜色。阈值 50% / 80% 阶梯切换。
fn water_color(mem: u32, light: bool) -> (u32, u32, u32) {
    if light {
        if mem < 50 {
            WATER_LOW_LIGHT
        } else if mem < 80 {
            WATER_MID_LIGHT
        } else {
            WATER_HIGH_LIGHT
        }
    } else if mem < 50 {
        WATER_LOW_DARK
    } else if mem < 80 {
        WATER_MID_DARK
    } else {
        WATER_HIGH_DARK
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn main() {
    unsafe {
        init_dpi_awareness();

        let args: Vec<String> = std::env::args().skip(1).collect();

        // 以下命令作用于已在运行的实例，必须在单实例检查之前处理
        if args.iter().any(|a| a == "--quit") {
            let hwnd = FindWindowW(wide(CLASS_NAME).as_ptr(), null());
            if !hwnd.is_null() {
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
            return;
        }
        if args.iter().any(|a| a == "--uninstall") {
            remove_autostart();
            return;
        }

        // 单实例
        let mutex_name = wide(MUTEX_NAME);
        let _mutex = CreateMutexW(null(), 0, mutex_name.as_ptr());
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return;
        }

        if !args.iter().any(|a| a == "--no-autostart") {
            ensure_autostart();
        }
        let debug = args.iter().any(|a| a == "--debug");

        run(debug);
    }
}

unsafe fn init_dpi_awareness() {
    if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) == 0 {
        SetProcessDPIAware();
    }
}

// ---------------------------------------------------------------------------
// 自启动（HKCU\Software\Microsoft\Windows\CurrentVersion\Run）
// ---------------------------------------------------------------------------

unsafe fn open_run_key() -> Option<HKEY> {
    let subkey = wide(r"Software\Microsoft\Windows\CurrentVersion\Run");
    let mut hkey: HKEY = null_mut();
    if RegOpenKeyExW(
        HKEY_CURRENT_USER,
        subkey.as_ptr(),
        0,
        KEY_QUERY_VALUE | KEY_SET_VALUE,
        &mut hkey,
    ) == 0
    {
        Some(hkey)
    } else {
        None
    }
}

unsafe fn ensure_autostart() {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(_) => return,
    };
    let wanted = format!("\"{}\"", exe.display());
    let Some(hkey) = open_run_key() else { return };
    let name = wide(RUN_VALUE_NAME);

    let mut buf = [0u16; 2048];
    let mut cb = (buf.len() * 2) as u32;
    let mut ty = 0u32;
    let mut same = false;
    if RegQueryValueExW(
        hkey,
        name.as_ptr(),
        null(),
        &mut ty,
        buf.as_mut_ptr() as *mut u8,
        &mut cb,
    ) == 0
    {
        let chars = (cb as usize / 2).saturating_sub(1);
        let current = String::from_utf16_lossy(&buf[..chars]);
        same = current == wanted;
    }
    if !same {
        let data = wide(&wanted);
        RegSetValueExW(
            hkey,
            name.as_ptr(),
            0,
            REG_SZ,
            data.as_ptr() as *const u8,
            (data.len() * 2) as u32,
        );
    }
    RegCloseKey(hkey);
}

unsafe fn remove_autostart() {
    if let Some(hkey) = open_run_key() {
        let name = wide(RUN_VALUE_NAME);
        RegDeleteValueW(hkey, name.as_ptr());
        RegCloseKey(hkey);
    }
}

// ---------------------------------------------------------------------------
// 网速采样
// ---------------------------------------------------------------------------

/// MIB_IF_ROW2.InterfaceAndOperStatusFlags.FilterInterface 位。
/// NDIS 轻量过滤器（WFP、QoS、Native WiFi 等）会生成伪网卡，其收发计数与
/// 底层物理网卡完全相同；把它们一起汇总会重复计算流量。
const IF_FLAG_FILTER_INTERFACE: u8 = 0x02;

/// 采集所有处于 Up 状态的真实网卡的收发字节数（排除回环、隧道和 NDIS 过滤器）。
/// 返回 (InterfaceIndex, InOctets, OutOctets)，逐网卡保存以便正确计算增量。
unsafe fn sample_octets() -> Vec<(u32, u64, u64)> {
    const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
    const IF_TYPE_TUNNEL: u32 = 131;
    const IF_OPER_STATUS_UP: i32 = 1;

    let mut table: *mut MIB_IF_TABLE2 = null_mut();
    let mut samples = Vec::new();
    if GetIfTable2(&mut table) == 0 && !table.is_null() {
        let count = (*table).NumEntries as usize;
        let rows = std::slice::from_raw_parts((*table).Table.as_ptr(), count);
        for row in rows {
            if row.OperStatus == IF_OPER_STATUS_UP
                && row.Type != IF_TYPE_SOFTWARE_LOOPBACK
                && row.Type != IF_TYPE_TUNNEL
                && row.InterfaceAndOperStatusFlags._bitfield & IF_FLAG_FILTER_INTERFACE == 0
            {
                samples.push((row.InterfaceIndex, row.InOctets, row.OutOctets));
            }
        }
        FreeMibTable(table as *const c_void);
    }
    samples
}

fn fmt_speed(bytes_per_sec: f64) -> String {
    let kb = bytes_per_sec / 1024.0;
    if kb >= 1024.0 {
        format!("{:>6.2}MB/s", kb / 1024.0)
    } else {
        format!("{:>6.2}KB/s", kb)
    }
}

/// 读取物理内存占用率（0–100）。查询失败返回 None，调用方保留上次有效值。
unsafe fn sample_memory_load() -> Option<u32> {
    let mut status: MEMORYSTATUSEX = std::mem::zeroed();
    status.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    if GlobalMemoryStatusEx(&mut status) != 0 {
        Some(status.dwMemoryLoad)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// 内存清理：快照诊断与门控
// ---------------------------------------------------------------------------

/// 单个进程的快照信息。
#[derive(Clone)]
struct ProcSnapshot {
    pid: u32,
    parent_pid: u32,
    name: String,
    session_id: u32,
    working_set: usize,
}

/// 整机内存统计（一次 `GlobalMemoryStatusEx` 采样）。
#[derive(Clone, Copy)]
struct MemStats {
    load: u32,
    in_use: u64,
    commit_total: u64,
    commit_limit: u64,
}

/// 读取整机内存统计；失败返回 None。
unsafe fn sample_mem_stats() -> Option<MemStats> {
    let mut status: MEMORYSTATUSEX = std::mem::zeroed();
    status.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    if GlobalMemoryStatusEx(&mut status) == 0 {
        return None;
    }
    let in_use = status.ullTotalPhys.saturating_sub(status.ullAvailPhys);
    let commit_total = status
        .ullTotalPageFile
        .saturating_sub(status.ullAvailPageFile);
    Some(MemStats {
        load: status.dwMemoryLoad,
        in_use,
        commit_total,
        commit_limit: status.ullTotalPageFile,
    })
}

// x64 下用编译期断言锁定关键字段偏移，防止 windows-sys 版本变动导致解析错位。
// 偏移值与底层实测布局一致：UniqueProcessId@80 / SessionId@100 /
// WorkingSetSize@144 / PagefileUsage@184。
#[cfg(target_arch = "x86_64")]
const _: () = {
    assert!(std::mem::offset_of!(SYSTEM_PROCESS_INFORMATION, UniqueProcessId) == 80);
    assert!(std::mem::offset_of!(SYSTEM_PROCESS_INFORMATION, SessionId) == 100);
    assert!(std::mem::offset_of!(SYSTEM_PROCESS_INFORMATION, WorkingSetSize) == 144);
};

/// 采集进程内存快照（零句柄，`NtQuerySystemInformation` class 5）。
/// 缓冲区按需增长，最多重试 4 次；任何失败返回 None，由调用方跳过本次清理。
unsafe fn snapshot_processes() -> Option<Vec<ProcSnapshot>> {
    const STATUS_SUCCESS: NTSTATUS = 0;
    let mut size: u32 = 256 * 1024;
    let mut buf: Vec<u8> = Vec::new();
    let mut result: Option<Vec<ProcSnapshot>> = None;

    for _ in 0..5 {
        buf.resize(size as usize, 0);
        let mut used: u32 = 0;
        let status = NtQuerySystemInformation(
            SystemProcessInformation,
            buf.as_mut_ptr() as *mut c_void,
            size,
            &mut used,
        );
        if status == STATUS_SUCCESS {
            // 返回的实际长度可能大于或小于请求值，取较小者作为遍历上界。
            let bound = (used as usize).min(buf.len());
            result = Some(parse_process_snapshot(buf.as_ptr(), bound));
            break;
        }
        if status == STATUS_INFO_LENGTH_MISMATCH {
            // 缓冲区不足：按内核回报长度增长，至少翻倍。
            let next = used.max(size.saturating_mul(2));
            if next <= size {
                break;
            }
            size = next.min(64 * 1024 * 1024);
            continue;
        }
        break;
    }
    result
}

/// 遍历 `SYSTEM_PROCESS_INFORMATION` 单向链表，解析为快照列表。
unsafe fn parse_process_snapshot(base: *const u8, bound: usize) -> Vec<ProcSnapshot> {
    let mut out = Vec::new();
    let mut offset = 0usize;
    // 结构体对齐要求 8 字节；base 来自 Vec<u8> 不保证，用逐字节复制规避未对齐引用。
    while offset + size_of::<SYSTEM_PROCESS_INFORMATION>() <= bound {
        let mut info: SYSTEM_PROCESS_INFORMATION = std::mem::zeroed();
        std::ptr::copy_nonoverlapping(
            base.add(offset),
            &mut info as *mut SYSTEM_PROCESS_INFORMATION as *mut u8,
            size_of::<SYSTEM_PROCESS_INFORMATION>(),
        );

        let pid = info.UniqueProcessId as u32;
        let name_len = (info.ImageName.Length / 2) as usize;
        let name = if !info.ImageName.Buffer.is_null() && name_len > 0 {
            let slice = std::slice::from_raw_parts(info.ImageName.Buffer, name_len);
            String::from_utf16_lossy(slice)
        } else {
            String::new()
        };
        out.push(ProcSnapshot {
            pid,
            parent_pid: info.Reserved2 as u32,
            name,
            session_id: info.SessionId,
            working_set: info.WorkingSetSize,
        });

        let step = info.NextEntryOffset as usize;
        if step == 0 {
            break;
        }
        offset = offset.saturating_add(step);
    }
    out
}

/// 门控判定结果。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Gate {
    /// 差额主导：进程工作集总和远低于使用中内存，修剪进程无效。
    DiffDominated,
    /// 提交率过高：修剪工作集不降低提交量。
    CommitTooHigh,
    /// 候选收益过低。
    LowYield,
    /// 通过门控，可以修剪。
    Proceed,
}

impl Gate {
    fn label(self) -> &'static str {
        match self {
            Gate::DiffDominated => "diff_dominated",
            Gate::CommitTooHigh => "commit_too_high",
            Gate::LowYield => "low_yield",
            Gate::Proceed => "proceed",
        }
    }
}

/// 计算提交率（百分比），提交上限为 0 时视为 0。
fn commit_pct(mem: &MemStats) -> f64 {
    if mem.commit_limit == 0 {
        0.0
    } else {
        mem.commit_total as f64 * 100.0 / mem.commit_limit as f64
    }
}

/// 永不修剪的系统关键进程名（小写，不含 .exe）。
const PROTECTED_NAMES: &[&str] = &[
    "system",
    "registry",
    "smss",
    "csrss",
    "wininit",
    "winlogon",
    "services",
    "lsass",
    "lsm",
    "svchost",
    "dwm",
    "fontdrvhost",
    "sihost",
    "shellapplication",
    "startmenuexperiencehost",
    "searchhost",
    "searchindexer",
    "msmpeng",
    "securityhealthservice",
    "audiodg",
    "vmmem",
    "vmmemwsl",
];

/// 进程名是否属于虚拟机/沙箱宿主（按子串匹配）。
fn is_vm_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    ["vmware", "virtualbox", "qemu", "vbox", "wsl", "hyper-v"].iter()
        .any(|k| lower.contains(k))
}

/// 进程是否受保护（系统关键进程、虚拟机、PID 0/4、无名的系统条目）。
fn is_protected(p: &ProcSnapshot) -> bool {
    if p.pid == 0 || p.pid == 4 || p.name.is_empty() {
        return true;
    }
    let lower = p.name.trim_end_matches(".exe").to_ascii_lowercase();
    PROTECTED_NAMES.iter().any(|n| *n == lower) || is_vm_name(&lower)
}

/// 给定前台进程 PID，沿父链收集所有受保护的 PID（含自身）。
fn protected_pid_chain(procs: &[ProcSnapshot], fg_pid: u32) -> std::collections::HashSet<u32> {
    let mut set = std::collections::HashSet::new();
    let mut cur = fg_pid;
    // 最多回溯 16 层，防止异常父链造成死循环。
    for _ in 0..16 {
        if cur == 0 || set.contains(&cur) {
            break;
        }
        set.insert(cur);
        let parent = procs
            .iter()
            .find(|p| p.pid == cur)
            .map(|p| p.parent_pid)
            .unwrap_or(0);
        if parent == cur || parent == 0 {
            break;
        }
        cur = parent;
    }
    set
}

/// 从快照中查当前进程所在会话 ID；查不到返回 0（表示仅同会话为零的条目）。
fn session_of(procs: &[ProcSnapshot], pid: u32) -> u32 {
    procs
        .iter()
        .find(|p| p.pid == pid)
        .map(|p| p.session_id)
        .unwrap_or(0)
}

/// 根据诊断摘要做门控判定。
fn judge(mem: &MemStats, proc_ws_total: u64, trimmable: u64) -> Gate {
    // 提交率过高：修剪工作集不降低 Commit。
    if commit_pct(mem) >= COMMIT_LIMIT_PCT {
        return Gate::CommitTooHigh;
    }
    // 差额主导：进程工作集总和远低于使用中内存，差额主要来自内核态/压缩。
    if mem.in_use > 0 {
        let ratio = proc_ws_total as f64 / mem.in_use as f64;
        if ratio < WS_DOMINANCE_RATIO {
            return Gate::DiffDominated;
        }
    }
    // 候选收益过低。
    if trimmable < MIN_TRIMMABLE_BYTES {
        return Gate::LowYield;
    }
    Gate::Proceed
}

// ---------------------------------------------------------------------------
// 主题
// ---------------------------------------------------------------------------

unsafe fn is_light_theme() -> bool {
    let subkey = wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let value = wide("SystemUsesLightTheme");
    let mut data: u32 = 0;
    let mut cb: u32 = 4;
    let rc = RegGetValueW(
        HKEY_CURRENT_USER,
        subkey.as_ptr(),
        value.as_ptr(),
        RRF_RT_REG_DWORD,
        null_mut(),
        &mut data as *mut u32 as *mut c_void,
        &mut cb,
    );
    rc == 0 && data == 1
}

// ---------------------------------------------------------------------------
// 主循环与窗口
// ---------------------------------------------------------------------------

struct App {
    hwnd: HWND,
    font: HFONT,
    font_dpi: u32,
    /// 上次采样：InterfaceIndex -> (InOctets, OutOctets)
    last: HashMap<u32, (u64, u64)>,
    last_at: Instant,
    down: f64,
    up: f64,
    /// 上次成功采样的内存占用率（0–100）。
    mem: u32,
    /// 波浪动画相位（弧度），每帧递增。
    phase: f64,
    /// 上次主题检测时间。
    last_theme_at: Instant,
    /// 是否已进入高压状态（占用率 >= 阈值）。跌破阈值时清除。
    high_pressure: bool,
    /// 上次清理尝试的时刻，用于 5 分钟冷却。
    last_cleanup_at: Option<Instant>,
    /// 上次诊断的门控结论标签（仅用于日志上下文）。
    last_gate: &'static str,
    ticks: u64,
    light: bool,
    visible: bool,
    debug: bool,
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_CLOSE {
        ExitProcess(0);
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

unsafe fn run(debug: bool) {
    let hinst = GetModuleHandleW(null());
    let class = wide(CLASS_NAME);
    let wc = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(wndproc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinst,
        hIcon: null_mut(),
        hCursor: null_mut(),
        hbrBackground: null_mut(),
        lpszMenuName: null(),
        lpszClassName: class.as_ptr(),
    };
    RegisterClassW(&wc);

    let ex_style = WS_EX_LAYERED
        | WS_EX_TOOLWINDOW
        | WS_EX_NOACTIVATE
        | WS_EX_TOPMOST
        | WS_EX_TRANSPARENT;
    let title = wide(WINDOW_TITLE);
    let hwnd = CreateWindowExW(
        ex_style,
        class.as_ptr(),
        title.as_ptr(),
        WS_POPUP,
        -10000,
        -10000,
        10,
        10,
        null_mut(),
        null_mut(),
        hinst,
        null(),
    );
    if hwnd.is_null() {
        return;
    }

    let mut app = App {
        hwnd,
        font: null_mut(),
        font_dpi: 0,
        last: HashMap::new(),
        last_at: Instant::now(),
        down: 0.0,
        up: 0.0,
        mem: 0,
        phase: 0.0,
        last_theme_at: Instant::now(),
        high_pressure: false,
        last_cleanup_at: None,
        last_gate: "none",
        ticks: 0,
        light: false,
        visible: false,
        debug,
    };

    loop {
        app.tick();
        std::thread::sleep(Duration::from_millis(FRAME_MS));
    }
}

impl App {
    unsafe fn pump(&self) {
        let mut msg: MSG = std::mem::zeroed();
        while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    unsafe fn hide(&mut self) {
        if self.visible {
            ShowWindow(self.hwnd, SW_HIDE);
            self.visible = false;
        }
    }

    unsafe fn ensure_font(&mut self, dpi: u32) {
        if !self.font.is_null() && self.font_dpi == dpi {
            return;
        }
        if !self.font.is_null() {
            DeleteObject(self.font);
        }
        let px = (FONT_PX * dpi as f64 / 96.0).round() as i32;
        let face = wide("Segoe UI");
        self.font = CreateFontW(
            -px,
            0,
            0,
            0,
            FW_NORMAL as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            ANTIALIASED_QUALITY as u32,
            (DEFAULT_PITCH | FF_DONTCARE) as u32,
            face.as_ptr(),
        );
        self.font_dpi = dpi;
    }

    /// 在每秒采样分支后调用。实现 85% 触发、5 分钟冷却、跌破重置的状态机，
    /// 触发时先诊断再决定是否修剪。全程静默，结果仅写 debug 日志。
    unsafe fn maybe_cleanup(&mut self) {
        // 跌破阈值：重置高压标记与冷却，使下次越线立即触发。
        if self.mem < CLEANUP_TRIGGER_PCT {
            if self.high_pressure {
                if self.debug {
                    append_debug_log("cleanup: load dropped below threshold, reset");
                }
            }
            self.high_pressure = false;
            self.last_cleanup_at = None;
            self.last_gate = "none";
            return;
        }

        // 越线首次：记录高压起点并立即尝试。
        if !self.high_pressure {
            self.high_pressure = true;
        }

        // 冷却判断：持续高压时距上次尝试不足冷却期则跳过。
        if let Some(last) = self.last_cleanup_at {
            if last.elapsed() < CLEANUP_COOLDOWN {
                return;
            }
        }
        self.last_cleanup_at = Some(Instant::now());

        // 诊断：整机统计 + 进程快照。任一失败则跳过本次，保留状态不动。
        let Some(mem) = sample_mem_stats() else {
            if self.debug {
                append_debug_log("cleanup: skip, memory stats failed");
            }
            self.last_gate = "stats_failed";
            return;
        };
        let Some(procs) = snapshot_processes() else {
            if self.debug {
                append_debug_log("cleanup: skip, process snapshot failed");
            }
            self.last_gate = "snapshot_failed";
            return;
        };

        // 前台进程 PID 及其父链，先算出用于保护。
        let fg_hwnd = GetForegroundWindow();
        let mut fg_pid = 0u32;
        if !fg_hwnd.is_null() {
            GetWindowThreadProcessId(fg_hwnd, &mut fg_pid);
        }
        let self_pid = GetCurrentProcessId();
        let self_sid = session_of(&procs, self_pid);
        let protected_pids = protected_pid_chain(&procs, fg_pid);

        // 候选筛选：排除受保护进程、前台父链、自身、跨会话进程。
        let mut candidates: Vec<&ProcSnapshot> = procs
            .iter()
            .filter(|p| {
                !is_protected(p)
                    && p.pid != self_pid
                    && !protected_pids.contains(&p.pid)
                    && p.session_id == self_sid
            })
            .collect();

        let proc_ws_total: u64 = procs.iter().map(|p| p.working_set as u64).sum();
        let trimmable: u64 = candidates.iter().map(|p| p.working_set as u64).sum();
        let gate = judge(&mem, proc_ws_total, trimmable);
        self.last_gate = gate.label();

        if self.debug {
            append_debug_log(&format!(
                "cleanup: load={}% in_use={}MB proc_ws={}MB commit={:.1}% candidates={} trimmable={}MB gate={}",
                mem.load,
                mem.in_use / 1024 / 1024,
                proc_ws_total / 1024 / 1024,
                commit_pct(&mem),
                candidates.len(),
                trimmable / 1024 / 1024,
                gate.label()
            ));
        }

        if gate != Gate::Proceed {
            // 门槛未过：一条日志说明跳过原因，不修剪任何进程。
            if self.debug {
                append_debug_log(&format!(
                    "cleanup: skipped by gate={}, no process trimmed",
                    gate.label()
                ));
            }
            return;
        }

        // 执行修剪：按工作集从大到小，总时间预算封顶，单个失败跳过。
        candidates.sort_by(|a, b| b.working_set.cmp(&a.working_set));
        let started = Instant::now();
        let mut trimmed = 0usize;
        let mut failed = 0usize;
        let mut freed: u64 = 0;
        for p in &candidates {
            if started.elapsed() >= CLEANUP_BUDGET {
                if self.debug {
                    append_debug_log("cleanup: budget reached, stop trimming");
                }
                break;
            }
            let before = p.working_set;
            let handle = OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SET_QUOTA,
                0,
                p.pid,
            );
            if handle.is_null() {
                failed += 1;
                continue;
            }
            let ok = K32EmptyWorkingSet(handle) != 0;
            CloseHandle(handle);
            if ok {
                trimmed += 1;
                freed = freed.saturating_add(before as u64);
                if self.debug {
                    append_debug_log(&format!(
                        "cleanup: trimmed pid={} name={} ws_before={}MB",
                        p.pid,
                        p.name,
                        before / 1024 / 1024
                    ));
                }
            } else {
                failed += 1;
                if self.debug {
                    append_debug_log(&format!(
                        "cleanup: trim failed pid={} name={} err={}",
                        p.pid,
                        p.name,
                        std::io::Error::last_os_error()
                    ));
                }
            }
        }

        // 修剪后重新采样一次整机占用，记录前后对比。
        let after = sample_mem_stats().map(|m| m.load).unwrap_or(mem.load);
        if self.debug {
            append_debug_log(&format!(
                "cleanup: done trimmed={} failed={} ws_targeted={}MB load_before={}% load_after={}% elapsed={}ms",
                trimmed,
                failed,
                freed / 1024 / 1024,
                mem.load,
                after,
                started.elapsed().as_millis()
            ));
        }
    }

    unsafe fn should_hide(&self, tray: HWND, tb: &RECT) -> bool {
        if IsWindowVisible(tray) == 0 {
            return true;
        }
        let mon = MonitorFromWindow(tray, MONITOR_DEFAULTTONEAREST);
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(mon, &mut mi) == 0 {
            return false;
        }
        let mr = mi.rcMonitor;
        // 自动隐藏时任务栏被移出屏幕
        if tb.bottom <= mr.top || tb.top >= mr.bottom || tb.right <= mr.left || tb.left >= mr.right {
            return true;
        }
        // 前台全屏应用（游戏、播放器）时隐藏
        let fg = GetForegroundWindow();
        if !fg.is_null() && fg != tray {
            let mut fr: RECT = std::mem::zeroed();
            if GetWindowRect(fg, &mut fr) != 0 {
                let fullscreen = fr.left <= mr.left
                    && fr.top <= mr.top
                    && fr.right >= mr.right
                    && fr.bottom >= mr.bottom;
                if fullscreen {
                    let mut buf = [0u16; 64];
                    let n = GetClassNameW(fg, buf.as_mut_ptr(), buf.len() as i32);
                    let cls = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
                    if cls != "Progman" && cls != "WorkerW" && cls != "Shell_TrayWnd" {
                        return true;
                    }
                }
            }
        }
        false
    }

    unsafe fn tick(&mut self) {
        self.pump();
        let now = Instant::now();

        // 主题检测：每 30 秒一次（独立于采样门控）。首次立即检测。
        if self.last_theme_at.elapsed() >= Duration::from_millis(THEME_MS) || self.ticks == 0 {
            self.light = is_light_theme();
            self.last_theme_at = now;
        }

        // 采样门控：网速与内存占用每秒一次，重绘与波浪动画仍按帧进行。
        if now.duration_since(self.last_at) >= Duration::from_millis(SAMPLE_MS) || self.ticks == 0 {
            let dt = now.duration_since(self.last_at).as_secs_f64().max(0.1);
            self.last_at = now;

            let samples = sample_octets();
            if self.ticks > 0 {
                let mut in_delta = 0u64;
                let mut out_delta = 0u64;
                for &(idx, in_bytes, out_bytes) in &samples {
                    if let Some(&(last_in, last_out)) = self.last.get(&idx) {
                        // 新出现的网卡或计数器重置时忽略本次增量，避免虚假尖峰
                        if in_bytes >= last_in {
                            in_delta = in_delta.saturating_add(in_bytes - last_in);
                        }
                        if out_bytes >= last_out {
                            out_delta = out_delta.saturating_add(out_bytes - last_out);
                        }
                    }
                }
                self.down = in_delta as f64 / dt;
                self.up = out_delta as f64 / dt;
            }
            self.last = samples
                .into_iter()
                .map(|(idx, in_bytes, out_bytes)| (idx, (in_bytes, out_bytes)))
                .collect();

            // 内存占用采样；失败时保留上次有效值。
            if let Some(mem) = sample_memory_load() {
                self.mem = mem;
            }

            // 内存清理：诊断门控与受保护修剪（仅高压触发，静默）。
            self.maybe_cleanup();
        }

        // 波浪相位每帧递增，约 30fps 下每秒推进约 3.2 弧度。
        self.phase = (self.phase + 0.105) % std::f64::consts::TAU;
        self.ticks += 1;

        let tray = FindWindowW(wide("Shell_TrayWnd").as_ptr(), null());
        if tray.is_null() {
            self.hide();
            return;
        }
        let mut tb: RECT = std::mem::zeroed();
        if GetWindowRect(tray, &mut tb) == 0 {
            self.hide();
            return;
        }
        if self.should_hide(tray, &tb) {
            self.hide();
            return;
        }

        let dpi = GetDpiForWindow(tray);
        let dpi = if dpi == 0 { 96 } else { dpi };
        let scale = dpi as f64 / 96.0;
        self.ensure_font(dpi);

        // 右边界：托盘区左边界再往左留一点空隙
        let tb_width = tb.right - tb.left;
        let mut right = tb.right - (220.0 * scale) as i32;
        let notify = FindWindowExW(
            tray,
            null_mut(),
            wide("TrayNotifyWnd").as_ptr(),
            null(),
        );
        if !notify.is_null() {
            let mut nr: RECT = std::mem::zeroed();
            if GetWindowRect(notify, &mut nr) != 0 {
                let nr_width = nr.right - nr.left;
                if nr.left > tb.left + tb_width / 2 && nr_width > 0 && nr_width < tb_width * 8 / 10 {
                    right = nr.left - (4.0 * scale).round() as i32;
                }
            }
        }

        let line1 = format!("↓ {}", fmt_speed(self.down));
        let line2 = format!("↑ {}", fmt_speed(self.up));

        // 测量文字尺寸
        let sdc = GetDC(null_mut());
        let old_font = SelectObject(sdc, self.font);
        let w1 = line1.encode_utf16().collect::<Vec<u16>>();
        let w2 = line2.encode_utf16().collect::<Vec<u16>>();
        let mut sz1: SIZE = std::mem::zeroed();
        let mut sz2: SIZE = std::mem::zeroed();
        GetTextExtentPoint32W(sdc, w1.as_ptr(), w1.len() as i32, &mut sz1);
        GetTextExtentPoint32W(sdc, w2.as_ptr(), w2.len() as i32, &mut sz2);
        SelectObject(sdc, old_font);
        ReleaseDC(null_mut(), sdc);

        let line_h = sz1.cy.max(sz2.cy);
        let pad_x = (3.0 * scale).round() as i32;
        let pad_y = (1.0 * scale).round().max(1.0) as i32;
        let gap = (line_h / 6).max(1);

        // 水球尺寸随 DPI 缩放，但不超过任务栏可用高度。
        let ball_d = (BALL_DIAMETER_PX * scale).round() as i32;
        let ball_gap = (BALL_GAP_PX * scale).round() as i32;

        let text_w = sz1.cx.max(sz2.cx);
        let win_w = text_w + ball_d + ball_gap + pad_x * 2;
        let mut win_h = line_h * 2 + gap + pad_y * 2;
        let tb_h = tb.bottom - tb.top;
        if win_h > tb_h - 2 {
            win_h = tb_h - 2;
        }
        // 球高度以实际窗口高度与行高区较大值，避免被过矮的窗口裁切。
        let ball_d = ball_d.min(win_h);
        let x = right - win_w;
        let mut y = tb.top + (tb_h - win_h) / 2;
        if y < tb.top {
            y = tb.top;
        }

        self.paint(&w1, &w2, sz1, sz2, win_w, win_h, pad_x, pad_y, line_h, gap, ball_d);
        SetWindowPos(
            self.hwnd,
            HWND_TOPMOST,
            x,
            y,
            win_w,
            win_h,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        self.visible = true;

        if self.debug {
            let msg = format!(
                "tick={} down={:.2}KB/s up={:.2}KB/s mem={}% phase={:.2} tray=({},{},{},{}) dpi={} win=({},{} {}x{}) ball={} light={}",
                self.ticks,
                self.down / 1024.0,
                self.up / 1024.0,
                self.mem,
                self.phase,
                tb.left,
                tb.top,
                tb.right,
                tb.bottom,
                dpi,
                x,
                y,
                win_w,
                win_h,
                ball_d,
                self.light
            );
            append_debug_log(&msg);
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn paint(
        &mut self,
        line1: &[u16],
        line2: &[u16],
        sz1: SIZE,
        sz2: SIZE,
        w: i32,
        h: i32,
        pad_x: i32,
        pad_y: i32,
        line_h: i32,
        gap: i32,
        ball_d: i32,
    ) {
        if w <= 0 || h <= 0 {
            return;
        }
        let screen = GetDC(null_mut());
        let mem = CreateCompatibleDC(screen);
        let bmi = bitmap_info(w, h);
        let mut bits: *mut c_void = null_mut();
        let dib = CreateDIBSection(mem, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if dib.is_null() || bits.is_null() {
            DeleteDC(mem);
            ReleaseDC(null_mut(), screen);
            return;
        }
        let old_bmp = SelectObject(mem, dib);
        std::ptr::write_bytes(bits as *mut u8, 0, (w * h * 4) as usize);

        SetBkMode(mem, TRANSPARENT as i32);
        SetTextColor(mem, 0x00FF_FFFF);
        let old_font = SelectObject(mem, self.font);
        let x1 = w - pad_x - sz1.cx;
        let x2 = w - pad_x - sz2.cx;
        TextOutW(mem, x1, pad_y, line1.as_ptr(), line1.len() as i32);
        TextOutW(
            mem,
            x2,
            pad_y + line_h + gap,
            line2.as_ptr(),
            line2.len() as i32,
        );
        SelectObject(mem, old_font);
        GdiFlush();

        let count = (w * h) as usize;
        let px = bits as *mut u32;

        // 先绘制水球（左侧，直接写入彩色预乘 alpha 像素）。
        let ball_right = pad_x + ball_d;
        draw_ball(px, w, h, pad_x, ball_d, self.mem, self.phase, self.light);

        // DIB 内存字节序为 BGRA，GDI 只写了 RGB；按亮度生成 alpha，重建为纯色文字。
        // 球区（x < ball_right）已是最终彩色像素，跳过以免被灰度化。
        let (cr, cg, cb) = if self.light {
            (32u32, 32u32, 32u32)
        } else {
            (255u32, 255u32, 255u32)
        };
        let mut nonzero = 0u32;
        let mut maxa = 0u32;
        for i in 0..count {
            if (i % w as usize) < ball_right.max(0) as usize {
                continue;
            }
            let v = *px.add(i);
            let b = v & 0xFF;
            let g = (v >> 8) & 0xFF;
            let r = (v >> 16) & 0xFF;
            let a = (r * 299 + g * 587 + b * 114) / 1000;
            if a > 0 {
                nonzero += 1;
                if a > maxa {
                    maxa = a;
                }
            }
            // UpdateLayeredWindow 的 AC_SRC_ALPHA 是预乘 alpha，颜色要乘上 a
            let pr = (cr * a + 127) / 255;
            let pg = (cg * a + 127) / 255;
            let pb = (cb * a + 127) / 255;
            *px.add(i) = (a << 24) | (pr << 16) | (pg << 8) | pb;
        }

        let src = POINT { x: 0, y: 0 };
        let size = SIZE { cx: w, cy: h };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let ret = UpdateLayeredWindow(
            self.hwnd,
            screen,
            null(),
            &size,
            mem,
            &src,
            0,
            &blend,
            ULW_ALPHA,
        );
        if self.debug {
            append_debug_log(&format!(
                "paint w={} h={} dib_ok={} nonzero={} maxa={} ulw_ret={} err={}",
                w,
                h,
                !dib.is_null(),
                nonzero,
                maxa,
                ret,
                GetLastError()
            ));
        }

        SelectObject(mem, old_bmp);
        DeleteObject(dib);
        DeleteDC(mem);
        ReleaseDC(null_mut(), screen);
    }
}

/// 5x7 位图字体，索引 0–9 为数字，10 为 '%'。每行低 5 位表示一列像素。
const FONT_5X7: [[u8; 7]; 11] = [
    [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E], // 0
    [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E], // 1
    [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F], // 2
    [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E], // 3
    [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02], // 4
    [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E], // 5
    [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E], // 6
    [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08], // 7
    [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E], // 8
    [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C], // 9
    [0x19, 0x1A, 0x02, 0x04, 0x08, 0x0B, 0x13], // %
];

/// 球内百分比数字的缩放比例（分子/分母）。1 倍偏小、2 倍偏大，取 3/2。
const BALL_DIGIT_SCALE_NUM: i32 = 3;
const BALL_DIGIT_SCALE_DEN: i32 = 2;

/// 在 DIB 像素缓冲左侧绘制内存水球：圆形描边、两层波浪水体与球心百分比。
/// 像素格式与现有 paint 一致，为预乘 alpha 的 BGRA（u32 = A<<24|R<<16|G<<8|B）。
#[allow(clippy::too_many_arguments)]
unsafe fn draw_ball(
    px: *mut u32,
    w: i32,
    h: i32,
    ball_left: i32,
    ball_d: i32,
    mem: u32,
    phase: f64,
    light: bool,
) {
    if ball_d <= 4 {
        return;
    }
    let cx = ball_left as f64 + ball_d as f64 / 2.0;
    let cy = h as f64 / 2.0;
    let r = ball_d as f64 / 2.0 - 0.5;

    let (wr, wg, wb) = water_color(mem, light);
    let (fr, fgn, fb) = if light { (32u32, 32u32, 32u32) } else { (255u32, 255u32, 255u32) };

    // 水位（y 向下）：0% 在球底，100% 在球顶。
    let top = cy + r - 2.0 * r * (mem as f64 / 100.0);
    let amp1 = r * 0.10;
    let amp2 = r * 0.07;
    let k1 = std::f64::consts::TAU * 1.6 / ball_d as f64;
    let k2 = k1 * 1.3;

    let x0 = ball_left.max(0);
    let x1 = (ball_left + ball_d).min(w);
    for y in 0..h {
        for x in x0..x1 {
            let dx = x as f64 - cx;
            let dy = y as f64 - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist > r + 0.5 {
                continue;
            }
            // 圆形边缘 1px 抗锯齿。
            let edge = if dist > r - 0.6 { (r + 0.5 - dist).clamp(0.0, 1.0) } else { 1.0 };
            if edge <= 0.0 {
                continue;
            }

            let (a_base, rr, gg, bb) = if dist >= r - 1.0 {
                // 描边
                (220.0 * edge, fr, fgn, fb)
            } else {
                let s1 = top + amp1 * (k1 * dx + phase).sin();
                let s2 = top + amp2 * (k2 * dx + phase * 0.72 + 1.9).sin();
                let yf = y as f64;
                if yf >= s1 {
                    (235.0 * edge, wr, wg, wb) // 主层 alpha ≈ 0.92
                } else if yf >= s2 {
                    (140.0 * edge, wr, wg, wb) // 次层 alpha ≈ 0.55
                } else {
                    (0.0, 0, 0, 0)
                }
            };
            if a_base > 0.0 {
                let av = a_base.round().min(255.0) as u32;
                let pr = rr * av / 255;
                let pg = gg * av / 255;
                let pb = bb * av / 255;
                *px.add((y * w + x) as usize) = (av << 24) | (pr << 16) | (pg << 8) | pb;
            }
        }
    }

    // 球心百分比数字（沿用文字前景色）。点阵按 BALL_DIGIT_SCALE_* 比例放大，
    // 用最近邻采样；标签过长（如 100%）时自动降回 1 倍，避免超出球径。
    let label = format!("{}%", mem);
    let glyph_w: i32 = 5;
    let glyph_h: i32 = 7;
    let gap: i32 = 1;
    let n = label.len() as i32;
    let logical_w = n * (glyph_w + gap) - gap;
    let (num, den) = if logical_w * BALL_DIGIT_SCALE_NUM / BALL_DIGIT_SCALE_DEN > ball_d - 6 {
        (1, 1)
    } else {
        (BALL_DIGIT_SCALE_NUM, BALL_DIGIT_SCALE_DEN)
    };
    // 目标像素 p 对应原点阵坐标 p*den/num，最近邻取整。
    let total_w = logical_w * num / den;
    let total_h = glyph_h * num / den;
    let sx = cx.round() as i32 - total_w / 2;
    let sy = cy.round() as i32 - total_h / 2;
    for py in 0..total_h {
        let row = (py * den / num) as usize;
        let y = sy + py;
        if y < 0 || y >= h {
            continue;
        }
        for (gi, c) in label.bytes().enumerate() {
            let idx = match c {
                b'0'..=b'9' => (c - b'0') as usize,
                b'%' => 10,
                _ => continue,
            };
            let glyph = &FONT_5X7[idx];
            let base_x = sx + gi as i32 * (glyph_w + gap) * num / den;
            for pcol in 0..(glyph_w * num / den) {
                let col = (pcol * den / num) as usize;
                if (glyph[row] >> (4 - col)) & 1 == 1 {
                    let x = base_x + pcol;
                    if x >= 0 && x < w {
                        *px.add((y * w + x) as usize) =
                            (255u32 << 24) | (fr << 16) | (fgn << 8) | fb;
                    }
                }
            }
        }
    }
}

fn bitmap_info(w: i32, h: i32) -> BITMAPINFO {
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: (w * h * 4) as u32,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: [RGBQUAD {
            rgbBlue: 0,
            rgbGreen: 0,
            rgbRed: 0,
            rgbReserved: 0,
        }],
    }
}

fn append_debug_log(msg: &str) {
    use std::io::Write;
    let path = std::env::temp_dir().join("NetSpeedTray.log");
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{}", msg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats(load: u32, in_use: u64, commit_total: u64, commit_limit: u64) -> MemStats {
        MemStats {
            load,
            in_use,
            commit_total,
            commit_limit,
        }
    }

    #[test]
    fn commit_rate_is_computed_from_pagefile_fields() {
        let m = stats(85, 15 * 1024 * 1024 * 1024, 90, 100);
        assert!((commit_pct(&m) - 90.0).abs() < 0.01);
        let zero = stats(0, 0, 0, 0);
        assert_eq!(commit_pct(&zero), 0.0);
    }

    #[test]
    fn gate_skips_when_commit_too_high() {
        // 提交率 95%，即便其他条件满足也应跳过。
        let m = stats(90, 1000, 95, 100);
        assert_eq!(judge(&m, 1000, MIN_TRIMMABLE_BYTES), Gate::CommitTooHigh);
    }

    #[test]
    fn gate_skips_when_difference_dominated() {
        // 提交率正常，但进程工作集总和远低于使用中内存。
        let m = stats(88, 1000, 50, 100);
        assert_eq!(
            judge(&m, 100, MIN_TRIMMABLE_BYTES),
            Gate::DiffDominated
        );
    }

    #[test]
    fn gate_skips_when_yield_too_low() {
        // 提交率正常，进程工作集占使用中比例足够，但候选可修剪量低于下限。
        let m = stats(86, 1000, 50, 100);
        assert_eq!(judge(&m, 900, MIN_TRIMMABLE_BYTES - 1), Gate::LowYield);
    }

    #[test]
    fn gate_proceeds_when_all_conditions_pass() {
        let m = stats(87, 1000, 50, 100);
        assert_eq!(judge(&m, 900, MIN_TRIMMABLE_BYTES), Gate::Proceed);
    }

    #[test]
    fn protected_names_match_system_processes() {
        for name in ["svchost.exe", "MsMpEng.exe", "dwm", "vmmemWSL"] {
            let p = ProcSnapshot {
                pid: 123,
                parent_pid: 4,
                name: name.into(),
                session_id: 1,
                working_set: 1024,
            };
            assert!(is_protected(&p), "{} should be protected", name);
        }
        let normal = ProcSnapshot {
            pid: 999,
            parent_pid: 4,
            name: "chrome.exe".into(),
            session_id: 1,
            working_set: 1024,
        };
        assert!(!is_protected(&normal));
    }
}
