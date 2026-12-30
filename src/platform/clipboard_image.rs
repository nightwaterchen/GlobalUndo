use super::desktop::{self, ClipboardWriteGuard, SELF_CLIPBOARD_SEQ, SELF_CLIPBOARD_WRITING};
use crate::core::ClipFormats;
use sha2::{Digest, Sha256};
use std::sync::atomic::Ordering::Acquire;
use std::{
    io::Cursor,
    path::Path,
    sync::{Arc, OnceLock},
};
use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::*,
        Graphics::{
            Gdi::*,
            Imaging::{
                CLSID_WICImagingFactory, GUID_WICPixelFormat32bppRGBA, IWICImagingFactory,
                WICConvertBitmapSource, WICDecodeMetadataCacheOnDemand,
            },
        },
        System::{
            Com::{
                CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
                COINIT_APARTMENTTHREADED,
            },
            DataExchange::*,
            Memory::*,
        },
        UI::Shell::{DragQueryFileW, HDROP},
    },
};

pub const MAX_CLIPBOARD_IMAGE_BYTES: usize = 20 * 1024 * 1024;
pub(super) const MAX_CLIPBOARD_FORMAT_BYTES: usize = 20 * 1024 * 1024;
const MAX_RAW_DIB_BYTES: usize = 64 * 1024 * 1024;
const MAX_IMAGE_DIM: u32 = 16384;
const MAX_DECODED_RGBA_BYTES: u64 = 128 * 1024 * 1024;

const CF_DIB_ID: u32 = 8;
const CF_UNICODETEXT_ID: u32 = 13;
const CF_HDROP_ID: u32 = 15;
const CF_DIBV5_ID: u32 = 17;

#[derive(Clone, Debug)]
pub enum RichClipboardRead {
    Text {
        text: String,
        source_title: String,
        seq: u32,
        formats: Option<Arc<ClipFormats>>,
    },
    Image {
        png: Vec<u8>,
        sha256: String,
        width: u32,
        height: u32,
        format: String,
        source_path: String,
        source_title: String,
        seq: u32,
        formats: Option<Arc<ClipFormats>>,
    },
    SkipSensitive(&'static str),
    Empty,
    SelfOwned,
    Busy(String),
}

struct RegisteredFormats {
    png: u32,
    mime_png: u32,
    xml_spreadsheet: u32,
    biff12: u32,
    biff8: u32,
    rtf: u32,
    csv: u32,
    html: u32,
    drop_effect: u32,
}

fn formats() -> &'static RegisteredFormats {
    static REG: OnceLock<RegisteredFormats> = OnceLock::new();
    REG.get_or_init(|| unsafe {
        let reg = |name: &str| RegisterClipboardFormatW(PCWSTR(desktop::wide(name).as_ptr()));
        RegisteredFormats {
            png: reg("PNG"),
            mime_png: reg("image/png"),
            xml_spreadsheet: reg("XML Spreadsheet"),
            biff12: reg("Biff12"),
            biff8: reg("Biff8"),
            rtf: reg("Rich Text Format"),
            csv: reg("CSV"),
            html: reg("HTML Format"),
            drop_effect: reg("Preferred DropEffect"),
        }
    })
}

pub(super) fn png_clipboard_format() -> u32 {
    formats().png
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub(crate) fn is_office_or_spreadsheet_app(proc_name: &str) -> bool {
    let lower = proc_name.trim().to_ascii_lowercase();
    let stem = lower
        .strip_suffix(".exe")
        .or_else(|| lower.strip_suffix(".bin"))
        .unwrap_or(&lower);
    matches!(
        stem,
        "excel" | "et" | "wps" | "winword" | "powerpnt" | "wpp" | "scalc" | "soffice"
    )
}

pub(crate) fn is_url_only_text(trimmed: &str) -> bool {
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("file://")
        || lower.starts_with("blob:")
        || lower.starts_with("data:image/")
}

pub(crate) fn should_prefer_text_over_image(
    text: Option<&str>,
    owner_app: Option<&str>,
    fg_app: Option<&str>,
    has_spreadsheet_or_rtf: bool,
    has_html: bool,
) -> bool {
    let Some(raw) = text else {
        return false;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    if owner_app.is_some_and(is_office_or_spreadsheet_app)
        || fg_app.is_some_and(is_office_or_spreadsheet_app)
    {
        return true;
    }
    if has_spreadsheet_or_rtf {
        return true;
    }
    if has_html && !is_url_only_text(trimmed) {
        return true;
    }
    false
}

pub(crate) fn is_supported_image_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "bmp" | "gif" | "webp" | "ico" | "tif" | "tiff"
    )
}

pub fn validate_png_header(png_bytes: &[u8]) -> Result<(u32, u32), String> {
    if png_bytes.len() < 33 || png_bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        return Err("PNG 大小超出范围".into());
    }
    if &png_bytes[..8] != b"\x89PNG\r\n\x1a\n" {
        return Err("PNG 文件头无效".into());
    }
    let reader = png::Decoder::new(Cursor::new(png_bytes))
        .read_info()
        .map_err(|e| format!("PNG 解析失败: {e}"))?;
    let info = reader.info();
    if info.width == 0
        || info.height == 0
        || info.width > MAX_IMAGE_DIM * 2
        || info.height > MAX_IMAGE_DIM * 2
    {
        return Err("PNG 尺寸无效".into());
    }
    Ok((info.width, info.height))
}

pub fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "图像尺寸溢出".to_owned())?;
    if width == 0 || height == 0 || rgba.len() != expected {
        return Err("RGBA 缓冲区尺寸不匹配".into());
    }
    let opaque = rgba.as_chunks::<4>().0.iter().all(|p| p[3] == 255);
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        if opaque {
            encoder.set_color(png::ColorType::Rgb);
            let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
            let mut rgb = Vec::with_capacity((width as usize) * (height as usize) * 3);
            for p in rgba.as_chunks::<4>().0 {
                rgb.extend_from_slice(&p[..3]);
            }
            writer.write_image_data(&rgb).map_err(|e| e.to_string())?;
        } else {
            encoder.set_color(png::ColorType::Rgba);
            let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
            writer.write_image_data(rgba).map_err(|e| e.to_string())?;
        }
    }
    if out.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        return Err("编码后的 PNG 超过 20 MB 上限".into());
    }
    Ok(out)
}

fn extract_channel(pixel: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let max_val = mask >> shift;
    let val = (pixel & mask) >> shift;
    if max_val == 255 {
        val as u8
    } else if max_val > 255 {
        let extra = (32 - max_val.leading_zeros()).saturating_sub(8);
        (val >> extra) as u8
    } else {
        ((val as u64 * 255 + (max_val as u64 / 2)) / max_val as u64).min(255) as u8
    }
}

