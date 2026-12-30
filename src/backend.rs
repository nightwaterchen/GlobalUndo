use crate::{
    core::{self, engine::Engine, session::Session, store::Store},
    platform::{
        desktop as d,
        office::OfficeReader,
        signals::{Signals, UiEvent, UnicodePacket, UNDO_SEQ, UNDO_WINDOW},
        uia::{DepartedTarget, FocusKind, ProbeIssue, Target, Uia, UIA_TRANSACTION_TIMEOUT_MS},
    },
    settings::Settings,
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{
            AtomicBool,
            Ordering::{Acquire, Relaxed, Release},
        },
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use windows::Win32::Foundation::RECT;
use zeroize::Zeroizing;

pub(crate) enum PendingImagePayload {
    Plain(Zeroizing<Vec<u8>>),
    SealedLocked(SealedImage),
}

pub(crate) struct SealedImage {
    image: Vec<u8>,
    record: Vec<u8>,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum PendingImageKind {
    Clipboard { source_title: String },
    Favorite { category: String },
}

pub(crate) struct PendingImageWrite {
    pub id: String,
    pub meta: core::ImageMeta,
    pub desc: String,
    pub kind: PendingImageKind,
    pub formats: Option<Arc<core::ClipFormats>>,
    pub payload: PendingImagePayload,
    pub created_at: i64,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
struct VaultTransition {
    op: String,
    stage: String,
    staging: String,
    #[serde(default)]
    expect_old_records: bool,
    #[serde(default)]
    expect_old_vault_key: bool,
    #[serde(default)]
    expect_old_vault_dat: bool,
    #[serde(default)]
    expect_old_vault_dropbox: bool,
    #[serde(default)]
    expect_old_images: bool,
    #[serde(default)]
    old_sidecars: Vec<String>,
    #[serde(default)]
    orphan_images: Vec<String>,
    #[serde(default)]
    committed_hashes: BTreeMap<String, String>,
}

pub struct State {
    pub engine: Engine,
    pub vault: Option<core::vault::PasswordVault>,
    pub vault_configured: bool,
    pub locked: bool,
    pub settings: Settings,
    pub dir: PathBuf,
    pub demo: bool,
    pub enabled: bool,
    pub status: String,
    pub error: bool,
    pub last_window: isize,
    pub last_pid: u32,
    pub last_key: String,
    pub bounds: RECT,
    pub caret: RECT,
    pub heartbeat: u64,
    pub reads: u64,
    history_revision: u64,
    history: Arc<History>,
    pub(crate) pending_images: Vec<PendingImageWrite>,
    pub(crate) pending_revocations: Vec<core::vault::PendingRevocation>,
    pub(crate) revocation_retry_pending: bool,
    pub(crate) revocation_unpersisted: bool,
}

fn status_text(locked: bool, enabled: bool, demo: bool) -> String {
    if locked {
        if enabled {
            "已锁定 · 仍在记录"
        } else {
            "已锁定 · 已暂停"
        }
    } else if demo {
        "演示模式"
    } else if enabled {
        "正在记录"
    } else {
        "已暂停"
    }
    .into()
}
impl State {
    pub fn history(&self) -> (u64, Arc<History>) {
        (self.history_revision, self.history.clone())
    }
    pub fn visible_chains(&self) -> Vec<Arc<core::Chain>> {
        if self.locked {
            return Vec::new();
        }
        if self.pending_revocations.is_empty() {
            return self.engine.store.chains.values().cloned().collect();
        }
        self.engine
            .store
            .chains
            .values()
            .filter(|c| {
                !self.pending_revocations.iter().any(|r| {
                    (!r.chain_id.is_empty() && r.chain_id == c.id)
                        || (r.chain_id.is_empty()
                            && !r.field_key.is_empty()
                            && r.field_key == c.field_key)
                })
            })
            .cloned()
            .collect()
    }
    fn replace_engine(&mut self, mut next: Engine) {
        // A fresh in-memory store starts at revision 1 on both lock and unlock.
        next.store.revision = self.engine.store.revision + 1;
        self.engine = next;
    }
}

mod history_views;

pub struct History {
    raw: Arc<[core::Item]>,
    originals: std::sync::OnceLock<Vec<core::Item>>,
    pub items: Arc<[core::Item]>,
    pub saved: Vec<Arc<core::Item>>,
    pub saved_count: i32,
    pub clipboards: Vec<Arc<core::Item>>,
    pub clipboard_count: i32,
    pub ranked: Vec<core::ranking::Rank>,
    pub apps: Vec<(String, String, i32)>,
    pub groups: Vec<HistoryGroup>,
    pub piles: Vec<HistoryPile>,
    pub minute: i64,
    pub search: Arc<std::sync::OnceLock<Vec<[Arc<str>; 3]>>>,
}
pub struct HistoryGroup {
    display: std::sync::OnceLock<history_views::GroupDisplay>,
    pub title: String,
    pub app: String,
    pub indices: Vec<usize>,
    pub rows: Vec<Arc<core::Item>>,
}
pub struct HistoryPile {
    pub app: String,
    pub indices: Vec<usize>,
    pub collapsed: Arc<core::Item>,
}

fn bucket<'a, K: Clone + Eq + std::hash::Hash, T>(
    map: &mut HashMap<K, usize>,
    list: &'a mut Vec<T>,
    key: K,
    make: impl FnOnce(K) -> T,
) -> &'a mut T {
    let idx = *map.entry(key.clone()).or_insert_with(|| {
        let pos = list.len();
        list.push(make(key));
        pos
    });
    &mut list[idx]
}

impl History {
    pub fn new(raw_items: Arc<[core::Item]>, now: i64) -> Self {
        let raw = raw_items.clone();
        let items: Arc<[core::Item]> = if raw_items
            .iter()
            .any(|i| i.snapshot.kind == core::KIND_TYPO || core::ranking::is_display_noise(i))
        {
            raw_items
                .iter()
                .filter(|i| {
                    i.snapshot.kind != core::KIND_TYPO && !core::ranking::is_display_noise(i)
                })
                .cloned()
                .collect::<Vec<_>>()
                .into()
        } else {
            raw_items
        };
        let pinned_raw: Vec<_> = items.iter().filter(|i| i.pinned).cloned().collect();
        let mut saved: Vec<Arc<core::Item>> = core::ranking::group_favorites(pinned_raw)
            .into_iter()
            .map(Arc::new)
            .collect();
        let saved_count = saved.len() as i32;
        let clip_raw: Vec<_> = items
            .iter()
            .filter(|i| i.snapshot.kind == core::KIND_CLIPBOARD)
            .cloned()
            .collect();
        let mut clipboards: Vec<Arc<core::Item>> = core::ranking::group(&clip_raw)
            .into_iter()
            .map(Arc::new)
            .collect();
        let clipboard_count = clipboards.len() as i32;
        let mut ranked = core::ranking::recommendations(&items, now);
        // Preserve the existing relative order within each section, including saved prompts.
        if items.iter().any(|i| i.snapshot.sticky_at > 0) {
            saved.sort_by_key(|i| std::cmp::Reverse(i.snapshot.sticky_at));
            clipboards.sort_by_key(|i| std::cmp::Reverse(i.snapshot.sticky_at));
            ranked.sort_by_key(|r| std::cmp::Reverse(r.item.snapshot.sticky_at));
        }
        let (mut apps, mut by_app, mut groups, mut by_day_app) =
            (Vec::new(), HashMap::new(), Vec::new(), HashMap::new());
        for item in raw.iter().filter(|i| i.snapshot.kind != core::KIND_TYPO) {
            let (s, app) = (&item.snapshot, core::process_key(&item.snapshot.app));
            if app != "剪贴板" && s.kind != core::KIND_CLIPBOARD {
                bucket(&mut by_app, &mut apps, app.clone(), |k| {
                    (k, s.app.clone(), 0)
                })
                .2 += item.count() as i32;
            }
        }
        for (index, item) in items.iter().enumerate() {
            let s = &item.snapshot;
            let app = core::process_key(&s.app);
            let active = item.active_at();
            let date = core::ranking::local(active).date_naive();
            bucket(&mut by_day_app, &mut groups, (date, app), |(_, app)| {
                HistoryGroup {
                    display: Default::default(),
                    title: format!("{} · {}", core::ranking::period(active, now), s.app),
                    app,
                    indices: Vec::new(),
                    rows: Vec::new(),
                }
            })
            .indices
            .push(index);
        }
        for group in &mut groups {
            let records: Vec<_> = group.indices.iter().map(|&i| items[i].clone()).collect();
            group.rows = core::ranking::group_records(&records, true)
                .into_iter()
                .map(Arc::new)
                .collect();
        }
        groups.sort_by(|a, b| {
            let a_max = a.rows.first().map_or(0, |r| r.active_at());
            let b_max = b.rows.first().map_or(0, |r| r.active_at());
            b_max.cmp(&a_max)
        });
        let (mut pile_indices, mut by_pile) = (Vec::new(), HashMap::new());
        for (index, rank) in ranked.iter().enumerate() {
            bucket(
                &mut by_pile,
                &mut pile_indices,
                core::process_key(&rank.item.snapshot.app),
                |k| (k, Vec::new()),
            )
            .1
            .push(index);
        }
        let piles = pile_indices
            .into_iter()
            .map(|(app, indices)| {
                let mut collapsed = ranked[indices[0]].item.clone();
                if indices.len() > 1 {
                    collapsed.members = indices.iter().map(|&i| ranked[i].item.clone()).collect();
                }
                HistoryPile {
                    app,
                    indices,
                    collapsed: Arc::new(collapsed),
                }
            })
            .collect();
        Self {
            raw,
            originals: Default::default(),
            items,
            saved,
            saved_count,
            clipboards,
            clipboard_count,
            ranked,
            apps,
            groups,
            piles,
            minute: now / 600_000_000,
            search: Default::default(),
        }
    }
}

#[cfg(test)]
mod history_group_tests {
    use super::*;
    use chrono::{Local, TimeZone};

    fn local_ticks(day: u32, hour: u32, minute: u32) -> i64 {
        let time = Local
            .with_ymd_and_hms(2026, 6, day, hour, minute, 0)
            .single()
            .unwrap();
        let unix_epoch_ticks = 621_355_968_000_000_000;
        unix_epoch_ticks + time.timestamp() * core::TICKS_PER_SEC
    }

    fn item(id: &str, app: &str, day: u32, hour: u32, minute: u32) -> core::Item {
        let seen_at = local_ticks(day, hour, minute);
        core::Item {
            chain: id.into(),
            field_key: id.into(),
            snapshot: core::Snapshot {
                id: id.into(),
                kind: core::KIND_INPUT,
                created_at: seen_at,
                seen_at,
                app: app.into(),
                text: format!("票据 {id} 的完整输入正文").into(),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        }
    }

    #[test]
    fn history_groups_by_local_day_and_normalized_app() {
        let history = History::new(
            vec![
                item("a", "Editor.exe", 12, 10, 59),
                item("b", "Browser.exe", 12, 17, 31),
                item("c", "editor", 12, 11, 1),
                item("d", "EDITOR.EXE", 12, 11, 59),
                item("e", "editor.exe", 12, 12, 1),
                item("f", "editor.exe", 12, 17, 30),
                item("g", "Editor.exe", 11, 23, 59),
                item("h", "Editor.exe", 10, 17, 30),
                item("i", "editor.exe", 12, 0, 1),
            ]
            .into(),
            local_ticks(12, 18, 0),
        );
        let groups: Vec<_> = history
            .groups
            .iter()
            .map(|group| {
                (
                    group.title.as_str(),
                    group.app.as_str(),
                    group.indices.as_slice(),
                )
            })
            .collect();
        assert_eq!(
            groups,
            [
                ("今天 · Browser.exe", "browser", &[1][..]),
                ("今天 · Editor.exe", "editor", &[0, 2, 3, 4, 5, 8][..]),
                ("昨天 · Editor.exe", "editor", &[6][..]),
                ("2026-06-10 · Editor.exe", "editor", &[7][..]),
            ]
        );
        assert_eq!(history.groups[1].rows.len(), 6);
        assert_eq!(history.groups[1].rows[0].snapshot.id, "f");
    }
}

pub struct SharedState {
    inner: Mutex<State>,
    // Serialize file changes and vault transitions without holding the UI's state lock during I/O.
    storage: Mutex<()>,
    save_tx: mpsc::SyncSender<()>,
}
pub struct StateGuard<'a> {
    guard: Option<std::sync::MutexGuard<'a, State>>,
    acquired: Instant,
    waited: Duration,
}
impl SharedState {
    pub fn lock(&self) -> Result<StateGuard<'_>, &'static str> {
        let started = Instant::now();
        let guard = self.inner.lock().map_err(|_| "backend state poisoned")?;
        let acquired = Instant::now();
        Ok(StateGuard {
            guard: Some(guard),
            acquired,
            waited: acquired - started,
        })
    }
    /// A busy restore holds exclusive access while swapping the database. Avoid
    /// blocking the UI's regular refresh on that short-lived transaction.
    pub fn busy(&self) -> bool {
        matches!(
            self.inner.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        )
    }
    pub fn set_auto_lock_minutes(&self, mins: u32) {
        let _storage = self.storage.lock().unwrap();
        let mut s = self.lock().unwrap();
        s.settings.auto_lock_minutes = mins;
        if let Some(v) = &mut s.vault {
            v.set_auto_lock_ms(mins as u64 * 60_000);
        }
    }

    pub fn load_image(&self, sha256: &str) -> Result<Vec<u8>, String> {
        let _storage = self.storage.lock().map_err(|_| "存储锁已损坏".to_owned())?;
        let (vault, dir) = {
            let mut s = self.lock().map_err(|e| e.to_owned())?;
            if s.locked {
                return Err("票夹已锁定".into());
            }
            (s.vault.take(), s.dir.clone())
        };
        if let Some(mut v) = vault {
            let res = v.load_image(sha256);
            if res.is_ok() {
                v.unreadable_images.remove(sha256);
            }
            if let Ok(mut s) = self.lock() {
                s.vault = Some(v);
            }
            res
        } else {
            core::image_store::load(&dir, sha256, None)
        }
    }
}
impl std::ops::Deref for StateGuard<'_> {
    type Target = State;
    fn deref(&self) -> &State {
        self.guard.as_deref().unwrap()
    }
}
impl std::ops::DerefMut for StateGuard<'_> {
    fn deref_mut(&mut self) -> &mut State {
        self.guard.as_deref_mut().unwrap()
    }
}
impl Drop for StateGuard<'_> {
    fn drop(&mut self) {
        let held = self.acquired.elapsed();
        drop(self.guard.take());
        crate::metrics::record("state_wait", None, self.waited, 0, 0);
        crate::metrics::record("state_hold", None, held, 0, 0);
        if held > Duration::from_millis(50) {
            crate::metrics::record("state_hold_slow", None, held, 0, 0);
        }
    }
}

pub mod archives;
pub mod library;
pub mod maintenance;
mod tickets;
pub mod transfer;
pub enum Command {
    Transfer {
        task: transfer::Transfer,
        lock_after: bool,
    },
    Library(Box<library::Request>),
    EditTicket {
        id: Option<String>,
        label: String,
        text: String,
        category: Option<String>,
    },
    Sticky {
        ids: Vec<String>,
        on: bool,
    },
    Enabled(bool),
    Clear {
        keep_favorites: bool,
    },
    Undo(isize),
    Paste {
        window: isize,
        pid: u32,
        key: String,
        text: String,
        favorite_chain: Option<String>,
    },
    PasteRich {
        formats: Option<Arc<core::ClipFormats>>,
        window: isize,
        focus_hwnd: isize,
        pid: u32,
        key: String,
        text: String,
        image_sha256: Option<String>,
        source_path: Option<String>,
        plain_text_only: bool,
        chain_id: Option<String>,
        bump_order: bool,
        lock_after: bool,
    },
    CopyRich {
        formats: Option<Arc<core::ClipFormats>>,
        text: String,
        image_sha256: Option<String>,
        source_path: Option<String>,
        chain_id: String,
        bump_order: bool,
    },
    SaveFavorite {
        formats: Option<Arc<core::ClipFormats>>,
        text: String,
        app: String,
        category: String,
    },
    SaveFavoriteFromClipboard {
        category: String,
    },
    SaveFavoriteImage {
        formats: Option<Arc<core::ClipFormats>>,
        meta: core::ImageMeta,
        png: Vec<u8>,
        desc: String,
        category: String,
    },
    ToggleFavorite {
        chain_ids: Vec<String>,
        pinned: bool,
    },
    SetFavoriteCategory {
        chain_ids: Vec<String>,
        category: String,
    },
    RenameFavoriteCategory {
        old_name: String,
        new_name: String,
    },
    DeleteFavoriteCategory {
        name: String,
    },
    RecordUse {
        chain_id: String,
    },
    UseItem {
        chain_id: String,
        bump_order: bool,
    },
    MoveToTop {
        chain_id: String,
        in_favorites: bool,
    },
    DeleteChains {
        chain_ids: Vec<String>,
    },
    UnlockVault(String),
    LockVault,
    SetupVault {
        old_password: String,
        new_password: String,
    },
    DisableVault(String),
    Stop,
}
pub struct Backend {
    pub state: Arc<SharedState>,
    pub signals: Arc<Signals>,
    pub commands: mpsc::Sender<Command>,
    pub events: mpsc::Receiver<UiEvent>,
    worker: Option<thread::JoinHandle<()>>,
    writer: Option<thread::JoinHandle<()>>,
    clipboard_worker: Option<thread::JoinHandle<()>>,
    hooks: Option<thread::JoinHandle<()>>,
}

#[derive(Default)]
pub(crate) struct Budget {
    targets: HashMap<u32, (u64, u32)>,
}
impl Budget {
    fn wait(&self, pid: u32, now: u64) -> u64 {
        self.targets
            .get(&pid)
            .map_or(0, |t| t.0.saturating_sub(now))
    }
    fn ready(&self, pid: u32, now: u64) -> bool {
        self.wait(pid, now) == 0
    }
    fn record(&mut self, pid: u32, cost: u64, now: u64) -> bool {
        let t = self.targets.entry(pid).or_default();
        if cost >= u64::from(UIA_TRANSACTION_TIMEOUT_MS) {
            t.1 = (t.1 + 1).min(3);
            t.0 = now + 500 * u64::from(t.1);
            true
        } else {
            t.1 = 0;
            t.0 = 0;
            false
        }
    }
}

/// Retry discovery and revalidate focus. Only the editor can supply text.
#[derive(Default)]
struct ReadRecovery {
    due: Option<u64>,
    attempts: usize,
    focus_only: bool,
    skipped: Option<ProbeIssue>,
}
impl ReadRecovery {
    fn schedule(&mut self, now: u64) {
        if self.due.is_none() && (!self.focus_only || self.attempts == 0) {
            self.due = [400, 1200].get(self.attempts).map(|delay| now + delay);
        }
    }
    fn after_skip(
        &mut self,
        now: u64,
        issue: ProbeIssue,
        control: FocusKind,
        active: bool,
        slow: bool,
    ) -> (&'static str, &'static str) {
        let status = match issue {
            ProbeIssue::Protected | ProbeIssue::ProtectedControl => {
                *self = Self::default();
                return ("uia_protected", "受保护输入框 · 暂停采集");
            }
            ProbeIssue::FocusChanged => {
                *self = Self::default();
                return ("uia_focus_changed", "焦点已切换 · 等待重新识别");
            }
            _ if control == FocusKind::Navigation => {
                *self = Self::default();
                return ("uia_navigation", "当前焦点为导航控件");
            }
            ProbeIssue::PasswordUnsupported => "缺少密码标记 · 继续重试",
            ProbeIssue::PasswordQueryFailed => "属性查询未响应 · 继续重试",
            ProbeIssue::FocusTimeout => "焦点查询超时 · 等待重试",
            ProbeIssue::FocusUnavailable => "暂时无法定位焦点 · 等待重试",
            ProbeIssue::WindowUnverified => "窗口待复核 · 等待重试",
            ProbeIssue::RuntimeMissing => "控件标识待复核 · 等待重试",
        };
        // A new window's provider may not be ready on the first focus event.
        // Retry transient failures once, never poll an idle unsupported or slow control.
        if !active
            && (slow
                || matches!(
                    issue,
                    ProbeIssue::PasswordUnsupported | ProbeIssue::FocusTimeout
                ))
        {
            *self = Self::default();
        } else {
            self.focus_only |= !active;
            self.skipped.get_or_insert(issue);
            self.schedule(now);
        }
        ("uia_skipped", status)
    }
    fn take_due(&mut self, now: u64) -> bool {
        if !self.due.is_some_and(|at| now >= at) {
            return false;
        }
        self.attempts += 1;
        self.due = None;
        true
    }
}

#[derive(Clone, Debug)]
struct CommittedPacket {
    window: isize,
    focus_hwnd: isize,
    focus_seq: u64,
    pid: u32,
    started: u64,
    field_key: String,
    episode: String,
    chain_id: String,
    created_while_locked: bool,
}

