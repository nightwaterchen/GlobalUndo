//! Small native modal forms. Windows handles tab order, IME, accessibility, DPI and password masking.
//! Templates contain labels only. User input is assigned after creation and never becomes a resource.
use super::*;
use global_undo::platform::signals::Signals;
use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::{HWND, LPARAM, WPARAM},
        Graphics::Gdi::{
            DrawTextW, FillRect, GetDC, GetStockObject, ReleaseDC, SelectObject, BLACK_BRUSH,
            DT_CALCRECT, DT_CENTER, DT_NOPREFIX, DT_WORDBREAK, HBRUSH, HGDIOBJ, WHITE_BRUSH,
        },
        UI::{
            Controls::{DRAWITEMSTRUCT, EM_EMPTYUNDOBUFFER, EM_SETLIMITTEXT},
            WindowsAndMessaging::*,
        },
    },
};
use zeroize::{Zeroize, Zeroizing};
mod shortcut;
pub(super) use shortcut::ShortcutPanel;

enum Control {
    Note(u16),
    Text {
        secret: bool,
        lines: u16,
        readonly: bool,
    },
    Choice(Vec<String>, Vec<Option<icons::AppIcon>>),
    Recorder,
    Check,
    Code(qrcode::QrCode),
}

struct Field {
    id: i32,
    label: String,
    kind: Control,
    value: Zeroizing<String>,
}

pub(super) struct Form {
    title: String,
    ok: String,
    cancel: String,
    fields: Vec<Field>,
    guard: Option<Arc<Signals>>,
    protect: bool,
    cancel_first: bool,
    ticket: Option<shortcut::Ticket>,
}

const FIRST: i32 = 110;
const WIDTH: u16 = 286;
const MARGIN: u16 = 12;

struct ItemSpec<'a> {
    class: u16,
    id: i32,
    options: u32,
    x: u16,
    y: u16,
    cx: u16,
    cy: u16,
    caption: &'a str,
    min_height: u16,
}

fn label_id(id: i32) -> i32 {
    id + 1000
}

impl Form {
    pub(super) fn new(title: &str, ok: &str) -> Self {
        Self {
            title: title.into(),
            ok: ok.into(),
            cancel: "取消".into(),
            fields: Vec::new(),
            guard: None,
            protect: true,
            cancel_first: false,
            ticket: None,
        }
    }
    pub(super) fn cancel_first(&mut self) {
        self.cancel_first = true;
    }
    pub(super) fn cancel_label(&mut self, label: &str) {
        self.cancel = label.into();
    }
    pub(super) fn public(&mut self) {
        self.protect = false;
    }
    fn add(&mut self, label: &str, kind: Control, value: &str) -> i32 {
        let id = FIRST + self.fields.len() as i32;
        self.fields.push(Field {
            id,
            label: label.into(),
            kind,
            value: Zeroizing::new(value.into()),
        });
        id
    }
    pub(super) fn note(&mut self, text: &str, lines: u16) {
        self.add(text, Control::Note(lines), "");
    }
    pub(super) fn input(&mut self, label: &str, value: &str) -> i32 {
        self.text(label, value, 1, false)
    }
    pub(super) fn password(&mut self, label: &str) -> i32 {
        self.add(
            label,
            Control::Text {
                secret: true,
                lines: 1,
                readonly: false,
            },
            "",
        )
    }
    pub(super) fn text(&mut self, label: &str, value: &str, lines: u16, readonly: bool) -> i32 {
        self.add(
            label,
            Control::Text {
                secret: false,
                lines,
                readonly,
            },
            value,
        )
    }
    pub(super) fn choice(&mut self, label: &str, choices: &[&str], index: usize) -> i32 {
        self.add(
            label,
            Control::Choice(choices.iter().map(|s| s.to_string()).collect(), Vec::new()),
            &index.to_string(),
        )
    }
    pub(super) fn icon_choice(
        &mut self,
        label: &str,
        choices: Vec<(String, Option<icons::AppIcon>)>,
    ) -> i32 {
        let (labels, icons) = choices.into_iter().unzip();
        self.add(label, Control::Choice(labels, icons), "0")
    }
    pub(super) fn check(&mut self, label: &str, checked: bool) -> i32 {
        self.add(label, Control::Check, if checked { "1" } else { "0" })
    }
    pub(super) fn qr(&mut self, code: qrcode::QrCode) {
        self.add("", Control::Code(code), "");
    }
    pub(super) fn value(&self, id: i32) -> &str {
        self.fields[(id - FIRST) as usize].value.as_str()
    }
    pub(super) fn number(&self, id: i32) -> usize {
        self.value(id).parse().unwrap_or_default()
    }
    pub(super) fn checked(&self, id: i32) -> bool {
        self.value(id) == "1"
    }

