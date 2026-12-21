//! 主屏幕截图：使用 GDI 抓取整个主屏幕，写成 CF_DIB 并设置到本机剪贴板。

use std::ffi::c_void;

use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
    ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, DIB_RGB_COLORS,
    HDC, HBITMAP, HGDIOBJ, ROP_CODE, SRCCOPY,
};
use windows::Win32::UI::HiDpi::{
    SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

use crate::clipboard::{self, ClipboardImage};

struct ScreenDc(HDC);
impl Drop for ScreenDc {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseDC(None, self.0);
        }
    }
}

struct MemDc(HDC);
impl Drop for MemDc {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteDC(self.0);
        }
    }
}

struct Bitmap(HBITMAP);
impl Drop for Bitmap {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(HGDIOBJ(self.0 .0));
        }
    }
}

struct DpiGuard {
    previous: DPI_AWARENESS_CONTEXT,
}
impl Drop for DpiGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = SetThreadDpiAwarenessContext(self.previous);
        }
    }
}

/// 抓取主屏幕并返回 CF_DIB 字节（32-bit BI_RGB，像素 alpha 置为不透明）。
pub fn capture_primary_screen() -> Result<ClipboardImage, String> {
    let previous = unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
    };
    let _dpi = DpiGuard { previous };

    let width = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    let height = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    if width <= 0 || height <= 0 {
        return Err(format!("无法读取主屏幕尺寸：{width}x{height}"));
    }

    let screen = unsafe { GetDC(None) };
    if screen.is_invalid() {
        return Err("获取屏幕 DC 失败".to_string());
    }
    let screen = ScreenDc(screen);

    let mem = unsafe { CreateCompatibleDC(Some(screen.0)) };
    if mem.is_invalid() {
        return Err("创建内存 DC 失败".to_string());
    }
    let mem = MemDc(mem);

    let bitmap = unsafe { CreateCompatibleBitmap(screen.0, width, height) };
    if bitmap.is_invalid() {
        return Err("创建屏幕位图失败".to_string());
    }
    let bitmap = Bitmap(bitmap);

    let old = unsafe { SelectObject(mem.0, HGDIOBJ(bitmap.0 .0)) };
    if old.0.is_null() {
        return Err("选择屏幕位图失败".to_string());
    }

    let copied = unsafe {
        BitBlt(
            mem.0,
            0,
            0,
            width,
            height,
            Some(screen.0),
            0,
            0,
            ROP_CODE(SRCCOPY.0 | CAPTUREBLT.0),
        )
    };
    // 必须在 GetDIBits/DeleteObject 前把位图从内存 DC 取消选择。
    unsafe {
        let _ = SelectObject(mem.0, old);
    }
    if let Err(err) = copied {
        return Err(format!("截取主屏幕失败：{err}"));
    }

    let pixel_bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| "屏幕图像尺寸溢出".to_string())?;
    let size_image = u32::try_from(pixel_bytes).map_err(|_| "屏幕图像过大".to_string())?;

    let mut bmi = BITMAPINFO::default();
    bmi.bmiHeader = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: width,
        biHeight: height,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        biSizeImage: size_image,
        biXPelsPerMeter: 0,
        biYPelsPerMeter: 0,
        biClrUsed: 0,
        biClrImportant: 0,
    };

    let mut pixels = vec![0u8; pixel_bytes];
    let lines = unsafe {
        GetDIBits(
            mem.0,
            bitmap.0,
            0,
            height as u32,
            Some(pixels.as_mut_ptr().cast::<c_void>()),
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };
    if lines == 0 {
        return Err("读取屏幕位图像素失败".to_string());
    }
    for pixel in pixels.chunks_exact_mut(4) {
        pixel[3] = 0xFF;
    }

    // CF_DIB 的 BITMAPINFOHEADER（40 字节）+ 底部朝上的 32-bit BI_RGB 像素。
    let mut dib = Vec::with_capacity(40 + pixel_bytes);
    dib.extend_from_slice(&40u32.to_le_bytes());
    dib.extend_from_slice(&width.to_le_bytes());
    dib.extend_from_slice(&height.to_le_bytes());
    dib.extend_from_slice(&1u16.to_le_bytes());
    dib.extend_from_slice(&32u16.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    dib.extend_from_slice(&size_image.to_le_bytes());
    dib.extend_from_slice(&0i32.to_le_bytes());
    dib.extend_from_slice(&0i32.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&pixels);

    Ok(ClipboardImage {
        format: clipboard::CF_DIB,
        bytes: dib,
    })
}

/// 截取主屏幕并设置到剪贴板，返回 `(宽, 高)`。
pub fn capture_to_clipboard() -> Result<(u32, u32), String> {
    let image = capture_primary_screen()?;
    let width = u32::from_le_bytes(image.bytes[4..8].try_into().unwrap());
    let height = u32::from_le_bytes(image.bytes[8..12].try_into().unwrap());
    clipboard::set_clipboard_image(&image)?;
    Ok((width, height))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_primary_screen_if_desktop_available() {
        match capture_primary_screen() {
            Ok(image) => {
                let width = u32::from_le_bytes(image.bytes[4..8].try_into().unwrap()) as usize;
                let height = u32::from_le_bytes(image.bytes[8..12].try_into().unwrap()) as usize;
                assert!(width > 0 && height > 0);
                assert_eq!(image.format, clipboard::CF_DIB);
                assert_eq!(image.bytes.len(), 40 + width * height * 4);
            }
            Err(err) => {
                // 无交互桌面（例如 CI 服务会话）时 GDI 截图不可用。
                eprintln!("跳过屏幕截图测试：{err}");
            }
        }
    }
}
