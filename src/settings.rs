use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};
use unicode_segmentation::UnicodeSegmentation;

pub const DEFAULT_FAVORITE_CATEGORY: &str = "提示词";
pub const DEFAULT_HOTKEY: &str = "Alt+·";
pub const DEFAULT_UNDO_HOTKEY: &str = "Ctrl+Alt+Z";
pub const BUILTIN_CLIPBOARD_PROCESSES: [&str; 9] = [
    "copyq",
    "clibor",
    "clipboardfusion",
    "ecopaste",
    "eco-paste",
    "arsclip",
    "clipangel",
    "clipdiary",
    "pasteex",
];

pub fn sanitize_category_name(raw: &str) -> String {
    let cleaned: String = raw
        .trim_matches('\0')
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    cleaned
        .split('/')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|name| name.graphemes(true).take(80).collect::<String>())
        .collect::<Vec<_>>()
        .join("/")
}

pub fn in_category(name: &str, parent: &str) -> bool {
    parent.is_empty()
        || name == parent
        || name
            .strip_prefix(parent)
            .is_some_and(|tail| tail.starts_with('/'))
}

pub fn remap_category(path: &str, old: &str, new: &str) -> Option<String> {
    if old.is_empty() {
        return None;
    }
    let suffix = path.strip_prefix(old)?;
    if !suffix.is_empty() && !suffix.starts_with('/') {
        return None;
    }
    Some(if new.is_empty() {
        String::new()
    } else {
        format!("{new}{suffix}")
    })
}

