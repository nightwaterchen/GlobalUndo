//! Pure-Rust Win32 window host (`"Window Class"`, `"GlobalUndoMenuWindow"`)
//! with native Direct2D canvas blitting, zero-focus-loss `WM_MOUSEACTIVATE`, and IME `EDIT` subcontrols.
use crate::app::{App, EditKind, ModalDragJob, PointerBtn};
use global_undo::{
    metrics::ModalUi,
    native_ui::{
        d2d::NativeCanvas,
        layout,
        theme::{self, Palette},
        LogicalRect, MainHit, NativeEditRects,
    },
    platform::{desktop as d, drag},
};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    ffi::c_void,
    mem::size_of,
    rc::{Rc, Weak},
    sync::{
        atomic::{AtomicBool, Ordering::Relaxed},
        Mutex, OnceLock,
    },
};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
};

pub const WM_APP_WAKE: u32 = WM_APP + 1;
const WM_MOUSELEAVE_MSG: u32 = 0x02A3;

const TIMER_PERIODIC: usize = 1;
const TIMER_ANIM: usize = 2;
const TIMER_SEARCH: usize = 3;
const TIMER_SUBMENU: usize = 4;
const TIMER_HOVER: usize = 5;
const TIMER_EXIT: usize = 6;
const TIMER_CLIP_AVOID: usize = 7;
const TIMER_DRAG_WATCH: usize = 8;

const ID_EDIT_SEARCH: usize = 101;
const ID_EDIT_CATEGORY: usize = 102;
const ID_EDIT_VAULT1: usize = 103;
const ID_EDIT_VAULT2: usize = 104;

const EM_SETSEL_MSG: u32 = 0x00B1;
const EM_GETSEL_MSG: u32 = 0x00B0;
const EN_CHANGE_CODE: u16 = 0x0300;
const EN_SETFOCUS_CODE: u16 = 0x0100;
const EN_KILLFOCUS_CODE: u16 = 0x0200;

static HOST_CLASSES: OnceLock<()> = OnceLock::new();
static EDIT_PROCS: OnceLock<Mutex<HashMap<isize, (isize, EditKind)>>> = OnceLock::new();
static HOST_SIZE_MOVING: AtomicBool = AtomicBool::new(false);

thread_local! {
    static ACTIVE_HOST: RefCell<Option<Rc<WinHost>>> = const { RefCell::new(None) };
}