pub fn dib_to_rgba(dib: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    if dib.len() < 40 || dib.len() > MAX_RAW_DIB_BYTES {
        return Err("DIB 数据大小无效".into());
    }
    let bi_size = u32::from_le_bytes(dib[0..4].try_into().unwrap()) as usize;
    if bi_size < 40 || bi_size > dib.len() {
        return Err("DIB 头部长度无效".into());
    }
    let bi_width = i32::from_le_bytes(dib[4..8].try_into().unwrap());
    let bi_height = i32::from_le_bytes(dib[8..12].try_into().unwrap());
    if bi_width <= 0 || bi_height == 0 || bi_height == i32::MIN {
        return Err("DIB 宽高无效".into());
    }
    let width = bi_width as u32;
    let top_down = bi_height < 0;
    let height = bi_height.unsigned_abs();
    if width > MAX_IMAGE_DIM
        || height > MAX_IMAGE_DIM
        || (width as u64) * (height as u64) * 4 > MAX_DECODED_RGBA_BYTES
    {
        return Err("DIB 分辨率超出上限".into());
    }

    let bit_count = u16::from_le_bytes(dib[14..16].try_into().unwrap());
    let compression = u32::from_le_bytes(dib[16..20].try_into().unwrap());
    let clr_used = u32::from_le_bytes(dib[32..36].try_into().unwrap());

    // BI_PNG = 5: embedded PNG stream right after header
    if compression == 5 {
        let png_slice = &dib[bi_size..];
        return decode_png_rgba(png_slice, 0);
    }

    // BI_RLE8 (1) / BI_RLE4 (2): use GDI fallback
    if matches!(compression, 1 | 2) {
        return dib_to_rgba_gdi_fallback(dib, width, height);
    }

    if !matches!(compression, 0 | 3 | 6) {
        return Err(format!("不支持的 DIB 压缩格式: {compression}"));
    }
    if !matches!(bit_count, 1 | 4 | 8 | 16 | 24 | 32) {
        return Err(format!("不支持的 DIB 位深: {bit_count}"));
    }

    let stride = (width as usize * bit_count as usize).div_ceil(32) * 4;
    let needed_pixels = stride
        .checked_mul(height as usize)
        .ok_or_else(|| "DIB 行跨度溢出".to_owned())?;

    let mut offset = bi_size;
    let (mut r_mask, mut g_mask, mut b_mask, mut a_mask, mut has_explicit_alpha_mask) =
        if bit_count == 16 {
            (0x7C00u32, 0x03E0u32, 0x001Fu32, 0u32, false)
        } else {
            (
                0x00FF_0000u32,
                0x0000_FF00u32,
                0x0000_00FFu32,
                0xFF00_0000u32,
                false,
            )
        };

    if matches!(compression, 3 | 6) {
        if bi_size == 40 {
            let mask_count = if compression == 6 { 4 } else { 3 };
            if dib.len() < 40 + mask_count * 4 {
                return Err("DIB bitfields 掩码截断".into());
            }
            r_mask = u32::from_le_bytes(dib[40..44].try_into().unwrap());
            g_mask = u32::from_le_bytes(dib[44..48].try_into().unwrap());
            b_mask = u32::from_le_bytes(dib[48..52].try_into().unwrap());
            if compression == 6 {
                a_mask = u32::from_le_bytes(dib[52..56].try_into().unwrap());
                has_explicit_alpha_mask = a_mask != 0;
            } else {
                a_mask = 0;
            }
            offset = 40 + mask_count * 4;
        } else if bi_size >= 52 {
            r_mask = u32::from_le_bytes(dib[40..44].try_into().unwrap());
            g_mask = u32::from_le_bytes(dib[44..48].try_into().unwrap());
            b_mask = u32::from_le_bytes(dib[48..52].try_into().unwrap());
            a_mask = if bi_size >= 56 {
                u32::from_le_bytes(dib[52..56].try_into().unwrap())
            } else {
                0
            };
            has_explicit_alpha_mask = a_mask != 0;
            // Windows GDI CF_DIBV5 + BI_BITFIELDS quirk: 3 duplicate DWORD masks may follow the 124-byte header
            if bi_size >= 108
                && compression == 3
                && dib.len() >= bi_size + 12 + needed_pixels
                && (dib.len() == bi_size + 12 + needed_pixels
                    || dib[bi_size..bi_size + 12] == dib[40..52])
            {
                offset = bi_size + 12;
            }
        }
    }

    let mut palette: &[[u8; 4]] = &[];
    if bit_count <= 8 {
        let entries = if clr_used != 0 {
            (clr_used as usize).min(1usize << bit_count)
        } else {
            1usize << bit_count
        };
        let pal_bytes = entries * 4;
        if dib.len() < offset + pal_bytes {
            return Err("DIB 调色板截断".into());
        }
        palette = unsafe {
            std::slice::from_raw_parts(
                dib[offset..offset + pal_bytes].as_ptr().cast::<[u8; 4]>(),
                entries,
            )
        };
        offset += pal_bytes;
    } else if clr_used > 0 {
        let extra = (clr_used as usize).saturating_mul(4);
        if dib.len() >= offset + extra + needed_pixels {
            offset += extra;
        }
    }

    if dib.len() < offset + needed_pixels {
        return Err("DIB 像素数据截断".into());
    }
    let pixels = &dib[offset..offset + needed_pixels];
    let mut rgba = vec![0u8; (width as usize) * (height as usize) * 4];
    let mut any_nonzero_alpha = false;

    for out_y in 0..height as usize {
        let src_y = if top_down {
            out_y
        } else {
            height as usize - 1 - out_y
        };
        let row = &pixels[src_y * stride..(src_y + 1) * stride];
        let dst_row = &mut rgba[out_y * (width as usize * 4)..(out_y + 1) * (width as usize * 4)];

        match bit_count {
            32 => {
                for x in 0..width as usize {
                    let px = u32::from_le_bytes(row[x * 4..x * 4 + 4].try_into().unwrap());
                    let r = extract_channel(px, r_mask);
                    let g = extract_channel(px, g_mask);
                    let b = extract_channel(px, b_mask);
                    let a = if a_mask != 0 {
                        extract_channel(px, a_mask)
                    } else {
                        255
                    };
                    if a != 0 {
                        any_nonzero_alpha = true;
                    }
                    let d = &mut dst_row[x * 4..x * 4 + 4];
                    d[0] = r;
                    d[1] = g;
                    d[2] = b;
                    d[3] = a;
                }
            }
            24 => {
                for x in 0..width as usize {
                    let s = &row[x * 3..x * 3 + 3];
                    let d = &mut dst_row[x * 4..x * 4 + 4];
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = 255;
                }
                any_nonzero_alpha = true;
            }
            16 => {
                for x in 0..width as usize {
                    let px = u16::from_le_bytes(row[x * 2..x * 2 + 2].try_into().unwrap()) as u32;
                    let d = &mut dst_row[x * 4..x * 4 + 4];
                    d[0] = extract_channel(px, r_mask);
                    d[1] = extract_channel(px, g_mask);
                    d[2] = extract_channel(px, b_mask);
                    d[3] = if has_explicit_alpha_mask {
                        let a = extract_channel(px, a_mask);
                        if a != 0 {
                            any_nonzero_alpha = true;
                        }
                        a
                    } else {
                        any_nonzero_alpha = true;
                        255
                    };
                }
            }
            8 => {
                for x in 0..width as usize {
                    let c = palette
                        .get(row[x] as usize)
                        .copied()
                        .unwrap_or([0, 0, 0, 0]);
                    let d = &mut dst_row[x * 4..x * 4 + 4];
                    d[0] = c[2];
                    d[1] = c[1];
                    d[2] = c[0];
                    d[3] = 255;
                }
                any_nonzero_alpha = true;
            }
            4 => {
                for x in 0..width as usize {
                    let byte = row[x / 2];
                    let idx = if x & 1 == 0 {
                        (byte >> 4) & 0x0F
                    } else {
                        byte & 0x0F
                    } as usize;
                    let c = palette.get(idx).copied().unwrap_or([0, 0, 0, 0]);
                    let d = &mut dst_row[x * 4..x * 4 + 4];
                    d[0] = c[2];
                    d[1] = c[1];
                    d[2] = c[0];
                    d[3] = 255;
                }
                any_nonzero_alpha = true;
            }
            1 => {
                for x in 0..width as usize {
                    let idx = ((row[x / 8] >> (7 - (x & 7))) & 1) as usize;
                    let c = palette.get(idx).copied().unwrap_or([0, 0, 0, 0]);
                    let d = &mut dst_row[x * 4..x * 4 + 4];
                    d[0] = c[2];
                    d[1] = c[1];
                    d[2] = c[0];
                    d[3] = 255;
                }
                any_nonzero_alpha = true;
            }
            _ => unreachable!(),
        }
    }

    // Legacy GDI 32bpp BGRX DIBs leave all alpha bytes at 0; promote to opaque 255.
    if bit_count == 32 && !any_nonzero_alpha {
        for px in rgba.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
    }

    Ok((width, height, rgba))
}

fn dib_to_rgba_gdi_fallback(
    dib: &[u8],
    width: u32,
    height: u32,
) -> Result<(u32, u32, Vec<u8>), String> {
    let bi_size = u32::from_le_bytes(dib[0..4].try_into().unwrap()) as usize;
    let bit_count = u16::from_le_bytes(dib[14..16].try_into().unwrap());
    let compression = u32::from_le_bytes(dib[16..20].try_into().unwrap());
    let bi_size_image = u32::from_le_bytes(dib[20..24].try_into().unwrap()) as usize;
    let clr_used = u32::from_le_bytes(dib[32..36].try_into().unwrap()) as usize;
    if !((compression == 1 && bit_count == 8) || (compression == 2 && bit_count == 4)) {
        return Err(format!(
            "无效的 RLE DIB 位深/压缩组合: comp={compression}, bpp={bit_count}"
        ));
    }
    let max_pal = 1usize << bit_count;
    let pal_entries = if clr_used != 0 {
        clr_used.min(max_pal)
    } else {
        max_pal
    };
    let bits_offset = bi_size
        .checked_add(pal_entries * 4)
        .ok_or_else(|| "RLE DIB 偏移溢出".to_owned())?;
    if bits_offset >= dib.len() {
        return Err("RLE DIB 数据不足".into());
    }
    let avail = dib.len() - bits_offset;
    if bi_size_image > avail {
        return Err("RLE DIB 数据截断".into());
    }
    let payload_len = if bi_size_image > 0 {
        bi_size_image
    } else {
        avail
    };
    // Append an explicit RLE EOB sentinel (0x00, 0x01) so StretchDIBits can never read past the buffer.
    let mut safe_bits = Vec::with_capacity(payload_len + 2);
    safe_bits.extend_from_slice(&dib[bits_offset..bits_offset + payload_len]);
    if !safe_bits.ends_with(&[0x00, 0x01]) {
        safe_bits.extend_from_slice(&[0x00, 0x01]);
    }
    let mut safe_header = dib[..bits_offset].to_vec();
    safe_header[20..24].copy_from_slice(&(safe_bits.len() as u32).to_le_bytes());

    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            return Err("CreateCompatibleDC 失败".into());
        }
        let mut ptr = std::ptr::null_mut();
        let dst_info = desktop::dib_info(width as i32, -(height as i32));
        let Ok(bmp) = CreateDIBSection(Some(dc), &dst_info, DIB_RGB_COLORS, &mut ptr, None, 0)
        else {
            let _ = DeleteDC(dc);
            return Err("创建临时 DIBSection 失败".into());
        };
        if bmp.is_invalid() || ptr.is_null() {
            let _ = DeleteObject(HGDIOBJ(bmp.0));
            let _ = DeleteDC(dc);
            return Err("临时 DIBSection 指针为空".into());
        }
        let old = SelectObject(dc, HGDIOBJ(bmp.0));
        let copied = StretchDIBits(
            dc,
            0,
            0,
            width as i32,
            height as i32,
            0,
            0,
            width as i32,
            height as i32,
            Some(safe_bits.as_ptr().cast()),
            safe_header.as_ptr().cast::<BITMAPINFO>(),
            DIB_RGB_COLORS,
            SRCCOPY,
        );
        let byte_len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| "DIB 像素尺寸溢出".to_owned());
        let mut rgba = match byte_len {
            Ok(len) => std::slice::from_raw_parts(ptr.cast::<u8>(), len).to_vec(),
            Err(e) => {
                SelectObject(dc, old);
                let _ = DeleteObject(HGDIOBJ(bmp.0));
                let _ = DeleteDC(dc);
                return Err(e);
            }
        };
        SelectObject(dc, old);
        let _ = DeleteObject(HGDIOBJ(bmp.0));
        let _ = DeleteDC(dc);
        if copied <= 0 {
            return Err("GDI RLE 解码失败".into());
        }
        for p in rgba.as_chunks_mut::<4>().0 {
            p.swap(0, 2);
            p[3] = 255;
        }
        Ok((width, height, rgba))
    }
}

pub fn dib_to_png_bytes(dib: &[u8]) -> Result<(Vec<u8>, u32, u32), String> {
    let (w, h, rgba) = dib_to_rgba(dib)?;
    let png = encode_rgba_png(w, h, &rgba)?;
    Ok((png, w, h))
}

