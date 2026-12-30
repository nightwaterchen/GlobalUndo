use global_undo::{
    backend::History,
    core::{
        ranking, ClipFormats, Item, Snapshot, KIND_CLIPBOARD, KIND_DELETION, KIND_INPUT,
        TICKS_PER_SEC,
    },
};
use std::sync::Arc;

fn sample(id: &str, seconds: i64, text: &str) -> Item {
    let noon = chrono::NaiveDate::from_ymd_opt(2026, 12, 22)
        .unwrap()
        .and_hms_opt(12, 0, 0)
        .unwrap()
        .and_local_timezone(chrono::Local)
        .single()
        .unwrap();
    let at = 621_355_968_000_000_000 + (noon.timestamp() + seconds) * TICKS_PER_SEC;
    Item {
        chain: id.into(),
        field_key: "draft".into(),
        snapshot: Snapshot {
            id: id.into(),
            app: "Editor.exe".into(),
            title: "会议稿".into(),
            field: "正文".into(),
            text: text.into(),
            kind: KIND_INPUT,
            created_at: at,
            seen_at: at,
            input_observed_at: Some(at),
            source_start: -1,
            ..Default::default()
        }
        .into(),
        ..Default::default()
    }
}

fn history(items: Vec<Item>) -> History {
    let now = items.iter().map(Item::active_at).max().unwrap();
    let count = items.len();
    let history = History::new(items.into(), now);
    let mut leaves = Vec::new();
    for group in &history.groups {
        for row in history.grouped_rows(group) {
            if row.members.is_empty() {
                leaves.push(row.as_ref());
            } else {
                leaves.extend(&row.members);
            }
        }
    }
    let mut originals: Vec<_> = history.originals().iter().collect();
    originals.sort_by_key(|m| &m.snapshot.id);
    leaves.sort_by_key(|m| &m.snapshot.id);
    assert_eq!((originals.len(), leaves.len()), (count, count));
    for (a, b) in originals.iter().zip(leaves) {
        assert!(b.members.is_empty());
        assert_eq!(a.snapshot, b.snapshot);
        assert_eq!(a.chain, b.chain);
    }
    history
}

fn shown(h: &History) -> &[Arc<Item>] {
    assert_eq!(h.groups.len(), 1);
    h.grouped_rows(&h.groups[0])
}

#[test]
fn same_text_from_distinct_sources_consistently_uses_the_most_recent_context() {
    let mut originals = Vec::new();
    for k in 0..12 {
        let mut i = sample(&format!("item-{k}"), k * 600, "重复的输入内容");
        i.snapshot.source_id = format!("source-{k}");
        i.snapshot.source_start = 0;
        i.snapshot.title = format!("窗口{k}");
        originals.push(i);
    }
    for _ in 0..12 {
        originals.rotate_left(1);
        let h = history(originals.clone());
        assert_eq!(shown(&h).len(), 1);
        assert_eq!(shown(&h)[0].snapshot.title, "窗口11");
    }
}

#[test]
fn repeats_stop_at_app_and_local_day_instead_of_five_minutes() {
    for seconds in [300, 301, 9 * 3600] {
        let a = sample("a", 0, "请查收会议安排");
        let mut b = sample("b", seconds, "请查收会议安排");
        b.field_key = "other".into();
        b.snapshot.app = "editor".into();
        b.snapshot.title = "新窗口".into();
        let h = history(vec![a.clone(), b.clone()]);
        assert_eq!(shown(&h).len(), 1, "{seconds}");
        if seconds > 300 {
            let target = h.groups[0]
                .action_target(&shown(&h)[0].snapshot.id)
                .unwrap();
            assert_eq!(target.snapshot.id, "b");
            assert!(target.members.is_empty());
        }
        let mut c = sample("c", 86400, "请查收会议安排");
        c.snapshot.kind = KIND_DELETION;
        let mut d = sample("d", seconds + 10, "请查收会议安排");
        d.snapshot.app = "other.exe".into();
        let h = history(vec![d, b, a, c]);
        assert_eq!(h.groups.len(), 3);
        assert!(h.groups.iter().all(|g| h.grouped_rows(g).len() == 1));
    }
}

