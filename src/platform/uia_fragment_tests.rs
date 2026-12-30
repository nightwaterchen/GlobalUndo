//! Hidden UIA server fixtures. The client starts from the fixture HWND, never from desktop focus.
#![allow(non_upper_case_globals)]
use super::*;

macro_rules! child_test {
    ($name:literal) => {
        concat!(module_path!(), "::", $name)
            .split_once("::")
            .unwrap()
            .1
    };
}
macro_rules! com_stubs {
    (@null $($n:ident),+) => { $(fn $n(&self) -> windows::core::Result<*mut SAFEARRAY> { Ok(null_mut()) })+ };
    (@unit $($n:ident),+) => { $(fn $n(&self) -> windows::core::Result<()> { Err(E_NOTIMPL.into()) })+ };
    ($(fn $n:ident(&self $(, $a:ty)*) -> $r:ty;)+) => {
        $(fn $n(&self $(, _: $a)*) -> windows::core::Result<$r> { Err(E_NOTIMPL.into()) })+
    };
}

#[path = "uia_process_marshal_tests.rs"]
mod process_marshal;

use crate::{
    backend::{
        clear_sessions_if_paused, copy_blocked_undo, copy_paste_text, finish_departed_observations,
        set_recording_enabled, start_departed_observation, Backend, Budget, DepartedObservation,
        FocusSnapshot, Sessions, DEPARTED_OBSERVATION_LIMIT,
    },
    core::{self as gu_core, engine::Engine, session::Session, store::Store, Snapshot},
    platform::signals::{Signals, UiEvent},
};
use std::{
    fs,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    ptr::null_mut,
    sync::{
        atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering::Relaxed},
        mpsc, Arc, LazyLock, Mutex, Once,
    },
    thread,
    time::Instant,
};
use windows::{
    core::{implement, w, IUnknown, IUnknownImpl, Ref, BOOL, HRESULT, PCWSTR},
    Win32::{
        System::{LibraryLoader::GetModuleHandleW, Variant::VT_I4},
        UI::WindowsAndMessaging::*,
    },
};

const CLASS: PCWSTR = w!("GlobalUndoHiddenUiaFragmentFixture");
static WINDOWS: LazyLock<Mutex<HashMap<isize, Arc<Scenario>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static REGISTER: Once = Once::new();
const TIMEOUT_DIR: &str = "GLOBALUNDO_TEST_TIMEOUT_FIXTURE_DIR";
const TIMEOUT_STAGE: &str = "GLOBALUNDO_TEST_TIMEOUT_FIXTURE_STAGE";
const EXIT_DIR: &str = "GLOBALUNDO_TEST_EXIT_FIXTURE_DIR";
fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool, msg: &str) {
    let until = Instant::now() + timeout;
    while !pred() {
        assert!(Instant::now() < until, "{msg}");
        thread::sleep(Duration::from_millis(20));
    }
}
fn artifact_dir(prefix: &str) -> PathBuf {
    let root = PathBuf::from(
        std::env::var_os("GLOBALUNDO_CAPTURE_ARTIFACTS").expect("set GLOBALUNDO_CAPTURE_ARTIFACTS"),
    );
    assert!(root.is_absolute());
    let dir = root.join(format!("{prefix}-{}", gu_core::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}
fn saved_versions(path: &Path) -> Vec<Snapshot> {
    Store::open(path)
        .unwrap()
        .chains
        .values()
        .flat_map(|c| c.versions.iter().cloned())
        .collect()
}
unsafe fn create_hidden_window(
    cls: PCWSTR,
    title: PCWSTR,
    style: WINDOW_STYLE,
    w: i32,
    h: i32,
    p: Option<HWND>,
    i: Option<HINSTANCE>,
) -> HWND {
    CreateWindowExW(
        WS_EX_NOACTIVATE,
        cls,
        title,
        style,
        0,
        0,
        w,
        h,
        p,
        None,
        i,
        None,
    )
    .unwrap()
}
unsafe fn find_cached(
    uia: &mut Uia,
    id: WindowIdentity,
    native: isize,
    el: &IUIAutomationElement,
) -> Result<Option<Target>, ProtectedField> {
    uia.find_in_focus(
        id,
        "synthetic",
        native,
        el.BuildUpdatedCache(&uia.cache).unwrap(),
    )
}
fn make_target(
    uia: &Uia,
    id: WindowIdentity,
    key: String,
    runtime_id: String,
    element: IUIAutomationElement,
    kind: Kind,
) -> Target {
    let field = Field {
        key: key.clone(),
        ..Default::default()
    };
    Target {
        key,
        field,
        window: id.window,
        pid: id.pid,
        bounds: RECT::default(),
        element,
        runtime_id,
        native_window: 0,
        composition: None,
        kind,
        identity: id,
        protected: uia.protected.clone(),
    }
}

struct TimeoutDelay {
    dir: PathBuf,
    after_read: bool,
    hold_until_released: bool,
    entered_getter: AtomicBool,
    delayed: AtomicBool,
}
impl TimeoutDelay {
    fn stall(&self, stage: &str) {
        if !self.dir.join("arm").is_file() || self.delayed.swap(true, Relaxed) {
            return;
        }
        fs::write(self.dir.join("entered"), stage).unwrap();
        if !self.hold_until_released {
            return thread::sleep(Duration::from_secs(10));
        }
        let until = Instant::now() + Duration::from_secs(15);
        while !self.dir.join("release").is_file() && Instant::now() < until {
            thread::sleep(Duration::from_millis(20));
        }
        fs::write(self.dir.join("returned"), []).unwrap();
    }
}

#[derive(Default)]
struct Scenario {
    nodes: usize,
    sibling_values: bool,
    timeout_delay: Option<TimeoutDelay>,
    old_removed: AtomicI32,
    old_deleted: AtomicI32,
    sibling_password: AtomicI32,
    target_password: AtomicI32,
    ancestor_password: AtomicI32,
    ancestor_pid: AtomicI32,
    generation: AtomicI32,
    password_after_property_query: AtomicBool,
    password_after_get_text: AtomicI32,
    sibling_reads: AtomicUsize,
    bytes: AtomicUsize,
    get_text_calls: AtomicUsize,
    delay_ms: AtomicU64,
}
impl Scenario {
    fn finish_getter_delay(&self) {
        thread::sleep(Duration::from_millis(self.delay_ms.load(Relaxed)));
        let pw = self.password_after_get_text.load(Relaxed);
        if pw != 0 {
            self.target_password.store(pw, Relaxed);
        }
    }
}

#[derive(Clone)]
#[implement(
    IRawElementProviderSimple,
    IRawElementProviderFragment,
    IRawElementProviderFragmentRoot,
    ITextProvider,
    IValueProvider
)]
struct Node {
    window: isize,
    level: usize,
    state: Arc<Scenario>,
}
impl Node {
    fn at(&self, level: usize) -> Self {
        Self {
            window: self.window,
            level,
            state: self.state.clone(),
        }
    }
    fn leaf(&self) -> bool {
        if self.state.sibling_values {
            self.level != 0
        } else {
            self.level + 1 == self.state.nodes
        }
    }
    fn ensure_available(&self) -> windows::core::Result<()> {
        if self.state.sibling_values && self.level == 1 && self.state.old_removed.load(Relaxed) != 0
        {
            return Err(HRESULT(UIA_E_ELEMENTNOTAVAILABLE as i32).into());
        }
        Ok(())
    }
}

impl IRawElementProviderSimple_Impl for Node_Impl {
    fn ProviderOptions(&self) -> windows::core::Result<ProviderOptions> {
        Ok(ProviderOptions_ServerSideProvider)
    }
    fn GetPatternProvider(&self, id: UIA_PATTERN_ID) -> windows::core::Result<IUnknown> {
        self.ensure_available()?;
        match (id, self.state.sibling_values, self.leaf()) {
            (UIA_ValuePatternId, true, true) => self.to_interface::<IValueProvider>().cast(),
            (UIA_TextPatternId, false, true) => self.to_interface::<ITextProvider>().cast(),
            _ => Err(E_NOTIMPL.into()),
        }
    }
    fn GetPropertyValue(&self, id: UIA_PROPERTY_ID) -> windows::core::Result<VARIANT> {
        self.ensure_available()?;
        let (leaf, sibs) = (self.leaf(), self.state.sibling_values);
        let ancestor = self.level == 1 && !leaf;
        if id == UIA_IsPasswordPropertyId {
            if let Some(d) = self
                .state
                .timeout_delay
                .as_ref()
                .filter(|d| leaf && d.after_read && d.entered_getter.load(Relaxed))
            {
                d.stall("post-password");
                if !d.hold_until_released {
                    return Err(E_FAIL.into());
                }
            }
            let raw = if sibs && self.level == 2 {
                self.state.sibling_password.load(Relaxed)
            } else if leaf {
                let password = self.state.target_password.load(Relaxed);
                if self
                    .state
                    .password_after_property_query
                    .swap(false, Relaxed)
                {
                    self.state.target_password.store(1, Relaxed);
                }
                password
            } else if ancestor {
                self.state.ancestor_password.load(Relaxed)
            } else {
                0
            };
            return match raw {
                -1 => Err(E_FAIL.into()),
                -2 => Ok(VARIANT::default()),
                v => Ok(VARIANT::from(v != 0)),
            };
        }
        let ov = self.state.ancestor_pid.load(Relaxed);
        Ok(match id {
            UIA_ProcessIdPropertyId => VARIANT::from(if ancestor && ov != 0 {
                ov
            } else {
                std::process::id() as i32
            }),
            UIA_ControlTypePropertyId => VARIANT::from(if leaf {
                UIA_EditControlTypeId.0
            } else {
                UIA_PaneControlTypeId.0
            }),
            UIA_IsControlElementPropertyId | UIA_IsContentElementPropertyId => VARIANT::from(true),
            UIA_IsTextPatternAvailablePropertyId => VARIANT::from(leaf && !sibs),
            UIA_IsValuePatternAvailablePropertyId => VARIANT::from(leaf && sibs),
            UIA_ValueIsReadOnlyPropertyId if leaf && sibs => VARIANT::from(false),
            UIA_NativeWindowHandlePropertyId => VARIANT::from(if self.level == 0 {
                self.window as i32
            } else {
                0
            }),
            _ => VARIANT::default(),
        })
    }
    fn HostRawElementProvider(&self) -> windows::core::Result<IRawElementProviderSimple> {
        if self.level == 0 {
            unsafe { UiaHostProviderFromHwnd(desktop::hwnd(self.window)) }
        } else {
            Err(E_NOTIMPL.into())
        }
    }
}

