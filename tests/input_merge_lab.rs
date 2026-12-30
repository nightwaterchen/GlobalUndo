//! 用生产分组算法做原有边界回归，并在实际两个视图上分别评分。
#[path = "input_merge_lab/behavior.rs"]
mod behavior;
#[path = "input_merge_lab/challenge.rs"]
mod challenge;
#[path = "input_merge_lab/comparison.rs"]
mod comparison;
#[path = "input_merge_lab/decisions.rs"]
mod decisions;
#[path = "input_merge_lab/fixtures.rs"]
mod fixtures;
#[path = "input_merge_lab/newline.rs"]
mod newline;
#[path = "input_merge_lab/reopen.rs"]
mod reopen;
#[path = "input_merge_lab/ties.rs"]
mod ties;
use chrono::{Local, TimeZone};
use global_undo::{
    backend::History,
    core::{self, Item, Snapshot, KIND_DELETION, KIND_INPUT, TICKS_PER_MS, TICKS_PER_SEC},
};
use std::sync::{Arc, OnceLock};

fn event(id: &str, kind: u8, text: &str, before: &str, after: &str, ms: i64) -> Item {
    static BASE: OnceLock<i64> = OnceLock::new();
    let at = *BASE.get_or_init(|| {
        let morning = Local
            .with_ymd_and_hms(2026, 6, 15, 9, 0, 0)
            .single()
            .unwrap();
        621_355_968_000_000_000 + morning.timestamp() * TICKS_PER_SEC
    }) + ms * TICKS_PER_MS;
    Item {
        chain: id.into(),
        field_key: "lab-field".into(),
        snapshot: Snapshot {
            id: id.into(),
            kind,
            app: "editor.exe".into(),
            title: "工单".into(),
            field: "正文".into(),
            text: text.into(),
            context_before: before.into(),
            context_after: after.into(),
            source_start: -1,
            created_at: at,
            seen_at: at,
            input_observed_at: (kind == KIND_INPUT).then_some(at),
            ..Default::default()
        }
        .into(),
        ..Default::default()
    }
}

struct Case {
    name: String,
    raw: Vec<Item>,
    together: Vec<Vec<&'static str>>,
    heads: Vec<&'static str>,
}

fn ranked(h: &History) -> Vec<&Item> {
    h.ranked.iter().map(|r| &r.item).collect()
}

// 部分历史回放用例还会向折叠器传入旧推荐列表，以覆盖已恢复记录的边界。
fn fold(history: &History, rows: &[&Item]) -> Vec<core::draft_groups::Stack> {
    core::draft_groups::fold(history.items.iter(), rows)
}

fn candidate(raw: &[Item], now: i64) -> History {
    History::new(raw.into(), now)
}

#[test]
#[ignore = "发布模式单独运行，避免并发压力测试影响计时"]
fn timing() {
    use std::{hint::black_box, time::Instant};
    for n in [1_000, 10_000] {
        for single in [false, true] {
            let raw: Arc<[Item]> = (0..n)
                .map(|i| {
                    let id = format!("ticket-{i}");
                    let k = i / 3;
                    let mut item = if single {
                        event(
                            &id,
                            KIND_INPUT,
                            &format!("单框消息 {i} 请按编号独立保留。"),
                            "",
                            "",
                            i * 900,
                        )
                    } else {
                        let left = format!("稿件{k}预定在");
                        let right = "门口集合";
                        let old = format!("展馆{}", char::from_u32(0xac00 + k as u32).unwrap());
                        match i % 3 {
                            0 => event(&id, KIND_INPUT, &format!("{left}{old}{right}"), "", "", k),
                            1 => event(&id, KIND_DELETION, &old, &left, right, k + 1_380_000),
                            _ => event(
                                &id,
                                KIND_INPUT,
                                &format!("{left}食堂{right}"),
                                "",
                                "",
                                k + 1_380_000,
                            ),
                        }
                    };
                    if !single {
                        item.field_key = format!("field-{k}").into();
                    }
                    item
                })
                .collect::<Vec<_>>()
                .into();
            let now = raw.iter().map(|r| r.snapshot.seen_at).max().unwrap() + TICKS_PER_SEC;
            let mut samples = [Vec::new(), Vec::new(), Vec::new()];
            let mut counts = None;
            for run in 0..24 {
                let start = Instant::now();
                let h = black_box(History::new(raw.clone(), now));
                let a = start.elapsed();
                let start = Instant::now();
                let b = black_box(h.originals());
                let original_time = start.elapsed();
                let start = Instant::now();
                let groups: Vec<_> = h.groups.iter().map(|g| h.grouped_rows(g).len()).collect();
                let group_time = start.elapsed();
                let totals = (
                    raw.len(),
                    b.len(),
                    h.groups.iter().map(|g| g.rows.len()).sum::<usize>(),
                    groups.iter().sum::<usize>(),
                );
                if let Some(previous) = counts.replace(totals) {
                    assert_eq!(previous, totals);
                }
                if single {
                    assert_eq!(totals, (n as usize, n as usize, n as usize, n as usize));
                } else {
                    let n = n as usize;
                    let expected = n / 3 + n % 3;
                    assert_eq!(totals, (n, n, n, expected));
                }
                if run >= 3 {
                    for (sample, d) in samples.iter_mut().zip([a, original_time, group_time]) {
                        sample.push(d.as_micros());
                    }
                }
            }
            let quantiles = samples.map(|mut v| {
                v.sort_unstable();
                (v[10], v[19])
            });
            println!(
                "规模 {n} 单框 {single} 张数 {:?} 微秒中位数与P95 [历史构建, 全部显示增量, 分组增量] {quantiles:?}",
                counts.unwrap()
            );
        }
    }
}