#[test]
fn repeat_keys_preserve_actual_paste_text_and_whitespace() {
    for (before, after, expected) in [
        ("  查收附件  ", "查收附件\n", 1),
        ("查收\r\n附件", "查收\n附件", 1),
        ("查收 附件", "查收  附件", 2),
        ("查收 附件", "查收\n附件", 2),
        ("  查收\n附件", "查收\n附件", 2),
        ("查收\n  附件", "查收\n附件", 2),
        ("AB", "ab", 2),
        (" \t", "  ", 2),
    ] {
        let mut a = sample("a", 0, before);
        let mut b = sample("b", 3600, after);
        a.snapshot.kind = KIND_CLIPBOARD;
        b.snapshot.kind = KIND_CLIPBOARD;
        b.field_key = "b".into();
        let h = history(vec![a, b]);
        assert_eq!(shown(&h).len(), expected, "{before:?}");
        assert_eq!(shown(&h)[0].snapshot.text.as_ref(), after);
        assert_eq!(h.clipboards.len(), 2);
    }
}

#[test]
fn equal_text_preserves_formats_and_respects_marked_and_attachment_boundaries() {
    let body = "相同的项目说明";
    let a = sample("a", 0, body);
    let mut b = sample("b", 600, body);
    b.snapshot.kind = KIND_DELETION;
    let mut c = sample("c", 1200, body);
    c.snapshot.kind = KIND_CLIPBOARD;
    c.snapshot.formats = Some(Arc::new(ClipFormats {
        html: b"<b>text</b>".to_vec(),
        ..Default::default()
    }));
    let h = history(vec![a.clone(), b.clone(), c.clone()]);
    assert_eq!(shown(&h).len(), 1);
    assert_eq!(shown(&h)[0].snapshot.formats, c.snapshot.formats);
    assert_eq!(ranking::visible_members(&shown(&h)[0]).len(), 2);
    assert_eq!(h.clipboards.len(), 1);
    for stage in 0..6 {
        let mut special = b.clone();
        match stage {
            0 => special.snapshot.sticky_at = 1,
            1 => special.pinned = true,
            2 => special.snapshot.label = "自定义".into(),
            3 => special.recovered = true,
            4 => special.snapshot.image = Some(Default::default()),
            _ => {
                special.snapshot.formats = Some(Arc::new(ClipFormats {
                    files: vec!["file.txt".into()],
                    ..Default::default()
                }))
            }
        }
        let h = history(vec![a.clone(), special]);
        assert_eq!(shown(&h).len(), if stage == 3 { 1 } else { 2 }, "{stage}");
    }
}

const PREFIX: &str =
    "整理讨论纪要时请结合会议材料逐项检查相关附件和文件路径，等大家确认内容没有遗漏以后，";

#[test]
fn latest_long_draft_keeps_separate_chains_and_interleaved_repetitions() {
    let first = sample("a", 0, &format!("{PREFIX}整理好文档"));
    let second = sample("b", 60, &format!("{PREFIX}整理文档"));
    let third = sample("c", 64, &format!("{PREFIX}归档文档"));
    let mut extra = sample("d", -600, &format!("  {PREFIX}归档文档"));
    extra.field_key = "extra".into();
    for items in [
        vec![first.clone(), second.clone(), third.clone(), extra.clone()],
        vec![extra, third.clone(), second, first],
    ] {
        let h = history(items);
        assert_eq!(shown(&h).len(), 1);
        let head = &shown(&h)[0];
        assert_eq!(head.snapshot, third.snapshot);
        let ids = ranking::visible_members(head)
            .iter()
            .map(|m| m.snapshot.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["b", "a", "d"]);
        let target = h.groups[0].action_target(&head.snapshot.id).unwrap();
        assert_eq!(target.chain.as_str(), "c");
        assert!(target.members.is_empty());
    }
}

#[test]
fn edits_at_an_identical_anchor_must_not_become_full_document_patches() {
    for mismatch in 0..3 {
        let mut items = vec![];
        for (id, second, end) in [("a", 0, "整理"), ("b", 3, "核对"), ("c", 7, "归档")] {
            let mut draft = sample(id, second, &format!("{PREFIX}{end}"));
            draft.snapshot.context_before = if id == "b" && mismatch == 1 {
                "其他位置"
            } else {
                "表单开头"
            }
            .into();
            if id == "b" && mismatch == 2 {
                draft.snapshot.context_after = "后文".into();
            }
            items.push(draft);
        }
        let h = history(items);
        assert_eq!(shown(&h).len(), if mismatch == 0 { 1 } else { 3 });
        assert_eq!(shown(&h)[0].snapshot.text.as_ref(), format!("{PREFIX}归档"));
        assert_eq!(shown(&h)[0].snapshot.context_before, "表单开头");
    }
}

