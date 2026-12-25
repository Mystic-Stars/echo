//! 可见统计页共用的刷新策略。只观察系统最后输入时间是否变化，不接收输入事件。
//! 计时和落盘仍由后台独立完成。页面离开时停表，最小化时不读管道或数据库。

use std::time::{Duration, Instant};

use slint::ComponentHandle;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows_sys::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindowVisible};

use crate::app::AppCtx;
use crate::{AppWindow, Page, Router};

fn visible() -> bool {
    crate::window::hwnd().is_some_and(|hwnd| {
        // SAFETY: 只读窗口状态，句柄失效时返回 0。
        unsafe { IsWindowVisible(hwnd) != 0 && IsIconic(hwnd) == 0 }
    })
}

fn last_input() -> Option<u32> {
    let mut info = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: info 是已填写结构大小的有效输出缓冲区。
    (unsafe { GetLastInputInfo(&mut info) } != 0).then_some(info.dwTime)
}

struct Schedule {
    input: Option<u32>,
    last: Instant,
    hidden: bool,
}

impl Schedule {
    fn due(&mut self, now: Instant, visible: bool, input: Option<u32>) -> bool {
        if !visible {
            self.hidden = true;
            return false;
        }
        // 即使没有新输入也按秒更新时长，并补上后台稍晚收到的最后一次输入。
        if !self.hidden
            && input == self.input
            && now.duration_since(self.last) < Duration::from_secs(1)
        {
            return false;
        }
        self.hidden = false;
        self.input = input;
        self.last = now;
        true
    }
}

/// 只有当前这一页的定时器运行。首次进入由页面自行加载，定时请求不排队。
pub(super) fn subscribe(ui: &AppWindow, ctx: &AppCtx, page: Page, refresh: fn()) {
    let timer = slint::Timer::default();
    let ui = ui.as_weak();
    ctx.on_page_shown(move |current| {
        timer.stop();
        if current != page {
            return;
        }
        let ui = ui.clone();
        let inputs = matches!(page, Page::Home | Page::Keyboard);
        let interval = Duration::from_millis(if inputs { 250 } else { 1000 });
        let mut schedule = Schedule {
            input: inputs.then(last_input).flatten(),
            last: Instant::now(),
            hidden: false,
        };
        timer.start(slint::TimerMode::Repeated, interval, move || {
            let shown = visible()
                && ui
                    .upgrade()
                    .is_some_and(|u| u.global::<Router>().get_current() == page);
            let input = (inputs && shown).then(last_input).flatten();
            if schedule.due(Instant::now(), shown, input) {
                refresh();
            }
        });
    });
}

/// 单条缓存与工作线程的只读连接同寿命。只在已固定的快照内读取版本，
/// 缓存中永远不放增量，后台落盘后版本变化会让旧值自动失效。
pub(super) struct Stored<T> {
    version: i64,
    range: echo_core::model::TimeRange,
    pub(super) value: T,
}

impl<T: Clone> Stored<T> {
    pub(super) fn read(
        slot: &mut Option<Self>,
        db: &echo_core::Db,
        range: echo_core::model::TimeRange,
        query: impl FnOnce() -> echo_core::db::Result<T>,
    ) -> echo_core::db::Result<T> {
        if db.conn().is_autocommit() {
            *slot = None;
            return query();
        }
        let version = db
            .conn()
            .query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))?;
        if let Some(prev) = slot
            && prev.version == version
            && prev.range == range
        {
            return Ok(prev.value.clone());
        }
        let value = query()?;
        *slot = Some(Self {
            version,
            range,
            value: value.clone(),
        });
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_is_coalesced_and_restore_catches_up() {
        let start = Instant::now();
        let mut s = Schedule {
            input: Some(1),
            last: start,
            hidden: false,
        };
        let at = |ms| start + Duration::from_millis(ms);
        assert!(!s.due(at(250), true, Some(1)));
        assert!(s.due(at(500), true, Some(20)));
        assert!(!s.due(at(750), true, Some(20)));
        assert!(s.due(at(1500), true, Some(20)));
        assert!(!s.due(at(1750), false, None));
        assert!(s.due(at(2000), true, Some(20)));
        assert!(!s.due(at(5000), false, None));
    }
}
