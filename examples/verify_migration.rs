//! Offline verification of an explicitly marked, isolated DPAPI-mode library.
//! Run with the path of a disposable copy, never the active data directory.

use global_undo::{
    backend::{archives, open_offline_for_verification},
    core::{self, image_store, store::Store, Chain},
    settings::Settings,
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::Read,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
};

type Hash = [u8; 32];
type Chains = BTreeMap<String, Arc<Chain>>;
type ImageHashes = BTreeMap<String, Hash>;
type Check<T> = Result<T, &'static str>;

#[derive(Debug, PartialEq, Eq)]
struct DiskHashes {
    records: Hash,
    settings: Hash,
    images: ImageHashes,
}

#[derive(Debug)]
struct Report {
    old_version: &'static str,
    current_version: &'static str,
    chains: usize,
    versions: usize,
    favorites: usize,
    categories: usize,
    images: usize,
    referenced_images: usize,
    old_repair_copies: usize,
    original_disk: DiskHashes,
    rewritten_records: Hash,
    text_hash: Hash,
    chain_hash: Hash,
    settings_hash: Hash,
    image_hash: Hash,
    archive_hash: Hash,
}

const FIXTURE_MARKER: &str = ".migration-fixture";
const REPARSE_POINT: u32 = 0x400;

fn regular_file(path: &Path) -> Check<()> {
    let meta = fs::symlink_metadata(path).map_err(|_| "缺少所需的普通文件")?;
    if !meta.is_file() || meta.file_attributes() & REPARSE_POINT != 0 {
        return Err("发现重解析点或非普通文件");
    }
    Ok(())
}

fn regular_dir(path: &Path) -> Check<()> {
    let meta = fs::symlink_metadata(path).map_err(|_| "无法读取隔离目录")?;
    if !meta.is_dir() || meta.file_attributes() & REPARSE_POINT != 0 {
        return Err("目录必须是实际目录，不能为符号链接或联接点");
    }
    Ok(())
}

fn path_key(path: &Path) -> String {
    path.to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_lowercase()
}

fn related(a: &Path, b: &Path) -> bool {
    let a = path_key(a);
    let b = path_key(b);
    a == b || a.starts_with(&format!("{b}\\")) || b.starts_with(&format!("{a}\\"))
}

fn validate_source(path: &Path) -> Check<PathBuf> {
    if !path.is_absolute() {
        return Err("必须提供隔离副本的绝对路径");
    }
    regular_dir(path)?;
    let source = path.canonicalize().map_err(|_| "无法确认隔离目录")?;
    let default = Settings::directory().map_err(|_| "无法识别默认资料库")?;
    let mut protected = vec![default];
    if let Some(previous) = Settings::previous_directory() {
        protected.push(previous.with_file_name("GlobalUndo"));
        protected.push(previous);
    }
    for ancestor in source.ancestors() {
        if ancestor
            .file_name()
            .is_some_and(|s| s.eq_ignore_ascii_case("Data"))
            && ancestor.with_file_name("GlobalUndo.exe").is_file()
        {
            return Err("禁止在程序实际数据目录中验收");
        }
    }
    for live in protected {
        if let Ok(live) = live.canonicalize() {
            if related(&source, &live) {
                return Err("禁止读取默认真实数据目录或其上级、下级目录");
            }
        }
    }
    regular_file(&source.join(FIXTURE_MARKER)).map_err(|_| "缺少隔离副本授权标记")?;
    regular_file(&source.join("records.dat")).map_err(|_| "隔离副本缺少免密记录日志")?;
    regular_file(&source.join("settings.json")).map_err(|_| "隔离副本缺少设置文件")?;
    Ok(source)
}

fn inspect_flags(dir: &Path) -> Check<usize> {
    let mut repair_copies = 0;
    for entry in fs::read_dir(dir).map_err(|_| "无法核验隔离副本目录")? {
        let entry = entry.map_err(|_| "无法读取隔离副本项目")?;
        let name = entry.file_name();
        let name = name.to_string_lossy().to_lowercase();
        if name.starts_with("records.dat.corrupt-") {
            repair_copies += 1;
        }
        if name.starts_with("records.tmp-")
            || name.starts_with(".vault-setup-")
            || name.starts_with(".vault-disable-")
            || name.starts_with(".archive-stage-")
            || name.starts_with(".archive-marker-")
            || matches!(
                name.as_str(),
                "archive.transition"
                    | "vault.transition"
                    | "vault.key"
                    | "vault.dat"
                    | "vault.dropbox"
                    | "vault.revocations.json"
            )
        {
            return Err("找到未完成事务、待写记录或主密码数据，暂停核验");
        }
    }
    Ok(repair_copies)
}