pub fn png_to_dib_and_dibv5_bytes(png_bytes: &[u8]) -> Result<(Vec<u8>, Vec<u8>), String> {
    let (w, h, rgba) = decode_png_rgba(png_bytes, 0)?;
    let pixel_bytes = (w as usize)
        .checked_mul(h as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "DIB 尺寸溢出".to_owned())?;
    let mut dib = Vec::with_capacity(40 + pixel_bytes);
    dib.extend_from_slice(&40u32.to_le_bytes()); // biSize
    dib.extend_from_slice(&(w as i32).to_le_bytes()); // biWidth
    dib.extend_from_slice(&(h as i32).to_le_bytes()); // biHeight (positive = bottom-up)
    dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    dib.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    dib.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    dib.extend_from_slice(&(pixel_bytes as u32).to_le_bytes()); // biSizeImage
    dib.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    dib.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    // 124-byte BITMAPV5HEADER with BI_BITFIELDS (3) + explicit ARGB masks + LCS_sRGB preserving straight alpha
    let mut dibv5 = Vec::with_capacity(124 + pixel_bytes);
    dibv5.extend_from_slice(&124u32.to_le_bytes()); // bV5Size
    dibv5.extend_from_slice(&(w as i32).to_le_bytes()); // bV5Width
    dibv5.extend_from_slice(&(h as i32).to_le_bytes()); // bV5Height (positive = bottom-up)
    dibv5.extend_from_slice(&1u16.to_le_bytes()); // bV5Planes
    dibv5.extend_from_slice(&32u16.to_le_bytes()); // bV5BitCount
    dibv5.extend_from_slice(&3u32.to_le_bytes()); // bV5Compression = BI_BITFIELDS
    dibv5.extend_from_slice(&(pixel_bytes as u32).to_le_bytes()); // bV5SizeImage
    dibv5.extend_from_slice(&0i32.to_le_bytes()); // bV5XPelsPerMeter
    dibv5.extend_from_slice(&0i32.to_le_bytes()); // bV5YPelsPerMeter
    dibv5.extend_from_slice(&0u32.to_le_bytes()); // bV5ClrUsed
    dibv5.extend_from_slice(&0u32.to_le_bytes()); // bV5ClrImportant
    dibv5.extend_from_slice(&0x00FF_0000u32.to_le_bytes()); // bV5RedMask
    dibv5.extend_from_slice(&0x0000_FF00u32.to_le_bytes()); // bV5GreenMask
    dibv5.extend_from_slice(&0x0000_00FFu32.to_le_bytes()); // bV5BlueMask
    dibv5.extend_from_slice(&0xFF00_0000u32.to_le_bytes()); // bV5AlphaMask
    dibv5.extend_from_slice(&0x7352_4742u32.to_le_bytes()); // bV5CSType = LCS_sRGB ('sRGB')
    dibv5.extend_from_slice(&[0u8; 36]); // bV5Endpoints (CIEXYZTRIPLE)
    dibv5.extend_from_slice(&0u32.to_le_bytes()); // bV5GammaRed
    dibv5.extend_from_slice(&0u32.to_le_bytes()); // bV5GammaGreen
    dibv5.extend_from_slice(&0u32.to_le_bytes()); // bV5GammaBlue
    dibv5.extend_from_slice(&4u32.to_le_bytes()); // bV5Intent = LCS_GM_IMAGES
    dibv5.extend_from_slice(&0u32.to_le_bytes()); // bV5ProfileData
    dibv5.extend_from_slice(&0u32.to_le_bytes()); // bV5ProfileSize
    dibv5.extend_from_slice(&0u32.to_le_bytes()); // bV5Reserved
    debug_assert_eq!(dibv5.len(), 124);

    let row_bytes = (w as usize) * 4;
    for y in (0..h as usize).rev() {
        let src_row = &rgba[y * row_bytes..(y + 1) * row_bytes];
        for px in src_row.as_chunks::<4>().0 {
            let (r, g, b, a) = (px[0], px[1], px[2], px[3]);
            dibv5.extend_from_slice(&[b, g, r, a]);
            // Composite over white for legacy Win32 CF_DIB consumers (Paint, legacy GDI) while "PNG" / CF_DIBV5 keep full alpha.
            let (bo, go, ro) = if a == 255 {
                (b, g, r)
            } else if a == 0 {
                (255, 255, 255)
            } else {
                let a32 = a as u32;
                let inv = 255 - a32;
                (
                    ((b as u32 * a32 + 255 * inv + 127) / 255) as u8,
                    ((g as u32 * a32 + 255 * inv + 127) / 255) as u8,
                    ((r as u32 * a32 + 255 * inv + 127) / 255) as u8,
                )
            };
            dib.extend_from_slice(&[bo, go, ro, 255]);
        }
    }
    Ok((dib, dibv5))
}

pub(super) fn png_to_dib_bytes(png_bytes: &[u8]) -> Result<Vec<u8>, String> {
    png_to_dib_and_dibv5_bytes(png_bytes).map(|(dib, _)| dib)
}

