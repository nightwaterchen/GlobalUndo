//! Optional comparative benchmark. Uses only a generated, encrypted test database,
//! headless App input handlers and the production Direct2D memory surface.
use super::{click_main, find_main_point};
use crate::app::{App, EditKind};
use global_undo::{
    backend::Backend,
    core::{self, store::Store, Chain, Snapshot},
    native_ui::{d2d::NativeCanvas, layout, MainHit},
    settings::{Settings, DEFAULT_FAVORITE_CATEGORY},
};
use std::{collections::BTreeMap, path::PathBuf, time::Instant};

const RECORDS: usize = 10_000;
const SAMPLES: usize = 100;
const W: u32 = 316;
const H: u32 = 424;

struct Fixture(PathBuf);

impl Fixture {
    fn create() -> Self {
        let root = std::env::var_os("GLOBALUNDO_PERF_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let dir = root.join(format!("history-perf-{}", core::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Settings {
            max_records: RECORDS,
            ..Settings::default()
        }
        .save(&dir)
        .unwrap();
        let mut store = Store::open(dir.join("records.dat")).unwrap();
        let now = core::now();
        for i in 0..RECORDS {
            let id = format!("synthetic-{i:05}");
            let at = now - i as i64 * 120 * core::TICKS_PER_SEC;
            let app = format!("synthetic-app-{}", i % 12);
            let pinned = i % 10 == 0;
            let kind = if pinned {
                core::KIND_PROMPT
            } else if i % 4 == 0 {
                core::KIND_CLIPBOARD
            } else {
                core::KIND_INPUT
            };
            store.upsert(Chain {
                id: id.clone(),
                created_at: at,
                updated_at: at,
                pinned,
                category: if pinned {
                    DEFAULT_FAVORITE_CATEGORY.to_owned()
                } else {
                    String::new()
                },
                app: app.clone(),
                field_key: format!("fixture-field-{i:05}"),
                versions: vec![Snapshot {
                    id,
                    kind,
                    created_at: at,
                    seen_at: at,
                    text: format!(
                        "记录 {i:05}: tag{:02} Synthetic document. {}",
                        i % 100,
                        "这是用来验证票夹打开、滚动、搜索和展开的合成多行文本。".repeat(1 + i % 3)
                    )
                    .into(),
                    app,
                    title: format!("Synthetic document {i:05}"),
                    source_start: -1,
                    ..Default::default()
                }],
                ..Default::default()
            });
        }
        store.flush().unwrap();
        Self(dir)
    }