fn hash_file(path: &Path) -> Check<Hash> {
    regular_file(path)?;
    let mut file = File::open(path).map_err(|_| "无法读取核验文件")?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buffer).map_err(|_| "核验文件读取失败")?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    Ok(hash.finalize().into())
}

fn image_files(dir: &Path) -> Check<ImageHashes> {
    let images = image_store::images_dir(dir);
    if !images.try_exists().map_err(|_| "无法检查图片目录")? {
        return Ok(BTreeMap::new());
    }
    regular_dir(&images)?;
    let mut hashes = ImageHashes::new();
    for entry in fs::read_dir(images).map_err(|_| "无法读取图片目录")? {
        let entry = entry.map_err(|_| "无法读取图片目录项")?;
        let name = entry.file_name();
        let stem = name
            .to_str()
            .and_then(|name| name.strip_suffix(".bin"))
            .filter(|stem| stem.len() == 64 && stem.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or("图片目录含无法识别的文件，请核对是否存在未完成写入")?;
        if hashes
            .insert(stem.to_owned(), hash_file(&entry.path())?)
            .is_some()
        {
            return Err("图片标识重复");
        }
    }
    Ok(hashes)
}

fn disk_hashes(dir: &Path) -> Check<DiskHashes> {
    Ok(DiskHashes {
        records: hash_file(&dir.join("records.dat"))?,
        settings: hash_file(&dir.join("settings.json"))?,
        images: image_files(dir)?,
    })
}

fn copy_file(source: &Path, target: &Path) -> Check<()> {
    regular_file(source)?;
    let mut input = File::open(source).map_err(|_| "无法打开待复制文件")?;
    let mut output = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(target)
        .map_err(|_| "无法创建新的隔离文件")?;
    std::io::copy(&mut input, &mut output).map_err(|_| "复制核验文件失败")?;
    output.sync_all().map_err(|_| "同步隔离文件失败")
}

fn marked_dir(path: &Path) -> Check<()> {
    fs::create_dir(path).map_err(|_| "无法新建隔离目录")?;
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path.join(FIXTURE_MARKER))
        .map_err(|_| "无法创建隔离授权标记")?;
    Ok(())
}

fn copy_settings_images(source: &Path, dest: &Path, manifest: &DiskHashes) -> Check<()> {
    copy_file(&source.join("settings.json"), &dest.join("settings.json"))?;
    if !manifest.images.is_empty() {
        fs::create_dir(image_store::images_dir(dest)).map_err(|_| "无法创建隔离图片目录")?;
        for hash in manifest.images.keys() {
            let src = image_store::image_path(source, hash).map_err(|_| "图片标识无效")?;
            let dst = image_store::image_path(dest, hash).map_err(|_| "图片标识无效")?;
            copy_file(&src, &dst)?;
        }
    }
    Ok(())
}

fn log_version(dir: &Path) -> Check<&'static str> {
    let mut magic = [0u8; 8];
    File::open(dir.join("records.dat"))
        .and_then(|mut f| f.read_exact(&mut magic))
        .map_err(|_| "无法读取记录格式版本")?;
    match &magic {
        b"GULOG001" => Ok("GULOG001"),
        b"GULOG002" => Ok("GULOG002"),
        _ => Err("不支持的记录日志版本"),
    }
}

fn open_store(dir: &Path) -> Check<Store> {
    let store =
        Store::open(dir.join("records.dat")).map_err(|_| "记录日志无法打开或 DPAPI 解密失败")?;
    if store.was_repaired() {
        return Err("检测到日志修复，验收未通过，已保留输入原件与独立修复副本");
    }
    Ok(store)
}

fn open_settings(dir: &Path) -> Check<Settings> {
    Settings::load(dir, false).map_err(|_| "设置无法由新版读取")
}

