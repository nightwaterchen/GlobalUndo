//! Pure-Rust headless UI interaction & Direct2D pixel rendering tests driving `App` + `NativeCanvas`.
mod history_perf;
use crate::app::{format_image_badge, App, PointerBtn, SubmenuKind};
use global_undo::{
    backend::{Backend, Command, History},
    core::{self, ImageMeta, Item},
    native_ui::{
        d2d::NativeCanvas,
        layout,
        theme::{self, Palette},
        MainHit, MenuHit, MenuItemRow, MenuState, RecordRow, Rgb8Pixel,
    },
    platform::{
        clipboard_image::{encode_rgba_png, sha256_hex},
        desktop as d,
    },
    settings::DEFAULT_FAVORITE_CATEGORY,
};
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::POINT,
    UI::Input::KeyboardAndMouse::{
        VK_BACK, VK_DELETE, VK_DOWN, VK_ESCAPE, VK_F3, VK_NUMPAD0, VK_RETURN, VK_UP,
    },
};

fn make_test_app(tag: &str) -> (App, PathBuf) {
    let dir = std::env::temp_dir().join(format!("globalundo-native-ui-{tag}-{}", core::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let backend = Backend::start(dir.clone(), true, None).unwrap();
    let mut app = App::new_headless(backend, dir.join("icons"), true);
    app.synthetic_clock_ms = Some(10_000);
    app.state.pinned = true;
    app.state.dark = false;
    app.state.reduce_motion = true;
    app.set_popup_size(316.0, 424.0);
    app.reset_and_refresh();
    (app, dir)
}

fn advance_clock(app: &mut App, dt_ms: u64) {
    let cur = app.synthetic_clock_ms.unwrap_or(10_000);
    app.synthetic_clock_ms = Some(cur + dt_ms);
}

fn click_main(app: &mut App, lx: f32, ly: f32) {
    app.on_main_pointer_move(lx, ly);
    app.on_main_pointer_down(PointerBtn::Left, lx, ly);
    app.on_main_pointer_up(PointerBtn::Left, lx, ly);
}

fn right_click_main(app: &mut App, lx: f32, ly: f32) {
    app.on_main_pointer_move(lx, ly);
    app.on_main_pointer_down(PointerBtn::Right, lx, ly);
    app.on_main_pointer_up(PointerBtn::Right, lx, ly);
}

fn click_menu(app: &mut App, is_submenu: bool, lx: f32, ly: f32) {
    app.on_menu_pointer_move(is_submenu, lx, ly);
    app.on_menu_pointer_down(is_submenu, lx, ly);
    app.on_menu_pointer_up(is_submenu, lx, ly);
}

fn find_main_point(app: &App, pred: impl Fn(&MainHit) -> bool) -> (f32, f32) {
    let (lw, lh) = app.popup_size();
    let mut y = 2.0_f32;
    while y < lh {
        let mut x = 2.0_f32;
        while x < lw {
            let hit = layout::hit_test_main(&app.state, lw, lh, x, y);
            if pred(&hit) {
                return (x, y);
            }
            x += 3.0;
        }
        y += 3.0;
    }
    panic!("No point matched target MainHit in ({lw}x{lh})");
}

fn find_menu_point(
    state: &MenuState,
    size: (f32, f32),
    pred: impl Fn(&MenuHit) -> bool,
) -> (f32, f32) {
    let (lw, lh) = size;
    let mut y = 2.0_f32;
    while y < lh {
        let mut x = 2.0_f32;
        while x < lw {
            let hit = layout::hit_test_menu(state, lw, lh, x, y);
            if pred(&hit) {
                return (x, y);
            }
            x += 3.0;
        }
        y += 2.0;
    }
    panic!("No point matched target MenuHit in ({lw}x{lh})");
}

fn render_main_pixels(
    canvas: &mut NativeCanvas,
    app: &App,
    scale: f32,
) -> (u32, u32, Vec<Rgb8Pixel>) {
    let (lw, lh) = app.popup_size();
    let pw = (lw * scale).round() as u32;
    let ph = (lh * scale).round() as u32;
    canvas.render_main(&app.state, pw, ph, scale).unwrap();
    (pw, ph, canvas.pixels_rgb8())
}

#[test]
fn resizing_a_ticket_matches_a_full_refresh_and_respects_filter_changes() {
    let (mut app, dir) = make_test_app("expand-parity");
    let key = app
        .view
        .order
        .iter()
        .find(|id| app.view.items[*id].members.is_empty())
        .expect("standalone demo ticket")
        .clone();
    assert!(app.select_key(&key));
    let initial = app.view.row_positions.clone();
    let order = app.view.order.clone();
    let compare = |app: &mut App| {
        let positions = app.view.row_positions.clone();
        let visible = app.state.rows.clone();
        let total = app.state.list_total_h;
        let selection = app.view.selected.clone();
        app.refresh(true);
        assert_eq!(app.view.order, order);
        assert_eq!(app.view.row_positions, positions);
        assert_eq!(app.state.list_total_h, total);
        assert_eq!(app.view.selected, selection);
        assert_eq!(app.state.rows, visible);
    };
    app.toggle_expand_key(&key);
    assert!(app.view.expanded.contains(&key));
    assert_ne!(app.view.row_positions, initial);
    compare(&mut app);
    app.set_selected_expanded(Some(false));
    assert_eq!(app.view.row_positions, initial);
    compare(&mut app);
    app.state.app_filter = "fixture-no-such-process".into();
    app.toggle_expand_key(&key);
    assert!(app.view.order.is_empty());
    assert!(app.state.rows.is_empty());
    app.state.app_filter.clear();
    app.reset_and_refresh();
    app.state.locked = true;
    app.toggle_expand_key(&key);
    assert!(app.view.items.is_empty() && app.state.rows.is_empty());
    drop(app);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn both_single_click_and_double_click_paste_once_without_double_pasting_or_misclicking_reordered_rows(
) {
    let (mut app, dir) = make_test_app("click-parity");
    app.state.pinned = false; // unpinned so paste dismisses popup
    assert!(app.view.shown);
    assert!(app.view.order.len() >= 4);

    let first_key = app.view.order[0].clone();
    let second_key = app.view.order[1].clone();
    // Default summon selection starts on the first (top-most) ticket.
    assert_eq!(app.view.selected.as_deref(), Some(first_key.as_str()));
    assert_eq!(app.paste_count, 0);

    // 1. Single-click on the 2nd ticket IMMEDIATELY pastes it, marks claimed, bumps to top, and dismisses!
    let pt2 = find_main_point(
        &app,
        |h| matches!(h, MainHit::TicketBody { key, .. } if key == &second_key),
    );
    advance_clock(&mut app, 1_000);
    click_main(&mut app, pt2.0, pt2.1);
    assert_eq!(app.paste_count, 1, "single click must immediately paste");
    assert_eq!(
        app.last_paste.as_ref().unwrap().key,
        second_key,
        "single click must paste the clicked ticket"
    );
    assert!(!app.last_paste.as_ref().unwrap().plain_text_only);
    assert!(app.claimed.contains(&second_key));
    assert!(
        !app.view.shown,
        "unpinned popup dismisses after single-click paste"
    );
    assert_eq!(
        app.view.order[0], second_key,
        "pasted ticket must bump to top"
    );

    // 2. Pinned mode double-click at the 2nd row position:
    // First click immediately pastes & bumps row 2 to row 0 (so row 2's screen coordinates now hold a DIFFERENT ticket!).
    // Rapid 2nd click (within double_click_ms & <=10px) AND WM_LBUTTONDBLCLK MUST be absorbed so it neither pastes twice
    // nor accidentally pastes the newly shifted ticket underneath!
    app.view.shown = true;
    app.state.pinned = true;
    app.reset_and_refresh();
    let target_dbl = app.view.order[1].clone();
    let pt_dbl = find_main_point(
        &app,
        |h| matches!(h, MainHit::TicketBody { key, .. } if key == &target_dbl),
    );
    advance_clock(&mut app, 1_000);
    click_main(&mut app, pt_dbl.0, pt_dbl.1);
    assert_eq!(
        app.paste_count, 2,
        "first click of double-click pastes immediately"
    );
    assert_eq!(app.last_paste.as_ref().unwrap().key, target_dbl);
    assert_eq!(app.view.order[0], target_dbl, "target bumped to top");

    // Simulate rapid 2nd click & WM_LBUTTONDBLCLK 140ms later at the same coordinates:
    advance_clock(&mut app, 140);
    app.on_main_double_click(pt_dbl.0 + 2.0, pt_dbl.1 + 1.0);
    click_main(&mut app, pt_dbl.0 + 2.0, pt_dbl.1 + 1.0);
    assert_eq!(
        app.paste_count, 2,
        "second click of double-click must be absorbed without double-pasting or pasting reordered row"
    );
    assert_eq!(app.last_paste.as_ref().unwrap().key, target_dbl);

    // After double-click window expires (> 600ms), clicking again pastes normally!
    advance_clock(&mut app, 700);
    let now_under_pt = match layout::hit_test_main(&app.state, 316.0, 424.0, pt_dbl.0, pt_dbl.1) {
        MainHit::TicketBody { key, .. } => key,
        other => panic!("expected TicketBody, got {other:?}"),
    };
    click_main(&mut app, pt_dbl.0, pt_dbl.1);
    assert_eq!(
        app.paste_count, 3,
        "click after debounce interval must paste again"
    );
    assert_eq!(app.last_paste.as_ref().unwrap().key, now_under_pt);

    // 3. Expand a ticket and verify click / double-click ALSO pastes cleanly in expanded state!
    let third_key = app.view.order[2].clone();
    let exp_btn = find_main_point(
        &app,
        |h| matches!(h, MainHit::TicketExpand { key, .. } if key == &third_key),
    );
    advance_clock(&mut app, 1_000);
    click_main(&mut app, exp_btn.0, exp_btn.1);
    assert!(app.view.expanded.contains(&third_key));
    assert_eq!(app.paste_count, 3, "clicking expand button must not paste");

    let exp_body = find_main_point(
        &app,
        |h| matches!(h, MainHit::TicketBody { key, .. } if key == &third_key),
    );
    advance_clock(&mut app, 1_000);
    click_main(&mut app, exp_body.0, exp_body.1);
    assert_eq!(
        app.paste_count, 4,
        "single click on expanded ticket must paste"
    );
    assert_eq!(app.last_paste.as_ref().unwrap().key, third_key);
    advance_clock(&mut app, 150);
    app.on_main_double_click(exp_body.0, exp_body.1);
    assert_eq!(
        app.paste_count, 4,
        "double click follow-up on expanded ticket is absorbed"
    );

    // 4. Drag (> 8px Manhattan distance) triggers drag & claim without click paste.
    app.toggle_expand_key(&third_key); // collapse so subsequent rows sit cleanly in viewport
    let fourth_key = app.view.order[3].clone();
    let drag_pt = find_main_point(
        &app,
        |h| matches!(h, MainHit::TicketBody { key, .. } if key == &fourth_key),
    );
    advance_clock(&mut app, 1_000);
    app.on_main_pointer_down(PointerBtn::Left, drag_pt.0, drag_pt.1);
    app.on_main_pointer_move(drag_pt.0 + 18.0, drag_pt.1 + 4.0);
    app.on_main_pointer_up(PointerBtn::Left, drag_pt.0 + 18.0, drag_pt.1 + 4.0);
    assert_eq!(app.drag_count, 1);
    assert_eq!(app.paste_count, 4);
    assert!(app.claimed.contains(&fourth_key));

    drop(app);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn keyboard_shortcuts_enter_shift_enter_ctrl_digits_ctrl_c_del_f3_and_blind_search() {
    let (mut app, dir) = make_test_app("popup-keys");
    // Ensure we have >= 11 tickets so Ctrl+1..9 and Ctrl+0 (10th ticket) are all exercised!
    for i in 0..6 {
        let now = core::now() - (100 + i) * core::TICKS_PER_SEC;
        let f = core::Field {
            key: format!("extra:{i}"),
            app: "Code".into(),
            title: "Extra".into(),
            label: String::new(),
        };
        let inp = core::session::Input {
            episode: format!("ep-{i}"),
            text: format!("ExtraTicketAlpha_{i} unique_keyword_{i}"),
            before: String::new(),
            after: String::new(),
        };
        app.backend
            .state
            .lock()
            .unwrap()
            .engine
            .input(&f, &inp, core::KIND_INPUT, now);
    }
    app.backend.refresh_demo_history();
    app.reset_and_refresh();
    assert!(app.view.order.len() >= 11);

    // Verify shortcut badges "1".."9", "0", "" on rows 0..=10
    let badges: Vec<String> = (0..11)
        .map(|i| {
            app.view
                .model
                .full_row(i, &mut app.thumbnails)
                .unwrap()
                .shortcut_badge
        })
        .collect();
    assert_eq!(
        badges,
        vec!["1", "2", "3", "4", "5", "6", "7", "8", "9", "0", ""]
    );

    // 1. Default summon selection is index 0 -> Enter immediately pastes ticket 0!
    let k0 = app.view.order[0].clone();
    assert!(app.handle_key(VK_RETURN.0 as u32, false, false, false, false));
    assert_eq!(app.paste_count, 1);
    assert_eq!(app.last_paste.as_ref().unwrap().key, k0);
    assert!(!app.last_paste.as_ref().unwrap().plain_text_only);

    // 2. DownArrow -> Shift+Enter pastes as plain text (`plain_text_only = true`).
    assert!(app.handle_key(VK_DOWN.0 as u32, false, false, false, false));
    let k1 = app.view.order[1].clone();
    assert_eq!(app.view.selected.as_deref(), Some(k1.as_str()));
    assert!(app.handle_key(VK_RETURN.0 as u32, false, true, false, false));
    assert_eq!(app.paste_count, 2);
    assert_eq!(app.last_paste.as_ref().unwrap().key, k1);
    assert!(app.last_paste.as_ref().unwrap().plain_text_only);

    // 3. Ctrl+3 (main row '3') pastes 3rd ticket (index 2); Ctrl+Numpad0 pastes 10th ticket (index 9) & bumps to top!
    std::thread::sleep(Duration::from_millis(2));
    let third = app.view.order[2].clone();
    assert!(app.handle_key(b'3' as u32, true, false, false, false));
    assert_eq!(app.paste_count, 3);
    assert_eq!(app.last_paste.as_ref().unwrap().key, third);
    assert_eq!(app.view.order[0], third);

    std::thread::sleep(Duration::from_millis(2));
    let tenth = app.view.order[9].clone();
    assert!(app.handle_key(VK_NUMPAD0.0 as u32, true, false, false, false));
    assert_eq!(app.paste_count, 4);
    assert_eq!(app.last_paste.as_ref().unwrap().key, tenth);
    assert_eq!(app.view.order[0], tenth);

    // 4. Ctrl+C copies selected ticket & bumps to top WITHOUT incrementing paste_count or closing unpinned popup!
    std::thread::sleep(Duration::from_millis(2));
    app.state.pinned = false;
    app.view.shown = true;
    let target_c = app.view.order[4].clone();
    app.select_key(&target_c);
    assert!(app.handle_key(b'C' as u32, true, false, false, false));
    assert_eq!(app.paste_count, 4, "Ctrl+C must only copy, not paste");
    assert!(app.view.shown, "Ctrl+C must keep popup open");
    assert_eq!(
        app.view.order[0], target_c,
        "Ctrl+C bumps used ticket to top"
    );
    app.state.pinned = true;

    // 5. F3 toggles expand/collapse of selected ticket.
    let sel_now = app.view.selected.clone().unwrap();
    assert!(!app.view.expanded.contains(&sel_now));
    assert!(app.handle_key(VK_F3.0 as u32, false, false, false, false));
    assert!(app.view.expanded.contains(&sel_now));
    assert!(app.handle_key(VK_F3.0 as u32, false, false, false, false));
    assert!(!app.view.expanded.contains(&sel_now));

    // 6. Delete removes selected ticket and automatically selects the adjacent item.
    let count_before = app.view.order.len();
    app.select_index(1, false);
    let deleted_key = app.view.order[1].clone();
    let expected_adjacent = app.view.order[2].clone();
    assert!(app.handle_key(VK_DELETE.0 as u32, false, false, false, false));
    assert_eq!(app.view.order.len(), count_before - 1);
    assert!(!app.view.order.contains(&deleted_key));
    assert_eq!(
        app.view.selected.as_deref(),
        Some(expected_adjacent.as_str())
    );

    // 7. Blind-typing search in overlay mode (`from_edit = false`): typing Win32 VK 'U','N','I','Q','U','E' activates search,
    // filters list immediately, selects top match, then DownArrow -> Enter pastes 2nd match!
    assert!(!app.state.search_focused);
    for &b in b"UNIQUE" {
        assert!(app.handle_key(b as u32, false, false, false, false));
    }
    assert!(app.state.search_focused);
    assert_eq!(app.state.query, "unique");
    assert!(app.view.order.len() >= 2 && app.view.order.len() <= 6);
    assert_eq!(app.view.selected_index, Some(0));

    let second_match = app.view.order[1].clone();
    assert!(app.handle_key(VK_DOWN.0 as u32, false, false, false, true));
    assert_eq!(app.view.selected.as_deref(), Some(second_match.as_str()));
    assert!(app.handle_key(VK_RETURN.0 as u32, false, false, false, true));
    assert_eq!(app.last_paste.as_ref().unwrap().key, second_match);

    // Escape first clears non-empty search query before hiding popup!
    app.view.shown = true;
    assert!(!app.state.query.is_empty());
    assert!(app.handle_key(VK_ESCAPE.0 as u32, false, false, false, true));
    assert!(app.state.query.is_empty() && app.view.shown);
    assert!(app.handle_key(VK_ESCAPE.0 as u32, false, false, false, false));
    assert!(!app.view.shown);

    drop(app);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn using_item_moves_to_top_in_all_and_clipboard_while_preserving_favorites_order_and_use_count() {
    let (mut app, dir) = make_test_app("order-semantics");
    app.backend.clear_demo();

    let now = core::now();
    let (fav_old, fav_new, clip_old, clip_new);
    {
        let mut s = app.backend.state.lock().unwrap();
        fav_old = s
            .engine
            .save_prompt_in_category(
                "第一条旧收藏提示词",
                "剪贴板",
                "提示词",
                now - 300 * core::TICKS_PER_SEC,
            )
            .unwrap();
        fav_new = s
            .engine
            .save_prompt_in_category(
                "第二条新收藏提示词",
                "剪贴板",
                "提示词",
                now - 200 * core::TICKS_PER_SEC,
            )
            .unwrap();
        clip_old = s
            .engine
            .record_clipboard(
                "较早的剪贴板记录",
                "msedge",
                now - 100 * core::TICKS_PER_SEC,
            )
            .unwrap();
        clip_new = s
            .engine
            .record_clipboard(
                "最新的剪贴板记录",
                "Notepad",
                now - 10 * core::TICKS_PER_SEC,
            )
            .unwrap();
    }
    app.backend.refresh_demo_history();

    // 1. In "clipboard" tab, clip_new is initially on top; pasting clip_old moves clip_old to top!
    app.switch_tab("clipboard");
    assert_eq!(app.view.order.len(), 2);
    let old_snap_id = app.view.items[&app.view.order[1]].snapshot.id.clone();
    assert_eq!(app.view.items[&old_snap_id].chain.as_str(), clip_old);
    app.paste_item(&old_snap_id, false, true);
    assert_eq!(
        app.view.items[&app.view.order[0]].chain.as_str(),
        clip_old,
        "using a clipboard item must bump it to top of clipboard tab"
    );
    assert_eq!(app.view.items[&app.view.order[1]].chain.as_str(), clip_new);

    // 2. In "saved" (收藏) tab, fav_new is ahead of fav_old. Using fav_old increments "已用 N 次"
    //    and moves fav_old to the top of "all", while "saved" STRICTLY preserves fav_new ahead of fav_old!
    app.switch_tab("saved");
    assert_eq!(app.view.order.len(), 2);
    assert_eq!(app.view.items[&app.view.order[0]].chain.as_str(), fav_new);
    assert_eq!(app.view.items[&app.view.order[1]].chain.as_str(), fav_old);
    let fav_old_key = app.view.order[1].clone();

    app.paste_item(&fav_old_key, false, true);
    app.paste_item(&fav_old_key, false, true);

    assert_eq!(
        app.view.items[&app.view.order[0]].chain.as_str(),
        fav_new,
        "Favorites tab must preserve saved order on paste"
    );
    assert_eq!(app.view.items[&app.view.order[1]].chain.as_str(), fav_old);
    let r1 = app.view.model.full_row(1, &mut app.thumbnails).unwrap();
    assert_eq!(r1.use_count, 2);
    assert!(r1.show_uses && r1.meta.contains("已用 2 次"));
    assert!(app.state.summary.contains("累计使用 2 次"));

    // Meanwhile in "all" tab, fav_old is now #1 at the very top!
    app.switch_tab("all");
    assert_eq!(
        app.view.items[&app.view.order[0]].chain.as_str(),
        fav_old,
        "used favorite bumps to top of All tab"
    );

    // Explicit "移到顶部" inside Favorites tab DOES reorder Favorites tab when requested by user.
    app.switch_tab("saved");
    app.move_ticket_to_top(&fav_old_key);
    assert_eq!(
        app.view.items[&app.view.order[0]].chain.as_str(),
        fav_old,
        "explicit MoveToTop in Favorites tab moves favorite to top"
    );

    drop(app);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn clipboard_image_ticket_renders_thumbnail_badge_search_and_plain_text_path_fallback() {
    let (mut app, dir) = make_test_app("image-ticket");
    app.backend.clear_demo();

    // Build a vibrant cyan/gold 32x20 PNG image
    let (w, h) = (32u32, 20u32);
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for _ in 0..(w * h) {
        rgba.extend_from_slice(&[20, 185, 230, 255]);
    }
    let png = encode_rgba_png(w, h, &rgba).unwrap();
    let sha = sha256_hex(&png);
    let meta = ImageMeta {
        sha256: sha.clone(),
        width: 1920,
        height: 1080,
        byte_size: png.len() as u32,
        format: "png".into(),
        source_path: r"C:\Screenshots\design_mockup.png".into(),
    };
    assert_eq!(
        format_image_badge(&meta),
        "1920×1080 · 文件 · design_mockup.png"
    );
    let meta_mem = ImageMeta {
        source_path: String::new(),
        ..meta.clone()
    };
    assert_eq!(format_image_badge(&meta_mem), "1920×1080 · PNG");

    app.backend.command(Command::SaveFavoriteImage {
        formats: None,
        meta,
        png,
        desc: String::new(),
        category: "提示词".into(),
    });
    app.reset_and_refresh();

    // Wait for async thumbnail worker to decode & populate RgbaImage
    let deadline = Instant::now() + Duration::from_millis(800);
    while Instant::now() < deadline {
        if app.thumbnails.poll() {
            app.refresh(true);
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    app.refresh(true);
    assert_eq!(app.state.rows.len(), 1);
    let row = &app.state.rows[0];
    assert!(row.is_image);
    assert_eq!(row.image_badge, "1920×1080 · 文件 · design_mockup.png");
    assert!(
        !row.thumbnail.is_empty(),
        "decoded thumbnail must be populated"
    );
    assert_eq!(layout::row_height(row), theme::IMAGE_TICKET_HEIGHT);

    // Render via Direct2D NativeCanvas and verify non-paper cyan thumbnail pixels appear inside ticket!
    let mut canvas = NativeCanvas::new().unwrap();
    let (pw, _ph, pixels) = render_main_pixels(&mut canvas, &app, 1.25);
    let cyan_pixels = pixels
        .iter()
        .filter(|p| p.b > 170 && p.g > 140 && p.r < 90)
        .count();
    assert!(
        cyan_pixels > 40 && pw > 300,
        "Direct2D canvas must paint vibrant cyan thumbnail pixels, got {cyan_pixels}"
    );

    // Image metadata participates in search ("1920" and "design_mockup.png")
    app.on_edit_text_changed(crate::app::EditKind::Search, "design_mockup".into());
    assert_eq!(app.view.order.len(), 1);
    app.on_edit_text_changed(crate::app::EditKind::Search, "1920".into());
    assert_eq!(app.view.order.len(), 1);
    app.on_edit_text_changed(crate::app::EditKind::Search, "".into());

    // Enter pastes rich image (`image_sha256 = Some(...)`), Shift+Enter pastes `source_path` as plain text!
    assert!(app.handle_key(VK_RETURN.0 as u32, false, false, false, false));
    assert_eq!(
        app.last_paste.as_ref().unwrap().image_sha256.as_deref(),
        Some(sha.as_str())
    );
    assert!(app.handle_key(VK_RETURN.0 as u32, false, true, false, false));
    let plain = app.last_paste.as_ref().unwrap();
    assert!(plain.plain_text_only && plain.image_sha256.is_none());
    assert_eq!(plain.text, r"C:\Screenshots\design_mockup.png");

    // Test `+粘贴` / `paste_favorite()` with a synthetic clipboard image so default tests never touch the desktop clipboard.
    let mut rgba2 = Vec::with_capacity(24 * 24 * 4);
    for y in 0..24u32 {
        for x in 0..24u32 {
            rgba2.extend_from_slice(&[(240 - x * 3) as u8, (120 + y * 4) as u8, 40, 255]);
        }
    }
    let png2 = encode_rgba_png(24, 24, &rgba2).unwrap();
    let sha2 = sha256_hex(&png2);
    app.switch_tab("saved");
    let before_fav_imgs = app
        .backend
        .state
        .lock()
        .unwrap()
        .history()
        .1
        .saved
        .iter()
        .filter(|it| it.snapshot.image.is_some())
        .count();
    let cat = app.state.fav_category.clone();
    app.apply_paste_favorite_read(
        d::RichClipboardRead::Image {
            formats: None,
            png: png2,
            sha256: sha2.clone(),
            width: 24,
            height: 24,
            format: "PNG".into(),
            source_path: String::new(),
            source_title: "synthetic-fixture".into(),
            seq: 201,
        },
        cat,
    );
    let (_, hist_after) = app.backend.state.lock().unwrap().history();
    let found_fav_img = hist_after.saved.iter().any(|it| {
        it.snapshot
            .image
            .as_ref()
            .is_some_and(|im| im.sha256 == sha2)
    }) && hist_after
        .saved
        .iter()
        .filter(|it| it.snapshot.image.is_some())
        .count()
        > before_fav_imgs;
    assert!(
        found_fav_img,
        "paste_favorite must save synthetic clipboard image into Favorites"
    );

    drop(app);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn multi_dpi_concave_corners_yellow_error_bar_and_hover_tip_clamping() {
    let (mut app, dir) = make_test_app("dpi-render");
    let mut canvas = NativeCanvas::new().unwrap();

    // 1. Multi-DPI (1.0, 1.25, 1.5, 1.75) rendering + 11px concave corner cutout transparency
    for (dark, showing_all, width, scale) in [
        (false, false, 316.0_f32, 1.0_f32),
        (false, false, 310.0, 1.25),
        (false, false, 248.0, 1.5),
        (true, true, 248.0, 1.75),
    ] {
        app.state.dark = dark;
        app.state.showing_all = showing_all;
        app.state.quick = true;
        app.set_popup_size(width, 400.0);
        app.refresh(true);
        let (pw, ph, pixels) = render_main_pixels(&mut canvas, &app, scale);
        let px = |x: u32, y: u32| {
            let p = pixels[(y * pw + x) as usize];
            (p.r, p.g, p.b)
        };
        let sample = |lx: f32, ly: f32| {
            let x = ((lx * scale).floor() as u32).min(pw - 1);
            let y = ((ly * scale).floor() as u32).min(ph - 1);
            px(x, y)
        };
        let pal = Palette::for_dark(dark);
        let top_bg = pal.top.to_rgb_tuple();
        let bottom_bar_bg = pal.board_back.to_rgb_tuple();
        let board_surface_bg = if showing_all {
            pal.board_back.to_rgb_tuple()
        } else {
            pal.board_front.to_rgb_tuple()
        };

        for (cx, cy) in [(0, 0), (pw - 1, 0), (0, ph - 1), (pw - 1, ph - 1)] {
            assert_eq!(
                px(cx, cy),
                (0, 0, 0),
                "outer corner ({cx},{cy}) must be transparent at scale {scale}"
            );
        }
        for (lx, ly) in [
            (4.0, 4.0),
            (width - 4.0, 4.0),
            (4.0, 396.0),
            (width - 4.0, 396.0),
        ] {
            assert_eq!(
                sample(lx, ly),
                (0, 0, 0),
                "11px concave cutout ({lx},{ly}) must be transparent at scale {scale}"
            );
        }
        assert_eq!(
            sample(width * 0.62, 4.0),
            top_bg,
            "top bar fill mismatch at scale {scale}"
        );
        assert_eq!(
            sample(16.0, 396.0),
            bottom_bar_bg,
            "bottom bar fill mismatch at scale {scale}"
        );
        assert_eq!(
            sample(7.0, 355.0),
            board_surface_bg,
            "board surface fill mismatch at scale {scale}"
        );
    }

    // 2. Top status bar stays warm yellow (#f1c232) even when `error = true`, with no pause button on top bar!
    app.state.dark = false;
    app.state.quick = false;
    app.state.showing_all = false;
    app.state.enabled = true;
    app.state.error = true;
    app.state.status = "保存失败 · 正在重试，请勿退出".into();
    app.set_popup_size(316.0, 424.0);
    app.refresh(true);
    let (pw, _ph, err_pixels) = render_main_pixels(&mut canvas, &app, 1.0);
    // Check an uncluttered background point on the top status bar (right of text, left of pin button)
    let bar_px = err_pixels[4 * pw as usize + 230];
    assert_eq!(
        (bar_px.r, bar_px.g, bar_px.b),
        (0xf1, 0xc2, 0x32),
        "top bar must stay #f1c232 even under error=true"
    );
    click_main(&mut app, 230.0, 13.0);
    assert!(app.state.enabled, "top bar must not expose a pause button");

    // 3. HoverTip clamping inside bounds & clean dismissal without ghost pixels
    app.state.error = false;
    app.state.status = "正在记录".into();
    let (_, _, initial_pixels) = render_main_pixels(&mut canvas, &app, 1.0);

    // Hover close button near top-right edge -> tooltip must clamp inside right margin
    let close_pt = find_main_point(&app, |h| matches!(h, MainHit::CloseButton));
    app.on_main_pointer_move(close_pt.0, close_pt.1);
    app.on_hover_timer_fired();
    assert!(app.state.hover_tip.shown);
    let (pw, _, close_tip_pixels) = render_main_pixels(&mut canvas, &app, 1.0);
    let right_margin_px = close_tip_pixels[38 * pw as usize + (pw as usize - 2)];
    assert_ne!(
        (right_margin_px.r, right_margin_px.g, right_margin_px.b),
        Palette::LIGHT.evidence_bg.to_rgb_tuple(),
        "close tooltip must keep right margin inside window"
    );

    // Expanded ticket must NOT show hover tooltip
    let first_key = app.view.order[0].clone();
    app.toggle_expand_key(&first_key);
    let exp_pt = find_main_point(
        &app,
        |h| matches!(h, MainHit::TicketBody { key, .. } if key == &first_key),
    );
    app.on_main_pointer_move(exp_pt.0, exp_pt.1);
    app.on_hover_timer_fired();
    assert!(
        !app.state.hover_tip.shown,
        "expanded ticket must suppress hover tooltip"
    );

    // Collapse & leave -> pixels match initial cleanly!
    app.toggle_expand_key(&first_key);
    app.on_main_pointer_leave();
    let (_, _, exited_pixels) = render_main_pixels(&mut canvas, &app, 1.0);
    assert_eq!(
        initial_pixels, exited_pixels,
        "leaving hover must leave zero ghost pixels"
    );

    drop(app);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn wheel_scroll_clamps_strictly_at_bottom_without_bounce_and_locked_state_blocks_activation() {
    let (mut app, dir) = make_test_app("scroll-and-lock");
    for i in 0..14 {
        let now = core::now() - i * core::TICKS_PER_SEC;
        let f = core::Field {
            key: format!("scroll:{i}"),
            app: "Notepad".into(),
            title: "Scroll".into(),
            label: String::new(),
        };
        let inp = core::session::Input {
            episode: format!("sc-{i}"),
            text: format!("第 {i:02} 条滚动稳定性测试票据"),
            before: String::new(),
            after: String::new(),
        };
        app.backend
            .state
            .lock()
            .unwrap()
            .engine
            .input(&f, &inp, core::KIND_INPUT, now);
    }
    app.backend.refresh_demo_history();
    app.reset_and_refresh();

    let list_h = layout::list_viewport_rect(&app.state, 316.0, 424.0).h;
    let total_h = app.state.list_total_h;
    assert!(total_h > list_h + 200.0);
    assert!(app.state.list_scroll_y.abs() < 0.01);

    let expected_max = total_h - list_h;
    let mut tail_samples = Vec::new();
    for step in 0..45 {
        app.on_main_wheel(150.0, 250.0, 0.0, -120.0);
        if step >= 20 {
            tail_samples.push(app.state.list_scroll_y);
        }
    }
    assert!(
        tail_samples
            .iter()
            .all(|&y| (y - expected_max).abs() < 0.01),
        "bottom scroll must stay clamped at {expected_max} without bounce, got {tail_samples:?}"
    );
    assert!((app.state.list_total_h - total_h).abs() < 0.01);

    // Locked vault blocks all ticket activation & shortcuts while capturing password submission
    app.reset_scroll();
    app.state.vault_configured = true;
    app.state.locked = true;
    app.refresh(true);
    assert!(app.state.rows.is_empty());

    let pastes_before = app.paste_count;
    for (vk, shift) in [(b'S', true), (b'E', false), (b'C', false)] {
        app.handle_key(vk as u32, false, shift, false, false);
    }
    assert_eq!(app.state.vault_pass1, "Sec");
    app.handle_key(VK_BACK.0 as u32, false, false, false, false);
    assert_eq!(app.state.vault_pass1, "Se");
    app.handle_key(VK_RETURN.0 as u32, false, false, false, false);
    assert_eq!(
        app.paste_count, pastes_before,
        "locked board must never activate or paste tickets"
    );

    drop(app);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn upgraded_context_menus_8px_notches_and_secondary_red_clear_confirmation() {
    let (mut app, dir) = make_test_app("menus-and-clear");
    app.backend.command(Command::SaveFavorite {
        formats: None,
        text: "必留收藏条目".into(),
        app: "剪贴板".into(),
        category: DEFAULT_FAVORITE_CATEGORY.into(),
    });
    app.reset_and_refresh();
    let mut canvas = NativeCanvas::new().unwrap();

    // 1. Right-click on ticket opens upgraded ticket context menu; right-click on title opens settings menu
    let first_key = app.view.order[0].clone();
    let ticket_pt = find_main_point(
        &app,
        |h| matches!(h, MainHit::TicketBody { key, .. } if key == &first_key),
    );
    right_click_main(&mut app, ticket_pt.0, ticket_pt.1);
    assert_eq!(
        app.menu_open,
        Some(crate::app::MenuKind::Ticket(first_key.clone()))
    );
    let labels: Vec<&str> = app
        .menu_state
        .items
        .iter()
        .filter(|i| !i.separator)
        .map(|i| i.label.as_str())
        .collect();
    assert!(labels.contains(&"粘贴到目标窗口"));
    assert!(labels.contains(&"纯文本粘贴"));
    assert!(labels.contains(&"只复制"));
    assert!(labels.contains(&"移到顶部"));
    assert!(labels.contains(&"归入收藏分类"));
    assert!(labels.contains(&"删除此条"));

    right_click_main(&mut app, 80.0, 42.0);
    assert_eq!(app.menu_open, Some(crate::app::MenuKind::Settings));

    let items = &app.menu_state.items;
    assert!(items
        .iter()
        .all(|row| row.key != "about" && row.label != "关于"));
    let [.., clear, separator, quit] = items.as_slice() else {
        panic!("设置菜单缺少清空或退出操作");
    };
    assert_eq!(clear.key, "sub_clear");
    assert!(separator.separator);
    assert_eq!(quit.key, "quit");
    assert_eq!(quit.label, "退出");

    // 2. Render menu at 1.25x & 1.5x and verify 8px concave notches
    for (dark, scale) in [(false, 1.25_f32), (true, 1.5_f32)] {
        app.menu_state.dark = dark;
        let (mw, mh) = app.menu_size(false);
        let (pw, ph) = ((mw * scale).round() as u32, (mh * scale).round() as u32);
        canvas.render_menu(&app.menu_state, pw, ph, scale).unwrap();
        let pixels = canvas.pixels_rgb8();
        let px = |x: u32, y: u32| {
            let p = pixels[(y * pw + x) as usize];
            (p.r, p.g, p.b)
        };
        for (cx, cy) in [(0, 0), (pw - 1, 0), (0, ph - 1), (pw - 1, ph - 1)] {
            assert_eq!(
                px(cx, cy),
                (0, 0, 0),
                "8px menu corner must be transparent at scale {scale}"
            );
        }
    }
    app.menu_state.dark = false;

    app.open_submenu(SubmenuKind::Data, 260.0, true);
    let data_actions: Vec<_> = app
        .submenu_state
        .items
        .iter()
        .filter(|item| !item.separator)
        .map(|item| item.key.as_str())
        .collect();
    assert_eq!(
        data_actions,
        [
            "data_backup",
            "data_restore",
            "data_schedule",
            "data_folder",
            "data_before",
            "data_import",
            "data_export",
            "data_check",
            "data_compact",
            "data_location",
            "data_diag",
        ]
    );

    // 3. Open secondary red Clear Confirmation submenu
    app.open_submenu(SubmenuKind::ClearConfirm, 290.0, true);
    assert_eq!(app.submenu_open, Some(SubmenuKind::ClearConfirm));
    assert!(app.submenu_state.confirm_clear && app.submenu_state.danger_header);
    assert!(app.submenu_state.clear_keep_favorites && app.submenu_state.clear_can_execute);

    let sub_size = app.menu_size(true);
    canvas
        .render_menu(
            &app.submenu_state,
            sub_size.0 as u32,
            sub_size.1 as u32,
            1.0,
        )
        .unwrap();
    let sub_pixels = canvas.pixels_rgb8();
    let hdr = sub_pixels[12 * (sub_size.0 as usize) + 180];
    assert_eq!(
        (hdr.r, hdr.g, hdr.b),
        (0xb3, 0x26, 0x1e),
        "secondary clear confirmation header must render danger red #b3261e"
    );

    // Pressing Enter on clear confirmation MUST NEVER execute destructive clear!
    let before_total = app.backend.state.lock().unwrap().history().1.items.len();
    let before_saved = app
        .backend
        .state
        .lock()
        .unwrap()
        .history()
        .1
        .items
        .iter()
        .filter(|i| i.pinned)
        .count();
    assert!(before_total > before_saved && before_saved >= 1);
    app.handle_key(VK_RETURN.0 as u32, false, false, false, false);
    assert_eq!(
        app.backend.state.lock().unwrap().history().1.items.len(),
        before_total,
        "Enter key must never trigger clear confirmation"
    );

    // Click confirm button with default keep_favorites = true -> wipes normal history, preserves favorites!
    let confirm_pt = find_menu_point(&app.submenu_state, sub_size, |h| {
        matches!(h, MenuHit::ClearConfirmButton)
    });
    click_menu(&mut app, true, confirm_pt.0, confirm_pt.1);
    let after_keep = app.backend.state.lock().unwrap().history().1;
    assert_eq!(after_keep.items.len(), before_saved);
    assert!(after_keep.items.iter().all(|i| i.pinned));

    // Re-open clear confirmation when only favorites remain -> confirm button disabled until unchecked!
    app.open_settings_menu(POINT { x: 80, y: 80 });
    app.open_submenu(SubmenuKind::ClearConfirm, 290.0, true);
    assert!(!app.submenu_state.clear_can_execute);
    click_menu(&mut app, true, confirm_pt.0, confirm_pt.1);
    assert_eq!(
        app.backend.state.lock().unwrap().history().1.items.len(),
        before_saved,
        "disabled confirm button must not clear favorites"
    );

    // Toggle keep_favorites checkbox -> enables clearing all including favorites!
    let toggle_pt = find_menu_point(&app.submenu_state, sub_size, |h| {
        matches!(h, MenuHit::ClearKeepFavoritesToggle)
    });
    click_menu(&mut app, true, toggle_pt.0, toggle_pt.1);
    assert!(!app.submenu_state.clear_keep_favorites && app.submenu_state.clear_can_execute);
    click_menu(&mut app, true, confirm_pt.0, confirm_pt.1);
    assert!(app
        .backend
        .state
        .lock()
        .unwrap()
        .history()
        .1
        .items
        .is_empty());

    drop(app);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn favorite_categories_add_scroll_rename_delete_and_newest_first_order() {
    let (mut app, dir) = make_test_app("fav-categories");

    // Verify newest-first hero ordering in front view & group heading in back view
    let now = core::now();
    let mk =
        |id: &str, app_name: &str, text: &str, mins_ago: i64, pinned: bool, uses: u32, kind: u8| {
            let at = now - mins_ago * 60 * core::TICKS_PER_SEC;
            Item {
                chain: format!("c-{id}").into(),
                field_key: format!("f-{id}").into(),
                pinned,
                use_count: uses,
                category: if pinned {
                    DEFAULT_FAVORITE_CATEGORY.into()
                } else {
                    Default::default()
                },
                snapshot: core::Snapshot {
                    id: id.into(),
                    kind,
                    created_at: at,
                    seen_at: at,
                    text: text.into(),
                    app: app_name.into(),
                    source_start: -1,
                    input_observed_at: Some(at),
                    ..Default::default()
                }
                .into(),
                ..Default::default()
            }
        };
    let hist = History::new(
        Arc::from([
            mk(
                "newest",
                "Notepad",
                "最新删除的正文记录。",
                1,
                false,
                0,
                core::KIND_DELETION,
            ),
            mk(
                "fav1",
                "剪贴板",
                "收藏提示词。",
                5,
                true,
                3,
                core::KIND_PROMPT,
            ),
            mk(
                "older",
                "msedge",
                "较早记录。",
                30,
                false,
                0,
                core::KIND_INPUT,
            ),
        ]),
        now,
    );
    app.refresh_history(true, 99, &hist);
    assert!(app.state.rows[0].hero && app.state.rows[0].key == "newest");
    app.turn_face();
    app.refresh_history(true, 100, &hist);
    assert!(app.state.rows[0].header && app.state.rows[1].key == "newest");
    app.turn_face();

    // Switch to Favorites tab, click '+' to add category, commit, scroll strip, rename, and delete!
    let saved_tab_pt = find_main_point(&app, |h| matches!(h, MainHit::TopTab("saved")));
    click_main(&mut app, saved_tab_pt.0, saved_tab_pt.1);
    assert_eq!(app.state.top_tab, "saved");

    let add_pt = find_main_point(&app, |h| matches!(h, MainHit::AddCategoryButton));
    click_main(&mut app, add_pt.0, add_pt.1);
    assert!(app.state.cat_edit_active);
    app.on_edit_text_changed(crate::app::EditKind::Category, "文案".into());
    app.handle_key(VK_RETURN.0 as u32, false, false, false, true);
    assert!(!app.state.cat_edit_active);
    assert_eq!(app.state.fav_category, "文案");

    for label in ["会议纪要", "书签", "灵感", "待办", "项目计划", "读书摘录"] {
        app.commit_category("add", "", label);
    }
    let (vp_w, content_w) = layout::strip_metrics(&app.state, app.popup_size().0);
    assert!(content_w > vp_w);
    let right_pt = find_main_point(&app, |h| matches!(h, MainHit::StripRight));
    click_main(&mut app, right_pt.0, right_pt.1);
    assert!(app.state.strip_scroll_x > 0.0);
    let left_pt = find_main_point(&app, |h| matches!(h, MainHit::StripLeft));
    click_main(&mut app, left_pt.0, left_pt.1);
    assert!(app.state.strip_scroll_x < 1.0);

    app.commit_category("rename", "文案", "稿件");
    assert!(app.favorite_categories().contains(&"稿件".to_string()));
    app.delete_category("稿件");
    assert!(!app.favorite_categories().contains(&"稿件".to_string()));

    let _ = MenuItemRow::default();
    let _ = RecordRow::default();
    let _ = VK_UP;
    drop(app);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn ticket_tear_animation_progresses_monotonically_and_stops_timer_when_idle() {
    let (mut app, dir) = make_test_app("tear-anim-progression");
    app.state.pinned = true;
    app.state.reduce_motion = false;
    app.headless = false;
    app.headless_no_clipboard = true;
    app.reset_and_refresh();
    assert!(app.view.order.len() >= 3);
    assert!(!app.anim_timer_active);

    // 1. Ctrl+C (`copy_only`) also triggers ticket-tear feedback (`claimed` + `claim_anims` + anim timer)
    let copy_key = app.view.order[1].clone();
    let copy_snap_id = app.view.items[&copy_key].snapshot.id.clone();
    app.copy_only(&copy_key, true);
    assert!(app.claimed.contains(&copy_snap_id));
    assert!(app.claim_anims.contains_key(&copy_snap_id));
    assert!(app.anim_timer_active);
    let row0 = app
        .state
        .rows
        .iter()
        .find(|r| r.key == copy_key)
        .expect("copied row visible at top");
    assert!(row0.claimed);
    assert!(
        row0.tear_progress > 0.0 && row0.tear_progress < 1.0,
        "initial tear_progress must start in (0.0, 1.0), got {}",
        row0.tear_progress
    );

    // Advance copy_only tear past 360ms and verify cleanup + timer auto-stop
    app.claim_anims.insert(
        copy_snap_id.clone(),
        Instant::now() - Duration::from_millis(370),
    );
    app.on_anim_frame();
    assert!(
        app.claim_anims.is_empty(),
        "completed claim_anims must be cleaned up"
    );
    assert!(!app.anim_timer_active, "timer must stop once idle");
    let row0_done = app.state.rows.iter().find(|r| r.key == copy_key).unwrap();
    assert!((row0_done.tear_progress - 1.0).abs() < 1e-5);

    // 2. Pinned paste_item: verify monotonic progression across 60fps animation ticks -> 1.0 at >=360ms -> timer auto-stop
    let paste_key = app.view.order[1].clone();
    let paste_snap_id = app.view.items[&paste_key].snapshot.id.clone();
    app.paste_item(&paste_key, false, true);
    assert!(app.claimed.contains(&paste_snap_id));
    assert!(app.claim_anims.contains_key(&paste_snap_id));
    assert!(app.anim_timer_active);

    let mut canvas = NativeCanvas::new().unwrap();
    app.claim_anims.insert(
        paste_snap_id.clone(),
        Instant::now() - Duration::from_millis(10),
    );
    app.on_anim_frame();
    let mut prev_p = app
        .state
        .rows
        .iter()
        .find(|r| r.key == paste_key)
        .unwrap()
        .tear_progress;
    assert!(
        prev_p > 0.0 && prev_p < 1.0,
        "paste tear_progress must start in (0.0, 1.0), got {prev_p}"
    );

    for elapsed_ms in [40_u64, 110, 180, 260, 330] {
        app.claim_anims.insert(
            paste_snap_id.clone(),
            Instant::now() - Duration::from_millis(elapsed_ms),
        );
        app.on_anim_frame();
        let cur_p = app
            .state
            .rows
            .iter()
            .find(|r| r.key == paste_key)
            .unwrap()
            .tear_progress;
        assert!(
            cur_p > prev_p && cur_p < 1.0,
            "tear_progress must advance monotonically in (0.0, 1.0): prev={prev_p}, cur={cur_p} at {elapsed_ms}ms"
        );
        assert!(
            app.anim_timer_active && app.claim_anims.contains_key(&paste_snap_id),
            "timer and claim_anims must remain active at {elapsed_ms}ms"
        );
        if elapsed_ms == 180 {
            let (pw, ph, _) = render_main_pixels(&mut canvas, &app, 1.0);
            assert!(pw > 0 && ph > 0);
        }
        prev_p = cur_p;
    }

    app.claim_anims.insert(
        paste_snap_id.clone(),
        Instant::now() - Duration::from_millis(365),
    );
    app.on_anim_frame();
    let final_p = app
        .state
        .rows
        .iter()
        .find(|r| r.key == paste_key)
        .unwrap()
        .tear_progress;
    assert!(
        (final_p - 1.0).abs() < 1e-5,
        "tear_progress must reach 1.0 after 360ms"
    );
    assert!(
        app.claim_anims.is_empty(),
        "claim_anims must clean up after 360ms"
    );
    assert!(
        !app.anim_timer_active,
        "anim timer must auto-stop at 0% idle CPU"
    );

    // 3. Unpinned paste_item: immediate paste at 0ms + 200ms fast tear ramp + auto-hide after 210ms deadline
    app.state.pinned = false;
    app.view.shown = true;
    let unpinned_key = app.view.order[2].clone();
    let unpinned_snap_id = app.view.items[&unpinned_key].snapshot.id.clone();
    let pastes_before = app.paste_count;
    app.paste_item(&unpinned_key, false, true);
    assert_eq!(
        app.paste_count,
        pastes_before + 1,
        "paste executes immediately at 0ms"
    );
    assert!(
        app.view.shown,
        "unpinned popup stays visible briefly for click-through tear"
    );
    assert!(app.closing_after_tear.is_some() && app.anim_timer_active);

    app.claim_anims.insert(
        unpinned_snap_id.clone(),
        Instant::now() - Duration::from_millis(100),
    );
    app.on_anim_frame();
    let fast_mid_p = app
        .state
        .rows
        .iter()
        .find(|r| r.key == unpinned_key)
        .unwrap()
        .tear_progress;
    assert!(
        (0.45..1.0).contains(&fast_mid_p),
        "200ms fast ramp should be ~0.5 at 100ms, got {fast_mid_p}"
    );
    assert!(app.view.shown);

    app.claim_anims.insert(
        unpinned_snap_id,
        Instant::now() - Duration::from_millis(215),
    );
    app.closing_after_tear = Some(Instant::now() - Duration::from_millis(5));
    app.on_anim_frame();
    assert!(
        !app.view.shown,
        "popup hides cleanly once closing_after_tear deadline expires"
    );
    assert!(app.closing_after_tear.is_none());
    assert!(app.claim_anims.is_empty());
    assert!(!app.anim_timer_active);

    app.headless = true;
    drop(app);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn grouped_edits_expand_and_find_the_original_after_returning_to_the_field() {
    let (mut app, dir) = make_test_app("grouped-edits");
    app.backend.clear_demo();
    let original = "周末一起去北门看展览";
    let revised = "周末一起去南门看展览";
    let field = core::Field {
        key: "editor:message".into(),
        app: "Editor.exe".into(),
        ..Default::default()
    };
    {
        let mut state = app.backend.state.lock().unwrap();
        let start = core::now();
        let mut session = core::session::Session::new("");
        state
            .engine
            .observe(&field, session.observe(original, false, 0), start)
            .unwrap();
        state.engine.baseline(&field, original, start + 1);
        session.prime(original, false);
        state
            .engine
            .observe(&field, session.observe(revised, false, 25_000), start + 2)
            .unwrap();
    }
    app.backend.refresh_demo_history();
    app.state.app_filter = "editor".into();
    app.state.showing_all = true;
    app.reset_and_refresh();
    assert_eq!(app.view.order.len(), 1);
    let key = app.view.order[0].clone();
    assert_eq!(app.view.items[&key].snapshot.text.as_ref(), revised);
    assert!(app.state.rows[0].header);
    assert_eq!(app.state.rows[0].body, "今天 · Editor.exe");
    app.toggle_expand_key(&key);
    let rows: Vec<_> = app
        .view
        .order
        .iter()
        .map(|k| app.view.items[k].snapshot.text.as_ref())
        .collect();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0], revised);
    assert!(rows.contains(&"南") && rows.contains(&"北") && rows.contains(&original));
    app.toggle_expand_key(&key);
    app.state.query = "北门".into();
    app.refresh(true);
    assert_eq!(app.view.order.len(), 1);
    assert_eq!(
        app.view.items[&app.view.order[0]].snapshot.text.as_ref(),
        original
    );
    drop(app);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn near_time_dedup_is_group_only_and_deletes_stay_in_the_selected_app() {
    let (mut app, dir) = make_test_app("near-time-dedup-ui");
    app.backend.clear_demo();
    let now = core::now();
    let shared_text = "你为什么搞得这么复杂\n现在orca完成了会话检索，你学习一下\n他的前端";
    {
        let mut s = app.backend.state.lock().unwrap();
        // 1. KIND_INPUT in ChatGPT
        s.engine.input(
            &core::Field {
                key: "chatgpt:1".into(),
                app: "ChatGPT".into(),
                title: "ChatGPT".into(),
                label: "消息输入框".into(),
            },
            &core::session::Input {
                episode: "ep-in".into(),
                text: shared_text.into(),
                before: String::new(),
                after: String::new(),
            },
            core::KIND_INPUT,
            now - 10 * core::TICKS_PER_SEC,
        );
        // 2. KIND_BASELINE ("正文") in ChatGPT 4 seconds later with different field_key
        s.engine.baseline(
            &core::Field {
                key: "chatgpt:2".into(),
                app: "ChatGPT".into(),
                title: "编辑页旧标题".into(),
                label: "编辑消息".into(),
            },
            shared_text,
            now - 6 * core::TICKS_PER_SEC,
        );
        // 3. Cross-app near-time copy/paste in Weixin 2 seconds later
        s.engine.input(
            &core::Field {
                key: "wx:1".into(),
                app: "Weixin".into(),
                title: "微信".into(),
                label: "输入".into(),
            },
            &core::session::Input {
                episode: "ep-wx".into(),
                text: shared_text.into(),
                before: String::new(),
                after: String::new(),
            },
            core::KIND_INPUT,
            now - 4 * core::TICKS_PER_SEC,
        );
        s.engine.store.flush().unwrap();
    }
    app.backend.refresh_demo_history();
    app.reset_and_refresh();
    // 平铺逐个列出原始版本，跨应用相同正文也不能互相吞并。
    app.state.showing_all = false;
    app.reset_and_refresh();
    assert_eq!(app.view.order.len(), 3);
    assert!(app.view.items.values().all(|row| row.members.is_empty()));
    app.state.app_filter = "chatgpt".into();
    app.refresh(true);
    assert_eq!(app.view.order.len(), 2);
    app.state.app_filter = "weixin".into();
    app.refresh(true);
    assert_eq!(app.view.order.len(), 1);

    // 分组按应用隔离。ChatGPT 的两张同文票据仍合成一张，不显示重复影子。
    app.state.app_filter.clear();
    app.turn_face();
    assert_eq!(app.view.order.len(), 2);
    app.state.app_filter = "chatgpt".into();
    app.refresh(true);
    assert_eq!(app.view.order.len(), 1);
    for title in ["编辑页旧标题", "ChatGPT"] {
        app.state.query = format!("标题:{title}");
        app.refresh(true);
        assert_eq!(app.view.order.len(), 1);
        assert_eq!(app.view.items[&app.view.order[0]].snapshot.title, title);
    }
    app.state.query.clear();
    app.refresh(true);
    let key = app.view.order[0].clone();
    assert_eq!(
        app.state
            .rows
            .iter()
            .find(|row| row.key == key)
            .unwrap()
            .count,
        1
    );
    app.toggle_expand_key(&key);
    assert_eq!(app.view.order.len(), 1);
    app.toggle_expand_key(&key);
    app.delete_ticket(&key);
    assert!(
        app.view.order.is_empty(),
        "同组重复原件不应在删除后重新出现"
    );
    app.state.app_filter.clear();
    app.turn_face();
    assert_eq!(app.view.order.len(), 1);
    assert_eq!(app.view.items[&app.view.order[0]].snapshot.app, "Weixin");
    app.delete_ticket(&app.view.order[0].clone());
    assert!(app.view.order.is_empty());

    drop(app);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
#[ignore = "real clipboard test; run via tools/verify-clipboard.ps1 in an isolated window station"]
fn isolated_clipboard_image_favorite_flow() {
    assert_eq!(
        std::env::var("GU_ISOLATED_WINSTA").as_deref(),
        Ok("yes"),
        "real clipboard test must run inside an isolated window station"
    );
    let (mut app, dir) = make_test_app("isolated-clipboard-fav");
    let mut rgba2 = Vec::with_capacity(16 * 16 * 4);
    for y in 0..16u32 {
        for x in 0..16u32 {
            rgba2.extend_from_slice(&[(240 - x * 3) as u8, (120 + y * 4) as u8, 40, 255]);
        }
    }
    let png2 = encode_rgba_png(16, 16, &rgba2).unwrap();
    let sha2 = sha256_hex(&png2);
    app.switch_tab("saved");
    assert!(
        d::copy_image(&png2, None).is_ok(),
        "d::copy_image must succeed in isolated station"
    );
    app.paste_favorite();
    let (_, hist_after) = app.backend.state.lock().unwrap().history();
    assert!(
        hist_after.saved.iter().any(|it| it
            .snapshot
            .image
            .as_ref()
            .is_some_and(|im| im.sha256 == sha2)),
        "paste_favorite must read real clipboard image in isolated station"
    );
    drop(app);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn audit_ui_lock_status_and_notice_behavior() {
    use global_undo::core::{
        engine::Engine,
        store::Store,
        vault::{KdfParams, PasswordVault},
    };
    let dir = std::env::temp_dir().join(format!("audit-ui-{}", core::id()));
    let backend = Backend::start(dir.clone(), true, None).unwrap();
    backend.clear_demo();
    let vault = PasswordVault::create(
        &dir,
        "fixture",
        [],
        KdfParams {
            m_cost_kib: 64,
            t_cost: 1,
            p_cost: 1,
        },
        0,
        0,
    )
    .unwrap();
    {
        let mut s = backend.state.lock().unwrap();
        s.vault = Some(vault);
        s.vault_configured = true;
        s.settings.auto_lock_minutes = 0;
        s.engine = Engine::new(Store::in_memory(Default::default()));
        s.enabled = false;
    }
    backend.command(Command::SaveFavorite {
        formats: None,
        text: "AUDIT-SYNTHETIC".into(),
        app: "mock".into(),
        category: "".into(),
    });
    let mut app = App::new_headless(backend, dir.join("icons"), false);
    app.state.reduce_motion = true;
    app.state.pinned = false;
    let key = app.view.order[0].clone();
    assert!(app.view.shown && !app.state.locked);
    app.paste_item(&key, false, true);
    app.tick();
    let locked = app
        .backend
        .state
        .lock()
        .unwrap()
        .vault
        .as_ref()
        .unwrap()
        .is_locked();
    assert!(
        locked && app.state.locked,
        "close-lock must lock after authorized paste"
    );
    assert!(
        !app.state.status.contains("仍在记录"),
        "paused+locked status must not claim recording: {}",
        app.state.status
    );
    assert!(
        !app.last_paste
            .as_ref()
            .is_some_and(|p| p.text == "AUDIT-SYNTHETIC"),
        "locking must clear cached plaintext paste copy"
    );
    let previous = app.state.status.clone();
    app.backend
        .signals
        .emit(global_undo::platform::signals::UiEvent::Notice(
            "复制失败：剪贴板被占用".into(),
        ));
    app.tick();
    assert!(
        app.state.status != previous || app.state.error || !app.state.vault_error.is_empty(),
        "operation error notice must surface in native UI state"
    );
    drop(app);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn stage3_close_lock_runs_after_authorized_paste_and_surfaces_hidden_op_error() {
    use global_undo::core::{
        engine::Engine,
        store::Store,
        vault::{KdfParams, PasswordVault},
    };
    let dir = std::env::temp_dir().join(format!("stage3-ui-{}", core::id()));
    let backend = Backend::start(dir.clone(), true, None).unwrap();
    backend.clear_demo();
    let vault = PasswordVault::create(
        &dir,
        "fixture",
        [],
        KdfParams {
            m_cost_kib: 64,
            t_cost: 1,
            p_cost: 1,
        },
        0,
        0,
    )
    .unwrap();
    {
        let mut s = backend.state.lock().unwrap();
        s.vault = Some(vault);
        s.vault_configured = true;
        s.settings.auto_lock_minutes = 0;
        s.engine = Engine::new(Store::in_memory(Default::default()));
        s.enabled = false;
    }
    backend.command(Command::SaveFavorite {
        formats: None,
        text: "CLOSE-LOCK-PASTE-TARGET".into(),
        app: "mock".into(),
        category: "".into(),
    });
    let cid = backend
        .state
        .lock()
        .unwrap()
        .engine
        .store
        .chains
        .keys()
        .next()
        .unwrap()
        .clone();
    let mut app = App::new_headless(backend, dir.join("icons"), false);
    app.state.reduce_motion = true;
    app.state.pinned = false;
    let key = app.view.order[0].clone();

    // Authorized paste with close-lock + reduce_motion:
    // 1. PasteRich must execute BEFORE LockVault (recorded by use_count == 1 persisted into locked vault).
    app.paste_item(&key, false, true);
    app.tick();
    assert!(!app.view.shown, "popup must hide");
    assert!(
        app.state.locked,
        "vault must lock after authorized paste completes"
    );
    assert_eq!(app.state.status, "已锁定 · 已暂停");
    assert!(
        app.last_paste.is_none(),
        "test paste cache must be scrubbed on lock"
    );

    let mut reopened = PasswordVault::open_locked(&dir, 0).unwrap();
    reopened.unlock("fixture", 0).unwrap();
    assert_eq!(
        reopened.chains[&cid].use_count, 1,
        "PasteRich must complete and increment use_count BEFORE LockVault runs"
    );

    // 2. Hidden window retains unpresented operation error until shown.
    app.backend
        .signals
        .emit(global_undo::platform::signals::UiEvent::Notice(
            "目标输入框已变化，文字已复制".into(),
        ));
    app.tick();
    assert!(app.state.error && app.state.status == "目标输入框已变化，文字已复制");
    assert!(
        app.op_error.as_ref().is_some_and(|e| e.shown_at.is_none()),
        "hidden window must keep op_error pending without starting expiration timer"
    );
    app.view.shown = true;
    app.tick();
    assert!(
        app.op_error.as_ref().is_some_and(|e| e.shown_at.is_some()),
        "showing window starts display timer while surfacing error"
    );

    // 3. Normal success notice clears already-shown op_error but NEVER clears backend disk error.
    app.backend
        .signals
        .emit(global_undo::platform::signals::UiEvent::Notice(
            "已发送粘贴".into(),
        ));
    app.tick();
    assert!(app.op_error.is_none() && !app.state.error && app.state.status == "已锁定 · 已暂停");

    {
        let mut s = app.backend.state.lock().unwrap();
        s.error = true;
        s.status = "保存失败 · 正在重试，退出将丢失未保存内容".into();
    }
    app.backend
        .signals
        .emit(global_undo::platform::signals::UiEvent::Notice(
            "已复制".into(),
        ));
    app.tick();
    assert!(
        app.state.error && app.state.status.contains("保存失败"),
        "normal notice must never clear pending disk write error"
    );

    drop(app);
    let _ = std::fs::remove_dir_all(dir);
}
