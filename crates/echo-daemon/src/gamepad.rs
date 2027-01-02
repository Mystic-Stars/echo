//! 手柄输入采集（使用 Windows 自带的 XInput 1.4）。
//!
//! - 无手柄连接时不开启高频定时器（仅在 5 秒 tick 或 `WM_DEVICECHANGE` 时探测）；
//! - 检测到手柄连接后开启 50 Hz（20 ms）定时器，所有手柄断开后立即关闭定时器；
//! - 只做边沿检测、扳机迟滞与摇杆死区滤波，只累加次数与行程（毫米），不保存按键顺序。

use echo_core::daytime::TimeZone;
use echo_core::model::GamepadButton;
use windows_sys::Win32::Foundation::{ERROR_SUCCESS, HWND};
use windows_sys::Win32::UI::Input::XboxController::*;
use windows_sys::Win32::UI::WindowsAndMessaging::{KillTimer, SetTimer};

use crate::app::TIMER_GAMEPAD;
use crate::recorder::Recorder;
use crate::win::now_unix;

const MAX_SLOTS: usize = XUSER_MAX_COUNT as usize;
const GAMEPAD_POLL_MS: u32 = 20;
const BUTTON_MAP: [(u16, GamepadButton); 14] = [
    (XINPUT_GAMEPAD_A, GamepadButton::South),
    (XINPUT_GAMEPAD_B, GamepadButton::East),
    (XINPUT_GAMEPAD_X, GamepadButton::West),
    (XINPUT_GAMEPAD_Y, GamepadButton::North),
    (XINPUT_GAMEPAD_LEFT_SHOULDER, GamepadButton::LeftShoulder),
    (XINPUT_GAMEPAD_RIGHT_SHOULDER, GamepadButton::RightShoulder),
    (XINPUT_GAMEPAD_BACK, GamepadButton::Back),
    (XINPUT_GAMEPAD_START, GamepadButton::Start),
    (XINPUT_GAMEPAD_LEFT_THUMB, GamepadButton::LeftThumb),
    (XINPUT_GAMEPAD_RIGHT_THUMB, GamepadButton::RightThumb),
    (XINPUT_GAMEPAD_DPAD_UP, GamepadButton::DpadUp),
    (XINPUT_GAMEPAD_DPAD_DOWN, GamepadButton::DpadDown),
    (XINPUT_GAMEPAD_DPAD_LEFT, GamepadButton::DpadLeft),
    (XINPUT_GAMEPAD_DPAD_RIGHT, GamepadButton::DpadRight),
];

/// 扳机迟滞阈值（0–255）：按下 ≥ 96 计一次，回落 ≤ 48 才允许下次触发。
const TRIGGER_PRESS: u8 = 96;
const TRIGGER_RELEASE: u8 = 48;

/// XInput 标准摇杆死区。
const LEFT_DEADZONE: f64 = XINPUT_GAMEPAD_LEFT_THUMB_DEADZONE as f64;
const RIGHT_DEADZONE: f64 = XINPUT_GAMEPAD_RIGHT_THUMB_DEADZONE as f64;
const STICK_MAX: f64 = 32767.0;
/// 忽略死区边缘的微小抖动（归一化半径比例）。
const STICK_JITTER: f64 = 0.015;
/// 标准手柄摇杆中心推到边缘的拇指行程约 12 毫米。
const THUMBSTICK_RADIUS_MM: f64 = 12.0;

fn read_state(slot: u32) -> Option<XINPUT_STATE> {
    let mut state = XINPUT_STATE::default();
    // SAFETY: slot 是 0..XUSER_MAX_COUNT，state 在调用期间是有效的输出缓冲区。
    let result = unsafe { XInputGetState(slot, &mut state) };
    (result == ERROR_SUCCESS).then_some(state)
}

#[derive(Debug, Default, PartialEq)]
struct SampleDelta {
    pressed: [Option<GamepadButton>; GamepadButton::COUNT],
    pressed_len: usize,
    lstick_mm: f64,
    rstick_mm: f64,
    active: bool,
}

impl SampleDelta {
    fn push(&mut self, button: GamepadButton) {
        if self.pressed_len < self.pressed.len() {
            self.pressed[self.pressed_len] = Some(button);
            self.pressed_len += 1;
            self.active = true;
        }
    }

    fn buttons(&self) -> impl Iterator<Item = GamepadButton> + '_ {
        self.pressed[..self.pressed_len].iter().flatten().copied()
    }
}

#[derive(Default)]
struct SlotState {
    initialized: bool,
    last_packet: u32,
    buttons_down: u16,
    lt_down: bool,
    rt_down: bool,
    lstick: (f64, f64),
    rstick: (f64, f64),
}

