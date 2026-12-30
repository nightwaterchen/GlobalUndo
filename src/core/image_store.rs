//! Encrypted sidecar PNG storage under `<data_dir>/images/<sha256>.bin`.
//! Supports three envelope modes matching the main store / password vault state:
//! - `GUIMG001`: Keyless Windows DPAPI-wrapped random per-image AES-256-GCM key.
//! - `GUVIM001`: Unlocked PasswordVault DEK AES-256-GCM envelope.
//! - `GUDIM001`: Locked PasswordVault X25519 public-key dropbox envelope.

use super::{id, store::replace_file};
use crate::platform::crypto;
use aes_gcm::{
    aead::{rand_core::RngCore, Aead, KeyInit, OsRng, Payload},
    Aes256Gcm, Nonce,
};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};
use x25519_dalek::{EphemeralSecret, PublicKey, StaticSecret};
use zeroize::Zeroizing;

pub const DPAPI_MAGIC: &[u8; 8] = b"GUIMG001";
pub const DEK_MAGIC: &[u8; 8] = b"GUVIM001";
pub const DROP_MAGIC: &[u8; 8] = b"GUDIM001";

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

pub fn is_valid_sha256(sha256: &str) -> bool {
    if sha256.is_empty() || sha256.len() > 128 || !sha256.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return false;
    }
    let upper = sha256.to_ascii_uppercase();
    !matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

pub fn images_dir(dir: &Path) -> PathBuf {
    dir.join("images")
}

pub fn image_path(dir: &Path, sha256: &str) -> Result<PathBuf, String> {
    if !is_valid_sha256(sha256) {
        return Err("图片哈希文件名无效".into());
    }
    Ok(images_dir(dir).join(format!("{sha256}.bin")))
}

pub fn has_image(dir: &Path, sha256: &str) -> bool {
    image_path(dir, sha256).is_ok_and(|p| p.is_file())
}

fn derive_locked_image_key(
    shared: &[u8; 32],
    eph_pub: &[u8; 32],
    recipient_pub: &[u8; 32],
) -> Zeroizing<[u8; 32]> {
    let mut hasher = Sha256::new();
    hasher.update(DROP_MAGIC);
    hasher.update(shared);
    hasher.update(eph_pub);
    hasher.update(recipient_pub);
    let digest = hasher.finalize();
    let mut key = Zeroizing::new([0u8; 32]);
    key.copy_from_slice(&digest);
    key
}

fn encode_dpapi(png: &[u8]) -> Result<Vec<u8>, String> {
    let mut key = Zeroizing::new([0u8; 32]);
    OsRng.fill_bytes(&mut *key);
    let dpapi_blob = crypto::protect(&*key)?;
    let dpapi_len = u32::try_from(dpapi_blob.len()).map_err(err)?;
    let cipher = Aes256Gcm::new_from_slice(&*key).map_err(err)?;
    let mut nonce = [0u8; 12];
    OsRng.fill_bytes(&mut nonce);
    let ct = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: png,
                aad: DPAPI_MAGIC,
            },
        )
        .map_err(err)?;

    let mut out = Vec::with_capacity(8 + 4 + dpapi_blob.len() + 12 + ct.len());
    out.extend_from_slice(DPAPI_MAGIC);
    out.extend_from_slice(&dpapi_len.to_le_bytes());
    out.extend_from_slice(&dpapi_blob);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    Ok(out)
}

fn decode_dpapi(bytes: &[u8]) -> Result<Vec<u8>, String> {
    if bytes.len() < 12 || &bytes[..8] != DPAPI_MAGIC {
        return Err("DPAPI 图片文件头无效".into());
    }
    let dpapi_len = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
    if !(1..=65536).contains(&dpapi_len) || bytes.len() < 12 + dpapi_len + 12 + 16 {
        return Err("DPAPI 图片密钥段损坏".into());
    }
    let key = Zeroizing::new(crypto::unprotect(&bytes[12..12 + dpapi_len])?);
    let cipher =
        Aes256Gcm::new_from_slice(&key).map_err(|_| "DPAPI 图片密钥长度无效".to_owned())?;
    let nonce_start = 12 + dpapi_len;
    let nonce = &bytes[nonce_start..nonce_start + 12];
    let ct = &bytes[nonce_start + 12..];
    cipher
        .decrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: ct,
                aad: DPAPI_MAGIC,
            },
        )
        .map_err(|_| "DPAPI 图片校验失败".to_owned())
}

