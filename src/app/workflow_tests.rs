//! Exercise the same menu, key, selection and command handlers as the native host.
//! The entire fixture uses synthetic data and never connects to the desktop clipboard.
use super::*;
use global_undo::platform::{buffers::BufferPayload, clipboard_image as clip};

fn with_app(run: impl FnOnce(&mut App)) {
    let dir = std::env::temp_dir().join(format!("gu-ui-workflow-{}", core::id()));
    std::fs::create_dir(&dir).unwrap();
    let backend = Backend::start(dir.clone(), true, None).unwrap();
    let mut app = App::new_headless(backend, dir.join("icons"), true);
    app.state.pinned = true;
    app.state.reduce_motion = true;
    app.set_popup_size(342., 552.);
    app.backend.clear_demo();
    let now = core::now();
    {
        let mut s = app.backend.state.lock().unwrap();
        for (i, text) in ["青山", "第二条 🌿", "Third"].iter().enumerate() {
            s.engine
                .record_clipboard(text, "窗口标题", now - (i as i64) * core::TICKS_PER_SEC)
                .unwrap();
        }
    }
    app.backend.refresh_demo_history();
    app.switch_tab("clipboard");
    app.reset_and_refresh();
    assert_eq!(app.view.order.len(), 3);
    run(&mut app);
    app.backend.stop();
    // The headless host has no event loop to finish asynchronous cache writes.
    // Disconnect both queues and wait for the workers to drop their result senders
    // before removing the fixture, including any freshly created icon directory.
    app.icons.requests = mpsc::channel().0;
    app.thumbnails.requests = mpsc::channel().0;
    while app.icons.results.recv().is_ok() {}
    while app.thumbnails.results.recv().is_ok() {}
    drop(app);
    std::fs::remove_dir_all(dir).unwrap();
}

fn choose(app: &mut App, id: &str, ctrl: bool, shift: bool) {
    let (w, h) = app.popup_size();
    let (x,y)=(0..h as i32).step_by(3).find_map(|y|{
        let x=88.;
        matches!(layout::hit_test_main(&app.state,w,h,x,y as f32),MainHit::TicketBody{ref key,..} if key==id).then_some((x,y as f32))
    }).expect("visible ticket");
    app.on_main_pointer_down(PointerBtn::Left, x, y);
    app.click_modifiers = (ctrl, shift);
    app.on_main_pointer_up(PointerBtn::Left, x, y);
}

fn yesterday_noon() -> i64 {
    let day = chrono::Local::now().date_naive() - chrono::Days::new(1);
    let noon = day
        .and_hms_opt(12, 0, 0)
        .unwrap()
        .and_local_timezone(chrono::Local)
        .single()
        .unwrap();
    621_355_968_000_000_000 + noon.timestamp() * core::TICKS_PER_SEC
}