#[derive(Default)]
struct PacketFallback {
    window: isize,
    focus_hwnd: isize,
    focus_seq: u64,
    pid: u32,
    started: u64,
    app: String,
    title: String,
    episode: String,
    chain_id: String,
    created_while_locked: bool,
    units: Vec<u16>,
    last_at: u64,
    suppressed: bool,
    recent_committed: Vec<CommittedPacket>,
    protected_turns: HashSet<(isize, isize, u64)>,
    protected_native_hwnds: HashSet<(u32, u64, isize)>,
}
impl PacketFallback {
    fn field_key(&self) -> String {
        match (self.focus_hwnd != 0, self.focus_seq != 0) {
            (true, true) => format!(
                "packet:{}:{}:{}:{}:seq:{}",
                self.pid, self.started, self.window, self.focus_hwnd, self.focus_seq
            ),
            (true, false) => format!(
                "packet:{}:{}:{}:{}",
                self.pid, self.started, self.window, self.focus_hwnd
            ),
            (false, true) => format!(
                "packet:{}:{}:{}:seq:{}",
                self.pid, self.started, self.window, self.focus_seq
            ),
            (false, false) => format!("packet:{}:{}:{}", self.pid, self.started, self.window),
        }
    }
    fn clear(&mut self) {
        self.units.clear();
        self.episode.clear();
        self.chain_id.clear();
        self.created_while_locked = false;
        self.last_at = 0;
    }
    fn suppress(&mut self, window: isize) {
        if window != 0 {
            self.window = window;
            self.clear();
            self.suppressed = true;
        }
    }
    fn remember_protected_native(&mut self, pid: u32, started: u64, native_hwnd: isize) {
        if pid != 0 && native_hwnd != 0 {
            if self.protected_native_hwnds.len() >= 64 {
                self.protected_native_hwnds.clear();
            }
            self.protected_native_hwnds
                .insert((pid, started, native_hwnd));
        }
    }
    fn remember_protected_turn(&mut self, window: isize, focus_hwnd: isize, focus_seq: u64) {
        if window != 0 && (focus_hwnd != 0 || focus_seq != 0) {
            if self.protected_turns.len() >= 128 {
                self.protected_turns.clear();
            }
            self.protected_turns.insert((window, focus_hwnd, focus_seq));
        }
    }
    fn is_control_protected(
        &self,
        pid: u32,
        started: u64,
        window: isize,
        focus_hwnd: isize,
        focus_seq: u64,
    ) -> bool {
        if pid != 0
            && focus_hwnd != 0
            && self
                .protected_native_hwnds
                .contains(&(pid, started, focus_hwnd))
        {
            return true;
        }
        self.protected_turns
            .iter()
            .any(|&(w, fh, fs)| Self::matches_control(window, focus_hwnd, focus_seq, w, fh, fs))
    }
    fn matches_control(
        rec_window: isize,
        rec_focus: isize,
        rec_seq: u64,
        window: isize,
        focus_hwnd: isize,
        focus_seq: u64,
    ) -> bool {
        if rec_window != window || window == 0 {
            return false;
        }
        // Identity insufficient: never wipe whole window on control-level protection.
        if focus_hwnd == 0 && focus_seq == 0 {
            return false;
        }
        if focus_hwnd != 0 && rec_focus != 0 && rec_focus != focus_hwnd {
            return false;
        }
        if focus_seq != 0 && rec_seq != 0 && rec_seq != focus_seq {
            return false;
        }
        if focus_hwnd != 0 && rec_focus == 0 {
            return focus_seq != 0 && rec_seq == focus_seq;
        }
        if focus_seq != 0 && rec_seq == 0 {
            return focus_hwnd != 0 && rec_focus == focus_hwnd;
        }
        true
    }
    #[cfg(test)]
    fn purge_and_suppress(&mut self, window: isize, state: &Arc<SharedState>) -> bool {
        self.purge_and_suppress_window(window, state)
    }
    fn purge_and_suppress_window(&mut self, window: isize, state: &Arc<SharedState>) -> bool {
        if window == 0 {
            return false;
        }
        let mut to_revoke: Vec<core::vault::PendingRevocation> = Vec::new();
        if !self.episode.is_empty() && self.window == window {
            let key = self.field_key();
            let ep = std::mem::take(&mut self.episode);
            let cid = std::mem::take(&mut self.chain_id);
            let created_locked = self.created_while_locked;
            to_revoke.push(core::vault::PendingRevocation {
                field_key: key,
                episode: ep,
                chain_id: cid,
                created_while_locked: created_locked,
                needs_unlocked_purge: !created_locked,
            });
        }
        let mut kept = Vec::with_capacity(self.recent_committed.len());
        for rec in self.recent_committed.drain(..) {
            if rec.window == window {
                to_revoke.push(core::vault::PendingRevocation {
                    field_key: rec.field_key,
                    episode: rec.episode,
                    chain_id: rec.chain_id,
                    created_while_locked: rec.created_while_locked,
                    needs_unlocked_purge: !rec.created_while_locked,
                });
            } else {
                kept.push(rec);
            }
        }
        self.recent_committed = kept;
        if self.window == window || self.window == 0 {
            self.window = window;
            self.clear();
            self.suppressed = true;
        }
        enqueue_and_process_revocations(state, to_revoke)
    }
    fn purge_and_suppress_control(
        &mut self,
        window: isize,
        focus_hwnd: isize,
        focus_seq: u64,
        state: &Arc<SharedState>,
    ) -> bool {
        if window == 0 || (focus_hwnd == 0 && focus_seq == 0) {
            return false;
        }
        self.remember_protected_turn(window, focus_hwnd, focus_seq);
        let mut to_revoke: Vec<core::vault::PendingRevocation> = Vec::new();
        let current_matches = Self::matches_control(
            self.window,
            self.focus_hwnd,
            self.focus_seq,
            window,
            focus_hwnd,
            focus_seq,
        );
        let live_matches = !self.episode.is_empty() && current_matches;
        if live_matches {
            let key = self.field_key();
            let ep = std::mem::take(&mut self.episode);
            let cid = std::mem::take(&mut self.chain_id);
            let created_locked = self.created_while_locked;
            to_revoke.push(core::vault::PendingRevocation {
                field_key: key,
                episode: ep,
                chain_id: cid,
                created_while_locked: created_locked,
                needs_unlocked_purge: !created_locked,
            });
        }
        let cur_pid = self.pid;
        let cur_started = self.started;
        let mut kept = Vec::with_capacity(self.recent_committed.len());
        for rec in self.recent_committed.drain(..) {
            let same_proc =
                cur_pid == 0 || rec.pid == 0 || (rec.pid == cur_pid && rec.started == cur_started);
            if same_proc
                && Self::matches_control(
                    rec.window,
                    rec.focus_hwnd,
                    rec.focus_seq,
                    window,
                    focus_hwnd,
                    focus_seq,
                )
            {
                to_revoke.push(core::vault::PendingRevocation {
                    field_key: rec.field_key,
                    episode: rec.episode,
                    chain_id: rec.chain_id,
                    created_while_locked: rec.created_while_locked,
                    needs_unlocked_purge: !rec.created_while_locked,
                });
            } else {
                kept.push(rec);
            }
        }
        self.recent_committed = kept;

        // Only clear & suppress the live buffer if the live control ITSELF matches;
        // a late event for a previous control must NOT wipe or suppress a newer control.
        if current_matches {
            self.clear();
            self.suppressed = true;
        } else if self.window == 0 {
            self.window = window;
            self.focus_hwnd = focus_hwnd;
            self.focus_seq = focus_seq;
            self.clear();
            self.suppressed = true;
        }
        enqueue_and_process_revocations(state, to_revoke)
    }
    fn unsuppress(&mut self, window: isize) {
        if self.window == window
            && !self.is_control_protected(
                self.pid,
                self.started,
                self.window,
                self.focus_hwnd,
                self.focus_seq,
            )
        {
            self.suppressed = false;
        }
    }
    fn pop_char(&mut self) {
        if let Some(last) = self.units.pop() {
            if (0xdc00..=0xdfff).contains(&last)
                && self
                    .units
                    .last()
                    .is_some_and(|h| (0xd800..=0xdbff).contains(h))
            {
                self.units.pop();
            }
        }
    }
    fn sync_live(&mut self, state: &Arc<SharedState>, at: u64) {
        if self.suppressed || self.app.is_empty() || self.units.is_empty() {
            return;
        }
        if self.is_control_protected(
            self.pid,
            self.started,
            self.window,
            self.focus_hwnd,
            self.focus_seq,
        ) {
            self.clear();
            self.suppressed = true;
            return;
        }
        let text = String::from_utf16_lossy(&self.units);
        let trimmed = text.trim_matches('\0');
        if trimmed.trim().is_empty() {
            return;
        }
        if self.episode.is_empty() {
            self.episode = core::id();
        }
        let key = self.field_key();
        let field = core::Field {
            key: key.clone(),
            app: self.app.clone(),
            title: self.title.clone(),
            label: "Unicode 输入流".into(),
        };
        let input = core::session::Input {
            episode: self.episode.clone(),
            text: trimmed.to_owned(),
            before: String::new(),
            after: String::new(),
        };
        self.last_at = at;
        let mut s = state.lock().unwrap();
        let locked = s.locked;
        s.engine
            .input(&field, &input, core::KIND_INPUT, core::now());
        if let Some(cid) = s.engine.episode_chain_id(&key, &self.episode) {
            self.chain_id = cid;
        }
        if locked {
            self.created_while_locked = true;
        }
        drop(s);
        let _ = state.save_tx.try_send(());
    }
    fn commit(&mut self, state: &Arc<SharedState>, signals: &Signals) {
        if !self.suppressed && !self.app.is_empty() && !self.units.is_empty() {
            self.sync_live(state, self.last_at);
            if !self.episode.is_empty() {
                let rec = CommittedPacket {
                    window: self.window,
                    focus_hwnd: self.focus_hwnd,
                    focus_seq: self.focus_seq,
                    pid: self.pid,
                    started: self.started,
                    field_key: self.field_key(),
                    episode: self.episode.clone(),
                    chain_id: self.chain_id.clone(),
                    created_while_locked: self.created_while_locked,
                };
                if !self
                    .recent_committed
                    .iter()
                    .any(|r| r.episode == rec.episode && r.field_key == rec.field_key)
                {
                    if self.recent_committed.len() >= 16 {
                        self.recent_committed.remove(0);
                    }
                    self.recent_committed.push(rec);
                }
            }
            flush(state, signals);
        }
        self.clear();
    }
}

fn enqueue_and_process_revocations(
    state: &Arc<SharedState>,
    to_revoke: Vec<core::vault::PendingRevocation>,
) -> bool {
    if to_revoke.is_empty() {
        return false;
    }
    let _storage = state.storage.lock().unwrap();
    {
        let mut s = state.lock().unwrap();
        for mut rev in to_revoke {
            if rev.chain_id.is_empty() {
                if let Some(cid) = s.engine.episode_chain_id(&rev.field_key, &rev.episode) {
                    rev.chain_id = cid;
                }
            }
            if !s.pending_revocations.iter().any(|existing| {
                existing.field_key == rev.field_key
                    && existing.episode == rev.episode
                    && existing.chain_id == rev.chain_id
            }) {
                s.pending_revocations.push(rev);
            }
        }
        s.revocation_retry_pending = true;
    }
    match process_pending_revocations_serialized(state) {
        Ok(revoked) => {
            publish_history(state);
            revoked
        }
        Err(e) => {
            publish_history(state);
            fail(state, e);
            false
        }
    }
}

fn process_pending_revocations_serialized(state: &Arc<SharedState>) -> Result<bool, String> {
    let (dir, locked, vault_configured, pending) = {
        let s = state.lock().unwrap();
        if s.pending_revocations.is_empty() {
            return Ok(false);
        }
        (
            s.dir.clone(),
            s.locked,
            s.vault_configured,
            s.pending_revocations.clone(),
        )
    };

    let mut revoked_any = false;
    if !locked {
        // Unlocked (plain store or unlocked vault): remove from engine and flush to disk.
        let mut need_flush = false;
        {
            let mut s = state.lock().unwrap();
            for rev in &pending {
                let mut hit = s.engine.remove_episode(&rev.field_key, &rev.episode);
                if !hit
                    && !rev.chain_id.is_empty()
                    && s.engine
                        .store
                        .chains
                        .get(&rev.chain_id)
                        .is_some_and(|c| !c.pinned)
                {
                    s.engine.store.delete(&rev.chain_id);
                    hit = true;
                }
                if hit {
                    if !vault_configured {
                        s.engine.store.mark_rewrite();
                    }
                    need_flush = true;
                    revoked_any = true;
                }
            }
        }
        if !need_flush {
            // The first attempt may already have removed the chain from the
            // in-memory engine before the disk write failed. A retry then
            // sees no live chain, but it still has to rewrite the complete
            // current store before the revocation marker can be cleared.
            let mut s = state.lock().unwrap();
            if !vault_configured {
                s.engine.store.mark_rewrite();
            }
            need_flush = true;
        }

        // Persist deletion to disk before clearing pending_revocations!
        let flush_res = if need_flush {
            let mut s = state.lock().unwrap();
            if let Some(mut vault) = s.vault.take() {
                let revision = s.engine.store.revision;
                vault.chains = s.engine.store.chains.clone();
                drop(s);
                let r = vault.flush_unlocked();
                let mut s = state.lock().unwrap();
                s.vault = Some(vault);
                if r.is_ok() {
                    s.engine.store.acknowledge_snapshot(revision);
                }
                r
            } else {
                let batch = s.engine.store.prepare_flush();
                drop(s);
                match batch {
                    Ok(None) => Ok(()),
                    Ok(Some(batch)) => {
                        let outcome = batch.write();
                        state
                            .lock()
                            .unwrap()
                            .engine
                            .store
                            .finish_flush(outcome)
                            .map(|_| ())
                    }
                    Err(e) => Err(e),
                }
            }
        } else {
            Ok(())
        };

        if let Err(e) = flush_res {
            let persist_res = core::vault::save_pending_revocations(&dir, &pending);
            let mut s = state.lock().unwrap();
            s.revocation_retry_pending = true;
            s.revocation_unpersisted = persist_res.is_err();
            return Err(format!("受保护输入撤回写盘失败：{e}"));
        }

        // Disk flush succeeded -> clear pending revocations and remove disk marker.
        if let Err(e) = core::vault::save_pending_revocations(&dir, &[]) {
            let mut s = state.lock().unwrap();
            s.revocation_retry_pending = true;
            return Err(format!("受保护输入撤回标记清理失败：{e}"));
        }
        let mut s = state.lock().unwrap();
        s.pending_revocations.clear();
        s.revocation_retry_pending = false;
        s.revocation_unpersisted = false;
        return Ok(revoked_any);
    }

    // Locked vault: NEVER re-acquire private keys.
    // 1. Revoke any frames in pending_mail / vault.dropbox.
    // 2. Persist remaining revocations (failed dropbox or pre-lock vault.dat items) to vault.revocations.json.
    let mut remaining: Vec<core::vault::PendingRevocation> = Vec::new();
    let mut retry_needed = false;
    let mut first_err: Option<String> = None;
    {
        let mut s = state.lock().unwrap();
        for mut rev in pending {
            // Also remove from transient in-memory engine if not yet sealed into dropbox.
            if s.engine.remove_episode(&rev.field_key, &rev.episode) {
                revoked_any = true;
            } else if !rev.chain_id.is_empty()
                && s.engine
                    .store
                    .chains
                    .get(&rev.chain_id)
                    .is_some_and(|c| !c.pinned)
            {
                s.engine.store.delete(&rev.chain_id);
                revoked_any = true;
            }

            let mut dropbox_failed = false;
            let mut was_in_dropbox = false;
            if let (false, Some(vault)) = (rev.chain_id.is_empty(), s.vault.as_mut()) {
                if vault.has_locked_chain(&rev.chain_id) {
                    was_in_dropbox = true;
                    match vault.revoke_locked_chain(&rev.chain_id) {
                        Ok(removed) => {
                            revoked_any |= removed;
                        }
                        Err(e) => {
                            dropbox_failed = true;
                            retry_needed = true;
                            if first_err.is_none() {
                                first_err = Some(format!("锁定信箱撤回失败：{e}"));
                            }
                        }
                    }
                }
            }
            if dropbox_failed {
                remaining.push(rev);
            } else if !rev.created_while_locked {
                // Record was created while unlocked (may already be in vault.dat); defer purge until unlock.
                rev.needs_unlocked_purge = true;
                revoked_any = true;
                remaining.push(rev);
            } else if !was_in_dropbox && rev.needs_unlocked_purge {
                remaining.push(rev);
            }
        }
    }

    let save_res = core::vault::save_pending_revocations(&dir, &remaining);
    let mut s = state.lock().unwrap();
    s.pending_revocations = remaining;
    if let Err(e) = save_res {
        s.revocation_retry_pending = true;
        s.revocation_unpersisted = true;
        return Err(format!(
            "受保护撤回标记无法落盘，退出后解锁可能恢复该输入：{e}"
        ));
    }
    s.revocation_unpersisted = false;
    s.revocation_retry_pending = retry_needed;
    if let Some(e) = first_err {
        return Err(e);
    }
    Ok(revoked_any)
}

pub(crate) fn preserve_verified_text(
    state: &Arc<SharedState>,
    signals: &Signals,
    target: &Target,
    session: &Session,
) {
    if session.composing
        || !session.exact
        || session.current.is_empty()
        || target.is_protected_field()
    {
        return;
    }
    let mut s = state.lock().unwrap();
    if !s.enabled || s.settings.excludes_process(&target.field.app) {
        return;
    }
    let before = s.engine.store.revision;
    s.engine
        .baseline(&target.field, &session.current, core::now());
    let changed = s.engine.store.revision != before;
    drop(s);
    if changed {
        flush(state, signals);
    }
}

#[derive(Default)]
struct ContentRead {
    sequence: u64,
    last_read: u64,
    retry_at: u64,
}
impl ContentRead {
    fn pending_at(
        &self,
        sequence: u64,
        quiet_at: Option<u64>,
        value_changed_at: u64,
    ) -> Option<u64> {
        (sequence != self.sequence).then(|| {
            // An app can change text without a key event. Catch the last value after a
            // short pause. Selection alone keeps the usual interval, and a burst
            // cannot push the next read past its original deadline.
            let mut due = self.last_read + 120;
            if quiet_at.is_none() && value_changed_at != 0 && value_changed_at >= self.last_read {
                due = due.min((value_changed_at + 25).max(self.last_read + 40));
            }
            due.max(self.retry_at)
                .max(quiet_at.map_or(0, |q| q.min(self.last_read + 1200)))
        })
    }
    fn finish(&mut self, sequence: u64, now: u64, succeeded: bool) {
        self.last_read = now;
        if succeeded {
            self.sequence = sequence;
            self.retry_at = 0;
        } else {
            self.retry_at = now + 1000;
        }
    }
}

fn capture_wait(
    enabled: bool,
    clock: u64,
    cooldown: u64,
    key_due: Option<u64>,
    content_due: Option<u64>,
) -> u64 {
    if !enabled {
        return 1000;
    }
    key_due
        .into_iter()
        .chain(content_due)
        .min()
        .map_or(1000, |at| {
            at.saturating_sub(clock).max(cooldown).clamp(1, 1000)
        })
}

fn load_state(
    dir: PathBuf,
    engine: Engine,
    vault: Option<core::vault::PasswordVault>,
    settings: Settings,
    pending_revocations: Vec<core::vault::PendingRevocation>,
    demo: bool,
) -> (Arc<SharedState>, mpsc::Receiver<()>) {
    let vault_configured = vault.is_some();
    let locked = vault_configured;
    let history_revision = engine.store.revision;
    let items: Arc<[core::Item]> = if locked {
        Vec::new().into()
    } else {
        core::history_from(engine.store.chains.values().map(Arc::as_ref)).into()
    };
    let history = Arc::new(History::new(items, core::now()));
    let status = status_text(locked, !demo, demo);
    let (save_tx, save_rx) = mpsc::sync_channel(1);
    let state = Arc::new(SharedState {
        storage: Mutex::new(()),
        save_tx,
        inner: Mutex::new(State {
            engine,
            vault,
            vault_configured,
            locked,
            settings,
            dir,
            demo,
            enabled: !demo,
            status,
            error: false,
            last_window: 0,
            last_pid: 0,
            last_key: String::new(),
            bounds: RECT::default(),
            caret: RECT::default(),
            heartbeat: d::millis(),
            reads: 0,
            history_revision,
            history,
            pending_images: Vec::new(),
            pending_revocations,
            revocation_retry_pending: false,
            revocation_unpersisted: false,
        }),
    });
    (state, save_rx)
}

/// Open an explicitly staged migration copy without installing any desktop integration.
/// No capture, startup registration, retention, GC, old-version import or background writes.
pub fn open_offline_for_verification(dir: PathBuf) -> Result<Arc<SharedState>, String> {
    let dir = dir.canonicalize().map_err(|e| e.to_string())?;
    if !dir.join(".migration-fixture").is_file()
        || Some(Settings::directory()?)
            .into_iter()
            .chain(Settings::previous_directory())
            .any(|root| root.canonicalize().is_ok_and(|root| root == dir))
        || (dir
            .file_name()
            .is_some_and(|s| s.eq_ignore_ascii_case("Data"))
            && dir.with_file_name("GlobalUndo.exe").is_file())
        || !dir.join("records.dat").is_file()
        || [
            "vault.key",
            "vault.dat",
            "vault.dropbox",
            "archive.transition",
            "vault.transition",
            "vault.revocations.json",
        ]
        .iter()
        .any(|p| dir.join(p).exists())
        || !find_unmarked_staging_dirs(&dir)?.is_empty()
    {
        return Err("仅可核验已隔离的完整免密库副本".into());
    }
    let settings = Settings::load(&dir, false)?;
    let store = Store::open(dir.join("records.dat"))?;
    if store.was_repaired() {
        return Err("验证副本存在需要修复的记录".into());
    }
    let (state, _) = load_state(dir, Engine::new(store), None, settings, Vec::new(), false);
    state.lock().unwrap().enabled = false;
    Ok(state)
}

impl Backend {
    pub fn start(dir: PathBuf, demo: bool, only: Option<u32>) -> Result<Self, String> {
        if !demo && only.is_none() {
            crate::metrics::init_log(&dir);
        }
        if !demo {
            fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            archives::recover_interrupted(&dir)?;
            recover_or_validate_storage(&dir)?;
        }
        let import = !demo
            && only.is_none()
            && dir == Settings::directory()?
            && !std::env::args_os().any(|arg| arg == "--data-dir")
            && !dir.join("vault.key").exists();
        let mut settings = Settings::load(&dir, import)?;
        if !demo && only.is_none() {
            maintenance::protect_upgrade(&dir)?;
        }
        if demo || only.is_some() {
            settings.start_with_windows = false;
        }
        crate::platform::tracker::set_clipboard_processes(settings.clipboard_process_keys());
        if !demo {
            crate::platform::clipboard_image::cleanup_stale_temp_images_on_startup();
        }
        let vault_configured = !demo && core::vault::PasswordVault::is_configured(&dir);
        let auto_lock_ms = settings.auto_lock_minutes as u64 * 60_000;
        let mut pending_revocations = if !demo {
            core::vault::load_pending_revocations(&dir)?
        } else {
            Vec::new()
        };
        let locked = vault_configured;
        let (vault, engine) = if vault_configured {
            let v = core::vault::PasswordVault::open_locked(&dir, auto_lock_ms)?;
            (Some(v), Engine::new(Store::in_memory(Default::default())))
        } else {
            let mut eng = Engine::new(Store::open(dir.join("records.dat"))?);
            let log_was_repaired = eng.store.was_repaired();
            if !pending_revocations.is_empty() {
                if core::vault::apply_revocations_to_chains(
                    &mut eng.store.chains,
                    &pending_revocations,
                ) > 0
                {
                    eng.store.mark_rewrite();
                    eng.store.flush()?;
                }
                if core::vault::save_pending_revocations(&dir, &[]).is_ok() {
                    pending_revocations.clear();
                }
            }
            if demo && eng.store.chains.is_empty() {
                seed(&mut eng);
                eng.store.flush()?;
            }
            eng.prune(settings.max_days, settings.max_records, core::now());
            eng.store.flush()?;
            if !log_was_repaired
                && !dir.join("vault.transition").exists()
                && find_unmarked_staging_dirs(&dir).is_ok_and(|v| v.is_empty())
            {
                let alive = eng.referenced_images();
                core::image_store::gc(&dir, &alive);
            }
            (None, eng)
        };
        let (state, save_rx) = load_state(
            dir,
            engine,
            vault,
            settings.clone(),
            pending_revocations,
            demo,
        );
        let ((wake_tx, wake_rx), (clip_tx, clip_rx), (ui_tx, events), (commands, rx)) = (
            mpsc::sync_channel(1),
            mpsc::sync_channel(1),
            mpsc::channel(),
            mpsc::channel(),
        );
        let signals = Signals::new(
            wake_tx,
            clip_tx,
            ui_tx.clone(),
            &settings.hotkey,
            &settings.undo_hotkey,
        );
        signals.enabled.store(!demo, Relaxed);
        signals
            .autostart
            .store(settings.start_with_windows, Relaxed);
        signals
            .max_records
            .store(settings.max_records as u32, Relaxed);
        signals.vault_configured.store(vault_configured, Relaxed);
        signals.vault_locked.store(locked, Relaxed);
        signals
            .auto_lock_minutes
            .store(settings.auto_lock_minutes, Relaxed);
        signals
            .popup_position
            .store(settings.popup_position.as_u8(), Relaxed);
        let hooks = if demo { None } else { Some(signals.start()?) };
        let (worker, clipboard_worker) = if demo {
            (None, None)
        } else {
            let (s, g, history_state) = (state.clone(), signals.clone(), state.clone());
            let (history_tx, history_rx) = mpsc::sync_channel(1);
            let clip_history_tx = history_tx.clone();
            let history_signals = signals.clone();
            thread::spawn(move || loop {
                let until_minute = 600_000_000 - core::now().rem_euclid(600_000_000);
                if matches!(
                    history_rx.recv_timeout(Duration::from_nanos(until_minute as u64 * 100)),
                    Err(mpsc::RecvTimeoutError::Disconnected)
                ) {
                    break;
                }
                publish_history(&history_state);
                history_signals.wake_ui();
            });
            let clipboard_worker = if only.is_none() {
                let (cs, cg) = (state.clone(), signals.clone());
                thread::Builder::new()
                    .name("GlobalUndo Clipboard".into())
                    .spawn(move || run_clipboard(cs, cg, clip_rx, clip_history_tx))
                    .ok()
            } else {
                None
            };
            let worker = thread::Builder::new()
                .name("GlobalUndo Capture".into())
                .spawn(move || run(s, g, rx, wake_rx, ui_tx, only, history_tx))
                .map_err(|e| e.to_string())?;
            (Some(worker), clipboard_worker)
        };
        let writer = if demo {
            None
        } else {
            let (s, g) = (state.clone(), signals.clone());
            Some(
                thread::Builder::new()
                    .name("GlobalUndo Storage".into())
                    .spawn(move || run_writer(s, g, save_rx))
                    .map_err(|e| e.to_string())?,
            )
        };
        Ok(Self {
            state,
            signals,
            commands,
            events,
            worker,
            writer,
            clipboard_worker,
            hooks,
        })
    }
    pub fn has_worker(&self) -> bool {
        self.worker.is_some()
    }
    pub fn command(&self, command: Command) {
        if matches!(command, Command::LockVault) {
            self.signals.lock_requested.store(true, Relaxed);
        }
        if self.worker.is_none() && !matches!(command, Command::Stop) {
            if exec_data_command(&self.state, &self.signals, command, true) {
                publish_history(&self.state);
            }
            return;
        }
        let _ = self.commands.send(command);
        self.signals.wake();
    }
    pub fn clear_demo(&self) {
        self.clear_demo_filtered(false);
    }
    pub fn clear_demo_filtered(&self, keep_favorites: bool) {
        clear(&self.state, &self.signals, keep_favorites);
        publish_history(&self.state);
    }
    pub fn refresh_demo_history(&self) {
        publish_history(&self.state);
    }
    pub fn load_image(&self, sha256: &str) -> Result<Vec<u8>, String> {
        self.state.load_image(sha256)
    }
    #[cfg(test)]
    pub(crate) fn attach_test_writer(&mut self) {
        assert!(self.writer.is_none() && self.hooks.is_none());
        let (tx, rx) = mpsc::sync_channel(1);
        Arc::get_mut(&mut self.state).unwrap().save_tx = tx;
        let (state, signals) = (self.state.clone(), self.signals.clone());
        self.writer = Some(thread::spawn(move || run_writer(state, signals, rx)));
    }
    #[cfg(test)]
    pub(crate) fn attach_hidden_worker(
        &mut self,
        work: impl FnOnce(Arc<SharedState>, Arc<Signals>) -> Vec<DepartedObservation> + Send + 'static,
    ) -> mpsc::Receiver<()> {
        assert!(self.worker.is_none() && self.hooks.is_none());
        let ((commands, requests), (finished, completion)) = (mpsc::channel(), mpsc::channel());
        self.commands = commands;
        let (state, signals) = (self.state.clone(), self.signals.clone());
        self.worker = Some(thread::spawn(move || {
            let pending = work(state.clone(), signals.clone());
            assert!(matches!(
                requests.recv_timeout(Duration::from_secs(10)),
                Ok(Command::Stop)
            ));
            assert!(
                pending.len() == 1 && !pending[0].worker.is_finished() && flush(&state, &signals)
            );
            drop(pending);
            let _ = finished.send(());
        }));
        completion
    }
    pub fn stop(&mut self) {
        self.command(Command::Stop);
        self.signals.shutdown();
        let _ = self.state.save_tx.try_send(());
        if let Some(h) = self.hooks.take() {
            let _ = h.join();
        }
        if let Some(h) = self.clipboard_worker.take() {
            let until = Instant::now() + Duration::from_millis(600);
            while !h.is_finished() && Instant::now() < until {
                thread::sleep(Duration::from_millis(10));
            }
            if h.is_finished() {
                let _ = h.join();
            }
        }
        if let Some(h) = self.worker.take() {
            let until = Instant::now() + Duration::from_millis(1500);
            while !h.is_finished() && Instant::now() < until {
                thread::sleep(Duration::from_millis(10));
            }
            if h.is_finished() {
                let _ = h.join();
            }
        }
        if let Some(h) = self.writer.take() {
            let until = Instant::now() + Duration::from_millis(1500);
            while !h.is_finished() && Instant::now() < until {
                thread::sleep(Duration::from_millis(10));
            }
            if h.is_finished() {
                let _ = h.join();
            }
        }
        crate::platform::clipboard_image::cleanup_managed_temp_images();
    }
}
impl Drop for Backend {
    fn drop(&mut self) {
        self.stop();
    }
}