impl SlotState {
    fn clear(&mut self) {
        *self = Self::default();
    }

    fn process(&mut self, packet: u32, gp: XINPUT_GAMEPAD) -> SampleDelta {
        if self.initialized && packet == self.last_packet {
            return SampleDelta::default();
        }
        let lpos = normalize_stick(gp.sThumbLX, gp.sThumbLY, LEFT_DEADZONE);
        let rpos = normalize_stick(gp.sThumbRX, gp.sThumbRY, RIGHT_DEADZONE);

        if !self.initialized {
            // 首次采样（刚连接或刚恢复记录）只同步基线状态，不把按住的键误计为新按下。
            self.initialized = true;
            self.last_packet = packet;
            self.buttons_down = gp.wButtons;
            self.lt_down = gp.bLeftTrigger >= TRIGGER_PRESS;
            self.rt_down = gp.bRightTrigger >= TRIGGER_PRESS;
            self.lstick = lpos;
            self.rstick = rpos;
            return SampleDelta::default();
        }
        self.last_packet = packet;

        let mut delta = SampleDelta::default();
        let rising = gp.wButtons & !self.buttons_down;
        self.buttons_down = gp.wButtons;
        if rising != 0 {
            for &(mask, btn) in &BUTTON_MAP {
                if rising & mask != 0 {
                    delta.push(btn);
                }
            }
        }

        if !self.lt_down && gp.bLeftTrigger >= TRIGGER_PRESS {
            self.lt_down = true;
            delta.push(GamepadButton::LeftTrigger);
        } else if self.lt_down && gp.bLeftTrigger <= TRIGGER_RELEASE {
            self.lt_down = false;
        }

        if !self.rt_down && gp.bRightTrigger >= TRIGGER_PRESS {
            self.rt_down = true;
            delta.push(GamepadButton::RightTrigger);
        } else if self.rt_down && gp.bRightTrigger <= TRIGGER_RELEASE {
            self.rt_down = false;
        }

        let dl = (lpos.0 - self.lstick.0).hypot(lpos.1 - self.lstick.1);
        if dl >= STICK_JITTER {
            delta.lstick_mm = dl * THUMBSTICK_RADIUS_MM;
            delta.active = true;
            self.lstick = lpos;
        } else if lpos == (0.0, 0.0) {
            self.lstick = (0.0, 0.0);
        }

        let dr = (rpos.0 - self.rstick.0).hypot(rpos.1 - self.rstick.1);
        if dr >= STICK_JITTER {
            delta.rstick_mm = dr * THUMBSTICK_RADIUS_MM;
            delta.active = true;
            self.rstick = rpos;
        } else if rpos == (0.0, 0.0) {
            self.rstick = (0.0, 0.0);
        }

        delta
    }
}

fn normalize_stick(x: i16, y: i16, deadzone: f64) -> (f64, f64) {
    let fx = f64::from(x);
    let fy = f64::from(y);
    let mag = fx.hypot(fy);
    if mag <= deadzone || mag <= 0.0 {
        return (0.0, 0.0);
    }
    let norm = ((mag - deadzone) / (STICK_MAX - deadzone)).clamp(0.0, 1.0);
    (fx / mag * norm, fy / mag * norm)
}

#[derive(Default)]
pub struct GamepadTracker {
    slots: [SlotState; MAX_SLOTS],
    polling: bool,
    last_input_ts: i64,
}

impl GamepadTracker {
    pub fn last_input_ts(&self) -> i64 {
        self.last_input_ts
    }

    /// 设备变更和 5 秒 tick 才探测空槽，20 ms 定时器只读已连接手柄。
    pub fn poll(
        &mut self,
        hwnd: HWND,
        rec: &mut Recorder,
        tz: &dyn TimeZone,
        idle_secs: i64,
        discover: bool,
    ) {
        if !rec.is_recording() {
            self.stop(hwnd);
            self.reset();
            return;
        }
        let mut any_connected = false;
        let now = now_unix();
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if !slot.initialized && !discover {
                continue;
            }
            let Some(state) = read_state(i as u32) else {
                slot.clear();
                continue;
            };
            any_connected = true;
            let delta = slot.process(state.dwPacketNumber, state.Gamepad);
            if !delta.active {
                continue;
            }
            self.last_input_ts = now;
            rec.note_input(now, idle_secs);
            for button in delta.buttons() {
                rec.add_gamepad_button(button, now, tz);
            }
            if delta.lstick_mm > 0.0 || delta.rstick_mm > 0.0 {
                rec.add_gamepad_stick_mm(delta.lstick_mm, delta.rstick_mm, now);
            }
        }

