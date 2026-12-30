use global_undo::{
    backend::{Backend, Command},
    core::{self, store::Store, Chain, Snapshot},
    platform::{
        desktop as d,
        fixture::{SYNTHETIC_NATIVE_SECRET, SYNTHETIC_UIA_SECRET},
        signals::UiEvent,
    },
};
use std::{
    fs,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command as Process, Stdio},
    sync::atomic::Ordering::Relaxed,
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::{w, BOOL},
    Win32::{
        Foundation::*,
        System::{Com::*, DataExchange::*, Memory::GMEM_MOVEABLE, Ole::*},
        UI::{Accessibility::*, HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
};

#[derive(serde::Deserialize)]
struct FixtureInfo {
    window: isize,
    edit: isize,
    native_password: isize,
    provider_password: isize,
    pid: u32,
}
struct ChildGuard(Child, Option<(isize, u32)>);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some((win, _)) = self.1.filter(|&(w, p)| d::pid(w) == p) {
            unsafe {
                let _ = PostMessageW(Some(d::hwnd(win)), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            let until = Instant::now() + Duration::from_secs(2);
            while self.0.try_wait().ok().flatten().is_none() && Instant::now() < until {
                thread::sleep(Duration::from_millis(20));
            }
        }
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}
#[allow(dead_code)]
struct Fixture(ChildGuard, FixtureInfo);
fn spawn_fixture(info: &Path) -> Fixture {
    let child = Process::new(env!("CARGO_BIN_EXE_global-undo"))
        .args(["--fixture", info.to_str().unwrap()])
        .creation_flags(0x08000000)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut parsed = None;
    wait(
        || {
            parsed = fs::read(info)
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok());
            parsed.is_some()
        },
        "fixture ready",
    );
    let info: FixtureInfo = parsed.unwrap();
    assert_eq!(child.id(), info.pid);
    Fixture(ChildGuard(child, Some((info.window, info.pid))), info)
}

struct DpiAwareness(DPI_AWARENESS_CONTEXT);
impl DpiAwareness {
    fn per_monitor() -> Self {
        let prior =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        assert!(!prior.0.is_null());
        Self(prior)
    }
}
impl Drop for DpiAwareness {
    fn drop(&mut self) {
        unsafe {
            SetThreadDpiAwarenessContext(self.0);
        }
    }
}
fn send_inputs(inputs: &[INPUT]) {
    assert_eq!(
        unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) },
        inputs.len() as u32
    );
}
fn mouse_input(flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}
struct HeldMouseButton(bool);
impl HeldMouseButton {
    fn left_down() -> Self {
        assert!(!d::down(VK_LBUTTON.0));
        send_inputs(&[mouse_input(MOUSEEVENTF_LEFTDOWN)]);
        Self(true)
    }
    fn release(mut self) {
        send_inputs(&[mouse_input(MOUSEEVENTF_LEFTUP)]);
        self.0 = false;
    }
}
impl Drop for HeldMouseButton {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                SendInput(
                    &[mouse_input(MOUSEEVENTF_LEFTUP)],
                    std::mem::size_of::<INPUT>() as i32,
                );
            }
        }
    }
}
struct DesktopRestore {
    foreground: isize,
    cursor: POINT,
}
impl DesktopRestore {
    fn new(foreground: isize) -> Self {
        let mut cursor = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut cursor);
        }
        Self { foreground, cursor }
    }
}
impl Drop for DesktopRestore {
    fn drop(&mut self) {
        unsafe {
            let _ = SetCursorPos(self.cursor.x, self.cursor.y);
        }
        if d::valid(self.foreground) {
            d::activate(self.foreground);
        }
    }
}
struct CaptureMetrics(PathBuf);
impl Drop for CaptureMetrics {
    fn drop(&mut self) {
        if let Ok(b) = global_undo::metrics::diagnostics() {
            let _ = fs::write(self.0.join("metrics.json"), b);
        }
    }
}
struct ClipboardAccess;
impl Drop for ClipboardAccess {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}
struct ClipboardFormat {
    id: u32,
    data: HANDLE,
}
impl Drop for ClipboardFormat {
    fn drop(&mut self) {
        if self.data.is_invalid() {
            return;
        }
        let tymed = match CLIPBOARD_FORMAT(self.id as u16) {
            CF_BITMAP | CF_DSPBITMAP | CF_PALETTE => TYMED_GDI,
            CF_METAFILEPICT | CF_DSPMETAFILEPICT => TYMED_MFPICT,
            CF_ENHMETAFILE | CF_DSPENHMETAFILE => TYMED_ENHMF,
            _ => TYMED_HGLOBAL,
        };
        unsafe {
            ReleaseStgMedium(&mut STGMEDIUM {
                tymed: tymed.0 as u32,
                u: STGMEDIUM_0 {
                    hGlobal: HGLOBAL(self.data.0),
                },
                ..Default::default()
            });
        }
    }
}
struct ClipboardRestore {
    owner_pid: u32,
    formats: Vec<ClipboardFormat>,
    pending: bool,
}
unsafe fn open_clipboard_with_retry(owner: Option<HWND>) -> Result<(), String> {
    let mut err = String::new();
    for delay_ms in [0u64, 10, 20, 35, 60] {
        if delay_ms > 0 {
            thread::sleep(Duration::from_millis(delay_ms));
        }
        match OpenClipboard(owner) {
            Ok(()) => return Ok(()),
            Err(e) => err = e.to_string(),
        }
    }
    Err(err)
}
impl ClipboardRestore {
    fn capture(owner_pid: u32) -> Result<Self, String> {
        unsafe {
            open_clipboard_with_retry(None)?;
            let _access = ClipboardAccess;
            let (mut copied, mut format) = (
                Self {
                    owner_pid,
                    formats: Vec::new(),
                    pending: false,
                },
                0,
            );
            loop {
                SetLastError(ERROR_SUCCESS);
                format = EnumClipboardFormats(format);
                if format == 0 {
                    if GetLastError() != ERROR_SUCCESS {
                        return Err("Could not enumerate clipboard formats".into());
                    }
                    copied.pending = true;
                    return Ok(copied);
                }
                if format == 0x80 || (0x0200..=0x03ff).contains(&format) {
                    return Err(
                        "Clipboard has an owner-dependent format; test did not write it".into(),
                    );
                }
                let raw = GetClipboardData(format).map_err(|e| e.to_string())?;
                let data = OleDuplicateData(raw, CLIPBOARD_FORMAT(format as u16), GMEM_MOVEABLE);
                if data.is_invalid() {
                    return Err(format!("Could not duplicate clipboard format {format}"));
                }
                copied.formats.push(ClipboardFormat { id: format, data });
            }
        }
    }
    fn restore(&mut self) -> Result<bool, String> {
        if !self.pending {
            return Ok(false);
        }
        unsafe {
            let Some(owner) = GetClipboardOwner()
                .ok()
                .filter(|&o| d::pid(d::value(o)) == self.owner_pid)
            else {
                self.pending = false;
                return Ok(false);
            };
            open_clipboard_with_retry(Some(owner))?;
            let _access = ClipboardAccess;
            if GetClipboardOwner().ok() != Some(owner) {
                self.pending = false;
                return Ok(false);
            }
            EmptyClipboard().map_err(|e| e.to_string())?;
            self.pending = false;
            for f in &mut self.formats {
                SetClipboardData(f.id, Some(f.data)).map_err(|e| e.to_string())?;
                f.data = HANDLE::default();
            }
            Ok(true)
        }
    }
}
impl Drop for ClipboardRestore {
    fn drop(&mut self) {
        if let Err(e) = self.restore() {
            eprintln!("Clipboard restore failed: {e}");
        }
    }
}