fn settings_hash(settings: &Settings) -> Check<Hash> {
    let bytes =
        zeroize::Zeroizing::new(serde_json::to_vec(settings).map_err(|_| "设置序列化失败")?);
    Ok(Sha256::digest(&*bytes).into())
}

fn hash_frame(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

fn aggregate_images(images: &ImageHashes) -> Hash {
    let mut hash = Sha256::new();
    for (name, image_hash) in images {
        hash_frame(&mut hash, name.as_bytes());
        hash.update(image_hash);
    }
    hash.finalize().into()
}

fn aggregate_chains(chains: &Chains) -> (Hash, Hash) {
    let mut texts = Sha256::new();
    let mut full = Sha256::new();
    for (id, chain) in chains {
        hash_frame(&mut full, id.as_bytes());
        let bytes = zeroize::Zeroizing::new(core::store::encode_chain(chain));
        full.update(Sha256::digest(&*bytes));
        hash_frame(&mut texts, id.as_bytes());
        for version in &chain.versions {
            hash_frame(&mut texts, version.id.as_bytes());
            texts.update(Sha256::digest(version.text.as_bytes()));
        }
    }
    (texts.finalize().into(), full.finalize().into())
}

fn references(chains: &Chains) -> BTreeSet<String> {
    chains
        .values()
        .flat_map(|c| &c.versions)
        .filter_map(|v| v.image.as_ref())
        .map(|im| im.sha256.clone())
        .collect()
}

fn verify_images(dir: &Path, files: &ImageHashes, refs: &BTreeSet<String>) -> Check<ImageHashes> {
    if refs.iter().any(|sha| !files.contains_key(sha)) {
        return Err("存在图片引用但缺少对应原件");
    }
    let mut decoded = ImageHashes::new();
    for sha in files.keys() {
        let bytes = zeroize::Zeroizing::new(
            image_store::load(dir, sha, None).map_err(|_| "无法解密历史图片")?,
        );
        let digest: Hash = Sha256::digest(&*bytes).into();
        if !hex(&digest).eq_ignore_ascii_case(sha) {
            return Err("图片原件内容 SHA-256 与引用不一致");
        }
        global_undo::platform::clipboard_image::validate_png_header(&bytes)
            .map_err(|_| "图片原件不能由当前 PNG 解析器读取")?;
        decoded.insert(sha.clone(), digest);
    }
    Ok(decoded)
}

fn compare_records(dir: &Path, expected: &Chains, expected_settings: Hash) -> Check<()> {
    let reopened = open_store(dir)?;
    if &reopened.chains != expected
        || aggregate_chains(&reopened.chains) != aggregate_chains(expected)
    {
        return Err("重开后的记录、原文或版本元数据不一致");
    }
    if settings_hash(&open_settings(dir)?)? != expected_settings {
        return Err("重开后的有效设置不一致");
    }
    Ok(())
}

fn verify_windows_backup(
    rewritten: &Path,
    workspace: &Path,
    original: &Chains,
    settings: &Settings,
    expected_settings_hash: Hash,
    images: &ImageHashes,
    refs: &BTreeSet<String>,
) -> Check<Hash> {
    let archive = workspace.join("windows-full.gubak");
    let source_state = open_offline_for_verification(rewritten.to_owned())
        .map_err(|_| "无法建立新版隔离备份状态")?;
    let windows = archives::BackupProtection::Windows;
    let preview = archives::create(&source_state, &archive, &windows, None)
        .map_err(|_| "Windows 模式完整备份失败")?;
    let inspected =
        archives::inspect(&archive, &windows).map_err(|_| "Windows 模式备份认证读取失败")?;
    if preview != inspected
        || archives::portable(&archive).map_err(|_| "无法核验备份加密模式")?
        || preview.chains != original.len()
        || preview.snapshots != original.values().map(|c| c.versions.len()).sum::<usize>()
        || preview.favorites != original.values().filter(|c| c.pinned).count()
        || preview.categories != settings.favorite_categories.len()
        || preview.images != refs.len()
        || !preview.includes_settings
        || preview.vault_configured
    {
        return Err("Windows 模式完整备份清单不一致");
    }
    let archive_hash = hash_file(&archive)?;

    let restored = workspace.join("restored");
    marked_dir(&restored)?;
    // Restore intentionally keeps the destination machine's backup/startup policy.
    // Give this disabled offline destination the same policy so the full settings comparison is meaningful.
    let destination_settings = Settings {
        backup_dir: settings.backup_dir.clone(),
        backup_days: settings.backup_days,
        backup_keep: settings.backup_keep,
        start_with_windows: settings.start_with_windows,
        ..Default::default()
    };
    destination_settings
        .save(&restored)
        .map_err(|_| "无法建立隔离恢复设置")?;
    let mut empty =
        Store::open(restored.join("records.dat")).map_err(|_| "无法建立隔离恢复日志")?;
    empty.compact().map_err(|_| "隔离恢复日志建立失败")?;
    drop(empty);

    let target_state =
        open_offline_for_verification(restored.clone()).map_err(|_| "无法建立新版隔离恢复状态")?;
    let restored_preview = archives::restore(
        &target_state,
        &archive,
        &windows,
        archives::RestoreMode::Replace,
    )
    .map_err(|_| "Windows 备份完整恢复失败")?;
    if restored_preview.warning.is_some() || restored_preview.recovery_backup.is_none() {
        return Err("完整恢复存在尚未清理的事务或缺少恢复前备份");
    }
    let recovery = restored_preview
        .recovery_backup
        .ok_or("完整恢复缺少恢复前备份")?;
    let previous = archives::inspect(&recovery, &windows).map_err(|_| "恢复前备份无法认证读取")?;
    if previous.chains != 0 || previous.images != 0 || !previous.includes_settings {
        return Err("恢复前备份清单不一致");
    }
    drop(source_state);
    drop(target_state);
    if inspect_flags(&restored)? != 0 || log_version(&restored)? != "GULOG002" {
        return Err("完整恢复后留下修复文件或日志格式不正确");
    }
    compare_records(&restored, original, expected_settings_hash)?;
    let restored_images = verify_images(&restored, &image_files(&restored)?, refs)?;
    let expected: ImageHashes = images
        .iter()
        .filter(|(sha, _)| refs.contains(*sha))
        .map(|(sha, hash)| (sha.clone(), *hash))
        .collect();
    if restored_images != expected || hash_file(&archive)? != archive_hash {
        return Err("恢复后的图片原文或备份文件 SHA-256 不一致");
    }
    Ok(archive_hash)
}

struct Readback {
    source: PathBuf,
    original_disk: DiskHashes,
    old_repair_copies: usize,
    workspace: PathBuf,
    readback: PathBuf,
}

fn isolated_readback(path: &Path) -> Check<Readback> {
    let source = validate_source(path)?;
    let old_repair_copies = inspect_flags(&source)?;
    let original_disk = disk_hashes(&source)?;
    let parent = source.parent().ok_or("隔离目录没有可用的同级输出位置")?;
    let workspace = parent.join(format!("GlobalUndo-migration-verification-{}", core::id()));
    fs::create_dir(&workspace).map_err(|_| "无法建立独立迁移验收目录")?;

    // Store::open can repair damaged logs. Only open our independent clone, preserving
    // even the caller's disposable input directory and its original encrypted files.
    let readback = workspace.join("original-format");
    marked_dir(&readback)?;
    copy_file(&source.join("records.dat"), &readback.join("records.dat"))?;
    copy_settings_images(&source, &readback, &original_disk)?;
    if disk_hashes(&readback)? != original_disk {
        return Err("复制后的输入文件 SHA-256 不一致");
    }
    Ok(Readback {
        source,
        original_disk,
        old_repair_copies,
        workspace,
        readback,
    })
}

fn verify(path: &Path) -> Check<Report> {
    let Readback {
        source,
        original_disk,
        old_repair_copies,
        workspace,
        readback,
    } = isolated_readback(path)?;
    let old_version = log_version(&readback)?;
    let original = open_store(&readback)?.chains;
    let settings = open_settings(&readback)?;
    let settings_hash = settings_hash(&settings)?;
    let (text_hash, chain_hash) = aggregate_chains(&original);
    let refs = references(&original);
    let decoded_images = verify_images(&readback, &original_disk.images, &refs)?;
    if disk_hashes(&readback)? != original_disk {
        return Err("读取原格式后副本原文件发生变化");
    }

    let rewritten = workspace.join("current-format");
    marked_dir(&rewritten)?;
    copy_settings_images(&source, &rewritten, &original_disk)?;
    let mut store = Store::open(rewritten.join("records.dat")).map_err(|_| "无法创建新版空日志")?;
    store.chains = original.clone();
    store.compact().map_err(|_| "新版日志重编码失败")?;
    drop(store);
    let current_version = log_version(&rewritten)?;
    if current_version != "GULOG002" {
        return Err("新版日志格式版本错误");
    }
    compare_records(&rewritten, &original, settings_hash)?;
    let new_disk = disk_hashes(&rewritten)?;
    if new_disk.settings != original_disk.settings
        || new_disk.images != original_disk.images
        || verify_images(&rewritten, &new_disk.images, &refs)? != decoded_images
    {
        return Err("新版复制的设置或图片原件 SHA-256 不一致");
    }
    let archive_hash = verify_windows_backup(
        &rewritten,
        &workspace,
        &original,
        &settings,
        settings_hash,
        &decoded_images,
        &refs,
    )?;
    if disk_hashes(&source)? != original_disk || inspect_flags(&source)? != old_repair_copies {
        return Err("验收期间输入副本发生变化");
    }

    Ok(Report {
        old_version,
        current_version,
        chains: original.len(),
        versions: original.values().map(|c| c.versions.len()).sum(),
        favorites: original.values().filter(|c| c.pinned).count(),
        categories: settings.favorite_categories.len(),
        images: decoded_images.len(),
        referenced_images: refs.len(),
        old_repair_copies,
        original_disk,
        rewritten_records: new_disk.records,
        text_hash,
        chain_hash,
        settings_hash,
        image_hash: aggregate_images(&decoded_images),
        archive_hash,
    })
}

fn hex(hash: &Hash) -> String {
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

fn print_report(report: Report) {
    println!(
        "格式兼容性 {} → {}，未触发日志修复，既有历史修复副本 {} 份",
        report.old_version, report.current_version, report.old_repair_copies
    );
    println!(
        "链 {}，原文版本 {}，收藏 {}，分类 {}，图片原件 {}（有效引用 {}）",
        report.chains,
        report.versions,
        report.favorites,
        report.categories,
        report.images,
        report.referenced_images
    );
    println!("输入日志 SHA-256 {}", hex(&report.original_disk.records));
    println!("重编码日志 SHA-256 {}", hex(&report.rewritten_records));
    println!("所有原文版本 SHA-256 {}", hex(&report.text_hash));
    println!("全部记录元数据 SHA-256 {}", hex(&report.chain_hash));
    println!("原设置文件 SHA-256 {}", hex(&report.original_disk.settings));
    println!("新版有效设置 SHA-256 {}", hex(&report.settings_hash));
    println!(
        "所有图片原密文聚合 SHA-256 {}",
        hex(&aggregate_images(&report.original_disk.images))
    );
    println!("所有图片原内容聚合 SHA-256 {}", hex(&report.image_hash));
    println!(
        "Windows 完整备份 SHA-256 {}，恢复前备份及恢复后重开校验通过",
        hex(&report.archive_hash)
    );
    println!("PASS：输入原件未变化，重编码及完整恢复的原文、记录、设置和引用图片逐项一致");
}

// The process performs normal retention on startup. Report a mismatch separately
// from versions that the previous, unchanged limits would have removed anyway.
fn compare_retained(
    before: &Chains,
    after: &Chains,
    settings: &Settings,
) -> Check<(usize, usize, usize)> {
    let mut expected = core::engine::Engine::new(Store::in_memory(before.clone()));
    expected.prune(settings.max_days, settings.max_records, core::now());
    let mut retained = 0;
    let mut retired = 0;
    for (id, old) in before {
        let Some(new) = after.get(id) else {
            if expected.store.chains.contains_key(id)
                || old.pinned
                || old.versions.iter().any(|v| v.sticky_at > 0)
            {
                return Err("缺失应保留的记录，请核查换版前完整备份");
            }
            retired += old.versions.len();
            continue;
        };
        if old.pinned != new.pinned || old.category != new.category {
            return Err("收藏或所属分类发生变化");
        }
        for v in &old.versions {
            if !new.versions.iter().any(|n| {
                n.id == v.id
                    && n.text == v.text
                    && n.corrected == v.corrected
                    && n.image == v.image
                    && n.formats == v.formats
                    && n.label == v.label
                    && n.sticky_at == v.sticky_at
            }) {
                return Err("已有版本的原文、图片、附加格式或标注不一致");
            }
            retained += 1;
        }
    }
    let total: usize = after.values().map(|c| c.versions.len()).sum();
    Ok((retained, retired, total.saturating_sub(retained)))
}

fn compare(before: &Path, after: &Path) -> Check<()> {
    fn read(path: &Path) -> Check<(Chains, Settings)> {
        let r = isolated_readback(path)?;
        let chains = open_store(&r.readback)?.chains;
        let settings = open_settings(&r.readback)?;
        verify_images(&r.readback, &r.original_disk.images, &references(&chains))?;
        if disk_hashes(&r.source)? != r.original_disk {
            return Err("比对期间输入副本发生变化");
        }
        Ok((chains, settings))
    }
    let (before, old) = read(before)?;
    let (after, new) = read(after)?;
    if settings_hash(&old)? != settings_hash(&new)? {
        return Err("换版前后有效设置有差异，请核查");
    }
    let (retained, retired, added) = compare_retained(&before, &after, &old)?;
    println!("PASS：设定一致，保留并核对原文版本 {retained}，符合原清理条件且已清理 {retired}，新增版本 {added}，保留图片引用已验证");
    Ok(())
}

fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let result = match &args[..] {
        [path] => verify(Path::new(path)).map(print_report),
        [flag, before, after] if flag == "--compare" => {
            compare(Path::new(before), Path::new(after))
        }
        _ => Err("请传入一个授权隔离副本的绝对路径，或用 --compare 对比换版前后的两份授权副本"),
    };
    if let Err(reason) = result {
        eprintln!("FAIL：{reason}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes_gcm::{
        aead::{Aead, KeyInit, Payload},
        Aes256Gcm, Nonce,
    };
    use global_undo::core::{ClipFormats, Deletion, ImageMeta, Snapshot, KIND_CLIPBOARD};
    use std::io::Write;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("GlobalUndo-migration-self-test-{}", core::id()));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn create_legacy_log(dir: &Path, chain: &Chain) {
        let magic = b"GULOG001";
        let key = [19u8; 32]; // synthetic test log only
        let protected = global_undo::platform::crypto::protect(&key).unwrap();
        let cipher = Aes256Gcm::new_from_slice(&key).unwrap();
        let nonce = [21u8; 12];
        let encoded = core::store::encode_chain(chain);
        let sealed = cipher
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: &encoded,
                    aad: magic,
                },
            )
            .unwrap();
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(dir.join("records.dat"))
            .unwrap();
        file.write_all(magic).unwrap();
        file.write_all(&(protected.len() as i32).to_le_bytes())
            .unwrap();
        file.write_all(&protected).unwrap();
        file.write_all(&((nonce.len() + sealed.len()) as i32).to_le_bytes())
            .unwrap();
        file.write_all(&nonce).unwrap();
        file.write_all(&sealed).unwrap();
        file.sync_all().unwrap();
    }

    fn fixture(dir: &Path) {
        marked_dir(dir).unwrap();
        let settings = Settings {
            favorite_categories: vec!["提示词".into(), "验收".into(), "验收/空分组".into()],
            backup_dir: r"C:\合成资料\不应访问".into(),
            backup_days: 7,
            backup_keep: 8,
            start_with_windows: true,
            paste_separator: "\r\n\r\n".into(),
            ..Default::default()
        };
        settings.save(dir).unwrap();
        let png =
            global_undo::platform::clipboard_image::encode_rgba_png(1, 1, &[1, 2, 3, 255]).unwrap();
        let sha = hex(&Sha256::digest(&png).into());
        image_store::save_dpapi(dir, &sha, &png).unwrap();
        let orphan =
            global_undo::platform::clipboard_image::encode_rgba_png(1, 1, &[4, 5, 6, 255]).unwrap();
        let orphan_sha = hex(&Sha256::digest(&orphan).into());
        image_store::save_dpapi(dir, &orphan_sha, &orphan).unwrap();
        let chain = Chain {
            id: "synthetic-chain".into(),
            pinned: true,
            category: "验收".into(),
            created_at: core::now(),
            versions: vec![
                Snapshot {
                    id: "synthetic-image".into(),
                    text: "独立合成原文".into(),
                    kind: KIND_CLIPBOARD,
                    image: Some(ImageMeta {
                        sha256: sha,
                        width: 1,
                        height: 1,
                        byte_size: png.len() as u32,
                        format: "PNG".into(),
                        ..Default::default()
                    }),
                    formats: Some(Arc::new(ClipFormats {
                        rtf: b"{\\rtf1 proof}".to_vec(),
                        files: vec![r"C:\synthetic\never-read.txt".into()],
                        ..Default::default()
                    })),
                    sticky_at: 3,
                    label: "合成描述".into(),
                    ..Default::default()
                },
                Snapshot {
                    id: "synthetic-history".into(),
                    text: "较早原文".into(),
                    corrected: "改错原文".into(),
                    ..Default::default()
                },
            ],
            deletions: vec![Deletion {
                id: "synthetic-deletion".into(),
                snapshot_id: "synthetic-history".into(),
                at: 4,
                state: 1,
            }],
            ..Default::default()
        };
        create_legacy_log(dir, &chain);
    }

    #[test]
    fn compare_only_allows_ordinary_retention_and_new_data() {
        let root = TestDir::new();
        let dir = root.0.join("input");
        fixture(&dir);
        let mut before = open_store(&dir).unwrap().chains;
        let settings = open_settings(&dir).unwrap();
        let mut after = before.clone();
        before.insert(
            "old".into(),
            Arc::new(Chain {
                id: "old".into(),
                updated_at: 1,
                versions: vec![Snapshot::default()],
                ..Default::default()
            }),
        );
        assert_eq!(
            compare_retained(&before, &after, &settings).unwrap(),
            (2, 1, 0)
        );
        assert!(compare_retained(&before, &Chains::new(), &settings).is_err());
        let chain = Arc::make_mut(after.values_mut().next().unwrap());
        chain.versions.push(Snapshot {
            id: "new".into(),
            ..Default::default()
        });
        assert_eq!(
            compare_retained(&before, &after, &settings).unwrap(),
            (2, 1, 1)
        );
        Arc::make_mut(after.values_mut().next().unwrap()).versions[0].formats = None;
        assert!(compare_retained(&before, &after, &settings).is_err());
        assert!(compare(&dir, &dir).is_ok());
    }
    #[test]
    fn legacy_to_current_and_real_windows_archive_roundtrip() {
        let root = TestDir::new();
        let source = root.0.join("source");
        fixture(&source);
        let before = disk_hashes(&source).unwrap();
        let report = verify(&source).unwrap();
        assert_eq!(report.old_version, "GULOG001");
        assert_eq!(report.current_version, "GULOG002");
        assert_eq!(
            (
                report.chains,
                report.versions,
                report.favorites,
                report.categories
            ),
            (1, 2, 1, 3)
        );
        assert_eq!((report.images, report.referenced_images), (2, 1));
        assert_eq!(report.original_disk, before);
        assert_ne!(report.rewritten_records, report.original_disk.records);
        assert_eq!(disk_hashes(&source).unwrap(), before);
    }

    #[test]
    fn refuses_unmarked_input_without_creating_output() {
        let root = TestDir::new();
        let source = root.0.join("unmarked");
        fs::create_dir(&source).unwrap();
        assert!(verify(&source).unwrap_err().contains("授权标记"));
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 1);
    }

    #[test]
    fn damaged_legacy_log_is_repaired_only_in_its_independent_clone() {
        let root = TestDir::new();
        let source = root.0.join("source");
        fixture(&source);
        OpenOptions::new()
            .append(true)
            .open(source.join("records.dat"))
            .unwrap()
            .write_all(&[1, 2])
            .unwrap();
        let before = disk_hashes(&source).unwrap();
        let failure = verify(&source).unwrap_err();
        assert!(failure.contains("检测到日志修复"));
        assert_eq!(disk_hashes(&source).unwrap(), before);
        assert_eq!(inspect_flags(&source).unwrap(), 0);
    }
}