fn notice(tx: &mpsc::Sender<UiEvent>, s: impl Into<String>) {
    let _ = tx.send(UiEvent::Notice(s.into()));
}
fn is_self_process(app: &str) -> bool {
    matches!(
        core::process_key(app).as_str(),
        "global-undo" | "globalundo"
    )
}
fn excludes(state: &SharedState, app: &str) -> bool {
    state.lock().unwrap().settings.excludes_process(app)
}
fn reset_target(target: &mut Option<Target>, key_reads: &mut Vec<u64>, signals: &Signals) {
    *target = None;
    key_reads.clear();
    signals.active_target_window.store(0, Relaxed);
    signals.watch(0);
}
fn record_uia(
    kind: &'static str,
    app: &str,
    pid: u32,
    elapsed: Duration,
    budget: &mut Budget,
) -> (u64, bool) {
    crate::metrics::record(kind, Some(app), elapsed, 0, 0);
    let cost = elapsed.as_millis() as u64;
    let slow = budget.record(pid, cost, d::millis());
    if slow {
        crate::metrics::record("slow_process", Some(app), elapsed, 0, 0);
        crate::metrics::log_event(
            "slow_process",
            Some(app),
            &format!("{kind} elapsed_ms={cost}"),
        );
    }
    (cost, slow)
}
const SAVE_DELAY: Duration = Duration::from_millis(150);
const RETRY_DELAY: Duration = Duration::from_secs(1);

fn run_writer(state: Arc<SharedState>, signals: Arc<Signals>, rx: mpsc::Receiver<()>) {
    // One wake holds an entire burst. Further edits cannot postpone its deadline.
    while rx.recv().is_ok() {
        let delay = {
            let s = state.lock().unwrap();
            if s.error {
                RETRY_DELAY
            } else if s.vault_configured {
                Duration::from_millis(500)
            } else {
                SAVE_DELAY
            }
        };
        let until = Instant::now() + delay;
        while !signals.stop.load(Relaxed) && Instant::now() < until {
            if rx
                .recv_timeout(until.saturating_duration_since(Instant::now()))
                .is_err()
            {
                break;
            }
        }
        let stopping = signals.stop.load(Relaxed);
        let ok = flush(&state, &signals);
        if ok {
            publish_history(&state);
            signals.wake_ui();
        }
        if stopping {
            break;
        }
    }
}

fn fail(state: &Arc<SharedState>, error: String) {
    let mut s = state.lock().unwrap();
    let first = !s.error;
    s.error = true;
    s.status = if s.revocation_unpersisted {
        "受保护撤回标记未落盘 · 退出后解锁可能恢复该输入".into()
    } else if s.revocation_retry_pending {
        "受保护输入撤回未完成 · 正在重试".into()
    } else if !s.pending_images.is_empty() {
        "保存失败 · 正在重试，退出将丢失未保存图片".into()
    } else if s.dir.join("vault.transition").exists() {
        "旧切换副本待清理 · 正在重试".into()
    } else {
        "保存失败 · 正在重试，退出将丢失未保存内容".into()
    };
    drop(s);
    if first {
        crate::metrics::log_event("flush_error", None, &error);
    }
    let _ = state.save_tx.try_send(());
}

fn can_accept_verified_text(state: &Arc<SharedState>) -> bool {
    let s = state.lock().unwrap();
    if !s.error {
        return true;
    }
    // An image-only write failure must not discard a separately verified
    // text draft.  Other storage failures still block late reads because
    // accepting them would make the loss window larger.
    s.status.starts_with("保存失败")
        && !s.pending_images.is_empty()
        && !s.engine.store.flush_retry_pending()
        && !s.revocation_retry_pending
        && !s.revocation_unpersisted
        && !s.dir.join("vault.transition").exists()
}

fn record_favorite_image_in_engine(
    s: &mut State,
    meta: core::ImageMeta,
    desc: &str,
    category: &str,
    at: i64,
    formats: Option<Arc<core::ClipFormats>>,
) {
    let cat = category.trim().to_owned();
    let clean_desc = {
        let t = desc.trim_matches('\0');
        if t.trim().is_empty() {
            format_clipboard_image_desc(meta.width, meta.height, &meta.format, &meta.source_path)
        } else {
            t.to_owned()
        }
    };
    let existing = (!s.locked)
        .then(|| {
            s.engine
                .store
                .chains
                .values()
                .find(|c| {
                    c.pinned
                        && c.versions
                            .iter()
                            .any(|v| v.image.as_ref().is_some_and(|im| im.sha256 == meta.sha256))
                })
                .map(|c| (**c).clone())
        })
        .flatten();
    if let Some(mut updated) = existing {
        updated.updated_at = at;
        if !cat.is_empty() {
            updated.category = cat;
        }
        for (idx, v) in updated.versions.iter_mut().enumerate() {
            v.seen_at = at;
            if idx == 0 {
                v.text = clean_desc.clone().into();
                v.image = Some(meta.clone());
                v.formats = formats.clone();
            }
        }
        s.engine.store.upsert(updated);
    } else {
        let cid = core::id();
        let sid = core::id();
        let chain = core::Chain {
            id: cid.clone(),
            created_at: at,
            updated_at: at,
            pinned: true,
            use_count: 0,
            last_used_at: 0,
            category: cat,
            app: "剪贴板".into(),
            title: "我的收藏".into(),
            field: "收藏".into(),
            field_key: format!("prompt:{cid}"),
            versions: vec![core::Snapshot {
                id: sid,
                kind: core::KIND_CLIPBOARD,
                created_at: at,
                seen_at: at,
                text: clean_desc.into(),
                app: "剪贴板".into(),
                title: "我的收藏".into(),
                field: "收藏".into(),
                source_start: -1,
                image: Some(meta),
                formats,
                ..Default::default()
            }],
            deletions: vec![],
        };
        s.engine.store.upsert(chain);
    }
}

impl PendingImageWrite {
    fn seal(&mut self, vault: &core::vault::PasswordVault) -> Result<(), String> {
        let PendingImagePayload::Plain(png) = &self.payload else {
            return Ok(());
        };
        let image = vault.seal_locked_image_bytes(png)?;
        let at = self.created_at;
        let (title, field, pinned, category) = match &self.kind {
            PendingImageKind::Clipboard { source_title } => {
                (source_title.as_str(), "剪贴板", false, "")
            }
            PendingImageKind::Favorite { category } => {
                ("我的收藏", "收藏", true, category.as_str())
            }
        };
        let chain = core::Chain {
            id: self.id.clone(),
            created_at: at,
            updated_at: at,
            pinned,
            category: category.into(),
            app: "剪贴板".into(),
            title: title.into(),
            field: field.into(),
            field_key: if pinned {
                format!("prompt:{}", self.id)
            } else {
                "clipboard".into()
            },
            versions: vec![core::Snapshot {
                id: core::id(),
                kind: core::KIND_CLIPBOARD,
                created_at: at,
                seen_at: at,
                text: self.desc.as_str().into(),
                app: "剪贴板".into(),
                title: title.into(),
                field: field.into(),
                source_start: -1,
                image: Some(self.meta.clone()),
                formats: self.formats.clone(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let record = vault.seal_chain(&chain)?;
        self.payload = PendingImagePayload::SealedLocked(SealedImage { image, record });
        use zeroize::Zeroize;
        self.formats = None;
        self.desc.zeroize();
        self.meta.source_path.zeroize();
        if let PendingImageKind::Clipboard { source_title } = &mut self.kind {
            source_title.zeroize();
        }
        Ok(())
    }
}

fn enqueue_pending_image(
    state: &Arc<SharedState>,
    meta: core::ImageMeta,
    png: Vec<u8>,
    desc: String,
    kind: PendingImageKind,
    formats: Option<Arc<core::ClipFormats>>,
    at: i64,
) -> Result<String, String> {
    let mut s = state.lock().unwrap();
    let existing = s
        .pending_images
        .iter()
        .position(|p| p.meta.sha256 == meta.sha256 && p.kind == kind && p.formats == formats);
    let id = existing
        .map(|i| s.pending_images[i].id.clone())
        .unwrap_or_else(core::id);
    let mut item = PendingImageWrite {
        id: id.clone(),
        meta,
        desc,
        kind,
        formats,
        payload: PendingImagePayload::Plain(Zeroizing::new(png)),
        created_at: at,
    };
    if s.locked {
        item.seal(s.vault.as_ref().ok_or("主密码库状态异常")?)?;
    }
    if let Some(pos) = existing {
        s.pending_images[pos] = item;
    } else {
        s.pending_images.push(item);
    }
    Ok(id)
}

fn seal_pending_images_for_lock(
    s: &mut State,
    vault: &core::vault::PasswordVault,
) -> Result<(), String> {
    for item in &mut s.pending_images {
        item.seal(vault)?;
    }
    Ok(())
}

fn flush_pending_images_serialized(state: &Arc<SharedState>) -> Result<usize, String> {
    let mut written = 0usize;
    let mut first_err: Option<String> = None;
    let ids: Vec<String> = {
        let s = state.lock().unwrap();
        s.pending_images.iter().map(|p| p.id.clone()).collect()
    };
    for id in ids {
        enum Work {
            Plain(String, Zeroizing<Vec<u8>>),
            Sealed(String, Vec<u8>),
        }
        let (work, vault, dir) = {
            let mut s = state.lock().unwrap();
            let Some(item) = s.pending_images.iter().find(|p| p.id == id) else {
                continue;
            };
            let work = match &item.payload {
                PendingImagePayload::Plain(bytes) => {
                    Work::Plain(item.meta.sha256.clone(), bytes.clone())
                }
                PendingImagePayload::SealedLocked(ct) => {
                    Work::Sealed(item.meta.sha256.clone(), ct.image.clone())
                }
            };
            (work, s.vault.take(), s.dir.clone())
        };
        let (res, vault) = match work {
            Work::Plain(sha, bytes) => {
                if let Some(v) = vault {
                    let r = v.save_image(&sha, &bytes);
                    (r, Some(v))
                } else {
                    (core::image_store::save_dpapi(&dir, &sha, &bytes), None)
                }
            }
            Work::Sealed(sha, ct) => {
                if let Some(mut v) = vault {
                    let r = v.write_presealed_image(&sha, &ct);
                    if r.is_ok() && !v.is_locked() {
                        let _ = v.unlock_pending_images();
                    }
                    (r, Some(v))
                } else {
                    (Err("免密模式无法落盘锁定态密文图片".into()), None)
                }
            }
        };
        let mut s = state.lock().unwrap();
        if let Some(v) = vault {
            s.vault = Some(v);
        }
        match res {
            Ok(()) => {
                if let Some(pos) = s.pending_images.iter().position(|p| p.id == id) {
                    let mut item = s.pending_images.remove(pos);
                    if let PendingImagePayload::SealedLocked(ct) = &mut item.payload {
                        if s.locked {
                            if let Some(vault) = s.vault.as_mut() {
                                vault.queue_sealed(item.id, std::mem::take(&mut ct.record));
                                written += 1;
                                continue;
                            }
                        }
                        let record = s
                            .vault
                            .as_ref()
                            .ok_or_else(|| "主密码库状态异常".to_string())
                            .and_then(|v| v.open_sealed(&ct.record))
                            .and_then(|mut c| {
                                c.versions
                                    .pop()
                                    .ok_or_else(|| "缺少图片附加记录".to_string())
                            });
                        let record = match record {
                            Ok(r) => r,
                            Err(e) => {
                                s.pending_images.insert(pos, item);
                                first_err.get_or_insert(e);
                                continue;
                            }
                        };
                        item.formats = record.formats;
                        item.desc = record.text.to_string();
                        if let Some(meta) = record.image {
                            item.meta = meta;
                        }
                        if let PendingImageKind::Clipboard { source_title } = &mut item.kind {
                            *source_title = record.title;
                        }
                    }
                    match item.kind {
                        PendingImageKind::Clipboard { source_title } => {
                            let _ = s.engine.record_clipboard_image_formats(
                                item.meta,
                                &item.desc,
                                &source_title,
                                item.created_at,
                                item.formats,
                            );
                        }
                        PendingImageKind::Favorite { category } => {
                            record_favorite_image_in_engine(
                                &mut s,
                                item.meta,
                                &item.desc,
                                &category,
                                item.created_at,
                                item.formats,
                            );
                        }
                    }
                    written += 1;
                }
            }
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
    }
    if let Some(err) = first_err {
        Err(err)
    } else {
        Ok(written)
    }
}

#[derive(Clone, Copy, Debug)]
struct FlushOutcome {
    db_ok: bool,
    images_ok: bool,
    revocations_ok: bool,
    cleanup_ok: bool,
}
impl FlushOutcome {
    fn all_ok(self) -> bool {
        self.db_ok && self.images_ok && self.revocations_ok && self.cleanup_ok
    }
}

fn flush(state: &Arc<SharedState>, _signals: &Signals) -> bool {
    let _storage = state.storage.lock().unwrap();
    flush_serialized(state)
}

// Requires storage. The capture thread can continue updating the engine while a snapshot is saved.
fn flush_serialized(state: &Arc<SharedState>) -> bool {
    flush_serialized_detailed(state).all_ok()
}

fn flush_serialized_detailed(state: &Arc<SharedState>) -> FlushOutcome {
    let start = Instant::now();
    let dir = state.lock().unwrap().dir.clone();
    if dir.join("archive.transition").exists() {
        if let Err(e) = archives::recover_interrupted(&dir) {
            fail(state, format!("恢复备份未完成，已暂停写入：{e}"));
            return FlushOutcome {
                db_ok: false,
                images_ok: false,
                revocations_ok: false,
                cleanup_ok: false,
            };
        }
    }
    let revocation_result = if state.lock().unwrap().revocation_retry_pending {
        process_pending_revocations_serialized(state).map(|_| ())
    } else {
        Ok(())
    };
    let cleanup_result = if dir.join("vault.transition").exists() {
        retry_pending_transition_cleanup(&dir).map(|_| ())
    } else {
        Ok(())
    };
    let img_result = flush_pending_images_serialized(state);
    let mut s = state.lock().unwrap();
    if s.error
        || s.engine.store.flush_retry_pending()
        || !s.pending_images.is_empty()
        || s.revocation_retry_pending
        || cleanup_result.is_err()
        || revocation_result.is_err()
    {
        crate::metrics::record("flush_retry", None, Duration::ZERO, 0, 0);
    }
    let result = if let Some(mut vault) = s.vault.take() {
        let revision = s.engine.store.revision;
        let result = if s.locked {
            let sealed = s
                .engine
                .store
                .chains
                .values()
                .try_for_each(|c| vault.queue_locked(c));
            if sealed.is_ok() && !s.engine.store.chains.is_empty() {
                s.engine.forget_sealed_chains();
            }
            drop(s);
            sealed.and_then(|()| vault.flush_pending())
        } else {
            if !s.engine.store.has_changes() {
                s.vault = Some(vault);
                drop(s);
                return finish_flush_outcome(
                    state,
                    start,
                    img_result,
                    Ok(0),
                    revocation_result,
                    cleanup_result,
                );
            }
            vault.chains = s.engine.store.chains.clone();
            drop(s);
            vault.flush_unlocked()
        };
        let mut s = state.lock().unwrap();
        s.vault = Some(vault);
        if result.is_ok() {
            s.engine.store.acknowledge_snapshot(revision);
        }
        result.map(|()| 0)
    } else {
        let batch = s.engine.store.prepare_flush();
        drop(s);
        match batch {
            Ok(None) => Ok(0),
            Ok(Some(batch)) => {
                let outcome = batch.write();
                state.lock().unwrap().engine.store.finish_flush(outcome)
            }
            Err(error) => Err(error),
        }
    };
    finish_flush_outcome(
        state,
        start,
        img_result,
        result,
        revocation_result,
        cleanup_result,
    )
}

fn finish_flush_outcome(
    state: &Arc<SharedState>,
    start: Instant,
    img_result: Result<usize, String>,
    db_result: Result<u64, String>,
    revocation_result: Result<(), String>,
    cleanup_result: Result<(), String>,
) -> FlushOutcome {
    let (has_pending_images, has_retry_rev, has_transition) = {
        let s = state.lock().unwrap();
        (
            !s.pending_images.is_empty(),
            s.revocation_retry_pending || s.revocation_unpersisted,
            s.dir.join("vault.transition").exists(),
        )
    };
    let outcome = FlushOutcome {
        db_ok: db_result.is_ok(),
        images_ok: img_result.is_ok() && !has_pending_images,
        revocations_ok: revocation_result.is_ok() && !has_retry_rev,
        cleanup_ok: cleanup_result.is_ok() && !has_transition,
    };
    let combined = match (revocation_result, cleanup_result, db_result, img_result) {
        (Err(e), _, _, _) | (_, Err(e), _, _) | (_, _, Err(e), _) | (_, _, _, Err(e)) => Err(e),
        (Ok(()), Ok(()), Ok(bytes), Ok(_)) => {
            if has_retry_rev {
                Err("受保护输入撤回尚未完成".to_owned())
            } else if has_pending_images {
                Err("仍有待写图片未落盘".to_owned())
            } else if has_transition {
                Err("旧切换副本尚未清理完成".to_owned())
            } else {
                Ok(bytes)
            }
        }
    };
    match combined {
        Ok(bytes) => {
            let mut s = state.lock().unwrap();
            if s.error {
                s.error = false;
                s.status = status_text(s.locked, s.enabled, s.demo);
            }
            drop(s);
            crate::metrics::record("flush", None, start.elapsed(), bytes, 0);
        }
        Err(e) => {
            crate::metrics::record("flush_error", None, start.elapsed(), 0, 0);
            fail(state, e);
        }
    }
    outcome
}

fn gc_images_serialized(state: &Arc<SharedState>) {
    let target = {
        let s = state.lock().unwrap();
        if s.locked
            || s.error
            || !s.pending_images.is_empty()
            || s.dir.join("vault.transition").exists()
        {
            None
        } else {
            let mut alive = s.engine.referenced_images();
            for p in &s.pending_images {
                alive.insert(p.meta.sha256.clone());
            }
            if let Some(v) = &s.vault {
                alive.extend(v.unreadable_images.keys().cloned());
            }
            Some((s.dir.clone(), alive))
        }
    };
    if let Some((dir, alive)) = target {
        core::image_store::gc(&dir, &alive);
    }
}

fn write_transition(dir: &Path, tr: &VaultTransition) -> Result<(), String> {
    let bytes = serde_json::to_vec(tr).map_err(|e| e.to_string())?;
    let tmp = dir.join(format!("vault.transition.tmp-{}", core::id()));
    fs::write(&tmp, &bytes).map_err(|e| e.to_string())?;
    if let Err(e) = core::store::replace_file(&tmp, &dir.join("vault.transition")) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let bytes = fs::read(path).map_err(|e| format!("读取 {} 失败：{e}", path.display()))?;
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    Ok(format!("{:x}", hasher.finalize()))
}

fn verify_committed_hashes(dir: &Path, tr: &VaultTransition) -> Result<(), String> {
    for (name, expected) in &tr.committed_hashes {
        let path = dir.join(name);
        let actual = sha256_file(&path)?;
        if &actual != expected {
            return Err(format!("新切换文件 {name} 校验不一致，暂不清理旧副本"));
        }
    }
    Ok(())
}

fn copy_dir_bins(src: &Path, dst: &Path) -> Result<(), String> {
    if !src.exists() {
        return Ok(());
    }
    fs::create_dir_all(dst).map_err(|e| e.to_string())?;
    for entry in fs::read_dir(src).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) == Some("bin") {
            let target = dst.join(entry.file_name());
            fs::copy(&path, &target).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn move_dir_bins_replace(src: &Path, dst: &Path) -> Result<(), String> {
    if !src.exists() {
        return Ok(());
    }
    fs::create_dir_all(dst).map_err(|e| e.to_string())?;
    for entry in fs::read_dir(src).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) == Some("bin") {
            let target = dst.join(entry.file_name());
            core::store::replace_file(&path, &target)?;
        }
    }
    Ok(())
}

fn verify_chains_equal(
    expected: &BTreeMap<String, Arc<core::Chain>>,
    actual: &BTreeMap<String, Arc<core::Chain>>,
) -> Result<(), String> {
    if expected.len() != actual.len() {
        return Err(format!(
            "切换核验条数不一致：期望 {}，实际 {}",
            expected.len(),
            actual.len()
        ));
    }
    for (id, exp) in expected {
        let Some(act) = actual.get(id) else {
            return Err(format!("切换核验缺少记录 {id}"));
        };
        if exp.pinned != act.pinned
            || exp.category != act.category
            || exp.use_count != act.use_count
            || exp.versions.len() != act.versions.len()
        {
            return Err(format!("切换核验记录 {id} 元数据不一致"));
        }
        for (ev, av) in exp.versions.iter().zip(act.versions.iter()) {
            if ev.text != av.text
                || ev.image.as_ref().map(|i| &i.sha256) != av.image.as_ref().map(|i| &i.sha256)
            {
                return Err(format!("切换核验记录 {id} 内容或图片引用不一致"));
            }
        }
    }
    Ok(())
}

fn remove_file_if_exists(path: &Path) -> Result<(), String> {
    if path.exists() {
        fs::remove_file(path).map_err(|e| format!("无法删除 {}：{e}", path.display()))?;
    }
    Ok(())
}

fn validate_committed_enable(dir: &Path) -> Result<(), String> {
    if !dir.join("vault.key").is_file() || !dir.join("vault.dat").is_file() {
        return Err("主密码库缺少 vault.key 或 vault.dat".into());
    }
    if dir.join("records.dat").exists() {
        return Err("主密码库与免密日志 records.dat 并存".into());
    }
    core::vault::validate_db_structure(&dir.join("vault.dat"))?;
    core::vault::PasswordVault::open_locked(dir, 0)?;
    Ok(())
}

fn validate_committed_disable(dir: &Path) -> Result<(), String> {
    if !dir.join("records.dat").is_file() {
        return Err("免密日志 records.dat 缺失".into());
    }
    for name in ["vault.key", "vault.dat", "vault.dropbox"] {
        if dir.join(name).exists() {
            return Err(format!("免密模式下仍残留加密库文件 {name}"));
        }
    }
    let encrypted = core::image_store::scan_vault_encrypted_images(dir)?;
    if !encrypted.is_empty() {
        return Err(format!(
            "免密目录下存在未转换的主密码加密图片（{} 张），已保留原件并跳过清理",
            encrypted.len()
        ));
    }
    let before = fs::read_dir(dir)
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("records.dat.corrupt-")
        })
        .count();
    Store::open(dir.join("records.dat"))?;
    let after = fs::read_dir(dir)
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("records.dat.corrupt-")
        })
        .count();
    if after > before {
        return Err("免密日志完整性核验发现损坏，暂不清理旧主密码库".into());
    }
    Ok(())
}

