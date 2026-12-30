//! Argon2id + AES-256-GCM + X25519 Public-Key Dropbox Vault.
//! Allows silent auto-lock that wipes private keys & plaintext from RAM while keeping
//! only the X25519 public key so background emergency capture continues sealing new inputs.
use super::{
    id,
    store::{encode_chain, Result},
    Chain,
};
use aes_gcm::{
    aead::{rand_core::RngCore, Aead, KeyInit, OsRng, Payload},
    Aes256Gcm, Nonce,
};
use argon2::{Algorithm, Argon2, Params, Version};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, OpenOptions},
    io::{Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Arc,
};
use x25519_dalek::{EphemeralSecret, PublicKey, StaticSecret};
use zeroize::{Zeroize, Zeroizing};

const KEY_MAGIC: &[u8; 8] = b"GUVLT001";
const DB_MAGIC: &[u8; 8] = b"GUVDB001";
const DROP_MAGIC: &[u8; 8] = b"GUDRP001";

#[derive(Clone, Copy, Debug)]
pub struct KdfParams {
    pub m_cost_kib: u32,
    pub t_cost: u32,
    pub p_cost: u32,
}

impl Default for KdfParams {
    fn default() -> Self {
        // OWASP interactive recommendation: 19 MiB RAM, 2 iterations, 1 lane.
        Self {
            m_cost_kib: 19_456,
            t_cost: 2,
            p_cost: 1,
        }
    }
}

struct UnlockedKeys {
    dek: Zeroizing<[u8; 32]>,
    secret: StaticSecret,
}

impl Drop for UnlockedKeys {
    fn drop(&mut self) {
        self.dek.zeroize();
    }
}

const REVOCATION_FILE: &str = "vault.revocations.json";

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct PendingRevocation {
    pub field_key: String,
    pub episode: String,
    pub chain_id: String,
    #[serde(default)]
    pub created_while_locked: bool,
    #[serde(default)]
    pub needs_unlocked_purge: bool,
}

pub fn load_pending_revocations(dir: &Path) -> Result<Vec<PendingRevocation>> {
    let path = dir.join(REVOCATION_FILE);
    if !path.try_exists().map_err(err)? {
        return Ok(Vec::new());
    }
    let raw = fs::read(&path).map_err(err)?;
    serde_json::from_slice(&raw).map_err(err)
}

pub fn save_pending_revocations(dir: &Path, items: &[PendingRevocation]) -> Result<()> {
    let path = dir.join(REVOCATION_FILE);
    if items.is_empty() {
        if path.try_exists().map_err(err)? {
            fs::remove_file(&path).map_err(err)?;
        }
        return Ok(());
    }
    let bytes = serde_json::to_vec(items).map_err(err)?;
    write_sealed(dir, REVOCATION_FILE, &bytes)
}

pub fn apply_revocations_to_chains(
    chains: &mut BTreeMap<String, Arc<Chain>>,
    revocations: &[PendingRevocation],
) -> usize {
    let mut removed = 0usize;
    for rev in revocations {
        if !rev.chain_id.is_empty() {
            if chains.get(&rev.chain_id).is_some_and(|c| !c.pinned) {
                chains.remove(&rev.chain_id);
                removed += 1;
            }
        } else if !rev.field_key.is_empty() {
            let before = chains.len();
            chains.retain(|_, c| c.pinned || c.field_key != rev.field_key);
            removed += before.saturating_sub(chains.len());
        }
    }
    removed
}

pub struct PasswordVault {
    dir: PathBuf,
    public_key: PublicKey,
    keys: Option<UnlockedKeys>,
    pub chains: BTreeMap<String, Arc<Chain>>,
    // Only ciphertext may survive a failed write after locking.
    pending_db: Option<Vec<u8>>,
    pending_mail: BTreeMap<String, Vec<u8>>,
    sealed_frame_index: Vec<(String, u64, usize)>,
    retry_offset: Option<u64>,
    pub unreadable_images: BTreeMap<String, String>,
    last_active_ms: u64,
    auto_lock_ms: u64,
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn derive_kek(password: &str, salt: &[u8; 16], params: KdfParams) -> Result<Zeroizing<[u8; 32]>> {
    let p = Params::new(params.m_cost_kib, params.t_cost, params.p_cost, Some(32)).map_err(err)?;
    let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, p);
    let mut out = Zeroizing::new([0u8; 32]);
    argon
        .hash_password_into(password.as_bytes(), salt, &mut *out)
        .map_err(err)?;
    Ok(out)
}

