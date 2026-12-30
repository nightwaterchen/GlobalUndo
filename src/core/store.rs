use super::{id, Chain, ClipFormats, Deletion, ImageMeta, Snapshot};
use crate::platform::crypto;
use aes_gcm::{
    aead::{rand_core::RngCore, Aead, AeadInPlace, KeyInit, OsRng, Payload},
    Aes256Gcm, Nonce, Tag,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, OpenOptions},
    io::{BufWriter, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

const LEGACY_MAGIC: &[u8; 8] = b"GULOG001";
const MAGIC: &[u8; 8] = b"GULOG002";
const TAG_LAST_USED: i32 = 0x4755_4c31;
const TAG_IMAGE_META: i32 = 0x4755_4d31;
const TAG_CLIP_FORMATS: i32 = 0x4755_4631;
const TAG_ITEM_METADATA: i32 = 0x4755_5331;
type RecordNonce = [u8; 12];
pub type Result<T> = std::result::Result<T, String>;

fn error(e: impl std::fmt::Display) -> String {
    e.to_string()
}

pub struct Store {
    pub chains: BTreeMap<String, Arc<Chain>>,
    pub revision: u64,
    disk: Option<Disk>,
    in_memory: bool,
    bytes: u64,
    dirty: BTreeSet<String>,
    rewrite: bool,
    retry_pending: bool,
    recovered_from_damage: bool,
}

struct Disk {
    path: PathBuf,
    cipher: Option<Aes256Gcm>,
    header: Vec<u8>,
    bytes: u64,
    saved: BTreeMap<String, SavedChain>,
    live_bytes: u64,
    repair: bool,
    compact_pending: bool,
}

struct SavedChain {
    chain: Arc<Chain>,
    nonce: RecordNonce,
    size: u64,
}

pub(crate) struct WriteBatch {
    disk: Disk,
    changes: Vec<(String, Option<Arc<Chain>>)>,
    rewrite: bool,
}

pub(crate) struct WriteOutcome {
    batch: WriteBatch,
    result: Result<u64>,
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let disk = Disk::open(path.as_ref().to_owned())?;
        let recovered_from_damage = disk.repair;
        let chains = disk
            .saved
            .iter()
            .map(|(k, v)| (k.clone(), v.chain.clone()))
            .collect();
        Ok(Self {
            chains,
            revision: 0,
            bytes: disk.bytes,
            disk: Some(disk),
            in_memory: false,
            dirty: BTreeSet::new(),
            rewrite: false,
            retry_pending: false,
            recovered_from_damage,
        })
    }
    pub fn in_memory(chains: BTreeMap<String, Arc<Chain>>) -> Self {
        Self {
            chains,
            revision: 1,
            bytes: 0,
            disk: None,
            in_memory: true,
            dirty: BTreeSet::new(),
            rewrite: false,
            retry_pending: false,
            recovered_from_damage: false,
        }
    }
    pub(crate) fn has_changes(&self) -> bool {
        self.rewrite || !self.dirty.is_empty()
    }
    pub(crate) fn acknowledge_snapshot(&mut self, revision: u64) {
        if self.revision == revision {
            self.dirty.clear();
            self.rewrite = false;
        }
    }
    pub fn upsert(&mut self, chain: Chain) {
        self.dirty.insert(chain.id.clone());
        self.chains.insert(chain.id.clone(), Arc::new(chain));
        self.revision += 1;
    }
    pub fn delete(&mut self, id: &str) {
        self.chains.remove(id);
        self.dirty.insert(id.into());
        self.revision += 1;
    }
    pub(crate) fn clear_pending_filtered(&mut self, keep_favorites: bool) {
        if keep_favorites {
            self.chains.retain(|_, c| c.pinned);
        } else {
            self.chains.clear();
        }
        self.dirty.clear();
        self.rewrite = true;
        self.revision += 1;
    }
    pub(crate) fn clear_pending(&mut self) {
        self.clear_pending_filtered(false);
    }
    pub fn clear_filtered(&mut self, keep_favorites: bool) -> Result<()> {
        self.clear_pending_filtered(keep_favorites);
        self.clear_sidecars_and_flush()
    }
    pub fn clear(&mut self) -> Result<()> {
        self.clear_filtered(false)
    }
    pub(crate) fn clear_sidecars_and_flush(&mut self) -> Result<()> {
        let dir = self
            .disk
            .as_ref()
            .and_then(|d| d.path.parent().map(Path::to_owned));
        self.flush()?;
        if let Some(dir) = dir {
            clean_sidecars(&dir);
        }
        Ok(())
    }
    pub fn file_bytes(&self) -> u64 {
        self.bytes
    }

    /// True when opening this store observed and repaired a truncated or
    /// authenticated-damaged log.  Callers must avoid destructive sidecar
    /// or image GC until the remaining references have been reviewed.
    pub fn was_repaired(&self) -> bool {
        self.recovered_from_damage
    }
    pub fn flush(&mut self) -> Result<()> {
        if let Some(batch) = self.prepare_flush()? {
            self.finish_flush(batch.write())?;
        }
        Ok(())
    }
    pub(crate) fn flush_retry_pending(&self) -> bool {
        self.retry_pending
    }
    pub(crate) fn prepare_flush(&mut self) -> Result<Option<WriteBatch>> {
        if self.in_memory {
            self.dirty.clear();
            self.rewrite = false;
            return Ok(None);
        }
        let Some(disk) = &self.disk else {
            return Err("正在保存日志".into());
        };
        if self.dirty.is_empty() && !self.rewrite && !disk.compact_pending {
            return Ok(None);
        }
        let rewrite = std::mem::take(&mut self.rewrite) || disk.header.starts_with(LEGACY_MAGIC);
        let dirty = std::mem::take(&mut self.dirty);
        let changes = if rewrite || disk.bytes == 0 {
            self.chains
                .iter()
                .map(|(k, c)| (k.clone(), Some(c.clone())))
                .collect()
        } else {
            dirty
                .into_iter()
                .map(|k| {
                    let c = self.chains.get(&k).cloned();
                    (k, c)
                })
                .collect()
        };
        Ok(Some(WriteBatch {
            disk: self.disk.take().unwrap(),
            changes,
            rewrite,
        }))
    }
    pub(crate) fn finish_flush(&mut self, outcome: WriteOutcome) -> Result<u64> {
        let WriteOutcome { batch, result } = outcome;
        if result.is_err() && !self.rewrite {
            self.rewrite = batch.rewrite;
            self.dirty
                .extend(batch.changes.into_iter().map(|(id, _)| id));
        }
        self.retry_pending = result.is_err();
        self.bytes = batch.disk.bytes;
        self.disk = Some(batch.disk);
        result
    }
    pub fn compact(&mut self) -> Result<()> {
        self.rewrite = true;
        self.flush()
    }
    pub fn mark_rewrite(&mut self) {
        self.rewrite = true;
        self.revision += 1;
    }
}

