//! 自绘标题栏（S1）：保留系统边框，子类化 HWND，把标题栏并进客户区。
//!
//! - 窗口由 winit 在事件循环启动后创建并立即显示，中间没有回调。所以在创建前装一个**线程级 CBT 钩子**，
//!   在 `HCBT_CREATEWND` 时按类名（`Echo.UI.Main`，由 winit 属性钩子设置）认出主窗口并 `SetWindowSubclass`，
//!   这样第一条 WM_NCCALCSIZE 就经过我们，不会闪出系统标题栏。
//! - WM_NCCALCSIZE：去掉标题栏高度（左右下三边照旧）；最大化时顶部补回缩放边框，避免内容溢出屏幕。
//! - WM_NCHITTEST：顶部缩放边、空白标题栏 = HTCAPTION（拖动 / 双击 / Aero Snap / 系统菜单）、
//!   最大化按钮 = HTMAXBUTTON（Win11 贴靠布局）。最大化按钮的悬停 / 按下由 WM_NC* 同步给 `Chrome`。
//! - 圆角：`DWMWA_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND`；阴影和贴靠都来自保留的系统边框。
//! - 启动位置：第一次 SWP_SHOWWINDOW 时改写 WINDOWPOS；最大化状态随后用 SetWindowPlacement 恢复。

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::ptr::null_mut;
use std::rc::Rc;
use std::time::Duration;