#[test]
fn paired_deletion_must_identify_the_exact_edit_in_the_anchored_text() {
    for case in 0..6 {
        let mut old = sample("old", 0, &format!("{PREFIX}整理材料"));
        let mut new = sample("new", 4, &format!("{PREFIX}核对材料"));
        for draft in [&mut old, &mut new] {
            draft.snapshot.context_before = "表单开头".into();
        }
        let mut deleted = sample("delete", if case == 1 { 4 } else { 3 }, "整理");
        deleted.snapshot.kind = KIND_DELETION;
        let start = PREFIX.char_indices().rev().nth(23).unwrap().0;
        deleted.snapshot.context_before = PREFIX[start..].into();
        deleted.snapshot.context_after = "材料".into();
        match case {
            2 => deleted.snapshot.text = "理".into(),
            3 => deleted.snapshot.context_before = "错位".into(),
            4 => deleted.snapshot.title = "另一窗口".into(),
            5 => deleted.snapshot.context_after = "其他材料".into(),
            _ => {}
        }
        let h = history(vec![new, old, deleted]);
        assert_eq!(shown(&h).len(), if case < 2 { 1 } else { 3 }, "{case}");
        if case < 2 {
            assert_eq!(
                shown(&h)[0].snapshot.text.as_ref(),
                format!("{PREFIX}核对材料")
            );
            assert_eq!(shown(&h)[0].members.len(), 3);
            assert_eq!(
                h.groups[0].action_target("new").unwrap().chain.as_str(),
                "new"
            );
        }
    }
}

#[test]
fn identical_delete_hidden_in_input_does_not_bridge_a_clear() {
    let first = format!("{PREFIX}检查材料");
    let second = format!("{PREFIX}汇总材料");
    let a = sample("a", 0, &first);
    let mut clear = sample("clear", 2, &first);
    clear.snapshot.kind = KIND_DELETION;
    clear.snapshot.input_observed_at = None;
    let b = sample("b", 4, &second);
    let h = history(vec![b, clear, a]);
    assert_eq!(shown(&h).len(), 2);
    assert_eq!(shown(&h)[0].snapshot.text.as_ref(), second);
    assert_eq!(shown(&h)[1].snapshot.text.as_ref(), first);
}

#[test]
fn shared_preview_does_not_override_decisions_or_edit_boundaries() {
    for (left, right) in [
        ("金额为100元", "金额为101元"),
        ("还有三份", "还有四份"),
        ("同意投产", "不同意投产"),
        ("负责人为张明", "负责人为张华"),
        ("继续执行", "终止执行"),
        ("需补充\n说明", "需补充 说明"),
        (
            "请各组准备会场以及会议资料，安排好参加会议的人员和签到流程",
            "请将相关材料寄送到档案室，清理上个月的报销单并向各组反馈结果",
        ),
    ] {
        let h = history(vec![
            sample("a", 0, &format!("{PREFIX}{left}")),
            sample("b", 3, &format!("{PREFIX}{right}")),
        ]);
        assert_eq!(shown(&h).len(), 2, "{left}");
    }
    for boundary in 0..7 {
        let a = sample("a", 0, &format!("{PREFIX}装订文件"));
        let mut b = sample(
            "b",
            match boundary {
                0 => 61,
                1 => 0,
                _ => 5,
            },
            &format!("{PREFIX}检查文件"),
        );
        let mut items = vec![a];
        match boundary {
            2 => b.field_key = "another".into(),
            3 => b.snapshot.title = "另一个窗口".into(),
            4 => b.snapshot.field = "另一栏".into(),
            5 | 6 => {
                let mut mid = sample("mid", 2, "清空或标注的正文");
                if boundary == 5 {
                    mid.snapshot.kind = KIND_DELETION;
                } else {
                    mid.snapshot.label = "已标注".into();
                }
                items.push(mid);
            }
            _ => {}
        }
        items.push(b);
        let h = history(items);
        assert_eq!(
            shown(&h).len(),
            if boundary >= 5 { 3 } else { 2 },
            "{boundary}"
        );
    }
}