pub(crate) fn clean_sidecars_checked(dir: &Path) -> Result<()> {
    let entries = fs::read_dir(dir).map_err(|e| format!("无法扫描日志旁文件：{e}"))?;
    let mut failed = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("无法读取日志旁文件项：{e}"))?;
        if let Some(name) = entry.file_name().to_str() {
            if name.starts_with("records.dat.corrupt-") || name.starts_with("records.tmp-") {
                if let Err(e) = fs::remove_file(entry.path()) {
                    failed.push(format!("{name}: {e}"));
                }
            }
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(format!("旧日志旁文件无法清理：{}", failed.join("；")))
    }
}

pub(crate) fn clean_sidecars(dir: &Path) {
    let _ = clean_sidecars_checked(dir);
}

impl WriteBatch {
    pub(crate) fn write(mut self) -> WriteOutcome {
        let result = self.disk.write(&self.changes, self.rewrite);
        WriteOutcome {
            batch: self,
            result,
        }
    }
}

impl Disk {
    fn open(path: PathBuf) -> Result<Self> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(error)?;
        }
        let mut disk = Self {
            path,
            cipher: None,
            header: Vec::new(),
            bytes: 0,
            saved: BTreeMap::new(),
            live_bytes: 0,
            repair: false,
            compact_pending: false,
        };
        if !disk.path.exists() {
            return Ok(disk);
        }
        let mut bytes = fs::read(&disk.path).map_err(error)?;
        let (header_end, cipher) = {
            let mut r = Reader {
                bytes: &bytes,
                pos: 0,
            };
            let magic = r.take(8)?;
            if magic != MAGIC && magic != LEGACY_MAGIC {
                return Err("日志文件标识无效，原文件未修改".into());
            }
            let n = r.i32()?;
            if !(1..=65536).contains(&n) {
                return Err("日志密钥长度无效，原文件未修改".into());
            }
            let key = crypto::unprotect(r.take(n as usize)?)?;
            let cipher = Aes256Gcm::new_from_slice(&key)
                .map_err(|_| "日志密钥无法使用，原文件未修改".to_owned())?;
            (r.pos, cipher)
        };
        disk.header = bytes[..header_end].to_vec();
        let aad: [u8; 8] = disk.header[..8].try_into().unwrap();
        let (mut pos, mut good, mut damaged) = (header_end, header_end, false);
        while bytes.len() - good >= 4 {
            let n = i32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap());
            pos += 4;
            if n < 29 || n as usize > bytes.len() - pos {
                break;
            }
            let n = n as usize;
            let nonce: RecordNonce = bytes[pos..pos + 12].try_into().unwrap();
            let tag = Tag::clone_from_slice(&bytes[pos + n - 16..pos + n]);
            let ct = &mut bytes[pos + 12..pos + n - 16];
            pos += n;
            if cipher
                .decrypt_in_place_detached(Nonce::from_slice(&nonce), &aad, ct, &tag)
                .map_err(error)
                .and_then(|()| disk.apply(ct, nonce))
                .is_err()
            {
                damaged = true;
            }
            good = pos;
        }
        disk.cipher = Some(cipher);
        disk.bytes = bytes.len() as u64;
        if damaged || good < bytes.len() {
            disk.repair = true;
            fs::copy(
                &disk.path,
                disk.path.with_extension(format!("dat.corrupt-{}", id())),
            )
            .map_err(error)?;
            if damaged {
                disk.compact_saved()?;
            } else {
                let file = OpenOptions::new()
                    .write(true)
                    .open(&disk.path)
                    .map_err(error)?;
                file.set_len(good as u64).map_err(error)?;
                file.sync_all().map_err(error)?;
                disk.bytes = good as u64;
            }
        }
        Ok(disk)
    }

    fn write(&mut self, changes: &[(String, Option<Arc<Chain>>)], rewrite: bool) -> Result<u64> {
        if rewrite || self.bytes == 0 {
            return self.replace(changes.iter().filter_map(|(_, c)| c.as_ref()));
        }
        let (mut bytes, mut saved) = (Vec::new(), Vec::new());
        let cipher = self.cipher.as_ref().unwrap();
        for (id, chain) in changes {
            let prev = self.saved.get(id);
            let entry = if let Some(c) = chain {
                if prev.is_some_and(|old| old.chain == *c) {
                    continue;
                }
                let plain = prev
                    .and_then(|old| encode_delta(c, old))
                    .unwrap_or_else(|| encode_chain(c));
                let entry = seal(cipher, &plain)?;
                saved.push((id, Some(SavedChain::new(c.clone(), &entry))));
                entry
            } else if prev.is_some() {
                let mut plain = vec![2];
                put_string(&mut plain, id);
                saved.push((id, None));
                seal(cipher, &plain)?
            } else {
                continue;
            };
            bytes.extend(entry);
        }
        let written = bytes.len() as u64;
        if !bytes.is_empty() || self.repair {
            self.append(&bytes)?;
            for (id, chain) in saved {
                self.update_saved(id, chain);
            }
        }
        let live = self.header.len() as u64 + self.live_bytes;
        self.compact_pending |= self.bytes > 65536 && self.bytes > live * 2;
        if self.compact_pending {
            return self.compact_saved().map(|c| written + c);
        }
        Ok(written)
    }

    fn append(&mut self, bytes: &[u8]) -> Result<()> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.path)
            .map_err(error)?;
        let actual = file.metadata().map_err(error)?.len();
        if self.repair && actual >= self.bytes {
            file.set_len(self.bytes).map_err(error)?;
            file.sync_all().map_err(error)?;
            self.repair = false;
        } else if actual != self.bytes {
            return Err("日志长度发生外部变化，已停止写入".into());
        }
        file.seek(SeekFrom::Start(self.bytes)).map_err(error)?;
        if let Err(e) = file.write_all(bytes).and_then(|_| file.sync_all()) {
            self.repair = true;
            return Err(error(e));
        }
        self.bytes += bytes.len() as u64;
        Ok(())
    }

    fn apply(&mut self, plain: &[u8], nonce: RecordNonce) -> Result<()> {
        let mut r = Reader {
            bytes: plain,
            pos: 0,
        };
        let op = r.byte()?;
        let chain = match op {
            1 | 3 => decode_chain(&mut r, op == 3)?,
            2 => {
                let id = r.string()?;
                self.update_saved(&id, None);
                return Ok(());
            }
            4 if self.header.starts_with(MAGIC) => decode_delta(&mut r, &self.saved)?,
            _ => return Err("未知日志操作".into()),
        };
        let size = chain_size(&chain);
        let id = chain.id.clone();
        self.update_saved(
            &id,
            Some(SavedChain {
                chain: Arc::new(chain),
                nonce,
                size,
            }),
        );
        Ok(())
    }

    fn update_saved(&mut self, id: &str, chain: Option<SavedChain>) {
        let old = if let Some(c) = chain {
            self.live_bytes += c.size;
            self.saved.insert(id.into(), c)
        } else {
            self.saved.remove(id)
        };
        if let Some(old) = old {
            self.live_bytes -= old.size;
        }
    }

    fn compact_saved(&mut self) -> Result<u64> {
        let chains: Vec<_> = self.saved.values().map(|s| s.chain.clone()).collect();
        self.replace(chains.iter())
    }

    fn replace<'a>(&mut self, chains: impl Iterator<Item = &'a Arc<Chain>>) -> Result<u64> {
        let mut key = [0; 32];
        OsRng.fill_bytes(&mut key);
        let blob = crypto::protect(&key)?;
        let mut header = MAGIC.to_vec();
        header.extend((blob.len() as i32).to_le_bytes());
        header.extend(blob);
        let cipher = Aes256Gcm::new_from_slice(&key).map_err(error)?;
        let tmp = self.path.with_extension(format!("tmp-{}", id()));
        let result = (|| {
            let file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&tmp)
                .map_err(error)?;
            let mut writer = BufWriter::with_capacity(64 * 1024, file);
            writer.write_all(&header).map_err(error)?;
            let mut saved = BTreeMap::new();
            for chain in chains {
                let entry = seal(&cipher, &encode_chain(chain))?;
                writer.write_all(&entry).map_err(error)?;
                saved.insert(chain.id.clone(), SavedChain::new(chain.clone(), &entry));
            }
            let file = writer.into_inner().map_err(error)?;
            file.sync_all().map_err(error)?;
            let bytes = file.metadata().map_err(error)?.len();
            drop(file);
            match fs::metadata(&self.path) {
                Ok(m)
                    if self.bytes != 0
                        && (m.len() == self.bytes || self.repair && m.len() > self.bytes) => {}
                Err(e) if self.bytes == 0 && e.kind() == std::io::ErrorKind::NotFound => {}
                Ok(_) => return Err("日志长度发生外部变化，已停止写入".into()),
                Err(e) => return Err(error(e)),
            }
            replace_file(&tmp, &self.path)?;
            self.bytes = bytes;
            self.cipher = Some(cipher);
            self.header = header;
            self.live_bytes = saved.values().map(|s| s.size).sum();
            self.saved = saved;
            self.repair = false;
            self.compact_pending = false;
            Ok(bytes)
        })();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result
    }
}

