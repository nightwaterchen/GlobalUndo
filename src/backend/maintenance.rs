//! Local library location, version snapshots and persistent backup scheduling.
mod installation;
pub use installation::resolve_installation;

use super::{archives, SharedState};
use crate::{core, settings::Settings};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
};

const LIBRARY_ID: &str = ".globalundo-library-id";
const VERSION: &str = "storage-version.json";
const SCHEDULE: &str = "auto-backup-state.json";
const UPGRADE_BACKUPS: &str = "upgrade-backups";
const MANIFEST: &str = "manifest.json";

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

#[derive(Serialize, Deserialize)]
struct Location {
    active: PathBuf,
    id: String,
    pending: Option<Pending>,
    expected_data: bool,
    #[serde(default)]
    known_empty: bool,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Pending {
    path: PathBuf,
    id: String,
    #[serde(default)]
    fallback_digest: Option<String>,
}

fn pointer(default: &Path) -> Result<PathBuf, String> {
    let name = default.file_name().ok_or("默认资料库目录无效")?;
    let mut name = name.to_os_string();
    name.push(".location.json");
    Ok(default.with_file_name(name))
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, String> {
    if !path.try_exists().map_err(err)? {
        return Ok(None);
    }
    if !ensure_ordinary(path)?.is_file() {
        return Err("本地维护配置不是普通文件".into());
    }
    serde_json::from_slice(&fs::read(path).map_err(err)?)
        .map(Some)
        .map_err(|_| format!("本地维护配置损坏：{}", path.display()))
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)
        .map_err(err)?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(err)
}

fn atomic_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let temp = path.with_file_name(format!(".maintenance-{}", core::id()));
    let result = (|| {
        write_new(&temp, &serde_json::to_vec(value).map_err(err)?)?;
        core::store::replace_file(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

fn real_directory(path: &Path) -> Result<PathBuf, String> {
    if !path.is_dir() {
        return Err(format!("资料库目录不可用：{}", path.display()));
    }
    fs::canonicalize(path).map_err(err)
}

fn identify(dir: &Path, expected: &str) -> Result<(), String> {
    ensure_ordinary(&dir.join(LIBRARY_ID))?;
    let actual = fs::read_to_string(dir.join(LIBRARY_ID))
        .map_err(|_| format!("未找到资料库标识，请检查磁盘与路径：{}", dir.display()))?;
    if actual != expected {
        return Err(format!(
            "资料库标识不匹配，请检查磁盘与路径：{}",
            dir.display()
        ));
    }
    Ok(())
}

fn identified_location(loc: &Location) -> Result<PathBuf, String> {
    if !valid_id(&loc.id) {
        return Err("资料库位置标识损坏".into());
    }
    let active = real_directory(&loc.active)?;
    if active != loc.active {
        return Err("资料库路径已变化，已停止打开".into());
    }
    identify(&active, &loc.id)?;
    Ok(active)
}

fn active_location(loc: &Location) -> Result<PathBuf, String> {
    let active = identified_location(loc)?;
    if loc.expected_data && !primary_exists(&active) {
        return Err("资料库主文件缺失，已停止打开，原有位置仍被保留".into());
    }
    Ok(active)
}

fn primary_exists(dir: &Path) -> bool {
    dir.join("records.dat").is_file() || dir.join("vault.key").is_file()
}

fn empty(dir: &Path) -> Result<bool, String> {
    Ok(fs::read_dir(dir).map_err(err)?.next().is_none())
}

pub fn relocate_on_restart(active: &Path, target: &Path) -> Result<(), String> {
    schedule_relocation(&Settings::directory()?, active, target)
}

pub fn pending_location(active: &Path) -> Result<Option<PathBuf>, String> {
    pending_for(&Settings::directory()?, active)
}

pub fn cancel_relocation(active: &Path) -> Result<(), String> {
    cancel_for(&Settings::directory()?, active)
}

fn matching_location(default: &Path, active: &Path) -> Result<Option<Location>, String> {
    let active = real_directory(active)?;
    let location = read_json::<Location>(&pointer(default)?)?;
    let expected = match &location {
        Some(loc) => active_location(loc)?,
        None => real_directory(default)?,
    };
    if active != expected {
        return Err("当前会话资料库与默认位置配置不一致".into());
    }
    Ok(location)
}

fn pending_for(default: &Path, active: &Path) -> Result<Option<PathBuf>, String> {
    Ok(matching_location(default, active)?.and_then(|loc| loc.pending.map(|pending| pending.path)))
}

fn cancel_for(default: &Path, active: &Path) -> Result<(), String> {
    if let Some(mut loc) = matching_location(default, active)? {
        if loc.pending.take().is_some() {
            if primary_exists(&loc.active) {
                loc.expected_data = true;
                loc.known_empty = false;
            }
            atomic_json(&pointer(default)?, &loc)?;
        }
    }
    Ok(())
}

fn schedule_relocation(default: &Path, active: &Path, target: &Path) -> Result<(), String> {
    let path = pointer(default)?;
    let active = real_directory(active)?;
    let target = real_directory(target)?;
    if active.starts_with(&target) || target.starts_with(&active) {
        return Err("请选择与当前资料库互不包含的独立空目录".into());
    }
    if !empty(&target)? {
        return Err("请选择空目录，已保留目标中的原有文件".into());
    }
    let mut location = match read_json::<Location>(&path)? {
        Some(loc) => {
            if active_location(&loc)? != active {
                return Err("当前会话资料库与默认位置配置不一致".into());
            }
            loc
        }
        None => {
            if real_directory(default)? != active {
                return Err("指定数据目录的会话不能修改全局资料库位置".into());
            }
            let id_file = active.join(LIBRARY_ID);
            let id = if id_file.try_exists().map_err(err)? {
                let id = fs::read_to_string(&id_file).map_err(err)?;
                if !valid_id(&id) {
                    return Err("资料库标识损坏".into());
                }
                id
            } else {
                let id = core::id();
                write_new(&id_file, id.as_bytes())?;
                id
            };
            let expected_data = primary_exists(&active);
            Location {
                active,
                id,
                pending: None,
                expected_data,
                known_empty: !expected_data,
            }
        }
    };
    location.pending = Some(Pending {
        path: target,
        id: core::id(),
        fallback_digest: None,
    });
    atomic_json(&path, &location)
}

fn valid_id(id: &str) -> bool {
    id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Called after the global instance lock. An unavailable custom location never
/// falls through to the first-start path or creates an empty replacement library.
pub fn startup_directory(default: &Path) -> Result<PathBuf, String> {
    let path = pointer(default)?;
    let Some(mut location) = read_json::<Location>(&path)? else {
        return Ok(default.to_owned());
    };
    let active = identified_location(&location)?;
    // Ordinary startup will perform these checks in Backend::start. Relocation
    // and a missing primary require recovery before any location decision.
    if location.pending.is_some() || !primary_exists(&active) {
        archives::recover_interrupted(&active)?;
        super::recover_or_validate_storage(&active)?;
    }
    if !location.expected_data && primary_exists(&active) {
        location.expected_data = true;
        location.known_empty = false;
        atomic_json(&path, &location)?;
    }
    active_location(&location)?;
    let Some(pending) = location.pending.take() else {
        if !location.expected_data {
            if !location.known_empty || !empty_library_inventory(&inventory(&active, true)?) {
                return Err("资料库主文件缺失，无法确认旧库完整性，已停止打开".into());
            }
            create_empty_log(&active.join("records.dat"))?;
            location.expected_data = true;
            location.known_empty = false;
            atomic_json(&path, &location)?;
        }
        return Ok(active);
    };
    if !valid_id(&pending.id) {
        return Err("资料库迁移标识损坏".into());
    }
    let target = real_directory(&pending.path)?;
    if target != pending.path || active.starts_with(&target) || target.starts_with(&active) {
        return Err("资料库迁移目录已变化，已保留原库".into());
    }
    let source = inventory(&active, true)?;
    let source_empty = !primary_exists(&active);
    if source_empty && (!location.known_empty || !empty_library_inventory(&source)) {
        return Err("原资料库主文件缺失，无法确认其为空库，已停止迁移".into());
    }
    if let Some(old) = &pending.fallback_digest {
        if *old != inventory_digest(&source)? && !empty(&target)? {
            return Err(
                "原资料库在上次迁移未完成后已有变化，旧目标副本必须保留，请取消后另选空目录".into(),
            );
        }
    }
    if !target.join(LIBRARY_ID).try_exists().map_err(err)? {
        if !empty(&target)? {
            return Err("迁移目标已有其他文件，已保留原库".into());
        }
        write_new(&target.join(LIBRARY_ID), pending.id.as_bytes())?;
    }
    identify(&target, &pending.id)?;
    let staging = target.join(format!(".relocating-{}", pending.id));
    let mut expected = source.clone();
    let target_log = target.join("records.dat");
    if source_empty && target_log.try_exists().map_err(err)? {
        expected.insert(PathBuf::from("records.dat"), digest_file(&target_log)?);
    }
    verify_target_names(&target, &expected, &staging)?;
    if !staging.try_exists().map_err(err)? {
        fs::create_dir(&staging).map_err(err)?;
    }
    ensure_ordinary(&staging)?;
    let result = (|| {
        if source_empty
            && target_log.try_exists().map_err(err)?
            && !checked_log(&target, &staging)?.chains.is_empty()
        {
            return Err("空库迁移目标含有其他记录，已保留原库和目标副本".into());
        }
        for (relative, digest) in &source {
            let dest = target.join(relative);
            if dest.try_exists().map_err(err)? {
                if digest_file(&dest)? != *digest {
                    return Err("迁移目标已有不同内容，已保留源库和已复制文件".into());
                }
                continue;
            }
            let parent = dest.parent().ok_or("迁移文件路径无效")?;
            make_parents(&target, parent)?;
            let temp = staging.join(core::id());
            copy_verified(&active.join(relative), &temp, digest)?;
            archives::move_new(&temp, &dest)?;
        }
        if source_empty && !target_log.try_exists().map_err(err)? {
            let staged_log = staging.join(format!("empty-{}.dat", core::id()));
            create_empty_log(&staged_log)?;
            archives::move_new(&staged_log, &target_log)?;
            expected.insert(PathBuf::from("records.dat"), digest_file(&target_log)?);
        }
        let after = inventory(&active, true)?;
        if after != source || inventory(&target, true)? != expected {
            return Err("迁移前后资料库文件校验不一致，已保留原库".into());
        }
        verify_target_names(&target, &expected, &staging)?;
        validate_candidate(&target, &staging)?;
        // No copy is ever removed from the source. A verified pointer commit is
        // the only action that changes the effective application data directory.
        atomic_json(
            &path,
            &Location {
                active: target.clone(),
                id: pending.id.clone(),
                pending: None,
                expected_data: true,
                known_empty: false,
            },
        )
    })();
    result?;
    let _ = fs::remove_dir_all(staging);
    Ok(target)
}

/// Only an uncommitted relocation may fall back to its verified authoritative
/// source. A changed or missing committed location remains a startup failure.
pub fn resolve_startup(default: &Path) -> Result<(PathBuf, Option<String>), String> {
    let path = pointer(default)?;
    let prior = read_json::<Location>(&path)?;
    let failure = match startup_directory(default) {
        Ok(active) => return Ok((active, None)),
        Err(failure) => failure,
    };
    let Some(prior) = prior else {
        return Err(failure);
    };
    let Some(pending) = prior.pending.as_ref().filter(|p| valid_id(&p.id)) else {
        return Err(failure);
    };
    let unchanged = |loc: &Location| {
        loc.active == prior.active && loc.id == prior.id && loc.pending.as_ref() == Some(pending)
    };
    let Some(latest) = read_json::<Location>(&path)?.filter(unchanged) else {
        return Err(failure);
    };
    let active = identified_location(&latest)?;
    let mut source = verify_source(&active, &latest)
        .map_err(|e| format!("{failure}；原资料库未通过核验：{e}"))?;
    // Read the durable pointer again after verifying the source. If the
    // relocation was committed meanwhile, never resume the old copy.
    let Some(mut latest) = read_json::<Location>(&path)?.filter(unchanged) else {
        return Err(failure);
    };
    active_location(&latest)?;
    let mut changed = false;
    if !latest.expected_data && !primary_exists(&active) {
        create_empty_log(&active.join("records.dat"))?;
        source = inventory(&active, true)?;
        latest.expected_data = true;
        latest.known_empty = false;
        changed = true;
    }
    let pending = latest.pending.as_mut().unwrap();
    if pending.fallback_digest.is_none() {
        pending.fallback_digest = Some(inventory_digest(&source)?);
        changed = true;
    }
    if changed {
        atomic_json(&path, &latest)?;
    }
    Ok((active, Some(format!("迁移未完成：{failure}。已核实并继续使用原资料库。可在数据管理的迁移数据库中取消排队或另选空目录，原库和目标副本均会保留。"))))
}

fn verify_source(active: &Path, location: &Location) -> Result<Inventory, String> {
    archives::recover_interrupted(active)?;
    super::recover_or_validate_storage(active)?;
    active_location(location)?;
    let before = inventory(active, true)?;
    if !primary_exists(active) && (!location.known_empty || !empty_library_inventory(&before)) {
        return Err("主文件缺失，无法确认原资料库为空库".into());
    }
    Settings::load(active, false)?;
    let staging = active.join(format!(".relocation-check-{}", core::id()));
    fs::create_dir(&staging).map_err(err)?;
    let result = validate_candidate(active, &staging);
    let cleanup = fs::remove_dir_all(&staging).map_err(err);
    result?;
    cleanup?;
    if inventory(active, true)? != before {
        return Err("核验期间原资料库内容发生变化".into());
    }
    Ok(before)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct FileDigest {
    bytes: u64,
    sha256: String,
}

type Inventory = BTreeMap<PathBuf, FileDigest>;

fn inventory_digest(files: &Inventory) -> Result<String, String> {
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(files).map_err(err)?)
    ))
}

fn empty_library_inventory(files: &Inventory) -> bool {
    files
        .keys()
        .all(|p| matches!(p.to_str(), Some("settings.json" | VERSION | SCHEDULE)))
}

fn create_empty_log(path: &Path) -> Result<(), String> {
    if path.try_exists().map_err(err)? {
        return Err("空日志目标已存在，已保留该文件".into());
    }
    let mut store = core::store::Store::open(path)?;
    store.mark_rewrite();
    store.flush()?;
    let readback = core::store::Store::open(path)?;
    if readback.was_repaired() || !readback.chains.is_empty() {
        return Err("空日志读回核验失败".into());
    }
    Ok(())
}

fn ensure_ordinary(path: &Path) -> Result<fs::Metadata, String> {
    let m = fs::symlink_metadata(path).map_err(err)?;
    if m.file_attributes() & 0x400 != 0 {
        return Err(format!("资料库含重解析点，已停止复制：{}", path.display()));
    }
    Ok(m)
}

fn digest_file(path: &Path) -> Result<FileDigest, String> {
    if !ensure_ordinary(path)?.is_file() {
        return Err("资料库文件类型无效".into());
    }
    let mut file = fs::File::open(path).map_err(err)?;
    let mut buffer = [0u8; 64 * 1024];
    let mut hash = Sha256::new();
    let mut bytes = 0u64;
    loop {
        let count = file.read(&mut buffer).map_err(err)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
        bytes += count as u64;
    }
    Ok(FileDigest {
        bytes,
        sha256: format!("{:x}", hash.finalize()),
    })
}

fn collect(
    root: &Path,
    relative: &Path,
    files: &mut Inventory,
    image_only: bool,
) -> Result<(), String> {
    let path = root.join(relative);
    let meta = ensure_ordinary(&path)?;
    if meta.is_dir() {
        for entry in fs::read_dir(path).map_err(err)? {
            let child = relative.join(entry.map_err(err)?.file_name());
            let encrypted_image = child
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("bin"))
                || child.file_name().is_some_and(|name| {
                    name.to_string_lossy()
                        .split_once(".tmp-")
                        .is_some_and(|(hash, token)| {
                            hash.len() == 64
                                && hash.bytes().all(|b| b.is_ascii_hexdigit())
                                && valid_id(token)
                        })
                });
            if image_only && !encrypted_image {
                // Only existing encrypted image sidecars are part of the store.
                continue;
            }
            collect(root, &child, files, image_only)?;
        }
    } else if meta.is_file() {
        files.insert(relative.to_owned(), digest_file(&path)?);
    } else {
        return Err("资料库含非普通文件".into());
    }
    Ok(())
}

/// Explicit allowlist excludes telemetry, clipboard temporary content and other
/// arbitrary documents. Corrupt and interrupted encrypted log copies are retained.
fn inventory(dir: &Path, relocating: bool) -> Result<Inventory, String> {
    let mut files = Inventory::new();
    for entry in fs::read_dir(dir).map_err(err)? {
        let entry = entry.map_err(err)?;
        let name = entry.file_name();
        let text = name.to_string_lossy().to_ascii_lowercase();
        let core_file = matches!(
            text.as_str(),
            "records.dat"
                | "settings.json"
                | "vault.key"
                | "vault.dat"
                | "vault.dropbox"
                | "vault.revocations.json"
        ) || text.starts_with("records.dat.corrupt-")
            || text.starts_with("records.tmp-")
            || text.starts_with("vault.dat.tmp-")
            || text.starts_with("vault.key.tmp-")
            || text.starts_with("vault.revocations.json.tmp-");
        if core_file
            || text == "images"
            || relocating
                && matches!(
                    text.as_str(),
                    VERSION | SCHEDULE | UPGRADE_BACKUPS | "restore-backups" | "backups"
                )
        {
            if core_file && !ensure_ordinary(&entry.path())?.is_file() {
                return Err("资料库原文件类型异常".into());
            }
            collect(dir, Path::new(&name), &mut files, text == "images")?;
        }
    }
    Ok(files)
}

fn validate_candidate(target: &Path, staging: &Path) -> Result<(), String> {
    super::recover_or_validate_storage(target)?;
    core::vault::load_pending_revocations(target)?;
    if core::vault::PasswordVault::is_configured(target) {
        core::vault::PasswordVault::open_locked(target, 0)?;
        core::vault::validate_db_structure(&target.join("vault.dat"))?;
        validate_locked_images(target)?;
        let dropbox = target.join("vault.dropbox");
        if dropbox.try_exists().map_err(err)? {
            let data = fs::read(dropbox).map_err(err)?;
            let mut frames = data.as_slice();
            while !frames.is_empty() {
                let (size, rest) = frames.split_at_checked(4).ok_or("锁定信箱末尾不完整")?;
                let size = i32::from_le_bytes(size.try_into().unwrap());
                if size < 61 {
                    return Err("锁定信箱记录不完整".into());
                }
                frames = rest.get(size as usize..).ok_or("锁定信箱记录被截断")?;
            }
        }
    } else if target.join("records.dat").is_file() {
        let store = checked_log(target, staging)?;
        let hashes: std::collections::HashSet<_> = store
            .chains
            .values()
            .flat_map(|c| &c.versions)
            .filter_map(|s| s.image.as_ref())
            .map(|im| im.sha256.as_str())
            .collect();
        for hash in hashes {
            let bytes = zeroize::Zeroizing::new(core::image_store::load(target, hash, None)?);
            if !format!("{:x}", Sha256::digest(&*bytes)).eq_ignore_ascii_case(hash) {
                return Err("迁移候选图片校验失败，已保留原库".into());
            }
        }
    }
    Ok(())
}

fn validate_locked_images(dir: &Path) -> Result<(), String> {
    use core::image_store::{DEK_MAGIC, DPAPI_MAGIC, DROP_MAGIC};
    let images = core::image_store::images_dir(dir);
    if !images.try_exists().map_err(err)? {
        return Ok(());
    }
    for entry in fs::read_dir(images).map_err(err)? {
        let file = entry.map_err(err)?.path();
        if !file
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("bin"))
        {
            continue;
        }
        let length = ensure_ordinary(&file)?.len();
        let mut reader = fs::File::open(&file).map_err(err)?;
        let mut header = [0; 12];
        reader.read_exact(&mut header).map_err(err)?;
        let valid = match &header[..8] {
            magic if magic == DEK_MAGIC => length >= 36,
            magic if magic == DROP_MAGIC => length >= 68,
            magic if magic == DPAPI_MAGIC => {
                let wrapped = u64::from(u32::from_le_bytes(header[8..].try_into().unwrap()));
                (1..=65_536).contains(&wrapped) && length >= 40 + wrapped
            }
            _ => false,
        };
        if !valid {
            return Err("保险库图片密文结构损坏，已保留原库".into());
        }
    }
    Ok(())
}

fn checked_log(dir: &Path, staging: &Path) -> Result<core::store::Store, String> {
    // Store::open may repair damaged logs. Verify a second encrypted copy
    // instead, leaving both the source and proposed live library untouched.
    let checked = staging.join(format!("verify-{}", core::id()));
    let original = dir.join("records.dat");
    copy_verified(&original, &checked, &digest_file(&original)?)?;
    let store = core::store::Store::open(&checked)?;
    if store.was_repaired() {
        return Err("资料库日志存在损坏，已保留原库".into());
    }
    Ok(store)
}

fn make_parents(root: &Path, target: &Path) -> Result<(), String> {
    let mut current = root.to_owned();
    for component in target.strip_prefix(root).map_err(err)?.components() {
        current.push(component);
        if !current.try_exists().map_err(err)? {
            fs::create_dir(&current).map_err(err)?;
        }
        if !ensure_ordinary(&current)?.is_dir() {
            return Err("迁移目标父目录无效".into());
        }
    }
    Ok(())
}

fn copy_verified(source: &Path, target: &Path, expected: &FileDigest) -> Result<(), String> {
    ensure_ordinary(source)?;
    let mut src = fs::File::open(source).map_err(err)?;
    let mut dest = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(target)
        .map_err(err)?;
    std::io::copy(&mut src, &mut dest).map_err(err)?;
    dest.sync_all().map_err(err)?;
    drop(dest);
    if digest_file(target)? != *expected || digest_file(source)? != *expected {
        return Err("资料库文件复制后 SHA-256 校验不一致".into());
    }
    Ok(())
}

fn verify_target_names(target: &Path, expected: &Inventory, staging: &Path) -> Result<(), String> {
    fn walk(
        target: &Path,
        current: &Path,
        expected: &Inventory,
        staging: &Path,
    ) -> Result<(), String> {
        for entry in fs::read_dir(current).map_err(err)? {
            let path = entry.map_err(err)?.path();
            if path == staging || path == target.join(LIBRARY_ID) {
                continue;
            }
            let relative = path.strip_prefix(target).map_err(err)?;
            let meta = ensure_ordinary(&path)?;
            if meta.is_dir() && expected.keys().any(|p| p.starts_with(relative)) {
                walk(target, &path, expected, staging)?;
            } else if !(meta.is_file() && expected.contains_key(relative)) {
                return Err("迁移目标出现不属于本资料库的文件，已保留原有内容".into());
            }
        }
        Ok(())
    }
    walk(target, target, expected, staging)
}

#[derive(Serialize, Deserialize)]
struct VersionMarker {
    version: String,
}

#[derive(Serialize, Deserialize)]
struct UpgradeManifest {
    before_version: String,
    target_version: String,
    files: Inventory,
}

/// These snapshots contain the application's original encrypted logs and sidecars
/// (including still-locked vault objects), plus the existing settings/metadata.
/// The version marker is advanced only after every destination byte is checked.
pub fn protect_upgrade(dir: &Path) -> Result<(), String> {
    let version = env!("CARGO_PKG_VERSION");
    fs::create_dir_all(dir).map_err(err)?;
    let marker = dir.join(VERSION);
    let previous = read_json::<VersionMarker>(&marker)?
        .map(|m| m.version)
        .unwrap_or_else(|| "legacy".into());
    if previous == version {
        return Ok(());
    }
    if dir.join("vault.transition").exists() || dir.join("archive.transition").exists() {
        return Err("资料库恢复尚未完成，无法创建升级快照".into());
    }
    let files = inventory(dir, false)?;
    if !files.is_empty() {
        let parent = dir.join(UPGRADE_BACKUPS);
        fs::create_dir_all(&parent).map_err(err)?;
        ensure_ordinary(&parent)?;
        let mut target = parent.join(format!("before-{version}"));
        if target.try_exists().map_err(err)? {
            // Retry after a crash between a successful snapshot and marker commit.
            let matches = ensure_ordinary(&target).is_ok_and(|m| m.is_dir())
                && read_json::<UpgradeManifest>(&target.join(MANIFEST))
                    .ok()
                    .flatten()
                    .is_some_and(|m| {
                        m.target_version == version
                            && m.before_version == previous
                            && m.files == files
                    })
                && files.iter().all(|(p, hash)| {
                    digest_file(&target.join(p)).is_ok_and(|actual| actual == *hash)
                });
            if matches {
                return atomic_json(
                    &marker,
                    &VersionMarker {
                        version: version.into(),
                    },
                );
            }
            target = parent.join(format!("before-{version}-{}", core::id()));
        }
        let stage = parent.join(format!(".snapshot-{}", core::id()));
        fs::create_dir(&stage).map_err(err)?;
        let result = (|| {
            for (relative, digest) in &files {
                let dst = stage.join(relative);
                make_parents(&stage, dst.parent().ok_or("升级快照路径无效")?)?;
                copy_verified(&dir.join(relative), &dst, digest)?;
            }
            if inventory(dir, false)? != files {
                return Err("创建升级快照时原资料库发生变化".into());
            }
            let manifest = UpgradeManifest {
                before_version: previous,
                target_version: version.into(),
                files,
            };
            write_new(
                &stage.join(MANIFEST),
                &serde_json::to_vec(&manifest).map_err(err)?,
            )?;
            archives::move_new(&stage, &target)
        })();
        if result.is_err() {
            let _ = fs::remove_dir_all(stage);
        }
        result?;
    }
    atomic_json(
        &marker,
        &VersionMarker {
            version: version.into(),
        },
    )
}

pub fn backup_folder(dir: &Path, settings: &Settings) -> PathBuf {
    if settings.backup_dir.trim().is_empty() {
        return dir.join("backups");
    }
    // Separate every library even when several select the same external root.
    // The canonical root uses its complete path, including the drive or share.
    let dir = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_owned());
    let id = format!(
        "{:x}",
        Sha256::digest(dir.to_string_lossy().to_lowercase().as_bytes())
    );
    PathBuf::from(&settings.backup_dir).join(format!("GlobalUndo-{}", &id[..24]))
}

