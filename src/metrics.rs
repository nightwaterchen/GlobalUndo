use serde::Serialize;
use std::{
    collections::{BTreeMap, VecDeque},
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
        LazyLock, Mutex,
    },
    time::Duration,
};

tracelogging::define_provider!(PROVIDER, "GlobalUndo.LocalPerformance");

pub struct TraceRegistration;
impl TraceRegistration {
    pub fn start() -> Self {
        unsafe { PROVIDER.register() };
        Self
    }
}
impl Drop for TraceRegistration {
    fn drop(&mut self) {
        PROVIDER.unregister();
    }
}

#[derive(Clone, Serialize)]
struct Event {
    event: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    process: Option<String>,
    elapsed_us: u64,
    #[serde(skip)]
    value: u64,
    #[serde(skip)]
    extra: u64,
}

#[derive(Clone, Serialize)]
struct LogEntry {
    at: String,
    category: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    process: Option<String>,
    detail: String,
}

const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;
const NAMES: &[&str] = &[
    "uia_find",
    "uia_read",
    "uia_password_timeout",
    "uia_password_slow",
    "uia_value_timeout",
    "uia_text_timeout",
    "uia_departed_busy",
    "uia_departed_timeout",
    "uia_departed_unavailable",
    "diff",
    "diff_coarse",
    "secure_field_skipped",
    "session_observe",
    "flush",
    "flush_error",
    "flush_retry",
    "state_wait",
    "state_hold",
    "state_hold_slow",
    "ui_refresh",
    "ui_stall",
    "slow_process",
    "clipboard_capture",
    "clipboard_busy",
    "clipboard_skipped",
    "read_recovery",
];
static COUNTS: [AtomicU64; NAMES.len()] = [const { AtomicU64::new(0) }; NAMES.len()];
static SAMPLES: LazyLock<Mutex<VecDeque<Event>>> =
    LazyLock::new(|| Mutex::new(VecDeque::with_capacity(4096)));
static LOGS: LazyLock<Mutex<VecDeque<LogEntry>>> =
    LazyLock::new(|| Mutex::new(VecDeque::with_capacity(256)));
static LOG_PATH: LazyLock<Mutex<Option<PathBuf>>> = LazyLock::new(|| Mutex::new(None));
static UI_CLOCK: UiClock = UiClock::new();
static UI_MODAL: AtomicBool = AtomicBool::new(false);
static UI_REPORTS: Mutex<Vec<(&'static str, String)>> = Mutex::new(Vec::new());

pub fn init_log(dir: &Path) {
    let _ = fs::create_dir_all(dir);
    *LOG_PATH.lock().unwrap() = Some(dir.join("globalundo.log"));
    log_event("startup", None, &format!("data_dir={}", dir.display()));
}

pub fn log_event(category: &'static str, process: Option<&str>, detail: &str) {
    let at = chrono::Local::now()
        .format("%Y-%m-%d %H:%M:%S%.3f")
        .to_string();
    let proc_clean = process.map(|s| s.chars().take(128).collect::<String>());
    let detail_clean: String = detail.chars().take(300).collect();
    let line = match proc_clean.as_deref() {
        Some(p) if !p.is_empty() => format!("[{at}] [{category}] [{p}] {detail_clean}\n"),
        _ => format!("[{at}] [{category}] {detail_clean}\n"),
    };
    {
        let mut logs = LOGS.lock().unwrap();
        if logs.len() == 256 {
            logs.pop_front();
        }
        logs.push_back(LogEntry {
            at,
            category,
            process: proc_clean,
            detail: detail_clean,
        });
    }
    let path = LOG_PATH.lock().unwrap().clone();
    if let Some(path) = path {
        if fs::metadata(&path).is_ok_and(|m| m.len() >= MAX_LOG_BYTES) {
            let old = path.with_extension("log.old");
            let _ = fs::remove_file(&old);
            let _ = fs::rename(&path, &old);
        }
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
            let _ = file.write_all(line.as_bytes());
        }
    }
}

pub struct ModalUi;
impl ModalUi {
    pub fn start() -> Self {
        UI_MODAL.store(true, Relaxed);
        Self
    }
}
impl Drop for ModalUi {
    fn drop(&mut self) {
        UI_CLOCK
            .tick
            .store(crate::platform::desktop::millis(), Relaxed);
        UI_MODAL.store(false, Relaxed);
    }
}

// The first watchdog sample is a lower bound. Only the next UI pulse tells us
// the full interval and whether the previous tick itself occupied that time.
struct UiClock {
    tick: AtomicU64,
    finished: AtomicU64,
    watchdog: AtomicU64,
    reported: AtomicU64,
}

