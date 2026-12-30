//! Pure-Rust Direct2D + DirectWrite -> 32bpp DIBSection renderer (supports both Win32 HDC BitBlt and headless pixel readback).
use super::layout::*;
use super::theme::{self, Color, Palette};
use super::*;
use std::collections::HashMap;
use std::ptr;
use windows::core::HSTRING;
use windows::Win32::Foundation::{D2DERR_RECREATE_TARGET, RECT};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_FIGURE_BEGIN_FILLED,
    D2D1_FIGURE_BEGIN_HOLLOW, D2D1_FIGURE_END_CLOSED, D2D1_FIGURE_END_OPEN, D2D1_PIXEL_FORMAT,
    D2D_RECT_F, D2D_SIZE_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Bitmap, ID2D1DCRenderTarget, ID2D1Factory, ID2D1PathGeometry,
    ID2D1SolidColorBrush, ID2D1StrokeStyle, D2D1_ANTIALIAS_MODE_ALIASED,
    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_ARC_SEGMENT, D2D1_ARC_SIZE_SMALL,
    D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, D2D1_BITMAP_PROPERTIES, D2D1_CAP_STYLE_FLAT,
    D2D1_CAP_STYLE_ROUND, D2D1_DASH_STYLE_CUSTOM, D2D1_DRAW_TEXT_OPTIONS_CLIP,
    D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_ELLIPSE, D2D1_FACTORY_TYPE_SINGLE_THREADED,
    D2D1_FEATURE_LEVEL_DEFAULT, D2D1_LAYER_OPTIONS_NONE, D2D1_LAYER_PARAMETERS,
    D2D1_LINE_JOIN_ROUND, D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_SOFTWARE,
    D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT, D2D1_STROKE_STYLE_PROPERTIES,
    D2D1_SWEEP_DIRECTION_CLOCKWISE, D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE,
    D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, IDWriteTextLayout,
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
    DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING,
    DWRITE_TEXT_METRICS, DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER,
    DWRITE_WORD_WRAPPING_NO_WRAP, DWRITE_WORD_WRAPPING_WRAP,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, SRCCOPY,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};

macro_rules! pt {
    ($x:expr, $y:expr) => {{
        let mut p = D2D1_ELLIPSE::default().point;
        p.X = $x;
        p.Y = $y;
        p
    }};
}

macro_rules! mat3x2 {
    ($m11:expr, $m12:expr, $m21:expr, $m22:expr, $m31:expr, $m32:expr) => {{
        let mut m = D2D1_LAYER_PARAMETERS::default().maskTransform;
        m.M11 = $m11;
        m.M12 = $m12;
        m.M21 = $m21;
        m.M22 = $m22;
        m.M31 = $m31;
        m.M32 = $m32;
        m
    }};
}

/// Generates a neat, uniform, equal-pitched triangular sawtooth sequence `(yi, depth_ratio)`
/// from `y0` to `y1` with a crisp 3.0px half-tooth pitch (6.0px full tooth period), matching
/// the original perforated ticket stub teeth without random distortion.
fn generate_neat_sawtooth(y0: f32, y1: f32) -> Vec<(f32, f32)> {
    if y1 <= y0 + 0.5 {
        return vec![(y0, 0.0), (y1.max(y0), 0.0)];
    }
    let half_pitch = 3.0_f32;
    let mut pts = Vec::with_capacity(((y1 - y0) / half_pitch) as usize + 3);
    pts.push((y0, 0.0));
    let mut y = y0;
    let mut valley = true;
    while y + half_pitch < y1 - 0.05 {
        y += half_pitch;
        pts.push((y, if valley { 1.0 } else { 0.0 }));
        valley = !valley;
    }
    let rem = (y1 - y).max(0.0);
    if rem > 0.05 {
        let prev_ratio = pts.last().map_or(0.0, |p| p.1);
        let target_ratio = if valley { 1.0 } else { 0.0 };
        let frac = (rem / half_pitch).clamp(0.0, 1.0);
        let end_ratio = prev_ratio + (target_ratio - prev_ratio) * frac;
        pts.push((y1, end_ratio));
    }
    pts
}

struct TearKinematics {
    tear_p: f32,
    tear_shift: f32,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct FontKey {
    mono: bool,
    weight_code: u8, // 0 = normal, 1 = semibold, 2 = bold
    size_tenths: u16,
}

struct GdiSurface {
    mem_dc: HDC,
    dib_bitmap: HBITMAP,
    old_bitmap: HGDIOBJ,
    dib_bits: *mut u8,
    phys_w: u32,
    phys_h: u32,
}

impl Drop for GdiSurface {
    fn drop(&mut self) {
        unsafe {
            if !self.mem_dc.is_invalid() {
                if !self.dib_bitmap.is_invalid() {
                    let _ = SelectObject(self.mem_dc, self.old_bitmap);
                    let _ = DeleteObject(self.dib_bitmap.into());
                    self.dib_bitmap = HBITMAP::default();
                }
                let _ = DeleteDC(self.mem_dc);
                self.mem_dc = HDC::default();
            }
        }
        self.dib_bits = ptr::null_mut();
    }
}

struct ComStaGuard(bool);
impl Drop for ComStaGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

pub struct NativeCanvas {
    // Rust drops struct fields in declaration order:
    // 1. All Direct2D/DirectWrite COM interfaces drop FIRST while `surface` and COM are alive;
    // 2. `surface` destroys the bound GDI DIB/HDC AFTER `dc_target` is released;
    // 3. `_com` calls `CoUninitialize` LAST after every COM object is released.
    dc_target: ID2D1DCRenderTarget,
    dashed_stroke: ID2D1StrokeStyle,
    round_stroke: ID2D1StrokeStyle,
    fonts: HashMap<FontKey, IDWriteTextFormat>,
    dwrite_factory: IDWriteFactory,
    d2d_factory: ID2D1Factory,
    surface: GdiSurface,
    _com: ComStaGuard,
}

#[inline]
fn d2d_rect(r: LogicalRect) -> D2D_RECT_F {
    D2D_RECT_F {
        left: r.x,
        top: r.y,
        right: r.x + r.w.max(0.0),
        bottom: r.y + r.h.max(0.0),
    }
}

#[inline]
fn d2d_rounded(r: LogicalRect, radius: f32) -> D2D1_ROUNDED_RECT {
    D2D1_ROUNDED_RECT {
        rect: d2d_rect(r),
        radiusX: radius,
        radiusY: radius,
    }
}

#[inline]
fn with_alpha(c: Color, alpha: u8) -> Color {
    Color {
        r: c.r,
        g: c.g,
        b: c.b,
        a: alpha,
    }
}

impl NativeCanvas {
    fn dc_target_props() -> D2D1_RENDER_TARGET_PROPERTIES {
        D2D1_RENDER_TARGET_PROPERTIES {
            // `ID2D1DCRenderTarget` always targets a CPU GDI `CreateDIBSection`; using explicit
            // software rasterization avoids initializing D3D11/DXGI/NVIDIA driver worker pools
            // (~60 idle threads & overlay injection hooks) while keeping crisp DirectWrite text.
            r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
        }
    }

    pub fn share(&self) -> Result<Self, String> {
        unsafe {
            let com_guard = ComStaGuard(CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok());
            let props = Self::dc_target_props();
            let dc_target = self
                .d2d_factory
                .CreateDCRenderTarget(&props)
                .map_err(|e| format!("CreateDCRenderTarget failed: {e}"))?;
            let mem_dc = CreateCompatibleDC(None);
            if mem_dc.is_invalid() {
                return Err("CreateCompatibleDC failed".into());
            }
            Ok(Self {
                dc_target,
                dashed_stroke: self.dashed_stroke.clone(),
                round_stroke: self.round_stroke.clone(),
                fonts: HashMap::new(),
                dwrite_factory: self.dwrite_factory.clone(),
                d2d_factory: self.d2d_factory.clone(),
                surface: GdiSurface {
                    mem_dc,
                    dib_bitmap: HBITMAP::default(),
                    old_bitmap: HGDIOBJ::default(),
                    dib_bits: ptr::null_mut(),
                    phys_w: 0,
                    phys_h: 0,
                },
                _com: com_guard,
            })
        }
    }

    pub fn new() -> Result<Self, String> {
        unsafe {
            let com_guard = ComStaGuard(CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok());

            let d2d_factory: ID2D1Factory =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)
                    .map_err(|e| format!("D2D1CreateFactory failed: {e}"))?;

            let dwrite_factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)
                .map_err(|e| format!("DWriteCreateFactory failed: {e}"))?;

            let props = Self::dc_target_props();
            let dc_target = d2d_factory
                .CreateDCRenderTarget(&props)
                .map_err(|e| format!("CreateDCRenderTarget failed: {e}"))?;

            let dash_props = D2D1_STROKE_STYLE_PROPERTIES {
                startCap: D2D1_CAP_STYLE_FLAT,
                endCap: D2D1_CAP_STYLE_FLAT,
                dashCap: D2D1_CAP_STYLE_FLAT,
                lineJoin: D2D1_LINE_JOIN_ROUND,
                miterLimit: 4.0,
                dashStyle: D2D1_DASH_STYLE_CUSTOM,
                dashOffset: 0.0,
            };
            let dashes = [3.0_f32, 2.5_f32];
            let dashed_stroke = d2d_factory
                .CreateStrokeStyle(&dash_props, Some(&dashes))
                .map_err(|e| format!("CreateStrokeStyle(dashed) failed: {e}"))?;

            let round_props = D2D1_STROKE_STYLE_PROPERTIES {
                startCap: D2D1_CAP_STYLE_ROUND,
                endCap: D2D1_CAP_STYLE_ROUND,
                dashCap: D2D1_CAP_STYLE_ROUND,
                lineJoin: D2D1_LINE_JOIN_ROUND,
                miterLimit: 4.0,
                ..Default::default()
            };
            let round_stroke = d2d_factory
                .CreateStrokeStyle(&round_props, None)
                .map_err(|e| format!("CreateStrokeStyle(round) failed: {e}"))?;

            let mem_dc = CreateCompatibleDC(None);
            if mem_dc.is_invalid() {
                return Err("CreateCompatibleDC failed".into());
            }