pub fn host_in_size_move() -> bool {
    (HOST_SIZE_MOVING.load(Relaxed) && d::down(VK_LBUTTON.0)) || d::in_size_move()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WindowRole {
    Main,
    Menu,
    Submenu,
}

pub struct WinHost {
    pub main_hwnd: isize,
    pub menu_hwnd: isize,
    pub submenu_hwnd: isize,
    edits: [isize; 4],
    active_edit: Cell<Option<EditKind>>,
    suppress_edit_notify: Cell<bool>,
    app: RefCell<Option<Weak<RefCell<App>>>>,
    main_canvas: RefCell<NativeCanvas>,
    menu_canvas: RefCell<NativeCanvas>,
    submenu_canvas: RefCell<NativeCanvas>,
    font_scale: Cell<f32>,
    edit_font: Cell<isize>,
    small_edit_font: Cell<isize>,
    paper_brush_light: isize,
    paper_brush_dark: isize,
    tracking_leave_main: Cell<bool>,
    tracking_leave_menu: Cell<bool>,
    tracking_leave_sub: Cell<bool>,
    ignore_next_lbuttonup: Cell<bool>,
    releasing_capture: Cell<bool>,
    main_click_through: Cell<bool>,
    anim_timer_on: Cell<bool>,
    clip_timer_on: Cell<bool>,
    drag_timer_on: Cell<bool>,
    pending_edit_sync: Cell<bool>,
}

#[derive(Clone)]
pub struct WinHostHandle {
    inner: Weak<WinHost>,
}

impl WinHostHandle {
    pub fn main_hwnd(&self) -> isize {
        self.inner.upgrade().map_or(0, |h| h.main_hwnd)
    }

    pub fn menu_hwnd(&self, is_submenu: bool) -> isize {
        self.inner.upgrade().map_or(0, |h| {
            if is_submenu {
                h.submenu_hwnd
            } else {
                h.menu_hwnd
            }
        })
    }

    pub fn place_main(&self, area: RECT, topmost: bool, activate: bool, popup_size: (f32, f32)) {
        if let Some(h) = self.inner.upgrade() {
            h.place_main(area, topmost, activate, popup_size);
        }
    }

    pub fn hide_main(&self) {
        if let Some(h) = self.inner.upgrade() {
            h.hide_main();
        }
    }

    pub fn set_main_click_through(&self, click_through: bool) {
        if let Some(h) = self.inner.upgrade() {
            h.set_main_click_through(click_through);
        }
    }

    pub fn set_main_pinned(&self, pinned: bool) {
        if let Some(h) = self.inner.upgrade() {
            d::configure(h.main_hwnd, pinned, true);
            h.invalidate(h.main_hwnd);
        }
    }

    pub fn place_menu(&self, is_submenu: bool, area: RECT, activate: bool) {
        if let Some(h) = self.inner.upgrade() {
            h.place_menu(is_submenu, area, activate);
        }
    }

    pub fn hide_menu(&self, is_submenu: bool) {
        if let Some(h) = self.inner.upgrade() {
            let hwnd = if is_submenu {
                h.submenu_hwnd
            } else {
                h.menu_hwnd
            };
            if hwnd != 0 {
                d::no_activate(hwnd);
                unsafe {
                    let _ = ShowWindow(d::hwnd(hwnd), SW_HIDE);
                }
            }
        }
    }

    pub fn focus_edit(
        &self,
        kind: EditKind,
        text: &str,
        select_all: bool,
        caret_end: bool,
        rects: Option<NativeEditRects>,
    ) {
        if let Some(h) = self.inner.upgrade() {
            h.focus_edit(kind, text, select_all, caret_end, rects);
        }
    }

    pub fn sync_edit_text(&self, kind: EditKind, text: &str, caret_end: bool) {
        if let Some(h) = self.inner.upgrade() {
            h.set_edit_text(kind, text, caret_end);
            h.reposition_edits();
            h.invalidate(h.main_hwnd);
        }
    }

    pub fn sync_edit_layout(&self) {
        if let Some(h) = self.inner.upgrade() {
            h.reposition_edits();
        }
    }

    pub fn blur_edits(&self, restore_no_activate: bool) {
        if let Some(h) = self.inner.upgrade() {
            h.blur_edits(restore_no_activate);
        }
    }

    pub fn edit_has_selection(&self, kind: EditKind) -> bool {
        let Some(h) = self.inner.upgrade() else {
            return false;
        };
        let edit = h.edit_hwnd(kind);
        if edit == 0 {
            return false;
        }
        let (mut start, mut end) = (0u32, 0u32);
        unsafe {
            SendMessageW(
                d::hwnd(edit),
                EM_GETSEL_MSG,
                Some(WPARAM((&mut start as *mut u32) as usize)),
                Some(LPARAM((&mut end as *mut u32) as isize)),
            );
        }
        end > start
    }

    pub fn invalidate_main(&self) {
        if let Some(h) = self.inner.upgrade() {
            h.invalidate(h.main_hwnd);
        }
    }

    pub fn invalidate_menu(&self, is_submenu: bool) {
        if let Some(h) = self.inner.upgrade() {
            h.invalidate(if is_submenu {
                h.submenu_hwnd
            } else {
                h.menu_hwnd
            });
        }
    }

    pub fn set_anim_timer(&self, running: bool) {
        if let Some(h) = self.inner.upgrade() {
            if h.anim_timer_on.get() != running {
                h.anim_timer_on.set(running);
                unsafe {
                    if running {
                        let _ = SetTimer(Some(d::hwnd(h.main_hwnd)), TIMER_ANIM, 16, None);
                    } else {
                        let _ = KillTimer(Some(d::hwnd(h.main_hwnd)), TIMER_ANIM);
                    }
                }
            }
        }
    }

    pub fn set_clip_avoid_timer(&self, running: bool) {
        if let Some(h) = self.inner.upgrade() {
            if h.clip_timer_on.get() != running {
                h.clip_timer_on.set(running);
                unsafe {
                    if running {
                        let _ = SetTimer(Some(d::hwnd(h.main_hwnd)), TIMER_CLIP_AVOID, 300, None);
                    } else {
                        let _ = KillTimer(Some(d::hwnd(h.main_hwnd)), TIMER_CLIP_AVOID);
                    }
                }
            }
        }
    }

    pub fn schedule_search_debounce(&self, ms: u32) {
        if let Some(h) = self.inner.upgrade() {
            unsafe {
                let _ = SetTimer(Some(d::hwnd(h.main_hwnd)), TIMER_SEARCH, ms, None);
            }
        }
    }

    pub fn cancel_search_debounce(&self) {
        if let Some(h) = self.inner.upgrade() {
            unsafe {
                let _ = KillTimer(Some(d::hwnd(h.main_hwnd)), TIMER_SEARCH);
            }
        }
    }

    pub fn schedule_submenu_timer(&self, ms: u32) {
        if let Some(h) = self.inner.upgrade() {
            unsafe {
                let _ = SetTimer(Some(d::hwnd(h.main_hwnd)), TIMER_SUBMENU, ms, None);
            }
        }
    }

    pub fn cancel_submenu_timer(&self) {
        if let Some(h) = self.inner.upgrade() {
            unsafe {
                let _ = KillTimer(Some(d::hwnd(h.main_hwnd)), TIMER_SUBMENU);
            }
        }
    }

    pub fn schedule_hover_timer(&self, ms: u32) {
        if let Some(h) = self.inner.upgrade() {
            unsafe {
                let _ = SetTimer(Some(d::hwnd(h.main_hwnd)), TIMER_HOVER, ms, None);
            }
        }
    }

    pub fn cancel_hover_timer(&self) {
        if let Some(h) = self.inner.upgrade() {
            unsafe {
                let _ = KillTimer(Some(d::hwnd(h.main_hwnd)), TIMER_HOVER);
            }
        }
    }

    pub fn schedule_exit_after(&self, ms: u64) {
        if let Some(h) = self.inner.upgrade() {
            let clamped = ms.clamp(1, u32::MAX as u64) as u32;
            unsafe {
                let _ = SetTimer(Some(d::hwnd(h.main_hwnd)), TIMER_EXIT, clamped, None);
            }
        }
    }

    pub fn release_capture(&self) {
        if let Some(h) = self.inner.upgrade() {
            h.set_drag_watch_timer(false);
        }
        unsafe {
            let _ = ReleaseCapture();
        }
    }

    pub fn request_quit(&self) {
        unsafe {
            PostQuitMessage(0);
        }
    }
}

fn ensure_classes_registered(inst: HINSTANCE) {
    HOST_CLASSES.get_or_init(|| unsafe {
        let cursor = LoadCursorW(None, IDC_ARROW).unwrap_or_default();
        for (name, proc_fn) in [
            (
                "Window Class",
                host_wnd_proc as unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
            ),
            ("GlobalUndoMenuWindow", host_wnd_proc),
        ] {
            let wide_name = d::wide(name);
            let wc = WNDCLASSW {
                style: CS_DBLCLKS | CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(proc_fn),
                hInstance: inst,
                hCursor: cursor,
                lpszClassName: PCWSTR(wide_name.as_ptr()),
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
        }
    });
}

impl WinHost {
    pub fn new() -> Result<Rc<Self>, String> {
        unsafe {
            let inst = GetModuleHandleW(None)
                .map(|m| HINSTANCE(m.0))
                .map_err(|e| e.to_string())?;
            ensure_classes_registered(inst);

            let main_class = d::wide("Window Class");
            let main_title = d::wide("全局撤销");
            let main_h = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                PCWSTR(main_class.as_ptr()),
                PCWSTR(main_title.as_ptr()),
                WS_POPUP | WS_CLIPCHILDREN,
                0,
                0,
                316,
                424,
                None,
                None,
                Some(inst),
                None,
            )
            .map_err(|e| format!("创建主窗口失败：{e}"))?;

            let menu_class = d::wide("GlobalUndoMenuWindow");
            let menu_title = d::wide("票夹菜单");
            let menu_h = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
                PCWSTR(menu_class.as_ptr()),
                PCWSTR(menu_title.as_ptr()),
                WS_POPUP,
                0,
                0,
                224,
                240,
                None,
                None,
                Some(inst),
                None,
            )
            .map_err(|e| format!("创建菜单窗口失败：{e}"))?;

            let sub_h = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
                PCWSTR(menu_class.as_ptr()),
                PCWSTR(menu_title.as_ptr()),
                WS_POPUP,
                0,
                0,
                220,
                240,
                None,
                None,
                Some(inst),
                None,
            )
            .map_err(|e| format!("创建子菜单窗口失败：{e}"))?;

            d::configure(d::value(main_h), false, true);
            d::configure(d::value(menu_h), true, false);
            d::configure(d::value(sub_h), true, false);

            let create_child_edit = |id: usize, password: bool| -> Result<isize, String> {
                let mut style = WS_CHILD | WINDOW_STYLE(ES_AUTOHSCROLL as u32);
                if password {
                    style |= WINDOW_STYLE(ES_PASSWORD as u32);
                }
                let eh = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("Edit"),
                    w!(""),
                    style,
                    0,
                    0,
                    80,
                    20,
                    Some(main_h),
                    Some(HMENU(id as *mut c_void)),
                    Some(inst),
                    None,
                )
                .map_err(|e| format!("创建原生输入框失败：{e}"))?;
                Ok(d::value(eh))
            };

            let search_edit = create_child_edit(ID_EDIT_SEARCH, false)?;
            let cat_edit = create_child_edit(ID_EDIT_CATEGORY, false)?;
            let v1_edit = create_child_edit(ID_EDIT_VAULT1, true)?;
            let v2_edit = create_child_edit(ID_EDIT_VAULT2, true)?;
            let edits = [search_edit, cat_edit, v1_edit, v2_edit];
            let kinds = [
                EditKind::Search,
                EditKind::Category,
                EditKind::VaultPass1,
                EditKind::VaultPass2,
            ];
            {
                let mut map = EDIT_PROCS.get_or_init(Default::default).lock().unwrap();
                for (&eh, kind) in edits.iter().zip(kinds) {
                    let old = SetWindowLongPtrW(
                        d::hwnd(eh),
                        GWLP_WNDPROC,
                        edit_subclass_proc as *const () as isize,
                    );
                    map.insert(eh, (old, kind));
                }
            }

            let brush_light =
                CreateSolidBrush(COLORREF(Palette::LIGHT.paper.to_colorref())).0 as isize;
            let brush_dark =
                CreateSolidBrush(COLORREF(Palette::DARK.paper.to_colorref())).0 as isize;

            let main_canvas = NativeCanvas::new()?;
            let menu_canvas = main_canvas.share()?;
            let submenu_canvas = main_canvas.share()?;
            let host = Rc::new(Self {
                main_hwnd: d::value(main_h),
                menu_hwnd: d::value(menu_h),
                submenu_hwnd: d::value(sub_h),
                edits,
                active_edit: Cell::new(None),
                suppress_edit_notify: Cell::new(false),
                app: RefCell::new(None),
                main_canvas: RefCell::new(main_canvas),
                menu_canvas: RefCell::new(menu_canvas),
                submenu_canvas: RefCell::new(submenu_canvas),
                font_scale: Cell::new(0.0),
                edit_font: Cell::new(0),
                small_edit_font: Cell::new(0),
                paper_brush_light: brush_light,
                paper_brush_dark: brush_dark,
                tracking_leave_main: Cell::new(false),
                tracking_leave_menu: Cell::new(false),
                tracking_leave_sub: Cell::new(false),
                ignore_next_lbuttonup: Cell::new(false),
                releasing_capture: Cell::new(false),
                main_click_through: Cell::new(false),
                anim_timer_on: Cell::new(false),
                clip_timer_on: Cell::new(false),
                drag_timer_on: Cell::new(false),
                pending_edit_sync: Cell::new(false),
            });

            host.ensure_fonts(d::window_scale(host.main_hwnd));
            let _ = SetTimer(Some(main_h), TIMER_PERIODIC, 250, None);
            ACTIVE_HOST.with(|cell| *cell.borrow_mut() = Some(host.clone()));
            Ok(host)
        }
    }

    pub fn handle(self: &Rc<Self>) -> WinHostHandle {
        WinHostHandle {
            inner: Rc::downgrade(self),
        }
    }

    pub fn attach_app(&self, app: &Rc<RefCell<App>>) {
        *self.app.borrow_mut() = Some(Rc::downgrade(app));
    }

    /// Detach `app` and clear the `ACTIVE_HOST` TLS reference so `WinHost` (HWNDs + D2D/DWrite + COM)
    /// drops deterministically before `main()` exits instead of under `ExitProcess` / TLS teardown.
    pub fn detach(&self) {
        *self.app.borrow_mut() = None;
        let _ = ACTIVE_HOST.try_with(|cell| {
            *cell.borrow_mut() = None;
        });
    }

    pub fn run_message_loop(&self) -> Result<(), String> {
        unsafe {
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        self.detach();
        Ok(())
    }

    fn set_drag_watch_timer(&self, running: bool) {
        if self.main_hwnd != 0 && self.drag_timer_on.replace(running) != running {
            unsafe {
                if running {
                    let _ = SetTimer(Some(d::hwnd(self.main_hwnd)), TIMER_DRAG_WATCH, 16, None);
                } else {
                    let _ = KillTimer(Some(d::hwnd(self.main_hwnd)), TIMER_DRAG_WATCH);
                }
            }
        }
    }

    fn run_pending_modal_drag(&self) {
        let Some(job) = self.with_app(|a| a.take_pending_drag()).flatten() else {
            return;
        };
        self.set_drag_watch_timer(false);
        unsafe {
            let _ = ReleaseCapture();
        }
        let (item, res) = match job {
            ModalDragJob::Text { item, payload } => {
                let _guard = ModalUi::start();
                let r = drag::drag(&payload);
                (item, r)
            }
            ModalDragJob::Image {
                item,
                png,
                sha256,
                source_path,
            } => {
                let _guard = ModalUi::start();
                let r = drag::drag_image(&png, &sha256, source_path.as_deref());
                (item, r)
            }
        };
        self.with_app(|a| a.finish_modal_drag(item, res));
    }

    fn with_app<R>(&self, f: impl FnOnce(&mut App) -> R) -> Option<R> {
        let weak = self.app.borrow().clone()?;
        let rc = weak.upgrade()?;
        let res = {
            let mut guard = rc.try_borrow_mut().ok()?;
            f(&mut guard)
        };
        if self.pending_edit_sync.replace(false) {
            self.reposition_edits();
        }
        Some(res)
    }

    fn role_for(&self, hwnd: isize) -> Option<WindowRole> {
        if hwnd == self.main_hwnd {
            Some(WindowRole::Main)
        } else if hwnd == self.menu_hwnd {
            Some(WindowRole::Menu)
        } else if hwnd == self.submenu_hwnd {
            Some(WindowRole::Submenu)
        } else {
            None
        }
    }

    fn edit_hwnd(&self, kind: EditKind) -> isize {
        match kind {
            EditKind::Search => self.edits[0],
            EditKind::Category => self.edits[1],
            EditKind::VaultPass1 => self.edits[2],
            EditKind::VaultPass2 => self.edits[3],
        }
    }

    fn is_own_edit(&self, hwnd: isize) -> Option<EditKind> {
        if hwnd == self.edits[0] {
            Some(EditKind::Search)
        } else if hwnd == self.edits[1] {
            Some(EditKind::Category)
        } else if hwnd == self.edits[2] {
            Some(EditKind::VaultPass1)
        } else if hwnd == self.edits[3] {
            Some(EditKind::VaultPass2)
        } else {
            None
        }
    }

    fn ensure_fonts(&self, scale: f32) {
        let scale = scale.max(1.0);
        if (self.font_scale.get() - scale).abs() < 0.01 && self.edit_font.get() != 0 {
            return;
        }
        self.font_scale.set(scale);
        unsafe {
            let face = d::wide(theme::FONT_FAMILY);
            let make_font = |px: f32| -> HFONT {
                CreateFontW(
                    -(px * scale).round() as i32,
                    0,
                    0,
                    0,
                    FW_NORMAL.0 as i32,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    OUT_DEFAULT_PRECIS,
                    CLIP_DEFAULT_PRECIS,
                    CLEARTYPE_QUALITY,
                    DEFAULT_PITCH.0 as u32,
                    PCWSTR(face.as_ptr()),
                )
            };
            let f_main = make_font(12.5);
            let f_small = make_font(11.5);
            let old_main = self.edit_font.replace(f_main.0 as isize);
            let old_small = self.small_edit_font.replace(f_small.0 as isize);
            for (idx, &eh) in self.edits.iter().enumerate() {
                if eh != 0 {
                    let hf = if idx == 1 {
                        f_small.0 as usize
                    } else {
                        f_main.0 as usize
                    };
                    SendMessageW(d::hwnd(eh), WM_SETFONT, Some(WPARAM(hf)), Some(LPARAM(1)));
                }
            }
            if old_main != 0 {
                let _ = DeleteObject(HGDIOBJ(old_main as *mut c_void));
            }
            if old_small != 0 {
                let _ = DeleteObject(HGDIOBJ(old_small as *mut c_void));
            }
        }
    }

    fn apply_region(&self, hwnd: isize, role: WindowRole) {
        if hwnd == 0 {
            return;
        }
        let mut r = RECT::default();
        unsafe {
            if GetClientRect(d::hwnd(hwnd), &mut r).is_err() {
                return;
            }
        }
        let (pw, ph) = (r.right - r.left, r.bottom - r.top);
        if pw <= 0 || ph <= 0 {
            return;
        }
        let scale = d::window_scale(hwnd).max(1.0);
        let notch_logical = match role {
            WindowRole::Main => theme::WINDOW_NOTCH,
            WindowRole::Menu | WindowRole::Submenu => theme::MENU_NOTCH,
        };
        let notch_px = (notch_logical * scale).round() as i32;
        let rgn = layout::create_notched_rgn(pw, ph, notch_px);
        if !rgn.is_invalid() && !rgn.0.is_null() {
            unsafe {
                if SetWindowRgn(d::hwnd(hwnd), Some(rgn), true) == 0 {
                    let _ = DeleteObject(HGDIOBJ(rgn.0));
                }
            }
        }
    }

    fn place_main(&self, mut area: RECT, topmost: bool, activate: bool, popup_size: (f32, f32)) {
        if self.main_hwnd == 0 {
            return;
        }
        self.set_main_click_through(false);
        d::clipboard_owner(self.main_hwnd);
        if activate {
            d::interactive(self.main_hwnd);
        } else {
            d::no_activate(self.main_hwnd);
        }
        d::configure(self.main_hwnd, topmost, !topmost);
        d::place(self.main_hwnd, area, topmost);

        let scale = d::window_scale(self.main_hwnd).max(1.0);
        self.ensure_fonts(scale);
        let (lw, lh) = popup_size;
        if lw > 0.0 && lh > 0.0 {
            let (pw, ph) = ((lw * scale).round() as i32, (lh * scale).round() as i32);
            if (area.right - area.left - pw).abs() > 1 || (area.bottom - area.top - ph).abs() > 1 {
                let work = d::work_area(area);
                let x = area.left.clamp(work.left, (work.right - pw).max(work.left));
                let y = area.top.clamp(work.top, (work.bottom - ph).max(work.top));
                area = RECT {
                    left: x,
                    top: y,
                    right: x + pw,
                    bottom: y + ph,
                };
                d::place(self.main_hwnd, area, topmost);
            }
        }
        self.apply_region(self.main_hwnd, WindowRole::Main);
        if activate {
            d::activate(self.main_hwnd);
        }
        self.reposition_edits();
        self.invalidate(self.main_hwnd);
    }

    fn hide_main(&self) {
        self.blur_edits(true);
        if self.main_hwnd != 0 {
            unsafe {
                let _ = ShowWindow(d::hwnd(self.main_hwnd), SW_HIDE);
            }
        }
        self.set_main_click_through(false);
    }

    fn set_main_click_through(&self, closing_guard: bool) {
        if self.main_hwnd == 0 || self.main_click_through.replace(closing_guard) == closing_guard {
            return;
        }
        // Keep the notched GDI window opaque (NO WS_EX_LAYERED flicker and NO WS_EX_TRANSPARENT)
        // so any rapid 2nd click of a double-click lands harmlessly on our MA_NOACTIVATE popup
        // instead of punching through to mis-click underlying windows!
        unsafe {
            let h = d::hwnd(self.main_hwnd);
            if closing_guard {
                if GetCapture() == h {
                    let _ = ReleaseCapture();
                }
                d::no_activate(self.main_hwnd);
            }
        }
    }

    fn place_menu(&self, is_submenu: bool, area: RECT, activate: bool) {
        let hwnd = if is_submenu {
            self.submenu_hwnd
        } else {
            self.menu_hwnd
        };
        if hwnd == 0 {
            return;
        }
        if activate {
            d::interactive(hwnd);
        } else {
            d::no_activate(hwnd);
        }
        d::configure(hwnd, true, false);
        d::place(hwnd, area, true);
        self.apply_region(
            hwnd,
            if is_submenu {
                WindowRole::Submenu
            } else {
                WindowRole::Menu
            },
        );
        if activate {
            d::activate(hwnd);
        }
        self.invalidate(hwnd);
    }

    fn set_edit_text(&self, kind: EditKind, text: &str, caret_end: bool) {
        let eh = self.edit_hwnd(kind);
        if eh == 0 {
            return;
        }
        let current = read_edit_text(eh);
        if current != text {
            self.suppress_edit_notify.set(true);
            let wide = d::wide(text);
            unsafe {
                let _ = SetWindowTextW(d::hwnd(eh), PCWSTR(wide.as_ptr()));
            }
            self.suppress_edit_notify.set(false);
        }
        if caret_end {
            let len = text.encode_utf16().count();
            unsafe {
                SendMessageW(
                    d::hwnd(eh),
                    EM_SETSEL_MSG,
                    Some(WPARAM(len)),
                    Some(LPARAM(len as isize)),
                );
            }
        }
    }

    fn apply_edit_rects(&self, rects: NativeEditRects, scale: f32) {
        let active = self.active_edit.get();
        let apply_one = |kind: EditKind, opt_rect: Option<LogicalRect>| {
            let eh = self.edit_hwnd(kind);
            if eh == 0 {
                return;
            }
            if active == Some(kind) {
                if let Some(r) = opt_rect {
                    let px = (r.x * scale).round() as i32;
                    let py = (r.y * scale).round() as i32;
                    let pw = (r.w * scale).round().max(16.0) as i32;
                    let ph = (r.h * scale).round().max(14.0) as i32;
                    unsafe {
                        let _ = SetWindowPos(
                            d::hwnd(eh),
                            Some(HWND_TOP),
                            px,
                            py,
                            pw,
                            ph,
                            SWP_NOACTIVATE | SWP_SHOWWINDOW,
                        );
                    }
                    return;
                }
            }
            unsafe {
                let _ = ShowWindow(d::hwnd(eh), SW_HIDE);
            }
        };

        apply_one(EditKind::Search, rects.search);
        apply_one(EditKind::Category, rects.category);
        apply_one(EditKind::VaultPass1, rects.vault_pass1);
        apply_one(EditKind::VaultPass2, rects.vault_pass2);
    }

    fn reposition_edits(&self) {
        if self.main_hwnd == 0 {
            return;
        }
        let scale = d::window_scale(self.main_hwnd).max(1.0);
        self.ensure_fonts(scale);
        let Some(rects) = self.with_app(|a| {
            let (lw, lh) = a.logical_size_for_client(self.client_size(self.main_hwnd), scale);
            layout::edit_rects(&a.state, lw, lh)
        }) else {
            self.pending_edit_sync.set(true);
            return;
        };
        self.apply_edit_rects(rects, scale);
    }

    fn focus_edit(
        &self,
        kind: EditKind,
        text: &str,
        select_all: bool,
        caret_end: bool,
        rects: Option<NativeEditRects>,
    ) {
        let eh = self.edit_hwnd(kind);
        if eh == 0 || self.main_hwnd == 0 {
            return;
        }
        self.active_edit.set(Some(kind));
        d::interactive(self.main_hwnd);
        d::activate(self.main_hwnd);
        self.set_edit_text(kind, text, caret_end && !select_all);
        let scale = d::window_scale(self.main_hwnd).max(1.0);
        self.ensure_fonts(scale);
        if let Some(r) = rects {
            self.apply_edit_rects(r, scale);
        } else {
            self.reposition_edits();
        }
        unsafe {
            let _ = ShowWindow(d::hwnd(eh), SW_SHOW);
            let _ = SetFocus(Some(d::hwnd(eh)));
            if select_all {
                SendMessageW(
                    d::hwnd(eh),
                    EM_SETSEL_MSG,
                    Some(WPARAM(0)),
                    Some(LPARAM(-1)),
                );
            } else if caret_end {
                let len = text.encode_utf16().count();
                SendMessageW(
                    d::hwnd(eh),
                    EM_SETSEL_MSG,
                    Some(WPARAM(len)),
                    Some(LPARAM(len as isize)),
                );
            }
        }
        self.with_app(|a| {
            a.backend.signals.popup_active_edit.store(true, Relaxed);
            a.set_edit_focus_visual(Some(kind));
        });
        self.invalidate(self.main_hwnd);
    }

    fn blur_edits(&self, restore_no_activate: bool) {
        self.active_edit.set(None);
        for &eh in &self.edits {
            if eh != 0 {
                unsafe {
                    let _ = ShowWindow(d::hwnd(eh), SW_HIDE);
                }
            }
        }
        if restore_no_activate && self.main_hwnd != 0 {
            d::no_activate(self.main_hwnd);
        }
        self.with_app(|a| {
            a.backend.signals.popup_active_edit.store(false, Relaxed);
            a.set_edit_focus_visual(None);
        });
        self.invalidate(self.main_hwnd);
    }

    fn client_size(&self, hwnd: isize) -> (u32, u32) {
        let mut r = RECT::default();
        unsafe {
            let _ = GetClientRect(d::hwnd(hwnd), &mut r);
        }
        (
            (r.right - r.left).max(1) as u32,
            (r.bottom - r.top).max(1) as u32,
        )
    }

    fn invalidate(&self, hwnd: isize) {
        if hwnd != 0 {
            unsafe {
                let _ = InvalidateRect(Some(d::hwnd(hwnd)), None, false);
            }
        }
    }

    fn ensure_track_leave(&self, hwnd: isize, role: WindowRole) {
        let cell = match role {
            WindowRole::Main => &self.tracking_leave_main,
            WindowRole::Menu => &self.tracking_leave_menu,
            WindowRole::Submenu => &self.tracking_leave_sub,
        };
        if !cell.get() {
            let mut tme = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: d::hwnd(hwnd),
                dwHoverTime: 0,
            };
            if unsafe { TrackMouseEvent(&mut tme).is_ok() } {
                cell.set(true);
            }
        }
    }

    fn clear_track_leave(&self, role: WindowRole) {
        match role {
            WindowRole::Main => self.tracking_leave_main.set(false),
            WindowRole::Menu => self.tracking_leave_menu.set(false),
            WindowRole::Submenu => self.tracking_leave_sub.set(false),
        }
    }

    fn paint_window(&self, hwnd: isize, role: WindowRole) {
        unsafe {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(d::hwnd(hwnd), &mut ps);
            if !hdc.is_invalid() {
                let (pw, ph) = self.client_size(hwnd);
                let scale = d::window_scale(hwnd).max(1.0);
                match role {
                    WindowRole::Main => {
                        let mut canvas = self.main_canvas.borrow_mut();
                        let ok = self
                            .with_app(|a| canvas.render_main(&a.state, pw, ph, scale))
                            .unwrap_or(Ok(()));
                        if ok.is_ok() {
                            canvas.blit_to(hdc, pw as i32, ph as i32);
                        }
                    }
                    WindowRole::Menu => {
                        let mut canvas = self.menu_canvas.borrow_mut();
                        let ok = self
                            .with_app(|a| canvas.render_menu(&a.menu_state, pw, ph, scale))
                            .unwrap_or(Ok(()));
                        if ok.is_ok() {
                            canvas.blit_to(hdc, pw as i32, ph as i32);
                        }
                    }
                    WindowRole::Submenu => {
                        let mut canvas = self.submenu_canvas.borrow_mut();
                        let ok = self
                            .with_app(|a| canvas.render_menu(&a.submenu_state, pw, ph, scale))
                            .unwrap_or(Ok(()));
                        if ok.is_ok() {
                            canvas.blit_to(hdc, pw as i32, ph as i32);
                        }
                    }
                }
            }
            let _ = EndPaint(d::hwnd(hwnd), &ps);
        }
    }
}

