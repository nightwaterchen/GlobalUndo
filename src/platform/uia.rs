use super::desktop;
use crate::core::Field;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use windows::{
    core::{AgileReference, Interface, BSTR},
    Win32::{
        Foundation::*,
        System::{
            Com::*,
            Ole::*,
            Variant::{VARIANT, VT_BOOL},
        },
        UI::{
            Accessibility::*,
            WindowsAndMessaging::{GetAncestor, GetDlgCtrlID, GA_PARENT},
        },
    },
};

struct ComMtaGuard;
impl Drop for ComMtaGuard {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

pub struct Uia {
    automation: IUIAutomation,
    cache: IUIAutomationCacheRequest,
    raw_walker: IUIAutomationTreeWalker,
    negative: HashMap<String, u64>,
    protected: Arc<Mutex<ProtectedFields>>,
    // Declared last so all COM interfaces above drop before `CoUninitialize`.
    _com: Option<ComMtaGuard>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct WindowIdentity {
    window: isize,
    pid: u32,
    started: u64,
}

const UIA_ANCESTOR_LIMIT: usize = 48;
// Leave headroom for the 300 ms slow-editor fixture. A timed out read is never trusted.
pub(crate) const UIA_TRANSACTION_TIMEOUT_MS: u32 = 800;
const LIVE_FOCUS_MATCH_DEPTH: usize = 16;
const NEGATIVE_CACHE_MS: u64 = 1_500;

fn uia_read_result<T>(
    stage: &'static str,
    started: Instant,
    result: windows::core::Result<T>,
) -> Option<T> {
    if result
        .as_ref()
        .is_err_and(|e| e.code().0 as u32 == UIA_E_TIMEOUT)
    {
        crate::metrics::record(stage, None, started.elapsed(), u64::from(UIA_E_TIMEOUT), 0);
    }
    result.ok()
}
fn guarded_observation<T>(
    permitted: impl Fn() -> bool,
    read: impl FnOnce() -> Option<T>,
) -> Option<T> {
    permitted().then_some(())?;
    let observation = read()?;
    permitted().then_some(observation)
}
fn same_departed_identity(
    expected_start: u64,
    actual_start: Option<u64>,
    expected_runtime: Option<&str>,
    actual_runtime: Option<&str>,
) -> bool {
    actual_start == Some(expected_start)
        && expected_runtime.is_none_or(|e| actual_runtime == Some(e))
}
fn owns_native(window: isize, native: isize, pid: u32) -> bool {
    native != 0 && (native == window || desktop::native_child(window, native, pid))
}
unsafe fn element_has_hwnd(el: &IUIAutomationElement, hwnd: isize) -> bool {
    el.CurrentNativeWindowHandle()
        .is_ok_and(|h| desktop::value(h) == hwnd)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PasswordState {
    Clear,
    NotSupported,
    Protected,
    Unavailable,
}
impl PasswordState {
    fn allows_capture(self) -> bool {
        matches!(self, Self::Clear | Self::NotSupported)
    }
}

#[derive(Clone, Copy)]
struct Ancestor {
    pid: i32,
    password: Option<bool>,
    hwnd: isize,
}

fn has_window_anchor<N>(
    mut node: N,
    _pid: i32,
    _allow_uwp_root: bool,
    mut inspect: impl FnMut(&N) -> Option<Ancestor>,
    parent: impl Fn(&N) -> Option<N>,
    is_window: impl Fn(isize, i32) -> bool,
) -> bool {
    for depth in 0..UIA_ANCESTOR_LIMIT {
        let Some(info) = inspect(&node) else {
            return false;
        };
        if info.password == Some(true) {
            return false;
        }
        if info.hwnd != 0 {
            return is_window(info.hwnd, info.pid);
        }
        if depth + 1 == UIA_ANCESTOR_LIMIT {
            return true;
        }
        let Some(next) = parent(&node) else {
            return true;
        };
        node = next;
    }
    true
}

enum ProtectedId {
    Native {
        handle: isize,
        parent: isize,
        id: i32,
        origin: (i32, i32),
    },
    Virtual(String),
}

fn child_origin(handle: isize, parent: isize) -> (i32, i32) {
    let (child, container) = (desktop::rect(handle), desktop::rect(parent));
    (child.left - container.left, child.top - container.top)
}

#[derive(Default)]
struct ProtectedFields {
    fields: HashMap<WindowIdentity, Vec<ProtectedId>>,
}
impl ProtectedFields {
    fn blocks(&self, window: WindowIdentity, native: isize, runtime_id: &str) -> bool {
        self.fields.get(&window).is_some_and(|fields| {
            fields.iter().any(|field| match field {
                ProtectedId::Virtual(id) => id == runtime_id,
                ProtectedId::Native {
                    handle,
                    parent,
                    id,
                    origin,
                } => {
                    // A reveal button can recreate the child in the same dialog slot.
                    *handle == native
                        || (native != 0
                            && *parent != 0
                            && !desktop::valid(*handle)
                            && unsafe {
                                let child = desktop::hwnd(native);
                                desktop::value(GetAncestor(child, GA_PARENT)) == *parent
                                    && GetDlgCtrlID(child) == *id
                                    && (*id > 0 || child_origin(native, *parent) == *origin)
                            })
                }
            })
        })
    }
    fn remember(&mut self, window: WindowIdentity, native: isize, runtime_id: &str) {
        if self.blocks(window, native, runtime_id) {
            return;
        }
        let field = if native != 0 {
            let child = desktop::hwnd(native);
            let parent = if native == window.window {
                0
            } else {
                unsafe { desktop::value(GetAncestor(child, GA_PARENT)) }
            };
            ProtectedId::Native {
                handle: native,
                parent,
                id: unsafe { GetDlgCtrlID(child) },
                origin: child_origin(native, parent),
            }
        } else if !runtime_id.is_empty() {
            ProtectedId::Virtual(runtime_id.to_owned())
        } else {
            return;
        };
        if self.fields.len() >= 128 {
            self.fields
                .retain(|old, _| desktop::valid(old.window) && desktop::pid(old.window) == old.pid);
        }
        self.fields.entry(window).or_default().push(field);
    }
}

// Diagnostic categories only. No category can grant permission to read text.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeIssue {
    Protected,
    ProtectedControl,
    FocusChanged,
    FocusUnavailable,
    FocusTimeout,
    WindowUnverified,
    RuntimeMissing,
    PasswordUnsupported,
    PasswordQueryFailed,
}
#[inline]
fn is_non_text_control(ty: UIA_CONTROLTYPE_ID) -> bool {
    [
        UIA_ButtonControlTypeId,
        UIA_MenuControlTypeId,
        UIA_MenuItemControlTypeId,
        UIA_TabItemControlTypeId,
        UIA_ScrollBarControlTypeId,
        UIA_ToolBarControlTypeId,
        UIA_SliderControlTypeId,
        UIA_ProgressBarControlTypeId,
        UIA_ThumbControlTypeId,
        UIA_SeparatorControlTypeId,
        UIA_CheckBoxControlTypeId,
        UIA_RadioButtonControlTypeId,
        UIA_ListItemControlTypeId,
        UIA_TreeItemControlTypeId,
        UIA_HyperlinkControlTypeId,
        UIA_ImageControlTypeId,
        UIA_TitleBarControlTypeId,
        UIA_StatusBarControlTypeId,
        UIA_HeaderControlTypeId,
        UIA_HeaderItemControlTypeId,
    ]
    .contains(&ty)
}

#[inline]
fn normalize_virtual_text(s: String) -> String {
    if !s.is_empty() && s.bytes().all(|b| matches!(b, b'\n' | b'\r')) {
        String::new()
    } else {
        s
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FocusKind {
    Editor,
    Navigation,
    Other,
    Unknown,
}
impl FocusKind {
    fn from_cache(element: &IUIAutomationElement) -> Self {
        let Ok(ty) = (unsafe {
            element
                .CachedControlType()
                .or_else(|_| element.CurrentControlType())
        }) else {
            return Self::Unknown;
        };
        if [UIA_EditControlTypeId, UIA_DocumentControlTypeId].contains(&ty) {
            Self::Editor
        } else if is_non_text_control(ty) {
            Self::Navigation
        } else {
            Self::Other
        }
    }
}

#[derive(Debug)]
pub struct ProtectedField {
    window: isize,
    pub(crate) native: isize,
    pub(crate) issue: ProbeIssue,
    pub(crate) control: FocusKind,
}
impl ProtectedField {
    fn separates_native(&self, old_window: isize, old_edit: isize, focused: isize) -> bool {
        old_window == self.window
            && old_edit != 0
            && old_edit != self.native
            && self.native != 0
            && self.native == focused
    }
    fn skipped(window: isize, issue: ProbeIssue, control: FocusKind) -> Self {
        skipped_secure_field();
        Self {
            window,
            native: 0,
            issue,
            control,
        }
    }
}

fn skipped_secure_field() {
    crate::metrics::record("secure_field_skipped", None, Duration::ZERO, 0, 0);
}
fn quarantine(
    protected: &Mutex<ProtectedFields>,
    identity: WindowIdentity,
    native: isize,
    runtime_id: &str,
) {
    protected
        .lock()
        .unwrap()
        .remember(identity, native, runtime_id);
    skipped_secure_field();
}

unsafe fn query_password(element: &IUIAutomationElement) -> PasswordState {
    let started = Instant::now();
    let result = element.GetCurrentPropertyValueEx(UIA_IsPasswordPropertyId, true);
    let elapsed = started.elapsed();
    let timed_out = elapsed >= Duration::from_millis(u64::from(UIA_TRANSACTION_TIMEOUT_MS));
    if timed_out {
        let hr = result.as_ref().err().map_or(0, |e| e.code().0 as u32);
        crate::metrics::record("uia_password_slow", None, elapsed, u64::from(hr), 0);
    }
    let value = match uia_read_result("uia_password_timeout", started, result) {
        Some(v) if !timed_out => v,
        Some(_) => return PasswordState::Unavailable,
        None => {
            let hr = element
                .CurrentControlType()
                .err()
                .map_or(0, |e| e.code().0 as u32);
            return if timed_out || hr == UIA_E_TIMEOUT || hr == UIA_E_ELEMENTNOTAVAILABLE {
                PasswordState::Unavailable
            } else {
                PasswordState::NotSupported
            };
        }
    };
    let data = &*value.Anonymous.Anonymous;
    if data.vt == VT_BOOL {
        if data.Anonymous.boolVal.0 != 0 {
            PasswordState::Protected
        } else {
            PasswordState::Clear
        }
    } else {
        PasswordState::NotSupported
    }
}
#[cfg(test)]
unsafe fn explicit_password(element: &IUIAutomationElement) -> Option<bool> {
    match query_password(element) {
        PasswordState::Clear => Some(false),
        PasswordState::Protected => Some(true),
        PasswordState::NotSupported | PasswordState::Unavailable => None,
    }
}

pub struct Target {
    pub key: String,
    pub window: isize,
    pub pid: u32,
    pub field: Field,
    pub bounds: RECT,
    element: IUIAutomationElement,
    runtime_id: String,
    native_window: isize,
    composition: Option<IUIAutomationTextEditPattern>,
    kind: Kind,
    identity: WindowIdentity,
    protected: Arc<Mutex<ProtectedFields>>,
}
enum Kind {
    Value(IUIAutomationValuePattern),
    Text(IUIAutomationTextPattern),
    Legacy(isize),
    Native(isize),
}

pub(crate) struct DepartedTarget {
    element: AgileReference<IUIAutomationElement>,
    runtime_id: String,
    native_window: isize,
    identity: WindowIdentity,
    kind: DepartedKind,
    composition: Option<AgileReference<IUIAutomationTextEditPattern>>,
    protected: Arc<Mutex<ProtectedFields>>,
}
enum DepartedKind {
    Value(AgileReference<IUIAutomationValuePattern>),
    Text(AgileReference<IUIAutomationTextPattern>),
    Legacy(isize),
    Native(isize),
}

impl DepartedTarget {
    pub(crate) fn read(
        &self,
        mut uia: Uia,
        still_departed: impl Fn() -> bool,
    ) -> Option<(String, bool)> {
        if !still_departed()
            || self.protected.lock().unwrap().blocks(
                self.identity,
                self.native_window,
                &self.runtime_id,
            )
        {
            return None;
        }
        let kind = match &self.kind {
            DepartedKind::Value(p) => Kind::Value(p.resolve().ok()?),
            DepartedKind::Text(p) => Kind::Text(p.resolve().ok()?),
            DepartedKind::Legacy(h) => Kind::Legacy(*h),
            DepartedKind::Native(h) => Kind::Native(*h),
        };
        let old = Target {
            key: String::new(),
            window: self.identity.window,
            pid: self.identity.pid,
            field: Field::default(),
            bounds: RECT::default(),
            element: self.element.resolve().ok()?,
            runtime_id: self.runtime_id.clone(),
            native_window: self.native_window,
            composition: self
                .composition
                .as_ref()
                .map(AgileReference::resolve)
                .transpose()
                .ok()?,
            kind,
            identity: self.identity,
            protected: self.protected.clone(),
        };
        uia.protected = self.protected.clone();
        uia.read_departed(&old, still_departed)
    }
}

impl Uia {
    fn protected_native_focus(&self, identity: WindowIdentity, native: isize) -> bool {
        if desktop::native_password(native) {
            quarantine(&self.protected, identity, native, "");
            return true;
        }
        native != 0 && self.protected.lock().unwrap().blocks(identity, native, "")
    }
    #[allow(clippy::too_many_arguments)]
    fn build_target(
        &self,
        identity: WindowIdentity,
        key: String,
        process: &str,
        label: String,
        bounds: RECT,
        element: IUIAutomationElement,
        runtime_id: String,
        native_window: isize,
        composition: Option<IUIAutomationTextEditPattern>,
        kind: Kind,
    ) -> Target {
        let field = Field {
            key: key.clone(),
            app: process.into(),
            title: desktop::title(identity.window),
            label,
        };
        Target {
            key,
            window: identity.window,
            pid: identity.pid,
            field,
            bounds,
            element,
            runtime_id,
            native_window,
            composition,
            kind,
            identity,
            protected: self.protected.clone(),
        }
    }
    unsafe fn with_live_focus(
        &self,
        identity: WindowIdentity,
        check: impl FnOnce(IUIAutomationElement, isize) -> bool,
    ) -> bool {
        if desktop::foreground() != identity.window {
            return false;
        }
        let native = desktop::focus(identity.window);
        if self.protected_native_focus(identity, native) {
            return false;
        }
        self.automation.GetFocusedElement().is_ok_and(|f| {
            check(f, native)
                && desktop::foreground() == identity.window
                && desktop::focus(identity.window) == native
        })
    }

    pub fn new() -> windows::core::Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            let guard = ComMtaGuard;
            let mut uia = Self::in_current_mta()?;
            uia._com = Some(guard);
            Ok(uia)
        }
    }

    pub(crate) fn in_current_mta() -> windows::core::Result<Self> {
        unsafe {
            let automation: IUIAutomation2 =
                CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
            automation.SetConnectionTimeout(UIA_TRANSACTION_TIMEOUT_MS)?;
            automation.SetTransactionTimeout(UIA_TRANSACTION_TIMEOUT_MS)?;
            let automation: IUIAutomation = automation.cast()?;
            let cache = automation.CreateCacheRequest()?;
            for p in [
                UIA_ControlTypePropertyId,
                UIA_NativeWindowHandlePropertyId,
                UIA_BoundingRectanglePropertyId,
                UIA_NamePropertyId,
                UIA_IsValuePatternAvailablePropertyId,
                UIA_IsTextPatternAvailablePropertyId,
                UIA_ValueIsReadOnlyPropertyId,
            ] {
                cache.AddProperty(p)?;
            }
            cache.AddPattern(UIA_ValuePatternId)?;
            cache.AddPattern(UIA_TextPatternId)?;
            let raw_walker = automation.RawViewWalker()?;
            Ok(Self {
                automation,
                cache,
                raw_walker,
                negative: HashMap::new(),
                protected: Arc::default(),
                _com: None,
            })
        }
    }

    pub fn clear_negative(&mut self) {
        self.negative.clear();
    }

    pub fn find(
        &mut self,
        window: isize,
        process: &str,
        start: u64,
    ) -> Result<Option<Target>, ProtectedField> {
        unsafe {
            let identity = WindowIdentity {
                window,
                pid: desktop::pid(window),
                started: start,
            };
            if desktop::foreground() != window {
                return Ok(None);
            }
            let native = desktop::focus(window);
            if desktop::native_password(native) {
                quarantine(&self.protected, identity, native, "");
                return Err(ProtectedField {
                    window,
                    native,
                    issue: ProbeIssue::Protected,
                    control: FocusKind::Editor,
                });
            }
            if native != 0 && self.protected.lock().unwrap().blocks(identity, native, "") {
                return Err(ProtectedField::skipped(
                    window,
                    ProbeIssue::ProtectedControl,
                    FocusKind::Unknown,
                ));
            }
            let focused_result = if owns_native(window, native, identity.pid)
                && desktop::native_edit(native, identity.pid)
            {
                self.automation
                    .ElementFromHandleBuildCache(desktop::hwnd(native), &self.cache)
                    .or_else(|_| self.automation.GetFocusedElement())
            } else {
                self.automation.GetFocusedElement()
            };
            let focused = match focused_result {
                Ok(el) => el,
                Err(e) => {
                    if owns_native(window, native, identity.pid)
                        && desktop::native_edit(native, identity.pid)
                    {
                        if let Ok(el) = self
                            .automation
                            .ElementFromHandleBuildCache(desktop::hwnd(native), &self.cache)
                        {
                            let base = format!("{}:{start}:{window}:", identity.pid);
                            let focus_id = runtime_or_fallback(&el, native);
                            let key = format!("{base}native:{native}");
                            return Ok(Some(self.build_target(
                                identity,
                                key,
                                process,
                                String::new(),
                                desktop::rect(native),
                                el,
                                focus_id,
                                native,
                                None,
                                Kind::Native(native),
                            )));
                        }
                    }
                    let issue = if e.code().0 as u32 == UIA_E_TIMEOUT {
                        ProbeIssue::FocusTimeout
                    } else {
                        ProbeIssue::FocusUnavailable
                    };
                    return Err(ProtectedField::skipped(window, issue, FocusKind::Unknown));
                }
            };
            self.find_in_focus(identity, process, native, focused)
        }
    }

    unsafe fn find_in_focus(
        &mut self,
        identity: WindowIdentity,
        process: &str,
        native: isize,
        focused: IUIAutomationElement,
    ) -> Result<Option<Target>, ProtectedField> {
        let WindowIdentity {
            window,
            pid,
            started: start,
        } = identity;
        let skipped =
            |issue| ProtectedField::skipped(window, issue, FocusKind::from_cache(&focused));
        self.confirm_uia_window(identity, &focused)
            .map_err(skipped)?;
        let base = format!("{pid}:{start}:{window}:");
        let focus_hwnd = focused
            .CachedNativeWindowHandle()
            .or_else(|_| focused.CurrentNativeWindowHandle())
            .ok()
            .map(desktop::value)
            .unwrap_or(0);
        let focus_id = runtime_or_fallback(&focused, focus_hwnd);
        let mut blocked = None;
        let cached_target = (|| {
            let (mut element, now, focus_key) =
                (focused.clone(), desktop::millis(), base.clone() + &focus_id);
            if self
                .negative
                .get(&focus_key)
                .is_none_or(|at| now.saturating_sub(*at) >= NEGATIVE_CACHE_MS)
            {
                for depth in 0..5 {
                    if depth != 0 {
                        if let Err(issue) = self.confirm_uia_window(identity, &element) {
                            blocked = Some(issue);
                            break;
                        }
                    }
                    let ty = element
                        .CachedControlType()
                        .or_else(|_| element.CurrentControlType())
                        .ok()?;
                    if is_non_text_control(ty) {
                        break;
                    }
                    let hwnd = element
                        .CachedNativeWindowHandle()
                        .or_else(|_| element.CurrentNativeWindowHandle())
                        .ok()
                        .map(desktop::value)
                        .unwrap_or(0);
                    // Do not materialize patterns or provider values before the
                    // explicit password property has been checked.
                    if matches!(query_password(&element), PasswordState::Protected) {
                        blocked = Some(ProbeIssue::Protected);
                        let runtime_id = if hwnd == 0 {
                            runtime_or_fallback(&element, 0)
                        } else {
                            String::new()
                        };
                        self.protected
                            .lock()
                            .unwrap()
                            .remember(identity, hwnd, &runtime_id);
                        break;
                    }
                    element = element.BuildUpdatedCache(&self.cache).unwrap_or(element);
                    let value_pattern = element
                        .GetCachedPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                        .ok();
                    let value_read_only = value_pattern
                        .as_ref()
                        .and_then(|p| p.CachedIsReadOnly().ok())
                        .map(|v| v.as_bool());
                    let mut kind = if value_read_only == Some(false) {
                        value_pattern.map(Kind::Value)
                    } else {
                        None
                    };
                    // Never fall back to TextPattern on a control (e.g. Chromium web root Document)
                    // whose ValuePattern already explicitly declared IsReadOnly = true.
                    let text_capable = value_read_only != Some(true)
                        && (ty == UIA_EditControlTypeId || ty == UIA_DocumentControlTypeId);
                    if kind.is_none() && text_capable {
                        if let Ok(p) = element
                            .GetCachedPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
                        {
                            let ro = read_only(&p, ty);
                            let editable =
                                ro == Some(false) || (ro.is_none() && ty == UIA_EditControlTypeId);
                            if editable {
                                kind = Some(Kind::Text(p));
                            }
                        }
                        if kind.is_none()
                            && ty == UIA_EditControlTypeId
                            && (hwnd == window || desktop::hosted_child(window, hwnd))
                        {
                            if let Some((a, child, state)) = legacy_access(hwnd) {
                                if state & LEGACY_PROTECTED != 0 {
                                    blocked = Some(ProbeIssue::Protected);
                                    self.protected.lock().unwrap().remember(identity, hwnd, "");
                                    break;
                                }
                                if legacy_edit(&a, &child, state) {
                                    kind = Some(Kind::Legacy(hwnd));
                                }
                            }
                        }
                    }
                    if let Some(kind) = kind {
                        let runtime_id = runtime_or_fallback(&element, hwnd);
                        let label = element
                            .CachedName()
                            .or_else(|_| element.CurrentName())
                            .map(|n| n.to_string())
                            .unwrap_or_default();
                        let bounds = element
                            .CachedBoundingRectangle()
                            .or_else(|_| element.CurrentBoundingRectangle())
                            .unwrap_or_default();
                        let comp = element
                            .GetCurrentPatternAs::<IUIAutomationTextEditPattern>(
                                UIA_TextEditPatternId,
                            )
                            .ok();
                        return Some(self.build_target(
                            identity,
                            base.clone() + &runtime_id,
                            process,
                            label,
                            bounds,
                            element,
                            runtime_id,
                            hwnd,
                            comp,
                            kind,
                        ));
                    }
                    if ![
                        UIA_CustomControlTypeId,
                        UIA_GroupControlTypeId,
                        UIA_PaneControlTypeId,
                        UIA_TextControlTypeId,
                        UIA_EditControlTypeId,
                    ]
                    .contains(&ty)
                    {
                        break;
                    }
                    let Ok(parent) = self
                        .automation
                        .ControlViewWalker()
                        .and_then(|w| w.GetParentElement(&element))
                    else {
                        break;
                    };
                    element = parent;
                }
                if self.negative.len() > 128 {
                    self.negative
                        .retain(|_, at| now.saturating_sub(*at) < NEGATIVE_CACHE_MS);
                }
                if blocked.is_none() {
                    self.negative.insert(focus_key, now);
                }
            }
            None
        })();
        if let Some(issue) = blocked {
            return Err(skipped(issue));
        }
        if cached_target.is_some() {
            return Ok(cached_target);
        }
        if owns_native(window, native, pid)
            && desktop::native_edit(native, pid)
            && element_has_hwnd(&focused, native)
        {
            let key = format!("{base}native:{native}");
            return Ok(Some(self.build_target(
                identity,
                key,
                process,
                String::new(),
                desktop::rect(native),
                focused,
                focus_id,
                native,
                None,
                Kind::Native(native),
            )));
        }
        Ok(None)
    }

    pub fn read_before_protected(
        &self,
        old: &Target,
        protected: &ProtectedField,
    ) -> Option<(String, bool)> {
        if old.window != protected.window {
            return self.read_from_departed_window(old, protected.window);
        }
        let native = old.native_window;
        let focus_separates = || {
            let focus = desktop::focus(protected.window);
            desktop::foreground() == protected.window
                && protected.separates_native(old.window, native, focus)
                && desktop::native_child(old.window, focus, old.pid)
                && desktop::native_password(focus)
        };
        if !focus_separates() || !desktop::native_child(old.window, native, old.pid) {
            return None;
        }
        old.read_if(|| unsafe {
            focus_separates()
                && desktop::native_child(old.window, native, old.pid)
                && desktop::native_edit(native, old.pid)
                && element_has_hwnd(&old.element, native)
                && self.confirm_target(old)
                && focus_separates()
        })
    }

    pub fn read_from_departed_window(
        &self,
        old: &Target,
        foreground: isize,
    ) -> Option<(String, bool)> {
        (foreground != 0 && old.window != foreground)
            .then(|| self.read_departed(old, || desktop::foreground() == foreground))?
    }

    pub fn read_before_target_change(
        &self,
        old: &Target,
        next: Option<&Target>,
        foreground: isize,
    ) -> Option<(String, bool)> {
        if old.window != foreground {
            return None;
        }
        let Some(next) = next else {
            // Focus moved to a non-editor control (e.g. clicking a Send button) inside the same window.
            return self.read_departed(old, || desktop::foreground() == foreground);
        };
        if old.identity != next.identity || old.key == next.key {
            return None;
        }
        if old.native_window == 0 && next.native_window == 0 {
            return self.read_between_virtual_targets(old, next, |verify| unsafe {
                self.with_live_focus(next.identity, |f, _| verify(f))
            });
        }
        if old.native_window == next.native_window {
            return None;
        }
        self.read_departed(old, || {
            desktop::native_child(old.window, old.native_window, old.pid)
                && desktop::native_edit(old.native_window, old.pid)
                && desktop::native_child(next.window, next.native_window, next.pid)
                && desktop::native_edit(next.native_window, next.pid)
                && desktop::focus(foreground) == next.native_window
                && self.same_focus(next)
        })
    }

    fn read_between_virtual_targets(
        &self,
        old: &Target,
        next: &Target,
        with_focus: impl Fn(&dyn Fn(IUIAutomationElement) -> bool) -> bool,
    ) -> Option<(String, bool)> {
        if old.identity != next.identity
            || old.key == next.key
            || old.runtime_id == next.runtime_id
            || old.native_window != 0
            || next.native_window != 0
            || !matches!((&old.kind, &next.kind), (Kind::Value(_), Kind::Value(_)))
        {
            return None;
        }
        self.read_departed(old, || {
            !old.is_protected_field()
                && with_focus(&|focused| unsafe {
                    self.same_focus_element(next, focused.clone(), 0)
                        && self.element_on_window_path(&old.element, focused, old.identity)
                            == Some(false)
                        && self.element_on_window_path(
                            &next.element,
                            old.element.clone(),
                            old.identity,
                        ) == Some(false)
                })
        })
    }

    unsafe fn element_on_window_path(
        &self,
        target: &IUIAutomationElement,
        mut node: IUIAutomationElement,
        identity: WindowIdentity,
    ) -> Option<bool> {
        for depth in 0..UIA_ANCESTOR_LIMIT {
            if self
                .automation
                .CompareElements(target, &node)
                .ok()?
                .as_bool()
            {
                return Some(true);
            }
            let hwnd = node
                .CurrentNativeWindowHandle()
                .ok()
                .map(desktop::value)
                .unwrap_or(0);
            if hwnd == identity.window {
                return Some(false);
            }
            if hwnd != 0 && !desktop::hosted_child(identity.window, hwnd) {
                let root = desktop::root_window(hwnd);
                if root != 0 && root != identity.window {
                    return None;
                }
            }
            if depth + 1 == UIA_ANCESTOR_LIMIT {
                return Some(false);
            }
            let Ok(parent) = self.raw_walker.GetParentElement(&node) else {
                return Some(false);
            };
            node = parent;
        }
        Some(false)
    }

    fn read_departed(
        &self,
        old: &Target,
        still_departed: impl Fn() -> bool,
    ) -> Option<(String, bool)> {
        old.read_if(|| {
            still_departed()
                && !old.is_protected_field()
                && self.confirm_target(old)
                && !old.is_protected_field()
                && still_departed()
        })
    }

    pub fn same_focus(&self, t: &Target) -> bool {
        unsafe {
            self.with_live_focus(t.identity, |focused, native| {
                self.same_focus_element(t, focused, native)
            })
        }
    }

    unsafe fn same_focus_element(
        &self,
        t: &Target,
        mut focused: IUIAutomationElement,
        native: isize,
    ) -> bool {
        if t.is_protected_field()
            || self.confirm_uia_window(t.identity, &focused).is_err()
            || !self.confirm_target(t)
            || matches!(t.kind, Kind::Native(h) | Kind::Legacy(h) if h != native)
        {
            return false;
        }
        for _ in 0..UIA_ANCESTOR_LIMIT {
            match self.automation.CompareElements(&t.element, &focused) {
                Ok(v) if v.as_bool() => return true,
                Ok(_) => {}
                Err(_) => return false,
            }
            let Ok(parent) = self.raw_walker.GetParentElement(&focused) else {
                break;
            };
            focused = parent;
        }
        false
    }

    pub fn read_current(&self, t: &Target) -> Option<(String, bool)> {
        if !self.same_live_focus(t) {
            return None;
        }
        let before = t.composing();
        let text = unsafe {
            match &t.kind {
                Kind::Value(p) => normalize_virtual_text(
                    uia_read_result("uia_value_timeout", Instant::now(), p.CurrentValue())?
                        .to_string(),
                ),
                Kind::Text(p) => {
                    let range =
                        uia_read_result("uia_text_timeout", Instant::now(), p.DocumentRange())?;
                    if !self.post_read_safe(t) {
                        return None;
                    }
                    normalize_virtual_text(
                        uia_read_result(
                            "uia_text_timeout",
                            Instant::now(),
                            range.GetText(1_000_001),
                        )?
                        .to_string(),
                    )
                }
                Kind::Legacy(h) => match read_legacy_if(*h, &|| self.post_read_safe(t)) {
                    Ok(value) => value?,
                    Err(_) => {
                        t.quarantine();
                        return None;
                    }
                },
                Kind::Native(h) => desktop::read_native_if(*h, t.pid, &|| self.post_read_safe(t))?,
            }
        };
        if !self.post_read_safe(t) || text.encode_utf16().count() > 1_000_000 {
            return None;
        }
        Some((text, before || t.composing()))
    }

    /// Fast pre-submit read invoked right before releasing `VK_RETURN` to the active window (~0.8ms).
    /// Skips the ~3.6ms `GetFocusedElement` tree walk while still enforcing full window, PID, and password checks.
    pub fn read_before_submit(&self, t: &Target) -> Option<(String, bool)> {
        if !self.post_read_safe(t) {
            return None;
        }
        let before = t.composing();
        let text = unsafe {
            match &t.kind {
                Kind::Value(p) => normalize_virtual_text(
                    uia_read_result("uia_value_timeout", Instant::now(), p.CurrentValue())?
                        .to_string(),
                ),
                Kind::Text(p) => {
                    let range =
                        uia_read_result("uia_text_timeout", Instant::now(), p.DocumentRange())?;
                    normalize_virtual_text(
                        uia_read_result(
                            "uia_text_timeout",
                            Instant::now(),
                            range.GetText(1_000_001),
                        )?
                        .to_string(),
                    )
                }
                Kind::Legacy(h) => match read_legacy_if(*h, &|| self.post_read_safe(t)) {
                    Ok(value) => value?,
                    Err(_) => {
                        t.quarantine();
                        return None;
                    }
                },
                Kind::Native(h) => desktop::read_native_if(*h, t.pid, &|| self.post_read_safe(t))?,
            }
        };
        if !self.post_read_safe(t) || text.encode_utf16().count() > 1_000_000 {
            return None;
        }
        Some((text, before || t.composing()))
    }

    fn same_live_focus(&self, t: &Target) -> bool {
        unsafe {
            if desktop::foreground() != t.identity.window
                || t.is_protected_field()
                || desktop::pid(t.window) != t.pid
            {
                return false;
            }
            let native = desktop::focus(t.window);
            if self.protected_native_focus(t.identity, native) {
                return false;
            }
            match t.kind {
                Kind::Native(h) => {
                    h == native && owns_native(t.window, h, t.pid) && desktop::native_edit(h, t.pid)
                }
                Kind::Legacy(h) => {
                    h == native && (h == t.window || desktop::hosted_child(t.window, h))
                }
                Kind::Value(_) | Kind::Text(_) => {
                    match query_password(&t.element) {
                        PasswordState::Protected => {
                            t.quarantine();
                            return false;
                        }
                        PasswordState::Unavailable => return false,
                        PasswordState::Clear | PasswordState::NotSupported => {}
                    }
                    let Ok(mut focused) = self.automation.GetFocusedElement() else {
                        return false;
                    };
                    if desktop::foreground() != t.identity.window
                        || desktop::focus(t.window) != native
                    {
                        return false;
                    }
                    for _ in 0..LIVE_FOCUS_MATCH_DEPTH {
                        match self.automation.CompareElements(&t.element, &focused) {
                            Ok(v) if v.as_bool() => return true,
                            Ok(_) => {}
                            Err(_) => return false,
                        }
                        let Ok(parent) = self.raw_walker.GetParentElement(&focused) else {
                            break;
                        };
                        focused = parent;
                    }
                    false
                }
            }
        }
    }

    fn post_read_safe(&self, t: &Target) -> bool {
        unsafe {
            if desktop::foreground() != t.identity.window
                || t.is_protected_field()
                || desktop::pid(t.window) != t.pid
            {
                return false;
            }
            let native = desktop::focus(t.window);
            if self.protected_native_focus(t.identity, native) {
                return false;
            }
            match t.kind {
                Kind::Native(h) => h == native && desktop::native_edit(h, t.pid),
                Kind::Legacy(h) => h == native,
                Kind::Value(_) | Kind::Text(_) => match query_password(&t.element) {
                    PasswordState::Protected => {
                        t.quarantine();
                        false
                    }
                    PasswordState::Unavailable => false,
                    pw => pw.allows_capture(),
                },
            }
        }
    }

    pub fn restore(&self, t: &Target, expected: &str, previous: &str) -> bool {
        self.same_focus(t)
            && unsafe {
                match &t.kind {
                    Kind::Value(p) => p.SetValue(&BSTR::from(previous)).is_ok(),
                    Kind::Native(h) => {
                        desktop::write_native(*h, t.pid, expected, previous, || self.same_focus(t))
                    }
                    _ => desktop::released() && self.same_focus(t) && desktop::send_ctrl(0x5a),
                }
            }
    }

    fn confirm_target(&self, t: &Target) -> bool {
        unsafe {
            let expected_rt =
                (!is_fallback_runtime(&t.runtime_id)).then_some(t.runtime_id.as_str());
            if desktop::pid(t.window) != t.pid
                || !same_departed_identity(
                    t.identity.started,
                    desktop::process_started_at(t.pid),
                    expected_rt,
                    runtime(&t.element).as_deref(),
                )
            {
                return false;
            }
            let native = t.native_window;
            if native != 0
                && (native != t.window && !desktop::hosted_child(t.window, native)
                    || !element_has_hwnd(&t.element, native))
            {
                return false;
            }
            if self.protected_native_focus(t.identity, native) {
                return false;
            }
            if self.confirm_uia_window(t.identity, &t.element).is_err() {
                return false;
            }
            let native_edit = desktop::native_edit(native, t.pid);
            if matches!(t.kind, Kind::Native(_)) && !native_edit {
                return false;
            }
            if !native_edit && !matches!(t.kind, Kind::Legacy(_)) {
                return true;
            }
            let Some((_, _, state)) = legacy_access(native) else {
                return false;
            };
            if state & LEGACY_PROTECTED != 0 || desktop::native_password(native) {
                t.quarantine();
                return false;
            }
            true
        }
    }

    unsafe fn confirm_uia_window(
        &self,
        identity: WindowIdentity,
        element: &IUIAutomationElement,
    ) -> Result<(), ProbeIssue> {
        let uwp_frame = desktop::is_uwp_frame(identity.window);
        let has_protection = self
            .protected
            .lock()
            .unwrap()
            .fields
            .contains_key(&identity);
        let mut issue = ProbeIssue::FocusUnavailable;
        let verified = has_window_anchor(
            element.clone(),
            identity.pid as i32,
            uwp_frame,
            |node| {
                let pid = node.CurrentProcessId().unwrap_or(identity.pid as i32);
                let hwnd = node
                    .CurrentNativeWindowHandle()
                    .ok()
                    .map(desktop::value)
                    .unwrap_or(0);
                if hwnd != 0
                    && hwnd != identity.window
                    && !desktop::hosted_child(identity.window, hwnd)
                {
                    let root = desktop::root_window(hwnd);
                    if root != 0 && root != identity.window {
                        issue = ProbeIssue::FocusChanged;
                        return None;
                    }
                }
                if has_protection && node == element {
                    let id = if hwnd == 0 {
                        runtime_or_fallback(node, 0)
                    } else {
                        String::new()
                    };
                    if self.protected.lock().unwrap().blocks(identity, hwnd, &id) {
                        issue = ProbeIssue::ProtectedControl;
                        return None;
                    }
                }
                let pw = query_password(node);
                if pw == PasswordState::Protected || desktop::native_password(hwnd) {
                    issue = ProbeIssue::Protected;
                    let field = if node == element {
                        hwnd
                    } else {
                        element
                            .CurrentNativeWindowHandle()
                            .ok()
                            .map(desktop::value)
                            .unwrap_or(0)
                    };
                    let id = if field == 0 {
                        runtime_or_fallback(element, 0)
                    } else {
                        String::new()
                    };
                    quarantine(&self.protected, identity, field, &id);
                    return None;
                }
                if pw == PasswordState::Unavailable {
                    issue = ProbeIssue::FocusTimeout;
                    return None;
                }
                // Fail-open for unconfirmed controls: only explicit protection pauses capture.
                Some(Ancestor {
                    pid,
                    password: Some(false),
                    hwnd,
                })
            },
            |node| self.raw_walker.GetParentElement(node).ok(),
            |native, _node_pid| {
                native == identity.window
                    || desktop::hosted_child(identity.window, native)
                    || desktop::root_window(native) == identity.window
            },
        );
        if verified {
            Ok(())
        } else {
            Err(issue)
        }
    }
}

#[cfg(test)]
#[path = "uia_fragment_tests.rs"]
mod uia_fragment_tests;

#[cfg(test)]
fn with_test_uia(test: impl FnOnce(Uia)) {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _serial = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let uia = Uia::new().unwrap();
    test(uia);
}

impl Target {
    fn quarantine(&self) {
        quarantine(
            &self.protected,
            self.identity,
            self.native_window,
            &self.runtime_id,
        );
    }
    pub(crate) fn is_protected_field(&self) -> bool {
        self.protected
            .lock()
            .unwrap()
            .blocks(self.identity, self.native_window, &self.runtime_id)
    }
    pub(crate) fn same_window_instance(&self) -> bool {
        desktop::pid(self.window) == self.pid
            && desktop::process_started_at(self.pid) == Some(self.identity.started)
    }
    pub(crate) fn matches_native_edit_focus(&self, focus: isize) -> bool {
        focus == self.native_window
            && owns_native(self.window, focus, self.pid)
            && desktop::native_edit(focus, self.pid)
            && !desktop::composing(focus)
    }
    pub(crate) fn marshal_departed(&self) -> windows::core::Result<DepartedTarget> {
        let kind = match &self.kind {
            Kind::Value(p) => DepartedKind::Value(AgileReference::new(p)?),
            Kind::Text(p) => DepartedKind::Text(AgileReference::new(p)?),
            Kind::Legacy(h) => DepartedKind::Legacy(*h),
            Kind::Native(h) => DepartedKind::Native(*h),
        };
        Ok(DepartedTarget {
            element: AgileReference::new(&self.element)?,
            runtime_id: self.runtime_id.clone(),
            native_window: self.native_window,
            identity: self.identity,
            kind,
            composition: self
                .composition
                .as_ref()
                .map(AgileReference::new)
                .transpose()?,
            protected: self.protected.clone(),
        })
    }
    fn read_if(&self, permitted: impl Fn() -> bool) -> Option<(String, bool)> {
        let (permitted, before) = (&permitted, self.composing());
        let (text, composing) = guarded_observation(permitted, || unsafe {
            let text = match &self.kind {
                Kind::Value(p) => normalize_virtual_text(
                    uia_read_result("uia_value_timeout", Instant::now(), p.CurrentValue())?
                        .to_string(),
                ),
                Kind::Text(p) => {
                    let range =
                        uia_read_result("uia_text_timeout", Instant::now(), p.DocumentRange())?;
                    permitted().then_some(())?;
                    normalize_virtual_text(
                        uia_read_result(
                            "uia_text_timeout",
                            Instant::now(),
                            range.GetText(1_000_001),
                        )?
                        .to_string(),
                    )
                }
                Kind::Legacy(h) => match read_legacy_if(*h, permitted) {
                    Ok(value) => value?,
                    Err(_) => {
                        self.quarantine();
                        return None;
                    }
                },
                Kind::Native(h) => desktop::read_native_if(*h, self.pid, permitted)?,
            };
            Some((text, before || self.composing()))
        })?;
        (text.encode_utf16().count() <= 1_000_000).then_some((text, composing))
    }
    fn composing(&self) -> bool {
        (self.native_window != 0 && desktop::composing(self.native_window))
            || self.composition.as_ref().is_some_and(|p| unsafe {
                // Chromium / Electron returns `Ok(range)` with an empty range (`""`) when idle after IME use;
                // only treat as composing when the active composition range actually contains text.
                uia_read_result("uia_comp_timeout", Instant::now(), p.GetActiveComposition())
                    .and_then(|r| {
                        uia_read_result("uia_comp_timeout", Instant::now(), r.GetText(16))
                    })
                    .is_some_and(|s| !s.is_empty())
            })
    }
    pub fn direct(&self) -> bool {
        matches!(self.kind, Kind::Value(_) | Kind::Native(_))
    }
    pub fn focus(&self) {
        unsafe {
            let _ = self.element.SetFocus();
        }
    }
    pub fn caret(&self) -> Option<RECT> {
        let Kind::Text(p) = &self.kind else {
            return None;
        };
        unsafe {
            let range = p.GetSelection().and_then(|s| s.GetElement(0)).ok()?;
            let a = range
                .GetBoundingRectangles()
                .ok()
                .filter(|a| !a.is_null())?;
            let result = (|| {
                if SafeArrayGetDim(a) != 1
                    || SafeArrayGetElemsize(a) as usize != std::mem::size_of::<f64>()
                {
                    return None;
                }
                let (lo, hi) = (
                    SafeArrayGetLBound(a, 1).ok()?,
                    SafeArrayGetUBound(a, 1).ok()?,
                );
                if hi.checked_sub(lo).is_none_or(|span| span < 3) {
                    return None;
                }
                let mut v = [0f64; 4];
                for (i, slot) in v.iter_mut().enumerate() {
                    let index = lo.checked_add(i as i32)?;
                    SafeArrayGetElement(a, &index, (slot as *mut f64).cast()).ok()?;
                }
                if !v.iter().all(|x| x.is_finite()) || v[2] < 0.0 || v[3] <= 0.0 {
                    return None;
                }
                let (l, t, w, h) = (
                    v[0].round() as i32,
                    v[1].round() as i32,
                    v[2].round() as i32,
                    v[3].round() as i32,
                );
                Some(RECT {
                    left: l,
                    top: t,
                    right: l + w.max(1),
                    bottom: t + h,
                })
            })();
            let _ = SafeArrayDestroy(a);
            result
        }
    }
}

fn is_fallback_runtime(id: &str) -> bool {
    id.starts_with("anon:") || id.starts_with("hwnd:")
}
unsafe fn runtime_or_fallback(element: &IUIAutomationElement, hwnd: isize) -> String {
    if let Some(rt) = runtime(element) {
        return rt;
    }
    if hwnd != 0 {
        return format!("hwnd:{hwnd}");
    }
    let ty = element
        .CachedControlType()
        .or_else(|_| element.CurrentControlType())
        .map(|t| t.0)
        .unwrap_or(0);
    let r = element
        .CachedBoundingRectangle()
        .or_else(|_| element.CurrentBoundingRectangle())
        .unwrap_or_default();
    let name = element
        .CachedName()
        .or_else(|_| element.CurrentName())
        .map(|s| s.to_string())
        .unwrap_or_default();
    let mut h = 14695981039346656037u64;
    for &b in name.as_bytes() {
        h = (h ^ b as u64).wrapping_mul(1099511628211);
    }
    format!(
        "anon:{ty}:{}:{}:{}:{}:{h:x}",
        r.left, r.top, r.right, r.bottom
    )
}

unsafe fn runtime(element: &IUIAutomationElement) -> Option<String> {
    let a = element.GetRuntimeId().ok().filter(|a| !a.is_null())?;
    let result = (|| {
        if SafeArrayGetDim(a) != 1 || SafeArrayGetElemsize(a) as usize != std::mem::size_of::<i32>()
        {
            return None;
        }
        let (lo, hi) = (
            SafeArrayGetLBound(a, 1).ok()?,
            SafeArrayGetUBound(a, 1).ok()?,
        );
        let span = hi.checked_sub(lo)?;
        if !(0..=128).contains(&span) {
            return None;
        }
        let mut out = Vec::with_capacity((span as usize) + 1);
        for index in lo..=hi {
            let mut n = 0i32;
            SafeArrayGetElement(a, &index, (&mut n as *mut i32).cast()).ok()?;
            out.push(n.to_string());
        }
        Some(out.join("."))
    })();
    let _ = SafeArrayDestroy(a);
    result
}
unsafe fn read_only(p: &IUIAutomationTextPattern, ty: UIA_CONTROLTYPE_ID) -> Option<bool> {
    if let Some(v) = p
        .GetSelection()
        .and_then(|s| s.GetElement(0))
        .and_then(|r| r.GetAttributeValue(UIA_IsReadOnlyAttributeId))
        .ok()
        .and_then(|v| bool::try_from(&v).ok())
    {
        return Some(v);
    }
    ([UIA_EditControlTypeId, UIA_DocumentControlTypeId].contains(&ty)).then(|| {
        p.DocumentRange()
            .and_then(|r| r.GetAttributeValue(UIA_IsReadOnlyAttributeId))
            .ok()
            .and_then(|v| bool::try_from(&v).ok())
    })?
}

const LEGACY_PROTECTED: i32 = 0x2000_0000;
struct LegacyProtected;
unsafe fn legacy_access(window: isize) -> Option<(IAccessible, VARIANT, i32)> {
    let mut raw = std::ptr::null_mut();
    AccessibleObjectFromWindow(
        desktop::hwnd(window),
        0xfffffffc,
        &IAccessible::IID,
        &mut raw,
    )
    .ok()?;
    (!raw.is_null()).then_some(())?;
    let (a, child) = (IAccessible::from_raw(raw), VARIANT::from(0i32));
    let state = a
        .get_accState(&child)
        .ok()
        .and_then(|v| i32::try_from(&v).ok())?;
    Some((a, child, state))
}
unsafe fn legacy_edit(a: &IAccessible, child: &VARIANT, state: i32) -> bool {
    state & 0x40 == 0
        && a.get_accRole(child)
            .ok()
            .and_then(|r| i32::try_from(&r).ok())
            == Some(0x2a)
}
unsafe fn read_legacy_if(
    window: isize,
    permitted: &impl Fn() -> bool,
) -> Result<Option<String>, LegacyProtected> {
    if desktop::native_password(window) {
        return Err(LegacyProtected);
    }
    let Some((a, child, state)) = legacy_access(window) else {
        return Ok(None);
    };
    if state & LEGACY_PROTECTED != 0 {
        return Err(LegacyProtected);
    }
    if !legacy_edit(&a, &child, state) || !permitted() {
        return Ok(None);
    }
    let Ok(s) = a.get_accValue(&child) else {
        return Ok(None);
    };
    let Some(state) = a
        .get_accState(&child)
        .ok()
        .and_then(|v| i32::try_from(&v).ok())
    else {
        return Ok(None);
    };
    if state & LEGACY_PROTECTED != 0 {
        return Err(LegacyProtected);
    }
    let s = s.to_string();
    Ok((state & 0x40 == 0 && s.encode_utf16().count() <= 1_000_000).then_some(s))
}

#[cfg(test)]
mod protection_tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn rejected_departed_targets_never_call_the_text_getter() {
        let leaf = Ancestor {
            pid: 7,
            password: Some(false),
            hwnd: 0,
        };
        let (anchor, mut deep) = (
            Ancestor { hwnd: 90, ..leaf },
            vec![leaf; UIA_ANCESTOR_LIMIT + 4],
        );
        deep[UIA_ANCESTOR_LIMIT + 3] = anchor;
        for (case, tree, start, rt, should_accept) in [
            (
                "no HWND",
                vec![leaf, leaf],
                Some(100),
                Some("original"),
                true,
            ),
            (
                "anchor beyond depth limit",
                deep,
                Some(100),
                Some("original"),
                true,
            ),
            (
                "cross PID",
                vec![leaf, Ancestor { pid: 8, ..anchor }],
                Some(100),
                Some("original"),
                true,
            ),
            (
                "password metadata failed",
                vec![
                    leaf,
                    Ancestor {
                        password: None,
                        ..anchor
                    },
                ],
                Some(100),
                Some("original"),
                true,
            ),
            (
                "password reported",
                vec![
                    leaf,
                    Ancestor {
                        password: Some(true),
                        ..anchor
                    },
                ],
                Some(100),
                Some("original"),
                false,
            ),
            (
                "unrelated window",
                vec![leaf, Ancestor { hwnd: 91, ..anchor }],
                Some(100),
                Some("original"),
                false,
            ),
            (
                "runtime changed",
                vec![leaf, anchor],
                Some(100),
                Some("replacement"),
                false,
            ),
            (
                "runtime missing",
                vec![leaf, anchor],
                Some(100),
                None,
                false,
            ),
            (
                "process restarted",
                vec![leaf, anchor],
                Some(101),
                Some("original"),
                false,
            ),
            (
                "process time unavailable",
                vec![leaf, anchor],
                None,
                Some("original"),
                false,
            ),
        ] {
            let calls = Cell::new(0);
            let value = guarded_observation(
                || {
                    same_departed_identity(100, start, Some("original"), rt)
                        && has_window_anchor(
                            0usize,
                            7,
                            false,
                            |i| tree.get(*i).copied(),
                            |i| (*i + 1 < tree.len()).then_some(*i + 1),
                            |h, _p| h == 90,
                        )
                },
                || {
                    calls.set(calls.get() + 1);
                    Some("synthetic-only")
                },
            );
            if should_accept {
                assert_eq!((value, calls.get()), (Some("synthetic-only"), 1), "{case}");
            } else {
                assert!(value.is_none() && calls.get() == 0, "{case}");
            }
        }
    }