pub fn add_category_path(categories: &mut Vec<String>, path: &str) {
    let mut prefix = String::new();
    for part in path.split('/').filter(|p| !p.is_empty()) {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(part);
        if prefix != "全部" && !categories.contains(&prefix) {
            categories.push(prefix.clone());
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PopupPosition {
    #[default]
    Previous,
    Cursor,
    Caret,
}
impl PopupPosition {
    pub fn as_u8(self) -> u8 {
        match self {
            Self::Previous => 0,
            Self::Cursor => 1,
            Self::Caret => 2,
        }
    }
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Cursor,
            2 => Self::Caret,
            _ => Self::Previous,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Previous => "记住上次位置",
            Self::Cursor => "跟随鼠标位置",
            Self::Caret => "跟随输入框位置",
        }
    }
}

/// The first global chord stays in the original settings fields for older versions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ShortcutBinding {
    /// Empty for an additional global chord, otherwise a Windows executable name.
    pub process: String,
    pub key: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct Settings {
    pub excluded_processes: Vec<String>,
    pub exclude_password_managers: bool,
    pub clipboard_processes: Vec<String>,
    pub favorite_categories: Vec<String>,
    pub hotkey: String,
    pub undo_hotkey: String,
    pub backup_dir: String,
    pub paste_separator: String,
    pub paste_reverse: bool,
    pub theme: String,
    pub opacity: u8,
    pub preview_lines: u8,
    pub shortcuts: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_shortcuts: BTreeMap<String, Vec<ShortcutBinding>>,
    pub backup_days: u32,
    pub backup_keep: usize,
    /// An opaque native vault cannot apply restore retention until first unlock.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub archive_on_unlock: bool,
    pub max_records: usize,
    pub max_days: u32,
    pub auto_lock_minutes: u32,
    pub start_with_windows: bool,
    pub popup_position: PopupPosition,
    pub popup: Option<Popup>,
    pub widget: Option<Widget>,
    #[serde(flatten)]
    pub other: BTreeMap<String, serde_json::Value>,
}
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct Popup {
    pub width: i32,
    pub height: i32,
    pub side: Option<String>,
    pub gap: i32,
    pub offset: i32,
}
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct Widget {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub top_most: bool,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            excluded_processes: vec![],
            exclude_password_managers: true,
            clipboard_processes: [
                "CopyQ",
                "Clibor",
                "ClipboardFusion",
                "EcoPaste",
                "ArsClip",
                "ClipAngel",
                "ClipDiary",
                "PasteEx",
                "1Clip",
            ]
            .map(String::from)
            .to_vec(),
            favorite_categories: vec![DEFAULT_FAVORITE_CATEGORY.into()],
            hotkey: DEFAULT_HOTKEY.into(),
            undo_hotkey: DEFAULT_UNDO_HOTKEY.into(),
            backup_dir: String::new(),
            paste_separator: "\r\n".into(),
            paste_reverse: false,
            theme: "system".into(),
            opacity: 100,
            preview_lines: 2,
            shortcuts: BTreeMap::new(),
            extra_shortcuts: BTreeMap::new(),
            backup_days: 0,
            backup_keep: 7,
            archive_on_unlock: false,
            max_records: 5000,
            max_days: 30,
            auto_lock_minutes: 15,
            start_with_windows: true,
            popup_position: PopupPosition::Previous,
            popup: None,
            widget: None,
            other: BTreeMap::new(),
        }
    }
}
impl Settings {
    pub fn normalize(&mut self) {
        if self.hotkey.trim().is_empty() {
            self.hotkey = DEFAULT_HOTKEY.into();
        }
        if self.undo_hotkey.trim().is_empty() {
            self.undo_hotkey = DEFAULT_UNDO_HOTKEY.into();
        }
        let mut out = vec![DEFAULT_FAVORITE_CATEGORY.to_string()];
        for raw in &self.favorite_categories {
            let name = sanitize_category_name(raw);
            add_category_path(&mut out, &name);
        }
        self.favorite_categories = out;
        self.opacity = self.opacity.clamp(60, 100);
        self.preview_lines = self.preview_lines.clamp(1, 6);
        self.backup_keep = self.backup_keep.clamp(1, 365);
        if !matches!(self.backup_days, 1 | 7) {
            self.backup_days = 0;
        }
    }
    pub fn clipboard_process_keys(&self) -> std::collections::HashSet<String> {
        let mut set: std::collections::HashSet<String> = BUILTIN_CLIPBOARD_PROCESSES
            .into_iter()
            .chain(["1clip"])
            .map(String::from)
            .collect();
        for n in &self.clipboard_processes {
            let k = crate::core::process_key(n);
            if !k.is_empty() {
                set.insert(k);
            }
        }
        set
    }
    pub fn excludes_process(&self, name: &str) -> bool {
        let p = crate::core::process_key(name);
        (self.exclude_password_managers
            && matches!(
                p.as_str(),
                "keepass" | "keepassxc" | "1password" | "bitwarden" | "enpass"
            ))
            || self
                .excluded_processes
                .iter()
                .any(|x| crate::core::process_key(x) == p)
    }
    /// Resolve against the executable, never the shell or shortcut's working directory.
    pub fn directory() -> Result<PathBuf, String> {
        std::env::current_exe()
            .map(|path| path.with_file_name("Data"))
            .map_err(|e| format!("无法确认安装目录，未打开资料库：{e}"))
    }
    /// Pre-1.1.1 per-user location, only used to discover an existing installation.
    pub fn previous_directory() -> Option<PathBuf> {
        std::env::var_os("LOCALAPPDATA")
            .filter(|s| !s.is_empty())
            .map(|s| PathBuf::from(s).join("GlobalUndo-Rust"))
    }
    pub fn load(dir: &Path, import: bool) -> Result<Self, String> {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let file = dir.join("settings.json");
        if let Some(previous) = Self::previous_directory().filter(|_| import) {
            import_legacy(dir, &previous.with_file_name("GlobalUndo"))?;
        } else if dir
            .join(LEGACY_MARKER)
            .try_exists()
            .map_err(|e| e.to_string())?
        {
            return Err("旧资料库导入尚未完成，请从正式资料库位置重试".into());
        }
        if file.exists() {
            let raw = fs::read(file).map_err(|e| e.to_string())?;
            let bytes = raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&raw);
            let mut s: Self = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
            s.normalize();
            Ok(s)
        } else {
            Ok(Self::default())
        }
    }
    pub fn save(&self, dir: &Path) -> Result<(), String> {
        write_atomic(
            &dir.join("settings.json"),
            &serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?,
        )
    }
}