impl Drop for WinHost {
    fn drop(&mut self) {
        unsafe {
            // Destroy windows BEFORE clearing EDIT_PROCS so subclassed Edit controls forward
            // WM_DESTROY / WM_NCDESTROY to their original EditWndProc and free internal heap/IME state.
            for &w in &[self.submenu_hwnd, self.menu_hwnd, self.main_hwnd] {
                if w != 0 && d::valid(w) {
                    let _ = DestroyWindow(d::hwnd(w));
                }
            }
            if let Some(map) = EDIT_PROCS.get() {
                if let Ok(mut guard) = map.lock() {
                    for &eh in &self.edits {
                        guard.remove(&eh);
                    }
                }
            }
            for &hf in &[self.edit_font.get(), self.small_edit_font.get()] {
                if hf != 0 {
                    let _ = DeleteObject(HGDIOBJ(hf as *mut c_void));
                }
            }
            for &hb in &[self.paper_brush_light, self.paper_brush_dark] {
                if hb != 0 {
                    let _ = DeleteObject(HGDIOBJ(hb as *mut c_void));
                }
            }
        }
    }
}

fn read_edit_text(edit_hwnd: isize) -> String {
    if edit_hwnd == 0 {
        return String::new();
    }
    unsafe {
        let len = GetWindowTextLengthW(d::hwnd(edit_hwnd));
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len as usize) + 2];
        let got = GetWindowTextW(d::hwnd(edit_hwnd), &mut buf);
        if got <= 0 {
            String::new()
        } else {
            String::from_utf16_lossy(&buf[..got as usize])
        }
    }
}

