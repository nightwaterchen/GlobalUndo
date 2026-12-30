use chrono::{Local, TimeZone};
use global_undo::{
    backend::History,
    core::{
        self, engine::Engine, session::Session, store::Store, Field, Item, KIND_DELETION,
        KIND_INPUT, TICKS_PER_MS, TICKS_PER_SEC,
    },
};
use std::{fs, sync::Arc};

const PAUSE_MS: u64 = 23 * 60 * 1_000;
const FIRST: &str = "明天在图书馆门口去看展览";
const LATEST: &str = "明天在食堂门口去看展览";
const NEXT: &str = "明天在食堂门口去看电影";
const PAYMENT: &str = "本次报销金额为1000元，请周五核对";
const NEW_PAYMENT: &str = "本次报销金额为9000元，请周五核对";

fn filetime_at_noon() -> i64 {
    let noon = Local
        .with_ymd_and_hms(2026, 6, 15, 12, 0, 0)
        .single()
        .unwrap();
    621_355_968_000_000_000 + noon.timestamp() * TICKS_PER_SEC
}

fn contains_input(row: &Item, raw: &Item) -> bool {
    std::iter::once(row).chain(row.members.iter()).any(|item| {
        item.snapshot.id == raw.snapshot.id
            && item.snapshot.kind == KIND_INPUT
            && item.snapshot.seen_at == raw.snapshot.seen_at
            && item.snapshot.text == raw.snapshot.text
    })
}

fn check_rows(
    history: &History,
    view: &str,
    rows: Vec<&Item>,
    first: &Item,
    latest: &Item,
    next: Option<&Item>,
) {
    let stacks = super::fold(history, &rows);
    let describe_a: Vec<_> = rows
        .iter()
        .map(|row| {
            (
                row.snapshot.text.as_ref(),
                row.snapshot.kind,
                row.snapshot.seen_at,
            )
        })
        .collect();
    let describe_b: Vec<_> = stacks
        .iter()
        .map(|stack| (stack.text.as_str(), &stack.indices))
        .collect();
    println!("[{view}] A {describe_a:?}，B {describe_b:?}");

    let mut indices: Vec<_> = stacks
        .iter()
        .flat_map(|stack| stack.indices.iter().copied())
        .collect();
    indices.sort_unstable();
    assert_eq!(
        indices,
        (0..rows.len()).collect::<Vec<_>>(),
        "{view} 票据丢失或重复"
    );
    assert!(stacks
        .iter()
        .all(|stack| stack.indices.contains(&stack.head)));
    let first_row = rows
        .iter()
        .position(|row| contains_input(row, first))
        .expect("A 保留初稿及其输入时间");
    let latest_row = rows
        .iter()
        .position(|row| contains_input(row, latest))
        .expect("A 保留最新稿及其输入时间");
    assert_ne!(first_row, latest_row, "{view} A 已折叠两份原始输入");
    let latest_stack = stacks
        .iter()
        .find(|stack| stack.indices.contains(&latest_row))
        .unwrap();
    assert_eq!(
        latest_stack.text.as_str(),
        latest.snapshot.text.as_ref(),
        "{view} 最新全文"
    );

    if let Some(next) = next {
        assert!(
            latest_stack.indices.contains(&first_row),
            "{view} 长暂停改词未折叠"
        );
        assert_eq!(stacks.len(), 2, "{view} 只保留上一稿和下一句两个入口");
        assert!(
            latest_stack
                .indices
                .iter()
                .any(|&i| rows[i].snapshot.kind == KIND_DELETION
                    && rows[i].snapshot.text.as_ref() == "图书馆"),
            "{view} 缺少改词时的删除"
        );
        let original = rows[first_row];
        assert!(
            original.snapshot.text == first.snapshot.text
                || core::ranking::visible_members(original)
                    .iter()
                    .any(|member| {
                        member.snapshot.id == first.snapshot.id
                            && member.snapshot.text == first.snapshot.text
                    }),
            "{view} 初稿无法展开"
        );
        let next_row = rows
            .iter()
            .position(|row| contains_input(row, next))
            .expect("A 保留下一句及其输入时间");
        assert!(
            !latest_stack.indices.contains(&next_row),
            "{view} 清空边界被跨越"
        );
        let next_stack = stacks
            .iter()
            .find(|stack| stack.indices.contains(&next_row))
            .unwrap();
        assert_eq!(
            next_stack.text.as_str(),
            next.snapshot.text.as_ref(),
            "{view} 下一句全文"
        );
    } else {
        assert_eq!(
            stacks.len(),
            rows.len(),
            "{view} 金额变化必须保留所有独立票据"
        );
        assert!(
            !latest_stack.indices.contains(&first_row),
            "{view} 金额变动被合并"
        );
    }
}

