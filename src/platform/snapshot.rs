use super::desktop as d;
use windows::Win32::{Foundation::*, Graphics::Gdi::*, UI::WindowsAndMessaging::GetClientRect};

pub fn capture(window: isize, path: &std::path::Path) -> Result<(), String> {
    if d::pid(window) != std::process::id() {
        return Err("只允许截取本进程测试窗口".into());
    }
    unsafe {
        let mut r = RECT::default();
        GetClientRect(d::hwnd(window), &mut r).map_err(|e| e.to_string())?;
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        if w <= 0 || h <= 0 {
            return Err("窗口尺寸无效".into());
        }
        let dc = GetDC(Some(d::hwnd(window)));
        let mem = CreateCompatibleDC(Some(dc));
        let bitmap = CreateCompatibleBitmap(dc, w, h);
        let old = SelectObject(mem, HGDIOBJ(bitmap.0));
        let copied = BitBlt(mem, 0, 0, w, h, Some(dc), 0, 0, SRCCOPY).is_ok();
        SelectObject(mem, old);
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        let mut info = d::dib_info(w, h);
        let rows = GetDIBits(
            dc,
            bitmap,
            0,
            h as u32,
            Some(pixels.as_mut_ptr().cast()),
            &mut info,
            DIB_RGB_COLORS,
        );
        let _ = DeleteObject(HGDIOBJ(bitmap.0));
        let _ = DeleteDC(mem);
        ReleaseDC(Some(d::hwnd(window)), dc);
        if !copied || rows != h {
            return Err("窗口截图失败".into());
        }
        let size = pixels.len() as u32;
        let mut out = Vec::with_capacity(54 + pixels.len());
        out.extend_from_slice(b"BM");
        for v in [
            54 + size,
            0,
            54,
            40,
            w as u32,
            h as u32,
            (32 << 16) | 1,
            0,
            size,
            0,
            0,
            0,
            0,
        ] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&pixels);
        std::fs::write(path, out).map_err(|e| e.to_string())
    }
}
