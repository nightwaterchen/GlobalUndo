use super::{clipboard_image, desktop};
use crate::core::ClipFormats;
use std::{
    mem::size_of,
    sync::Arc,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    System::{
        DataExchange::*,
        Memory::*,
        Ole::{OleDuplicateData, CLIPBOARD_FORMAT},
    },
};

pub const SLOT_COUNT: usize = 3;
const BACKUP_LIMIT: usize = 128 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BufferPayload {
    Text {
        text: String,
        formats: Option<Arc<ClipFormats>>,
    },
    Image {
        png: Vec<u8>,
        source_path: Option<String>,
        formats: Option<Arc<ClipFormats>>,
    },
}

impl BufferPayload {
    pub fn from_read(read: clipboard_image::RichClipboardRead) -> Result<Self, String> {
        use clipboard_image::RichClipboardRead::*;
        match read {
            Text { text, formats, .. } if !text.is_empty() || formats.is_some() => {
                Ok(Self::Text { text, formats })
            }
            Image {
                png,
                source_path,
                formats,
                ..
            } => Ok(Self::Image {
                png,
                source_path: (!source_path.is_empty()).then_some(source_path),
                formats,
            }),
            SkipSensitive(_) => Err("来源包含受保护的剪贴板内容，已取消".into()),
            Busy(e) => Err(e),
            _ => Err("当前选区没有可保存的内容".into()),
        }
    }
}

#[derive(Default)]
pub struct BufferSlots {
    slots: [Option<BufferPayload>; SLOT_COUNT],
}

impl BufferSlots {
    pub fn get(&self, index: usize) -> Option<&BufferPayload> {
        self.slots.get(index).and_then(Option::as_ref)
    }

    pub fn set(&mut self, index: usize, payload: BufferPayload) -> Result<(), String> {
        *self.slots.get_mut(index).ok_or("缓冲区编号无效")? = Some(payload);
        Ok(())
    }

    pub fn clear(&mut self) {
        self.slots = Default::default();
    }
}

// These public clipboard formats have a well-defined transferable representation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HandleKind {
    Global,
    Bitmap,
    Palette,
    Metafile,
    EnhancedMetafile,
}

fn backup_kind(format: u32, name: &str) -> Option<HandleKind> {
    use HandleKind::*;
    match format {
        1 | 4..=8 | 10..=13 | 15..=17 | 129 => Some(Global),
        2 | 130 => Some(Bitmap),
        9 => Some(Palette),
        3 | 131 => Some(Metafile),
        14 | 142 => Some(EnhancedMetafile),
        0xc000..=0xffff
            if [
                "PNG",
                "image/png",
                "HTML Format",
                "Rich Text Format",
                "Rich Text Format Without Objects",
                "Rich Text Format As Text",
                "CSV",
                "XML Spreadsheet",
                "Biff8",
                "Biff12",
                "text/html",
                "text/plain",
                "text/uri-list",
                "UniformResourceLocator",
                "UniformResourceLocatorW",
                "text/x-moz-url",
                "JFIF",
                "GIF",
                "image/jpeg",
                "image/gif",
                "image/webp",
                "Preferred DropEffect",
                "Performed DropEffect",
                "Logical Performed DropEffect",
                "Paste Succeeded",
                "Shell IDList Array",
                "FileName",
                "FileNameW",
                "FileNameMap",
                "FileNameMapW",
                "Chromium internal source URL",
                "Chromium Web Custom MIME Data Format",
                "CanIncludeInClipboardHistory",
                "CanUploadToCloudClipboard",
            ]
            .iter()
            .any(|known| name.eq_ignore_ascii_case(known)) =>
        {
            Some(Global)
        }
        _ => None,
    }
}

fn format_name(format: u32) -> String {
    let mut buffer = [0u16; 256];
    let n = unsafe { GetClipboardFormatNameW(format, &mut buffer) };
    if n > 0 {
        String::from_utf16_lossy(&buffer[..n as usize])
    } else {
        format!("格式 {format}")
    }
}

struct ClipboardEntry {
    format: u32,
    kind: HandleKind,
    handle: HANDLE,
}

