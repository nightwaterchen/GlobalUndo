//! Pure-Rust native Direct2D / DirectWrite UI models, layout hit-testing, and offscreen/HDC renderer.
pub mod d2d;
pub mod layout;
pub mod theme;

use std::sync::Arc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rgb8Pixel {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LogicalRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl LogicalRect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct RgbaBuffer {
    pub width: u32,
    pub height: u32,
    /// Premultiplied BGRA8 pixels (`width * height * 4`), ready for Direct2D `B8G8R8A8_UNORM`.
    pub bgra_premul: Vec<u8>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RgbaImage(pub Option<Arc<RgbaBuffer>>);

impl RgbaImage {
    pub fn empty() -> Self {
        Self(None)
    }

    pub fn is_empty(&self) -> bool {
        self.0
            .as_ref()
            .is_none_or(|b| b.width == 0 || b.height == 0)
    }

    pub fn width(&self) -> u32 {
        self.0.as_ref().map_or(0, |b| b.width)
    }

    pub fn height(&self) -> u32 {
        self.0.as_ref().map_or(0, |b| b.height)
    }

    pub fn from_rgba8(width: u32, height: u32, rgba: &[u8]) -> Self {
        let expected = (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(4);
        if width == 0 || height == 0 || rgba.len() < expected {
            return Self(None);
        }
        let mut bgra = Vec::with_capacity(expected);
        for px in rgba[..expected].as_chunks::<4>().0 {
            let a = px[3] as u32;
            let b = ((px[2] as u32 * a + 127) / 255) as u8;
            let g = ((px[1] as u32 * a + 127) / 255) as u8;
            let r = ((px[0] as u32 * a + 127) / 255) as u8;
            bgra.extend_from_slice(&[b, g, r, px[3]]);
        }
        Self(Some(Arc::new(RgbaBuffer {
            width,
            height,
            bgra_premul: bgra,
        })))
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RecordRow {
    pub preview_lines: u8,
    pub key: String,
    pub body: String,
    pub accessible_body: String,
    pub time: String,
    pub app: String,
    pub kind: String,
    pub reason: String,
    pub meta: String,
    pub tooltip: String,
    pub icon: RgbaImage,
    pub thumbnail: RgbaImage,
    pub image_badge: String,
    pub shortcut_badge: String,
    pub is_image: bool,
    pub header: bool,
    pub hero: bool,
    pub recent: bool,
    pub claimed: bool,
    pub saved: bool,
    pub expanded: bool,
    pub selected: bool,
    pub show_uses: bool,
    pub count: i32,
    pub use_count: i32,
    pub y_px: f32,
    pub expanded_scroll_y: f32,
    /// Tear animation progress: `0.0` = intact, `(0.0..1.0)` = tearing from top to bottom, `1.0` = fully torn.
    /// Note: if `claimed == true` and `tear_progress <= 0.0`, renderer treats it as `1.0` for static tests.
    pub tear_progress: f32,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AppOption {
    pub key: String,
    pub label: String,
    pub initial: String,
    pub icon: RgbaImage,
    pub count: i32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CategoryOption {
    pub name: String,
    pub builtin: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MenuItemRow {
    pub key: String,
    pub label: String,
    pub hint: String,
    pub checked: bool,
    pub disabled: bool,
    pub danger: bool,
    pub submenu: bool,
    pub separator: bool,
    pub active: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct HoverTipState {
    pub shown: bool,
    pub rich: bool,
    pub text: String,
    pub hint: String,
    pub image: RgbaImage,
    pub anchor: LogicalRect,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MainState {
    pub dark: bool,
    pub reduce_motion: bool,
    pub quick: bool,
    pub enabled: bool,
    pub error: bool,
    pub pinned: bool,
    pub status: String,
    pub summary: String,
    pub filter_name: String,
    pub saved_count: i32,
    pub clipboard_count: i32,
    pub vault_configured: bool,
    pub locked: bool,
    pub locking: bool,
    pub vault_mode: String,
    pub vault_error: String,
    pub vault_pass1: String,
    pub vault_pass2: String,
    pub vault_focus_field: u8,
    pub query: String,
    pub search_focused: bool,
    pub top_tab: String,
    pub app_filter: String,
    pub fav_category: String,
    pub showing_all: bool,
    pub flipping: bool,
    pub flip_progress: f32,
    pub strip_scroll_x: f32,
    pub cat_edit_active: bool,
    pub cat_edit_mode: String,
    pub cat_edit_target: String,
    pub cat_edit_text: String,
    pub list_scroll_y: f32,
    pub list_total_h: f32,
    pub virtual_positioned: bool,
    pub rows: Vec<RecordRow>,
    pub apps: Vec<AppOption>,
    pub fav_categories: Vec<CategoryOption>,
    pub hover_hit: Option<MainHit>,
    pub pressed_hit: Option<MainHit>,
    pub hover_tip: HoverTipState,
}

impl Default for MainState {
    fn default() -> Self {
        Self {
            dark: false,
            reduce_motion: false,
            quick: false,
            enabled: true,
            error: false,
            pinned: false,
            status: "正在记录".into(),
            summary: String::new(),
            filter_name: String::new(),
            saved_count: 0,
            clipboard_count: 0,
            vault_configured: false,
            locked: false,
            locking: false,
            vault_mode: String::new(),
            vault_error: String::new(),
            vault_pass1: String::new(),
            vault_pass2: String::new(),
            vault_focus_field: 0,
            query: String::new(),
            search_focused: false,
            top_tab: "all".into(),
            app_filter: String::new(),
            fav_category: String::new(),
            showing_all: false,
            flipping: false,
            flip_progress: 0.0,
            strip_scroll_x: 0.0,
            cat_edit_active: false,
            cat_edit_mode: String::new(),
            cat_edit_target: String::new(),
            cat_edit_text: String::new(),
            list_scroll_y: 0.0,
            list_total_h: 0.0,
            virtual_positioned: true,
            rows: Vec::new(),
            apps: Vec::new(),
            fav_categories: Vec::new(),
            hover_hit: None,
            pressed_hit: None,
            hover_tip: HoverTipState::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MainHit {
    WindowDrag,
    PinButton,
    CloseButton,
    FlipButton,
    TopTab(&'static str),
    StripLeft,
    StripRight,
    AppChip(usize),
    FavAllChip,
    FavCategoryChip(String),
    AddCategoryButton,
    CategoryEditInput,
    GroupHeader { index: usize, key: String },
    TicketBody { index: usize, key: String },
    TicketFav { index: usize, key: String },
    TicketExpand { index: usize, key: String },
    SearchInput,
    ClearSearchButton,
    PasteFavoriteButton,
    VaultPass1Input,
    VaultPass2Input,
    VaultSubmitButton,
    VaultCancelButton,
    ListBackground,
    Background,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MenuState {
    pub dark: bool,
    pub menu_title: String,
    pub menu_badge: String,
    pub has_check_column: bool,
    pub danger_header: bool,
    pub confirm_clear: bool,
    pub clear_locked: bool,
    pub clear_keep_favorites: bool,
    pub clear_summary: String,
    pub clear_action_label: String,
    pub clear_can_execute: bool,
    pub items: Vec<MenuItemRow>,
    pub focused_index: i32,
    pub hover_hit: Option<MenuHit>,
    pub pressed_hit: Option<MenuHit>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuHit {
    Row {
        index: usize,
        key: String,
        row_y_tenths: i32,
    },
    ClearKeepFavoritesToggle,
    ClearConfirmButton,
    ClearCancelButton,
    ClearUnlockButton,
    CloseButton,
    Background,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct NativeEditRects {
    pub search: Option<LogicalRect>,
    pub category: Option<LogicalRect>,
    pub vault_pass1: Option<LogicalRect>,
    pub vault_pass2: Option<LogicalRect>,
}