        if any_connected && !self.polling && !hwnd.is_null() {
            // SAFETY: 只在 daemon 的窗口线程上安装定时器。
            self.polling = unsafe { SetTimer(hwnd, TIMER_GAMEPAD, GAMEPAD_POLL_MS, None) } != 0;
        } else if !any_connected {
            self.stop(hwnd);
        }
    }

    /// 停用采集（配置切到关闭）：停掉高频定时器并清空按键/摇杆基线，
    /// 但保留 `last_input_ts`，以免正在进行的活跃区间在落盘前被截断。
    pub fn disable(&mut self, hwnd: HWND) {
        self.stop(hwnd);
        for slot in &mut self.slots {
            slot.clear();
        }
    }

    /// 锁屏 / 睡眠 / 暂停时清空按键与摇杆基线，避免恢复后产生幽灵边沿。
    pub fn reset(&mut self) {
        self.last_input_ts = 0;
        for slot in &mut self.slots {
            slot.clear();
        }
    }

    /// 退出或全部手柄断开时关闭高频定时器。
    pub fn stop(&mut self, hwnd: HWND) {
        if self.polling {
            if !hwnd.is_null() {
                // SAFETY: hwnd 为 daemon 隐藏主窗口句柄。
                unsafe { KillTimer(hwnd, TIMER_GAMEPAD) };
            }
            self.polling = false;
        }
    }

    #[cfg(test)]
    pub(crate) fn seed_active_for_test(&mut self, ts: i64) {
        self.polling = true;
        self.last_input_ts = ts;
        self.slots[0].initialized = true;
        self.slots[0].buttons_down = XINPUT_GAMEPAD_A;
    }

    #[cfg(test)]
    pub(crate) fn is_polling(&self) -> bool {
        self.polling
    }

    #[cfg(test)]
    pub(crate) fn has_initialized_slot(&self) -> bool {
        self.slots.iter().any(|s| s.initialized)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_treats_held_buttons_as_a_new_baseline() {
        let mut slot = SlotState::default();
        slot.process(1, XINPUT_GAMEPAD::default());
        let held = XINPUT_GAMEPAD {
            wButtons: XINPUT_GAMEPAD_A,
            ..Default::default()
        };
        assert!(slot.process(2, held).active);
        slot.clear();
        assert!(!slot.process(3, held).active);
        slot.process(4, XINPUT_GAMEPAD::default());
        assert_eq!(
            slot.process(5, held).buttons().collect::<Vec<_>>(),
            [GamepadButton::South]
        );
    }

    #[test]
    fn slot_detects_rising_edges_trigger_hysteresis_and_deadzone() {
        let mut slot = SlotState::default();
        // 初始状态：A 已按住，不计为新按下
        let init = XINPUT_GAMEPAD {
            wButtons: XINPUT_GAMEPAD_A,
            bLeftTrigger: 120,
            ..Default::default()
        };
        assert!(!slot.process(1, init).active);

        // 相同 packet 直接跳过
        assert!(!slot.process(1, init).active);

        // 松开 A 和左扳机（跌破迟滞释放阈值），同时按下 B 和右扳机
        let next = XINPUT_GAMEPAD {
            wButtons: XINPUT_GAMEPAD_B,
            bLeftTrigger: 20,
            bRightTrigger: 140,
            sThumbLX: 3000, // 在死区内
            sThumbLY: -2000,
            ..Default::default()
        };
        let d = slot.process(2, next);
        assert!(d.active);
        let btns: Vec<_> = d.buttons().collect();
        assert_eq!(btns, vec![GamepadButton::East, GamepadButton::RightTrigger]);
        assert_eq!(d.lstick_mm, 0.0);

        // 扳机小幅回落仍在迟滞区间内（> 48），再拉起不重复计数
        let held = XINPUT_GAMEPAD {
            wButtons: XINPUT_GAMEPAD_B,
            bRightTrigger: 60,
            ..Default::default()
        };
        assert!(!slot.process(3, held).active);
        let repull_blocked = XINPUT_GAMEPAD {
            wButtons: XINPUT_GAMEPAD_B,
            bRightTrigger: 200,
            ..Default::default()
        };
        assert!(!slot.process(4, repull_blocked).active);

        // 推满左摇杆到右侧，行程应约等于 THUMBSTICK_RADIUS_MM
        let pushed = XINPUT_GAMEPAD {
            wButtons: XINPUT_GAMEPAD_B,
            bRightTrigger: 200,
            sThumbLX: i16::MAX,
            ..Default::default()
        };
        let d = slot.process(5, pushed);
        assert!(d.active);
        assert!((d.lstick_mm - THUMBSTICK_RADIUS_MM).abs() < 0.05);
    }
}