#[test]
fn original_and_grouped_history_through_both_popup_modes() {
    const INITIAL: &str = "明天在图书馆门口集合";
    const REVISED: &str = "明天在食堂门口集合";
    with_app(|app| {
        app.backend.clear_demo();
        // 前一天正午到下午，确保测试不受执行时跨午夜影响。
        let first = yesterday_noon();
        let last = first + 23 * 60 * core::TICKS_PER_SEC;
        {
            let mut backend = app.backend.state.lock().unwrap();
            for (id, field, executable, kind, body, before, after, at) in [
                (
                    "initial",
                    "draft",
                    "editor.exe",
                    core::KIND_INPUT,
                    INITIAL,
                    "",
                    "",
                    first,
                ),
                (
                    "removed",
                    "draft",
                    "editor.exe",
                    core::KIND_DELETION,
                    "图书馆",
                    "明天在",
                    "门口集合",
                    last,
                ),
                (
                    "revised",
                    "draft",
                    "editor.exe",
                    core::KIND_INPUT,
                    REVISED,
                    "",
                    "",
                    last,
                ),
                (
                    "other",
                    "other",
                    "mail.exe",
                    core::KIND_INPUT,
                    "邮件标题 明天在图书馆",
                    "",
                    "",
                    last - 1,
                ),
            ] {
                let field = core::Field {
                    key: field.into(),
                    app: executable.into(),
                    title: "合成输入窗口".into(),
                    label: "正文".into(),
                };
                let mut chain = core::Chain::for_field(id.into(), &field, at);
                chain.versions.push(core::Snapshot {
                    id: id.into(),
                    kind,
                    text: body.into(),
                    app: field.app,
                    title: field.title,
                    field: field.label,
                    context_before: before.into(),
                    context_after: after.into(),
                    created_at: at,
                    seen_at: at,
                    source_start: -1,
                    input_observed_at: (kind == core::KIND_INPUT).then_some(at),
                    ..Default::default()
                });
                backend.engine.store.upsert(chain);
            }
            backend.engine.store.flush().unwrap();
        }
        app.backend.refresh_demo_history();
        app.switch_tab("all");
        for quick in [false, true] {
            app.state.quick = quick;
            app.state.showing_all = false;
            app.state.app_filter.clear();
            app.state.query.clear();
            app.view.expanded.clear();
            app.reset_and_refresh();
            let mut raw = app.view.order.clone();
            raw.sort();
            assert_eq!(raw, ["initial", "other", "removed", "revised"]);
            assert!(app.view.items.values().all(|item| item.members.is_empty()));
            app.state.app_filter = "editor".into();
            app.on_edit_text_changed(EditKind::Search, "正文:图书馆".into());
            let mut hits = app.view.order.clone();
            hits.sort();
            assert_eq!(hits, ["initial", "removed"]);
            app.state.query.clear();
            app.state.app_filter.clear();
            app.turn_face();
            assert_eq!(app.view.order, ["revised", "other"]);
            app.on_edit_text_changed(EditKind::Search, "正文:明天在图书馆".into());
            assert_eq!(app.view.order, ["other", "initial"]);
            app.state.query.clear();
            app.state.app_filter = "editor".into();
            app.reset_and_refresh();
            assert_eq!(app.view.order.len(), 1);
            let head = app.view.order[0].clone();
            app.select_index(0, true);
            assert_eq!(app.selected_chains(), ["revised"]);
            assert_eq!(app.selected_version_ids(), ["revised"]);
            assert_eq!(item_copy_text(&app.view.items[&head]), REVISED);
            app.paste_item(&head, false, false);
            assert_eq!(app.last_paste.as_ref().unwrap().text, REVISED);
            app.toggle_expand_key(&head);
            assert_eq!(app.view.items["initial"].snapshot.text.as_ref(), INITIAL);
            assert_eq!(app.view.items["removed"].snapshot.text.as_ref(), "图书馆");
            app.turn_face();
            let mut raw = app.view.order.clone();
            raw.sort();
            assert_eq!(raw, ["initial", "removed", "revised"]);
        }
        app.turn_face();
        app.delete_ticket("revised");
        app.turn_face();
        let mut ids = app.view.order.clone();
        ids.sort();
        assert_eq!(ids, ["initial", "removed"]);
    });
}

