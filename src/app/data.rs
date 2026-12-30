use super::{dialog::Form, *};
use global_undo::{
    backend::{
        archives::{self, ArchivePreview, BackupProtection, RestoreMode},
        library::{self, LibraryChange, TextImport, IMPORT_GROUP},
        maintenance,
    },
    settings::Settings,
};
use std::{fs, process::Command as Process, thread};
use zeroize::Zeroizing;

type Result<T> = std::result::Result<T, String>;
enum Ready {
    Wrote(ArchivePreview),
    Checked(ArchivePreview, u64, Option<u64>),
    Restore(ArchivePreview, PathBuf, BackupProtection, [u8; 32]),
    Import(TextImport),
    Scheduled(Option<ArchivePreview>),
}
#[derive(Default)]
pub(super) struct LibraryUi {
    job: Option<mpsc::Receiver<Result<Ready>>>,
    restore: Option<mpsc::Receiver<Result<ArchivePreview>>>,
    next_auto: Option<Instant>,
    status: Option<&'static str>,
    recent: Option<(String, Instant)>,
}
impl LibraryUi {
    pub(super) fn status(&self) -> Option<&str> {
        self.status.or_else(|| {
            self.recent
                .as_ref()
                .filter(|(_, t)| t.elapsed() < Duration::from_secs(5))
                .map(|(s, _)| s.as_str())
        })
    }
}

