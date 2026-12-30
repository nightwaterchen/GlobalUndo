//! Synthetic editor used only by --fixture and the cross-process capture test.
use super::{desktop as d, drag::unicode_format};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering::Relaxed},
        OnceLock,
    },
};
use windows::{
    core::{implement, w, IUnknown, IUnknownImpl, Interface, Ref, BOOL, BSTR, PCWSTR},
    Win32::{
        Foundation::*,
        System::{
            Com::*, LibraryLoader::GetModuleHandleW, Memory::*, Ole::*,
            SystemServices::MODIFIERKEYS_FLAGS, Variant::VARIANT,
        },
        UI::{Accessibility::*, Input::KeyboardAndMouse::SetFocus, WindowsAndMessaging::*},
    },
};

pub const SYNTHETIC_NATIVE_SECRET: &str = "Synthetic-native-3847!";
pub const SYNTHETIC_UIA_SECRET: &str = "Synthetic-provider-5729!";
static SECRET_READ_MARKER: OnceLock<PathBuf> = OnceLock::new();
static REVEALED: AtomicBool = AtomicBool::new(false);
static PLAIN_DELETED: AtomicBool = AtomicBool::new(false);
const FIXTURE_CLASS: PCWSTR = w!("GlobalUndoRustFixture");
const PROVIDER_CLASS: PCWSTR = w!("GlobalUndoFixtureProtected");

#[implement(IRawElementProviderSimple, IValueProvider)]
struct FixtureValueProvider(HWND, bool);
impl IRawElementProviderSimple_Impl for FixtureValueProvider_Impl {
    fn ProviderOptions(&self) -> windows::core::Result<ProviderOptions> {
        Ok(ProviderOptions_ServerSideProvider)
    }
    fn GetPatternProvider(&self, id: UIA_PATTERN_ID) -> windows::core::Result<IUnknown> {
        if id == UIA_ValuePatternId {
            self.to_interface::<IValueProvider>().cast()
        } else {
            Err(E_NOTIMPL.into())
        }
    }
    fn GetPropertyValue(&self, id: UIA_PROPERTY_ID) -> windows::core::Result<VARIANT> {
        Ok(match id {
            id if id == UIA_IsPasswordPropertyId => {
                VARIANT::from(self.1 && !REVEALED.load(Relaxed))
            }
            id if id == UIA_IsValuePatternAvailablePropertyId => VARIANT::from(true),
            id if id == UIA_ControlTypePropertyId => VARIANT::from(UIA_EditControlTypeId.0),
            id if id == UIA_NamePropertyId => VARIANT::from(BSTR::from(if self.1 {
                "Synthetic password provider"
            } else {
                "Synthetic ordinary UIA provider"
            })),
            id if id == UIA_ValueValuePropertyId => VARIANT::from(self.Value()?),
            _ => VARIANT::default(),
        })
    }
    fn HostRawElementProvider(&self) -> windows::core::Result<IRawElementProviderSimple> {
        unsafe { UiaHostProviderFromHwnd(self.0) }
    }
}
impl IValueProvider_Impl for FixtureValueProvider_Impl {
    fn SetValue(&self, _: &PCWSTR) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn Value(&self) -> windows::core::Result<BSTR> {
        if !self.1 {
            return Ok(BSTR::from(if PLAIN_DELETED.load(Relaxed) {
                "前后"
            } else {
                "前合成跨窗删除后"
            }));
        }
        if let Some(path) = SECRET_READ_MARKER.get() {
            let _ = fs::write(path, b"value requested");
        }
        Ok(BSTR::from(SYNTHETIC_UIA_SECRET))
    }
    fn IsReadOnly(&self) -> windows::core::Result<BOOL> {
        Ok(BOOL(0))
    }
}
unsafe extern "system" fn protected_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if m == WM_GETOBJECT && l.0 as i32 == UiaRootObjectId {
        let provider: IRawElementProviderSimple =
            FixtureValueProvider(h, GetDlgCtrlID(h) == 3).into();
        return UiaReturnRawElementProvider(h, w, l, &provider);
    }
    DefWindowProcW(h, m, w, l)
}
unsafe fn create_ctrl(
    (ex, style): (WINDOW_EX_STYLE, WINDOW_STYLE),
    class: PCWSTR,
    text: PCWSTR,
    (x, y, w, h): (i32, i32, i32, i32),
    parent: Option<HWND>,
    id: usize,
    inst: Option<HINSTANCE>,
) -> windows::core::Result<HWND> {
    CreateWindowExW(
        ex,
        class,
        text,
        style,
        x,
        y,
        w,
        h,
        parent,
        (id != 0).then_some(HMENU(id as *mut _)),
        inst,
        None,
    )
}
unsafe fn create_provider(
    window: HWND,
    instance: HINSTANCE,
    id: usize,
) -> windows::core::Result<HWND> {
    let style = WS_CHILD | WS_VISIBLE | WS_TABSTOP;
    create_ctrl(
        (WS_EX_CLIENTEDGE, style),
        PROVIDER_CLASS,
        PCWSTR::null(),
        (if id == 3 { 280 } else { 16 }, 244, 240, 22),
        Some(window),
        id,
        Some(instance),
    )
}
unsafe fn focus_notify(hwnd: HWND) {
    let _ = SetFocus(Some(hwnd));
    NotifyWinEvent(0x8005, hwnd, -4, 0);
}
struct OleGuard;
impl Drop for OleGuard {
    fn drop(&mut self) {
        unsafe { OleUninitialize() }
    }
}