#[test]
fn group_dedup_preserves_originals_and_action_scope_in_both_popup_modes() {
    const SAME: &str = "会议纪要已整理完成";
    const PADDED: &str = "  会议纪要已整理完成  ";
    const LONG_OLD: &str = "整理会议资料时，请把与项目有关的往来邮件和讨论纪要按主题放在共享目录里，再逐份检查附件是否完整，便于同事查阅前期材料和后续安排，完成后归档";
    const LONG_NEW: &str = "整理会议资料时，请把与项目有关的往来邮件和讨论纪要按主题放在共享目录里，再逐份检查附件是否完整，便于同事查阅前期材料和后续安排，完成后汇总";

    for (old, latest, same_field, seconds, query) in [
        (SAME, SAME, false, 301, "标题:旧稿窗口"),
        (SAME, PADDED, false, 301, "标题:旧稿窗口"),
        (LONG_OLD, LONG_NEW, true, 5, "正文:归档"),
    ] {
        for quick in [false, true] {
            with_app(|app| {
                app.backend.clear_demo();
                let first = yesterday_noon();
                let last = first + seconds * core::TICKS_PER_SEC;
                {
                    let mut backend = app.backend.state.lock().unwrap();
                    for (id, key, title, body, at) in [
                        ("old", "draft", "旧稿窗口", old, first),
                        (
                            "latest",
                            if same_field { "draft" } else { "other-draft" },
                            if same_field {
                                "旧稿窗口"
                            } else {
                                "新稿窗口"
                            },
                            latest,
                            last,
                        ),
                    ] {
                        let field = core::Field {
                            key: key.into(),
                            app: "editor.exe".into(),
                            title: title.into(),
                            label: "正文".into(),
                        };
                        let mut chain = core::Chain::for_field(id.into(), &field, at);
                        chain.versions.push(core::Snapshot {
                            id: id.into(),
                            kind: core::KIND_INPUT,
                            text: body.into(),
                            app: field.app,
                            title: field.title,
                            field: field.label,
                            created_at: at,
                            seen_at: at,
                            source_start: -1,
                            input_observed_at: Some(at),
                            ..Default::default()
                        });
                        backend.engine.store.upsert(chain);
                    }
                    backend.engine.store.flush().unwrap();
                }
                app.backend.refresh_demo_history();
                app.switch_tab("all");
                app.state.quick = quick;
                app.state.showing_all = false;
                app.reset_and_refresh();
                assert_eq!(app.view.order, ["latest", "old"]);

                app.turn_face();
                assert_eq!(app.view.order.len(), 1, "搜索词 {query}，快捷入口 {quick}");
                let head = app.view.order[0].clone();
                app.select_index(0, true);
                assert_eq!(app.selected_chains(), ["latest"]);
                assert_eq!(app.selected_version_ids(), ["latest"]);
                assert_eq!(item_copy_text(&app.view.items[&head]), latest);
                app.paste_item(&head, false, false);
                assert_eq!(app.last_paste.as_ref().unwrap().text, latest);

                if same_field {
                    app.toggle_expand_key(&head);
                    assert_eq!(app.view.items["old"].snapshot.text.as_ref(), old);
                    app.toggle_expand_key(&head);
                }
                app.on_edit_text_changed(EditKind::Search, query.into());
                assert_eq!(app.view.order, ["old"]);
                assert_eq!(item_copy_text(&app.view.items["old"]), old);
                app.on_edit_text_changed(EditKind::Search, String::new());

                app.open_ticket_menu(&head, POINT::default());
                app.handle_menu_click("ticket_sticky", 110.);
                app.turn_face();
                let mut ids = app.view.order.clone();
                ids.sort();
                assert_eq!(ids, ["latest", "old"]);
                assert_eq!(app.view.items["latest"].snapshot.text.as_ref(), latest);
                assert_eq!(app.view.items["old"].snapshot.text.as_ref(), old);
                assert!(app.view.items["latest"].snapshot.sticky_at > 0);
                assert_eq!(app.view.items["old"].snapshot.sticky_at, 0);
                app.open_ticket_menu("latest", POINT::default());
                app.handle_menu_click("ticket_sticky", 110.);

                app.turn_face();
                assert_eq!(app.view.order.len(), 1);
                let head = app.view.order[0].clone();
                app.delete_ticket(&head);
                app.turn_face();
                assert_eq!(app.view.order, ["old"]);
                assert_eq!(app.view.items["old"].snapshot.text.as_ref(), old);
            });
        }
    }
}

