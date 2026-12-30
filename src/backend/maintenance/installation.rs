//! Ordinary installed and extracted copies both own a Data folder beside the exe.
use super::*;

/// Called only by the normal, single-instance startup path. An existing local
/// library or a user-chosen location takes priority over the old per-user default.
pub fn resolve_installation(
    default: &Path,
    previous: Option<&Path>,
) -> Result<(PathBuf, Option<String>), String> {
    let path = pointer(default)?;
    if !path.try_exists().map_err(err)? {
        let local = if default.try_exists().map_err(err)? {
            if !ensure_ordinary(default)?.is_dir() {
                return Err(format!("默认数据库路径不是文件夹：{}", default.display()));
            }
            !empty(default)?
        } else {
            false
        };
        if !local {
            if let Some(old) = previous {
                // Preserve deliberate relocations (including an outstanding
                // request) without updating the old program's location file.
                if let Some(loc) = read_json::<Location>(&pointer(old)?)? {
                    let active = identified_location(&loc)?;
                    if loc.pending.is_some() || old.canonicalize().ok().as_ref() != Some(&active) {
                        atomic_json(&path, &loc).map_err(|e| write_error(default, e))?;
                    } else {
                        active_location(&loc)?;
                        import_previous(&active, default)?;
                    }
                } else if old.try_exists().map_err(err)? {
                    import_previous(old, default)?;
                }
            }
        }
    }
    let (active, warning) = resolve_startup(default)?;
    // Never silently create a second database on the system drive if the
    // installation is in a protected folder (for example Program Files).
    fs::create_dir_all(&active).map_err(|e| write_error(&active, e))?;
    let probe = active.join(format!(".write-check-{}", core::id()));
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .map_err(|e| write_error(&active, e))?;
    drop(file);
    fs::remove_file(probe).map_err(|e| write_error(&active, e))?;
    Ok((active, warning))
}

fn write_error(dir: &Path, error: impl std::fmt::Display) -> String {
    format!("无法写入数据库目录 {}。请将程序放在有写入权限的目录，或使用 --data-dir 指定可写目录。{error}",dir.display())
}

/// Publish a complete, verified library at once. Copy only the same files as a
/// normal relocation. The old database, logs and backups stay in place.
fn import_previous(source: &Path, dest: &Path) -> Result<(), String> {
    if [
        "archive.transition",
        "vault.transition",
        ".legacy-import.json",
    ]
    .iter()
    .any(|marker| source.join(marker).exists())
        || !super::super::find_unmarked_staging_dirs(source)?.is_empty()
    {
        return Err("旧库有未完成的恢复或加密切换，请用旧版完成后重试。已保留原件。".into());
    }
    let files = inventory(source, true)?;
    if files.is_empty() {
        return Ok(());
    }
    if !primary_exists(source) && !empty_library_inventory(&files) {
        return Err("旧库缺少主文件，请先检查旧数据目录，未新建空库。".into());
    }
    let parent = dest.parent().ok_or("安装目录无效")?;
    let staging = parent.join(format!(".data-import-{}", core::id()));
    fs::create_dir(&staging).map_err(|e| write_error(dest, e))?;
    let result = (|| {
        for (relative, digest) in &files {
            let target = staging.join(relative);
            make_parents(&staging, target.parent().ok_or("迁移路径无效")?)?;
            copy_verified(&source.join(relative), &target, digest)?;
        }
        Settings::load(&staging, false)?;
        let check = staging.join(".check");
        fs::create_dir(&check).map_err(err)?;
        validate_candidate(&staging, &check)?;
        fs::remove_dir_all(check).map_err(err)?;
        if inventory(source, true)? != files || inventory(&staging, true)? != files {
            return Err("迁移时旧库内容发生变化，已保留原库。".into());
        }
        if dest.try_exists().map_err(err)? {
            // Only succeeds for an empty directory. Never replace existing data.
            fs::remove_dir(dest).map_err(|e| write_error(dest, e))?;
        }
        archives::move_new(&staging, dest)
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(staging);
    }
    result.map_err(|e| format!("无法将旧库迁入 {}，已保留原件。{e}", dest.display()))
}
