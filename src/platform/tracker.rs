use super::desktop;
use std::{
    collections::HashSet,
    mem::size_of,
    sync::{
        atomic::{AtomicU16, Ordering::Relaxed},
        Mutex, OnceLock,
    },
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::*,
    Graphics::Gdi::ClientToScreen,
    System::{
        DataExchange::GetOpenClipboardWindow,
        Threading::{AttachThreadInput, GetCurrentThreadId},
    },
    UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};

pub const SYNTHETIC_INPUT_TAG: usize = 0x4755_5053;

static HOTKEY_VK: AtomicU16 = AtomicU16::new(0);

pub fn set_hotkey_vk(vk: u16) {
    HOTKEY_VK.store(vk, Relaxed);
}

fn companion_clipboard_keys() -> &'static Mutex<HashSet<String>> {
    static KEYS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    KEYS.get_or_init(|| {
        let set: HashSet<String> = crate::settings::BUILTIN_CLIPBOARD_PROCESSES
            .into_iter()
            .chain(["1clip"])
            .map(String::from)
            .collect();
        Mutex::new(set)
    })
}

pub fn set_clipboard_processes(keys: HashSet<String>) {
    if let Ok(mut guard) = companion_clipboard_keys().lock() {
        *guard = keys;
    }
}

pub fn is_companion_clipboard_process(proc_name: &str) -> bool {
    let key = crate::core::process_key(proc_name);
    if key.is_empty() {
        return false;
    }
    companion_clipboard_keys()
        .lock()
        .ok()
        .is_some_and(|set| set.contains(&key))
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ExternalTarget {
    pub active_hwnd: isize,
    pub focus_hwnd: isize,
    pub pid: u32,
    pub caret_rect: RECT,
    pub updated_ms: u64,
}

impl ExternalTarget {
    pub fn is_valid(&self) -> bool {
        self.active_hwnd != 0
            && desktop::valid(self.active_hwnd)
            && self.pid != 0
            && self.pid != std::process::id()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasteOutcome {
    Pasted,
    TargetInvalid,
    TargetChanged,
    ClipboardChanged,
    ProtectedTarget,
    FocusFailed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PastePreSendDecision {
    Allow,
    TargetChanged,
    ProtectedTarget,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_pre_send_gate(
    _active_hwnd: isize,
    focus_hwnd: isize,
    expected_clip_seq: u32,
    mut is_target_valid: impl FnMut() -> bool,
    mut is_fg_matching: impl FnMut() -> bool,
    mut read_focus: impl FnMut() -> isize,
    mut read_clip_seq: impl FnMut() -> u32,
    mut is_native_password: impl FnMut(isize) -> bool,
    mut verify_before_send: impl FnMut(isize) -> PastePreSendDecision,
    mut post_verify_fast: impl FnMut(isize) -> PastePreSendDecision,
) -> Option<PasteOutcome> {
    // 1. Fast pre-check before any optional target verification.
    let pre_valid = is_target_valid();
    let pre_fg = is_fg_matching();
    let pre_focus = read_focus();
    let pre_clip_seq = read_clip_seq();
    let pre_pw = (pre_focus != 0 && is_native_password(pre_focus))
        || (focus_hwnd != 0 && is_native_password(focus_hwnd));
    let pre_fast = if pre_valid && pre_fg && !pre_pw {
        post_verify_fast(pre_focus)
    } else {
        PastePreSendDecision::Allow
    };
    if let Some(blocked) = evaluate_pre_send_checks(
        pre_valid,
        pre_fg,
        expected_clip_seq,
        pre_clip_seq,
        focus_hwnd,
        pre_focus,
        pre_pw,
        pre_fast,
    ) {
        return Some(blocked);
    }

    // 2. Run optional target verification. Snapshot paste uses
    // the saved HWND/focus/clipboard snapshot and supplies a fast-only check.
    let extra = verify_before_send(pre_focus);
    if extra != PastePreSendDecision::Allow {
        return evaluate_pre_send_checks(
            pre_valid,
            pre_fg,
            expected_clip_seq,
            pre_clip_seq,
            focus_hwnd,
            pre_focus,
            pre_pw,
            extra,
        );
    }

    // 3. Re-read ALL live fast signals AFTER slow verification, immediately adjacent to SendInput.
    let post_valid = is_target_valid();
    let post_fg = is_fg_matching();
    let post_focus = read_focus();
    let post_clip_seq = read_clip_seq();
    let post_pw = (post_focus != 0 && is_native_password(post_focus))
        || (focus_hwnd != 0 && is_native_password(focus_hwnd));
    let post_fast = if post_valid && post_fg && !post_pw {
        post_verify_fast(post_focus)
    } else {
        PastePreSendDecision::Allow
    };
    if let Some(blocked) = evaluate_pre_send_checks(
        post_valid,
        post_fg,
        expected_clip_seq,
        post_clip_seq,
        focus_hwnd,
        post_focus,
        post_pw,
        post_fast,
    ) {
        return Some(blocked);
    }
    if pre_focus != 0 && post_focus != 0 && post_focus != pre_focus {
        return Some(PasteOutcome::TargetChanged);
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_pre_send_checks(
    target_valid: bool,
    fg_matches: bool,
    expected_clip_seq: u32,
    current_clip_seq: u32,
    expected_focus_hwnd: isize,
    current_focus_hwnd: isize,
    native_password: bool,
    extra: PastePreSendDecision,
) -> Option<PasteOutcome> {
    if !target_valid {
        return Some(PasteOutcome::TargetInvalid);
    }
    if !fg_matches {
        return Some(PasteOutcome::FocusFailed);
    }
    if expected_clip_seq != 0 && current_clip_seq != expected_clip_seq {
        return Some(PasteOutcome::ClipboardChanged);
    }
    if expected_focus_hwnd != 0
        && (current_focus_hwnd == 0 || current_focus_hwnd != expected_focus_hwnd)
    {
        return Some(PasteOutcome::TargetChanged);
    }
    if native_password {
        return Some(PasteOutcome::ProtectedTarget);
    }
    match extra {
        PastePreSendDecision::Allow => None,
        PastePreSendDecision::TargetChanged => Some(PasteOutcome::TargetChanged),
        PastePreSendDecision::ProtectedTarget => Some(PasteOutcome::ProtectedTarget),
    }
}

pub struct ExternalWindowTracker {
    snapshot: Mutex<ExternalTarget>,
}

pub(crate) fn is_shell_tray_class(class_name: &str) -> bool {
    class_name.eq_ignore_ascii_case("Shell_TrayWnd")
        || class_name.eq_ignore_ascii_case("Shell_SecondaryTrayWnd")
        || class_name.eq_ignore_ascii_case("NotifyIconOverflowWindow")
        || class_name.eq_ignore_ascii_case("TrayNotifyWnd")
        || class_name.eq_ignore_ascii_case("TopLevelWindowForOverflowXamlIsland")
        || class_name.eq_ignore_ascii_case("QPasteClass")
        || class_name.eq_ignore_ascii_case("IME")
        || class_name.eq_ignore_ascii_case("MSCTFIME UI")
}

pub fn is_non_activating_overlay_window(window: isize) -> bool {
    if window == 0 || !desktop::valid(window) {
        return false;
    }
    let ex = unsafe { GetWindowLongW(desktop::hwnd(window), GWL_EXSTYLE) as u32 };
    (ex & (WS_EX_NOACTIVATE.0 | WS_EX_TRANSPARENT.0)) != 0
}

pub fn is_auxiliary_or_overlay_window(window: isize) -> bool {
    if window == 0 || !desktop::valid(window) {
        return true;
    }
    let root = desktop::root_window(window);
    let check_root = if root != 0 && desktop::valid(root) {
        root
    } else {
        window
    };
    if is_shell_tray_window(window) || (check_root != window && is_shell_tray_window(check_root)) {
        return true;
    }
    if is_non_activating_overlay_window(window)
        || (check_root != window && is_non_activating_overlay_window(check_root))
    {
        return true;
    }
    let pid = desktop::pid(check_root);
    if pid == 0 || pid == std::process::id() {
        return true;
    }
    if let Some((proc_name, _, _)) = desktop::process(pid) {
        let key = crate::core::process_key(&proc_name);
        if key == "textinputhost" || is_companion_clipboard_process(&key) {
            return true;
        }
    }
    false
}

pub fn is_shell_tray_window(window: isize) -> bool {
    let mut cur = window;
    for _ in 0..32 {
        if cur == 0 {
            break;
        }
        if is_shell_tray_class(&desktop::class(cur)) {
            return true;
        }
        let next = unsafe {
            GetParent(desktop::hwnd(cur))
                .ok()
                .map(desktop::value)
                .unwrap_or(0)
        };
        if next == 0 || next == cur {
            break;
        }
        cur = next;
    }
    false
}

impl ExternalWindowTracker {
    pub fn new() -> Self {
        Self {
            snapshot: Mutex::new(ExternalTarget::default()),
        }
    }

    pub fn track_foreground(&self) -> bool {
        self.track_window(desktop::foreground())
    }

    pub fn track_window(&self, raw_hwnd: isize) -> bool {
        if raw_hwnd == 0 || !desktop::valid(raw_hwnd) {
            return false;
        }
        let root = desktop::root_window(raw_hwnd);
        let active_hwnd = if root != 0 && desktop::valid(root) {
            root
        } else {
            raw_hwnd
        };
        if active_hwnd == 0 || !desktop::valid(active_hwnd) {
            return false;
        }
        let own_pid = std::process::id();
        let mut win_pid = 0u32;
        let tid =
            unsafe { GetWindowThreadProcessId(desktop::hwnd(active_hwnd), Some(&mut win_pid)) };
        if tid == 0 || win_pid == 0 || win_pid == own_pid {
            return false;
        }
        if raw_hwnd != active_hwnd && desktop::pid(raw_hwnd) == own_pid {
            return false;
        }
        if is_auxiliary_or_overlay_window(raw_hwnd)
            || (active_hwnd != raw_hwnd && is_auxiliary_or_overlay_window(active_hwnd))
        {
            return false;
        }

        let (focus_hwnd, caret_rect) = unsafe {
            let mut gti = GUITHREADINFO {
                cbSize: size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            if GetGUIThreadInfo(tid, &mut gti).is_ok() {
                let raw_focus = desktop::value(gti.hwndFocus);
                let focus = if raw_focus != 0 && desktop::valid(raw_focus) {
                    raw_focus
                } else {
                    0
                };
                let caret = if !gti.hwndCaret.0.is_null() {
                    let mut p = POINT {
                        x: gti.rcCaret.left,
                        y: gti.rcCaret.top,
                    };
                    if ClientToScreen(gti.hwndCaret, &mut p).as_bool() {
                        RECT {
                            left: p.x,
                            top: p.y,
                            right: p.x + (gti.rcCaret.right - gti.rcCaret.left),
                            bottom: p.y + (gti.rcCaret.bottom - gti.rcCaret.top),
                        }
                    } else {
                        RECT::default()
                    }
                } else {
                    RECT::default()
                };
                (focus, caret)
            } else {
                (active_hwnd, RECT::default())
            }
        };

        let snap = ExternalTarget {
            active_hwnd,
            focus_hwnd,
            pid: win_pid,
            caret_rect,
            updated_ms: desktop::millis(),
        };
        if let Ok(mut guard) = self.snapshot.lock() {
            *guard = snap;
            true
        } else {
            false
        }
    }

    pub fn last_target(&self) -> ExternalTarget {
        let Ok(guard) = self.snapshot.lock() else {
            return ExternalTarget::default();
        };
        let mut snap = *guard;
        drop(guard);
        if snap.active_hwnd == 0
            || !desktop::valid(snap.active_hwnd)
            || is_auxiliary_or_overlay_window(snap.active_hwnd)
        {
            return ExternalTarget::default();
        }
        let actual_pid = desktop::pid(snap.active_hwnd);
        if actual_pid == 0 || actual_pid == std::process::id() {
            return ExternalTarget::default();
        }
        snap.pid = actual_pid;
        if snap.focus_hwnd != 0 && !desktop::valid(snap.focus_hwnd) {
            snap.focus_hwnd = 0;
        }
        snap
    }

    pub fn activate_and_paste(&self, active_hwnd: isize, focus_hwnd: isize) -> PasteOutcome {
        activate_and_paste(active_hwnd, focus_hwnd)
    }
}

impl Default for ExternalWindowTracker {
    fn default() -> Self {
        Self::new()
    }
}

pub fn global() -> &'static ExternalWindowTracker {
    static TRACKER: OnceLock<ExternalWindowTracker> = OnceLock::new();
    TRACKER.get_or_init(ExternalWindowTracker::new)
}

pub fn track_foreground() -> bool {
    global().track_foreground()
}

pub fn track_window(hwnd: isize) -> bool {
    global().track_window(hwnd)
}

pub fn last_target() -> ExternalTarget {
    global().last_target()
}

pub fn activate_and_paste(active_hwnd: isize, focus_hwnd: isize) -> PasteOutcome {
    activate_and_paste_checked(active_hwnd, focus_hwnd, 0, |_| PastePreSendDecision::Allow)
}

pub fn activate_and_paste_checked(
    active_hwnd: isize,
    focus_hwnd: isize,
    expected_clip_seq: u32,
    verify_before_send: impl FnMut(isize) -> PastePreSendDecision,
) -> PasteOutcome {
    activate_and_paste_verified(
        active_hwnd,
        focus_hwnd,
        expected_clip_seq,
        verify_before_send,
        |_| PastePreSendDecision::Allow,
    )
}

pub fn activate_and_paste_verified(
    active_hwnd: isize,
    focus_hwnd: isize,
    expected_clip_seq: u32,
    verify_before_send: impl FnMut(isize) -> PastePreSendDecision,
    post_verify_fast: impl FnMut(isize) -> PastePreSendDecision,
) -> PasteOutcome {
    if active_hwnd == 0 || !desktop::valid(active_hwnd) {
        return PasteOutcome::TargetInvalid;
    }
    let active_h = desktop::hwnd(active_hwnd);
    unsafe {
        let mut switched_fg = false;
        if desktop::foreground() != active_hwnd {
            switched_fg = true;
            if IsIconic(active_h).as_bool() {
                let _ = ShowWindow(active_h, SW_RESTORE);
            }

            let mut old_timeout = 0u32;
            let saved_timeout = SystemParametersInfoW(
                SPI_GETFOREGROUNDLOCKTIMEOUT,
                0,
                Some((&mut old_timeout as *mut u32).cast()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
            .is_ok();
            let _ = SystemParametersInfoW(
                SPI_SETFOREGROUNDLOCKTIMEOUT,
                0,
                None,
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            );

            let cur_tid = GetCurrentThreadId();
            let fg_now = desktop::foreground();
            let fg_tid = if fg_now != 0 {
                GetWindowThreadProcessId(desktop::hwnd(fg_now), None)
            } else {
                0
            };
            let target_tid = GetWindowThreadProcessId(active_h, None);

            let attached_cur_fg = cur_tid != 0
                && fg_tid != 0
                && cur_tid != fg_tid
                && AttachThreadInput(cur_tid, fg_tid, true).as_bool();
            let attached_cur_target = cur_tid != 0
                && target_tid != 0
                && cur_tid != target_tid
                && AttachThreadInput(cur_tid, target_tid, true).as_bool();
            let attached_fg_target = fg_tid != 0
                && target_tid != 0
                && fg_tid != target_tid
                && fg_tid != cur_tid
                && target_tid != cur_tid
                && AttachThreadInput(fg_tid, target_tid, true).as_bool();

            let _ = BringWindowToTop(active_h);
            let _ = SetForegroundWindow(active_h);

            if focus_hwnd != 0
                && focus_hwnd != active_hwnd
                && desktop::valid(focus_hwnd)
                && target_tid != 0
                && GetWindowThreadProcessId(desktop::hwnd(focus_hwnd), None) == target_tid
            {
                let _ = SetFocus(Some(desktop::hwnd(focus_hwnd)));
            }

            if attached_fg_target {
                let _ = AttachThreadInput(fg_tid, target_tid, false);
            }
            if attached_cur_target {
                let _ = AttachThreadInput(cur_tid, target_tid, false);
            }
            if attached_cur_fg {
                let _ = AttachThreadInput(cur_tid, fg_tid, false);
            }
            if saved_timeout {
                let restore_ptr = if old_timeout == 0 {
                    None
                } else {
                    Some(old_timeout as usize as *mut std::ffi::c_void)
                };
                let _ = SystemParametersInfoW(
                    SPI_SETFOREGROUNDLOCKTIMEOUT,
                    0,
                    restore_ptr,
                    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
                );
            }

            let deadline = Instant::now() + Duration::from_millis(120);
            while desktop::foreground() != active_hwnd && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        if desktop::foreground() != active_hwnd {
            return PasteOutcome::FocusFailed;
        }
        if switched_fg {
            // Allow Chromium / Electron / Qt UI threads to finish WM_ACTIVATE child focus restoration.
            std::thread::sleep(Duration::from_millis(24));
        }

        release_held_modifiers();
        std::thread::sleep(Duration::from_millis(68));
        let clip_deadline = Instant::now() + Duration::from_millis(120);
        while GetOpenClipboardWindow().is_ok_and(|h| !h.is_invalid() && !h.0.is_null())
            && Instant::now() < clip_deadline
        {
            std::thread::sleep(Duration::from_millis(4));
        }

        // Re-verify target window, child focus, clipboard sequence, and protection AFTER all waits,
        // immediately before injecting Ctrl+V.
        if let Some(blocked) = run_pre_send_gate(
            active_hwnd,
            focus_hwnd,
            expected_clip_seq,
            || desktop::valid(active_hwnd) && !is_auxiliary_or_overlay_window(active_hwnd),
            || desktop::foreground() == active_hwnd,
            || desktop::focus(active_hwnd),
            desktop::clipboard_seq,
            desktop::native_password,
            verify_before_send,
            post_verify_fast,
        ) {
            return blocked;
        }

        let keys = [
            key_input(VK_CONTROL.0, false, false),
            key_input(b'V' as u16, false, false),
            key_input(b'V' as u16, true, false),
            key_input(VK_CONTROL.0, true, false),
        ];
        let sent = SendInput(&keys, size_of::<INPUT>() as i32) == 4;
        if sent && desktop::foreground() == active_hwnd {
            PasteOutcome::Pasted
        } else {
            PasteOutcome::FocusFailed
        }
    }
}

pub(super) fn mask_outlook_alt() {
    // 0xE8 is unassigned on Windows. Mark the chord without typing a character,
    // releasing the user's Alt, or sending a command such as Escape to the dialog.
    const VK_UNASSIGNED: u16 = 0xe8;
    let keys = [false, true].map(|up| key_input(VK_UNASSIGNED, up, false));
    unsafe {
        SendInput(&keys, size_of::<INPUT>() as i32);
    }
}

fn key_input(vk: u16, up: bool, extended: bool) -> INPUT {
    let mut flags = if up {
        KEYEVENTF_KEYUP
    } else {
        KEYBD_EVENT_FLAGS(0)
    };
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) as u16 };
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: scan,
                dwFlags: flags,
                dwExtraInfo: SYNTHETIC_INPUT_TAG,
                ..Default::default()
            },
        },
    }
}

unsafe fn release_held_modifiers() {
    const MODS: &[(u16, bool)] = &[
        (VK_LCONTROL.0, false),
        (VK_RCONTROL.0, true),
        (VK_CONTROL.0, false),
        (VK_LSHIFT.0, false),
        (VK_RSHIFT.0, false),
        (VK_SHIFT.0, false),
        (VK_LMENU.0, false),
        (VK_RMENU.0, true),
        (VK_MENU.0, false),
        (VK_LWIN.0, true),
        (VK_RWIN.0, true),
    ];
    let mut ups = Vec::with_capacity(12);
    let hk = HOTKEY_VK.load(Relaxed);
    if hk != 0 && !MODS.iter().any(|(k, _)| *k == hk) && is_key_down(hk) {
        ups.push(key_input(hk, true, false));
    }
    for &(vk, ext) in MODS {
        if is_key_down(vk) {
            ups.push(key_input(vk, true, ext));
        }
    }
    if !ups.is_empty() {
        let _ = SendInput(&ups, size_of::<INPUT>() as i32);
    }
}

unsafe fn is_key_down(vk: u16) -> bool {
    GetAsyncKeyState(vk as i32) < 0 || GetKeyState(vk as i32) < 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_tray_classes_are_rejected_case_insensitively() {
        assert!(is_shell_tray_class("Shell_TrayWnd"));
        assert!(is_shell_tray_class("shell_traywnd"));
        assert!(is_shell_tray_class("NotifyIconOverflowWindow"));
        assert!(is_shell_tray_class("TrayNotifyWnd"));
        assert!(is_shell_tray_class("TopLevelWindowForOverflowXamlIsland"));
        assert!(is_shell_tray_class("QPasteClass"));
        assert!(!is_shell_tray_class("Notepad"));
        assert!(is_companion_clipboard_process("CopyQ.exe"));
        assert!(is_companion_clipboard_process("CopyQ"));
        assert!(!is_companion_clipboard_process("Antigravity.exe"));
        unsafe {
            let noact = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                windows::core::w!("Static"),
                windows::core::w!("overlay-test"),
                WS_POPUP,
                0,
                0,
                16,
                16,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            assert!(is_non_activating_overlay_window(desktop::value(noact)));
            assert!(is_auxiliary_or_overlay_window(desktop::value(noact)));
            DestroyWindow(noact).unwrap();
        }
    }

    #[test]
    fn tracker_ignores_invalid_and_own_process_windows() {
        let tracker = ExternalWindowTracker::new();
        assert!(!tracker.track_window(0));
        assert!(!tracker.track_window(-1));
        unsafe {
            let own = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                windows::core::w!("Static"),
                windows::core::w!("own-test"),
                WS_POPUP,
                0,
                0,
                16,
                16,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            assert!(!tracker.track_window(desktop::value(own)));
            assert_eq!(tracker.last_target().active_hwnd, 0);
            DestroyWindow(own).unwrap();
        }
        assert_eq!(activate_and_paste(0, 0), PasteOutcome::TargetInvalid);
    }

    #[test]
    fn stage3_pre_send_checks_block_target_focus_clipboard_and_password_changes() {
        // 1. All intact (same window, same focus, same clipboard seq, non-password) -> Allow (None)
        assert_eq!(
            evaluate_pre_send_checks(
                true,
                true,
                100,
                100,
                0x11,
                0x11,
                false,
                PastePreSendDecision::Allow
            ),
            None
        );
        // 2. Empty/non-UIA/terminal window with no child focus HWND (0) -> Allow
        assert_eq!(
            evaluate_pre_send_checks(
                true,
                true,
                100,
                100,
                0,
                0,
                false,
                PastePreSendDecision::Allow
            ),
            None
        );
        // 3. Same window but switched child focus HWND -> TargetChanged
        assert_eq!(
            evaluate_pre_send_checks(
                true,
                true,
                100,
                100,
                0x11,
                0x22,
                false,
                PastePreSendDecision::Allow
            ),
            Some(PasteOutcome::TargetChanged)
        );
        assert_eq!(
            evaluate_pre_send_checks(
                true,
                true,
                100,
                100,
                0x11,
                0,
                false,
                PastePreSendDecision::Allow
            ),
            Some(PasteOutcome::TargetChanged)
        );
        // 4. Another app overwrote clipboard during wait -> ClipboardChanged
        assert_eq!(
            evaluate_pre_send_checks(
                true,
                true,
                100,
                101,
                0x11,
                0x11,
                false,
                PastePreSendDecision::Allow
            ),
            Some(PasteOutcome::ClipboardChanged)
        );
        // 5. Switched to native password field -> ProtectedTarget
        assert_eq!(
            evaluate_pre_send_checks(
                true,
                true,
                100,
                100,
                0x11,
                0x11,
                true,
                PastePreSendDecision::Allow
            ),
            Some(PasteOutcome::ProtectedTarget)
        );
        // 6. UIA reports control changed or protected -> blocked
        assert_eq!(
            evaluate_pre_send_checks(
                true,
                true,
                100,
                100,
                0,
                0,
                false,
                PastePreSendDecision::TargetChanged
            ),
            Some(PasteOutcome::TargetChanged)
        );
        assert_eq!(
            evaluate_pre_send_checks(
                true,
                true,
                100,
                100,
                0,
                0,
                false,
                PastePreSendDecision::ProtectedTarget
            ),
            Some(PasteOutcome::ProtectedTarget)
        );
        // 7. Foreground moved to another window -> FocusFailed; target window destroyed -> TargetInvalid
        assert_eq!(
            evaluate_pre_send_checks(
                true,
                false,
                100,
                100,
                0x11,
                0x11,
                false,
                PastePreSendDecision::Allow
            ),
            Some(PasteOutcome::FocusFailed)
        );
        assert_eq!(
            evaluate_pre_send_checks(
                false,
                true,
                100,
                100,
                0x11,
                0x11,
                false,
                PastePreSendDecision::Allow
            ),
            Some(PasteOutcome::TargetInvalid)
        );
    }

    #[test]
    fn reaudit_10_pre_send_rechecks_after_slow_verify_callback() {
        use std::cell::Cell;
        // 1. Clipboard sequence changes DURING slow UIA verify -> must block as ClipboardChanged!
        let seq = Cell::new(200u32);
        let focus = Cell::new(7isize);
        let fg = Cell::new(true);
        let valid = Cell::new(true);
        let lock_pending = Cell::new(false);
        let res_seq = run_pre_send_gate(
            1,
            7,
            200,
            || valid.get(),
            || fg.get(),
            || focus.get(),
            || seq.get(),
            |_| false,
            |_| {
                seq.set(201);
                PastePreSendDecision::Allow
            },
            |_| {
                if lock_pending.get() {
                    PastePreSendDecision::ProtectedTarget
                } else {
                    PastePreSendDecision::Allow
                }
            },
        );
        assert_eq!(
            res_seq,
            Some(PasteOutcome::ClipboardChanged),
            "clipboard seq change during slow verify must block send"
        );

        // 2. Child focus changes DURING slow UIA verify -> must block as TargetChanged!
        seq.set(200);
        focus.set(7);
        let res_focus = run_pre_send_gate(
            1,
            7,
            200,
            || valid.get(),
            || fg.get(),
            || focus.get(),
            || seq.get(),
            |_| false,
            |_| {
                focus.set(8);
                PastePreSendDecision::Allow
            },
            |_| PastePreSendDecision::Allow,
        );
        assert_eq!(
            res_focus,
            Some(PasteOutcome::TargetChanged),
            "focus change during slow verify must block send"
        );

        // 3. Foreground moves away DURING slow UIA verify -> must block as FocusFailed!
        focus.set(7);
        fg.set(true);
        let res_fg = run_pre_send_gate(
            1,
            7,
            200,
            || valid.get(),
            || fg.get(),
            || focus.get(),
            || seq.get(),
            |_| false,
            |_| {
                fg.set(false);
                PastePreSendDecision::Allow
            },
            |_| PastePreSendDecision::Allow,
        );
        assert_eq!(
            res_fg,
            Some(PasteOutcome::FocusFailed),
            "foreground change during slow verify must block send"
        );

        // 4. Target window closes DURING slow UIA verify -> must block as TargetInvalid!
        fg.set(true);
        valid.set(true);
        let res_closed = run_pre_send_gate(
            1,
            7,
            200,
            || valid.get(),
            || fg.get(),
            || focus.get(),
            || seq.get(),
            |_| false,
            |_| {
                valid.set(false);
                PastePreSendDecision::Allow
            },
            |_| PastePreSendDecision::Allow,
        );
        assert_eq!(
            res_closed,
            Some(PasteOutcome::TargetInvalid),
            "window close during slow verify must block send"
        );

        // 5. System/manual lock arrives DURING slow UIA verify -> must block as ProtectedTarget!
        valid.set(true);
        lock_pending.set(false);
        let res_lock = run_pre_send_gate(
            1,
            7,
            200,
            || valid.get(),
            || fg.get(),
            || focus.get(),
            || seq.get(),
            |_| false,
            |_| {
                lock_pending.set(true);
                PastePreSendDecision::Allow
            },
            |_| {
                if lock_pending.get() {
                    PastePreSendDecision::ProtectedTarget
                } else {
                    PastePreSendDecision::Allow
                }
            },
        );
        assert_eq!(
            res_lock,
            Some(PasteOutcome::ProtectedTarget),
            "pending lock during slow verify must cancel send"
        );

        // 6. Control case: nothing changed -> Allow (None)
        lock_pending.set(false);
        let res_ok = run_pre_send_gate(
            1,
            7,
            200,
            || valid.get(),
            || fg.get(),
            || focus.get(),
            || seq.get(),
            |_| false,
            |_| PastePreSendDecision::Allow,
            |_| PastePreSendDecision::Allow,
        );
        assert_eq!(res_ok, None, "unchanged valid target must allow send");
    }
}
