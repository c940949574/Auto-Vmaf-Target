//! Windows 显示缩放（DPI）相关的系统交互。
//!
//! 单独成文件的目的：`bin/gui.rs` 只留一行调用，以后调 DPI 策略、
//! 换窗口初始尺寸公式，都只动这里。
//!
//! 关键事实（RS录播姬 上实测，与本项目同一个 winit/eframe 版本）：
//! - 不声明 DPI 感知时，Windows 把进程当 96dpi 的「虚拟机」：
//!   winit 报 scale_factor = 1.0，egui 按 1:1 画完再被系统位图拉伸，
//!   高缩放下字是糊的，也拿不到真实倍数，`ui_zoom` 就没有正确基准可乘。
//! - 声明 Per-Monitor V2 之后，`GetDpiForMonitor(EFFECTIVE)` 才是
//!   用户设置的真实缩放（144 = 150%，192 = 200%）。
//! - `GetDeviceCaps(LOGPIXELSX)` / `GetDpiForSystem()` 只反映**主显示器**，
//!   副屏单独设过缩放时不体现。

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;

    const DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: isize = -4;
    /// 系统级感知：整块屏幕按主屏密度渲染，跨屏交给 Windows 位图缩放。
    /// 代价是界面会糊，好处是跨屏时窗口尺寸寸步不动、绝不闪。
    const DPI_AWARENESS_CONTEXT_SYSTEM_AWARE: isize = -2;
    const MDT_EFFECTIVE_DPI: i32 = 0;
    const LOGPIXELSX: i32 = 88;
    const SPI_GETWORKAREA: u32 = 0x0030;
    const MONITOR_DEFAULTTONEAREST: u32 = 2;
    /// SetWindowPos 标志：不改位置、不改层级、不激活
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOZORDER: u32 = 0x0004;
    const SWP_NOACTIVATE: u32 = 0x0010;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn GetCurrentProcessId() -> u32;
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn SetProcessDpiAwarenessContext(value: isize) -> i32;
        fn SetProcessDPIAware() -> i32;
        fn GetDC(hwnd: *mut c_void) -> *mut c_void;
        fn ReleaseDC(hwnd: *mut c_void, hdc: *mut c_void) -> i32;
        fn GetDpiForSystem() -> u32;
        fn GetDpiForWindow(hwnd: *mut c_void) -> u32;
        fn MonitorFromWindow(hwnd: *mut c_void, flags: u32) -> *mut c_void;
        fn MonitorFromPoint(pt: Point, flags: u32) -> *mut c_void;
        fn SystemParametersInfoW(action: u32, param: u32, data: *mut c_void, win_ini: u32) -> i32;
        fn EnumDisplayMonitors(
            hdc: *mut c_void,
            clip: *mut Rect,
            cb: MonitorProc,
            data: isize,
        ) -> i32;
        fn GetMonitorInfoW(monitor: *mut c_void, info: *mut MonitorInfo) -> i32;
        fn EnumWindows(
            cb: unsafe extern "system" fn(*mut c_void, isize) -> i32,
            data: isize,
        ) -> i32;
        fn GetWindowThreadProcessId(hwnd: *mut c_void, pid: *mut u32) -> u32;
        fn IsWindowVisible(hwnd: *mut c_void) -> i32;
        fn GetWindowRect(hwnd: *mut c_void, rect: *mut Rect) -> i32;
        fn SetWindowPos(
            hwnd: *mut c_void,
            after: *mut c_void,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            flags: u32,
        ) -> i32;
        fn GetAsyncKeyState(vkey: i32) -> i16;
    }

    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn GetDeviceCaps(hdc: *mut c_void, index: i32) -> i32;
    }

    #[link(name = "shcore")]
    unsafe extern "system" {
        fn SetProcessDpiAwareness(value: i32) -> i32;
        fn GetDpiForMonitor(monitor: *mut c_void, dpi_type: i32, x: *mut u32, y: *mut u32) -> i32;
        fn GetProcessDpiAwareness(process: *mut c_void, value: *mut i32) -> i32;
    }

    type MonitorProc = unsafe extern "system" fn(*mut c_void, *mut c_void, *mut Rect, isize) -> i32;

    #[repr(C)]
    struct MonitorInfo {
        size: u32,
        monitor: Rect,
        work: Rect,
        flags: u32,
    }

    /// 让进程声明 DPI 感知；老系统逐级回退。
    ///
    /// 默认是**系统级感知**：所有屏共用主屏密度，跨屏时 Windows 只做位图拉伸，
    /// 窗口尺寸在换屏瞬间一动不动——实测下来唯一「完全不抽、不甩」的做法。
    /// 代价是副屏（缩放比主屏低时）字会发虚。
    ///
    /// 设 `AVT_PER_MONITOR_DPI=1` 启动可切回 Per-Monitor V2（每块屏各自清晰渲染），
    /// 但那样换屏时 winit 会按逻辑尺寸重算窗口大小，混合缩放下必然抖动，属实验选项。
    pub fn enable_awareness() {
        let per_monitor = std::env::var_os("AVT_PER_MONITOR_DPI").is_some();
        unsafe {
            let ctx = if per_monitor {
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2
            } else {
                DPI_AWARENESS_CONTEXT_SYSTEM_AWARE
            };
            let a = SetProcessDpiAwarenessContext(ctx);
            // PROCESS_DPI_AWARE：2=每屏 1=系统
            let b = if a == 0 {
                SetProcessDpiAwareness(if per_monitor { 2 } else { 1 })
            } else {
                0
            };
            let c = if a == 0 && b != 0 {
                SetProcessDPIAware()
            } else {
                0
            };
            if std::env::var_os("AVT_DPI_DEBUG").is_some() {
                let mut aware = -1i32;
                let hr = GetProcessDpiAwareness(GetCurrentProcess(), &mut aware);
                eprintln!(
                    "DPI 感知：模式={} 设置 pmlv2={a} shcore={b} legacy={c}；当前级别={aware}（hr={hr}，0=不感知 1=系统 2=每屏）主屏 dpi={} 系统 dpi={}",
                    if per_monitor {
                        "每屏（清晰，跨屏会重排）"
                    } else {
                        "系统级（跨屏不动，副屏略虚）"
                    },
                    dpi_of_primary(),
                    GetDpiForSystem()
                );
            }
        }
    }

    /// 主显示器当前生效的 DPI（96 = 100%，144 = 150%）。
    fn dpi_of_primary() -> i32 {
        unsafe {
            let hdc = GetDC(std::ptr::null_mut());
            if hdc.is_null() {
                return 96;
            }
            let d = GetDeviceCaps(hdc, LOGPIXELSX);
            ReleaseDC(std::ptr::null_mut(), hdc);
            if d > 0 { d } else { 96 }
        }
    }

    /// 系统（主显示器）缩放倍数，1.0 = 100%。
    pub fn system_scale() -> f32 {
        let dpi = dpi_of_primary();
        (dpi as f32 / 96.0).clamp(0.5, 4.0)
    }

    /// 某块窗口所在显示器的缩放倍数（Per-Monitor 感知下才准）。
    ///
    /// # Safety
    /// `monitor` 必须是 `EnumDisplayMonitors` / `MonitorFromWindow` 返回的合法 HMONITOR。
    #[allow(dead_code)]
    pub unsafe fn scale_of_monitor(monitor: *mut c_void) -> f32 {
        unsafe {
            let (mut x, mut y) = (0u32, 0u32);
            if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y) != 0 || x == 0 {
                return system_scale();
            }
            (x as f32 / 96.0).clamp(0.5, 4.0)
        }
    }

    /// 窗口所在显示器的缩放；hwnd 为空时退回主屏。
    ///
    /// # Safety
    /// `hwnd` 必须是本进程的合法窗口句柄，或空指针。
    #[allow(dead_code)]
    pub unsafe fn scale_of_window(hwnd: *mut c_void) -> f32 {
        unsafe {
            if hwnd.is_null() {
                return system_scale();
            }
            let d = GetDpiForWindow(hwnd);
            if d == 0 {
                system_scale()
            } else {
                (d as f32 / 96.0).clamp(0.5, 4.0)
            }
        }
    }

    /// 枚举所有显示器的 (工作区宽, 工作区高, 缩放倍数)，排查多屏问题用。
    #[allow(dead_code)]
    pub fn list_monitors() -> Vec<(i32, i32, f32)> {
        unsafe extern "system" fn cb(
            monitor: *mut c_void,
            _hdc: *mut c_void,
            _clip: *mut Rect,
            data: isize,
        ) -> i32 {
            let out = unsafe { &mut *(data as *mut Vec<(i32, i32, f32)>) };
            let mut info = MonitorInfo {
                size: std::mem::size_of::<MonitorInfo>() as u32,
                monitor: Rect::default(),
                work: Rect::default(),
                flags: 0,
            };
            unsafe {
                if GetMonitorInfoW(monitor, &mut info) != 0 {
                    let (mut x, mut y) = (0u32, 0u32);
                    let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y);
                    let scale = if x == 0 { 1.0 } else { x as f32 / 96.0 };
                    out.push((
                        info.work.right - info.work.left,
                        info.work.bottom - info.work.top,
                        scale,
                    ));
                }
            }
            1
        }
        let mut out: Vec<(i32, i32, f32)> = Vec::new();
        unsafe {
            EnumDisplayMonitors(
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                cb,
                &mut out as *mut _ as isize,
            );
        }
        out
    }

    /// 用 Win32 把主窗口改成指定的**物理**像素尺寸，并把窗口挪回工作区内。
    /// eframe 的 `ViewportCommand::InnerSize` 在高缩放下会按系统密度再换算一次，
    /// 实测请求 1134 点只得到 1512 像素（应为 2268），所以这里绕开它自己来。
    /// 只改尺寸不改位置的话，窗口放大后会有一半跑到屏幕外面，右侧控件就点不到了。
    pub fn resize_main_window(w_px: i32, h_px: i32) -> bool {
        let Some(hwnd) = main_window() else {
            return false;
        };
        let (work, w, h) = clamp_to_work_area(hwnd, w_px, h_px);
        if let Some(work) = work {
            let mut cur = Rect::default();
            unsafe { GetWindowRect(hwnd, &mut cur) };
            let x = cur.left.clamp(work.left, (work.right - w).max(work.left));
            let y = cur.top.clamp(work.top, (work.bottom - h).max(work.top));
            return unsafe {
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    x,
                    y,
                    w,
                    h,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                ) != 0
            };
        }
        unsafe {
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                0,
                0,
                w,
                h,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            ) != 0
        }
    }

    /// 设计尺寸（逻辑像素）：界面缩放 100% 时一屏放得下的版面。
    /// 缩放后的目标窗口 = 设计尺寸 × 目标密度，再由工作区 92% 兜底。
    pub const DESIGN_SIZE: [f32; 2] = [1100.0, 820.0];

    /// 主屏工作区（物理像素），取不到时返回 None。
    fn work_area() -> Option<(f32, f32)> {
        unsafe {
            let mut r = Rect::default();
            let ok =
                SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut r as *mut Rect as *mut c_void, 0);
            if ok == 0 || r.right <= r.left || r.bottom <= r.top {
                return None;
            }
            Some(((r.right - r.left) as f32, (r.bottom - r.top) as f32))
        }
    }

    /// 建窗口时请求的逻辑尺寸。
    ///
    /// eframe 会把这个值乘「系统缩放 s」变成物理像素；随后界面缩放 z 生效，
    /// 密度变成 s×z，于是最终逻辑宽度 ≈ 设计尺寸。所以这里要请求 `设计 × z`，
    /// 再用 `工作区物理 92% ÷ s` 兜底，避免高缩放屏上窗口比屏幕还大。
    pub fn initial_inner_size(ui_zoom: f32) -> [f32; 2] {
        let z = ui_zoom.clamp(0.7, 2.0);
        let s = system_scale().max(0.5);
        let (pw, ph) = work_area().unwrap_or((1920.0, 1080.0));
        // 下限用 min_inner_size（720×520）与设计尺寸的较小者，避免把窗口算出负数/过小
        let w = (DESIGN_SIZE[0] * z).min(pw * 0.92 / s).max(720.0);
        let h = (DESIGN_SIZE[1] * z).min(ph * 0.92 / s).max(520.0);
        [w, h]
    }

    /// 缩放变化后把窗口改回「设计尺寸 × 当前密度」，并按窗口所在显示器的工作区兜底。
    /// `ppp` 直接取 egui 的 `pixels_per_point()`（= 系统缩放 × 界面缩放），多屏时也准。
    pub fn resize_to_design(ppp: f32) -> bool {
        let ppp = ppp.clamp(0.5, 8.0);
        let w = (DESIGN_SIZE[0] * ppp).round() as i32;
        let h = (DESIGN_SIZE[1] * ppp).round() as i32;
        resize_main_window(w, h)
    }

    /// 兜底用：窗口尺寸保持用户拖出来的大小，只有「比工作区还大」或「跑到屏幕外」才动它。
    ///
    /// 返回 (原宽, 原高, 新宽, 新高)；没动过返回 None。
    pub fn clamp_window_to_work_area() -> Option<[i32; 4]> {
        let hwnd = main_window()?;
        let mut cur = Rect::default();
        if unsafe { GetWindowRect(hwnd, &mut cur) } == 0 {
            return None;
        }
        let (w, h) = (cur.right - cur.left, cur.bottom - cur.top);
        let (work, cw, ch) = clamp_to_work_area(hwnd, w, h);
        let Some(work) = work else {
            return None; // 取不到工作区就当它没问题，别乱动
        };
        let outside = cur.left < work.left
            || cur.top < work.top
            || cur.right > work.right
            || cur.bottom > work.bottom;
        if cw == w && ch == h && !outside {
            return None;
        }
        resize_main_window(cw, ch);
        Some([w, h, cw, ch])
    }

    /// 只改窗口物理尺寸、不动位置（跨屏保持大小用）。
    /// 和 `resize_main_window` 的区别：这里不夹取、不移动，调用方自己决定尺寸。
    pub fn set_window_size_px(w_px: i32, h_px: i32) -> bool {
        let Some(hwnd) = main_window() else {
            return false;
        };
        unsafe {
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                0,
                0,
                w_px.max(1),
                h_px.max(1),
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            ) != 0
        }
    }

    /// 当前主窗口的物理矩形 `[x, y, w, h]`（屏幕坐标），排查跨屏问题时用。
    pub fn window_rect_px() -> Option<[i32; 4]> {
        let hwnd = main_window()?;
        let mut cur = Rect::default();
        if unsafe { GetWindowRect(hwnd, &mut cur) } == 0 {
            return None;
        }
        Some([
            cur.left,
            cur.top,
            cur.right - cur.left,
            cur.bottom - cur.top,
        ])
    }

    /// 窗口是否完整地待在某一块显示器里。
    ///
    /// 窗口横跨两块缩放不同的屏时，Windows 会在 100%/200% 之间反复判定 DPI，
    /// 这时候任何「跨屏保持尺寸」的纠正都会跟着来回改，窗口就在两档尺寸之间抽搐。
    /// 所以调用方只在返回 true 时才动手。
    pub fn window_on_single_monitor() -> bool {
        let Some(hwnd) = main_window() else {
            return true;
        };
        let mut r = Rect::default();
        if unsafe { GetWindowRect(hwnd, &mut r) } == 0 {
            return true;
        }
        let pt = Point {
            x: (r.left + r.right) / 2,
            y: (r.top + r.bottom) / 2,
        };
        let monitor = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) };
        if monitor.is_null() {
            return true;
        }
        let mut info = MonitorInfo {
            size: std::mem::size_of::<MonitorInfo>() as u32,
            monitor: Rect::default(),
            work: Rect::default(),
            flags: 0,
        };
        if unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
            return true;
        }
        r.left >= info.monitor.left
            && r.top >= info.monitor.top
            && r.right <= info.monitor.right
            && r.bottom <= info.monitor.bottom
    }

    /// 当前鼠标左键是否按着。拖动窗口时按住标题栏，用它判断「还在拖，先别动尺寸」。
    pub fn mouse_left_down() -> bool {
        const VK_LBUTTON: i32 = 0x01;
        unsafe { GetAsyncKeyState(VK_LBUTTON) < 0 }
    }

    /// 请求尺寸夹到窗口所在显示器的工作区内（留 4% 边），并保证不小于最小窗口。
    fn clamp_to_work_area(hwnd: *mut c_void, w: i32, h: i32) -> (Option<Rect>, i32, i32) {
        let Some(work) = monitor_work_rect(hwnd) else {
            return (None, w.max(720), h.max(520));
        };
        let max_w = ((work.right - work.left) as f32 * 0.96) as i32;
        let max_h = ((work.bottom - work.top) as f32 * 0.96) as i32;
        (Some(work), w.min(max_w).max(720), h.min(max_h).max(520))
    }

    /// 窗口所在显示器的工作区（物理像素）。
    fn monitor_work_rect(hwnd: *mut c_void) -> Option<Rect> {
        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        if monitor.is_null() {
            return None;
        }
        let mut info = MonitorInfo {
            size: std::mem::size_of::<MonitorInfo>() as u32,
            monitor: Rect::default(),
            work: Rect::default(),
            flags: 0,
        };
        if unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
            return None;
        }
        Some(info.work)
    }

    /// 本进程最大的可见窗口 = eframe 的主窗口。
    fn main_window() -> Option<*mut c_void> {
        unsafe extern "system" fn cb(hwnd: *mut c_void, data: isize) -> i32 {
            let out = unsafe { &mut *(data as *mut (*mut c_void, i32)) };
            let mut pid = 0u32;
            unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
            if pid != unsafe { GetCurrentProcessId() } || unsafe { IsWindowVisible(hwnd) } == 0 {
                return 1;
            }
            let mut r = Rect::default();
            if unsafe { GetWindowRect(hwnd, &mut r) } == 0 {
                return 1;
            }
            let area = (r.right - r.left) * (r.bottom - r.top);
            if area > out.1 {
                out.0 = hwnd;
                out.1 = area;
            }
            1
        }
        let mut best: (*mut c_void, i32) = (std::ptr::null_mut(), 0);
        unsafe { EnumWindows(cb, &mut best as *mut _ as isize) };
        (!best.0.is_null()).then_some(best.0)
    }
}