#[derive(Serialize, Deserialize)]
struct Schedule {
    folder: PathBuf,
    last_success: i64,
}

fn most_recent_backup(folder: &Path) -> Result<Option<i64>, String> {
    if !folder.try_exists().map_err(err)? {
        return Ok(None);
    }
    let mut candidates = Vec::new();
    for entry in fs::read_dir(folder).map_err(err)? {
        let entry = entry.map_err(err)?;
        if archives::is_automatic_file(&entry)? {
            candidates.push(entry.path());
        }
    }
    candidates.sort_unstable_by(|a, b| b.cmp(a));
    Ok(candidates.into_iter().find_map(|path| {
        archives::inspect(&path, &archives::BackupProtection::Windows)
            .ok()
            .map(|p| p.created_at)
    }))
}

pub fn run_if_due(state: &Arc<SharedState>) -> Result<Option<archives::ArchivePreview>, String> {
    let (dir, settings) = {
        let s = state.lock().map_err(err)?;
        if s.demo || s.locked || !matches!(s.settings.backup_days, 1 | 7) {
            return Ok(None);
        }
        (s.dir.clone(), s.settings.clone())
    };
    let folder = backup_folder(&dir, &settings);
    let marker = dir.join(SCHEDULE);
    let period = i64::from(settings.backup_days) * 86_400 * core::TICKS_PER_SEC;
    let now = core::now();
    let previous = read_json::<Schedule>(&marker)
        .ok()
        .flatten()
        .filter(|m| m.folder == folder)
        .map(|m| m.last_success);
    if previous.is_some_and(|last| now.saturating_sub(last) < period) {
        return Ok(None);
    }
    // Recover the exact success time from a verified archive if the process was
    // interrupted after writing it but before recording the scheduler marker.
    if let Some(last) = most_recent_backup(&folder)? {
        if now.saturating_sub(last) < period {
            atomic_json(
                &marker,
                &Schedule {
                    folder,
                    last_success: last,
                },
            )?;
            return Ok(None);
        }
    }
    let result = archives::auto_backup(state, &folder, settings.backup_keep)?;
    atomic_json(
        &marker,
        &Schedule {
            folder,
            last_success: result.created_at,
        },
    )?;
    Ok(Some(result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::archives::tests::{record, Fixture};

    struct TestDir(PathBuf);
    impl TestDir {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("globalundo-maintenance-test-{}", core::id()));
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
    fn installation_fresh_uses_exe_parent_without_creating_a_user_profile() {
        let exe = std::env::current_exe().unwrap();
        let actual = Settings::directory().unwrap();
        assert_eq!(actual, exe.parent().unwrap().join("Data"));
        let root = TestDir::new();
        let old = root.0.join("GlobalUndo-Rust");
        let data = root.0.join("Data");
        assert_eq!(
            resolve_installation(&data, Some(&old)).unwrap(),
            (data.clone(), None)
        );
        assert!(empty(&data).unwrap() && !old.exists());
        fs::remove_dir(&data).unwrap();
        fs::write(&data, b"occupied").unwrap();
        assert!(resolve_installation(&data, Some(&old)).is_err());
        assert_eq!(fs::read(&data).unwrap(), b"occupied");
        assert!(!old.exists());
    }

    #[test]
    fn installation_upgrades_only_once_and_preserves_history_images_and_backups() {
        let root = TestDir::new();
        let old = root.0.join("GlobalUndo-Rust");
        let data = root.0.join("Data");
        fs::create_dir(&old).unwrap();
        fs::create_dir(&data).unwrap();
        let mut store = core::store::Store::open(old.join("records.dat")).unwrap();
        let image = b"isolated migration image";
        let hash = format!("{:x}", Sha256::digest(image));
        let mut item = record("upgrade", "first history");
        item.versions[0].image = Some(core::ImageMeta {
            sha256: hash.clone(),
            ..Default::default()
        });
        core::image_store::save_dpapi(&old, &hash, image).unwrap();
        store.upsert(item.clone());
        store.flush().unwrap();
        Settings {
            backup_keep: 18,
            ..Default::default()
        }
        .save(&old)
        .unwrap();
        for sub in ["backups", "upgrade-backups", "restore-backups"] {
            fs::create_dir(old.join(sub)).unwrap();
            fs::write(old.join(sub).join("prior.gubak"), b"archived").unwrap();
        }
        fs::write(old.join("globalundo.log"), b"do not import diagnostics").unwrap();
        let before = inventory(&old, true).unwrap();
        assert_eq!(
            resolve_installation(&data, Some(&old)).unwrap(),
            (data.clone(), None)
        );
        assert_eq!(before, inventory(&old, true).unwrap());
        assert_eq!(before, inventory(&data, true).unwrap());
        assert!(!data.join("globalundo.log").exists());
        assert!(!pointer(&data).unwrap().exists());
        assert_eq!(Settings::load(&data, false).unwrap().backup_keep, 18);
        assert_eq!(core::image_store::load(&data, &hash, None).unwrap(), image);
        let mut local = core::store::Store::open(data.join("records.dat")).unwrap();
        assert_eq!(*local.chains.get("upgrade").unwrap().as_ref(), item);
        local.upsert(record("new", "after upgrade"));
        local.flush().unwrap();
        fs::write(old.join("archive.transition"), b"old invalid marker").unwrap();
        assert_eq!(resolve_installation(&data, Some(&old)).unwrap().0, data);
        assert_eq!(
            core::store::Store::open(data.join("records.dat"))
                .unwrap()
                .chains
                .len(),
            2
        );
    }

    #[test]
    fn installation_honors_the_previous_relocation_and_keeps_the_pointer_local() {
        let root = TestDir::new();
        let old = root.0.join("GlobalUndo-Rust");
        let data = root.0.join("Data");
        let chosen = root.0.join("chosen");
        fs::create_dir(&old).unwrap();
        fs::create_dir(&chosen).unwrap();
        create_empty_log(&old.join("records.dat")).unwrap();
        schedule_relocation(&old, &old, &chosen).unwrap();
        let active = startup_directory(&old).unwrap();
        let prev = pointer(&old).unwrap();
        let saved = fs::read(&prev).unwrap();
        assert_eq!(resolve_installation(&data, Some(&old)).unwrap().0, active);
        assert!(!data.exists());
        assert_eq!(fs::read(&prev).unwrap(), saved);
        assert!(root.0.join("Data.location.json").exists());
        fs::remove_file(&prev).unwrap();
        assert_eq!(resolve_installation(&data, None).unwrap().0, active);
        fs::remove_file(active.join("records.dat")).unwrap();
        assert!(resolve_installation(&data, Some(&old)).is_err());
        assert!(!data.exists());
    }

    #[test]
    fn installation_never_opens_a_partial_previous_library_as_empty() {
        let root = TestDir::new();
        let old = root.0.join("GlobalUndo-Rust");
        let data = root.0.join("Data");
        fs::create_dir(&old).unwrap();
        fs::write(old.join("vault.transition"), b"incomplete").unwrap();
        assert!(resolve_installation(&data, Some(&old)).is_err());
        fs::remove_file(old.join("vault.transition")).unwrap();
        fs::write(old.join("records.dat"), b"incomplete encrypted log").unwrap();
        let before = inventory(&old, true).unwrap();
        assert!(resolve_installation(&data, Some(&old)).is_err());
        assert_eq!(before, inventory(&old, true).unwrap());
        assert!(!data.exists());
        assert_eq!(fs::read_dir(root.0.as_path()).unwrap().count(), 1);
    }

    #[test]
    fn installation_copies_locked_mail_with_its_vault_and_reopens_with_same_password() {
        let root = TestDir::new();
        let old = root.0.join("GlobalUndo-Rust");
        let data = root.0.join("Data");
        fs::create_dir(&old).unwrap();
        let mut vault = core::vault::PasswordVault::create(
            &old,
            "fixture",
            [record("saved", "before lock")],
            core::vault::KdfParams {
                m_cost_kib: 64,
                t_cost: 1,
                p_cost: 1,
            },
            0,
            0,
        )
        .unwrap();
        vault.lock().unwrap();
        vault
            .queue_locked(&record("pending", "during lock"))
            .unwrap();
        vault.flush_pending().unwrap();
        let old_files = inventory(&old, true).unwrap();
        resolve_installation(&data, Some(&old)).unwrap();
        assert_eq!(inventory(&data, true).unwrap(), old_files);
        let mut reopened = core::vault::PasswordVault::open_locked(&data, 0).unwrap();
        reopened.unlock("fixture", 0).unwrap();
        assert_eq!(reopened.chains.len(), 2);
        assert_eq!(inventory(&old, true).unwrap(), old_files);
    }

    #[test]
    fn relocation_preserves_source_and_refuses_missing_or_replaced_destination() {
        let root = TestDir::new();
        let source = root.0.join("original");
        let target = root.0.join("new-location");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&target).unwrap();
        let mut store = core::store::Store::open(source.join("records.dat")).unwrap();
        let mut item = record("move", "isolated move draft");
        let image = b"isolated move picture";
        let hash = format!("{:x}", Sha256::digest(image));
        item.versions[0].image = Some(core::ImageMeta {
            sha256: hash.clone(),
            ..Default::default()
        });
        core::image_store::save_dpapi(&source, &hash, image).unwrap();
        store.upsert(item.clone());
        store.flush().unwrap();
        Settings::default().save(&source).unwrap();
        fs::write(
            source.join("globalundo.log"),
            b"isolated log that must stay behind",
        )
        .unwrap();
        let old = inventory(&source, true).unwrap();
        schedule_relocation(&source, &source, &target).unwrap();
        assert!(!target.join("records.dat").is_file());
        let active = startup_directory(&source).unwrap();
        assert_eq!(active, fs::canonicalize(&target).unwrap());
        assert_eq!(inventory(&source, true).unwrap(), old);
        assert_eq!(inventory(&target, true).unwrap(), old);
        assert!(!target.join("globalundo.log").exists());
        assert_eq!(
            core::store::Store::open(target.join("records.dat"))
                .unwrap()
                .chains["move"]
                .as_ref(),
            &item
        );
        assert_eq!(
            core::image_store::load(&target, &hash, None).unwrap(),
            image
        );
        assert_eq!(startup_directory(&source).unwrap(), active);
        // The retained original is not an empty relocation target. Moving to
        // another empty location retains both earlier copies and new captures.
        assert!(schedule_relocation(&source, &target, &source).is_err());
        let mut current = core::store::Store::open(target.join("records.dat")).unwrap();
        current.upsert(record("after", "isolated after first relocation"));
        current.flush().unwrap();
        let target_old = inventory(&target, true).unwrap();
        let third = root.0.join("third");
        fs::create_dir(&third).unwrap();
        schedule_relocation(&source, &target, &third).unwrap();
        assert_eq!(
            startup_directory(&source).unwrap(),
            fs::canonicalize(&third).unwrap()
        );
        assert_eq!(inventory(&third, true).unwrap(), target_old);
        assert_eq!(inventory(&target, true).unwrap(), target_old);
        fs::rename(&third, root.0.join("disconnected")).unwrap();
        assert!(startup_directory(&source).is_err());
        fs::create_dir(&third).unwrap();
        assert!(startup_directory(&source).is_err());
        assert!(empty(&third).unwrap());
        assert_eq!(inventory(&source, true).unwrap(), old);
    }

    #[test]
    fn relocation_retries_partially_copied_target_without_overwriting_sources() {
        let root = TestDir::new();
        let source = root.0.join("source");
        let target = root.0.join("target");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&target).unwrap();
        Settings::default().save(&source).unwrap();
        fs::write(target.join("unrelated.txt"), b"keep existing").unwrap();
        assert!(schedule_relocation(&source, &source, &target).is_err());
        fs::remove_file(target.join("unrelated.txt")).unwrap();
        schedule_relocation(&source, &source, &target).unwrap();
        let location = read_json::<Location>(&pointer(&source).unwrap())
            .unwrap()
            .unwrap();
        let pending = location.pending.unwrap();
        write_new(&target.join(LIBRARY_ID), pending.id.as_bytes()).unwrap();
        fs::copy(source.join("settings.json"), target.join("settings.json")).unwrap();
        let active = startup_directory(&source).unwrap();
        assert_eq!(active, fs::canonicalize(&target).unwrap());
        assert_eq!(
            fs::read(source.join("settings.json")).unwrap(),
            fs::read(target.join("settings.json")).unwrap()
        );
        let pointer = read_json::<Location>(&pointer(&source).unwrap())
            .unwrap()
            .unwrap();
        assert!(pointer.expected_data);
        assert!(core::store::Store::open(target.join("records.dat"))
            .unwrap()
            .chains
            .is_empty());
        fs::remove_file(target.join("records.dat")).unwrap();
        assert!(resolve_startup(&source).is_err());
    }

    #[test]
    fn pending_offline_target_falls_back_to_verified_source_and_cancel_preserves_files() {
        let root = TestDir::new();
        let source = root.0.join("source");
        let target = root.0.join("target");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&target).unwrap();
        let mut store = core::store::Store::open(source.join("records.dat")).unwrap();
        store.upsert(record("old", "isolated draft"));
        store.flush().unwrap();
        Settings::default().save(&source).unwrap();
        schedule_relocation(&source, &source, &target).unwrap();
        let pending = read_json::<Location>(&pointer(&source).unwrap())
            .unwrap()
            .unwrap()
            .pending
            .unwrap();
        fs::write(target.join(LIBRARY_ID), pending.id).unwrap();
        fs::copy(source.join("settings.json"), target.join("settings.json")).unwrap();
        let offline = root.0.join("offline");
        fs::rename(&target, &offline).unwrap();
        assert!(startup_directory(&source).is_err());
        let (path, warning) = resolve_startup(&source).unwrap();
        assert_eq!(path, fs::canonicalize(&source).unwrap());
        assert!(warning.unwrap().contains("迁移未完成"));
        let pointer_file = pointer(&source).unwrap();
        let baseline = read_json::<Location>(&pointer_file)
            .unwrap()
            .unwrap()
            .pending
            .unwrap()
            .fallback_digest
            .unwrap();
        assert_eq!(pending_for(&source, &source).unwrap(), Some(pending.path));

        // New captures are authoritative in the original library. Even when
        // previously copied settings are identical, the old target is kept.
        store.upsert(record("new", "isolated after fallback"));
        store.flush().unwrap();
        fs::rename(&offline, &target).unwrap();
        let error = startup_directory(&source).unwrap_err();
        assert!(error.contains("原资料库在上次迁移未完成后已有变化"));
        assert!(target.join("settings.json").exists());
        assert!(!target.join("records.dat").exists());
        assert!(resolve_startup(&source)
            .unwrap()
            .1
            .unwrap()
            .contains("另选空目录"));
        assert_eq!(
            read_json::<Location>(&pointer_file)
                .unwrap()
                .unwrap()
                .pending
                .unwrap()
                .fallback_digest
                .unwrap(),
            baseline
        );
        cancel_for(&source, &source).unwrap();
        assert!(pending_for(&source, &source).unwrap().is_none());
        assert!(target.join("settings.json").exists());
        let (path, warning) = resolve_startup(&source).unwrap();
        assert_eq!(path, fs::canonicalize(&source).unwrap());
        assert!(warning.is_none());
        let fresh = root.0.join("fresh");
        fs::create_dir(&fresh).unwrap();
        schedule_relocation(&source, &source, &fresh).unwrap();
        assert_eq!(
            resolve_startup(&source).unwrap().0,
            fs::canonicalize(&fresh).unwrap()
        );
        assert_eq!(
            core::store::Store::open(fresh.join("records.dat"))
                .unwrap()
                .chains
                .len(),
            2
        );
    }

    #[test]
    fn fallback_refuses_corrupt_source_and_changed_committed_identity() {
        let root = TestDir::new();
        let source = root.0.join("source");
        let target = root.0.join("target");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&target).unwrap();
        let mut store = core::store::Store::open(source.join("records.dat")).unwrap();
        store.upsert(record("old", "isolated draft"));
        store.flush().unwrap();
        let original = fs::read(source.join("records.dat")).unwrap();
        schedule_relocation(&source, &source, &target).unwrap();
        fs::remove_dir(&target).unwrap();
        fs::write(source.join("records.dat"), &original[..original.len() - 1]).unwrap();
        assert!(resolve_startup(&source).is_err());
        assert_eq!(
            fs::read(source.join("records.dat")).unwrap(),
            &original[..original.len() - 1]
        );
        fs::write(source.join("records.dat"), &original).unwrap();
        fs::create_dir(&target).unwrap();
        resolve_startup(&source).unwrap();
        fs::write(target.join(LIBRARY_ID), "wrong-library-id").unwrap();
        assert!(resolve_startup(&source).is_err());
        assert_eq!(fs::read(source.join("records.dat")).unwrap(), original);
    }

    #[test]
    fn target_conflict_keeps_original_running_and_missing_source_never_falls_back() {
        let root = TestDir::new();
        let source = root.0.join("source");
        let target = root.0.join("target");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&target).unwrap();
        let mut store = core::store::Store::open(source.join("records.dat")).unwrap();
        store.upsert(record("one", "isolated draft"));
        store.flush().unwrap();
        schedule_relocation(&source, &source, &target).unwrap();
        let foreign = target.join("foreign.txt");
        fs::write(&foreign, b"target user file").unwrap();
        let (path, warning) = resolve_startup(&source).unwrap();
        assert_eq!(path, fs::canonicalize(&source).unwrap());
        assert!(warning.unwrap().contains("迁移未完成"));
        assert_eq!(fs::read(&foreign).unwrap(), b"target user file");
        fs::remove_file(source.join("records.dat")).unwrap();
        assert!(resolve_startup(&source).is_err());
        assert!(!source.join("records.dat").exists());
        assert_eq!(fs::read(foreign).unwrap(), b"target user file");
    }

    #[test]
    fn locked_vault_fallback_checks_ciphertext_without_using_master_password() {
        let root = TestDir::new();
        let source = root.0.join("source");
        let target = root.0.join("target");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&target).unwrap();
        let image = b"isolated locked image payload";
        let hash = format!("{:x}", Sha256::digest(image));
        let mut chain = record("vault", "isolated locked text");
        chain.versions[0].image = Some(core::ImageMeta {
            sha256: hash.clone(),
            ..Default::default()
        });
        let mut vault = core::vault::PasswordVault::create(
            &source,
            "isolated master",
            [chain],
            core::vault::KdfParams {
                m_cost_kib: 64,
                t_cost: 1,
                p_cost: 1,
            },
            0,
            0,
        )
        .unwrap();
        vault.save_image(&hash, image).unwrap();
        vault.lock().unwrap();
        let database = fs::read(source.join("vault.dat")).unwrap();
        schedule_relocation(&source, &source, &target).unwrap();
        fs::remove_dir(&target).unwrap();
        assert!(resolve_startup(&source)
            .unwrap()
            .1
            .unwrap()
            .contains("迁移未完成"));
        assert_eq!(fs::read(source.join("vault.dat")).unwrap(), database);
        let image_path = core::image_store::image_path(&source, &hash).unwrap();
        fs::write(&image_path, b"broken ciphertext").unwrap();
        assert!(resolve_startup(&source).is_err());
        assert_eq!(fs::read(&image_path).unwrap(), b"broken ciphertext");
        assert_eq!(fs::read(source.join("vault.dat")).unwrap(), database);
    }

    #[test]
    fn old_pointer_with_existing_primary_is_upgraded_before_future_missing_file() {
        let root = TestDir::new();
        let dir = root.0.join("source");
        fs::create_dir(&dir).unwrap();
        let id = core::id();
        fs::write(dir.join(LIBRARY_ID), &id).unwrap();
        let mut store = core::store::Store::open(dir.join("records.dat")).unwrap();
        store.upsert(record("one", "isolated new record"));
        store.flush().unwrap();
        let file = pointer(&dir).unwrap();
        atomic_json(
            &file,
            &Location {
                active: fs::canonicalize(&dir).unwrap(),
                id,
                pending: None,
                expected_data: false,
                known_empty: false,
            },
        )
        .unwrap();
        assert!(resolve_startup(&dir).unwrap().1.is_none());
        assert!(read_json::<Location>(&file).unwrap().unwrap().expected_data);
        fs::remove_file(dir.join("records.dat")).unwrap();
        assert!(resolve_startup(&dir).is_err());
        assert!(!dir.join("records.dat").exists());
    }

    #[test]
    fn upgrade_snapshot_is_byte_verified_once_and_keeps_locked_mail_and_no_logs() {
        let fixture = Fixture::new(true);
        fixture.add(record("vault", "isolated old vault draft"));
        archives::check_library(&fixture.state).unwrap();
        {
            let mut state = fixture.state.lock().unwrap();
            let vault = state.vault.as_mut().unwrap();
            vault.lock().unwrap();
            vault
                .seal_to_dropbox(&record("sealed", "isolated locked capture"))
                .unwrap();
        }
        let dir = &fixture.dir;
        Settings::default().save(dir).unwrap();
        fs::write(dir.join("globalundo.log"), b"isolated excluded log").unwrap();
        fs::write(dir.join("globalundo.log.old"), b"isolated excluded log old").unwrap();
        protect_upgrade(dir).unwrap();
        let backup = dir
            .join(UPGRADE_BACKUPS)
            .join(format!("before-{}", env!("CARGO_PKG_VERSION")));
        let manifest = read_json::<UpgradeManifest>(&backup.join(MANIFEST))
            .unwrap()
            .unwrap();
        for name in ["vault.key", "vault.dat", "vault.dropbox", "settings.json"] {
            assert_eq!(
                fs::read(dir.join(name)).unwrap(),
                fs::read(backup.join(name)).unwrap()
            );
            assert_eq!(
                digest_file(&backup.join(name)).unwrap().sha256,
                manifest.files[Path::new(name)].sha256
            );
        }
        assert!(!backup.join("globalundo.log").exists());
        assert!(!backup.join("globalundo.log.old").exists());
        assert!(!backup.join("records.dat").exists());
        protect_upgrade(dir).unwrap();
        assert_eq!(fs::read_dir(dir.join(UPGRADE_BACKUPS)).unwrap().count(), 1);
        // Simulate a crash after copy but before setting the version marker.
        fs::remove_file(dir.join(VERSION)).unwrap();
        protect_upgrade(dir).unwrap();
        assert_eq!(fs::read_dir(dir.join(UPGRADE_BACKUPS)).unwrap().count(), 1);
        let readback = dir.join("readback");
        fs::create_dir(&readback).unwrap();
        for name in ["vault.key", "vault.dat", "vault.dropbox"] {
            fs::copy(backup.join(name), readback.join(name)).unwrap();
        }
        let mut vault = core::vault::PasswordVault::open_locked(&readback, 0).unwrap();
        vault.unlock("source master password", 0).unwrap();
        assert_eq!(vault.chains.len(), 2);
    }

    #[test]
    fn upgrade_snapshot_preserves_original_dpapi_log_and_never_overwrites_previous_copy() {
        let fixture = Fixture::new(false);
        fixture.add(record("one", "isolated upgrade before"));
        archives::check_library(&fixture.state).unwrap();
        let dir = &fixture.dir;
        protect_upgrade(dir).unwrap();
        let parent = dir.join(UPGRADE_BACKUPS);
        let first = parent.join(format!("before-{}", env!("CARGO_PKG_VERSION")));
        let original = fs::read(dir.join("records.dat")).unwrap();
        assert_eq!(fs::read(first.join("records.dat")).unwrap(), original);
        fixture.add(record("two", "isolated upgrade after"));
        archives::check_library(&fixture.state).unwrap();
        fs::remove_file(dir.join(VERSION)).unwrap();
        protect_upgrade(dir).unwrap();
        assert_eq!(fs::read(first.join("records.dat")).unwrap(), original);
        assert_eq!(fs::read_dir(parent).unwrap().count(), 2);
    }

    #[test]
    fn automatic_backup_does_not_repeat_on_restart_or_lost_schedule_marker() {
        let fixture = Fixture::new(false);
        fixture.add(record("daily", "isolated daily draft"));
        assert!(run_if_due(&fixture.state).unwrap().is_none());
        fixture.state.lock().unwrap().settings.backup_days = 1;
        assert!(run_if_due(&fixture.state).unwrap().is_some());
        assert!(run_if_due(&fixture.state).unwrap().is_none());
        fs::remove_file(fixture.dir.join(SCHEDULE)).unwrap();
        assert!(run_if_due(&fixture.state).unwrap().is_none());
        assert_eq!(
            fs::read_dir(fixture.dir.join("backups")).unwrap().count(),
            1
        );
        let settings = Settings {
            backup_dir: fixture.dir.join("external").to_string_lossy().into_owned(),
            ..Default::default()
        };
        assert_ne!(
            backup_folder(&fixture.dir.join("first"), &settings),
            backup_folder(&fixture.dir.join("second"), &settings)
        );
    }
}