#[implement(IDropTarget)]
struct TextDropTarget(HWND, PathBuf);
impl TextDropTarget {
    fn event(&self, event: &str) {
        if let Ok(mut file) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.1)
        {
            let _ = writeln!(file, "{event}");
        }
    }
}
impl IDropTarget_Impl for TextDropTarget_Impl {
    fn DragEnter(
        &self,
        data: Ref<IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        _: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        let ok = unsafe { data.ok()?.QueryGetData(&unicode_format()) }.is_ok();
        self.event(if ok {
            "drag-enter-unicode"
        } else {
            "drag-enter-unsupported"
        });
        unsafe {
            *effect = if ok {
                *effect & DROPEFFECT_COPY
            } else {
                DROPEFFECT_NONE
            }
        };
        Ok(())
    }
    fn DragOver(
        &self,
        _: MODIFIERKEYS_FLAGS,
        _: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        unsafe { *effect &= DROPEFFECT_COPY };
        Ok(())
    }
    fn DragLeave(&self) -> windows::core::Result<()> {
        self.event("drag-leave");
        Ok(())
    }
    fn Drop(
        &self,
        data: Ref<IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        _: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        self.event("drop-called");
        unsafe {
            *effect &= DROPEFFECT_COPY;
            if *effect == DROPEFFECT_NONE {
                return Ok(());
            }
            *effect = DROPEFFECT_NONE;
            let mut medium = data.ok()?.GetData(&unicode_format())?;
            if medium.tymed == TYMED_HGLOBAL.0 as u32 {
                let (memory, len) = (medium.u.hGlobal, GlobalSize(medium.u.hGlobal) / 2);
                if (1..=1_048_576).contains(&len) {
                    let ptr = GlobalLock(memory).cast::<u16>();
                    if !ptr.is_null() {
                        if std::slice::from_raw_parts(ptr, len).contains(&0) {
                            SendMessageW(
                                self.0,
                                0x00c2,
                                Some(WPARAM(1)),
                                Some(LPARAM(ptr as isize)),
                            );
                            *effect = DROPEFFECT_COPY;
                            self.event("unicode-inserted");
                        }
                        let _ = GlobalUnlock(memory);
                    }
                }
            }
            ReleaseStgMedium(&mut medium);
        }
        Ok(())
    }
}