impl ClipboardEntry {
    unsafe fn duplicate(
        format: u32,
        source: HANDLE,
        kind: HandleKind,
        available: usize,
    ) -> Result<(Self, usize), String> {
        let name = format_name(format);
        let bytes = match kind {
            HandleKind::Global => GlobalSize(HGLOBAL(source.0)),
            HandleKind::Bitmap => {
                let mut bitmap = BITMAP::default();
                let got = GetObjectW(
                    HGDIOBJ(source.0),
                    size_of::<BITMAP>() as i32,
                    Some((&mut bitmap as *mut BITMAP).cast()),
                );
                if got == 0 {
                    0
                } else {
                    (bitmap.bmWidthBytes.unsigned_abs() as usize)
                        .saturating_mul(bitmap.bmHeight.unsigned_abs() as usize)
                        .saturating_mul(bitmap.bmPlanes as usize)
                }
            }
            HandleKind::Palette => (GetPaletteEntries(HPALETTE(source.0), 0, None) as usize)
                .saturating_mul(size_of::<PALETTEENTRY>()),
            HandleKind::Metafile => {
                let mem = HGLOBAL(source.0);
                if GlobalSize(mem) < size_of::<METAFILEPICT>() {
                    0
                } else {
                    let ptr = GlobalLock(mem) as *const METAFILEPICT;
                    if ptr.is_null() {
                        0
                    } else {
                        let bytes = GetMetaFileBitsEx((*ptr).hMF, 0, None) as usize;
                        let _ = GlobalUnlock(mem);
                        bytes
                    }
                }
            }
            HandleKind::EnhancedMetafile => {
                GetEnhMetaFileBits(HENHMETAFILE(source.0), None) as usize
            }
        };
        if bytes == 0 || bytes > available {
            return Err(format!("当前剪贴板的{name}数据不可安全保留或超过保留上限"));
        }
        let duplicate = match kind {
            HandleKind::Global => {
                let mem = HGLOBAL(source.0);
                let ptr = GlobalLock(mem) as *const u8;
                if ptr.is_null() {
                    return Err(format!("无法读取当前剪贴板的{name}"));
                }
                let copied =
                    clipboard_image::alloc_bytes_global(std::slice::from_raw_parts(ptr, bytes));
                let _ = GlobalUnlock(mem);
                HANDLE(copied.map_err(|e| e.to_string())?.0)
            }
            // OleDuplicateData duplicates the native GDI handle (including the nested
            // HMETAFILE in METAFILEPICT), so restoring does not reference the old owner.
            kind => {
                let standard = match kind {
                    HandleKind::Bitmap => 2,
                    HandleKind::Palette => 9,
                    HandleKind::Metafile => 3,
                    HandleKind::EnhancedMetafile => 14,
                    HandleKind::Global => unreachable!(),
                };
                OleDuplicateData(source, CLIPBOARD_FORMAT(standard), GMEM_MOVEABLE)
            }
        };
        if duplicate.is_invalid() {
            return Err(format!("无法保存当前剪贴板的{name}"));
        }
        Ok((
            Self {
                format,
                kind,
                handle: duplicate,
            },
            bytes,
        ))
    }
}

impl Drop for ClipboardEntry {
    fn drop(&mut self) {
        if self.handle.is_invalid() {
            return;
        }
        unsafe {
            match self.kind {
                HandleKind::Bitmap | HandleKind::Palette => {
                    let _ = DeleteObject(HGDIOBJ(self.handle.0));
                }
                HandleKind::EnhancedMetafile => {
                    let _ = DeleteEnhMetaFile(Some(HENHMETAFILE(self.handle.0)));
                }
                HandleKind::Metafile => {
                    let mem = HGLOBAL(self.handle.0);
                    let ptr = GlobalLock(mem) as *const METAFILEPICT;
                    if !ptr.is_null() {
                        let _ = DeleteMetaFile((*ptr).hMF);
                        let _ = GlobalUnlock(mem);
                    }
                    let _ = GlobalFree(Some(mem));
                }
                HandleKind::Global => {
                    let _ = GlobalFree(Some(HGLOBAL(self.handle.0)));
                }
            }
        }
    }
}

// Short-lived, in-memory ownership of the original system clipboard.
// This deliberately refuses private, owner-rendered or otherwise unverified formats.
pub struct ClipboardBackup {
    sequence: u32,
    entries: Vec<ClipboardEntry>,
}

impl ClipboardBackup {
    pub fn sequence(&self) -> u32 {
        self.sequence
    }

    pub fn capture(excluded: impl Fn(&str) -> bool) -> Result<Self, String> {
        desktop::open_clipboard_retry()?;
        let result = unsafe { Self::capture_open(&excluded) };
        unsafe {
            let _ = CloseClipboard();
        }
        result
    }