fn write_atomic(target: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = target.with_file_name(format!(".settings-write-{}", crate::core::id()));
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| e.to_string())?;
        file.write_all(bytes)
            .and_then(|()| file.sync_all())
            .map_err(|e| e.to_string())?;
        drop(file);
        crate::core::store::replace_file(&tmp, target)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

const LEGACY_FILES: [&str; 2] = ["settings.json", "records.dat"];
const LEGACY_MARKER: &str = ".legacy-import.json";
const LEGACY_STAGE: &str = ".legacy-import-";

#[derive(Serialize, Deserialize)]
struct LegacyImport {
    stage: String,
    files: BTreeMap<String, [u8; 32]>,
}

fn file_digest(path: &Path) -> Result<[u8; 32], String> {
    use std::os::windows::fs::MetadataExt;
    let meta = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.file_attributes() & 0x400 != 0 {
        return Err("旧资料库导入文件不是普通文件".into());
    }
    let mut file = fs::File::open(path).map_err(|e| e.to_string())?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buffer).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    Ok(hash.finalize().into())
}

fn import_legacy(dir: &Path, old: &Path) -> Result<(), String> {
    let marker = dir.join(LEGACY_MARKER);
    if marker.try_exists().map_err(|e| e.to_string())? {
        let raw = fs::read(&marker).map_err(|e| e.to_string())?;
        let pending: LegacyImport = serde_json::from_slice(&raw)
            .map_err(|_| "旧资料库导入标记损坏，已保留原文件".to_owned())?;
        return finish_legacy_import(dir, &pending);
    }
    for name in LEGACY_FILES {
        if dir.join(name).try_exists().map_err(|e| e.to_string())? {
            return Ok(());
        }
    }
    let mut sources = Vec::new();
    for name in LEGACY_FILES {
        if old.join(name).try_exists().map_err(|e| e.to_string())? {
            sources.push(name);
        }
    }
    if sources.is_empty() {
        return Ok(());
    }
    let stage_name = format!("{LEGACY_STAGE}{}", crate::core::id());
    let stage = dir.join(&stage_name);
    fs::create_dir(&stage).map_err(|e| e.to_string())?;
    let prepared = (|| {
        let mut files = BTreeMap::new();
        for name in sources {
            let source = old.join(name);
            let expected = file_digest(&source)?;
            let mut input = fs::File::open(&source).map_err(|e| e.to_string())?;
            let target = stage.join(name);
            let mut output = fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&target)
                .map_err(|e| e.to_string())?;
            std::io::copy(&mut input, &mut output)
                .and_then(|_| output.sync_all())
                .map_err(|e| e.to_string())?;
            drop(output);
            if file_digest(&source)? != expected || file_digest(&target)? != expected {
                return Err("旧资料库复制后校验不一致，已保留原文件".into());
            }
            files.insert(name.into(), expected);
        }
        let pending = LegacyImport {
            stage: stage_name,
            files,
        };
        write_atomic(
            &marker,
            &serde_json::to_vec(&pending).map_err(|e| e.to_string())?,
        )?;
        Ok::<_, String>(pending)
    })();
    match prepared {
        Ok(pending) => finish_legacy_import(dir, &pending),
        Err(e) => {
            for name in LEGACY_FILES {
                let _ = fs::remove_file(stage.join(name));
            }
            let _ = fs::remove_dir(stage);
            Err(e)
        }
    }
}