fn cleanup_transition(dir: &Path, tr: &VaultTransition) -> Result<(), String> {
    verify_committed_hashes(dir, tr)?;
    match tr.op.as_str() {
        "enable" => validate_committed_enable(dir)
            .map_err(|e| format!("新主密码库核验未通过，暂不清理旧副本：{e}"))?,
        "disable" => validate_committed_disable(dir)
            .map_err(|e| format!("新免密日志核验未通过，暂不清理旧副本：{e}"))?,
        other => return Err(format!("未知的主密码切换操作 {other}")),
    }
    let staging = dir.join(&tr.staging);
    if staging.exists() {
        fs::remove_dir_all(&staging)
            .map_err(|e| format!("旧切换副本 {} 暂被占用或无法清理：{e}", tr.staging))?;
    }
    if staging.exists() {
        return Err(format!("旧切换副本 {} 清理后仍残留", tr.staging));
    }
    core::store::clean_sidecars_checked(dir)?;
    remove_file_if_exists(&dir.join("vault.transition"))?;
    Ok(())
}

fn retry_pending_transition_cleanup(dir: &Path) -> Result<bool, String> {
    let tr_path = dir.join("vault.transition");
    if !tr_path.exists() {
        return Ok(false);
    }
    let raw = fs::read(&tr_path).map_err(|e| format!("读取主密码切换标记失败：{e}"))?;
    let tr: VaultTransition =
        serde_json::from_slice(&raw).map_err(|e| format!("主密码切换标记损坏：{e}"))?;
    if tr.stage != "cleanup" {
        return Err("存在未完成的主密码切换，暂不能执行清理".into());
    }
    cleanup_transition(dir, &tr)?;
    Ok(true)
}

fn rollback_enable(dir: &Path, staging: &Path, tr: &VaultTransition) -> Result<(), String> {
    remove_file_if_exists(&dir.join("vault.key"))?;
    remove_file_if_exists(&dir.join("vault.dat"))?;
    remove_file_if_exists(&dir.join("vault.dropbox"))?;
    let old_imgs = staging.join("old-images");
    if old_imgs.exists() {
        copy_dir_bins(&old_imgs, &core::image_store::images_dir(dir))?;
    }
    let old_rec = staging.join("old-records.dat");
    if old_rec.exists() {
        let dst = dir.join("records.dat");
        if !dst.exists() {
            fs::rename(&old_rec, &dst)
                .map_err(|e| format!("回滚免密日志 records.dat 失败，已保留备份与标记：{e}"))?;
        }
    } else if tr.expect_old_records && !dir.join("records.dat").exists() {
        return Err("回滚开启主密码失败：缺少旧免密日志备份，已保留切换标记".into());
    }
    let old_sidecars = staging.join("old-sidecars");
    if old_sidecars.exists() {
        for entry in fs::read_dir(&old_sidecars).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let dst = dir.join(entry.file_name());
            if !dst.exists() {
                fs::rename(entry.path(), &dst)
                    .map_err(|e| format!("回滚旁文件 {} 失败：{e}", dst.display()))?;
            }
        }
    }
    if staging.exists() {
        fs::remove_dir_all(staging).map_err(|e| {
            format!(
                "清理回滚暂存目录 {} 失败，已保留标记：{e}",
                staging.display()
            )
        })?;
    }
    remove_file_if_exists(&dir.join("vault.transition"))?;
    Ok(())
}

fn rollback_disable(dir: &Path, staging: &Path, tr: &VaultTransition) -> Result<(), String> {
    let old_vault = staging.join("old-vault");
    let stale_rec = old_vault.join("stale-records.dat");
    if tr.stage == "commit" || stale_rec.exists() {
        remove_file_if_exists(&dir.join("records.dat"))?;
    }
    let old_imgs = staging.join("old-images");
    if old_imgs.exists() {
        copy_dir_bins(&old_imgs, &core::image_store::images_dir(dir))?;
    }
    let orphan_imgs = staging.join("orphan-images");
    if orphan_imgs.exists() {
        let img_dst = core::image_store::images_dir(dir);
        fs::create_dir_all(&img_dst).map_err(|e| e.to_string())?;
        for entry in fs::read_dir(&orphan_imgs).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let dst = img_dst.join(entry.file_name());
            if !dst.exists() {
                fs::rename(entry.path(), &dst)
                    .map_err(|e| format!("回滚加密图片 {} 失败：{e}", dst.display()))?;
            }
        }
    }
    for name in ["vault.dat", "vault.dropbox", "vault.key"] {
        let src = old_vault.join(name);
        let dst = dir.join(name);
        if src.exists() && !dst.exists() {
            fs::rename(&src, &dst)
                .map_err(|e| format!("回滚 {name} 失败，已保留备份与标记：{e}"))?;
        }
    }
    if tr.expect_old_vault_key && !dir.join("vault.key").is_file() {
        return Err("回滚关闭主密码失败：缺少旧密钥 vault.key，已保留切换标记".into());
    }
    if tr.expect_old_vault_dat && !dir.join("vault.dat").is_file() {
        return Err("回滚关闭主密码失败：缺少旧加密库 vault.dat，已保留切换标记".into());
    }
    if stale_rec.exists() && !dir.join("records.dat").exists() {
        fs::rename(&stale_rec, dir.join("records.dat"))
            .map_err(|e| format!("回滚旧日志记录失败：{e}"))?;
    }
    if staging.exists() {
        fs::remove_dir_all(staging).map_err(|e| {
            format!(
                "清理回滚暂存目录 {} 失败，已保留标记：{e}",
                staging.display()
            )
        })?;
    }
    remove_file_if_exists(&dir.join("vault.transition"))?;
    Ok(())
}

fn find_unmarked_staging_dirs(dir: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).map_err(|e| format!("无法扫描数据目录：{e}"))? {
        let entry = entry.map_err(|e| format!("无法遍历数据目录：{e}"))?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if name.starts_with(".vault-setup-") || name.starts_with(".vault-disable-") {
            found.push((name, path));
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(found)
}

pub(crate) fn recover_or_validate_storage(dir: &Path) -> Result<(), String> {
    let tr_path = dir.join("vault.transition");
    if tr_path.exists() {
        let raw =
            fs::read(&tr_path).map_err(|e| format!("读取主密码切换状态失败，已保留原件：{e}"))?;
        let tr: VaultTransition = serde_json::from_slice(&raw)
            .map_err(|e| format!("主密码切换状态文件损坏，已保留原件：{e}"))?;
        let staging = dir.join(&tr.staging);
        match tr.op.as_str() {
            "enable" => {
                let committed = validate_committed_enable(dir).is_ok();
                if tr.stage == "cleanup" || committed {
                    cleanup_transition(dir, &tr)?;
                } else {
                    rollback_enable(dir, &staging, &tr)?;
                }
            }
            "disable" => {
                let committed = validate_committed_disable(dir).is_ok();
                if tr.stage == "cleanup" || committed {
                    cleanup_transition(dir, &tr)?;
                } else {
                    rollback_disable(dir, &staging, &tr)?;
                }
            }
            other => {
                return Err(format!(
                    "未知的主密码切换操作 {other}，已保留原件并停止打开"
                ));
            }
        }
    } else {
        // Compatibility recovery for unmarked legacy `.vault-setup-*` / `.vault-disable-*` staging dirs.
        let staged = find_unmarked_staging_dirs(dir)?;
        if staged.len() > 1 {
            let names: Vec<&str> = staged.iter().map(|(n, _)| n.as_str()).collect();
            return Err(format!(
                "检测到多份未完成主密码切换暂存目录（{}），已保留全部原件并停止打开，请核对目录：{}",
                names.join(", "),
                dir.display()
            ));
        }
        if let Some((name, staging)) = staged.into_iter().next() {
            let has_key = dir.join("vault.key").exists();
            let has_db = dir.join("vault.dat").exists();
            let has_plain = dir.join("records.dat").exists();
            if name.starts_with(".vault-setup-") {
                let old_rec = staging.join("old-records.dat");
                let empty_staging = fs::read_dir(&staging)
                    .map(|mut entries| entries.next().is_none())
                    .unwrap_or(false);
                if empty_staging {
                    fs::remove_dir_all(&staging).map_err(|e| e.to_string())?;
                } else if !has_plain
                    && !has_key
                    && old_rec.is_file()
                    && Store::open(&old_rec).is_ok()
                {
                    let tr = VaultTransition {
                        op: "enable".into(),
                        stage: "prepare".into(),
                        staging: name,
                        expect_old_records: true,
                        ..Default::default()
                    };
                    rollback_enable(dir, &staging, &tr)?;
                } else {
                    return Err(format!(
                        "发现未标记的开启主密码暂存目录 {}，无法确认唯一有效原库，已保留全部原件并停止打开",
                        staging.display()
                    ));
                }
            } else if name.starts_with(".vault-disable-") {
                let old_vault = staging.join("old-vault");
                let empty_staging = fs::read_dir(&staging)
                    .map(|mut entries| entries.next().is_none())
                    .unwrap_or(false);
                if empty_staging {
                    fs::remove_dir_all(&staging).map_err(|e| e.to_string())?;
                } else if !has_plain
                    && !has_key
                    && !has_db
                    && old_vault.join("vault.key").is_file()
                    && old_vault.join("vault.dat").is_file()
                    && core::vault::PasswordVault::open_locked(&old_vault, 0).is_ok()
                {
                    let tr = VaultTransition {
                        op: "disable".into(),
                        stage: "prepare".into(),
                        staging: name,
                        expect_old_vault_key: true,
                        expect_old_vault_dat: true,
                        ..Default::default()
                    };
                    rollback_disable(dir, &staging, &tr)?;
                } else {
                    return Err(format!(
                        "发现未标记的关闭主密码暂存目录 {}，无法确认唯一有效原库，已保留全部原件并停止打开",
                        staging.display()
                    ));
                }
            }
        }
    }
    let has_key = dir.join("vault.key").exists();
    let has_db = dir.join("vault.dat").exists();
    let has_drop = dir.join("vault.dropbox").exists();
    let has_plain = dir.join("records.dat").exists();
    if has_key && has_plain {
        return Err("检测到主密码库与免密日志并存，已保留全部原件并停止打开".into());
    }
    if has_key && !has_db {
        return Err("检测到主密码密钥但缺少加密主库 vault.dat，已保留全部原件并停止打开".into());
    }
    if !has_key && (has_db || has_drop) {
        return Err(
            "检测到残留加密库文件但缺少主密码密钥 vault.key，已保留全部原件并停止打开".into(),
        );
    }
    if !has_key {
        let has_images = core::image_store::images_dir(dir)
            .try_exists()
            .map_err(|e| format!("无法检查图片目录：{e}"))?
            && fs::read_dir(core::image_store::images_dir(dir))
                .map_err(|e| format!("无法检查图片目录：{e}"))?
                .filter_map(Result::ok)
                .any(|entry| {
                    entry
                        .path()
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("bin"))
                });
        if !has_plain && has_images {
            return Err(
                "记录日志 records.dat 缺失，但图片目录仍有原件，已保留原件并停止打开".into(),
            );
        }
        let encrypted = core::image_store::scan_vault_encrypted_images(dir)?;
        if !encrypted.is_empty() {
            return Err("免密目录下存在未转换的主密码加密图片，已保留原件并跳过清理".into());
        }
    }
    Ok(())
}

fn enable_vault_atomic(
    dir: &Path,
    new_password: &str,
    chains_map: &BTreeMap<String, Arc<core::Chain>>,
    referenced: &HashSet<String>,
    auto_ms: u64,
    now_ms: u64,
) -> Result<(core::vault::PasswordVault, Option<String>), String> {
    if new_password.is_empty() {
        return Err("主密码不能为空".into());
    }
    if dir.join("vault.transition").exists() {
        retry_pending_transition_cleanup(dir)
            .map_err(|e| format!("上一次主密码切换清理尚未完成，禁止覆盖恢复依据：{e}"))?;
    }
    let staging_name = format!(".vault-setup-{}", core::id());
    let staging = dir.join(&staging_name);
    fs::create_dir_all(&staging).map_err(|e| e.to_string())?;
    let prep = (|| -> Result<core::vault::PasswordVault, String> {
        let chains_vec: Vec<core::Chain> = chains_map.values().map(|c| (**c).clone()).collect();
        let mut vault = core::vault::PasswordVault::create(
            &staging,
            new_password,
            chains_vec,
            Default::default(),
            auto_ms,
            now_ms,
        )?;
        let dek = *vault
            .dek()
            .ok_or_else(|| "新建主密码库缺少密钥".to_owned())?;
        let converted =
            core::image_store::rekey_dpapi_to_dek_into(dir, &staging, &dek, Some(referenced))?;
        if converted.len() != referenced.len() {
            return Err(format!(
                "开启主密码图片数量核验不一致：期望 {}，已转换 {}",
                referenced.len(),
                converted.len()
            ));
        }
        let mut verify = core::vault::PasswordVault::open_locked(&staging, auto_ms)?;
        verify.unlock(new_password, now_ms)?;
        verify_chains_equal(chains_map, &verify.chains)?;
        for sha in &converted {
            let orig = core::image_store::load(dir, sha, None)?;
            let next = verify.load_image(sha)?;
            if orig != next {
                return Err(format!("图片 {sha} 重开核验不一致"));
            }
        }
        copy_dir_bins(
            &core::image_store::images_dir(dir),
            &staging.join("old-images"),
        )?;
        vault.set_dir(dir.to_owned());
        Ok(vault)
    })();
    let vault = match prep {
        Ok(v) => v,
        Err(e) => {
            let _ = fs::remove_dir_all(&staging);
            return Err(e);
        }
    };

    let mut sidecar_names = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if name.starts_with("records.dat.corrupt-") || name.starts_with("records.tmp-") {
                    sidecar_names.push(name.to_owned());
                }
            }
        }
    }
    let mut tr = VaultTransition {
        op: "enable".into(),
        stage: "prepare".into(),
        staging: staging_name,
        expect_old_records: dir.join("records.dat").exists(),
        expect_old_images: core::image_store::images_dir(dir).exists(),
        old_sidecars: sidecar_names.clone(),
        ..Default::default()
    };
    // Persist recovery marker BEFORE moving ANY original file.
    if let Err(e) = write_transition(dir, &tr) {
        let _ = fs::remove_dir_all(&staging);
        return Err(format!("无法写入切换恢复标记，原库未改动：{e}"));
    }

    // Move old plain log and sidecars into staging BEFORE exposing any vault startup marker.
    let old_log = dir.join("records.dat");
    if old_log.exists() {
        if let Err(e) = fs::rename(&old_log, staging.join("old-records.dat")) {
            let rb = rollback_enable(dir, &staging, &tr);
            let suffix = rb
                .err()
                .map(|r| format!("（回滚提示：{r}）"))
                .unwrap_or_default();
            return Err(format!(
                "旧日志正被占用或无法移除，开启主密码已取消：{e}{suffix}"
            ));
        }
    }
    let old_sidecars = staging.join("old-sidecars");
    for name in &sidecar_names {
        let src = dir.join(name);
        if src.exists() {
            let _ = fs::create_dir_all(&old_sidecars);
            if let Err(e) = fs::rename(&src, old_sidecars.join(name)) {
                let rb = rollback_enable(dir, &staging, &tr);
                let suffix = rb
                    .err()
                    .map(|r| format!("（回滚提示：{r}）"))
                    .unwrap_or_default();
                return Err(format!(
                    "旧日志副本 {name} 无法移除，开启主密码已取消：{e}{suffix}"
                ));
            }
        }
    }

    let staged_hashes = ["vault.dat", "vault.key"]
        .into_iter()
        .map(|name| sha256_file(&staging.join(name)).map(|hash| (name.to_owned(), hash)))
        .collect::<Result<BTreeMap<_, _>, _>>();
    match staged_hashes {
        Ok(hashes) => tr.committed_hashes = hashes,
        Err(e) => {
            let rb = rollback_enable(dir, &staging, &tr);
            let suffix = rb
                .err()
                .map(|r| format!("（回滚提示：{r}）"))
                .unwrap_or_default();
            return Err(format!("无法核验待提交主密码库：{e}{suffix}"));
        }
    }
    tr.stage = "commit".into();
    if let Err(e) = write_transition(dir, &tr) {
        let rb = rollback_enable(dir, &staging, &tr);
        let suffix = rb
            .err()
            .map(|r| format!("（回滚提示：{r}）"))
            .unwrap_or_default();
        return Err(format!("写入提交标记失败：{e}{suffix}"));
    }

    let commit_res = (|| -> Result<(), String> {
        core::store::replace_file(&staging.join("vault.dat"), &dir.join("vault.dat"))?;
        move_dir_bins_replace(
            &core::image_store::images_dir(&staging),
            &core::image_store::images_dir(dir),
        )?;
        core::store::replace_file(&staging.join("vault.key"), &dir.join("vault.key"))?;
        validate_committed_enable(dir)?;
        Ok(())
    })();
    if let Err(e) = commit_res {
        let rb = rollback_enable(dir, &staging, &tr);
        return match rb {
            Ok(()) => Err(format!("提交主密码库失败，已恢复免密库：{e}")),
            Err(r) => Err(format!(
                "提交主密码库失败且回滚受阻（已保留备份与标记）：{e}；{r}"
            )),
        };
    }

    tr.stage = "cleanup".into();
    let cleanup_warn = match write_transition(dir, &tr) {
        Ok(()) => cleanup_transition(dir, &tr).err(),
        Err(e) => Some(format!("主密码库已提交，但写入清理标记失败：{e}")),
    };
    Ok((vault, cleanup_warn))
}

fn disable_vault_atomic(
    dir: &Path,
    vault: &core::vault::PasswordVault,
) -> Result<(Store, Option<String>), String> {
    if dir.join("vault.transition").exists() {
        retry_pending_transition_cleanup(dir)
            .map_err(|e| format!("上一次主密码切换清理尚未完成，禁止覆盖恢复依据：{e}"))?;
    }
    let dek = *vault.dek().ok_or_else(|| "主密码库未解锁".to_owned())?;
    let sk = vault.secret_key_bytes();
    let mut restored = Engine::new(Store::in_memory(vault.chains.clone()));
    restored.purge_archived_typos();
    let expected_chains = restored.store.chains.clone();
    let referenced = restored.referenced_images();

    // Check unreferenced encrypted images BEFORE starting so locked/unreadable images abort cleanly.
    let mut keep_shas = referenced.clone();
    keep_shas.extend(vault.unreadable_images.keys().cloned());
    let orphan_encrypted =
        core::image_store::collect_orphan_vault_encrypted_images(dir, &keep_shas)?;
    if !vault.unreadable_images.is_empty() {
        return Err(format!(
            "存在 {} 张暂时不可读的加密图片，已中止关闭主密码并保留原库与密钥",
            vault.unreadable_images.len()
        ));
    }

    let staging_name = format!(".vault-disable-{}", core::id());
    let staging = dir.join(&staging_name);
    fs::create_dir_all(&staging).map_err(|e| e.to_string())?;
    let prep = (|| -> Result<(), String> {
        let mut store = Store::open(staging.join("records.dat"))?;
        for c in expected_chains.values() {
            store.upsert((**c).clone());
        }
        store.mark_rewrite();
        store.flush()?;
        drop(store);
        let verify_store = Store::open(staging.join("records.dat"))?;
        verify_chains_equal(&expected_chains, &verify_store.chains)?;
        let converted = core::image_store::rekey_dek_to_dpapi_into(
            dir,
            &staging,
            &dek,
            sk.as_deref(),
            Some(&referenced),
        )?;
        if converted.len() != referenced.len() {
            return Err(format!(
                "关闭主密码图片数量核验不一致：期望 {}，已转换 {}",
                referenced.len(),
                converted.len()
            ));
        }
        for sha in &converted {
            let orig = vault.load_image(sha)?;
            let next = core::image_store::load(&staging, sha, None)?;
            if orig != next {
                return Err(format!("图片 {sha} 关闭主密码核验不一致"));
            }
        }
        copy_dir_bins(
            &core::image_store::images_dir(dir),
            &staging.join("old-images"),
        )?;
        Ok(())
    })();
    if let Err(e) = prep {
        let _ = fs::remove_dir_all(&staging);
        return Err(e);
    }

    let mut tr = VaultTransition {
        op: "disable".into(),
        stage: "prepare".into(),
        staging: staging_name,
        expect_old_vault_key: dir.join("vault.key").exists(),
        expect_old_vault_dat: dir.join("vault.dat").exists(),
        expect_old_vault_dropbox: dir.join("vault.dropbox").exists(),
        expect_old_images: core::image_store::images_dir(dir).exists(),
        orphan_images: orphan_encrypted.clone(),
        ..Default::default()
    };
    // Persist recovery marker BEFORE moving ANY original file.
    if let Err(e) = write_transition(dir, &tr) {
        let _ = fs::remove_dir_all(&staging);
        return Err(format!("无法写入切换恢复标记，原主密码库未改动：{e}"));
    }

    // Move confirmed-unreferenced encrypted images out of `images/` first; if any is held/busy, abort before touching vault.key!
    if !orphan_encrypted.is_empty() {
        let orphan_dir = staging.join("orphan-images");
        if let Err(e) = fs::create_dir_all(&orphan_dir) {
            let _ = rollback_disable(dir, &staging, &tr);
            return Err(e.to_string());
        }
        for sha in &orphan_encrypted {
            let src = core::image_store::image_path(dir, sha)?;
            if src.exists() {
                let dst = orphan_dir.join(format!("{sha}.bin"));
                if let Err(e) = fs::rename(&src, &dst) {
                    let rb = rollback_disable(dir, &staging, &tr);
                    let suffix = rb
                        .err()
                        .map(|r| format!("（回滚提示：{r}）"))
                        .unwrap_or_default();
                    return Err(format!(
                        "无引用的旧加密图片 {sha} 正被占用或无法清理，关闭主密码已取消，原库与密钥已保留：{e}{suffix}"
                    ));
                }
            }
        }
    }

    // Move vault startup marker FIRST, then db and dropbox, rolling back immediately if any is locked.
    let old_vault = staging.join("old-vault");
    if let Err(e) = fs::create_dir_all(&old_vault) {
        let _ = rollback_disable(dir, &staging, &tr);
        return Err(e.to_string());
    }
    for (src_name, dst_name) in [
        ("vault.key", "vault.key"),
        ("vault.dat", "vault.dat"),
        ("vault.dropbox", "vault.dropbox"),
        ("records.dat", "stale-records.dat"),
    ] {
        let src = dir.join(src_name);
        if src.exists() {
            let dst = old_vault.join(dst_name);
            if let Err(e) = fs::rename(&src, &dst) {
                let rb = rollback_disable(dir, &staging, &tr);
                let suffix = rb
                    .err()
                    .map(|r| format!("（回滚提示：{r}）"))
                    .unwrap_or_default();
                return Err(format!(
                    "无法移除 {src_name}，关闭主密码已取消：{e}{suffix}"
                ));
            }
        }
    }

    let staged_hashes = sha256_file(&staging.join("records.dat"))
        .map(|hash| BTreeMap::from([(String::from("records.dat"), hash)]));
    match staged_hashes {
        Ok(hashes) => tr.committed_hashes = hashes,
        Err(e) => {
            let rb = rollback_disable(dir, &staging, &tr);
            let suffix = rb
                .err()
                .map(|r| format!("（回滚提示：{r}）"))
                .unwrap_or_default();
            return Err(format!("无法核验待提交免密日志：{e}{suffix}"));
        }
    }
    tr.stage = "commit".into();
    if let Err(e) = write_transition(dir, &tr) {
        let rb = rollback_disable(dir, &staging, &tr);
        let suffix = rb
            .err()
            .map(|r| format!("（回滚提示：{r}）"))
            .unwrap_or_default();
        return Err(format!("写入提交标记失败：{e}{suffix}"));
    }

    let commit_res = (|| -> Result<(), String> {
        move_dir_bins_replace(
            &core::image_store::images_dir(&staging),
            &core::image_store::images_dir(dir),
        )?;
        core::store::replace_file(&staging.join("records.dat"), &dir.join("records.dat"))?;
        validate_committed_disable(dir)?;
        Ok(())
    })();
    if let Err(e) = commit_res {
        let rb = rollback_disable(dir, &staging, &tr);
        return match rb {
            Ok(()) => Err(format!("提交免密日志失败，已恢复主密码库：{e}")),
            Err(r) => Err(format!(
                "提交免密日志失败且回滚受阻（已保留备份与标记）：{e}；{r}"
            )),
        };
    }

    tr.stage = "cleanup".into();
    let cleanup_warn = match write_transition(dir, &tr) {
        Ok(()) => cleanup_transition(dir, &tr).err(),
        Err(e) => Some(format!("免密日志已提交，但写入清理标记失败：{e}")),
    };
    let store = Store::open(dir.join("records.dat"))?;
    Ok((store, cleanup_warn))
}

