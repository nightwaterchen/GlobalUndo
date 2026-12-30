//! Pure-Rust geometry, row metrics, notched window HRGN, and pointer hit-testing.
use super::*;
use windows::Win32::Graphics::Gdi::{
    CombineRgn, CreateEllipticRgn, CreateRectRgn, DeleteObject, HRGN, RGN_DIFF,
};

#[derive(Clone, Debug)]
pub(crate) struct StripChipLayout {
    pub rect: LogicalRect,
    pub hit: MainHit,
    pub label: String,
    pub selected: bool,
    pub app_index: Option<usize>,
}

#[derive(Clone, Debug)]
pub(crate) struct StripLayout {
    pub bar_rect: LogicalRect,
    pub left_btn: LogicalRect,
    pub right_btn: LogicalRect,
    pub viewport: LogicalRect,
    pub content_w: f32,
    pub chips: Vec<StripChipLayout>,
    pub add_btn: Option<LogicalRect>,
    pub cat_input: Option<LogicalRect>,
}

#[derive(Clone, Debug)]
pub(crate) struct VaultLayout {
    pub card_rect: LogicalRect,
    pub pass1_rect: LogicalRect,
    pub pass2_rect: Option<LogicalRect>,
    pub submit_rect: LogicalRect,
    pub cancel_rect: Option<LogicalRect>,
}

#[derive(Clone, Debug)]
pub(crate) struct MainLayout {
    pub top_bars_h: f32,
    pub status_rect: Option<LogicalRect>,
    pub pin_rect: Option<LogicalRect>,
    pub close_rect: Option<LogicalRect>,
    pub title_rect: LogicalRect,
    pub flip_rect: LogicalRect,
    pub tabs_rect: LogicalRect,
    pub tab_all_rect: LogicalRect,
    pub tab_saved_rect: LogicalRect,
    pub tab_clipboard_rect: LogicalRect,
    pub strip: Option<StripLayout>,
    pub top_edge_rect: LogicalRect,
    pub board_rect: LogicalRect,
    pub clamp_rect: LogicalRect,
    pub list_rect: LogicalRect,
    pub vault: Option<VaultLayout>,
    pub bottom_rect: LogicalRect,
    pub search_box_rect: LogicalRect,
    pub clear_search_rect: Option<LogicalRect>,
    pub paste_btn_rect: LogicalRect,
}

#[derive(Clone, Debug)]
pub(crate) struct TicketCardLayout {
    pub card_rect: LogicalRect,
    pub fav_rect: Option<LogicalRect>,
    pub expand_rect: LogicalRect,
}

#[derive(Clone, Debug)]
pub(crate) struct MenuConfirmLayout {
    pub summary_rect: LogicalRect,
    pub toggle_rect: Option<LogicalRect>,
    pub primary_btn_rect: LogicalRect,
    pub cancel_btn_rect: LogicalRect,
}

pub fn row_height(row: &RecordRow) -> f32 {
    if row.header {
        theme::GROUP_HEIGHT
    } else if row.expanded {
        if row.is_image {
            theme::EXPANDED_IMAGE_HEIGHT
        } else {
            theme::EXPANDED_HEIGHT
        }
    } else if row.is_image {
        theme::IMAGE_TICKET_HEIGHT
    } else {
        text_row_height(row.hero, row.preview_lines)
    }
}

pub fn text_row_height(hero: bool, lines: u8) -> f32 {
    let base = if hero {
        theme::HERO_HEIGHT
    } else {
        theme::TICKET_HEIGHT
    };
    let lines = if lines == 0 { 2 } else { lines.clamp(1, 6) };
    base + (lines as f32 - 2.) * 17.
}

pub fn show_second_row(state: &MainState) -> bool {
    !state.locked && state.vault_mode.is_empty() && state.top_tab != "clipboard"
}