fn test_dir(sub: Option<&str>) -> PathBuf {
    let base = std::env::var_os("GLOBALUNDO_CAPTURE_ARTIFACTS")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join(format!("globalundo-capture-{}", core::id())));
    let dir = sub.map_or(base.clone(), |name| base.join(name));
    fs::create_dir_all(&dir).unwrap();
    dir
}
fn wait(f: impl FnMut() -> bool, label: &str) {
    wait_for(Duration::from_secs(12), f, label);
}
fn wait_for(timeout: Duration, mut f: impl FnMut() -> bool, label: &str) {
    let until = Instant::now() + timeout;
    while !f() {
        assert!(Instant::now() < until, "timed out: {label}");
        thread::sleep(Duration::from_millis(25));
    }
}
fn send_msg(win: isize, msg: u32, w: usize, l: isize) -> isize {
    unsafe { SendMessageW(d::hwnd(win), msg, Some(WPARAM(w)), Some(LPARAM(l))).0 }
}
fn set(window: isize, text: &str) {
    assert!(d::valid(window));
    send_msg(window, WM_SETTEXT, 0, d::wide(text).as_ptr() as isize);
}
fn send_chord(keys: &[VIRTUAL_KEY]) {
    let inputs: Vec<_> = keys
        .iter()
        .map(|&k| (k, false))
        .chain(keys.iter().rev().map(|&k| (k, true)))
        .map(|(vk, up)| {
            let ki = KEYBDINPUT {
                wVk: vk,
                dwFlags: if up {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS(0)
                },
                ..Default::default()
            };
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 { ki },
            }
        })
        .collect();
    send_inputs(&inputs);
}
fn move_cursor(point: POINT, expected_pid: u32) {
    unsafe {
        assert_eq!(
            d::pid(d::value(WindowFromPoint(point))),
            expected_pid,
            "cursor outside fixture"
        );
        SetCursorPos(point.x, point.y).unwrap();
    }
}
fn activate_fixture(fixture: &Fixture) {
    let _dpi = DpiAwareness::per_monitor();
    unsafe {
        let _ = SetWindowPos(
            d::hwnd(fixture.1.window),
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
        );
        let r = d::rect(fixture.1.edit);
        let p = POINT {
            x: r.left + 24,
            y: r.top + 24,
        };
        move_cursor(p, fixture.1.pid);
        assert_eq!(d::pid(d::value(WindowFromPoint(p))), fixture.1.pid);
        send_inputs(&[
            mouse_input(MOUSEEVENTF_LEFTDOWN),
            mouse_input(MOUSEEVENTF_LEFTUP),
        ]);
        thread::sleep(Duration::from_millis(150));
        assert_eq!(
            d::pid(d::foreground()),
            fixture.1.pid,
            "synthetic editor foreground"
        );
    }
}
fn windows_for(pid: u32) -> Vec<isize> {
    unsafe extern "system" fn each(window: HWND, param: LPARAM) -> BOOL {
        let (pid, list) = &mut *(param.0 as *mut (u32, Vec<isize>));
        let window = d::value(window);
        if d::pid(window) == *pid {
            list.push(window);
        }
        BOOL(1)
    }
    let mut data = (pid, Vec::new());
    unsafe {
        EnumWindows(Some(each), LPARAM((&mut data as *mut _) as isize)).unwrap();
    }
    data.1
}
fn assert_no_synthetic_secrets(json: &[u8]) {
    let json = std::str::from_utf8(json).unwrap();
    for secret in [SYNTHETIC_NATIVE_SECRET, SYNTHETIC_UIA_SECRET] {
        assert!(!json.contains(secret), "synthetic secret recorded");
    }
}
fn has_version(store: &Store, kind: u8, text: &str) -> bool {
    store
        .chains
        .values()
        .flat_map(|c| &c.versions)
        .any(|s| s.kind == kind && s.text.as_ref() == text)
}
fn wait_for_version(backend: &Backend, kind: u8, text: &str, label: &str) {
    wait(
        || has_version(&backend.state.lock().unwrap().engine.store, kind, text),
        label,
    );
}
fn reopen_chains(dir: &Path) -> Store {
    let persisted = Store::open(dir.join("data").join("records.dat")).unwrap();
    for chain in persisted.chains.values() {
        assert_no_synthetic_secrets(&serde_json::to_vec(chain.as_ref()).unwrap());
    }
    persisted
}
fn synthetic_is_password(field: isize, pid: u32) -> bool {
    assert_eq!(d::pid(field), pid);
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
        let uia: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).unwrap();
        let pw = uia
            .ElementFromHandle(d::hwnd(field))
            .unwrap()
            .CurrentIsPassword()
            .unwrap()
            .as_bool();
        drop(uia);
        CoUninitialize();
        pw
    }
}
fn skipped_secure_count() -> u64 {
    let r: serde_json::Value =
        serde_json::from_slice(&global_undo::metrics::diagnostics().unwrap()).unwrap();
    r["counts"]["secure_field_skipped"].as_u64().unwrap()
}

