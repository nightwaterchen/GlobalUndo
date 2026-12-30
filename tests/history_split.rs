use global_undo::{
    backend::History,
    core::{self, engine::Engine, session::Session, store::Store, Field, Item, TICKS_PER_MS},
};
use std::{collections::BTreeMap, fs, sync::Arc};

fn records<'a>(items: impl IntoIterator<Item = &'a Item>) -> BTreeMap<String, Item> {
    let mut originals = BTreeMap::new();
    for row in items {
        let members = if row.members.is_empty() {
            std::slice::from_ref(row)
        } else {
            &row.members
        };
        for original in members {
            assert!(
                originals
                    .insert(original.snapshot.id.clone(), original.clone())
                    .is_none(),
                "重复原件 {}",
                original.snapshot.id
            );
        }
    }
    originals
}

fn check_same_records(expected: &BTreeMap<String, Item>, actual: BTreeMap<String, Item>) {
    assert_eq!(
        actual.keys().collect::<Vec<_>>(),
        expected.keys().collect::<Vec<_>>()
    );
    for (id, original) in actual {
        assert_eq!(original.chain, expected[&id].chain, "{id}");
        assert_eq!(&*original.snapshot, &*expected[&id].snapshot, "{id}");
    }
}

#[test]
fn history_views_preserve_captured_versions_after_reopen() {
    let cases: &[(&str, &[(u64, &str)])] = &[
        (
            "短改词",
            &[
                (100, "请检查窗户"),
                (550, "请检查门窗"),
                (800, "请核对门窗"),
            ],
        ),
        (
            "同文重输",
            &[(100, "已收到本周通知"), (900, ""), (1500, "已收到本周通知")],
        ),
        (
            "分段删除",
            &[
                (100, "原稿前半和后半"),
                (300, "原稿前半"),
                (3244, ""),
                (3300, "新稿内容"),
            ],
        ),
        (
            "换行",
            &[
                (100, "请复核这份清单\r\n周五之前确认"),
                (2400, "请复核这份清单，周五之前确认"),
            ],
        ),
        (
            "慢速改词",
            &[
                (100, "明天在图书馆门口去看展览"),
                (1_380_000, "明天在食堂门口去看展览"),
                (1_390_000, ""),
                (1_390_100, "明天在食堂门口去看电影"),
            ],
        ),
    ];
    for &(name, frames) in cases {
        let dir = std::env::temp_dir().join(format!("globalundo-history-split-{}", core::id()));
        let path = dir.join("records.dat");
        let start = core::now() - 1_400_000 * TICKS_PER_MS;
        let at = |ms: u64| start + ms as i64 * TICKS_PER_MS;
        let field = Field {
            key: "history-split-field".into(),
            app: "history-split-editor.exe".into(),
            title: name.into(),
            label: "正文".into(),
        };
        let before_close = {
            let mut session = Session::new("");
            let mut engine = Engine::new(Store::open(&path).unwrap());
            for &(ms, text) in frames {
                engine
                    .observe(&field, session.observe(text, false, ms), at(ms))
                    .unwrap();
            }
            engine.store.flush().unwrap();
            engine.store.chains.clone()
        };
        let bytes = fs::read(&path).unwrap();
        for _ in 0..2 {
            let store = Store::open(&path).unwrap();
            assert_eq!(store.chains, before_close, "{name}");
            let raw = core::history_from(store.chains.values().map(Arc::as_ref));
            let expected = records(&raw)
                .into_iter()
                .filter(|(_, item)| item.snapshot.kind != core::KIND_TYPO)
                .collect::<BTreeMap<_, _>>();
            assert!(expected.len() >= 2, "{name}");
            let history = History::new(raw.into(), at(1_400_000));
            assert!(history.originals().iter().all(|row| row.members.is_empty()));
            check_same_records(&expected, records(history.originals()));
            let grouped = history
                .groups
                .iter()
                .flat_map(|group| history.grouped_rows(group).iter().map(Arc::as_ref));
            check_same_records(&expected, records(grouped));
            assert_eq!(store.chains, before_close, "{name}");
            drop(store);
            assert_eq!(fs::read(&path).unwrap(), bytes, "{name}");
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
