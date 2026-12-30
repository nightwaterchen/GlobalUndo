use std::path::PathBuf;
use windows::{
    core::{implement, Ref, Result, BOOL, HRESULT},
    Win32::{
        Foundation::*,
        System::{Com::*, Ole::*, SystemServices::MODIFIERKEYS_FLAGS},
        UI::Shell::SHCreateStdEnumFmtEtc,
    },
};

fn format_etc(cf: u16) -> FORMATETC {
    FORMATETC {
        cfFormat: cf,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    }
}

#[implement(IDataObject)]
struct TextData {
    data: Vec<u16>,
}
pub(super) fn unicode_format() -> FORMATETC {
    format_etc(13)
}
impl IDataObject_Impl for TextData_Impl {
    fn QueryGetData(&self, f: *const FORMATETC) -> HRESULT {
        if f.is_null() {
            return E_POINTER;
        }
        let f = unsafe { &*f };
        if f.cfFormat == 13
            && f.dwAspect == DVASPECT_CONTENT.0
            && f.tymed & TYMED_HGLOBAL.0 as u32 != 0
        {
            S_OK
        } else {
            DV_E_FORMATETC
        }
    }
    fn GetData(&self, f: *const FORMATETC) -> Result<STGMEDIUM> {
        self.QueryGetData(f).ok()?;
        let h = unsafe { super::desktop::alloc_wide_global(&self.data)? };
        Ok(STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: h },
            ..Default::default()
        })
    }
    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetCanonicalFormatEtc(&self, f: *const FORMATETC, out: *mut FORMATETC) -> HRESULT {
        if !out.is_null() {
            unsafe {
                if !f.is_null() {
                    *out = *f;
                } else {
                    *out = FORMATETC::default();
                }
                (*out).ptd = std::ptr::null_mut();
            }
        }
        DATA_S_SAMEFORMATETC
    }
    fn SetData(&self, _: *const FORMATETC, _: *const STGMEDIUM, _: BOOL) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn EnumFormatEtc(&self, direction: u32) -> Result<IEnumFORMATETC> {
        if direction != DATADIR_GET.0 as u32 {
            Err(E_NOTIMPL.into())
        } else {
            unsafe { SHCreateStdEnumFmtEtc(&[unicode_format()]) }
        }
    }
    fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Ref<IAdviseSink>) -> Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn DUnadvise(&self, _: u32) -> Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

#[implement(IDataObject)]
struct ImageData {
    hdrop: Vec<u8>,
    png: Vec<u8>,
    dib: Vec<u8>,
    png_cf: u16,
}

impl ImageData {
    fn payload_for(&self, cf: u16) -> Option<&[u8]> {
        if cf == 15 {
            Some(&self.hdrop)
        } else if self.png_cf != 0 && cf == self.png_cf {
            Some(&self.png)
        } else if cf == 8 {
            Some(&self.dib)
        } else {
            None
        }
    }
}

impl IDataObject_Impl for ImageData_Impl {
    fn QueryGetData(&self, f: *const FORMATETC) -> HRESULT {
        if f.is_null() {
            return E_POINTER;
        }
        let f = unsafe { &*f };
        if f.dwAspect == DVASPECT_CONTENT.0
            && f.tymed & TYMED_HGLOBAL.0 as u32 != 0
            && self.this.payload_for(f.cfFormat).is_some()
        {
            S_OK
        } else {
            DV_E_FORMATETC
        }
    }
    fn GetData(&self, f: *const FORMATETC) -> Result<STGMEDIUM> {
        self.QueryGetData(f).ok()?;
        let cf = unsafe { (*f).cfFormat };
        let bytes = self
            .this
            .payload_for(cf)
            .ok_or_else(|| windows::core::Error::from(DV_E_FORMATETC))?;
        let h = unsafe { super::clipboard_image::alloc_bytes_global(bytes)? };
        Ok(STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: h },
            ..Default::default()
        })
    }
    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetCanonicalFormatEtc(&self, f: *const FORMATETC, out: *mut FORMATETC) -> HRESULT {
        if !out.is_null() {
            unsafe {
                if !f.is_null() {
                    *out = *f;
                } else {
                    *out = FORMATETC::default();
                }
                (*out).ptd = std::ptr::null_mut();
            }
        }
        DATA_S_SAMEFORMATETC
    }
    fn SetData(&self, _: *const FORMATETC, _: *const STGMEDIUM, _: BOOL) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn EnumFormatEtc(&self, direction: u32) -> Result<IEnumFORMATETC> {
        if direction != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        let mut fmts = Vec::with_capacity(3);
        fmts.push(format_etc(15));
        if self.this.png_cf != 0 {
            fmts.push(format_etc(self.this.png_cf));
        }
        fmts.push(format_etc(8));
        unsafe { SHCreateStdEnumFmtEtc(&fmts) }
    }
    fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Ref<IAdviseSink>) -> Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn DUnadvise(&self, _: u32) -> Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