impl SavedChain {
    fn new(chain: Arc<Chain>, entry: &[u8]) -> Self {
        Self {
            size: chain_size(&chain),
            nonce: entry[4..16].try_into().unwrap(),
            chain,
        }
    }
}

fn seal(cipher: &Aes256Gcm, plain: &[u8]) -> Result<Vec<u8>> {
    let mut nonce = [0; 12];
    OsRng.fill_bytes(&mut nonce);
    let data = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: plain,
                aad: MAGIC,
            },
        )
        .map_err(error)?;
    let size = i32::try_from(12 + data.len()).map_err(error)?;
    let mut out = Vec::with_capacity(4 + 12 + data.len());
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&data);
    Ok(out)
}

pub(crate) fn replace_file(from: &Path, to: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        core::PCWSTR,
        Win32::Storage::FileSystem::{
            MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        },
    };
    let a: Vec<_> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let b: Vec<_> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        MoveFileExW(
            PCWSTR(a.as_ptr()),
            PCWSTR(b.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
        .map_err(error)
    }
}

fn put_string(out: &mut Vec<u8>, s: &str) {
    put_bytes(out, s.as_bytes());
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    let mut n = bytes.len() as u32;
    while n >= 128 {
        out.push(n as u8 | 128);
        n >>= 7;
    }
    out.push(n as u8);
    out.extend_from_slice(bytes);
}