fn derive_dropbox_key(
    shared: &[u8; 32],
    eph_pk: &[u8; 32],
    recipient_pk: &[u8; 32],
) -> Zeroizing<[u8; 32]> {
    let mut hasher = Sha256::new();
    hasher.update(DROP_MAGIC);
    hasher.update(shared);
    hasher.update(eph_pk);
    hasher.update(recipient_pk);
    let digest = hasher.finalize();
    let mut key = Zeroizing::new([0u8; 32]);
    key.copy_from_slice(&digest);
    key
}

impl PasswordVault {
    pub fn is_configured(dir: &Path) -> bool {
        dir.join("vault.key").is_file()
    }

    pub fn create(
        dir: impl AsRef<Path>,
        password: &str,
        initial: impl IntoIterator<Item = Chain>,
        params: KdfParams,
        auto_lock_ms: u64,
        now_ms: u64,
    ) -> Result<Self> {
        if password.is_empty() {
            return Err("主密码不能为空".into());
        }
        let dir = dir.as_ref().to_owned();
        fs::create_dir_all(&dir).map_err(err)?;
        let mut dek = Zeroizing::new([0u8; 32]);
        OsRng.fill_bytes(&mut *dek);
        let secret = StaticSecret::random_from_rng(OsRng);
        let public_key = PublicKey::from(&secret);
        if dir.join("vault.key").try_exists().map_err(err)? {
            return Err("已有主密码库，不能重复创建".into());
        }
        let chains: BTreeMap<String, Arc<Chain>> = initial
            .into_iter()
            .map(|c| (c.id.clone(), Arc::new(c)))
            .collect();
        let vault = Self {
            dir,
            public_key,
            keys: Some(UnlockedKeys { dek, secret }),
            chains,
            pending_db: None,
            pending_mail: BTreeMap::new(),
            sealed_frame_index: Vec::new(),
            retry_offset: None,
            unreadable_images: BTreeMap::new(),
            last_active_ms: now_ms,
            auto_lock_ms,
        };
        vault.flush_unlocked()?;
        // vault.key is the startup marker. Publish it only after the database is durable.
        let keys = vault.keys.as_ref().unwrap();
        write_key_file(
            &vault.dir,
            password,
            &keys.dek,
            &keys.secret,
            &public_key,
            params,
        )?;
        Ok(vault)
    }

    /// Open an existing password vault in LOCKED state: zero private keys in RAM,
    /// yet immediately capable of sealing new captured text into the public-key dropbox!
    pub fn open_locked(dir: impl AsRef<Path>, auto_lock_ms: u64) -> Result<Self> {
        let dir = dir.as_ref().to_owned();
        let (_, _, public_key, _, _) = read_key_file(&dir)?;
        Ok(Self {
            dir,
            public_key,
            keys: None,
            chains: BTreeMap::new(),
            pending_db: None,
            pending_mail: BTreeMap::new(),
            sealed_frame_index: Vec::new(),
            retry_offset: None,
            unreadable_images: BTreeMap::new(),
            last_active_ms: 0,
            auto_lock_ms,
        })
    }

