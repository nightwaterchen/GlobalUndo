//! Restores run on the capture worker so that a successful replacement invalidates its
//! in-memory undo sessions before it can observe another edit.
use super::{archives, core, Arc, SharedState};
use crate::settings::Settings;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    sync::mpsc,
};

pub const IMPORT_GROUP: &str = "文件导入/归档";

#[derive(Default, Debug)]
pub struct TextImport {
    pub chains: Vec<core::Chain>,
    pub categories: Vec<String>,
    pub skipped: usize,
    pub warnings: Vec<String>,
}

pub enum LibraryChange {
    Restore {
        path: PathBuf,
        protection: archives::BackupProtection,
        mode: archives::RestoreMode,
        digest: [u8; 32],
    },
    Import(TextImport),
}

pub struct Request {
    pub change: LibraryChange,
    pub done: mpsc::Sender<Result<archives::ArchivePreview, String>>,
}

pub fn fingerprint(path: &Path) -> Result<[u8; 32], String> {
    let mut file = fs::File::open(path).map_err(|e| e.to_string())?;
    let mut hash = Sha256::new();
    std::io::copy(&mut file, &mut hash).map_err(|e| e.to_string())?;
    Ok(hash.finalize().into())
}

impl LibraryChange {
    pub(super) fn apply(
        self,
        state: &Arc<SharedState>,
    ) -> Result<archives::ArchivePreview, String> {
        match self {
            Self::Restore {
                path,
                protection,
                mode,
                digest,
            } => {
                if fingerprint(&path)? != digest {
                    return Err("备份在预览后已变化，请重新打开".into());
                }
                archives::restore(state, &path, &protection, mode)
            }
            Self::Import(data) => {
                archives::import_chains(state, data.chains, Default::default(), data.categories)
            }
        }
    }
}

/// Undated plaintext imports use the current time as a fallback.
/// Their content IDs stay stable. Do not turn the second import into new versions.
pub fn prepare_import(data: &mut TextImport, state: &super::State) -> usize {
    let before = data.chains.len();
    data.chains
        .retain(|c| !state.engine.store.chains.contains_key(&c.id));
    data.skipped += before - data.chains.len();
    if before != data.chains.len() {
        data.warnings.push(format!(
            "已有 {} 条相同来源的记录，保留当前版本。",
            before - data.chains.len()
        ));
    }
    let n = protect_new(
        &mut data.chains,
        &state.settings,
        state.engine.store.chains.values().map(Arc::as_ref),
        IMPORT_GROUP,
    );
    if n > 0 {
        crate::settings::add_category_path(&mut data.categories, IMPORT_GROUP);
    }
    n
}

/// Avoid displacing local clips or pruning newly imported clips on the first restart.
/// Keep original dates intact and move only new overflow/expired rows to a category.
pub(super) fn protect_new<'a>(
    chains: &mut [core::Chain],
    settings: &Settings,
    existing: impl Iterator<Item = &'a core::Chain>,
    group: &str,
) -> usize {
    let mut room = settings.max_records;
    let exempt = |c: &core::Chain| c.pinned || c.versions.iter().any(|v| v.sticky_at > 0);
    let mut seen = HashSet::new();
    for c in existing {
        seen.insert(c.id.as_str());
        if !exempt(c) {
            room = room.saturating_sub(1);
        }
    }
    let cutoff = core::now().saturating_sub(
        (settings.max_days.max(1) as i64).saturating_mul(86_400 * core::TICKS_PER_SEC),
    );
    let mut count = 0;
    chains.sort_by_key(|c| std::cmp::Reverse(c.updated_at));
    for c in chains {
        if exempt(c) || seen.contains(c.id.as_str()) {
            continue;
        }
        if c.updated_at < cutoff || room == 0 {
            c.pinned = true;
            c.category = group.into();
            count += 1;
        } else {
            room -= 1;
        }
    }
    count
}