fn format_clipboard_image_desc(width: u32, height: u32, format: &str, source_path: &str) -> String {
    if !source_path.is_empty() {
        let name = std::path::Path::new(source_path)
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .unwrap_or("图片");
        format!("[图片 {width}×{height} · {name}]")
    } else {
        let fmt = if format.is_empty() { "PNG" } else { format };
        format!("[图片 {width}×{height} · {fmt}]")
    }
}

fn clear(state: &Arc<SharedState>, signals: &Signals, keep_favorites: bool) {
    let _storage = state.storage.lock().unwrap();
    let mut s = state.lock().unwrap();
    if s.locked {
        signals.emit(UiEvent::Notice("请先解锁再清空记录".into()));
        return;
    }
    let dir = s.dir.clone();
    let plain_store = !s.vault_configured;
    if keep_favorites {
        s.pending_images
            .retain(|p| matches!(p.kind, PendingImageKind::Favorite { .. }));
    } else {
        s.pending_images.clear();
    }
    s.engine.clear_pending_filtered(keep_favorites);
    drop(s);
    if flush_serialized(state) {
        if plain_store {
            core::store::clean_sidecars(&dir);
        }
        gc_images_serialized(state);
    }
    crate::platform::clipboard_image::cleanup_managed_temp_images();
}
fn exec_data_command(
    state: &Arc<SharedState>,
    signals: &Signals,
    command: Command,
    demo: bool,
) -> bool {
    let normal_status = |enabled: bool| -> String {
        if demo {
            "演示模式"
        } else if enabled {
            "正在记录"
        } else {
            "已暂停"
        }
        .into()
    };
    // The clipboard worker must not write to an engine being replaced by a vault transition.
    let transition = matches!(
        command,
        Command::LockVault
            | Command::UnlockVault(_)
            | Command::SetupVault { .. }
            | Command::DisableVault(_)
    );
    let _storage = transition.then(|| state.storage.lock().unwrap());
    if transition && !matches!(command, Command::LockVault) {
        let out = flush_serialized_detailed(state);
        let blocked = if matches!(command, Command::UnlockVault(_)) {
            // Only pending image writes failing must NOT block unlocking healthy saved text.
            !out.db_ok
        } else {
            // Password switch (SetupVault / DisableVault) still requires pending images & cleanup handled first.
            !out.all_ok()
        };
        if blocked {
            let s = state.lock().unwrap();
            let err_msg = if !out.db_ok {
                "仍有记录未保存，恢复写入后再试"
            } else if !out.revocations_ok {
                "仍有受保护撤回未完成，恢复写入后再试"
            } else if !out.cleanup_ok {
                "上一次主密码切换的旧副本尚未清理完成，恢复写入后再试"
            } else {
                "仍有待写图片未落盘，恢复写入后再切换主密码"
            };
            signals.emit(UiEvent::VaultFeedback {
                configured: s.vault_configured,
                locked: s.locked,
                done: false,
                error: err_msg.into(),
            });
            return false;
        }
    }
    match command {
        Command::Library(request) => {
            let result = request.change.apply(state);
            let changed = result.is_ok();
            if changed {
                sync_restored_settings(state, signals);
            }
            let _ = request.done.send(result);
            changed
        }
        Command::EditTicket {
            id,
            label,
            text,
            category,
        } => {
            let result = tickets::edit(
                &mut state.lock().unwrap(),
                id.as_deref(),
                label,
                text,
                category,
            );
            match result {
                Ok(()) => {
                    flush(state, signals);
                    true
                }
                Err(e) => {
                    signals.emit(UiEvent::Notice(e));
                    false
                }
            }
        }
        Command::Sticky { ids, on } => {
            let changed = tickets::set_sticky(&mut state.lock().unwrap(), &ids, on);
            if changed {
                flush(state, signals);
            }
            changed
        }
        Command::Clear { keep_favorites } => {
            clear(state, signals, keep_favorites);
            !state.lock().unwrap().locked
        }
        Command::SaveFavorite {
            formats,
            text,
            app,
            category,
        } => {
            let (saved, locked) = {
                let mut s = state.lock().unwrap();
                (
                    s.engine
                        .save_prompt_formats_in_category(
                            &text,
                            &app,
                            &category,
                            core::now(),
                            formats,
                        )
                        .is_some(),
                    s.locked,
                )
            };
            if !saved {
                signals.emit(UiEvent::Notice("剪贴板中没有可收藏的文字".into()));
                return false;
            }
            let persisted = flush(state, signals);
            if locked && persisted {
                signals.emit(UiEvent::Notice("已加密投递至收藏（解锁后可见）".into()));
            }
            !locked
        }
        Command::SaveFavoriteImage {
            formats,
            meta,
            png,
            desc,
            category,
        } => {
            if meta.sha256.trim().is_empty() || png.is_empty() {
                signals.emit(UiEvent::Notice("剪贴板中没有可收藏的图片".into()));
                return false;
            }
            let _storage = state.storage.lock().unwrap();
            let at = core::now();
            let locked = state.lock().unwrap().locked;
            if let Err(err) = enqueue_pending_image(
                state,
                meta,
                png,
                desc,
                PendingImageKind::Favorite { category },
                formats,
                at,
            ) {
                fail(state, err);
                return false;
            }
            let persisted = flush_serialized(state);
            if locked && persisted {
                signals.emit(UiEvent::Notice("已加密投递至收藏（解锁后可见）".into()));
            }
            !locked && persisted
        }
        Command::ToggleFavorite { chain_ids, pinned } => {
            let changed = {
                let mut s = state.lock().unwrap();
                let mut any = false;
                if !s.locked {
                    let at = core::now();
                    for chain_id in chain_ids {
                        any |= s.engine.set_pinned(&chain_id, pinned, at);
                    }
                }
                any
            };
            if changed {
                flush(state, signals);
            }
            changed
        }
        Command::SetFavoriteCategory {
            chain_ids,
            category,
        } => {
            let changed = {
                let mut s = state.lock().unwrap();
                if s.locked {
                    false
                } else {
                    let at = core::now();
                    let mut any = false;
                    for cid in chain_ids {
                        any |= s.engine.set_favorite_category(&cid, &category, at);
                    }
                    any
                }
            };
            if changed {
                flush(state, signals);
            }
            changed
        }
        Command::RenameFavoriteCategory { old_name, new_name } => {
            let changed = {
                let mut s = state.lock().unwrap();
                if s.locked {
                    false
                } else {
                    let changed = s.engine.rename_favorite_category(&old_name, &new_name) > 0;
                    let mut pending_changed = false;
                    for pending in &mut s.pending_images {
                        if let PendingImageKind::Favorite { category } = &mut pending.kind {
                            if let Some(path) =
                                crate::settings::remap_category(category, &old_name, &new_name)
                            {
                                *category = path;
                                pending_changed = true;
                            }
                        }
                    }
                    changed || pending_changed
                }
            };
            if changed {
                flush(state, signals);
            }
            changed
        }
        Command::DeleteFavoriteCategory { name } => {
            let changed = {
                let mut s = state.lock().unwrap();
                if s.locked {
                    false
                } else {
                    let mut changed = s.engine.clear_favorite_category(&name) > 0;
                    for pending in &mut s.pending_images {
                        if let PendingImageKind::Favorite { category } = &mut pending.kind {
                            if crate::settings::in_category(category, &name) {
                                category.clear();
                                changed = true;
                            }
                        }
                    }
                    changed
                }
            };
            if changed {
                flush(state, signals);
            }
            changed
        }
        Command::RecordUse { chain_id } => {
            let changed = {
                let mut s = state.lock().unwrap();
                !s.locked && s.engine.record_use(&chain_id)
            };
            if changed {
                flush(state, signals);
            }
            changed
        }
        Command::UseItem {
            chain_id,
            bump_order,
        } => {
            let changed = {
                let mut s = state.lock().unwrap();
                !s.locked && s.engine.mark_item_used(&chain_id, bump_order, core::now())
            };
            if changed {
                flush(state, signals);
            }
            changed
        }
        Command::MoveToTop {
            chain_id,
            in_favorites,
        } => {
            let changed = {
                let mut s = state.lock().unwrap();
                !s.locked && s.engine.bump_to_top(&chain_id, in_favorites, core::now())
            };
            if changed {
                flush(state, signals);
            }
            changed
        }
        Command::DeleteChains { chain_ids } => {
            let _storage = state.storage.lock().unwrap();
            let changed = {
                let mut s = state.lock().unwrap();
                if s.locked {
                    false
                } else {
                    let mut any = false;
                    for cid in &chain_ids {
                        if s.engine.store.chains.contains_key(cid) {
                            s.engine.store.delete(cid);
                            any = true;
                        }
                    }
                    let before_pending = s.pending_images.len();
                    s.pending_images.retain(|p| !chain_ids.contains(&p.id));
                    if s.pending_images.len() != before_pending {
                        any = true;
                    }
                    if any {
                        let store = std::mem::replace(
                            &mut s.engine.store,
                            Store::in_memory(Default::default()),
                        );
                        s.engine = Engine::new(store);
                    }
                    any
                }
            };
            if changed && flush_serialized(state) {
                gc_images_serialized(state);
            }
            changed
        }
        Command::LockVault => {
            signals.lock_requested.store(false, Relaxed);
            let mut s = state.lock().unwrap();
            let Some(mut vault) = s.vault.take() else {
                return false;
            };
            if s.locked {
                s.vault = Some(vault);
                return false;
            }
            let seal_pending_res = seal_pending_images_for_lock(&mut s, &vault);
            vault.chains = s.engine.store.chains.clone();
            drop(s);
            let result = seal_pending_res.and_then(|()| vault.lock());
            let locked = vault.is_locked();
            let mut s = state.lock().unwrap();
            s.vault = Some(vault);
            if locked {
                s.replace_engine(Engine::new(Store::in_memory(Default::default())));
                s.locked = true;
                s.history = Arc::new(History::new(Vec::new().into(), core::now()));
                s.history_revision = s.engine.store.revision;
                s.status = status_text(true, s.enabled, s.demo);
                signals.vault_locked.store(true, Relaxed);
                crate::platform::clipboard_image::cleanup_managed_temp_images();
            }
            let has_pending_images = !s.pending_images.is_empty();
            if !has_pending_images {
                s.error = false;
            }
            drop(s);
            let error = match result {
                Ok(()) if !has_pending_images => String::new(),
                Ok(()) => {
                    fail(state, "仍有锁定态加密图片等待写盘".into());
                    "已锁定，加密图片尚未保存，退出将丢失未保存图片".into()
                }
                Err(e) => {
                    fail(state, e);
                    if locked {
                        "已锁定，密文尚未保存，退出将丢失未保存内容"
                    } else {
                        "锁定失败，请检查存储后重试"
                    }
                    .into()
                }
            };
            signals.emit(UiEvent::VaultFeedback {
                configured: true,
                locked,
                done: error.is_empty(),
                error,
            });
            locked
        }
        Command::UnlockVault(password) => {
            let mut vault = {
                let mut s = state.lock().unwrap();
                let Some(v) = s.vault.take() else {
                    return false;
                };
                v
            };
            match vault.unlock(&password, d::millis()) {
                Ok(_) => {
                    // Apply any in-memory pending revocations (e.g. if revocation file write failed earlier)
                    // and persist vault.dat BEFORE publishing history.
                    let in_mem_rev = state.lock().unwrap().pending_revocations.clone();
                    let extra_removed =
                        core::vault::apply_revocations_to_chains(&mut vault.chains, &in_mem_rev);
                    let rev_persist_ok = if extra_removed > 0 {
                        vault.flush_unlocked().is_ok()
                    } else {
                        true
                    };
                    let unreadable_count = vault.unreadable_images.len();
                    let (pruned_changed, pending_img_count) = {
                        let mut s = state.lock().unwrap();
                        if rev_persist_ok {
                            s.pending_revocations.clear();
                            s.revocation_retry_pending = false;
                            s.revocation_unpersisted = false;
                        } else {
                            s.revocation_retry_pending = true;
                            s.error = true;
                        }
                        let (days, max_rec) = (s.settings.max_days, s.settings.max_records);
                        s.replace_engine(Engine::new(Store::in_memory(vault.chains.clone())));
                        let before = s.engine.store.revision;
                        if s.settings.archive_on_unlock {
                            archives::protect_unlocked_restore(&mut s);
                        }
                        s.engine.prune(days, max_rec, core::now());
                        let changed =
                            s.engine.store.revision != before || s.engine.store.has_changes();
                        s.locked = false;
                        let pending_imgs = s.pending_images.len();
                        if pending_imgs > 0 {
                            s.error = true;
                            s.status = "保存失败 · 正在重试，退出将丢失未保存图片".into();
                        } else if !s.error {
                            s.status = status_text(false, s.enabled, s.demo);
                        }
                        s.vault = Some(vault);
                        (changed, pending_imgs)
                    };
                    let flushed = if pruned_changed {
                        flush_serialized(state)
                    } else {
                        !state.lock().unwrap().error
                    };
                    if flushed {
                        {
                            let mut s = state.lock().unwrap();
                            if s.settings.archive_on_unlock {
                                s.settings.archive_on_unlock = false;
                                if let Err(e) = s.settings.save(&s.dir) {
                                    s.settings.archive_on_unlock = true;
                                    signals.emit(UiEvent::Notice(format!(
                                        "保存恢复后的分类失败（{e}）"
                                    )));
                                }
                            }
                        }
                        gc_images_serialized(state);
                    }
                    signals.vault_locked.store(false, Relaxed);
                    if pending_img_count > 0 {
                        let _ = state.save_tx.try_send(());
                        signals.emit(UiEvent::Notice(format!(
                            "已解锁，但有 {pending_img_count} 张新图片尚未落盘（仅在内存中），退出将丢失未保存图片"
                        )));
                    } else if unreadable_count > 0 {
                        signals.emit(UiEvent::Notice(format!(
                            "已解锁，但有 {unreadable_count} 张图片暂时不可读，已保留原件"
                        )));
                    }
                    signals.emit(UiEvent::VaultFeedback {
                        configured: true,
                        locked: false,
                        done: true,
                        error: String::new(),
                    });
                    true
                }
                Err(e) => {
                    let locked = vault.is_locked();
                    state.lock().unwrap().vault = Some(vault);
                    signals.emit(UiEvent::VaultFeedback {
                        configured: true,
                        locked,
                        done: false,
                        error: e,
                    });
                    false
                }
            }
        }
        Command::SetupVault {
            old_password,
            new_password,
        } => {
            let existing = state.lock().unwrap().vault.take();
            if let Some(mut vault) = existing {
                match vault.change_password(
                    &old_password,
                    &new_password,
                    Default::default(),
                    d::millis(),
                ) {
                    Ok(()) => {
                        let mut s = state.lock().unwrap();
                        let mut eng = Engine::new(Store::in_memory(vault.chains.clone()));
                        if eng.purge_archived_typos() > 0 {
                            let _ = state.save_tx.try_send(());
                        }
                        s.replace_engine(eng);
                        s.locked = false;
                        s.status = normal_status(s.enabled);
                        s.vault = Some(vault);
                        signals.vault_locked.store(false, Relaxed);
                        signals.emit(UiEvent::VaultFeedback {
                            configured: true,
                            locked: false,
                            done: true,
                            error: String::new(),
                        });
                        true
                    }
                    Err(e) => {
                        let locked = vault.is_locked();
                        state.lock().unwrap().vault = Some(vault);
                        signals.emit(UiEvent::VaultFeedback {
                            configured: true,
                            locked,
                            done: false,
                            error: e,
                        });
                        false
                    }
                }
            } else {
                let (dir, auto_ms, chains_map, referenced) = {
                    let mut s = state.lock().unwrap();
                    s.engine.purge_archived_typos();
                    (
                        s.dir.clone(),
                        s.settings.auto_lock_minutes as u64 * 60_000,
                        s.engine.store.chains.clone(),
                        s.engine.referenced_images(),
                    )
                };
                match enable_vault_atomic(
                    &dir,
                    &new_password,
                    &chains_map,
                    &referenced,
                    auto_ms,
                    d::millis(),
                ) {
                    Ok((vault, cleanup_warn)) => {
                        let mut s = state.lock().unwrap();
                        s.replace_engine(Engine::new(Store::in_memory(vault.chains.clone())));
                        s.vault = Some(vault);
                        s.vault_configured = true;
                        s.locked = false;
                        if let Some(ref warn) = cleanup_warn {
                            s.error = true;
                            s.status = "主密码已开启 · 旧免密副本待清理，正在重试".into();
                            let _ = state.save_tx.try_send(());
                            crate::metrics::log_event("transition_cleanup_pending", None, warn);
                        } else {
                            s.status = normal_status(s.enabled);
                        }
                        signals.vault_configured.store(true, Relaxed);
                        signals.vault_locked.store(false, Relaxed);
                        signals.emit(UiEvent::VaultFeedback {
                            configured: true,
                            locked: false,
                            done: cleanup_warn.is_none(),
                            error: cleanup_warn
                                .map(|w| format!("主密码已生效，但旧免密副本仍在待清理：{w}"))
                                .unwrap_or_default(),
                        });
                        true
                    }
                    Err(e) => {
                        signals.emit(UiEvent::VaultFeedback {
                            configured: false,
                            locked: false,
                            done: false,
                            error: e,
                        });
                        false
                    }
                }
            }
        }
        Command::DisableVault(password) => {
            let (mut vault, dir) = {
                let mut s = state.lock().unwrap();
                let Some(v) = s.vault.take() else {
                    return false;
                };
                (v, s.dir.clone())
            };
            let was_locked = vault.is_locked();
            let check = if was_locked {
                vault.unlock(&password, d::millis()).map(|_| ())
            } else {
                vault.verify_password(&password)
            };
            match check.and_then(|()| disable_vault_atomic(&dir, &vault)) {
                Ok((store, cleanup_warn)) => {
                    let mut s = state.lock().unwrap();
                    s.replace_engine(Engine::new(store));
                    s.vault = None;
                    s.vault_configured = false;
                    s.locked = false;
                    if let Some(ref warn) = cleanup_warn {
                        s.error = true;
                        s.status = "主密码已关闭 · 旧加密副本待清理，正在重试".into();
                        let _ = state.save_tx.try_send(());
                        crate::metrics::log_event("transition_cleanup_pending", None, warn);
                    } else {
                        s.status = normal_status(s.enabled);
                    }
                    signals.vault_configured.store(false, Relaxed);
                    signals.vault_locked.store(false, Relaxed);
                    signals.emit(UiEvent::VaultFeedback {
                        configured: false,
                        locked: false,
                        done: cleanup_warn.is_none(),
                        error: cleanup_warn
                            .map(|w| format!("主密码已关闭，但旧加密副本仍在待清理：{w}"))
                            .unwrap_or_default(),
                    });
                    true
                }
                Err(e) => {
                    if was_locked {
                        vault.discard_unlock();
                    }
                    let locked = vault.is_locked();
                    state.lock().unwrap().vault = Some(vault);
                    signals.emit(UiEvent::VaultFeedback {
                        configured: true,
                        locked,
                        done: false,
                        error: e,
                    });
                    false
                }
            }
        }
        Command::PasteRich {
            chain_id,
            bump_order,
            lock_after,
            ..
        } => {
            if state.lock().unwrap().locked {
                signals.emit(UiEvent::Notice("票夹已加密锁定，请先解锁".into()));
                return false;
            }
            let used = if let Some(cid) = chain_id.filter(|s| !s.is_empty()) {
                exec_data_command(
                    state,
                    signals,
                    Command::UseItem {
                        chain_id: cid,
                        bump_order,
                    },
                    demo,
                )
            } else {
                false
            };
            if lock_after {
                let _ = exec_data_command(state, signals, Command::LockVault, demo);
                return true;
            }
            used
        }
        _ => false,
    }
}
fn sync_restored_settings(state: &Arc<SharedState>, signals: &Signals) {
    let s = state.lock().unwrap();
    signals.vault_configured.store(s.vault_configured, Release);
    signals.vault_locked.store(s.locked, Release);
    signals
        .max_records
        .store(s.settings.max_records as u32, Relaxed);
    signals
        .auto_lock_minutes
        .store(s.settings.auto_lock_minutes, Relaxed);
    signals
        .popup_position
        .store(s.settings.popup_position.as_u8(), Relaxed);
    crate::platform::tracker::set_clipboard_processes(s.settings.clipboard_process_keys());
}

fn publish_history(state: &Arc<SharedState>) {
    let now = core::now();
    let (locked, revision, chains, cached) = {
        let s = state.lock().unwrap();
        if s.locked {
            if s.history.raw.is_empty() && s.history_revision == s.engine.store.revision {
                return;
            }
            (
                true,
                s.engine.store.revision,
                Some(Vec::new()),
                s.history.clone(),
            )
        } else {
            let changed = s.history_revision != s.engine.store.revision;
            if !changed && s.history.minute == now / 600_000_000 {
                return;
            }
            (
                false,
                s.engine.store.revision,
                changed.then(|| s.visible_chains()),
                s.history.clone(),
            )
        }
    };
    let (items, search) = match chains {
        Some(chains) if !locked => (
            core::history_from(chains.iter().map(Arc::as_ref)).into(),
            Default::default(),
        ),
        Some(_) => (Vec::new().into(), Default::default()),
        None => (cached.raw.clone(), cached.search.clone()),
    };
    let mut history = History::new(items, now);
    history.search = search;
    let mut s = state.lock().unwrap();
    if s.locked != locked || s.engine.store.revision != revision {
        return;
    }
    let old = std::mem::replace(&mut s.history, Arc::new(history));
    s.history_revision = revision;
    drop((s, old));
}
pub(crate) fn save(
    state: &Arc<SharedState>,
    signals: &Signals,
    target: &Target,
    session: &mut Session,
    text: &str,
    composing: bool,
    at: u64,
) {
    let start = Instant::now();
    let typed = !composing && text != session.current && signals.take_typing(target.window);
    let out = session.observe_with_typing(text, composing, at, typed);
    crate::metrics::record(
        "session_observe",
        Some(&target.field.app),
        start.elapsed(),
        0,
        0,
    );
    let (should_flush, changed) = {
        let mut s = state.lock().unwrap();
        let before = s.engine.store.revision;
        let immediate = s.engine.apply_observation(&target.field, out, core::now());
        (
            immediate || (s.locked && !s.engine.store.chains.is_empty()),
            before != s.engine.store.revision,
        )
    };
    if should_flush {
        flush(state, signals);
    } else if changed {
        let _ = state.save_tx.try_send(());
    }
}

pub(crate) const DEPARTED_OBSERVATION_LIMIT: Duration = Duration::from_secs(6);
const MAX_DEPARTED_WORKERS: usize = 2;
const MAX_ACTIVE_SESSIONS: usize = 32;

pub(crate) type Sessions = HashMap<String, (Session, u64, u64)>;
pub(crate) type FocusSnapshot = (isize, isize, u64);

fn capture_focus(signals: &Signals) -> FocusSnapshot {
    let window = d::foreground();
    (window, d::focus(window), signals.focus_seq.load(Relaxed))
}
fn capture_departed_focus(signals: &Signals) -> FocusSnapshot {
    let fg = d::foreground();
    let root = d::root_window(fg);
    if root != 0 && signals.last_foreground.swap(root, Relaxed) != root {
        signals.foreground_seq.fetch_add(1, Relaxed);
    }
    (fg, 0, signals.foreground_seq.load(Relaxed))
}
fn departed_result_current(
    elapsed: Duration,
    canceled: bool,
    expected_focus: FocusSnapshot,
    current_focus: FocusSnapshot,
    revision: u64,
    current_revision: u64,
) -> bool {
    !canceled
        && elapsed < DEPARTED_OBSERVATION_LIMIT
        && expected_focus == current_focus
        && revision == current_revision
}

#[derive(Debug, PartialEq, Eq)]
enum DepartedWorkerLimit {
    SameProcess,
    Full,
}
fn departed_worker_limit(
    pid: u32,
    mut active_pids: impl ExactSizeIterator<Item = u32>,
) -> Option<DepartedWorkerLimit> {
    let full = active_pids.len() >= MAX_DEPARTED_WORKERS;
    if active_pids.any(|active| active == pid) {
        Some(DepartedWorkerLimit::SameProcess)
    } else {
        full.then_some(DepartedWorkerLimit::Full)
    }
}
fn in_flight_departed(pending: &[DepartedObservation], pid: u32) -> Option<&DepartedObservation> {
    pending
        .iter()
        .find(|r| r.target.pid == pid && !r.worker.is_finished())
}

pub(crate) struct DepartedObservation {
    target: Target,
    foreground: isize,
    foreground_focus: isize,
    focus_sequence: u64,
    session_revision: u64,
    started: Instant,
    canceled: Arc<AtomicBool>,
    timed_out: bool,
    finish_after_pause: bool,
    result: mpsc::Receiver<Option<(String, bool)>>,
    worker: thread::JoinHandle<()>,
}
impl Drop for DepartedObservation {
    fn drop(&mut self) {
        self.canceled.store(true, Release);
    }
}
#[cfg(test)]
impl DepartedObservation {
    pub(crate) fn simulate_expiry(&mut self) {
        self.started -= DEPARTED_OBSERVATION_LIMIT;
    }
}