pub fn list_viewport_rect(state: &MainState, logical_w: f32, logical_h: f32) -> LogicalRect {
    let top_bars = (if state.quick {
        0.0
    } else {
        theme::STATUS_BAR_HEIGHT
    }) + theme::TITLE_BAR_HEIGHT
        + theme::TOP_TAB_HEIGHT
        + (if show_second_row(state) {
            theme::SECOND_STRIP_HEIGHT
        } else {
            0.0
        })
        + theme::TOP_EDGE_HEIGHT;
    let board_y = top_bars + 3.0;
    let board_h = (logical_h - theme::BOTTOM_BAR_HEIGHT - board_y).max(0.0);
    let list_y = board_y + theme::BOARD_CLAMP_HEIGHT + 2.0;
    let list_h = (board_h - theme::BOARD_CLAMP_HEIGHT - 6.0).max(0.0);
    LogicalRect::new(
        theme::BOARD_PAD_X + 3.0,
        list_y,
        (logical_w - 2.0 * (theme::BOARD_PAD_X + 3.0)).max(0.0),
        list_h,
    )
}

fn digits_extra_width(count: i32) -> f32 {
    let n = count.max(0);
    if n >= 1000 {
        14.0
    } else if n >= 100 {
        8.0
    } else if n >= 10 {
        3.0
    } else {
        0.0
    }
}

pub(crate) fn estimate_chip_width(label: &str) -> f32 {
    let mut text_w = 0.0_f32;
    for ch in label.chars() {
        text_w += if (ch as u32) > 0x7f { 11.5 } else { 6.8 };
    }
    (text_w + 16.0).clamp(38.0, 148.0)
}

pub(crate) fn compute_strip_layout(state: &MainState, logical_w: f32, strip_y: f32) -> StripLayout {
    let bar_rect = LogicalRect::new(0.0, strip_y, logical_w.max(0.0), theme::SECOND_STRIP_HEIGHT);
    let left_btn = LogicalRect::new(4.0, strip_y + 2.0, 20.0, 24.0);
    let right_btn = LogicalRect::new((logical_w - 24.0).max(0.0), strip_y + 2.0, 20.0, 24.0);
    let viewport = LogicalRect::new(
        26.0,
        strip_y,
        (logical_w - 52.0).max(0.0),
        theme::SECOND_STRIP_HEIGHT,
    );

    let mut chips = Vec::new();
    let mut add_btn = None;
    let mut cat_input = None;

    let content_w: f32 = if state.top_tab == "saved" {
        let mut cursor = 0.0_f32;
        let all_w = 42.0;
        chips.push(StripChipLayout {
            rect: LogicalRect::new(
                viewport.x + cursor - state.strip_scroll_x,
                strip_y + 3.0,
                all_w,
                22.0,
            ),
            hit: MainHit::FavAllChip,
            label: "全部".to_string(),
            selected: state.fav_category.is_empty(),
            app_index: None,
        });
        cursor += all_w + 4.0;

        for cat in &state.fav_categories {
            let w = estimate_chip_width(&cat.name);
            chips.push(StripChipLayout {
                rect: LogicalRect::new(
                    viewport.x + cursor - state.strip_scroll_x,
                    strip_y + 3.0,
                    w,
                    22.0,
                ),
                hit: MainHit::FavCategoryChip(cat.name.clone()),
                label: cat.name.clone(),
                selected: state.fav_category == cat.name,
                app_index: None,
            });
            cursor += w + 4.0;
        }

        add_btn = Some(LogicalRect::new(
            viewport.x + cursor - state.strip_scroll_x,
            strip_y + 3.0,
            22.0,
            22.0,
        ));
        cursor += 22.0;

        if state.cat_edit_active {
            cursor += 4.0;
            cat_input = Some(LogicalRect::new(
                viewport.x + cursor - state.strip_scroll_x,
                strip_y + 3.0,
                92.0,
                22.0,
            ));
            cursor += 92.0;
        }
        cursor
    } else {
        let slot = theme::APP_ICON_SLOT;
        for (idx, app) in state.apps.iter().enumerate() {
            let local_x = idx as f32 * slot;
            chips.push(StripChipLayout {
                rect: LogicalRect::new(
                    viewport.x + local_x - state.strip_scroll_x,
                    strip_y + (theme::SECOND_STRIP_HEIGHT - slot) * 0.5,
                    slot,
                    slot,
                ),
                hit: MainHit::AppChip(idx),
                label: if !app.initial.is_empty() {
                    app.initial.clone()
                } else {
                    app.label
                        .chars()
                        .next()
                        .map(|c| c.to_string())
                        .unwrap_or_default()
                },
                selected: !state.app_filter.is_empty() && state.app_filter == app.key,
                app_index: Some(idx),
            });
        }
        state.apps.len() as f32 * slot
    };

    StripLayout {
        bar_rect,
        left_btn,
        right_btn,
        viewport,
        content_w,
        chips,
        add_btn,
        cat_input,
    }
}

