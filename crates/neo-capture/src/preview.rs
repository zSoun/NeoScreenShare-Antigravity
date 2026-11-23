use crate::sources::{CaptureSource, SourceKind};
use anyhow::Result;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use image::codecs::jpeg::JpegEncoder;
use image::{imageops::FilterType, RgbImage};
use std::mem::size_of;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
    ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, SRCCOPY,
};
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};

const PW_RENDERFULLCONTENT: u32 = 0x0000_0002;

/// Captura uma miniatura JPEG leve (largura máxima `max_width`) sob demanda para o seletor de fontes.
/// Não é usada no caminho quente da transmissão.
pub fn capture_preview_jpeg(source: &CaptureSource, max_width: u32, quality: u8) -> Result<String> {
    let src_w = source.width.clamp(1, 7680) as i32;
    let src_h = source.height.clamp(1, 4320) as i32;

    let bgra = match source.kind {
        SourceKind::Screen => capture_screen_rect_bgra(
            source.rect.left,
            source.rect.top,
            src_w,
            src_h,
        )?,
        SourceKind::Window => capture_window_bgra(source.handle, src_w, src_h)?,
    };

    // Converte BGRA -> RGB e redimensiona para miniatura leve
    let mut rgb = Vec::with_capacity((src_w * src_h * 3) as usize);
    for px in bgra.chunks_exact(4) {
        rgb.push(px[2]);
        rgb.push(px[1]);
        rgb.push(px[0]);
    }

    let img = RgbImage::from_raw(src_w as u32, src_h as u32, rgb)
        .ok_or_else(|| anyhow::anyhow!("dimensão inválida ao montar miniatura"))?;

    let thumb = if img.width() > max_width {
        let new_h = ((img.height() as f64) * (max_width as f64 / img.width() as f64))
            .round()
            .max(1.0) as u32;
        image::imageops::resize(&img, max_width, new_h, FilterType::Triangle)
    } else {
        img
    };

    let mut jpeg = Vec::with_capacity(16 * 1024);
    let mut enc = JpegEncoder::new_with_quality(&mut jpeg, quality.clamp(30, 85));
    enc.encode_image(&thumb)?;

    Ok(format!("data:image/jpeg;base64,{}", BASE64.encode(&jpeg)))
}

fn capture_screen_rect_bgra(x: i32, y: i32, w: i32, h: i32) -> Result<Vec<u8>> {
    unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            anyhow::bail!("GetDC(NULL) falhou");
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        let bmp = CreateCompatibleBitmap(screen_dc, w, h);
        let old = SelectObject(mem_dc, bmp.into());

        let blit_ok = BitBlt(mem_dc, 0, 0, w, h, Some(screen_dc), x, y, SRCCOPY).is_ok();
        let bytes = if blit_ok {
            read_dib_bgra(mem_dc, bmp, w, h)
        } else {
            Err(anyhow::anyhow!("BitBlt falhou"))
        };

        SelectObject(mem_dc, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem_dc);
        ReleaseDC(None, screen_dc);
        bytes
    }
}

fn capture_window_bgra(hwnd_raw: isize, w: i32, h: i32) -> Result<Vec<u8>> {
    unsafe {
        let hwnd = HWND(hwnd_raw as *mut _);
        let win_dc = GetDC(Some(hwnd));
        if win_dc.is_invalid() {
            anyhow::bail!("GetDC(hwnd) falhou");
        }
        let mem_dc = CreateCompatibleDC(Some(win_dc));
        let bmp = CreateCompatibleBitmap(win_dc, w, h);
        let old = SelectObject(mem_dc, bmp.into());

        let ok = PrintWindow(hwnd, mem_dc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool()
            || PrintWindow(hwnd, mem_dc, PRINT_WINDOW_FLAGS(0)).as_bool();

        let bytes = if ok {
            read_dib_bgra(mem_dc, bmp, w, h)
        } else {
            Err(anyhow::anyhow!("PrintWindow falhou"))
        };

        SelectObject(mem_dc, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem_dc);
        ReleaseDC(Some(hwnd), win_dc);
        bytes
    }
}

unsafe fn read_dib_bgra(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    hbmp: windows::Win32::Graphics::Gdi::HBITMAP,
    w: i32,
    h: i32,
) -> Result<Vec<u8>> {
    let mut bmi = BITMAPINFO::default();
    bmi.bmiHeader = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: w,
        biHeight: -h, // top-down
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        ..Default::default()
    };

    let mut pixels = vec![0u8; (w * h * 4) as usize];
    let lines = GetDIBits(
        hdc,
        hbmp,
        0,
        h as u32,
        Some(pixels.as_mut_ptr() as *mut _),
        &mut bmi,
        DIB_RGB_COLORS,
    );
    if lines == 0 {
        anyhow::bail!("GetDIBits retornou 0 linhas");
    }
    Ok(pixels)
}
