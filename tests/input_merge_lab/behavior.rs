use super::{
    core, event, fold, ranked, Arc, History, Item, KIND_DELETION as D, KIND_INPUT as I,
    TICKS_PER_MS,
};
use core::{engine::Engine, session::Session, store::Store, Field};
use std::collections::BTreeSet;

#[test]
fn midnight_app_group_and_filter_boundaries() {
    let first = "准备会议材料交接";
    let mut x = event("a", I, first, "", "", 53_999_800);
    x.snapshot.app = "EDITOR.EXE".into();
    let p = event("p", I, "完毕", first, "", 54_000_200);
    let mut y = event("y", I, "另一程序的消息", "", "", 54_000_400);
    y.snapshot.app = "chat.exe".into();
    let mut z = event("z", I, "较早的独立工单", "", "", 100);
    z.snapshot.app = "Editor".into();
    z.field_key = "other".into();
    let now = y.snapshot.seen_at + 1;
    let h = History::new(vec![z, x, p, y].into(), now);
    assert_eq!(
        h.groups.iter().map(|g| g.app.as_str()).collect::<Vec<_>>(),
        ["chat", "editor", "editor"]
    );
    let mut ids = vec![];
    for g in &h.groups {
        let rows = g.rows.iter().map(Arc::as_ref).collect::<Vec<_>>();
        for s in fold(&h, &rows) {
            ids.push(rows[s.head].snapshot.id.as_str());
        }
    }
    assert_eq!(ids, ["y", "p", "a", "z"]);
    let rows = ranked(&h);
    let editor = rows
        .iter()
        .copied()
        .filter(|r| core::process_key(&r.snapshot.app) == "editor")
        .collect::<Vec<_>>();
    assert_eq!(editor.len(), 2);
    let b = fold(&h, &editor);
    assert_eq!(b.len(), 2);
    assert!(b.iter().any(|s| s.text == "准备会议材料交接完毕"));
}

// 数据层的选择契约。按 src/app/selection.rs 的规则核对实体，未执行 UI 命令。
fn targets(row: &Item) -> (BTreeSet<&str>, BTreeSet<&str>) {
    let chains = std::iter::once(row)
        .chain(&row.members)
        .map(|m| m.chain.as_str())
        .collect();
    let versions = if row.snapshot.id.starts_with("merged:") {
        row.members
            .iter()
            .map(|m| m.snapshot.id.as_str())
            .filter(|id| !id.starts_with("merged:"))
            .collect()
    } else {
        BTreeSet::from([row.snapshot.id.as_str()])
    };
    (chains, versions)
}

#[test]
fn search_old_word_and_target_only_selected_version() {
    let a = event("a", I, "明天在图书馆门口见面", "", "", 0);
    let d = event("d", D, "图书馆", "明天在", "门口见面", 1_380_000);
    let b = event("b", I, "明天在餐厅门口见面", "", "", 1_380_000);
    let now = b.snapshot.seen_at + 1;
    let h = History::new(vec![a, d, b].into(), now);
    for rows in [
        ranked(&h),
        h.groups[0].rows.iter().map(Arc::as_ref).collect(),
    ] {
        let stacks = fold(&h, &rows);
        assert_eq!(stacks.len(), 1);
        let top = &stacks[0];
        assert_eq!(top.text, "明天在餐厅门口见面");
        assert_eq!(
            targets(rows[top.head]),
            (BTreeSet::from(["b"]), BTreeSet::from(["b"]))
        );
        let hits = top
            .indices
            .iter()
            .map(|&i| rows[i])
            .filter(|r| r.snapshot.text.contains("图书馆"))
            .collect::<Vec<_>>();
        assert_eq!(hits.len(), 2);
        let original = hits.into_iter().find(|r| r.snapshot.kind == I).unwrap();
        assert_eq!(original.snapshot.text.as_ref(), "明天在图书馆门口见面");
        assert_eq!(
            targets(original),
            (BTreeSet::from(["a"]), BTreeSet::from(["a"]))
        );
    }
    assert_eq!(h.saved_count, 0);
    assert_eq!(h.clipboard_count, 0);
}

