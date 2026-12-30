//! The shortcut editor uses the same ticket background as the context menu.
//! Keep Win32 in charge of the actual controls, IME and dialog navigation.
use super::*;
mod recorder;
use global_undo::settings::Settings;
use recorder::Recorder;
pub(super) use recorder::{HELP, SUMMARY};
use std::cell::OnceCell;
use theme::{Color, Palette};
use windows::Win32::{
    Foundation::{COLORREF, LRESULT, POINT},
    Graphics::Gdi::*,
    UI::{
        Controls::{
            GetComboBoxInfo, SetWindowTheme, COMBOBOXINFO, ODS_FOCUS, ODS_NOFOCUSRECT, ODS_SELECTED,
        },
        Shell::{DefSubclassProc, SetWindowSubclass},
    },
};

pub(super) const WIDTH: u16 = 198;

#[derive(Clone, Copy)]
pub(in crate::app) struct ShortcutPanel {
    dark: bool,
    demo: bool,
    pub(super) anchor: Option<(RECT, f32, f32)>,
}

impl ShortcutPanel {
    pub(in crate::app) fn new(app: &App) -> Self {
        let items = &app.menu_state.items;
        let anchor = app
            .menu_rect
            .zip(items.iter().position(|row| row.key == "keys"))
            .map(|(parent, i)| (parent, menu_row_y_at(items, i), app.menu_scale.max(1.0)));
        Self {
            dark: app.state.dark,
            demo: app.demo,
            anchor,
        }
    }

    pub(in crate::app) fn form(
        self,
        settings: &Settings,
        actions: &[(String, String)],
        scopes: Vec<(String, Option<icons::AppIcon>)>,
        processes: Vec<String>,
    ) -> Form {
        let mut form = Form::new("设置快捷键", "保存");
        form.choice(
            "操作",
            &actions.iter().map(|a| a.1.as_str()).collect::<Vec<_>>(),
            0,
        );
        form.icon_choice("适用软件", scopes);
        form.input("", "");
        form.add("快捷键", Control::Recorder, "");
        form.ticket = Some(Ticket {
            panel: self,
            frame: OnceCell::new(),
            recorder: Box::new(Recorder::new(settings, actions, processes)),
        });
        form
    }
}

pub(super) struct Ticket {
    pub panel: ShortcutPanel,
    frame: OnceCell<Box<NativeCanvas>>,
    recorder: Box<Recorder>,
}

impl Form {
    pub(in crate::app) fn shortcut_error(&mut self, message: String) {
        let ticket = self.ticket.as_mut().unwrap();
        ticket.frame.take();
        ticket.recorder.retry(message);
    }

    pub(in crate::app) fn shortcut_draft(&self) -> Settings {
        self.ticket
            .as_ref()
            .unwrap()
            .recorder
            .draft
            .borrow()
            .clone()
    }
}

unsafe fn fill(dc: HDC, rect: &RECT, color: Color) {
    SetDCBrushColor(dc, COLORREF(color.to_colorref()));
    FillRect(dc, rect, HBRUSH(GetStockObject(DC_BRUSH).0));
}