pub(crate) fn start_departed_observation(
    pending: &mut Vec<DepartedObservation>,
    old: Target,
    (foreground, finish_after_pause): (isize, bool),
    sessions: &mut Sessions,
    state: &Arc<SharedState>,
    signals: &Arc<Signals>,
    read_focus: impl Fn(&Signals) -> FocusSnapshot + Send + 'static,
) {
    let Some((session, _, revision)) = sessions.get_mut(&old.key) else {
        return;
    };
    session.break_group();
    if foreground == 0
        || foreground == old.window
        || old.is_protected_field()
        || excludes(state, &old.field.app)
    {
        return;
    }
    if let Some(limit) = departed_worker_limit(old.pid, pending.iter().map(|r| r.target.pid)) {
        crate::metrics::record("uia_departed_busy", None, Duration::ZERO, 0, 0);
        if limit == DepartedWorkerLimit::Full {
            signals.emit(UiEvent::Notice(
                (if finish_after_pause {
                    "补读名额已满 · 未补读"
                } else {
                    "补读名额已满 · 已暂缓"
                })
                .into(),
            ));
        }
        return;
    }
    let started = Instant::now();
    let Ok(marshaled) = old.marshal_departed() else {
        crate::metrics::record("uia_departed_unavailable", None, started.elapsed(), 0, 0);
        return;
    };
    let (current_window, foreground_focus, focus_sequence) = read_focus(signals);
    if current_window != foreground {
        return;
    }
    let (session_revision, canceled, (send, result)) = (
        *revision,
        Arc::new(AtomicBool::new(false)),
        mpsc::sync_channel(1),
    );
    let (worker_signals, worker_canceled) = (signals.clone(), canceled.clone());
    let Ok(worker) = thread::Builder::new()
        .name("GlobalUndo departed UIA".into())
        .spawn(move || {
            let valid = || {
                !worker_canceled.load(Acquire)
                    && !worker_signals.stop.load(Relaxed)
                    && started.elapsed() < DEPARTED_OBSERVATION_LIMIT
                    && read_focus(&worker_signals) == (foreground, foreground_focus, focus_sequence)
            };
            let value = read_departed_on_worker(marshaled, &valid);
            let _ = send.send(if valid() { value } else { None });
            worker_signals.wake();
        })
    else {
        crate::metrics::record("uia_departed_unavailable", None, started.elapsed(), 0, 0);
        return;
    };
    pending.push(DepartedObservation {
        target: old,
        foreground,
        foreground_focus,
        focus_sequence,
        session_revision,
        started,
        canceled,
        timed_out: false,
        finish_after_pause,
        result,
        worker,
    });
}

pub(crate) fn read_departed_on_worker(
    target: DepartedTarget,
    valid: &impl Fn() -> bool,
) -> Option<(String, bool)> {
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }
    // Always initialize COM MTA *before* any early return so `target`'s `IAgileReference`
    // COM proxies are guaranteed to drop inside an active apartment before `CoUninitialize`.
    let _com = ComGuard(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() });
    let target = target;
    if !_com.0 || !valid() {
        return None;
    }
    Uia::in_current_mta()
        .ok()
        .and_then(|uia| target.read(uia, valid))
}

pub(crate) fn finish_departed_observations(
    pending: &mut Vec<DepartedObservation>,
    sessions: &mut Sessions,
    state: &Arc<SharedState>,
    signals: &Signals,
    budget: &mut Budget,
    read_focus: impl Fn(&Signals) -> FocusSnapshot,
) {
    pending.retain_mut(|read| {
        let elapsed = read.started.elapsed();
        if elapsed >= DEPARTED_OBSERVATION_LIMIT && !read.timed_out && !read.worker.is_finished() {
            read.timed_out = true;
            read.canceled.store(true, Release);
            crate::metrics::record("uia_departed_timeout", None, elapsed, 0, 0);
            budget.record(read.target.pid, elapsed.as_millis() as u64, d::millis());
        }
        let (target, expected_focus) = (
            &read.target,
            (read.foreground, read.foreground_focus, read.focus_sequence),
        );
        if read_focus(signals) != expected_focus {
            read.canceled.store(true, Release);
        }
        let worker_finished = read.worker.is_finished();
        if let Ok(Some((text, composing))) = read.result.try_recv() {
            crate::metrics::record("uia_read", Some(&target.field.app), elapsed, 0, 0);
            budget.record(target.pid, elapsed.as_millis() as u64, d::millis());
            let current = {
                let s = state.lock().unwrap();
                (s.enabled || read.finish_after_pause)
                    && !s.settings.excludes_process(&target.field.app)
            } && can_accept_verified_text(state);
            if current
                && !signals.stop.load(Relaxed)
                && !target.is_protected_field()
                && target.same_window_instance()
            {
                if let Some((session, _, revision)) = sessions.get_mut(&target.key) {
                    if departed_result_current(
                        read.started.elapsed(),
                        read.canceled.load(Acquire),
                        expected_focus,
                        read_focus(signals),
                        read.session_revision,
                        *revision,
                    ) {
                        save(
                            state,
                            signals,
                            target,
                            session,
                            &text,
                            composing,
                            d::millis(),
                        );
                        session.break_group();
                        flush(state, signals);
                    }
                }
            }
        }
        !worker_finished
    });
}

fn boundary(
    state: &Arc<SharedState>,
    signals: &Signals,
    target: &Option<Target>,
    sessions: &mut Sessions,
    budget: &mut Budget,
    read: impl FnOnce(&Target) -> Option<(String, bool)>,
) {
    if let Some(t) = target {
        let excluded = excludes(state, &t.field.app);
        if let Some((session, _, _)) = sessions.get_mut(&t.key) {
            if !excluded {
                let start = Instant::now();
                let value = read(t);
                record_uia("uia_read", &t.field.app, t.pid, start.elapsed(), budget);
                if let Some((text, composing)) = value {
                    save(state, signals, t, session, &text, composing, d::millis());
                } else {
                    preserve_verified_text(state, signals, t, session);
                }
            }
            session.break_group();
        }
    }
    flush(state, signals);
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn set_recording_enabled(
    on: bool,
    foreground: isize,
    mut target: Option<Target>,
    pending: &mut Vec<DepartedObservation>,
    sessions: &mut Sessions,
    state: &Arc<SharedState>,
    signals: &Arc<Signals>,
    budget: &mut Budget,
    read_focus: impl Fn(&Signals) -> FocusSnapshot + Send + 'static,
    read_current: impl FnOnce(&Target) -> Option<(String, bool)>,
) {
    let deferred_pause =
        !on && foreground != 0 && target.as_ref().is_some_and(|old| old.window != foreground);
    let mut finish_paused_session = deferred_pause;
    for read in pending.iter_mut() {
        if !on && read.foreground == foreground && !read.canceled.load(Acquire) {
            read.finish_after_pause = true;
            finish_paused_session = true;
        } else {
            read.canceled.store(true, Release);
        }
    }
    let saved = if on {
        flush(state, signals)
    } else {
        if deferred_pause {
            start_departed_observation(
                pending,
                target.take().unwrap(),
                (foreground, true),
                sessions,
                state,
                signals,
                read_focus,
            );
            flush(state, signals);
        } else {
            boundary(state, signals, &target, sessions, budget, read_current);
        }
        false
    };
    let mut s = state.lock().unwrap();
    if !on || saved {
        s.enabled = on;
        if saved {
            s.error = false;
        }
        if !s.error {
            s.status = status_text(s.locked, on, s.demo);
        }
    }
    signals.enabled.store(s.enabled, Relaxed);
    if !finish_paused_session {
        sessions.clear();
    }
}

pub(crate) fn clear_sessions_if_paused(
    state: &SharedState,
    pending: &[DepartedObservation],
    sessions: &mut Sessions,
) -> bool {
    if state.lock().unwrap().enabled {
        return false;
    }
    if !pending
        .iter()
        .any(|r| r.finish_after_pause && !r.canceled.load(Acquire))
    {
        sessions.clear();
    }
    true
}

enum PastePayload<'a> {
    Temporary {
        value: &'a crate::platform::buffers::BufferPayload,
        before: u32,
        written: &'a std::cell::Cell<Option<u32>>,
    },
    Text(&'a str, Option<&'a core::ClipFormats>),
    Image {
        png: &'a [u8],
        source_path: Option<&'a str>,
        formats: Option<&'a core::ClipFormats>,
    },
}

