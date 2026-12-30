use std::{
    collections::HashMap,
    mem::size_of,
    path::PathBuf,
    sync::{
        atomic::{
            AtomicBool, AtomicIsize, AtomicU32, AtomicU64, AtomicUsize,
            Ordering::{AcqRel, Acquire, Relaxed, Release},
        },
        Mutex, MutexGuard, OnceLock,
    },
    time::{Duration, Instant},
};
use windows::{
    core::{PCWSTR, PWSTR},
    Win32::{
        Foundation::*,
        System::{DataExchange::*, Memory::*, Threading::*},
        UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
};

pub use super::clipboard_image::{
    copy_image, decode_png_rgba, read_clipboard_rich_for_monitor, read_clipboard_rich_manual,
    RichClipboardRead, MAX_CLIPBOARD_IMAGE_BYTES,
};

pub static CLIPBOARD_OWNER: AtomicIsize = AtomicIsize::new(0);
pub(super) static SELF_CLIPBOARD_SEQ: AtomicU32 = AtomicU32::new(0);
pub(super) static SELF_CLIPBOARD_WRITING: AtomicUsize = AtomicUsize::new(0);
static CLIPBOARD_WRITE_LOCK: Mutex<()> = Mutex::new(());
static PROCEDURES: OnceLock<Mutex<HashMap<isize, isize>>> = OnceLock::new();
static SIZE_MOVING: AtomicBool = AtomicBool::new(false);
static SIZE_MOVE_SEQ: AtomicU64 = AtomicU64::new(0);

pub(super) struct ClipboardWriteGuard {
    _lock: MutexGuard<'static, ()>,
}
impl ClipboardWriteGuard {
    pub(super) fn acquire() -> Self {
        let lock = CLIPBOARD_WRITE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        SELF_CLIPBOARD_WRITING.fetch_add(1, AcqRel);
        Self { _lock: lock }
    }
}
impl Drop for ClipboardWriteGuard {
    fn drop(&mut self) {
        SELF_CLIPBOARD_WRITING.fetch_sub(1, Release);
    }
}

pub fn in_size_move() -> bool {
    SIZE_MOVING.load(Relaxed) && down(VK_LBUTTON.0)
}
pub fn size_move_seq() -> u64 {
    SIZE_MOVE_SEQ.load(Relaxed)
}

pub(super) struct OwnedHandle(pub HANDLE);
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

pub fn clipboard_owner(window: isize) {
    CLIPBOARD_OWNER.store(window, Relaxed);
}
pub fn clipboard_hwnd() -> HWND {
    let cur = CLIPBOARD_OWNER.load(Relaxed);
    if cur != 0 && valid(cur) {
        return hwnd(cur);
    }
    static FALLBACK: AtomicIsize = AtomicIsize::new(0);
    let existing = FALLBACK.load(Acquire);
    if existing != 0 && valid(existing) {
        return hwnd(existing);
    }
    static FALLBACK_LOCK: Mutex<()> = Mutex::new(());
    let _guard = FALLBACK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let again = FALLBACK.load(Acquire);
    if again != 0 && valid(again) {
        return hwnd(again);
    }
    let fb = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(wide("Static").as_ptr()),
            PCWSTR(wide("GlobalUndoClipboard").as_ptr()),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            None,
            None,
        )
        .map(value)
        .unwrap_or(0)
    };
    FALLBACK.store(fb, Release);
    hwnd(fb)
}
pub fn own_window_at(x: i32, y: i32) -> bool {
    unsafe { pid(value(WindowFromPoint(POINT { x, y }))) == std::process::id() }
}
pub(super) unsafe fn reg_dword(key: &str, name: &str, default: u32) -> u32 {
    use windows::Win32::System::Registry::*;
    let (key, name, mut out, mut size) = (wide(key), wide(name), default, 4u32);
    let dst = Some((&mut out as *mut u32).cast());
    let ok = RegGetValueW(
        HKEY_CURRENT_USER,
        PCWSTR(key.as_ptr()),
        PCWSTR(name.as_ptr()),
        RRF_RT_REG_DWORD,
        None,
        dst,
        Some(&mut size),
    )
    .is_ok();
    if ok {
        out
    } else {
        default
    }
}
pub fn appearance() -> (bool, bool) {
    unsafe {
        let mut anim = windows::core::BOOL(1);
        let dst = Some((&mut anim as *mut windows::core::BOOL).cast());
        let _ = SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            dst,
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
        let light = reg_dword(
            "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize",
            "AppsUseLightTheme",
            1,
        );
        (light == 0, !anim.as_bool())
    }
}
fn set_ex_style(window: isize, add: WINDOW_EX_STYLE, remove: WINDOW_EX_STYLE) {
    unsafe {
        let h = hwnd(window);
        let s = GetWindowLongPtrW(h, GWL_EXSTYLE);
        SetWindowLongPtrW(h, GWL_EXSTYLE, (s | add.0 as isize) & !(remove.0 as isize));
    }
}
pub fn set_opacity(window: isize, percent: u8) -> Result<(), String> {
    if percent >= 100 {
        set_ex_style(window, WINDOW_EX_STYLE(0), WS_EX_LAYERED);
        return Ok(());
    }
    set_ex_style(window, WS_EX_LAYERED, WINDOW_EX_STYLE(0));
    unsafe {
        SetLayeredWindowAttributes(
            hwnd(window),
            COLORREF(0),
            (255 * percent as u16 / 100) as u8,
            LWA_ALPHA,
        )
    }
    .map_err(|e| format!("不能设置窗口不透明度（{e}）"))
}
pub fn no_activate(window: isize) {
    set_ex_style(window, WS_EX_NOACTIVATE, WINDOW_EX_STYLE(0));
}
pub fn interactive(window: isize) {
    set_ex_style(window, WINDOW_EX_STYLE(0), WS_EX_NOACTIVATE);
}
pub fn subclass(window: isize) {
    let mut procedures = PROCEDURES.get_or_init(Default::default).lock().unwrap();
    procedures.entry(window).or_insert_with(|| unsafe {
        SetWindowLongPtrW(
            hwnd(window),
            GWLP_WNDPROC,
            window_proc as *const () as isize,
        )
    });
}
unsafe extern "system" fn window_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let old = PROCEDURES
        .get()
        .and_then(|p| p.lock().ok()?.get(&value(h)).copied())
        .unwrap_or(0);
    if m == WM_MOUSEACTIVATE {
        interactive(value(h));
        return LRESULT(MA_ACTIVATE as isize);
    }
    if m == WM_NCHITTEST {
        let (r, x, y) = (
            rect(value(h)),
            (l.0 as u16 as i16) as i32,
            ((l.0 >> 16) as u16 as i16) as i32,
        );
        let hit = hit_test(r, x, y, window_scale(value(h)));
        if hit != HTCLIENT {
            return LRESULT(hit as isize);
        }
    } else if m == WM_ENTERSIZEMOVE {
        SIZE_MOVING.store(true, Relaxed);
    } else if m == WM_EXITSIZEMOVE {
        SIZE_MOVING.store(false, Relaxed);
        SIZE_MOVE_SEQ.fetch_add(1, Relaxed);
    } else if m == WM_NCDESTROY {
        SIZE_MOVING.store(false, Relaxed);
        if let Some(p) = PROCEDURES.get() {
            p.lock().unwrap().remove(&value(h));
        }
    }
    if old != 0 {
        type Proc = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT;
        CallWindowProcW(Some(std::mem::transmute::<isize, Proc>(old)), h, m, w, l)
    } else {
        DefWindowProcW(h, m, w, l)
    }
}
pub(crate) fn hit_test(r: RECT, x: i32, y: i32, scale: f32) -> u32 {
    let scale = scale.max(1.0);
    let notch = (11.0 * scale).round() as i32;
    let edge = (3.0 * scale).round().max(3.0) as i32;
    let outer = (notch - 1).max(0);
    let band = notch + edge;
    for (dx, dy, code) in [
        (x - r.left, y - r.top, HTTOPLEFT),
        (r.right - 1 - x, y - r.top, HTTOPRIGHT),
        (x - r.left, r.bottom - 1 - y, HTBOTTOMLEFT),
        (r.right - 1 - x, r.bottom - 1 - y, HTBOTTOMRIGHT),
    ] {
        if dx >= 0 && dy >= 0 && dx < band && dy < band {
            let d2 = dx * dx + dy * dy;
            if d2 < outer * outer {
                return HTNOWHERE;
            }
            if d2 <= band * band {
                return code;
            }
        }
    }
    match (
        x < r.left + edge,
        x >= r.right - edge,
        y < r.top + edge,
        y >= r.bottom - edge,
    ) {
        (true, _, _, _) => HTLEFT,
        (_, true, _, _) => HTRIGHT,
        (_, _, true, _) => HTTOP,
        (_, _, _, true) => HTBOTTOM,
        _ => HTCLIENT,
    }
}

