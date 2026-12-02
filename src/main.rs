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
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::System::Threading::{CreateMutexW, ExitProcess};
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const CLASS_NAME: &str = "NetSpeedTrayOverlay";
const WINDOW_TITLE: &str = "NetSpeedTray";
const MUTEX_NAME: &str = "Local\\NetSpeedTray.SingleInstance";
const RUN_VALUE_NAME: &str = "NetSpeedTray";

/// 字号（逻辑像素，96 DPI 下）。
const FONT_PX: f64 = 12.0;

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
        ticks: 0,
        light: false,
        visible: false,
        debug,
    };

    loop {
        app.tick();
        std::thread::sleep(Duration::from_millis(1000));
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
        self.ticks += 1;

        if self.ticks % 30 == 1 {
            self.light = is_light_theme();
        }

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

        let win_w = sz1.cx.max(sz2.cx) + pad_x * 2;
        let mut win_h = line_h * 2 + gap + pad_y * 2;
        let tb_h = tb.bottom - tb.top;
        if win_h > tb_h - 2 {
            win_h = tb_h - 2;
        }
        let x = right - win_w;
        let mut y = tb.top + (tb_h - win_h) / 2;
        if y < tb.top {
            y = tb.top;
        }

        self.paint(&w1, &w2, sz1, sz2, win_w, win_h, pad_x, pad_y, line_h, gap);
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
                "tick={} down={:.2}KB/s up={:.2}KB/s tray=({},{},{},{}) dpi={} win=({},{} {}x{}) light={}",
                self.ticks,
                self.down / 1024.0,
                self.up / 1024.0,
                tb.left,
                tb.top,
                tb.right,
                tb.bottom,
                dpi,
                x,
                y,
                win_w,
                win_h,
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

        // DIB 内存字节序为 BGRA，GDI 只写了 RGB；按亮度生成 alpha，重建为纯色文字
        let (cr, cg, cb) = if self.light {
            (32u32, 32u32, 32u32)
        } else {
            (255u32, 255u32, 255u32)
        };
        let count = (w * h) as usize;
        let px = bits as *mut u32;
        let mut nonzero = 0u32;
        let mut maxa = 0u32;
        for i in 0..count {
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
