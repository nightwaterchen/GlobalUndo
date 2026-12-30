use global_undo::core::{
    self, diff,
    engine::Engine,
    model::*,
    session::{Session, Undo},
    store::Store,
};
use std::{fs, path::PathBuf};
fn directory() -> PathBuf {
    let p = std::env::temp_dir().join(format!("globalundo-rust-test-{}", core::id()));
    fs::create_dir_all(&p).unwrap();
    p
}
#[test]
fn archived_typo_cleanup_preserves_pinned_copy_text_and_categories_after_reopen() {
    let dir = directory();
    let file = dir.join("records.dat");
    let mut engine = Engine::new(Store::open(&file).unwrap());
    for (id, pinned) in [("discard", false), ("keep", true)] {
        engine.store.upsert(Chain {
            id: id.into(),
            pinned,
            use_count: 3,
            category: "常用".into(),
            versions: vec![Snapshot {
                id: id.into(),
                kind: KIND_TYPO,
                text: "草高".into(),
                corrected: "草稿".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
    }
    engine.store.flush().unwrap();
    engine.prune(1, 1, core::now());
    assert_eq!(engine.purge_archived_typos(), 0);
    engine.store.flush().unwrap();
    drop(engine);
    let store = Store::open(&file).unwrap();
    assert_eq!(store.chains.len(), 1);
    let kept = &store.chains["keep"];
    assert!(kept.pinned);
    assert_eq!((kept.category.as_str(), kept.use_count), ("常用", 3));
    assert_eq!(
        (kept.versions[0].kind, kept.versions[0].text.as_ref()),
        (KIND_PROMPT, "草稿")
    );
    drop(store);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn separated_deletions_preserve_middle() {
    let mut s = Session::new("甲ABCD乙EFGH丙");
    let o = s.observe("甲乙丙", false, 100);
    assert!(o.exact);
    assert_eq!(
        o.deletions
            .iter()
            .map(|d| d.text.as_str())
            .collect::<Vec<_>>(),
        ["ABCD", "EFGH"]
    );
}
#[test]
fn adjacent_input_merges_but_delete_keeps_input() {
    let mut s = Session::new("");
    let a = s.observe("甲", false, 100);
    let b = s.observe("甲乙", false, 200);
    assert_eq!(a.inputs[0].episode, b.inputs[0].episode);
    assert_eq!(b.inputs[0].text, "甲乙");
    let c = s.observe("甲", false, 300);
    assert_eq!(c.deletions[0].text, "乙");
    assert!(c.inputs.is_empty());
}
#[test]
fn whitespace_and_single_character_are_kept() {
    for value in [" ", "\t", "\n", "a", "中"] {
        let mut s = Session::new("");
        let i = s.observe(value, false, 100);
        assert_eq!(i.inputs[0].text, value);
        let d = s.observe("", false, 200);
        assert_eq!(d.deletions[0].text, value);
    }
}
#[test]
fn composition_records_only_commit() {
    let mut s = Session::new("");
    assert!(s.observe("ni", true, 10).inputs.is_empty());
    assert!(s.observe("nih", true, 20).inputs.is_empty());
    let o = s.observe("你好", false, 30);
    assert_eq!(o.inputs[0].text, "你好");
    assert!(o.deletions.is_empty());
}
#[test]
fn existing_latin_replaced_by_han_is_recorded() {
    let mut s = Session::new("nihao");
    let o = s.observe("你好", false, 100);
    assert_eq!(o.deletions[0].text, "nihao");
    assert_eq!(o.inputs[0].text, "你好");
}

fn type_pinyin() -> Session {
    let mut s = Session::new("");
    for (i, typed) in ["n", "ni", "nih", "niha", "nihao"].into_iter().enumerate() {
        s.observe_with_typing(typed, false, 100 * (i as u64 + 1), true);
    }
    s
}

#[test]
fn fresh_pinyin_commit_is_not_a_deletion() {
    let o = type_pinyin().observe("你好", false, 600);
    assert!(o.deletions.is_empty());
    assert_eq!(o.inputs[0].text, "你好");
}

#[test]
fn older_pinyin_replaced_by_han_is_recorded() {
    let o = type_pinyin().observe("你好", false, 20_500);
    assert_eq!(o.deletions[0].text, "nihao");
}

#[test]
fn existing_english_in_mixed_text_is_recorded() {
    let mut s = Session::new("我们明天meet吧");
    let o = s.observe("我们明天见面吧", false, 100);
    assert_eq!(o.deletions[0].text, "meet");
}

#[test]
fn unattributed_insertions_are_not_treated_as_ime_input() {
    let mut s = Session::new("");
    for (i, pasted) in ["n", "ni", "nih", "niha", "nihao"].into_iter().enumerate() {
        s.observe(pasted, false, 100 * (i as u64 + 1));
    }
    assert_eq!(s.observe("你好", false, 600).deletions[0].text, "nihao");
}
#[test]
fn emoji_zwj_and_combining_marks_are_not_split() {
    for (a, b, deleted) in [
        ("前👩‍💻后", "前后", "👩‍💻"),
        ("前e\u{301}后", "前后", "e\u{301}"),
        ("前👍🏽后", "前后", "👍🏽"),
    ] {
        let d = diff::between(a, b, 4000);
        assert!(d.exact);
        assert_eq!(d.edits.len(), 1);
        assert_eq!(core::text(&d.edits[0].deleted), deleted);
    }
    let mut s = Session::new("e");
    assert!(s.observe("e\u{301}", false, 10).deletions.is_empty());
}
#[test]
fn long_text_uses_bounded_diff() {
    let a = format!("{}要保留的文字{}", "甲".repeat(50000), "乙".repeat(50000));
    let b = format!("{}{}", "甲".repeat(50000), "乙".repeat(50000));
    let d = diff::between(&a, &b, 4000);
    assert!(d.exact);
    assert_eq!(core::text(&d.edits[0].deleted), "要保留的文字");
    let d = diff::between(&"a".repeat(10000), &"b".repeat(10000), 4000);
    assert!(d.exact);
    assert_eq!(d.edits.len(), 1);
    assert!(d.coarse);
    assert!(d.edits[0].ambiguous);
    assert_eq!(d.edits[0].deleted.len(), 10000);
}
#[test]
fn large_replacement_records_original_without_claiming_a_source() {
    let original: String = (0x4e00..0x4e00 + 3000)
        .map(|n| char::from_u32(n).unwrap())
        .collect();
    let mut s = Session::new(&original);
    let o = s.observe("好", false, 100);
    assert!(o.exact);
    assert_eq!(o.deletions.len(), 1);
    assert_eq!(o.deletions[0].text, original);
    assert!(o.deletions[0].source.is_empty());
    assert!(s.observe(&original, false, 200).recovered.is_empty());
}

#[test]
fn coarse_replacement_keeps_shared_context() {
    let removed = "丙".repeat(3000);
    let old = format!("{}{removed}{}", "甲".repeat(50000), "乙".repeat(50000));
    let new = format!("{}丁{}", "甲".repeat(50000), "乙".repeat(50000));
    let mut s = Session::new(&old);
    let o = s.observe(&new, false, 100);
    assert_eq!(o.deletions.len(), 1);
    let deletion = &o.deletions[0];
    assert_eq!(deletion.text, removed);
    assert_eq!(deletion.before, "甲".repeat(24));
    assert_eq!(deletion.after, "乙".repeat(24));
}

#[test]
fn coarse_replacement_keeps_whole_graphemes_at_both_boundaries() {
    let old = format!("首👩‍💻{}🇹🇼e\u{301}尾", "丙".repeat(3000));
    let new = "首👩‍🔬丁🇯🇼a\u{301}尾";
    let d = diff::between(&old, new, 4000);
    assert!(d.exact);
    assert_eq!(d.edits.len(), 1);
    let edit = &d.edits[0];
    assert_eq!(edit.start, 1);
    assert_eq!(
        core::text(&edit.deleted),
        old.strip_prefix('首').unwrap().strip_suffix('尾').unwrap()
    );
    assert_eq!(core::text(&edit.inserted), "👩‍🔬丁🇯🇼a\u{301}");
}

#[test]
fn coarse_large_insertion_uses_a_baseline_instead_of_an_input_ticket() {
    let mut s = Session::new("旧正文");
    let next = "新".repeat(65_537);
    let o = s.observe(&next, false, 100);
    assert_eq!(o.deletions.len(), 1);
    assert_eq!(o.deletions[0].text, "旧正文");
    assert!(o.inputs.is_empty());
    assert_eq!(o.baselines, [next]);
}
#[test]
fn repeated_text_does_not_prove_recovery() {
    let mut s = Session::new("前啊啊啊啊啊啊后");
    let a = s.observe("前啊啊后", false, 100);
    assert!(a.deletions[0].source.is_empty());
    let b = s.observe("前啊啊啊啊啊啊后", false, 200);
    assert!(b.recovered.is_empty());
}
#[test]
fn unique_insert_resolves_only_its_own_deletion() {
    let mut s = Session::new("首ABCD中EFGH尾");
    let a = s.observe("首中EFGH尾", false, 100);
    let b = s.observe("首中尾", false, 3100);
    let c = s.observe("首ABCD中尾", false, 3200);
    assert_eq!(c.recovered, [a.deletions[0].episode.clone()]);
    assert!(!c.recovered.contains(&b.deletions[0].episode));
}
#[test]
fn backward_deletions_merge_in_original_order() {
    let mut s = Session::new("首甲乙丙丁尾");
    let a = s.observe("首甲乙尾", false, 100);
    let b = s.observe("首尾", false, 200);
    assert_eq!(a.deletions[0].episode, b.deletions[0].episode);
    assert_eq!(b.deletions[0].text, "甲乙丙丁");
}
#[test]
fn undo_groups_and_does_not_consume_on_failed_write() {
    let mut u = Undo::default();
    u.observe("", "甲", 100);
    u.observe("甲", "甲乙", 200);
    assert_eq!(u.len(), 1);
    let step = u.peek("甲乙").unwrap();
    assert_eq!(step.before, "");
    assert!(!u.complete(&step, "错误正文"));
    assert_eq!(u.len(), 1);
    assert!(u.complete(&step, ""));
    assert!(u.is_empty());
    u.observe("甲", "乙", 1000);
    u.observe("乙", "丙", 1100);
    assert_eq!(u.len(), 2);
}
#[test]
fn encrypted_log_roundtrip_and_incomplete_tail() {
    let dir = directory();
    let path = dir.join("records.dat");
    let mut store = Store::open(&path).unwrap();
    let c = Chain {
        id: "fixture".into(),
        created_at: core::now(),
        updated_at: core::now(),
        field_key: "field".into(),
        versions: vec![Snapshot {
            id: "s".into(),
            kind: 6,
            text: "原文😀\r\n a\t".into(),
            source_start: -1,
            input_observed_at: Some(core::now()),
            ..Default::default()
        }],
        ..Default::default()
    };
    store.upsert(c.clone());
    store.flush().unwrap();
    drop(store);
    let expected_size = fs::metadata(&path).unwrap().len();
    use std::io::Write;
    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(&[0xff, 0xff])
        .unwrap();
    let store = Store::open(&path).unwrap();
    assert_eq!(store.chains["fixture"].as_ref(), &c);
    assert_eq!(fs::metadata(&path).unwrap().len(), expected_size);
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
    drop(store);
    fs::remove_dir_all(dir).unwrap();
}
#[test]
fn source_overlap_is_display_only() {
    let dir = directory();
    let mut engine = Engine::new(Store::open(dir.join("records.dat")).unwrap());
    let f = Field {
        key: "f".into(),
        app: "notepad".into(),
        title: String::new(),
        label: String::new(),
    };
    let mut s = Session::new("前abcdefgh后");
    for (now, value) in [(100, "前efgh后"), (200, "前cdefgh后"), (300, "前gh后")] {
        let o = s.observe(value, false, now);
        engine.observe(&f, o, core::now()).unwrap();
    }
    let history = core::history_from(engine.store.chains.values().map(std::sync::Arc::as_ref));
    let deleted: Vec<_> = history
        .iter()
        .filter(|i| i.snapshot.kind == 5 && !i.recovered)
        .cloned()
        .collect();
    let grouped = core::ranking::group(&deleted);
    assert_eq!(grouped.len(), 1);
    assert_eq!(grouped[0].snapshot.text.as_ref(), "abcdef");
    assert_eq!(grouped[0].members.len(), 2);
    let o = s.observe("前abcdefgh后", false, 400);
    engine.observe(&f, o, core::now()).unwrap();
    assert!(
        core::history_from(engine.store.chains.values().map(std::sync::Arc::as_ref))
            .iter()
            .filter(|i| i.snapshot.kind == 5)
            .all(|i| i.recovered)
    );
    drop(engine);
    fs::remove_dir_all(dir).unwrap();
}
#[test]
fn ambiguous_suffix_does_not_claim_recovery_after_exact_undo() {
    let mut session = Session::new("合成基准：你好😀");
    session.observe("合成基准：你好😀 alpha", false, 100);
    session.observe("合成基准：你好😀 alpha beta", false, 200);
    session.observe("合成基准：你好😀 alpha", false, 300);
    let step = session.undo.peek(&session.current).unwrap();
    assert_eq!(step.before, "合成基准：你好😀 alpha beta");
    let restored = session.observe(&step.before, false, 400);
    assert!(restored.recovered.is_empty());
    assert_eq!(session.current, step.before);
}
#[test]
fn recommendations_keep_original_text_and_exclude_old_or_recovered() {
    let at = core::now();
    let mut items = vec![];
    for (i, text) in [
        "可以提交",
        "不可以提交",
        "Alpha Beta",
        "alpha beta",
        "Alpha  Beta",
        "Alpha\nBeta",
    ]
    .into_iter()
    .enumerate()
    {
        items.push(Item {
            chain: format!("c{i}").into(),
            snapshot: Snapshot {
                id: format!("s{i}"),
                kind: 5,
                text: text.into(),
                seen_at: at,
                source_start: -1,
                ..Default::default()
            }
            .into(),
            field_key: "f".into(),
            recovered: false,
            category: Default::default(),
            pinned: false,
            use_count: 0,
            last_used_at: 0,
            members: vec![],
        })
    }
    let result = core::ranking::recommendations(&items, at);
    assert_eq!(result.len(), 6);
    for r in result {
        assert!(items
            .iter()
            .any(|i| i.snapshot.text == r.item.snapshot.text))
    }
    items[0].recovered = true;
    items[1].snapshot.seen_at = at - 6 * 3600 * 10_000_000;
    let recs = core::ranking::recommendations(&items, at);
    // Recovered deletion is excluded, while older items are NOT dropped by a 5-hour cutoff,
    // and results are ordered strictly newest-first.
    assert_eq!(recs.len(), 5);
    assert!(recs
        .windows(2)
        .all(|w| w[0].item.snapshot.seen_at >= w[1].item.snapshot.seen_at));
}

#[test]
fn clipboard_history_records_all_copies_dedups_and_survives_reverse_chronological_prune() {
    let dir = std::env::temp_dir().join(format!("globalundo-clip-prune-{}", core::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("records.dat");
    let now = core::now();
    let mut engine = Engine::new(Store::open(&path).unwrap());

    // Fill 50 older deletions (simulating the 5000-deletion starvation regression).
    let f = Field {
        key: "edge:1".into(),
        app: "msedge".into(),
        title: "Edge".into(),
        label: "".into(),
    };
    for i in 0..50usize {
        engine
            .observe(
                &f,
                core::session::Outcome {
                    exact: true,
                    deletions: vec![core::session::Deleted {
                        episode: format!("old-del-{i}"),
                        text: format!("旧删除-{i}"),
                        before: String::new(),
                        after: String::new(),
                        source: String::new(),
                        source_start: -1,
                        input_age: None,
                    }],
                    ..Default::default()
                },
                now - (1000 + i as i64) * core::TICKS_PER_SEC,
            )
            .unwrap();
    }
    let fav = engine
        .save_prompt("永久收藏", "剪贴板", now - 9999 * core::TICKS_PER_SEC)
        .unwrap();
    let c1 = engine
        .record_clipboard(
            "第一条剪贴板内容",
            "msedge · 标签页",
            now - 30 * core::TICKS_PER_SEC,
        )
        .unwrap();
    let c2 = engine
        .record_clipboard(
            "第二条剪贴板内容",
            "Antigravity",
            now - 20 * core::TICKS_PER_SEC,
        )
        .unwrap();
    // Re-copying c1 moves it to the newest timestamp instead of duplicating.
    let c1_again = engine
        .record_clipboard("第一条剪贴板内容", "Weixin", now - 5 * core::TICKS_PER_SEC)
        .unwrap();
    assert_eq!(c1, c1_again);
    let inp_field = Field {
        key: "ag:1".into(),
        app: "Antigravity".into(),
        title: "Chat".into(),
        label: "Message input".into(),
    };
    engine.input(
        &inp_field,
        &core::session::Input {
            episode: "fresh-in".into(),
            text: "今天的新输入".into(),
            before: String::new(),
            after: String::new(),
        },
        core::KIND_INPUT,
        now - 10 * core::TICKS_PER_SEC,
    );
    engine.baseline(
        &inp_field,
        "今天的新正文基准",
        now - 2 * core::TICKS_PER_SEC,
    );

    // Prune with tight cap = 50: pinned favorite + ALL newer clipboard/input/baseline MUST survive!
    engine.prune(30, 50, now);
    engine.store.flush().unwrap();

    let reopened = Store::open(&path).unwrap();
    assert_eq!(reopened.chains.len(), 51); // 1 pinned + 50 newest non-pinned
    assert!(reopened.chains.contains_key(&fav));
    assert!(reopened.chains.contains_key(&c1));
    assert!(reopened.chains.contains_key(&c2));
    assert_eq!(reopened.chains[&c1].versions[0].kind, core::KIND_CLIPBOARD);
    assert_eq!(reopened.chains[&c1].app, "剪贴板");
    assert_eq!(reopened.chains[&c1].title, "Weixin");
    assert!(reopened
        .chains
        .values()
        .any(|c| c.versions.iter().any(|s| s.text.as_ref() == "今天的新输入")));
    assert!(reopened.chains.values().any(|c| c
        .versions
        .iter()
        .any(|s| s.text.as_ref() == "今天的新正文基准")));

    let _ = std::fs::remove_dir_all(&dir);
}
#[test]
fn csharp_log_is_read_without_changing_original() {
    let raw_key = include_bytes!("fixtures/gulog001/raw_key.bin");
    let records = include_bytes!("fixtures/gulog001/records.bin");
    let wrapped = global_undo::platform::crypto::protect(raw_key).unwrap();
    let mut bytes = Vec::with_capacity(12 + wrapped.len() + records.len());
    bytes.extend_from_slice(b"GULOG001");
    bytes.extend_from_slice(&(wrapped.len() as i32).to_le_bytes());
    bytes.extend_from_slice(&wrapped);
    bytes.extend_from_slice(records);
    let expected: Vec<Chain> = (0..3)
        .map(|i| {
            let at = 621_355_968_000_000_000 + i as i64 * 36_000_000_000;
            let seen = at + 600_000_000;
            let text: std::sync::Arc<str> = match i {
                0 => "中文😀\r\n  保留\t原文".into(),
                1 => "甲".repeat(20000).into(),
                _ => "删除片段".into(),
            };
            Chain {
                id: format!("legacy-chain-{i}"),
                created_at: at,
                updated_at: seen,
                pinned: false,
                use_count: 0,
                last_used_at: 0,
                category: String::new(),
                app: "notepad".into(),
                title: "合成兼容性样本".into(),
                field: "编辑框".into(),
                field_key: format!("fixture:{i}"),
                versions: vec![Snapshot {
                    id: format!("snapshot-{i}"),
                    kind: 5 + i as u8,
                    created_at: at,
                    seen_at: seen,
                    text,
                    app: "notepad".into(),
                    title: "合成兼容性样本".into(),
                    field: "编辑框".into(),
                    event_id: format!("event-{i}"),
                    context_before: "之前".into(),
                    context_after: "之后".into(),
                    source_id: if i == 0 {
                        "source".into()
                    } else {
                        String::new()
                    },
                    source_start: if i == 0 { 12 } else { -1 },
                    input_observed_at: (i == 1).then_some(at),
                    corrected: String::new(),
                    image: None,
                    ..Default::default()
                }],
                deletions: if i == 0 {
                    vec![Deletion {
                        id: "deletion".into(),
                        snapshot_id: "snapshot-0".into(),
                        at,
                        state: 0,
                    }]
                } else {
                    vec![]
                },
            }
        })
        .collect();
    let dir = directory();
    let legacy_path = dir.join("legacy.dat");
    fs::write(&legacy_path, &bytes).unwrap();
    let mut store = Store::open(&legacy_path).unwrap();
    assert_eq!(store.chains.len(), expected.len());
    for c in &expected {
        assert_eq!(store.chains[&c.id].as_ref(), c);
    }
    store.flush().unwrap();
    assert_eq!(fs::read(&legacy_path).unwrap(), bytes);
    let copy_path = dir.join("records.dat");
    fs::write(&copy_path, &bytes).unwrap();
    let mut copied = Store::open(&copy_path).unwrap();
    let mut updated = expected[0].clone();
    updated.pinned = !updated.pinned;
    copied.upsert(updated.clone());
    copied.flush().unwrap();
    assert_eq!(
        Store::open(&copy_path).unwrap().chains[&updated.id].as_ref(),
        &updated
    );
    assert!(fs::read(&copy_path).unwrap().starts_with(b"GULOG002"));
    drop(copied);
    drop(store);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn equal_baselines_are_deduplicated_per_field_across_restarts() {
    let dir = directory();
    let path = dir.join("records.dat");
    let mut engine = Engine::new(Store::open(&path).unwrap());
    let mut field = Field {
        key: "original-field".into(),
        ..Field::default()
    };
    let original = "基准😀".repeat(10000);
    engine.baseline(&field, &original, core::now());
    engine.baseline(&field, &original, core::now());
    assert_eq!(engine.store.chains.len(), 1);
    engine.store.flush().unwrap();

    let mut engine = Engine::new(Store::open(&path).unwrap());
    let revision = engine.store.revision;
    engine.baseline(&field, &original, core::now());
    assert_eq!(engine.store.revision, revision);
    field.key = "different-field".into();
    engine.baseline(&field, &original, core::now());
    assert_eq!(engine.store.chains.len(), 2);
    assert!(engine
        .store
        .chains
        .values()
        .all(|chain| chain.versions[0].text.as_ref() == original));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn favorite_use_count_persists_across_delta_writes_and_vault_and_clipboard_sorts_first() {
    let dir = directory();
    let path = dir.join("records.dat");
    let now = core::now();
    let mut engine = Engine::new(Store::open(&path).unwrap());
    let f_note = Field {
        key: "note".into(),
        app: "Notepad".into(),
        title: "记事本".into(),
        label: String::new(),
    };
    let f_edge = Field {
        key: "edge".into(),
        app: "msedge".into(),
        title: "浏览器".into(),
        label: String::new(),
    };
    engine.input(
        &f_note,
        &core::session::Input {
            episode: "e1".into(),
            text: "较早记录".into(),
            before: String::new(),
            after: String::new(),
        },
        KIND_INPUT,
        now - 600 * core::TICKS_PER_SEC,
    );
    let clip_id = engine
        .save_prompt(
            "常用提示词：请核对第一手代码并给出最简方案。"
                .repeat(30)
                .as_str(),
            "剪贴板",
            now - 300 * core::TICKS_PER_SEC,
        )
        .unwrap();
    // Newer non-clipboard app arrives AFTER clipboard item.
    engine.input(
        &f_edge,
        &core::session::Input {
            episode: "e2".into(),
            text: "最新浏览输入".into(),
            before: String::new(),
            after: String::new(),
        },
        KIND_INPUT,
        now,
    );
    engine.store.flush().unwrap();

    // Non-pinned chains ignore record_use.
    let unpinned_id = engine
        .store
        .chains
        .keys()
        .find(|k| **k != clip_id)
        .unwrap()
        .clone();
    assert!(!engine.record_use(&unpinned_id));

    // Pinned chain increments use_count without changing seen_at or updated_at, and survives delta flush + reopen.
    let before_updated = engine.store.chains[&clip_id].updated_at;
    let before_seen = engine.store.chains[&clip_id].versions[0].seen_at;
    for expected in 1..=3 {
        assert!(engine.record_use(&clip_id));
        assert_eq!(engine.store.chains[&clip_id].use_count, expected);
        assert_eq!(engine.store.chains[&clip_id].updated_at, before_updated);
        assert_eq!(
            engine.store.chains[&clip_id].versions[0].seen_at,
            before_seen
        );
        engine.store.flush().unwrap();
    }
    // Saving duplicate clipboard text keeps existing use_count.
    assert_eq!(
        engine.save_prompt(
            "常用提示词：请核对第一手代码并给出最简方案。"
                .repeat(30)
                .as_str(),
            "剪贴板",
            now + core::TICKS_PER_SEC
        ),
        Some(clip_id.clone())
    );
    assert_eq!(engine.store.chains[&clip_id].use_count, 3);
    engine.store.flush().unwrap();

    let reopened = Store::open(&path).unwrap();
    assert_eq!(reopened.chains[&clip_id].use_count, 3);
    assert_eq!(reopened.chains[&unpinned_id].use_count, 0);

    // PasswordVault roundtrip also preserves use_count.
    let vault_dir = dir.join("vault");
    let chains: Vec<_> = reopened.chains.values().map(|c| (**c).clone()).collect();
    let params = core::vault::KdfParams {
        m_cost_kib: 1024,
        t_cost: 1,
        p_cost: 1,
    };
    let mut vault =
        core::vault::PasswordVault::create(&vault_dir, "pw123", chains, params, 0, 1000).unwrap();
    vault.lock().unwrap();
    vault.unlock("pw123", 2000).unwrap();
    assert_eq!(vault.chains[&clip_id].use_count, 3);

    // Clipboard is a top-level tab now: it never appears as an app icon.
    let items: std::sync::Arc<[Item]> =
        core::history_from(reopened.chains.values().map(std::sync::Arc::as_ref)).into();
    let history = global_undo::backend::History::new(items, now + 2 * core::TICKS_PER_SEC);
    assert!(history.apps.iter().all(|a| a.0 != "剪贴板"));
    assert_eq!(
        history
            .saved
            .iter()
            .find(|i| i.chain == clip_id.as_str())
            .unwrap()
            .use_count,
        3
    );

    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn typo_correction_strips_noise_merges_input_and_summarizes_frequency() {
    let dir = directory();
    let path = dir.join("records.dat");
    let now = core::now();
    let mut engine = Engine::new(Store::open(&path).unwrap());

    // 1. English typo: "helol" -> backspace "l","o" -> type "l","o"," world"
    // Must merge cleanly into ONE input "hello world", 0 deletions, 1 typo "ol" -> "lo" (display "helol" -> "hello").
    let f_en = Field {
        key: "en".into(),
        app: "msedge".into(),
        title: "Chat".into(),
        label: "prompt".into(),
    };
    let mut s_en = Session::new("");
    let steps = [
        ("h", 100u64, true),
        ("he", 200, true),
        ("hel", 300, true),
        ("helo", 400, true),
        ("helol", 500, true),
        ("helo", 700, true),
        ("hel", 850, true),
        ("hell", 1050, true),
        ("hello", 1150, true),
        ("hello ", 1300, true),
        ("hello world", 1500, true),
    ];
    for (text, t, typed) in steps {
        let out = s_en.observe_with_typing(text, false, t, typed);
        engine
            .observe(&f_en, out, now + t as i64 * core::TICKS_PER_MS)
            .unwrap();
    }
    let en_chains: Vec<_> = engine
        .store
        .chains
        .values()
        .filter(|c| c.field_key == "en")
        .collect();
    let en_inputs: Vec<_> = en_chains
        .iter()
        .flat_map(|c| &c.versions)
        .filter(|s| s.kind == KIND_INPUT)
        .collect();
    let en_dels: Vec<_> = en_chains
        .iter()
        .flat_map(|c| &c.versions)
        .filter(|s| s.kind == KIND_DELETION)
        .collect();
    let en_typos: Vec<_> = en_chains
        .iter()
        .flat_map(|c| &c.versions)
        .filter(|s| s.kind == KIND_TYPO)
        .collect();
    assert_eq!(en_inputs.len(), 1);
    assert_eq!(en_inputs[0].text.as_ref(), "hello world");
    assert!(
        en_dels.is_empty(),
        "superseded typo deletion must be stripped: {en_dels:?}"
    );
    assert!(en_typos.is_empty(), "typo tracking is archived");

    // 2. Chinese IME wrong-char correction: "今天天起" -> backspace "起" -> commit "气" -> commit "真好"
    let f_zh = Field {
        key: "zh".into(),
        app: "Notepad".into(),
        title: "记事本".into(),
        label: "edit".into(),
    };
    let mut s_zh = Session::new("");
    for (text, composing, t, typed) in [
        ("今天", false, 100u64, false),
        ("今天天起", false, 600, false),
        ("今天天", false, 1100, true),
        ("今天天q", true, 1300, true),
        ("今天天气", false, 1600, false),
        ("今天天气真好", false, 2100, false),
    ] {
        let out = s_zh.observe_with_typing(text, composing, t, typed);
        engine
            .observe(&f_zh, out, now + t as i64 * core::TICKS_PER_MS)
            .unwrap();
    }
    let zh_inputs: Vec<_> = engine
        .store
        .chains
        .values()
        .filter(|c| c.field_key == "zh")
        .flat_map(|c| &c.versions)
        .filter(|s| s.kind == KIND_INPUT)
        .collect();
    let zh_dels: Vec<_> = engine
        .store
        .chains
        .values()
        .filter(|c| c.field_key == "zh")
        .flat_map(|c| &c.versions)
        .filter(|s| s.kind == KIND_DELETION)
        .collect();
    let zh_typos: Vec<_> = engine
        .store
        .chains
        .values()
        .filter(|c| c.field_key == "zh")
        .flat_map(|c| &c.versions)
        .filter(|s| s.kind == KIND_TYPO)
        .collect();
    assert_eq!(zh_inputs.len(), 1);
    assert_eq!(zh_inputs[0].text.as_ref(), "今天天气真好");
    assert!(zh_dels.is_empty());
    assert!(zh_typos.is_empty(), "typo tracking is archived");

    // 3. Non-composing IME correction: "明天天起" -> backspace "起" -> "q" -> "qi" -> IME commit "气"
    let f_ime = Field {
        key: "ime".into(),
        app: "Notepad".into(),
        title: "记事本".into(),
        label: "edit".into(),
    };
    let mut s_ime = Session::new("");
    for (text, t, typed) in [
        ("明天天起", 100u64, false),
        ("明天天", 400, true),
        ("明天天q", 700, true),
        ("明天天qi", 800, true),
        ("明天天气", 1000, false),
    ] {
        let out = s_ime.observe_with_typing(text, false, t, typed);
        engine
            .observe(&f_ime, out, now + t as i64 * core::TICKS_PER_MS)
            .unwrap();
    }
    let ime_inputs: Vec<_> = engine
        .store
        .chains
        .values()
        .filter(|c| c.field_key == "ime")
        .flat_map(|c| &c.versions)
        .filter(|s| s.kind == KIND_INPUT)
        .collect();
    let ime_typos: Vec<_> = engine
        .store
        .chains
        .values()
        .filter(|c| c.field_key == "ime")
        .flat_map(|c| &c.versions)
        .filter(|s| s.kind == KIND_TYPO)
        .collect();
    assert_eq!(ime_inputs.len(), 1);
    assert_eq!(ime_inputs[0].text.as_ref(), "明天天气");
    assert!(ime_typos.is_empty(), "typo tracking is archived");

    // 4. Single-step fast replacement ("teh" -> "the") inside active input
    let f_fast = Field {
        key: "fast".into(),
        app: "msedge".into(),
        title: "Chat".into(),
        label: "prompt".into(),
    };
    let mut s_fast = Session::new("");
    let o1 = s_fast.observe_with_typing("teh", false, 100, true);
    engine
        .observe(&f_fast, o1, now + 100 * core::TICKS_PER_MS)
        .unwrap();
    let o2 = s_fast.observe_with_typing("the", false, 250, true);
    engine
        .observe(&f_fast, o2, now + 250 * core::TICKS_PER_MS)
        .unwrap();
    let fast_inputs: Vec<_> = engine
        .store
        .chains
        .values()
        .filter(|c| c.field_key == "fast")
        .flat_map(|c| &c.versions)
        .filter(|s| s.kind == KIND_INPUT)
        .collect();
    let fast_dels: Vec<_> = engine
        .store
        .chains
        .values()
        .filter(|c| c.field_key == "fast")
        .flat_map(|c| &c.versions)
        .filter(|s| s.kind == KIND_DELETION)
        .collect();
    let fast_typos: Vec<_> = engine
        .store
        .chains
        .values()
        .filter(|c| c.field_key == "fast")
        .flat_map(|c| &c.versions)
        .filter(|s| s.kind == KIND_TYPO)
        .collect();
    assert_eq!(fast_inputs[0].text.as_ref(), "the");
    assert!(fast_dels.is_empty());
    assert!(fast_typos.is_empty(), "typo tracking is archived");

    // 5. Safety boundary: deleting without retyping OR deleting > 12 chars keeps real KIND_DELETION.
    let f_safe = Field {
        key: "safe".into(),
        app: "Notepad".into(),
        title: "记事本".into(),
        label: "edit".into(),
    };
    let mut s_safe = Session::new("");
    let o_in = s_safe.observe("这是一段绝对不能因为误删就丢失的长句子内容", false, 100);
    engine
        .observe(&f_safe, o_in, now + 100 * core::TICKS_PER_MS)
        .unwrap();
    let o_del = s_safe.observe("这是", false, 300);
    engine
        .observe(&f_safe, o_del, now + 300 * core::TICKS_PER_MS)
        .unwrap();
    let o_next = s_safe.observe("这是新", false, 500);
    engine
        .observe(&f_safe, o_next, now + 500 * core::TICKS_PER_MS)
        .unwrap();
    let safe_dels: Vec<_> = engine
        .store
        .chains
        .values()
        .filter(|c| c.field_key == "safe")
        .flat_map(|c| &c.versions)
        .filter(|s| s.kind == KIND_DELETION)
        .collect();
    assert_eq!(safe_dels.len(), 1);
    assert_eq!(
        safe_dels[0].text.as_ref(),
        "一段绝对不能因为误删就丢失的长句子内容"
    );

    engine.store.flush().unwrap();
    let reopened = Store::open(&path).unwrap();
    let all_items = core::history_from(reopened.chains.values().map(std::sync::Arc::as_ref));
    let recs = core::ranking::recommendations(&all_items, now + 3000 * core::TICKS_PER_MS);
    assert!(
        recs.iter().all(|r| r.item.snapshot.kind != KIND_TYPO),
        "Front recommendations must never show KIND_TYPO"
    );

    let vault_dir = dir.join("vault");
    let params = core::vault::KdfParams {
        m_cost_kib: 1024,
        t_cost: 1,
        p_cost: 1,
    };
    let mut vault = core::vault::PasswordVault::create(
        &vault_dir,
        "pw",
        reopened.chains.values().map(|c| (**c).clone()),
        params,
        0,
        1000,
    )
    .unwrap();
    vault.lock().unwrap();
    vault.unlock("pw", 2000).unwrap();
    assert!(
        vault
            .chains
            .values()
            .flat_map(|c| &c.versions)
            .all(|s| s.kind != KIND_TYPO),
        "typo tracking is archived"
    );

    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn clear_filtered_preserves_favorites_on_disk_and_in_vault() {
    let dir = directory();
    let path = dir.join("records.dat");
    let now = core::now();
    let mut engine = Engine::new(Store::open(&path).unwrap());

    let field = Field {
        key: "f1".into(),
        app: "Notepad".into(),
        title: "记事本".into(),
        label: "edit".into(),
    };
    let mut s = Session::new("");
    let o1 = s.observe("普通历史记录一", false, 100);
    engine.observe(&field, o1, now).unwrap();
    let o2 = s.observe("普通历史记录二", false, 200);
    engine
        .observe(&field, o2, now + core::TICKS_PER_SEC)
        .unwrap();
    let pinned_id = engine
        .save_prompt("永久收藏提示词", "剪贴板", now + 2 * core::TICKS_PER_SEC)
        .unwrap();
    let hist_pinned_id = engine
        .store
        .chains
        .keys()
        .find(|k| **k != pinned_id)
        .cloned()
        .unwrap();
    assert!(engine.set_pinned(&hist_pinned_id, true, now + 3 * core::TICKS_PER_SEC));
    let mut s2 = Session::new("");
    let field2 = Field {
        key: "f2".into(),
        app: "msedge".into(),
        title: "Chat".into(),
        label: "edit".into(),
    };
    let o3 = s2.observe("将被清空的普通历史", false, 300);
    engine
        .observe(&field2, o3, now + 4 * core::TICKS_PER_SEC)
        .unwrap();
    engine.store.flush().unwrap();
    assert!(engine.store.chains.len() >= 3);

    // Clear with keep_favorites = true: removes unpinned chains both in memory and on disk.
    engine.clear_filtered(true).unwrap();
    assert_eq!(engine.store.chains.len(), 2);
    assert!(engine.store.chains.contains_key(&pinned_id));
    assert!(engine.store.chains.contains_key(&hist_pinned_id));
    let reopened = Store::open(&path).unwrap();
    assert_eq!(reopened.chains.len(), 2);
    assert!(reopened.chains.values().all(|c| c.pinned));

    // PasswordVault clear_filtered(true) keeps pinned chains, clear_filtered(false) wipes all.
    let vault_dir = dir.join("vault");
    let mut v_chains: Vec<_> = reopened.chains.values().map(|c| (**c).clone()).collect();
    v_chains.push(Chain {
        id: "unpinned-vault".into(),
        created_at: now,
        updated_at: now,
        pinned: false,
        app: "Notepad".into(),
        versions: vec![Snapshot {
            id: "sv1".into(),
            kind: KIND_INPUT,
            created_at: now,
            seen_at: now,
            text: "普通加密记录".into(),
            app: "Notepad".into(),
            source_start: -1,
            ..Default::default()
        }],
        ..Default::default()
    });
    let params = core::vault::KdfParams {
        m_cost_kib: 1024,
        t_cost: 1,
        p_cost: 1,
    };
    let mut vault =
        core::vault::PasswordVault::create(&vault_dir, "pw123", v_chains, params, 0, 1000).unwrap();
    assert_eq!(vault.chains.len(), 3);
    vault.clear_filtered(true).unwrap();
    vault.lock().unwrap();
    vault.unlock("pw123", 2000).unwrap();
    assert_eq!(vault.chains.len(), 2);
    assert!(vault.chains.values().all(|c| c.pinned));

    vault.clear_filtered(false).unwrap();
    vault.lock().unwrap();
    vault.unlock("pw123", 3000).unwrap();
    assert!(vault.chains.is_empty());

    // Clear with keep_favorites = false on plain Store wipes everything including favorites.
    engine.clear_filtered(false).unwrap();
    assert!(engine.store.chains.is_empty());
    assert!(Store::open(&path).unwrap().chains.is_empty());

    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn position_based_deletion_merge_and_typo_grading_preserve_drafts() {
    const FULL: &str = "合成样本前缀验证分段退格稿";
    let dir = directory();
    let f = Field {
        key: "wx:input".into(),
        app: "Weixin".into(),
        title: "微信".into(),
        label: "输入".into(),
    };

    // 1. All 12 split points x 2 directions across pauses up to 60 seconds -> 24/24 merged into 1 deletion ticket.
    for delay in [100u64, 2_500, 2_501, 2_944, 10_000, 60_000] {
        let mut ok = 0usize;
        let mut total = 0usize;
        for (idx, _) in FULL.char_indices().skip(1) {
            let (head, tail) = FULL.split_at(idx);
            for first_remaining in [head, tail] {
                total += 1;
                let mut engine = Engine::new(Store::in_memory(Default::default()));
                let mut sess = Session::new("");
                let now = core::now();
                let o0 = sess.observe(FULL, false, 100);
                engine.observe(&f, o0, now).unwrap();
                let o1 = sess.observe(first_remaining, false, 300);
                engine
                    .observe(&f, o1, now + 300 * core::TICKS_PER_MS)
                    .unwrap();
                let o2 = sess.observe("", false, 300 + delay);
                engine
                    .observe(&f, o2, now + (300 + delay as i64) * core::TICKS_PER_MS)
                    .unwrap();

                let items =
                    core::history_from(engine.store.chains.values().map(std::sync::Arc::as_ref));
                let dels: Vec<_> =
                    core::ranking::recommendations(&items, now + 120 * core::TICKS_PER_SEC)
                        .into_iter()
                        .filter(|r| r.item.snapshot.kind == KIND_DELETION)
                        .map(|r| r.item.snapshot.text.to_string())
                        .collect();
                if dels == [FULL] {
                    ok += 1;
                }
            }
        }
        assert_eq!((ok, total), (24, 24), "failed at pause {delay}ms");
    }

    // 2. Non-adjacent deletions stay separate while middle remains; deleting middle bridges them into one.
    {
        let mut engine = Engine::new(Store::in_memory(Default::default()));
        let mut sess = Session::new("");
        let now = core::now();
        engine
            .observe(&f, sess.observe("甲乙丙丁戊", false, 100), now)
            .unwrap();
        engine
            .observe(
                &f,
                sess.observe("甲丙丁戊", false, 5_000),
                now + 5 * core::TICKS_PER_SEC,
            )
            .unwrap();
        engine
            .observe(
                &f,
                sess.observe("甲丙戊", false, 12_000),
                now + 12 * core::TICKS_PER_SEC,
            )
            .unwrap();
        let items_mid =
            core::history_from(engine.store.chains.values().map(std::sync::Arc::as_ref));
        let mut mid_dels: Vec<_> =
            core::ranking::recommendations(&items_mid, now + 20 * core::TICKS_PER_SEC)
                .into_iter()
                .filter(|r| r.item.snapshot.kind == KIND_DELETION)
                .map(|r| r.item.snapshot.text.to_string())
                .collect();
        mid_dels.sort();
        assert_eq!(mid_dels, ["丁", "乙"]);

        engine
            .observe(
                &f,
                sess.observe("甲戊", false, 20_000),
                now + 20 * core::TICKS_PER_SEC,
            )
            .unwrap();
        let items_bridged =
            core::history_from(engine.store.chains.values().map(std::sync::Arc::as_ref));
        let bridged_dels: Vec<_> =
            core::ranking::recommendations(&items_bridged, now + 30 * core::TICKS_PER_SEC)
                .into_iter()
                .filter(|r| r.item.snapshot.kind == KIND_DELETION)
                .map(|r| r.item.snapshot.text.to_string())
                .collect();
        assert_eq!(bridged_dels, ["乙丙丁"]);
    }

    // 3. Multi-deletion in one observation ("约好明天上午出发" -> "约明天出发") must NEVER be misclassified as a typo.
    {
        let path = dir.join("multi-del.dat");
        let mut engine = Engine::new(Store::open(&path).unwrap());
        let mut sess = Session::new("");
        let now = core::now();
        engine
            .observe(&f, sess.observe("约好明天上午出发", false, 100), now)
            .unwrap();
        engine
            .observe(
                &f,
                sess.observe("约明天出发", false, 600),
                now + 600 * core::TICKS_PER_MS,
            )
            .unwrap();
        engine.store.flush().unwrap();
        let reopened = Store::open(&path).unwrap();
        let items = core::history_from(reopened.chains.values().map(std::sync::Arc::as_ref));
        let recs = core::ranking::recommendations(&items, now + 10 * core::TICKS_PER_SEC);
        assert!(recs.iter().any(|r| r.item.snapshot.kind == KIND_INPUT
            && r.item.snapshot.text.as_ref() == "约好明天上午出发"));
        assert!(recs.iter().any(
            |r| r.item.snapshot.kind == KIND_DELETION && r.item.snapshot.text.as_ref() == "好"
        ));
        assert!(recs
            .iter()
            .any(|r| r.item.snapshot.kind == KIND_DELETION
                && r.item.snapshot.text.as_ref() == "上午"));
    }

    // 4. Substantial rewrite sharing a prefix ("我明天去" -> "我已经到了") keeps BOTH versions on disk.
    {
        let path = dir.join("substantial-rewrite.dat");
        let mut engine = Engine::new(Store::open(&path).unwrap());
        let mut sess = Session::new("");
        let now = core::now();
        engine
            .observe(&f, sess.observe("我明天去", false, 100), now)
            .unwrap();
        engine
            .observe(
                &f,
                sess.observe("我已经到了", false, 600),
                now + 600 * core::TICKS_PER_MS,
            )
            .unwrap();
        engine.store.flush().unwrap();
        let reopened = Store::open(&path).unwrap();
        let items = core::history_from(reopened.chains.values().map(std::sync::Arc::as_ref));
        let recs = core::ranking::recommendations(&items, now + 10 * core::TICKS_PER_SEC);
        assert!(recs
            .iter()
            .any(|r| r.item.snapshot.kind == KIND_INPUT
                && r.item.snapshot.text.as_ref() == "我明天去"));
        assert!(recs
            .iter()
            .any(|r| r.item.snapshot.kind == KIND_INPUT
                && r.item.snapshot.text.as_ref() == "我已经到了"));
        assert!(recs
            .iter()
            .any(|r| r.item.snapshot.kind == KIND_DELETION
                && r.item.snapshot.text.as_ref() == "明天去"));
    }

    // 5. Thinking pause + prefix/infix insertion in the same draft updates one unified input ticket.
    {
        let mut engine = Engine::new(Store::in_memory(Default::default()));
        let mut sess = Session::new("");
        let now = core::now();
        engine
            .observe(&f, sess.observe("下午三点", false, 100), now)
            .unwrap();
        engine
            .observe(
                &f,
                sess.observe("下午三点开会", false, 45_000),
                now + 45 * core::TICKS_PER_SEC,
            )
            .unwrap();
        engine
            .observe(
                &f,
                sess.observe("通知：下午三点开会", false, 52_000),
                now + 52 * core::TICKS_PER_SEC,
            )
            .unwrap();
        let items = core::history_from(engine.store.chains.values().map(std::sync::Arc::as_ref));
        let inputs: Vec<_> = core::ranking::recommendations(&items, now + 60 * core::TICKS_PER_SEC)
            .into_iter()
            .filter(|r| r.item.snapshot.kind == KIND_INPUT)
            .map(|r| r.item.snapshot.text.to_string())
            .collect();
        assert_eq!(inputs, ["通知：下午三点开会"]);
    }

    // 6. Historical split deletions already on disk (without a shared source_id, 2.944s apart) reassemble via context.
    {
        let now = core::now();
        let items = vec![
            Item {
                chain: "c1".into(),
                field_key: "wx:1".into(),
                snapshot: Snapshot {
                    id: "s1".into(),
                    kind: KIND_DELETION,
                    created_at: now,
                    seen_at: now,
                    text: "验证分段退格稿".into(),
                    app: "Weixin".into(),
                    context_before: "合成样本前缀".into(),
                    context_after: String::new(),
                    source_start: -1,
                    ..Default::default()
                }
                .into(),
                recovered: false,
                pinned: false,
                use_count: 0,
                last_used_at: 0,
                category: Default::default(),
                members: vec![],
            },
            Item {
                chain: "c2".into(),
                field_key: "wx:1".into(),
                snapshot: Snapshot {
                    id: "s2".into(),
                    kind: KIND_DELETION,
                    created_at: now + 2_944 * core::TICKS_PER_MS,
                    seen_at: now + 2_944 * core::TICKS_PER_MS,
                    text: "合成样本前缀".into(),
                    app: "Weixin".into(),
                    context_before: String::new(),
                    context_after: String::new(),
                    source_start: -1,
                    ..Default::default()
                }
                .into(),
                recovered: false,
                pinned: false,
                use_count: 0,
                last_used_at: 0,
                category: Default::default(),
                members: vec![],
            },
        ];
        let recs = core::ranking::recommendations(&items, now + 10 * core::TICKS_PER_SEC);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].item.snapshot.text.as_ref(), FULL);
        assert_eq!(recs[0].item.members.len(), 2);
    }

    // 7. Tail small typo backspace ("起") + long sentence continuation in one burst merges cleanly and strips "起".
    for two_step in [true, false] {
        let mut engine = Engine::new(Store::in_memory(Default::default()));
        let mut sess = Session::new("");
        let now = core::now();
        engine
            .observe(&f, sess.observe("跨进程压测：今天天起", false, 100), now)
            .unwrap();
        if two_step {
            engine
                .observe(
                    &f,
                    sess.observe("跨进程压测：今天天", false, 280),
                    now + 180 * core::TICKS_PER_MS,
                )
                .unwrap();
        }
        engine
            .observe(
                &f,
                sess.observe(
                    "跨进程压测：今天天气真好，整段提示词必须无缝合并且不丢稿。",
                    false,
                    460,
                ),
                now + 360 * core::TICKS_PER_MS,
            )
            .unwrap();
        assert!(
            !engine
                .store
                .chains
                .values()
                .flat_map(|c| &c.versions)
                .any(|v| v.kind == KIND_DELETION && v.text.as_ref() == "起"),
            "transient tail typo deletion must be stripped (two_step={two_step})"
        );
        let items = core::history_from(engine.store.chains.values().map(std::sync::Arc::as_ref));
        let inputs: Vec<_> = core::ranking::recommendations(&items, now + 10 * core::TICKS_PER_SEC)
            .into_iter()
            .filter(|r| r.item.snapshot.kind == KIND_INPUT)
            .map(|r| r.item.snapshot.text.to_string())
            .collect();
        assert_eq!(
            inputs,
            ["跨进程压测：今天天气真好，整段提示词必须无缝合并且不丢稿。"]
        );
    }

    fs::remove_dir_all(dir).unwrap();
}