    pub fn is_locked(&self) -> bool {
        self.keys.is_none()
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn set_dir(&mut self, dir: PathBuf) {
        self.dir = dir;
    }

    pub fn dek(&self) -> Option<&[u8; 32]> {
        self.keys.as_ref().map(|k| &*k.dek)
    }

    pub fn secret_key_bytes(&self) -> Option<Zeroizing<[u8; 32]>> {
        self.keys
            .as_ref()
            .map(|k| Zeroizing::new(k.secret.to_bytes()))
    }

    pub fn seal_locked_image_bytes(&self, png: &[u8]) -> Result<Vec<u8>> {
        super::image_store::seal_locked_bytes(png, &self.public_key.to_bytes())
    }

    pub fn write_presealed_image(&self, sha256: &str, sealed_bytes: &[u8]) -> Result<()> {
        super::image_store::write_presealed_locked(&self.dir, sha256, sealed_bytes)
    }

    pub fn save_image(&self, sha256: &str, png: &[u8]) -> Result<()> {
        if let Some(keys) = &self.keys {
            super::image_store::save_dek(&self.dir, sha256, png, &keys.dek)
        } else {
            super::image_store::save_locked(&self.dir, sha256, png, &self.public_key.to_bytes())
        }
    }

    pub fn load_image(&self, sha256: &str) -> Result<Vec<u8>> {
        let sk = self.secret_key_bytes();
        super::image_store::load_or_unlock(&self.dir, sha256, self.dek(), sk.as_deref())
    }

    pub fn rekey_images_from_dpapi(&self) -> Result<usize> {
        let dek = self
            .dek()
            .ok_or_else(|| "票夹处于加密锁定状态".to_owned())?;
        super::image_store::rekey_dpapi_to_dek(&self.dir, dek)
    }

    pub fn rekey_images_to_dpapi(&self) -> Result<usize> {
        let dek = self
            .dek()
            .ok_or_else(|| "票夹处于加密锁定状态".to_owned())?;
        super::image_store::rekey_dek_to_dpapi(&self.dir, dek)
    }

    pub fn unlock_pending_images(&mut self) -> Result<super::image_store::UnlockImagesReport> {
        let Some(keys) = &self.keys else {
            return Err("票夹处于加密锁定状态".into());
        };
        let sk_bytes = Zeroizing::new(keys.secret.to_bytes());
        let report = super::image_store::unlock_pending_images(&self.dir, &sk_bytes, &keys.dek)?;
        self.unreadable_images.clear();
        for f in &report.failed {
            self.unreadable_images
                .insert(f.sha256.clone(), f.reason.clone());
        }
        Ok(report)
    }

    pub fn gc_images(&self) -> usize {
        let mut referenced: HashSet<String> = self
            .chains
            .values()
            .flat_map(|c| c.versions.iter())
            .filter_map(|s| s.image.as_ref())
            .filter(|im| !im.sha256.is_empty())
            .map(|im| im.sha256.clone())
            .collect();
        referenced.extend(self.unreadable_images.keys().cloned());
        super::image_store::gc(&self.dir, &referenced)
    }

    // Undo a temporary unlock used only to authorize a failed password or mode change.
    pub(crate) fn discard_unlock(&mut self) {
        self.keys = None;
        self.chains.clear();
        self.unreadable_images.clear();
    }

    pub fn public_key_bytes(&self) -> [u8; 32] {
        self.public_key.to_bytes()
    }

    pub fn touch(&mut self, now_ms: u64) {
        self.last_active_ms = now_ms;
    }

    pub fn set_auto_lock_ms(&mut self, auto_lock_ms: u64) {
        self.auto_lock_ms = auto_lock_ms;
    }

    /// Separate the key transition from storage availability. Retry the sealed image without the key.
    pub fn lock(&mut self) -> Result<()> {
        if !self.is_locked() {
            self.pending_db = Some(self.sealed_db()?);
            self.discard_unlock();
        }
        self.flush_pending()
    }

    pub fn check_idle_lock(&mut self, now_ms: u64) -> Result<bool> {
        if !self.is_locked()
            && self.auto_lock_ms > 0
            && now_ms.saturating_sub(self.last_active_ms) >= self.auto_lock_ms
        {
            self.lock()?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Record or update a chain regardless of lock state:
    /// - If unlocked: updates in-memory map and flushes encrypted DB.
    /// - If locked: seals `Chain` under ephemeral X25519 -> recipient public key and appends to `vault.dropbox`.
    pub fn record_chain(&mut self, chain: Chain) -> Result<()> {
        if self.is_locked() {
            self.seal_to_dropbox(&chain)
        } else {
            self.chains.insert(chain.id.clone(), Arc::new(chain));
            self.flush_unlocked()
        }
    }

    pub fn seal_to_dropbox(&mut self, chain: &Chain) -> Result<()> {
        self.queue_locked(chain)?;
        self.flush_pending()
    }

    pub(crate) fn queue_locked(&mut self, chain: &Chain) -> Result<()> {
        let frame = self.seal_chain(chain)?;
        self.queue_sealed(chain.id.clone(), frame);
        Ok(())
    }

    // Keep a pending image's rich content in the same encrypted mail format
    // as its final record until its separate image file is safely written.
    pub(crate) fn seal_chain(&self, chain: &Chain) -> Result<Vec<u8>> {
        let mut plain = Zeroizing::new(encode_chain(chain));
        let eph_sk = EphemeralSecret::random_from_rng(OsRng);
        let eph_pk = PublicKey::from(&eph_sk);
        let shared = Zeroizing::new(eph_sk.diffie_hellman(&self.public_key).to_bytes());
        if shared.iter().all(|&b| b == 0) {
            return Err("无效的公钥协商结果".into());
        }
        let eph_bytes = eph_pk.to_bytes();
        let rec_bytes = self.public_key.to_bytes();
        let msg_key = derive_dropbox_key(&shared, &eph_bytes, &rec_bytes);
        let cipher = Aes256Gcm::new_from_slice(&*msg_key).map_err(err)?;
        let mut nonce = [0u8; 12];
        OsRng.fill_bytes(&mut nonce);
        let ct = cipher
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: &plain,
                    aad: &eph_bytes,
                },
            )
            .map_err(err)?;
        plain.zeroize();

        let body_len = i32::try_from(32 + 12 + ct.len()).map_err(err)?;
        let mut frame = Vec::with_capacity(4 + body_len as usize);
        frame.extend_from_slice(&body_len.to_le_bytes());
        frame.extend_from_slice(&eph_bytes);
        frame.extend_from_slice(&nonce);
        frame.extend_from_slice(&ct);
        Ok(frame)
    }

    pub(crate) fn queue_sealed(&mut self, id: String, frame: Vec<u8>) {
        self.pending_mail.insert(id, frame);
    }

    pub(crate) fn open_sealed(&self, frame: &[u8]) -> Result<Chain> {
        let keys = self.keys.as_ref().ok_or("保险库仍锁定")?;
        let body = frame
            .get(4..)
            .filter(|b| b.len() >= 32 + 12 + 17)
            .ok_or("图片附加记录不完整")?;
        open_mail_body(body, &keys.secret, &self.public_key)
    }

    pub(crate) fn flush_pending(&mut self) -> Result<()> {
        if let Some(bytes) = &self.pending_db {
            write_sealed(&self.dir, "vault.dat", bytes)?;
            self.pending_db = None;
        }
        if self.pending_mail.is_empty() {
            return Ok(());
        }
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(self.dir.join("vault.dropbox"))
            .map_err(err)?;
        let len = file.metadata().map_err(err)?.len();
        // A short write or failed sync may have left a partial batch. Replay from its original offset.
        if let Some(offset) = self.retry_offset {
            if len < offset {
                return Err("加密信箱长度异常，停止写入".into());
            }
            file.set_len(offset).map_err(err)?;
        } else {
            self.retry_offset = Some(len);
        }
        file.seek(SeekFrom::End(0)).map_err(err)?;
        let mut cursor = self.retry_offset.unwrap_or(len);
        let mut new_entries = Vec::with_capacity(self.pending_mail.len());
        for (cid, frame) in &self.pending_mail {
            file.write_all(frame).map_err(err)?;
            new_entries.push((cid.clone(), cursor, frame.len()));
            cursor += frame.len() as u64;
        }
        file.sync_all().map_err(err)?;
        self.sealed_frame_index.extend(new_entries);
        self.retry_offset = None;
        self.pending_mail.clear();
        Ok(())
    }

    pub fn has_locked_chain(&self, chain_id: &str) -> bool {
        self.pending_mail.contains_key(chain_id)
            || self
                .sealed_frame_index
                .iter()
                .any(|(id, _, _)| id == chain_id)
    }

    /// Revoke a locked-state dropbox chain by ID without holding or using any private key.
    /// Removes unsent ciphertext from `pending_mail` and excises already-flushed frame bytes from `vault.dropbox`.
    pub fn revoke_locked_chain(&mut self, chain_id: &str) -> Result<bool> {
        let has_pending = self.pending_mail.contains_key(chain_id);
        let has_flushed = self
            .sealed_frame_index
            .iter()
            .any(|(id, _, _)| id == chain_id);
        if !has_flushed {
            return Ok(self.pending_mail.remove(chain_id).is_some());
        }
        let drop_path = self.dir.join("vault.dropbox");
        if !drop_path.try_exists().map_err(err)? {
            self.sealed_frame_index.retain(|(id, _, _)| id != chain_id);
            return Ok(self.pending_mail.remove(chain_id).is_some());
        }
        let raw = fs::read(&drop_path).map_err(err)?;
        let mut ranges: Vec<(usize, usize)> = self
            .sealed_frame_index
            .iter()
            .filter(|(id, _, _)| id == chain_id)
            .filter_map(|(_, off, len)| {
                let start = usize::try_from(*off).ok()?;
                let end = start.checked_add(*len)?;
                (end <= raw.len()).then_some((start, end))
            })
            .collect();
        if ranges.is_empty() {
            self.sealed_frame_index.retain(|(id, _, _)| id != chain_id);
            return Ok(self.pending_mail.remove(chain_id).is_some());
        }
        ranges.sort_unstable();
        let mut filtered = Vec::with_capacity(raw.len());
        let mut pos = 0usize;
        for (start, end) in &ranges {
            if *start >= pos {
                filtered.extend_from_slice(&raw[pos..*start]);
                pos = *end;
            }
        }
        if pos < raw.len() {
            filtered.extend_from_slice(&raw[pos..]);
        }
        if filtered.is_empty() {
            fs::remove_file(&drop_path).map_err(err)?;
        } else {
            write_sealed(&self.dir, "vault.dropbox", &filtered)?;
        }
        let mut removed = has_pending;
        self.pending_mail.remove(chain_id);
        let mut updated = Vec::with_capacity(self.sealed_frame_index.len());
        for (id, off, len) in std::mem::take(&mut self.sealed_frame_index) {
            if id == chain_id {
                removed = true;
                continue;
            }
            let shift: u64 = ranges
                .iter()
                .filter(|(_, end)| (*end as u64) <= off)
                .map(|(s, e)| (e - s) as u64)
                .sum();
            updated.push((id, off.saturating_sub(shift), len));
        }
        self.sealed_frame_index = updated;
        Ok(removed)
    }

    /// Unlock with master password, decrypt main vault DB, and merge all locked-state dropbox items.
    pub fn unlock(&mut self, password: &str, now_ms: u64) -> Result<usize> {
        let (salt, params, pk, header_aad, sealed) = read_key_file(&self.dir)?;
        let kek = derive_kek(password, &salt, params)?;
        let cipher = Aes256Gcm::new_from_slice(&*kek).map_err(err)?;
        let unwrapped = Zeroizing::new(
            cipher
                .decrypt(
                    Nonce::from_slice(&sealed[..12]),
                    Payload {
                        msg: &sealed[12..],
                        aad: &header_aad,
                    },
                )
                .map_err(|_| "主密码错误".to_owned())?,
        );
        if unwrapped.len() != 64 {
            return Err("密钥信封长度损坏".into());
        }
        let mut dek = Zeroizing::new([0u8; 32]);
        dek.copy_from_slice(&unwrapped[..32]);
        let mut sk_bytes = Zeroizing::new([0u8; 32]);
        sk_bytes.copy_from_slice(&unwrapped[32..64]);
        let secret = StaticSecret::from(*sk_bytes);
        if PublicKey::from(&secret) != pk {
            return Err("公私钥对校验不匹配".into());
        }

        self.flush_pending()?;
        let mut chains = load_db(&self.dir.join("vault.dat"), &dek)?;
        let merged = drain_dropbox(&self.dir.join("vault.dropbox"), &secret, &pk, &mut chains)?;
        let disk_revocations = load_pending_revocations(&self.dir)?;
        let revoked_count = apply_revocations_to_chains(&mut chains, &disk_revocations);
        if merged > 0 || revoked_count > 0 {
            let sealed = seal_db(&dek, &chains)?;
            write_sealed(&self.dir, "vault.dat", &sealed)?;
            if merged > 0 {
                fs::remove_file(self.dir.join("vault.dropbox")).map_err(err)?;
            }
        }
        if !disk_revocations.is_empty() {
            save_pending_revocations(&self.dir, &[])?;
        }
        self.sealed_frame_index.clear();
        let image_report =
            match super::image_store::unlock_pending_images(&self.dir, &sk_bytes, &dek) {
                Ok(report) => report,
                Err(e) => {
                    let mut report = super::image_store::UnlockImagesReport::default();
                    report.failed.push(super::image_store::PendingImageFailure {
                        sha256: "*".into(),
                        reason: format!("扫描锁定态图片目录失败：{e}"),
                        transient: true,
                    });
                    report
                }
            };
        self.unreadable_images.clear();
        let referenced: HashSet<&str> = chains
            .values()
            .flat_map(|c| c.versions.iter())
            .filter_map(|s| s.image.as_ref())
            .filter(|im| !im.sha256.is_empty())
            .map(|im| im.sha256.as_str())
            .collect();
        for f in image_report.failed {
            if f.sha256 == "*" || referenced.contains(f.sha256.as_str()) {
                self.unreadable_images.insert(f.sha256, f.reason);
            }
        }
        self.public_key = pk;
        self.keys = Some(UnlockedKeys { dek, secret });
        self.chains = chains;
        self.last_active_ms = now_ms;
        Ok(merged)
    }

    pub fn verify_password(&self, password: &str) -> Result<()> {
        let (salt, params, _, aad, sealed) = read_key_file(&self.dir)?;
        let kek = derive_kek(password, &salt, params)?;
        Aes256Gcm::new_from_slice(&*kek)
            .map_err(err)?
            .decrypt(
                Nonce::from_slice(&sealed[..12]),
                Payload {
                    msg: &sealed[12..],
                    aad: &aad,
                },
            )
            .map(|mut plain| plain.zeroize())
            .map_err(|_| "主密码错误".to_owned())
    }

    pub fn clear_filtered(&mut self, keep_favorites: bool) -> Result<()> {
        if self.is_locked() {
            return Err("请先解锁再清空记录".into());
        }
        let mut next = self.chains.clone();
        if keep_favorites {
            next.retain(|_, c| c.pinned);
        } else {
            next.clear();
        }
        let sealed = {
            let keys = self.keys.as_ref().unwrap();
            seal_db(&keys.dek, &next)?
        };
        write_sealed(&self.dir, "vault.dat", &sealed)?;
        self.chains = next;
        if keep_favorites {
            self.gc_images();
        } else {
            let _ = fs::remove_file(self.dir.join("vault.dropbox"));
            self.unreadable_images.clear();
            super::image_store::clear_all(&self.dir);
        }
        Ok(())
    }

    pub fn clear_all(&mut self) -> Result<()> {
        self.clear_filtered(false)
    }

    pub fn remove_files(dir: &Path) {
        for name in ["vault.key", "vault.dat", "vault.dropbox"] {
            let _ = fs::remove_file(dir.join(name));
        }
    }

    pub fn remove_files_with_images(dir: &Path) {
        Self::remove_files(dir);
        super::image_store::clear_all(dir);
    }

    pub fn change_password(
        &mut self,
        old_password: &str,
        new_password: &str,
        params: KdfParams,
        now_ms: u64,
    ) -> Result<()> {
        if new_password.is_empty() {
            return Err("新主密码不能为空".into());
        }
        let was_locked = self.is_locked();
        if was_locked {
            self.unlock(old_password, now_ms)?;
        } else {
            let (salt, old_params, _, aad, sealed) = read_key_file(&self.dir)?;
            let kek = derive_kek(old_password, &salt, old_params)?;
            Aes256Gcm::new_from_slice(&*kek)
                .map_err(err)?
                .decrypt(
                    Nonce::from_slice(&sealed[..12]),
                    Payload {
                        msg: &sealed[12..],
                        aad: &aad,
                    },
                )
                .map_err(|_| "原主密码错误".to_owned())?;
        }
        let keys = self.keys.as_ref().unwrap();
        let result = write_key_file(
            &self.dir,
            new_password,
            &keys.dek,
            &keys.secret,
            &self.public_key,
            params,
        );
        if was_locked && result.is_err() {
            self.discard_unlock();
        }
        result
    }

    pub fn flush_unlocked(&self) -> Result<()> {
        write_sealed(&self.dir, "vault.dat", &self.sealed_db()?)
    }

    fn sealed_db(&self) -> Result<Vec<u8>> {
        let Some(keys) = &self.keys else {
            return Err("票夹处于加密锁定状态".into());
        };
        seal_db(&keys.dek, &self.chains)
    }
}

fn seal_db(dek: &[u8; 32], chains: &BTreeMap<String, Arc<Chain>>) -> Result<Vec<u8>> {
    let cipher = Aes256Gcm::new_from_slice(dek).map_err(err)?;
    let mut out = Vec::from(DB_MAGIC.as_slice());
    for c in chains.values() {
        let plain = Zeroizing::new(encode_chain(c));
        let mut nonce = [0u8; 12];
        OsRng.fill_bytes(&mut nonce);
        let ct = cipher
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: &plain,
                    aad: DB_MAGIC,
                },
            )
            .map_err(err)?;
        let len = i32::try_from(12 + ct.len()).map_err(err)?;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ct);
    }
    Ok(out)
}