pub(crate) fn compute_vault_layout(
    state: &MainState,
    list_rect: LogicalRect,
) -> Option<VaultLayout> {
    if state.locking || (!state.locked && state.vault_mode.is_empty()) {
        return None;
    }
    let is_setup = state.vault_mode == "setup";
    let show_cancel = !state.locked || !state.vault_mode.is_empty();
    let has_err = !state.vault_error.is_empty();

    let card_w = (list_rect.w - 20.0).clamp(160.0, 276.0);
    let card_x = list_rect.x + (list_rect.w - card_w) * 0.5;

    let header_h = 48.0;
    let inputs_h = if is_setup { 28.0 + 8.0 + 28.0 } else { 28.0 };
    let err_h = if has_err { 20.0 } else { 0.0 };
    let card_h = header_h + inputs_h + err_h + 12.0 + 28.0 + 14.0;
    let card_y = (list_rect.y + (list_rect.h - card_h) * 0.5).max(list_rect.y + 4.0);

    let inner_x = card_x + 14.0;
    let inner_w = (card_w - 28.0).max(60.0);
    let pass1_y = card_y + header_h;
    let pass1_rect = LogicalRect::new(inner_x, pass1_y, inner_w, 28.0);
    let pass2_rect = if is_setup {
        Some(LogicalRect::new(inner_x, pass1_y + 36.0, inner_w, 28.0))
    } else {
        None
    };

    let btn_y = pass1_y + inputs_h + err_h + 12.0;
    let (submit_rect, cancel_rect) = if show_cancel {
        let sub_w = ((inner_w - 6.0) * 0.56).max(48.0);
        let can_w = (inner_w - 6.0 - sub_w).max(40.0);
        (
            LogicalRect::new(inner_x, btn_y, sub_w, 28.0),
            Some(LogicalRect::new(inner_x + sub_w + 6.0, btn_y, can_w, 28.0)),
        )
    } else {
        (LogicalRect::new(inner_x, btn_y, inner_w, 28.0), None)
    };

    Some(VaultLayout {
        card_rect: LogicalRect::new(card_x, card_y, card_w, card_h),
        pass1_rect,
        pass2_rect,
        submit_rect,
        cancel_rect,
    })
}

