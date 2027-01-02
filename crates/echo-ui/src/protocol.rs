//! `echo://` 协议激活（Toast 按钮 → `Echo.exe "echo://..."`），解析见 `echo_core::ipc::uri::EchoUri`。
//!
//! - `snooze/<kind>?minutes=N`：管道发 `Request::Snooze` 给 daemon，然后直接退出，不显示窗口；
//! - `open/<page>`：没有实例在运行时正常启动并跳到该页；已有实例时用 `WM_COPYDATA` 把页面名转发给
//!   它的主窗口（`dwData` = [`COPYDATA_MAGIC`]，内容是 ≤ 64 字节的 ASCII 页面名），再激活它；
//! - 无法识别的参数忽略，照常打开主窗口。
//!
//! 接收端只认约定的 `dwData` 和长度、字符集合法的页面名，其余 `WM_COPYDATA` 一律交给默认处理。

use std::ffi::c_void;
use std::ptr::null;
use std::time::Duration;

use echo_core::ipc::uri::EchoUri;
use slint::ComponentHandle;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowW, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_COPYDATA, WM_NCDESTROY,
};

use crate::window::{MAIN_CLASS_NAME, wide};
use crate::{AppWindow, Page, Router};

/// `COPYDATASTRUCT.dwData`："ECOP"
pub const COPYDATA_MAGIC: usize = 0x4543_4F50;
const MAX_PAGE_LEN: usize = 64;
const SUBCLASS_ID: usize = 0x4543_5052; // "ECPR"

/// 与 Win32 `COPYDATASTRUCT` 布局一致（windows-sys 里它在没开启的 DataExchange feature 下）。
#[repr(C)]
struct CopyData {
    dw_data: usize,
    cb_data: u32,
    lp_data: *mut c_void,
}

/// 启动参数里的 `echo://` URI（第一个能解析的）。
pub fn from_args() -> Option<EchoUri> {
    std::env::args().skip(1).find_map(|a| EchoUri::parse(&a))
}

/// 页面名是否合法：小写字母、数字、`/ _ -`，长度 1–64。
pub fn valid_page(page: &str) -> bool {
    !page.is_empty()
        && page.len() <= MAX_PAGE_LEN
        && page
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"/_-".contains(&b))
}

/// 页面名 → 主窗口的页面（`report/*` 由 `navigate` 交给报告页选周期），未知的回到主页。
pub fn page_for(page: &str) -> Page {
    match page.split('/').next().unwrap_or_default() {
        "screen" => Page::Screen,
        "keyboard" => Page::Keyboard,
        "gamepad" => Page::Gamepad,
        "notifications" => Page::Notifications,
        "settings" => Page::Settings,
        "achievements" => Page::Achievements,
        "report" => Page::Report,
        _ => Page::Home,
    }
}

/// 在主窗口里跳到 `page`。
pub fn navigate(ui: &AppWindow, page: &str) {
    let target = page_for(page);
    if target == Page::Report {
        // report/weekly | report/monthly | report/yearly → 最近一期
        let kind = match page.split('/').nth(1) {
            Some("monthly" | "month") => 1,
            Some("yearly" | "year" | "annual") => 2,
            _ => 0,
        };
        crate::pages::report::open(ui, kind, Page::Home);
        return;
    }
    if target == Page::Gamepad && !ui.global::<Router>().get_show_gamepad() {
        ui.global::<Router>().invoke_go(Page::Home);
        return;
    }
    ui.global::<Router>().invoke_go(target);
}