fn write_sealed(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let tmp = dir.join(format!("{name}.tmp-{}", id()));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&tmp)
        .map_err(err)?;
    let result = file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(err);
    drop(file);
    let result = result.and_then(|()| super::store::replace_file(&tmp, &dir.join(name)));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

fn write_key_file(
    dir: &Path,
    password: &str,
    dek: &[u8; 32],
    secret: &StaticSecret,
    public: &PublicKey,
    params: KdfParams,
) -> Result<()> {
    let mut salt = [0u8; 16];
    OsRng.fill_bytes(&mut salt);
    let kek = derive_kek(password, &salt, params)?;
    let mut header = Vec::with_capacity(68);
    header.extend_from_slice(KEY_MAGIC);
    header.extend_from_slice(&salt);
    header.extend_from_slice(&params.m_cost_kib.to_le_bytes());
    header.extend_from_slice(&params.t_cost.to_le_bytes());
    header.extend_from_slice(&params.p_cost.to_le_bytes());
    header.extend_from_slice(public.as_bytes());

    let mut plain_keys = Zeroizing::new([0u8; 64]);
    plain_keys[..32].copy_from_slice(dek);
    let sk = Zeroizing::new(secret.to_bytes());
    plain_keys[32..64].copy_from_slice(&*sk);

    let mut nonce = [0u8; 12];
    OsRng.fill_bytes(&mut nonce);
    let cipher = Aes256Gcm::new_from_slice(&*kek).map_err(err)?;
    let ct = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: &*plain_keys,
                aad: &header,
            },
        )
        .map_err(err)?;

    let mut full = header;
    full.extend_from_slice(&nonce);
    full.extend_from_slice(&ct);
    write_sealed(dir, "vault.key", &full)
}