struct LiveCaptureHarness {
    dir: PathBuf,
    backend: Backend,
    _metrics: CaptureMetrics,
    fixture: Fixture,
    _restore: DesktopRestore,
}
impl LiveCaptureHarness {
    fn start(sub: Option<&str>) -> Self {
        Self::start_with(sub, |_| {})
    }
    fn start_with(sub: Option<&str>, before_backend: impl FnOnce(&Fixture)) -> Self {
        let (dir, _restore) = (test_dir(sub), DesktopRestore::new(d::foreground()));
        let fixture = spawn_fixture(&dir.join("fixture.json"));
        activate_fixture(&fixture);
        assert_eq!(d::pid(d::foreground()), fixture.1.pid);
        before_backend(&fixture);
        let backend = Backend::start(dir.join("data"), false, Some(fixture.1.pid)).unwrap();
        Self {
            _metrics: CaptureMetrics(dir.clone()),
            dir,
            backend,
            fixture,
            _restore,
        }
    }
    fn wait_observed(&self) {
        let pid = self.fixture.1.pid;
        wait(
            || {
                assert_eq!(d::pid(d::foreground()), pid);
                self.backend.state.lock().unwrap().last_pid == pid
            },
            "observed",
        );
    }
    fn wait_fg_version(&self, fg_win: isize, kind: u8, text: &str, label: &str) {
        wait(
            || {
                assert_eq!(d::foreground(), fg_win);
                has_version(&self.backend.state.lock().unwrap().engine.store, kind, text)
            },
            label,
        );
    }
    fn wait_protected_deletion(
        &self,
        fg_win: isize,
        focus_edit: Option<isize>,
        text: &str,
        label: &str,
    ) {
        wait(
            || {
                assert_eq!(d::foreground(), fg_win);
                if let Some(f) = focus_edit {
                    assert_eq!(d::focus(self.fixture.1.window), f);
                }
                let s = self.backend.state.lock().unwrap();
                s.status.contains("受保护") && has_version(&s.engine.store, 5, text)
            },
            label,
        );
    }
    fn wait_store(&self, mut pred: impl FnMut(&Store) -> bool, label: &str) {
        wait(
            || pred(&self.backend.state.lock().unwrap().engine.store),
            label,
        );
    }
    fn paste_verified(
        &self,
        sel_start: usize,
        text: String,
        check: impl Fn(&str) -> bool,
        label: &str,
    ) {
        send_msg(self.fixture.1.edit, 0xb1, sel_start, -1);
        let key = self.backend.state.lock().unwrap().last_key.clone();
        let mut clipboard = ClipboardRestore::capture(std::process::id()).unwrap();
        self.backend.command(Command::Paste {
            window: self.fixture.1.window,
            pid: self.fixture.1.pid,
            key,
            text,
            favorite_chain: None,
        });
        wait(
            || d::read_native(self.fixture.1.edit, self.fixture.1.pid).is_some_and(|s| check(&s)),
            label,
        );
        assert!(clipboard.restore().unwrap());
    }
    fn verify_password_fields(&self) {
        for (id, field) in [
            (2, self.fixture.1.native_password),
            (3, self.fixture.1.provider_password),
        ] {
            assert!(synthetic_is_password(field, self.fixture.1.pid));
            let (before, reads) = (
                skipped_secure_count(),
                self.backend.state.lock().unwrap().reads,
            );
            send_msg(self.fixture.1.window, WM_APP + 42, id, 0);
            wait(
                || {
                    d::pid(d::foreground()) == self.fixture.1.pid
                        && d::focus(self.fixture.1.window) == field
                },
                "protected focus",
            );
            if id == 2 {
                set(field, SYNTHETIC_NATIVE_SECRET);
            }
            wait(
                || skipped_secure_count() > before,
                "protected field is skipped",
            );
            thread::sleep(Duration::from_millis(150));
            assert_eq!(self.backend.state.lock().unwrap().reads, reads);
        }
        assert!(!self
            .dir
            .join("fixture.protected-value-requested.txt")
            .exists());
        assert_no_synthetic_secrets(&global_undo::metrics::diagnostics().unwrap());
    }
    fn write_result(&self, body: &[u8]) {
        fs::write(self.dir.join("result.json"), body).unwrap();
    }
    fn stop_and_reopen(&mut self) -> Store {
        self.backend.stop();
        reopen_chains(&self.dir)
    }
}