pub fn encode_chain(chain: &Chain) -> Vec<u8> {
    let mut out = Vec::with_capacity(chain_size(chain) as usize);
    out.push(3);
    encode_chain_body(&mut out, chain, chain.versions.iter());
    out
}

pub(crate) fn decode_encoded_chain(plain: &[u8]) -> Result<Chain> {
    let mut r = Reader {
        bytes: plain,
        pos: 0,
    };
    match r.byte()? {
        1 => decode_chain(&mut r, false),
        3 => decode_chain(&mut r, true),
        _ => Err("未知加密记录格式".into()),
    }
}

fn encode_delta(chain: &Chain, prev: &SavedChain) -> Option<Vec<u8>> {
    let changed: Vec<_> = chain
        .versions
        .iter()
        .enumerate()
        .filter(|&(i, s)| prev.chain.versions.get(i) != Some(s))
        .collect();
    if changed.len() == chain.versions.len() {
        return None;
    }
    let mut out = vec![4];
    put_string(&mut out, &chain.id);
    out.extend_from_slice(&prev.nonce);
    out.extend_from_slice(&(chain.versions.len() as i32).to_le_bytes());
    out.extend_from_slice(&(changed.len() as i32).to_le_bytes());
    for (index, _) in &changed {
        out.extend_from_slice(&(*index as i32).to_le_bytes());
    }
    encode_chain_body(&mut out, chain, changed.into_iter().map(|(_, s)| s));
    (out.len() + 32 < chain_size(chain) as usize).then_some(out)
}

fn decode_delta(r: &mut Reader<'_>, saved: &BTreeMap<String, SavedChain>) -> Result<Chain> {
    let id = r.string()?;
    let nonce = r.take(12)?;
    let prev = saved
        .get(&id)
        .filter(|s| s.nonce == nonce)
        .ok_or_else(|| "日志增量缺少对应的基础条目".to_owned())?;
    let (count, changed) = (r.count()?, r.count()?);
    if changed > count || count > prev.chain.versions.len() + changed {
        return Err("日志增量版本计数无效".into());
    }
    let mut indices = Vec::with_capacity(changed);
    for _ in 0..changed {
        let idx = r.count()?;
        if idx >= count || indices.last().is_some_and(|&last| last >= idx) {
            return Err("日志增量版本索引无效".into());
        }
        indices.push(idx);
    }
    let mut chain = decode_chain(r, true)?;
    if chain.id != id || chain.versions.len() != changed || r.pos != r.bytes.len() {
        return Err("日志增量记录无效".into());
    }
    let mut it = indices
        .into_iter()
        .zip(std::mem::take(&mut chain.versions))
        .peekable();
    for idx in 0..count {
        if it.peek().is_some_and(|&(next, _)| next == idx) {
            chain.versions.push(it.next().unwrap().1);
        } else {
            chain.versions.push(
                prev.chain
                    .versions
                    .get(idx)
                    .ok_or("日志增量缺少版本")?
                    .clone(),
            );
        }
    }
    Ok(chain)
}