pub(crate) fn compute_main_layout(state: &MainState, logical_w: f32, logical_h: f32) -> MainLayout {
    let mut y = 0.0_f32;
    let (status_rect, pin_rect, close_rect) = if state.quick {
        (None, None, None)
    } else {
        let sr = LogicalRect::new(0.0, 0.0, logical_w, theme::STATUS_BAR_HEIGHT);
        let pin = LogicalRect::new(logical_w - 58.0, 3.0, 24.0, 20.0);
        let close = LogicalRect::new(logical_w - 32.0, 3.0, 24.0, 20.0);
        y += theme::STATUS_BAR_HEIGHT;
        (Some(sr), Some(pin), Some(close))
    };

    let title_rect = LogicalRect::new(0.0, y, logical_w, theme::TITLE_BAR_HEIGHT);
    let flip_rect = LogicalRect::new(logical_w - 66.0, y + 6.0, 56.0, 26.0);
    y += theme::TITLE_BAR_HEIGHT;

    let tabs_rect = LogicalRect::new(0.0, y, logical_w, theme::TOP_TAB_HEIGHT);
    let tab_all_w = 44.0;
    let tab_saved_w = (60.0 + digits_extra_width(state.saved_count)).min(68.0);
    let tab_clip_w = 66.0 + digits_extra_width(state.clipboard_count);
    let tab_all_rect = LogicalRect::new(theme::GUTTER, y, tab_all_w, theme::TOP_TAB_HEIGHT);
    let tab_saved_x = theme::GUTTER + tab_all_w + 4.0; // 58.0
    let tab_saved_rect = LogicalRect::new(tab_saved_x, y, tab_saved_w, theme::TOP_TAB_HEIGHT);
    let tab_clip_x = tab_saved_x + tab_saved_w + 4.0; // 122.0..130.0
    let tab_clipboard_rect = LogicalRect::new(tab_clip_x, y, tab_clip_w, theme::TOP_TAB_HEIGHT);
    y += theme::TOP_TAB_HEIGHT;

    let strip = if show_second_row(state) {
        let s = compute_strip_layout(state, logical_w, y);
        y += theme::SECOND_STRIP_HEIGHT;
        Some(s)
    } else {
        None
    };

    let top_edge_rect = LogicalRect::new(0.0, y, logical_w, theme::TOP_EDGE_HEIGHT);
    y += theme::TOP_EDGE_HEIGHT;

    let top_bars_h = y;
    let board_y = top_bars_h + 3.0;
    let board_h = (logical_h - theme::BOTTOM_BAR_HEIGHT - board_y).max(0.0);
    let board_rect = LogicalRect::new(
        theme::BOARD_PAD_X,
        board_y,
        (logical_w - 2.0 * theme::BOARD_PAD_X).max(0.0),
        board_h,
    );
    let clamp_rect = LogicalRect::new(
        board_rect.x + 10.0,
        board_y + 1.0,
        (board_rect.w - 20.0).max(0.0),
        theme::BOARD_CLAMP_HEIGHT,
    );
    let list_rect = list_viewport_rect(state, logical_w, logical_h);
    let vault = compute_vault_layout(state, list_rect);

    let bottom_y = (logical_h - theme::BOTTOM_BAR_HEIGHT).max(0.0);
    let bottom_rect = LogicalRect::new(0.0, bottom_y, logical_w, theme::BOTTOM_BAR_HEIGHT);
    let bar_inset = 14.0;
    let search_w = (logical_w - 2.0 * bar_inset - 70.0).max(80.0);
    let search_box_rect = LogicalRect::new(bar_inset, bottom_y + 6.0, search_w, 28.0);
    let clear_search_rect = if !state.query.is_empty() && !state.locked {
        Some(LogicalRect::new(
            search_box_rect.x + search_box_rect.w - 25.0,
            search_box_rect.y + 3.0,
            22.0,
            22.0,
        ))
    } else {
        None
    };
    let paste_btn_rect = LogicalRect::new(logical_w - bar_inset - 64.0, bottom_y + 6.0, 64.0, 28.0);

    MainLayout {
        top_bars_h,
        status_rect,
        pin_rect,
        close_rect,
        title_rect,
        flip_rect,
        tabs_rect,
        tab_all_rect,
        tab_saved_rect,
        tab_clipboard_rect,
        strip,
        top_edge_rect,
        board_rect,
        clamp_rect,
        list_rect,
        vault,
        bottom_rect,
        search_box_rect,
        clear_search_rect,
        paste_btn_rect,
    }
}

pub(crate) fn ticket_card_layout(
    list_rect: LogicalRect,
    row_y: f32,
    row_h: f32,
    saved: bool,
) -> TicketCardLayout {
    let card_x = list_rect.x + 2.0;
    let card_y = row_y + 1.0;
    let card_w = (list_rect.w - 4.0).max(0.0);
    let card_h = (row_h - theme::ROW_SPACING).max(0.0);
    let card_rect = LogicalRect::new(card_x, card_y, card_w, card_h);
    let expand_rect = LogicalRect::new(card_x + card_w - 28.0, card_y + card_h - 21.0, 24.0, 19.0);
    let fav_rect = if !saved {
        Some(LogicalRect::new(
            card_x + card_w - 74.0,
            card_y + card_h - 21.0,
            44.0,
            19.0,
        ))
    } else {
        None
    };
    TicketCardLayout {
        card_rect,
        fav_rect,
        expand_rect,
    }
}