#[cfg(windows)]
pub use imp::{
    DESIGN_SIZE, clamp_window_to_work_area, enable_awareness, initial_inner_size, list_monitors,
    mouse_left_down, resize_main_window, resize_to_design, scale_of_monitor, scale_of_window,
    set_window_size_px, system_scale, window_on_single_monitor, window_rect_px,
};

#[cfg(not(windows))]
/// 非 Windows 不做跨屏拦尺寸，永远当「单屏」处理。
pub fn window_on_single_monitor() -> bool {
    true
}

#[cfg(not(windows))]
/// 设计尺寸（逻辑像素），各平台一致。
pub const DESIGN_SIZE: [f32; 2] = [1100.0, 820.0];

#[cfg(not(windows))]
pub fn resize_main_window(_w: i32, _h: i32) -> bool {
    false
}

#[cfg(not(windows))]
pub fn resize_to_design(_ppp: f32) -> bool {
    false
}

#[cfg(not(windows))]
pub fn clamp_window_to_work_area() -> Option<[i32; 4]> {
    None
}

#[cfg(not(windows))]
pub fn window_rect_px() -> Option<[i32; 4]> {
    None
}

#[cfg(not(windows))]
pub fn set_window_size_px(_w: i32, _h: i32) -> bool {
    false
}