type KeyFileParts = ([u8; 16], KdfParams, PublicKey, Vec<u8>, Vec<u8>);

fn read_key_file(dir: &Path) -> Result<KeyFileParts> {
    let bytes = fs::read(dir.join("vault.key")).map_err(err)?;
    if bytes.len() != 68 + 12 + 64 + 16 || &bytes[..8] != KEY_MAGIC {
        return Err("主密码密钥文件无效".into());
    }
    let salt: [u8; 16] = bytes[8..24].try_into().unwrap();
    let m_cost_kib = u32::from_le_bytes(bytes[24..28].try_into().unwrap());
    let t_cost = u32::from_le_bytes(bytes[28..32].try_into().unwrap());
    let p_cost = u32::from_le_bytes(bytes[32..36].try_into().unwrap());
    let pk_bytes: [u8; 32] = bytes[36..68].try_into().unwrap();
    Ok((
        salt,
        KdfParams {
            m_cost_kib,
            t_cost,
            p_cost,
        },
        PublicKey::from(pk_bytes),
        bytes[..68].to_vec(),
        bytes[68..].to_vec(),
    ))
}

fn decode_plain_chain(plain: &[u8]) -> Result<Chain> {
    super::store::decode_encoded_chain(plain)
}

/// Validate the encrypted database framing without requiring the master
/// password.  This catches truncation and trailing partial frames during
/// transition cleanup. Authentication still happens when the user unlocks.
pub fn validate_db_structure(path: &Path) -> Result<()> {
    let bytes = fs::read(path).map_err(err)?;
    if bytes.len() < 8 || &bytes[..8] != DB_MAGIC {
        return Err("加密数据库文件头无效".into());
    }
    let mut pos = 8usize;
    while bytes.len() - pos >= 4 {
        let n = i32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap());
        pos += 4;
        if n < 29 || n as usize > bytes.len() - pos {
            return Err("主密码库记录不完整，已保留原文件".into());
        }
        pos += n as usize;
    }
    if pos != bytes.len() {
        return Err("主密码库末尾不完整，已保留原文件".into());
    }
    Ok(())
}