fn encode_chain_body<'a>(
    w: &mut Vec<u8>,
    c: &Chain,
    versions: impl ExactSizeIterator<Item = &'a Snapshot> + Clone,
) {
    for s in [&c.id, &c.app, &c.title, &c.field, &c.field_key]
        .into_iter()
        .take(1)
    {
        put_string(w, s);
    }
    w.extend_from_slice(&c.created_at.to_le_bytes());
    w.extend_from_slice(&c.updated_at.to_le_bytes());
    w.push(c.pinned as u8);
    for s in [&c.app, &c.title, &c.field, &c.field_key] {
        put_string(w, s);
    }
    w.extend_from_slice(&(versions.len() as i32).to_le_bytes());
    for s in versions.clone() {
        put_string(w, &s.id);
        w.push(s.kind);
        w.extend_from_slice(&s.created_at.to_le_bytes());
        w.extend_from_slice(&s.seen_at.to_le_bytes());
        for t in [
            &*s.text,
            &s.app,
            &s.title,
            &s.field,
            &s.event_id,
            &s.context_before,
            &s.context_after,
            &s.source_id,
        ] {
            put_string(w, t);
        }
        w.extend_from_slice(&s.source_start.to_le_bytes());
    }
    w.extend_from_slice(&(c.deletions.len() as i32).to_le_bytes());
    for d in &c.deletions {
        put_string(w, &d.id);
        put_string(w, &d.snapshot_id);
        w.extend_from_slice(&d.at.to_le_bytes());
        w.push(d.state);
    }
    w.extend_from_slice(&0x47554931i32.to_le_bytes());
    for s in versions.clone() {
        w.extend_from_slice(&s.input_observed_at.unwrap_or(0).to_le_bytes());
    }
    if c.use_count > 0 {
        w.extend_from_slice(&0x47555531i32.to_le_bytes());
        w.extend_from_slice(&c.use_count.to_le_bytes());
    }
    if versions.clone().any(|s| !s.corrected.is_empty()) {
        w.extend_from_slice(&0x47555431i32.to_le_bytes());
        for s in versions.clone() {
            put_string(w, &s.corrected);
        }
    }
    if !c.category.is_empty() {
        w.extend_from_slice(&0x47554331i32.to_le_bytes());
        put_string(w, &c.category);
    }
    if c.last_used_at > 0 {
        w.extend_from_slice(&TAG_LAST_USED.to_le_bytes());
        w.extend_from_slice(&c.last_used_at.to_le_bytes());
    }
    if versions.clone().any(|s| s.image.is_some()) {
        w.extend_from_slice(&TAG_IMAGE_META.to_le_bytes());
        w.extend_from_slice(&(versions.len() as i32).to_le_bytes());
        for s in versions.clone() {
            match &s.image {
                None => w.push(0),
                Some(im) => {
                    w.push(1);
                    put_string(w, &im.sha256);
                    w.extend_from_slice(&im.width.to_le_bytes());
                    w.extend_from_slice(&im.height.to_le_bytes());
                    w.extend_from_slice(&im.byte_size.to_le_bytes());
                    put_string(w, &im.format);
                    put_string(w, &im.source_path);
                }
            }
        }
    }
    if versions.clone().any(|s| s.formats.is_some()) {
        w.extend_from_slice(&TAG_CLIP_FORMATS.to_le_bytes());
        w.extend_from_slice(&(versions.len() as i32).to_le_bytes());
        for s in versions.clone() {
            match &s.formats {
                None => w.push(0),
                Some(formats) => {
                    w.push(1);
                    put_bytes(w, &formats.html);
                    put_bytes(w, &formats.rtf);
                    w.extend_from_slice(&(formats.files.len() as i32).to_le_bytes());
                    for path in &formats.files {
                        put_string(w, path);
                    }
                }
            }
        }
    }
    if versions
        .clone()
        .any(|s| s.sticky_at != 0 || !s.label.is_empty())
    {
        w.extend_from_slice(&TAG_ITEM_METADATA.to_le_bytes());
        for s in versions {
            w.extend_from_slice(&s.sticky_at.to_le_bytes());
            put_string(w, &s.label);
        }
    }
}