// Windows draws the selection through WM_DRAWITEM but keeps a separate
// system-colored arrow. Paint just that part and the border after Windows.
unsafe extern "system" fn combo_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    _: usize,
    dark: usize,
) -> LRESULT {
    let result = DefSubclassProc(hwnd, msg, w, l);
    if !matches!(msg, WM_PAINT | WM_PRINTCLIENT) {
        return result;
    }
    let mut info = COMBOBOXINFO {
        cbSize: std::mem::size_of::<COMBOBOXINFO>() as u32,
        ..Default::default()
    };
    let mut rect = RECT::default();
    if GetComboBoxInfo(hwnd, &mut info).is_err() || GetClientRect(hwnd, &mut rect).is_err() {
        return result;
    }
    let dc = if w.0 == 0 {
        GetDC(Some(hwnd))
    } else {
        HDC(w.0 as _)
    };
    if dc.is_invalid() {
        return result;
    }
    let saved = SaveDC(dc);
    let pal = Palette::for_dark(dark != 0);
    let arrow = RECT {
        left: info.rcButton.left,
        ..rect
    };
    fill(dc, &arrow, pal.paper_hover);
    SetDCBrushColor(dc, COLORREF(pal.edge.to_colorref()));
    FrameRect(dc, &rect, HBRUSH(GetStockObject(DC_BRUSH).0));
    let x = (arrow.left + arrow.right) / 2;
    let y = rect.bottom / 2;
    let r = (rect.bottom / 7).max(3);
    SelectObject(dc, GetStockObject(NULL_PEN));
    SelectObject(dc, GetStockObject(DC_BRUSH));
    SetDCBrushColor(dc, COLORREF(pal.secondary.to_colorref()));
    let _ = Polygon(
        dc,
        &[
            POINT {
                x: x - r,
                y: y - r / 2,
            },
            POINT {
                x: x + r,
                y: y - r / 2,
            },
            POINT {
                x,
                y: y + r / 2 + 1,
            },
        ],
    );
    let _ = RestoreDC(dc, saved);
    if w.0 == 0 {
        let _ = ReleaseDC(Some(hwnd), dc);
    }
    result
}

impl Ticket {
    pub unsafe fn init(&self, hwnd: HWND, form: &Form) -> Result<(), String> {
        let mut rc = RECT::default();
        GetClientRect(hwnd, &mut rc).map_err(|e| e.to_string())?;
        let scale = d::window_scale(d::value(hwnd));
        let mut canvas = Box::new(NativeCanvas::new()?);
        canvas.render_menu(
            &MenuState {
                dark: self.panel.dark,
                menu_title: form.title.clone(),
                focused_index: -1,
                ..Default::default()
            },
            rc.right as u32,
            rc.bottom as u32,
            scale,
        )?;
        let _ = self.frame.set(canvas);
        let notch = (theme::MENU_NOTCH * scale).round() as i32;
        let region = layout::create_notched_rgn(rc.right, rc.bottom, notch);
        if !region.is_invalid() && SetWindowRgn(hwnd, Some(region), true) == 0 {
            let _ = DeleteObject(region.into());
        }
        for field in &form.fields {
            let Ok(control) = GetDlgItem(Some(hwnd), field.id) else {
                continue;
            };
            match field.kind {
                Control::Choice(..) => {
                    let _ =
                        SetWindowSubclass(control, Some(combo_proc), 1, self.panel.dark as usize);
                }
                Control::Text { .. } if self.panel.dark => {
                    let _ = SetWindowTheme(control, windows::core::w!("DarkMode_Explorer"), None);
                }
                _ => {}
            }
        }
        self.recorder.init(hwnd, form, self.panel.demo)?;
        SendMessageW(hwnd, DM_SETDEFID, Some(WPARAM(1)), None);
        Ok(())
    }

    pub unsafe fn choice_colors(&self, draw: &DRAWITEMSTRUCT) -> COLORREF {
        let pal = Palette::for_dark(self.panel.dark);
        let (bg, text) = if draw.itemState.0 & ODS_SELECTED.0 != 0 {
            (pal.accent, Palette::LIGHT.ink)
        } else {
            (pal.paper_hover, pal.ink)
        };
        fill(draw.hDC, &draw.rcItem, bg);
        COLORREF(text.to_colorref())
    }