    unsafe fn capture_open(excluded: &impl Fn(&str) -> bool) -> Result<Self, String> {
        let owner = GetClipboardOwner().ok().map(desktop::value).unwrap_or(0);
        if owner != 0 && desktop::process(desktop::pid(owner)).is_some_and(|p| excluded(&p.0)) {
            return Err("现有剪贴板来自已排除的程序，无法安全暂存".into());
        }
        if clipboard_image::open_clipboard_sensitive_reason().is_some() {
            return Err("当前剪贴板受保护，无法安全暂存".into());
        }
        let mut formats = Vec::new();
        let mut last = 0;
        loop {
            SetLastError(WIN32_ERROR(0));
            let format = EnumClipboardFormats(last);
            if format == 0 {
                if GetLastError().0 != 0 {
                    return Err("无法枚举现有剪贴板格式".into());
                }
                break;
            }
            let name = format_name(format);
            let kind = backup_kind(format, &name)
                .ok_or_else(|| format!("当前剪贴板包含无法安全暂存的{name}，操作已取消"))?;
            formats.push((format, kind));
            last = format;
        }
        let mut entries = Vec::with_capacity(formats.len());
        let mut available = BACKUP_LIMIT;
        for (format, kind) in formats {
            let source = GetClipboardData(format)
                .map_err(|_| format!("当前剪贴板的{}无法读取", format_name(format)))?;
            let (entry, bytes) = ClipboardEntry::duplicate(format, source, kind, available)?;
            available -= bytes;
            entries.push(entry);
        }
        let sequence = GetClipboardSequenceNumber();
        if sequence == 0 {
            return Err("无法确认当前剪贴板版本".into());
        }
        Ok(Self { sequence, entries })
    }

    pub fn restore_if_current(mut self, expected_sequence: u32) -> Result<bool, String> {
        let _write = desktop::ClipboardWriteGuard::acquire();
        self.restore_locked(expected_sequence)
    }

    fn restore_locked(&mut self, expected_sequence: u32) -> Result<bool, String> {
        if !open_for_restore(expected_sequence)? {
            return Ok(false);
        }
        let result = unsafe {
            if same_clipboard_revision(expected_sequence, GetClipboardSequenceNumber())
                && GetClipboardOwner().ok() == Some(desktop::clipboard_hwnd())
            {
                self.restore_open()
            } else {
                Ok(false)
            }
        };
        unsafe {
            if matches!(result, Ok(true)) {
                desktop::close_published_clipboard()?;
            } else {
                let _ = CloseClipboard();
            }
        }
        result
    }

    fn restore_selection_if_current(
        &mut self,
        expected_sequence: u32,
        pid: u32,
        focus_pid: u32,
    ) -> Result<bool, String> {
        if !open_for_restore(expected_sequence)? {
            return Ok(false);
        }
        let result = unsafe {
            let owner = GetClipboardOwner().ok().map(desktop::value).unwrap_or(0);
            let owner_pid = desktop::pid(owner);
            if selection_revision_matches(
                expected_sequence,
                GetClipboardSequenceNumber(),
                owner_pid,
                pid,
                focus_pid,
            ) {
                self.restore_open()
            } else {
                Ok(false)
            }
        };
        unsafe {
            if matches!(result, Ok(true)) {
                desktop::close_published_clipboard()?;
            } else {
                let _ = CloseClipboard();
            }
        }
        result
    }

    unsafe fn restore_open(&mut self) -> Result<bool, String> {
        EmptyClipboard().map_err(|e| format!("恢复原剪贴板失败：{e}"))?;
        let mut error = None;
        for entry in &mut self.entries {
            match SetClipboardData(entry.format, Some(entry.handle)) {
                Ok(_) => entry.handle = HANDLE::default(),
                Err(e) => {
                    error.get_or_insert_with(|| {
                        format!("恢复原剪贴板的{}失败：{e}", format_name(entry.format))
                    });
                }
            }
        }
        if let Some(error) = error {
            Err(error)
        } else {
            Ok(true)
        }
    }
}

fn same_clipboard_revision(expected: u32, current: u32) -> bool {
    expected != 0 && expected == current
}

fn open_for_restore(expected: u32) -> Result<bool, String> {
    // Applications can hold the temporary clipboard open while consuming a paste.
    // Keep the owned backup until they release it, but stop retrying as soon as a new
    // revision appears. The caller always checks the sequence again after opening.
    let until = Instant::now() + Duration::from_millis(1500);
    loop {
        if !same_clipboard_revision(expected, desktop::clipboard_seq()) {
            return Ok(false);
        }
        match desktop::open_clipboard_retry() {
            Ok(()) => return Ok(true),
            Err(error) if Instant::now() >= until => {
                return Err(format!("原剪贴板恢复失败：{error}"))
            }
            Err(_) => {}
        }
    }
}