pub(crate) fn menu_close_rect(logical_w: f32) -> LogicalRect {
    LogicalRect::new((logical_w - 28.0).max(0.0), 4.0, 22.0, 20.0)
}

pub(crate) fn compute_menu_confirm_layout(
    state: &MenuState,
    logical_w: f32,
    logical_h: f32,
) -> MenuConfirmLayout {
    let card_rect = LogicalRect::new(
        6.0,
        35.0,
        (logical_w - 12.0).max(40.0),
        (logical_h - 41.0).max(40.0),
    );
    let inner_x = 14.0;
    let inner_w = (logical_w - 28.0).max(60.0);
    let btn_y = (card_rect.y + card_rect.h - 36.0).max(76.0);
    let toggle_rect = if state.clear_locked {
        None
    } else {
        let ty = (btn_y - 32.0).max(card_rect.y + 32.0);
        Some(LogicalRect::new(inner_x, ty, inner_w, 24.0))
    };
    let summary_bottom = toggle_rect.map_or(btn_y - 6.0, |t| t.y - 4.0);
    let summary_rect = LogicalRect::new(
        inner_x,
        card_rect.y + 8.0,
        inner_w,
        (summary_bottom - (card_rect.y + 8.0)).max(18.0),
    );
    let primary_w = ((inner_w - 6.0) * 0.58).max(52.0);
    let cancel_w = (inner_w - 6.0 - primary_w).max(40.0);
    let primary_btn_rect = LogicalRect::new(inner_x, btn_y, primary_w, 28.0);
    let cancel_btn_rect = LogicalRect::new(inner_x + primary_w + 6.0, btn_y, cancel_w, 28.0);

    MenuConfirmLayout {
        summary_rect,
        toggle_rect,
        primary_btn_rect,
        cancel_btn_rect,
    }
}

pub fn strip_metrics(state: &MainState, logical_w: f32) -> (f32, f32) {
    if !show_second_row(state) {
        return (0.0, 0.0);
    }
    let strip = compute_strip_layout(state, logical_w, 0.0);
    (strip.viewport.w, strip.content_w)
}

pub fn edit_rects(state: &MainState, logical_w: f32, logical_h: f32) -> NativeEditRects {
    let layout = compute_main_layout(state, logical_w, logical_h);
    let mut rects = NativeEditRects::default();

    if !state.locked && state.vault_mode.is_empty() && !state.locking {
        let sb = layout.search_box_rect;
        let right_pad = if layout.clear_search_rect.is_some() {
            26.0
        } else {
            6.0
        };
        rects.search = Some(LogicalRect::new(
            sb.x + 22.0,
            sb.y + 4.0,
            (sb.w - 22.0 - right_pad).max(24.0),
            (sb.h - 8.0).max(16.0),
        ));
    }

    if state.cat_edit_active {
        if let Some(ref strip) = layout.strip {
            if let Some(ci) = strip.cat_input {
                rects.category = Some(LogicalRect::new(
                    ci.x + 4.0,
                    ci.y + 2.0,
                    (ci.w - 8.0).max(20.0),
                    (ci.h - 4.0).max(14.0),
                ));
            }
        }
    }

    if let Some(ref vault) = layout.vault {
        rects.vault_pass1 = Some(LogicalRect::new(
            vault.pass1_rect.x + 6.0,
            vault.pass1_rect.y + 4.0,
            (vault.pass1_rect.w - 12.0).max(24.0),
            20.0,
        ));
        if let Some(p2) = vault.pass2_rect {
            rects.vault_pass2 = Some(LogicalRect::new(
                p2.x + 6.0,
                p2.y + 4.0,
                (p2.w - 12.0).max(24.0),
                20.0,
            ));
        }
    }

    rects
}