pub fn decode_png_rgba(png_bytes: &[u8], max_dim: u32) -> Result<(u32, u32, Vec<u8>), String> {
    if png_bytes.len() < 33 || png_bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        return Err("PNG 数据大小超出范围".into());
    }
    let mut decoder = png::Decoder::new(Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("PNG 解码失败: {e}"))?;
    let (w, h) = (reader.info().width, reader.info().height);
    if w == 0
        || h == 0
        || w > MAX_IMAGE_DIM * 2
        || h > MAX_IMAGE_DIM * 2
        || (w as u64) * (h as u64) * 4 > MAX_DECODED_RGBA_BYTES * 2
    {
        return Err("PNG 尺寸无效".into());
    }
    let buf_size = reader
        .output_buffer_size()
        .ok_or_else(|| "PNG 缓冲区大小溢出".to_owned())?;
    let mut raw = vec![0u8; buf_size];
    let frame = reader
        .next_frame(&mut raw)
        .map_err(|e| format!("PNG 帧读取失败: {e}"))?;
    let data = &raw[..frame.buffer_size()];

    let px_count = (w as usize) * (h as usize);
    let rgba = match frame.color_type {
        png::ColorType::Rgba => {
            if data.len() < px_count * 4 {
                return Err("PNG RGBA 数据不足".into());
            }
            data[..px_count * 4].to_vec()
        }
        png::ColorType::Rgb => {
            if data.len() < px_count * 3 {
                return Err("PNG RGB 数据不足".into());
            }
            let mut out = Vec::with_capacity(px_count * 4);
            for p in data[..px_count * 3].as_chunks::<3>().0 {
                out.extend_from_slice(&[p[0], p[1], p[2], 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            if data.len() < px_count * 2 {
                return Err("PNG GA 数据不足".into());
            }
            let mut out = Vec::with_capacity(px_count * 4);
            for p in data[..px_count * 2].as_chunks::<2>().0 {
                out.extend_from_slice(&[p[0], p[0], p[0], p[1]]);
            }
            out
        }
        png::ColorType::Grayscale => {
            if data.len() < px_count {
                return Err("PNG Gray 数据不足".into());
            }
            let mut out = Vec::with_capacity(px_count * 4);
            for &g in &data[..px_count] {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        png::ColorType::Indexed => return Err("未展开的索引色 PNG".into()),
    };

    if max_dim == 0 || (w <= max_dim && h <= max_dim) {
        return Ok((w, h, rgba));
    }
    let (dst_w, dst_h) = if w >= h {
        let dw = max_dim;
        let dh = ((h as u64 * max_dim as u64 + (w as u64 / 2)) / w as u64).max(1) as u32;
        (dw, dh)
    } else {
        let dh = max_dim;
        let dw = ((w as u64 * max_dim as u64 + (h as u64 / 2)) / h as u64).max(1) as u32;
        (dw, dh)
    };
    let scaled = downscale_rgba_box(&rgba, w, h, dst_w, dst_h);
    Ok((dst_w, dst_h, scaled))
}

fn downscale_rgba_box(src: &[u8], src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Vec<u8> {
    let mut dst = vec![0u8; (dst_w as usize) * (dst_h as usize) * 4];
    let (sw, sh, dw, dh) = (
        src_w as usize,
        src_h as usize,
        dst_w as usize,
        dst_h as usize,
    );

    for dy in 0..dh {
        let y0 = (dy * sh) / dh;
        let y1 = ((dy + 1) * sh).div_ceil(dh).min(sh).max(y0 + 1);
        for dx in 0..dw {
            let x0 = (dx * sw) / dw;
            let x1 = ((dx + 1) * sw).div_ceil(dw).min(sw).max(x0 + 1);
            let (mut sum_r, mut sum_g, mut sum_b, mut sum_a, mut count) =
                (0u64, 0u64, 0u64, 0u64, 0u64);
            for sy in y0..y1 {
                let row_base = sy * sw * 4;
                for sx in x0..x1 {
                    let p = &src[row_base + sx * 4..row_base + sx * 4 + 4];
                    let a = p[3] as u64;
                    sum_r += p[0] as u64 * a;
                    sum_g += p[1] as u64 * a;
                    sum_b += p[2] as u64 * a;
                    sum_a += a;
                    count += 1;
                }
            }
            let out = &mut dst[(dy * dw + dx) * 4..(dy * dw + dx) * 4 + 4];
            if sum_a == 0 || count == 0 {
                out.copy_from_slice(&[0, 0, 0, 0]);
            } else {
                out[0] = ((sum_r + sum_a / 2) / sum_a).min(255) as u8;
                out[1] = ((sum_g + sum_a / 2) / sum_a).min(255) as u8;
                out[2] = ((sum_b + sum_a / 2) / sum_a).min(255) as u8;
                out[3] = ((sum_a + count / 2) / count).min(255) as u8;
            }
        }
    }
    dst
}

struct ComScope(bool);
impl ComScope {
    unsafe fn enter() -> Self {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        Self(hr == S_OK || hr == S_FALSE)
    }
}
impl Drop for ComScope {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

pub fn decode_image_file_to_png(path: &Path) -> Result<(Vec<u8>, u32, u32), String> {
    if !is_supported_image_extension(path) {
        return Err("不支持的图片文件扩展名".into());
    }
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_CLIPBOARD_IMAGE_BYTES as u64 {
        return Err("图片文件不存在或超过 20 MB".into());
    }
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("png"))
    {
        if let Ok(bytes) = std::fs::read(path) {
            if let Ok((w, h)) = validate_png_header(&bytes) {
                return Ok((bytes, w, h));
            }
        }
    }

    unsafe {
        let _com = ComScope::enter();
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("WIC 初始化失败: {e}"))?;
        let wide_path = desktop::wide(&path.to_string_lossy());
        let decoder = factory
            .CreateDecoderFromFilename(
                PCWSTR(wide_path.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )
            .map_err(|e| format!("WIC 打开图片失败: {e}"))?;
        let frame = decoder
            .GetFrame(0)
            .map_err(|e| format!("WIC 读取帧失败: {e}"))?;
        let (mut w, mut h) = (0u32, 0u32);
        frame
            .GetSize(&mut w, &mut h)
            .map_err(|e| format!("WIC 获取尺寸失败: {e}"))?;
        if w == 0
            || h == 0
            || w > MAX_IMAGE_DIM
            || h > MAX_IMAGE_DIM
            || (w as u64) * (h as u64) * 4 > MAX_DECODED_RGBA_BYTES
        {
            return Err("WIC 图片尺寸超出范围".into());
        }
        let converted = WICConvertBitmapSource(&GUID_WICPixelFormat32bppRGBA, &frame)
            .map_err(|e| format!("WIC 像素格式转换失败: {e}"))?;
        let stride = w * 4;
        let mut rgba = vec![0u8; (stride as usize) * (h as usize)];
        converted
            .CopyPixels(std::ptr::null(), stride, &mut rgba)
            .map_err(|e| format!("WIC 拷贝像素失败: {e}"))?;
        let png = encode_rgba_png(w, h, &rgba)?;
        Ok((png, w, h))
    }
}

pub(super) unsafe fn alloc_bytes_global(bytes: &[u8]) -> windows::core::Result<HGLOBAL> {
    let h = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1))?;
    let ptr = GlobalLock(h);
    if ptr.is_null() {
        let _ = GlobalFree(Some(h));
        return Err(E_OUTOFMEMORY.into());
    }
    if !bytes.is_empty() {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
    }
    let _ = GlobalUnlock(h);
    Ok(h)
}

pub(super) fn build_hdrop_bytes(path: &str) -> Vec<u8> {
    build_hdrop_list([path])
}

pub fn build_hdrop_list<'a>(paths: impl IntoIterator<Item = &'a str>) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&20u32.to_le_bytes()); // pFiles = sizeof(DROPFILES)
    out.extend_from_slice(&0i32.to_le_bytes()); // pt.x
    out.extend_from_slice(&0i32.to_le_bytes()); // pt.y
    out.extend_from_slice(&0i32.to_le_bytes()); // fNC = FALSE
    out.extend_from_slice(&1i32.to_le_bytes()); // fWide = TRUE
    for path in paths {
        for u in path.encode_utf16().chain([0]) {
            out.extend_from_slice(&u.to_le_bytes());
        }
    }
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// Decode an existing CF_HDROP payload without opening the system clipboard.
pub fn decode_hdrop_bytes(bytes: &[u8]) -> Result<Vec<String>, String> {
    if bytes.len() < 20 || bytes.len() > MAX_CLIPBOARD_FORMAT_BYTES {
        return Err("文件列表大小无效".into());
    }
    let offset = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
    let wide = u32::from_le_bytes(bytes[16..20].try_into().unwrap()) != 0;
    if offset < 20 || offset >= bytes.len() {
        return Err("文件列表头无效".into());
    }
    let body = &bytes[offset..];
    if wide {
        if !offset.is_multiple_of(2) {
            return Err("Unicode 文件列表未对齐".into());
        }
        let mut paths = Vec::new();
        let mut current = Vec::new();
        for pair in body.as_chunks::<2>().0 {
            let u = u16::from_le_bytes(*pair);
            if u != 0 {
                current.push(u);
            } else if current.is_empty() {
                if paths.is_empty() {
                    return Err("文件列表为空".into());
                }
                return Ok(paths);
            } else {
                paths.push(String::from_utf16(&current).map_err(|_| "文件路径编码无效")?);
                current.clear();
            }
        }
        return Err("文件列表未正确终止".into());
    }
    // Let Windows decode the legacy ANSI paths in the current code page.
    let end = body
        .windows(2)
        .position(|w| w == [0, 0])
        .filter(|&end| end > 0)
        .ok_or("ANSI 文件列表未正确终止")?;
    unsafe {
        let h = alloc_bytes_global(&bytes[..offset + end + 2]).map_err(|e| e.to_string())?;
        let drop = HDROP(h.0);
        let result = query_hdrop_paths(drop);
        let _ = GlobalFree(Some(h));
        result
    }
}

unsafe fn query_hdrop_paths(drop: HDROP) -> Result<Vec<String>, String> {
    let count = DragQueryFileW(drop, u32::MAX, None);
    if count == 0 || count > 1_000_000 {
        return Err("文件列表数量无效".into());
    }
    let mut paths = Vec::with_capacity((count as usize).min(1024));
    for i in 0..count {
        let len = DragQueryFileW(drop, i, None);
        if len == 0 || len > 32767 {
            return Err("文件路径长度无效".into());
        }
        let mut buf = vec![0u16; len as usize + 1];
        let got = DragQueryFileW(drop, i, Some(&mut buf));
        if got != len {
            return Err("文件路径读取不全".into());
        }
        paths.push(String::from_utf16(&buf[..got as usize]).map_err(|_| "文件路径编码无效")?);
    }
    Ok(paths)
}

unsafe fn read_clipboard_bytes(cf: u32, max_bytes: usize) -> Option<Vec<u8>> {
    if cf == 0 || IsClipboardFormatAvailable(cf).is_err() {
        return None;
    }
    let h = GetClipboardData(cf).ok()?;
    let mem = HGLOBAL(h.0);
    let size = GlobalSize(mem);
    if size == 0 || size > max_bytes {
        return None;
    }
    let ptr = GlobalLock(mem) as *const u8;
    if ptr.is_null() {
        return None;
    }
    let slice = std::slice::from_raw_parts(ptr, size).to_vec();
    let _ = GlobalUnlock(mem);
    Some(slice)
}

unsafe fn read_clipboard_unicode_text() -> Option<String> {
    if IsClipboardFormatAvailable(CF_UNICODETEXT_ID).is_err() {
        return None;
    }
    let h = GetClipboardData(CF_UNICODETEXT_ID).ok()?;
    let mem = HGLOBAL(h.0);
    let ptr = GlobalLock(mem) as *const u16;
    if ptr.is_null() {
        return None;
    }
    let max_units = (GlobalSize(mem) / 2).min(1_000_000);
    let mut len = 0usize;
    while len < max_units && *ptr.add(len) != 0 {
        len += 1;
    }
    let text = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
    let _ = GlobalUnlock(mem);
    Some(text)
}

pub fn validate_clip_formats(clip: &ClipFormats) -> Result<(), String> {
    if clip.html.len() > MAX_CLIPBOARD_FORMAT_BYTES || clip.rtf.len() > MAX_CLIPBOARD_FORMAT_BYTES {
        return Err("富文本格式超出 20 MB 上限".into());
    }
    let mut units = 11usize;
    for file in &clip.files {
        if file.contains('\0') || !Path::new(file).is_absolute() {
            return Err("文件列表包含无效路径".into());
        }
        let len = file.encode_utf16().count();
        if len > 32767 {
            return Err("文件路径长度超出上限".into());
        }
        units = units.saturating_add(len + 1);
    }
    if units > MAX_CLIPBOARD_FORMAT_BYTES / 2 || clip.files.len() > 1_000_000 {
        return Err("文件列表大小超出上限".into());
    }
    Ok(())
}

unsafe fn read_clip_formats(reg: &RegisteredFormats) -> Option<Arc<ClipFormats>> {
    // The allocation can be rounded up beyond the C-format terminator. Strip trailing padding,
    // retaining embedded NUL bytes in binary RTF data and leaving CF_HTML byte offsets intact.
    let read_rich = |cf| {
        let mut bytes = read_clipboard_bytes(cf, MAX_CLIPBOARD_FORMAT_BYTES).unwrap_or_default();
        while bytes.last() == Some(&0) {
            bytes.pop();
        }
        bytes
    };
    let files = read_clipboard_bytes(CF_HDROP_ID, MAX_CLIPBOARD_FORMAT_BYTES)
        .and_then(|bytes| decode_hdrop_bytes(&bytes).ok())
        .unwrap_or_default();
    let mut formats = ClipFormats {
        html: read_rich(reg.html),
        rtf: read_rich(reg.rtf),
        files,
    };
    if validate_clip_formats(&formats).is_err() {
        // Unreadable file paths should not erase separately captured HTML/RTF.
        formats.files.clear();
    }
    if formats.is_empty() {
        return None;
    }
    Some(Arc::new(formats))
}

pub(super) unsafe fn open_clipboard_sensitive_reason() -> Option<&'static str> {
    let (fmt_exclude, fmt_ignore, fmt_history) = desktop::sensitive_clipboard_formats();
    if (fmt_exclude != 0 && IsClipboardFormatAvailable(fmt_exclude).is_ok())
        || (fmt_ignore != 0 && IsClipboardFormatAvailable(fmt_ignore).is_ok())
    {
        return Some("sensitive_format");
    }
    if fmt_history != 0 && IsClipboardFormatAvailable(fmt_history).is_ok() {
        if let Ok(h) = GetClipboardData(fmt_history) {
            let mem = HGLOBAL(h.0);
            let ptr = GlobalLock(mem) as *const u32;
            let allow = if !ptr.is_null() && GlobalSize(mem) >= 4 {
                *ptr != 0
            } else {
                true
            };
            let _ = GlobalUnlock(mem);
            if !allow {
                return Some("history_disallowed");
            }
        }
    }
    None
}