fn unpack_point(l: LPARAM) -> (i32, i32) {
    let x = (l.0 as u16 as i16) as i32;
    let y = ((l.0 >> 16) as u16 as i16) as i32;
    (x, y)
}

fn nc_border_hit_test(r: RECT, x: i32, y: i32, scale: f32) -> u32 {
    let scale = scale.max(1.0);
    let notch = (theme::WINDOW_NOTCH * scale).round() as i32;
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

fn current_modifiers() -> (bool, bool, bool) {
    (
        d::down(VK_CONTROL.0),
        d::down(VK_SHIFT.0),
        d::down(VK_MENU.0),
    )
}

unsafe extern "system" fn host_wnd_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let hwnd = d::value(h);
    let host_opt = ACTIVE_HOST
        .try_with(|cell| cell.try_borrow().ok().and_then(|g| g.clone()))
        .ok()
        .flatten();
    let Some(host) = host_opt else {
        return DefWindowProcW(h, m, w, l);
    };
    let Some(role) = host.role_for(hwnd) else {
        return DefWindowProcW(h, m, w, l);
    };

    match m {
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            host.paint_window(hwnd, role);
            return LRESULT(0);
        }
        WM_APP_WAKE if role == WindowRole::Main => {
            host.with_app(|a| a.tick());
            return LRESULT(0);
        }
        WM_TIMER if role == WindowRole::Main => {
            match w.0 {
                TIMER_PERIODIC => {
                    host.with_app(|a| a.tick());
                }
                TIMER_ANIM => {
                    host.with_app(|a| a.on_anim_frame());
                }
                TIMER_SEARCH => {
                    let _ = KillTimer(Some(h), TIMER_SEARCH);
                    host.with_app(|a| a.on_search_debounce_fired());
                }
                TIMER_SUBMENU => {
                    let _ = KillTimer(Some(h), TIMER_SUBMENU);
                    host.with_app(|a| a.on_submenu_timer_fired());
                }
                TIMER_HOVER => {
                    let _ = KillTimer(Some(h), TIMER_HOVER);
                    host.with_app(|a| a.on_hover_timer_fired());
                }
                TIMER_EXIT => {
                    let _ = KillTimer(Some(h), TIMER_EXIT);
                    PostQuitMessage(0);
                }
                TIMER_CLIP_AVOID => {
                    host.with_app(|a| a.on_clip_avoid_tick());
                }
                TIMER_DRAG_WATCH => {
                    let keep = host.with_app(|a| a.has_drag_candidate()).unwrap_or(false);
                    if !keep {
                        host.set_drag_watch_timer(false);
                    } else if !d::down(VK_LBUTTON.0) {
                        host.set_drag_watch_timer(false);
                        let _ = ReleaseCapture();
                        host.with_app(|a| a.cancel_drag_candidate());
                    } else if let Some(mut pt) = d::cursor_pos() {
                        let _ = ScreenToClient(h, &mut pt);
                        let scale = d::window_scale(hwnd).max(1.0);
                        let (lx, ly) = (pt.x as f32 / scale, pt.y as f32 / scale);
                        host.with_app(|a| a.on_main_pointer_move(lx, ly));
                        host.run_pending_modal_drag();
                    }
                }
                _ => {}
            }
            return LRESULT(0);
        }
        WM_GETMINMAXINFO if role == WindowRole::Main => {
            let scale = d::window_scale(hwnd).max(1.0);
            let mmi = &mut *(l.0 as *mut MINMAXINFO);
            mmi.ptMinTrackSize = POINT {
                x: (240.0 * scale).round() as i32,
                y: (240.0 * scale).round() as i32,
            };
            mmi.ptMaxTrackSize = POINT {
                x: (520.0 * scale).round() as i32,
                y: (680.0 * scale).round() as i32,
            };
            return LRESULT(0);
        }
        WM_DPICHANGED => {
            let suggested = &*(l.0 as *const RECT);
            let _ = SetWindowPos(
                h,
                None,
                suggested.left,
                suggested.top,
                suggested.right - suggested.left,
                suggested.bottom - suggested.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            host.ensure_fonts(d::window_scale(hwnd));
            host.apply_region(hwnd, role);
            if role == WindowRole::Main {
                host.reposition_edits();
            }
            host.invalidate(hwnd);
            return LRESULT(0);
        }
        WM_SIZE => {
            host.apply_region(hwnd, role);
            if role == WindowRole::Main {
                let scale = d::window_scale(hwnd).max(1.0);
                let (pw, ph) = host.client_size(hwnd);
                host.with_app(|a| a.on_host_resized(pw, ph, scale));
                host.reposition_edits();
            }
            host.invalidate(hwnd);
            return LRESULT(0);
        }
        WM_ACTIVATE if role == WindowRole::Main => {
            if (w.0 & 0xffff) == 0 {
                let other_pid = if l.0 != 0 { d::pid(l.0) } else { 0 };
                if other_pid != std::process::id() {
                    host.blur_edits(true);
                    host.with_app(|a| a.on_main_deactivated());
                }
            }
            return LRESULT(0);
        }
        WM_ENTERSIZEMOVE if role == WindowRole::Main => {
            HOST_SIZE_MOVING.store(true, Relaxed);
        }
        WM_EXITSIZEMOVE if role == WindowRole::Main => {
            HOST_SIZE_MOVING.store(false, Relaxed);
            host.with_app(|a| a.on_user_size_move_finished());
        }
        WM_NCHITTEST if role == WindowRole::Main => {
            if host.main_click_through.get() {
                return LRESULT(HTCLIENT as isize);
            }
            let (sx, sy) = unpack_point(l);
            let r = d::rect(hwnd);
            let scale = d::window_scale(hwnd).max(1.0);
            let border_hit = nc_border_hit_test(r, sx, sy, scale);
            if border_hit != HTCLIENT {
                return LRESULT(border_hit as isize);
            }
            let mut pt = POINT { x: sx, y: sy };
            let _ = ScreenToClient(h, &mut pt);
            let (lx, ly) = (pt.x as f32 / scale, pt.y as f32 / scale);
            let (pw, ph) = host.client_size(hwnd);
            let is_drag = host
                .with_app(|a| {
                    let (lw, lh) = a.logical_size_for_client((pw, ph), scale);
                    layout::hit_test_main(&a.state, lw, lh, lx, ly) == MainHit::WindowDrag
                })
                .unwrap_or(false);
            if is_drag {
                return LRESULT(HTCAPTION as isize);
            }
            return LRESULT(HTCLIENT as isize);
        }
        WM_MOUSEACTIVATE => {
            match role {
                WindowRole::Main => {
                    let mut pt = d::cursor_pos().unwrap_or_default();
                    let child = ChildWindowFromPoint(h, {
                        let mut cp = pt;
                        let _ = ScreenToClient(h, &mut cp);
                        cp
                    });
                    if !child.is_invalid() && host.is_own_edit(d::value(child)).is_some() {
                        d::interactive(hwnd);
                        host.with_app(|a| a.backend.signals.popup_active_edit.store(true, Relaxed));
                        return LRESULT(MA_ACTIVATE as isize);
                    }
                    let _ = ScreenToClient(h, &mut pt);
                    let scale = d::window_scale(hwnd).max(1.0);
                    let (lx, ly) = (pt.x as f32 / scale, pt.y as f32 / scale);
                    let (pw, ph) = host.client_size(hwnd);
                    let wants_edit_focus = host
                        .with_app(|a| {
                            let (lw, lh) = a.logical_size_for_client((pw, ph), scale);
                            let hit = layout::hit_test_main(&a.state, lw, lh, lx, ly);
                            match hit {
                                MainHit::SearchInput => {
                                    !a.state.locked
                                        && a.state.vault_mode.is_empty()
                                        && !a.state.locking
                                }
                                MainHit::CategoryEditInput | MainHit::AddCategoryButton => true,
                                MainHit::VaultPass1Input | MainHit::VaultPass2Input => {
                                    !a.state.locking
                                        && (a.state.locked || !a.state.vault_mode.is_empty())
                                }
                                _ => false,
                            }
                        })
                        .unwrap_or(false);
                    if wants_edit_focus {
                        d::interactive(hwnd);
                        host.with_app(|a| a.backend.signals.popup_active_edit.store(true, Relaxed));
                        return LRESULT(MA_ACTIVATE as isize);
                    }
                    // Zero-focus-loss rule: never steal focus or caret from external target window!
                    return LRESULT(MA_NOACTIVATE as isize);
                }
                WindowRole::Menu | WindowRole::Submenu => {
                    let menu_interactive =
                        host.with_app(|a| a.is_menu_activated()).unwrap_or(false);
                    return LRESULT(if menu_interactive {
                        MA_ACTIVATE as isize
                    } else {
                        MA_NOACTIVATE as isize
                    });
                }
            }
        }
        WM_CTLCOLOREDIT if role == WindowRole::Main => {
            let hdc = HDC(w.0 as *mut c_void);
            let dark = host.with_app(|a| a.state.dark).unwrap_or(false);
            let pal = Palette::for_dark(dark);
            let _ = SetTextColor(hdc, COLORREF(pal.ink.to_colorref()));
            let _ = SetBkColor(hdc, COLORREF(pal.paper.to_colorref()));
            let brush = if dark {
                host.paper_brush_dark
            } else {
                host.paper_brush_light
            };
            return LRESULT(brush);
        }
        WM_COMMAND if role == WindowRole::Main => {
            if !host.suppress_edit_notify.get() {
                let notify_code = ((w.0 >> 16) & 0xffff) as u16;
                let ctrl_hwnd = l.0;
                if let Some(kind) = host.is_own_edit(ctrl_hwnd) {
                    match notify_code {
                        EN_CHANGE_CODE => {
                            let text = read_edit_text(ctrl_hwnd);
                            host.with_app(|a| a.on_edit_text_changed(kind, text));
                            host.reposition_edits();
                            host.invalidate(hwnd);
                        }
                        EN_SETFOCUS_CODE => {
                            host.active_edit.set(Some(kind));
                            host.with_app(|a| {
                                a.backend.signals.popup_active_edit.store(true, Relaxed);
                                a.set_edit_focus_visual(Some(kind));
                            });
                            host.invalidate(hwnd);
                        }
                        EN_KILLFOCUS_CODE => {
                            let new_focus = d::value(GetFocus());
                            if host.is_own_edit(new_focus).is_none() {
                                host.with_app(|a| {
                                    a.backend.signals.popup_active_edit.store(false, Relaxed);
                                    a.set_edit_focus_visual(None);
                                });
                                host.invalidate(hwnd);
                            }
                        }
                        _ => {}
                    }
                }
            }
            return LRESULT(0);
        }
        WM_NCRBUTTONDOWN if role == WindowRole::Main => {
            host.with_app(|a| {
                if a.has_open_menu() {
                    a.close_menus(false);
                }
            });
            return LRESULT(0);
        }
        WM_NCRBUTTONUP if role == WindowRole::Main => {
            let (sx, sy) = unpack_point(l);
            host.with_app(|a| a.open_settings_menu(POINT { x: sx, y: sy }));
            return LRESULT(0);
        }
        WM_MOUSEMOVE => {
            host.ensure_track_leave(hwnd, role);
            let (cx, cy) = unpack_point(l);
            let scale = d::window_scale(hwnd).max(1.0);
            let (lx, ly) = (cx as f32 / scale, cy as f32 / scale);
            match role {
                WindowRole::Main => {
                    host.with_app(|a| a.on_main_pointer_move(lx, ly));
                    host.run_pending_modal_drag();
                }
                WindowRole::Menu => {
                    host.with_app(|a| a.on_menu_pointer_move(false, lx, ly));
                }
                WindowRole::Submenu => {
                    host.with_app(|a| a.on_menu_pointer_move(true, lx, ly));
                }
            }
            return LRESULT(0);
        }
        WM_MOUSELEAVE_MSG => {
            host.clear_track_leave(role);
            match role {
                WindowRole::Main => {
                    host.with_app(|a| a.on_main_pointer_leave());
                }
                WindowRole::Menu => {
                    host.with_app(|a| a.on_menu_pointer_leave(false));
                }
                WindowRole::Submenu => {
                    host.with_app(|a| a.on_menu_pointer_leave(true));
                }
            }
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            host.ignore_next_lbuttonup.set(false);
            let _ = SetCapture(h);
            let (cx, cy) = unpack_point(l);
            let scale = d::window_scale(hwnd).max(1.0);
            let (lx, ly) = (cx as f32 / scale, cy as f32 / scale);
            match role {
                WindowRole::Main => {
                    let watch = host
                        .with_app(|a| {
                            a.on_main_pointer_down(PointerBtn::Left, lx, ly);
                            a.has_drag_candidate()
                        })
                        .unwrap_or(false);
                    host.set_drag_watch_timer(watch);
                }
                WindowRole::Menu => {
                    host.with_app(|a| a.on_menu_pointer_down(false, lx, ly));
                }
                WindowRole::Submenu => {
                    host.with_app(|a| a.on_menu_pointer_down(true, lx, ly));
                }
            }
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            host.set_drag_watch_timer(false);
            host.releasing_capture.set(true);
            let _ = ReleaseCapture();
            host.releasing_capture.set(false);
            if host.ignore_next_lbuttonup.replace(false) {
                return LRESULT(0);
            }
            let (cx, cy) = unpack_point(l);
            let scale = d::window_scale(hwnd).max(1.0);
            let (lx, ly) = (cx as f32 / scale, cy as f32 / scale);
            match role {
                WindowRole::Main => {
                    host.with_app(|a| a.on_main_pointer_up(PointerBtn::Left, lx, ly));
                }
                WindowRole::Menu => {
                    host.with_app(|a| a.on_menu_pointer_up(false, lx, ly));
                }
                WindowRole::Submenu => {
                    host.with_app(|a| a.on_menu_pointer_up(true, lx, ly));
                }
            }
            return LRESULT(0);
        }
        WM_LBUTTONDBLCLK if role == WindowRole::Main => {
            host.ignore_next_lbuttonup.set(true);
            let (cx, cy) = unpack_point(l);
            let scale = d::window_scale(hwnd).max(1.0);
            let (lx, ly) = (cx as f32 / scale, cy as f32 / scale);
            host.with_app(|a| a.on_main_double_click(lx, ly));
            return LRESULT(0);
        }
        WM_RBUTTONDOWN if role == WindowRole::Main => {
            let (cx, cy) = unpack_point(l);
            let scale = d::window_scale(hwnd).max(1.0);
            host.with_app(|a| {
                a.on_main_pointer_down(PointerBtn::Right, cx as f32 / scale, cy as f32 / scale)
            });
            return LRESULT(0);
        }
        WM_RBUTTONUP if role == WindowRole::Main => {
            let (cx, cy) = unpack_point(l);
            let scale = d::window_scale(hwnd).max(1.0);
            host.with_app(|a| {
                a.on_main_pointer_up(PointerBtn::Right, cx as f32 / scale, cy as f32 / scale)
            });
            return LRESULT(0);
        }
        WM_MOUSEWHEEL if role == WindowRole::Main => {
            let delta = ((w.0 >> 16) as u16 as i16) as f32;
            let (sx, sy) = unpack_point(l);
            let mut pt = POINT { x: sx, y: sy };
            let _ = ScreenToClient(h, &mut pt);
            let scale = d::window_scale(hwnd).max(1.0);
            let shift = d::down(VK_SHIFT.0);
            host.with_app(|a| {
                a.on_main_wheel(
                    pt.x as f32 / scale,
                    pt.y as f32 / scale,
                    if shift { delta } else { 0.0 },
                    if shift { 0.0 } else { delta },
                )
            });
            return LRESULT(0);
        }
        WM_MOUSEHWHEEL if role == WindowRole::Main => {
            let delta = -(((w.0 >> 16) as u16 as i16) as f32);
            let (sx, sy) = unpack_point(l);
            let mut pt = POINT { x: sx, y: sy };
            let _ = ScreenToClient(h, &mut pt);
            let scale = d::window_scale(hwnd).max(1.0);
            host.with_app(|a| {
                a.on_main_wheel(pt.x as f32 / scale, pt.y as f32 / scale, delta, 0.0)
            });
            return LRESULT(0);
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let vk = (w.0 & 0xff) as u32;
            let (ctrl, shift, alt) = current_modifiers();
            let handled = match role {
                WindowRole::Menu | WindowRole::Submenu => host
                    .with_app(|a| a.handle_key(vk, ctrl, shift, alt, false))
                    .unwrap_or(false),
                WindowRole::Main => host
                    .with_app(|a| a.handle_key(vk, ctrl, shift, alt, false))
                    .unwrap_or(false),
            };
            if handled {
                return LRESULT(0);
            }
        }
        WM_CLOSE => {
            match role {
                WindowRole::Main => {
                    host.with_app(|a| a.hide());
                }
                WindowRole::Menu => {
                    host.with_app(|a| a.close_menus(true));
                }
                WindowRole::Submenu => {
                    host.with_app(|a| a.close_submenu(true));
                }
            }
            return LRESULT(0);
        }
        WM_CAPTURECHANGED => {
            if !host.releasing_capture.get() {
                host.set_drag_watch_timer(false);
                host.with_app(|a| a.clear_pressed_hit());
            }
            return LRESULT(0);
        }
        WM_DESTROY if role == WindowRole::Main => {
            PostQuitMessage(0);
            return LRESULT(0);
        }
        _ => {}
    }

    DefWindowProcW(h, m, w, l)
}

