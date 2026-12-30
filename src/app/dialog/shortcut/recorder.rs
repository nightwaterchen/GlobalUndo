//! One draft for the entire shortcut dialog. Only the selected row takes input.
use super::*;
use crate::app::preferences::{keys_for, replace_keys};
use global_undo::{
    platform::signals::{Hotkey, RECORDED_CHORD},
    settings::{DEFAULT_HOTKEY, DEFAULT_UNDO_HOTKEY},
};
use std::cell::{Cell, RefCell};
use windows::Win32::UI::{
    Controls::{EM_SETCUEBANNER, EM_SETLIMITTEXT},
    Input::KeyboardAndMouse::{GetKeyState, SetFocus},
};

const ACTION: i32 = FIRST;
const SCOPE: i32 = FIRST + 1;
const MANUAL: i32 = FIRST + 2;
const LIST: i32 = FIRST + 3;
pub(in crate::app::dialog) const SUMMARY: i32 = FIRST + 4;
pub(in crate::app::dialog) const HELP: i32 = FIRST + 5;
const PICK: u32 = WM_APP + 11;

pub(super) struct Recorder {
    pub draft: RefCell<Settings>,
    actions: Vec<String>,
    processes: Vec<String>,
    armed: Cell<Option<usize>>,
    pub error: Cell<bool>,
    retry_error: RefCell<Option<String>>,
    inactive: OnceCell<Vec<(String, String)>>,
    row_count: Cell<usize>,
}

impl Recorder {
    pub fn new(settings: &Settings, actions: &[(String, String)], processes: Vec<String>) -> Self {
        Self {
            draft: RefCell::new(settings.clone()),
            actions: actions.iter().map(|a| a.0.clone()).collect(),
            processes,
            armed: Cell::new(None),
            error: Cell::new(false),
            retry_error: RefCell::new(None),
            inactive: OnceCell::new(),
            row_count: Cell::new(0),
        }
    }

    pub fn retry(&self, message: String) {
        self.retry_error.replace(Some(message));
    }