    fn app(&self) -> App {
        let backend = Backend::start(self.0.clone(), true, None).unwrap();
        let mut app = App::new_headless(backend, self.0.join("icons"), true);
        app.synthetic_clock_ms = Some(10_000);
        app.state.pinned = true;
        app.state.dark = false;
        app.state.reduce_motion = true;
        app.set_popup_size(W as f32, H as f32);
        app
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

type Samples = BTreeMap<&'static str, Vec<[f64; 3]>>;

fn render(canvas: &mut NativeCanvas, app: &App) {
    canvas.render_main(&app.state, W, H, 1.0).unwrap();
}

fn sample(
    samples: &mut Samples,
    label: &'static str,
    app: &mut App,
    canvas: &mut NativeCanvas,
    operation: impl FnOnce(&mut App),
) {
    let start = Instant::now();
    operation(app);
    let logic = start.elapsed().as_secs_f64() * 1000.0;
    render(canvas, app);
    let total = start.elapsed().as_secs_f64() * 1000.0;
    samples
        .entry(label)
        .or_default()
        .push([logic, total - logic, total]);
}

fn dump(round: usize, samples: Samples) {
    for (label, times) in samples {
        for (i, [logic, draw, total]) in times.iter().enumerate() {
            println!("PERF_SAMPLE,{round},{label},{i},{logic:.6},{draw:.6},{total:.6}");
        }
        for (index, part) in ["logic", "draw", "total"].iter().enumerate() {
            let mut values: Vec<_> = times.iter().map(|row| row[index]).collect();
            values.sort_by(f64::total_cmp);
            let quantile = |p: usize| values[(p * values.len()).div_ceil(100) - 1];
            println!(
                "PERF_SUMMARY,{round},{label},{part},{},{:.3},{:.3},{:.3},{:.3}",
                values.len(),
                quantile(50),
                quantile(95),
                quantile(99),
                values[values.len() - 1]
            );
        }
    }
}

#[test]
#[ignore = "release-mode optional benchmark; isolated encrypted synthetic database and offscreen render"]
fn history_10000_offscreen_performance() {
    let fixture = Fixture::create();
    let rounds: usize = std::env::var("GLOBALUNDO_PERF_ROUNDS")
        .ok()
        .and_then(|raw| raw.parse().ok())
        .unwrap_or(3);
    assert!(rounds > 0);
    println!(
        "PERF_META,records={RECORDS},canvas={W}x{H},rounds={rounds},samples={SAMPLES},version={}",
        env!("CARGO_PKG_VERSION")
    );
    println!("PERF_COLUMNS,round,operation,sample,logic_ms,draw_ms,total_ms");
    println!("PERF_SUMMARY_COLUMNS,round,operation,part,n,p50_ms,p95_ms,p99_ms,max_ms");
    for round in 1..=rounds {
        let mut samples = Samples::new();
        // New backend and App for each sample; the OS file cache is unspecified.
        for _ in 0..12 {
            let start = Instant::now();
            let app = fixture.app();
            let mut canvas = NativeCanvas::new().unwrap();
            let logic = start.elapsed().as_secs_f64() * 1000.0;
            render(&mut canvas, &app);
            let total = start.elapsed().as_secs_f64() * 1000.0;
            samples
                .entry("startup")
                .or_default()
                .push([logic, total - logic, total]);
            assert_eq!(
                app.backend.state.lock().unwrap().history().1.items.len(),
                RECORDS
            );
            assert_eq!(app.view.order.len(), RECORDS);
        }

        let mut app = fixture.app();
        let mut canvas = NativeCanvas::new().unwrap();
        // Warm the persistent App/Direct2D resources before measuring popup summons.
        for _ in 0..5 {
            app.hide();
            app.summon(0, true);
            render(&mut canvas, &app);
        }
        let pixels = canvas.pixels_rgb8();
        assert_eq!(pixels.len(), (W * H) as usize);
        assert!(pixels
            .iter()
            .any(|p| p.r != pixels[0].r || p.g != pixels[0].g || p.b != pixels[0].b));

        for _ in 0..SAMPLES {
            app.hide();
            assert!(!app.view.shown);
            sample(&mut samples, "summon", &mut app, &mut canvas, |a| {
                a.summon(0, true)
            });
            assert!(app.view.shown);
            assert_eq!(app.view.order.len(), RECORDS);
            assert_eq!(app.state.list_scroll_y, 0.0);
        }

        let scroll_max =
            app.state.list_total_h - layout::list_viewport_rect(&app.state, W as f32, H as f32).h;
        for i in 0..SAMPLES {
            // Sample new rows near the start, middle, and end of the same 10k-ticket list.
            if i == 34 || i == 67 {
                let target = if i == 34 {
                    scroll_max / 2.0
                } else {
                    scroll_max
                };
                let delta = (app.state.list_scroll_y - target) * 2.0;
                app.on_main_wheel(150.0, 250.0, 0.0, delta);
                assert!((app.state.list_scroll_y - target).abs() <= 1.0);
            }
            let before = app.state.list_scroll_y;
            let delta = if i >= 67 { 120.0 } else { -120.0 };
            sample(&mut samples, "wheel", &mut app, &mut canvas, |a| {
                a.on_main_wheel(150.0, 250.0, 0.0, delta)
            });
            assert!((app.state.list_scroll_y - before).abs() >= 59.0);
        }

        let all = find_main_point(&app, |hit| matches!(hit, MainHit::TopTab("all")));
        let saved = find_main_point(&app, |hit| matches!(hit, MainHit::TopTab("saved")));
        let clipboard = find_main_point(&app, |hit| matches!(hit, MainHit::TopTab("clipboard")));
        for _ in 0..SAMPLES {
            sample(
                &mut samples,
                "switch_clipboard",
                &mut app,
                &mut canvas,
                |a| click_main(a, clipboard.0, clipboard.1),
            );
            assert_eq!(app.state.top_tab, "clipboard");
            assert_eq!(app.view.order.len(), 2000);
            sample(&mut samples, "switch_saved", &mut app, &mut canvas, |a| {
                click_main(a, saved.0, saved.1)
            });
            assert_eq!(app.state.top_tab, "saved");
            assert_eq!(app.view.order.len(), 1000);
            sample(&mut samples, "switch_all", &mut app, &mut canvas, |a| {
                click_main(a, all.0, all.1)
            });
            assert_eq!(app.state.top_tab, "all");
            assert_eq!(app.view.order.len(), RECORDS);
        }

        // 经实际按钮切换两个页面。样本各自来自独立输入框，分组不得吞掉任何一条。
        let flip = find_main_point(&app, |hit| matches!(hit, MainHit::FlipButton));
        for _ in 0..SAMPLES {
            for (label, grouped) in [("switch_grouped", true), ("switch_originals", false)] {
                sample(&mut samples, label, &mut app, &mut canvas, |a| {
                    click_main(a, flip.0, flip.1)
                });
                assert_eq!(app.state.showing_all, grouped);
                assert_eq!(app.view.order.len(), RECORDS);
                assert_eq!(app.state.rows.iter().any(|row| row.header), grouped);
            }
        }
        // Each 5-character query has 10k, 10k, 10k, 1k, and 100 matching records.
        app.focus_search(false);
        for term in 0..20 {
            app.on_edit_text_changed(EditKind::Search, String::new());
            let text = format!("tag{term:02}");
            for len in 1..=text.len() {
                let query = &text[..len];
                sample(
                    &mut samples,
                    "search_character",
                    &mut app,
                    &mut canvas,
                    |a| a.on_edit_text_changed(EditKind::Search, query.to_owned()),
                );
                assert_eq!(app.state.query, query);
                assert_eq!(
                    app.view.order.len(),
                    if len <= 3 {
                        RECORDS
                    } else if len == 4 {
                        1000
                    } else {
                        100
                    }
                );
            }
        }
        app.on_edit_text_changed(EditKind::Search, String::new());
        for _ in 0..SAMPLES {
            let key = app.view.order[0].clone();
            let expand = find_main_point(
                &app,
                |hit| matches!(hit, MainHit::TicketExpand { key: k, .. } if k == &key),
            );
            sample(&mut samples, "click_expand", &mut app, &mut canvas, |a| {
                click_main(a, expand.0, expand.1)
            });
            assert!(app.view.expanded.contains(&key));
            let collapse = find_main_point(
                &app,
                |hit| matches!(hit, MainHit::TicketExpand { key: k, .. } if k == &key),
            );
            sample(&mut samples, "click_collapse", &mut app, &mut canvas, |a| {
                click_main(a, collapse.0, collapse.1)
            });
            assert!(!app.view.expanded.contains(&key));
        }
        assert_eq!(app.paste_count, 0);
        dump(round, samples);
    }
}
