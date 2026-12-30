use super::desktop as d;
use std::path::{Path, PathBuf};
use windows::{
    core::PCWSTR,
    Win32::{
        Graphics::Gdi::*,
        System::Diagnostics::ToolHelp::*,
        UI::{Shell::ExtractIconExW, WindowsAndMessaging::*},
    },
};

pub struct Pixels {
    pub rgba: Vec<u8>,
    pub size: u32,
}

/// Own the extracted handle for the lifetime of a native control.
pub struct AppIcon(HICON);

impl AppIcon {
    fn from_executable(path: &Path) -> Option<Self> {
        let path = d::wide(&path.to_string_lossy());
        let mut icon = HICON::default();
        let count = unsafe { ExtractIconExW(PCWSTR(path.as_ptr()), 0, Some(&mut icon), None, 1) };
        (count == 1 && !icon.is_invalid()).then(|| Self(icon))
    }

    pub fn for_choice(path: Option<&Path>, directory: &Path, app: &str) -> Option<Self> {
        if let Some(icon) = path.and_then(Self::from_executable) {
            return Some(icon);
        }
        if let Some(png) = cached_path(directory, app).and_then(|p| std::fs::read(p).ok()) {
            if let Ok(icon) =
                unsafe { CreateIconFromResourceEx(&png, true, 0x30000, 0, 0, LR_DEFAULTCOLOR) }
            {
                return Some(Self(icon));
            }
        }
        // LoadIcon returns a shared handle. Only own and destroy a private copy.
        unsafe {
            CopyIcon(LoadIconW(None, IDI_APPLICATION).ok()?)
                .ok()
                .map(Self)
        }
    }

    pub fn handle(&self) -> HICON {
        self.0
    }
}

impl Drop for AppIcon {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyIcon(self.0);
        }
    }
}

fn name(app: &str) -> Option<String> {
    use windows::Win32::Security::Cryptography::*;
    let (app, mut digest, mut len) = (crate::core::process_key(app).to_uppercase(), [0u8; 32], 32);
    unsafe {
        CryptHashCertificate(
            None,
            CALG_SHA_256,
            0,
            app.as_bytes(),
            Some(digest.as_mut_ptr()),
            &mut len,
        )
        .ok()?
    };
    Some(
        digest[..12]
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<String>()
            + ".png",
    )
}
pub fn cached_path(directory: &Path, app: &str) -> Option<PathBuf> {
    let name = name(app)?;
    let path = directory.join(&name);
    if path.is_file() {
        return Some(path);
    }
    let old = crate::settings::Settings::previous_directory()?
        .with_file_name("GlobalUndo")
        .join("icons")
        .join(name);
    old.is_file().then(|| {
        let _ = std::fs::create_dir_all(directory);
        if std::fs::copy(&old, &path).is_ok() {
            path
        } else {
            old
        }
    })
}
pub fn save(directory: &Path, app: &str, pixels: &Pixels) -> std::result::Result<(), String> {
    let name = name(app).ok_or("无法生成图标文件名")?;
    std::fs::create_dir_all(directory).map_err(|e| e.to_string())?;
    let mut encoder = png::Encoder::new(
        std::fs::File::create(directory.join(name)).map_err(|e| e.to_string())?,
        pixels.size,
        pixels.size,
    );
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()
        .and_then(|mut w| w.write_image_data(&pixels.rgba))
        .map_err(|e| e.to_string())
}
pub fn fallback() -> Option<Pixels> {
    unsafe { LoadIconW(None, IDI_APPLICATION).ok().and_then(|h| draw(h)) }
}
pub fn app_icon(app: &str) -> Option<Pixels> {
    unsafe {
        let snapshot = d::OwnedHandle(CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?);
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let (mut ok, key) = (
            Process32FirstW(snapshot.0, &mut entry).is_ok(),
            crate::core::process_key(app),
        );
        while ok {
            let n = entry
                .szExeFile
                .iter()
                .position(|c| *c == 0)
                .unwrap_or(entry.szExeFile.len());
            if crate::core::process_key(&String::from_utf16_lossy(&entry.szExeFile[..n])) == key {
                if let Some((_, _, path)) = d::process(entry.th32ProcessID) {
                    if let Some(icon) = AppIcon::from_executable(&path) {
                        return draw(icon.handle());
                    }
                }
            }
            ok = Process32NextW(snapshot.0, &mut entry).is_ok();
        }
        None
    }
}
unsafe fn draw(icon: HICON) -> Option<Pixels> {
    let (size, dc, mut ptr) = (32, CreateCompatibleDC(None), std::ptr::null_mut());
    if dc.is_invalid() {
        return None;
    }
    let Ok(bitmap) = CreateDIBSection(
        Some(dc),
        &d::dib_info(size, -size),
        DIB_RGB_COLORS,
        &mut ptr,
        None,
        0,
    ) else {
        let _ = DeleteDC(dc);
        return None;
    };
    if bitmap.is_invalid() || ptr.is_null() {
        let _ = DeleteObject(HGDIOBJ(bitmap.0));
        let _ = DeleteDC(dc);
        return None;
    }
    let old = SelectObject(dc, HGDIOBJ(bitmap.0));
    std::ptr::write_bytes(ptr, 0, (size * size * 4) as usize);
    let ok = DrawIconEx(dc, 0, 0, icon, size, size, 0, None, DI_NORMAL).is_ok();
    let mut rgba =
        std::slice::from_raw_parts(ptr.cast::<u8>(), (size * size * 4) as usize).to_vec();
    let has_alpha = rgba.as_chunks::<4>().0.iter().any(|p| p[3] != 0);
    for p in rgba.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
        if has_alpha {
            let a = p[3] as u32;
            if a > 0 && a < 255 {
                for c in &mut p[..3] {
                    *c = ((*c as u32 * 255 / a).min(255)) as u8;
                }
            }
        } else {
            p[3] = if p[..3].iter().any(|c| *c != 0) {
                255
            } else {
                0
            };
        }
    }
    SelectObject(dc, old);
    let _ = DeleteObject(HGDIOBJ(bitmap.0));
    let _ = DeleteDC(dc);
    ok.then_some(Pixels {
        rgba,
        size: size as u32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn legacy_icon_name_matches_csharp_cache() {
        assert_eq!(
            name("NoTePaD.exe").as_deref(),
            Some("DD606B024C32855323AB95BF.png")
        );
    }
    #[test]
    fn cached_icon_survives_without_running_process() {
        let dir = std::env::temp_dir().join(format!("globalundo-icons-{}", crate::core::id()));
        let pixels = Pixels {
            size: 2,
            rgba: vec![
                20, 40, 60, 255, 80, 100, 120, 255, 140, 160, 180, 255, 200, 220, 240, 255,
            ],
        };
        save(&dir, "synthetic-fixture", &pixels).unwrap();
        let path = cached_path(&dir, "synthetic-fixture.exe").unwrap();
        {
            let mut reader =
                png::Decoder::new(std::io::BufReader::new(std::fs::File::open(&path).unwrap()))
                    .read_info()
                    .unwrap();
            let mut out = vec![0; reader.output_buffer_size().unwrap()];
            let info = reader.next_frame(&mut out).unwrap();
            assert_eq!(
                ((info.width, info.height), &out[..info.buffer_size()]),
                ((2, 2), pixels.rgba.as_slice())
            );
        }
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
    #[test]
    fn unknown_process_has_visible_system_icon() {
        let p = fallback().unwrap();
        assert!(
            p.rgba.len() == (p.size * p.size * 4) as usize
                && p.rgba.as_chunks::<4>().0.iter().any(|p| p[3] > 0)
        );
    }
}