unsafe fn read_open_clipboard_payload(
    owner_proc: Option<&str>,
    fg_proc: Option<&str>,
    source_title: String,
    check_sensitive: bool,
) -> RichClipboardRead {
    if check_sensitive {
        if let Some(reason) = open_clipboard_sensitive_reason() {
            return RichClipboardRead::SkipSensitive(reason);
        }
    }

    let f = formats();
    let seq = GetClipboardSequenceNumber();
    let opt_text = read_clipboard_unicode_text();
    let clip_formats = read_clip_formats(f);
    let files = clip_formats
        .as_ref()
        .map(|f| f.files.as_slice())
        .unwrap_or(&[]);
    let single_image = files.len() == 1 && {
        let path = Path::new(&files[0]);
        is_supported_image_extension(path) && path.is_file()
    };
    if !files.is_empty() && !single_image {
        return RichClipboardRead::Text {
            text: opt_text
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| files.join("\n")),
            source_title,
            seq,
            formats: clip_formats,
        };
    }

    let has_png = (f.png != 0 && IsClipboardFormatAvailable(f.png).is_ok())
        || (f.mime_png != 0 && IsClipboardFormatAvailable(f.mime_png).is_ok());
    let has_dibv5 = IsClipboardFormatAvailable(CF_DIBV5_ID).is_ok();
    let has_dib = IsClipboardFormatAvailable(CF_DIB_ID).is_ok();
    let has_mem_image = has_png || has_dibv5 || has_dib;

    if has_mem_image {
        let has_spreadsheet_or_rtf = [f.xml_spreadsheet, f.biff12, f.biff8, f.rtf, f.csv]
            .into_iter()
            .any(|cf| cf != 0 && IsClipboardFormatAvailable(cf).is_ok());
        let has_html = f.html != 0 && IsClipboardFormatAvailable(f.html).is_ok();

        if !single_image
            && should_prefer_text_over_image(
                opt_text.as_deref(),
                owner_proc,
                fg_proc,
                has_spreadsheet_or_rtf,
                has_html,
            )
        {
            if let Some(text) = opt_text {
                return RichClipboardRead::Text {
                    text,
                    source_title,
                    seq,
                    formats: clip_formats,
                };
            }
        }

        let hdrop_source_path = if single_image {
            files[0].clone()
        } else {
            String::new()
        };

        // 1. Registered "PNG" or "image/png" (exact lossless bytes)
        for cf in [f.png, f.mime_png] {
            if let Some(raw_png) = read_clipboard_bytes(cf, MAX_CLIPBOARD_IMAGE_BYTES) {
                // Trim any trailing NUL padding after IEND if GlobalSize over-allocated
                let trimmed_png = trim_png_to_iend(&raw_png);
                if let Ok((width, height)) = validate_png_header(trimmed_png) {
                    let png = trimmed_png.to_vec();
                    let sha256 = sha256_hex(&png);
                    return RichClipboardRead::Image {
                        png,
                        sha256,
                        width,
                        height,
                        format: "PNG".into(),
                        source_path: hdrop_source_path,
                        source_title,
                        seq,
                        formats: clip_formats,
                    };
                }
            }
        }

        // 2. CF_DIBV5 (17) or CF_DIB (8)
        for (cf, fmt_label) in [(CF_DIBV5_ID, "DIBV5"), (CF_DIB_ID, "DIB")] {
            if let Some(dib) = read_clipboard_bytes(cf, MAX_RAW_DIB_BYTES) {
                if let Ok((png, width, height)) = dib_to_png_bytes(&dib) {
                    let sha256 = sha256_hex(&png);
                    return RichClipboardRead::Image {
                        png,
                        sha256,
                        width,
                        height,
                        format: fmt_label.into(),
                        source_path: hdrop_source_path,
                        source_title,
                        seq,
                        formats: clip_formats,
                    };
                }
            }
        }
    }

    // 3. CF_HDROP (15) image file copy
    if single_image {
        if let Ok((png, width, height)) = decode_image_file_to_png(Path::new(&files[0])) {
            let sha256 = sha256_hex(&png);
            return RichClipboardRead::Image {
                png,
                sha256,
                width,
                height,
                format: "FILE".into(),
                source_path: files[0].clone(),
                source_title,
                seq,
                formats: clip_formats,
            };
        }
    }

    // 4. Plain text, rich-only data, or a file whose image could not be decoded.
    let text = opt_text
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| files.join("\n"));
    if !text.is_empty() || clip_formats.is_some() {
        return RichClipboardRead::Text {
            text,
            source_title,
            seq,
            formats: clip_formats,
        };
    }

    RichClipboardRead::Empty
}

fn trim_png_to_iend(bytes: &[u8]) -> &[u8] {
    const IEND_CHUNK: &[u8; 12] = b"\x00\x00\x00\x00IEND\xae\x42\x60\x82";
    if bytes.len() >= 33 {
        // Walk from the end up to 64 bytes for GlobalAlloc rounding padding
        let search_start = bytes.len().saturating_sub(76);
        if let Some(rel) = bytes[search_start..]
            .windows(12)
            .rposition(|w| w == IEND_CHUNK)
        {
            return &bytes[..search_start + rel + 12];
        }
    }
    bytes
}

pub fn read_clipboard_rich_for_monitor(excluded: impl Fn(&str) -> bool) -> RichClipboardRead {
    if SELF_CLIPBOARD_WRITING.load(Acquire) > 0 {
        // Retry after the operation finishes. If the user copied something during a temporary
        // slot transaction, its new sequence must remain eligible for normal monitoring.
        return RichClipboardRead::Busy("票夹正在进行暂存剪贴板操作".into());
    }
    unsafe {
        let seq = GetClipboardSequenceNumber();
        if seq != 0 && seq == SELF_CLIPBOARD_SEQ.load(Acquire) {
            return RichClipboardRead::SelfOwned;
        }
        let f = formats();
        let any_supported = [
            f.png,
            f.mime_png,
            CF_DIBV5_ID,
            CF_DIB_ID,
            CF_UNICODETEXT_ID,
            CF_HDROP_ID,
            f.html,
            f.rtf,
        ]
        .into_iter()
        .any(|cf| cf != 0 && IsClipboardFormatAvailable(cf).is_ok());
        if !any_supported {
            return RichClipboardRead::Empty;
        }

        let owner_hwnd = GetClipboardOwner().ok().map(desktop::value).unwrap_or(0);
        let fg_hwnd = desktop::foreground();
        let owner_pid = if owner_hwnd != 0 {
            desktop::pid(owner_hwnd)
        } else {
            0
        };
        let fg_pid = if fg_hwnd != 0 {
            desktop::pid(fg_hwnd)
        } else {
            0
        };
        if owner_pid == std::process::id() {
            return RichClipboardRead::SelfOwned;
        }
        let owner_proc = if owner_pid != 0 {
            desktop::process(owner_pid).map(|p| p.0)
        } else {
            None
        };
        let fg_proc = if fg_pid != 0 && fg_pid != std::process::id() {
            desktop::process(fg_pid).map(|p| p.0)
        } else {
            None
        };
        if owner_proc.as_deref().is_some_and(&excluded) || fg_proc.as_deref().is_some_and(&excluded)
        {
            return RichClipboardRead::SkipSensitive("excluded_process");
        }
        if let Err(e) = OpenClipboard(Some(desktop::clipboard_hwnd())) {
            return RichClipboardRead::Busy(e.to_string());
        }
        if SELF_CLIPBOARD_WRITING.load(Acquire) > 0 {
            let _ = CloseClipboard();
            return RichClipboardRead::Busy("票夹正在进行暂存剪贴板操作".into());
        }
        if seq != 0 && GetClipboardSequenceNumber() != seq {
            let _ = CloseClipboard();
            return RichClipboardRead::Busy("剪贴板内容刚刚发生变化，请重试".into());
        }
        let src_app = owner_proc
            .clone()
            .or_else(|| fg_proc.clone())
            .unwrap_or_default();
        let src_title = if fg_hwnd != 0 && fg_pid != std::process::id() {
            desktop::title(fg_hwnd)
        } else {
            String::new()
        };
        let source_title = match (src_app.is_empty(), src_title.trim().is_empty()) {
            (false, false) => format!("{src_app} · {}", src_title.trim()),
            (false, true) => src_app,
            (true, false) => src_title.trim().to_owned(),
            (true, true) => String::new(),
        };
        let res = read_open_clipboard_payload(
            owner_proc.as_deref(),
            fg_proc.as_deref(),
            source_title,
            true,
        );
        let _ = CloseClipboard();
        res
    }
}

pub fn read_clipboard_rich_manual() -> RichClipboardRead {
    read_clipboard_rich_manual_with_excluded(|_| false)
}

pub fn read_clipboard_rich_manual_with_excluded(
    excluded: impl Fn(&str) -> bool,
) -> RichClipboardRead {
    unsafe {
        if let Err(e) = OpenClipboard(Some(desktop::clipboard_hwnd())) {
            return RichClipboardRead::Busy(e.to_string());
        }
        let owner = GetClipboardOwner().ok().map(desktop::value).unwrap_or(0);
        let fg = desktop::foreground();
        let owner_proc = (owner != 0)
            .then(|| desktop::pid(owner))
            .and_then(desktop::process)
            .map(|p| p.0);
        let fg_proc = (fg != 0)
            .then(|| desktop::pid(fg))
            .and_then(desktop::process)
            .map(|p| p.0);
        let res = if owner_proc.as_deref().is_some_and(&excluded)
            || fg_proc.as_deref().is_some_and(&excluded)
        {
            RichClipboardRead::SkipSensitive("excluded_process")
        } else {
            read_open_clipboard_payload(
                owner_proc.as_deref(),
                fg_proc.as_deref(),
                String::new(),
                true,
            )
        };
        let _ = CloseClipboard();
        res
    }
}