fn load_db(path: &Path, dek: &[u8; 32]) -> Result<BTreeMap<String, Arc<Chain>>> {
    let mut out = BTreeMap::new();
    let bytes = fs::read(path).map_err(err)?;
    if bytes.len() < 8 || &bytes[..8] != DB_MAGIC {
        return Err("加密数据库文件头无效".into());
    }
    let cipher = Aes256Gcm::new_from_slice(dek).map_err(err)?;
    let mut pos = 8usize;
    while bytes.len() - pos >= 4 {
        let n = i32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap());
        pos += 4;
        if n < 29 || n as usize > bytes.len() - pos {
            return Err("主密码库记录不完整，已保留原文件".into());
        }
        let frame = &bytes[pos..pos + n as usize];
        pos += n as usize;
        let plain = cipher
            .decrypt(
                Nonce::from_slice(&frame[..12]),
                Payload {
                    msg: &frame[12..],
                    aad: DB_MAGIC,
                },
            )
            .map_err(|_| "主密码库校验失败，已保留原文件".to_owned())?;
        let chain = decode_plain_chain(&Zeroizing::new(plain))?;
        out.insert(chain.id.clone(), Arc::new(chain));
    }
    if pos != bytes.len() {
        return Err("主密码库末尾不完整，已保留原文件".into());
    }
    Ok(out)
}