#[test]
fn paused_draft_and_similar_next_message_survive_two_reopens() {
    replay(
        "改词后清空",
        &[
            (100, FIRST),
            (PAUSE_MS, LATEST),
            (PAUSE_MS + 10_000, ""),
            (PAUSE_MS + 10_100, NEXT),
        ],
        Some(("图书馆", "明天在", "门口去看展览")),
    );
}

#[test]
fn changed_payment_amount_stays_separate_after_two_reopens() {
    replay("金额变动", &[(100, PAYMENT), (PAUSE_MS, NEW_PAYMENT)], None);
}

fn replay(name: &str, frames: &[(u64, &str)], context: Option<(&str, &str, &str)>) {
    let dir = std::env::temp_dir().join(format!("global-undo-input-merge-lab-{}", core::id()));
    let path = dir.join("records.dat");
    let base = filetime_at_noon();
    let stamp = |ms: u64| base + ms as i64 * TICKS_PER_MS;
    let field = Field {
        key: "input-merge-lab-edit".into(),
        app: "input-merge-lab.exe".into(),
        title: "合成草稿窗口".into(),
        label: "草稿".into(),
    };
    let saved = {
        let mut engine = Engine::new(Store::open(&path).unwrap());
        let mut session = Session::new("");
        for &(ms, text) in frames {
            engine
                .observe(&field, session.observe(text, false, ms), stamp(ms))
                .unwrap();
        }
        engine.store.flush().unwrap();
        engine.store.chains.clone()
    };
    let original = fs::read(&path).unwrap();
    assert!(!original.is_empty());
    for pass in 1..=2 {
        let reopened = Store::open(&path).unwrap();
        assert_eq!(
            reopened.chains, saved,
            "{name} 第 {pass} 次重开后链、原始事件标识或内容变化"
        );
        let raw = core::history_from(reopened.chains.values().map(Arc::as_ref));
        let input = |index: usize| {
            let (ms, text) = frames[index];
            raw.iter()
                .find(|item| {
                    item.snapshot.kind == KIND_INPUT
                        && item.snapshot.text.as_ref() == text
                        && item.snapshot.seen_at == stamp(ms)
                })
                .expect("原始输入全文与输入时间")
        };
        if let Some((removed, before, after)) = context {
            assert!(
                raw.iter().any(|item| {
                    let s = &item.snapshot;
                    s.kind == KIND_DELETION
                        && s.text.as_ref() == removed
                        && s.context_before == before
                        && s.context_after == after
                        && s.seen_at == stamp(frames[1].0)
                }),
                "缺少长暂停后的真实局部删除及上下文"
            );
            assert!(
                raw.iter().any(|item| {
                    let s = &item.snapshot;
                    s.kind == KIND_DELETION
                        && s.text.as_ref() == frames[1].1
                        && s.seen_at == stamp(frames[2].0)
                }),
                "缺少整框清空事件"
            );
        }
        let history = History::new(raw.clone().into(), stamp(frames.last().unwrap().0 + 1_000));
        let next = context.map(|_| input(3));
        assert_eq!(history.groups.len(), 1);
        let shown = history.grouped_rows(&history.groups[0]);
        for saved in [Some(input(0)), Some(input(1)), next].into_iter().flatten() {
            assert!(history
                .originals()
                .iter()
                .any(|r| r.snapshot.id == saved.snapshot.id
                    && r.snapshot.text == saved.snapshot.text));
            assert!(shown.iter().any(|r| contains_input(r, saved)));
        }
        assert!(shown
            .iter()
            .any(|r| r.snapshot.text == input(1).snapshot.text));
        if let Some(next) = next {
            assert_eq!(shown.len(), 2);
            assert!(shown.iter().any(|r| r.snapshot.text == next.snapshot.text));
        } else {
            assert!(shown
                .iter()
                .any(|r| r.snapshot.text == input(0).snapshot.text));
        }
        let ranked = history.ranked.iter().map(|rank| &rank.item).collect();
        check_rows(
            &history,
            &format!("{name}／重开 {pass}／旧推荐列表"),
            ranked,
            input(0),
            input(1),
            next,
        );
        let grouped = history.groups[0].rows.iter().map(Arc::as_ref).collect();
        check_rows(
            &history,
            &format!("{name}／重开 {pass}／初步分组"),
            grouped,
            input(0),
            input(1),
            next,
        );
        drop(reopened);
        assert_eq!(
            fs::read(&path).unwrap(),
            original,
            "{name} 第 {pass} 次对照修改文件"
        );
    }
    fs::remove_dir_all(dir).unwrap();
}
