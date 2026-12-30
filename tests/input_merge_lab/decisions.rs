use super::{candidate, event, fold, ranked, Arc};
use global_undo::core::{
    self, engine::Engine, session::Session, store::Store, Field, KIND_INPUT, TICKS_PER_MS,
};
use std::fs;

// 走采集、写盘、关闭、重开和两种展示路径，不能只在合成快照上做对。
#[test]
fn decision_change_through_store() {
    let base = event("seed", KIND_INPUT, "", "", "", 0).snapshot.seen_at;
    let dir = std::env::temp_dir().join(format!("merge-decision-{}", core::id()));
    let path = dir.join("records.dat");
    let mut expected = vec![];
    {
        let mut engine = Engine::new(Store::open(&path).unwrap());
        for (left, old, new, right) in [
            ("会议决定", "批准", "终止", "试运行，请归档。"),
            ("审批结论为", "同意", "拒绝", "，通知项目组"),
            ("本轮指定", "张明", "李强", "作为负责人"),
            ("本次负责人为张", "华", "林", "，请核实"),
            ("审核状态为", "启用", "禁用", "，请复核"),
            ("项目执行结论：", "推进", "搁置", "，周五复议"),
            ("审批结论为", "", "不", "同意，通知项目组"),
            ("审批结论为", "不", "", "同意，通知项目组"),
        ] {
            for (ms, backspace) in [
                (500, false),
                (700, true),
                (4_101, false),
                (1_380_000, false),
            ] {
                let key = format!("case-{}", expected.len());
                // 让原文在不同用例间唯一，避免现有的近时同文去重影响判定。
                let field = Field {
                    key: key.clone(),
                    app: "editor.exe".into(),
                    title: "合成审批".into(),
                    label: "正文".into(),
                };
                let mut session = Session::new("");
                let prefix = format!("工单{} {left}", expected.len());
                let first = format!("{prefix}{old}{right}");
                let last = format!("{prefix}{new}{right}");
                let mut frames = vec![(100, first.clone())];
                if backspace && !old.is_empty() && !new.is_empty() {
                    frames.push((400, format!("{prefix}{right}")));
                }
                frames.push((ms, last.clone()));
                for (at, value) in frames {
                    engine
                        .observe(
                            &field,
                            session.observe(&value, false, at),
                            base + at as i64 * TICKS_PER_MS,
                        )
                        .unwrap();
                }
                expected.push((key, first, last));
            }
        }
        engine.store.flush().unwrap();
    }
    let bytes = fs::read(&path).unwrap();
    let reopened = Store::open(&path).unwrap();
    let raw = core::history_from(reopened.chains.values().map(Arc::as_ref));
    let mut both = 0;
    for (i, (key, first, last)) in expected.iter().enumerate() {
        let records = raw
            .iter()
            .filter(|r| r.field_key.as_str() == key)
            .cloned()
            .collect::<Vec<_>>();
        let h = candidate(&records, base + 1_400_000 * TICKS_PER_MS);
        let originals = h.originals();
        let grouped = h
            .groups
            .iter()
            .flat_map(|g| h.grouped_rows(g))
            .collect::<Vec<_>>();
        let mut stored = reopened
            .chains
            .values()
            .filter(|c| &c.field_key == key)
            .flat_map(|c| &c.versions)
            .filter(|s| s.kind != core::KIND_TYPO)
            .map(|s| (&s.id, s.text.as_ref()))
            .collect::<Vec<_>>();
        stored.sort();
        let mut actual = originals
            .iter()
            .map(|r| (&r.snapshot.id, r.snapshot.text.as_ref()))
            .collect::<Vec<_>>();
        actual.sort();
        assert_eq!(stored, actual, "{key}");
        let saved = |text: &str| stored.iter().any(|(_, s)| *s == text);
        let pair = (saved(first), saved(last));
        println!(
            "{key} 前后完整原稿 {pair:?} {:?}",
            stored.iter().map(|v| v.1).collect::<Vec<_>>()
        );
        assert_eq!(
            pair,
            match i {
                0..24 => (true, true),
                24..28 => (false, true),
                _ => (true, false),
            },
            "{key}"
        );
        if i >= 28 {
            assert!(saved("不"));
        }
        both += usize::from(pair == (true, true));
        for text in [first, last] {
            if saved(text) {
                assert!(
                    grouped.iter().any(|r| r.snapshot.text.as_ref() == text),
                    "{key} 分组缺少 {text}"
                );
            }
        }
    }
    assert_eq!(both, 24);
    drop(reopened);
    assert_eq!(bytes, fs::read(&path).unwrap());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn edits_away_from_a_decision_are_still_mergeable() {
    for (first, last) in [
        (
            "批准试运行，周五在展馆门口集合",
            "批准试运行，周五在食堂门口集合",
        ),
        ("请负责人核对本周巡检清单。", "请负责人核对本周巡检清单！"),
        ("审核通过，明天在餐厅见面", "审核通过，明天在餐厅准时见面"),
    ] {
        assert!(
            !core::revision::separate_drafts(first, last),
            "{first} → {last}"
        );
    }
}

#[test]
fn independent_changes_without_form_labels() {
    let mut failed = vec![];
    for (left, old, new, right) in [
        ("本次申请", "已", "未", "通过初步审查"),
        ("项目目前", "没有", "已经", "通过复审"),
        ("本轮试验", "准许", "禁止", "使用此材料"),
        ("服务中心", "受理", "拒绝", "本次申请"),
        ("与会代表", "同意", "反对", "延长工期"),
        ("管理部门", "批准", "驳回", "重建请求"),
        ("本次投票", "支持", "反对", "调整章程"),
        ("操作人员", "可以", "不得", "更改设置"),
    ] {
        for (from, to) in [(old, new), (new, old)] {
            let before = format!("{left}{from}{right}");
            let after = format!("{left}{to}{right}");
            assert!(
                core::revision::separate_drafts(&before, &after),
                "{before} → {after}"
            );
            for ms in [4_001, 1_380_000] {
                let a = event("a", KIND_INPUT, &before, "", "", 0);
                let d = event("d", core::KIND_DELETION, from, left, right, ms);
                let b = event("b", KIND_INPUT, &after, "", "", ms);
                let now = b.snapshot.seen_at + 1;
                let h = candidate(&[a, d, b], now);
                for rows in [
                    ranked(&h),
                    h.groups[0].rows.iter().map(Arc::as_ref).collect(),
                ] {
                    let stacks = fold(&h, &rows);
                    if !stacks.iter().any(|s| s.text == before)
                        || !stacks.iter().any(|s| s.text == after)
                    {
                        failed.push(format!("{ms} {before} → {after} {stacks:?}"));
                    }
                }
            }
        }
    }
    assert!(failed.is_empty(), "{failed:#?}");
}