fn encode_dek(png: &[u8], dek: &[u8; 32]) -> Result<Vec<u8>, String> {
    let cipher = Aes256Gcm::new_from_slice(dek).map_err(err)?;
    let mut nonce = [0u8; 12];
    OsRng.fill_bytes(&mut nonce);
    let ct = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: png,
                aad: DEK_MAGIC,
            },
        )
        .map_err(err)?;

    let mut out = Vec::with_capacity(8 + 12 + ct.len());
    out.extend_from_slice(DEK_MAGIC);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    Ok(out)
}

fn decode_dek(bytes: &[u8], dek: &[u8; 32]) -> Result<Vec<u8>, String> {
    if bytes.len() < 8 + 12 + 16 || &bytes[..8] != DEK_MAGIC {
        return Err("加密库图片文件格式无效".into());
    }
    let cipher = Aes256Gcm::new_from_slice(dek).map_err(err)?;
    cipher
        .decrypt(
            Nonce::from_slice(&bytes[8..20]),
            Payload {
                msg: &bytes[20..],
                aad: DEK_MAGIC,
            },
        )
        .map_err(|_| "加密库图片校验失败".to_owned())
}

fn encode_locked(png: &[u8], recipient_pub: &[u8; 32]) -> Result<Vec<u8>, String> {
    let recipient = PublicKey::from(*recipient_pub);
    let eph_sk = EphemeralSecret::random_from_rng(OsRng);
    let eph_pk = PublicKey::from(&eph_sk);
    let shared = Zeroizing::new(eph_sk.diffie_hellman(&recipient).to_bytes());
    if shared.iter().all(|&b| b == 0) {
        return Err("无效的公钥协商结果".into());
    }
    let eph_bytes = eph_pk.to_bytes();
    let key = derive_locked_image_key(&shared, &eph_bytes, recipient_pub);
    let cipher = Aes256Gcm::new_from_slice(&*key).map_err(err)?;
    let mut nonce = [0u8; 12];
    OsRng.fill_bytes(&mut nonce);
    let ct = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: png,
                aad: &eph_bytes,
            },
        )
        .map_err(err)?;

    let mut out = Vec::with_capacity(8 + 32 + 12 + ct.len());
    out.extend_from_slice(DROP_MAGIC);
    out.extend_from_slice(&eph_bytes);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    Ok(out)
}

fn decode_locked(
    bytes: &[u8],
    secret: &StaticSecret,
    recipient_pub: &[u8; 32],
) -> Result<Zeroizing<Vec<u8>>, String> {
    if bytes.len() < 8 + 32 + 12 + 16 || &bytes[..8] != DROP_MAGIC {
        return Err("锁定态图片信封不完整".into());
    }
    let eph_bytes: [u8; 32] = bytes[8..40].try_into().unwrap();
    let nonce = &bytes[40..52];
    let ct = &bytes[52..];
    let shared = Zeroizing::new(
        secret
            .diffie_hellman(&PublicKey::from(eph_bytes))
            .to_bytes(),
    );
    if shared.iter().all(|&b| b == 0) {
        return Err("无效的公钥协商结果".into());
    }
    let key = derive_locked_image_key(&shared, &eph_bytes, recipient_pub);
    let cipher = Aes256Gcm::new_from_slice(&*key).map_err(err)?;
    let plain = cipher
        .decrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: ct,
                aad: &eph_bytes,
            },
        )
        .map_err(|_| "锁定态图片校验失败".to_owned())?;
    Ok(Zeroizing::new(plain))
}

fn read_magic(path: &Path) -> Option<([u8; 8], u64)> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let mut magic = [0u8; 8];
    file.read_exact(&mut magic).ok()?;
    Some((magic, len))
}

fn write_atomic(img_dir: &Path, target: &Path, stem: &str, bytes: &[u8]) -> Result<(), String> {
    fs::create_dir_all(img_dir).map_err(err)?;
    let tmp = img_dir.join(format!("{stem}.tmp-{}", id()));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&tmp)
        .map_err(err)?;
    let res = file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(err);
    drop(file);
    let res = res.and_then(|()| replace_file(&tmp, target));
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

pub fn save_dpapi(dir: &Path, sha256: &str, png: &[u8]) -> Result<(), String> {
    let target = image_path(dir, sha256)?;
    let bytes = encode_dpapi(png)?;
    write_atomic(&images_dir(dir), &target, sha256, &bytes)
}