fn chain_size(c: &Chain) -> u64 {
    let bytes_sz = |n: usize| {
        let l = n as u64;
        l + if l < 128 {
            1
        } else if l < 16384 {
            2
        } else if l < 2_097_152 {
            3
        } else if l < 268_435_456 {
            4
        } else {
            5
        }
    };
    let str_sz = |t: &str| bytes_sz(t.len());
    let extra = (if c.use_count > 0 { 8 } else { 0 })
        + (if !c.category.is_empty() {
            4 + str_sz(&c.category)
        } else {
            0
        })
        + (if c.last_used_at > 0 { 12 } else { 0 })
        + (if c.versions.iter().any(|s| !s.corrected.is_empty()) {
            4 + c.versions.iter().map(|s| str_sz(&s.corrected)).sum::<u64>()
        } else {
            0
        })
        + (if c.versions.iter().any(|s| s.image.is_some()) {
            8 + c
                .versions
                .iter()
                .map(|s| match &s.image {
                    None => 1,
                    Some(im) => {
                        13 + str_sz(&im.sha256) + str_sz(&im.format) + str_sz(&im.source_path)
                    }
                })
                .sum::<u64>()
        } else {
            0
        })
        + (if c.versions.iter().any(|s| s.formats.is_some()) {
            8 + c
                .versions
                .iter()
                .map(|s| match &s.formats {
                    None => 1,
                    Some(f) => {
                        5 + bytes_sz(f.html.len())
                            + bytes_sz(f.rtf.len())
                            + f.files.iter().map(|p| str_sz(p)).sum::<u64>()
                    }
                })
                .sum::<u64>()
        } else {
            0
        })
        + (if c
            .versions
            .iter()
            .any(|s| s.sticky_at != 0 || !s.label.is_empty())
        {
            4 + c.versions.iter().map(|s| 8 + str_sz(&s.label)).sum::<u64>()
        } else {
            0
        });
    let base: u64 = 62
        + extra
        + str_sz(&c.id)
        + str_sz(&c.app)
        + str_sz(&c.title)
        + str_sz(&c.field)
        + str_sz(&c.field_key);
    let vers: u64 = c
        .versions
        .iter()
        .map(|s| {
            29 + str_sz(&s.text)
                + str_sz(&s.id)
                + str_sz(&s.app)
                + str_sz(&s.title)
                + str_sz(&s.field)
                + str_sz(&s.event_id)
                + str_sz(&s.context_before)
                + str_sz(&s.context_after)
                + str_sz(&s.source_id)
        })
        .sum();
    let dels: u64 = c
        .deletions
        .iter()
        .map(|d| 9 + str_sz(&d.id) + str_sz(&d.snapshot_id))
        .sum();
    base + vers + dels
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if n > self.bytes.len() - self.pos {
            return Err("日志条目被截断".into());
        }
        let s = &self.bytes[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
    fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn i32(&mut self) -> Result<i32> {
        Ok(i32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn i64(&mut self) -> Result<i64> {
        Ok(i64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn count(&mut self) -> Result<usize> {
        let n = self.i32()?;
        (0..=1_000_000)
            .contains(&n)
            .then_some(n as usize)
            .ok_or_else(|| "日志计数无效".into())
    }
    fn string(&mut self) -> Result<String> {
        std::str::from_utf8(self.blob()?)
            .map(str::to_owned)
            .map_err(error)
    }
    fn blob(&mut self) -> Result<&'a [u8]> {
        let mut n = 0u32;
        for shift in (0..35).step_by(7) {
            let b = self.byte()?;
            if shift == 28 && b > 15 {
                return Err("字符串长度无效".into());
            }
            n |= ((b & 127) as u32) << shift;
            if b < 128 {
                return self.take(n as usize);
            }
        }
        Err("字符串长度无效".into())
    }
}

fn decode_chain(r: &mut Reader<'_>, origins: bool) -> Result<Chain> {
    let mut c = Chain {
        id: r.string()?,
        created_at: r.i64()?,
        updated_at: r.i64()?,
        pinned: r.byte()? != 0,
        app: r.string()?,
        title: r.string()?,
        field: r.string()?,
        field_key: r.string()?,
        ..Default::default()
    };
    let v_len = r.count()?;
    c.versions.reserve(v_len.min(1024));
    for _ in 0..v_len {
        let mut s = Snapshot {
            id: r.string()?,
            kind: r.byte()?,
            created_at: r.i64()?,
            seen_at: r.i64()?,
            text: r.string()?.into(),
            app: r.string()?,
            title: r.string()?,
            field: r.string()?,
            event_id: r.string()?,
            context_before: r.string()?,
            context_after: r.string()?,
            source_start: -1,
            ..Default::default()
        };
        if origins {
            s.source_id = r.string()?;
            s.source_start = r.i32()?;
        }
        c.versions.push(s);
    }
    let d_len = r.count()?;
    c.deletions.reserve(d_len.min(1024));
    for _ in 0..d_len {
        c.deletions.push(Deletion {
            id: r.string()?,
            snapshot_id: r.string()?,
            at: r.i64()?,
            state: r.byte()?,
        });
    }
    while r.bytes.len() - r.pos >= 4 {
        match r.i32()? {
            0x47554931 => {
                for s in &mut c.versions {
                    let t = r.i64()?;
                    s.input_observed_at = (t != 0).then_some(t);
                }
            }
            0x47555531 => {
                c.use_count = u32::from_le_bytes(r.take(4)?.try_into().unwrap());
            }
            0x47555431 => {
                for s in &mut c.versions {
                    s.corrected = r.string()?;
                }
            }
            0x47554331 => {
                c.category = r.string()?;
            }
            TAG_LAST_USED => {
                c.last_used_at = r.i64()?;
            }
            TAG_IMAGE_META => {
                let n = r.count()?;
                if n != c.versions.len() {
                    return Err("图片元数据版本数量不匹配".into());
                }
                for s in &mut c.versions {
                    match r.byte()? {
                        0 => s.image = None,
                        1 => {
                            let sha256 = r.string()?;
                            let width = u32::from_le_bytes(r.take(4)?.try_into().unwrap());
                            let height = u32::from_le_bytes(r.take(4)?.try_into().unwrap());
                            let byte_size = u32::from_le_bytes(r.take(4)?.try_into().unwrap());
                            let format = r.string()?;
                            let source_path = r.string()?;
                            s.image = Some(ImageMeta {
                                sha256,
                                width,
                                height,
                                byte_size,
                                format,
                                source_path,
                            });
                        }
                        _ => return Err("图片元数据标记无效".into()),
                    }
                }
            }
            TAG_CLIP_FORMATS => {
                if r.count()? != c.versions.len() {
                    return Err("剪贴板格式版本数量不匹配".into());
                }
                for s in &mut c.versions {
                    match r.byte()? {
                        0 => s.formats = None,
                        1 => {
                            let html = r.blob()?.to_vec();
                            let rtf = r.blob()?.to_vec();
                            let n = r.count()?;
                            let mut files = Vec::with_capacity(n.min(1024));
                            for _ in 0..n {
                                files.push(r.string()?);
                            }
                            s.formats = Some(Arc::new(ClipFormats { html, rtf, files }));
                        }
                        _ => return Err("剪贴板格式标记无效".into()),
                    }
                }
            }
            TAG_ITEM_METADATA => {
                for s in &mut c.versions {
                    s.sticky_at = r.i64()?;
                    s.label = r.string()?;
                }
            }
            _ => break,
        }
    }
    Ok(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_path() -> PathBuf {
        std::env::temp_dir()
            .join(format!("globalundo-store-{}", id()))
            .join("records.dat")
    }

    #[test]
    fn isolated_clip_formats_and_item_metadata_roundtrip_delta() {
        let path = test_path();
        let mut store = Store::open(&path).unwrap();
        let mut chain = Chain {
            id: "rich-delta".into(),
            versions: vec![
                Snapshot {
                    id: "large".into(),
                    text: "保留不变版本".repeat(1024).into(),
                    ..Default::default()
                },
                Snapshot {
                    id: "rich".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        // Existing binary records omit all new tags.
        let legacy = encode_chain(&chain);
        assert_eq!(decode_encoded_chain(&legacy).unwrap(), chain);
        assert!(!legacy
            .windows(4)
            .any(|tag| tag == TAG_CLIP_FORMATS.to_le_bytes()
                || tag == TAG_ITEM_METADATA.to_le_bytes()));
        let legacy_snapshot_json = serde_json::to_value(&chain.versions[1]).unwrap();
        let mut legacy_snapshot_json = legacy_snapshot_json.as_object().unwrap().clone();
        for key in ["Formats", "StickyAt", "Label"] {
            legacy_snapshot_json.remove(key);
        }
        assert_eq!(
            serde_json::from_value::<Snapshot>(legacy_snapshot_json.into()).unwrap(),
            chain.versions[1]
        );
        store.upsert(chain.clone());
        store.flush().unwrap();
        let first_size = store.file_bytes();
        chain.versions[1].formats = Some(Arc::new(ClipFormats {
            html: b"<b>sample</b>".repeat(8),
            rtf: b"{\\rtf1 \\bin3 b\0c}".to_vec(),
            files: vec![r"C:\测试\文件.txt".into(), r"D:\folder".into()],
        }));
        chain.versions[1].sticky_at = 33;
        chain.versions[1].label = "标题".into();
        assert_eq!(encode_chain(&chain).len() as u64 + 32, chain_size(&chain));
        assert_eq!(decode_encoded_chain(&encode_chain(&chain)).unwrap(), chain);
        store.upsert(chain.clone());
        store.flush().unwrap();
        assert!(store.file_bytes() - first_size < 1024);
        drop(store);
        let mut reopened = Store::open(&path).unwrap();
        assert_eq!(reopened.chains[&chain.id].as_ref(), &chain);
        chain.versions[1].formats = None;
        chain.versions[1].sticky_at = 0;
        chain.versions[1].label.clear();
        reopened.upsert(chain.clone());
        reopened.flush().unwrap();
        drop(reopened);
        assert_eq!(
            Store::open(&path).unwrap().chains[&chain.id].as_ref(),
            &chain
        );
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn delta_reuses_unchanged_versions_and_reopens() {
        let path = test_path();
        let mut store = Store::open(&path).unwrap();
        let mut chain = Chain {
            id: "multi-version".into(),
            versions: vec![
                Snapshot {
                    id: "original".into(),
                    text: "原始内容😀".repeat(4096).into(),
                    ..Default::default()
                },
                Snapshot {
                    id: "revision".into(),
                    text: "修改".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        store.upsert(chain.clone());
        store.flush().unwrap();
        let full = store.file_bytes();
        let (mut updated, mut rejected, mut last) = (0, 0, 0);
        for at in 1..=3 {
            if at == 2 {
                chain.versions[1].text = "新版".into();
            } else {
                chain.pinned = !chain.pinned;
            }
            chain.updated_at = at;
            store.upsert(chain.clone());
            store.flush().unwrap();
            match at {
                1 => updated = store.file_bytes(),
                2 => rejected = store.file_bytes(),
                _ => last = store.file_bytes(),
            }
        }
        assert!(last - full < 1024);
        assert_eq!(
            Store::open(&path).unwrap().chains[&chain.id].as_ref(),
            &chain
        );

        let mut bytes = fs::read(&path).unwrap();
        bytes[rejected as usize - 1] ^= 0x80;
        fs::write(&path, bytes).unwrap();
        let repaired = Store::open(&path).unwrap();
        assert_eq!(repaired.chains[&chain.id].updated_at, 1);
        assert!(repaired.file_bytes() < updated);
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 2);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn failed_batch_retries_latest_state_and_clear_can_be_retried() {
        let path = test_path();
        let mut store = Store::open(&path).unwrap();
        let mut chain = Chain {
            id: "edit".into(),
            ..Default::default()
        };
        store.upsert(chain.clone());
        store.flush().unwrap();

        let hidden = path.with_extension("backup");
        fs::rename(&path, &hidden).unwrap();
        chain.pinned = true;
        store.upsert(chain.clone());
        let batch = store.prepare_flush().unwrap().unwrap();
        assert!(store.prepare_flush().is_err());
        chain.updated_at = 42;
        store.upsert(chain.clone());
        assert!(store.finish_flush(batch.write()).is_err());
        assert!(store.flush_retry_pending());

        fs::rename(&hidden, &path).unwrap();
        store.flush().unwrap();
        assert!(!store.flush_retry_pending());
        assert_eq!(
            Store::open(&path).unwrap().chains[&chain.id].as_ref(),
            &chain
        );

        store.clear_pending();
        let batch = store.prepare_flush().unwrap().unwrap();
        let dir = path.parent().unwrap();
        let moved = dir.with_extension("backup");
        fs::rename(dir, &moved).unwrap();
        assert!(store.finish_flush(batch.write()).is_err());
        fs::rename(moved, dir).unwrap();
        store.clear().unwrap();
        assert!(Store::open(&path).unwrap().chains.is_empty());
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn successful_batch_keeps_new_mutations_pending() {
        let path = test_path();
        let mut store = Store::open(&path).unwrap();
        let mut chain = Chain {
            id: "changed".into(),
            ..Default::default()
        };
        let removed = Chain {
            id: "removed".into(),
            ..Default::default()
        };
        store.upsert(chain.clone());
        store.upsert(removed.clone());
        let first = store.prepare_flush().unwrap().unwrap();
        chain.updated_at = 42;
        store.upsert(chain.clone());
        store.delete(&removed.id);
        store.finish_flush(first.write()).unwrap();
        store.flush().unwrap();
        let loaded = Store::open(&path).unwrap();
        assert_eq!(loaded.chains.len(), 1);
        assert_eq!(loaded.chains[&chain.id].as_ref(), &chain);

        chain.updated_at = 43;
        store.upsert(chain);
        let second = store.prepare_flush().unwrap().unwrap();
        store.clear_pending();
        store.upsert(removed.clone());
        store.finish_flush(second.write()).unwrap();
        store.flush().unwrap();
        let loaded = Store::open(&path).unwrap();
        assert_eq!(loaded.chains.len(), 1);
        assert_eq!(loaded.chains[&removed.id].as_ref(), &removed);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn image_meta_and_last_used_tags_roundtrip_full_and_delta_with_exact_size() {
        let path = test_path();
        let mut store = Store::open(&path).unwrap();
        let img1 = ImageMeta {
            sha256: "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90".into(),
            width: 1920,
            height: 1080,
            byte_size: 245_760,
            format: "png".into(),
            source_path: "D:\\Captures\\shot1.png".into(),
        };
        let img2 = ImageMeta {
            sha256: "ff00112233445566778899aabbccddeeff00112233445566778899aabbccddee".into(),
            width: 800,
            height: 600,
            byte_size: 92_100,
            format: "dib".into(),
            source_path: String::new(),
        };
        let mut chain = Chain {
            id: "img-delta-chain".into(),
            created_at: 100,
            updated_at: 200,
            pinned: true,
            use_count: 3,
            last_used_at: 500,
            category: "常用截图".into(),
            app: "剪贴板".into(),
            title: "设计稿".into(),
            field: "剪贴板".into(),
            field_key: "clipboard".into(),
            versions: vec![
                Snapshot {
                    id: "v0".into(),
                    kind: 10,
                    created_at: 100,
                    seen_at: 150,
                    text: "大段文本确保增量编码显著短于全量记录".repeat(256).into(),
                    image: Some(img1.clone()),
                    ..Default::default()
                },
                Snapshot {
                    id: "v1".into(),
                    kind: 10,
                    created_at: 90,
                    seen_at: 95,
                    text: "无图旧版本".into(),
                    corrected: "修正".into(),
                    image: None,
                    ..Default::default()
                },
            ],
            deletions: vec![],
        };
        assert_eq!(encode_chain(&chain).len() as u64 + 32, chain_size(&chain));

        let plain_legacy = Chain {
            id: "plain-no-tags".into(),
            versions: vec![Snapshot {
                id: "p0".into(),
                text: "普通文字".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(
            encode_chain(&plain_legacy).len() as u64 + 32,
            chain_size(&plain_legacy)
        );
        assert!(!encode_chain(&plain_legacy)
            .windows(4)
            .any(|w| w == TAG_LAST_USED.to_le_bytes() || w == TAG_IMAGE_META.to_le_bytes()));

        store.upsert(chain.clone());
        store.upsert(plain_legacy.clone());
        store.flush().unwrap();
        let initial_bytes = store.file_bytes();

        // Delta 1: zero changed versions, only `last_used_at` updated (`op = 4` with `changed = 0`).
        chain.last_used_at = 999;
        chain.updated_at = 999;
        store.upsert(chain.clone());
        store.flush().unwrap();
        let after_meta_delta = store.file_bytes();
        assert!(after_meta_delta - initial_bytes < 512);

        // Delta 2: v1 gains `ImageMeta` while large v0 stays unchanged (`op = 4` with `changed = 1`).
        chain.versions[1].image = Some(img2);
        chain.last_used_at = 1500;
        assert_eq!(encode_chain(&chain).len() as u64 + 32, chain_size(&chain));
        store.upsert(chain.clone());
        store.flush().unwrap();
        assert!(store.file_bytes() - after_meta_delta < 640);

        let reopened = Store::open(&path).unwrap();
        assert_eq!(reopened.chains[&chain.id].as_ref(), &chain);
        assert_eq!(reopened.chains[&plain_legacy.id].as_ref(), &plain_legacy);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