#[implement(IDropSource)]
struct Source;
impl IDropSource_Impl for Source_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        if escape.as_bool() {
            DRAGDROP_S_CANCEL
        } else if keys.0 & 1 == 0 {
            DRAGDROP_S_DROP
        } else {
            S_OK
        }
    }
    fn GiveFeedback(&self, _: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

struct OleGuard;
impl Drop for OleGuard {
    fn drop(&mut self) {
        unsafe { OleUninitialize() };
    }
}

pub fn drag(text: &str) -> std::result::Result<bool, String> {
    unsafe {
        OleInitialize(None).map_err(|e| e.to_string())?;
        let _ole = OleGuard;
        let (data, source): (IDataObject, IDropSource) = (
            TextData {
                data: super::desktop::wide(text),
            }
            .into(),
            Source.into(),
        );
        let mut effect = DROPEFFECT_NONE;
        let result = DoDragDrop(&data, &source, DROPEFFECT_COPY, &mut effect);
        drop((data, source));
        result.ok().map_err(|e| e.to_string())?;
        Ok(effect == DROPEFFECT_COPY)
    }
}

fn prepare_image_drag_data(
    png_bytes: &[u8],
    _sha256: &str,
    source_path: Option<&str>,
) -> std::result::Result<(ImageData, PathBuf, bool), String> {
    if png_bytes.is_empty() || png_bytes.len() > super::clipboard_image::MAX_CLIPBOARD_IMAGE_BYTES {
        return Err("拖拽图片数据大小无效".into());
    }
    let dib = super::clipboard_image::png_to_dib_bytes(png_bytes)?;
    let (drop_path, is_temp) =
        super::clipboard_image::resolve_image_file_for_transfer(png_bytes, source_path)?;
    let hdrop = super::clipboard_image::build_hdrop_bytes(&drop_path.to_string_lossy());
    let png_cf = super::clipboard_image::png_clipboard_format() as u16;
    Ok((
        ImageData {
            hdrop,
            png: png_bytes.to_vec(),
            dib,
            png_cf,
        },
        drop_path,
        is_temp,
    ))
}

pub fn drag_image(
    png_bytes: &[u8],
    sha256: &str,
    source_path: Option<&str>,
) -> std::result::Result<bool, String> {
    let (img_data, drop_path, is_temp) = prepare_image_drag_data(png_bytes, sha256, source_path)?;
    unsafe {
        if let Err(e) = OleInitialize(None) {
            if is_temp {
                super::clipboard_image::cleanup_single_managed_temp(&drop_path);
            }
            return Err(e.to_string());
        }
        let _ole = OleGuard;
        let (data, source): (IDataObject, IDropSource) = (img_data.into(), Source.into());
        let mut effect = DROPEFFECT_NONE;
        let result = DoDragDrop(&data, &source, DROPEFFECT_COPY, &mut effect);
        drop((data, source));
        let ok = result.ok().map_err(|e| e.to_string());
        let copied = ok.is_ok() && effect == DROPEFFECT_COPY;
        if is_temp && !copied {
            super::clipboard_image::cleanup_single_managed_temp(&drop_path);
        }
        ok?;
        Ok(copied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_drag_data_object_exposes_hdrop_png_and_dib() {
        let png = super::super::clipboard_image::encode_rgba_png(
            2,
            2,
            &[
                255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 128,
            ],
        )
        .unwrap();
        let sha = super::super::clipboard_image::sha256_hex(&png);
        let (img_data, temp_path, is_temp) = prepare_image_drag_data(&png, &sha, None).unwrap();
        assert!(is_temp && temp_path.is_file());
        let png_cf = img_data.png_cf;
        let obj: IDataObject = img_data.into();
        unsafe {
            for cf in [15u16, png_cf, 8u16] {
                let f = format_etc(cf);
                assert_eq!(obj.QueryGetData(&f), S_OK);
                let mut med = obj.GetData(&f).unwrap();
                assert_eq!(med.tymed, TYMED_HGLOBAL.0 as u32);
                ReleaseStgMedium(&mut med);
            }
        }
        super::super::clipboard_image::cleanup_single_managed_temp(&temp_path);
        assert!(!temp_path.exists());
    }

    #[test]
    fn image_drag_uses_saved_snapshot_when_source_file_is_replaced() {
        let dir = std::env::temp_dir().join(format!("globalundo-drag-stale-{}", crate::core::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("photo.png");
        let png_a =
            super::super::clipboard_image::encode_rgba_png(1, 1, &[12, 34, 200, 255]).unwrap();
        let png_b =
            super::super::clipboard_image::encode_rgba_png(1, 1, &[240, 10, 20, 255]).unwrap();
        std::fs::write(&src, &png_a).unwrap();

        // While original matches snapshot A, reuse original file without creating a temp copy.
        let (_, path1, is_temp1) = prepare_image_drag_data(&png_a, "", src.to_str()).unwrap();
        assert!(!is_temp1 && path1 == src);

        // Overwrite original path with B -> drag must materialize snapshot A, never return B.
        std::fs::write(&src, &png_b).unwrap();
        let (_, path2, is_temp2) = prepare_image_drag_data(&png_a, "", src.to_str()).unwrap();
        assert!(is_temp2 && path2 != src);
        assert_eq!(std::fs::read(&path2).unwrap(), png_a);

        // Cleanup removes only managed temp file, never touching user's file B.
        super::super::clipboard_image::cleanup_single_managed_temp(&path2);
        assert!(!path2.exists());
        assert_eq!(std::fs::read(&src).unwrap(), png_b);
        let _ = std::fs::remove_dir_all(dir);
    }
}