pub fn save_dek(dir: &Path, sha256: &str, png: &[u8], dek: &[u8; 32]) -> Result<(), String> {
    let target = image_path(dir, sha256)?;
    let bytes = encode_dek(png, dek)?;
    write_atomic(&images_dir(dir), &target, sha256, &bytes)
}

pub fn seal_locked_bytes(png: &[u8], recipient_pub: &[u8; 32]) -> Result<Vec<u8>, String> {
    encode_locked(png, recipient_pub)
}

pub fn write_presealed_locked(dir: &Path, sha256: &str, sealed_bytes: &[u8]) -> Result<(), String> {
    if sealed_bytes.len() < 8 + 32 + 12 + 16 || &sealed_bytes[..8] != DROP_MAGIC {
        return Err("锁定态待写图片密文格式无效".into());
    }
    let target = image_path(dir, sha256)?;
    // A previously committed DEK image may be reused while the vault is
    // locked, but only when its complete encoded length still matches the
    // new payload.  This catches the common truncated-file case without
    // requiring the private key that is intentionally unavailable while
    // locked.
    let expected_dek_len = sealed_bytes.len().saturating_sub(32) as u64;
    if read_magic(&target).is_some_and(|(m, len)| {
        (&m == DEK_MAGIC && len == expected_dek_len)
            || (&m == DROP_MAGIC && len == sealed_bytes.len() as u64)
    }) {
        return Ok(());
    }
    write_atomic(&images_dir(dir), &target, sha256, sealed_bytes)
}

pub fn save_locked(
    dir: &Path,
    sha256: &str,
    png: &[u8],
    recipient_pub: &[u8; 32],
) -> Result<(), String> {
    let target = image_path(dir, sha256)?;
    let expected_dek_len = (8 + 12 + 16 + png.len()) as u64;
    let expected_drop_len = (8 + 32 + 12 + 16 + png.len()) as u64;
    let supplied_hash = format!("{:x}", Sha256::digest(png));
    let hash_matches = supplied_hash.eq_ignore_ascii_case(sha256);
    if read_magic(&target).is_some_and(|(m, len)| {
        (&m == DEK_MAGIC
            && ((hash_matches && len == expected_dek_len)
                || (!hash_matches && len >= (8 + 12 + 16) as u64)))
            || (&m == DROP_MAGIC
                && ((hash_matches && len == expected_drop_len)
                    || (!hash_matches && len >= (8 + 32 + 12 + 16) as u64)))
    }) {
        return Ok(());
    }
    let bytes = encode_locked(png, recipient_pub)?;
    write_atomic(&images_dir(dir), &target, sha256, &bytes)
}

pub fn load(dir: &Path, sha256: &str, dek: Option<&[u8; 32]>) -> Result<Vec<u8>, String> {
    load_or_unlock(dir, sha256, dek, None)
}

pub fn load_or_unlock(
    dir: &Path,
    sha256: &str,
    dek: Option<&[u8; 32]>,
    secret_key_bytes: Option<&[u8; 32]>,
) -> Result<Vec<u8>, String> {
    let target = image_path(dir, sha256)?;
    let bytes = fs::read(&target).map_err(err)?;
    if bytes.len() < 8 {
        return Err("图片加密文件过短".into());
    }
    match &bytes[..8] {
        b"GUIMG001" => decode_dpapi(&bytes),
        b"GUVIM001" => {
            let dek = dek.ok_or_else(|| "票夹处于加密锁定状态，无法读取图片".to_owned())?;
            decode_dek(&bytes, dek)
        }
        b"GUDIM001" => {
            let (Some(dek), Some(sk_bytes)) = (dek, secret_key_bytes) else {
                return Err("图片处于锁定信箱状态，请先解锁主密码".into());
            };
            let secret = StaticSecret::from(*sk_bytes);
            let recipient_pub = PublicKey::from(&secret).to_bytes();
            let plain = decode_locked(&bytes, &secret, &recipient_pub)?;
            if let Ok(sealed) = encode_dek(&plain, dek) {
                let _ = write_atomic(&images_dir(dir), &target, sha256, &sealed);
            }
            Ok(plain.to_vec())
        }
        _ => Err("未知的图片加密文件头".into()),
    }
}