    fn layout(
        &self,
        width: u16,
        max_height: u16,
        qr_base: i32,
        measure: impl Fn(&str, u16, u16) -> u16,
    ) -> (Vec<ItemSpec<'_>>, u16) {
        let content = width - 2 * MARGIN;
        let mut items = Vec::new();
        let mut item = |class, id, options, x, y, cx, cy, caption, min_height| {
            items.push(ItemSpec {
                class,
                id,
                options,
                x,
                y,
                cx,
                cy,
                caption,
                min_height,
            });
        };
        let mut y = if self.ticket.is_some() { 23 } else { 10 };
        for f in &self.fields {
            match &f.kind {
                Control::Recorder => {
                    // The summary and the manual process input share the line below the picker.
                    item(
                        0x82,
                        shortcut::SUMMARY,
                        0x80,
                        MARGIN,
                        y - 22,
                        content,
                        18,
                        "",
                        18,
                    );
                    item(
                        0x82,
                        label_id(f.id),
                        0x80,
                        MARGIN,
                        y,
                        content,
                        12,
                        &f.label,
                        12,
                    );
                    y += 13;
                    let style = WS_TABSTOP.0
                        | WS_VSCROLL.0
                        | (LBS_NOTIFY | LBS_OWNERDRAWFIXED | LBS_HASSTRINGS | LBS_NOINTEGRALHEIGHT)
                            as u32;
                    item(0x83, f.id, style, MARGIN, y, content, 45, "", 30);
                    y += 50;
                    item(0x82, shortcut::HELP, 0x80, MARGIN, y, content, 23, "", 23);
                    y += 25;
                }
                Control::Note(lines) => {
                    let h = measure(&f.label, lines * 12, content);
                    item(0x82, f.id, 0x80, MARGIN, y, content, h, &f.label, h);
                    y += h + 5;
                }
                Control::Check => {
                    let h = measure(&f.label, 15, content.saturating_sub(12));
                    item(
                        0x80,
                        f.id,
                        WS_TABSTOP.0 | (BS_AUTOCHECKBOX | BS_MULTILINE) as u32,
                        MARGIN,
                        y,
                        content,
                        h,
                        &f.label,
                        h,
                    );
                    y += h + 6;
                }
                Control::Code(code) => {
                    let min_height = ((code.width() as i32 + 8) * 8 + qr_base - 1) / qr_base;
                    item(
                        0x82,
                        f.id,
                        13,
                        MARGIN,
                        y,
                        content,
                        176,
                        "",
                        (min_height as u16).clamp(40, 176),
                    );
                    y += 182;
                }
                kind => {
                    if !f.label.is_empty() {
                        let h = measure(&f.label, 12, content);
                        item(
                            0x82,
                            label_id(f.id),
                            0x80,
                            MARGIN,
                            y,
                            content,
                            h,
                            &f.label,
                            h,
                        );
                        y += h + 1;
                    }
                    if let Control::Text {
                        secret,
                        lines,
                        readonly,
                    } = *kind
                    {
                        let mut flags = WS_TABSTOP.0 | WS_BORDER.0;
                        if secret {
                            flags |= ES_PASSWORD as u32;
                        }
                        if readonly {
                            flags |= ES_READONLY as u32;
                        }
                        let h = if lines > 1 {
                            flags |= WS_VSCROLL.0
                                | (ES_MULTILINE | ES_AUTOVSCROLL | ES_WANTRETURN) as u32;
                            8 + lines * 11
                        } else {
                            flags |= ES_AUTOHSCROLL as u32;
                            18
                        };
                        item(
                            0x81,
                            f.id,
                            flags,
                            MARGIN,
                            y,
                            content,
                            h,
                            "",
                            if lines > 1 { 30.min(h) } else { h },
                        );
                        y += h + if self.ticket.is_some() { 4 } else { 7 };
                    } else {
                        let mut flags = WS_TABSTOP.0 | WS_VSCROLL.0 | CBS_DROPDOWNLIST as u32;
                        if self.ticket.is_some()
                            || matches!(kind, Control::Choice(_, icons) if !icons.is_empty())
                        {
                            flags |= (CBS_OWNERDRAWFIXED | CBS_HASSTRINGS) as u32;
                        }
                        item(0x85, f.id, flags, MARGIN, y, content, 135, "", 135);
                        y += if self.ticket.is_some() { 20 } else { 24 };
                    }
                }
            }
        }
        let buttons = if self.cancel.is_empty() { 1 } else { 2 };
        let cancel_first = self.cancel_first && buttons == 2;
        let button = |primary: bool| {
            WS_TABSTOP.0
                | if self.ticket.is_some() {
                    BS_OWNERDRAW as u32
                } else if primary {
                    BS_DEFPUSHBUTTON as u32
                } else {
                    0
                }
        };
        let button_width = (if self.ticket.is_some() { 46 } else { 64 })
            .min((content - 4 * (buttons - 1)) / buttons);
        item(
            0x80,
            1,
            button(!cancel_first),
            width - MARGIN - button_width * buttons - 4 * (buttons - 1),
            y + 2,
            button_width,
            18,
            &self.ok,
            18,
        );
        if buttons == 2 {
            item(
                0x80,
                2,
                button(cancel_first),
                width - MARGIN - button_width,
                y + 2,
                button_width,
                18,
                &self.cancel,
                18,
            );
        }
        let total = y + 30;
        let mut offset = 0;
        let mut excess = total.saturating_sub(max_height);
        for item in &mut items {
            item.y -= offset;
            let shrink = excess.min(item.cy - item.min_height);
            item.cy -= shrink;
            excess -= shrink;
            offset += shrink;
        }
        (items, total - offset)
    }