fn open_mail_body(frame: &[u8], secret: &StaticSecret, public: &PublicKey) -> Result<Chain> {
    let rec_bytes = public.to_bytes();
    let eph_bytes: [u8; 32] = frame[..32].try_into().unwrap();
    let nonce = &frame[32..44];
    let ct = &frame[44..];
    let shared = Zeroizing::new(
        secret
            .diffie_hellman(&PublicKey::from(eph_bytes))
            .to_bytes(),
    );
    let msg_key = derive_dropbox_key(&shared, &eph_bytes, &rec_bytes);
    let cipher = Aes256Gcm::new_from_slice(&*msg_key).map_err(err)?;
    let plain = cipher
        .decrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: ct,
                aad: &eph_bytes,
            },
        )
        .map_err(|_| "加密信箱校验失败，已保留原文件".to_owned())?;
    decode_plain_chain(&Zeroizing::new(plain))
}

fn drain_dropbox(
    path: &Path,
    secret: &StaticSecret,
    public: &PublicKey,
    chains: &mut BTreeMap<String, Arc<Chain>>,
) -> Result<usize> {
    if !path.try_exists().map_err(err)? {
        return Ok(0);
    }
    let bytes = fs::read(path).map_err(err)?;
    let (mut pos, mut merged) = (0usize, 0usize);
    while bytes.len() - pos >= 4 {
        let n = i32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap());
        pos += 4;
        if n < 32 + 12 + 17 || n as usize > bytes.len() - pos {
            return Err("加密信箱记录不完整，已保留原文件".into());
        }
        let frame = &bytes[pos..pos + n as usize];
        pos += n as usize;
        let chain = open_mail_body(frame, secret, public)?;
        chains.insert(chain.id.clone(), Arc::new(chain));
        merged += 1;
    }
    if pos != bytes.len() {
        return Err("加密信箱末尾不完整，已保留原文件".into());
    }
    Ok(merged)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_mail_batch_replays_only_unconfirmed_frames() {
        let dir = std::env::temp_dir().join(format!("globalundo-batch-{}", id()));
        let mut v = PasswordVault::create(
            &dir,
            "test",
            [],
            KdfParams {
                m_cost_kib: 64,
                t_cost: 1,
                p_cost: 1,
            },
            0,
            0,
        )
        .unwrap();
        v.lock().unwrap();
        let chain = |name: &str| Chain {
            id: name.into(),
            ..Default::default()
        };
        v.seal_to_dropbox(&chain("accepted")).unwrap();
        let path = dir.join("vault.dropbox");
        let prefix = fs::read(&path).unwrap();
        v.queue_locked(&chain("b")).unwrap();
        v.queue_locked(&chain("c")).unwrap();
        // Recreate the exact file and queue state left by a write stopping halfway through frame c.
        v.retry_offset = Some(prefix.len() as u64);
        let c = &v.pending_mail["c"];
        let partial = [&prefix[..], &v.pending_mail["b"], &c[..c.len() / 2]].concat();
        fs::write(&path, partial).unwrap();
        v.flush_pending().unwrap();
        assert!(fs::read(&path).unwrap().starts_with(&prefix));
        assert_eq!(v.unlock("test", 1).unwrap(), 3);
        assert_eq!(v.chains.len(), 3);
        drop(v);
        fs::remove_dir_all(dir).unwrap();
    }
}