fn bin_stem(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let stem = name.strip_suffix(".bin")?;
    is_valid_sha256(stem).then(|| stem.to_owned())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingImageFailure {
    pub sha256: String,
    pub reason: String,
    pub transient: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UnlockImagesReport {
    pub unlocked: usize,
    pub failed: Vec<PendingImageFailure>,
}

fn read_magic_checked(path: &Path) -> Result<Option<([u8; 8], u64)>, String> {
    let mut file = File::open(path).map_err(err)?;
    let len = file.metadata().map_err(err)?.len();
    if len < 8 {
        return Ok(None);
    }
    let mut magic = [0u8; 8];
    file.read_exact(&mut magic).map_err(err)?;
    Ok(Some((magic, len)))
}

pub fn unlock_pending_images(
    dir: &Path,
    secret_key_bytes: &[u8; 32],
    dek: &[u8; 32],
) -> Result<UnlockImagesReport, String> {
    let img_dir = images_dir(dir);
    if !img_dir.exists() {
        return Ok(UnlockImagesReport::default());
    }
    let secret = StaticSecret::from(*secret_key_bytes);
    let recipient_pub = PublicKey::from(&secret).to_bytes();
    let mut report = UnlockImagesReport::default();
    for entry in fs::read_dir(&img_dir).map_err(err)? {
        let entry = entry.map_err(err)?;
        let path = entry.path();
        let Some(stem) = bin_stem(&path) else {
            continue;
        };
        let magic = match read_magic_checked(&path) {
            Ok(Some((m, _))) => m,
            Ok(None) => {
                report.failed.push(PendingImageFailure {
                    sha256: stem,
                    reason: "图片加密文件过短".into(),
                    transient: false,
                });
                continue;
            }
            Err(e) => {
                report.failed.push(PendingImageFailure {
                    sha256: stem,
                    reason: format!("图片文件暂时不可读：{e}"),
                    transient: true,
                });
                continue;
            }
        };
        if &magic != DROP_MAGIC {
            continue;
        }
        let raw = match fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                report.failed.push(PendingImageFailure {
                    sha256: stem,
                    reason: format!("图片文件暂时不可读：{e}"),
                    transient: true,
                });
                continue;
            }
        };
        let plain = match decode_locked(&raw, &secret, &recipient_pub) {
            Ok(p) => p,
            Err(e) => {
                report.failed.push(PendingImageFailure {
                    sha256: stem,
                    reason: e,
                    transient: false,
                });
                continue;
            }
        };
        let sealed = match encode_dek(&plain, dek) {
            Ok(s) => s,
            Err(e) => {
                report.failed.push(PendingImageFailure {
                    sha256: stem,
                    reason: e,
                    transient: false,
                });
                continue;
            }
        };
        if let Err(e) = write_atomic(&img_dir, &path, &stem, &sealed) {
            report.failed.push(PendingImageFailure {
                sha256: stem,
                reason: format!("图片升级写盘失败：{e}"),
                transient: true,
            });
            continue;
        }
        report.unlocked += 1;
    }
    Ok(report)
}

#[derive(Clone, Debug, Default)]
pub struct GcReport {
    pub removed: usize,
    pub failed: Vec<(String, String)>,
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

fn is_sharing_or_lock_error(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(32) | Some(33) | Some(5))
        || e.kind() == std::io::ErrorKind::PermissionDenied
}

/// Scan `images/` and return all `.bin` stems encrypted with vault keys (`DEK_MAGIC` or `DROP_MAGIC`).
/// Returns `Err` if the directory or any `.bin` file cannot be inspected.
pub fn scan_vault_encrypted_images(dir: &Path) -> Result<Vec<String>, String> {
    let img_dir = images_dir(dir);
    if !img_dir.exists() {
        return Ok(Vec::new());
    }
    let mut encrypted = Vec::new();
    for entry in fs::read_dir(&img_dir).map_err(|e| format!("无法检查图片目录：{e}"))? {
        let entry = entry.map_err(|e| format!("无法遍历图片目录：{e}"))?;
        let path = entry.path();
        let Some(stem) = bin_stem(&path) else {
            continue;
        };
        let header = read_magic_checked(&path).map_err(|e| format!("无法检查图片 {stem}：{e}"))?;
        if let Some((m, _)) = header {
            if &m == DEK_MAGIC || &m == DROP_MAGIC {
                encrypted.push(stem);
            }
        }
    }
    encrypted.sort();
    Ok(encrypted)
}

