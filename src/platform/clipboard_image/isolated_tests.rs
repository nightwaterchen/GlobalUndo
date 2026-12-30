//! Actual Win32 clipboard tests. Only tools/verify-clipboard.ps1 may run these,
//! after its child-process probe has confirmed an independent Window Station.
use super::*;
use std::{ffi::c_void, fs, path::PathBuf};

#[repr(C)]
struct UserObjectFlags {
    inherit: i32,
    reserved: i32,
    flags: u32,
}

#[link(name = "user32")]
extern "system" {
    fn GetProcessWindowStation() -> isize;
    fn GetUserObjectInformationW(
        object: isize,
        index: i32,
        data: *mut c_void,
        length: u32,
        needed: *mut u32,
    ) -> i32;
}

pub(in crate::platform) fn require_isolated_station() -> String {
    assert_eq!(
        std::env::var("GU_ISOLATED_WINSTA").as_deref(),
        Ok("yes"),
        "must run using tools/verify-clipboard.ps1"
    );
    // Do not trust the environment flag alone. Refuse the interactive station
    // and any station that is visible, even if a caller manually sets the flag.
    unsafe {
        let station = GetProcessWindowStation();
        assert_ne!(station, 0, "window-station handle unavailable");
        let mut name = [0u16; 256];
        let mut needed = 0;
        assert_ne!(
            GetUserObjectInformationW(
                station,
                2,
                name.as_mut_ptr().cast(),
                std::mem::size_of_val(&name) as u32,
                &mut needed
            ),
            0,
            "cannot confirm station name"
        );
        let name = String::from_utf16(
            &name[..name
                .iter()
                .position(|&unit| unit == 0)
                .unwrap_or(name.len())],
        )
        .unwrap();
        assert!(
            !name.is_empty() && !name.eq_ignore_ascii_case("WinSta0"),
            "interactive clipboard station forbidden"
        );
        let mut flags = UserObjectFlags {
            inherit: 0,
            reserved: 0,
            flags: 0,
        };
        assert_ne!(
            GetUserObjectInformationW(
                station,
                1,
                (&mut flags as *mut UserObjectFlags).cast(),
                std::mem::size_of::<UserObjectFlags>() as u32,
                &mut needed
            ),
            0,
            "cannot confirm station flags"
        );
        assert_eq!(flags.flags & 1, 0, "visible clipboard station forbidden");
        name
    }
}

pub(in crate::platform) struct TestFiles(PathBuf);

impl TestFiles {
    pub(in crate::platform) fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("globalundo-isolated-win32-{}", crate::core::id()));
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    pub(in crate::platform) fn create_list(&self) -> Vec<String> {
        let file = self.0.join("原文😀.txt");
        let dir = self.0.join("不同目录");
        fs::write(&file, b"synthetic contents").unwrap();
        fs::create_dir(&dir).unwrap();
        vec![
            file.to_string_lossy().into_owned(),
            dir.to_string_lossy().into_owned(),
        ]
    }
}