    unsafe fn selection(&self, hwnd: HWND) -> Result<(&str, String), &'static str> {
        let current =
            |id| SendDlgItemMessageW(hwnd, id, CB_GETCURSEL, WPARAM(0), LPARAM(0)).0 as usize;
        let action = self.actions.get(current(ACTION)).ok_or("请选择操作。")?;
        let process = match current(SCOPE) {
            0 => String::new(),
            1 => {
                let mut buf = [0u16; 261];
                let len = GetDlgItemTextW(hwnd, MANUAL, &mut buf);
                let name = global_undo::core::process_key(
                    String::from_utf16_lossy(&buf[..len as usize]).trim(),
                );
                if name.is_empty() || name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
                {
                    return Err("请输入进程名，例如 notepad.exe。");
                }
                name
            }
            n => self.processes.get(n - 2).ok_or("请选择软件。")?.clone(),
        };
        Ok((action, process))
    }

    unsafe fn help(&self, hwnd: HWND, text: &str, error: bool) {
        self.error.set(error);
        let _ = SetDlgItemTextW(hwnd, HELP, PCWSTR(d::wide(text).as_ptr()));
    }

    unsafe fn arm(&self, hwnd: HWND, form: &Form, index: Option<usize>) {
        self.armed.set(index);
        if let Some(signals) = &form.guard {
            signals.record_into(if index.is_some() { d::value(hwnd) } else { 0 });
        }
        if let Ok(list) = GetDlgItem(Some(hwnd), LIST) {
            let _ = InvalidateRect(Some(list), None, false);
        }
    }

    pub unsafe fn init(&self, hwnd: HWND, form: &Form, demo: bool) -> Result<(), String> {
        // Snapshot only saved keys. Newly recorded rows aren't registered until Save.
        if let Some(signals) = form.guard.as_ref().filter(|_| !demo) {
            self.inactive.get_or_init(|| {
                let s = self.draft.borrow();
                let mut inactive = Vec::new();
                for action in &self.actions {
                    for key in keys_for(&s, action, "") {
                        if !signals.shortcut_active(action, key) {
                            inactive.push((action.clone(), key.to_owned()));
                        }
                    }
                }
                inactive
            });
        }
        let list = GetDlgItem(Some(hwnd), LIST).map_err(|e| e.to_string())?;
        let mut rc = RECT::default();
        GetClientRect(list, &mut rc).map_err(|e| e.to_string())?;
        let rows = if rc.bottom as f32 / d::window_scale(d::value(hwnd)) >= 80.0 {
            3
        } else {
            2
        };
        SendMessageW(
            list,
            LB_SETITEMHEIGHT,
            None,
            Some(LPARAM((rc.bottom / rows).max(1) as isize)),
        );
        if !SetWindowSubclass(list, Some(list_proc), 1, 0).as_bool() {
            return Err("无法初始化按键录入".into());
        }
        SendDlgItemMessageW(hwnd, MANUAL, EM_SETLIMITTEXT, WPARAM(260), LPARAM(0));
        SendDlgItemMessageW(
            hwnd,
            MANUAL,
            EM_SETCUEBANNER,
            WPARAM(1),
            LPARAM(d::wide("输入进程名，例如 notepad.exe").as_ptr() as isize),
        );
        self.refresh(hwnd, form, 0);
        if let Some(error) = self.retry_error.take() {
            self.help(hwnd, &error, true);
        }
        Ok(())
    }

    unsafe fn refresh(&self, hwnd: HWND, form: &Form, row: usize) {
        self.arm(hwnd, form, None);
        let manual = SendDlgItemMessageW(hwnd, SCOPE, CB_GETCURSEL, WPARAM(0), LPARAM(0)).0 == 1;
        for (id, show) in [(MANUAL, manual), (SUMMARY, !manual)] {
            if let Ok(h) = GetDlgItem(Some(hwnd), id) {
                let _ = ShowWindow(h, if show { SW_SHOWNA } else { SW_HIDE });
            }
        }
        let send = |m, w, l| SendDlgItemMessageW(hwnd, LIST, m, WPARAM(w), LPARAM(l));
        send(LB_RESETCONTENT, 0, 0);
        self.row_count.set(0);
        let Ok((action, process)) = self.selection(hwnd) else {
            self.help(hwnd, "填好进程名后，就能为这个软件录入快捷键。", false);
            return;
        };
        let s = self.draft.borrow();
        let keys = keys_for(&s, action, &process);
        let global = keys_for(&s, action, "");
        let summary = if process.is_empty() {
            let count = s
                .extra_shortcuts
                .get(action)
                .into_iter()
                .flatten()
                .filter(|b| !b.process.is_empty())
                .count();
            if count == 0 {
                "全局键在所有软件中生效。".into()
            } else {
                format!("全局键在所有软件中生效，另有 {count} 组专属键。")
            }
        } else if global.is_empty() {
            "专属键只在所选软件中生效。".into()
        } else if global.len() > 2 {
            format!("同时生效的全局键    {} 等 {} 组", global[0], global.len())
        } else {
            format!("同时生效的全局键    {}", global.join("、"))
        };
        let _ = SetDlgItemTextW(hwnd, SUMMARY, PCWSTR(d::wide(&summary).as_ptr()));
        self.row_count.set(keys.len());
        for &key in &keys {
            let inactive = process.is_empty()
                && self
                    .inactive
                    .get()
                    .is_some_and(|v| v.iter().any(|(a, k)| a == action && k == key));
            let label = if inactive {
                format!("{key}（未生效）")
            } else {
                key.to_owned()
            };
            send(LB_ADDSTRING, 0, d::wide(&label).as_ptr() as isize);
        }
        send(LB_ADDSTRING, 0, d::wide("＋ 添加快捷键").as_ptr() as isize);
        send(LB_SETCURSEL, row.min(keys.len()), 0);
        let empty_default = match (process.is_empty() && keys.is_empty(), action) {
            (true, "summon") => Some(DEFAULT_HOTKEY),
            (true, "undo") => Some(DEFAULT_UNDO_HOTKEY),
            _ => None,
        };
        if let Some(key) = empty_default {
            self.help(hwnd, &format!("留空保存将恢复默认键 {key}。"), false);
        } else {
            self.help(hwnd, "点击已有按键重录，或添加一组新快捷键。", false);
        }
    }

    fn change(
        &self,
        action: &str,
        process: &str,
        index: usize,
        chord: Option<Hotkey>,
    ) -> Result<(), String> {
        let mut s = self.draft.borrow_mut();
        let mut keys: Vec<String> = keys_for(&s, action, process)
            .into_iter()
            .map(str::to_owned)
            .collect();
        match chord {
            Some(chord) => {
                let label = chord.recorded()?;
                if index == keys.len() {
                    keys.push(label)
                } else if let Some(old) = keys.get_mut(index) {
                    *old = label
                } else {
                    return Err("请重新选择要录入的按键。".into());
                }
            }
            None if index < keys.len() => {
                keys.remove(index);
            }
            None => return Ok(()),
        }
        let mut candidate = s.clone();
        replace_keys(&mut candidate, action, process, &keys.join("\n"));
        if chord.is_some() {
            Signals::validate_shortcuts(&candidate)?;
        }
        *s = candidate;
        Ok(())
    }

    unsafe fn draw(&self, draw: &DRAWITEMSTRUCT, pal: &Palette) {
        let index = draw.itemID as usize;
        let add = index == self.row_count.get();
        let recording = self.armed.get() == Some(index);
        let dc = draw.hDC;
        let saved = SaveDC(dc);
        let mut rc = draw.rcItem;
        let h = rc.bottom - rc.top;
        rc.bottom -= 2;
        let (bg, ink) = if recording {
            (pal.accent, Palette::LIGHT.ink)
        } else if add {
            (pal.paper, pal.secondary)
        } else {
            (pal.paper_hover, pal.ink)
        };
        fill(dc, &rc, bg);
        rc.left += h / 4;
        rc.right -= h / 4;
        let label = if recording {
            "请按下组合键…".to_owned()
        } else {
            let n = SendMessageW(draw.hwndItem, LB_GETTEXTLEN, Some(WPARAM(index)), None).0;
            if n < 0 {
                let _ = RestoreDC(dc, saved);
                return;
            }
            let mut text = vec![0u16; n as usize + 1];
            SendMessageW(
                draw.hwndItem,
                LB_GETTEXT,
                Some(WPARAM(index)),
                Some(LPARAM(text.as_mut_ptr() as isize)),
            );
            String::from_utf16_lossy(&text[..n as usize])
        };
        SetBkMode(dc, TRANSPARENT);
        let style = DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS;
        if !add || recording {
            let hint = if recording { "Esc 取消" } else { "移除" };
            SetTextColor(
                dc,
                COLORREF(if recording { ink } else { pal.secondary }.to_colorref()),
            );
            DrawTextW(
                dc,
                &mut hint.encode_utf16().collect::<Vec<_>>(),
                &mut rc,
                style | DT_RIGHT,
            );
            rc.right -= if recording { h * 2 } else { h * 3 / 2 };
        }
        SetTextColor(dc, COLORREF(ink.to_colorref()));
        DrawTextW(
            dc,
            &mut label.encode_utf16().collect::<Vec<_>>(),
            &mut rc,
            style,
        );
        if !recording && draw.itemState.0 & (ODS_FOCUS.0 | ODS_NOFOCUSRECT.0) == ODS_FOCUS.0 {
            let _ = DrawFocusRect(dc, &draw.rcItem);
        }
        let _ = RestoreDC(dc, saved);
    }

    pub unsafe fn message(
        &self,
        hwnd: HWND,
        msg: u32,
        w: WPARAM,
        l: LPARAM,
        form: &Form,
        pal: &Palette,
    ) -> Option<isize> {
        let id = (w.0 & 0xffff) as i32;
        let notify = (w.0 >> 16) as u32;
        match msg {
            WM_COMMAND
                if (matches!(id, ACTION | SCOPE) && notify == CBN_SELCHANGE)
                    || (id == MANUAL && notify == EN_CHANGE && IsWindowVisible(hwnd).as_bool()) =>
            {
                self.refresh(hwnd, form, 0);
            }
            WM_COMMAND if id == SCOPE && notify == CBN_CLOSEUP => {
                if let Ok(input) = GetDlgItem(Some(hwnd), MANUAL) {
                    if IsWindowVisible(input).as_bool() {
                        let _ = SetFocus(Some(input));
                    }
                }
            }
            WM_COMMAND if id == LIST && notify == LBN_KILLFOCUS => {
                if let Some(row) = self.armed.get() {
                    self.refresh(hwnd, form, row);
                }
            }
            WM_ACTIVATE if id == 0 => {
                if let Some(row) = self.armed.get() {
                    self.refresh(hwnd, form, row);
                }
                return None;
            }
            WM_DESTROY => {
                self.arm(hwnd, form, None);
                return None;
            }
            WM_DRAWITEM if id == LIST && l.0 != 0 => {
                self.draw(&*(l.0 as *const DRAWITEMSTRUCT), pal);
                SetWindowLongPtrW(hwnd, WINDOW_LONG_PTR_INDEX(DWLP_MSGRESULT as i32), 1);
            }
            PICK if !form.blocked() => {
                let index = w.0;
                let Ok((action, process)) = self.selection(hwnd) else {
                    return Some(1);
                };
                if l.0 != 0 && (index < self.row_count.get() || self.armed.get() == Some(index)) {
                    if self.armed.get() != Some(index) {
                        if let Err(e) = self.change(action, &process, index, None) {
                            self.help(hwnd, &e, true);
                            return Some(1);
                        }
                    }
                    self.refresh(hwnd, form, index);
                } else {
                    self.arm(hwnd, form, Some(index));
                    self.help(hwnd, "按组合键或功能键，例如 Ctrl+Q 或 F8。", false);
                }
            }
            RECORDED_CHORD if !form.blocked() => {
                let Some(index) = self.armed.get() else {
                    return Some(1);
                };
                let Ok((action, process)) = self.selection(hwnd) else {
                    return Some(1);
                };
                let key = Hotkey {
                    key: w.0 as u32,
                    mods: l.0 as u32,
                };
                if key.key != 0x1b || key.mods != 0 {
                    if let Err(e) = self.change(action, &process, index, Some(key)) {
                        self.help(hwnd, &e, true);
                        return Some(1);
                    }
                }
                self.refresh(hwnd, form, index);
            }
            WM_COMMAND if id == 1 => {
                if let Err(e) = self.selection(hwnd) {
                    self.help(hwnd, e, true);
                    return Some(1);
                }
                return None;
            }
            WM_COMMAND if id == 2 && self.armed.get().is_some() && l.0 == 0 => {
                self.refresh(hwnd, form, self.armed.get().unwrap());
            }
            _ => return None,
        }
        Some(1)
    }
}