/// Find unreferenced `.bin` files in `images/` that are still encrypted with vault keys.
/// Fails if the directory or any candidate image cannot be inspected (e.g. locked/occupied).
pub fn collect_orphan_vault_encrypted_images(
    dir: &Path,
    keep_shas: &HashSet<String>,
) -> Result<Vec<String>, String> {
    let img_dir = images_dir(dir);
    if !img_dir.exists() {
        return Ok(Vec::new());
    }
    let mut orphans = Vec::new();
    for entry in fs::read_dir(&img_dir).map_err(|e| format!("无法检查图片目录：{e}"))? {
        let entry = entry.map_err(|e| format!("无法遍历图片目录：{e}"))?;
        let path = entry.path();
        let Some(stem) = bin_stem(&path) else {
            continue;
        };
        if keep_shas.contains(&stem) {
            continue;
        }
        let header = read_magic_checked(&path)
            .map_err(|e| format!("未引用图片 {stem} 无法检查或正被占用：{e}"))?;
        if let Some((m, _)) = header {
            if &m == DEK_MAGIC || &m == DROP_MAGIC {
                orphans.push(stem);
            }
        }
    }
    orphans.sort();
    Ok(orphans)
}

pub fn has_vault_encrypted_images(dir: &Path) -> bool {
    scan_vault_encrypted_images(dir).map_or(true, |v| !v.is_empty())
}

fn format_rekey_failures(
    op_label: &str,
    missing: &[String],
    busy: &[String],
    corrupt: &[String],
    failed: &[String],
) -> String {
    let mut parts = Vec::new();
    if !missing.is_empty() {
        parts.push(format!("缺失 {} 张({})", missing.len(), missing.join(", ")));
    }
    if !busy.is_empty() {
        parts.push(format!("占用 {} 张({})", busy.len(), busy.join(", ")));
    }
    if !corrupt.is_empty() {
        parts.push(format!("损坏 {} 张({})", corrupt.len(), corrupt.join(", ")));
    }
    if !failed.is_empty() {
        parts.push(format!(
            "转换失败 {} 张({})",
            failed.len(),
            failed.join(", ")
        ));
    }
    format!(
        "{op_label}前图片核验失败，已中止切换并保留原库：{}",
        parts.join("；")
    )
}

pub fn rekey_dpapi_to_dek_into(
    src_dir: &Path,
    dst_dir: &Path,
    dek: &[u8; 32],
    only_shas: Option<&HashSet<String>>,
) -> Result<Vec<String>, String> {
    let src_img_dir = images_dir(src_dir);
    let dst_img_dir = images_dir(dst_dir);
    let target_shas: Vec<String> = if let Some(expected) = only_shas {
        if expected.is_empty() {
            return Ok(Vec::new());
        }
        if !src_img_dir.exists() {
            let mut list: Vec<String> = expected.iter().cloned().collect();
            list.sort();
            return Err(format_rekey_failures("开启主密码", &list, &[], &[], &[]));
        }
        let mut list: Vec<String> = expected.iter().cloned().collect();
        list.sort();
        list
    } else {
        if !src_img_dir.exists() {
            return Ok(Vec::new());
        }
        let mut list = Vec::new();
        for entry in fs::read_dir(&src_img_dir).map_err(err)? {
            let entry = entry.map_err(err)?;
            if let Some(stem) = bin_stem(&entry.path()) {
                list.push(stem);
            }
        }
        list.sort();
        list
    };

    let mut converted = Vec::with_capacity(target_shas.len());
    let mut missing = Vec::new();
    let mut busy = Vec::new();
    let mut corrupt = Vec::new();
    let mut failed = Vec::new();

    for stem in target_shas {
        let path = match image_path(src_dir, &stem) {
            Ok(p) => p,
            Err(_) => {
                failed.push(stem);
                continue;
            }
        };
        if !path.is_file() {
            missing.push(stem);
            continue;
        }
        let raw = match fs::read(&path) {
            Ok(b) => b,
            Err(e) if is_sharing_or_lock_error(&e) => {
                busy.push(stem);
                continue;
            }
            Err(_) => {
                failed.push(stem);
                continue;
            }
        };
        if raw.len() < 8 {
            corrupt.push(stem);
            continue;
        }
        if &raw[..8] != DPAPI_MAGIC {
            corrupt.push(stem);
            continue;
        }
        let plain = match decode_dpapi(&raw) {
            Ok(p) => Zeroizing::new(p),
            Err(_) => {
                corrupt.push(stem);
                continue;
            }
        };
        let src_hash = sha256_bytes(&plain);
        let sealed = match encode_dek(&plain, dek) {
            Ok(s) => s,
            Err(_) => {
                failed.push(stem);
                continue;
            }
        };
        let dst_path = dst_img_dir.join(format!("{stem}.bin"));
        if write_atomic(&dst_img_dir, &dst_path, &stem, &sealed).is_err() {
            failed.push(stem);
            continue;
        }
        let verify_raw = match fs::read(&dst_path) {
            Ok(b) => b,
            Err(_) => {
                failed.push(stem);
                continue;
            }
        };
        let verify = match decode_dek(&verify_raw, dek) {
            Ok(v) => v,
            Err(_) => {
                failed.push(stem);
                continue;
            }
        };
        if verify != *plain || sha256_bytes(&verify) != src_hash {
            failed.push(stem);
            continue;
        }
        converted.push(stem);
    }

    if !missing.is_empty() || !busy.is_empty() || !corrupt.is_empty() || !failed.is_empty() {
        return Err(format_rekey_failures(
            "开启主密码",
            &missing,
            &busy,
            &corrupt,
            &failed,
        ));
    }
    Ok(converted)
}