    fn template(&self) -> Vec<u32> {
        // Standard DLGTEMPLATE / DLGITEMTEMPLATE layout. Each item begins on a DWORD.
        let style = if self.ticket.is_some() {
            WS_POPUP.0 | WS_CLIPCHILDREN.0 | DS_SETFONT as u32
        } else {
            WS_POPUP.0
                | WS_CAPTION.0
                | WS_SYSMENU.0
                | DS_MODALFRAME as u32
                | DS_SETFONT as u32
                | DS_CENTER as u32
        };
        let width = if self.ticket.is_some() {
            shortcut::WIDTH
        } else {
            WIDTH
        };
        let (items, height) = self.layout(width, u16::MAX, 16, |_, h, _| h);
        let mut w = vec![
            style as u16,
            (style >> 16) as u16,
            0,
            0,
            items.len() as u16,
            0,
            0,
            width,
            height,
            0,
            0,
        ];
        w.extend(d::wide(&self.title));
        w.push(if self.ticket.is_some() { 9 } else { 10 });
        w.extend(d::wide("Microsoft YaHei UI"));
        for s in items {
            if w.len() % 2 != 0 {
                w.push(0);
            }
            let flags = s.options | WS_CHILD.0 | WS_VISIBLE.0;
            w.extend([
                flags as u16,
                (flags >> 16) as u16,
                0,
                0,
                s.x,
                s.y,
                s.cx,
                s.cy,
                s.id as u16,
                0xffff,
                s.class,
            ]);
            w.extend(d::wide(s.caption));
            w.push(0);
        }
        w.chunks(2)
            .map(|v| v[0] as u32 | (v.get(1).copied().unwrap_or(0) as u32) << 16)
            .collect()
    }

    pub(super) fn show(&mut self, app: &mut App) -> Result<bool, String> {
        if app.headless {
            return Ok(false);
        }
        let owner = app.main_hwnd();
        let template = self.template();
        self.guard = self.protect.then(|| app.backend.signals.clone());
        if self.blocked() {
            self.clear_values();
            return Err("票夹已锁定，请先解锁".into());
        }
        let result = app.run_modal(|| unsafe {
            DialogBoxIndirectParamW(
                None,
                template.as_ptr().cast(),
                (owner != 0).then(|| d::hwnd(owner)),
                Some(dialog_proc),
                LPARAM(self as *mut Self as isize),
            )
        });
        if self.blocked() {
            self.clear_values();
        }
        if result == -1 {
            return Err(format!("无法打开{}窗口", self.title));
        }
        if result == -2 {
            return Err("当前屏幕工作区不足，无法完整显示表单".into());
        }
        if result == -3 {
            return Err("无法绘制快捷键设置面板".into());
        }
        Ok(result == 1 && !self.blocked())
    }
    fn blocked(&self) -> bool {
        self.guard.as_ref().is_some_and(|s| {
            s.vault_locked.load(Relaxed) || s.has_pending_lock() || s.stop.load(Relaxed)
        })
    }
    fn clear_values(&mut self) {
        for field in &mut self.fields {
            field.value.zeroize();
        }
    }
}

fn work_bounds(
    work: RECT,
    frame_width: i32,
    frame_height: i32,
    base_x: i32,
    base_y: i32,
) -> (u16, u16) {
    let width = ((work.right - work.left - frame_width - 16) * 4 / base_x)
        .clamp(2 * MARGIN as i32 + 40, WIDTH as i32) as u16;
    let height = ((work.bottom - work.top - frame_height - 16) * 8 / base_y)
        .clamp(1, u16::MAX as i32) as u16;
    (width, height)
}

