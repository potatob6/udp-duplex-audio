//! server 端剪贴板留档。
//!
//! 只被 server 二进制编译，不属于 client；收到的文字/图像会保存到
//! `%USERPROFILE%\Documents\udp-duplex-audio`，图像转换为 PNG。

use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use image::codecs::bmp::BmpDecoder;
use image::{DynamicImage, ExtendedColorType, ImageFormat};
use udp_duplex_audio::clipboard::ClipboardContent;
use udp_duplex_audio::log;
use windows::Win32::System::SystemInformation::GetLocalTime;

const MAX_PIXELS: u64 = 50_000_000;

pub fn save_clipboard_files(content: &ClipboardContent) -> Result<(), String> {
    if content.text.is_none() && content.image.is_none() {
        return Ok(());
    }

    let dir = store_dir()?;
    let stamp = timestamp();
    let mut saved = Vec::new();
    let mut errors = Vec::new();

    if let Some(text) = &content.text {
        let path = unique_path(&dir, &format!("text-{stamp}"), "txt");
        match fs::write(&path, text.as_bytes()) {
            Ok(()) => saved.push(path),
            Err(err) => errors.push(format!("保存文字 {} 失败：{err}", path.display())),
        }
    }

    if let Some(image) = &content.image {
        let path = unique_path(&dir, &format!("image-{stamp}"), "png");
        match save_png(&image.bytes, &path) {
            Ok(()) => saved.push(path),
            Err(err) => errors.push(format!("保存图像 {} 失败：{err}", path.display())),
        }
    }

    if !saved.is_empty() {
        let paths: Vec<String> = saved
            .iter()
            .map(|path| path.display().to_string())
            .collect();
        log!("剪贴板已保存：{}", paths.join("，"));
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("；"))
    }
}

fn store_dir() -> Result<PathBuf, String> {
    let base = std::env::var_os("USERPROFILE")
        .ok_or_else(|| "环境变量 USERPROFILE 不存在".to_string())?;
    let dir = PathBuf::from(base)
        .join("Documents")
        .join("udp-duplex-audio");
    fs::create_dir_all(&dir)
        .map_err(|e| format!("创建目录 {} 失败：{e}", dir.display()))?;
    Ok(dir)
}

fn timestamp() -> String {
    let st = unsafe { GetLocalTime() };
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}-{:03}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond, st.wMilliseconds
    )
}

fn unique_path(dir: &Path, stem: &str, extension: &str) -> PathBuf {
    let mut candidate = dir.join(format!("{stem}.{extension}"));
    let mut suffix = 1u32;
    while candidate.exists() {
        candidate = dir.join(format!("{stem}-{suffix}.{extension}"));
        suffix += 1;
    }
    candidate
}

fn save_png(dib: &[u8], path: &Path) -> Result<(), String> {
    let (width, height) = dib_dimensions(dib)?;
    let decoder = BmpDecoder::new_without_file_header(Cursor::new(dib))
        .map_err(|e| format!("解析 DIB 失败：{e}"))?;
    let image = DynamicImage::from_decoder(decoder)
        .map_err(|e| format!("解码 DIB 像素失败：{e}"))?;
    if image.width() != width || image.height() != height {
        return Err("DIB 尺寸与解码结果不一致".to_string());
    }
    let rgba = image.to_rgba8();
    image::save_buffer_with_format(
        path,
        rgba.as_raw(),
        image.width(),
        image.height(),
        ExtendedColorType::Rgba8,
        ImageFormat::Png,
    )
    .map_err(|e| format!("写入 PNG 失败：{e}"))
}

fn dib_dimensions(dib: &[u8]) -> Result<(u32, u32), String> {
    if dib.len() < 12 {
        return Err("DIB 头过短".to_string());
    }
    let header_size = u32::from_le_bytes([dib[0], dib[1], dib[2], dib[3]]) as usize;
    let (width, height) = if header_size == 12 {
        if dib.len() < 12 {
            return Err("DIB 核心头过短".to_string());
        }
        (
            u16::from_le_bytes([dib[4], dib[5]]) as i32,
            u16::from_le_bytes([dib[6], dib[7]]) as i32,
        )
    } else if header_size >= 40 {
        if dib.len() < 40 {
            return Err("DIB 信息头过短".to_string());
        }
        (
            i32::from_le_bytes([dib[4], dib[5], dib[6], dib[7]]),
            i32::from_le_bytes([dib[8], dib[9], dib[10], dib[11]]),
        )
    } else {
        return Err(format!("不支持的 DIB 头长度：{header_size}"));
    };

    if width <= 0 || height == 0 || height == i32::MIN {
        return Err(format!("DIB 尺寸无效：{width}x{height}"));
    }
    let width = width as u64;
    let height = height.unsigned_abs() as u64;
    let pixels = width
        .checked_mul(height)
        .ok_or_else(|| "DIB 像素数量溢出".to_string())?;
    if pixels > MAX_PIXELS {
        return Err(format!(
            "DIB 像素过多：{width}x{height}（上限 {MAX_PIXELS}）"
        ));
    }
    Ok((width as u32, height as u32))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dib_24(width: i32, height: i32, pixels: &[u8]) -> Vec<u8> {
        let stride = ((width as usize * 3 + 3) / 4) * 4;
        let image_size = stride * height as usize;
        let mut out = Vec::with_capacity(40 + image_size);
        out.extend_from_slice(&40u32.to_le_bytes());
        out.extend_from_slice(&width.to_le_bytes());
        out.extend_from_slice(&height.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&24u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(image_size as u32).to_le_bytes());
        out.extend_from_slice(&[0u8; 16]);
        out.extend_from_slice(pixels);
        out
    }

    #[test]
    fn decodes_and_saves_png() {
        // 2x2，24bpp，BGR 顺序，底行在前，每行 4 字节对齐。
        let pixels = [
            0, 0, 255, 0, 255, 0, 0, 0, // 底行：红、绿
            255, 0, 0, 255, 255, 255, 0, 0, // 顶行：蓝、白
        ];
        let dib = dib_24(2, 2, &pixels);
        let path = std::env::temp_dir().join(format!(
            "udp-duplex-audio-test-{}.png",
            std::process::id()
        ));
        save_png(&dib, &path).unwrap();
        let img = image::open(&path).unwrap().to_rgba8();
        let _ = fs::remove_file(&path);
        assert_eq!((img.width(), img.height()), (2, 2));
        assert_eq!(img.get_pixel(0, 0).0, [0, 0, 255, 255]);
        assert_eq!(img.get_pixel(1, 0).0, [255, 255, 255, 255]);
        assert_eq!(img.get_pixel(0, 1).0, [255, 0, 0, 255]);
        assert_eq!(img.get_pixel(1, 1).0, [0, 255, 0, 255]);
    }

    #[test]
    fn rejects_invalid_dimensions() {
        assert!(dib_dimensions(&[]).is_err());
        let mut dib = dib_24(1, 1, &[0, 0, 0, 0]);
        dib[4..8].copy_from_slice(&0i32.to_le_bytes());
        assert!(dib_dimensions(&dib).is_err());
    }
}
