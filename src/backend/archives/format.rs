use super::{err, Archive, BackupProtection, Manifest, VaultSnapshot};
use crate::{core, platform::crypto};
use aes_gcm::{
    aead::{rand_core::RngCore, Aead, KeyInit, OsRng, Payload},
    Aes256Gcm, Nonce,
};
use argon2::{Algorithm, Argon2, Params, Version};
use std::{fs, io::Write, path::Path};
use zeroize::Zeroizing;

const MAGIC: &[u8; 8] = b"GUBAK001";

fn derive(password: &str, salt: &[u8]) -> Result<Zeroizing<[u8; 32]>, String> {
    if password.is_empty() {
        return Err("备份密码不能为空".into());
    }
    let params = Params::new(65_536, 3, 1, Some(32)).map_err(err)?;
    let mut key = Zeroizing::new([0; 32]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password.as_bytes(), salt, &mut *key)
        .map_err(err)?;
    Ok(key)
}

// The authenticated header distinguishes scheduled files from manual files,
// even if a user picked the same name or wrote over an old automated backup.
const WINDOWS_AUTO: u8 = 2;
fn backup_mode(path: &Path) -> Result<u8, String> {
    use std::io::Read;
    let mut header = [0; 9];
    fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut header))
        .map_err(err)?;
    if &header[..8] != MAGIC || header[8] > WINDOWS_AUTO {
        return Err("备份格式或版本无效".into());
    }
    Ok(header[8])
}

pub(super) fn portable(path: &Path) -> Result<bool, String> {
    Ok(backup_mode(path)? == 1)
}

pub(super) fn is_automatic(path: &Path) -> bool {
    backup_mode(path).is_ok_and(|mode| mode == WINDOWS_AUTO)
}

fn append(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(bytes);
}

fn take<'a>(bytes: &mut &'a [u8], n: usize) -> Result<&'a [u8], String> {
    let (head, tail) = bytes
        .split_at_checked(n)
        .ok_or_else(|| "备份内容截断".to_owned())?;
    *bytes = tail;
    Ok(head)
}

fn blob<'a>(bytes: &mut &'a [u8]) -> Result<&'a [u8], String> {
    let n = u64::from_le_bytes(take(bytes, 8)?.try_into().unwrap());
    take(bytes, usize::try_from(n).map_err(err)?)
}

