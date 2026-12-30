//! Isolated, deterministic draft replays. Only the test's own hidden Edit controls are touched.
use global_undo::{
    backend::History,
    core::{
        self, engine::Engine, session::Session, store::Store, Field, KIND_DELETION, KIND_INPUT,
    },
    platform::desktop,
};
use std::{fs, os::windows::process::CommandExt, path::PathBuf, process, sync::Arc};
use unicode_segmentation::UnicodeSegmentation;
use windows::{
    core::{w, PCWSTR},
    Win32::{Foundation::HWND, UI::WindowsAndMessaging::*},
};

struct Draft {
    edit: HWND,
    field: Field,
    session: Session,
}

impl Draft {
    fn new(key: &str) -> Self {
        let edit = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE,
                w!("Edit"),
                w!(""),
                WS_POPUP | WINDOW_STYLE(ES_MULTILINE as u32),
                0,
                0,
                300,
                80,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        };
        assert!(!unsafe { IsWindowVisible(edit) }.as_bool());
        let field = Field {
            key: key.into(),
            app: "draft-fixture".into(),
            ..Default::default()
        };
        Self {
            edit,
            field,
            session: Session::new(""),
        }
    }

    fn set(&self, text: &str) {
        let wide = desktop::wide(text);
        unsafe { SetWindowTextW(self.edit, PCWSTR(wide.as_ptr())).unwrap() };
    }

    fn observe(&mut self, engine: &mut Engine, text: &str, ms: u64, composing: bool) {
        self.set(text);
        let read = desktop::read_native(desktop::value(self.edit), process::id()).unwrap();
        assert_eq!(read, text);
        let outcome = self.session.observe(&read, composing, ms);
        engine.observe(&self.field, outcome, core::now()).unwrap();
    }

    fn has(&self, history: &History, kind: u8, text: &str) -> bool {
        history.ranked.iter().any(|r| {
            // A full input followed by a clear shares a copy target. Both source
            // events must still be present on the same full-text ticket.
            r.item.field_key == self.field.key
                && r.item.snapshot.text.as_ref() == text
                && (r.item.snapshot.kind == kind
                    || r.item.members.iter().any(|m| {
                        m.field_key == self.field.key
                            && m.snapshot.kind == kind
                            && m.snapshot.text.as_ref() == text
                    }))
        })
    }
}

impl Drop for Draft {
    fn drop(&mut self) {
        unsafe { DestroyWindow(self.edit).unwrap() };
    }
}

fn ticket_list(store: &Store) -> History {
    let items = core::history_from(store.chains.values().map(Arc::as_ref));
    History::new(items.into(), core::now())
}