pub fn hit_test_main(
    state: &MainState,
    logical_w: f32,
    logical_h: f32,
    lx: f32,
    ly: f32,
) -> MainHit {
    if lx < 0.0 || ly < 0.0 || lx >= logical_w || ly >= logical_h {
        return MainHit::Background;
    }

    let layout = compute_main_layout(state, logical_w, logical_h);

    // 1. Optional status bar
    if let Some(sr) = layout.status_rect {
        if sr.contains(lx, ly) {
            if let Some(pin) = layout.pin_rect {
                if pin.contains(lx, ly) {
                    return MainHit::PinButton;
                }
            }
            if let Some(close) = layout.close_rect {
                if close.contains(lx, ly) {
                    return MainHit::CloseButton;
                }
            }
            if lx < (logical_w - 66.0).max(0.0) {
                return MainHit::WindowDrag;
            }
            return MainHit::Background;
        }
    }

    // 2. Title bar
    if layout.title_rect.contains(lx, ly) {
        if layout.flip_rect.contains(lx, ly) {
            return MainHit::FlipButton;
        }
        if lx < (logical_w - 68.0).max(0.0) {
            return MainHit::WindowDrag;
        }
        return MainHit::Background;
    }

    // 3. Row 1 Top Tabs
    if layout.tabs_rect.contains(lx, ly) {
        if layout.tab_all_rect.contains(lx, ly) {
            return MainHit::TopTab("all");
        }
        if layout.tab_saved_rect.contains(lx, ly) {
            return MainHit::TopTab("saved");
        }
        if layout.tab_clipboard_rect.contains(lx, ly) {
            return MainHit::TopTab("clipboard");
        }
        return MainHit::Background;
    }

    // 4. Row 2 Secondary Strip
    if let Some(ref strip) = layout.strip {
        if strip.bar_rect.contains(lx, ly) {
            if strip.left_btn.contains(lx, ly) {
                return MainHit::StripLeft;
            }
            if strip.right_btn.contains(lx, ly) {
                return MainHit::StripRight;
            }
            if strip.viewport.contains(lx, ly) {
                if let Some(ci) = strip.cat_input {
                    if ci.contains(lx, ly) {
                        return MainHit::CategoryEditInput;
                    }
                }
                if let Some(ab) = strip.add_btn {
                    if ab.contains(lx, ly) {
                        return MainHit::AddCategoryButton;
                    }
                }
                for chip in &strip.chips {
                    if chip.rect.contains(lx, ly) {
                        return chip.hit.clone();
                    }
                }
            }
            return MainHit::Background;
        }
    }

    // 5. Bottom Bar
    if layout.bottom_rect.contains(lx, ly) {
        if layout.paste_btn_rect.contains(lx, ly) {
            return MainHit::PasteFavoriteButton;
        }
        if layout.search_box_rect.contains(lx, ly) {
            if let Some(clear) = layout.clear_search_rect {
                if clear.contains(lx, ly) {
                    return MainHit::ClearSearchButton;
                }
            }
            return MainHit::SearchInput;
        }
        return MainHit::Background;
    }

    // 6. Board & Virtual Ticket List
    if layout.list_rect.contains(lx, ly) {
        if state.locking {
            return MainHit::ListBackground;
        }
        if let Some(ref vault) = layout.vault {
            if vault.pass1_rect.contains(lx, ly) {
                return MainHit::VaultPass1Input;
            }
            if let Some(p2) = vault.pass2_rect {
                if p2.contains(lx, ly) {
                    return MainHit::VaultPass2Input;
                }
            }
            if vault.submit_rect.contains(lx, ly) {
                return MainHit::VaultSubmitButton;
            }
            if let Some(can) = vault.cancel_rect {
                if can.contains(lx, ly) {
                    return MainHit::VaultCancelButton;
                }
            }
            return MainHit::ListBackground;
        }

        let mut cumulative_y = 0.0_f32;
        for (index, row) in state.rows.iter().enumerate() {
            let rh = row_height(row);
            let row_y = layout.list_rect.y
                + if state.virtual_positioned {
                    row.y_px - state.list_scroll_y
                } else {
                    cumulative_y - state.list_scroll_y
                };
            cumulative_y += rh;

            if ly < row_y || ly >= row_y + rh {
                continue;
            }

            if row.header {
                let hdr_rect = LogicalRect::new(
                    layout.list_rect.x + 2.0,
                    row_y,
                    (layout.list_rect.w - 4.0).max(0.0),
                    rh,
                );
                if !row.key.is_empty() && hdr_rect.contains(lx, ly) {
                    return MainHit::GroupHeader {
                        index,
                        key: row.key.clone(),
                    };
                }
                return MainHit::ListBackground;
            }

            let tc = ticket_card_layout(layout.list_rect, row_y, rh, row.saved);
            if tc.card_rect.contains(lx, ly) {
                if tc.expand_rect.contains(lx, ly) {
                    return MainHit::TicketExpand {
                        index,
                        key: row.key.clone(),
                    };
                }
                if let Some(fav) = tc.fav_rect {
                    if fav.contains(lx, ly) {
                        return MainHit::TicketFav {
                            index,
                            key: row.key.clone(),
                        };
                    }
                }
                return MainHit::TicketBody {
                    index,
                    key: row.key.clone(),
                };
            }
        }
        return MainHit::ListBackground;
    }

    MainHit::Background
}