fn selection_revision_matches(
    expected: u32,
    current: u32,
    owner_pid: u32,
    pid: u32,
    focus_pid: u32,
) -> bool {
    same_clipboard_revision(expected, current)
        && owner_pid != 0
        && (owner_pid == pid || owner_pid == focus_pid)
}

fn validate_target(
    window: isize,
    focus: isize,
    pid: u32,
    excluded: &impl Fn(&str) -> bool,
) -> bool {
    if pid == 0
        || pid == std::process::id()
        || window == 0
        || !desktop::valid(window)
        || desktop::pid(window) != pid
        || desktop::foreground() != window
    {
        return false;
    }
    let current_focus = desktop::focus(window);
    if (focus != 0 && current_focus != focus) || desktop::native_password(current_focus) {
        return false;
    }
    if desktop::process(pid).is_some_and(|p| excluded(&p.0)) {
        return false;
    }
    let focus_pid = desktop::pid(current_focus);
    if focus_pid != 0
        && focus_pid != pid
        && desktop::process(focus_pid).is_some_and(|p| excluded(&p.0))
    {
        return false;
    }
    true
}

pub fn capture_selection(
    window: isize,
    focus_hwnd: isize,
    pid: u32,
    excluded: impl Fn(&str) -> bool,
) -> Result<BufferPayload, String> {
    capture_selection_checked(window, focus_hwnd, pid, excluded, || true)
}

pub fn capture_selection_checked(
    window: isize,
    focus_hwnd: isize,
    pid: u32,
    excluded: impl Fn(&str) -> bool,
    verify: impl Fn() -> bool,
) -> Result<BufferPayload, String> {
    if !desktop::released() || !validate_target(window, focus_hwnd, pid, &excluded) {
        return Err("复制目标已变化，或快捷键尚未释放".into());
    }
    let focus = if focus_hwnd != 0 {
        focus_hwnd
    } else {
        desktop::focus(window)
    };
    // Prevent the monitor from treating our synthetic Ctrl+C and the restoration as user copies.
    let _writing = desktop::ClipboardWriteGuard::acquire();
    let mut backup = ClipboardBackup::capture(&excluded)?;
    if !verify()
        || !validate_target(window, focus, pid, &excluded)
        || !same_clipboard_revision(backup.sequence(), desktop::clipboard_seq())
    {
        return Err("复制目标或剪贴板内容已变化".into());
    }
    let sent = desktop::send_ctrl(0x43);
    // Even a partial SendInput failure may have produced Ctrl+C before the failure. Allow a
    // short grace period to restore our own copy, but never save it as a successful selection.
    let until = Instant::now() + Duration::from_millis(if sent { 1500 } else { 200 });
    let focus_pid = desktop::pid(focus);
    while Instant::now() < until {
        std::thread::sleep(Duration::from_millis(15));
        let seq = desktop::clipboard_seq();
        if seq == 0 || seq == backup.sequence() {
            continue;
        }
        if !validate_target(window, focus, pid, &excluded) {
            return Err("复制过程中目标变化，取消保存".into());
        }
        if !sent {
            if !backup.restore_selection_if_current(seq, pid, focus_pid)? {
                return Err("发送复制快捷键失败，剪贴板已有新内容".into());
            }
            return Err("发送复制快捷键失败，已恢复原剪贴板".into());
        }
        if !verify() {
            // No clipboard contents are read after the verification fails. Restore only
            // while the exact observed selection revision is still owned by the target.
            if backup.restore_selection_if_current(seq, pid, focus_pid)? {
                return Err("复制过程中输入框状态已变化，已恢复原剪贴板".into());
            }
            return Err("复制过程中输入框状态已变化，已保留当前剪贴板".into());
        }
        // The selected application can update immediately and then complete delayed
        // rendering. Check that the clipboard revision we read really is still its own.
        let (read, copied_seq) =
            match clipboard_image::read_selection_clipboard(seq, pid, focus_pid, &excluded) {
                Ok(read) => read,
                Err(reason) => {
                    // A temporary selection may have reached the clipboard even when it cannot be
                    // read. Recover the old clipboard only if the copied sequence and owner are
                    // both unchanged, preserving a newer copy otherwise.
                    if backup.restore_selection_if_current(seq, pid, focus_pid)? {
                        return Err(format!("{reason}，已恢复原剪贴板"));
                    }
                    return Err(format!("{reason}，已保留当前剪贴板"));
                }
            };
        let payload = BufferPayload::from_read(read);
        if !backup.restore_selection_if_current(copied_seq, pid, focus_pid)? {
            return Err("检测到新的复制操作，已保留系统剪贴板".into());
        }
        return payload;
    }
    Err(if sent {
        "当前应用未返回新的剪贴板内容"
    } else {
        "发送复制快捷键失败"
    }
    .into())
}