#[test]
fn draft_recovery_by_sampling_point() {
    let dir = std::env::temp_dir().join(format!("draft-samples-{}", core::id()));
    let path = dir.join("records.dat");
    let mut engine = Engine::new(Store::open(&path).unwrap());
    let samples = [
        "好",
        "周三下午再联系",
        "Hello, 世界!",
        "👩‍💻👍🏽",
        "Cafe\u{301}",
        "前排\r\n第二行",
        "  左右有空格  ",
        "支付模块 v2\t待复核",
    ];
    for scenario in [
        "逐字输入",
        "中段误删",
        "组合提交",
        "切换输入框",
        "仅读到前缀",
        "两次读取间清空",
    ] {
        let (mut recorded, mut restored) = (0, 0);
        for (n, part) in samples.iter().enumerate() {
            let mut draft = Draft::new(&format!("{scenario}-{n}"));
            let prefix = format!("稿件{n}【");
            let full = format!("{prefix}{part}】");
            let mut ms = 100;
            match scenario {
                "逐字输入" => {
                    for (i, g) in full.grapheme_indices(true) {
                        ms += 30;
                        draft.observe(&mut engine, &full[..i + g.len()], ms, false);
                    }
                }
                "组合提交" => {
                    for candidate in ["ni", "nihao"] {
                        ms += 40;
                        draft.observe(&mut engine, candidate, ms, true);
                        assert!(draft.session.current.is_empty() && draft.session.undo.is_empty());
                        assert!(engine
                            .store
                            .chains
                            .values()
                            .all(|c| c.field_key != draft.field.key));
                    }
                    ms += 40;
                    draft.observe(&mut engine, &full, ms, false);
                }
                "切换输入框" => {
                    draft.observe(&mut engine, &full, ms, false);
                    draft.session.break_group();
                    let mut other = Draft::new(&format!("other-{n}"));
                    other.observe(&mut engine, "另一个输入框", ms + 20, false);
                    other.session.break_group();
                    ms += 40;
                }
                "中段误删" => draft.observe(&mut engine, &full, ms, false),
                "仅读到前缀" => {
                    draft.observe(&mut engine, &prefix, ms, false);
                    draft.set(&full);
                }
                "两次读取间清空" => {
                    draft.observe(&mut engine, "", ms, false);
                    draft.set(&full);
                }
                _ => unreachable!(),
            }
            recorded += usize::from(draft.has(&ticket_list(&engine.store), KIND_INPUT, &full));
            let partial = scenario == "中段误删";
            let remaining = if partial {
                format!("{prefix}】")
            } else {
                String::new()
            };
            draft.observe(&mut engine, &remaining, ms + 10, false);
            // No manual flush. A deletion must be durable immediately, even without a clean shutdown.
            let reopened = ticket_list(&Store::open(&path).unwrap());
            let removed = if partial { *part } else { &full };
            restored += usize::from(draft.has(&reopened, KIND_DELETION, removed));
            match scenario {
                "两次读取间清空" => {
                    assert!(reopened
                        .items
                        .iter()
                        .all(|item| item.field_key != draft.field.key));
                    assert!(draft.session.undo.is_empty());
                }
                "仅读到前缀" => {
                    assert!(draft.has(&reopened, KIND_INPUT, &prefix));
                    assert!(draft.has(&reopened, KIND_DELETION, &prefix));
                    assert_eq!(draft.session.undo.peek("").unwrap().before, prefix);
                }
                _ => {
                    assert!(draft.has(&reopened, KIND_INPUT, &full));
                    assert_eq!(draft.session.undo.peek(&remaining).unwrap().before, full);
                }
            }
        }
        let n = samples.len();
        println!("{scenario}，完整记录 {recorded}/{n}，完整恢复 {restored}/{n}");
        let expected = if matches!(scenario, "仅读到前缀" | "两次读取间清空") {
            0
        } else {
            n
        };
        assert_eq!((recorded, restored), (expected, expected), "{scenario}");
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn draft_after_a_clear_does_not_erase_the_previous_short_message() {
    let dir = std::env::temp_dir().join(format!("draft-clear-{}", core::id()));
    let path = dir.join("records.dat");
    let mut engine = Engine::new(Store::open(&path).unwrap());
    let mut missing = vec![];
    let mut total = 0;
    for first in [
        "好",
        "好的",
        "ok",
        "明天见👋",
        "一二三四五六七八九十甲乙",
        "一二三四五六七八九十甲乙丙",
        "甲\r\n乙",
    ] {
        for delay in [50, 500, 4_000, 4_001] {
            total += 1;
            let mut input = Draft::new(&format!("short-{total}"));
            input.observe(&mut engine, first, 100, false);
            input.observe(&mut engine, "", 200, false);
            let cleared = ticket_list(&Store::open(&path).unwrap());
            assert!(
                input.has(&cleared, KIND_INPUT, first) && input.has(&cleared, KIND_DELETION, first)
            );
            input.observe(&mut engine, "我知道了", 200 + delay, false);
            engine.store.flush().unwrap();
            let reopened = ticket_list(&Store::open(&path).unwrap());
            assert!(input.has(&reopened, KIND_INPUT, "我知道了"));
            if !input.has(&reopened, KIND_INPUT, first)
                || !input.has(&reopened, KIND_DELETION, first)
            {
                missing.push((first, delay));
            }
        }
    }
    println!(
        "连发短句，首句输入及删除记录均保留 {}/{total}",
        total - missing.len()
    );
    assert!(missing.is_empty(), "清空后再输入导致首句消失 {missing:?}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn draft_whole_replacement_when_the_empty_frame_is_missed() {
    let dir = std::env::temp_dir().join(format!("draft-replace-{}", core::id()));
    let path = dir.join("records.dat");
    let mut engine = Engine::new(Store::open(&path).unwrap());
    let pairs = [
        ("好的", "收到"),
        ("明天见", "已经出发了"),
        ("yes", "no"),
        ("👋", "到家了"),
    ];
    let mut saved = 0;
    for (n, (first, second)) in pairs.into_iter().enumerate() {
        let mut draft = Draft::new(&format!("replace-{n}"));
        draft.observe(&mut engine, first, 100, false);
        engine.store.flush().unwrap();
        draft.set(""); // The input was cleared, but the next read sees only the new text.
        draft.observe(&mut engine, second, 600, false);
        engine.store.flush().unwrap();
        let reopened = ticket_list(&Store::open(&path).unwrap());
        assert!(draft.has(&reopened, KIND_INPUT, second));
        saved += usize::from(
            draft.has(&reopened, KIND_INPUT, first) && draft.has(&reopened, KIND_DELETION, first),
        );
    }
    println!("错过空白帧的整段替换，首句仍可找回 {saved}/{}", pairs.len());
    assert_eq!(saved, pairs.len());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn saved_document_versions_recover_middle_deletion_once_after_reopen() {
    // Replay the two plain-text versions from the WPS DOCX run. Office can
    // report several filesystem events for one save, all with the same text.
    let dir = std::env::temp_dir().join(format!("saved-versions-{}", core::id()));
    let path = dir.join("records.dat");
    let field = Field {
        key: "test-document".into(),
        app: "wps".into(),
        ..Default::default()
    };
    let removed = "测".repeat(1200);
    let first = format!("GU草稿一段{removed}GU草稿尾部123");
    let last = "GU草稿一段GU草稿尾部123";
    {
        let mut engine = Engine::new(Store::open(&path).unwrap());
        let mut session = Session::new(&first);
        for ms in [1800, 1810, 1820, 1840, 1930] {
            engine
                .observe(&field, session.observe(last, false, ms), core::now())
                .unwrap();
        }
        engine.store.flush().unwrap();
    }
    let history = ticket_list(&Store::open(&path).unwrap());
    let deletions: Vec<_> = history
        .items
        .iter()
        .filter(|item| item.field_key == field.key && item.snapshot.kind == KIND_DELETION)
        .map(|item| item.snapshot.text.as_ref())
        .collect();
    assert_eq!(deletions, [removed.as_str()]);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn draft_partial_correction_still_merges() {
    let mut engine = Engine::new(Store::in_memory(Default::default()));
    let mut input = Draft::new("correction");
    for (ms, text) in [(100, "明天道"), (200, "明天"), (300, "明天到")] {
        input.observe(&mut engine, text, ms, false);
    }
    let history = ticket_list(&engine.store);
    assert!(input.has(&history, KIND_INPUT, "明天到"));
    assert_eq!(history.items.len(), 1);
    assert_eq!(history.ranked.len(), 1);
    assert!(history.ranked[0]
        .item
        .members
        .iter()
        .any(|m| m.snapshot.text.as_ref() == "明天道"));
}

#[test]
fn draft_multi_word_and_punctuated_corrections_merge_cleanly_while_coalescing_burst_pieces() {
    let dir = std::env::temp_dir().join(format!("draft-multi-fix-{}", core::id()));
    let path = dir.join("records.dat");
    let mut engine = Engine::new(Store::open(&path).unwrap());

    // 1. Multi-character CJK phrase + trailing punctuation backspaced step-by-step, then rewritten & continued.
    let mut zh = Draft::new("zh-multi");
    for (ms, text) in [
        (100, "今天下午我们去人民公园，"),
        (300, "今天下午我们去人民公园"),
        (420, "今天下午我们去人民"),
        (560, "今天下午我们去"),
        (1200, "今天下午我们去海边吹吹风，顺便吃晚饭"),
    ] {
        zh.observe(&mut engine, text, ms, false);
    }

    // 2. Leading punctuation + 4 chars deleted together, then punctuation retyped before replacement words.
    let mut lead = Draft::new("zh-leading-punct");
    for (ms, text) in [
        (100, "你好，明天天起"),
        (300, "你好"),
        (500, "你好，"),
        (800, "你好，明天天气真不错"),
    ] {
        lead.observe(&mut engine, text, ms, false);
    }

    // 3. Compact multi-edit phrase replacement sharing an inner character ("在接在厉" -> "再接再厉").
    let mut idiom = Draft::new("zh-idiom");
    for (ms, text) in [
        (100, "我们要在接在厉继续努力"),
        (450, "我们要再接再厉继续努力"),
    ] {
        idiom.observe(&mut engine, text, ms, false);
    }

    // 4. English multi-letter word + trailing space backspaced key-by-key and retyped key-by-key,
    // plus mid-sentence non-composing pinyin replacement after multi-char backspace.
    let mut en = Draft::new("en-multi");
    let mut ms = 100u64;
    en.observe(&mut engine, "hello beautiful wrold ", ms, false);
    for text in [
        "hello beautiful wrold",
        "hello beautiful wrol",
        "hello beautiful wro",
        "hello beautiful wr",
        "hello beautiful w",
        "hello beautiful ",
        "hello beautiful w",
        "hello beautiful wo",
        "hello beautiful wor",
        "hello beautiful worl",
        "hello beautiful world!",
    ] {
        ms += 80;
        en.observe(&mut engine, text, ms, false);
    }

    let mut mid_ime = Draft::new("zh-mid-ime");
    let f_ime = mid_ime.field.clone();
    for (t, text, typed) in [
        (100u64, "今天下午我们去人民公园开会", false),
        (300, "今天下午我们去开会", true),
        (500, "今天下午我们去h开会", true),
        (580, "今天下午我们去ha开会", true),
        (660, "今天下午我们去hai开会", true),
        (900, "今天下午我们去海边开会", false),
    ] {
        mid_ime.set(text);
        let out = mid_ime.session.observe_with_typing(text, false, t, typed);
        engine.observe(&f_ime, out, core::now()).unwrap();
    }

    // 5. Segmented deletion: selection delete followed by >2.5s pause and rapid single-grapheme backspaces (with emoji)
    // must coalesce the second burst into ONE piece instead of 1-char spam.
    let mut burst = Draft::new("del-burst");
    for (t, text) in [
        (100u64, "保留前缀第一段😀甲乙丙第二段"),
        (300, "保留前缀第一段😀甲乙丙"),
        (3200, "保留前缀第一段😀甲乙"),
        (3260, "保留前缀第一段😀甲"),
        (3320, "保留前缀第一段😀"),
        (3380, "保留前缀第一段"),
    ] {
        burst.observe(&mut engine, text, t, false);
    }

    engine.store.flush().unwrap();
    let reopened = ticket_list(&Store::open(&path).unwrap());

    for (key, final_text, orig_member) in [
        (
            "zh-multi",
            "今天下午我们去海边吹吹风，顺便吃晚饭",
            "今天下午我们去人民公园，",
        ),
        ("zh-leading-punct", "你好，明天天气真不错", "你好，明天天起"),
        (
            "zh-idiom",
            "我们要再接再厉继续努力",
            "我们要在接在厉继续努力",
        ),
        (
            "en-multi",
            "hello beautiful world!",
            "hello beautiful wrold ",
        ),
        (
            "zh-mid-ime",
            "今天下午我们去海边开会",
            "今天下午我们去人民公园开会",
        ),
    ] {
        let field_rows: Vec<_> = reopened
            .ranked
            .iter()
            .filter(|r| r.item.field_key == key)
            .collect();
        assert_eq!(
            field_rows.len(),
            1,
            "field {key} should have 1 clean ticket, got: {:?}",
            field_rows
                .iter()
                .map(|r| (r.item.snapshot.kind, r.item.snapshot.text.as_ref()))
                .collect::<Vec<_>>()
        );
        assert_eq!(field_rows[0].item.snapshot.text.as_ref(), final_text);
        assert!(
            field_rows[0]
                .item
                .members
                .iter()
                .any(|m| m.snapshot.text.as_ref() == orig_member),
            "field {key} must preserve pre-correction draft {orig_member} in members"
        );
    }

    let burst_del = reopened
        .ranked
        .iter()
        .find(|r| r.item.field_key == "del-burst" && r.item.snapshot.kind == KIND_DELETION)
        .unwrap();
    assert_eq!(burst_del.item.snapshot.text.as_ref(), "😀甲乙丙第二段");
    let sub_pieces: Vec<_> = burst_del
        .item
        .members
        .iter()
        .filter(|m| m.snapshot.id != burst_del.item.snapshot.id)
        .map(|m| m.snapshot.text.as_ref())
        .collect();
    assert_eq!(
        sub_pieces.len(),
        2,
        "rapid backspace burst must coalesce into 1 piece, got {sub_pieces:?}"
    );
    assert!(
        sub_pieces.contains(&"第二段") && sub_pieces.contains(&"😀甲乙丙"),
        "got {sub_pieces:?}"
    );

    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn draft_correction_keeps_original_and_does_not_change_a_favorite() {
    let dir = std::env::temp_dir().join(format!("draft-original-{}", core::id()));
    let path = dir.join("records.dat");
    let mut engine = Engine::new(Store::open(&path).unwrap());
    let mut draft = Draft::new("typed");
    for (ms, text) in [(100, "明天道"), (250, "明天到"), (51_000, "明天到公司")] {
        draft.observe(&mut engine, text, ms, false);
    }
    engine.store.flush().unwrap();
    let history = ticket_list(&Store::open(&path).unwrap());
    assert_eq!(history.ranked.len(), 1);
    let corrected = &history.ranked[0].item;
    assert_eq!(corrected.snapshot.text.as_ref(), "明天到公司");
    assert!(corrected
        .members
        .iter()
        .any(|m| m.snapshot.text.as_ref() == "明天道"));
    assert!(engine.set_pinned(corrected.chain.as_str(), true, core::now()));
    draft.observe(&mut engine, "明天到公司开会", 55_000, false);
    engine.store.flush().unwrap();
    let history = ticket_list(&Store::open(&path).unwrap());
    assert_eq!(history.saved.len(), 1);
    assert_eq!(history.saved[0].snapshot.text.as_ref(), "明天到公司");
    assert!(draft.has(&history, KIND_INPUT, "明天到公司开会"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn draft_separate_deletion_ranges_do_not_bridge_new_text() {
    let mut session = Session::new("甲乙丙丁");
    session.observe("甲丙丁", false, 100);
    session.observe("甲丙丁戊", false, 200);
    let next = session.observe("甲丁戊", false, 400);
    assert_eq!(next.deletions[0].text, "丙");
    assert!(next.merged_deletions.is_empty());

    let mut engine = Engine::new(Store::in_memory(Default::default()));
    let mut draft = Draft::new("bridge");
    for (ms, text) in [
        (100, "甲乙丙丁戊"),
        (300, "甲丙丁戊"),
        (500, "甲丙戊"),
        (900, "甲戊"),
    ] {
        draft.observe(&mut engine, text, ms, false);
    }
    let h = ticket_list(&engine.store);
    let joined = h
        .ranked
        .iter()
        .find(|r| r.item.snapshot.kind == KIND_DELETION)
        .unwrap();
    assert_eq!(joined.item.snapshot.text.as_ref(), "乙丙丁");
    for piece in ["乙", "丙", "丁"] {
        assert!(joined
            .item
            .members
            .iter()
            .any(|m| m.snapshot.text.as_ref() == piece));
    }
}

#[test]
fn draft_rewrites_and_slow_corrections_keep_complete_versions() {
    let dir = std::env::temp_dir().join(format!("draft-changes-{}", core::id()));
    let path = dir.join("records.dat");
    let mut engine = Engine::new(Store::open(&path).unwrap());
    for (i, (first, middle, last)) in [
        ("明天去", None, "今天来"),
        ("早上八点见，下午三点走", None, "上午十点见，晚上六点走"),
        ("金额1000元", None, "金额9000元"),
        ("昨天", None, "昨晚已经把文件发出去了"),
        (
            "先确认此处的原始方案",
            Some("先确认方案"),
            "先确认这次修改后的方案",
        ),
        ("明天道", Some("明天"), "明天到"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut draft = Draft::new(&format!("rewrite-{i}"));
        draft.observe(&mut engine, first, 100, false);
        if let Some(m) = middle {
            draft.observe(&mut engine, m, 200, false);
        }
        let at = if middle.is_some() { 50_000 } else { 500 };
        draft.observe(&mut engine, last, at, false);
        draft.observe(&mut engine, "", at + 50, false);
        draft.observe(&mut engine, "下一句", at + 100, false);
        engine.store.flush().unwrap();
        let h = ticket_list(&Store::open(&path).unwrap());
        for expected in [first, last, "下一句"] {
            assert!(
                h.items.iter().any(|r| r.field_key == draft.field.key
                    && r.snapshot.kind == KIND_INPUT
                    && r.snapshot.text.as_ref() == expected),
                "没有完整输入 {expected}"
            );
        }
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn draft_slow_edits_fold_into_the_last_complete_version_across_noon_and_clear() {
    let dir = std::env::temp_dir().join(format!("draft-slow-{}", core::id()));
    let path = dir.join("records.dat");
    let field = Field {
        key: "slow-editor".into(),
        app: "editor".into(),
        ..Default::default()
    };
    let mut engine = Engine::new(Store::open(&path).unwrap());
    let mut session = Session::new("");
    let start = chrono::Local::now()
        .date_naive()
        .and_hms_opt(11, 59, 50)
        .unwrap()
        .and_local_timezone(chrono::Local)
        .single()
        .unwrap();
    let at =
        |ms: i64| (start.timestamp_millis() + ms) * core::TICKS_PER_MS + 621_355_968_000_000_000;
    let first = "明天我们在图书馆门口碰面";
    let revised = "明天我们在食堂门口碰面";
    let last = "明天我们在食堂门口见面，记得带伞";
    let next = "明天我们在食堂门口见面，记得带伞和水";
    for (ms, text) in [
        (0, first),
        (12_000, "明天我们在门口碰面"),
        (22_000, revised),
        (45_000, "明天我们在食堂门口见面"),
        (46_000, last),
        (47_000, ""),
        (48_000, next),
    ] {
        engine
            .observe(&field, session.observe(text, false, ms as u64), at(ms))
            .unwrap();
        if ms == 46_000 || ms == 48_000 {
            engine.store.flush().unwrap();
            let reopened = Store::open(&path).unwrap();
            let raw = core::history_from(reopened.chains.values().map(Arc::as_ref));
            let h = History::new(raw.into(), at(ms));
            assert_eq!(h.groups.len(), 1);
            for rows in [
                h.ranked.iter().map(|r| &r.item).collect::<Vec<_>>(),
                h.groups[0].rows.iter().map(Arc::as_ref).collect(),
            ] {
                let expected = if ms == 46_000 {
                    vec![last]
                } else {
                    vec![next, last]
                };
                assert_eq!(
                    rows.iter()
                        .map(|r| r.snapshot.text.as_ref())
                        .collect::<Vec<_>>(),
                    expected
                );
                let ticket = rows.last().unwrap();
                let originals = core::ranking::visible_members(ticket);
                for text in [first, "图书馆", revised, "碰"] {
                    assert!(
                        originals.iter().any(|m| m.snapshot.text.as_ref() == text),
                        "缺失原文 {text}"
                    );
                }
                assert!(h
                    .items
                    .iter()
                    .all(|raw| rows.iter().any(|r| r.snapshot.id == raw.snapshot.id
                        || r.members.iter().any(|m| m.snapshot.id == raw.snapshot.id))));
            }
        }
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn draft_resumed_from_baseline_replays_local_edits() {
    let field = Field {
        key: "resume".into(),
        app: "editor".into(),
        ..Default::default()
    };
    let now = core::now();
    let mut engine = Engine::new(Store::in_memory(Default::default()));
    let original = "一起去北门看展览";
    let mut session = Session::new(original);
    engine.baseline(&field, original, now);
    for (ms, text) in [(15_000, "一起去南门看展览"), (25_000, "一起去南门看展览吧")]
    {
        engine
            .observe(
                &field,
                session.observe(text, false, ms),
                now + ms as i64 * core::TICKS_PER_MS,
            )
            .unwrap();
    }
    let history = ticket_list(&engine.store);
    assert_eq!(
        history
            .ranked
            .iter()
            .map(|r| r.item.snapshot.text.as_ref())
            .collect::<Vec<_>>(),
        ["一起去南门看展览吧"]
    );
    let ticket = &history.ranked[0].item;
    assert_eq!(ticket.snapshot.kind, KIND_INPUT);
    assert!(core::ranking::visible_members(ticket)
        .iter()
        .any(|m| m.snapshot.text.as_ref() == original));
}

#[test]
fn draft_full_revisions_require_matching_context_and_keep_significant_changes_separate() {
    let now = core::now();
    let item = |id: &str, kind, text: &str, left: &str, right: &str, seconds| {
        let at = now + seconds * core::TICKS_PER_SEC;
        core::Item {
            chain: id.into(),
            field_key: "editor:message".into(),
            snapshot: core::Snapshot {
                id: id.into(),
                app: "editor".into(),
                kind,
                text: text.into(),
                context_before: left.into(),
                context_after: right.into(),
                created_at: at,
                seen_at: at,
                source_start: -1,
                ..Default::default()
            }
            .into(),
            ..Default::default()
        }
    };
    let old = item("old", KIND_INPUT, "明天一起去北门看展览", "", "", 0);
    let newer = item("new", KIND_INPUT, "今天一起去南门看展览", "", "", 20);
    let a = item("a", KIND_DELETION, "北", "明天一起去", "门看展览", 20);
    let b = item("b", KIND_DELETION, "明", "", "天一起去北门看展览", 20);
    let rows = core::ranking::group(&[newer, a, b, old]);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].snapshot.id, "new");
    assert_eq!(core::ranking::visible_members(&rows[0]).len(), 3);

    for (before, left, deleted, right, after) in [
        (
            "明天一起去北门看展览",
            "昨天一起去",
            "北",
            "门看展览",
            "明天一起去南门看展览",
        ),
        (
            "明天一起去北门看展览",
            "明天一起去",
            "北",
            "门看展览",
            "明天一起去南方度假",
        ),
        (
            "订单结算金额100元",
            "订单结算金额",
            "1",
            "00元",
            "订单结算金额900元",
        ),
        ("请在下午去办事", "请在", "下午", "去办事", "请在３点去办事"),
        (
            "开会前确认旧\r\n地点",
            "开会前确认",
            "旧\r\n",
            "地点",
            "开会前确认集合地点",
        ),
        (
            "开会前确认集合地点和参会人数再出发",
            "开会前确认",
            "集合地点和参会人数",
            "再出发",
            "开会前确认天气再出发",
        ),
        ("我们去图书馆读书", "我们", "去图书馆读书", "", "我们明天见"),
    ] {
        let rows = core::ranking::group(&[
            item("old", KIND_INPUT, before, "", "", 0),
            item("delete", KIND_DELETION, deleted, left, right, 10),
            item("new", KIND_INPUT, after, "", "", 20),
        ]);
        assert_eq!(rows.len(), 3, "{before} -> {after}");
    }
    for (before, after, seconds, count) in [
        ("一起去门口看展览", "一起去南门口看展览", 20, 1),
        ("订单结算金额100元", "订单结算金额1000元", 20, 2),
        ("明天一起去北门看展览", "明天一起去北门看展览吧", 901, 2),
    ] {
        let rows = core::ranking::group(&[
            item("old", KIND_INPUT, before, "", "", 0),
            item("new", KIND_INPUT, after, "", "", seconds),
        ]);
        assert_eq!(rows.len(), count, "{before} -> {after}");
    }
}

#[test]
fn draft_segmented_clear_expands_originals_after_reopen() {
    let dir = std::env::temp_dir().join(format!("draft-parts-{}", core::id()));
    let path = dir.join("records.dat");
    let mut engine = Engine::new(Store::open(&path).unwrap());
    let mut draft = Draft::new("segmented");
    for (ms, text) in [
        (100, "原稿前半和后半"),
        (300, "原稿前半"),
        (3244, ""),
        (3300, "新稿"),
    ] {
        draft.observe(&mut engine, text, ms, false);
    }
    engine.store.flush().unwrap();
    let reopened = ticket_list(&Store::open(&path).unwrap());
    let rows = &reopened.ranked;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].item.snapshot.text.as_ref(), "新稿");
    let full = &rows[1].item;
    assert_eq!(full.snapshot.text.as_ref(), "原稿前半和后半");
    assert_eq!(full.snapshot.kind, KIND_DELETION);
    for piece in ["原稿前半", "和后半"] {
        assert!(full
            .members
            .iter()
            .any(|m| m.snapshot.id != full.snapshot.id && m.snapshot.text.as_ref() == piece));
    }
    assert!(full
        .members
        .iter()
        .any(|m| m.snapshot.kind == KIND_INPUT && m.snapshot.text == full.snapshot.text));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn draft_old_fragments_use_unique_context_without_modifying_raw_records() {
    use core::ranking;
    let now = core::now();
    let part = |id: &str, kind, text: &str, before: &str, after: &str, t: i64| core::Item {
        field_key: "wx:1".into(),
        chain: id.into(),
        snapshot: core::Snapshot {
            id: id.into(),
            kind,
            app: "Weixin".into(),
            field: "编辑".into(),
            text: text.into(),
            context_before: before.into(),
            context_after: after.into(),
            source_start: -1,
            seen_at: now + t * core::TICKS_PER_MS,
            created_at: now + t * core::TICKS_PER_MS,
            ..Default::default()
        }
        .into(),
        ..Default::default()
    };
    let pairs = [
        (
            part("a", KIND_DELETION, "后半", "前半", "", 0),
            part("b", KIND_DELETION, "前半", "", "", 2944),
            "前半后半",
        ),
        (
            part("a", KIND_DELETION, "中", "前", "后", 0),
            part("b", KIND_DELETION, "前后", "", "", 9000),
            "前中后",
        ),
        (
            part("a", KIND_INPUT, "前半", "", "", 0),
            part("b", KIND_INPUT, "后半", "前半", "", 9000),
            "前半后半",
        ),
        (
            part("a", KIND_INPUT, "中后", "", "", 0),
            part("b", KIND_INPUT, "前", "", "中后", 9000),
            "前中后",
        ),
        (
            part("a", KIND_INPUT, "前后", "", "", 0),
            part("b", KIND_INPUT, "中", "前", "后", 9000),
            "前中后",
        ),
        (
            part("a", KIND_DELETION, "尾", &"😀".repeat(12), "", 0),
            part(
                "b",
                KIND_DELETION,
                &format!("甲{}", "😀".repeat(12)),
                "",
                "",
                9000,
            ),
            "甲😀😀😀😀😀😀😀😀😀😀😀😀尾",
        ),
    ];
    for (a, b, want) in pairs {
        let raw = [b, a];
        let before = raw.clone();
        let recs = ranking::recommendations(&raw, now + 10 * core::TICKS_PER_SEC);
        assert_eq!(recs.len(), 1, "{want}");
        let merged = &recs[0].item;
        assert_eq!(merged.snapshot.text.as_ref(), want);
        assert_eq!(merged.snapshot.seen_at, raw[0].snapshot.seen_at);
        assert_eq!(ranking::group(&raw)[0].snapshot.text.as_ref(), want);
        for (item, saved) in raw.iter().zip(&before) {
            assert_eq!(item.snapshot, saved.snapshot);
            assert_ne!(merged.snapshot.id, item.snapshot.id);
            assert!(merged.members.iter().any(|m| m.snapshot == item.snapshot));
        }
    }
    let a = part("a", KIND_DELETION, "后半", "前半", "", 0);
    let b = part("b", KIND_DELETION, "前半", "", "", 2944);
    let mut other = b.clone();
    other.snapshot.app = "Elsewhere".into();
    let mut changed = b.clone();
    changed.snapshot.field = "搜索".into();
    let mut saved = b.clone();
    saved.pinned = true;
    let mut another = b.clone();
    another.snapshot.title = "其他会话".into();
    for separate in [
        other,
        changed,
        saved,
        another,
        part("b", KIND_DELETION, "前半", "", "", 0),
    ] {
        assert_eq!(ranking::group(&[a.clone(), separate]).len(), 2);
    }
    let mut barrier = part("c", KIND_DELETION, "另一次编辑", "", "", 100);
    barrier.recovered = true;
    assert_eq!(ranking::recommendations(&[a, barrier, b], now).len(), 2);
    // Identical 24-unit anchors at many positions cannot prove where to put a word.
    let repeat = "甲".repeat(24);
    let base = part("a", KIND_INPUT, &"甲".repeat(60), "", "", 0);
    let fragment = part("b", KIND_INPUT, "乙", &repeat, &repeat, 200);
    assert_eq!(ranking::group(&[base, fragment]).len(), 2);

    let mut left = part("a", KIND_DELETION, "甲😀", "", "", 0);
    let mut right = part("b", KIND_DELETION, "乙", "", "", 600_000);
    for item in [&mut left, &mut right] {
        item.snapshot.source_id = "same".into();
    }
    left.snapshot.source_start = 0;
    right.snapshot.source_start = 3;
    let by_position = ranking::group(&[left, right]);
    assert_eq!(by_position.len(), 1);
    assert_eq!(by_position[0].snapshot.text.as_ref(), "甲😀乙");
}

#[test]
fn draft_abrupt_exit_at_write_boundaries() {
    const CHILD_DIR: &str = "GLOBALUNDO_DRAFT_EXIT_CHILD";
    const PREFIX: &str = "明天上午";
    const FULL: &str = "明天上午十点出发";
    const EXIT: i32 = 71;
    if let Some(dir) = std::env::var_os(CHILD_DIR) {
        let dir = PathBuf::from(dir);
        fs::create_dir(&dir).unwrap();
        let mut live = Vec::new();
        for stage in ["pending", "flushed", "cleared"] {
            let mut engine = Engine::new(Store::open(dir.join(stage)).unwrap());
            let mut draft = Draft::new(stage);
            draft.observe(&mut engine, PREFIX, 10, false);
            engine.store.flush().unwrap();
            draft.observe(&mut engine, FULL, 100, false);
            assert!(draft.has(&ticket_list(&engine.store), KIND_INPUT, FULL));
            match stage {
                "flushed" => engine.store.flush().unwrap(),
                "cleared" => draft.observe(&mut engine, "", 110, false),
                _ => {}
            }
            live.push((engine, draft));
        }
        // Bypass Rust destructors and normal application shutdown, only in the test child.
        process::exit(EXIT);
    }
    let dir = std::env::temp_dir().join(format!("draft-exit-{}", core::id()));
    let status = process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "draft_abrupt_exit_at_write_boundaries",
            "--nocapture",
        ])
        .env(CHILD_DIR, &dir)
        .creation_flags(0x0800_0000)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(EXIT));
    for stage in ["pending", "flushed", "cleared"] {
        let history = ticket_list(&Store::open(dir.join(stage)).unwrap());
        let draft = Draft::new(stage);
        let complete = draft.has(&history, KIND_INPUT, FULL);
        if stage == "pending" {
            assert!(complete || draft.has(&history, KIND_INPUT, PREFIX));
        } else {
            assert!(complete);
        }
        if stage == "cleared" {
            assert!(draft.has(&history, KIND_DELETION, FULL));
        }
        let label = match stage {
            "pending" => "尾段尚未写盘",
            "flushed" => "全文已写盘",
            "cleared" => "全文已删除",
            _ => unreachable!(),
        };
        println!(
            "{label}时子进程退出，重开后完整稿件 {}/1",
            usize::from(complete)
        );
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn draft_ime_composing_cjk_cleared_on_submit_recovers_full_sentence() {
    let mut engine = Engine::new(Store::in_memory(Default::default()));
    let mut draft = Draft::new("ime-submit-clear");
    // First clause committed after comma pause.
    draft.observe(&mut engine, "批准，开始重建吧，", 100, false);
    // Second clause typed in modern full-sentence IME inline composition, then submitted & cleared before a non-composing frame was observed.
    draft.observe(
        &mut engine,
        "批准，开始重建吧，批准使用子代理加快速度",
        1800,
        true,
    );
    draft.observe(&mut engine, "", 1860, false);

    let history = ticket_list(&engine.store);
    assert!(
        draft.has(
            &history,
            KIND_INPUT,
            "批准，开始重建吧，批准使用子代理加快速度"
        ),
        "full sentence from inline CJK composition must be preserved before submit clear"
    );
    assert!(
        draft.has(
            &history,
            KIND_DELETION,
            "批准，开始重建吧，批准使用子代理加快速度"
        ),
        "full cleared sentence must also be recorded as deletion"
    );

    // Also recover when field clears directly to "" while composing flag is still reported true.
    let mut draft2 = Draft::new("ime-submit-clear-still-composing");
    draft2.observe(&mut engine, "还是有遗漏，", 2000, false);
    draft2.observe(
        &mut engine,
        "还是有遗漏，我刚才发给你的最后一条消息就没记录",
        3200,
        true,
    );
    draft2.observe(&mut engine, "", 3240, true);
    let history2 = ticket_list(&engine.store);
    assert!(
        draft2.has(
            &history2,
            KIND_INPUT,
            "还是有遗漏，我刚才发给你的最后一条消息就没记录"
        ),
        "full sentence cleared while composing=true must still be preserved"
    );
}

#[test]
fn second_stage_synthesis_replays_cross_pause_edits_shattered_batches_and_filters_slider_noise() {
    let mut engine = Engine::new(Store::in_memory(Default::default()));
    let now = core::now();

    // 1. Coincidental 1-2 char overlap across unrelated whole-field replacement must NOT shatter into single-char debris.
    let mut whole = Draft::new("coincidental-overlap");
    whole.observe(
        &mut engine,
        "给新版封面和封面簇增加一个功能，鼠标避让功能。让没有副屏的用户也能更久的放在桌面上。",
        100,
        false,
    );
    whole.session.break_group();
    whole.observe(
        &mut engine,
        "点击小封面切歌的时候会跳一下别的封面，",
        5000,
        false,
    );
    let h1 = ticket_list(&engine.store);
    assert!(whole.has(&h1, KIND_INPUT, "点击小封面切歌的时候会跳一下别的封面，"));
    assert!(whole.has(
        &h1,
        KIND_DELETION,
        "给新版封面和封面簇增加一个功能，鼠标避让功能。让没有副屏的用户也能更久的放在桌面上。"
    ));

    // 2. Stage-2 synthesis on historical records:
    //    - Cross-pause (>15s) multi-edit correction + punctuation append ("剧情篇不要文字了" -> "剧情篇不要声音了，")
    //    - Raw IME pinyin ("ji'qing") overwritten in the same frame by CJK
    //    - Already-shattered historical simultaneous fragments reassembled via context
    //    - Blank ProseMirror "\n" placeholders and video slider / live timer numeric spam filtered out,
    //      while genuine user numbers ("816169", "金额1000元" -> "金额9000元") stay intact.
    let mk = |id: &str,
              fkey: &str,
              field: &str,
              kind: u8,
              text: &str,
              before: &str,
              after: &str,
              ms: i64| core::Item {
        chain: id.into(),
        field_key: fkey.into(),
        snapshot: core::Snapshot {
            id: id.into(),
            kind,
            app: "ChatGPT".into(),
            title: "ChatGPT".into(),
            field: field.into(),
            text: text.into(),
            context_before: before.into(),
            context_after: after.into(),
            source_start: -1,
            created_at: now + ms * core::TICKS_PER_MS,
            seen_at: now + ms * core::TICKS_PER_MS,
            ..Default::default()
        }
        .into(),
        ..Default::default()
    };

    let raw = vec![
        // Blank placeholder noise
        mk(
            "blank1",
            "f:blank",
            "和 Codex 一起工作",
            core::KIND_BASELINE,
            "\n",
            "",
            "",
            10,
        ),
        mk(
            "blank2",
            "f:blank",
            "和 Codex 一起工作",
            KIND_DELETION,
            "\n",
            "",
            "",
            20,
        ),
        // Slider & live timer numeric spam
        mk(
            "sl1",
            "f:slider",
            "调整视频播放进度",
            KIND_DELETION,
            "6",
            "0:1",
            " / 3:19",
            30,
        ),
        mk(
            "sl2",
            "f:slider",
            "调整视频播放进度",
            KIND_INPUT,
            "7",
            "0:1",
            " / 3:19",
            30,
        ),
        mk(
            "tm1",
            "f:doc",
            "梳理上线前后端工作",
            KIND_INPUT,
            "6",
            "处理中 3",
            "秒",
            40,
        ),
        // Genuine verification code must stay
        mk(
            "code1",
            "f:code",
            "验证码",
            KIND_INPUT,
            "816169",
            "",
            "",
            50,
        ),
        // Raw pinyin overwritten in same frame by CJK, then 15.5s later edited in two places
        mk(
            "py0",
            "f:edit",
            "编辑消息",
            core::KIND_BASELINE,
            "ji'qing",
            "",
            "",
            1000,
        ),
        mk(
            "py1",
            "f:edit",
            "编辑消息",
            KIND_DELETION,
            "ji'qing",
            "",
            "",
            9000,
        ),
        mk(
            "ed1",
            "f:edit",
            "编辑消息",
            KIND_INPUT,
            "剧情篇不要文字了",
            "",
            "",
            9000,
        ),
        mk(
            "ed2",
            "f:edit",
            "编辑消息",
            KIND_DELETION,
            "文字",
            "剧情篇不要",
            "了",
            24_500,
        ),
        mk(
            "ed3",
            "f:edit",
            "编辑消息",
            KIND_INPUT,
            "声音",
            "剧情篇不要",
            "了，",
            24_500,
        ),
        mk(
            "ed4",
            "f:edit",
            "编辑消息",
            KIND_INPUT,
            "，",
            "剧情篇不要声音了",
            "",
            24_500,
        ),
        // Historical shattered simultaneous fragments ("点击小" + "封" + "切歌的时候会跳" + "下别" around shared "面"/"一"/"的封面")
        mk(
            "sh1",
            "f:shatter",
            "消息输入框",
            KIND_INPUT,
            "点击小",
            "",
            "封面切歌的时候会跳一下别的封面",
            30_000,
        ),
        mk(
            "sh2",
            "f:shatter",
            "消息输入框",
            KIND_INPUT,
            "切歌的时候会跳",
            "点击小封面",
            "一下别的封面",
            30_000,
        ),
        mk(
            "sh3",
            "f:shatter",
            "消息输入框",
            KIND_INPUT,
            "下别",
            "点击小封面切歌的时候会跳一",
            "的封面",
            30_000,
        ),
    ];

    let hist = History::new(raw.into(), now + 60 * core::TICKS_PER_SEC);
    // Blank and slider/timer noise must be completely absent.
    assert!(hist
        .ranked
        .iter()
        .all(|r| !matches!(r.item.field_key.as_str(), "f:blank" | "f:slider" | "f:doc")));
    // Genuine verification code stays.
    assert!(hist
        .ranked
        .iter()
        .any(|r| r.item.field_key == "f:code" && r.item.snapshot.text.as_ref() == "816169"));
    // Cross-pause multi-edit + raw pinyin collapses cleanly into ONE synthesized top-level ticket with original in members.
    let edit_rows: Vec<_> = hist
        .ranked
        .iter()
        .filter(|r| r.item.field_key == "f:edit")
        .collect();
    assert_eq!(
        edit_rows.len(),
        1,
        "expected 1 synthesized ticket for f:edit, got: {:?}",
        edit_rows
            .iter()
            .map(|r| (r.item.snapshot.kind, r.item.snapshot.text.as_ref()))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        edit_rows[0].item.snapshot.text.as_ref(),
        "剧情篇不要声音了，"
    );
    assert!(edit_rows[0]
        .item
        .members
        .iter()
        .any(|m| m.snapshot.text.as_ref() == "剧情篇不要文字了"));
    // Shattered simultaneous pieces reassemble into the complete sentence.
    let shatter_rows: Vec<_> = hist
        .ranked
        .iter()
        .filter(|r| r.item.field_key == "f:shatter")
        .collect();
    assert_eq!(shatter_rows.len(), 1);
    assert_eq!(
        shatter_rows[0].item.snapshot.text.as_ref(),
        "点击小封面切歌的时候会跳一下别的封面"
    );
}

#[test]
fn near_time_exact_dedup_collapses_cross_kind_baseline_clipboard_and_keeps_distant_records() {
    use core::ranking;
    let now = core::now();
    let mk = |id: &str,
              fkey: &str,
              app: &str,
              field: &str,
              kind: u8,
              text: &str,
              secs: i64,
              obs: Option<i64>| core::Item {
        chain: id.into(),
        field_key: fkey.into(),
        snapshot: core::Snapshot {
            id: id.into(),
            kind,
            app: app.into(),
            title: app.into(),
            field: field.into(),
            text: text.into(),
            source_start: -1,
            created_at: now + secs * core::TICKS_PER_SEC,
            seen_at: now + secs * core::TICKS_PER_SEC,
            input_observed_at: obs.map(|s| now + s * core::TICKS_PER_SEC),
            ..Default::default()
        }
        .into(),
        ..Default::default()
    };

    let msg = "你为什么搞得这么复杂\n现在orca完成了会话检索，你学习一下\n他的前端";
    let msg_crlf = "你为什么搞得这么复杂\r\n现在orca完成了会话检索，你学习一下\r\n他的前端\r\n";

    // 1. Screenshot case: KIND_BASELINE ("正文") arriving seconds after a rich KIND_INPUT stack
    //    plus a clipboard copy with CRLF + trailing newline -> all collapse into ONE top-level card,
    //    keeping KIND_INPUT + recent_input + latest seen_at, while hiding exact duplicates from visible_count.
    let mut rich_input = mk(
        "in1",
        "chatgpt:1",
        "ChatGPT",
        "消息输入框",
        KIND_INPUT,
        msg,
        100,
        Some(90),
    );
    rich_input.members = vec![
        rich_input.clone(),
        mk(
            "draft0",
            "chatgpt:1",
            "ChatGPT",
            "消息输入框",
            KIND_INPUT,
            "你为什么搞得这么复杂",
            80,
            Some(80),
        ),
    ];
    let baseline = mk(
        "base1",
        "chatgpt:2",
        "ChatGPT",
        "编辑消息",
        core::KIND_BASELINE,
        msg,
        108,
        None,
    );
    let clip = mk(
        "clip1",
        "clipboard",
        "剪贴板",
        "剪贴板",
        core::KIND_CLIPBOARD,
        msg_crlf,
        112,
        None,
    );
    // Distant occurrence (> 5 minutes earlier) in another app must remain separate.
    let distant = mk(
        "old1",
        "wx:1",
        "Weixin",
        "输入框",
        KIND_INPUT,
        msg,
        -600,
        None,
    );

    let hist = History::new(
        vec![baseline, rich_input, clip, distant].into(),
        now + 120 * core::TICKS_PER_SEC,
    );
    assert_eq!(
        hist.ranked.len(),
        2,
        "near-time baseline/input/clipboard collapse to 1, distant stays separate"
    );
    let top = &hist.ranked[0];
    assert_eq!(top.item.snapshot.kind, KIND_INPUT);
    assert_eq!(top.item.snapshot.app, "ChatGPT");
    assert!(top.recent_input, "recent_input badge must be preserved");
    assert_eq!(top.item.snapshot.seen_at, now + 112 * core::TICKS_PER_SEC);
    // Visible count = 1 (parent) + 1 (distinct earlier draft "你为什么搞得这么复杂"), NOT 4!
    assert_eq!(ranking::visible_count(&top.item), 2);
    assert_eq!(ranking::visible_members(&top.item).len(), 1);
    assert_eq!(
        ranking::visible_members(&top.item)[0]
            .snapshot
            .text
            .as_ref(),
        "你为什么搞得这么复杂"
    );
    // Clipboard tab built independently still preserves the clipboard record.
    assert_eq!(hist.clipboards.len(), 1);
    assert_eq!(hist.ranked[1].item.snapshot.id, "old1");

    // 2. Old favorite pasted into ChatGPT (last_used_at close to new KIND_INPUT seen_at) collapses to 1 pinned card,
    //    while two pinned favorites in different categories never collapse into each other.
    let mut fav_a = mk(
        "favA",
        "prompt",
        "ChatGPT",
        "收藏",
        core::KIND_PROMPT,
        "常用指令",
        -7200,
        None,
    );
    fav_a.pinned = true;
    fav_a.category = "工作".into();
    fav_a.last_used_at = now + 200 * core::TICKS_PER_SEC;
    let pasted_capture = mk(
        "capA",
        "chatgpt:3",
        "ChatGPT",
        "输入框",
        KIND_INPUT,
        "常用指令",
        201,
        Some(201),
    );
    let mut fav_b = mk(
        "favB",
        "prompt",
        "ChatGPT",
        "收藏",
        core::KIND_PROMPT,
        "常用指令",
        202,
        None,
    );
    fav_b.pinned = true;
    fav_b.category = "生活".into();

    let recs = ranking::recommendations(
        &[fav_a, pasted_capture, fav_b],
        now + 210 * core::TICKS_PER_SEC,
    );
    assert_eq!(
        recs.len(),
        2,
        "pasted capture merges with favA; distinct pinned category favB stays separate"
    );
    assert!(recs.iter().all(|r| r.item.pinned));
    let work = recs.iter().find(|r| r.item.category == "工作").unwrap();
    assert_eq!(ranking::visible_count(&work.item), 1);
}
