//! Local, authenticated backup and transactional library restore.
mod format;

use super::{flush_serialized, SharedState, State};
use crate::{
    core::{self, engine::Engine, image_store, store::Store, vault::PasswordVault, Chain},
    settings::Settings,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
};
use zeroize::Zeroizing;

pub enum BackupProtection {
    Windows,
    Password(Zeroizing<String>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestoreMode {
    Merge,
    /// Exact offline restoration, including retention metadata, for validation.
    Replace,
    /// User-visible replacement retains expired and over-limit history as favorites.
    ReplaceAndArchive,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArchivePreview {
    pub chains: usize,
    pub snapshots: usize,
    pub favorites: usize,
    pub images: usize,
    pub categories: usize,
    pub includes_settings: bool,
    pub vault_configured: bool,
    pub supports_merge: bool,
    pub created_at: i64,
    pub recovery_backup: Option<PathBuf>,
    pub warning: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    created_at: i64,
    settings: Option<Settings>,
    categories: Vec<String>,
    chains: Vec<Chain>,
    image_ids: Vec<String>,
    vault_configured: bool,
    native: Option<NativeCounts>,
}

#[derive(Clone, Serialize, Deserialize)]
struct NativeCounts {
    chains: usize,
    snapshots: usize,
    favorites: usize,
}

struct VaultSnapshot {
    key_file: Vec<u8>,
    database: Vec<u8>,
    dek: Option<Zeroizing<[u8; 32]>>,
}

struct Archive {
    manifest: Manifest,
    images: BTreeMap<String, Zeroizing<Vec<u8>>>,
    vault: Option<VaultSnapshot>,
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn references(chains: &[Chain]) -> BTreeSet<String> {
    chains
        .iter()
        .flat_map(|c| &c.versions)
        .filter_map(|v| v.image.as_ref())
        .filter(|im| !im.sha256.is_empty())
        .map(|im| im.sha256.clone())
        .collect()
}

fn valid_image(hash: &str, bytes: &[u8]) -> bool {
    hash.len() == 64
        && hash.bytes().all(|c| c.is_ascii_hexdigit())
        && format!("{:x}", Sha256::digest(bytes)).eq_ignore_ascii_case(hash)
}

impl Archive {
    fn preview(&self) -> ArchivePreview {
        let m = &self.manifest;
        ArchivePreview {
            chains: m.native.as_ref().map_or(m.chains.len(), |n| n.chains),
            snapshots: m.native.as_ref().map_or_else(
                || m.chains.iter().map(|c| c.versions.len()).sum(),
                |n| n.snapshots,
            ),
            favorites: m.native.as_ref().map_or_else(
                || m.chains.iter().filter(|c| c.pinned).count(),
                |n| n.favorites,
            ),
            images: self.images.len(),
            categories: m.categories.len(),
            includes_settings: m.settings.is_some(),
            vault_configured: self.vault.is_some(),
            supports_merge: m.native.is_none(),
            created_at: m.created_at,
            ..Default::default()
        }
    }

    fn validate(&self) -> Result<(), String> {
        if let Some(native) = &self.manifest.native {
            if !self.manifest.chains.is_empty()
                || !self.manifest.vault_configured
                || self.manifest.settings.is_none()
                || self.manifest.image_ids.iter().ne(self.images.keys())
                || native.favorites > native.chains
            {
                return Err("原生保险库备份清单无效".into());
            }
            let vault = self.vault.as_ref().ok_or("原生保险库备份缺少密钥")?;
            if vault.dek.is_some() {
                return Err("原生保险库不应包含解密密钥".into());
            }
            format::verify_native_vault(vault, native.chains)?;
            for (hash, encrypted) in &self.images {
                if hash.len() != 64
                    || !hash.bytes().all(|b| b.is_ascii_hexdigit())
                    || encrypted.len() < 36
                    || &encrypted[..8] != image_store::DEK_MAGIC
                {
                    return Err("原生保险库备份图片文件损坏".into());
                }
            }
            return Ok(());
        }
        let mut ids = HashSet::new();
        for chain in &self.manifest.chains {
            if chain.id.is_empty() || !ids.insert(&chain.id) {
                return Err("备份记录标识缺失或重复".into());
            }
            let mut versions = HashSet::new();
            for v in &chain.versions {
                if v.id.is_empty() || !versions.insert(&v.id) {
                    return Err("备份记录的历史版本标识缺失或重复".into());
                }
                if v.image.as_ref().is_some_and(|im| im.sha256.is_empty()) {
                    return Err("备份包含无有效引用的图片记录".into());
                }
                if let Some(formats) = &v.formats {
                    crate::platform::clipboard_image::validate_clip_formats(formats)?;
                }
            }
        }
        let refs = references(&self.manifest.chains);
        if refs.iter().ne(self.images.keys()) || refs.iter().ne(self.manifest.image_ids.iter()) {
            return Err("备份图片引用和文件清单不一致".into());
        }
        for (hash, image) in &self.images {
            if !valid_image(hash, image) {
                return Err("备份图片内容完整性校验失败".into());
            }
        }
        if self.manifest.vault_configured != self.vault.is_some() {
            return Err("备份主密码库清单不一致".into());
        }
        if let Some(vault) = &self.vault {
            if self.manifest.settings.is_none() {
                return Err("部分备份不应包含保险库密钥".into());
            }
            format::verify_vault(vault, &self.manifest.chains)?;
        }
        Ok(())
    }
}

// The storage lock keeps files stable. Read-only jobs release the UI/capture
// state lock immediately after cloning the immutable chain handles and keys.
fn with_ready<T>(
    state: &Arc<SharedState>,
    operation: impl FnOnce(super::StateGuard<'_>) -> Result<T, String>,
) -> Result<T, String> {
    let _storage = state
        .storage
        .lock()
        .map_err(|_| "存储锁已损坏".to_owned())?;
    {
        let s = state.lock().map_err(err)?;
        if s.demo || s.locked {
            return Err("请在非演示模式解锁票夹后操作数据".into());
        }
        recover_interrupted(&s.dir)?;
    }
    if !flush_serialized(state) {
        return Err("当前库尚有写盘、图片、撤回或清理失败，请修复后重试".into());
    }
    let mut s = state.lock().map_err(err)?;
    if s.locked
        || !s.pending_images.is_empty()
        || !s.pending_revocations.is_empty()
        || s.revocation_retry_pending
        || s.revocation_unpersisted
        || s.dir.join("vault.transition").exists()
        || !core::vault::load_pending_revocations(&s.dir)?.is_empty()
    {
        return Err("当前库仍有未处理数据或已锁定，请稍后重试".into());
    }
    let rev = s.engine.store.revision;
    let needs_save = s.engine.store.has_changes();
    let chains = s.engine.store.chains.clone();
    if let Some(vault) = &mut s.vault {
        if vault.is_locked() || !vault.unreadable_images.is_empty() {
            return Err("保险库尚有无法读取的图片或已锁定，请先完成恢复".into());
        }
        vault.flush_pending()?;
        match fs::metadata(vault.dir().join("vault.dropbox")) {
            Ok(m) if m.len() != 0 => {
                return Err("保险库仍有锁定时的待合并数据，请重新解锁后重试".into())
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(err(e)),
        }
        if needs_save {
            vault.chains = chains;
            vault.flush_unlocked()?;
            s.engine.store.acknowledge_snapshot(rev);
        }
    } else {
        if s.engine.store.was_repaired() {
            return Err("当前日志曾报告损坏，请先保留并核查恢复副本".into());
        }
        s.engine.store.flush()?;
    }
    operation(s)
}

fn sync_file(path: &Path) -> Result<(), String> {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|f| f.sync_all())
        .map_err(err)
}

struct SnapshotSource {
    dir: PathBuf,
    settings: Settings,
    chains: BTreeMap<String, Arc<Chain>>,
    dek: Option<Zeroizing<[u8; 32]>>,
    secret: Option<Zeroizing<[u8; 32]>>,
}
impl SnapshotSource {
    fn capture(s: &State) -> Result<Self, String> {
        let (dek, secret) = if let Some(v) = &s.vault {
            (
                Some(Zeroizing::new(*v.dek().ok_or("保险库已锁定")?)),
                v.secret_key_bytes(),
            )
        } else {
            (None, None)
        };
        Ok(Self {
            dir: s.dir.clone(),
            settings: s.settings.clone(),
            chains: s.engine.store.chains.clone(),
            dek,
            secret,
        })
    }
}
fn current_archive(s: &SnapshotSource, selected: Option<&[String]>) -> Result<Archive, String> {
    let mut chains: Vec<_> = s.chains.values().map(|c| (**c).clone()).collect();
    let mut categories = s.settings.favorite_categories.clone();
    let mut settings = Some(s.settings.clone());
    if let Some(ids) = selected {
        let ids: HashSet<_> = ids.iter().map(String::as_str).collect();
        if ids.is_empty() {
            return Err("请选择要导出的记录".into());
        }
        let mut found = HashSet::new();
        for c in &mut chains {
            c.versions.retain(|v| {
                let selected = ids.contains(v.id.as_str());
                if selected {
                    found.insert(v.id.clone());
                }
                selected
            });
            c.deletions.retain(|d| ids.contains(d.snapshot_id.as_str()));
        }
        if found.len() != ids.len() {
            return Err("部分选中的记录已经变化，请重新选择".into());
        }
        chains.retain(|c| !c.versions.is_empty());
        categories.retain(|name| chains.iter().any(|c| c.pinned && c.category == *name));
        settings = None;
    }
    let image_ids: Vec<_> = references(&chains).into_iter().collect();
    let mut images = BTreeMap::new();
    for hash in &image_ids {
        let bytes =
            image_store::load_or_unlock(&s.dir, hash, s.dek.as_deref(), s.secret.as_deref())
                .map_err(|_| "存在无法解密或缺失的历史图片，请修复后重试".to_owned())?;
        if !valid_image(hash, &bytes) {
            return Err("存在内容哈希不符的历史图片，请修复后重试".into());
        }
        images.insert(hash.clone(), Zeroizing::new(bytes));
    }
    let vault = if selected.is_none() {
        s.dek
            .as_ref()
            .map(|dek| -> Result<VaultSnapshot, String> {
                Ok(VaultSnapshot {
                    dek: Some(dek.clone()),
                    key_file: fs::read(s.dir.join("vault.key")).map_err(err)?,
                    database: fs::read(s.dir.join("vault.dat")).map_err(err)?,
                })
            })
            .transpose()?
    } else {
        None
    };
    let archive = Archive {
        manifest: Manifest {
            created_at: core::now(),
            settings,
            categories,
            chains,
            image_ids,
            vault_configured: vault.is_some(),
            native: None,
        },
        images,
        vault,
    };
    archive.validate()?;
    Ok(archive)
}

fn native_archive(s: &SnapshotSource, logical: &Archive) -> Result<Archive, String> {
    let vault = logical.vault.as_ref().ok_or("当前保险库不可用")?;
    let preview = logical.preview();
    let mut images = BTreeMap::new();
    for hash in &logical.manifest.image_ids {
        // Source image was authenticated and its plaintext hash verified when
        // constructing the logical snapshot. Retain its original vault ciphertext.
        let bytes = fs::read(image_store::image_path(&s.dir, hash)?).map_err(err)?;
        images.insert(hash.clone(), Zeroizing::new(bytes));
    }
    let archive = Archive {
        manifest: Manifest {
            created_at: logical.manifest.created_at,
            settings: logical.manifest.settings.clone(),
            categories: logical.manifest.categories.clone(),
            chains: Vec::new(),
            image_ids: logical.manifest.image_ids.clone(),
            vault_configured: true,
            native: Some(NativeCounts {
                chains: preview.chains,
                snapshots: preview.snapshots,
                favorites: preview.favorites,
            }),
        },
        images,
        vault: Some(VaultSnapshot {
            key_file: vault.key_file.clone(),
            database: vault.database.clone(),
            dek: None,
        }),
    };
    archive.validate()?;
    Ok(archive)
}

fn check_destination(dir: &Path, path: &Path) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = fs::canonicalize(parent).map_err(err)?;
    let root = fs::canonicalize(dir).map_err(err)?;
    if let Ok(relative) = parent.strip_prefix(root) {
        let name = path.file_name().ok_or("备份文件名无效")?.to_string_lossy();
        let name = name
            .split(':')
            .next()
            .unwrap_or_default()
            .trim_end_matches(['.', ' '])
            .to_ascii_lowercase();
        if relative.as_os_str().is_empty() {
            if MANAGED.contains(&name.as_str())
                || name == TRANSITION
                || name.starts_with("vault.")
                || name.starts_with("records.")
                || name.starts_with(".archive-")
            {
                return Err("备份不能覆盖资料库原件、密钥或恢复暂存文件".into());
            }
        } else if let Some(first) = relative.components().next() {
            let first = first.as_os_str().to_string_lossy().to_ascii_lowercase();
            if first == "images" || first.starts_with(".archive-") || first.starts_with(".vault-") {
                return Err("备份不能写入资料库内部图片或恢复暂存目录".into());
            }
        }
    }
    Ok(())
}

pub fn create(
    state: &Arc<SharedState>,
    path: &Path,
    protection: &BackupProtection,
    selected: Option<&[String]>,
) -> Result<ArchivePreview, String> {
    let dir = state.lock().map_err(err)?.dir.clone();
    check_destination(&dir, path)?;
    let archive = prepare_backup(state, protection, selected)?;
    // Encryption and destination I/O operate on a complete snapshot. Capture
    // and disk writes may continue during backup and readback verification.
    format::write_verified(path, protection, &archive, false)?;
    Ok(archive.preview())
}

fn prepare_backup(
    state: &Arc<SharedState>,
    protection: &BackupProtection,
    selected: Option<&[String]>,
) -> Result<Archive, String> {
    with_ready(state, |s| {
        if s.vault.is_some()
            && selected.is_some()
            && matches!(protection, BackupProtection::Windows)
        {
            return Err("主密码模式的选中记录导出需要独立备份密码".into());
        }
        let snapshot = SnapshotSource::capture(&s)?;
        drop(s);
        let archive = current_archive(&snapshot, selected)?;
        let archive = if snapshot.dek.is_some() && matches!(protection, BackupProtection::Windows) {
            native_archive(&snapshot, &archive)?
        } else {
            archive
        };
        Ok(archive)
    })
}

pub fn portable(path: &Path) -> Result<bool, String> {
    format::portable(path)
}

pub fn inspect(path: &Path, protection: &BackupProtection) -> Result<ArchivePreview, String> {
    Ok(format::read(path, protection)?.preview())
}

pub(super) fn is_automatic_file(entry: &fs::DirEntry) -> Result<bool, String> {
    let name = entry.file_name();
    let name = name.to_string_lossy();
    Ok(name.starts_with("auto-")
        && name.ends_with(".gubak")
        && entry.file_type().map_err(err)?.is_file()
        && format::is_automatic(&entry.path()))
}

pub fn auto_backup(
    state: &Arc<SharedState>,
    folder: &Path,
    keep: usize,
) -> Result<ArchivePreview, String> {
    fs::create_dir_all(folder).map_err(err)?;
    let name = format!(
        "auto-{}-{}.gubak",
        chrono::Local::now().format("%Y%m%d-%H%M%S%3f"),
        core::id()
    );
    let new_path = folder.join(name);
    let dir = state.lock().map_err(err)?.dir.clone();
    check_destination(&dir, &new_path)?;
    let archive = prepare_backup(state, &BackupProtection::Windows, None)?;
    format::write_verified(&new_path, &BackupProtection::Windows, &archive, true)?;
    let preview = archive.preview();
    drop(archive);
    let mut backups = Vec::new();
    for entry in fs::read_dir(folder).map_err(err)? {
        let entry = entry.map_err(err)?;
        if is_automatic_file(&entry)? {
            backups.push(entry.path());
        }
    }
    // Newest backup always survives even if the wall clock changed or two
    // backup names have the same timestamp.
    backups.retain(|p| p != &new_path);
    backups.sort_unstable_by(|a, b| b.cmp(a));
    let mut preview = preview;
    for old in backups.iter().skip(keep.max(1) - 1) {
        if fs::remove_file(old).is_err() {
            preview.warning = Some("新自动备份已验证，但部分旧备份无法清理".into());
        }
    }
    Ok(preview)
}

/// Preserve diverging versions of the same record, using stable IDs for versions
/// that conflict, so applying the same archive twice adds no further copies.
fn merge_chains(current: &[Chain], imported: Vec<Chain>) -> Vec<Chain> {
    let mut chains: BTreeMap<_, _> = current.iter().map(|c| (c.id.clone(), c.clone())).collect();
    for incoming in imported {
        let Some(existing) = chains.get_mut(&incoming.id) else {
            chains.insert(incoming.id.clone(), incoming);
            continue;
        };
        let newer = incoming.updated_at > existing.updated_at;
        let mut remap = BTreeMap::new();
        let mut additions = Vec::new();
        let mut first = None;
        for (index, mut version) in incoming.versions.into_iter().enumerate() {
            let original_id = version.id.clone();
            if existing.versions.iter().any(|v| v == &version) {
                if index == 0 {
                    first = Some(original_id);
                }
                continue;
            }
            if existing.versions.iter().any(|v| v.id == version.id) {
                let encoded =
                    Zeroizing::new(serde_json::to_vec(&version).expect("snapshot serialization"));
                version.id = format!("archive-{:x}", Sha256::digest(&*encoded));
                remap.insert(original_id, version.id.clone());
            }
            if index == 0 {
                first = Some(version.id.clone());
            }
            if !existing.versions.iter().any(|v| v.id == version.id) {
                additions.push(version);
            }
        }
        existing.versions.extend(additions);
        if newer {
            if let Some(index) =
                first.and_then(|id| existing.versions.iter().position(|v| v.id == id))
            {
                if index != 0 {
                    let latest = existing.versions.remove(index);
                    existing.versions.insert(0, latest);
                }
            }
        }
        for mut deletion in incoming.deletions {
            if let Some(id) = remap.get(&deletion.snapshot_id) {
                deletion.snapshot_id = id.clone();
            }
            if !existing.deletions.contains(&deletion) {
                if existing.deletions.iter().any(|d| d.id == deletion.id) {
                    let encoded = serde_json::to_vec(&deletion).expect("deletion serialization");
                    deletion.id = format!("archive-{:x}", Sha256::digest(encoded));
                }
                if !existing.deletions.contains(&deletion) {
                    existing.deletions.push(deletion);
                }
            }
        }
        if !existing.pinned && incoming.pinned {
            existing.category = incoming.category;
        }
        existing.pinned |= incoming.pinned;
        existing.use_count = existing.use_count.max(incoming.use_count);
        existing.last_used_at = existing.last_used_at.max(incoming.last_used_at);
        existing.updated_at = existing.updated_at.max(incoming.updated_at);
        existing.created_at = existing.created_at.min(incoming.created_at);
    }
    chains.into_values().collect()
}

fn append_categories(settings: &mut Settings, categories: &[String], chains: &[Chain]) {
    settings
        .favorite_categories
        .extend(categories.iter().cloned());
    settings.favorite_categories.extend(
        chains
            .iter()
            .filter(|c| c.pinned)
            .map(|c| c.category.clone()),
    );
    settings.normalize();
}

pub fn restore(
    state: &Arc<SharedState>,
    path: &Path,
    protection: &BackupProtection,
    mode: RestoreMode,
) -> Result<ArchivePreview, String> {
    let archive = format::read(path, protection)?;
    if mode != RestoreMode::Merge && archive.manifest.settings.is_none() {
        return Err("选中记录的备份只能合并导入".into());
    }
    if mode == RestoreMode::Merge && archive.manifest.native.is_some() {
        return Err("原生保险库备份只能整库恢复，恢复后需使用原主密码解锁".into());
    }
    with_ready(state, move |mut s| restore_archive(&mut s, archive, mode))
}

pub fn import_chains(
    state: &Arc<SharedState>,
    chains: Vec<Chain>,
    images: BTreeMap<String, Vec<u8>>,
    categories: Vec<String>,
) -> Result<ArchivePreview, String> {
    let archive = Archive {
        manifest: Manifest {
            created_at: core::now(),
            settings: None,
            categories,
            image_ids: images.keys().cloned().collect(),
            chains,
            vault_configured: false,
            native: None,
        },
        images: images
            .into_iter()
            .map(|(id, bytes)| (id, Zeroizing::new(bytes)))
            .collect(),
        vault: None,
    };
    archive.validate()?;
    with_ready(state, move |mut s| {
        restore_archive(&mut s, archive, RestoreMode::Merge)
    })
}

fn protect_replaced(chains: &mut [Chain], settings: &mut Settings) {
    if super::library::protect_new(chains, settings, std::iter::empty(), "备份/归档") > 0 {
        crate::settings::add_category_path(&mut settings.favorite_categories, "备份/归档");
    }
}
pub(super) fn protect_unlocked_restore(s: &mut State) {
    let mut chains: Vec<_> = s
        .engine
        .store
        .chains
        .values()
        .map(|c| (**c).clone())
        .collect();
    protect_replaced(&mut chains, &mut s.settings);
    for c in chains {
        if s.engine.store.chains[&c.id].pinned != c.pinned {
            s.engine.store.upsert(c);
        }
    }
}
fn restore_archive(
    s: &mut State,
    mut incoming: Archive,
    mode: RestoreMode,
) -> Result<ArchivePreview, String> {
    if s.vault.is_none() {
        if mode == RestoreMode::Merge && incoming.vault.is_some() {
            return Err(
                "此备份包含主密码保护的数据，请先为当前库启用主密码或完整恢复原保险库".into(),
            );
        }
        verify_normal_disk(&s.dir, &s.engine.store.chains)?;
    }
    let mut preview = incoming.preview();
    let snapshot = SnapshotSource::capture(s)?;
    let current = current_archive(&snapshot, None)?;
    let backup_dir = s.dir.join("restore-backups");
    fs::create_dir_all(&backup_dir).map_err(err)?;
    let backup = backup_dir.join(format!(
        "before-restore-{}-{}.gubak",
        chrono::Local::now().format("%Y%m%d-%H%M%S"),
        core::id()
    ));
    if s.vault.is_some() {
        format::write_verified(
            &backup,
            &BackupProtection::Windows,
            &native_archive(&snapshot, &current)?,
            false,
        )?;
    } else {
        format::write_verified(&backup, &BackupProtection::Windows, &current, false)?;
    }
    preview.recovery_backup = Some(backup);
    let mut settings = s.settings.clone();
    let native_count = incoming.manifest.native.as_ref().map(|n| n.chains);
    let (chains, images, source_vault) = match mode {
        RestoreMode::Merge => {
            super::library::protect_new(
                &mut incoming.manifest.chains,
                &settings,
                current.manifest.chains.iter(),
                "备份/归档",
            );
            let chains = merge_chains(&current.manifest.chains, incoming.manifest.chains);
            let mut images = current.images;
            images.append(&mut incoming.images);
            append_categories(&mut settings, &incoming.manifest.categories, &chains);
            (chains, images, None)
        }
        RestoreMode::Replace | RestoreMode::ReplaceAndArchive => {
            let mut restored = incoming
                .manifest
                .settings
                .take()
                .ok_or("完整备份缺少设置")?;
            restored.backup_dir = settings.backup_dir;
            restored.backup_days = settings.backup_days;
            restored.backup_keep = settings.backup_keep;
            restored.start_with_windows = settings.start_with_windows;
            settings = restored;
            settings.archive_on_unlock = false;
            if mode == RestoreMode::ReplaceAndArchive {
                // A sealed vault must remain byte-for-byte identical to the original
                // until its owner unlocks it. Apply retention before that first prune.
                if native_count.is_some() || s.vault.is_none() && incoming.vault.is_some() {
                    settings.archive_on_unlock = true;
                } else {
                    protect_replaced(&mut incoming.manifest.chains, &mut settings);
                }
            }
            (incoming.manifest.chains, incoming.images, incoming.vault)
        }
    };
    let stage = s.dir.join(format!(".archive-stage-{}", core::id()));
    fs::create_dir(&stage).map_err(err)?;
    let new = stage.join("new");
    let prepared = (|| {
        fs::create_dir(&new).map_err(err)?;
        fs::create_dir(stage.join("old")).map_err(err)?;
        settings.save(&new)?;
        sync_file(&new.join("settings.json"))?;
        let next_chains: BTreeMap<_, _> = chains
            .iter()
            .map(|c| (c.id.clone(), Arc::new(c.clone())))
            .collect();
        let dek = if native_count.is_some() {
            let vault = source_vault.as_ref().ok_or("原生保险库备份缺少密钥")?;
            write_file(&new.join("vault.key"), &vault.key_file)?;
            write_file(&new.join("vault.dat"), &vault.database)?;
            fs::create_dir(new.join("images")).map_err(err)?;
            None
        } else if let Some(vault) = &mut s.vault {
            // Reuse the active vault key and policy. The staged database never contains plaintext.
            let old_dir = vault.dir().to_owned();
            let old_chains = std::mem::replace(&mut vault.chains, next_chains.clone());
            vault.set_dir(new.clone());
            let result = vault.flush_unlocked();
            vault.set_dir(old_dir);
            vault.chains = old_chains;
            result?;
            fs::copy(s.dir.join("vault.key"), new.join("vault.key")).map_err(err)?;
            sync_file(&new.join("vault.key"))?;
            Some(Zeroizing::new(*vault.dek().ok_or("保险库已锁定")?))
        } else if let Some(vault) = &source_vault {
            write_file(&new.join("vault.key"), &vault.key_file)?;
            write_file(&new.join("vault.dat"), &vault.database)?;
            Some(vault.dek.as_ref().ok_or("备份缺少保险库解密密钥")?.clone())
        } else {
            let mut store = Store::open(new.join("records.dat"))?;
            store.chains = next_chains.clone();
            store.mark_rewrite();
            store.flush()?;
            let reopened = Store::open(new.join("records.dat"))?;
            if reopened.was_repaired() || reopened.chains != next_chains {
                return Err("恢复候选日志读回校验失败".into());
            }
            None
        };
        if let Some(dek) = &dek {
            let vault = VaultSnapshot {
                key_file: fs::read(new.join("vault.key")).map_err(err)?,
                database: fs::read(new.join("vault.dat")).map_err(err)?,
                dek: Some(Zeroizing::new(**dek)),
            };
            format::verify_vault(&vault, &chains)?;
            PasswordVault::open_locked(&new, settings.auto_lock_minutes as u64 * 60_000)?;
        }
        if let Some(n) = native_count {
            let source = source_vault.as_ref().ok_or("原生保险库备份缺少密钥")?;
            format::verify_native_vault(source, n)?;
            core::vault::validate_db_structure(&new.join("vault.dat"))?;
            PasswordVault::open_locked(&new, settings.auto_lock_minutes as u64 * 60_000)?;
        }
        for (hash, bytes) in &images {
            if native_count.is_some() {
                let path = image_store::image_path(&new, hash)?;
                write_file(&path, bytes)?;
                if fs::read(path).map_err(err)?.as_slice() != bytes.as_slice() {
                    return Err("恢复候选密文图片读回校验失败".into());
                }
                continue;
            }
            if let Some(dek) = &dek {
                image_store::save_dek(&new, hash, bytes, dek)?;
            } else {
                image_store::save_dpapi(&new, hash, bytes)?;
            }
            let read = Zeroizing::new(image_store::load(&new, hash, dek.as_deref())?);
            if read.as_slice() != bytes.as_slice() {
                return Err("恢复候选图片读回校验失败".into());
            }
        }
        Ok::<_, String>(next_chains)
    })();
    let next_chains = match prepared {
        Ok(chains) => chains,
        Err(e) => {
            let _ = fs::remove_dir_all(&stage);
            return Err(e);
        }
    };

    let becomes_locked = native_count.is_some() || s.vault.is_none() && source_vault.is_some();
    let auto_lock = settings.auto_lock_minutes as u64 * 60_000;
    let result = transaction(&s.dir, &stage, || {
        if becomes_locked {
            Ok((
                Some(PasswordVault::open_locked(&s.dir, auto_lock)?),
                Engine::new(Store::in_memory(Default::default())),
            ))
        } else if s.vault.is_some() {
            Ok((None, Engine::new(Store::in_memory(next_chains.clone()))))
        } else {
            let next = Store::open(s.dir.join("records.dat"))?;
            if next.was_repaired() || next.chains != next_chains {
                return Err("恢复日志重开校验失败".into());
            }
            Ok((None, Engine::new(next)))
        }
    });
    let ((vault, engine), warning) = result?;
    if let Some(vault) = vault {
        s.vault = Some(vault);
    }
    if let Some(vault) = &mut s.vault {
        vault.set_auto_lock_ms(auto_lock);
        if !becomes_locked {
            vault.chains = next_chains;
        }
    }
    s.settings = settings;
    s.vault_configured = s.vault.is_some();
    s.locked = becomes_locked;
    s.status = super::status_text(s.locked, s.enabled, s.demo);
    s.replace_engine(engine);
    preview.warning = warning;
    Ok(preview)
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)
        .map_err(err)?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(err)
}

/// A durable same-volume rename which refuses to replace an existing target.
/// Both recovery and relocation journals require the preceding moves to reach disk.
pub(super) fn move_new(from: &Path, to: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        core::PCWSTR,
        Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_WRITE_THROUGH},
    };
    let from: Vec<_> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let to: Vec<_> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        MoveFileExW(
            PCWSTR(from.as_ptr()),
            PCWSTR(to.as_ptr()),
            MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(err)
}

const MANAGED: [&str; 6] = [
    "settings.json",
    "records.dat",
    "vault.key",
    "vault.dat",
    "vault.dropbox",
    "images",
];
const TRANSITION: &str = "archive.transition";

#[derive(Serialize, Deserialize)]
struct Transition {
    stage: String,
    old: BTreeSet<String>,
    committed: bool,
}

fn write_transition(dir: &Path, tx: &Transition) -> Result<(), String> {
    let tmp = dir.join(format!(".archive-marker-{}", core::id()));
    write_file(&tmp, &serde_json::to_vec(tx).map_err(err)?)?;
    let result = core::store::replace_file(&tmp, &dir.join(TRANSITION));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

fn remove_managed(path: &Path) -> Result<(), String> {
    if path.try_exists().map_err(err)? {
        if path.is_dir() {
            fs::remove_dir_all(path).map_err(err)?;
        } else {
            fs::remove_file(path).map_err(err)?;
        }
    }
    Ok(())
}

pub fn recover_interrupted(dir: &Path) -> Result<(), String> {
    let marker = dir.join(TRANSITION);
    if !marker.try_exists().map_err(err)? {
        return Ok(());
    }
    let tx: Transition = serde_json::from_slice(&fs::read(&marker).map_err(err)?)
        .map_err(|_| "恢复事务标记损坏，已保留原始文件".to_owned())?;
    if !tx.stage.starts_with(".archive-stage-")
        || !tx
            .stage
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        || tx.old.iter().any(|n| !MANAGED.contains(&n.as_str()))
    {
        return Err("恢复事务路径无效，已保留原始文件".into());
    }
    let stage = dir.join(&tx.stage);
    if !tx.committed {
        for name in MANAGED {
            let target = dir.join(name);
            let old = stage.join("old").join(name);
            if old.try_exists().map_err(err)? {
                remove_managed(&target)?;
                move_new(&old, &target)?;
            } else if !tx.old.contains(name) {
                remove_managed(&target)?;
            } else if !target.try_exists().map_err(err)? {
                return Err("原库文件暂不可用，已保留恢复事务".into());
            }
        }
    }
    remove_managed(&stage)?;
    fs::remove_file(marker).map_err(err)
}

fn transaction<T>(
    dir: &Path,
    stage: &Path,
    verify: impl FnOnce() -> Result<T, String>,
) -> Result<(T, Option<String>), String> {
    let mut tx = Transition {
        stage: stage.file_name().unwrap().to_string_lossy().into_owned(),
        old: BTreeSet::new(),
        committed: false,
    };
    let prepare = (|| {
        for name in MANAGED {
            if dir.join(name).try_exists().map_err(err)? {
                tx.old.insert(name.into());
            }
        }
        write_transition(dir, &tx)
    })();
    if let Err(e) = prepare {
        let _ = remove_managed(stage);
        return Err(e);
    }
    let result = (|| {
        for name in MANAGED {
            let target = dir.join(name);
            if tx.old.contains(name) {
                move_new(&target, &stage.join("old").join(name))?;
            }
            let new = stage.join("new").join(name);
            if new.try_exists().map_err(err)? {
                move_new(&new, &target)?;
            }
        }
        let value = verify()?;
        tx.committed = true;
        write_transition(dir, &tx)?;
        Ok::<_, String>(value)
    })();
    match result {
        Ok(value) => {
            let warning = recover_interrupted(dir)
                .err()
                .map(|_| "恢复已提交，暂存旧副本清理受阻，稍后将重试".to_owned());
            Ok((value, warning))
        }
        Err(e) => match recover_interrupted(dir) {
            Ok(()) => Err(format!("恢复失败，已回滚原资料库：{e}")),
            Err(rollback) => Err(format!(
                "恢复失败，已保留回滚副本及事务，请解除文件占用后重试：{e}；{rollback}"
            )),
        },
    }
}

fn verify_normal_disk(dir: &Path, chains: &BTreeMap<String, Arc<Chain>>) -> Result<(), String> {
    let source = dir.join("records.dat");
    if !source.try_exists().map_err(err)? {
        return if chains.is_empty() {
            Ok(())
        } else {
            Err("当前日志文件缺失".into())
        };
    }
    let check_dir = dir.join(format!(".archive-check-{}", core::id()));
    fs::create_dir(&check_dir).map_err(err)?;
    let result = (|| {
        let path = check_dir.join("records.dat");
        fs::copy(source, &path).map_err(err)?;
        let opened = Store::open(path)?;
        if opened.was_repaired() || &opened.chains != chains {
            return Err("本地日志读回不完整，已保留原始日志".into());
        }
        Ok(())
    })();
    let cleanup = fs::remove_dir_all(check_dir).map_err(err);
    result.and(cleanup)
}

pub fn check_library(state: &Arc<SharedState>) -> Result<ArchivePreview, String> {
    with_ready(state, |s| {
        let snapshot = SnapshotSource::capture(&s)?;
        drop(s);
        if snapshot.dek.is_none() {
            verify_normal_disk(&snapshot.dir, &snapshot.chains)?;
        }
        Ok(current_archive(&snapshot, None)?.preview())
    })
}

pub fn compact_library(state: &Arc<SharedState>) -> Result<ArchivePreview, String> {
    with_ready(state, |mut s| {
        if s.vault.is_none() {
            verify_normal_disk(&s.dir, &s.engine.store.chains)?;
        }
        let snapshot = SnapshotSource::capture(&s)?;
        let preview = current_archive(&snapshot, None)?.preview();
        if let Some(vault) = &s.vault {
            vault.flush_unlocked()?;
        } else {
            s.engine.store.compact()?;
            verify_normal_disk(&s.dir, &s.engine.store.chains)?;
        }
        Ok(preview)
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::backend::History;
    use std::sync::{mpsc, Mutex};

    pub(in crate::backend) struct Fixture {
        pub dir: PathBuf,
        pub state: Arc<SharedState>,
    }

    impl Fixture {
        pub fn new(vault: bool) -> Self {
            let dir = std::env::temp_dir().join(format!("globalundo-archive-test-{}", core::id()));
            fs::create_dir(&dir).unwrap();
            let (vault, store) = if vault {
                let v = PasswordVault::create(
                    &dir,
                    "source master password",
                    [],
                    core::vault::KdfParams {
                        m_cost_kib: 64,
                        t_cost: 1,
                        p_cost: 1,
                    },
                    0,
                    0,
                )
                .unwrap();
                (Some(v), Store::in_memory(Default::default()))
            } else {
                (None, Store::open(dir.join("records.dat")).unwrap())
            };
            let (save_tx, _) = mpsc::sync_channel(1);
            let state = Arc::new(SharedState {
                storage: Mutex::new(()),
                save_tx,
                inner: Mutex::new(State {
                    engine: Engine::new(store),
                    vault_configured: vault.is_some(),
                    vault,
                    locked: false,
                    settings: Settings::default(),
                    dir: dir.clone(),
                    demo: false,
                    enabled: false,
                    status: String::new(),
                    error: false,
                    last_window: 0,
                    last_pid: 0,
                    last_key: String::new(),
                    bounds: Default::default(),
                    caret: Default::default(),
                    heartbeat: 0,
                    reads: 0,
                    history_revision: 0,
                    history: Arc::new(History::new(Vec::new().into(), core::now())),
                    pending_images: Vec::new(),
                    pending_revocations: Vec::new(),
                    revocation_retry_pending: false,
                    revocation_unpersisted: false,
                }),
            });
            Self { dir, state }
        }

        pub fn add(&self, chain: Chain) {
            self.state.lock().unwrap().engine.store.upsert(chain);
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    pub(in crate::backend) fn record(id: &str, text: &str) -> Chain {
        Chain {
            id: id.into(),
            pinned: true,
            category: "隔离类别".into(),
            created_at: 1,
            updated_at: 2,
            versions: vec![core::Snapshot {
                id: format!("{id}-text"),
                text: text.into(),
                kind: core::KIND_PROMPT,
                created_at: 1,
                seen_at: 2,
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn interactive_replacement_archives_expired_history_before_pruning() {
        for vault in [false, true] {
            let src = Fixture::new(vault);
            let dst = Fixture::new(false);
            let mut old = record("old", "过期来源");
            old.pinned = false;
            old.category.clear();
            src.add(old);
            let path = src.dir.join("retention.gubak");
            create(&src.state, &path, &BackupProtection::Windows, None).unwrap();
            restore(
                &dst.state,
                &path,
                &BackupProtection::Windows,
                RestoreMode::ReplaceAndArchive,
            )
            .unwrap();
            let mut state = dst.state.lock().unwrap();
            if vault {
                assert!(state.locked && state.settings.archive_on_unlock);
                let v = state.vault.as_mut().unwrap();
                v.unlock("source master password", 1).unwrap();
                let store = Store::in_memory(v.chains.clone());
                state.replace_engine(Engine::new(store));
                protect_unlocked_restore(&mut state);
            }
            state.engine.prune(30, 5000, core::now());
            assert!(state.engine.store.chains["old"].pinned);
            assert_eq!(state.engine.store.chains["old"].category, "备份/归档");
            assert!(state.settings.favorite_categories.contains(&"备份".into()));
        }
    }
    #[test]
    fn merge_keeps_old_and_overflow_records_on_next_prune() {
        let src = Fixture::new(false);
        let dst = Fixture::new(false);
        let mut old = record("old", "过期来源");
        old.pinned = false;
        old.category.clear();
        src.add(old);
        let mut local = record("here", "本地历史");
        local.updated_at = core::now();
        local.pinned = false;
        local.category.clear();
        dst.add(local);
        let backup = src.dir.join("overflow.gubak");
        create(&src.state, &backup, &BackupProtection::Windows, None).unwrap();
        restore(
            &dst.state,
            &backup,
            &BackupProtection::Windows,
            RestoreMode::Merge,
        )
        .unwrap();
        let mut state = dst.state.lock().unwrap();
        state.engine.prune(1, 1, core::now());
        assert_eq!(state.engine.store.chains.len(), 2);
        assert_eq!(state.engine.store.chains["old"].category, "备份/归档");
        assert!(!state.engine.store.chains["here"].pinned);
        assert!(state.settings.favorite_categories.contains(&"备份".into()));
    }
    #[test]
    fn windows_selected_and_full_restore_deduplicates_and_preserves_old_backup() {
        let source = Fixture::new(false);
        let target = Fixture::new(false);
        let mut chain = record("shared", "selected isolated text");
        chain.versions.push(core::Snapshot {
            id: "unselected".into(),
            text: "unselected isolated text".into(),
            ..Default::default()
        });
        source.add(chain.clone());
        let selected = source.dir.join("selected.gubak");
        let full = source.dir.join("full.gubak");
        let protection = BackupProtection::Windows;
        create(
            &source.state,
            &selected,
            &protection,
            Some(&["shared-text".into()]),
        )
        .unwrap();
        let archive = format::read(&selected, &protection).unwrap();
        assert_eq!(archive.manifest.chains[0].versions.len(), 1);
        assert!(!archive.preview().includes_settings);
        assert!(restore(&target.state, &selected, &protection, RestoreMode::Replace).is_err());
        restore(&target.state, &selected, &protection, RestoreMode::Merge).unwrap();
        restore(&target.state, &selected, &protection, RestoreMode::Merge).unwrap();
        assert_eq!(
            target.state.lock().unwrap().engine.store.chains["shared"]
                .versions
                .len(),
            1
        );
        create(&source.state, &full, &protection, None).unwrap();
        target.add(record("local", "old isolated text"));
        let result = restore(&target.state, &full, &protection, RestoreMode::Replace).unwrap();
        let backup = result.recovery_backup.unwrap();
        assert_eq!(inspect(&backup, &protection).unwrap().chains, 2);
        assert_eq!(
            Store::open(target.dir.join("records.dat")).unwrap().chains["shared"].as_ref(),
            &chain
        );
        assert!(compact_library(&target.state).is_ok());
    }

    #[test]
    fn native_vault_backup_excludes_plaintext_and_preserves_master_password() {
        let source = Fixture::new(true);
        let target = Fixture::new(false);
        let image = b"isolated encrypted image";
        let hash = format!("{:x}", Sha256::digest(image));
        let mut chain = record("vault", "vault isolated plaintext");
        chain.versions[0].image = Some(core::ImageMeta {
            sha256: hash.clone(),
            ..Default::default()
        });
        source
            .state
            .lock()
            .unwrap()
            .vault
            .as_ref()
            .unwrap()
            .save_image(&hash, image)
            .unwrap();
        source.add(chain.clone());
        let backup = source.dir.join("native.gubak");
        let dpapi = BackupProtection::Windows;
        assert!(create(&source.state, &backup, &dpapi, Some(&["vault-text".into()])).is_err());
        let preview = create(&source.state, &backup, &dpapi, None).unwrap();
        assert!(!preview.supports_merge);
        let raw = format::read(&backup, &dpapi).unwrap();
        assert!(raw.manifest.chains.is_empty());
        assert!(raw.vault.unwrap().dek.is_none());
        assert_ne!(raw.images[&hash].as_slice(), image);
        assert!(restore(&target.state, &backup, &dpapi, RestoreMode::Merge).is_err());
        restore(&target.state, &backup, &dpapi, RestoreMode::Replace).unwrap();
        assert!(target.state.lock().unwrap().locked);
        let mut restored = PasswordVault::open_locked(&target.dir, 0).unwrap();
        assert!(restored.unlock("wrong", 0).is_err());
        restored.unlock("source master password", 0).unwrap();
        assert_eq!(restored.chains["vault"].as_ref(), &chain);
        assert_eq!(restored.load_image(&hash).unwrap(), image);
    }

    #[test]
    fn portable_vault_is_authenticated_and_merges_into_current_protection() {
        let source = Fixture::new(true);
        let target = Fixture::new(true);
        source.add(record("source", "portable isolated text"));
        target.add(record("target", "target isolated text"));
        let path = source.dir.join("portable.gubak");
        let password = BackupProtection::Password(Zeroizing::new("independent password".into()));
        let result = create(&source.state, &path, &password, None).unwrap();
        assert!(result.supports_merge);
        assert!(portable(&path).unwrap());
        assert!(inspect(
            &path,
            &BackupProtection::Password(Zeroizing::new("bad".into()))
        )
        .is_err());
        let result = restore(&target.state, &path, &password, RestoreMode::Merge).unwrap();
        let old =
            format::read(&result.recovery_backup.unwrap(), &BackupProtection::Windows).unwrap();
        assert!(old.manifest.chains.is_empty());
        assert!(old.vault.unwrap().dek.is_none());
        let mut reopened = PasswordVault::open_locked(&target.dir, 0).unwrap();
        reopened.unlock("source master password", 0).unwrap();
        assert_eq!(reopened.chains.len(), 2);
        let mut bytes = fs::read(&path).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(&path, bytes).unwrap();
        assert!(inspect(&path, &password).is_err());
    }

    #[test]
    fn interrupted_restore_recovers_original_files_and_committed_keeps_new() {
        let fixture = Fixture::new(false);
        let dir = &fixture.dir;
        let stage = dir.join(".archive-stage-test");
        fs::create_dir_all(stage.join("old")).unwrap();
        fs::create_dir_all(stage.join("new")).unwrap();
        fs::write(dir.join("records.dat"), b"old").unwrap();
        fs::write(stage.join("new/records.dat"), b"new").unwrap();
        let result = transaction(dir, &stage, || Err::<(), _>("simulated failure".into()));
        assert!(result.is_err());
        assert_eq!(fs::read(dir.join("records.dat")).unwrap(), b"old");
        assert!(!dir.join(TRANSITION).exists());
        fs::create_dir_all(stage.join("old")).unwrap();
        fs::rename(dir.join("records.dat"), stage.join("old/records.dat")).unwrap();
        fs::write(dir.join("records.dat"), b"new").unwrap();
        write_transition(
            dir,
            &Transition {
                stage: ".archive-stage-test".into(),
                old: BTreeSet::from(["records.dat".into()]),
                committed: true,
            },
        )
        .unwrap();
        recover_interrupted(dir).unwrap();
        assert_eq!(fs::read(dir.join("records.dat")).unwrap(), b"new");
    }

    #[test]
    fn rejects_unsafe_destinations_pending_protected_inputs_and_invalid_import_formats() {
        let source = Fixture::new(false);
        let dpapi = BackupProtection::Windows;
        let original = source.dir.join("records.dat");
        assert!(!original.exists());
        assert!(create(&source.state, &original, &dpapi, None).is_err());
        assert!(!original.exists());
        source.add(record("one", "isolated existing record"));
        check_library(&source.state).unwrap();
        let old = fs::read(&original).unwrap();
        assert!(create(&source.state, &original, &dpapi, None).is_err());
        assert_eq!(fs::read(&original).unwrap(), old);

        let mut imported = record("unsafe", "isolated malformed file list");
        imported.versions[0].formats = Some(Arc::new(core::ClipFormats {
            files: vec!["C:\\unsafe\0file".into()],
            ..Default::default()
        }));
        assert!(import_chains(&source.state, vec![imported], BTreeMap::new(), Vec::new()).is_err());
        assert_eq!(source.state.lock().unwrap().engine.store.chains.len(), 1);

        source
            .state
            .lock()
            .unwrap()
            .pending_revocations
            .push(core::vault::PendingRevocation {
                chain_id: "one".into(),
                field_key: String::new(),
                episode: String::new(),
                created_while_locked: false,
                needs_unlocked_purge: true,
            });
        let out = source.dir.join("pending.gubak");
        assert!(create(&source.state, &out, &dpapi, None).is_err());
        assert!(!out.exists());
    }

    #[test]
    fn failed_readback_preserves_existing_backup() {
        let source = Fixture::new(false);
        source.add(record("source", "first complete copy"));
        let path = source.dir.join("known-good.gubak");
        let protection = BackupProtection::Windows;
        create(&source.state, &path, &protection, None).unwrap();
        let original = fs::read(&path).unwrap();
        let mut invalid = format::read(&path, &protection).unwrap();
        invalid.manifest.vault_configured = true; // missing required vault files
        assert!(format::write_verified(&path, &protection, &invalid, false).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(inspect(&path, &protection).unwrap().chains, 1);
    }

    #[test]
    fn rotation_keeps_new_backup_and_manual_backups() {
        let source = Fixture::new(false);
        source.add(record("source", "rotation isolated text"));
        let dir = source.dir.join("backups");
        fs::create_dir(&dir).unwrap();
        let manual = dir.join("auto-20000101-000000000-aaaaaaaaaaaaaaaa.gubak");
        create(&source.state, &manual, &BackupProtection::Windows, None).unwrap();
        auto_backup(&source.state, &dir, 1).unwrap();
        source.add(record("source2", "new isolated text"));
        auto_backup(&source.state, &dir, 1).unwrap();
        let paths: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(paths.len(), 2);
        let latest = paths.iter().find(|p| **p != manual).unwrap();
        assert_eq!(
            inspect(latest, &BackupProtection::Windows).unwrap().chains,
            2
        );
        assert_eq!(
            inspect(&manual, &BackupProtection::Windows).unwrap().chains,
            1
        );
    }

    #[test]
    fn diverging_history_merge_keeps_latest_version_and_remaps_deletions_idempotently() {
        let base = record("chain", "old live draft");
        let mut incoming = base.clone();
        incoming.updated_at = 9;
        incoming.versions[0].text = "new live draft".into();
        incoming.deletions.push(core::Deletion {
            id: "deletion".into(),
            snapshot_id: incoming.versions[0].id.clone(),
            at: 9,
            ..Default::default()
        });
        let merged = merge_chains(&[base], vec![incoming.clone()]);
        assert_eq!(merged[0].versions[0].text.as_ref(), "new live draft");
        assert_eq!(merged[0].versions[1].text.as_ref(), "old live draft");
        assert_eq!(merged[0].deletions[0].snapshot_id, merged[0].versions[0].id);
        assert_eq!(merge_chains(&merged, vec![incoming]), merged);

        let same = record("same", "latest");
        let mut extended = same.clone();
        extended.updated_at = 8;
        extended.versions.push(core::Snapshot {
            id: "old-history".into(),
            text: "archived version".into(),
            ..Default::default()
        });
        assert_eq!(
            merge_chains(&[same], vec![extended])[0].versions[0]
                .text
                .as_ref(),
            "latest"
        );
    }
}