use slint::ComponentHandle;
use slint::winit_030::winit::dpi::PhysicalPosition;
use slint::winit_030::winit::platform::windows::WindowAttributesExtWindows;
use slint::winit_030::winit::window::WindowAttributes;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    DwmSetWindowAttribute,
};
use windows_sys::Win32::Graphics::Gdi::{
    MONITOR_DEFAULTTONEAREST, MonitorFromWindow, ScreenToClient,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows_sys::Win32::UI::Shell::{
    ABE_BOTTOM, ABE_LEFT, ABE_RIGHT, ABE_TOP, ABM_GETAUTOHIDEBAREX, APPBARDATA, DefSubclassProc,
    RemoveWindowSubclass, SHAppBarMessage, SetWindowSubclass,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::placement::{self, CAPTION_BUTTON_WIDTH, CAPTION_HEIGHT, Placement, Rect};
use crate::ui_state::WindowState;
use crate::{AppWindow, Chrome};

/// 主窗口的窗口类名（单实例激活时用它找窗口）。
pub const MAIN_CLASS_NAME: &str = "Echo.UI.Main";
const SUBCLASS_ID: usize = 0x4543_484F; // "ECHO"
/// 显示之后的收尾（恢复最大化、激活）。
const WM_APP_SHOWN: u32 = WM_APP + 1;

struct State {
    hwnd: Cell<HWND>,
    hook: Cell<HHOOK>,
    pending: Cell<Option<Placement>>,
    restore_max: Cell<Option<Rect>>,
    dark: Cell<bool>,
    maximized: Cell<bool>,
    active: Cell<bool>,
    max_hover: Cell<bool>,
    max_pressed: Cell<bool>,
    ui: RefCell<Option<slint::Weak<AppWindow>>>,
    on_setting_change: RefCell<Option<Rc<dyn Fn()>>>,
    on_shown: RefCell<Option<Rc<dyn Fn()>>>,
    on_device_change: RefCell<Option<Rc<dyn Fn()>>>,
}

thread_local! {
    static STATE: State = State {
        hwnd: Cell::new(null_mut()),
        hook: Cell::new(null_mut()),
        pending: Cell::new(None),
        restore_max: Cell::new(None),
        dark: Cell::new(false),
        maximized: Cell::new(false),
        active: Cell::new(true),
        max_hover: Cell::new(false),
        max_pressed: Cell::new(false),
        ui: RefCell::new(None),
        on_setting_change: RefCell::new(None),
        on_shown: RefCell::new(None),
        on_device_change: RefCell::new(None),
    };
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 主窗口句柄（窗口创建之后才有）。
pub fn hwnd() -> Option<HWND> {
    let h = STATE.with(|s| s.hwnd.get());
    (!h.is_null()).then_some(h)
}

/// 在创建 Slint 窗口之前调用：记下启动位置，装 CBT 钩子。
pub fn prepare(p: Placement) {
    STATE.with(|s| {
        s.pending.set(Some(p));
        // SAFETY: 线程级钩子，回调在本线程执行
        let hook =
            unsafe { SetWindowsHookExW(WH_CBT, Some(cbt_proc), null_mut(), GetCurrentThreadId()) };
        s.hook.set(hook);
    });
}

/// 交给 `BackendSelector::with_winit_window_attributes_hook`：只给第一个窗口设置类名和初始位置
/// （让 winit 在目标显示器上按正确的 DPI 创建窗口）。
pub fn attributes_hook(p: Placement) -> impl Fn(WindowAttributes) -> WindowAttributes + 'static {
    let first = Cell::new(true);
    move |attrs| {
        if !first.replace(false) {
            return attrs;
        }
        attrs
            .with_class_name(MAIN_CLASS_NAME)
            .with_position(PhysicalPosition::new(p.normal.x, p.normal.y))
    }
}

/// 窗口显示或从最小化恢复时调用。
pub fn on_shown(f: impl Fn() + 'static) {
    STATE.with(|s| *s.on_shown.borrow_mut() = Some(Rc::new(f)));
}

/// 系统设备热插拔（`WM_DEVICECHANGE`）时调用，用于手柄自动显隐。
pub fn on_device_change(f: impl Fn() + 'static) {
    STATE.with(|s| *s.on_device_change.borrow_mut() = Some(Rc::new(f)));
}

fn notify_shown() {
    if let Some(f) = STATE.with(|s| s.on_shown.borrow().clone()) {
        slint::Timer::single_shot(Duration::ZERO, move || f());
    }
}

/// 窗口对象创建后调用：连接标题栏按钮；`on_setting_change` 在系统主题 / 动画设置变化时调用。
pub fn attach(ui: &AppWindow, on_setting_change: impl Fn() + 'static) {
    STATE.with(|s| {
        *s.ui.borrow_mut() = Some(ui.as_weak());
        *s.on_setting_change.borrow_mut() = Some(Rc::new(on_setting_change));
    });
    let chrome = ui.global::<Chrome>();
    chrome.on_minimize(|| command(SC_MINIMIZE));
    chrome.on_toggle_maximize(|| {
        if let Some(h) = hwnd() {
            toggle_maximize(h);
        }
    });
    chrome.on_close(|| command(SC_CLOSE));

    // 兜底：万一钩子没认出窗口（例如类名被改），显示后再子类化，并让系统重算边框
    let weak = ui.as_weak();
    slint::Timer::single_shot(Duration::from_millis(300), move || {
        if hwnd().is_some() {
            return;
        }
        let Some(ui) = weak.upgrade() else { return };
        use slint::winit_030::WinitWindowAccessor;
        use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let found = ui
            .window()
            .with_winit_window(|w| match w.window_handle().ok()?.as_raw() {
                RawWindowHandle::Win32(h) => Some(h.hwnd.get() as HWND),
                _ => None,
            });
        if let Some(Some(h)) = found {
            echo_core::log_warn!("CBT 钩子没有认出主窗口，改为显示后子类化");
            // SAFETY: h 是本线程创建的有效窗口
            unsafe {
                subclass(h);
                on_created(h);
                SetWindowPos(
                    h,
                    null_mut(),
                    0,
                    0,
                    0,
                    0,
                    SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            unhook();
        }
    });
}

/// 当前位置，用于退出时写 ui-state.toml。
pub fn capture_state() -> Option<WindowState> {
    placement::capture(hwnd()?)
}

/// 深色主题下让 DWM 画深色窗口边框。
pub fn set_dark_frame(dark: bool) {
    STATE.with(|s| s.dark.set(dark));
    if let Some(h) = hwnd() {
        apply_dark(h, dark);
    }
}

fn command(sc: u32) {
    if let Some(h) = hwnd() {
        // SAFETY: 投递消息，窗口失效时调用失败无副作用
        unsafe { PostMessageW(h, WM_SYSCOMMAND, sc as WPARAM, 0) };
    }
}

fn toggle_maximize(h: HWND) {
    // SAFETY: 同上
    let zoomed = unsafe { IsZoomed(h) } != 0;
    command(if zoomed { SC_RESTORE } else { SC_MAXIMIZE });
}

fn unhook() {
    STATE.with(|s| {
        let hook = s.hook.replace(null_mut());
        if !hook.is_null() {
            // SAFETY: 钩子由本线程安装
            unsafe { UnhookWindowsHookEx(hook) };
        }
    });
}

/// 把当前的最大化 / 活动 / 悬停 / 按下状态推给 Slint。延迟到下一轮事件循环，避免在窗口过程里重入 Slint。
fn sync_chrome() {
    let Some(weak) = STATE.with(|s| s.ui.borrow().clone()) else {
        return;
    };
    slint::Timer::single_shot(Duration::ZERO, move || {
        let Some(ui) = weak.upgrade() else { return };
        let chrome = ui.global::<Chrome>();
        STATE.with(|s| {
            chrome.set_maximized(s.maximized.get());
            chrome.set_active(s.active.get());
            chrome.set_max_hover(s.max_hover.get());
            chrome.set_max_pressed(s.max_pressed.get());
        });
    });
}

fn set_flag(get: impl Fn(&State) -> &Cell<bool>, v: bool) {
    let changed = STATE.with(|s| get(s).replace(v) != v);
    if changed {
        sync_chrome();
    }
}

fn apply_dark(h: HWND, dark: bool) {
    let v: i32 = dark.into();
    // SAFETY: 传入 4 字节 BOOL；旧系统不支持时返回错误，忽略
    unsafe {
        DwmSetWindowAttribute(
            h,
            DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
            (&raw const v).cast::<c_void>(),
            4,
        );
    }
}

unsafe fn subclass(h: HWND) {
    STATE.with(|s| s.hwnd.set(h));
    // SAFETY: 本线程的窗口
    unsafe { SetWindowSubclass(h, Some(subclass_proc), SUBCLASS_ID, 0) };
}

/// WM_CREATE 之后：圆角、深色边框、图标（资源 1）。
unsafe fn on_created(h: HWND) {
    let round = DWMWCP_ROUND;
    // SAFETY: 参数大小与类型匹配；Win10 不支持圆角，调用失败无副作用
    unsafe {
        DwmSetWindowAttribute(
            h,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            (&raw const round).cast::<c_void>(),
            4,
        );
        apply_dark(h, STATE.with(|s| s.dark.get()));
        let dpi = GetDpiForWindow(h);
        let inst = GetModuleHandleW(std::ptr::null());
        let id = std::ptr::without_provenance::<u16>(1);
        for (which, cx, cy) in [
            (ICON_BIG, SM_CXICON, SM_CYICON),
            (ICON_SMALL, SM_CXSMICON, SM_CYSMICON),
        ] {
            let icon = LoadImageW(
                inst,
                id,
                IMAGE_ICON,
                GetSystemMetricsForDpi(cx, dpi),
                GetSystemMetricsForDpi(cy, dpi),
                LR_DEFAULTCOLOR,
            );
            if !icon.is_null() {
                SendMessageW(h, WM_SETICON, which as WPARAM, icon as LPARAM);
            }
        }
    }
}

unsafe extern "system" fn cbt_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: 按钩子约定转发
    let next = unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) };
    if i64::from(code) == i64::from(HCBT_CREATEWND) {
        let h = wparam as HWND;
        let mut buf = [0u16; 64];
        // SAFETY: 缓冲区长度正确
        let n = unsafe { GetClassNameW(h, buf.as_mut_ptr(), buf.len() as i32) };
        let name = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
        if name == MAIN_CLASS_NAME && hwnd().is_none() {
            // SAFETY: 窗口正在本线程创建
            unsafe { subclass(h) };
            unhook();
        }
    }
    next
}

/// 标题栏一行的命中测试（客户区坐标）。返回 HTCLIENT / HTMAXBUTTON / HTCAPTION。
pub fn caption_hit(x: i32, y: i32, client_width: i32, dpi: u32) -> u32 {
    if y >= placement::scale(CAPTION_HEIGHT, dpi) {
        return HTCLIENT;
    }
    let bw = placement::scale(CAPTION_BUTTON_WIDTH, dpi);
    let from_right = client_width - x;
    match from_right {
        d if d <= bw => HTCLIENT,        // 关闭：Slint 自己处理
        d if d <= 2 * bw => HTMAXBUTTON, // 最大化：系统处理（贴靠布局）
        d if d <= 3 * bw => HTCLIENT,    // 最小化
        _ => HTCAPTION,
    }
}

unsafe fn hit_test(h: HWND, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: 窗口过程内调用
    unsafe {
        let r = DefSubclassProc(h, WM_NCHITTEST, wparam, lparam);
        if r != HTCLIENT as LRESULT {
            return r;
        }
        let mut pt = POINT {
            x: i32::from(lparam as u16 as i16),
            y: i32::from((lparam >> 16) as u16 as i16),
        };
        ScreenToClient(h, &mut pt);
        let dpi = GetDpiForWindow(h);
        if IsZoomed(h) == 0 && pt.y < placement::frame(dpi).y {
            return HTTOP as LRESULT;
        }
        let mut rc: RECT = std::mem::zeroed();
        GetClientRect(h, &mut rc);
        caption_hit(pt.x, pt.y, rc.right, dpi) as LRESULT
    }
}

unsafe fn nc_calc_size(h: HWND, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: wparam 非 0 时 lparam 指向 NCCALCSIZE_PARAMS
    unsafe {
        let params = &mut *(lparam as *mut NCCALCSIZE_PARAMS);
        let top = params.rgrc[0].top;
        let r = DefSubclassProc(h, WM_NCCALCSIZE, wparam, lparam);
        if r != 0 {
            return r;
        }
        let rc = &mut params.rgrc[0];
        rc.top = top;
        if IsZoomed(h) != 0 {
            rc.top += placement::frame(GetDpiForWindow(h)).y;
            // 自动隐藏的任务栏：在它那一边留 2px，鼠标才能把它唤出来
            let mon = MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST);
            if let Some(m) = placement::monitor_info(mon) {
                let mut abd: APPBARDATA = std::mem::zeroed();
                abd.cbSize = size_of::<APPBARDATA>() as u32;
                abd.rc = m.monitor.to_win();
                for edge in [ABE_TOP, ABE_BOTTOM, ABE_LEFT, ABE_RIGHT] {
                    abd.uEdge = edge;
                    if SHAppBarMessage(ABM_GETAUTOHIDEBAREX, &mut abd) != 0 {
                        match edge {
                            ABE_TOP => rc.top += 2,
                            ABE_BOTTOM => rc.bottom -= 2,
                            ABE_LEFT => rc.left += 2,
                            _ => rc.right -= 2,
                        }
                    }
                }
            }
        }
        0
    }
}