pub fn rekey_dek_to_dpapi_into(
    src_dir: &Path,
    dst_dir: &Path,
    dek: &[u8; 32],
    secret_key_bytes: Option<&[u8; 32]>,
    only_shas: Option<&HashSet<String>>,
) -> Result<Vec<String>, String> {
    let src_img_dir = images_dir(src_dir);
    let dst_img_dir = images_dir(dst_dir);
    let target_shas: Vec<String> = if let Some(expected) = only_shas {
        if expected.is_empty() {
            return Ok(Vec::new());
        }
        if !src_img_dir.exists() {
            let mut list: Vec<String> = expected.iter().cloned().collect();
            list.sort();
            return Err(format_rekey_failures("关闭主密码", &list, &[], &[], &[]));
        }
        let mut list: Vec<String> = expected.iter().cloned().collect();
        list.sort();
        list
    } else {
        if !src_img_dir.exists() {
            return Ok(Vec::new());
        }
        let mut list = Vec::new();
        for entry in fs::read_dir(&src_img_dir).map_err(err)? {
            let entry = entry.map_err(err)?;
            if let Some(stem) = bin_stem(&entry.path()) {
                list.push(stem);
            }
        }
        list.sort();
        list
    };

    let mut converted = Vec::with_capacity(target_shas.len());
    let mut missing = Vec::new();
    let mut busy = Vec::new();
    let mut corrupt = Vec::new();
    let mut failed = Vec::new();

    for stem in target_shas {
        let path = match image_path(src_dir, &stem) {
            Ok(p) => p,
            Err(_) => {
                failed.push(stem);
                continue;
            }
        };
        if !path.is_file() {
            missing.push(stem);
            continue;
        }
        let raw = match fs::read(&path) {
            Ok(b) => b,
            Err(e) if is_sharing_or_lock_error(&e) => {
                busy.push(stem);
                continue;
            }
            Err(_) => {
                failed.push(stem);
                continue;
            }
        };
        if raw.len() < 8 {
            corrupt.push(stem);
            continue;
        }
        let plain = match &raw[..8] {
            b"GUVIM001" => match decode_dek(&raw, dek) {
                Ok(p) => Zeroizing::new(p),
                Err(_) => {
                    corrupt.push(stem);
                    continue;
                }
            },
            b"GUDIM001" => {
                let Some(sk) = secret_key_bytes else {
                    failed.push(stem);
                    continue;
                };
                let secret = StaticSecret::from(*sk);
                let pub_key = PublicKey::from(&secret).to_bytes();
                match decode_locked(&raw, &secret, &pub_key) {
                    Ok(p) => p,
                    Err(_) => {
                        corrupt.push(stem);
                        continue;
                    }
                }
            }
            b"GUIMG001" => match decode_dpapi(&raw) {
                Ok(p) => Zeroizing::new(p),
                Err(_) => {
                    corrupt.push(stem);
                    continue;
                }
            },
            _ => {
                corrupt.push(stem);
                continue;
            }
        };
        let src_hash = sha256_bytes(&plain);
        let sealed = match encode_dpapi(&plain) {
            Ok(s) => s,
            Err(_) => {
                failed.push(stem);
                continue;
            }
        };
        let dst_path = dst_img_dir.join(format!("{stem}.bin"));
        if write_atomic(&dst_img_dir, &dst_path, &stem, &sealed).is_err() {
            failed.push(stem);
            continue;
        }
        let verify_raw = match fs::read(&dst_path) {
            Ok(b) => b,
            Err(_) => {
                failed.push(stem);
                continue;
            }
        };
        let verify = match decode_dpapi(&verify_raw) {
            Ok(v) => v,
            Err(_) => {
                failed.push(stem);
                continue;
            }
        };
        if verify != *plain || sha256_bytes(&verify) != src_hash {
            failed.push(stem);
            continue;
        }
        converted.push(stem);
    }

    if !missing.is_empty() || !busy.is_empty() || !corrupt.is_empty() || !failed.is_empty() {
        return Err(format_rekey_failures(
            "关闭主密码",
            &missing,
            &busy,
            &corrupt,
            &failed,
        ));
    }
    Ok(converted)
}

