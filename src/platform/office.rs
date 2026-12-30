use super::desktop;
use crate::core::Field;
use std::{
    ptr::null_mut,
    sync::mpsc::{self, Receiver, SyncSender},
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::{Interface, GUID, PCWSTR},
    Win32::System::{
        Com::{
            CLSIDFromProgID, CoInitializeEx, CoUninitialize, GetRunningObjectTable, IDispatch,
            COINIT_APARTMENTTHREADED, DISPATCH_METHOD, DISPATCH_PROPERTYGET, DISPPARAMS,
        },
        Ole::GetActiveObject,
        Variant::{
            VariantClear, VARIANT, VT_BOOL, VT_BSTR, VT_DISPATCH, VT_I4, VT_I8, VT_INT, VT_UI4,
            VT_UI8, VT_UINT,
        },
    },
};

const OFFICE_READ_TIMEOUT: Duration = Duration::from_millis(280);
const MAX_DOC_UTF16: usize = 1_000_000;

#[derive(Clone, Debug)]
pub struct OfficeSnapshot {
    pub field: Field,
    pub text: String,
}

struct Request {
    window: isize,
    pid: u32,
    started: u64,
    app: String,
    reply: SyncSender<Option<OfficeSnapshot>>,
}

#[derive(Default)]
pub struct OfficeReader {
    tx: Option<SyncSender<Request>>,
}

impl OfficeReader {
    pub fn is_candidate_process(app: &str) -> bool {
        let stem = crate::core::strip_exe(app.trim());
        stem.eq_ignore_ascii_case("wps")
            || stem.eq_ignore_ascii_case("kwps")
            || stem.eq_ignore_ascii_case("winword")
    }

    fn ensure_worker(&mut self) -> Option<&SyncSender<Request>> {
        if self.tx.is_none() {
            let (tx, rx): (SyncSender<Request>, Receiver<Request>) = mpsc::sync_channel(1);
            let spawned = thread::Builder::new()
                .name("GlobalUndo Office ROT".into())
                .spawn(move || worker_loop(rx))
                .is_ok();
            if spawned {
                self.tx = Some(tx);
            }
        }
        self.tx.as_ref()
    }

    pub fn read_foreground(
        &mut self,
        window: isize,
        pid: u32,
        started: u64,
        app: &str,
    ) -> Option<OfficeSnapshot> {
        if window == 0 || !Self::is_candidate_process(app) {
            return None;
        }
        let tx = self.ensure_worker()?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let req = Request {
            window,
            pid,
            started,
            app: app.to_owned(),
            reply: reply_tx,
        };
        if tx.try_send(req).is_err() {
            return None;
        }
        let t0 = Instant::now();
        match reply_rx.recv_timeout(OFFICE_READ_TIMEOUT) {
            Ok(res) => {
                crate::metrics::record("office_rot_read", Some(app), t0.elapsed(), 0, 0);
                res
            }
            Err(_) => {
                crate::metrics::record("office_rot_timeout", Some(app), t0.elapsed(), 0, 0);
                None
            }
        }
    }
}

fn worker_loop(rx: Receiver<Request>) {
    unsafe {
        if CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_err() {
            return;
        }
        while let Ok(req) = rx.recv() {
            if desktop::foreground() != req.window {
                let _ = req.reply.try_send(None);
                continue;
            }
            let out = read_active_document(req.window, req.pid, req.started, &req.app);
            let valid = desktop::foreground() == req.window;
            let _ = req.reply.try_send(if valid { out } else { None });
        }
        CoUninitialize();
    }
}

