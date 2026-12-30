use super::{candidate, event, fold, ranked};
use global_undo::core::{
    self, engine::Engine, session::Session, store::Store, Field, KIND_DELETION, KIND_INPUT,
    TICKS_PER_MS,
};
use std::{fs, sync::Arc};

#[test]
fn contextual_line_break_deletion_survives_reopen() {
    let left = "请复核这份清单";
    let right = "周五之前确认";
    // 同一帧删去换行并补入逗号。单纯退格会保留旧稿和删除事件，
    // Session 只在补入新内容时生成新版输入。
    let joined = format!("{left}，{right}");
    for newline in ["\n", "\r\n"] {
        let original_text = format!("{left}{newline}{right}");
        let dir = std::env::temp_dir().join(format!("globalundo-newline-{}", core::id()));
        let path = dir.join("records.dat");
        let base = event("seed", KIND_INPUT, "", "", "", 0).snapshot.seen_at;
        let at = |ms: u64| base + ms as i64 * TICKS_PER_MS;
        {
            let mut engine = Engine::new(Store::open(&path).unwrap());
            let mut session = Session::new("");
            let field = Field {
                key: "lab-newline-field".into(),
                app: "editor.exe".into(),
                title: "合成清单".into(),
                label: "正文".into(),
            };
            for (ms, text) in [(100, original_text.as_str()), (1_380_000, joined.as_str())] {
                engine
                    .observe(&field, session.observe(text, false, ms), at(ms))
                    .unwrap();
            }
            engine.store.flush().unwrap();
        }

        let bytes = fs::read(&path).unwrap();
        let reopened = Store::open(&path).unwrap();
        let raw = core::history_from(reopened.chains.values().map(Arc::as_ref));
        let removed = raw
            .iter()
            .find(|item| {
                item.snapshot.kind == KIND_DELETION && item.snapshot.text.as_ref() == newline
            })
            .expect("隔离库保留原始换行字符");
        assert_eq!(removed.snapshot.context_before, left);
        assert_eq!(removed.snapshot.context_after, right);
        assert_eq!(removed.snapshot.seen_at, at(1_380_000));
        let h = candidate(&raw, at(1_380_001));
        assert_eq!(h.groups.len(), 1);
        for rows in [
            ranked(&h),
            h.groups[0].rows.iter().map(Arc::as_ref).collect(),
        ] {
            let stacks = fold(&h, &rows);
            for (text, kind) in [
                (original_text.as_str(), KIND_INPUT),
                (joined.as_str(), KIND_INPUT),
                (newline, KIND_DELETION),
            ] {
                let stack = stacks
                    .iter()
                    .find(|stack| stack.text == text)
                    .unwrap_or_else(|| panic!("缺少独立票据 {text:?}，实际 {stacks:?}"));
                assert_eq!(stack.indices.len(), 1);
                assert_eq!(rows[stack.head].snapshot.kind, kind);
                if kind == KIND_DELETION {
                    assert_eq!(rows[stack.head].snapshot.id, removed.snapshot.id);
                }
            }
        }
        drop(reopened);
        assert_eq!(fs::read(&path).unwrap(), bytes);
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn unrelated_whitespace_is_only_filtered_in_groups() {
    let raw = [
        event("spaces", KIND_DELETION, " \t", "请复核", "周五确认", 100),
        event("blank", KIND_DELETION, "\r\n", "", "", 200),
        event("blank-input", KIND_INPUT, "\n", "请复核", "周五确认", 300),
    ];
    let h = candidate(&raw, raw[2].snapshot.seen_at + 1);
    assert_eq!(h.originals().len(), 3);
    assert_eq!(h.apps[0].2, 3);
    for original in &raw {
        assert_eq!(
            h.ticket_by_id(&original.snapshot.id).unwrap().snapshot.text,
            original.snapshot.text
        );
    }
    assert!(h.ranked.is_empty());
    assert!(h.groups.iter().all(|group| group.rows.is_empty()));
}

#[test]
fn plain_backspace_keeps_line_break_and_prior_text_without_an_invented_input() {
    for (left, sep, right) in [
        ("会议通知", "\n", "请按时到场"),
        ("", "\r\n", "请按时到场"),
        ("会议通知", "\n", ""),
        ("前一段", "\n\n", "后一段"),
    ] {
        let mut engine = Engine::new(Store::in_memory(Default::default()));
        let mut session = Session::new("");
        let field = Field {
            key: "plain".into(),
            app: "editor.exe".into(),
            title: "普通退格".into(),
            label: "正文".into(),
        };
        let base = event("seed", KIND_INPUT, "", "", "", 0).snapshot.seen_at;
        let before = format!("{left}{sep}{right}");
        let after = format!("{left}{right}");
        for (at, doc) in [(100, &before), (800, &after)] {
            engine
                .observe(
                    &field,
                    session.observe(doc, false, at),
                    base + at as i64 * TICKS_PER_MS,
                )
                .unwrap();
        }
        let raw = core::history_from(engine.store.chains.values().map(Arc::as_ref));
        let h = candidate(&raw, base + 1000 * TICKS_PER_MS);
        for rows in [
            ranked(&h),
            h.groups[0].rows.iter().map(Arc::as_ref).collect(),
        ] {
            let result = fold(&h, &rows);
            assert_eq!(result.len(), 2, "{before:?} {result:?}");
            assert!(result.iter().any(|s| s.text == before));
            assert!(result.iter().any(
                |s| s.text == sep && core::ranking::deleted_line_break(&rows[s.head].snapshot)
            ));
        }
    }
}