    unsafe fn button(&self, draw: &DRAWITEMSTRUCT, label: &str) {
        let dc = draw.hDC;
        let saved = SaveDC(dc);
        let pal = Palette::for_dark(self.panel.dark);
        let pressed = draw.itemState.0 & ODS_SELECTED.0 != 0;
        let (bg, edge, text) = if draw.CtlID == 1 {
            (
                if pressed {
                    Palette::LIGHT.top_pressed
                } else {
                    pal.accent
                },
                Palette::LIGHT.top_edge,
                Palette::LIGHT.ink,
            )
        } else {
            (
                if pressed {
                    pal.paper_pressed
                } else {
                    pal.paper
                },
                pal.edge,
                pal.ink,
            )
        };
        let mut rc = draw.rcItem;
        fill(dc, &rc, pal.paper);
        let radius = (rc.bottom - rc.top) / 3;
        SelectObject(dc, GetStockObject(DC_BRUSH));
        SelectObject(dc, GetStockObject(DC_PEN));
        SetDCBrushColor(dc, COLORREF(bg.to_colorref()));
        SetDCPenColor(dc, COLORREF(edge.to_colorref()));
        let _ = RoundRect(dc, rc.left, rc.top, rc.right, rc.bottom, radius, radius);
        SetTextColor(dc, COLORREF(text.to_colorref()));
        SetBkMode(dc, TRANSPARENT);
        let mut text: Vec<_> = label.encode_utf16().collect();
        DrawTextW(
            dc,
            &mut text,
            &mut rc,
            DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
        if draw.itemState.0 & (ODS_FOCUS.0 | ODS_NOFOCUSRECT.0) == ODS_FOCUS.0 {
            let _ = InflateRect(&mut rc, -3, -3);
            let _ = DrawFocusRect(dc, &rc);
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
    ) -> Option<isize> {
        let pal = Palette::for_dark(self.panel.dark);
        if self.frame.get().is_some() {
            if let Some(v) = self.recorder.message(hwnd, msg, w, l, form, &pal) {
                return Some(v);
            }
        }
        match msg {
            WM_ERASEBKGND | WM_PRINTCLIENT => {
                let canvas = self.frame.get()?;
                let (width, height) = canvas.size();
                canvas.blit_to(HDC(w.0 as _), width as i32, height as i32);
                Some(1)
            }
            WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
                let dc = HDC(w.0 as _);
                let bg = if msg == WM_CTLCOLOREDIT {
                    pal.paper_hover
                } else {
                    pal.paper
                };
                let id = GetDlgCtrlID(HWND(l.0 as _));
                let ink = if id == HELP && self.recorder.error.get() {
                    pal.danger_ink
                } else if msg == WM_CTLCOLORSTATIC && id < label_id(FIRST) {
                    pal.secondary
                } else {
                    pal.ink
                };
                SetTextColor(dc, COLORREF(ink.to_colorref()));
                SetBkColor(dc, COLORREF(bg.to_colorref()));
                SetDCBrushColor(dc, COLORREF(bg.to_colorref()));
                Some(GetStockObject(DC_BRUSH).0 as isize)
            }
            WM_DRAWITEM if l.0 != 0 && matches!(w.0, 1 | 2) => {
                let draw = &*(l.0 as *const DRAWITEMSTRUCT);
                self.button(draw, if w.0 == 1 { &form.ok } else { &form.cancel });
                SetWindowLongPtrW(hwnd, WINDOW_LONG_PTR_INDEX(DWLP_MSGRESULT as i32), 1);
                Some(1)
            }
            WM_LBUTTONDOWN => {
                let canvas = self.frame.get()?;
                let scale = d::window_scale(d::value(hwnd));
                let x = l.0 as i16 as f32 / scale;
                let y = (l.0 >> 16) as i16 as f32 / scale;
                let state = MenuState {
                    focused_index: -1,
                    ..MenuState::default()
                };
                let (width, height) = canvas.size();
                if layout::hit_test_menu(&state, width as f32 / scale, height as f32 / scale, x, y)
                    == MenuHit::CloseButton
                {
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                } else if y < theme::MENU_HEADER_HEIGHT {
                    SendMessageW(
                        hwnd,
                        WM_NCLBUTTONDOWN,
                        Some(WPARAM(HTCAPTION as usize)),
                        None,
                    );
                }
                Some(1)
            }
            _ => None,
        }
    }
}