pub(super) fn dib_info(w: i32, h: i32) -> windows::Win32::Graphics::Gdi::BITMAPINFO {
    use windows::Win32::Graphics::Gdi::*;
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: 40,
            biWidth: w,
            biHeight: h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    }
}
pub fn work_area(anchor: RECT) -> RECT {
    unsafe {
        use windows::Win32::Graphics::Gdi::*;
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(
            MonitorFromRect(&anchor, MONITOR_DEFAULTTONEAREST),
            &mut info,
        )
        .as_bool()
        {
            info.rcWork
        } else {
            RECT {
                left: 0,
                top: 0,
                right: GetSystemMetrics(SM_CXSCREEN),
                bottom: GetSystemMetrics(SM_CYSCREEN),
            }
        }
    }
}
pub fn monitor_scale(anchor: RECT) -> f32 {
    unsafe {
        use windows::Win32::{Graphics::Gdi::*, UI::HiDpi::*};
        let mon = MonitorFromRect(&anchor, MONITOR_DEFAULTTONEAREST);
        let (mut dx, mut dy) = (96u32, 96u32);
        if GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy).is_ok() && dx >= 96 {
            dx as f32 / 96.0
        } else {
            1.0
        }
    }
}
pub fn cursor_pos() -> Option<POINT> {
    let mut p = POINT::default();
    unsafe { GetCursorPos(&mut p).ok().map(|_| p) }
}
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
pub fn hwnd(value: isize) -> HWND {
    HWND(value as *mut _)
}
pub fn value(window: HWND) -> isize {
    window.0 as isize
}
pub fn millis() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}
pub fn foreground() -> isize {
    unsafe { value(GetForegroundWindow()) }
}
pub fn pid(window: isize) -> u32 {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(hwnd(window), Some(&mut pid)) };
    pid
}
pub fn valid(window: isize) -> bool {
    unsafe { IsWindow(Some(hwnd(window))).as_bool() }
}
pub fn title(window: isize) -> String {
    let mut data = [0u16; 2048];
    let n = unsafe { GetWindowTextW(hwnd(window), &mut data) };
    String::from_utf16_lossy(&data[..n.max(0) as usize])
}
pub fn class(window: isize) -> String {
    let mut data = [0u16; 256];
    let n = unsafe { GetClassNameW(hwnd(window), &mut data) };
    String::from_utf16_lossy(&data[..n.max(0) as usize])
}
pub fn rect(window: isize) -> RECT {
    let mut r = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd(window), &mut r);
    }
    r
}
pub fn window_scale(window: isize) -> f32 {
    if window == 0 {
        return 1.0;
    }
    let dpi = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd(window)) };
    if dpi >= 96 {
        dpi as f32 / 96.0
    } else {
        1.0
    }
}
pub fn contains(r: RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}
unsafe fn gui_thread_info(window: isize) -> Option<GUITHREADINFO> {
    let mut g = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    GetGUIThreadInfo(GetWindowThreadProcessId(hwnd(window), None), &mut g)
        .ok()
        .map(|_| g)
}
pub fn focus(window: isize) -> isize {
    unsafe {
        gui_thread_info(window)
            .filter(|g| GetAncestor(g.hwndFocus, GA_ROOT) == hwnd(window))
            .map_or(0, |g| value(g.hwndFocus))
    }
}
pub fn caret(window: isize) -> RECT {
    unsafe {
        let Some(g) = gui_thread_info(window).filter(|g| !g.hwndCaret.0.is_null()) else {
            return RECT::default();
        };
        let mut p = POINT {
            x: g.rcCaret.left,
            y: g.rcCaret.top,
        };
        let _ = windows::Win32::Graphics::Gdi::ClientToScreen(g.hwndCaret, &mut p);
        RECT {
            left: p.x,
            top: p.y,
            right: p.x + g.rcCaret.right - g.rcCaret.left,
            bottom: p.y + g.rcCaret.bottom - g.rcCaret.top,
        }
    }
}
unsafe fn open_process(pid: u32) -> Option<OwnedHandle> {
    OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
        .ok()
        .map(OwnedHandle)
}
pub fn process(pid: u32) -> Option<(String, u64, PathBuf)> {
    unsafe {
        let (h, mut buf) = (open_process(pid)?, vec![0u16; 32768]);
        let mut n = buf.len() as u32;
        QueryFullProcessImageNameW(h.0, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut n)
            .ok()?;
        let p = PathBuf::from(String::from_utf16_lossy(&buf[..n as usize]));
        Some((
            p.file_stem()?.to_string_lossy().into_owned(),
            process_creation_time(h.0).unwrap_or_default(),
            p,
        ))
    }
}
pub fn process_started_at(pid: u32) -> Option<u64> {
    unsafe { open_process(pid).and_then(|p| process_creation_time(p.0)) }
}
unsafe fn process_creation_time(process: HANDLE) -> Option<u64> {
    let (mut c, mut e, mut k, mut u) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    GetProcessTimes(process, &mut c, &mut e, &mut k, &mut u).ok()?;
    Some(((c.dwHighDateTime as u64) << 32) | c.dwLowDateTime as u64)
}
fn native_edit_class(window: isize) -> bool {
    let c = class(window).to_ascii_lowercase();
    c == "edit"
        || c.starts_with("richedit")
        || c.starts_with("windowsforms10.edit.")
        || c.starts_with("windowsforms10.richedit")
}
pub fn root_window(window: isize) -> isize {
    if window == 0 {
        0
    } else {
        unsafe { value(GetAncestor(hwnd(window), GA_ROOT)) }
    }
}
pub fn native_child(window: isize, child: isize, expected_pid: u32) -> bool {
    child != 0
        && child != window
        && pid(child) == expected_pid
        && unsafe { GetAncestor(hwnd(child), GA_ROOT) == hwnd(window) }
}
pub fn hosted_child(window: isize, child: isize) -> bool {
    child != 0 && child != window && unsafe { GetAncestor(hwnd(child), GA_ROOT) == hwnd(window) }
}
pub fn is_uwp_frame(window: isize) -> bool {
    window != 0 && class(window).eq_ignore_ascii_case("ApplicationFrameWindow")
}
pub fn native_password(window: isize) -> bool {
    window != 0
        && unsafe { GetWindowLongPtrW(hwnd(window), GWL_STYLE) & 0x20 != 0 }
        && native_edit_class(window)
}
pub fn native_edit(window: isize, expected_pid: u32) -> bool {
    pid(window) == expected_pid
        && native_edit_class(window)
        && unsafe { GetWindowLongPtrW(hwnd(window), GWL_STYLE) & (0x800 | 0x20) == 0 }
}
fn message(window: isize, msg: u32, w: usize, l: isize, timeout: u32) -> Option<usize> {
    let (mut out, flags) = (0, SMTO_ABORTIFHUNG | SMTO_BLOCK | SMTO_ERRORONEXIT);
    unsafe {
        (SendMessageTimeoutW(
            hwnd(window),
            msg,
            WPARAM(w),
            LPARAM(l),
            flags,
            timeout,
            Some(&mut out),
        )
        .0 != 0)
            .then_some(out)
    }
}
pub fn read_native(window: isize, expected_pid: u32) -> Option<String> {
    read_native_if(window, expected_pid, &|| true)
}
pub(crate) fn read_native_if(
    window: isize,
    expected_pid: u32,
    permitted: &impl Fn() -> bool,
) -> Option<String> {
    if !native_edit(window, expected_pid) {
        return None;
    }
    let len = message(window, WM_GETTEXTLENGTH, 0, 0, 80)?;
    if len > 1_000_000
        || native_password(window)
        || !permitted()
        || !native_edit(window, expected_pid)
    {
        return None;
    }
    let mut buf = vec![0u16; len + 2];
    let got = message(window, WM_GETTEXT, buf.len(), buf.as_mut_ptr() as isize, 80)?;
    (got < buf.len() - 1
        && got <= 1_000_000
        && message(window, WM_GETTEXTLENGTH, 0, 0, 80)? == got
        && native_edit(window, expected_pid))
    .then(|| String::from_utf16_lossy(&buf[..got]))
}
pub fn write_native(
    window: isize,
    expected_pid: u32,
    expected: &str,
    text: &str,
    permitted: impl Fn() -> bool,
) -> bool {
    read_native_if(window, expected_pid, &permitted).as_deref() == Some(expected) && {
        let text = wide(text);
        permitted()
            && native_edit(window, expected_pid)
            && message(window, WM_SETTEXT, 0, text.as_ptr() as isize, 500).is_some()
    }
}
#[link(name = "imm32")]
unsafe extern "system" {
    fn ImmGetContext(hwnd: isize) -> isize;
    fn ImmReleaseContext(hwnd: isize, context: isize) -> i32;
    fn ImmGetCompositionStringW(
        context: isize,
        index: u32,
        buffer: *mut std::ffi::c_void,
        len: u32,
    ) -> i32;
}
pub fn composing(window: isize) -> bool {
    unsafe {
        let ctx = ImmGetContext(window);
        ctx != 0 && {
            let active = ImmGetCompositionStringW(ctx, 8, std::ptr::null_mut(), 0) > 0;
            ImmReleaseContext(window, ctx);
            active
        }
    }
}
pub fn down(key: u16) -> bool {
    unsafe { GetAsyncKeyState(key as i32) < 0 }
}
pub fn send_ctrl(key: u16) -> bool {
    let keys = [
        (VK_CONTROL.0, false),
        (key, false),
        (key, true),
        (VK_CONTROL.0, true),
    ]
    .map(|(vk, up)| {
        let ki = KEYBDINPUT {
            wVk: VIRTUAL_KEY(vk),
            dwFlags: if up {
                KEYEVENTF_KEYUP
            } else {
                KEYBD_EVENT_FLAGS(0)
            },
            dwExtraInfo: super::tracker::SYNTHETIC_INPUT_TAG,
            ..Default::default()
        };
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 { ki },
        }
    });
    unsafe { SendInput(&keys, size_of::<INPUT>() as i32) == 4 }
}
pub fn released() -> bool {
    let until = Instant::now() + Duration::from_secs(1);
    while [VK_CONTROL.0, VK_MENU.0, 0x5a, VK_SHIFT.0]
        .into_iter()
        .any(down)
    {
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}
pub fn activate(window: isize) -> bool {
    unsafe { valid(window) && SetForegroundWindow(hwnd(window)).as_bool() }
}
pub(super) unsafe fn alloc_wide_global(units: &[u16]) -> windows::core::Result<HGLOBAL> {
    let h = GlobalAlloc(GMEM_MOVEABLE, units.len() * 2)?;
    let ptr = GlobalLock(h);
    if ptr.is_null() {
        let _ = GlobalFree(Some(h));
        return Err(E_OUTOFMEMORY.into());
    }
    std::ptr::copy_nonoverlapping(units.as_ptr(), ptr.cast(), units.len());
    let _ = GlobalUnlock(h);
    Ok(h)
}
pub fn clipboard_seq() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}
pub fn open_clipboard_retry() -> Result<(), String> {
    let mut last_err = String::new();
    for delay_ms in [0u64, 8, 16, 30, 50] {
        if delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(delay_ms));
        }
        match unsafe { OpenClipboard(Some(clipboard_hwnd())) } {
            Ok(()) => return Ok(()),
            Err(e) => last_err = e.to_string(),
        }
    }
    Err(last_err)
}
/// Windows synthesizes additional formats on close and can advance the sequence
/// more than once. Read the final sequence first, then verify ownership. A later
/// copy can no longer be mistaken for ours or be overwritten by restoration.
pub(super) unsafe fn close_published_clipboard() -> Result<u32, String> {
    let owner = GetOpenClipboardWindow().ok();
    CloseClipboard().map_err(|e| e.to_string())?;
    let seq = GetClipboardSequenceNumber();
    if seq == 0 || owner.is_none() || GetClipboardOwner().ok() != owner {
        return Err("剪贴板已变化，已保留最新复制的内容".into());
    }
    SELF_CLIPBOARD_SEQ.store(seq, Release);
    Ok(seq)
}
pub fn copy(text: &str) -> Result<(), String> {
    copy_with_sequence(text).map(|_| ())
}
pub fn copy_with_sequence(text: &str) -> Result<u32, String> {
    let _write = ClipboardWriteGuard::acquire();
    unsafe {
        let open = open_clipboard_retry();
        match open {
            Ok(()) => {
                let r = alloc_wide_global(&wide(text))
                    .map_err(|e| e.to_string())
                    .and_then(|m| {
                        EmptyClipboard()
                            .and_then(|_| SetClipboardData(13, Some(HANDLE(m.0))).map(|_| ()))
                            .map_err(|e| {
                                let _ = GlobalFree(Some(m));
                                e.to_string()
                            })
                    });
                let written = close_published_clipboard();
                r.and(written)
            }
            Err(e) => Err(e),
        }
    }
}
pub enum ClipboardRead {
    Text {
        text: String,
        source_title: String,
        seq: u32,
    },
    SkipSensitive(&'static str),
    NoText,
    SelfOwned,
    Busy(String),
}
pub(super) fn sensitive_clipboard_formats() -> (u32, u32, u32) {
    static FORMATS: OnceLock<(u32, u32, u32)> = OnceLock::new();
    *FORMATS.get_or_init(|| unsafe {
        (
            RegisterClipboardFormatW(PCWSTR(
                wide("ExcludeClipboardContentFromMonitorProcessing").as_ptr(),
            )),
            RegisterClipboardFormatW(PCWSTR(wide("Clipboard Viewer Ignore").as_ptr())),
            RegisterClipboardFormatW(PCWSTR(wide("CanIncludeInClipboardHistory").as_ptr())),
        )
    })
}
pub fn read_clipboard_for_monitor(excluded: impl Fn(&str) -> bool) -> ClipboardRead {
    if SELF_CLIPBOARD_WRITING.load(Acquire) > 0 {
        return ClipboardRead::SelfOwned;
    }
    unsafe {
        let seq = GetClipboardSequenceNumber();
        if seq != 0 && seq == SELF_CLIPBOARD_SEQ.load(Acquire) {
            return ClipboardRead::SelfOwned;
        }
        if IsClipboardFormatAvailable(13).is_err() {
            return ClipboardRead::NoText;
        }
        let owner_hwnd = GetClipboardOwner().ok().map(value).unwrap_or(0);
        let fg_hwnd = foreground();
        let owner_pid = if owner_hwnd != 0 { pid(owner_hwnd) } else { 0 };
        let fg_pid = if fg_hwnd != 0 { pid(fg_hwnd) } else { 0 };
        if owner_pid == std::process::id() {
            return ClipboardRead::SelfOwned;
        }
        let owner_proc = if owner_pid != 0 {
            process(owner_pid).map(|p| p.0)
        } else {
            None
        };
        let fg_proc = if fg_pid != 0 && fg_pid != std::process::id() {
            process(fg_pid).map(|p| p.0)
        } else {
            None
        };
        if owner_proc.as_deref().is_some_and(&excluded) || fg_proc.as_deref().is_some_and(&excluded)
        {
            return ClipboardRead::SkipSensitive("excluded_process");
        }
        if let Err(e) = OpenClipboard(Some(clipboard_hwnd())) {
            return ClipboardRead::Busy(e.to_string());
        }
        let res = (|| {
            let (fmt_exclude, fmt_ignore, fmt_history) = sensitive_clipboard_formats();
            if (fmt_exclude != 0 && IsClipboardFormatAvailable(fmt_exclude).is_ok())
                || (fmt_ignore != 0 && IsClipboardFormatAvailable(fmt_ignore).is_ok())
            {
                return ClipboardRead::SkipSensitive("sensitive_format");
            }
            if fmt_history != 0 && IsClipboardFormatAvailable(fmt_history).is_ok() {
                if let Ok(h) = GetClipboardData(fmt_history) {
                    let mem = HGLOBAL(h.0);
                    let ptr = GlobalLock(mem) as *const u32;
                    let allow = if !ptr.is_null() && GlobalSize(mem) >= 4 {
                        *ptr != 0
                    } else {
                        true
                    };
                    let _ = GlobalUnlock(mem);
                    if !allow {
                        return ClipboardRead::SkipSensitive("history_disallowed");
                    }
                }
            }
            let Ok(h) = GetClipboardData(13) else {
                return ClipboardRead::NoText;
            };
            let mem = HGLOBAL(h.0);
            let ptr = GlobalLock(mem) as *const u16;
            if ptr.is_null() {
                return ClipboardRead::Busy("GlobalLock null".into());
            }
            let max_units = (GlobalSize(mem) / 2).min(1_000_000);
            let mut len = 0usize;
            while len < max_units && *ptr.add(len) != 0 {
                len += 1;
            }
            let text = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
            let _ = GlobalUnlock(mem);
            let src_app = owner_proc.or(fg_proc).unwrap_or_default();
            let src_title = if fg_hwnd != 0 && fg_pid != std::process::id() {
                title(fg_hwnd)
            } else {
                String::new()
            };
            let source_title = match (src_app.is_empty(), src_title.trim().is_empty()) {
                (false, false) => format!("{src_app} · {}", src_title.trim()),
                (false, true) => src_app,
                (true, false) => src_title.trim().to_owned(),
                (true, true) => String::new(),
            };
            ClipboardRead::Text {
                text,
                source_title,
                seq: GetClipboardSequenceNumber(),
            }
        })();
        let _ = CloseClipboard();
        res
    }
}
pub fn read_clipboard() -> Result<String, String> {
    unsafe {
        OpenClipboard(Some(clipboard_hwnd())).map_err(|e| e.to_string())?;
        let res = (|| {
            let h = GetClipboardData(13).map_err(|_| "剪贴板中没有可收藏的文字".to_owned())?;
            let mem = HGLOBAL(h.0);
            let ptr = GlobalLock(mem) as *const u16;
            if ptr.is_null() {
                return Err("无法读取剪贴板内容".into());
            }
            let max_units = GlobalSize(mem) / 2;
            let mut len = 0usize;
            while len < max_units && *ptr.add(len) != 0 {
                len += 1;
            }
            let text = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
            let _ = GlobalUnlock(mem);
            Ok(text)
        })();
        let _ = CloseClipboard();
        res
    }
}
pub fn configure(window: isize, pinned: bool, _desktop: bool) {
    set_ex_style(window, WS_EX_TOOLWINDOW, WS_EX_APPWINDOW);
    unsafe {
        use windows::Win32::Graphics::Dwm::*;
        let h = hwnd(window);
        let corner = DWMWCP_DONOTROUND;
        let _ = DwmSetWindowAttribute(
            h,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&corner as *const DWM_WINDOW_CORNER_PREFERENCE).cast(),
            size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        );
        let border = DWMWA_COLOR_NONE;
        let _ = DwmSetWindowAttribute(
            h,
            DWMWA_BORDER_COLOR,
            (&border as *const u32).cast(),
            size_of::<u32>() as u32,
        );
        let z = if pinned { HWND_TOPMOST } else { HWND_NOTOPMOST };
        let _ = SetWindowPos(
            h,
            Some(z),
            0,
            0,
            0,
            0,
            SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE,
        );
    }
}
pub fn place(window: isize, area: RECT, pinned: bool) {
    let (z, w, h) = (
        if pinned { HWND_TOPMOST } else { HWND_NOTOPMOST },
        area.right - area.left,
        area.bottom - area.top,
    );
    unsafe {
        let _ = SetWindowPos(
            hwnd(window),
            Some(z),
            area.left,
            area.top,
            w,
            h,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
}
pub fn message_box(text: &str, confirm: bool) -> bool {
    let (flags, expected) = if confirm {
        (MB_YESNO | MB_ICONWARNING, IDYES)
    } else {
        (MB_OK | MB_ICONINFORMATION, IDOK)
    };
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(wide(text).as_ptr()),
            PCWSTR(wide("全局撤销").as_ptr()),
            flags,
        ) == expected
    }
}