pub fn hit_test_menu(
    state: &MenuState,
    logical_w: f32,
    logical_h: f32,
    lx: f32,
    ly: f32,
) -> MenuHit {
    if lx < 0.0 || ly < 0.0 || lx >= logical_w || ly >= logical_h {
        return MenuHit::Background;
    }

    if ly < theme::MENU_HEADER_HEIGHT {
        if menu_close_rect(logical_w).contains(lx, ly) {
            return MenuHit::CloseButton;
        }
        return MenuHit::Background;
    }

    if state.confirm_clear {
        let cl = compute_menu_confirm_layout(state, logical_w, logical_h);
        if state.clear_locked {
            if cl.primary_btn_rect.contains(lx, ly) {
                return MenuHit::ClearUnlockButton;
            }
            if cl.cancel_btn_rect.contains(lx, ly) {
                return MenuHit::ClearCancelButton;
            }
        } else {
            if let Some(toggle) = cl.toggle_rect {
                if toggle.contains(lx, ly) {
                    return MenuHit::ClearKeepFavoritesToggle;
                }
            }
            if cl.primary_btn_rect.contains(lx, ly) {
                return MenuHit::ClearConfirmButton;
            }
            if cl.cancel_btn_rect.contains(lx, ly) {
                return MenuHit::ClearCancelButton;
            }
        }
        return MenuHit::Background;
    }

    let row_x = 8.0;
    let row_w = (logical_w - 16.0).max(0.0);
    let mut row_y = 41.0_f32;
    for (index, item) in state.items.iter().enumerate() {
        let h = if item.separator {
            theme::MENU_SEP_HEIGHT
        } else {
            theme::MENU_ROW_HEIGHT
        };
        let rect = LogicalRect::new(row_x, row_y, row_w, h);
        if !item.separator && !item.disabled && rect.contains(lx, ly) {
            return MenuHit::Row {
                index,
                key: item.key.clone(),
                row_y_tenths: (row_y * 10.0).round() as i32,
            };
        }
        row_y += h;
    }

    MenuHit::Background
}

pub fn menu_logical_height(items: &[MenuItemRow]) -> f32 {
    let rows_h: f32 = items
        .iter()
        .map(|i| {
            if i.separator {
                theme::MENU_SEP_HEIGHT
            } else {
                theme::MENU_ROW_HEIGHT
            }
        })
        .sum();
    53.0 + rows_h
}

pub fn create_notched_rgn(phys_w: i32, phys_h: i32, notch_px: i32) -> HRGN {
    let w = phys_w.max(1);
    let h = phys_h.max(1);
    unsafe {
        let base = CreateRectRgn(0, 0, w, h);
        if base.is_invalid() || notch_px <= 0 {
            return base;
        }
        let r = notch_px;
        let corners = [
            (-r, -r, r, r),
            (w - r, -r, w + r, r),
            (-r, h - r, r, h + r),
            (w - r, h - r, w + r, h + r),
        ];
        for (l, t, right, b) in corners {
            let corner = CreateEllipticRgn(l, t, right, b);
            if !corner.is_invalid() {
                let _ = CombineRgn(Some(base), Some(base), Some(corner), RGN_DIFF);
                let _ = DeleteObject(corner.into());
            }
        }
        base
    }
}
