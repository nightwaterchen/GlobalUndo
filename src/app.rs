//! Pure-Rust GlobalUndo UI controller with keyboard shortcuts, clipboard image
//! thumbnails/paste/drag/favorites, zero-focus-loss target restoration, and headless testability.
mod data;
mod dialog;
mod operations;
mod preferences;
mod search;
mod selection;
#[cfg(test)]
mod workflow_tests;
use crate::win_host::{host_in_size_move, WinHost, WinHostHandle, WM_APP_WAKE};
use global_undo::{
    backend::{Backend, Command, History, SharedState},
    core::{self, ranking, ImageMeta, Item},
    native_ui::{
        d2d::NativeCanvas, layout, theme, AppOption, CategoryOption, HoverTipState, LogicalRect,
        MainHit, MainState, MenuHit, MenuItemRow, MenuState, RecordRow, RgbaImage,
    },
    platform::{
        desktop as d, export, icons,
        signals::UiEvent,
        tracker::{self, ExternalTarget},
    },
    settings::{sanitize_category_name, PopupPosition, Widget, DEFAULT_FAVORITE_CATEGORY},
};
use std::{
    borrow::Cow,
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc, Arc,
    },
    time::{Duration, Instant},
};
use unicode_segmentation::UnicodeSegmentation;
use windows::Win32::{
    Foundation::{LPARAM, POINT, RECT, WPARAM},
    UI::{
        Input::KeyboardAndMouse::{
            GetDoubleClickTime, GetKeyboardState, MapVirtualKeyW, ToUnicode, MAPVK_VK_TO_VSC,
            VK_BACK, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F3, VK_HOME, VK_LEFT, VK_NEXT,
            VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_UP,
        },
        WindowsAndMessaging::PostMessageW,
    },
};