// Accept a selection copy only while its exact sequence and originating PID are current.
pub(super) fn read_selection_clipboard(
    expected_seq: u32,
    pid: u32,
    focus_pid: u32,
    excluded: &impl Fn(&str) -> bool,
) -> Result<(RichClipboardRead, u32), String> {
    desktop::open_clipboard_retry()?;
    unsafe {
        let result = (|| {
            let owner = GetClipboardOwner()
                .map(desktop::value)
                .map_err(|e| e.to_string())?;
            let owner_pid = desktop::pid(owner);
            if GetClipboardSequenceNumber() != expected_seq
                || owner_pid == 0
                || (owner_pid != pid && owner_pid != focus_pid)
            {
                return Err("剪贴板已经被其他复制操作修改".into());
            }
            let owner_proc = desktop::process(owner_pid).map(|p| p.0);
            let read = if owner_proc.as_deref().is_some_and(excluded) {
                RichClipboardRead::SkipSensitive("excluded_process")
            } else {
                read_open_clipboard_payload(owner_proc.as_deref(), None, String::new(), true)
            };
            Ok((read, GetClipboardSequenceNumber()))
        })();
        let _ = CloseClipboard();
        result
    }
}

use std::sync::Mutex;

static MANAGED_TEMP_IMAGES: OnceLock<Mutex<Vec<std::path::PathBuf>>> = OnceLock::new();
static TEMP_IMAGE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn managed_temp_list() -> &'static Mutex<Vec<std::path::PathBuf>> {
    MANAGED_TEMP_IMAGES.get_or_init(|| Mutex::new(Vec::new()))
}

fn managed_temp_dir() -> std::path::PathBuf {
    std::env::temp_dir().join("GlobalUndo-Drag")
}

fn is_managed_temp_path(path: &Path) -> bool {
    let dir = managed_temp_dir();
    path.parent().is_some_and(|p| p == dir)
        && path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("clip-") && n.ends_with(".png"))
}

fn register_managed_temp(path: std::path::PathBuf) {
    if let Ok(mut list) = managed_temp_list().lock() {
        if !list.contains(&path) {
            list.push(path);
        }
    }
}

/// Remove all managed temporary PNG files created by this process.
/// Files currently locked by a target receiver remain queued and are retried on the next cleanup.
pub fn cleanup_managed_temp_images() -> usize {
    let Ok(mut list) = managed_temp_list().lock() else {
        return 0;
    };
    let mut removed = 0usize;
    let mut still_held = Vec::new();
    for path in list.drain(..) {
        if !is_managed_temp_path(&path) {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => removed += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => still_held.push(path),
        }
    }
    *list = still_held;
    removed
}

/// Remove one specific managed temporary file (e.g. immediately when drag is cancelled).
/// If currently held open, keep it registered for deferred retry cleanup.
pub fn cleanup_single_managed_temp(path: &Path) {
    if !is_managed_temp_path(path) {
        return;
    }
    if std::fs::remove_file(path).is_ok() {
        if let Ok(mut list) = managed_temp_list().lock() {
            list.retain(|p| p != path);
        }
    } else {
        register_managed_temp(path.to_path_buf());
    }
}

/// Sweep orphaned `clip-*.png` left behind by previously crashed/exited instances at startup.
pub fn cleanup_stale_temp_images_on_startup() {
    let dir = managed_temp_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    let self_pid = std::process::id();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("clip-") || !name.ends_with(".png") {
            continue;
        }
        // New format: clip-p<pid>-<short>-<seq>.png; legacy format: clip-<short>.png.
        let belongs_to_live_other = name
            .strip_prefix("clip-p")
            .and_then(|rest| rest.split('-').next())
            .and_then(|pid_str| pid_str.parse::<u32>().ok())
            .is_some_and(|pid| pid != self_pid && desktop::process_started_at(pid).is_some());
        if !belongs_to_live_other {
            let _ = std::fs::remove_file(&path);
        }
    }
}

pub fn materialize_temp_png_for_drop(png_bytes: &[u8]) -> Result<std::path::PathBuf, String> {
    if png_bytes.is_empty() || png_bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        return Err("图片数据大小无效".into());
    }
    let dir = managed_temp_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let digest = sha256_hex(png_bytes);
    let short = &digest[..digest.len().min(12)];
    let pid = std::process::id();
    let seq = TEMP_IMAGE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let target = dir.join(format!("clip-p{pid}-{short}-{seq}.png"));
    std::fs::write(&target, png_bytes).map_err(|e| e.to_string())?;
    register_managed_temp(target.clone());
    Ok(target)
}

fn source_file_matches_snapshot(path: &Path, png_bytes: &[u8]) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_CLIPBOARD_IMAGE_BYTES as u64 {
        return false;
    }
    let Ok(disk_bytes) = std::fs::read(path) else {
        return false;
    };
    if disk_bytes == png_bytes {
        return true;
    }
    // Non-PNG originals (BMP/JPEG/etc.) were canonicalized to PNG when captured; verify decoded canonical PNG matches.
    let expected_sha = sha256_hex(png_bytes);
    decode_image_file_to_png(path)
        .map(|(canonical, _, _)| sha256_hex(&canonical) == expected_sha)
        .unwrap_or(false)
}

/// Resolve the file path exposed via `CF_HDROP` for clipboard or drag-and-drop.
/// Uses `source_path` ONLY when the file on disk still matches the saved snapshot;
/// otherwise materializes a managed temporary PNG from the saved snapshot so receivers
/// never get a silently overwritten file. Returns `(path, is_managed_temp)`.
pub fn resolve_image_file_for_transfer(
    png_bytes: &[u8],
    source_path: Option<&str>,
) -> Result<(std::path::PathBuf, bool), String> {
    if let Some(p) = source_path.filter(|s| !s.is_empty()) {
        let candidate = Path::new(p);
        if !is_managed_temp_path(candidate) && source_file_matches_snapshot(candidate, png_bytes) {
            return Ok((candidate.to_path_buf(), false));
        }
    }
    let tmp = materialize_temp_png_for_drop(png_bytes)?;
    Ok((tmp, true))
}

pub fn copy_image(png_bytes: &[u8], source_path: Option<&str>) -> Result<(), String> {
    copy_image_formats(png_bytes, source_path, &ClipFormats::default(), false).map(|_| ())
}

pub fn copy_image_for_file_target(
    png_bytes: &[u8],
    source_path: Option<&str>,
) -> Result<(), String> {
    copy_image_formats(png_bytes, source_path, &ClipFormats::default(), true).map(|_| ())
}

fn checked_hdrop_list(clip: &ClipFormats) -> Result<Vec<u8>, String> {
    for file in &clip.files {
        let meta = std::fs::metadata(file)
            .map_err(|_| format!("文件或文件夹已经不存在或无法访问：{file}"))?;
        if !meta.is_file() && !meta.is_dir() {
            return Err(format!("无法回贴此文件路径：{file}"));
        }
    }
    Ok(build_hdrop_list(clip.files.iter().map(String::as_str)))
}

// Construct the actual clipboard records from in-memory data. It is also used by the tests
// to verify format payloads without reading or writing the user's clipboard.
fn rich_payloads(
    clip: &ClipFormats,
    html_id: u32,
    rtf_id: u32,
) -> Result<Vec<(u32, Vec<u8>)>, String> {
    let mut payloads = Vec::new();
    for (id, rich) in [(html_id, &clip.html), (rtf_id, &clip.rtf)] {
        if rich.is_empty() {
            continue;
        }
        if id == 0 {
            return Err("无法注册富文本剪贴板格式".into());
        }
        let mut bytes = rich.clone();
        if bytes.last() != Some(&0) {
            bytes.push(0);
        }
        payloads.push((id, bytes));
    }
    Ok(payloads)
}

fn append_drop_payloads(
    payloads: &mut Vec<(u32, Vec<u8>)>,
    data: Vec<u8>,
    effect_id: u32,
) -> Result<(), String> {
    if effect_id == 0 {
        return Err("无法注册文件复制格式".into());
    }
    payloads.push((CF_HDROP_ID, data));
    // Replaying a clipboard entry is always a copy, including entries originally cut in Explorer.
    payloads.push((effect_id, 1u32.to_le_bytes().to_vec()));
    Ok(())
}

fn publish_clipboard_payloads(
    payloads: &[(u32, Vec<u8>)],
    expected_seq: Option<u32>,
) -> Result<u32, String> {
    if payloads.is_empty() {
        return Err("剪贴板没有可回贴的内容".into());
    }
    let _write = ClipboardWriteGuard::acquire();
    unsafe {
        // Prepare all memory before replacing the existing clipboard.
        let mut allocated = Vec::with_capacity(payloads.len());
        for (id, bytes) in payloads {
            match alloc_bytes_global(bytes) {
                Ok(mem) => allocated.push((*id, mem)),
                Err(e) => {
                    for (_, mem) in allocated {
                        let _ = GlobalFree(Some(mem));
                    }
                    return Err(e.to_string());
                }
            }
        }
        let open = desktop::open_clipboard_retry();
        if let Err(e) = open {
            for (_, mem) in allocated {
                let _ = GlobalFree(Some(mem));
            }
            return Err(e);
        }
        if expected_seq.is_some_and(|seq| GetClipboardSequenceNumber() != seq) {
            let _ = CloseClipboard();
            for (_, mem) in allocated {
                let _ = GlobalFree(Some(mem));
            }
            return Err("剪贴板已有新的复制内容，本次缓冲区回贴取消".into());
        }
        let mut result = EmptyClipboard().map_err(|e| e.to_string());
        let emptied = result.is_ok();
        for (id, mem) in allocated {
            if result.is_ok() {
                match SetClipboardData(id, Some(HANDLE(mem.0))) {
                    Ok(_) => continue, // The system now owns the memory.
                    Err(e) => result = Err(e.to_string()),
                }
            }
            let _ = GlobalFree(Some(mem));
        }
        if emptied && result.is_err() {
            // Do not expose a partially populated snapshot as a successful replay.
            let _ = EmptyClipboard();
        }
        let written = desktop::close_published_clipboard();
        result.and(written)
    }
}

pub fn copy_clip_formats(text: &str, clip: &ClipFormats) -> Result<u32, String> {
    copy_clip_formats_checked(text, clip, None)
}

pub fn copy_clip_formats_if_seq(
    text: &str,
    clip: &ClipFormats,
    expected: u32,
) -> Result<u32, String> {
    copy_clip_formats_checked(text, clip, Some(expected))
}