impl Drop for TestFiles {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(in crate::platform) fn rich_formats() -> ClipFormats {
    let fragment = "<b>合成文字 😀 &amp; rich</b>";
    let intro = "<html><body><!--StartFragment-->";
    let outro = "<!--EndFragment--></body></html>";
    let header = |start_html, end_html, start_fragment, end_fragment| {
        format!(
        "Version:1.0\r\nStartHTML:{start_html:010}\r\nEndHTML:{end_html:010}\r\nStartFragment:{start_fragment:010}\r\nEndFragment:{end_fragment:010}\r\n")
    };
    let start = header(0, 0, 0, 0).len();
    let frag = start + intro.len();
    let html = format!(
        "{}{intro}{fragment}{outro}",
        header(
            start,
            frag + fragment.len() + outro.len(),
            frag,
            frag + fragment.len()
        )
    );
    ClipFormats {
        html: html.into_bytes(),
        // Binary RTF includes an interior NUL. Clipboard capture must preserve it
        // while excluding only the trailing C-format terminator and padding.
        rtf: b"{\\rtf1\\ansi rich {\\b text} \\bin3 a\0b}".to_vec(),
        ..Default::default()
    }
}

struct OpenClipboardGuard;

impl OpenClipboardGuard {
    fn new() -> Self {
        desktop::open_clipboard_retry().unwrap();
        Self
    }
}

impl Drop for OpenClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

fn assert_raw_bytes(id: u32, expected: &[u8]) {
    let bytes =
        unsafe { read_clipboard_bytes(id, MAX_RAW_DIB_BYTES) }.expect("clipboard format missing");
    assert!(
        bytes.len() > expected.len(),
        "C-style format missing its terminator"
    );
    assert_eq!(&bytes[..expected.len()], expected);
    assert!(bytes[expected.len()..].iter().all(|&byte| byte == 0));
}

#[test]
#[ignore = "real clipboard test; use tools/verify-clipboard.ps1 in an isolated window station"]
fn isolated_clipboard_rich_html_rtf_win32_roundtrip() {
    require_isolated_station();
    let clip = rich_formats();
    let text = "合成普通文本\r\n第二行 😀";
    let seq = copy_clip_formats(text, &clip).unwrap();
    assert_ne!(seq, 0);
    {
        let _open = OpenClipboardGuard::new();
        assert_eq!(
            unsafe { read_clipboard_unicode_text() }.as_deref(),
            Some(text)
        );
        let f = formats();
        assert_raw_bytes(f.html, &clip.html);
        assert_raw_bytes(f.rtf, &clip.rtf);
    }
    let read = read_clipboard_rich_manual();
    assert!(
        matches!(read, RichClipboardRead::Text { text: actual, formats: Some(formats), .. }
        if actual == text && *formats == clip)
    );

    copy_clip_formats("", &clip).unwrap();
    assert!(
        matches!(read_clipboard_rich_manual(), RichClipboardRead::Text { text, formats: Some(formats), .. }
        if text.is_empty() && *formats == clip),
        "rich-only clipboard must retain HTML and binary RTF"
    );
}

#[test]
#[ignore = "real clipboard test; use tools/verify-clipboard.ps1 in an isolated window station"]
fn isolated_clipboard_multi_file_win32_roundtrip() {
    require_isolated_station();
    let fixture = TestFiles::new();
    let clip = ClipFormats {
        files: fixture.create_list(),
        ..Default::default()
    };
    let seq = copy_clip_formats("", &clip).unwrap();
    assert_ne!(seq, 0);
    {
        let _open = OpenClipboardGuard::new();
        unsafe {
            let handle = HDROP(GetClipboardData(CF_HDROP_ID).unwrap().0);
            assert_eq!(DragQueryFileW(handle, u32::MAX, None), 2);
            assert_eq!(query_hdrop_paths(handle).unwrap(), clip.files);
            let effect = read_clipboard_bytes(formats().drop_effect, 64)
                .expect("Preferred DropEffect missing");
            assert_eq!(
                &effect[..4],
                &1u32.to_le_bytes(),
                "clipboard must advertise COPY, not MOVE"
            );
        }
    }
    let text = clip.files.join("\n");
    assert!(
        matches!(read_clipboard_rich_manual(), RichClipboardRead::Text { text: actual, formats: Some(formats), .. }
        if actual == text && *formats == clip)
    );

    // A file disappearing after the ticket was saved must not wipe the clipboard.
    fs::remove_file(&clip.files[0]).unwrap();
    let before = desktop::clipboard_seq();
    assert!(copy_clip_formats("stale file copy", &clip).is_err());
    assert_eq!(desktop::clipboard_seq(), before);
    assert!(
        matches!(read_clipboard_rich_manual(), RichClipboardRead::Text { formats: Some(formats), .. }
        if formats.files == clip.files)
    );
}

#[test]
#[ignore = "real clipboard test; use tools/verify-clipboard.ps1 in an isolated window station"]
fn isolated_clipboard_png_dib_win32_roundtrip() {
    require_isolated_station();
    let pixels = [
        255, 0, 2, 255, 5, 100, 180, 128, 34, 40, 250, 64, 85, 90, 100, 255,
    ];
    let png = encode_rgba_png(2, 2, &pixels).unwrap();
    let clip = rich_formats();
    let seq = copy_image_formats(&png, None, &clip, false).unwrap();
    assert_ne!(seq, 0);
    {
        let _open = OpenClipboardGuard::new();
        unsafe {
            let f = formats();
            for cf in [f.png, f.mime_png] {
                let raw = read_clipboard_bytes(cf, MAX_CLIPBOARD_IMAGE_BYTES).expect("PNG missing");
                assert_eq!(trim_png_to_iend(&raw), png.as_slice());
            }
            let dibv5 =
                read_clipboard_bytes(CF_DIBV5_ID, MAX_RAW_DIB_BYTES).expect("DIBV5 missing");
            assert_eq!(dib_to_rgba(&dibv5).unwrap(), (2, 2, pixels.to_vec()));
            let dib = read_clipboard_bytes(CF_DIB_ID, MAX_RAW_DIB_BYTES).expect("DIB missing");
            let (w, h, opaque) = dib_to_rgba(&dib).unwrap();
            assert_eq!((w, h), (2, 2));
            assert!(opaque
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| pixel[3] == 255));
            assert!(
                IsClipboardFormatAvailable(CF_HDROP_ID).is_err(),
                "ordinary image replay must not create a file drop"
            );
            assert_raw_bytes(f.html, &clip.html);
            assert_raw_bytes(f.rtf, &clip.rtf);
        }
    }
    assert!(
        matches!(read_clipboard_rich_manual(), RichClipboardRead::Image { png: actual, sha256, width: 2, height: 2, formats: Some(formats), .. }
        if actual == png && sha256 == sha256_hex(&png) && *formats == clip)
    );
}