#[test]
fn grouped_patch_search_paste_and_shortcut_use_the_whole_text() {
    with_app(|app| {
        app.backend.clear_demo();
        let field = core::Field {
            key: "patch".into(),
            app: "editor.exe".into(),
            title: "工单".into(),
            label: "正文".into(),
        };
        let first = yesterday_noon();
        let last = first + 23 * 60 * core::TICKS_PER_SEC;
        let base = "明天在图书馆门口集合";
        let whole = "明天在图书馆门口准时集合";
        {
            let mut backend = app.backend.state.lock().unwrap();
            for (episode, text, before, after, at) in [
                ("original", base, "", "", first),
                ("patch", "准时", "明天在图书馆门口", "集合", last),
            ] {
                backend.engine.input(
                    &field,
                    &core::session::Input {
                        episode: episode.into(),
                        text: text.into(),
                        before: before.into(),
                        after: after.into(),
                    },
                    core::KIND_INPUT,
                    at,
                );
            }
        }
        app.backend.refresh_demo_history();
        app.switch_tab("all");
        app.state.showing_all = false;
        app.reset_and_refresh();
        assert_eq!(app.view.order.len(), 2);
        let patch = app.view.order[0].clone();
        assert_eq!(app.view.items[&patch].snapshot.text.as_ref(), "准时");
        app.on_edit_text_changed(EditKind::Search, "正文:门口准时集合".into());
        assert!(app.view.order.is_empty());
        app.turn_face();
        assert_eq!(app.view.order.len(), 1);
        let head = app.view.order[0].clone();
        assert!(head.starts_with("merged:draft:"));
        app.select_index(0, true);
        assert_eq!(app.selected_version_ids(), std::slice::from_ref(&patch));
        let (_, history) = app.backend.state.lock().unwrap().history();
        assert_eq!(
            history.ticket_by_id(&head).unwrap().snapshot.text.as_ref(),
            whole
        );
        assert_eq!(
            history.ticket_by_id(&patch).unwrap().snapshot.text.as_ref(),
            "准时"
        );
        app.paste_item(&head, false, false);
        assert_eq!(app.last_paste.as_ref().unwrap().text, whole);
        app.toggle_expand_key(&head);
        assert_eq!(app.view.order.len(), 3);
        app.state.query.clear();
        app.turn_face();
        assert_eq!(app.view.order.len(), 2);
        app.paste_item(&patch, false, false);
        assert_eq!(app.last_paste.as_ref().unwrap().text, "准时");
    });
}

#[test]
fn multiselect_mouse_keyboard_copy_merge_and_clear() {
    with_app(|a| {
        let ids = a.view.order.clone();
        choose(a, &ids[0], true, false);
        choose(a, &ids[2], false, true);
        assert_eq!(a.paste_count, 0);
        assert_eq!(a.selected_ids(), ids);
        assert_eq!(a.state.rows.iter().filter(|r| r.selected).count(), 3);
        assert!(a.handle_key(0x43, true, false, false, false));
        assert_eq!(
            a.last_paste.as_ref().unwrap().text,
            "青山\r\n第二条 🌿\r\nThird"
        );
        assert!(a.view.marked.is_empty());
        a.select_index(0, true);
        assert!(a.handle_key(0x28, false, true, false, false));
        assert_eq!(a.selected_ids(), ids[..2]);
        assert!(a.handle_key(0x1b, false, false, false, false));
        assert!(a.view.shown && a.view.marked.is_empty());
        let mut settings = a.backend.state.lock().unwrap().settings.clone();
        settings.paste_separator = " | ".into();
        settings.paste_reverse = true;
        a.set_preferences(settings).unwrap();
        a.handle_key(0x41, true, false, false, false);
        a.open_ticket_menu(&ids[1], POINT::default());
        assert!(a.menu_state.items.iter().any(|r| r.label == "合并粘贴"));
        a.handle_menu_click("ticket_special", 120.);
        a.handle_submenu_click("special_upper");
        assert_eq!(
            a.last_paste.as_ref().unwrap().text,
            "THIRD | 第二条 🌿 | 青山"
        );
        a.handle_key(0x41, true, false, false, false);
        a.run_operation("special_stay", Some(&ids[0])).unwrap();
        assert!(!a.last_paste.as_ref().unwrap().bump_order);
        a.handle_key(0x41, true, false, false, false);
        a.on_edit_text_changed(EditKind::Search, "应用:通配:剪*板".into());
        assert!(a.view.marked.is_empty());
        assert_eq!(a.view.order.len(), 3);
        a.on_edit_text_changed(EditKind::Search, "正则:(".into());
        assert!(a.view.order.is_empty() && a.state.summary.contains("正则"));
    });
}