impl UiClock {
    const fn new() -> Self {
        Self {
            tick: AtomicU64::new(0),
            finished: AtomicU64::new(0),
            watchdog: AtomicU64::new(0),
            reported: AtomicU64::new(0),
        }
    }
    fn check(&self, now: u64, from_ui: bool, visible: bool, log: impl Fn(&'static str, &str)) {
        let last = if from_ui {
            self.tick.swap(now, Relaxed)
        } else {
            self.tick.load(Relaxed)
        };
        let watch = if from_ui {
            self.watchdog.load(Relaxed)
        } else {
            self.watchdog.swap(now, Relaxed)
        };
        let elapsed = now.saturating_sub(last);
        if last == 0 || elapsed <= 500 {
            return;
        }
        if self.reported.fetch_max(last, Relaxed) < last {
            record("ui_stall", None, Duration::from_millis(elapsed), 0, 0);
            let watch_gap = if watch == 0 {
                0
            } else {
                now.saturating_sub(watch)
            };
            let source = if from_ui { "ui" } else { "watchdog" };
            log(
                "ui_stall",
                &format!(
                    "tick={last} elapsed_ms={elapsed} source={source} watch_gap_ms={watch_gap}"
                ),
            );
        }
        if from_ui {
            let end = self.finished.load(Relaxed).clamp(last, now);
            log(
                "ui_resumed",
                &format!(
                    "tick={last} gap_ms={elapsed} work_ms={} between_ms={} visible={visible}",
                    end - last,
                    now - end
                ),
            );
        }
    }
}

// The existing watchdog drains these diagnostics. Never wait for file I/O on the UI thread.
fn queue_ui_report(category: &'static str, detail: &str) {
    let mut reports = UI_REPORTS.lock().unwrap();
    if reports.len() < 16 {
        reports.push((category, detail.to_owned()));
    }
}
pub fn log_event_async(category: &'static str, detail: &str) {
    queue_ui_report(category, detail);
}
pub fn ui_tick(now: u64, visible: bool) {
    if !UI_MODAL.load(Relaxed) {
        UI_CLOCK.check(now, true, visible, queue_ui_report);
    }
}
pub fn ui_finished([start, events, state, list, placement, end]: [u64; 6]) {
    UI_CLOCK.finished.store(end, Relaxed);
    // A modal dialog resets the clock. Don't charge its duration to the callback.
    if end - start > 150 && UI_CLOCK.tick.load(Relaxed) == start {
        queue_ui_report(
            "ui_work",
            &format!(
                "tick={start} events_ms={} state_ms={} list_ms={} placement_ms={} layout_ms={}",
                events - start,
                state - events,
                list - state,
                placement - list,
                end - placement
            ),
        );
    }
}
pub fn watch_ui(now: u64) {
    if !UI_MODAL.load(Relaxed) {
        UI_CLOCK.check(now, false, false, |category, detail| {
            log_event(category, None, detail)
        });
    }
    let reports = std::mem::take(&mut *UI_REPORTS.lock().unwrap());
    for (category, detail) in reports {
        log_event(category, None, &detail);
    }
}

pub fn record(
    name: &'static str,
    process: Option<&str>,
    elapsed: Duration,
    value: u64,
    extra: u64,
) {
    let Some(index) = NAMES.iter().position(|&kind| kind == name) else {
        return;
    };
    COUNTS[index].fetch_add(1, Relaxed);
    let elapsed_us = elapsed.as_micros().min(u64::MAX as u128) as u64;
    if matches!(
        name,
        "uia_find"
            | "uia_read"
            | "session_observe"
            | "flush"
            | "flush_error"
            | "ui_refresh"
            | "clipboard_capture"
            | "read_recovery"
    ) {
        tracelogging::write_event!(
            PROVIDER,
            "Performance",
            keyword(1),
            str8("Operation", name),
            u64("ElapsedUs", &elapsed_us),
            u64("Value", &value),
            u64("Extra", &extra),
        );
    }
    if matches!(name, "state_hold" | "state_wait") {
        return;
    }
    let mut samples = SAMPLES.lock().unwrap();
    if samples.len() == samples.capacity() {
        samples.pop_front();
    }
    samples.push_back(Event {
        event: name,
        process: process.map(|s| s.chars().take(128).collect()),
        elapsed_us,
        value,
        extra,
    });
}

#[derive(Serialize)]
struct Summary {
    samples: usize,
    p50_us: u64,
    p95_us: u64,
    p99_us: u64,
}
fn summary(mut d: Vec<u64>) -> Summary {
    d.sort_unstable();
    let (n, p) = (d.len(), |q: usize, d: &[u64]| {
        d[(d.len() * q).div_ceil(100) - 1]
    });
    Summary {
        samples: n,
        p50_us: p(50, &d),
        p95_us: p(95, &d),
        p99_us: p(99, &d),
    }
}
fn memory() -> (u64, u64) {
    use windows::Win32::System::{ProcessStatus::*, Threading::GetCurrentProcess};
    let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    let mut c = PROCESS_MEMORY_COUNTERS {
        cb: size,
        ..Default::default()
    };
    if unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut c, size) }.is_ok() {
        (c.WorkingSetSize as u64, c.PeakWorkingSetSize as u64)
    } else {
        (0, 0)
    }
}