#[cfg(test)]
mod edit_tests {
    use super::*;
    #[test]
    fn native_password_edit_is_excluded_even_after_runtime_switch() {
        unsafe {
            let edit = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                windows::core::w!("Edit"),
                windows::core::w!("synthetic-only"),
                WS_POPUP,
                0,
                0,
                10,
                10,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let (window, pid) = (value(edit), std::process::id());
            let ordinary = native_edit(window, pid);
            SendMessageW(edit, 0x00cc, Some(WPARAM('*' as usize)), None);
            let (protected, read) = (native_edit(window, pid), read_native(window, pid));
            DestroyWindow(edit).unwrap();
            assert!(ordinary && !protected && read.is_none());
        }
    }

    #[test]
    fn hit_test_respects_concave_ticket_corners() {
        let r = RECT {
            left: 100,
            top: 200,
            right: 416,
            bottom: 624,
        };
        // Inside transparent 11px concave cutouts -> HTNOWHERE
        assert_eq!(hit_test(r, 102, 202, 1.0), HTNOWHERE);
        assert_eq!(hit_test(r, 413, 202, 1.0), HTNOWHERE);
        assert_eq!(hit_test(r, 102, 621, 1.0), HTNOWHERE);
        assert_eq!(hit_test(r, 413, 621, 1.0), HTNOWHERE);
        // Along concave arc rim -> diagonal resize handles
        assert_eq!(hit_test(r, 108, 208, 1.0), HTTOPLEFT);
        assert_eq!(hit_test(r, 407, 208, 1.0), HTTOPRIGHT);
        assert_eq!(hit_test(r, 108, 615, 1.0), HTBOTTOMLEFT);
        assert_eq!(hit_test(r, 407, 615, 1.0), HTBOTTOMRIGHT);
        // Straight borders & client area (close button at x=401, y=203 stays client)
        assert_eq!(hit_test(r, 200, 201, 1.0), HTTOP);
        assert_eq!(hit_test(r, 401, 203, 1.0), HTCLIENT);
        // 200% DPI scales cutout & rim proportionally
        let r2 = RECT {
            left: 0,
            top: 0,
            right: 632,
            bottom: 848,
        };
        assert_eq!(hit_test(r2, 10, 10, 2.0), HTNOWHERE);
        assert_eq!(hit_test(r2, 16, 16, 2.0), HTTOPLEFT);
        assert_eq!(hit_test(r2, 602, 6, 2.0), HTCLIENT);
    }
}