#[test]
fn patch_copy_preserves_a_virtual_ticket_and_its_individual_fragments() {
    let a = event("a", I, "准备下午开会", "", "", 0);
    let p = event("p", I, "资料", "准备", "下午开会", 1500);
    let q = event("q", I, "用的", "准备资料", "下午开会", 1_200_000);
    let now = q.snapshot.seen_at + 1;
    let h = History::new(vec![a, p, q].into(), now);
    for rows in [
        ranked(&h),
        h.groups[0].rows.iter().map(Arc::as_ref).collect(),
    ] {
        let stacks = fold(&h, &rows);
        assert_eq!(stacks.len(), 1);
        let top = &stacks[0];
        assert_eq!(top.text, "准备资料用的下午开会");
        assert_eq!(
            targets(rows[top.head]),
            (BTreeSet::from(["q"]), BTreeSet::from(["q"]))
        );
        let combined = rows
            .iter()
            .find(|r| r.snapshot.id.starts_with("merged:"))
            .unwrap();
        let expected = BTreeSet::from(["a", "p"]);
        assert_eq!(targets(combined), (expected.clone(), expected));
        assert_eq!(core::ranking::visible_members(combined).len(), 2);
    }
}

fn feed(frames: &[(u64, &str, bool)]) -> History {
    let mut engine = Engine::new(Store::in_memory(Default::default()));
    let mut session = Session::new("");
    let field = Field {
        key: "frames".into(),
        app: "editor.exe".into(),
        title: "合成记录".into(),
        label: "编辑".into(),
    };
    let base = event("seed", I, "", "", "", 0).snapshot.seen_at;
    for &(ms, doc, ime) in frames {
        engine
            .observe(
                &field,
                session.observe(doc, ime, ms),
                base + ms as i64 * TICKS_PER_MS,
            )
            .unwrap();
    }
    let raw = core::history_from(engine.store.chains.values().map(Arc::as_ref));
    History::new(
        raw.into(),
        base + (frames.last().unwrap().0 as i64 + 1) * TICKS_PER_MS,
    )
}

#[test]
fn segmented_clear_in_both_directions_and_ime_submit() {
    for (part, ime) in [
        ("原稿前半", false),
        ("和后半", false),
        ("原稿前半和后半", true),
    ] {
        let h = feed(&[
            (
                100,
                if ime {
                    "原稿前半"
                } else {
                    "原稿前半和后半"
                },
                false,
            ),
            (1800, part, ime),
            (3244, "", false),
            (3400, "不同的新稿", false),
        ]);
        for rows in [
            ranked(&h),
            h.groups[0].rows.iter().map(Arc::as_ref).collect(),
        ] {
            let stacks = fold(&h, &rows);
            assert_eq!(
                stacks.iter().map(|s| s.text.as_str()).collect::<Vec<_>>(),
                ["不同的新稿", "原稿前半和后半"],
                "{part} {ime} {stacks:?}"
            );
            if !ime {
                let row = rows[stacks[1].head];
                for text in ["原稿前半", "和后半"] {
                    assert!(row.members.iter().any(|m| m.snapshot.text.as_ref() == text));
                }
            }
        }
    }
}

#[test]
fn backspace_and_replace_then_start_new_draft() {
    for (first, mid, last) in [
        ("明天在图书馆见面", "明天在图书馆见", "明天在图书馆见吧"),
        ("请完成北门巡检", "", "南门明天关闭"),
    ] {
        let h = feed(&[
            (100, first, false),
            (900, mid, false),
            (1200, last, false),
            (2200, "", false),
            (2400, "后续事项另行通知", false),
        ]);
        for rows in [
            ranked(&h),
            h.groups[0].rows.iter().map(Arc::as_ref).collect(),
        ] {
            let stacks = fold(&h, &rows);
            assert!(stacks.iter().any(|s| s.text == last), "{stacks:?}");
            assert!(stacks.iter().any(|s| s.text == "后续事项另行通知"));
            if mid.is_empty() {
                assert!(stacks.iter().any(|s| s.text == first));
            }
        }
    }
}

#[test]
fn hidden_recovery_breaks_continuity() {
    let first = "明天在图书馆门口集合";
    let mut x = event("x", D, "已处理的旧片段", "记录", "结束", 500_000);
    x.recovered = true;
    let p = event("p", I, "准时", "明天在图书馆门口", "集合", 1_380_000);
    let now = p.snapshot.seen_at + 1;
    let h = History::new(vec![event("a", I, first, "", "", 0), x, p].into(), now);
    let rows = ranked(&h);
    assert_eq!(rows.len(), 2);
    assert_eq!(fold(&h, &rows).len(), 2);
    let grouped = h.groups[0].rows.iter().map(Arc::as_ref).collect::<Vec<_>>();
    assert_eq!(fold(&h, &grouped).len(), grouped.len());
}