#[test]
fn nested_favorite_paths_move_bindings_and_keep_items_when_removed() {
    with_app(|a| {
        a.commit_category("add", "", "工作");
        a.commit_category("child", "工作", "客户/一组");
        a.commit_category("add", "", "工作台");
        let ids = a.view.order.clone();
        a.mark(&ids[0], false, true);
        a.mark(&ids[1], false, true);
        a.open_ticket_menu(&ids[1], POINT::default());
        a.handle_menu_click("ticket_category", 120.);
        a.handle_submenu_click("favcat:工作/客户/一组");
        let mut settings = a.backend.state.lock().unwrap().settings.clone();
        settings
            .shortcuts
            .insert("group:工作/客户/一组".into(), "Ctrl+Alt+1".into());
        let scoped = global_undo::settings::ShortcutBinding {
            process: "notepad".into(),
            key: "Ctrl+Alt+2".into(),
        };
        settings
            .extra_shortcuts
            .insert("group:工作/客户/一组".into(), vec![scoped.clone()]);
        settings.extra_shortcuts.insert(
            "group:工作台".into(),
            vec![global_undo::settings::ShortcutBinding {
                process: "writer".into(),
                ..scoped.clone()
            }],
        );
        a.save_bindings(settings).unwrap();
        a.handle_shortcut("group:工作", 0).unwrap();
        assert_eq!(a.state.top_tab, "saved");
        assert_eq!(a.view.order.len(), 2);
        a.commit_category("rename", "工作", "归档");
        assert_eq!(a.state.fav_category, "归档");
        assert!(a.favorite_categories().contains(&"工作台".into()));
        let new = "归档/客户/一组";
        assert!(a.favorite_categories().contains(&new.into()));
        assert!(a
            .backend
            .state
            .lock()
            .unwrap()
            .settings
            .shortcuts
            .contains_key(&format!("group:{new}")));
        assert_eq!(
            a.backend.state.lock().unwrap().settings.extra_shortcuts[&format!("group:{new}")],
            vec![scoped]
        );
        assert_eq!(a.view.order.len(), 2);
        a.commit_category("rename", "归档", "归档/客户");
        assert!(a.favorite_categories().contains(&"归档".into()));
        a.delete_category("归档");
        assert!(a.favorite_categories().contains(&"工作台".into()));
        assert!(a
            .backend
            .state
            .lock()
            .unwrap()
            .settings
            .shortcuts
            .is_empty());
        let remaining = a
            .backend
            .state
            .lock()
            .unwrap()
            .settings
            .extra_shortcuts
            .clone();
        assert_eq!(remaining.len(), 1);
        assert!(remaining.contains_key("group:工作台"));
        assert_eq!(a.view.order.len(), 2);
        assert!(a
            .view
            .items
            .values()
            .all(|v| v.category.is_empty() && v.pinned));
    });
}

#[test]
fn sticky_order_is_independent_of_saving_and_of_the_last_query() {
    with_app(|a| {
        let ids = a.view.order.clone();
        a.open_ticket_menu(&ids[2], POINT::default());
        a.handle_menu_click("ticket_sticky", 110.);
        assert_eq!(a.view.order[0], ids[2]);
        assert!(!a.view.items[&ids[2]].pinned);
        a.switch_tab("all");
        assert_eq!(a.view.order[0], ids[2]);
        a.state.showing_all = true;
        a.reset_and_refresh();
        assert_eq!(a.view.order[0], ids[2]);
        assert_eq!(a.view.order.len(), 3);
        a.on_edit_text_changed(EditKind::Search, "正文:青山".into());
        assert_eq!(a.view.order.len(), 1);
        a.handle_shortcut("index:0", 0).unwrap();
        assert_eq!(a.last_paste.as_ref().unwrap().text, "Third");
        a.handle_shortcut(&format!("item:{}", ids[1]), 0).unwrap();
        assert_eq!(a.last_paste.as_ref().unwrap().text, "第二条 🌿");
        a.state.locked = true;
        let pastes = a.paste_count;
        assert!(a.handle_shortcut("index:0", 0).is_err());
        assert_eq!(a.paste_count, pastes);
    });
}