pub(super) fn write_verified(
    path: &Path,
    protection: &BackupProtection,
    archive: &Archive,
    automatic: bool,
) -> Result<(), String> {
    let mut header = MAGIC.to_vec();
    let key = match protection {
        BackupProtection::Windows => {
            header.push(if automatic { WINDOWS_AUTO } else { 0 });
            let mut key = Zeroizing::new([0; 32]);
            OsRng.fill_bytes(&mut *key);
            append(&mut header, &crypto::protect(&*key)?);
            key
        }
        BackupProtection::Password(password) => {
            header.push(1);
            let mut salt = [0; 16];
            OsRng.fill_bytes(&mut salt);
            header.extend_from_slice(&salt);
            derive(password, &salt)?
        }
    };
    let mut nonce = [0; 12];
    OsRng.fill_bytes(&mut nonce);
    header.extend_from_slice(&nonce);
    let manifest = Zeroizing::new(serde_json::to_vec(&archive.manifest).map_err(err)?);
    let mut plain = Zeroizing::new(Vec::new());
    append(&mut plain, &manifest);
    for hash in &archive.manifest.image_ids {
        let png = archive.images.get(hash).ok_or("备份遗漏了引用图片")?;
        append(&mut plain, png);
    }
    if let Some(vault) = &archive.vault {
        append(&mut plain, &vault.key_file);
        append(&mut plain, &vault.database);
        if let Some(dek) = &vault.dek {
            plain.extend_from_slice(&**dek);
        }
    }
    let cipher = Aes256Gcm::new_from_slice(&*key).map_err(err)?;
    let sealed = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: &plain,
                aad: &header,
            },
        )
        .map_err(|_| "无法加密备份".to_owned())?;
    drop(plain);
    drop(manifest);
    let tmp = path.with_file_name(format!(".archive-write-{}", core::id()));
    let result = (|| {
        let mut f = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp)
            .map_err(err)?;
        f.write_all(&header)
            .and_then(|()| f.write_all(&sealed))
            .and_then(|()| f.sync_all())
            .map_err(err)?;
        drop(f);
        drop(sealed);
        // A failed readback must leave an existing good backup untouched.
        let opened = read(&tmp, protection)?;
        if opened.manifest.chains != archive.manifest.chains
            || opened.manifest.image_ids != archive.manifest.image_ids
        {
            return Err("备份写后验证不一致".into());
        }
        // Never silently overwrite a non-backup file, including a live database.
        if path.try_exists().map_err(err)? {
            portable(path)?;
        }
        core::store::replace_file(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

pub(super) fn read(path: &Path, protection: &BackupProtection) -> Result<Archive, String> {
    let file = fs::read(path).map_err(err)?;
    let mut bytes = file.as_slice();
    if take(&mut bytes, 8)? != MAGIC {
        return Err("备份文件标识无效".into());
    }
    let mode = take(&mut bytes, 1)?[0];
    let key = match (mode, protection) {
        (0 | WINDOWS_AUTO, BackupProtection::Windows) => {
            let wrapped = blob(&mut bytes)?;
            if wrapped.len() > 65_536 {
                return Err("备份密钥损坏".into());
            }
            let key = Zeroizing::new(
                crypto::unprotect(wrapped)
                    .map_err(|_| "此备份只能由原 Windows 用户解密".to_owned())?,
            );
            let mut out = Zeroizing::new([0; 32]);
            if key.len() != out.len() {
                return Err("备份密钥损坏".into());
            }
            out.copy_from_slice(&key);
            out
        }
        (1, BackupProtection::Password(password)) => derive(password, take(&mut bytes, 16)?)?,
        (0 | 1 | WINDOWS_AUTO, _) => return Err("请选择备份对应的加密方式".into()),
        _ => return Err("备份加密方式不受支持".into()),
    };
    let nonce = take(&mut bytes, 12)?;
    let header = &file[..file.len() - bytes.len()];
    let cipher = Aes256Gcm::new_from_slice(&*key).map_err(err)?;
    let plain = Zeroizing::new(
        cipher
            .decrypt(
                Nonce::from_slice(nonce),
                Payload {
                    msg: bytes,
                    aad: header,
                },
            )
            .map_err(|_| "备份密码错误或文件已损坏".to_owned())?,
    );
    let mut bytes = plain.as_slice();
    // Deserialization errors can contain actual imported text. Never return them to UI/logs.
    let manifest: Manifest = serde_json::from_slice(blob(&mut bytes)?)
        .map_err(|_| "备份清单损坏或版本不兼容".to_owned())?;
    let mut images = std::collections::BTreeMap::new();
    for hash in &manifest.image_ids {
        if images
            .insert(hash.clone(), Zeroizing::new(blob(&mut bytes)?.to_vec()))
            .is_some()
        {
            return Err("备份图片标识重复".into());
        }
    }
    let vault = if manifest.vault_configured {
        let key_file = blob(&mut bytes)?.to_vec();
        let database = blob(&mut bytes)?.to_vec();
        let dek = if manifest.native.is_none() {
            let mut dek = Zeroizing::new([0; 32]);
            dek.copy_from_slice(take(&mut bytes, 32)?);
            Some(dek)
        } else {
            None
        };
        Some(VaultSnapshot {
            key_file,
            database,
            dek,
        })
    } else {
        None
    };
    if !bytes.is_empty() {
        return Err("备份存在未知尾部数据".into());
    }
    let archive = Archive {
        manifest,
        images,
        vault,
    };
    archive.validate()?;
    Ok(archive)
}

pub(super) fn verify_vault(vault: &VaultSnapshot, chains: &[core::Chain]) -> Result<(), String> {
    let key = &vault.key_file;
    if key.len() != 160 || &key[..8] != b"GUVLT001" {
        return Err("备份内主密码密钥文件无效".into());
    }
    let mut bytes = vault.database.as_slice();
    let magic = take(&mut bytes, 8)?;
    if magic != b"GUVDB001" {
        return Err("备份内主密码库文件无效".into());
    }
    let cipher = Aes256Gcm::new_from_slice(&**vault.dek.as_ref().ok_or("备份缺少保险库解密密钥")?)
        .map_err(err)?;
    let expected: std::collections::BTreeMap<_, _> =
        chains.iter().map(|c| (c.id.as_str(), c)).collect();
    let mut seen = std::collections::HashSet::new();
    while !bytes.is_empty() {
        let n = i32::from_le_bytes(take(&mut bytes, 4)?.try_into().unwrap());
        if n < 29 {
            return Err("备份内主密码库记录损坏".into());
        }
        let frame = take(&mut bytes, n as usize)?;
        let plain = Zeroizing::new(
            cipher
                .decrypt(
                    Nonce::from_slice(&frame[..12]),
                    Payload {
                        msg: &frame[12..],
                        aad: magic,
                    },
                )
                .map_err(|_| "备份内主密码库认证失败".to_owned())?,
        );
        let chain = core::store::decode_encoded_chain(&plain)?;
        if expected.get(chain.id.as_str()).is_none_or(|c| **c != chain) || !seen.insert(chain.id) {
            return Err("备份内主密码库与记录清单不一致".into());
        }
    }
    if seen.len() != expected.len() {
        return Err("备份内主密码库存在遗漏的记录".into());
    }
    Ok(())
}

pub(super) fn verify_native_vault(
    vault: &VaultSnapshot,
    expected_chains: usize,
) -> Result<(), String> {
    let key = &vault.key_file;
    if key.len() != 160 || &key[..8] != b"GUVLT001" {
        return Err("备份内主密码密钥文件无效".into());
    }
    let mut bytes = vault.database.as_slice();
    if take(&mut bytes, 8)? != b"GUVDB001" {
        return Err("备份内主密码库文件无效".into());
    }
    let mut count = 0;
    while !bytes.is_empty() {
        let n = i32::from_le_bytes(take(&mut bytes, 4)?.try_into().unwrap());
        if n < 29 {
            return Err("备份内主密码库记录损坏".into());
        }
        take(&mut bytes, n as usize)?;
        count += 1;
    }
    if count != expected_chains {
        return Err("原生保险库备份记录计数不符".into());
    }
    Ok(())
}