impl IRawElementProviderFragment_Impl for Node_Impl {
    fn Navigate(
        &self,
        dir: NavigateDirection,
    ) -> windows::core::Result<IRawElementProviderFragment> {
        self.ensure_available()?;
        let next = if self.state.sibling_values {
            let has_old = self.state.old_removed.load(Relaxed) == 0;
            match (self.level, dir) {
                (0, NavigateDirection_FirstChild) => Some(if has_old { 1 } else { 2 }),
                (0, NavigateDirection_LastChild) | (1, NavigateDirection_NextSibling) => Some(2),
                (2, NavigateDirection_PreviousSibling) if has_old => Some(1),
                (1 | 2, NavigateDirection_Parent) => Some(0),
                _ => None,
            }
        } else if dir == NavigateDirection_Parent && self.level > 0 {
            Some(self.level - 1)
        } else if matches!(
            dir,
            NavigateDirection_FirstChild | NavigateDirection_LastChild
        ) && self.level + 1 < self.state.nodes
        {
            Some(self.level + 1)
        } else {
            None
        };
        next.map(|l| self.at(l).into())
            .ok_or_else(|| E_NOTIMPL.into())
    }
    fn GetRuntimeId(&self) -> windows::core::Result<*mut SAFEARRAY> {
        self.ensure_available()?;
        if self.level == 0 {
            return Ok(null_mut());
        }
        let gen = if self.state.sibling_values && self.level == 2 {
            1
        } else {
            self.state.generation.load(Relaxed)
        };
        let values = [UiaAppendRuntimeId as i32, self.level as i32, gen];
        unsafe {
            let a = SafeArrayCreateVector(VT_I4, 0, 3);
            if a.is_null() {
                return Err(E_OUTOFMEMORY.into());
            }
            for (i, v) in values.iter().enumerate() {
                if let Err(e) = SafeArrayPutElement(a, &(i as i32), (v as *const i32).cast()) {
                    let _ = SafeArrayDestroy(a);
                    return Err(e);
                }
            }
            Ok(a)
        }
    }
    fn BoundingRectangle(&self) -> windows::core::Result<UiaRect> {
        Ok(UiaRect::default())
    }
    fn FragmentRoot(&self) -> windows::core::Result<IRawElementProviderFragmentRoot> {
        Ok(self.at(0).into())
    }
    com_stubs!(@null GetEmbeddedFragmentRoots);
    com_stubs!(@unit SetFocus);
}
impl IValueProvider_Impl for Node_Impl {
    com_stubs!(fn SetValue(&self, &PCWSTR) -> (););
    fn IsReadOnly(&self) -> windows::core::Result<BOOL> {
        Ok(BOOL(0))
    }
    fn Value(&self) -> windows::core::Result<BSTR> {
        if self.level == 2 {
            self.state.sibling_reads.fetch_add(1, Relaxed);
            return Ok(BSTR::from("合成新框"));
        }
        self.state.get_text_calls.fetch_add(1, Relaxed);
        self.ensure_available()?;
        self.state.finish_getter_delay();
        Ok(BSTR::from(if self.state.old_deleted.load(Relaxed) == 0 {
            "前合成末次删除后"
        } else {
            "前后"
        }))
    }
}
impl IRawElementProviderFragmentRoot_Impl for Node_Impl {
    com_stubs! { fn ElementProviderFromPoint(&self, f64, f64) -> IRawElementProviderFragment; fn GetFocus(&self) -> IRawElementProviderFragment; }
}
impl ITextProvider_Impl for Node_Impl {
    com_stubs!(@null GetSelection, GetVisibleRanges);
    com_stubs! { fn RangeFromChild(&self, Ref<IRawElementProviderSimple>) -> ITextRangeProvider; fn RangeFromPoint(&self, &UiaPoint) -> ITextRangeProvider; }
    fn DocumentRange(&self) -> windows::core::Result<ITextRangeProvider> {
        Ok(Range(self.at(self.level)).into())
    }
    fn SupportedTextSelection(&self) -> windows::core::Result<SupportedTextSelection> {
        Ok(SupportedTextSelection_None)
    }
}
#[implement(ITextRangeProvider)]
struct Range(Node);
impl ITextRangeProvider_Impl for Range_Impl {
    fn Clone(&self) -> windows::core::Result<ITextRangeProvider> {
        Ok(Range(self.0.clone()).into())
    }
    fn GetAttributeValue(&self, attr: UIA_TEXTATTRIBUTE_ID) -> windows::core::Result<VARIANT> {
        if attr == UIA_IsReadOnlyAttributeId {
            Ok(VARIANT::from(false))
        } else {
            Err(E_NOTIMPL.into())
        }
    }
    fn GetEnclosingElement(&self) -> windows::core::Result<IRawElementProviderSimple> {
        Ok(self.0.clone().into())
    }
    fn GetText(&self, limit: i32) -> windows::core::Result<BSTR> {
        let s = &self.0.state;
        s.get_text_calls.fetch_add(1, Relaxed);
        if let Some(d) = s
            .timeout_delay
            .as_ref()
            .filter(|d| d.dir.join("arm").is_file())
        {
            d.entered_getter.store(true, Relaxed);
            if !d.after_read {
                d.stall("getter");
            }
        }
        s.finish_getter_delay();
        let bytes = if s
            .timeout_delay
            .as_ref()
            .is_some_and(|d| d.entered_getter.load(Relaxed))
        {
            2
        } else {
            s.bytes.load(Relaxed)
        };
        Ok(BSTR::from("x".repeat(if limit < 0 {
            bytes
        } else {
            bytes.min(limit as usize)
        })))
    }
    com_stubs!(@null GetBoundingRectangles, GetChildren);
    com_stubs!(@unit Select, AddToSelection, RemoveFromSelection);
    com_stubs! {
        fn Compare(&self, Ref<ITextRangeProvider>) -> BOOL; fn ExpandToEnclosingUnit(&self, TextUnit) -> ();
        fn CompareEndpoints(&self, TextPatternRangeEndpoint, Ref<ITextRangeProvider>, TextPatternRangeEndpoint) -> i32;
        fn FindAttribute(&self, UIA_TEXTATTRIBUTE_ID, &VARIANT, BOOL) -> ITextRangeProvider; fn FindText(&self, &BSTR, BOOL, BOOL) -> ITextRangeProvider;
        fn Move(&self, TextUnit, i32) -> i32; fn MoveEndpointByUnit(&self, TextPatternRangeEndpoint, TextUnit, i32) -> i32;
        fn MoveEndpointByRange(&self, TextPatternRangeEndpoint, Ref<ITextRangeProvider>, TextPatternRangeEndpoint) -> (); fn ScrollIntoView(&self, BOOL) -> ();
    }
}

unsafe extern "system" fn fixture_window(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if m == WM_GETOBJECT && l.0 as i32 == UiaRootObjectId {
        let window = desktop::value(h);
        if let Some(state) = WINDOWS.lock().unwrap().get(&window).cloned() {
            let root: IRawElementProviderSimple = Node {
                window,
                level: 0,
                state,
            }
            .into();
            return UiaReturnRawElementProvider(h, w, l, &root);
        }
    } else if m == WM_DESTROY {
        WINDOWS.lock().unwrap().remove(&desktop::value(h));
        PostQuitMessage(0);
        return LRESULT(0);
    }
    DefWindowProcW(h, m, w, l)
}