            Ok(Self {
                dc_target,
                dashed_stroke,
                round_stroke,
                fonts: HashMap::new(),
                dwrite_factory,
                d2d_factory,
                surface: GdiSurface {
                    mem_dc,
                    dib_bitmap: HBITMAP::default(),
                    old_bitmap: HGDIOBJ::default(),
                    dib_bits: ptr::null_mut(),
                    phys_w: 0,
                    phys_h: 0,
                },
                _com: com_guard,
            })
        }
    }

    fn ensure_surface(&mut self, phys_w: u32, phys_h: u32) -> Result<(), String> {
        let w = phys_w.max(1);
        let h = phys_h.max(1);
        unsafe {
            if self.surface.dib_bitmap.is_invalid()
                || self.surface.phys_w != w
                || self.surface.phys_h != h
            {
                if !self.surface.dib_bitmap.is_invalid() {
                    let _ = SelectObject(self.surface.mem_dc, self.surface.old_bitmap);
                    let _ = DeleteObject(self.surface.dib_bitmap.into());
                    self.surface.dib_bitmap = HBITMAP::default();
                    self.surface.dib_bits = ptr::null_mut();
                    self.surface.phys_w = 0;
                    self.surface.phys_h = 0;
                }

                let bmi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: w as i32,
                        biHeight: -(h as i32), // Top-down 32bpp BGRA DIB
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };

                let mut bits: *mut std::ffi::c_void = ptr::null_mut();
                let bmp = CreateDIBSection(
                    Some(self.surface.mem_dc),
                    &bmi,
                    DIB_RGB_COLORS,
                    &mut bits,
                    None,
                    0,
                )
                .map_err(|e| format!("CreateDIBSection({w}x{h}) failed: {e}"))?;
                if bmp.is_invalid() || bits.is_null() {
                    return Err("CreateDIBSection returned null bitmap".into());
                }

                self.surface.old_bitmap = SelectObject(self.surface.mem_dc, bmp.into());
                self.surface.dib_bitmap = bmp;
                self.surface.dib_bits = bits as *mut u8;
                self.surface.phys_w = w;
                self.surface.phys_h = h;
            }

            let byte_len = (self.surface.phys_w as usize)
                .saturating_mul(self.surface.phys_h as usize)
                .saturating_mul(4);
            if !self.surface.dib_bits.is_null() && byte_len > 0 {
                std::slice::from_raw_parts_mut(self.surface.dib_bits, byte_len).fill(0);
            }

            let rc = RECT {
                left: 0,
                top: 0,
                right: self.surface.phys_w as i32,
                bottom: self.surface.phys_h as i32,
            };
            self.dc_target
                .BindDC(self.surface.mem_dc, &rc)
                .map_err(|e| format!("ID2D1DCRenderTarget::BindDC failed: {e}"))?;
        }
        Ok(())
    }

    fn brush(&self, color: Color) -> Result<ID2D1SolidColorBrush, String> {
        unsafe {
            let c: D2D1_COLOR_F = color.to_d2d();
            self.dc_target
                .CreateSolidColorBrush(&c, None)
                .map_err(|e| format!("CreateSolidColorBrush failed: {e}"))
        }
    }

    fn get_font(
        &mut self,
        mono: bool,
        weight_code: u8,
        size: f32,
    ) -> Result<IDWriteTextFormat, String> {
        let size_tenths = (size.max(6.0) * 10.0).round() as u16;
        let key = FontKey {
            mono,
            weight_code,
            size_tenths,
        };
        if let Some(fmt) = self.fonts.get(&key) {
            return Ok(fmt.clone());
        }
        let family = if mono {
            theme::MONO_FONT_FAMILY
        } else {
            theme::FONT_FAMILY
        };
        let weight = match weight_code {
            2 => DWRITE_FONT_WEIGHT_BOLD,
            1 => DWRITE_FONT_WEIGHT_SEMI_BOLD,
            _ => DWRITE_FONT_WEIGHT_NORMAL,
        };
        let fmt = unsafe {
            let family_h = HSTRING::from(family);
            let locale_h = HSTRING::from("zh-CN");
            self.dwrite_factory
                .CreateTextFormat(
                    &family_h,
                    None,
                    weight,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size_tenths as f32 / 10.0,
                    &locale_h,
                )
                .map_err(|e| format!("CreateTextFormat failed: {e}"))?
        };
        self.fonts.insert(key, fmt.clone());
        Ok(fmt)
    }

    fn build_notched_window_path(
        &self,
        w: f32,
        h: f32,
        notch: f32,
    ) -> Result<ID2D1PathGeometry, String> {
        unsafe {
            let path = self
                .d2d_factory
                .CreatePathGeometry()
                .map_err(|e| format!("CreatePathGeometry failed: {e}"))?;
            let sink = path.Open().map_err(|e| format!("Path::Open failed: {e}"))?;
            let r = notch.min(w * 0.45).min(h * 0.45).max(0.0);

            if r <= 0.01 {
                sink.BeginFigure(pt!(0.0, 0.0), D2D1_FIGURE_BEGIN_FILLED);
                sink.AddLine(pt!(w, 0.0));
                sink.AddLine(pt!(w, h));
                sink.AddLine(pt!(0.0, h));
                sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            } else {
                sink.BeginFigure(pt!(r, 0.0), D2D1_FIGURE_BEGIN_FILLED);
                sink.AddLine(pt!(w - r, 0.0));
                sink.AddArc(&D2D1_ARC_SEGMENT {
                    point: pt!(w, r),
                    size: D2D_SIZE_F {
                        width: r,
                        height: r,
                    },
                    rotationAngle: 0.0,
                    sweepDirection: D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE,
                    arcSize: D2D1_ARC_SIZE_SMALL,
                });
                sink.AddLine(pt!(w, h - r));
                sink.AddArc(&D2D1_ARC_SEGMENT {
                    point: pt!(w - r, h),
                    size: D2D_SIZE_F {
                        width: r,
                        height: r,
                    },
                    rotationAngle: 0.0,
                    sweepDirection: D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE,
                    arcSize: D2D1_ARC_SIZE_SMALL,
                });
                sink.AddLine(pt!(r, h));
                sink.AddArc(&D2D1_ARC_SEGMENT {
                    point: pt!(0.0, h - r),
                    size: D2D_SIZE_F {
                        width: r,
                        height: r,
                    },
                    rotationAngle: 0.0,
                    sweepDirection: D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE,
                    arcSize: D2D1_ARC_SIZE_SMALL,
                });
                sink.AddLine(pt!(0.0, r));
                sink.AddArc(&D2D1_ARC_SEGMENT {
                    point: pt!(r, 0.0),
                    size: D2D_SIZE_F {
                        width: r,
                        height: r,
                    },
                    rotationAngle: 0.0,
                    sweepDirection: D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE,
                    arcSize: D2D1_ARC_SIZE_SMALL,
                });
                sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            }
            sink.Close()
                .map_err(|e| format!("Sink::Close failed: {e}"))?;
            Ok(path)
        }
    }

    fn build_octagon_path(&self, r: LogicalRect, cut: f32) -> Result<ID2D1PathGeometry, String> {
        unsafe {
            let path = self
                .d2d_factory
                .CreatePathGeometry()
                .map_err(|e| format!("CreatePathGeometry failed: {e}"))?;
            let sink = path.Open().map_err(|e| format!("Path::Open failed: {e}"))?;
            let c = cut.min(r.w * 0.4).min(r.h * 0.4).max(0.0);
            let x0 = r.x;
            let y0 = r.y;
            let x1 = r.x + r.w;
            let y1 = r.y + r.h;

            sink.BeginFigure(pt!(x0 + c, y0), D2D1_FIGURE_BEGIN_FILLED);
            sink.AddLine(pt!(x1 - c, y0));
            sink.AddLine(pt!(x1, y0 + c));
            sink.AddLine(pt!(x1, y1 - c));
            sink.AddLine(pt!(x1 - c, y1));
            sink.AddLine(pt!(x0 + c, y1));
            sink.AddLine(pt!(x0, y1 - c));
            sink.AddLine(pt!(x0, y0 + c));
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            sink.Close()
                .map_err(|e| format!("Sink::Close failed: {e}"))?;
            Ok(path)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_ticket_geometry(
        &self,
        row: &RecordRow,
        card: LogicalRect,
        reduce_motion: bool,
        paper_b: &ID2D1SolidColorBrush,
        edge_b: &ID2D1SolidColorBrush,
        board_b: &ID2D1SolidColorBrush,
        outline_b: &ID2D1SolidColorBrush,
        outline_width: f32,
    ) -> Result<TearKinematics, String> {
        let tear_p = if row.tear_progress > 0.0 {
            row.tear_progress.clamp(0.0, 1.0)
        } else if row.claimed {
            1.0
        } else {
            0.0
        };

        let x0 = card.x;
        let y0 = card.y;
        let x1 = card.x + card.w;
        let y1 = card.y + card.h;
        let c = theme::TICKET_CUT
            .min(card.w * 0.35)
            .min(card.h * 0.35)
            .max(0.0);
        let notch_r = 4.0_f32.min(card.h * 0.15).max(1.0);
        let stub_x = (card.x + theme::STUB_WIDTH)
            .min(x1 - 20.0)
            .max(x0 + c + notch_r + 2.0);

        // Intact ticket (tear_p == 0.0)
        if tear_p <= 0.001 {
            let oct = self.build_octagon_path(card, theme::TICKET_CUT)?;
            let top_arc = self.build_semicircle_arc(stub_x, y0, notch_r, true)?;
            let bot_arc = self.build_semicircle_arc(stub_x, y1, notch_r, false)?;
            unsafe {
                self.dc_target.FillGeometry(&oct, paper_b, None);
                self.dc_target.DrawLine(
                    pt!(stub_x, y0 + 5.0),
                    pt!(stub_x, y1 - 5.0),
                    edge_b,
                    1.0,
                    Some(&self.dashed_stroke),
                );
                let top_cut = D2D1_ELLIPSE {
                    point: pt!(stub_x, y0),
                    radiusX: notch_r,
                    radiusY: notch_r,
                };
                let bot_cut = D2D1_ELLIPSE {
                    point: pt!(stub_x, y1),
                    radiusX: notch_r,
                    radiusY: notch_r,
                };
                self.dc_target.FillEllipse(&top_cut, board_b);
                self.dc_target.FillEllipse(&bot_cut, board_b);
                self.dc_target.DrawGeometry(&top_arc, edge_b, 1.0, None);
                self.dc_target.DrawGeometry(&bot_arc, edge_b, 1.0, None);
                self.dc_target
                    .DrawGeometry(&oct, outline_b, outline_width, None);
            }
            return Ok(TearKinematics {
                tear_p: 0.0,
                tear_shift: 0.0,
            });
        }

        // Neat horizontal sawtooth separation (matching classic perforated stub teeth).
        let ease = if reduce_motion || tear_p >= 0.999 {
            1.0
        } else {
            1.0 - (1.0 - tear_p).powi(3)
        };
        let tear = theme::TEAR_GAP * ease;
        let amp = 3.0_f32 * (tear_p * 2.5).clamp(0.0, 1.0);
        let body_left = (stub_x + tear).min(x1 - c - 4.0);
        let teeth = generate_neat_sawtooth(y0, y1);

        unsafe {
            // Left stub filled polygon with neat inward sawtooth along `stub_x`
            let left_stub = self
                .d2d_factory
                .CreatePathGeometry()
                .map_err(|e| format!("CreatePathGeometry failed: {e}"))?;
            {
                let sink = left_stub.Open().map_err(|e| format!("Open failed: {e}"))?;
                sink.BeginFigure(pt!(x0 + c, y0), D2D1_FIGURE_BEGIN_FILLED);
                sink.AddLine(pt!(stub_x, y0));
                for &(yi, ratio) in &teeth[1..] {
                    sink.AddLine(pt!(stub_x - amp * ratio, yi));
                }
                sink.AddLine(pt!(x0 + c, y1));
                sink.AddLine(pt!(x0, y1 - c));
                sink.AddLine(pt!(x0, y0 + c));
                sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                sink.Close().map_err(|e| format!("Close failed: {e}"))?;
            }

            // Right body filled polygon with symmetric neat inward sawtooth along `body_left`
            let right_body = self
                .d2d_factory
                .CreatePathGeometry()
                .map_err(|e| format!("CreatePathGeometry failed: {e}"))?;
            {
                let last_ratio = teeth.last().map_or(0.0, |p| p.1);
                let sink = right_body.Open().map_err(|e| format!("Open failed: {e}"))?;
                sink.BeginFigure(pt!(body_left, y0), D2D1_FIGURE_BEGIN_FILLED);
                sink.AddLine(pt!(x1 - c, y0));
                sink.AddLine(pt!(x1, y0 + c));
                sink.AddLine(pt!(x1, y1 - c));
                sink.AddLine(pt!(x1 - c, y1));
                sink.AddLine(pt!(body_left + amp * last_ratio, y1));
                for &(yi, ratio) in teeth[..teeth.len() - 1].iter().rev() {
                    sink.AddLine(pt!(body_left + amp * ratio, yi));
                }
                sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                sink.Close().map_err(|e| format!("Close failed: {e}"))?;
            }

            self.dc_target.FillGeometry(&left_stub, paper_b, None);
            self.dc_target.FillGeometry(&right_body, paper_b, None);

            // Crisp 1.0px paper-edge stroke along both neat sawtooth seams
            let saw_path = self
                .d2d_factory
                .CreatePathGeometry()
                .map_err(|e| format!("CreatePathGeometry failed: {e}"))?;
            {
                let last_ratio = teeth.last().map_or(0.0, |p| p.1);
                let sink = saw_path.Open().map_err(|e| format!("Open failed: {e}"))?;
                sink.BeginFigure(pt!(stub_x, y0), D2D1_FIGURE_BEGIN_HOLLOW);
                for &(yi, ratio) in &teeth[1..] {
                    sink.AddLine(pt!(stub_x - amp * ratio, yi));
                }
                sink.EndFigure(D2D1_FIGURE_END_OPEN);

                sink.BeginFigure(
                    pt!(body_left + amp * last_ratio, y1),
                    D2D1_FIGURE_BEGIN_HOLLOW,
                );
                for &(yi, ratio) in teeth[..teeth.len() - 1].iter().rev() {
                    sink.AddLine(pt!(body_left + amp * ratio, yi));
                }
                sink.EndFigure(D2D1_FIGURE_END_OPEN);
                sink.Close().map_err(|e| format!("Close failed: {e}"))?;
            }
            self.dc_target.DrawGeometry(&saw_path, edge_b, 1.0, None);

            // Separate outer outlines on left stub & right body (ZERO bridge lines across the torn gap!)
            let outer_path = self
                .d2d_factory
                .CreatePathGeometry()
                .map_err(|e| format!("CreatePathGeometry failed: {e}"))?;
            {
                let last_ratio = teeth.last().map_or(0.0, |p| p.1);
                let sink = outer_path.Open().map_err(|e| format!("Open failed: {e}"))?;
                sink.BeginFigure(pt!(stub_x - amp * last_ratio, y1), D2D1_FIGURE_BEGIN_HOLLOW);
                sink.AddLine(pt!(x0 + c, y1));
                sink.AddLine(pt!(x0, y1 - c));
                sink.AddLine(pt!(x0, y0 + c));
                sink.AddLine(pt!(x0 + c, y0));
                sink.AddLine(pt!(stub_x, y0));
                sink.EndFigure(D2D1_FIGURE_END_OPEN);

                sink.BeginFigure(pt!(body_left, y0), D2D1_FIGURE_BEGIN_HOLLOW);
                sink.AddLine(pt!(x1 - c, y0));
                sink.AddLine(pt!(x1, y0 + c));
                sink.AddLine(pt!(x1, y1 - c));
                sink.AddLine(pt!(x1 - c, y1));
                sink.AddLine(pt!(body_left + amp * last_ratio, y1));
                sink.EndFigure(D2D1_FIGURE_END_OPEN);
                sink.Close().map_err(|e| format!("Close failed: {e}"))?;
            }
            self.dc_target
                .DrawGeometry(&outer_path, outline_b, outline_width, None);
        }

        Ok(TearKinematics {
            tear_p,
            tear_shift: tear,
        })
    }

    fn build_semicircle_arc(
        &self,
        cx: f32,
        cy: f32,
        radius: f32,
        top_edge: bool,
    ) -> Result<ID2D1PathGeometry, String> {
        unsafe {
            let path = self
                .d2d_factory
                .CreatePathGeometry()
                .map_err(|e| format!("CreatePathGeometry failed: {e}"))?;
            let sink = path.Open().map_err(|e| format!("Open failed: {e}"))?;
            if top_edge {
                // Top semicircle dipping downward into ticket from (cx - r, cy) to (cx + r, cy)
                sink.BeginFigure(pt!(cx - radius, cy), D2D1_FIGURE_BEGIN_HOLLOW);
                sink.AddArc(&D2D1_ARC_SEGMENT {
                    point: pt!(cx + radius, cy),
                    size: D2D_SIZE_F {
                        width: radius,
                        height: radius,
                    },
                    rotationAngle: 0.0,
                    sweepDirection: D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE,
                    arcSize: D2D1_ARC_SIZE_SMALL,
                });
            } else {
                // Bottom semicircle dipping upward into ticket from (cx - r, cy) to (cx + r, cy)
                sink.BeginFigure(pt!(cx - radius, cy), D2D1_FIGURE_BEGIN_HOLLOW);
                sink.AddArc(&D2D1_ARC_SEGMENT {
                    point: pt!(cx + radius, cy),
                    size: D2D_SIZE_F {
                        width: radius,
                        height: radius,
                    },
                    rotationAngle: 0.0,
                    sweepDirection: D2D1_SWEEP_DIRECTION_CLOCKWISE,
                    arcSize: D2D1_ARC_SIZE_SMALL,
                });
            }
            sink.EndFigure(D2D1_FIGURE_END_OPEN);
            sink.Close().map_err(|e| format!("Close failed: {e}"))?;
            Ok(path)
        }
    }

    fn create_bitmap(&self, img: &RgbaImage) -> Option<ID2D1Bitmap> {
        let buf = img.0.as_ref()?;
        if buf.width == 0
            || buf.height == 0
            || buf.bgra_premul.len() < (buf.width as usize) * (buf.height as usize) * 4
        {
            return None;
        }
        let props = D2D1_BITMAP_PROPERTIES {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
        };
        unsafe {
            self.dc_target
                .CreateBitmap(
                    D2D_SIZE_U {
                        width: buf.width,
                        height: buf.height,
                    },
                    Some(buf.bgra_premul.as_ptr() as *const std::ffi::c_void),
                    buf.width * 4,
                    &props,
                )
                .ok()
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text_line(
        &mut self,
        text: &str,
        rect: LogicalRect,
        color: Color,
        size: f32,
        weight_code: u8,
        mono: bool,
        h_align: i32, // -1 left, 0 center, 1 right
        v_center: bool,
        ellipsis: bool,
    ) -> Result<(), String> {
        if text.is_empty() || rect.w <= 1.0 || rect.h <= 1.0 {
            return Ok(());
        }
        let fmt = self.get_font(mono, weight_code, size)?;
        let brush = self.brush(color)?;
        let utf16: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            let layout: IDWriteTextLayout = self
                .dwrite_factory
                .CreateTextLayout(&utf16, &fmt, rect.w, rect.h)
                .map_err(|e| format!("CreateTextLayout failed: {e}"))?;
            let _ = layout.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
            let _ = layout.SetTextAlignment(match h_align {
                0 => DWRITE_TEXT_ALIGNMENT_CENTER,
                1 => DWRITE_TEXT_ALIGNMENT_TRAILING,
                _ => DWRITE_TEXT_ALIGNMENT_LEADING,
            });
            let _ = layout.SetParagraphAlignment(if v_center {
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER
            } else {
                DWRITE_PARAGRAPH_ALIGNMENT_NEAR
            });
            if ellipsis {
                if let Ok(sign) = self.dwrite_factory.CreateEllipsisTrimmingSign(&layout) {
                    let trim = DWRITE_TRIMMING {
                        granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                        delimiter: 0,
                        delimiterCount: 0,
                    };
                    let _ = layout.SetTrimming(&trim, &sign);
                }
            }
            self.dc_target.DrawTextLayout(
                pt!(rect.x, rect.y),
                &layout,
                &brush,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
            );
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn create_wrapped_layout(
        &mut self,
        text: &str,
        max_w: f32,
        max_h: f32,
        size: f32,
        weight_code: u8,
        ellipsis: bool,
    ) -> Result<(IDWriteTextLayout, DWRITE_TEXT_METRICS), String> {
        let fmt = self.get_font(false, weight_code, size)?;
        let utf16: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            let layout = self
                .dwrite_factory
                .CreateTextLayout(&utf16, &fmt, max_w.max(8.0), max_h.max(8.0))
                .map_err(|e| format!("CreateTextLayout failed: {e}"))?;
            let _ = layout.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP);
            let _ = layout.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING);
            let _ = layout.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR);
            if ellipsis {
                if let Ok(sign) = self.dwrite_factory.CreateEllipsisTrimmingSign(&layout) {
                    let trim = DWRITE_TRIMMING {
                        granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                        delimiter: 0,
                        delimiterCount: 0,
                    };
                    let _ = layout.SetTrimming(&trim, &sign);
                }
            }
            let mut metrics = DWRITE_TEXT_METRICS::default();
            layout
                .GetMetrics(&mut metrics)
                .map_err(|e| format!("GetMetrics failed: {e}"))?;
            Ok((layout, metrics))
        }
    }

    fn draw_close_icon(&self, r: LogicalRect, color: Color) -> Result<(), String> {
        let brush = self.brush(color)?;
        let cx = r.x + r.w * 0.5;
        let cy = r.y + r.h * 0.5;
        let d = 4.0_f32;
        unsafe {
            self.dc_target.DrawLine(
                pt!(cx - d, cy - d),
                pt!(cx + d, cy + d),
                &brush,
                1.4,
                Some(&self.round_stroke),
            );
            self.dc_target.DrawLine(
                pt!(cx + d, cy - d),
                pt!(cx - d, cy + d),
                &brush,
                1.4,
                Some(&self.round_stroke),
            );
        }
        Ok(())
    }

    fn draw_pin_icon(&self, r: LogicalRect, pinned: bool, color: Color) -> Result<(), String> {
        let brush = self.brush(color)?;
        let cx = r.x + r.w * 0.5;
        let cy = r.y + r.h * 0.5;
        unsafe {
            let head = D2D1_ELLIPSE {
                point: pt!(cx, cy - 2.2),
                radiusX: 3.3,
                radiusY: 3.3,
            };
            if pinned {
                self.dc_target.FillEllipse(&head, &brush);
            } else {
                self.dc_target.DrawEllipse(&head, &brush, 1.3, None);
            }
            self.dc_target.DrawLine(
                pt!(cx, cy + 1.2),
                pt!(cx, cy + 5.2),
                &brush,
                1.4,
                Some(&self.round_stroke),
            );
        }
        Ok(())
    }

    fn draw_chevron(&self, r: LogicalRect, dir: i8, color: Color) -> Result<(), String> {
        // dir: -1 left, 1 right, -2 up, 2 down
        let brush = self.brush(color)?;
        let cx = r.x + r.w * 0.5;
        let cy = r.y + r.h * 0.5;
        unsafe {
            match dir {
                -1 => {
                    self.dc_target.DrawLine(
                        pt!(cx + 2.0, cy - 4.0),
                        pt!(cx - 2.2, cy),
                        &brush,
                        1.5,
                        Some(&self.round_stroke),
                    );
                    self.dc_target.DrawLine(
                        pt!(cx - 2.2, cy),
                        pt!(cx + 2.0, cy + 4.0),
                        &brush,
                        1.5,
                        Some(&self.round_stroke),
                    );
                }
                1 => {
                    self.dc_target.DrawLine(
                        pt!(cx - 2.0, cy - 4.0),
                        pt!(cx + 2.2, cy),
                        &brush,
                        1.5,
                        Some(&self.round_stroke),
                    );
                    self.dc_target.DrawLine(
                        pt!(cx + 2.2, cy),
                        pt!(cx - 2.0, cy + 4.0),
                        &brush,
                        1.5,
                        Some(&self.round_stroke),
                    );
                }
                -2 => {
                    self.dc_target.DrawLine(
                        pt!(cx - 3.8, cy + 1.8),
                        pt!(cx, cy - 2.0),
                        &brush,
                        1.4,
                        Some(&self.round_stroke),
                    );
                    self.dc_target.DrawLine(
                        pt!(cx, cy - 2.0),
                        pt!(cx + 3.8, cy + 1.8),
                        &brush,
                        1.4,
                        Some(&self.round_stroke),
                    );
                }
                _ => {
                    self.dc_target.DrawLine(
                        pt!(cx - 3.8, cy - 1.8),
                        pt!(cx, cy + 2.0),
                        &brush,
                        1.4,
                        Some(&self.round_stroke),
                    );
                    self.dc_target.DrawLine(
                        pt!(cx, cy + 2.0),
                        pt!(cx + 3.8, cy - 1.8),
                        &brush,
                        1.4,
                        Some(&self.round_stroke),
                    );
                }
            }
        }
        Ok(())
    }

    fn draw_checkmark(&self, cx: f32, cy: f32, color: Color) -> Result<(), String> {
        let brush = self.brush(color)?;
        unsafe {
            self.dc_target.DrawLine(
                pt!(cx - 4.0, cy + 0.2),
                pt!(cx - 1.2, cy + 3.0),
                &brush,
                1.6,
                Some(&self.round_stroke),
            );
            self.dc_target.DrawLine(
                pt!(cx - 1.2, cy + 3.0),
                pt!(cx + 4.2, cy - 3.0),
                &brush,
                1.6,
                Some(&self.round_stroke),
            );
        }
        Ok(())
    }

    fn begin_notched_frame(
        &mut self,
        phys_w: u32,
        phys_h: u32,
        scale: f32,
        notch: f32,
    ) -> Result<(f32, f32, ID2D1PathGeometry), String> {
        let s = if scale.is_finite() && scale > 0.05 {
            scale
        } else {
            1.0
        };
        self.ensure_surface(phys_w, phys_h)?;
        let logical_w = self.surface.phys_w as f32 / s;
        let logical_h = self.surface.phys_h as f32 / s;
        let window_path = self.build_notched_window_path(logical_w, logical_h, notch)?;

        unsafe {
            self.dc_target.SetDpi(96.0, 96.0);
            self.dc_target.BeginDraw();
            self.dc_target
                .SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            self.dc_target
                .SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let mut xform = D2D1_LAYER_PARAMETERS::default().maskTransform;
            xform.M11 = s;
            xform.M22 = s;
            self.dc_target.SetTransform(&xform);
            let clear = Color::TRANSPARENT.to_d2d();
            self.dc_target.Clear(Some(&clear));

            let mut id_mat = D2D1_LAYER_PARAMETERS::default().maskTransform;
            id_mat.M11 = 1.0;
            id_mat.M22 = 1.0;
            let mut layer_params = D2D1_LAYER_PARAMETERS {
                contentBounds: D2D_RECT_F {
                    left: 0.0,
                    top: 0.0,
                    right: logical_w,
                    bottom: logical_h,
                },
                geometricMask: std::mem::ManuallyDrop::new(Some(window_path.clone().into())),
                maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                maskTransform: id_mat,
                opacity: 1.0,
                opacityBrush: std::mem::ManuallyDrop::new(None),
                layerOptions: D2D1_LAYER_OPTIONS_NONE,
            };
            self.dc_target.PushLayer(&layer_params, None);
            std::mem::ManuallyDrop::drop(&mut layer_params.geometricMask);
        }
        Ok((logical_w, logical_h, window_path))
    }

    fn recreate_dc_target(&mut self) {
        let props = Self::dc_target_props();
        if let Ok(fresh) = unsafe { self.d2d_factory.CreateDCRenderTarget(&props) } {
            self.dc_target = fresh;
            self.surface.phys_w = 0;
            self.surface.phys_h = 0;
        }
    }

    fn finish_notched_frame(
        &mut self,
        window_path: &ID2D1PathGeometry,
        border_color: Color,
    ) -> Result<(), String> {
        let brush_res = self.brush(border_color);
        let end_res = unsafe {
            if let Ok(ref border_brush) = brush_res {
                // Stroking width 2.0 inside the notched geometric mask produces a crisp 1px inner border
                // on both straight edges and all 4 concave corner arcs while keeping outer cutouts (0,0,0,0).
                self.dc_target
                    .DrawGeometry(window_path, border_brush, 2.0, None);
            }
            self.dc_target.PopLayer();
            self.dc_target.EndDraw(None, None)
        };
        if let Err(ref e) = end_res {
            if e.code() == D2DERR_RECREATE_TARGET {
                self.recreate_dc_target();
            }
        }
        brush_res?;
        end_res.map_err(|e| format!("EndDraw failed: {e}"))?;
        Ok(())
    }

    pub fn render_main(
        &mut self,
        state: &MainState,
        phys_w: u32,
        phys_h: u32,
        scale: f32,
    ) -> Result<(), String> {
        let pal = Palette::for_dark(state.dark);
        let (logical_w, logical_h, window_path) =
            self.begin_notched_frame(phys_w, phys_h, scale, theme::WINDOW_NOTCH)?;

        let draw_res = self.draw_main_contents(state, pal, logical_w, logical_h);
        let finish_res = self.finish_notched_frame(&window_path, pal.border);
        draw_res?;
        finish_res
    }

    fn draw_main_contents(
        &mut self,
        state: &MainState,
        pal: Palette,
        logical_w: f32,
        logical_h: f32,
    ) -> Result<(), String> {
        let layout = compute_main_layout(state, logical_w, logical_h);

        // 1. Base bands: top bar ALWAYS uses pal.top (#f1c232 in light mode), even when state.error is true!
        {
            let top_brush = self.brush(pal.top)?;
            let top_edge_brush = self.brush(pal.top_edge)?;
            let back_brush = self.brush(pal.board_back)?;
            unsafe {
                self.dc_target.FillRectangle(
                    &d2d_rect(LogicalRect::new(
                        0.0,
                        0.0,
                        logical_w,
                        layout.top_edge_rect.y,
                    )),
                    &top_brush,
                );
                self.dc_target
                    .FillRectangle(&d2d_rect(layout.top_edge_rect), &top_edge_brush);
                self.dc_target.FillRectangle(
                    &d2d_rect(LogicalRect::new(
                        0.0,
                        layout.top_bars_h,
                        logical_w,
                        (logical_h - layout.top_bars_h).max(0.0),
                    )),
                    &back_brush,
                );
            }
        }

        // 2. Optional Status Bar (!state.quick)
        if let Some(sr) = layout.status_rect {
            let dot_color = if state.error {
                pal.error
            } else if state.enabled {
                pal.top_ink
            } else {
                pal.top_secondary
            };
            let dot_brush = self.brush(dot_color)?;
            unsafe {
                let dot = D2D1_ELLIPSE {
                    point: pt!(17.0, sr.y + sr.h * 0.5),
                    radiusX: 3.0,
                    radiusY: 3.0,
                };
                if state.enabled || state.error {
                    self.dc_target.FillEllipse(&dot, &dot_brush);
                } else {
                    self.dc_target.DrawEllipse(&dot, &dot_brush, 1.2, None);
                }
            }
            let status_color = if state.error {
                pal.danger_ink
            } else {
                pal.top_secondary
            };
            self.draw_text_line(
                &state.status,
                LogicalRect::new(25.0, sr.y + 2.0, (logical_w - 92.0).max(20.0), sr.h - 4.0),
                status_color,
                11.0,
                if state.error { 1 } else { 0 },
                false,
                -1,
                true,
                true,
            )?;

            if let Some(pin) = layout.pin_rect {
                let is_pressed = state.pressed_hit == Some(MainHit::PinButton);
                let is_hover = state.hover_hit == Some(MainHit::PinButton);
                if is_pressed || is_hover || state.pinned {
                    let bg = if is_pressed {
                        pal.top_pressed
                    } else {
                        pal.top_hover
                    };
                    let b = self.brush(bg)?;
                    unsafe {
                        self.dc_target
                            .FillRoundedRectangle(&d2d_rounded(pin, 4.0), &b);
                    }
                }
                self.draw_pin_icon(pin, state.pinned, pal.top_ink)?;
            }

            if let Some(close) = layout.close_rect {
                let is_pressed = state.pressed_hit == Some(MainHit::CloseButton);
                let is_hover = state.hover_hit == Some(MainHit::CloseButton);
                let icon_col = if is_pressed || is_hover {
                    let bg = if is_pressed {
                        pal.error_pressed
                    } else {
                        pal.error
                    };
                    let b = self.brush(bg)?;
                    unsafe {
                        self.dc_target
                            .FillRoundedRectangle(&d2d_rounded(close, 4.0), &b);
                    }
                    Color::rgb(0xfff8e6)
                } else {
                    pal.top_ink
                };
                self.draw_close_icon(close, icon_col)?;
            }
        }

        // 3. Title Bar
        {
            let tr = layout.title_rect;
            let title_x = 12.0;
            let text_max_w = (layout.flip_rect.x - title_x - 6.0).max(40.0);
            self.draw_text_line(
                "全局撤销",
                LogicalRect::new(title_x, tr.y + 2.0, text_max_w, 20.0),
                pal.top_ink,
                15.0,
                2,
                false,
                -1,
                true,
                true,
            )?;

            let subtitle = match (state.summary.is_empty(), state.filter_name.is_empty()) {
                (false, false) if !state.summary.contains(&state.filter_name) => {
                    format!("{} · {}", state.summary, state.filter_name)
                }
                (false, _) => state.summary.clone(),
                (true, false) => state.filter_name.clone(),
                (true, true) => "本地票夹".to_string(),
            };
            let sub_col = if state.error {
                pal.danger_ink
            } else {
                pal.top_secondary
            };
            self.draw_text_line(
                &subtitle,
                LogicalRect::new(title_x, tr.y + 21.0, text_max_w, 15.0),
                sub_col,
                10.8,
                0,
                false,
                -1,
                true,
                true,
            )?;

            // FlipButton shows the destination view.
            let fr = layout.flip_rect;
            let flip_pressed = state.pressed_hit == Some(MainHit::FlipButton);
            let flip_hover = state.hover_hit == Some(MainHit::FlipButton);
            let flip_bg = if flip_pressed {
                pal.top_pressed
            } else if flip_hover {
                pal.paper_hover
            } else if state.showing_all {
                pal.paper
            } else {
                pal.top_hover
            };
            let bg_b = self.brush(flip_bg)?;
            let edge_b = self.brush(pal.top_edge)?;
            unsafe {
                let rr = d2d_rounded(fr, 4.5);
                self.dc_target.FillRoundedRectangle(&rr, &bg_b);
                self.dc_target.DrawRoundedRectangle(&rr, &edge_b, 1.0, None);
            }
            let flip_label = if state.showing_all {
                "全部显示"
            } else {
                "分组"
            };
            self.draw_text_line(flip_label, fr, pal.top_ink, 11.5, 1, false, 0, true, false)?;
        }

        // 4. Row 1 Top Tabs
        {
            let saved_lbl = format!("★ 收藏 {}", state.saved_count.max(0));
            let clip_lbl = format!("剪贴板 {}", state.clipboard_count.max(0));
            let tabs: [(&'static str, &str, LogicalRect); 3] = [
                ("all", "全部", layout.tab_all_rect),
                ("saved", &saved_lbl, layout.tab_saved_rect),
                ("clipboard", &clip_lbl, layout.tab_clipboard_rect),
            ];

            for (id, label, rect) in tabs {
                let active = state.top_tab == id;
                let hovered = state.hover_hit == Some(MainHit::TopTab(id));
                let pressed = state.pressed_hit == Some(MainHit::TopTab(id));
                let pill = LogicalRect::new(rect.x, rect.y + 3.0, rect.w, rect.h - 5.0);

                if active || hovered || pressed {
                    let fill = if active {
                        pal.paper
                    } else if pressed {
                        pal.top_pressed
                    } else {
                        pal.top_hover
                    };
                    let b = self.brush(fill)?;
                    unsafe {
                        self.dc_target
                            .FillRoundedRectangle(&d2d_rounded(pill, 4.5), &b);
                    }
                    if active {
                        let eb = self.brush(pal.top_edge)?;
                        unsafe {
                            self.dc_target.DrawRoundedRectangle(
                                &d2d_rounded(pill, 4.5),
                                &eb,
                                1.0,
                                None,
                            );
                        }
                    }
                }
                let text_col = if active { pal.ink } else { pal.top_secondary };
                self.draw_text_line(
                    label,
                    pill,
                    text_col,
                    11.2,
                    if active { 2 } else { 0 },
                    false,
                    0,
                    true,
                    true,
                )?;
            }
        }

        // 5. Row 2 Secondary Strip
        if let Some(ref strip) = layout.strip {
            let can_left = state.strip_scroll_x > 0.5;
            let can_right = state.strip_scroll_x + strip.viewport.w < strip.content_w - 0.5;

            for (btn_rect, hit_variant, enabled, dir) in [
                (strip.left_btn, MainHit::StripLeft, can_left, -1_i8),
                (strip.right_btn, MainHit::StripRight, can_right, 1_i8),
            ] {
                if enabled
                    && (state.hover_hit == Some(hit_variant.clone())
                        || state.pressed_hit == Some(hit_variant))
                {
                    let hb = self.brush(pal.top_hover)?;
                    unsafe {
                        self.dc_target
                            .FillRoundedRectangle(&d2d_rounded(btn_rect, 4.0), &hb);
                    }
                }
                let col = if enabled {
                    pal.top_ink
                } else {
                    with_alpha(pal.top_secondary, 90)
                };
                self.draw_chevron(btn_rect, dir, col)?;
            }

            unsafe {
                self.dc_target.PushAxisAlignedClip(
                    &d2d_rect(strip.viewport),
                    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                );
            }
            let strip_res = (|| -> Result<(), String> {
                let any_app_filtered = !state.app_filter.is_empty();
                for chip in &strip.chips {
                    if chip.rect.x + chip.rect.w < strip.viewport.x - 2.0
                        || chip.rect.x > strip.viewport.x + strip.viewport.w + 2.0
                    {
                        continue;
                    }
                    let is_hover = state.hover_hit.as_ref() == Some(&chip.hit);
                    let is_pressed = state.pressed_hit.as_ref() == Some(&chip.hit);

                    if let Some(app_idx) = chip.app_index {
                        // Square app icons sit directly side-by-side without backing buttons.
                        let mut drew_icon = false;
                        let opacity =
                            if any_app_filtered && !chip.selected && !is_hover && !is_pressed {
                                0.5
                            } else {
                                1.0
                            };
                        if let Some(app) = state.apps.get(app_idx) {
                            if let Some(bmp) = self.create_bitmap(&app.icon) {
                                let icon_sz = 20.0_f32;
                                let ix = chip.rect.x + (chip.rect.w - icon_sz) * 0.5;
                                let iy = chip.rect.y + (chip.rect.h - icon_sz) * 0.5;
                                let dst = d2d_rect(LogicalRect::new(ix, iy, icon_sz, icon_sz));
                                unsafe {
                                    self.dc_target.DrawBitmap(
                                        &bmp,
                                        Some(&dst),
                                        opacity,
                                        D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                                        None,
                                    );
                                }
                                drew_icon = true;
                            }
                        }
                        if !drew_icon {
                            self.draw_text_line(
                                &chip.label,
                                chip.rect,
                                if chip.selected {
                                    pal.top_ink
                                } else {
                                    pal.top_secondary
                                },
                                11.0,
                                if chip.selected { 2 } else { 1 },
                                false,
                                0,
                                true,
                                true,
                            )?;
                        }
                        if chip.selected || is_hover || is_pressed {
                            let ind_col = if chip.selected {
                                pal.top_ink
                            } else {
                                with_alpha(pal.top_ink, 140)
                            };
                            let ind_b = self.brush(ind_col)?;
                            let bar = LogicalRect::new(
                                chip.rect.x + 3.0,
                                chip.rect.y + chip.rect.h - 2.0,
                                (chip.rect.w - 6.0).max(4.0),
                                2.0,
                            );
                            unsafe {
                                self.dc_target
                                    .FillRoundedRectangle(&d2d_rounded(bar, 1.0), &ind_b);
                            }
                        }
                    } else {
                        let fill = if chip.selected {
                            pal.paper
                        } else if is_pressed {
                            pal.top_pressed
                        } else if is_hover {
                            pal.top_hover
                        } else {
                            with_alpha(pal.top_hover, 110)
                        };
                        let fb = self.brush(fill)?;
                        let border_b = self.brush(if chip.selected {
                            pal.top_ink
                        } else {
                            pal.top_edge
                        })?;
                        unsafe {
                            let rr = d2d_rounded(chip.rect, 4.5);
                            self.dc_target.FillRoundedRectangle(&rr, &fb);
                            self.dc_target.DrawRoundedRectangle(
                                &rr,
                                &border_b,
                                if chip.selected { 1.4 } else { 0.8 },
                                None,
                            );
                        }
                        self.draw_text_line(
                            &chip.label,
                            LogicalRect::new(
                                chip.rect.x + 3.0,
                                chip.rect.y,
                                (chip.rect.w - 6.0).max(8.0),
                                chip.rect.h,
                            ),
                            if chip.selected { pal.ink } else { pal.top_ink },
                            11.0,
                            if chip.selected { 2 } else { 0 },
                            false,
                            0,
                            true,
                            true,
                        )?;
                    }
                }

                if let Some(ab) = strip.add_btn {
                    let hovered = state.hover_hit == Some(MainHit::AddCategoryButton);
                    let pressed = state.pressed_hit == Some(MainHit::AddCategoryButton);
                    let fill = if pressed {
                        pal.top_pressed
                    } else if hovered {
                        pal.paper_hover
                    } else {
                        pal.top_hover
                    };
                    let fb = self.brush(fill)?;
                    let eb = self.brush(pal.top_edge)?;
                    let ib = self.brush(pal.top_ink)?;
                    unsafe {
                        let rr = d2d_rounded(ab, 4.5);
                        self.dc_target.FillRoundedRectangle(&rr, &fb);
                        self.dc_target.DrawRoundedRectangle(&rr, &eb, 1.0, None);
                        let cx = ab.x + ab.w * 0.5;
                        let cy = ab.y + ab.h * 0.5;
                        self.dc_target.DrawLine(
                            pt!(cx - 4.2, cy),
                            pt!(cx + 4.2, cy),
                            &ib,
                            1.5,
                            Some(&self.round_stroke),
                        );
                        self.dc_target.DrawLine(
                            pt!(cx, cy - 4.2),
                            pt!(cx, cy + 4.2),
                            &ib,
                            1.5,
                            Some(&self.round_stroke),
                        );
                    }
                }

                if let Some(ci) = strip.cat_input {
                    let pb = self.brush(pal.paper)?;
                    let eb = self.brush(pal.top_ink)?;
                    unsafe {
                        let rr = d2d_rounded(ci, 4.0);
                        self.dc_target.FillRoundedRectangle(&rr, &pb);
                        self.dc_target.DrawRoundedRectangle(&rr, &eb, 1.2, None);
                    }
                    let (txt, col) = if state.cat_edit_text.is_empty() {
                        ("分类名…", with_alpha(pal.secondary, 150))
                    } else {
                        (state.cat_edit_text.as_str(), pal.ink)
                    };
                    self.draw_text_line(
                        txt,
                        LogicalRect::new(
                            ci.x + 5.0,
                            ci.y + 1.0,
                            (ci.w - 10.0).max(12.0),
                            ci.h - 2.0,
                        ),
                        col,
                        11.0,
                        0,
                        false,
                        -1,
                        true,
                        true,
                    )?;
                }
                Ok(())
            })();

            unsafe {
                self.dc_target.PopAxisAlignedClip();
            }
            strip_res?;
        }

        // 6. Board & Clamp + 7. Inside List Viewport (unified horizontal squeeze transform when flipping)
        let board_color = if state.showing_all {
            pal.board_back
        } else {
            pal.board_front
        };
        let flipping_active = state.flipping && !state.reduce_motion;
        let mut base_xform = mat3x2!(1.0, 0.0, 0.0, 1.0, 0.0, 0.0);
        if flipping_active {
            let squeeze = (1.0 - (state.flip_progress * std::f32::consts::PI).sin().abs() * 0.65)
                .clamp(0.3, 1.0);
            let cx = layout.board_rect.x + layout.board_rect.w * 0.5;
            unsafe {
                self.dc_target.GetTransform(&mut base_xform);
                let flip_xform = mat3x2!(
                    squeeze * base_xform.M11,
                    squeeze * base_xform.M12,
                    base_xform.M21,
                    base_xform.M22,
                    cx * (1.0 - squeeze) * base_xform.M11 + base_xform.M31,
                    cx * (1.0 - squeeze) * base_xform.M12 + base_xform.M32
                );
                self.dc_target.SetTransform(&flip_xform);
            }
        }

        let board_and_list_res: Result<(), String> = (|| {
            {
                let br = layout.board_rect;
                let cr = layout.clamp_rect;
                let board_b = self.brush(board_color)?;
                let border_b = self.brush(pal.border)?;
                let clamp_b = self.brush(pal.raised)?;
                let edge_b = self.brush(pal.edge)?;
                unsafe {
                    let rr = d2d_rounded(br, 6.0);
                    self.dc_target.FillRoundedRectangle(&rr, &board_b);
                    self.dc_target
                        .DrawRoundedRectangle(&rr, &border_b, 1.0, None);

                    let crr = d2d_rounded(cr, 2.5);
                    self.dc_target.FillRoundedRectangle(&crr, &clamp_b);
                    self.dc_target
                        .DrawRoundedRectangle(&crr, &edge_b, 0.9, None);
                }
            }

            {
                let clip_rect = LogicalRect::new(
                    layout.list_rect.x - 1.0,
                    layout.list_rect.y,
                    layout.list_rect.w + 3.0,
                    layout.list_rect.h + 2.0,
                );
                unsafe {
                    self.dc_target.PushAxisAlignedClip(
                        &d2d_rect(clip_rect),
                        D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                    );
                }

                let inner_res: Result<(), String> = (|| {
                    if state.locking {
                        self.draw_locking_notice(layout.list_rect, pal)?;
                    } else if let Some(ref vault) = layout.vault {
                        self.draw_vault_card(state, vault, pal)?;
                    } else if state.rows.is_empty() {
                        let msg = if !state.query.is_empty() {
                            "没有匹配的记录"
                        } else if state.top_tab == "saved" {
                            "暂无收藏票据"
                        } else if state.top_tab == "clipboard" {
                            "暂无剪贴板记录"
                        } else {
                            "暂无历史记录"
                        };
                        self.draw_text_line(
                            msg,
                            LogicalRect::new(
                                layout.list_rect.x + 12.0,
                                layout.list_rect.y + (layout.list_rect.h * 0.42).max(10.0),
                                (layout.list_rect.w - 24.0).max(20.0),
                                24.0,
                            ),
                            pal.muted,
                            12.5,
                            0,
                            false,
                            0,
                            true,
                            true,
                        )?;
                    } else {
                        let mut cumulative_y = 0.0_f32;
                        for (index, row) in state.rows.iter().enumerate() {
                            let rh = row_height(row);
                            let row_y = layout.list_rect.y
                                + if state.virtual_positioned {
                                    row.y_px - state.list_scroll_y
                                } else {
                                    cumulative_y - state.list_scroll_y
                                };
                            cumulative_y += rh;

                            if row_y + rh < layout.list_rect.y - 6.0
                                || row_y > layout.list_rect.y + layout.list_rect.h + 6.0
                            {
                                continue;
                            }

                            if row.header {
                                self.draw_group_header_row(row, layout.list_rect, row_y, rh, pal)?;
                            } else {
                                self.draw_ticket_row(
                                    state,
                                    row,
                                    index,
                                    layout.list_rect,
                                    row_y,
                                    rh,
                                    board_color,
                                    pal,
                                )?;
                            }
                        }
                    }
                    Ok(())
                })();

                unsafe {
                    self.dc_target.PopAxisAlignedClip();
                }
                inner_res?;
            }
            Ok(())
        })();

        if flipping_active {
            unsafe {
                self.dc_target.SetTransform(&base_xform);
            }
        }
        board_and_list_res?;

        // 8. Bottom Bar
        self.draw_bottom_bar(state, &layout, pal)?;

        // 9. HoverTip Overlay (clamped >= 6px from all 4 window edges!)
        if state.hover_tip.shown
            && (!state.hover_tip.text.is_empty() || !state.hover_tip.image.is_empty())
            && !state.flipping
        {
            self.draw_hover_tip(&state.hover_tip, pal, logical_w, logical_h)?;
        }

        Ok(())
    }

    fn draw_locking_notice(&mut self, list_rect: LogicalRect, pal: Palette) -> Result<(), String> {
        let card_w = (list_rect.w - 36.0).clamp(140.0, 240.0);
        let card_h = 74.0;
        let card = LogicalRect::new(
            list_rect.x + (list_rect.w - card_w) * 0.5,
            list_rect.y + ((list_rect.h - card_h) * 0.45).max(8.0),
            card_w,
            card_h,
        );
        let bg = self.brush(pal.raised)?;
        let eb = self.brush(pal.edge)?;
        unsafe {
            let rr = d2d_rounded(card, 6.0);
            self.dc_target.FillRoundedRectangle(&rr, &bg);
            self.dc_target.DrawRoundedRectangle(&rr, &eb, 1.0, None);
        }
        self.draw_text_line(
            "正在锁定票夹",
            LogicalRect::new(card.x + 10.0, card.y + 14.0, card.w - 20.0, 22.0),
            pal.ground_ink,
            13.0,
            2,
            false,
            0,
            true,
            true,
        )?;
        self.draw_text_line(
            "正在释放主密钥并封存记录…",
            LogicalRect::new(card.x + 10.0, card.y + 38.0, card.w - 20.0, 20.0),
            pal.muted,
            11.0,
            0,
            false,
            0,
            true,
            true,
        )?;
        Ok(())
    }

    fn draw_vault_card(
        &mut self,
        state: &MainState,
        vault: &VaultLayout,
        pal: Palette,
    ) -> Result<(), String> {
        let bg = self.brush(pal.raised)?;
        let eb = self.brush(pal.edge)?;
        unsafe {
            let rr = d2d_rounded(vault.card_rect, 6.0);
            self.dc_target.FillRoundedRectangle(&rr, &bg);
            self.dc_target.DrawRoundedRectangle(&rr, &eb, 1.1, None);
        }

        let (title, hint) = match state.vault_mode.as_str() {
            "setup" => ("设置主密码", "加密封存本机历史草稿与收藏"),
            "change" => ("修改主密码", "请输入新密码以重新封装密钥"),
            "disable" => ("关闭主密码", "验证当前主密码后解除封存"),
            _ => ("票夹已封存", "输入主密码以解锁历史记录"),
        };

        self.draw_text_line(
            title,
            LogicalRect::new(
                vault.card_rect.x + 14.0,
                vault.card_rect.y + 8.0,
                vault.card_rect.w - 28.0,
                20.0,
            ),
            pal.ground_ink,
            13.0,
            2,
            false,
            -1,
            true,
            true,
        )?;
        self.draw_text_line(
            hint,
            LogicalRect::new(
                vault.card_rect.x + 14.0,
                vault.card_rect.y + 27.0,
                vault.card_rect.w - 28.0,
                16.0,
            ),
            pal.muted,
            10.5,
            0,
            false,
            -1,
            true,
            true,
        )?;

        let draw_pwd = |this: &mut Self,
                        rect: LogicalRect,
                        val: &str,
                        placeholder: &str,
                        focused: bool|
         -> Result<(), String> {
            let pb = this.brush(pal.paper)?;
            let bb = this.brush(if focused { pal.accent } else { pal.edge })?;
            unsafe {
                let rr = d2d_rounded(rect, 4.5);
                this.dc_target.FillRoundedRectangle(&rr, &pb);
                this.dc_target.DrawRoundedRectangle(
                    &rr,
                    &bb,
                    if focused { 1.6 } else { 1.0 },
                    None,
                );
            }
            let (disp, col) = if val.is_empty() {
                (placeholder.to_string(), with_alpha(pal.secondary, 150))
            } else {
                ("●".repeat(val.chars().count().min(32)), pal.ink)
            };
            this.draw_text_line(
                &disp,
                LogicalRect::new(
                    rect.x + 8.0,
                    rect.y + 3.0,
                    (rect.w - 16.0).max(20.0),
                    rect.h - 6.0,
                ),
                col,
                11.5,
                0,
                false,
                -1,
                true,
                true,
            )
        };

        draw_pwd(
            self,
            vault.pass1_rect,
            &state.vault_pass1,
            "输入主密码",
            state.vault_focus_field == 1,
        )?;
        if let Some(p2) = vault.pass2_rect {
            draw_pwd(
                self,
                p2,
                &state.vault_pass2,
                "再次确认主密码",
                state.vault_focus_field == 2,
            )?;
        }

        if !state.vault_error.is_empty() {
            let err_y = vault.pass2_rect.unwrap_or(vault.pass1_rect).y + 31.0;
            self.draw_text_line(
                &state.vault_error,
                LogicalRect::new(
                    vault.card_rect.x + 14.0,
                    err_y,
                    vault.card_rect.w - 28.0,
                    18.0,
                ),
                pal.danger_ink,
                10.5,
                1,
                false,
                -1,
                true,
                true,
            )?;
        }

        // Submit button
        {
            let pressed = state.pressed_hit == Some(MainHit::VaultSubmitButton);
            let hovered = state.hover_hit == Some(MainHit::VaultSubmitButton);
            let bg = if pressed {
                pal.top_pressed
            } else if hovered {
                pal.top_hover
            } else {
                pal.top
            };
            let sb = self.brush(bg)?;
            let eb = self.brush(pal.top_edge)?;
            unsafe {
                let rr = d2d_rounded(vault.submit_rect, 4.5);
                self.dc_target.FillRoundedRectangle(&rr, &sb);
                self.dc_target.DrawRoundedRectangle(&rr, &eb, 1.0, None);
            }
            let sub_lbl = if state.vault_mode == "setup" || state.vault_mode == "change" {
                "保存"
            } else if state.vault_mode == "disable" {
                "解除封存"
            } else {
                "解锁"
            };
            self.draw_text_line(
                sub_lbl,
                vault.submit_rect,
                pal.top_ink,
                11.5,
                2,
                false,
                0,
                true,
                false,
            )?;
        }

        if let Some(can) = vault.cancel_rect {
            let pressed = state.pressed_hit == Some(MainHit::VaultCancelButton);
            let hovered = state.hover_hit == Some(MainHit::VaultCancelButton);
            let bg = if pressed {
                pal.paper_pressed
            } else if hovered {
                pal.paper_hover
            } else {
                pal.board_back
            };
            let cb = self.brush(bg)?;
            let eb = self.brush(pal.edge)?;
            unsafe {
                let rr = d2d_rounded(can, 4.5);
                self.dc_target.FillRoundedRectangle(&rr, &cb);
                self.dc_target.DrawRoundedRectangle(&rr, &eb, 1.0, None);
            }
            let txt_col = if pressed || hovered {
                pal.ink
            } else {
                pal.ground_ink
            };
            self.draw_text_line("取消", can, txt_col, 11.5, 0, false, 0, true, false)?;
        }
        Ok(())
    }

    fn draw_group_header_row(
        &mut self,
        row: &RecordRow,
        list_rect: LogicalRect,
        row_y: f32,
        row_h: f32,
        pal: Palette,
    ) -> Result<(), String> {
        let mut x = list_rect.x + 6.0;
        if let Some(bmp) = self.create_bitmap(&row.icon) {
            let iy = row_y + (row_h - 14.0) * 0.5;
            let dst = d2d_rect(LogicalRect::new(x, iy, 14.0, 14.0));
            unsafe {
                self.dc_target.DrawBitmap(
                    &bmp,
                    Some(&dst),
                    1.0,
                    D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                    None,
                );
            }
            x += 18.0;
        }
        let title = if !row.body.is_empty() {
            &row.body
        } else {
            &row.app
        };
        self.draw_text_line(
            title,
            LogicalRect::new(x, row_y + 1.0, (list_rect.w - 84.0).max(30.0), row_h - 2.0),
            pal.ground_ink,
            11.2,
            2,
            false,
            -1,
            true,
            true,
        )?;

        let right_meta = if !row.meta.is_empty() {
            row.meta.clone()
        } else if row.count > 0 {
            format!("{} 条", row.count)
        } else {
            String::new()
        };
        if !right_meta.is_empty() {
            self.draw_text_line(
                &right_meta,
                LogicalRect::new(
                    list_rect.x + list_rect.w - 70.0,
                    row_y + 1.0,
                    64.0,
                    row_h - 2.0,
                ),
                pal.muted,
                10.5,
                0,
                false,
                1,
                true,
                true,
            )?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_ticket_row(
        &mut self,
        state: &MainState,
        row: &RecordRow,
        index: usize,
        list_rect: LogicalRect,
        row_y: f32,
        row_h: f32,
        board_color: Color,
        pal: Palette,
    ) -> Result<(), String> {
        let tc = ticket_card_layout(list_rect, row_y, row_h, row.saved);
        let card = tc.card_rect;
        if card.w < 20.0 || card.h < 20.0 {
            return Ok(());
        }

        // 1. Stacked shadow cards (count > 2 at +4,+4 stack_far, count > 1 at +2,+2 stack_near)
        if row.count > 2 {
            let far_rect =
                LogicalRect::new(card.x + 4.0, card.y + 4.0, (card.w - 3.0).max(10.0), card.h);
            let far_path = self.build_octagon_path(far_rect, theme::TICKET_CUT)?;
            let far_b = self.brush(pal.stack_far)?;
            let edge_b = self.brush(with_alpha(pal.edge, 150))?;
            unsafe {
                self.dc_target.FillGeometry(&far_path, &far_b, None);
                self.dc_target.DrawGeometry(&far_path, &edge_b, 0.8, None);
            }
        }
        if row.count > 1 {
            let near_rect =
                LogicalRect::new(card.x + 2.0, card.y + 2.0, (card.w - 1.5).max(10.0), card.h);
            let near_path = self.build_octagon_path(near_rect, theme::TICKET_CUT)?;
            let near_b = self.brush(pal.stack_near)?;
            let edge_b = self.brush(with_alpha(pal.edge, 180))?;
            unsafe {
                self.dc_target.FillGeometry(&near_path, &near_b, None);
                self.dc_target.DrawGeometry(&near_path, &edge_b, 0.8, None);
            }
        }

        // 2. Hover / Pressed paper state
        let is_row_hit = |hit: &Option<MainHit>| -> bool {
            matches!(
                hit,
                Some(MainHit::TicketBody { index: i, .. })
                    | Some(MainHit::TicketFav { index: i, .. })
                    | Some(MainHit::TicketExpand { index: i, .. })
                    if *i == index
            )
        };
        let paper_color = if is_row_hit(&state.pressed_hit) {
            pal.paper_pressed
        } else if is_row_hit(&state.hover_hit) {
            pal.paper_hover
        } else {
            pal.paper
        };

        let paper_b = self.brush(paper_color)?;
        let edge_b = self.brush(pal.edge)?;
        let board_b = self.brush(board_color)?;
        let outline_color = if row.selected { pal.accent } else { pal.edge };
        let outline_width = if row.selected { 2.0 } else { 1.0 };
        let outline_b = self.brush(outline_color)?;

        // 3. Chamfered Octagon Ticket + Perforation OR 2-Stage Paper-Fiber Fracture
        let tear_kin = self.draw_ticket_geometry(
            row,
            card,
            state.reduce_motion,
            &paper_b,
            &edge_b,
            &board_b,
            &outline_b,
            outline_width,
        )?;
        let tear_p = tear_kin.tear_p;

        // 4. Left Stub (48px wide)
        {
            // 6x6 punch hole (radius 3.0)
            let hole = D2D1_ELLIPSE {
                point: pt!(card.x + 10.0, card.y + 10.0),
                radiusX: 3.0,
                radiusY: 3.0,
            };
            unsafe {
                self.dc_target.FillEllipse(&hole, &board_b);
                self.dc_target.DrawEllipse(&hole, &edge_b, 1.5, None);
            }

            // Quick-paste shortcut badge (Ctrl+1..0)
            if !row.shortcut_badge.is_empty() {
                let badge_rect = LogicalRect::new(card.x + 26.0, card.y + 3.5, 18.0, 13.5);
                let bb = self.brush(pal.top)?;
                let beb = self.brush(pal.top_edge)?;
                unsafe {
                    let rr = d2d_rounded(badge_rect, 3.2);
                    self.dc_target.FillRoundedRectangle(&rr, &bb);
                    self.dc_target.DrawRoundedRectangle(&rr, &beb, 0.9, None);
                }
                self.draw_text_line(
                    &row.shortcut_badge,
                    badge_rect,
                    pal.top_ink,
                    9.5,
                    2,
                    true,
                    0,
                    true,
                    false,
                )?;
            }

            // Time in Consolas bold (13.5px hero / 12.5px normal)
            let time_size = if row.hero { 13.5 } else { 12.5 };
            self.draw_text_line(
                &row.time,
                LogicalRect::new(card.x + 2.0, card.y + 17.5, theme::STUB_WIDTH - 4.0, 16.0),
                pal.ink,
                time_size,
                2,
                true,
                0,
                true,
                true,
            )?;

            // 16x16 app icon or app initial fallback
            let icon_y = card.y + 34.5;
            if let Some(bmp) = self.create_bitmap(&row.icon) {
                let dst = d2d_rect(LogicalRect::new(card.x + 16.0, icon_y, 16.0, 16.0));
                unsafe {
                    self.dc_target.DrawBitmap(
                        &bmp,
                        Some(&dst),
                        1.0,
                        D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                        None,
                    );
                }
            } else if !row.app.is_empty() {
                let fallback: String = row.app.chars().take(2).collect();
                self.draw_text_line(
                    &fallback,
                    LogicalRect::new(card.x + 4.0, icon_y, theme::STUB_WIDTH - 8.0, 15.0),
                    pal.secondary,
                    9.8,
                    1,
                    false,
                    0,
                    true,
                    true,
                )?;
            }

            // Bottom stub label ("{count} 张" / row.kind fading out while tear_p < 0.55;
            // "已领回" bordered stamp pressing into place from tear_p >= 0.55 -> 0.85..1.0)
            if tear_p >= 0.55 {
                let press_t = ((tear_p - 0.55) / 0.30).clamp(0.0, 1.0);
                let stamp_alpha = ((1.0 - (1.0 - press_t).powi(2)) * 255.0).round() as u8;
                let press_dy = if state.reduce_motion || tear_p >= 0.999 {
                    0.0
                } else {
                    -(1.0 - press_t) * 1.1
                };
                let stamp_col = with_alpha(pal.stamp, stamp_alpha);
                let stamp_rect =
                    LogicalRect::new(card.x + 4.0, card.y + card.h - 16.5 + press_dy, 38.0, 13.0);
                let sb = self.brush(stamp_col)?;
                unsafe {
                    self.dc_target.DrawRoundedRectangle(
                        &d2d_rounded(stamp_rect, 2.0),
                        &sb,
                        1.0,
                        None,
                    );
                }
                self.draw_text_line(
                    "已领回",
                    stamp_rect,
                    stamp_col,
                    9.0,
                    2,
                    false,
                    0,
                    true,
                    false,
                )?;
            } else {
                let fade = (1.0 - tear_p / 0.55).clamp(0.0, 1.0);
                let lbl_alpha = (fade * 255.0).round() as u8;
                let stub_lbl = if row.count > 1 {
                    format!("{} 张", row.count)
                } else {
                    row.kind.clone()
                };
                if !stub_lbl.is_empty() && lbl_alpha > 2 {
                    self.draw_text_line(
                        &stub_lbl,
                        LogicalRect::new(
                            card.x + 2.0,
                            card.y + card.h - 16.0,
                            theme::STUB_WIDTH - 4.0,
                            13.0,
                        ),
                        with_alpha(pal.secondary, lbl_alpha),
                        9.5,
                        0,
                        false,
                        0,
                        true,
                        true,
                    )?;
                }
            }
        }

        // 5. Body Content + 6. Footer (horizontally shifted cleanly by tear_shift, zero rotation)
        let tear_shift = tear_kin.tear_shift;
        let body_x = card.x + theme::BODY_START + tear_shift;
        let body_y = card.y + theme::BODY_TOP;
        let body_w = (card.w - theme::BODY_START - tear_shift - 8.0).max(24.0);
        let body_avail_h = (card.h - theme::BODY_TOP - theme::FOOTER_SPACE - 2.0).max(18.0);

        let right_piece_res: Result<(), String> = (|| {
            if row.is_image {
                let target_h = if row.expanded { 186.0_f32 } else { 64.0_f32 };
                let thumb_rect =
                    LogicalRect::new(body_x, body_y, body_w, target_h.min(body_avail_h));
                self.draw_image_thumbnail_frame(row, thumb_rect, pal)?;
            } else if row.expanded {
                let view_h = 152.0_f32.min(body_avail_h);
                let clip = LogicalRect::new(body_x, body_y, body_w, view_h);
                unsafe {
                    self.dc_target
                        .PushAxisAlignedClip(&d2d_rect(clip), D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
                }
                let exp_res: Result<(), String> = (|| {
                    let text_str = if row.body.is_empty() {
                        "（空白）"
                    } else {
                        &row.body
                    };
                    let (tlayout, metrics) = self.create_wrapped_layout(
                        text_str,
                        (body_w - 6.0).max(16.0),
                        12000.0,
                        12.2,
                        0,
                        false,
                    )?;
                    let ink_b = self.brush(pal.ink)?;
                    unsafe {
                        self.dc_target.DrawTextLayout(
                            pt!(body_x, body_y - row.expanded_scroll_y.max(0.0)),
                            &tlayout,
                            &ink_b,
                            D2D1_DRAW_TEXT_OPTIONS_NONE,
                        );
                    }
                    if metrics.height > view_h + 2.0 {
                        let track_h = view_h - 4.0;
                        let ratio = (view_h / metrics.height).clamp(0.12, 1.0);
                        let thumb_h = (track_h * ratio).max(14.0);
                        let max_scroll = (metrics.height - view_h).max(1.0);
                        let frac = (row.expanded_scroll_y / max_scroll).clamp(0.0, 1.0);
                        let thumb_y = body_y + 2.0 + (track_h - thumb_h) * frac;
                        let sb_b = self.brush(with_alpha(pal.secondary, 130))?;
                        unsafe {
                            self.dc_target.FillRoundedRectangle(
                                &d2d_rounded(
                                    LogicalRect::new(body_x + body_w - 3.5, thumb_y, 2.5, thumb_h),
                                    1.2,
                                ),
                                &sb_b,
                            );
                        }
                    }
                    Ok(())
                })();
                unsafe {
                    self.dc_target.PopAxisAlignedClip();
                }
                exp_res?;
            } else {
                let text_str = if row.body.is_empty() {
                    "（空白）"
                } else {
                    &row.body
                };
                let font_sz = if row.hero { 13.0 } else { 12.2 };
                let (tlayout, _) = self.create_wrapped_layout(
                    text_str,
                    body_w,
                    body_avail_h,
                    font_sz,
                    if row.hero { 1 } else { 0 },
                    true,
                )?;
                let ink_b = self.brush(pal.ink)?;
                unsafe {
                    self.dc_target.DrawTextLayout(
                        pt!(body_x, body_y),
                        &tlayout,
                        &ink_b,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    );
                }
            }

            // 6. Footer (18px high)
            {
                let footer_y = card.y + card.h - theme::FOOTER_HEIGHT - 2.0;
                let mut cur_x = body_x;
                let right_limit = tc.fav_rect.map_or(tc.expand_rect.x - 4.0, |f| f.x - 4.0);

                if row.recent {
                    let bw = 62.0;
                    if cur_x + bw < right_limit {
                        let pill = LogicalRect::new(cur_x, footer_y + 1.5, bw, 15.0);
                        let eb = self.brush(pal.evidence_bg)?;
                        unsafe {
                            self.dc_target
                                .FillRoundedRectangle(&d2d_rounded(pill, 3.0), &eb);
                        }
                        self.draw_text_line(
                            "近一小时输入",
                            pill,
                            pal.evidence_ink,
                            9.2,
                            2,
                            false,
                            0,
                            true,
                            false,
                        )?;
                        cur_x += bw + 5.0;
                    }
                } else if row.show_uses {
                    let lbl = format!("已用 {} 次", row.use_count.max(0));
                    let bw = (estimate_chip_width(&lbl) - 6.0).clamp(48.0, 74.0);
                    if cur_x + bw < right_limit {
                        let pill = LogicalRect::new(cur_x, footer_y + 1.5, bw, 15.0);
                        if row.use_count > 0 {
                            let ub = self.brush(pal.uses_bg)?;
                            unsafe {
                                self.dc_target
                                    .FillRoundedRectangle(&d2d_rounded(pill, 3.0), &ub);
                            }
                        }
                        let eb = self.brush(pal.edge)?;
                        unsafe {
                            self.dc_target.DrawRoundedRectangle(
                                &d2d_rounded(pill, 3.0),
                                &eb,
                                0.9,
                                None,
                            );
                        }
                        let txt_col = if row.use_count > 0 {
                            pal.ink
                        } else {
                            pal.secondary
                        };
                        self.draw_text_line(
                            &lbl,
                            pill,
                            txt_col,
                            9.2,
                            if row.use_count > 0 { 1 } else { 0 },
                            false,
                            0,
                            true,
                            false,
                        )?;
                        cur_x += bw + 5.0;
                    }
                }

                let base = if row.recent
                    || row.reason.is_empty()
                    || row.reason == row.app
                    || row.reason == row.kind
                {
                    row.app.clone()
                } else if row.app.is_empty() {
                    row.reason.clone()
                } else {
                    format!("{} · {}", row.app, row.reason)
                };
                let meta_text = if row.saved && !row.show_uses {
                    if base.is_empty() {
                        "★ 已收藏".to_string()
                    } else {
                        format!("★ {base}")
                    }
                } else {
                    base
                };

                if !meta_text.is_empty() && right_limit > cur_x + 12.0 {
                    self.draw_text_line(
                        &meta_text,
                        LogicalRect::new(
                            cur_x,
                            footer_y,
                            right_limit - cur_x,
                            theme::FOOTER_HEIGHT,
                        ),
                        pal.secondary,
                        10.0,
                        0,
                        false,
                        -1,
                        true,
                        true,
                    )?;
                }

                // "☆ 收藏" button ONLY when !row.saved
                if let Some(fav_rect) = tc.fav_rect {
                    let fav_hover = matches!(
                        &state.hover_hit,
                        Some(MainHit::TicketFav { index: i, .. }) if *i == index
                    );
                    let fav_press = matches!(
                        &state.pressed_hit,
                        Some(MainHit::TicketFav { index: i, .. }) if *i == index
                    );
                    if fav_hover || fav_press {
                        let b = self.brush(if fav_press {
                            pal.top_pressed
                        } else {
                            pal.top_hover
                        })?;
                        unsafe {
                            self.dc_target
                                .FillRoundedRectangle(&d2d_rounded(fav_rect, 3.5), &b);
                        }
                    }
                    let feb = self.brush(with_alpha(pal.edge, 190))?;
                    unsafe {
                        self.dc_target.DrawRoundedRectangle(
                            &d2d_rounded(fav_rect, 3.5),
                            &feb,
                            0.8,
                            None,
                        );
                    }
                    self.draw_text_line(
                        "☆ 收藏",
                        fav_rect,
                        if fav_hover { pal.ink } else { pal.secondary },
                        10.0,
                        if fav_hover { 1 } else { 0 },
                        false,
                        0,
                        true,
                        false,
                    )?;
                }

                // Expand chevron button
                let exp_hover = matches!(
                    &state.hover_hit,
                    Some(MainHit::TicketExpand { index: i, .. }) if *i == index
                );
                let exp_press = matches!(
                    &state.pressed_hit,
                    Some(MainHit::TicketExpand { index: i, .. }) if *i == index
                );
                if exp_hover || exp_press {
                    let b = self.brush(if exp_press {
                        pal.top_pressed
                    } else {
                        pal.top_hover
                    })?;
                    unsafe {
                        self.dc_target
                            .FillRoundedRectangle(&d2d_rounded(tc.expand_rect, 3.5), &b);
                    }
                }
                self.draw_chevron(
                    tc.expand_rect,
                    if row.expanded { -2 } else { 2 },
                    if exp_hover { pal.ink } else { pal.secondary },
                )?;
            }
            Ok(())
        })();
        right_piece_res?;

        Ok(())
    }

    fn draw_image_thumbnail_frame(
        &mut self,
        row: &RecordRow,
        frame: LogicalRect,
        pal: Palette,
    ) -> Result<(), String> {
        let b_black = self.brush(Color::rgb(0x000000))?;
        let b_edge = self.brush(pal.edge)?;

        unsafe {
            self.dc_target
                .FillRoundedRectangle(&d2d_rounded(frame, 4.0), &b_black);
            self.dc_target
                .PushAxisAlignedClip(&d2d_rect(frame), D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        }

        let thumb_res = (|| -> Result<(), String> {
            if let Some(bmp) = self.create_bitmap(&row.thumbnail) {
                let iw = row.thumbnail.width().max(1) as f32;
                let ih = row.thumbnail.height().max(1) as f32;
                let pad = 2.0_f32;
                let avail_w = (frame.w - pad * 2.0).max(4.0);
                let avail_h = (frame.h - pad * 2.0).max(4.0);
                let scale = (avail_w / iw).min(avail_h / ih);
                let dw = (iw * scale).max(1.0);
                let dh = (ih * scale).max(1.0);
                let dx = frame.x + (frame.w - dw) * 0.5;
                let dy = frame.y + (frame.h - dh) * 0.5;
                let dst = d2d_rect(LogicalRect::new(dx, dy, dw, dh));
                unsafe {
                    self.dc_target.DrawBitmap(
                        &bmp,
                        Some(&dst),
                        1.0,
                        D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                        None,
                    );
                }
            } else {
                self.draw_text_line(
                    "图片加载中…",
                    frame,
                    Color::rgb(0xd8ccb8),
                    11.0,
                    0,
                    false,
                    0,
                    true,
                    true,
                )?;
            }

            // Resolution/format + filename overlay pill
            let overlay_label = match (row.image_badge.is_empty(), row.body.is_empty()) {
                (false, false) if row.body != row.image_badge && !row.body.starts_with('[') => {
                    format!("{} · {}", row.image_badge, row.body)
                }
                (false, _) => row.image_badge.clone(),
                (true, false) => row.body.clone(),
                (true, true) => String::new(),
            };
            if !overlay_label.is_empty() {
                let pill_w = (estimate_chip_width(&overlay_label) - 2.0)
                    .min(frame.w - 8.0)
                    .max(36.0);
                let pill = LogicalRect::new(frame.x + 4.0, frame.y + frame.h - 19.0, pill_w, 15.0);
                let ob = self.brush(with_alpha(pal.board_back, 215))?;
                unsafe {
                    self.dc_target
                        .FillRoundedRectangle(&d2d_rounded(pill, 3.0), &ob);
                }
                self.draw_text_line(
                    &overlay_label,
                    LogicalRect::new(pill.x + 4.0, pill.y, (pill.w - 8.0).max(10.0), pill.h),
                    pal.ground_ink,
                    9.5,
                    1,
                    false,
                    -1,
                    true,
                    true,
                )?;
            }
            Ok(())
        })();

        unsafe {
            self.dc_target.PopAxisAlignedClip();
            self.dc_target
                .DrawRoundedRectangle(&d2d_rounded(frame, 4.0), &b_edge, 1.0, None);
        }
        thumb_res?;
        Ok(())
    }

    fn draw_bottom_bar(
        &mut self,
        state: &MainState,
        layout: &MainLayout,
        pal: Palette,
    ) -> Result<(), String> {
        let br = layout.bottom_rect;
        let div_b = self.brush(pal.border)?;
        unsafe {
            self.dc_target.DrawLine(
                pt!(0.0, br.y + 0.5),
                pt!(br.w, br.y + 0.5),
                &div_b,
                1.0,
                None,
            );
        }

        // Search box
        let sb = layout.search_box_rect;
        let sb_fill = if state.locked { pal.raised } else { pal.paper };
        let sb_border = if state.search_focused {
            pal.accent
        } else {
            pal.edge
        };
        let fill_b = self.brush(sb_fill)?;
        let border_b = self.brush(sb_border)?;
        let icon_b = self.brush(if state.locked {
            pal.muted
        } else {
            pal.secondary
        })?;
        unsafe {
            let rr = d2d_rounded(sb, 5.0);
            self.dc_target.FillRoundedRectangle(&rr, &fill_b);
            self.dc_target.DrawRoundedRectangle(
                &rr,
                &border_b,
                if state.search_focused { 1.6 } else { 1.0 },
                None,
            );

            // Magnifying glass icon
            let lens = D2D1_ELLIPSE {
                point: pt!(sb.x + 11.0, sb.y + 12.5),
                radiusX: 3.8,
                radiusY: 3.8,
            };
            self.dc_target.DrawEllipse(&lens, &icon_b, 1.3, None);
            self.dc_target.DrawLine(
                pt!(sb.x + 13.8, sb.y + 15.3),
                pt!(sb.x + 17.2, sb.y + 18.7),
                &icon_b,
                1.4,
                Some(&self.round_stroke),
            );
        }

        let right_pad = if layout.clear_search_rect.is_some() {
            27.0
        } else {
            8.0
        };
        let (search_txt, search_col) = if state.locked {
            ("解锁后可搜索", pal.muted)
        } else if state.query.is_empty() {
            ("搜索历史记录…", with_alpha(pal.secondary, 155))
        } else {
            (state.query.as_str(), pal.ink)
        };
        self.draw_text_line(
            search_txt,
            LogicalRect::new(
                sb.x + 22.0,
                sb.y + 3.0,
                (sb.w - 22.0 - right_pad).max(16.0),
                sb.h - 6.0,
            ),
            search_col,
            11.8,
            0,
            false,
            -1,
            true,
            true,
        )?;

        if let Some(clear) = layout.clear_search_rect {
            let hovered = state.hover_hit == Some(MainHit::ClearSearchButton);
            let pressed = state.pressed_hit == Some(MainHit::ClearSearchButton);
            if hovered || pressed {
                let hb = self.brush(if pressed {
                    pal.paper_pressed
                } else {
                    pal.paper_hover
                })?;
                unsafe {
                    self.dc_target
                        .FillRoundedRectangle(&d2d_rounded(clear, 11.0), &hb);
                }
            }
            self.draw_close_icon(clear, pal.secondary)?;
        }

        // PasteFavoriteButton ("＋粘贴")
        let pb = layout.paste_btn_rect;
        let p_pressed = state.pressed_hit == Some(MainHit::PasteFavoriteButton);
        let p_hovered = state.hover_hit == Some(MainHit::PasteFavoriteButton);
        let p_fill = if p_pressed {
            pal.top_pressed
        } else if p_hovered {
            pal.top_hover
        } else {
            pal.top
        };
        let p_b = self.brush(p_fill)?;
        let pe_b = self.brush(pal.top_edge)?;
        unsafe {
            let rr = d2d_rounded(pb, 5.0);
            self.dc_target.FillRoundedRectangle(&rr, &p_b);
            self.dc_target.DrawRoundedRectangle(&rr, &pe_b, 1.0, None);
        }
        self.draw_text_line("＋粘贴", pb, pal.top_ink, 11.5, 2, false, 0, true, false)?;
        Ok(())
    }

    fn draw_hover_tip(
        &mut self,
        tip: &HoverTipState,
        pal: Palette,
        logical_w: f32,
        logical_h: f32,
    ) -> Result<(), String> {
        let safe_margin = 6.5_f32;
        if logical_w <= safe_margin * 2.0 + 16.0 || logical_h <= safe_margin * 2.0 + 16.0 {
            return Ok(());
        }
        let max_w = (logical_w - safe_margin * 2.0 - 2.0).max(40.0);
        let max_h = (logical_h - safe_margin * 2.0 - 2.0).max(24.0);

        let desired_w = if tip.rich || !tip.image.is_empty() {
            244.0_f32.min(max_w)
        } else {
            (estimate_chip_width(&tip.text) + 14.0)
                .clamp(72.0, 210.0)
                .min(max_w)
        };
        let inner_w = (desired_w - 16.0).max(16.0);

        let mut content_h = 0.0_f32;
        let text_layout = if !tip.text.is_empty() {
            let (tl, m) = self.create_wrapped_layout(&tip.text, inner_w, 128.0, 11.2, 0, true)?;
            content_h += m.height.min(128.0);
            Some((tl, m.height.min(128.0)))
        } else {
            None
        };

        let img_h = if !tip.image.is_empty() {
            if content_h > 0.0 {
                content_h += 6.0;
            }
            let h = 96.0_f32;
            content_h += h;
            h
        } else {
            0.0
        };

        let has_hint = !tip.hint.is_empty();
        if has_hint {
            content_h += 17.0;
        }

        let tip_h = (content_h + 12.0).clamp(24.0, max_h);
        let tip_w = desired_w;

        // Place below anchor if room, else above anchor, then strictly clamp >= 7.0px from all 4 edges
        let clamp_pad = 7.0_f32;
        let below_y = tip.anchor.y + tip.anchor.h + 4.0;
        let above_y = tip.anchor.y - tip_h - 4.0;
        let raw_y = if below_y + tip_h <= logical_h - clamp_pad || above_y < clamp_pad {
            below_y
        } else {
            above_y
        };
        let tip_x = (tip.anchor.x + (tip.anchor.w - tip_w) * 0.5)
            .clamp(clamp_pad, (logical_w - clamp_pad - tip_w).max(clamp_pad));
        let tip_y = raw_y.clamp(clamp_pad, (logical_h - clamp_pad - tip_h).max(clamp_pad));
        let tip_rect = LogicalRect::new(tip_x, tip_y, tip_w, tip_h);

        let safe_clip = LogicalRect::new(
            safe_margin,
            safe_margin,
            (logical_w - safe_margin * 2.0).max(0.0),
            (logical_h - safe_margin * 2.0).max(0.0),
        );
        let bg_b = self.brush(pal.board_back)?;
        let edge_b = self.brush(pal.edge)?;
        let txt_b = self.brush(pal.ground_ink)?;

        unsafe {
            self.dc_target
                .PushAxisAlignedClip(&d2d_rect(safe_clip), D2D1_ANTIALIAS_MODE_ALIASED);
            self.dc_target
                .SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            let rr = d2d_rounded(tip_rect, 5.0);
            self.dc_target.FillRoundedRectangle(&rr, &bg_b);
            self.dc_target.DrawRoundedRectangle(&rr, &edge_b, 1.0, None);
        }

        let tip_res = (|| -> Result<(), String> {
            let mut cy = tip_rect.y + 6.0;
            if let Some((tl, th)) = text_layout {
                unsafe {
                    self.dc_target.DrawTextLayout(
                        pt!(tip_rect.x + 8.0, cy),
                        &tl,
                        &txt_b,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    );
                }
                cy += th + 4.0;
            }

            if img_h > 0.0 {
                if let Some(bmp) = self.create_bitmap(&tip.image) {
                    let avail_h =
                        (tip_rect.y + tip_rect.h - cy - if has_hint { 19.0 } else { 6.0 })
                            .max(16.0);
                    let iw = tip.image.width().max(1) as f32;
                    let ih = tip.image.height().max(1) as f32;
                    let sc = (inner_w / iw).min(avail_h / ih);
                    let dw = (iw * sc).max(1.0);
                    let dh = (ih * sc).max(1.0);
                    let dx = tip_rect.x + 8.0 + (inner_w - dw) * 0.5;
                    let black_bg = LogicalRect::new(tip_rect.x + 8.0, cy, inner_w, dh);
                    let b_black = self.brush(Color::rgb(0x000000))?;
                    let dst = d2d_rect(LogicalRect::new(dx, cy, dw, dh));
                    unsafe {
                        self.dc_target
                            .FillRoundedRectangle(&d2d_rounded(black_bg, 3.5), &b_black);
                        self.dc_target.DrawBitmap(
                            &bmp,
                            Some(&dst),
                            1.0,
                            D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                            None,
                        );
                    }
                    cy += dh + 3.0;
                }
            }

            if has_hint && cy + 12.0 <= tip_rect.y + tip_rect.h {
                self.draw_text_line(
                    &tip.hint,
                    LogicalRect::new(
                        tip_rect.x + 8.0,
                        (tip_rect.y + tip_rect.h - 17.0).max(cy),
                        inner_w,
                        14.0,
                    ),
                    pal.muted,
                    10.0,
                    0,
                    false,
                    -1,
                    true,
                    true,
                )?;
            }
            Ok(())
        })();

        unsafe {
            self.dc_target.PopAxisAlignedClip();
        }
        tip_res?;
        Ok(())
    }

    pub fn render_menu(
        &mut self,
        state: &MenuState,
        phys_w: u32,
        phys_h: u32,
        scale: f32,
    ) -> Result<(), String> {
        let pal = Palette::for_dark(state.dark);
        let (logical_w, logical_h, window_path) =
            self.begin_notched_frame(phys_w, phys_h, scale, theme::MENU_NOTCH)?;

        let draw_res = self.draw_menu_contents(state, pal, logical_w, logical_h);
        let finish_res = self.finish_notched_frame(&window_path, pal.border);
        draw_res?;
        finish_res
    }

    fn draw_menu_contents(
        &mut self,
        state: &MenuState,
        pal: Palette,
        logical_w: f32,
        logical_h: f32,
    ) -> Result<(), String> {
        let hdr_bg = if state.danger_header {
            pal.error
        } else {
            pal.top
        };
        let hdr_edge = if state.danger_header {
            pal.error_pressed
        } else {
            pal.top_edge
        };
        let hdr_ink = if state.danger_header {
            Color::rgb(0xfff8e6)
        } else {
            pal.top_ink
        };

        // Header + 2px divider + board ground
        {
            let hb = self.brush(hdr_bg)?;
            let eb = self.brush(hdr_edge)?;
            let bb = self.brush(pal.board_front)?;
            unsafe {
                self.dc_target.FillRectangle(
                    &d2d_rect(LogicalRect::new(
                        0.0,
                        0.0,
                        logical_w,
                        theme::MENU_HEADER_HEIGHT,
                    )),
                    &hb,
                );
                self.dc_target.FillRectangle(
                    &d2d_rect(LogicalRect::new(
                        0.0,
                        theme::MENU_HEADER_HEIGHT,
                        logical_w,
                        theme::TOP_EDGE_HEIGHT,
                    )),
                    &eb,
                );
                self.dc_target.FillRectangle(
                    &d2d_rect(LogicalRect::new(
                        0.0,
                        theme::MENU_HEADER_HEIGHT + theme::TOP_EDGE_HEIGHT,
                        logical_w,
                        (logical_h - theme::MENU_HEADER_HEIGHT - theme::TOP_EDGE_HEIGHT).max(0.0),
                    )),
                    &bb,
                );
            }
        }

        let close_r = menu_close_rect(logical_w);
        let title_max_w = (close_r.x - 14.0).max(30.0);
        self.draw_text_line(
            &state.menu_title,
            LogicalRect::new(10.0, 2.0, title_max_w, theme::MENU_HEADER_HEIGHT - 4.0),
            hdr_ink,
            12.0,
            2,
            false,
            -1,
            true,
            true,
        )?;

        if !state.menu_badge.is_empty() {
            let bw = (estimate_chip_width(&state.menu_badge) - 4.0).clamp(32.0, 80.0);
            let bx = (close_r.x - bw - 6.0).max(60.0);
            if bx + bw <= close_r.x - 2.0 {
                let pill = LogicalRect::new(bx, 6.0, bw, 16.0);
                let pb = self.brush(with_alpha(pal.paper, 215))?;
                unsafe {
                    self.dc_target
                        .FillRoundedRectangle(&d2d_rounded(pill, 3.5), &pb);
                }
                self.draw_text_line(
                    &state.menu_badge,
                    pill,
                    pal.ink,
                    9.8,
                    1,
                    false,
                    0,
                    true,
                    true,
                )?;
            }
        }

        // Menu close button
        {
            let hovered = state.hover_hit == Some(MenuHit::CloseButton);
            let pressed = state.pressed_hit == Some(MenuHit::CloseButton);
            if hovered || pressed {
                let cb = self.brush(if state.danger_header {
                    pal.error_pressed
                } else {
                    pal.top_hover
                })?;
                unsafe {
                    self.dc_target
                        .FillRoundedRectangle(&d2d_rounded(close_r, 3.5), &cb);
                }
            }
            self.draw_close_icon(close_r, hdr_ink)?;
        }

        // Inner ticket paper card
        let paper_rect = LogicalRect::new(
            6.0,
            35.0,
            (logical_w - 12.0).max(20.0),
            (logical_h - 41.0).max(16.0),
        );
        let oct = self.build_octagon_path(paper_rect, 4.0)?;
        let pb = self.brush(pal.paper)?;
        let pe = self.brush(pal.edge)?;
        unsafe {
            self.dc_target.FillGeometry(&oct, &pb, None);
            self.dc_target.DrawGeometry(&oct, &pe, 1.0, None);
        }

        if state.confirm_clear {
            let cl = compute_menu_confirm_layout(state, logical_w, logical_h);
            let summary = if state.clear_summary.is_empty() {
                "确定要清空历史记录吗？此操作不可撤销。"
            } else {
                &state.clear_summary
            };
            let (tl, _) = self.create_wrapped_layout(
                summary,
                cl.summary_rect.w,
                cl.summary_rect.h,
                11.5,
                0,
                true,
            )?;
            let ink_b = self.brush(pal.ink)?;
            unsafe {
                self.dc_target.DrawTextLayout(
                    pt!(cl.summary_rect.x, cl.summary_rect.y),
                    &tl,
                    &ink_b,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                );
            }

            if let Some(toggle) = cl.toggle_rect {
                let hovered = state.hover_hit == Some(MenuHit::ClearKeepFavoritesToggle);
                if hovered {
                    let hb = self.brush(pal.paper_hover)?;
                    unsafe {
                        self.dc_target
                            .FillRoundedRectangle(&d2d_rounded(toggle, 4.0), &hb);
                    }
                }
                let box_r = LogicalRect::new(toggle.x + 2.0, toggle.y + 4.5, 15.0, 15.0);
                let fill_b = self.brush(if state.clear_keep_favorites {
                    pal.top
                } else {
                    pal.paper
                })?;
                let edge_b = self.brush(if state.clear_keep_favorites {
                    pal.top_ink
                } else {
                    pal.edge
                })?;
                unsafe {
                    let rr = d2d_rounded(box_r, 3.0);
                    self.dc_target.FillRoundedRectangle(&rr, &fill_b);
                    self.dc_target.DrawRoundedRectangle(&rr, &edge_b, 1.2, None);
                }
                if state.clear_keep_favorites {
                    self.draw_checkmark(box_r.x + 7.5, box_r.y + 7.5, pal.top_ink)?;
                }
                self.draw_text_line(
                    "保留 ★ 收藏",
                    LogicalRect::new(
                        box_r.x + 21.0,
                        toggle.y,
                        (toggle.w - 24.0).max(20.0),
                        toggle.h,
                    ),
                    pal.ink,
                    11.8,
                    1,
                    false,
                    -1,
                    true,
                    true,
                )?;
            }

            // Primary action button (Unlock OR Red Confirm Delete)
            if state.clear_locked {
                let pressed = state.pressed_hit == Some(MenuHit::ClearUnlockButton);
                let hovered = state.hover_hit == Some(MenuHit::ClearUnlockButton);
                let bg = if pressed {
                    pal.top_pressed
                } else if hovered {
                    pal.top_hover
                } else {
                    pal.top
                };
                let b = self.brush(bg)?;
                let eb = self.brush(pal.top_edge)?;
                unsafe {
                    let rr = d2d_rounded(cl.primary_btn_rect, 4.5);
                    self.dc_target.FillRoundedRectangle(&rr, &b);
                    self.dc_target.DrawRoundedRectangle(&rr, &eb, 1.0, None);
                }
                let lbl = if state.clear_action_label.is_empty() {
                    "先解锁票夹"
                } else {
                    &state.clear_action_label
                };
                self.draw_text_line(
                    lbl,
                    cl.primary_btn_rect,
                    pal.top_ink,
                    11.5,
                    2,
                    false,
                    0,
                    true,
                    true,
                )?;
            } else {
                let pressed = state.pressed_hit == Some(MenuHit::ClearConfirmButton);
                let hovered = state.hover_hit == Some(MenuHit::ClearConfirmButton);
                let bg = if !state.clear_can_execute {
                    with_alpha(pal.error, 130)
                } else if pressed {
                    pal.error_pressed
                } else if hovered {
                    pal.error_hover
                } else {
                    pal.error
                };
                let b = self.brush(bg)?;
                unsafe {
                    self.dc_target
                        .FillRoundedRectangle(&d2d_rounded(cl.primary_btn_rect, 4.5), &b);
                }
                let lbl = if state.clear_action_label.is_empty() {
                    "确认清空"
                } else {
                    &state.clear_action_label
                };
                self.draw_text_line(
                    lbl,
                    cl.primary_btn_rect,
                    Color::rgb(0xfff8e6),
                    11.5,
                    2,
                    false,
                    0,
                    true,
                    true,
                )?;
            }

            // Cancel button
            let c_pressed = state.pressed_hit == Some(MenuHit::ClearCancelButton);
            let c_hovered = state.hover_hit == Some(MenuHit::ClearCancelButton);
            let c_bg = if c_pressed {
                pal.paper_pressed
            } else if c_hovered {
                pal.paper_hover
            } else {
                pal.paper
            };
            let cb = self.brush(c_bg)?;
            unsafe {
                let rr = d2d_rounded(cl.cancel_btn_rect, 4.5);
                self.dc_target.FillRoundedRectangle(&rr, &cb);
                self.dc_target.DrawRoundedRectangle(&rr, &pe, 1.0, None);
            }
            self.draw_text_line(
                "取消",
                cl.cancel_btn_rect,
                pal.ink,
                11.5,
                0,
                false,
                0,
                true,
                false,
            )?;
            return Ok(());
        }

        // Standard menu rows
        let mut row_y = 41.0_f32;
        for (index, item) in state.items.iter().enumerate() {
            if item.separator {
                let cy = row_y + theme::MENU_SEP_HEIGHT * 0.5;
                unsafe {
                    self.dc_target.DrawLine(
                        pt!(14.0, cy),
                        pt!((logical_w - 14.0).max(16.0), cy),
                        &pe,
                        1.0,
                        Some(&self.dashed_stroke),
                    );
                }
                row_y += theme::MENU_SEP_HEIGHT;
                continue;
            }

            let h = theme::MENU_ROW_HEIGHT;
            let hovered = matches!(
                &state.hover_hit,
                Some(MenuHit::Row { index: i, .. }) if *i == index
            );
            let pressed = matches!(
                &state.pressed_hit,
                Some(MenuHit::Row { index: i, .. }) if *i == index
            );
            let highlighted = !item.disabled
                && (hovered || pressed || item.active || state.focused_index == index as i32);

            if highlighted {
                let hl_rect =
                    LogicalRect::new(9.0, row_y + 1.0, (logical_w - 18.0).max(10.0), h - 2.0);
                let hb = self.brush(if pressed {
                    pal.paper_pressed
                } else {
                    pal.paper_hover
                })?;
                unsafe {
                    self.dc_target
                        .FillRoundedRectangle(&d2d_rounded(hl_rect, 4.0), &hb);
                }
            }

            let mut text_x = 14.0;
            if state.has_check_column {
                if item.checked {
                    let ck_col = if item.disabled {
                        with_alpha(pal.secondary, 120)
                    } else {
                        pal.ink
                    };
                    self.draw_checkmark(19.0, row_y + h * 0.5, ck_col)?;
                }
                text_x = 30.0;
            }

            let mut right_edge = logical_w - 14.0;
            if item.submenu {
                let arrow_r = LogicalRect::new(right_edge - 12.0, row_y, 12.0, h);
                let ac = if item.disabled {
                    with_alpha(pal.secondary, 110)
                } else {
                    pal.secondary
                };
                self.draw_chevron(arrow_r, 1, ac)?;
                right_edge -= 14.0;
            }

            if !item.hint.is_empty() {
                let hw = (estimate_chip_width(&item.hint) - 8.0).clamp(28.0, 86.0);
                let hx = (right_edge - hw).max(text_x + 40.0);
                self.draw_text_line(
                    &item.hint,
                    LogicalRect::new(hx, row_y, (right_edge - hx).max(8.0), h),
                    if item.disabled {
                        with_alpha(pal.secondary, 100)
                    } else {
                        pal.secondary
                    },
                    10.5,
                    0,
                    true,
                    1,
                    true,
                    true,
                )?;
                right_edge = hx - 6.0;
            }

            let lbl_col = if item.disabled {
                with_alpha(pal.secondary, 115)
            } else if item.danger {
                pal.danger_ink
            } else {
                pal.ink
            };
            self.draw_text_line(
                &item.label,
                LogicalRect::new(text_x, row_y, (right_edge - text_x).max(16.0), h),
                lbl_col,
                12.0,
                if item.danger { 1 } else { 0 },
                false,
                -1,
                true,
                true,
            )?;

            row_y += h;
        }
        Ok(())
    }

    pub fn blit_to(&self, dst_hdc: HDC, phys_w: i32, phys_h: i32) {
        if dst_hdc.is_invalid()
            || self.surface.mem_dc.is_invalid()
            || self.surface.dib_bitmap.is_invalid()
            || self.surface.phys_w == 0
            || self.surface.phys_h == 0
        {
            return;
        }
        let w = phys_w.min(self.surface.phys_w as i32).max(0);
        let h = phys_h.min(self.surface.phys_h as i32).max(0);
        if w > 0 && h > 0 {
            unsafe {
                let _ = BitBlt(
                    dst_hdc,
                    0,
                    0,
                    w,
                    h,
                    Some(self.surface.mem_dc),
                    0,
                    0,
                    SRCCOPY,
                );
            }
        }
    }

    pub fn pixels_rgb8(&self) -> Vec<Rgb8Pixel> {
        let count = (self.surface.phys_w as usize).saturating_mul(self.surface.phys_h as usize);
        if count == 0 || self.surface.dib_bits.is_null() {
            return vec![Rgb8Pixel::default(); count];
        }
        let raw = unsafe { std::slice::from_raw_parts(self.surface.dib_bits, count * 4) };
        let mut out = Vec::with_capacity(count);
        for px in raw.as_chunks::<4>().0 {
            out.push(Rgb8Pixel {
                r: px[2],
                g: px[1],
                b: px[0],
            });
        }
        out
    }

    pub fn size(&self) -> (u32, u32) {
        (self.surface.phys_w, self.surface.phys_h)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Gdi::PtInRegion;

    fn sample_rows() -> Vec<RecordRow> {
        vec![
            RecordRow {
                key: "hero-1".into(),
                body: "第一条重点找回草稿：纯 Rust Direct2D + DirectWrite 原生票夹渲染".into(),
                time: "14:32".into(),
                app: "Notepad".into(),
                kind: "退格".into(),
                reason: "连删保护".into(),
                shortcut_badge: "1".into(),
                hero: true,
                recent: true,
                selected: true,
                count: 3,
                y_px: 0.0,
                ..Default::default()
            },
            RecordRow {
                key: "saved-2".into(),
                body: "已收藏的常用回复模板，已隐藏右下角收藏按钮防误触".into(),
                time: "14:10".into(),
                app: "WeChat".into(),
                kind: "收藏".into(),
                reason: "常用语".into(),
                shortcut_badge: "2".into(),
                saved: true,
                claimed: true,
                show_uses: true,
                use_count: 5,
                y_px: theme::HERO_HEIGHT,
                ..Default::default()
            },
        ]
    }

    fn px_at(pixels: &[Rgb8Pixel], w: u32, x: u32, y: u32) -> Rgb8Pixel {
        pixels[(y * w + x) as usize]
    }

    fn color_close(a: Rgb8Pixel, c: Color, tol: i32) -> bool {
        (a.r as i32 - c.r as i32).abs() <= tol
            && (a.g as i32 - c.g as i32).abs() <= tol
            && (a.b as i32 - c.b as i32).abs() <= tol
    }

    #[test]
    fn offscreen_dpi_scales_light_dark_notches_and_border() {
        let mut canvas = NativeCanvas::new().expect("NativeCanvas::new");
        for &dark in &[false, true] {
            let pal = Palette::for_dark(dark);
            let mut state = MainState {
                dark,
                saved_count: 3,
                clipboard_count: 12,
                rows: sample_rows(),
                ..Default::default()
            };
            state.apps.push(AppOption {
                key: "notepad.exe".into(),
                label: "记事本".into(),
                initial: "记".into(),
                icon: RgbaImage::empty(),
                count: 2,
            });

            for &scale in &[1.0_f32, 1.25, 1.5, 1.75] {
                let logical_w = 340.0_f32;
                let logical_h = 480.0_f32;
                let pw = (logical_w * scale).round() as u32;
                let ph = (logical_h * scale).round() as u32;
                canvas
                    .render_main(&state, pw, ph, scale)
                    .expect("render_main");
                assert_eq!(canvas.size(), (pw, ph));

                let pixels = canvas.pixels_rgb8();
                assert_eq!(pixels.len(), (pw * ph) as usize);
                assert!(pixels.iter().any(|p| p.r != 0 || p.g != 0 || p.b != 0));

                // 4 outer corner pixels inside concave notch radius must remain transparent (0,0,0)
                let blank = Rgb8Pixel { r: 0, g: 0, b: 0 };
                assert_eq!(px_at(&pixels, pw, 0, 0), blank);
                assert_eq!(px_at(&pixels, pw, pw - 1, 0), blank);
                assert_eq!(px_at(&pixels, pw, 0, ph - 1), blank);
                assert_eq!(px_at(&pixels, pw, pw - 1, ph - 1), blank);

                // Concave arc border at 45 degrees (dist = WINDOW_NOTCH + 0.5 logical px)
                let arc_d = (theme::WINDOW_NOTCH + 0.55) * std::f32::consts::FRAC_1_SQRT_2 * scale;
                let ax = arc_d.round() as u32;
                let ay = arc_d.round() as u32;
                let mut hit_border = false;
                for dy in -1_i32..=1 {
                    for dx in -1_i32..=1 {
                        let sx = (ax as i32 + dx).clamp(0, pw as i32 - 1) as u32;
                        let sy = (ay as i32 + dy).clamp(0, ph as i32 - 1) as u32;
                        if color_close(px_at(&pixels, pw, sx, sy), pal.border, 32) {
                            hit_border = true;
                        }
                    }
                }
                assert!(
                    hit_border,
                    "expected concave arc border color at scale={scale}, dark={dark}"
                );
            }
        }
    }

    #[test]
    fn top_bar_stays_yellow_when_error_is_true() {
        let mut canvas = NativeCanvas::new().expect("NativeCanvas::new");
        let state = MainState {
            dark: false,
            error: true,
            status: "保存失败 · 正在重试，请勿退出".into(),
            ..Default::default()
        };
        canvas
            .render_main(&state, 340, 420, 1.0)
            .expect("render_main");
        let pixels = canvas.pixels_rgb8();
        // Sample clean background point in top bar (away from status text and right buttons)
        let sample = px_at(&pixels, 340, 260, 12);
        assert_eq!(
            sample,
            Rgb8Pixel {
                r: 0xf1,
                g: 0xc2,
                b: 0x32
            },
            "top bar background must stay #f1c232 even when state.error is true"
        );
    }

    #[test]
    fn image_thumbnail_rendering_and_menu_danger_header() {
        let mut canvas = NativeCanvas::new().expect("NativeCanvas::new");
        let mut rgba = Vec::with_capacity(24 * 16 * 4);
        for _ in 0..(24 * 16) {
            rgba.extend_from_slice(&[20, 180, 240, 255]); // Vivid cyan
        }
        let thumb = RgbaImage::from_rgba8(24, 16, &rgba);
        assert!(!thumb.is_empty());

        let state = MainState {
            top_tab: "clipboard".into(),
            rows: vec![RecordRow {
                key: "img-1".into(),
                is_image: true,
                thumbnail: thumb,
                image_badge: "1920×1080 · PNG".into(),
                shortcut_badge: "1".into(),
                time: "15:02".into(),
                app: "Snipaste".into(),
                y_px: 0.0,
                ..Default::default()
            }],
            ..Default::default()
        };
        canvas
            .render_main(&state, 340, 420, 1.0)
            .expect("render_main image");
        let pixels = canvas.pixels_rgb8();
        let has_cyan = pixels.iter().any(|p| p.b > 200 && p.g > 150 && p.r < 60);
        assert!(has_cyan, "expected rendered RgbaImage thumbnail pixels");
        let black_px = pixels
            .iter()
            .filter(|p| p.r == 0 && p.g == 0 && p.b == 0)
            .count();
        assert!(
            black_px > 200,
            "expected solid black background around image thumbnail (got {black_px} black px)"
        );

        // Menu with danger_header & confirm_clear
        let menu = MenuState {
            menu_title: "清空历史记录".into(),
            danger_header: true,
            confirm_clear: true,
            clear_keep_favorites: true,
            clear_can_execute: true,
            clear_summary: "将清空所有非收藏历史草稿。".into(),
            clear_action_label: "立即清空".into(),
            ..Default::default()
        };
        canvas
            .render_menu(&menu, 240, 170, 1.0)
            .expect("render_menu");
        let mpixels = canvas.pixels_rgb8();
        assert_eq!(px_at(&mpixels, 240, 0, 0), Rgb8Pixel { r: 0, g: 0, b: 0 });
        assert!(color_close(
            px_at(&mpixels, 240, 180, 12),
            Palette::LIGHT.error,
            6
        ));
    }

    #[test]
    fn hover_tip_clamps_6px_from_edges_and_leaves_zero_residual() {
        let mut canvas = NativeCanvas::new().expect("NativeCanvas::new");
        let mut state = MainState {
            rows: sample_rows(),
            ..Default::default()
        };
        let pw = 340_u32;
        let ph = 420_u32;
        canvas
            .render_main(&state, pw, ph, 1.0)
            .expect("baseline render");
        let baseline = canvas.pixels_rgb8();

        // Push anchor far off bottom-right corner to test 6px edge clamping
        state.hover_tip = HoverTipState {
            shown: true,
            rich: true,
            text: "这是一段完整的悬浮预览文字，用于测试四角 6px 安全边距夹紧与关闭后零残影。"
                .into(),
            hint: "单击复制 · 双击直接粘贴".into(),
            image: RgbaImage::empty(),
            anchor: LogicalRect::new(500.0, 520.0, 40.0, 20.0),
        };
        canvas
            .render_main(&state, pw, ph, 1.0)
            .expect("hover_tip render");
        let with_tip = canvas.pixels_rgb8();
        assert_ne!(baseline, with_tip, "hover_tip must change interior pixels");

        for y in 0..ph {
            for x in 0..pw {
                if x < 6 || x >= pw - 6 || y < 6 || y >= ph - 6 {
                    assert_eq!(
                        px_at(&with_tip, pw, x, y),
                        px_at(&baseline, pw, x, y),
                        "hover_tip breached 6px edge margin at ({x}, {y})"
                    );
                }
            }
        }

        // Turn off shown -> must match baseline with zero residual pixels!
        state.hover_tip.shown = false;
        canvas
            .render_main(&state, pw, ph, 1.0)
            .expect("after tip hidden");
        let after = canvas.pixels_rgb8();
        assert_eq!(
            baseline, after,
            "zero residual pixels after hover_tip hidden"
        );
    }

    #[test]
    fn exact_hit_test_main_menu_and_notched_hrgn() {
        let mut state = MainState {
            saved_count: 5,
            clipboard_count: 8,
            query: "测试".into(),
            rows: sample_rows(),
            apps: vec![
                AppOption {
                    key: "a".into(),
                    label: "A".into(),
                    initial: "A".into(),
                    ..Default::default()
                },
                AppOption {
                    key: "b".into(),
                    label: "B".into(),
                    initial: "B".into(),
                    ..Default::default()
                },
            ],
            fav_categories: vec![CategoryOption {
                name: "提示词".into(),
                builtin: true,
            }],
            ..Default::default()
        };
        let w = 340.0;
        let h = 480.0;

        // Status bar & Title bar
        assert_eq!(hit_test_main(&state, w, h, 40.0, 12.0), MainHit::WindowDrag);
        assert_eq!(
            hit_test_main(&state, w, h, w - 46.0, 12.0),
            MainHit::PinButton
        );
        assert_eq!(
            hit_test_main(&state, w, h, w - 20.0, 12.0),
            MainHit::CloseButton
        );
        assert_eq!(
            hit_test_main(&state, w, h, w - 40.0, 42.0),
            MainHit::FlipButton
        );

        // Row 1 Top Tabs: x≈30 -> "all", x≈80 -> "saved", x≈145 -> "clipboard"
        let tab_y = 26.0 + 38.0 + 14.0;
        assert_eq!(
            hit_test_main(&state, w, h, 30.0, tab_y),
            MainHit::TopTab("all")
        );
        assert_eq!(
            hit_test_main(&state, w, h, 80.0, tab_y),
            MainHit::TopTab("saved")
        );
        assert_eq!(
            hit_test_main(&state, w, h, 145.0, tab_y),
            MainHit::TopTab("clipboard")
        );

        // Row 2 Secondary Strip (all -> square AppChip(0) at x≈38, AppChip(1) at x≈62)
        let strip_y = 26.0 + 38.0 + 28.0 + 14.0;
        assert_eq!(
            hit_test_main(&state, w, h, 12.0, strip_y),
            MainHit::StripLeft
        );
        assert_eq!(
            hit_test_main(&state, w, h, w - 12.0, strip_y),
            MainHit::StripRight
        );
        assert_eq!(
            hit_test_main(&state, w, h, 38.0, strip_y),
            MainHit::AppChip(0)
        );
        assert_eq!(
            hit_test_main(&state, w, h, 38.0 + theme::APP_ICON_SLOT, strip_y),
            MainHit::AppChip(1)
        );

        // Saved strip + inline category edit
        state.top_tab = "saved".into();
        state.cat_edit_active = true;
        assert_eq!(
            hit_test_main(&state, w, h, 40.0, strip_y),
            MainHit::FavAllChip
        );
        let er = edit_rects(&state, w, h);
        assert!(er.search.is_some());
        assert!(er.category.is_some());
        state.top_tab = "all".into();
        state.cat_edit_active = false;

        // Ticket rows: unsaved row 0 has TicketFav & TicketExpand; saved row 1 hides TicketFav!
        let lr = list_viewport_rect(&state, w, h);
        let card0_x = lr.x + 2.0;
        let card0_y = lr.y + 1.0;
        let card_w = lr.w - 4.0;
        let card0_h = theme::HERO_HEIGHT - theme::ROW_SPACING;
        assert_eq!(
            hit_test_main(
                &state,
                w,
                h,
                card0_x + card_w - 16.0,
                card0_y + card0_h - 10.0
            ),
            MainHit::TicketExpand {
                index: 0,
                key: "hero-1".into()
            }
        );
        assert_eq!(
            hit_test_main(
                &state,
                w,
                h,
                card0_x + card_w - 52.0,
                card0_y + card0_h - 10.0
            ),
            MainHit::TicketFav {
                index: 0,
                key: "hero-1".into()
            }
        );

        let card1_y = lr.y + theme::HERO_HEIGHT + 1.0;
        let card1_h = theme::TICKET_HEIGHT - theme::ROW_SPACING;
        assert_eq!(
            hit_test_main(
                &state,
                w,
                h,
                card0_x + card_w - 52.0,
                card1_y + card1_h - 10.0
            ),
            MainHit::TicketBody {
                index: 1,
                key: "saved-2".into()
            }
        );

        // Bottom bar
        assert_eq!(
            hit_test_main(&state, w, h, 60.0, h - 20.0),
            MainHit::SearchInput
        );
        let layout = compute_main_layout(&state, w, h);
        let clr = layout.clear_search_rect.unwrap();
        assert_eq!(
            hit_test_main(&state, w, h, clr.x + 8.0, clr.y + 8.0),
            MainHit::ClearSearchButton
        );
        assert_eq!(
            hit_test_main(&state, w, h, w - 40.0, h - 20.0),
            MainHit::PasteFavoriteButton
        );

        // Menu hit-testing
        let menu = MenuState {
            items: vec![
                MenuItemRow {
                    key: "copy".into(),
                    label: "复制".into(),
                    ..Default::default()
                },
                MenuItemRow {
                    separator: true,
                    ..Default::default()
                },
                MenuItemRow {
                    key: "del".into(),
                    label: "删除".into(),
                    danger: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let mh = menu_logical_height(&menu.items);
        assert_eq!(
            hit_test_menu(&menu, 200.0, mh, 60.0, 48.0),
            MenuHit::Row {
                index: 0,
                key: "copy".into(),
                row_y_tenths: 410
            }
        );
        assert_eq!(
            hit_test_menu(&menu, 200.0, mh, 60.0, 41.0 + 27.0 + 9.0 + 10.0),
            MenuHit::Row {
                index: 2,
                key: "del".into(),
                row_y_tenths: 770
            }
        );

        // HRGN notched corners
        let rgn = create_notched_rgn(300, 400, 11);
        assert!(!rgn.is_invalid());
        unsafe {
            assert!(!PtInRegion(rgn, 0, 0).as_bool());
            assert!(!PtInRegion(rgn, 299, 0).as_bool());
            assert!(!PtInRegion(rgn, 0, 399).as_bool());
            assert!(!PtInRegion(rgn, 299, 399).as_bool());
            assert!(PtInRegion(rgn, 150, 200).as_bool());
            let _ = DeleteObject(rgn.into());
        }
    }

    #[test]
    fn vault_locking_expanded_strip_metrics_and_blit_to() {
        let mut canvas = NativeCanvas::new().expect("NativeCanvas::new");

        // 1. Vault locked (no cancel button) vs setup (two password fields + cancel button)
        let locked_state = MainState {
            locked: true,
            ..Default::default()
        };
        assert!(!show_second_row(&locked_state));
        assert_eq!(strip_metrics(&locked_state, 340.0), (0.0, 0.0));
        let locked_er = edit_rects(&locked_state, 340.0, 460.0);
        assert!(locked_er.search.is_none());
        assert!(locked_er.vault_pass1.is_some());
        assert!(locked_er.vault_pass2.is_none());
        let p1 = locked_er.vault_pass1.unwrap();
        assert_eq!(
            hit_test_main(&locked_state, 340.0, 460.0, p1.x + 5.0, p1.y + 5.0),
            MainHit::VaultPass1Input
        );
        canvas
            .render_main(&locked_state, 340, 460, 1.0)
            .expect("render locked");

        let setup_state = MainState {
            vault_mode: "setup".into(),
            vault_error: "两次输入的密码不一致".into(),
            vault_pass1: "123456".into(),
            vault_pass2: "123".into(),
            vault_focus_field: 2,
            ..Default::default()
        };
        let setup_er = edit_rects(&setup_state, 340.0, 460.0);
        assert!(setup_er.vault_pass1.is_some());
        assert!(setup_er.vault_pass2.is_some());
        let vl = compute_main_layout(&setup_state, 340.0, 460.0)
            .vault
            .unwrap();
        assert_eq!(
            hit_test_main(
                &setup_state,
                340.0,
                460.0,
                vl.submit_rect.x + 6.0,
                vl.submit_rect.y + 6.0
            ),
            MainHit::VaultSubmitButton
        );
        let can_r = vl.cancel_rect.unwrap();
        assert_eq!(
            hit_test_main(&setup_state, 340.0, 460.0, can_r.x + 6.0, can_r.y + 6.0),
            MainHit::VaultCancelButton
        );
        canvas
            .render_main(&setup_state, 340, 460, 1.0)
            .expect("render vault setup");

        // 2. Locking screen + GroupHeader + Expanded tickets
        let locking_state = MainState {
            locking: true,
            ..Default::default()
        };
        canvas
            .render_main(&locking_state, 340, 460, 1.0)
            .expect("render locking");

        let expanded_state = MainState {
            virtual_positioned: false,
            showing_all: true,
            rows: vec![
                RecordRow {
                    key: "grp-notepad".into(),
                    body: "记事本".into(),
                    header: true,
                    count: 2,
                    ..Default::default()
                },
                RecordRow {
                    key: "exp-txt".into(),
                    body: "展开全文测试\n".repeat(16),
                    expanded: true,
                    expanded_scroll_y: 24.0,
                    time: "16:20".into(),
                    ..Default::default()
                },
                RecordRow {
                    key: "exp-img-loading".into(),
                    is_image: true,
                    expanded: true,
                    image_badge: "800×600 · PNG".into(),
                    time: "16:21".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let lr = list_viewport_rect(&expanded_state, 340.0, 520.0);
        assert_eq!(
            hit_test_main(&expanded_state, 340.0, 520.0, lr.x + 30.0, lr.y + 10.0),
            MainHit::GroupHeader {
                index: 0,
                key: "grp-notepad".into()
            }
        );
        assert_eq!(
            hit_test_main(
                &expanded_state,
                340.0,
                520.0,
                lr.x + 60.0,
                lr.y + theme::GROUP_HEIGHT + 60.0
            ),
            MainHit::TicketBody {
                index: 1,
                key: "exp-txt".into()
            }
        );
        canvas
            .render_main(&expanded_state, 340, 520, 1.0)
            .expect("render expanded");

        // 3. Menu confirm_clear hit-testing (locked & unlocked)
        let confirm_unlocked = MenuState {
            confirm_clear: true,
            clear_locked: false,
            ..Default::default()
        };
        let cl = compute_menu_confirm_layout(&confirm_unlocked, 240.0, 170.0);
        let tg = cl.toggle_rect.unwrap();
        assert_eq!(
            hit_test_menu(&confirm_unlocked, 240.0, 170.0, tg.x + 5.0, tg.y + 5.0),
            MenuHit::ClearKeepFavoritesToggle
        );
        assert_eq!(
            hit_test_menu(
                &confirm_unlocked,
                240.0,
                170.0,
                cl.primary_btn_rect.x + 5.0,
                cl.primary_btn_rect.y + 5.0
            ),
            MenuHit::ClearConfirmButton
        );
        assert_eq!(
            hit_test_menu(
                &confirm_unlocked,
                240.0,
                170.0,
                cl.cancel_btn_rect.x + 5.0,
                cl.cancel_btn_rect.y + 5.0
            ),
            MenuHit::ClearCancelButton
        );

        let confirm_locked = MenuState {
            confirm_clear: true,
            clear_locked: true,
            ..Default::default()
        };
        let cl_lock = compute_menu_confirm_layout(&confirm_locked, 240.0, 170.0);
        assert_eq!(
            hit_test_menu(
                &confirm_locked,
                240.0,
                170.0,
                cl_lock.primary_btn_rect.x + 5.0,
                cl_lock.primary_btn_rect.y + 5.0
            ),
            MenuHit::ClearUnlockButton
        );

        // 4. Verify blit_to copies rendered DIB pixels into destination Win32 HDC
        unsafe {
            let dst_dc = CreateCompatibleDC(None);
            assert!(!dst_dc.is_invalid());
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: 340,
                    biHeight: -520,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut dst_bits: *mut std::ffi::c_void = ptr::null_mut();
            let dst_bmp =
                CreateDIBSection(Some(dst_dc), &bmi, DIB_RGB_COLORS, &mut dst_bits, None, 0)
                    .expect("dst DIB");
            let old = SelectObject(dst_dc, dst_bmp.into());
            canvas.blit_to(dst_dc, 340, 520);

            let dst_slice = std::slice::from_raw_parts(dst_bits as *const u8, 340 * 520 * 4);
            let src_pixels = canvas.pixels_rgb8();
            let sample_idx = 12 * 340 + 260;
            assert_eq!(
                Rgb8Pixel {
                    r: dst_slice[sample_idx * 4 + 2],
                    g: dst_slice[sample_idx * 4 + 1],
                    b: dst_slice[sample_idx * 4],
                },
                src_pixels[sample_idx]
            );

            let _ = SelectObject(dst_dc, old);
            let _ = DeleteObject(dst_bmp.into());
            let _ = DeleteDC(dst_dc);
        }
    }

    #[test]
    fn tear_animation_frames_have_no_bridge_line_no_overlap_and_neat_sawtooth() {
        // 1. Neat, uniform, equal-pitched triangular sawtooth sequence
        let teeth = generate_neat_sawtooth(135.0, 200.0);
        assert!(teeth.len() >= 15);
        assert_eq!(teeth.first().copied(), Some((135.0, 0.0)));
        assert_eq!(teeth.last().map(|p| p.0), Some(200.0));
        for win in teeth.windows(2) {
            let (y0, r0) = win[0];
            let (y1, r1) = win[1];
            assert!(y1 > y0 && (0.0..=1.0).contains(&r0) && (0.0..=1.0).contains(&r1));
        }
        // Interior pitches are strictly uniform 3.0px steps alternating 0.0 <-> 1.0
        for (idx, &(yi, ri)) in teeth[..teeth.len() - 1].iter().enumerate() {
            assert!((yi - (135.0 + idx as f32 * 3.0)).abs() < 1e-4);
            let expected_r = if idx % 2 == 1 { 1.0 } else { 0.0 };
            assert!((ri - expected_r).abs() < 1e-4);
        }

        // 2. Render tear animation frames (0.0, 0.25, 0.5, 0.72, 0.88, 1.0) with selected = true
        let mut canvas = NativeCanvas::new().expect("NativeCanvas::new");
        let pw = 340_u32;
        let ph = 460_u32;
        let make_state = |key: &str, tear_progress: f32, claimed: bool| MainState {
            dark: false,
            rows: vec![RecordRow {
                key: key.into(),
                body: "自然撕票断口与两阶段裂纹扩展几何验收".into(),
                time: "16:45".into(),
                app: "Notepad".into(),
                kind: "退格".into(),
                reason: "连删保护".into(),
                shortcut_badge: "1".into(),
                selected: true,
                claimed,
                tear_progress,
                count: 1,
                y_px: 0.0,
                ..Default::default()
            }],
            ..Default::default()
        };

        let base_state = make_state("ticket-alpha", 0.0, false);
        let lr = list_viewport_rect(&base_state, pw as f32, ph as f32);
        let card = ticket_card_layout(lr, lr.y, row_height(&base_state.rows[0]), false).card_rect;
        let gap_x = (card.x + 48.0 + 4.0).round() as u32;
        let top_y = card.y.round() as u32;
        let bot_y = (card.y + card.h - 1.0).round() as u32;
        let mid_y = (card.y + card.h * 0.5).round() as u32;

        let mut prev_frame: Option<Vec<Rgb8Pixel>> = None;
        for &tp in &[0.0_f32, 0.25, 0.5, 0.72, 0.88, 1.0] {
            let st = make_state("ticket-alpha", tp, tp >= 1.0);
            canvas
                .render_main(&st, pw, ph, 1.0)
                .unwrap_or_else(|e| panic!("render tear_progress={tp} failed: {e}"));
            let pixels = canvas.pixels_rgb8();
            assert_eq!(pixels.len(), (pw * ph) as usize);

            if let Some(ref prev) = prev_frame {
                assert_ne!(
                    prev, &pixels,
                    "consecutive tear animation frame at {tp} must advance visually"
                );
            }

            if (tp - 0.5).abs() < 1e-4 {
                // Mid-tear: neat horizontal gap is already cleanly open from top to bottom with zero yellow bridge line!
                let mid_open_x = (card.x + 48.0 + 3.0).round() as u32;
                let top_px = px_at(&pixels, pw, mid_open_x, top_y);
                let bot_px = px_at(&pixels, pw, mid_open_x, bot_y);
                assert!(
                    color_close(top_px, Palette::LIGHT.board_front, 4),
                    "Mid-tear top gap must show board_front, got {top_px:?}"
                );
                assert!(
                    color_close(bot_px, Palette::LIGHT.board_front, 4),
                    "Mid-tear bottom gap must show board_front, got {bot_px:?}"
                );
                assert!(
                    !color_close(top_px, Palette::LIGHT.accent, 24),
                    "Mid-tear top gap must NEVER have yellow accent bridge line"
                );
            }

            if (tp - 1.0).abs() < 1e-4 {
                for &(label, sy) in &[("top", top_y), ("mid", mid_y), ("bottom", bot_y)] {
                    let gpx = px_at(&pixels, pw, gap_x, sy);
                    assert!(
                        color_close(gpx, Palette::LIGHT.board_front, 4),
                        "tear_progress=1.0 {label} gap pixel at ({gap_x}, {sy}) must be board_front, got {gpx:?}"
                    );
                    assert!(
                        !color_close(gpx, Palette::LIGHT.accent, 24),
                        "tear_progress=1.0 {label} gap pixel must NOT be yellow accent bridge, got {gpx:?}"
                    );
                }
            }

            prev_frame = Some(pixels);
        }

        // Static claimed=true (with tear_progress=0.0 fallback -> effective 1.0) must match & have zero bridge
        let static_claimed = make_state("ticket-alpha", 0.0, true);
        canvas
            .render_main(&static_claimed, pw, ph, 1.0)
            .expect("render static claimed");
        let static_px = canvas.pixels_rgb8();
        assert!(color_close(
            px_at(&static_px, pw, gap_x, top_y),
            Palette::LIGHT.board_front,
            4
        ));
        assert!(color_close(
            px_at(&static_px, pw, gap_x, bot_y),
            Palette::LIGHT.board_front,
            4
        ));

        // Uniform neat sawtooth: "ticket-alpha" and "ticket-beta" share the exact same crisp sawtooth teeth
        let beta_claimed = make_state("ticket-beta", 1.0, true);
        canvas
            .render_main(&beta_claimed, pw, ph, 1.0)
            .expect("render beta claimed");
        let beta_px = canvas.pixels_rgb8();
        let band_x0 = (card.x + 44.0).round() as u32;
        let band_x1 = (card.x + 59.0).round() as u32;
        for sy in (top_y + 4)..(bot_y - 3) {
            for sx in band_x0..=band_x1 {
                assert_eq!(
                    px_at(&static_px, pw, sx, sy),
                    px_at(&beta_px, pw, sx, sy),
                    "neat sawtooth teeth must be uniform across tickets at ({sx}, {sy})"
                );
            }
        }

        // 3. Board flip horizontal squeeze must squeeze tickets together with board (zero overhang)
        let mut flip_state = make_state("ticket-alpha", 0.0, false);
        flip_state.flipping = true;
        flip_state.flip_progress = 0.5; // peak squeeze = 0.35 around cx = 170
        canvas
            .render_main(&flip_state, pw, ph, 1.0)
            .expect("render flipping board");
        let flip_px = canvas.pixels_rgb8();
        let probe_y = (card.y + 24.0).round() as u32;
        assert!(
            color_close(
                px_at(&flip_px, pw, 24, probe_y),
                Palette::LIGHT.board_back,
                4
            ),
            "left overhang outside squeezed board must be board_back, not ticket paper"
        );
        assert!(
            color_close(
                px_at(&flip_px, pw, 316, probe_y),
                Palette::LIGHT.board_back,
                4
            ),
            "right overhang outside squeezed board must be board_back, not ticket paper"
        );
    }
}