fn archive_summary(p: &ArchivePreview) -> String {
    format!(
        "{} 条记录 · {} 个版本 · {} 条收藏\r\n{} 张图片 · {} 个分类 · {}",
        p.chains,
        p.snapshots,
        p.favorites,
        p.images,
        p.categories,
        if p.includes_settings {
            "包含设置"
        } else {
            "仅含选中内容"
        }
    )
}
fn library_size(dir: &Path) -> u64 {
    [
        "records.dat",
        "settings.json",
        "vault.dat",
        "vault.dropbox",
        "vault.key",
        "vault.revocations.json",
    ]
    .into_iter()
    .filter_map(|p| dir.join(p).metadata().ok())
    .map(|m| m.len())
    .sum::<u64>()
        + fs::read_dir(dir.join("images"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|f| f.metadata().ok())
            .filter(|m| m.is_file())
            .map(|m| m.len())
            .sum::<u64>()
}

impl App {
    pub(super) fn library_busy(&self) -> bool {
        self.library.job.is_some() || self.library.restore.is_some()
    }
    fn work_on_library(
        &mut self,
        title: Option<&'static str>,
        job: impl FnOnce(Arc<SharedState>) -> Result<Ready> + Send + 'static,
    ) -> Result<()> {
        if self.library_busy() {
            return Err("请等待当前数据操作结束".into());
        }
        let state = self.backend.state.clone();
        let signals = self.backend.signals.clone();
        let (tx, rx) = mpsc::channel();
        thread::Builder::new()
            .name("GlobalUndo Data".into())
            .spawn(move || {
                let result = job(state);
                let _ = tx.send(result);
                signals.wake_ui();
            })
            .map_err(|e| e.to_string())?;
        self.library.job = Some(rx);
        self.library.status = title;
        Ok(())
    }

    pub(super) fn poll_library(&mut self) {
        if let Err(e) = self.process_library() {
            self.library.status = None;
            self.action_error(&e);
        }
    }
    fn process_library(&mut self) -> Result<()> {
        if let Some(rx) = &self.library.restore {
            let result = match rx.try_recv() {
                Ok(r) => r,
                Err(mpsc::TryRecvError::Empty) => return Ok(()),
                Err(_) => Err("数据恢复线程意外结束，重启后将检查恢复状态".into()),
            };
            self.library.restore = None;
            self.library.status = None;
            let preview = result?;
            self.scrub_sensitive_ui(true);
            let (locked, configured, settings) = {
                let s = self.backend.state.lock().unwrap();
                (s.locked, s.vault_configured, s.settings.clone())
            };
            self.state.locked = locked;
            self.state.vault_configured = configured;
            self.state.app_filter.clear();
            self.state.fav_category.clear();
            self.state.query.clear();
            if let Some(h) = &self.host {
                h.sync_edit_text(EditKind::Search, "", true);
            }
            self.clipboards.names = settings.clipboard_process_keys();
            self.apply_preferences();
            self.reset_and_refresh();
            self.archive_feedback(preview, "恢复完成");
        }
        if let Some(rx) = &self.library.job {
            let result = match rx.try_recv() {
                Ok(r) => r,
                Err(mpsc::TryRecvError::Empty) => return Ok(()),
                Err(_) => Err("后台数据操作未完成，请重试".into()),
            };
            self.library.job = None;
            self.library.status = None;
            match result? {
                Ready::Wrote(p) => self.archive_feedback(p, "已验证备份"),
                Ready::Scheduled(Some(p)) => {
                    if let Some(w) = p.warning {
                        self.action_error(&w);
                    }
                }
                Ready::Scheduled(None) => {}
                Ready::Checked(p, bytes, before) => {
                    let mut f = Form::new("数据库检查", "关闭");
                    f.cancel_label("");
                    f.note(&archive_summary(&p), 2);
                    let mib = bytes as f64 / 1048576.;
                    let size = if let Some(old) = before {
                        format!(
                            "整理前 {:.2} MiB · 整理后 {mib:.2} MiB",
                            old as f64 / 1048576.
                        )
                    } else {
                        format!("记录、图片及设置合计 {mib:.2} MiB")
                    };
                    f.note(&size, 1);
                    let dir = self.backend.state.lock().unwrap().dir.clone();
                    f.text("当前数据库目录", &dir.to_string_lossy(), 3, true);
                    f.note(
                        "记录和引用的图片已读回核验。占用量不含备份、临时文件与诊断日志。",
                        2,
                    );
                    f.show(self)?;
                }
                Ready::Restore(p, path, protection, digest) => {
                    self.preview_restore(p, path, protection, digest)?
                }
                Ready::Import(data) => self.preview_import(data)?,
            }
        }
        if !self.demo
            && !self.headless
            && !self.library_busy()
            && self.library.next_auto.is_none_or(|t| Instant::now() >= t)
        {
            self.library.next_auto = Some(Instant::now() + Duration::from_secs(60));
            let configured = {
                let s = self.backend.state.lock().unwrap();
                s.settings.backup_days > 0 && !s.locked
            };
            if configured {
                self.work_on_library(None, |state| {
                    maintenance::run_if_due(&state)
                        .map(Ready::Scheduled)
                        .map_err(|e| format!("自动备份失败：{e}"))
                })?;
            }
        }
        Ok(())
    }
    fn archive_feedback(&mut self, p: ArchivePreview, detail: &str) {
        if let Some(message) = p.warning {
            self.action_error(&message);
        } else {
            self.library.recent = Some((format!("{detail} · {} 条记录", p.chains), Instant::now()));
        }
    }
    fn submit_library(&mut self, change: LibraryChange) {
        let (tx, rx) = mpsc::channel();
        self.library.restore = Some(rx);
        self.library.status = Some("正在备份当前库并恢复…");
        self.backend
            .command(Command::Library(Box::new(library::Request {
                change,
                done: tx,
            })));
    }
    fn preview_restore(
        &mut self,
        p: ArchivePreview,
        path: PathBuf,
        protection: BackupProtection,
        digest: [u8; 32],
    ) -> Result<()> {
        let mut f = Form::new("从备份恢复", "继续");
        f.note(
            &format!(
                "备份于 {}",
                ranking::local(p.created_at).format("%Y-%m-%d %H:%M:%S")
            ),
            1,
        );
        f.note(&archive_summary(&p), 2);
        let merge = p.supports_merge
            && (!p.vault_configured || self.backend.state.lock().unwrap().vault_configured);
        let choice = if merge && p.includes_settings {
            Some(f.choice(
                "恢复方式",
                &[
                    "合并，保留现有记录与设置",
                    "完整替换，用备份中的记录与设置恢复",
                ],
                0,
            ))
        } else {
            f.note(
                if merge {
                    "选中内容将合并到当前库。"
                } else {
                    "整库恢复后需使用来源保险库的主密码解锁。"
                },
                2,
            );
            None
        };
        f.note("恢复时，过期或超出上限的新记录会收入「备份/归档」收藏。", 2);
        f.note("操作前的完整备份保存在当前库的 restore-backups 目录。", 2);
        if !f.show(self)? {
            return Ok(());
        }
        let mode = if !merge || choice.is_some_and(|id| f.number(id) == 1) {
            let mut confirm = Form::new("完整替换数据库", "确认替换");
            confirm.cancel_first();
            confirm.note("将替换历史、收藏、图片和常规设置。保留本机开机启动和自动备份设置。当前库会先备份，验证失败时停止操作。",3);
            if !confirm.show(self)? {
                return Ok(());
            }
            RestoreMode::ReplaceAndArchive
        } else {
            RestoreMode::Merge
        };
        self.submit_library(LibraryChange::Restore {
            path,
            protection,
            mode,
            digest,
        });
        Ok(())
    }
    fn preview_import(&mut self, mut data: TextImport) -> Result<()> {
        let n = {
            let s = self.backend.state.lock().unwrap();
            library::prepare_import(&mut data, &s)
        };
        let empty = data.chains.is_empty();
        let mut f = Form::new("导入预览", if empty { "关闭" } else { "合并导入" });
        f.note(
            &format!(
                "可导入 {} 条文字记录，已跳过 {} 条空白或重复记录。",
                data.chains.len(),
                data.skipped
            ),
            2,
        );
        if n > 0 {
            f.note(
                &format!(
                    "{n} 条较早或超出条数上限的记录将收入「{IMPORT_GROUP}」收藏，保留原时间。"
                ),
                2,
            );
        }
        if !data.warnings.is_empty() {
            f.text("读取说明", &data.warnings.join("\r\n"), 4, true);
        }
        if empty {
            f.cancel_label("");
            f.note("没有新的可导入内容，数据库未修改。", 1);
            f.show(self)?;
            return Ok(());
        }
        f.note("导入前会备份当前库。已有记录和手工编辑将保留。", 2);
        if f.show(self)? {
            self.submit_library(LibraryChange::Import(data));
        }
        Ok(())
    }

    fn create_backup(&mut self, selected: Option<Vec<String>>) -> Result<()> {
        let vault = self.backend.state.lock().unwrap().vault_configured;
        let require_password = selected.is_some() && vault;
        let mut f = Form::new(
            if selected.is_some() {
                "导出选中记录"
            } else {
                "立即备份"
            },
            "选择文件…",
        );
        if let Some(ids) = selected.as_ref() {
            f.note(
                &format!(
                    "导出 {} 个原始版本及引用图片。合并预览会包含组成它的原文，不含程序设置。",
                    ids.len()
                ),
                3,
            );
        } else {
            f.note(
                "完整保存历史版本、图片、收藏、分类与设置。备份不会复制到系统剪贴板。",
                2,
            );
        }
        if require_password {
            f.note("从主密码库单独导出时，必须设置独立的备份密码。", 2);
        } else {
            f.note(
                "留空时仅限本机 Windows 账户恢复。需要换机或重装系统时，请设置独立备份密码。",
                2,
            );
        }
        let first = f.password("备份密码");
        let second = f.password("再次输入备份密码");
        if vault {
            f.note(
                "密码备份可用备份密码读取内容。恢复原保险库时仍需原主密码。",
                2,
            );
        }
        if !f.show(self)? {
            return Ok(());
        }
        if f.value(first) != f.value(second) {
            return Err("两次输入的备份密码不一致".into());
        }
        let protection = if f.value(first).is_empty() {
            if require_password {
                return Err("请输入独立的备份密码".into());
            }
            BackupProtection::Windows
        } else {
            BackupProtection::Password(Zeroizing::new(f.value(first).to_owned()))
        };
        let h = self.main_hwnd();
        let Some(path) = self.run_modal(|| export::backup_destination(h, selected.is_some()))
        else {
            return Ok(());
        };
        self.work_on_library(Some("正在备份并核验…"), move |s| {
            archives::create(&s, &path, &protection, selected.as_deref()).map(Ready::Wrote)
        })
    }

    fn open_import(&mut self, kind: &str) -> Result<()> {
        let filter = match kind {
            "data_restore" => "全局撤销加密备份 (*.gubak)\0*.gubak\0",
            _ => "全局撤销记录 (*.json, *.csv, *.txt)\0*.json;*.csv;*.txt\0",
        };
        let h = self.main_hwnd();
        let Some(path) = self.run_modal(|| export::choose_input(h, filter)) else {
            return Ok(());
        };
        if kind == "data_restore" {
            let protection = if archives::portable(&path)? {
                let mut f = Form::new("打开加密备份", "预览");
                let pass = f.password("备份密码");
                if !f.show(self)? {
                    return Ok(());
                }
                BackupProtection::Password(Zeroizing::new(f.value(pass).into()))
            } else {
                BackupProtection::Windows
            };
            self.work_on_library(Some("正在验证备份…"), move |_| {
                let digest = library::fingerprint(&path)?;
                let p = archives::inspect(&path, &protection)?;
                Ok(Ready::Restore(p, path, protection, digest))
            })
        } else {
            self.work_on_library(Some("正在读取导入文件…"), move |_| {
                library::read_export(&path).map(Ready::Import)
            })
        }
    }

    pub(super) fn set_preferences(&mut self, mut settings: Settings) -> Result<()> {
        settings.normalize();
        let mut s = self.backend.state.lock().unwrap();
        settings.save(&s.dir)?;
        s.settings = settings;
        Ok(())
    }

    fn backup_schedule(&mut self, mut settings: Settings, dir: &Path) -> Result<()> {
        let mut f = Form::new("自动备份", "保存");
        let interval = f.choice(
            "备份频率",
            &["关闭", "每天", "每周"],
            match settings.backup_days {
                1 => 1,
                7 => 2,
                _ => 0,
            },
        );
        let count = f.input(
            "保留最近几份（1 至 365）",
            &settings.backup_keep.to_string(),
        );
        f.text(
            "自动备份目录",
            &maintenance::backup_folder(dir, &settings).to_string_lossy(),
            3,
            true,
        );
        let custom = f.check("保存时选择新的备份位置，可选移动硬盘或 NAS", false);
        f.note(
            "使用当前 Windows 账户保护。票夹锁定时推迟至解锁，手动备份与恢复前备份不参与轮换。",
            2,
        );
        if !f.show(self)? {
            return Ok(());
        }
        settings.backup_keep = f
            .value(count)
            .trim()
            .parse()
            .ok()
            .filter(|n| (1..=365).contains(n))
            .ok_or("保留份数应为 1 至 365")?;
        settings.backup_days = [0, 1, 7][f.number(interval)];
        if f.checked(custom) {
            let h = self.main_hwnd();
            let Some(folder) =
                self.run_modal(|| export::choose_folder(h, "选择自动备份的存放位置"))?
            else {
                return Ok(());
            };
            settings.backup_dir = folder.to_string_lossy().into_owned();
        }
        self.set_preferences(settings)?;
        self.library.next_auto = None;
        Ok(())
    }
    pub(super) fn data_action(&mut self, key: &str) -> Result<()> {
        if self.library_busy() {
            return Err("请等待当前数据操作结束".into());
        }
        let (dir, settings, locked) = {
            let s = self.backend.state.lock().unwrap();
            (s.dir.clone(), s.settings.clone(), s.locked)
        };
        if locked || self.state.locking {
            return Err("请先解锁票夹".into());
        }
        match key {
            "data_backup" => self.create_backup(None),
            "data_selected" => self.create_backup(Some(self.selected_version_ids())),
            "data_restore" | "data_import" => self.open_import(key),
            "data_schedule" => self.backup_schedule(settings, &dir),
            "data_folder" | "data_before" => {
                let path = if key == "data_before" {
                    dir.join("restore-backups")
                } else {
                    maintenance::backup_folder(&dir, &settings)
                };
                fs::create_dir_all(&path).map_err(|e| e.to_string())?;
                Process::new("explorer.exe")
                    .arg(path)
                    .spawn()
                    .map_err(|e| e.to_string())?;
                Ok(())
            }
            "data_location" => {
                if self.demo
                    || std::env::args().any(|a| a == "--data-dir" || a == "--verify-process")
                {
                    return Err("临时数据目录不支持迁移正式库".into());
                }
                if let Some(path) = maintenance::pending_location(&dir)? {
                    let mut pending = Form::new("已安排数据库迁移", "取消迁移");
                    pending.cancel_first();
                    pending.cancel_label("保留安排");
                    pending.text("下次启动的迁移目标", &path.to_string_lossy(), 3, true);
                    pending.note(
                        "取消后继续使用当前目录。已复制的文件会保留，可重新选择空目录。",
                        2,
                    );
                    if pending.show(self)? {
                        maintenance::cancel_relocation(&dir)?;
                    }
                    return Ok(());
                }
                let h = self.main_hwnd();
                let Some(path) =
                    self.run_modal(|| export::choose_folder(h, "选择空文件夹作为数据库新位置"))?
                else {
                    return Ok(());
                };
                let mut f = Form::new("迁移数据库", "下次启动迁移");
                f.text("当前目录", &dir.to_string_lossy(), 2, true);
                f.text("新目录", &path.to_string_lossy(), 2, true);
                f.note(
                    "下次正常启动时复制并核验最新数据，验证通过后切换。原目录保留为迁移前副本。",
                    3,
                );
                f.cancel_first();
                if f.show(self)? {
                    maintenance::relocate_on_restart(&dir, &path)?;
                }
                Ok(())
            }
            "data_check" | "data_compact" => {
                let compact = key == "data_compact";
                self.work_on_library(Some("正在核验记录与图片…"), move |s| {
                    let before = compact.then(|| library_size(&dir));
                    let p = if compact {
                        archives::compact_library(&s)?
                    } else {
                        archives::check_library(&s)?
                    };
                    Ok(Ready::Checked(p, library_size(&dir), before))
                })
            }
            "data_export" => self.export(),
            "data_diag" => self.export_diagnostics(),
            _ => Err("没有找到此数据操作".into()),
        }
    }
}