impl PastePayload<'_> {
    fn copy(&self, file_target: bool) -> Result<u32, String> {
        use crate::platform::clipboard_image as clip;
        match *self {
            Self::Temporary {
                value,
                before,
                written,
            } => {
                use crate::platform::buffers::BufferPayload;
                let empty = core::ClipFormats::default();
                let seq = match value {
                    BufferPayload::Text { text, formats } => clip::copy_clip_formats_if_seq(
                        text,
                        formats.as_deref().unwrap_or(&empty),
                        before,
                    ),
                    BufferPayload::Image {
                        png,
                        source_path,
                        formats,
                    } => clip::copy_image_formats_if_seq(
                        png,
                        source_path.as_deref(),
                        formats.as_deref().unwrap_or(&empty),
                        file_target,
                        before,
                    ),
                }?;
                written.set(Some(seq));
                Ok(seq)
            }
            Self::Text(text, None) => d::copy_with_sequence(text),
            Self::Text(text, Some(formats)) => clip::copy_clip_formats(text, formats),
            Self::Image {
                png,
                source_path,
                formats,
            } => clip::copy_image_formats(
                png,
                source_path,
                formats.unwrap_or(&core::ClipFormats::default()),
                file_target,
            ),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paste_to_target(
    state: &SharedState,
    signals: &Signals,
    active_target: Option<&Target>,
    departed: &[DepartedObservation],
    only: Option<u32>,
    window: isize,
    focus_hwnd: isize,
    pid: u32,
    payload: PastePayload<'_>,
) -> (bool, Option<&'static str>) {
    let is_image = matches!(payload, PastePayload::Image { .. });
    if state.lock().unwrap().locked || signals.has_pending_lock() {
        return (false, Some("票夹已锁定，已取消回贴"));
    }
    let own_pid = std::process::id();
    let tracked = crate::platform::tracker::last_target();
    let explicit_valid = window != 0
        && d::valid(window)
        && !crate::platform::tracker::is_auxiliary_or_overlay_window(window)
        && {
            let wpid = d::pid(window);
            wpid != 0 && wpid != own_pid
        };
    if window != 0 && (!explicit_valid || (pid != 0 && d::pid(window) != pid)) {
        // An explicit authorized target disappeared or changed PID; NEVER redirect to another window.
        let mut copied = false;
        let _ = copy_paste_text(departed, signals, pid, "", |_| {
            payload.copy(false)?;
            copied = true;
            Ok(())
        });
        return if copied {
            (
                true,
                Some(if is_image {
                    "目标窗口已变化，图片已复制"
                } else {
                    "目标窗口已变化，文字已复制"
                }),
            )
        } else {
            (false, None)
        };
    }
    let (target_window, target_focus_hwnd, target_pid) = if explicit_valid {
        let resolved_pid = d::pid(window);
        let resolved_focus = if focus_hwnd != 0 && d::valid(focus_hwnd) {
            focus_hwnd
        } else if tracked.active_hwnd == window
            && tracked.focus_hwnd != 0
            && d::valid(tracked.focus_hwnd)
        {
            tracked.focus_hwnd
        } else {
            d::focus(window)
        };
        (window, resolved_focus, resolved_pid)
    } else if window == 0 && tracked.is_valid() {
        (tracked.active_hwnd, tracked.focus_hwnd, tracked.pid)
    } else {
        (0, 0, pid)
    };

    let target_is_explorer = target_pid != 0
        && d::process(target_pid).is_some_and(|p| core::process_key(&p.0) == "explorer");
    let mut written = None;
    let ready = copy_paste_text(departed, signals, target_pid, "", |_| {
        written = Some(payload.copy(target_is_explorer)?);
        Ok(())
    });
    if !ready {
        return (written.is_some(), None);
    }
    let Some(clip_seq) = written else {
        return (false, None);
    };
    if target_window == 0 || !d::valid(target_window) {
        return (
            true,
            Some(if is_image {
                "未找到目标窗口，图片已复制"
            } else {
                "目标窗口已变化，文字已复制"
            }),
        );
    }
    let Some(process) = d::process(target_pid) else {
        return (
            true,
            Some(if is_image {
                "目标程序无法确认，图片已复制"
            } else {
                "目标程序无法确认，文字已复制"
            }),
        );
    };
    if only.is_some_and(|allowed| allowed != target_pid) || excludes(state, &process.0) {
        return (
            true,
            Some(if is_image {
                "目标程序未开启记录，图片已复制"
            } else {
                "目标程序未开启记录，文字已复制"
            }),
        );
    }

    let check_fast_target = || -> crate::platform::tracker::PastePreSendDecision {
        if state.lock().unwrap().locked || signals.has_pending_lock() {
            return crate::platform::tracker::PastePreSendDecision::ProtectedTarget;
        }
        if d::pid(target_window) != target_pid
            || d::process_started_at(target_pid) != Some(process.1)
            || excludes(state, &process.0)
        {
            return crate::platform::tracker::PastePreSendDecision::TargetChanged;
        }
        if active_target
            .filter(|t| t.window == target_window)
            .is_some_and(Target::is_protected_field)
        {
            return crate::platform::tracker::PastePreSendDecision::ProtectedTarget;
        }
        crate::platform::tracker::PastePreSendDecision::Allow
    };

    let live_child_focus = d::focus(target_window);
    if (target_focus_hwnd != 0 && d::native_password(target_focus_hwnd))
        || (live_child_focus != 0 && d::native_password(live_child_focus))
    {
        return (
            true,
            Some(if is_image {
                "目标为密码输入框，图片已复制"
            } else {
                "目标为密码输入框，文字已复制"
            }),
        );
    }
    // Paste uses the clipboard snapshot plus the original target
    // window/focus identity. It deliberately does not pass a UIA element or
    // re-query a cross-process UIA control during paste.
    match check_fast_target() {
        crate::platform::tracker::PastePreSendDecision::ProtectedTarget => {
            return (
                true,
                Some(if is_image {
                    "目标为密码输入框，图片已复制"
                } else {
                    "目标为密码输入框，文字已复制"
                }),
            );
        }
        crate::platform::tracker::PastePreSendDecision::TargetChanged => {
            return (
                true,
                Some(if is_image {
                    "目标输入框已变化，图片已复制"
                } else {
                    "目标输入框已变化，文字已复制"
                }),
            );
        }
        crate::platform::tracker::PastePreSendDecision::Allow => {}
    }

    match crate::platform::tracker::activate_and_paste_verified(
        target_window,
        target_focus_hwnd,
        clip_seq,
        |_| check_fast_target(),
        |_| check_fast_target(),
    ) {
        crate::platform::tracker::PasteOutcome::Pasted => {
            signals.last_input.store(d::millis(), Relaxed);
            signals.input_seq.fetch_add(1, Relaxed);
            signals.wake();
            (
                true,
                Some(if is_image {
                    "已发送图片粘贴"
                } else {
                    "已发送粘贴"
                }),
            )
        }
        crate::platform::tracker::PasteOutcome::TargetInvalid
        | crate::platform::tracker::PasteOutcome::TargetChanged => (
            true,
            Some(if is_image {
                "目标输入框已变化，图片已复制"
            } else {
                "目标输入框已变化，文字已复制"
            }),
        ),
        crate::platform::tracker::PasteOutcome::ClipboardChanged => {
            (true, Some("剪贴板内容已变化，已取消回贴"))
        }
        crate::platform::tracker::PasteOutcome::ProtectedTarget => (
            true,
            Some(if is_image {
                "目标为受保护输入框，图片已复制"
            } else {
                "目标为受保护输入框，文字已复制"
            }),
        ),
        crate::platform::tracker::PasteOutcome::FocusFailed => (
            true,
            Some(if is_image {
                "未能确认目标，图片已复制"
            } else {
                "未能确认目标，文字已复制"
            }),
        ),
    }
}

pub(crate) fn record_clipboard_monitor_read(
    state: &Arc<SharedState>,
    read: d::RichClipboardRead,
    started: Instant,
    history_updates: Option<&mpsc::SyncSender<()>>,
) -> Result<u32, String> {
    match read {
        d::RichClipboardRead::Text {
            text,
            source_title,
            formats,
            seq,
        } => {
            crate::platform::clipboard_image::cleanup_managed_temp_images();
            let _storage = state.storage.lock().unwrap();
            let saved = {
                let mut s = state.lock().unwrap();
                s.engine
                    .record_clipboard_formats(&text, &source_title, core::now(), formats)
                    .is_some()
            };
            if saved {
                flush_serialized(state);
                if let Some(tx) = history_updates {
                    let _ = tx.try_send(());
                }
                crate::metrics::record(
                    "clipboard_capture",
                    None,
                    started.elapsed(),
                    text.len() as u64,
                    0,
                );
            }
            Ok(seq)
        }
        d::RichClipboardRead::Image {
            png,
            sha256,
            width,
            height,
            format,
            source_path,
            source_title,
            formats,
            seq,
        } => {
            crate::platform::clipboard_image::cleanup_managed_temp_images();
            let _storage = state.storage.lock().unwrap();
            let desc = format_clipboard_image_desc(width, height, &format, &source_path);
            let byte_len = png.len();
            let meta = core::ImageMeta {
                sha256,
                width,
                height,
                byte_size: byte_len as u32,
                format,
                source_path,
            };
            if let Err(err) = enqueue_pending_image(
                state,
                meta,
                png,
                desc,
                PendingImageKind::Clipboard { source_title },
                formats,
                core::now(),
            ) {
                fail(state, err);
                return Ok(seq);
            }
            if flush_serialized(state) {
                if let Some(tx) = history_updates {
                    let _ = tx.try_send(());
                }
                crate::metrics::record(
                    "clipboard_image_capture",
                    None,
                    started.elapsed(),
                    byte_len as u64,
                    0,
                );
            }
            Ok(seq)
        }
        d::RichClipboardRead::SelfOwned | d::RichClipboardRead::Empty => Ok(d::clipboard_seq()),
        d::RichClipboardRead::SkipSensitive(reason) => {
            crate::platform::clipboard_image::cleanup_managed_temp_images();
            crate::metrics::record("clipboard_skipped", None, Duration::ZERO, 0, 0);
            crate::metrics::log_event("clipboard_skipped", None, reason);
            Ok(d::clipboard_seq())
        }
        d::RichClipboardRead::Busy(err) => Err(err),
    }
}

fn run_clipboard(
    state: Arc<SharedState>,
    signals: Arc<Signals>,
    wake: mpsc::Receiver<()>,
    history_updates: mpsc::SyncSender<()>,
) {
    let mut last_seq = d::clipboard_seq();
    let mut seen_event = signals.clipboard_seq.load(Relaxed);
    while !signals.stop.load(Relaxed) {
        let _ = wake.recv_timeout(Duration::from_millis(1000));
        if signals.stop.load(Relaxed) {
            break;
        }
        let cur_event = signals.clipboard_seq.load(Relaxed);
        let cur_seq = d::clipboard_seq();
        if !signals.enabled.load(Relaxed) {
            last_seq = cur_seq;
            seen_event = cur_event;
            continue;
        }
        if cur_seq == last_seq && cur_event == seen_event {
            continue;
        }
        seen_event = cur_event;
        let started = Instant::now();
        for delay_ms in [0u64, 15, 25, 40, 60, 80, 120, 180] {
            if delay_ms > 0 {
                thread::sleep(Duration::from_millis(delay_ms));
            }
            if signals.stop.load(Relaxed) || !signals.enabled.load(Relaxed) {
                break;
            }
            let read = d::read_clipboard_rich_for_monitor(|app| excludes(&state, app));
            match record_clipboard_monitor_read(&state, read, started, Some(&history_updates)) {
                Ok(seq) => {
                    last_seq = seq;
                    break;
                }
                Err(err) => {
                    if delay_ms == 180 {
                        crate::metrics::record("clipboard_busy", None, started.elapsed(), 0, 0);
                        crate::metrics::log_event("clipboard_busy", None, &err);
                    }
                }
            }
        }
    }
}

fn run(
    state: Arc<SharedState>,
    signals: Arc<Signals>,
    commands: mpsc::Receiver<Command>,
    wake: mpsc::Receiver<()>,
    ui: mpsc::Sender<UiEvent>,
    only: Option<u32>,
    history_updates: mpsc::SyncSender<()>,
) {
    let mut uia = match Uia::new() {
        Ok(u) => u,
        Err(e) => {
            crate::metrics::log_event("uia_init_error", None, &e.to_string());
            let mut s = state.lock().unwrap();
            (s.status, s.error) = (format!("UI Automation 初始化失败：{e}"), true);
            return;
        }
    };
    let mut slots = crate::platform::buffers::BufferSlots::default();
    let mut target: Option<Target> = None;
    let mut office = OfficeReader::default();
    let (mut office_window, mut office_key, mut last_office_read) = (0isize, String::new(), 0u64);
    let (mut packet_fb, mut packet_batch) =
        (PacketFallback::default(), Vec::<UnicodePacket>::new());
    let mut recovery = ReadRecovery::default();
    let (mut sessions, mut session_revision, mut departed) =
        (Sessions::new(), 0u64, Vec::<DepartedObservation>::new());
    let (mut budget, mut processes) =
        (Budget::default(), HashMap::<u32, (String, u64, u64)>::new());
    let (mut input, mut focus_seq, mut undo, mut history_at) = (0, 0, 0, 0);
    let (mut reads, mut signature, mut key_reads) = (ContentRead::default(), (0, 0), vec![]);
    let (mut last_probe, mut last_maintenance) = (0, 0);
    let mut failed_probe: ((isize, isize), u64) = ((0, 0), 0);
    let mut target_stale = false;
    while !signals.stop.load(Relaxed) {
        let clock = d::millis();
        let (history_dirty, enabled) = {
            let s = state.lock().unwrap();
            if s.locked {
                slots.clear();
            }
            (s.history_revision != s.engine.store.revision, s.enabled)
        };
        signals.active_target_window.store(
            if enabled {
                target.as_ref().map_or(0, |t| t.window)
            } else {
                0
            },
            Relaxed,
        );
        let history_wait = (history_at + 350u64).saturating_sub(clock);
        if history_dirty && history_wait == 0 {
            let _ = history_updates.try_send(());
            history_at = clock;
        }
        let composing_active = target
            .as_ref()
            .and_then(|t| sessions.get(&t.key))
            .is_some_and(|(s, _, _)| s.composing);
        let quiet_window = if composing_active { 25 } else { 180 };
        let quiet_at = {
            let last_in = signals.last_input.load(Relaxed);
            (last_in != 0 && clock.saturating_sub(last_in) < quiet_window)
                .then_some(last_in + quiet_window)
        };
        let content_due = target.as_ref().and_then(|_| {
            reads.pending_at(
                signals.content_seq.load(Relaxed),
                quiet_at,
                signals.value_changed_at.load(Relaxed),
            )
        });
        let cooldown = if enabled {
            budget.wait(d::pid(d::foreground()), clock)
        } else {
            0
        };
        let key_due = (target.is_some() || office_window != 0)
            .then(|| key_reads.iter().min().copied())
            .flatten();
        let mut timeout = capture_wait(enabled, clock, cooldown, key_due, content_due);
        if enabled {
            if let Some(at) = recovery.due {
                timeout = timeout.min(at.saturating_sub(clock).max(cooldown).clamp(50, 1000));
            }
            if !packet_fb.units.is_empty() && packet_fb.last_at != 0 {
                timeout = timeout.min(
                    (packet_fb.last_at + 1500)
                        .saturating_sub(clock)
                        .clamp(20, 500),
                );
            }
            if office_window != 0 && last_office_read != 0 {
                timeout = timeout.min(
                    (last_office_read + 1500)
                        .saturating_sub(clock)
                        .clamp(50, 1500),
                );
            }
        }
        if history_dirty && history_wait > 0 {
            timeout = timeout.min(history_wait);
        }
        if !departed.is_empty() {
            timeout = timeout.min(50);
        }
        let _ = wake.recv_timeout(Duration::from_millis(timeout));
        signals.clear_wake();
        if let Some(req) = signals.pending_submit_req() {
            if enabled && !signals.stop.load(Relaxed) {
                let fg = d::foreground();
                if let Some(t) = target
                    .as_ref()
                    .filter(|t| t.window == fg && !excludes(&state, &t.field.app))
                {
                    let start = Instant::now();
                    let read = uia.read_before_submit(t);
                    record_uia(
                        "uia_read",
                        &t.field.app,
                        t.pid,
                        start.elapsed(),
                        &mut budget,
                    );
                    if let Some((text, composing)) = read {
                        target_stale = false;
                        let now_ms = d::millis();
                        let is_new = !sessions.contains_key(&t.key);
                        if !(is_new && composing && text.trim().is_empty()) {
                            if is_new {
                                if sessions.len() >= MAX_ACTIVE_SESSIONS {
                                    if let Some(k) = sessions
                                        .iter()
                                        .min_by_key(|(_, v)| v.1)
                                        .map(|(k, _)| k.clone())
                                    {
                                        sessions.remove(&k);
                                    }
                                }
                                let seed = if composing { "" } else { text.as_str() };
                                sessions.insert(t.key.clone(), (Session::new(seed), now_ms, 0));
                                if !composing {
                                    state.lock().unwrap().engine.baseline(
                                        &t.field,
                                        &text,
                                        core::now(),
                                    );
                                    if !text.is_empty() {
                                        let _ = state.save_tx.try_send(());
                                    }
                                }
                            }
                            let (session, used, revision) = sessions.get_mut(&t.key).unwrap();
                            session_revision += 1;
                            (*used, *revision) = (now_ms, session_revision);
                            save(&state, &signals, t, session, &text, composing, now_ms);
                        }
                    }
                }
            }
            signals.finish_submit_req(req);
            let after = d::millis();
            key_reads.push(after + 40);
            key_reads.push(after + 180);
        }
        let mut now = d::millis();
        state.lock().unwrap().heartbeat = now;
        if signals.system_lock.swap(false, Relaxed) {
            slots.clear();
            packet_fb.commit(&state, &signals);
            if exec_data_command(&state, &signals, Command::LockVault, false) {
                sessions.clear();
                let _ = history_updates.try_send(());
            } else {
                flush(&state, &signals);
            }
        }
        for command in commands.try_iter() {
            if signals.system_lock.swap(false, Relaxed) {
                slots.clear();
                packet_fb.commit(&state, &signals);
                if exec_data_command(&state, &signals, Command::LockVault, false) {
                    sessions.clear();
                    let _ = history_updates.try_send(());
                } else {
                    flush(&state, &signals);
                }
            }
            match command {
                Command::Transfer { task, lock_after } => {
                    let mut transfer = transfer::TransferContext {
                        state: &state,
                        signals: &signals,
                        active: target.as_ref(),
                        departed: &departed,
                        only,
                        uia: &mut uia,
                        slots: &mut slots,
                    };
                    if let Err(e) = transfer.execute(task) {
                        notice(&ui, format!("剪贴操作失败：{e}"));
                    }
                    if lock_after {
                        slots.clear();
                        let _ = exec_data_command(&state, &signals, Command::LockVault, false);
                        sessions.clear();
                    }
                    let _ = history_updates.try_send(());
                }
                Command::Library(request) => {
                    packet_fb.commit(&state, &signals);
                    let result = request.change.apply(&state);
                    if result.is_ok() {
                        for read in &departed {
                            read.canceled.store(true, Release);
                        }
                        slots.clear();
                        departed.clear();
                        sessions.clear();
                        packet_fb.clear();
                        signals.reset_packets();
                        (office_window, last_office_read) = (0, 0);
                        office_key.clear();
                        recovery = ReadRecovery::default();
                        target_stale = false;
                        reset_target(&mut target, &mut key_reads, &signals);
                        signature = (0, 0);
                        sync_restored_settings(&state, &signals);
                        publish_history(&state);
                    }
                    let _ = request.done.send(result);
                    signals.wake_ui();
                }
                Command::Stop => {
                    signals.finish_submit_req(u64::MAX);
                    packet_fb.commit(&state, &signals);
                    flush(&state, &signals);
                    return;
                }
                Command::Enabled(on) => {
                    if !on {
                        signals.finish_submit_req(u64::MAX);
                        packet_fb.commit(&state, &signals);
                    } else {
                        packet_fb.clear();
                    }
                    signals.reset_packets();
                    crate::metrics::log_event(
                        "recording_toggle",
                        None,
                        if on { "resumed" } else { "paused" },
                    );
                    set_recording_enabled(
                        on,
                        d::foreground(),
                        target.take(),
                        &mut departed,
                        &mut sessions,
                        &state,
                        &signals,
                        &mut budget,
                        capture_departed_focus,
                        |old| uia.read_current(old),
                    );
                    (office_window, last_office_read) = (0, 0);
                    office_key.clear();
                    key_reads.clear();
                    recovery = ReadRecovery::default();
                    target_stale = false;
                    signature = (0, 0);
                }
                Command::Clear { keep_favorites } => {
                    slots.clear();
                    for read in &departed {
                        read.canceled.store(true, Release);
                    }
                    sessions.clear();
                    packet_fb.clear();
                    signals.reset_packets();
                    (office_window, last_office_read) = (0, 0);
                    office_key.clear();
                    recovery = ReadRecovery::default();
                    target_stale = false;
                    reset_target(&mut target, &mut key_reads, &signals);
                    signature = (0, 0);
                    clear(&state, &signals, keep_favorites);
                    let _ = history_updates.try_send(());
                }
                Command::Undo(w) => {
                    if state.lock().unwrap().locked {
                        notice(&ui, "票夹已加密锁定，请先解锁");
                    } else {
                        undo_target(&state, &signals, &uia, &target, &mut sessions, &departed, w);
                    }
                }
                Command::Paste {
                    window,
                    pid,
                    key: _,
                    text,
                    favorite_chain,
                } => {
                    if state.lock().unwrap().locked || signals.has_pending_lock() {
                        notice(&ui, "票夹已加密锁定，请先解锁");
                    } else {
                        let (used, msg) = paste_to_target(
                            &state,
                            &signals,
                            target.as_ref(),
                            &departed,
                            only,
                            window,
                            0,
                            pid,
                            PastePayload::Text(&text, None),
                        );
                        if let Some(msg) = msg {
                            notice(&ui, msg);
                        }
                        if used {
                            if let Some(chain_id) = favorite_chain.filter(|s| !s.is_empty()) {
                                if exec_data_command(
                                    &state,
                                    &signals,
                                    Command::UseItem {
                                        chain_id,
                                        bump_order: true,
                                    },
                                    false,
                                ) {
                                    let _ = history_updates.try_send(());
                                }
                            }
                        }
                    }
                }
                Command::PasteRich {
                    formats,
                    window,
                    focus_hwnd,
                    pid,
                    key: _,
                    text,
                    image_sha256,
                    source_path,
                    plain_text_only,
                    chain_id,
                    bump_order,
                    lock_after,
                } => {
                    if state.lock().unwrap().locked || signals.has_pending_lock() {
                        notice(&ui, "票夹已加密锁定，请先解锁");
                    } else {
                        let want_image = !plain_text_only
                            && image_sha256.as_deref().is_some_and(|s| !s.is_empty());
                        let loaded_image = if want_image {
                            match state.load_image(image_sha256.as_deref().unwrap_or_default()) {
                                Ok(png) => Some(png),
                                Err(e) => {
                                    notice(&ui, format!("读取图片失败：{e}"));
                                    None
                                }
                            }
                        } else {
                            None
                        };
                        if !want_image || loaded_image.is_some() {
                            let formats = if plain_text_only {
                                None
                            } else {
                                formats.as_deref()
                            };
                            let payload = match loaded_image.as_deref() {
                                Some(png) => PastePayload::Image {
                                    png,
                                    source_path: source_path.as_deref(),
                                    formats,
                                },
                                None => PastePayload::Text(&text, formats),
                            };
                            let (used, msg) = paste_to_target(
                                &state,
                                &signals,
                                target.as_ref(),
                                &departed,
                                only,
                                window,
                                focus_hwnd,
                                pid,
                                payload,
                            );
                            if let Some(msg) = msg {
                                notice(&ui, msg);
                            }
                            if used {
                                if let Some(chain_id) = chain_id.filter(|s| !s.is_empty()) {
                                    if exec_data_command(
                                        &state,
                                        &signals,
                                        Command::UseItem {
                                            chain_id,
                                            bump_order,
                                        },
                                        false,
                                    ) {
                                        let _ = history_updates.try_send(());
                                    }
                                }
                            }
                        }
                        if lock_after {
                            slots.clear();
                            let should_lock = {
                                let s = state.lock().unwrap();
                                s.vault_configured && !s.locked
                            };
                            if should_lock
                                && exec_data_command(&state, &signals, Command::LockVault, false)
                            {
                                let _ = history_updates.try_send(());
                            }
                        }
                    }
                }
                Command::CopyRich {
                    formats,
                    text,
                    image_sha256,
                    source_path,
                    chain_id,
                    bump_order,
                } => {
                    if state.lock().unwrap().locked {
                        notice(&ui, "票夹已加密锁定，请先解锁");
                    } else {
                        let is_img = image_sha256.as_deref().is_some_and(|s| !s.is_empty());
                        let res =
                            if let Some(sha) = image_sha256.as_deref().filter(|s| !s.is_empty()) {
                                state.load_image(sha).and_then(|png| {
                                    PastePayload::Image {
                                        png: &png,
                                        source_path: source_path.as_deref(),
                                        formats: formats.as_deref(),
                                    }
                                    .copy(false)
                                    .map(|_| ())
                                })
                            } else {
                                PastePayload::Text(&text, formats.as_deref())
                                    .copy(false)
                                    .map(|_| ())
                            };
                        match res {
                            Ok(()) => {
                                if exec_data_command(
                                    &state,
                                    &signals,
                                    Command::UseItem {
                                        chain_id,
                                        bump_order,
                                    },
                                    false,
                                ) {
                                    let _ = history_updates.try_send(());
                                }
                                notice(
                                    &ui,
                                    if is_img {
                                        "图片已复制"
                                    } else {
                                        "已复制"
                                    },
                                );
                            }
                            Err(e) => notice(&ui, format!("复制失败：{e}")),
                        }
                    }
                }
                Command::SaveFavoriteFromClipboard { category } => {
                    let mut read = d::RichClipboardRead::Empty;
                    for delay_ms in [0u64, 12, 25, 45, 70, 110, 160] {
                        if delay_ms > 0 {
                            thread::sleep(Duration::from_millis(delay_ms));
                        }
                        read = crate::platform::clipboard_image::read_clipboard_rich_manual_with_excluded(
                            |app| state.lock().unwrap().settings.excludes_process(app)
                        );
                        if !matches!(read, d::RichClipboardRead::Busy(_)) {
                            break;
                        }
                    }
                    match read {
                        d::RichClipboardRead::Image {
                            formats,
                            png,
                            sha256,
                            width,
                            height,
                            format,
                            source_path,
                            ..
                        } => {
                            let meta = core::ImageMeta {
                                sha256,
                                width,
                                height,
                                byte_size: png.len() as u32,
                                format,
                                source_path,
                            };
                            if exec_data_command(
                                &state,
                                &signals,
                                Command::SaveFavoriteImage {
                                    formats,
                                    meta,
                                    png,
                                    desc: String::new(),
                                    category,
                                },
                                false,
                            ) {
                                let _ = history_updates.try_send(());
                            }
                        }
                        d::RichClipboardRead::Text { text, formats, .. } => {
                            if formats.is_some() || !text.trim_matches('\0').trim().is_empty() {
                                if exec_data_command(
                                    &state,
                                    &signals,
                                    Command::SaveFavorite {
                                        formats,
                                        text,
                                        app: "剪贴板".into(),
                                        category,
                                    },
                                    false,
                                ) {
                                    let _ = history_updates.try_send(());
                                }
                            } else {
                                notice(&ui, "剪贴板中没有可收藏的文字");
                            }
                        }
                        d::RichClipboardRead::Empty | d::RichClipboardRead::SelfOwned => {
                            notice(&ui, "剪贴板中没有可收藏的内容");
                        }
                        d::RichClipboardRead::SkipSensitive(_) => {
                            notice(&ui, "剪贴板内容受隐私保护，已跳过");
                        }
                        d::RichClipboardRead::Busy(e) => notice(&ui, e),
                    }
                }
                cmd @ (Command::EditTicket { .. }
                | Command::Sticky { .. }
                | Command::SaveFavorite { .. }
                | Command::SaveFavoriteImage { .. }
                | Command::ToggleFavorite { .. }
                | Command::SetFavoriteCategory { .. }
                | Command::RenameFavoriteCategory { .. }
                | Command::DeleteFavoriteCategory { .. }
                | Command::RecordUse { .. }
                | Command::UseItem { .. }
                | Command::MoveToTop { .. }
                | Command::DeleteChains { .. }
                | Command::UnlockVault(_)
                | Command::LockVault
                | Command::SetupVault { .. }
                | Command::DisableVault(_)) => {
                    let is_lock = matches!(cmd, Command::LockVault);
                    if is_lock {
                        slots.clear();
                    }
                    if is_lock {
                        packet_fb.commit(&state, &signals);
                    }
                    if exec_data_command(&state, &signals, cmd, false) {
                        if is_lock {
                            sessions.clear();
                        }
                        let _ = history_updates.try_send(());
                    }
                }
            }
        }
        if signals.system_lock.swap(false, Relaxed) {
            slots.clear();
            packet_fb.commit(&state, &signals);
            if exec_data_command(&state, &signals, Command::LockVault, false) {
                sessions.clear();
                let _ = history_updates.try_send(());
            } else {
                flush(&state, &signals);
            }
        }
        if signals.flush_now.swap(false, Relaxed) {
            flush(&state, &signals);
        }
        if signals.stop.load(Relaxed) {
            break;
        }
        let current_undo = UNDO_SEQ.load(Relaxed);
        if current_undo != undo {
            undo = current_undo;
            if state.lock().unwrap().locked {
                notice(&ui, "票夹已加密锁定，请先解锁");
            } else {
                undo_target(
                    &state,
                    &signals,
                    &uia,
                    &target,
                    &mut sessions,
                    &departed,
                    UNDO_WINDOW.load(Relaxed),
                );
            }
        }
        finish_departed_observations(
            &mut departed,
            &mut sessions,
            &state,
            &signals,
            &mut budget,
            capture_departed_focus,
        );
        if clear_sessions_if_paused(&state, &departed, &mut sessions) {
            key_reads.clear();
            packet_fb.clear();
            signals.reset_packets();
            continue;
        }
        let new_input = signals.input_seq.load(Relaxed);
        let typing = new_input != input;
        let urgent = signals.urgent_read.swap(false, Relaxed);
        let quick = signals.quick_read.swap(false, Relaxed);
        if typing {
            input = new_input;
            let at = signals.last_input.load(Relaxed);
            if urgent {
                key_reads = vec![at, at + 45];
            } else if quick {
                let fast = at + 25;
                if let Some(&earliest) = key_reads.iter().min() {
                    key_reads = vec![earliest.min(fast), fast, at + 180];
                } else {
                    key_reads = vec![fast, at + 180];
                }
            } else if let Some(&earliest) = key_reads.iter().min() {
                key_reads = vec![earliest.min(at + 180), at + 180];
            } else {
                key_reads = vec![at + 180];
            }
        }
        let mut window = d::foreground();
        if window != 0
            && crate::platform::tracker::is_non_activating_overlay_window(window)
            && target
                .as_ref()
                .is_some_and(|old| old.window != 0 && d::valid(old.window))
        {
            window = target.as_ref().unwrap().window;
        }
        if packet_fb.window != 0 && packet_fb.window != window && !packet_fb.units.is_empty() {
            packet_fb.commit(&state, &signals);
        }
        if office_window != 0 && office_window != window {
            if let Some((session, _, _)) = sessions.get_mut(&office_key) {
                session.break_group();
            }
            flush(&state, &signals);
            (office_window, last_office_read) = (0, 0);
            office_key.clear();
        }
        if target.as_ref().is_some_and(|old| old.window != window) {
            let old = target.take().unwrap();
            start_departed_observation(
                &mut departed,
                old,
                (window, false),
                &mut sessions,
                &state,
                &signals,
                capture_departed_focus,
            );
            flush(&state, &signals);
            reset_target(&mut target, &mut key_reads, &signals);
            reads = ContentRead::default();
            target_stale = false;
            signature = (0, 0);
            (window, now) = (d::foreground(), d::millis());
        }
        let (pid, new_signature, new_focus) = (
            d::pid(window),
            (window, d::focus(window)),
            signals.focus_seq.load(Relaxed),
        );
        let focus_changed = new_signature != signature || new_focus != focus_seq;
        if focus_changed {
            recovery = ReadRecovery::default();
            target_stale = false;
        }
        if pid == std::process::id() || window == 0 || only.is_some_and(|p| p != pid) {
            key_reads.clear();
            (signature, focus_seq) = (new_signature, new_focus);
            continue;
        }
        if focus_changed {
            crate::platform::tracker::track_window(window);
        }
        let has_session_to_finish = focus_changed
            && target
                .as_ref()
                .is_some_and(|old| sessions.contains_key(&old.key));
        if in_flight_departed(&departed, pid).is_some() {
            continue;
        }
        if !budget.ready(pid, now) && !has_session_to_finish {
            continue;
        }
        let retry = recovery.take_due(now);
        let sig_changed = new_signature != signature;
        let probe_cooled = target.is_some()
            || sig_changed
            || failed_probe.0 != new_signature
            || now.saturating_sub(failed_probe.1) >= 400;
        let need_reprobe = target.is_none() || target_stale;
        let should_probe = probe_cooled
            && (focus_changed || (typing && need_reprobe && now.saturating_sub(last_probe) >= 400));
        if typing && need_reprobe && !should_probe {
            recovery.schedule(now);
        }
        if retry || should_probe {
            if retry || (typing && need_reprobe) {
                uia.clear_negative();
            }
            target_stale = false;
            (signature, focus_seq, last_probe) = (new_signature, new_focus, now);
            let process = processes
                .get(&pid)
                .filter(|p| now.saturating_sub(p.2) < 30_000)
                .map(|p| (p.0.clone(), p.1))
                .or_else(|| {
                    d::process(pid).map(|p| {
                        processes.insert(pid, (p.0.clone(), p.1, now));
                        (p.0, p.1)
                    })
                });
            let Some(process) = process else { continue };
            if excludes(&state, &process.0) || (only.is_none() && is_self_process(&process.0)) {
                if packet_fb.purge_and_suppress_window(window, &state) {
                    flush(&state, &signals);
                }
                signals.reset_packets();
                boundary(
                    &state,
                    &signals,
                    &target,
                    &mut sessions,
                    &mut budget,
                    |_| None,
                );
                reset_target(&mut target, &mut key_reads, &signals);
                continue;
            }
            let start = Instant::now();
            let next = uia.find(window, &process.0, process.1);
            let elapsed = start.elapsed();
            if let Err(protected) = &next {
                boundary(
                    &state,
                    &signals,
                    &target,
                    &mut sessions,
                    &mut budget,
                    |old| uia.read_before_protected(old, protected),
                );
            }
            let (_, slow) = record_uia("uia_find", &process.0, pid, elapsed, &mut budget);
            let next = match next {
                Ok(next) => next,
                Err(protected) => {
                    failed_probe = (new_signature, now);
                    let confirmed = matches!(
                        protected.issue,
                        ProbeIssue::Protected | ProbeIssue::ProtectedControl
                    );
                    if confirmed {
                        let prot_focus = if protected.native != 0 {
                            protected.native
                        } else {
                            new_signature.1
                        };
                        if protected.native != 0 {
                            packet_fb.remember_protected_native(pid, process.1, protected.native);
                        }
                        if packet_fb
                            .purge_and_suppress_control(window, prot_focus, new_focus, &state)
                        {
                            flush(&state, &signals);
                        }
                        signals.reset_packets();
                    } else if office_window != window
                        && !OfficeReader::is_candidate_process(&process.0)
                    {
                        packet_fb.unsuppress(window);
                    }
                    if let Some(t) = target.take() {
                        if t.is_protected_field() {
                            sessions.remove(&t.key);
                        }
                    }
                    let issue = if !confirmed
                        && capture_focus(&signals) != (window, new_signature.1, new_focus)
                    {
                        ProbeIssue::FocusChanged
                    } else {
                        protected.issue
                    };
                    let (control, attempt) = (protected.control, recovery.attempts);
                    let (category, status) = recovery.after_skip(
                        d::millis(),
                        issue,
                        control,
                        typing || retry || has_session_to_finish,
                        slow,
                    );
                    crate::metrics::log_event(
                        category,
                        Some(&process.0),
                        &format!("cause={issue:?} control={control:?} attempt={attempt}"),
                    );
                    key_reads.clear();
                    signals.watch(0);
                    let mut s = state.lock().unwrap();
                    if s.last_window == window {
                        (s.last_window, s.last_pid, s.bounds, s.caret) =
                            (0, 0, RECT::default(), RECT::default());
                        s.last_key.clear();
                    }
                    if !s.error && !s.locked {
                        s.status = status.into();
                    }
                    drop(s);
                    if confirmed || !OfficeReader::is_candidate_process(&process.0) {
                        continue;
                    }
                    None
                }
            };
            if next.is_none() {
                failed_probe = (new_signature, now);
                if office_window != window && !OfficeReader::is_candidate_process(&process.0) {
                    packet_fb.unsuppress(window);
                }
                if typing || retry || has_session_to_finish {
                    recovery.schedule(d::millis());
                }
            } else {
                failed_probe = ((0, 0), 0);
                packet_fb.suppress(window);
                if !OfficeReader::is_candidate_process(&process.0) {
                    (office_window, last_office_read) = (0, 0);
                    office_key.clear();
                }
            }
            if next.as_ref().map(|t| &t.key) != target.as_ref().map(|t| &t.key) {
                boundary(
                    &state,
                    &signals,
                    &target,
                    &mut sessions,
                    &mut budget,
                    |old| uia.read_before_target_change(old, next.as_ref(), window),
                );
                if d::foreground() != window
                    || d::focus(window) != new_signature.1
                    || signals.focus_seq.load(Relaxed) != new_focus
                {
                    reset_target(&mut target, &mut key_reads, &signals);
                    signature = (0, 0);
                    continue;
                }
                (target, reads) = (next, ContentRead::default());
                signals.watch(if target.is_some() { pid } else { 0 });
            } else if let Some(next) = next {
                target = Some(next);
            }
        }
        packet_batch.clear();
        signals.drain_packets(&mut packet_batch);
        for pkt in packet_batch.drain(..) {
            let pkt_pid = d::pid(pkt.window);
            if pkt.window == 0
                || pkt_pid == std::process::id()
                || only.is_some_and(|p| p != pkt_pid)
            {
                continue;
            }
            let switched_window = packet_fb.window != pkt.window;
            let switched_control = !switched_window
                && ((pkt.focus_hwnd != 0
                    && packet_fb.focus_hwnd != 0
                    && pkt.focus_hwnd != packet_fb.focus_hwnd)
                    || (pkt.focus_seq != 0
                        && packet_fb.focus_seq != 0
                        && pkt.focus_seq != packet_fb.focus_seq));
            if switched_window
                || switched_control
                || (packet_fb.app.is_empty() && !packet_fb.suppressed)
            {
                if switched_window || switched_control {
                    packet_fb.commit(&state, &signals);
                }
                let proc_info = processes
                    .get(&pkt_pid)
                    .filter(|p| now.saturating_sub(p.2) < 30_000)
                    .map(|p| (p.0.clone(), p.1))
                    .or_else(|| {
                        d::process(pkt_pid).map(|p| {
                            processes.insert(pkt_pid, (p.0.clone(), p.1, now));
                            (p.0, p.1)
                        })
                    });
                let (app, started) = proc_info.unwrap_or_default();
                packet_fb.window = pkt.window;
                packet_fb.focus_hwnd = pkt.focus_hwnd;
                packet_fb.focus_seq = pkt.focus_seq;
                packet_fb.pid = pkt_pid;
                packet_fb.started = started;
                packet_fb.app =
                    if excludes(&state, &app) || (only.is_none() && is_self_process(&app)) {
                        String::new()
                    } else {
                        app
                    };
                packet_fb.title = d::title(pkt.window);
                if switched_window || switched_control {
                    packet_fb.suppressed = target.as_ref().is_some_and(|t| t.window == pkt.window)
                        || office_window == pkt.window
                        || OfficeReader::is_candidate_process(&packet_fb.app)
                        || packet_fb.is_control_protected(
                            pkt_pid,
                            started,
                            pkt.window,
                            pkt.focus_hwnd,
                            pkt.focus_seq,
                        );
                }
            } else {
                if packet_fb.focus_hwnd == 0 && pkt.focus_hwnd != 0 {
                    packet_fb.focus_hwnd = pkt.focus_hwnd;
                }
                if packet_fb.focus_seq == 0 && pkt.focus_seq != 0 {
                    packet_fb.focus_seq = pkt.focus_seq;
                }
            }
            let live_focus = if pkt.focus_hwnd != 0 {
                pkt.focus_hwnd
            } else {
                d::focus(pkt.window)
            };
            let control_protected = packet_fb.is_control_protected(
                packet_fb.pid,
                packet_fb.started,
                pkt.window,
                live_focus,
                pkt.focus_seq,
            );
            if packet_fb.app.is_empty()
                || packet_fb.suppressed
                || control_protected
                || d::native_password(live_focus)
            {
                if d::native_password(live_focus) {
                    packet_fb.remember_protected_native(
                        packet_fb.pid,
                        packet_fb.started,
                        live_focus,
                    );
                    if packet_fb.purge_and_suppress_control(
                        pkt.window,
                        live_focus,
                        pkt.focus_seq,
                        &state,
                    ) {
                        flush(&state, &signals);
                    }
                } else {
                    packet_fb.clear();
                }
                continue;
            }
            match pkt.vk {
                0xe7 if packet_fb.units.len() < 32_768 => {
                    packet_fb.units.push(pkt.unit);
                    packet_fb.sync_live(&state, pkt.at);
                }
                0x08 => {
                    packet_fb.pop_char();
                    packet_fb.last_at = pkt.at;
                }
                0x0d => packet_fb.commit(&state, &signals),
                _ => {}
            }
        }
        if !packet_fb.units.is_empty()
            && packet_fb.last_at != 0
            && now.saturating_sub(packet_fb.last_at) >= 1500
        {
            packet_fb.commit(&state, &signals);
        }
        let new_content = signals.content_seq.load(Relaxed);
        let last_in = signals.last_input.load(Relaxed);
        let quiet_win = if target
            .as_ref()
            .and_then(|t| sessions.get(&t.key))
            .is_some_and(|(s, _, _)| s.composing)
        {
            25
        } else {
            180
        };
        let quiet = (last_in != 0 && now.saturating_sub(last_in) < quiet_win)
            .then_some(last_in + quiet_win);
        let mut due = retry
            || urgent
            || reads.last_read == 0
            || now.saturating_sub(reads.last_read) >= 5000
            || reads
                .pending_at(new_content, quiet, signals.value_changed_at.load(Relaxed))
                .is_some_and(|at| at <= now);
        if key_reads.iter().any(|at| *at <= now) {
            due = true;
            key_reads.retain(|at| *at > now);
        } else if !key_reads.is_empty() && now.saturating_sub(reads.last_read) >= 800 {
            due = true;
        }
        let mut try_office_fallback = target.is_none() || office_window == window;
        if let Some(t) = &target {
            if due {
                if !budget.ready(t.pid, now) {
                    continue;
                }
                let start = Instant::now();
                let read = uia.read_current(t);
                let (_, slow) = record_uia(
                    "uia_read",
                    &t.field.app,
                    t.pid,
                    start.elapsed(),
                    &mut budget,
                );
                if signals.stop.load(Relaxed) {
                    break;
                }
                // `read_current` already verified live UIA focus before and after reading;
                // only reject if the foreground window or native focus HWND changed mid-call.
                let read = read
                    .filter(|_| d::foreground() == window && d::focus(window) == new_signature.1);
                reads.finish(new_content, d::millis(), read.is_some());
                if let Some((text, composing)) = read {
                    target_stale = false;
                    packet_fb.suppress(t.window);
                    if recovery.attempts > 0 {
                        crate::metrics::record(
                            "read_recovery",
                            Some(&t.field.app),
                            start.elapsed(),
                            recovery.attempts as u64,
                            0,
                        );
                        if let Some(issue) = recovery.skipped {
                            crate::metrics::log_event(
                                "uia_rechecked",
                                Some(&t.field.app),
                                &format!("cause={issue:?} attempt={}", recovery.attempts),
                            );
                        }
                    }
                    recovery = ReadRecovery::default();
                    let dummy_office_shell = text.is_empty()
                        && OfficeReader::is_candidate_process(&t.field.app)
                        && !sessions
                            .get(&t.key)
                            .is_some_and(|(s, _, _)| !s.current.is_empty());
                    if dummy_office_shell {
                        try_office_fallback = true;
                    } else {
                        let is_new = !sessions.contains_key(&t.key);
                        if is_new && composing {
                            continue;
                        }
                        if is_new {
                            if sessions.len() >= MAX_ACTIVE_SESSIONS {
                                if let Some(k) = sessions
                                    .iter()
                                    .min_by_key(|(_, v)| v.1)
                                    .map(|(k, _)| k.clone())
                                {
                                    sessions.remove(&k);
                                }
                            }
                            sessions.insert(t.key.clone(), (Session::new(&text), now, 0));
                            state
                                .lock()
                                .unwrap()
                                .engine
                                .baseline(&t.field, &text, core::now());
                            if !text.is_empty() {
                                let _ = state.save_tx.try_send(());
                            }
                        }
                        let (session, used, revision) = sessions.get_mut(&t.key).unwrap();
                        session_revision += 1;
                        (*used, *revision) = (now, session_revision);
                        save(&state, &signals, t, session, &text, composing, now);
                        let mut caret = d::caret(t.window);
                        if !slow && caret.bottom <= caret.top {
                            caret = t.caret().unwrap_or_default();
                        }
                        let mut s = state.lock().unwrap();
                        s.reads += 1;
                        (s.last_window, s.last_pid, s.bounds, s.caret, s.last_key) =
                            (t.window, t.pid, t.bounds, caret, t.key.clone());
                        if !s.error && !s.locked {
                            s.status = (if composing {
                                "输入法组合中 · 等待提交"
                            } else {
                                "正在记录"
                            })
                            .into();
                        }
                    }
                } else {
                    if OfficeReader::is_candidate_process(&t.field.app) {
                        try_office_fallback = true;
                    }
                    target_stale = true;
                    if !t.is_protected_field() {
                        if recovery.attempts == 0 {
                            if let Some((session, _, _)) = sessions.get(&t.key) {
                                preserve_verified_text(&state, &signals, t, session);
                            }
                        }
                        recovery.schedule(d::millis());
                    }
                    crate::metrics::log_event(
                        "uia_read_none",
                        Some(&t.field.app),
                        "current_text_unavailable",
                    );
                    packet_fb.unsuppress(t.window);
                    let mut s = state.lock().unwrap();
                    if !s.error && !s.locked {
                        s.status = "当前正文未覆盖".into();
                    }
                }
            }
        }
        if try_office_fallback && enabled {
            let proc_info = processes
                .get(&pid)
                .filter(|p| now.saturating_sub(p.2) < 30_000)
                .map(|p| (p.0.clone(), p.1))
                .or_else(|| {
                    d::process(pid).map(|p| {
                        processes.insert(pid, (p.0.clone(), p.1, now));
                        (p.0, p.1)
                    })
                });
            if let Some((app, started)) = proc_info {
                let office_due = OfficeReader::is_candidate_process(&app)
                    && !excludes(&state, &app)
                    && (urgent
                        || focus_changed
                        || last_office_read == 0
                        || (typing && now.saturating_sub(last_office_read) >= 180)
                        || now.saturating_sub(last_office_read) >= 1500);
                if office_due {
                    last_office_read = now;
                    if let Some(snap) = office.read_foreground(window, pid, started, &app) {
                        packet_fb.suppress(window);
                        if office_window == window
                            && !office_key.is_empty()
                            && office_key != snap.field.key
                        {
                            if let Some((prev_s, _, _)) = sessions.get_mut(&office_key) {
                                prev_s.break_group();
                            }
                        }
                        office_window = window;
                        office_key = snap.field.key.clone();
                        let is_new = !sessions.contains_key(&snap.field.key);
                        if is_new {
                            if sessions.len() >= MAX_ACTIVE_SESSIONS {
                                if let Some(k) = sessions
                                    .iter()
                                    .min_by_key(|(_, v)| v.1)
                                    .map(|(k, _)| k.clone())
                                {
                                    sessions.remove(&k);
                                }
                            }
                            sessions
                                .insert(snap.field.key.clone(), (Session::new(&snap.text), now, 0));
                            state.lock().unwrap().engine.baseline(
                                &snap.field,
                                &snap.text,
                                core::now(),
                            );
                            if !snap.text.is_empty() {
                                let _ = state.save_tx.try_send(());
                            }
                        }
                        let (session, used, revision) = sessions.get_mut(&snap.field.key).unwrap();
                        session_revision += 1;
                        (*used, *revision) = (now, session_revision);
                        let out = session.observe_with_typing(&snap.text, false, now, false);
                        let (should_flush, changed) = {
                            let mut s = state.lock().unwrap();
                            let before = s.engine.store.revision;
                            let immediate =
                                s.engine.apply_observation(&snap.field, out, core::now());
                            s.reads += 1;
                            (s.last_window, s.last_pid, s.last_key) =
                                (window, pid, snap.field.key.clone());
                            if !s.error && !s.locked {
                                s.status = "正在记录".into();
                            }
                            (
                                immediate || (s.locked && !s.engine.store.chains.is_empty()),
                                before != s.engine.store.revision,
                            )
                        };
                        if should_flush {
                            flush(&state, &signals);
                        } else if changed {
                            let _ = state.save_tx.try_send(());
                        }
                    }
                }
            }
        }
        if now.saturating_sub(last_maintenance) >= 60_000 {
            {
                let _storage = state.storage.lock().unwrap();
                {
                    let mut s = state.lock().unwrap();
                    if !s.locked {
                        let (days, count) = (s.settings.max_days, s.settings.max_records);
                        s.engine.prune(days, count, core::now());
                    }
                }
                if flush_serialized(&state) {
                    gc_images_serialized(&state);
                }
            }
            last_maintenance = now;
        }
    }
    packet_fb.commit(&state, &signals);
    flush(&state, &signals);
}

pub(crate) fn copy_paste_text(
    pending: &[DepartedObservation],
    signals: &Signals,
    pid: u32,
    text: &str,
    copy: impl FnOnce(&str) -> Result<(), String>,
) -> bool {
    if let Err(error) = copy(text) {
        signals.emit(UiEvent::Notice(format!("复制失败：{error}")));
        return false;
    }
    if in_flight_departed(pending, pid).is_some() {
        signals.emit(UiEvent::Notice("程序无响应 · 已复制".into()));
        return false;
    }
    true
}

pub(crate) fn copy_blocked_undo(
    state: &Arc<SharedState>,
    signals: &Signals,
    sessions: &Sessions,
    pending: &[DepartedObservation],
    window: isize,
    native_focus_matches: impl FnOnce(&Target) -> bool,
    copy: impl FnOnce(&str) -> Result<(), String>,
) -> bool {
    let Some(read) = in_flight_departed(pending, d::pid(window)) else {
        return false;
    };
    let target = &read.target;
    let allowed = {
        let s = state.lock().unwrap();
        s.enabled && !s.settings.excludes_process(&target.field.app)
    };
    let step = sessions
        .get(&target.key)
        .and_then(|(session, _, revision)| {
            (allowed
                && *revision == read.session_revision
                && session.exact
                && !session.composing
                && target.window == window
                && target.same_window_instance()
                && native_focus_matches(target)
                && !target.is_protected_field())
            .then(|| session.undo.peek(&session.current))?
        });
    let message = match step {
        Some(step) => copy(&step.before).map_or_else(
            |e| format!("复制失败：{e}"),
            |()| "上次确认前原文已复制".into(),
        ),
        None => "程序无响应 · 未执行撤销".into(),
    };
    signals.emit(UiEvent::Notice(message));
    true
}

fn undo_target(
    state: &Arc<SharedState>,
    signals: &Signals,
    uia: &Uia,
    target: &Option<Target>,
    sessions: &mut Sessions,
    pending: &[DepartedObservation],
    window: isize,
) {
    let emit = |msg: &str| signals.emit(UiEvent::Notice(msg.into()));
    let native_matches = |target: &Target| {
        let focus = capture_focus(signals);
        focus.0 == window
            && target.matches_native_edit_focus(focus.1)
            && capture_focus(signals) == focus
    };
    if copy_blocked_undo(
        state,
        signals,
        sessions,
        pending,
        window,
        native_matches,
        d::copy,
    ) {
        return;
    }
    let Some(t) = target.as_ref().filter(|t| t.window == window) else {
        return emit("当前输入框尚未覆盖，无法撤销");
    };
    if excludes(state, &t.field.app) {
        return emit("目标程序未开启记录，未执行撤销");
    }
    let Some((s, _, _)) = sessions.get_mut(&t.key) else {
        return emit("当前输入框没有可用撤销步骤");
    };
    if s.composing || !uia.same_focus(t) {
        return emit("输入焦点已变化，未执行撤销");
    }
    let Some((actual, composing)) = uia.read_current(t) else {
        return emit("当前正文不可读，未执行撤销");
    };
    if composing {
        return;
    }
    let Some(step) = s.undo.peek(&actual) else {
        if actual != s.current {
            s.prime(&actual, false);
        }
        return emit("没有匹配当前正文的撤销步骤");
    };
    if !uia.restore(t, &actual, &step.before) {
        return emit("未能写回，未消耗撤销步骤");
    }
    let (until, mut result) = (Instant::now() + Duration::from_millis(500), None);
    while Instant::now() < until {
        thread::sleep(Duration::from_millis(20));
        if let Some((value, false)) = uia.read_current(t).filter(|(v, _)| v != &actual) {
            result = Some(value);
            break;
        }
    }
    let Some(result) = result else {
        return emit("尚未确认撤销结果");
    };
    let undo = std::mem::take(&mut s.undo);
    let out = s.observe(&result, false, d::millis());
    s.undo = undo;
    if result == step.before {
        s.undo.complete(&step, &result);
        emit("已撤销一步");
    } else {
        s.prime(&result, false);
        emit(if t.direct() {
            "回写结果不同，已重建基准"
        } else {
            "已使用应用原生撤销，分组可能不同"
        });
    }
    state
        .lock()
        .unwrap()
        .engine
        .apply_observation(&t.field, out, core::now());
    flush(state, signals);
}

fn seed(engine: &mut Engine) {
    let at = core::now();
    for (app, text, kind, minutes) in [
        ("Notepad", "把刚才删掉的那段文字找回来。", 5, 2),
        ("msedge", "明天下午三点，讨论界面与后端的分工。", 6, 8),
        ("Notepad", "原文留在本机，随时可以重新领回。", 7, 22),
        ("Notepad", "黄色状态条、米白票据、统一的搜索与筛选。", 5, 35),
        ("explorer", "评审资料放在项目文件夹，下午一起核对。", 5, 48),
        (
            "powershell",
            "先保存原文，再确认恢复到正确的输入框。",
            5,
            70,
        ),
    ] {
        let f = core::Field {
            key: format!("demo:{app}"),
            app: app.into(),
            title: "合成演示内容".into(),
            label: String::new(),
        };
        let input = core::session::Input {
            episode: core::id(),
            text: text.into(),
            before: String::new(),
            after: String::new(),
        };
        engine.input(&f, &input, kind, at - minutes * 60 * 10_000_000);
    }
    engine.record_clipboard(
        "https://doc.rust-lang.org/std/ — 合成剪贴板链接记录",
        "msedge · Rust 标准库文档",
        at - 4 * 60 * 10_000_000,
    );
}

#[cfg(test)]
#[path = "backend_storage_tests.rs"]
mod storage_tests;

#[cfg(test)]
mod scheduling_tests {
    use super::*;

    #[test]
    fn unlocking_restores_favorites_without_waiting_for_another_edit() {
        let dir = std::env::temp_dir().join(format!("globalundo-reopen-{}", core::id()));
        let backend = Backend::start(dir.clone(), true, None).unwrap();
        backend.clear_demo();
        backend.command(Command::SaveFavorite {
            formats: None,
            text: "测试提示".into(),
            app: "剪贴板".into(),
            category: "提示词".into(),
        });
        let mut vault = core::vault::PasswordVault::create(
            &dir,
            "test",
            backend
                .state
                .lock()
                .unwrap()
                .engine
                .store
                .chains
                .values()
                .map(|c| (**c).clone()),
            core::vault::KdfParams {
                m_cost_kib: 64,
                t_cost: 1,
                p_cost: 1,
            },
            0,
            0,
        )
        .unwrap();
        vault.lock().unwrap();
        {
            let mut s = backend.state.lock().unwrap();
            s.vault = Some(vault);
            s.vault_configured = true;
            s.locked = true;
            s.engine = Engine::new(Store::in_memory(Default::default()));
        }
        publish_history(&backend.state);
        assert!(backend.state.lock().unwrap().history.items.is_empty());
        backend.command(Command::UnlockVault("test".into()));
        let (_, history) = backend.state.lock().unwrap().history();
        assert_eq!(history.saved.len(), 1);
        assert_eq!(history.saved[0].category.as_str(), "提示词");
        drop(backend);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn focus_probe_rechecks_transient_failures_once_without_polling() {
        use ProbeIssue::*;
        for issue in [
            FocusUnavailable,
            WindowUnverified,
            RuntimeMissing,
            PasswordQueryFailed,
        ] {
            let mut r = ReadRecovery::default();
            let (category, _) = r.after_skip(100, issue, FocusKind::Editor, false, false);
            assert_eq!(
                (category, r.due, r.skipped),
                ("uia_skipped", Some(500), Some(issue))
            );
            assert!(!r.take_due(499) && r.take_due(500));
            r.after_skip(510, issue, FocusKind::Editor, true, false);
            assert_eq!((r.attempts, r.due), (1, None));
        }
        for (issue, slow) in [
            (FocusTimeout, false),
            (PasswordUnsupported, false),
            (PasswordQueryFailed, true),
        ] {
            let mut r = ReadRecovery::default();
            r.after_skip(100, issue, FocusKind::Editor, false, slow);
            assert_eq!(r.due, None);
        }
        // Actual input still gets the existing two revalidations.
        let mut r = ReadRecovery::default();
        r.after_skip(100, PasswordUnsupported, FocusKind::Editor, true, false);
        assert!(r.take_due(500));
        r.after_skip(510, PasswordUnsupported, FocusKind::Editor, true, false);
        assert!(r.take_due(1710));
        r.after_skip(1720, PasswordUnsupported, FocusKind::Editor, true, false);
        assert_eq!(r.due, None);
    }

    #[test]
    fn focus_probe_cancels_retries_on_protection_navigation_or_focus_change() {
        use ProbeIssue::*;
        for (issue, control, category) in [
            (Protected, FocusKind::Navigation, "uia_protected"),
            (ProtectedControl, FocusKind::Unknown, "uia_protected"),
            (FocusChanged, FocusKind::Editor, "uia_focus_changed"),
            (PasswordUnsupported, FocusKind::Navigation, "uia_navigation"),
        ] {
            let mut r = ReadRecovery::default();
            r.after_skip(1, FocusUnavailable, FocusKind::Unknown, false, false);
            assert_eq!(r.after_skip(100, issue, control, true, false).0, category);
            assert_eq!((r.due, r.skipped), (None, None));
            assert!(!r.take_due(500));
        }
    }

    #[test]
    fn recovery_retries_without_new_keys_and_stops_after_two_probes() {
        let mut retry = ReadRecovery::default();
        retry.schedule(10);
        retry.schedule(350);
        assert!(!retry.take_due(409));
        assert!(retry.take_due(410));
        assert!(!retry.take_due(411));
        retry.schedule(450);
        assert!(!retry.take_due(1649));
        assert!(retry.take_due(1650));
        retry.schedule(1700);
        assert!(retry.due.is_none());
    }

    #[test]
    fn pending_content_waits_and_survives_failed_read() {
        let mut reads = ContentRead::default();
        reads.finish(1, 100, true);
        assert_eq!(
            (
                reads.pending_at(2, None, 0),
                capture_wait(true, 105, 0, None, reads.pending_at(2, None, 0))
            ),
            (Some(220), 115)
        );
        reads.finish(2, 220, false);
        assert_eq!(reads.pending_at(2, None, 0), Some(1220));
        reads.finish(2, 1220, true);
        assert_eq!(
            (reads.pending_at(2, None, 0), reads.pending_at(3, None, 0)),
            (None, Some(1340))
        );
    }

    #[test]
    fn final_value_after_a_burst_can_be_read_before_a_quick_clear() {
        let mut reads = ContentRead::default();
        reads.finish(1, 1000, true);
        assert_eq!(reads.pending_at(1, None, 1000), None);
        assert_eq!(reads.pending_at(2, None, 995), Some(1120));
        assert_eq!(reads.pending_at(2, None, 1003), Some(1040));
        let due = reads.pending_at(3, None, 1020);
        assert_eq!(due, Some(1045));
        assert_eq!(capture_wait(true, 1020, 0, None, due), 25);
        assert_eq!(capture_wait(true, 1020, 95, None, due), 95);
        assert_eq!(reads.pending_at(4, None, 1110), Some(1120));
        assert_eq!(reads.pending_at(4, Some(1180), 1110), Some(1180));
        reads.finish(3, 1045, false);
        assert_eq!(reads.pending_at(4, None, 1050), Some(2045));
        reads.finish(4, 2045, true);
        assert_eq!(reads.pending_at(4, None, 1050), None);
    }

    #[test]
    fn slow_typing_defers_content_without_polling_or_starving() {
        let mut reads = ContentRead::default();
        reads.finish(1, 1000, true);
        let due = reads.pending_at(2, Some(1180), 0);
        assert_eq!(
            (
                due,
                capture_wait(true, 1040, 0, None, due),
                reads.pending_at(2, Some(2500), 0)
            ),
            (Some(1180), 140, Some(2200))
        );
    }

    #[test]
    fn paused_state_does_not_poll_due_key_or_content() {
        assert_eq!(capture_wait(false, 1000, 0, Some(100), Some(900)), 1000);
    }

    #[test]
    fn departed_workers_are_bounded_per_process_and_globally() {
        assert_eq!(departed_worker_limit(11, [].into_iter()), None);
        assert_eq!(
            departed_worker_limit(11, [11].into_iter()),
            Some(DepartedWorkerLimit::SameProcess)
        );
        assert_eq!(departed_worker_limit(12, [11].into_iter()), None);
        assert_eq!(
            departed_worker_limit(13, [11, 12].into_iter()),
            Some(DepartedWorkerLimit::Full)
        );
        assert_eq!(
            departed_worker_limit(12, [11, 12].into_iter()),
            Some(DepartedWorkerLimit::SameProcess)
        );
        assert_eq!(departed_worker_limit(13, [12].into_iter()), None);
    }

    #[test]
    fn departed_result_requires_an_unexpired_focus_and_session() {
        let (orig, ok) = ((21, 22, 23), Duration::from_secs(5));
        assert!(departed_result_current(ok, false, orig, orig, 1, 1));
        assert!(!departed_result_current(
            DEPARTED_OBSERVATION_LIMIT,
            false,
            orig,
            orig,
            1,
            1
        ));
        assert!(!departed_result_current(ok, true, orig, orig, 1, 1));
        for moved in [(24, 22, 23), (21, 24, 23), (21, 22, 24)] {
            assert!(!departed_result_current(ok, false, orig, moved, 1, 1));
        }
        assert!(!departed_result_current(ok, false, orig, orig, 1, 2));
    }

    #[test]
    fn budget_does_not_pause_normal_electron_or_wechat_latency() {
        let mut budget = Budget::default();
        for cost in [40, 48, 154, 400, 799] {
            assert!(!budget.record(100, cost, 1000));
            assert!(budget.ready(100, 1000));
            assert_eq!(budget.wait(100, 1000), 0);
        }
        assert!(budget.record(100, 850, 2000));
        assert_eq!(budget.wait(100, 2000), 500);
        assert!(!budget.record(100, 120, 2600));
        assert!(budget.ready(100, 2600));
    }

    #[test]
    fn packet_fallback_purges_leaked_episode_and_stays_suppressed_on_protected_control() {
        let dir = std::env::temp_dir().join(format!("globalundo-pkt-purge-{}", core::id()));
        let backend = Backend::start(dir.clone(), true, None).unwrap();
        backend.clear_demo();

        let mut fb = PacketFallback {
            window: 0x1234,
            pid: 999,
            started: 42,
            app: "msedge".into(),
            title: "Login".into(),
            ..Default::default()
        };
        fb.units.extend("EDGE_PWD_SECRET_2026".encode_utf16());
        fb.sync_live(&backend.state, 100);
        assert_eq!(backend.state.lock().unwrap().engine.store.chains.len(), 1);

        // Once UIA confirms the focused control is Protected, purge_and_suppress must erase
        // the uncommitted episode and block any further VK_PACKET writes on that window.
        fb.purge_and_suppress(0x1234, &backend.state);
        assert!(fb.suppressed);
        assert!(backend.state.lock().unwrap().engine.store.chains.is_empty());

        fb.units.extend("MORE_SECRET".encode_utf16());
        fb.sync_live(&backend.state, 120);
        assert!(backend.state.lock().unwrap().engine.store.chains.is_empty());

        // Returning to a non-UIA non-protected control on the same window unsuppresses cleanly.
        fb.unsuppress(0x1234);
        assert!(!fb.suppressed);
        fb.units.clear();
        fb.units.extend("普通无接口文本".encode_utf16());
        fb.sync_live(&backend.state, 200);
        assert_eq!(backend.state.lock().unwrap().engine.store.chains.len(), 1);

        drop(backend);
        let _ = std::fs::remove_dir_all(dir);
    }
}
