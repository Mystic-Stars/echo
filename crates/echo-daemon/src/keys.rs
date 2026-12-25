//! 按键的纯逻辑：虚拟键码规范化、256 位按下状态、白名单快捷键。
//!
//! 隐私红线：这里只判断「是否是一次新的按下」和「是否命中白名单组合」，不保存任何顺序。

use echo_core::shortcuts::{MOD_ALT, MOD_CTRL, MOD_SHIFT, MOD_WIN};
const VK_SHIFT: u16 = 0x10;
const VK_CONTROL: u16 = 0x11;
const VK_MENU: u16 = 0x12;
const VK_LWIN: u8 = 0x5B;
const VK_RWIN: u8 = 0x5C;
const VK_LSHIFT: u8 = 0xA0;
const VK_RSHIFT: u8 = 0xA1;
const VK_LCONTROL: u8 = 0xA2;
const VK_RCONTROL: u8 = 0xA3;
const VK_LMENU: u8 = 0xA4;
const VK_RMENU: u8 = 0xA5;

const RI_KEY_E0: u16 = 2;
const RI_KEY_E1: u16 = 4;
/// 右 Shift 的扫描码
const SCAN_RSHIFT: u16 = 0x36;

/// 把 Raw Input 的 VKey 规范化：区分左右 Shift / Ctrl / Alt，丢掉 NumLock 关闭时的「假 Shift」等无效键。
pub fn normalize_vk(vkey: u16, make: u16, flags: u16) -> Option<u8> {
    if vkey == 0 || vkey >= 0xFF {
        return None;
    }
    let e0 = flags & RI_KEY_E0 != 0;
    Some(match vkey {
        VK_SHIFT if e0 => return None,
        VK_SHIFT if make == SCAN_RSHIFT => VK_RSHIFT,
        VK_SHIFT => VK_LSHIFT,
        VK_CONTROL if flags & RI_KEY_E1 != 0 => return None,
        VK_CONTROL if e0 => VK_RCONTROL,
        VK_CONTROL => VK_LCONTROL,
        VK_MENU if e0 => VK_RMENU,
        VK_MENU => VK_LMENU,
        v => v as u8,
    })
}

pub fn is_modifier(vk: u8) -> bool {
    matches!(
        vk,
        VK_LSHIFT | VK_RSHIFT | VK_LCONTROL | VK_RCONTROL | VK_LMENU | VK_RMENU | VK_LWIN | VK_RWIN
    )
}

/// 256 位按下状态。
#[derive(Debug, Clone, Default)]
pub struct KeyState {
    down: [u64; 4],
}

impl KeyState {
    /// 记录按下；返回 `true` 表示这是「从未按下 → 按下」（长按重复返回 `false`）。
    pub fn press(&mut self, vk: u8) -> bool {
        let (i, bit) = (vk as usize / 64, 1u64 << (vk % 64));
        let new = self.down[i] & bit == 0;
        self.down[i] |= bit;
        new
    }

    pub fn release(&mut self, vk: u8) {
        self.down[vk as usize / 64] &= !(1u64 << (vk % 64));
    }

    pub fn is_down(&self, vk: u8) -> bool {
        self.down[vk as usize / 64] & (1u64 << (vk % 64)) != 0
    }

    pub fn clear(&mut self) {
        self.down = [0; 4];
    }

    pub fn any_down(&self) -> bool {
        self.down.iter().any(|&w| w != 0)
    }

    pub fn modifiers(&self) -> u8 {
        let mut m = 0;
        if self.is_down(VK_LCONTROL) || self.is_down(VK_RCONTROL) {
            m |= MOD_CTRL;
        }
        if self.is_down(VK_LSHIFT) || self.is_down(VK_RSHIFT) {
            m |= MOD_SHIFT;
        }
        if self.is_down(VK_LMENU) || self.is_down(VK_RMENU) {
            m |= MOD_ALT;
        }
        if self.is_down(VK_LWIN) || self.is_down(VK_RWIN) {
            m |= MOD_WIN;
        }
        m
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeat_is_not_a_new_press() {
        let mut k = KeyState::default();
        assert!(k.press(b'A'));
        assert!(!k.press(b'A'));
        assert!(!k.press(b'A'));
        k.release(b'A');
        assert!(k.press(b'A'));
        assert!(k.press(0xFE));
        assert!(k.any_down());
        k.clear();
        assert!(!k.any_down());
    }

    #[test]
    fn normalizes_left_right_modifiers() {
        assert_eq!(normalize_vk(0x10, 0x2A, 0), Some(VK_LSHIFT));
        assert_eq!(normalize_vk(0x10, 0x36, 0), Some(VK_RSHIFT));
        assert_eq!(normalize_vk(0x10, 0x2A, RI_KEY_E0), None);
        assert_eq!(normalize_vk(0x11, 0x1D, 0), Some(VK_LCONTROL));
        assert_eq!(normalize_vk(0x11, 0x1D, RI_KEY_E0), Some(VK_RCONTROL));
        assert_eq!(normalize_vk(0x11, 0x1D, RI_KEY_E1), None);
        assert_eq!(normalize_vk(0x12, 0x38, RI_KEY_E0), Some(VK_RMENU));
        assert_eq!(normalize_vk(0x41, 0x1E, 0), Some(0x41));
        assert_eq!(normalize_vk(0xFF, 0, 0), None);
        assert_eq!(normalize_vk(0, 0, 0), None);
    }

    #[test]
    fn both_sides_contribute_until_the_last_release() {
        let mut k = KeyState::default();
        for key in [VK_LWIN, VK_RWIN, VK_RMENU, VK_LCONTROL, VK_RSHIFT] {
            k.press(key);
        }
        k.release(VK_RWIN);
        assert_eq!(k.modifiers(), MOD_WIN | MOD_ALT | MOD_CTRL | MOD_SHIFT);
        k.release(VK_LWIN);
        assert_eq!(k.modifiers(), MOD_ALT | MOD_CTRL | MOD_SHIFT);
    }
}