unsafe extern "system" fn subclass_proc(
    h: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    // SAFETY: 窗口过程；各消息的 lparam 含义由系统保证
    unsafe {
        match msg {
            WM_KEYDOWN | WM_SYSKEYDOWN
                if crate::pages::keyboard::capture_shortcut(wparam as u8) =>
            {
                return 0;
            }
            WM_NCCALCSIZE if wparam != 0 => return nc_calc_size(h, wparam, lparam),
            WM_NCHITTEST => return hit_test(h, wparam, lparam),
            WM_NCMOUSEMOVE => {
                set_flag(|s| &s.max_hover, wparam == HTMAXBUTTON as usize);
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE | TME_NONCLIENT,
                    hwndTrack: h,
                    dwHoverTime: 0,
                };
                TrackMouseEvent(&mut tme);
            }
            WM_NCMOUSELEAVE => {
                set_flag(|s| &s.max_hover, false);
                set_flag(|s| &s.max_pressed, false);
            }
            WM_MOUSEMOVE => set_flag(|s| &s.max_hover, false),
            WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK if wparam == HTMAXBUTTON as usize => {
                set_flag(|s| &s.max_pressed, true);
                return 0;
            }
            WM_NCLBUTTONUP if wparam == HTMAXBUTTON as usize => {
                if STATE.with(|s| s.max_pressed.get()) {
                    set_flag(|s| &s.max_pressed, false);
                    toggle_maximize(h);
                }
                return 0;
            }
            WM_NCLBUTTONUP => set_flag(|s| &s.max_pressed, false),
            WM_NCACTIVATE => {
                set_flag(|s| &s.active, wparam != 0);
                // lparam = -1：不重画系统标题栏
                return DefSubclassProc(h, msg, wparam, -1);
            }
            WM_SIZE if wparam == SIZE_MAXIMIZED as usize || wparam == SIZE_RESTORED as usize => {
                set_flag(|s| &s.maximized, wparam == SIZE_MAXIMIZED as usize);
            }
            WM_GETMINMAXINFO => {
                let r = DefSubclassProc(h, msg, wparam, lparam);
                let mmi = &mut *(lparam as *mut MINMAXINFO);
                let (w, hh) = placement::min_outer_size(GetDpiForWindow(h));
                mmi.ptMinTrackSize = POINT { x: w, y: hh };
                return r;
            }
            WM_DPICHANGED => {
                let r = DefSubclassProc(h, msg, wparam, lparam);
                // winit 按标准标题栏算的新尺寸不对，改用系统建议的矩形（等比缩放）
                if IsZoomed(h) == 0 {
                    let rc = &*(lparam as *const RECT);
                    SetWindowPos(
                        h,
                        null_mut(),
                        rc.left,
                        rc.top,
                        rc.right - rc.left,
                        rc.bottom - rc.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                return r;
            }
            WM_WINDOWPOSCHANGING => {
                let wp = &mut *(lparam as *mut WINDOWPOS);
                if wp.flags & SWP_SHOWWINDOW != 0
                    && let Some(p) = STATE.with(|s| s.pending.take())
                {
                    let r = if p.maximized {
                        placement::maximized_rect(p.normal)
                    } else {
                        p.normal
                    };
                    wp.x = r.x;
                    wp.y = r.y;
                    wp.cx = r.w;
                    wp.cy = r.h;
                    wp.flags &= !(SWP_NOMOVE | SWP_NOSIZE);
                    STATE.with(|s| s.restore_max.set(p.maximized.then_some(p.normal)));
                    PostMessageW(h, WM_APP_SHOWN, 0, 0);
                }
            }
            WM_APP_SHOWN => {
                if let Some(normal) = STATE.with(|s| s.restore_max.take()) {
                    let mut wp: WINDOWPLACEMENT = std::mem::zeroed();
                    wp.length = size_of::<WINDOWPLACEMENT>() as u32;
                    GetWindowPlacement(h, &mut wp);
                    let (dx, dy) = placement::workspace_offset(normal);
                    wp.rcNormalPosition = normal.offset(-dx, -dy).to_win();
                    wp.showCmd = SW_SHOWMAXIMIZED as _;
                    wp.flags = 0;
                    SetWindowPlacement(h, &wp);
                }
                SetForegroundWindow(h);
                return 0;
            }
            WM_CREATE => {
                let r = DefSubclassProc(h, msg, wparam, lparam);
                on_created(h);
                return r;
            }
            // 别人把图标清空（Slint 没设置 icon 时）就忽略，保留资源里的图标
            WM_SETICON if lparam == 0 => return 0,
            WM_SHOWWINDOW if wparam != 0 => notify_shown(),
            WM_SYSCOMMAND if wparam & 0xfff0 == SC_RESTORE as usize && IsIconic(h) != 0 => {
                notify_shown()
            }
            WM_SETTINGCHANGE | WM_THEMECHANGED => {
                if let Some(f) = STATE.with(|s| s.on_setting_change.borrow().clone()) {
                    slint::Timer::single_shot(Duration::from_millis(50), move || f());
                }
            }
            WM_DEVICECHANGE => {
                if let Some(f) = STATE.with(|s| s.on_device_change.borrow().clone()) {
                    slint::Timer::single_shot(Duration::from_millis(120), move || f());
                }
            }
            WM_NCDESTROY => {
                RemoveWindowSubclass(h, Some(subclass_proc), SUBCLASS_ID);
                STATE.with(|s| s.hwnd.set(null_mut()));
            }
            _ => {}
        }
        DefSubclassProc(h, msg, wparam, lparam)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caption_regions() {
        let w = 1200;
        assert_eq!(caption_hit(10, 10, w, 96), HTCAPTION);
        assert_eq!(caption_hit(w - 10, 10, w, 96), HTCLIENT);
        assert_eq!(caption_hit(w - 60, 10, w, 96), HTMAXBUTTON);
        assert_eq!(caption_hit(w - 120, 10, w, 96), HTCLIENT);
        assert_eq!(caption_hit(w - 139, 10, w, 96), HTCAPTION);
        assert_eq!(caption_hit(10, 40, w, 96), HTCLIENT);
        // 150%：标题栏 60px，按钮 69px
        assert_eq!(caption_hit(10, 59, 1800, 144), HTCAPTION);
        assert_eq!(caption_hit(1800 - 100, 30, 1800, 144), HTMAXBUTTON);
    }

    #[test]
    fn wide_is_nul_terminated() {
        assert_eq!(wide("Echo"), vec![69, 99, 104, 111, 0]);
    }
}
