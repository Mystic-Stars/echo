//! 免打扰检测：`SHQueryUserNotificationState`。
//!
//! - `QUNS_BUSY` / `QUNS_RUNNING_D3D_FULL_SCREEN` / `QUNS_APP`：前台全屏（视频、游戏、全屏商店应用）；
//! - `QUNS_PRESENTATION_MODE`：演示模式；
//! - `QUNS_QUIET_TIME`：系统的「安静时间」（新用户首次登录后的一小时），按专注处理。
//!
//! 系统「专注助手 / 勿扰」没有公开 API 能可靠读取（只有未公开的 WNF 状态），所以这里不读。
//! 不过我们的提醒都是 Toast，专注 / 勿扰开着时 Windows 本身就不会弹横幅，而是直接收进通知中心，
//! 等于系统替我们遵从了它；代价是那条提醒不会被推迟到专注结束后再弹。

use echo_core::reminder::DndInput;
use windows_sys::Win32::UI::Shell::{
    QUNS_APP, QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_QUIET_TIME, QUNS_RUNNING_D3D_FULL_SCREEN,
    SHQueryUserNotificationState,
};

/// 查询失败返回 `None`（调用方决定按不打扰还是按可打扰处理）。
pub fn query() -> Option<DndInput> {
    let mut state = 0;
    let hr = unsafe { SHQueryUserNotificationState(&mut state) };
    if hr < 0 {
        return None;
    }
    Some(DndInput {
        fullscreen: matches!(state, QUNS_BUSY | QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_APP),
        presentation: state == QUNS_PRESENTATION_MODE,
        focus_assist: state == QUNS_QUIET_TIME,
    })
}