fn finish_legacy_import(dir: &Path, pending: &LegacyImport) -> Result<(), String> {
    let valid_stage = pending
        .stage
        .strip_prefix(LEGACY_STAGE)
        .is_some_and(|id| id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()));
    if !valid_stage
        || pending.files.is_empty()
        || pending
            .files
            .keys()
            .any(|name| !LEGACY_FILES.contains(&name.as_str()))
    {
        return Err("旧资料库导入标记无效，已保留原文件".into());
    }
    let stage = dir.join(&pending.stage);
    if stage.try_exists().map_err(|e| e.to_string())? {
        use std::os::windows::fs::MetadataExt;
        let meta = fs::symlink_metadata(&stage).map_err(|e| e.to_string())?;
        if !meta.is_dir() || meta.file_attributes() & 0x400 != 0 {
            return Err("旧资料库暂存目录无效，已保留原文件".into());
        }
    }
    for (name, expected) in &pending.files {
        let target = dir.join(name);
        let candidate = if target.try_exists().map_err(|e| e.to_string())? {
            target
        } else {
            stage.join(name)
        };
        if file_digest(&candidate)? != *expected {
            return Err("旧资料库导入文件校验失败或目标已经变化，已保留原文件".into());
        }
    }
    for (name, expected) in &pending.files {
        let target = dir.join(name);
        if !target.try_exists().map_err(|e| e.to_string())? {
            let prepared = stage.join(name);
            if file_digest(&prepared)? != *expected {
                return Err("旧资料库暂存文件校验失败".into());
            }
            crate::core::store::replace_file(&prepared, &target)?;
        }
        if file_digest(&target)? != *expected {
            return Err("新旧资料库文件已发生变化，已保留全部副本并停止导入".into());
        }
    }
    if stage.try_exists().map_err(|e| e.to_string())? {
        fs::remove_dir(stage).map_err(|e| e.to_string())?;
    }
    fs::remove_file(dir.join(LEGACY_MARKER)).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir(PathBuf);
    impl TestDir {
        fn new() -> Self {
            let dir = std::env::temp_dir()
                .join(format!("globalundo-settings-test-{}", crate::core::id()));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn password_manager_exclusion_defaults_on_and_respects_user_settings() {
        let mut s: Settings =
            serde_json::from_str(r#"{"ExcludedProcesses":["Other.exe"]}"#).unwrap();
        for name in [
            "KeePass.exe",
            "KeePassXC",
            "1PASSWORD.EXE",
            "Bitwarden",
            "Enpass",
        ] {
            assert!(s.excludes_process(name));
        }
        assert!(s.excludes_process("other") && !s.excludes_process("editor.exe"));
        s.exclude_password_managers = false;
        let s: Settings = serde_json::from_value(serde_json::to_value(s).unwrap()).unwrap();
        assert!(!s.excludes_process("keepass") && s.excludes_process("other"));
    }
    #[test]
    fn popup_position_defaults_to_previous_and_roundtrips() {
        let s: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(s.popup_position, PopupPosition::Previous);
        for mode in [
            PopupPosition::Previous,
            PopupPosition::Cursor,
            PopupPosition::Caret,
        ] {
            let s = Settings {
                popup_position: mode,
                ..Default::default()
            };
            let back: Settings = serde_json::from_value(serde_json::to_value(&s).unwrap()).unwrap();
            assert_eq!(back.popup_position, mode);
            assert_eq!(PopupPosition::from_u8(mode.as_u8()), mode);
        }
    }

    #[test]
    fn nested_categories_preserve_segments_and_only_remap_complete_prefixes() {
        let mut s = Settings {
            favorite_categories: vec![
                " / 工作 / 项目 / 草稿 / ".into(),
                "工作/归档".into(),
                "工作台".into(),
                "工作/项目".into(),
            ],
            ..Default::default()
        };
        s.normalize();
        assert_eq!(
            s.favorite_categories,
            [
                "提示词",
                "工作",
                "工作/项目",
                "工作/项目/草稿",
                "工作/归档",
                "工作台"
            ]
        );
        assert_eq!(remap_category("工作", "工作", "创作"), Some("创作".into()));
        assert_eq!(
            remap_category("工作/项目/草稿", "工作", "归档/创作"),
            Some("归档/创作/项目/草稿".into())
        );
        assert_eq!(remap_category("工作/项目", "工作", ""), Some(String::new()));
        assert_eq!(remap_category("工作台", "工作", "创作"), None);
        assert_eq!(remap_category("工作", "", "创作"), None);
        assert!(in_category("工作/项目", "工作"));
        assert!(!in_category("工作台", "工作"));
    }

    #[test]
    fn blank_legacy_hotkeys_resolve_to_local_defaults_and_keep_other_bindings() {
        let fixture = TestDir::new();
        let path = fixture.0.join("settings.json");
        fs::write(
            &path,
            r#"{"Hotkey":"","UndoHotkey":"  ","Shortcuts":{"open_saved":"Alt+F6"},"ClipboardProcesses":["MyTool.exe"]}"#,
        )
        .unwrap();
        let settings = Settings::load(&fixture.0, false).unwrap();
        assert_eq!(settings.hotkey, "Alt+·");
        assert_eq!(settings.undo_hotkey, "Ctrl+Alt+Z");
        assert_eq!(settings.shortcuts["open_saved"], "Alt+F6");
        assert!(settings.clipboard_process_keys().contains("mytool"));
        settings.save(&fixture.0).unwrap();
        let raw: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(raw["Hotkey"], "Alt+·");
    }

    #[test]
    fn saved_summon_hotkeys_survive_the_alt_default_change() {
        let fixture = TestDir::new();
        let path = fixture.0.join("settings.json");
        for saved in ["Ctrl+`", "alt+`", "Alt+·", "Alt+F8"] {
            fs::write(&path, serde_json::json!({"Hotkey": saved}).to_string()).unwrap();
            let settings = Settings::load(&fixture.0, false).unwrap();
            assert_eq!(settings.hotkey, saved);
            settings.save(&fixture.0).unwrap();
            assert_eq!(Settings::load(&fixture.0, false).unwrap().hotkey, saved);
        }
    }

    #[test]
    fn new_settings_defaults_and_merge_shortcut_preferences_roundtrip() {
        let defaults: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(defaults.hotkey, "Alt+·");
        assert_eq!(defaults.undo_hotkey, "Ctrl+Alt+Z");
        assert!(defaults.shortcuts.is_empty());
        assert!(!defaults.paste_reverse);
        assert_eq!(defaults.paste_separator, "\r\n");
        assert_eq!(defaults.theme, "system");
        assert_eq!(defaults.opacity, 100);
        assert_eq!(defaults.preview_lines, 2);
        assert_eq!(defaults.backup_days, 0);
        assert_eq!(defaults.backup_keep, 7);

        let fixture = TestDir::new();
        let mut s = Settings {
            paste_separator: "\n---\n".into(),
            paste_reverse: true,
            theme: "dark".into(),
            opacity: 5,
            preview_lines: 10,
            backup_days: 7,
            backup_keep: 500,
            backup_dir: "isolated backup folder".into(),
            hotkey: "Ctrl+Alt+Q".into(),
            undo_hotkey: "Ctrl+Shift+Z".into(),
            shortcuts: BTreeMap::from([("paste_recent".into(), "F8".into())]),
            ..Default::default()
        };
        s.other.insert(
            "FutureField".into(),
            serde_json::json!({ "preserved": true }),
        );
        s.save(&fixture.0).unwrap();
        let read = Settings::load(&fixture.0, false).unwrap();
        assert_eq!(read.paste_separator, s.paste_separator);
        assert_eq!(read.paste_reverse, s.paste_reverse);
        assert_eq!(read.theme, s.theme);
        assert_eq!(read.opacity, 60);
        assert_eq!(read.preview_lines, 6);
        assert_eq!(read.backup_days, s.backup_days);
        assert_eq!(read.backup_keep, 365);
        assert_eq!(read.backup_dir, s.backup_dir);
        assert_eq!(read.hotkey, s.hotkey);
        assert_eq!(read.undo_hotkey, s.undo_hotkey);
        assert_eq!(read.shortcuts, s.shortcuts);
        assert_eq!(read.other, s.other);
    }

    #[test]
    fn atomic_settings_save_preserves_previous_file_when_replacement_is_blocked() {
        use std::os::windows::fs::OpenOptionsExt;
        let fixture = TestDir::new();
        let mut s = Settings::default();
        s.save(&fixture.0).unwrap();
        let target = fixture.0.join("settings.json");
        let original = fs::read(&target).unwrap();
        let handle = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&target)
            .unwrap();
        s.paste_reverse = true;
        assert!(s.save(&fixture.0).is_err());
        drop(handle);
        assert_eq!(fs::read(&target).unwrap(), original);
        assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 1);
        s.save(&fixture.0).unwrap();
        assert!(Settings::load(&fixture.0, false).unwrap().paste_reverse);
    }

    #[test]
    fn legacy_import_copies_raw_files_and_recovers_partial_commit_without_overwriting() {
        let fixture = TestDir::new();
        let source = fixture.0.join("old");
        let target = fixture.0.join("new");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(
            source.join("settings.json"),
            b"\xef\xbb\xbf{\"Hotkey\":\"Alt+F6\"}",
        )
        .unwrap();
        fs::write(
            source.join("records.dat"),
            b"isolated legacy encrypted bytes",
        )
        .unwrap();
        import_legacy(&target, &source).unwrap();
        assert_eq!(
            fs::read(target.join("records.dat")).unwrap(),
            fs::read(source.join("records.dat")).unwrap()
        );
        assert_eq!(
            fs::read(target.join("settings.json")).unwrap(),
            fs::read(source.join("settings.json")).unwrap()
        );
        assert_eq!(Settings::load(&target, false).unwrap().hotkey, "Alt+F6");

        let partial = fixture.0.join("partial");
        fs::create_dir(&partial).unwrap();
        let stage_name = format!("{LEGACY_STAGE}{}", crate::core::id());
        let stage = partial.join(&stage_name);
        fs::create_dir(&stage).unwrap();
        let mut pending = LegacyImport {
            stage: stage_name,
            files: BTreeMap::new(),
        };
        for name in LEGACY_FILES {
            fs::copy(source.join(name), stage.join(name)).unwrap();
            pending
                .files
                .insert(name.into(), file_digest(&source.join(name)).unwrap());
        }
        write_atomic(
            &partial.join(LEGACY_MARKER),
            &serde_json::to_vec(&pending).unwrap(),
        )
        .unwrap();
        crate::core::store::replace_file(&stage.join("records.dat"), &partial.join("records.dat"))
            .unwrap();
        // A user-created conflicting file is detected before any overwrite.
        fs::write(
            partial.join("settings.json"),
            b"conflicting isolated settings",
        )
        .unwrap();
        assert!(import_legacy(&partial, &source).is_err());
        assert_eq!(
            fs::read(partial.join("settings.json")).unwrap(),
            b"conflicting isolated settings"
        );
        assert!(partial.join(LEGACY_MARKER).exists());
        fs::remove_file(partial.join("settings.json")).unwrap();
        import_legacy(&partial, &source).unwrap();
        assert!(!partial.join(LEGACY_MARKER).exists());
        assert!(!stage.exists());
        for name in LEGACY_FILES {
            assert_eq!(
                fs::read(source.join(name)).unwrap(),
                fs::read(partial.join(name)).unwrap()
            );
        }
    }
}