    #[test]
    fn metadata_walk_is_bounded_by_depth() {
        let (meta, parent, getter) = (Cell::new(0), Cell::new(0), Cell::new(0));
        let value = guarded_observation(
            || {
                has_window_anchor(
                    0usize,
                    7,
                    false,
                    |_| {
                        meta.set(meta.get() + 1);
                        Some(Ancestor {
                            pid: 7,
                            password: Some(false),
                            hwnd: 0,
                        })
                    },
                    |i| {
                        parent.set(parent.get() + 1);
                        Some(*i + 1)
                    },
                    |h, p| h == 90 && p == 7,
                )
            },
            || {
                getter.set(getter.get() + 1);
                Some("synthetic-only")
            },
        );
        assert_eq!(
            (value, meta.get(), parent.get(), getter.get()),
            (
                Some("synthetic-only"),
                UIA_ANCESTOR_LIMIT * 2,
                (UIA_ANCESTOR_LIMIT - 1) * 2,
                1
            )
        );
    }

    #[test]
    fn an_in_flight_getter_can_lose_its_identity() {
        let (changed, calls) = (Cell::new(false), Cell::new(0));
        let value = guarded_observation(
            || {
                same_departed_identity(
                    100,
                    Some(100),
                    Some("original"),
                    Some(if changed.get() {
                        "replacement"
                    } else {
                        "original"
                    }),
                )
            },
            || {
                calls.set(calls.get() + 1);
                changed.set(true);
                Some("synthetic-only")
            },
        );
        assert!(value.is_none() && calls.get() == 1);
    }