/// 已有实例在运行时，把页面名转发给它。成功返回 true。
pub fn forward_open(page: &str) -> bool {
    if !valid_page(page) {
        return false;
    }
    let class = wide(MAIN_CLASS_NAME);
    for _ in 0..20 {
        // SAFETY: class 以 0 结尾
        let h = unsafe { FindWindowW(class.as_ptr(), null()) };
        if !h.is_null() {
            let mut bytes = page.as_bytes().to_vec();
            let cds = CopyData {
                dw_data: COPYDATA_MAGIC,
                cb_data: bytes.len() as u32,
                lp_data: bytes.as_mut_ptr().cast(),
            };
            let mut result = 0usize;
            // SAFETY: cds 和 bytes 在调用期间有效；系统负责跨进程拷贝
            let ok = unsafe {
                SendMessageTimeoutW(
                    h,
                    WM_COPYDATA,
                    0,
                    (&raw const cds) as LPARAM,
                    SMTO_ABORTIFHUNG,
                    2000,
                    &mut result,
                )
            };
            return ok != 0 && result != 0;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// 主窗口创建后挂上 `WM_COPYDATA` 接收（窗口在事件循环启动后才创建，所以轮询等它出现）。
pub fn install_receiver(ui: &AppWindow) {
    let weak = ui.as_weak();
    let timer = slint::Timer::default();
    let tries = std::cell::Cell::new(0);
    let t = std::rc::Rc::new(timer);
    let t2 = t.clone();
    t.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(50),
        move || {
            tries.set(tries.get() + 1);
            if let Some(h) = crate::window::hwnd() {
                RECEIVER.with(|r| *r.borrow_mut() = Some(weak.clone()));
                // SAFETY: 本线程的窗口；与 window.rs 的子类化 id 不同，可以共存
                unsafe { SetWindowSubclass(h, Some(subclass_proc), SUBCLASS_ID, 0) };
                t2.stop();
            } else if tries.get() > 200 {
                echo_core::log_warn!("没有等到主窗口，echo:// 转发不可用");
                t2.stop();
            }
        },
    );
    // 定时器随闭包一起保留到停止为止
    std::mem::forget(t);
}

thread_local! {
    static RECEIVER: std::cell::RefCell<Option<slint::Weak<AppWindow>>> =
        const { std::cell::RefCell::new(None) };
}

/// 从 `WM_COPYDATA` 里取出合法的页面名。
fn read_page(cds: &CopyData) -> Option<String> {
    if cds.dw_data != COPYDATA_MAGIC
        || cds.lp_data.is_null()
        || cds.cb_data == 0
        || cds.cb_data as usize > MAX_PAGE_LEN
    {
        return None;
    }
    // SAFETY: 系统保证 lp_data 指向 cb_data 字节，在本次消息处理期间有效
    let bytes =
        unsafe { std::slice::from_raw_parts(cds.lp_data.cast::<u8>(), cds.cb_data as usize) };
    let page = std::str::from_utf8(bytes).ok()?;
    valid_page(page).then(|| page.to_string())
}

unsafe extern "system" fn subclass_proc(
    h: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    // SAFETY: 窗口过程；WM_COPYDATA 的 lparam 是 COPYDATASTRUCT*
    unsafe {
        if msg == WM_COPYDATA && lparam != 0 {
            let cds = &*(lparam as *const CopyData);
            if cds.dw_data == COPYDATA_MAGIC {
                let Some(page) = read_page(cds) else { return 0 };
                if let Some(weak) = RECEIVER.with(|r| r.borrow().clone()) {
                    // 不在窗口过程里重入 Slint
                    slint::Timer::single_shot(Duration::ZERO, move || {
                        if let Some(ui) = weak.upgrade() {
                            navigate(&ui, &page);
                        }
                    });
                }
                return 1;
            }
        }
        if msg == WM_NCDESTROY {
            RemoveWindowSubclass(h, Some(subclass_proc), SUBCLASS_ID);
        }
        DefSubclassProc(h, msg, wparam, lparam)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_names() {
        assert!(valid_page("home"));
        assert!(valid_page("report/weekly"));
        assert!(!valid_page(""));
        assert!(!valid_page("Home"));
        assert!(!valid_page("a b"));
        assert!(!valid_page(&"a".repeat(65)));
        assert_eq!(page_for("report/weekly"), Page::Report);
        assert_eq!(page_for("gamepad"), Page::Gamepad);
        assert_eq!(page_for("nope"), Page::Home);
        assert_eq!(page_for("settings"), Page::Settings);
    }

    #[test]
    fn copydata_validation() {
        let mut ok = b"screen".to_vec();
        let mut cds = CopyData {
            dw_data: COPYDATA_MAGIC,
            cb_data: ok.len() as u32,
            lp_data: ok.as_mut_ptr().cast(),
        };
        assert_eq!(read_page(&cds).as_deref(), Some("screen"));
        cds.dw_data = 1;
        assert_eq!(read_page(&cds), None);
        let mut bad = b"../x y".to_vec();
        let cds = CopyData {
            dw_data: COPYDATA_MAGIC,
            cb_data: bad.len() as u32,
            lp_data: bad.as_mut_ptr().cast(),
        };
        assert_eq!(read_page(&cds), None);
    }
}