fn summon_native_popup(pid: u32, fixture: &Fixture) -> isize {
    activate_fixture(fixture);
    assert_eq!(d::pid(d::foreground()), fixture.1.pid);
    send_chord(&[VK_CONTROL, VK_SHIFT, VK_F11]);
    let mut visible = 0;
    wait_for(
        Duration::from_secs(4),
        || {
            visible = windows_for(pid)
                .into_iter()
                .find(|&h| {
                    let r = d::rect(h);
                    d::class(h) == "Window Class"
                        && r.right - r.left >= 200
                        && r.bottom - r.top >= 200
                        && unsafe { IsWindowVisible(d::hwnd(h)).as_bool() }
                })
                .unwrap_or(0);
            visible != 0
        },
        "actual native popup opens from its registered hotkey",
    );
    assert_eq!(
        d::pid(d::foreground()),
        fixture.1.pid,
        "hotkey popup must preserve editor focus"
    );
    visible
}

#[test]
#[ignore = "Interactive rapid transition to a synthetic native password field"]
fn safe_native_boundary_preserves_deletion_cross_process() {
    let mut h = LiveCaptureHarness::start_with(Some("protected-boundary"), |f| {
        set(f.1.edit, "前合成边界删除后")
    });
    h.wait_observed();
    assert_eq!(
        (
            d::focus(h.fixture.1.window),
            d::pid(h.fixture.1.native_password)
        ),
        (h.fixture.1.edit, h.fixture.1.pid)
    );
    send_msg(h.fixture.1.window, WM_APP + 43, 0, 0);
    h.wait_protected_deletion(
        h.fixture.1.window,
        Some(h.fixture.1.native_password),
        "合成边界删除",
        "protected focus boundary",
    );
    assert!(has_version(&h.stop_and_reopen(), 5, "合成边界删除"));
    h.write_result(br#"{"safe_old_deletion_persisted":true,"synthetic_secret_absent":true}"#);
}
fn capture_final_native_boundary(name: &str, same_window: bool, destroy: bool, pause: bool) {
    struct LocalWin(HWND);
    impl Drop for LocalWin {
        fn drop(&mut self) {
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }
    let mut h = LiveCaptureHarness::start_with(Some(name), |f| set(f.1.edit, "前合成末次删除后"));
    h.wait_fg_version(
        h.fixture.1.window,
        7,
        "前合成末次删除后",
        "initial synthetic native snapshot",
    );
    let local_window = if same_window {
        let next = send_msg(h.fixture.1.window, WM_APP + 46, destroy as usize, 0);
        assert!(
            next != 0
                && d::focus(h.fixture.1.window) == next
                && d::valid(h.fixture.1.edit) == !destroy
        );
        h.wait_fg_version(
            h.fixture.1.window,
            7,
            "合成普通第二框",
            "new synthetic field observed",
        );
        None
    } else {
        let win = LocalWin(unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST,
                w!("Static"),
                w!("Synthetic GlobalUndo foreground"),
                WS_POPUP | WS_VISIBLE,
                40,
                40,
                240,
                48,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        });
        let handle = d::value(win.0);
        assert_eq!(
            (d::pid(handle), d::foreground()),
            (std::process::id(), h.fixture.1.window)
        );
        assert_eq!(
            send_msg(
                h.fixture.1.window,
                WM_APP + 47,
                std::process::id() as usize,
                handle
            ),
            1
        );
        assert_eq!(d::foreground(), handle);
        if pause {
            h.backend.command(Command::Enabled(false));
        }
        wait(
            || {
                assert_eq!(d::foreground(), handle);
                let s = h.backend.state.lock().unwrap();
                (!pause || !s.enabled) && has_version(&s.engine.store, 5, "合成末次删除")
            },
            "boundary when the recorder takes foreground",
        );
        Some(win)
    };
    let persisted = h.stop_and_reopen();
    drop(local_window);
    assert!(
        has_version(&persisted, 7, "前合成末次删除后")
            && has_version(&persisted, 5, "合成末次删除") == !destroy
    );
}
#[test]
#[ignore = "Interactive synthetic switch between two native edits"]
fn same_window_native_boundary_preserves_deletion() {
    capture_final_native_boundary("native-same-window", true, false, false);
}
#[test]
#[ignore = "Interactive synthetic old edit destroyed during a focus switch"]
fn same_window_destroyed_edit_keeps_last_safe_snapshot() {
    capture_final_native_boundary("native-destroyed-edit", true, true, false);
}
#[test]
#[ignore = "Interactive synthetic switch to a recorder-owned window"]
fn recorder_foreground_boundary_preserves_deletion() {
    capture_final_native_boundary("recorder-foreground", false, false, false);
}
#[test]
#[ignore = "Interactive synthetic pause with recorder-owned foreground"]
fn pause_with_recorder_foreground_preserves_deletion() {
    capture_final_native_boundary("recorder-pause", false, false, true);
}
#[test]
#[ignore = "Interactive synthetic UIA edit followed by a password in another window"]
fn cross_window_uia_boundary_preserves_deletion() {
    let mut h = LiveCaptureHarness::start_with(Some("cross-window-protected-boundary"), |f| {
        let field = send_msg(f.1.window, WM_APP + 45, 0, 0);
        assert!(
            d::pid(field) == f.1.pid
                && !d::native_edit(field, f.1.pid)
                && !synthetic_is_password(field, f.1.pid)
        );
    });
    h.wait_fg_version(
        h.fixture.1.window,
        7,
        "前合成跨窗删除后",
        "old synthetic UIA-only editor observed",
    );
    let protected = send_msg(h.fixture.1.window, WM_APP + 45, 1, 0);
    assert!(protected != h.fixture.1.window && d::pid(protected) == h.fixture.1.pid);
    h.wait_protected_deletion(
        protected,
        None,
        "合成跨窗删除",
        "old UIA-only editor retains deletion",
    );
    assert!(has_version(&h.stop_and_reopen(), 5, "合成跨窗删除"));
}
#[test]
#[ignore = "Interactive synthetic UIA password reveal and replacement control"]
fn revealed_uia_password_stays_blocked_cross_process() {
    let mut h = LiveCaptureHarness::start(Some("protected-reveal"));
    let pid = h.fixture.1.pid;
    h.wait_observed();
    let (reads, old, before) = (
        h.backend.state.lock().unwrap().reads,
        h.fixture.1.provider_password,
        skipped_secure_count(),
    );
    assert!(synthetic_is_password(old, pid));
    send_msg(h.fixture.1.window, WM_APP + 42, 3, 0);
    wait(
        || {
            d::pid(d::foreground()) == pid
                && d::focus(h.fixture.1.window) == old
                && skipped_secure_count() > before
        },
        "UIA password marks window",
    );
    for replace in [0, 1] {
        assert_eq!(d::pid(d::foreground()), pid);
        let (before, field) = (
            skipped_secure_count(),
            send_msg(h.fixture.1.window, WM_APP + 44, replace, 0),
        );
        assert!((field == old) == (replace == 0) && !synthetic_is_password(field, pid));
        wait(
            || {
                d::pid(d::foreground()) == pid
                    && d::focus(h.fixture.1.window) == field
                    && skipped_secure_count() > before
            },
            "unmasked stays blocked",
        );
        assert_eq!(h.backend.state.lock().unwrap().reads, reads);
    }
    h.stop_and_reopen();
    assert!(!h.dir.join("fixture.protected-value-requested.txt").exists());
    assert_no_synthetic_secrets(&global_undo::metrics::diagnostics().unwrap());
    h.write_result(br#"{"unmasked_same_control_blocked":true,"replacement_control_blocked":true,"value_requested":false,"synthetic_secret_absent":true}"#);
}
#[test]
#[ignore = "Interactive cross-process test: temporarily stop the old recorder first"]
fn capture_delete_undo_and_paste_cross_process() {
    let mut h = LiveCaptureHarness::start(None);
    let mut diag_at = Instant::now();
    wait(
        || {
            let s = h.backend.state.lock().unwrap();
            if diag_at.elapsed() > Duration::from_secs(1) {
                eprintln!(
                    "status={} enabled={} error={} last_pid={} reads={}",
                    s.status, s.enabled, s.error, s.last_pid, s.reads
                );
                diag_at = Instant::now();
            }
            s.last_pid == h.fixture.1.pid
        },
        "initial UIA observation",
    );
    let first = "合成基准：你好😀 alpha".to_owned();
    let second = format!("{first} betaZ");
    set(h.fixture.1.edit, &first);
    wait_for_version(&h.backend, 6, " alpha", "inserted text history");
    set(h.fixture.1.edit, &second);
    h.wait_store(
        |st| {
            st.chains
                .values()
                .flat_map(|c| &c.versions)
                .any(|s| s.kind == 6 && s.text.contains("beta"))
        },
        "second input",
    );
    set(h.fixture.1.edit, &first);
    wait_for_version(&h.backend, 5, " betaZ", "deleted text stored");
    assert!(
        h.backend.signals.undo_registered.load(Relaxed)
            && d::pid(d::foreground()) == h.fixture.1.pid
    );
    send_chord(&[VK_CONTROL, VK_MENU, VIRTUAL_KEY(0x5a)]);
    wait(
        || d::read_native(h.fixture.1.edit, h.fixture.1.pid).as_deref() == Some(&second),
        "undo verifies previous version",
    );
    h.wait_store(
        |st| {
            st.chains
                .values()
                .flat_map(|c| &c.deletions)
                .any(|d| d.state == 1)
        },
        "recovery evidence persisted",
    );
    h.paste_verified(
        usize::MAX,
        " 领回😀".into(),
        |s| s.contains("领回😀"),
        "clipboard paste returns to exact input",
    );
    eprintln!("Undo and paste read back; clipboard restored");
    thread::sleep(Duration::from_millis(350));
    assert!(d::pid(d::foreground()) == h.fixture.1.pid);
    send_chord(&[VK_CONTROL, VIRTUAL_KEY(0xc0)]);
    let mut summoned = false;
    wait(
        || {
            for ev in h.backend.events.try_iter() {
                if matches!(ev, UiEvent::Summon(w, false) if w == h.fixture.1.window) {
                    summoned = true;
                }
            }
            summoned
        },
        "registered Ctrl+` hotkey",
    );
    activate_fixture(&h.fixture);
    eprintln!("Registered popup hotkey received");
    let reads = h.backend.state.lock().unwrap().reads;
    thread::sleep(Duration::from_millis(750));
    assert!(
        h.backend.state.lock().unwrap().reads <= reads + 2,
        "idle does not continuously read text"
    );
    let draft: String = (0x4e00..0x4e00 + 3000)
        .map(|n| char::from_u32(n).unwrap())
        .collect();
    set(h.fixture.1.edit, &draft);
    h.wait_store(
        |st| {
            st.chains
                .values()
                .flat_map(|c| &c.versions)
                .any(|s| s.text.as_ref() == draft)
        },
        "large draft",
    );
    assert!(
        d::focus(h.fixture.1.window) == h.fixture.1.edit
            && d::pid(d::foreground()) == h.fixture.1.pid
            && d::send_ctrl(0x41)
    );
    wait(
        || send_msg(h.fixture.1.edit, 0xb0, 0, 0) == 3000 << 16,
        "Ctrl+A selects the synthetic draft",
    );
    send_msg(h.fixture.1.edit, WM_CHAR, '好' as usize, 0);
    wait(
        || d::read_native(h.fixture.1.edit, h.fixture.1.pid).as_deref() == Some("好"),
        "one char replaces draft",
    );
    wait_for_version(
        &h.backend,
        5,
        &draft,
        "coarse deletion ticket preserves the entire draft",
    );
    h.paste_verified(
        0,
        draft.clone(),
        |s| s == draft,
        "full draft pastes back from the deletion ticket",
    );
    thread::sleep(Duration::from_millis(350));
    h.verify_password_fields();
    h.backend.command(Command::Enabled(false));
    wait(|| !h.backend.state.lock().unwrap().enabled, "pause");
    h.stop_and_reopen();
    let s = h.backend.state.lock().unwrap();
    let rows = core::history_from(s.engine.store.chains.values().map(std::sync::Arc::as_ref));
    let summary = serde_json::json!({
        "passed": true, "pid": h.fixture.1.pid, "reads": s.reads, "records": rows.len(),
        "capture_route": if s.last_key.contains(":native:") { "Win32 Edit" } else { "UIA" },
        "deletion": true, "undo_hotkey_readback": true, "popup_hotkey": true,
        "paste_readback": true, "clipboard_restored": true, "idle_read_budget": true,
    });
    h.write_result(&serde_json::to_vec_pretty(&summary).unwrap());
}
#[test]
#[ignore = "Interactive native popup and OLE test"]
fn native_popup_and_drag_cross_process() {
    const DRAG_TEXT: &str =
        "合成 OLE 拖放记录🧪。这段原文用于确认真实快捷窗口的拖放数据完整到达另一个进程。";
    let (_dpi, dir, _restore) = (
        DpiAwareness::per_monitor(),
        test_dir(Some("native-popup")),
        DesktopRestore::new(d::foreground()),
    );
    let fixture = spawn_fixture(&dir.join("fixture.json"));
    let (data, at) = (dir.join("popup-data"), core::now());
    let drag_at = at + 30 * core::TICKS_PER_SEC;
    let mut store = Store::open(data.join("records.dat")).unwrap();
    store.upsert(Chain {
        id: "drag-fixture".into(),
        created_at: drag_at,
        updated_at: drag_at,
        versions: vec![Snapshot {
            id: "drag-fixture".into(),
            app: "Notepad".into(),
            text: DRAG_TEXT.into(),
            kind: 5,
            created_at: drag_at,
            seen_at: drag_at,
            input_observed_at: Some(drag_at),
            ..Default::default()
        }],
        ..Default::default()
    });
    store.flush().unwrap();
    drop(store);
    global_undo::settings::Settings {
        hotkey: "Ctrl+Shift+F11".into(),
        clipboard_processes: vec![],
        ..Default::default()
    }
    .save(&data)
    .unwrap();
    let pid_arg = fixture.1.pid.to_string();
    let popup = ChildGuard(
        Process::new(env!("CARGO_BIN_EXE_global-undo"))
            .args([
                "--verify-process",
                &pid_arg,
                "--autostart",
                "--exit-after",
                "15000",
                "--data-dir",
                data.to_str().unwrap(),
            ])
            .creation_flags(0x08000000)
            .stdout(Stdio::null())
            .stderr(fs::File::create(dir.join("popup-stderr.txt")).unwrap())
            .spawn()
            .unwrap(),
        None,
    );
    let pid = popup.0.id();
    wait_for(
        Duration::from_secs(5),
        || {
            windows_for(pid)
                .into_iter()
                .any(|h| d::class(h) == "GlobalUndoRustTray")
        },
        "popup tray ready",
    );
    let visible = summon_native_popup(pid, &fixture);
    eprintln!("Native popup opened without taking editor focus");
    {
        let other = spawn_fixture(&dir.join("other-fixture.json"));
        activate_fixture(&other);
        wait_for(
            Duration::from_secs(3),
            || !unsafe { IsWindowVisible(d::hwnd(visible)).as_bool() },
            "window switch hides popup",
        );
        assert_eq!(d::pid(d::foreground()), other.1.pid);
        fs::write(
            dir.join("window-switch.json"),
            br#"{"focus_preserved":true,"dismissed_on_other_window":true}"#,
        )
        .unwrap();
        eprintln!("Native window switch dismissed popup");
    }
    let visible = summon_native_popup(pid, &fixture);
    thread::sleep(Duration::from_millis(100));
    let (r, target) = (d::rect(visible), d::rect(fixture.1.edit));
    let point = |x: i32, y: i32| POINT {
        x: r.left + x * (r.right - r.left) / 340,
        y: r.top + y * (r.bottom - r.top) / 520,
    };
    let drop_point = [10, 45, 100, 260, 400]
        .into_iter()
        .map(|x| POINT {
            x: target.left + x,
            y: target.top + 60,
        })
        .find(|&p| unsafe { d::pid(d::value(WindowFromPoint(p))) == fixture.1.pid })
        .expect("a visible area of the synthetic target must be available");
    let mut clipboard =
        ClipboardRestore::capture(pid).expect("Clipboard formats must be backed up before drag");
    for src in [point(160, 180), point(190, 182)] {
        assert_eq!(unsafe { d::pid(d::value(WindowFromPoint(src))) }, pid);
    }
    move_cursor(point(160, 180), pid);
    let held = HeldMouseButton::left_down();
    thread::sleep(Duration::from_millis(60));
    move_cursor(point(190, 182), pid);
    wait_for(
        Duration::from_millis(900),
        || unsafe { GetClipboardOwner().is_ok_and(|o| d::pid(d::value(o)) == pid) },
        "drag clipboard",
    );
    eprintln!("Slint drag callback placed synthetic clipboard text");
    assert!(
        d::down(VK_LBUTTON.0),
        "drag must start with the left button held"
    );
    thread::sleep(Duration::from_millis(100));
    move_cursor(drop_point, fixture.1.pid);
    thread::sleep(Duration::from_millis(180));
    held.release();
    wait_for(
        Duration::from_secs(4),
        || d::read_native(fixture.1.edit, fixture.1.pid).is_some_and(|t| t.contains(DRAG_TEXT)),
        "OLE drop",
    );
    assert!(
        clipboard.restore().unwrap(),
        "the drag clipboard must be restored"
    );
    eprintln!("OLE drop read back exact text, clipboard restored");
    wait_for(
        Duration::from_secs(3),
        || !unsafe { IsWindowVisible(d::hwnd(visible)).as_bool() },
        "drag hides popup",
    );
    fs::write(dir.join("result.json"), br#"{"passed":true,"native_popup_focus_preserved":true,"ole_drag_drop_readback":true,"clipboard_restored":true,"window_switch_dismissal":true}"#).unwrap();
}

#[test]
#[ignore = "Interactive cross-process rapid stress input, typo merge, and zero-loss deletion verification"]
fn stress_rapid_input_typos_and_deletions_cross_process() {
    let mut h = LiveCaptureHarness::start_with(Some("stress-input"), |f| set(f.1.edit, ""));
    h.wait_observed();

    // 1. Rapid continuous typing + Chinese wrong-char typo correction + continuation across real Win32 Edit IPC.
    for (text, wait_kind, wait_text) in [
        (
            "跨进程压测：今天天起",
            Some((6u8, "跨进程压测：今天天起")),
            "initial typo phrase",
        ),
        (
            "跨进程压测：今天天",
            Some((5u8, "起")),
            "backspace wrong char",
        ),
        (
            "跨进程压测：今天天气真好，整段提示词必须无缝合并且不丢稿。",
            Some((
                6u8,
                "跨进程压测：今天天气真好，整段提示词必须无缝合并且不丢稿。",
            )),
            "merged corrected input",
        ),
    ] {
        set(h.fixture.1.edit, text);
        if let Some((k, expected)) = wait_kind {
            h.wait_fg_version(h.fixture.1.window, k, expected, wait_text);
        }
    }
    // Typo tracking is archived: transient typo deletion "起" must be stripped while merged input survives.
    h.wait_store(
        |s| {
            !s.chains
                .values()
                .flat_map(|c| &c.versions)
                .any(|v| v.kind == core::KIND_DELETION && v.text.as_ref() == "起")
        },
        "transient typo deletion stripped across process",
    );

    // 2. Rapid burst of 12 fast appends (simulating fast typing / pasting without dropping final state).
    let mut running = String::from("跨进程压测：今天天气真好，整段提示词必须无缝合并且不丢稿。");
    for i in 0..12 {
        running.push_str(&format!("【快打{i:02}】"));
        set(h.fixture.1.edit, &running);
        thread::sleep(Duration::from_millis(35));
    }
    let final_burst = running.clone();
    h.wait_store(
        |s| {
            s.chains
                .values()
                .flat_map(|c| &c.versions)
                .any(|v| v.kind == core::KIND_INPUT && v.text.as_ref().contains("【快打11】"))
        },
        "final burst state captured",
    );

    // 3. Sudden accidental full wipe (Ctrl+A + Backspace equivalent) -> MUST capture full text as deletion!
    set(h.fixture.1.edit, "");
    h.wait_store(
        |s| {
            s.chains.values().flat_map(|c| &c.versions).any(|v| {
                v.kind == core::KIND_DELETION
                    && v.text.as_ref().contains("整段提示词必须无缝合并且不丢稿")
                    && v.text.as_ref().contains("【快打11】")
            })
        },
        "full wipe captured as deletion",
    );

    // 4. Real multi-character phrase + punctuation VK_BACK keystrokes across processes, followed by rewrite & continuation.
    let multi_orig = "跨进程多字实测：今天下午我们去人民公园，";
    let multi_final = "跨进程多字实测：今天下午我们去海边吹风，顺便吃晚饭。";
    set(h.fixture.1.edit, multi_orig);
    h.wait_fg_version(
        h.fixture.1.window,
        core::KIND_INPUT,
        multi_orig,
        "multi-word initial draft",
    );
    assert_eq!(d::focus(h.fixture.1.window), h.fixture.1.edit);
    let end = multi_orig.encode_utf16().count();
    send_msg(h.fixture.1.edit, 0xb1, end, end as isize); // Place caret at end before real Backspace keys.
    for _ in 0..5 {
        send_chord(&[VK_BACK]);
        thread::sleep(Duration::from_millis(45));
    }
    wait(
        || {
            d::read_native(h.fixture.1.edit, h.fixture.1.pid).as_deref()
                == Some("跨进程多字实测：今天下午我们去")
        },
        "5 real VK_BACK keys removed phrase and comma",
    );
    h.wait_fg_version(
        h.fixture.1.window,
        core::KIND_DELETION,
        "人民公园，",
        "5 backspaces merged into phrase deletion",
    );
    set(h.fixture.1.edit, multi_final);
    h.wait_fg_version(
        h.fixture.1.window,
        core::KIND_INPUT,
        multi_final,
        "multi-word rewrite merged",
    );
    h.wait_store(
        |s| {
            !s.chains
                .values()
                .flat_map(|c| &c.versions)
                .any(|v| v.kind == core::KIND_DELETION && v.text.contains("人民公园"))
        },
        "multi-word transient deletion stripped after correction",
    );
    set(h.fixture.1.edit, "");
    h.wait_fg_version(
        h.fixture.1.window,
        core::KIND_DELETION,
        multi_final,
        "multi-word final draft cleared",
    );

    // 4b. Regression for pinned/live submit after VK_PACKET: even after a Unicode packet (0xE7) fires,
    // typing a sentence and immediately pressing Enter + clearing MUST synchronously grab full text before clear!
    let pkt_input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: '测' as u16,
                dwFlags: KEYEVENTF_UNICODE,
                ..Default::default()
            },
        },
    };
    let pkt_up = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: '测' as u16,
                dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                ..Default::default()
            },
        },
    };
    send_inputs(&[pkt_input, pkt_up]);
    thread::sleep(Duration::from_millis(30));
    let pinned_submit = "置顶时会有文字漏记：不要透明棋盘格";
    set(h.fixture.1.edit, pinned_submit);
    // Immediately press Enter and wipe the edit box within 0ms after Enter returns!
    send_chord(&[VK_RETURN]);
    set(h.fixture.1.edit, "");
    h.wait_fg_version(
        h.fixture.1.window,
        core::KIND_DELETION,
        pinned_submit,
        "pre-submit synchronous grab survives prior VK_PACKET and immediate clear",
    );

    // 5. Write next paragraph and immediately switch to another Edit inside the same window -> boundary must preserve it!
    let second = "第二段重要内容：切换焦点前最后一句绝不能丢失。";
    set(h.fixture.1.edit, second);
    h.wait_fg_version(h.fixture.1.window, 6, second, "second paragraph captured");
    let next_edit = send_msg(h.fixture.1.window, WM_APP + 46, 0, 0);
    assert!(next_edit != 0 && d::focus(h.fixture.1.window) == next_edit);
    h.wait_fg_version(
        h.fixture.1.window,
        7,
        "合成普通第二框",
        "switched to second edit",
    );

    // 6. Stop backend cleanly, reopen encrypted records.dat from disk, and verify zero loss + member preservation!
    let persisted = h.stop_and_reopen();
    let versions: Vec<&Snapshot> = persisted
        .chains
        .values()
        .flat_map(|c| &c.versions)
        .collect();
    assert!(!versions.iter().any(|v| v.kind == core::KIND_TYPO));
    assert!(!versions.iter().any(|v| v.kind == core::KIND_DELETION
        && (v.text.as_ref() == "起" || v.text.contains("人民公园"))));
    assert!(versions
        .iter()
        .any(|v| v.kind == core::KIND_DELETION && v.text.as_ref() == final_burst));
    assert!(versions
        .iter()
        .any(|v| v.kind == core::KIND_BASELINE && v.text.as_ref() == multi_orig));
    assert!(versions
        .iter()
        .any(|v| v.kind == core::KIND_INPUT && v.text.as_ref() == multi_final));
    assert!(versions
        .iter()
        .any(|v| v.kind == core::KIND_INPUT && v.text.as_ref() == second));
    h.write_result(br#"{"passed":true,"cross_process_typo_merged":true,"multi_word_vk_back_merged":true,"rapid_burst_zero_loss":true,"full_wipe_persisted":true,"focus_switch_preserved":true}"#);
}