fn progids_for(app: &str) -> &'static [&'static str] {
    let stem = crate::core::strip_exe(app.trim());
    if stem.eq_ignore_ascii_case("winword") {
        &["Word.Application"]
    } else if stem.eq_ignore_ascii_case("wps") || stem.eq_ignore_ascii_case("kwps") {
        &["kwps.Application", "wps.Application"]
    } else {
        &[]
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum OfficeMatch {
    ExactHwnd,
    TitleMatched,
    Reject,
}

#[derive(Clone, Debug)]
pub(crate) struct OfficeCandidateMeta {
    pub com_app_name: Option<String>,
    pub active_flag: Option<bool>,
    pub window_state: Option<i64>,
    pub doc_hwnd: Option<isize>,
    pub caption: Option<String>,
    pub doc_name: String,
}

fn app_family_matches(process_app: &str, com_app_name: Option<&str>) -> bool {
    let Some(name) = com_app_name.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let lower = name.to_ascii_lowercase();
    let stem = crate::core::strip_exe(process_app.trim());
    if stem.eq_ignore_ascii_case("winword") {
        lower.contains("word") && !lower.contains("wps") && !lower.contains("kingsoft")
    } else if stem.eq_ignore_ascii_case("wps") || stem.eq_ignore_ascii_case("kwps") {
        lower.contains("wps") || lower.contains("kingsoft") || lower.contains("金山")
    } else {
        false
    }
}

fn has_office_extension(lower: &str) -> bool {
    [
        ".docx", ".docm", ".doc", ".wps", ".wpt", ".rtf", ".odt", ".dotx", ".dotm", ".dot",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

pub(crate) fn normalize_office_title_doc(raw: &str) -> String {
    let mut s = raw.trim().to_owned();
    // Strip known Office application suffixes (rightmost first).
    const APP_SUFFIXES: &[&str] = &[
        " - microsoft word",
        " – microsoft word",
        " — microsoft word",
        " - word",
        " – word",
        " — word",
        " - wps office",
        " – wps office",
        " — wps office",
        " - wps writer",
        " – wps writer",
        " — wps writer",
        " - wps 文字",
        " - kingsoft writer",
        " - wps",
    ];
    // Strip known Office window status markers.
    const STATUS_MARKERS: &[&str] = &[
        "[只读]",
        "[只读模式]",
        "[兼容模式]",
        "[受保护的视图]",
        "[read-only]",
        "[compatibility mode]",
        "[protected view]",
        "(只读)",
        "(read-only)",
        "(受保护的视图)",
        " - 只读",
        " - read-only",
        " - 兼容模式",
        " - compatibility mode",
        " - 受保护的视图",
        " - 已保存到此电脑",
        " - 已保存",
        " - saved",
        " - 自动保存",
        " *",
        "*",
    ];
    loop {
        let trimmed = s.trim();
        let lower = trimmed.to_ascii_lowercase();
        let mut stripped = None;
        for pat in APP_SUFFIXES.iter().chain(STATUS_MARKERS.iter()) {
            if lower.ends_with(pat) && trimmed.len() > pat.len() {
                let cut = trimmed.len() - pat.len();
                if trimmed.is_char_boundary(cut) {
                    stripped = Some(trimmed[..cut].trim().to_owned());
                    break;
                }
            }
        }
        if let Some(next) = stripped {
            s = next;
        } else {
            return lower;
        }
    }
}

fn title_matches_doc(fg_title: &str, caption: Option<&str>, doc_name: &str) -> bool {
    let fg_doc = normalize_office_title_doc(fg_title);
    if fg_doc.is_empty() {
        return false;
    }
    let name_doc = normalize_office_title_doc(doc_name);
    if !name_doc.is_empty() {
        if fg_doc == name_doc {
            return true;
        }
        // Only allow stem match when the window title omits the file extension
        // (e.g. "合同终稿 - Word" vs doc_name "合同终稿.docx"). Never use substring matching.
        if !has_office_extension(&fg_doc) && has_office_extension(&name_doc) {
            if let Some(stem) = std::path::Path::new(&name_doc)
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
            {
                if fg_doc == stem {
                    return true;
                }
            }
        }
    }
    if let Some(cap) = caption.map(str::trim).filter(|s| !s.is_empty()) {
        let cap_doc = normalize_office_title_doc(cap);
        if !cap_doc.is_empty() && cap_doc == fg_doc {
            // If doc_name is also present, ensure caption does not contradict a different doc_name.
            if name_doc.is_empty()
                || cap_doc == name_doc
                || (!has_office_extension(&cap_doc)
                    && has_office_extension(&name_doc)
                    && std::path::Path::new(&name_doc)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        == Some(cap_doc.as_str()))
            {
                return true;
            }
        }
    }
    false
}

pub(crate) fn classify_office_candidate(
    process_app: &str,
    fg_window: isize,
    fg_title: &str,
    require_active_check: bool,
    meta: &OfficeCandidateMeta,
    hwnd_matches: impl Fn(isize, isize) -> bool,
) -> OfficeMatch {
    if require_active_check && meta.active_flag == Some(false) {
        return OfficeMatch::Reject;
    }
    // Word / WPS `wdWindowStateMinimize == 2`: minimized windows cannot be the active foreground editor.
    if meta.window_state == Some(2) {
        return OfficeMatch::Reject;
    }
    if !app_family_matches(process_app, meta.com_app_name.as_deref()) {
        // WPS 12 exposes "Microsoft Word" through kwps.Application. Never
        // extend this compatibility exception to the title-only fallback.
        let stem = crate::core::strip_exe(process_app.trim());
        let wps_alias = (stem.eq_ignore_ascii_case("wps") || stem.eq_ignore_ascii_case("kwps"))
            && meta
                .com_app_name
                .as_deref()
                .is_some_and(|s| s.trim().eq_ignore_ascii_case("Microsoft Word"))
            && meta.active_flag == Some(true)
            && meta.doc_hwnd.is_some_and(|h| h != 0);
        if !wps_alias {
            return OfficeMatch::Reject;
        }
    }
    if let Some(doc_hwnd) = meta.doc_hwnd.filter(|&h| h != 0) {
        return if hwnd_matches(fg_window, doc_hwnd) {
            OfficeMatch::ExactHwnd
        } else {
            OfficeMatch::Reject
        };
    }
    // Never accept a handle-less candidate merely because `desktop::pid(fg_window) == pid`;
    // require an explicit window caption or document name match against the foreground title.
    if title_matches_doc(fg_title, meta.caption.as_deref(), &meta.doc_name) {
        OfficeMatch::TitleMatched
    } else {
        OfficeMatch::Reject
    }
}

pub(crate) fn pick_unique_office_candidate<T>(
    candidates: Vec<(OfficeMatch, String, T)>,
) -> Option<T> {
    let mut title_matches: Vec<(String, T)> = Vec::new();
    for (kind, doc_id, item) in candidates {
        match kind {
            OfficeMatch::ExactHwnd => return Some(item),
            OfficeMatch::TitleMatched => {
                if !title_matches.iter().any(|(id, _)| id == &doc_id) {
                    title_matches.push((doc_id, item));
                }
            }
            OfficeMatch::Reject => {}
        }
    }
    if title_matches.len() == 1 {
        Some(title_matches.pop().unwrap().1)
    } else {
        None
    }
}

fn candidate_dedup_id(
    com_app_name: Option<&str>,
    doc_full_name: &str,
    doc_name: &str,
    text: &str,
) -> String {
    let app_tag = com_app_name.unwrap_or("").trim().to_ascii_lowercase();
    let full = doc_full_name.trim();
    if full.contains('\\') || full.contains('/') {
        // Saved document with full path: same path deduplicates, different paths never merge.
        return format!("path:{app_tag}:{}", full.to_ascii_lowercase());
    }
    // Unsaved document (no directory path): include content hash so two distinct unsaved docs
    // with the same name (e.g. "文档1") never merge, while the exact same doc seen via both
    // GetActiveObject and ROT deduplicates cleanly.
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    format!(
        "unsaved:{app_tag}:{}:{:016x}",
        doc_name.trim().to_ascii_lowercase(),
        h.finish()
    )
}

unsafe fn read_active_document(
    window: isize,
    pid: u32,
    started: u64,
    app: &str,
) -> Option<OfficeSnapshot> {
    if windows::Win32::UI::WindowsAndMessaging::IsIconic(desktop::hwnd(window)).as_bool() {
        return None;
    }
    let fg_title = desktop::title(window);
    let mut candidates: Vec<(OfficeMatch, String, OfficeSnapshot)> = Vec::new();
    for &progid in progids_for(app) {
        let wide = desktop::wide(progid);
        let Ok(clsid) = CLSIDFromProgID(PCWSTR(wide.as_ptr())) else {
            continue;
        };
        let mut unk = None;
        if GetActiveObject(&clsid, None, &mut unk).is_ok() {
            if let Some(disp) = unk.and_then(|u| u.cast::<IDispatch>().ok()) {
                if let Some((kind, dedup_id, snap)) =
                    extract_from_app(&disp, window, &fg_title, (pid, started), app)
                {
                    if kind == OfficeMatch::ExactHwnd {
                        return Some(snap);
                    }
                    candidates.push((kind, dedup_id, snap));
                }
            }
        }
    }
    // Scan Running Object Table entries to cover multiple instances and verify uniqueness when HWND is absent.
    if let Ok(rot) = GetRunningObjectTable(0) {
        if let Ok(enum_moniker) = rot.EnumRunning() {
            let mut monikers = [None];
            loop {
                let mut fetched = 0u32;
                monikers[0] = None;
                if enum_moniker
                    .Next(&mut monikers, Some(&mut fetched))
                    .is_err()
                    || fetched == 0
                {
                    break;
                }
                let Some(moniker) = monikers[0].take() else {
                    continue;
                };
                let Ok(obj) = rot.GetObject(&moniker) else {
                    continue;
                };
                let Ok(disp) = obj.cast::<IDispatch>() else {
                    continue;
                };
                if let Some((kind, dedup_id, snap)) =
                    extract_from_app(&disp, window, &fg_title, (pid, started), app).or_else(|| {
                        extract_from_doc(&disp, None, window, &fg_title, (pid, started), app, true)
                    })
                {
                    if kind == OfficeMatch::ExactHwnd {
                        return Some(snap);
                    }
                    candidates.push((kind, dedup_id, snap));
                }
            }
        }
    }
    pick_unique_office_candidate(candidates)
}

unsafe fn extract_from_app(
    app_disp: &IDispatch,
    fg_window: isize,
    fg_title: &str,
    proc_id: (u32, u64),
    app_name: &str,
) -> Option<(OfficeMatch, String, OfficeSnapshot)> {
    let com_app_name = get_string(app_disp, "Name");
    let docs = get_dispatch(app_disp, "Documents")?;
    if get_i64(&docs, "Count").unwrap_or(0) <= 0 {
        return None;
    }
    let doc = get_dispatch(app_disp, "ActiveDocument")?;
    extract_from_doc(
        &doc,
        com_app_name,
        fg_window,
        fg_title,
        proc_id,
        app_name,
        false,
    )
}

unsafe fn extract_from_doc(
    doc: &IDispatch,
    com_app_name: Option<String>,
    fg_window: isize,
    fg_title: &str,
    (pid, started): (u32, u64),
    app_name: &str,
    require_active_check: bool,
) -> Option<(OfficeMatch, String, OfficeSnapshot)> {
    let app_obj = get_dispatch(doc, "Application");
    let resolved_app_name =
        com_app_name.or_else(|| app_obj.as_ref().and_then(|a| get_string(a, "Name")));
    let active_win = get_dispatch(doc, "ActiveWindow").or_else(|| {
        app_obj
            .as_ref()
            .and_then(|a| get_dispatch(a, "ActiveWindow"))
    })?;
    let active_flag = get_bool(&active_win, "Active");
    let window_state = get_i64(&active_win, "WindowState");
    let doc_hwnd = get_i64(&active_win, "Hwnd")
        .map(|v| v as isize)
        .filter(|&h| h != 0)
        .or_else(|| {
            app_obj
                .as_ref()
                .and_then(|a| get_dispatch(a, "ActiveWindow"))
                .and_then(|w| get_i64(&w, "Hwnd"))
                .map(|v| v as isize)
                .filter(|&h| h != 0)
        });
    let caption = get_string(&active_win, "Caption");
    let doc_name = get_string(doc, "Name").unwrap_or_default();
    let doc_full_name = get_string(doc, "FullName").unwrap_or_default();
    let meta = OfficeCandidateMeta {
        com_app_name: resolved_app_name.clone(),
        active_flag,
        window_state,
        doc_hwnd,
        caption,
        doc_name: doc_name.clone(),
    };
    let kind = classify_office_candidate(
        app_name,
        fg_window,
        fg_title,
        require_active_check,
        &meta,
        |fg, h| {
            if h != fg && desktop::root_window(h) != fg {
                return false;
            }
            if app_family_matches(app_name, meta.com_app_name.as_deref()) {
                return true;
            }
            // WPS may host its document under a separate shell process.
            // For the compatibility name, verify both ends run the same executable.
            desktop::pid(fg) == pid
                && desktop::process(pid).is_some_and(|(_, start, path)| {
                    start == started
                        && desktop::process(desktop::pid(h)).is_some_and(|doc| doc.2 == path)
                })
        },
    );
    if kind == OfficeMatch::Reject {
        return None;
    }

    let doc_id = if !doc_full_name.is_empty() {
        doc_full_name.clone()
    } else if !doc_name.is_empty() {
        doc_name.clone()
    } else {
        "ActiveDocument".into()
    };
    let content = get_dispatch(doc, "Content")?;
    let raw = get_string(&content, "Text")?;
    let normalized = normalize_office_text(&raw)?;
    let dedup_id = candidate_dedup_id(
        resolved_app_name.as_deref(),
        &doc_full_name,
        &doc_name,
        &normalized,
    );
    let key = format!("rot:{pid}:{started}:{doc_id}");
    Some((
        kind,
        dedup_id,
        OfficeSnapshot {
            field: Field {
                key,
                app: app_name.to_owned(),
                title: if fg_title.is_empty() {
                    doc_id.clone()
                } else {
                    fg_title.to_owned()
                },
                label: doc_id,
            },
            text: normalized,
        },
    ))
}

pub(crate) fn normalize_office_text(raw: &str) -> Option<String> {
    // Word / WPS `Document.Content.Text` uses '\r' for paragraph marks and always
    // ends with one synthetic trailing '\r' (plus '\x07' for table cell end markers).
    let trimmed = raw
        .strip_suffix("\r\n")
        .or_else(|| raw.strip_suffix('\r'))
        .unwrap_or(raw);
    let mut out = String::with_capacity(trimmed.len());
    let mut chars = trimmed.chars().peekable();
    let mut u16_count = 0usize;
    while let Some(c) = chars.next() {
        let mapped = match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    let _ = chars.next();
                }
                '\n'
            }
            '\x07' => '\t',
            '\0' | '\x01' | '\x08' | '\x0b' | '\x0c' | '\x13' | '\x14' | '\x15' => continue,
            other => other,
        };
        u16_count += mapped.len_utf16();
        if u16_count > MAX_DOC_UTF16 {
            return None;
        }
        out.push(mapped);
    }
    Some(out)
}

struct OwnedVariant(VARIANT);
impl Drop for OwnedVariant {
    fn drop(&mut self) {
        unsafe {
            let _ = VariantClear(&mut self.0);
        }
    }
}

unsafe fn invoke_get(disp: &IDispatch, name: &str) -> Option<OwnedVariant> {
    let wide = desktop::wide(name);
    let ptr = PCWSTR(wide.as_ptr());
    let mut dispid = 0i32;
    disp.GetIDsOfNames(&GUID::zeroed(), &ptr, 1, 0x0400, &mut dispid)
        .ok()?;
    let params = DISPPARAMS {
        rgvarg: null_mut(),
        rgdispidNamedArgs: null_mut(),
        cArgs: 0,
        cNamedArgs: 0,
    };
    let mut result = VARIANT::default();
    disp.Invoke(
        dispid,
        &GUID::zeroed(),
        0x0400,
        DISPATCH_PROPERTYGET | DISPATCH_METHOD,
        &params,
        Some(&mut result),
        None,
        None,
    )
    .ok()?;
    Some(OwnedVariant(result))
}

unsafe fn get_dispatch(disp: &IDispatch, name: &str) -> Option<IDispatch> {
    let v = invoke_get(disp, name)?;
    let raw = &*v.0.Anonymous.Anonymous;
    if raw.vt != VT_DISPATCH {
        return None;
    }
    raw.Anonymous.pdispVal.as_ref().cloned()
}

unsafe fn get_string(disp: &IDispatch, name: &str) -> Option<String> {
    let v = invoke_get(disp, name)?;
    let raw = &*v.0.Anonymous.Anonymous;
    if raw.vt != VT_BSTR {
        return None;
    }
    Some(raw.Anonymous.bstrVal.to_string())
}

unsafe fn get_i64(disp: &IDispatch, name: &str) -> Option<i64> {
    let v = invoke_get(disp, name)?;
    let raw = &*v.0.Anonymous.Anonymous;
    match raw.vt {
        VT_I4 => Some(raw.Anonymous.lVal as i64),
        VT_I8 => Some(raw.Anonymous.llVal),
        VT_INT => Some(raw.Anonymous.intVal as i64),
        VT_UI4 => Some(raw.Anonymous.ulVal as i64),
        VT_UI8 => Some(raw.Anonymous.ullVal as i64),
        VT_UINT => Some(raw.Anonymous.uintVal as i64),
        _ => None,
    }
}

unsafe fn get_bool(disp: &IDispatch, name: &str) -> Option<bool> {
    let v = invoke_get(disp, name)?;
    let raw = &*v.0.Anonymous.Anonymous;
    (raw.vt == VT_BOOL).then_some(raw.Anonymous.boolVal.0 != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn office_text_normalizes_trailing_paragraph_and_cells() {
        assert_eq!(normalize_office_text("\r").as_deref(), Some(""));
        assert_eq!(
            normalize_office_text("第一段\r第二段\r").as_deref(),
            Some("第一段\n第二段")
        );
        assert_eq!(
            normalize_office_text("表头\r\x07内容\r\x07\r").as_deref(),
            Some("表头\n\t内容\n\t")
        );
        assert!(OfficeReader::is_candidate_process("wps"));
        assert!(OfficeReader::is_candidate_process("WPS.exe"));
        assert!(OfficeReader::is_candidate_process("WINWORD.EXE"));
        assert!(!OfficeReader::is_candidate_process("QQ"));
    }

    #[test]
    fn wps_word_compatibility_name_requires_a_verified_active_window() {
        let mut doc = OfficeCandidateMeta {
            com_app_name: Some("Microsoft Word".into()),
            active_flag: Some(true),
            window_state: Some(1),
            doc_hwnd: Some(102),
            caption: Some("合同A.docx".into()),
            doc_name: "合同A.docx".into(),
        };
        let check = |app, meta: &OfficeCandidateMeta| {
            classify_office_candidate(
                app,
                101,
                "合同A.docx - WPS Office",
                false,
                meta,
                |fg, h| fg == 101 && h == 102,
            )
        };
        for app in ["wps.exe", "KWPS.EXE"] {
            assert_eq!(check(app, &doc), OfficeMatch::ExactHwnd);
        }
        assert_eq!(check("other.exe", &doc), OfficeMatch::Reject);
        for hwnd in [None, Some(0), Some(103)] {
            doc.doc_hwnd = hwnd;
            assert_eq!(check("wps.exe", &doc), OfficeMatch::Reject);
        }
        doc.doc_hwnd = Some(102);
        for active in [None, Some(false)] {
            doc.active_flag = active;
            assert_eq!(check("wps.exe", &doc), OfficeMatch::Reject);
        }
        doc.active_flag = Some(true);
        doc.window_state = Some(2);
        assert_eq!(check("wps.exe", &doc), OfficeMatch::Reject);
        doc.window_state = Some(1);
        doc.com_app_name = Some("WordPad".into());
        assert_eq!(check("wps.exe", &doc), OfficeMatch::Reject);
    }

    #[test]
    fn office_multi_instance_and_missing_hwnd_prevent_cross_attribution() {
        // WPS never queries Word.Application and Word never queries WPS.
        assert_eq!(progids_for("winword.exe"), &["Word.Application"]);
        assert!(!progids_for("wps.exe").contains(&"Word.Application"));

        let doc_a_wps = OfficeCandidateMeta {
            com_app_name: Some("WPS Writer".into()),
            active_flag: Some(true),
            window_state: Some(0),
            doc_hwnd: None,
            caption: Some("合同A.docx - WPS Office".into()),
            doc_name: "合同A.docx".into(),
        };
        let doc_b_wps = OfficeCandidateMeta {
            com_app_name: Some("WPS Writer".into()),
            active_flag: Some(true),
            window_state: Some(0),
            doc_hwnd: None,
            caption: Some("方案B.docx - WPS Office".into()),
            doc_name: "方案B.docx".into(),
        };
        let doc_b_minimized = OfficeCandidateMeta {
            window_state: Some(2),
            ..doc_b_wps.clone()
        };
        let doc_word = OfficeCandidateMeta {
            com_app_name: Some("Microsoft Word".into()),
            active_flag: Some(true),
            window_state: Some(0),
            doc_hwnd: None,
            caption: Some("合同A.docx - Word".into()),
            doc_name: "合同A.docx".into(),
        };

        // WPS foreground titled 方案B must reject Word and reject 合同A, matching only 方案B.
        assert_eq!(
            classify_office_candidate(
                "wps.exe",
                0x100,
                "方案B.docx - WPS Office",
                false,
                &doc_word,
                |_, _| false
            ),
            OfficeMatch::Reject
        );
        assert_eq!(
            classify_office_candidate(
                "wps.exe",
                0x100,
                "方案B.docx - WPS Office",
                false,
                &doc_a_wps,
                |_, _| false
            ),
            OfficeMatch::Reject
        );
        assert_eq!(
            classify_office_candidate(
                "wps.exe",
                0x100,
                "方案B.docx - WPS Office",
                false,
                &doc_b_wps,
                |_, _| false
            ),
            OfficeMatch::TitleMatched
        );
        // Minimized window must be rejected even if title matches.
        assert_eq!(
            classify_office_candidate(
                "wps.exe",
                0x100,
                "方案B.docx - WPS Office",
                false,
                &doc_b_minimized,
                |_, _| false
            ),
            OfficeMatch::Reject
        );
        // Empty foreground title with missing HWND must NOT accept candidate.
        assert_eq!(
            classify_office_candidate("wps.exe", 0x100, "", false, &doc_b_wps, |_, _| false),
            OfficeMatch::Reject
        );
        // Ambiguous two distinct handle-less documents matching same title must yield None (fall back cleanly).
        assert_eq!(
            pick_unique_office_candidate(vec![
                (OfficeMatch::TitleMatched, "doc1".into(), "A"),
                (OfficeMatch::TitleMatched, "doc2".into(), "B"),
            ]),
            None
        );
        // Exact HWND beats any title match.
        assert_eq!(
            pick_unique_office_candidate(vec![
                (OfficeMatch::TitleMatched, "doc1".into(), "A"),
                (OfficeMatch::ExactHwnd, "doc2".into(), "B"),
            ]),
            Some("B")
        );
    }

    #[test]
    fn reaudit_09_office_similar_doc_names_and_same_name_different_paths() {
        for app in ["wps.exe", "winword.exe"] {
            let family = if app == "wps.exe" {
                "WPS Writer"
            } else {
                "Microsoft Word"
            };
            let title = if app == "wps.exe" {
                "合同终稿.docx - WPS Office"
            } else {
                "合同终稿.docx - Word"
            };
            let short = OfficeCandidateMeta {
                com_app_name: Some(family.into()),
                active_flag: Some(true),
                window_state: Some(0),
                doc_hwnd: None,
                caption: Some(format!("合同.docx - {family}")),
                doc_name: "合同.docx".into(),
            };
            let other = OfficeCandidateMeta {
                com_app_name: Some(family.into()),
                active_flag: Some(true),
                window_state: Some(0),
                doc_hwnd: None,
                caption: Some(format!("其他.docx - {family}")),
                doc_name: "其他.docx".into(),
            };
            let exact = OfficeCandidateMeta {
                com_app_name: Some(family.into()),
                active_flag: Some(true),
                window_state: Some(0),
                doc_hwnd: None,
                caption: Some(format!("合同终稿.docx - {family}")),
                doc_name: "合同终稿.docx".into(),
            };
            let r_short = classify_office_candidate(app, 0x100, title, true, &short, |_, _| false);
            let r_other = classify_office_candidate(app, 0x100, title, true, &other, |_, _| false);
            let r_exact = classify_office_candidate(app, 0x100, title, true, &exact, |_, _| false);
            assert_eq!(
                r_short,
                OfficeMatch::Reject,
                "{app}: shorter substring doc name must be rejected"
            );
            assert_eq!(r_other, OfficeMatch::Reject);
            assert_eq!(r_exact, OfficeMatch::TitleMatched);
            assert_eq!(
                pick_unique_office_candidate(vec![(r_short.clone(), "合同.docx".into(), "short")]),
                None
            );
            assert_eq!(
                pick_unique_office_candidate(vec![
                    (r_short, "合同.docx".into(), "short"),
                    (r_other, "其他.docx".into(), "other"),
                    (r_exact, "合同终稿.docx".into(), "exact"),
                ]),
                Some("exact")
            );
        }

        // Extension-omitted window title with status marker matches exact stem, never shorter prefix.
        let word_short = OfficeCandidateMeta {
            com_app_name: Some("Microsoft Word".into()),
            active_flag: Some(true),
            window_state: Some(0),
            doc_hwnd: None,
            caption: Some("合同.docx".into()),
            doc_name: "合同.docx".into(),
        };
        let word_exact = OfficeCandidateMeta {
            com_app_name: Some("Microsoft Word".into()),
            active_flag: Some(true),
            window_state: Some(0),
            doc_hwnd: None,
            caption: Some("合同终稿.docx".into()),
            doc_name: "合同终稿.docx".into(),
        };
        assert_eq!(
            classify_office_candidate(
                "winword.exe",
                0x100,
                "合同终稿 [只读] - Word",
                true,
                &word_short,
                |_, _| false
            ),
            OfficeMatch::Reject
        );
        assert_eq!(
            classify_office_candidate(
                "winword.exe",
                0x100,
                "合同终稿 [只读] - Word",
                true,
                &word_exact,
                |_, _| false
            ),
            OfficeMatch::TitleMatched
        );

        // Same filename in different directories must produce distinct dedup IDs and NOT merge.
        let id_a = candidate_dedup_id(Some("WPS Writer"), r"C:\DirA\合同.docx", "合同.docx", "A");
        let id_b = candidate_dedup_id(Some("WPS Writer"), r"D:\DirB\合同.docx", "合同.docx", "B");
        assert_ne!(id_a, id_b);
        assert_eq!(
            pick_unique_office_candidate(vec![
                (OfficeMatch::TitleMatched, id_a, "A"),
                (OfficeMatch::TitleMatched, id_b, "B"),
            ]),
            None
        );

        // Two unsaved docs with the same name and different text must NOT merge; identical doc deduplicates.
        let u1 = candidate_dedup_id(Some("WPS Writer"), "", "文档1", "alpha");
        let u2 = candidate_dedup_id(Some("WPS Writer"), "", "文档1", "beta");
        let u1_dup = candidate_dedup_id(Some("WPS Writer"), "", "文档1", "alpha");
        assert_ne!(u1, u2);
        assert_eq!(u1, u1_dup);
        assert_eq!(
            pick_unique_office_candidate(vec![
                (OfficeMatch::TitleMatched, u1.clone(), "alpha"),
                (OfficeMatch::TitleMatched, u2, "beta"),
            ]),
            None
        );
        assert_eq!(
            pick_unique_office_candidate(vec![
                (OfficeMatch::TitleMatched, u1, "alpha"),
                (OfficeMatch::TitleMatched, u1_dup, "alpha"),
            ]),
            Some("alpha")
        );
    }
}
