//! Synthetic local workloads; never reads the user's GlobalUndo data.
use criterion::{criterion_group, criterion_main, BatchSize, BenchmarkId, Criterion, Throughput};
use global_undo::core::{
    self, diff, ranking, session::Session, store::Store, Chain, Item, Snapshot,
};
use std::{fs, hint::black_box, path::PathBuf, time::Duration};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("globalundo-bench-{}", core::id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn log(&self) -> PathBuf {
        self.0.join("records.dat")
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn documents(bytes: usize) -> (String, String) {
    // ASCII keeps these sizes exact; the edited window exercises a CJK/emoji grapheme.
    let before = "a".repeat(bytes);
    let middle = bytes / 2;
    let after = format!("{}中👩‍💻{}", &before[..middle], &before[middle + 1..]);
    (before, after)
}

fn text_workloads(c: &mut Criterion) {
    let mut group = c.benchmark_group("text");
    for size in [1024, 100 * 1024, 1024 * 1024] {
        let (before, after) = documents(size);
        assert!(diff::between(&before, &after, 4000).exact);
        group.throughput(Throughput::Bytes(size as u64));
        group.bench_with_input(BenchmarkId::new("diff_middle_edit", size), &size, |b, _| {
            b.iter(|| diff::between(black_box(&before), black_box(&after), 4000))
        });
        group.bench_with_input(BenchmarkId::new("session_observe", size), &size, |b, _| {
            // Session creation is excluded; every measured observation sees the same edit.
            b.iter_batched_ref(
                || Session::new(&before),
                |session| black_box(session.observe(black_box(&after), false, 100)),
                BatchSize::LargeInput,
            )
        });
    }
    let original = "稿".repeat(3000);
    group.throughput(Throughput::Bytes(original.len() as u64));
    group.bench_function("diff_replace_3000_graphemes", |b| {
        b.iter(|| diff::between(black_box(&original), black_box("好"), 4000))
    });
    group.finish();
}

fn chain(index: usize, now: i64) -> Chain {
    let id = format!("synthetic-{index}");
    Chain {
        id: id.clone(),
        created_at: now,
        updated_at: now,
        app: "fixture.exe".into(),
        field_key: format!("field-{}", index % 8),
        versions: vec![Snapshot {
            id,
            kind: 5,
            created_at: now,
            seen_at: now,
            text: format!("合成记录 {index}：用于排序和加密日志基准。").into(),
            app: "fixture.exe".into(),
            source_start: -1,
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn ranking_workloads(c: &mut Criterion) {
    let mut group = c.benchmark_group("ranking");
    let now = core::now();
    for count in [1000, 10000] {
        let items: Vec<Item> = core::history(
            &(0..count)
                .map(|i| chain(i, now - i as i64 * 10_000))
                .collect::<Vec<_>>(),
        );
        assert!(!ranking::recommendations(&items, now).is_empty());
        group.throughput(Throughput::Elements(count as u64));
        group.bench_with_input(
            BenchmarkId::new("recommendations", count),
            &items,
            |b, items| b.iter(|| ranking::recommendations(black_box(items), black_box(now))),
        );
    }
    group.finish();
}

fn storage_workloads(c: &mut Criterion) {
    let fixture = Fixture::new();
    let now = core::now();
    let mut store = Store::open(fixture.log()).unwrap();
    for index in 0..1000 {
        store.upsert(chain(index, now));
    }
    store.flush().unwrap();
    let mut group = c.benchmark_group("store");
    group.bench_function("open_1000_chains", |b| {
        b.iter(|| black_box(Store::open(black_box(fixture.log())).unwrap()))
    });
    let mut sequence = 0i64;
    group.bench_function("update_and_flush_one_of_1000", |b| {
        b.iter_batched(
            || {
                sequence += 1;
                let mut updated = chain(0, now + sequence);
                updated.versions[0].text = format!("合成更新 {sequence}").into();
                updated
            },
            |updated| {
                store.upsert(updated);
                // Includes encryption, file writes, fsync and amortized compaction.
                store.flush().unwrap();
            },
            BatchSize::SmallInput,
        )
    });
    group.finish();
    assert_eq!(Store::open(fixture.log()).unwrap().chains.len(), 1000);
}

criterion_group! {
    name = benches;
    config = Criterion::default()
        .sample_size(20)
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(2));
    targets = text_workloads, ranking_workloads, storage_workloads
}
criterion_main!(benches);