unsafe extern "system" fn edit_subclass_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let eh = d::value(h);
    let Some((old_proc, kind)) = EDIT_PROCS
        .get()
        .and_then(|map| map.lock().ok()?.get(&eh).copied())
    else {
        return DefWindowProcW(h, m, w, l);
    };
    type WndProcFn = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT;
    let call_old = |h: HWND, m: u32, w: WPARAM, l: LPARAM| -> LRESULT {
        if old_proc != 0 {
            CallWindowProcW(
                Some(std::mem::transmute::<isize, WndProcFn>(old_proc)),
                h,
                m,
                w,
                l,
            )
        } else {
            DefWindowProcW(h, m, w, l)
        }
    };

    if m == WM_NCDESTROY {
        if let Some(map) = EDIT_PROCS.get() {
            if let Ok(mut guard) = map.lock() {
                guard.remove(&eh);
            }
        }
        if old_proc != 0 {
            SetWindowLongPtrW(h, GWLP_WNDPROC, old_proc);
        }
        return call_old(h, m, w, l);
    }

    // Never intercept keys while Windows IME is actively composing CJK candidates!
    if matches!(m, WM_KEYDOWN | WM_SYSKEYDOWN) && !d::composing(eh) {
        let vk = (w.0 & 0xff) as u32;
        let (ctrl, shift, alt) = current_modifiers();
        let host_opt = ACTIVE_HOST
            .try_with(|cell| cell.try_borrow().ok().and_then(|g| g.clone()))
            .ok()
            .flatten();
        if let Some(host) = host_opt {
            match kind {
                EditKind::Search => {
                    let is_ctrl_num = ctrl && !alt && matches!(vk, 0x30..=0x39 | 0x60..=0x69);
                    let is_nav = matches!(
                        vk,
                        0x26 | 0x28 | 0x21 | 0x22 | 0x0d | 0x1b | 0x72 // Up, Down, PgUp, PgDn, Enter, Esc, F3
                    );
                    let is_ctrl_f = ctrl && !alt && !shift && vk == 0x46;
                    let ticket_tool =
                        !alt && ((ctrl && (vk == 0x4e || shift && vk == 0x46)) || vk == 0x71);
                    let is_ctrl_c = ctrl
                        && !alt
                        && vk == 0x43
                        && !host.handle().edit_has_selection(EditKind::Search);
                    let is_del_ticket =
                        vk == 0x2e && !shift && (ctrl || read_edit_text(eh).is_empty());

                    if is_ctrl_f {
                        SendMessageW(h, EM_SETSEL_MSG, Some(WPARAM(0)), Some(LPARAM(-1)));
                        return LRESULT(0);
                    }
                    if is_nav || is_ctrl_num || is_ctrl_c || is_del_ticket || ticket_tool {
                        host.with_app(|a| {
                            a.handle_key(vk, ctrl, shift, alt, true);
                        });
                        return LRESULT(0);
                    }
                }
                EditKind::Category => {
                    if vk == VK_RETURN.0 as u32 {
                        host.with_app(|a| a.finish_category_edit());
                        return LRESULT(0);
                    }
                    if vk == VK_ESCAPE.0 as u32 {
                        host.with_app(|a| a.abort_category_edit());
                        return LRESULT(0);
                    }
                }
                EditKind::VaultPass1 | EditKind::VaultPass2 => {
                    if vk == VK_TAB.0 as u32 {
                        let switched = host
                            .with_app(|a| {
                                if a.state.vault_mode == "setup" {
                                    let target = if kind == EditKind::VaultPass1 {
                                        EditKind::VaultPass2
                                    } else {
                                        EditKind::VaultPass1
                                    };
                                    a.focus_vault_field(target);
                                    true
                                } else {
                                    false
                                }
                            })
                            .unwrap_or(false);
                        if switched {
                            return LRESULT(0);
                        }
                    }
                    if vk == VK_RETURN.0 as u32 {
                        host.with_app(|a| {
                            if kind == EditKind::VaultPass1
                                && a.state.vault_mode == "setup"
                                && a.state.vault_pass2.is_empty()
                            {
                                a.focus_vault_field(EditKind::VaultPass2);
                            } else {
                                let p1 = a.state.vault_pass1.clone();
                                let p2 = a.state.vault_pass2.clone();
                                a.submit_vault(&p1, &p2);
                            }
                        });
                        return LRESULT(0);
                    }
                    if vk == VK_ESCAPE.0 as u32 {
                        host.with_app(|a| {
                            if !a.state.vault_mode.is_empty() {
                                a.close_vault_mode();
                            } else {
                                a.hide();
                            }
                        });
                        return LRESULT(0);
                    }
                }
            }
        }
    } else if m == WM_CHAR {
        let ch = w.0 as u32;
        // Suppress control characters (\r, \n, \x1b, \t, Ctrl+F=0x06) so Win32 single-line EDIT never beeps!
        if matches!(ch, 0x0d | 0x0a | 0x1b | 0x09 | 0x06) {
            return LRESULT(0);
        }
        if kind == EditKind::Search && d::down(VK_CONTROL.0) && !d::down(VK_MENU.0) {
            // Ctrl+0..9 or Ctrl+C without selection
            if matches!(ch, 0x30..=0x39) {
                return LRESULT(0);
            }
            if ch == 0x03 {
                let has_sel = ACTIVE_HOST
                    .try_with(|c| {
                        c.try_borrow().ok().and_then(|g| {
                            g.as_ref()
                                .map(|h| h.handle().edit_has_selection(EditKind::Search))
                        })
                    })
                    .ok()
                    .flatten()
                    .unwrap_or(false);
                if !has_sel {
                    return LRESULT(0);
                }
            }
        }
    }

    call_old(h, m, w, l)
}