pub fn rekey_dpapi_to_dek(dir: &Path, dek: &[u8; 32]) -> Result<usize, String> {
    let img_dir = images_dir(dir);
    if !img_dir.exists() {
        return Ok(0);
    }
    let mut converted = 0usize;
    for entry in fs::read_dir(&img_dir).map_err(err)? {
        let entry = entry.map_err(err)?;
        let path = entry.path();
        let Some(stem) = bin_stem(&path) else {
            continue;
        };
        let Some((magic, _)) = read_magic(&path) else {
            continue;
        };
        if &magic != DPAPI_MAGIC {
            continue;
        }
        let raw = fs::read(&path).map_err(err)?;
        let plain = Zeroizing::new(decode_dpapi(&raw)?);
        let sealed = encode_dek(&plain, dek)?;
        write_atomic(&img_dir, &path, &stem, &sealed)?;
        converted += 1;
    }
    Ok(converted)
}

pub fn rekey_dek_to_dpapi(dir: &Path, dek: &[u8; 32]) -> Result<usize, String> {
    let img_dir = images_dir(dir);
    if !img_dir.exists() {
        return Ok(0);
    }
    let mut converted = 0usize;
    for entry in fs::read_dir(&img_dir).map_err(err)? {
        let entry = entry.map_err(err)?;
        let path = entry.path();
        let Some(stem) = bin_stem(&path) else {
            continue;
        };
        let Some((magic, _)) = read_magic(&path) else {
            continue;
        };
        if &magic != DEK_MAGIC {
            continue;
        }
        let raw = fs::read(&path).map_err(err)?;
        let plain = Zeroizing::new(decode_dek(&raw, dek)?);
        let sealed = encode_dpapi(&plain)?;
        write_atomic(&img_dir, &path, &stem, &sealed)?;
        converted += 1;
    }
    Ok(converted)
}

pub fn gc_checked(dir: &Path, referenced: &HashSet<String>) -> Result<GcReport, String> {
    let img_dir = images_dir(dir);
    if !img_dir.exists() {
        return Ok(GcReport::default());
    }
    let entries = fs::read_dir(&img_dir).map_err(|e| format!("无法扫描图片目录：{e}"))?;
    let mut report = GcReport::default();
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                report.failed.push(("*".into(), e.to_string()));
                continue;
            }
        };
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if let Some(stem) = name.strip_suffix(".bin") {
            if !referenced.contains(stem) {
                match fs::remove_file(&path) {
                    Ok(()) => report.removed += 1,
                    Err(e) => report.failed.push((stem.to_owned(), e.to_string())),
                }
            }
        } else if name.contains(".tmp-") {
            if let Err(e) = fs::remove_file(&path) {
                report.failed.push((name.to_owned(), e.to_string()));
            }
        }
    }
    Ok(report)
}

pub fn gc(dir: &Path, referenced: &HashSet<String>) -> usize {
    gc_checked(dir, referenced).map_or(0, |r| r.removed)
}