unsafe fn fit_to_work_area(hwnd: HWND, form: &Form) -> bool {
    let mut base = RECT {
        left: 0,
        top: 0,
        right: 4,
        bottom: 8,
    };
    let mut client = RECT::default();
    let mut frame = RECT::default();
    if MapDialogRect(hwnd, &mut base).is_err()
        || base.right <= 0
        || base.bottom <= 0
        || GetClientRect(hwnd, &mut client).is_err()
        || GetWindowRect(hwnd, &mut frame).is_err()
    {
        return true;
    }
    let extra_w = (frame.right - frame.left - client.right).max(0);
    let extra_h = (frame.bottom - frame.top - client.bottom).max(0);
    let anchor = form.ticket.as_ref().and_then(|t| t.panel.anchor);
    let work = d::work_area(anchor.map_or(frame, |a| a.0));
    let (width, max_height) = work_bounds(work, extra_w, extra_h, base.right, base.bottom);
    let width = if form.ticket.is_some() {
        width.min(shortcut::WIDTH)
    } else {
        width
    };
    let dc = GetDC(Some(hwnd));
    let font = SendMessageW(hwnd, WM_GETFONT, None, None).0;
    let old = if font != 0 && !dc.is_invalid() {
        SelectObject(dc, HGDIOBJ(font as *mut _))
    } else {
        HGDIOBJ::default()
    };
    let (items, height) = form.layout(width, max_height, base.bottom, |text, min, width| {
        if dc.is_invalid() {
            return min;
        }
        let mut text: Vec<u16> = text.encode_utf16().collect();
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: width as i32 * base.right / 4,
            bottom: 0,
        };
        let h = DrawTextW(
            dc,
            &mut text,
            &mut rc,
            DT_CALCRECT | DT_WORDBREAK | DT_NOPREFIX,
        );
        min.max(((h * 8 + base.bottom - 1) / base.bottom + 1).clamp(0, u16::MAX as i32) as u16)
    });
    if !old.is_invalid() {
        let _ = SelectObject(dc, old);
    }
    if !dc.is_invalid() {
        let _ = ReleaseDC(Some(hwnd), dc);
    }
    if height > max_height {
        return false;
    }
    for item in items {
        let mut rc = RECT {
            left: item.x as i32,
            top: item.y as i32,
            right: (item.x + item.cx) as i32,
            bottom: (item.y + item.cy) as i32,
        };
        if MapDialogRect(hwnd, &mut rc).is_ok() {
            if let Ok(control) = GetDlgItem(Some(hwnd), item.id) {
                let _ = SetWindowPos(
                    control,
                    None,
                    rc.left,
                    rc.top,
                    rc.right - rc.left,
                    rc.bottom - rc.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
    }
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: width as i32,
        bottom: height as i32,
    };
    if MapDialogRect(hwnd, &mut rc).is_ok() {
        let (w, h) = (rc.right + extra_w, rc.bottom + extra_h);
        if w > work.right - work.left || h > work.bottom - work.top {
            return false;
        }
        let (x, y) = if let Some((parent, row, scale)) = anchor {
            let at = place_submenu(
                parent,
                row,
                (w as f32 / scale, h as f32 / scale),
                scale,
                work,
            );
            (at.left, at.top)
        } else {
            (
                (work.left + (work.right - work.left - w) / 2).max(work.left),
                (work.top + (work.bottom - work.top - h) / 2).max(work.top),
            )
        };
        let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
    }
    true
}

fn edit_newlines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' && chars.peek() == Some(&'\n') {
            chars.next();
        }
        if c == '\r' || c == '\n' {
            out.push_str("\r\n");
        } else {
            out.push(c);
        }
    }
    out
}

unsafe fn clear_native_edits(hwnd: HWND, ptr: *mut Form) {
    let ids: Vec<_> = (*ptr)
        .fields
        .iter()
        .filter_map(|f| matches!(f.kind, Control::Text { .. }).then_some(f.id))
        .collect();
    for id in ids {
        let _ = SetDlgItemTextW(hwnd, id, PCWSTR([0u16].as_ptr()));
        SendDlgItemMessageW(hwnd, id, EM_EMPTYUNDOBUFFER, WPARAM(0), LPARAM(0));
    }
}

unsafe fn finish_dialog(hwnd: HWND, ptr: *mut Form, ok: bool) -> isize {
    let blocked = (*ptr).blocked();
    if blocked {
        (*ptr).clear_values();
    }
    clear_native_edits(hwnd, ptr);
    let _ = EndDialog(hwnd, if ok && !blocked { 1 } else { 2 });
    1
}

unsafe fn draw_choice(
    draw: &DRAWITEMSTRUCT,
    labels: &[String],
    icons: &[Option<icons::AppIcon>],
    ticket: Option<&shortcut::Ticket>,
) {
    use windows::Win32::{
        Foundation::COLORREF,
        Graphics::Gdi::{
            DrawFocusRect, GetSysColor, GetSysColorBrush, RestoreDC, SaveDC, SetBkMode,
            SetTextColor, COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT, COLOR_WINDOW, COLOR_WINDOWTEXT,
            DT_END_ELLIPSIS, DT_SINGLELINE, DT_VCENTER, TRANSPARENT,
        },
        UI::Controls::{ODS_FOCUS, ODS_NOFOCUSRECT, ODS_SELECTED},
    };
    let dc = draw.hDC;
    let (bg, fg) = if draw.itemState.0 & ODS_SELECTED.0 != 0 {
        (COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT)
    } else {
        (COLOR_WINDOW, COLOR_WINDOWTEXT)
    };
    let saved = SaveDC(dc);
    let color = if let Some(t) = ticket {
        t.choice_colors(draw)
    } else {
        FillRect(dc, &draw.rcItem, GetSysColorBrush(bg));
        COLORREF(GetSysColor(fg))
    };
    let index = draw.itemID as usize;
    let Some(label) = labels.get(index) else {
        let _ = RestoreDC(dc, saved);
        return;
    };
    let mut rect = draw.rcItem;
    let height = rect.bottom - rect.top;
    let pad = (height / 8).max(1);
    let size = height - 2 * pad;
    rect.left += pad;
    if let Some(Some(icon)) = icons.get(index) {
        let _ = DrawIconEx(
            dc,
            rect.left,
            rect.top + pad,
            icon.handle(),
            size,
            size,
            0,
            None,
            DI_NORMAL,
        );
        rect.left += size + pad * 2;
    }
    rect.right -= pad;
    SetBkMode(dc, TRANSPARENT);
    SetTextColor(dc, color);
    let mut text: Vec<_> = label.encode_utf16().collect();
    DrawTextW(
        dc,
        &mut text,
        &mut rect,
        DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
    );
    if draw.itemState.0 & ODS_FOCUS.0 != 0 && draw.itemState.0 & ODS_NOFOCUSRECT.0 == 0 {
        let _ = DrawFocusRect(dc, &draw.rcItem);
    }
    let _ = RestoreDC(dc, saved);
}