fn copy_clip_formats_checked(
    text: &str,
    clip: &ClipFormats,
    expected: Option<u32>,
) -> Result<u32, String> {
    validate_clip_formats(clip)?;
    let f = formats();
    let mut payloads = rich_payloads(clip, f.html, f.rtf)?;
    if !text.is_empty() {
        let bytes = text
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        payloads.push((CF_UNICODETEXT_ID, bytes));
    }
    if !clip.files.is_empty() {
        append_drop_payloads(&mut payloads, checked_hdrop_list(clip)?, f.drop_effect)?;
    }
    publish_clipboard_payloads(&payloads, expected)
}

pub fn copy_image_formats(
    png_bytes: &[u8],
    source_path: Option<&str>,
    clip: &ClipFormats,
    materialize_for_file_target: bool,
) -> Result<u32, String> {
    copy_image_formats_checked(
        png_bytes,
        source_path,
        clip,
        materialize_for_file_target,
        None,
    )
}

pub fn copy_image_formats_if_seq(
    png_bytes: &[u8],
    source_path: Option<&str>,
    clip: &ClipFormats,
    materialize_for_file_target: bool,
    expected: u32,
) -> Result<u32, String> {
    copy_image_formats_checked(
        png_bytes,
        source_path,
        clip,
        materialize_for_file_target,
        Some(expected),
    )
}

fn copy_image_formats_checked(
    png_bytes: &[u8],
    source_path: Option<&str>,
    clip: &ClipFormats,
    materialize_for_file_target: bool,
    expected: Option<u32>,
) -> Result<u32, String> {
    validate_clip_formats(clip)?;
    if png_bytes.is_empty() || png_bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        return Err("图片数据大小无效".into());
    }
    let (dib_bytes, dibv5_bytes) = png_to_dib_and_dibv5_bytes(png_bytes)?;
    let f = formats();
    let mut payloads = rich_payloads(clip, f.html, f.rtf)?;
    if f.png == 0 {
        return Err("无法注册 PNG 剪贴板格式".into());
    }
    let src = clip
        .files
        .first()
        .map(String::as_str)
        .or(source_path)
        .filter(|p| !p.is_empty());
    let (hdrop_bytes, created_temp) = if clip.files.len() > 1
        || clip
            .files
            .first()
            .is_some_and(|p| !is_supported_image_extension(Path::new(p)))
    {
        (Some(checked_hdrop_list(clip)?), None)
    } else if let Some(src) = src {
        let (path, is_temp) = resolve_image_file_for_transfer(png_bytes, Some(src))?;
        let bytes = build_hdrop_bytes(&path.to_string_lossy());
        (Some(bytes), is_temp.then_some(path))
    } else if materialize_for_file_target {
        let tmp = materialize_temp_png_for_drop(png_bytes)?;
        let bytes = build_hdrop_bytes(&tmp.to_string_lossy());
        (Some(bytes), Some(tmp))
    } else {
        (None, None)
    };
    payloads.push((f.png, png_bytes.to_vec()));
    if f.mime_png != 0 {
        payloads.push((f.mime_png, png_bytes.to_vec()));
    }
    payloads.push((CF_DIBV5_ID, dibv5_bytes));
    payloads.push((CF_DIB_ID, dib_bytes));
    let result = (|| {
        if let Some(data) = hdrop_bytes {
            append_drop_payloads(&mut payloads, data, f.drop_effect)?;
        }
        publish_clipboard_payloads(&payloads, expected)
    })();
    if result.is_err() {
        if let Some(tmp) = created_temp {
            cleanup_single_managed_temp(&tmp);
        }
    }
    result
}

#[cfg(test)]
pub(super) mod isolated_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isolated_multi_file_clip_formats_payload_and_preflight() {
        let root = std::env::temp_dir().join(format!("globalundo-clip-list-{}", crate::core::id()));
        std::fs::create_dir(&root).unwrap();
        let dir = root.join("文件夹😀");
        let file = root.join("笔记.txt");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(&file, "test").unwrap();
        let clip = ClipFormats {
            html: b"Version:1.0\r\n<p>test</p>".to_vec(),
            rtf: b"{\\rtf1 a\\bin3 a\0b}".to_vec(),
            files: vec![
                file.to_string_lossy().into_owned(),
                dir.to_string_lossy().into_owned(),
            ],
        };
        validate_clip_formats(&clip).unwrap();
        let drop = checked_hdrop_list(&clip).unwrap();
        assert_eq!(decode_hdrop_bytes(&drop).unwrap(), clip.files);
        unsafe {
            let mem = alloc_bytes_global(&drop).unwrap();
            assert_eq!(query_hdrop_paths(HDROP(mem.0)).unwrap(), clip.files);
            let _ = GlobalFree(Some(mem));
        }
        let mut payloads = rich_payloads(&clip, 42, 43).unwrap();
        append_drop_payloads(&mut payloads, drop.clone(), 44).unwrap();
        assert_eq!(&payloads[0].1[..clip.html.len()], &clip.html);
        assert_eq!(payloads[0].1.last(), Some(&0));
        assert_eq!(&payloads[1].1[..clip.rtf.len()], &clip.rtf);
        assert_eq!(payloads[2], (CF_HDROP_ID, drop.clone()));
        assert_eq!(payloads[3], (44, 1u32.to_le_bytes().to_vec()));
        assert!(decode_hdrop_bytes(&drop[..drop.len() - 2]).is_err());
        std::fs::remove_file(&file).unwrap();
        assert!(checked_hdrop_list(&clip).is_err());
        std::fs::remove_dir(&dir).unwrap();
        std::fs::remove_dir(&root).unwrap();