#[cfg(test)]
mod tests {
    use super::*;
    use global_undo::{backend::Backend, core};
    use std::sync::{atomic::AtomicBool, Arc};

    #[test]
    fn win32_lbutton_click_survives_release_capture_wm_capturechanged() {
        let dir = std::env::temp_dir().join(format!("globalundo-winhost-click-{}", core::id()));
        let backend = Backend::start(dir.clone(), true, None).unwrap();
        let host = WinHost::new().unwrap();
        let app = Rc::new(RefCell::new(App::new_with_host(
            backend,
            dir.join("icons"),
            true,
            Some(host.handle()),
            None,
            Arc::new(AtomicBool::new(false)),
        )));
        host.attach_app(&app);
        {
            let mut a = app.borrow_mut();
            a.headless = true;
            a.headless_no_clipboard = true;
            a.init_from_settings();
            a.reset_and_refresh();
            assert_eq!(a.state.top_tab, "all");
        }

        // Compute client pixel coordinates for the "剪贴板" tab using actual window DPI scale.
        let main_h = d::hwnd(host.main_hwnd);
        let scale = d::window_scale(host.main_hwnd).max(1.0);
        // tab_clipboard_rect starts around x=122..130, y=64..92 in logical coordinates
        let px = (155.0 * scale).round() as i32;
        let py = (76.0 * scale).round() as i32;
        let lparam = LPARAM(((py as u32) << 16 | (px as u32 & 0xffff)) as isize);

        unsafe {
            // Exact Win32 sequence: WM_LBUTTONDOWN (SetCapture) -> WM_LBUTTONUP (ReleaseCapture -> WM_CAPTURECHANGED)
            SendMessageW(main_h, WM_LBUTTONDOWN, Some(WPARAM(1)), Some(lparam));
            assert!(
                app.borrow().state.pressed_hit.is_some(),
                "WM_LBUTTONDOWN must set pressed_hit"
            );
            SendMessageW(main_h, WM_LBUTTONUP, Some(WPARAM(0)), Some(lparam));
        }

        assert_eq!(
            app.borrow().state.top_tab,
            "clipboard",
            "WM_LBUTTONUP must not have pressed_hit wiped by ReleaseCapture -> WM_CAPTURECHANGED"
        );

        // External capture loss while button is still held MUST still clear pressed_hit.
        unsafe {
            SendMessageW(main_h, WM_LBUTTONDOWN, Some(WPARAM(1)), Some(lparam));
            assert!(app.borrow().state.pressed_hit.is_some());
            SendMessageW(main_h, WM_CAPTURECHANGED, Some(WPARAM(0)), Some(LPARAM(0)));
        }
        assert!(
            app.borrow().state.pressed_hit.is_none(),
            "External WM_CAPTURECHANGED must still clear pressed_hit"
        );

        host.detach();
        drop(app);
        drop(host);
        let _ = std::fs::remove_dir_all(dir);
    }
}
