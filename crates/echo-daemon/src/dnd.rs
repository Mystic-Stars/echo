//! 免打扰检测：`SHQueryUserNotificationState`。
//!
//! - `QUNS_BUSY` / `QUNS_RUNNING_D3D_FULL_SCREEN` / `QUNS_APP`：前台全屏（视频、游戏、全屏商店应用）；
//! - `QUNS_PRESENTATION_MODE`：演示模式；
//! - `QUNS_QUIET_TIME`：系统的「安静时间」（新用户首次登录后的一小时），按专注处理。
//!
//! 成就解锁时另外检查支持的 Windows 专注会话。旧系统仍由 Shell 处理 Toast 横幅，
//! 不读取未公开的勿扰状态。

use echo_core::reminder::DndInput;
use windows::Foundation::Metadata::ApiInformation;
use windows::UI::Shell::FocusSessionManager;
use windows::core::h;
use windows_sys::Win32::UI::Shell::{
    QUNS_APP, QUNS_BUSY, QUNS_NOT_PRESENT, QUNS_PRESENTATION_MODE, QUNS_QUIET_TIME,
    QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
};

/// 查询失败返回 `None`（调用方决定按不打扰还是按可打扰处理）。
pub fn query() -> Option<DndInput> {
    let mut state = 0;
    let hr = unsafe { SHQueryUserNotificationState(&mut state) };
    if hr < 0 || state == QUNS_NOT_PRESENT {
        return None;
    }
    Some(DndInput {
        fullscreen: matches!(state, QUNS_BUSY | QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_APP),
        presentation: state == QUNS_PRESENTATION_MODE,
        focus_assist: state == QUNS_QUIET_TIME,
    })
}

/// 里程碑卡片不经过系统 Toast，需在启动窗口前检查专注会话。
pub fn achievement_state(follow_focus: bool) -> Option<DndInput> {
    let mut state = query()?;
    if follow_focus
        && !state.focus_assist
        && ApiInformation::IsTypePresent(h!("Windows.UI.Shell.FocusSessionManager")).ok()?
        && FocusSessionManager::IsSupported().ok()?
    {
        state.focus_assist = FocusSessionManager::GetDefault()
            .ok()?
            .IsFocusActive()
            .ok()?;
    }
    Some(state)
}