        let mut ansi = vec![0; 20];
        ansi[..4].copy_from_slice(&20u32.to_le_bytes());
        ansi.extend_from_slice(b"C:\\test.txt\0D:\\folder\0\0");
        assert_eq!(
            decode_hdrop_bytes(&ansi).unwrap(),
            [r"C:\test.txt", r"D:\folder"]
        );
        assert!(validate_clip_formats(&ClipFormats {
            files: vec!["relative.txt".into()],
            ..Default::default()
        })
        .is_err());
    }

    #[test]
    fn sha256_matches_fips_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn anti_spam_rule_prefers_text_for_spreadsheets_and_rich_text_only_when_non_empty() {
        // Excel copying cells: has text + DIB -> prefer Text
        assert!(should_prefer_text_over_image(
            Some("123\t456\r\n"),
            Some("EXCEL"),
            None,
            true,
            false,
        ));
        // LibreOffice soffice.bin copying cells -> prefer Text
        assert!(should_prefer_text_over_image(
            Some("cell"),
            Some("soffice.bin"),
            None,
            false,
            false,
        ));
        // Excel copying a floating chart/picture with NO text -> capture Image!
        assert!(!should_prefer_text_over_image(
            None,
            Some("excel.exe"),
            None,
            false,
            false,
        ));
        assert!(!should_prefer_text_over_image(
            Some("   \r\n "),
            Some("excel.exe"),
            None,
            true,
            true,
        ));
        // Rich Text Format with text -> prefer Text
        assert!(should_prefer_text_over_image(
            Some("Hello world"),
            Some("wordpad"),
            None,
            true,
            false,
        ));
        // Browser "Copy image" puts HTML Format + single image URL + PNG -> capture Image!
        assert!(!should_prefer_text_over_image(
            Some("https://example.com/cat.png"),
            Some("msedge"),
            None,
            false,
            true,
        ));
        // Browser copying rich article paragraph with HTML Format + multi-word text -> prefer Text!
        assert!(should_prefer_text_over_image(
            Some("这是一段网页正文内容"),
            Some("msedge"),
            None,
            false,
            true,
        ));
    }

    #[test]
    fn png_and_dib_round_trip_and_thumbnail_downscale() {
        // 4x2 RGBA image with opaque and semi-transparent pixels
        let src_rgba: Vec<u8> = vec![
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 200, 100, 50, 128, 10, 20, 30, 255, 40,
            50, 60, 255, 70, 80, 90, 255, 0, 0, 0, 0,
        ];
        let png = encode_rgba_png(4, 2, &src_rgba).unwrap();
        assert_eq!(validate_png_header(&png).unwrap(), (4, 2));

        let (dw, dh, decoded) = decode_png_rgba(&png, 0).unwrap();
        assert_eq!((dw, dh), (4, 2));
        assert_eq!(decoded, src_rgba);

        // PNG -> CF_DIB -> PNG round-trip (transparent pixel composites cleanly onto white 255,255,255)
        let dib = png_to_dib_bytes(&png).unwrap();
        let (rt_png, rw, rh) = dib_to_png_bytes(&dib).unwrap();
        assert_eq!((rw, rh), (4, 2));
        let (_, _, rt_rgba) = decode_png_rgba(&rt_png, 0).unwrap();
        assert_eq!(
            &rt_rgba[0..12],
            &[255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255]
        );
        // Last pixel had alpha=0 -> composited to white in CF_DIB!
        assert_eq!(&rt_rgba[28..32], &[255, 255, 255, 255]);

        // Thumbnail downscaling 8x4 -> max_dim=4 -> 4x2
        let mut big = vec![0u8; 8 * 4 * 4];
        for px in big.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[60, 120, 180, 255]);
        }
        let big_png = encode_rgba_png(8, 4, &big).unwrap();
        let (tw, th, thumb) = decode_png_rgba(&big_png, 4).unwrap();
        assert_eq!((tw, th), (4, 2));
        assert_eq!(thumb.len(), 4 * 2 * 4);
        assert_eq!(&thumb[..4], &[60, 120, 180, 255]);
    }

    #[test]
    fn dib_24bpp_top_down_and_8bpp_palette_decode_cleanly() {
        // 2x1 24bpp top-down DIB (biHeight = -1, row stride = 8 bytes: 6 bytes BGR + 2 pad)
        let mut dib24 = Vec::new();
        dib24.extend_from_slice(&40u32.to_le_bytes());
        dib24.extend_from_slice(&2i32.to_le_bytes());
        dib24.extend_from_slice(&(-1i32).to_le_bytes());
        dib24.extend_from_slice(&1u16.to_le_bytes());
        dib24.extend_from_slice(&24u16.to_le_bytes());
        dib24.extend_from_slice(&0u32.to_le_bytes());
        dib24.extend_from_slice(&8u32.to_le_bytes());
        dib24.extend_from_slice(&[0u8; 16]);
        // Pixel 0: BGR(30,20,10) -> RGB(10,20,30); Pixel 1: BGR(90,80,70) -> RGB(70,80,90)
        dib24.extend_from_slice(&[30, 20, 10, 90, 80, 70, 0, 0]);
        let (w, h, rgba) = dib_to_rgba(&dib24).unwrap();
        assert_eq!((w, h), (2, 1));
        assert_eq!(rgba, vec![10, 20, 30, 255, 70, 80, 90, 255]);

        // 2x1 8bpp paletted DIB with 2 colors
        let mut dib8 = Vec::new();
        dib8.extend_from_slice(&40u32.to_le_bytes());
        dib8.extend_from_slice(&2i32.to_le_bytes());
        dib8.extend_from_slice(&1i32.to_le_bytes());
        dib8.extend_from_slice(&1u16.to_le_bytes());
        dib8.extend_from_slice(&8u16.to_le_bytes());
        dib8.extend_from_slice(&0u32.to_le_bytes());
        dib8.extend_from_slice(&4u32.to_le_bytes());
        dib8.extend_from_slice(&0i32.to_le_bytes());
        dib8.extend_from_slice(&0i32.to_le_bytes());
        dib8.extend_from_slice(&2u32.to_le_bytes()); // biClrUsed = 2
        dib8.extend_from_slice(&0u32.to_le_bytes());
        // Palette[0] = BGR(0, 128, 255), Palette[1] = BGR(200, 100, 50)
        dib8.extend_from_slice(&[0, 128, 255, 0, 200, 100, 50, 0]);
        dib8.extend_from_slice(&[1, 0, 0, 0]);
        let (w8, h8, rgba8) = dib_to_rgba(&dib8).unwrap();
        assert_eq!((w8, h8), (2, 1));
        assert_eq!(rgba8, vec![50, 100, 200, 255, 255, 128, 0, 255]);
    }

    #[test]
    fn hdrop_payload_parses_via_win32_drag_query_file() {
        let sample = r"C:\Temp\GlobalUndo-Drag\clip-abcdef123456.png";
        let payload = build_hdrop_bytes(sample);
        unsafe {
            let h = alloc_bytes_global(&payload).unwrap();
            let hdrop = HDROP(h.0);
            assert_eq!(DragQueryFileW(hdrop, u32::MAX, None), 1);
            let len = DragQueryFileW(hdrop, 0, None);
            let mut buf = vec![0u16; len as usize + 1];
            let got = DragQueryFileW(hdrop, 0, Some(&mut buf));
            let parsed = String::from_utf16_lossy(&buf[..got as usize]);
            let _ = GlobalFree(Some(h));
            assert_eq!(parsed, sample);
        }
    }

    #[test]
    fn wic_decodes_bmp_file_to_canonical_png() {
        let dir = std::env::temp_dir().join("GlobalUndo-WicTest");
        let _ = std::fs::create_dir_all(&dir);
        let bmp_path = dir.join("test-wic.bmp");
        // Build a minimal valid 2x1 32bpp BMP file (14-byte BITMAPFILEHEADER + 40-byte DIB + 8 bytes)
        let mut bmp = Vec::with_capacity(62);
        bmp.extend_from_slice(b"BM");
        bmp.extend_from_slice(&62u32.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&54u32.to_le_bytes());
        bmp.extend_from_slice(&40u32.to_le_bytes());
        bmp.extend_from_slice(&2i32.to_le_bytes());
        bmp.extend_from_slice(&1i32.to_le_bytes());
        bmp.extend_from_slice(&1u16.to_le_bytes());
        bmp.extend_from_slice(&32u16.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&8u32.to_le_bytes());
        bmp.extend_from_slice(&[0u8; 16]);
        bmp.extend_from_slice(&[30, 20, 10, 255, 90, 80, 70, 255]);
        std::fs::write(&bmp_path, &bmp).unwrap();

        let (png, w, h) = decode_image_file_to_png(&bmp_path).unwrap();
        let _ = std::fs::remove_file(&bmp_path);
        assert_eq!((w, h), (2, 1));
        let (_, _, rgba) = decode_png_rgba(&png, 0).unwrap();
        assert_eq!(&rgba[..3], &[10, 20, 30]);
        assert_eq!(&rgba[4..7], &[70, 80, 90]);
    }

    #[test]
    fn dibv5_bitfields_with_alpha_and_gdi_duplicate_masks_preserve_transparency() {
        // 124-byte BITMAPV5HEADER + 12-byte duplicate masks (Windows GDI CF_DIBV5 quirk) + 2x1 32bpp BGRA
        let mut dibv5 = vec![0u8; 124];
        dibv5[0..4].copy_from_slice(&124u32.to_le_bytes());
        dibv5[4..8].copy_from_slice(&2i32.to_le_bytes());
        dibv5[8..12].copy_from_slice(&1i32.to_le_bytes());
        dibv5[12..14].copy_from_slice(&1u16.to_le_bytes());
        dibv5[14..16].copy_from_slice(&32u16.to_le_bytes());
        dibv5[16..20].copy_from_slice(&3u32.to_le_bytes()); // BI_BITFIELDS
        dibv5[20..24].copy_from_slice(&8u32.to_le_bytes());
        dibv5[40..44].copy_from_slice(&0x00FF_0000u32.to_le_bytes()); // R
        dibv5[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes()); // G
        dibv5[48..52].copy_from_slice(&0x0000_00FFu32.to_le_bytes()); // B
        dibv5[52..56].copy_from_slice(&0xFF00_0000u32.to_le_bytes()); // A
                                                                      // Duplicate 3 DWORD masks appended after 124-byte header
        dibv5.extend_from_slice(&0x00FF_0000u32.to_le_bytes());
        dibv5.extend_from_slice(&0x0000_FF00u32.to_le_bytes());
        dibv5.extend_from_slice(&0x0000_00FFu32.to_le_bytes());
        // Pixel 0: BGRA(10, 20, 30, 128), Pixel 1: BGRA(0, 0, 0, 0)
        dibv5.extend_from_slice(&[10, 20, 30, 128, 0, 0, 0, 0]);

        let (png, w, h) = dib_to_png_bytes(&dibv5).unwrap();
        assert_eq!((w, h), (2, 1));
        let (_, _, rgba) = decode_png_rgba(&png, 0).unwrap();
        assert_eq!(rgba, vec![30, 20, 10, 128, 0, 0, 0, 0]);

        let (dib_out, dibv5_out) = png_to_dib_and_dibv5_bytes(&png).unwrap();
        let (_, _, rgba_v5) = dib_to_rgba(&dibv5_out).unwrap();
        assert_eq!(rgba_v5, vec![30, 20, 10, 128, 0, 0, 0, 0]);
        let (_, _, rgba_dib) = dib_to_rgba(&dib_out).unwrap();
        assert_eq!(&rgba_dib[4..8], &[255, 255, 255, 255]);
    }

    #[test]
    fn malformed_rle_dibs_are_rejected_without_oob_read() {
        // 1. BI_RLE8 with mismatched 24bpp must be rejected
        let mut bad_bpp = vec![0u8; 40 + 4];
        bad_bpp[0..4].copy_from_slice(&40u32.to_le_bytes());
        bad_bpp[4..8].copy_from_slice(&2i32.to_le_bytes());
        bad_bpp[8..12].copy_from_slice(&2i32.to_le_bytes());
        bad_bpp[12..14].copy_from_slice(&1u16.to_le_bytes());
        bad_bpp[14..16].copy_from_slice(&24u16.to_le_bytes());
        bad_bpp[16..20].copy_from_slice(&1u32.to_le_bytes()); // BI_RLE8
        assert!(dib_to_rgba(&bad_bpp).is_err());

        // 2. BI_RLE8 with biSizeImage larger than actual buffer must be rejected
        let mut truncated = vec![0u8; 40 + 4 + 4];
        truncated[0..4].copy_from_slice(&40u32.to_le_bytes());
        truncated[4..8].copy_from_slice(&4i32.to_le_bytes());
        truncated[8..12].copy_from_slice(&4i32.to_le_bytes());
        truncated[12..14].copy_from_slice(&1u16.to_le_bytes());
        truncated[14..16].copy_from_slice(&8u16.to_le_bytes());
        truncated[16..20].copy_from_slice(&1u32.to_le_bytes()); // BI_RLE8
        truncated[20..24].copy_from_slice(&1024u32.to_le_bytes()); // claims 1024 bytes
        truncated[32..36].copy_from_slice(&1u32.to_le_bytes()); // clrUsed = 1
        assert!(dib_to_rgba(&truncated).is_err());

        // 3. Valid 2x1 BI_RLE8 without trailing EOB sentinel decodes safely (sentinel padded)
        let mut no_eob = vec![0u8; 40 + 4 + 2];
        no_eob[0..4].copy_from_slice(&40u32.to_le_bytes());
        no_eob[4..8].copy_from_slice(&2i32.to_le_bytes());
        no_eob[8..12].copy_from_slice(&1i32.to_le_bytes());
        no_eob[12..14].copy_from_slice(&1u16.to_le_bytes());
        no_eob[14..16].copy_from_slice(&8u16.to_le_bytes());
        no_eob[16..20].copy_from_slice(&1u32.to_le_bytes()); // BI_RLE8
        no_eob[20..24].copy_from_slice(&2u32.to_le_bytes());
        no_eob[32..36].copy_from_slice(&1u32.to_le_bytes()); // 1 palette color: BGRA(30,20,10,0)
        no_eob[40..44].copy_from_slice(&[30, 20, 10, 0]);
        no_eob[44..46].copy_from_slice(&[2, 0]); // run of 2 index-0 pixels, missing 0x00 0x01 EOB
        let (w, h, rgba) = dib_to_rgba(&no_eob).unwrap();
        assert_eq!((w, h), (2, 1));
        assert_eq!(&rgba[..4], &[10, 20, 30, 255]);
    }
}