#[test]
fn editing_description_preserves_formats_but_replacing_text_clears_them() {
    with_app(|a| {
        let fmt = Arc::new(core::ClipFormats {
            rtf: br"{\rtf1\ansi Example}".to_vec(),
            ..Default::default()
        });
        a.backend
            .state
            .lock()
            .unwrap()
            .engine
            .record_clipboard_formats("Example", "Rich", core::now(), Some(fmt.clone()))
            .unwrap();
        a.backend.refresh_demo_history();
        a.reset_and_refresh();
        let id = a.view.order[0].clone();
        for (text, expected) in [("Example", Some(fmt)), ("新内容", None)] {
            a.backend.command(Command::EditTicket {
                id: Some(id.clone()),
                text: text.into(),
                label: "订单 009".into(),
                category: None,
            });
            a.on_edit_text_changed(EditKind::Search, "描述:正则:^订单 [0-9]+$".into());
            a.refresh(true);
            assert_eq!(a.view.order.as_slice(), std::slice::from_ref(&id));
            let item = &a.view.items[&id];
            assert_eq!(item.snapshot.formats, expected);
            assert_eq!(item.snapshot.text.as_ref(), text);
        }
        a.backend.command(Command::EditTicket {
            id: None,
            label: "备用".into(),
            text: "新建草稿".into(),
            category: Some(DEFAULT_FAVORITE_CATEGORY.into()),
        });
        a.handle_shortcut("open_saved", 0).unwrap();
        assert_eq!(a.view.order.len(), 1);
        assert_eq!(
            a.view.items[&a.view.order[0]].snapshot.text.as_ref(),
            "新建草稿"
        );
    });
}

#[test]
fn image_join_retains_rgba_orientation_and_order_and_file_list_retains_paths() {
    with_app(|a| {
        a.backend.clear_demo();
        let now = core::now();
        let rgba = [255u8, 0, 0, 255, 0, 255, 0, 160];
        {
            let mut s = a.backend.state.lock().unwrap();
            for (i, px) in rgba.as_chunks::<4>().0.iter().enumerate() {
                let png = clip::encode_rgba_png(1, 1, px).unwrap();
                let sha256 = clip::sha256_hex(&png);
                core::image_store::save_dpapi(&s.dir, &sha256, &png).unwrap();
                let meta = ImageMeta {
                    sha256,
                    width: 1,
                    height: 1,
                    byte_size: png.len() as u32,
                    format: "PNG".into(),
                    source_path: String::new(),
                };
                s.engine
                    .record_clipboard_image(meta, "图像", "合成", now - i as i64)
                    .unwrap();
            }
        }
        a.backend.refresh_demo_history();
        a.reset_and_refresh();
        a.handle_key(0x41, true, false, false, false);
        for (op, w, h) in [("special_horizontal", 2, 1), ("special_vertical", 1, 2)] {
            let BufferPayload::Image { png, .. } = a.take_selection(op).unwrap() else {
                panic!()
            };
            assert_eq!(
                clip::decode_png_rgba(&png, 2).unwrap(),
                (w, h, rgba.to_vec())
            );
        }
        a.backend.clear_demo();
        let files = [r"C:\测试\甲.txt", r"C:\测试\乙.txt"];
        for (i, name) in files.iter().enumerate() {
            let formats = Arc::new(core::ClipFormats {
                files: vec![name.to_string()],
                ..Default::default()
            });
            a.backend
                .state
                .lock()
                .unwrap()
                .engine
                .record_clipboard_formats(name, "文件", now - i as i64, Some(formats))
                .unwrap();
        }
        a.backend.refresh_demo_history();
        a.reset_and_refresh();
        a.handle_key(0x41, true, false, false, false);
        let BufferPayload::Text {
            formats: Some(f), ..
        } = a.take_selection("paste").unwrap()
        else {
            panic!()
        };
        assert_eq!(f.files, files);
    });
}