#[cfg(test)]
mod isolated_win32_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isolated_buffers_keep_three_slots_independent_and_clear_all() {
        let mut slots = BufferSlots::default();
        for i in 0..SLOT_COUNT {
            slots
                .set(
                    i,
                    BufferPayload::Text {
                        text: format!("slot {i}"),
                        formats: None,
                    },
                )
                .unwrap();
        }
        slots
            .set(
                1,
                BufferPayload::Text {
                    text: "replacement".into(),
                    formats: Some(Arc::new(ClipFormats {
                        html: b"<b>rich</b>".to_vec(),
                        ..Default::default()
                    })),
                },
            )
            .unwrap();
        assert!(matches!(slots.get(0), Some(BufferPayload::Text { text, .. }) if text == "slot 0"));
        assert!(matches!(
            slots.get(1),
            Some(BufferPayload::Text {
                formats: Some(_),
                ..
            })
        ));
        assert!(matches!(slots.get(2), Some(BufferPayload::Text { text, .. }) if text == "slot 2"));
        assert!(slots.get(3).is_none());
        slots.clear();
        assert!((0..SLOT_COUNT).all(|i| slots.get(i).is_none()));
        assert!(
            BufferPayload::from_read(clipboard_image::RichClipboardRead::SkipSensitive("test"))
                .is_err()
        );
    }

    #[test]
    fn isolated_buffers_duplicate_supported_memory_formats_and_require_matching_revision() {
        // Nothing in these tests opens the system clipboard or dispatches input.
        assert!(same_clipboard_revision(42, 42));
        assert!(!same_clipboard_revision(42, 43));
        assert!(!same_clipboard_revision(0, 0));
        assert!(selection_revision_matches(42, 42, 200, 200, 201));
        assert!(selection_revision_matches(42, 42, 201, 200, 201));
        assert!(!selection_revision_matches(42, 43, 200, 200, 201));
        assert!(!selection_revision_matches(42, 42, 999, 200, 201));
        assert!(!selection_revision_matches(42, 42, 0, 200, 0));
        assert_eq!(backup_kind(13, ""), Some(HandleKind::Global));
        assert_eq!(backup_kind(15, ""), Some(HandleKind::Global));
        assert_eq!(backup_kind(0xc000, "HTML Format"), Some(HandleKind::Global));
        assert!(backup_kind(0xc001, "Ole Private Data").is_none());
        assert!(backup_kind(0x200, "").is_none());
        unsafe {
            let data = [1, 3, 0, 5, 0, 9];
            let source = clipboard_image::alloc_bytes_global(&data).unwrap();
            let (duplicate, size) =
                ClipboardEntry::duplicate(13, HANDLE(source.0), HandleKind::Global, 1024).unwrap();
            assert!(size >= data.len());
            let _ = GlobalFree(Some(source));
            let mem = HGLOBAL(duplicate.handle.0);
            let ptr = GlobalLock(mem) as *const u8;
            assert_eq!(std::slice::from_raw_parts(ptr, data.len()), &data);
            let _ = GlobalUnlock(mem);
        }
    }

    #[test]
    fn isolated_buffers_duplicate_native_bitmap_without_clipboard() {
        unsafe {
            let bitmap = CreateBitmap(2, 2, 1, 32, None);
            assert!(!bitmap.is_invalid());
            let (duplicate, _) =
                ClipboardEntry::duplicate(2, HANDLE(bitmap.0), HandleKind::Bitmap, 1024).unwrap();
            assert_ne!(duplicate.handle.0, bitmap.0);
            let _ = DeleteObject(HGDIOBJ(bitmap.0));
            let mut copied = BITMAP::default();
            assert_ne!(
                GetObjectW(
                    HGDIOBJ(duplicate.handle.0),
                    size_of::<BITMAP>() as i32,
                    Some((&mut copied as *mut BITMAP).cast())
                ),
                0
            );
            assert_eq!((copied.bmWidth, copied.bmHeight), (2, 2));
        }
    }
}