struct Fixture {
    window: isize,
    state: Arc<Scenario>,
    server: Option<thread::JoinHandle<()>>,
}
impl Fixture {
    fn new(nodes: usize) -> Self {
        Self::spawn(nodes, false, None)
    }
    fn spawn(nodes: usize, sibling_values: bool, timeout_delay: Option<TimeoutDelay>) -> Self {
        let state = Arc::new(Scenario {
            nodes,
            sibling_values,
            generation: AtomicI32::new(1),
            bytes: AtomicUsize::new(17),
            timeout_delay,
            ..Default::default()
        });
        let (shared, (send, recv)) = (state.clone(), mpsc::channel());
        let server = thread::spawn(move || unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
            let inst = HINSTANCE(GetModuleHandleW(None).unwrap().0);
            REGISTER.call_once(|| {
                let wc = WNDCLASSW {
                    hInstance: inst,
                    lpszClassName: CLASS,
                    lpfnWndProc: Some(fixture_window),
                    ..Default::default()
                };
                assert_ne!(RegisterClassW(&wc), 0);
            });
            let win = desktop::value(create_hidden_window(
                CLASS,
                w!("Synthetic hidden UIA fragment"),
                WS_POPUP,
                1,
                1,
                None,
                Some(inst),
            ));
            WINDOWS.lock().unwrap().insert(win, shared);
            send.send(win).unwrap();
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                DispatchMessageW(&msg);
            }
            CoUninitialize();
        });
        let window = recv.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(!unsafe { IsWindowVisible(desktop::hwnd(window)) }.as_bool());
        Self {
            window,
            state,
            server: Some(server),
        }
    }
    fn target(&self, uia: &Uia) -> Target {
        Self::target_for(uia, self.window, std::process::id(), self.state.nodes)
    }
    fn target_for(uia: &Uia, window: isize, pid: u32, nodes: usize) -> Target {
        assert_eq!(desktop::pid(window), pid);
        let started = desktop::process_started_at(pid).unwrap();
        unsafe {
            let mut el = uia
                .automation
                .ElementFromHandle(desktop::hwnd(window))
                .unwrap();
            for _ in 1..nodes {
                el = uia.raw_walker.GetFirstChildElement(&el).unwrap();
                assert_eq!(desktop::value(el.CurrentNativeWindowHandle().unwrap()), 0);
            }
            let (pat, id) = (
                el.GetCurrentPatternAs(UIA_TextPatternId).unwrap(),
                runtime(&el).unwrap(),
            );
            make_target(
                uia,
                WindowIdentity {
                    window,
                    pid,
                    started,
                },
                format!("{pid}:{started}:{window}:{id}"),
                id,
                el,
                Kind::Text(pat),
            )
        }
    }
    fn sibling_targets(&self, uia: &mut Uia) -> (Target, Target) {
        let pid = std::process::id();
        let id = WindowIdentity {
            window: self.window,
            pid,
            started: desktop::process_started_at(pid).unwrap(),
        };
        unsafe {
            let root = uia
                .automation
                .ElementFromHandle(desktop::hwnd(self.window))
                .unwrap();
            let old = uia.raw_walker.GetFirstChildElement(&root).unwrap();
            let next = uia.raw_walker.GetNextSiblingElement(&old).unwrap();
            let mut build = |el: IUIAutomationElement| {
                assert_eq!(desktop::value(el.CurrentNativeWindowHandle().unwrap()), 0);
                find_cached(uia, id, 0, &el).unwrap().unwrap()
            };
            (build(old), build(next))
        }
    }
    fn attempt(&self, uia: &Uia, target: &Target) -> (Option<String>, Duration, usize) {
        assert_eq!(
            (target.window, target.pid),
            (self.window, std::process::id())
        );
        self.state.get_text_calls.store(0, Relaxed);
        let start = Instant::now();
        (
            uia.read_departed(target, || true).map(|(t, _)| t),
            start.elapsed(),
            self.state.get_text_calls.load(Relaxed),
        )
    }
    fn assert_attempt(&self, uia: &Uia, target: &Target, expected: Option<&str>, calls: usize) {
        let (text, _, actual_calls) = self.attempt(uia, target);
        assert_eq!((text.as_deref(), actual_calls), (expected, calls));
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        if desktop::pid(self.window) == std::process::id()
            && WINDOWS.lock().unwrap().contains_key(&self.window)
        {
            unsafe {
                let _ = PostMessageW(
                    Some(desktop::hwnd(self.window)),
                    WM_CLOSE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
        let _ = self.server.take().unwrap().join();
    }
}
fn healthy_large_fixture(uia: &Uia) -> (Fixture, Target) {
    let f = Fixture::new(2);
    let t = f.target(uia);
    f.state.bytes.store(1_000_000, Relaxed);
    f.state.delay_ms.store(300, Relaxed);
    (f, t)
}

struct TimeoutFixtureProcess {
    child: Child,
    dir: PathBuf,
    window: isize,
}
impl TimeoutFixtureProcess {
    fn spawn_logged(
        dir: PathBuf,
        prefix: Option<&str>,
        test_name: &str,
        path_env: Option<(&str, &Path)>,
        str_env: Option<(&str, &str)>,
        piped_stdin: bool,
    ) -> (Self, PathBuf) {
        fs::create_dir_all(&dir).unwrap();
        let err_path = dir.join(format!("{}.stderr.log", prefix.unwrap_or("child")));
        let (stdout, stderr) = prefix.map_or_else(
            || (Stdio::null(), Stdio::null()),
            |p| {
                (
                    fs::File::create(dir.join(format!("{p}.stdout.log")))
                        .unwrap()
                        .into(),
                    fs::File::create(&err_path).unwrap().into(),
                )
            },
        );
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--ignored", "--exact", test_name, "--nocapture"])
            .creation_flags(0x08000000)
            .stdin(if piped_stdin {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(stdout)
            .stderr(stderr);
        if let Some((k, v)) = path_env {
            cmd.env(k, v);
        }
        if let Some((k, v)) = str_env {
            cmd.env(k, v);
        }
        (
            Self {
                child: cmd.spawn().unwrap(),
                dir,
                window: 0,
            },
            err_path,
        )
    }
    fn spawn(dir: PathBuf, stage: &str) -> (Self, isize) {
        let (copy, test) = (dir.clone(), child_test!("hidden_timeout_fixture_process"));
        let (mut proc, _) = Self::spawn_logged(
            dir,
            None,
            test,
            Some((TIMEOUT_DIR, &copy)),
            Some((TIMEOUT_STAGE, stage)),
            false,
        );
        wait_until(
            Duration::from_secs(5),
            || {
                proc.window = fs::read_to_string(proc.dir.join("window"))
                    .ok()
                    .and_then(|t| t.parse().ok())
                    .unwrap_or(0);
                proc.window != 0
            },
            "synthetic timeout child did not report its HWND",
        );
        assert!(
            desktop::pid(proc.window) == proc.child.id()
                && !unsafe { IsWindowVisible(desktop::hwnd(proc.window)) }.as_bool()
        );
        let win = proc.window;
        (proc, win)
    }
    fn target(&self, uia: &Uia) -> Target {
        Fixture::target_for(uia, self.window, self.child.id(), 2)
    }
    fn arm(&self) {
        fs::write(self.dir.join("arm"), []).unwrap();
    }
    fn wait_for_stall(&self) {
        wait_until(
            Duration::from_secs(4),
            || fs::read_to_string(self.dir.join("entered")).is_ok_and(|s| s == "post-password"),
            "stall",
        );
    }
    fn release(&self) {
        fs::write(self.dir.join("release"), []).unwrap();
    }
}
impl Drop for TimeoutFixtureProcess {
    fn drop(&mut self) {
        let (_r, _e) = (
            fs::write(self.dir.join("release"), []),
            fs::write(self.dir.join("exit"), []),
        );
        let until = Instant::now() + Duration::from_secs(1);
        while self.child.try_wait().ok().flatten().is_none() && Instant::now() < until {
            thread::sleep(Duration::from_millis(20));
        }
        let _ = (self.child.kill(), self.child.wait());
    }
}
fn fixed_focus(win: isize, seq: u64) -> impl Fn(&Signals) -> FocusSnapshot + Copy + Send + 'static {
    move |_| (win, 0, seq)
}
struct SlotHarness {
    backend: Backend,
    pending: Vec<DepartedObservation>,
    sessions: Sessions,
    budget: Budget,
    log_path: PathBuf,
}
impl SlotHarness {
    fn new(root: &Path, targets: &[&Target], baseline: &str) -> Self {
        let (log_path, backend) = (
            root.join("data").join("records.dat"),
            Backend::start(root.join("data"), true, None).unwrap(),
        );
        backend.clear_demo();
        assert!(Store::open(&log_path).unwrap().chains.is_empty());
        backend.state.lock().unwrap().enabled = true;
        let mut sessions = Sessions::new();
        for t in targets {
            backend
                .state
                .lock()
                .unwrap()
                .engine
                .baseline(&t.field, baseline, gu_core::now());
            sessions.insert(t.key.clone(), (Session::new(baseline), 0, 1));
        }
        backend.state.lock().unwrap().engine.store.flush().unwrap();
        Self {
            backend,
            pending: Vec::new(),
            sessions,
            budget: Budget::default(),
            log_path,
        }
    }
    fn start(&mut self, target: Target, fg: isize, seq: u64) {
        start_departed_observation(
            &mut self.pending,
            target,
            (fg, false),
            &mut self.sessions,
            &self.backend.state,
            &self.backend.signals,
            fixed_focus(fg, seq),
        );
    }
    fn step(&mut self, fg: isize, seq: u64) {
        finish_departed_observations(
            &mut self.pending,
            &mut self.sessions,
            &self.backend.state,
            &self.backend.signals,
            &mut self.budget,
            fixed_focus(fg, seq),
        );
    }
    fn drain(&mut self, secs: u64, fg: isize, seq: u64) {
        wait_until(
            Duration::from_secs(secs),
            || {
                self.step(fg, seq);
                self.pending.is_empty()
            },
            "slots",
        );
    }
    fn set_enabled(&mut self, on: bool, fg: isize, seq: u64, target: Option<Target>) {
        set_recording_enabled(
            on,
            fg,
            target,
            &mut self.pending,
            &mut self.sessions,
            &self.backend.state,
            &self.backend.signals,
            &mut self.budget,
            fixed_focus(fg, seq),
            |_| panic!("sync"),
        );
    }
    fn expect_notice(&self, expected: &str) {
        assert!(matches!(self.backend.events.try_recv(), Ok(UiEvent::Notice(m)) if m == expected));
    }
    fn expect_no_event(&self) {
        assert!(matches!(
            self.backend.events.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
    }
    fn assert_paste(&self, pid: u32, text: &str, expected: bool) {
        let mut copied = None;
        let ok = copy_paste_text(&self.pending, &self.backend.signals, pid, text, |t| {
            copied = Some(t.to_owned());
            Ok(())
        });
        assert_eq!((ok, copied.as_deref()), (expected, Some(text)));
    }
    fn blocked_undo(
        &self,
        win: isize,
        check: impl FnOnce(&Target) -> bool,
        copy: impl FnOnce(&str) -> Result<(), String>,
    ) -> bool {
        copy_blocked_undo(
            &self.backend.state,
            &self.backend.signals,
            &self.sessions,
            &self.pending,
            win,
            check,
            copy,
        )
    }
    fn assert_undo_rejected(&self, win: isize) {
        assert!(self.blocked_undo(
            win,
            |_| panic!("focus forbidden"),
            |_| panic!("copy forbidden")
        ));
        self.expect_notice("程序无响应 · 未执行撤销");
    }
    fn assert_copy_fail(
        &self,
        expected: &str,
        f: impl FnOnce(&mut dyn FnMut(&str) -> Result<(), String>),
    ) {
        let mut attempts = 0;
        f(&mut |t| {
            attempts += 1;
            assert_eq!(t, expected);
            Err("synthetic clipboard error".into())
        });
        assert_eq!(attempts, 1);
        self.expect_notice("复制失败：synthetic clipboard error");
        self.expect_no_event();
    }
    fn state_snapshot(&self) -> (u64, u64, Vec<u8>) {
        let s = self.backend.state.lock().unwrap();
        (
            s.history().0,
            s.engine.store.revision,
            fs::read(&self.log_path).unwrap(),
        )
    }
    fn deletions(&self) -> usize {
        saved_versions(&self.log_path)
            .iter()
            .filter(|s| s.kind == 5)
            .count()
    }
}

#[test]
#[ignore = "Child process for the hidden UIA transaction timeout probe"]
fn hidden_timeout_fixture_process() {
    let Some(dir) = std::env::var_os(TIMEOUT_DIR).map(PathBuf::from) else {
        return;
    };
    let stage = std::env::var(TIMEOUT_STAGE).unwrap();
    assert!(matches!(
        stage.as_str(),
        "getter" | "post-password" | "held-post-password"
    ));
    let delay = TimeoutDelay {
        dir: dir.clone(),
        after_read: stage != "getter",
        hold_until_released: stage == "held-post-password",
        entered_getter: AtomicBool::new(false),
        delayed: AtomicBool::new(false),
    };
    let fixture = Fixture::spawn(2, false, Some(delay));
    fs::write(dir.join("window"), fixture.window.to_string()).unwrap();
    let until = Instant::now() + Duration::from_secs(35);
    while !dir.join("exit").is_file() && Instant::now() < until {
        thread::sleep(Duration::from_millis(25));
    }
}
#[test]
#[ignore = "Child recorder for the hidden shutdown regression"]
fn hidden_departed_recorder_exit_fixture_process() {
    let Some(root) = std::env::var_os(EXIT_DIR).map(PathBuf::from) else {
        return;
    };
    let (window, pid): (isize, u32) =
        serde_json::from_slice(&fs::read(root.join("target.json")).unwrap()).unwrap();
    assert!(
        desktop::pid(window) == pid && !unsafe { IsWindowVisible(desktop::hwnd(window)) }.as_bool()
    );
    let mut recorder = Backend::start(root.join("data"), true, None).unwrap();
    recorder.clear_demo();
    let (fixture_focus, provider) = (Fixture::new(2), root.join("provider"));
    let (fg, (ready, recv_ready)) = (fixture_focus.window, mpsc::channel());
    let completion = recorder.attach_hidden_worker(move |state, signals| {
        let uia = Uia::new().unwrap();
        let target = Fixture::target_for(&uia, window, pid, 2);
        let (baseline, composing) = uia.read_departed(&target, || true).unwrap();
        assert_eq!(
            (baseline.as_str(), composing),
            ("x".repeat(17).as_str(), false)
        );
        state
            .lock()
            .unwrap()
            .engine
            .baseline(&target.field, &baseline, gu_core::now());
        let (mut sessions, mut pending) = (Sessions::new(), Vec::new());
        sessions.insert(target.key.clone(), (Session::new(&baseline), 0, 1));
        fs::write(provider.join("arm"), []).unwrap();
        start_departed_observation(
            &mut pending,
            target,
            (fg, false),
            &mut sessions,
            &state,
            &signals,
            fixed_focus(fg, 1),
        );
        assert_eq!(pending.len(), 1);
        ready.send(()).unwrap();
        pending
    });
    recv_ready.recv_timeout(Duration::from_secs(5)).unwrap();
    wait_until(
        Duration::from_secs(12),
        || root.join("stop-recorder").is_file(),
        "no stop signal",
    );
    recorder.stop();
    completion
        .recv_timeout(Duration::from_secs(1))
        .expect("recorder worker must flush and exit");
}
#[test]
#[ignore = "Hidden recorder exit while a synthetic provider remains blocked"]
fn hidden_departed_recorder_exits_before_blocked_provider_returns() {
    let root = artifact_dir("uia-exit");
    let (provider, window) =
        TimeoutFixtureProcess::spawn(root.join("provider"), "held-post-password");
    fs::write(
        root.join("target.json"),
        serde_json::to_vec(&(window, provider.child.id())).unwrap(),
    )
    .unwrap();
    let (mut recorder, _) = TimeoutFixtureProcess::spawn_logged(
        root.clone(),
        Some("recorder"),
        child_test!("hidden_departed_recorder_exit_fixture_process"),
        Some((EXIT_DIR, &root)),
        None,
        false,
    );
    provider.wait_for_stall();
    assert!(!provider.dir.join("returned").exists());
    let requested = Instant::now();
    fs::write(root.join("stop-recorder"), []).unwrap();
    wait_until(
        Duration::from_secs(4),
        || {
            recorder.child.try_wait().unwrap().is_some_and(|s| {
                assert!(s.success());
                true
            })
        },
        "recorder exit",
    );
    let exit_ms = requested.elapsed().as_millis();
    assert!(
        desktop::pid(window) == provider.child.id()
            && !provider.dir.join("release").exists()
            && !provider.dir.join("returned").exists()
    );
    let versions = saved_versions(&root.join("data").join("records.dat"));
    assert_eq!(versions.len(), 1);
    assert_eq!(
        (versions[0].kind, versions[0].text.as_ref()),
        (7, "x".repeat(17).as_str())
    );
    provider.release();
    println!("exit_ms={exit_ms}, verified_snapshots=1, unverified_deletions=0");
}
#[test]
#[ignore = "Hidden UIA stall with the normal delayed writer and a synthetic draft"]
fn hidden_writer_saves_verified_draft_during_stalled_read() {
    with_test_uia(|uia| {
        let root = artifact_dir("writer-stall");
        let (fixture, _) = TimeoutFixtureProcess::spawn(root.join("slow"), "getter");
        let target = fixture.target(&uia);
        let mut h = SlotHarness::new(&root, &[&target], "");
        h.backend.attach_test_writer();
        let (text, composing) = uia.read_departed(&target, || true).unwrap();
        let state = h.backend.state.clone();
        let initial_len = state.lock().unwrap().engine.store.file_bytes();
        let path = h.log_path.clone();
        let start = Instant::now();
        crate::backend::save(
            &h.backend.state,
            &h.backend.signals,
            &target,
            &mut h.sessions.get_mut(&target.key).unwrap().0,
            &text,
            composing,
            100,
        );
        fixture.arm();
        let observer = thread::spawn(move || {
            // file_bytes advances after sync_all and finish_flush, not when the OS accepts write_all.
            wait_until(
                Duration::from_secs(3),
                || state.lock().unwrap().engine.store.file_bytes() > initial_len,
                "delayed write",
            );
            let versions = saved_versions(&path);
            (start.elapsed(), versions)
        });
        assert!(uia.read_departed(&target, || true).is_none());
        let waited = start.elapsed();
        let (reopened, versions) = observer.join().unwrap();
        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0].text.as_ref(), text);
        println!("写盘确认并重开 {:?}，慢控件返回 {:?}", reopened, waited);
        assert!(reopened < waited, "a stalled read delayed persistence");
    });
}
#[test]
#[ignore = "Cross-process hidden 10-second UIA provider timeout and recovery probe"]
fn hidden_cross_process_uia_timeout_keeps_last_verified_snapshot() {
    with_test_uia(|uia| {
        assert_eq!(
            unsafe {
                uia.automation
                    .cast::<IUIAutomation2>()
                    .unwrap()
                    .TransactionTimeout()
                    .unwrap()
            },
            UIA_TRANSACTION_TIMEOUT_MS
        );
        let (healthy, healthy_target) = healthy_large_fixture(&uia);
        for stage in ["getter", "post-password"] {
            let (fixture, _) =
                TimeoutFixtureProcess::spawn(artifact_dir(&format!("uia-timeout-{stage}")), stage);
            let target = fixture.target(&uia);
            let baseline = uia.read_departed(&target, || true).unwrap().0;
            let (mut session, store_path) =
                (Session::new(&baseline), fixture.dir.join("records.dat"));
            let mut engine = Engine::new(Store::open(&store_path).unwrap());
            engine.baseline(&target.field, &baseline, gu_core::now());
            engine.store.flush().unwrap();
            fixture.arm();
            let start = Instant::now();
            let (rejected, elapsed) = (uia.read_departed(&target, || true), start.elapsed());
            let diag: serde_json::Value =
                serde_json::from_slice(&crate::metrics::diagnostics().unwrap()).unwrap();
            let op = if stage == "getter" {
                "uia_text_timeout"
            } else {
                "uia_password_slow"
            };
            let provider_us = diag["recent_events"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["event"] == op)
                .and_then(|e| e["elapsed_us"].as_u64());
            let entered = fs::read_to_string(fixture.dir.join("entered")).unwrap();
            let (healthy_start, recovered) =
                (Instant::now(), healthy.attempt(&uia, &healthy_target));
            println!("{stage}: elapsed_ms={}, provider_us={provider_us:?}, entered={entered}, accepted={}, healthy_ms={}, healthy_accepted={}",
                elapsed.as_millis(), rejected.is_some(), healthy_start.elapsed().as_millis(), recovered.0.is_some());
            if let Some((text, composing)) = &rejected {
                engine.apply_observation(
                    &target.field,
                    session.observe(text, *composing, 1),
                    gu_core::now(),
                );
                engine.store.flush().unwrap();
            }
            let versions = saved_versions(&store_path);
            assert_eq!(
                (entered.as_str(), recovered.0.as_deref(), recovered.2),
                (stage, Some("x".repeat(1_000_000).as_str()), 1)
            );
            assert_eq!(
                (session.current.as_str(), versions.len()),
                (baseline.as_str(), 1)
            );
            assert_eq!(
                (versions[0].kind, versions[0].text.as_ref()),
                (7, baseline.as_str())
            );
            assert!(
                rejected.is_none() && provider_us.is_some(),
                "{stage}: invalid timeout result"
            );
            assert!(
                elapsed < Duration::from_secs(3),
                "{stage} exceeded the stall budget ({elapsed:?})"
            );
        }
    });
}
#[test]
fn hidden_marshaled_departed_worker_returns_only_verified_text() {
    with_test_uia(|uia| {
        let (fixture, old) = healthy_large_fixture(&uia);
        let worker_read = || {
            let t = old.marshal_departed().unwrap();
            thread::spawn(move || crate::backend::read_departed_on_worker(t, &|| true))
                .join()
                .unwrap()
        };
        assert_eq!(worker_read(), Some(("x".repeat(1_000_000), false)));
        assert_eq!(fixture.state.get_text_calls.load(Relaxed), 1);
        fixture.state.password_after_get_text.store(1, Relaxed);
        assert!(
            worker_read().is_none()
                && old.is_protected_field()
                && fixture.state.get_text_calls.load(Relaxed) == 2
        );
        assert!(worker_read().is_none() && fixture.state.get_text_calls.load(Relaxed) == 2);
    });
}
#[test]
#[ignore = "Cross-process hidden stalled post-check with an independent capture worker"]
fn hidden_departed_worker_releases_capture_while_post_check_stalls() {
    with_test_uia(|uia| {
        let (fixture, _) =
            TimeoutFixtureProcess::spawn(artifact_dir("uia-isolated"), "post-password");
        let old = fixture.target(&uia);
        let old_baseline = uia.read_departed(&old, || true).unwrap().0;
        let (healthy, healthy_target) = healthy_large_fixture(&uia);
        fixture.arm();
        let (target, started) = (old.marshal_departed().unwrap(), Instant::now());
        let worker = thread::spawn(move || {
            crate::backend::read_departed_on_worker(target, &|| {
                started.elapsed() < DEPARTED_OBSERVATION_LIMIT
            })
        });
        let entered = fixture.dir.join("entered");
        wait_until(
            Duration::from_secs(4),
            || entered.is_file() || worker.is_finished(),
            "entered",
        );
        assert_eq!(fs::read_to_string(entered).unwrap(), "post-password");
        let (val, healthy_elapsed, calls) = healthy.attempt(&uia, &healthy_target);
        assert_eq!(
            (val.as_deref(), calls),
            (Some("x".repeat(1_000_000).as_str()), 1)
        );
        assert!(
            !worker.is_finished()
                && worker.join().unwrap().is_none()
                && old_baseline == "x".repeat(17)
        );
        println!(
            "healthy_ms={}, old_worker_ms={}",
            healthy_elapsed.as_millis(),
            started.elapsed().as_millis()
        );
    });
}
#[test]
#[ignore = "Hidden cross-process saturation and late-result regression"]
fn hidden_departed_worker_slots_recover_without_committing_late_results() {
    with_test_uia(|uia| {
        let root = artifact_dir("uia-two-slots");
        let (first, first_win) =
            TimeoutFixtureProcess::spawn(root.join("first"), "held-post-password");
        let (second, second_win) =
            TimeoutFixtureProcess::spawn(root.join("second"), "held-post-password");
        let (first_t, second_t) = (first.target(&uia), second.target(&uia));
        // Resolve duplicate handles before deliberately blocking both providers.
        // Resolving them afterwards times out inside the fixture, before the slot check.
        let (first_again, second_again) = (first.target(&uia), second.target(&uia));
        let (first_identity, first_runtime, healthy) = (
            first_t.identity,
            first_t.runtime_id.clone(),
            Fixture::new(2),
        );
        let healthy_t = healthy.target(&uia);
        let (first_baseline, undo_original) = ("x".repeat(17), "x".repeat(18));
        let mut h = SlotHarness::new(&root, &[&first_t, &second_t, &healthy_t], &first_baseline);
        let (first_key, healthy_key) = (first_t.key.clone(), healthy_t.key.clone());
        h.sessions
            .get_mut(&first_key)
            .unwrap()
            .0
            .undo
            .observe(&undo_original, &first_baseline, 0);
        let (fg, next_fg) = (second_win, first_win);
        first.arm();
        second.arm();
        h.start(first_t, fg, 1);
        first.wait_for_stall();
        h.start(first_again, fg, 1);
        assert_eq!(h.pending.len(), 1, "one worker per PID");
        h.start(second_t, next_fg, 2);
        second.wait_for_stall();
        h.start(second_again, next_fg, 2);
        h.expect_no_event();
        h.start(healthy_t, next_fg, 2);
        assert_eq!(
            (h.pending.len(), healthy.state.get_text_calls.load(Relaxed)),
            (2, 0)
        );
        h.expect_notice("补读名额已满 · 已暂缓");
        assert_eq!(
            (
                h.sessions[&healthy_key].0.current.as_str(),
                h.sessions[&healthy_key].2
            ),
            (first_baseline.as_str(), 1)
        );
        healthy.state.bytes.store(1_000_000, Relaxed);
        let (value, healthy_elapsed, calls) = healthy.attempt(&uia, &healthy.target(&uia));
        assert_eq!(
            (value.as_deref(), calls),
            (Some("x".repeat(1_000_000).as_str()), 1)
        );
        // The COM transaction timeout precedes the observation deadline.
        // Exercise expiration while both real workers are still inside their calls.
        for read in &mut h.pending {
            read.simulate_expiry();
        }
        h.step(next_fg, 2);
        assert_eq!(h.pending.len(), 2, "expired workers still hold their slots");
        h.assert_paste(first.child.id(), "synthetic paste", false);
        h.expect_notice("程序无响应 · 已复制");
        for workers in [&[][..], h.pending.as_slice()] {
            h.assert_copy_fail("synthetic paste on failure", |cb| {
                assert!(!copy_paste_text(
                    workers,
                    &h.backend.signals,
                    first.child.id(),
                    "synthetic paste on failure",
                    cb
                ));
            });
        }
        assert!(h.blocked_undo(
            first_win,
            |t| t.matches_native_edit_focus(first_win),
            |_| panic!("virtual focus")
        ));
        h.expect_notice("程序无响应 · 未执行撤销");
        let mut copied = None;
        assert!(h.blocked_undo(
            first_win,
            |_| true,
            |t| {
                copied = Some(t.to_owned());
                Ok(())
            }
        ));
        assert_eq!(
            (copied.as_deref(), h.sessions[&first_key].0.undo.len()),
            (Some(undo_original.as_str()), 1)
        );
        h.expect_notice("上次确认前原文已复制");
        let (session, touched, revision) = &h.sessions[&first_key];
        let (step, session_timing, snap_before) = (
            session.undo.peek(&session.current).unwrap(),
            (*touched, *revision),
            h.state_snapshot(),
        );
        h.assert_copy_fail(&step.before, |cb| {
            assert!(h.blocked_undo(first_win, |_| true, cb))
        });
        let (session, touched, revision) = &h.sessions[&first_key];
        assert_eq!(
            (
                session.current.as_str(),
                session.undo.len(),
                session.undo.peek(&session.current)
            ),
            (first_baseline.as_str(), 1, Some(step))
        );
        assert_eq!(
            ((*touched, *revision), h.state_snapshot()),
            (session_timing, snap_before)
        );
        eprintln!("copy failure callbacks: paste with and without a pending worker, blocked undo; one attempt and one failure notice per case; undo step, revisions and log preserved");
        h.backend.state.lock().unwrap().enabled = false;
        h.assert_undo_rejected(first_win);
        h.backend.state.lock().unwrap().enabled = true;
        h.sessions.get_mut(&first_key).unwrap().2 += 1;
        h.assert_undo_rejected(first_win);
        h.sessions.get_mut(&first_key).unwrap().2 -= 1;
        uia.protected
            .lock()
            .unwrap()
            .remember(first_identity, 0, &first_runtime);
        let focus_checked = std::cell::Cell::new(false);
        assert!(h.blocked_undo(
            first_win,
            |_| {
                focus_checked.set(true);
                true
            },
            |_| panic!("protected")
        ));
        assert!(focus_checked.get());
        h.expect_notice("程序无响应 · 未执行撤销");
        let getters_before_pause = healthy.state.get_text_calls.load(Relaxed);
        h.set_enabled(false, next_fg, 2, Some(healthy.target(&uia)));
        assert!(!h.backend.state.lock().unwrap().enabled && h.pending.len() == 2);
        h.expect_notice("补读名额已满 · 未补读");
        assert!(
            healthy.state.get_text_calls.load(Relaxed) == getters_before_pause
                && h.sessions.contains_key(&healthy_key)
        );
        assert!(
            clear_sessions_if_paused(&h.backend.state, &h.pending, &mut h.sessions)
                && h.sessions.is_empty()
        );
        first.release();
        second.release();
        h.drain(5, next_fg, 2);
        assert!(
            h.sessions.is_empty()
                && healthy.state.get_text_calls.load(Relaxed) == getters_before_pause
        );
        h.set_enabled(true, next_fg, 2, None);
        assert!(h.backend.state.lock().unwrap().enabled);
        h.assert_paste(first.child.id(), "synthetic paste after release", true);
        assert!(!h.blocked_undo(first_win, |_| panic!("unblocked"), |_| panic!("unblocked")));
        h.expect_no_event();
        assert_eq!(h.deletions(), 0, "late results never reached the log");
        h.sessions
            .insert(healthy_key.clone(), (Session::new(&first_baseline), 0, 1));
        healthy.state.bytes.store(2, Relaxed);
        h.start(healthy.target(&uia), next_fg, 2);
        assert_eq!(h.pending.len(), 1);
        h.sessions.get_mut(&healthy_key).unwrap().2 += 1;
        h.drain(4, next_fg, 2);
        assert_eq!(
            (
                healthy.state.get_text_calls.load(Relaxed),
                h.sessions[&healthy_key].0.current.as_str(),
                h.deletions()
            ),
            (2, first_baseline.as_str(), 0)
        );
        h.start(healthy.target(&uia), first_win, 2);
        assert_eq!(h.pending.len(), 1);
        h.drain(4, first_win, 2);
        assert_eq!(
            (
                healthy.state.get_text_calls.load(Relaxed),
                h.sessions[&healthy_key].0.current.as_str(),
                h.deletions()
            ),
            (3, "xx", 1)
        );
        println!(
            "healthy_ms={}, recovered_slots=2, late_deletions=0, verified_retry_deletions=1",
            healthy_elapsed.as_millis()
        );
    });
}
#[test]
#[ignore = "Hidden synchronous observation probe without desktop focus"]
fn hidden_current_and_virtual_reads_still_wait_for_provider() {
    with_test_uia(|mut uia| {
        let cur_fix = Fixture::new(2);
        let cur = cur_fix.target(&uia);
        cur_fix.state.delay_ms.store(300, Relaxed);
        let started = Instant::now();
        let cur_text =
            cur.read_if(|| unsafe { uia.same_focus_element(&cur, cur.element.clone(), 0) });
        let cur_ms = started.elapsed().as_millis();
        assert_eq!(
            (
                cur_text.unwrap().0,
                cur_fix.state.get_text_calls.load(Relaxed)
            ),
            ("x".repeat(17), 1)
        );
        let fixture = Fixture::spawn(3, true, None);
        let (old, next) = fixture.sibling_targets(&mut uia);
        fixture.state.old_deleted.store(1, Relaxed);
        fixture.state.delay_ms.store(300, Relaxed);
        let started = Instant::now();
        let read = uia.read_between_virtual_targets(&old, &next, |v| v(next.element.clone()));
        let virt_ms = started.elapsed().as_millis();
        assert_eq!(
            (
                read.unwrap().0.as_str(),
                fixture.state.get_text_calls.load(Relaxed),
                fixture.state.sibling_reads.load(Relaxed)
            ),
            ("前后", 1, 0)
        );
        println!("injected_ms=300, current_ms={cur_ms}, virtual_ms={virt_ms}");
    });
}
#[test]
fn hidden_same_window_value_boundary_requires_two_verified_targets() {
    with_test_uia(|mut uia| {
        for (case, expected_calls, accepted) in [
            ("independent fields", 1, true),
            ("old field removed", 0, false),
            ("old RuntimeId replaced", 0, false),
            ("old password unsupported", 1, true),
            ("new password unsupported", 1, true),
            ("old field password", 0, false),
            ("new field password", 0, false),
            ("focus still on old field", 0, false),
            ("old field became password after read", 1, false),
        ] {
            let fixture = Fixture::spawn(3, true, None);
            let (mut old, next) = fixture.sibling_targets(&mut uia);
            assert!(
                old.runtime_id != next.runtime_id
                    && matches!((&old.kind, &next.kind), (Kind::Value(_), Kind::Value(_)))
            );
            let baseline = old.read_if(|| uia.confirm_target(&old)).unwrap().0;
            let mut session = Session::new(&baseline);
            fixture.state.get_text_calls.store(0, Relaxed);
            fixture.state.sibling_reads.store(0, Relaxed);
            fixture.state.old_deleted.store(1, Relaxed);
            match case {
                "old field removed" => fixture.state.old_removed.store(1, Relaxed),
                "old RuntimeId replaced" => unsafe {
                    fixture.state.generation.store(2, Relaxed);
                    let root = uia
                        .automation
                        .ElementFromHandle(desktop::hwnd(fixture.window))
                        .unwrap();
                    let rep = uia.raw_walker.GetFirstChildElement(&root).unwrap();
                    assert_ne!(runtime(&rep).as_deref(), Some(old.runtime_id.as_str()));
                    old.element = rep;
                },
                "old password unsupported" => fixture.state.target_password.store(-2, Relaxed),
                "new password unsupported" => fixture.state.sibling_password.store(-2, Relaxed),
                "old field password" => fixture.state.target_password.store(1, Relaxed),
                "new field password" => fixture.state.sibling_password.store(1, Relaxed),
                "old field became password after read" => {
                    fixture.state.password_after_get_text.store(1, Relaxed)
                }
                _ => {}
            }
            let focus = if case == "focus still on old field" {
                &old
            } else {
                &next
            };
            let obs = uia.read_between_virtual_targets(&old, &next, |v| v(focus.element.clone()));
            assert_eq!(
                (
                    obs.is_some(),
                    fixture.state.get_text_calls.load(Relaxed),
                    fixture.state.sibling_reads.load(Relaxed)
                ),
                (accepted, expected_calls, 0),
                "{case}"
            );
            if let Some((text, composing)) = obs {
                let out = session.observe(&text, composing, 1);
                assert_eq!(
                    (out.deletions.len(), out.deletions[0].text.as_str()),
                    (1, "合成末次删除")
                );
            }
            assert_eq!(
                session.current,
                if accepted {
                    "前后"
                } else {
                    baseline.as_str()
                }
            );
        }
    });
}
#[test]
fn hidden_fragment_depth_and_replaced_runtime() {
    with_test_uia(|uia| {
        let fixture = Fixture::new(2);
        let old = fixture.target(&uia);
        fixture.assert_attempt(&uia, &old, Some("xxxxxxxxxxxxxxxxx"), 1);
        fixture.state.generation.store(2, Relaxed);
        let mut rep = fixture.target(&uia);
        assert_ne!(rep.key, old.key);
        rep.runtime_id = old.runtime_id.clone();
        fixture.assert_attempt(&uia, &rep, None, 0);
        let deep_ok = Fixture::new(24);
        deep_ok.assert_attempt(&uia, &deep_ok.target(&uia), Some("xxxxxxxxxxxxxxxxx"), 1);
        let too_deep = Fixture::new(UIA_ANCESTOR_LIMIT + 1);
        too_deep.assert_attempt(&uia, &too_deep.target(&uia), Some("xxxxxxxxxxxxxxxxx"), 1);
    });
}
#[test]
fn hidden_fragment_rejects_password_error_protection_and_pid_mismatch() {
    with_test_uia(|uia| {
        for mode in [1, 2] {
            let fixture = Fixture::new(3);
            if mode == 2 {
                fixture
                    .state
                    .ancestor_pid
                    .store(std::process::id() as i32 + 1, Relaxed);
            } else {
                fixture.state.ancestor_password.store(mode, Relaxed);
            }
            let target = fixture.target(&uia);
            let anc = unsafe { uia.raw_walker.GetParentElement(&target.element).unwrap() };
            match mode {
                1 => {
                    assert_eq!(unsafe { explicit_password(&anc) }, Some(true));
                    fixture.assert_attempt(&uia, &target, None, 0);
                }
                _ => {
                    assert_eq!(
                        unsafe { anc.CurrentProcessId().unwrap() },
                        std::process::id() as i32 + 1
                    );
                    fixture.assert_attempt(&uia, &target, Some("xxxxxxxxxxxxxxxxx"), 1);
                }
            }
            assert_eq!(target.is_protected_field(), mode == 1, "mode {mode}");
        }
    });
}
#[test]
fn hidden_draft_protection_checks_before_and_after_departed_read() {
    // Reuse the actual worker, session and flush path. Only explicit password signals pause capture;
    // controls with missing or erroring password metadata must be collected without data loss.
    let mut protected_attempts = 0;
    let mut accepted_unsafe = Vec::new();
    for (case, leaf, parent, after_read, expected_calls, should_collect) in [
        ("ordinary", 0, 0, 0, 1, true),
        ("password", 1, 0, 0, 0, false),
        ("unsupported", -2, 0, 0, 1, true),
        ("property error", -1, 0, 0, 1, true),
        ("protected ancestor", 0, 1, 0, 0, false),
        ("newly protected", 0, 0, 1, 1, false),
        ("lost metadata", 0, 0, -2, 1, true),
    ] {
        with_test_uia(|uia| {
            let dir = std::env::temp_dir().join(format!("draft-guard-{}", gu_core::id()));
            let (fixture, next) = (Fixture::new(3), Fixture::new(2));
            let target = fixture.target(&uia);
            let key = target.key.clone();
            let mut h = SlotHarness::new(&dir, &[&target], "");
            fixture.state.target_password.store(leaf, Relaxed);
            fixture.state.ancestor_password.store(parent, Relaxed);
            fixture
                .state
                .password_after_get_text
                .store(after_read, Relaxed);
            h.start(target, next.window, 1);
            assert_eq!(h.pending.len(), 1, "{case}");
            h.drain(5, next.window, 1);
            assert_eq!(
                fixture.state.get_text_calls.load(Relaxed),
                expected_calls,
                "{case}"
            );
            let session = &h.sessions[&key].0;
            let memory = h.backend.state.lock().unwrap().engine.store.chains.len();
            let disk = saved_versions(&h.log_path);
            if should_collect {
                assert_eq!(session.current, "x".repeat(17), "{case}");
                assert_eq!((memory, disk.len()), (1, 1), "{case}");
                assert_eq!(disk[0].text.as_ref(), session.current, "{case}");
            } else {
                protected_attempts += 1;
                if !session.current.is_empty() || memory != 0 || !disk.is_empty() {
                    accepted_unsafe.push(case);
                }
            }
            drop(h);
            fs::remove_dir_all(dir).unwrap();
        });
    }
    println!(
        "离开窗口补读，明确受保护的正文误收 {}/{protected_attempts}",
        accepted_unsafe.len()
    );
    assert!(accepted_unsafe.is_empty(), "{accepted_unsafe:?}");
}
#[test]
fn hidden_recovery_preserves_only_verified_committed_text_once() {
    with_test_uia(|uia| {
        let dir = std::env::temp_dir().join(format!("globalundo-checkpoint-{}", gu_core::id()));
        let fixture = Fixture::new(2);
        let target = fixture.target(&uia);
        let h = SlotHarness::new(&dir, &[&target], "");
        let mut session = Session::new("已经确认的完整草稿");
        let preserve = |session: &Session| {
            crate::backend::preserve_verified_text(
                &h.backend.state,
                &h.backend.signals,
                &target,
                session,
            )
        };
        preserve(&session);
        preserve(&session);
        session.current = "未提交的输入法候选".into();
        session.composing = true;
        preserve(&session);
        session.composing = false;
        target.quarantine();
        preserve(&session);
        let store = Store::open(&h.log_path).unwrap();
        let items = gu_core::history_from(store.chains.values().map(Arc::as_ref));
        assert_eq!(items.len(), 1);
        assert_eq!(&*items[0].snapshot.text, "已经确认的完整草稿");
        drop(h);
        let _ = fs::remove_dir_all(dir);
    });
}

#[test]
fn hidden_departed_text_survives_image_only_write_failure() {
    use crate::platform::clipboard_image::{encode_rgba_png, sha256_hex};

    for fail_image in [false, true] {
        with_test_uia(|uia| {
            let dir = std::env::temp_dir().join(format!("isolated-draft-{}", gu_core::id()));
            let (fixture, next) = (Fixture::new(3), Fixture::new(2));
            let target = fixture.target(&uia);
            let mut harness = SlotHarness::new(&dir, &[&target], "");
            let png = encode_rgba_png(1, 1, &[20, 66, 220, 255]).unwrap();
            let sha = sha256_hex(&png);
            let path = gu_core::image_store::image_path(&dir.join("data"), &sha).unwrap();
            if fail_image {
                fs::create_dir_all(&path).unwrap();
            }
            let image = crate::platform::desktop::RichClipboardRead::Image {
                formats: None,
                png,
                sha256: sha,
                width: 1,
                height: 1,
                format: "PNG".into(),
                source_path: String::new(),
                source_title: "fixture".into(),
                seq: 123,
            };
            crate::backend::record_clipboard_monitor_read(
                &harness.backend.state,
                image,
                Instant::now(),
                None,
            )
            .unwrap();
            assert_eq!(harness.backend.state.lock().unwrap().error, fail_image);
            harness.start(target, next.window, 1);
            assert_eq!(harness.pending.len(), 1);
            harness.drain(5, next.window, 1);
            let reads = fixture.state.get_text_calls.load(Relaxed);
            if fail_image {
                fs::remove_dir(&path).unwrap();
            }
            harness
                .backend
                .command(crate::backend::Command::SaveFavorite {
                    formats: None,
                    text: "other text".into(),
                    app: "test".into(),
                    category: "test".into(),
                });
            assert!(!harness.backend.state.lock().unwrap().error);
            assert!(path.is_file());
            let disk = saved_versions(&harness.log_path);
            assert!(disk.iter().any(|s| s.text.as_ref() == "x".repeat(17)));
            assert!(disk.iter().any(|s| s.text.as_ref() == "other text"));
            assert_eq!(reads, 1);
            drop(harness);
            fs::remove_dir_all(dir).unwrap();
        });
    }
}
#[test]
fn hidden_fragment_requires_explicit_false_for_discovery_and_reading() {
    with_test_uia(|mut uia| {
        for leaf in [true, false] {
            for mode in [0, -2, -1, 1] {
                let fixture = Fixture::new(3);
                let old = fixture.target(&uia);
                (if leaf {
                    &fixture.state.target_password
                } else {
                    &fixture.state.ancestor_password
                })
                .store(mode, Relaxed);
                let allowed = mode != 1;
                unsafe {
                    let found = find_cached(&mut uia, old.identity, 0, &old.element);
                    if allowed {
                        let t = found
                            .unwrap()
                            .expect("unconfirmed or ordinary synthetic target must be collected");
                        assert!(uia.same_focus_element(&t, old.element.clone(), 0));
                        assert!(t
                            .read_if(|| uia.same_focus_element(&t, old.element.clone(), 0))
                            .is_some());
                        assert_eq!(fixture.state.get_text_calls.load(Relaxed), 1);
                    } else {
                        let skipped = found
                            .err()
                            .expect("explicitly protected control must be skipped");
                        assert_eq!(skipped.control, FocusKind::Editor);
                        assert_eq!(skipped.issue, ProbeIssue::Protected);
                        assert!(
                            !uia.same_focus_element(&old, old.element.clone(), 0),
                            "leaf={leaf}, mode={mode}"
                        );
                        assert!(old
                            .read_if(|| uia.same_focus_element(&old, old.element.clone(), 0))
                            .is_none());
                        assert_eq!(fixture.state.get_text_calls.load(Relaxed), 0);
                    }
                }
                fixture.assert_attempt(
                    &uia,
                    &old,
                    allowed.then_some("xxxxxxxxxxxxxxxxx"),
                    usize::from(allowed),
                );
            }
        }
    });
}

#[test]
fn hidden_password_only_blocks_its_own_virtual_field() {
    with_test_uia(|mut uia| unsafe {
        let fixture = Fixture::spawn(3, true, None);
        let (password, plain) = fixture.sibling_targets(&mut uia);
        let id = password.identity;
        fixture.state.target_password.store(1, Relaxed);
        assert!(find_cached(&mut uia, id, 0, &password.element).is_err());
        fixture.state.target_password.store(0, Relaxed);
        assert!(find_cached(&mut uia, id, 0, &password.element).is_err());
        fixture.assert_attempt(&uia, &password, None, 0);
        let ordinary = find_cached(&mut uia, id, 0, &plain.element)
            .unwrap()
            .unwrap();
        assert!(uia.same_focus_element(&ordinary, plain.element.clone(), 0));
        assert_eq!(uia.read_departed(&ordinary, || true).unwrap().0, "合成新框");
        assert_eq!(fixture.state.get_text_calls.load(Relaxed), 0);
        fixture.state.sibling_password.store(-2, Relaxed);
        let unsupported_ok = find_cached(&mut uia, id, 0, &plain.element)
            .unwrap()
            .unwrap();
        assert_eq!(
            uia.read_departed(&unsupported_ok, || true).unwrap().0,
            "合成新框"
        );
        assert_eq!(fixture.state.sibling_reads.load(Relaxed), 2);
    });
}

#[test]
fn hidden_password_discovered_between_metadata_queries_stays_protected() {
    with_test_uia(|mut uia| unsafe {
        let fixture = Fixture::spawn(3, true, None);
        let (old, plain) = fixture.sibling_targets(&mut uia);
        assert_eq!(old.native_window, 0);
        fixture
            .state
            .password_after_property_query
            .store(true, Relaxed);
        let blocked = uia
            .find_in_focus(old.identity, "synthetic", 0, old.element.clone())
            .err()
            .expect("password enabled after the first metadata query");
        assert_eq!(blocked.issue, ProbeIssue::Protected);
        assert_eq!(fixture.state.get_text_calls.load(Relaxed), 0);
        fixture.state.target_password.store(0, Relaxed);
        let blocked = find_cached(&mut uia, old.identity, 0, &old.element)
            .err()
            .expect("the same virtual field remains protected after unmasking");
        assert_eq!(blocked.issue, ProbeIssue::ProtectedControl);
        fixture.assert_attempt(&uia, &old, None, 0);
        let ordinary = find_cached(&mut uia, plain.identity, 0, &plain.element)
            .unwrap()
            .unwrap();
        assert_eq!(uia.read_departed(&ordinary, || true).unwrap().0, "合成新框");
    });
}

#[test]
fn hidden_probe_rechecks_identity_and_never_reads_unverified_text() {
    with_test_uia(|mut uia| unsafe {
        let fixture = Fixture::new(3);
        let t = fixture.target(&uia);
        let state = &fixture.state;
        let probe = |u: &mut Uia| find_cached(u, t.identity, 0, &t.element);
        // Multi-PID renderer trees (e.g. QQNT / Electron) and missing IsPassword metadata must be collected.
        state
            .ancestor_pid
            .store(std::process::id() as i32 + 1, Relaxed);
        let multi_pid_ok = probe(&mut uia).unwrap().unwrap();
        fixture.assert_attempt(&uia, &multi_pid_ok, Some("xxxxxxxxxxxxxxxxx"), 1);
        state.ancestor_pid.store(0, Relaxed);
        state.target_password.store(-2, Relaxed);
        let missing_pw_ok = probe(&mut uia).unwrap().unwrap();
        fixture.assert_attempt(&uia, &missing_pw_ok, Some("xxxxxxxxxxxxxxxxx"), 1);
        state.target_password.store(0, Relaxed);
        let verified = probe(&mut uia).unwrap().unwrap();
        fixture.assert_attempt(&uia, &verified, Some("xxxxxxxxxxxxxxxxx"), 1);

        // Explicit IsPassword=true immediately blocks and stays quarantined after unmasking.
        state.target_password.store(1, Relaxed);
        let blocked = find_cached(&mut uia, t.identity, 0, &t.element)
            .err()
            .unwrap();
        assert_eq!(blocked.issue, ProbeIssue::Protected);
        state.target_password.store(0, Relaxed);
        let blocked = find_cached(&mut uia, t.identity, 0, &t.element)
            .err()
            .unwrap();
        assert_eq!(blocked.issue, ProbeIssue::ProtectedControl);
        fixture.assert_attempt(&uia, &verified, None, 0);
    });
}
#[test]
fn hidden_fragment_retains_slow_large_text_only_after_revalidation() {
    with_test_uia(|uia| {
        let fixture = Fixture::new(2);
        let (target, large) = (fixture.target(&uia), "x".repeat(1_000_000));
        fixture.state.bytes.store(1_000_000, Relaxed);
        fixture.state.delay_ms.store(80, Relaxed);
        fixture.assert_attempt(&uia, &target, Some(&large), 1);
        fixture.state.get_text_calls.store(0, Relaxed);
        assert!(uia
            .read_departed(&target, || fixture.state.get_text_calls.load(Relaxed) == 0)
            .is_none());
        assert_eq!(fixture.state.get_text_calls.load(Relaxed), 1);
        fixture.state.bytes.store(1_000_001, Relaxed);
        fixture.assert_attempt(&uia, &target, None, 1);
        fixture.state.bytes.store(1_000_000, Relaxed);
        fixture.state.target_password.store(0, Relaxed);
        fixture.state.password_after_get_text.store(1, Relaxed);
        fixture.assert_attempt(&uia, &target, None, 1);
    });
}
#[test]
fn hidden_system_edit_password_metadata() {
    with_test_uia(|mut uia| unsafe {
        struct Win(HWND);
        impl Drop for Win {
            fn drop(&mut self) {
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }
        let mk = |cls: PCWSTR, style: WINDOW_STYLE, parent: Option<HWND>| {
            Win(create_hidden_window(
                cls,
                w!("synthetic-system-edit"),
                style,
                80,
                30,
                parent,
                None,
            ))
        };
        let (top_edit, root) = (
            mk(w!("Edit"), WS_POPUP, None),
            mk(w!("Static"), WS_POPUP, None),
        );
        let nested = mk(w!("Static"), WS_CHILD, Some(root.0));
        let button = mk(w!("Button"), WS_CHILD, Some(root.0));
        let cached = uia
            .automation
            .ElementFromHandleBuildCache(button.0, &uia.cache)
            .unwrap();
        assert_eq!(FocusKind::from_cache(&cached), FocusKind::Navigation);
        let (child_edit, pw_edit) = (
            mk(w!("Edit"), WS_CHILD, Some(nested.0)),
            mk(w!("Edit"), WS_CHILD | WINDOW_STYLE(0x20), Some(nested.0)),
        );
        let (pid, started) = (
            std::process::id(),
            desktop::process_started_at(std::process::id()).unwrap(),
        );
        for (label, edit, win, is_pw) in [
            ("top-level", top_edit.0, top_edit.0, false),
            ("nested", child_edit.0, root.0, false),
            ("nested password", pw_edit.0, root.0, true),
        ] {
            assert!(!IsWindowVisible(edit).as_bool());
            let (identity, el) = (
                WindowIdentity {
                    window: desktop::value(win),
                    pid,
                    started,
                },
                uia.automation.ElementFromHandle(edit).unwrap(),
            );
            let (pw, verified) = (
                explicit_password(&el),
                uia.confirm_uia_window(identity, &el).is_ok(),
            );
            let target = find_cached(&mut uia, identity, desktop::value(edit), &el);
            let (accepted, read) = (
                matches!(&target, Ok(Some(_))),
                target
                    .ok()
                    .flatten()
                    .and_then(|t| uia.read_departed(&t, || true).map(|(s, _)| s)),
            );
            println!(
                "{label}: password={pw:?}, verified={verified}, target={accepted}, read={}",
                read.is_some()
            );
            if is_pw || !verified {
                assert!(!accepted && read.is_none());
            } else if let Some(text) = read {
                assert_eq!(text, "synthetic-system-edit");
            }
        }
        let id = WindowIdentity {
            window: desktop::value(root.0),
            pid,
            started,
        };
        let child = uia.automation.ElementFromHandle(child_edit.0).unwrap();
        let ordinary = find_cached(&mut uia, id, desktop::value(child_edit.0), &child)
            .unwrap()
            .unwrap();
        assert_eq!(
            uia.read_departed(&ordinary, || true).unwrap().0,
            "synthetic-system-edit"
        );
    });
}
#[test]
#[ignore = "Hidden synthetic TextPattern latency probe; no focus or keyboard activity"]
fn hidden_fragment_text_pattern_latency() {
    with_test_uia(|uia| {
        let fixture = Fixture::new(2);
        let target = fixture.target(&uia);
        fixture.assert_attempt(&uia, &target, Some("xxxxxxxxxxxxxxxxx"), 1);
        println!("bytes,delay_ms,round,caller_ms,get_text_calls,accepted");
        for bytes in [10_000, 100_000, 1_000_000] {
            fixture.state.bytes.store(bytes, Relaxed);
            for delay_ms in [0, 30, 80, 300] {
                fixture.state.delay_ms.store(delay_ms, Relaxed);
                for round in 1..=3 {
                    let (text, elapsed, calls) = fixture.attempt(&uia, &target);
                    assert_eq!(
                        (text.as_deref(), calls),
                        (Some("x".repeat(bytes).as_str()), 1)
                    );
                    println!(
                        "{bytes},{delay_ms},{round},{:.3},{calls},{}",
                        elapsed.as_secs_f64() * 1000.,
                        text.is_some()
                    );
                }
            }
        }
    });
}