#[test]
fn reconstructed_selection_exports_real_versions_once() {
    with_app(|a| {
        let ids = a.view.order.clone();
        let mut merged = (*a.view.items[&ids[0]]).clone();
        merged.members = ids[..2]
            .iter()
            .map(|id| a.view.items[id].as_ref().clone())
            .collect();
        let key = format!("merged:{}", ids[0]);
        merged.snapshot.id = key.clone();
        a.view.order.insert(0, key.clone());
        a.view.items.insert(key.clone(), Arc::new(merged));
        a.view.marked.extend([key, ids[1].clone()]);
        assert_eq!(a.selected_version_ids(), ids[..2]);
    });
}

fn menu_row_center(app: &App, key: &str) -> f32 {
    let items = &app.menu_state.items;
    let index = items.iter().position(|row| row.key == key).unwrap();
    menu_row_y_at(items, index) + theme::MENU_ROW_HEIGHT / 2.0
}

#[test]
fn shortcut_settings_is_directly_above_position_and_opens_from_the_main_menu() {
    with_app(|a| {
        a.open_settings_menu(POINT { x: 80, y: 80 });
        let items = &a.menu_state.items;
        let index = items.iter().position(|i| i.key == "keys").unwrap();
        assert_eq!(items[index].label, "设置快捷键…");
        assert_eq!(items[index + 1].key, "sub_position");
        assert_eq!(items.iter().filter(|i| i.key == "keys").count(), 1);
        assert!(!a
            .operation_rows(&SubmenuKind::Tools)
            .1
            .iter()
            .any(|i| i.key == "keys"));
        let y = menu_row_center(a, "keys");
        a.on_menu_pointer_down(false, 70.0, y);
        a.on_menu_pointer_up(false, 70.0, y);
        assert!(a.menu_open.is_none() && a.submenu_open.is_none());
    });
}

#[test]
fn submenu_hover_switches_immediately_on_settings_and_tickets() {
    with_app(|a| {
        let anchor = POINT { x: 80, y: 80 };
        a.open_settings_menu(anchor);
        // Exercise native timing without a host or clipboard. The former
        // headless fast path fired pending switches synchronously.
        a.headless = false;
        for (key, kind) in [
            ("sub_position", SubmenuKind::PopupPosition),
            ("sub_limit", SubmenuKind::Limit),
            ("sub_vault", SubmenuKind::Vault),
            ("sub_data", SubmenuKind::Data),
            ("sub_tools", SubmenuKind::Tools),
        ] {
            let y = menu_row_center(a, key);
            a.on_menu_pointer_move(false, 110.0, y);
            assert_eq!(a.submenu_open, Some(kind), "{key}");
            assert!(a.pending_submenu.is_none());
        }
        a.headless = true;
        let clear_y = menu_row_center(a, "sub_clear");
        a.on_menu_pointer_move(false, 110.0, clear_y);
        assert!(a.submenu_open.is_none());
        a.handle_menu_click("sub_clear", clear_y);
        a.on_menu_pointer_move(false, 110.0, menu_row_center(a, "sub_data"));
        assert_eq!(a.submenu_open, Some(SubmenuKind::ClearConfirm));
        assert!(a.pending_submenu.is_none());

        let ticket = a.view.order[0].clone();
        a.open_ticket_menu(&ticket, anchor);
        a.headless = false;
        for (key, kind) in [
            ("ticket_special", SubmenuKind::PasteOptions),
            ("ticket_category", SubmenuKind::FavCategory),
            ("ticket_tools", SubmenuKind::TicketTools),
        ] {
            a.on_menu_pointer_move(false, 110.0, menu_row_center(a, key));
            assert_eq!(a.submenu_open, Some(kind), "{key}");
            assert!(a.pending_submenu.is_none());
        }
        a.headless = true;
    });
}