unsafe extern "system" fn list_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    if msg == WM_LBUTTONDOWN {
        let hit = SendMessageW(hwnd, LB_ITEMFROMPOINT, None, Some(l)).0;
        let index = hit as usize & 0xffff;
        let count = SendMessageW(hwnd, LB_GETCOUNT, None, None).0;
        if hit >> 16 == 0 && (index as isize) < count {
            let mut rc = RECT::default();
            SendMessageW(
                hwnd,
                LB_GETITEMRECT,
                Some(WPARAM(index)),
                Some(LPARAM(&mut rc as *mut RECT as isize)),
            );
            let y = (l.0 >> 16) as i16 as i32;
            if y < rc.top || y >= rc.bottom {
                return LRESULT(0);
            }
            let right = (l.0 as i16 as i32) >= rc.right - (rc.bottom - rc.top) * 2;
            let _ = SetFocus(Some(hwnd));
            SendMessageW(hwnd, LB_SETCURSEL, Some(WPARAM(index)), None);
            if let Ok(parent) = GetParent(hwnd) {
                SendMessageW(
                    parent,
                    PICK,
                    Some(WPARAM(index)),
                    Some(LPARAM(right as isize)),
                );
            }
        }
        return LRESULT(0);
    }
    if msg == WM_KEYDOWN
        && matches!(w.0, 0x20 | 0x2e | 0x71)
        && l.0 & (1 << 30) == 0
        && GetKeyState(0x11) >= 0
    {
        let row = SendMessageW(hwnd, LB_GETCURSEL, None, None).0;
        if let Ok(parent) = GetParent(hwnd) {
            if row >= 0 {
                SendMessageW(
                    parent,
                    PICK,
                    Some(WPARAM(row as usize)),
                    Some(LPARAM((w.0 == 0x2e) as isize)),
                );
            }
        }
        return LRESULT(0);
    }
    DefSubclassProc(hwnd, msg, w, l)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_draft_keeps_other_actions_and_scopes_while_recording_or_removing() {
        let settings = Settings::default();
        let editor = Recorder::new(&settings, &[], Vec::new());
        let key = Hotkey::parse("Ctrl+Q");
        editor.change("summon", "msedge", 0, key).unwrap();
        editor.change("undo", "writer", 0, key).unwrap();
        editor
            .change("summon", "", 1, Hotkey::parse("Alt+F8"))
            .unwrap();
        editor
            .change("summon", "", 0, Hotkey::parse("Ctrl+;"))
            .unwrap();
        assert_eq!(
            keys_for(&editor.draft.borrow(), "summon", ""),
            ["Ctrl+;", "Alt+F8"]
        );
        assert!(editor
            .change("open_saved", "msedge", 0, key)
            .unwrap_err()
            .contains("打开收藏"));
        assert!(editor.change("undo", "", 0, key).is_err());
        assert!(editor
            .change("summon", "msedge", 1, Hotkey::parse("Ctrl+F12"))
            .is_err());
        assert_eq!(
            keys_for(&editor.draft.borrow(), "summon", "msedge"),
            ["Ctrl+Q"]
        );
        editor.change("summon", "msedge", 0, None).unwrap();
        editor.change("summon", "", 0, None).unwrap();
        let draft = editor.draft.borrow();
        assert!(keys_for(&draft, "summon", "msedge").is_empty());
        assert!(keys_for(&draft, "open_saved", "msedge").is_empty());
        assert_eq!(keys_for(&draft, "summon", ""), ["Alt+F8"]);
        assert_eq!(keys_for(&draft, "undo", "writer"), ["Ctrl+Q"]);
        assert_eq!(keys_for(&draft, "undo", ""), [DEFAULT_UNDO_HOTKEY]);
        assert_eq!(keys_for(&settings, "summon", ""), [DEFAULT_HOTKEY]);
    }
}