pub fn diagnostics() -> Result<Vec<u8>, serde_json::Error> {
    let samples = SAMPLES.lock().unwrap().clone();
    let logs = LOGS.lock().unwrap().clone();
    let log_file = LOG_PATH
        .lock()
        .unwrap()
        .as_ref()
        .map(|p| p.display().to_string());
    let (mut durations, mut by_process) = (
        BTreeMap::<&str, Vec<u64>>::new(),
        BTreeMap::<&str, BTreeMap<&str, Vec<u64>>>::new(),
    );
    for e in &samples {
        durations.entry(e.event).or_default().push(e.elapsed_us);
        if let Some(p) = e.process.as_deref() {
            by_process
                .entry(p)
                .or_default()
                .entry(e.event)
                .or_default()
                .push(e.elapsed_us);
        }
    }
    let summarize = |m: BTreeMap<&str, Vec<u64>>| {
        m.into_iter()
            .map(|(k, v)| (k.to_string(), summary(v)))
            .collect::<BTreeMap<_, _>>()
    };
    let ((ws, peak), flush, refresh) = (
        memory(),
        samples.iter().rev().find(|e| e.event == "flush"),
        samples.iter().rev().find(|e| e.event == "ui_refresh"),
    );
    serde_json::to_vec_pretty(&serde_json::json!({
        "schema": 2,
        "log_file": log_file,
        "counts": NAMES.iter().zip(&COUNTS).map(|(&k, c)| (k, c.load(Relaxed))).collect::<BTreeMap<_, _>>(),
        "recent_latency": summarize(durations),
        "recent_latency_by_process": by_process.into_iter().map(|(k, v)| (k, summarize(v))).collect::<BTreeMap<_, _>>(),
        "working_set_bytes": ws, "peak_working_set_bytes": peak,
        "last_flush_bytes": flush.map(|e| e.value),
        "last_ui_rows": refresh.map(|e| e.value),
        "last_ui_history_items": refresh.map(|e| e.extra),
        "recent_logs": logs.iter().rev().take(200).collect::<Vec<_>>(),
        "recent_events": samples.iter().rev().take(200).collect::<Vec<_>>(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn watchdog_reports_once_then_measures_the_complete_gap() {
        let clock = UiClock::new();
        let events = std::cell::RefCell::new(Vec::new());
        let log = |kind, detail: &str| events.borrow_mut().push((kind, detail.to_owned()));
        clock.check(100, true, true, log);
        clock.finished.store(103, Relaxed);
        clock.check(600, false, false, log);
        assert!(events.borrow().is_empty());
        clock.check(750, false, false, log);
        clock.check(900, false, false, log);
        clock.check(1650, true, true, log);
        assert_eq!(
            events.borrow().as_slice(),
            [
                (
                    "ui_stall",
                    "tick=100 elapsed_ms=650 source=watchdog watch_gap_ms=150".to_owned()
                ),
                (
                    "ui_resumed",
                    "tick=100 gap_ms=1550 work_ms=3 between_ms=1547 visible=true".to_owned()
                ),
            ]
        );
        clock.finished.store(2249, Relaxed);
        clock.check(2300, true, false, log);
        assert_eq!(
            events.borrow()[2].1,
            "tick=1650 elapsed_ms=650 source=ui watch_gap_ms=1400"
        );
        assert_eq!(
            events.borrow()[3].1,
            "tick=1650 gap_ms=650 work_ms=599 between_ms=51 visible=false"
        );
    }

    #[test]
    fn diagnostic_events_export_only_allowed_fields() {
        record(
            "uia_read",
            Some("SyntheticEditor"),
            Duration::from_micros(123),
            0,
            0,
        );
        log_event("status", Some("SyntheticEditor"), "test_log_entry");
        let report: serde_json::Value = serde_json::from_slice(&diagnostics().unwrap()).unwrap();
        let events = report["recent_events"].as_array().unwrap();
        assert!(events.len() <= 200);
        let event = events
            .iter()
            .find(|e| e["process"] == "SyntheticEditor")
            .unwrap();
        let keys: Vec<_> = event
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            (keys.as_slice(), event["elapsed_us"].as_u64()),
            (&["elapsed_us", "event", "process"][..], Some(123))
        );
        assert!(
            report["recent_latency_by_process"]["SyntheticEditor"]["uia_read"]["p95_us"]
                .is_number()
        );
        let logs = report["recent_logs"].as_array().unwrap();
        assert!(logs
            .iter()
            .any(|l| l["detail"] == "test_log_entry" && l["category"] == "status"));
    }
}
