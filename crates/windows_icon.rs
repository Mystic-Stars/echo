//! Echo 与记录进程共享的本机应用图标读取。
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, GetDIBits, GetObjectW, HBITMAP, HDC,
};
use windows_sys::Win32::UI::Shell::SHDefExtractIconW;
use windows_sys::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO};

const ICON_SIZE: u32 = 32;
type Rgba = (u32, u32, Vec<u8>);
/// 提取 exe 的 32px 图标并返回 RGBA。
pub fn extract(path: &[u16]) -> Option<Rgba> {
    if path.last() != Some(&0) {
        return None;
    }
    let mut icon: HICON = std::ptr::null_mut();
    let size = ICON_SIZE | (ICON_SIZE << 16);
    let hr =
        unsafe { SHDefExtractIconW(path.as_ptr(), 0, 0, &mut icon, std::ptr::null_mut(), size) };
    if hr != 0 || icon.is_null() {
        return None;
    }
    let pixels = icon_to_rgba(icon);
    unsafe { DestroyIcon(icon) };
    pixels
}

fn icon_to_rgba(icon: HICON) -> Option<Rgba> {
    unsafe {
        let mut ii: ICONINFO = std::mem::zeroed();
        if GetIconInfo(icon, &mut ii) == 0 {
            return None;
        }
        let result = if ii.hbmColor.is_null() {
            None
        } else {
            let dc = CreateCompatibleDC(std::ptr::null_mut());
            let r = color_with_alpha(dc, ii.hbmColor, ii.hbmMask);
            DeleteDC(dc);
            r
        };
        if !ii.hbmColor.is_null() {
            DeleteObject(ii.hbmColor);
        }
        if !ii.hbmMask.is_null() {
            DeleteObject(ii.hbmMask);
        }
        result
    }
}

/// 读出 32 位 BGRA 像素（自上而下）。
unsafe fn read_bits(dc: HDC, bmp: HBITMAP, w: i32, h: i32) -> Option<Vec<u8>> {
    let mut bmi: BITMAPINFO = unsafe { std::mem::zeroed() };
    bmi.bmiHeader = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: w,
        biHeight: -h,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        ..unsafe { std::mem::zeroed() }
    };
    let mut px = vec![0u8; (w * h * 4) as usize];
    let lines = unsafe {
        GetDIBits(
            dc,
            bmp,
            0,
            h as u32,
            px.as_mut_ptr().cast(),
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };
    (lines == h).then_some(px)
}

unsafe fn color_with_alpha(dc: HDC, color: HBITMAP, mask: HBITMAP) -> Option<Rgba> {
    let mut bm: BITMAP = unsafe { std::mem::zeroed() };
    if unsafe {
        GetObjectW(
            color,
            size_of::<BITMAP>() as i32,
            (&mut bm as *mut BITMAP).cast(),
        )
    } == 0
    {
        return None;
    }
    let (w, h) = (bm.bmWidth, bm.bmHeight.abs());
    if !(1..=256).contains(&w) || !(1..=256).contains(&h) {
        return None;
    }
    let mut px = unsafe { read_bits(dc, color, w, h) }?;
    let has_alpha = px.chunks_exact(4).any(|p| p[3] != 0);
    if !has_alpha {
        // 老式图标：用 AND 掩码生成透明度（掩码为白 = 透明）
        let m = if mask.is_null() {
            None
        } else {
            unsafe { read_bits(dc, mask, w, h) }
        };
        for (i, p) in px.chunks_exact_mut(4).enumerate() {
            let transparent = m.as_ref().is_some_and(|m| m[i * 4] != 0);
            p[3] = if transparent { 0 } else { 255 };
        }
    }
    for p in px.chunks_exact_mut(4) {
        p.swap(0, 2); // BGRA → RGBA
    }
    Some((w as u32, h as u32, px))
}