// 上轮的六组意图反例已明确要求两份全文都能直接找回。
#[test]
fn keep_both_decisions_and_reassignments() {
    for (first, old, new, left, right) in [
        (
            "会议决定批准试运行，请归档。",
            "批准",
            "终止",
            "会议决定",
            "试运行，请归档。",
        ),
        (
            "本轮指定张明作为负责人",
            "张明",
            "李强",
            "本轮指定",
            "作为负责人",
        ),
        (
            "审批结论为同意，通知项目组",
            "同意",
            "拒绝",
            "审批结论为",
            "，通知项目组",
        ),
    ] {
        let last = format!("{left}{new}{right}");
        for ms in [4_001, 1_380_000] {
            let a = event("a", I, first, "", "", 0);
            let d = event("d", D, old, left, right, ms);
            let b = event("b", I, &last, "", "", ms);
            let now = b.snapshot.seen_at + 1;
            let h = History::new(vec![a, d, b].into(), now);
            for (view, rows) in [
                ("找回", ranked(&h)),
                ("分组", h.groups[0].rows.iter().map(Arc::as_ref).collect()),
            ] {
                let result = fold(&h, &rows);
                println!(
                    "决策保护 {view} {old}→{new} {ms}ms 核心={} 完整候选={}",
                    rows.len(),
                    result.len()
                );
                assert!(result.iter().any(|s| s.text == last));
                assert!(
                    result.iter().any(|s| s.text == first),
                    "{view} {ms} {result:?}"
                );
                assert!(rows.iter().any(|r| r.snapshot.text.as_ref() == first
                    || r.members.iter().any(|m| m.snapshot.text.as_ref() == first)));
            }
        }
    }
}

#[test]
fn replace_entire_draft_without_empty_observation() {
    let first = "明天上午把申请交给负责人";
    let second = "地铁将在周末暂时停运";
    let next = "记得提前预约车辆";
    let h = feed(&[
        (100, first, false),
        (10_000, second, false),
        (10_900, "", false),
        (12_000, next, false),
    ]);
    for rows in [
        ranked(&h),
        h.groups[0].rows.iter().map(Arc::as_ref).collect(),
    ] {
        let stacks = fold(&h, &rows);
        for text in [first, second, next] {
            assert!(stacks.iter().any(|s| s.text == text), "{stacks:?}");
        }
    }
}

#[test]
fn vary_context_lengths_unicode_and_change_one_signal() {
    // 遍历上下文截断点，两边各 0 到 31 个汉字。独立拼出预期全文。
    // 每种输入有三个反例，只改变左锚点、输入框或新编号中的一个。
    let mut groups = 0;
    for i in 0..32 {
        for j in 0..32 {
            let left = format!("📮{}", "甲".repeat(i));
            let right = format!("{}👋", "乙".repeat(j));
            if i + j < 2 {
                continue;
            }
            let before = format!("{left}展馆{right}");
            let latest = format!("{left}会场{right}");
            let l = if i <= 22 {
                left.clone()
            } else {
                "甲".repeat(i.min(24))
            };
            let r = if j <= 22 {
                right.clone()
            } else {
                "乙".repeat(j.min(24))
            };
            for mode in 0..4 {
                let a = event("a", I, &before, "", "", 0);
                let mut d = event("d", D, "展馆", &l, &r, 1_380_000);
                let mut b = event("b", I, &latest, "", "", 1_380_000);
                match mode {
                    1 => d.snapshot.context_before.push('错'),
                    2 => b.field_key = "other".into(),
                    3 => b.snapshot.text = format!("{left}会场９{right}").into(),
                    _ => {}
                }
                let now = b.snapshot.seen_at + 1;
                let h = History::new(vec![a, d, b].into(), now);
                assert_eq!(h.originals().len(), 3);
                let shown = h.grouped_rows(&h.groups[0]);
                assert_eq!(shown.len(), if mode == 0 { 1 } else { 3 });
                if mode == 0 {
                    assert_eq!(shown[0].snapshot.text.as_ref(), latest);
                }
                for rows in [
                    ranked(&h),
                    h.groups[0].rows.iter().map(Arc::as_ref).collect(),
                ] {
                    let stacks = fold(&h, &rows);
                    assert_eq!(rows.len(), 3);
                    if mode == 0 {
                        assert_eq!(stacks.len(), 1, "{i} {j} {stacks:?}");
                        assert_eq!(stacks[0].text, latest);
                        assert_eq!(stacks[0].indices, [0, 1, 2]);
                    } else {
                        assert_eq!(stacks.len(), 3, "{i} {j} {mode} {stacks:?}");
                    }
                }
                groups += 1;
            }
        }
    }
    assert_eq!(groups, 4084);
}