const MENU_LIMITS: [usize; 4] = [1000, 5000, 10000, 20000];
const MENU_AUTO_LOCKS: [(u32, &str); 4] = [
    (0, "关闭窗口即自动锁定"),
    (5, "静默 5 分钟自动锁定"),
    (15, "静默 15 分钟自动锁定"),
    (30, "静默 30 分钟自动锁定"),
];
const MENU_POSITIONS: [PopupPosition; 3] = [
    PopupPosition::Previous,
    PopupPosition::Cursor,
    PopupPosition::Caret,
];
const MAX_THUMBNAIL_CACHE: usize = 128;
pub(crate) const TEAR_ANIM_DURATION: Duration = Duration::from_millis(360);
const FAST_TEAR_ANIM_DURATION: Duration = Duration::from_millis(220);
const CLOSING_AFTER_TEAR_DELAY: Duration = Duration::from_millis(260);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditKind {
    Search,
    Category,
    VaultPass1,
    VaultPass2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerBtn {
    Left,
    Right,
}

pub enum ModalDragJob {
    Text {
        item: Arc<Item>,
        payload: String,
    },
    Image {
        item: Arc<Item>,
        png: Vec<u8>,
        sha256: String,
        source_path: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuKind {
    Settings,
    Ticket(String),
    Category(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubmenuKind {
    PopupPosition,
    Limit,
    Vault,
    ClearConfirm,
    FavCategory,
    Data,
    Tools,
    PasteOptions,
    TicketTools,
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PasteAction {
    pub key: String,
    pub chain_id: String,
    pub text: String,
    pub image_sha256: Option<String>,
    pub source_path: Option<String>,
    pub plain_text_only: bool,
    pub bump_order: bool,
}

#[derive(Clone)]
enum DisplayRow {
    Heading { key: String, title: String },
    Ticket(TicketRow),
}

#[derive(Clone)]
struct TicketRow {
    key_override: Option<String>,
    order_index: usize,
    item: Arc<Item>,
    reason: String,
    icon: RgbaImage,
    recent: bool,
    hero: bool,
    expanded: bool,
    selected: bool,
    claimed: bool,
    tear_progress: f32,
    show_uses: bool,
}

impl TicketRow {
    fn key(&self) -> &str {
        self.key_override
            .as_deref()
            .unwrap_or(self.item.snapshot.id.as_str())
    }
}

struct CachedPreview {
    snapshot: core::SharedSnapshot,
    reason: String,
    pinned: bool,
    use_count: u32,
    row: RecordRow,
}

#[derive(Default)]
pub(crate) struct RecordModel {
    rows: Vec<DisplayRow>,
    ys: Vec<(f32, f32)>,
    pub(crate) range: (usize, usize),
    viewport: (f32, f32),
    previews: HashMap<String, CachedPreview>,
    preview_lines: u8,
}

impl RecordModel {
    fn compute_range(&self) -> (usize, usize) {
        let (top, h) = self.viewport;
        let h = if h <= 1.0 { 800.0 } else { h };
        let (lo, hi) = (top - 300.0, top + h + 300.0);
        let start = self.ys.partition_point(|&(y, hh)| y + hh < lo);
        let end = self.ys.partition_point(|&(y, _)| y <= hi).max(start);
        (start, end.min(self.rows.len()))
    }

    fn set_viewport(&mut self, top: f32, h: f32) -> bool {
        let next_vp = (top.max(0.0), h.max(0.0));
        self.viewport = next_vp;
        let r = self.compute_range();
        let changed = r != self.range;
        self.range = r;
        changed
    }

    fn replace(&mut self, rows: Vec<DisplayRow>, ys: Vec<(f32, f32)>) {
        self.rows = rows;
        self.ys = ys;
        self.range = self.compute_range();
    }

    fn clear(&mut self) {
        self.rows.clear();
        self.ys.clear();
        self.previews.clear();
        self.range = (0, 0);
    }

    fn select(&mut self, row_index: usize, selected: bool) {
        if let Some(DisplayRow::Ticket(t)) = self.rows.get_mut(row_index) {
            t.selected = selected;
        }
    }

    fn materialize_visible(&mut self, thumbnails: &mut Thumbnails) -> Vec<RecordRow> {
        let (s, e) = self.range;
        let end = e.min(self.rows.len());
        let mut out = Vec::with_capacity(end.saturating_sub(s));
        for idx in s..end {
            if let Some(mut r) = self.build_row(idx, thumbnails) {
                r.y_px = self.ys.get(idx).map_or(0.0, |p| p.0);
                out.push(r);
            }
        }
        out
    }

    #[cfg(test)]
    pub(crate) fn full_row(
        &mut self,
        index: usize,
        thumbnails: &mut Thumbnails,
    ) -> Option<RecordRow> {
        let mut r = self.build_row(index, thumbnails)?;
        r.y_px = self.ys.get(index).map_or(0.0, |p| p.0);
        Some(r)
    }

    fn build_row(&mut self, index: usize, thumbnails: &mut Thumbnails) -> Option<RecordRow> {
        match self.rows.get(index)? {
            DisplayRow::Heading { key, title } => Some(RecordRow {
                key: key.clone(),
                body: title.clone(),
                header: true,
                ..Default::default()
            }),
            DisplayRow::Ticket(t) => {
                let key = t.key();
                if self.previews.len() >= 512 && !self.previews.contains_key(key) {
                    self.previews.clear();
                }
                let cached = self
                    .previews
                    .entry(key.to_string())
                    .or_insert_with(|| build_preview(key, &t.item, &t.reason));
                if cached.snapshot != t.item.snapshot
                    || cached.reason != t.reason
                    || cached.pinned != t.item.pinned
                    || cached.use_count != t.item.use_count
                {
                    *cached = build_preview(key, &t.item, &t.reason);
                }
                let mut row = cached.row.clone();
                if t.expanded {
                    row.body = if t.item.snapshot.kind == core::KIND_TYPO {
                        cached.row.tooltip.clone()
                    } else if !t.item.snapshot.text.is_empty()
                        && t.item.snapshot.text.trim().is_empty()
                    {
                        cached.row.body.clone()
                    } else {
                        t.item.snapshot.text.to_string()
                    };
                }
                row.hero = t.hero;
                row.recent = t.recent;
                row.claimed = t.claimed;
                row.tear_progress = t.tear_progress;
                row.saved = t.item.pinned;
                row.expanded = t.expanded;
                row.selected = t.selected;
                row.preview_lines = self.preview_lines;
                row.count = ranking::visible_count(&t.item) as i32;
                row.use_count = t.item.use_count as i32;
                row.show_uses = t.show_uses;
                row.icon = t.icon.clone();
                row.shortcut_badge = shortcut_badge_for_index(t.order_index);
                if let Some(im) = t.item.snapshot.image.as_ref() {
                    row.is_image = true;
                    row.image_badge = format_image_badge(im);
                    if !t.item.snapshot.label.is_empty() {
                        row.image_badge =
                            format!("{} · {}", t.item.snapshot.label, row.image_badge);
                    }
                    if t.item.snapshot.sticky_at > 0 {
                        row.image_badge = format!("置顶 · {}", row.image_badge);
                    }
                    let dim = if t.expanded { 640 } else { 240 };
                    row.thumbnail = thumbnails.get_or_request(&im.sha256, dim);
                }
                Some(row)
            }
        }
    }
}

fn shortcut_badge_for_index(order_index: usize) -> String {
    match order_index {
        0..=8 => (order_index + 1).to_string(),
        9 => "0".into(),
        _ => String::new(),
    }
}

pub fn format_image_badge(im: &ImageMeta) -> String {
    let fmt = if im.format.trim().is_empty() {
        "PNG".to_owned()
    } else {
        im.format.trim().to_ascii_uppercase()
    };
    if !im.source_path.trim().is_empty() {
        let name = Path::new(&im.source_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .trim();
        if !name.is_empty() {
            return format!("{}×{} · 文件 · {name}", im.width, im.height);
        }
    }
    format!("{}×{} · {fmt}", im.width, im.height)
}

#[derive(Default)]
pub(crate) struct View {
    pub(crate) items: HashMap<String, Arc<Item>>,
    // 分组展示用整稿；编辑原件和批量操作沿用折叠前被选中的那张票据。
    action_targets: HashMap<String, Arc<Item>>,
    pub(crate) order: Vec<String>,
    pub(crate) selected: Option<String>,
    pub(crate) marked: HashSet<String>,
    range_start: Option<String>,
    pub(crate) selected_index: Option<usize>,
    pub(crate) expanded: HashSet<String>,
    pub(crate) piles: HashSet<String>,
    pub(crate) shown: bool,
    cache_key: (u64, i64, bool, String, String, bool, String, String),
    pub(crate) model: RecordModel,
    pub(crate) row_positions: Vec<(usize, f32, f32)>,
    pub(crate) search_debounce_pending: bool,
}

impl View {
    fn action_target(&self, key: &str) -> Option<&Arc<Item>> {
        self.action_targets.get(key).or_else(|| self.items.get(key))
    }

    #[allow(clippy::too_many_arguments)]
    fn add_row(
        &mut self,
        icon: &RgbaImage,
        claimed: &HashSet<String>,
        tear_for: &impl Fn(&str) -> f32,
        rows: &mut Vec<DisplayRow>,
        item: Arc<Item>,
        recent: bool,
        reason: &str,
        key: Option<String>,
        hero: bool,
        show_uses: bool,
    ) {
        let key_override = key.clone();
        let resolved_key = key.unwrap_or_else(|| item.snapshot.id.clone());
        let expanded = self.expanded.contains(&resolved_key);
        let order_index = self.order.len();
        let is_claimed = claimed.contains(&item.snapshot.id);
        let tear_progress = if is_claimed {
            tear_for(&item.snapshot.id)
        } else {
            0.0
        };
        rows.push(DisplayRow::Ticket(TicketRow {
            key_override,
            order_index,
            item: item.clone(),
            reason: reason.to_owned(),
            icon: icon.clone(),
            recent,
            hero,
            expanded,
            selected: if self.marked.is_empty() {
                self.selected.as_ref() == Some(&resolved_key)
            } else {
                self.marked.contains(&resolved_key)
            },
            claimed: is_claimed,
            tear_progress,
            show_uses,
        }));
        let members = if expanded {
            ranking::visible_members(&item)
                .into_iter()
                .filter(|m| m.snapshot.id != resolved_key)
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        self.order.push(resolved_key.clone());
        self.items.insert(resolved_key, item);
        for mut m in members {
            m.members.clear();
            self.add_row(
                icon,
                claimed,
                tear_for,
                rows,
                Arc::new(m),
                false,
                "",
                None,
                false,
                show_uses,
            );
        }
    }
}

struct Icons {
    requests: mpsc::Sender<(String, String)>,
    results: mpsc::Receiver<(String, Option<RgbaImage>)>,
    entries: HashMap<String, (RgbaImage, bool, Option<Instant>)>,
}

impl Icons {
    fn new(dir: PathBuf, waker: Option<Arc<dyn Fn() + Send + Sync>>) -> Self {
        let ((requests, jobs), (finished, results)) = (
            mpsc::channel::<(String, String)>(),
            mpsc::channel::<(String, Option<RgbaImage>)>(),
        );
        std::thread::Builder::new()
            .name("GlobalUndo Icons".into())
            .spawn(move || {
                for (key, app) in jobs {
                    let img = if let Some(path) = icons::cached_path(&dir, &app) {
                        std::fs::read(&path)
                            .ok()
                            .and_then(|bytes| d::decode_png_rgba(&bytes, 64).ok())
                            .map(|(w, h, rgba)| RgbaImage::from_rgba8(w, h, &rgba))
                            .filter(|im| !im.is_empty())
                    } else if let Some(p) = icons::app_icon(&app) {
                        let _ = icons::save(&dir, &app, &p);
                        let im = RgbaImage::from_rgba8(p.size, p.size, &p.rgba);
                        (!im.is_empty()).then_some(im)
                    } else {
                        None
                    };
                    if finished.send((key, img)).is_err() {
                        break;
                    }
                    if let Some(ref wake) = waker {
                        wake();
                    }
                }
            })
            .ok();
        Self {
            requests,
            results,
            entries: HashMap::new(),
        }
    }

    fn poll(&mut self) -> bool {
        let mut changed = false;
        for (key, img) in self.results.try_iter() {
            let resolved = img.is_some();
            changed |= resolved;
            self.entries.insert(
                key,
                (img.unwrap_or_default(), resolved, Some(Instant::now())),
            );
        }
        changed
    }

    fn get(&mut self, app: &str) -> RgbaImage {
        let key = core::process_key(app);
        if let Some((image, resolved, done)) = self.entries.get(&key) {
            if *resolved || done.is_none_or(|at| at.elapsed() < Duration::from_secs(60)) {
                return image.clone();
            }
        }
        let _ = self.requests.send((key.clone(), app.to_owned()));
        self.entries.insert(key, (RgbaImage::empty(), false, None));
        RgbaImage::empty()
    }
}

pub(crate) struct Thumbnails {
    requests: mpsc::Sender<(String, String, u32, u64)>,
    results: mpsc::Receiver<(String, u64, Option<RgbaImage>)>,
    entries: HashMap<String, RgbaImage>,
    order: VecDeque<String>,
    in_flight: HashSet<String>,
    generation: u64,
}

impl Thumbnails {
    fn new(shared: Arc<SharedState>, waker: Option<Arc<dyn Fn() + Send + Sync>>) -> Self {
        let ((requests, jobs), (finished, results)) = (
            mpsc::channel::<(String, String, u32, u64)>(),
            mpsc::channel::<(String, u64, Option<RgbaImage>)>(),
        );
        std::thread::Builder::new()
            .name("GlobalUndo Thumbnails".into())
            .spawn(move || {
                for (cache_key, sha256, max_dim, gen_id) in jobs {
                    let decoded = shared
                        .load_image(&sha256)
                        .ok()
                        .and_then(|png| d::decode_png_rgba(&png, max_dim).ok())
                        .map(|(w, h, rgba)| RgbaImage::from_rgba8(w, h, &rgba))
                        .filter(|im| !im.is_empty());
                    if finished.send((cache_key, gen_id, decoded)).is_err() {
                        break;
                    }
                    if let Some(ref wake) = waker {
                        wake();
                    }
                }
            })
            .ok();
        Self {
            requests,
            results,
            entries: HashMap::new(),
            order: VecDeque::new(),
            in_flight: HashSet::new(),
            generation: 1,
        }
    }

    pub(crate) fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.entries.clear();
        self.order.clear();
        self.in_flight.clear();
        while self.results.try_recv().is_ok() {}
    }

    #[cfg(test)]
    pub(crate) fn cached_count(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn has_in_flight(&self) -> bool {
        !self.in_flight.is_empty()
    }

    pub(crate) fn poll(&mut self) -> bool {
        let mut changed = false;
        for (cache_key, gen_id, img) in self.results.try_iter() {
            if gen_id != self.generation {
                continue;
            }
            self.in_flight.remove(&cache_key);
            if let Some(image) = img {
                if !self.entries.contains_key(&cache_key) {
                    while self.entries.len() >= MAX_THUMBNAIL_CACHE {
                        if let Some(oldest) = self.order.pop_front() {
                            self.entries.remove(&oldest);
                        } else {
                            break;
                        }
                    }
                    self.order.push_back(cache_key.clone());
                }
                self.entries.insert(cache_key, image);
                changed = true;
            }
        }
        changed
    }

    fn get_or_request(&mut self, sha256: &str, max_dim: u32) -> RgbaImage {
        if sha256.is_empty() {
            return RgbaImage::empty();
        }
        let cache_key = format!("{sha256}:{max_dim}");
        if let Some(existing) = self.entries.get(&cache_key) {
            return existing.clone();
        }
        if !self.in_flight.contains(&cache_key) {
            self.in_flight.insert(cache_key.clone());
            let _ = self
                .requests
                .send((cache_key, sha256.to_owned(), max_dim, self.generation));
        }
        if max_dim > 240 {
            if let Some(small) = self.entries.get(&format!("{sha256}:240")) {
                return small.clone();
            }
        }
        RgbaImage::empty()
    }
}

#[derive(Default)]
struct ClipboardWindows {
    names: HashSet<String>,
    processes: HashMap<u32, Option<String>>,
    cached_rects: Vec<RECT>,
    process_scan: Option<Instant>,
    last_scan: Option<(Instant, isize)>,
}

impl ClipboardWindows {
    fn scan(&mut self, foreground: isize, force: bool) -> &[RECT] {
        if !force
            && self.last_scan.is_some_and(|(at, last)| {
                last == foreground && at.elapsed() < Duration::from_secs(1)
            })
        {
            return &self.cached_rects;
        }
        if self
            .process_scan
            .is_none_or(|at| at.elapsed() >= Duration::from_secs(30))
        {
            self.processes.clear();
            self.process_scan = Some(Instant::now());
        }
        self.last_scan = Some((Instant::now(), foreground));
        self.cached_rects.clear();
        if self.names.is_empty() {
            return &self.cached_rects;
        }
        use windows::Win32::{Foundation::*, UI::WindowsAndMessaging::*};
        unsafe extern "system" fn each(h: HWND, l: LPARAM) -> windows::core::BOOL {
            let data = &mut *(l.0 as *mut ClipboardWindows);
            if IsWindowVisible(h).as_bool() && !IsIconic(h).as_bool() {
                let mut cloaked = 0u32;
                let _ = windows::Win32::Graphics::Dwm::DwmGetWindowAttribute(
                    h,
                    windows::Win32::Graphics::Dwm::DWMWA_CLOAKED,
                    (&mut cloaked as *mut u32).cast(),
                    4,
                );
                let (win, pid) = (d::value(h), d::pid(d::value(h)));
                let key = if cloaked != 0 || pid == std::process::id() {
                    &None
                } else {
                    &*data
                        .processes
                        .entry(pid)
                        .or_insert_with(|| d::process(pid).map(|(n, _, _)| core::process_key(&n)))
                };
                if key.as_ref().is_some_and(|p| data.names.contains(p)) {
                    let r = d::rect(win);
                    if r.right - r.left >= 80 && r.bottom - r.top >= 60 {
                        data.cached_rects.push(r);
                    }
                }
            }
            windows::core::BOOL(1)
        }
        unsafe {
            let _ = EnumWindows(Some(each), LPARAM((self as *mut ClipboardWindows) as isize));
        }
        &self.cached_rects
    }
}

#[derive(Clone, Debug)]
pub(crate) struct OpError {
    pub(crate) message: String,
    pub(crate) shown_at: Option<Instant>,
}

fn is_error_or_blocked_notice(message: &str) -> bool {
    const MARKERS: &[&str] = &[
        "失败",
        "无法",
        "已变化",
        "受保护",
        "密码输入框",
        "未找到",
        "未能",
        "已取消",
        "请先解锁",
        "不可读",
        "跳过",
        "没有可收藏",
        "无响应",
        "未开启记录",
    ];
    MARKERS.iter().any(|m| message.contains(m))
}

pub struct App {
    pub backend: Backend,
    library: data::LibraryUi,
    pub state: MainState,
    pub menu_state: MenuState,
    pub submenu_state: MenuState,
    host: Option<WinHostHandle>,
    pub(crate) view: View,
    pub(crate) claimed: HashSet<String>,
    pub(crate) claim_anims: HashMap<String, Instant>,
    pub(crate) closing_after_tear: Option<Instant>,
    closing_defer_lock: bool,
    pub(crate) anim_timer_active: bool,
    target_ext: ExternalTarget,
    target_key: String,
    notice: Option<(String, Instant)>,
    pub(crate) op_error: Option<OpError>,
    pub(crate) demo: bool,
    pub(crate) headless: bool,
    pub(crate) headless_no_clipboard: bool,
    last_layout: Instant,
    clipboard_seen: bool,
    clipboards: ClipboardWindows,
    layout_dirty: bool,
    appearance: Option<(bool, bool)>,
    icons: Icons,
    pub(crate) thumbnails: Thumbnails,
    dragging: bool,
    drag_candidate: Option<(String, f32, f32)>,
    click_modifiers: (bool, bool),
    drag_triggered: bool,
    pending_drag: Option<ModalDragJob>,
    summoned: bool,
    manual_popup: bool,
    popup_activated: bool,
    summon_fg: isize,
    popup_size: (f32, f32),
    menu_size: (f32, f32),
    submenu_size: (f32, f32),
    placed_rect: Option<RECT>,
    user_moved: bool,
    shown_at: Instant,
    last_ui_active: Instant,
    last_stall_log: Option<Instant>,
    pub(crate) menu_open: Option<MenuKind>,
    pub(crate) submenu_open: Option<SubmenuKind>,
    menu_activated: bool,
    menu_rect: Option<RECT>,
    submenu_rect: Option<RECT>,
    menu_pointer: Option<POINT>,
    menu_scale: f32,
    menu_shown_at: Instant,
    pending_submenu: Option<(Option<SubmenuKind>, f32)>,
    clear_totals: (i32, i32),
    flip_started_at: Option<Instant>,
    flip_switched: bool,
    last_ticket_click: Option<(String, f32, f32, u64)>,
    pub(crate) double_click_ms: u64,
    pub(crate) synthetic_clock_ms: Option<u64>,
    #[cfg(test)]
    pub(crate) last_paste: Option<PasteAction>,
    pub(crate) paste_count: usize,
    pub(crate) drag_count: usize,
    wake_flag: Arc<AtomicBool>,
    #[cfg(test)]
    pub(crate) last_refresh_phases: [f64; 3],
}

pub fn start(
    dir: PathBuf,
    demo: bool,
    only: Option<u32>,
    silent: bool,
    exit_after: Option<u64>,
    snapshots: Option<PathBuf>,
    startup_warning: Option<String>,
) -> Result<(), String> {
    let icon_dir = dir.join("icons");
    let backend = Backend::start(dir, demo, only)?;
    let _trace = global_undo::metrics::TraceRegistration::start();
    let host = WinHost::new()?;
    struct HostDetachGuard(Rc<WinHost>);
    impl Drop for HostDetachGuard {
        fn drop(&mut self) {
            self.0.detach();
        }
    }
    let _host_guard = HostDetachGuard(host.clone());
    let main_hwnd = host.main_hwnd;
    let wake_queued = Arc::new(AtomicBool::new(false));
    let ui_waker: Arc<dyn Fn() + Send + Sync> = {
        let wq = wake_queued.clone();
        Arc::new(move || {
            if !wq.swap(true, std::sync::atomic::Ordering::AcqRel) {
                unsafe {
                    let _ =
                        PostMessageW(Some(d::hwnd(main_hwnd)), WM_APP_WAKE, WPARAM(0), LPARAM(0));
                }
            }
        })
    };
    {
        let waker_for_signals = ui_waker.clone();
        backend.signals.set_ui_waker(move || {
            waker_for_signals();
        });
    }

    let app = Rc::new(RefCell::new(App::new_with_host(
        backend,
        icon_dir,
        demo,
        Some(host.handle()),
        Some(ui_waker),
        wake_queued,
    )));
    host.attach_app(&app);

    {
        let mut a = app.borrow_mut();
        a.init_from_settings();
        if let Some(warning) = startup_warning {
            a.action_error(&warning);
        }
    }

    if let Some(ref snap_dir) = snapshots {
        if !demo {
            return Err("自动界面截图仅用于 --demo 合成数据".into());
        }
        {
            // Snapshot menus are rendered to memory. Never show or activate
            // actual host windows while generating the demonstration set.
            let mut a = app.borrow_mut();
            let host = a.host.take();
            a.headless = true;
            a.headless_no_clipboard = true;
            render_demo_snapshots(&mut a, snap_dir)?;
            a.headless = false;
            a.headless_no_clipboard = false;
            a.host = host;
        }
        if exit_after.is_none() {
            app.borrow_mut().backend.stop();
            return Ok(());
        }
    }

    if !silent {
        let _ = app.borrow_mut().show_window();
    }

    if let Some(ms) = exit_after {
        host.handle().schedule_exit_after(ms);
    }

    #[cfg(debug_assertions)]
    if let Some(target) = std::env::var("GLOBALUNDO_UI_TEST_TARGET")
        .ok()
        .and_then(|s| s.parse::<isize>().ok())
        .filter(|h| only.is_some_and(|p| d::pid(*h) == p))
    {
        let mut a = app.borrow_mut();
        a.summon(target, false);
        d::activate(main_hwnd);
    }

    if !demo && only.is_none() {
        let (s, g) = (
            app.borrow().backend.state.clone(),
            app.borrow().backend.signals.clone(),
        );
        std::thread::spawn(move || {
            let enabled = s.lock().unwrap().settings.start_with_windows;
            if let Err(e) = global_undo::platform::startup::apply(enabled) {
                g.emit(UiEvent::Notice(format!("开机启动设置失败：{e}")));
            }
        });
    }

    let watching = Arc::new(AtomicBool::new(true));
    let flag = watching.clone();
    let watchdog = std::thread::spawn(move || {
        while flag.load(Relaxed) {
            std::thread::park_timeout(Duration::from_millis(150));
            global_undo::metrics::watch_ui(d::millis());
        }
    });

    let loop_res = host.run_message_loop();
    watching.store(false, Relaxed);
    watchdog.thread().unpark();
    let _ = watchdog.join();
    loop_res?;

    app.borrow_mut().remember();
    app.borrow_mut().backend.stop();
    Ok(())
}

impl App {
    #[cfg(test)]
    pub fn new_headless(backend: Backend, icon_dir: PathBuf, demo: bool) -> Self {
        let mut app = Self::new_with_host(
            backend,
            icon_dir,
            demo,
            None,
            None,
            Arc::new(AtomicBool::new(false)),
        );
        app.headless = true;
        app.headless_no_clipboard = true;
        app.view.shown = true;
        app.init_from_settings();
        app.reset_and_refresh();
        app
    }

    pub(crate) fn new_with_host(
        backend: Backend,
        icon_dir: PathBuf,
        demo: bool,
        host: Option<WinHostHandle>,
        waker: Option<Arc<dyn Fn() + Send + Sync>>,
        wake_flag: Arc<AtomicBool>,
    ) -> Self {
        let names = backend
            .state
            .lock()
            .unwrap()
            .settings
            .clipboard_process_keys();
        let shared = backend.state.clone();
        let now = Instant::now();
        let dbl_ms = unsafe { GetDoubleClickTime() }.clamp(200, 1200) as u64;
        let wrapped_waker = waker;
        Self {
            backend,
            state: MainState::default(),
            menu_state: MenuState::default(),
            submenu_state: MenuState::default(),
            host,
            view: View::default(),
            library: data::LibraryUi::default(),
            claimed: HashSet::new(),
            claim_anims: HashMap::new(),
            closing_after_tear: None,
            closing_defer_lock: false,
            anim_timer_active: false,
            target_ext: ExternalTarget::default(),
            target_key: String::new(),
            notice: None,
            op_error: None,
            demo,
            headless: false,
            headless_no_clipboard: false,
            last_layout: now,
            clipboard_seen: false,
            clipboards: ClipboardWindows {
                names,
                ..Default::default()
            },
            layout_dirty: false,
            appearance: None,
            icons: Icons::new(icon_dir, wrapped_waker.clone()),
            thumbnails: Thumbnails::new(shared, wrapped_waker),
            dragging: false,
            drag_candidate: None,
            click_modifiers: (false, false),
            drag_triggered: false,
            pending_drag: None,
            summoned: false,
            manual_popup: false,
            popup_activated: false,
            summon_fg: 0,
            popup_size: (316.0, 424.0),
            menu_size: (224.0, 240.0),
            submenu_size: (220.0, 240.0),
            placed_rect: None,
            user_moved: false,
            shown_at: now,
            last_ui_active: now,
            last_stall_log: None,
            menu_open: None,
            submenu_open: None,
            menu_activated: false,
            menu_rect: None,
            submenu_rect: None,
            menu_pointer: None,
            menu_scale: 1.0,
            menu_shown_at: now,
            pending_submenu: None,
            clear_totals: (0, 0),
            flip_started_at: None,
            flip_switched: false,
            last_ticket_click: None,
            double_click_ms: dbl_ms,
            synthetic_clock_ms: None,
            #[cfg(test)]
            last_paste: None,
            paste_count: 0,
            drag_count: 0,
            wake_flag,
            #[cfg(test)]
            last_refresh_phases: [0.0; 3],
        }
    }

    pub fn init_from_settings(&mut self) {
        self.apply_preferences();
        let (settings, vault_configured, locked, enabled, status, error) = {
            let s = self.backend.state.lock().unwrap();
            (
                s.settings.clone(),
                s.vault_configured,
                s.locked,
                s.enabled,
                s.status.clone(),
                s.error,
            )
        };
        self.state.vault_configured = vault_configured;
        self.state.locked = locked;
        self.state.enabled = enabled;
        self.state.status = status;
        self.state.error = error;
        self.state.pinned = settings.widget.as_ref().is_some_and(|w| w.top_most);
        if let Some(w) = settings
            .widget
            .filter(|w| w.width >= 240 && w.height >= 240)
        {
            self.popup_size = (
                w.width.clamp(240, 520) as f32,
                w.height.clamp(240, 680) as f32,
            );
        } else if let Some(p) = settings.popup.filter(|p| p.width >= 240 && p.height >= 240) {
            self.popup_size = (
                p.width.clamp(240, 520) as f32,
                p.height.clamp(240, 680) as f32,
            );
        }
        if locked {
            self.thumbnails.clear();
        }
    }

    pub fn popup_size(&self) -> (f32, f32) {
        self.popup_size
    }

    pub fn set_popup_size(&mut self, w: f32, h: f32) {
        self.popup_size = (w.clamp(200.0, 800.0), h.clamp(200.0, 1200.0));
        self.clamp_strip_scroll();
        self.clamp_list_scroll();
        self.sync_visible_rows();
        self.invalidate_main();
    }

    pub fn menu_size(&self, is_submenu: bool) -> (f32, f32) {
        if is_submenu {
            self.submenu_size
        } else {
            self.menu_size
        }
    }

    pub fn logical_size_for_client(&self, client_phys: (u32, u32), scale: f32) -> (f32, f32) {
        let scale = scale.max(1.0);
        if client_phys.0 > 1 && client_phys.1 > 1 {
            (client_phys.0 as f32 / scale, client_phys.1 as f32 / scale)
        } else {
            self.popup_size
        }
    }

    pub fn has_open_menu(&self) -> bool {
        self.menu_open.is_some()
    }

    pub fn is_menu_activated(&self) -> bool {
        self.menu_activated
    }

    fn clock_ms(&self) -> u64 {
        self.synthetic_clock_ms.unwrap_or_else(d::millis)
    }

    fn main_hwnd(&self) -> isize {
        self.host.as_ref().map_or(0, |h| h.main_hwnd())
    }

    fn menu_hwnd(&self, is_submenu: bool) -> isize {
        self.host.as_ref().map_or(0, |h| h.menu_hwnd(is_submenu))
    }

    fn invalidate_main(&self) {
        if let Some(ref h) = self.host {
            h.invalidate_main();
        }
    }

    fn invalidate_menu(&self, is_submenu: bool) {
        if let Some(ref h) = self.host {
            h.invalidate_menu(is_submenu);
        }
    }

    pub(crate) fn ensure_anim_timer(&mut self) {
        self.anim_timer_active = true;
        if let Some(ref h) = self.host {
            h.set_anim_timer(true);
        }
    }

    fn stop_anim_timer(&mut self) {
        self.anim_timer_active = false;
        if let Some(ref h) = self.host {
            h.set_anim_timer(false);
        }
    }

    fn cancel_closing_after_tear(&mut self) -> bool {
        let was_closing = self.closing_after_tear.take().is_some();
        if let Some(ref h) = self.host {
            h.set_main_click_through(false);
        }
        was_closing
    }

    fn begin_closing_after_tear(&mut self, window: isize) {
        self.close_menus(false);
        self.backend.signals.popup_active_edit.store(false, Relaxed);
        self.set_edit_focus_visual(None);
        if let Some(ref h) = self.host {
            let own_fg = d::pid(d::foreground()) == std::process::id();
            h.blur_edits(true);
            if (own_fg || d::pid(d::foreground()) == std::process::id())
                && window != 0
                && d::valid(window)
            {
                let _ = d::activate(window);
            }
            h.set_clip_avoid_timer(false);
            h.set_main_click_through(true);
        }
        self.backend.signals.popup_window(0);
        self.backend.signals.menu_windows(0, 0);
        self.clear_hover_tip();
        self.closing_after_tear = Some(Instant::now() + CLOSING_AFTER_TEAR_DELAY);
    }

    fn sync_dismiss_hook(&self) {
        if self.headless {
            return;
        }
        let watch = if self.view.shown && !self.state.pinned && self.closing_after_tear.is_none() {
            self.main_hwnd()
        } else {
            0
        };
        let mh = if self.menu_open.is_some() {
            self.menu_hwnd(false)
        } else {
            0
        };
        let sh = if self.submenu_open.is_some() {
            self.menu_hwnd(true)
        } else {
            0
        };
        self.backend.signals.popup_window(watch);
        self.backend.signals.menu_windows(mh, sh);
        if let Some(ref h) = self.host {
            h.set_clip_avoid_timer(
                self.view.shown && !self.user_moved && self.closing_after_tear.is_none(),
            );
        }
    }

    fn run_modal<T>(&mut self, f: impl FnOnce() -> T) -> T {
        self.backend.signals.popup_window(0);
        self.backend.signals.menu_windows(0, 0);
        let out = modal(f);
        self.shown_at = Instant::now();
        self.sync_dismiss_hook();
        out
    }

    fn window_point_to_screen(&self, lx: f32, ly: f32) -> POINT {
        if !self.headless {
            if let Some(p) = d::cursor_pos() {
                return p;
            }
        }
        let h = self.main_hwnd();
        if h != 0 {
            let r = d::rect(h);
            let scale = d::window_scale(h).max(1.0);
            POINT {
                x: r.left + (lx * scale).round() as i32,
                y: r.top + (ly * scale).round() as i32,
            }
        } else {
            POINT {
                x: lx.round() as i32,
                y: ly.round() as i32,
            }
        }
    }

    pub fn set_edit_focus_visual(&mut self, kind: Option<EditKind>) {
        self.state.search_focused = kind == Some(EditKind::Search);
        self.state.vault_focus_field = match kind {
            Some(EditKind::VaultPass1) => 1,
            Some(EditKind::VaultPass2) => 2,
            _ => 0,
        };
    }

    pub fn clear_pressed_hit(&mut self) {
        self.state.pressed_hit = None;
        self.menu_state.pressed_hit = None;
        self.submenu_state.pressed_hit = None;
        self.drag_candidate = None;
        self.invalidate_main();
    }

    fn current_edit_rects(&self) -> global_undo::native_ui::NativeEditRects {
        let (lw, lh) = self.popup_size();
        layout::edit_rects(&self.state, lw, lh)
    }

    fn own_window_is_foreground(&self) -> bool {
        self.headless || d::pid(d::foreground()) == std::process::id()
    }

    pub fn on_main_deactivated(&mut self) {
        if self.manual_popup && self.shown_at.elapsed() < Duration::from_millis(250) {
            self.popup_activated = false;
        }
    }

    pub fn focus_search(&mut self, select_all: bool) {
        if self.state.locking {
            return;
        }
        if self.state.locked || !self.state.vault_mode.is_empty() {
            self.focus_vault_field(EditKind::VaultPass1);
            return;
        }
        let rects = self.current_edit_rects();
        if let Some(ref h) = self.host {
            h.focus_edit(
                EditKind::Search,
                &self.state.query,
                select_all,
                !select_all,
                Some(rects),
            );
        }
        let activated = self.own_window_is_foreground();
        self.popup_activated = activated;
        self.state.search_focused = activated;
        self.backend
            .signals
            .popup_active_edit
            .store(activated, Relaxed);
        if !activated {
            if let Some(ref h) = self.host {
                h.blur_edits(false);
            }
        }
        self.invalidate_main();
    }

    pub fn focus_vault_field(&mut self, kind: EditKind) {
        if self.state.locking {
            return;
        }
        let kind = if kind == EditKind::VaultPass2 && self.state.vault_mode == "setup" {
            EditKind::VaultPass2
        } else {
            EditKind::VaultPass1
        };
        let txt = if kind == EditKind::VaultPass2 {
            self.state.vault_pass2.clone()
        } else {
            self.state.vault_pass1.clone()
        };
        let rects = self.current_edit_rects();
        if let Some(ref h) = self.host {
            h.focus_edit(kind, &txt, false, true, Some(rects));
        }
        let activated = self.own_window_is_foreground();
        self.popup_activated = activated;
        self.set_edit_focus_visual(activated.then_some(kind));
        self.backend
            .signals
            .popup_active_edit
            .store(activated, Relaxed);
        self.invalidate_main();
    }

    pub fn begin_category_edit(&mut self, mode: &str, target: &str, initial: &str) {
        self.clear_hover_tip();
        self.state.cat_edit_mode = mode.to_owned();
        self.state.cat_edit_target = target.to_owned();
        self.state.cat_edit_text = initial.to_owned();
        self.state.cat_edit_active = true;
        let (vp_w, content_w) = layout::strip_metrics(&self.state, self.popup_size.0);
        self.state.strip_scroll_x = (content_w - vp_w).max(0.0);
        let rects = self.current_edit_rects();
        if let Some(ref h) = self.host {
            h.focus_edit(EditKind::Category, initial, true, false, Some(rects));
        }
        let activated = self.own_window_is_foreground();
        self.popup_activated = activated;
        self.backend
            .signals
            .popup_active_edit
            .store(activated, Relaxed);
        self.invalidate_main();
    }

    pub fn finish_category_edit(&mut self) {
        if !self.state.cat_edit_active {
            return;
        }
        self.state.cat_edit_active = false;
        let mode = std::mem::take(&mut self.state.cat_edit_mode);
        let target = std::mem::take(&mut self.state.cat_edit_target);
        let text = std::mem::take(&mut self.state.cat_edit_text);
        self.backend.signals.popup_active_edit.store(false, Relaxed);
        self.set_edit_focus_visual(None);
        if let Some(ref h) = self.host {
            h.blur_edits(false);
        }
        self.commit_category(&mode, &target, &text);
        self.clamp_strip_scroll();
        self.invalidate_main();
    }

    pub fn abort_category_edit(&mut self) {
        if !self.state.cat_edit_active {
            return;
        }
        self.touch_ui();
        self.state.cat_edit_active = false;
        self.state.cat_edit_mode.clear();
        self.state.cat_edit_target.clear();
        self.state.cat_edit_text.clear();
        self.backend.signals.popup_active_edit.store(false, Relaxed);
        self.set_edit_focus_visual(None);
        if let Some(ref h) = self.host {
            h.blur_edits(false);
        }
        self.clamp_strip_scroll();
        self.invalidate_main();
    }

    pub fn on_edit_text_changed(&mut self, kind: EditKind, text: String) {
        self.touch_ui();
        match kind {
            EditKind::Search => {
                if self.state.query == text {
                    return;
                }
                self.state.query = text;
                if self.state.query.is_empty() || self.headless {
                    self.view.search_debounce_pending = false;
                    if let Some(ref h) = self.host {
                        h.cancel_search_debounce();
                    }
                    self.reset_and_refresh();
                } else {
                    self.view.search_debounce_pending = true;
                    if let Some(ref h) = self.host {
                        h.schedule_search_debounce(120);
                    }
                }
            }
            EditKind::Category => {
                self.state.cat_edit_text = text;
            }
            EditKind::VaultPass1 => {
                self.state.vault_pass1 = text;
            }
            EditKind::VaultPass2 => {
                self.state.vault_pass2 = text;
            }
        }
        self.invalidate_main();
    }

    pub fn on_search_debounce_fired(&mut self) {
        if self.view.search_debounce_pending {
            self.view.search_debounce_pending = false;
            self.reset_and_refresh();
        }
    }

    fn flush_pending_search(&mut self) {
        if self.view.search_debounce_pending {
            self.view.search_debounce_pending = false;
            if let Some(ref h) = self.host {
                h.cancel_search_debounce();
            }
            self.reset_and_refresh();
        }
    }

    fn clamp_strip_scroll(&mut self) {
        let (vp_w, content_w) = layout::strip_metrics(&self.state, self.popup_size.0);
        let max_x = (content_w - vp_w).max(0.0);
        self.state.strip_scroll_x = self.state.strip_scroll_x.clamp(0.0, max_x);
    }

    fn step_strip(&mut self, dx: f32) {
        self.clear_hover_tip();
        let (vp_w, content_w) = layout::strip_metrics(&self.state, self.popup_size.0);
        let max_x = (content_w - vp_w).max(0.0);
        self.state.strip_scroll_x = (self.state.strip_scroll_x + dx).clamp(0.0, max_x);
        if let Some(ref h) = self.host {
            h.sync_edit_layout();
        }
        self.invalidate_main();
    }

    fn list_viewport_height(&self) -> f32 {
        layout::list_viewport_rect(&self.state, self.popup_size.0, self.popup_size.1).h
    }

    fn clamp_list_scroll(&mut self) {
        let list_h = self.list_viewport_height();
        let max_scroll = (self.state.list_total_h - list_h).max(0.0);
        self.state.list_scroll_y = self.state.list_scroll_y.clamp(0.0, max_scroll);
    }

    #[cfg(test)]
    pub fn reset_scroll(&mut self) {
        self.clear_hover_tip();
        self.state.list_scroll_y = 0.0;
        self.sync_visible_rows();
        self.invalidate_main();
    }

    pub fn reveal(&mut self, y: f32, h: f32) {
        let list_h = self.list_viewport_height();
        if list_h <= 1.0 {
            return;
        }
        if y < self.state.list_scroll_y {
            self.state.list_scroll_y = y.max(0.0);
        } else if y + h > self.state.list_scroll_y + list_h {
            self.state.list_scroll_y = (y + h - list_h).max(0.0);
        }
        self.clamp_list_scroll();
        self.sync_visible_rows();
        self.invalidate_main();
    }

    fn sync_visible_rows(&mut self) {
        let list_h = self.list_viewport_height();
        self.view
            .model
            .set_viewport(self.state.list_scroll_y, list_h);
        let (s, e) = self.view.model.range;
        let end = e.min(self.view.model.rows.len());
        for idx in s..end {
            let Some((claimed, progress)) = self.view.model.rows.get(idx).and_then(|r| match r {
                DisplayRow::Ticket(t) => Some((
                    self.claimed.contains(&t.item.snapshot.id),
                    self.tear_progress_for(&t.item.snapshot.id),
                )),
                DisplayRow::Heading { .. } => None,
            }) else {
                continue;
            };
            if let Some(DisplayRow::Ticket(ref mut t)) = self.view.model.rows.get_mut(idx) {
                t.claimed = claimed;
                t.tear_progress = progress;
            }
        }
        self.state.virtual_positioned = true;
        self.state.rows = self.view.model.materialize_visible(&mut self.thumbnails);
    }

    fn update_visible_tear_progress(&mut self) {
        let (s, e) = self.view.model.range;
        let end = e.min(self.view.model.rows.len());
        if self.state.rows.len() != end.saturating_sub(s) {
            self.sync_visible_rows();
            return;
        }
        for idx in s..end {
            let Some((claimed, progress)) = self.view.model.rows.get(idx).and_then(|r| match r {
                DisplayRow::Ticket(t) => Some((
                    self.claimed.contains(&t.item.snapshot.id),
                    self.tear_progress_for(&t.item.snapshot.id),
                )),
                DisplayRow::Heading { .. } => None,
            }) else {
                continue;
            };
            if let Some(DisplayRow::Ticket(ref mut t)) = self.view.model.rows.get_mut(idx) {
                t.claimed = claimed;
                t.tear_progress = progress;
            }
            if let Some(out_row) = self.state.rows.get_mut(idx - s) {
                out_row.claimed = claimed;
                out_row.tear_progress = progress;
            }
        }
    }

    pub fn clear_hover_tip(&mut self) {
        if let Some(ref h) = self.host {
            h.cancel_hover_timer();
        }
        if self.state.hover_tip.shown || !self.state.hover_tip.text.is_empty() {
            self.state.hover_tip = HoverTipState::default();
            self.invalidate_main();
        }
    }

    pub fn on_hover_timer_fired(&mut self) {
        let Some(hit) = self.state.hover_hit.clone() else {
            return;
        };
        if self.state.pressed_hit.is_some() || self.dragging || self.menu_open.is_some() {
            return;
        }
        if let Some(tip) = self.build_hover_tip(&hit) {
            self.state.hover_tip = tip;
            self.invalidate_main();
        }
    }

    fn build_hover_tip(&mut self, hit: &MainHit) -> Option<HoverTipState> {
        let (lw, lh) = self.popup_size;
        let list_rect = layout::list_viewport_rect(&self.state, lw, lh);
        match hit {
            MainHit::TicketBody { index, .. } => {
                let row = self.state.rows.get(*index)?.clone();
                if row.header || row.expanded {
                    return None;
                }
                let rh = layout::row_height(&row);
                let row_y = list_rect.y + row.y_px - self.state.list_scroll_y;
                let anchor = LogicalRect::new(
                    list_rect.x + 2.0,
                    row_y + 1.0,
                    (list_rect.w - 4.0).max(0.0),
                    (rh - theme::ROW_SPACING).max(0.0),
                );
                let image = if row.is_image {
                    self.view
                        .items
                        .get(&row.key)
                        .and_then(|it| it.snapshot.image.as_ref())
                        .map(|im| self.thumbnails.get_or_request(&im.sha256, 640))
                        .filter(|im| !im.is_empty())
                        .unwrap_or_else(|| row.thumbnail.clone())
                } else {
                    RgbaImage::empty()
                };
                let hint = if row.shortcut_badge.is_empty() {
                    "单击或双击粘贴 · 右键更多".to_owned()
                } else {
                    format!("单击或双击粘贴 · Ctrl+{}", row.shortcut_badge)
                };
                Some(HoverTipState {
                    shown: true,
                    rich: true,
                    text: row.tooltip,
                    hint,
                    image,
                    anchor,
                })
            }
            MainHit::TicketFav { index, .. } => {
                let row = self.state.rows.get(*index)?;
                let rh = layout::row_height(row);
                let row_y = list_rect.y + row.y_px - self.state.list_scroll_y;
                let card_x = list_rect.x + 2.0;
                let card_w = (list_rect.w - 4.0).max(0.0);
                let card_h = (rh - theme::ROW_SPACING).max(0.0);
                Some(HoverTipState {
                    shown: true,
                    rich: false,
                    text: "加入收藏".into(),
                    hint: String::new(),
                    image: RgbaImage::empty(),
                    anchor: LogicalRect::new(
                        card_x + card_w - 74.0,
                        row_y + 1.0 + card_h - 21.0,
                        44.0,
                        19.0,
                    ),
                })
            }
            MainHit::TicketExpand { index, .. } => {
                let row = self.state.rows.get(*index)?;
                let rh = layout::row_height(row);
                let row_y = list_rect.y + row.y_px - self.state.list_scroll_y;
                let card_x = list_rect.x + 2.0;
                let card_w = (list_rect.w - 4.0).max(0.0);
                let card_h = (rh - theme::ROW_SPACING).max(0.0);
                let label = if row.expanded {
                    "收起 (F3)"
                } else if row.is_image {
                    "展开大图 (F3)"
                } else {
                    "展开原文 (F3)"
                };
                Some(HoverTipState {
                    shown: true,
                    rich: false,
                    text: label.into(),
                    hint: String::new(),
                    image: RgbaImage::empty(),
                    anchor: LogicalRect::new(
                        card_x + card_w - 28.0,
                        row_y + 1.0 + card_h - 21.0,
                        24.0,
                        19.0,
                    ),
                })
            }
            MainHit::PinButton => Some(HoverTipState {
                shown: true,
                rich: false,
                text: if self.state.pinned {
                    "取消固定"
                } else {
                    "固定在桌面最前"
                }
                .into(),
                hint: String::new(),
                image: RgbaImage::empty(),
                anchor: LogicalRect::new(lw - 58.0, 3.0, 24.0, 20.0),
            }),
            MainHit::CloseButton => Some(HoverTipState {
                shown: true,
                rich: false,
                text: "收起窗口 (Esc)".into(),
                hint: String::new(),
                image: RgbaImage::empty(),
                anchor: LogicalRect::new(lw - 32.0, 3.0, 24.0, 20.0),
            }),
            MainHit::FlipButton => {
                let top_y = if self.state.quick {
                    0.0
                } else {
                    theme::STATUS_BAR_HEIGHT
                };
                Some(HoverTipState {
                    shown: true,
                    rich: false,
                    text: if self.state.showing_all {
                        "全部显示，按时间逐条查看原始记录"
                    } else {
                        "按时间与来源分组"
                    }
                    .into(),
                    hint: String::new(),
                    image: RgbaImage::empty(),
                    anchor: LogicalRect::new(lw - 66.0, top_y + 6.0, 56.0, 26.0),
                })
            }
            MainHit::ClearSearchButton => {
                let search_w = (lw - 28.0 - 70.0).max(80.0);
                Some(HoverTipState {
                    shown: true,
                    rich: false,
                    text: "清除搜索".into(),
                    hint: String::new(),
                    image: RgbaImage::empty(),
                    anchor: LogicalRect::new(14.0 + search_w - 25.0, lh - 31.0, 22.0, 22.0),
                })
            }
            MainHit::PasteFavoriteButton => Some(HoverTipState {
                shown: true,
                rich: false,
                text: "将剪贴板文字或图片存入收藏 (Ctrl+V)".into(),
                hint: String::new(),
                image: RgbaImage::empty(),
                anchor: LogicalRect::new(lw - 78.0, lh - 34.0, 64.0, 28.0),
            }),
            MainHit::AppChip(idx) => {
                let app = self.state.apps.get(*idx)?;
                let strip_y = (if self.state.quick {
                    0.0
                } else {
                    theme::STATUS_BAR_HEIGHT
                }) + theme::TITLE_BAR_HEIGHT
                    + theme::TOP_TAB_HEIGHT;
                let slot = theme::APP_ICON_SLOT;
                let x = 26.0 + (*idx as f32) * slot - self.state.strip_scroll_x;
                Some(HoverTipState {
                    shown: true,
                    rich: false,
                    text: format!("{} · {} 条原始记录", app.label, app.count),
                    hint: String::new(),
                    image: RgbaImage::empty(),
                    anchor: LogicalRect::new(
                        x,
                        strip_y + (theme::SECOND_STRIP_HEIGHT - slot) * 0.5,
                        slot,
                        slot,
                    ),
                })
            }
            MainHit::AddCategoryButton => {
                let strip_y = (if self.state.quick {
                    0.0
                } else {
                    theme::STATUS_BAR_HEIGHT
                }) + theme::TITLE_BAR_HEIGHT
                    + theme::TOP_TAB_HEIGHT;
                Some(HoverTipState {
                    shown: true,
                    rich: false,
                    text: "新建收藏分类".into(),
                    hint: String::new(),
                    image: RgbaImage::empty(),
                    anchor: LogicalRect::new((lw * 0.5).min(lw - 46.0), strip_y + 3.0, 22.0, 22.0),
                })
            }
            _ => None,
        }
    }

    fn hit_supports_hover_tip(hit: &MainHit) -> bool {
        matches!(
            hit,
            MainHit::TicketBody { .. }
                | MainHit::TicketFav { .. }
                | MainHit::TicketExpand { .. }
                | MainHit::PinButton
                | MainHit::CloseButton
                | MainHit::FlipButton
                | MainHit::ClearSearchButton
                | MainHit::PasteFavoriteButton
                | MainHit::AppChip(_)
                | MainHit::AddCategoryButton
        )
    }

    pub fn on_host_resized(&mut self, phys_w: u32, phys_h: u32, scale: f32) {
        let scale = scale.max(1.0);
        let (lw, lh) = (phys_w as f32 / scale, phys_h as f32 / scale);
        if lw >= 200.0 && lh >= 200.0 {
            self.popup_size = (lw, lh);
            self.clamp_strip_scroll();
            self.clamp_list_scroll();
            self.sync_visible_rows();
        }
    }

    pub fn on_user_size_move_finished(&mut self) {
        self.user_moved = true;
        if self.view.shown {
            self.clipboard_seen = false;
        }
        self.remember();
        self.sync_dismiss_hook();
    }

    pub fn turn_face(&mut self) {
        self.touch_ui();
        self.clear_hover_tip();
        self.finish_category_edit();
        if self.state.flipping {
            return;
        }
        if self.state.reduce_motion || self.headless {
            self.state.showing_all = !self.state.showing_all;
            self.view.selected = None;
            self.reset_and_refresh();
        } else {
            self.state.flipping = true;
            self.state.flip_progress = 0.0;
            self.flip_started_at = Some(Instant::now());
            self.flip_switched = false;
            self.ensure_anim_timer();
            self.invalidate_main();
        }
    }

    pub fn on_anim_frame(&mut self) {
        let mut dirty = false;
        if let Some(started) = self.flip_started_at {
            let p = if self.state.reduce_motion {
                1.0
            } else {
                (started.elapsed().as_secs_f32() / 0.22).clamp(0.0, 1.0)
            };
            self.state.flip_progress = p;
            if p >= 0.5 && !self.flip_switched {
                self.flip_switched = true;
                self.state.showing_all = !self.state.showing_all;
                self.view.selected = None;
                self.reset_and_refresh();
            }
            if p >= 1.0 {
                self.state.flipping = false;
                self.state.flip_progress = 0.0;
                self.flip_started_at = None;
            }
            dirty = true;
        } else if self.state.flipping {
            self.state.flipping = false;
            self.state.flip_progress = 0.0;
            dirty = true;
        }

        if !self.claim_anims.is_empty() {
            let dur = if self.closing_after_tear.is_some() {
                FAST_TEAR_ANIM_DURATION
            } else {
                TEAR_ANIM_DURATION
            };
            if self.state.reduce_motion {
                self.claim_anims.clear();
            } else {
                self.claim_anims
                    .retain(|_, started| started.elapsed() < dur);
            }
            self.update_visible_tear_progress();
            dirty = true;
        }

        if let Some(deadline) = self.closing_after_tear {
            if self.state.reduce_motion || Instant::now() >= deadline {
                let defer_lock = self.closing_defer_lock;
                self.cancel_closing_after_tear();
                self.hide_with_lock(!defer_lock);
                dirty = false;
            }
        }

        if dirty && self.view.shown {
            self.invalidate_main();
        }
        if self.flip_started_at.is_none()
            && self.claim_anims.is_empty()
            && self.closing_after_tear.is_none()
        {
            self.stop_anim_timer();
        }
    }

    pub fn switch_tab(&mut self, tab: &str) {
        self.touch_ui();
        self.clear_hover_tip();
        self.finish_category_edit();
        if self.state.locked || !self.state.vault_mode.is_empty() {
            return;
        }
        if self.state.top_tab != tab {
            self.state.top_tab = tab.to_owned();
            self.state.strip_scroll_x = 0.0;
            self.view.selected = None;
            self.reset_and_refresh();
        } else if tab == "all" && !self.state.app_filter.is_empty() {
            self.state.app_filter.clear();
            self.view.selected = None;
            self.reset_and_refresh();
        } else if tab == "saved" && !self.state.fav_category.is_empty() {
            self.state.fav_category.clear();
            self.view.selected = None;
            self.reset_and_refresh();
        }
    }

    pub fn select_key(&mut self, key: &str) -> bool {
        let Some(next_idx) = self.view.order.iter().position(|k| k == key) else {
            return false;
        };
        self.select_index(next_idx, false);
        true
    }

    pub fn select_index(&mut self, next_idx: usize, auto_reveal: bool) {
        if next_idx >= self.view.order.len() {
            return;
        }
        if let Some(old_idx) = self.view.selected_index {
            if let Some(&(row_pos, _, _)) = self.view.row_positions.get(old_idx) {
                self.view.model.select(row_pos, false);
            }
        }
        if let Some(&(row_pos, y, h)) = self.view.row_positions.get(next_idx) {
            self.view.model.select(row_pos, true);
            self.view.selected = Some(self.view.order[next_idx].clone());
            self.view.selected_index = Some(next_idx);
            if auto_reveal {
                self.reveal(y, h);
                return;
            }
        }
        self.sync_visible_rows();
        self.invalidate_main();
    }

    pub fn navigate(&mut self, step: i32) {
        self.flush_pending_search();
        if self.view.order.is_empty() {
            return;
        }
        let last = self.view.order.len() as i32 - 1;
        let next = self
            .view
            .selected_index
            .map_or(0, |n| (n as i32 + step).clamp(0, last)) as usize;
        self.select_index(next, true);
    }

    pub fn toggle_expand_key(&mut self, key: &str) {
        self.touch_ui();
        self.clear_hover_tip();
        if let Some(pile) = key.strip_prefix("pile:") {
            if !self.view.piles.remove(pile) {
                self.view.piles.insert(pile.to_owned());
            }
        } else if !self.view.expanded.remove(key) {
            self.view.expanded.insert(key.to_owned());
        }
        self.refresh_expansion(key);
    }

    fn refresh_expansion(&mut self, key: &str) {
        let (revision, history) = self.backend.state.lock().unwrap().history();
        self.update_history(true, revision, &history, Some(key));
    }

    fn resize_ticket(&mut self, key: &str) -> bool {
        // A single ticket changes height, not the set or order of rows. Grouped
        // tickets still need a full refresh to insert or remove their children.
        let Some(&(row, _, _)) = self
            .view
            .order
            .iter()
            .position(|id| id == key)
            .and_then(|i| self.view.row_positions.get(i))
        else {
            return false;
        };
        let Some(DisplayRow::Ticket(ticket)) = self.view.model.rows.get_mut(row) else {
            return false;
        };
        if ticket.key() != key || !ticket.item.members.is_empty() || key.starts_with("pile:") {
            return false;
        }
        ticket.expanded = self.view.expanded.contains(key);
        let rows = std::mem::take(&mut self.view.model.rows);
        self.position_rows(rows);
        self.sync_visible_rows();
        self.invalidate_main();
        true
    }

    pub fn set_selected_expanded(&mut self, open: Option<bool>) {
        let Some(key) = self.view.selected.clone() else {
            return;
        };
        self.touch_ui();
        self.clear_hover_tip();
        if let Some(pile) = key.strip_prefix("pile:") {
            let want_open = open.unwrap_or_else(|| !self.view.piles.contains(pile));
            if want_open {
                self.view.piles.insert(pile.to_owned());
            } else {
                self.view.piles.remove(pile);
            }
        } else {
            let currently = self.view.expanded.contains(&key);
            let want_open = open.unwrap_or(!currently);
            if want_open {
                self.view.expanded.insert(key.clone());
            } else if !self.view.expanded.remove(&key) {
                if let Some(item) = self.view.items.get(&key) {
                    self.view
                        .piles
                        .remove(&core::process_key(&item.snapshot.app));
                }
            }
        }
        self.refresh_expansion(&key);
        if let Some(idx) = self.view.selected_index {
            if let Some(&(_, y, h)) = self.view.row_positions.get(idx) {
                self.reveal(y, h);
            }
        }
    }

    pub fn activate_ticket(&mut self, key: &str) {
        self.touch_ui();
        if self.state.locked || self.state.locking || !self.state.vault_mode.is_empty() {
            return;
        }
        if let Some(app) = key.strip_prefix("pile:") {
            if !self.view.piles.remove(app) {
                self.view.piles.insert(app.to_owned());
            }
            self.refresh(true);
        } else {
            self.paste_item(key, false, true);
        }
    }

    fn resolve_paste_target(&self) -> (isize, isize, u32, String) {
        let own_pid = std::process::id();
        // When unpinned and summoned for an authorized target window, keep that original target fixed:
        // if it closed or became invalid, return its original HWND so paste_to_target refuses redirection.
        if !self.state.pinned && self.target_ext.active_hwnd != 0 {
            let fixed_w = self.target_ext.active_hwnd;
            let focus_h = if self.target_ext.focus_hwnd != 0 && d::valid(self.target_ext.focus_hwnd)
            {
                self.target_ext.focus_hwnd
            } else if d::valid(fixed_w) {
                d::focus(fixed_w)
            } else {
                self.target_ext.focus_hwnd
            };
            let uia_key = if !self.target_key.is_empty() {
                self.target_key.clone()
            } else {
                let s = self.backend.state.lock().unwrap();
                if s.last_window == fixed_w {
                    s.last_key.clone()
                } else {
                    String::new()
                }
            };
            return (fixed_w, focus_h, self.target_ext.pid, uia_key);
        }
        let tracked = tracker::last_target();
        if !self.headless {
            let fg = d::foreground();
            if fg != 0
                && d::valid(fg)
                && d::pid(fg) != own_pid
                && !tracker::is_auxiliary_or_overlay_window(fg)
            {
                let focus_h = if tracked.active_hwnd == fg
                    && tracked.focus_hwnd != 0
                    && d::valid(tracked.focus_hwnd)
                {
                    tracked.focus_hwnd
                } else if self.target_ext.active_hwnd == fg
                    && self.target_ext.focus_hwnd != 0
                    && d::valid(self.target_ext.focus_hwnd)
                {
                    self.target_ext.focus_hwnd
                } else {
                    d::focus(fg)
                };
                let uia_key = {
                    let s = self.backend.state.lock().unwrap();
                    if s.last_window == fg {
                        s.last_key.clone()
                    } else if self.target_ext.active_hwnd == fg {
                        self.target_key.clone()
                    } else {
                        String::new()
                    }
                };
                return (fg, focus_h, d::pid(fg), uia_key);
            }
        }
        let ext_valid = self.target_ext.is_valid()
            && d::pid(self.target_ext.active_hwnd) != own_pid
            && (self.headless
                || !tracker::is_auxiliary_or_overlay_window(self.target_ext.active_hwnd));
        if tracked.is_valid()
            && d::pid(tracked.active_hwnd) != own_pid
            && (!ext_valid || tracked.updated_ms >= self.target_ext.updated_ms)
        {
            let uia_key = {
                let s = self.backend.state.lock().unwrap();
                if s.last_window == tracked.active_hwnd {
                    s.last_key.clone()
                } else if self.target_ext.active_hwnd == tracked.active_hwnd {
                    self.target_key.clone()
                } else {
                    String::new()
                }
            };
            return (
                tracked.active_hwnd,
                tracked.focus_hwnd,
                tracked.pid,
                uia_key,
            );
        }
        if ext_valid {
            return (
                self.target_ext.active_hwnd,
                self.target_ext.focus_hwnd,
                self.target_ext.pid,
                self.target_key.clone(),
            );
        }
        let s = self.backend.state.lock().unwrap();
        if s.last_window != 0
            && d::valid(s.last_window)
            && d::pid(s.last_window) != own_pid
            && (self.headless || !tracker::is_auxiliary_or_overlay_window(s.last_window))
        {
            (
                s.last_window,
                d::focus(s.last_window),
                s.last_pid,
                s.last_key.clone(),
            )
        } else {
            (0, 0, 0, String::new())
        }
    }

    pub fn paste_item(&mut self, key: &str, plain_text_only: bool, bump_order: bool) {
        if self.state.locked || self.state.locking || !self.state.vault_mode.is_empty() {
            return;
        }
        let Some(item) = self.view.items.get(key).cloned() else {
            return;
        };
        self.paste_record(item, plain_text_only, bump_order, None);
    }

    fn paste_record(
        &mut self,
        item: Arc<Item>,
        plain_text_only: bool,
        bump_order: bool,
        target: Option<ExternalTarget>,
    ) {
        let (text_payload, image_sha256, source_path) =
            if let Some(im) = item.snapshot.image.as_ref() {
                if plain_text_only {
                    let txt = if !im.source_path.trim().is_empty() {
                        im.source_path.clone()
                    } else {
                        item_copy_text(&item)
                    };
                    (txt, None, None)
                } else {
                    (
                        item_copy_text(&item),
                        Some(im.sha256.clone()),
                        (!im.source_path.trim().is_empty()).then(|| im.source_path.clone()),
                    )
                }
            } else {
                (item_copy_text(&item), None, None)
            };

        #[cfg(test)]
        {
            self.last_paste = Some(PasteAction {
                key: item.snapshot.id.clone(),
                chain_id: item.chain.to_string(),
                text: text_payload.clone(),
                image_sha256: image_sha256.clone(),
                source_path: source_path.clone(),
                plain_text_only,
                bump_order,
            });
        }
        self.paste_count += 1;
        let animate_unpinned_close =
            !self.state.pinned && !self.headless && !self.state.reduce_motion && self.view.shown;
        self.mark_claimed(&item);

        if self.state.pinned && bump_order {
            self.view.selected = Some(item.snapshot.id.clone());
        }
        if self.demo {
            if !self.headless_no_clipboard {
                if let Some(ref sha) = image_sha256 {
                    if let Ok(png) = self.backend.load_image(sha) {
                        if let Err(e) = d::copy_image(&png, source_path.as_deref()) {
                            self.notice(&format!("图片复制失败：{e}"));
                        }
                    }
                } else if let Err(e) = d::copy(&text_payload) {
                    self.notice(&format!("复制失败：{e}"));
                }
            }
            if animate_unpinned_close {
                let (window, _, _, _) = self.resolve_paste_target();
                self.begin_closing_after_tear(window);
                self.sync_visible_rows();
                self.ensure_anim_timer();
                self.invalidate_main();
                self.backend.command(Command::UseItem {
                    chain_id: item.chain.to_string(),
                    bump_order,
                });
                return;
            }
            self.backend.command(Command::UseItem {
                chain_id: item.chain.to_string(),
                bump_order,
            });
            if !self.state.pinned && !self.headless {
                self.hide();
            } else if !self.state.pinned && self.headless {
                self.view.shown = false;
                self.refresh(true);
            } else {
                self.refresh(true);
            }
            return;
        }

        let (window, focus_hwnd, pid, uia_key) = target
            .map(|t| (t.active_hwnd, t.focus_hwnd, t.pid, String::new()))
            .unwrap_or_else(|| self.resolve_paste_target());
        let should_close_lock = !self.state.pinned && {
            let s = self.backend.state.lock().unwrap();
            s.vault_configured && !s.locked && s.settings.auto_lock_minutes == 0
        };
        if animate_unpinned_close {
            self.closing_defer_lock = should_close_lock;
            self.begin_closing_after_tear(window);
            self.backend.command(Command::PasteRich {
                formats: item.snapshot.formats.clone(),
                window,
                focus_hwnd,
                pid,
                key: uia_key,
                text: text_payload,
                image_sha256,
                source_path,
                plain_text_only,
                chain_id: Some(item.chain.to_string()),
                bump_order,
                lock_after: should_close_lock,
            });
            self.sync_visible_rows();
            self.ensure_anim_timer();
            self.invalidate_main();
            return;
        }
        if !self.state.pinned {
            // If our process took foreground (e.g. user typed in search box first),
            // transfer foreground back to `window` BEFORE hiding so Windows grants focus seamlessly!
            if d::pid(d::foreground()) == std::process::id() && window != 0 && d::valid(window) {
                let _ = d::activate(window);
            }
            // Hide UI first without preemptively dispatching LockVault; PasteRich executes lock_after once done.
            self.hide_with_lock(!should_close_lock);
            if should_close_lock {
                self.scrub_sensitive_ui(true);
            }
        } else if !self.headless && d::pid(d::foreground()) == std::process::id() {
            self.backend.signals.popup_active_edit.store(false, Relaxed);
            self.set_edit_focus_visual(None);
            if let Some(ref h) = self.host {
                h.blur_edits(true);
            }
            if window != 0 && d::valid(window) {
                let _ = d::activate(window);
            }
        }
        self.backend.command(Command::PasteRich {
            formats: item.snapshot.formats.clone(),
            window,
            focus_hwnd,
            pid,
            key: uia_key,
            text: text_payload,
            image_sha256,
            source_path,
            plain_text_only,
            chain_id: Some(item.chain.to_string()),
            bump_order,
            lock_after: should_close_lock,
        });
        if self.view.shown {
            self.refresh(true);
        }
    }

    pub fn copy_only(&mut self, key: &str, bump_order: bool) {
        if self.state.locked || self.state.locking {
            return;
        }
        let Some(item) = self.view.items.get(key).cloned() else {
            return;
        };
        if !self.headless_no_clipboard && self.backend.has_worker() {
            let (image_sha256, source_path) = match item.snapshot.image.as_ref() {
                Some(im) => (
                    Some(im.sha256.clone()),
                    (!im.source_path.trim().is_empty()).then(|| im.source_path.clone()),
                ),
                None => (None, None),
            };
            self.mark_claimed(&item);
            self.backend.command(Command::CopyRich {
                formats: item.snapshot.formats.clone(),
                text: item_copy_text(&item),
                image_sha256,
                source_path,
                chain_id: item.chain.to_string(),
                bump_order,
            });
            self.refresh(true);
            return;
        }
        if !self.headless_no_clipboard {
            let res = if let Some(im) = item.snapshot.image.as_ref() {
                self.backend.load_image(&im.sha256).and_then(|png| {
                    let src =
                        (!im.source_path.trim().is_empty()).then_some(im.source_path.as_str());
                    d::copy_image(&png, src)
                })
            } else {
                d::copy(&item_copy_text(&item))
            };
            if let Err(e) = res {
                self.notice(&format!("复制失败：{e}"));
                return;
            }
        }
        self.mark_claimed(&item);
        self.backend.command(Command::UseItem {
            chain_id: item.chain.to_string(),
            bump_order,
        });
        self.notice(if item.snapshot.image.is_some() {
            "图片已复制"
        } else {
            "原文已复制"
        });
        self.refresh(true);
    }

    pub fn delete_ticket(&mut self, key: &str) {
        if self.state.locked || self.state.locking {
            return;
        }
        let Some(item) = self.view.action_target(key).cloned() else {
            return;
        };
        let prev_idx = self
            .view
            .order
            .iter()
            .position(|k| k == key)
            .or(self.view.selected_index)
            .unwrap_or(0);
        let mut chain_ids = vec![item.chain.to_string()];
        for m in &item.members {
            if !chain_ids.iter().any(|c| c == m.chain.as_str()) {
                chain_ids.push(m.chain.to_string());
            }
        }
        self.view.expanded.remove(key);
        self.backend.command(Command::DeleteChains { chain_ids });
        self.view.selected = None;
        self.refresh(true);
        if !self.view.order.is_empty() {
            let next_idx = prev_idx.min(self.view.order.len() - 1);
            self.select_index(next_idx, true);
        }
    }

    pub fn move_ticket_to_top(&mut self, key: &str) {
        if self.state.locked || self.state.locking {
            return;
        }
        let Some(item) = self.view.items.get(key).cloned() else {
            return;
        };
        let in_favorites = self.state.top_tab == "saved";
        self.backend.command(Command::MoveToTop {
            chain_id: item.chain.to_string(),
            in_favorites,
        });
        self.view.selected = None;
        self.reset_and_refresh();
    }

    pub fn has_drag_candidate(&self) -> bool {
        self.drag_candidate.is_some() && !self.drag_triggered && !self.dragging
    }

    pub fn cancel_drag_candidate(&mut self) {
        let dirty = self.drag_candidate.take().is_some() || self.state.pressed_hit.take().is_some();
        self.drag_triggered = false;
        if dirty {
            self.invalidate_main();
        }
    }

    pub fn take_pending_drag(&mut self) -> Option<ModalDragJob> {
        let job = self.pending_drag.take()?;
        self.dragging = true;
        self.backend.signals.popup_window(0);
        self.backend.signals.menu_windows(0, 0);
        Some(job)
    }

    pub fn finish_modal_drag(&mut self, item: Arc<Item>, drag_res: Result<bool, String>) {
        self.dragging = false;
        self.shown_at = Instant::now();
        self.sync_dismiss_hook();
        match drag_res {
            Ok(true) => {
                self.mark_claimed(&item);
                self.backend.command(Command::UseItem {
                    chain_id: item.chain.to_string(),
                    bump_order: true,
                });
                self.refresh(true);
                self.notice("已拖入目标输入框");
            }
            Ok(false) => self.notice("内容已复制，拖放未完成"),
            Err(e) => self.notice(&format!("拖放失败：{e}")),
        }
        if !self.state.pinned {
            self.hide();
        }
    }

    fn start_drag(&mut self, key: &str) {
        if self.state.locked || self.state.locking {
            return;
        }
        let Some(item) = self.view.items.get(key).cloned() else {
            return;
        };
        self.clear_hover_tip();
        if let Some(ref h) = self.host {
            h.release_capture();
        }
        self.drag_count += 1;

        if self.headless {
            self.mark_claimed(&item);
            self.backend.command(Command::UseItem {
                chain_id: item.chain.to_string(),
                bump_order: true,
            });
            self.refresh(true);
            return;
        }

        // Copy to clipboard FIRST so cross-process inspection sees clipboard ownership immediately,
        // then run OLE DoDragDrop outside `RefCell<App>` borrow so WM_PAINT/timers never contend.
        if let Some((sha256, src)) = item.snapshot.image.as_ref().map(|im| {
            (
                im.sha256.clone(),
                (!im.source_path.trim().is_empty()).then(|| im.source_path.clone()),
            )
        }) {
            match self.backend.load_image(&sha256) {
                Ok(png) => {
                    if let Err(e) = d::copy_image(&png, src.as_deref()) {
                        self.notice(&format!("图片复制失败：{e}"));
                        return;
                    }
                    self.pending_drag = Some(ModalDragJob::Image {
                        item,
                        png,
                        sha256,
                        source_path: src,
                    });
                }
                Err(e) => {
                    self.notice(&format!("读取图片失败：{e}"));
                }
            }
        } else {
            let payload = item_copy_text(&item);
            if let Err(e) = d::copy(&payload) {
                self.notice(&format!("复制失败：{e}"));
                return;
            }
            self.pending_drag = Some(ModalDragJob::Text { item, payload });
        }
    }

    pub fn on_main_pointer_move(&mut self, lx: f32, ly: f32) {
        if let Some((ref key, sx, sy)) = self.drag_candidate.clone() {
            if !self.drag_triggered && ((lx - sx).abs() + (ly - sy).abs()) > 8.0 {
                self.drag_triggered = true;
                self.drag_candidate = None;
                self.state.pressed_hit = None;
                if !key.starts_with("pile:") {
                    self.start_drag(key);
                    return;
                }
            }
        }

        let (lw, lh) = self.popup_size;
        let hit = layout::hit_test_main(&self.state, lw, lh, lx, ly);
        if self.state.hover_hit.as_ref() != Some(&hit) {
            self.state.hover_hit = Some(hit.clone());
            self.state.hover_tip = HoverTipState::default();
            if let Some(ref h) = self.host {
                h.cancel_hover_timer();
                if Self::hit_supports_hover_tip(&hit) {
                    h.schedule_hover_timer(500);
                }
            }
            self.invalidate_main();
        }
    }

    pub fn on_main_pointer_leave(&mut self) {
        let had_hover = self.state.hover_hit.take().is_some() || self.state.hover_tip.shown;
        self.clear_hover_tip();
        if had_hover {
            self.invalidate_main();
        }
    }

    pub fn on_main_pointer_down(&mut self, btn: PointerBtn, lx: f32, ly: f32) {
        self.touch_ui();
        if self.closing_after_tear.is_some() {
            return;
        }
        self.clear_hover_tip();
        if self.menu_open.is_some() {
            self.close_menus(false);
        }
        let (lw, lh) = self.popup_size;
        let hit = layout::hit_test_main(&self.state, lw, lh, lx, ly);
        if self.state.cat_edit_active && !matches!(hit, MainHit::CategoryEditInput) {
            self.finish_category_edit();
        }
        if btn == PointerBtn::Left {
            self.drag_triggered = false;
            self.click_modifiers = (
                !self.headless && d::down(0x11),
                !self.headless && d::down(VK_SHIFT.0),
            );
            self.drag_candidate = match &hit {
                MainHit::TicketBody { key, .. } if self.click_modifiers == (false, false) => {
                    Some((key.clone(), lx, ly))
                }
                _ => None,
            };
            self.state.pressed_hit = Some(hit);
            self.invalidate_main();
        }
    }

    pub fn on_main_pointer_up(&mut self, btn: PointerBtn, lx: f32, ly: f32) {
        self.touch_ui();
        if self.closing_after_tear.is_some() {
            // Absorb rapid 2nd click of a double-click during tear-and-close animation!
            self.drag_candidate = None;
            self.drag_triggered = false;
            self.state.pressed_hit = None;
            return;
        }
        let (lw, lh) = self.popup_size;
        let hit = layout::hit_test_main(&self.state, lw, lh, lx, ly);

        if btn == PointerBtn::Right {
            self.clear_hover_tip();
            let anchor = self.window_point_to_screen(lx, ly);
            match hit {
                MainHit::TicketBody { key, .. }
                | MainHit::TicketFav { key, .. }
                | MainHit::TicketExpand { key, .. } => {
                    if !key.starts_with("pile:") {
                        if !self.view.marked.contains(&key) {
                            self.view.marked.clear();
                            self.view.range_start = None;
                        }
                        self.view.selected = Some(key.clone());
                        self.refresh(true);
                        self.open_ticket_menu(&key, anchor);
                    } else {
                        self.open_settings_menu(anchor);
                    }
                }
                MainHit::FavCategoryChip(cat) => {
                    self.open_category_menu(&cat, anchor);
                }
                _ => {
                    self.open_settings_menu(anchor);
                }
            }
            return;
        }

        self.drag_candidate = None;
        if self.drag_triggered {
            self.drag_triggered = false;
            self.state.pressed_hit = None;
            self.invalidate_main();
            return;
        }

        let pressed = self.state.pressed_hit.take();
        self.invalidate_main();
        if pressed.as_ref() != Some(&hit) {
            return;
        }

        match hit {
            MainHit::PinButton => {
                self.state.pinned = !self.state.pinned;
                if let Some(ref h) = self.host {
                    h.set_main_pinned(self.state.pinned);
                }
                self.sync_dismiss_hook();
                self.remember();
            }
            MainHit::CloseButton => {
                self.hide();
            }
            MainHit::FlipButton => {
                self.turn_face();
            }
            MainHit::TopTab(tab) => {
                self.switch_tab(tab);
            }
            MainHit::StripLeft => {
                self.step_strip(-120.0);
            }
            MainHit::StripRight => {
                self.step_strip(120.0);
            }
            MainHit::AppChip(idx) => {
                if let Some(key) = self.state.apps.get(idx).map(|a| a.key.clone()) {
                    if self.state.app_filter == key {
                        self.state.app_filter.clear();
                    } else {
                        self.state.app_filter = key;
                    }
                    self.view.selected = None;
                    self.reset_and_refresh();
                }
            }
            MainHit::FavAllChip => {
                if !self.state.fav_category.is_empty() {
                    self.state.fav_category.clear();
                    self.view.selected = None;
                    self.reset_and_refresh();
                }
            }
            MainHit::FavCategoryChip(cat) => {
                if self.state.fav_category != cat {
                    self.state.fav_category = cat;
                } else {
                    self.state.fav_category.clear();
                }
                self.view.selected = None;
                self.reset_and_refresh();
            }
            MainHit::AddCategoryButton => {
                self.begin_category_edit("add", "", "");
            }
            MainHit::CategoryEditInput => {
                if self.state.cat_edit_active {
                    let txt = self.state.cat_edit_text.clone();
                    self.backend.signals.popup_active_edit.store(true, Relaxed);
                    self.set_edit_focus_visual(Some(EditKind::Category));
                    let rects = self.current_edit_rects();
                    if let Some(ref h) = self.host {
                        h.focus_edit(EditKind::Category, &txt, false, true, Some(rects));
                    }
                }
            }
            MainHit::GroupHeader { key, .. } => {
                if let Some(pile) = key.strip_prefix("pile:") {
                    if !self.view.piles.remove(pile) {
                        self.view.piles.insert(pile.to_owned());
                    }
                    self.refresh(true);
                }
            }
            MainHit::TicketBody { key, .. } => {
                if let Some(pile) = key.strip_prefix("pile:") {
                    self.last_ticket_click = None;
                    if !self.view.piles.remove(pile) {
                        self.view.piles.insert(pile.to_owned());
                    }
                    self.refresh(true);
                } else {
                    let (ctrl, shift) = self.click_modifiers;
                    if ctrl || shift {
                        self.mark(&key, shift, ctrl);
                        return;
                    }
                    if !self.view.marked.is_empty() {
                        self.view.marked.clear();
                        self.view.range_start = None;
                        self.refresh(true);
                    }
                    let now_ms = self.clock_ms();
                    // Absorb the 2nd click of a rapid double-click at the same position so BOTH
                    // single-click and double-click paste cleanly once (never double-pasting or
                    // accidentally pasting the next row after bump-to-top reordering!).
                    if let Some((_, px, py, prev_ms)) = self.last_ticket_click.as_ref() {
                        if now_ms.saturating_sub(*prev_ms) <= self.double_click_ms
                            && (lx - *px).abs() <= 10.0
                            && (ly - *py).abs() <= 10.0
                        {
                            return;
                        }
                    }
                    self.select_key(&key);
                    self.last_ticket_click = Some((key.clone(), lx, ly, now_ms));
                    self.activate_ticket(&key);
                }
            }
            MainHit::TicketFav { key, .. } => {
                self.toggle_save(&key);
            }
            MainHit::TicketExpand { key, .. } => {
                self.toggle_expand_key(&key);
            }
            MainHit::SearchInput => {
                self.focus_search(false);
            }
            MainHit::ClearSearchButton => {
                self.state.query.clear();
                self.view.search_debounce_pending = false;
                if let Some(ref h) = self.host {
                    h.cancel_search_debounce();
                    h.sync_edit_text(EditKind::Search, "", true);
                }
                self.reset_and_refresh();
                if self.state.search_focused {
                    self.focus_search(false);
                }
            }
            MainHit::PasteFavoriteButton => {
                self.paste_favorite();
            }
            MainHit::VaultPass1Input => {
                self.focus_vault_field(EditKind::VaultPass1);
            }
            MainHit::VaultPass2Input => {
                self.focus_vault_field(EditKind::VaultPass2);
            }
            MainHit::VaultSubmitButton => {
                let (p1, p2) = (
                    self.state.vault_pass1.clone(),
                    self.state.vault_pass2.clone(),
                );
                self.submit_vault(&p1, &p2);
            }
            MainHit::VaultCancelButton => {
                self.close_vault_mode();
            }
            MainHit::WindowDrag | MainHit::ListBackground | MainHit::Background => {}
        }
    }

    pub fn on_main_double_click(&mut self, lx: f32, ly: f32) {
        if !self.headless && (d::down(0x11) || d::down(VK_SHIFT.0)) {
            self.on_main_pointer_down(PointerBtn::Left, lx, ly);
            return;
        }
        self.touch_ui();
        self.clear_hover_tip();
        if self.closing_after_tear.is_some() {
            self.last_ticket_click = None;
            return;
        }
        let now_ms = self.clock_ms();
        if let Some((_, px, py, prev_ms)) = self.last_ticket_click.as_ref() {
            if now_ms.saturating_sub(*prev_ms) <= self.double_click_ms
                && (lx - *px).abs() <= 10.0
                && (ly - *py).abs() <= 10.0
            {
                // First click already triggered paste; absorb `WM_LBUTTONDBLCLK` so trailing LBUTTONUP is also absorbed!
                return;
            }
        }
        let (lw, lh) = self.popup_size;
        if let MainHit::TicketBody { key, .. } = layout::hit_test_main(&self.state, lw, lh, lx, ly)
        {
            self.select_key(&key);
            self.last_ticket_click = Some((key.clone(), lx, ly, now_ms));
            self.activate_ticket(&key);
        }
    }

    pub fn on_main_wheel(&mut self, lx: f32, ly: f32, delta_x: f32, delta_y: f32) {
        self.touch_ui();
        self.clear_hover_tip();
        if layout::show_second_row(&self.state) {
            let strip_y = (if self.state.quick {
                0.0
            } else {
                theme::STATUS_BAR_HEIGHT
            }) + theme::TITLE_BAR_HEIGHT
                + theme::TOP_TAB_HEIGHT;
            if ly >= strip_y && ly < strip_y + theme::SECOND_STRIP_HEIGHT {
                let d = if delta_x.abs() > 0.1 {
                    -delta_x
                } else {
                    -delta_y
                };
                self.step_strip(d * 0.5);
                return;
            }
        }
        if delta_x.abs() > 0.1 && delta_y.abs() <= 0.1 {
            self.step_strip(-delta_x * 0.5);
            return;
        }
        let _ = lx;
        let list_h = self.list_viewport_height();
        let max_scroll = (self.state.list_total_h - list_h).max(0.0);
        // Wheel down (negative delta_y in Win32/UI events) scrolls downward (+scroll_y) toward older tickets
        // and clamps strictly at max_scroll with zero bounce!
        self.state.list_scroll_y =
            (self.state.list_scroll_y - delta_y * 0.5).clamp(0.0, max_scroll);
        self.sync_visible_rows();
        self.invalidate_main();
    }

    pub fn handle_key(
        &mut self,
        vk: u32,
        ctrl: bool,
        shift: bool,
        alt: bool,
        from_edit: bool,
    ) -> bool {
        self.touch_ui();
        if self.menu_open.is_some() {
            return self.handle_menu_key(vk);
        }

        if self.state.cat_edit_active {
            if vk == VK_ESCAPE.0 as u32 {
                self.abort_category_edit();
                return true;
            }
            if vk == VK_RETURN.0 as u32 {
                self.finish_category_edit();
                return true;
            }
            return false;
        }

        if self.state.locked || self.state.locking || !self.state.vault_mode.is_empty() {
            if vk == VK_ESCAPE.0 as u32 {
                if !self.state.vault_mode.is_empty() {
                    self.close_vault_mode();
                } else {
                    self.hide();
                }
                return true;
            }
            if vk == VK_RETURN.0 as u32 {
                let (p1, p2) = (
                    self.state.vault_pass1.clone(),
                    self.state.vault_pass2.clone(),
                );
                self.submit_vault(&p1, &p2);
                return true;
            }
            if !from_edit
                && !ctrl
                && !alt
                && matches!(
                    vk,
                    0x41..=0x5a | 0x30..=0x39 | 0x60..=0x69 | 0x20 | 0xba..=0xc0 | 0xdb..=0xdf | 0x08
                )
            {
                let target_field =
                    if self.state.vault_focus_field == 2 && self.state.vault_mode == "setup" {
                        EditKind::VaultPass2
                    } else {
                        EditKind::VaultPass1
                    };
                if vk == VK_BACK.0 as u32 {
                    if target_field == EditKind::VaultPass2 {
                        self.state.vault_pass2.pop();
                    } else {
                        self.state.vault_pass1.pop();
                    }
                } else if let Some(ch) = vk_to_char(vk, shift) {
                    if target_field == EditKind::VaultPass2 {
                        self.state.vault_pass2.push(ch);
                    } else {
                        self.state.vault_pass1.push(ch);
                    }
                }
                self.focus_vault_field(target_field);
                return true;
            }
            return true;
        }

        if self.selection_key(vk, ctrl, shift, alt, from_edit) {
            return true;
        }
        if !shift && !self.view.marked.is_empty() && matches!(vk, 0x21..=0x28) {
            self.view.marked.clear();
            self.view.range_start = None;
            self.refresh(true);
        }
        let operation = match (vk, ctrl, shift, alt) {
            (0x71, false, false, false) => Some("edit"),
            (0x4e, true, false, false) => Some("new"),
            (0x46, true, true, false) => Some("search_more"),
            _ => None,
        };
        if let Some(operation) = operation {
            self.flush_pending_search();
            let key = self.view.selected.clone();
            if let Err(e) = self.run_operation(operation, key.as_deref()) {
                self.action_error(&e);
            }
            return true;
        }
        // Ctrl + 1..9, 0 (main row & numpad): immediately paste 1st..10th ticket!
        if ctrl && !alt && matches!(vk, 0x30..=0x39 | 0x60..=0x69) {
            self.flush_pending_search();
            if !self.view.marked.is_empty() {
                self.view.marked.clear();
                self.view.range_start = None;
                self.refresh(true);
            }
            let digit = (vk & 0x0f) as usize;
            let idx = if digit == 0 { 9 } else { digit - 1 };
            if let Some(key) = self.view.order.get(idx).cloned() {
                self.select_index(idx, true);
                self.paste_item(&key, shift, true);
            }
            return true;
        }

        if ctrl && !alt {
            match vk {
                0x43 => {
                    // Ctrl + C: copy selected ticket & bump to top without closing popup
                    self.flush_pending_search();
                    if let Some(key) = self.view.selected.clone() {
                        self.copy_only(&key, true);
                    }
                    return true;
                }
                0x56 if !from_edit => {
                    // Ctrl + V in overlay mode: save current clipboard text/image to Favorites
                    self.paste_favorite();
                    return true;
                }
                0x46 => {
                    // Ctrl + F: focus search input
                    self.focus_search(true);
                    return true;
                }
                _ => {}
            }
        }

        match vk {
            x if x == VK_UP.0 as u32 => {
                self.navigate(-1);
                return true;
            }
            x if x == VK_DOWN.0 as u32 => {
                self.navigate(1);
                return true;
            }
            x if x == VK_PRIOR.0 as u32 => {
                self.navigate(-5);
                return true;
            }
            x if x == VK_NEXT.0 as u32 => {
                self.navigate(5);
                return true;
            }
            x if x == VK_HOME.0 as u32 && (!from_edit || ctrl) => {
                self.flush_pending_search();
                if !self.view.order.is_empty() {
                    self.select_index(0, true);
                }
                return true;
            }
            x if x == VK_END.0 as u32 && (!from_edit || ctrl) => {
                self.flush_pending_search();
                if !self.view.order.is_empty() {
                    self.select_index(self.view.order.len() - 1, true);
                }
                return true;
            }
            x if x == VK_RETURN.0 as u32 => {
                self.flush_pending_search();
                if let Some(key) = self.view.selected.clone() {
                    if let Some(pile) = key.strip_prefix("pile:") {
                        if !self.view.piles.remove(pile) {
                            self.view.piles.insert(pile.to_owned());
                        }
                        self.refresh(true);
                    } else {
                        self.paste_item(&key, shift, true);
                    }
                }
                return true;
            }
            x if x == VK_F3.0 as u32 => {
                self.set_selected_expanded(None);
                return true;
            }
            x if x == VK_RIGHT.0 as u32 && !from_edit => {
                self.set_selected_expanded(Some(true));
                return true;
            }
            x if x == VK_LEFT.0 as u32 && !from_edit => {
                self.set_selected_expanded(Some(false));
                return true;
            }
            x if x == VK_DELETE.0 as u32 && (!from_edit || ctrl || self.state.query.is_empty()) => {
                self.flush_pending_search();
                if let Some(key) = self.view.selected.clone() {
                    if !key.starts_with("pile:") {
                        self.delete_ticket(&key);
                    }
                }
                return true;
            }
            x if x == VK_ESCAPE.0 as u32 => {
                if !self.state.query.is_empty() {
                    self.state.query.clear();
                    self.view.search_debounce_pending = false;
                    if let Some(ref h) = self.host {
                        h.cancel_search_debounce();
                        h.sync_edit_text(EditKind::Search, "", true);
                    }
                    self.reset_and_refresh();
                } else {
                    self.hide();
                }
                return true;
            }
            _ => {}
        }

        // Blind-typing search starter in non-activating overlay mode
        if !from_edit
            && !ctrl
            && !alt
            && matches!(
                vk,
                0x41..=0x5a | 0x30..=0x39 | 0x60..=0x69 | 0x20 | 0xba..=0xc0 | 0xdb..=0xdf | 0x08
            )
        {
            if vk == VK_BACK.0 as u32 {
                self.state.query.pop();
            } else if let Some(ch) = vk_to_char(vk, shift) {
                self.state.query.push(ch);
            } else {
                return false;
            }
            self.view.search_debounce_pending = false;
            if let Some(ref h) = self.host {
                h.cancel_search_debounce();
            }
            self.focus_search(false);
            self.view.selected = None;
            self.reset_and_refresh();
            return true;
        }

        false
    }

    fn handle_menu_key(&mut self, vk: u32) -> bool {
        self.cancel_submenu_timer();
        let on_sub = self.submenu_open.is_some();
        if vk == VK_ESCAPE.0 as u32 {
            if on_sub {
                self.close_submenu(true);
            } else {
                self.close_menus(true);
            }
            return true;
        }
        if vk == VK_LEFT.0 as u32 && on_sub {
            self.close_submenu(true);
            return true;
        }
        let st = if on_sub {
            &mut self.submenu_state
        } else {
            &mut self.menu_state
        };
        if st.confirm_clear {
            // Destructive clear confirmation MUST NEVER execute on Enter!
            return true;
        }
        let selectable: Vec<usize> = st
            .items
            .iter()
            .enumerate()
            .filter(|(_, r)| !r.separator && !r.disabled)
            .map(|(i, _)| i)
            .collect();
        if selectable.is_empty() {
            return true;
        }
        if vk == VK_UP.0 as u32 || vk == VK_DOWN.0 as u32 {
            let cur = st.focused_index;
            let pos = selectable.iter().position(|&i| i as i32 == cur);
            let next_pos = match (pos, vk == VK_DOWN.0 as u32) {
                (None, true) => 0,
                (None, false) => selectable.len() - 1,
                (Some(p), true) => (p + 1) % selectable.len(),
                (Some(p), false) => (p + selectable.len() - 1) % selectable.len(),
            };
            let idx = selectable[next_pos];
            st.focused_index = idx as i32;
            let row_y = menu_row_y_at(&st.items, idx);
            let key = st.items[idx].key.clone();
            st.hover_hit = Some(MenuHit::Row {
                index: idx,
                key,
                row_y_tenths: (row_y * 10.0).round() as i32,
            });
            self.invalidate_menu(on_sub);
            return true;
        }
        if vk == VK_RIGHT.0 as u32 && !on_sub {
            let cur = self.menu_state.focused_index;
            if cur >= 0 {
                if let Some(item) = self.menu_state.items.get(cur as usize).cloned() {
                    if item.submenu && !item.disabled {
                        let row_y = menu_row_y_at(&self.menu_state.items, cur as usize);
                        self.handle_menu_click(&item.key, row_y);
                    }
                }
            }
            return true;
        }
        if vk == VK_RETURN.0 as u32 {
            let idx = if st.focused_index >= 0 {
                st.focused_index as usize
            } else {
                selectable[0]
            };
            if let Some(item) = st.items.get(idx).cloned() {
                if !item.separator && !item.disabled {
                    let row_y = menu_row_y_at(&st.items, idx);
                    if on_sub {
                        self.handle_submenu_click(&item.key);
                    } else {
                        self.handle_menu_click(&item.key, row_y);
                    }
                }
            }
            return true;
        }
        false
    }

    pub fn on_menu_pointer_move(&mut self, is_submenu: bool, lx: f32, ly: f32) {
        let (lw, lh) = self.menu_size(is_submenu);
        let hit = {
            let st = if is_submenu {
                &self.submenu_state
            } else {
                &self.menu_state
            };
            layout::hit_test_menu(st, lw, lh, lx, ly)
        };
        let changed = {
            let st = if is_submenu {
                &mut self.submenu_state
            } else {
                &mut self.menu_state
            };
            if st.hover_hit.as_ref() != Some(&hit) {
                if let MenuHit::Row { index, .. } = &hit {
                    st.focused_index = *index as i32;
                }
                st.hover_hit = Some(hit.clone());
                true
            } else {
                false
            }
        };
        if changed {
            self.invalidate_menu(is_submenu);
        }
        if is_submenu {
            self.cancel_submenu_timer();
            self.menu_pointer = None;
        } else if let (
            Some(parent),
            MenuHit::Row {
                key, row_y_tenths, ..
            },
        ) = (self.menu_rect, hit)
        {
            let point = POINT {
                x: parent.left + (lx * self.menu_scale).round() as i32,
                y: parent.top + (ly * self.menu_scale).round() as i32,
            };
            self.handle_menu_hover(&key, row_y_tenths as f32 / 10.0, point);
        } else {
            self.cancel_submenu_timer();
        }
    }

    pub fn on_menu_pointer_leave(&mut self, is_submenu: bool) {
        if !is_submenu {
            self.cancel_submenu_timer();
            self.menu_pointer = None;
        }
        let st = if is_submenu {
            &mut self.submenu_state
        } else {
            &mut self.menu_state
        };
        if st.hover_hit.take().is_some() {
            self.invalidate_menu(is_submenu);
        }
    }

    pub fn on_menu_pointer_down(&mut self, is_submenu: bool, lx: f32, ly: f32) {
        let (lw, lh) = self.menu_size(is_submenu);
        let st = if is_submenu {
            &mut self.submenu_state
        } else {
            &mut self.menu_state
        };
        let hit = layout::hit_test_menu(st, lw, lh, lx, ly);
        st.pressed_hit = Some(hit);
        self.invalidate_menu(is_submenu);
    }

    pub fn on_menu_pointer_up(&mut self, is_submenu: bool, lx: f32, ly: f32) {
        let (lw, lh) = self.menu_size(is_submenu);
        let (pressed, hit) = {
            let st = if is_submenu {
                &mut self.submenu_state
            } else {
                &mut self.menu_state
            };
            let hit = layout::hit_test_menu(st, lw, lh, lx, ly);
            (st.pressed_hit.take(), hit)
        };
        self.invalidate_menu(is_submenu);
        if pressed.as_ref() != Some(&hit) {
            return;
        }
        match hit {
            MenuHit::CloseButton | MenuHit::ClearCancelButton => {
                if is_submenu {
                    self.close_submenu(true);
                } else {
                    self.close_menus(true);
                }
            }
            MenuHit::Row {
                key, row_y_tenths, ..
            } => {
                if is_submenu {
                    self.handle_submenu_click(&key);
                } else {
                    self.handle_menu_click(&key, row_y_tenths as f32 / 10.0);
                }
            }
            MenuHit::ClearKeepFavoritesToggle => {
                let st = if is_submenu {
                    &mut self.submenu_state
                } else {
                    &mut self.menu_state
                };
                let next_keep = !st.clear_keep_favorites;
                let (total, saved) = self.clear_totals;
                let locked = st.clear_locked;
                populate_clear_confirm(st, locked, total, saved, next_keep);
                self.invalidate_menu(is_submenu);
            }
            MenuHit::ClearConfirmButton => {
                let (can_exec, keep_fav) = {
                    let st = if is_submenu {
                        &self.submenu_state
                    } else {
                        &self.menu_state
                    };
                    (
                        st.clear_can_execute && !st.clear_locked,
                        st.clear_keep_favorites,
                    )
                };
                if can_exec {
                    self.clear_records(keep_fav);
                }
            }
            MenuHit::ClearUnlockButton => {
                self.close_menus(false);
                let _ = self.show_window();
                self.focus_vault_field(EditKind::VaultPass1);
            }
            MenuHit::Background => {}
        }
    }

    fn cancel_submenu_timer(&mut self) {
        if let (Some(_), Some(h)) = (self.pending_submenu.take(), &self.host) {
            h.cancel_submenu_timer();
        }
    }

    pub fn on_submenu_timer_fired(&mut self) {
        if let Some((next, y)) = self.pending_submenu.take() {
            self.menu_pointer = None;
            if self.submenu_open == Some(SubmenuKind::ClearConfirm) {
                return;
            }
            match next {
                Some(kind) => self.open_submenu(kind, y, false),
                None => self.close_submenu(false),
            }
        }
    }

    pub fn close_submenu(&mut self, refocus_parent: bool) {
        self.submenu_rect = None;
        self.menu_pointer = None;
        self.cancel_submenu_timer();
        if self.submenu_open.take().is_some() {
            self.submenu_state.hover_hit = None;
            self.submenu_state.pressed_hit = None;
            if let Some(ref h) = self.host {
                h.hide_menu(true);
            }
            if self.menu_open == Some(MenuKind::Settings) {
                self.menu_state.items = self.build_settings_items();
                self.invalidate_menu(false);
            }
            if refocus_parent && self.menu_open.is_some() && self.menu_activated {
                let mh = self.menu_hwnd(false);
                if mh != 0 {
                    d::activate(mh);
                }
            }
            self.sync_dismiss_hook();
        }
    }

    pub fn close_menus(&mut self, refocus_main: bool) {
        self.cancel_submenu_timer();
        let was_open = self.menu_open.take().is_some();
        let sub_was_open = self.submenu_open.take().is_some();
        self.menu_rect = None;
        self.submenu_rect = None;
        self.menu_pointer = None;
        self.menu_state.hover_hit = None;
        self.menu_state.pressed_hit = None;
        self.submenu_state.hover_hit = None;
        self.submenu_state.pressed_hit = None;
        if sub_was_open {
            if let Some(ref h) = self.host {
                h.hide_menu(true);
            }
        }
        if was_open {
            if refocus_main && self.view.shown && self.popup_activated {
                let h = self.main_hwnd();
                if h != 0 {
                    d::activate(h);
                }
                self.shown_at = Instant::now();
            }
            if let Some(ref h) = self.host {
                h.hide_menu(false);
            }
        }
        self.menu_activated = false;
        if was_open || sub_was_open {
            self.sync_dismiss_hook();
        }
    }

    fn build_settings_items(&self) -> Vec<MenuItemRow> {
        let (enabled, autostart, max_records, vault_configured, locked) = {
            let s = self.backend.state.lock().unwrap();
            (
                s.enabled,
                s.settings.start_with_windows,
                s.settings.max_records,
                s.vault_configured,
                s.locked,
            )
        };
        let active_sub = self.submenu_open.as_ref();
        let vault_hint = if vault_configured {
            if locked {
                "已锁定"
            } else {
                "已开启"
            }
        } else {
            "免密"
        };
        vec![
            menu_row(
                "toggle_window",
                if self.view.shown {
                    "收起主窗口"
                } else {
                    "显示主窗口"
                },
                "",
                false,
                false,
                false,
                false,
                false,
            ),
            menu_row(
                "toggle_recording",
                if enabled {
                    "暂停记录"
                } else {
                    "继续记录"
                },
                "",
                false,
                false,
                false,
                false,
                false,
            ),
            menu_row(
                "paste_favorite",
                "＋粘贴剪贴板到收藏",
                "Ctrl+V",
                false,
                false,
                false,
                false,
                false,
            ),
            menu_sep(),
            menu_row("keys", "设置快捷键…", "", false, false, false, false, false),
            menu_row(
                "sub_position",
                "打开位置",
                "",
                false,
                false,
                false,
                true,
                active_sub == Some(&SubmenuKind::PopupPosition),
            ),
            menu_row(
                "sub_limit",
                "保留记录数",
                &format!("{max_records} 条"),
                false,
                false,
                false,
                true,
                active_sub == Some(&SubmenuKind::Limit),
            ),
            menu_row(
                "sub_vault",
                "加密与自动锁定",
                vault_hint,
                false,
                false,
                false,
                true,
                active_sub == Some(&SubmenuKind::Vault),
            ),
            menu_row(
                "autostart",
                "开机自动启动",
                "",
                autostart,
                false,
                false,
                false,
                false,
            ),
            menu_sep(),
            menu_row(
                "sub_data",
                "数据管理",
                "",
                false,
                false,
                false,
                true,
                active_sub == Some(&SubmenuKind::Data),
            ),
            menu_row(
                "sub_tools",
                "票夹工具与设置",
                "",
                false,
                false,
                false,
                true,
                active_sub == Some(&SubmenuKind::Tools),
            ),
            menu_row(
                "sub_clear",
                "清空本地记录…",
                "",
                false,
                false,
                true,
                true,
                active_sub == Some(&SubmenuKind::ClearConfirm),
            ),
            menu_sep(),
            menu_row("quit", "退出", "", false, false, false, false, false),
        ]
    }

    pub fn open_settings_menu(&mut self, anchor: POINT) {
        self.touch_ui();
        self.update_appearance();
        self.close_submenu(false);
        self.menu_open = Some(MenuKind::Settings);
        let items = self.build_settings_items();
        let logical = (224.0, layout::menu_logical_height(&items));
        self.menu_size = logical;
        let anchor_rect = RECT {
            left: anchor.x,
            top: anchor.y,
            right: anchor.x + 1,
            bottom: anchor.y + 1,
        };
        let work = if self.headless {
            RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            }
        } else {
            d::work_area(anchor_rect)
        };
        let scale = if self.headless {
            1.0
        } else {
            d::monitor_scale(anchor_rect).max(1.0)
        };
        self.menu_scale = scale;
        let area = place_menu(anchor, logical, scale, work);
        self.menu_state = MenuState {
            dark: self.state.dark,
            menu_title: "票夹设置".into(),
            menu_badge: String::new(),
            has_check_column: true,
            danger_header: false,
            confirm_clear: false,
            items,
            focused_index: -1,
            ..Default::default()
        };
        // Keep zero-focus-loss when summoned as non-activating overlay; activate when opened standalone from tray!
        let activate_menu = !self.view.shown || self.popup_activated;
        if let Some(ref h) = self.host {
            h.place_menu(false, area, activate_menu);
            self.menu_rect = Some(d::rect(h.menu_hwnd(false)));
        } else {
            self.menu_rect = Some(area);
        }
        self.menu_activated = activate_menu && self.own_window_is_foreground();
        self.menu_shown_at = Instant::now();
        self.sync_dismiss_hook();
    }

    pub fn open_ticket_menu(&mut self, key: &str, anchor: POINT) {
        let Some(item) = self.view.items.get(key).cloned() else {
            self.open_settings_menu(anchor);
            return;
        };
        self.touch_ui();
        self.update_appearance();
        self.close_submenu(false);
        self.menu_open = Some(MenuKind::Ticket(key.to_owned()));
        let expanded = self.view.expanded.contains(key);
        let expand_label = if expanded {
            "收起"
        } else if item.snapshot.image.is_some() {
            "展开大图"
        } else {
            "展开原文"
        };
        if !self.view.marked.contains(key) {
            self.view.marked.clear();
            self.view.range_start = None;
        }
        self.view.selected = Some(key.into());
        let count = self.view.marked.len();
        let batch = count > 1;
        let sticky = self.all_selected_sticky();
        let saved = self.all_selected_saved();
        let row = |key, label, hint| menu_row(key, label, hint, false, false, false, false, false);
        let sub = |key, label| menu_row(key, label, "", false, false, false, true, false);
        let mut items = vec![
            row(
                "ticket_paste",
                if batch {
                    "合并粘贴"
                } else {
                    "粘贴到目标窗口"
                },
                "Enter",
            ),
            row("ticket_paste_plain", "纯文本粘贴", "Shift+Enter"),
            sub("ticket_special", "特殊粘贴"),
            row(
                "ticket_copy",
                if batch { "合并复制" } else { "只复制" },
                "Ctrl+C",
            ),
            menu_sep(),
        ];
        if !batch && !sticky {
            items.push(row("ticket_top", "移到顶部", ""));
        }
        items.extend([
            row(
                "ticket_sticky",
                if sticky {
                    "取消固定"
                } else {
                    "固定置顶"
                },
                "",
            ),
            row(
                "ticket_save",
                if saved {
                    "取消收藏"
                } else {
                    "★ 加入收藏"
                },
                "",
            ),
            menu_row(
                "ticket_category",
                "归入收藏分类",
                if !batch && item.pinned && item.category.chars().count() <= 6 {
                    item.category.as_str()
                } else {
                    ""
                },
                false,
                false,
                false,
                true,
                false,
            ),
        ]);
        if !batch {
            items.push(row("ticket_edit", "编辑记录…", "F2"));
            items.push(row("ticket_expand", expand_label, "F3"));
        }
        items.push(sub("ticket_tools", "更多操作"));
        items.push(menu_row(
            "ticket_delete",
            if batch {
                "删除所选…"
            } else {
                "删除此条"
            },
            "Del",
            false,
            false,
            true,
            false,
            false,
        ));
        let logical = (232.0, layout::menu_logical_height(&items));
        self.menu_size = logical;
        let anchor_rect = RECT {
            left: anchor.x,
            top: anchor.y,
            right: anchor.x + 1,
            bottom: anchor.y + 1,
        };
        let work = if self.headless {
            RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            }
        } else {
            d::work_area(anchor_rect)
        };
        let scale = if self.headless {
            1.0
        } else {
            d::monitor_scale(anchor_rect).max(1.0)
        };
        self.menu_scale = scale;
        let area = place_menu(anchor, logical, scale, work);
        self.menu_state = MenuState {
            dark: self.state.dark,
            menu_title: "票据操作".into(),
            menu_badge: if batch {
                format!("已选 {count} 条")
            } else {
                String::new()
            },
            has_check_column: false,
            danger_header: false,
            confirm_clear: false,
            items,
            focused_index: -1,
            ..Default::default()
        };
        let activate_menu = !self.view.shown || self.popup_activated;
        if let Some(ref h) = self.host {
            h.place_menu(false, area, activate_menu);
            self.menu_rect = Some(d::rect(h.menu_hwnd(false)));
        } else {
            self.menu_rect = Some(area);
        }
        self.menu_activated = activate_menu && self.own_window_is_foreground();
        self.menu_shown_at = Instant::now();
        self.sync_dismiss_hook();
    }

    pub fn open_category_menu(&mut self, name: &str, anchor: POINT) {
        self.touch_ui();
        self.update_appearance();
        self.close_submenu(false);
        self.menu_open = Some(MenuKind::Category(name.to_owned()));
        let builtin = name == DEFAULT_FAVORITE_CATEGORY;
        let items = vec![
            menu_row(
                "cat_child",
                "新建子分类…",
                "",
                false,
                false,
                false,
                false,
                false,
            ),
            menu_row(
                "cat_hotkey",
                "设置快捷键…",
                "",
                false,
                false,
                false,
                false,
                false,
            ),
            menu_row(
                "cat_rename",
                "重命名…",
                "",
                false,
                builtin,
                false,
                false,
                false,
            ),
            menu_row(
                "cat_delete",
                if builtin {
                    "默认分类不可删除"
                } else {
                    "删除分类"
                },
                "",
                false,
                builtin,
                !builtin,
                false,
                false,
            ),
        ];
        let logical = (176.0, layout::menu_logical_height(&items));
        self.menu_size = logical;
        let anchor_rect = RECT {
            left: anchor.x,
            top: anchor.y,
            right: anchor.x + 1,
            bottom: anchor.y + 1,
        };
        let work = if self.headless {
            RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            }
        } else {
            d::work_area(anchor_rect)
        };
        let scale = if self.headless {
            1.0
        } else {
            d::monitor_scale(anchor_rect).max(1.0)
        };
        self.menu_scale = scale;
        let area = place_menu(anchor, logical, scale, work);
        self.menu_state = MenuState {
            dark: self.state.dark,
            menu_title: format!("收藏分类 · {name}"),
            menu_badge: String::new(),
            has_check_column: false,
            danger_header: false,
            confirm_clear: false,
            items,
            focused_index: -1,
            ..Default::default()
        };
        let activate_menu = !self.view.shown || self.popup_activated;
        if let Some(ref h) = self.host {
            h.place_menu(false, area, activate_menu);
            self.menu_rect = Some(d::rect(h.menu_hwnd(false)));
        } else {
            self.menu_rect = Some(area);
        }
        self.menu_activated = activate_menu && self.own_window_is_foreground();
        self.menu_shown_at = Instant::now();
        self.sync_dismiss_hook();
    }

    pub fn open_submenu(&mut self, kind: SubmenuKind, row_y_logical: f32, activate: bool) {
        self.cancel_submenu_timer();
        let Some(parent) = self.menu_rect else {
            return;
        };
        let work = if self.headless {
            RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            }
        } else {
            d::work_area(parent)
        };
        let scale = self.menu_scale.max(1.0);
        let mut sub_state = MenuState {
            dark: self.state.dark,
            has_check_column: true,
            focused_index: -1,
            ..Default::default()
        };
        let logical = match kind {
            SubmenuKind::Data
            | SubmenuKind::Tools
            | SubmenuKind::PasteOptions
            | SubmenuKind::TicketTools => {
                let (title, items) = self.operation_rows(&kind);
                let h = layout::menu_logical_height(&items);
                sub_state.has_check_column = false;
                sub_state.menu_title = title.into();
                sub_state.items = items;
                (232.0, h)
            }
            SubmenuKind::PopupPosition => {
                let cur = self.backend.state.lock().unwrap().settings.popup_position;
                let items: Vec<_> = MENU_POSITIONS
                    .into_iter()
                    .map(|m| {
                        menu_row(
                            &format!("pos:{}", m.as_u8()),
                            m.label(),
                            "",
                            cur == m,
                            false,
                            false,
                            false,
                            false,
                        )
                    })
                    .collect();
                let h = layout::menu_logical_height(&items);
                sub_state.menu_title = "打开位置".into();
                sub_state.items = items;
                (176.0, h)
            }
            SubmenuKind::Limit => {
                let cur = self.backend.state.lock().unwrap().settings.max_records;
                let items: Vec<_> = MENU_LIMITS
                    .into_iter()
                    .map(|n| {
                        menu_row(
                            &format!("limit:{n}"),
                            &format!("{n} 条"),
                            "",
                            cur == n,
                            false,
                            false,
                            false,
                            false,
                        )
                    })
                    .collect();
                let h = layout::menu_logical_height(&items);
                sub_state.menu_title = "保留记录数".into();
                sub_state.items = items;
                (156.0, h)
            }
            SubmenuKind::Vault => {
                let (configured, locked, cur_mins) = {
                    let s = self.backend.state.lock().unwrap();
                    (s.vault_configured, s.locked, s.settings.auto_lock_minutes)
                };
                let mut items = vec![
                    menu_row(
                        "vault_disable",
                        "免密模式（当前账户保护）",
                        "",
                        !configured,
                        false,
                        false,
                        false,
                        false,
                    ),
                    menu_row(
                        "vault_setup",
                        if configured {
                            "修改主密码…"
                        } else {
                            "设置主密码…"
                        },
                        "",
                        configured,
                        false,
                        false,
                        false,
                        false,
                    ),
                    menu_row(
                        "vault_lock",
                        "立即锁定票夹",
                        "",
                        false,
                        !(configured && !locked),
                        false,
                        false,
                        false,
                    ),
                    menu_sep(),
                ];
                for (mins, label) in MENU_AUTO_LOCKS {
                    items.push(menu_row(
                        &format!("autolock:{mins}"),
                        label,
                        "",
                        cur_mins == mins,
                        false,
                        false,
                        false,
                        false,
                    ));
                }
                let h = layout::menu_logical_height(&items);
                sub_state.menu_title = "加密与自动锁定".into();
                sub_state.items = items;
                (220.0, h)
            }
            SubmenuKind::ClearConfirm => {
                let (locked, total, saved) = {
                    let s = self.backend.state.lock().unwrap();
                    let (_, hist) = s.history();
                    let total = hist.items.len() as i32;
                    let saved = hist.items.iter().filter(|i| i.pinned).count() as i32;
                    (s.locked, total, saved)
                };
                self.clear_totals = (total, saved);
                sub_state.menu_title = "确认清空记录".into();
                sub_state.danger_header = true;
                sub_state.confirm_clear = true;
                populate_clear_confirm(&mut sub_state, locked, total, saved, true);
                (262.0, if locked { 176.0 } else { 256.0 })
            }
            SubmenuKind::FavCategory => {
                let current = match &self.menu_open {
                    Some(MenuKind::Ticket(k)) => self
                        .view
                        .items
                        .get(k)
                        .filter(|i| i.pinned)
                        .map(|i| i.category.to_string()),
                    _ => None,
                };
                let mut items = vec![menu_row(
                    "favcat:",
                    "未分类（仅收藏）",
                    "",
                    current.as_deref() == Some(""),
                    false,
                    false,
                    false,
                    false,
                )];
                let categories = self.favorite_categories();
                let cap = (((work.bottom - work.top) as f32 / scale - 100.0)
                    / theme::MENU_ROW_HEIGHT)
                    .clamp(2.0, 12.0) as usize;
                for c in categories.iter().take(cap) {
                    items.push(menu_row(
                        &format!("favcat:{c}"),
                        c,
                        "",
                        current.as_deref() == Some(c.as_str()),
                        false,
                        false,
                        false,
                        false,
                    ));
                }
                if categories.len() > cap {
                    items.push(menu_row(
                        "favcat_more",
                        "查看全部分类…",
                        "",
                        false,
                        false,
                        false,
                        false,
                        false,
                    ));
                }
                let h = layout::menu_logical_height(&items);
                sub_state.menu_title = "归入收藏分类".into();
                sub_state.items = items;
                (220.0, h)
            }
        };
        self.submenu_open = Some(kind);
        self.submenu_size = logical;
        self.submenu_state = sub_state;
        if self.menu_open == Some(MenuKind::Settings) {
            self.menu_state.items = self.build_settings_items();
            self.invalidate_menu(false);
        }
        let area = place_submenu(parent, row_y_logical, logical, scale, work);
        self.submenu_rect = Some(area);
        let activate_sub = activate && self.menu_activated;
        if let Some(ref h) = self.host {
            h.place_menu(true, area, activate_sub);
        }
        self.menu_shown_at = Instant::now();
        self.sync_dismiss_hook();
    }

    fn handle_menu_hover(&mut self, key: &str, row_y: f32, point: POINT) {
        if !matches!(
            self.menu_open,
            Some(MenuKind::Settings | MenuKind::Ticket(_))
        ) {
            return;
        }
        if self.submenu_open == Some(SubmenuKind::ClearConfirm) {
            return;
        }
        let target = match key {
            "sub_data" => Some(SubmenuKind::Data),
            "sub_tools" => Some(SubmenuKind::Tools),
            "ticket_category" => Some(SubmenuKind::FavCategory),
            "ticket_special" => Some(SubmenuKind::PasteOptions),
            "ticket_tools" => Some(SubmenuKind::TicketTools),
            "sub_position" => Some(SubmenuKind::PopupPosition),
            "sub_limit" => Some(SubmenuKind::Limit),
            "sub_vault" => Some(SubmenuKind::Vault),
            _ => None,
        };
        if self.submenu_open == target {
            self.menu_pointer = Some(point);
            self.cancel_submenu_timer();
            return;
        }
        // Only defer a diagonal path into the open child. Moving over more
        // rows on that path updates the destination without restarting the timer.
        if self
            .menu_pointer
            .zip(self.submenu_rect)
            .is_some_and(|(start, child)| aiming_at_submenu(start, point, child))
        {
            if self.pending_submenu.is_none() {
                if let Some(h) = &self.host {
                    h.schedule_submenu_timer(150);
                }
            }
            self.pending_submenu = Some((target, row_y));
            return;
        }
        self.menu_pointer = Some(point);
        match target {
            Some(kind) => self.open_submenu(kind, row_y, false),
            None => self.close_submenu(false),
        }
    }

    fn handle_menu_click(&mut self, key: &str, row_y: f32) {
        self.touch_ui();
        if let Some(MenuKind::Category(name)) = self.menu_open.clone() {
            self.close_menus(true);
            match key {
                "cat_child" => self.begin_category_edit("child", &name, ""),
                "cat_hotkey" => {
                    if let Err(e) = self
                        .set_binding(&format!("group:{name}"), &format!("打开收藏分类 · {name}"))
                    {
                        self.action_error(&e);
                    }
                }
                "cat_rename" => self.begin_category_edit("rename", &name, &name),
                "cat_delete" => self.delete_category(&name),
                _ => {}
            }
            return;
        }
        if let Some(MenuKind::Ticket(ticket_key)) = self.menu_open.clone() {
            let sub = match key {
                "ticket_category" => Some(SubmenuKind::FavCategory),
                "ticket_special" => Some(SubmenuKind::PasteOptions),
                "ticket_tools" => Some(SubmenuKind::TicketTools),
                _ => None,
            };
            if let Some(kind) = sub {
                self.open_submenu(kind, row_y, true);
                return;
            }
            let refocus =
                !matches!(key, "ticket_paste" | "ticket_paste_plain") || self.state.pinned;
            self.close_menus(refocus);
            let batch = self.view.marked.len() > 1;
            let result = match key {
                "ticket_paste" if batch => self.batch("paste"),
                "ticket_paste_plain" if batch => self.batch("plain"),
                "ticket_copy" if batch => self.batch("copy"),
                "ticket_delete" if batch => self.delete_marked(),
                "ticket_edit" => self.run_operation("edit", Some(&ticket_key)),
                _ => {
                    match key {
                        "ticket_sticky" => {
                            self.backend.command(Command::Sticky {
                                ids: self.selected_version_ids(),
                                on: !self.all_selected_sticky(),
                            });
                            self.refresh(true);
                        }
                        "ticket_paste" => self.paste_item(&ticket_key, false, true),
                        "ticket_paste_plain" => self.paste_item(&ticket_key, true, true),
                        "ticket_copy" => self.copy_only(&ticket_key, true),
                        "ticket_top" => self.move_ticket_to_top(&ticket_key),
                        "ticket_save" if batch => {
                            self.backend.command(Command::ToggleFavorite {
                                chain_ids: self.selected_chains(),
                                pinned: !self.all_selected_saved(),
                            });
                            self.refresh(true);
                        }
                        "ticket_save" => self.toggle_save(&ticket_key),
                        "ticket_expand" => self.toggle_expand_key(&ticket_key),
                        "ticket_delete" => self.delete_ticket(&ticket_key),
                        _ => {}
                    }
                    Ok(())
                }
            };
            if let Err(e) = result {
                self.action_error(&e);
            }
            return;
        }
        match key {
            "keys" => {
                if let Err(e) = self.run_operation("keys", None) {
                    self.close_menus(false);
                    self.action_error(&e);
                }
            }
            "sub_data" => self.open_submenu(SubmenuKind::Data, row_y, true),
            "sub_tools" => self.open_submenu(SubmenuKind::Tools, row_y, true),
            "sub_position" => self.open_submenu(SubmenuKind::PopupPosition, row_y, false),
            "sub_limit" => self.open_submenu(SubmenuKind::Limit, row_y, false),
            "sub_vault" => self.open_submenu(SubmenuKind::Vault, row_y, false),
            "sub_clear" => self.open_submenu(SubmenuKind::ClearConfirm, row_y, true),
            "toggle_window" => {
                self.close_menus(false);
                if self.view.shown {
                    self.hide();
                } else {
                    let _ = self.show_window();
                }
            }
            "toggle_recording" => {
                self.close_menus(true);
                self.toggle();
            }
            "paste_favorite" => {
                self.close_menus(true);
                self.paste_favorite();
            }
            "autostart" => {
                self.close_menus(true);
                self.toggle_autostart();
            }
            "quit" => {
                self.close_menus(false);
                if let Some(ref h) = self.host {
                    h.request_quit();
                }
            }
            _ => {}
        }
    }

    fn handle_submenu_click(&mut self, key: &str) {
        self.touch_ui();
        if matches!(
            self.submenu_open,
            Some(
                SubmenuKind::Data
                    | SubmenuKind::Tools
                    | SubmenuKind::PasteOptions
                    | SubmenuKind::TicketTools
            )
        ) {
            let ticket = match self.menu_open.clone() {
                Some(MenuKind::Ticket(id)) => Some(id),
                _ => None,
            };
            self.close_menus(false);
            if let Err(e) = self.run_operation(key, ticket.as_deref()) {
                self.action_error(&e);
            }
            return;
        }
        if key == "favcat_more" {
            let Some(MenuKind::Ticket(id)) = self.menu_open.clone() else {
                return;
            };
            self.close_menus(true);
            let categories = self.favorite_categories();
            let mut f = dialog::Form::new("归入收藏分类", "保存");
            let index = f.choice(
                "选择分类",
                &categories.iter().map(String::as_str).collect::<Vec<_>>(),
                0,
            );
            match f.show(self) {
                Ok(true) => {
                    if let Some(name) = categories.get(f.number(index)) {
                        self.assign_category(&id, name);
                    }
                }
                Err(e) => self.action_error(&e),
                _ => {}
            }
        } else if let Some(cat) = key.strip_prefix("favcat:") {
            let ticket = match self.menu_open.clone() {
                Some(MenuKind::Ticket(k)) => Some(k),
                _ => None,
            };
            self.close_menus(true);
            if let Some(k) = ticket {
                self.assign_category(&k, cat);
            }
        } else if let Some(mode) = key.strip_prefix("pos:").and_then(|s| s.parse::<u8>().ok()) {
            self.close_menus(true);
            self.set_popup_position(PopupPosition::from_u8(mode));
        } else if let Some(n) = key
            .strip_prefix("limit:")
            .and_then(|s| s.parse::<usize>().ok())
        {
            self.close_menus(true);
            self.set_record_limit(n);
        } else if let Some(mins) = key
            .strip_prefix("autolock:")
            .and_then(|s| s.parse::<u32>().ok())
        {
            self.close_menus(true);
            self.set_auto_lock_minutes(mins);
        } else {
            match key {
                "vault_disable" => {
                    self.close_menus(false);
                    if self.backend.state.lock().unwrap().vault_configured {
                        self.open_vault_mode("disable");
                    }
                }
                "vault_setup" => {
                    self.close_menus(false);
                    self.open_vault_mode("setup");
                }
                "vault_lock" => {
                    self.close_menus(true);
                    self.lock_vault_now();
                }
                _ => {}
            }
        }
    }

    pub fn favorite_categories(&self) -> Vec<String> {
        self.backend
            .state
            .lock()
            .unwrap()
            .settings
            .favorite_categories
            .clone()
    }

    fn update_category_paths(&mut self, old: &str, new: &str) -> Result<(), String> {
        use global_undo::settings::{add_category_path, in_category, remap_category};
        let mut s = self.backend.state.lock().unwrap().settings.clone();
        if old.is_empty() {
            add_category_path(&mut s.favorite_categories, new);
        } else {
            if !new.is_empty()
                && (in_category(new, old) || s.favorite_categories.iter().any(|c| c == new))
            {
                return Err("已有同名分类，或目标位于原分类下".into());
            }
            for path in &mut s.favorite_categories {
                if let Some(dst) = remap_category(path, old, new) {
                    *path = dst;
                }
            }
            s.favorite_categories.retain(|c| !c.is_empty());
            let remap = |action: String| match action
                .strip_prefix("group:")
                .and_then(|path| remap_category(path, old, new))
            {
                Some(mapped) => (!mapped.is_empty()).then(|| format!("group:{mapped}")),
                None => Some(action),
            };
            s.shortcuts = s
                .shortcuts
                .into_iter()
                .filter_map(|(a, k)| Some((remap(a)?, k)))
                .collect();
            s.extra_shortcuts = s
                .extra_shortcuts
                .into_iter()
                .filter_map(|(a, keys)| Some((remap(a)?, keys)))
                .collect();
        }
        self.save_bindings(s)?;
        if old.is_empty() {
            self.state.fav_category = new.into();
        } else {
            if new.is_empty() {
                self.backend
                    .command(Command::DeleteFavoriteCategory { name: old.into() });
            } else {
                self.backend.command(Command::RenameFavoriteCategory {
                    old_name: old.into(),
                    new_name: new.into(),
                });
            }
            if let Some(next) = remap_category(&self.state.fav_category, old, new) {
                self.state.fav_category = next;
            }
        }
        self.view.selected = None;
        self.reset_and_refresh();
        Ok(())
    }

    pub fn commit_category(&mut self, mode: &str, target: &str, text: &str) {
        self.touch_ui();
        let mut name = sanitize_category_name(text);
        if name.is_empty() {
            return;
        }
        let old = match mode {
            "add" => "",
            "child" => {
                name = format!("{target}/{name}");
                ""
            }
            "rename"
                if target != DEFAULT_FAVORITE_CATEGORY
                    && name != target
                    && self.favorite_categories().iter().any(|c| c == target) =>
            {
                target
            }
            _ => return,
        };
        if name.split('/').next() == Some("全部") {
            self.action_error("「全部」是保留名称");
            return;
        }
        if let Err(e) = self.update_category_paths(old, &name) {
            self.action_error(&e);
        }
    }

    pub fn delete_category(&mut self, name: &str) {
        if name.is_empty() || name == DEFAULT_FAVORITE_CATEGORY {
            return;
        }
        if let Err(e) = self.update_category_paths(name, "") {
            self.action_error(&e);
        }
    }

    fn assign_category(&mut self, key: &str, category: &str) {
        if !self.view.items.contains_key(key) {
            return;
        }
        self.view.selected = Some(key.into());
        self.backend.command(Command::SetFavoriteCategory {
            chain_ids: self.selected_chains(),
            category: category.into(),
        });
        self.refresh(true);
    }

    fn toggle_autostart(&mut self) {
        if self.demo {
            self.notice("演示模式不更改开机启动");
            return;
        }
        self.notice("开机启动正在设置…");
        let (signals, on) = (
            self.backend.signals.clone(),
            !self
                .backend
                .state
                .lock()
                .unwrap()
                .settings
                .start_with_windows,
        );
        std::thread::spawn(move || match global_undo::platform::startup::apply(on) {
            Ok(()) => signals.emit(UiEvent::AutoStartChanged(on)),
            Err(e) => signals.emit(UiEvent::Notice(format!("开机启动设置失败：{e}"))),
        });
    }

    fn set_record_limit(&mut self, n: usize) {
        self.backend.state.lock().unwrap().settings.max_records = n;
        self.backend.signals.max_records.store(n as u32, Relaxed);
        match self.save_settings() {
            Ok(()) => self.notice(&format!("保留记录数：{n} 条")),
            Err(e) => self.notice(&format!("保留记录数保存失败：{e}")),
        }
    }

    fn set_auto_lock_minutes(&mut self, mins: u32) {
        self.backend.state.set_auto_lock_minutes(mins);
        self.backend.signals.auto_lock_minutes.store(mins, Relaxed);
        if let Err(e) = self.save_settings() {
            self.notice(&format!("自动锁定时间保存失败：{e}"));
        }
    }

    fn export_diagnostics(&mut self) -> Result<(), String> {
        let h = self.main_hwnd();
        if let Some(path) = self.run_modal(|| export::diagnostics_destination(h)) {
            let bytes = global_undo::metrics::diagnostics().map_err(|e| e.to_string())?;
            std::fs::write(path, bytes).map_err(|e| format!("未能保存诊断文件（{e}）"))?;
            global_undo::metrics::log_event("export_diag", None, "已保存");
        }
        Ok(())
    }

    fn touch_ui(&mut self) {
        self.last_ui_active = Instant::now();
    }

    pub fn paste_favorite(&mut self) {
        self.touch_ui();
        let category = if self.state.top_tab == "saved" {
            self.state.fav_category.clone()
        } else {
            String::new()
        };
        if self.backend.has_worker() {
            self.backend
                .command(Command::SaveFavoriteFromClipboard { category });
            return;
        }
        let mut read = d::RichClipboardRead::Empty;
        for delay_ms in [0u64, 12, 25, 45, 70, 110, 160] {
            if delay_ms > 0 {
                std::thread::sleep(Duration::from_millis(delay_ms));
            }
            read = global_undo::platform::clipboard_image::read_clipboard_rich_manual_with_excluded(
                |app| {
                    self.backend
                        .state
                        .lock()
                        .unwrap()
                        .settings
                        .excludes_process(app)
                },
            );
            if !matches!(read, d::RichClipboardRead::Busy(_)) {
                break;
            }
        }
        self.apply_paste_favorite_read(read, category);
    }

    pub(crate) fn apply_paste_favorite_read(
        &mut self,
        read: d::RichClipboardRead,
        category: String,
    ) {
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
                let meta = ImageMeta {
                    sha256,
                    width,
                    height,
                    byte_size: png.len() as u32,
                    format,
                    source_path,
                };
                self.backend.command(Command::SaveFavoriteImage {
                    formats,
                    meta,
                    png,
                    desc: String::new(),
                    category,
                });
                self.refresh(true);
            }
            d::RichClipboardRead::Text { text, formats, .. } => {
                if formats.is_some() || !text.trim_matches('\0').trim().is_empty() {
                    self.backend.command(Command::SaveFavorite {
                        formats,
                        text,
                        app: "剪贴板".into(),
                        category,
                    });
                    self.refresh(true);
                } else {
                    self.notice("剪贴板中没有可收藏的文字");
                }
            }
            d::RichClipboardRead::Empty | d::RichClipboardRead::SelfOwned => {
                self.notice("剪贴板中没有可收藏的内容");
            }
            d::RichClipboardRead::SkipSensitive(_) => {
                self.notice("剪贴板内容受隐私保护，已跳过");
            }
            d::RichClipboardRead::Busy(e) => {
                self.notice(&e);
            }
        }
    }

    pub fn toggle_save(&mut self, key: &str) {
        self.touch_ui();
        let Some(item) = self.view.action_target(key).cloned() else {
            return;
        };
        let target_pinned = !item.pinned;
        let mut chain_ids = vec![item.chain.to_string()];
        if !target_pinned {
            for m in &item.members {
                if m.pinned && !chain_ids.iter().any(|c| c == m.chain.as_str()) {
                    chain_ids.push(m.chain.to_string());
                }
            }
        }
        self.backend.command(Command::ToggleFavorite {
            chain_ids,
            pinned: target_pinned,
        });
        self.refresh(true);
    }

    pub fn open_vault_mode(&mut self, mode: &str) {
        if self.state.locking {
            return;
        }
        self.touch_ui();
        if !self.view.shown {
            let _ = self.show_window();
        }
        self.state.vault_error.clear();
        self.state.vault_pass1.clear();
        self.state.vault_pass2.clear();
        self.state.vault_mode = mode.to_owned();
        if let Some(ref h) = self.host {
            h.sync_edit_text(EditKind::VaultPass1, "", true);
            h.sync_edit_text(EditKind::VaultPass2, "", true);
        }
        self.focus_vault_field(EditKind::VaultPass1);
    }

    pub fn close_vault_mode(&mut self) {
        self.touch_ui();
        self.state.vault_mode.clear();
        self.state.vault_error.clear();
        self.state.vault_pass1.clear();
        self.state.vault_pass2.clear();
        self.backend.signals.popup_active_edit.store(false, Relaxed);
        self.set_edit_focus_visual(None);
        if let Some(ref h) = self.host {
            h.blur_edits(false);
        }
        self.invalidate_main();
    }

    fn scrub_sensitive_ui(&mut self, clear_claims: bool) {
        self.view.marked.clear();
        self.view.range_start = None;
        self.thumbnails.clear();
        self.view.model.clear();
        self.state.rows.clear();
        self.view.items.clear();
        self.view.action_targets.clear();
        self.view.order.clear();
        self.view.expanded.clear();
        self.state.hover_hit = None;
        self.clear_hover_tip();
        self.state.vault_pass1.clear();
        self.state.vault_pass2.clear();
        if clear_claims {
            self.claimed.clear();
            self.claim_anims.clear();
        }
        #[cfg(test)]
        {
            self.last_paste = None;
        }
        global_undo::platform::clipboard_image::cleanup_managed_temp_images();
    }

    pub fn lock_vault_now(&mut self) {
        if self.state.locking || self.state.locked {
            return;
        }
        let (configured, already_locked) = {
            let s = self.backend.state.lock().unwrap();
            (s.vault_configured, s.locked)
        };
        if !configured {
            return;
        }
        self.state.vault_mode.clear();
        self.state.vault_error.clear();
        self.state.locked = true;
        // Immediately purge decoded thumbnails, previews, hover tips, password inputs and temp files.
        self.scrub_sensitive_ui(true);
        if !already_locked {
            self.state.locking = true;
            self.backend.command(Command::LockVault);
        }
        self.backend.signals.popup_active_edit.store(false, Relaxed);
        self.set_edit_focus_visual(None);
        if let Some(ref h) = self.host {
            h.blur_edits(false);
        }
        self.refresh(true);
    }

    pub fn submit_vault(&mut self, p1: &str, p2: &str) {
        if self.state.locking {
            return;
        }
        self.touch_ui();
        let mode = self.state.vault_mode.clone();
        let configured = self.state.vault_configured;
        match mode.as_str() {
            "setup" => {
                if p1.is_empty() || p2.is_empty() {
                    self.state.vault_error = "主密码不能为空".into();
                    self.invalidate_main();
                    return;
                }
                if !configured && p1 != p2 {
                    self.state.vault_error = "两次输入的主密码不一致".into();
                    self.invalidate_main();
                    return;
                }
                self.state.vault_error.clear();
                let (old_password, new_password) = if configured {
                    (p1.to_owned(), p2.to_owned())
                } else {
                    (String::new(), p1.to_owned())
                };
                self.backend.command(Command::SetupVault {
                    old_password,
                    new_password,
                });
            }
            "disable" => {
                if p1.is_empty() {
                    self.state.vault_error = "请输入当前主密码".into();
                    self.invalidate_main();
                    return;
                }
                self.state.vault_error.clear();
                self.backend.command(Command::DisableVault(p1.to_owned()));
            }
            _ => {
                if p1.is_empty() {
                    self.state.vault_error = "请输入主密码".into();
                    self.invalidate_main();
                    return;
                }
                self.state.vault_error.clear();
                self.backend.command(Command::UnlockVault(p1.to_owned()));
            }
        }
        self.invalidate_main();
    }

    fn action_error(&mut self, message: &str) {
        // Paths and user-entered content in an OS error never enter the diagnostic log.
        let error = format!("操作失败 · {message}");
        self.state.status = error.clone();
        self.state.error = true;
        self.op_error = Some(OpError {
            message: error,
            shown_at: self.view.shown.then(Instant::now),
        });
        self.invalidate_main();
    }

    fn notice(&mut self, message: &str) {
        self.notice = Some((message.into(), Instant::now() + Duration::from_secs(4)));
        if is_error_or_blocked_notice(message) {
            self.op_error = Some(OpError {
                message: message.to_owned(),
                shown_at: self.view.shown.then(Instant::now),
            });
            if !self.backend.state.lock().unwrap().error {
                self.state.error = true;
                self.state.status = message.to_owned();
                if self.view.shown {
                    self.invalidate_main();
                }
            }
        } else if self.op_error.as_ref().is_some_and(|e| e.shown_at.is_some()) {
            self.op_error = None;
        }
        global_undo::metrics::log_event_async("notice", message);
    }

    fn compute_tear_progress(
        claimed: &HashSet<String>,
        claim_anims: &HashMap<String, Instant>,
        reduce_motion: bool,
        fast_closing: bool,
        snapshot_id: &str,
    ) -> f32 {
        if !claimed.contains(snapshot_id) {
            return 0.0;
        }
        if reduce_motion {
            return 1.0;
        }
        if let Some(&started) = claim_anims.get(snapshot_id) {
            let dur = if fast_closing {
                FAST_TEAR_ANIM_DURATION
            } else {
                TEAR_ANIM_DURATION
            };
            (started.elapsed().as_secs_f32() / dur.as_secs_f32()).clamp(0.01, 1.0)
        } else {
            1.0
        }
    }

    pub(crate) fn tear_progress_for(&self, snapshot_id: &str) -> f32 {
        Self::compute_tear_progress(
            &self.claimed,
            &self.claim_anims,
            self.state.reduce_motion,
            self.closing_after_tear.is_some(),
            snapshot_id,
        )
    }

    fn mark_claimed(&mut self, item: &Item) {
        let animate = !self.state.reduce_motion && !self.headless;
        let now = Instant::now();
        self.claimed.insert(item.snapshot.id.clone());
        if animate {
            self.claim_anims.insert(item.snapshot.id.clone(), now);
        }
        for m in &item.members {
            self.claimed.insert(m.snapshot.id.clone());
            if animate {
                self.claim_anims.insert(m.snapshot.id.clone(), now);
            }
        }
        if animate {
            self.ensure_anim_timer();
        }
    }

    pub fn reset_and_refresh(&mut self) {
        self.view.marked.clear();
        self.view.range_start = None;
        self.state.list_scroll_y = 0.0;
        self.view.selected = None;
        self.view.selected_index = None;
        self.clear_hover_tip();
        self.refresh(true);
    }

    fn toggle(&mut self) {
        if self.demo {
            self.notice("演示模式不采集真实输入");
        } else {
            let on = !self.backend.state.lock().unwrap().enabled;
            self.backend.command(Command::Enabled(on));
        }
    }

    pub fn hide(&mut self) {
        self.hide_with_lock(true);
    }

    fn hide_with_lock(&mut self, run_close_lock: bool) {
        self.view.marked.clear();
        self.view.range_start = None;
        self.closing_defer_lock = false;
        self.cancel_closing_after_tear();
        self.claim_anims.clear();
        if self.flip_started_at.take().is_some() || self.state.flipping {
            if !self.flip_switched && self.state.flipping {
                self.state.showing_all = !self.state.showing_all;
            }
            self.state.flipping = false;
            self.state.flip_progress = 0.0;
        }
        self.stop_anim_timer();
        self.close_menus(false);
        if !self.view.shown {
            return;
        }
        self.remember();
        self.clear_hover_tip();
        self.abort_category_edit();
        self.backend.signals.popup_window(0);
        if let Some(ref h) = self.host {
            h.hide_main();
        } else {
            self.backend.signals.popup_active_edit.store(false, Relaxed);
            self.set_edit_focus_visual(None);
        }
        self.view.shown = false;
        self.popup_activated = false;
        self.summoned = false;
        self.summon_fg = 0;
        self.clipboard_seen = false;
        self.placed_rect = None;
        self.user_moved = false;
        self.last_ticket_click = None;
        self.state.query.clear();
        self.view.search_debounce_pending = false;
        if let Some(ref h) = self.host {
            h.cancel_search_debounce();
            h.sync_edit_text(EditKind::Search, "", true);
            h.set_clip_avoid_timer(false);
        }
        self.view.selected = None;
        self.view.selected_index = None;
        if run_close_lock {
            let lock_on_close = {
                let s = self.backend.state.lock().unwrap();
                s.vault_configured && !s.locked && s.settings.auto_lock_minutes == 0
            };
            if lock_on_close {
                self.lock_vault_now();
            }
        }
    }

    fn set_popup_position(&mut self, mode: PopupPosition) {
        self.backend.state.lock().unwrap().settings.popup_position = mode;
        self.backend
            .signals
            .popup_position
            .store(mode.as_u8(), Relaxed);
        match self.save_settings() {
            Ok(()) => self.notice(&format!("打开位置：{}", mode.label())),
            Err(e) => self.notice(&format!("打开位置保存失败：{e}")),
        }
    }

    fn show_at(&mut self, area: RECT, topmost: bool, activate: bool) -> Result<(), String> {
        self.state.quick = false;
        let popup_size = self.popup_size();
        if let Some(ref h) = self.host {
            h.place_main(area, topmost, activate, popup_size);
            self.placed_rect = Some(d::rect(h.main_hwnd()));
        } else {
            self.placed_rect = Some(area);
        }
        self.user_moved = false;
        self.sync_dismiss_hook();
        Ok(())
    }

    pub fn show_window(&mut self) -> Result<(), String> {
        self.touch_ui();
        self.cancel_closing_after_tear();
        let need_activate = self.state.locked || !self.state.vault_mode.is_empty();
        if self.view.shown {
            let h = self.main_hwnd();
            if h != 0 {
                if need_activate {
                    d::interactive(h);
                    d::activate(h);
                } else {
                    d::no_activate(h);
                }
            }
            self.shown_at = Instant::now();
            self.popup_activated = need_activate && self.own_window_is_foreground();
            self.sync_dismiss_hook();
            self.refresh(true);
            return Ok(());
        }
        let tracked = tracker::last_target();
        let saved_widget = {
            let s = self.backend.state.lock().unwrap();
            if tracked.is_valid() {
                self.target_ext = tracked;
                self.target_key = if s.last_window == tracked.active_hwnd {
                    s.last_key.clone()
                } else {
                    String::new()
                };
            } else {
                self.target_ext = ExternalTarget {
                    active_hwnd: s.last_window,
                    focus_hwnd: if s.last_window != 0 {
                        d::focus(s.last_window)
                    } else {
                        0
                    },
                    pid: s.last_pid,
                    caret_rect: s.caret,
                    updated_ms: d::millis(),
                };
                self.target_key = s.last_key.clone();
            }
            s.settings.widget.clone()
        };
        let saved_xy = saved_widget
            .filter(|w| w.width >= 240 && w.height >= 240)
            .map(|w| {
                self.popup_size = (
                    w.width.clamp(240, 520) as f32,
                    w.height.clamp(240, 680) as f32,
                );
                (w.x, w.y)
            });
        let area = resolve_placement(
            PopupPosition::Previous,
            self.popup_size,
            saved_xy,
            d::cursor_pos(),
            None,
            d::work_area,
            d::monitor_scale,
        );
        let clips = self.clipboards.scan(d::foreground(), true);
        let area = if clips.is_empty() {
            area
        } else {
            avoid_clipboards(area, d::work_area(area), d::monitor_scale(area), clips)
        };
        self.view.shown = true;
        self.summoned = false;
        self.summon_fg = 0;
        self.manual_popup = true;
        self.popup_activated = false;
        self.clipboard_seen = false;
        self.shown_at = Instant::now();
        self.view.selected = None;
        self.reset_and_refresh();
        self.show_at(area, true, need_activate)?;
        if !self.headless {
            self.popup_activated = need_activate && d::pid(d::foreground()) == std::process::id();
        }
        if self.state.locked {
            self.focus_vault_field(EditKind::VaultPass1);
        }
        Ok(())
    }

    pub fn summon(&mut self, window: isize, manual: bool) {
        let was_closing = self.cancel_closing_after_tear();
        if self.view.shown {
            self.hide();
            if !was_closing {
                return;
            }
        }
        self.touch_ui();
        let own_pid = std::process::id();
        let valid_external = |w: isize| {
            w != 0
                && d::valid(w)
                && d::pid(w) != own_pid
                && (self.headless || !tracker::is_auxiliary_or_overlay_window(w))
        };
        if valid_external(window) && !self.headless {
            tracker::track_window(window);
        }
        let tracked = tracker::last_target();
        let (s_window, focus_hwnd, pid, key, bounds, caret, mode, saved_widget) = {
            let s = self.backend.state.lock().unwrap();
            let sel = if valid_external(window) {
                let root = d::root_window(window);
                if root != 0 && d::valid(root) {
                    root
                } else {
                    window
                }
            } else if tracked.is_valid() {
                tracked.active_hwnd
            } else if valid_external(s.last_window) {
                s.last_window
            } else {
                0
            };
            let resolved_sel = if valid_external(sel) {
                sel
            } else if valid_external(window) {
                window
            } else {
                0
            };
            let same_last = resolved_sel != 0 && resolved_sel == s.last_window;
            let focus_h = if tracked.active_hwnd == resolved_sel && tracked.focus_hwnd != 0 {
                tracked.focus_hwnd
            } else if resolved_sel != 0 {
                d::focus(resolved_sel)
            } else {
                0
            };
            (
                resolved_sel,
                focus_h,
                if resolved_sel != 0 {
                    d::pid(resolved_sel)
                } else {
                    0
                },
                if same_last {
                    s.last_key.clone()
                } else {
                    String::new()
                },
                same_last.then_some(s.bounds),
                same_last.then_some(s.caret),
                s.settings.popup_position,
                s.settings.widget.clone(),
            )
        };
        self.target_ext = ExternalTarget {
            active_hwnd: s_window,
            focus_hwnd,
            pid,
            caret_rect: if tracked.active_hwnd == s_window {
                tracked.caret_rect
            } else {
                caret.unwrap_or_default()
            },
            updated_ms: d::millis(),
        };
        self.target_key = key;
        self.manual_popup = manual;
        self.summon_fg = if self.headless {
            0
        } else if window != 0 && d::valid(window) {
            let root = d::root_window(window);
            if root != 0 && d::valid(root) {
                root
            } else {
                window
            }
        } else {
            d::foreground()
        };
        let activate = manual || self.state.locked;
        self.popup_activated = false;

        let saved_xy = saved_widget
            .filter(|w| w.width >= 240 && w.height >= 240)
            .map(|w| {
                self.popup_size = (
                    w.width.clamp(240, 520) as f32,
                    w.height.clamp(240, 680) as f32,
                );
                (w.x, w.y)
            });

        let caret_anchor = if mode == PopupPosition::Caret && s_window != 0 && !self.headless {
            let win_rect = d::rect(s_window);
            let live = d::caret(s_window);
            if rect_in_window(live, win_rect) {
                Some(live)
            } else if tracked.active_hwnd == s_window
                && rect_in_window(tracked.caret_rect, win_rect)
            {
                Some(tracked.caret_rect)
            } else if let Some(c) = caret.filter(|&r| rect_in_window(r, win_rect)) {
                Some(c)
            } else {
                bounds.filter(|&r| rect_valid(r) && rect_in_window(r, win_rect))
            }
        } else {
            None
        };

        let mut area = resolve_placement(
            mode,
            self.popup_size,
            saved_xy,
            if self.headless { None } else { d::cursor_pos() },
            caret_anchor,
            if self.headless {
                |_| RECT {
                    left: 0,
                    top: 0,
                    right: 1920,
                    bottom: 1080,
                }
            } else {
                d::work_area
            },
            if self.headless {
                |_| 1.0
            } else {
                d::monitor_scale
            },
        );
        if !self.headless {
            let clips = self.clipboards.scan(d::foreground(), true);
            self.clipboard_seen = !clips.is_empty();
            if !clips.is_empty() {
                let work = d::work_area(area);
                let scale = d::monitor_scale(area);
                area = avoid_clipboards(area, work, scale, clips);
            }
        }

        self.view.shown = true;
        self.summoned = true;
        self.shown_at = Instant::now();
        self.view.selected = None;
        self.reset_and_refresh();
        if let Err(e) = self.show_at(area, true, activate) {
            self.notice(&e);
            return;
        }
        if activate {
            self.popup_activated = self.own_window_is_foreground();
            if self.popup_activated {
                self.focus_search(false);
            }
        }
    }

    pub fn refresh(&mut self, force: bool) {
        let (revision, history) = self.backend.state.lock().unwrap().history();
        self.refresh_history(force, revision, &history);
    }

    pub fn refresh_history(&mut self, force: bool, revision: u64, history: &History) {
        self.update_history(force, revision, history, None);
    }

    fn update_history(
        &mut self,
        force: bool,
        revision: u64,
        history: &History,
        resize: Option<&str>,
    ) {
        if self.closing_after_tear.is_some() {
            // Freeze row ordering during the brief tear-and-close animation so the clicked row
            // tears smoothly in-place without jumping rows mid-animation!
            self.update_visible_tear_progress();
            return;
        }
        let (grouped, query, filter, locked) = (
            self.state.showing_all,
            self.state.query.clone(),
            self.state.app_filter.clone(),
            self.state.locked,
        );
        let (tab, fav_cat) = (self.state.top_tab.clone(), self.state.fav_category.clone());
        let categories = self.favorite_categories();
        let state_key = (
            revision,
            history.minute,
            grouped,
            query.clone(),
            filter.clone(),
            locked,
            tab.clone(),
            format!("{fav_cat}\u{1}{}", categories.join("\u{1}")),
        );
        if !force && (self.view.search_debounce_pending || self.view.cache_key == state_key) {
            return;
        }
        if !locked
            && !self.state.locking
            && self.view.cache_key == state_key
            && resize.is_some_and(|key| self.resize_ticket(key))
        {
            return;
        }
        self.view.cache_key = state_key;
        self.state.saved_count = if locked { 0 } else { history.saved_count };
        self.state.clipboard_count = if locked { 0 } else { history.clipboard_count };
        self.state.fav_categories = categories
            .iter()
            .enumerate()
            .map(|(i, c)| CategoryOption {
                name: c.clone(),
                builtin: i == 0,
            })
            .collect();

        if locked {
            self.thumbnails.clear();
            self.view.items.clear();
            self.view.action_targets.clear();
            self.view.order.clear();
            self.view.row_positions.clear();
            self.view.selected = None;
            self.view.selected_index = None;
            self.view.model.clear();
            self.state.rows.clear();
            self.state.apps.clear();
            self.state.filter_name.clear();
            self.state.list_total_h = 0.0;
            self.state.summary = "需输入主密码解锁".into();
            self.invalidate_main();
            return;
        }

        let started = Instant::now();
        let apps: Vec<AppOption> = history
            .apps
            .iter()
            .map(|(key, app, count)| AppOption {
                key: key.clone(),
                label: app.clone(),
                count: *count,
                icon: self.icons.get(app),
                initial: app.graphemes(true).next().unwrap_or("?").to_uppercase(),
            })
            .collect();
        self.state.filter_name = if tab == "all" {
            apps.iter()
                .find(|a| a.key == filter)
                .map(|a| a.label.clone())
                .unwrap_or_default()
        } else {
            String::new()
        };
        self.state.apps = apps;

        let query_filter = search::Filter::parse(&query);
        let matching = (!query.is_empty()).then(|| {
            let items = history.originals();
            let keys = history.search.get_or_init(|| {
                items
                    .iter()
                    .map(|item| {
                        let s = &item.snapshot;
                        let body = if s.text.is_ascii()
                            && !s.text.bytes().any(|b| b.is_ascii_uppercase())
                        {
                            s.text.clone()
                        } else {
                            s.text.to_lowercase().into()
                        };
                        [
                            body,
                            s.app.to_lowercase().into(),
                            s.title.to_lowercase().into(),
                        ]
                    })
                    .collect()
            });
            items
                .iter()
                .zip(keys)
                .map(|(item, ks)| {
                    query_filter
                        .as_ref()
                        .is_ok_and(|f| f.matches(item, Some(ks)))
                })
                .collect::<Vec<_>>()
        });
        // 搜索以所有原始版本为准，合成整稿也可直接命中。
        let matching_ids = std::cell::OnceCell::new();
        let matches = |item: &Item| {
            matching.as_ref().is_none_or(|hits| {
                let keys = matching_ids.get_or_init(|| {
                    history
                        .originals()
                        .iter()
                        .zip(hits)
                        .filter_map(|(item, hit)| hit.then_some(item.snapshot.id.as_str()))
                        .collect::<HashSet<_>>()
                });
                if item.members.is_empty() {
                    keys.contains(item.snapshot.id.as_str())
                } else {
                    query_filter.as_ref().is_ok_and(|f| f.matches(item, None))
                        || item
                            .members
                            .iter()
                            .any(|m| keys.contains(m.snapshot.id.as_str()))
                }
            })
        };

        let mut saved_uses = 0u64;
        let mut rows = std::mem::take(&mut self.view.model.rows);
        rows.clear();
        self.view.items.clear();
        self.view.action_targets.clear();
        self.view.order.clear();
        let reduce_motion = self.state.reduce_motion;
        let fast_closing = self.closing_after_tear.is_some();
        let claimed = &self.claimed;
        let claim_anims = &self.claim_anims;
        let tear_for = |id: &str| {
            Self::compute_tear_progress(claimed, claim_anims, reduce_motion, fast_closing, id)
        };

        if tab == "saved" {
            let saved_matches: Vec<_> = history
                .saved
                .iter()
                .filter(|i| {
                    global_undo::settings::in_category(i.category.as_str(), &fav_cat) && matches(i)
                })
                .collect();
            saved_uses = saved_matches.iter().map(|i| i.use_count as u64).sum();
            for (pos, item) in saved_matches.into_iter().enumerate() {
                let icon = self.icons.get(&item.snapshot.app);
                let base = if item.snapshot.kind == core::KIND_PROMPT
                    || item.snapshot.kind == core::KIND_CLIPBOARD
                {
                    "粘贴"
                } else {
                    "历史"
                };
                let reason = if item.category.is_empty() {
                    base.to_owned()
                } else {
                    format!("{base} · {}", item.category)
                };
                self.view.add_row(
                    &icon,
                    claimed,
                    &tear_for,
                    &mut rows,
                    item.clone(),
                    false,
                    &reason,
                    None,
                    !grouped && pos == 0,
                    true,
                );
            }
        } else if tab == "clipboard" {
            for item in history.clipboards.iter().filter(|i| matches(i)) {
                let icon = self.icons.get(&item.snapshot.app);
                self.view.add_row(
                    &icon,
                    claimed,
                    &tear_for,
                    &mut rows,
                    item.clone(),
                    false,
                    "复制",
                    None,
                    false,
                    false,
                );
            }
        } else if grouped {
            // 切换和搜索只改变展示，不能先过滤掉清空等边界，再跨过去合并。
            let mut sticky = Vec::new();
            let mut sections = Vec::new();
            for group in history
                .groups
                .iter()
                .filter(|g| filter.is_empty() || g.app == filter)
            {
                let mut shown = Vec::new();
                for row in history.grouped_rows(group) {
                    if !matches(row) {
                        continue;
                    }
                    if !query.is_empty()
                        && !row.members.is_empty()
                        && !query_filter.as_ref().is_ok_and(|f| f.matches(row, None))
                    {
                        // 当旧词只在原稿中时直接呈现命中的原件，避免用户粘贴到新版文字。
                        for m in
                            ranking::distinct_members(row.members.iter().filter(|m| matches(m)))
                        {
                            shown.push(Arc::new(m.clone()));
                        }
                    } else if row.snapshot.sticky_at > 0 {
                        sticky.push(row.clone());
                    } else {
                        shown.push(row.clone());
                    }
                }
                if !shown.is_empty() {
                    if !query.is_empty() {
                        shown.sort_by_key(|i| std::cmp::Reverse(i.active_at()));
                    }
                    sections.push((group, shown));
                }
            }
            sticky.sort_by_key(|i| std::cmp::Reverse(i.snapshot.sticky_at));
            for item in sticky {
                let icon = self.icons.get(&item.snapshot.app);
                self.view.add_row(
                    &icon, claimed, &tear_for, &mut rows, item, false, "", None, false, false,
                );
            }
            sections.sort_by_key(|(_, hits)| std::cmp::Reverse(hits[0].active_at()));
            for (group, shown) in sections {
                rows.push(DisplayRow::Heading {
                    key: String::new(),
                    title: group.title.clone(),
                });
                let icon = self.icons.get(&shown[0].snapshot.app);
                for item in shown {
                    let id = &item.snapshot.id;
                    if let Some(target) = group.action_target(id) {
                        self.view.action_targets.insert(id.clone(), target.clone());
                    }
                    self.view.add_row(
                        &icon, claimed, &tear_for, &mut rows, item, false, "", None, false, false,
                    );
                }
            }
        } else {
            // 全部显示按版本逐条列出。不得使用已去重的推荐列表或分组后的正文。
            for (i, item) in history.originals().iter().enumerate() {
                if (!filter.is_empty() && core::process_key(&item.snapshot.app) != filter)
                    || matching.as_ref().is_some_and(|hits| !hits[i])
                {
                    continue;
                }
                let icon = self.icons.get(&item.snapshot.app);
                let first = self.view.order.is_empty();
                let recent = item.snapshot.input_observed_at.is_some_and(|time| {
                    time <= item.snapshot.seen_at
                        && time >= history.minute * 600_000_000 - 3600 * core::TICKS_PER_SEC
                });
                self.view.add_row(
                    &icon,
                    claimed,
                    &tear_for,
                    &mut rows,
                    Arc::new(item.clone()),
                    recent,
                    "",
                    None,
                    first,
                    false,
                );
            }
        }

        #[cfg(test)]
        let prepared = Instant::now();
        let n = self.view.order.len();
        self.view
            .marked
            .retain(|key| self.view.items.contains_key(key));
        self.state.summary = if let Err(e) = query_filter {
            e
        } else if !self.view.marked.is_empty() {
            format!("已选 {} 条 · 回车粘贴", self.view.marked.len())
        } else if tab == "saved" {
            format!("{n} 条收藏 · 累计使用 {saved_uses} 次")
        } else if tab == "clipboard" {
            format!("共 {n} 条复制")
        } else {
            format!("共 {n} 条记录")
        };

        self.view.selected_index = self
            .view
            .selected
            .as_ref()
            .and_then(|s| self.view.order.iter().position(|k| k == s));
        if self.view.selected_index.is_none() && !self.view.order.is_empty() {
            let first = self.view.order[0].clone();
            self.view.selected = Some(first.clone());
            self.view.selected_index = Some(0);
            for row in &mut rows {
                if let DisplayRow::Ticket(t) = row {
                    if t.key() == first && self.view.marked.is_empty() {
                        t.selected = true;
                        break;
                    }
                }
            }
        }

        self.view.model.preview_lines = self.backend.state.lock().unwrap().settings.preview_lines;
        self.position_rows(rows);
        #[cfg(test)]
        let positioned = Instant::now();
        self.sync_visible_rows();
        #[cfg(test)]
        {
            self.last_refresh_phases = [
                (prepared - started).as_secs_f64() * 1000.0,
                (positioned - prepared).as_secs_f64() * 1000.0,
                positioned.elapsed().as_secs_f64() * 1000.0,
            ];
        }
        global_undo::metrics::record(
            "ui_refresh",
            None,
            started.elapsed(),
            n as u64,
            history.items.len() as u64,
        );
        self.invalidate_main();
    }

    fn position_rows(&mut self, rows: Vec<DisplayRow>) {
        self.view.row_positions.clear();
        let (mut y, mut ys) = (0.0_f32, std::mem::take(&mut self.view.model.ys));
        ys.clear();
        ys.reserve(rows.len());
        for (i, row) in rows.iter().enumerate() {
            let h = match row {
                DisplayRow::Heading { .. } => theme::GROUP_HEIGHT,
                DisplayRow::Ticket(t) => {
                    let is_image = t.item.snapshot.image.is_some();
                    if t.expanded {
                        if is_image {
                            theme::EXPANDED_IMAGE_HEIGHT
                        } else {
                            theme::EXPANDED_HEIGHT
                        }
                    } else if is_image {
                        theme::IMAGE_TICKET_HEIGHT
                    } else {
                        layout::text_row_height(t.hero, self.view.model.preview_lines)
                    }
                }
            };
            if matches!(row, DisplayRow::Ticket(_)) {
                self.view.row_positions.push((i, y, h));
            }
            ys.push((y, h));
            y += h;
        }
        self.state.list_total_h = y;
        self.clamp_list_scroll();
        self.clamp_strip_scroll();

        self.view.model.replace(rows, ys);
    }

    pub fn on_clip_avoid_tick(&mut self) {
        if !self.view.shown
            || self.user_moved
            || self.dragging
            || host_in_size_move()
            || self.menu_open.is_some()
            || self.headless
        {
            return;
        }
        let h = self.main_hwnd();
        if h != 0 {
            let own = d::rect(h);
            let clips = self.clipboards.scan(d::foreground(), false).to_vec();
            if clips.iter().any(|r| overlap(own, *r)) {
                let area = avoid_clipboards(own, d::work_area(own), d::window_scale(h), &clips);
                if (area.left, area.top) != (own.left, own.top) {
                    d::place(h, area, self.state.pinned || self.summoned);
                    self.placed_rect = Some(d::rect(h));
                }
            }
        }
    }

    pub fn tick(&mut self) {
        self.wake_flag
            .store(false, std::sync::atomic::Ordering::Release);
        let start = d::millis();
        global_undo::metrics::ui_tick(start, self.view.shown);
        if !self.headless {
            let (show, exit) = global_undo::platform::lifecycle::poll();
            if show {
                let _ = self.show_window();
            }
            if exit {
                if let Some(ref h) = self.host {
                    h.request_quit();
                }
            }
        }

        // A background database swap may be holding the state lock. Keep paint,
        // close and lock messages live, then refresh on the completion wake.
        if self.library_busy()
            && self.backend.state.busy()
            && !self.backend.signals.has_pending_lock()
        {
            if let Some(status) = self.library.status() {
                if self.state.status != status {
                    self.state.status = status.into();
                    self.invalidate_main();
                }
            }
            return;
        }
        for e in self.backend.events.try_iter().collect::<Vec<_>>() {
            match e {
                UiEvent::Shortcut { action, window } => {
                    if let Err(e) = self.handle_shortcut(&action, window) {
                        self.action_error(&e);
                    }
                }
                UiEvent::Summon(w, m) => {
                    self.close_menus(false);
                    self.summon(w, m);
                }
                UiEvent::TrayMenu(x, y) => self.open_settings_menu(POINT { x, y }),
                UiEvent::SystemLock => {
                    self.close_menus(false);
                    self.lock_vault_now();
                }
                UiEvent::Outside(w) => {
                    if d::pid(w) != std::process::id() {
                        if self.menu_open.is_some()
                            && self.menu_shown_at.elapsed() >= Duration::from_millis(180)
                        {
                            self.close_menus(false);
                        }
                        if !self.dragging
                            && self.view.shown
                            && !self.state.pinned
                            && self.closing_after_tear.is_none()
                        {
                            self.hide();
                        }
                    }
                }
                UiEvent::Click(x, y) => {
                    if self.menu_open.is_some() {
                        let mh = self.menu_hwnd(false);
                        let sh = self.menu_hwnd(true);
                        let in_menu = (mh != 0 && d::contains(d::rect(mh), x, y))
                            || (self.submenu_open.is_some()
                                && sh != 0
                                && d::contains(d::rect(sh), x, y));
                        if !in_menu {
                            let main_h = self.main_hwnd();
                            let in_main = self.view.shown
                                && main_h != 0
                                && d::contains(d::rect(main_h), x, y);
                            self.close_menus(in_main);
                            if !in_main
                                && !self.dragging
                                && self.view.shown
                                && !self.state.pinned
                                && self.closing_after_tear.is_none()
                                && !d::own_window_at(x, y)
                            {
                                self.hide();
                            }
                        }
                    } else {
                        let h = self.main_hwnd();
                        if !self.dragging
                            && self.view.shown
                            && !self.state.pinned
                            && self.closing_after_tear.is_none()
                            && h != 0
                            && !d::contains(d::rect(h), x, y)
                            && !d::own_window_at(x, y)
                        {
                            self.hide();
                        }
                    }
                }
                UiEvent::Quit => {
                    if let Some(ref h) = self.host {
                        h.request_quit();
                    }
                }
                UiEvent::Notice(s) => self.notice(&s),
                UiEvent::AutoStartChanged(on) => {
                    self.backend
                        .state
                        .lock()
                        .unwrap()
                        .settings
                        .start_with_windows = on;
                    self.backend.signals.autostart.store(on, Relaxed);
                    match self.save_settings() {
                        Ok(()) => self.notice(if on {
                            "已开启开机启动"
                        } else {
                            "已关闭开机启动"
                        }),
                        Err(e) => self.notice(&format!("启动任务已更新，设置保存失败：{e}")),
                    }
                }
                UiEvent::VaultFeedback {
                    configured,
                    locked,
                    done,
                    error,
                } => {
                    self.touch_ui();
                    let was_locking = self.state.locking;
                    self.state.locking = false;
                    self.state.vault_configured = configured;
                    self.state.locked = locked;
                    if locked {
                        self.scrub_sensitive_ui(true);
                    }
                    if done || (was_locking && locked) {
                        self.state.vault_mode.clear();
                        self.state.vault_error.clear();
                        self.state.vault_pass1.clear();
                        self.state.vault_pass2.clear();
                        self.backend.signals.popup_active_edit.store(false, Relaxed);
                        self.set_edit_focus_visual(None);
                        if let Some(ref h) = self.host {
                            h.blur_edits(false);
                        }
                    } else {
                        self.state.vault_error = error;
                    }
                    self.refresh(true);
                }
                UiEvent::PopupKey {
                    vk,
                    ctrl,
                    shift,
                    alt,
                } => {
                    self.handle_key(vk, ctrl, shift, alt, false);
                }
            }
        }

        self.poll_library();
        let events_done = d::millis();
        let (enabled, heartbeat, vault_configured, locked, auto_mins, failure) = {
            let s = self.backend.state.lock().unwrap();
            (
                s.enabled,
                s.heartbeat,
                s.vault_configured,
                s.locked,
                s.settings.auto_lock_minutes,
                s.error.then(|| s.status.clone()),
            )
        };
        if vault_configured
            && !locked
            && auto_mins > 0
            && self.last_ui_active.elapsed() >= Duration::from_secs(auto_mins as u64 * 60)
        {
            self.lock_vault_now();
        }
        if enabled
            && !self.demo
            && d::millis().saturating_sub(heartbeat) > 3000
            && self
                .last_stall_log
                .is_none_or(|at| at.elapsed() >= Duration::from_secs(10))
        {
            self.last_stall_log = Some(Instant::now());
            global_undo::metrics::log_event_async(
                "heartbeat_stall",
                &format!("lag_ms={}", d::millis().saturating_sub(heartbeat)),
            );
        }

        if self.view.shown {
            if let Some(ref mut err) = self.op_error {
                if err.shown_at.is_none() {
                    err.shown_at = Some(Instant::now());
                } else if err
                    .shown_at
                    .is_some_and(|t| t.elapsed() >= Duration::from_secs(6))
                {
                    self.op_error = None;
                }
            }
        }
        let active_op_error = self.op_error.as_ref().map(|e| e.message.as_str());
        let has_error = failure.is_some() || active_op_error.is_some();
        let new_status = failure
            .as_deref()
            .or(active_op_error)
            .or_else(|| {
                (!self.state.locked && enabled)
                    .then(|| self.library.status())
                    .flatten()
            })
            .unwrap_or(if self.state.locked {
                if enabled {
                    "已锁定 · 仍在记录"
                } else {
                    "已锁定 · 已暂停"
                }
            } else if self.demo {
                "演示模式"
            } else if enabled {
                "正在记录"
            } else {
                "已暂停"
            })
            .to_owned();
        let status_changed = self.state.enabled != enabled
            || self.state.error != has_error
            || self.state.status != new_status;
        self.state.enabled = enabled;
        self.state.error = has_error;
        if self
            .notice
            .as_ref()
            .is_some_and(|(_, until)| Instant::now() >= *until)
        {
            self.notice = None;
        }
        self.state.status = new_status;

        let state_done = d::millis();
        let icons_changed = self.icons.poll();
        let thumbs_changed = if self.state.locked || self.state.locking {
            self.thumbnails.clear();
            false
        } else {
            self.thumbnails.poll()
        };
        if self.view.shown {
            if self.closing_after_tear.is_none() {
                if thumbs_changed && !icons_changed {
                    self.sync_visible_rows();
                    if self.state.hover_tip.shown {
                        if let Some(ref hit) = self.state.hover_hit.clone() {
                            if let Some(tip) = self.build_hover_tip(hit) {
                                self.state.hover_tip = tip;
                            }
                        }
                    }
                    self.invalidate_main();
                }
                self.refresh(icons_changed && !self.view.search_debounce_pending);
            }
            if status_changed {
                self.invalidate_main();
            }
        }

        let list_done = d::millis();
        if !self.headless {
            if self.menu_open.is_some()
                && self.menu_activated
                && self.menu_shown_at.elapsed() >= Duration::from_millis(200)
            {
                let f = d::foreground();
                let mh = self.menu_hwnd(false);
                let sh = if self.submenu_open.is_some() {
                    self.menu_hwnd(true)
                } else {
                    0
                };
                if f != 0 && f != mh && f != sh {
                    self.close_menus(false);
                }
            }
            if self.view.shown
                && self.closing_after_tear.is_none()
                && self.menu_open.is_none()
                && !self.state.pinned
                && !self.dragging
                && !host_in_size_move()
                && self.shown_at.elapsed() >= Duration::from_millis(250)
            {
                let f = d::foreground();
                let own = d::pid(f) == std::process::id();
                if own && f != 0 {
                    self.popup_activated = true;
                }
                if f != 0 && !own {
                    let (clipboard_closed, allowed) =
                        if !self.popup_activated && self.summoned && !self.manual_popup {
                            let clips = self.clipboards.scan(f, false);
                            let allowed = f == self.target_ext.active_hwnd
                                || (self.summon_fg != 0 && f == self.summon_fg)
                                || clips.iter().any(|r| overlap(d::rect(f), *r));
                            (self.clipboard_seen && clips.is_empty(), allowed)
                        } else {
                            (false, false)
                        };
                    if should_dismiss_on_external_foreground(
                        self.popup_activated,
                        self.summoned,
                        self.manual_popup,
                        clipboard_closed,
                        allowed,
                    ) {
                        self.hide();
                    }
                }
            }
        }

        let placement_done = d::millis();
        if !self.headless && self.last_layout.elapsed() > Duration::from_secs(2) {
            self.update_appearance();
            self.remember();
            self.last_layout = Instant::now();
        }
        global_undo::metrics::ui_finished([
            start,
            events_done,
            state_done,
            list_done,
            placement_done,
            d::millis(),
        ]);
    }

    pub fn update_appearance(&mut self) {
        let mut appearance = d::appearance();
        match self.backend.state.lock().unwrap().settings.theme.as_str() {
            "dark" => appearance.0 = true,
            "light" => appearance.0 = false,
            _ => {}
        }
        if self.appearance != Some(appearance) {
            self.appearance = Some(appearance);
            self.state.dark = appearance.0;
            self.state.reduce_motion = appearance.1;
            self.menu_state.dark = appearance.0;
            self.submenu_state.dark = appearance.0;
            self.invalidate_main();
            self.invalidate_menu(false);
            self.invalidate_menu(true);
        }
    }

    pub fn remember(&mut self) {
        if self.headless {
            return;
        }
        let mut state = self.backend.state.lock().unwrap();
        let before_w = state.settings.widget.clone();
        let mode = state.settings.popup_position;
        if self.view.shown {
            let h = self.main_hwnd();
            if h != 0 {
                let r = d::rect(h);
                let (pw, ph) = (r.right - r.left, r.bottom - r.top);
                if pw > 0 && ph > 0 {
                    let sc = d::window_scale(h).max(1.0);
                    let (ww, wh) = (
                        (pw as f32 / sc).round() as i32,
                        (ph as f32 / sc).round() as i32,
                    );
                    if ww >= 240 && wh >= 240 {
                        let moved_without_hook = self.shown_at.elapsed()
                            >= Duration::from_millis(300)
                            && self.placed_rect.is_some_and(|p| {
                                (r.left - p.left).abs() > 4 || (r.top - p.top).abs() > 4
                            });
                        let moved = self.user_moved || moved_without_hook;
                        let keep_pos = !self.summoned || mode == PopupPosition::Previous;
                        let should_save_pos =
                            moved || (keep_pos && state.settings.widget.is_none());
                        let should_save_size = self.user_moved || state.settings.widget.is_none();
                        let mut w = state.settings.widget.clone().unwrap_or(Widget {
                            x: r.left,
                            y: r.top,
                            width: ww,
                            height: wh,
                            top_most: self.state.pinned,
                        });
                        if should_save_pos {
                            w.x = r.left;
                            w.y = r.top;
                            self.placed_rect = Some(r);
                        }
                        if should_save_size {
                            w.width = ww;
                            w.height = wh;
                            self.popup_size = (ww as f32, wh as f32);
                        }
                        w.top_most = self.state.pinned;
                        state.settings.widget = Some(w);
                        self.user_moved = false;
                    }
                }
            }
        }
        self.layout_dirty |= before_w != state.settings.widget;
        drop(state);
        if self.layout_dirty {
            if let Err(e) = self.save_settings() {
                self.notice(&format!("布局保存失败：{e}"));
            }
        }
    }

    fn save_settings(&mut self) -> Result<(), String> {
        let (settings, dir) = {
            let s = self.backend.state.lock().unwrap();
            (s.settings.clone(), s.dir.clone())
        };
        let res = settings.save(&dir);
        self.layout_dirty = res.is_err();
        res
    }

    pub fn clear_records(&mut self, keep_favorites: bool) {
        self.close_menus(true);
        if self.state.locking || self.backend.state.lock().unwrap().locked {
            self.notice("票夹已加密锁定，请先解锁后再清空");
            return;
        }
        if self.demo {
            self.backend.clear_demo_filtered(keep_favorites);
        } else {
            self.backend.command(Command::Clear { keep_favorites });
        }
        if !keep_favorites {
            self.scrub_sensitive_ui(true);
        } else {
            self.thumbnails.clear();
            self.clear_hover_tip();
            global_undo::platform::clipboard_image::cleanup_managed_temp_images();
        }
        self.refresh(true);
    }

    fn export(&mut self) -> Result<(), String> {
        let mut f = dialog::Form::new("导出明文记录", "选择文件…");
        f.note("导出文件包含所有可见记录的原文，其他人可以直接读取。如需保存图片、收藏与设置，请用「立即备份」。",3);
        let copy = f.check("同时复制到系统剪贴板（其他程序可能读取）", false);
        if !f.show(self)? {
            return Ok(());
        }
        let h = self.main_hwnd();
        let Some((path, kind)) = self.run_modal(|| export::destination(h)) else {
            return Ok(());
        };
        if self.backend.signals.has_pending_lock() || self.backend.state.lock().unwrap().locked {
            return Err("票夹已锁定，导出已取消".into());
        }
        let chains: Vec<_> = self.backend.state.lock().unwrap().visible_chains();
        let items = core::history_from(chains.iter().map(Arc::as_ref));
        let fmt_text = |i: &Item| -> String {
            if i.snapshot.kind == core::KIND_TYPO {
                let (dw, dc) = core::typo_display_pair(
                    &i.snapshot.text,
                    &i.snapshot.corrected,
                    &i.snapshot.context_before,
                    &i.snapshot.context_after,
                );
                format!("{dw} → {dc}")
            } else {
                i.snapshot.text.to_string()
            }
        };
        let data = match kind {
            3 => serde_json::to_string_pretty(
                &items
                    .iter()
                    .map(|i| {
                        serde_json::json!({
                            "Kind": i.kind_label(),
                            "Text": fmt_text(i),
                            "App": i.snapshot.app,
                            "Title": i.snapshot.title,
                            "At": ranking::local(i.snapshot.seen_at).to_rfc3339(),
                            "SnapshotId": i.snapshot.id,
                            "ContextBefore": i.snapshot.context_before,
                            "ContextAfter": i.snapshot.context_after,
                        })
                    })
                    .collect::<Vec<_>>(),
            )
            .unwrap_or_default(),
            2 => {
                let esc = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
                let mut out = String::from("\u{feff}类型,时间,应用,文字\r\n");
                for i in &items {
                    out.push_str(&format!(
                        "{},{},{},{}\r\n",
                        esc(i.kind_label()),
                        esc(&ranking::local(i.snapshot.seen_at).to_rfc3339()),
                        esc(&i.snapshot.app),
                        esc(&fmt_text(i))
                    ));
                }
                out
            }
            _ => items
                .iter()
                .map(|i| {
                    format!(
                        "[{}] {} · {}\r\n{}\r\n",
                        ranking::local(i.snapshot.seen_at).format("%Y-%m-%d %H:%M:%S"),
                        i.snapshot.app,
                        i.kind_label(),
                        fmt_text(i)
                    )
                })
                .collect::<Vec<_>>()
                .join("\r\n"),
        };
        std::fs::write(path, &data).map_err(|e| format!("未能保存明文记录（{e}）"))?;
        global_undo::metrics::log_event("export_records", None, "已保存");
        if f.checked(copy) {
            if data.len() > 16 * 1024 * 1024 {
                return Err("文件已保存，内容超过 16 MiB，未复制".into());
            }
            if self.backend.signals.has_pending_lock() {
                return Err("文件已保存，锁定时未复制".into());
            }
            d::copy(&data).map_err(|e| format!("文件已保存，复制未完成（{e}）"))?;
        }
        Ok(())
    }
}

pub fn populate_clear_confirm(
    menu_state: &mut MenuState,
    locked: bool,
    total: i32,
    saved: i32,
    keep_favorites: bool,
) {
    let normal = (total - saved).max(0);
    let target_count = if keep_favorites { normal } else { total };
    menu_state.clear_locked = locked;
    menu_state.clear_keep_favorites = keep_favorites;
    if locked {
        menu_state.clear_can_execute = false;
        menu_state.clear_summary =
            "票夹已加密锁定。\n请先输入主密码解锁票夹，再执行清空本地记录。".into();
        menu_state.clear_action_label = "去解锁票夹".into();
    } else {
        menu_state.clear_can_execute = target_count > 0;
        menu_state.clear_summary = if target_count == 0 {
            if keep_favorites && saved > 0 {
                "当前没有普通历史可清空；\n取消下方勾选可连同收藏一并清空。".into()
            } else {
                "当前没有可清空的本地记录。".into()
            }
        } else if keep_favorites {
            format!("将永久删除 {normal} 条普通历史，保留 {saved} 条收藏。\n删除后无法恢复。")
        } else {
            format!("警告：将永久删除全部 {total} 条记录（含 {saved} 条收藏）。\n删除后无法找回！")
        };
        menu_state.clear_action_label = if !menu_state.clear_can_execute {
            "无可清空项".into()
        } else if keep_favorites {
            format!("确认清空 ({normal})")
        } else {
            format!("全部清空 ({total})")
        };
    }
}

fn image_meta_matches(image: &Option<ImageMeta>, query_lower: &str) -> bool {
    let Some(im) = image else {
        return false;
    };
    format!(
        "{}x{} {}×{} {} {}",
        im.width, im.height, im.width, im.height, im.format, im.source_path
    )
    .to_lowercase()
    .contains(query_lower)
}

fn menu_row_y_at(items: &[MenuItemRow], target_idx: usize) -> f32 {
    let mut y = 41.0_f32;
    for (i, item) in items.iter().enumerate() {
        if i == target_idx {
            break;
        }
        y += if item.separator {
            theme::MENU_SEP_HEIGHT
        } else {
            theme::MENU_ROW_HEIGHT
        };
    }
    y
}

pub fn vk_to_char(vk: u32, shift: bool) -> Option<char> {
    if (0x41..=0x5a).contains(&vk) {
        let base = if shift { b'A' } else { b'a' };
        return Some((base + (vk as u8 - 0x41)) as char);
    }
    if (0x30..=0x39).contains(&vk) {
        const SHIFTED: [char; 10] = [')', '!', '@', '#', '$', '%', '^', '&', '*', '('];
        let idx = (vk - 0x30) as usize;
        return Some(if shift {
            SHIFTED[idx]
        } else {
            (b'0' + idx as u8) as char
        });
    }
    if (0x60..=0x69).contains(&vk) {
        return Some((b'0' + (vk - 0x60) as u8) as char);
    }
    if vk == 0x20 {
        return Some(' ');
    }
    unsafe {
        let mut kb = [0u8; 256];
        let _ = GetKeyboardState(&mut kb);
        kb[VK_SHIFT.0 as usize] = if shift { 0x80 } else { 0 };
        let scan = MapVirtualKeyW(vk, MAPVK_VK_TO_VSC);
        let mut out = [0u16; 4];
        let n = ToUnicode(vk, scan, Some(&kb), &mut out, 0);
        if n == 1 {
            if let Some(c) = char::from_u32(out[0] as u32).filter(|c| !c.is_control()) {
                return Some(c);
            }
        }
    }
    match (vk, shift) {
        (0xba, false) => Some(';'),
        (0xba, true) => Some(':'),
        (0xbb, false) => Some('='),
        (0xbb, true) => Some('+'),
        (0xbc, false) => Some(','),
        (0xbc, true) => Some('<'),
        (0xbd, false) => Some('-'),
        (0xbd, true) => Some('_'),
        (0xbe, false) => Some('.'),
        (0xbe, true) => Some('>'),
        (0xbf, false) => Some('/'),
        (0xbf, true) => Some('?'),
        (0xc0, false) => Some('`'),
        (0xc0, true) => Some('~'),
        (0xdb, false) => Some('['),
        (0xdb, true) => Some('{'),
        (0xdc, false) => Some('\\'),
        (0xdc, true) => Some('|'),
        (0xdd, false) => Some(']'),
        (0xdd, true) => Some('}'),
        (0xde, false) => Some('\''),
        (0xde, true) => Some('"'),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn menu_row(
    key: &str,
    label: &str,
    hint: &str,
    checked: bool,
    disabled: bool,
    danger: bool,
    submenu: bool,
    active: bool,
) -> MenuItemRow {
    MenuItemRow {
        key: key.into(),
        label: label.into(),
        hint: hint.into(),
        checked,
        disabled,
        danger,
        submenu,
        separator: false,
        active,
    }
}

fn menu_sep() -> MenuItemRow {
    MenuItemRow {
        separator: true,
        ..Default::default()
    }
}

pub(crate) fn place_menu(anchor: POINT, logical: (f32, f32), scale: f32, work: RECT) -> RECT {
    let scale = scale.max(1.0);
    let (pw, ph) = (
        (logical.0 * scale).round() as i32,
        (logical.1 * scale).round() as i32,
    );
    let x = if anchor.x + pw <= work.right {
        anchor.x
    } else {
        anchor.x - pw
    };
    let y = if anchor.y + ph <= work.bottom {
        anchor.y
    } else {
        anchor.y - ph
    };
    clamp_to_work(x, y, pw, ph, work)
}

// The wedge from the pointer's last parent-row position to the nearest
// child edge works for both left- and right-opening submenus.
fn aiming_at_submenu(start: POINT, point: POINT, child: RECT) -> bool {
    let edge = if start.x < child.left {
        child.left
    } else if start.x > child.right {
        child.right
    } else {
        return false;
    };
    let t = (point.x - start.x) as f32 / (edge - start.x) as f32;
    if !(0.0 < t && t <= 1.0) {
        return false;
    }
    let dy = (point.y - start.y) as f32;
    dy >= ((child.top - start.y) as f32 * t - 3.0)
        && dy <= ((child.bottom - start.y) as f32 * t + 3.0)
}
pub(crate) fn place_submenu(
    parent: RECT,
    row_y_logical: f32,
    logical: (f32, f32),
    scale: f32,
    work: RECT,
) -> RECT {
    let scale = scale.max(1.0);
    let (pw, ph) = (
        (logical.0 * scale).round() as i32,
        (logical.1 * scale).round() as i32,
    );
    let gap = (4.0 * scale).round() as i32;
    let x = if parent.right + gap + pw <= work.right {
        parent.right + gap
    } else if parent.left - gap - pw >= work.left {
        parent.left - gap - pw
    } else {
        work.right - pw
    };
    let desired_y =
        parent.top + (row_y_logical * scale).round() as i32 - (34.0 * scale).round() as i32;
    clamp_to_work(x, desired_y, pw, ph, work)
}

fn modal<T>(f: impl FnOnce() -> T) -> T {
    let _m = global_undo::metrics::ModalUi::start();
    f()
}

pub(crate) fn overlap(a: RECT, b: RECT) -> bool {
    a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top
}

pub(crate) fn rect_valid(r: RECT) -> bool {
    r.bottom > r.top && r.right > r.left
}

pub(crate) fn rect_in_window(r: RECT, win: RECT) -> bool {
    r.bottom > r.top
        && (!rect_valid(win)
            || overlap(
                RECT {
                    left: r.left,
                    top: r.top,
                    right: r.right.max(r.left + 1),
                    bottom: r.bottom,
                },
                win,
            ))
}

fn clamp_to_work(x: i32, y: i32, w: i32, h: i32, work: RECT) -> RECT {
    let x = x.clamp(work.left, (work.right - w).max(work.left));
    let y = y.clamp(work.top, (work.bottom - h).max(work.top));
    RECT {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    }
}

fn place_near_cursor(cursor: POINT, w: i32, h: i32, scale: f32, work: RECT) -> RECT {
    let gap = (8.0 * scale).round() as i32;
    let x = if cursor.x + gap + w <= work.right {
        cursor.x + gap
    } else if cursor.x - gap - w >= work.left {
        cursor.x - gap - w
    } else {
        work.right - w
    };
    let y = if cursor.y + gap + h <= work.bottom {
        cursor.y + gap
    } else if cursor.y - gap - h >= work.top {
        cursor.y - gap - h
    } else {
        work.bottom - h
    };
    clamp_to_work(x, y, w, h, work)
}

fn place_near_caret(anchor: RECT, w: i32, h: i32, scale: f32, work: RECT) -> RECT {
    let gap = (6.0 * scale).round() as i32;
    let work_h = (work.bottom - work.top).max(1);
    let anchor_h = anchor.bottom - anchor.top;
    let (x, y) = if anchor_h >= work_h * 3 / 5 {
        (anchor.right - w - gap, anchor.top + gap)
    } else if anchor.bottom + gap + h <= work.bottom {
        (anchor.left, anchor.bottom + gap)
    } else if anchor.top - gap - h >= work.top {
        (anchor.left, anchor.top - gap - h)
    } else if anchor.right + gap + w <= work.right {
        (anchor.right + gap, anchor.top)
    } else if anchor.left - gap - w >= work.left {
        (anchor.left - gap - w, anchor.top)
    } else {
        (anchor.left, anchor.bottom + gap)
    };
    clamp_to_work(x, y, w, h, work)
}

pub(crate) fn avoid_clipboards(area: RECT, work: RECT, scale: f32, clipboards: &[RECT]) -> RECT {
    if !clipboards.iter().any(|r| overlap(area, *r)) {
        return area;
    }
    let (w, h, gap) = (
        area.right - area.left,
        area.bottom - area.top,
        (12.0 * scale).round() as i32,
    );
    for pad in [gap, 0] {
        let (mut xs, mut ys) = (vec![area.left], vec![area.top]);
        for r in clipboards.iter().filter(|r| overlap(work, **r)) {
            xs.extend([r.right + pad, r.left - pad - w]);
            ys.extend([r.bottom + pad, r.top - pad - h]);
        }
        let mut best: Option<(i64, RECT)> = None;
        for &x in &xs {
            for &y in &ys {
                let c = clamp_to_work(x, y, w, h, work);
                if clipboards.iter().any(|o| overlap(c, *o)) {
                    continue;
                }
                let (dx, dy) = ((c.left - area.left) as i64, (c.top - area.top) as i64);
                let dist = dx * dx + dy * dy;
                if best.is_none_or(|(d, _)| dist < d) {
                    best = Some((dist, c));
                }
            }
        }
        if let Some((_, c)) = best {
            return c;
        }
    }
    area
}

pub(crate) fn resolve_placement(
    mode: PopupPosition,
    logical: (f32, f32),
    saved: Option<(i32, i32)>,
    cursor: Option<POINT>,
    caret: Option<RECT>,
    work_at: impl Fn(RECT) -> RECT,
    scale_at: impl Fn(RECT) -> f32,
) -> RECT {
    enum Source {
        Previous(i32, i32),
        Cursor(POINT),
        Caret(RECT),
        Center(RECT),
    }
    let pt_rect = |p: POINT| RECT {
        left: p.x,
        top: p.y,
        right: p.x + 1,
        bottom: p.y + 1,
    };
    let source = match mode {
        PopupPosition::Previous => match (saved, cursor) {
            (Some((x, y)), _) => Source::Previous(x, y),
            (None, Some(p)) => Source::Center(pt_rect(p)),
            (None, None) => Source::Center(RECT::default()),
        },
        PopupPosition::Cursor => match (cursor, saved) {
            (Some(p), _) => Source::Cursor(p),
            (None, Some((x, y))) => Source::Previous(x, y),
            (None, None) => Source::Center(RECT::default()),
        },
        PopupPosition::Caret => match (caret, cursor, saved) {
            (Some(a), _, _) => Source::Caret(a),
            (None, Some(p), _) => Source::Cursor(p),
            (None, None, Some((x, y))) => Source::Previous(x, y),
            (None, None, None) => Source::Center(RECT::default()),
        },
    };
    let anchor = match source {
        Source::Previous(x, y) => RECT {
            left: x,
            top: y,
            right: x + 1,
            bottom: y + 1,
        },
        Source::Cursor(p) => pt_rect(p),
        Source::Caret(a) | Source::Center(a) => a,
    };
    let work = work_at(anchor);
    let scale = scale_at(anchor).max(1.0);
    let (pw, ph) = (
        (logical.0 * scale).round() as i32,
        (logical.1 * scale).round() as i32,
    );
    match source {
        Source::Previous(x, y) => clamp_to_work(x, y, pw, ph, work),
        Source::Cursor(p) => place_near_cursor(p, pw, ph, scale, work),
        Source::Caret(a) => place_near_caret(a, pw, ph, scale, work),
        Source::Center(_) => clamp_to_work(
            work.left + (work.right - work.left - pw) / 2,
            work.top + (work.bottom - work.top - ph) / 2,
            pw,
            ph,
            work,
        ),
    }
}

pub(crate) fn popup_should_dismiss(
    own: bool,
    clipboard_closed: bool,
    target_or_clipboard: bool,
) -> bool {
    !own && (clipboard_closed || !target_or_clipboard)
}

pub(crate) fn should_dismiss_on_external_foreground(
    popup_activated: bool,
    summoned: bool,
    manual_popup: bool,
    clipboard_closed: bool,
    target_or_clipboard: bool,
) -> bool {
    if popup_activated {
        true
    } else if summoned && !manual_popup {
        popup_should_dismiss(false, clipboard_closed, target_or_clipboard)
    } else {
        false
    }
}

pub(crate) fn item_copy_text(item: &Item) -> String {
    let s = &item.snapshot;
    if s.kind == core::KIND_TYPO && !s.corrected.is_empty() {
        core::typo_display_pair(&s.text, &s.corrected, &s.context_before, &s.context_after).1
    } else {
        s.text.to_string()
    }
}

fn build_preview(key: &str, item: &Item, reason: &str) -> CachedPreview {
    let s = &item.snapshot;
    let time = ranking::local(s.seen_at).format("%H:%M").to_string();
    let uses_meta = if item.pinned {
        format!(" · 已用 {} 次", item.use_count)
    } else {
        String::new()
    };
    let meta = format!(
        "{} · {time} · {}{}{uses_meta}",
        item.kind_label(),
        s.app,
        if reason.is_empty() {
            String::new()
        } else {
            format!(" · {reason}")
        }
    );
    if s.kind == core::KIND_TYPO {
        let (dw, dc) =
            core::typo_display_pair(&s.text, &s.corrected, &s.context_before, &s.context_after);
        let headline = format!("{dw}  →  {dc}");
        let body = if !s.context_before.is_empty() || !s.context_after.is_empty() {
            format!(
                "{headline}\n{}「{} → {}」{}",
                tail_excerpt(&s.context_before, 10),
                s.text,
                s.corrected,
                excerpt(&s.context_after, 10)
            )
        } else {
            headline.clone()
        };
        let mut tooltip = format!("打字改错：{dw} → {dc}");
        if dw != s.text.as_ref() || dc != s.corrected {
            tooltip.push_str(&format!("\n改动片段：{} → {}", s.text, s.corrected));
        }
        if !s.title.trim().is_empty() {
            tooltip.push('\n');
            tooltip.push_str(&excerpt(s.title.trim(), 120));
        }
        if item.pinned {
            tooltip.push_str(&format!("\n已使用 {} 次", item.use_count));
        }
        if !s.context_before.is_empty() || !s.context_after.is_empty() {
            tooltip.push_str(&format!(
                "\n原位置：{}▏{}",
                tail_excerpt(&s.context_before, 40),
                excerpt(&s.context_after, 40)
            ));
        }
        return CachedPreview {
            snapshot: s.clone(),
            reason: reason.to_owned(),
            pinned: item.pinned,
            use_count: item.use_count,
            row: RecordRow {
                key: key.to_owned(),
                body,
                accessible_body: headline,
                time,
                kind: item.kind_label().into(),
                reason: reason.to_owned(),
                meta,
                app: s.app.clone(),
                tooltip,
                ..Default::default()
            },
        };
    }

    let normalized = if s.text.contains('\r') {
        Cow::Owned(s.text.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(s.text.as_ref())
    };
    let mut rest = normalized.as_ref();
    while let Some((line, after)) = rest.split_once('\n') {
        if line.trim().is_empty() {
            rest = after;
        } else {
            break;
        }
    }
    let clean = if rest.trim().is_empty() { "" } else { rest };
    let body = if clean.is_empty() && s.formats.is_some() {
        "富文本"
    } else if clean.is_empty() && s.image.is_none() && !s.text.is_empty() {
        if s.text.chars().all(|c| matches!(c, '\r' | '\n')) {
            "〔换行〕"
        } else {
            "〔空白字符〕"
        }
    } else {
        clean
    };
    let mut preview = excerpt(body, 300);
    if ranking::deleted_line_break(s) {
        preview = format!(
            "{}〔删除换行〕{}",
            tail_excerpt(&s.context_before, 18),
            excerpt(&s.context_after, 18)
        );
    }
    if !s.label.is_empty() && s.label.trim() != body.trim() {
        preview = format!("{}\n{preview}", excerpt(&s.label, 80));
    }
    if s.sticky_at > 0 {
        preview = format!("置顶 · {preview}");
    }
    let mut tooltip = if ranking::deleted_line_break(s) {
        "删除换行".to_owned()
    } else {
        excerpt(&s.text, 400)
    };
    if let Some(im) = s.image.as_ref() {
        tooltip.push_str(&format!(
            "\n尺寸：{}×{} ({})",
            im.width,
            im.height,
            format_image_badge(im)
        ));
    }
    if !s.title.trim().is_empty() {
        tooltip.push('\n');
        tooltip.push_str(&excerpt(s.title.trim(), 120));
    }
    if item.pinned {
        tooltip.push_str(&format!("\n已使用 {} 次", item.use_count));
    }
    if !s.context_before.is_empty() || !s.context_after.is_empty() {
        tooltip.push_str(&format!(
            "\n原位置：{}▏{}",
            tail_excerpt(&s.context_before, 40),
            excerpt(&s.context_after, 40)
        ));
    }
    CachedPreview {
        snapshot: s.clone(),
        reason: reason.to_owned(),
        pinned: item.pinned,
        use_count: item.use_count,
        row: RecordRow {
            key: key.to_owned(),
            body: joined_han_tail(&preview).into_owned(),
            accessible_body: preview,
            time,
            kind: item.kind_label().into(),
            reason: reason.to_owned(),
            meta,
            app: s.app.clone(),
            tooltip,
            ..Default::default()
        },
    }
}

pub(crate) fn excerpt(s: &str, limit: usize) -> String {
    let mut g = s.graphemes(true);
    let head: String = g.by_ref().take(limit).collect();
    if g.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

pub(crate) fn tail_excerpt(s: &str, limit: usize) -> String {
    let mut g = s.graphemes(true).rev();
    let mut tail: Vec<&str> = g.by_ref().take(limit).collect();
    tail.reverse();
    let body = tail.concat();
    if g.next().is_some() {
        format!("…{body}")
    } else {
        body
    }
}

pub(crate) fn joined_han_tail(s: &str) -> Cow<'_, str> {
    let trimmed = s.trim_end_matches([
        '。', '！', '？', '；', '：', '，', '、', '”', '’', '」', '』', '）', '】', '》',
    ]);
    let mut g = trimmed.grapheme_indices(true).rev();
    let (Some((_, third)), Some((_, second)), Some((start, first))) =
        (g.next(), g.next(), g.next())
    else {
        return s.into();
    };
    let han = |cluster: &str| {
        let mut chars = cluster.chars();
        chars.next().is_some_and(|c| {
            matches!(
                c,
                '\u{3400}'..='\u{4DBF}'
                    | '\u{4E00}'..='\u{9FFF}'
                    | '\u{F900}'..='\u{FAFF}'
                    | '\u{20000}'..='\u{2FFFF}'
                    | '\u{30000}'..='\u{323AF}'
            )
        }) && chars.all(|c| matches!(c, '\u{FE00}'..='\u{FE0F}' | '\u{E0100}'..='\u{E01EF}'))
    };
    if ![first, second, third].into_iter().all(han) {
        return s.into();
    }
    format!(
        "{}{first}\u{2060}{second}\u{2060}{third}{}",
        &s[..start],
        &s[trimmed.len()..]
    )
    .into()
}

fn write_canvas_bmp(canvas: &NativeCanvas, path: &Path) -> Result<(), String> {
    let (w, h) = canvas.size();
    if w == 0 || h == 0 {
        return Err("离屏画布尺寸无效".into());
    }
    let rgb = canvas.pixels_rgb8();
    let row_count = (w * h) as usize;
    if rgb.len() < row_count {
        return Err("离屏像素缓冲区不足".into());
    }
    let byte_size = w * h * 4;
    let mut out = Vec::with_capacity(54 + byte_size as usize);
    out.extend_from_slice(b"BM");
    for v in [
        54 + byte_size,
        0,
        54,
        40,
        w,
        h,
        (32 << 16) | 1,
        0,
        byte_size,
        0,
        0,
        0,
        0,
    ] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    for y in (0..h as usize).rev() {
        let row = &rgb[y * (w as usize)..(y + 1) * (w as usize)];
        for p in row {
            out.extend_from_slice(&[p.b, p.g, p.r, 255]);
        }
    }
    std::fs::write(path, out).map_err(|e| e.to_string())
}

fn seed_demo_clipboard_image(app: &mut App) {
    use global_undo::platform::clipboard_image::{encode_rgba_png, sha256_hex};
    let (w, h) = (96u32, 54u32);
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let r = (241u32.saturating_sub(y * 2)) as u8;
            let g = (194u32.saturating_sub(x)) as u8;
            let b = (50 + (x * 2).min(180)) as u8;
            rgba.extend_from_slice(&[r, g, b, 255]);
        }
    }
    if let Ok(png) = encode_rgba_png(w, h, &rgba) {
        let sha = sha256_hex(&png);
        let meta = ImageMeta {
            sha256: sha.clone(),
            width: w,
            height: h,
            byte_size: png.len() as u32,
            format: "PNG".into(),
            source_path: String::new(),
        };
        app.backend.command(Command::SaveFavoriteImage {
            formats: None,
            meta,
            png,
            desc: "[图片 96×54 · 合成演示截图]".into(),
            category: DEFAULT_FAVORITE_CATEGORY.into(),
        });
        let deadline = Instant::now() + Duration::from_millis(400);
        while Instant::now() < deadline {
            app.refresh(true);
            if app.thumbnails.poll() {
                app.sync_visible_rows();
                break;
            }
            if !app.thumbnails.has_in_flight() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn render_demo_snapshots(app: &mut App, dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let mut canvas = NativeCanvas::new()?;
    let scale = 1.25_f32;

    for (name, all, quick, width) in [
        ("front", false, false, 316.0_f32),
        ("back", true, false, 316.0),
        ("narrow", false, false, 248.0),
        ("quick", false, true, 310.0),
        ("claimed", false, true, 310.0),
        ("expanded", false, true, 310.0),
        ("filter", false, false, 316.0),
        ("empty", false, false, 316.0),
        ("error", false, false, 316.0),
        ("favorites", false, false, 316.0),
        ("clipboard", false, false, 316.0),
        ("locked", false, false, 316.0),
        ("menu_settings", false, false, 316.0),
        ("menu_submenu", false, false, 316.0),
        ("menu_clear", false, false, 316.0),
        ("multiple", false, false, 316.0),
        ("multiple_quick", false, true, 316.0),
        ("menu_ticket", false, false, 316.0),
        ("menu_data", false, false, 316.0),
        ("menu_tools", false, false, 316.0),
        ("menu_combined", false, false, 316.0),
        ("menu_special", false, false, 316.0),
        ("menu_extra", false, false, 316.0),
    ] {
        let file = dir.join(format!("{name}.bmp"));
        if name.starts_with("menu_") {
            app.state.vault_configured = false;
            app.state.locked = false;
            app.state.top_tab = "all".into();
            app.state.app_filter.clear();
            app.reset_and_refresh();
            let anchor = POINT { x: 100, y: 100 };
            let is_sub = match name {
                "menu_settings" => {
                    app.open_settings_menu(anchor);
                    false
                }
                "menu_data" | "menu_tools" => {
                    app.open_settings_menu(anchor);
                    app.open_submenu(
                        if name == "menu_data" {
                            SubmenuKind::Data
                        } else {
                            SubmenuKind::Tools
                        },
                        180.0,
                        false,
                    );
                    true
                }
                "menu_combined" | "menu_special" | "menu_extra" => {
                    app.view.marked = app
                        .view
                        .order
                        .iter()
                        .filter(|id| app.view.items[*id].snapshot.image.is_none())
                        .take(2)
                        .cloned()
                        .collect();
                    if let Some(k) = app
                        .view
                        .order
                        .iter()
                        .find(|id| app.view.marked.contains(*id))
                        .cloned()
                    {
                        app.open_ticket_menu(&k, anchor);
                    }
                    if name != "menu_combined" {
                        app.open_submenu(
                            if name == "menu_special" {
                                SubmenuKind::PasteOptions
                            } else {
                                SubmenuKind::TicketTools
                            },
                            180.0,
                            false,
                        );
                    }
                    name != "menu_combined"
                }
                "menu_submenu" => {
                    app.open_settings_menu(anchor);
                    app.open_submenu(SubmenuKind::Vault, 180.0, false);
                    true
                }
                "menu_clear" => {
                    app.open_settings_menu(anchor);
                    app.open_submenu(SubmenuKind::ClearConfirm, 296.0, false);
                    true
                }
                _ => {
                    if let Some(k) = app.view.order.first().cloned() {
                        app.open_ticket_menu(&k, anchor);
                    }
                    false
                }
            };
            let (mw, mh) = app.menu_size(is_sub);
            let (pw, ph) = ((mw * scale).round() as u32, (mh * scale).round() as u32);
            let mst = if is_sub {
                &app.submenu_state
            } else {
                &app.menu_state
            };
            canvas.render_menu(mst, pw, ph, scale)?;
            write_canvas_bmp(&canvas, &file)?;
            app.close_menus(false);
            continue;
        }

        let height = if quick { 400.0 } else { 424.0 };
        app.set_popup_size(width, height);
        app.state.quick = quick;
        app.state.showing_all = all;
        app.reset_and_refresh();
        let latest = app.view.order.first().cloned();
        match name {
            "multiple" | "multiple_quick" => {
                app.state.top_tab = "all".into();
                app.state.locked = false;
                app.state.status = "演示模式".into();
                app.state.vault_configured = false;
                app.state.query.clear();
                app.state.app_filter.clear();
                app.view.expanded.clear();
                app.claimed.clear();
                app.reset_and_refresh();
                app.view.marked = app
                    .view
                    .order
                    .iter()
                    .filter(|id| app.view.items[*id].snapshot.image.is_none())
                    .take(2)
                    .cloned()
                    .collect();
            }
            "quick" => {
                if let Some(k) = latest {
                    app.select_key(&k);
                }
            }
            "claimed" => {
                if let Some(id) =
                    latest.and_then(|k| app.view.items.get(&k).map(|i| i.snapshot.id.clone()))
                {
                    app.claimed.insert(id);
                }
            }
            "expanded" => {
                if let Some(k) = latest {
                    app.view.expanded.insert(k);
                }
            }
            "filter" => app.state.app_filter = "notepad".into(),
            "empty" => app.state.query = "合成截图：无匹配关键词".into(),
            "error" => {
                app.state.query.clear();
                app.state.app_filter.clear();
                app.view.expanded.clear();
                app.state.error = true;
                app.state.status = "保存失败 · 演示状态".into();
            }
            "favorites" => {
                app.state.error = false;
                app.state.status = "演示模式".into();
                {
                    let mut s = app.backend.state.lock().unwrap();
                    // Keep the favorites screenshot stable across randomized map order.
                    if let Some(cid) = s
                        .engine
                        .store
                        .chains
                        .values()
                        .max_by_key(|chain| chain.updated_at)
                        .map(|chain| chain.id.clone())
                    {
                        s.engine.set_pinned(&cid, true, core::now());
                    }
                }
                app.backend.command(Command::SaveFavorite {
                    formats: None,
                    text: "请先核对第一手代码与边界反例，给出最简可验证方案，等我确认后再写代码。"
                        .into(),
                    app: "剪贴板".into(),
                    category: DEFAULT_FAVORITE_CATEGORY.into(),
                });
                seed_demo_clipboard_image(app);
                app.state.query.clear();
                app.state.top_tab = "saved".into();
            }
            "clipboard" => {
                app.state.query.clear();
                app.state.top_tab = "clipboard".into();
            }
            "locked" => {
                app.state.top_tab = "all".into();
                app.state.app_filter.clear();
                app.state.vault_configured = true;
                app.state.locked = true;
                app.state.status = "已锁定 · 仍在记录".into();
            }
            _ => {}
        }
        if name.starts_with("multiple") {
            app.refresh(true);
        } else {
            app.reset_and_refresh();
        }
        for _ in 0..20 {
            if app.thumbnails.poll() {
                app.refresh(true);
            }
            if !app.thumbnails.has_in_flight() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let (pw, ph) = (
            (width * scale).round() as u32,
            (height * scale).round() as u32,
        );
        canvas.render_main(&app.state, pw, ph, scale)?;
        write_canvas_bmp(&canvas, &file)?;
    }

    // Also export a multi-stage tear kinematics verification sheet (4 distinct seeds & 4 tear phases).
    {
        app.state.vault_configured = false;
        app.state.locked = false;
        app.state.error = false;
        app.state.quick = true;
        app.state.showing_all = false;
        app.state.top_tab = "all".into();
        app.state.query.clear();
        app.state.app_filter.clear();
        app.set_popup_size(310.0, 420.0);
        app.reset_and_refresh();
        let stages = [0.28_f32, 0.54, 0.74, 1.0];
        let mut ti = 0usize;
        for r in &mut app.state.rows {
            if !r.header && ti < stages.len() {
                r.claimed = true;
                r.tear_progress = stages[ti];
                r.selected = ti == 0 || ti == 3;
                ti += 1;
            }
        }
        let (pw, ph) = (
            (310.0 * scale).round() as u32,
            (420.0 * scale).round() as u32,
        );
        canvas.render_main(&app.state, pw, ph, scale)?;
        write_canvas_bmp(&canvas, &dir.join("tear_stages.bmp"))?;
    }

    // Restore clean unlocked front state after snapshots
    app.state.vault_configured = false;
    app.state.locked = false;
    app.state.error = false;
    app.state.quick = false;
    app.state.showing_all = false;
    app.state.top_tab = "all".into();
    app.state.query.clear();
    app.state.app_filter.clear();
    app.set_popup_size(316.0, 424.0);
    app.reset_and_refresh();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]

    fn placement_is_idempotent_across_repeated_summons_and_modes() {
        let work = RECT {
            left: 0,
            top: 0,
            right: 2560,
            bottom: 1368,
        };
        let logical = (316.0, 424.0);
        for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            let saved = Some((920, 310));
            let first = resolve_placement(
                PopupPosition::Previous,
                logical,
                saved,
                None,
                None,
                |_| work,
                |_| scale,
            );
            for _ in 0..10 {
                let next = resolve_placement(
                    PopupPosition::Previous,
                    logical,
                    Some((first.left, first.top)),
                    None,
                    None,
                    |_| work,
                    |_| scale,
                );
                assert_eq!(
                    (next.left, next.top, next.right, next.bottom),
                    (first.left, first.top, first.right, first.bottom)
                );
            }
            assert_eq!((first.left, first.top), (920, 310));
        }
        let clamped = resolve_placement(
            PopupPosition::Previous,
            logical,
            Some((4000, 2000)),
            None,
            None,
            |_| work,
            |_| 1.5,
        );
        assert_eq!((clamped.right, clamped.bottom), (work.right, work.bottom));

        let cur_mid = POINT { x: 800, y: 400 };
        let a = resolve_placement(
            PopupPosition::Cursor,
            logical,
            Some((100, 100)),
            Some(cur_mid),
            None,
            |_| work,
            |_| 1.5,
        );
        let b = resolve_placement(
            PopupPosition::Cursor,
            logical,
            Some((100, 100)),
            Some(cur_mid),
            None,
            |_| work,
            |_| 1.5,
        );
        assert_eq!(
            (a.left, a.top, a.right, a.bottom),
            (b.left, b.top, b.right, b.bottom)
        );
        assert_eq!((a.left, a.top), (812, 412));

        let caret_top = RECT {
            left: 600,
            top: 200,
            right: 602,
            bottom: 224,
        };
        let below = resolve_placement(
            PopupPosition::Caret,
            logical,
            Some((100, 100)),
            Some(cur_mid),
            Some(caret_top),
            |_| work,
            |_| 1.5,
        );
        assert_eq!((below.left, below.top), (600, 224 + 9));

        let other_window = RECT {
            left: 800,
            top: 400,
            right: 1120,
            bottom: 840,
        };
        let shifted = avoid_clipboards(a, work, 1.5, &[other_window]);
        assert!(
            !overlap(shifted, other_window)
                && shifted.right <= work.right
                && shifted.left == other_window.right + 18
        );
    }

    #[test]
    fn clipboard_managers_leave_only_a_corner_or_an_exact_fit() {
        let work = RECT {
            left: -900,
            top: 0,
            right: 0,
            bottom: 750,
        };
        let original = RECT {
            left: -500,
            top: 250,
            right: -200,
            bottom: 550,
        };
        for edge in [-300, -345] {
            let clips = [
                RECT {
                    left: -900,
                    top: 0,
                    right: edge,
                    bottom: 750,
                },
                RECT {
                    left: -900,
                    top: 0,
                    right: 0,
                    bottom: 450,
                },
            ];
            let moved = avoid_clipboards(original, work, 1.5, &clips);
            assert!(clips.iter().all(|r| !overlap(moved, *r)));
            assert!(moved.right <= 0 && moved.bottom <= 750);
            let twice = avoid_clipboards(moved, work, 1.5, &clips);
            assert_eq!((moved.left, moved.top), (twice.left, twice.top));
        }
    }

    #[test]
    fn deleted_line_break_has_visible_preview_and_exact_copy() {
        for newline in ["\n", "\r\n", "\r", "\n\n"] {
            let row = Item {
                snapshot: core::Snapshot {
                    kind: core::KIND_DELETION,
                    text: newline.into(),
                    context_before: "前文".into(),
                    context_after: "后文".into(),
                    ..Default::default()
                }
                .into(),
                ..Default::default()
            };
            let preview = build_preview("removed", &row, "删除");
            assert!(preview.row.body.contains("删除换行"));
            assert_eq!(preview.row.accessible_body, "前文〔删除换行〕后文");
            assert_eq!(item_copy_text(&row), newline);
        }
    }

    #[test]
    fn grapheme_excerpts_and_preview_preserve_original_snapshot() {
        let zwj = "a👨‍👩‍👧‍👦e\u{301}b";
        assert_eq!(
            (excerpt(zwj, 3), excerpt(zwj, 4)),
            ("a👨‍👩‍👧‍👦e\u{301}…".into(), zwj.into())
        );
        assert_eq!(
            (tail_excerpt(zwj, 3), tail_excerpt(zwj, 4)),
            ("…👨‍👩‍👧‍👦e\u{301}b".into(), zwj.into())
        );
        let raw = "\r\n  \t \r\n\r  第一行\r\n第二行\r第三行";
        let item = Item {
            chain: "c1".into(),
            field_key: "f1".into(),
            snapshot: core::Snapshot {
                id: "s1".into(),
                text: raw.into(),
                app: "Notepad".into(),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        };
        let preview = build_preview("s1", &item, "");
        assert_eq!(
            preview.row.accessible_body.as_str(),
            "  第一行\n第二行\n第三行"
        );
        assert_eq!(preview.snapshot.text.as_ref(), raw);
    }

    #[test]
    fn vault_all_lock_triggers_hide_history_clear_thumbnails_and_report_pending_disk_writes() {
        use global_undo::core::{
            engine::Engine,
            store::Store,
            vault::{KdfParams, PasswordVault},
        };
        use global_undo::platform::clipboard_image::{encode_rgba_png, sha256_hex};

        let png = encode_rgba_png(4, 4, &[200u8; 64]).unwrap();
        let sha = sha256_hex(&png);

        for trigger in ["manual", "close", "idle", "session_lock", "suspend"] {
            let dir = std::env::temp_dir().join(format!("globalundo-lock-{}", core::id()));
            let backend = Backend::start(dir.clone(), true, None).unwrap();
            let vault = PasswordVault::create(
                &dir,
                "fixture",
                [],
                KdfParams {
                    m_cost_kib: 64,
                    t_cost: 1,
                    p_cost: 1,
                },
                0,
                0,
            )
            .unwrap();
            {
                let mut s = backend.state.lock().unwrap();
                s.vault = Some(vault);
                s.vault_configured = true;
                s.settings.auto_lock_minutes = if trigger == "close" { 0 } else { 5 };
                s.engine = Engine::new(Store::in_memory(Default::default()));
            }
            let mut app = App::new_headless(backend, dir.join("icons"), true);
            app.backend.command(Command::SaveFavoriteImage {
                formats: None,
                meta: ImageMeta {
                    sha256: sha.clone(),
                    width: 4,
                    height: 4,
                    byte_size: png.len() as u32,
                    format: "PNG".into(),
                    source_path: String::new(),
                },
                png: png.clone(),
                desc: "合成机密图片".into(),
                category: "提示词".into(),
            });
            app.refresh(true);
            let deadline = Instant::now() + Duration::from_millis(500);
            while app.thumbnails.cached_count() == 0 && Instant::now() < deadline {
                app.thumbnails.poll();
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(app.thumbnails.cached_count() >= 1);
            assert_eq!(app.state.saved_count, 1);

            let file = dir.join("vault.dat");
            let prior = dir.join("prior.dat");
            std::fs::rename(&file, &prior).unwrap();
            std::fs::create_dir(&file).unwrap();

            match trigger {
                "manual" => app.lock_vault_now(),
                "close" => {
                    app.view.shown = true;
                    app.hide();
                }
                "idle" => {
                    app.last_ui_active -= Duration::from_secs(301);
                    app.tick();
                }
                "session_lock" | "suspend" => {
                    app.backend.signals.request_system_lock();
                    app.tick();
                }
                _ => unreachable!(),
            }
            assert!(app.state.locking && app.view.items.is_empty(), "{trigger}");
            assert_eq!(
                app.thumbnails.cached_count(),
                0,
                "thumbnails must wipe immediately on lock"
            );
            app.tick();
            assert!(!app.state.locking && app.state.locked, "{trigger}");
            assert!(app.state.error && app.state.status.contains("保存失败"));
            assert_eq!(app.state.saved_count, 0);
            assert!(app
                .backend
                .state
                .lock()
                .unwrap()
                .vault
                .as_ref()
                .unwrap()
                .is_locked());

            std::fs::remove_dir(&file).unwrap();
            std::fs::rename(&prior, &file).unwrap();
            app.backend.command(Command::UnlockVault("fixture".into()));
            app.tick();
            assert!(!app.state.locked && !app.state.error);
            assert_eq!(app.state.saved_count, 1);
            drop(app);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn manual_tray_summon_and_menu_do_not_auto_dismiss_when_foreground_lock_denies_activation() {
        // Tray left-click (manual_popup=true, summoned=true) when SetForegroundWindow failed:
        // must NOT auto-dismiss on external foreground.
        assert!(!should_dismiss_on_external_foreground(
            false, true, true, false, false
        ));
        assert!(!should_dismiss_on_external_foreground(
            false, true, true, true, false
        ));
        // Desktop shortcut show_window (manual_popup=true, summoned=false) when not activated:
        assert!(!should_dismiss_on_external_foreground(
            false, false, true, false, false
        ));
        // Truly activated popup (popup_activated=true) still dismisses when user switches away:
        assert!(should_dismiss_on_external_foreground(
            true, true, true, false, false
        ));
        assert!(should_dismiss_on_external_foreground(
            true, false, true, false, false
        ));
        // Hotkey summon (manual_popup=false) stays open while on target/summon_fg/clipboard,
        // and dismisses when switching elsewhere or when companion clipboard closes:
        assert!(!should_dismiss_on_external_foreground(
            false, true, false, false, true
        ));
        assert!(should_dismiss_on_external_foreground(
            false, true, false, false, false
        ));
        assert!(should_dismiss_on_external_foreground(
            false, true, false, true, true
        ));
    }

    #[test]
    fn early_shell_deactivation_clears_manual_popup_activated_within_grace_window() {
        let dir = std::env::temp_dir().join(format!("globalundo-tray-grace-{}", core::id()));
        let backend = Backend::start(dir.clone(), true, None).unwrap();
        let mut app = App::new_headless(backend, dir.join("icons"), true);
        app.hide();
        app.summon(0, true);
        assert!(app.view.shown && app.manual_popup && app.popup_activated);
        // Simulate Windows 11 tray overflow closing right after open (< 250ms)
        app.on_main_deactivated();
        assert!(!app.popup_activated);
        // After 250ms grace expires, deactivation must leave popup_activated intact so switching away hides it
        app.popup_activated = true;
        app.shown_at = Instant::now() - Duration::from_millis(300);
        app.on_main_deactivated();
        assert!(app.popup_activated);
        drop(app);
        let _ = std::fs::remove_dir_all(dir);
    }
}