pub fn run(info: &Path) -> Result<(), String> {
    unsafe {
        OleInitialize(None).map_err(|e| e.to_string())?;
        let _ole = OleGuard;
        let inst = HINSTANCE(GetModuleHandleW(None).map_err(|e| e.to_string())?.0);
        for (name, wndproc) in [
            (FIXTURE_CLASS, Some(proc as _)),
            (PROVIDER_CLASS, Some(protected_proc as _)),
        ] {
            RegisterClassW(&WNDCLASSW {
                hInstance: inst,
                lpszClassName: name,
                lpfnWndProc: wndproc,
                ..Default::default()
            });
        }
        let window = create_ctrl(
            (WINDOW_EX_STYLE(0), WS_OVERLAPPEDWINDOW | WS_VISIBLE),
            FIXTURE_CLASS,
            w!("全局撤销 Rust · 独立合成输入框"),
            (120, 120, 580, 320),
            None,
            0,
            Some(inst),
        )
        .map_err(|e| e.to_string())?;
        let base = WS_CHILD | WS_VISIBLE | WS_TABSTOP;
        let edit = create_ctrl(
            (WS_EX_CLIENTEDGE, base | WS_VSCROLL | WINDOW_STYLE(0x1044)),
            w!("Edit"),
            w!("合成基准：你好😀"),
            (16, 16, 530, 220),
            Some(window),
            1,
            Some(inst),
        )
        .map_err(|e| e.to_string())?;
        let native_password = create_ctrl(
            (WS_EX_CLIENTEDGE, base | WINDOW_STYLE(0x20)),
            w!("Edit"),
            PCWSTR::null(),
            (16, 244, 240, 22),
            Some(window),
            2,
            Some(inst),
        )
        .map_err(|e| e.to_string())?;
        let provider_password = create_provider(window, inst, 3).map_err(|e| e.to_string())?;
        let _ = SECRET_READ_MARKER.set(info.with_extension("protected-value-requested.txt"));
        let target: IDropTarget =
            TextDropTarget(edit, info.with_extension("ole-events.txt")).into();
        RegisterDragDrop(edit, &target).map_err(|e| e.to_string())?;
        let _ = SetForegroundWindow(window);
        let _ = SetFocus(Some(edit));
        if let Some(parent) = info.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let body = format!(
            "{{\"window\":{},\"edit\":{},\"native_password\":{},\"provider_password\":{},\"pid\":{}}}",
            d::value(window), d::value(edit), d::value(native_password), d::value(provider_password), std::process::id()
        );
        fs::write(info, body).map_err(|e| e.to_string())?;
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        Ok(())
    }
}
unsafe extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match m {
        WM_CLOSE => {
            if let Ok(edit) = GetDlgItem(Some(h), 1) {
                let _ = RevokeDragDrop(edit);
            }
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            return LRESULT(0);
        }
        x if x == WM_APP + 42 => {
            let _ = SetForegroundWindow(h);
            if let Ok(edit) = GetDlgItem(Some(h), if matches!(w.0, 2 | 3) { w.0 as i32 } else { 1 })
            {
                focus_notify(edit);
            }
            return LRESULT(0);
        }
        x if x == WM_APP + 43 => {
            if let (Ok(edit), Ok(pw)) = (GetDlgItem(Some(h), 1), GetDlgItem(Some(h), 2)) {
                let _ = SetWindowTextW(edit, w!("前后"));
                let _ = SetWindowTextW(pw, PCWSTR(d::wide(SYNTHETIC_NATIVE_SECRET).as_ptr()));
                focus_notify(pw);
            }
            return LRESULT(0);
        }
        x if x == WM_APP + 44 => {
            if let Ok(mut provider) = GetDlgItem(Some(h), 3) {
                REVEALED.store(true, Relaxed);
                if w.0 == 1 {
                    if let Ok(rep) =
                        GetModuleHandleW(None).and_then(|i| create_provider(h, HINSTANCE(i.0), 3))
                    {
                        let _ = DestroyWindow(provider);
                        provider = rep;
                    }
                }
                focus_notify(provider);
                return LRESULT(d::value(provider));
            }
            return LRESULT(0);
        }
        x if x == WM_APP + 45 => {
            if let Ok(inst) = GetModuleHandleW(None).map(|m| HINSTANCE(m.0)) {
                if w.0 == 0 {
                    if let Ok(plain) = create_provider(h, inst, 4) {
                        focus_notify(plain);
                        return LRESULT(d::value(plain));
                    }
                } else if let Ok(win) = create_ctrl(
                    (WINDOW_EX_STYLE(0), WS_OVERLAPPEDWINDOW),
                    FIXTURE_CLASS,
                    w!("Synthetic protected window"),
                    (160, 160, 340, 180),
                    Some(h),
                    0,
                    Some(inst),
                ) {
                    let secret = d::wide(SYNTHETIC_NATIVE_SECRET);
                    if let Ok(pw) = create_ctrl(
                        (
                            WS_EX_CLIENTEDGE,
                            WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(0x20),
                        ),
                        w!("Edit"),
                        PCWSTR(secret.as_ptr()),
                        (16, 20, 240, 24),
                        Some(win),
                        0,
                        Some(inst),
                    ) {
                        PLAIN_DELETED.store(true, Relaxed);
                        let _ = ShowWindow(win, SW_SHOW);
                        let _ = SetForegroundWindow(win);
                        focus_notify(pw);
                        return LRESULT(d::value(win));
                    }
                    let _ = DestroyWindow(win);
                }
            }
            return LRESULT(0);
        }
        x if x == WM_APP + 46 => {
            let next = create_ctrl(
                (WS_EX_CLIENTEDGE, WS_CHILD | WS_VISIBLE | WS_TABSTOP),
                w!("Edit"),
                w!("合成普通第二框"),
                (270, 244, 260, 22),
                Some(h),
                5,
                None,
            );
            if let (Ok(old), Ok(next)) = (GetDlgItem(Some(h), 1), next) {
                let _ = SetFocus(Some(next));
                let _ = SetWindowTextW(old, w!("前后"));
                if w.0 != 0 {
                    let _ = RevokeDragDrop(old);
                    let _ = DestroyWindow(old);
                }
                NotifyWinEvent(0x8005, next, -4, 0);
                return LRESULT(d::value(next));
            }
            return LRESULT(0);
        }
        x if x == WM_APP + 47 => {
            if GetForegroundWindow() == h && d::pid(l.0) == w.0 as u32 {
                if let Ok(old) = GetDlgItem(Some(h), 1) {
                    let _ = SetWindowTextW(old, w!("前后"));
                    return LRESULT(SetForegroundWindow(d::hwnd(l.0)).as_bool() as isize);
                }
            }
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(h, m, w, l)
}