#[test]
fn submenu_hover_protects_only_the_path_to_the_open_child() {
    with_app(|a| {
        for (anchor_x, towards_child) in [(80, 172.0), (1800, 52.0)] {
            a.open_settings_menu(POINT { x: anchor_x, y: 80 });
            let data = menu_row_center(a, "sub_data");
            let tools = menu_row_center(a, "sub_tools");
            let cross = |a: &mut App| {
                a.on_menu_pointer_move(false, 112.0, data);
                a.on_menu_pointer_move(false, towards_child, tools);
                assert_eq!(a.submenu_open, Some(SubmenuKind::Data));
                assert_eq!(
                    a.pending_submenu.as_ref().unwrap().0,
                    Some(SubmenuKind::Tools)
                );
            };
            cross(a);
            a.on_menu_pointer_move(true, 60.0, 54.0);
            a.on_submenu_timer_fired();
            assert_eq!(a.submenu_open, Some(SubmenuKind::Data));
            cross(a);
            a.on_menu_pointer_leave(false);
            a.on_submenu_timer_fired();
            assert_eq!(a.submenu_open, Some(SubmenuKind::Data));
            cross(a);
            a.handle_menu_key(VK_DOWN.0 as u32);
            a.on_submenu_timer_fired();
            assert_eq!(a.submenu_open, Some(SubmenuKind::Data));
            cross(a);
            a.on_menu_pointer_move(false, 112.0, tools);
            assert_eq!(a.submenu_open, Some(SubmenuKind::Tools));
            assert!(a.pending_submenu.is_none());
            a.on_menu_pointer_move(false, 112.0, data);
            a.on_menu_pointer_move(false, towards_child, data);
            a.on_menu_pointer_move(false, towards_child, tools);
            assert_eq!(a.submenu_open, Some(SubmenuKind::Tools));
            cross(a);
            a.on_submenu_timer_fired();
            assert_eq!(a.submenu_open, Some(SubmenuKind::Tools));
        }
    });
}

#[test]
fn submenu_pointer_wedge_protects_diagonal_navigation_on_both_sides() {
    for side in [1, -1] {
        let start = POINT { x: 300, y: 120 };
        let child = RECT {
            left: if side == 1 { 400 } else { 40 },
            top: 70,
            right: if side == 1 { 560 } else { 200 },
            bottom: 340,
        };
        assert!(aiming_at_submenu(
            start,
            POINT {
                x: 300 + side * 60,
                y: 200
            },
            child
        ));
        assert!(!aiming_at_submenu(
            start,
            POINT {
                x: 300 + side * 3,
                y: 164
            },
            child
        ));
        assert!(!aiming_at_submenu(
            start,
            POINT {
                x: 300 - side * 10,
                y: 121
            },
            child
        ));
    }
}

#[test]
fn preferences_change_visual_theme_and_preview_size_without_reordering() {
    with_app(|a| {
        let ids = a.view.order.clone();
        let before = a.state.list_total_h;
        let mut s = a.backend.state.lock().unwrap().settings.clone();
        s.theme = "dark".into();
        s.preview_lines = 5;
        s.opacity = 70;
        a.set_preferences(s).unwrap();
        a.apply_preferences();
        a.refresh(true);
        assert!(a.state.dark && a.menu_state.dark && a.submenu_state.dark);
        assert!(a.state.list_total_h > before);
        assert_eq!(a.view.order, ids);
        assert!(a
            .state
            .rows
            .iter()
            .filter(|r| !r.header)
            .all(|r| r.preview_lines == 5));
        let s = a.backend.state.lock().unwrap();
        let reopened = global_undo::settings::Settings::load(&s.dir, false).unwrap();
        assert_eq!((reopened.opacity, reopened.preview_lines), (70, 5));
    });
}
