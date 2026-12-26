//! 主题：把设置里的强调色 / 浅深色，以及系统的「应用深色模式」「动画效果」同步到 Slint 的 `Theme` 全局。
//!
//! 颜色本身只定义在 `ui/theme.slint`，这里只传「第几个预设」「是不是深色」。

use echo_core::config::{AccentPreset, Appearance, ThemeMode, parse_hex_color};
use slint::{Color, ComponentHandle};
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW,
};

use crate::window::{self, wide};
use crate::{AppWindow, Theme};

/// 系统「应用」是否使用深色模式（注册表 `AppsUseLightTheme == 0`）。读不到时按浅色。
pub fn system_prefers_dark() -> bool {
    let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let name = wide("AppsUseLightTheme");
    let mut value: u32 = 1;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: 输出缓冲区为 4 字节 DWORD，大小已告知
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&raw mut value).cast(),
            &mut size,
        )
    };
    status == 0 && value == 0
}

/// 系统关闭了「动画效果」（设置 → 辅助功能 → 视觉效果）时返回 true。
pub fn system_reduce_motion() -> bool {
    let mut enabled: i32 = 1;
    // SAFETY: SPI_GETCLIENTAREAANIMATION 写入一个 BOOL
    let ok = unsafe {
        SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, (&raw mut enabled).cast(), 0)
    };
    ok != 0 && enabled == 0
}

pub fn resolve_dark(mode: ThemeMode) -> bool {
    match mode {
        ThemeMode::Light => false,
        ThemeMode::Dark => true,
        ThemeMode::System => system_prefers_dark(),
    }
}

/// 按 WCAG 对比度比较白字（`#FFFFFF`）与深字（`#191817`），选择对比度更高的一侧。
pub fn needs_dark_text((r, g, b): (u8, u8, u8)) -> bool {
    let channel = |c: u8| -> f64 {
        let v = f64::from(c) / 255.0;
        if v <= 0.03928 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    let luma = 0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b);
    let contrast_white = 1.05 / (luma + 0.05);
    // `#191817` 的相对亮度约 0.008568
    let contrast_dark = (luma + 0.05) / (0.008_568 + 0.05);
    contrast_dark > contrast_white
}

/// 打开 Windows 原生拾色器对话框（`comdlg32.dll::ChooseColorW`），返回选中的 RGB。
pub fn pick_color_dialog(initial: (u8, u8, u8)) -> Option<(u8, u8, u8)> {
    #[repr(C)]
    struct ChooseColorW {
        l_struct_size: u32,
        hwnd_owner: isize,
        h_instance: isize,
        rgb_result: u32,
        lp_cust_colors: *mut u32,
        flags: u32,
        l_cust_data: isize,
        lpfn_hook: isize,
        lp_template_name: *const u16,
    }
    #[link(name = "comdlg32")]
    unsafe extern "system" {
        fn ChooseColorW(lpcc: *mut ChooseColorW) -> i32;
    }
    const CC_RGBINIT: u32 = 0x0000_0001;
    const CC_FULLOPEN: u32 = 0x0000_0002;
    let mut cust = [0x00FF_FFFFu32; 16];
    let init_bgr =
        u32::from(initial.0) | (u32::from(initial.1) << 8) | (u32::from(initial.2) << 16);
    let mut cc = ChooseColorW {
        l_struct_size: size_of::<ChooseColorW>() as u32,
        hwnd_owner: 0,
        h_instance: 0,
        rgb_result: init_bgr,
        lp_cust_colors: cust.as_mut_ptr(),
        flags: CC_RGBINIT | CC_FULLOPEN,
        l_cust_data: 0,
        lpfn_hook: 0,
        lp_template_name: std::ptr::null(),
    };
    // SAFETY: 结构体按 Win32 CHOOSECOLORW 布局填充，cust 在调用期间有效。
    let ok = unsafe { ChooseColorW(&raw mut cc) };
    if ok == 0 {
        return None;
    }
    let r = (cc.rgb_result & 0xFF) as u8;
    let g = ((cc.rgb_result >> 8) & 0xFF) as u8;
    let b = ((cc.rgb_result >> 16) & 0xFF) as u8;
    Some((r, g, b))
}