#[cfg(not(windows))]
/// 非 Windows 没有跨屏 DPI 弹跳这回事，也不用判断拖动。
pub fn mouse_left_down() -> bool {
    false
}

#[cfg(not(windows))]
pub fn enable_awareness() {}

#[cfg(not(windows))]
pub fn system_scale() -> f32 {
    1.0
}

/// 非 Windows 平台没有 Win32 工作区可查：请求设计尺寸 × 界面缩放（移动端由系统铺满）。
#[cfg(not(windows))]
pub fn initial_inner_size(ui_zoom: f32) -> [f32; 2] {
    let z = ui_zoom.clamp(0.7, 2.0);
    [DESIGN_SIZE[0] * z, DESIGN_SIZE[1] * z]
}

#[cfg(test)]
mod tests {
    #[test]
    fn initial_size_tracks_design_and_zoom() {
        for zoom in [0.7_f32, 1.0, 1.5, 2.0] {
            let [w, h] = super::initial_inner_size(zoom);
            // 请求值 = 设计 × 缩放（屏幕太小被兜底时只会更小，但不会小过最小窗口）
            assert!(
                w >= 720.0 && w <= 1100.0 * zoom + 1.0,
                "宽 {w} 越界（zoom {zoom}）"
            );
            assert!(
                h >= 520.0 && h <= 820.0 * zoom + 1.0,
                "高 {h} 越界（zoom {zoom}）"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn system_scale_is_sane() {
        let s = super::system_scale();
        assert!((0.5..=4.0).contains(&s), "系统缩放 {s} 不合理");
    }
}