// The synchronous dialog owns its callback for the lifetime of Form::show. Do not keep
// a mutable reference across a SendMessage (control notifications may be reentrant).
unsafe extern "system" fn dialog_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> isize {
    if msg == WM_INITDIALOG {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, l.0);
        let form = &*(l.0 as *const Form);
        if form.blocked() {
            return finish_dialog(hwnd, l.0 as *mut Form, false);
        }
        for f in &form.fields {
            match &f.kind {
                Control::Text { lines, secret, .. } => {
                    let limit = if *secret {
                        1024
                    } else if *lines > 1 {
                        16 * 1024 * 1024
                    } else {
                        4096
                    };
                    SendDlgItemMessageW(hwnd, f.id, EM_SETLIMITTEXT, WPARAM(limit), LPARAM(0));
                    let display = Zeroizing::new(if *lines > 1 {
                        edit_newlines(&f.value)
                    } else {
                        f.value.to_string()
                    });
                    let mut value = d::wide(&display);
                    let _ = SetDlgItemTextW(hwnd, f.id, PCWSTR(value.as_ptr()));
                    value.zeroize();
                }
                Control::Choice(options, icons) => {
                    if form.ticket.is_some() || !icons.is_empty() {
                        let height = (24.0 * d::window_scale(d::value(hwnd))).round() as isize;
                        // Size the list rows and the collapsed selection independently.
                        for row in [0, usize::MAX] {
                            SendDlgItemMessageW(
                                hwnd,
                                f.id,
                                CB_SETITEMHEIGHT,
                                WPARAM(row),
                                LPARAM(height),
                            );
                        }
                    }
                    for name in options {
                        let val = d::wide(name);
                        SendDlgItemMessageW(
                            hwnd,
                            f.id,
                            CB_ADDSTRING,
                            WPARAM(0),
                            LPARAM(val.as_ptr() as isize),
                        );
                    }
                    SendDlgItemMessageW(
                        hwnd,
                        f.id,
                        CB_SETCURSEL,
                        WPARAM(form.number(f.id)),
                        LPARAM(0),
                    );
                }
                Control::Check => {
                    SendDlgItemMessageW(
                        hwnd,
                        f.id,
                        BM_SETCHECK,
                        WPARAM(form.number(f.id)),
                        LPARAM(0),
                    );
                }
                _ => {}
            }
        }
        if !fit_to_work_area(hwnd, form) {
            clear_native_edits(hwnd, l.0 as *mut Form);
            let _ = EndDialog(hwnd, -2);
            return 0;
        }
        if let Some(ticket) = &form.ticket {
            if ticket.init(hwnd, form).is_err() {
                clear_native_edits(hwnd, l.0 as *mut Form);
                let _ = EndDialog(hwnd, -3);
                return 0;
            }
        }
        if form.guard.is_some() {
            SetTimer(Some(hwnd), 1, 100, None);
        }
        if form.cancel_first && !form.cancel.is_empty() {
            SendMessageW(hwnd, DM_SETDEFID, Some(WPARAM(2)), None);
            if let Ok(cancel) = GetDlgItem(Some(hwnd), 2) {
                let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(Some(cancel));
                return 0;
            }
        }
        return 1;
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Form;
    if ptr.is_null() {
        return 0;
    }
    if let Some(ticket) = &(*ptr).ticket {
        if let Some(result) = ticket.message(hwnd, msg, w, l, &*ptr) {
            return result;
        }
    }
    match msg {
        WM_TIMER if (*ptr).blocked() => finish_dialog(hwnd, ptr, false),
        WM_CLOSE => finish_dialog(hwnd, ptr, false),
        WM_DRAWITEM if l.0 != 0 => {
            let draw = &*(l.0 as *const DRAWITEMSTRUCT);
            let Some(f) = (*ptr).fields.iter().find(|f| f.id == draw.CtlID as i32) else {
                return 0;
            };
            if let Control::Choice(labels, icons) = &f.kind {
                draw_choice(draw, labels, icons, (*ptr).ticket.as_ref());
                SetWindowLongPtrW(hwnd, WINDOW_LONG_PTR_INDEX(DWLP_MSGRESULT as i32), 1);
                return 1;
            }
            if let Control::Code(code) = &f.kind {
                let rc = draw.rcItem;
                let module =
                    (rc.right - rc.left).min(rc.bottom - rc.top) / (code.width() as i32 + 8);
                let origin_x = (rc.left + rc.right - code.width() as i32 * module) / 2;
                let origin_y = (rc.top + rc.bottom - code.width() as i32 * module) / 2;
                FillRect(draw.hDC, &rc, HBRUSH(GetStockObject(WHITE_BRUSH).0));
                if module < 1 {
                    let mut message = d::wide("窗口太小，无法完整显示二维码");
                    let mut rc = rc;
                    DrawTextW(
                        draw.hDC,
                        &mut message,
                        &mut rc,
                        DT_CENTER | DT_WORDBREAK | DT_NOPREFIX,
                    );
                    SetWindowLongPtrW(hwnd, WINDOW_LONG_PTR_INDEX(DWLP_MSGRESULT as i32), 1);
                    return 1;
                }
                let black = HBRUSH(GetStockObject(BLACK_BRUSH).0);
                for y in 0..code.width() {
                    for x in 0..code.width() {
                        if code[(x, y)] == qrcode::Color::Dark {
                            let left = origin_x + x as i32 * module;
                            let top = origin_y + y as i32 * module;
                            FillRect(
                                draw.hDC,
                                &RECT {
                                    left,
                                    top,
                                    right: left + module,
                                    bottom: top + module,
                                },
                                black,
                            );
                        }
                    }
                }
                SetWindowLongPtrW(hwnd, WINDOW_LONG_PTR_INDEX(DWLP_MSGRESULT as i32), 1);
                return 1;
            }
            0
        }
        WM_COMMAND if w.0 & 0xffff == 1 => {
            if (*ptr).blocked() {
                return finish_dialog(hwnd, ptr, false);
            }
            for index in 0..(*ptr).fields.len() {
                let f = &(&(*ptr).fields)[index];
                let value = match f.kind {
                    Control::Text {
                        readonly: false,
                        lines,
                        ..
                    } => {
                        let Ok(child) = GetDlgItem(Some(hwnd), f.id) else {
                            return 0;
                        };
                        let len = GetWindowTextLengthW(child).max(0) as usize;
                        let mut temp = Zeroizing::new(vec![0u16; len + 1]);
                        let n = GetWindowTextW(child, &mut temp) as usize;
                        let mut value = String::from_utf16_lossy(&temp[..n]);
                        if lines > 1 {
                            let original = Zeroizing::new(edit_newlines(&f.value));
                            if value == *original {
                                value.zeroize();
                                continue;
                            }
                            if !f.value.contains("\r\n") && f.value.contains('\n') {
                                let normalized = value.replace("\r\n", "\n");
                                value.zeroize();
                                value = normalized;
                            }
                        }
                        value
                    }
                    Control::Choice(..) => {
                        SendDlgItemMessageW(hwnd, f.id, CB_GETCURSEL, WPARAM(0), LPARAM(0))
                            .0
                            .max(0)
                            .to_string()
                    }
                    Control::Check => {
                        SendDlgItemMessageW(hwnd, f.id, BM_GETCHECK, WPARAM(0), LPARAM(0))
                            .0
                            .to_string()
                    }
                    _ => continue,
                };
                (&mut (*ptr).fields)[index].value = Zeroizing::new(value);
            }
            finish_dialog(hwnd, ptr, true)
        }
        WM_COMMAND if w.0 & 0xffff == 2 => finish_dialog(hwnd, ptr, false),
        WM_NCDESTROY => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            0
        }
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::{
        Graphics::Gdi::{CreateBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetPixel},
        UI::Controls::{EM_GETLINECOUNT, EM_GETPASSWORDCHAR},
    };

    struct Hidden(HWND);
    impl Drop for Hidden {
        fn drop(&mut self) {
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }
    unsafe fn create_hidden(form: &mut Form) -> Hidden {
        let template = form.template();
        let hwnd = CreateDialogIndirectParamW(
            None,
            template.as_ptr().cast(),
            None,
            Some(dialog_proc),
            LPARAM(form as *mut Form as isize),
        )
        .unwrap();
        assert!(!IsWindowVisible(hwnd).as_bool());
        Hidden(hwnd)
    }

    #[test]
    fn isolated_dialog_native_controls_and_unicode() {
        unsafe {
            let mut form = Form::new("表单测试", "保存");
            form.note("合成说明", 1);
            let pass = form.password("密码");
            let input = form.input("输入", "原值");
            let hidden = create_hidden(&mut form);
            let hwnd = hidden.0;
            assert_eq!(
                SendMessageW(hwnd, DM_GETDEFID, None, None).0 as u32 & 0xffff,
                1
            );
            let password = GetDlgItem(Some(hwnd), pass).unwrap();
            assert_ne!(
                GetWindowLongPtrW(password, GWL_STYLE) & ES_PASSWORD as isize,
                0
            );
            assert_ne!(
                SendDlgItemMessageW(hwnd, pass, EM_GETPASSWORDCHAR, WPARAM(0), LPARAM(0)).0,
                0
            );
            let _ = SetDlgItemTextW(hwnd, pass, PCWSTR(d::wide("🐱密码").as_ptr()));
            let _ = SetDlgItemTextW(hwnd, input, PCWSTR(d::wide("已修改").as_ptr()));
            SendMessageW(hwnd, WM_COMMAND, Some(WPARAM(1)), None);
            assert_eq!(form.value(pass), "🐱密码");
            assert_eq!(form.value(input), "已修改");
            assert_eq!(GetWindowTextLengthW(password), 0);
            drop(hidden);

            // Keep each native form small enough for a low-resolution test desktop.
            let mut form = Form::new("多行与选项", "保存");
            let text = form.text("正文", "第一行😀\n第二行", 4, false);
            let readonly = form.text("说明", "只读", 2, true);
            let choice = form.choice("选择", &["一", "二"], 1);
            let check = form.check("检查", true);
            let hidden = create_hidden(&mut form);
            let hwnd = hidden.0;
            assert_eq!(
                SendMessageW(hwnd, DM_GETDEFID, None, None).0 as u32 & 0xffff,
                1
            );
            let edit = GetDlgItem(Some(hwnd), text).unwrap();
            assert_eq!(SendMessageW(edit, EM_GETLINECOUNT, None, None).0, 2);
            assert_ne!(
                GetWindowLongPtrW(GetDlgItem(Some(hwnd), readonly).unwrap(), GWL_STYLE)
                    & ES_READONLY as isize,
                0
            );
            assert_eq!(
                SendDlgItemMessageW(hwnd, choice, CB_GETCURSEL, WPARAM(0), LPARAM(0)).0,
                1
            );
            assert_eq!(
                SendDlgItemMessageW(hwnd, check, BM_GETCHECK, WPARAM(0), LPARAM(0)).0,
                1
            );
            SendMessageW(hwnd, WM_COMMAND, Some(WPARAM(1)), None);
            assert_eq!(form.value(text), "第一行😀\n第二行");
            assert_eq!(form.value(readonly), "只读");
            assert_eq!(form.value(choice), "1");
            assert_eq!(form.value(check), "1");
            assert_eq!(GetWindowTextLengthW(edit), 0);
        }
    }

    #[test]
    fn isolated_dialog_icon_choice_preserves_text_selection_and_cached_pixels() {
        use windows::Win32::UI::Controls::{ODS_COMBOBOXEDIT, ODS_FLAGS, ODS_SELECTED};
        let dir = std::env::temp_dir().join(format!("gu-icon-choice-{}", core::id()));
        let pixels = icons::Pixels {
            size: 32,
            rgba: [17, 106, 205, 255].repeat(32 * 32),
        };
        icons::save(&dir, "fixture", &pixels).unwrap();
        let icon = icons::AppIcon::for_choice(None, &dir, "fixture").unwrap();
        std::fs::remove_file(icons::cached_path(&dir, "fixture").unwrap()).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        unsafe {
            let mut form = Form::new("适用软件", "确认");
            let id = form.icon_choice(
                "范围",
                vec![
                    ("所有软件".into(), None),
                    ("fixture.exe".into(), Some(icon)),
                ],
            );
            let hidden = create_hidden(&mut form);
            let combo = GetDlgItem(Some(hidden.0), id).unwrap();
            let style = GetWindowLongPtrW(combo, GWL_STYLE);
            assert_ne!(style & CBS_HASSTRINGS as isize, 0);
            assert_ne!(style & CBS_OWNERDRAWFIXED as isize, 0);
            assert_eq!(
                SendMessageW(combo, CB_SETCURSEL, Some(WPARAM(1)), None).0,
                1
            );
            let mut text = [0u16; 32];
            let n = SendMessageW(
                combo,
                CB_GETLBTEXT,
                Some(WPARAM(1)),
                Some(LPARAM(text.as_mut_ptr() as isize)),
            )
            .0;
            assert_eq!(String::from_utf16_lossy(&text[..n as usize]), "fixture.exe");
            let dc = CreateCompatibleDC(None);
            let bmp = CreateBitmap(240, 64, 1, 32, None);
            let old = SelectObject(dc, HGDIOBJ(bmp.0));
            for (height, state) in [
                (24, ODS_SELECTED),
                (48, ODS_COMBOBOXEDIT),
                (30, ODS_FLAGS(0)),
            ] {
                let draw = DRAWITEMSTRUCT {
                    CtlID: id as u32,
                    itemID: 1,
                    itemState: state,
                    hwndItem: combo,
                    hDC: dc,
                    rcItem: RECT {
                        left: 0,
                        top: 0,
                        right: 240,
                        bottom: height,
                    },
                    ..Default::default()
                };
                assert_eq!(
                    SendMessageW(
                        hidden.0,
                        WM_DRAWITEM,
                        Some(WPARAM(id as usize)),
                        Some(LPARAM(&draw as *const _ as isize))
                    )
                    .0,
                    1
                );
                assert_eq!(GetPixel(dc, height / 2, height / 2).0, 0xcd6a11);
            }
            let _ = SelectObject(dc, old);
            let _ = DeleteObject(HGDIOBJ(bmp.0));
            let _ = DeleteDC(dc);
            SendMessageW(hidden.0, WM_COMMAND, Some(WPARAM(1)), None);
            assert_eq!(form.number(id), 1);
        }
    }

    #[test]
    fn isolated_dialog_cancel_default_and_live_lock() {
        unsafe {
            let mut form = Form::new("取消测试", "保存");
            form.cancel_first();
            let secret = form.password("密码");
            let input = form.input("输入", "原值");
            let hidden = create_hidden(&mut form);
            assert_eq!(
                SendMessageW(hidden.0, DM_GETDEFID, None, None).0 as u32 & 0xffff,
                2
            );
            let _ = SetDlgItemTextW(hidden.0, secret, PCWSTR(d::wide("合成密码").as_ptr()));
            let _ = SetDlgItemTextW(hidden.0, input, PCWSTR(d::wide("不要保存").as_ptr()));
            SendMessageW(hidden.0, WM_COMMAND, Some(WPARAM(2)), None);
            assert!(form.value(secret).is_empty());
            assert_eq!(form.value(input), "原值");
            assert_eq!(
                GetWindowTextLengthW(GetDlgItem(Some(hidden.0), secret).unwrap_or_default()),
                0
            );
            drop(hidden);

            let (wake, _) = mpsc::sync_channel(1);
            let (clip, _) = mpsc::sync_channel(1);
            let (ui, _) = mpsc::channel();
            let signals = Signals::new(wake, clip, ui, "Ctrl+Alt+F10", "");
            let mut form = Form::new("锁定测试", "保存");
            form.guard = Some(signals.clone());
            let readonly = form.text("记录", "仅测试数据", 3, true);
            let secret = form.password("密码");
            let hidden = create_hidden(&mut form);
            let _ = SetDlgItemTextW(hidden.0, secret, PCWSTR(d::wide("临时输入").as_ptr()));
            signals.vault_locked.store(true, Relaxed);
            SendMessageW(hidden.0, WM_TIMER, Some(WPARAM(1)), None);
            assert!(form.blocked());
            assert!(form.value(readonly).is_empty());
            assert!(form.value(secret).is_empty());
            assert_eq!(
                GetWindowTextLengthW(GetDlgItem(Some(hidden.0), readonly).unwrap_or_default()),
                0
            );
        }
    }

    #[test]
    fn isolated_dialog_qr_gdi_pixels_and_layout() {
        unsafe {
            let mut form = Form::new("二维码测试", "关闭");
            let code = qrcode::QrCode::new("合成数据 QR 123").unwrap();
            form.qr(code.clone());
            let hidden = create_hidden(&mut form);
            let size = 232;
            let dc = CreateCompatibleDC(None);
            let bitmap = CreateBitmap(size, size, 1, 32, None);
            assert!(!dc.is_invalid() && !bitmap.is_invalid());
            let old = SelectObject(dc, HGDIOBJ(bitmap.0));
            let draw = DRAWITEMSTRUCT {
                CtlID: FIRST as u32,
                hDC: dc,
                rcItem: RECT {
                    left: 0,
                    top: 0,
                    right: size,
                    bottom: size,
                },
                ..Default::default()
            };
            assert_eq!(
                SendMessageW(
                    hidden.0,
                    WM_DRAWITEM,
                    Some(WPARAM(FIRST as usize)),
                    Some(LPARAM(&draw as *const _ as isize))
                )
                .0,
                1
            );
            let module = size / (code.width() as i32 + 8);
            let origin = (size - code.width() as i32 * module) / 2;
            assert!(origin >= 4 * module);
            for y in 0..code.width() {
                for x in 0..code.width() {
                    let expected = if code[(x, y)] == qrcode::Color::Dark {
                        0
                    } else {
                        0xffffff
                    };
                    assert_eq!(
                        GetPixel(
                            dc,
                            origin + x as i32 * module + module / 2,
                            origin + y as i32 * module + module / 2
                        )
                        .0,
                        expected
                    );
                }
            }
            assert_eq!(GetPixel(dc, origin - 1, origin - 1).0, 0xffffff);
            let _ = SelectObject(dc, old);
            let _ = DeleteObject(HGDIOBJ(bitmap.0));
            let _ = DeleteDC(dc);
        }

        let mut form = Form::new("窄工作区", "关闭");
        form.note("测试说明", 1);
        form.text("正文", "", 16, false);
        for (bx, by) in [(7, 16), (14, 32)] {
            let (width, height) = work_bounds(
                RECT {
                    left: 0,
                    top: 0,
                    right: 700,
                    bottom: 600,
                },
                24,
                60,
                bx,
                by,
            );
            let (items, total) = form.layout(width, height, by, |_, h, _| h);
            assert!(total <= height);
            assert!(items
                .iter()
                .all(|i| i.x + i.cx <= width && i.y + i.cy <= total));
            assert_eq!(items.iter().filter(|i| i.id == 1 || i.id == 2).count(), 2);
        }
    }
}