/// 将外观配置中的强调色（预设或自定义）、字体家族与文字大小同步到任意窗口的 `Theme` 全局。
pub fn apply_appearance(theme: &Theme<'_>, appearance: &Appearance) {
    let preset = appearance.accent.index() as i32;
    if theme.get_accent_preset() != preset {
        theme.set_accent_preset(preset);
    }
    if let Some(rgb) = appearance
        .custom_accent
        .as_deref()
        .and_then(parse_hex_color)
    {
        let color = Color::from_rgb_u8(rgb.0, rgb.1, rgb.2);
        let dark_text = needs_dark_text(rgb);
        if !theme.get_use_custom_accent() {
            theme.set_use_custom_accent(true);
        }
        if theme.get_custom_accent_color() != color {
            theme.set_custom_accent_color(color);
        }
        if theme.get_custom_accent_dark_text() != dark_text {
            theme.set_custom_accent_dark_text(dark_text);
        }
    } else if theme.get_use_custom_accent() {
        theme.set_use_custom_accent(false);
    }

    let family = crate::fonts::resolve_family(appearance.font_family.as_deref());
    if theme.get_font_family().as_str() != family {
        theme.set_font_family(family.into());
    }
    let scale = appearance.font_size.scale();
    if (theme.get_font_scale() - scale).abs() > 1e-4 {
        theme.set_font_scale(scale);
    }
}

/// 应用外观设置（启动时、设置页修改时调用；仅对发生变化的属性写入，避免不必要的整树重排）。
pub fn apply(ui: &AppWindow, appearance: &Appearance) {
    let theme = ui.global::<Theme>();
    apply_appearance(&theme, appearance);

    let dark = resolve_dark(appearance.theme);
    if theme.get_dark() != dark {
        theme.set_dark(dark);
        window::set_dark_frame(dark);
    }
    let reduce = system_reduce_motion();
    if theme.get_system_reduce_motion() != reduce {
        theme.set_system_reduce_motion(reduce);
    }
}

/// 设置页里的序号 ↔ 配置值。顺序与 `SettingsData` 的分段控件一致：浅色 / 深色 / 跟随系统。
pub fn theme_mode_index(mode: ThemeMode) -> i32 {
    match mode {
        ThemeMode::Light => 0,
        ThemeMode::Dark => 1,
        ThemeMode::System => 2,
    }
}

pub fn theme_mode_from_index(i: i32) -> ThemeMode {
    match i {
        0 => ThemeMode::Light,
        1 => ThemeMode::Dark,
        _ => ThemeMode::System,
    }
}

pub fn accent_from_index(i: i32) -> AccentPreset {
    usize::try_from(i)
        .ok()
        .and_then(|i| AccentPreset::ALL.get(i).copied())
        .unwrap_or_default()
}

/// 应用在数据可视化色板里的颜色序号，与 Slint 里 `Theme.data-color(app-id)` 的算法一致。
/// 同一个应用在所有图表里颜色相同。
#[allow(dead_code, reason = "图表页面接入后使用")]
pub fn data_color_index(app_id: i64) -> usize {
    app_id.rem_euclid(8) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_roundtrip() {
        for m in ThemeMode::ALL {
            assert_eq!(theme_mode_from_index(theme_mode_index(m)), m);
        }
        for a in AccentPreset::ALL {
            assert_eq!(accent_from_index(a.index() as i32), a);
        }
        assert_eq!(accent_from_index(-1), AccentPreset::default());
        assert_eq!(accent_from_index(99), AccentPreset::default());
    }

    #[test]
    fn data_colors_are_stable() {
        assert_eq!(data_color_index(0), 0);
        assert_eq!(data_color_index(9), 1);
        assert_eq!(data_color_index(-1), 7);
    }

    #[test]
    fn system_queries_do_not_panic() {
        let _ = system_prefers_dark();
        let _ = system_reduce_motion();
    }
}