pub fn clear_all(dir: &Path) {
    let _ = fs::remove_dir_all(images_dir(dir));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{
        vault::{KdfParams, PasswordVault},
        Chain, ImageMeta, Snapshot,
    };

    fn temp_dir() -> PathBuf {
        std::env::temp_dir().join(format!("globalundo-imgstore-{}", id()))
    }

    #[test]
    fn three_mode_encryption_rekey_vault_unlock_and_gc_roundtrip() {
        let dir = temp_dir();
        let png_a = b"\x89PNG\r\n\x1a\nfake-image-payload-alpha-1234567890";
        let png_b = b"\x89PNG\r\n\x1a\nfake-image-payload-beta-0987654321";
        let png_c = b"\x89PNG\r\n\x1a\nfake-image-payload-gamma-orphan";
        let sha_a = "aaaa1111222233334444555566667777888899990000aaaabbbbccccddddeeee";
        let sha_b = "bbbb1111222233334444555566667777888899990000aaaabbbbccccddddeeee";
        let sha_c = "cccc1111222233334444555566667777888899990000aaaabbbbccccddddeeee";

        assert!(save_dpapi(&dir, "../escape", png_a).is_err());
        assert!(save_dpapi(&dir, "CON", png_a).is_err());
        assert!(save_dpapi(&dir, "", png_a).is_err());

        // 1. Keyless DPAPI mode (`GUIMG001`).
        save_dpapi(&dir, sha_a, png_a).unwrap();
        let path_a = image_path(&dir, sha_a).unwrap();
        assert_eq!(&fs::read(&path_a).unwrap()[..8], DPAPI_MAGIC);
        assert_eq!(load(&dir, sha_a, None).unwrap(), png_a);

        // 2. Migrate to PasswordVault (`GUIMG001` -> `GUVIM001`).
        let fast_kdf = KdfParams {
            m_cost_kib: 64,
            t_cost: 1,
            p_cost: 1,
        };
        let chain_a = Chain {
            id: "ca".into(),
            pinned: true,
            versions: vec![Snapshot {
                id: "sa".into(),
                image: Some(ImageMeta {
                    sha256: sha_a.into(),
                    width: 10,
                    height: 10,
                    ..Default::default()
                }),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut vault = PasswordVault::create(&dir, "secret", [chain_a], fast_kdf, 0, 0).unwrap();
        assert_eq!(vault.rekey_images_from_dpapi().unwrap(), 1);
        assert_eq!(&fs::read(&path_a).unwrap()[..8], DEK_MAGIC);
        assert!(load(&dir, sha_a, None).is_err());
        assert_eq!(vault.load_image(sha_a).unwrap(), png_a);

        // 3. Lock vault -> save new image `sha_b` (`GUDIM001`) and re-save existing `sha_a` (must keep `GUVIM001`!).
        let bytes_a_before_lock = fs::read(&path_a).unwrap();
        vault.lock().unwrap();
        assert!(vault.load_image(sha_a).is_err());

        vault.save_image(sha_a, b"tampered-if-overwritten").unwrap();
        assert_eq!(fs::read(&path_a).unwrap(), bytes_a_before_lock);

        vault.save_image(sha_b, png_b).unwrap();
        vault
            .record_chain(Chain {
                id: "cb".into(),
                versions: vec![Snapshot {
                    id: "sb".into(),
                    image: Some(ImageMeta {
                        sha256: sha_b.into(),
                        width: 20,
                        height: 20,
                        ..Default::default()
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap();
        let path_b = image_path(&dir, sha_b).unwrap();
        assert_eq!(&fs::read(&path_b).unwrap()[..8], DROP_MAGIC);
        assert!(vault.load_image(sha_b).is_err());

        // 4. Unlock vault -> automatically unlocks `GUDIM001` (`sha_b`) into `GUVIM001`!
        assert_eq!(vault.unlock("secret", 10).unwrap(), 1);
        assert_eq!(&fs::read(&path_b).unwrap()[..8], DEK_MAGIC);
        assert_eq!(vault.load_image(sha_a).unwrap(), png_a);
        assert_eq!(vault.load_image(sha_b).unwrap(), png_b);
        assert_eq!(
            vault.chains["cb"].versions[0]
                .image
                .as_ref()
                .unwrap()
                .sha256,
            sha_b
        );

        // 5. Orphan GC keeps `sha_a` & `sha_b`, removes `sha_c` and stale `.tmp-` files.
        vault.save_image(sha_c, png_c).unwrap();
        fs::write(images_dir(&dir).join("stale.tmp-1234"), b"partial").unwrap();
        assert_eq!(vault.gc_images(), 1);
        assert!(has_image(&dir, sha_a));
        assert!(has_image(&dir, sha_b));
        assert!(!has_image(&dir, sha_c));
        assert!(!images_dir(&dir).join("stale.tmp-1234").exists());

        // 6. Rekey back to keyless DPAPI (`GUVIM001` -> `GUIMG001`) and remove vault files while keeping `images/`.
        assert_eq!(vault.rekey_images_to_dpapi().unwrap(), 2);
        drop(vault);
        PasswordVault::remove_files(&dir);
        assert!(!PasswordVault::is_configured(&dir));
        assert_eq!(&fs::read(&path_a).unwrap()[..8], DPAPI_MAGIC);
        assert_eq!(load(&dir, sha_a, None).unwrap(), png_a);
        assert_eq!(load(&dir, sha_b, None).unwrap(), png_b);

        clear_all(&dir);
        assert!(!images_dir(&dir).exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
