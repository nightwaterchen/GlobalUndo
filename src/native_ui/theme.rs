//! Pure-Rust native visual tokens for GlobalUndo (light & dark themes + ticket geometry).
use windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Color {
    pub const TRANSPARENT: Self = Self {
        r: 0,
        g: 0,
        b: 0,
        a: 0,
    };

    pub const fn rgb(hex: u32) -> Self {
        Self {
            r: ((hex >> 16) & 0xff) as u8,
            g: ((hex >> 8) & 0xff) as u8,
            b: (hex & 0xff) as u8,
            a: 255,
        }
    }

    pub const fn rgba(hex: u32, a: u8) -> Self {
        Self {
            r: ((hex >> 16) & 0xff) as u8,
            g: ((hex >> 8) & 0xff) as u8,
            b: (hex & 0xff) as u8,
            a,
        }
    }

    pub fn to_d2d(self) -> D2D1_COLOR_F {
        D2D1_COLOR_F {
            r: self.r as f32 / 255.0,
            g: self.g as f32 / 255.0,
            b: self.b as f32 / 255.0,
            a: self.a as f32 / 255.0,
        }
    }

    pub const fn to_colorref(self) -> u32 {
        (self.r as u32) | ((self.g as u32) << 8) | ((self.b as u32) << 16)
    }

    pub const fn to_rgb_tuple(self) -> (u8, u8, u8) {
        (self.r, self.g, self.b)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    pub dark: bool,
    pub accent: Color,
    pub error: Color,
    pub error_hover: Color,
    pub error_pressed: Color,
    pub danger_ink: Color,
    pub top: Color,
    pub top_edge: Color,
    pub top_ink: Color,
    pub top_secondary: Color,
    pub top_hover: Color,
    pub top_pressed: Color,
    pub board_front: Color,
    pub board_back: Color,
    pub ground_ink: Color,
    pub muted: Color,
    pub raised: Color,
    pub border: Color,
    pub edge: Color,
    pub paper: Color,
    pub paper_hover: Color,
    pub paper_pressed: Color,
    pub stamp: Color,
    pub ink: Color,
    pub secondary: Color,
    pub stack_near: Color,
    pub stack_far: Color,
    pub evidence_bg: Color,
    pub evidence_ink: Color,
    pub uses_bg: Color,
}

impl Palette {
    pub const LIGHT: Self = Self {
        dark: false,
        accent: Color::rgb(0xf1c232),
        error: Color::rgb(0xb3261e),
        error_hover: Color::rgb(0xc93027),
        error_pressed: Color::rgb(0x941e17),
        danger_ink: Color::rgb(0xb3261e),
        top: Color::rgb(0xf1c232),
        top_edge: Color::rgb(0xd6a51e),
        top_ink: Color::rgb(0x2e1c0e),
        top_secondary: Color::rgb(0x573818),
        top_hover: Color::rgb(0xe8cd7e),
        top_pressed: Color::rgb(0xcfb15e),
        board_front: Color::rgb(0x6e4524),
        board_back: Color::rgb(0x4f321b),
        ground_ink: Color::rgb(0xfff3d6),
        muted: Color::rgb(0xe8cfa6),
        raised: Color::rgb(0x795436),
        border: Color::rgb(0x866546),
        edge: Color::rgb(0xbda55c),
        paper: Color::rgb(0xfff8e6),
        paper_hover: Color::rgb(0xfff1c4),
        paper_pressed: Color::rgb(0xebd7a3),
        stamp: Color::rgb(0x7a5a20),
        ink: Color::rgb(0x2e1c0e),
        secondary: Color::rgb(0x6b4a26),
        stack_near: Color::rgb(0xd7c895),
        stack_far: Color::rgb(0xa79962),
        evidence_bg: Color::rgb(0x2e1c0e),
        evidence_ink: Color::rgb(0xf1c232),
        uses_bg: Color::rgb(0xf4e2a8),
    };

    pub const DARK: Self = Self {
        dark: true,
        accent: Color::rgb(0xf1c232),
        error: Color::rgb(0xb3261e),
        error_hover: Color::rgb(0xc93027),
        error_pressed: Color::rgb(0x941e17),
        danger_ink: Color::rgb(0xff8a70),
        top: Color::rgb(0x4a370c),
        top_edge: Color::rgb(0x74581b),
        top_ink: Color::rgb(0xf6d774),
        top_secondary: Color::rgb(0xd9be72),
        top_hover: Color::rgb(0x654c16),
        top_pressed: Color::rgb(0x765a1d),
        board_front: Color::rgb(0x22160b),
        board_back: Color::rgb(0x18100a),
        ground_ink: Color::rgb(0xf7e9cc),
        muted: Color::rgb(0xd9c29a),
        raised: Color::rgb(0x4a3e26),
        border: Color::rgb(0x51462b),
        edge: Color::rgb(0x8a7740),
        paper: Color::rgb(0x4a3f1e),
        paper_hover: Color::rgb(0x5c4e24),
        paper_pressed: Color::rgb(0x665325),
        stamp: Color::rgb(0xe3c77a),
        ink: Color::rgb(0xf7e9cc),
        secondary: Color::rgb(0xd6c095),
        stack_near: Color::rgb(0x67552d),
        stack_far: Color::rgb(0x4e4022),
        evidence_bg: Color::rgb(0xf1c232),
        evidence_ink: Color::rgb(0x2e1c0e),
        uses_bg: Color::rgb(0x5e4b1c),
    };

    pub const fn for_dark(dark: bool) -> Self {
        if dark {
            Self::DARK
        } else {
            Self::LIGHT
        }
    }
}

pub const FONT_FAMILY: &str = "Microsoft YaHei UI";
pub const MONO_FONT_FAMILY: &str = "Consolas";

pub const WINDOW_NOTCH: f32 = 11.0;
pub const MENU_NOTCH: f32 = 8.0;
pub const GUTTER: f32 = 10.0;
pub const TICKET_CUT: f32 = 5.0;
pub const STUB_WIDTH: f32 = 48.0;
pub const TEAR_GAP: f32 = 8.0;
pub const ROW_SPACING: f32 = 5.0;

pub const STATUS_BAR_HEIGHT: f32 = 26.0;
pub const TITLE_BAR_HEIGHT: f32 = 38.0;
pub const TOP_TAB_HEIGHT: f32 = 28.0;
pub const SECOND_STRIP_HEIGHT: f32 = 28.0;
pub const APP_ICON_SLOT: f32 = 24.0;
pub const TOP_EDGE_HEIGHT: f32 = 2.0;
pub const BOTTOM_BAR_HEIGHT: f32 = 40.0;
pub const BOARD_PAD_X: f32 = 5.0;
pub const BOARD_CLAMP_HEIGHT: f32 = 7.0;

pub const TICKET_HEIGHT: f32 = 70.0;
pub const HERO_HEIGHT: f32 = 91.0;
pub const IMAGE_TICKET_HEIGHT: f32 = 104.0;
pub const EXPANDED_HEIGHT: f32 = 190.0;
pub const EXPANDED_IMAGE_HEIGHT: f32 = 230.0;
pub const GROUP_HEIGHT: f32 = 22.0;

pub const BODY_START: f32 = 56.0;
pub const BODY_TOP: f32 = 6.0;
pub const FOOTER_SPACE: f32 = 20.0;
pub const FOOTER_HEIGHT: f32 = 18.0;

pub const MENU_HEADER_HEIGHT: f32 = 28.0;
pub const MENU_ROW_HEIGHT: f32 = 27.0;
pub const MENU_SEP_HEIGHT: f32 = 9.0;