// These are human-readable exports, not backups. An old TXT has no escaping, so
// only this application's original dated headers are recognized as record boundaries.
pub fn read_export(path: &Path) -> Result<TextImport, String> {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !matches!(ext.as_str(), "json" | "txt" | "csv") {
        return Err("请选择 TXT、CSV 或 JSON 记录".into());
    }
    if fs::metadata(path).map_err(|e| e.to_string())?.len() > 256 * 1024 * 1024 {
        return Err("明文导入文件超过 256 MiB，请拆分后再试".into());
    }
    let raw = fs::read_to_string(path).map_err(|e| format!("无法读取 UTF-8 记录：{e}"))?;
    let content = raw.trim_start_matches('\u{feff}');
    let mut result = TextImport::default();
    let mut ids = HashSet::new();
    let now = core::now();
    let mut add = |text: &str, app: &str, title: &str, date: &str, source: &str, kind: &str| {
        let mut hash = Sha256::new();
        for field in [text, app, title, date, source, kind] {
            hash.update((field.len() as u64).to_le_bytes());
            hash.update(field.as_bytes());
        }
        let id = format!("legacy-{:x}", hash.finalize());
        if text.trim().is_empty() || !ids.insert(id.clone()) {
            result.skipped += 1;
            return;
        }
        let millis = chrono::DateTime::parse_from_rfc3339(date)
            .map(|d| d.timestamp_millis())
            .ok()
            .or_else(|| {
                chrono::NaiveDateTime::parse_from_str(date, "%Y-%m-%d %H:%M:%S")
                    .ok()
                    .and_then(|dt| dt.and_local_timezone(chrono::Local).earliest())
                    .map(|dt| dt.timestamp_millis())
            });
        let at = millis
            .and_then(|m| m.checked_mul(10_000)?.checked_add(621_355_968_000_000_000))
            .filter(|t| *t > 0 && *t <= now)
            .unwrap_or(now);
        let app = if app.is_empty() { "文件导入" } else { app };
        let saved = kind == "收藏";
        result.chains.push(core::Chain {
            id: id.clone(),
            created_at: at,
            updated_at: at,
            app: app.into(),
            title: title.into(),
            field: "导入".into(),
            field_key: format!("import:{id}"),
            pinned: saved,
            versions: vec![core::Snapshot {
                id: format!("{id}-text"),
                created_at: at,
                seen_at: at,
                text: text.into(),
                app: app.into(),
                title: title.into(),
                field: "导入".into(),
                source_start: -1,
                kind: match kind {
                    "删除" => core::KIND_DELETION,
                    "输入" => core::KIND_INPUT,
                    "正文" => core::KIND_BASELINE,
                    "收藏" => core::KIND_PROMPT,
                    _ => core::KIND_CLIPBOARD,
                },
                ..Default::default()
            }],
            ..Default::default()
        });
    };
    match ext.as_str() {
        "json" => {
            #[derive(serde::Deserialize)]
            #[serde(rename_all = "PascalCase")]
            struct Row {
                text: String,
                #[serde(default)]
                app: String,
                #[serde(default)]
                title: String,
                #[serde(default)]
                at: String,
                #[serde(default)]
                snapshot_id: String,
                #[serde(default)]
                kind: String,
            }
            let rows: Vec<Row> =
                serde_json::from_str(content).map_err(|_| "不是全局撤销导出的 JSON 记录")?;
            for r in rows {
                add(&r.text, &r.app, &r.title, &r.at, &r.snapshot_id, &r.kind);
            }
        }
        "csv" => {
            let mut csv = csv::Reader::from_reader(content.as_bytes());
            if !csv
                .headers()
                .map_err(|_| "无法读取 CSV 表头")?
                .iter()
                .eq(["类型", "时间", "应用", "文字"])
            {
                return Err("CSV 表头应为 类型、时间、应用、文字".into());
            }
            for row in csv.records() {
                let row = row.map_err(|_| "CSV 记录列数或格式有误")?;
                add(&row[3], &row[2], "", &row[1], "", &row[0]);
            }
        }
        _ => {
            let header=regex::Regex::new(r"(?m)^\[(\d{4}-\d\d-\d\d \d\d:\d\d:\d\d)\] ([^\r\n]*?) · (删除|输入|正文|剪贴板|收藏|错字)\r?\n").unwrap();
            let mut entries = header.captures_iter(content).peekable();
            if entries
                .peek()
                .is_none_or(|m| m.get(0).unwrap().start() != 0)
            {
                add(content, "", "", "", "", "");
            } else {
                while let Some(entry) = entries.next() {
                    let a = entry.get(0).unwrap().end();
                    let b = entries
                        .peek()
                        .map_or(content.len(), |m| m.get(0).unwrap().start());
                    let raw = &content[a..b];
                    let suffix = if b == content.len() {
                        "\r\n"
                    } else {
                        "\r\n\r\n"
                    };
                    add(
                        raw.strip_suffix(suffix).unwrap_or(raw),
                        &entry[2],
                        "",
                        &entry[1],
                        "",
                        &entry[3],
                    );
                }
            }
        }
    }
    if result.chains.is_empty() {
        return Err("文件中没有可导入的文字记录".into());
    }
    result
        .warnings
        .push("明文导出仅能恢复文字，不包含原始图片和完整收藏关系。".into());
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn undated_import_keeps_edited_version_and_never_displaces_local_records() {
        let fixture = super::super::archives::tests::Fixture::new(false);
        let mut c = core::Chain {
            id: "legacy-existing".into(),
            updated_at: core::now(),
            versions: vec![core::Snapshot {
                id: "legacy-existing-clip".into(),
                text: "已编辑".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        fixture.add(c.clone());
        c.versions[0].text = "旧文".into();
        c.versions[0].seen_at = core::now();
        let mut data = TextImport {
            chains: vec![c],
            ..Default::default()
        };
        let mut state = fixture.state.lock().unwrap();
        assert_eq!(prepare_import(&mut data, &state), 0);
        assert_eq!(data.skipped, 1);
        assert!(data.chains.is_empty());
        let now = core::now();
        data.chains.push(core::Chain {
            id: "new".into(),
            updated_at: now,
            ..Default::default()
        });
        state.settings.max_records = 1;
        assert_eq!(prepare_import(&mut data, &state), 1);
        assert!(data.chains[0].pinned);
        assert_eq!(data.chains[0].category, "文件导入/归档");
        assert_eq!(data.categories, ["文件导入", "文件导入/归档"]);
        assert_eq!(
            state.engine.store.chains["legacy-existing"].versions[0]
                .text
                .as_ref(),
            "已编辑"
        );
    }

    #[test]
    fn text_import_rejects_database_and_backup_files_before_opening_them() {
        for file in ["records.db", "backup.gubak", "history.bin"] {
            assert_eq!(
                read_export(Path::new(file)).unwrap_err(),
                "请选择 TXT、CSV 或 JSON 记录"
            );
        }
    }

    #[test]
    fn legacy_exports_keep_unicode_multiline_quotes_and_dates() {
        let dir = std::env::temp_dir().join(format!("gu-legacy-{}", core::id()));
        fs::create_dir(&dir).unwrap();
        for (ext,data) in [
            ("csv","\u{feff}类型,时间,应用,文字\r\n剪贴板,2020-01-01 10:00:00,合成,\"你好,\r\n\"\"第二行\"\"\"\r\n"),
            ("txt","[2020-01-01 10:00:00] 合成 · 剪贴板\r\n你好,\r\n\"第二行\"\r\n"),
            ("json",r#"[{"Kind":"剪贴板","At":"2020-01-01T10:00:00+08:00","Text":"你好,\r\n\"第二行\""}]"#)
        ] {
            let path=dir.join(format!("fixture.{ext}"));
            fs::write(&path,data).unwrap();
            let mut data=read_export(&path).unwrap();
            assert_eq!(data.chains[0].versions[0].text.as_ref(),"你好,\r\n\"第二行\"");
            assert_eq!(data.chains,read_export(&path).unwrap().chains);
            assert_eq!(protect_new(&mut data.chains,&Settings::default(),std::iter::empty(),"文件导入/归档"),1);
            assert!(data.chains[0].pinned);
            fs::remove_file(path).unwrap();
        }
        fs::remove_dir(dir).unwrap();
    }
}