    #[test]
    fn native_boundary_requires_a_distinct_proven_control() {
        let pw = ProtectedField {
            window: 10,
            native: 12,
            issue: ProbeIssue::Protected,
            control: FocusKind::Editor,
        };
        let vpw = ProtectedField { native: 0, ..pw };
        assert!(
            pw.separates_native(10, 11, 12)
                && !pw.separates_native(10, 12, 12)
                && !pw.separates_native(10, 11, 13)
        );
        assert!(!vpw.separates_native(10, 11, 12) && !vpw.separates_native(20, 21, 12));
    }

    #[test]
    fn revealed_edit_and_replacement_runtime_id_stay_protected_after_cache_expiry() {
        use windows::{core::w, Win32::UI::WindowsAndMessaging::*};
        struct HiddenWindow(HWND);
        impl Drop for HiddenWindow {
            fn drop(&mut self) {
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }
        with_test_uia(|mut uia| unsafe {
            let make = |cls, txt, style, parent| {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    cls,
                    txt,
                    style,
                    0,
                    0,
                    70,
                    20,
                    parent,
                    None,
                    None,
                    None,
                )
                .unwrap()
            };
            let parent = HiddenWindow(make(w!("Static"), w!("Synthetic"), WS_POPUP, None));
            let create_edit = || make(w!("Edit"), w!("synthetic-secret"), WS_CHILD, Some(parent.0));
            let first = create_edit();
            let (window, native, pid) = (
                desktop::value(parent.0),
                desktop::value(first),
                std::process::id(),
            );
            let identity = WindowIdentity {
                window,
                pid,
                started: desktop::process_started_at(pid).unwrap(),
            };
            let first_element = uia.automation.ElementFromHandle(first).unwrap();
            let first_id = runtime(&first_element).unwrap();
            let old = uia.build_target(
                identity,
                "synthetic-old".into(),
                "",
                String::new(),
                RECT::default(),
                first_element,
                first_id.clone(),
                native,
                None,
                Kind::Native(native),
            );
            let read = || old.read_if(|| !old.is_protected_field() && uia.confirm_target(&old));
            assert_eq!(read().unwrap().0, "synthetic-secret");
            assert!(
                old.matches_native_edit_focus(native) && !old.matches_native_edit_focus(window)
            );
            SendMessageW(first, 0x00cc, Some(WPARAM('*' as usize)), None);
            assert!(
                !old.matches_native_edit_focus(native)
                    && read().is_none()
                    && old.is_protected_field()
            );
            SendMessageW(first, 0x00cc, Some(WPARAM(0)), None);
            assert!(
                !desktop::native_password(native)
                    && read().is_none()
                    && !uia.restore(&old, "synthetic-secret", "new")
            );

            let replacement_hwnd = create_edit();
            let replacement = uia.automation.ElementFromHandle(replacement_hwnd).unwrap();
            assert_ne!(first_id, runtime(&replacement).unwrap());
            DestroyWindow(first).unwrap();
            uia.negative.insert(first_id.clone(), 1);
            uia.negative
                .retain(|_, at| 60_002u64.saturating_sub(*at) < 60_000);
            assert!(uia.negative.is_empty());
            let focus = replacement.BuildUpdatedCache(&uia.cache).unwrap();
            assert!(matches!(
                uia.find_in_focus(identity, "fixture", desktop::value(replacement_hwnd), focus),
                Err(ProtectedField {
                    issue: ProbeIssue::ProtectedControl,
                    ..
                })
            ));
            let sibling = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("Edit"),
                w!("plain"),
                WS_CHILD,
                0,
                40,
                70,
                20,
                Some(parent.0),
                None,
                None,
                None,
            )
            .unwrap();
            let focus = uia
                .automation
                .ElementFromHandleBuildCache(sibling, &uia.cache)
                .unwrap();
            assert!(matches!(
                uia.find_in_focus(identity, "fixture", desktop::value(sibling), focus.clone()),
                Ok(Some(_))
            ));

            // Screenshot-hiding SetWindowDisplayAffinity (e.g. WeChat WDA_EXCLUDEFROMCAPTURE = 0x11)
            // must NOT block ordinary edits, while password controls in that same window stay blocked.
            if SetWindowDisplayAffinity(parent.0, WINDOW_DISPLAY_AFFINITY(0x11)).is_ok() {
                assert!(matches!(
                    uia.find_in_focus(identity, "fixture", desktop::value(sibling), focus.clone()),
                    Ok(Some(_))
                ));
                let rep_focus = replacement.BuildUpdatedCache(&uia.cache).unwrap();
                assert!(matches!(
                    uia.find_in_focus(
                        identity,
                        "fixture",
                        desktop::value(replacement_hwnd),
                        rep_focus
                    ),
                    Err(ProtectedField {
                        issue: ProbeIssue::ProtectedControl,
                        ..
                    })
                ));
                let _ = SetWindowDisplayAffinity(parent.0, WINDOW_DISPLAY_AFFINITY(0));
            }
            assert!(!uia.protected.lock().unwrap().blocks(
                WindowIdentity {
                    started: 2,
                    ..identity
                },
                native,
                &first_id
            ));
        });
    }
}
