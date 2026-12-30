use super::{candidate, event, fold, ranked};
use global_undo::core::{Item, KIND_DELETION, KIND_INPUT};
use std::sync::Arc;

type Ticket = (Vec<String>, String);

fn check_permutations(items: &mut [Item], start: usize, expected: &[Ticket]) {
    if start < items.len() {
        for i in start..items.len() {
            items.swap(start, i);
            check_permutations(items, start + 1, expected);
            items.swap(start, i);
        }
        return;
    }

    let now = items.iter().map(|i| i.snapshot.seen_at).max().unwrap() + 1;
    let history = candidate(items, now);
    let actual = |rows: &[&Item]| {
        fold(&history, rows)
            .into_iter()
            .map(|stack| {
                let mut ids = Vec::new();
                for index in stack.indices {
                    let row = rows[index];
                    if row.members.is_empty() {
                        ids.push(row.snapshot.id.clone());
                    } else {
                        ids.extend(row.members.iter().map(|item| item.snapshot.id.clone()));
                    }
                }
                ids.sort();
                (ids, stack.text)
            })
            .collect::<Vec<Ticket>>()
    };

    let mut recovered = actual(&ranked(&history));
    let mut grouped: Vec<_> = history
        .groups
        .iter()
        .flat_map(|group| actual(&group.rows.iter().map(Arc::as_ref).collect::<Vec<_>>()))
        .collect();
    recovered.sort();
    grouped.sort();
    let input_order: Vec<_> = items.iter().map(|item| &item.snapshot.id).collect();
    assert_eq!(recovered, expected, "找回视图输入顺序 {input_order:?}");
    assert_eq!(grouped, expected, "分组视图输入顺序 {input_order:?}");
}

fn standalone(items: &[Item]) -> Vec<Ticket> {
    let mut expected: Vec<_> = items
        .iter()
        .map(|item| {
            (
                vec![item.snapshot.id.clone()],
                item.snapshot.text.to_string(),
            )
        })
        .collect();
    expected.sort();
    expected
}

#[test]
fn independently_keep_simultaneous_full_snapshots_under_every_permutation() {
    let texts = [
        "明天把备用钥匙交接给值班室",
        "明天把备用钥匙交接给值班室保管",
        "明天把备用钥匙交接给值班室保管并登记",
    ];
    for ids in [["a", "b", "c"], ["z", "w", "a"]] {
        let mut items =
            std::array::from_fn::<_, 3, _>(|i| event(ids[i], KIND_INPUT, texts[i], "", "", 4_000));
        let expected = standalone(&items);
        check_permutations(&mut items, 0, &expected);
    }
}

#[test]
fn earlier_full_snapshot_cannot_choose_between_simultaneous_continuations() {
    let first = "明天把备用钥匙交接给值班室";
    let mut items = [
        event("mid", KIND_INPUT, first, "", "", 0),
        event(
            "z",
            KIND_INPUT,
            "明天把备用钥匙交接给值班室保管",
            "",
            "",
            4_000,
        ),
        event(
            "a",
            KIND_INPUT,
            "明天把备用钥匙交接给值班室登记",
            "",
            "",
            4_000,
        ),
    ];
    let expected = standalone(&items);
    check_permutations(&mut items, 0, &expected);
    // Windows 时间戳可精确到 100 纳秒，但同一毫秒里的不同采集顺序不表示续写方向。
    items[2].snapshot.seen_at += 9_999;
    items[2].snapshot.created_at += 9_999;
    check_permutations(&mut items, 0, &expected);
}

#[test]
fn simultaneous_deletion_and_one_revision_keep_the_supported_direction() {
    let first = "明天在图书馆门口等候取件";
    let latest = "明天在食堂门口等候取件";
    let ms = 4_000;
    let mut items = [
        event("a", KIND_INPUT, first, "", "", 0),
        event("d", KIND_DELETION, "图书馆", "明天在", "门口等候取件", ms),
        event("b", KIND_INPUT, latest, "", "", ms),
    ];
    let expected = [(vec!["a".into(), "b".into(), "d".into()], latest.into())];
    check_permutations(&mut items, 0, &expected);

    let another = event("c", KIND_INPUT, "明天在车站门口等候取件", "", "", ms);
    let mut ambiguous = items.to_vec();
    ambiguous.push(another);
    let expected = standalone(&ambiguous);
    check_permutations(&mut ambiguous, 0, &expected);
}
